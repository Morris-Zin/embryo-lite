//! What moved the stock of one product, line by line, to find out why a count is off, and its
//! stock ledger: what there was at first, what came and went at which price, and what was left.

use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::params;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::links::Holder;
use crate::rights::Right;
use crate::sales::checked_date;

/// Lines in one answer.
const PAGE: usize = 50;
const LEDGER_PAGE: usize = 200;

/// The number of the voucher behind the movement `m`.
const NUMBER: &str = "CASE m.kind
    WHEN 'sale' THEN (SELECT number FROM sales WHERE id = m.ref_id)
    WHEN 'return' THEN (SELECT number FROM sale_returns WHERE id = m.ref_id)
    WHEN 'purchase' THEN (SELECT number FROM purchases WHERE id = m.ref_id)
    WHEN 'void' THEN (SELECT number FROM purchases WHERE id = m.ref_id)
    WHEN 'purchase_return' THEN (SELECT number FROM purchase_returns WHERE id = m.ref_id)
    WHEN 'transfer' THEN (SELECT number FROM transfers WHERE id = m.ref_id)
    WHEN 'count' THEN (SELECT number FROM transfers WHERE id = m.ref_id)
END";

/// `$4` lines before `$3`. The balance counts back from what the shop holds now, so only lines
/// newer than these are added up, never the whole history. Everything is one statement, so no
/// sale can come between the lines and what is held.
///
/// A line that only corrects a value moved no goods and is left out.
static MOVES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "
    SELECT m.id, m.business_date AS date, m.kind, m.ref_id,
           {NUMBER} AS number,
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
    ORDER BY m.id DESC"
    )
});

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
                db.query(&MOVES, params![holder, shop, before, page], object)?;
            let more = moves.len() > PAGE;
            moves.truncate(PAGE);
            let mut answer = json!({
                "shop_id": shop, "product_id": holder, "unit": unit, "more": more
            });
            answer["moves"] = Value::Array(moves);
            Ok(Json(answer))
        })
        .await
}

/// The goods that moved since the first day, of one shop or of all. Counts back from what is
/// held now, so older movements are never read.
const SINCE: &str = "
    SELECT * FROM stock_moves
    WHERE product_id = $1 AND ($2::BIGINT IS NULL OR shop_id = $2) AND business_date >= $3
      AND qty <> 0";

// Count the movements once. Look up only the matching sale lines by primary
// key so even a popular product does not cause a scan of all sales.
static SUMS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH kinds AS (
             SELECT kind, SUM(qty) AS change,
                    SUM(qty) FILTER (WHERE business_date > $4) AS later,
                    COALESCE(SUM(qty) FILTER (WHERE business_date <= $4 AND qty > 0), 0) AS came,
                    COALESCE(-SUM(qty) FILTER (WHERE business_date <= $4 AND qty < 0), 0) AS went,
                    SUM((SELECT amount_cents FROM sale_lines WHERE id = m.line_id))
                        FILTER (WHERE kind = 'sale' AND business_date <= $4) AS sold
             FROM ({SINCE}) m GROUP BY kind),
         held AS (SELECT COALESCE(SUM(qty), 0) AS qty FROM stock
                  WHERE product_id = $1 AND ($2::BIGINT IS NULL OR shop_id = $2))
         SELECT (h.qty - COALESCE(SUM(change), 0))::BIGINT AS opening_qty,
                (h.qty - COALESCE(SUM(later), 0))::BIGINT AS closing_qty,
                COALESCE(JSON_OBJECT_AGG(kind, JSON_BUILD_OBJECT('in_qty', came, 'out_qty', went))
                    FILTER (WHERE came > 0 OR went > 0), '{{}}') AS totals,
                COALESCE(SUM(sold), 0)::BIGINT AS sold_cents
         FROM held h LEFT JOIN kinds ON true GROUP BY h.qty"
    )
});

