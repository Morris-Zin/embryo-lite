use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use rusqlite::{Connection, OptionalExtension, Params, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::catalog::Catalog;
use crate::clock;
use crate::costs::{self, Held};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::links::{self, Holder};
use crate::money;
use crate::parties::{optional, required};
use crate::rights::Right;
use crate::sales::MAX_LINES;
use crate::text;
use crate::transfers;
use crate::vouchers::{parse, require_all};

/// The most products one search returns.
const SHOWN: usize = 30;

/// Price level (1 to 5) to price in cents. Levels left out stay as they are.
/// Zero or `null` removes that level, so an empty price can never sell goods for free.
pub type Prices = BTreeMap<i64, Option<i64>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewProduct {
    pub code: String,
    pub barcode: Option<String>,
    pub name: String,
    pub brand: Option<String>,
    pub group: Option<String>,
    pub subgroup: Option<String>,
    pub sale_unit: String,
    pub purchase_unit: Option<String>,
    /// Where the picture is. The server only keeps the address.
    pub photo_url: Option<String>,
    pub units_per_purchase_unit: Option<i64>,
    #[serde(default)]
    pub prices: Prices,
    /// Left out: on sale.
    pub active: Option<bool>,
}

pub fn set_prices(
    db: &Connection,
    session: &Session,
    product: i64,
    prices: &Prices,
) -> ApiResult<()> {
    if prices.is_empty() {
        return Ok(());
    }
    for (&level, &price) in prices {
        if !(1..=5).contains(&level) {
            return Err(ApiError::invalid("invalid_price_level"));
        }
        let price = price.filter(|price| *price != 0);
        let old = price_at(db, product, level)?;
        if old == price {
            continue;
        }
        session.require(Right::ChangePrices)?;
        match price {
            Some(price) => db.execute(
                "INSERT INTO prices (product_id, level, price_cents) VALUES (?1, ?2, ?3)
                 ON CONFLICT DO UPDATE SET price_cents = excluded.price_cents",
                [product, level, money::check_cents(price)?],
            )?,
            None => db.execute(
                "DELETE FROM prices WHERE product_id = ?1 AND level = ?2",
                [product, level],
            )?,
        };
        // Without a price of its own, a packing code follows the piece again.
        let new = price_at(db, product, level)?;
        if new != old {
            log_price(db, session, product, level, old, new)?;
        }
    }
    Ok(())
}

fn log_price(
    db: &Connection,
    session: &Session,
    product: i64,
    level: i64,
    old: Option<i64>,
    new: Option<i64>,
) -> ApiResult<()> {
    db.execute(
        "INSERT INTO price_changes (product_id, level, old_cents, new_cents, user_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![product, level, old, new, session.user_id, clock::now()],
    )?;
    Ok(())
}

/// Every price of a product. Where a packing code has none of its own, it costs as much as
/// the pieces in it.
const PRICES: &str = "SELECT level, price FROM (
    SELECT level, price_cents AS price FROM prices WHERE product_id = ?1
    UNION ALL
    SELECT r.level, r.price_cents * p.base_units
    FROM products p JOIN prices r ON r.product_id = p.base_product_id
    WHERE p.id = ?1 AND NOT EXISTS
        (SELECT 1 FROM prices own WHERE own.product_id = p.id AND own.level = r.level))";

pub fn price_at(db: &Connection, product: i64, level: i64) -> ApiResult<Option<i64>> {
    Ok(db
        .prepare_cached(&format!("{PRICES} WHERE level = ?2"))?
        .query_row([product, level], |row| row.get(1))
        .optional()?)
}

/// Whether `price` is one of the product's prices.
pub fn is_listed(db: &Connection, product: i64, price: i64) -> ApiResult<bool> {
    Ok(db
        .prepare_cached(&format!("{PRICES} WHERE price = ?2"))?
        .exists([product, price])?)
}

