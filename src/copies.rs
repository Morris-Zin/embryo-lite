//! What the computers in a shop keep of the product list and the stock, so that staff can look
//! goods up while the line or the server is down.
//!
//! The server holds the newest state in memory and gives every change a number. A computer
//! names the last number it has and gets what changed since. PostgreSQL marks the places and
//! prices to compare again, in the same transaction that changes them. A new catalogue revision,
//! a restart or ten minutes since the last complete comparison makes us check everything.
//!
//! A server that stops leaves what it holds in a file, and the next one goes on from there. So
//! a restart does not make every computer fetch everything again over a slow line. The next one
//! compares that with the database too, so the file may be old, or from before a backup was
//! restored. It must only be true to the numbers in it: see `Held::earlier`. Once a week a restart
//! brings everything anew all the same.

mod texts;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Seek, Write};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, timeout};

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
/// How many starts before this one are remembered, for phones that are seldom used.
const EARLIER: usize = 100;
/// The first restart after this long, in seconds, makes every computer fetch everything again. So
/// whatever went wrong in one of their copies does not stay there for ever.
const RENEWED: i64 = 7 * 86_400;
/// Another one here makes every computer fetch everything again after an update. A product that
/// is shown differently is noticed without that.
const FORM: &str = "1";
/// How long a server that stops waits for somebody who is still reading the database.
const LAST_READ: Duration = Duration::from_secs(2);

pub struct Copies(Mutex<Held>);

/// What is not skipped is left for the next start.
#[derive(Default, Serialize, Deserialize)]
struct Held {
    /// Another one after every start of the server, so that no two servers give the same number
    /// to different changes, even if both go on from the same file.
    start: String,
    /// The starts that led to this one, each with the last number in the file it left. Their
    /// numbers mean the same here up to there. Whatever one of them gave out after it wrote its
    /// file is unknown here.
    earlier: Vec<(String, u64)>,
    /// When the first of them began. Zero in a file from before this was written down.
    #[serde(default)]
    since: i64,
    last: u64,
    #[serde(with = "texts")]
    products: Vec<Product>,
    stock: Vec<Stock>,
    /// Positions in products followed by stock, in the order a computer must hear of them.
    /// Rebuilt from the rows after a restart. Never written into the file.
    #[serde(skip)]
    order: Vec<usize>,
    #[serde(skip)]
    pages: Vec<Page>,
    #[serde(skip)]
    shops: Arc<[Shop]>,
    short_names: Vec<ShortName>,
    /// The change that brought the newest of them.
    named: u64,
    #[serde(skip)]
    marks: Marks,
    /// When it was read, for the reader and for this server.
    #[serde(skip)]
    as_of: i64,
    #[serde(skip)]
    read: Option<Instant>,
    #[serde(skip)]
    listed: Option<Instant>,
}

struct Product {
    id: i64,
    change: u64,
    shown: texts::Text,
}

/// What one shop has of a product, in the units its stock is held in.
#[derive(Clone, Copy, Serialize, Deserialize)]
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
    /// When PostgreSQL started, and when it last recovered from a crash. A crash can take
    /// back changes that a copy has already seen.
    started: String,
    revision: i64,
    /// Oldest transaction that might still commit a change not in this snapshot.
    since: String,
    /// A transfer may disappear without affecting the quantity at its destination.
    coming: Vec<(i64, i64)>,
    partial: bool,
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
struct Answer {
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

struct Page {
    only: Option<i64>,
    after: String,
    bytes: Bytes,
}

#[derive(Deserialize)]
pub struct Asked {
    #[serde(default)]
    after: String,
}

impl Copies {
    pub fn new() -> Result<Self, getrandom::Error> {
        Ok(Self(Mutex::new(Held {
            start: new_name()?,
            since: clock::now(),
            ..Held::default()
        })))
    }

    /// Leaves what is held for the next start.
    pub async fn put_down(&self, file: &Path) -> io::Result<()> {
        let mut held = timeout(LAST_READ, self.0.lock()).await?;
        // If nobody asked, the file from before is still as good as it was.
        if held.read.is_none() {
            return Ok(());
        }
        let restart = new_name().map_err(|error| io::Error::other(error.to_string()))?;
        let part = file.with_extension("part");
        let written = write(&part, &held).and_then(|()| fs::rename(&part, file));
        // Whoever is still answered after this gets numbers that the next server does not know.
        // Under the old name it could take them for its own.
        held.start = restart;
        held.pages.clear();
        if written.is_err() {
            let _ = fs::remove_file(&part);
        }
        written
    }
}

fn new_name() -> Result<String, getrandom::Error> {
    let mut name = [0; 8];
    getrandom::fill(&mut name)?;
    Ok(hex::encode(name))
}

/// Only this server's own user may read it, because it holds the price list.
fn write(part: &Path, held: &Held) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut part: File = options.open(part)?;
    held.write_to(&mut part)?;
    part.sync_all()
}

