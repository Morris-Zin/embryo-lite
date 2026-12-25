//! What the computers in a shop keep of the product list and the stock, so that staff can look
//! goods up while the line or the server is down.
//!
//! The server holds the newest state in memory and gives every change a number. A computer
//! names the last number it has and gets what changed since. Changes are found by reading the
//! database again and comparing, never by being told, so none can be missed.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, params};
use crate::error::{ApiError, ApiResult};
use crate::rights::Right;
use crate::short_names;
use crate::transfers;

/// Many computers ask, but the database is read again only after this long.
const FRESH: Duration = Duration::from_secs(5);
/// The product list is read when it says that it changed, and after this long in any case.
const LISTED: Duration = Duration::from_secs(600);
/// The most quantities in one answer, so that a slow line can carry it. A product counts for
/// as many of them as take the same room. Smaller answers would cost too many trips.
const PAGE: usize = 8000;
const PRODUCT: usize = 10;

pub struct Copies(Mutex<Held>);

struct Held {
    /// Another one after every start of the server, because the numbers begin again.
    start: String,
    last: u64,
    products: Vec<Product>,
    stock: Vec<Stock>,
    shops: Arc<[Shop]>,
    short_names: Vec<ShortName>,
    /// The change that brought the newest of them.
    named: u64,
    marks: Marks,
    /// When it was read, for the reader and for this server.
    as_of: i64,
    read: Option<Instant>,
    listed: Option<Instant>,
}

#[derive(Clone)]
struct Product {
    id: i64,
    change: u64,
    shown: Box<RawValue>,
}

/// What one shop has of a product, in the units its stock is held in.
#[derive(Clone, Copy)]
struct Stock {
    product: i64,
    shop: i64,
    qty: i64,
    coming: i64,
    change: u64,
}

#[derive(Clone, PartialEq, Serialize)]
struct Shop {
    id: i64,
    name: String,
}

/// Tells whether the product list has changed.
#[derive(Clone, Default, PartialEq)]
struct Marks {
    revision: i64,
    /// The newest price changes. Two of them can be saved in the other order than their
    /// numbers, so the newest one alone would not do.
    prices: Option<String>,
}

/// The word and what it stands for.
type ShortName = (String, String);

struct News {
    marks: Marks,
    short_names: Vec<ShortName>,
    products: Option<Vec<Product>>,
    stock: Vec<Stock>,
    shops: Vec<Shop>,
}

#[derive(Serialize)]
pub struct Answer {
    /// To be sent with the next question.
    after: String,
    /// There is more to fetch at once.
    more: bool,
    /// Whatever the computer holds is to be thrown away first.
    anew: bool,
    /// When all of this was read, in seconds since 1970.
    as_of: i64,
    shops: Vec<Shop>,
    /// All of them, whenever one has changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    short_names: Option<Vec<ShortName>>,
    products: Vec<Box<RawValue>>,
    /// Product, shop, quantity, and what is on its way there. Zero when left out.
    stock: Vec<[i64; 4]>,
}

#[derive(Deserialize)]
pub struct Asked {
    #[serde(default)]
    after: String,
}

impl Copies {
    pub fn new() -> Result<Self, getrandom::Error> {
        let mut start = [0; 8];
        getrandom::fill(&mut start)?;
        Ok(Self(Mutex::new(Held {
            start: hex::encode(start),
            last: 0,
            products: Vec::new(),
            stock: Vec::new(),
            shops: Arc::new([]),
            short_names: Vec::new(),
            named: 0,
            marks: Marks::default(),
            as_of: 0,
            read: None,
            listed: None,
        })))
    }
}

pub async fn changes(
    State(app): State<App>,
    session: Session,
    Query(asked): Query<Asked>,
) -> ApiResult<Json<Answer>> {
    // The owner can be signed in without a shop, and sees every one of them.
    let only = match session.may(Right::SeeOtherShopsStock) {
        true => None,
        false => Some(session.shop()?),
    };
    // Whoever comes while it is being read waits for that, and does not read it again.
    let mut held = app.copies.0.lock().await;
    if held.read.is_none_or(|read| read.elapsed() >= FRESH) {
        let began = Instant::now();
        let listed = held.listed.filter(|listed| listed.elapsed() < LISTED);
        let marks = listed.map(|_| held.marks.clone());
        let as_of = clock::now();
        let news = app.db.report(move |db| read(db, marks.as_ref())).await?;
        if news.products.is_some() {
            held.listed = Some(began);
        }
        held.take(news);
        held.as_of = as_of;
        held.read = Some(began);
    }
    Ok(Json(held.answer(&asked.after, only)))
}

