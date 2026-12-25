//! Short names that staff use for makers and titles, and what they stand for. The product search
//! knows them, on the server and in the copies in the shops.

use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::Did;
use crate::auth::Session;
use crate::db::{Asked, Connection, params};
use crate::error::{ApiError, ApiResult};
use crate::likely;
use crate::parties::required;
use crate::text;
use crate::vouchers::{Edit, Replaced};

/// Every search goes through all of them.
const MOST: i64 = 500;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShortName {
    short: String,
    means: String,
    #[serde(default = "yes")]
    active: bool,
}

fn yes() -> bool {
    true
}

impl ShortName {
    /// One word in the spelling that searches use, and what it stands for.
    fn checked(&self) -> ApiResult<(String, String)> {
        let short = text::words(&required(&self.short, "short_required")?);
        let means = required(&self.means, "means_required")?;
        if !likely::is_short_enough(&means) {
            return Err(ApiError::invalid("means_too_long"));
        }
        match &short[..] {
            [short] if likely::is_one_word(short) => Ok((short.clone(), means)),
            _ => Err(ApiError::invalid("short_is_one_word")),
        }
    }
}

/// Those in use, for the search.
pub fn ask(db: &Connection) -> ApiResult<Asked<'_, (String, String)>> {
    let sql = "SELECT short, means FROM short_names WHERE active ORDER BY short";
    Ok(db.ask(sql, (), |row| Ok((row.get(0)?, row.get(1)?)))?)
}

pub async fn list(State(app): State<App>, _: Session) -> ApiResult<Json<Value>> {
    let sql = "SELECT id, version, short, means, active FROM short_names ORDER BY short";
    app.db
        .read(move |db| {
            let shown = db.query(sql, (), |row| {
                Ok(json!({
                    "id": row.get::<i64>(0)?,
                    "version": row.get::<i64>(1)?,
                    "short": row.get::<String>(2)?,
                    "means": row.get::<String>(3)?,
                    "active": row.get::<bool>(4)?,
                }))
            })?;
            Ok(Json(json!(shown)))
        })
        .await
}

pub async fn add(
    State(app): State<App>,
    session: Session,
    Json(new): Json<ShortName>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let (short, means) = new.checked()?;
    app.write_as(session, move |db, session| {
        let sql = "SELECT COUNT(*) FROM short_names";
        if db.query_one(sql, (), |row| row.get::<i64>(0))? >= MOST {
            return Err(ApiError::invalid("too_many_short_names"));
        }
        let id = db.insert(
            "INSERT INTO short_names (short, means, active) VALUES ($1, $2, $3) RETURNING id",
            params![short, means, new.active],
        )?;
        Did::new("short_name")
            .of(id)
            .numbered(&short)
            .with("means", means.as_str())
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new }: Edit<ShortName>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let (short, means) = new.checked()?;
    app.write_as(session, move |db, session| {
        let replaced = Replaced::lock(db, "short_names", id, seen)?;
        db.execute(
            "UPDATE short_names SET short = $2, means = $3, active = $4 WHERE id = $1",
            params![id, short, means, new.active],
        )?;
        replaced.finish(db, session, Did::new("short_name_change").numbered(&short))?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}
