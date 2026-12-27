use std::collections::{BTreeMap, HashMap};

use crate::db::{self, Asked, Connection, Params, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name, Unusual};
use crate::auth::{Caller, Session};
use crate::catalog::{self, Catalog};
use crate::clock;
use crate::costs;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::layers::{Cost, scale};
use crate::links::{self, Holder};
use crate::money;
use crate::parties::{optional, required};
use crate::photos;
use crate::rights::Right;
use crate::sales::MAX_LINES;
use crate::stock;
use crate::text;
use crate::transfers;
use crate::vouchers::{Edit, PRODUCT_VERSION, Replaced, parse, require_all};

/// The most products one search returns.
const SHOWN: usize = 30;
/// The lines of a long order.
const MOST_TEXTS: usize = 100;
/// The points of an exact code or barcode. A code that begins with the text gets 2000 at most.
const EXACT: i32 = 3000;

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

/// Changes prices one after another, in this order, and gives those that are different now. The
/// database is only asked once and told once, because a purchase can bring a thousand prices.
pub fn set_prices(
    db: &Connection,
    session: &Session,
    steps: &[(i64, &Prices)],
) -> ApiResult<Vec<Value>> {
    let steps = steps.iter().filter(|(_, prices)| !prices.is_empty());
    let mut ids: Vec<i64> = steps.clone().map(|(product, _)| *product).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    ids.sort_unstable();
    ids.dedup();
    let (goods, mut own) = lock_prices(db, &ids)?;
    // What becomes of each price of its own, and what the price history says.
    let mut wanted: BTreeMap<(i64, i64), Option<i64>> = BTreeMap::new();
    let mut history: Vec<PriceChange> = Vec::new();
    let mut changed = Vec::new();
    for &(product, prices) in steps {
        let (base, units, name) = goods.get(&product).ok_or(db::Error::NoRow)?;
        for (&level, &price) in prices {
            if !(1..=5).contains(&level) {
                return Err(ApiError::invalid("invalid_price_level"));
            }
            let price = price.filter(|price| *price != 0);
            // Without a price of its own, a packing code follows the piece.
            let follows = base.and_then(|base| own.get(&(base, level)).map(|cents| cents * units));
            let before = own.get(&(product, level)).copied();
            let old = before.or(follows);
            if old == price {
                continue;
            }
            session.require(Right::ChangePrices)?;
            match price {
                Some(price) => own.insert((product, level), money::check_cents(price)?),
                None => own.remove(&(product, level)),
            };
            let new = price.or(follows);
            if new != old {
                history.push((product, level, old, new));
            }
            // Also when it costs the same for now, but no longer has a price of its own.
            if price != before {
                wanted.insert((product, level), price);
                changed.push(
                    json!({ "product": name, "level": level, "old_cents": old, "new_cents": new }),
                );
            }
        }
    }
    save_prices(db, wanted)?;
    log_prices(db, session, &history)?;
    Ok(changed)
}

/// The piece code of a packing code, how many pieces it is, and what people call it.
type Priced = (Option<i64>, i64, String);
/// By product and level, without those that only follow from the piece.
type OwnPrices = HashMap<(i64, i64), i64>;
/// Product, level, old and new price.
type PriceChange = (i64, i64, Option<i64>, Option<i64>);

/// Some products and their prices, and also the prices of their pieces. Two changes of one price
/// at the same time would write down the wrong old one, so others wait until this is saved.
fn lock_prices(db: &Connection, ids: &[i64]) -> ApiResult<(HashMap<i64, Priced>, OwnPrices)> {
    db.later(
        "SELECT 1 FROM products WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE",
        params![ids],
    )?;
    let goods = db.ask(
        "SELECT id, base_product_id, base_units, CONCAT_WS(' ', code, name)
         FROM products WHERE id = ANY($1)",
        params![ids],
        |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?))),
    )?;
    let own = db.ask(
        "SELECT product_id, level, price_cents FROM prices WHERE product_id = ANY($1)
         UNION
         SELECT r.product_id, r.level, r.price_cents
         FROM products p JOIN prices r ON r.product_id = p.base_product_id
         WHERE p.id = ANY($1)",
        params![ids],
        |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)),
    )?;
    Ok((
        goods.all()?.into_iter().collect(),
        own.all()?.into_iter().collect(),
    ))
}

