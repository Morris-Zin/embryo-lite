//! Goods moving between shops: sent, on the way, counted by the receiver, and settled.
//!
//! The receiver sees what was sent and writes down what arrived. Any difference stays open
//! until a later count explains it, the sender corrects the voucher, or the owner decides
//! what happened.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::links::Holder;
use crate::money;
use crate::parties::{optional, required};
use crate::products::{self, Source};
use crate::rights::Right;
use crate::sales::{check_lines, checked_date, current_cost};
use crate::voids::check_recent;
use crate::vouchers::{next_number, parse, post_once};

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
    let number = next_number(db, shop, "T")?;
    db.execute(
        "INSERT INTO transfers (number, shop_id, to_shop_id, user_id, business_date, last_date)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![number, shop, input.to_shop_id, session.user_id, date],
    )?;
    let id = db.last_insert_rowid();
    let from = Source {
        shop,
        user: session.user_id,
        date: &date,
        kind: "transfer",
        ref_id: Some(id),
    };
    for line in &in_pieces(db, &input.lines)? {
        let nothing_sent = line.qty == 0 && line.requested_qty.is_some();
        let cost = if nothing_sent {
            0
        } else {
            products::stock_out(db, from, line.product_id, money::check_qty(line.qty)?)?
        };
        db.prepare_cached(
            "INSERT INTO transfer_lines (transfer_id, product_id, requested_qty, qty, left_qty, left_cents)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
        )?
        .execute(params![id, line.product_id, line.requested_qty, line.qty, cost])?;
    }
    Ok(json!({ "id": id, "number": number }))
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
            "SELECT t.id, t.shop_id, t.to_shop_id, t.business_date, t.last_date, {OPEN} FROM transfers t WHERE t.id = ?1"
        );
        db.prepare_cached(&sql)?
            .query_row([id], |row| {
                Ok(Self {
                    id: row.get(0)?,
                    from: row.get(1)?,
                    to: row.get(2)?,
                    date: row.get(3)?,
                    last_date: row.get(4)?,
                    open: row.get(5)?,
                })
            })
            .optional()?
            .ok_or_else(ApiError::not_found)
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
            "UPDATE transfers SET last_date = ?2 WHERE id = ?1",
            params![self.id, date],
        )?;
        Ok(())
    }
}

struct Line {
    id: i64,
    sent: i64,
    left: i64,
    left_cents: i64,
    counted: Option<i64>,
    received: i64,
    ignored: i64,
}

impl Line {
    fn find(db: &Connection, transfer: i64, product: i64) -> ApiResult<Option<Self>> {
        Ok(db
            .prepare_cached(
                "SELECT id, qty, left_qty, left_cents, counted_qty, received_qty, ignored_qty
                 FROM transfer_lines WHERE transfer_id = ?1 AND product_id = ?2",
            )?
            .query_row([transfer, product], |row| {
                Ok(Self {
                    id: row.get(0)?,
                    sent: row.get(1)?,
                    left: row.get(2)?,
                    left_cents: row.get(3)?,
                    counted: row.get(4)?,
                    received: row.get(5)?,
                    ignored: row.get(6)?,
                })
            })
            .optional()?)
    }

    /// Goods that are not on the voucher yet get a line of their own.
    fn find_or_add(db: &Connection, transfer: i64, product: i64) -> ApiResult<Self> {
        db.prepare_cached(
            "INSERT INTO transfer_lines (transfer_id, product_id, qty, left_qty, left_cents)
             VALUES (?1, ?2, 0, 0, 0) ON CONFLICT DO NOTHING",
        )?
        .execute([transfer, product])?;
        Self::find(db, transfer, product)?.ok_or_else(ApiError::not_found)
    }

    /// Counted goods that are not in stock yet and that nobody has explained.
    fn claimed(&self) -> i64 {
        (self.counted.unwrap_or(0) - self.received - self.ignored).max(0)
    }

    /// Only goods beyond what was sent can be ignored. A lower count, or more goods sent,
    /// takes that back, so a later higher count is noticed again.
    fn forget_ignored(&mut self) {
        let beyond_sent = self.counted.unwrap_or(0) - self.received - self.left;
        self.ignored = self.ignored.min(beyond_sent.max(0));
    }

    /// Counted goods beyond everything that was sent.
    fn extra(&self) -> i64 {
        (self.claimed() - self.left).max(0)
    }

    /// Goods on the way that the count does not cover.
    fn missing(&self) -> i64 {
        (self.left - self.claimed()).max(0)
    }

    /// Puts counted goods into stock, up to what was sent.
    fn arrive_counted(&mut self, db: &Connection, here: Source, product: i64) -> ApiResult<()> {
        let qty = self.claimed().min(self.left);
        self.arrive(db, here, product, qty)?;
        self.received += qty;
        Ok(())
    }

    /// Takes goods off the road and into a shop, with their share of the cost.
    fn arrive(&mut self, db: &Connection, to: Source, product: i64, qty: i64) -> ApiResult<()> {
        if qty == 0 {
            return Ok(());
        }
        let cost = money::share(self.left_cents, qty, self.left);
        self.left -= qty;
        self.left_cents -= cost;
        products::stock_in(db, to, product, qty, cost)
    }