fn read(db: &Connection, known: Option<&Marks>) -> ApiResult<News> {
    let marks = db.query_one(
        "SELECT (SELECT COALESCE(MAX(version), 0) FROM products),
                (SELECT MD5(STRING_AGG(id::TEXT, ',')) FROM
                     (SELECT id FROM price_changes ORDER BY id DESC LIMIT 5000) newest)",
        (),
        |row| {
            Ok(Marks {
                revision: row.get(0)?,
                prices: row.get(1)?,
            })
        },
    )?;
    let products = match known == Some(&marks) {
        true => None,
        false => Some(products(db)?),
    };
    let coming = transfers::all_on_the_way(db)?;
    let mut coming: HashMap<(i64, i64), i64> = coming.all()?.into_iter().collect();
    let mut stock = Vec::new();
    db.stream("SELECT product_id, shop_id, qty FROM stock", (), |row| {
        let (product, shop) = (row.get(0)?, row.get(1)?);
        stock.push(Stock {
            product,
            shop,
            qty: row.get(2)?,
            coming: coming.remove(&(product, shop)).unwrap_or(0),
            change: 0,
        });
        Ok(())
    })?;
    // Goods on their way to a shop that never had any.
    stock.extend(coming.into_iter().map(|((product, shop), coming)| Stock {
        product,
        shop,
        qty: 0,
        coming,
        change: 0,
    }));
    stock.sort_unstable_by_key(Stock::place);
    let shops = db.query("SELECT id, name FROM shops ORDER BY id", (), |row| {
        Ok(Shop {
            id: row.get(0)?,
            name: row.get(1)?,
        })
    })?;
    Ok(News {
        marks,
        short_names: short_names::ask(db)?.all()?,
        products,
        stock,
        shops,
    })
}

/// Every product as `GET /products` shows it, without the stock and without empty fields.
fn products(db: &Connection) -> ApiResult<Vec<Product>> {
    let mut products = Vec::new();
    db.stream(
        "WITH own AS (
             SELECT product_id, JSONB_OBJECT_AGG(level, price_cents) AS prices,
                    JSONB_AGG(level ORDER BY level) AS levels
             FROM prices GROUP BY product_id
         ), pack AS (
             SELECT base_product_id, JSONB_AGG(JSONB_BUILD_OBJECT('id', id, 'code', code,
                        'name', name, 'sale_unit', sale_unit, 'units', base_units)
                    ORDER BY base_units, id) AS packs
             FROM products WHERE base_product_id IS NOT NULL GROUP BY base_product_id
         )
         SELECT p.id, JSONB_STRIP_NULLS(JSONB_BUILD_OBJECT(
             'id', p.id, 'code', p.code, 'barcode', p.barcode, 'name', p.name, 'brand', p.brand,
             'group', p.product_group, 'subgroup', p.subgroup, 'sale_unit', p.sale_unit,
             'purchase_unit', p.purchase_unit,
             'units_per_purchase_unit', p.units_per_purchase_unit,
             'active', p.active, 'photo_url', p.photo_url, 'search_text', p.search_text,
             'prices', COALESCE(own.prices, '{}') || CASE WHEN b.id IS NULL THEN '{}' ELSE
                 (SELECT COALESCE(JSONB_OBJECT_AGG(r.level, r.price_cents * p.base_units), '{}')
                  FROM prices r WHERE r.product_id = b.id AND NOT EXISTS
                      (SELECT 1 FROM prices o WHERE o.product_id = p.id AND o.level = r.level)) END,
             'packs', COALESCE(pack.packs, '[]'),
             'own_prices', CASE WHEN b.id IS NOT NULL THEN COALESCE(own.levels, '[]') END,
             'base', CASE WHEN b.id IS NOT NULL THEN JSONB_BUILD_OBJECT('id', b.id,
                 'code', b.code, 'name', b.name, 'sale_unit', b.sale_unit, 'units', p.base_units) END
         ))::TEXT
         FROM products p LEFT JOIN own ON own.product_id = p.id
         LEFT JOIN pack ON pack.base_product_id = p.id
         LEFT JOIN products b ON b.id = p.base_product_id
         ORDER BY p.id",
        params![],
        |row| {
            products.push(Product {
                id: row.get(0)?,
                change: 0,
                shown: RawValue::from_string(row.get(1)?).map_err(ApiError::internal)?,
            });
            Ok(())
        },
    )?;
    Ok(products)
}

