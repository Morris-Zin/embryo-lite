//! How money was paid, cash carried from one drawer to another, and counting the drawer at
//! the end of the day.
//!
//! Nothing here is added up in advance. What a drawer should hold always comes from the
//! vouchers themselves, so a voucher that is undone later opens its day again by itself.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::{Filter, object};
use crate::money;
use crate::parties::{optional, required};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::vouchers::{next_number, parse, post_once};

/// How often staff may count a day before the owner has to look at it. With more tries they
/// could find out what the drawer should hold.
const TRIES: i64 = 2;

/// The way money was paid: the one that was named, or cash. For use inside a statement.
/// Gives nothing, which a statement then refuses, for one that is unknown or switched off.
pub fn method(placeholder: &str) -> String {
    format!(
        "(SELECT id FROM payment_methods WHERE CASE WHEN {placeholder}::BIGINT IS NULL
              THEN cash ELSE active AND id = {placeholder} END)"
    )
}

/// One part of what a customer pays.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    /// Left out: cash.
    pub method_id: Option<i64>,
    pub amount_cents: i64,
}

/// What was paid now: either one amount in cash, or its parts.
pub fn parts(cash: Option<i64>, parts: &[Part]) -> ApiResult<Vec<(Option<i64>, i64)>> {
    if let Some(cash) = cash {
        if !parts.is_empty() {
            return Err(ApiError::invalid("paid_twice"));
        }
        let cash = money::check_cents(cash)?;
        return Ok(if cash == 0 {
            vec![]
        } else {
            vec![(None, cash)]
        });
    }
    let mut checked = Vec::with_capacity(parts.len());
    for part in parts {
        if checked.iter().any(|(method, _)| *method == part.method_id) {
            return Err(ApiError::invalid("method_twice"));
        }
        match money::check_cents(part.amount_cents)? {
            0 => return Err(ApiError::invalid("invalid_amount")),
            amount => checked.push((part.method_id, amount)),
        }
    }
    Ok(checked)
}

