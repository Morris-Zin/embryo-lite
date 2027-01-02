//! Goods moving between shops: sent, on the way, counted by the receiver, and settled.
//!
//! The receiver sees what was sent and writes down what arrived. Any difference stays open
//! until a later count explains it, the sender corrects the voucher, or the owner decides
//! what happened.

use std::collections::BTreeSet;

use crate::db::{Asked, Connection, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name, Unusual};
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history::{self, Mixed, object};
use crate::layers::Layers;
use crate::links::{self, Holder};
use crate::money;
use crate::old_records;
use crate::parties::{optional, required};
use crate::rights::Right;
use crate::sales::{check_lines, checked_date};
use crate::stock::{Source, Stock};
use crate::voids::check_recent;
use crate::vouchers::{Sent, next_number, parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTransfer {
    to_shop_id: i64,
    lines: Vec<NewTransferLine>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTransferLine {
    product_id: i64,
    qty: i64,
    /// What the other shop asked for. With it, `qty` can be 0 when none was available.
    requested_qty: Option<i64>,
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewTransfer = parse(&body)?;
    post_once(
        &app,
        session,
        &headers,
        "transfer",
        body,
        move |db, session| post_transfer(db, session, &input),
    )
    .await
}

fn post_transfer(db: &Connection, session: &Session, input: &NewTransfer) -> ApiResult<Value> {
    session.require(Right::Transfer)?;
    let shop = session.shop()?;
    check_lines(&input.lines)?;
    each_product_once(input.lines.iter().map(|line| line.product_id))?;
    if input.to_shop_id == shop {
        return Err(ApiError::invalid("same_shop"));
    }
    let date = clock::text(clock::today());
    lock::keep_links(db)?;
    let lines = in_pieces(db, &input.lines)?;
    let products = lines.iter().map(|line| line.product_id);
    let mut stock = Stock::lock(db, session.user_id, &date, &[shop], products)?;
    let number = next_number(db, shop, "T")?;
    let id = db.insert(
        "INSERT INTO transfers (number, shop_id, to_shop_id, user_id, business_date, last_date)
         VALUES ($1, $2, $3, $4, $5, $5) RETURNING id",
        params![number, shop, input.to_shop_id, session.user_id, date],
    )?;
    for line in &lines {
        let nothing_sent = line.qty == 0 && line.requested_qty.is_some();
        let goods = if nothing_sent {
            Layers::default()
        } else {
            let qty = money::check_qty(line.qty)?;
            stock.take(moving(id, shop), line.product_id, qty)?
        };
        db.execute(
            "INSERT INTO transfer_lines (transfer_id, product_id, requested_qty, qty, left_qty, left_cents,
                                         left_layers)
             VALUES ($1, $2, $3, $4, $4, $5, $6)",
            params![
                id,
                line.product_id,
                line.requested_qty,
                line.qty,
                goods.value(),
                goods.numbers()
            ],
        )?;
    }
    stock.save()?;
    Did::new("transfer")
        .of(id)
        .numbered(&number)
        .about(Name::Shop(input.to_shop_id))
        .with("lines", lines.len())
        .save(db, session)?;
    Ok(json!({ "id": id, "number": number }))
}

/// A movement of a transfer in or out of one of its shops.
fn moving(transfer: i64, shop: i64) -> Source {
    Source {
        shop,
        kind: "transfer",
        ref_id: Some(transfer),
        line: None,
        adjustment: None,
    }
}

/// A quantity that may also be 0.
fn check_count(qty: i64) -> ApiResult<i64> {
    match qty {
        0 => Ok(0),
        _ => money::check_qty(qty),
    }
}

/// Goods travel in pieces, so a dozen and five pieces become one line of 17.
fn in_pieces(db: &Connection, lines: &[NewTransferLine]) -> ApiResult<Vec<NewTransferLine>> {
    let mut merged: Vec<NewTransferLine> = Vec::with_capacity(lines.len());
    for line in lines {
        let holder = Holder::of(db, line.product_id)?;
        let requested_qty = line
            .requested_qty
            .map(|requested| holder.pieces(money::check_qty(requested)?))
            .transpose()?;
        let qty = match line.qty {
            0 if requested_qty.is_some() => 0,
            qty => holder.pieces(money::check_qty(qty)?)?,
        };
        match merged.iter_mut().find(|seen| seen.product_id == holder.id) {
            Some(seen) => {
                if seen.requested_qty.is_some() || requested_qty.is_some() {
                    let asked =
                        seen.requested_qty.unwrap_or(seen.qty) + requested_qty.unwrap_or(qty);
                    seen.requested_qty = Some(money::check_qty(asked)?);
                }
                seen.qty = check_count(seen.qty + qty)?;
            }
            None => merged.push(NewTransferLine {
                product_id: holder.id,
                qty,
                requested_qty,
            }),
        }
    }
    Ok(merged)
}

/// One product on two lines could hide a difference, so it is refused.
fn each_product_once(products: impl Iterator<Item = i64>) -> ApiResult<()> {
    let mut seen = BTreeSet::new();
    for product in products {
        if !seen.insert(product) {
            return Err(
                ApiError::invalid("product_repeated").with(json!({ "product_id": product }))
            );
        }
    }
    Ok(())
}

struct Transfer {
    id: i64,
    from: i64,
    to: i64,
    date: String,
    /// The later of the day it was sent and the day it was last touched.
    last_date: String,
    open: bool,
}

/// True while goods are on the way or a difference is unexplained.
const OPEN: &str = "EXISTS (SELECT 1 FROM transfer_lines l WHERE l.transfer_id = t.id
    AND (l.left_qty > 0 OR l.counted_qty > l.received_qty + l.ignored_qty))";

