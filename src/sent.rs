//! What was sent of what a customer ordered. One order can become several sales, and what they
//! leave out is shown when the customer orders again.

use std::collections::HashMap;
use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did};
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::orders::Order;
use crate::rights::Right;

/// Days, with today, in which an order may have left something out that is still worth asking
/// about.
pub const DAYS: i64 = 180;

/// How many of a line `l` of a sale never left the shop, as a correction said later.
const NEVER_LEFT: &str = "(SELECT COALESCE(SUM(b.qty), 0)
    FROM correction_lines b JOIN corrections k ON k.id = b.correction_id
    WHERE b.sale_line_id = l.id AND k.status = 'approved'
      AND k.reason IN ('not_found', 'typed_wrong'))";

/// The lines of the orders `$1`, each with its goods and what was sent of them, in pieces. A
/// pack counts as the pieces that were in it then, whichever code it was ordered or sold by. The
/// same code always counts as the same. What was sent of something fills its lines from the first
/// one on.
static LINES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH wanted AS (
        SELECT l.id, l.order_id, l.product_id, l.qty, l.units,
               COALESCE(l.stock_product_id, l.product_id) AS holder, l.qty * l.units AS pieces,
               SUM(l.qty * l.units) OVER (
                   PARTITION BY l.order_id, COALESCE(l.stock_product_id, l.product_id)
                   ORDER BY l.id) AS until
        FROM order_lines l WHERE l.order_id = ANY($1)
    ), codes AS (
        SELECT order_id, product_id, MIN(holder) AS holder, MIN(units) AS units
        FROM wanted GROUP BY 1, 2
    ), sold AS (
        SELECT o.order_id, COALESCE(c.holder, l.stock_product_id, l.product_id) AS holder,
               SUM((l.qty - u.qty) * COALESCE(c.units, l.units)) AS pieces
        FROM order_sales o JOIN sale_lines l ON l.sale_id = o.sale_id
        CROSS JOIN LATERAL (SELECT {NEVER_LEFT} AS qty) u
        LEFT JOIN codes c ON c.order_id = o.order_id AND c.product_id = l.product_id
        WHERE o.order_id = ANY($1) GROUP BY 1, 2
    ), filled AS (
        SELECT w.*, LEAST(w.pieces, GREATEST(0, COALESCE(s.pieces, 0) - (w.until - w.pieces)))::BIGINT
                        AS sent
        FROM wanted w LEFT JOIN sold s USING (order_id, holder)
    )"
    )
});

/// The lines of one order. What is not a whole number of packs is only given in pieces.
pub fn lines(db: &Connection, order: i64) -> ApiResult<Vec<Value>> {
    Ok(db.query(
        &format!(
            "{} SELECT f.product_id, p.code, p.name, f.qty, p.sale_unit AS unit, f.units,
                    f.sent AS sent_pieces, f.pieces - f.sent AS missing_pieces,
                    CASE WHEN f.sent % f.units = 0 THEN f.sent / f.units END AS sent_qty,
                    CASE WHEN f.sent % f.units = 0 THEN f.qty - f.sent / f.units END AS missing_qty
             FROM filled f JOIN products p ON p.id = f.product_id ORDER BY f.id",
            *LINES
        ),
        params![vec![order]],
        object,
    )?)
}

/// How much of each of these orders was sent, all their lines together. What is not a whole
/// number of packs is only given in pieces.
pub fn totals(db: &Connection, orders: &[i64]) -> ApiResult<HashMap<i64, Value>> {
    let rows: Vec<(i64, Value)> = db.query(
        &format!(
            "{} SELECT order_id, SUM(sent)::BIGINT AS sent_pieces,
                    SUM(pieces - sent)::BIGINT AS missing_pieces,
                    CASE WHEN BOOL_AND(sent % units = 0)
                         THEN SUM(sent / units)::BIGINT END AS sent_qty,
                    CASE WHEN BOOL_AND(sent % units = 0)
                         THEN SUM(qty - sent / units)::BIGINT END AS missing_qty
             FROM filled GROUP BY order_id",
            *LINES
        ),
        params![orders],
        |row| Ok((row.get(0)?, object(row)?)),
    )?;
    Ok(rows.into_iter().collect())
}

