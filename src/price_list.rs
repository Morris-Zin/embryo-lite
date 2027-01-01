//! The whole price list beside what goods cost, and changing many prices at once.
//!
//! A change of many prices is first shown and then made. What was shown has a mark. If any
//! of it is different when the change is made, nothing is saved. So two people who both raise
//! prices by 5% never raise them twice without seeing it.
//!
//! Every such change first keeps a copy of all prices, and going back to a copy is such a
//! change too.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::db::{self, Connection, Row, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::App;
use crate::activity::{Did, Unusual};
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::layers::scale;
use crate::links::Holder;
use crate::money::{self, MAX_CENTS};
use crate::parties::required;
use crate::products;
use crate::purchases::unit_cost;
use crate::rights::Right;
use crate::sellers::{self, SoldBy};
use crate::text;
use crate::vouchers::{parse, post_once};

/// Products in one answer of the list.
const PAGE: usize = 1000;
/// Products that are shown before a change. The counts are of all of them.
const SHOWN: usize = 500;
/// Prices that are typed and saved together.
const MAX_TYPED: usize = 500;
/// Copies that changes made by themselves. Those that people made are all shown.
const COPIES: i64 = 200;
const LEVELS: usize = 5;
/// Prices are whole kyat.
const KYAT: i64 = 100;
const MAX_ROUNDING: i64 = 10_000 * KYAT;
/// 1,000.00 percent.
const MAX_PERCENT: i64 = 100_000;

/// A product's price at each number, where it has one.
type Levels = [Option<i64>; LEVELS];

/// A code with the prices that are its own.
#[derive(Clone, Copy)]
struct Priced {
    /// For a packing code: the piece code, and how many pieces are in it.
    base: Option<i64>,
    units: i64,
    own: Levels,
}

type List = BTreeMap<i64, Priced>;

/// `family`: the products with all codes they are linked with, which follow each other's prices.
const FAMILIES: &str = "WITH holder AS (
         SELECT DISTINCT COALESCE(p.base_product_id, p.id) AS id
         FROM UNNEST($1::BIGINT[]) w(id) JOIN products p ON p.id = w.id),
     family AS (
         SELECT id FROM holder
         UNION ALL SELECT p.id FROM holder h JOIN products p ON p.base_product_id = h.id)";

/// The products with their families.
fn load(db: &Connection, ids: &[i64]) -> ApiResult<List> {
    let rows: Vec<(i64, Option<i64>, i64, Vec<i64>)> = db.query(
        &format!(
            "{FAMILIES}
             SELECT p.id, p.base_product_id, p.base_units,
                    ARRAY(SELECT x FROM prices r CROSS JOIN LATERAL UNNEST(ARRAY[r.level, r.price_cents])
                              WITH ORDINALITY u(x, place)
                          WHERE r.product_id = p.id ORDER BY r.level, place)
             FROM family f JOIN products p ON p.id = f.id"
        ),
        params![ids],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let mut list = List::new();
    for (id, base, units, prices) in rows {
        let mut own = Levels::default();
        for pair in prices.chunks_exact(2) {
            own[place(pair[0])?] = Some(pair[1]);
        }
        list.insert(id, Priced { base, units, own });
    }
    Ok(list)
}

/// Where the price with this number is.
fn place(level: i64) -> ApiResult<usize> {
    level
        .checked_sub(1)
        .and_then(|place| usize::try_from(place).ok())
        .filter(|place| *place < LEVELS)
        .ok_or_else(|| ApiError::invalid("invalid_price_level"))
}

/// The number of the price at this place.
fn level(place: usize) -> i64 {
    place as i64 + 1
}

/// What a code is sold for. A packing code without its own price costs as much as its pieces.
fn price(list: &List, id: i64, at: usize) -> Option<i64> {
    let code = list.get(&id)?;
    code.own[at].or_else(|| Some(list.get(&code.base?)?.own[at]? * code.units))
}

// ------------------------------------------------------------------ the list

/// A page of products by name, with every price and what the newest goods cost.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(query): Query<products::Search>,
    Query(from): Query<sellers::From>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ChangePrices)?;
    if from.chooses() {
        sellers::may_see(&session)?;
    }
    app.db
        .report(move |db| {
            // One more tells whether another page follows.
            let among = from.products(db)?;
            let mut found = products::browse(db, &session, &query, among.as_deref(), PAGE + 1)?;
            let more = found.len() > PAGE;
            found.truncate(PAGE);
            let mut found = add_prices(db, &session, found)?;
            if from.chooses() {
                sellers::add(db, &mut found)?;
            }
            let mut page = json!({ "more": more });
            page["products"] = Value::Array(found);
            Ok(Json(page))
        })
        .await
}

