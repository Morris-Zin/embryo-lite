//! Unfinished vouchers that someone set aside. They hold no stock, money or number,
//! and the server never looks inside.

use crate::db::{Connection, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did};
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::rights::Right;
use crate::vouchers::{Edit, Replaced, parse, post_once};

/// Per person and shop. More than this is a till that saves in a loop.
const MOST: i64 = 100;
/// An assistant that prepares in a loop must not take the person's places.
const MOST_BY_AGENT: i64 = 20;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Sale,
    Purchase,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Sale => "sale",
            Self::Purchase => "purchase",
        }
    }

    fn right(self) -> Right {
        match self {
            Self::Sale => Right::Sell,
            Self::Purchase => Right::Purchase,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewParked {
    kind: Kind,
    body: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    body: Value,
}

#[derive(Deserialize)]
pub struct Filter {
    kind: Kind,
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewParked = parse(&body)?;
    post_once(
        &app,
        session,
        &headers,
        "parked",
        body,
        move |db, session| {
            session.require(input.kind.right())?;
            let shop = session.shop()?;
            let (by_agent, most) = match session.agent {
                Some(_) => (true, MOST_BY_AGENT),
                None => (false, MOST),
            };
            let held: i64 = db.query_one(
                "SELECT COUNT(*) FROM parked WHERE user_id = $1 AND shop_id = $2 AND by_agent = $3",
                params![session.user_id, shop, by_agent],
                |row| row.get(0),
            )?;
            if held >= most {
                return Err(ApiError::conflict("too_many_parked"));
            }
            let id = db.insert(
                "INSERT INTO parked (kind, shop_id, user_id, created_at, body, by_agent)
             VALUES ($1, $2, $3, $4, $5, $6)
             RETURNING id",
                params![
                    input.kind.name(),
                    shop,
                    session.user_id,
                    clock::now(),
                    input.body.to_string(),
                    by_agent
                ],
            )?;
            Did::new("parked")
                .of(id)
                .with("of", input.kind.name())
                .save(db, session)?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

/// Only the caller's own, in the shop they signed in to.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let rows: Vec<(i64, i64, String, i64)> = db.query(
                "SELECT id, created_at, body, version FROM parked
                     WHERE user_id = $1 AND shop_id = $2 AND kind = $3 ORDER BY id",
                params![session.user_id, session.shop()?, filter.kind.name()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            let rows: Vec<Value> = rows
                .into_iter()
                .map(|(id, created_at, body, version)| {
                    let body: Value = serde_json::from_str(&body).map_err(ApiError::internal)?;
                    Ok(json!({ "id": id, "created_at": created_at, "body": body, "version": version }))
                })
                .collect::<ApiResult<_>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new: input }: Edit<Change>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        let theirs = db.exists(
            "SELECT 1 FROM parked WHERE id = $1 AND user_id = $2 AND shop_id = $3",
            [id, session.user_id, session.shop()?],
        )?;
        if !theirs {
            return Err(ApiError::not_found());
        }
        let replaced = Replaced::lock(db, "parked", id, seen)?;
        let changed = db.execute(
            "UPDATE parked SET body = $4 WHERE id = $1 AND user_id = $2 AND shop_id = $3",
            params![id, session.user_id, session.shop()?, input.body.to_string()],
        )?;
        // What was in it is not written down: it is not a voucher yet.
        match replaced
            .changes(db)?
            .as_object()
            .is_some_and(|changes| changes.is_empty())
        {
            true => activity::nothing_new(db),
            false => Did::new("parked_change").of(id).save(db, session)?,
        }
        found(changed, id)
    })
    .await
}

pub async fn delete(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        let changed = db.execute(
            "DELETE FROM parked WHERE id = $1 AND user_id = $2 AND shop_id = $3",
            [id, session.user_id, session.shop()?],
        )?;
        Did::new("parked_delete").of(id).save(db, session)?;
        found(changed, id)
    })
    .await
}

fn found(changed: u64, id: i64) -> ApiResult<Json<Value>> {
    match changed {
        0 => Err(ApiError::not_found()),
        _ => Ok(Json(json!({ "id": id }))),
    }
}

/// Removes a parked voucher as the real one is saved, so two tills cannot both save it.
pub fn finish(db: &Connection, session: &Session, kind: Kind, id: Option<i64>) -> ApiResult<()> {
    let Some(id) = id else {
        return Ok(());
    };
    let changed = db.execute(
        "DELETE FROM parked WHERE id = $1 AND user_id = $2 AND shop_id = $3 AND kind = $4",
        params![id, session.user_id, session.shop()?, kind.name()],
    )?;
    match changed {
        0 => Err(ApiError::conflict("parked_gone")),
        _ => Ok(()),
    }
}
