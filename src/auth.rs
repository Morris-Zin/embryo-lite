use std::net::IpAddr;
use std::sync::LazyLock;

use crate::db::{self, Asked, Connection, Row, params};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::App;
use crate::activity::{self, Did};
use crate::clock;
use crate::connect;
use crate::error::{ApiError, ApiResult};
use crate::guesses::Client;
use crate::phones;
use crate::rights::{self, Right, Rights};
use crate::text;

pub(crate) const SESSION_SECONDS: i64 = 16 * 60 * 60;
const MIN_PASSWORD: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Owner,
    Staff,
}

/// Lets one person's sales in one shop on one day be recorded later. See `offline`.
pub struct Pass {
    pub id: i64,
    /// What the numbers on the slips begin with.
    pub number: String,
    pub date: String,
    pub created_at: i64,
    /// Whether the person may still sign in at this shop.
    pub active_here: bool,
}

#[derive(Clone)]
pub struct Session {
    pub user_id: i64,
    pub role: Role,
    rights: Rights,
    shop_id: Option<i64>,
    token_hash: String,
    /// The connection of an AI assistant that asks for this person. See `agents`.
    pub agent: Option<i64>,
    /// A phone of the shop, not a person. See `phones`.
    pub phone: bool,
}

impl Session {
    /// Whoever signed in where this pass was given out, with the rights they have now, and even
    /// if they left meanwhile. Only for sales that took place already.
    pub fn of_pass(db: &Connection, token: &str) -> ApiResult<(Self, Pass)> {
        static SELECT: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT u.id, u.role, p.shop_id,
                        u.active AND (u.role = 'owner' OR EXISTS (
                            SELECT 1 FROM user_shops m WHERE m.user_id = u.id AND m.shop_id = p.shop_id)),
                        p.id, p.number, p.business_date,
                        p.created_at, {}
                 FROM offline_passes p JOIN users u ON u.id = p.user_id WHERE p.token_hash = $1",
                *rights::COLUMNS
            )
        });
        db.query_opt(&SELECT, [token_hash(token)], |row| {
            let role: String = row.get(1)?;
            let owner = role == "owner";
            let session = Session {
                user_id: row.get(0)?,
                role: if owner { Role::Owner } else { Role::Staff },
                rights: match owner {
                    true => Rights::every(),
                    false => Rights::from_row(row, 8)?,
                },
                shop_id: Some(row.get(2)?),
                // It opens nothing else.
                token_hash: String::new(),
                agent: None,
                phone: false,
            };
            let pass = Pass {
                active_here: row.get(3)?,
                id: row.get(4)?,
                number: row.get(5)?,
                date: row.get(6)?,
                created_at: row.get(7)?,
            };
            Ok((session, pass))
        })?
        .ok_or_else(ApiError::unauthorized)
    }

    /// The owner's rights, for jobs run on the server itself.
    pub fn owner(db: &Connection) -> ApiResult<Self> {
        Ok(Self {
            user_id: db.query_one("SELECT id FROM users WHERE role = 'owner'", (), |row| {
                row.get(0)
            })?,
            role: Role::Owner,
            rights: Rights::every(),
            shop_id: None,
            token_hash: String::new(),
            agent: None,
            phone: false,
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

    pub fn may(&self, right: Right) -> bool {
        self.rights.has(right)
    }

    pub fn require(&self, right: Right) -> ApiResult<()> {
        match self.may(right) {
            true => Ok(()),
            false => Err(ApiError::missing_right(right.name())),
        }
    }

    /// The same person with these rights too, for something that another right allows.
    pub fn with(&self, rights: &[Right]) -> Self {
        let mut session = self.clone();
        session.rights.give(rights);
        session
    }

    /// Who posts what `asker` asked for in `shop` and this person allows: the voucher is the
    /// asker's, and what it may do depends on whoever allows it.
    pub fn allowing(&self, asker: i64, shop: i64) -> Self {
        Self {
            user_id: asker,
            shop_id: Some(shop),
            ..self.clone()
        }
    }

    /// Whose vouchers this person may see: everyone's, or only their own.
    pub fn only_own(&self, everyones: bool) -> Option<i64> {
        (!everyones).then_some(self.user_id)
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

    /// The shop of a list. `None` is every shop, for an owner who signed in without one and
    /// names none.
    pub fn shop_or_all(&self, requested: Option<i64>) -> ApiResult<Option<i64>> {
        match (requested, self.shop_id) {
            (None, None) if self.is_owner() => Ok(None),
            _ => self.readable_shop(requested).map(Some),
        }
    }

    /// Earliest voucher date this session may see in `shop`.
    pub fn earliest_visible(&self, db: &Connection, shop: i64) -> ApiResult<String> {
        if self.is_owner() {
            return Ok(clock::FIRST_DAY.into());
        }
        let days = db.query_one(
            "SELECT history_days FROM shops WHERE id = $1",
            [shop],
            |row| row.get(0),
        )?;
        Ok(clock::window_start(days))
    }
}

/// Whoever sent a request, before anybody looked who it is. Work that happens all the time asks
/// for the session together with its first question, which saves a trip to the database.
#[derive(Clone)]
pub enum Caller {
    Token(String),
    /// The key of a phone, for a route that phones may ask.
    Phone(String),
    /// Known already, because an assistant asks.
    Known(Session),
}

pub enum AskedSession<'a> {
    Coming(Asked<'a, Session>, String),
    Known(Session),
}

impl Caller {
    pub fn is_agent(&self) -> bool {
        matches!(self, Self::Known(_))
    }

    /// Looks who it is before anything else.
    pub async fn session(self, app: &App) -> ApiResult<Session> {
        match self {
            Self::Known(session) => Ok(session),
            caller => app.db.look_up(move |db| caller.ask(db)?.done()).await,
        }
    }

    /// Someone unknown hears only that, not what else was wrong with their request.
    pub async fn refusal(self, app: &App, error: ApiError) -> ApiError {
        if !error.status.is_client_error() {
            return error;
        }
        match self.session(app).await {
            Err(unknown) if unknown.status == StatusCode::UNAUTHORIZED => unknown,
            _ => error,
        }
    }

    pub fn ask<'a>(&self, db: &'a Connection) -> ApiResult<AskedSession<'a>> {
        Ok(match self {
            Self::Token(hash) => AskedSession::Coming(Session::ask(db, hash)?, hash.clone()),
            Self::Phone(hash) => AskedSession::Coming(Session::ask_phone(db, hash)?, hash.clone()),
            Self::Known(session) => AskedSession::Known(session.clone()),
        })
    }
}

impl AskedSession<'_> {
    /// Nothing may be shown before this has said who asks.
    pub fn done(self) -> ApiResult<Session> {
        match self {
            Self::Coming(asked, token_hash) => {
                let session = asked.all()?.pop().ok_or_else(ApiError::unauthorized)?;
                Ok(Session {
                    token_hash,
                    ..session
                })
            }
            Self::Known(session) => Ok(session),
        }
    }
}

