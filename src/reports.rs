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
use crate::history::{Filter, Mixed};
use crate::money;
use crate::old_sales::{Before, Side};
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
    /// Also what the shops sold and spent with the program they used before.
    #[serde(default)]
    with_old: bool,
}

/// What goods cost that were sold before anybody entered a cost of them, as long as they are not
/// entered.
#[derive(Default)]
struct Uncertain {
    /// By what is usual for goods like them.
    estimated: i64,
    /// As much as they were sold for, because there was nothing to compare them with.
    unknown: i64,
}

impl Uncertain {
    /// Of each shop that has some. What comes in covers the oldest first, so the goods that are
    /// missing today are the last that went out and did not come back. At least one piece of each
    /// of those movements is missing, so no more of them are read than pieces are missing.
    fn by_shop(
        db: &Connection,
        shop: Option<i64>,
        from: &str,
        to: &str,
    ) -> ApiResult<HashMap<i64, Self>> {
        let rows = db.query(
            "WITH short AS (
                 SELECT DISTINCT m.shop_id, m.product_id, -t.qty AS missing
                 FROM stock_moves m JOIN stock t
                     ON t.product_id = m.product_id AND t.shop_id = m.shop_id AND t.qty < 0
                 WHERE m.estimated_cents IS NOT NULL AND m.qty < 0 AND NOT m.guessed
                   AND ($1::BIGINT IS NULL OR m.shop_id = $1)
                   AND m.business_date BETWEEN $2 AND $3
             )
             SELECT s.shop_id,
                    COALESCE(SUM(o.cents) FILTER (WHERE NOT o.cost_unknown), 0)::BIGINT,
                    COALESCE(SUM(o.cents) FILTER (WHERE o.cost_unknown), 0)::BIGINT
             FROM short s CROSS JOIN LATERAL (
                 SELECT w.cost_unknown, DIV(w.estimated_cents::NUMERIC
                            * LEAST(w.left_out, s.missing - w.newer), w.pieces) AS cents
                 FROM (SELECT l.*, SUM(l.left_out) OVER (ORDER BY l.id DESC) - l.left_out AS newer
                       FROM (SELECT m.id, m.business_date, m.cost_unknown,
                                    -- What the program from before sold is not in this report.
                                    CASE WHEN NOT m.guessed THEN m.estimated_cents END AS estimated_cents,
                                    -m.qty AS pieces, -m.qty - back.pieces AS left_out
                             FROM stock_moves m
                             LEFT JOIN sale_lines l ON m.kind = 'sale' AND l.id = m.line_id
                             -- Broken ones are not on the shelf again.
                             CROSS JOIN LATERAL (SELECT CASE WHEN l.returned_qty > 0 THEN
                                 l.units * (SELECT COALESCE(SUM(r.qty), 0) FROM sale_return_lines r
                                            WHERE r.sale_line_id = l.id AND NOT r.broken)
                                 ELSE 0 END AS pieces) back
                             WHERE m.product_id = s.product_id AND m.shop_id = s.shop_id
                               AND m.qty < 0 AND m.kind <> 'void' AND -m.qty > back.pieces
                             ORDER BY m.id DESC LIMIT s.missing) l) w
                 WHERE w.newer < s.missing AND w.estimated_cents IS NOT NULL
                   AND w.business_date BETWEEN $2 AND $3) o
             GROUP BY s.shop_id",
            params![shop, from, to],
            |row| {
                let (estimated, unknown) = (row.get(1)?, row.get(2)?);
                Ok((row.get(0)?, Self { estimated, unknown }))
            },
        )?;
        Ok(rows.into_iter().collect())
    }
}

/// What a shop sold and spent with the program from before.
#[derive(Default)]
struct OldEarned {
    /// After returns, without transport and whatever else was added to the goods.
    sales: i64,
    cost: i64,
    gross: i64,
    /// The part of the sales that nobody knows the cost of.
    without_cost: i64,
    expenses: i64,
}

