//! Works out what stock really cost once wrongly entered purchases are left out.
//!
//! A mistyped purchase spreads its wrong cost into later sales, returns and transfers,
//! in every shop the goods reached. Undoing it by guesswork leaves some shop with a
//! profit it never made. Instead, the product's whole history is played again without
//! any voided purchase, and only the difference to the books is posted.

use std::collections::{BTreeMap, HashMap, VecDeque};

use rusqlite::Connection;

use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::products::{Source, record_move};

struct Move {
    shop: i64,
    kind: String,
    qty: i64,
    value: i64,
}

/// A quantity and what it cost in total.
type Cost = (i64, i64);

/// What one shop would hold if the voided purchases had never been entered.
#[derive(Default)]
pub struct Shop {
    /// Below zero while goods from a voided purchase are sold before the right one is entered.
    qty: i64,
    value: i64,
    /// Cost received from other shops minus cost sent to them.
    transferred: i64,
    /// Cost used while the shop is short.
    estimate: Option<Cost>,
}

#[derive(Default)]
struct SaleLine {
    qty: i64,
    cost: i64,
    returned: i64,
}

#[derive(Default)]
pub struct History {
    pub shops: BTreeMap<i64, Shop>,
    lines: HashMap<i64, SaleLine>,
    /// The latest goods that came in anywhere.
    pub last_in: Option<Cost>,
}

/// The cost of `part` units at the average of a known cost, rounded down.
pub fn scale((qty, value): Cost, part: i64) -> ApiResult<i64> {
    let cost = i128::from(value) * i128::from(part) / i128::from(qty);
    i64::try_from(cost)
        .ok()
        .filter(|cost| *cost <= money::MAX_STOCK_CENTS)
        .ok_or_else(|| ApiError::invalid("invalid_amount"))
}

impl Shop {
    fn put(&mut self, qty: i64, value: i64) {
        // Goods that were sold before they were entered take their share first.
        let owed = (-self.qty).clamp(0, qty);
        self.qty += qty;
        self.value += value - money::share(value, owed, qty);
        if self.qty >= 0 {
            self.estimate = None;
        }
    }

    /// Takes goods out at average cost. `later` is this move and everything after it.
    fn take(&mut self, shop: i64, qty: i64, later: &[Move]) -> ApiResult<i64> {
        let from_stock = qty.min(self.qty.max(0));
        let mut cost = 0;
        if from_stock > 0 {
            cost = money::share(self.value, from_stock, self.qty);
            self.value -= cost;
        }
        if qty > from_stock {
            let estimate = match self.estimate {
                Some(estimate) => estimate,
                None => cost_of_what_covers(shop, self.qty, later)?,
            };
            self.estimate = Some(estimate);
            cost += scale(estimate, qty - from_stock)?;
        }
        self.qty -= qty;
        Ok(cost)
    }
}

/// Finds the goods that end a shortage. A purchase, opening stock or count states a real
/// cost, so it is preferred over goods that only moved or came back.
fn cost_of_what_covers(shop: i64, mut held: i64, later: &[Move]) -> ApiResult<Cost> {
    let mut found = None;
    for step in later.iter().filter(|step| step.shop == shop) {
        held += step.qty;
        if step.qty > 0 {
            if matches!(step.kind.as_str(), "purchase" | "opening" | "count") {
                return Ok((step.qty, step.value));
            }
            found = found.or(Some((step.qty, step.value)));
        }
        if held >= 0 {
            break;
        }
    }
    found.ok_or_else(|| ApiError::internal("a shortage is never covered"))
}

