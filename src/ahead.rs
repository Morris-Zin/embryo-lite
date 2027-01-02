//! Money that customers left with a shop: the rest of a payment that was more than they owed, what
//! goods that they brought back were worth, and what they had paid ahead before a shop began to
//! use this system. It pays their next unpaid sales in that shop by itself, or goes back to them.
//! So nobody has money ahead in a shop and owes it something at the same time.

use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::Session;
use crate::cash;
use crate::clock;
use crate::db::{Asked, Connection, lock, params};
use crate::debts::{self, Debt};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money;
use crate::reports::report_shop;
use crate::rights::Right;
use crate::sales::only_own;
use crate::vouchers::{next_number, parse, post_once, still};

/// What a customer has ahead in one shop. The customer must be locked.
fn held(db: &Connection, customer: i64, shop: i64) -> ApiResult<i64> {
    Ok(ask(db, customer, shop)?.one()?)
}

/// The same, answered together with what is asked next.
pub fn ask(db: &Connection, customer: i64, shop: i64) -> ApiResult<Asked<'_, i64>> {
    Ok(db.ask(
        "SELECT COALESCE((SELECT amount_cents FROM customer_ahead
                          WHERE customer_id = $1 AND shop_id = $2), 0)",
        [customer, shop],
        |row| row.get(0),
    )?)
}

/// Adds to what a customer has ahead, or takes off it.
pub fn add(db: &Connection, customer: i64, shop: i64, amount: i64) -> ApiResult<()> {
    db.later(
        "INSERT INTO customer_ahead AS a (customer_id, shop_id) VALUES ($1, $2)
         ON CONFLICT DO NOTHING",
        [customer, shop],
    )?;
    db.later(
        "UPDATE customer_ahead SET amount_cents = amount_cents + $3
         WHERE customer_id = $1 AND shop_id = $2",
        [customer, shop, amount],
    )?;
    Ok(())
}

/// Notes that a new sale was saved with `amount` of it paid from this money.
pub fn used(db: &Connection, customer: i64, shop: i64, sale: i64, amount: i64) -> ApiResult<()> {
    db.later(
        "INSERT INTO ahead_uses (sale_id, amount_cents) VALUES ($1, $2)",
        [sale, amount],
    )?;
    add(db, customer, shop, -amount)
}

