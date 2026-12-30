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
//! newest known cost. When goods come in, the ones already sold take their real cost and the
//! difference is posted that day. Posting and playing again both use `layers` for this.

mod basis;
mod early;

pub use basis::Basis;

use early::Shortage;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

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
    covers_early: bool,
    carried: Option<String>,
    /// A good piece recovered in a different shop before its delivery was priced.
    elsewhere: Option<Vec<i64>>,
    /// Quantity checked, in the units of the original sale.
    recovered: Option<i64>,
    conversion: Option<i64>,
    right_opening: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sale,
    Return,
    Transfer,
    /// A purchase, opening stock or a count.
    Entered,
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
    /// Cost received from other shops minus cost sent to them.
    booked_transfers: i64,
    right_transfers: i64,
    missing: VecDeque<Shortage>,
}

/// One product's movements played again from the first one on.
#[derive(Default)]
struct History {
    /// The last movement that was played.
    played: i64,
    shops: BTreeMap<i64, Shop>,
    /// The right cost of sale lines where the books have another one.
    changed: HashMap<i64, i64>,
    /// Replayed early sales, including those that end up at the original estimate.
    /// A concurrent delivery may have changed their return costs during prepare.
    early: HashMap<i64, Basis>,
    elsewhere: Vec<(Sold, i64, i64)>,
    /// Earlier codes of recovered goods which another shop may have resold.
    prior: BTreeSet<i64>,
    /// Goods taken from the old code, by conversion and shop.
    converted: BTreeMap<(i64, i64), Layers>,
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
#[derive(Clone, Copy)]
struct Sold {
    line: i64,
    /// The code that held the stock. Another one than now if the codes were linked since.
    product: i64,
    pieces: i64,
    booked: i64,
    /// Pieces that came back earlier.
    returned_before: i64,
}

/// A late delivery prices only the pieces it covered. Dividing a revised total over
/// the entire sale again would assign some of it to pieces already given back.
/// All positions here count stock pieces, including pieces sold in packs.
pub fn return_cost(layers: Option<&Basis>, cost: i64, pieces: i64, before: i64, qty: i64) -> i64 {
    let Some(layers) = layers.filter(|l| l.len() > 0) else {
        return money::share(cost, before + qty, pieces) - money::share(cost, before, pieces);
    };
    let ratio = layers.qty() / pieces;
    layers.share(before * ratio, qty * ratio)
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
        self.goods_out(step, sold)
    }

    fn goods_out(&mut self, step: &Move, sold: Option<Sold>) -> ApiResult<()> {
        let known = self.known_cost(step);
        let shop = self.shops.entry(step.shop).or_default();
        let short = -step.qty - shop.right.qty().max(0);
        let taken = shop.right.take(-step.qty, || known)?;
        let cost = taken.value();
        if let Some(link) = step.conversion {
            self.converted.insert((link, step.shop), taken.clone());
        }
        if step.kind == Kind::Sale {
            let sale = sold.ok_or_else(missing)?;
            if cost != sale.booked {
                self.changed.insert(sale.line, cost);
            }
        }
        if let Some(data) = &step.carried {
            self.prior.extend(early::unpack(
                &mut shop.missing,
                &mut self.early,
                data,
                taken.clone(),
                short,
            )?);
        } else if short > 0 {
            let line = sold.filter(|_| step.covers_early).map(|s| s.line);
            let start = -step.qty - short;
            if let Some(line) = line {
                let estimate = known.map_or(Ok(0), |basis| scale(basis, short))?;
                let basis = Basis::sale(start, cost - estimate, short, estimate);
                self.early.insert(line, basis);
            }
            shop.missing.push_back(Shortage {
                line,
                start,
                qty: short,
            });
        }
        if step.kind == Kind::Transfer {
            shop.right_transfers -= cost;
            let goods = self.on_the_way.entry(step.voucher()?).or_default();
            goods.join(&taken);
        }
        if step.kind == Kind::SupplierReturn {
            self.sent_back.insert(step.line()?, cost);
        }
        Ok(())
    }

