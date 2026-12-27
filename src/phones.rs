//! Phones that lie in a shop and stay signed in.
//!
//! A phone is an account of its own that nobody can sign in to with a password, so whatever it
//! saves names the phone. It belongs to one shop, may do only what it was given, and opens no
//! route but those in `ROUTES`. Whoever finds or steals one cannot read a report, a price or a
//! cost with it, and it is switched off from the list.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::{self, Session};
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::parties::required;
use crate::rights::{Right, Rights};

/// A phone that nobody used for so long has to be added again.
pub const LASTS: i64 = 30 * 24 * 60 * 60;
/// How exactly it is known when a phone was last used. Not each request has to save it.
pub const SEEN_EVERY: i64 = 60 * 60;
/// How long the code for a new phone works.
const CODE_LASTS: i64 = 10 * 60;

/// What a phone can be given. None of it shows costs, profit or what somebody owes.
const GIVEN: [Right; 5] = [
    Right::RecordAttendance,
    Right::ReceiveGoods,
    Right::EnterExpenses,
    Right::AddCustomers,
    // Of all that this opens, `ROUTES` has only the payments noted without a sale.
    Right::CollectDebts,
];

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const PUT: Method = Method::PUT;

/// All that a phone may ask for. Each route still checks what this phone was given.
const ROUTES: &[(Method, &str)] = &[
    (GET, "/me"),
    (GET, "/sides"),
    (POST, "/sides/heard"),
    (POST, "/copied"),
    (POST, "/attendance/look"),
    (POST, "/attendance/scan"),
    (POST, "/attendance/late"),
    (GET, "/attendance/today"),
    (GET, "/arrivals"),
    (POST, "/arrivals"),
    (POST, "/arrivals/{id}/cancel"),
    (GET, "/owed-goods"),
    (POST, "/owed-goods"),
    (PUT, "/owed-goods/{id}"),
    (POST, "/owed-goods/{id}/deliver"),
    (POST, "/owed-goods/{id}/cancel"),
    (GET, "/expenses"),
    (POST, "/expenses"),
    (GET, "/expenses/categories"),
    (POST, "/expenses/{id}/void"),
    (GET, "/payment-methods"),
    (GET, "/noted-payments"),
    (POST, "/noted-payments"),
    (GET, "/noted-payments/{id}"),
    (POST, "/noted-payments/{id}/void"),
    // Only customers, never suppliers.
    (GET, "/parties/customers"),
    (POST, "/parties/customers"),
    // Of what a phone enters, `photos::list` looks at that.
    (GET, "/photos"),
    (POST, "/photos"),
    (GET, "/photos/{id}"),
    (GET, "/photos/{id}/small"),
];

/// Whether any phone may ask for this.
pub fn may_ask(method: &Method, path: &str) -> bool {
    let number = |part: &&str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let parts: Vec<&str> = (path.split('/'))
        .map(|part| if number(&part) { "{id}" } else { part })
        .collect();
    let route = parts.join("/");
    (ROUTES.iter()).any(|(known, at)| known == method && *at == route)
}

