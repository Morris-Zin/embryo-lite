//! What the shops owe their suppliers. Transport is not part of it: someone else is paid
//! for that.

use crate::db::{self, Connection, lock, params};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::App;
use crate::activity::{Did, Name};
use crate::auth::Session;
use crate::cash;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money;
use crate::photos::{self, Kind};
use crate::reports::report_shop;
use crate::rights::Right;
use crate::vouchers::{Sent, next_number, parse, still};

/// Records what was paid when the purchase was entered, and returns it.
///
/// A purchase that takes the place of another one also takes over its payments, because
/// that money really went out on those days. A method that is named goes for all of them.
pub fn pay_new(
    db: &Connection,
    session: &Session,
    purchase: i64,
    goods: i64,
    (asked, mut method): (Option<i64>, Option<i64>),
    replaces: Option<i64>,
) -> ApiResult<i64> {
    let replaced: Option<(i64, i64)> = replaces
        .map(|id| {
            db.query_one(
                "SELECT goods_cents, paid_cents FROM purchases WHERE id = $1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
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
            "UPDATE supplier_payments SET purchase_id = $2 WHERE purchase_id = $1 AND NOT voided",
            [id, purchase],
        )?;
        db.execute("UPDATE purchases SET paid_cents = 0 WHERE id = $1", [id])?;
        missing -= before;
        method = pay_differently(db, session, purchase, method)?;
    }
    if missing > 0 {
        record(db, session, purchase, method, missing)?;
    }
    db.execute(
        "UPDATE purchases SET paid_cents = $2 WHERE id = $1",
        [purchase, paid],
    )?;
    Ok(paid)
}

/// Corrects how a purchase was paid if a method is named, and returns how the rest is paid:
/// like the newest payment, if none is named.
fn pay_differently(
    db: &Connection,
    session: &Session,
    purchase: i64,
    method: Option<i64>,
) -> ApiResult<Option<i64>> {
    let Some(named) = method else {
        return Ok(db.query_opt(
            "SELECT method_id FROM supplier_payments WHERE purchase_id = $1 AND NOT voided
             ORDER BY id DESC LIMIT 1",
            [purchase],
            |row| row.get(0),
        )?);
    };
    let others = db.exists(
        "SELECT 1 FROM supplier_payments
         WHERE purchase_id = $1 AND NOT voided AND method_id <> $2 AND user_id <> $3",
        [purchase, named, session.user_id],
    )?;
    if others && !session.may(Right::FixRecentVouchers) {
        session.require(Right::PaySuppliers)?;
    }
    db.execute(
        &format!(
            "UPDATE supplier_payments SET method_id = {}
             WHERE purchase_id = $1 AND NOT voided AND method_id <> $2",
            cash::method("$2")
        ),
        [purchase, named],
    )?;
    Ok(method)
}

/// Takes `amount` off the newest payments of a purchase that is being corrected.
/// Payments that someone else made need a right of their own.
fn lower(db: &Connection, session: &Session, purchase: i64, mut amount: i64) -> ApiResult<()> {
    let payments: Vec<(i64, i64, i64)> = db.query(
        "SELECT id, amount_cents, user_id FROM supplier_payments
             WHERE purchase_id = $1 AND NOT voided ORDER BY id DESC",
        [purchase],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    for (id, paid, user) in payments {
        if amount <= 0 {
            break;
        }
        if user != session.user_id && !session.may(Right::FixRecentVouchers) {
            session.require(Right::PaySuppliers)?;
        }
        if amount < paid {
            db.execute(
                "UPDATE supplier_payments SET amount_cents = amount_cents - $2 WHERE id = $1",
                [id, amount],
            )?;
        } else {
            db.execute(
                "UPDATE supplier_payments SET voided = true WHERE id = $1",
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

static PAYMENT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO supplier_payments (number, shop_id, purchase_id, user_id, business_date,
                                        amount_cents, method_id)
         VALUES ($1, $2, $3, $4, $5, $6, {})",
        cash::method("$7")
    )
});

fn record(
    db: &Connection,
    session: &Session,
    purchase: i64,
    method: Option<i64>,
    amount: i64,
) -> ApiResult<String> {
    let shop = session.shop()?;
    let number = next_number(db, shop, "SP")?;
    db.execute(
        &PAYMENT,
        params![
            number,
            shop,
            purchase,
            session.user_id,
            clock::text(clock::today()),
            amount,
            method
        ],
    )?;
    Ok(number)
}

/// A purchase that is voided takes its payments with it.
pub fn forget_payments(db: &Connection, purchase: i64) -> ApiResult<()> {
    db.execute(
        "UPDATE supplier_payments SET voided = true WHERE purchase_id = $1",
        [purchase],
    )?;
    db.execute(
        "UPDATE purchases SET paid_cents = 0 WHERE id = $1",
        [purchase],
    )?;
    Ok(())
}

/// Puts the amount of a voided payment back on the purchase.
pub fn owe_again(db: &Connection, payment: i64) -> ApiResult<()> {
    db.execute(
        "UPDATE purchases SET paid_cents = paid_cents - p.amount_cents
         FROM supplier_payments p WHERE p.id = $1 AND purchases.id = p.purchase_id",
        [payment],
    )?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPayment {
    amount_cents: i64,
    /// What was still owed when they looked.
    seen_due_cents: i64,
    /// How it was paid. Left out: in cash.
    method_id: Option<i64>,
    /// Waiting photos that belong to it.
    #[serde(default)]
    photos: Vec<i64>,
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
    let sent = Sent::new(&headers, &route, session.shop().ok(), &body)?;
    let work = move |db: &Connection, session: &Session| {
        session.require(Right::PaySuppliers)?;
        let supplier = supplier_of(db, "purchases", id)?;
        lock::suppliers(db, &[supplier])?;
        lock::keep_links(db)?;
        lock::row(db, "purchases", id)?;
        let due: i64 = db
            .query_opt(
                "SELECT goods_cents - paid_cents - credited_cents FROM purchases
                 WHERE id = $1 AND shop_id = $2 AND NOT voided",
                [id, session.shop()?],
                |row| row.get(0),
            )?
            .ok_or_else(ApiError::not_found)?;
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        still("due_changed", "seen_due_cents", input.seen_due_cents, due)?;
        if amount > due {
            return Err(more_than_due(due));
        }
        db.execute(
            "UPDATE purchases SET paid_cents = paid_cents + $2 WHERE id = $1",
            [id, amount],
        )?;
        let number = record(db, session, id, input.method_id, amount)?;
        photos::attach_to_number(db, session, Kind::SupplierPayment, &number, &input.photos)?;
        let purchase: String =
            db.query_one("SELECT number FROM purchases WHERE id = $1", [id], |row| {
                row.get(0)
            })?;
        Did::new("supplier_payment")
            .numbered(&number)
            .about(Name::Supplier(supplier))
            .worth(amount)
            .with("purchase", purchase)
            .save(db, session)?;
        Ok(json!({ "number": number, "due_cents": due - amount }))
    };
    sent.post_with_reply(&app, session, work, |_, session, _| {
        session.require(Right::PaySuppliers)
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
            let rows: Vec<Value> = db.query(
                "SELECT id, number, business_date AS date, goods_cents, paid_cents,
                            credited_cents, old_debt,
                            goods_cents - paid_cents - credited_cents AS due_cents
                     FROM purchases WHERE supplier_id = $1 AND shop_id = $2
                       AND NOT voided AND paid_cents + credited_cents < goods_cents
                     ORDER BY business_date, id",
                [supplier, shop],
                object,
            )?;
            Ok(Json(Value::Array(rows)))
        })
        .await
}

/// The returns to this supplier that it still has to give something for, in the caller's shop.
pub async fn open_returns(
    State(app): State<App>,
    session: Session,
    Path(supplier): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::PaySuppliers)?;
    let shop = session.shop()?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT id, number, business_date AS date, total_cents, received_cents, credited_cents,
                        total_cents - received_cents - credited_cents AS open_cents
                 FROM purchase_returns WHERE supplier_id = $1 AND shop_id = $2 AND NOT voided
                   AND received_cents + credited_cents < total_cents ORDER BY id",
                [supplier, shop],
                object,
            )?;
            Ok(Json(Value::Array(rows)))
        })
        .await
}