    fn goods_in(&mut self, product: i64, step: &Move, sold: Option<Sold>) -> ApiResult<()> {
        let known = self.known_cost(step);
        let shop = self.shops.entry(step.shop).or_default();
        let one = |value| Layers::one(step.qty, value);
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
                // The sale stayed on its previous code. A later recovery may
                // have changed its cost following an intervening resale.
                Some(sold) if sold.product != product && !self.early.contains_key(&sold.line) => {
                    let basis = step.elsewhere.as_deref().map(Basis::from_numbers);
                    one(return_cost(
                        basis.as_ref(),
                        sold.booked,
                        sold.pieces,
                        sold.returned_before,
                        step.recovered.ok_or_else(missing)?,
                    ))
                }
                Some(sold) => {
                    let cost = self.changed.get(&sold.line).copied().unwrap_or(sold.booked);
                    let layers = self.early.get(&sold.line);
                    let ratio = layers.map_or(1, |l| l.qty() / sold.pieces);
                    let qty = step.recovered.unwrap_or(step.qty / ratio);
                    let final_basis = step
                        .elsewhere
                        .as_deref()
                        .filter(|l| !l.is_empty())
                        .map(Basis::from_numbers);
                    let price = return_cost(
                        final_basis.as_ref().or(layers),
                        cost,
                        sold.pieces,
                        sold.returned_before,
                        qty,
                    );
                    if step.elsewhere.is_some() {
                        self.elsewhere.push((sold, qty, price));
                    }
                    match layers {
                        Some(basis) if !shop.missing.is_empty() => {
                            early::returned(&shop.missing, basis, sold, step.qty, price)
                        }
                        _ => one(price),
                    }
                }
                None => one(known.map_or(Ok(step.value), |known| scale(known, step.qty))?),
            },
            _ => one(step.right_opening.unwrap_or(step.value)),
        };
        if step.carried.is_some() {
            // The corresponding opening movement on the piece code takes
            // responsibility for subsequent changes to these lines.
            for debt in shop.missing.drain(..) {
                if let Some(line) = debt.line {
                    self.early.remove(&line);
                    self.changed.remove(&line);
                }
            }
        } else if !shop.missing.is_empty() {
            let back = sold.map(|sale| (sale, step.qty));
            early::fill(&mut shop.missing, &mut self.early, arrived.clone(), back)?;
        }
        shop.right.put(&arrived);
        let entered = step.kind == Kind::Entered && step.value > 0 && !step.free;
        if entered || !self.last_in_known {
            // Revaluing stock in another shop must not change what was
            // known to the tills before the late delivery.
            let value = if step.elsewhere.is_some() {
                step.value
            } else {
                arrived.value()
            };
            self.last_in = Some((step.qty, value));
            self.last_in_known = entered;
        }
        Ok(())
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
               AND m.line_id IS NULL AND NOT m.guessed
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
                m.product_id, m.line_id, m.covers_early, m.carried_sales,
                CASE WHEN s.id IS NOT NULL AND (
                    (b.id IS NOT NULL AND (SELECT shop_id FROM sale_returns WHERE id = r.return_id) <> m.shop_id)
                    OR COALESCE(s.stock_product_id,s.product_id) <> m.product_id
                ) THEN COALESCE(c.return_layers,'{{}}') END,
                COALESCE(b.qty, r.qty) * s.units,
                CASE WHEN m.kind='opening' THEN m.ref_id END, m.right_opening_cents
         FROM stock_moves m
         LEFT JOIN broken_checks b ON m.kind = 'count' AND b.id = m.line_id
         LEFT JOIN sale_return_lines r
             ON r.id = CASE m.kind WHEN 'return' THEN m.line_id ELSE b.return_line_id END
         LEFT JOIN sale_lines s
             ON s.id = CASE m.kind WHEN 'sale' THEN m.line_id ELSE r.sale_line_id END
         LEFT JOIN right_costs c ON c.sale_line_id = s.id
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
            _ if found => Kind::Found,
            _ => Kind::Entered,
        },
        ref_id: row.get(3)?,
        line: row.get(15)?,
        qty: row.get(4)?,
        value: row.get(5)?,
        free: row.get(6)?,
        undone: row.get(7)?,
        covers_early: row.get(16)?,
        carried: row.get(17)?,
        elsewhere: row.get(18)?,
        recovered: row.get(19)?,
        conversion: row.get(20)?,
        right_opening: row.get(21)?,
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
        play(db, product, purchase, &mut self.history)?;
        self.history.settle(db, product, purchase, user, date)?;
        self.history
            .reconcile(db, user, date, product, Some(purchase))
    }
}

impl History {
    fn needs_repricing(&self) -> bool {
        self.elsewhere.iter().any(|(sold, qty, value)| {
            self.early.get(&sold.line).is_some_and(|basis| {
                return_cost(
                    Some(basis),
                    sold.booked,
                    sold.pieces,
                    sold.returned_before,
                    *qty,
                ) != *value
            })
        })
    }

