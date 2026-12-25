//! Badges that were scanned while the server could not be reached.
//!
//! The shop's computer kept them with its own time and sends them later. Nobody can check that
//! time any more, so a manager agrees to each one before it becomes part of a day.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name};
use crate::auth::{self, Session};
use crate::clock;
use crate::db::{lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::people::{Action, Record, day_of, only_shop, record, scanned, tell};
use crate::photos::{self, Kind};
use crate::rights::Right;
use crate::vouchers::{parse, post_once};

/// Whatever is older than this, a manager enters by hand.
const OLDEST: i64 = 7 * 24 * 60 * 60;
/// How far a shop's clock may be ahead.
const AHEAD: i64 = 5 * 60;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Late {
    action: Action,
    badge: String,
    /// When it was scanned, by the clock of the computer.
    at: i64,
    /// The computer had compared its clock with the server's, and it did not move since.
    clock_sure: bool,
}

pub async fn add(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Late = parse(&body)?;
    let badge = auth::badge_hash(&input.badge);
    post_once(
        &app,
        session,
        &headers,
        "late_scan",
        body,
        move |db, session| {
            session.require(Right::RecordAttendance)?;
            let shop = session.shop()?;
            let now = clock::now();
            if !(now - OLDEST..=now + AHEAD).contains(&input.at) {
                return Err(ApiError::invalid("invalid_time"));
            }
            let (person, name) = scanned(db, session, Some(&badge), None)?;
            let id = db.insert(
                "INSERT INTO late_scans (person_id, shop_id, leaving, at, clock_sure, user_id,
                                         created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
                params![
                    person,
                    shop,
                    matches!(input.action, Action::Leave),
                    input.at.min(now),
                    input.clock_sure,
                    session.user_id,
                    now
                ],
            )?;
            Did::new("late_scan")
                .of(id)
                .numbered(&name)
                .with("scanned_at", input.at.min(now))
                .save(db, session)?;
            Ok(json!({ "id": id, "person": { "id": person, "name": name } }))
        },
    )
    .await
}

/// Those that nobody has answered, the oldest first.
pub async fn list(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT t.id, t.person_id, p.name, t.shop_id, s.name AS shop, t.leaving, t.at,
                        t.clock_sure, t.created_at, u.username AS entered_by,
                        (SELECT l.photo_id FROM photo_links l WHERE l.kind = 'late_scan'
                             AND l.of_id = t.id AND l.removed_at IS NULL
                             ORDER BY l.id DESC LIMIT 1) AS photo
                 FROM late_scans t JOIN people p ON p.id = t.person_id
                 JOIN shops s ON s.id = t.shop_id JOIN users u ON u.id = t.user_id
                 WHERE t.accepted IS NULL AND ($1::BIGINT IS NULL OR t.shop_id = $1)
                 ORDER BY t.at, t.id LIMIT 500",
                params![only_shop(&session)?],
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
}

/// Writes a late scan into its day, or leaves it out. Agreeing that somebody left also allows
/// that it was early.
pub async fn answer(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Answer>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::ManagePeople)?;
        // Who it is about never changes, and people are locked before anything of theirs.
        let person: i64 = db
            .query_opt(
                "SELECT person_id FROM late_scans WHERE id = $1",
                [id],
                |row| row.get(0),
            )?
            .ok_or_else(ApiError::not_found)?;
        lock::row(db, "people", person)?;
        let (shop, leaving, at, answered): (i64, bool, i64, bool) = db.query_one(
            "SELECT shop_id, leaving, at, accepted IS NOT NULL FROM late_scans
             WHERE id = $1 FOR UPDATE",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        session.readable_shop(Some(shop))?;
        if answered {
            return Err(ApiError::conflict("already_answered"));
        }
        let mut event = None;
        if input.allow {
            let written = match leaving {
                false => came(db, session, (person, shop), at)?,
                true => left(db, session, (person, shop), at)?,
            };
            photos::moved(db, (Kind::LateScan, id), (Kind::Attendance, written))?;
            event = Some(written);
        }
        db.execute(
            "UPDATE late_scans SET accepted = $2, answered_by = $3, answered_at = $4,
                                   event_id = $5
             WHERE id = $1",
            params![id, input.allow, session.user_id, clock::now(), event],
        )?;
        Did::new("late_scan_answer")
            .of(id)
            .at(shop)
            .called(Name::Person(person))
            .with("answer", if input.allow { "allowed" } else { "refused" })
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

fn came(
    db: &crate::db::Connection,
    session: &Session,
    (person, shop): (i64, i64),
    at: i64,
) -> ApiResult<i64> {
    let date = day_of(at)?;
    if record(db, person, &date)?.is_some_and(|day| day.came.is_some()) {
        return Err(ApiError::conflict("already_here"));
    }
    let id = db.insert(
        "INSERT INTO attendance (person_id, business_date, shop_id, came_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (person_id, business_date)
             DO UPDATE SET shop_id = excluded.shop_id, came_at = excluded.came_at
         RETURNING id",
        params![person, date, shop, at],
    )?;
    tell(db, session, id, "late_came", Some(at), shop, "")
}

fn left(
    db: &crate::db::Connection,
    session: &Session,
    (person, shop): (i64, i64),
    at: i64,
) -> ApiResult<i64> {
    let there = |day: &Record| day.came.is_some_and(|came| came <= at);
    let mut day = record(db, person, &day_of(at)?)?.filter(there);
    // By the time this is answered they may have come again, so that date has a record too.
    if day.is_none() && day_of(at - NIGHT)? != day_of(at)? {
        day = record(db, person, &day_of(at - NIGHT)?)?.filter(there);
    }
    let Some(day) = day else {
        return Err(ApiError::conflict("not_here"));
    };
    if day.left.is_some() {
        return Err(ApiError::conflict("already_left"));
    }
    // They were still there after this, and that request has its own answer.
    if day.asked.is_some_and(|asked| asked > at) {
        return Err(ApiError::conflict("asked_later"));
    }
    db.execute(
        "UPDATE attendance SET left_at = $2, asked_at = NULL WHERE id = $1",
        params![day.id, at],
    )?;
    tell(db, session, day.id, "late_left", Some(at), shop, "")
}

/// Until 06:00, whoever left still ended the day before.
const NIGHT: i64 = 6 * 60 * 60;