impl Transfer {
    fn load(db: &Connection, id: i64) -> ApiResult<Self> {
        let sql = format!(
            "SELECT t.id, t.shop_id, t.to_shop_id, t.business_date, t.last_date, {OPEN} FROM transfers t WHERE t.id = $1"
        );
        db.query_opt(&sql, [id], |row| {
            Ok(Self {
                id: row.get(0)?,
                from: row.get(1)?,
                to: row.get(2)?,
                date: row.get(3)?,
                last_date: row.get(4)?,
                open: row.get(5)?,
            })
        })?
        .ok_or_else(ApiError::not_found)
    }

    fn require_read(db: &Connection, session: &Session, id: i64) -> ApiResult<()> {
        session.require(Right::Transfer)?;
        let transfer = Transfer::load(db, id)?;
        let mine = [transfer.from, transfer.to]
            .into_iter()
            .find(|shop| session.readable_shop(Some(*shop)).is_ok())
            .ok_or_else(ApiError::not_found)?;
        transfer.check_visible(db, session, mine)?;
        Ok(())
    }

    /// Open transfers can always be seen by both shops. Finished ones follow the shop's history.
    fn check_visible(&self, db: &Connection, session: &Session, shop: i64) -> ApiResult<()> {
        if !self.open && self.last_date < session.earliest_visible(db, shop)? {
            return Err(ApiError::not_found());
        }
        Ok(())
    }

    fn touch(&self, db: &Connection, date: &str) -> ApiResult<()> {
        db.execute(
            "UPDATE transfers SET last_date = $2 WHERE id = $1",
            params![self.id, date],
        )?;
        Ok(())
    }
}

struct Line {
    id: i64,
    sent: i64,
    /// Still on the way.
    goods: Layers,
    counted: Option<i64>,
    received: i64,
    ignored: i64,
}

impl Line {
    fn find(db: &Connection, transfer: i64, product: i64) -> ApiResult<Option<Self>> {
        Ok(db.query_opt(
            "SELECT id, qty, left_layers, counted_qty, received_qty, ignored_qty
                 FROM transfer_lines WHERE transfer_id = $1 AND product_id = $2",
            [transfer, product],
            |row| {
                Ok(Self {
                    id: row.get(0)?,
                    sent: row.get(1)?,
                    goods: Layers::from_numbers(&row.get::<Vec<i64>>(2)?),
                    counted: row.get(3)?,
                    received: row.get(4)?,
                    ignored: row.get(5)?,
                })
            },
        )?)
    }

    /// Goods that are not on the voucher yet get a line of their own.
    fn find_or_add(db: &Connection, transfer: i64, product: i64) -> ApiResult<Self> {
        db.execute(
            "INSERT INTO transfer_lines (transfer_id, product_id, qty, left_qty, left_cents)
             VALUES ($1, $2, 0, 0, 0) ON CONFLICT DO NOTHING",
            [transfer, product],
        )?;
        Self::find(db, transfer, product)?.ok_or_else(ApiError::not_found)
    }