    /// A return to its original shop cancels outstanding pieces. A recovery
    /// elsewhere leaves that shortage open. When priced, replay the receiving
    /// shop too, as the recovered piece may already have moved or sold.
    fn settle(
        &mut self,
        db: &Connection,
        product: i64,
        undone: i64,
        user: i64,
        date: &str,
    ) -> ApiResult<bool> {
        let mut changed = self.settle_here(db, product, undone)?;
        if self.prior.is_empty() {
            return Ok(changed);
        }
        // An inspection may have been followed by any number of transfers,
        // sales and returns *before* the link. Replay the old code to price
        // every lot actually handed over, wherever it came to rest.
        db::lock::stock(db, self.prior.iter().copied())?;
        for _ in 0..=self.prior.len() {
            let mut revised = false;
            for &old in &self.prior {
                let history = current(db, old)?;
                if old != product {
                    // Goods of these sales that came back after the link rest on this cost.
                    revised |= save_right_costs(db, &history)?;
                    // A transfer moved value between shops before the link.
                    // The recovery belongs to the shop that inspected the
                    // item, even when another shop holds it today.
                    if history
                        .shops
                        .values()
                        .any(|s| s.right_transfers != s.booked_transfers)
                    {
                        history.reconcile(db, user, date, old, None)?;
                    }
                    revised |= history
                        .changed
                        .keys()
                        .any(|line| !history.early.contains_key(line));
                }
                revised |= history.price_conversions(db)?;
            }
            if !revised {
                break;
            }
            changed = true;
            *self = Self {
                last_void: self.last_void,
                first: self.first,
                ..Self::default()
            };
            play(db, product, undone, self)?;
            self.settle_here(db, product, undone)?;
        }
        Ok(changed)
    }