/// Pays with it what the customer owes, in every shop where there is some. Before, nobody had
/// both. So only debts that the caller just made can be there, whose days it has locked.
pub fn settle(db: &Connection, customer: i64) -> ApiResult<()> {
    let there: Vec<(i64, i64)> = db.query(
        "SELECT shop_id, amount_cents FROM customer_ahead
         WHERE customer_id = $1 AND amount_cents > 0 ORDER BY shop_id",
        [customer],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    for (shop, amount) in there {
        let owed = debts::in_shop(db, customer, shop)?;
        let paid = debts::clear(owed, amount);
        let (sales, parts) = debts::columns(&paid);
        if sales.is_empty() {
            continue;
        }
        add(db, customer, shop, -parts.iter().sum::<i64>())?;
        db.execute(
            "INSERT INTO ahead_uses AS u (sale_id, amount_cents)
             SELECT sale, part FROM UNNEST($1::BIGINT[], $2::BIGINT[]) t(sale, part)
             ON CONFLICT (sale_id) DO UPDATE SET amount_cents = u.amount_cents + excluded.amount_cents",
            params![sales, parts],
        )?;
        db.execute(
            "UPDATE sales SET credited_cents = credited_cents + part
             FROM UNNEST($1::BIGINT[], $2::BIGINT[]) t(sale, part) WHERE id = sale",
            params![sales, parts],
        )?;
    }
    Ok(())
}

/// Frees what this money paid of a debt whose amount was wrong, and gives how much that was. Then
/// `settle` has to follow. The customer must be locked.
pub fn take_back(db: &Connection, customer: i64, (sale, shop): (i64, i64)) -> ApiResult<i64> {
    let used: Option<i64> = db.query_opt(
        "DELETE FROM ahead_uses WHERE sale_id = $1 RETURNING amount_cents",
        [sale],
        |row| row.get(0),
    )?;
    let Some(used) = used else { return Ok(0) };
    db.execute(
        "UPDATE sales SET credited_cents = credited_cents - $2 WHERE id = $1",
        [sale, used],
    )?;
    add(db, customer, shop, used)?;
    // It can pay any other debt now.
    let mut others = debts::in_shop(db, customer, shop)?;
    others.retain(|debt| debt.sale != sale);
    let days: Vec<(i64, &str)> = (others.iter())
        .map(|debt| (debt.shop, debt.date.as_str()))
        .collect();
    lock::days(db, &days)?;
    Ok(used)
}

/// Takes away money that was never there. What the customer does not have any more comes back from
/// the newest sales that it paid, which are then owed again.
pub struct Less {
    customer: i64,
    shop: i64,
    amount: i64,
    again: Vec<(Debt, i64)>,
}

impl Less {
    /// The customer must be locked.
    pub fn find(db: &Connection, customer: i64, shop: i64, amount: i64) -> ApiResult<Self> {
        let missing = amount - held(db, customer, shop)?;
        let mut again = Vec::new();
        if missing > 0 {
            let paid = db.query(
                "SELECT s.id, s.number, s.shop_id, s.business_date, u.amount_cents
                 FROM ahead_uses u JOIN sales s ON s.id = u.sale_id
                 WHERE s.customer_id = $1 AND s.shop_id = $2
                 ORDER BY s.business_date DESC, s.id DESC",
                [customer, shop],
                Debt::from_row,
            )?;
            again = debts::clear(paid, missing);
            let found: i64 = again.iter().map(|(_, part)| part).sum();
            if found < missing {
                return Err(ApiError::conflict("money_given_back")
                    .with(json!({ "missing_cents": missing - found })));
            }
        }
        Ok(Self {
            customer,
            shop,
            amount,
            again,
        })
    }

    /// The shops and days of the sales that are owed again.
    pub fn days(&self) -> impl Iterator<Item = (i64, String)> + '_ {
        let day = |(debt, _): &(Debt, i64)| (debt.shop, debt.date.clone());
        self.again.iter().map(day)
    }

    /// Their days must be locked.
    pub fn save(&self, db: &Connection) -> ApiResult<()> {
        let (sales, parts) = debts::columns(&self.again);
        db.execute(
            "DELETE FROM ahead_uses u USING UNNEST($1::BIGINT[], $2::BIGINT[]) t(sale, part)
             WHERE u.sale_id = sale AND u.amount_cents = part",
            params![sales, parts],
        )?;
        db.execute(
            "UPDATE ahead_uses u SET amount_cents = u.amount_cents - part
             FROM UNNEST($1::BIGINT[], $2::BIGINT[]) t(sale, part) WHERE u.sale_id = sale",
            params![sales, parts],
        )?;
        db.execute(
            "UPDATE sales SET credited_cents = credited_cents - part
             FROM UNNEST($1::BIGINT[], $2::BIGINT[]) t(sale, part) WHERE id = sale",
            params![sales, parts],
        )?;
        add(
            db,
            self.customer,
            self.shop,
            parts.iter().sum::<i64>() - self.amount,
        )
    }
}

/// What a customer has ahead in the caller's shop, and where it came from and went.
pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(customer): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CollectDebts)?;
    let lookups = app.lookups.clone();
    app.db
        .read(move |db| {
            let shop = session.shop()?;
            if !db.exists("SELECT 1 FROM customers WHERE id = $1", [customer])? {
                return Err(ApiError::not_found());
            }
            let moves: Vec<Value> = db.query(
                "SELECT kind, number, date, amount_cents FROM (
                     SELECT 'from_before' AS kind, NULL AS number, business_date AS date,
                            amount_cents, 0 AS id
                     FROM old_ahead WHERE customer_id = $1 AND shop_id = $2 AND amount_cents > 0
                     UNION ALL
                     SELECT 'paid', number, business_date, ahead_cents, id FROM receipts
                     WHERE customer_id = $1 AND shop_id = $2 AND ahead_cents > 0 AND NOT voided
                     UNION ALL
                     SELECT 'returned', number, business_date, ahead_cents, id FROM sale_returns
                     WHERE customer_id = $1 AND shop_id = $2 AND ahead_cents > 0
                     UNION ALL
                     SELECT 'used', s.number, s.business_date, -u.amount_cents, s.id
                     FROM ahead_uses u JOIN sales s ON s.id = u.sale_id
                     WHERE s.customer_id = $1 AND s.shop_id = $2
                     UNION ALL
                     SELECT 'handed_back', number, business_date, -amount_cents, id
                     FROM ahead_paybacks WHERE customer_id = $1 AND shop_id = $2) m
                 ORDER BY date DESC, id DESC, kind LIMIT 100",
                [customer, shop],
                object,
            )?;
            // As with what customers owe: going through all of them would show everybody's.
            if !moves.is_empty() && only_own(&session).is_some() {
                lookups.count(session.user_id)?;
            }
            let ahead = held(db, customer, shop)?;
            Ok(Json(json!({ "ahead_cents": ahead, "moves": moves })))
        })
        .await
}