impl Stock {
    fn place(&self) -> (i64, i64) {
        (self.product, self.shop)
    }

    fn holds(&self) -> (i64, i64) {
        (self.qty, self.coming)
    }
}

impl Held {
    fn take(&mut self, news: News) {
        let last = &mut self.last;
        let mut next = || {
            *last += 1;
            *last
        };
        if let Some(mut products) = news.products {
            // Products are never deleted, so both lists only differ in what was added.
            let mut old = self.products.iter().peekable();
            for product in &mut products {
                while old.next_if(|old| old.id < product.id).is_some() {}
                let same = old
                    .next_if(|old| old.id == product.id)
                    .filter(|old| old.shown.get() == product.shown.get());
                product.change = same.map_or_else(&mut next, |old| old.change);
            }
            self.products = products;
        }
        if self.short_names != news.short_names {
            self.named = next();
            self.short_names = news.short_names;
        }
        self.stock = compare(&self.stock, news.stock, next);
        self.shops = news.shops.into();
        self.marks = news.marks;
    }

    /// What changed after the number in `after`, for all shops or `only` one.
    fn answer(&self, after: &str, only: Option<i64>) -> Answer {
        // Somebody who may see less than before, or other shops, starts again.
        let sight = only.map_or_else(|| "all".to_owned(), |shop| shop.to_string());
        let own = format!("{}-{sight}-", self.start);
        let known = after
            .strip_prefix(&own)
            .and_then(|number| number.parse().ok())
            .filter(|number| (1..=self.last).contains(number));
        let from = known.unwrap_or(0);
        let products = self.products.iter().enumerate();
        let stock = self.stock.iter().enumerate();
        let mut found: Vec<(u64, bool, usize)> = products
            .filter(|(_, product)| product.change > from)
            .map(|(at, product)| (product.change, true, at))
            .chain(
                stock
                    .filter(|(_, stock)| stock.change > from)
                    .filter(|(_, stock)| only.is_none_or(|shop| shop == stock.shop))
                    // A new copy already takes a missing quantity for zero.
                    .filter(|(_, stock)| known.is_some() || stock.holds() != (0, 0))
                    .map(|(at, stock)| (stock.change, false, at)),
            )
            .collect();
        found.sort_unstable();
        let mut room = PAGE;
        let fits = found.iter().take_while(|(_, is_product, _)| {
            let taken = if *is_product { PRODUCT } else { 1 };
            let left = room.checked_sub(taken);
            room = left.unwrap_or(0);
            left.is_some()
        });
        let fits = fits.count();
        let more = fits < found.len();
        found.truncate(fits);
        let reached = match more {
            true => found.last().map_or(from, |(change, ..)| *change),
            false => self.last,
        };
        let mut answer = Answer {
            after: format!("{own}{reached}"),
            more,
            anew: known.is_none(),
            as_of: self.as_of,
            shops: self.shops.iter().cloned().collect(),
            short_names: (known.is_none() || self.named > from).then(|| self.short_names.clone()),
            products: Vec::new(),
            stock: Vec::new(),
        };
        answer
            .shops
            .retain(|shop| only.is_none_or(|only| only == shop.id));
        for (_, is_product, at) in found {
            if is_product {
                answer.products.push(self.products[at].shown.clone());
            } else {
                let stock = self.stock[at];
                answer
                    .stock
                    .push([stock.product, stock.shop, stock.qty, stock.coming]);
            }
        }
        answer
    }
}