fn add_prices(
    db: &Connection,
    session: &Session,
    products: Vec<products::Product>,
) -> ApiResult<Vec<Value>> {
    let prices = products::ask_own_prices(db, &products)?;
    let costs = if session.may(Right::SeeCosts) {
        let holders = products.iter().map(|p| p.holder.id).collect();
        Some(costs(db, holders)?)
    } else {
        None
    };
    let prices = products::price_lists(prices)?;
    let mut found = Vec::with_capacity(products.len());
    for product in products {
        let holder = product.holder;
        let selling = product.selling_prices(&prices)?;
        let mut product = json!(product);
        product["prices"] = json!(selling.prices);
        if let Some(own) = selling.own_prices {
            product["own_prices"] = json!(own);
            product["base"] = json!({ "id": holder.id, "units": holder.units });
        }
        if let Some(costs) = &costs {
            product["cost"] = match costs.get(&holder.id) {
                Some(cost) => cost.of(holder.units)?,
                None => Value::Null,
            };
        }
        found.push(product);
    }
    Ok(found)
}

/// What one product costs, as the price list shows it.
pub async fn cost(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeCosts)?;
    app.db
        .read(move |db| {
            let holder = Holder::found(db, id)?;
            let costs = costs(db, vec![holder.id])?;
            let cost = costs.get(&holder.id).map(|cost| cost.of(holder.units));
            Ok(Json(json!({ "cost": cost.transpose()? })))
        })
        .await
}

/// What the newest goods of a code that holds stock cost.
struct Cost {
    /// Day, pieces, what the goods cost and what bringing them cost.
    bought: Option<(String, i64, i64, i64)>,
    /// Goods that were never bought here still have a cost, but nobody knows its parts.
    known: Option<(i64, i64)>,
}

impl Cost {
    /// For one unit of a code that has `units` pieces. The two parts always add up.
    fn of(&self, units: i64) -> ApiResult<Value> {
        if let Some((date, pieces, goods, freight)) = &self.bought {
            let total = unit_cost(goods + freight, *pieces, units);
            let goods = unit_cost(*goods, *pieces, units);
            return Ok(
                json!({ "purchase_cents": goods, "transport_cents": total - goods,
                              "total_cents": total, "date": date }),
            );
        }
        let Some(known) = self.known else {
            return Ok(Value::Null);
        };
        Ok(json!({ "purchase_cents": null, "transport_cents": null,
                   "total_cents": scale(known, units)?, "date": null }))
    }
}

