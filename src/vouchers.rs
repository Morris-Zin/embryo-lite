//! What every voucher shares: numbering and safe retries.

use crate::db::{Asked, Connection, lock, params};
use axum::Json;
use axum::extract::{FromRequest, Query, Request, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::time::timeout;

use crate::App;
use crate::activity::{self, Did};
use crate::auth::Session;
use crate::beside;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::rights::Right;

/// How a voucher's number is written: `s` is its shop, `w.kind` its kind, `n` counts.
pub(crate) const NUMBER: &str = "s.code || '-' || w.kind || '-'
    || LPAD(n::TEXT, GREATEST(6, LENGTH(n::TEXT)), '0')";

pub fn next_number(db: &Connection, shop: i64, kind: &str) -> ApiResult<String> {
    Ok(ask_numbers(db, shop, &[(kind, 1)])?.one()?)
}

/// Holds the numbers of these kinds for a voucher that takes some of them later, after it has
/// locked days. Whoever locks numbers after days could wait for somebody who does it in order.
pub fn hold_numbers(db: &Connection, shop: i64, kinds: &[&str]) -> ApiResult<()> {
    db.later(
        "INSERT INTO counters AS c (shop_id, kind, last)
         SELECT $1, kind, 0 FROM UNNEST($2::TEXT[]) kind ORDER BY kind
         ON CONFLICT (shop_id, kind) DO UPDATE SET last = c.last",
        params![shop, kinds],
    )?;
    Ok(())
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
        &format!(
            "WITH wanted AS (
             SELECT * FROM UNNEST($2::TEXT[], $3::BIGINT[]) WITH ORDINALITY AS w(kind, count, place)
         ), taken AS (
             INSERT INTO counters AS c (shop_id, kind, last)
             SELECT $1, kind, count FROM wanted ORDER BY kind
             ON CONFLICT (shop_id, kind) DO UPDATE SET last = c.last + excluded.last
             RETURNING kind, last)
         SELECT {NUMBER} FROM wanted w JOIN taken t ON t.kind = w.kind JOIN shops s ON s.id = $1
         CROSS JOIN LATERAL GENERATE_SERIES(t.last - w.count + 1, t.last) n
         ORDER BY w.place, n"
        ),
        params![shop, kinds, counts],
        |row| row.get(0),
    )?)
}

/// The kinds of voucher that the app numbers on its pages, and who makes them.
const NUMBERED: [(&str, Right); 10] = [
    ("S", Right::Sell),
    ("RT", Right::TakeReturns),
    ("R", Right::CollectDebts),
    ("P", Right::Purchase),
    ("PR", Right::Purchase),
    ("SP", Right::PaySuppliers),
    ("SR", Right::PaySuppliers),
    ("T", Right::Transfer),
    ("E", Right::EnterExpenses),
    ("C", Right::MoveCash),
];

#[derive(Deserialize)]
pub struct Which {
    shop_id: Option<i64>,
}

/// The number that each kind of voucher would get now. Nothing is kept for anybody, so two
/// tills see the same one until one of them saves.
pub async fn next_numbers(
    State(app): State<App>,
    session: Session,
    Query(which): Query<Which>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let shop = session.readable_shop(which.shop_id)?;
            let kinds = NUMBERED.iter().filter(|(_, right)| session.may(*right));
            let kinds: Vec<&str> = kinds.map(|(kind, _)| *kind).collect();
            let numbers: Vec<(String, Value)> = db.query(
                &format!(
                    "SELECT w.kind, {NUMBER} FROM UNNEST($2::TEXT[]) w(kind) JOIN shops s ON s.id = $1
                     LEFT JOIN counters c ON c.shop_id = s.id AND c.kind = w.kind
                     CROSS JOIN LATERAL (SELECT COALESCE(c.last, 0) + 1) next(n)"
                ),
                params![shop, kinds],
                |row| Ok((row.get(0)?, json!(row.get::<String>(1)?))),
            )?;
            Ok(Json(Value::Object(numbers.into_iter().collect())))
        })
        .await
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
    drop(body);
    let route = route.to_owned();
    app.write_as(session, move |db, session| {
        sent.once_beside(db, &route, || work(db, session))
            .map(axum::Json)
    })
    .await
}

