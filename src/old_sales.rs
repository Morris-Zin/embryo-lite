//! What the shops sold with the program they used before. These vouchers are only for looking
//! up. No stock, cost, debt, day or profit of this system counts them, because the opening
//! stock and the debts from before already contain what they did. So nothing else may read
//! these tables.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::{self, Filter, object};
use crate::parties::normal_phone;
use crate::reports::report_shop;
use crate::rights::Right;
use crate::sales::checked_date;
use crate::text;

/// Letters in the number of an old voucher.
const NUMBER: usize = 40;
/// A longer list of days would take a slow line for too long.
const MOST_DAYS: i64 = 366;
/// Days of one file. It replaces everything between its first and its last day, so one wrong
/// date must not reach far.
const FILE_DAYS: i64 = 31;
/// Vouchers saved with one question.
const AT_ONCE: usize = 1_000;

// ------------------------------------------------------------------ bringing them in

pub struct Voucher {
    pub number: String,
    pub is_return: bool,
    pub date: String,
    pub sold_at: Option<i64>,
    pub customer: String,
    pub phone: String,
    pub discount: i64,
    /// Transport and whatever else was added to the goods, or taken off.
    pub other: i64,
    pub total: i64,
    pub paid: i64,
    pub lines: Vec<Line>,
}

pub struct Line {
    pub code: String,
    pub name: String,
    pub qty: i64,
    pub price: i64,
    pub amount: i64,
    /// Of all of it, as the old program had it. Empty if it had none.
    pub cost: Option<i64>,
}

impl Voucher {
    /// Whether both rows of a file belong to one voucher.
    pub fn is_same(&self, other: &Self) -> bool {
        let voucher = |v: &Self| {
            let texts = [&v.number, &v.date, &v.customer, &v.phone].map(String::clone);
            let amounts = [v.discount, v.other, v.total, v.paid];
            (texts, amounts, v.is_return, v.sold_at)
        };
        voucher(self) == voucher(other)
    }

    fn check(&self) -> Result<(), String> {
        let number = &self.number;
        if number.is_empty() || number.chars().count() > NUMBER {
            return Err(format!("\"{number}\" is not a voucher number"));
        }
        if self.date > clock::text(clock::today()) {
            return Err(format!("{number}: {} has not come yet", self.date));
        }
        if self.discount < 0 {
            return Err(format!("{number}: the discount is below zero"));
        }
        let goods: i64 = self.lines.iter().map(|line| line.amount).sum();
        if goods - self.discount + self.other != self.total {
            return Err(format!("{number}: the lines do not add up to the total"));
        }
        Ok(())
    }

    /// Only known if every line has one.
    fn cost(&self) -> Option<i64> {
        self.lines.iter().map(|line| line.cost).sum()
    }
}

/// Saves all of them or none. They replace everything of the shop from their first to their last
/// day, also on days that have no voucher any more, so a file can come again after something was
/// corrected in the old program. Returns how many were replaced.
pub fn save(db: &Connection, shop: i64, vouchers: &[Voucher]) -> Result<u64, String> {
    let mut numbers = BTreeSet::new();
    for voucher in vouchers {
        voucher.check()?;
        if !numbers.insert(&voucher.number) {
            return Err(format!("{} is in the file twice", voucher.number));
        }
    }
    let failed = |error: crate::db::Error| error.to_string();
    let days = || vouchers.iter().map(|voucher| &*voucher.date);
    let (Some(from), Some(to)) = (days().min(), days().max()) else {
        return Ok(0);
    };
    let long = clock::parse(from).zip(clock::parse(to));
    if long.is_none_or(|(from, to)| (to - from).whole_days() >= FILE_DAYS) {
        return Err(format!(
            "the file goes from {from} to {to}, and {FILE_DAYS} days are the most"
        ));
    }
    let replaced = remove(db, shop, from, to).map_err(failed)?;
    let numbers: Vec<String> = numbers.into_iter().cloned().collect();
    let known: Option<String> = db
        .query_opt(
            "SELECT number || ' of ' || business_date FROM old_sales
             WHERE shop_id = $1 AND number = ANY($2) ORDER BY number LIMIT 1",
            params![shop, numbers],
            |row| row.get(0),
        )
        .map_err(failed)?;
    if let Some(known) = known {
        return Err(format!("{known} is already there, on another day"));
    }
    for some in vouchers.chunks(AT_ONCE) {
        insert(db, shop, some).map_err(failed)?;
    }
    db.execute("ANALYZE old_sales, old_sale_lines", ())
        .map_err(failed)?;
    Ok(replaced)
}