    /// Takes more goods out of the sender's stock and puts them on the way.
    fn send(&mut self, db: &Connection, from: Source, product: i64, qty: i64) -> ApiResult<()> {
        self.left_cents += products::stock_out(db, from, product, qty)?;
        self.left += qty;
        self.sent += qty;
        Ok(())
    }

    fn save(&self, db: &Connection) -> ApiResult<()> {
        db.prepare_cached(
            "UPDATE transfer_lines SET left_qty = ?2, left_cents = ?3, counted_qty = ?4,
                 received_qty = ?5, ignored_qty = ?6, qty = ?7 WHERE id = ?1",
        )?
        .execute(params![
            self.id,
            self.left,
            self.left_cents,
            self.counted,
            self.received,
            self.ignored,
            self.sent
        ])?;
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
    db.prepare_cached(
        "INSERT INTO transfer_events (transfer_id, product_id, kind, qty, note, user_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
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
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::Transfer)?;
        let transfer = Transfer::load(db, id)?;
        if transfer.to != session.shop()? {
            return Err(ApiError::not_found());
        }
        transfer.check_visible(db, session, transfer.to)?;
        let counted = counted_in_pieces(db, id, &input.lines)?;
        let note = optional(Some(&input.note), 500)?.unwrap_or_default();
        let date = clock::text(clock::today());
        let here = Source {
            shop: transfer.to,
            user: session.user_id,
            date: &date,
            kind: "transfer",
            ref_id: Some(id),
        };
        for line in &counted {
            post_count(db, session, here, line, &note)?;
        }
        let forgotten: Vec<i64> = db
            .prepare_cached(
                "SELECT product_id FROM transfer_lines
                 WHERE transfer_id = ?1 AND counted_qty IS NULL AND left_qty > 0 ORDER BY id",
            )?
            .query_map([id], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        if !forgotten.is_empty() {
            // Not counted is not the same as none arrived.
            return Err(
                ApiError::invalid("count_missing").with(json!({ "product_ids": forgotten }))
            );
        }
        transfer.touch(db, &date)?;
        Ok(json!({ "id": id, "lines": lines(db, id)? }))
    })
    .await
}

fn post_count(
    db: &Connection,
    session: &Session,
    here: Source,
    input: &CountLine,
    note: &str,
) -> ApiResult<()> {
    let transfer = here.ref_id.unwrap_or_default();
    let product = input.product_id;
    let mut line = Line::find_or_add(db, transfer, product)?;
    if input.qty < line.received {
        // They are in stock and may be sold. A stock count corrects that instead.
        return Err(ApiError::conflict("already_received").with(json!({ "product_id": product })));
    }
    line.counted = Some(input.qty);
    line.forget_ignored();
    line.arrive_counted(db, here, product)?;
    line.save(db)?;
    record(db, session, transfer, product, "counted", input.qty, note)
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
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::Transfer)?;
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
        for line in &counted_in_pieces(db, id, &input.lines)? {
            post_correction(db, session, &transfer, &date, line, &note)?;
        }
        transfer.touch(db, &date)?;
        Ok(json!({ "id": id, "lines": lines(db, id)? }))
    })
    .await
}

fn post_correction(
    db: &Connection,
    session: &Session,
    transfer: &Transfer,
    date: &str,
    input: &CountLine,
    note: &str,
) -> ApiResult<()> {
    let product = input.product_id;
    let mut line = Line::find_or_add(db, transfer.id, product)?;
    let moving = |shop| Source {
        shop,
        user: session.user_id,
        date,
        kind: "transfer",
        ref_id: Some(transfer.id),
    };
    if input.qty >= line.sent {
        let more = input.qty - line.sent;
        if more > 0 {
            line.send(db, moving(transfer.from), product, more)?;
            line.forget_ignored();
            line.arrive_counted(db, moving(transfer.to), product)?;
        }
    } else {
        let fewer = line.sent - input.qty;
        if fewer > line.left {
            // The other shop has them already, or the owner decided what happened.
            return Err(ApiError::conflict("already_received")
                .with(json!({ "product_id": product, "lowest_qty": line.sent - line.left })));
        }
        line.arrive(db, moving(transfer.from), product, fewer)?;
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
        let transfer = Transfer::load(db, id)?;
        check_lines(&input.lines)?;
        for line in &input.lines {
            post_settlement(db, session, &transfer, line, &reason)?;
        }
        transfer.touch(db, &clock::text(clock::today()))?;
        Ok(json!({ "id": id, "lines": lines(db, id)? }))
    })
    .await
}