/// Whether the answer to a new voucher should also have the voucher as its own page shows it.
/// That spares the till a second trip.
#[derive(Deserialize)]
pub struct Then {
    #[serde(default)]
    show: bool,
}

/// How long the answer about a saved voucher may wait for this.
const SHOWN_WITHIN: Duration = Duration::from_secs(1);

impl Then {
    /// Adds the `voucher` as `look` finds it now that it is saved. It is not kept with the key, so
    /// the same key sent again shows what became of the voucher since. Leaves it out when it
    /// cannot be shown: the voucher is saved, and that is what the answer has to say.
    pub async fn show<F>(
        self,
        Json(mut saved): Json<Value>,
        look: impl FnOnce(i64) -> F,
    ) -> Json<Value>
    where
        F: Future<Output = ApiResult<Json<Value>>>,
    {
        if self.show
            && let Some(id) = saved["id"].as_i64()
            && let Ok(Ok(Json(voucher))) = timeout(SHOWN_WITHIN, look(id)).await
        {
            saved["voucher"] = voucher;
        }
        Json(saved)
    }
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
        let json = serde_json::to_vec(body).map_err(ApiError::internal)?;
        Ok(Self::from_json(Self::key(headers)?, route, shop, &json))
    }

    pub(crate) fn from_json(key: &str, route: &str, shop: Option<i64>, json: &[u8]) -> Self {
        let fingerprint = hex::encode(
            Sha256::new()
                .chain_update(format!("{route}\n{shop:?}\n"))
                .chain_update(json)
                .finalize(),
        );
        Self {
            key: key.to_owned(),
            fingerprint,
        }
    }

    pub(crate) fn key(headers: &HeaderMap) -> ApiResult<&str> {
        headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok())
            .filter(|value| (8..=100).contains(&value.len()))
            .ok_or_else(|| ApiError::invalid("idempotency_key_required"))
    }

    /// A miss can race another writer. Only ask_first can grant permission to post.
    pub(crate) fn ask_saved<'a>(db: &'a Connection, key: &str) -> ApiResult<Asked<'a, Saved>> {
        Ok(db.ask(
            "SELECT fingerprint, response FROM requests WHERE key = $1",
            [key],
            |row| {
                Ok(Saved {
                    fingerprint: row.get(0)?,
                    response: row.get(1)?,
                })
            },
        )?)
    }

    /// Store the original result once. Decide what this caller may see after
    /// any wait for a concurrent first request, including on a retry.
    pub async fn post_with_reply(
        self,
        app: &App,
        session: Session,
        work: impl Fn(&Connection, &Session) -> ApiResult<Value> + Send + 'static,
        reply: impl Fn(&Connection, &Session, &mut Value) -> ApiResult<()> + Send + 'static,
    ) -> ApiResult<Json<Value>> {
        app.write_as(session, move |db, session| {
            let first = self.ask_first(db)?;
            let (mut answer, author) = self.finish(
                db,
                first,
                session.agent.is_none().then_some(session.user_id),
                || work(db, session),
            )?;
            let current = session.again(db)?;
            if let Err(error) = reply(db, &current, &mut answer) {
                // A first attempt can still roll back. Only acknowledge a committed
                // repeat to its original user, still signed into the same shop.
                if current.agent.is_none()
                    && author == Some(current.user_id)
                    && matches!(error.code, "forbidden" | "not_found")
                {
                    return Err(error.with(json!({"already_saved": true})));
                }
                return Err(error);
            }
            Ok(Json(answer))
        })
        .await
    }

    /// Does the work the first time, and gives the same answer every other time.
    pub fn once(
        &self,
        db: &Connection,
        work: impl FnOnce() -> ApiResult<Value>,
    ) -> ApiResult<Value> {
        self.if_first(db, self.ask_first(db)?, work)
    }

    /// The same for what the program beside this one may have, or will get.
    pub fn once_beside(
        &self,
        db: &Connection,
        route: &str,
        work: impl FnOnce() -> ApiResult<Value>,
    ) -> ApiResult<Value> {
        self.once(db, || {
            if let Some(known) = beside::known(db, route, &self.key)? {
                activity::nothing_new(db);
                return Ok(known);
            }
            let answer = work()?;
            beside::made(db, route, &self.key, &answer)?;
            Ok(answer)
        })
    }

    /// Asks whether this is the first time. Added first, so that the same voucher sent twice at
    /// once waits here for the other.
    pub fn ask_first<'a>(&self, db: &'a Connection) -> ApiResult<Asked<'a, ()>> {
        Ok(db.ask(
            "INSERT INTO requests (key, fingerprint, response, created_at) VALUES ($1, $2, '', $3)
             ON CONFLICT DO NOTHING RETURNING 1",
            params![self.key, self.fingerprint, clock::now()],
            |_| Ok(()),
        )?)
    }

    pub fn if_first(
        &self,
        db: &Connection,
        first: Asked<()>,
        work: impl FnOnce() -> ApiResult<Value>,
    ) -> ApiResult<Value> {
        self.finish(db, first, None, work).map(|(answer, _)| answer)
    }

    /// Only a committed repeat can return an author. Keep this information
    /// with the request fingerprint, outside the public answer. Older servers
    /// refuse a tagged key instead of returning an unchecked answer.
    fn finish(
        &self,
        db: &Connection,
        first: Asked<()>,
        author: Option<i64>,
        work: impl FnOnce() -> ApiResult<Value>,
    ) -> ApiResult<(Value, Option<i64>)> {
        if first.all()?.is_empty() {
            return Self::ask_saved(db, &self.key)?.one()?.reply(db, self);
        }
        let response = work()?;
        let fingerprint = match author {
            Some(user) => format!("{}:{user}", self.fingerprint),
            None => self.fingerprint.clone(),
        };
        db.later(
            "UPDATE requests SET response = $2, fingerprint = $3 WHERE key = $1",
            params![self.key, response.to_string(), fingerprint],
        )?;
        Ok((response, None))
    }
}

