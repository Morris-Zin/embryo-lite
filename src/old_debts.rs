//! What customers already owed before a shop began to use this system, and what the shop owed its
//! suppliers. Each old voucher is a sale or a purchase without goods, so that payments and returns
//! clear it like any other, the oldest first. No day and no profit counts it.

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
use crate::suppliers;
use crate::text;
use crate::vouchers::{parse, post_once};

const MOST: usize = 500;
/// Letters in the number of an old voucher.
const NUMBER: usize = 40;
/// A date before this was typed wrong, and would be paid first.
const EARLIEST: &str = "1990-01-01";

/// Who owes whom.
#[derive(Clone, Copy, PartialEq)]
pub enum Side {
    /// Customers owe the shop.
    Customers,
    /// The shop owes its suppliers.
    Suppliers,
}

/// What differs between the two in the database.
struct Names {
    route: &'static str,
    done: &'static str,
    changed: &'static str,
    vouchers: &'static str,
    total: &'static str,
    parties: &'static str,
    /// The column with the customer or supplier, and what it is called in an answer.
    party_id: &'static str,
    party: &'static str,
    changes: &'static str,
    voucher_id: &'static str,
    /// Columns that a purchase cannot do without, and what they hold.
    also: (&'static str, &'static str),
}

const CUSTOMERS: Names = Names {
    route: "old-debt",
    done: "old_debt",
    changed: "old_debt_change",
    vouchers: "sales",
    total: "total_cents",
    parties: "customers",
    party_id: "customer_id",
    party: "customer",
    changes: "old_debt_changes",
    voucher_id: "sale_id",
    also: ("", ""),
};

const SUPPLIERS: Names = Names {
    route: "old-supplier-debt",
    done: "old_supplier_debt",
    changed: "old_supplier_debt_change",
    vouchers: "purchases",
    total: "goods_cents",
    parties: "suppliers",
    party_id: "supplier_id",
    party: "supplier",
    changes: "old_supplier_debt_changes",
    voucher_id: "purchase_id",
    also: (
        ", freight_cents, freight_date, freight_method_id",
        ", 0, day::DATE, (SELECT id FROM payment_methods WHERE cash)",
    ),
};