impl Session {
    pub(crate) fn load(db: &Connection, token_hash: String) -> ApiResult<Self> {
        AskedSession::Coming(Self::ask(db, &token_hash)?, token_hash).done()
    }

    fn token_query(with_name: bool) -> String {
        let name = if with_name { "u.username, " } else { "" };
        format!(
            "SELECT {name}u.id, u.role, s.shop_id, {}
             FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = $1 AND s.expires_at > $2 AND u.active
               AND (u.role = 'owner' OR EXISTS (
                   SELECT 1 FROM user_shops a WHERE a.user_id = u.id AND a.shop_id = s.shop_id))",
            *rights::COLUMNS
        )
    }

    fn token_row(row: &Row, first: usize) -> db::Result<Self> {
        let owner = row.text(first + 1)? == "owner";
        Ok(Session {
            user_id: row.get(first)?,
            role: if owner { Role::Owner } else { Role::Staff },
            rights: match owner {
                true => Rights::every(),
                false => Rights::from_row(row, first + 3)?,
            },
            shop_id: row.get(first + 2)?,
            token_hash: String::new(),
            agent: None,
            phone: false,
        })
    }

    /// The session without its token.
    fn ask<'a>(db: &'a Connection, token_hash: &str) -> ApiResult<Asked<'a, Self>> {
        static SELECT: LazyLock<String> = LazyLock::new(|| Session::token_query(false));
        Ok(db.ask(&SELECT, params![token_hash, clock::now()], |row| {
            Self::token_row(row, 0)
        })?)
    }

    /// The account of a phone, without its key.
    fn ask_phone<'a>(db: &'a Connection, key_hash: &str) -> ApiResult<Asked<'a, Self>> {
        static SELECT: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT u.id, p.shop_id, {} FROM phones p JOIN users u ON u.id = p.user_id
                 WHERE p.key_hash = $1 AND p.seen_at > $2 AND u.active",
                *rights::COLUMNS
            )
        });
        let since = clock::now() - phones::LASTS;
        Ok(db.ask(&SELECT, params![key_hash, since], |row| {
            Ok(Session {
                user_id: row.get(0)?,
                role: Role::Staff,
                rights: Rights::from_row(row, 2)?,
                shop_id: Some(row.get(1)?),
                token_hash: String::new(),
                agent: None,
                phone: true,
            })
        })?)
    }

    /// Whoever switches this phone off waits for what it is saving now, and what comes later
    /// is refused.
    fn hold_phone(&self, db: &Connection) -> ApiResult<()> {
        let now = clock::now();
        db.execute(
            "UPDATE phones SET seen_at = $2 WHERE key_hash = $1 AND seen_at <= $3",
            params![self.token_hash, now, now - phones::SEEN_EVERY],
        )?;
        let sql = "SELECT 1 FROM phones WHERE key_hash = $1 FOR SHARE";
        match db.exists(sql, [&self.token_hash])? {
            true => Ok(()),
            false => Err(ApiError::unauthorized()),
        }
    }

    /// An assistant that asks for a person. It never has more rights than that person has now.
    pub fn of_agent(db: &Connection, token_hash: String) -> ApiResult<(Self, Agent)> {
        static SELECT: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT u.id, u.role, t.shop_id, a.id, a.name, a.sees_vouchers, a.sees_money,
                        a.prepares, a.has_key, {}
                 FROM agent_tokens t JOIN agents a ON a.id = t.agent_id
                 JOIN users u ON u.id = a.user_id
                 WHERE t.token_hash = $1 AND t.expires_at > $2 AND a.expires_at > $2
                   AND a.ended_at IS NULL AND u.active
                   AND (u.role = 'owner' OR EXISTS (
                       SELECT 1 FROM user_shops m WHERE m.user_id = u.id AND m.shop_id = t.shop_id))",
                *rights::COLUMNS
            )
        });
        db.query_opt(&SELECT, params![token_hash, clock::now()], |row| {
            let role: String = row.get(1)?;
            let owner = role == "owner";
            let agent = Agent {
                id: row.get(3)?,
                name: row.get(4)?,
                sees_vouchers: row.get(5)?,
                sees_money: row.get(6)?,
                prepares: row.get(7)?,
            };
            let mut rights = match owner {
                true => Rights::every(),
                false => Rights::from_row(row, 9)?,
            };
            // A key for one shop stays in that shop. Whoever signs in also chooses one, but may
            // look at the others as in the shop app.
            let shop_id: Option<i64> = row.get(2)?;
            let one_shop = row.get(8)? && shop_id.is_some();
            if one_shop {
                rights.take_away(&[Right::SeeOtherShopsStock]);
            }
            if !agent.sees_vouchers {
                rights.take_away(&[Right::SeeAllVouchers, Right::SeeLedger]);
            }
            if !agent.sees_money {
                rights.take_away(&[
                    Right::SeeCosts,
                    Right::SeeTotals,
                    Right::SeeProfit,
                    Right::PaySuppliers,
                ]);
            }
            let session = Session {
                user_id: row.get(0)?,
                // The owner sees costs and profit without any right, so an assistant that may
                // not see them is never the owner.
                role: match owner && agent.sees_money && agent.sees_vouchers && !one_shop {
                    true => Role::Owner,
                    false => Role::Staff,
                },
                rights,
                shop_id,
                token_hash: token_hash.clone(),
                agent: Some(agent.id),
                phone: false,
            };
            Ok((session, agent))
        })?
        .ok_or_else(ApiError::unauthorized)
    }

    /// The same session with the rights it has now.
    pub(crate) fn again(&self, db: &Connection) -> ApiResult<Self> {
        if self.phone {
            // An expired one must not come back to life by being held.
            let caller = Caller::Phone(self.token_hash.clone());
            caller.ask(db)?.done()?;
            self.hold_phone(db)?;
            return caller.ask(db)?.done();
        }
        match self.agent {
            Some(_) => Self::of_agent(db, self.token_hash.clone()).map(|(session, _)| session),
            None => Self::load(db, self.token_hash.clone()),
        }
    }
}