/// The answer and the identity of the request that earned it.
pub(crate) struct Saved {
    fingerprint: String,
    response: String,
}

impl Saved {
    pub(crate) fn reply(self, db: &Connection, sent: &Sent) -> ApiResult<(Value, Option<i64>)> {
        let Self {
            fingerprint: seen,
            response,
        } = self;
        let (fingerprint, posted_by) = match seen.split_once(':') {
            Some((hash, user)) => (hash, Some(user.parse().map_err(ApiError::internal)?)),
            None => (seen.as_str(), None),
        };
        if fingerprint != sent.fingerprint {
            return Err(ApiError::conflict("idempotency_key_reused"));
        }
        activity::nothing_new(db);
        let answer = serde_json::from_str(&response).map_err(ApiError::internal)?;
        Ok((answer, posted_by))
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

/// The body of a request that replaces a record: what it should be, and the version of it that
/// the person had in front of them.
pub struct Edit<T> {
    pub seen: i64,
    pub new: T,
}

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Edit<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let Json(mut body) = Json::<Value>::from_request(request, state)
            .await
            .map_err(IntoResponse::into_response)?;
        require_all(&body, &["version"]).map_err(IntoResponse::into_response)?;
        let version = body.as_object_mut().and_then(|it| it.remove("version"));
        let read = |body: &Value| {
            Ok(Self {
                seen: parse(&version.unwrap_or_default())?,
                new: parse(body)?,
            })
        };
        read(&body).map_err(ApiError::into_response)
    }
}

/// A record that is being replaced, locked until it is saved.
#[must_use]
pub struct Replaced {
    table: &'static str,
    id: i64,
    version: i64,
    /// Someone changed it since the person read it.
    stale: bool,
    /// What it held before.
    before: Value,
}

/// A price is part of a product, and a packing code can get its price from the piece code. A
/// sum lets changes to the two price lists commit in either order. The piece can
/// change or go away, so its contribution must be at least the revision of the
/// link. A new link gets a number after all changes to the previous piece.
pub const PRODUCT_VERSION: &str = "(products.version
     + COALESCE((SELECT MAX(c.id) FROM price_changes c WHERE c.product_id = products.id), 0)
     + GREATEST(products.version, (SELECT MAX(c.id) FROM price_changes c
                                   WHERE c.product_id = products.base_product_id)))";

