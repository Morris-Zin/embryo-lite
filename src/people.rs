//! Everyone who works in the shops, whether or not they have an account, and when they came
//! and left.
//!
//! People move between shops from day to day. Their own shop is only where they usually are.
//! A day has one record per person, in the shop where they came in.

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::offset;

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::{self, Session};
use crate::clock;
use crate::db::{Connection, Row, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money;
use crate::parties::{optional, required};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::vouchers::{Edit, Replaced, parse, post_once, require_all};

/// Days that one question about attendance may cover.
const MOST_DAYS: i64 = 366;
/// Until this minute of the day, whoever leaves still ends the day before.
const NIGHT_ENDS: i64 = 6 * 60;
/// The newest photo of the person `p`.
const FACE: &str = "(SELECT l.photo_id FROM photo_links l
    WHERE l.kind = 'person' AND l.of_id = p.id AND l.removed_at IS NULL
    ORDER BY l.id DESC LIMIT 1)";
/// The characters of a card that somebody already carries. A shorter one could be guessed.
const CARD: std::ops::RangeInclusive<usize> = 16..=200;
/// Absences that can be written down at once.
const MOST_ABSENCES: usize = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Person {
    name: String,
    shop_id: i64,
    /// Left out for a new person: today.
    joined: Option<String>,
    monthly_pay_cents: Option<i64>,
    active: Option<bool>,
}

/// Everyone who works in any shop, because each of them can come to work in any other.
pub async fn list(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    app.db
        .read(move |db| {
            let sql = format!(
                "SELECT p.id, p.name, p.shop_id, s.name AS shop, p.joined, p.monthly_pay_cents,
                        p.badge_hash IS NOT NULL AS has_badge, p.active, p.version,
                        {FACE} AS photo
                 FROM people p JOIN shops s ON s.id = p.shop_id
                 ORDER BY p.active DESC, p.shop_id, p.name, p.id"
            );
            let mut people: Vec<Value> = db.query(&sql, (), object)?;
            if !session.is_owner() {
                for person in &mut people {
                    person
                        .as_object_mut()
                        .map(|it| it.remove("monthly_pay_cents"));
                }
            }
            Ok(Json(json!(people)))
        })
        .await
}

