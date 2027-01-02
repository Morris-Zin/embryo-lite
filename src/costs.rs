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
//! newest known cost, or at an estimate if nobody ever entered one (`estimates`). When goods come in, the ones already sold take their real cost and the
//! difference is posted that day. Posting and playing again both use `layers` for this.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::db::{self, Asked, Connection, Row, params};
use crate::error::{ApiError, ApiResult};
use crate::layers::{Cost, Held, Layers, scale};
use crate::money;
use crate::stock::{Source, Stock};

struct Move {
    id: i64,
    shop: i64,
    kind: Kind,
    ref_id: Option<i64>,
    line: Option<i64>,
    qty: i64,
    value: i64,
    /// Bought free of charge, so it says nothing about what the goods cost.
    free: bool,
    /// Part of a purchase that is voided.
    undone: bool,
    /// What the goods are taken to cost if nobody entered a cost of them. Teaches nothing.
    estimated: Option<i64>,
    /// What goods that go back to a supplier cost when they were bought.
    bought: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sale,
    Return,
    Transfer,
    /// A purchase, opening stock or a count.
    Entered,
    /// Opening stock below zero, with what the goods that are missing are taken to cost.
    BelowZero,
    /// Opening stock without a cost, or its pieces, at an estimate that stays as it is. It is the
    /// cost of the product until somebody enters one.
    Estimated,
    /// Broken goods that were fine, and goods that somebody found and knew no cost for. They come
    /// in like a return.
    Found,
    /// To a supplier, or back from there because the return was wrong.
    SupplierReturn,
    Void,
    /// Changes a value, not a quantity. True for the value of goods sent between shops.
    Correction(bool),
}

/// What the books say about one shop, and what it would hold if the voided purchases had
/// never been entered.
#[derive(Default)]
struct Shop {
    booked: Cost,
    right: Held,
    early: EarlySales,
    /// Cost received from other shops minus cost sent to them.
    booked_transfers: i64,
    right_transfers: i64,
}

struct Short {
    line: Option<i64>,
    qty: i64,
    assumed: i64,
}

/// One shop and product. Track who is still waiting for goods separately from
/// the aggregate estimate in Held, which determines the day's correction.
#[derive(Default)]
pub struct EarlySales {
    waiting: VecDeque<Short>,
    missing: i64,
    /// Pieces whose actual cost is known, including any on hand at the sale.
    covered: HashMap<i64, Cost>,
}

impl EarlySales {
    pub fn cover(&mut self, goods: &Layers) {
        if self.missing == 0 {
            return;
        }
        // Take exactly the prefix that Held::put uses, including any last cent.
        let mut cover = goods.clone().take(self.missing);
        self.missing -= cover.qty();
        while !cover.is_empty() {
            let short = self.waiting.front_mut().unwrap();
            let actual = cover.take(short.qty);
            let qty = actual.qty();
            if let Some(line) = short.line {
                let cost = self.covered.get_mut(&line).unwrap();
                cost.0 += qty;
                cost.1 += actual.value();
            }
            short.assumed -= money::share(short.assumed, qty, short.qty);
            short.qty -= qty;
            if short.qty == 0 {
                self.waiting.pop_front();
            }
        }
    }

    /// Cancels up to `qty` pieces that this line is still waiting for, at their estimate.
    fn cancel(&mut self, line: i64, qty: i64) -> Layers {
        let mut goods = Layers::default();
        if let Some(index) = self.waiting.iter().position(|s| s.line == Some(line)) {
            let short = &mut self.waiting[index];
            let cancel = qty.min(short.qty);
            let estimate = money::share(short.assumed, cancel, short.qty);
            goods.add((cancel, estimate));
            short.qty -= cancel;
            short.assumed -= estimate;
            self.missing -= cancel;
            if short.qty == 0 {
                self.waiting.remove(index);
            }
        }
        goods
    }

