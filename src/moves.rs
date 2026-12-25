//! What moved the stock of one product in one shop, line by line, to find out why a count is off.

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::db::params;
use crate::error::ApiResult;
use crate::history::object;
use crate::links::Holder;

/// Lines in one answer.
const PAGE: usize = 50;

/// `$4` lines before `$3`. The balance counts back from what the shop holds now, so only lines
/// newer than these are added up, never the whole history. Everything is one statement, so no
/// sale can come between the lines and what is held.
///
/// A line that only corrects a value moved no goods and is left out.
const MOVES: &str = "
    SELECT m.id, m.business_date AS date, m.kind, m.ref_id,
           CASE m.kind
               WHEN 'sale' THEN (SELECT number FROM sales WHERE id = m.ref_id)
               WHEN 'return' THEN (SELECT number FROM sale_returns WHERE id = m.ref_id)
               WHEN 'purchase' THEN (SELECT number FROM purchases WHERE id = m.ref_id)
               WHEN 'void' THEN (SELECT number FROM purchases WHERE id = m.ref_id)
               WHEN 'purchase_return' THEN (SELECT number FROM purchase_returns WHERE id = m.ref_id)
               WHEN 'transfer' THEN (SELECT number FROM transfers WHERE id = m.ref_id)
           END AS number,
           CASE m.kind WHEN 'transfer' THEN
               (SELECT o.name FROM transfers t
                JOIN shops o ON o.id = CASE t.shop_id WHEN $2 THEN t.to_shop_id ELSE t.shop_id END
                WHERE t.id = m.ref_id)
           END AS other_shop,
           u.username, m.qty,
           (COALESCE((SELECT qty FROM stock WHERE product_id = $1 AND shop_id = $2), 0)
            - COALESCE((SELECT SUM(qty) FROM stock_moves
                        WHERE product_id = $1 AND shop_id = $2 AND id >= $3), 0)
            - COALESCE(SUM(m.qty) OVER (ORDER BY m.id DESC ROWS BETWEEN UNBOUNDED PRECEDING
                                                                    AND 1 PRECEDING), 0)
           )::BIGINT AS balance
    FROM (SELECT * FROM stock_moves
          WHERE product_id = $1 AND shop_id = $2 AND id < $3 AND qty <> 0
          ORDER BY id DESC LIMIT $4) m
    JOIN users u ON u.id = m.user_id
    ORDER BY m.id DESC";

#[derive(Deserialize)]
pub struct Filter {
    shop_id: Option<i64>,
    before_id: Option<i64>,
}

/// Owner only, because it shows what everybody did.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Path(product): Path<i64>,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let holder = Holder::found(db, product)?.id;
            let unit: String = db.query_one(
                "SELECT sale_unit FROM products WHERE id = $1",
                [holder],
                |row| row.get(0),
            )?;
            let before = filter.before_id.unwrap_or(i64::MAX);
            // One more tells whether another page follows.
            let page = PAGE as i64 + 1;
            let mut moves: Vec<Value> =
                db.query(MOVES, params![holder, shop, before, page], object)?;
            let more = moves.len() > PAGE;
            moves.truncate(PAGE);
            Ok(Json(json!({
                "shop_id": shop, "product_id": holder, "unit": unit, "moves": moves, "more": more
            })))
        })
        .await
}
