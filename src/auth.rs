use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::App;
use crate::clock;
use crate::error::{ApiError, ApiResult};

const SESSION_SECONDS: i64 = 16 * 60 * 60;
const FAILURES_BEFORE_LOCK: i64 = 5;
const LOCK_SECONDS: i64 = 60;
const MIN_PASSWORD: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Owner,
    Staff,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub user_id: i64,
    pub role: Role,
    pub can_change_prices: bool,
    pub can_type_prices: bool,
    shop_id: Option<i64>,
}

impl Session {
    /// The owner's rights, for jobs run on the server itself.
    pub fn owner(db: &Connection) -> ApiResult<Self> {
        Ok(Self {
            user_id: db.query_row("SELECT id FROM users WHERE role = 'owner'", [], |row| {
                row.get(0)
            })?,
            role: Role::Owner,
            can_change_prices: true,
            can_type_prices: true,
            shop_id: None,
        })
    }

    pub fn is_owner(&self) -> bool {
        self.role == Role::Owner
    }

    pub fn require_owner(&self) -> ApiResult<()> {
        if self.is_owner() {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }

    /// The shop this session posts vouchers for.
    pub fn shop(&self) -> ApiResult<i64> {
        self.shop_id
            .ok_or_else(|| ApiError::invalid("choose_a_shop"))
    }

    /// The shop to read. Only the owner may name a different one.
    pub fn readable_shop(&self, requested: Option<i64>) -> ApiResult<i64> {
        match requested {
            Some(shop) if self.is_owner() || self.shop_id == Some(shop) => Ok(shop),
            Some(_) => Err(ApiError::forbidden()),
            None => self.shop(),
        }
    }

    /// Earliest voucher date this session may see in `shop`.
    pub fn earliest_visible(&self, db: &Connection, shop: i64) -> ApiResult<String> {
        if self.is_owner() {
            return Ok("0000-01-01".into());
        }
        let days = db
            .prepare_cached("SELECT history_days FROM shops WHERE id = ?1")?
            .query_row([shop], |row| row.get(0))?;
        Ok(clock::window_start(days))
    }
}

impl FromRequestParts<App> for Session {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        let hash = token_hash(bearer(parts)?);
        app.db
            .read(move |db| {
                db.prepare_cached(
                    "SELECT u.id, u.role, u.can_change_prices, u.can_type_prices, s.shop_id
                     FROM sessions s JOIN users u ON u.id = s.user_id
                     WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.active = 1
                       AND (u.role = 'owner' OR EXISTS (
                           SELECT 1 FROM user_shops a
                           WHERE a.user_id = u.id AND a.shop_id = s.shop_id))",
                )?
                .query_row(params![hash, clock::now()], |row| {
                    let role: String = row.get(1)?;
                    Ok(Session {
                        user_id: row.get(0)?,
                        role: if role == "owner" {
                            Role::Owner
                        } else {
                            Role::Staff
                        },
                        can_change_prices: role == "owner" || row.get(2)?,
                        can_type_prices: role == "owner" || row.get(3)?,
                        shop_id: row.get(4)?,
                    })
                })
                .optional()?
                .ok_or_else(ApiError::unauthorized)
            })
            .await
    }
}

fn bearer(parts: &Parts) -> ApiResult<&str> {
    parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(ApiError::unauthorized)
}

fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token))
}

fn random<const N: usize>() -> ApiResult<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(ApiError::internal)?;
    Ok(bytes)
}

/// OWASP's low-memory Argon2id setting: 7 MiB per check.
fn hasher() -> Argon2<'static> {
    let params = Params::new(7168, 5, 1, None).expect("constant parameters are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

pub fn hash_password(password: &str) -> ApiResult<String> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(ApiError::invalid("password_too_short"));
    }
    let salt = SaltString::encode_b64(&random::<16>()?).map_err(ApiError::internal)?;
    hasher()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(ApiError::internal)
}

pub fn password_matches(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored)
        .is_ok_and(|hash| hasher().verify_password(password.as_bytes(), &hash).is_ok())
}

#[derive(Deserialize)]
pub struct Login {
    username: String,
    password: String,
    shop_id: Option<i64>,
}

struct Account {
    id: i64,
    hash: String,
    owner: bool,
}

