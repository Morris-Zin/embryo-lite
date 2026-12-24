//! Works out what stock really cost once wrongly entered purchases are left out.
//!
//! A mistyped purchase spreads its wrong cost into later sales, returns and transfers,
//! in every shop the goods reached. Undoing it by guesswork leaves some shop with a
//! profit it never made. Instead, the product's whole history is played again without
//! any voided purchase, and only the difference to the books is posted.
//!
//! A long history takes seconds. `Undo::prepare` therefore plays it while the shops go on
//! selling, and `Undo::finish` only plays what happened since, once the stock is locked.
//!
//! Stock can go below zero, when goods are sold that nobody entered yet. They leave at the
//! latest known cost. When goods come in, the ones already sold take their real cost and the
//! difference is posted that day. Posting and playing again both use `Held` for this.

use std::collections::{BTreeMap, HashMap};

use crate::db::{self, Connection, Row, params};
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::stock::{Source, Stock};

struct Move {
    id: i64,
    shop: i64,
    kind: Kind,
    ref_id: Option<i64>,
    qty: i64,
    value: i64,
    /// Bought free of charge, so it says nothing about what the goods cost.
    free: bool,
    /// Part of a purchase that is voided.
    undone: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sale,
    Return,
    Transfer,
    /// A purchase, opening stock or a count.
    Entered,
    /// Broken goods that were fine. They come in like a return.
    FoundGood,
    Void,
    /// Changes a value, not a quantity. True for the value of goods sent between shops.
    Correction(bool),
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

/// What the books say about one shop, and what it would hold if the voided purchases had
/// never been entered.
#[derive(Default)]
struct Shop {
    booked: Held,
    right: Held,
    /// Cost received from other shops minus cost sent to them.
    booked_transfers: i64,
    right_transfers: i64,
}

/// One product's movements played again from the first one on.
#[derive(Default)]
struct History {
    /// The last movement that was played.
    played: i64,
    shops: BTreeMap<i64, Shop>,
    /// The right cost of sale lines where the books have another one.
    changed: HashMap<i64, i64>,
    /// Those that are not in the database yet.
    unsaved: Vec<(i64, i64)>,
    /// Goods on the way, by transfer.
    on_the_way: HashMap<i64, Cost>,
    /// The latest goods that came in anywhere, free ones only if there are no others.
    last_in: Option<Cost>,
    last_in_known: bool,
    /// The last time a purchase was voided, and the first cost entered before that.
    last_void: i64,
    first: Option<Cost>,
}

/// The sale line that a movement belongs to, or that returned goods came from.
struct Sold {
    line: i64,
    /// The code that held the stock. Another one than now if the codes were linked since.
    product: i64,
    pieces: i64,
    booked: i64,
    /// Pieces that came back earlier.
    returned_before: i64,
}

fn missing() -> ApiError {
    ApiError::internal("a stock movement has no voucher line")
}

impl History {
    /// What goods that are not there are taken to cost.
    ///
    /// Before the last void nothing may have come in yet but the voided goods. The first cost
    /// entered is then the best there is, or else the booked one. Movements after that void
    /// do not count, so an answer never changes later on.
    fn known_cost(&self, step: &Move) -> Option<Cost> {
        if self.last_in_known || step.id > self.last_void {
            return self.last_in;
        }
        let booked = || (step.qty.abs(), step.value.abs());
        self.first.or(self.last_in).or_else(|| Some(booked()))
    }

    fn play(&mut self, product: i64, step: &Move, sold: Option<Sold>) -> ApiResult<()> {
        self.played = step.id;
        let shop = self.shops.entry(step.shop).or_default();
        shop.booked.qty += step.qty;
        shop.booked.value += step.value;
        if matches!(step.kind, Kind::Transfer | Kind::Correction(true)) {
            shop.booked_transfers += step.value;
        }
        if step.undone || step.kind == Kind::Void || step.qty == 0 {
            return Ok(());
        }
        if step.qty > 0 {
            return self.goods_in(product, step, sold);
        }
        let cost = self.goods_out(step)?;
        if step.kind == Kind::Sale {
            let sold = sold.ok_or_else(missing)?;
            if sold.booked != cost {
                self.changed.insert(sold.line, cost);
                self.unsaved.push((sold.line, cost));
            }
        }
        Ok(())
    }

