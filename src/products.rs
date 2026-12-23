use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::parties::{Search, like, required};

/// Price level (1 to 5) to price in cents. Levels left out stay as they are.
pub type Prices = BTreeMap<i64, i64>;

#[derive(Deserialize)]
pub struct NewProduct {
    code: String,
    barcode: Option<String>,
    name: String,
    brand: Option<String>,
    group: Option<String>,
    subgroup: Option<String>,
    sale_unit: String,
    purchase_unit: Option<String>,
    units_per_purchase_unit: Option<i64>,
    #[serde(default)]
    prices: Prices,
}

pub fn set_prices(
    db: &Connection,
    session: &Session,
    product: i64,
    prices: &Prices,
) -> ApiResult<()> {
    for (&level, &price) in prices {
        if !(1..=5).contains(&level) {
            return Err(ApiError::invalid("invalid_price_level"));
        }
        money::check_cents(price)?;
        let old = price_at(db, product, level)?;
        if old == Some(price) {
            continue;
        }
        if !session.can_change_prices {
            return Err(ApiError::forbidden());
        }
        db.execute(
            "INSERT INTO prices (product_id, level, price_cents) VALUES (?1, ?2, ?3)
             ON CONFLICT DO UPDATE SET price_cents = excluded.price_cents",
            [product, level, price],
        )?;
        db.execute(
            "INSERT INTO price_changes (product_id, level, old_cents, new_cents, user_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![product, level, old, price, session.user_id, clock::now()],
        )?;
    }
    Ok(())
}

pub fn price_at(db: &Connection, product: i64, level: i64) -> ApiResult<Option<i64>> {
    Ok(db
        .prepare_cached("SELECT price_cents FROM prices WHERE product_id = ?1 AND level = ?2")?
        .query_row([product, level], |row| row.get(0))
        .optional()?)
}

pub fn prices(db: &Connection, product: i64) -> ApiResult<Prices> {
    Ok(db
        .prepare_cached("SELECT level, price_cents FROM prices WHERE product_id = ?1")?
        .query_map([product], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?)
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewProduct>,
) -> ApiResult<Json<Value>> {
    let code = required(&input.code, "code_required")?;
    let name = required(&input.name, "name_required")?;
    let sale_unit = required(&input.sale_unit, "unit_required")?;
    let purchase_unit = input.purchase_unit.unwrap_or_else(|| sale_unit.clone());
    let purchase_unit = required(&purchase_unit, "unit_required")?;
    let factor = money::check_qty(input.units_per_purchase_unit.unwrap_or(1))?;
    let barcode = input
        .barcode
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    app.db
        .write(move |db| {
            db.execute(
                "INSERT INTO products (code, barcode, name, brand, product_group, subgroup,
                                       sale_unit, purchase_unit, units_per_purchase_unit)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    code,
                    barcode,
                    name,
                    input.brand,
                    input.group,
                    input.subgroup,
                    sale_unit,
                    purchase_unit,
                    factor
                ],
            )?;
            let id = db.last_insert_rowid();
            set_prices(db, &session, id, &input.prices)?;
            Ok(Json(json!({ "id": id })))
        })
        .await
}

pub async fn change_prices(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Prices>,
) -> ApiResult<Json<Value>> {
    app.db
        .write(move |db| {
            db.query_row("SELECT 1 FROM products WHERE id = ?1", [id], |_| Ok(()))
                .optional()?
                .ok_or_else(ApiError::not_found)?;
            set_prices(db, &session, id, &input)?;
            Ok(Json(json!(prices(db, id)?)))
        })
        .await
}

/// An exact code or barcode wins outright, so a scan never picks a similar product.
pub async fn search(
    State(app): State<App>,
    session: Session,
    Query(query): Query<Search>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let q = query.q.trim();
            let mut found = list(db, "code = ?1 OR barcode = ?1", q)?;
            if found.is_empty() {
                found = list(
                    db,
                    "name LIKE ?1 ESCAPE '\\' OR code LIKE ?1 ESCAPE '\\'",
                    &like(q),
                )?;
            }
            let shop = session.shop().ok();
            for product in &mut found {
                let id = product["id"].as_i64().unwrap_or_default();
                product["prices"] = json!(prices(db, id)?);
                product["stock_here"] = match shop {
                    Some(shop) => json!(on_hand(db, shop, id)?.0),
                    None => Value::Null,
                };
            }
            Ok(Json(json!(found)))
        })
        .await
}

fn list(db: &Connection, clause: &str, arg: &str) -> ApiResult<Vec<Value>> {
    let sql = format!(
        "SELECT id, code, barcode, name, brand, product_group, subgroup, sale_unit,
                purchase_unit, units_per_purchase_unit
         FROM products WHERE {clause} ORDER BY name, id LIMIT 30"
    );
    let rows = db
        .prepare_cached(&sql)?
        .query_map([arg], |row| {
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
            }))
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// Quantity of one product in every shop. No prices, values or sales.
pub async fn stock_everywhere(
    State(app): State<App>,
    _: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db
                .prepare_cached(
                    "SELECT s.id, s.name, COALESCE(k.qty, 0) FROM shops s
                     LEFT JOIN stock k ON k.shop_id = s.id AND k.product_id = ?1 ORDER BY s.id",
                )?
                .query_map([id], |row| {
                    Ok(json!({
                        "shop_id": row.get::<_, i64>(0)?,
                        "shop": row.get::<_, String>(1)?,
                        "qty": row.get::<_, i64>(2)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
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
    db.prepare_cached(
        "INSERT INTO stock (shop_id, product_id, qty, value_cents) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT DO UPDATE SET qty = qty + excluded.qty,
                                   value_cents = value_cents + excluded.value_cents",
    )?
    .execute([source.shop, product, qty, value])?;
    record_move(db, source, product, qty, value)
}

/// Takes stock at moving average cost and returns that cost.
/// The last unit out takes whatever value is left, so rounding never piles up.
pub fn stock_out(db: &Connection, source: Source, product: i64, qty: i64) -> ApiResult<i64> {
    let (held, value) = on_hand(db, source.shop, product)?;
    if held < qty {
        return Err(ApiError::conflict("not_enough_stock")
            .with(json!({ "product_id": product, "on_hand": held })));
    }
    let cost = money::share(value, qty, held);
    db.prepare_cached(
        "UPDATE stock SET qty = qty - ?3, value_cents = value_cents - ?4
         WHERE shop_id = ?1 AND product_id = ?2",
    )?
    .execute([source.shop, product, qty, cost])?;
    record_move(db, source, product, -qty, -cost)?;
    Ok(cost)
}

fn record_move(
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