impl OldEarned {
    /// Of each shop that has some.
    fn between(
        db: &Connection,
        shop: Option<i64>,
        from: &str,
        to: &str,
    ) -> ApiResult<HashMap<i64, Self>> {
        let of = "($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3";
        let rows: Vec<(i64, Self)> = db.query(
            &format!(
                "SELECT shop_id, COALESCE(SUM(sales), 0)::BIGINT, COALESCE(SUM(cost), 0)::BIGINT,
                        COALESCE(SUM(gross), 0)::BIGINT, COALESCE(SUM(without_cost), 0)::BIGINT,
                        COALESCE(SUM(expenses), 0)::BIGINT
                 FROM (SELECT v.shop_id, SUM(g.goods) AS sales, SUM(v.cost_cents * d.sign) AS cost,
                              SUM(g.goods - v.cost_cents * d.sign) AS gross,
                              SUM(g.goods) FILTER (WHERE v.cost_cents IS NULL) AS without_cost,
                              0::NUMERIC AS expenses
                       FROM old_sales v
                       CROSS JOIN LATERAL (SELECT CASE WHEN v.is_return THEN -1 ELSE 1 END) d(sign)
                       CROSS JOIN LATERAL (SELECT (v.total_cents - v.other_cents) * d.sign) g(goods)
                       WHERE {of} GROUP BY v.shop_id
                       UNION ALL
                       SELECT v.shop_id, 0, 0, 0, 0, SUM(v.amount_cents) FROM old_records v
                       WHERE {of} AND v.kind = 'ledger_expense' AND NOT v.deleted
                         AND v.shop_id IS NOT NULL
                       GROUP BY v.shop_id
                       UNION ALL
                       SELECT DISTINCT v.shop_id, 0, 0, 0, 0, 0 FROM old_purchases v
                       WHERE {of}) o
                 GROUP BY shop_id"
            ),
            params![shop, from, to],
            |row| {
                Ok((
                    row.get(0)?,
                    Self {
                        sales: row.get(1)?,
                        cost: row.get(2)?,
                        gross: row.get(3)?,
                        without_cost: row.get(4)?,
                        expenses: row.get(5)?,
                    },
                ))
            },
        )?;
        Ok(rows.into_iter().collect())
    }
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
    const SUMS: &str =
        "SUM(vouchers), SUM(sales_cents), SUM(due_cents), SUM(paid_cents), SUM(returns_cents),
                        SUM(refunds_cents), SUM(receipts_cents), SUM(expenses_cents),
                        SUM(discounts_cents), SUM(sold_qty), SUM(sold_cost_cents),
                        SUM(returned_cost_cents), SUM(counts_cents), SUM(corrections_cents),
                        SUM(supplier_returns_cents)";
    const PERIOD: &str = "FROM day_totals WHERE ($1::BIGINT IS NULL OR shop_id = $1) AND business_date BETWEEN $2 AND $3";

    fn read(row: &crate::db::Row) -> crate::db::Result<Self> {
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
    }