pub fn prices(db: &Connection, product: i64) -> ApiResult<BTreeMap<i64, i64>> {
    Ok(db
        .prepare_cached(PRICES)?
        .query_map([product], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?)
}

/// A product's own fields, checked and trimmed.
struct Details {
    code: String,
    barcode: Option<String>,
    name: String,
    brand: Option<String>,
    group: Option<String>,
    subgroup: Option<String>,
    sale_unit: String,
    purchase_unit: String,
    factor: i64,
    active: bool,
    photo_url: Option<String>,
}

impl Details {
    fn search_text(&self) -> String {
        text::search_text([
            &*self.name,
            &self.code,
            self.brand.as_deref().unwrap_or_default(),
        ])
    }
}

fn check(input: NewProduct) -> ApiResult<(Details, Prices)> {
    let code = required(&text::latin_digits(&input.code), "code_required")?;
    let name = required(&input.name, "name_required")?;
    let sale_unit = required(&input.sale_unit, "unit_required")?;
    let purchase_unit = input.purchase_unit.unwrap_or_else(|| sale_unit.clone());
    let purchase_unit = required(&purchase_unit, "unit_required")?;
    let factor = money::check_qty(input.units_per_purchase_unit.unwrap_or(1))?;
    let photo_url = optional(input.photo_url.as_deref(), 500)?;
    if photo_url
        .as_ref()
        .is_some_and(|url| !url.starts_with("https://"))
    {
        return Err(ApiError::invalid("invalid_photo_url"));
    }
    let details = Details {
        code,
        barcode: optional(input.barcode.as_deref(), 200)?
            .map(|barcode| text::latin_digits(&barcode)),
        name,
        brand: optional(input.brand.as_deref(), 200)?,
        group: optional(input.group.as_deref(), 200)?,
        subgroup: optional(input.subgroup.as_deref(), 200)?,
        sale_unit,
        purchase_unit,
        factor,
        active: input.active.unwrap_or(true),
        photo_url,
    };
    Ok((details, input.prices))
}

/// A code must never equal another product's barcode, or one scan would mean two products.
fn check_scans(db: &Connection, new: &Details, own_id: i64) -> ApiResult<()> {
    let clash: Option<(i64, String)> = db
        .prepare_cached(
            "SELECT id, name FROM products
             WHERE id <> ?1 AND (barcode = ?2 OR code = ?3 OR code = ?2 OR barcode = ?3)",
        )?
        .query_row(params![own_id, new.code, new.barcode], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    match clash {
        Some((id, name)) => {
            Err(ApiError::conflict("already_exists")
                .with(json!({ "product_id": id, "name": name })))
        }
        None => Ok(()),
    }
}

pub fn insert(db: &Connection, user: &Session, input: NewProduct) -> ApiResult<i64> {
    let (new, prices) = check(input)?;
    check_scans(db, &new, 0)?;
    db.prepare_cached(
        "INSERT INTO products (code, barcode, name, brand, product_group, subgroup,
                               sale_unit, purchase_unit, units_per_purchase_unit, active,
                               search_text, photo_url)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?
    .execute(params![
        new.code,
        new.barcode,
        new.name,
        new.brand,
        new.group,
        new.subgroup,
        new.sale_unit,
        new.purchase_unit,
        new.factor,
        new.active,
        new.search_text(),
        new.photo_url
    ])?;
    let id = db.last_insert_rowid();
    set_prices(db, user, id, &prices)?;
    Ok(id)
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewProduct>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        Ok(Json(json!({ "id": insert(db, session, input)? })))
    })
    .await
}

/// Replaces a product's details. Needs the price right, because staff must not
/// be able to turn one product into another by accident.
pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_all(
        &body,
        &[
            "code",
            "barcode",
            "name",
            "brand",
            "group",
            "subgroup",
            "sale_unit",
            "purchase_unit",
            "units_per_purchase_unit",
            "active",
            "photo_url",
        ],
    )?;
    let (new, prices) = check(parse(&body)?)?;
    app.write_as(session, move |db, session| {
            session.require(Right::ChangePrices)?;
            check_scans(db, &new, id)?;
            let changed = db.execute(
                "UPDATE products SET code = ?2, barcode = ?3, name = ?4, brand = ?5, product_group = ?6,
                     subgroup = ?7, sale_unit = ?8, purchase_unit = ?9, units_per_purchase_unit = ?10,
                     active = ?11, search_text = ?12, photo_url = ?13
                 WHERE id = ?1",
                params![
                    id, new.code, new.barcode, new.name, new.brand, new.group, new.subgroup,
                    new.sale_unit, new.purchase_unit, new.factor, new.active, new.search_text(),
                    new.photo_url
                ],
            )?;
            if changed == 0 {
                return Err(ApiError::not_found());
            }
            set_prices(db, session, id, &prices)?;
            Ok(Json(json!({ "id": id })))
        })
        .await
}