impl Side {
    const fn names(self) -> &'static Names {
        match self {
            Self::Customers => &CUSTOMERS,
            Self::Suppliers => &SUPPLIERS,
        }
    }

    fn lock(self, db: &Connection, parties: &[i64]) -> ApiResult<()> {
        match self {
            Self::Customers => lock::customers(db, parties)?,
            Self::Suppliers => lock::suppliers(db, parties)?,
        }
        Ok(())
    }

    /// A supplier that still had to give something for returned goods gives it by this debt.
    fn settle(self, db: &Connection, shop: i64, parties: &[i64]) -> ApiResult<()> {
        if self == Self::Suppliers {
            for supplier in BTreeSet::from_iter(parties) {
                suppliers::settle(db, *supplier, shop, None)?;
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDebts {
    shop_id: i64,
    debts: Vec<NewDebt>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDebt {
    /// One of the two, depending on who owes whom.
    customer_id: Option<i64>,
    supplier_id: Option<i64>,
    /// What the old voucher says.
    number: String,
    date: String,
    due_cents: i64,
}

pub async fn create(
    app: State<App>,
    session: Session,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    enter(app.0, session, Side::Customers, &headers, body.0).await
}

pub async fn create_supplier(
    app: State<App>,
    session: Session,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    enter(app.0, session, Side::Suppliers, &headers, body.0).await
}

/// All of them or none.
async fn enter(
    app: App,
    session: Session,
    side: Side,
    headers: &HeaderMap,
    body: Value,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let NewDebts { shop_id, debts } = parse(&body)?;
    if debts.is_empty() || debts.len() > MOST {
        return Err(ApiError::invalid("invalid_request"));
    }
    let debts = debts.into_iter().map(|debt| Debt::check(side, debt));
    let debts = debts.collect::<ApiResult<Vec<_>>>()?;
    check_numbers(&debts)?;
    post_once(
        &app,
        session,
        headers,
        &format!("{}s", side.names().route),
        body,
        move |db, session| Ok(json!({ "ids": save(db, session, side, shop_id, &debts)? })),
    )
    .await
}

/// A debt that can be saved, if the customer or supplier exists and the number is new.
pub struct Debt {
    party: i64,
    number: String,
    date: String,
    due: i64,
}

impl Debt {
    fn check(side: Side, debt: NewDebt) -> ApiResult<Self> {
        let party = match (side, debt.customer_id, debt.supplier_id) {
            (Side::Customers, Some(id), None) | (Side::Suppliers, None, Some(id)) => id,
            _ => return Err(ApiError::invalid("invalid_request")),
        };
        Self::new(party, &debt.number, &debt.date, debt.due_cents)
    }

    pub fn new(party: i64, number: &str, date: &str, due_cents: i64) -> ApiResult<Self> {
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
            party,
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
pub fn save(
    db: &Connection,
    owner: &Session,
    side: Side,
    shop: i64,
    debts: &[Debt],
) -> ApiResult<Vec<i64>> {
    let Names {
        vouchers,
        total,
        party_id,
        changes,
        voucher_id,
        also: (columns, values),
        ..
    } = side.names();
    let parties: Vec<i64> = debts.iter().map(|debt| debt.party).collect();
    let numbers: Vec<String> = debts.iter().map(|debt| debt.number.clone()).collect();
    let dates: Vec<String> = debts.iter().map(|debt| debt.date.clone()).collect();
    let dues: Vec<i64> = debts.iter().map(|debt| debt.due).collect();
    side.lock(db, &parties)?;
    let known: Vec<String> = db.query(
        &format!("SELECT SUBSTR(number, 5) FROM {vouchers} WHERE number = ANY($1) ORDER BY number"),
        params![numbers],
        |row| row.get(0),
    )?;
    if !known.is_empty() {
        let known = json!({ "field": "number", "numbers": known });
        return Err(ApiError::conflict("already_exists").with(known));
    }
    let ids: Vec<i64> = db.query(
        &format!(
            "INSERT INTO {vouchers} (number, shop_id, {party_id}, user_id, business_date,
                                     created_at, {total}, old_debt{columns})
             SELECT number, $1, party, $2, day::DATE, $3, due, true{values}
             FROM UNNEST($4::TEXT[], $5::BIGINT[], $6::TEXT[], $7::BIGINT[])
                 WITH ORDINALITY AS d(number, party, day, due, place)
             ORDER BY place RETURNING id"
        ),
        params![
            shop,
            owner.user_id,
            clock::now(),
            numbers,
            parties,
            dates,
            dues
        ],
        |row| row.get(0),
    )?;
    db.execute(
        &format!(
            "INSERT INTO {changes} ({voucher_id}, user_id, created_at, due_before_cents, due_cents)
             SELECT id, user_id, created_at, 0, {total} FROM {vouchers}
             WHERE id = ANY($1) ORDER BY id"
        ),
        [ids.clone()],
    )?;
    side.settle(db, shop, &parties)?;
    Did::new(side.names().done)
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

pub async fn list(
    app: State<App>,
    session: Session,
    filter: Query<Filter>,
) -> ApiResult<Json<Value>> {
    newest(app.0, session, Side::Customers, filter.0).await
}

pub async fn list_supplier(
    app: State<App>,
    session: Session,
    filter: Query<Filter>,
) -> ApiResult<Json<Value>> {
    newest(app.0, session, Side::Suppliers, filter.0).await
}

/// The newest 100 before the one with the id `before_id`.
async fn newest(app: App, session: Session, side: Side, filter: Filter) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let Names {
        vouchers,
        total,
        parties,
        party_id,
        party,
        changes,
        voucher_id,
        ..
    } = side.names();
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                &format!(
                    "SELECT s.id, s.number, s.shop_id, h.name AS shop, s.{party_id},
                            c.name AS {party}, c.phone, s.business_date AS date, s.{total},
                            s.paid_cents, s.credited_cents,
                            s.{total} - s.paid_cents - s.credited_cents AS due_cents,
                            s.created_at, u.username AS entered_by,
                            (SELECT COALESCE(JSON_AGG(JSON_BUILD_OBJECT('created_at', d.created_at,
                                        'changed_by', b.username, 'due_before_cents', d.due_before_cents,
                                        'due_cents', d.due_cents) ORDER BY d.id), '[]')
                             FROM {changes} d JOIN users b ON b.id = d.user_id
                             WHERE d.{voucher_id} = s.id) AS changes
                     FROM {vouchers} s JOIN shops h ON h.id = s.shop_id
                     JOIN {parties} c ON c.id = s.{party_id} JOIN users u ON u.id = s.user_id
                     WHERE s.old_debt AND ($1::BIGINT IS NULL OR s.shop_id = $1) AND s.id < $2
                     ORDER BY s.id DESC LIMIT 100"
                ),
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
    /// What is really owed for it now.
    due_cents: i64,
    /// What it said when they looked.
    seen_due_cents: i64,
}

pub async fn correct(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    change(app.0, session, Side::Customers, id.0, &headers, body.0).await
}

pub async fn correct_supplier(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    change(app.0, session, Side::Suppliers, id.0, &headers, body.0).await
}

/// For an amount that was copied wrong. What was paid for it since then stays.
async fn change(
    app: App,
    session: Session,
    side: Side,
    id: i64,
    headers: &HeaderMap,
    body: Value,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: Correction = parse(&body)?;
    let wanted = money::check_cents(input.due_cents)?;
    let route = format!("{}/{id}", side.names().route);
    post_once(&app, session, headers, &route, body, move |db, session| {
        let Names {
            vouchers,
            total,
            party_id,
            changes,
            voucher_id,
            ..
        } = side.names();
        let (party, shop): (i64, i64) = db
            .query_opt(
                &format!("SELECT {party_id}, shop_id FROM {vouchers} WHERE id = $1 AND old_debt"),
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .ok_or_else(ApiError::not_found)?;
        side.lock(db, &[party])?;
        let due = || {
            db.query_one(
                &format!(
                    "SELECT {total} - paid_cents - credited_cents FROM {vouchers} WHERE id = $1"
                ),
                [id],
                |row| row.get(0),
            )
        };
        let before: i64 = due()?;
        if input.seen_due_cents != before {
            let now = json!({ "seen_due_cents": before });
            return Err(ApiError::conflict("due_changed").with(now));
        }
        db.execute(
            &format!(
                "INSERT INTO {changes} ({voucher_id}, user_id, created_at, due_before_cents, due_cents)
                 VALUES ($1, $2, $3, $4, $5)"
            ),
            params![id, session.user_id, clock::now(), before, wanted],
        )?;
        db.execute(
            &format!(
                "UPDATE {vouchers} SET {total} = paid_cents + credited_cents + $2 WHERE id = $1"
            ),
            [id, wanted],
        )?;
        side.settle(db, shop, &[party])?;
        Did::new(side.names().changed)
            .of(id)
            .at(shop)
            .called(Name::Number(vouchers, id))
            .about(match side {
                Side::Customers => Name::Customer(party),
                Side::Suppliers => Name::Supplier(party),
            })
            .worth(wanted)
            .with("due_before_cents", before)
            .save(db, session)?;
        Ok(json!({ "id": id, "due_cents": due()? }))
    })
    .await
}