    /// Of one shop or of all. Both dates are included.
    fn between(db: &Connection, shop: Option<i64>, from: &str, to: &str) -> ApiResult<Self> {
        static SQL: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT {} {} HAVING COUNT(*) > 0",
                Totals::SUMS,
                Totals::PERIOD
            )
        });
        Ok(db
            .query_opt(&SQL, params![shop, from, to], Self::read)?
            .unwrap_or_default())
    }

    fn by_shop(
        db: &Connection,
        shop: Option<i64>,
        from: &str,
        to: &str,
    ) -> ApiResult<HashMap<i64, Self>> {
        let rows = db.query(
            &format!(
                "SELECT {}, shop_id {} GROUP BY shop_id",
                Self::SUMS,
                Self::PERIOD
            ),
            params![shop, from, to],
            |row| Ok((row.get(15)?, Self::read(row)?)),
        )?;
        Ok(rows.into_iter().collect())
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
            // One row at most. Send the lookup with the supplier figures,
            // which can exist even on a day without sales.
            let totals = db.ask(
                "SELECT vouchers, sales_cents, due_cents, returns_cents,
                        refunds_cents, receipts_cents, expenses_cents
                 FROM day_totals WHERE shop_id = $1 AND business_date = $2",
                params![shop, day],
                |row| {
                    Ok(Totals {
                        vouchers: row.get(0)?,
                        sales: row.get(1)?,
                        due: row.get(2)?,
                        returns: row.get(3)?,
                        refunds: row.get(4)?,
                        receipts: row.get(5)?,
                        expenses: row.get(6)?,
                        ..Totals::default()
                    })
                },
            )?;
            // On a day with one purchase this is what the goods cost.
            let payments = if session.may(Right::SeeCosts) || session.may(Right::PaySuppliers) {
                Some(
                    suppliers::payments(db, Some(shop), &day, &day)?
                        .remove(&shop)
                        .unwrap_or_default(),
                )
            } else {
                None
            };
            let t = totals.all()?.pop().unwrap_or_default();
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
            if let Some(payments) = payments {
                report["paid_to_suppliers_cents"] = json!(payments.paid);
                report["received_from_suppliers_cents"] = json!(payments.refunded);
                report["freight_paid_cents"] = json!(payments.freight);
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
    let with_old = period.with_old && session.may(Right::SeeAllVouchers);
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
            let mut before = match with_old {
                true => OldEarned::between(db, only, &from, &to)?,
                false => HashMap::new(),
            };
            let mut totals = Totals::by_shop(db, only, &from, &to)?;
            let mut payments = suppliers::payments(db, only, &from, &to)?;
            let mut uncertain = Uncertain::by_shop(db, only, &from, &to)?;
            let mut rows = Vec::with_capacity(shops.len());
            for (shop, name) in shops {
                let old = before.remove(&shop);
                let has_old = old.is_some();
                let old = old.unwrap_or_default();
                let t = totals.remove(&shop).unwrap_or_default();
                let money = payments.remove(&shop).unwrap_or_default();
                let uncertain = uncertain.remove(&shop).unwrap_or_default();
                let net_sales = t.sales - t.returns + old.sales;
                let cost = t.sold_cost - t.returned_cost + old.cost;
                let gross = t.sales - t.returns - t.sold_cost + t.returned_cost + old.gross;
                let expenses = t.expenses + old.expenses;
                let mut row = json!({
                    "shop_id": shop,
                    "shop": name,
                    "net_sales_cents": net_sales,
                    "cost_of_goods_cents": cost,
                    "estimated_cost_cents": uncertain.estimated,
                    "unknown_cost_cents": uncertain.unknown,
                    "gross_profit_cents": gross,
                    "expenses_cents": expenses,
                    "stock_count_changes_cents": t.counts,
                    "cost_corrections_cents": t.corrections,
                    "supplier_returns_cents": t.supplier_returns,
                    "net_profit_cents":
                        gross - expenses + t.counts + t.corrections + t.supplier_returns,
                    "net_received_cents": t.receipts - t.refunds,
                    "paid_to_suppliers_cents": money.paid,
                    "received_from_suppliers_cents": money.refunded,
                    "freight_paid_cents": money.freight,
                });
                if with_old {
                    row["without_cost_cents"] = json!(old.without_cost);
                }
                if has_old {
                    // On which days its money came and went is not known.
                    for field in [
                        "net_received_cents",
                        "paid_to_suppliers_cents",
                        "received_from_suppliers_cents",
                        "freight_paid_cents",
                    ] {
                        row[field] = Value::Null;
                    }
                }
                rows.push(row);
            }
            let mut report = json!({ "from": from, "to": to });
            report["shops"] = Value::Array(rows);
            Ok(Json(report))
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
    let customer = filter.customer()?;
    let older = Before::beside(Side::Sales, false, &session, &filter);
    app.db
        .report(move |db| {
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?;
            let from = match shop {
                Some(shop) => from.max(session.earliest_visible(db, shop)?),
                None => from,
            };
            let to = checked_date(filter.to.as_deref(), today)?;
            let most = filter.most();
            let mixed = Mixed::start(
                db,
                "sales",
                older.map(Before::table),
                to.clone(),
                filter.before_id,
                filter.before_old,
            )?;
            let of = Of {
                shop,
                from: &from,
                day: &mixed.day,
                customer,
                most: most as i64,
            };
            let mut vouchers = of.sold(db, mixed.new)?;
            if let Some(older) = older {
                vouchers.extend(of.sold_before(db, older, mixed.old)?);
                // Stable, and each of the two came in its order.
                vouchers.sort_by(|a, b| (&b.date, a.old_program).cmp(&(&a.date, b.old_program)));
                vouchers.truncate(most);
            }
            add_goods(db, &mut vouchers)?;
            add_old_goods(db, &mut vouchers)?;
            // The days are not added up for each customer.
            let totals = match customer {
                Some(_) => Value::Null,
                None => {
                    let mut t = Earned::between(db, shop, &from, &to)?;
                    if let Some(older) = older {
                        t.add(&Earned::before(db, older, shop, &from, &to)?);
                    }
                    t.shown(filter.with_old)
                }
            };
            Ok(Json(SalesProfit {
                from,
                to,
                totals,
                vouchers,
            }))
        })
        .await
}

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
    /// Empty if the program from before had none for one of the lines.
    cost_cents: Option<i64>,
    created_at: i64,
    credited_cents: i64,
    customer: Option<String>,
    date: String,
    discount_cents: i64,
    due_cents: i64,
    entered_by: String,
    from_ahead_cents: i64,
    gross_profit_cents: Option<i64>,
    id: i64,
    lines: Vec<EarnedLine>,
    number: String,
    /// It was sold with the program from before.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    old_program: bool,
    /// Transport and whatever else the program from before added to the goods.
    #[serde(skip_serializing_if = "Option::is_none")]
    other_cents: Option<i64>,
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
    cost_cents: Option<i64>,
    /// Nobody had entered a cost when it was sold.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cost_estimated: bool,
    /// There was nothing to estimate it from either, so it is what the goods were sold for.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cost_unknown: bool,
    discount_cents: i64,
    foc: bool,
    gross_profit_cents: Option<i64>,
    id: i64,
    name: String,
    price_level: Option<i64>,
    product_id: Option<i64>,
    qty: i64,
    sale_id: i64,
    unit: String,
    unit_price_cents: i64,
    voucher_discount_cents: i64,
}