/// What an earlier server left, or `None` to begin with nothing. It stays there, because it is
/// as good after a crash of this server as it is now.
async fn pick_up(file: PathBuf) -> Option<Held> {
    let read = spawn_blocking(move || match File::open(&file) {
        Ok(file) => Held::read_from(file).ok_or_else(|| "it is damaged or too old".to_owned()),
        Err(error) if error.kind() == ErrorKind::NotFound => Err(String::new()),
        Err(error) => Err(error.to_string()),
    });
    let read = read.await.unwrap_or_else(|error| Err(error.to_string()));
    read.inspect_err(|error| {
        if !error.is_empty() {
            eprintln!("cannot use what the server before held for the shops' copies: {error}");
        }
    })
    .ok()
}

pub async fn changes(
    State(app): State<App>,
    session: Session,
    Query(asked): Query<Asked>,
) -> ApiResult<Response> {
    // The owner can be signed in without a shop, and sees every one of them.
    let only = match session.may(Right::SeeOtherShopsStock) {
        true => None,
        false => Some(session.shop()?),
    };
    // Whoever comes while it is being read waits for that, and does not read it again.
    let mut held = app.copies.0.lock().await;
    if held.read.is_none_or(|read| read.elapsed() >= FRESH) {
        // Nobody waits for this at the start of the server, only whoever asks first.
        if held.read.is_none()
            && let Some(file) = app.copies_file.as_deref()
            && let Some(before) = pick_up(file.to_owned()).await
        {
            held.go_on_from(before);
        }
        let began = Instant::now();
        let listed = held.listed.filter(|listed| listed.elapsed() < LISTED);
        let marks = listed.map(|_| held.marks.clone());
        let as_of = clock::now();
        let places = held.stock.len();
        let news = app
            .db
            .report(move |db| read(db, marks.as_ref(), places))
            .await?;
        if !news.marks.partial {
            held.listed = Some(began);
        }
        held.take(news);
        held.as_of = as_of;
        held.read = Some(began);
    }
    let bytes = held.page(asked.after, only)?;
    Ok(([(CONTENT_TYPE, "application/json")], bytes).into_response())
}

fn read(db: &Connection, known: Option<&Marks>, places: usize) -> ApiResult<News> {
    // Use a full transaction ID, never the largest ID seen. An older writer can
    // still be in flight. The lower bound and all rows come from one snapshot.
    // After a restart (including a restore) always compare the complete database. When only
    // one process of PostgreSQL crashed, its start time stays, but its statistics begin again.
    let (revision, since, started): (i64, String, String) = db.query_one(
        "SELECT COALESCE(MAX(version), 0), pg_snapshot_xmin(pg_current_snapshot())::TEXT,
                CONCAT_WS(' ', pg_postmaster_start_time(),
                          (SELECT stats_reset FROM pg_stat_wal))
         FROM products",
        (),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let known = known.filter(|old| old.revision == revision && old.started == started);
    let mut coming: HashMap<_, _> = transfers::all_on_the_way(db)?.all()?.into_iter().collect();
    let marks = Marks {
        started,
        revision,
        since,
        coming: coming.keys().copied().collect(),
        partial: known.is_some(),
    };
    let mut stock = Vec::new();
    let products = if let Some(old) = known {
        // Look again at both ends of a change to incoming goods, even if a
        // destination has never held any. A deleted balance also becomes zero.
        let (goods, shops): (Vec<i64>, Vec<i64>) =
            old.coming.iter().chain(&marks.coming).copied().unzip();
        db.stream(
            "SELECT u.product_id, u.shop_id, COALESCE(s.qty, 0)
             FROM (SELECT product_id, shop_id FROM copy_updates
                   WHERE transaction_id >= $1::TEXT::XID8 AND shop_id IS NOT NULL
                   UNION SELECT * FROM UNNEST($2::BIGINT[], $3::BIGINT[])) u
             LEFT JOIN stock s USING (product_id, shop_id)",
            params![old.since, goods, shops],
            |row| {
                let (product, shop) = (row.get(0)?, row.get(1)?);
                stock.push(Stock {
                    product,
                    shop,
                    qty: row.get(2)?,
                    coming: coming.remove(&(product, shop)).unwrap_or(0),
                    change: 0,
                });
                Ok(())
            },
        )?;
        // A piece's price may also be the price of any of its packing codes.
        let mut ids = Vec::new();
        db.stream(
            "WITH changed AS (SELECT product_id FROM copy_updates
                 WHERE transaction_id >= $1::TEXT::XID8 AND shop_id IS NULL)
             SELECT product_id FROM changed UNION
             SELECT id FROM products WHERE base_product_id IN (SELECT product_id FROM changed)",
            [&old.since],
            |row| {
                ids.push(row.get::<i64>(0)?);
                Ok(())
            },
        )?;
        if ids.is_empty() {
            None
        } else {
            db.plan_each_time();
            Some(products(db, Some(&ids))?)
        }
    } else {
        let products = products(db, None)?;
        stock.reserve(places + places / 64);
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
        stock.extend(coming.into_iter().map(|((product, shop), coming)| Stock {
            product,
            shop,
            qty: 0,
            coming,
            change: 0,
        }));
        Some(products)
    };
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
/// Borrow the text straight from the row. Only the final JSON lives beyond it.
#[derive(Serialize)]
struct Shown<'a> {
    id: i64,
    code: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    barcode: Option<&'a str>,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    brand: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subgroup: Option<&'a str>,
    sale_unit: &'a str,
    purchase_unit: &'a str,
    units_per_purchase_unit: i64,
    active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    photo_url: Option<&'a str>,
    search_text: &'a str,
    prices: &'a RawValue,
    packs: &'a RawValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    own_prices: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<&'a RawValue>,
}

