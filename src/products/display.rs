use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, State};
use serde::Serialize;

use super::{Product, SellingPrices, ask_own_prices, price_lists};
use crate::App;
use crate::auth::{Caller, Session};
use crate::costs;
use crate::db::{Connection, params};
use crate::error::{ApiError, ApiResult};
use crate::layers::{Cost, scale};
use crate::links::Holder;
use crate::rights::Right;
use crate::transfers;

#[derive(Serialize)]
pub struct Shown {
    #[serde(flatten)]
    pub product: Product,
    #[serde(flatten)]
    selling: SellingPrices,
    stock_here: Option<i64>,
    base: Option<Base>,
    packs: Vec<Pack>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_move: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stock: Option<Vec<InShop>>,
}

#[derive(Clone, Serialize)]
struct Label {
    id: i64,
    code: String,
    name: String,
    sale_unit: String,
}

#[derive(Serialize)]
struct Pack {
    #[serde(flatten)]
    label: Label,
    units: i64,
}

#[derive(Serialize)]
struct Base {
    #[serde(flatten)]
    label: Label,
    units: i64,
    stock_here: Option<i64>,
}

pub(super) fn complete(
    db: &Connection,
    session: &Session,
    products: Vec<Product>,
    counting: bool,
    everywhere: bool,
) -> ApiResult<Vec<Shown>> {
    if counting {
        session.shop()?;
    }
    if products.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::with_capacity(products.len());
    let mut bases = Vec::new();
    let mut holders = Vec::with_capacity(products.len());
    for product in &products {
        ids.push(product.id);
        holders.push(product.holder.id);
        if product.id != product.holder.id {
            bases.push(product.holder.id);
        }
    }
    let packs = db.ask(
        "SELECT id, code, name, sale_unit, base_units, base_product_id FROM products
         WHERE base_product_id = ANY($1) ORDER BY base_units, id",
        params![ids],
        |row| {
            Ok((
                row.get::<i64>(5)?,
                Pack {
                    label: Label::read(row)?,
                    units: row.get(4)?,
                },
            ))
        },
    )?;
    let pieces = if bases.is_empty() {
        None
    } else {
        Some(db.ask(
            "SELECT id, code, name, sale_unit FROM products WHERE id = ANY($1)",
            params![bases],
            Label::read,
        )?)
    };
    let prices = ask_own_prices(db, &products)?;
    let stock = Availability::read(db, session, &holders, everywhere)?;
    let prices = price_lists(prices)?;
    let mut packs_of: HashMap<i64, Vec<Pack>> = HashMap::new();
    for (base, pack) in packs.all()? {
        packs_of.entry(base).or_default().push(pack);
    }
    let mut labels = HashMap::new();
    if let Some(pieces) = pieces {
        for piece in pieces.all()? {
            labels.insert(piece.id, piece);
        }
    }

    let mut shown = Vec::with_capacity(products.len());
    for product in products {
        let holder = product.holder;
        let id = product.id;
        let (qty, last_move) = stock.here(holder);
        let selling = product.selling_prices(&prices)?;
        let mut base = None;
        if id != holder.id {
            let label = labels
                .get(&holder.id)
                .ok_or_else(|| ApiError::unknown_product(holder.id))?;
            base = Some(Base {
                label: label.clone(),
                units: holder.units,
                stock_here: qty,
            });
        }
        shown.push(Shown {
            product,
            selling,
            stock_here: qty.map(|q| q.div_euclid(holder.units)),
            base,
            packs: packs_of.remove(&id).unwrap_or_default(),
            exact: None,
            last_move: counting.then_some(last_move),
            stock: everywhere.then(|| stock.shops(id, holder)).transpose()?,
        });
    }
    Ok(shown)
}

impl Label {
    fn read(row: &crate::db::Row) -> crate::db::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            code: row.get(1)?,
            name: row.get(2)?,
            sale_unit: row.get(3)?,
        })
    }
}

