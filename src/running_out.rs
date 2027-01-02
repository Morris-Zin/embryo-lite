//! What will soon be gone, by what each shop sold in the last weeks.

use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};
use time::Duration;

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::params;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::reports::report_shop;
use crate::rights::Right;

/// Whole weeks, so that each weekday counts as often as the others.
const DAYS: i64 = 28;
/// With fewer days of sales nobody can say how fast something goes.
const LEAST_DAYS: i64 = 7;
/// What sold on fewer days was one large order, not something that is asked for again and again.
const LEAST_SOLD_DAYS: i64 = 3;
const MOST: usize = 200;

#[derive(Deserialize)]
pub struct Wanted {
    shop_id: Option<i64>,
    within: Option<i64>,
}

/// On how many of these days each shop sold anything, in either program. A day without any sale is
/// a day that it was closed, or one that nobody told this system about. Neither says that the
/// goods go slowly.
const OPEN: &str = "
    open AS (
        SELECT shop_id, COUNT(DISTINCT day) AS days FROM (
            SELECT v.shop_id, v.business_date AS day FROM sales v
            WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3
              AND EXISTS (SELECT 1 FROM sale_lines l WHERE l.sale_id = v.id)
            UNION ALL
            SELECT v.shop_id, v.business_date FROM old_sales v
            WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3
              AND NOT v.is_return
        ) d GROUP BY shop_id
    )";

/// Everything is counted in the code that holds the stock today, whatever held it when it was sold,
/// because that stock is what the next sale takes. A shop that tries this system enters
/// each sale in the program from before too, so of one day and one code only the larger of the
/// two counts.
const SOLD: &str = "
    lines AS (
        SELECT v.shop_id, v.business_date AS day, l.product_id,
               l.qty AS sold, 0::BIGINT AS back,
               0::BIGINT AS old_sold, 0::BIGINT AS old_back
        FROM sales v JOIN sale_lines l ON l.sale_id = v.id
        WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3
        UNION ALL
        -- What came back today of an earlier sale is mostly a correction, and undoes it at once.
        SELECT v.shop_id, LEAST(v.business_date, $3), l.product_id, 0, l.qty, 0, 0
        FROM sale_returns v JOIN sale_return_lines l ON l.return_id = v.id
        LEFT JOIN sale_lines o ON o.id = l.sale_line_id LEFT JOIN sales s ON s.id = o.sale_id
        WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date >= $2
          AND COALESCE(s.business_date, v.business_date) <= $3
        UNION ALL
        SELECT v.shop_id, v.business_date, l.product_id, 0, 0,
               CASE WHEN v.is_return THEN 0 ELSE l.qty END, CASE WHEN v.is_return THEN l.qty ELSE 0 END
        FROM old_sales v JOIN old_sale_lines l ON l.old_sale_id = v.id
        WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3
    ),
    by_day AS (
        SELECT l.shop_id, COALESCE(p.base_product_id, p.id) AS holder,
               GREATEST(SUM(l.sold * u.units), SUM(l.old_sold * u.units)) AS sold,
               GREATEST(SUM(l.back * u.units), SUM(l.old_back * u.units)) AS back
        FROM lines l JOIN products p ON p.id = l.product_id
        CROSS JOIN LATERAL (SELECT CASE WHEN p.base_product_id IS NULL THEN 1 ELSE p.base_units END) u(units)
        GROUP BY l.shop_id, holder, l.day
    ),
    sold AS (
        SELECT shop_id, holder, (SUM(sold) - SUM(back))::BIGINT AS qty
        FROM by_day GROUP BY shop_id, holder
        HAVING COUNT(*) FILTER (WHERE sold > 0) >= $5 AND SUM(sold) > SUM(back)
    )";

/// The products of each shop that last at most `within` days, what is gone already first.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(wanted): Query<Wanted>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeTotals)?;
    session.require(Right::SeeAllVouchers)?;
    let only = report_shop(&session, wanted.shop_id)?;
    let within = wanted.within.unwrap_or(7);
    if !(0..=90).contains(&within) {
        return Err(ApiError::invalid("invalid_days"));
    }
    let others = session.may(Right::SeeOtherShopsStock);
    app.db
        .report(move |db| {
            let today = clock::today();
            let to = clock::text(today - Duration::days(1));
            let from = clock::text(today - Duration::days(DAYS));
            let now = clock::now();
            let mut shops: Vec<Value> = db.query(
                &format!(
                    "WITH {OPEN}
                     SELECT h.id AS shop_id, h.name AS shop, COALESCE(o.days, 0) AS days,
                            (SELECT created_at FROM sales WHERE shop_id = h.id AND NOT old_debt
                             ORDER BY business_date DESC, id DESC LIMIT 1) AS last_sale_at
                     FROM shops h LEFT JOIN open o ON o.shop_id = h.id
                     WHERE $1::BIGINT IS NULL OR h.id = $1 ORDER BY h.id"
                ),
                params![only, from, to],
                object,
            )?;
            let found: Vec<Value> = db.query(
                &format!(
                    "WITH {OPEN}, {SOLD}
                     SELECT s.shop_id, p.id AS product_id, p.code, p.name, p.sale_unit AS unit,
                            COALESCE(k.qty, 0) AS stock_qty, s.qty AS sold_qty,
                            (GREATEST(COALESCE(k.qty, 0), 0) * o.days / s.qty)::BIGINT AS days_left,
                            CASE WHEN $7 THEN (
                                SELECT COALESCE(JSON_AGG(JSON_BUILD_OBJECT('shop_id', e.shop_id, 'qty', e.qty)
                                                          ORDER BY e.qty DESC, e.shop_id), '[]')
                                FROM stock e WHERE e.product_id = s.holder AND e.shop_id <> s.shop_id AND e.qty > 0
                            ) END AS elsewhere
                     FROM sold s JOIN open o ON o.shop_id = s.shop_id AND o.days >= $4
                     JOIN products p ON p.id = s.holder
                     LEFT JOIN stock k ON k.product_id = s.holder AND k.shop_id = s.shop_id
                     WHERE EXISTS (SELECT 1 FROM products c WHERE c.active AND (c.id = p.id OR c.base_product_id = p.id))
                       AND GREATEST(COALESCE(k.qty, 0), 0) * o.days < ($6 + 1) * s.qty
                     ORDER BY days_left, s.qty DESC, p.id"
                ),
                params![only, from, to, LEAST_DAYS, LEAST_SOLD_DAYS, within, others],
                object,
            )?;
            for shop in &mut shops {
                let mut products: Vec<Value> = (found.iter())
                    .filter(|one| one["shop_id"] == shop["shop_id"])
                    .cloned()
                    .collect();
                shop["count"] = json!(products.len());
                products.truncate(MOST);
                for product in &mut products {
                    if let Some(fields) = product.as_object_mut() {
                        fields.remove("shop_id");
                        if !others {
                            fields.remove("elsewhere");
                        }
                    }
                }
                shop["products"] = Value::Array(products);
            }
            Ok(Json(
                json!({ "at": now, "from": from, "to": to, "within": within, "shops": shops }),
            ))
        })
        .await
}