    /// Cancel the line's own unfilled pieces first. Keep them separate: if a return
    /// crosses zero, only the pieces with a real cost will go on the shelf. Returns those that
    /// were still missing, and all.
    pub fn returned(&mut self, line: i64, sold: Cost, before: i64, qty: i64) -> (Cost, Layers) {
        let mut goods = self.cancel(line, qty);
        let own = (goods.qty(), goods.value());
        let rest = qty - goods.qty();
        if rest > 0 {
            let (pieces, cost) = self.covered.get(&line).copied().unwrap_or(sold);
            // Pieces that this return cancels were not cancelled before it.
            let cancelled = sold.0 - pieces - goods.qty();
            let prior = (before - cancelled).max(0);
            let value =
                money::share(cost, prior + rest, pieces) - money::share(cost, prior, pieces);
            let back = Layers::one(rest, value);
            self.cover(&back);
            goods.join(&back);
        }
        (own, goods)
    }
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
    on_the_way: HashMap<i64, Layers>,
    /// What goods that went back to a supplier cost, by line of the return.
    sent_back: HashMap<i64, i64>,
    /// The newest goods that someone entered a cost for, or any others while there are none.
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
    /// Pieces of the sale that come back now. The movement has another number of them if the
    /// codes were linked while broken goods waited, and the link was turned round.
    returned: i64,
    /// They came back before returns took the real cost of goods that were sold too early.
    old_rule: bool,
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
        // Goods that came back as free say nothing about the cost.
        let latest = (self.last_in).filter(|(_, value)| self.last_in_known || *value > 0);
        let estimate = step.estimated.map(|cents| (step.qty.abs(), cents));
        let likely = latest.or(estimate).or(self.last_in);
        // Nobody had entered a cost when it was estimated, so no void makes one of then known.
        if self.last_in_known || step.id > self.last_void || estimate.is_some() {
            return likely;
        }
        let booked = || (step.qty.abs(), step.value.abs());
        self.first.or(likely).or_else(|| Some(booked()))
    }

    fn play(&mut self, product: i64, step: &Move, sold: Option<Sold>) -> ApiResult<()> {
        self.played = step.id;
        let shop = self.shops.entry(step.shop).or_default();
        shop.booked.0 += step.qty;
        shop.booked.1 += step.value;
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
        let known = match step.kind {
            Kind::BelowZero => Some((-step.qty, -step.value)),
            _ => self.known_cost(step),
        };
        let shop = self.shops.entry(step.shop).or_default();
        let before = shop.right.missing();
        let taken = match step.bought {
            Some(cents) => (shop.right).take_bought(-step.qty, (-step.qty, cents), || known)?,
            None => shop.right.take(-step.qty, || known)?,
        };
        let cost = taken.value();
        let after = shop.right.missing();
        if after.0 > before.0 {
            let qty = after.0 - before.0;
            let assumed = after.1 - before.1;
            // A void can leave a transfer or count short, too.
            let line = if step.kind == Kind::Sale {
                let line = step.line()?;
                shop.early
                    .covered
                    .insert(line, (-step.qty - qty, cost - assumed));
                Some(line)
            } else {
                None
            };
            shop.early.missing += qty;
            shop.early.waiting.push_back(Short { line, qty, assumed });
        }
        if step.kind == Kind::Transfer {
            shop.right_transfers -= cost;
            let goods = self.on_the_way.entry(step.voucher()?).or_default();
            goods.join(&taken);
        }
        if step.kind == Kind::SupplierReturn {
            self.sent_back.insert(step.line()?, cost);
        }
        if step.kind == Kind::BelowZero {
            let entered = step.value != 0 && step.estimated.is_none();
            self.learn((-step.qty, -step.value), entered);
        }
        Ok(cost)
    }

    fn goods_in(&mut self, product: i64, step: &Move, sold: Option<Sold>) -> ApiResult<()> {
        let known = self.known_cost(step);
        let shop = self.shops.entry(step.shop).or_default();
        let one = |value| Layers::one(step.qty, value);
        let linked =
            step.kind == Kind::Return && sold.as_ref().is_some_and(|s| s.product == product);
        // Pieces of this sale that never came, and were only taken to cost something.
        let mut own = (0, 0);
        let arrived = match step.kind {
            Kind::Transfer => {
                let goods = self.on_the_way.entry(step.voucher()?).or_default();
                let arrived = goods.take(step.qty);
                if arrived.qty() < step.qty {
                    return Err(missing());
                }
                shop.right_transfers += arrived.value();
                arrived
            }
            Kind::SupplierReturn => {
                let cost = self.sent_back.get(&step.line()?);
                one(*cost.ok_or_else(missing)?)
            }
            Kind::Return | Kind::Found => match sold {
                // Sold before the code was linked, so the sale is in another history.
                Some(sold) if sold.product != product => one(step.value),
                Some(sold) => {
                    let cost = self.changed.get(&sold.line).copied().unwrap_or(sold.booked);
                    let before = sold.returned_before;
                    let part = one(money::share(cost, before + sold.returned, sold.pieces)
                        - money::share(cost, before, sold.pieces));
                    if step.kind != Kind::Return {
                        part
                    } else if sold.old_rule {
                        // Its own missing pieces wait no longer here either. The others cover
                        // what other sales wait for, at the cost that is in the books.
                        let own = shop.early.cancel(sold.line, step.qty).qty();
                        let mut others = part.clone();
                        others.take(own);
                        shop.early.cover(&others);
                        part
                    } else {
                        let sale = (sold.pieces, cost);
                        let (missing, all) = shop.early.returned(sold.line, sale, before, step.qty);
                        if step.estimated.is_some() {
                            own = missing;
                        }
                        all
                    }
                }
                None => one(known.map_or(Ok(step.value), |known| scale(known, step.qty))?),
            },
            _ => one(step.value),
        };
        if !linked {
            shop.early.cover(&arrived);
        }
        shop.right.put_back(own, &arrived);
        if step.estimated.is_none() || step.kind == Kind::Estimated {
            let entered = step.kind == Kind::Entered && step.value > 0 && !step.free;
            self.learn((step.qty, arrived.value()), entered);
        }
        Ok(())
    }

    fn learn(&mut self, cost: Cost, entered: bool) {
        if entered || !self.last_in_known {
            self.last_in = Some(cost);
            self.last_in_known = entered;
        }
    }
}

