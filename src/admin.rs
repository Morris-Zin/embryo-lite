//! Owner-only setup: shops, staff and stock corrections.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::{Session, hash_password, password_job, password_matches};
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::guesses::Client;
use crate::links::Holder;
use crate::money;
use crate::parties::required;
use crate::products::{self, Source};
use crate::text;
use crate::vouchers::{parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewShop {
    code: String,
    name: String,
    history_days: Option<i64>,
    default_price_level: Option<i64>,
    scan_asks_qty: Option<bool>,
}

impl NewShop {
    /// Code, name, history days, default price level and scan setting, all checked.
    fn checked(self) -> ApiResult<(String, String, i64, i64, bool)> {
        let days = self.history_days.unwrap_or(1);
        let level = self.default_price_level.unwrap_or(1);
        if !(1..=366).contains(&days) {
            return Err(ApiError::invalid("invalid_history_days"));
        }
        if !(1..=5).contains(&level) {
            return Err(ApiError::invalid("invalid_price_level"));
        }
        let code = text::code(&required(&self.code, "code_required")?).to_uppercase();
        let name = required(&self.name, "name_required")?;
        Ok((code, name, days, level, self.scan_asks_qty.unwrap_or(true)))
    }
}

pub async fn update_shop(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<NewShop>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    if input.history_days.is_none()
        || input.default_price_level.is_none()
        || input.scan_asks_qty.is_none()
    {
        return Err(ApiError::invalid("all_fields_required"));
    }
    let (code, name, days, level, asks) = input.checked()?;
    app.write_as(session, move |db, _| {
        // Old voucher numbers carry the code, so giving it away would repeat them.
        let in_use: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM counters c JOIN shops s ON s.id = c.shop_id
                                WHERE s.id = ?1 AND s.code <> ?2)",
            params![id, code],
            |row| row.get(0),
        )?;
        if in_use {
            return Err(ApiError::conflict("shop_code_in_use"));
        }
        let changed = db.execute(
            "UPDATE shops SET code = ?2, name = ?3, history_days = ?4, default_price_level = ?5,
                    scan_asks_qty = ?6
                 WHERE id = ?1",
            params![id, code, name, days, level, asks],
        )?;
        if changed == 0 {
            return Err(ApiError::not_found());
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn create_shop(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewShop>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let (code, name, days, level, asks) = input.checked()?;
    app.write_as(session, move |db, _| {
        db.execute(
            "INSERT INTO shops (code, name, history_days, default_price_level, scan_asks_qty)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            params![code, name, days, level, asks],
        )?;
        Ok(Json(json!({ "id": db.last_insert_rowid() })))
    })
    .await
}

pub async fn list_shops(State(app): State<App>, _: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(|db| {
            let rows: Vec<Value> = db
                .prepare_cached(
                    "SELECT id, code, name, history_days, default_price_level, scan_asks_qty
                     FROM shops ORDER BY id",
                )?
                .query_map([], |row| {
                    Ok(json!({
                        "id": row.get::<_, i64>(0)?,
                        "code": row.get::<_, String>(1)?,
                        "name": row.get::<_, String>(2)?,
                        "history_days": row.get::<_, i64>(3)?,
                        "default_price_level": row.get::<_, i64>(4)?,
                        "scan_asks_qty": row.get::<_, bool>(5)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewStaff {
    username: String,
    password: String,
    shop_ids: Vec<i64>,
    #[serde(default)]
    can_change_prices: bool,
    #[serde(default)]
    can_type_prices: bool,
    #[serde(default)]
    can_take_old_returns: bool,
    /// Left out: allowed.
    can_discount: Option<bool>,
}

pub async fn create_staff(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewStaff>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let username = required(&input.username, "username_required")?.to_lowercase();
    let password = input.password;
    let hash = password_job(&app, move || hash_password(&password)).await?;
    app.write_as(session, move |db, _| {
            db.execute(
                "INSERT INTO users (username, password_hash, role, can_change_prices, can_type_prices, can_take_old_returns, can_discount)
                 VALUES (?1, ?2, 'staff', ?3, ?4, ?5, ?6)",
                params![username, hash, input.can_change_prices, input.can_type_prices, input.can_take_old_returns,
                    input.can_discount.unwrap_or(true)],
            )?;
            let id = db.last_insert_rowid();
            for shop in BTreeSet::from_iter(input.shop_ids) {
                db.execute(
                    "INSERT INTO user_shops (user_id, shop_id) VALUES (?1, ?2)",
                    [id, shop],
                )?;
            }
            Ok(Json(json!({ "id": id })))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaffUpdate {
    user_id: i64,
    shop_ids: Vec<i64>,
    can_change_prices: bool,
    can_type_prices: bool,
    can_take_old_returns: bool,
    can_discount: bool,
    active: bool,
}

/// Replaces a staff member's shops and rights. Takes effect on their next request.
pub async fn update_staff(
    State(app): State<App>,
    session: Session,
    Json(input): Json<StaffUpdate>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.write_as(session, move |db, _| {
        let changed = db.execute(
            "UPDATE users SET can_change_prices = ?2, active = ?3, can_type_prices = ?4,
                     can_take_old_returns = ?5, can_discount = ?6 WHERE id = ?1 AND role = 'staff'",
            params![
                input.user_id,
                input.can_change_prices,
                input.active,
                input.can_type_prices,
                input.can_take_old_returns,
                input.can_discount
            ],
        )?;
        if changed == 0 {
            return Err(ApiError::not_found());
        }
        if !input.active {
            db.execute("DELETE FROM sessions WHERE user_id = ?1", [input.user_id])?;
        }
        db.execute("DELETE FROM user_shops WHERE user_id = ?1", [input.user_id])?;
        for shop in BTreeSet::from_iter(input.shop_ids) {
            db.execute(
                "INSERT INTO user_shops (user_id, shop_id) VALUES (?1, ?2)",
                [input.user_id, shop],
            )?;
        }
        Ok(Json(json!({ "id": input.user_id })))
    })
    .await
}

pub async fn list_staff(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(|db| {
            let mut staff: Vec<Value> = db
                .prepare(
                    "SELECT id, username, can_change_prices, can_type_prices, active, can_take_old_returns, can_discount
                     FROM users WHERE role = 'staff' ORDER BY username",
                )?
                .query_map([], |row| {
                    Ok(json!({
                        "id": row.get::<_, i64>(0)?,
                        "username": row.get::<_, String>(1)?,
                        "can_change_prices": row.get::<_, bool>(2)?,
                        "can_type_prices": row.get::<_, bool>(3)?,
                        "active": row.get::<_, bool>(4)?,
                        "can_take_old_returns": row.get::<_, bool>(5)?,
                        "can_discount": row.get::<_, bool>(6)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            for person in &mut staff {
                let shops: Vec<i64> = db
                    .prepare_cached(
                        "SELECT shop_id FROM user_shops WHERE user_id = ?1 ORDER BY shop_id",
                    )?
                    .query_map([person["id"].as_i64()], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                person["shop_ids"] = json!(shops);
            }
            Ok(Json(json!(staff)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPassword {
    /// Left out: the caller's own password.
    user_id: Option<i64>,
    /// Needed when changing your own password.
    current_password: Option<String>,
    password: String,
}

/// Changes a password and signs that person out everywhere.
pub async fn set_password(
    State(app): State<App>,
    session: Session,
    Client(client): Client,
    Json(input): Json<NewPassword>,
) -> ApiResult<Json<Value>> {
    let user = input.user_id.unwrap_or(session.user_id);
    let own = user == session.user_id;
    if !own {
        session.require_owner()?;
    }
    let (username, stored): (String, String) = app
        .db
        .read(move |db| {
            db.query_row(
                "SELECT username, password_hash FROM users WHERE id = ?1",
                [user],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(ApiError::not_found)
        })
        .await?;
    let guesses = app.guesses.clone();
    let hash = password_job(&app, move || {
        if own {
            let current = input.current_password.unwrap_or_default();
            guesses.check(client, &username, || password_matches(&current, &stored))?;
        }
        hash_password(&input.password)
    })
    .await?;
    app.write_as(session, move |db, _| {
        store_password(db, user, &hash)?;
        Ok(Json(json!({ "user_id": user })))
    })
    .await
}

fn store_password(db: &Connection, user: i64, hash: &str) -> ApiResult<()> {
    db.execute(
        "UPDATE users SET password_hash = ?2 WHERE id = ?1",
        params![user, hash],
    )?;
    db.execute("DELETE FROM sessions WHERE user_id = ?1", [user])?;
    Ok(())
}

/// For someone at the server, such as an owner who forgot their password.
pub async fn reset_password(app: &App, username: &str, password: &str) -> ApiResult<()> {
    let (username, hash) = (
        text::clean(username).to_lowercase(),
        hash_password(password)?,
    );
    app.db
        .write(move |db| {
            let user = db
                .query_row(
                    "SELECT id FROM users WHERE username = ?1",
                    [username],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(ApiError::not_found)?;
            store_password(db, user, &hash)
        })
        .await
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Reason {
    /// Stock that was there before this system. Never counted as profit.
    Opening,
    /// A difference found by counting. Counted in profit.
    Count,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Adjustment {
    shop_id: i64,
    product_id: i64,
    reason: Reason,
    qty_change: i64,
    /// Needed when stock is added.
    unit_cost_cents: Option<i64>,
}

pub async fn adjust_stock(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: Adjustment = parse(&body)?;
    post_once(
        &app,
        session,
        &headers,
        "adjustment",
        body,
        move |db, session| post_adjustment(db, session, &input),
    )
    .await
}

fn post_adjustment(db: &Connection, session: &Session, input: &Adjustment) -> ApiResult<Value> {
    let date = clock::text(clock::today());
    let source = Source {
        shop: input.shop_id,
        user: session.user_id,
        date: &date,
        kind: match input.reason {
            Reason::Opening => "opening",
            Reason::Count => "count",
        },
        ref_id: None,
    };
    let qty = money::check_qty(input.qty_change.saturating_abs())?;
    let holder = Holder::of(db, input.product_id)?;
    let pieces = holder.pieces(qty)?;
    if input.qty_change > 0 {
        let unit = input
            .unit_cost_cents
            .ok_or_else(|| ApiError::invalid("unit_cost_required"))?;
        let value = money::times(money::check_cents(unit)?, qty)?;
        products::stock_in(db, source, holder.id, pieces, value)?;
    } else {
        products::stock_out(db, source, holder.id, pieces)?;
    }
    let (held, _) = products::on_hand(db, input.shop_id, holder.id)?;
    Ok(json!({ "on_hand": held / holder.units }))
}

/// Creates the one owner account. Refuses if an owner already exists.
pub async fn create_owner(app: &App, username: &str, password: &str) -> ApiResult<()> {
    let username = required(username, "username_required")?.to_lowercase();
    let hash = hash_password(password)?;
    app.db
        .write(move |db| {
            let created = db.execute(
                "INSERT INTO users (username, password_hash, role)
                 SELECT ?1, ?2, 'owner' WHERE NOT EXISTS (SELECT 1 FROM users WHERE role = 'owner')",
                params![username, hash],
            )?;
            if created == 0 {
                return Err(ApiError::conflict("owner_exists"));
            }
            Ok(())
        })
        .await
}