/// `$6` lines before the line `$5`, by day and time: a sale made while the server was away
/// arrives late, but belongs where the goods were sold. `$7` is the closing quantity.
/// Count backwards in display order. For the first page only the newest rows
/// affect the balances. Later pages also need the rows ahead of the cursor.
///
/// `goods` is what the voucher says about them, in the codes and units that were typed.
static LEDGER: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH newest AS (
             SELECT * FROM ({SINCE}) since WHERE business_date <= $4
             ORDER BY business_date DESC, created_at DESC, id DESC
             LIMIT CASE WHEN $5::BIGINT IS NULL THEN $6::BIGINT END),
         counted AS (
             SELECT *, ($7::BIGINT - COALESCE(SUM(qty) OVER (
                 ORDER BY business_date DESC, created_at DESC, id DESC
                 ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING), 0))::BIGINT AS balance
             FROM newest),
         page AS (
             SELECT * FROM counted
             WHERE $5::BIGINT IS NULL OR (business_date, created_at, id) <
                 (SELECT business_date, created_at, id FROM stock_moves WHERE id = $5)
             ORDER BY business_date DESC, created_at DESC, id DESC LIMIT $6)
         SELECT m.id, m.business_date AS date, m.created_at, m.shop_id, h.name AS shop, m.kind,
                m.ref_id, {NUMBER} AS number, u.username, m.qty, m.balance,
                m.value_cents AS cost_cents, o.name AS other_shop,
                CASE m.kind
                    WHEN 'sale' THEN (SELECT c.name FROM sales v
                        JOIN customers c ON c.id = v.customer_id WHERE v.id = m.ref_id)
                    WHEN 'return' THEN (SELECT c.name FROM sale_returns v
                        LEFT JOIN sales s ON s.id = v.sale_id
                        JOIN customers c ON c.id = COALESCE(v.customer_id, s.customer_id)
                        WHERE v.id = m.ref_id)
                    WHEN 'purchase_return' THEN (SELECT s.name FROM purchase_returns v
                        JOIN suppliers s ON s.id = v.supplier_id WHERE v.id = m.ref_id)
                    WHEN 'purchase' THEN (SELECT s.name FROM purchases v
                        JOIN suppliers s ON s.id = v.supplier_id WHERE v.id = m.ref_id)
                    WHEN 'void' THEN (SELECT s.name FROM purchases v
                        JOIN suppliers s ON s.id = v.supplier_id WHERE v.id = m.ref_id)
                END AS party,
                CASE WHEN m.kind <> 'count' OR m.adjustment_id IS NOT NULL THEN NULL
                     WHEN m.line_id IS NOT NULL THEN 'not_broken'
                     ELSE e.kind END AS cause,
                NULLIF(CASE
                    WHEN m.adjustment_id IS NOT NULL THEN
                        (SELECT note FROM stock_adjustments WHERE id = m.adjustment_id)
                    WHEN m.kind = 'sale' THEN (SELECT remark FROM sales WHERE id = m.ref_id)
                    WHEN m.kind = 'purchase' THEN (SELECT remark FROM purchases WHERE id = m.ref_id)
                    WHEN m.kind = 'void' THEN
                        (SELECT reason FROM voids WHERE kind = 'purchase' AND ref_id = m.ref_id)
                    WHEN m.kind = 'purchase_return' AND m.qty > 0 THEN
                        (SELECT reason FROM voids WHERE kind = 'purchase_return' AND ref_id = m.ref_id)
                    WHEN m.kind = 'purchase_return' THEN
                        (SELECT remark FROM purchase_returns WHERE id = m.ref_id)
                    WHEN m.kind = 'count' AND m.line_id IS NOT NULL THEN
                        (SELECT note FROM broken_checks WHERE id = m.line_id)
                    WHEN m.kind = 'count' THEN e.note
                END, '') AS note,
                COALESCE(g.goods, '[]') AS goods
         FROM page m
         JOIN shops h ON h.id = m.shop_id
         JOIN users u ON u.id = m.user_id
         LEFT JOIN transfers t ON m.kind = 'transfer' AND t.id = m.ref_id
         LEFT JOIN shops o ON o.id = CASE t.shop_id WHEN m.shop_id THEN t.to_shop_id ELSE t.shop_id END
         LEFT JOIN LATERAL (
             SELECT kind, note FROM transfer_events
             WHERE m.kind = 'count' AND transfer_id = m.ref_id AND product_id = m.product_id
               AND kind = ANY (CASE WHEN m.qty > 0 THEN ARRAY['found']
                                    ELSE ARRAY['lost_by_sender', 'lost_by_receiver'] END)
               AND qty = ABS(m.qty) AND created_at >= m.created_at
             ORDER BY id LIMIT 1) e ON true
         LEFT JOIN LATERAL (
             SELECT JSON_AGG(JSON_BUILD_OBJECT('code', p.code, 'qty', x.qty,
                        'unit', CASE WHEN x.boxed THEN p.purchase_unit ELSE p.sale_unit END,
                        'unit_price_cents', x.price, 'amount_cents', x.amount, 'foc', x.foc)
                    ORDER BY x.id) AS goods
             FROM (
                 SELECT s.id, s.product_id, s.qty, false AS boxed, s.unit_price_cents AS price,
                        s.amount_cents AS amount, s.foc
                 FROM sale_lines s WHERE m.kind = 'sale' AND s.id = m.line_id
                 UNION ALL
                 SELECT r.id, r.product_id, r.qty, false, NULL, r.amount_cents, false
                 FROM sale_return_lines r WHERE m.kind = 'return' AND r.id = m.line_id
                 UNION ALL
                 SELECT b.id, b.product_id, b.purchase_qty, true, b.unit_price_cents,
                        b.amount_cents, b.foc
                 FROM purchase_lines b WHERE m.kind IN ('purchase', 'void')
                   AND b.purchase_id = m.ref_id
                   AND COALESCE(b.stock_product_id, b.product_id) = m.product_id
                 UNION ALL
                 SELECT k.id, k.product_id, k.qty,
                        NOT k.in_sale_units, k.unit_price_cents, k.amount_cents, false
                 FROM purchase_return_lines k WHERE m.kind = 'purchase_return' AND k.id = m.line_id
                 UNION ALL
                 SELECT a.id, a.product_id, ABS(a.qty_change), false, a.unit_cost_cents, NULL, false
                 FROM stock_adjustments a WHERE a.id = m.adjustment_id
             ) x
             JOIN products p ON p.id = x.product_id) g ON true
         ORDER BY m.business_date DESC, m.created_at DESC, m.id DESC"
    )
});

