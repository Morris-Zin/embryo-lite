//! How money was paid, cash carried from one drawer to another, and counting the drawer at
//! the end of the day.
//!
//! Nothing here is added up in advance. What a drawer should hold always comes from the
//! vouchers themselves, so a voucher that is undone later opens its day again by itself.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::Duration;

use crate::App;
use crate::activity::{Did, Name};
use crate::auth::Session;
use crate::clock;
use crate::db::{self, Connection, Row, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::{self, Filter, Mixed, object};
use crate::money;
use crate::old_records;
use crate::parties::{optional, required};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::vouchers::{Edit, Replaced, next_number, parse, post_once};

/// How often staff may count a day before the owner has to look at it. Every try tells them a
/// little about what the drawer should hold, and the owner sees them all.
const TRIES: i64 = 5;
/// How many wrong counts a day can have in all. A voucher that changes the day's cash gives
/// new tries, and staff can enter one whenever they like.
const WRONG_COUNTS: i64 = 10;

/// The way money was paid: the one that was named, or cash. For use inside a statement.
/// Gives nothing, which a statement then refuses, for one that is unknown or switched off,
/// and for the box, which is only for small expenses.
pub fn method(placeholder: &str) -> String {
    usable(placeholder, "active AND NOT box")
}

/// The same for an expense.
pub fn method_or_box(placeholder: &str) -> String {
    usable(placeholder, "active")
}

fn usable(placeholder: &str, allowed: &str) -> String {
    format!(
        "(SELECT id FROM payment_methods WHERE CASE WHEN {placeholder}::BIGINT IS NULL
              THEN cash ELSE {allowed} AND id = {placeholder} END)"
    )
}