fn products(db: &Connection, ids: Option<&[i64]>) -> ApiResult<Vec<Product>> {
    let mut products = texts::Builder::default();
    let mut bytes = Vec::new();
    // Use plain JSON for the lists. Only packs have two sets of prices to merge.
    db.stream(
        "WITH own AS (
             SELECT product_id, JSON_OBJECT_AGG(level, price_cents ORDER BY level) AS prices,
                    JSON_AGG(level ORDER BY level) AS levels
             FROM prices WHERE $1::BIGINT[] IS NULL OR product_id = ANY($1) GROUP BY product_id
         ), pack AS (
             SELECT base_product_id, JSON_AGG(JSON_BUILD_OBJECT('id', id, 'code', code,
                        'name', name, 'sale_unit', sale_unit, 'units', base_units)
                    ORDER BY base_units, id) AS packs
             FROM products WHERE base_product_id IS NOT NULL
               AND ($1 IS NULL OR base_product_id = ANY($1)) GROUP BY base_product_id
         )
         SELECT p.id, p.code, p.barcode, p.name, p.brand, p.product_group, p.subgroup, p.sale_unit,
                p.purchase_unit, p.units_per_purchase_unit, p.active, p.photo_url, p.search_text,
                CASE WHEN b.id IS NULL THEN COALESCE(own.prices, '{}')::TEXT ELSE
                    (COALESCE(own.prices, '{}')::JSONB ||
                     (SELECT COALESCE(JSONB_OBJECT_AGG(r.level, r.price_cents * p.base_units), '{}')
                      FROM prices r WHERE r.product_id = b.id AND NOT EXISTS
                         (SELECT 1 FROM prices o WHERE o.product_id = p.id AND o.level = r.level)))::TEXT END,
                COALESCE(pack.packs, '[]')::TEXT,
                CASE WHEN b.id IS NOT NULL THEN COALESCE(own.levels, '[]')::TEXT END,
                CASE WHEN b.id IS NOT NULL THEN JSON_BUILD_OBJECT('id', b.id, 'code', b.code,
                     'name', b.name, 'sale_unit', b.sale_unit, 'units', p.base_units)::TEXT END
         FROM products p LEFT JOIN own ON own.product_id = p.id
         LEFT JOIN pack ON pack.base_product_id = p.id
         LEFT JOIN products b ON b.id = p.base_product_id
         WHERE $1 IS NULL OR p.id = ANY($1) ORDER BY p.id",
        params![ids],
        |row| {
            let raw = |text| serde_json::from_str(text).map_err(ApiError::internal);
            let shown = Shown {
                id: row.get(0)?,
                code: row.text(1)?,
                barcode: row.optional_text(2)?,
                name: row.text(3)?,
                brand: row.optional_text(4)?,
                group: row.optional_text(5)?,
                subgroup: row.optional_text(6)?,
                sale_unit: row.text(7)?,
                purchase_unit: row.text(8)?,
                units_per_purchase_unit: row.get(9)?,
                active: row.get(10)?,
                photo_url: row.optional_text(11)?,
                search_text: row.text(12)?,
                prices: raw(row.text(13)?)?,
                packs: raw(row.text(14)?)?,
                own_prices: row.optional_text(15)?.map(raw).transpose()?,
                base: row.optional_text(16)?.map(raw).transpose()?,
            };
            bytes.clear();
            serde_json::to_writer(&mut bytes, &shown).map_err(ApiError::internal)?;
            products.push(shown.id, 0, &bytes);
            Ok(())
        },
    )?;
    Ok(products.finish())
}