/// What the owner lets one connection of an assistant do.
#[derive(Clone)]
pub struct Agent {
    pub id: i64,
    pub name: String,
    pub sees_vouchers: bool,
    pub sees_money: bool,
    pub prepares: bool,
}

impl App {
    /// Writes on behalf of a signed-in person. Their rights are read again inside the
    /// transaction, so losing access also stops a request that was already on its way.
    pub async fn write_as<T, F>(&self, session: Session, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection, &Session) -> ApiResult<T> + Send + 'static,
    {
        self.db
            .write(move |db| {
                let session = session.again(db)?;
                activity::told(db, || work(db, &session))
            })
            .await
    }
}

impl FromRequestParts<App> for Session {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        let caller = Caller::from_request_parts(parts, app).await?;
        caller.session(app).await
    }
}

impl FromRequestParts<App> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &App) -> Result<Self, ApiError> {
        // Only `agents` puts one here. Whatever a tool asks for, all it can change is what is
        // parked for a person to look at.
        if let Some(session) = parts.extensions.get::<Session>() {
            let parks = parts.method == Method::POST && parts.uri.path() == "/parked";
            return match parts.method == Method::GET || parks {
                true => Ok(Self::Known(session.clone())),
                false => Err(ApiError::forbidden()),
            };
        }
        if let Some(key) = secret(&parts.headers, "Phone ") {
            return match phones::may_ask(&parts.method, parts.uri.path()) {
                true => Ok(Self::Phone(token_hash(key))),
                false => Err(ApiError::forbidden()),
            };
        }
        Ok(Self::Token(token_hash(bearer(parts)?)))
    }
}

