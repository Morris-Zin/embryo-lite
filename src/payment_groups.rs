//! A single bank line can cover two shops. Only the shops' existing receipts count as money.
use crate::{
    App,
    activity::Did,
    auth::Session,
    bank,
    db::{Connection, lock, params},
    error::{ApiError, ApiResult},
    history::object,
    money,
    parties::required,
    rights::Right,
    vouchers::{Sent, parse},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::HeaderMap,
};
use serde::Deserialize;
use serde_json::{Value, json};

fn access(session: &Session, owner: bool) -> ApiResult<()> {
    if session.agent.is_some() {
        return Err(ApiError::forbidden());
    }
    if owner {
        session.require_owner()
    } else {
        session.require(Right::CollectDebts)
    }
}

#[derive(Deserialize, Default)]
pub struct Page {
    before_id: Option<i64>,
    waiting: Option<bool>,
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(page): Query<Page>,
) -> ApiResult<Json<Value>> {
    access(&session, false)?;
    app.db
        .read(move |db| Ok(Json(json!(read(db, &session, None, &page)?))))
        .await
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    access(&session, false)?;
    app.db
        .read(move |db| {
            let mut group = read(db, &session, Some(id), &Page::default())?
                .pop()
                .ok_or_else(ApiError::not_found)?;
            // Only the owner can trace the other shop's receipt and earlier targets.
            if session.is_owner() {
                let events = db.query(
                    "SELECT version, at, match_id, snapshot FROM payment_group_events
                 WHERE group_id=$1 ORDER BY version",
                    [id],
                    object,
                )?;
                group["events"] = json!(events);
            }
            Ok(Json(group))
        })
        .await
}

