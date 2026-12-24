//! Owner-only setup: shops, staff and stock corrections.

use std::collections::BTreeSet;
use std::iter;

use crate::db::{Connection, Param, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::App;
use crate::auth::{Session, hash_password, password_job, password_matches};
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::guesses::Client;
use crate::history::{Filter, object};
use crate::links::Holder;
use crate::money;
use crate::parties::{optional, required};
use crate::rights::{self, Rights};
use crate::sales::checked_date;
use crate::stock::{Source, Stock};
use crate::stock_checks;
use crate::text;
use crate::vouchers::{Edit, Replaced, parse, post_once, require_all, still};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewShop {
    code: String,
    name: String,
    history_days: Option<i64>,
    default_price_level: Option<i64>,
    scan_asks_qty: Option<bool>,
    sell_without_stock: Option<bool>,
    takes_all_payments: Option<bool>,
    uses_customer_prices: Option<bool>,
    /// Left out: stays as it is, or 0 for a new shop.
    cash_difference_cents: Option<i64>,
    opening_cash_cents: Option<i64>,
    /// Left out: stays as it is, or false for a new shop.
    sells_offline: Option<bool>,
}

/// A shop's settings, checked and with nothing left open.
struct ShopSettings {
    code: String,
    name: String,
    days: i64,
    level: i64,
    asks: bool,
    below_zero: bool,
    all_payments: bool,
    customer_prices: bool,
    cash_difference: Option<i64>,
    opening_cash: Option<i64>,
    sells_offline: Option<bool>,
}

impl NewShop {
    fn checked(self) -> ApiResult<ShopSettings> {
        let days = self.history_days.unwrap_or(1);
        let level = self.default_price_level.unwrap_or(1);
        if !(1..=366).contains(&days) {
            return Err(ApiError::invalid("invalid_history_days"));
        }
        if !(1..=5).contains(&level) {
            return Err(ApiError::invalid("invalid_price_level"));
        }
        Ok(ShopSettings {
            code: text::code(&required(&self.code, "code_required")?).to_uppercase(),
            name: required(&self.name, "name_required")?,
            days,
            level,
            asks: self.scan_asks_qty.unwrap_or(true),
            below_zero: self.sell_without_stock.unwrap_or(true),
            all_payments: self.takes_all_payments.unwrap_or(false),
            customer_prices: self.uses_customer_prices.unwrap_or(false),
            cash_difference: self
                .cash_difference_cents
                .map(money::check_cents)
                .transpose()?,
            sells_offline: self.sells_offline,
            opening_cash: self
                .opening_cash_cents
                .map(money::check_cents)
                .transpose()?,
        })
    }
}

pub async fn update_shop(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new: input }: Edit<NewShop>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    if input.history_days.is_none()
        || input.default_price_level.is_none()
        || input.scan_asks_qty.is_none()
        || input.sell_without_stock.is_none()
        || input.takes_all_payments.is_none()
        || input.uses_customer_prices.is_none()
    {
        return Err(ApiError::invalid("all_fields_required"));
    }
    let new = input.checked()?;
    app.write_as(session, move |db, _| {
        // No voucher takes a number meanwhile.
        lock::change_links(db)?;
        let replaced = Replaced::lock(db, "shops", id, seen)?;
        // Old voucher numbers carry the code, so giving it away would repeat them.
        let in_use: bool = db.query_one(
            "SELECT EXISTS (SELECT 1 FROM counters c JOIN shops s ON s.id = c.shop_id
                                WHERE s.id = $1 AND s.code <> $2)",
            params![id, new.code],
            |row| row.get(0),
        )?;
        if in_use {
            return Err(ApiError::conflict("shop_code_in_use"));
        }
        db.execute(
            "UPDATE shops SET code = $2, name = $3, history_days = $4, default_price_level = $5,
                    scan_asks_qty = $6, sell_without_stock = $7, takes_all_payments = $8,
                    uses_customer_prices = $9,
                    cash_difference_cents = COALESCE($10, cash_difference_cents),
                    opening_cash_cents = COALESCE($11, opening_cash_cents),
                    sells_offline = COALESCE($12, sells_offline)
                 WHERE id = $1",
            params![
                id,
                new.code,
                new.name,
                new.days,
                new.level,
                new.asks,
                new.below_zero,
                new.all_payments,
                new.customer_prices,
                new.cash_difference,
                new.opening_cash,
                new.sells_offline
            ],
        )?;
        replaced.finish(db)?;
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
    let new = input.checked()?;
    app.write_as(session, move |db, _| {
        let id = db.insert(
            "INSERT INTO shops (code, name, history_days, default_price_level, scan_asks_qty,
                                    sell_without_stock, takes_all_payments, uses_customer_prices,
                                    cash_difference_cents, opening_cash_cents, sells_offline)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, COALESCE($9, 0), COALESCE($10, 0),
                         COALESCE($11, false)) RETURNING id",
            params![
                new.code,
                new.name,
                new.days,
                new.level,
                new.asks,
                new.below_zero,
                new.all_payments,
                new.customer_prices,
                new.cash_difference,
                new.opening_cash,
                new.sells_offline
            ],
        )?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn list_shops(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let mut rows: Vec<Value> = db
                .query(
                    "SELECT id, code, name, history_days, default_price_level, scan_asks_qty, sell_without_stock,
                            takes_all_payments, uses_customer_prices, cash_difference_cents,
                            opening_cash_cents, sells_offline, version
                     FROM shops ORDER BY id", (), |row| {
                    Ok(json!({
                        "id": row.get::<i64>(0)?,
                        "code": row.get::<String>(1)?,
                        "name": row.get::<String>(2)?,
                        "history_days": row.get::<i64>(3)?,
                        "default_price_level": row.get::<i64>(4)?,
                        "scan_asks_qty": row.get::<bool>(5)?,
                        "sell_without_stock": row.get::<bool>(6)?,
                        "takes_all_payments": row.get::<bool>(7)?,
                        "uses_customer_prices": row.get::<bool>(8)?,
                        "cash_difference_cents": row.get::<i64>(9)?,
                        "opening_cash_cents": row.get::<i64>(10)?,
                        "sells_offline": row.get::<bool>(11)?,
                        "version": row.get::<i64>(12)?,
                    }))
                })?;
            // Whoever knows what the drawer may be off by knows how much can go missing unseen.
            if !session.is_owner() {
                for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                    row.remove("cash_difference_cents");
                    row.remove("opening_cash_cents");
                }
            }
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewStaff {
    username: String,
    password: String,
    shop_ids: Vec<i64>,
}

/// Splits a request into its rights and the rest.
fn with_rights<T: DeserializeOwned>(mut body: Value) -> ApiResult<(T, Rights)> {
    let fields = body
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid("invalid_request"))?;
    let rights = Rights::take_from(fields)?;
    Ok((parse(&body)?, rights))
}

