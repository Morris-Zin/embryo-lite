//! Works out what stock really cost once wrongly entered purchases are left out.
//!
//! A mistyped purchase spreads its wrong cost into later sales, returns and transfers,
//! in every shop the goods reached. Undoing it by guesswork leaves some shop with a
//! profit it never made. Instead, the product's whole history is played again without
//! any voided purchase, and only the difference to the books is posted.
//!
//! Stock can go below zero, when goods are sold that nobody entered yet. They leave at the
//! latest known cost. When goods come in, the ones already sold take their real cost and the
//! difference is posted that day. Posting and playing again both use `Held` for this.

use std::collections::{BTreeMap, HashMap, VecDeque};

use rusqlite::{Connection, OptionalExtension, params};

use crate::auth::Session;
use crate::clock;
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
pub type Cost = (i64, i64);

/// What a shop holds of one product. Below zero, `value` is what the goods it sold too many
/// of were taken to cost, as a negative amount.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Held {
    pub qty: i64,
    pub value: i64,
}

impl Held {
    /// Takes goods out at average cost, and those that are not there at the latest known
    /// cost, or at 0 if there is none. Returns what they cost.
    pub fn take(&mut self, qty: i64, known: impl FnOnce() -> Option<Cost>) -> ApiResult<i64> {
        let there = self.qty.clamp(0, qty);
        let mut cost = match there {
            0 => 0,
            _ => money::share(self.value, there, self.qty),
        };
        if there < qty
            && let Some(known) = known()
        {
            cost += scale(known, qty - there)?;
        }
        self.qty -= qty;
        self.value -= cost;
        if self.value < -money::MAX_STOCK_CENTS {
            return Err(ApiError::invalid("invalid_amount"));
        }
        Ok(cost)
    }

    /// Adds goods. Returns the change in value because goods sold before they came in were
    /// taken to cost more, or less, than they did.
    pub fn put(&mut self, qty: i64, value: i64) -> i64 {
        let owed = (-self.qty).clamp(0, qty);
        let difference = match owed {
            0 => 0,
            _ => money::share(-self.value, owed, -self.qty) - money::share(value, owed, qty),
        };
        self.qty += qty;
        self.value += value + difference;
        difference
    }
}

/// What one shop would hold if the voided purchases had never been entered.
#[derive(Default)]
pub struct Shop {
    held: Held,
    /// Cost received from other shops minus cost sent to them.
    transferred: i64,
}

