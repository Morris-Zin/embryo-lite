use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::parties::required;
use crate::sales::checked_date;
use crate::vouchers::{next_number, parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewExpense {
    category: String,
    #[serde(default)]
    note: String,
    amount_cents: i64,
}

pub async fn add_expense(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewExpense = parse(&body)?;
    post_once(&app, session, &headers, "expense", body, move |db, session| {
        let shop = session.shop()?;
        let category = required(&input.category, "category_required")?;
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        let number = next_number(db, shop, "E")?;
        db.execute(
            "INSERT INTO expenses (number, shop_id, user_id, business_date, category, note, amount_cents)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                number, shop, session.user_id, clock::text(clock::today()), category,
                input.note.trim(), amount
            ],
        )?;
        Ok(json!({ "id": db.last_insert_rowid(), "number": number }))
    })
    .await
}

#[derive(Deserialize)]
pub struct ShopChoice {
    shop_id: Option<i64>,
}

#[derive(Deserialize)]
pub struct Period {
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
}

/// Adds up `column` for one shop between two dates, both included.
fn total(
    db: &Connection,
    table: &str,
    column: &str,
    shop: i64,
    from: &str,
    to: &str,
) -> ApiResult<i64> {
    let sql = format!(
        "SELECT COALESCE(SUM({column}), 0) FROM {table}
         WHERE shop_id = ?1 AND business_date BETWEEN ?2 AND ?3"
    );
    Ok(db
        .prepare_cached(&sql)?
        .query_row(params![shop, from, to], |row| row.get(0))?)
}

/// Today for one shop. Sales and money received are separate: credit sales add to the
/// first only, and payments for older sales add to the second only.
pub async fn today(
    State(app): State<App>,
    session: Session,
    Query(choice): Query<ShopChoice>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let shop = session.readable_shop(choice.shop_id)?;
            let day = clock::text(clock::today());
            let sum = |table, column| total(db, table, column, shop, &day, &day);
            let sales = sum("sales", "total_cents")?;
            let returns = sum("sale_returns", "total_cents")?;
            let received = sum("receipts", "amount_cents")?;
            let refunded = sum("sale_returns", "refund_cents")?;
            Ok(Json(json!({
                "date": day,
                "shop_id": shop,
                "vouchers": sum("sales", "1")?,
                "sales_cents": sales,
                "returns_cents": returns,
                "net_sales_cents": sales - returns,
                "received_cents": received,
                "refunded_cents": refunded,
                "net_received_cents": received - refunded,
                "due_from_today_cents": sum("sales", "total_cents - returned_cents - paid_cents")?,
                "expenses_cents": sum("expenses", "CASE WHEN voided THEN 0 ELSE amount_cents END")?,
            })))
        })
        .await
}

/// Owner only. Freight is already inside the cost of goods, so it is not deducted again.
pub async fn profit(
    State(app): State<App>,
    session: Session,
    Query(period): Query<Period>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let today = clock::text(clock::today());
            let from = checked_date(period.from.as_deref(), today.clone())?;
            let to = checked_date(period.to.as_deref(), today)?;
            let shops: Vec<(i64, String)> = db
                .prepare("SELECT id, name FROM shops WHERE ?1 IS NULL OR id = ?1 ORDER BY id")?
                .query_map([period.shop_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let mut rows = Vec::with_capacity(shops.len());
            for (shop, name) in shops {
                let sum = |table, column| total(db, table, column, shop, &from, &to);
                let net_sales = sum("sales", "total_cents")? - sum("sale_returns", "total_cents")?;
                let cost = sum(
                    "sales",
                    "(SELECT SUM(cost_cents) FROM sale_lines WHERE sale_id = sales.id)",
                )? - sum("sale_returns", "cost_cents")?;
                let expenses = sum("expenses", "CASE WHEN voided THEN 0 ELSE amount_cents END")?;
                let count_changes = sum("stock_moves", "CASE WHEN kind = 'count' THEN value_cents ELSE 0 END")?;
                rows.push(json!({
                    "shop_id": shop,
                    "shop": name,
                    "net_sales_cents": net_sales,
                    "cost_of_goods_cents": cost,
                    "gross_profit_cents": net_sales - cost,
                    "expenses_cents": expenses,
                    "stock_count_changes_cents": count_changes,
                    "net_profit_cents": net_sales - cost - expenses + count_changes,
                    "net_received_cents": sum("receipts", "amount_cents")? - sum("sale_returns", "refund_cents")?,
                }));
            }
            Ok(Json(json!({ "from": from, "to": to, "shops": rows })))
        })
        .await
}
