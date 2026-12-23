//! What every voucher shares: numbering and safe retries.

use axum::http::HeaderMap;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};

pub fn next_number(db: &Connection, shop: i64, kind: &str) -> ApiResult<String> {
    let last: i64 = db
        .prepare_cached(
            "INSERT INTO counters (shop_id, kind, last) VALUES (?1, ?2, 1)
             ON CONFLICT DO UPDATE SET last = last + 1 RETURNING last",
        )?
        .query_row(params![shop, kind], |row| row.get(0))?;
    let code: String = db
        .prepare_cached("SELECT code FROM shops WHERE id = ?1")?
        .query_row([shop], |row| row.get(0))?;
    Ok(format!("{code}-{kind}-{last:06}"))
}

/// Posts a voucher once. The caller sends an `Idempotency-Key`; sending the same
/// key again returns the stored answer, even if the first reply was lost.
pub async fn post_once<F>(
    app: &App,
    session: Session,
    headers: &HeaderMap,
    route: &str,
    body: Value,
    work: F,
) -> ApiResult<axum::Json<Value>>
where
    F: FnOnce(&Transaction, &Session) -> ApiResult<Value> + Send + 'static,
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
    app.db
        .write(move |db| {
            let earlier: Option<(String, String)> = db
                .prepare_cached(
                    "SELECT fingerprint, response FROM requests WHERE user_id = ?1 AND key = ?2",
                )?
                .query_row(params![session.user_id, key], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            if let Some((seen, response)) = earlier {
                if seen != fingerprint {
                    return Err(ApiError::conflict("idempotency_key_reused"));
                }
                return serde_json::from_str(&response)
                    .map(axum::Json)
                    .map_err(ApiError::internal);
            }
            let response = work(db, &session)?;
            db.prepare_cached(
                "INSERT INTO requests (user_id, key, fingerprint, response, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                session.user_id,
                key,
                fingerprint,
                response.to_string(),
                clock::now()
            ])?;
            Ok(axum::Json(response))
        })
        .await
}

pub fn parse<T: serde::de::DeserializeOwned>(body: &Value) -> ApiResult<T> {
    T::deserialize(body)
        .map_err(|error| ApiError::invalid("invalid_request").with(error.to_string().into()))
}
