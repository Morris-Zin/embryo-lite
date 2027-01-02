//! What moved the stock of one product, line by line, to find out why a count is off, and its
//! stock ledger: what there was at first, what came and went at which price, and what was left.

use std::collections::HashMap;
use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::{Db, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::links::{Holder, codes};
use crate::products::numbers;
use crate::rights::Right;
use crate::sales::checked_date;

/// Lines in one answer.
const PAGE: usize = 50;
const LEDGER_PAGE: usize = 200;
/// Products in one answer.
const MANY_AT_ONCE: usize = 100;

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

/// Movements are added up in blocks, see `move_blocks` in `schema.sql`. These many more than that
/// are worth a new block.
const LOOSE: i64 = 1000;

/// The movements of the product `of` from `$3` on, of one shop or of all, in the blocks that
/// `ranges` names.
fn single(of: &str) -> String {
    format!(
        "
    ranges r CROSS JOIN LATERAL (
        SELECT * FROM stock_moves
        WHERE product_id = {of} AND id BETWEEN r.first_move AND r.last_move
          AND business_date >= $3 AND ($2::BIGINT IS NULL OR shop_id = $2) AND qty <> 0
        OFFSET 0) m"
    )
}

/// Those that are in no block yet.
fn latest(of: &str) -> String {
    format!(
        "
    SELECT COALESCE(MAX(last_move), 0) + 1, 9223372036854775807 FROM move_blocks
    WHERE product_id = {of}"
    )
}

/// Counts back from what is held now, so nothing from before the first day is read. Whole blocks
/// count as they are. Single movements are read only where a block goes on before the first day
/// or after the last one.
///
/// `of` is the product and `sold` what a single sale came to, or nothing if nobody asks: that is
/// one more look for each of them.
fn sums(of: &str, sold: &str) -> String {
    let (single, latest) = (single(of), latest(of));
    format!(
        "WITH blocks AS (
             SELECT *, from_date >= $3 AND (to_date <= $4 OR from_date > $4) AS whole
             FROM move_blocks WHERE product_id = {of} AND to_date >= $3),
         ranges AS (
             SELECT DISTINCT first_move, last_move FROM blocks WHERE NOT whole
             UNION ALL {latest}),
         parts AS (
             SELECT kind, GREATEST(qty, 0) AS came, GREATEST(-qty, 0) AS went,
                    business_date > $4 AS later,
                    {sold} AS sold
             FROM {single}
             UNION ALL
             SELECT kind, in_qty, out_qty, from_date > $4, sold_cents
             FROM blocks WHERE whole AND ($2::BIGINT IS NULL OR shop_id = $2)),
         kinds AS (
             SELECT kind, SUM(came - went) AS change,
                    SUM(came - went) FILTER (WHERE later) AS later,
                    COALESCE(SUM(came) FILTER (WHERE NOT later), 0) AS came,
                    COALESCE(SUM(went) FILTER (WHERE NOT later), 0) AS went,
                    SUM(sold) FILTER (WHERE NOT later) AS sold
             FROM parts GROUP BY kind),
         held AS (SELECT COALESCE(SUM(qty), 0) AS qty FROM stock
                  WHERE product_id = {of} AND ($2::BIGINT IS NULL OR shop_id = $2))
         SELECT (h.qty - COALESCE(SUM(change), 0))::BIGINT AS opening_qty,
                (h.qty - COALESCE(SUM(later), 0))::BIGINT AS closing_qty,
                COALESCE(JSON_OBJECT_AGG(kind, JSON_BUILD_OBJECT('in_qty', came, 'out_qty', went))
                    FILTER (WHERE came > 0 OR went > 0), '{{}}') AS totals,
                COALESCE(SUM(sold), 0)::BIGINT AS sold_cents
         FROM held h LEFT JOIN kinds ON true GROUP BY h.qty"
    )
}

static SUMS: LazyLock<String> = LazyLock::new(|| {
    sums(
        "$1",
        "CASE WHEN kind = 'sale' AND business_date <= $4
              THEN (SELECT amount_cents FROM sale_lines WHERE id = m.line_id) END",
    )
});

/// The same for the products `$1`, and whether so many movements are in no block that it is time
/// for a new one.
static MANY: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT g.id AS product_id, p.sale_unit AS unit, s.opening_qty, s.closing_qty, s.totals,
                (SELECT COUNT(*) FROM (
                     SELECT FROM stock_moves m JOIN ({}) l(first, last) ON m.id >= l.first
                     WHERE m.product_id = g.id LIMIT {LOOSE}) m) = {LOOSE} AS behind
         FROM UNNEST($1::BIGINT[]) g(id) JOIN products p ON p.id = g.id
         CROSS JOIN LATERAL ({}) s",
        latest("g.id"),
        sums("g.id", "NULL::BIGINT"),
    )
});

