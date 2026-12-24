//! Product names kept in memory, because a search has to look inside every one of them.
//!
//! The database stays the only truth. Each search first asks it for the newest product
//! revision, inside its own snapshot, and reads the names again when that has moved on.

use std::sync::{Arc, Mutex};

use crate::db::Connection;
use memchr::memmem::Finder;

use crate::error::{ApiError, ApiResult};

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
    /// Where this product's text ends. It starts where the one before ends.
    end: usize,
    active: bool,
}

impl Catalog {
    /// The first `limit` products, by name, whose text contains every word.
    pub fn find(
        &self,
        db: &Connection,
        words: &[String],
        with_inactive: bool,
        limit: usize,
    ) -> ApiResult<Vec<i64>> {
        Ok(self.names(db)?.find(words, with_inactive, limit))
    }

    fn names(&self, db: &Connection) -> ApiResult<Arc<Names>> {
        let revision = db.query_one(
            "SELECT COALESCE(MAX(revision), 0) FROM products",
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
        let all = "SELECT id, search_text, active FROM products ORDER BY name, id";
        db.stream(all, (), |row| {
            names.text.push_str(&row.get::<String>(1)?);
            names.products.push(Entry {
                id: row.get(0)?,
                end: names.text.len(),
                active: row.get(2)?,
            });
            Ok(())
        })?;
        names.text.shrink_to_fit();
        names.products.shrink_to_fit();
        Ok(names)
    }

    fn find(&self, words: &[String], with_inactive: bool, limit: usize) -> Vec<i64> {
        let text = self.text.as_bytes();
        let finders: Vec<Finder> = words.iter().map(Finder::new).collect();
        // The longest word is in the fewest names, so it decides where to look.
        let rarest = finders.iter().max_by_key(|finder| finder.needle().len());
        let mut found = Vec::new();
        let mut index = 0;
        while index < self.products.len() && found.len() < limit {
            let start = match index {
                0 => 0,
                _ => self.products[index - 1].end,
            };
            if let Some(rarest) = rarest {
                let Some(at) = rarest.find(&text[start..]) else {
                    break;
                };
                // The product this match begins in. The match may run on into the next one.
                let at = start + at;
                index += self.products[index..].partition_point(|product| product.end <= at);
            }
            let start = match index {
                0 => 0,
                _ => self.products[index - 1].end,
            };
            let product = &self.products[index];
            let own = &text[start..product.end];
            if (product.active || with_inactive)
                && finders.iter().all(|finder| finder.find(own).is_some())
            {
                found.push(product.id);
            }
            index += 1;
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(texts: &[&str]) -> Names {
        let mut names = Names::default();
        for (id, text) in (1..).zip(texts) {
            names.text.push_str(text);
            names.products.push(Entry {
                id,
                end: names.text.len(),
                active: !text.starts_with('-'),
            });
        }
        names
    }

    #[test]
    fn finds_what_looking_at_each_name_finds() {
        let texts = [
            "",
            "abc",
            "cab",
            "-abab",
            "",
            "b",
            "ba\nab",
            "စာအုပ်",
            "အုပ်စာ",
            "aab",
        ];
        let names = names(&texts);
        for query in [
            "",
            "a",
            "ab",
            "ca",
            "bb",
            "cc",
            "ab b",
            "b aa",
            "စာ",
            "ပ်စ",
            "\n",
            "zz",
        ] {
            let words: Vec<String> = query
                .split(' ')
                .filter(|word| !word.is_empty())
                .map(str::to_owned)
                .collect();
            for (all, limit) in [(true, 99), (false, 99), (true, 2), (false, 0)] {
                let expected: Vec<i64> = (1..)
                    .zip(texts)
                    .filter(|(_, text)| all || !text.starts_with('-'))
                    .filter(|(_, text)| words.iter().all(|word| text.contains(word.as_str())))
                    .map(|(id, _)| id)
                    .take(limit)
                    .collect();
                assert_eq!(names.find(&words, all, limit), expected, "{query:?}");
            }
        }
        assert_eq!(names.find(&[], true, 3), [1, 2, 3]);
    }
}
