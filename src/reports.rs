use std::collections::HashMap;

use crate::db::{Connection, lock, params};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::LazyLock;

use crate::App;
use crate::activity::Did;
use crate::auth::{Caller, Session};
use crate::cash;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history::{Filter, object, start};
use crate::money;
use crate::parties::{optional, required};
use crate::photos::{self, Kind};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::suppliers;
use crate::vouchers::{next_number, parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewExpense {
    late: Option<crate::late_entries::Late>,
    category: String,
    #[serde(default)]
    note: String,
    amount_cents: i64,
    /// How it was paid. Left out: in cash.
    method_id: Option<i64>,
    /// Waiting photos that belong to it.
    #[serde(default)]
    photos: Vec<i64>,
}

static EXPENSE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO expenses (number, shop_id, user_id, business_date, category, note, amount_cents,
                               method_id, late)
         VALUES ($1, $2, $3, $4, $5, $6, $7,
            CASE WHEN $10::BIGINT IS NULL THEN {} ELSE
                (SELECT method_id FROM late_entries
                 WHERE id = $10 AND shop_id = $2 AND user_id = $3 AND answered_at IS NULL)
            END, $9::TEXT::JSONB) RETURNING id",
        cash::method_or_box("$8")
    )
});

pub struct Expense {
    pub shop: i64,
    pub user: i64,
    pub date: String,
    pub late: Option<Value>,
    pub category: String,
    pub note: String,
    pub amount: i64,
    pub method: Option<i64>,
}
impl Expense {
    /// A waiting expense already had its method checked when the money left.
    /// For approval use that locked row even if the method is no longer offered.
    pub fn save(&self, db: &Connection, waiting: Option<i64>) -> ApiResult<(i64, String)> {
        let number = next_number(db, self.shop, "E")?;
        let id = db.insert(
            &EXPENSE,
            params![
                number,
                self.shop,
                self.user,
                self.date,
                self.category,
                self.note,
                self.amount,
                self.method,
                self.late.as_ref().map(Value::to_string),
                waiting
            ],
        )?;
        Ok((id, number))
    }
}

pub async fn add_expense(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewExpense = parse(&body)?;
    let body = crate::late_entries::business(body, input.late.as_ref(), &session)?;
    if input.late.is_some() {
        session.require(Right::EnterExpenses)?;
    }
    post_once(
        &app,
        session,
        &headers,
        "expense",
        body,
        move |db, session| {
            session.require(Right::EnterExpenses)?;
            lock::keep_links(db)?;
            let shop = session.shop()?;
            let category = required(&input.category, "category_required")?;
            let note = optional(Some(&input.note), 500)?.unwrap_or_default();
            let amount = money::check_cents(input.amount_cents)?;
            if amount == 0 {
                return Err(ApiError::invalid("invalid_amount"));
            }
            let sent = crate::late_entries::received(input.late.as_ref(), shop)?;
            let expense = Expense {
                shop,
                user: session.user_id,
                date: sent.date,
                late: sent.late,
                category,
                note,
                amount,
                method: input.method_id,
            };
            if let Some(waiting) = crate::late_entries::wait(db, session, &expense, &input.photos)?
            {
                return Ok(waiting);
            }
            let (id, number) = expense.save(db, None)?;
            photos::attach(db, session, Kind::Expense, id, &input.photos)?;
            Did::new("expense")
                .of(id)
                .numbered(&number)
                .worth(amount)
                .with("category", expense.category)
                .unusual(
                    crate::activity::Unusual::LateExpense,
                    expense.late.is_some() && expense.date < clock::text(clock::today()),
                )
                .with("late", expense.late)
                .with("note", expense.note)
                .save(db, session)?;
            Ok(json!({ "id": id, "number": number }))
        },
    )
    .await
}

