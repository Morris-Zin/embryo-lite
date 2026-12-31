//! Owner-only setup: shops, staff and stock corrections.

use std::collections::{BTreeSet, HashSet};
use std::iter;

use crate::corrections;
use crate::db::{Connection, Param, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name, Unusual};
use crate::auth::{Session, hash_password, password_job, password_matches};
use crate::clock;
use crate::connect;
use crate::error::{ApiError, ApiResult};
use crate::guesses::Client;
use crate::history::{Filter, object};
use crate::links::{self, Holder};
use crate::money;
use crate::parties::{optional, required};
use crate::rights::{self, Right, Rights};
use crate::sales::{check_lines, checked_date};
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
    returns_without_voucher: Option<bool>,
    /// Left out: stays as it is, or empty for a new shop.
    slip: Option<Slip>,
}

/// What customers read above and below each voucher of a shop. Any of it can be empty.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slip {
    name: String,
    address: String,
    phones: String,
    footer: String,
}

impl Slip {
    fn checked(self) -> ApiResult<Self> {
        // It goes to printers as it is. Only the longer texts can have more than one line.
        let clean = |text: &str, max, lines: bool| {
            let text = optional(Some(text), max)?.unwrap_or_default();
            match text
                .chars()
                .any(|c| c.is_control() && !(lines && c == '\n'))
            {
                true => Err(ApiError::invalid("invalid_text")),
                false => Ok(text),
            }
        };
        Ok(Self {
            name: clean(&self.name, 100, false)?,
            address: clean(&self.address, 300, true)?,
            phones: clean(&self.phones, 200, true)?,
            footer: clean(&self.footer, 300, true)?,
        })
    }