/// Every customer who has money with a shop, for whoever sees who owes what.
pub async fn list(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::SeeProfit)?;
    let only = report_shop(&session, None)?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT a.customer_id, c.name AS customer, c.phone, a.shop_id, h.name AS shop,
                        a.amount_cents AS ahead_cents,
                        COALESCE(o.amount_cents, 0) AS from_before_cents
                 FROM customer_ahead a JOIN customers c ON c.id = a.customer_id
                 JOIN shops h ON h.id = a.shop_id
                 LEFT JOIN old_ahead o ON o.customer_id = a.customer_id AND o.shop_id = a.shop_id
                 WHERE (a.amount_cents > 0 OR o.amount_cents > 0)
                   AND ($1::BIGINT IS NULL OR a.shop_id = $1)
                 ORDER BY a.amount_cents DESC, a.customer_id, a.shop_id",
                [only],
                object,
            )?;
            Ok(Json(Value::Array(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPayback {
    amount_cents: i64,
    /// What the customer had ahead when they looked.
    seen_ahead_cents: i64,
    /// How it was given. Left out: in cash.
    method_id: Option<i64>,
}

static PAYBACK: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO ahead_paybacks (number, shop_id, customer_id, user_id, business_date,
                                     created_at, amount_cents, method_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, {}) RETURNING id",
        cash::method("$8")
    )
});