/// By the code that holds the stock: its newest purchase in any shop, free goods included.
/// Current links choose which receipt to show. As in links::converted, follow each
/// line from the code that held it on arrival. When those goods reached today's
/// holder, count the pieces they became, even if the pack was changed since.
/// Keep the quantity in NUMERIC until the final sum. Beyond i64::MAX every
/// allowed unit cost already rounds down to zero.
fn costs(db: &Connection, mut holders: Vec<i64>) -> ApiResult<HashMap<i64, Cost>> {
    holders.sort_unstable();
    holders.dedup();
    let rows = db.query(
        "SELECT h.id, b.business_date, b.pieces, b.goods, b.freight, k.qty, k.value_cents
         FROM UNNEST($1::BIGINT[]) h(id)
         LEFT JOIN known_costs k ON k.product_id = h.id
         LEFT JOIN LATERAL (
             SELECT newest.business_date,
                    LEAST(SUM(o.stock_qty * COALESCE(history.units,
                        CASE WHEN o.stock_product_id = h.id THEN o.units ELSE code.base_units END)),
                        $2::BIGINT)::BIGINT AS pieces,
                    SUM(o.amount_cents)::BIGINT AS goods, SUM(o.freight_cents)::BIGINT AS freight
             FROM (SELECT v.id, v.business_date
                   FROM (SELECT h.id UNION ALL
                         SELECT x.id FROM products x WHERE x.base_product_id = h.id) code(id)
                   JOIN purchase_lines l ON l.product_id = code.id
                   JOIN purchases v ON v.id = l.purchase_id
                   WHERE NOT v.voided ORDER BY v.business_date DESC, v.id DESC LIMIT 1) newest
             JOIN purchase_lines o ON o.purchase_id = newest.id
             JOIN products code ON code.id = o.product_id
                  AND h.id IN (code.id, code.base_product_id)
             LEFT JOIN LATERAL (
                 WITH RECURSIVE held(product_id, units, movement, conversion) AS (
                     SELECT m.product_id, o.units::NUMERIC, m.id, 0::BIGINT
                     FROM stock_moves m
                     WHERE m.kind = 'purchase' AND m.ref_id = o.purchase_id
                       AND m.product_id = COALESCE(o.stock_product_id, o.product_id)
                       AND EXISTS (SELECT 1 FROM product_conversions WHERE product_id = m.product_id)
                     UNION ALL
                     SELECT c.base_product_id, a.units * c.units, a.movement, c.id
                     FROM held a CROSS JOIN LATERAL (
                         SELECT base_product_id, units, id FROM product_conversions
                         WHERE product_id = a.product_id AND linked_after_move >= a.movement
                           AND id > a.conversion
                         ORDER BY linked_after_move, id LIMIT 1
                     ) c
                 )
                 SELECT CASE WHEN product_id = h.id THEN units END AS units
                 FROM held ORDER BY conversion DESC LIMIT 1
             ) history ON true
             GROUP BY newest.business_date) b ON true",
        params![holders, i64::MAX],
        |row| {
            let bought = match row.get::<Option<String>>(1)? {
                Some(date) => Some((date, row.get(2)?, row.get(3)?, row.get(4)?)),
                None => None,
            };
            let known = match row.get::<Option<i64>>(5)? {
                Some(qty) => Some((qty, row.get(6)?)),
                None => None,
            };
            Ok((row.get(0)?, Cost { bought, known }))
        },
    )?;
    Ok(rows.into_iter().collect())
}

// ------------------------------------------------------------------ typed prices

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Typed {
    prices: Vec<TypedPrice>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TypedPrice {
    product_id: i64,
    level: i64,
    /// What the list showed, or `null` where it showed nothing.
    seen_cents: Value,
    /// `null` takes the price away. A packing code then follows its piece again.
    price_cents: Value,
}

/// Saves prices that were typed into the list. Sending them again changes nothing.
pub async fn typed(
    State(app): State<App>,
    session: Session,
    Json(input): Json<Typed>,
) -> ApiResult<Json<Value>> {
    if input.prices.is_empty() || input.prices.len() > MAX_TYPED {
        return Err(ApiError::invalid("invalid_lines"));
    }
    app.write_as(session, move |db, session| {
        session.require(Right::ChangePrices)?;
        let mut ids: Vec<i64> = input.prices.iter().map(|typed| typed.product_id).collect();
        ids.sort_unstable();
        ids.dedup();
        lock::product_list(db)?;
        lock_prices(db, &ids)?;
        let before = load(db, &ids)?;
        let mut wanted: Vec<(i64, products::Prices)> = Vec::new();
        for typed in &input.prices {
            let id = typed.product_id;
            let new = parse::<Option<i64>>(&typed.price_cents)?.filter(|price| *price != 0);
            let seen = parse::<Option<i64>>(&typed.seen_cents)?;
            let at = place(typed.level)?;
            if !before.contains_key(&id) {
                return Err(ApiError::unknown_product(id));
            }
            let now = price(&before, id, at);
            // A lost answer makes the same come twice.
            let done = now == new || (new.is_none() && before[&id].own[at].is_none());
            if now != seen && !done {
                return Err(ApiError::conflict("price_changed").with(json!({
                    "product_id": id, "level": typed.level, "seen_cents": now })));
            }
            wanted.push((id, products::Prices::from([(typed.level, new)])));
        }
        // A piece comes first, because the prices of its packing codes may follow from it.
        wanted.sort_by_key(|(id, _)| before[id].base.is_some());
        let steps: Vec<_> = wanted.iter().map(|(id, one)| (*id, one)).collect();
        let changed = products::set_prices(db, session, &steps)?;
        products::tell_prices(db, session, &ids, changed)?;
        let found = products::in_order(db, &ids)?;
        let found = add_prices(db, session, found)?;
        let mut page = json!({});
        page["products"] = Value::Array(found);
        Ok(Json(page))
    })
    .await
}

/// Nobody else changes these prices, or those that follow from them, until this is saved.
/// Comes after `lock::product_list`, which keeps the codes and their links as they are.
fn lock_prices(db: &Connection, ids: &[i64]) -> ApiResult<()> {
    db.query(
        &format!(
            "{FAMILIES}
             SELECT 1 FROM products WHERE id IN (SELECT id FROM family)
             ORDER BY id FOR NO KEY UPDATE"
        ),
        params![ids],
        |_| Ok(()),
    )?;
    Ok(())
}

// ------------------------------------------------------------------ many at once

/// Which prices change, and how.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Change {
    /// Either these products, or those that are in one of the brands, one of the groups and
    /// one of the subgroups, as far as any are named, or `all` of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    products: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    brands: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    groups: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    subgroups: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    all: bool,
    /// Only those of them that this supplier sells.
    #[serde(skip_serializing_if = "Option::is_none")]
    supplier_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sold_by: Option<SoldBy>,
    levels: Vec<i64>,
    /// Exactly one of the next four. 550 is 5.5%, and below 0 makes goods cheaper.
    #[serde(skip_serializing_if = "Option::is_none")]
    percent_hundredths: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    add_cents: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    set_cents: Option<i64>,
    /// Back to the prices of this copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    copy_id: Option<i64>,
    /// New prices are rounded to the nearest multiple of this.
    #[serde(skip_serializing_if = "Option::is_none")]
    round_to_cents: Option<i64>,
    /// The mark of what the person was shown. Only for making the change.
    #[serde(skip_serializing_if = "Option::is_none")]
    seen: Option<String>,
}