pub async fn price_history(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db
                .prepare_cached(
                    "SELECT c.level, c.old_cents, c.new_cents, u.username, c.created_at
                     FROM price_changes c JOIN users u ON u.id = c.user_id
                     WHERE c.product_id = ?1 ORDER BY c.id DESC LIMIT 100",
                )?
                .query_map([id], object)?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

pub async fn change_prices(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Prices>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        db.query_row("SELECT 1 FROM products WHERE id = ?1", [id], |_| Ok(()))
            .optional()?
            .ok_or_else(ApiError::not_found)?;
        set_prices(db, session, id, &input)?;
        Ok(Json(json!(prices(db, id)?)))
    })
    .await
}

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    q: String,
    ids: Option<String>,
    stock: Option<String>,
}

/// An exact code or barcode wins outright, so a scan never picks a similar product.
/// `ids` names the products instead. Those that do not exist are left out.
pub async fn search(
    State(app): State<App>,
    session: Session,
    Query(query): Query<Search>,
) -> ApiResult<Json<Value>> {
    let catalog = app.catalog.clone();
    app.db
        .read(move |db| {
            let everywhere = match query.stock.as_deref() {
                None => false,
                Some("all") => true,
                Some(_) => return Err(ApiError::invalid("invalid_stock")),
            };
            let mut found = match &query.ids {
                Some(ids) => named(db, ids)?,
                None => similar(db, &catalog, &session, &query.q)?,
            };
            for product in &mut found {
                complete(db, &session, product)?;
                if everywhere {
                    let id = product["id"].as_i64().unwrap_or_default();
                    product["stock"] = json!(shops_stock(db, &session, id)?);
                }
            }
            Ok(Json(json!(found)))
        })
        .await
}

fn similar(
    db: &Connection,
    catalog: &Catalog,
    session: &Session,
    asked: &str,
) -> ApiResult<Vec<Value>> {
    // A scanned product that is off sale is shown as such, never swapped for a similar one.
    let mut found = list(db, "code = ?1 OR barcode = ?1", [text::code(asked)])?;
    let exact = !found.is_empty();
    if !exact {
        // People who maintain products must be able to find the ones that are off sale.
        let words: Vec<String> = text::words(asked).into_iter().take(8).collect();
        for id in catalog.find(db, &words, session.may(Right::ChangePrices), SHOWN)? {
            found.append(&mut list(db, "id = ?1", [id])?);
        }
    }
    for product in &mut found {
        product["exact"] = json!(exact);
    }
    Ok(found)
}

/// The products with these numbers, such as `1,2,3`, in the same order.
fn named(db: &Connection, ids: &str) -> ApiResult<Vec<Value>> {
    let refused = || ApiError::invalid("invalid_ids");
    if ids.split(',').count() > MAX_LINES {
        return Err(refused());
    }
    let mut found = Vec::new();
    for id in ids.split(',') {
        let id: i64 = id.trim().parse().map_err(|_| refused())?;
        found.append(&mut list(db, "id = ?1", [id])?);
    }
    Ok(found)
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let mut product = list(db, "id = ?1", [id])?
                .pop()
                .ok_or_else(ApiError::not_found)?;
            complete(db, &session, &mut product)?;
            Ok(Json(product))
        })
        .await
}

/// Adds prices, linked codes and the stock of the caller's shop.
fn complete(db: &Connection, session: &Session, product: &mut Value) -> ApiResult<()> {
    let id = product["id"].as_i64().unwrap_or_default();
    product["prices"] = json!(prices(db, id)?);
    links::show(db, session.shop().ok(), product)
}

