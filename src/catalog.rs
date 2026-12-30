//! Product names kept in memory, because a search has to look inside every one of them.
//!
//! The database stays the only truth. Each search first asks it for the newest product
//! revision, inside its own snapshot, and reads the names again when that has moved on.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use crate::db::Connection;
use crate::error::{ApiError, ApiResult};
use crate::likely::{Builder, Goods, Scores, Shelf};
use crate::short_names;

#[derive(Default)]
pub struct Catalog {
    held: Mutex<Arc<Names>>,
    /// Held while the names are read, because a change makes every search want them at once.
    reading: Mutex<()>,
}

/// Every product, in the order that results are shown.
#[derive(Default)]
struct Names {
    revision: i64,
    shelf: Shelf,
    /// Their numbers, and whether they are still sold.
    products: Box<[i64]>,
    active: Box<[bool]>,
    recent: Mutex<Recent>,
}

// Only the ranking belongs to a catalogue revision. Always read current prices,
// links and stock in the caller's snapshot, even on a hit.
#[derive(Default)]
struct Recent {
    short_names: Vec<(String, String)>,
    rankings: VecDeque<Ranking>,
}

struct Ranking {
    typed: String,
    with_inactive: bool,
    limit: usize,
    matches: Vec<(i64, i32)>,
}

/// The names as one request finds them, read only once and only if it has to look inside them.
pub struct Reader<'a> {
    catalog: &'a Catalog,
    with_inactive: bool,
    names: Option<Arc<Names>>,
    scores: Option<Scores>,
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
                let short_names = short_names::ask(db)?;
                let names = self.catalog.names(db)?;
                self.short_names = short_names.all()?;
                self.names.insert(names)
            }
        };
        Ok(names.find(
            typed,
            &self.short_names,
            self.with_inactive,
            limit,
            &mut self.scores,
        ))
    }
}

impl Catalog {
    pub fn reader(&self, with_inactive: bool) -> Reader<'_> {
        Reader {
            catalog: self,
            with_inactive,
            names: None,
            scores: None,
            short_names: Vec::new(),
        }
    }

    fn names(&self, db: &Connection) -> ApiResult<Arc<Names>> {
        let revision = db.query_one(
            "SELECT COALESCE(MAX(version), 0) FROM products",
            (),
            |row| row.get(0),
        )?;
        let held = self.held()?;
        if held.revision == revision {
            return Ok(held);
        }
        let _reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        let held = self.held()?;
        if held.revision == revision {
            return Ok(held);
        }
        let read = Arc::new(Names::read(db, revision)?);
        // A crash can lose a change that is not on the disk yet and give its revision to
        // another one. These names would then be kept as if they were the newer ones. The
        // standby can lose it too, but whoever takes over starts with no names at all.
        db.flush_here()?;
        // A search that began before the latest change must not put older names back.
        let mut held = self.held.lock().map_err(ApiError::internal)?;
        if held.revision < revision {
            *held = read.clone();
        }
        Ok(read)
    }

    fn held(&self) -> ApiResult<Arc<Names>> {
        Ok(self.held.lock().map_err(ApiError::internal)?.clone())
    }
}

impl Names {
    fn read(db: &Connection, revision: i64) -> ApiResult<Self> {
        let mut builder = Builder::default();
        let mut products = Vec::new();
        let mut active = Vec::new();
        db.stream(
            "SELECT id, active, code, name, COALESCE(brand, ''), search_text
             FROM products ORDER BY name, id",
            (),
            |row| {
                products.push(row.get(0)?);
                active.push(row.get(1)?);
                builder.push(Goods {
                    code: row.text(2)?,
                    name: row.text(3)?,
                    brand: row.text(4)?,
                    text: row.text(5)?,
                });
                Ok(())
            },
        )?;
        Ok(Self {
            revision,
            shelf: builder.finish(),
            recent: Mutex::default(),
            products: products.into_boxed_slice(),
            active: active.into_boxed_slice(),
        })
    }

    fn find(
        &self,
        typed: &str,
        short_names: &[(String, String)],
        with_inactive: bool,
        limit: usize,
        scores: &mut Option<Scores>,
    ) -> Vec<(i64, i32)> {
        const KEEP: usize = 128;
        // Bound both the key and its answer. Long queries are still ranked as usual.
        if typed.len() > 256 || limit > 30 {
            return self.rank(typed, short_names, with_inactive, limit, scores);
        }
        let same =
            |r: &Ranking| r.with_inactive == with_inactive && r.limit == limit && r.typed == typed;
        {
            let recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
            if recent.short_names == short_names
                && let Some(hit) = recent.rankings.iter().rev().find(|r| same(r))
            {
                return hit.matches.clone();
            }
        }
        // Never hold the lock while scoring. Two snapshots may have different
        // abbreviations even when the product revision is the same.
        let matches = self.rank(typed, short_names, with_inactive, limit, scores);
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        if recent.short_names != short_names {
            recent.rankings.clear();
            recent.short_names = short_names.to_vec();
        } else if recent.rankings.iter().rev().any(same) {
            // Another till finished the same search while we were ranking.
            return matches;
        }
        if recent.rankings.len() == KEEP {
            recent.rankings.pop_front();
        }
        recent.rankings.push_back(Ranking {
            typed: typed.to_owned(),
            with_inactive,
            limit,
            matches: matches.clone(),
        });
        matches
    }

    fn rank(
        &self,
        typed: &str,
        short_names: &[(String, String)],
        with_inactive: bool,
        limit: usize,
        scores: &mut Option<Scores>,
    ) -> Vec<(i64, i32)> {
        let shown = |at: usize| with_inactive || self.active[at];
        if crate::text::words(typed).is_empty() {
            let shown = (0..self.products.len()).filter(|at| shown(*at));
            let ids = shown.map(|at| (self.products[at], 0));
            return ids.take(limit).collect();
        }
        // They are in the order of their names already.
        let scores = scores.get_or_insert_with(|| self.shelf.order(short_names, shown));
        (self.shelf)
            .in_order(typed, limit, |one, other| one.cmp(&other), scores)
            .into_iter()
            .map(|(at, points)| (self.products[at], points))
            .collect()
    }
}