/// What these orders still take out of the stock of `holder`, in the units it is held in. A pack
/// counts with the pieces it holds today, because the stock goes down by those. A rest that the
/// customer does not want is not taken any more. What they bought in other sales since the first
/// one comes off the rest of the goods that went then, with the pieces that went. Only a code of the
/// order itself always counts as the same. What they only ordered again does not come off until it
/// is sold.
pub fn still_to_take(db: &Connection, orders: &[i64], holder: i64) -> ApiResult<i64> {
    Ok(db.query_one(
        &format!(
            "{}, short AS (
                 SELECT f.order_id, SUM(((f.pieces - f.sent) * p.base_units + f.units - 1)
                                        / f.units) AS pieces
                 FROM filled f JOIN products p ON p.id = f.product_id
                 WHERE COALESCE(p.base_product_id, p.id) = $2 GROUP BY 1
             )
             SELECT COALESCE(SUM(GREATEST(0, f.pieces - COALESCE(b.pieces, 0))), 0)::BIGINT
             FROM short f JOIN orders o ON o.id = f.order_id
             CROSS JOIN LATERAL (
                 SELECT SUM(CASE
                            WHEN EXISTS (SELECT 1 FROM wanted w WHERE w.order_id = o.id
                                             AND w.product_id = l.product_id)
                                THEN CASE WHEN COALESCE(p.base_product_id, p.id) = $2
                                          THEN (l.qty - {NEVER_LEFT}) * p.base_units END
                            WHEN COALESCE(l.stock_product_id, l.product_id) = $2
                                THEN (l.qty - {NEVER_LEFT}) * l.units END) AS pieces
                 FROM sales v JOIN sale_lines l ON l.sale_id = v.id
                 JOIN products p ON p.id = l.product_id
                 WHERE v.customer_id = o.customer_id AND v.shop_id = o.shop_id
                   AND v.id > (SELECT MIN(sale_id) FROM order_sales WHERE order_id = o.id)
                   AND $2 IN (COALESCE(p.base_product_id, p.id),
                              COALESCE(l.stock_product_id, l.product_id))
                   AND NOT EXISTS (SELECT 1 FROM order_sales j
                                   WHERE j.sale_id = v.id AND j.order_id = o.id)) b
             WHERE f.pieces > 0 AND NOT o.settled AND o.cancelled_reason IS NULL",
            *LINES
        ),
        params![orders, holder],
        |row| row.get(0),
    )?)
}

/// Joins an order and a sale. The order must be locked.
pub fn join(db: &Connection, order: i64, sale: i64) -> ApiResult<()> {
    db.execute(
        "INSERT INTO order_sales (order_id, sale_id) VALUES ($1, $2)",
        [order, sale],
    )?;
    db.execute("UPDATE orders SET sales = sales + 1 WHERE id = $1", [order])?;
    Ok(())
}

/// Makes these the sales of an order, which must be locked.
pub fn replace(db: &Connection, order: i64, sales: &[i64]) -> ApiResult<()> {
    db.execute(
        "DELETE FROM order_sales WHERE order_id = $1 AND sale_id <> ALL($2)",
        params![order, sales],
    )?;
    db.execute(
        "INSERT INTO order_sales (order_id, sale_id) SELECT $1, UNNEST($2::BIGINT[])
         ON CONFLICT DO NOTHING",
        params![order, sales],
    )?;
    let taken: Option<i64> = db.query_opt(
        "SELECT order_id FROM order_sales WHERE sale_id = ANY($1) AND order_id <> $2 LIMIT 1",
        params![sales, order],
        |row| row.get(0),
    )?;
    if let Some(other) = taken {
        return Err(ApiError::conflict("sale_of_another_order").with(json!({ "order_id": other })));
    }
    db.execute(
        "UPDATE orders SET sales = CARDINALITY($2::BIGINT[]) WHERE id = $1",
        params![order, sales],
    )?;
    Ok(())
}