fn bearer(parts: &Parts) -> ApiResult<&str> {
    token_of(&parts.headers)
}

pub fn token_of(headers: &HeaderMap) -> ApiResult<&str> {
    secret(headers, "Bearer ").ok_or_else(ApiError::unauthorized)
}

pub fn secret<'a>(headers: &'a HeaderMap, sort: &str) -> Option<&'a str> {
    let value = headers.get(header::AUTHORIZATION)?;
    value.to_str().ok()?.strip_prefix(sort)
}

/// What is kept of a secret that is long and random.
pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token))
}

/// A scanner may add a space or a new line to what a badge says.
pub fn badge_hash(badge: &str) -> String {
    token_hash(badge.trim())
}

pub fn new_token() -> ApiResult<String> {
    Ok(hex::encode(random::<32>()?))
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

pub struct Account {
    pub id: i64,
    pub hash: String,
    owner: bool,
}

fn account(db: &Connection, username: &str) -> ApiResult<Option<Account>> {
    Ok(db.query_opt(
        "SELECT id, password_hash, role FROM users WHERE username = $1 AND active AND NOT phone",
        [username],
        |row| {
            let role: String = row.get(2)?;
            Ok(Account {
                id: row.get(0)?,
                hash: row.get(1)?,
                owner: role == "owner",
            })
        },
    )?)
}

/// Runs slow password work, one job at a time, so memory stays flat when every shop
/// opens at once. The turn is held until the work ends, even if the client leaves.
pub async fn password_job<T, F>(app: &App, work: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> ApiResult<T> + Send + 'static,
{
    let turn = app
        .password_turn
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        work()
    })
    .await
    .map_err(ApiError::internal)?
}

/// Whose name and password these are. Slows down whoever guesses.
pub async fn who_is(
    app: &App,
    client: IpAddr,
    username: &str,
    password: String,
) -> ApiResult<Account> {
    let username = text::clean(username).to_lowercase();
    let found = {
        let username = username.clone();
        app.db.read(move |db| account(db, &username)).await?
    };
    let stored = found.as_ref().map_or_else(
        || app.decoy_hash.to_string(),
        |account| account.hash.clone(),
    );
    let guesses = app.guesses.clone();
    let known = found.is_some();
    password_job(app, move || {
        guesses.check(client, &username, || {
            // Always does the slow work, so timing does not reveal which names exist.
            let matches = password_matches(&password, &stored);
            matches && known
        })
    })
    .await?;
    found.ok_or_else(ApiError::unauthorized)
}

