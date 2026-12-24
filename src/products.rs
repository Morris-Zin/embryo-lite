use std::collections::{BTreeMap, HashMap};

use crate::db::{Connection, Params, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::catalog::Catalog;
use crate::clock;
use crate::costs;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::layers::scale;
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

#[derive(Clone, Deserialize)]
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
    // Two changes of one price at the same time would write down the wrong old one.
    lock::row(db, "products", product)?;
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
                "INSERT INTO prices (product_id, level, price_cents) VALUES ($1, $2, $3)
                 ON CONFLICT (product_id, level) DO UPDATE SET price_cents = excluded.price_cents",
                [product, level, money::check_cents(price)?],
            )?,
            None => db.execute(
                "DELETE FROM prices WHERE product_id = $1 AND level = $2",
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
         VALUES ($1, $2, $3, $4, $5, $6)",
        params![product, level, old, new, session.user_id, clock::now()],
    )?;
    Ok(())
}

/// Every price of some products. Where a packing code has none of its own, it costs as much
/// as the pieces in it.
pub fn price_lists(
    db: &Connection,
    products: &[i64],
) -> ApiResult<HashMap<i64, BTreeMap<i64, i64>>> {
    let mut lists: HashMap<i64, BTreeMap<i64, i64>> = HashMap::with_capacity(products.len());
    let rows: Vec<(i64, i64, i64)> = db.query(
        "SELECT product_id, level, price_cents FROM prices WHERE product_id = ANY($1)
         UNION ALL
         SELECT p.id, r.level, r.price_cents * p.base_units
         FROM products p JOIN prices r ON r.product_id = p.base_product_id
         WHERE p.id = ANY($1) AND NOT EXISTS
             (SELECT 1 FROM prices own WHERE own.product_id = p.id AND own.level = r.level)",
        params![products],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    for (product, level, price) in rows {
        lists.entry(product).or_default().insert(level, price);
    }
    Ok(lists)
}

pub fn prices(db: &Connection, product: i64) -> ApiResult<BTreeMap<i64, i64>> {
    Ok(price_lists(db, &[product])?
        .remove(&product)
        .unwrap_or_default())
}

fn price_at(db: &Connection, product: i64, level: i64) -> ApiResult<Option<i64>> {
    Ok(prices(db, product)?.get(&level).copied())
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
        .query_opt(
            "SELECT id, name FROM products
             WHERE id <> $1 AND (LOWER(barcode) IN (LOWER($2), LOWER($3)) OR LOWER(code) IN (LOWER($2), LOWER($3)))", params![own_id, new.code, new.barcode], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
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
    lock::product_list(db)?;
    check_scans(db, &new, 0)?;
    let id = db.insert(
        "INSERT INTO products (code, barcode, name, brand, product_group, subgroup,
                               sale_unit, purchase_unit, units_per_purchase_unit, active,
                               search_text, photo_url)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) RETURNING id",
        params![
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
        ],
    )?;
    set_prices(db, user, id, &prices)?;
    Ok(id)
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewProduct>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        Ok(Json(json!({ "id": insert(db, session, input.clone())? })))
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
            lock::product_list(db)?;
            check_scans(db, &new, id)?;
            let changed = db.execute(
                "UPDATE products SET code = $2, barcode = $3, name = $4, brand = $5, product_group = $6,
                     subgroup = $7, sale_unit = $8, purchase_unit = $9, units_per_purchase_unit = $10,
                     active = $11, search_text = $12, photo_url = $13
                 WHERE id = $1",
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
            let rows: Vec<Value> = db.query(
                "SELECT c.level, c.old_cents, c.new_cents, u.username, c.created_at
                     FROM price_changes c JOIN users u ON u.id = c.user_id
                     WHERE c.product_id = $1 ORDER BY c.id DESC LIMIT 100",
                [id],
                object,
            )?;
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
        db.query_opt("SELECT 1 FROM products WHERE id = $1", [id], |_| Ok(()))?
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
    group: Option<String>,
    subgroup: Option<String>,
    brand: Option<String>,
    after_id: Option<i64>,
}

impl Search {
    fn browses(&self) -> bool {
        let places = [&self.group, &self.subgroup, &self.brand];
        places.iter().any(|place| place.is_some()) || self.after_id.is_some()
    }
}

/// An exact code or barcode wins outright, so a scan never picks a similar product.
/// `ids` names the products instead. Those that do not exist are left out. A group or brand
/// lists what is in it, a page at a time.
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
                None if query.browses() => browse(db, &session, &query)?,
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
    let mut found = list(
        db,
        "LOWER(code) = LOWER($1) OR LOWER(barcode) = LOWER($1)",
        [text::code(asked)],
    )?;
    let exact = !found.is_empty();
    if !exact {
        // People who maintain products must be able to find the ones that are off sale.
        let words: Vec<String> = text::words(asked).into_iter().take(8).collect();
        for id in catalog.find(db, &words, session.may(Right::ChangePrices), SHOWN)? {
            found.append(&mut list(db, "id = $1", [id])?);
        }
    }
    for product in &mut found {
        product["exact"] = json!(exact);
    }
    Ok(found)
}

