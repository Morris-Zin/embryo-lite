//! Works out what stock really cost once wrongly entered purchases are left out.
//!
//! A mistyped purchase spreads its wrong cost into later sales, returns and transfers,
//! in every shop the goods reached. Undoing it by guesswork leaves some shop with a
//! profit it never made. Instead, the product's whole history is played again without
//! any voided purchase, and only the difference to the books is posted.

use std::collections::{BTreeMap, HashMap, VecDeque};

use rusqlite::{Connection, OptionalExtension};

use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::products::{Source, record_move};

struct Move {
    id: i64,
    shop: i64,
    kind: String,
    ref_id: Option<i64>,
    qty: i64,
    value: i64,
    /// Bought free of charge, so it says nothing about what the goods cost.
    free: bool,
}

/// A quantity and what it cost in total.
type Cost = (i64, i64);

/// What one shop would hold if the voided purchases had never been entered.
#[derive(Default)]
pub struct Shop {
    qty: i64,
    value: i64,
    /// Cost received from other shops minus cost sent to them.
    transferred: i64,
    /// Units the shop could only have had from a voided purchase, not yet replaced.
    borrowed: i64,
    borrowed_at: Cost,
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
    /// Goods on the way, by transfer.
    on_the_way: HashMap<i64, Cost>,
    /// The latest goods that came in anywhere, free ones only if there are no others.
    last_in: Option<Cost>,
    last_in_known: bool,
}

impl History {
    fn settle(&mut self) -> ApiResult<()> {
        self.shops.values_mut().try_for_each(Shop::settle)
    }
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
    /// Goods whose cost was entered first replace whatever the shop had to borrow.
    fn put(&mut self, qty: i64, value: i64, entered: bool) {
        let repaid = if entered { self.borrowed.min(qty) } else { 0 };
        self.borrowed -= repaid;
        self.qty += qty - repaid;
        self.value += value - money::share(value, repaid, qty);
    }

    /// Takes goods out at average cost. Goods that only a voided purchase explains are
    /// borrowed at the best known cost, as if the right purchase had been there.
    fn take(&mut self, qty: i64, known: impl FnOnce() -> Cost) -> ApiResult<i64> {
        let missing = qty - self.qty;
        if missing > 0 {
            if self.borrowed == 0 {
                self.borrowed_at = known();
            }
            self.value += scale(self.borrowed_at, missing)?;
            self.qty += missing;
            self.borrowed += missing;
        }
        let cost = money::share(self.value, qty, self.qty);
        self.qty -= qty;
        self.value -= cost;
        Ok(cost)
    }

    /// Gives back what no purchase replaced, out of the goods the shop does hold.
    fn settle(&mut self) -> ApiResult<()> {
        if self.borrowed > self.qty {
            return Err(ApiError::internal("a shortage is never covered"));
        }
        if self.borrowed > 0 {
            self.value -= money::share(self.value, self.borrowed, self.qty);
            self.qty -= self.borrowed;
            self.borrowed = 0;
        }
        Ok(())
    }
}

impl Move {
    fn voucher(&self) -> ApiResult<i64> {
        self.ref_id
            .ok_or_else(|| ApiError::internal("a transfer has no voucher"))
    }

    /// True when the next movement takes in exactly what this one sent.
    fn hands_over_to(&self, next: &Self) -> bool {
        next.kind == self.kind && next.ref_id == self.ref_id && next.qty == -self.qty
    }

    /// Goods whose cost someone entered, rather than goods that moved or came back.
    fn states_a_cost(&self) -> bool {
        self.qty > 0 && matches!(self.kind.as_str(), "purchase" | "opening" | "count")
    }

    /// Whether goods that came in at `value` tell what the product costs.
    fn tells_cost(&self, value: i64) -> bool {
        value > 0 && !self.free
    }
}

/// The best known cost for goods that only a voided purchase explains: the next cost
/// entered in this shop, then in any shop, then the latest one before.
///
/// Only movements before `last_void` count, so an answer never changes later on.
fn best_known_cost(moves: &[Move], now: usize, last_void: i64) -> Option<Cost> {
    let shop = moves[now].shop;
    let known =
        |step: &&Move| step.states_a_cost() && step.tells_cost(step.value) && step.id < last_void;
    let later = || moves[now..].iter().filter(known);
    later()
        .find(|step| step.shop == shop)
        .or_else(|| later().next())
        .or_else(|| moves[..now].iter().rfind(known))
        .map(|step| (step.qty, step.value))
}

fn last_void(db: &Connection, product: i64) -> ApiResult<Option<i64>> {
    Ok(db
        .prepare_cached("SELECT MAX(id) FROM stock_moves WHERE product_id = ?1 AND kind = 'void'")?
        .query_row([product], |row| row.get(0))?)
}

/// What the latest goods that came in anywhere cost, ignoring voided purchases.
pub fn latest(db: &Connection, product: i64) -> ApiResult<Option<Cost>> {
    if last_void(db, product)?.is_some() {
        return Ok(replay(db, product)?.last_in);
    }
    // Nothing was ever voided, so the books are right as they are.
    let newest = |condition: &str| -> ApiResult<Option<Cost>> {
        let sql = format!(
            "SELECT m.qty, m.value_cents FROM stock_moves m
             WHERE m.product_id = ?1 AND m.qty > 0 {condition} ORDER BY m.id DESC LIMIT 1"
        );
        Ok(db
            .prepare_cached(&sql)?
            .query_row([product], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?)
    };
    let known = newest(&format!("AND m.value_cents > 0 AND NOT {FREE}"))?;
    match known {
        Some(known) => Ok(Some(known)),
        None => newest(""),
    }
}

/// True for a purchase that brought in only free goods of this product.
const FREE: &str = "(m.kind = 'purchase' AND NOT EXISTS (SELECT 1 FROM purchase_lines l
    WHERE l.purchase_id = m.ref_id AND COALESCE(l.stock_product_id, l.product_id) = m.product_id
      AND l.amount_cents > 0))";

