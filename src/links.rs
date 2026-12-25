//! Linked codes: a packing code, such as a dozen, stands for a number of pieces.
//!
//! Stock is only ever held in pieces, under the piece code, so a packing code has no stock
//! of its own. It can have its own prices. Those it lacks follow from the piece.

use std::collections::HashMap;

use crate::db::{self, Asked, Connection, lock, params};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::products;
use crate::rights::Right;
use crate::stock::{Source, Stock};
use crate::stock_checks;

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
    Ok(ask_codes(db, products)?.all()?.into_iter().collect())
}

pub fn ask_codes<'a>(db: &'a Connection, products: &[i64]) -> ApiResult<Asked<'a, (i64, Code)>> {
    Ok(db.ask(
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
    )?)
}

impl Holder {
    pub fn of(db: &Connection, product: i64) -> ApiResult<Self> {
        codes(db, &[product])?
            .get(&product)
            .map(|code| code.holder)
            .ok_or_else(|| ApiError::unknown_product(product))
    }

    /// For a product that the request is about, not one that a voucher names.
    pub fn found(db: &Connection, product: i64) -> ApiResult<Self> {
        let codes = codes(db, &[product])?;
        let code = codes.get(&product).ok_or_else(ApiError::not_found)?;
        Ok(code.holder)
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
        let now = Holder::found(db, id)?;
        match &link {
            Some(link) => set(db, session, id, link.base_product_id, link.units)?,
            None if now.id != id => {
                // Its prices follow from the piece until this is saved.
                lock::product_list(db)?;
                for code in [id.min(now.id), id.max(now.id)] {
                    lock::row(db, "products", code)?;
                }
                remove(db, id)?;
            }
            None => {}
        }
        let after = Holder::found(db, id)?;
        if (now.id, now.units) == (after.id, after.units) {
            activity::nothing_new(db);
        } else {
            Did::new("product_link")
                .of(id)
                .called(Name::Product(id))
                .about(
                    link.as_ref()
                        .map(|link| Name::Product(link.base_product_id)),
                )
                .with("units", link.as_ref().map(|link| link.units))
                .save(db, session)?;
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
    stock_checks::overtake(db, None, &[id, base])?;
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
    let mut stock = Stock::while_nobody_sells(db, session.user_id, &date, &shops, vec![id, base])?;
    for (shop, qty) in held {
        let source = Source {
            shop,
            kind: "opening",
            ref_id: None,
            line: None,
            adjustment: None,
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

/// The links of some products and their stock in one shop, on their way from the database.
pub struct Linked<'a> {
    shop: Option<i64>,
    own: Asked<'a, (i64, i64)>,
    packs: Asked<'a, (i64, Value)>,
    codes: Asked<'a, (i64, Code)>,
    held: Asked<'a, (i64, i64)>,
}

/// Asks for what `show` needs.
pub fn ask<'a>(db: &'a Connection, shop: Option<i64>, ids: &[i64]) -> ApiResult<Linked<'a>> {
    let own = db.ask(
        "SELECT product_id, level FROM prices WHERE product_id = ANY($1) ORDER BY level",
        params![ids],
        |row| Ok((row.get::<i64>(0)?, row.get::<i64>(1)?)),
    )?;
    let packs = db.ask(
        "SELECT id, code, name, sale_unit, base_units, base_product_id FROM products
         WHERE base_product_id = ANY($1) ORDER BY base_units, id",
        params![ids],
        |row| Ok((row.get::<i64>(5)?, linked(row, row.get(4)?)?)),
    )?;
    let codes = ask_codes(db, ids)?;
    let held = db.ask(
        "SELECT p.id, k.qty FROM products p
         JOIN stock k ON k.product_id = COALESCE(p.base_product_id, p.id) AND k.shop_id = $2
         WHERE p.id = ANY($1)",
        params![ids, shop],
        |row| Ok((row.get::<i64>(0)?, row.get::<i64>(1)?)),
    )?;
    Ok(Linked {
        shop,
        own,
        packs,
        codes,
        held,
    })
}

/// Adds `base`, with its stock in the caller's shop, and `packs` to each product. Returns who
/// holds the stock of each.
pub fn show(
    db: &Connection,
    asked: Linked,
    products: &mut [Value],
) -> ApiResult<HashMap<i64, Holder>> {
    let Linked {
        shop,
        own,
        packs,
        codes,
        held,
    } = asked;
    let holders: HashMap<i64, Holder> = (codes.all()?.into_iter())
        .map(|(id, code)| (id, code.holder))
        .collect();
    let mut own_prices: HashMap<i64, Vec<i64>> = HashMap::new();
    for (product, level) in own.all()? {
        own_prices.entry(product).or_default().push(level);
    }
    let mut packs_of: HashMap<i64, Vec<Value>> = HashMap::new();
    for (base, pack) in packs.all()? {
        packs_of.entry(base).or_default().push(pack);
    }

    let bases: Vec<i64> = holders
        .iter()
        .filter(|(id, holder)| holder.id != **id)
        .map(|(_, holder)| holder.id)
        .collect();
    let bases: HashMap<i64, Value> = match bases.as_slice() {
        [] => HashMap::new(),
        bases => db
            .query(
                "SELECT id, code, name, sale_unit FROM products WHERE id = ANY($1)",
                params![bases],
                |row| Ok((row.get(0)?, linked(row, 1)?)),
            )?
            .into_iter()
            .collect(),
    };
    let held: HashMap<i64, i64> = held.all()?.into_iter().collect();

    for product in products {
        let id = product["id"].as_i64().unwrap_or_default();
        let holder = *holders
            .get(&id)
            .ok_or_else(|| ApiError::unknown_product(id))?;
        let held = shop.map(|_| held.get(&id).copied().unwrap_or(0));
        // Only full packs. The loose pieces are sold under their own code.
        product["stock_here"] = json!(held.map(|pieces| pieces.div_euclid(holder.units)));
        product["base"] = Value::Null;
        product["own_prices"] = Value::Null;
        if let Some(base) = bases.get(&holder.id).filter(|_| holder.id != id) {
            product["own_prices"] = json!(own_prices.remove(&id).unwrap_or_default());
            product["base"] = base.clone();
            product["base"]["units"] = json!(holder.units);
            product["base"]["stock_here"] = json!(held);
        }
        product["packs"] = json!(packs_of.remove(&id).unwrap_or_default());
    }
    Ok(holders)
}

fn linked(row: &db::Row, units: i64) -> db::Result<Value> {
    Ok(json!({
        "id": row.get::<i64>(0)?,
        "code": row.get::<String>(1)?,
        "name": row.get::<String>(2)?,
        "sale_unit": row.get::<String>(3)?,
        "units": units,
    }))
}