/// Products of a group or brand by name, after the one with the id `after_id`.
fn browse(db: &Connection, session: &Session, query: &Search) -> ApiResult<Vec<Value>> {
    list(
        db,
        "($1::TEXT IS NULL OR product_group = $1) AND ($2::TEXT IS NULL OR subgroup = $2)
         AND ($3::TEXT IS NULL OR brand = $3) AND (active OR $4)
         AND ($5::BIGINT IS NULL OR (name, id) > (SELECT a.name, a.id FROM products a WHERE a.id = $5))
         AND NOT EXISTS (SELECT 1 FROM UNNEST($6::TEXT[]) word WHERE STRPOS(search_text, word) = 0)",
        params![
            query.group.as_deref().map(text::clean),
            query.subgroup.as_deref().map(text::clean),
            query.brand.as_deref().map(text::clean),
            session.may(Right::ChangePrices),
            query.after_id,
            text::words(&query.q)
        ],
    )
}

/// What products already have in the fields that people should choose from, not type again.
pub async fn choices(State(app): State<App>, _: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(|db| {
            let all = |sql: &str| db.query(sql, (), |row| row.get::<String>(0));
            let brands = all(
                "SELECT DISTINCT brand FROM products WHERE brand IS NOT NULL ORDER BY 1",
            )?;
            let units = all("SELECT sale_unit FROM products UNION SELECT purchase_unit FROM products ORDER BY 1")?;
            let pairs: Vec<(String, Option<String>)> = db.query(
                "SELECT DISTINCT product_group, subgroup FROM products
                 WHERE product_group IS NOT NULL ORDER BY 1, 2",
                (),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (group, subgroup) in pairs {
                groups.entry(group).or_default().extend(subgroup);
            }
            let groups: Vec<Value> = groups
                .iter()
                .map(|(name, subgroups)| json!({ "name": name, "subgroups": subgroups }))
                .collect();
            Ok(Json(json!({ "brands": brands, "groups": groups, "units": units })))
        })
        .await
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
        found.append(&mut list(db, "id = $1", [id])?);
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
            let mut product = list(db, "id = $1", [id])?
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
    let rows = db.query(&sql, args, |row| {
        Ok(json!({
            "id": row.get::<i64>(0)?,
            "code": row.get::<String>(1)?,
            "barcode": row.get::<Option<String>>(2)?,
            "name": row.get::<String>(3)?,
            "brand": row.get::<Option<String>>(4)?,
            "group": row.get::<Option<String>>(5)?,
            "subgroup": row.get::<Option<String>>(6)?,
            "sale_unit": row.get::<String>(7)?,
            "purchase_unit": row.get::<String>(8)?,
            "units_per_purchase_unit": row.get::<i64>(9)?,
            "active": row.get::<bool>(10)?,
            "photo_url": row.get::<Option<String>>(11)?,
        }))
    })?;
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
    let mut rows: Vec<Value> = db.query(
        "SELECT s.id, s.name, COALESCE(k.qty, 0) FROM shops s
             LEFT JOIN stock k ON k.shop_id = s.id AND k.product_id = $1 ORDER BY s.id",
        [holder.id],
        |row| {
            let held: i64 = row.get(2)?;
            let mut shown = json!({
                "shop_id": row.get::<i64>(0)?,
                "shop": row.get::<String>(1)?,
                "qty": held.div_euclid(units),
            });
            if holder.id != id {
                shown["loose_qty"] = json!(held.rem_euclid(units));
                shown["base_qty"] = json!(held);
            }
            Ok(shown)
        },
    )?;
    if !session.may(Right::SeeOtherShopsStock) {
        let own = session.shop()?;
        rows.retain(|row| row["shop_id"] == own);
    }
    if session.may(Right::SeeCosts) {
        let newest = costs::newest(db, holder.id)?;
        let cost = newest.map(|known| scale(known, units)).transpose()?;
        for row in &mut rows {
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

/// How many a shop holds.
pub fn on_hand(db: &Connection, shop: i64, product: i64) -> ApiResult<i64> {
    Ok(db
        .query_opt(
            "SELECT qty FROM stock WHERE shop_id = $1 AND product_id = $2",
            [shop, product],
            |row| row.get(0),
        )?
        .unwrap_or(0))
}

/// Owner only. What was sold although the computer knew of too little.
pub async fn below_zero(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(|db| {
            let rows: Vec<Value> = db.query(
                "SELECT k.shop_id, s.name AS shop, k.product_id, p.code, p.name, k.qty
                     FROM stock k JOIN shops s ON s.id = k.shop_id
                     JOIN products p ON p.id = k.product_id
                     WHERE k.below_zero ORDER BY k.shop_id, p.name, p.id LIMIT 1000",
                (),
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}