#[derive(Clone, Copy)]
enum How {
    Percent(i64),
    Add(i64),
    Set(i64),
    Copy(i64),
}

impl Change {
    /// Checks everything that can be checked without the database.
    fn check(mut self) -> ApiResult<(Self, How)> {
        let filters = [&mut self.brands, &mut self.groups, &mut self.subgroups];
        let mut filtered = false;
        for names in filters {
            for name in names.iter_mut() {
                *name = text::clean(name);
            }
            filtered |= !names.is_empty();
        }
        // Who sells them can be the only filter, or leave out some of what the others chose.
        filtered |= self.from().chooses() && self.products.is_none() && !self.all;
        let ways = [self.products.is_some(), filtered, self.all];
        if ways.iter().filter(|way| **way).count() != 1 {
            return Err(ApiError::invalid("which_products"));
        }
        self.levels.sort_unstable();
        self.levels.dedup();
        for level in &self.levels {
            place(*level)?;
        }
        if self.levels.is_empty() {
            return Err(ApiError::invalid("invalid_price_level"));
        }
        let ways = [
            self.percent_hundredths.map(How::Percent),
            self.add_cents.map(How::Add),
            self.set_cents.map(How::Set),
            self.copy_id.map(How::Copy),
        ];
        let mut ways = ways.into_iter().flatten();
        let (Some(how), None) = (ways.next(), ways.next()) else {
            return Err(ApiError::invalid("which_change"));
        };
        let right = match how {
            How::Percent(percent) => percent > -10_000 && percent <= MAX_PERCENT && percent != 0,
            How::Add(cents) => cents != 0 && cents.abs() <= MAX_CENTS,
            How::Set(cents) => (1..=MAX_CENTS).contains(&cents),
            How::Copy(_) => true,
        };
        if !right {
            return Err(ApiError::invalid("invalid_amount"));
        }
        if let Some(step) = self.round_to_cents {
            let rounds = matches!(how, How::Percent(_) | How::Add(_));
            if !rounds || !(KYAT..=MAX_ROUNDING).contains(&step) || step % KYAT != 0 {
                return Err(ApiError::invalid("invalid_rounding"));
            }
        }
        Ok((self, how))
    }

    fn from(&self) -> sellers::From {
        sellers::From {
            supplier_id: self.supplier_id,
            sold_by: self.sold_by,
        }
    }