/// A file from a previous release may have different spaces and field order.
/// Do not resend the whole price list on a slow line just for that.
fn same_product(before: &[u8], now: &[u8], restarting: bool) -> bool {
    if before == now {
        return true;
    }
    if !restarting {
        return false;
    }
    let parse = serde_json::from_slice::<serde_json::Value>;
    matches!((parse(before), parse(now)), (Ok(a), Ok(b)) if a == b)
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
    /// The sum makes sure that a file that is cut off, or that two servers wrote at the same
    /// time, is not used.
    fn write_to(&self, mut out: impl Write + Seek) -> io::Result<()> {
        // Leave space for the checksum. Buffer outside the hasher, so that
        // neither it nor the filesystem sees each JSON character separately.
        out.write_all(&[0; 64])?;
        let mut writer = BufWriter::new(Checked::new(out));
        serde_json::to_writer(&mut writer, self)?;
        let mut checked = writer.into_inner().map_err(|error| error.into_error())?;
        checked.inner.rewind()?;
        checked
            .inner
            .write_all(hex::encode(checked.sum.finalize()).as_bytes())
    }

    fn read_from(mut file: impl Read) -> Option<Self> {
        let mut expected = [0; 64];
        file.read_exact(&mut expected).ok()?;
        let mut reader = BufReader::new(Checked::new(file));
        let held = serde_json::from_reader(&mut reader).ok()?;
        let actual = hex::encode(reader.into_inner().sum.finalize());
        (actual.as_bytes() == expected).then_some(held)
    }

    #[cfg(test)]
    fn pack(&self) -> io::Result<Vec<u8>> {
        let mut out = io::Cursor::new(Vec::new());
        self.write_to(&mut out)?;
        Ok(out.into_inner())
    }

    #[cfg(test)]
    fn unpack(bytes: &[u8]) -> Option<Self> {
        Self::read_from(bytes)
    }

    /// Before the first answer. The database is still to be read and compared with it.
    fn go_on_from(&mut self, mut before: Self) {
        if before.since == 0 {
            before.since = self.since;
        }
        // A clock that was wrong when it began is no reason to go on for longer.
        if !(0..RENEWED).contains(&(self.since - before.since)) {
            return;
        }
        before.earlier.push((before.start, before.last));
        let old = before.earlier.len().saturating_sub(EARLIER);
        before.earlier.drain(..old);
        *self = Self {
            start: mem::take(&mut self.start),
            ..before
        };
    }

    fn take(&mut self, news: News) {
        self.pages.clear();
        let previous = self.last;
        let last = &mut self.last;
        let mut next = || {
            *last += 1;
            *last
        };
        let partial = news.marks.partial;
        let mut changed = Vec::new();
        if partial {
            // A new code or a change in the links advances the catalogue
            // revision and forces a complete read. Only prices can differ here.
            if let Some(products) = news.products {
                let held = &mut self.products;
                let mut earlier = texts::Reader::default();
                let mut latest = texts::Reader::default();
                for mut product in products {
                    let at = held
                        .binary_search_by_key(&product.id, |p| p.id)
                        .expect("unchanged product list");
                    if earlier.get(&held[at].shown) != latest.get(&product.shown) {
                        product.change = next();
                        changed.push(at);
                    } else {
                        product.change = held[at].change;
                    }
                    // Adopt the whole block. Keeping just one new entry and
                    // all its old neighbours would pin both compressed blocks
                    // on every poll while an older transaction stays open.
                    held[at] = product;
                }
            }
        } else if let Some(mut products) = news.products {
            // Products are never deleted, so both lists only differ in what was added.
            let mut old = self.products.iter().peekable();
            let mut gone = false;
            let mut earlier = texts::Reader::default();
            let mut latest = texts::Reader::default();
            for product in &mut products {
                while old.next_if(|old| old.id < product.id).is_some() {
                    gone = true;
                }
                let same = old.next_if(|old| old.id == product.id).filter(|old| {
                    same_product(
                        earlier.get(&old.shown),
                        latest.get(&product.shown),
                        self.read.is_none(),
                    )
                });
                product.change = same.map_or_else(&mut next, |old| old.change);
            }
            // An older backup was restored. No answer can take a product away again.
            if gone || old.next().is_some() {
                self.earlier.clear();
            }
            self.products = products;
        }
        if self.short_names != news.short_names {
            self.named = next();
            self.short_names = news.short_names;
        }
        if partial {
            update_stock(&mut self.stock, news.stock, |at| {
                changed.push(self.products.len() + at);
                next()
            });
        } else {
            self.stock = compare(&self.stock, news.stock, next);
        }
        self.shops = news.shops.into();
        self.marks = news.marks;

        // Between changes the same order serves every page of every computer. A restored
        // backup can lose products without advancing the change number.
        let count = self.products.len() + self.stock.len();
        if previous != self.last || self.order.len() != count {
            let mut order = mem::take(&mut self.order);
            if partial && order.len() == count {
                // No positions moved. The edited rows belong at the end,
                // in exactly the order in which we numbered them.
                order.retain(|&at| self.change(at) <= previous);
                order.extend(changed);
            } else {
                order.clear();
                order.extend(0..count);
                order.sort_unstable_by_key(|&at| self.change(at));
            }
            self.order = order;
        }
    }

    fn change(&self, at: usize) -> u64 {
        if let Some(product) = self.products.get(at) {
            product.change
        } else {
            self.stock[at - self.products.len()].change
        }
    }

    fn page(&mut self, after: String, only: Option<i64>) -> ApiResult<Bytes> {
        if let Some(page) = self
            .pages
            .iter()
            .find(|p| p.only == only && p.after == after)
        {
            return Ok(page.bytes.clone());
        }
        let answer = self.answer(&after, only);
        let bytes = Bytes::from(serde_json::to_vec(&answer).map_err(ApiError::internal)?);
        if after.len() <= 128 && bytes.len() <= 512 * 1024 {
            if self.pages.len() == 4 {
                self.pages.remove(0);
            }
            self.pages.push(Page {
                only,
                after,
                bytes: bytes.clone(),
            });
        }
        Ok(bytes)
    }

    /// The number in `after`, if it means the same here and was given to somebody with this sight.
    /// While a new copy is still being fetched, a second one says how far the changes went when
    /// it was begun.
    fn known(&self, after: &str, sight: &str) -> Option<(u64, u64)> {
        let (start, rest) = after.split_once('-')?;
        let numbers = rest.strip_prefix(sight)?.strip_prefix('-')?;
        let (number, begun) = numbers.split_once('-').unwrap_or((numbers, numbers));
        let (number, begun) = (number.parse().ok()?, begun.parse().ok()?);
        let last = match start == self.start {
            true => self.last,
            false => self.earlier.iter().find(|(earlier, _)| earlier == start)?.1,
        };
        let given = 1..=last;
        (given.contains(&number) && given.contains(&begun)).then_some((number, begun))
    }

    /// What changed after the number in `after`, for all shops or `only` one.
    fn answer(&self, after: &str, only: Option<i64>) -> Answer {
        // Somebody who may see less than before, or other shops, starts again.
        let sight = only.map_or_else(|| "all".to_owned(), |shop| shop.to_string());
        let known = self.known(after, &sight);
        let (from, begun) = known.unwrap_or((0, self.last));
        let mut products = Vec::new();
        let mut stock = Vec::new();
        let mut reader = texts::Reader::default();
        let mut room = PAGE;
        let mut reached = from;
        let mut more = false;
        let first = self.order.partition_point(|&at| self.change(at) <= from);
        for &at in &self.order[first..] {
            if let Some(product) = self.products.get(at) {
                if room < PRODUCT {
                    more = true;
                    break;
                }
                room -= PRODUCT;
                products.push(
                    serde_json::from_slice(reader.get(&product.shown))
                        .expect("stored product JSON"),
                );
                reached = product.change;
            } else {
                let row = &self.stock[at - self.products.len()];
                // A new copy already takes a missing quantity for zero. A later change
                // to zero must reach it, even halfway through the first fetch.
                if only.is_some_and(|shop| shop != row.shop)
                    || (row.change <= begun && row.holds() == (0, 0))
                {
                    continue;
                }
                if room == 0 {
                    more = true;
                    break;
                }
                room -= 1;
                stock.push([row.product, row.shop, row.qty, row.coming]);
                reached = row.change;
            }
        }
        if !more {
            reached = self.last;
        }
        let mut after = format!("{}-{sight}-{reached}", self.start);
        if begun > reached {
            after += &format!("-{begun}");
        }
        Answer {
            after,
            more,
            anew: known.is_none(),
            as_of: self.as_of,
            shops: self
                .shops
                .iter()
                .filter(|shop| only.is_none_or(|id| id == shop.id))
                .cloned()
                .collect(),
            short_names: (known.is_none() || self.named > from).then(|| self.short_names.clone()),
            products,
            stock,
        }
    }
}