    fn left(&self) -> i64 {
        self.goods.qty()
    }

    /// Counted goods that are not in stock yet and that nobody has explained.
    fn claimed(&self) -> i64 {
        (self.counted.unwrap_or(0) - self.received - self.ignored).max(0)
    }

    /// Only goods beyond what was sent can be ignored. A lower count, or more goods sent,
    /// takes that back, so a later higher count is noticed again.
    fn forget_ignored(&mut self) {
        let beyond_sent = self.counted.unwrap_or(0) - self.received - self.left();
        self.ignored = self.ignored.min(beyond_sent.max(0));
    }

    /// Counted goods beyond everything that was sent.
    fn extra(&self) -> i64 {
        (self.claimed() - self.left()).max(0)
    }

    /// Goods on the way that the count does not cover.
    fn missing(&self) -> i64 {
        (self.left() - self.claimed()).max(0)
    }

    /// Puts counted goods into stock, up to what was sent.
    fn arrive_counted(&mut self, stock: &mut Stock, here: Source, product: i64) -> ApiResult<()> {
        let qty = self.claimed().min(self.left());
        self.arrive(stock, here, product, qty)?;
        self.received += qty;
        Ok(())
    }

    /// Takes goods off the road and into a shop.
    fn arrive(&mut self, stock: &mut Stock, to: Source, product: i64, qty: i64) -> ApiResult<()> {
        if qty == 0 {
            return Ok(());
        }
        let goods = self.goods.take(qty);
        stock.put_moved(to, product, product, &goods, false)
    }

    /// Takes more goods out of the sender's stock and puts them on the way.
    fn send(&mut self, stock: &mut Stock, from: Source, product: i64, qty: i64) -> ApiResult<()> {
        self.goods.join(&stock.take(from, product, qty)?);
        self.sent += qty;
        Ok(())
    }

    fn save(&self, db: &Connection) -> ApiResult<()> {
        db.execute(
            "UPDATE transfer_lines SET left_qty = $2, left_cents = $3, counted_qty = $4,
                 received_qty = $5, ignored_qty = $6, qty = $7, left_layers = $8 WHERE id = $1",
            params![
                self.id,
                self.left(),
                self.goods.value(),
                self.counted,
                self.received,
                self.ignored,
                self.sent,
                self.goods.numbers()
            ],
        )?;
        Ok(())
    }
}