fn read(db: &Connection, s: &Session, id: Option<i64>, page: &Page) -> ApiResult<Vec<Value>> {
    let owner = s.is_owner();
    let shop = if owner { None } else { Some(s.shop()?) };
    let earliest = s.earliest_visible(db, shop.unwrap_or_default())?;
    let own = s.only_own(s.may(Right::SeeAllVouchers));
    Ok(db.query(
        "SELECT g.id, g.version, g.state, g.source_shop_id,g.target_shop_id,
            g.business_date AS date,g.method_id,g.total_cents,g.source_cents,
            g.total_cents-g.source_cents AS target_cents,g.needs_refresh,
            a.revision AS source_revision,
            CASE WHEN $1::BIGINT IS NULL OR g.source_shop_id=$1 THEN a.id END AS source_receipt_id,
            CASE WHEN $1 IS NULL OR g.target_shop_id=$1 THEN b.id END AS target_receipt_id,
            CASE WHEN $1 IS NULL OR g.target_shop_id=$1 THEN b.revision END AS target_revision,
            CASE WHEN $1 IS NULL OR g.source_shop_id=$1 THEN g.refusal END AS refusal,
            CASE WHEN $1 IS NULL THEN g.match_id END AS match_id
         FROM payment_groups g JOIN receipts a ON a.id=g.source_receipt_id
         LEFT JOIN receipts b ON b.id=g.target_receipt_id
         WHERE ($1 IS NULL OR (g.business_date >= $2 AND
              ((g.source_shop_id=$1 AND a.shop_id=$1 AND a.business_date >= $2
                  AND ($3::BIGINT IS NULL OR a.user_id=$3)) OR
               (g.target_shop_id=$1 AND (b.id IS NULL OR (b.shop_id=$1 AND b.business_date >= $2
                  AND ($3 IS NULL OR b.user_id=$3)))))))
           AND ($4::BIGINT IS NULL OR g.id=$4) AND g.id < $5
           AND (NOT $6 OR g.state IN ('asked','broken')
                OR (g.state='refused' AND ($1 IS NULL OR g.source_shop_id=$1)))
         ORDER BY g.id DESC LIMIT 100",
        params![
            shop,
            earliest,
            own,
            id,
            page.before_id.unwrap_or(i64::MAX),
            page.waiting.unwrap_or(id.is_none())
        ],
        object,
    )?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    source_receipt_id: i64,
    source_revision: i64,
    source_cents: i64,
    total_cents: i64,
    target_shop_id: i64,
    version: Option<i64>,
}

#[derive(Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
enum Answer {
    Link {
        version: i64,
        source_revision: i64,
        target_receipt_id: i64,
        target_revision: i64,
        target_cents: i64,
    },
    Refuse {
        version: i64,
        source_revision: i64,
        reason: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Withdraw {
    version: i64,
    source_revision: i64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    version: i64,
    reason: String,
    source_revision: i64,
    target_revision: Option<i64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Match {
    version: i64,
    source_revision: i64,
    target_revision: Option<i64>,
    line_id: i64,
    total_cents: i64,
    reason: Option<String>,
}

struct Receipt {
    method: i64,
    day: String,
}
fn available(
    db: &Connection,
    s: &Session,
    id: i64,
    rev: i64,
    cents: i64,
    group: Option<i64>,
) -> ApiResult<Receipt> {
    let shop = s.shop()?;
    let own = s.only_own(s.may(Right::SeeAllVouchers));
    let earliest = s.earliest_visible(db, shop)?;
    let (method, day, current, amount, electronic, voided): (i64, String, i64, i64, bool, bool) = db
        .query_opt(
        "SELECT r.method_id,r.business_date,r.revision,r.amount_cents,NOT m.cash AND NOT m.box,r.voided
         FROM receipts r JOIN payment_methods m ON m.id=r.method_id
         WHERE r.id=$1 AND r.shop_id=$2 AND r.business_date >= $3
           AND ($4::BIGINT IS NULL OR r.user_id=$4) FOR UPDATE OF r",
        params![id,shop,earliest,own],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)),
    )?.ok_or_else(ApiError::not_found)?;
    if rev != current
        || cents != amount
        || !electronic
        || voided
        || db.exists(
            "SELECT 1 FROM payment_group_holds WHERE receipt_id=$1 AND group_id IS DISTINCT FROM $2
         UNION ALL SELECT 1 FROM bank_match_items WHERE receipt_id=$1 AND active",
            params![id, group],
        )?
    {
        return Err(stale());
    }
    Ok(Receipt { method, day })
}

fn stale() -> ApiError {
    ApiError::conflict("payment_group_changed")
}

fn request(db: &Connection, s: &Session, id: Option<i64>, a: Ask) -> ApiResult<i64> {
    let shop = s.shop()?;
    money::check_cents(a.total_cents)?;
    if a.target_shop_id == shop
        || a.source_cents <= 0
        || a.source_cents >= a.total_cents
        || id.is_some() != a.version.is_some()
    {
        return Err(ApiError::invalid("invalid_request"));
    }
    let r = available(
        db,
        s,
        a.source_receipt_id,
        a.source_revision,
        a.source_cents,
        id,
    )?;
    if let Some(id) = id {
        let n = db.execute(
            "UPDATE payment_groups SET version=version+1, action='ask',actor=$1,
            source_revision=$2, source_cents=$3,total_cents=$4,target_shop_id=$5,
            method_id=$6,business_date=$7, state='asked',needs_refresh=false,refusal=NULL,reason=NULL
            WHERE id=$8 AND version=$9 AND source_receipt_id=$10 AND source_shop_id=$11
              AND state IN ('asked','refused')",
            params![s.user_id,a.source_revision,a.source_cents,a.total_cents,a.target_shop_id,r.method,r.day,id,a.version,a.source_receipt_id,shop],
        )?;
        if n != 1 {
            return Err(stale());
        }
        return Ok(id);
    }
    let id = db.insert(
        "INSERT INTO payment_groups(source_shop_id,target_shop_id,source_receipt_id,
        source_revision,method_id,business_date,total_cents,source_cents,state,action,actor)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'asked','ask',$9) RETURNING id",
        params![
            shop,
            a.target_shop_id,
            a.source_receipt_id,
            a.source_revision,
            r.method,
            r.day,
            a.total_cents,
            a.source_cents,
            s.user_id
        ],
    )?;
    db.execute(
        "INSERT INTO payment_group_holds VALUES ($1,$2)",
        [a.source_receipt_id, id],
    )?;
    Ok(id)
}