    /// Takes goods out and returns what they cost.
    fn goods_out(&mut self, step: &Move) -> ApiResult<i64> {
        let known = self.known_cost(step);
        let shop = self.shops.entry(step.shop).or_default();
        let cost = shop.right.take(-step.qty, || known)?;
        if step.kind == Kind::Transfer {
            shop.right_transfers -= cost;
            let goods = self.on_the_way.entry(step.voucher()?).or_default();
            goods.0 -= step.qty;
            goods.1 += cost;
        }
        Ok(cost)
    }

    fn goods_in(&mut self, product: i64, step: &Move, sold: Option<Sold>) -> ApiResult<()> {
        let known = self.known_cost(step);
        let shop = self.shops.entry(step.shop).or_default();
        let value = match step.kind {
            Kind::Transfer => {
                let goods = self.on_the_way.entry(step.voucher()?).or_default();
                if goods.0 < step.qty {
                    return Err(missing());
                }
                let cost = money::share(goods.1, step.qty, goods.0);
                goods.0 -= step.qty;
                goods.1 -= cost;
                shop.right_transfers += cost;
                cost
            }
            Kind::Return | Kind::FoundGood => match sold {
                // Sold before the code was linked, so the sale is in another history.
                Some(sold) if sold.product != product => step.value,
                Some(sold) => {
                    let cost = self.changed.get(&sold.line).copied().unwrap_or(sold.booked);
                    let before = sold.returned_before;
                    money::share(cost, before + step.qty, sold.pieces)
                        - money::share(cost, before, sold.pieces)
                }
                None if shop.right.qty > 0 => scale((shop.right.qty, shop.right.value), step.qty)?,
                None => known.map_or(Ok(step.value), |known| scale(known, step.qty))?,
            },
            _ => step.value,
        };
        shop.right.put(step.qty, value);
        let tells_cost = value > 0 && !step.free;
        if tells_cost || !self.last_in_known {
            self.last_in = Some((step.qty, value));
            self.last_in_known = tells_cost;
        }
        Ok(())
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
}

fn last_void(db: &Connection, product: i64) -> ApiResult<Option<i64>> {
    Ok(db.query_one(
        "SELECT MAX(id) FROM stock_moves WHERE product_id = $1 AND kind = 'void'",
        [product],
        |row| row.get(0),
    )?)
}

/// What the latest goods that came in anywhere cost, ignoring voided purchases.
pub fn latest(db: &Connection, product: i64) -> ApiResult<Option<Cost>> {
    Ok(db.query_opt(
        "SELECT qty, value_cents FROM known_costs WHERE product_id = $1",
        [product],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// True for a purchase that brought in only free goods of this product.
const FREE: &str = "(m.kind = 'purchase' AND NOT EXISTS (SELECT 1 FROM purchase_lines l
    WHERE l.purchase_id = m.ref_id AND COALESCE(l.stock_product_id, l.product_id) = m.product_id
      AND l.amount_cents > 0))";

/// True for a movement of a purchase that is voided, or is about to be: `$2`.
const UNDONE: &str = "(m.kind = 'purchase' AND (m.ref_id = $2
    OR EXISTS (SELECT 1 FROM purchases p WHERE p.id = m.ref_id AND p.voided)))";

/// The first cost that someone entered for a product, before the movement `end`. A purchase
/// that is voided, or is `undone`, does not count.
fn first_cost(db: &Connection, product: i64, undone: i64, end: i64) -> ApiResult<Option<Cost>> {
    Ok(db.query_opt(
        &format!(
            "SELECT m.qty, m.value_cents FROM stock_moves m
             WHERE m.product_id = $1 AND m.id < $3 AND m.qty > 0 AND m.value_cents > 0
               AND m.kind IN ('purchase', 'opening', 'count') AND NOT {FREE} AND NOT {UNDONE}
               AND m.line_id IS NULL
             ORDER BY m.id LIMIT 1"
        ),
        [product, undone, end],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Plays the movements that `history` does not have yet.
fn play(db: &Connection, product: i64, undone: i64, history: &mut History) -> ApiResult<()> {
    let sql = format!(
        "SELECT m.id, m.shop_id, m.kind, m.ref_id, m.qty, m.value_cents, {FREE}, {UNDONE},
                b.id IS NOT NULL, s.id, COALESCE(s.stock_product_id, s.product_id),
                s.qty * s.units, COALESCE(c.cost_cents, s.cost_cents),
                CASE WHEN r.id IS NOT NULL THEN s.units * (
                    (SELECT COALESCE(SUM(e.qty), 0) FROM sale_return_lines e
                     WHERE e.sale_line_id = s.id AND e.id < r.id)
                    + (SELECT COALESCE(SUM(e.qty), 0) FROM broken_checks e
                       WHERE e.return_line_id = r.id AND e.id < b.id)) ELSE 0 END
         FROM stock_moves m
         LEFT JOIN broken_checks b ON m.kind = 'count' AND b.id = m.line_id
         LEFT JOIN sale_return_lines r
             ON r.id = CASE m.kind WHEN 'return' THEN m.line_id WHEN 'count' THEN b.return_line_id END
         LEFT JOIN sale_lines s
             ON s.id = CASE m.kind WHEN 'sale' THEN m.line_id ELSE r.sale_line_id END
         LEFT JOIN right_costs c ON c.sale_line_id = s.id
         WHERE m.product_id = $1 AND m.id > $3 ORDER BY m.id"
    );
    let after = history.played;
    db.stream(&sql, [product, undone, after], |row| {
        let step = move_row(row)?;
        history.play(product, &step, sold_row(row)?)
    })
}

fn move_row(row: &Row) -> db::Result<Move> {
    let found_good: bool = row.get(8)?;
    Ok(Move {
        id: row.get(0)?,
        shop: row.get(1)?,
        kind: match row.get::<String>(2)?.as_str() {
            "sale" => Kind::Sale,
            "return" => Kind::Return,
            "transfer" => Kind::Transfer,
            "void" => Kind::Void,
            "correction" => Kind::Correction(false),
            "transfer_correction" => Kind::Correction(true),
            _ if found_good => Kind::FoundGood,
            _ => Kind::Entered,
        },
        ref_id: row.get(3)?,
        qty: row.get(4)?,
        value: row.get(5)?,
        free: row.get(6)?,
        undone: row.get(7)?,
    })
}

fn sold_row(row: &Row) -> db::Result<Option<Sold>> {
    let Some(line) = row.get(9)? else {
        return Ok(None);
    };
    Ok(Some(Sold {
        line,
        product: row.get(10)?,
        pieces: row.get(11)?,
        booked: row.get(12)?,
        returned_before: row.get(13)?,
    }))
}

/// One product of a purchase that is being voided.
pub struct Undo {
    product: i64,
    purchase: i64,
    history: History,
}

impl Undo {
    /// Plays the history without the purchase. Nobody has to wait for it.
    pub fn prepare(db: &Connection, product: i64, purchase: i64) -> ApiResult<Self> {
        let mut history = History {
            // It will be voided after every movement there is.
            last_void: i64::MAX,
            first: first_cost(db, product, purchase, i64::MAX)?,
            ..History::default()
        };
        play(db, product, purchase, &mut history)?;
        save_right_costs(db, &mut history)?;
        Ok(Self {
            product,
            purchase,
            history,
        })
    }

    /// Brings the books in line with the replayed history. The stock must be locked, and the
    /// movements that take the purchase out saved. The profit difference lands in the shop
    /// that sold the goods.
    pub fn finish(mut self, db: &Connection, user: i64, date: &str) -> ApiResult<()> {
        let (product, purchase) = (self.product, self.purchase);
        let voided_since: bool = db.query_one(
            "SELECT EXISTS (SELECT 1 FROM stock_moves WHERE product_id = $1 AND kind = 'void'
                            AND id > $2 AND ref_id <> $3)",
            [product, self.history.played, purchase],
            |row| row.get(0),
        )?;
        // What was played while no cost was known may look different by now.
        let first_since =
            self.history.first.is_none() && first_cost(db, product, purchase, i64::MAX)?.is_some();
        if voided_since || first_since {
            self = Self::prepare(db, product, purchase)?;
        }
        play(db, product, purchase, &mut self.history)?;
        save_right_costs(db, &mut self.history)?;

        let shops: Vec<i64> = self.history.shops.keys().copied().collect();
        let mut stock = Stock::lock(db, user, date, &shops, [product])?;
        for (&shop, sums) in &self.history.shops {
            let (books, right) = (sums.booked, sums.right);
            if books.qty != right.qty {
                return Err(ApiError::internal("replayed stock does not match"));
            }
            let on_transfers = sums.right_transfers - sums.booked_transfers;
            let elsewhere = right.value - books.value - on_transfers;
            for (kind, value) in [
                ("transfer_correction", on_transfers),
                ("correction", elsewhere),
            ] {
                if value != 0 {
                    let source = Source {
                        shop,
                        kind,
                        ref_id: Some(purchase),
                        line: None,
                    };
                    stock.record(source, product, 0, value);
                }
            }
            stock.replace(shop, product, right)?;
        }
        stock.know(product, self.history.last_in, self.history.last_in_known)?;
        stock.save()?;
        for (transfer, (left, cost)) in &self.history.on_the_way {
            if *left > 0 {
                db.execute(
                    "UPDATE transfer_lines SET left_cents = $3
                     WHERE transfer_id = $1 AND product_id = $2 AND left_cents <> $3",
                    [*transfer, product, *cost],
                )?;
            }
        }
        Ok(())
    }
}

/// Goods returned from now on come back at their right cost.
fn save_right_costs(db: &Connection, history: &mut History) -> ApiResult<()> {
    for part in std::mem::take(&mut history.unsaved).chunks(10_000) {
        let (lines, costs): (Vec<i64>, Vec<i64>) = part.iter().copied().unzip();
        db.execute(
            "INSERT INTO right_costs (sale_line_id, cost_cents)
             SELECT * FROM UNNEST($1::BIGINT[], $2::BIGINT[])
             ON CONFLICT (sale_line_id) DO UPDATE SET cost_cents = excluded.cost_cents",
            params![lines, costs],
        )?;
    }
    Ok(())
}

/// How many values in the books differ from what the history gives.
pub fn disagreements(db: &Connection) -> ApiResult<usize> {
    let products: Vec<i64> = db.query(
        "SELECT DISTINCT product_id FROM stock_moves ORDER BY 1",
        (),
        |row| row.get(0),
    )?;
    let mut wrong = 0;
    for product in products {
        let mut history = History::default();
        if let Some(last_void) = last_void(db, product)? {
            history.last_void = last_void;
            history.first = first_cost(db, product, 0, last_void)?;
        }
        if play(db, product, 0, &mut history).is_err() {
            // Some voucher does not fit its movements. The other products can still be told.
            wrong += 1;
            continue;
        }
        wrong += differences(db, product, &history)?;
    }
    Ok(wrong)
}

/// How many values in the books of one product differ from its history.
fn differences(db: &Connection, product: i64, history: &History) -> ApiResult<usize> {
    let mut wrong = history.changed.len();
    let mut held: BTreeMap<i64, Held> = db
        .query(
            "SELECT shop_id, qty, value_cents FROM stock WHERE product_id = $1",
            [product],
            |row| {
                let held = Held {
                    qty: row.get(1)?,
                    value: row.get(2)?,
                };
                Ok((row.get(0)?, held))
            },
        )?
        .into_iter()
        .collect();
    for (shop, sums) in &history.shops {
        wrong += usize::from(held.remove(shop).unwrap_or_default() != sums.right);
    }
    wrong += held.len();
    wrong += usize::from(latest(db, product)? != history.last_in);
    let lines: Vec<(i64, Cost)> = db.query(
        "SELECT transfer_id, left_qty, left_cents FROM transfer_lines
         WHERE product_id = $1 AND left_qty > 0",
        [product],
        |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))),
    )?;
    for (transfer, left) in lines {
        wrong += usize::from(history.on_the_way.get(&transfer) != Some(&left));
    }
    Ok(wrong)
}
