//! Changes of a sale that staff ask for and somebody trusted allows with one click.
//!
//! Whoever sold the goods knows what is wrong, so they say what the sale should be. Until it is
//! allowed nothing changes. Then what is less comes back as a return of that sale, and what is
//! more or has another price is sold with a new one, both today. The first sale stays as it was
//! printed, and no earlier day changes.
//!
//! What comes back is taken off this sale itself and not off the customer's oldest debt, as with
//! other returns: the customer never got these goods, or never wanted them.

use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Unusual};
use crate::ahead;
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::links;
use crate::parties::optional;
use crate::rights::Right;
use crate::sales::{
    self, Agreed, LinkedLine, MAX_LINES, Mended, Moment, NewSale, Refund, Settled, When,
};
use crate::sent;
use crate::voids::check_recent;
use crate::vouchers::{hold_numbers, parse, post_once};

/// Days in which goods that nobody found are worth counting.
const NOT_FOUND_DAYS: i64 = 30;
/// Days, with the first one, in which an answer can be read at least, however short the history of
/// the shop is. Somebody may have to hand back money, and does not work every day.
const ANSWER_DAYS: i64 = 3;

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Reason {
    /// The customer does not want them any more.
    ChangedMind,
    /// The computer had them, and the shelf did not.
    NotFound,
    TypedWrong,
    Other,
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Self::ChangedMind => "changed_mind",
            Self::NotFound => "not_found",
            Self::TypedWrong => "typed_wrong",
            Self::Other => "other",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wish {
    sale_id: i64,
    reason: Reason,
    /// In their own words. Needed when no reason fits.
    note: Option<String>,
    /// What comes off the lines of the sale.
    #[serde(default)]
    less: Vec<Less>,
    /// How money for it goes back. Left out: in cash.
    refund_method_id: Option<i64>,
    /// What is sold instead or on top.
    more: Option<NewSale>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Less {
    sale_line_id: i64,
    qty: i64,
    /// How many had come back when they looked.
    seen_returned_qty: i64,
}

/// `more` as it is kept.
#[derive(Deserialize, Serialize)]
struct Added {
    sale: NewSale,
    /// About the price of each line when they asked. The first sale counts as a list.
    settled: Vec<Settled>,
    /// The goods and how many of them the code of each line held.
    packs: Vec<(i64, i64)>,
}

/// Goods that come off a sale at one price.
struct Off {
    product: i64,
    price: i64,
    foc: bool,
    /// The goods and how many of them were in one when it was sold.
    pack: (i64, i64),
    qty: i64,
}

/// What the new sale may repeat of the first one, although it is not on the list. That is only for
/// goods that come off it and for the same customer, or one special price would open the list for
/// everybody. A code that holds other goods or more pieces by now is not the same.
fn repeated(
    db: &Connection,
    sale: i64,
    less: &[(i64, i64)],
    more: &NewSale,
    moment: Moment,
) -> ApiResult<When> {
    let (lines, taken): (Vec<i64>, Vec<i64>) = less.iter().copied().unzip();
    let off: Vec<Off> = db.query(
        "SELECT l.product_id, l.unit_price_cents, l.foc,
                COALESCE(l.stock_product_id, l.product_id), l.units, SUM(b.qty)::BIGINT
         FROM UNNEST($2::BIGINT[], $3::BIGINT[]) AS b(line, qty)
             JOIN sale_lines l ON l.id = b.line
         WHERE l.sale_id = $1 GROUP BY 1, 2, 3, 4, 5",
        params![sale, lines, taken],
        |row| {
            Ok(Off {
                product: row.get(0)?,
                price: row.get(1)?,
                foc: row.get(2)?,
                pack: (row.get(3)?, row.get(4)?),
                qty: row.get(5)?,
            })
        },
    )?;
    let asked = |product: i64, price: Option<i64>| {
        let lines = more.lines.iter().filter(|line| {
            line.product_id == product
                && price.is_none_or(|price| !line.foc && line.unit_price_cents == Some(price))
        });
        lines.map(|line| line.qty).fold(0, i64::saturating_add)
    };
    let customer: Option<i64> = db.query_one(
        "SELECT customer_id FROM sales WHERE id = $1",
        [sale],
        |row| row.get(0),
    )?;
    let products: Vec<i64> = off.iter().map(|line| line.product).collect();
    let codes = links::codes(db, &products)?;
    let same_pack = |line: &Off| {
        let code = codes.get(&line.product);
        code.is_some_and(|code| pack(code) == line.pack)
    };
    let agreed = off.iter().filter(|line| {
        !line.foc
            && customer == more.customer_id
            && same_pack(line)
            && asked(line.product, Some(line.price)) <= line.qty
    });
    // The owner heard of this price with the first sale.
    let agreed = agreed.map(|line| Agreed {
        product: line.product,
        price: line.price,
        full: line.price,
    });
    let had = products.iter().copied().filter(|product| {
        let same = (off.iter()).filter(|line| line.product == *product && same_pack(line));
        asked(*product, None) <= same.map(|line| line.qty).sum()
    });
    Ok(When {
        agreed: agreed.collect(),
        had: had.collect(),
        ..When::at(moment)
    })
}

pub async fn ask(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    // Read again below, because the prices are written into it.
    parse::<Wish>(&body)?;
    let sent = body.clone();
    post_once(
        &app,
        session,
        &headers,
        "correction",
        body,
        move |db, session| {
            session.require(Right::Sell)?;
            let mut wish: Wish = parse(&sent)?;
            let note = optional(wish.note.as_deref(), 500)?;
            if wish.reason == Reason::Other && note.is_none() {
                return Err(ApiError::invalid("reason_required"));
            }
            lock::keep_links(db)?;
            // A correction that is just being approved changes what can still come off.
            lock::row(db, "sales", wish.sale_id)?;
            let sale = sales::to_mend(db, session, wish.sale_id)?;
            check_less(db, wish.sale_id, &wish.less)?;
            let added = match wish.more.take() {
                Some(more) => Some(check_more(db, session, &sale, &wish, more)?),
                None if wish.less.is_empty() => return Err(ApiError::invalid("nothing_to_change")),
                None => None,
            };
            check_method(db, wish.refund_method_id)?;
            let id: Option<i64> = db.query_opt(
            "INSERT INTO corrections (sale_id, user_id, business_date, created_at, reason, note,
                                      refund_method_id, added)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8::TEXT::JSON)
             ON CONFLICT (sale_id) WHERE status = 'open' DO NOTHING RETURNING id",
            params![
                wish.sale_id,
                session.user_id,
                clock::text(clock::today()),
                clock::now(),
                wish.reason.name(),
                note.unwrap_or_default(),
                wish.refund_method_id,
                added
            ],
            |row| row.get(0),
        )?;
            let Some(id) = id else {
                return Err(already_asked(db, wish.sale_id)?);
            };
            let column = |of: fn(&Less) -> i64| wish.less.iter().map(of).collect::<Vec<i64>>();
            db.execute(
                "INSERT INTO correction_lines (correction_id, sale_line_id, qty, seen_returned_qty)
                 SELECT $1, l.id, COALESCE(b.qty, 0), l.returned_qty
                 FROM sale_lines l
                     LEFT JOIN UNNEST($3::BIGINT[], $4::BIGINT[]) AS b(line, qty) ON b.line = l.id
                 WHERE l.sale_id = $2",
                params![
                    id,
                    wish.sale_id,
                    column(|it| it.sale_line_id),
                    column(|it| it.qty)
                ],
            )?;
            Did::new("correction_asked")
                .of(id)
                .at(sale.shop)
                .numbered(&sale.number)
                .with("reason", wish.reason.name())
                .with("note", text_of(&wish.note))
                .save(db, session)?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

/// Says who, because whoever may see the sale can talk to them.
fn already_asked(db: &Connection, sale: i64) -> ApiResult<ApiError> {
    let who: Option<String> = db.query_opt(
        "SELECT u.username FROM corrections c JOIN users u ON u.id = c.user_id
         WHERE c.sale_id = $1 AND c.status = 'open'",
        [sale],
        |row| row.get(0),
    )?;
    Ok(ApiError::conflict("already_asked").with(json!({ "asked_by": who })))
}

fn text_of(note: &Option<String>) -> String {
    note.as_deref().unwrap_or_default().trim().to_owned()
}

/// Each line belongs to the sale and has that many left.
fn check_less(db: &Connection, sale: i64, less: &[Less]) -> ApiResult<()> {
    if less.len() > MAX_LINES {
        return Err(ApiError::invalid("invalid_line_count"));
    }
    for (place, line) in less.iter().enumerate() {
        crate::money::check_qty(line.qty)?;
        if less[..place]
            .iter()
            .any(|it| it.sale_line_id == line.sale_line_id)
        {
            return Err(ApiError::invalid("line_repeated"));
        }
        let (sold, returned): (i64, i64) = db
            .query_opt(
                "SELECT qty, returned_qty FROM sale_lines WHERE id = $1 AND sale_id = $2",
                [line.sale_line_id, sale],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .ok_or_else(ApiError::not_found)?;
        if returned != line.seen_returned_qty {
            return Err(ApiError::conflict("returned_changed").with(
                json!({ "sale_line_id": line.sale_line_id, "seen_returned_qty": returned }),
            ));
        }
        if line.qty > sold - returned {
            return Err(ApiError::conflict("returned_more_than_sold").with(
                json!({ "sale_line_id": line.sale_line_id, "returnable": sold - returned }),
            ));
        }
    }
    Ok(())
}

/// Money can go this way at the moment.
fn check_method(db: &Connection, method: Option<i64>) -> ApiResult<()> {
    let known = "SELECT 1 FROM payment_methods WHERE id = $1 AND active AND NOT box";
    match method {
        Some(id) if !db.exists(known, [id])? => {
            Err(ApiError::invalid("unknown_reference").with(json!({ "method_id": id })))
        }
        _ => Ok(()),
    }
}

/// What is asked for on top, ready to be kept.
fn check_more(
    db: &Connection,
    session: &Session,
    sale: &Mended,
    wish: &Wish,
    mut more: NewSale,
) -> ApiResult<String> {
    // These belong to a sale that is made at once.
    if more.parked_id.is_some() || more.order_id.is_some() || !more.photos.is_empty() {
        return Err(ApiError::invalid("invalid_request"));
    }
    // JSON can hold what a text in the database cannot.
    if more.remark.as_deref().is_some_and(|it| it.contains('\0')) {
        return Err(ApiError::invalid("invalid_text"));
    }
    more.remark = optional(more.remark.as_deref(), 500)?;
    if let Some(customer) = more.customer_id
        && !db.exists("SELECT 1 FROM customers WHERE id = $1", [customer])?
    {
        return Err(ApiError::invalid("unknown_reference"));
    }
    // Apps that do not know of the salesperson leave them out, and the first sale had one.
    more.salesperson_id = more.salesperson_id.or(sale.salesperson);
    if let Some(person) = more.salesperson_id
        && !db.exists("SELECT 1 FROM people WHERE id = $1", [person])?
    {
        return Err(ApiError::invalid("unknown_reference"));
    }
    for part in &more.payments {
        check_method(db, part.method_id)?;
    }
    let less: Vec<(i64, i64)> = (wish.less.iter())
        .map(|line| (line.sale_line_id, line.qty))
        .collect();
    let when = repeated(db, wish.sale_id, &less, &more, Moment::now())?;
    let there = session.allowing(session.user_id, sale.shop);
    let settled = sales::settle_prices(db, &there, &mut more, &when)?;
    let packs = packs_of(db, &more)?;
    let added = Added {
        sale: more,
        settled,
        packs,
    };
    serde_json::to_string(&added).map_err(ApiError::internal)
}

fn pack(code: &links::Code) -> (i64, i64) {
    (code.holder.id, code.holder.units)
}

/// What the code of each line holds now.
fn packs_of(db: &Connection, sale: &NewSale) -> ApiResult<Vec<(i64, i64)>> {
    let products: Vec<i64> = sale.lines.iter().map(|line| line.product_id).collect();
    let codes = links::codes(db, &products)?;
    let packs = products.iter().map(|id| codes.get(id).map(pack));
    let packs: Option<Vec<_>> = packs.collect();
    packs.ok_or_else(|| ApiError::invalid("unknown_reference"))
}

/// What may be on the new sale although the list has something else by now.
fn terms(
    db: &Connection,
    asked: &Asked,
    less: &[LinkedLine],
    added: &Added,
    moment: Moment,
) -> ApiResult<When> {
    let less: Vec<(i64, i64)> = (less.iter())
        .map(|line| (line.sale_line_id, line.qty))
        .collect();
    let mut when = repeated(db, asked.sale_id, &less, &added.sale, moment)?;
    // These were settled when they asked. Free goods say nothing about a price.
    when.agreed = (added.sale.lines.iter().zip(&added.settled))
        .filter(|(line, settled)| settled.listed && !line.foc)
        .filter_map(|(line, settled)| {
            Some(Agreed {
                product: line.product_id,
                price: line.unit_price_cents?,
                full: settled.full,
            })
        })
        .collect();
    // By line, because two lines of one product at one price may have been two prices of the list.
    when.full = added.settled.iter().map(|it| it.full).collect();
    Ok(when)
}

/// Refuses what was changed so much since they asked that nobody can approve it any more.
/// `refund` is the money that would go back.
fn still_possible(
    db: &Connection,
    asked: &Asked,
    less: &[LinkedLine],
    refund: i64,
) -> ApiResult<()> {
    if refund != 0 {
        check_method(db, asked.refund_method)?;
    }
    let Some(added) = &asked.added else {
        return Ok(());
    };
    for part in &added.sale.payments {
        check_method(db, part.method_id)?;
    }
    let had = terms(db, asked, less, added, Moment::now())?.had;
    let products: Vec<i64> = (added.sale.lines.iter())
        .map(|line| line.product_id)
        .collect();
    let codes = links::codes(db, &products)?;
    for (product, was) in products.iter().zip(&added.packs) {
        let code = codes
            .get(product)
            .ok_or_else(|| ApiError::unknown_product(*product))?;
        let detail = json!({ "product_id": product });
        if !code.active && !had.contains(product) {
            return Err(ApiError::invalid("product_off_sale").with(detail));
        }
        // The price was for what was in it.
        if pack(code) != *was {
            return Err(ApiError::conflict("pack_changed").with(detail));
        }
    }
    Ok(())
}

/// One that was asked for.
struct Asked {
    sale_id: i64,
    asker: i64,
    shop: i64,
    status: String,
    reason: String,
    refund_method: Option<i64>,
    added: Option<Added>,
}

impl Asked {
    fn read(db: &Connection, id: i64) -> ApiResult<Self> {
        let (asked, added) = db
            .query_opt(
                "SELECT c.sale_id, c.user_id, s.shop_id, c.status, c.reason, c.refund_method_id, c.added
                 FROM corrections c JOIN sales s ON s.id = c.sale_id WHERE c.id = $1",
                [id],
                |row| {
                    let asked = Self {
                        sale_id: row.get(0)?,
                        asker: row.get(1)?,
                        shop: row.get(2)?,
                        status: row.get(3)?,
                        reason: row.get(4)?,
                        refund_method: row.get(5)?,
                        added: None,
                    };
                    Ok((asked, row.get::<Option<Value>>(6)?))
                },
            )?
            .ok_or_else(ApiError::not_found)?;
        let added = added.map(serde_json::from_value).transpose();
        Ok(Self {
            added: added.map_err(ApiError::internal)?,
            ..asked
        })
    }

    /// Refuses when somebody answered it already.
    fn check_open(&self) -> ApiResult<()> {
        match self.status.as_str() {
            "open" => Ok(()),
            status => Err(ApiError::conflict("already_answered").with(json!({ "status": status }))),
        }
    }
}

/// Whether this person answers requests about sales of this shop. They need not be signed in
/// there, because one person can do it for several shops.
fn answers_for(db: &Connection, session: &Session, shop: i64) -> ApiResult<bool> {
    Ok(session.is_owner()
        || session.may(Right::FixRecentVouchers)
            && db.exists(
                "SELECT 1 FROM user_shops WHERE user_id = $1 AND shop_id = $2",
                [session.user_id, shop],
            )?)
}

/// Finds a request that this person may answer.
fn to_answer(db: &Connection, session: &Session, id: i64) -> ApiResult<Asked> {
    session.require(Right::FixRecentVouchers)?;
    let asked = Asked::read(db, id)?;
    match answers_for(db, session, asked.shop)? {
        true => Ok(asked),
        false => Err(ApiError::not_found()),
    }
}

fn less_of(db: &Connection, id: i64) -> ApiResult<Vec<LinkedLine>> {
    Ok(db.query(
        "SELECT sale_line_id, qty, seen_returned_qty FROM correction_lines
         WHERE correction_id = $1 AND qty > 0 ORDER BY sale_line_id",
        [id],
        |row| {
            Ok(LinkedLine {
                sale_line_id: row.get(0)?,
                qty: row.get(1)?,
                seen_returned_qty: row.get(2)?,
                broken: false,
            })
        },
    )?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    /// How much money the screen said would go back to the customer.
    seen_refund_cents: i64,
}

/// Makes the change. It is all there or nothing is.
pub async fn approve(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Approval = parse(&body)?;
    let route = format!("correction-approve/{id}");
    let lookups = app.lookups.clone();
    post_once(&app, session, &headers, &route, body, move |db, session| {
        let asked = to_answer(db, session, id)?;
        // The new voucher can be for somebody else, who may have paid ahead.
        let added = asked.added.as_ref();
        let other = added.and_then(|added| added.sale.customer_id);
        sales::lock_buyers(db, asked.sale_id, other)?;
        let order = lock_order(db, asked.sale_id)?;
        lock::keep_links(db)?;
        lock::row(db, "corrections", id)?;
        lock::row(db, "sales", asked.sale_id)?;
        // Somebody may have answered it while this waited.
        let asked = to_answer(db, session, id)?;
        asked.check_open()?;
        // One day for all of it, or the money given back and taken again would be missing from one
        // day's cash and too much in the next.
        let moment = Moment::now();
        let sale = sales::mended(db, asked.sale_id)?;
        check_recent(session, &sale.date)?;
        let less = less_of(db, id)?;
        still_possible(db, &asked, &less, input.seen_refund_cents)?;
        lock_goods(db, &asked, &less)?;
        hold_numbers(db, sale.shop, &["R", "RT", "S"])?;
        let poster = session.allowing(asked.asker, sale.shop).with(&[
            Right::Sell,
            Right::TakeReturns,
            Right::TakeOldReturns,
            Right::SeeAllVouchers,
        ]);

        let mut did = Did::new("correction_done")
            .of(id)
            .at(sale.shop)
            .numbered(&sale.number)
            .with("reason", asked.reason.as_str())
            .unusual(Unusual::Undone, true);
        let (mut back, mut sold, mut kept) = (Value::Null, Value::Null, 0);
        if !less.is_empty() {
            let refund = Refund {
                // One that is not used any more does not matter where no money goes back.
                method: asked.refund_method.filter(|_| input.seen_refund_cents != 0),
                seen: Some(input.seen_refund_cents),
                only_this_sale: true,
                keep_rest: false,
                allowed: Some(moment.clone()),
            };
            let (answer, part) =
                sales::post_linked_return(db, &poster, &lookups, asked.sale_id, &less, refund)?;
            kept = answer["ahead_cents"].as_i64().unwrap_or(0);
            did = did
                .also(&part)
                .with("ahead_cents", (kept > 0).then_some(kept))
                .with("returned_cents", answer["total_cents"].clone())
                .with("refund_cents", answer["refund_cents"].clone());
            back = answer;
        } else if input.seen_refund_cents != 0 {
            let now = json!({ "seen_refund_cents": 0 });
            return Err(ApiError::conflict("refund_changed").with(now));
        }
        if let Some(added) = &asked.added {
            let when = terms(db, &asked, &less, added, moment.clone())?;
            let (answer, part) = sales::sell(db, &poster, &added.sale, &when)?;
            did = did
                .also(&part)
                .with("sold_cents", answer["total_cents"].clone())
                .with("new_number", answer["number"].clone());
            if let (Some((order, buyer)), Some(new)) = (order, answer["id"].as_i64())
                && (buyer.is_none() || buyer == added.sale.customer_id)
            {
                sent::join(db, order, new)?;
            }
            sold = answer;
        }
        // What the new sale left of it pays the customer's other debts.
        if kept > 0
            && let Some(customer) = sale.customer
        {
            ahead::settle(db, customer)?;
        }
        answered(db, session, id, ("approved", ""), (&back, &sold), &moment)?;
        if asked.reason == Reason::NotFound.name() {
            write_not_found(db, id, sale.shop, &moment)?;
        }
        did.with("asked_by", name_of(db, asked.asker)?)
            .save(db, session)?;
        Ok(json!({
            "id": id,
            "status": "approved",
            "return_id": back["id"], "return_number": back["number"],
            "returned_cents": back["total_cents"].as_i64().unwrap_or(0),
            "refund_cents": back["refund_cents"].as_i64().unwrap_or(0),
            "ahead_cents": kept,
            "new_sale_id": sold["id"], "new_sale_number": sold["number"],
            "sold_cents": sold["total_cents"].as_i64().unwrap_or(0),
            "paid_cents": sold["paid_cents"].as_i64().unwrap_or(0),
        }))
    })
    .await
}

/// The order that the sale belongs to with its customer, so that nobody changes it meanwhile.
fn lock_order(db: &Connection, sale: i64) -> ApiResult<Option<(i64, Option<i64>)>> {
    let find = || {
        db.query_opt(
            "SELECT o.id, o.customer_id FROM order_sales j JOIN orders o ON o.id = j.order_id
             WHERE j.sale_id = $1",
            [sale],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    };
    let mut found: Option<(i64, Option<i64>)> = find()?;
    while let Some((order, _)) = found {
        lock::row(db, "orders", order)?;
        // Somebody may have taken the sale off the order while this waited.
        found = find()?;
        if found.is_none_or(|(now, _)| now == order) {
            break;
        }
    }
    Ok(found)
}

/// Puts what nobody found on the list of goods to count.
fn write_not_found(db: &Connection, id: i64, shop: i64, moment: &Moment) -> ApiResult<()> {
    db.execute(
        "INSERT INTO not_found_goods (correction_id, shop_id, product_id, stock_product_id, qty,
                                      business_date, created_at)
         SELECT $1, $2, l.product_id, COALESCE(l.stock_product_id, l.product_id), l.qty, $3, $4
         FROM corrections c JOIN sale_return_lines l ON l.return_id = c.return_id
         WHERE c.id = $1 ORDER BY l.id",
        params![id, shop, moment.date, moment.at],
    )?;
    Ok(())
}

/// Somebody counted the stock of these products, so nobody has to look for them any more. The
/// stock must be locked.
pub fn counted(db: &Connection, shop: i64, products: &[i64]) -> ApiResult<()> {
    db.execute(
        "UPDATE not_found_goods n SET counted = TRUE FROM products p
         WHERE p.id = n.stock_product_id AND n.shop_id = $1 AND NOT n.counted
           AND COALESCE(p.base_product_id, p.id) = ANY($2)",
        params![shop, products],
    )?;
    Ok(())
}

/// The stock of everything that comes back and is sold, before the number of either voucher.
fn lock_goods(db: &Connection, asked: &Asked, less: &[LinkedLine]) -> ApiResult<()> {
    let added = asked.added.iter().flat_map(|added| &added.sale.lines);
    let added: Vec<i64> = added.map(|line| line.product_id).collect();
    let holders: Vec<i64> = db.query(
        "SELECT UNNEST(ARRAY[p.id, COALESCE(p.base_product_id, p.id)]) FROM products p
         WHERE p.id = ANY($1)",
        [added],
        |row| row.get(0),
    )?;
    sales::lock_return_stock(db, asked.sale_id, less, holders)?;
    Ok(())
}

fn name_of(db: &Connection, user: i64) -> ApiResult<String> {
    Ok(
        db.query_one("SELECT username FROM users WHERE id = $1", [user], |row| {
            row.get(0)
        })?,
    )
}

fn answered(
    db: &Connection,
    session: &Session,
    id: i64,
    (status, answer): (&str, &str),
    (back, sold): (&Value, &Value),
    moment: &Moment,
) -> ApiResult<()> {
    db.execute(
        "UPDATE corrections SET status = $2, answered_by = $3, answered_at = $4, answer = $5,
                                return_id = $6, new_sale_id = $7, paid_cents = $8, answered_on = $9
         WHERE id = $1",
        params![
            id,
            status,
            session.user_id,
            moment.at,
            answer,
            back["id"].as_i64(),
            sold["id"].as_i64(),
            sold["paid_cents"].as_i64().unwrap_or(0),
            moment.date
        ],
    )?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refusal {
    reason: String,
}

/// Leaves the sale as it is, and says why.
pub async fn refuse(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Refusal = parse(&body)?;
    let route = format!("correction-refuse/{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        lock::row(db, "corrections", id)?;
        let asked = to_answer(db, session, id)?;
        let why = optional(Some(&input.reason), 500)?
            .ok_or_else(|| ApiError::invalid("reason_required"))?;
        asked.check_open()?;
        close(db, session, id, &asked, "refused", &why)
    })
    .await
}

/// Whoever asked does not want it any more, or wants to ask for something else.
pub async fn withdraw(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let route = format!("correction-withdraw/{id}");
    post_once(
        &app,
        session,
        &headers,
        &route,
        Value::Null,
        move |db, session| {
            session.require(Right::Sell)?;
            lock::row(db, "corrections", id)?;
            let asked = Asked::read(db, id)?;
            if asked.asker != session.user_id {
                return Err(ApiError::not_found());
            }
            asked.check_open()?;
            close(db, session, id, &asked, "withdrawn", "")
        },
    )
    .await
}

fn close(
    db: &Connection,
    session: &Session,
    id: i64,
    asked: &Asked,
    status: &'static str,
    why: &str,
) -> ApiResult<Value> {
    let nothing = (&Value::Null, &Value::Null);
    answered(db, session, id, (status, why), nothing, &Moment::now())?;
    let kind = match status {
        "refused" => "correction_refused",
        _ => "correction_withdrawn",
    };
    let sale = sales::mended(db, asked.sale_id)?;
    let mut did = Did::new(kind).of(id).at(sale.shop).numbered(&sale.number);
    if asked.asker != session.user_id {
        did = did.with("asked_by", name_of(db, asked.asker)?);
    }
    did.with("reason", why).save(db, session)?;
    Ok(json!({ "id": id, "status": status }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    shop_id: Option<i64>,
    #[serde(default)]
    open: bool,
    /// Those about one sale.
    sale_id: Option<i64>,
    before_id: Option<i64>,
}

/// Which requests somebody sees: the owner, `$3`, all of them. Others see those of the shops where
/// they work, all if they answer them, `$2`, and otherwise their own. Once answered, they are
/// shown as long as other vouchers, counted from the answer.
static SEEN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "($3 OR (
            s.shop_id IN (SELECT shop_id FROM user_shops WHERE user_id = $1)
            AND ($2 OR c.user_id = $1)
            AND (c.status = 'open' OR c.answered_on
                     > $4::TEXT::DATE - GREATEST(h.history_days, {ANSWER_DAYS})::INT)))"
    )
});

const SELECT: &str =
    "SELECT c.id, c.sale_id, s.number AS sale_number, s.business_date AS sale_date,
        s.shop_id, h.name AS shop, s.customer_id, p.name AS customer, c.created_at AS asked_at,
        u.username AS asked_by, c.user_id = $1 AS mine, c.reason, c.note, c.status,
        a.username AS answered_by, c.answered_at, c.answer,
        c.return_id, r.number AS return_number, c.new_sale_id, n.number AS new_sale_number,
        COALESCE(r.total_cents, 0) AS returned_cents, COALESCE(r.refund_cents, 0) AS refund_cents,
        COALESCE(r.ahead_cents, 0) AS ahead_cents,
        COALESCE(n.total_cents, 0) AS sold_cents,
        c.paid_cents
    FROM corrections c JOIN sales s ON s.id = c.sale_id JOIN shops h ON h.id = s.shop_id
        JOIN users u ON u.id = c.user_id LEFT JOIN customers p ON p.id = s.customer_id
        LEFT JOIN users a ON a.id = c.answered_by LEFT JOIN sale_returns r ON r.id = c.return_id
        LEFT JOIN sales n ON n.id = c.new_sale_id";

/// Who asks for a list, as `SEEN` needs it.
fn asker(session: &Session) -> (i64, bool, bool, String) {
    (
        session.user_id,
        session.may(Right::FixRecentVouchers),
        session.is_owner(),
        clock::text(clock::today()),
    )
}

fn require_part(session: &Session) -> ApiResult<()> {
    match session.may(Right::FixRecentVouchers) {
        true => Ok(()),
        false => session.require(Right::Sell),
    }
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    require_part(&session)?;
    app.db
        .read(move |db| {
            let (me, answers, owner, today) = asker(&session);
            let rows: Vec<Value> = db.query(
                &format!(
                    "{SELECT} WHERE {} AND c.id < $5 AND ($6::BIGINT IS NULL OR s.shop_id = $6)
                       AND ($7::BIGINT IS NULL OR c.sale_id = $7) AND (NOT $8 OR c.status = 'open')
                     ORDER BY c.id DESC LIMIT 100",
                    *SEEN
                ),
                params![
                    me,
                    answers,
                    owner,
                    today,
                    filter.before_id.unwrap_or(i64::MAX),
                    filter.shop_id,
                    filter.sale_id,
                    filter.open
                ],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// One request with the sale as it was when they asked and as it should be.
pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    require_part(&session)?;
    app.db
        .read(move |db| {
            let (me, answers, owner, today) = asker(&session);
            let mut shown: Value = db
                .query_opt(
                    &format!("{SELECT} WHERE {} AND c.id = $5", *SEEN),
                    params![me, answers, owner, today, id],
                    object,
                )?
                .ok_or_else(ApiError::not_found)?;
            let asked = Asked::read(db, id)?;
            let lines: Vec<Value> = db.query(
                "SELECT l.id AS sale_line_id, l.product_id, p.code, p.name, p.sale_unit AS unit,
                        l.unit_price_cents, l.foc, l.discount_cents,
                        l.amount_cents + l.voucher_discount_cents AS amount_cents, l.qty AS sold_qty,
                        l.qty - b.seen_returned_qty AS qty,
                        l.qty - b.seen_returned_qty - b.qty AS new_qty
                 FROM sale_lines l JOIN products p ON p.id = l.product_id
                     JOIN correction_lines b ON b.sale_line_id = l.id
                 WHERE b.correction_id = $1 ORDER BY l.id",
                [id],
                object,
            )?;
            shown["lines"] = json!(lines);
            shown["sale_discount_cents"] = db.query_one(
                "SELECT discount_cents FROM sales WHERE id = $1",
                [asked.sale_id],
                |row| Ok(json!(row.get::<i64>(0)?)),
            )?;
            shown["more"] = more(db, asked.added.as_ref())?;
            let seller = "SELECT user_id FROM sales WHERE id = $1";
            let seller = db.query_one(seller, [asked.sale_id], |row| row.get::<i64>(0))?;
            // Whose sale it was is told by its salesperson too, unless the seller asks.
            if sales::only_own(&session).is_some_and(|me| me != seller) && asked.asker != seller
                && shown["more"].is_object()
            {
                shown["more"]["salesperson_id"] = Value::Null;
                shown["more"]["salesperson"] = Value::Null;
            }
            shown["refund_method_id"] = json!(asked.refund_method);
            if asked.status == "open" && answers_for(db, &session, asked.shop)? {
                shown["now"] = now(db, &session, id, &asked)?;
            }
            Ok(Json(shown))
        })
        .await
}

fn more(db: &Connection, added: Option<&Added>) -> ApiResult<Value> {
    let Some(Added { sale, settled, .. }) = added else {
        return Ok(Value::Null);
    };
    let mut lines = Vec::with_capacity(sale.lines.len());
    for (line, settled) in sale.lines.iter().zip(settled) {
        let mut shown = db.query_one(
            "SELECT id AS product_id, code, name, sale_unit AS unit FROM products WHERE id = $1",
            [line.product_id],
            object,
        )?;
        let price = line.unit_price_cents.unwrap_or(0);
        let amount = sales::line_amount(
            line.product_id,
            line.qty,
            price,
            line.discount_cents,
            line.foc,
        )?;
        shown["qty"] = json!(line.qty);
        shown["unit_price_cents"] = json!(price);
        shown["discount_cents"] = json!(line.discount_cents);
        shown["foc"] = json!(line.foc);
        shown["amount_cents"] = json!(amount);
        shown["listed"] = json!(settled.listed);
        lines.push(shown);
    }
    let customer: Option<String> = match sale.customer_id {
        None => None,
        Some(id) => db.query_one("SELECT name FROM customers WHERE id = $1", [id], |row| {
            row.get(0)
        })?,
    };
    let salesperson: Option<String> = match sale.salesperson_id {
        None => None,
        Some(id) => db.query_one("SELECT name FROM people WHERE id = $1", [id], |row| {
            row.get(0)
        })?,
    };
    let parts = crate::cash::parts(sale.paid_cents, &sale.payments)?;
    let paid: i64 = parts.iter().map(|(_, amount)| amount).sum();
    Ok(json!({
        "customer_id": sale.customer_id, "customer": customer, "remark": sale.remark,
        "salesperson_id": sale.salesperson_id, "salesperson": salesperson,
        "discount_cents": sale.discount_cents, "paid_cents": paid, "due_cents": sale.due_cents,
        "total_cents": paid + sale.due_cents, "payments": sale.payments, "lines": lines,
    }))
}

/// What approving it would do at this moment.
fn now(db: &Connection, session: &Session, id: i64, asked: &Asked) -> ApiResult<Value> {
    let sale = sales::mended(db, asked.sale_id)?;
    let less = less_of(db, id)?;
    let back = match less.is_empty() {
        true => Some(sales::Mending::default()),
        false => sales::would_refund(db, asked.sale_id, &less)?,
    };
    let added = asked.added.as_ref();
    let typed = match added {
        Some(added) => {
            let when = terms(db, asked, &less, added, Moment::now())?;
            sales::has_typed_price(db, &added.sale, &when)?
        }
        None => false,
    };
    let discounted = added.is_some_and(|Added { sale, .. }| {
        sale.discount_cents != 0
            || (sale.lines.iter()).any(|line| line.foc || line.discount_cents != 0)
    });
    let missing = [(typed, Right::TypePrices), (discounted, Right::Discount)]
        .into_iter()
        .find(|(needed, right)| *needed && !session.may(*right))
        .map(|(_, right)| right.name());
    let mut detail = Value::Null;
    let problem = if check_recent(session, &sale.date).is_err() {
        Some("too_late")
    } else if back.is_none() {
        Some("returned_changed")
    } else if missing.is_some() {
        Some("forbidden")
    } else {
        let refund = back.as_ref().map_or(0, |back| back.refund);
        match still_possible(db, asked, &less, refund) {
            Ok(()) => None,
            Err(error) if error.status.is_server_error() => return Err(error),
            Err(error) => {
                detail = error.detail;
                Some(error.code)
            }
        }
    };
    Ok(json!({
        "returned_cents": back.as_ref().map(|back| back.total),
        "refund_cents": back.as_ref().map(|back| back.refund),
        "ahead_cents": back.as_ref().map(|back| back.kept),
        "problem": problem, "right": missing,
        "product_id": detail["product_id"], "method_id": detail["method_id"],
    }))
}

/// Goods that a sale could not find although the computer had them, until somebody counts them.
/// Approving put them back into the stock, where they may not be.
pub async fn not_found(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<NotFound>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CheckStock)?;
    app.db
        .read(move |db| {
            let shop = session.shop_or_all(filter.shop_id)?;
            let rows: Vec<Value> = db.query(
                "SELECT n.shop_id, h.name AS shop, p.id AS product_id, p.code, p.name,
                        p.sale_unit AS unit, SUM(n.qty)::BIGINT AS qty, COUNT(DISTINCT n.correction_id) AS times,
                        MAX(n.created_at) AS last_at
                 FROM not_found_goods n JOIN products p ON p.id = n.product_id
                     JOIN shops h ON h.id = n.shop_id
                 WHERE NOT n.counted AND n.business_date >= $1
                   AND ($2::BIGINT IS NULL OR n.shop_id = $2)
                 GROUP BY n.shop_id, h.name, p.id ORDER BY last_at DESC, p.id LIMIT 500",
                params![clock::window_start(NOT_FOUND_DAYS), shop],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotFound {
    shop_id: Option<i64>,
}