/// Plays every movement of one product again, in every shop, without voided purchases.
pub fn replay(db: &Connection, product: i64) -> ApiResult<History> {
    let moves: Vec<Move> = db
        .prepare_cached(
            "SELECT m.shop_id, m.kind, m.qty, m.value_cents FROM stock_moves m
             LEFT JOIN purchases p ON m.kind = 'purchase' AND p.id = m.ref_id
             WHERE m.product_id = ?1 AND COALESCE(p.voided, 0) = 0
               AND m.qty <> 0
               AND m.kind NOT IN ('void')
             ORDER BY m.id",
        )?
        .query_map([product], |row| {
            Ok(Move {
                shop: row.get(0)?,
                kind: row.get(1)?,
                qty: row.get(2)?,
                value: row.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    // Voucher lines are saved in the same order as their movements.
    let mut sold: VecDeque<i64> = db
        .prepare_cached(
            "SELECT id FROM sale_lines WHERE product_id = ?1 AND sale_id IN
                 (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND kind = 'sale')
             ORDER BY id",
        )?
        .query_map([product], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut given_back: VecDeque<Option<i64>> = db
        .prepare_cached(
            "SELECT sale_line_id FROM sale_return_lines WHERE product_id = ?1 AND return_id IN
                 (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND kind = 'return')
             ORDER BY id",
        )?
        .query_map([product], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let missing = || ApiError::internal("a stock movement has no voucher line");

    let mut history = History::default();
    // Every shop with a stock record counts, even if only voided goods ever reached it.
    let mut shops = db.prepare_cached("SELECT shop_id FROM stock WHERE product_id = ?1")?;
    for shop in shops.query_map([product], |row| row.get(0))? {
        history.shops.insert(shop?, Shop::default());
    }
    let mut on_the_way = 0;
    for (index, step) in moves.iter().enumerate() {
        let shop = history.shops.entry(step.shop).or_default();
        if step.qty < 0 {
            let cost = shop.take(step.shop, -step.qty, &moves[index..])?;
            match step.kind.as_str() {
                "sale" => {
                    let line = SaleLine {
                        qty: -step.qty,
                        cost,
                        returned: 0,
                    };
                    history
                        .lines
                        .insert(sold.pop_front().ok_or_else(missing)?, line);
                }
                "transfer" => {
                    shop.transferred -= cost;
                    on_the_way = cost;
                }
                _ => {}
            }
            continue;
        }
        let value = match step.kind.as_str() {
            "transfer" => {
                shop.transferred += on_the_way;
                on_the_way
            }
            "return" => match given_back.pop_front().ok_or_else(missing)? {
                Some(id) => {
                    let line = history.lines.get_mut(&id).ok_or_else(missing)?;
                    let before = line.returned;
                    line.returned += step.qty;
                    money::share(line.cost, line.returned, line.qty)
                        - money::share(line.cost, before, line.qty)
                }
                None if shop.qty > 0 => scale((shop.qty, shop.value), step.qty)?,
                None => match history.last_in {
                    Some(last) => scale(last, step.qty)?,
                    None => step.value,
                },
            },
            _ => step.value,
        };
        shop.put(step.qty, value);
        history.last_in = Some((step.qty, value));
    }
    Ok(history)
}

/// Brings the books in line with the replayed history after a purchase was voided.
/// The profit difference lands in the shop that sold the goods.
pub fn correct(db: &Connection, source: Source, product: i64) -> ApiResult<()> {
    let history = replay(db, product)?;
    for (&shop, right) in &history.shops {
        let (held, booked, transferred): (i64, i64, i64) = db
            .prepare_cached(
                "SELECT SUM(qty), SUM(value_cents),
                        SUM(value_cents) FILTER (WHERE kind IN ('transfer', 'transfer_correction'))
                 FROM stock_moves WHERE product_id = ?1 AND shop_id = ?2",
            )?
            .query_row([product, shop], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                ))
            })?;
        if held != right.qty {
            return Err(ApiError::internal("replayed stock does not match"));
        }
        let on_transfers = right.transferred - transferred;
        for (kind, value) in [
            ("transfer_correction", on_transfers),
            ("correction", right.value - booked - on_transfers),
        ] {
            if value != 0 {
                record_move(
                    db,
                    Source {
                        shop,
                        kind,
                        ..source
                    },
                    product,
                    0,
                    value,
                )?;
            }
        }
        db.prepare_cached(
            "UPDATE stock SET qty = ?3, value_cents = ?4 WHERE shop_id = ?1 AND product_id = ?2",
        )?
        .execute([shop, product, right.qty, right.value])?;
    }
    // Goods returned from now on come back at their right cost.
    for (id, line) in &history.lines {
        db.prepare_cached(
            "UPDATE sale_lines SET right_cost_cents = ?2
             WHERE id = ?1 AND COALESCE(right_cost_cents, cost_cents) <> ?2",
        )?
        .execute([*id, line.cost])?;
    }
    Ok(())
}

/// How many shop and product pairs hold a different value than their history gives.
pub fn disagreements(db: &Connection) -> ApiResult<usize> {
    let products: Vec<i64> = db
        .prepare("SELECT DISTINCT product_id FROM stock_moves")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut wrong = 0;
    for product in products {
        let Ok(history) = replay(db, product) else {
            wrong += 1;
            continue;
        };
        for (&shop, right) in &history.shops {
            let same = db
                .prepare_cached(
                    "SELECT 1 FROM stock WHERE shop_id = ?1 AND product_id = ?2
                       AND qty = ?3 AND value_cents = ?4",
                )?
                .exists([shop, product, right.qty, right.value])?;
            wrong += usize::from(!same);
        }
    }
    Ok(wrong)
}