/// The customer wants the money back.
pub async fn pay_back(
    State(app): State<App>,
    session: Session,
    Path(customer): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewPayback = parse(&body)?;
    let route = format!("payback/{customer}");
    let lookups = app.lookups.clone();
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::CollectDebts)?;
        lock::customer(db, customer)?;
        if !db.exists("SELECT 1 FROM customers WHERE id = $1", [customer])? {
            return Err(ApiError::not_found());
        }
        let shop = session.shop()?;
        let ahead = held(db, customer, shop)?;
        // Trying amounts would find out what everybody has here.
        let guesses = ahead > 0 && only_own(session).is_some();
        if guesses {
            lookups.check(session.user_id)?;
        }
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        let (seen, field) = (input.seen_ahead_cents, "seen_ahead_cents");
        let refused = match still("ahead_changed", field, seen, ahead) {
            Ok(()) if amount > ahead => {
                Some(ApiError::invalid("more_than_ahead").with(json!({ "ahead_cents": ahead })))
            }
            answer => answer.err(),
        };
        if let Some(error) = refused {
            return Err(match guesses {
                true => lookups.count(session.user_id).err().unwrap_or(error),
                false => error,
            });
        }
        let number = next_number(db, shop, "PB")?;
        let (day, at) = clock::dated_now();
        let date = clock::text(day);
        lock::days(db, &[(shop, &date)])?;
        let id = db.insert(
            &PAYBACK,
            params![
                number,
                shop,
                customer,
                session.user_id,
                date,
                at,
                amount,
                input.method_id
            ],
        )?;
        add(db, customer, shop, -amount)?;
        Did::new("payback")
            .of(id)
            .numbered(&number)
            .about(Name::Customer(customer))
            .worth(amount)
            .save(db, session)?;
        Ok(json!({ "id": id, "number": number, "ahead_cents": ahead - amount }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FromBefore {
    shop_id: i64,
    customer_id: i64,
    amount_cents: i64,
    /// What it said when they looked: 0 if nothing was entered yet.
    seen_amount_cents: i64,
}

/// What a customer had paid ahead before this system was used. The owner sets or corrects it.
pub async fn set_from_before(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: FromBefore = parse(&body)?;
    post_once(&app, session, &headers, "old-ahead", body, move |db, session| {
        let (customer, shop) = (input.customer_id, input.shop_id);
        lock::customer(db, customer)?;
        for (table, id, unknown) in [
            ("customers", customer, "unknown_customer"),
            ("shops", shop, "unknown_shop"),
        ] {
            if !db.exists(&format!("SELECT 1 FROM {table} WHERE id = $1"), [id])? {
                return Err(ApiError::invalid(unknown));
            }
        }
        let before = from_before(db, customer, shop)?;
        still("amount_changed", "seen_amount_cents", input.seen_amount_cents, before)?;
        change_from_before(db, session, (customer, shop), before, input.amount_cents)?;
        Ok(json!({ "amount_cents": input.amount_cents, "ahead_cents": held(db, customer, shop)? }))
    })
    .await
}

fn from_before(db: &Connection, customer: i64, shop: i64) -> ApiResult<i64> {
    let sql = "SELECT amount_cents FROM old_ahead WHERE customer_id = $1 AND shop_id = $2";
    let found = db.query_opt(sql, [customer, shop], |row| row.get(0))?;
    Ok(found.unwrap_or(0))
}

/// Locks all customers of a file together, and the days of what they owe here.
pub fn hold(db: &Connection, shop: i64, customers: &[i64]) -> ApiResult<()> {
    lock::customers(db, customers)?;
    let days: Vec<String> = db.query(
        "SELECT DISTINCT business_date FROM sales
         WHERE customer_id = ANY($1) AND shop_id = $2
           AND paid_cents + credited_cents < total_cents",
        params![customers, shop],
        |row| row.get(0),
    )?;
    let days: Vec<(i64, &str)> = days.iter().map(|day| (shop, &**day)).collect();
    Ok(lock::days(db, &days)?)
}

/// The first time, from a file. Everything must be locked with `hold`.
pub fn enter(
    db: &Connection,
    owner: &Session,
    customer: i64,
    shop: i64,
    amount: i64,
) -> ApiResult<()> {
    let sql = "SELECT 1 FROM old_ahead WHERE customer_id = $1 AND shop_id = $2";
    if db.exists(sql, [customer, shop])? {
        return Err(ApiError::conflict("already_exists"));
    }
    if amount == 0 {
        return Err(ApiError::invalid("invalid_amount"));
    }
    change_from_before(db, owner, (customer, shop), 0, amount)
}

fn change_from_before(
    db: &Connection,
    session: &Session,
    (customer, shop): (i64, i64),
    before: i64,
    after: i64,
) -> ApiResult<()> {
    let after = money::check_cents(after)?;
    if after == before {
        activity::nothing_new(db);
        return Ok(());
    }
    let less = match after < before {
        true => Some(Less::find(db, customer, shop, before - after)?),
        false => None,
    };
    db.execute(
        "INSERT INTO old_ahead (customer_id, shop_id, business_date, amount_cents)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (customer_id, shop_id) DO UPDATE SET amount_cents = excluded.amount_cents",
        params![customer, shop, clock::text(clock::today()), after],
    )?;
    match less {
        Some(less) => {
            let days: Vec<(i64, String)> = less.days().collect();
            let days: Vec<(i64, &str)> = days.iter().map(|(it, day)| (*it, &**day)).collect();
            lock::days(db, &days)?;
            less.save(db)?;
        }
        None => {
            let owed = debts::in_shop(db, customer, shop)?;
            let days: Vec<(i64, &str)> = owed.iter().map(|it| (it.shop, &*it.date)).collect();
            lock::days(db, &days)?;
            add(db, customer, shop, after - before)?;
            settle(db, customer)?;
        }
    }
    Did::new("old_ahead")
        .at(shop)
        .about(Name::Customer(customer))
        .worth(after)
        .with("before_cents", before)
        .save(db, session)
}
