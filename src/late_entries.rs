//! The phone remembers when something happened. A cash count or a doubtful
//! clock means the owner has to decide before any money is posted.
use crate::{
    App,
    activity::Did,
    auth::Session,
    clock,
    db::{Connection, lock, params},
    error::{ApiError, ApiResult},
    history::object,
    parties::required,
    photos::{self, Kind},
    reports::Expense,
    sales::checked_date,
    vouchers::{parse, post_once, require_all},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::HeaderMap,
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, macros::offset};

const WEEK: i64 = 7 * 86400;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Late {
    at: i64,
    clock_sure: bool,
    shop_id: i64,
}

/// Only a shop's phone keeps entries while the line is down. Nobody else may say that
/// something happened earlier, or staff could put an expense on a day that is over.
///
/// A phone can lose the reply while online, then add its clock reading
/// on retry. Only the entry itself belongs in the request fingerprint.
/// Validate the claimed shop even on replay. The session shop stays in the key.
pub fn business(mut body: Value, late: Option<&Late>, session: &Session) -> ApiResult<Value> {
    if let Some(late) = late
        && (!session.phone || late.shop_id != session.shop()?)
    {
        return Err(ApiError::forbidden());
    }
    if let Some(fields) = body.as_object_mut() {
        fields.remove("late");
    }
    Ok(body)
}

pub struct Received {
    pub date: String,
    pub now: i64,
    pub late: Option<Value>,
}

impl Received {
    pub fn detail(&self) -> Option<String> {
        self.late.as_ref().map(Value::to_string)
    }
}

// Only called after the range check.
fn day(at: i64) -> String {
    clock::text(
        OffsetDateTime::from_unix_timestamp(at)
            .expect("recent time")
            .to_offset(offset!(+6:30))
            .date(),
    )
}

pub fn received(input: Option<&Late>, shop: i64) -> ApiResult<Received> {
    let now = clock::now();
    let Some(input) = input else {
        return Ok(Received {
            date: day(now),
            now,
            late: None,
        });
    };
    if input.shop_id != shop {
        return Err(ApiError::forbidden());
    }
    let plausible = (now - WEEK..=now + 300).contains(&input.at);
    if input.clock_sure && !plausible {
        return Err(ApiError::invalid("invalid_time"));
    }
    Ok(Received {
        date: day(if plausible { input.at.min(now) } else { now }),
        now,
        late: Some(json!({"at":input.at,"clock_sure":input.clock_sure,"received_at":now})),
    })
}