/// One part of what a customer pays.
#[derive(Deserialize, Serialize)]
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
                "SELECT id, name, cash, box, active, version FROM payment_methods ORDER BY NOT cash, id",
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
    /// Only for a new method. It stays what it is.
    #[serde(default, rename = "box")]
    is_box: bool,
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
    app.write_as(session, move |db, session| {
        let id = db.insert(
            "INSERT INTO payment_methods (name, active, box) VALUES ($1, $2, $3) RETURNING id",
            params![name, input.active, input.is_box],
        )?;
        Did::new("payment_method")
            .of(id)
            .numbered(&name)
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn update_method(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new: input }: Edit<Method>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let name = required(&input.name, "name_required")?;
    app.write_as(session, move |db, session| {
        let replaced = Replaced::lock(db, "payment_methods", id, seen)?;
        let (cash, is_box): (bool, bool) = db
            .query_opt(
                "UPDATE payment_methods SET name = $2, active = $3 WHERE id = $1
                 RETURNING cash, box",
                params![id, name, input.active],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .ok_or_else(ApiError::not_found)?;
        if cash && !input.active {
            return Err(ApiError::invalid("cash_is_always_there"));
        }
        if input.is_box && !is_box {
            return Err(ApiError::invalid("box_is_new"));
        }
        let did = Did::new("payment_method_change").numbered(&name);
        replaced.finish(db, session, did)?;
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
    /// The other side is this shop's own box for small expenses.
    #[serde(default, rename = "box")]
    with_box: bool,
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
        if input.with_box {
            if input.other_shop_id.is_some() {
                return Err(ApiError::invalid("invalid_request"));
            }
            // What is left in a box that is no longer used can still go back.
            let back = matches!(input.direction, Direction::In);
            let usable = "SELECT 1 FROM payment_methods WHERE box AND (active OR $1)";
            if !db.exists(usable, [back])? {
                return Err(ApiError::invalid("no_box"));
            }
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
                                     business_date, amount_cents, note, box)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
            params![
                number,
                shop,
                from,
                to,
                session.user_id,
                clock::text(clock::today()),
                amount,
                note,
                input.with_box
            ],
        )?;
        let direction = match input.direction {
            Direction::In => "in",
            Direction::Out => "out",
        };
        Did::new("cash_move")
            .of(id)
            .numbered(&number)
            .about(input.other_shop_id.map(Name::Shop))
            .worth(amount)
            .with("direction", direction)
            .with("box", input.with_box.then_some(true))
            .with("note", note)
            .save(db, session)?;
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
        .read_or_list(filter.with_old, move |db| {
            let shop = session.shop_or_all(filter.shop_id)?;
            let today = clock::text(clock::today());
            let mut from = checked_date(filter.from.as_deref(), today.clone())?;
            if let Some(shop) = shop {
                from = from.max(session.earliest_visible(db, shop)?);
            }
            let to = checked_date(filter.to.as_deref(), today)?;
            let own = session.only_own(session.may(Right::SeeAllVouchers));
            let most = filter.most();
            let mut last = filter.before_id.unwrap_or(i64::MAX);
            let mut mixed = None;
            let (mut place, mut order) = ("v.id < $4 AND $6::DATE IS NULL", "v.id DESC");
            if filter.with_old && old_records::sees_moved_money(&session) {
                let (before, old) = (filter.before_id, filter.before_old);
                let start = Mixed::start(db, "cash_moves", Some("old_records"), to.clone(), before, old)?;
                last = start.new;
                mixed = Some(start);
                (place, order) = ("(v.business_date, v.id) < ($6, $4)", "v.business_date DESC, v.id DESC");
            }
            let mut rows: Vec<Value> = db.query(
                &format!("SELECT v.id, v.number, v.business_date AS date, v.from_shop_id, f.name AS from_shop,
                        v.to_shop_id, t.name AS to_shop, v.box, v.amount_cents, v.note, v.voided,
                        u.username AS entered_by
                 FROM cash_moves v JOIN users u ON u.id = v.user_id
                 LEFT JOIN shops f ON f.id = v.from_shop_id LEFT JOIN shops t ON t.id = v.to_shop_id
                 WHERE ($1::BIGINT IS NULL OR v.from_shop_id = $1 OR v.to_shop_id = $1)
                   AND v.business_date BETWEEN $2 AND $3 AND {place}
                   AND ($5::BIGINT IS NULL OR v.user_id = $5
                        OR (v.to_shop_id = $1 AND v.from_shop_id IS NOT NULL))
                 ORDER BY {order} LIMIT {most}"),
                params![shop, from, to, last, own, mixed.as_ref().map(|mixed| mixed.day.clone())],
                object,
            )?;
            if let Some(mixed) = mixed {
                rows.extend(old_records::moved_money(db, shop, &from, &mixed, most)?);
                rows = history::by_day(rows, most);
            }
            Ok(Json(json!(rows)))
        })
        .await
}

/// What a shop's box for small expenses holds after a day, and what that day changed. It has
/// no count: whoever refills it compares this with what is in it.
pub async fn small_box(
    State(app): State<App>,
    session: Session,
    Query(which): Query<Which>,
) -> ApiResult<Json<Value>> {
    session.require(Right::EnterExpenses)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(which.shop_id)?;
            let today = clock::text(clock::today());
            let date = checked_date(which.date.as_deref(), today.clone())?;
            if date > today || date < session.earliest_visible(db, shop)? {
                return Err(ApiError::invalid("invalid_date"));
            }
            let held: Value = db
                .query_opt(
                    "SELECT m.id AS method_id, m.name, put_in - spent AS balance_cents,
                            put_in_today AS put_in_cents, spent_today AS spent_cents
                     FROM payment_methods m,
                     LATERAL (
                         SELECT COALESCE(SUM(signed), 0) AS put_in,
                                COALESCE(SUM(signed) FILTER (WHERE business_date = $2), 0)
                                    AS put_in_today
                         FROM (SELECT business_date, CASE WHEN from_shop_id IS NULL
                                          THEN -amount_cents ELSE amount_cents END AS signed
                               FROM cash_moves
                               WHERE box AND NOT voided AND shop_id = $1
                                 AND business_date <= $2) moves
                     ) filled,
                     LATERAL (
                         SELECT COALESCE(SUM(amount_cents), 0) AS spent,
                                COALESCE(SUM(amount_cents) FILTER (WHERE business_date = $2), 0)
                                    AS spent_today
                         FROM expenses
                         WHERE method_id = m.id AND NOT voided AND shop_id = $1
                           AND business_date <= $2
                     ) used
                     WHERE m.box",
                    params![shop, date],
                    object,
                )?
                .ok_or_else(|| ApiError::invalid("no_box"))?;
            Ok(Json(held))
        })
        .await
}

/// What the drawer should have gained in one day: every cash voucher of that day, whatever
/// day the sale it belongs to was. The change it was opened with comes on top.
fn gained(db: &Connection, shop: i64, date: &str) -> ApiResult<i64> {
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
    id: i64,
    counted: i64,
    expected: i64,
    opening: i64,
    allowed: i64,
    /// What the drawer should have held when the owner accepted this count.
    accepted: Option<i64>,
}

const COUNTS: &str = "
    SELECT id, counted_cents, expected_cents, opening_cents, allowed_cents, accepted_cents, shop_id,
           business_date
    FROM cash_counts";

fn opening_now(db: &Connection, shop: i64) -> ApiResult<Option<i64>> {
    let sql = "SELECT opening_cash_cents FROM shops WHERE id = $1";
    Ok(db.query_opt(sql, [shop], |row| row.get(0))?)
}

impl Count {
    fn read(row: &Row) -> db::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            counted: row.get(1)?,
            expected: row.get(2)?,
            opening: row.get(3)?,
            allowed: row.get(4)?,
            accepted: row.get(5)?,
        })
    }

    fn difference(&self) -> i64 {
        self.counted - self.expected
    }

    fn result(&self) -> &'static str {
        match self.difference() {
            _ if self.difference().abs() <= self.allowed => MATCH,
            0.. => "over",
            _ => "short",
        }
    }
}