/// Who can be chosen as the salesperson of a sale: only names, for everybody who sells. Those who
/// usually work in this shop come first, because anybody can come to help in any other.
pub async fn salespeople(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::Sell)?;
    app.db
        .read(move |db| {
            let people: Vec<Value> = db.query(
                "SELECT p.id, p.name, s.name AS shop
                 FROM people p JOIN shops s ON s.id = p.shop_id WHERE p.active
                 ORDER BY p.shop_id IS DISTINCT FROM $1, p.name, p.id",
                [session.shop().ok()],
                object,
            )?;
            Ok(Json(json!(people)))
        })
        .await
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Person = parse(&body)?;
    post_once(
        &app,
        session,
        &headers,
        "person",
        body,
        move |db, session| {
            session.require_owner()?;
            let today = clock::text(clock::today());
            let id = db.insert(
                "INSERT INTO people (name, shop_id, joined, monthly_pay_cents, active)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
                params![
                    required(&input.name, "name_required")?,
                    input.shop_id,
                    checked_date(input.joined.as_deref(), today)?,
                    input
                        .monthly_pay_cents
                        .map(money::check_cents)
                        .transpose()?,
                    input.active.unwrap_or(true)
                ],
            )?;
            Did::new("person")
                .of(id)
                .called(Name::Person(id))
                .at(input.shop_id)
                .save(db, session)?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new: body }: Edit<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    require_all(
        &body,
        &["name", "shop_id", "joined", "monthly_pay_cents", "active"],
    )?;
    let input: Person = parse(&body)?;
    app.write_as(session, move |db, session| {
        let (Some(joined), Some(active)) = (&input.joined, input.active) else {
            return Err(ApiError::invalid("invalid_request"));
        };
        let replaced = Replaced::lock(db, "people", id, seen)?;
        db.execute(
            "UPDATE people SET name = $2, shop_id = $3, joined = $4, monthly_pay_cents = $5,
                               active = $6
             WHERE id = $1",
            params![
                id,
                required(&input.name, "name_required")?,
                input.shop_id,
                checked_date(Some(joined), String::new())?,
                input
                    .monthly_pay_cents
                    .map(money::check_cents)
                    .transpose()?,
                active
            ],
        )?;
        let did = Did::new("person_change")
            .called(Name::Person(id))
            .at(input.shop_id);
        replaced.finish(db, session, did)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// Gives someone a new badge. The old one stops working, and only this answer ever tells
/// what the new one says.
pub async fn new_badge(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    let badge = auth::new_token()?;
    let hash = auth::badge_hash(&badge);
    app.write_as(session, move |db, session| {
        session.require(Right::ManagePeople)?;
        let changed = db.execute(
            "UPDATE people SET badge_hash = $2
             WHERE id = $1 AND active AND ($3::BIGINT IS NULL OR shop_id = $3)",
            params![id, hash, only_shop(session)?],
        )?;
        if changed == 0 {
            return Err(ApiError::not_found());
        }
        Did::new("badge")
            .of(id)
            .at_shop_of("people", id)
            .called(Name::Person(id))
            .save(db, session)
    })
    .await?;
    Ok(Json(json!({ "badge": badge })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Card {
    /// What its code says.
    card: String,
}

/// Lets a card that somebody already carries be their badge, so that no new one is printed.
/// The badge before it stops working.
pub async fn use_card(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Card>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    let card = input.card.trim();
    if !CARD.contains(&card.chars().count()) {
        return Err(ApiError::invalid("invalid_card"));
    }
    let hash = auth::badge_hash(card);
    app.write_as(session, move |db, session| {
        session.require(Right::ManagePeople)?;
        let taken: Option<i64> = db.query_opt(
            "SELECT id FROM people WHERE badge_hash = $1 AND id <> $2 AND active",
            params![hash, id],
            |row| row.get(0),
        )?;
        if taken.is_some() {
            return Err(ApiError::conflict("card_in_use"));
        }
        let sql = "UPDATE people SET badge_hash = NULL WHERE badge_hash = $1 AND NOT active";
        db.execute(sql, [&hash])?;
        let changed: crate::db::Result<Option<bool>> = db.query_opt(
            "UPDATE people SET badge_hash = $2
             WHERE id = $1 AND active AND ($3::BIGINT IS NULL OR shop_id = $3)
             RETURNING new.badge_hash IS DISTINCT FROM old.badge_hash",
            params![id, hash, only_shop(session)?],
            |row| row.get(0),
        );
        // Somebody else was given it at the same moment.
        if changed
            .as_ref()
            .is_err_and(|error| error.repeated_field().is_some())
        {
            return Err(ApiError::conflict("card_in_use"));
        }
        match changed?.ok_or_else(ApiError::not_found)? {
            false => activity::nothing_new(db),
            true => Did::new("badge")
                .of(id)
                .at_shop_of("people", id)
                .called(Name::Person(id))
                .with("own_card", true)
                .save(db, session)?,
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// The shop a manager is limited to. The owner is not.
pub fn only_shop(session: &Session) -> ApiResult<Option<i64>> {
    match session.is_owner() {
        true => Ok(None),
        false => session.shop().map(Some),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hours {
    /// Such as `08:00`. Both empty: anyone can leave whenever they like.
    start: Option<String>,
    end: Option<String>,
}

/// A time of day such as `08:00`, in minutes.
pub fn minute(text: &str) -> ApiResult<i64> {
    let wrong = || ApiError::invalid("invalid_time");
    let (hours, minutes) = text.split_once(':').ok_or_else(wrong)?;
    let part = |digits: &str, most: i64| {
        let plain = digits.len() == 2 && digits.bytes().all(|digit| digit.is_ascii_digit());
        match digits.parse::<i64>() {
            Ok(value) if plain && value <= most => Ok(value),
            _ => Err(wrong()),
        }
    };
    Ok(part(hours, 23)? * 60 + part(minutes, 59)?)
}

fn clock_time(minute: i64) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

pub async fn hours(
    State(app): State<App>,
    session: Session,
    Path(shop): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(Some(shop))?;
            let found = working_hours(db, shop)?;
            let (start, end) = found.unzip();
            Ok(Json(json!({
                "start": start.map(clock_time),
                "end": end.map(clock_time),
            })))
        })
        .await
}

pub async fn set_hours(
    State(app): State<App>,
    session: Session,
    Path(shop): Path<i64>,
    Json(input): Json<Hours>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let hours = match (&input.start, &input.end) {
        (None, None) => None,
        (Some(start), Some(end)) => Some((minute(start)?, minute(end)?)),
        _ => return Err(ApiError::invalid("invalid_time")),
    };
    if hours.is_some_and(|(start, end)| start >= end) {
        return Err(ApiError::invalid("invalid_time"));
    }
    app.write_as(session, move |db, session| {
        let before = working_hours(db, shop)?;
        match hours {
            None => db.execute("DELETE FROM work_hours WHERE shop_id = $1", [shop])?,
            Some((start, end)) => db.execute(
                "INSERT INTO work_hours (shop_id, start_minute, end_minute) VALUES ($1, $2, $3)
                 ON CONFLICT (shop_id) DO UPDATE SET start_minute = excluded.start_minute,
                                                     end_minute = excluded.end_minute",
                [shop, start, end],
            )?,
        };
        if before == hours {
            activity::nothing_new(db);
        } else {
            Did::new("working_hours")
                .of(shop)
                .at(shop)
                .with("start", input.start.clone())
                .with("end", input.end.clone())
                .save(db, session)?;
        }
        Ok(Json(json!({ "id": shop })))
    })
    .await
}

fn working_hours(db: &Connection, shop: i64) -> ApiResult<Option<(i64, i64)>> {
    Ok(db.query_opt(
        "SELECT start_minute, end_minute FROM work_hours WHERE shop_id = $1",
        [shop],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// The shops' time of day of a moment, in minutes.
fn minute_of_day(at: i64) -> ApiResult<i64> {
    let at = OffsetDateTime::from_unix_timestamp(at)
        .map_err(|_| ApiError::invalid("invalid_time"))?
        .to_offset(offset!(+6:30));
    Ok(i64::from(at.hour()) * 60 + i64::from(at.minute()))
}

pub fn day_of(at: i64) -> ApiResult<String> {
    OffsetDateTime::from_unix_timestamp(at)
        .map(|at| clock::text(at.to_offset(offset!(+6:30)).date()))
        .map_err(|_| ApiError::invalid("invalid_time"))
}

/// Whether the work of this day can end at that moment, which may be in the night after it.
pub fn ends(date: &str, at: i64) -> ApiResult<bool> {
    Ok(day_of(at)? == date || day_of(at.saturating_sub(NIGHT_ENDS * 60))? == date)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Come,
    Leave,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scan {
    action: Action,
    /// What the scanned badge says.
    badge: Option<String>,
    /// Instead of a badge, for someone who forgot it.
    person_id: Option<i64>,
}

/// One person's day.
pub struct Record {
    pub id: i64,
    pub shop: i64,
    pub came: Option<i64>,
    pub left: Option<i64>,
    pub asked: Option<i64>,
}

/// Keeps the day as it is until this is saved, so that a manager's answer cannot come between.
pub fn record(db: &Connection, person: i64, date: &str) -> ApiResult<Option<Record>> {
    Ok(db.query_opt(
        "SELECT id, shop_id, came_at, left_at, asked_at FROM attendance
         WHERE person_id = $1 AND business_date = $2 FOR NO KEY UPDATE",
        params![person, date],
        |row| {
            Ok(Record {
                id: row.get(0)?,
                shop: row.get(1)?,
                came: row.get(2)?,
                left: row.get(3)?,
                asked: row.get(4)?,
            })
        },
    )?)
}

fn yesterday() -> String {
    clock::window_start(2)
}

/// Writes down what happened, so that a day's record can always be explained.
pub fn tell(
    db: &Connection,
    session: &Session,
    record: i64,
    kind: &str,
    at: Option<i64>,
    shop: i64,
    note: &str,
) -> ApiResult<i64> {
    Ok(db.insert(
        "INSERT INTO attendance_events (attendance_id, kind, at, shop_id, note, user_id, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
        params![record, kind, at, shop, note, session.user_id, clock::now()],
    )?)
}

/// Who a badge belongs to, or whom a manager names without one. The person stays locked, so
/// that two scans at once wait for each other.
pub fn scanned(
    db: &Connection,
    session: &Session,
    badge_hash: Option<&str>,
    person: Option<i64>,
) -> ApiResult<(i64, String)> {
    let read = |row: &Row| Ok((row.get(0)?, row.get(1)?));
    let known = match (badge_hash, person) {
        (Some(badge), None) => db.query_opt(
            "SELECT id, name FROM people WHERE badge_hash = $1 AND active FOR NO KEY UPDATE",
            [badge],
            read,
        )?,
        (None, Some(id)) => {
            session.require(Right::ManagePeople)?;
            db.query_opt(
                "SELECT id, name FROM people WHERE id = $1 AND active FOR NO KEY UPDATE",
                [id],
                read,
            )?
        }
        _ => return Err(ApiError::invalid("invalid_request")),
    };
    known.ok_or_else(|| ApiError::invalid("unknown_badge"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shown {
    badge: Option<String>,
    person_id: Option<i64>,
}

/// Reading the same badge again just after arrival must not start a departure.
/// Include both ends of the interval and use the server clock in either shop.
fn check_departure(came: Option<i64>, now: i64) -> ApiResult<()> {
    if came.is_some_and(|at| (now - 10..=now).contains(&at)) {
        return Err(ApiError::conflict("too_soon"));
    }
    Ok(())
}

/// Whose badge this is and what they can do now, before anything is written down.
pub async fn look(
    State(app): State<App>,
    session: Session,
    Json(input): Json<Shown>,
) -> ApiResult<Json<Value>> {
    session.require(Right::RecordAttendance)?;
    let badge = match (&input.badge, input.person_id) {
        (Some(badge), None) => Some(auth::badge_hash(badge)),
        (None, Some(_)) => {
            session.require(Right::ManagePeople)?;
            None
        }
        _ => return Err(ApiError::invalid("invalid_request")),
    };
    app.db
        .read(move |db| {
            let here = session.shop()?;
            let sql = format!(
                "SELECT p.id, p.name, {FACE} FROM people p
                 WHERE p.active AND (p.badge_hash = $1 OR p.id = $2)"
            );
            let (person, name, photo): (i64, String, Option<i64>) = db
                .query_opt(&sql, params![badge, input.person_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .ok_or_else(|| ApiError::invalid("unknown_badge"))?;
            let now = clock::now();
            let minute = minute_of_day(now)?;
            let day = |date: &str| {
                db.query_opt(
                    "SELECT s.name, a.came_at, a.left_at, a.asked_at
                     FROM attendance a JOIN shops s ON s.id = a.shop_id
                     WHERE a.person_id = $1 AND a.business_date = $2",
                    params![person, date],
                    |row| {
                        let day: (String, Option<i64>, Option<i64>, Option<i64>) =
                            (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
                        Ok(day)
                    },
                )
            };
            // Work that went on after midnight can still be ended.
            let mut found = day(&clock::text(clock::today()))?;
            if found.is_none() && minute < NIGHT_ENDS {
                found = day(&yesterday())?
                    .filter(|(_, came, left, _)| came.is_some() && left.is_none());
            }
            let (shop, came, left, asked) = match found {
                Some((shop, came, left, asked)) => (Some(shop), came, left, asked),
                None => (None, None, None, None),
            };
            if left.is_none() {
                check_departure(came, now)?;
            }
            let status = match (&shop, came, left, asked) {
                (None, ..) => "none",
                (_, None, ..) => "absent",
                (_, _, Some(_), _) => "left",
                (.., Some(_)) => "asked",
                _ => "here",
            };
            // They came while the server was away, and no manager has agreed yet.
            let late: Option<i64> = match came {
                Some(_) => None,
                None => db.query_one(
                    "SELECT MAX(at) FROM late_scans
                     WHERE person_id = $1 AND NOT leaving AND accepted IS NULL AND at >= $2",
                    params![person, now - minute * 60 - now % 60],
                    |row| row.get(0),
                )?,
            };
            let hours = working_hours(db, here)?;
            Ok(Json(json!({
                "late_came": late,
                "person": { "id": person, "name": name, "photo": photo },
                "status": status, "shop": shop, "came_at": came, "left_at": left,
                "asked_at": asked, "now": now,
                "has_to_ask": hours.is_some_and(|(start, end)| (start..end).contains(&minute)),
            })))
        })
        .await
}

/// Somebody comes to work or leaves. Whoever leaves during the shop's working hours asks
/// first, and has left at the time they asked once a manager agrees.
pub async fn scan(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Scan = parse(&body)?;
    let badge = input.badge.as_deref().map(auth::badge_hash);
    post_once(
        &app,
        session,
        &headers,
        "attendance",
        body,
        move |db, session| {
            session.require(Right::RecordAttendance)?;
            let shop = session.shop()?;
            let (person, name) = scanned(db, session, badge.as_deref(), input.person_id)?;
            // The day is read once the person is locked, because midnight can pass meanwhile.
            let now = clock::now();
            let date = clock::text(clock::today());
            let today = record(db, person, &date)?;
            let (status, event) = match input.action {
                Action::Come => come(db, session, (person, shop), &date, now, today)?,
                Action::Leave => {
                    let day = match today {
                        None if minute_of_day(now)? < NIGHT_ENDS => {
                            record(db, person, &yesterday())?
                        }
                        today => today,
                    };
                    leave(db, session, shop, now, day)?
                }
            };
            match event {
                None => activity::nothing_new(db),
                Some(_) => Did::new("attendance")
                    .of(person)
                    .numbered(&name)
                    .with("status", status)
                    .save(db, session)?,
            }
            let mut answer = json!({ "status": status, "at": now, "event_id": event,
                                     "person": { "id": person, "name": name } });
            if event.is_none() {
                // Nothing was saved, so a phone has nothing to keep until it is copied.
                answer["known"] = json!(true);
            }
            Ok(answer)
        },
    )
    .await
}

fn come(
    db: &Connection,
    session: &Session,
    (person, shop): (i64, i64),
    date: &str,
    now: i64,
    today: Option<Record>,
) -> ApiResult<(&'static str, Option<i64>)> {
    if let Some(today) = &today {
        if today.left.is_some() {
            return Err(ApiError::conflict("already_left"));
        }
        if today.came.is_some() {
            return Ok(("already_here", None));
        }
    }
    // Someone who was written down as absent and comes after all is not absent.
    let id = db.insert(
        "INSERT INTO attendance (person_id, business_date, shop_id, came_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (person_id, business_date)
             DO UPDATE SET shop_id = excluded.shop_id, came_at = excluded.came_at
         RETURNING id",
        params![person, date, shop, now],
    )?;
    let event = tell(db, session, id, "came", Some(now), shop, "")?;
    Ok(("came", Some(event)))
}

fn leave(
    db: &Connection,
    session: &Session,
    shop: i64,
    now: i64,
    today: Option<Record>,
) -> ApiResult<(&'static str, Option<i64>)> {
    let Some(today) = today.filter(|today| today.came.is_some()) else {
        return Err(ApiError::conflict("not_here"));
    };
    if today.left.is_some() {
        return Err(ApiError::conflict("already_left"));
    }
    check_departure(today.came, now)?;
    let minute = minute_of_day(now)?;
    let working =
        working_hours(db, shop)?.is_some_and(|(start, end)| (start..end).contains(&minute));
    if working && today.asked.is_some() {
        return Ok(("asked", None));
    }
    // Whoever asked and then stayed until the end needs no answer any more.
    let (left, asked, status) = match working {
        true => (None, Some(now), "asked"),
        false => (Some(now), None, "left"),
    };
    db.execute(
        "UPDATE attendance SET left_at = $2, asked_at = $3 WHERE id = $1",
        params![today.id, left, asked],
    )?;
    let event = tell(db, session, today.id, status, Some(now), shop, "")?;
    Ok((status, Some(event)))
}

/// Those who asked to leave early and wait for an answer.
pub async fn waiting(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    app.db
        .read(move |db| {
            let shop = only_shop(&session)?;
            let rows: Vec<Value> = db.query(
                "SELECT a.id, a.business_date AS date, a.person_id, p.name, a.shop_id,
                        s.name AS shop, a.came_at, a.asked_at
                 FROM attendance a JOIN people p ON p.id = a.person_id
                 JOIN shops s ON s.id = a.shop_id
                 WHERE a.asked_at IS NOT NULL AND ($1::BIGINT IS NULL OR a.shop_id = $1)
                 ORDER BY a.asked_at, a.id LIMIT 500",
                params![shop],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    allow: bool,
    #[serde(default)]
    note: String,
}

pub async fn answer(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Answer>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::ManagePeople)?;
        let note = optional(Some(&input.note), 500)?.unwrap_or_default();
        lock::row(db, "attendance", id)?;
        let (shop, asked, person): (i64, Option<i64>, i64) = db
            .query_opt(
                "SELECT shop_id, asked_at, person_id FROM attendance WHERE id = $1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?
            .ok_or_else(ApiError::not_found)?;
        session.readable_shop(Some(shop))?;
        let Some(asked) = asked else {
            return Err(ApiError::conflict("already_answered"));
        };
        let left = input.allow.then_some(asked);
        db.execute(
            "UPDATE attendance SET left_at = $2, asked_at = NULL WHERE id = $1",
            params![id, left],
        )?;
        let kind = if input.allow { "allowed" } else { "refused" };
        tell(db, session, id, kind, Some(asked), shop, &note)?;
        Did::new("attendance_answer")
            .of(id)
            .at(shop)
            .called(Name::Person(person))
            .with("answer", kind)
            .with("note", note)
            .save(db, session)?;
        Ok(Json(json!({ "id": id, "left_at": left })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Correction {
    person_id: i64,
    date: String,
    shop_id: i64,
    /// Both empty: absent.
    came_at: Option<i64>,
    left_at: Option<i64>,
    reason: String,
}

/// Sets one person's day to what it should have been.
pub async fn correct(
    State(app): State<App>,
    session: Session,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_all(&body, &["came_at", "left_at"])?;
    let input: Correction = parse(&body)?;
    app.write_as(session, move |db, session| {
        session.require(Right::ManagePeople)?;
        let mut shop = session.readable_shop(Some(input.shop_id))?;
        let reason = required(&input.reason, "reason_required")?;
        lock::row(db, "people", input.person_id)?;
        let date = workday(db, input.person_id, &input.date)?;
        let now = clock::now();
        let came = input.came_at.map(day_of).transpose()?;
        let left = input.left_at.map(|at| ends(&date, at)).transpose()?;
        if came.is_some_and(|day| day != date)
            || left == Some(false)
            || input.came_at.max(input.left_at) > Some(now)
        {
            return Err(ApiError::invalid("invalid_time"));
        }
        if input.left_at.is_some() && input.left_at < input.came_at.or(Some(i64::MAX)) {
            return Err(ApiError::invalid("invalid_time"));
        }
        let before = record(db, input.person_id, &date)?;
        if let Some(before) = &before {
            // Another shop's day is for that shop's manager or the owner.
            session.readable_shop(Some(before.shop))?;
        }
        if input.came_at.is_none() {
            // Someone who did not come was missed where they usually work.
            shop = usual_shop(db, input.person_id)?;
            session.readable_shop(Some(shop))?;
        }
        let asked_for = (shop, input.came_at, input.left_at, None);
        if let Some(before) = before
            && (before.shop, before.came, before.left, before.asked) == asked_for
        {
            // Sent again after its answer got lost. It was corrected once.
            activity::nothing_new(db);
            return Ok(Json(json!({ "id": before.id })));
        }
        let id = db.insert(
            "INSERT INTO attendance (person_id, business_date, shop_id, came_at, left_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (person_id, business_date)
                 DO UPDATE SET shop_id = excluded.shop_id, came_at = excluded.came_at,
                               left_at = excluded.left_at, asked_at = NULL
             RETURNING id",
            params![input.person_id, date, shop, input.came_at, input.left_at],
        )?;
        for (kind, at) in [
            ("corrected_came", input.came_at),
            ("corrected_left", input.left_at),
        ] {
            tell(db, session, id, kind, at, shop, &reason)?;
        }
        Did::new("attendance_correction")
            .of(id)
            .at(shop)
            .called(Name::Person(input.person_id))
            .with("date", date)
            .with("reason", reason)
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

fn usual_shop(db: &Connection, person: i64) -> ApiResult<i64> {
    let sql = "SELECT shop_id FROM people WHERE id = $1";
    db.query_opt(sql, [person], |row| row.get(0))?
        .ok_or_else(|| ApiError::invalid("unknown_reference"))
}

/// A day on which this person already worked here and that has come.
fn workday(db: &Connection, person: i64, date: &str) -> ApiResult<String> {
    let joined: String = db
        .query_opt("SELECT joined FROM people WHERE id = $1", [person], |row| {
            row.get(0)
        })?
        .ok_or_else(|| ApiError::invalid("unknown_reference"))?;
    let date = checked_date(Some(date), String::new())?;
    if date < joined || date > clock::text(clock::today()) {
        return Err(ApiError::invalid("invalid_date"));
    }
    Ok(date)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Absence {
    person_id: i64,
    dates: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Absences {
    absences: Vec<Absence>,
}

/// Writes down who did not come. A day that already has a record keeps it.
pub async fn add_absences(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let mut input: Absences = parse(&body)?;
    if input
        .absences
        .iter()
        .map(|one| one.dates.len())
        .sum::<usize>()
        > MOST_ABSENCES
    {
        return Err(ApiError::invalid("too_many"));
    }
    // Two such requests then lock the same people in the same order.
    input.absences.sort_by_key(|one| one.person_id);
    post_once(
        &app,
        session,
        &headers,
        "absences",
        body,
        move |db, session| {
            session.require(Right::ManagePeople)?;
            let mut added = 0;
            for one in &input.absences {
                lock::row(db, "people", one.person_id)?;
                let shop: i64 = db
                    .query_opt(
                        "SELECT shop_id FROM people WHERE id = $1 AND active",
                        [one.person_id],
                        |row| row.get(0),
                    )?
                    .ok_or_else(|| ApiError::invalid("unknown_reference"))?;
                session.readable_shop(Some(shop))?;
                for date in &one.dates {
                    let date = workday(db, one.person_id, date)?;
                    let new: Option<i64> = db.query_opt(
                        "INSERT INTO attendance (person_id, business_date, shop_id)
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING RETURNING id",
                        params![one.person_id, date, shop],
                        |row| row.get(0),
                    )?;
                    if let Some(id) = new {
                        tell(db, session, id, "absent", None, shop, "")?;
                        added += 1;
                    }
                }
            }
            match added {
                0 => activity::nothing_new(db),
                _ => Did::new("absences").with("days", added).save(db, session)?,
            }
            Ok(json!({ "added": added }))
        },
    )
    .await
}

#[derive(Deserialize)]
pub struct When {
    pub shop_id: Option<i64>,
    date: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

impl When {
    /// The days from `from` to `to`, by default this month so far.
    pub fn range(&self) -> ApiResult<(String, String)> {
        let today = clock::today();
        let to = checked_date(self.to.as_deref(), clock::text(today))?;
        let from = checked_date(self.from.as_deref(), format!("{}-01", &to[..7]))?;
        let days = match (clock::parse(&from), clock::parse(&to)) {
            (Some(from), Some(to)) => (to - from).whole_days(),
            _ => -1,
        };
        if !(0..MOST_DAYS).contains(&days) {
            return Err(ApiError::invalid("invalid_date"));
        }
        Ok((from, to))
    }
}

/// Who was where on one day, with the photos that were taken at the door.
pub async fn day(
    State(app): State<App>,
    session: Session,
    Query(when): Query<When>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(when.shop_id)?;
            let date = checked_date(when.date.as_deref(), clock::text(clock::today()))?;
            Ok(Json(who_was_where(db, shop, date, true)?))
        })
        .await
}

/// Who is where today, for the screen at the door that everyone looks at. Photos that were
/// taken there are not for everyone.
pub async fn today(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::RecordAttendance)?;
    app.db
        .read(move |db| {
            Ok(Json(who_was_where(
                db,
                session.shop()?,
                clock::text(clock::today()),
                false,
            )?))
        })
        .await
}

/// Everyone with a record in this shop, and everyone who usually works here and has no record
/// anywhere.
fn who_was_where(db: &Connection, shop: i64, date: String, door_photos: bool) -> ApiResult<Value> {
    // Only the manager's view needs to search events for photos. Keep both
    // fields out of the public roster even when this caller is a manager.
    let photos = if door_photos {
        format!(
            ", {} AS came_photo, {} AS left_photo",
            at_the_door("'came', 'late_came'"),
            at_the_door("'left', 'asked', 'late_left'")
        )
    } else {
        String::new()
    };
    let sql = format!(
        "SELECT p.id AS person_id, p.name, p.shop_id AS usual_shop_id, a.id, a.shop_id,
                CASE WHEN a.id IS NULL THEN 'none' WHEN a.came_at IS NULL THEN 'absent'
                     WHEN a.left_at IS NOT NULL THEN 'left'
                     WHEN a.asked_at IS NOT NULL THEN 'asked' ELSE 'here' END AS status,
                a.came_at, a.left_at, a.asked_at, {FACE} AS photo{photos}
         FROM people p
         LEFT JOIN attendance a ON a.person_id = p.id AND a.business_date = $2
         WHERE a.shop_id = $1
            OR (a.id IS NULL AND p.shop_id = $1 AND p.active AND p.joined <= $2)
         ORDER BY a.came_at NULLS LAST, p.name, p.id"
    );
    let people: Vec<Value> = db.query(&sql, params![shop, date], object)?;
    let (start, end) = working_hours(db, shop)?.unzip();
    Ok(json!({
        "date": date, "shop_id": shop, "people": people,
        "start": start.map(clock_time), "end": end.map(clock_time),
    }))
}

/// The newest photo that was taken when `a` came or left.
fn at_the_door(kinds: &str) -> String {
    format!(
        "(SELECT l.photo_id FROM attendance_events e
             JOIN photo_links l ON l.kind = 'attendance' AND l.of_id = e.id
             WHERE e.attendance_id = a.id AND e.kind IN ({kinds}) AND l.removed_at IS NULL
             ORDER BY e.id DESC, l.id DESC LIMIT 1)"
    )
}

/// Every day of everyone who usually works in a shop, for a month on one page. `open` tells on
/// which days anybody came to that shop, because nobody is absent when it is closed.
pub async fn days(
    State(app): State<App>,
    session: Session,
    Query(when): Query<When>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    let (from, to) = when.range()?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(when.shop_id)?;
            let mut people: Vec<Value> = db.query(
                "SELECT p.id AS person_id, p.name, p.joined, p.active FROM people p
                 WHERE p.shop_id = $1 AND (p.active OR EXISTS (SELECT 1 FROM attendance a
                     WHERE a.person_id = p.id AND a.business_date BETWEEN $2 AND $3))
                 ORDER BY p.name, p.id",
                params![shop, from, to],
                object,
            )?;
            let days: Vec<Value> = db.query(
                "SELECT a.person_id, a.business_date AS date, a.shop_id, a.came_at, a.left_at,
                        a.asked_at
                 FROM attendance a JOIN people p ON p.id = a.person_id
                 WHERE p.shop_id = $1 AND a.business_date BETWEEN $2 AND $3
                 ORDER BY a.person_id, a.business_date",
                params![shop, from, to],
                object,
            )?;
            let mut of: HashMap<i64, Vec<Value>> = HashMap::new();
            for mut day in days {
                let person = day.as_object_mut().and_then(|day| day.remove("person_id"));
                if let Some(person) = person.and_then(|person| person.as_i64()) {
                    of.entry(person).or_default().push(day);
                }
            }
            for person in &mut people {
                let days = person["person_id"].as_i64().and_then(|id| of.remove(&id));
                person["days"] = json!(days.unwrap_or_default());
            }
            let open: Vec<String> = db.query(
                "SELECT DISTINCT business_date FROM attendance
                 WHERE shop_id = $1 AND business_date BETWEEN $2 AND $3 AND came_at IS NOT NULL
                 ORDER BY business_date",
                params![shop, from, to],
                |row| row.get(0),
            )?;
            Ok(Json(json!({
                "from": from, "to": to, "shop_id": shop, "people": people, "open": open,
            })))
        })
        .await
}

/// Every record of one person, with what happened on each day. A manager sees the days of
/// their shop, and all days of whoever usually works there.
pub async fn of_person(
    State(app): State<App>,
    session: Session,
    Path(person): Path<i64>,
    Query(when): Query<When>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    let (from, to) = when.range()?;
    app.db
        .read(move |db| {
            let mut days: Vec<Value> = db.query(
                "SELECT a.id, a.business_date AS date, a.shop_id, s.name AS shop,
                        a.came_at IS NULL AS absent, a.came_at, a.left_at, a.asked_at
                 FROM attendance a JOIN shops s ON s.id = a.shop_id
                 JOIN people p ON p.id = a.person_id
                 WHERE a.person_id = $1 AND a.business_date BETWEEN $2 AND $3
                   AND ($4::BIGINT IS NULL OR $4 IN (a.shop_id, p.shop_id))
                 ORDER BY a.business_date DESC",
                params![person, from, to, only_shop(&session)?],
                object,
            )?;
            let mut events: Vec<Value> = db.query(
                "SELECT e.attendance_id, e.kind, e.at, s.name AS shop, e.note,
                        u.username AS entered_by, e.created_at,
                        (SELECT l.photo_id FROM photo_links l WHERE l.kind = 'attendance'
                             AND l.of_id = e.id AND l.removed_at IS NULL
                             ORDER BY l.id DESC LIMIT 1) AS photo
                 FROM attendance_events e JOIN attendance a ON a.id = e.attendance_id
                 JOIN shops s ON s.id = e.shop_id JOIN users u ON u.id = e.user_id
                 WHERE a.person_id = $1 AND a.business_date BETWEEN $2 AND $3
                 ORDER BY e.id",
                params![person, from, to],
                object,
            )?;
            for day in &mut days {
                let (these, others) = events
                    .into_iter()
                    .partition(|event| event["attendance_id"] == day["id"]);
                events = others;
                let mut these: Vec<Value> = these;
                for event in &mut these {
                    event.as_object_mut().map(|it| it.remove("attendance_id"));
                }
                day["events"] = json!(these);
            }
            Ok(Json(json!(days)))
        })
        .await
}

/// How many days each person came or was absent, for paying them.
pub async fn summary(
    State(app): State<App>,
    session: Session,
    Query(when): Query<When>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    let (from, to) = when.range()?;
    app.db
        .read(move |db| {
            // The owner sees everyone unless a shop is named.
            let shop = match (session.is_owner(), when.shop_id) {
                (true, None) => None,
                (_, shop) => Some(session.readable_shop(shop)?),
            };
            let rows: Vec<Value> = db.query(
                "SELECT p.id AS person_id, p.name, p.shop_id,
                        COUNT(a.came_at) AS present,
                        COUNT(a.id) FILTER (WHERE a.came_at IS NULL) AS absent,
                        COUNT(a.came_at) FILTER (WHERE a.left_at IS NULL
                            AND a.business_date < $4) AS never_left,
                        COALESCE(SUM(a.left_at - a.came_at), 0)::BIGINT / 60 AS minutes
                 FROM people p
                 LEFT JOIN attendance a ON a.person_id = p.id AND a.business_date BETWEEN $1 AND $2
                 WHERE ($3::BIGINT IS NULL OR p.shop_id = $3) AND (p.active OR a.id IS NOT NULL)
                 GROUP BY p.id ORDER BY p.shop_id, p.name, p.id",
                params![from, to, shop, clock::text(clock::today())],
                object,
            )?;
            Ok(Json(json!({ "from": from, "to": to, "people": rows })))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_departure_delay_includes_both_ends() {
        for at in [90, 91, 100] {
            assert_eq!(
                super::check_departure(Some(at), 100).unwrap_err().code,
                "too_soon"
            );
        }
        for at in [89, 101] {
            super::check_departure(Some(at), 100).unwrap();
        }
    }

    #[test]
    fn times_of_day_are_read_strictly() {
        assert_eq!(minute("00:00").unwrap(), 0);
        assert_eq!(minute("23:59").unwrap(), 1439);
        assert_eq!(clock_time(minute("07:30").unwrap()), "07:30");
        for wrong in ["24:00", "7:30", "07:60", "0730", "+7:30", "", "07:30:00"] {
            assert!(minute(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_time_of_day_is_the_shops_own() {
        // 1970-01-01 00:00 UTC is 06:30 in the shops.
        assert_eq!(minute_of_day(0).unwrap(), 390);
        assert_eq!(minute_of_day(17 * 3600 + 30 * 60).unwrap(), 0);
    }
}