impl Move {
    fn voucher(&self) -> ApiResult<i64> {
        self.ref_id
            .ok_or_else(|| ApiError::internal("a transfer has no voucher"))
    }

    fn line(&self) -> ApiResult<i64> {
        self.line.ok_or_else(missing)
    }
}

/// What the newest goods anywhere cost, ignoring voided purchases.
pub fn newest<'a>(db: &'a Connection, products: &[i64]) -> ApiResult<Asked<'a, (i64, Cost)>> {
    Ok(db.ask(
        "SELECT product_id, qty, value_cents FROM known_costs WHERE product_id = ANY($1)",
        params![products],
        |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))),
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
               AND m.line_id IS NULL AND NOT m.guessed AND m.estimated_cents IS NULL
             ORDER BY m.id LIMIT 1"
        ),
        [product, undone, end],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Everything about movements that playing them needs, for those that `which` names. `$2` is
/// the purchase that is about to be voided.
fn moves(which: &str) -> String {
    format!(
        "SELECT m.id, m.shop_id, m.kind, m.ref_id, m.qty, m.value_cents, {FREE} AS free,
                {UNDONE} AS undone, (b.id IS NOT NULL OR m.guessed) AS found, s.id AS line,
                COALESCE(s.stock_product_id, s.product_id) AS sold_product,
                s.qty * s.units AS pieces, COALESCE(c.cost_cents, s.cost_cents) AS booked,
                CASE WHEN r.id IS NOT NULL THEN s.units * (
                    (SELECT COALESCE(SUM(e.qty), 0) FROM sale_return_lines e
                     WHERE e.sale_line_id = s.id AND e.id < r.id)
                    + (SELECT COALESCE(SUM(e.qty), 0) FROM broken_checks e
                       WHERE e.return_line_id = r.id AND e.id < b.id)) ELSE 0 END AS returned_before,
                m.product_id, m.line_id, COALESCE(r.old_rule, false) AS old_rule,
                COALESCE(s.units * COALESCE(b.qty, r.qty), 0) AS returned, m.estimated_cents,
                k.bought_cents
         FROM stock_moves m
         LEFT JOIN broken_checks b ON m.kind = 'count' AND b.id = m.line_id
         LEFT JOIN sale_return_lines r
             ON r.id = CASE m.kind WHEN 'return' THEN m.line_id WHEN 'count' THEN b.return_line_id END
         LEFT JOIN sale_lines s
             ON s.id = CASE m.kind WHEN 'sale' THEN m.line_id ELSE r.sale_line_id END
         LEFT JOIN right_costs c ON c.sale_line_id = s.id
         LEFT JOIN purchase_return_lines k ON m.kind = 'purchase_return' AND k.id = m.line_id
         WHERE {which}"
    )
}