const MATCH: &str = "match";

/// A shop's day with every count so far, the newest last.
struct Day {
    /// The change that was in the drawer in the morning.
    opening: i64,
    /// With that change.
    expected: i64,
    counts: Vec<Count>,
}

impl Day {
    fn load(db: &Connection, shop: i64, date: &str) -> ApiResult<Self> {
        let counts = db.query(
            &format!("{COUNTS} WHERE shop_id = $1 AND business_date = $2 ORDER BY id"),
            params![shop, date],
            Count::read,
        )?;
        Self::with(
            counts,
            opening_now(db, shop)?,
            gained(db, shop, date)?,
            date,
        )
    }

    /// From what the shop opens with now, and what the drawer gained that day.
    fn with(counts: Vec<Count>, now: Option<i64>, gained: i64, date: &str) -> ApiResult<Self> {
        // A new setting is for today. Days that were counted before keep what they had.
        let past = date < clock::text(clock::today()).as_str();
        let opening = match counts.last() {
            Some(last) if past => last.opening,
            _ => now.ok_or_else(ApiError::not_found)?,
        };
        Ok(Self {
            opening,
            expected: opening + gained,
            counts,
        })
    }

    /// How often staff may still count.
    fn tries_left(&self) -> i64 {
        let newest_first = self.counts.iter().rev();
        let since_change = newest_first
            .take_while(|count| count.expected == self.expected)
            .count() as i64;
        let wrong = self.counts.iter().filter(|count| count.result() != MATCH);
        (TRIES - since_change)
            .min(WRONG_COUNTS - wrong.count() as i64)
            .max(0)
    }

