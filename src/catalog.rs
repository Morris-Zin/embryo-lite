//! Product names kept in memory, because a search has to look inside every one of them.
//!
//! The database stays the only truth. Each search first asks it for the newest product
//! revision, inside its own snapshot, and reads the names again when that has moved on.

use std::sync::{Arc, Mutex};

use crate::db::Connection;
use crate::error::{ApiError, ApiResult};
use crate::likely::{self, Goods};
use crate::short_names;

#[derive(Default)]
pub struct Catalog(Mutex<Arc<Names>>);

/// Every product's search text in one piece, in the order that results are shown.
#[derive(Default)]
struct Names {
    revision: i64,
    text: String,
    products: Vec<Entry>,
}

struct Entry {
    id: i64,
    goods: Goods,
    /// Where this product's text ends. It starts where the one before ends.
    end: usize,
    active: bool,
}

/// The names as one request finds them, read only once and only if it has to look inside them.
pub struct Reader<'a> {
    catalog: &'a Catalog,
    with_inactive: bool,
    names: Option<Arc<Names>>,
    short_names: Vec<(String, String)>,
}

impl Reader<'_> {
    /// At most `limit` products for the words, the likeliest first, each with its points: about
    /// 900 for a whole name, more if the code begins so. Without words, the first ones by name.
    pub fn find(
        &mut self,
        db: &Connection,
        typed: &str,
        limit: usize,
    ) -> ApiResult<Vec<(i64, i32)>> {
        let names = match &self.names {
            Some(names) => names,
            None => {
                self.short_names = short_names::all(db)?;
                self.names.insert(self.catalog.names(db)?)
            }
        };
        Ok(names.find(typed, &self.short_names, self.with_inactive, limit))
    }
}

impl Catalog {
    pub fn reader(&self, with_inactive: bool) -> Reader<'_> {
        Reader {
            catalog: self,
            with_inactive,
            names: None,
            short_names: Vec::new(),
        }
    }

    fn names(&self, db: &Connection) -> ApiResult<Arc<Names>> {
        let revision = db.query_one(
            "SELECT COALESCE(MAX(version), 0) FROM products",
            (),
            |row| row.get(0),
        )?;
        let held = self.0.lock().map_err(ApiError::internal)?.clone();
        if held.revision == revision {
            return Ok(held);
        }
        let read = Arc::new(Names::read(db, revision)?);
        // A crash can lose a change that is not on the disk yet and give its revision to
        // another one. These names would then be kept as if they were the newer ones. The
        // standby can lose it too, but whoever takes over starts with no names at all.
        db.flush_here()?;
        // A search that began before the latest change must not put older names back.
        let mut held = self.0.lock().map_err(ApiError::internal)?;
        if held.revision < revision {
            *held = read.clone();
        }
        Ok(read)
    }
}

impl Names {
    fn read(db: &Connection, revision: i64) -> ApiResult<Self> {
        let mut names = Self {
            revision,
            ..Self::default()
        };
        let all = "SELECT id, search_text, active, code, name, COALESCE(brand, '')
            FROM products ORDER BY name, id";
        db.stream(all, (), |row| {
            names.text.push_str(&row.get::<String>(1)?);
            names.products.push(Entry {
                id: row.get(0)?,
                end: names.text.len(),
                active: row.get(2)?,
                goods: Goods::new(
                    &row.get::<String>(3)?,
                    &row.get::<String>(4)?,
                    &row.get::<String>(5)?,
                ),
            });
            Ok(())
        })?;
        names.text.shrink_to_fit();
        names.products.shrink_to_fit();
        Ok(names)
    }

    fn find(
        &self,
        typed: &str,
        short_names: &[(String, String)],
        with_inactive: bool,
        limit: usize,
    ) -> Vec<(i64, i32)> {
        let mut start = 0;
        let mut ids = Vec::with_capacity(self.products.len());
        let mut goods = Vec::with_capacity(self.products.len());
        for product in &self.products {
            let text = &self.text[start..product.end];
            start = product.end;
            if product.active || with_inactive {
                ids.push(product.id);
                goods.push((&product.goods, text));
            }
        }
        if crate::text::words(typed).is_empty() {
            return ids.into_iter().take(limit).map(|id| (id, 0)).collect();
        }
        // They are in the order of their names already.
        likely::find(&goods, typed, short_names, limit, |one, other| {
            one.cmp(&other)
        })
        .into_iter()
        .map(|(at, points)| (ids[at], points))
        .collect()
    }
}