/// What the sales of some days earned, added up.
#[derive(Default)]
struct Earned {
    vouchers: i64,
    pieces: i64,
    subtotal: i64,
    discount: i64,
    other: i64,
    total: i64,
    paid: i64,
    due: i64,
    cost: i64,
    gross: i64,
    returns: i64,
    returned_cost: i64,
    returned_gross: i64,
    without_cost: i64,
}

impl Earned {
    /// With this system.
    fn between(db: &Connection, shop: Option<i64>, from: &str, to: &str) -> ApiResult<Self> {
        let t = Totals::between(db, shop, from, to)?;
        Ok(Self {
            vouchers: t.vouchers,
            pieces: t.sold_qty,
            subtotal: t.sales + t.discounts,
            discount: t.discounts,
            other: 0,
            total: t.sales,
            paid: t.paid,
            due: t.due,
            cost: t.sold_cost,
            gross: t.sales - t.sold_cost,
            returns: t.returns,
            returned_cost: t.returned_cost,
            returned_gross: t.returns - t.returned_cost,
            without_cost: 0,
        })
    }

    /// With the program from before. Nothing is known to have been earned with a voucher that has
    /// goods without a cost.
    fn before(
        db: &Connection,
        older: Before,
        shop: Option<i64>,
        from: &str,
        to: &str,
    ) -> ApiResult<Self> {
        let of = "($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3";
        let pieces = db.query_one(
            &format!(
                "SELECT COALESCE(SUM(l.qty), 0) FROM old_sales v
                 JOIN old_sale_lines l ON l.old_sale_id = v.id WHERE {of} AND NOT v.is_return"
            ),
            params![shop, from, to],
            |row| row.get(0),
        )?;
        let sum = |what: &str, back: &str| {
            format!("COALESCE(SUM({what}) FILTER (WHERE {back} v.is_return), 0)")
        };
        let sold = |what: &str| sum(what, "NOT");
        let returned = |what: &str| sum(what, "");
        let gross = "v.total_cents - v.other_cents - v.cost_cents";
        let sums = [
            sold("1"),
            sold("v.total_cents + v.discount_cents - v.other_cents"),
            sold("v.discount_cents"),
            sold("v.other_cents"),
            sold("v.total_cents"),
            sold(&older.due()),
            sold(&older.paid()),
            sold("v.cost_cents"),
            sold(gross),
            returned("v.total_cents"),
            returned("v.cost_cents"),
            returned(gross),
            "COUNT(*) FILTER (WHERE v.cost_cents IS NULL)".to_owned(),
        ]
        .join(", ");
        Ok(db.query_one(
            &format!(
                "SELECT {sums} FROM old_sales v LEFT JOIN {} WHERE {of}",
                older.debt()
            ),
            params![shop, from, to],
            |row| {
                Ok(Self {
                    vouchers: row.get(0)?,
                    pieces,
                    subtotal: row.get(1)?,
                    discount: row.get(2)?,
                    other: row.get(3)?,
                    total: row.get(4)?,
                    due: row.get(5)?,
                    paid: row.get(6)?,
                    cost: row.get(7)?,
                    gross: row.get(8)?,
                    returns: row.get(9)?,
                    returned_cost: row.get(10)?,
                    returned_gross: row.get(11)?,
                    without_cost: row.get(12)?,
                })
            },
        )?)
    }