/// Takes out what files brought in for these days of a shop. Returns how many vouchers.
pub fn remove(db: &Connection, shop: i64, from: &str, to: &str) -> crate::db::Result<u64> {
    lock::old_sales(db)?;
    db.execute(
        "DELETE FROM old_sales WHERE shop_id = $1 AND business_date BETWEEN $2 AND $3",
        params![shop, from, to],
    )
}

fn insert(db: &Connection, shop: i64, vouchers: &[Voucher]) -> crate::db::Result<()> {
    let ids = db.new_ids("old_sales", vouchers.len())?;
    let texts = |field: fn(&Voucher) -> String| vouchers.iter().map(field).collect::<Vec<_>>();
    let amounts = |field: fn(&Voucher) -> i64| vouchers.iter().map(field).collect::<Vec<_>>();
    // A customer or product that this system does not know, or not for sure, stays a text.
    db.execute(
        "INSERT INTO old_sales (id, shop_id, number, is_return, business_date, sold_at,
                                customer_id, customer, phone, search_text,
                                discount_cents, other_cents, total_cents, paid_cents, cost_cents)
         SELECT v.id, $1, v.number, v.is_return, v.day::DATE, v.sold_at,
                (SELECT MIN(c.id) FROM customers c
                 WHERE c.phone = v.normal_phone AND c.search_text = v.search_text
                   AND v.normal_phone <> '' HAVING COUNT(*) = 1),
                v.customer, v.phone, v.search_text, v.discount, v.other, v.total, v.paid, v.cost
         FROM UNNEST($2::BIGINT[], $3::TEXT[], $4::BOOLEAN[], $5::TEXT[], $6::BIGINT[],
                     $7::TEXT[], $8::TEXT[], $9::TEXT[], $10::TEXT[], $11::BIGINT[],
                     $12::BIGINT[], $13::BIGINT[], $14::BIGINT[], $15::BIGINT[])
             AS v(id, number, is_return, day, sold_at, customer, phone, normal_phone,
                  search_text, discount, other, total, paid, cost)",
        params![
            shop,
            ids,
            texts(|v| v.number.clone()),
            vouchers.iter().map(|v| v.is_return).collect::<Vec<_>>(),
            texts(|v| v.date.clone()),
            vouchers.iter().map(|v| v.sold_at).collect::<Vec<_>>(),
            texts(|v| v.customer.clone()),
            texts(|v| v.phone.clone()),
            texts(|v| normal_phone(&v.phone)),
            texts(|v| text::search_text([&*v.customer])),
            amounts(|v| v.discount),
            amounts(|v| v.other),
            amounts(|v| v.total),
            amounts(|v| v.paid),
            vouchers.iter().map(Voucher::cost).collect::<Vec<_>>(),
        ],
    )?;
    let lines: Vec<(i64, i64, &Line)> = ids
        .iter()
        .zip(vouchers)
        .flat_map(|(id, v)| (1..).zip(&v.lines).map(|(place, line)| (*id, place, line)))
        .collect();
    let numbers = |field: fn(&(i64, i64, &Line)) -> i64| lines.iter().map(field).collect();
    let (sales, places): (Vec<i64>, Vec<i64>) = (numbers(|l| l.0), numbers(|l| l.1));
    let (qty, price): (Vec<i64>, Vec<i64>) = (numbers(|l| l.2.qty), numbers(|l| l.2.price));
    let amount: Vec<i64> = numbers(|l| l.2.amount);
    db.execute(
        "INSERT INTO old_sale_lines (old_sale_id, place, product_id, code, name, qty,
                                     unit_price_cents, amount_cents, cost_cents)
         SELECT l.sale, l.place, p.id, l.code, l.name, l.qty, l.price, l.amount, l.cost
         FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::TEXT[], $4::TEXT[], $5::BIGINT[],
                     $6::BIGINT[], $7::BIGINT[], $8::BIGINT[])
             AS l(sale, place, code, name, qty, price, amount, cost)
         LEFT JOIN products p ON LOWER(p.code) = LOWER(l.code)",
        params![
            sales,
            places,
            lines.iter().map(|l| l.2.code.clone()).collect::<Vec<_>>(),
            lines.iter().map(|l| l.2.name.clone()).collect::<Vec<_>>(),
            qty,
            price,
            amount,
            lines.iter().map(|l| l.2.cost).collect::<Vec<_>>(),
        ],
    )?;
    Ok(())
}