fn manager(session: &Session) -> ApiResult<()> {
    session.require(Right::ManagePeople)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPhone {
    name: String,
    shop_id: Option<i64>,
    #[serde(default = "yes")]
    can_record_attendance: bool,
    #[serde(default = "yes")]
    can_receive_goods: bool,
    #[serde(default = "yes")]
    can_enter_expenses: bool,
    #[serde(default = "yes")]
    can_add_customers: bool,
    #[serde(default = "yes")]
    can_collect_debts: bool,
}

fn yes() -> bool {
    true
}

/// Puts a phone on the list, and gives the code that it takes to begin. Nobody can give a phone
/// what they may not do themselves.
pub async fn add(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewPhone>,
) -> ApiResult<Json<Value>> {
    // As the names of staff, or it could look like one of them.
    let name = required(&input.name, "name_required")?.to_lowercase();
    let code = auth::new_token()?;
    let hash = auth::token_hash(&code);
    let wanted = [
        input.can_record_attendance,
        input.can_receive_goods,
        input.can_enter_expenses,
        input.can_add_customers,
        input.can_collect_debts,
    ];
    let given: Vec<Right> = (GIVEN.into_iter().zip(wanted))
        .filter_map(|(right, wanted)| wanted.then_some(right))
        .collect();
    let id = app
        .write_as(session, move |db, session| {
            manager(session)?;
            let shop = session.readable_shop(input.shop_id)?;
            for right in &given {
                session.require(*right)?;
            }
            // No password fits this one.
            let id = db.insert(
                "INSERT INTO users (username, password_hash, role, phone)
                 VALUES ($1, '', 'staff', true) RETURNING id",
                [&name],
            )?;
            crate::admin::save_rights(db, id, &Rights::only(&given))?;
            db.execute(
                "INSERT INTO phones (user_id, shop_id, added_by, added_at, code_hash, code_until)
                 VALUES ($1, $2, $3, $4, $5, $6)",
                params![id, shop, session.user_id, clock::now(), hash, code_ends()],
            )?;
            Did::new("phone")
                .of(id)
                .at(shop)
                .numbered(&name)
                .save(db, session)?;
            Ok(id)
        })
        .await?;
    Ok(Json(json!({ "id": id, "code": code })))
}

fn code_ends() -> i64 {
    clock::now() + CODE_LASTS
}

#[derive(Deserialize)]
pub struct Which {
    shop_id: Option<i64>,
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(which): Query<Which>,
) -> ApiResult<Json<Value>> {
    manager(&session)?;
    app.db
        .read(move |db| {
            let shop = session.shop_or_all(which.shop_id)?;
            let sql = format!(
                "SELECT p.user_id AS id, u.username AS name, p.shop_id, s.name AS shop,
                        a.username AS added_by, p.added_at, p.seen_at,
                        CASE WHEN NOT u.active THEN 'off'
                             WHEN p.key_hash IS NULL THEN 'new'
                             WHEN p.seen_at <= $2 THEN 'unused' ELSE 'on' END AS status,
                        COALESCE(p.code_until > $3, false) AS code_waits, {}
                 FROM phones p JOIN users u ON u.id = p.user_id JOIN shops s ON s.id = p.shop_id
                 JOIN users a ON a.id = p.added_by
                 WHERE $1::BIGINT IS NULL OR p.shop_id = $1
                 ORDER BY u.active DESC, p.user_id DESC LIMIT 200",
                GIVEN.map(|right| format!("u.{}", right.name())).join(", ")
            );
            let now = clock::now();
            let rows: Vec<Value> = db.query(&sql, params![shop, now - LASTS, now], object)?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// Locks a phone, which must be in a shop of the caller. Gives its shop.
fn theirs(db: &Connection, session: &Session, id: i64) -> ApiResult<i64> {
    lock::row(db, "users", id)?;
    let shop: Option<i64> = db.query_opt(
        "SELECT shop_id FROM phones WHERE user_id = $1",
        [id],
        |row| row.get(0),
    )?;
    let shop = shop.ok_or_else(ApiError::not_found)?;
    session
        .readable_shop(Some(shop))
        .map_err(|_| ApiError::not_found())
}

/// A code for a phone that is on the list: the first one ran out, the phone lost its key, or
/// another phone takes its place. The phone that has the key now works until the code is used.
pub async fn new_code(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let code = auth::new_token()?;
    let hash = auth::token_hash(&code);
    app.write_as(session, move |db, session| {
        manager(session)?;
        let shop = theirs(db, session, id)?;
        // The phone keeps what it was given, so whoever lets it begin again needs that too.
        let sql = format!(
            "SELECT active, {} FROM users WHERE id = $1",
            *crate::rights::COLUMNS
        );
        let (active, rights) = db.query_one(&sql, [id], |row| {
            Ok((row.get::<bool>(0)?, Rights::from_row(row, 1)?))
        })?;
        if !active {
            return Err(ApiError::conflict("not_open"));
        }
        for right in GIVEN.into_iter().filter(|right| rights.has(*right)) {
            session.require(right)?;
        }
        db.execute(
            "UPDATE phones SET code_hash = $2, code_until = $3 WHERE user_id = $1",
            params![id, hash, code_ends()],
        )?;
        Did::new("phone_code")
            .of(id)
            .at(shop)
            .called(Name::User(id))
            .save(db, session)
    })
    .await?;
    Ok(Json(json!({ "id": id, "code": code })))
}

/// Switches a phone off for good. What it is sending right now is either saved before this
/// answers, or not at all. Its name is free for the one that takes its place.
pub async fn end(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        manager(session)?;
        let shop = theirs(db, session, id)?;
        db.execute(
            "UPDATE phones SET key_hash = NULL, code_hash = NULL, code_until = NULL
             WHERE user_id = $1",
            [id],
        )?;
        let ended = db.execute(
            // Whatever others are called, a phone can always be switched off.
            "UPDATE users u SET active = false, username = u.username || ' #' || u.id
                 || CASE WHEN EXISTS (SELECT 1 FROM users
                         WHERE username = u.username || ' #' || u.id)
                    THEN ' ' || $2::BIGINT ELSE '' END
             WHERE id = $1 AND active",
            params![id, clock::now()],
        )?;
        match ended {
            0 => activity::nothing_new(db),
            _ => Did::new("phone_end")
                .of(id)
                .at(shop)
                .called(Name::User(id))
                .save(db, session)?,
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Begin {
    code: String,
    /// The phone makes its key itself. So when the answer gets lost, it can ask again.
    key: String,
}

/// A phone begins with the code from the screen. The code works once, and the phone that had
/// this place before stops.
pub async fn begin(State(app): State<App>, Json(input): Json<Begin>) -> ApiResult<Json<Value>> {
    let long = input.key.len() == 64 && input.key.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !long {
        return Err(ApiError::invalid("invalid_request"));
    }
    let code = auth::token_hash(input.code.trim());
    let key = auth::token_hash(&input.key);
    app.db
        .write(move |db| {
            activity::told(db, || {
                let now = clock::now();
                // When a phone asks twice at once, the second waits here for the first, and then
                // finds the code used. It must not take away the key that the first one set.
                let place: Option<i64> = db.query_opt(
                    "SELECT user_id FROM phones WHERE code_hash = $1 AND code_until > $2 FOR UPDATE",
                    params![code, now],
                    |row| row.get(0),
                )?;
                // A phone keeps its key when it moves to another place, and leaves the old one.
                db.execute(
                    "UPDATE phones SET key_hash = NULL WHERE key_hash = $2 AND EXISTS (
                         SELECT 1 FROM users WHERE id = $1 AND active)",
                    params![place, key],
                )?;
                let begun = db.query_opt(
                    "UPDATE phones p SET key_hash = $2, seen_at = $3, code_hash = NULL,
                                         code_until = NULL
                     FROM users u
                     WHERE p.user_id = $1 AND u.id = p.user_id AND u.active
                     RETURNING p.user_id, p.shop_id",
                    params![place, key, now],
                    |row| Ok((row.get::<i64>(0)?, row.get::<i64>(1)?)),
                )?;
                match begun {
                    Some((id, shop)) => Did::new("phone_start")
                        .of(id)
                        .called(Name::User(id))
                        .save_for(db, id, Some(shop))?,
                    None => activity::nothing_new(db),
                }
                db.query_opt(
                    "SELECT p.user_id AS id, u.username AS name, p.shop_id FROM phones p
                     JOIN users u ON u.id = p.user_id WHERE p.key_hash = $1 AND u.active AND p.seen_at > $2",
                    params![key, now - LASTS],
                    object,
                )?
                .map(Json)
                .ok_or_else(|| ApiError::invalid("unknown_code"))
            })
        })
        .await
}