    fn add(&mut self, more: &Self) {
        self.vouchers += more.vouchers;
        self.pieces += more.pieces;
        self.subtotal += more.subtotal;
        self.discount += more.discount;
        self.other += more.other;
        self.total += more.total;
        self.paid += more.paid;
        self.due += more.due;
        self.cost += more.cost;
        self.gross += more.gross;
        self.returns += more.returns;
        self.returned_cost += more.returned_cost;
        self.returned_gross += more.returned_gross;
        self.without_cost += more.without_cost;
    }

    fn shown(&self, with_old: bool) -> Value {
        let mut shown = json!({
            "vouchers": self.vouchers,
            "pieces": self.pieces,
            "subtotal_cents": self.subtotal,
            "discount_cents": self.discount,
            "total_cents": self.total,
            "paid_cents": self.paid,
            "due_cents": self.due,
            "cost_cents": self.cost,
            "gross_profit_cents": self.gross,
            "returns_cents": self.returns,
            "returned_cost_cents": self.returned_cost,
            "gross_profit_after_returns_cents": self.gross - self.returned_gross,
        });
        if with_old {
            shown["other_cents"] = json!(self.other);
            shown["without_cost"] = json!(self.without_cost);
        }
        shown
    }
}

/// Which vouchers.
struct Of<'a> {
    shop: Option<i64>,
    from: &'a str,
    day: &'a str,
    customer: Option<i64>,
    most: i64,
}