/// What a customer ordered here and did not get, the newest order first, until they order or
/// buy it again or do not want it any more. An order says so once something of it was sold.
pub async fn missed(
    State(app): State<App>,
    session: Session,
    Path(customer): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::HandleOrders)?;
    app.db
        .read(move |db| {
            let shop = session.shop()?;
            let orders: Vec<i64> = db.query(
                "SELECT id FROM orders WHERE customer_id = $1 AND shop_id = $2 AND sales > 0
                   AND NOT settled AND cancelled_reason IS NULL AND business_date >= $3
                 ORDER BY id DESC LIMIT 100",
                params![customer, shop, clock::window_start(DAYS)],
                |row| row.get(0),
            )?;
            // What they ordered and bought since is read once, and then compared with each line. A
            // part of a pack is asked for in pieces.
            let rows: Vec<Value> = db.query(
                &format!(
                    "{}, short AS MATERIALIZED (
                         SELECT f.*, (SELECT MIN(sale_id) FROM order_sales
                                      WHERE order_id = f.order_id) AS first_sale
                         FROM filled f WHERE f.sent < f.pieces
                     ), ordered AS MATERIALIZED (
                         SELECT l.product_id, COALESCE(l.stock_product_id, l.product_id) AS holder,
                                MAX(o.id) AS last
                         FROM orders o JOIN order_lines l ON l.order_id = o.id
                         WHERE o.customer_id = $2 AND o.shop_id = $3 AND o.cancelled_reason IS NULL
                           AND o.id > (SELECT MIN(order_id) FROM short)
                         GROUP BY 1, 2
                     ), bought AS MATERIALIZED (
                         -- A sale belongs to one order at most, and does not count for that one.
                         SELECT l.product_id, COALESCE(l.stock_product_id, l.product_id) AS holder,
                                j.order_id, MAX(v.id) AS last
                         FROM sales v JOIN sale_lines l ON l.sale_id = v.id
                         LEFT JOIN order_sales j ON j.sale_id = v.id
                         WHERE v.customer_id = $2 AND v.shop_id = $3 AND l.qty > {NEVER_LEFT}
                           AND v.id > (SELECT MIN(first_sale) FROM short)
                         GROUP BY 1, 2, 3
                     )
                     SELECT f.order_id, o.business_date AS date, p.id AS product_id, p.code,
                            p.name, p.sale_unit AS unit, f.pieces / u.units AS ordered_qty, f.sent / u.units AS sent_qty,
                            (f.pieces - f.sent) / u.units AS missing_qty
                     FROM short f JOIN orders o ON o.id = f.order_id
                     CROSS JOIN LATERAL (
                         SELECT CASE WHEN f.sent % f.units = 0 THEN f.units ELSE 1 END AS units) u
                     JOIN products p ON p.id = CASE WHEN u.units = f.units THEN f.product_id
                                                    ELSE f.holder END
                     WHERE p.active
                       -- The same code or the same goods. With OR in one of them, PostgreSQL would
                       -- compare every line with everything.
                       AND NOT EXISTS (SELECT 1 FROM ordered a
                                       WHERE a.product_id = f.product_id AND a.last > f.order_id)
                       AND NOT EXISTS (SELECT 1 FROM ordered a
                                       WHERE a.holder = f.holder AND a.last > f.order_id)
                       AND NOT EXISTS (SELECT 1 FROM bought a
                                       WHERE a.product_id = f.product_id AND a.last > f.first_sale
                                         AND a.order_id IS DISTINCT FROM f.order_id)
                       AND NOT EXISTS (SELECT 1 FROM bought a
                                       WHERE a.holder = f.holder AND a.last > f.first_sale
                                         AND a.order_id IS DISTINCT FROM f.order_id)
                     ORDER BY f.order_id DESC, f.id",
                    *LINES
                ),
                params![orders, customer, shop],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settled {
    settled: bool,
}

/// The customer does not want the rest of an order any more, or does after all.
pub async fn settle(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(Settled { settled }): Json<Settled>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        Order::lock_to_send(db, session, id)?;
        let changed = db.execute(
            "UPDATE orders SET settled = $2 WHERE id = $1 AND settled <> $2",
            params![id, settled],
        )?;
        match changed {
            0 => activity::nothing_new(db),
            _ => Did::new("order_settled")
                .at_shop_of("orders", id)
                .of(id)
                .with("settled", settled)
                .save(db, session)?,
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}
