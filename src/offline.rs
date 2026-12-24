//! Sales for cash that took place while the server could not be reached.
//!
//! The goods are gone and the money is in the drawer, so nothing about such a sale is refused
//! because of what happened meanwhile. What does not match goes on a list for the owner.
//!
//! Whoever signs in at a shop that allows it gets a pass. It records this person's sales of this
//! day in this shop and opens nothing else, so the computer can send them later, whoever is
//! signed in then.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::{self, Pass, Session};
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::rights::Right;
use crate::sales::{NewSale, NewSaleLine, When, post_sale};
use crate::vouchers::{Sent, parse};

/// How far a computer's clock may be off before the owner hears of it.
const CLOCK_OFF: u64 = 10 * 60;

pub async fn pass(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::Sell)?;
    let token = auth::new_token()?;
    app.write_as(session, move |db, session| {
        session.require(Right::Sell)?;
        let (today, now) = (clock::text(clock::today()), clock::now());
        // The code of a shop can still change, but its passes stay different from each other.
        let number: String = db
            .query_opt(
                "INSERT INTO offline_passes (id, token_hash, number, user_id, shop_id,
                                             business_date, created_at)
                 SELECT p.id, $1, s.code || '-T' || p.id, $2, s.id, $4, $5
                 FROM shops s, (SELECT NEXTVAL(PG_GET_SERIAL_SEQUENCE('offline_passes', 'id')) AS id) p
                 WHERE s.id = $3 AND s.sells_offline RETURNING number",
                params![
                    auth::token_hash(&token),
                    session.user_id,
                    session.shop()?,
                    today,
                    now
                ],
                |row| row.get(0),
            )?
            .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "offline_sales_off"))?;
        Ok(Json(
            json!({ "token": token, "number": number, "date": today, "now": now }),
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineSale {
    /// The first sale with a pass is 1.
    place: i64,
    /// By the clock of the computer, in seconds since 1970.
    sold_at: i64,
    customer_id: Option<i64>,
    lines: Vec<OfflineLine>,
    #[serde(default)]
    discount_cents: i64,
    paid_cents: i64,
    remark: Option<String>,
    parked_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineLine {
    product_id: i64,
    qty: i64,
    /// The price number, and what the customer paid by it.
    price_level: i64,
    unit_price_cents: i64,
    #[serde(default)]
    discount_cents: i64,
    #[serde(default)]
    foc: bool,
}

pub async fn record(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let token = auth::token_of(&headers)?.to_owned();
    let input: OfflineSale = parse(&body)?;
    if input.place < 1 {
        return Err(ApiError::invalid("invalid_request"));
    }
    let (place, sold_at, parked) = (input.place, input.sold_at, input.parked_id);
    let total = input.paid_cents;
    let sale = input.into();
    let route = format!("offline-sale/{}", auth::token_hash(&token));
    let sent = Sent::new(&headers, &route, None, &body)?;
    app.db
        .write(move |db| {
            let (session, pass) = Session::of_pass(db, &token)?;
            let number = format!("{}-{place}", pass.number);
            let saved = sent.once(db, || {
                lock::keep_links(db)?;
                if let Some(parked) = parked {
                    // It may be gone. The sale took place all the same.
                    db.later(
                        "DELETE FROM parked
                         WHERE id = $1 AND user_id = $2 AND shop_id = $3 AND kind = 'sale'",
                        params![parked, session.user_id, session.shop()?],
                    )?;
                }
                let when = When {
                    at: believed(&pass, sold_at, clock::now())?,
                    date: pass.date.clone(),
                    over: true,
                };
                let saved = post_sale(db, &session, &sale, &when)?;
                let id = saved["id"]
                    .as_i64()
                    .ok_or_else(|| ApiError::internal("no id"))?;
                let added = db.execute(
                    "INSERT INTO offline_sales (sale_id, pass_id, place, number, told_at,
                                                recorded_at)
                     VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
                    params![id, pass.id, place, number, sold_at, clock::now()],
                )?;
                if added == 0 {
                    // Two different sales with the same number on their slips.
                    return Err(ApiError::conflict("offline_number_used"));
                }
                let discounted = sale.discount_cents != 0
                    || sale
                        .lines
                        .iter()
                        .any(|line| line.foc || line.discount_cents != 0);
                let allowed = pass.active
                    && session.may(Right::Sell)
                    && (session.may(Right::Discount) || !discounted);
                let clock_off = sold_at.abs_diff(when.at) > CLOCK_OFF;
                compare(db, id, !allowed, clock_off)?;
                Ok(json!({
                    "id": id, "number": saved["number"], "offline_number": number,
                    "total_cents": saved["total_cents"],
                }))
            });
            match saved {
                Err(error) if error.code == "idempotency_key_reused" => {
                    let slip = (pass.id, place, number.as_str(), sold_at);
                    arrived_before(db, &session, &pass.date, &sent.key, total, slip)?.ok_or(error)
                }
                saved => saved,
            }
            .map(Json)
        })
        .await
}

/// The computer had sent it as a usual sale, got no answer, and then sold it offline with the
/// same key. If the usual one was saved after all, the number on the slip leads to it.
fn arrived_before(
    db: &Connection,
    session: &Session,
    date: &str,
    key: &str,
    total: i64,
    (pass, place, slip, told): (i64, i64, &str, i64),
) -> ApiResult<Option<Value>> {
    let found: Option<(i64, String)> = db.query_opt(
        "SELECT s.id, s.number FROM requests r JOIN sales s ON s.id = (r.response::JSONB ->> 'id')::BIGINT
         WHERE r.key = $1 AND s.user_id = $2 AND s.shop_id = $3 AND s.business_date = $4
           AND s.total_cents = $5",
        params![key, session.user_id, session.shop()?, date, total],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let Some((id, number)) = found else {
        return Ok(None);
    };
    db.execute(
        "INSERT INTO offline_sales (sale_id, pass_id, place, number, told_at, recorded_at)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
        params![id, pass, place, slip, told, clock::now()],
    )?;
    let known = "SELECT 1 FROM offline_sales WHERE sale_id = $1 AND number = $2";
    if !db.exists(known, params![id, slip])? {
        return Err(ApiError::conflict("offline_number_used"));
    }
    Ok(Some(json!({
        "id": id, "number": number, "offline_number": slip, "total_cents": total,
    })))
}

/// The time of a sale. A computer's clock can be wrong, but the sale was after the pass was
/// given out, on the same day, and before now.
fn believed(pass: &Pass, told: i64, now: i64) -> ApiResult<i64> {
    let day = clock::parse(&pass.date).ok_or_else(|| ApiError::internal("a pass without a day"))?;
    let latest = clock::day_end(day).min(now).max(pass.created_at);
    Ok(told.clamp(pass.created_at, latest))
}

impl From<OfflineSale> for NewSale {
    fn from(sale: OfflineSale) -> Self {
        let line = |line: OfflineLine| NewSaleLine {
            product_id: line.product_id,
            qty: line.qty,
            price_level: Some(line.price_level),
            unit_price_cents: Some(line.unit_price_cents),
            discount_cents: line.discount_cents,
            foc: line.foc,
        };
        NewSale {
            customer_id: sale.customer_id,
            price_level: None,
            lines: sale.lines.into_iter().map(line).collect(),
            paid_cents: Some(sale.paid_cents),
            payments: Vec::new(),
            due_cents: 0,
            discount_cents: sale.discount_cents,
            remark: sale.remark,
            parked_id: None,
        }
    }
}

/// Writes down what the owner should know. The stock of these goods and the totals of the day
/// are locked by now, so a count either sees this sale or is seen here.
fn compare(db: &Connection, sale: i64, not_allowed: bool, clock_off: bool) -> ApiResult<()> {
    db.later(
        "WITH sale AS (
             SELECT s.id, s.shop_id, s.business_date, s.created_at, h.sell_without_stock
             FROM sales s JOIN shops h ON h.id = s.shop_id WHERE s.id = $1
         ), lines AS (
             SELECT DISTINCT product_id, COALESCE(stock_product_id, product_id) AS holder,
                    unit_price_cents, list_price_cents, foc FROM sale_lines WHERE sale_id = $1
         ), holders AS (SELECT DISTINCT holder FROM lines
         ), added AS (
             INSERT INTO offline_differences (sale_id, kind, product_id, paid_cents, price_cents,
                                              on_hand)
             SELECT $1, 'price', product_id, unit_price_cents, list_price_cents, NULL
             FROM lines WHERE NOT foc AND unit_price_cents IS DISTINCT FROM list_price_cents
             UNION ALL
             SELECT DISTINCT $1, 'off_sale', p.id, NULL::BIGINT, NULL::BIGINT, NULL::BIGINT
             FROM lines l JOIN products p ON p.id = l.product_id WHERE NOT p.active
             UNION ALL
             SELECT $1, 'below_zero', k.product_id, NULL, NULL, k.qty
             FROM sale s JOIN stock k ON k.shop_id = s.shop_id JOIN holders ON holder = k.product_id
             WHERE k.qty < 0 AND NOT s.sell_without_stock
             UNION ALL
             SELECT $1, 'shelf_counted', holder, NULL, NULL, NULL FROM sale s, holders
             WHERE EXISTS (
                     SELECT 1 FROM stock_checks c JOIN stock_check_lines l ON l.check_id = c.id
                     WHERE c.shop_id = s.shop_id AND c.business_date >= s.business_date
                       AND c.created_at >= s.created_at AND l.product_id = holder)
                OR EXISTS (
                     SELECT 1 FROM stock_adjustments a JOIN products p ON p.id = a.product_id
                     WHERE a.shop_id = s.shop_id AND a.business_date >= s.business_date
                       AND a.created_at >= s.created_at
                       AND COALESCE(p.base_product_id, p.id) = holder)
             UNION ALL
             SELECT $1, 'drawer_counted', NULL, NULL, NULL, NULL FROM sale s
             WHERE EXISTS (SELECT 1 FROM cash_counts c WHERE c.shop_id = s.shop_id
                           AND c.business_date = s.business_date)
             UNION ALL SELECT $1, 'not_allowed', NULL, NULL, NULL, NULL WHERE $2
             UNION ALL SELECT $1, 'clock', NULL, NULL, NULL, NULL WHERE $3
             RETURNING 1)
         UPDATE offline_sales SET open = true
         WHERE sale_id = $1 AND EXISTS (SELECT 1 FROM added)",
        params![sale, not_allowed, clock_off],
    )?;
    Ok(())
}

#[derive(Deserialize)]
pub struct Which {
    shop_id: Option<i64>,
    /// Only those with something the owner has not seen.
    #[serde(default)]
    open: bool,
    before_id: Option<i64>,
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(which): Query<Which>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let open = if which.open { "o.open" } else { "true" };
            let sql = format!(
                "SELECT o.sale_id, s.number, o.number AS offline_number, s.shop_id, h.name AS shop,
                        s.business_date AS date, s.created_at AS sold_at, o.told_at,
                        o.recorded_at,
                        u.username AS sold_by, s.total_cents, o.open, w.username AS seen_by,
                        o.seen_at
                 FROM offline_sales o JOIN sales s ON s.id = o.sale_id
                 JOIN shops h ON h.id = s.shop_id JOIN users u ON u.id = s.user_id
                 LEFT JOIN users w ON w.id = o.seen_by
                 WHERE {open} AND ($1::BIGINT IS NULL OR s.shop_id = $1) AND o.sale_id < $2
                 ORDER BY o.sale_id DESC LIMIT 100"
            );
            let before = which.before_id.unwrap_or(i64::MAX);
            let mut rows: Vec<Value> = db.query(&sql, params![which.shop_id, before], object)?;
            let ids: Vec<i64> = rows
                .iter()
                .filter_map(|row| row["sale_id"].as_i64())
                .collect();
            let differences: Vec<Value> = db.query(
                "SELECT d.sale_id, d.kind, d.product_id, p.code, p.name, d.paid_cents,
                        d.price_cents, d.on_hand
                 FROM offline_differences d LEFT JOIN products p ON p.id = d.product_id
                 WHERE d.sale_id = ANY($1) ORDER BY d.id",
                params![ids],
                object,
            )?;
            for row in &mut rows {
                let own = differences
                    .iter()
                    .filter(|one| one["sale_id"] == row["sale_id"]);
                row["differences"] = own.cloned().collect();
            }
            Ok(Json(json!(rows)))
        })
        .await
}

/// The owner has looked at what did not match.
pub async fn seen(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.write_as(session, move |db, session| {
        session.require_owner()?;
        db.execute(
            "UPDATE offline_sales SET open = false, seen_by = $2, seen_at = $3
             WHERE sale_id = $1 AND open",
            params![id, session.user_id, clock::now()],
        )?;
        match db.exists("SELECT 1 FROM offline_sales WHERE sale_id = $1", [id])? {
            true => Ok(Json(json!({ "sale_id": id }))),
            false => Err(ApiError::not_found()),
        }
    })
    .await
}