/// `None` takes a price away.
fn save_prices(db: &Connection, wanted: BTreeMap<(i64, i64), Option<i64>>) -> ApiResult<()> {
    let (set, gone): (Vec<_>, Vec<_>) = wanted.into_iter().partition(|(_, price)| price.is_some());
    if !gone.is_empty() {
        let (ids, levels): (Vec<i64>, Vec<i64>) = gone.into_iter().map(|(at, _)| at).unzip();
        db.later(
            "DELETE FROM prices p USING UNNEST($1::BIGINT[], $2::BIGINT[]) n(id, level)
             WHERE p.product_id = n.id AND p.level = n.level",
            params![ids, levels],
        )?;
    }
    if !set.is_empty() {
        let (at, prices): (Vec<_>, Vec<Option<i64>>) = set.into_iter().unzip();
        let (ids, levels): (Vec<i64>, Vec<i64>) = at.into_iter().unzip();
        db.later(
            "INSERT INTO prices (product_id, level, price_cents)
             SELECT * FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::BIGINT[])
             ON CONFLICT (product_id, level) DO UPDATE SET price_cents = excluded.price_cents",
            params![ids, levels, prices],
        )?;
    }
    Ok(())
}

/// Writes down that somebody changed prices and nothing else.
pub fn tell_prices(
    db: &Connection,
    session: &Session,
    products: &[i64],
    changed: Vec<Value>,
) -> ApiResult<()> {
    if changed.is_empty() {
        activity::nothing_new(db);
        return Ok(());
    }
    let mut did = Did::new("price_change");
    if let [product] = products {
        did = did.of(*product).called(Name::Product(*product));
    }
    did.with("prices", changed)
        .unusual(Unusual::PriceChanged, true)
        .save(db, session)
}

fn log_prices(db: &Connection, session: &Session, history: &[PriceChange]) -> ApiResult<()> {
    if history.is_empty() {
        return Ok(());
    }
    let numbers = |of: fn(&PriceChange) -> i64| history.iter().map(of).collect::<Vec<_>>();
    let cents = |of: fn(&PriceChange) -> Option<i64>| history.iter().map(of).collect::<Vec<_>>();
    db.later(
        "INSERT INTO price_changes (product_id, level, old_cents, new_cents, user_id, created_at)
         SELECT c.product, c.level, c.old, c.new, $5, $6
         FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::BIGINT[], $4::BIGINT[]) WITH ORDINALITY
             AS c(product, level, old, new, position)
         ORDER BY c.position",
        params![
            numbers(|step| step.0),
            numbers(|step| step.1),
            cents(|step| step.2),
            cents(|step| step.3),
            session.user_id,
            clock::now()
        ],
    )?;
    Ok(())
}

/// The price of a product at one level.
pub type PriceRow = (i64, i64, i64);

/// For a product p, each level comes from its own price first, then its piece code.
/// A LEFT JOIN also keeps goods without a price (for example, a free line).
pub const LEVELS: &str = "LATERAL (
    SELECT level, price_cents, true AS own FROM prices WHERE product_id = p.id
    UNION ALL
    SELECT r.level, r.price_cents * p.base_units, false
    FROM prices r WHERE r.product_id = p.base_product_id
      AND NOT EXISTS (SELECT 1 FROM prices own WHERE own.product_id = p.id AND own.level = r.level)
) price";

pub fn ask_prices<'a>(db: &'a Connection, products: &[i64]) -> ApiResult<Asked<'a, PriceRow>> {
    Ok(db.ask(
        &format!(
            "SELECT p.id, price.level, price.price_cents FROM products p
                  CROSS JOIN {LEVELS} WHERE p.id = ANY($1)"
        ),
        params![products],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?)
}

/// By product and level.
pub fn price_lists(asked: Asked<PriceRow>) -> ApiResult<HashMap<i64, BTreeMap<i64, i64>>> {
    let mut lists: HashMap<i64, BTreeMap<i64, i64>> = HashMap::new();
    for (product, level, price) in asked.all()? {
        lists.entry(product).or_default().insert(level, price);
    }
    Ok(lists)
}

