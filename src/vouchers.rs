//! What every voucher shares: numbering and safe retries.

use crate::db::{Asked, Connection, params};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};

pub fn next_number(db: &Connection, shop: i64, kind: &str) -> ApiResult<String> {
    Ok(ask_numbers(db, shop, &[(kind, 1)])?.one()?)
}

/// As many numbers of each kind as asked for, in the order of `kinds`. Nobody else in this
/// shop gets one of these until the voucher is saved, so this comes as late as possible.
pub fn ask_numbers<'a>(
    db: &'a Connection,
    shop: i64,
    kinds: &[(&str, usize)],
) -> ApiResult<Asked<'a, String>> {
    let wanted = kinds.iter().filter(|(_, count)| *count > 0);
    let (kinds, counts): (Vec<&str>, Vec<i64>) =
        wanted.map(|(kind, count)| (*kind, *count as i64)).unzip();
    Ok(db.ask(
        "WITH wanted AS (
             SELECT * FROM UNNEST($2::TEXT[], $3::BIGINT[]) WITH ORDINALITY AS w(kind, count, place)
         ), taken AS (
             INSERT INTO counters AS c (shop_id, kind, last)
             SELECT $1, kind, count FROM wanted ORDER BY kind
             ON CONFLICT (shop_id, kind) DO UPDATE SET last = c.last + excluded.last
             RETURNING kind, last)
         SELECT s.code || '-' || w.kind || '-'
                || LPAD(n::TEXT, GREATEST(6, LENGTH(n::TEXT)), '0')
         FROM wanted w JOIN taken t ON t.kind = w.kind JOIN shops s ON s.id = $1
         CROSS JOIN LATERAL GENERATE_SERIES(t.last - w.count + 1, t.last) n
         ORDER BY w.place, n",
        params![shop, kinds, counts],
        |row| row.get(0),
    )?)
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
    let sent = Sent::new(headers, route, session.shop().ok(), &body)?;
    app.write_as(session, move |db, session| {
        sent.once(db, || work(db, session)).map(axum::Json)
    })
    .await
}

/// A voucher as it was sent, to recognise it when it is sent again.
pub struct Sent {
    pub key: String,
    pub fingerprint: String,
}

impl Sent {
    pub fn new(
        headers: &HeaderMap,
        route: &str,
        shop: Option<i64>,
        body: &Value,
    ) -> ApiResult<Self> {
        let key = headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok())
            .filter(|value| (8..=100).contains(&value.len()))
            .ok_or_else(|| ApiError::invalid("idempotency_key_required"))?
            .to_owned();
        let text = format!("{route}\n{shop:?}\n{body}");
        let fingerprint = hex::encode(Sha256::digest(text));
        Ok(Self { key, fingerprint })
    }

    /// Does the work the first time, and gives the same answer every other time.
    pub fn once(
        &self,
        db: &Connection,
        work: impl FnOnce() -> ApiResult<Value>,
    ) -> ApiResult<Value> {
        // Added first, so that the same voucher sent twice at once waits here for the other.
        let first = db.execute(
            "INSERT INTO requests (key, fingerprint, response, created_at) VALUES ($1, $2, '', $3)
             ON CONFLICT DO NOTHING",
            params![self.key, self.fingerprint, clock::now()],
        )?;
        if first == 0 {
            let (seen, response): (String, String) = db.query_one(
                "SELECT fingerprint, response FROM requests WHERE key = $1",
                [&self.key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if seen != self.fingerprint {
                return Err(ApiError::conflict("idempotency_key_reused"));
            }
            return serde_json::from_str(&response).map_err(ApiError::internal);
        }
        let response = work()?;
        db.later(
            "UPDATE requests SET response = $2 WHERE key = $1",
            params![self.key, response.to_string()],
        )?;
        Ok(response)
    }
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