    fn allowed(&self, session: &Session) -> ApiResult<()> {
        may_change_many(session)?;
        match self.from().chooses() {
            true => sellers::may_see(session),
            false => Ok(()),
        }
    }

    fn targets(&self, db: &Connection) -> ApiResult<Vec<i64>> {
        let among = self.from().products(db)?;
        let any = |names: &[String]| match names {
            [] => None,
            names => Some(names.to_vec()),
        };
        Ok(db.query(
            "SELECT id FROM products
             WHERE ($1::BIGINT[] IS NULL OR id = ANY($1)) AND ($2::TEXT[] IS NULL OR brand = ANY($2))
               AND ($3::TEXT[] IS NULL OR product_group = ANY($3))
               AND ($4::TEXT[] IS NULL OR subgroup = ANY($4))
               AND ($5::BIGINT[] IS NULL OR id = ANY($5))
             ORDER BY id",
            params![
                self.products,
                any(&self.brands),
                any(&self.groups),
                any(&self.subgroups),
                among
            ],
            |row| row.get(0),
        )?)
    }
}

/// A new price by a percentage or an amount. Where rounding would turn a rise into a fall, or
/// the other way round, or leave nothing of a price, the price stays as it is.
fn changed(old: i64, how: How, step: i64) -> ApiResult<i64> {
    let (old, step) = (i128::from(old), i128::from(step));
    let (by, exact) = match how {
        How::Percent(percent) => (percent, old * (10_000 + i128::from(percent))),
        How::Add(cents) => (cents, (old + i128::from(cents)) * 10_000),
        How::Set(cents) | How::Copy(cents) => return Ok(cents),
    };
    let step_exact = step * 10_000;
    let rounded = (exact + step_exact / 2).div_euclid(step_exact) * step;
    let new = match by > 0 {
        _ if rounded <= 0 && exact > 0 => old,
        true => rounded.max(old),
        false => rounded.min(old),
    };
    i64::try_from(new).map_err(|_| ApiError::invalid("invalid_amount"))
}

/// One price that will be different.
#[derive(PartialEq, Eq)]
struct Difference {
    product: i64,
    at: usize,
    old: Option<i64>,
    new: Option<i64>,
    /// A packing code that nobody changes, but whose piece costs something else now.
    follows: bool,
}

struct Plan {
    /// What each code's own prices become. `None` lets a packing code follow its piece.
    own: Vec<(i64, usize, Option<i64>)>,
    differences: Vec<Difference>,
    /// Prices that were chosen but stay as they are, because of the rounding.
    same: usize,
    /// Prices of products that are newer than the copy, so they stay.
    not_in_copy: usize,
    /// Packing codes with their own price that stay, while their piece costs something else.
    packs_left: usize,
}

impl Plan {
    fn make(db: &Connection, change: &Change, how: How, targets: &[i64]) -> ApiResult<Self> {
        let before = load(db, targets)?;
        let copy = match how {
            How::Copy(id) => Some(Copy::load(db, id)?),
            _ => None,
        };
        let chosen: HashSet<i64> = targets.iter().copied().collect();
        let step = change.round_to_cents.unwrap_or(KYAT);
        let mut after = before.clone();
        let (mut own, mut same, mut not_in_copy) = (Vec::new(), 0, 0);
        let mut too_low = Vec::new();
        for &id in targets {
            let code = before[&id];
            for &level in &change.levels {
                let at = place(level)?;
                let old = price(&before, id, at);
                let new = if let Some(copy) = &copy {
                    if id > copy.newest_product {
                        not_in_copy += usize::from(old.is_some());
                        continue;
                    }
                    copy.price(id, level, &code)
                } else {
                    let set = matches!(how, How::Set(_));
                    let follows = code.own[at].is_none()
                        && code.base.is_some_and(|base| chosen.contains(&base));
                    if (follows || old.is_none()) && !set {
                        continue;
                    }
                    let new = changed(old.unwrap_or_default(), how, step)?;
                    if new <= 0 {
                        too_low.push(id);
                        continue;
                    }
                    if Some(new) == old {
                        same += 1;
                        continue;
                    }
                    Some(money::check_cents(new)?)
                };
                if new != code.own[at] {
                    own.push((id, at, new));
                    if let Some(code) = after.get_mut(&id) {
                        code.own[at] = new;
                    }
                }
            }
        }
        if !too_low.is_empty() {
            too_low.dedup();
            too_low.truncate(SHOWN);
            return Err(ApiError::invalid("price_too_low").with(json!({ "product_ids": too_low })));
        }
        let mut differences = Vec::new();
        let mut packs_left = HashSet::new();
        for (&id, code) in &before {
            for at in 0..LEVELS {
                let (old, new) = (price(&before, id, at), price(&after, id, at));
                let follows = after[&id].own[at] == code.own[at];
                // A restored copy can add or remove an override with the same
                // amount. Include it in the preview and the product's revision.
                if old != new || !follows {
                    differences.push(Difference {
                        product: id,
                        at,
                        old,
                        new,
                        follows,
                    });
                } else if let (Some(base), Some(_), true) = (code.base, code.own[at], follows)
                    && !chosen.contains(&id)
                    && price(&before, base, at) != price(&after, base, at)
                {
                    packs_left.insert(id);
                }
            }
        }
        Ok(Self {
            own,
            differences,
            same,
            not_in_copy,
            packs_left: packs_left.len(),
        })
    }

