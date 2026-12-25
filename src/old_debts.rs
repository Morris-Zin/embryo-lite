//! What customers already owed before a shop began to use this system. Each old voucher is a sale
//! without goods, so that payments and returns clear it like any other, the oldest first. No day
//! and no profit counts it.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name};
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money;
use crate::text;
use crate::vouchers::{parse, post_once};

const MOST: usize = 500;
/// Letters in the number of an old voucher.
const NUMBER: usize = 40;
/// A date before this was typed wrong, and would be paid first.
const EARLIEST: &str = "1990-01-01";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDebts {
    shop_id: i64,
    debts: Vec<NewDebt>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDebt {
    customer_id: i64,
    /// What the old voucher says.
    number: String,
    date: String,
    due_cents: i64,
}

/// All of them or none.
pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let NewDebts { shop_id, debts } = parse(&body)?;
    if debts.is_empty() || debts.len() > MOST {
        return Err(ApiError::invalid("invalid_request"));
    }
    let debts = debts.into_iter().map(Debt::check);
    let debts = debts.collect::<ApiResult<Vec<_>>>()?;
    check_numbers(&debts)?;
    post_once(
        &app,
        session,
        &headers,
        "old-debts",
        body,
        move |db, session| Ok(json!({ "ids": save(db, session, shop_id, &debts)? })),
    )
    .await
}

/// A debt that can be saved, if the customer exists and the number is new.
pub struct Debt {
    customer: i64,
    number: String,
    date: String,
    due: i64,
}

impl Debt {
    fn check(debt: NewDebt) -> ApiResult<Self> {
        Self::new(debt.customer_id, &debt.number, &debt.date, debt.due_cents)
    }

    pub fn new(customer: i64, number: &str, date: &str, due_cents: i64) -> ApiResult<Self> {
        let number = text::code(number).to_uppercase();
        if number.is_empty() || number.chars().count() > NUMBER {
            return Err(ApiError::invalid("invalid_number"));
        }
        let today = clock::text(clock::today());
        let date = clock::parse(date)
            .map(clock::text)
            .filter(|date| (EARLIEST..=today.as_str()).contains(&date.as_str()))
            .ok_or_else(|| ApiError::invalid("invalid_date"))?;
        if money::check_cents(due_cents)? == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        Ok(Self {
            customer,
            // The space keeps it apart from the numbers that this system gives.
            number: format!("OLD {number}"),
            date,
            due: due_cents,
        })
    }
}

pub fn check_numbers(debts: &[Debt]) -> ApiResult<()> {
    let mut numbers = BTreeSet::new();
    match debts.iter().find(|debt| !numbers.insert(&debt.number)) {
        Some(debt) => {
            let twice = json!({ "number": debt.number.strip_prefix("OLD ") });
            Err(ApiError::invalid("same_number_twice").with(twice))
        }
        None => Ok(()),
    }
}

/// Saves all of them or none, and returns their ids.
pub fn save(db: &Connection, owner: &Session, shop: i64, debts: &[Debt]) -> ApiResult<Vec<i64>> {
    let customers: Vec<i64> = debts.iter().map(|debt| debt.customer).collect();
    let numbers: Vec<String> = debts.iter().map(|debt| debt.number.clone()).collect();
    let dates: Vec<String> = debts.iter().map(|debt| debt.date.clone()).collect();
    let dues: Vec<i64> = debts.iter().map(|debt| debt.due).collect();
    lock::customers(db, &customers)?;
    let known: Vec<String> = db.query(
        "SELECT SUBSTR(number, 5) FROM sales WHERE number = ANY($1) ORDER BY number",
        params![numbers],
        |row| row.get(0),
    )?;
    if !known.is_empty() {
        let known = json!({ "field": "number", "numbers": known });
        return Err(ApiError::conflict("already_exists").with(known));
    }
    let ids: Vec<i64> = db.query(
        "INSERT INTO sales (number, shop_id, customer_id, user_id, business_date, created_at,
                            total_cents, old_debt)
         SELECT number, $1, customer, $2, day::DATE, $3, due, true
         FROM UNNEST($4::TEXT[], $5::BIGINT[], $6::TEXT[], $7::BIGINT[])
             WITH ORDINALITY AS d(number, customer, day, due, place)
         ORDER BY place RETURNING id",
        params![
            shop,
            owner.user_id,
            clock::now(),
            numbers,
            customers,
            dates,
            dues
        ],
        |row| row.get(0),
    )?;
    db.execute(
        "INSERT INTO old_debt_changes (sale_id, user_id, created_at, due_before_cents, due_cents)
         SELECT id, user_id, created_at, 0, total_cents FROM sales
         WHERE id = ANY($1) ORDER BY id",
        [ids.clone()],
    )?;
    Did::new("old_debt")
        .at(shop)
        .worth(money::sum(dues.iter().copied())?)
        .with("vouchers", numbers.clone())
        .save(db, owner)?;
    Ok(ids)
}