    fn status(&self) -> &'static str {
        let Some(last) = self.counts.last() else {
            return "open";
        };
        let same = last.expected == self.expected;
        if last.accepted == Some(self.expected) || (same && last.result() == MATCH) {
            return "closed";
        }
        match self.tries_left() {
            0 => "for_owner",
            _ if same => "count_again",
            _ => "changed",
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

/// Any day that has come and that this person can still look at. Yesterday always is, because
/// a drawer may be counted after midnight.
fn countable(
    db: &Connection,
    session: &Session,
    shop: i64,
    date: Option<&str>,
) -> ApiResult<String> {
    let today = clock::text(clock::today());
    let date = checked_date(date, today.clone())?;
    let earliest = session.earliest_visible(db, shop)?;
    if date > today || date < earliest.min(clock::window_start(2)) {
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
    let reader = session.clone();
    let saved = post_once(
        &app,
        session,
        &headers,
        "cash-count",
        body,
        move |db, session| {
            session.require(Right::CloseDay)?;
            lock::keep_links(db)?;
            let shop = session.shop()?;
            // One count of a shop at a time, or two people would have twice the tries.
            lock::row(db, "shops", shop)?;
            let date = countable(db, session, shop, input.date.as_deref())?;
            if db.exists(
                "SELECT 1 FROM late_entries e JOIN payment_methods m ON m.id = e.method_id
                 WHERE e.shop_id = $1 AND e.business_date = $2 AND e.answered_at IS NULL AND m.cash",
                params![shop,date],
            )? {
                return Err(ApiError::conflict("waiting_for_owner"));
            }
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
             SELECT id, $2, $3, $4, $5, cash_difference_cents, $6, $7 FROM shops WHERE id = $1",
                params![
                    shop,
                    date,
                    money::check_cents(input.counted_cents)?,
                    day.expected,
                    day.opening,
                    session.user_id,
                    clock::now()
                ],
            )?;
            Did::new("cash_count")
                .worth(input.counted_cents)
                .with("date", date.as_str())
                .with("expected_cents", day.expected)
                .save(db, session)?;
            Ok(json!({ "shop_id": shop, "date": date }))
        },
    )
    .await?;
    shown_to(&app, reader, saved.0).await
}

/// The day of a count that was just saved. It is not saved with the count, because whoever
/// sends the same count again may be allowed to see less.
async fn shown_to(app: &App, session: Session, saved: Value) -> ApiResult<Json<Value>> {
    let place: Accepted = parse(&saved)?;
    app.db
        .read(move |db| show(db, &session, place.shop_id, &place.date).map(Json))
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewAcceptance {
    shop_id: i64,
    date: String,
    reason: String,
    /// The count that the owner looked at, and what the drawer should have held then.
    count_id: i64,
    expected_cents: i64,
}

#[derive(Deserialize)]
struct Accepted {
    shop_id: i64,
    date: String,
}

/// The owner closes a day although its last count was wrong.
pub async fn accept(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: NewAcceptance = parse(&body)?;
    let reason = required(&input.reason, "reason_required")?;
    let reader = session.clone();
    let saved = post_once(
        &app,
        session,
        &headers,
        "cash-accept",
        body,
        move |db, session| {
            lock::row(db, "shops", input.shop_id)?;
            let date = countable(db, session, input.shop_id, Some(&input.date))?;
            let day = Day::load(db, input.shop_id, &date)?;
            let Some(last) = day.counts.last() else {
                return Err(ApiError::conflict("count_first"));
            };
            if day.status() == "closed" {
                return Err(ApiError::conflict("already_closed"));
            }
            if (last.id, day.expected) != (input.count_id, input.expected_cents) {
                // The owner would accept a difference that they have not seen.
                return Err(ApiError::conflict("day_changed"));
            }
            db.execute(
                "UPDATE cash_counts SET accepted_by = $2, accepted_reason = $3, accepted_at = $4,
                    accepted_cents = $5
             WHERE id = $1",
                params![last.id, session.user_id, reason, clock::now(), day.expected],
            )?;
            Did::new("cash_accept")
                .at(input.shop_id)
                .worth(day.expected)
                .with("date", date.as_str())
                .with("reason", reason.as_str())
                .save(db, session)?;
            Ok(json!({ "shop_id": input.shop_id, "date": date }))
        },
    )
    .await?;
    shown_to(&app, reader, saved.0).await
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
        "SELECT c.id, c.counted_cents, u.role = 'owner' AS by_owner, u.username AS counted_by, c.created_at, a.username AS accepted_by,
                c.accepted_reason, c.accepted_at
         FROM cash_counts c JOIN users u ON u.id = c.user_id LEFT JOIN users a ON a.id = c.accepted_by
         WHERE c.shop_id = $1 AND c.business_date = $2 ORDER BY c.id",
        params![shop, date],
        object,
    )?;
    for (row, count) in counts.iter_mut().zip(&day.counts) {
        row["result"] = json!(count.result());
        let by_owner = row["by_owner"] == true;
        if session.is_owner() {
            row["expected_cents"] = json!(count.expected);
            row["difference_cents"] = json!(count.difference());
        } else {
            // The owner counts knowing what is right, and may write it in the reason.
            row["accepted_reason"] = Value::Null;
            if by_owner {
                row["counted_cents"] = Value::Null;
                row["result"] = Value::Null;
            }
        }
    }
    let (waiting, amount): (i64, i64) = db.query_one(
        "SELECT COUNT(*), COALESCE(SUM(amount_cents), 0) FROM late_entries
         WHERE shop_id = $1 AND business_date = $2 AND answered_at IS NULL",
        params![shop, date],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut shown = json!({
        "has_waiting_expenses": waiting > 0,
        "shop_id": shop,
        "date": date,
        "status": day.status(),
        "tries_left": day.tries_left(),
        "counts": counts,
    });
    if session.is_owner() {
        shown["waiting_expenses"] = json!(waiting);
        shown["waiting_expenses_cents"] = json!(amount);
        shown["expected_cents"] = json!(day.expected);
        shown["methods"] = json!(by_method(db, shop, date)?);
    }
    Ok(shown)
}

/// Where the day's money came from and went, for each way of paying.
fn by_method(db: &Connection, shop: i64, date: &str) -> ApiResult<Vec<Value>> {
    Ok(db.query(
        "SELECT p.id, p.name, p.cash,
                COALESCE(SUM(m.amount_cents) FILTER (WHERE m.kind = 'receipt'), 0) AS received_cents,
                COALESCE(-SUM(m.amount_cents) FILTER (WHERE m.kind IN ('refund', 'payback')), 0) AS refunded_cents,
                COALESCE(-SUM(m.amount_cents) FILTER (WHERE m.kind = 'expense'), 0) AS expenses_cents,
                COALESCE(-SUM(m.amount_cents) FILTER (WHERE m.kind = 'supplier'), 0)
                    AS paid_to_suppliers_cents,
                COALESCE(SUM(m.amount_cents) FILTER (WHERE m.kind = 'supplier_refund'), 0)
                    AS received_from_suppliers_cents,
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

struct Place {
    shop: i64,
    name: String,
    /// What the drawer opens with now.
    opening: i64,
    date: String,
    gained: i64,
}

/// The newest 200 days on which something happened, each shop's counted for itself. Looks at the
/// last weeks first, and further back only until it has them, because a year has far more
/// vouchers than are needed.
fn newest_days(db: &Connection, shop: Option<i64>, from: &str, to: &str) -> ApiResult<Vec<Place>> {
    const MOST: usize = 200;
    let date = |text| clock::parse(text).ok_or_else(|| ApiError::invalid("invalid_date"));
    let (from, mut to) = (date(from)?, date(to)?);
    let mut found = Vec::new();
    let shops: i64 = match shop {
        Some(_) => 1,
        None => db.query_one("SELECT COUNT(*) FROM shops", (), |row| row.get(0))?,
    };
    // Enough if the shops open on most days.
    let mut weeks = MOST as i64 / 6 / shops.max(1) + 1;
    while from <= to && found.len() < MOST {
        let start = (to.checked_sub(Duration::weeks(weeks))).map_or(from, |day| day.max(from));
        found.extend(db.query(
            &format!(
                "SELECT s.id, s.name, s.opening_cash_cents, d.business_date, SUM(d.gained)::BIGINT
                 FROM shops s JOIN (
                     SELECT shop_id, business_date, 0 AS gained FROM day_totals
                     WHERE business_date BETWEEN $2 AND $3 AND (vouchers > 0 OR returns_cents > 0)
                     UNION ALL
                     SELECT m.shop_id, m.business_date,
                            COALESCE(SUM(m.amount_cents) FILTER (WHERE p.cash), 0)
                     FROM money_moves m JOIN payment_methods p ON p.id = m.method_id
                     WHERE m.business_date BETWEEN $2 AND $3
                         AND ($1::BIGINT IS NULL OR m.shop_id = $1)
                     GROUP BY m.shop_id, m.business_date
                     UNION ALL
                     SELECT shop_id, business_date, 0 FROM cash_counts
                     WHERE business_date BETWEEN $2 AND $3) d ON d.shop_id = s.id
                 WHERE $1::BIGINT IS NULL OR s.id = $1
                 GROUP BY s.id, d.business_date ORDER BY d.business_date DESC, s.id LIMIT {}",
                MOST - found.len()
            ),
            params![shop, clock::text(start), clock::text(to)],
            |row| {
                Ok(Place {
                    shop: row.get(0)?,
                    name: row.get(1)?,
                    opening: row.get(2)?,
                    date: row.get(3)?,
                    gained: row.get(4)?,
                })
            },
        )?);
        let Some(day) = start.previous_day() else {
            break;
        };
        to = day;
        weeks *= 4;
    }
    Ok(found)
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
        .list(move |db| {
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?;
            let to = checked_date(filter.to.as_deref(), today)?;
            let places = newest_days(db, filter.shop_id, &from, &to)?;
            let Some(oldest) = places.last().map(|place| &place.date) else {
                return Ok(Json(json!([])));
            };
            let mut counts: HashMap<(i64, String), Vec<Count>> = HashMap::new();
            for (day, count) in db.query(
                &format!(
                    "{COUNTS} WHERE business_date BETWEEN $2 AND $3
                         AND ($1::BIGINT IS NULL OR shop_id = $1) ORDER BY id"
                ),
                params![filter.shop_id, oldest, to],
                |row| Ok(((row.get(6)?, row.get(7)?), Count::read(row)?)),
            )? {
                counts.entry(day).or_default().push(count);
            }
            let mut rows = Vec::with_capacity(places.len());
            for place in places {
                let Place { shop, name, .. } = place;
                let key = (shop, place.date);
                let counts = counts.remove(&key).unwrap_or_default();
                let date = key.1;
                let day = Day::with(counts, Some(place.opening), place.gained, &date)?;
                let last = day.counts.last();
                rows.push(json!({
                    "shop_id": shop,
                    "shop": name,
                    "date": date,
                    "status": day.status(),
                    "expected_cents": day.expected,
                    "counted_cents": last.map(|count| count.counted),
                    "difference_cents": last.map(|count| count.counted - day.expected),
                }));
            }
            Ok(Json(json!(rows)))
        })
        .await
}