/// Which supplier is owed how much, by which shop, and since when. Or the other way round: what
/// a supplier still has to give for goods that went back.
pub async fn debts(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::PaySuppliers)?;
    let only = report_shop(&session, None)?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT v.supplier_id, p.name AS supplier, p.phone, v.shop_id, h.name AS shop,
                        COUNT(*) FILTER (WHERE v.due > 0) AS vouchers, MIN(v.business_date) AS oldest,
                        SUM(v.due)::BIGINT AS due_cents, SUM(v.open)::BIGINT AS open_cents
                 FROM (SELECT supplier_id, shop_id, business_date,
                              goods_cents - paid_cents - credited_cents AS due, 0 AS open
                       FROM purchases
                       WHERE NOT voided AND paid_cents + credited_cents < goods_cents
                       UNION ALL
                       SELECT supplier_id, shop_id, business_date, 0,
                              total_cents - received_cents - credited_cents
                       FROM purchase_returns
                       WHERE NOT voided AND received_cents + credited_cents < total_cents) v
                 JOIN suppliers p ON p.id = v.supplier_id JOIN shops h ON h.id = v.shop_id
                 WHERE $1::BIGINT IS NULL OR v.shop_id = $1
                 GROUP BY v.supplier_id, p.name, p.phone, v.shop_id, h.name
                 ORDER BY due_cents DESC, open_cents DESC, v.supplier_id, v.shop_id",
                [only],
                object,
            )?;
            Ok(Json(Value::Array(rows)))
        })
        .await
}

/// The supplier of a voucher that `table` holds. It never changes.
pub fn supplier_of(db: &Connection, table: &str, id: i64) -> ApiResult<i64> {
    db.query_opt(
        &format!("SELECT supplier_id FROM {table} WHERE id = $1"),
        [id],
        |row| row.get(0),
    )?
    .ok_or_else(ApiError::not_found)
}