fn record(
    db: &Connection,
    session: &Session,
    transfer: i64,
    product: i64,
    kind: &str,
    qty: i64,
    note: &str,
) -> ApiResult<()> {
    db.execute(
        "INSERT INTO transfer_events (transfer_id, product_id, kind, qty, note, user_id, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)", params![
        transfer,
        product,
        kind,
        qty,
        note,
        session.user_id,
        clock::now()
    ])?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewCount {
    lines: Vec<CountLine>,
    #[serde(default)]
    note: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CountLine {
    product_id: i64,
    qty: i64,
}

/// Checks the quantities of a transfer and turns them into pieces, one line for each piece code.
fn counted_in_pieces(
    db: &Connection,
    transfer: i64,
    lines: &[CountLine],
) -> ApiResult<Vec<CountLine>> {
    check_lines(lines)?;
    each_product_once(lines.iter().map(|line| line.product_id))?;
    let mut merged: Vec<CountLine> = Vec::with_capacity(lines.len());
    for line in lines {
        let holder = Holder::of(db, line.product_id)?;
        if holder.id != line.product_id && Line::find(db, transfer, line.product_id)?.is_some() {
            // Its line is in the packs of before the link. In pieces it would be sent twice.
            return Err(
                ApiError::conflict("linked_since").with(json!({ "product_id": line.product_id }))
            );
        }
        let qty = check_count(check_count(line.qty)? * holder.units)?;
        match merged.iter_mut().find(|seen| seen.product_id == holder.id) {
            Some(seen) => seen.qty = check_count(seen.qty + qty)?,
            None => merged.push(CountLine {
                product_id: holder.id,
                qty,
            }),
        }
    }
    Ok(merged)
}

/// The receiving shop says what arrived. It can be sent again when goods turn up later.
pub async fn count(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewCount = parse(&body)?;
    let route = format!("transfer-count/{id}");
    let sent = Sent::new(&headers, &route, session.shop().ok(), &body)?;
    let work = move |db: &Connection, session: &Session| {
        session.require(Right::Transfer)?;
        lock::keep_links(db)?;
        lock::row(db, "transfers", id)?;
        let transfer = Transfer::load(db, id)?;
        if transfer.to != session.shop()? {
            return Err(ApiError::not_found());
        }
        transfer.check_visible(db, session, transfer.to)?;
        let counted = counted_in_pieces(db, id, &input.lines)?;
        let note = optional(Some(&input.note), 500)?.unwrap_or_default();
        let date = clock::text(clock::today());
        let products = counted.iter().map(|line| line.product_id);
        let mut stock = Stock::lock(db, session.user_id, &date, &[transfer.to], products)?;
        for line in &counted {
            post_count(db, &mut stock, session, &transfer, line, &note)?;
        }
        stock.save()?;
        let forgotten: Vec<i64> = db.query(
            "SELECT product_id FROM transfer_lines
                 WHERE transfer_id = $1 AND counted_qty IS NULL AND left_qty > 0 ORDER BY id",
            [id],
            |row| row.get(0),
        )?;
        if !forgotten.is_empty() {
            // Not counted is not the same as none arrived.
            return Err(
                ApiError::invalid("count_missing").with(json!({ "product_ids": forgotten }))
            );
        }
        transfer.touch(db, &date)?;
        Did::new("transfer_count")
            .of(id)
            .called(Name::Number("transfers", id))
            .about(Name::Shop(transfer.from))
            .with("lines", counted.len())
            .with("note", note)
            .save(db, session)?;
        Ok(json!({ "id": id, "lines": lines(db, id)? }))
    };
    sent.post_with_reply(&app, session, work, move |db, session, _| {
        Transfer::require_read(db, session, id)
    })
    .await
}

fn post_count(
    db: &Connection,
    stock: &mut Stock,
    session: &Session,
    transfer: &Transfer,
    input: &CountLine,
    note: &str,
) -> ApiResult<()> {
    let product = input.product_id;
    let mut line = Line::find_or_add(db, transfer.id, product)?;
    if input.qty < line.received {
        // They are in stock and may be sold. A stock count corrects that instead.
        return Err(ApiError::conflict("already_received").with(json!({ "product_id": product })));
    }
    line.counted = Some(input.qty);
    line.forget_ignored();
    line.arrive_counted(stock, moving(transfer.id, transfer.to), product)?;
    line.save(db)?;
    record(
        db,
        session,
        transfer.id,
        product,
        "counted",
        input.qty,
        note,
    )
}

/// The sending shop corrects how many it sent. More leave its stock today, and those that
/// never left go back into it.
pub async fn correct(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewCount = parse(&body)?;
    let route = format!("transfer-correct/{id}");
    let sent = Sent::new(&headers, &route, session.shop().ok(), &body)?;
    let work = move |db: &Connection, session: &Session| {
        session.require(Right::Transfer)?;
        lock::keep_links(db)?;
        lock::row(db, "transfers", id)?;
        let transfer = Transfer::load(db, id)?;
        if transfer.from != session.shop()? {
            return Err(ApiError::not_found());
        }
        transfer.check_visible(db, session, transfer.from)?;
        let date = clock::text(clock::today());
        if !transfer.open && transfer.date != date {
            // Both shops agreed on it, so it is an old voucher like any other.
            session.require(Right::FixRecentVouchers)?;
            check_recent(session, &transfer.date)?;
        }
        let note = optional(Some(&input.note), 500)?.unwrap_or_default();
        let corrected = counted_in_pieces(db, id, &input.lines)?;
        let products = corrected.iter().map(|line| line.product_id);
        let shops = [transfer.from, transfer.to];
        let mut stock = Stock::lock(db, session.user_id, &date, &shops, products)?;
        for line in &corrected {
            post_correction(db, &mut stock, session, &transfer, line, &note)?;
        }
        stock.save()?;
        transfer.touch(db, &date)?;
        Did::new("transfer_correction")
            .of(id)
            .called(Name::Number("transfers", id))
            .about(Name::Shop(transfer.to))
            .with("lines", corrected.len())
            .with("note", note)
            .save(db, session)?;
        Ok(json!({ "id": id, "lines": lines(db, id)? }))
    };
    sent.post_with_reply(&app, session, work, move |db, session, _| {
        Transfer::require_read(db, session, id)
    })
    .await
}

fn post_correction(
    db: &Connection,
    stock: &mut Stock,
    session: &Session,
    transfer: &Transfer,
    input: &CountLine,
    note: &str,
) -> ApiResult<()> {
    let product = input.product_id;
    let mut line = Line::find_or_add(db, transfer.id, product)?;
    let moving = |shop| moving(transfer.id, shop);
    if input.qty >= line.sent {
        let more = input.qty - line.sent;
        if more > 0 {
            line.send(stock, moving(transfer.from), product, more)?;
            line.forget_ignored();
            line.arrive_counted(stock, moving(transfer.to), product)?;
        }
    } else {
        let fewer = line.sent - input.qty;
        if fewer > line.left() {
            // The other shop has them already, or the owner decided what happened.
            return Err(ApiError::conflict("already_received")
                .with(json!({ "product_id": product, "lowest_qty": line.sent - line.left() })));
        }
        line.arrive(stock, moving(transfer.from), product, fewer)?;
        line.sent = input.qty;
    }
    line.save(db)?;
    record(
        db,
        session,
        transfer.id,
        product,
        "corrected",
        input.qty,
        note,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settlement {
    reason: String,
    lines: Vec<SettledLine>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettledLine {
    product_id: i64,
    qty: i64,
    outcome: Outcome,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    /// Missing goods never left, or came back.
    BackToSender,
    /// Missing goods are gone. The named shop bears the loss.
    LostBySender,
    LostByReceiver,
    /// Extra goods did come from the sender, who wrote too few.
    AlsoSent,
    /// Extra goods are ones that were settled as lost before.
    Found,
    /// Extra goods were not from this transfer. No stock changes.
    Miscounted,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::BackToSender => "back_to_sender",
            Self::LostBySender => "lost_by_sender",
            Self::LostByReceiver => "lost_by_receiver",
            Self::AlsoSent => "also_sent",
            Self::Found => "found",
            Self::Miscounted => "miscounted",
        }
    }
}

/// The owner decides what happened to goods that are missing or extra.
pub async fn settle(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: Settlement = parse(&body)?;
    let reason = required(&input.reason, "reason_required")?;
    let route = format!("transfer-settle/{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        lock::keep_links(db)?;
        lock::row(db, "transfers", id)?;
        let transfer = Transfer::load(db, id)?;
        check_lines(&input.lines)?;
        let asked: Vec<i64> = input.lines.iter().map(|line| line.product_id).collect();
        let codes = links::codes(db, &asked)?;
        let holders: BTreeSet<i64> = codes.values().map(|code| code.holder.id).collect();
        let date = clock::text(clock::today());
        let shops = [transfer.from, transfer.to];
        let mut stock = Stock::lock(db, session.user_id, &date, &shops, holders)?;
        for line in &input.lines {
            post_settlement(db, &mut stock, session, &transfer, line, &reason)?;
        }
        stock.save()?;
        transfer.touch(db, &date)?;
        let lost = (input.lines.iter()).any(|line| {
            matches!(
                line.outcome,
                Outcome::LostBySender | Outcome::LostByReceiver
            )
        });
        let outcomes = input.lines.iter().map(|line| line.outcome.name());
        Did::new("transfer_settlement")
            .of(id)
            .called(Name::Number("transfers", id))
            .with("outcomes", outcomes.collect::<Vec<_>>())
            .with("reason", reason.as_str())
            .unusual(Unusual::StockReduced, lost)
            .save(db, session)?;
        Ok(json!({ "id": id, "lines": lines(db, id)? }))
    })
    .await
}

fn post_settlement(
    db: &Connection,
    stock: &mut Stock,
    session: &Session,
    transfer: &Transfer,
    input: &SettledLine,
    reason: &str,
) -> ApiResult<()> {
    let holder = Holder::of(db, input.product_id)?;
    let product = holder.id;
    let qty = holder.pieces(money::check_qty(input.qty)?)?;
    let mut line = Line::find(db, transfer.id, product)?.ok_or_else(ApiError::not_found)?;
    let open = match input.outcome {
        Outcome::AlsoSent | Outcome::Found | Outcome::Miscounted => line.extra(),
        _ => line.missing(),
    };
    if qty > open {
        return Err(ApiError::conflict("more_than_the_difference")
            .with(json!({ "product_id": product, "open_qty": open })));
    }
    let moving = |shop| moving(transfer.id, shop);
    let counted = |shop| Source {
        kind: "count",
        ..moving(shop)
    };
    match input.outcome {
        Outcome::BackToSender => line.arrive(stock, moving(transfer.from), product, qty)?,
        Outcome::LostBySender | Outcome::LostByReceiver => {
            let shop = match input.outcome {
                Outcome::LostBySender => transfer.from,
                _ => transfer.to,
            };
            line.arrive(stock, moving(shop), product, qty)?;
            stock.take(counted(shop), product, qty)?;
        }
        Outcome::AlsoSent => {
            line.send(stock, moving(transfer.from), product, qty)?;
        }
        Outcome::Found => {
            let cost = match stock.has_known_cost(product) {
                true => stock.newest_cost(product, qty)?,
                false => 0,
            };
            let goods = Layers::one(qty, cost);
            stock.put_like(counted(transfer.to), product, product, &goods)?;
            line.received += qty;
        }
        Outcome::Miscounted => line.ignored += qty,
    }
    line.arrive_counted(stock, moving(transfer.to), product)?;
    line.save(db)?;
    let kind = input.outcome.name();
    record(db, session, transfer.id, product, kind, qty, reason)
}

/// Lines with their open differences.
fn lines(db: &Connection, transfer: i64) -> ApiResult<Vec<Value>> {
    Ok(db
        .query(
            "SELECT l.product_id, p.code, p.name, p.sale_unit AS unit, l.requested_qty,
                    l.qty AS sent_qty, l.counted_qty,
                    GREATEST(0, l.left_qty - l.claimed) AS missing_qty,
                    GREATEST(0, l.claimed - l.left_qty) AS extra_qty,
                    l.counted_qty IS NOT NULL
                        AND (l.left_qty > 0 OR l.counted_qty > l.received_qty + l.ignored_qty) AS different
             FROM (SELECT *, GREATEST(0, COALESCE(counted_qty, 0) - received_qty - ignored_qty) AS claimed
                   FROM transfer_lines WHERE transfer_id = $1) l
             JOIN products p ON p.id = l.product_id ORDER BY l.id", [transfer], object)?)
}

#[derive(Deserialize)]
pub struct Filter {
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
    before_id: Option<i64>,
    limit: Option<i64>,
    /// Only transfers with this shop at the other end. For all shops, at either end.
    other_shop_id: Option<i64>,
    /// Only transfers that still need someone, however old.
    #[serde(default)]
    open: bool,
    /// Also those of the program that the shops used before, all of them by date.
    #[serde(default)]
    with_old: bool,
    /// `before_id` is of such an old one.
    #[serde(default)]
    before_old: bool,
}

fn select() -> String {
    format!(
        "SELECT t.id, t.number, t.business_date AS date, t.shop_id AS from_shop_id,
                f.name AS from_shop, t.to_shop_id, d.name AS to_shop,
                CASE WHEN NOT {OPEN} THEN 'done'
                     WHEN EXISTS (SELECT 1 FROM transfer_lines l WHERE l.transfer_id = t.id
                                  AND l.left_qty > 0 AND l.counted_qty IS NULL) THEN 'on_the_way'
                     ELSE 'different' END AS status,
                EXISTS (SELECT 1 FROM transfer_events e WHERE e.transfer_id = t.id AND e.kind = 'counted'
                        GROUP BY e.product_id HAVING COUNT(*) > 1) AS recounted
         FROM transfers t JOIN shops f ON f.id = t.shop_id JOIN shops d ON d.id = t.to_shop_id"
    )
}

/// Transfers sent or received by one shop. An owner who signed in without a shop
/// gets those of all shops.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    app.db
        .read_or_list(filter.with_old, move |db| {
            session.require(Right::Transfer)?;
            let shop = session.shop_or_all(filter.shop_id)?;
            let today = clock::text(clock::today());
            let mut from = checked_date(filter.from.as_deref(), today.clone())?;
            let mut to = checked_date(filter.to.as_deref(), today)?;
            let mut only_open = "";
            if filter.open {
                (from, to) = ("0001-01-01".to_owned(), "9999-12-31".to_owned());
                only_open = "AND t.id IN (SELECT transfer_id FROM transfer_lines
                    WHERE left_qty > 0 OR counted_qty > received_qty + ignored_qty)";
            } else if let Some(shop) = shop {
                from = from.max(session.earliest_visible(db, shop)?);
            }
            let most = history::most(filter.limit);
            // Nothing from before still needs someone here.
            let with_old = filter.with_old && !filter.open && old_records::sees_transfers(&session);
            let mut last = filter.before_id.unwrap_or(i64::MAX);
            let mut mixed = None;
            let (mut place, mut order) = ("t.id < $4 AND $6::DATE IS NULL", "t.id DESC");
            if with_old {
                let (before, old) = (filter.before_id, filter.before_old);
                let start = Mixed::start(
                    db,
                    "transfers",
                    Some("old_records"),
                    to.clone(),
                    before,
                    old,
                )?;
                last = start.new;
                mixed = Some(start);
                (place, order) = (
                    "(t.business_date, t.id) < ($6, $4)",
                    "t.business_date DESC, t.id DESC",
                );
            }
            let mut rows: Vec<Value> = db.query(
                &format!(
                    "{} WHERE ($1::BIGINT IS NULL OR t.shop_id = $1 OR t.to_shop_id = $1)
                       AND (t.business_date BETWEEN $2 AND $3 OR t.last_date BETWEEN $2 AND $3)
                       AND ($5::BIGINT IS NULL
                            OR t.to_shop_id = $5 AND ($1::BIGINT IS NULL OR t.shop_id = $1)
                            OR t.shop_id = $5 AND ($1::BIGINT IS NULL OR t.to_shop_id = $1))
                       AND {place} {only_open}
                     ORDER BY {order} LIMIT {most}",
                    select()
                ),
                params![
                    shop,
                    from,
                    to,
                    last,
                    filter.other_shop_id,
                    mixed.as_ref().map(|mixed| mixed.day.clone())
                ],
                object,
            )?;
            if let Some(mixed) = mixed {
                rows.extend(old_records::transfers(
                    db,
                    shop,
                    filter.other_shop_id,
                    &from,
                    &mixed,
                    most,
                )?);
                rows = history::by_day(rows, most);
            }
            Ok(Json(json!(rows)))
        })
        .await
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            Transfer::require_read(db, &session, id)?;
            let mut shown = db.query_one(&format!("{} WHERE t.id = $1", select()), [id], object)?;
            shown["lines"] = json!(lines(db, id)?);
            let mut events = events(db, id)?;
            if !session.is_owner() {
                // Staff see what was counted and decided, not who did it or why.
                for event in &mut events {
                    event["username"] = Value::Null;
                    event["note"] = Value::Null;
                }
            }
            shown["events"] = json!(events);
            Ok(Json(shown))
        })
        .await
}