// ------------------------------------------------------------------ looking them up

/// What was paid and owed is what the old program said when the file was made. What is still
/// owed now is with the debts from before, so the names say `was`.
const SELECT: &str = "SELECT v.id, v.number, v.is_return, v.business_date AS date, v.sold_at,
        v.customer_id, v.customer, v.phone, v.total_cents + v.discount_cents - v.other_cents
            AS goods_cents,
        v.discount_cents, v.other_cents, v.total_cents, v.paid_cents AS was_paid_cents,
        v.total_cents - v.paid_cents AS was_due_cents, v.cost_cents, true AS old_program
    FROM old_sales v";

#[derive(Deserialize)]
pub struct Buyer {
    customer_id: Option<i64>,
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
    Query(buyer): Query<Buyer>,
) -> ApiResult<Json<Value>> {
    // Who made an old voucher is not known, so nobody has old vouchers of their own.
    session.require(Right::SeeAllVouchers)?;
    let far_back = !filter.typed().is_empty() || buyer.customer_id.is_some();
    app.db
        .read_or_list(far_back, move |db| {
            let shops = history::shops(db, &session, filter.shop_id)?;
            // They all lie in the past, so without dates it starts with the last ones.
            let from = checked_date(filter.from.as_deref(), clock::FIRST_DAY.into())?;
            let to = checked_date(filter.to.as_deref(), clock::text(clock::today()))?;
            // A file that came again gave its vouchers new ids, and nobody knows any more where the
            // last page ended.
            if let Some(before) = filter.before_id
                && !db.query_one(
                    "SELECT EXISTS (SELECT 1 FROM old_sales WHERE id = $1)",
                    [before],
                    |row| row.get(0),
                )?
            {
                return Err(ApiError::conflict("changed_since"));
            }
            let (day, before) = history::start(db, "old_sales", to, filter.before_id)?;
            let asked = filter.condition(
                &["v.number", "v.search_text", "v.phone"],
                Some("v.total_cents"),
                Some("NOT v.is_return AND v.paid_cents < v.total_cents"),
            )?;
            let sql = format!(
                "{SELECT} WHERE v.shop_id = $1 AND v.business_date >= $2
                   AND (v.business_date, v.id) < ($3, $4)
                   AND ($5::BIGINT IS NULL OR v.customer_id = $5) AND {asked}
                 ORDER BY v.business_date DESC, v.id DESC LIMIT 100"
            );
            history::newest(shops, |shop| {
                let from = from.clone().max(session.earliest_visible(db, shop)?);
                let mut rows: Vec<Value> = db.query(
                    &sql,
                    params![shop, from, day, before, buyer.customer_id, filter.typed()],
                    object,
                )?;
                rows.iter_mut().for_each(|row| hide_costs(&session, row));
                Ok(rows)
            })
        })
        .await
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeAllVouchers)?;
    app.db
        .read(move |db| {
            let (shop, name): (i64, String) = db
                .query_opt(
                    "SELECT h.id, h.name FROM old_sales v JOIN shops h ON h.id = v.shop_id
                     WHERE v.id = $1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?
                .ok_or_else(ApiError::not_found)?;
            session
                .readable_shop(Some(shop))
                .map_err(|_| ApiError::not_found())?;
            let mut voucher = db
                .query_opt(
                    &format!("{SELECT} WHERE v.id = $1 AND v.business_date >= $2"),
                    params![id, session.earliest_visible(db, shop)?],
                    object,
                )?
                .ok_or_else(ApiError::not_found)?;
            hide_costs(&session, &mut voucher);
            voucher["shop_id"] = json!(shop);
            voucher["shop"] = json!(name);
            let mut lines: Vec<Value> = db.query(
                "SELECT product_id, code, name, qty, unit_price_cents, amount_cents, cost_cents
                 FROM old_sale_lines WHERE old_sale_id = $1 ORDER BY place",
                [id],
                object,
            )?;
            lines.iter_mut().for_each(|line| hide_costs(&session, line));
            voucher["lines"] = Value::Array(lines);
            Ok(Json(voucher))
        })
        .await
}