#[derive(Serialize)]
pub struct InShop {
    shop_id: i64,
    shop: String,
    qty: i64,
    on_the_way_qty: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    loose_qty: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_qty: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit_cost_cents: Option<Option<i64>>,
}

struct Availability {
    here: Option<i64>,
    shops: Vec<(i64, String)>,
    held: HashMap<(i64, i64), (i64, i64)>,
    coming: HashMap<(i64, i64), i64>,
    costs: Option<HashMap<i64, Cost>>,
}

impl Availability {
    fn read(
        db: &Connection,
        session: &Session,
        holders: &[i64],
        everywhere: bool,
    ) -> ApiResult<Self> {
        let here = session.shop().ok();
        let all = everywhere && session.may(Right::SeeOtherShopsStock);
        let held = if all || here.is_some() {
            let read =
                |row: &crate::db::Row| Ok(((row.get(0)?, row.get(1)?), (row.get(2)?, row.get(3)?)));
            let sql =
                "SELECT product_id, shop_id, qty, last_move FROM stock WHERE product_id = ANY($1)";
            Some(if all {
                db.ask(sql, params![holders], read)?
            } else {
                db.ask(
                    &format!("{sql} AND shop_id = $2"),
                    params![holders, here],
                    read,
                )?
            })
        } else {
            None
        };
        let mut stock = Self {
            here,
            shops: Vec::new(),
            held: HashMap::new(),
            coming: HashMap::new(),
            costs: None,
        };
        if everywhere {
            let shops = db.ask("SELECT id, name FROM shops ORDER BY id", (), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            let coming = transfers::on_the_way(db, holders)?;
            let costs = session
                .may(Right::SeeCosts)
                .then(|| costs::newest(db, holders))
                .transpose()?;
            stock.shops = shops.all()?;
            if !all {
                let own = session.shop()?;
                stock.shops.retain(|(id, _)| *id == own);
            }
            stock.coming = coming.all()?.into_iter().collect();
            if let Some(costs) = costs {
                stock.costs = Some(costs.all()?.into_iter().collect());
            }
        }
        if let Some(held) = held {
            stock.held = held.all()?.into_iter().collect();
        }
        Ok(stock)
    }

    fn here(&self, holder: Holder) -> (Option<i64>, i64) {
        let Some(shop) = self.here else {
            return (None, 0);
        };
        let (qty, newest) = self
            .held
            .get(&(holder.id, shop))
            .copied()
            .unwrap_or_default();
        (Some(qty), newest)
    }

    fn shops(&self, product: i64, holder: Holder) -> ApiResult<Vec<InShop>> {
        let cost = match &self.costs {
            Some(costs) => Some(
                costs
                    .get(&holder.id)
                    .map(|c| scale(*c, holder.units))
                    .transpose()?,
            ),
            None => None,
        };
        let pack = product != holder.id;
        let mut rows = Vec::with_capacity(self.shops.len());
        for (shop_id, name) in &self.shops {
            let key = (holder.id, *shop_id);
            let (qty, _) = self.held.get(&key).copied().unwrap_or_default();
            let coming = self.coming.get(&key).copied().unwrap_or(0);
            rows.push(InShop {
                shop_id: *shop_id,
                shop: name.clone(),
                qty: qty.div_euclid(holder.units),
                on_the_way_qty: coming / holder.units,
                loose_qty: pack.then(|| qty.rem_euclid(holder.units)),
                base_qty: pack.then_some(qty),
                unit_cost_cents: cost,
            });
        }
        Ok(rows)
    }
}

/// Quantity of one product in every shop the caller may see.
pub async fn stock_everywhere(
    State(app): State<App>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<InShop>>> {
    app.db
        .read(move |db| {
            db.keep_plans();
            let session = caller.ask(db)?.done()?;
            let holder = Holder::found(db, id)?;
            let stock = Availability::read(db, &session, &[holder.id], true)?;
            Ok(Json(stock.shops(id, holder)?))
        })
        .await
}