pub async fn methods(State(app): State<App>, _: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(|db| {
            let rows: Vec<Value> = db.query(
                "SELECT id, name, cash, active FROM payment_methods ORDER BY NOT cash, id",
                (),
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Method {
    name: String,
    #[serde(default = "yes")]
    active: bool,
}

fn yes() -> bool {
    true
}

pub async fn add_method(
    State(app): State<App>,
    session: Session,
    Json(input): Json<Method>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let name = required(&input.name, "name_required")?;
    app.write_as(session, move |db, _| {
        let id = db.insert(
            "INSERT INTO payment_methods (name, active) VALUES ($1, $2) RETURNING id",
            params![name, input.active],
        )?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn update_method(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Method>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let name = required(&input.name, "name_required")?;
    app.write_as(session, move |db, _| {
        let cash: bool = db
            .query_opt(
                "UPDATE payment_methods SET name = $2, active = $3 WHERE id = $1 RETURNING cash",
                params![id, name, input.active],
                |row| row.get(0),
            )?
            .ok_or_else(ApiError::not_found)?;
        if cash && !input.active {
            return Err(ApiError::invalid("cash_is_always_there"));
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Direction {
    In,
    Out,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewCashMove {
    direction: Direction,
    amount_cents: i64,
    /// The other shop. Left out: the owner, the bank or the safe.
    other_shop_id: Option<i64>,
    #[serde(default)]
    note: String,
}

/// Cash that was put into the drawer or taken out of it, but was neither earned nor spent.
pub async fn move_cash(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewCashMove = parse(&body)?;
    post_once(&app, session, &headers, "cash", body, move |db, session| {
        session.require(Right::MoveCash)?;
        lock::keep_links(db)?;
        let shop = session.shop()?;
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        if input.other_shop_id == Some(shop) {
            return Err(ApiError::invalid("same_shop"));
        }
        if matches!(input.direction, Direction::In) && input.other_shop_id.is_some() {
            // The shop that gives it away writes it down, or it would count twice.
            return Err(ApiError::invalid("sender_enters_it"));
        }
        let (from, to) = match input.direction {
            Direction::Out => (Some(shop), input.other_shop_id),
            Direction::In => (None, Some(shop)),
        };
        let note = optional(Some(&input.note), 500)?.unwrap_or_default();
        let number = next_number(db, shop, "C")?;
        let id = db.insert(
            "INSERT INTO cash_moves (number, shop_id, from_shop_id, to_shop_id, user_id,
                                     business_date, amount_cents, note)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
            params![
                number,
                shop,
                from,
                to,
                session.user_id,
                clock::text(clock::today()),
                amount,
                note
            ],
        )?;
        Ok(json!({ "id": id, "number": number }))
    })
    .await
}

/// Cash that went in or out of one shop's drawer this way, newest first.
pub async fn cash_moves(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require(Right::MoveCash)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?
                .max(session.earliest_visible(db, shop)?);
            let to = checked_date(filter.to.as_deref(), today)?;
            let own = session.only_own(session.may(Right::SeeAllVouchers));
            let rows: Vec<Value> = db.query(
                "SELECT v.id, v.number, v.business_date AS date, v.from_shop_id, f.name AS from_shop,
                        v.to_shop_id, t.name AS to_shop, v.amount_cents, v.note, v.voided,
                        u.username AS entered_by
                 FROM cash_moves v JOIN users u ON u.id = v.user_id
                 LEFT JOIN shops f ON f.id = v.from_shop_id LEFT JOIN shops t ON t.id = v.to_shop_id
                 WHERE (v.from_shop_id = $1 OR v.to_shop_id = $1)
                   AND v.business_date BETWEEN $2 AND $3 AND v.id < $4
                   AND ($5::BIGINT IS NULL OR v.user_id = $5 OR v.to_shop_id = $1)
                 ORDER BY v.id DESC LIMIT 100",
                params![shop, from, to, filter.before_id.unwrap_or(i64::MAX), own],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// What the drawer should have gained in one day: every cash voucher of that day, whatever
/// day the sale it belongs to was. The change it was opened with comes on top.
fn expected(db: &Connection, shop: i64, date: &str) -> ApiResult<i64> {
    Ok(db.query_one(
        "SELECT COALESCE(SUM(m.amount_cents), 0) FROM money_moves m
         JOIN payment_methods p ON p.id = m.method_id
         WHERE m.shop_id = $1 AND m.business_date = $2 AND p.cash",
        params![shop, date],
        |row| row.get(0),
    )?)
}

/// One time that somebody counted.
struct Count {
    counted: i64,
    /// Without the change that was there in the morning.
    expected: i64,
    opening: i64,
    allowed: i64,
    accepted: bool,
}

impl Count {
    fn difference(&self) -> i64 {
        self.counted - self.opening - self.expected
    }

    fn result(&self) -> &'static str {
        match self.difference() {
            _ if self.difference().abs() <= self.allowed => "match",
            0.. => "over",
            _ => "short",
        }
    }
}

/// A shop's day with every count so far, the newest last.
struct Day {
    expected: i64,
    /// The change that is always in this drawer.
    opening: i64,
    counts: Vec<Count>,
}

impl Day {
    fn load(db: &Connection, shop: i64, date: &str) -> ApiResult<Self> {
        let counts = db.query(
            "SELECT counted_cents, expected_cents, opening_cents, allowed_cents, accepted_by IS NOT NULL
             FROM cash_counts WHERE shop_id = $1 AND business_date = $2 ORDER BY id",
            params![shop, date],
            |row| {
                Ok(Count {
                    counted: row.get(0)?,
                    expected: row.get(1)?,
                    opening: row.get(2)?,
                    allowed: row.get(3)?,
                    accepted: row.get(4)?,
                })
            },
        )?;
        Ok(Self {
            expected: expected(db, shop, date)?,
            opening: db
                .query_opt(
                    "SELECT opening_cash_cents FROM shops WHERE id = $1",
                    [shop],
                    |row| row.get(0),
                )?
                .ok_or_else(ApiError::not_found)?,
            counts,
        })
    }

    /// Counts made since the day's cash last changed.
    fn tries(&self) -> i64 {
        let newest_first = self.counts.iter().rev();
        newest_first
            .take_while(|count| count.expected == self.expected)
            .count() as i64
    }

    fn status(&self) -> &'static str {
        let Some(last) = self.counts.last() else {
            return "open";
        };
        if last.expected != self.expected {
            return "changed";
        }
        match (last.accepted || last.result() == "match", self.tries()) {
            (true, _) => "closed",
            (false, TRIES..) => "for_owner",
            (false, _) => "count_again",
        }
    }
}

#[derive(Deserialize)]
pub struct Which {
    shop_id: Option<i64>,
    date: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewCount {
    counted_cents: i64,
    /// Left out: today. A day that was forgotten can still be counted.
    date: Option<String>,
}

/// Any day that has come and that this person can still look at.
fn countable(
    db: &Connection,
    session: &Session,
    shop: i64,
    date: Option<&str>,
) -> ApiResult<String> {
    let today = clock::text(clock::today());
    let date = checked_date(date, today.clone())?;
    if date > today || date < session.earliest_visible(db, shop)? {
        return Err(ApiError::invalid("invalid_date"));
    }
    Ok(date)
}

/// Saves what was counted, and only then tells whether it is right. Staff never learn by how
/// much it is wrong.
pub async fn count(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewCount = parse(&body)?;
    post_once(&app, session, &headers, "cash-count", body, move |db, session| {
        session.require(Right::CloseDay)?;
        lock::keep_links(db)?;
        let shop = session.shop()?;
        // One count of a shop at a time, or two people would have twice the tries.
        lock::row(db, "shops", shop)?;
        let date = countable(db, session, shop, input.date.as_deref())?;
        let day = Day::load(db, shop, &date)?;
        match day.status() {
            "closed" => return Err(ApiError::conflict("already_closed")),
            "for_owner" if !session.is_owner() => {
                return Err(ApiError::conflict("waiting_for_owner"));
            }
            _ => {}
        }
        db.execute(
            "INSERT INTO cash_counts (shop_id, business_date, counted_cents, expected_cents,
                                      opening_cents, allowed_cents, user_id, created_at)
             SELECT id, $2, $3, $4, opening_cash_cents, cash_difference_cents, $5, $6 FROM shops WHERE id = $1",
            params![
                shop,
                date,
                money::check_cents(input.counted_cents)?,
                day.expected,
                session.user_id,
                clock::now()
            ],
        )?;
        show(db, session, shop, &date)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Accepted {
    shop_id: i64,
    date: String,
    reason: String,
}

/// The owner closes a day although its last count was wrong.
pub async fn accept(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: Accepted = parse(&body)?;
    let reason = required(&input.reason, "reason_required")?;
    post_once(&app, session, &headers, "cash-accept", body, move |db, session| {
        lock::row(db, "shops", input.shop_id)?;
        let date = countable(db, session, input.shop_id, Some(&input.date))?;
        match Day::load(db, input.shop_id, &date)?.status() {
            "count_again" | "for_owner" => {}
            "closed" => return Err(ApiError::conflict("already_closed")),
            // The owner would accept a difference that nobody has seen.
            _ => return Err(ApiError::conflict("count_first")),
        }
        db.execute(
            "UPDATE cash_counts SET accepted_by = $3, accepted_reason = $4, accepted_at = $5
             WHERE id = (SELECT MAX(id) FROM cash_counts WHERE shop_id = $1 AND business_date = $2)",
            params![input.shop_id, date, session.user_id, reason, clock::now()],
        )?;
        show(db, session, input.shop_id, &date)
    })
    .await
}

pub async fn day(
    State(app): State<App>,
    session: Session,
    Query(which): Query<Which>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CloseDay)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(which.shop_id)?;
            let date = countable(db, &session, shop, which.date.as_deref())?;
            show(db, &session, shop, &date).map(Json)
        })
        .await
}

/// A day as this person may see it. Amounts that would give the answer away are the owner's.
fn show(db: &Connection, session: &Session, shop: i64, date: &str) -> ApiResult<Value> {
    let day = Day::load(db, shop, date)?;
    let mut counts: Vec<Value> = db.query(
        "SELECT c.counted_cents, u.username AS counted_by, c.created_at, a.username AS accepted_by,
                c.accepted_reason, c.accepted_at
         FROM cash_counts c JOIN users u ON u.id = c.user_id LEFT JOIN users a ON a.id = c.accepted_by
         WHERE c.shop_id = $1 AND c.business_date = $2 ORDER BY c.id",
        params![shop, date],
        object,
    )?;
    for (row, count) in counts.iter_mut().zip(&day.counts) {
        row["result"] = json!(count.result());
        if session.is_owner() {
            row["expected_cents"] = json!(count.opening + count.expected);
            row["difference_cents"] = json!(count.difference());
        }
    }
    let mut shown = json!({
        "shop_id": shop,
        "date": date,
        "status": day.status(),
        "tries_left": (TRIES - day.tries()).max(0),
        "counts": counts,
    });
    if session.is_owner() {
        shown["expected_cents"] = json!(day.opening + day.expected);
        shown["methods"] = json!(by_method(db, shop, date)?);
    }
    Ok(shown)
}

/// Where the day's money came from and went, for each way of paying.
fn by_method(db: &Connection, shop: i64, date: &str) -> ApiResult<Vec<Value>> {
    Ok(db.query(
        "SELECT p.id, p.name, p.cash,
                COALESCE(SUM(m.amount_cents) FILTER (WHERE m.kind = 'receipt'), 0) AS received_cents,
                COALESCE(-SUM(m.amount_cents) FILTER (WHERE m.kind = 'refund'), 0) AS refunded_cents,
                COALESCE(-SUM(m.amount_cents) FILTER (WHERE m.kind = 'expense'), 0) AS expenses_cents,
                COALESCE(-SUM(m.amount_cents) FILTER (WHERE m.kind = 'supplier'), 0)
                    AS paid_to_suppliers_cents,
                COALESCE(-SUM(m.amount_cents) FILTER (WHERE m.kind = 'freight'), 0) AS freight_cents,
                COALESCE(SUM(m.amount_cents) FILTER (WHERE m.kind = 'moved'), 0) AS moved_cents,
                COALESCE(SUM(m.amount_cents), 0) AS total_cents
         FROM payment_methods p LEFT JOIN money_moves m
             ON m.method_id = p.id AND m.shop_id = $1 AND m.business_date = $2
         WHERE p.active OR m.shop_id IS NOT NULL
         GROUP BY p.id ORDER BY NOT p.cash, p.id",
        params![shop, date],
        object,
    )?)
}

/// For the owner: every day of every shop on which something was sold, money moved or
/// somebody counted, and whether it is closed.
pub async fn days(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?;
            let to = checked_date(filter.to.as_deref(), today)?;
            let places: Vec<(i64, String, String)> = db.query(
                "SELECT s.id, s.name, d.business_date FROM shops s
                 JOIN (SELECT shop_id, business_date FROM day_totals WHERE business_date BETWEEN $2 AND $3
                       UNION SELECT shop_id, business_date FROM money_moves
                             WHERE business_date BETWEEN $2 AND $3
                       UNION SELECT shop_id, business_date FROM cash_counts
                             WHERE business_date BETWEEN $2 AND $3) d ON d.shop_id = s.id
                 WHERE $1::BIGINT IS NULL OR s.id = $1
                 ORDER BY d.business_date DESC, s.id LIMIT 200",
                params![filter.shop_id, from, to],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            let mut rows = Vec::with_capacity(places.len());
            for (shop, name, date) in places {
                let day = Day::load(db, shop, &date)?;
                let last = day.counts.last();
                rows.push(json!({
                    "shop_id": shop,
                    "shop": name,
                    "date": date,
                    "status": day.status(),
                    "expected_cents": day.opening + day.expected,
                    "counted_cents": last.map(|count| count.counted),
                    "difference_cents": last.map(|count| count.counted - count.opening - day.expected),
                }));
            }
            Ok(Json(json!(rows)))
        })
        .await
}