/// What expenses were called before, the most used first.
pub async fn categories(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::EnterExpenses)?;
    app.db
        .read(|db| {
            let names: Vec<String> = db.query(
                "SELECT category FROM expenses WHERE NOT voided
                 GROUP BY category ORDER BY COUNT(*) DESC, category LIMIT 200",
                (),
                |row| row.get(0),
            )?;
            Ok(Json(json!(names)))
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

/// Totals over some days, from the table that every voucher keeps up to date.
#[derive(Default)]
struct Totals {
    vouchers: i64,
    sales: i64,
    due: i64,
    paid: i64,
    returns: i64,
    refunds: i64,
    receipts: i64,
    expenses: i64,
    discounts: i64,
    sold_qty: i64,
    sold_cost: i64,
    returned_cost: i64,
    counts: i64,
    corrections: i64,
    supplier_returns: i64,
}

impl Totals {
    /// Of one shop or of all. Both dates are included.
    fn between(db: &Connection, shop: Option<i64>, from: &str, to: &str) -> ApiResult<Self> {
        Ok(db
            .query_opt(
                "SELECT SUM(vouchers), SUM(sales_cents), SUM(due_cents), SUM(paid_cents), SUM(returns_cents),
                        SUM(refunds_cents), SUM(receipts_cents), SUM(expenses_cents),
                        SUM(discounts_cents), SUM(sold_qty), SUM(sold_cost_cents),
                        SUM(returned_cost_cents), SUM(counts_cents), SUM(corrections_cents),
                        SUM(supplier_returns_cents)
                 FROM day_totals WHERE ($1::BIGINT IS NULL OR shop_id = $1) AND business_date BETWEEN $2 AND $3
                 HAVING COUNT(*) > 0",
                params![shop, from, to],
                |row| {
                    Ok(Self {
                        vouchers: row.get(0)?,
                        sales: row.get(1)?,
                        due: row.get(2)?,
                        paid: row.get(3)?,
                        returns: row.get(4)?,
                        refunds: row.get(5)?,
                        receipts: row.get(6)?,
                        expenses: row.get(7)?,
                        discounts: row.get(8)?,
                        sold_qty: row.get(9)?,
                        sold_cost: row.get(10)?,
                        returned_cost: row.get(11)?,
                        counts: row.get(12)?,
                        corrections: row.get(13)?,
                        supplier_returns: row.get(14)?,
                    })
                },
            )?
            .unwrap_or_default())
    }
}

/// Today for one shop. Sales and money received are separate: credit sales add to the
/// first only, and payments for older sales add to the second only.
pub async fn today(
    State(app): State<App>,
    caller: Caller,
    Query(choice): Query<ShopChoice>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let session = caller.ask(db)?.done()?;
            session.require(Right::SeeTotals)?;
            let shop = session.readable_shop(choice.shop_id)?;
            let day = clock::text(clock::today());
            let t = Totals::between(db, Some(shop), &day, &day)?;
            let mut report = json!({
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
            });
            // On a day with one purchase this is what the goods cost.
            if session.may(Right::SeeCosts) || session.may(Right::PaySuppliers) {
                report["paid_to_suppliers_cents"] = json!(suppliers::paid(db, shop, &day, &day)?);
                report["received_from_suppliers_cents"] =
                    json!(suppliers::refunded(db, shop, &day, &day)?);
                report["freight_paid_cents"] =
                    json!(suppliers::freight_paid(db, shop, &day, &day)?);
            }
            Ok(Json(report))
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
        .report(move |db| {
            let today = clock::text(clock::today());
            let from = checked_date(period.from.as_deref(), today.clone())?;
            let to = checked_date(period.to.as_deref(), today)?;
            let shops: Vec<(i64, String)> = db.query(
                "SELECT id, name FROM shops WHERE $1::BIGINT IS NULL OR id = $1 ORDER BY id",
                [only],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut rows = Vec::with_capacity(shops.len());
            for (shop, name) in shops {
                let t = Totals::between(db, Some(shop), &from, &to)?;
                let net_sales = t.sales - t.returns;
                let cost = t.sold_cost - t.returned_cost;
                let gross = net_sales - cost;
                rows.push(json!({
                    "shop_id": shop,
                    "shop": name,
                    "net_sales_cents": net_sales,
                    "cost_of_goods_cents": cost,
                    "gross_profit_cents": gross,
                    "expenses_cents": t.expenses,
                    "stock_count_changes_cents": t.counts,
                    "cost_corrections_cents": t.corrections,
                    "supplier_returns_cents": t.supplier_returns,
                    "net_profit_cents":
                        gross - t.expenses + t.counts + t.corrections + t.supplier_returns,
                    "net_received_cents": t.receipts - t.refunds,
                    "paid_to_suppliers_cents": suppliers::paid(db, shop, &from, &to)?,
                    "received_from_suppliers_cents": suppliers::refunded(db, shop, &from, &to)?,
                    "freight_paid_cents": suppliers::freight_paid(db, shop, &from, &to)?,
                }));
            }
            Ok(Json(json!({ "from": from, "to": to, "shops": rows })))
        })
        .await
}

/// Every sale voucher with its lines and what it earned, before expenses.
///
/// A voucher keeps what its goods were taken to cost on the day. Returns, and corrections of
/// that cost, belong to the day they were made, so the totals agree with the profit report.
pub async fn sales_profit(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<SalesProfit>> {
    // It shows everything about every voucher.
    for right in [Right::SeeProfit, Right::SeeAllVouchers, Right::SeeCosts] {
        session.require(right)?;
    }
    let shop = report_shop(&session, filter.shop_id)?;
    app.db
        .report(move |db| {
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?;
            let from = match shop {
                Some(shop) => from.max(session.earliest_visible(db, shop)?),
                None => from,
            };
            let to = checked_date(filter.to.as_deref(), today)?;
            let t = Totals::between(db, shop, &from, &to)?;
            let most = filter.limit.unwrap_or(PAGE).clamp(1, LONG_PAGE);
            let vouchers = earnings(db, shop, &from, &to, filter.before_id, most)?;
            let totals = json!({
                    "vouchers": t.vouchers,
                    "pieces": t.sold_qty,
                    "subtotal_cents": t.sales + t.discounts,
                    "discount_cents": t.discounts,
                    "total_cents": t.sales,
                    "paid_cents": t.paid,
                    "due_cents": t.due,
                    "cost_cents": t.sold_cost,
                    "gross_profit_cents": t.sales - t.sold_cost,
                    "returns_cents": t.returns,
                    "returned_cost_cents": t.returned_cost,
                    "gross_profit_after_returns_cents":
                        t.sales - t.sold_cost - t.returns + t.returned_cost,
            });
            Ok(Json(SalesProfit {
                from,
                to,
                totals,
                vouchers,
            }))
        })
        .await
}

const PAGE: i64 = 100;
/// For a report on paper, which needs all of them. Longer answers would take a slow line, and
/// the memory of a small server, for too long at once.
const LONG_PAGE: i64 = 1000;

// A printed page can have thousands of lines. Serialize them directly, without
// allocating a JSON map and copies of the field names for each one.
// Keep the same field order as the JSON maps.
#[derive(Serialize)]
pub struct SalesProfit {
    from: String,
    to: String,
    totals: Value,
    vouchers: Vec<EarnedVoucher>,
}

#[derive(Serialize)]
struct EarnedVoucher {
    cost_cents: i64,
    created_at: i64,
    credited_cents: i64,
    customer: Option<String>,
    date: String,
    discount_cents: i64,
    due_cents: i64,
    entered_by: String,
    gross_profit_cents: i64,
    id: i64,
    lines: Vec<EarnedLine>,
    number: String,
    paid_cents: i64,
    remark: Option<String>,
    returned_cents: i64,
    salesperson: Option<String>,
    salesperson_id: Option<i64>,
    shop: String,
    shop_id: i64,
    subtotal_cents: i64,
    total_cents: i64,
}

#[derive(Serialize)]
struct EarnedLine {
    amount_cents: i64,
    code: String,
    cost_cents: i64,
    discount_cents: i64,
    foc: bool,
    gross_profit_cents: i64,
    id: i64,
    name: String,
    price_level: Option<i64>,
    product_id: i64,
    qty: i64,
    sale_id: i64,
    unit: String,
    unit_price_cents: i64,
    voucher_discount_cents: i64,
}

/// The newest `most` vouchers before the one with the id `before`.
fn earnings(
    db: &Connection,
    shop: Option<i64>,
    from: &str,
    to: &str,
    before: Option<i64>,
    most: i64,
) -> ApiResult<Vec<EarnedVoucher>> {
    let (day, before) = start(db, "sales", to.to_owned(), before)?;
    // The newest of each shop first, because that needs no sorting.
    let mut vouchers = db.query(
        "SELECT v.id, v.number, v.business_date AS date, v.created_at, v.shop_id, v.shop,
                c.name AS customer, u.username AS entered_by, v.remark,
                v.total_cents + v.discount_cents AS subtotal_cents, v.discount_cents, v.total_cents,
                v.returned_cents, v.paid_cents, v.credited_cents,
                v.total_cents - v.paid_cents - v.credited_cents AS due_cents,
                v.salesperson_id, w.name AS salesperson
         FROM (SELECT s.*, h.name AS shop FROM shops h CROSS JOIN LATERAL (
                   SELECT * FROM sales
                   WHERE shop_id = h.id AND business_date >= $2 AND NOT old_debt
                     AND (business_date, id) < ($3, $4)
                   ORDER BY business_date DESC, id DESC LIMIT $5) s
               WHERE $1::BIGINT IS NULL OR h.id = $1
               ORDER BY s.business_date DESC, s.id DESC LIMIT $5) v
         JOIN users u ON u.id = v.user_id LEFT JOIN customers c ON c.id = v.customer_id
             LEFT JOIN people w ON w.id = v.salesperson_id
         ORDER BY v.business_date DESC, v.id DESC",
        params![shop, from, day, before, most],
        |row| {
            Ok(EarnedVoucher {
                id: row.get(0)?,
                number: row.get(1)?,
                date: row.get(2)?,
                created_at: row.get(3)?,
                shop_id: row.get(4)?,
                shop: row.get(5)?,
                customer: row.get(6)?,
                entered_by: row.get(7)?,
                remark: row.get(8)?,
                subtotal_cents: row.get(9)?,
                discount_cents: row.get(10)?,
                total_cents: row.get(11)?,
                returned_cents: row.get(12)?,
                paid_cents: row.get(13)?,
                credited_cents: row.get(14)?,
                due_cents: row.get(15)?,
                salesperson_id: row.get(16)?,
                salesperson: row.get(17)?,
                cost_cents: 0,
                gross_profit_cents: 0,
                lines: Vec::new(),
            })
        },
    )?;
    if vouchers.is_empty() {
        return Ok(vouchers);
    }
    let ids: Vec<_> = vouchers.iter().map(|v| v.id).collect();
    let mut by_sale: HashMap<_, _> = vouchers.iter_mut().map(|v| (v.id, v)).collect();
    // Append in line order even when lines from concurrent sales interleave.
    db.query(
        "SELECT l.sale_id, l.id, l.product_id, p.code, p.name, p.sale_unit AS unit, l.qty, l.foc,
                l.price_level, l.unit_price_cents, l.discount_cents, l.voucher_discount_cents,
                l.amount_cents + l.voucher_discount_cents AS amount_cents, l.cost_cents,
                l.amount_cents - l.cost_cents AS gross_profit_cents
         FROM sale_lines l JOIN products p ON p.id = l.product_id
         WHERE l.sale_id = ANY($1) ORDER BY l.id",
        [ids],
        |row| {
            let line = EarnedLine {
                sale_id: row.get(0)?,
                id: row.get(1)?,
                product_id: row.get(2)?,
                code: row.get(3)?,
                name: row.get(4)?,
                unit: row.get(5)?,
                qty: row.get(6)?,
                foc: row.get(7)?,
                price_level: row.get(8)?,
                unit_price_cents: row.get(9)?,
                discount_cents: row.get(10)?,
                voucher_discount_cents: row.get(11)?,
                amount_cents: row.get(12)?,
                cost_cents: row.get(13)?,
                gross_profit_cents: row.get(14)?,
            };
            let voucher = by_sale
                .get_mut(&line.sale_id)
                .ok_or(crate::db::Error::NoRow)?;
            voucher.cost_cents += line.cost_cents;
            voucher.gross_profit_cents += line.gross_profit_cents;
            voucher.lines.push(line);
            Ok(())
        },
    )?;
    Ok(vouchers)
}

/// Who owes how much, to which shop, and since when.
pub async fn debts(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::SeeProfit)?;
    let only = report_shop(&session, None)?;
    app.db
        .report(move |db| {
            let rows: Vec<Value> = db.query(
                // Added up first, so each customer's name is read once.
                "SELECT s.customer_id, c.name AS customer, c.phone, s.shop_id, h.name AS shop,
                            s.vouchers, s.oldest, s.due_cents
                     FROM (SELECT customer_id, shop_id, COUNT(*) AS vouchers,
                                  MIN(business_date) AS oldest,
                                  SUM(total_cents - paid_cents - credited_cents) AS due_cents
                           FROM sales
                           WHERE paid_cents + credited_cents < total_cents
                              AND ($1::BIGINT IS NULL OR shop_id = $1)
                           GROUP BY customer_id, shop_id) s
                     JOIN customers c ON c.id = s.customer_id JOIN shops h ON h.id = s.shop_id
                     ORDER BY s.due_cents DESC, s.customer_id, s.shop_id",
                [only],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}