/// Plays every movement of one product again, in every shop, without voided purchases.
pub fn replay(db: &Connection, product: i64) -> ApiResult<History> {
    let moves: Vec<Move> = db
        .prepare_cached(&format!(
            "SELECT m.id, m.shop_id, m.kind, m.ref_id, m.qty, m.value_cents, {FREE} FROM stock_moves m
             LEFT JOIN purchases p ON m.kind = 'purchase' AND p.id = m.ref_id
             WHERE m.product_id = ?1 AND COALESCE(p.voided, 0) = 0
               AND m.qty <> 0
               AND m.kind NOT IN ('void')
             ORDER BY m.id"
        ))?
        .query_map([product], |row| {
            Ok(Move {
                id: row.get(0)?,
                shop: row.get(1)?,
                kind: row.get(2)?,
                ref_id: row.get(3)?,
                qty: row.get(4)?,
                value: row.get(5)?,
                free: row.get(6)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let last_void = last_void(db, product)?.unwrap_or(0);
    // Voucher lines are saved in the same order as their movements.
    let mut sold: VecDeque<i64> = db
        .prepare_cached(
            "SELECT id FROM sale_lines WHERE COALESCE(stock_product_id, product_id) = ?1 AND sale_id IN
                 (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND kind = 'sale')
             ORDER BY id",
        )?
        .query_map([product], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    // Goods sold before their code was linked have their sale in another history.
    let mut given_back: VecDeque<(Option<i64>, bool)> = db
        .prepare_cached(
            "SELECT sale_line_id, EXISTS (SELECT 1 FROM sale_lines s WHERE s.id = sale_line_id
                        AND COALESCE(s.stock_product_id, s.product_id) <> ?1)
             FROM sale_return_lines WHERE COALESCE(stock_product_id, product_id) = ?1 AND return_id IN
                 (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND kind = 'return')
             ORDER BY id",
        )?
        .query_map([product], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let missing = || ApiError::internal("a stock movement has no voucher line");

    let mut history = History::default();
    // Every shop with a stock record counts, even if only voided goods ever reached it.
    let mut shops = db.prepare_cached("SELECT shop_id FROM stock WHERE product_id = ?1")?;
    for shop in shops.query_map([product], |row| row.get(0))? {
        history.shops.insert(shop?, Shop::default());
    }
    let mut settled = false;
    let mut handed_over = None;
    for (index, step) in moves.iter().enumerate() {
        if !settled && step.id > last_void {
            history.settle()?;
            settled = true;
        }
        let shop = history.shops.entry(step.shop).or_default();
        if step.qty < 0 {
            let known = || {
                // Without any entered cost, the booked one is all there is.
                best_known_cost(&moves, index, last_void).unwrap_or((-step.qty, -step.value))
            };
            let cost = shop.take(-step.qty, known)?;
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
                    // Extra goods the owner settled as also sent go straight from one shop
                    // to the other, past whatever is still on the way.
                    if moves
                        .get(index + 1)
                        .is_some_and(|next| step.hands_over_to(next))
                    {
                        handed_over = Some(cost);
                        continue;
                    }
                    let goods = history.on_the_way.entry(step.voucher()?).or_default();
                    goods.0 -= step.qty;
                    goods.1 += cost;
                }
                _ => {}
            }
            continue;
        }
        let value = match step.kind.as_str() {
            "transfer" => {
                let cost = if let Some(cost) = handed_over.take() {
                    cost
                } else {
                    let goods = history.on_the_way.entry(step.voucher()?).or_default();
                    if goods.0 < step.qty {
                        return Err(missing());
                    }
                    let cost = money::share(goods.1, step.qty, goods.0);
                    goods.0 -= step.qty;
                    goods.1 -= cost;
                    cost
                };
                shop.transferred += cost;
                cost
            }
            "return" => match given_back.pop_front().ok_or_else(missing)? {
                (Some(_), true) => step.value,
                (Some(id), false) => {
                    let line = history.lines.get_mut(&id).ok_or_else(missing)?;
                    let before = line.returned;
                    line.returned += step.qty;
                    money::share(line.cost, line.returned, line.qty)
                        - money::share(line.cost, before, line.qty)
                }
                (None, _) if shop.qty > 0 => scale((shop.qty, shop.value), step.qty)?,
                (None, _) => {
                    let known = history
                        .last_in
                        .or_else(|| best_known_cost(&moves, index, last_void));
                    known.map_or(Ok(step.value), |known| scale(known, step.qty))?
                }
            },
            _ => step.value,
        };
        shop.put(step.qty, value, step.states_a_cost());
        let known = step.tells_cost(value);
        if known || !history.last_in_known {
            history.last_in = Some((step.qty, value));
            history.last_in_known = known;
        }
    }
    if !settled {
        history.settle()?;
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
    for (transfer, (_, cost)) in &history.on_the_way {
        db.prepare_cached(
            "UPDATE transfer_lines SET left_cents = ?3
             WHERE transfer_id = ?1 AND product_id = ?2 AND left_cents <> ?3",
        )?
        .execute([*transfer, product, *cost])?;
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
        let on_the_way: Vec<(i64, i64, i64)> = db
            .prepare_cached(
                "SELECT transfer_id, left_qty, left_cents FROM transfer_lines
                 WHERE product_id = ?1 AND left_qty > 0",
            )?
            .query_map([product], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?;
        for (transfer, qty, value) in on_the_way {
            wrong += usize::from(history.on_the_way.get(&transfer) != Some(&(qty, value)));
        }
    }
    Ok(wrong)
}