    /// The same for the same change of the same prices, and never for another one.
    fn mark(&self) -> String {
        let mut hash = Sha256::new();
        for (id, at, new) in &self.own {
            hash.update(format!("{id} {at} {new:?}\n"));
        }
        for it in &self.differences {
            hash.update(format!(
                "{} {} {:?} {:?}\n",
                it.product, it.at, it.old, it.new
            ));
        }
        hex::encode(&hash.finalize()[..16])
    }

    fn counts(&self) -> Value {
        let products: HashSet<i64> = self.differences.iter().map(|it| it.product).collect();
        json!({
            "changed_products": products.len(),
            "changed_prices": self.differences.len(),
            "same_prices": self.same,
            "not_in_copy": self.not_in_copy,
            "packs_left": self.packs_left,
        })
    }

    fn show(&self, db: &Connection) -> ApiResult<Value> {
        let ids: HashSet<i64> = self.differences.iter().map(|it| it.product).collect();
        let ids: Vec<i64> = ids.into_iter().collect();
        let mut lines: Vec<Value> = db.query(
            "SELECT id AS product_id, code, name, brand, sale_unit AS unit, active FROM products
             WHERE id = ANY($1) ORDER BY name, id LIMIT $2",
            params![ids, SHOWN as i64],
            object,
        )?;
        let shown: HashSet<i64> = lines
            .iter()
            .filter_map(|it| it["product_id"].as_i64())
            .collect();
        let mut prices: HashMap<i64, Vec<Value>> = HashMap::new();
        for it in &self.differences {
            if !shown.contains(&it.product) {
                continue;
            }
            prices.entry(it.product).or_default().push(json!({
                "level": level(it.at), "old_cents": it.old, "new_cents": it.new,
                "follows": it.follows }));
        }
        for line in &mut lines {
            let id = line["product_id"].as_i64().unwrap_or_default();
            line["prices"] = json!(prices.remove(&id));
        }
        let mut shown = self.counts();
        shown["seen"] = json!(self.mark());
        shown["lines"] = json!(lines);
        Ok(shown)
    }

    fn save(&self, db: &Connection, session: &Session) -> ApiResult<()> {
        let (mut ids, mut levels, mut prices) = (Vec::new(), Vec::new(), Vec::new());
        for (id, at, new) in &self.own {
            ids.push(*id);
            levels.push(level(*at));
            prices.push(*new);
        }
        db.execute(
            "DELETE FROM prices p USING UNNEST($1::BIGINT[], $2::BIGINT[], $3::BIGINT[]) n(id, level, price)
             WHERE p.product_id = n.id AND p.level = n.level AND n.price IS NULL",
            params![ids, levels, prices],
        )?;
        db.execute(
            "INSERT INTO prices (product_id, level, price_cents)
             SELECT * FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::BIGINT[]) n(id, level, price)
             WHERE n.price IS NOT NULL
             ON CONFLICT (product_id, level) DO UPDATE SET price_cents = excluded.price_cents",
            params![ids, levels, prices],
        )?;
        let (mut ids, mut levels) = (Vec::new(), Vec::new());
        let (mut old, mut new) = (Vec::new(), Vec::new());
        // A price that only follows is written down with the piece, as everywhere else.
        for it in self.differences.iter().filter(|it| !it.follows) {
            ids.push(it.product);
            levels.push(level(it.at));
            old.push(it.old);
            new.push(it.new);
        }
        db.execute(
            "INSERT INTO price_changes (product_id, level, old_cents, new_cents, user_id, created_at)
             SELECT n.*, $5, $6
             FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::BIGINT[], $4::BIGINT[]) n",
            params![ids, levels, old, new, session.user_id, clock::now()],
        )?;
        Ok(())
    }
}