pub fn wait(
    db: &Connection,
    session: &Session,
    expense: &Expense,
    photos: &[i64],
) -> ApiResult<Option<Value>> {
    let Some(late) = &expense.late else {
        return Ok(None);
    };
    // Keep this lock until the expense (or the waiting entry) commits. Counting
    // the drawer takes the same lock before looking at the day's vouchers.
    lock::row(db, "shops", expense.shop)?;
    // The method could have been switched off while the phone was away.
    // Keep that decision stable through posting. Unknown ids never enter the queue.
    let (method, active): (i64, bool) = db
        .query_opt(
            "SELECT id, active FROM payment_methods
         WHERE CASE WHEN $1::BIGINT IS NULL THEN cash ELSE id = $1 END FOR SHARE",
            params![expense.method],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .ok_or_else(|| ApiError::invalid("unknown_reference"))?;
    if active
        && late["clock_sure"] == true
        && !db.exists(
            "SELECT 1 FROM cash_counts WHERE shop_id=$1 AND business_date=$2",
            params![expense.shop, expense.date],
        )?
    {
        return Ok(None);
    }
    let id = db.insert(
        "INSERT INTO late_entries (shop_id, user_id, business_date, at, category, note,
                                   amount_cents, method_id, clock_sure, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
        params![
            expense.shop,
            expense.user,
            expense.date,
            late["at"].as_i64(),
            expense.category,
            expense.note,
            expense.amount,
            method,
            late["clock_sure"].as_bool(),
            late["received_at"].as_i64()
        ],
    )?;
    photos::attach(db, session, Kind::LateEntry, id, photos)?;
    Did::new("late_entry")
        .of(id)
        .worth(expense.amount)
        .with("at", late["at"].clone())
        .with("clock_sure", late["clock_sure"].clone())
        .save(db, session)?;
    Ok(Some(json!({"late_entry_id":id,"waiting":true})))
}

#[derive(Deserialize)]
pub struct Filter {
    #[serde(default)]
    answered: bool,
    before_id: Option<i64>,
    shop_id: Option<i64>,
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db.read(move |db| {
        let rows = db.query(
            "SELECT e.id,e.shop_id,e.business_date AS date,e.category,e.note,
        json_build_object('at',e.at,'clock_sure',e.clock_sure,'received_at',e.created_at) AS late,
        e.amount_cents,e.method_id,m.name AS method,m.active AS method_active,u.username AS entered_by,
        e.answered_at,a.username AS answered_by,e.reason,e.expense_id,v.business_date AS posted_date,
        CASE WHEN e.answered_at IS NULL THEN 1 ELSE 2 END AS version,
        e.at NOT BETWEEN e.created_at - 604800 AND e.created_at + 300 AS needs_date,
        (SELECT MAX(c.id) FROM cash_counts c WHERE c.shop_id=e.shop_id AND c.business_date=e.business_date) AS count_id
        FROM late_entries e JOIN users u ON e.user_id=u.id JOIN payment_methods m ON m.id=e.method_id
        LEFT JOIN users a ON a.id=e.answered_by LEFT JOIN expenses v ON v.id=e.expense_id
        WHERE (e.answered_at IS NOT NULL)=$1 AND e.id<$2 AND ($3::BIGINT IS NULL OR e.shop_id=$3)
        ORDER BY e.id DESC LIMIT 100",
            params![filter.answered, filter.before_id.unwrap_or(i64::MAX), filter.shop_id],
            object,
        )?;
        Ok(Json(json!(rows)))
    }).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    allow: bool,
    version: i64,
    date: Option<String>,
    reason: Option<String>,
    count_id: Option<i64>,
}

pub async fn answer(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let answer: Answer = parse(&body)?;
    if answer.allow {
        require_all(&body, &["count_id"])?;
    }
    post_once(
        &app,
        session,
        &headers,
        &format!("late-entry/{id}"),
        body,
        move |db, session| decide(db, session, id, &answer),
    )
    .await
}

fn decide(db: &Connection, session: &Session, id: i64, answer: &Answer) -> ApiResult<Value> {
    session.require_owner()?;
    lock::keep_links(db)?;
    let (mut expense, answered, received, at) = db
        .query_opt(
            "SELECT shop_id, user_id, business_date, at, category, note, amount_cents, method_id,
                answered_at IS NOT NULL, clock_sure, created_at
         FROM late_entries WHERE id = $1 FOR UPDATE",
            [id],
            |row| {
                let received: i64 = row.get(10)?;
                let late = json!({"at":row.get::<i64>(3)?, "clock_sure":row.get::<bool>(9)?,
                              "received_at":received, "late_entry_id":id});
                let expense = Expense {
                    shop: row.get(0)?,
                    user: row.get(1)?,
                    date: row.get(2)?,
                    late: Some(late),
                    category: row.get(4)?,
                    note: row.get(5)?,
                    amount: row.get(6)?,
                    method: row.get(7)?,
                };
                Ok((expense, row.get::<bool>(8)?, received, row.get::<i64>(3)?))
            },
        )?
        .ok_or_else(ApiError::not_found)?;
    if answered || answer.version != 1 {
        return Err(
            ApiError::conflict("changed_since").with(json!({"version":if answered {2}else{1}}))
        );
    }
    let mut audit = Did::new("late_entry_answer")
        .of(id)
        .at(expense.shop)
        .with("allow", answer.allow);
    let (posted, reason) = if answer.allow {
        if answer.reason.is_some() {
            return Err(ApiError::invalid("invalid_request"));
        }
        if answer.date.is_none() && !(received - WEEK..=received + 300).contains(&at) {
            return Err(ApiError::invalid("invalid_date"));
        }
        let date = checked_date(answer.date.as_deref(), expense.date.clone())?;
        if date < day(received - WEEK) || date > day(received) {
            return Err(ApiError::invalid("invalid_date"));
        }
        lock::row(db, "shops", expense.shop)?;
        let count: Option<i64> = db.query_one(
            "SELECT MAX(id) FROM cash_counts WHERE shop_id=$1 AND business_date=$2",
            params![expense.shop, date],
            |r| r.get(0),
        )?;
        if count != answer.count_id {
            return Err(ApiError::conflict("day_changed"));
        }
        expense.date = date;
        let (saved, number) = expense.save(db, Some(id))?;
        crate::beside::accepted(db, id, saved)?;
        photos::moved(db, (Kind::LateEntry, id), (Kind::Expense, saved))?;
        audit = audit
            .numbered(&number)
            .worth(expense.amount)
            .unusual(
                crate::activity::Unusual::LateExpense,
                expense.date < clock::text(clock::today()),
            )
            .with("date", expense.date);
        (Some(saved), None)
    } else {
        if answer.date.is_some() || answer.count_id.is_some() {
            return Err(ApiError::invalid("invalid_request"));
        }
        let reason = required(
            answer.reason.as_deref().unwrap_or_default(),
            "reason_required",
        )?;
        audit = audit.with("reason", reason.as_str());
        (None, Some(reason))
    };
    db.execute(
        "UPDATE late_entries SET answered_at=$2,answered_by=$3,expense_id=$4,reason=$5 WHERE id=$1",
        params![id, clock::now(), session.user_id, posted, reason],
    )?;
    audit.save(db, session)?;
    Ok(json!({"late_entry_id":id,"expense_id":posted,"accepted":answer.allow}))
}
