//! Works out what stock really cost once wrongly entered purchases are left out.
//!
//! A mistyped purchase spreads its wrong cost into later sales, returns and transfers,
//! in every shop the goods reached. Undoing it by guesswork leaves some shop with a
//! profit it never made. Instead, the product's whole history is played again without
//! any voided purchase, and only the difference to the books is posted. The movements from
//! before the voided goods came in are left out where the books already have them right.
//!
//! Stock can go below zero, when goods are sold that nobody entered yet. They leave at the
//! latest known cost. When goods come in, the ones already sold take their real cost and the
//! difference is posted that day. Posting and playing again both use `Held` for this.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Connection, OptionalExtension, Params, Row, params};

use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::products::{Source, record_move};

struct Move {
    id: i64,
    product: i64,
    shop: i64,
    kind: Kind,
    ref_id: Option<i64>,
    qty: i64,
    value: i64,
    /// Bought free of charge, so it says nothing about what the goods cost.
    free: bool,
    /// The decision that broken goods were fine, which put them into stock.
    found_good: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sale,
    Return,
    Transfer,
    /// A purchase, opening stock or a count.
    Entered,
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
struct Shop {
    held: Held,
    /// Cost received from other shops minus cost sent to them, since the start of the replay.
    transferred: i64,
}

/// One product's movements played again, from the first one or from a later one on.
#[derive(Default)]
struct History {
    shops: BTreeMap<i64, Shop>,
    /// The right cost of sale lines where the books have another one.
    changed: HashMap<i64, i64>,
    /// Goods on the way, by transfer.
    on_the_way: HashMap<i64, Cost>,
    /// Goods that go straight into the next movement.
    handed_over: Option<i64>,
    /// The latest goods that came in anywhere, free ones only if there are no others.
    last_in: Option<Cost>,
    last_in_known: bool,
    /// The last time a purchase was voided, and the first cost entered before that.
    last_void: i64,
    first: Option<Cost>,
}

/// The sale line that a movement belongs to.
struct Sold {
    line: i64,
    sale: i64,
    product: i64,
    /// The cost in the books.
    booked: i64,
}

/// The return line that a movement belongs to.
struct GivenBack {
    voucher: i64,
    product: i64,
    from: Option<ReturnedLine>,
}

struct ReturnedLine {
    id: i64,
    /// Another code than the returned one when it was sold before its code was linked.
    product: i64,
    pieces: i64,
    /// Pieces that came back earlier.
    before: i64,
    booked: i64,
}

fn missing() -> ApiError {
    ApiError::internal("a stock movement has no voucher line")
}

impl History {
    /// Every shop with a stock record counts, even if only voided goods ever reached it.
    fn new(db: &Connection, product: i64) -> ApiResult<Self> {
        let mut history = Self::default();
        let mut shops = db.prepare_cached("SELECT shop_id FROM stock WHERE product_id = ?1")?;
        for shop in shops.query_map([product], |row| row.get(0))? {
            history.shops.insert(shop?, Shop::default());
        }
        if let Some(last_void) = last_void(db, product)? {
            history.last_void = last_void;
            history.first = db
                .prepare_cached(&format!(
                    "SELECT m.qty, m.value_cents FROM stock_moves m
                     WHERE m.product_id = ?1 AND m.id < ?2 AND {TELLS_COST} ORDER BY m.id LIMIT 1"
                ))?
                .query_row([product, last_void], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
        }
        Ok(history)
    }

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

    /// Takes goods out and returns what they cost.
    fn goods_out(&mut self, step: &Move, next: Option<&Move>) -> ApiResult<i64> {
        let known = self.known_cost(step);
        let shop = self.shops.entry(step.shop).or_default();
        let cost = shop.held.take(-step.qty, || known)?;
        if step.kind == Kind::Transfer {
            shop.transferred -= cost;
            // Extra goods the owner settled as also sent go straight from one shop
            // to the other, past whatever is still on the way.
            if next.is_some_and(|next| step.hands_over_to(next)) {
                self.handed_over = Some(cost);
            } else {
                let goods = self.on_the_way.entry(step.voucher()?).or_default();
                goods.0 -= step.qty;
                goods.1 += cost;
            }
        }
        Ok(cost)
    }

    fn goods_in(&mut self, step: &Move, given_back: Option<GivenBack>) -> ApiResult<()> {
        let known = self.known_cost(step);
        let shop = self.shops.entry(step.shop).or_default();
        let value = match step.kind {
            Kind::Transfer => {
                let cost = if let Some(cost) = self.handed_over.take() {
                    cost
                } else {
                    let goods = self.on_the_way.entry(step.voucher()?).or_default();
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
            Kind::Return => match given_back.ok_or_else(missing)?.from {
                // Sold before the code was linked, so the sale is in another history.
                Some(line) if line.product != step.product => step.value,
                Some(line) => {
                    let cost = self.changed.get(&line.id).copied().unwrap_or(line.booked);
                    money::share(cost, line.before + step.qty, line.pieces)
                        - money::share(cost, line.before, line.pieces)
                }
                None if shop.held.qty > 0 => scale((shop.held.qty, shop.held.value), step.qty)?,
                None => known.map_or(Ok(step.value), |known| scale(known, step.qty))?,
            },
            Kind::Sale | Kind::Entered => step.value,
        };
        shop.held.put(step.qty, value);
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

    /// True when the next movement takes in exactly what this one sent.
    fn hands_over_to(&self, next: &Self) -> bool {
        next.kind == self.kind
            && next.product == self.product
            && next.ref_id == self.ref_id
            && next.qty == -self.qty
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

/// True for a movement of a purchase that was voided.
const UNDONE: &str = "(m.kind = 'purchase' AND EXISTS (SELECT 1 FROM purchases p
    WHERE p.id = m.ref_id AND p.voided))";

/// True for goods that came in at a cost someone entered.
const TELLS_COST: &str = "(m.kind IN ('purchase', 'opening', 'count') AND m.qty > 0
    AND m.value_cents > 0 AND NOT EXISTS (SELECT 1 FROM broken_checks c WHERE c.move_id = m.id)
    AND NOT (m.kind = 'purchase' AND (
        EXISTS (SELECT 1 FROM purchases p WHERE p.id = m.ref_id AND p.voided)
        OR NOT EXISTS (SELECT 1 FROM purchase_lines l WHERE l.purchase_id = m.ref_id
            AND COALESCE(l.stock_product_id, l.product_id) = m.product_id
            AND l.amount_cents > 0))))";

/// What to play again: `?1` is a product and `?2` its first movement, or else everything.
struct Scope {
    moves: &'static str,
    sold: &'static str,
    given_back: &'static str,
}

const EVERYTHING: Scope = Scope {
    moves: "1",
    sold: "1",
    given_back: "1",
};

const ONE_PRODUCT: Scope = Scope {
    moves: "m.product_id = ?1 AND m.id >= ?2",
    sold: "COALESCE(stock_product_id, product_id) = ?1 AND sale_id IN
        (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND id >= ?2 AND kind = 'sale')",
    given_back: "COALESCE(r.stock_product_id, r.product_id) = ?1 AND r.return_id IN
        (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND id >= ?2 AND kind = 'return')",
};

/// Plays movements again without voided purchases, one after the other, into `histories`.
///
/// Voucher lines are saved in the same order as their movements, so the vouchers are read
/// alongside. That way everything is read once, and little of it is held in memory.
fn play(
    db: &Connection,
    scope: &Scope,
    which: impl Params + Copy,
    histories: &mut HashMap<i64, History>,
) -> ApiResult<()> {
    let mut sold = db.prepare_cached(&format!(
        "SELECT id, sale_id, COALESCE(stock_product_id, product_id),
                COALESCE(right_cost_cents, cost_cents)
         FROM sale_lines WHERE {} ORDER BY id",
        scope.sold
    ))?;
    let mut sold = sold.query_map(which, |row| {
        Ok(Sold {
            line: row.get(0)?,
            sale: row.get(1)?,
            product: row.get(2)?,
            booked: row.get(3)?,
        })
    })?;
    let mut given_back = db.prepare_cached(&format!(
        "SELECT r.return_id, COALESCE(r.stock_product_id, r.product_id), s.id,
                COALESCE(s.stock_product_id, s.product_id), s.qty * s.units,
                s.units * (SELECT COALESCE(SUM(e.qty), 0) FROM sale_return_lines e
                           WHERE e.sale_line_id = s.id AND e.id < r.id),
                COALESCE(s.right_cost_cents, s.cost_cents)
         FROM sale_return_lines r LEFT JOIN sale_lines s ON s.id = r.sale_line_id
         WHERE NOT r.broken AND {} ORDER BY r.id",
        scope.given_back
    ))?;
    let mut given_back = given_back.query_map(which, given_back_row)?;
    let mut moves = db.prepare_cached(&format!(
        "SELECT m.id, m.product_id, m.shop_id, m.kind, m.ref_id, m.qty, m.value_cents, {FREE},
                CASE m.kind WHEN 'count' THEN (SELECT c.id FROM broken_checks c WHERE c.move_id = m.id) END
         FROM stock_moves m
         WHERE {} AND m.qty <> 0 AND m.kind <> 'void' AND NOT {UNDONE} ORDER BY m.id",
        scope.moves
    ))?;
    let mut moves = moves.query_map(which, move_row)?.peekable();

    while let Some(mut step) = moves.next().transpose()? {
        let history = histories.get_mut(&step.product).ok_or_else(missing)?;
        if step.qty > 0 {
            let line = match step.kind {
                Kind::Entered if let Some(check) = step.found_good => {
                    // Like a return, at what the sale cost by now.
                    step.kind = Kind::Return;
                    Some(found_good(db, check)?)
                }
                Kind::Return => given_back.next().transpose()?.filter(|line| {
                    Some(line.voucher) == step.ref_id && line.product == step.product
                }),
                _ => None,
            };
            history.goods_in(&step, line)?;
            continue;
        }
        // An error there comes up when its turn comes.
        let next = moves.peek().and_then(|next| next.as_ref().ok());
        let cost = history.goods_out(&step, next)?;
        if step.kind == Kind::Sale {
            let line = sold
                .next()
                .transpose()?
                .filter(|line| Some(line.sale) == step.ref_id && line.product == step.product)
                .ok_or_else(missing)?;
            if line.booked != cost {
                history.changed.insert(line.line, cost);
            }
        }
    }
    Ok(())
}

fn found_good(db: &Connection, check: i64) -> ApiResult<GivenBack> {
    Ok(db
        .prepare_cached(
            "SELECT r.return_id, COALESCE(r.stock_product_id, r.product_id), s.id,
                    COALESCE(s.stock_product_id, s.product_id), s.qty * s.units,
                    s.units * ((SELECT COALESCE(SUM(e.qty), 0) FROM sale_return_lines e
                                WHERE e.sale_line_id = s.id AND e.id < r.id)
                             + (SELECT COALESCE(SUM(b.qty), 0) FROM broken_checks b
                                WHERE b.return_line_id = r.id AND b.id < c.id)),
                    COALESCE(s.right_cost_cents, s.cost_cents)
             FROM broken_checks c JOIN sale_return_lines r ON r.id = c.return_line_id
             LEFT JOIN sale_lines s ON s.id = r.sale_line_id WHERE c.id = ?1",
        )?
        .query_row([check], given_back_row)?)
}

fn move_row(row: &Row) -> rusqlite::Result<Move> {
    Ok(Move {
        id: row.get(0)?,
        product: row.get(1)?,
        shop: row.get(2)?,
        kind: match row.get_ref(3)?.as_str()? {
            "sale" => Kind::Sale,
            "return" => Kind::Return,
            "transfer" => Kind::Transfer,
            _ => Kind::Entered,
        },
        ref_id: row.get(4)?,
        qty: row.get(5)?,
        value: row.get(6)?,
        free: row.get(7)?,
        found_good: row.get(8)?,
    })
}

fn given_back_row(row: &Row) -> rusqlite::Result<GivenBack> {
    let from = match row.get(2)? {
        Some(id) => Some(ReturnedLine {
            id,
            product: row.get(3)?,
            pieces: row.get(4)?,
            before: row.get(5)?,
            booked: row.get(6)?,
        }),
        None => None,
    };
    Ok(GivenBack {
        voucher: row.get(0)?,
        product: row.get(1)?,
        from,
    })
}

/// Finds the movement from which a product must be played again now that `purchase` is
/// voided. Until then the books are right as they are. 0 means from the very beginning.
fn first_affected(db: &Connection, product: i64, purchase: i64) -> ApiResult<i64> {
    let one = |sql: &str, values: &[i64]| -> ApiResult<Option<i64>> {
        Ok(db
            .prepare_cached(sql)?
            .query_row(rusqlite::params_from_iter(values), |row| row.get(0))
            .optional()?
            .flatten())
    };
    // While no cost is known, a later void can change what earlier sales are taken to cost.
    let starts_known = db
        .prepare_cached(&format!(
            "SELECT {TELLS_COST} FROM stock_moves m WHERE m.product_id = ?1 AND m.qty <> 0
             AND m.kind <> 'void' AND NOT {UNDONE} ORDER BY m.id LIMIT 1"
        ))?
        .query_row([product], |row| row.get(0))
        .optional()?
        .unwrap_or(false);
    if !starts_known {
        return Ok(0);
    }
    let Some(mut before) = one(
        "SELECT MIN(id) FROM stock_moves WHERE kind = 'purchase' AND ref_id = ?1 AND product_id = ?2",
        &[purchase, product],
    )?
    else {
        return Ok(0);
    };
    loop {
        // The latest cost is known again right after goods that came in at an entered cost.
        let Some(start) = one(
            &format!(
                "SELECT m.id FROM stock_moves m WHERE m.product_id = ?1 AND m.id < ?2
                 AND {TELLS_COST} ORDER BY m.id DESC LIMIT 1"
            ),
            &[product, before],
        )?
        else {
            return Ok(0);
        };
        // A void since then may have corrected something from before.
        let voided = one(
            "SELECT MIN(p.id) FROM stock_moves v JOIN stock_moves p
                 ON p.kind = 'purchase' AND p.ref_id = v.ref_id AND p.product_id = v.product_id
             WHERE v.product_id = ?1 AND v.kind = 'void' AND v.id > ?2 AND p.id < ?2",
            &[product, start],
        )?;
        // So may one while goods were on the way that arrive later on.
        let sent = one(
            "SELECT MIN(o.id) FROM stock_moves o
             WHERE o.kind = 'transfer' AND o.product_id = ?1 AND o.id < ?2 AND o.ref_id IN
                 (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND id >= ?2 AND kind = 'transfer')
               AND EXISTS (SELECT 1 FROM stock_moves v WHERE v.product_id = ?1 AND v.kind = 'void'
                           AND v.id > o.id AND v.id < ?2)",
            &[product, start],
        )?;
        match voided.into_iter().chain(sent).min() {
            Some(earlier) => before = earlier,
            None => return Ok(start),
        }
    }
}

/// What the books say has moved at a shop since the start of a replay.
#[derive(Default)]
struct Booked {
    held: Held,
    transferred: i64,
}

/// Brings the books in line with the replayed history after a purchase was voided, which
/// `source` names. The profit difference lands in the shop that sold the goods.
pub fn correct(db: &Connection, source: Source, product: i64) -> ApiResult<()> {
    let start = match source.ref_id {
        Some(purchase) => first_affected(db, product, purchase)?,
        None => 0,
    };
    let mut booked: BTreeMap<i64, Booked> = BTreeMap::new();
    let mut sums = db.prepare_cached(
        "SELECT shop_id, SUM(qty), SUM(value_cents),
                COALESCE(SUM(value_cents) FILTER (WHERE kind IN ('transfer', 'transfer_correction')), 0)
         FROM stock_moves WHERE product_id = ?1 AND id >= ?2 GROUP BY shop_id",
    )?;
    let mut sums = sums.query([product, start])?;
    while let Some(row) = sums.next()? {
        let held = Held {
            qty: row.get(1)?,
            value: row.get(2)?,
        };
        let transferred = row.get(3)?;
        booked.insert(row.get(0)?, Booked { held, transferred });
    }
    let mut history = History::new(db, product)?;
    if start > 0 {
        pick_up(db, source, product, start, &mut booked, &mut history)?;
    }
    let mut histories = HashMap::from([(product, history)]);
    play(db, &ONE_PRODUCT, [product, start], &mut histories)?;
    let history = histories.remove(&product).ok_or_else(missing)?;

    for (&shop, right) in &history.shops {
        let books = booked.remove(&shop).unwrap_or_default();
        if books.held.qty != right.held.qty {
            return Err(ApiError::internal("replayed stock does not match"));
        }
        let on_transfers = right.transferred - books.transferred;
        for (kind, value) in [
            ("transfer_correction", on_transfers),
            (
                "correction",
                right.held.value - books.held.value - on_transfers,
            ),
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
    for (line, cost) in &history.changed {
        db.prepare_cached("UPDATE sale_lines SET right_cost_cents = ?2 WHERE id = ?1")?
            .execute([line, cost])?;
    }
    #[cfg(debug_assertions)]
    if start > 0 {
        let mut whole = HashMap::from([(product, History::new(db, product)?)]);
        play(db, &ONE_PRODUCT, [product, 0], &mut whole)?;
        assert_eq!(differences(db, product, &whole[&product])?, 0);
    }
    Ok(())
}

/// Sets `history` to how things stood just before the movement `start`, and adds what each
/// shop held then to `booked`.
fn pick_up(
    db: &Connection,
    source: Source,
    product: i64,
    start: i64,
    booked: &mut BTreeMap<i64, Booked>,
    history: &mut History,
) -> ApiResult<()> {
    // The stock table does not have the undone purchase yet, but the movements do.
    let undone: Held = db
        .prepare_cached(
            "SELECT SUM(qty), SUM(value_cents) FROM stock_moves
             WHERE kind = 'void' AND ref_id = ?1 AND product_id = ?2",
        )?
        .query_row(params![source.ref_id, product], |row| {
            Ok(Held {
                qty: row.get(0)?,
                value: row.get(1)?,
            })
        })?;
    for (&shop, right) in &mut history.shops {
        let books = booked.entry(shop).or_default();
        let mut now: Held = db
            .prepare_cached(
                "SELECT qty, value_cents FROM stock WHERE shop_id = ?1 AND product_id = ?2",
            )?
            .query_row([shop, product], |row| {
                Ok(Held {
                    qty: row.get(0)?,
                    value: row.get(1)?,
                })
            })?;
        if shop == source.shop {
            now.qty += undone.qty;
            now.value += undone.value;
        }
        right.held = Held {
            qty: now.qty - books.held.qty,
            value: now.value - books.held.value,
        };
        books.held = now;
    }
    let mut on_the_way = db.prepare_cached(
        "SELECT ref_id, -SUM(qty), -SUM(value_cents) FROM stock_moves
         WHERE kind = 'transfer' AND product_id = ?1 AND id < ?2 AND ref_id IN
             (SELECT ref_id FROM stock_moves WHERE product_id = ?1 AND id >= ?2 AND kind = 'transfer')
         GROUP BY ref_id",
    )?;
    let mut on_the_way = on_the_way.query([product, start])?;
    while let Some(row) = on_the_way.next()? {
        history
            .on_the_way
            .insert(row.get(0)?, (row.get(1)?, row.get(2)?));
    }
    Ok(())
}

/// How many values in the books differ from what the history gives.
pub fn disagreements(db: &Connection) -> ApiResult<usize> {
    let products: Vec<i64> = db
        .prepare("SELECT DISTINCT product_id FROM stock_moves")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut histories = HashMap::with_capacity(products.len());
    for &product in &products {
        histories.insert(product, History::new(db, product)?);
    }
    let readable = play(db, &EVERYTHING, [], &mut histories).is_ok();
    let mut wrong = 0;
    for &product in &products {
        if !readable {
            // Some voucher does not fit its movements. One by one, the others can still be told.
            histories.insert(product, History::new(db, product)?);
            if play(db, &ONE_PRODUCT, [product, 0], &mut histories).is_err() {
                wrong += 1;
                continue;
            }
        }
        wrong += differences(db, product, &histories[&product])?;
    }
    Ok(wrong)
}

/// How many values in the books of one product differ from its history.
fn differences(db: &Connection, product: i64, history: &History) -> ApiResult<usize> {
    let mut wrong = history.changed.len();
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
    let mut lines = db.prepare_cached(
        "SELECT transfer_id, left_qty, left_cents FROM transfer_lines
         WHERE product_id = ?1 AND left_qty > 0",
    )?;
    let mut lines = lines.query([product])?;
    while let Some(row) = lines.next()? {
        let left = (row.get(1)?, row.get(2)?);
        wrong += usize::from(history.on_the_way.get(&row.get(0)?) != Some(&left));
    }
    Ok(wrong)
}