fn list(db: &Connection, clause: &str, args: impl Params) -> ApiResult<Vec<Value>> {
    let sql = format!(
        "SELECT id, code, barcode, name, brand, product_group, subgroup, sale_unit,
                purchase_unit, units_per_purchase_unit, active, photo_url
         FROM products WHERE {clause} ORDER BY name, id LIMIT {SHOWN}"
    );
    let rows = db
        .prepare_cached(&sql)?
        .query_map(args, |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "code": row.get::<_, String>(1)?,
                "barcode": row.get::<_, Option<String>>(2)?,
                "name": row.get::<_, String>(3)?,
                "brand": row.get::<_, Option<String>>(4)?,
                "group": row.get::<_, Option<String>>(5)?,
                "subgroup": row.get::<_, Option<String>>(6)?,
                "sale_unit": row.get::<_, String>(7)?,
                "purchase_unit": row.get::<_, String>(8)?,
                "units_per_purchase_unit": row.get::<_, i64>(9)?,
                "active": row.get::<_, bool>(10)?,
                "photo_url": row.get::<_, Option<String>>(11)?,
            }))
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// Quantity of one product in every shop the caller may see.
pub async fn stock_everywhere(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| Ok(Json(json!(shops_stock(db, &session, id)?))))
        .await
}

fn shops_stock(db: &Connection, session: &Session, id: i64) -> ApiResult<Vec<Value>> {
    let holder = Holder::of(db, id).map_err(|_| ApiError::not_found())?;
    let units = holder.units;
    let mut rows: Vec<Value> = db
        .prepare_cached(
            "SELECT s.id, s.name, COALESCE(k.qty, 0) FROM shops s
             LEFT JOIN stock k ON k.shop_id = s.id AND k.product_id = ?1 ORDER BY s.id",
        )?
        .query_map([holder.id], |row| {
            let held: i64 = row.get(2)?;
            let mut shown = json!({
                "shop_id": row.get::<_, i64>(0)?,
                "shop": row.get::<_, String>(1)?,
                "qty": held.div_euclid(units),
            });
            if holder.id != id {
                shown["loose_qty"] = json!(held.rem_euclid(units));
                shown["base_qty"] = json!(held);
            }
            Ok(shown)
        })?
        .collect::<Result<_, _>>()?;
    if !session.may(Right::SeeOtherShopsStock) {
        let own = session.shop()?;
        rows.retain(|row| row["shop_id"] == own);
    }
    if session.may(Right::SeeCosts) {
        // A shop that holds none gets the latest cost known in any shop.
        let elsewhere = costs::latest(db, holder.id)?;
        for row in &mut rows {
            let shop = row["shop_id"].as_i64().unwrap_or_default();
            let known = match on_hand(db, shop, holder.id)? {
                held if held.0 > 0 => Some(held),
                _ => elsewhere,
            };
            let cost = known.map(|known| costs::scale(known, units)).transpose()?;
            row["unit_cost_cents"] = json!(cost);
        }
    }
    let coming = transfers::on_the_way(db, holder.id)?;
    for row in &mut rows {
        let shop = row["shop_id"].as_i64().unwrap_or_default();
        let pieces = coming.get(&shop).copied().unwrap_or(0);
        row["on_the_way_qty"] = json!(pieces / units);
    }
    Ok(rows)
}

/// Quantity and total cost held by a shop.
pub fn on_hand(db: &Connection, shop: i64, product: i64) -> ApiResult<(i64, i64)> {
    Ok(db
        .prepare_cached(
            "SELECT qty, value_cents FROM stock WHERE shop_id = ?1 AND product_id = ?2",
        )?
        .query_row([shop, product], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?
        .unwrap_or((0, 0)))
}

/// What a stock movement belongs to.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub shop: i64,
    pub user: i64,
    pub date: &'a str,
    pub kind: &'static str,
    pub ref_id: Option<i64>,
}

pub fn stock_in(
    db: &Connection,
    source: Source,
    product: i64,
    qty: i64,
    value: i64,
) -> ApiResult<()> {
    stock_in_at(db, source, product, qty, value, true)
}