pub fn prices(db: &Connection, product: i64) -> ApiResult<BTreeMap<i64, i64>> {
    Ok(price_lists(ask_prices(db, &[product])?)?
        .remove(&product)
        .unwrap_or_default())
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
        .is_some_and(|url| !url.starts_with("https://") && !photos::is_address(url))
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
    set_prices(db, user, &[(id, &prices)])?;
    Ok(id)
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    Json(input): Json<NewProduct>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        let id = insert(db, session, input.clone())?;
        Did::new("product")
            .of(id)
            .called(Name::Product(id))
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// Replaces a product's details. Needs the price right, because staff must not
/// be able to turn one product into another by accident.
pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new: body }: Edit<Value>,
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
            let replaced = Replaced::lock(db, "products", id, seen)?;
            check_scans(db, &new, id)?;
            db.execute(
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
            let changed = set_prices(db, session, &[(id, &prices)])?;
            let did = Did::new("product_change")
                .called(Name::Product(id))
                .unusual(Unusual::PriceChanged, !changed.is_empty());
            replaced.finish(db, session, did)?;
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
        let changed = set_prices(db, session, &[(id, &input)])?;
        tell_prices(db, session, &[id], changed)?;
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
    /// For counting the shelf: with the newest movement of each product.
    #[serde(default)]
    counting: bool,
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
    caller: Caller,
    Query(query): Query<Search>,
) -> ApiResult<Json<Value>> {
    let catalog = app.catalog.clone();
    let asks = caller.clone();
    let found = (app.db)
        .read(move |db| {
            // A scan has to be quick, so it asks who is there and what it is at once.
            let browses = query.ids.is_none() && query.browses();
            if !browses {
                db.keep_plans();
            }
            let session = asks.ask(db)?;
            let exact = match browses || query.ids.is_some() {
                true => None,
                false => Some(ask_exact(db, &query.q, SHOWN)?),
            };
            let session = session.done()?;
            let everywhere = match query.stock.as_deref() {
                None => false,
                Some("all") => true,
                Some(_) => return Err(ApiError::invalid("invalid_stock")),
            };
            let mut found = match (&query.ids, exact) {
                (Some(ids), _) => named(db, ids)?,
                (None, None) => browse(db, &session, &query, None, SHOWN)?,
                (None, Some(exact)) => {
                    let mut names = names_for(&catalog, &session);
                    let found = similar(db, &mut names, exact, &query.q, SHOWN)?;
                    found.into_iter().map(|(product, _)| product).collect()
                }
            };
            let holders = complete(db, &session, &mut found)?;
            if query.counting {
                let shop = session.shop()?;
                let moves = stock::newest_moves(db, shop, holders.values().map(|held| held.id))?;
                for product in &mut found {
                    let holder = holders.get(&id_of(product)).map(|held| held.id);
                    let newest = holder.and_then(|id| moves.get(&id)).copied();
                    product["last_move"] = json!(newest.unwrap_or(0));
                }
            }
            if everywhere {
                let mut stock = shops_stock(db, &session, &holders)?;
                for product in &mut found {
                    product["stock"] = json!(stock.remove(&id_of(product)));
                }
            }
            Ok(Json(Value::Array(found)))
        })
        .await;
    match found {
        Err(error) => Err(caller.refusal(&app, error).await),
        found => found,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Texts {
    texts: Vec<String>,
    most: usize,
}

/// For the lines of an order: the likeliest products for each text, with their points.
pub async fn likely(
    State(app): State<App>,
    session: Session,
    Json(asked): Json<Texts>,
) -> ApiResult<Json<Value>> {
    if asked.texts.len() > MOST_TEXTS || !(1..=10).contains(&asked.most) {
        return Err(ApiError::invalid("too_many_at_once"));
    }
    let turn = (app.order_turn.clone().acquire_owned().await).map_err(ApiError::internal)?;
    let catalog = app.catalog.clone();
    app.db
        .read(move |db| {
            let _turn = &turn;
            db.keep_plans();
            let mut names = names_for(&catalog, &session);
            let mut lists = Vec::with_capacity(asked.texts.len());
            // Each product once, although several lines can be like it.
            let mut products: BTreeMap<i64, Value> = BTreeMap::new();
            for text in &asked.texts {
                let mut likely = Vec::new();
                if !text::words(text).is_empty() {
                    let exact = ask_exact(db, text, asked.most)?;
                    for (product, points) in similar(db, &mut names, exact, text, asked.most)? {
                        likely.push((id_of(&product), product["exact"].clone(), points));
                        products.insert(id_of(&product), product);
                    }
                }
                lists.push(likely);
            }
            let mut products: Vec<Value> = products.into_values().collect();
            complete(db, &session, &mut products)?;
            let products: HashMap<i64, Value> = (products
                .into_iter()
                .map(|product| (id_of(&product), product)))
            .collect();
            let shown = |(id, exact, points): &(i64, Value, i32)| {
                let mut product = products[id].clone();
                product["exact"] = exact.clone();
                product["points"] = json!(points);
                product
            };
            let lists: Vec<Vec<Value>> = (lists
                .iter()
                .map(|likely| likely.iter().map(shown).collect()))
            .collect();
            Ok(Json(Value::Array(
                lists.into_iter().map(Value::Array).collect(),
            )))
        })
        .await
}

/// People who maintain products must be able to find the ones that are off sale.
fn names_for<'a>(catalog: &'a Catalog, session: &Session) -> catalog::Reader<'a> {
    catalog.reader(session.may(Right::ChangePrices))
}

