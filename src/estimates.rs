//! What goods are taken to cost when they are sold before anybody ever entered a cost of them.
//!
//! Without an estimate the whole price would count as profit until the purchase is entered. The
//! estimate is the usual part of the list price that goods of the same group cost. It stays with
//! the movement it was made for, and never becomes a cost that somebody is shown or that other
//! goods get.

use std::collections::HashMap;

use crate::db::{Connection, params};
use crate::error::ApiResult;

/// With fewer goods to compare with, one odd price decides too much.
const AT_LEAST: i64 = 5;

/// For one piece of each product, at most its list price. Where the usual goods cost more than
/// their own, the prices are not real ones, and say nothing. Those without a list price, or with too few goods in their
/// group that have a price and a cost somebody entered, are left out.
pub fn for_a_piece(db: &Connection, products: &[i64]) -> ApiResult<HashMap<i64, i64>> {
    let found = db.query(
        "WITH wanted AS (
             SELECT p.id, p.product_group, r.price_cents
             FROM products p JOIN prices r ON r.product_id = p.id AND r.level = 1
             WHERE p.id = ANY($1) AND p.product_group <> ''
         ), usual AS (
             -- The middle one, or what is halfway between the two in the middle.
             SELECT o.product_group, (PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY o.part)
                        + PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY o.part DESC)) / 2 AS part
             FROM (SELECT p.product_group,
                          k.value_cents::NUMERIC / (k.qty::NUMERIC * r.price_cents) AS part
                   FROM products p JOIN known_costs k ON k.product_id = p.id AND k.certain
                   JOIN prices r ON r.product_id = p.id AND r.level = 1
                   WHERE p.product_group IN (SELECT product_group FROM wanted)) o
             GROUP BY o.product_group HAVING COUNT(*) >= $2
         )
         -- A half goes up, also when the division above could not write it down in full.
         SELECT w.id, GREATEST(ROUND(ROUND(w.price_cents * u.part, 6)), 1)::BIGINT
         FROM wanted w JOIN usual u USING (product_group) WHERE u.part <= 1",
        params![products, AT_LEAST],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(found.into_iter().collect())
}