fn decide(db: &Connection, s: &Session, id: i64, answer: Answer) -> ApiResult<()> {
    let shop = s.shop()?;
    let earliest = s.earliest_visible(db, shop)?;
    let n = match answer {
        Answer::Refuse {
            version,
            source_revision,
            reason,
        } => {
            let why = required(&reason, "reason_required")?;
            db.execute("UPDATE payment_groups SET state='refused',actor=$1,reason=$2,refusal=$2,
                action='refuse',version=version+1 WHERE id=$3 AND version=$4 AND target_shop_id=$5
                AND source_revision=$6 AND state='asked' AND NOT needs_refresh AND business_date >= $7",
                params![s.user_id,why,id,version,shop,source_revision,earliest])?
        }
        Answer::Link {
            version,
            source_revision,
            target_receipt_id,
            target_revision,
            target_cents,
        } => {
            let r = available(
                db,
                s,
                target_receipt_id,
                target_revision,
                target_cents,
                None,
            )?;
            let n = db.execute(
                "UPDATE payment_groups SET state='linked', actor=$1, reason=NULL,
                target_receipt_id=$2,target_revision=$3,action='link',version=version+1
                WHERE id=$4 AND version=$5 AND target_shop_id=$6 AND source_revision=$7
                  AND state='asked' AND NOT needs_refresh AND method_id=$8
                  AND total_cents-source_cents=$9 AND business_date >= $10",
                params![
                    s.user_id,
                    target_receipt_id,
                    target_revision,
                    id,
                    version,
                    shop,
                    source_revision,
                    r.method,
                    target_cents,
                    earliest
                ],
            )?;
            if n == 1 {
                db.execute(
                    "INSERT INTO payment_group_holds VALUES ($1,$2)",
                    [target_receipt_id, id],
                )?;
            }
            n
        }
    };
    if n != 1 {
        return Err(stale());
    }
    Ok(())
}

fn free(db: &Connection, s: &Session, id: i64, body: &Value, owner: bool) -> ApiResult<()> {
    let n = if owner {
        let a: Release = parse(body)?;
        let why = required(&a.reason, "reason_required")?;
        db.execute("UPDATE payment_groups g SET state='released',actor=$1,reason=$2,
            action='release',version=version+1 WHERE g.id=$3 AND version=$4 AND state='broken'
            AND (SELECT revision FROM receipts WHERE id=g.source_receipt_id)=$5
            AND (SELECT revision FROM receipts WHERE id=g.target_receipt_id) IS NOT DISTINCT FROM $6",
            params![s.user_id,why,id,a.version,a.source_revision,a.target_revision])?
    } else {
        let a: Withdraw = parse(body)?;
        let shop = s.shop()?;
        db.execute(
            "UPDATE payment_groups g SET state='withdrawn',actor=$1,reason=NULL,
            action='withdraw',version=version+1 FROM receipts r WHERE g.id=$2 AND version=$3
            AND state IN ('asked','refused') AND source_shop_id=$4 AND r.id=g.source_receipt_id
            AND r.revision=$5 AND r.business_date >= $6 AND ($7::BIGINT IS NULL OR r.user_id=$7)",
            params![
                s.user_id,
                id,
                a.version,
                shop,
                a.source_revision,
                s.earliest_visible(db, shop)?,
                s.only_own(s.may(Right::SeeAllVouchers))
            ],
        )?
    };
    if n != 1 {
        return Err(stale());
    }
    db.execute("DELETE FROM payment_group_holds WHERE group_id=$1", [id])?;
    Ok(())
}

