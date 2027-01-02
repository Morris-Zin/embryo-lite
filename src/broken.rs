//! Goods that customers brought back broken. They never go into stock. They wait on a list
//! until someone at the head office has them in hand and decides.
//!
//! Their cost stays part of the sale, so the shop that sold them loses it on the day they
//! come back. Goods that turn out fine join a shop's stock as a stock count change.

use std::collections::BTreeSet;

use crate::db::{Connection, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name};
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history::{Filter, object};
use crate::layers::Layers;
use crate::links;
use crate::money;
use crate::parties::optional;
use crate::rights::Right;
use crate::sales::checked_date;
use crate::stock::{Source, Stock};
use crate::vouchers::{parse, post_once};

/// Broken goods nobody checked yet, newest first. Staff see those they took back.
pub async fn waiting(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    let (shop, own) = if session.may(Right::CheckBroken) {
        (filter.shop_id, None)
    } else {
        session.require(Right::TakeReturns)?;
        (
            Some(session.readable_shop(filter.shop_id)?),
            session.only_own(session.may(Right::SeeAllVouchers)),
        )
    };
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT l.id, r.business_date AS date, r.number AS return_number, r.shop_id,
                            h.name AS shop, l.product_id, p.code, p.name, p.sale_unit AS unit,
                            l.qty, l.broken_left AS left_qty
                     FROM sale_return_lines l JOIN sale_returns r ON r.id = l.return_id
                     JOIN shops h ON h.id = r.shop_id JOIN products p ON p.id = l.product_id
                     WHERE l.broken_left > 0 AND ($1::BIGINT IS NULL OR r.shop_id = $1)
                       AND ($2::BIGINT IS NULL OR r.user_id = $2) AND l.id < $3
                     ORDER BY l.id DESC LIMIT 100",
                params![shop, own, filter.before_id.unwrap_or(i64::MAX)],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// What was decided, newest first. `shop_id` is the shop that sold the goods.
pub async fn checked(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CheckBroken)?;
    app.db
        .read(move |db| {
            let today = clock::text(clock::today());
            let mut from = checked_date(filter.from.as_deref(), today.clone())?;
            if !session.is_owner() {
                from = from.max(session.earliest_visible(db, session.shop()?)?);
            }
            let to = checked_date(filter.to.as_deref(), today)?;
            // As in put_back, each decision gets the difference of two running shares.
            // Count earlier pieces even outside this page. Multiply in NUMERIC before
            // integer division because a valid line cost times its quantity can overflow.
            let mut rows: Vec<Value> = db.query(
                "SELECT c.id, c.business_date AS date, c.outcome, c.qty, c.note,
                            r.number AS return_number, r.shop_id, h.name AS shop, l.product_id,
                            p.code, p.name, p.sale_unit AS unit, c.to_shop_id,
                            u.username AS checked_by, t.username AS taken_by,
                            (div(part.cost * (part.prior + c.qty), s.qty)
                             - div(part.cost * part.prior, s.qty))::BIGINT AS cost_cents
                     FROM broken_checks c JOIN sale_return_lines l ON l.id = c.return_line_id
                     JOIN sale_returns r ON r.id = l.return_id JOIN shops h ON h.id = r.shop_id
                     JOIN products p ON p.id = l.product_id JOIN users u ON u.id = c.user_id
                     JOIN users t ON t.id = r.user_id
                     LEFT JOIN sale_lines s ON s.id = l.sale_line_id
                     LEFT JOIN right_costs x ON x.sale_line_id = s.id
                     CROSS JOIN LATERAL (
                         SELECT COALESCE(x.cost_cents, s.cost_cents)::NUMERIC AS cost,
                                (SELECT COALESCE(SUM(e.qty), 0) FROM sale_return_lines e
                                 WHERE e.sale_line_id = s.id AND e.id < l.id)
                              + (SELECT COALESCE(SUM(e.qty), 0) FROM broken_checks e
                                 WHERE e.return_line_id = l.id AND e.id < c.id) AS prior
                     ) part
                     WHERE c.business_date BETWEEN $1 AND $2 AND ($3::BIGINT IS NULL OR r.shop_id = $3)
                       AND c.id < $4
                     ORDER BY c.id DESC LIMIT 100",
                params![
                    from,
                    to,
                    filter.shop_id,
                    filter.before_id.unwrap_or(i64::MAX)
                ],
                object,
            )?;
            for fields in rows.iter_mut().filter_map(Value::as_object_mut) {
                if !session.is_owner() {
                    fields.remove("checked_by");
                    fields.remove("taken_by");
                }
                if !session.may(Right::SeeCosts) {
                    fields.remove("cost_cents");
                }
            }
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    /// Received, and really broken.
    Damaged,
    /// Received and fine. It joins the stock of the checker's shop.
    Good,
    /// Never arrived. Only the owner can say so.
    Missing,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    qty: i64,
    outcome: Outcome,
    note: Option<String>,
}

pub async fn check(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Check = parse(&body)?;
    let route = format!("broken/{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        decide(db, session, id, &input)
    })
    .await
}

fn decide(db: &Connection, session: &Session, id: i64, input: &Check) -> ApiResult<Value> {
    session.require(Right::CheckBroken)?;
    if input.outcome == Outcome::Missing {
        session.require_owner()?;
    }
    let qty = money::check_qty(input.qty)?;
    let note = optional(input.note.as_deref(), 500)?.unwrap_or_default();
    lock::keep_links(db)?;
    lock::row(db, "sale_return_lines", id)?;
    let left: i64 = db
        .query_opt(
            "SELECT broken_left FROM sale_return_lines WHERE id = $1 AND broken",
            [id],
            |row| row.get(0),
        )?
        .ok_or_else(ApiError::not_found)?;
    if qty > left {
        return Err(ApiError::conflict("more_than_waiting").with(json!({ "left_qty": left })));
    }
    let date = clock::text(clock::today());
    let (outcome, to_shop) = match input.outcome {
        Outcome::Damaged => ("damaged", None),
        Outcome::Missing => ("missing", None),
        Outcome::Good => ("good", Some(session.shop()?)),
    };
    let decision = db.insert(
        "INSERT INTO broken_checks (return_line_id, outcome, qty, note, to_shop_id, user_id, business_date)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
        params![id, outcome, qty, note, to_shop, session.user_id, date],
    )?;
    if let Some(shop) = to_shop {
        let source = Source {
            shop,
            kind: "count",
            ref_id: None,
            line: Some(decision),
            adjustment: None,
        };
        put_back(db, session, &date, source, id, qty)?;
    }
    db.execute(
        "UPDATE sale_return_lines SET broken_left = broken_left - $2 WHERE id = $1",
        [id, qty],
    )?;
    let product = db.query_one(
        "SELECT product_id FROM sale_return_lines WHERE id = $1",
        [id],
        |row| row.get(0),
    )?;
    Did::new("broken")
        .of(id)
        .called(Name::Product(product))
        .with("outcome", outcome)
        .with("qty", qty)
        .with("note", note)
        .save(db, session)?;
    Ok(json!({ "id": id, "left_qty": left - qty }))
}

/// Puts goods into stock at their part of what the sale cost, or like a return without a
/// voucher if the sale is not known. `costs` plays this again.
fn put_back(
    db: &Connection,
    session: &Session,
    date: &str,
    source: Source,
    line: i64,
    qty: i64,
) -> ApiResult<()> {
    let (from, sold_as, last): (i64, Option<i64>, i64) = db.query_one(
        "SELECT COALESCE(l.stock_product_id, l.product_id),
                COALESCE(s.stock_product_id, s.product_id), l.last_conversion_id
         FROM sale_return_lines l LEFT JOIN sale_lines s ON s.id = l.sale_line_id
         WHERE l.id = $1",
        [line],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    // The code may have become a packing code since.
    let now = links::back_to(db, from, 0, last)?;
    // A purchase being voided changes what these goods cost, so their stock is locked first.
    let products = BTreeSet::from_iter(sold_as.into_iter().chain([now.id]));
    let mut stock = Stock::lock(db, session.user_id, date, &[source.shop], products)?;
    let (units, before, sold, estimated): (i64, i64, Option<(i64, i64)>, Option<bool>) = db
        .query_one(
            "SELECT l.units,
                l.qty - l.broken_left
                    + (SELECT COALESCE(SUM(e.qty), 0) FROM sale_return_lines e
                       WHERE e.sale_line_id = s.id AND e.id < l.id),
                s.qty, COALESCE(x.cost_cents, s.cost_cents),
                (SELECT cost_unknown FROM stock_moves m
                 WHERE m.kind = 'sale' AND m.ref_id = s.sale_id AND m.line_id = s.id
                   AND m.estimated_cents IS NOT NULL)
         FROM sale_return_lines l LEFT JOIN sale_lines s ON s.id = l.sale_line_id
         LEFT JOIN right_costs x ON x.sale_line_id = s.id
         WHERE l.id = $1",
            [line],
            |row| {
                let sold: Option<i64> = row.get(2)?;
                let cost: Option<i64> = row.get(3)?;
                Ok((row.get(0)?, row.get(1)?, sold.zip(cost), row.get(4)?))
            },
        )?;
    let pieces = now.pieces(money::check_qty(qty.saturating_mul(units))?)?;
    let cost = match sold {
        // Differences of running totals, so several parts add up to the whole.
        Some((sold, cost)) => {
            money::share(cost, before + qty, sold) - money::share(cost, before, sold)
        }
        None if !stock.has_known_cost(now.id) => 0,
        None => stock.return_value(now.id, pieces)?,
    };
    let goods = Layers::one(pieces, cost);
    match estimated {
        Some(unknown) => stock.put_estimated(source, now.id, (0, 0), &goods, unknown)?,
        None => stock.put_layers(source, now.id, &goods, false)?,
    }
    stock.save()
}