    fn price_conversions(&self, db: &Connection) -> ApiResult<bool> {
        let mut revised = false;
        for (&(link, shop), lots) in &self.converted {
            let rows: Vec<(i64,i64,i64,i64)> = db.query(
                "SELECT m.id,m.qty,c.units,COALESCE(m.right_opening_cents,m.value_cents)
                 FROM stock_moves m JOIN product_conversions c ON c.id=m.ref_id AND c.base_product_id=m.product_id
                 WHERE m.kind='opening' AND m.ref_id=$1 AND m.shop_id=$2 AND m.qty>0 ORDER BY m.id",
                [link,shop], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            let mut goods = lots.clone();
            for (id, pieces, units, booked) in rows {
                let part = goods.take(pieces / units);
                if part.qty() * units != pieces {
                    return Err(missing());
                }
                if part.value() != booked {
                    db.execute(
                        "UPDATE stock_moves SET right_opening_cents=$2 WHERE id=$1",
                        [id, part.value()],
                    )?;
                    revised = true;
                }
            }
            if !goods.is_empty() {
                return Err(missing());
            }
        }
        Ok(revised)
    }

    fn settle_here(&mut self, db: &Connection, product: i64, undone: i64) -> ApiResult<bool> {
        save_right_costs(db, self)?;
        if !self.needs_repricing() {
            return Ok(false);
        }
        // Recovered goods can be sold or sent back to their first shop.
        // Then the same receipt also changes the cost of that earlier
        // transfer. Reprice until the whole-cent amounts agree, allowing
        // for repeated splits across the same route.
        let attempts = self.elsewhere.len().saturating_mul(i64::BITS as usize);
        for _ in 0..attempts {
            *self = Self {
                last_void: self.last_void,
                first: self.first,
                ..Self::default()
            };
            play(db, product, undone, self)?;
            save_right_costs(db, self)?;
            if !self.needs_repricing() {
                return Ok(true);
            }
        }
        Err(ApiError::internal("unsettled stock across shops"))
    }

    fn reconcile(
        &self,
        db: &Connection,
        user: i64,
        date: &str,
        product: i64,
        purchase: Option<i64>,
    ) -> ApiResult<()> {
        let shops: Vec<i64> = self.shops.keys().copied().collect();
        let mut stock = Stock::lock(db, user, date, &shops, [product])?;
        for (&shop, sums) in &self.shops {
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
                        ref_id: purchase,
                        line: None,
                        adjustment: None,
                    };
                    stock.record(source, product, 0, value);
                }
            }
            stock.replace(shop, product, right.clone())?;
        }
        stock.know(product, self.last_in, self.last_in_known)?;
        stock.save()?;
        let (lines, costs): (Vec<i64>, Vec<i64>) = self.sent_back.iter().unzip();
        if !lines.is_empty() {
            db.execute(
                "UPDATE purchase_return_lines l SET right_cost_cents = c.cost
                 FROM UNNEST($1::BIGINT[], $2::BIGINT[]) AS c(line, cost)
                 WHERE l.id = c.line AND l.right_cost_cents <> c.cost",
                params![lines, costs],
            )?;
        }
        for (transfer, left) in &self.on_the_way {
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

/// A delivery that covers a shortage changes the basis of *future* returns.
/// The stock is still locked. Use the same FIFO calculation as a purchase undo.
pub fn cover(db: &Connection, user: i64, date: &str, product: i64) -> ApiResult<()> {
    let mut history = current(db, product)?;
    if history.settle(db, product, 0, user, date)?
        || history
            .shops
            .values()
            .any(|s| s.booked.1 != s.right.value())
    {
        history.reconcile(db, user, date, product, None)?;
    }
    Ok(())
}

pub fn pack(db: &Connection, product: i64, shop: i64, units: i64) -> ApiResult<String> {
    let history = current(db, product)?;
    let queue = &history.shops.get(&shop).ok_or_else(missing)?.missing;
    let mut prior = history.prior;
    // A code that took over such goods from an older one hands them on at a cost of its own.
    if !prior.is_empty()
        || history
            .elsewhere
            .iter()
            .any(|(sale, _, _)| queue.iter().any(|debt| debt.line == Some(sale.line)))
    {
        prior.insert(product);
    }
    early::pack(queue, &history.early, units, prior)
}

fn current(db: &Connection, product: i64) -> ApiResult<History> {
    let last_void = db.query_one(
        "SELECT COALESCE(MAX(id),0) FROM stock_moves WHERE product_id=$1 AND kind='void'",
        [product],
        |r| r.get(0),
    )?;
    let mut history = History {
        last_void,
        first: first_cost(db, product, 0, last_void)?,
        ..History::default()
    };
    play(db, product, 0, &mut history)?;
    Ok(history)
}

/// Goods returned from now on come back at their right cost.
/// Tells whether any of them is new.
fn save_right_costs(db: &Connection, history: &History) -> ApiResult<bool> {
    let mut news = false;
    let mut updated = history.changed.clone();
    updated.extend(
        history
            .early
            .iter()
            .map(|(&line, layers)| (line, layers.value())),
    );
    let changed: Vec<_> = updated.into_iter().collect();
    for part in changed.chunks(10_000) {
        let (lines, costs): (Vec<i64>, Vec<i64>) = part.iter().copied().unzip();
        let layers: Vec<_> = lines
            .iter()
            .map(|line| {
                let numbers = history
                    .early
                    .get(line)
                    .map(Basis::numbers)
                    .unwrap_or_default();
                let text: Vec<_> = numbers.iter().map(i64::to_string).collect();
                format!("{{{}}}", text.join(","))
            })
            .collect();
        news |= db.execute(
            "INSERT INTO right_costs AS c (sale_line_id, cost_cents, return_layers)
             SELECT line, cost, layers::BIGINT[] FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::TEXT[]) AS x(line,cost,layers)
             ON CONFLICT (sale_line_id) DO UPDATE SET cost_cents = excluded.cost_cents,
                 return_layers = excluded.return_layers
             WHERE (c.cost_cents, c.return_layers) <> (excluded.cost_cents, excluded.return_layers)",
            params![lines, costs, layers],
        )? > 0;
    }
    Ok(news)
}

/// What the books say, for all products.
struct Books {
    early: HashMap<i64, (i64, Vec<i64>)>,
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
            early: HashMap::new(),
            held: BTreeMap::new(),
            known: HashMap::new(),
            on_the_way: HashMap::new(),
            sent_back: HashMap::new(),
        };
        db.stream("SELECT sale_line_id,cost_cents,return_layers FROM right_costs WHERE cardinality(return_layers)>0",(),|row|{
            books.early.insert(row.get(0)?,(row.get(1)?,row.get(2)?));
            Ok(())
        })?;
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
        let mut wrong = history
            .changed
            .keys()
            .filter(|line| !history.early.contains_key(line))
            .count();
        for (&line, basis) in &history.early {
            let actual = self.early.remove(&line);
            // A wholly provisional sale with a single rate needs no override.
            if let Some((amount, numbers)) = actual {
                wrong += usize::from(amount != basis.value() || numbers != basis.numbers());
            } else {
                wrong += usize::from(history.changed.contains_key(&line) || basis.len() > 1);
            }
        }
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
                    m.product_id, m.line_id AS move_line, m.covers_early, m.carried_sales, NULL::BIGINT[], NULL::BIGINT, NULL::BIGINT, NULL::BIGINT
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
    Ok(wrong + books.early.len())
}