fn reconcile(db: &Connection, s: &Session, id: i64, a: Match) -> ApiResult<()> {
    let (source, target, share): (i64, Option<i64>, i64) = db
        .query_opt(
            "SELECT g.source_receipt_id,g.target_receipt_id,g.source_cents
         FROM payment_groups g JOIN bank_money l ON l.id=$1 AND l.method_id=g.method_id
         AND l.amount_cents=g.total_cents WHERE g.id=$2 AND g.version=$3 AND g.total_cents=$4
           AND g.source_revision=$5 AND g.target_revision IS NOT DISTINCT FROM $6
           AND g.state IN ('linked','refused') AND NOT g.needs_refresh AND g.match_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM bank_match_items WHERE active AND line_id=l.id)",
            params![
                a.line_id,
                id,
                a.version,
                a.total_cents,
                a.source_revision,
                a.target_revision
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?
        .ok_or_else(stale)?;
    let mut members = vec![source];
    let kind = if let Some(target) = target {
        members.push(target);
        "by_hand"
    } else {
        "explained"
    };
    let reason = a
        .reason
        .map(|r| required(&r, "reason_required"))
        .transpose()?;
    if target.is_none() && reason.is_none() {
        return Err(ApiError::invalid("reason_required")
            .with(json!({"difference_cents":a.total_cents-share})));
    }
    let m = bank::save_match(
        db,
        kind,
        Some(s.user_id),
        reason.as_deref(),
        &members,
        &[a.line_id],
    )?;
    db.execute("UPDATE bank_matches SET group_id=$1 WHERE id=$2", [id, m])?;
    Ok(())
}

async fn post(
    app: App,
    s: Session,
    h: HeaderMap,
    body: Value,
    id: Option<i64>,
    action: &'static str,
) -> ApiResult<Json<Value>> {
    let owner = matches!(action, "release" | "match");
    let route = format!("payment-group/{action}/{id:?}/{}", s.user_id);
    let shop = s.shop().ok();
    let sent = Sent::new(&h, &route, shop, &body)?;
    sent.post_with_reply(
        &app,
        s,
        move |db, s| {
            access(s, owner)?;
            lock::bank(db)?;
            let current = s.again(db)?;
            access(&current, owner)?;
            if current.shop().ok() != shop {
                return Err(ApiError::forbidden());
            }
            let s = &current;
            let group = match (action, id) {
                ("ask", _) => request(db, s, id, parse(&body)?)?,
                ("answer", Some(id)) => {
                    decide(db, s, id, parse(&body)?)?;
                    id
                }
                ("withdraw" | "release", Some(id)) => {
                    free(db, s, id, &body, owner)?;
                    id
                }
                ("match", Some(id)) => {
                    reconcile(db, s, id, parse(&body)?)?;
                    id
                }
                _ => return Err(ApiError::invalid("invalid_request")),
            };
            let reply = db.query_one(
                "SELECT id,version,state FROM payment_groups WHERE id=$1",
                [group],
                object,
            )?;
            Did::new("payment_group")
                .of(group)
                .with("action", action)
                .with("version", reply["version"].clone())
                .save(db, s)?;
            Ok(reply)
        },
        move |db, s, reply| {
            access(s, owner)?;
            if s.shop().ok() != shop {
                return Err(ApiError::forbidden());
            }
            if !owner && !s.is_owner() {
                let id = reply["id"].as_i64().ok_or_else(ApiError::not_found)?;
                if read(db, s, Some(id), &Page::default())?.is_empty() {
                    return Err(ApiError::not_found());
                }
            }
            Ok(())
        },
    )
    .await
}

pub async fn ask(
    State(app): State<App>,
    s: Session,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    post(app, s, h, body, None, "ask").await
}

macro_rules! action {
    ($name:ident,$label:literal) => {
        pub async fn $name(
            State(app): State<App>,
            s: Session,
            Path(id): Path<i64>,
            h: HeaderMap,
            Json(body): Json<Value>,
        ) -> ApiResult<Json<Value>> {
            post(app, s, h, body, Some(id), $label).await
        }
    };
}
action!(again, "ask");
action!(answer, "answer");
action!(withdraw, "withdraw");
action!(release, "release");
action!(bank_match, "match");