/// `$6` lines before the line `$5`, by day and time: a sale made while the server was away
/// arrives late, but belongs where the goods were sold. `$7` is the closing quantity, from which
/// the balances count back.
///
/// `bottom` is a day with so many lines after it that the page cannot reach further back, going
/// by the blocks that end before the page begins. Only blocks from that day on are read, and of
/// those between the page and the last day, all that are whole are counted without reading.
///
/// `goods` is what the voucher says about them, in the codes and units that were typed.
static LEDGER: LazyLock<String> = LazyLock::new(|| {
    let (single, latest) = (single("$1"), latest("$1"));
    format!(
        "WITH start AS (SELECT business_date, created_at, id FROM stock_moves WHERE id = $5),
         blocks AS (
             SELECT b.*, COALESCE(b.from_date > s.business_date AND b.to_date <= $4, false) AS ahead,
                    b.from_date >= $3 AND b.to_date <= $4
                        AND ($5::BIGINT IS NULL OR b.to_date < s.business_date) AS below
             FROM (SELECT first_move, last_move, from_date, to_date,
                          COALESCE(SUM(moves) FILTER (WHERE $2::BIGINT IS NULL OR shop_id = $2), 0)
                              AS moves,
                          COALESCE(SUM(in_qty - out_qty)
                              FILTER (WHERE $2::BIGINT IS NULL OR shop_id = $2), 0) AS change
                   FROM move_blocks WHERE product_id = $1 AND to_date >= $3 AND from_date <= $4
                   GROUP BY first_move, last_move, from_date, to_date) b
             LEFT JOIN start s ON true),
         bottom AS (
             SELECT COALESCE(MAX(from_date), $3) AS day
             FROM (SELECT from_date, SUM(moves) OVER (ORDER BY from_date DESC, last_move DESC) AS lines
                   FROM blocks WHERE below) b
             WHERE lines >= $6::BIGINT),
         ranges AS (
             SELECT first_move, last_move FROM blocks
             WHERE NOT ahead AND to_date >= (SELECT day FROM bottom)
             UNION ALL {latest}),
         counted AS (
             SELECT m.*, ($7::BIGINT
                 - (SELECT COALESCE(SUM(change), 0) FROM blocks WHERE ahead)
                 - COALESCE(SUM(qty) OVER (
                       ORDER BY business_date DESC, created_at DESC, id DESC
                       ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING), 0))::BIGINT AS balance
             FROM {single} WHERE business_date <= $4),
         page AS (
             SELECT * FROM counted
             WHERE $5::BIGINT IS NULL OR (business_date, created_at, id) <
                 (SELECT business_date, created_at, id FROM start)
             ORDER BY business_date DESC, created_at DESC, id DESC LIMIT $6::BIGINT)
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

impl Days {
    /// The shop, or `None` for all, the first day and the last one. The owner sees every shop,
    /// others only the one they signed in to.
    fn checked(&self, session: &Session) -> ApiResult<(Option<i64>, String, String)> {
        session.require(Right::SeeLedger)?;
        let shop = match session.is_owner() {
            true => self.shop_id,
            false => Some(session.readable_shop(self.shop_id)?),
        };
        let to = checked_date(self.to.as_deref(), clock::text(clock::today()))?;
        let from = checked_date(self.from.as_deref(), format!("{}-01", &to[..7]))?;
        if from > to {
            return Err(ApiError::invalid("invalid_date"));
        }
        Ok((shop, from, to))
    }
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

pub async fn ledger(
    State(app): State<App>,
    session: Session,
    Path(product): Path<i64>,
    Query(days): Query<Days>,
) -> ApiResult<Json<Value>> {
    let (shop, from, to) = days.checked(&session)?;
    let (answer, behind) = app
        .db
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
            let loose: i64 = db.query_one(
                &format!(
                    "SELECT COUNT(*) FROM (SELECT 1 FROM stock_moves m JOIN ({}) l(first, last)
                         ON m.id >= l.first WHERE m.product_id = $1 LIMIT {LOOSE}) m",
                    latest("$1")
                ),
                [holder],
                |row| row.get(0),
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
            Ok((answer, if loose == LOOSE { vec![holder] } else { vec![] }))
        })
        .await?;
    add_up(&app, behind);
    Ok(Json(answer))
}

/// How much of each of the products `$1` came with a purchase and left again because that was
/// undone, or went back to the supplier and came again because that was undone, both in these
/// days. Only the vouchers tell, because an older one can be undone in them too.
const UNDONE: &str = "
    SELECT u.product_id, SUM(ABS(u.qty))::BIGINT
    FROM (SELECT *, 'purchase' AS undid FROM stock_moves
          WHERE kind = 'void' AND product_id = ANY($1)
          UNION ALL
          SELECT m.*, 'purchase_return' FROM voids v
          JOIN stock_moves m ON m.kind = v.kind AND m.ref_id = v.ref_id
          WHERE v.kind = 'purchase_return' AND m.product_id = ANY($1) AND m.qty > 0) u
    WHERE u.business_date BETWEEN $3 AND $4 AND ($2::BIGINT IS NULL OR u.shop_id = $2)
      AND EXISTS (SELECT 1 FROM stock_moves m
                  WHERE m.kind = u.undid AND m.ref_id = u.ref_id AND m.product_id = u.product_id
                    AND m.shop_id = u.shop_id AND m.business_date BETWEEN $3 AND $4
                    AND SIGN(m.qty) = -SIGN(u.qty))
    GROUP BY u.product_id";

/// Everything that came, or that went.
fn all_kinds(totals: &Value, way: &str) -> i64 {
    let kinds = totals.as_object().into_iter().flatten();
    kinds.filter_map(|(_, kind)| kind[way].as_i64()).sum()
}

#[derive(Deserialize)]
pub struct Many {
    ids: String,
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
}

/// The head of the ledger of many products at once.
pub async fn ledgers(
    State(app): State<App>,
    session: Session,
    Query(many): Query<Many>,
) -> ApiResult<Json<Value>> {
    let days = Days {
        shop_id: many.shop_id,
        from: many.from,
        to: many.to,
        before_id: None,
    };
    let (shop, from, to) = days.checked(&session)?;
    let wanted = numbers(&many.ids, MANY_AT_ONCE)?;
    let (answer, behind) = app
        .db
        .list(move |db| {
            let codes = codes(db, &wanted)?;
            let mut holders: Vec<i64> = codes.values().map(|code| code.holder.id).collect();
            holders.sort_unstable();
            holders.dedup();
            let found: Vec<Value> = db.query(&MANY, params![holders, shop, from, to], object)?;
            let undoes = |head: &Value| {
                let totals = &head["totals"];
                !totals["void"].is_null() || totals["purchase_return"]["in_qty"].as_i64() > Some(0)
            };
            let undone: Vec<(i64, i64)> = match found.iter().any(undoes) {
                true => db.query(UNDONE, params![holders, shop, from, to], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?,
                false => vec![],
            };
            let undone: HashMap<i64, i64> = undone.into_iter().collect();
            let mut behind = Vec::new();
            let mut heads = HashMap::new();
            for mut head in found {
                let holder = head["product_id"].as_i64().unwrap_or_default();
                let undone = undone.get(&holder).copied().unwrap_or(0);
                for way in ["in_qty", "out_qty"] {
                    head[way] = json!(all_kinds(&head["totals"], way) - undone);
                }
                let fields = head.as_object_mut();
                if fields.and_then(|fields| fields.remove("behind")) == Some(json!(true)) {
                    behind.push(holder);
                }
                heads.insert(holder, head);
            }
            let products: Vec<Value> = (wanted.iter())
                .filter_map(|id| {
                    let mut head = heads.get(&codes.get(id)?.holder.id)?.clone();
                    head["id"] = json!(id);
                    Some(head)
                })
                .collect();
            let answer = json!({ "shop_id": shop, "from": from, "to": to, "products": products });
            Ok((answer, behind))
        })
        .await?;
    add_up(&app, behind);
    Ok(Json(answer))
}

/// Lets the movements of these products that are in no block be added up. Nobody waits for it. If
/// it fails, or others are being added up already, the next one who asks starts it again: each
/// that waits for a product keeps a connection that a till may need.
fn add_up(app: &App, products: Vec<i64>) {
    if products.is_empty() {
        return;
    }
    let Ok(turn) = app.adding_up.clone().try_acquire_owned() else {
        return;
    };
    let db = app.db.clone();
    tokio::spawn(async move {
        let _turn = turn;
        for product in products {
            make_blocks(&db, product).await?;
        }
        Ok::<_, ApiError>(())
    });
}

/// Makes blocks of the movements that are in none, a few at a time, because the product cannot
/// be sold meanwhile.
async fn make_blocks(db: &Db, product: i64) -> ApiResult<()> {
    while db
        .write(move |db| {
            lock::keep_links(db)?;
            lock::stock(db, [product])?;
            Ok(db.query_one("SELECT add_up_moves($1, 4)", [product], |row| row.get(0))?)
        })
        .await?
    {}
    Ok(())
}