impl Of<'_> {
    /// Known when the question is written, so that everybody's are read straight from the index.
    fn customers(&self) -> &'static str {
        match self.customer {
            Some(_) => "customer_id = $6",
            None => "$6::BIGINT IS NULL",
        }
    }

    fn sold(&self, db: &Connection, before: i64) -> ApiResult<Vec<EarnedVoucher>> {
        // The newest of each shop first, because that needs no sorting.
        Ok(db.query(
            &format!(
                "SELECT v.id, v.number, v.business_date AS date, v.created_at, v.shop_id, v.shop,
                c.name AS customer, u.username AS entered_by, v.remark,
                v.total_cents + v.discount_cents AS subtotal_cents, v.discount_cents, v.total_cents,
                v.returned_cents, v.paid_cents, v.credited_cents,
                v.total_cents - v.paid_cents - v.credited_cents AS due_cents,
                v.salesperson_id, w.name AS salesperson,
                COALESCE((SELECT a.amount_cents FROM ahead_uses a WHERE a.sale_id = v.id), 0)
         FROM (SELECT s.*, h.name AS shop FROM shops h CROSS JOIN LATERAL (
                   SELECT * FROM sales
                   WHERE shop_id = h.id AND business_date >= $2 AND NOT old_debt
                     AND (business_date, id) < ($3, $4) AND {}
                   ORDER BY business_date DESC, id DESC LIMIT $5) s
               WHERE $1::BIGINT IS NULL OR h.id = $1
               ORDER BY s.business_date DESC, s.id DESC LIMIT $5) v
         JOIN users u ON u.id = v.user_id LEFT JOIN customers c ON c.id = v.customer_id
             LEFT JOIN people w ON w.id = v.salesperson_id
         ORDER BY v.business_date DESC, v.id DESC",
                self.customers()
            ),
            params![
                self.shop,
                self.from,
                self.day,
                before,
                self.most,
                self.customer
            ],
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
                    from_ahead_cents: row.get(18)?,
                    old_program: false,
                    other_cents: None,
                    cost_cents: Some(0),
                    gross_profit_cents: Some(0),
                    lines: Vec::new(),
                })
            },
        )?)
    }

    /// Who made them, and what of them came back later, is not known.
    fn sold_before(
        &self,
        db: &Connection,
        older: Before,
        before: i64,
    ) -> ApiResult<Vec<EarnedVoucher>> {
        let customers = match self.customer {
            Some(_) => older.with_party("h.id", "$6"),
            None => self.customers().to_owned(),
        };
        Ok(db.query(
            &format!(
                "SELECT v.id, v.number, v.business_date,
                COALESCE(v.sold_at, EXTRACT(EPOCH FROM v.business_date::TIMESTAMP
                                                AT TIME ZONE 'Asia/Yangon')::BIGINT),
                v.shop_id, v.shop, NULLIF(v.customer, ''),
                v.total_cents + v.discount_cents - v.other_cents, v.discount_cents, v.other_cents,
                v.total_cents, {}, v.cost_cents,
                v.total_cents - v.other_cents - v.cost_cents
         FROM (SELECT s.*, h.name AS shop FROM shops h CROSS JOIN LATERAL (
                   SELECT * FROM old_sales v
                   WHERE shop_id = h.id AND business_date >= $2 AND NOT is_return
                     AND (business_date, id) < ($3, $4) AND ({customers})
                   ORDER BY business_date DESC, id DESC LIMIT $5) s
               WHERE $1::BIGINT IS NULL OR h.id = $1
               ORDER BY s.business_date DESC, s.id DESC LIMIT $5) v
             LEFT JOIN {}
         ORDER BY v.business_date DESC, v.id DESC",
                older.due(),
                older.debt()
            ),
            params![
                self.shop,
                self.from,
                self.day,
                before,
                self.most,
                self.customer
            ],
            |row| {
                let (total, due): (i64, i64) = (row.get(10)?, row.get(11)?);
                Ok(EarnedVoucher {
                    id: row.get(0)?,
                    number: row.get(1)?,
                    date: row.get(2)?,
                    created_at: row.get(3)?,
                    shop_id: row.get(4)?,
                    shop: row.get(5)?,
                    customer: row.get(6)?,
                    entered_by: String::new(),
                    remark: None,
                    subtotal_cents: row.get(7)?,
                    discount_cents: row.get(8)?,
                    other_cents: Some(row.get(9)?),
                    total_cents: total,
                    returned_cents: 0,
                    paid_cents: (total - due).max(0),
                    credited_cents: 0,
                    from_ahead_cents: 0,
                    due_cents: due,
                    salesperson_id: None,
                    salesperson: None,
                    old_program: true,
                    cost_cents: row.get(12)?,
                    gross_profit_cents: row.get(13)?,
                    lines: Vec::new(),
                })
            },
        )?)
    }
}

