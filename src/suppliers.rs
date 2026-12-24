//! What the shops owe their suppliers. Transport is not part of it: someone else is paid
//! for that.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money;
use crate::reports::report_shop;
use crate::rights::Right;
use crate::vouchers::{next_number, parse, post_once};

/// Records what was paid when the purchase was entered, and returns it.
///
/// A purchase that takes the place of another one also takes over its payments, because
/// that money really went out on those days.
pub fn pay_new(
    db: &Connection,
    session: &Session,
    purchase: i64,
    goods: i64,
    asked: Option<i64>,
    replaces: Option<i64>,
) -> ApiResult<i64> {
    let replaced: Option<(i64, i64)> = replaces
        .map(|id| {
            db.prepare_cached("SELECT goods_cents, paid_cents FROM purchases WHERE id = ?1")?
                .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
        })
        .transpose()?;
    let paid = match (asked, replaced) {
        (Some(paid), _) => money::check_cents(paid)?,
        (None, Some((goods_before, paid))) if paid < goods_before => paid.min(goods),
        (None, _) => goods,
    };
    if paid > goods {
        return Err(more_than_due(goods));
    }
    let mut missing = paid;
    if let (Some(id), Some((_, before))) = (replaces, replaced) {
        lower(db, session, id, before - paid)?;
        db.execute(
            "UPDATE supplier_payments SET purchase_id = ?2 WHERE purchase_id = ?1 AND voided = 0",
            [id, purchase],
        )?;
        db.execute("UPDATE purchases SET paid_cents = 0 WHERE id = ?1", [id])?;
        missing -= before;
    }
    if missing > 0 {
        record(db, session, purchase, missing)?;
    }
    db.execute(
        "UPDATE purchases SET paid_cents = ?2 WHERE id = ?1",
        [purchase, paid],
    )?;
    Ok(paid)
}

/// Takes `amount` off the newest payments of a purchase that is being corrected.
/// Payments that someone else made need a right of their own.
fn lower(db: &Connection, session: &Session, purchase: i64, mut amount: i64) -> ApiResult<()> {
    let payments: Vec<(i64, i64, i64)> = db
        .prepare_cached(
            "SELECT id, amount_cents, user_id FROM supplier_payments
             WHERE purchase_id = ?1 AND voided = 0 ORDER BY id DESC",
        )?
        .query_map([purchase], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    for (id, paid, user) in payments {
        if amount <= 0 {
            break;
        }
        if user != session.user_id && !session.may(Right::FixRecentVouchers) {
            session.require(Right::PaySuppliers)?;
        }
        if amount < paid {
            db.execute(
                "UPDATE supplier_payments SET amount_cents = amount_cents - ?2 WHERE id = ?1",
                [id, amount],
            )?;
        } else {
            db.execute(
                "UPDATE supplier_payments SET voided = 1 WHERE id = ?1",
                [id],
            )?;
        }
        amount -= paid;
    }
    Ok(())
}

fn more_than_due(due: i64) -> ApiError {
    ApiError::invalid("paid_more_than_due").with(json!({ "due_cents": due }))
}

fn record(db: &Connection, session: &Session, purchase: i64, amount: i64) -> ApiResult<String> {
    let shop = session.shop()?;
    let number = next_number(db, shop, "SP")?;
    db.execute(
        "INSERT INTO supplier_payments (number, shop_id, purchase_id, user_id, business_date, amount_cents)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![number, shop, purchase, session.user_id, clock::text(clock::today()), amount],
    )?;
    Ok(number)
}

/// A purchase that is voided takes its payments with it.
pub fn forget_payments(db: &Connection, purchase: i64) -> ApiResult<()> {
    db.execute(
        "UPDATE supplier_payments SET voided = 1 WHERE purchase_id = ?1",
        [purchase],
    )?;
    db.execute(
        "UPDATE purchases SET paid_cents = 0 WHERE id = ?1",
        [purchase],
    )?;
    Ok(())
}

/// Puts the amount of a voided payment back on the purchase.
pub fn owe_again(db: &Connection, payment: i64) -> ApiResult<()> {
    db.execute(
        "UPDATE purchases SET paid_cents = paid_cents - p.amount_cents
         FROM supplier_payments p WHERE p.id = ?1 AND purchases.id = p.purchase_id",
        [payment],
    )?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPayment {
    amount_cents: i64,
}

pub async fn pay(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewPayment = parse(&body)?;
    let route = format!("supplier-payment/{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::PaySuppliers)?;
        let due: i64 = db
            .prepare_cached(
                "SELECT goods_cents - paid_cents FROM purchases
                 WHERE id = ?1 AND shop_id = ?2 AND voided = 0",
            )?
            .query_row([id, session.shop()?], |row| row.get(0))
            .optional()?
            .ok_or_else(ApiError::not_found)?;
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        if amount > due {
            return Err(more_than_due(due));
        }
        db.execute(
            "UPDATE purchases SET paid_cents = paid_cents + ?2 WHERE id = ?1",
            [id, amount],
        )?;
        let number = record(db, session, id, amount)?;
        Ok(json!({ "number": number, "due_cents": due - amount }))
    })
    .await
}

/// The purchases of the caller's shop that this supplier is still owed for.
pub async fn unpaid(
    State(app): State<App>,
    session: Session,
    Path(supplier): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::PaySuppliers)?;
    let shop = session.shop()?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db
                .prepare_cached(
                    "SELECT id, number, business_date AS date, goods_cents, paid_cents,
                            goods_cents - paid_cents AS due_cents
                     FROM purchases WHERE supplier_id = ?1 AND shop_id = ?2
                       AND voided = 0 AND paid_cents < goods_cents ORDER BY id",
                )?
                .query_map([supplier, shop], object)?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// Which supplier is owed how much, by which shop, and since when.
pub async fn debts(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::PaySuppliers)?;
    let only = report_shop(&session, None)?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db
                .prepare_cached(
                    "SELECT v.supplier_id, p.name AS supplier, p.phone, v.shop_id, h.name AS shop,
                            COUNT(*) AS vouchers, MIN(v.business_date) AS oldest,
                            SUM(v.goods_cents - v.paid_cents) AS due_cents
                     FROM purchases v JOIN suppliers p ON p.id = v.supplier_id
                     JOIN shops h ON h.id = v.shop_id
                     WHERE v.voided = 0 AND v.paid_cents < v.goods_cents
                       AND (?1 IS NULL OR v.shop_id = ?1)
                     GROUP BY v.supplier_id, v.shop_id
                     ORDER BY due_cents DESC, v.supplier_id, v.shop_id",
                )?
                .query_map([only], object)?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// Money that went to suppliers from one shop between two dates, both included.
pub fn paid(db: &Connection, shop: i64, from: &str, to: &str) -> ApiResult<i64> {
    Ok(db
        .prepare_cached(
            "SELECT COALESCE(SUM(amount_cents), 0) FROM supplier_payments
             WHERE shop_id = ?1 AND voided = 0 AND business_date BETWEEN ?2 AND ?3",
        )?
        .query_row(params![shop, from, to], |row| row.get(0))?)
}