fn may_change_many(session: &Session) -> ApiResult<()> {
    session.require(Right::ChangePrices)?;
    session.require(Right::ChangeManyPrices)
}

/// Shows what a change would do. Saves nothing.
pub async fn preview(
    State(app): State<App>,
    session: Session,
    Json(change): Json<Change>,
) -> ApiResult<Json<Value>> {
    change.allowed(&session)?;
    let (change, how) = change.check()?;
    app.db
        .report(move |db| {
            let targets = change.targets(db)?;
            Plan::make(db, &change, how, &targets)?.show(db).map(Json)
        })
        .await
}

/// Changes many prices, as far as they are still what the person was shown.
pub async fn change(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    may_change_many(&session)?;
    let (change, how) = parse::<Change>(&body)?.check()?;
    change.allowed(&session)?;
    let seen = change.seen.clone().ok_or_else(|| {
        ApiError::invalid("all_fields_required").with(json!({ "missing": ["seen"] }))
    })?;
    post_once(
        &app,
        session,
        &headers,
        "/price-list/changes",
        body,
        move |db, session| {
            change.allowed(session)?;
            // No product changes its brand, group or link from here on.
            lock::product_list(db)?;
            let targets = change.targets(db)?;
            lock_prices(db, &targets)?;
            let plan = Plan::make(db, &change, how, &targets)?;
            if plan.mark() != seen {
                return Err(ApiError::conflict("prices_changed"));
            }
            if plan.own.is_empty() {
                return Err(ApiError::invalid("nothing_to_change"));
            }
            let mut answer = plan.counts();
            let mut about = json!(change);
            if let Some(about) = about.as_object_mut() {
                about.remove("seen");
                about.remove("products");
                if let Some(supplier) = change.supplier_id {
                    about.insert("supplier".into(), json!(sellers::name(db, supplier)?));
                }
                about.insert(
                    "changed_products".into(),
                    answer["changed_products"].clone(),
                );
                about.insert("changed_prices".into(), answer["changed_prices"].clone());
            }
            answer["copy_id"] = json!(Copy::keep(db, session, "", Some(&about))?);
            plan.save(db, session)?;
            Did::new("price_change")
                .with("many", about)
                .unusual(Unusual::PriceChanged, true)
                .save(db, session)?;
            Ok(answer)
        },
    )
    .await
}

// ------------------------------------------------------------------ copies

/// Every price at one moment.
struct Copy {
    /// By product and price number.
    prices: HashMap<(i64, i64), i64>,
    /// Packing codes with their piece code, and how many pieces were in them.
    packs: HashMap<i64, (i64, i64)>,
    /// Products with a higher number did not exist yet.
    newest_product: i64,
}

impl Copy {
    fn load(db: &Connection, id: i64) -> ApiResult<Self> {
        type Lists = ([Vec<i64>; 6], i64);
        let read = |row: &Row| -> db::Result<Lists> {
            let lists = [
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ];
            Ok((lists, row.get(6)?))
        };
        let sql = "SELECT products, levels, prices, packs, bases, units, newest_product
                   FROM price_copies WHERE id = $1";
        let ([products, levels, prices, packs, bases, units], newest_product) = db
            .query_opt(sql, [id], read)?
            .ok_or_else(ApiError::not_found)?;
        Ok(Self {
            prices: products.into_iter().zip(levels).zip(prices).collect(),
            packs: packs
                .into_iter()
                .zip(bases.into_iter().zip(units))
                .collect(),
            newest_product,
        })
    }

    /// The price of its own that a code needs to cost what it did then. `None` when it had no
    /// price, or followed the piece that it still belongs to.
    fn price(&self, id: i64, level: i64, now: &Priced) -> Option<i64> {
        self.prices.get(&(id, level)).copied().or_else(|| {
            let (base, units) = *self.packs.get(&id)?;
            let follows = now.base == Some(base) && now.units == units;
            let piece = self.prices.get(&(base, level)).filter(|_| !follows)?;
            Some(piece * units)
        })
    }