/// The likeliest products for what was typed, with their points, once `ask_exact` was sent.
fn similar(
    db: &Connection,
    names: &mut catalog::Reader,
    exact: Asked<Value>,
    asked: &str,
    most: usize,
) -> ApiResult<Vec<(Value, i32)>> {
    let mut found = exact.all()?;
    let exact = !found.is_empty();
    let mut points = HashMap::new();
    if !exact {
        let likely = names.find(db, asked, most)?;
        let ids: Vec<i64> = likely.iter().map(|(id, _)| *id).collect();
        found = in_order(db, &ids)?;
        points.extend(likely);
    }
    let found = mark(found, exact);
    let points = |product: &Value| points.get(&id_of(product)).copied().unwrap_or(EXACT);
    Ok((found.into_iter())
        .map(|product| {
            let points = points(&product);
            (product, points)
        })
        .collect())
}

/// A scanned product that is off sale is shown as such, never swapped for a similar one.
fn ask_exact<'a>(db: &'a Connection, typed: &str, most: usize) -> ApiResult<Asked<'a, Value>> {
    ask_list(
        db,
        "LOWER(code) = LOWER($1) OR LOWER(barcode) = LOWER($1)",
        [text::code(typed)],
        most,
    )
}

fn mark(mut products: Vec<Value>, exact: bool) -> Vec<Value> {
    for product in &mut products {
        product["exact"] = json!(exact);
    }
    products
}

/// Products of a group or brand by name, after the one with the id `after_id`. `among` leaves
/// all others out.
pub fn browse(
    db: &Connection,
    session: &Session,
    query: &Search,
    among: Option<&[i64]>,
    limit: usize,
) -> ApiResult<Vec<Value>> {
    list(
        db,
        "($1::TEXT IS NULL OR product_group = $1) AND ($2::TEXT IS NULL OR subgroup = $2)
         AND ($3::TEXT IS NULL OR brand = $3) AND (active OR $4)
         AND ($5::BIGINT IS NULL OR (name, id) > (SELECT a.name, a.id FROM products a WHERE a.id = $5))
         AND NOT EXISTS (SELECT 1 FROM UNNEST($6::TEXT[]) word WHERE STRPOS(search_text, word) = 0)
         AND ($7::BIGINT[] IS NULL OR id = ANY($7))",
        params![
            query.group.as_deref().map(text::clean),
            query.subgroup.as_deref().map(text::clean),
            query.brand.as_deref().map(text::clean),
            session.may(Right::ChangePrices),
            query.after_id,
            text::words(&query.q),
            among
        ],
        limit,
    )
}

/// What people should choose from, not type again.
pub async fn choices(State(app): State<App>, _: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(|db| {
            let all = |sql: &str| db.query(sql, (), |row| row.get::<String>(0));
            let brands = all(
                "SELECT DISTINCT brand FROM products WHERE brand IS NOT NULL ORDER BY 1",
            )?;
            let units = all("SELECT sale_unit FROM products UNION SELECT purchase_unit FROM products ORDER BY 1")?;
            let pairs: Vec<(String, Option<String>)> = db.query(
                // Also from the goods, which can still have another spelling from before.
                "SELECT product_group, subgroup FROM products WHERE product_group IS NOT NULL
                 UNION SELECT g.shown, s.name
                 FROM product_groups g LEFT JOIN product_subgroups s ON s.group_id = g.id
                 ORDER BY 1, 2",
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
pub fn named(db: &Connection, ids: &str) -> ApiResult<Vec<Value>> {
    in_order(db, &numbers(ids)?)
}

fn numbers(ids: &str) -> ApiResult<Vec<i64>> {
    let refused = || ApiError::invalid("invalid_ids");
    if ids.split(',').count() > MAX_LINES {
        return Err(refused());
    }
    let mut wanted: Vec<i64> = Vec::new();
    for id in ids.split(',') {
        let id = id.trim().parse().map_err(|_| refused())?;
        if !wanted.contains(&id) {
            wanted.push(id);
        }
    }
    Ok(wanted)
}

/// The products with these numbers, as far as they exist.
fn in_order(db: &Connection, ids: &[i64]) -> ApiResult<Vec<Value>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut found: HashMap<i64, Value> = list(db, "id = ANY($1)", params![ids], ids.len())?
        .into_iter()
        .map(|product| (id_of(&product), product))
        .collect();
    Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
}

fn id_of(product: &Value) -> i64 {
    product["id"].as_i64().unwrap_or_default()
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let mut found = list(db, "id = $1", [id], 1)?;
            complete(db, &session, &mut found)?;
            found.pop().map(Json).ok_or_else(ApiError::not_found)
        })
        .await
}

/// Adds prices, linked codes and the stock of the caller's shop. Returns who holds the stock
/// of each product.
fn complete(
    db: &Connection,
    session: &Session,
    products: &mut [Value],
) -> ApiResult<HashMap<i64, Holder>> {
    let ids: Vec<i64> = products.iter().map(id_of).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    links::show(db, session.shop().ok(), &ids, products)
}

fn list(db: &Connection, clause: &str, args: impl Params, limit: usize) -> ApiResult<Vec<Value>> {
    Ok(ask_list(db, clause, args, limit)?.all()?)
}

fn ask_list<'a>(
    db: &'a Connection,
    clause: &str,
    args: impl Params,
    limit: usize,
) -> ApiResult<Asked<'a, Value>> {
    let sql = format!(
        "SELECT id, code, barcode, name, brand, product_group, subgroup, sale_unit,
                purchase_unit, units_per_purchase_unit, active, photo_url, {PRODUCT_VERSION}
         FROM products WHERE {clause} ORDER BY name, id LIMIT {limit}"
    );
    Ok(db.ask(&sql, args, |row| {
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
            "version": row.get::<i64>(12)?,
        }))
    })?)
}

