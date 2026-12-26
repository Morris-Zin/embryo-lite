//! Which suppliers sell a product: to raise the prices of everything that comes from one of them.
//!
//! The purchases of every shop tell it, because prices are the same in every shop. A purchase of
//! a packing code tells it of the piece too, and the other way round. For goods that nobody
//! bought here yet, a person or a file says it. A person can also say that a supplier no longer
//! sells something. That counts until the next purchase from them.

use axum::Json;
use axum::extract::State;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did};
use crate::auth::Session;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::rights::Right;

/// How many suppliers sell a product.
#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SoldBy {
    One,
    Several,
    Nobody,
}

/// Chooses products by who sells them.
#[derive(Clone, Copy, Default, Deserialize)]
pub struct From {
    pub supplier_id: Option<i64>,
    pub sold_by: Option<SoldBy>,
}

impl From {
    pub fn chooses(self) -> bool {
        self.supplier_id.is_some() || self.sold_by.is_some()
    }

    /// The products it chooses, those that are off sale too. `None` when it leaves none out.
    pub fn products(self, db: &Connection) -> ApiResult<Option<Vec<i64>>> {
        if !self.chooses() {
            return Ok(None);
        }
        let sold_by = self.sold_by;
        let ids = db.query(
            "WITH counted AS (
                 SELECT holder_id, COUNT(*) AS suppliers, BOOL_OR(supplier_id = $1) AS theirs
                 FROM sold_by GROUP BY holder_id)
             SELECT p.id FROM products p
             LEFT JOIN counted c ON c.holder_id = COALESCE(p.base_product_id, p.id)
             WHERE ($1::BIGINT IS NULL OR c.theirs) AND ($2::BIGINT IS NULL OR c.suppliers = $2)
               AND (NOT $3 OR c.suppliers > 1) AND (NOT $4 OR c.suppliers IS NULL)
             ORDER BY p.id",
            params![
                self.supplier_id,
                (sold_by == Some(SoldBy::One)).then_some(1_i64),
                sold_by == Some(SoldBy::Several),
                sold_by == Some(SoldBy::Nobody)
            ],
            |row| row.get(0),
        )?;
        Ok(Some(ids))
    }
}

/// Changing many prices is for a few people, and the names of suppliers for those who buy.
pub fn may_see(session: &Session) -> ApiResult<()> {
    session.require(Right::ChangePrices)?;
    session.require(Right::ChangeManyPrices)?;
    session.require(Right::Purchase)
}