pub async fn login(
    State(app): State<App>,
    Client(client): Client,
    Json(input): Json<Login>,
) -> ApiResult<Json<Value>> {
    let account = who_is(&app, client, &input.username, input.password).await?;
    let token = new_token()?;
    let hash = token_hash(&token);
    let requested = input.shop_id;
    let shop_id = app
        .db
        .write(move |db| {
            activity::told(db, || {
                let shop_id = choose_shop(db, &account, requested)?;
                db.execute(
                    "DELETE FROM sessions WHERE expires_at <= $1",
                    [clock::now()],
                )?;
                connect::tidy(db)?;
                // Re-checks the password hash, in case it changed while this login was running.
                let created = db.execute(
                    "INSERT INTO sessions (token_hash, user_id, shop_id, expires_at)
                     SELECT $1, id, $3::BIGINT, $4::BIGINT FROM users WHERE id = $2 AND active AND password_hash = $5
                     FOR SHARE",
                    params![
                        hash,
                        account.id,
                        shop_id,
                        clock::now() + SESSION_SECONDS,
                        account.hash
                    ],
                )?;
                if created == 0 {
                    return Err(ApiError::unauthorized());
                }
                Did::new("sign_in")
                    .with("how", "password")
                    .save_for(db, account.id, shop_id)?;
                Ok(shop_id)
            })
        })
        .await?;
    Ok(Json(json!({ "token": token, "shop_id": shop_id })))
}

/// Staff can move between shops, so the shop belongs to the session, not the person.
pub fn choose_shop(
    db: &Connection,
    account: &Account,
    requested: Option<i64>,
) -> ApiResult<Option<i64>> {
    if account.owner {
        return Ok(requested);
    }
    let shops = db.query(
        "SELECT shop_id FROM user_shops WHERE user_id = $1 ORDER BY shop_id",
        [account.id],
        |row| row.get(0),
    )?;
    match (requested, shops.as_slice()) {
        (Some(shop), allowed) if allowed.contains(&shop) => Ok(Some(shop)),
        (Some(_), _) | (None, []) => Err(ApiError::forbidden()),
        (None, [only]) => Ok(Some(*only)),
        (None, _) => Err(ApiError::invalid("choose_a_shop").with(json!({ "shop_ids": shops }))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destination {
    shop_id: Option<i64>,
}

/// Goes on in another shop without typing the password. The old token stops working, and the
/// new one lasts no longer than the old one would have.
pub async fn switch_shop(
    State(app): State<App>,
    session: Session,
    Json(input): Json<Destination>,
) -> ApiResult<Json<Value>> {
    let token = hex::encode(random::<32>()?);
    let hash = token_hash(&token);
    let shop_id = app
        .db
        .write(move |db| {
            activity::told(db, || {
                let account = Account {
                    id: session.user_id,
                    hash: String::new(),
                    owner: session.is_owner(),
                };
                let shop_id = choose_shop(db, &account, input.shop_id)?;
                // The same row, so whatever ends this person's sessions also ends this one.
                let moved = db.execute(
                    "UPDATE sessions SET token_hash = $2, shop_id = $3 WHERE token_hash = $1",
                    params![session.token_hash, hash, shop_id],
                )?;
                if moved == 0 {
                    return Err(ApiError::unauthorized());
                }
                Did::new("switch_shop").save_for(db, session.user_id, shop_id)?;
                Ok(shop_id)
            })
        })
        .await?;
    Ok(Json(json!({ "token": token, "shop_id": shop_id })))
}

pub async fn me(State(app): State<App>, caller: Caller) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let (session, username): (Session, String) = match &caller {
                Caller::Token(hash) => {
                    static SELECT: LazyLock<String> = LazyLock::new(|| Session::token_query(true));
                    db.query_opt(&SELECT, params![hash, clock::now()], |row| {
                        Ok((Session::token_row(row, 1)?, row.get(0)?))
                    })?
                    .ok_or_else(ApiError::unauthorized)?
                }
                _ => {
                    let session = caller.ask(db)?.done()?;
                    let username = db.query_one(
                        "SELECT username FROM users WHERE id = $1",
                        [session.user_id],
                        |row| row.get(0),
                    )?;
                    (session, username)
                }
            };
            let mut me = json!({
                "user_id": session.user_id,
                "username": username,
                "owner": session.is_owner(),
                "shop_id": session.shop_id,
                "today": clock::text(clock::today()),
            });
            session.rights.show(&mut me);
            Ok(Json(me))
        })
        .await
}

pub async fn logout(State(app): State<App>, parts: Parts) -> ApiResult<StatusCode> {
    let hash = token_hash(bearer(&parts)?);
    app.db
        .write(move |db| {
            activity::told(db, || {
                let ended: Option<(i64, Option<i64>)> = db.query_opt(
                    "DELETE FROM sessions WHERE token_hash = $1 RETURNING user_id, shop_id",
                    [&hash],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                match ended {
                    None => activity::nothing_new(db),
                    Some((user, shop)) => Did::new("sign_out").save_for(db, user, shop)?,
                }
                Ok(StatusCode::NO_CONTENT)
            })
        })
        .await
}
