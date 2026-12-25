//! Facts for whoever has to choose the goods, when a customer orders an assortment.

use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::params;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::rights::Right;
use crate::text;

/// Days, with today, whose sales say what sells well.
const DAYS: i64 = 60;

#[derive(Deserialize)]
pub struct Wanted {
    /// Words that all the goods share, such as the maker.
    #[serde(default)]
    q: String,
    customer_id: Option<i64>,
}

/// Goods that are here, the ones that sell best first. How many were sold is only for those
/// who may see totals, because the numbers of all goods would tell what a shop earns.
pub async fn suggest(
    State(app): State<App>,
    session: Session,
    Query(wanted): Query<Wanted>,
) -> ApiResult<Json<Value>> {
    session.require(Right::HandleOrders)?;
    let words: Vec<String> = text::words(&wanted.q).into_iter().take(8).collect();
    if words.is_empty() {
        return Err(ApiError::invalid("words_required"));
    }
    let lookups = app.lookups.clone();
    app.db
        .list(move |db| {
            // It can tell of vouchers that this person may not open, so they cannot go through
            // all customers with it.
            if wanted.customer_id.is_some() && !session.may(Right::SeeAllVouchers) {
                lookups.count(session.user_id)?;
            }
            let from = clock::window_start(DAYS);
            let mut found: Vec<Value> = db.query(
                "WITH here AS MATERIALIZED (
                     SELECT p.id, p.code, p.name, p.sale_unit, s.product_id AS holder,
                            s.qty / p.base_units AS left_qty
                     FROM products p
                     JOIN stock s ON s.product_id = COALESCE(p.base_product_id, p.id) AND s.shop_id = $2
                     WHERE p.active AND s.qty >= p.base_units
                       AND NOT EXISTS (SELECT 1 FROM UNNEST($1::TEXT[]) word WHERE STRPOS(p.search_text, word) = 0)
                 ),
                 -- Where the first sale of these days moved stock. All later ones come after it.
                 first AS (
                     SELECT MIN(id) AS id FROM stock_moves WHERE kind = 'sale' AND ref_id =
                         (SELECT id FROM sales WHERE shop_id = $2 AND business_date >= $3 AND NOT old_debt
                          ORDER BY business_date, id LIMIT 1)
                 ),
                 sold AS (
                     SELECT l.product_id, SUM(l.qty - l.returned_qty)::BIGINT AS qty
                     FROM stock_moves m JOIN sale_lines l ON l.id = m.line_id
                     WHERE m.product_id IN (SELECT holder FROM here) AND m.id >= (SELECT id FROM first)
                       AND m.kind = 'sale' AND m.shop_id = $2
                     GROUP BY l.product_id
                 ),
                 bought AS (
                     SELECT DISTINCT ON (l.product_id) l.product_id, s.business_date AS date, l.qty
                     FROM sales s JOIN sale_lines l ON l.sale_id = s.id
                     WHERE s.customer_id = $4 AND s.shop_id = $2 AND l.qty > l.returned_qty
                     ORDER BY l.product_id, s.id DESC
                 )
                 SELECT h.id, h.code, h.name, h.sale_unit AS unit, h.left_qty,
                        COALESCE(sold.qty, 0) AS sold_qty,
                        bought.date AS last_bought, bought.qty AS last_bought_qty
                 FROM here h LEFT JOIN sold ON sold.product_id = h.id
                 LEFT JOIN bought ON bought.product_id = h.id
                 ORDER BY sold_qty DESC, h.name, h.id LIMIT 100",
                params![words, session.shop()?, from, wanted.customer_id],
                object,
            )?;
            for product in &mut found {
                product["sells"] = json!(product["sold_qty"] != json!(0));
                if !session.may(Right::SeeTotals)
                    && let Some(fields) = product.as_object_mut()
                {
                    fields.remove("sold_qty");
                }
            }
            Ok(Json(json!({ "from": from, "products": found })))
        })
        .await
}

/// Days back that say what sells lately, and after how many a sale counts half.
const LATELY: i64 = 30;
const HALF: i64 = 7;

/// The products that sell most lately, the first ones first, so that whoever reads a
/// handwritten order knows what its words can be. Most lines are something of the season.
pub async fn lately(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::HandleOrders)?;
    app.db
        .list(move |db| {
            let found: Vec<Value> = db.query(
                "SELECT p.code, p.name
                 FROM (SELECT l.product_id,
                              SUM(0.5 ^ (($3::DATE - s.business_date)::DOUBLE PRECISION / $4::BIGINT)) AS weight
                       FROM sales s JOIN sale_lines l ON l.sale_id = s.id
                       WHERE s.shop_id = $1 AND s.business_date >= $2 AND l.qty > l.returned_qty
                       GROUP BY l.product_id) sold
                 JOIN products p ON p.id = sold.product_id AND p.active
                 ORDER BY sold.weight DESC, p.id LIMIT 200",
                params![
                    session.shop()?,
                    clock::window_start(LATELY),
                    clock::text(clock::today()),
                    HALF
                ],
                object,
            )?;
            Ok(Json(json!(found)))
        })
        .await
}