pub async fn login(State(app): State<App>, Json(input): Json<Login>) -> ApiResult<Json<Value>> {
    // One password check at a time keeps memory flat when every shop opens at once.
    let _turn = app.logins.acquire().await.map_err(ApiError::internal)?;

    let username = input.username.clone();
    // The attempt is counted before the slow check, so parallel guesses cannot skip the lock.
    let account = app
        .db
        .write(move |db| {
            let found = db
                .query_row(
                    "SELECT id, password_hash, role, locked_until FROM users
                     WHERE username = ?1 AND active = 1",
                    [&username],
                    |row| {
                        let role: String = row.get(2)?;
                        let account = Account {
                            id: row.get(0)?,
                            hash: row.get(1)?,
                            owner: role == "owner",
                        };
                        Ok((account, row.get::<_, i64>(3)?))
                    },
                )
                .optional()?;
            let Some((account, locked_until)) = found else {
                return Ok(None);
            };
            if locked_until > clock::now() {
                return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "try_again_later"));
            }
            db.execute(
                "UPDATE users SET
                     locked_until = CASE WHEN failed_logins + 1 >= ?2 THEN ?3 ELSE 0 END,
                     failed_logins = CASE WHEN failed_logins + 1 >= ?2 THEN 0 ELSE failed_logins + 1 END
                 WHERE id = ?1",
                params![account.id, FAILURES_BEFORE_LOCK, clock::now() + LOCK_SECONDS],
            )?;
            Ok(Some(account))
        })
        .await?;

    let stored = account.as_ref().map_or_else(
        || app.decoy_hash.to_string(),
        |account| account.hash.clone(),
    );
    let password = input.password;
    let matches = tokio::task::spawn_blocking(move || password_matches(&password, &stored))
        .await
        .map_err(ApiError::internal)?;
    let Some(account) = account.filter(|_| matches) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "wrong_login"));
    };

    let token = hex::encode(random::<32>()?);
    let hash = token_hash(&token);
    let requested = input.shop_id;
    let shop_id = app
        .db
        .write(move |db| {
            db.execute(
                "UPDATE users SET failed_logins = 0, locked_until = 0 WHERE id = ?1",
                [account.id],
            )?;
            let shop_id = choose_shop(db, &account, requested)?;
            db.execute(
                "DELETE FROM sessions WHERE expires_at <= ?1",
                [clock::now()],
            )?;
            db.execute(
                "INSERT INTO sessions (token_hash, user_id, shop_id, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![hash, account.id, shop_id, clock::now() + SESSION_SECONDS],
            )?;
            Ok(shop_id)
        })
        .await?;
    Ok(Json(json!({ "token": token, "shop_id": shop_id })))
}

/// Staff can move between shops, so the shop belongs to the session, not the person.
fn choose_shop(
    db: &Connection,
    account: &Account,
    requested: Option<i64>,
) -> ApiResult<Option<i64>> {
    if account.owner {
        return Ok(requested);
    }
    let shops = db
        .prepare("SELECT shop_id FROM user_shops WHERE user_id = ?1 ORDER BY shop_id")?
        .query_map([account.id], |row| row.get(0))?
        .collect::<Result<Vec<i64>, _>>()?;
    match (requested, shops.as_slice()) {
        (Some(shop), allowed) if allowed.contains(&shop) => Ok(Some(shop)),
        (Some(_), _) | (None, []) => Err(ApiError::forbidden()),
        (None, [only]) => Ok(Some(*only)),
        (None, _) => Err(ApiError::invalid("choose_a_shop").with(json!({ "shop_ids": shops }))),
    }
}

pub async fn me(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let username: String = db.query_row(
                "SELECT username FROM users WHERE id = ?1",
                [session.user_id],
                |row| row.get(0),
            )?;
            Ok(Json(json!({
                "user_id": session.user_id,
                "username": username,
                "owner": session.is_owner(),
                "shop_id": session.shop_id,
                "can_change_prices": session.can_change_prices,
                "can_type_prices": session.can_type_prices,
            })))
        })
        .await
}

pub async fn logout(State(app): State<App>, parts: Parts) -> ApiResult<StatusCode> {
    let hash = token_hash(bearer(&parts)?);
    app.db
        .write(move |db| {
            db.execute("DELETE FROM sessions WHERE token_hash = ?1", [hash])?;
            Ok(StatusCode::NO_CONTENT)
        })
        .await
}