/// Plays the movements that `history` does not have yet.
fn play(db: &Connection, product: i64, undone: i64, history: &mut History) -> ApiResult<()> {
    let sql = format!("{} ORDER BY m.id", moves("m.product_id = $1 AND m.id > $3"));
    let after = history.played;
    db.stream(&sql, [product, undone, after], |row| {
        let step = move_row(row)?;
        history.play(product, &step, sold_row(row)?)
    })
}

fn move_row(row: &Row) -> db::Result<Move> {
    let found: bool = row.get(8)?;
    let qty: i64 = row.get(4)?;
    let estimated: Option<i64> = row.get(18)?;
    Ok(Move {
        id: row.get(0)?,
        shop: row.get(1)?,
        kind: match row.get::<String>(2)?.as_str() {
            "sale" => Kind::Sale,
            "return" => Kind::Return,
            "transfer" => Kind::Transfer,
            "purchase_return" => Kind::SupplierReturn,
            "void" => Kind::Void,
            "correction" => Kind::Correction(false),
            "transfer_correction" => Kind::Correction(true),
            // Others below zero are packs that became pieces, and corrections by hand.
            "opening" if found && qty < 0 => Kind::BelowZero,
            "opening" if found && estimated.is_some() => Kind::Estimated,
            _ if found => Kind::Found,
            _ => Kind::Entered,
        },
        ref_id: row.get(3)?,
        line: row.get(15)?,
        qty,
        value: row.get(5)?,
        free: row.get(6)?,
        undone: row.get(7)?,
        estimated,
        bought: row.get(19)?,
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
        old_rule: row.get(16)?,
        returned: row.get(17)?,
    }))
}

/// With the stock locked, work backwards from today's quantity to see which lines
/// went below zero. Only those products need their FIFO history for a linked return.
/// A void removes its purchase from the whole history, even before the sale.
pub fn early_costs(
    db: &Connection,
    sale: i64,
    shop: i64,
    lines: &[i64],
) -> ApiResult<HashMap<i64, EarlySales>> {
    let products: Vec<i64> = db.query(
        "SELECT DISTINCT s.product_id FROM stock_moves s
         JOIN stock t ON t.product_id = s.product_id AND t.shop_id = s.shop_id
         WHERE s.kind = 'sale' AND s.ref_id = $1 AND s.line_id = ANY($2)
           AND t.qty < (SELECT COALESCE(SUM(m.qty), 0) FROM stock_moves m
                       WHERE m.product_id = s.product_id AND m.shop_id = s.shop_id AND m.id > s.id
                         AND m.kind <> 'void' AND NOT (m.kind = 'purchase' AND EXISTS
                             (SELECT 1 FROM purchases p WHERE p.id = m.ref_id AND p.voided)))",
        params![sale, lines],
        |row| row.get(0),
    )?;
    let mut costs = HashMap::new();
    for product in products {
        let last_void = db.query_one(
            "SELECT COALESCE(MAX(id), 0) FROM stock_moves WHERE product_id = $1 AND kind = 'void'",
            [product],
            |row| row.get(0),
        )?;
        let mut history = History {
            last_void,
            first: first_cost(db, product, 0, last_void)?,
            ..History::default()
        };
        play(db, product, 0, &mut history)?;
        if let Some(state) = history.shops.remove(&shop) {
            costs.insert(product, state.early);
        }
    }
    Ok(costs)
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

    /// The shops that ever had some.
    pub fn shops(&self) -> impl Iterator<Item = i64> {
        self.history.shops.keys().copied()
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
        self.post(db, user, date)
    }

    /// Plays what is left and posts the difference to the books.
    fn post(mut self, db: &Connection, user: i64, date: &str) -> ApiResult<()> {
        let (product, purchase) = (self.product, self.purchase);
        play(db, product, purchase, &mut self.history)?;
        save_right_costs(db, &mut self.history)?;

        let shops: Vec<i64> = self.history.shops.keys().copied().collect();
        let mut stock = Stock::lock(db, user, date, &shops, [product])?;
        for (&shop, sums) in &self.history.shops {
            let (books, right) = (sums.booked, &sums.right);
            if books.0 != right.qty() {
                return Err(ApiError::internal("replayed stock does not match"));
            }
            let on_transfers = sums.right_transfers - sums.booked_transfers;
            let elsewhere = right.value() - books.1 - on_transfers;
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
                        adjustment: None,
                    };
                    stock.record(source, product, 0, value);
                }
            }
            stock.replace(shop, product, right.clone())?;
        }
        stock.know(product, self.history.last_in, self.history.last_in_known)?;
        stock.save()?;
        let (lines, costs): (Vec<i64>, Vec<i64>) = self.history.sent_back.iter().unzip();
        if !lines.is_empty() {
            db.execute(
                "UPDATE purchase_return_lines l SET right_cost_cents = c.cost
                 FROM UNNEST($1::BIGINT[], $2::BIGINT[]) AS c(line, cost)
                 WHERE l.id = c.line AND l.right_cost_cents <> c.cost",
                params![lines, costs],
            )?;
        }
        for (transfer, left) in &self.history.on_the_way {
            if !left.is_empty() {
                db.execute(
                    "UPDATE transfer_lines SET left_cents = $3, left_layers = $4
                     WHERE transfer_id = $1 AND product_id = $2 AND left_layers <> $4",
                    params![transfer, product, left.value(), left.numbers()],
                )?;
            }
        }
        Ok(())
    }
}