/// Keep the same checksummed file across releases without another copy of
/// every product and stock row in memory at startup and shutdown.
struct Checked<T> {
    inner: T,
    sum: Sha256,
}

impl<T> Checked<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            sum: Sha256::new().chain_update(FORM),
        }
    }
}

impl<T: Write> Write for Checked<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(bytes)?;
        self.sum.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Read> Read for Checked<T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(bytes)?;
        self.sum.update(&bytes[..n]);
        Ok(n)
    }
}

/// Replace existing balances in place. Only an entirely new location needs
/// the sorted lists to be merged. Both inputs have unique places.
fn update_stock(held: &mut Vec<Stock>, rows: Vec<Stock>, mut next: impl FnMut(usize) -> u64) {
    let mut added = false;
    let original = held.len();
    for mut row in rows {
        match held[..original].binary_search_by_key(&row.place(), Stock::place) {
            Ok(at) if held[at].holds() == row.holds() => continue,
            Ok(at) => {
                row.change = next(at);
                held[at] = row;
            }
            Err(_) => {
                row.change = next(held.len());
                held.push(row);
                added = true;
            }
        }
    }
    if added {
        held.sort_unstable_by_key(Stock::place);
    }
}

/// `new` with the change numbers of `old` where nothing changed. A place that is gone now holds
/// nothing. Both are in the order of their places.
fn compare(old: &[Stock], mut new: Vec<Stock>, mut next: impl FnMut() -> u64) -> Vec<Stock> {
    // A sale normally changes quantities without adding a place. Keep the incoming
    // buffer instead of allocating a third copy of the stock of every shop.
    if old.is_empty()
        || (old.len() == new.len() && old.iter().zip(&new).all(|(a, b)| a.place() == b.place()))
    {
        for (at, row) in new.iter_mut().enumerate() {
            row.change = old
                .get(at)
                .filter(|before| before.holds() == row.holds())
                .map_or_else(&mut next, |before| before.change);
        }
        return new;
    }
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

    /// A crash of PostgreSQL can take back changes that a copy has already seen, and the program
    /// goes on meanwhile. So what was known before it counts for nothing.
    #[test]
    fn everything_is_compared_again_after_the_database_started_again() {
        let server = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
        let name = format!("copies_test_{}", std::process::id());
        let address = format!("{}/{name}", server.rsplit_once('/').unwrap().0);
        let server = Connection::open(&server).unwrap();
        server.batch(&format!("CREATE DATABASE {name}")).unwrap();
        let db = crate::db::prepare(&address, true).unwrap();
        let first = read(&db, None, 0).unwrap();
        assert!(first.products.is_some() && !first.marks.partial);
        for time in [
            "pg_postmaster_start_time()",
            "(SELECT stats_reset FROM pg_stat_wal)",
        ] {
            let time: String = db
                .query_one(&format!("SELECT {time}::TEXT"), (), |row| row.get(0))
                .unwrap();
            assert!(first.marks.started.contains(&time));
        }
        let next = read(&db, Some(&first.marks), 0).unwrap();
        assert!(next.products.is_none() && next.marks.partial);
        let mut before = next.marks;
        before.started = "before the crash".to_owned();
        let after = read(&db, Some(&before), 0).unwrap();
        assert!(after.products.is_some() && !after.marks.partial);
        drop(db);
        server
            .batch(&format!("DROP DATABASE {name} WITH (FORCE)"))
            .unwrap();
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

    #[tokio::test]
    async fn a_page_is_shared_only_for_the_same_shops_cursor_and_snapshot() {
        let copies = Copies::new().unwrap();
        let mut held = copies.0.lock().await;
        let news = |qty| News {
            short_names: vec![],
            marks: Marks::default(),
            products: None,
            stock: stock(&BTreeMap::from([((1, 1), qty), ((1, 2), 6)])),
            shops: vec![],
        };
        held.take(news(5));
        let page = held.page(String::new(), None).unwrap();
        let same = held.page(String::new(), None).unwrap();
        assert_eq!(page.as_ptr(), same.as_ptr());
        for shop in [1, 2] {
            let own = held.page(String::new(), Some(shop)).unwrap();
            let answer: serde_json::Value = serde_json::from_slice(&own).unwrap();
            assert_eq!(answer["stock"], serde_json::json!([[1, shop, 4 + shop, 0]]));
        }
        let cursor = held.answer("", None).after;
        let empty = held.page(cursor.clone(), None).unwrap();
        held.take(news(0));
        let now = held.page(cursor, None).unwrap();
        assert_ne!(empty, now);
        let answer: serde_json::Value = serde_json::from_slice(&now).unwrap();
        assert_eq!(answer["stock"], serde_json::json!([[1, 1, 0, 0]]));
        let before = held.page(String::new(), None).unwrap();
        held.read = Some(Instant::now());
        drop(held);
        let dir = tempfile::tempdir().unwrap();
        copies.put_down(&dir.path().join("copies")).await.unwrap();
        let mut held = copies.0.lock().await;
        assert_ne!(held.page(String::new(), None).unwrap(), before);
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

    /// What a computer has, and what it sends with its next question.
    #[derive(Clone, Default)]
    struct Computer {
        only: Option<i64>,
        after: String,
        products: BTreeMap<i64, String>,
        stock: BTreeMap<(i64, i64), i64>,
    }

    impl Computer {
        fn ask(&mut self, held: &Held) -> bool {
            let answer = held.answer(&self.after, self.only);
            if answer.anew {
                (self.products, self.stock) = Default::default();
            }
            for product in answer.products {
                let shown: serde_json::Value = serde_json::from_str(product.get()).unwrap();
                let id = shown["id"].as_i64().unwrap();
                self.products.insert(id, product.get().to_owned());
            }
            let rows = answer.stock.iter();
            self.stock
                .extend(rows.map(|row| ((row[0], row[1]), row[2])));
            self.after = answer.after;
            answer.more
        }

        fn holds(&mut self, held: &Held) -> (BTreeMap<i64, String>, BTreeMap<(i64, i64), i64>) {
            while self.ask(held) {}
            let mut stock = self.stock.clone();
            stock.retain(|_, qty| *qty != 0);
            (self.products.clone(), stock)
        }
    }

    fn began(file: Option<&Vec<u8>>) -> Held {
        let mut held = held();
        if let Some(before) = file.and_then(|bytes| Held::unpack(bytes)) {
            held.go_on_from(before);
        }
        held
    }

    #[test]
    fn changing_the_json_layout_at_restart_does_not_resend_every_product() {
        let take = |server: &mut Held, text: &str| {
            server.take(News {
                short_names: Vec::new(),
                marks: Marks::default(),
                products: Some(vec![Product {
                    id: 1,
                    change: 0,
                    shown: RawValue::from_string(text.to_owned()).unwrap().into(),
                }]),
                stock: Vec::new(),
                shops: Vec::new(),
            });
        };
        let mut server = held();
        take(
            &mut server,
            r#"{"id": 1, "name": "Pen", "prices": {"1": 40}}"#,
        );
        let after = server.answer("", None).after;
        let file = server.pack().unwrap();
        let mut next = began(Some(&file));
        take(&mut next, r#"{"name":"Pen","id":1,"prices":{"1":40}}"#);
        let same = next.answer(&after, None);
        assert!(!same.anew);
        assert!(same.products.is_empty());
        let mut changed = began(Some(&file));
        take(&mut changed, r#"{"name":"Pen","id":1,"prices":{"1":41}}"#);
        let news = changed.answer(&after, None);
        assert!(!news.anew);
        assert_eq!(news.products.len(), 1);
    }

    /// Servers stop, crash, go on after they wrote their file, share a file or find one from long
    /// ago or from another database. Computers ask now and then, and stop between two pages.
    /// Each must end with exactly what the database holds.
    #[test]
    fn a_copy_stays_right_whatever_happens_to_the_servers() {
        let mut seed: u64 = 11;
        let mut random = |below: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            usize::try_from(seed >> 33).unwrap() % below
        };
        let mut prices = BTreeMap::from([(1, 1)]);
        let mut truth = BTreeMap::from([((1, 1), 1)]);
        let mut backup = (prices.clone(), truth.clone());
        let mut files: Vec<Vec<u8>> = Vec::new();
        let mut servers = [held(), held()];
        let mut computers = vec![Computer::default(); 6];
        for computer in &mut computers[..2] {
            computer.only = Some(2);
        }
        let (mut spared, mut paged) = (0, 0);
        for round in 0..300 {
            for _ in 0..if round % 100 == 0 { 9_000 } else { 3 } {
                let product = i64::try_from(random(900 + 2 * round)).unwrap();
                let last = prices.last_key_value().map_or(0, |(id, _)| *id);
                prices.insert(product.min(last + 1), random(3));
                let place = (product.min(last + 1), i64::try_from(random(6)).unwrap());
                truth.insert(place, i64::try_from(random(3)).unwrap());
            }
            let at = random(2);
            match random(12) {
                // A clean stop. The old one may still answer for a moment.
                0..=2 => files.push(servers[at].pack().unwrap()),
                3..=5 => servers[at] = began(files.last()),
                // A file from long ago, a crash without one, and one that is cut off.
                6 if !files.is_empty() => servers[at] = began(files.get(random(files.len()))),
                7 => servers[at] = began(None),
                8 if !files.is_empty() => {
                    let file = files.last().unwrap();
                    let cut = file[..random(file.len())].to_vec();
                    assert!(Held::unpack(&cut).is_none());
                }
                9 if random(3) == 0 => (prices, truth) = backup.clone(),
                10 if random(3) == 0 => backup = (prices.clone(), truth.clone()),
                _ => {}
            }
            let at = random(2);
            let server = &mut servers[at];
            let products = prices.iter().map(|(id, price)| Product {
                id: *id,
                change: 0,
                shown: RawValue::from_string(format!(r#"{{"id":{id},"price":{price}}}"#))
                    .unwrap()
                    .into(),
            });
            // Restoring a backup starts the server anew.
            if server.products.last().map(|old| old.id) > prices.keys().last().copied() {
                *server = began(files.last());
            }
            server.take(News {
                short_names: Vec::new(),
                marks: Marks::default(),
                products: Some(products.collect()),
                stock: stock(&truth),
                shops: Vec::new(),
            });
            let server = &servers[at];
            let computer = &mut computers[random(6)];
            let start = computer.after.split('-').next().unwrap().to_owned();
            let goes_on = !server.answer(&computer.after, computer.only).anew;
            spared += usize::from(goes_on && start != server.start);
            if random(2) == 0 {
                paged += usize::from(computer.ask(server));
                continue;
            }
            let mut expected: BTreeMap<_, _> = truth.clone();
            expected.retain(|(_, shop), qty| {
                *qty != 0 && computer.only.is_none_or(|only| only == *shop)
            });
            let (products, stock) = computer.holds(server);
            assert_eq!(stock, expected, "round {round}");
            assert_eq!(products.len(), prices.len(), "round {round}");
            for (id, shown) in products {
                let now = format!(r#"{{"id":{id},"price":{}}}"#, prices[&id]);
                assert_eq!(shown, now, "round {round}");
            }
        }
        assert!(spared > 10 && paged > 20, "{spared} {paged}");
    }

    /// The numbers that a server gives out after it wrote its file mean something else later.
    #[test]
    fn a_number_from_after_the_file_was_written_begins_again() {
        let with = |held: &mut Held, qty| {
            held.take(News {
                short_names: Vec::new(),
                marks: Marks::default(),
                products: None,
                stock: stock(&BTreeMap::from([((1, 1), qty)])),
                shops: vec![],
            });
        };
        let mut old = held();
        with(&mut old, 5);
        let (before, file) = (old.answer("", None).after, old.pack().unwrap());
        with(&mut old, 6);
        let too_late = old.answer(&before, None).after;
        let (mut new, mut other) = (began(Some(&file)), began(Some(&file)));
        with(&mut new, 7);
        with(&mut other, 8);
        assert!(new.answer(&too_late, None).anew);
        let news = new.answer(&before, None);
        assert!(!news.anew);
        assert_eq!(news.stock, [[1, 1, 7, 0]]);
        // Nor do two servers that went on from the same file take each other's.
        assert!(other.answer(&news.after, None).anew);
        // The part about the shops somebody sees counts for older numbers too.
        assert!(new.answer(&before, Some(1)).anew);
        assert!(new.answer(&before.replace("all", "1"), None).anew);
    }

    /// Nobody here can see a mistake in the copy of a computer, so none may last for ever.
    #[test]
    fn a_week_of_restarts_ends_with_a_new_copy() {
        let rows = BTreeMap::from([((1, 1), 5)]);
        let news = || News {
            short_names: Vec::new(),
            marks: Marks::default(),
            products: None,
            stock: stock(&rows),
            shops: vec![],
        };
        let day = 86_400;
        let mut server = held();
        let began = server.since;
        let mut computer = Computer::default();
        server.take(news());
        computer.holds(&server);
        // As if the copy had gone wrong there.
        computer.stock.insert((1, 1), 4);
        for restarted in [1, 3, 6, 8, 9] {
            let before = Held::unpack(&server.pack().unwrap()).unwrap();
            server = held();
            server.since = began + restarted * day;
            server.go_on_from(before);
            server.take(news());
            let anew = server.answer(&computer.after, None).anew;
            assert_eq!(anew, restarted == 8, "day {restarted}");
            let right = computer.holds(&server).1 == rows;
            assert_eq!(right, restarted >= 8, "day {restarted}");
        }
        // A file that was written before this was known, and one from the future.
        let file = serde_json::to_string(&server).unwrap();
        let since = format!(r#""since":{},"#, server.since);
        assert!(file.contains(&since));
        let mut next = held();
        // As when the server has begun a while before it reads the file.
        next.since -= 5;
        let before: Held = serde_json::from_str(&file.replace(&since, "")).unwrap();
        next.go_on_from(before);
        assert!(!next.answer(&computer.after, None).anew);
        // It counts from this start on.
        assert!(next.since > 0);
        let mut next = held();
        next.since = began;
        next.go_on_from(server);
        assert!(next.answer(&computer.after, None).anew);
    }

    /// A server that still answers after it wrote its file could leave out what has just changed,
    /// and it may have changed back before the next one looks.
    #[tokio::test]
    async fn nobody_is_answered_under_the_old_name_after_the_file_is_written() {
        let rows = (0..20_000)
            .map(|id| ((id, 1), 1))
            .collect::<BTreeMap<_, _>>();
        let take = |held: &mut Held, rows: &BTreeMap<_, _>| {
            held.take(News {
                short_names: Vec::new(),
                marks: Marks::default(),
                products: None,
                stock: stock(rows),
                shops: vec![],
            });
            held.read = Some(Instant::now());
        };
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("copies");
        let copies = Copies(Mutex::new(held()));
        let mut computer = Computer::default();
        take(&mut *copies.0.lock().await, &rows);
        assert!(computer.ask(&*copies.0.lock().await));
        copies.put_down(&file).await.unwrap();
        let mut meanwhile = rows.clone();
        meanwhile.insert((10_000, 1), 2);
        take(&mut *copies.0.lock().await, &meanwhile);
        assert!(computer.ask(&*copies.0.lock().await));
        let mut next = began(Some(&fs::read(&file).unwrap()));
        take(&mut next, &rows);
        assert_eq!(computer.holds(&next).1, rows);
    }

    /// A new copy takes several answers, and what ran out before it was begun is in none of them.
    #[test]
    fn a_new_copy_is_not_told_what_there_is_none_of() {
        let mut held = held();
        let mut rows: BTreeMap<_, _> = (0..20_000).map(|id| ((id, 1), id % 2)).collect();
        let take = |held: &mut Held, rows: &BTreeMap<_, _>| {
            held.take(News {
                short_names: Vec::new(),
                marks: Marks::default(),
                products: None,
                stock: stock(rows),
                shops: vec![],
            });
        };
        take(&mut held, &rows);
        let first = held.answer("", None);
        assert!(first.more);
        let (first_len, after) = (first.stock.len(), first.after);
        // One that was sent already sells out, and so does one that was not.
        rows.extend([((1, 1), 0), ((19_999, 1), 0)]);
        take(&mut held, &rows);
        let second = held.answer(&after, None);
        assert!(!second.more);
        assert_eq!(first_len + second.stock.len(), 10_001);
        let none: Vec<_> = second.stock.iter().filter(|row| row[2] == 0).collect();
        assert_eq!(none, [&[1, 1, 0, 0], &[19_999, 1, 0, 0]]);
        // From now on it hears of everything.
        let after = second.after;
        rows.insert((3, 1), 0);
        take(&mut held, &rows);
        let third = held.answer(&after, None);
        assert!(!third.anew);
        assert_eq!(third.stock, [[3, 1, 0, 0]]);
    }
}
