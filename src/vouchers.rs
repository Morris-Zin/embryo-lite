//! What every voucher shares: numbering and safe retries.

use crate::db::{Connection, params};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};

pub fn next_number(db: &Connection, shop: i64, kind: &str) -> ApiResult<String> {
    let last: i64 = db.query_one(
        "INSERT INTO counters AS c (shop_id, kind, last) VALUES ($1, $2, 1)
             ON CONFLICT (shop_id, kind) DO UPDATE SET last = c.last + 1 RETURNING last",
        params![shop, kind],
        |row| row.get(0),
    )?;
    let code: String = db.query_one("SELECT code FROM shops WHERE id = $1", [shop], |row| {
        row.get(0)
    })?;
    Ok(format!("{code}-{kind}-{last:06}"))
}

/// Posts a voucher once. The caller sends an `Idempotency-Key`; sending the same
/// key again returns the stored answer, even if the first reply was lost or a
/// colleague in the same shop resends it.
pub async fn post_once<F>(
    app: &App,
    session: Session,
    headers: &HeaderMap,
    route: &str,
    body: Value,
    work: F,
) -> ApiResult<axum::Json<Value>>
where
    F: Fn(&Connection, &Session) -> ApiResult<Value> + Send + 'static,
{
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| (8..=100).contains(&value.len()))
        .ok_or_else(|| ApiError::invalid("idempotency_key_required"))?
        .to_owned();
    let fingerprint = hex::encode(Sha256::digest(format!(
        "{route}\n{:?}\n{body}",
        session.shop().ok()
    )));
    app.write_as(session, move |db, session| {
        // Added first, so that the same voucher sent twice at once waits here for the other.
        let first = db.execute(
            "INSERT INTO requests (key, fingerprint, response, created_at) VALUES ($1, $2, '', $3)
             ON CONFLICT DO NOTHING",
            params![key, fingerprint, clock::now()],
        )?;
        if first == 0 {
            let (seen, response): (String, String) = db.query_one(
                "SELECT fingerprint, response FROM requests WHERE key = $1",
                [&key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if seen != fingerprint {
                return Err(ApiError::conflict("idempotency_key_reused"));
            }
            return serde_json::from_str(&response)
                .map(axum::Json)
                .map_err(ApiError::internal);
        }
        let response = work(db, session)?;
        db.execute(
            "UPDATE requests SET response = $2 WHERE key = $1",
            params![key, response.to_string()],
        )?;
        Ok(axum::Json(response))
    })
    .await
}

/// A change that replaces a whole record must name every field, so a forgotten one
/// is never quietly emptied. `null` empties a field on purpose.
pub fn require_all(body: &Value, fields: &[&str]) -> ApiResult<()> {
    let missing: Vec<&str> = fields
        .iter()
        .copied()
        .filter(|field| body.get(field).is_none())
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(ApiError::invalid("all_fields_required").with(json!({ "missing": missing })))
    }
}

pub fn parse<T: serde::de::DeserializeOwned>(body: &Value) -> ApiResult<T> {
    T::deserialize(body)
        .map_err(|error| ApiError::invalid("invalid_request").with(error.to_string().into()))
}