#[derive(Default)]
struct SaleLine {
    qty: i64,
    cost: i64,
    /// The cost in the books.
    booked: i64,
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
    /// What goods that are not there are taken to cost.
    ///
    /// Before the last void nothing may have come in yet but the voided goods. The first cost
    /// entered is then the best there is, or else the booked one. Movements after that void
    /// do not count, so an answer never changes later on.
    fn known_cost(&self, step: &Move, first: Option<Cost>, last_void: i64) -> Option<Cost> {
        if self.last_in_known || step.id > last_void {
            return self.last_in;
        }
        let booked = || (step.qty.abs(), step.value.abs());
        first.or(self.last_in).or_else(|| Some(booked()))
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

fn last_void(db: &Connection, product: i64) -> ApiResult<Option<i64>> {
    Ok(db
        .prepare_cached("SELECT MAX(id) FROM stock_moves WHERE product_id = ?1 AND kind = 'void'")?
        .query_row([product], |row| row.get(0))?)
}

/// What the latest goods that came in anywhere cost, ignoring voided purchases.
pub fn latest(db: &Connection, product: i64) -> ApiResult<Option<Cost>> {
    Ok(db
        .prepare_cached("SELECT qty, value_cents FROM known_costs WHERE product_id = ?1")?
        .query_row([product], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?)
}

/// Remembers what goods that came in cost. Free ones only count while nothing better is known.
pub fn learn(db: &Connection, product: i64, (qty, value): Cost, certain: bool) -> ApiResult<()> {
    db.prepare_cached(
        "INSERT INTO known_costs (product_id, qty, value_cents, certain) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT DO UPDATE SET qty = excluded.qty, value_cents = excluded.value_cents,
                                   certain = excluded.certain
             WHERE excluded.certain OR NOT certain",
    )?
    .execute(params![product, qty, value, certain && value > 0])?;
    Ok(())
}

/// Finds the latest cost in the books of a product without voided purchases.
fn learn_from_books(db: &Connection, product: i64) -> ApiResult<()> {
    for (certain, condition) in [
        (true, format!("AND m.value_cents > 0 AND NOT {FREE}")),
        (false, String::new()),
    ] {
        let newest: Option<Cost> = db
            .prepare_cached(&format!(
                "SELECT m.qty, m.value_cents FROM stock_moves m
                 WHERE m.product_id = ?1 AND m.qty > 0 {condition} ORDER BY m.id DESC LIMIT 1"
            ))?
            .query_row([product], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let Some(newest) = newest {
            return learn(db, product, newest, certain);
        }
    }
    Ok(())
}

/// Brings a database from before version 7 in line with today's rules.
pub fn rebuild(db: &Connection) -> ApiResult<()> {
    let products: Vec<i64> = db
        .prepare("SELECT DISTINCT product_id FROM stock_moves")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let date = clock::text(clock::today());
    for product in products {
        if last_void(db, product)?.is_none() {
            learn_from_books(db, product)?;
            continue;
        }
        let source = Source {
            shop: 0,
            user: Session::owner(db)?.user_id,
            date: &date,
            kind: "correction",
            ref_id: None,
        };
        correct(db, source, product)?;
    }
    Ok(())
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
    let first = moves
        .iter()
        .take_while(|step| step.id < last_void)
        .find(|step| step.states_a_cost() && step.tells_cost(step.value))
        .map(|step| (step.qty, step.value));
    // Voucher lines are saved in the same order as their movements.
    let mut sold: VecDeque<(i64, i64)> = db
        .prepare_cached(
            "SELECT id, COALESCE(right_cost_cents, cost_cents) FROM sale_lines WHERE COALESCE(stock_product_id, product_id) = ?1 AND sale_id IN
                 (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND kind = 'sale')
             ORDER BY id",
        )?
        .query_map([product], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    // Goods sold before their code was linked have their sale in another history.
    let mut given_back: VecDeque<(Option<i64>, bool, i64)> = db
        .prepare_cached(
            "SELECT r.sale_line_id, COALESCE(s.stock_product_id, s.product_id) IS NOT ?1,
                    s.units * (SELECT COALESCE(SUM(e.qty), 0) FROM sale_return_lines e
                               WHERE e.sale_line_id = r.sale_line_id AND e.id < r.id)
             FROM sale_return_lines r LEFT JOIN sale_lines s ON s.id = r.sale_line_id
             WHERE COALESCE(r.stock_product_id, r.product_id) = ?1 AND r.return_id IN
                 (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND kind = 'return')
             ORDER BY r.id",
        )?
        .query_map([product], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, Option<i64>>(2)?.unwrap_or(0),
            ))
        })?
        .collect::<Result<_, _>>()?;
    let missing = || ApiError::internal("a stock movement has no voucher line");

    let mut history = History::default();
    // Every shop with a stock record counts, even if only voided goods ever reached it.
    let mut shops = db.prepare_cached("SELECT shop_id FROM stock WHERE product_id = ?1")?;
    for shop in shops.query_map([product], |row| row.get(0))? {
        history.shops.insert(shop?, Shop::default());
    }
    let mut handed_over = None;
    for (index, step) in moves.iter().enumerate() {
        let known = history.known_cost(step, first, last_void);
        let shop = history.shops.entry(step.shop).or_default();
        if step.qty < 0 {
            let cost = shop.held.take(-step.qty, || known)?;
            match step.kind.as_str() {
                "sale" => {
                    let (id, booked) = sold.pop_front().ok_or_else(missing)?;
                    let line = SaleLine {
                        qty: -step.qty,
                        cost,
                        booked,
                    };
                    history.lines.insert(id, line);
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
                (Some(_), true, _) => step.value,
                (Some(id), false, before) => {
                    let line = history.lines.get(&id).ok_or_else(missing)?;
                    money::share(line.cost, before + step.qty, line.qty)
                        - money::share(line.cost, before, line.qty)
                }
                (None, ..) if shop.held.qty > 0 => {
                    scale((shop.held.qty, shop.held.value), step.qty)?
                }
                (None, ..) => known.map_or(Ok(step.value), |known| scale(known, step.qty))?,
            },
            _ => step.value,
        };
        shop.held.put(step.qty, value);
        let known = step.tells_cost(value);
        if known || !history.last_in_known {
            history.last_in = Some((step.qty, value));
            history.last_in_known = known;
        }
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
        if held != right.held.qty {
            return Err(ApiError::internal("replayed stock does not match"));
        }
        let on_transfers = right.transferred - transferred;
        for (kind, value) in [
            ("transfer_correction", on_transfers),
            ("correction", right.held.value - booked - on_transfers),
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
        .execute([shop, product, right.held.qty, right.held.value])?;
    }
    for (transfer, (_, cost)) in &history.on_the_way {
        db.prepare_cached(
            "UPDATE transfer_lines SET left_cents = ?3
             WHERE transfer_id = ?1 AND product_id = ?2 AND left_cents <> ?3",
        )?
        .execute([*transfer, product, *cost])?;
    }
    db.execute("DELETE FROM known_costs WHERE product_id = ?1", [product])?;
    if let Some(last) = history.last_in {
        learn(db, product, last, history.last_in_known)?;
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

/// How many values in the books differ from what the history gives.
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
                .exists([shop, product, right.held.qty, right.held.value])?;
            wrong += usize::from(!same);
        }
        wrong += usize::from(latest(db, product)? != history.last_in);
        wrong += history
            .lines
            .values()
            .filter(|line| line.cost != line.booked)
            .count();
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