    /// Comes after `lock::product_list`, so that no product with a lower number is still missing.
    fn keep(
        db: &Connection,
        session: &Session,
        name: &str,
        change: Option<&Value>,
    ) -> ApiResult<i64> {
        Ok(db.insert(
            "INSERT INTO price_copies (name, user_id, created_at, change, products, levels, prices,
                                       packs, bases, units, newest_product)
             SELECT $1, $2, $3, $4, r.*, p.*
             FROM (SELECT COALESCE(ARRAY_AGG(product_id ORDER BY product_id, level), '{}'),
                          COALESCE(ARRAY_AGG(level ORDER BY product_id, level), '{}'),
                          COALESCE(ARRAY_AGG(price_cents ORDER BY product_id, level), '{}')
                   FROM prices) r,
                  (SELECT COALESCE(ARRAY_AGG(id) FILTER (WHERE base_product_id IS NOT NULL), '{}'),
                          COALESCE(ARRAY_AGG(base_product_id) FILTER (WHERE base_product_id IS NOT NULL), '{}'),
                          COALESCE(ARRAY_AGG(base_units) FILTER (WHERE base_product_id IS NOT NULL), '{}'),
                          COALESCE(MAX(id), 0)
                   FROM products) p
             RETURNING id",
            params![
                name,
                session.user_id,
                clock::now(),
                change.map(ToString::to_string)
            ],
        )?)
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCopy {
    name: String,
}

/// Keeps a copy of all prices as they are now.
pub async fn keep_copy(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let name = required(&parse::<NewCopy>(&body)?.name, "name_required")?;
    post_once(
        &app,
        session,
        &headers,
        "/price-list/copies",
        body,
        move |db, session| {
            may_change_many(session)?;
            lock::product_list(db)?;
            let id = Copy::keep(db, session, &name, None)?;
            Did::new("price_copy")
                .of(id)
                .numbered(&name)
                .save(db, session)?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

pub async fn copies(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    may_change_many(&session)?;
    app.db
        .read(move |db| {
            let mut rows: Vec<Value> = db.query(
                "SELECT c.id, c.name, u.username, c.created_at, c.change
                 FROM price_copies c JOIN users u ON u.id = c.user_id
                 WHERE c.change IS NULL OR c.id IN
                     (SELECT id FROM price_copies WHERE change IS NOT NULL ORDER BY id DESC LIMIT $1)
                 ORDER BY c.id DESC",
                [COPIES],
                object,
            )?;
            for row in &mut rows {
                if let Some(change) = row["change"].as_str() {
                    let mut change: Value =
                        serde_json::from_str(change).map_err(ApiError::internal)?;
                    if let Some(about) = change.as_object_mut()
                        && sellers::may_see(&session).is_err()
                    {
                        about.remove("supplier");
                        about.remove("supplier_id");
                    }
                    row["change"] = change;
                }
            }
            Ok(Json(json!(rows)))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rise_rounds_to_the_nearest_step() {
        let raise = |old, percent, step| changed(old, How::Percent(percent), step).unwrap();
        assert_eq!(raise(100_000, 1_000, 100), 110_000);
        // 1,157.625 kyat.
        assert_eq!(raise(110_250, 500, 100), 115_800);
        assert_eq!(raise(110_250, 500, 5_000), 115_000);
        assert_eq!(raise(110_000, 550, 1_000), 116_000);
        assert_eq!(raise(5_000, -500, 20_000), 5_000, "never nothing");
    }

    #[test]
    fn rounding_never_turns_a_change_around() {
        for old in (100..60_000).step_by(700) {
            for step in [100, 1_000, 5_000, 10_000] {
                for by in [1, 250, 500, 3_000] {
                    assert!(changed(old, How::Percent(by), step).unwrap() >= old);
                    assert!(changed(old, How::Percent(-by), step).unwrap() <= old);
                    assert!(changed(old, How::Add(by * 100), step).unwrap() >= old);
                    assert!(changed(old, How::Add(-by * 100), step).unwrap() <= old);
                }
            }
        }
    }
}
