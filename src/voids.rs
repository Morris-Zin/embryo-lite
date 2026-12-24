//! Owner-only undo for purchases, expenses and receipts. Sales are undone with a return.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::costs;
use crate::error::{ApiError, ApiResult};
use crate::parties::required;
use crate::products::{self, Source};
use crate::vouchers::{parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Void {
    reason: String,
}

#[derive(Clone, Copy)]
enum Kind {
    Purchase,
    Expense,
    Receipt,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Purchase => "purchase",
            Self::Expense => "expense",
            Self::Receipt => "receipt",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Purchase => "purchases",
            Self::Expense => "expenses",
            Self::Receipt => "receipts",
        }
    }
}

pub async fn purchase(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::Purchase, id.0, &headers, body.0).await
}

pub async fn expense(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::Expense, id.0, &headers, body.0).await
}

pub async fn receipt(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::Receipt, id.0, &headers, body.0).await
}

async fn void(
    app: App,
    session: Session,
    kind: Kind,
    id: i64,
    headers: &HeaderMap,
    body: Value,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: Void = parse(&body)?;
    let reason = required(&input.reason, "reason_required")?;
    let route = format!("void/{}/{id}", kind.name());
    post_once(&app, session, headers, &route, body, move |db, session| {
        undo(db, session, kind, id, &reason)?;
        Ok(json!({ "id": id, "voided": true }))
    })
    .await
}

pub fn undo_purchase(db: &Connection, session: &Session, id: i64, reason: &str) -> ApiResult<()> {
    undo(db, session, Kind::Purchase, id, reason)
}

fn undo(db: &Connection, session: &Session, kind: Kind, id: i64, reason: &str) -> ApiResult<()> {
    let voided: bool = db
        .query_row(
            &format!("SELECT voided FROM {} WHERE id = ?1", kind.table()),
            [id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(ApiError::not_found)?;
    if voided {
        return Err(ApiError::conflict("already_voided"));
    }
    db.execute(
        &format!("UPDATE {} SET voided = 1 WHERE id = ?1", kind.table()),
        [id],
    )?;
    match kind {
        Kind::Purchase => take_back_goods(db, session, id)?,
        Kind::Receipt => owe_again(db, id)?,
        Kind::Expense => {}
    }
    db.execute(
        "INSERT INTO voids (kind, ref_id, user_id, reason, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![kind.name(), id, session.user_id, reason, clock::now()],
    )?;
    Ok(())
}

/// Puts the money back on the customer's account.
fn owe_again(db: &Connection, id: i64) -> ApiResult<()> {
    let (sale, amount, paid, customer): (i64, i64, i64, Option<i64>) = db.query_row(
        "SELECT s.id, r.amount_cents, s.paid_cents, s.customer_id
         FROM receipts r JOIN sales s ON s.id = r.sale_id WHERE r.id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if customer.is_none() {
        return Err(ApiError::invalid("credit_needs_customer"));
    }
    if amount > paid {
        return Err(ApiError::conflict("money_already_refunded"));
    }
    db.execute(
        "UPDATE sales SET paid_cents = paid_cents - ?2 WHERE id = ?1",
        [sale, amount],
    )?;
    Ok(())
}

/// Removes the goods, then corrects every shop's stock value and profit as if the
/// purchase had never been entered.
fn take_back_goods(db: &Connection, session: &Session, id: i64) -> ApiResult<()> {
    let shop: i64 = db.query_row("SELECT shop_id FROM purchases WHERE id = ?1", [id], |row| {
        row.get(0)
    })?;
    let date = clock::text(clock::today());
    let source = Source {
        shop,
        user: session.user_id,
        date: &date,
        kind: "void",
        ref_id: Some(id),
    };
    let lines: Vec<(i64, i64, i64)> = db
        .prepare_cached(
            "SELECT COALESCE(stock_product_id, product_id) AS holder, SUM(stock_qty * units),
                    SUM(amount_cents + freight_cents)
             FROM purchase_lines WHERE purchase_id = ?1 GROUP BY holder",
        )?
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    for (product, qty, value) in lines {
        let became_pieces = db
            .prepare_cached(
                "SELECT 1 FROM stock_moves m JOIN products p ON p.id = m.product_id
                 WHERE m.kind = 'purchase' AND m.ref_id = ?1 AND m.product_id = ?2
                   AND m.id <= p.linked_after_move",
            )?
            .exists([id, product])?;
        if became_pieces {
            return Err(ApiError::conflict("goods_already_used")
                .with(json!({ "product_id": product, "on_hand": 0, "needed": qty })));
        }
        products::undo_stock_in(db, source, product, qty, value)?;
        costs::correct(db, source, product)?;
    }
    Ok(())
}
