//! Linked codes: a packing code, such as a dozen, stands for a number of pieces.
//!
//! Stock is only ever held in pieces, under the piece code. A packing code has no stock
//! and no prices of its own: both follow from the piece.

use axum::Json;
use axum::extract::{Path, State};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::products::{self, Source};
use crate::rights::Right;

const MAX_UNITS: i64 = 10_000;

/// The code that holds the stock, and how many of its units one `product` is.
#[derive(Clone, Copy)]
pub struct Holder {
    pub id: i64,
    pub units: i64,
}

impl Holder {
    pub fn of(db: &Connection, product: i64) -> ApiResult<Self> {
        db.prepare_cached(
            "SELECT COALESCE(base_product_id, id), base_units FROM products WHERE id = ?1",
        )?
        .query_row([product], |row| {
            Ok(Self {
                id: row.get(0)?,
                units: row.get(1)?,
            })
        })
        .optional()?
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
        let now = Holder::of(db, id).map_err(|_| ApiError::not_found())?;
        let replaced = match link {
            Some(link) => set(db, session, id, link.base_product_id, link.units)?,
            None if now.id != id => {
                remove(db, id)?;
                Value::Null
            }
            None => Value::Null,
        };
        Ok(Json(json!({ "id": id, "replaced_prices": replaced })))
    })
    .await
}

/// Returns the packing code's own prices that differed from the piece's, if any.
pub fn set(db: &Connection, session: &Session, id: i64, base: i64, units: i64) -> ApiResult<Value> {
    if base == id {
        return Err(ApiError::invalid("invalid_link"));
    }
    if !(1..=MAX_UNITS).contains(&units) {
        return Err(ApiError::invalid("invalid_quantity"));
    }
    let has_packs = db
        .prepare_cached("SELECT 1 FROM products WHERE base_product_id = ?1")?
        .exists([id])?;
    if has_packs || Holder::of(db, base)?.id != base {
        return Err(ApiError::conflict("link_too_deep"));
    }
    let on_the_way = db
        .prepare_cached(
            "SELECT 1 FROM transfer_lines WHERE product_id = ?1
               AND (left_qty > 0 OR counted_qty > received_qty + ignored_qty)",
        )?
        .exists([id])?;
    if on_the_way {
        return Err(ApiError::conflict("goods_on_the_way").with(json!({ "product_id": id })));
    }
    let own = if Holder::of(db, id)?.id == id {
        products::prices(db, id)?
    } else {
        Default::default()
    };
    turn_into_pieces(db, session, id, base, units)?;
    db.execute("DELETE FROM prices WHERE product_id = ?1", [id])?;
    db.execute(
        "UPDATE products SET base_product_id = ?2, base_units = ?3,
             linked_after_move = (SELECT COALESCE(MAX(id), 0) FROM stock_moves)
         WHERE id = ?1",
        [id, base, units],
    )?;
    let derived = products::prices(db, id)?;
    let mut replaced = serde_json::Map::new();
    for (level, old) in own {
        let new = derived.get(&level).copied();
        if new != Some(old) {
            products::log_price(db, session, id, level, Some(old), new)?;
            replaced.insert(level.to_string(), json!(old));
        }
    }
    Ok(Value::Object(replaced))
}

/// Stock the packing code still holds becomes pieces at the same cost.
fn turn_into_pieces(
    db: &Connection,
    session: &Session,
    id: i64,
    base: i64,
    units: i64,
) -> ApiResult<()> {
    let held: Vec<(i64, i64)> = db
        .prepare_cached("SELECT shop_id, qty FROM stock WHERE product_id = ?1 AND qty <> 0")?
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let date = clock::text(clock::today());
    for (shop, qty) in held {
        let source = Source {
            shop,
            user: session.user_id,
            date: &date,
            kind: "opening",
            ref_id: None,
        };
        let pieces = Holder { id: base, units }.pieces(qty.abs())?;
        if qty > 0 {
            let cost = products::stock_out(db, source, id, qty)?;
            products::stock_in(db, source, base, pieces, cost)?;
        } else {
            // Packs that were sold without being there now come out of the pieces.
            let cost = products::stock_out_below_zero(db, source, base, pieces)?;
            products::stock_in(db, source, id, -qty, cost)?;
        }
    }
    Ok(())
}

/// The code stands alone again, with no stock, at the prices it had while linked.
fn remove(db: &Connection, id: i64) -> ApiResult<()> {
    let prices = products::prices(db, id)?;
    db.execute(
        "UPDATE products SET base_product_id = NULL, base_units = 1 WHERE id = ?1",
        [id],
    )?;
    for (level, price) in prices {
        db.execute(
            "INSERT INTO prices (product_id, level, price_cents) VALUES (?1, ?2, ?3)",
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
        .transpose()?
        .map(|held| held.0);
    // Only full packs. The loose pieces are sold under their own code.
    product["stock_here"] = json!(held.map(|pieces| pieces.div_euclid(holder.units)));
    let fields = |row: &rusqlite::Row| {
        Ok(json!({
            "id": row.get::<_, i64>(0)?,
            "code": row.get::<_, String>(1)?,
            "name": row.get::<_, String>(2)?,
            "sale_unit": row.get::<_, String>(3)?,
            "units": row.get::<_, i64>(4)?,
        }))
    };
    product["base"] = Value::Null;
    if holder.id != id {
        let mut base = db
            .prepare_cached("SELECT id, code, name, sale_unit, ?2 FROM products WHERE id = ?1")?
            .query_row([holder.id, holder.units], fields)?;
        base["stock_here"] = json!(held);
        product["base"] = base;
    }
    let packs: Vec<Value> = db
        .prepare_cached(
            "SELECT id, code, name, sale_unit, base_units FROM products
             WHERE base_product_id = ?1 ORDER BY base_units, id",
        )?
        .query_map([id], fields)?
        .collect::<Result<_, _>>()?;
    product["packs"] = json!(packs);
    Ok(())
}