impl Replaced {
    pub fn lock(db: &Connection, table: &'static str, id: i64, seen: i64) -> ApiResult<Self> {
        let shown = match table {
            "products" => {
                // Its prices can come from the piece code, so those stay as they are too.
                let base = "SELECT base_product_id FROM products WHERE id = $1";
                if let Some(Some(base)) =
                    db.query_opt(base, [id], |row| row.get::<Option<i64>>(0))?
                {
                    // By number, as everyone who locks several.
                    for code in [id.min(base), id.max(base)] {
                        lock::row(db, table, code)?;
                    }
                }
                PRODUCT_VERSION
            }
            _ => "version",
        };
        lock::row(db, table, id)?;
        let sql = format!("SELECT {shown} FROM {table} WHERE id = $1");
        let version = db
            .query_opt(&sql, [id], |row| row.get(0))?
            .ok_or_else(ApiError::not_found)?;
        let mut replaced = Self {
            table,
            id,
            version,
            stale: version != seen,
            before: Value::Null,
        };
        replaced.before = replaced.content(db)?;
        Ok(replaced)
    }

    /// Comes after the change. Refuses to undo what the person has not seen, unless it already
    /// was what they want, as when the same change is sent again after a lost answer. Gives what
    /// changed, field by field.
    pub fn changes(&self, db: &Connection) -> ApiResult<Value> {
        let after = self.content(db)?;
        if self.stale && self.before != after {
            self.require_current()?;
        }
        Ok(activity::differences(&self.before, &after))
    }

    pub fn require_current(&self) -> ApiResult<()> {
        if self.stale {
            return Err(
                ApiError::conflict("changed_since").with(json!({ "version": self.version }))
            );
        }
        Ok(())
    }

    /// The same, and writes down what the person did, if anything changed.
    pub fn finish(self, db: &Connection, session: &Session, did: Did) -> ApiResult<()> {
        match self.changes(db)? {
            Value::Object(changes) if changes.is_empty() => activity::nothing_new(db),
            changes => did.of(self.id).with("changes", changes).save(db, session)?,
        }
        Ok(())
    }

    /// All that the request can replace.
    fn content(&self, db: &Connection) -> ApiResult<Value> {
        let beside = match self.table {
            "users" => {
                "JSONB_BUILD_OBJECT('shops', (SELECT JSONB_AGG(s.code ORDER BY s.id)
                     FROM user_shops j JOIN shops s ON s.id = j.shop_id WHERE j.user_id = t.id),
                 'badges', (SELECT JSONB_AGG(p.name || ' (' || p.id || ')' ORDER BY b.place, b.id)
                     FROM user_badges b JOIN people p ON p.id = b.person_id WHERE b.user_id = t.id))"
            }
            "products" => {
                "JSONB_BUILD_OBJECT('prices', (SELECT JSONB_OBJECT_AGG(level, price_cents)
                     FROM prices WHERE product_id = t.id))"
            }
            "orders" => {
                "JSONB_BUILD_OBJECT('sales', (SELECT JSONB_AGG(s.number ORDER BY s.id)
                     FROM order_sales j JOIN sales s ON s.id = j.sale_id WHERE j.order_id = t.id))"
            }
            _ => "'{}'",
        };
        let sql = format!(
            "SELECT (TO_JSONB(t) - 'version' || {beside})::TEXT
             FROM {} t WHERE id = $1",
            self.table
        );
        let text: String = db.query_one(&sql, [self.id], |row| row.get(0))?;
        serde_json::from_str(&text).map_err(ApiError::internal)
    }
}

/// Refuses to act on a number that is no longer so. The answer has the one that is.
pub fn still(code: &'static str, field: &str, seen: i64, now: i64) -> ApiResult<()> {
    match seen == now {
        true => Ok(()),
        false => Err(ApiError::conflict(code).with(json!({ field: now }))),
    }
}

pub fn parse<T: DeserializeOwned>(body: &Value) -> ApiResult<T> {
    T::deserialize(body)
        .map_err(|error| ApiError::invalid("invalid_request").with(error.to_string().into()))
}