/// Corrects what programs before database version 45 booked when a purchase was voided after
/// broken goods had been found good under a link that was turned round meanwhile. They took the
/// pieces of the movement for pieces of the sale. The difference is posted today, as part of the
/// last void of the product. Any other wrong value is left for the check to find.
pub fn correct_turned_links(db: &Connection, date: &str) -> ApiResult<()> {
    let voids: Vec<(i64, i64, i64, i64)> = db.query(
        "SELECT DISTINCT ON (v.product_id) v.product_id, v.id, v.ref_id, v.user_id
         FROM stock_moves v
         WHERE v.kind = 'void' AND v.product_id IN (
             SELECT m.product_id FROM broken_checks b
             JOIN stock_moves m ON m.kind = 'count' AND m.line_id = b.id
             JOIN sale_return_lines r ON r.id = b.return_line_id
             JOIN sale_lines s ON s.id = r.sale_line_id
             WHERE COALESCE(s.stock_product_id, s.product_id) = m.product_id
               AND m.qty <> s.units * b.qty)
         ORDER BY v.product_id, v.id DESC",
        (),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    for (product, last_void, purchase, user) in voids {
        let history = History {
            last_void,
            first: first_cost(db, product, 0, last_void)?,
            ..History::default()
        };
        let undo = Undo {
            product,
            purchase,
            history,
        };
        undo.post(db, user, date)?;
    }
    Ok(())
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

/// What the books say, for all products.
struct Books {
    /// By product and shop.
    held: BTreeMap<(i64, i64), Held>,
    known: HashMap<i64, Cost>,
    /// Transfer, value and goods of what is on its way, by product.
    on_the_way: HashMap<i64, Vec<(i64, i64, Layers)>>,
    /// The line and right cost of what went back to suppliers, by product.
    sent_back: HashMap<i64, Vec<(i64, i64)>>,
}

impl Books {
    fn read(db: &Connection) -> ApiResult<Self> {
        let mut books = Self {
            held: BTreeMap::new(),
            known: HashMap::new(),
            on_the_way: HashMap::new(),
            sent_back: HashMap::new(),
        };
        db.stream(
            "SELECT product_id, shop_id, qty, value_cents, layers FROM stock WHERE qty <> 0",
            (),
            |row| {
                let held = Held::stored(row.get(2)?, row.get(3)?, &row.get::<Vec<i64>>(4)?);
                books.held.insert((row.get(0)?, row.get(1)?), held);
                Ok(())
            },
        )?;
        db.stream(
            "SELECT product_id, qty, value_cents FROM known_costs",
            (),
            |row| {
                books.known.insert(row.get(0)?, (row.get(1)?, row.get(2)?));
                Ok(())
            },
        )?;
        db.stream(
            "SELECT product_id, transfer_id, left_cents, left_layers FROM transfer_lines
             WHERE left_qty > 0",
            (),
            |row| {
                let left = Layers::from_numbers(&row.get::<Vec<i64>>(3)?);
                let lines = books.on_the_way.entry(row.get(0)?).or_default();
                lines.push((row.get(1)?, row.get(2)?, left));
                Ok(())
            },
        )?;
        db.stream(
            "SELECT COALESCE(stock_product_id, product_id), id, right_cost_cents
             FROM purchase_return_lines",
            (),
            |row| {
                let lines = books.sent_back.entry(row.get(0)?).or_default();
                lines.push((row.get(1)?, row.get(2)?));
                Ok(())
            },
        )?;
        Ok(books)
    }

    /// How many values of one product differ from its history.
    fn differences(&mut self, product: i64, history: &History) -> usize {
        let mut wrong = history.changed.len();
        for (&shop, sums) in &history.shops {
            let held = self.held.remove(&(product, shop)).unwrap_or_default();
            wrong += usize::from(held != sums.right);
        }
        wrong += usize::from(self.known.get(&product).copied() != history.last_in);
        for (transfer, value, left) in self.on_the_way.remove(&product).unwrap_or_default() {
            let right = history.on_the_way.get(&transfer);
            wrong += usize::from(right != Some(&left) || left.value() != value);
        }
        for (line, cost) in self.sent_back.remove(&product).unwrap_or_default() {
            wrong += usize::from(history.sent_back.get(&line) != Some(&cost));
        }
        wrong
    }
}

/// How many values in the books differ from what the history gives.
///
/// All products are played in one pass, because looking up millions of sale lines one by one
/// takes minutes. So a sale is taken as its movement says. Another check in `ops` compares
/// every movement with its line.
pub fn disagreements(db: &Connection) -> ApiResult<usize> {
    let voids: Vec<(i64, i64)> = db.query(
        "SELECT product_id, MAX(id) FROM stock_moves WHERE kind = 'void' GROUP BY product_id",
        (),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut starts: HashMap<i64, History> = HashMap::with_capacity(voids.len());
    for (product, last_void) in voids {
        let history = History {
            last_void,
            first: first_cost(db, product, 0, last_void)?,
            ..History::default()
        };
        starts.insert(product, history);
    }
    let mut books = Books::read(db)?;

    // Adding 0 keeps the database from fetching every movement by itself through the index,
    // which takes very long on a slow disk. Sorting them needs some space there instead.
    let sql = format!(
        "SELECT * FROM (
             SELECT m.id, m.shop_id, m.kind, m.ref_id, m.qty, m.value_cents, false AS free,
                    false AS undone, false AS found_good, m.line_id AS line,
                    m.product_id AS sold_product, -m.qty AS pieces,
                    COALESCE(c.cost_cents, -m.value_cents) AS booked, 0::BIGINT AS returned_before,
                    m.product_id, m.line_id AS move_line, false AS old_rule,
                    0::BIGINT AS returned, m.estimated_cents, NULL::BIGINT AS bought_cents
             FROM stock_moves m LEFT JOIN right_costs c ON c.sale_line_id = m.line_id
             WHERE m.kind = 'sale'
             UNION ALL {}) m
         ORDER BY product_id + 0, id",
        // No purchase is about to be voided.
        moves("m.kind <> 'sale'").replace("$2", "0")
    );
    let mut wrong = 0;
    // The product that is being played. No history means that one of its vouchers does not fit
    // its movements. The other products can still be told.
    let mut playing: Option<(i64, Option<History>)> = None;
    let mut finish = |played: Option<(i64, Option<History>)>| {
        wrong += match played {
            Some((product, Some(history))) => books.differences(product, &history),
            Some((_, None)) => 1,
            None => 0,
        };
    };
    db.stream(&sql, (), |row| {
        let product = row.get(14)?;
        if playing.as_ref().is_none_or(|(now, _)| *now != product) {
            let history = starts.remove(&product).unwrap_or_default();
            finish(playing.replace((product, Some(history))));
        }
        if let Some((_, state)) = &mut playing
            && let Some(history) = state
        {
            let step = move_row(row)?;
            if history.play(product, &step, sold_row(row)?).is_err() {
                *state = None;
            }
        }
        Ok(())
    })?;
    finish(playing);
    Ok(wrong)
}