#[derive(Deserialize)]
pub struct Days {
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
    before_id: Option<i64>,
}

/// What the shop paid, and to whom, for those who may not see costs.
fn hide_costs(line: &mut Value) {
    line["cost_cents"] = Value::Null;
    let kind = line["kind"].as_str().unwrap_or_default();
    if matches!(kind, "sale" | "return") {
        return;
    }
    if kind.starts_with("purchase") || kind == "void" {
        line["party"] = Value::Null;
        line["note"] = Value::Null;
    }
    for goods in line["goods"].as_array_mut().into_iter().flatten() {
        goods["unit_price_cents"] = Value::Null;
        goods["amount_cents"] = Value::Null;
    }
}

/// Who moved goods between shops or decided about them, and why. Staff do not learn it from the
/// transfer either.
fn hide_deciders(line: &mut Value) {
    if line["kind"] == "transfer" || !line["cause"].is_null() {
        line["username"] = Value::Null;
        line["note"] = Value::Null;
    }
}

/// The owner sees every shop, others only the one they signed in to.
pub async fn ledger(
    State(app): State<App>,
    session: Session,
    Path(product): Path<i64>,
    Query(days): Query<Days>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeLedger)?;
    let shop = match session.is_owner() {
        true => days.shop_id,
        false => Some(session.readable_shop(days.shop_id)?),
    };
    let to = checked_date(days.to.as_deref(), clock::text(clock::today()))?;
    let from = checked_date(days.from.as_deref(), format!("{}-01", &to[..7]))?;
    if from > to {
        return Err(ApiError::invalid("invalid_date"));
    }
    app.db
        .read(move |db| {
            let holder = Holder::found(db, product)?.id;
            let (code, name, unit): (String, String, String) = db.query_one(
                "SELECT code, name, sale_unit FROM products WHERE id = $1",
                [holder],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            let mut answer = db.query_one(&SUMS, params![holder, shop, from, to], object)?;
            let closing = answer["closing_qty"].as_i64();
            let page = LEDGER_PAGE as i64 + 1;
            let mut moves: Vec<Value> = db.query(
                &LEDGER,
                params![holder, shop, from, to, days.before_id, page, closing],
                object,
            )?;
            answer["more"] = json!(moves.len() > LEDGER_PAGE);
            moves.truncate(LEDGER_PAGE);
            if !session.may(Right::SeeCosts) {
                moves.iter_mut().for_each(hide_costs);
            }
            if !session.is_owner() {
                moves.iter_mut().for_each(hide_deciders);
            }
            for (name, value) in [
                ("product_id", json!(holder)),
                ("code", json!(code)),
                ("name", json!(name)),
                ("unit", json!(unit)),
                ("shop_id", json!(shop)),
                ("from", json!(from)),
                ("to", json!(to)),
                ("moves", Value::Array(moves)),
            ] {
                answer[name] = value;
            }
            Ok(Json(answer))
        })
        .await
}