fn hide_costs(session: &Session, row: &mut Value) {
    if let (false, Some(fields)) = (session.may(Right::SeeCosts), row.as_object_mut()) {
        for name in ["cost_cents", "gross_profit_cents", "without_cost"] {
            fields.remove(name);
        }
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum By {
    Day,
    Month,
    Shop,
    Customer,
}

impl By {
    /// What each row says beside the amounts, what it adds up, and which rows come first.
    fn rows(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Day => (
                "v.business_date AS date, v.shop_id, h.name AS shop",
                "v.business_date, v.shop_id, h.name",
                "v.business_date DESC, v.shop_id",
            ),
            Self::Month => (
                "TO_CHAR(v.business_date, 'YYYY-MM') AS month, v.shop_id, h.name AS shop",
                "month, v.shop_id, h.name",
                "month DESC, v.shop_id",
            ),
            Self::Shop => (
                "v.shop_id, h.name AS shop, MIN(v.business_date) AS first_date,
                 MAX(v.business_date) AS last_date",
                "v.shop_id, h.name",
                "v.shop_id",
            ),
            // One whom this system does not know is told apart by what the old program wrote.
            Self::Customer => (
                "v.customer_id, MAX(v.customer) AS customer, MAX(v.phone) AS phone,
                 MIN(v.business_date) AS first_date, MAX(v.business_date) AS last_date",
                "v.customer_id, CASE WHEN v.customer_id IS NULL THEN v.search_text END,
                 CASE WHEN v.customer_id IS NULL THEN v.phone END",
                "net_sales_cents DESC, customer, phone, v.customer_id",
            ),
        }
    }
}

const SUMS: &str = "COUNT(*) FILTER (WHERE NOT v.is_return) AS vouchers,
    COALESCE(SUM(v.total_cents) FILTER (WHERE NOT v.is_return), 0) AS sales_cents,
    COUNT(*) FILTER (WHERE v.is_return) AS returns,
    COALESCE(SUM(v.total_cents) FILTER (WHERE v.is_return), 0) AS returns_cents,
    COALESCE(SUM(v.total_cents * d.sign), 0) AS net_sales_cents,
    COALESCE(SUM(v.other_cents * d.sign), 0) AS other_cents,
    COALESCE(SUM(v.cost_cents * d.sign), 0) AS cost_cents,
    COALESCE(SUM((v.total_cents - v.other_cents - v.cost_cents) * d.sign), 0)
        AS gross_profit_cents,
    COUNT(*) FILTER (WHERE v.cost_cents IS NULL) AS without_cost";

#[derive(Deserialize)]
pub struct Totals {
    by: By,
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
}

/// What came in with the old program, added up.
pub async fn totals(
    State(app): State<App>,
    session: Session,
    Query(asked): Query<Totals>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeProfit)?;
    // For single days this is nearly the list of vouchers, so the same people see it.
    let names_people = asked.by == By::Customer;
    if names_people {
        session.require(Right::SeeAllVouchers)?;
    }
    let shop = report_shop(&session, asked.shop_id)?;
    let from = checked_date(asked.from.as_deref(), clock::FIRST_DAY.into())?;
    let to = checked_date(asked.to.as_deref(), clock::text(clock::today()))?;
    if asked.by == By::Day {
        let days = clock::parse(&from).zip(clock::parse(&to));
        let days = days.map(|(from, to)| (to - from).whole_days());
        if days.is_none_or(|days| days >= MOST_DAYS) {
            return Err(ApiError::invalid("period_too_long"));
        }
    }
    app.db
        .report(move |db| {
            let from = match shop {
                Some(shop) if names_people => from.clone().max(session.earliest_visible(db, shop)?),
                _ => from.clone(),
            };
            let source = "FROM old_sales v JOIN shops h ON h.id = v.shop_id
                 CROSS JOIN LATERAL (SELECT CASE WHEN v.is_return THEN -1 ELSE 1 END) d(sign)
                 WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3";
            let (names, group, order) = asked.by.rows();
            let mut rows: Vec<Value> = db.query(
                &format!(
                    "SELECT {names}, {SUMS} {source} GROUP BY {group} ORDER BY {order} LIMIT {}",
                    match asked.by {
                        By::Customer => "500",
                        _ => "ALL",
                    }
                ),
                params![shop, from, to],
                object,
            )?;
            let mut all: Value =
                db.query_one(&format!("SELECT {SUMS} {source}"), params![shop, from, to], object)?;
            rows.iter_mut().for_each(|row| hide_costs(&session, row));
            hide_costs(&session, &mut all);
            Ok(Json(json!({ "from": from, "to": to, "totals": all, "rows": rows })))
        })
        .await
}