/// Adds to each product who sells it.
pub fn add(db: &Connection, products: &mut [Value]) -> ApiResult<()> {
    let id_of = |product: &Value| product["id"].as_i64().unwrap_or_default();
    let ids: Vec<i64> = products.iter().map(id_of).collect();
    let mut found: Vec<(i64, i64, String)> = db.query(
        "SELECT p.id, s.id, s.name
         FROM sold_by b JOIN suppliers s ON s.id = b.supplier_id
         JOIN products p ON b.holder_id = COALESCE(p.base_product_id, p.id)
         WHERE p.id = ANY($1) ORDER BY s.name, s.id",
        params![ids],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    // Keeps the order of the names within a product.
    found.sort_by_key(|(product, _, _)| *product);
    for product in products {
        let id = id_of(product);
        let first = found.partition_point(|(product, _, _)| *product < id);
        let theirs = found[first..].iter().take_while(|one| one.0 == id);
        product["suppliers"] = theirs
            .map(|(_, id, name)| json!({ "id": id, "name": name }))
            .collect();
    }
    Ok(())
}

/// Every supplier, with how many products only they sell and how many others sell too.
pub async fn list(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    may_see(&session)?;
    app.db
        .report(|db| {
            // The row without a supplier counts the products that nobody sells. One question
            // for both, because it reads every purchase.
            let mut nobody = 0;
            let rows: Vec<(Option<i64>, Option<String>, i64, i64)> = db.query(
                "WITH known AS (
                     SELECT supplier_id, holder_id,
                            COUNT(*) OVER (PARTITION BY holder_id) > 1 AS several FROM sold_by),
                 counted AS (
                     SELECT k.supplier_id, COUNT(*) FILTER (WHERE k.several IS NOT TRUE) AS one,
                            COUNT(*) FILTER (WHERE k.several) AS several
                     FROM products p
                     LEFT JOIN known k ON k.holder_id = COALESCE(p.base_product_id, p.id)
                     GROUP BY k.supplier_id)
                 SELECT s.id, s.name, COALESCE(c.one, 0), COALESCE(c.several, 0)
                 FROM suppliers s FULL JOIN counted c ON c.supplier_id = s.id
                 ORDER BY s.name, s.id",
                (),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            let mut suppliers = Vec::new();
            for (id, name, one, several) in rows {
                match id {
                    Some(_) => suppliers
                        .push(json!({ "id": id, "name": name, "one": one, "several": several })),
                    None => nobody = one,
                }
            }
            Ok(Json(json!({ "suppliers": suppliers, "nobody": nobody })))
        })
        .await
}

pub fn name(db: &Connection, supplier: i64) -> ApiResult<String> {
    let name = "SELECT name FROM suppliers WHERE id = $1";
    db.query_opt(name, [supplier], |row| row.get(0))?
        .ok_or_else(|| ApiError::invalid("unknown_reference"))
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Said {
    supplier_id: i64,
    products: Vec<i64>,
    /// False takes these goods away from the supplier.
    sells: bool,
}

/// Says by hand whether a supplier sells some products. Saying it again changes nothing.
pub async fn say(
    State(app): State<App>,
    session: Session,
    Json(said): Json<Said>,
) -> ApiResult<Json<Value>> {
    if said.products.is_empty() {
        return Err(ApiError::invalid("invalid_lines"));
    }
    app.write_as(session, move |db, session| {
        may_see(session)?;
        // No code is linked with another one meanwhile.
        lock::product_list(db)?;
        let name = name(db, said.supplier_id)?;
        let known: Vec<i64> = db.query(
            "SELECT id FROM products WHERE id = ANY($1)",
            params![said.products],
            |row| row.get(0),
        )?;
        if let Some(id) = said.products.iter().find(|id| !known.contains(id)) {
            return Err(ApiError::unknown_product(*id));
        }
        let changed = set(db, said.supplier_id, &known, said.sells)?;
        if changed == 0 {
            activity::nothing_new(db);
        } else {
            Did::new("seller")
                .of(said.supplier_id)
                .numbered(&name)
                .with("products", changed)
                .with("sells", said.sells)
                .save(db, session)?;
        }
        Ok(Json(json!({ "changed": changed })))
    })
    .await
}

/// Every code that shares its stock with one of the products.
const FAMILY: &str = "SELECT p.id FROM products p WHERE COALESCE(p.base_product_id, p.id) IN
    (SELECT COALESCE(w.base_product_id, w.id) FROM products w WHERE w.id = ANY($1))";

/// Returns for how many of the products this was not said yet. Comes after
/// `lock::product_list`.
pub fn set(db: &Connection, supplier: i64, products: &[i64], sells: bool) -> ApiResult<usize> {
    // A "yes" is kept even where a purchase says the same, because that may be undone.
    let new = match sells {
        true => {
            "NOT EXISTS (SELECT 1 FROM said_sellers s WHERE s.product_id = p.id
                         AND s.supplier_id = $2 AND s.no_until IS NULL)"
        }
        false => {
            "EXISTS (SELECT 1 FROM sold_by b WHERE b.supplier_id = $2
                     AND b.holder_id = COALESCE(p.base_product_id, p.id))"
        }
    };
    let new: Vec<i64> = db.query(
        &format!("SELECT p.id FROM products p WHERE p.id = ANY($1) AND {new}"),
        params![products, supplier],
        |row| row.get(0),
    )?;
    if new.is_empty() {
        return Ok(0);
    }
    db.execute(
        &format!("DELETE FROM said_sellers WHERE supplier_id = $2 AND product_id IN ({FAMILY})"),
        params![new, supplier],
    )?;
    // For every linked code, so that it stays so when they are taken apart.
    db.execute(
        &format!(
            "INSERT INTO said_sellers (product_id, supplier_id, no_until)
             SELECT f.id, $2, CASE WHEN NOT $3 THEN m.newest END FROM ({FAMILY}) f,
                    (SELECT MAX(id) AS newest FROM purchases WHERE supplier_id = $2) m
             WHERE $3 OR m.newest IS NOT NULL"
        ),
        params![new, supplier, sells],
    )?;
    Ok(new.len())
}

/// A correction is not a new purchase: what the supplier no longer sells stays so, if the
/// purchase it replaces had those goods already.
pub fn purchase_replaced(db: &Connection, old: i64, new: i64) -> ApiResult<()> {
    db.execute(
        "UPDATE said_sellers s SET no_until = $2
         FROM purchases v, purchases w, products p
         WHERE v.id = $1 AND w.id = $2 AND v.supplier_id = w.supplier_id
           AND s.supplier_id = v.supplier_id AND s.no_until >= $1 AND p.id = s.product_id
           AND COALESCE(p.base_product_id, p.id) IN
               (SELECT COALESCE(o.base_product_id, o.id)
                FROM purchase_lines l JOIN products o ON o.id = l.product_id
                WHERE l.purchase_id = $1)
           AND NOT EXISTS
               (SELECT 1 FROM purchases n JOIN purchase_lines l ON l.purchase_id = n.id
                WHERE l.product_id = s.product_id AND n.supplier_id = s.supplier_id
                  AND n.id > s.no_until AND n.id NOT IN ($1, $2) AND NOT n.voided)",
        [old, new],
    )?;
    Ok(())
}