fn events(db: &Connection, transfer: i64) -> ApiResult<Vec<Value>> {
    Ok(db.query(
        "SELECT e.product_id, e.kind, e.qty, e.note, u.username, e.created_at
             FROM transfer_events e JOIN users u ON u.id = e.user_id
             WHERE e.transfer_id = $1 ORDER BY e.id",
        [transfer],
        object,
    )?)
}

/// Quantity of every product on its way to each shop, by product and shop.
pub fn all_on_the_way(db: &Connection) -> ApiResult<Asked<'_, ((i64, i64), i64)>> {
    Ok(db.ask(
        "SELECT l.product_id, t.to_shop_id, SUM(l.left_qty)::BIGINT FROM transfer_lines l
         JOIN transfers t ON t.id = l.transfer_id
         WHERE l.left_qty > 0 GROUP BY l.product_id, t.to_shop_id",
        (),
        |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)),
    )?)
}

/// Quantity of some products on its way to each shop, by product and shop.
pub fn on_the_way<'a>(
    db: &'a Connection,
    products: &[i64],
) -> ApiResult<Asked<'a, ((i64, i64), i64)>> {
    Ok(db.ask(
        "SELECT l.product_id, t.to_shop_id, SUM(l.left_qty) FROM transfer_lines l
         JOIN transfers t ON t.id = l.transfer_id
         WHERE l.product_id = ANY($1) AND l.left_qty > 0 GROUP BY l.product_id, t.to_shop_id",
        params![products],
        |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)),
    )?)
}
