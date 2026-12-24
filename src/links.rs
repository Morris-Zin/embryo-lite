//! Linked codes: a packing code, such as a dozen, stands for a number of pieces.
//!
//! Stock is only ever held in pieces, under the piece code, so a packing code has no stock
//! of its own. It can have its own prices. Those it lacks follow from the piece.

use std::collections::HashMap;

use crate::db::{self, Connection, lock, params};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::products;
use crate::rights::Right;
use crate::stock::{Source, Stock};

const MAX_UNITS: i64 = 10_000;

/// The code that holds the stock, and how many of its units one `product` is.
#[derive(Clone, Copy)]
pub struct Holder {
    pub id: i64,
    pub units: i64,
}

/// What vouchers need to know about a product.
#[derive(Clone, Copy)]
pub struct Code {
    pub holder: Holder,
    pub active: bool,
    pub units_per_purchase_unit: i64,
}

/// Looks up the products on a voucher. Those that do not exist are missing in the answer.
pub fn codes(db: &Connection, products: &[i64]) -> ApiResult<HashMap<i64, Code>> {
    let rows = db.query(
        "SELECT id, COALESCE(base_product_id, id), base_units, active, units_per_purchase_unit
         FROM products WHERE id = ANY($1)",
        params![products],
        |row| {
            let holder = Holder {
                id: row.get(1)?,
                units: row.get(2)?,
            };
            let code = Code {
                holder,
                active: row.get(3)?,
                units_per_purchase_unit: row.get(4)?,
            };
            Ok((row.get(0)?, code))
        },
    )?;
    Ok(rows.into_iter().collect())
}

impl Holder {
    pub fn of(db: &Connection, product: i64) -> ApiResult<Self> {
        codes(db, &[product])?
            .get(&product)
            .map(|code| code.holder)
            .ok_or_else(|| ApiError::unknown_product(product))
    }

    /// `qty` of the product in the units its stock is held in.
    pub fn pieces(self, qty: i64) -> ApiResult<i64> {
        money::check_qty(qty.saturating_mul(self.units))
    }

    /// What vouchers store: empty when the product holds its own stock.
    pub fn stored(self, product: i64) -> Option<i64> {
        (self.id != product).then_some(self.id)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    base_product_id: i64,
    units: i64,
}

/// Links a packing code to its piece code, or takes the link away.
pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(link): Json<Option<Link>>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::ChangePrices)?;
        lock::change_links(db)?;
        let now = Holder::of(db, id).map_err(|_| ApiError::not_found())?;
        match &link {
            Some(link) => set(db, session, id, link.base_product_id, link.units)?,
            None if now.id != id => remove(db, id)?,
            None => {}
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub fn set(db: &Connection, session: &Session, id: i64, base: i64, units: i64) -> ApiResult<()> {
    if base == id {
        return Err(ApiError::invalid("invalid_link"));
    }
    if !(1..=MAX_UNITS).contains(&units) {
        return Err(ApiError::invalid("invalid_quantity"));
    }
    let has_packs = db.exists("SELECT 1 FROM products WHERE base_product_id = $1", [id])?;
    if has_packs || Holder::of(db, base)?.id != base {
        return Err(ApiError::conflict("link_too_deep"));
    }
    let on_the_way = db.exists(
        "SELECT 1 FROM transfer_lines WHERE product_id = $1
               AND (left_qty > 0 OR counted_qty > received_qty + ignored_qty)",
        [id],
    )?;
    if on_the_way {
        return Err(ApiError::conflict("goods_on_the_way").with(json!({ "product_id": id })));
    }
    turn_into_pieces(db, session, id, base, units)?;
    db.execute(
        "UPDATE products SET base_product_id = $2, base_units = $3,
             linked_after_move = (SELECT COALESCE(MAX(id), 0) FROM stock_moves)
         WHERE id = $1",
        [id, base, units],
    )?;
    Ok(())
}

/// Stock the packing code still holds becomes pieces at the same cost, in the same order.
fn turn_into_pieces(
    db: &Connection,
    session: &Session,
    id: i64,
    base: i64,
    units: i64,
) -> ApiResult<()> {
    let held: Vec<(i64, i64)> = db.query(
        "SELECT shop_id, qty FROM stock WHERE product_id = $1 AND qty <> 0 ORDER BY shop_id",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let shops: Vec<i64> = held.iter().map(|(shop, _)| *shop).collect();
    let date = clock::text(clock::today());
    let mut stock = Stock::lock(db, session.user_id, &date, &shops, [id, base])?;
    for (shop, qty) in held {
        let source = Source {
            shop,
            kind: "opening",
            ref_id: None,
            line: None,
        };
        let holder = Holder { id: base, units };
        let pieces = holder.pieces(qty.abs())?;
        if qty > 0 {
            for (qty, cost) in stock.take(source, id, qty)?.iter() {
                stock.put(source, base, holder.pieces(qty)?, cost)?;
            }
        } else {
            // Packs that were sold without being there now come out of the pieces.
            let taken = stock.take_below_zero(source, base, pieces)?;
            stock.put(source, id, -qty, taken.value())?;
        }
    }
    stock.save()
}

/// The code stands alone again, with no stock, at the prices it had while linked.
fn remove(db: &Connection, id: i64) -> ApiResult<()> {
    let prices = products::prices(db, id)?;
    db.execute(
        "UPDATE products SET base_product_id = NULL, base_units = 1 WHERE id = $1",
        [id],
    )?;
    for (level, price) in prices {
        db.execute(
            "INSERT INTO prices (product_id, level, price_cents) VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
            params![id, level, money::check_cents(price)?],
        )?;
    }
    Ok(())
}

/// Adds `base`, with its stock in the caller's shop, and `packs` to a product.
pub fn show(db: &Connection, shop: Option<i64>, product: &mut Value) -> ApiResult<()> {
    let id = product["id"].as_i64().unwrap_or_default();
    let holder = Holder::of(db, id)?;
    let held = shop
        .map(|shop| products::on_hand(db, shop, holder.id))
        .transpose()?;
    // Only full packs. The loose pieces are sold under their own code.
    product["stock_here"] = json!(held.map(|pieces| pieces.div_euclid(holder.units)));
    let fields = |row: &db::Row| {
        Ok(json!({
            "id": row.get::<i64>(0)?,
            "code": row.get::<String>(1)?,
            "name": row.get::<String>(2)?,
            "sale_unit": row.get::<String>(3)?,
            "units": row.get::<i64>(4)?,
        }))
    };
    product["base"] = Value::Null;
    product["own_prices"] = Value::Null;
    if holder.id != id {
        let own: Vec<i64> = db.query(
            "SELECT level FROM prices WHERE product_id = $1 ORDER BY level",
            [id],
            |row| row.get(0),
        )?;
        product["own_prices"] = json!(own);
        let mut base = db.query_one(
            "SELECT id, code, name, sale_unit, $2::BIGINT FROM products WHERE id = $1",
            [holder.id, holder.units],
            fields,
        )?;
        base["stock_here"] = json!(held);
        product["base"] = base;
    }
    let packs: Vec<Value> = db.query(
        "SELECT id, code, name, sale_unit, base_units FROM products
             WHERE base_product_id = $1 ORDER BY base_units, id",
        [id],
        fields,
    )?;
    product["packs"] = json!(packs);
    Ok(())
}