fn save_rights(db: &Connection, user: i64, rights: &Rights) -> ApiResult<()> {
    let columns: Vec<String> = rights::names()
        .enumerate()
        .map(|(index, name)| format!("{name} = ${}", index + 2))
        .collect();
    let sql = format!("UPDATE users SET {} WHERE id = $1", columns.join(", "));
    let values: Vec<&dyn Param> = iter::once(&user as &dyn Param)
        .chain(rights.values().iter().map(|allowed| allowed as &dyn Param))
        .collect();
    db.execute(&sql, &values[..])?;
    Ok(())
}

pub async fn create_staff(
    State(app): State<App>,
    session: Session,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let (input, rights): (NewStaff, _) = with_rights(body)?;
    let username = required(&input.username, "username_required")?.to_lowercase();
    let password = input.password;
    let hash = password_job(&app, move || hash_password(&password)).await?;
    app.write_as(session, move |db, _| {
        let id = db.insert(
            "INSERT INTO users (username, password_hash, role) VALUES ($1, $2, 'staff')
             RETURNING id",
            [&username, &hash],
        )?;
        save_rights(db, id, &rights)?;
        for shop in input.shop_ids.iter().collect::<BTreeSet<_>>() {
            db.execute(
                "INSERT INTO user_shops (user_id, shop_id) VALUES ($1, $2)",
                [&id, shop],
            )?;
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StaffUpdate {
    user_id: i64,
    shop_ids: Vec<i64>,
    active: bool,
}

/// Replaces a staff member's shops and rights. Takes effect on their next request.
pub async fn update_staff(
    State(app): State<App>,
    session: Session,
    Edit { seen, new: body }: Edit<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    // A right that is missing here must not quietly fall back to its default.
    require_all(&body, &rights::names().collect::<Vec<_>>())?;
    let (input, rights): (StaffUpdate, _) = with_rights(body)?;
    app.write_as(session, move |db, _| {
        let replaced = Replaced::lock(db, "users", input.user_id, seen)?;
        let shops: BTreeSet<i64> = input.shop_ids.iter().copied().collect();
        // The shops are not on this row, so a change of them has to say so.
        let changed = db.execute(
            "UPDATE users SET active = $2, version = version +
                 ((SELECT ARRAY_AGG(shop_id ORDER BY shop_id) FROM user_shops WHERE user_id = $1)
                  IS DISTINCT FROM NULLIF($3::BIGINT[], '{}'))::INT
             WHERE id = $1 AND role = 'staff'",
            params![
                input.user_id,
                input.active,
                shops.iter().copied().collect::<Vec<i64>>()
            ],
        )?;
        if changed == 0 {
            return Err(ApiError::not_found());
        }
        save_rights(db, input.user_id, &rights)?;
        if !input.active {
            db.execute("DELETE FROM sessions WHERE user_id = $1", [input.user_id])?;
        }
        db.execute("DELETE FROM user_shops WHERE user_id = $1", [input.user_id])?;
        for shop in &shops {
            db.execute(
                "INSERT INTO user_shops (user_id, shop_id) VALUES ($1, $2)",
                [&input.user_id, shop],
            )?;
        }
        replaced.finish(db)?;
        Ok(Json(json!({ "id": input.user_id })))
    })
    .await
}

pub async fn list_staff(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(|db| {
            let mut staff: Vec<Value> = db
                .query(&format!(
                    "SELECT id, username, active, version, {} FROM users WHERE role = 'staff' ORDER BY username",
                    *rights::COLUMNS
                ), (), |row| {
                    let mut person = json!({
                        "id": row.get::<i64>(0)?,
                        "username": row.get::<String>(1)?,
                        "active": row.get::<bool>(2)?,
                        "version": row.get::<i64>(3)?,
                    });
                    Rights::from_row(row, 4)?.show(&mut person);
                    Ok(person)
                })?;
            for person in &mut staff {
                let shops: Vec<i64> = db
                    .query(
                        "SELECT shop_id FROM user_shops WHERE user_id = $1 ORDER BY shop_id", [person["id"].as_i64()], |row| row.get(0))?;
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
            db.query_opt(
                "SELECT username, password_hash FROM users WHERE id = $1",
                [user],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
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
        "UPDATE users SET password_hash = $2 WHERE id = $1",
        params![user, hash],
    )?;
    db.execute("DELETE FROM sessions WHERE user_id = $1", [user])?;
    // Waits for a token that is being given out right now, so that it is deleted too.
    let _: Vec<i64> = db.query(
        "SELECT id FROM agents WHERE user_id = $1 ORDER BY id FOR NO KEY UPDATE",
        [user],
        |row| row.get(0),
    )?;
    for table in ["agent_codes", "agent_tokens"] {
        // A program's key was given by the owner and has nothing to do with the password.
        db.execute(
            &format!(
                "DELETE FROM {table} WHERE agent_id IN
                     (SELECT id FROM agents WHERE user_id = $1 AND NOT has_key)"
            ),
            [user],
        )?;
    }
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
                .query_opt(
                    "SELECT id FROM users WHERE username = $1",
                    [&username],
                    |row| row.get(0),
                )?
                .ok_or_else(ApiError::not_found)?;
            store_password(db, user, &hash)
        })
        .await
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    /// Stock that was there before this system. Never counted as profit.
    Opening,
    /// A difference found by counting. Counted in profit.
    Count,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adjustment {
    pub shop_id: i64,
    pub product_id: i64,
    pub reason: Reason,
    pub qty_change: i64,
    /// Needed when stock is added.
    pub unit_cost_cents: Option<i64>,
    /// The stock that they saw, in the pieces it is held in. Only a difference found by a
    /// count has none, because the count itself says what moved since.
    pub seen_qty: Option<i64>,
    #[serde(default)]
    pub note: String,
}

pub async fn adjust_stock(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: Adjustment = parse(&body)?;
    if input.seen_qty.is_none() {
        return Err(ApiError::invalid("invalid_request").with("seen_qty is missing".into()));
    }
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

pub fn post_adjustment(db: &Connection, session: &Session, input: &Adjustment) -> ApiResult<Value> {
    let date = clock::text(clock::today());
    lock::keep_links(db)?;
    let reason = match input.reason {
        Reason::Opening => "opening",
        Reason::Count => "count",
    };
    let note = optional(Some(&input.note), 500)?.unwrap_or_default();
    let source = Source {
        shop: input.shop_id,
        kind: reason,
        ref_id: None,
        line: None,
    };
    let qty = money::check_qty(input.qty_change.saturating_abs())?;
    let holder = Holder::of(db, input.product_id)?;
    let pieces = holder.pieces(qty)?;
    let mut stock = Stock::lock(db, session.user_id, &date, &[source.shop], [holder.id])?;
    if let Some(seen) = input.seen_qty {
        let now = stock.on_hand(source.shop, holder.id);
        still("stock_changed", "seen_qty", seen, now)?;
    }
    if input.qty_change > 0 {
        let unit = input
            .unit_cost_cents
            .ok_or_else(|| ApiError::invalid("unit_cost_required"))?;
        let value = money::times(money::check_cents(unit)?, qty)?;
        stock.put(source, holder.id, pieces, value)?;
    } else {
        stock.take(source, holder.id, pieces)?;
    }
    stock.save()?;
    stock_checks::overtake(db, Some(source.shop), &[holder.id])?;
    db.execute(
        "INSERT INTO stock_adjustments (shop_id, product_id, user_id, business_date, created_at,
                                        reason, qty_change, unit_cost_cents, note)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        params![
            input.shop_id,
            input.product_id,
            session.user_id,
            date,
            clock::now(),
            reason,
            input.qty_change,
            input.unit_cost_cents,
            note
        ],
    )?;
    let held = stock.on_hand(source.shop, holder.id);
    Ok(json!({ "on_hand": held.div_euclid(holder.units) }))
}

/// Stock that was corrected by hand, the newest first.
pub async fn stock_adjustments(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?;
            let to = checked_date(filter.to.as_deref(), today)?;
            let rows: Vec<Value> = db.query(
                "SELECT v.id, v.business_date AS date, v.created_at, v.shop_id, s.name AS shop,
                        v.product_id, p.code, p.name, p.sale_unit AS unit, v.reason, v.qty_change,
                        v.unit_cost_cents, v.note, u.username AS entered_by
                 FROM stock_adjustments v JOIN shops s ON s.id = v.shop_id
                 JOIN products p ON p.id = v.product_id JOIN users u ON u.id = v.user_id
                 WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3
                   AND v.id < $4
                 ORDER BY v.id DESC LIMIT 100",
                params![
                    filter.shop_id,
                    from,
                    to,
                    filter.before_id.unwrap_or(i64::MAX)
                ],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// Creates the one owner account. Refuses if an owner already exists.
pub async fn create_owner(app: &App, username: &str, password: &str) -> ApiResult<()> {
    let username = required(username, "username_required")?.to_lowercase();
    let hash = hash_password(password)?;
    app.db
        .write(move |db| {
            let created = db.execute(
                "INSERT INTO users (username, password_hash, role)
                 SELECT $1, $2, 'owner' WHERE NOT EXISTS (SELECT 1 FROM users WHERE role = 'owner')",
                params![username, hash],
            )?;
            if created == 0 {
                return Err(ApiError::conflict("owner_exists"));
            }
            Ok(())
        })
        .await
}
