//! Linked codes: a packing code, such as a dozen, stands for a number of pieces.
//!
//! Stock is only ever held in pieces, under the piece code, so a packing code has no stock
//! of its own. It can have its own prices. Those it lacks follow from the piece.

use std::collections::HashMap;

use crate::db::{Asked, Connection, lock, params};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::layers::Layers;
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

/// What a unit of `product` that was there at `movement` has become since, if anything.
pub fn converted(db: &Connection, product: i64, movement: i64) -> ApiResult<Option<Holder>> {
    follow(db, product, movement, 0, false)
}

/// Where a unit of `product` goes that left at `movement` and comes back now, after it went
/// through every link up to `last`. It becomes the pieces that the goods left behind became, but
/// stays with a code that stands alone again.
pub fn back_to(db: &Connection, product: i64, movement: i64, last: i64) -> ApiResult<Holder> {
    match follow(db, product, movement, last, true)? {
        Some(holder) => Ok(holder),
        None => Ok(Holder::of(db, product)?),
    }
}

/// Two links in a row may have no stock movement between them, so their own order counts too.
fn follow(
    db: &Connection,
    product: i64,
    movement: i64,
    last: i64,
    only_linked: bool,
) -> ApiResult<Option<Holder>> {
    let mut holder = Holder {
        id: product,
        units: 1,
    };
    let mut after = last;
    while let Some((base, units, next)) = db.query_opt(
        "SELECT c.base_product_id, c.units, c.id
         FROM product_conversions c JOIN products p ON p.id = c.product_id
         WHERE c.product_id = $1 AND c.linked_after_move >= $2 AND c.id > $3
           AND (p.base_product_id IS NOT NULL OR NOT $4)
         ORDER BY c.id LIMIT 1",
        params![holder.id, movement, after, only_linked],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )? {
        holder = Holder {
            id: base,
            units: holder.pieces(units)?,
        };
        after = next;
    }
    Ok((after != last).then_some(holder))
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
        lock::product_list(db)?;
        let now = Holder::found(db, id)?;
        match &link {
            // A repeated save must not dismiss a count that is still open.
            Some(link)
                if now.id != id && (link.base_product_id, link.units) == (now.id, now.units) => {}
            Some(link) => set(db, session, id, link.base_product_id, link.units)?,
            None if now.id != id => {
                // Its prices follow from the piece until this is saved.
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
    // With a new size or another piece, only what comes in from now on follows the new link.
    db.execute(
        "INSERT INTO product_conversions (product_id, linked_after_move, base_product_id, units)
         SELECT id, (SELECT COALESCE(MAX(id), 0) FROM stock_moves), $2, $3
         FROM products WHERE id = $1 AND base_product_id IS NULL",
        [id, base, units],
    )?;
    turn_into_pieces(db, session, id, base, units)?;
    stock_checks::overtake(db, None, &[id, base])?;
    db.execute(
        "UPDATE products SET base_product_id = $2, base_units = $3,
             count_from = CASE WHEN count_from = -1 THEN 0 ELSE nextval('stock_changes') END,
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
                let goods = Layers::one(holder.pieces(qty)?, cost);
                stock.put_moved(source, id, base, &goods, true)?;
            }
        } else {
            // Packs that were sold without being there now come out of the pieces.
            stock.pass_below_zero(source, id, base, pieces)?;
        }
    }
    stock.save()
}

/// The code stands alone again, with no stock, at the prices it had while linked.
fn remove(db: &Connection, id: i64) -> ApiResult<()> {
    let prices = products::prices(db, id)?;
    db.execute(
        "UPDATE products SET base_product_id = NULL, base_units = 1,
             count_from = nextval('stock_changes') WHERE id = $1",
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