fn post_settlement(
    db: &Connection,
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
    let date = clock::text(clock::today());
    let moving = |shop| Source {
        shop,
        user: session.user_id,
        date: &date,
        kind: "transfer",
        ref_id: Some(transfer.id),
    };
    let counted = |shop| Source {
        kind: "count",
        ref_id: None,
        ..moving(shop)
    };
    match input.outcome {
        Outcome::BackToSender => line.arrive(db, moving(transfer.from), product, qty)?,
        Outcome::LostBySender | Outcome::LostByReceiver => {
            let shop = match input.outcome {
                Outcome::LostBySender => transfer.from,
                _ => transfer.to,
            };
            line.arrive(db, moving(shop), product, qty)?;
            products::stock_out(db, counted(shop), product, qty)?;
        }
        Outcome::AlsoSent => {
            line.send(db, moving(transfer.from), product, qty)?;
        }
        Outcome::Found => {
            let cost = current_cost(db, transfer.to, product, qty)?;
            products::stock_in(db, counted(transfer.to), product, qty, cost)?;
            line.received += qty;
        }
        Outcome::Miscounted => line.ignored += qty,
    }
    line.arrive_counted(db, moving(transfer.to), product)?;
    line.save(db)?;
    let kind = input.outcome.name();
    record(db, session, transfer.id, product, kind, qty, reason)
}

/// Lines with their open differences.
fn lines(db: &Connection, transfer: i64) -> ApiResult<Vec<Value>> {
    Ok(db
        .prepare_cached(
            "SELECT l.product_id, p.code, p.name, p.sale_unit AS unit, l.requested_qty,
                    l.qty AS sent_qty, l.counted_qty,
                    MAX(0, l.left_qty - l.claimed) AS missing_qty,
                    MAX(0, l.claimed - l.left_qty) AS extra_qty,
                    l.counted_qty IS NOT NULL
                        AND (l.left_qty > 0 OR l.counted_qty > l.received_qty + l.ignored_qty) AS different
             FROM (SELECT *, MAX(0, COALESCE(counted_qty, 0) - received_qty - ignored_qty) AS claimed
                   FROM transfer_lines WHERE transfer_id = ?1) l
             JOIN products p ON p.id = l.product_id ORDER BY l.id",
        )?
        .query_map([transfer], object)?
        .collect::<Result<_, _>>()?)
}

#[derive(Deserialize)]
pub struct Filter {
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
    before_id: Option<i64>,
    /// Only transfers that still need someone, however old.
    #[serde(default)]
    open: bool,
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

/// Transfers sent or received by one shop. The owner can ask for the open ones of all shops.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            session.require(Right::Transfer)?;
            let everywhere = filter.open
                && session.is_owner()
                && filter.shop_id.is_none()
                && session.shop().is_err();
            let shop = match everywhere {
                true => None,
                false => Some(session.readable_shop(filter.shop_id)?),
            };
            let today = clock::text(clock::today());
            let mut from = checked_date(filter.from.as_deref(), today.clone())?;
            let mut to = checked_date(filter.to.as_deref(), today)?;
            let mut only_open = "";
            if filter.open {
                (from, to) = (String::new(), "9999-12-31".to_owned());
                only_open = "AND t.id IN (SELECT transfer_id FROM transfer_lines
                    WHERE left_qty > 0 OR counted_qty > received_qty + ignored_qty)";
            } else if let Some(shop) = shop {
                from = from.max(session.earliest_visible(db, shop)?);
            }
            let rows: Vec<Value> = db
                .prepare_cached(&format!(
                    "{} WHERE (?1 IS NULL OR t.shop_id = ?1 OR t.to_shop_id = ?1)
                       AND (t.business_date BETWEEN ?2 AND ?3 OR t.last_date BETWEEN ?2 AND ?3)
                       AND t.id < ?4 {only_open}
                     ORDER BY t.id DESC LIMIT 100",
                    select()
                ))?
                .query_map(
                    params![shop, from, to, filter.before_id.unwrap_or(i64::MAX)],
                    object,
                )?
                .collect::<Result<_, _>>()?;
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
            session.require(Right::Transfer)?;
            let transfer = Transfer::load(db, id)?;
            let mine = [transfer.from, transfer.to]
                .into_iter()
                .find(|shop| session.readable_shop(Some(*shop)).is_ok())
                .ok_or_else(ApiError::not_found)?;
            transfer.check_visible(db, &session, mine)?;
            let mut shown = db
                .prepare_cached(&format!("{} WHERE t.id = ?1", select()))?
                .query_row([id], object)?;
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
    Ok(db
        .prepare_cached(
            "SELECT e.product_id, e.kind, e.qty, e.note, u.username, e.created_at
             FROM transfer_events e JOIN users u ON u.id = e.user_id
             WHERE e.transfer_id = ?1 ORDER BY e.id",
        )?
        .query_map([transfer], object)?
        .collect::<Result<_, _>>()?)
}

/// Quantity of one product on its way to each shop.
pub fn on_the_way(db: &Connection, product: i64) -> ApiResult<BTreeMap<i64, i64>> {
    Ok(db
        .prepare_cached(
            "SELECT t.to_shop_id, SUM(l.left_qty) FROM transfer_lines l
             JOIN transfers t ON t.id = l.transfer_id
             WHERE l.product_id = ?1 AND l.left_qty > 0 GROUP BY t.to_shop_id",
        )?
        .query_map([product], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?)
}