/// Sets what a supplier owes a shop against what the shop owes it, the oldest first. So never
/// both owe each other. `first` is the purchase that gets cheaper before others do. The
/// supplier must be locked.
pub fn settle(db: &Connection, supplier: i64, shop: i64, first: Option<i64>) -> ApiResult<()> {
    let left = |row: &db::Row| Ok((row.get::<i64>(0)?, row.get::<i64>(1)?));
    let returns = db.query(
        "SELECT id, total_cents - received_cents - credited_cents FROM purchase_returns
         WHERE supplier_id = $1 AND shop_id = $2 AND NOT voided
           AND received_cents + credited_cents < total_cents ORDER BY id",
        [supplier, shop],
        left,
    )?;
    if returns.is_empty() {
        return Ok(());
    }
    let unpaid = db.query(
        "SELECT id, goods_cents - paid_cents - credited_cents FROM purchases
         WHERE supplier_id = $1 AND shop_id = $2 AND NOT voided
           AND paid_cents + credited_cents < goods_cents
         ORDER BY id IS DISTINCT FROM $3::BIGINT, business_date, id",
        params![supplier, shop, first],
        left,
    )?;
    for (from, to, amount) in pair(returns, unpaid) {
        db.execute(
            "INSERT INTO supplier_credits AS c (return_id, purchase_id, amount_cents)
             VALUES ($1, $2, $3) ON CONFLICT (return_id, purchase_id)
             DO UPDATE SET amount_cents = c.amount_cents + excluded.amount_cents",
            [from, to, amount],
        )?;
        db.execute(
            "UPDATE purchase_returns SET credited_cents = credited_cents + $2 WHERE id = $1",
            [from, amount],
        )?;
        db.execute(
            "UPDATE purchases SET credited_cents = credited_cents + $2 WHERE id = $1",
            [to, amount],
        )?;
    }
    Ok(())
}

/// Uses up amounts of one list with those of the other, in order.
fn pair(from: Vec<(i64, i64)>, mut to: Vec<(i64, i64)>) -> Vec<(i64, i64, i64)> {
    let mut pairs = Vec::new();
    let mut next = 0;
    for (id, mut left) in from {
        while left > 0
            && let Some((other, room)) = to.get_mut(next)
        {
            let amount = left.min(*room);
            pairs.push((id, *other, amount));
            left -= amount;
            *room -= amount;
            next += usize::from(*room == 0);
        }
    }
    pairs
}

/// Takes back what `settle` did for one purchase, or for one return.
pub fn unsettle(db: &Connection, side: Side, id: i64) -> ApiResult<()> {
    let (own, other, table, other_table) = match side {
        Side::Purchase => ("purchase_id", "return_id", "purchases", "purchase_returns"),
        Side::Return => ("return_id", "purchase_id", "purchase_returns", "purchases"),
    };
    db.execute(
        &format!(
            "UPDATE {other_table} o SET credited_cents = o.credited_cents - c.amount_cents
             FROM supplier_credits c WHERE c.{own} = $1 AND o.id = c.{other}"
        ),
        [id],
    )?;
    db.execute(
        &format!("DELETE FROM supplier_credits WHERE {own} = $1"),
        [id],
    )?;
    db.execute(
        &format!("UPDATE {table} SET credited_cents = 0 WHERE id = $1"),
        [id],
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Side {
    Purchase,
    Return,
}

#[derive(Default)]
pub struct Payments {
    pub paid: i64,
    pub refunded: i64,
    pub freight: i64,
}

/// Each source has its own dates and may have many rows per shop. Add
/// them independently so joining a payment to several refunds cannot
/// multiply it. Fetch all requested shops in one trip.
pub fn payments(
    db: &Connection,
    shop: Option<i64>,
    from: &str,
    to: &str,
) -> ApiResult<HashMap<i64, Payments>> {
    let rows = db.query(
        "SELECT h.id,
            (SELECT COALESCE(SUM(amount_cents), 0) FROM supplier_payments
             WHERE shop_id = h.id AND NOT voided AND business_date BETWEEN $2 AND $3),
            (SELECT COALESCE(SUM(amount_cents), 0) FROM supplier_refunds
             WHERE shop_id = h.id AND NOT voided AND business_date BETWEEN $2 AND $3),
            (SELECT COALESCE(SUM(freight_cents), 0)::BIGINT FROM purchases
             WHERE shop_id = h.id AND NOT voided AND freight_cents > 0
               AND freight_date BETWEEN $2 AND $3)
         FROM shops h WHERE $1::BIGINT IS NULL OR h.id = $1",
        params![shop, from, to],
        |row| {
            Ok((
                row.get(0)?,
                Payments {
                    paid: row.get(1)?,
                    refunded: row.get(2)?,
                    freight: row.get(3)?,
                },
            ))
        },
    )?;
    Ok(rows.into_iter().collect())
}