fn add_goods(db: &Connection, vouchers: &mut [EarnedVoucher]) -> ApiResult<()> {
    let new = vouchers.iter_mut().filter(|v| !v.old_program);
    let mut by_sale: HashMap<_, _> = new.map(|v| (v.id, v)).collect();
    if by_sale.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = by_sale.keys().copied().collect();
    let estimated: HashMap<i64, bool> = db
        .query(
            "SELECT line_id, cost_unknown FROM stock_moves
             WHERE kind = 'sale' AND ref_id = ANY($1) AND estimated_cents IS NOT NULL",
            params![ids],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .into_iter()
        .collect();
    // Append in line order even when lines from concurrent sales interleave.
    db.stream(
        "SELECT l.sale_id, l.id, l.product_id, p.code, p.name, p.sale_unit AS unit, l.qty, l.foc,
                l.price_level, l.unit_price_cents, l.discount_cents, l.voucher_discount_cents,
                l.amount_cents + l.voucher_discount_cents AS amount_cents, l.cost_cents,
                l.amount_cents - l.cost_cents AS gross_profit_cents
         FROM sale_lines l JOIN products p ON p.id = l.product_id
         WHERE l.sale_id = ANY($1) ORDER BY l.id",
        [ids],
        |row| {
            let (cost, gross): (i64, i64) = (row.get(13)?, row.get(14)?);
            let id = row.get(1)?;
            let unknown = estimated.get(&id).copied();
            let line = EarnedLine {
                sale_id: row.get(0)?,
                id,
                cost_estimated: unknown == Some(false),
                cost_unknown: unknown == Some(true),
                product_id: Some(row.get(2)?),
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
                cost_cents: Some(cost),
                gross_profit_cents: Some(gross),
            };
            let voucher = by_sale
                .get_mut(&line.sale_id)
                .ok_or(crate::db::Error::NoRow)?;
            voucher.cost_cents = voucher.cost_cents.map(|sum| sum + cost);
            voucher.gross_profit_cents = voucher.gross_profit_cents.map(|sum| sum + gross);
            voucher.lines.push(line);
            Ok(())
        },
    )?;
    Ok(())
}

fn add_old_goods(db: &Connection, vouchers: &mut [EarnedVoucher]) -> ApiResult<()> {
    let old = vouchers.iter_mut().filter(|v| v.old_program);
    let mut by_sale: HashMap<_, _> = old.map(|v| (v.id, v)).collect();
    if by_sale.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = by_sale.keys().copied().collect();
    db.stream(
        "SELECT l.old_sale_id, l.place, l.product_id, l.code, l.name, COALESCE(p.sale_unit, ''),
                l.qty, l.unit_price_cents, l.amount_cents, l.cost_cents
         FROM old_sale_lines l LEFT JOIN products p ON p.id = l.product_id
         WHERE l.old_sale_id = ANY($1) ORDER BY l.old_sale_id, l.place",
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
                foc: false,
                price_level: None,
                unit_price_cents: row.get(7)?,
                discount_cents: 0,
                voucher_discount_cents: 0,
                amount_cents: row.get(8)?,
                cost_cents: row.get(9)?,
                cost_estimated: false,
                cost_unknown: false,
                gross_profit_cents: None,
            };
            let voucher = by_sale
                .get_mut(&line.sale_id)
                .ok_or(crate::db::Error::NoRow)?;
            voucher.lines.push(line);
            Ok(())
        },
    )?;
    for voucher in by_sale.into_values() {
        // The old program took the discount off the voucher. Each line gets its share, as here.
        let amounts: Vec<i64> = voucher.lines.iter().map(|line| line.amount_cents).collect();
        let shares = if amounts.iter().all(|cents| *cents >= 0) {
            money::allocate_kyat(voucher.discount_cents, &amounts)
        } else {
            vec![0; amounts.len()]
        };
        // Where it cannot be shared, the first line has it.
        let left = voucher.discount_cents - shares.iter().sum::<i64>();
        for (index, (line, share)) in voucher.lines.iter_mut().zip(shares).enumerate() {
            line.voucher_discount_cents = share + if index == 0 { left } else { 0 };
            let earned = line.amount_cents - line.voucher_discount_cents;
            line.gross_profit_cents = line.cost_cents.map(|cost| earned - cost);
        }
    }
    Ok(())
}

/// Who owes how much, to which shop, and since when.
#[derive(Serialize)]
pub struct Outstanding {
    customer: String,
    customer_id: i64,
    due_cents: i64,
    oldest: String,
    phone: String,
    shop: String,
    shop_id: i64,
    vouchers: i64,
}

pub async fn debts(State(app): State<App>, session: Session) -> ApiResult<Json<Vec<Outstanding>>> {
    session.require(Right::SeeProfit)?;
    let only = report_shop(&session, None)?;
    app.db
        .report(move |db| {
            let rows = db
                .ask(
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
                    |row| {
                        Ok(Outstanding {
                            customer_id: row.get(0)?,
                            customer: row.get(1)?,
                            phone: row.get(2)?,
                            shop_id: row.get(3)?,
                            shop: row.get(4)?,
                            vouchers: row.get(5)?,
                            oldest: row.get(6)?,
                            due_cents: row.get(7)?,
                        })
                    },
                )?
                .all()?;
            Ok(Json(rows))
        })
        .await
}
