//! Owner-only setup: shops, staff and stock corrections.

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::{Session, hash_password};
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::parties::required;
use crate::products::{self, Source};
use crate::vouchers::{parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewShop {
    code: String,
    name: String,
    history_days: Option<i64>,
    default_price_level: Option<i64>,
}

pub async fn create_shop(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewShop>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let code = required(&input.code, "code_required")?;
    let name = required(&input.name, "name_required")?;
    let days = input.history_days.unwrap_or(1);
    let level = input.default_price_level.unwrap_or(1);
    if !(1..=366).contains(&days) {
        return Err(ApiError::invalid("invalid_history_days"));
    }
    if !(1..=5).contains(&level) {
        return Err(ApiError::invalid("invalid_price_level"));
    }
    app.db
        .write(move |db| {
            db.execute(
                "INSERT INTO shops (code, name, history_days, default_price_level) VALUES (?1, ?2, ?3, ?4)",
                params![code, name, days, level],
            )?;
            Ok(Json(json!({ "id": db.last_insert_rowid() })))
        })
        .await
}

pub async fn list_shops(State(app): State<App>, _: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(|db| {
            let rows: Vec<Value> = db
                .prepare_cached("SELECT id, code, name FROM shops ORDER BY id")?
                .query_map([], |row| {
                    Ok(json!({
                        "id": row.get::<_, i64>(0)?,
                        "code": row.get::<_, String>(1)?,
                        "name": row.get::<_, String>(2)?,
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
}

pub async fn create_staff(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewStaff>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let username = required(&input.username, "username_required")?;
    let password = input.password;
    let hash = {
        let _turn = app.logins.acquire().await.map_err(ApiError::internal)?;
        tokio::task::spawn_blocking(move || hash_password(&password))
            .await
            .map_err(ApiError::internal)??
    };
    app.db
        .write(move |db| {
            db.execute(
                "INSERT INTO users (username, password_hash, role, can_change_prices)
                 VALUES (?1, ?2, 'staff', ?3)",
                params![username, hash, input.can_change_prices],
            )?;
            let id = db.last_insert_rowid();
            for shop in input.shop_ids {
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
    active: bool,
}

/// Replaces a staff member's shops and rights. Takes effect on their next request.
pub async fn update_staff(
    State(app): State<App>,
    session: Session,
    Json(input): Json<StaffUpdate>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .write(move |db| {
            let changed = db.execute(
                "UPDATE users SET can_change_prices = ?2, active = ?3 WHERE id = ?1 AND role = 'staff'",
                params![input.user_id, input.can_change_prices, input.active],
            )?;
            if changed == 0 {
                return Err(ApiError::not_found());
            }
            db.execute("DELETE FROM user_shops WHERE user_id = ?1", [input.user_id])?;
            for shop in input.shop_ids {
                db.execute(
                    "INSERT INTO user_shops (user_id, shop_id) VALUES (?1, ?2)",
                    [input.user_id, shop],
                )?;
            }
            Ok(Json(json!({ "id": input.user_id })))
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
    if input.qty_change > 0 {
        let unit = input
            .unit_cost_cents
            .ok_or_else(|| ApiError::invalid("unit_cost_required"))?;
        let value = money::times(money::check_cents(unit)?, qty)?;
        products::stock_in(db, source, input.product_id, qty, value)?;
    } else {
        products::stock_out(db, source, input.product_id, qty)?;
    }
    let (held, _) = products::on_hand(db, input.shop_id, input.product_id)?;
    Ok(json!({ "on_hand": held }))
}

/// Creates the one owner account. Refuses if an owner already exists.
pub async fn create_owner(app: &App, username: &str, password: &str) -> ApiResult<()> {
    let username = required(username, "username_required")?;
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