/// Quantity of one product in every shop the caller may see.
pub async fn stock_everywhere(
    State(app): State<App>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let session = caller.ask(db)?.done()?;
            let holder = Holder::found(db, id)?;
            let mut stock = shops_stock(db, &session, &HashMap::from([(id, holder)]))?;
            Ok(Json(json!(stock.remove(&id))))
        })
        .await
}

/// What every shop the caller may see holds of each product.
fn shops_stock(
    db: &Connection,
    session: &Session,
    holders: &HashMap<i64, Holder>,
) -> ApiResult<HashMap<i64, Vec<Value>>> {
    let mut held_by: Vec<i64> = holders.values().map(|holder| holder.id).collect();
    held_by.sort_unstable();
    held_by.dedup();
    let shops = db.ask("SELECT id, name FROM shops ORDER BY id", (), |row| {
        Ok((row.get::<i64>(0)?, row.get::<String>(1)?))
    })?;
    let held = db.ask(
        "SELECT product_id, shop_id, qty FROM stock WHERE product_id = ANY($1)",
        params![held_by],
        |row| {
            let place: (i64, i64) = (row.get(0)?, row.get(1)?);
            Ok((place, row.get::<i64>(2)?))
        },
    )?;
    let coming = transfers::on_the_way(db, &held_by)?;
    let costs = match session.may(Right::SeeCosts) {
        true => Some(costs::newest(db, &held_by)?),
        false => None,
    };
    let mut shops = shops.all()?;
    let held: HashMap<(i64, i64), i64> = held.all()?.into_iter().collect();
    let coming: HashMap<(i64, i64), i64> = coming.all()?.into_iter().collect();
    let costs: Option<HashMap<i64, Cost>> = costs
        .map(|asked| Ok::<_, db::Error>(asked.all()?.into_iter().collect()))
        .transpose()?;
    if !session.may(Right::SeeOtherShopsStock) {
        let own = session.shop()?;
        shops.retain(|(id, _)| *id == own);
    }
    let mut stock = HashMap::with_capacity(holders.len());
    for (&product, holder) in holders {
        let cost = match &costs {
            Some(costs) => {
                let known = costs.get(&holder.id);
                Some(known.map(|known| scale(*known, holder.units)).transpose()?)
            }
            None => None,
        };
        let mut rows = Vec::with_capacity(shops.len());
        for (shop, name) in &shops {
            let held = held.get(&(holder.id, *shop)).copied().unwrap_or(0);
            let coming = coming.get(&(holder.id, *shop)).copied().unwrap_or(0);
            let mut shown = json!({
                "shop_id": shop,
                "shop": name,
                "qty": held.div_euclid(holder.units),
                "on_the_way_qty": coming / holder.units,
            });
            if holder.id != product {
                shown["loose_qty"] = json!(held.rem_euclid(holder.units));
                shown["base_qty"] = json!(held);
            }
            if let Some(cost) = cost {
                shown["unit_cost_cents"] = json!(cost);
            }
            rows.push(shown);
        }
        stock.insert(product, rows);
    }
    Ok(stock)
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
