use axum::Json;
use axum::extract::{Query, State};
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
use crate::parties::{optional, required};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::suppliers;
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
        session.require(Right::EnterExpenses)?;
        let shop = session.shop()?;
        let category = required(&input.category, "category_required")?;
        let note = optional(Some(&input.note), 500)?.unwrap_or_default();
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
                note, amount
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

/// The owner sees every shop unless they name one. Others only see their own.
pub fn report_shop(session: &Session, named: Option<i64>) -> ApiResult<Option<i64>> {
    match session.is_owner() {
        true => Ok(named),
        false => session.readable_shop(named).map(Some),
    }
}

/// One shop's totals over some days, from the table that every voucher keeps up to date.
#[derive(Default)]
struct Totals {
    vouchers: i64,
    sales: i64,
    due: i64,
    returns: i64,
    refunds: i64,
    receipts: i64,
    expenses: i64,
    goods_cost: i64,
    counts: i64,
    corrections: i64,
}

impl Totals {
    /// Both dates are included.
    fn between(db: &Connection, shop: i64, from: &str, to: &str) -> ApiResult<Self> {
        Ok(db
            .prepare_cached(
                "SELECT SUM(vouchers), SUM(sales_cents), SUM(due_cents), SUM(returns_cents),
                        SUM(refunds_cents), SUM(receipts_cents), SUM(expenses_cents),
                        SUM(goods_cost_cents), SUM(counts_cents), SUM(corrections_cents)
                 FROM day_totals WHERE shop_id = ?1 AND business_date BETWEEN ?2 AND ?3
                 HAVING COUNT(*) > 0",
            )?
            .query_row(params![shop, from, to], |row| {
                Ok(Self {
                    vouchers: row.get(0)?,
                    sales: row.get(1)?,
                    due: row.get(2)?,
                    returns: row.get(3)?,
                    refunds: row.get(4)?,
                    receipts: row.get(5)?,
                    expenses: row.get(6)?,
                    goods_cost: row.get(7)?,
                    counts: row.get(8)?,
                    corrections: row.get(9)?,
                })
            })
            .optional()?
            .unwrap_or_default())
    }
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
            session.require(Right::SeeTotals)?;
            let shop = session.readable_shop(choice.shop_id)?;
            let day = clock::text(clock::today());
            let t = Totals::between(db, shop, &day, &day)?;
            Ok(Json(json!({
                "date": day,
                "shop_id": shop,
                "vouchers": t.vouchers,
                "sales_cents": t.sales,
                "returns_cents": t.returns,
                "net_sales_cents": t.sales - t.returns,
                "received_cents": t.receipts,
                "refunded_cents": t.refunds,
                "net_received_cents": t.receipts - t.refunds,
                "due_from_today_cents": t.due,
                "expenses_cents": t.expenses,
                "paid_to_suppliers_cents": suppliers::paid(db, shop, &day, &day)?,
            })))
        })
        .await
}

/// For the owner, or for one shop's staff with the right. Freight is already inside the cost of goods, so it is not deducted again.
pub async fn profit(
    State(app): State<App>,
    session: Session,
    Query(period): Query<Period>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeProfit)?;
    let only = report_shop(&session, period.shop_id)?;
    app.db
        .read(move |db| {
            let today = clock::text(clock::today());
            let from = checked_date(period.from.as_deref(), today.clone())?;
            let to = checked_date(period.to.as_deref(), today)?;
            let shops: Vec<(i64, String)> = db
                .prepare("SELECT id, name FROM shops WHERE ?1 IS NULL OR id = ?1 ORDER BY id")?
                .query_map([only], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let mut rows = Vec::with_capacity(shops.len());
            for (shop, name) in shops {
                let t = Totals::between(db, shop, &from, &to)?;
                let net_sales = t.sales - t.returns;
                let gross = net_sales - t.goods_cost;
                rows.push(json!({
                    "shop_id": shop,
                    "shop": name,
                    "net_sales_cents": net_sales,
                    "cost_of_goods_cents": t.goods_cost,
                    "gross_profit_cents": gross,
                    "expenses_cents": t.expenses,
                    "stock_count_changes_cents": t.counts,
                    "cost_corrections_cents": t.corrections,
                    "net_profit_cents": gross - t.expenses + t.counts + t.corrections,
                    "net_received_cents": t.receipts - t.refunds,
                    "paid_to_suppliers_cents": suppliers::paid(db, shop, &from, &to)?,
                }));
            }
            Ok(Json(json!({ "from": from, "to": to, "shops": rows })))
        })
        .await
}

/// Who owes how much, to which shop, and since when.
pub async fn debts(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::SeeProfit)?;
    let only = report_shop(&session, None)?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db
                .prepare_cached(
                    // Added up first, so each customer's name is read once.
                    "SELECT s.customer_id, c.name AS customer, c.phone, s.shop_id, h.name AS shop,
                            s.vouchers, s.oldest, s.due_cents
                     FROM (SELECT customer_id, shop_id, COUNT(*) AS vouchers,
                                  MIN(business_date) AS oldest,
                                  SUM(total_cents - returned_cents - paid_cents) AS due_cents
                           FROM sales INDEXED BY sales_unpaid
                           WHERE paid_cents < total_cents - returned_cents
                              AND (?1 IS NULL OR shop_id = ?1)
                           GROUP BY customer_id, shop_id) s
                     JOIN customers c ON c.id = s.customer_id JOIN shops h ON h.id = s.shop_id
                     ORDER BY s.due_cents DESC, s.customer_id, s.shop_id",
                )?
                .query_map([only], object)?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}
