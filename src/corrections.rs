//! Changes of a sale that staff ask for and somebody trusted allows with one click.
//!
//! Whoever sold the goods knows what is wrong, so they say what the sale should be. Until it is
//! allowed nothing changes. Then what is less comes back as a return of that sale, and what is
//! more or has another price is sold with a new one, both today. The first sale stays as it was
//! printed, and no earlier day changes.
//!
//! What comes back is taken off this sale itself and not off the customer's oldest debt, as with
//! other returns: the customer never got these goods, or never wanted them.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Unusual};
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::parties::optional;
use crate::rights::Right;
use crate::sales::{self, LinkedLine, MAX_LINES, Mended, NewSale, Refund, When};
use crate::sent;
use crate::voids::check_recent;
use crate::vouchers::{hold_numbers, parse, post_once};

/// Days in which goods that nobody found are worth counting.
const NOT_FOUND_DAYS: i64 = 30;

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
    /// Whether the price of each line was on the list, or on the first sale, when they asked.
    listed: Vec<bool>,
}

/// The prices of the sale, which stay good for the same goods.
fn agreed(db: &Connection, sale: i64) -> ApiResult<Vec<(i64, i64)>> {
    Ok(db.query(
        "SELECT DISTINCT product_id, unit_price_cents FROM sale_lines
         WHERE sale_id = $1 AND NOT foc",
        [sale],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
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
            let sale = sales::to_mend(db, session, wish.sale_id)?;
            check_less(db, wish.sale_id, &wish.less)?;
            let added = match wish.more.take() {
                Some(more) => Some(check_more(db, session, &sale, wish.sale_id, more)?),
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
            let id = id.ok_or_else(|| ApiError::conflict("already_asked"))?;
            let column = |of: fn(&Less) -> i64| wish.less.iter().map(of).collect::<Vec<i64>>();
            db.execute(
                "INSERT INTO correction_lines (correction_id, sale_line_id, qty, seen_returned_qty)
             SELECT $1, * FROM UNNEST($2::BIGINT[], $3::BIGINT[], $4::BIGINT[])",
                params![
                    id,
                    column(|it| it.sale_line_id),
                    column(|it| it.qty),
                    column(|it| it.seen_returned_qty)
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
        Some(id) if !db.exists(known, [id])? => Err(ApiError::invalid("unknown_reference")),
        _ => Ok(()),
    }
}

/// What is asked for on top, ready to be kept.
fn check_more(
    db: &Connection,
    session: &Session,
    sale: &Mended,
    sale_id: i64,
    mut more: NewSale,
) -> ApiResult<String> {
    // These belong to a sale that is made at once.
    if more.parked_id.is_some() || more.order_id.is_some() || !more.photos.is_empty() {
        return Err(ApiError::invalid("invalid_request"));
    }
    optional(more.remark.as_deref(), 500)?;
    if let Some(customer) = more.customer_id
        && !db.exists("SELECT 1 FROM customers WHERE id = $1", [customer])?
    {
        return Err(ApiError::invalid("unknown_reference"));
    }
    for part in &more.payments {
        check_method(db, part.method_id)?;
    }
    let when = When {
        agreed: agreed(db, sale_id)?,
        ..When::now()
    };
    let there = session.allowing(session.user_id, sale.shop);
    let listed = sales::settle_prices(db, &there, &mut more, &when)?;
    let added = Added { sale: more, listed };
    serde_json::to_string(&added).map_err(ApiError::internal)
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
         WHERE correction_id = $1 ORDER BY sale_line_id",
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
        sales::lock_buyer(db, asked.sale_id)?;
        lock::keep_links(db)?;
        let order: Option<i64> = db.query_opt(
            "SELECT order_id FROM order_sales WHERE sale_id = $1",
            [asked.sale_id],
            |row| row.get(0),
        )?;
        if let Some(order) = order {
            lock::row(db, "orders", order)?;
        }
        lock::row(db, "corrections", id)?;
        lock::row(db, "sales", asked.sale_id)?;
        // Somebody may have answered it while this waited.
        let asked = to_answer(db, session, id)?;
        asked.check_open()?;
        let sale = sales::mended(db, asked.sale_id)?;
        check_recent(session, &sale.date)?;
        let less = less_of(db, id)?;
        lock_goods(db, &asked)?;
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
        let (mut back, mut sold) = (Value::Null, Value::Null);
        if !less.is_empty() {
            let refund = Refund {
                method: asked.refund_method,
                seen: Some(input.seen_refund_cents),
                only_this_sale: true,
                allowed: true,
            };
            let (answer, part) =
                sales::post_linked_return(db, &poster, &lookups, asked.sale_id, &less, refund)?;
            did = did
                .also(&part)
                .with("returned_cents", answer["total_cents"].clone())
                .with("refund_cents", answer["refund_cents"].clone());
            back = answer;
        } else if input.seen_refund_cents != 0 {
            let now = json!({ "seen_refund_cents": 0 });
            return Err(ApiError::conflict("refund_changed").with(now));
        }
        if let Some(added) = &asked.added {
            let mut good = agreed(db, asked.sale_id)?;
            let lines = added.sale.lines.iter().zip(&added.listed);
            good.extend(
                lines
                    .filter(|(_, listed)| **listed)
                    .filter_map(|(line, _)| {
                        line.unit_price_cents.map(|price| (line.product_id, price))
                    }),
            );
            let when = When {
                agreed: good,
                ..When::now()
            };
            let (answer, part) = sales::sell(db, &poster, &added.sale, &when)?;
            did = did
                .also(&part)
                .with("sold_cents", answer["total_cents"].clone())
                .with("new_number", answer["number"].clone());
            if let (Some(order), Some(new)) = (order, answer["id"].as_i64())
                && added.sale.customer_id == sale.customer
            {
                sent::join(db, order, new)?;
            }
            sold = answer;
        }
        answered(db, session, id, "approved", "", (&back["id"], &sold["id"]))?;
        did.with("asked_by", name_of(db, asked.asker)?)
            .save(db, session)?;
        Ok(json!({
            "id": id,
            "status": "approved",
            "return_id": back["id"], "return_number": back["number"],
            "returned_cents": back["total_cents"].as_i64().unwrap_or(0),
            "refund_cents": back["refund_cents"].as_i64().unwrap_or(0),
            "new_sale_id": sold["id"], "new_sale_number": sold["number"],
            "sold_cents": sold["total_cents"].as_i64().unwrap_or(0),
            "paid_cents": sold["paid_cents"].as_i64().unwrap_or(0),
        }))
    })
    .await
}

/// The stock of everything that comes back and is sold, before the number of either voucher.
fn lock_goods(db: &Connection, asked: &Asked) -> ApiResult<()> {
    let added = asked.added.iter().flat_map(|added| &added.sale.lines);
    let added: Vec<i64> = added.map(|line| line.product_id).collect();
    let holders: Vec<i64> = db.query(
        "SELECT UNNEST(ARRAY[p.id, COALESCE(p.base_product_id, p.id)]) FROM products p
         WHERE p.id = ANY($2)
            OR p.id IN (SELECT COALESCE(stock_product_id, product_id) FROM sale_lines
                        WHERE sale_id = $1)",
        params![asked.sale_id, added],
        |row| row.get(0),
    )?;
    Ok(lock::stock(db, holders)?)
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
    status: &str,
    answer: &str,
    (back, sold): (&Value, &Value),
) -> ApiResult<()> {
    db.execute(
        "UPDATE corrections SET status = $2, answered_by = $3, answered_at = $4, answer = $5,
                                return_id = $6, new_sale_id = $7
         WHERE id = $1",
        params![
            id,
            status,
            session.user_id,
            clock::now(),
            answer,
            back.as_i64(),
            sold.as_i64()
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
    answered(db, session, id, status, why, (&Value::Null, &Value::Null))?;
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

/// Which requests somebody sees: `$2` answers them in the shops where they work, and `$3` is the
/// owner. Others see their own in the shop where they are signed in, which is `$4`. Those that
/// were answered are shown as long as other vouchers.
const SEEN: &str = "($3 OR (
        CASE WHEN $2 THEN s.shop_id IN (SELECT shop_id FROM user_shops WHERE user_id = $1)
             ELSE c.user_id = $1 AND s.shop_id = $4 END
        AND (c.status = 'open' OR c.business_date > $5::TEXT::DATE - h.history_days::INT)))";

const SELECT: &str = "SELECT c.id, c.sale_id, s.number AS sale_number, s.business_date AS sale_date,
        s.shop_id, h.name AS shop, s.customer_id, p.name AS customer, c.created_at AS asked_at,
        u.username AS asked_by, c.user_id = $1 AS mine, c.reason, c.note, c.status,
        a.username AS answered_by, c.answered_at, c.answer,
        c.return_id, r.number AS return_number, c.new_sale_id, n.number AS new_sale_number,
        COALESCE(r.total_cents, 0) AS returned_cents, COALESCE(r.refund_cents, 0) AS refund_cents,
        COALESCE(n.total_cents, 0) AS sold_cents,
        (SELECT COALESCE(SUM(x.amount_cents), 0)::BIGINT FROM receipts x
         WHERE x.sale_id = n.id AND x.business_date = n.business_date AND NOT x.voided) AS paid_cents
    FROM corrections c JOIN sales s ON s.id = c.sale_id JOIN shops h ON h.id = s.shop_id
        JOIN users u ON u.id = c.user_id LEFT JOIN customers p ON p.id = s.customer_id
        LEFT JOIN users a ON a.id = c.answered_by LEFT JOIN sale_returns r ON r.id = c.return_id
        LEFT JOIN sales n ON n.id = c.new_sale_id";

/// Who asks for a list, as `SEEN` needs it.
fn asker(session: &Session) -> (i64, bool, bool, Option<i64>, String) {
    (
        session.user_id,
        session.may(Right::FixRecentVouchers),
        session.is_owner(),
        session.shop().ok(),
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
            let (me, answers, owner, shop, today) = asker(&session);
            let rows: Vec<Value> = db.query(
                &format!(
                    "{SELECT} WHERE {SEEN} AND c.id < $6 AND ($7::BIGINT IS NULL OR s.shop_id = $7)
                       AND ($8::BIGINT IS NULL OR c.sale_id = $8) AND (NOT $9 OR c.status = 'open')
                     ORDER BY c.id DESC LIMIT 100"
                ),
                params![
                    me,
                    answers,
                    owner,
                    shop,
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
            let (me, answers, owner, shop, today) = asker(&session);
            let mut shown: Value = db
                .query_opt(
                    &format!("{SELECT} WHERE {SEEN} AND c.id = $6"),
                    params![me, answers, owner, shop, today, id],
                    object,
                )?
                .ok_or_else(ApiError::not_found)?;
            let asked = Asked::read(db, id)?;
            let lines: Vec<Value> = db.query(
                "SELECT l.id AS sale_line_id, l.product_id, p.code, p.name, p.sale_unit AS unit,
                        l.unit_price_cents, l.foc, l.discount_cents,
                        l.amount_cents + l.voucher_discount_cents AS amount_cents, l.qty AS sold_qty,
                        l.qty - COALESCE(b.seen_returned_qty, l.returned_qty) AS qty,
                        l.qty - COALESCE(b.seen_returned_qty, l.returned_qty) - COALESCE(b.qty, 0)
                            AS new_qty
                 FROM sale_lines l JOIN products p ON p.id = l.product_id
                 LEFT JOIN correction_lines b ON b.sale_line_id = l.id AND b.correction_id = $1
                 WHERE l.sale_id = $2 ORDER BY l.id",
                [id, asked.sale_id],
                object,
            )?;
            shown["lines"] = json!(lines);
            shown["more"] = more(db, asked.added.as_ref())?;
            shown["refund_method_id"] = json!(asked.refund_method);
            if asked.status == "open" && answers_for(db, &session, asked.shop)? {
                shown["now"] = now(db, &session, id, &asked)?;
            }
            Ok(Json(shown))
        })
        .await
}

fn more(db: &Connection, added: Option<&Added>) -> ApiResult<Value> {
    let Some(Added { sale, listed }) = added else {
        return Ok(Value::Null);
    };
    let mut lines = Vec::with_capacity(sale.lines.len());
    for (line, listed) in sale.lines.iter().zip(listed) {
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
        shown["listed"] = json!(listed);
        lines.push(shown);
    }
    let customer: Option<String> = match sale.customer_id {
        None => None,
        Some(id) => db.query_one("SELECT name FROM customers WHERE id = $1", [id], |row| {
            row.get(0)
        })?,
    };
    let parts = crate::cash::parts(sale.paid_cents, &sale.payments)?;
    let paid: i64 = parts.iter().map(|(_, amount)| amount).sum();
    Ok(json!({
        "customer_id": sale.customer_id, "customer": customer, "remark": sale.remark,
        "discount_cents": sale.discount_cents, "paid_cents": paid, "due_cents": sale.due_cents,
        "total_cents": paid + sale.due_cents, "payments": sale.payments, "lines": lines,
    }))
}

/// What approving it would do at this moment.
fn now(db: &Connection, session: &Session, id: i64, asked: &Asked) -> ApiResult<Value> {
    let sale = sales::mended(db, asked.sale_id)?;
    let less = less_of(db, id)?;
    let refund = match less.is_empty() {
        true => Some(0),
        false => sales::would_refund(db, asked.sale_id, &less)?,
    };
    let added = asked.added.as_ref();
    let typed = added.is_some_and(|added| added.listed.contains(&false));
    let discounted = added.is_some_and(|Added { sale, .. }| {
        sale.discount_cents != 0
            || (sale.lines.iter()).any(|line| line.foc || line.discount_cents != 0)
    });
    let missing = [(typed, Right::TypePrices), (discounted, Right::Discount)]
        .into_iter()
        .find(|(needed, right)| *needed && !session.may(*right))
        .map(|(_, right)| right.name());
    let problem = if check_recent(session, &sale.date).is_err() {
        Some("too_late")
    } else if refund.is_none() {
        Some("returned_changed")
    } else if missing.is_some() {
        Some("forbidden")
    } else {
        None
    };
    Ok(json!({ "refund_cents": refund, "problem": problem, "right": missing }))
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
                "WITH missing AS (
                     SELECT s.shop_id, COALESCE(g.base_product_id, g.id) AS holder, l.product_id,
                            b.qty, c.answered_at
                     FROM corrections c JOIN correction_lines b ON b.correction_id = c.id
                     JOIN sale_lines l ON l.id = b.sale_line_id JOIN sales s ON s.id = c.sale_id
                     JOIN products g ON g.id = COALESCE(l.stock_product_id, l.product_id)
                     WHERE c.reason = 'not_found' AND c.status = 'approved'
                       AND c.business_date >= $1 AND ($2::BIGINT IS NULL OR s.shop_id = $2)
                 )
                 SELECT m.shop_id, h.name AS shop, p.id AS product_id, p.code, p.name,
                        p.sale_unit AS unit, SUM(m.qty) AS qty, COUNT(*) AS times,
                        MAX(m.answered_at) AS last_at
                 FROM missing m JOIN products p ON p.id = m.product_id
                 JOIN shops h ON h.id = m.shop_id
                 WHERE NOT EXISTS (
                         SELECT 1 FROM stock_check_lines k JOIN stock_checks t ON t.id = k.check_id
                         WHERE k.shop_id = m.shop_id AND t.created_at >= m.answered_at
                           AND k.product_id = m.holder)
                   AND NOT EXISTS (
                         SELECT 1 FROM stock_adjustments t JOIN products q ON q.id = t.product_id
                         WHERE t.shop_id = m.shop_id AND t.created_at >= m.answered_at
                           AND t.business_date >= $1 AND t.reason = 'count'
                           AND COALESCE(q.base_product_id, q.id) = m.holder)
                 GROUP BY m.shop_id, h.name, p.id ORDER BY last_at DESC, p.id LIMIT 500",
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