#[derive(Deserialize)]
pub struct Filter {
    shop_id: Option<i64>,
    before_id: Option<i64>,
}

/// The newest 100 before the one with the id `before_id`.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT s.id, s.number, s.shop_id, h.name AS shop, s.customer_id,
                        c.name AS customer, c.phone, s.business_date AS date, s.total_cents,
                        s.paid_cents, s.credited_cents,
                        s.total_cents - s.paid_cents - s.credited_cents AS due_cents,
                        s.created_at, u.username AS entered_by,
                        (SELECT COALESCE(JSON_AGG(JSON_BUILD_OBJECT('created_at', d.created_at,
                                    'changed_by', b.username, 'due_before_cents', d.due_before_cents,
                                    'due_cents', d.due_cents) ORDER BY d.id), '[]')
                         FROM old_debt_changes d JOIN users b ON b.id = d.user_id
                         WHERE d.sale_id = s.id) AS changes
                 FROM sales s JOIN shops h ON h.id = s.shop_id
                 JOIN customers c ON c.id = s.customer_id JOIN users u ON u.id = s.user_id
                 WHERE s.old_debt AND ($1::BIGINT IS NULL OR s.shop_id = $1) AND s.id < $2
                 ORDER BY s.id DESC LIMIT 100",
                params![filter.shop_id, filter.before_id.unwrap_or(i64::MAX)],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Correction {
    /// What the customer really owes for it now.
    due_cents: i64,
    /// What it said when they looked.
    seen_due_cents: i64,
}

/// For an amount that was copied wrong. What was paid for it since then stays.
pub async fn correct(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: Correction = parse(&body)?;
    let wanted = money::check_cents(input.due_cents)?;
    let route = format!("old-debt/{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        let customer = db
            .query_opt(
                "SELECT customer_id FROM sales WHERE id = $1 AND old_debt",
                [id],
                |row| row.get(0),
            )?
            .ok_or_else(ApiError::not_found)?;
        lock::customer(db, customer)?;
        let due: i64 = db.query_one(
            "SELECT total_cents - paid_cents - credited_cents FROM sales WHERE id = $1",
            [id],
            |row| row.get(0),
        )?;
        if input.seen_due_cents != due {
            let now = json!({ "seen_due_cents": due });
            return Err(ApiError::conflict("due_changed").with(now));
        }
        db.execute(
            "INSERT INTO old_debt_changes (sale_id, user_id, created_at, due_before_cents, due_cents)
             VALUES ($1, $2, $3, $4, $5)",
            params![id, session.user_id, clock::now(), due, wanted],
        )?;
        db.execute(
            "UPDATE sales SET total_cents = paid_cents + credited_cents + $2 WHERE id = $1",
            [id, wanted],
        )?;
        let shop: i64 = db.query_one("SELECT shop_id FROM sales WHERE id = $1", [id], |row| {
            row.get(0)
        })?;
        Did::new("old_debt_change")
            .of(id)
            .at(shop)
            .called(Name::Number("sales", id))
            .about(Name::Customer(customer))
            .worth(wanted)
            .with("due_before_cents", due)
            .save(db, session)?;
        Ok(json!({ "id": id, "due_cents": wanted }))
    })
    .await
}