    fn save(&self, db: &Connection, shop: i64) -> ApiResult<()> {
        db.execute(
            "UPDATE shops SET slip_name = $2, slip_address = $3, slip_phones = $4, slip_footer = $5
             WHERE id = $1",
            params![shop, self.name, self.address, self.phones, self.footer],
        )?;
        Ok(())
    }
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
    returns_without_voucher: Option<bool>,
    slip: Option<Slip>,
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
            returns_without_voucher: self.returns_without_voucher,
            slip: self.slip.map(Slip::checked).transpose()?,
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
    app.write_as(session, move |db, session| {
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
                    sells_offline = COALESCE($12, sells_offline),
                    returns_without_voucher = COALESCE($13, returns_without_voucher)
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
                new.sells_offline,
                new.returns_without_voucher
            ],
        )?;
        if let Some(slip) = &new.slip {
            slip.save(db, id)?;
        }
        let did = Did::new("shop_change").at(id).numbered(&new.name);
        replaced.finish(db, session, did)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// Changes only what the vouchers of a shop say about it.
pub async fn update_slip(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new }: Edit<Slip>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ChangeSlip)?;
    let slip = new.checked()?;
    app.write_as(session, move |db, session| {
        // Again, because the owner may have taken the right away meanwhile.
        session.require(Right::ChangeSlip)?;
        if !session.is_owner() && session.shop()? != id {
            return Err(ApiError::forbidden());
        }
        let replaced = Replaced::lock(db, "shops", id, seen)?;
        slip.save(db, id)?;
        let name: String = db.query_one("SELECT name FROM shops WHERE id = $1", [id], |row| {
            row.get(0)
        })?;
        let did = Did::new("shop_change").at(id).numbered(&name);
        replaced.finish(db, session, did)?;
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
    app.write_as(session, move |db, session| {
        let id = db.insert(
            "INSERT INTO shops (code, name, history_days, default_price_level, scan_asks_qty,
                                    sell_without_stock, takes_all_payments, uses_customer_prices,
                                    cash_difference_cents, opening_cash_cents, sells_offline,
                                    returns_without_voucher)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, COALESCE($9::BIGINT, 0), COALESCE($10::BIGINT, 0),
                         COALESCE($11, false), COALESCE($12, false)) RETURNING id",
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
                new.sells_offline,
                new.returns_without_voucher
            ],
        )?;
        if let Some(slip) = &new.slip {
            slip.save(db, id)?;
        }
        Did::new("shop")
            .of(id)
            .at(id)
            .numbered(&new.name)
            .save(db, session)?;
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
                            opening_cash_cents, sells_offline, version,
                            slip_name, slip_address, slip_phones, slip_footer,
                            returns_without_voucher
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
                        "returns_without_voucher": row.get::<bool>(17)?,
                        "version": row.get::<i64>(12)?,
                        "slip": {
                            "name": row.get::<String>(13)?,
                            "address": row.get::<String>(14)?,
                            "phones": row.get::<String>(15)?,
                            "footer": row.get::<String>(16)?,
                        },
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

pub fn save_rights(db: &Connection, user: i64, rights: &Rights) -> ApiResult<()> {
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
    app.write_as(session, move |db, session| {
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
        Did::new("account")
            .of(id)
            .numbered(&username)
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StaffUpdate {
    /// Everybody whose card opens the account. Left out, they stay as they are.
    badges: Option<Vec<Card>>,
    /// Apps from before `badges` know only the first card. They put another one in its place, or
    /// take it off with a zero.
    badge_person_id: Option<i64>,
    badge_person_version: Option<i64>,
    user_id: i64,
    shop_ids: Vec<i64>,
    active: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Card {
    person_id: i64,
    /// The person's `version`, for a card that is new here.
    version: Option<i64>,
}

/// Lets exactly these workers sign in to an account with their cards. The account is locked.
fn save_badges(db: &Connection, user: i64, wanted: &[Card]) -> ApiResult<()> {
    let people: Vec<i64> = wanted.iter().map(|card| card.person_id).collect();
    let mut changed = db.execute(
        "DELETE FROM user_badges WHERE user_id = $1 AND person_id <> ALL($2)",
        params![user, people],
    )?;
    for (place, card) in (0_i64..).zip(wanted) {
        let sql = "SELECT place FROM user_badges WHERE user_id = $1 AND person_id = $2";
        let now: Option<i64> = db.query_opt(sql, [user, card.person_id], |row| row.get(0))?;
        if let Some(now) = now {
            if now != place {
                let sql = "UPDATE user_badges SET place = $2 WHERE person_id = $1";
                changed += db.execute(sql, [card.person_id, place])?;
            }
            continue;
        }
        if !db.exists(
            "SELECT 1 FROM people WHERE id = $1 AND version = $2 AND active
             AND badge_hash IS NOT NULL FOR SHARE",
            params![card.person_id, card.version],
        )? {
            return Err(ApiError::invalid("check_badge"));
        }
        changed += db
            .execute(
                "INSERT INTO user_badges (user_id, person_id, place) VALUES ($1, $2, $3)",
                [user, card.person_id, place],
            )
            .map_err(|error| match error.repeated_field() {
                Some(_) => ApiError::conflict("already_exists")
                    .with(json!({ "field": "badge_person_id", "person_id": card.person_id })),
                None => error.into(),
            })?;
    }
    if changed > 0 {
        // The cards are not on the account's row.
        db.execute(
            "UPDATE users SET version = version + 1 WHERE id = $1",
            [user],
        )?;
    }
    Ok(())
}

/// Replaces a staff member's shops and rights. Takes effect on their next request.
pub async fn update_staff(
    State(app): State<App>,
    session: Session,
    Edit { seen, new: body }: Edit<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    // A right that is missing here must not quietly fall back to its default.
    require_all(&body, &rights::required().collect::<Vec<_>>())?;
    let named = Rights::named_in(&body);
    let (input, asked): (StaffUpdate, _) = with_rights(body)?;
    app.write_as(session, move |db, session| {
        let replaced = Replaced::lock(db, "users", input.user_id, seen)?;
        let shops: BTreeSet<i64> = input.shop_ids.iter().copied().collect();
        // The shops are not on this row, so a change of them has to say so.
        let changed = db.execute(
            "UPDATE users SET active = $2, version = version +
                 ((SELECT ARRAY_AGG(shop_id ORDER BY shop_id) FROM user_shops WHERE user_id = $1)
                  IS DISTINCT FROM NULLIF($3::BIGINT[], '{}'))::INT
             WHERE id = $1 AND role = 'staff' AND NOT phone",
            params![
                input.user_id,
                input.active,
                shops.iter().copied().collect::<Vec<i64>>()
            ],
        )?;
        if changed == 0 {
            return Err(ApiError::not_found());
        }
        // An account that is switched off loses its cards, so none has to be right.
        if input.active {
            let mut badges: Vec<Card> = db.query(
                "SELECT person_id FROM user_badges WHERE user_id = $1 ORDER BY place, id",
                [input.user_id],
                |row| {
                    Ok(Card {
                        person_id: row.get(0)?,
                        version: None,
                    })
                },
            )?;
            let first = badges.first().map_or(0, |card| card.person_id);
            match (input.badge_person_id, &input.badges) {
                (Some(other), _) if other != first => {
                    let mine = (other != 0).then_some(Card {
                        person_id: other,
                        version: input.badge_person_version,
                    });
                    // The others keep their places. One of them may be the one that comes first now.
                    badges.retain(|card| ![first, other].contains(&card.person_id));
                    badges.splice(..0, mine);
                    save_badges(db, input.user_id, &badges)?;
                }
                (_, Some(badges)) => save_badges(db, input.user_id, badges)?,
                _ => {}
            }
        } else {
            save_badges(db, input.user_id, &[])?;
        }
        let sql = format!("SELECT {} FROM users WHERE id = $1", *rights::COLUMNS);
        let before = db.query_one(&sql, [input.user_id], |row| Rights::from_row(row, 0))?;
        let mut rights = asked.clone();
        rights.keep_unnamed(&named, &before);
        save_rights(db, input.user_id, &rights)?;
        if !input.active {
            db.execute("DELETE FROM sessions WHERE user_id = $1", [input.user_id])?;
            connect::end_all(db, input.user_id, true)?;
        }
        db.execute("DELETE FROM user_shops WHERE user_id = $1", [input.user_id])?;
        for shop in &shops {
            db.execute(
                "INSERT INTO user_shops (user_id, shop_id) VALUES ($1, $2)",
                [&input.user_id, shop],
            )?;
        }
        let did = Did::new("account_change").called(Name::User(input.user_id));
        replaced.finish(db, session, did)?;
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
                    "SELECT id, username, active, version, {} FROM users WHERE role = 'staff' AND NOT phone ORDER BY username",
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
                let badges: Vec<Value> = db.query(
                    "SELECT person_id FROM user_badges WHERE user_id = $1 ORDER BY place, id",
                    [person["id"].as_i64()],
                    object,
                )?;
                // Apps from before `badges` read the first one.
                person["badge_person_id"] = json!(badges.first().map(|card| &card["person_id"]));
                person["badges"] = json!(badges);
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

/// Changes a password and signs that person out everywhere. Only the owner may: several people
/// share a shop's sign-in, and one of them could lock out the others.
pub async fn set_password(
    State(app): State<App>,
    session: Session,
    Client(client): Client,
    Json(input): Json<NewPassword>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let user = input.user_id.unwrap_or(session.user_id);
    let own = user == session.user_id;
    let (username, stored): (String, String) = app
        .db
        .read(move |db| {
            db.query_opt(
                "SELECT username, password_hash FROM users WHERE id = $1 AND NOT phone",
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
    app.write_as(session, move |db, session| {
        store_password(db, user, &hash)?;
        Did::new("password")
            .of(user)
            .called(Name::User(user))
            .save(db, session)?;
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
    // A program's key was given by the owner and has nothing to do with the password.
    connect::end_all(db, user, false)?;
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
                    "SELECT id FROM users WHERE username = $1 AND NOT phone",
                    [&username],
                    |row| row.get(0),
                )?
                .ok_or_else(ApiError::not_found)?;
            store_password(db, user, &hash)?;
            Did::new("password")
                .of(user)
                .called(Name::User(user))
                .with("at_the_server", true)
                .save_for(db, user, None)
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

impl Reason {
    fn source(&self, shop: i64) -> Source {
        Source {
            shop,
            kind: match self {
                Self::Opening => "opening",
                Self::Count => "count",
            },
            ref_id: None,
            line: None,
            adjustment: None,
        }
    }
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

/// Many products of one shop at once, as after counting a shelf.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Adjustments {
    shop_id: i64,
    reason: Reason,
    #[serde(default)]
    note: String,
    lines: Vec<AdjustmentLine>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdjustmentLine {
    product_id: i64,
    qty_change: i64,
    /// Left out, goods that are added cost as much as the newest known ones.
    unit_cost_cents: Option<i64>,
    seen_qty: i64,
}

pub async fn adjust_stock(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    if body.get("lines").is_some() {
        let input: Adjustments = parse(&body)?;
        return post_once(
            &app,
            session,
            &headers,
            "adjustment",
            body,
            move |db, session| post_adjustments(db, session, &input),
        )
        .await;
    }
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
        move |db, session| {
            let saved = post_adjustment(db, session, &input)?;
            if matches!(input.reason, Reason::Count) {
                let holder = Holder::of(db, input.product_id)?;
                corrections::counted(db, input.shop_id, &[holder.id])?;
            }
            Ok(saved)
        },
    )
    .await
}

pub fn post_adjustment(db: &Connection, session: &Session, input: &Adjustment) -> ApiResult<Value> {
    let date = clock::text(clock::today());
    lock::keep_links(db)?;
    optional(Some(&input.note), 500)?;
    let qty = money::check_qty(input.qty_change.saturating_abs())?;
    let holder = Holder::of(db, input.product_id)?;
    holder.pieces(qty)?;
    let mut stock = Stock::lock(db, session.user_id, &date, &[input.shop_id], [holder.id])?;
    if let Some(seen) = input.seen_qty {
        let now = stock.on_hand(input.shop_id, holder.id);
        still("stock_changed", "seen_qty", seen, now)?;
    }
    if input.qty_change > 0 && input.unit_cost_cents.is_none() {
        return Err(ApiError::invalid("unit_cost_required"));
    }
    let mut source = input.reason.source(input.shop_id);
    let line = (input.product_id, input.qty_change, input.unit_cost_cents);
    let written = write_adjustments(db, session, &date, source, &input.note, &[line])?;
    source.adjustment = written.first().copied();
    correct(&mut stock, source, holder, line)?;
    stock.save()?;
    stock_checks::overtake(db, Some(source.shop), &[holder.id])?;
    let held = stock.on_hand(source.shop, holder.id);
    Ok(json!({ "on_hand": held.div_euclid(holder.units) }))
}

/// All of them are saved, or none.
fn post_adjustments(db: &Connection, session: &Session, input: &Adjustments) -> ApiResult<Value> {
    check_lines(&input.lines)?;
    let date = clock::text(clock::today());
    lock::keep_links(db)?;
    let products: Vec<i64> = input.lines.iter().map(|line| line.product_id).collect();
    let codes = links::codes(db, &products)?;
    let mut holders = Vec::new();
    let mut seen = HashSet::new();
    for &product in &products {
        let holder = codes
            .get(&product)
            .ok_or_else(|| ApiError::unknown_product(product))?
            .holder;
        // Both lines would say what they saw of the same goods.
        if !seen.insert(holder.id) {
            return Err(
                ApiError::invalid("product_repeated").with(json!({ "product_id": product }))
            );
        }
        holders.push(holder);
    }
    let held: Vec<i64> = holders.iter().map(|holder| holder.id).collect();
    let source = input.reason.source(input.shop_id);
    let mut stock = Stock::lock(
        db,
        session.user_id,
        &date,
        &[source.shop],
        held.iter().copied(),
    )?;
    let mut changed = Vec::new();
    for (line, holder) in input.lines.iter().zip(&holders) {
        let now = stock.on_hand(source.shop, holder.id);
        if now != line.seen_qty {
            changed.push(json!({ "product_id": line.product_id, "seen_qty": now }));
        }
    }
    if !changed.is_empty() {
        return Err(ApiError::conflict("stock_changed").with(json!({ "lines": changed })));
    }
    let lines: Vec<Correction> = (input.lines.iter())
        .map(|line| (line.product_id, line.qty_change, line.unit_cost_cents))
        .collect();
    let written = write_adjustments(db, session, &date, source, &input.note, &lines)?;
    for ((&line, &holder), adjustment) in lines.iter().zip(&holders).zip(written) {
        let source = Source {
            adjustment: Some(adjustment),
            ..source
        };
        // Says which line, because there can be many.
        correct(&mut stock, source, holder, line).map_err(|error| {
            let mut detail = match error.detail.is_object() {
                true => error.detail.clone(),
                false => json!({}),
            };
            detail["product_id"] = json!(line.0);
            if let Some(pieces) = detail["on_hand"].as_i64() {
                detail["on_hand"] = json!(pieces.div_euclid(holder.units));
            }
            error.with(detail)
        })?;
    }
    stock.save()?;
    stock_checks::overtake(db, Some(source.shop), &held)?;
    if matches!(input.reason, Reason::Count) {
        corrections::counted(db, source.shop, &held)?;
    }
    let lines = products.iter().zip(&holders).map(|(product, holder)| {
        let held = stock.on_hand(source.shop, holder.id);
        json!({ "product_id": product, "on_hand": held.div_euclid(holder.units) })
    });
    Ok(json!({ "lines": lines.collect::<Vec<_>>() }))
}

/// A product, by how much its stock changes, and what one of it cost.
type Correction = (i64, i64, Option<i64>);

fn correct(
    stock: &mut Stock,
    source: Source,
    holder: Holder,
    (_, change, unit_cost): Correction,
) -> ApiResult<()> {
    let qty = money::check_qty(change.saturating_abs())?;
    let pieces = holder.pieces(qty)?;
    match unit_cost {
        _ if change < 0 => stock.take(source, holder.id, pieces).map(drop),
        Some(unit) => {
            let value = money::times(money::check_cents(unit)?, qty)?;
            stock.put(source, holder.id, pieces, value)
        }
        None => stock.put_found(source, holder.id, pieces),
    }
}

/// Gives the number of each, in the order of the lines.
fn write_adjustments(
    db: &Connection,
    session: &Session,
    date: &str,
    source: Source,
    note: &str,
    lines: &[Correction],
) -> ApiResult<Vec<i64>> {
    let ids = db.new_ids("stock_adjustments", lines.len())?;
    let products: Vec<i64> = lines.iter().map(|line| line.0).collect();
    let changes: Vec<i64> = lines.iter().map(|line| line.1).collect();
    let costs: Vec<Option<i64>> = lines.iter().map(|line| line.2).collect();
    db.execute(
        "INSERT INTO stock_adjustments (id, shop_id, product_id, user_id, business_date, created_at,
                                        reason, qty_change, unit_cost_cents, note)
         SELECT l.id, $1, l.product, $2, $3, $4, $5, l.change, l.cost, $6
         FROM UNNEST($7::BIGINT[], $8::BIGINT[], $9::BIGINT[], $10::BIGINT[])
             AS l(product, change, cost, id)",
        params![
            source.shop,
            session.user_id,
            date,
            clock::now(),
            source.kind,
            optional(Some(note), 500)?.unwrap_or_default(),
            products,
            changes,
            costs,
            &ids
        ],
    )?;
    let names: Vec<String> = db.query(
        "SELECT CONCAT_WS(' ', p.code, p.name) FROM UNNEST($1::BIGINT[]) WITH ORDINALITY l(id, place)
         JOIN products p ON p.id = l.id ORDER BY l.place",
        params![products],
        |row| row.get(0),
    )?;
    let goods = names.iter().zip(&changes);
    let goods = goods.map(|(name, change)| json!({ "product": name, "qty_change": change }));
    let mut did = Did::new("stock_correction");
    if let [product] = products[..] {
        did = did.of(product).called(Name::Product(product));
    }
    did.at(source.shop)
        .with("reason", source.kind)
        .with("goods", goods.collect::<Vec<_>>())
        .with("note", note)
        .unusual(
            Unusual::StockReduced,
            changes.iter().any(|change| *change < 0),
        )
        .save(db, session)?;
    Ok(ids)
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