/// `tells_cost` is false for goods that came free of charge.
pub fn stock_in_at(
    db: &Connection,
    source: Source,
    product: i64,
    qty: i64,
    value: i64,
    tells_cost: bool,
) -> ApiResult<()> {
    let mut held = held(db, source.shop, product)?;
    let difference = held.put(qty, value);
    // Keeps every total far inside 64 bits.
    if held.value > money::MAX_STOCK_CENTS {
        return Err(ApiError::invalid("invalid_amount"));
    }
    save_held(db, source.shop, product, held)?;
    record_move(db, source, product, qty, value)?;
    if difference != 0 {
        let source = Source {
            kind: "correction",
            ..source
        };
        record_move(db, source, product, 0, difference)?;
    }
    costs::learn(db, product, (qty, value), tells_cost)
}

/// Takes stock at moving average cost and returns that cost. Refuses to go below zero.
/// The last unit out takes whatever value is left, so rounding never piles up.
pub fn stock_out(db: &Connection, source: Source, product: i64, qty: i64) -> ApiResult<i64> {
    let held = held(db, source.shop, product)?;
    if held.qty < qty {
        return Err(ApiError::conflict("not_enough_stock")
            .with(json!({ "product_id": product, "on_hand": held.qty })));
    }
    stock_out_below_zero(db, source, product, qty)
}

/// The same for goods that are on the shelf although the computer does not know them.
pub fn stock_out_below_zero(
    db: &Connection,
    source: Source,
    product: i64,
    qty: i64,
) -> ApiResult<i64> {
    let mut held = held(db, source.shop, product)?;
    let known = match held.qty < qty {
        true => costs::latest(db, product)?,
        false => None,
    };
    let cost = held.take(qty, || known)?;
    save_held(db, source.shop, product, held)?;
    record_move(db, source, product, -qty, -cost)?;
    Ok(cost)
}

fn held(db: &Connection, shop: i64, product: i64) -> ApiResult<Held> {
    let (qty, value) = on_hand(db, shop, product)?;
    Ok(Held { qty, value })
}

fn save_held(db: &Connection, shop: i64, product: i64, held: Held) -> ApiResult<()> {
    db.prepare_cached(
        "INSERT INTO stock (shop_id, product_id, qty, value_cents) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT DO UPDATE SET qty = excluded.qty, value_cents = excluded.value_cents",
    )?
    .execute([shop, product, held.qty, held.value])?;
    Ok(())
}

/// Owner only. What was sold although the computer knew of too little.
pub async fn below_zero(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(|db| {
            let rows: Vec<Value> = db
                .prepare_cached(
                    "SELECT k.shop_id, s.name AS shop, k.product_id, p.code, p.name, k.qty
                     FROM stock k JOIN shops s ON s.id = k.shop_id
                     JOIN products p ON p.id = k.product_id
                     WHERE k.qty < 0 ORDER BY k.shop_id, p.name, p.id LIMIT 1000",
                )?
                .query_map([], object)?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// Takes out exactly what a purchase brought in, at the cost it was entered with.
/// `costs::correct` must follow in the same transaction to settle the stock value.
pub fn undo_stock_in(
    db: &Connection,
    source: Source,
    product: i64,
    qty: i64,
    value: i64,
) -> ApiResult<()> {
    let (held, _) = on_hand(db, source.shop, product)?;
    // Where sales may go below zero, the goods may never have been there at all.
    let may_go_below: bool = db
        .prepare_cached("SELECT sell_without_stock FROM shops WHERE id = ?1")?
        .query_row([source.shop], |row| row.get(0))?;
    if held < qty && !may_go_below {
        return Err(ApiError::conflict("goods_already_used")
            .with(json!({ "product_id": product, "on_hand": held, "needed": qty })));
    }
    record_move(db, source, product, -qty, -value)
}

pub fn record_move(
    db: &Connection,
    source: Source,
    product: i64,
    qty: i64,
    value: i64,
) -> ApiResult<()> {
    db.prepare_cached(
        "INSERT INTO stock_moves (shop_id, product_id, business_date, kind, ref_id, qty, value_cents, user_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        source.shop, product, source.date, source.kind, source.ref_id, qty, value, source.user
    ])?;
    Ok(())
}