/// `new` with the change numbers of `old` where nothing changed. A place that is gone now holds
/// nothing. Both are in the order of their places.
fn compare(old: &[Stock], new: Vec<Stock>, mut next: impl FnMut() -> u64) -> Vec<Stock> {
    let mut merged = Vec::with_capacity(new.len().max(old.len()));
    let (mut old, mut new) = (old.iter().peekable(), new.into_iter().peekable());
    loop {
        let order = match (old.peek(), new.peek()) {
            (None, None) => return merged,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(old), Some(new)) => old.place().cmp(&new.place()),
        };
        let before = if order.is_le() { old.next() } else { None };
        let after = if order.is_ge() { new.next() } else { None };
        let mut stock = match (before, after) {
            (_, Some(stock)) => stock,
            (Some(gone), None) => Stock {
                qty: 0,
                coming: 0,
                ..*gone
            },
            (None, None) => return merged,
        };
        stock.change = match before.filter(|before| before.holds() == stock.holds()) {
            Some(same) => same.change,
            None => next(),
        };
        merged.push(stock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn held() -> Held {
        Copies::new().unwrap().0.into_inner()
    }

    fn stock(rows: &BTreeMap<(i64, i64), i64>) -> Vec<Stock> {
        rows.iter()
            .map(|(&(product, shop), &qty)| Stock {
                product,
                shop,
                qty,
                coming: 0,
                change: 0,
            })
            .collect()
    }

    /// A computer that follows the answers, and one that starts afresh, both end with what the
    /// database holds, whatever changed in between and wherever a page ended.
    #[test]
    fn a_followed_copy_is_the_same_as_a_new_one() {
        let mut held = held();
        let mut truth: BTreeMap<(i64, i64), i64> = BTreeMap::new();
        let mut seed: u64 = 7;
        let mut random = |below: i64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            i64::try_from(seed >> 33).unwrap() % below
        };
        let mut copy: BTreeMap<(i64, i64), i64> = BTreeMap::new();
        let mut after = String::new();
        let mut paged = false;
        for round in 0..60 {
            for _ in 0..if round % 20 == 0 { 40_000 } else { 30 } {
                let place = (random(9_000), random(6));
                match random(5) {
                    0 => truth.remove(&place),
                    _ => truth.insert(place, random(50) - 5),
                };
            }
            held.take(News {
                short_names: Vec::new(),
                marks: Marks::default(),
                products: None,
                stock: stock(&truth),
                shops: Vec::new(),
            });
            // Sometimes only one page is fetched before the next changes.
            for _ in 0..=random(3) {
                let answer = held.answer(&after, None);
                assert_eq!(answer.anew, after.is_empty());
                copy.extend(answer.stock.iter().map(|row| ((row[0], row[1]), row[2])));
                paged |= answer.more;
                after = answer.after;
            }
        }
        while held.answer(&after, None).more {
            let answer = held.answer(&after, None);
            copy.extend(answer.stock.iter().map(|row| ((row[0], row[1]), row[2])));
            after = answer.after;
        }
        let answer = held.answer(&after, None);
        copy.extend(answer.stock.iter().map(|row| ((row[0], row[1]), row[2])));
        assert!(paged);
        copy.retain(|_, qty| *qty != 0);
        truth.retain(|_, qty| *qty != 0);
        assert_eq!(copy, truth);
        assert!(held.answer(&answer.after, None).stock.is_empty());
    }

    #[test]
    fn a_number_from_another_start_or_another_shop_begins_again() {
        let mut held = held();
        let rows = BTreeMap::from([((1, 1), 5), ((1, 2), 6)]);
        held.take(News {
            short_names: Vec::new(),
            marks: Marks::default(),
            products: None,
            stock: stock(&rows),
            shops: vec![],
        });
        let all = held.answer("", None);
        assert_eq!(all.stock, [[1, 1, 5, 0], [1, 2, 6, 0]]);
        assert!(!held.answer(&all.after, None).anew);
        let one = held.answer(&all.after, Some(2));
        assert!(one.anew);
        assert_eq!(one.stock, [[1, 2, 6, 0]]);
        for wrong in ["", "x", "0-all-1", &format!("{}-all-99", held.start)] {
            assert!(held.answer(wrong, None).anew, "{wrong}");
        }
    }
}
