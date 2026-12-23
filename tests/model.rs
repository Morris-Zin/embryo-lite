//! Random operations against the server, checked against a separate in-memory model.
//! The model is written from the business rules and shares no code with `src/`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

/// 2020 reaches a shortage with no entered cost anywhere, 13 extra goods that never had a cost.
const SEEDS: [u64; 6] = [1, 13, 42, 1234, 2020, 987_654_321];
const STEPS: usize = 400;
const FULL_CHECK_EVERY: usize = 80;
const SHOPS: usize = 3;
/// Stock units in one purchase unit, per product.
const UNITS: [i64; 5] = [1, 3, 1, 7, 1];
const PRICES: [i64; 6] = [97, 101, 1_009, 7_919, 10_007, 99_991];
const MISSING: i64 = 999_999;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }

    /// Mostly recent entries, sometimes any.
    fn index(&mut self, len: usize) -> usize {
        if self.chance(60) {
            len - 1 - self.below(len.min(4))
        } else {
            self.below(len)
        }
    }
}

#[derive(Clone)]
struct Line {
    id: i64,
    product: usize,
    qty: i64,
    amount: i64,
    cost: i64,
    returned: i64,
    /// A void has changed the cost since the sale.
    recosted: bool,
}

#[derive(Clone)]
struct Sale {
    id: i64,
    shop: usize,
    /// Made out to the customer who buys on credit.
    named: bool,
    lines: Vec<Line>,
    total: i64,
    returned: i64,
    paid: i64,
}

impl Sale {
    fn due(&self) -> i64 {
        self.total - self.returned - self.paid
    }
}

/// `added` holds product, stock quantity and landed value of each line.
#[derive(Clone)]
struct Purchase {
    id: i64,
    shop: usize,
    added: Vec<(usize, i64, i64)>,
    voided: bool,
}

#[derive(Clone)]
struct Expense {
    id: i64,
    shop: usize,
    amount: i64,
    voided: bool,
}

#[derive(Clone, Default)]
struct Totals {
    vouchers: i64,
    sales: i64,
    returns: i64,
    received: i64,
    refunded: i64,
    cost: i64,
    counts: i64,
    corrections: i64,
}

/// One product on a transfer.
#[derive(Clone)]
struct Carried {
    product: usize,
    sent: i64,
    counted: Option<i64>,
    /// Units that have reached the receiver.
    received: i64,
    /// Extra units put down to miscounting.
    ignored: i64,
    /// Quantity and value still on the way.
    way: (i64, i64),
    /// A void has changed the value of what is on the way.
    recosted: bool,
    /// How many counts have named this product.
    counts: u32,
    /// Some of it was settled as lost.
    lost: bool,
    /// A recount has taken back units put down to miscounting.
    shrunk: bool,
}

impl Carried {
    fn new(product: usize, sent: i64, value: i64) -> Self {
        Self {
            product,
            sent,
            counted: None,
            received: 0,
            ignored: 0,
            way: (sent, value),
            recosted: false,
            counts: 0,
            lost: false,
            shrunk: false,
        }
    }

    /// Units counted that neither arrived nor were explained.
    fn claimed(&self) -> i64 {
        (self.counted.unwrap_or(0) - self.received - self.ignored).max(0)
    }

    /// Claimed beyond what is on the way.
    fn extra(&self) -> i64 {
        (self.claimed() - self.way.0).max(0)
    }

    /// On the way and not claimed.
    fn missing(&self) -> i64 {
        (self.way.0 - self.claimed()).max(0)
    }

    /// A count too high keeps the goods on the way.
    fn is_held(&self) -> bool {
        self.way.0 > 0 && self.extra() > 0
    }

    fn is_uncounted(&self) -> bool {
        self.way.0 > 0 && self.counted.is_none()
    }

    fn is_open(&self) -> bool {
        self.way.0 > 0 || self.extra() > 0
    }
}

#[derive(Clone)]
struct Transfer {
    id: i64,
    from: usize,
    to: usize,
    lines: Vec<Carried>,
}

impl Transfer {
    fn status(&self) -> &'static str {
        if self.lines.iter().any(Carried::is_uncounted) {
            "on_the_way"
        } else if self.lines.iter().any(Carried::is_open) {
            "different"
        } else {
            "done"
        }
    }

    fn recounted(&self) -> bool {
        self.lines.iter().any(|line| line.counts > 1)
    }

    fn line_of(&self, product: usize) -> Option<usize> {
        self.lines.iter().position(|line| line.product == product)
    }
}

/// How the owner explains a difference.
#[derive(Clone, Copy, Debug)]
enum Fate {
    BackToSender,
    LostBySender,
    LostByReceiver,
    AlsoSent,
    Found,
    Miscounted,
}

const FATES: [Fate; 6] = [
    Fate::BackToSender,
    Fate::LostBySender,
    Fate::LostByReceiver,
    Fate::AlsoSent,
    Fate::Found,
    Fate::Miscounted,
];

impl Fate {
    fn name(self) -> &'static str {
        match self {
            Fate::BackToSender => "back_to_sender",
            Fate::LostBySender => "lost_by_sender",
            Fate::LostByReceiver => "lost_by_receiver",
            Fate::AlsoSent => "also_sent",
            Fate::Found => "found",
            Fate::Miscounted => "miscounted",
        }
    }

    fn is_for_missing(self) -> bool {
        !matches!(self, Fate::AlsoSent | Fate::Found | Fate::Miscounted)
    }
}

/// One stock movement of a product, kept so that history can be replayed.
#[derive(Clone, Copy)]
struct Move {
    shop: usize,
    qty: i64,
    kind: Kind,
    /// Value as booked at the time.
    booked: i64,
    /// Value as the last replay found it.
    value: i64,
}

#[derive(Clone, Copy)]
enum Kind {
    /// Purchase index.
    Bought(usize),
    /// Opening stock, a positive count, or goods found again.
    Added,
    Removed,
    /// Onto the way, by transfer index.
    Sent(usize),
    /// Off the way into this shop, by transfer index.
    Arrived(usize),
    /// Straight to this shop: extra goods the owner says were also sent.
    Direct(usize),
    /// Sale index and line index.
    Sold((usize, usize)),
    Returned((usize, usize)),
    /// Returned without its sale.
    Loose,
}

impl Move {
    fn has_entered_cost(&self) -> bool {
        matches!(self.kind, Kind::Bought(_) | Kind::Added)
    }

    /// Whether goods arrive somewhere.
    fn is_inflow(&self) -> bool {
        !matches!(self.kind, Kind::Removed | Kind::Sold(_) | Kind::Sent(_))
    }
}

/// One shop's stock of one product during a replay.
#[derive(Clone, Copy, Default)]
struct Held {
    qty: i64,
    value: i64,
    /// Units that left before an entered cost brought them in.
    borrowed: i64,
    /// Quantity and value that price the borrowed units.
    rate: (i64, i64),
}

/// The history of one product played again. Voided purchases are not in `moves`.
///
/// A replay is made only while a purchase is voided, so every movement was recorded before the
/// last void: all of them may price borrowed units, and those are given back at the end.
#[derive(Default)]
struct Replay {
    held: [Held; SHOPS],
    /// Quantity and value of the latest inflow.
    latest: Option<(i64, i64)>,
    /// The right value of each movement.
    values: Vec<i64>,
    /// Net value received by transfer.
    moved: [i64; SHOPS],
    /// Quantity and value on the way, by transfer index.
    way: BTreeMap<usize, (i64, i64)>,
    /// Cost, quantity sold and quantity returned of each sale line.
    lines: BTreeMap<(usize, usize), (i64, i64, i64)>,
    noted: BTreeSet<&'static str>,
}

impl Replay {
    fn of(moves: &[Move]) -> Self {
        let mut replay = Self::default();
        for (i, step) in moves.iter().enumerate() {
            let (shop, qty) = (step.shop, step.qty);
            let value = match step.kind {
                Kind::Bought(_) | Kind::Added => {
                    replay.enter(shop, qty, step.booked);
                    step.booked
                }
                Kind::Removed => replay.take(moves, i),
                Kind::Sent(transfer) => {
                    let cost = replay.take(moves, i);
                    let way = replay.way.entry(transfer).or_default();
                    *way = (way.0 + qty, way.1 + cost);
                    replay.moved[shop] -= cost;
                    cost
                }
                Kind::Arrived(transfer) => {
                    let way = replay.way.get_mut(&transfer).unwrap();
                    let value = way.1 * qty / way.0;
                    *way = (way.0 - qty, way.1 - value);
                    replay.add(shop, qty, value);
                    replay.moved[shop] += value;
                    value
                }
                Kind::Direct(to) => {
                    let cost = replay.take(moves, i);
                    replay.add(to, qty, cost);
                    replay.moved[shop] -= cost;
                    replay.moved[to] += cost;
                    cost
                }
                Kind::Sold(line) => {
                    let cost = replay.take(moves, i);
                    replay.lines.insert(line, (cost, qty, 0));
                    cost
                }
                Kind::Returned(line) => {
                    let (cost, sold, back) = replay.lines.get_mut(&line).unwrap();
                    let value = *cost * (*back + qty) / *sold - *cost * *back / *sold;
                    *back += qty;
                    replay.add(shop, qty, value);
                    value
                }
                Kind::Loose => {
                    let value = replay.loose_cost(moves, i);
                    replay.add(shop, qty, value);
                    value
                }
            };
            if step.is_inflow() {
                replay.latest = Some((qty, value));
            }
            replay.values.push(value);
        }
        replay.give_back();
        replay
    }

    /// Goods with an entered cost first repay what the shop borrowed.
    fn enter(&mut self, shop: usize, qty: i64, value: i64) {
        let held = &mut self.held[shop];
        let repaid = held.borrowed.min(qty);
        if repaid > 0 {
            self.noted
                .insert("borrowed goods repaid by an entered cost");
        }
        held.borrowed -= repaid;
        held.qty += qty - repaid;
        held.value += value - value * repaid / qty;
    }

    /// Transfers and returns never repay.
    fn add(&mut self, shop: usize, qty: i64, value: i64) {
        let held = &mut self.held[shop];
        if held.borrowed > 0 {
            self.noted
                .insert("transfer or return into a shop that borrowed");
        }
        held.qty += qty;
        held.value += value;
    }

    /// Cost of the goods that movement `i` takes out, borrowing what is missing.
    fn take(&mut self, moves: &[Move], i: usize) -> i64 {
        let Move {
            shop, qty, booked, ..
        } = moves[i];
        let mut held = self.held[shop];
        if held.qty < qty {
            self.noted.insert("shop borrowed goods");
            if held.borrowed == 0 {
                held.rate = self.entered_cost(moves, i).unwrap_or_else(|| {
                    self.noted.insert("borrowed at the booked cost");
                    (qty, booked)
                });
            }
            let missing = qty - held.qty;
            held.qty += missing;
            held.value += held.rate.1 * missing / held.rate.0;
            held.borrowed += missing;
        }
        let cost = held.value * qty / held.qty;
        held.qty -= qty;
        held.value -= cost;
        self.held[shop] = held;
        cost
    }

    /// Quantity and value of the entered cost that stands in for movement `i`.
    fn entered_cost(&mut self, moves: &[Move], i: usize) -> Option<(i64, i64)> {
        let shop = moves[i].shop;
        let (before, after) = (&moves[..i], &moves[i + 1..]);
        let entered = |m: &&Move| m.has_entered_cost();
        let (found, source) = if let Some(m) = after.iter().filter(entered).find(|m| m.shop == shop)
        {
            (m, "cost from a later entry in the shop")
        } else if let Some(m) = after.iter().find(entered) {
            (m, "cost from a later entry in another shop")
        } else {
            (before.iter().rfind(entered)?, "cost from an earlier entry")
        };
        self.noted.insert(source);
        Some((found.qty, found.booked))
    }

    fn loose_cost(&mut self, moves: &[Move], i: usize) -> i64 {
        let Move {
            shop, qty, booked, ..
        } = moves[i];
        let held = self.held[shop];
        let value = match self.latest {
            _ if held.qty > 0 => held.value * qty / held.qty,
            Some((units, value)) => value * qty / units,
            None => {
                self.noted.insert("loose return replayed before any inflow");
                let found = self.entered_cost(moves, i);
                found.map_or(booked, |(units, value)| value * qty / units)
            }
        };
        if value != booked {
            self.noted.insert("void re-costing a loose return");
        }
        value
    }

    fn give_back(&mut self) {
        for held in &mut self.held {
            if held.borrowed > 0 {
                self.noted.insert("borrowed goods given back at the void");
                held.value -= held.value * held.borrowed / held.qty;
                held.qty -= held.borrowed;
                held.borrowed = 0;
            }
        }
    }
}

#[derive(Debug)]
enum Op {
    /// Lines of (product, quantity, unit price), money paid, whether a customer is named.
    Sale(Vec<(usize, i64, i64)>, i64, bool),
    /// Sale index and amount.
    Receipt(usize, i64),
    /// Sale index and lines of (sale line index, quantity).
    Return(usize, Vec<(usize, i64)>),
    /// Lines of (product, purchase quantity, unit price), and freight.
    Purchase(Vec<(usize, i64, i64)>, i64),
    VoidPurchase(usize),
    Expense(i64),
    VoidExpense(usize),
    /// Product, quantity change, unit cost, and whether it is a count.
    Adjust(usize, i64, i64, bool),
    /// Receiving shop and lines of (product, quantity, requested quantity).
    Transfer(usize, Vec<(usize, i64, Option<i64>)>),
    /// Transfer index and lines of (product, quantity counted).
    Count(usize, Vec<(usize, i64)>),
    /// Transfer index and lines of (product, quantity, explanation).
    Settle(usize, Vec<(usize, i64, Fate)>),
    /// A return without its sale: lines of (product, quantity, unit price), and whether it is by
    /// the customer who buys on credit.
    Loose(Vec<(usize, i64, i64)>, bool),
}

impl Op {
    fn kind(&self) -> &'static str {
        match self {
            Op::Sale(..) => "sale",
            Op::Receipt(..) => "receipt",
            Op::Return(..) => "return",
            Op::Purchase(..) => "purchase",
            Op::VoidPurchase(_) => "void purchase",
            Op::Expense(_) => "expense",
            Op::VoidExpense(_) => "void expense",
            Op::Adjust(.., true) => "count",
            Op::Adjust(.., false) => "opening",
            Op::Transfer(..) => "transfer",
            Op::Count(..) => "transfer count",
            Op::Settle(..) => "settlement",
            Op::Loose(..) => "loose return",
        }
    }
}

/// Each refusal lists every rule the request breaks; the server may name any one of them.
type Outcome = Result<Value, Vec<&'static str>>;

#[derive(Clone, Default)]
struct Model {
    /// Quantity and total value of each (shop, product).
    stock: [[(i64, i64); UNITS.len()]; SHOPS],
    sales: Vec<Sale>,
    purchases: Vec<Purchase>,
    expenses: Vec<Expense>,
    transfers: Vec<Transfer>,
    totals: [Totals; SHOPS],
    /// Movements of each product, and the value each shop has booked as received by transfer.
    log: [Vec<Move>; UNITS.len()],
    moved: [[i64; UNITS.len()]; SHOPS],
    /// Rare situations the accepted operations have reached.
    noted: BTreeSet<&'static str>,
}

impl Model {
    fn put(&mut self, shop: usize, product: usize, qty: i64, value: i64) {
        let held = &mut self.stock[shop][product];
        *held = (held.0 + qty, held.1 + value);
    }

    fn record(&mut self, shop: usize, product: usize, qty: i64, kind: Kind, booked: i64) {
        let value = booked;
        self.log[product].push(Move {
            shop,
            qty,
            kind,
            booked,
            value,
        });
    }

    fn is_voided(&self, step: &Move) -> bool {
        matches!(step.kind, Kind::Bought(p) if self.purchases[p].voided)
    }

    /// Value of goods coming into a shop with no price of their own, and whether the shop's
    /// stock gave it. `None` if the product never came in anywhere.
    fn current_value(&self, shop: usize, product: usize, qty: i64) -> Option<(i64, bool)> {
        let (held, value) = self.stock[shop][product];
        if held > 0 {
            return Some((value * qty / held, true));
        }
        let mut inflows = self.log[product].iter().rev().filter(|m| m.is_inflow());
        let latest = inflows.find(|m| !self.is_voided(m))?;
        Some((latest.value * qty / latest.qty, false))
    }

    /// Cost of goods coming back without their sale, or `None` if they never had one.
    fn loose_cost(&mut self, shop: usize, product: usize, qty: i64) -> Option<i64> {
        let (cost, held) = self.current_value(shop, product, qty)?;
        self.noted.insert(if held {
            "loose return of goods the shop holds"
        } else {
            "loose return of goods the shop has none of"
        });
        Some(cost)
    }

    /// Units of each product that a purchase brought in, with their entered value.
    fn brought(&self, index: usize) -> BTreeMap<usize, (i64, i64)> {
        let mut sums = BTreeMap::<usize, (i64, i64)>::new();
        for &(product, qty, value) in &self.purchases[index].added {
            let sum = sums.entry(product).or_default();
            *sum = (sum.0 + qty, sum.1 + value);
        }
        sums
    }

    fn holds_all_of(&self, index: usize) -> bool {
        let shop = self.purchases[index].shop;
        self.brought(index)
            .iter()
            .all(|(&product, &(qty, _))| self.stock[shop][product].0 >= qty)
    }

    /// Re-costs every shop's stock of one product on the purchase just voided.
    fn recost(&mut self, index: usize, product: usize, removed: (i64, i64)) {
        let at = self.purchases[index].shop;
        let mut kept = Vec::new();
        let mut moves = Vec::new();
        for (i, step) in self.log[product].iter().enumerate() {
            if !self.is_voided(step) {
                kept.push(i);
                moves.push(*step);
            } else if !matches!(step.kind, Kind::Bought(p) if p == index) {
                self.noted.insert("second void of a product");
            }
        }
        let replay = Replay::of(&moves);
        for (&i, &value) in kept.iter().zip(&replay.values) {
            self.log[product][i].value = value;
        }
        self.put(at, product, -removed.0, -removed.1);
        for shop in 0..SHOPS {
            let (held, value) = self.stock[shop][product];
            let Held {
                qty: again,
                value: worth,
                ..
            } = replay.held[shop];
            assert_eq!(again, held, "the replay lost track of the quantity");
            let transferred = replay.moved[shop] - self.moved[shop][product];
            if transferred != 0 {
                self.noted.insert("void re-costing a transfer");
            }
            self.totals[shop].corrections += worth - value - transferred;
            self.stock[shop][product].1 = worth;
            self.moved[shop][product] = replay.moved[shop];
        }
        for (index, transfer) in self.transfers.iter_mut().enumerate() {
            for line in transfer.lines.iter_mut().filter(|l| l.product == product) {
                let (qty, value) = replay.way.get(&index).copied().unwrap_or_default();
                assert_eq!(qty, line.way.0, "the replay lost track of goods on the way");
                if qty > 0 {
                    self.noted.insert("void while goods are on the way");
                }
                if value != line.way.1 {
                    self.noted.insert("void re-costing goods on the way");
                    line.way.1 = value;
                    line.recosted = true;
                }
            }
        }
        for ((sale, line), (cost, ..)) in replay.lines {
            let line = &mut self.sales[sale].lines[line];
            line.recosted |= line.cost != cost;
            line.cost = cost;
        }
        self.noted.extend(replay.noted);
    }

    /// Cost of the goods taken out, or `None` if the shop holds too few.
    fn take(&mut self, shop: usize, product: usize, qty: i64) -> Option<i64> {
        let (held, value) = self.stock[shop][product];
        let cost = (qty <= held).then(|| value * qty / held)?;
        self.put(shop, product, -qty, -cost);
        Some(cost)
    }

    /// Units leave the way for `shop`, with their share of its value.
    fn arrive(&mut self, transfer: usize, line: usize, shop: usize, qty: i64) {
        let carried = &mut self.transfers[transfer].lines[line];
        let (left, worth) = carried.way;
        let (product, value) = (carried.product, worth * qty / left);
        carried.way = (left - qty, worth - value);
        if carried.recosted {
            self.noted.insert("arrival of goods re-costed on the way");
        }
        self.put(shop, product, qty, value);
        self.moved[shop][product] += value;
        self.record(shop, product, qty, Kind::Arrived(transfer), value);
    }

    /// The claimed units reach the receiver, unless the count claims more than is on the way.
    fn let_in(&mut self, transfer: usize, line: usize) -> i64 {
        let to = self.transfers[transfer].to;
        let carried = &self.transfers[transfer].lines[line];
        let qty = carried.claimed();
        if carried.extra() > 0 || qty == 0 {
            return 0;
        }
        self.arrive(transfer, line, to, qty);
        self.transfers[transfer].lines[line].received += qty;
        qty
    }

    fn send_out(&mut self, from: usize, to: usize, lines: &[(usize, i64, Option<i64>)]) -> Outcome {
        let mut broken = Vec::new();
        let mut asked = [0; UNITS.len()];
        let mut named = BTreeSet::new();
        for &(product, qty, _) in lines {
            if !named.insert(product) {
                broken.push("product_repeated");
            }
            asked[product] += qty;
            if asked[product] > self.stock[from][product].0 {
                broken.push("not_enough_stock");
            }
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        let index = self.transfers.len();
        let mut carried = Vec::new();
        for &(product, qty, _) in lines {
            let mut cost = 0;
            if qty > 0 {
                cost = self.take(from, product, qty).unwrap();
                self.moved[from][product] -= cost;
                self.record(from, product, qty, Kind::Sent(index), cost);
            } else {
                self.noted.insert("sending none of what was requested");
            }
            carried.push(Carried::new(product, qty, cost));
        }
        let (id, lines) = (0, carried);
        self.transfers.push(Transfer {
            id,
            from,
            to,
            lines,
        });
        Ok(json!({}))
    }

    fn count_in(&mut self, index: usize, lines: &[(usize, i64)]) -> Outcome {
        let transfer = &self.transfers[index];
        let mut broken = Vec::new();
        for &(product, qty) in lines {
            let line = transfer.line_of(product).map(|i| &transfer.lines[i]);
            if line.is_some_and(|line| qty < line.received) {
                broken.push("already_received");
            }
        }
        let counted = |line: &Carried| lines.iter().any(|l| l.0 == line.product);
        if transfer
            .lines
            .iter()
            .any(|l| l.is_uncounted() && !counted(l))
        {
            broken.push("count_missing");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        for &(product, qty) in lines {
            let found = self.transfers[index].line_of(product);
            let i = found.unwrap_or_else(|| {
                self.noted.insert("product added at the count");
                let lines = &mut self.transfers[index].lines;
                lines.push(Carried::new(product, 0, 0));
                lines.len() - 1
            });
            let line = &mut self.transfers[index].lines[i];
            if qty < line.sent {
                self.noted.insert("short count");
            }
            if qty > line.sent {
                self.noted.insert("extra count");
            }
            let higher = line.counted.is_some_and(|before| qty > before);
            let lower = line.counted.is_some_and(|before| qty < before);
            if line.shrunk && higher {
                self.noted
                    .insert("higher recount after miscounted units were taken back");
            }
            let (again, held) = (line.counted.is_some(), line.is_held());
            line.counted = Some(qty);
            line.counts += 1;
            // Measured against what had arrived and was on the way before this count.
            let beyond = (qty - line.received - line.way.0).max(0);
            if beyond < line.ignored {
                self.noted.insert("recount below the miscounted settlement");
                line.ignored = beyond;
                line.shrunk = true;
            }
            let arrived = self.let_in(index, i);
            if again && arrived > 0 {
                self.noted.insert("second count bringing more goods");
            }
            let line = &self.transfers[index].lines[i];
            if line.is_held() {
                self.noted.insert("count too high holds the goods");
            } else if held && lower {
                self.noted.insert("hold ended by a lower recount");
            }
        }
        if self.transfers[index].recounted() {
            self.noted.insert("transfer counted again");
        }
        Ok(json!({}))
    }

    fn settle(&mut self, index: usize, lines: &[(usize, i64, Fate)]) -> Outcome {
        let (from, to) = (self.transfers[index].from, self.transfers[index].to);
        let mut broken = Vec::new();
        for &(product, qty, fate) in lines {
            let Some(i) = self.transfers[index].line_of(product) else {
                broken.push("more_than_the_difference");
                continue;
            };
            let line = &self.transfers[index].lines[i];
            let held = line.is_held();
            let open = if fate.is_for_missing() {
                line.missing()
            } else {
                line.extra()
            };
            if qty > open {
                broken.push("more_than_the_difference");
                continue;
            }
            if line.counted.is_none() {
                self.noted.insert("settled before any count");
            }
            match fate {
                Fate::BackToSender => {
                    self.noted.insert("missing goods back to the sender");
                    self.arrive(index, i, from, qty);
                }
                Fate::LostBySender | Fate::LostByReceiver => {
                    let (shop, note) = match fate {
                        Fate::LostBySender => (from, "loss borne by the sender"),
                        _ => (to, "loss borne by the receiver"),
                    };
                    self.noted.insert(note);
                    self.arrive(index, i, shop, qty);
                    let cost = self.take(shop, product, qty).unwrap();
                    self.record(shop, product, qty, Kind::Removed, cost);
                    self.totals[shop].counts -= cost;
                    self.transfers[index].lines[i].lost = true;
                }
                Fate::Found => {
                    let Some((value, held)) = self.current_value(to, product, qty) else {
                        broken.push("cost_unknown");
                        continue;
                    };
                    self.noted.insert(if held {
                        "found goods the receiver holds"
                    } else {
                        "found goods the receiver has none of"
                    });
                    if self.transfers[index].lines[i].lost {
                        self.noted.insert("found after a loss");
                    }
                    self.put(to, product, qty, value);
                    self.record(to, product, qty, Kind::Added, value);
                    self.totals[to].counts += value;
                    self.transfers[index].lines[i].received += qty;
                }
                Fate::AlsoSent => {
                    let Some(cost) = self.take(from, product, qty) else {
                        broken.push("not_enough_stock");
                        continue;
                    };
                    self.noted.insert("extra goods also sent");
                    self.put(to, product, qty, cost);
                    self.moved[from][product] -= cost;
                    self.moved[to][product] += cost;
                    self.record(from, product, qty, Kind::Direct(to), cost);
                    self.transfers[index].lines[i].received += qty;
                }
                Fate::Miscounted => {
                    self.noted.insert("extra goods miscounted");
                    self.transfers[index].lines[i].ignored += qty;
                }
            }
            self.let_in(index, i);
            if held {
                self.noted
                    .insert(if self.transfers[index].lines[i].is_held() {
                        "a partial settlement leaves the goods held"
                    } else {
                        "hold ended by settling the extra"
                    });
            }
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        Ok(json!({}))
    }

    fn apply(&mut self, shop: usize, op: &Op) -> Outcome {
        match op {
            Op::Sale(lines, paid, customer) => {
                let mut sold = Vec::new();
                let mut broken = Vec::new();
                let mut total = 0;
                // A line the shop cannot fill is refused before the total is looked at.
                let short = lines.iter().any(|l| l.1 > self.stock[shop][l.0].0);
                for &(product, qty, price) in lines {
                    total += qty * price;
                    let (id, amount, returned, recosted) = (0, qty * price, 0, false);
                    let line = (self.sales.len(), sold.len());
                    match self.take(shop, product, qty) {
                        Some(cost) => {
                            self.record(shop, product, qty, Kind::Sold(line), cost);
                            sold.push(Line {
                                id,
                                product,
                                qty,
                                amount,
                                cost,
                                returned,
                                recosted,
                            });
                        }
                        None => broken.push("not_enough_stock"),
                    }
                }
                // The customer is only ever billed the difference, so overpaying changes the total.
                if *paid > total {
                    broken.push("total_changed");
                }
                if *paid < total && !customer {
                    broken.push("credit_needs_customer");
                }
                if short {
                    broken = vec!["not_enough_stock"];
                }
                if !broken.is_empty() {
                    return Err(broken);
                }
                let totals = &mut self.totals[shop];
                totals.vouchers += 1;
                totals.sales += total;
                totals.received += paid;
                totals.cost += sold.iter().map(|line| line.cost).sum::<i64>();
                let (id, lines, returned, paid) = (0, sold, 0, *paid);
                let named = *customer;
                self.sales.push(Sale {
                    id,
                    shop,
                    named,
                    lines,
                    total,
                    returned,
                    paid,
                });
                Ok(json!({ "total_cents": total, "paid_cents": paid, "due_cents": total - paid }))
            }
            Op::Receipt(sale, amount) => {
                let sale = &mut self.sales[*sale];
                if *amount <= 0 {
                    return Err(vec!["invalid_amount"]);
                }
                if *amount > sale.due() {
                    return Err(vec!["paid_more_than_due"]);
                }
                sale.paid += amount;
                self.totals[shop].received += amount;
                Ok(json!({ "due_cents": sale.due() }))
            }
            Op::Return(sale, lines) => {
                let mut record = self.sales[*sale].clone();
                let (mut total, mut cost) = (0, 0);
                for &(index, qty) in lines {
                    let line = &mut record.lines[index];
                    if qty > line.qty - line.returned {
                        return Err(vec!["returned_more_than_sold"]);
                    }
                    let (before, after) = (line.returned, line.returned + qty);
                    let part = |whole: i64| whole * after / line.qty - whole * before / line.qty;
                    let back = part(line.cost);
                    total += part(line.amount);
                    cost += back;
                    let product = line.product;
                    line.returned = after;
                    if line.recosted {
                        self.noted.insert("return after a re-cost");
                    }
                    self.put(shop, product, qty, back);
                    self.record(shop, product, qty, Kind::Returned((*sale, index)), back);
                }
                let refund = (total - record.due()).max(0);
                record.returned += total;
                record.paid -= refund;
                self.sales[*sale] = record;
                let totals = &mut self.totals[shop];
                totals.returns += total;
                totals.refunded += refund;
                totals.cost -= cost;
                Ok(json!({ "total_cents": total, "refund_cents": refund }))
            }
            Op::Purchase(lines, freight) => {
                if lines.iter().any(|line| line.1 <= 0) {
                    return Err(vec!["invalid_quantity"]);
                }
                let quantities: Vec<i64> = lines.iter().map(|l| l.1 * UNITS[l.0]).collect();
                let all: i64 = quantities.iter().sum();
                let mut shares: Vec<i64> = quantities.iter().map(|q| freight * q / all).collect();
                // Stable sort: equal remainders stay in line order.
                let mut order: Vec<usize> = (0..lines.len()).collect();
                order.sort_by_key(|&i| -(freight * quantities[i] % all));
                let left = freight - shares.iter().sum::<i64>();
                for &i in order.iter().take(left as usize) {
                    shares[i] += 1;
                }
                let mut added = Vec::new();
                let mut shown = Vec::new();
                for (i, &(product, qty, price)) in lines.iter().enumerate() {
                    let landed = qty * price + shares[i];
                    self.put(shop, product, quantities[i], landed);
                    added.push((product, quantities[i], landed));
                    let bought = Kind::Bought(self.purchases.len());
                    self.record(shop, product, quantities[i], bought, landed);
                    if landed == 0 {
                        self.noted.insert("zero-cost purchase");
                    }
                    shown.push(
                        json!({ "stock_qty": quantities[i], "amount_cents": qty * price,
                        "freight_cents": shares[i] }),
                    );
                }
                let goods: i64 = lines.iter().map(|l| l.1 * l.2).sum();
                let (id, voided) = (0, false);
                self.purchases.push(Purchase {
                    id,
                    shop,
                    added,
                    voided,
                });
                Ok(json!({ "goods_cents": goods, "freight_cents": freight, "lines": shown }))
            }
            Op::VoidPurchase(index) => {
                let purchase = self.purchases.get(*index).ok_or(vec!["not_found"])?;
                if purchase.voided {
                    return Err(vec!["already_voided"]);
                }
                if !self.holds_all_of(*index) {
                    return Err(vec!["goods_already_used"]);
                }
                let id = purchase.id;
                self.purchases[*index].voided = true;
                for (product, removed) in self.brought(*index) {
                    self.recost(*index, product, removed);
                }
                Ok(json!({ "id": id, "voided": true }))
            }
            Op::Expense(amount) => {
                if *amount <= 0 {
                    return Err(vec!["invalid_amount"]);
                }
                let (id, amount, voided) = (0, *amount, false);
                self.expenses.push(Expense {
                    id,
                    shop,
                    amount,
                    voided,
                });
                Ok(json!({}))
            }
            Op::VoidExpense(index) => {
                let expense = self.expenses.get_mut(*index).ok_or(vec!["not_found"])?;
                if expense.voided {
                    return Err(vec!["already_voided"]);
                }
                expense.voided = true;
                Ok(json!({ "id": expense.id, "voided": true }))
            }
            Op::Transfer(to, lines) => self.send_out(shop, *to, lines),
            Op::Count(index, lines) => self.count_in(*index, lines),
            Op::Settle(index, lines) => self.settle(*index, lines),
            Op::Loose(lines, debtor) => {
                let mut broken = Vec::new();
                let owes = |s: &Sale| s.shop == shop && s.named && s.due() > 0;
                if *debtor && self.sales.iter().any(owes) {
                    broken.push("customer_has_unpaid_sales");
                }
                let (mut total, mut cost) = (0, 0);
                let mut named = BTreeSet::new();
                for &(product, qty, price) in lines {
                    let Some(back) = self.loose_cost(shop, product, qty) else {
                        broken.push("cost_unknown");
                        continue;
                    };
                    self.put(shop, product, qty, back);
                    self.record(shop, product, qty, Kind::Loose, back);
                    total += qty * price;
                    cost += back;
                    if !named.insert(product) {
                        self.noted.insert("loose return naming a product twice");
                    }
                }
                if !broken.is_empty() {
                    return Err(broken);
                }
                let totals = &mut self.totals[shop];
                totals.returns += total;
                totals.refunded += total;
                totals.cost -= cost;
                Ok(json!({ "total_cents": total, "refund_cents": total }))
            }
            Op::Adjust(product, change, unit, count) => {
                let value = if *change > 0 {
                    self.put(shop, *product, *change, change * unit);
                    change * unit
                } else {
                    -self
                        .take(shop, *product, -change)
                        .ok_or(vec!["not_enough_stock"])?
                };
                let kind = if *change > 0 {
                    Kind::Added
                } else {
                    Kind::Removed
                };
                self.record(shop, *product, change.abs(), kind, value.abs());
                if value == 0 && *change > 0 {
                    self.noted.insert(if *count {
                        "zero-cost count"
                    } else {
                        "zero-cost opening"
                    });
                }
                if *count {
                    self.totals[shop].counts += value;
                }
                Ok(json!({ "on_hand": self.stock[shop][*product].0 }))
            }
        }
    }

    fn expenses_of(&self, shop: usize) -> i64 {
        let kept = self.expenses.iter().filter(|e| e.shop == shop && !e.voided);
        kept.map(|e| e.amount).sum()
    }

    /// Usually a transfer that fits, sometimes any.
    fn some_transfer(&self, rng: &mut Rng, fits: impl Fn(&Transfer) -> bool) -> usize {
        let found: Vec<usize> = (0..self.transfers.len())
            .filter(|&i| fits(&self.transfers[i]))
            .collect();
        if !found.is_empty() && rng.chance(85) {
            found[rng.index(found.len())]
        } else {
            rng.index(self.transfers.len())
        }
    }

    fn generate_send(&self, rng: &mut Rng, shop: usize) -> Op {
        let to = (shop + 1 + rng.below(SHOPS - 1)) % SHOPS;
        let mut lines: Vec<(usize, i64, Option<i64>)> = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let mut product = rng.below(UNITS.len());
            if !rng.chance(5) {
                while lines.iter().any(|line| line.0 == product) {
                    product = (product + 1) % UNITS.len();
                }
            }
            let held = self.stock[shop][product].0;
            let (qty, requested) = if rng.chance(if held == 0 { 70 } else { 5 }) {
                (0, Some(rng.pick(&[1, 7])))
            } else if rng.chance(5) {
                (held + 1, None)
            } else {
                let qty = rng.pick(&[1, 3, 7, held.max(1)]).min(held.max(1));
                (qty, rng.chance(20).then_some(7))
            };
            lines.push((product, qty, requested));
        }
        Op::Transfer(to, lines)
    }

    /// Exact, short or over, sometimes leaving a product out or going below what is in stock.
    fn generate_count(&self, rng: &mut Rng) -> (usize, Op) {
        let waiting = rng.chance(70);
        // Sometimes one with a loss or a miscount behind it, even if it is done.
        let revisit = rng.chance(25);
        let index = self.some_transfer(rng, |t| {
            if revisit {
                t.lines
                    .iter()
                    .any(|line| line.lost || line.ignored > 0 || line.shrunk)
            } else {
                t.status() == if waiting { "on_the_way" } else { "different" }
            }
        });
        let transfer = &self.transfers[index];
        let again = transfer.lines.iter().any(|line| line.counted.is_some());
        let mode = rng.below(100);
        let mut lines = Vec::new();
        for line in &transfer.lines {
            if rng.chance(if again { 30 } else { 5 }) {
                continue;
            }
            let whole = line.sent.max(line.received);
            let counted = line.counted.unwrap_or(0);
            let qty = if line.is_held() && rng.chance(40) {
                // Low enough to let the goods in.
                line.received + rng.below(line.way.0 as usize + 1) as i64
            } else if line.ignored > 0 && rng.chance(60) {
                // Fewer than before, down to what is already in stock.
                line.received + rng.below((counted - line.received) as usize) as i64
            } else if (line.shrunk || line.lost) && rng.chance(60) {
                counted.max(line.received) + rng.pick(&[1, 3])
            } else if line.received > 0 && rng.chance(6) {
                line.received - 1
            } else if (45..70).contains(&mode) && rng.chance(70) {
                line.received + rng.below((whole - line.received + 1) as usize) as i64
            } else if mode >= 70 && rng.chance(70) {
                whole + rng.pick(&[1, 3, 40])
            } else {
                whole
            };
            lines.push((line.product, qty));
        }
        // Sometimes a product that never had a cost, so it cannot be found later.
        let unpriced = (0..UNITS.len()).find(|&p| self.current_value(transfer.to, p, 1).is_none());
        let product = unpriced
            .filter(|_| rng.chance(50))
            .unwrap_or_else(|| rng.below(UNITS.len()));
        if mode >= 70 && rng.chance(50) && transfer.line_of(product).is_none() {
            lines.push((product, rng.pick(&[0, 1, 3])));
        }
        // A request needs at least one line.
        if lines.is_empty() {
            let first = &transfer.lines[0];
            lines.push((first.product, first.sent.max(first.received)));
        }
        (transfer.to, Op::Count(index, lines))
    }

    fn generate_settle(&self, rng: &mut Rng) -> Op {
        let counted = rng.chance(80);
        let index = self.some_transfer(rng, |t| {
            t.status() == if counted { "different" } else { "on_the_way" }
        });
        let all = &self.transfers[index].lines;
        let mut open: Vec<&Carried> = all.iter().filter(|line| line.is_open()).collect();
        if open.is_empty() || rng.chance(5) {
            open = all.iter().collect();
        }
        let first = rng.below(open.len());
        let lines = (0..open.len().min(1 + rng.below(2)))
            .map(|i| {
                let line = open[(first + i) % open.len()];
                let fate = if rng.chance(8) || !line.is_open() {
                    rng.pick(&FATES)
                } else if line.is_held() && rng.chance(15) {
                    // Refused: nothing is missing while the goods are held.
                    rng.pick(&FATES[..3])
                } else if line.extra() > 0
                    && (line.lost
                        || self
                            .current_value(self.transfers[index].to, line.product, 1)
                            .is_none())
                    && rng.chance(60)
                {
                    Fate::Found
                } else if line.missing() > 0 {
                    rng.pick(&FATES[..3])
                } else {
                    rng.pick(&FATES[3..])
                };
                let most = if fate.is_for_missing() {
                    line.missing()
                } else {
                    line.extra()
                };
                let qty = if most == 0 || rng.chance(8) {
                    most + 1
                } else {
                    let part = 1 + rng.below(most as usize) as i64;
                    rng.pick(&[most, part])
                };
                (line.product, qty, fate)
            })
            .collect();
        Op::Settle(index, lines)
    }

    fn generate(&self, rng: &mut Rng) -> (usize, Op) {
        let mut shop = rng.below(SHOPS);
        let product = rng.below(UNITS.len());
        let choice = rng.below(100);
        let op = match choice {
            0..24 => {
                let lines: Vec<_> = (0..1 + rng.below(3))
                    .map(|_| {
                        let product = rng.below(UNITS.len());
                        let held = self.stock[shop][product].0;
                        let qty = if rng.chance(8) {
                            held + rng.pick(&[1, 11])
                        } else {
                            rng.pick(&[1, 3, 7, 11]).min(held.max(1))
                        };
                        (product, qty, rng.pick(&PRICES))
                    })
                    .collect();
                let total: i64 = lines.iter().map(|l| l.1 * l.2).sum();
                let part = total * (1 + rng.below(6) as i64) / 7;
                let paid = rng.pick(&[total, total, 0, part, part, total + 1]);
                Op::Sale(lines, paid, rng.chance(80))
            }
            24..30 if !self.sales.is_empty() => {
                let mut sale = rng.index(self.sales.len());
                if rng.chance(80) {
                    let owing: Vec<usize> = (0..self.sales.len())
                        .filter(|&i| self.sales[i].due() > 0)
                        .collect();
                    if !owing.is_empty() {
                        sale = owing[rng.index(owing.len())];
                    }
                }
                shop = self.sales[sale].shop;
                let due = self.sales[sale].due();
                let amount = rng.pick(&[due, due / 3, due / 7 + 1, due + 1, 0]);
                Op::Receipt(sale, amount)
            }
            30..38 if !self.sales.is_empty() => {
                let sale = rng.index(self.sales.len());
                shop = self.sales[sale].shop;
                let sold = &self.sales[sale].lines;
                let lines = (0..1 + rng.below(2))
                    .map(|_| {
                        let index = rng.below(sold.len());
                        let open = sold[index].qty - sold[index].returned;
                        let qty = if open == 0 || rng.chance(10) {
                            open + 1
                        } else {
                            1 + rng.below(open as usize) as i64
                        };
                        (index, qty)
                    })
                    .collect();
                Op::Return(sale, lines)
            }
            38..45 => {
                let mut lines: Vec<(usize, i64, i64)> = Vec::new();
                for _ in 0..1 + rng.below(3) {
                    let product = match lines.first() {
                        Some(first) if rng.chance(50) => first.0,
                        _ => rng.below(UNITS.len()),
                    };
                    lines.push((product, rng.pick(&[1, 3, 7, 11]), rng.pick(&PRICES)));
                }
                Op::Loose(lines, rng.chance(15))
            }
            45..58 => {
                let same = rng.pick(&[3, 7, 11]);
                let mut lines: Vec<_> = (0..1 + rng.below(4))
                    .map(|_| {
                        let qty = if rng.chance(60) {
                            same
                        } else {
                            rng.pick(&[1, 3, 7, 11])
                        };
                        (rng.below(UNITS.len()), qty, rng.pick(&PRICES))
                    })
                    .collect();
                if rng.chance(6) {
                    lines[0].1 = 0;
                }
                let mut freight = rng.pick(&[0, 1, 2, 100, 1_000, 10_007, 300_001]);
                if rng.chance(8) {
                    freight = 0;
                    lines.iter_mut().for_each(|line| line.2 = 0);
                }
                Op::Purchase(lines, freight)
            }
            58..69 if !self.purchases.is_empty() => {
                let all = self.purchases.len();
                // Mostly one that can be voided, of any age, so its goods have often moved on.
                let open: Vec<usize> = (0..all)
                    .filter(|&i| !self.purchases[i].voided && self.holds_all_of(i))
                    .collect();
                Op::VoidPurchase(if rng.chance(4) {
                    all
                } else if !open.is_empty() && rng.chance(70) {
                    rng.pick(&open)
                } else {
                    rng.index(all)
                })
            }
            69..72 => Op::Expense(rng.pick(&[0, 97, 1_009, 7_919])),
            72..74 if !self.expenses.is_empty() => Op::VoidExpense(rng.index(self.expenses.len())),
            74..82 => self.generate_send(rng, shop),
            82..90 if !self.transfers.is_empty() => {
                let (to, op) = self.generate_count(rng);
                shop = to;
                op
            }
            90..94 if !self.transfers.is_empty() => self.generate_settle(rng),
            _ => {
                let held = self.stock[shop][product].0;
                let change = if rng.chance(55) {
                    rng.pick(&[3, 7, 11])
                } else {
                    -rng.pick(&[1, 3, 7, held.max(1), held + 1])
                };
                let unit = if rng.chance(10) { 0 } else { rng.pick(&PRICES) };
                Op::Adjust(product, change, unit, rng.chance(60))
            }
        };
        (shop, op)
    }
}

#[derive(Clone)]
struct Call {
    shop: usize,
    path: String,
    key: String,
    body: Value,
}

struct Server {
    app: Router,
    dir: TempDir,
    db: rusqlite::Connection,
    /// One owner session per shop.
    tokens: Vec<String>,
    shops: Vec<i64>,
    products: Vec<i64>,
    customer: i64,
    /// A second customer, who never buys on credit.
    cash_customer: i64,
    supplier: i64,
}

impl Server {
    async fn send(
        &self,
        method: &str,
        path: &str,
        token: &str,
        call: Option<&Call>,
    ) -> (u16, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json");
        let mut body = Body::empty();
        if let Some(call) = call {
            request = request.header("idempotency-key", &call.key);
            body = Body::from(call.body.to_string());
        }
        let response = self.app.clone().oneshot(request.body(body).unwrap()).await;
        let response = response.unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, call: &Call) -> (u16, Value) {
        self.send("POST", &call.path, &self.tokens[call.shop], Some(call))
            .await
    }

    async fn get(&self, shop: usize, path: &str) -> Value {
        let (status, value) = self.send("GET", path, &self.tokens[shop], None).await;
        assert_eq!(status, 200, "GET {path}: {value}");
        value
    }

    async fn made(&self, path: &str, token: &str, body: Value) -> Value {
        let (shop, path_owned, key) = (0, path.to_owned(), "setup-key".to_owned());
        let call = Call {
            shop,
            path: path_owned,
            key,
            body,
        };
        let (status, value) = self.send("POST", path, token, Some(&call)).await;
        assert_eq!(status, 200, "POST {path}: {value}");
        value
    }

    async fn open() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("model.db");
        let state = App::open(&file).unwrap();
        admin::create_owner(&state, "owner", "owner-password")
            .await
            .unwrap();
        let mut server = Self {
            app: router(state),
            db: rusqlite::Connection::open(&file).unwrap(),
            dir,
            tokens: Vec::new(),
            shops: Vec::new(),
            products: Vec::new(),
            customer: 0,
            cash_customer: 0,
            supplier: 0,
        };
        let login = json!({ "username": "owner", "password": "owner-password" });
        let owner = server.made("/login", "", login.clone()).await["token"].clone();
        let owner = owner.as_str().unwrap();
        for code in ["A", "B", "C"] {
            let shop = json!({ "code": code, "name": code });
            let id = server.made("/shops", owner, shop).await["id"].clone();
            let mut login = login.clone();
            login["shop_id"] = id.clone();
            let token = server.made("/login", "", login).await["token"].clone();
            server.tokens.push(token.as_str().unwrap().into());
            server.shops.push(id.as_i64().unwrap());
        }
        for (index, units) in UNITS.iter().enumerate() {
            let product = json!({ "code": format!("P{index}"), "name": "Item", "sale_unit": "pcs",
                "units_per_purchase_unit": units });
            let id = server.made("/products", owner, product).await["id"].as_i64();
            server.products.push(id.unwrap());
        }
        let party = json!({ "name": "Someone", "phone": "09111111" });
        let customer = server
            .made("/parties/customers", owner, party.clone())
            .await;
        let supplier = server.made("/parties/suppliers", owner, party).await;
        let party = json!({ "name": "Another", "phone": "09222222" });
        let cash = server.made("/parties/customers", owner, party).await;
        server.cash_customer = cash["id"].as_i64().unwrap();
        server.customer = customer["id"].as_i64().unwrap();
        server.supplier = supplier["id"].as_i64().unwrap();
        server
    }

    fn call(&self, model: &Model, shop: usize, op: &Op, key: String) -> Call {
        let items = |lines: &[(usize, i64, i64)]| -> Vec<Value> {
            let item = |&(p, qty, price): &(usize, i64, i64)| json!({ "product_id": self.products[p], "qty": qty, "unit_price_cents": price });
            lines.iter().map(item).collect()
        };
        let wrong = json!({ "reason": "wrong" });
        let (path, body) = match op {
            Op::Sale(lines, paid, customer) => (
                "/sales".into(),
                json!({
                "customer_id": customer.then_some(self.customer), "lines": items(lines), "paid_cents": paid,
                "due_cents": (lines.iter().map(|line| line.1 * line.2).sum::<i64>() - paid).max(0) }),
            ),
            Op::Receipt(sale, amount) => (
                format!("/sales/{}/receipts", model.sales[*sale].id),
                json!({ "amount_cents": amount }),
            ),
            Op::Return(sale, lines) => {
                let sale = &model.sales[*sale];
                let back = |&(i, qty): &(usize, i64)| json!({ "sale_line_id": sale.lines[i].id, "qty": qty });
                let lines: Vec<Value> = lines.iter().map(back).collect();
                (
                    "/returns".into(),
                    json!({ "sale_id": sale.id, "lines": lines }),
                )
            }
            Op::Purchase(lines, freight) => (
                "/purchases".into(),
                json!({
                "supplier_id": self.supplier, "freight_cents": freight, "lines": items(lines) }),
            ),
            Op::VoidPurchase(index) => {
                let id = model.purchases.get(*index).map_or(MISSING, |p| p.id);
                (format!("/purchases/{id}/void"), wrong)
            }
            Op::Expense(amount) => (
                "/expenses".into(),
                json!({ "category": "rent", "amount_cents": amount }),
            ),
            Op::VoidExpense(index) => {
                let id = model.expenses.get(*index).map_or(MISSING, |e| e.id);
                (format!("/expenses/{id}/void"), wrong)
            }
            Op::Transfer(to, lines) => {
                let line = |&(p, qty, requested): &(usize, i64, Option<i64>)| {
                    let mut line = json!({ "product_id": self.products[p], "qty": qty });
                    if let Some(requested) = requested {
                        line["requested_qty"] = requested.into();
                    }
                    line
                };
                let lines: Vec<Value> = lines.iter().map(line).collect();
                (
                    "/transfers".into(),
                    json!({ "to_shop_id": self.shops[*to], "lines": lines }),
                )
            }
            Op::Count(index, lines) => {
                let line = |&(p, qty): &(usize, i64)| json!({ "product_id": self.products[p], "qty": qty });
                let lines: Vec<Value> = lines.iter().map(line).collect();
                let id = model.transfers[*index].id;
                (format!("/transfers/{id}/count"), json!({ "lines": lines }))
            }
            Op::Settle(index, lines) => {
                let line = |&(p, qty, fate): &(usize, i64, Fate)| json!({ "product_id": self.products[p], "qty": qty, "outcome": fate.name() });
                let lines: Vec<Value> = lines.iter().map(line).collect();
                let id = model.transfers[*index].id;
                (
                    format!("/transfers/{id}/settle"),
                    json!({ "reason": "wrong", "lines": lines }),
                )
            }
            Op::Loose(lines, debtor) => {
                let customer = if *debtor {
                    self.customer
                } else {
                    self.cash_customer
                };
                (
                    "/returns".into(),
                    json!({ "customer_id": customer, "lines": items(lines) }),
                )
            }
            Op::Adjust(product, change, unit, count) => (
                "/stock-adjustments".into(),
                json!({
                "shop_id": self.shops[shop], "product_id": self.products[*product],
                "reason": if *count { "count" } else { "opening" },
                "qty_change": change, "unit_cost_cents": unit }),
            ),
        };
        Call {
            shop,
            path,
            key,
            body,
        }
    }

    /// Reads back the ids the server gave to whatever was just created.
    async fn learn_ids(&self, model: &mut Model, op: &Op, answer: &Value) {
        let id = answer["id"].as_i64();
        match op {
            Op::Sale(..) => {
                let sale = model.sales.last_mut().unwrap();
                sale.id = id.unwrap();
                let shown = self.get(sale.shop, &format!("/sales/{}", sale.id)).await;
                for (i, line) in sale.lines.iter_mut().enumerate() {
                    line.id = shown["lines"][i]["id"].as_i64().unwrap();
                }
            }
            Op::Purchase(..) => model.purchases.last_mut().unwrap().id = id.unwrap(),
            Op::Expense(_) => model.expenses.last_mut().unwrap().id = id.unwrap(),
            Op::Transfer(..) => model.transfers.last_mut().unwrap().id = id.unwrap(),
            _ => {}
        }
    }

    fn check_stock(&self, model: &Model) {
        let mut query = self
            .db
            .prepare_cached(
                "SELECT qty, value_cents FROM stock WHERE shop_id = ?1 AND product_id = ?2",
            )
            .unwrap();
        for (s, shop) in model.stock.iter().enumerate() {
            for (p, expected) in shop.iter().enumerate() {
                let found: (i64, i64) = query
                    .query_row([self.shops[s], self.products[p]], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .unwrap_or((0, 0));
                assert_eq!(found, *expected, "stock: shop {s} product {p}");
            }
        }
    }

    async fn check_profit(&self, model: &Model) {
        let profit = self
            .get(0, "/reports/profit?from=2000-01-01&to=2100-01-01")
            .await;
        for (s, t) in model.totals.iter().enumerate() {
            let net = t.sales - t.returns;
            let expenses = model.expenses_of(s);
            let row = json!({ "shop_id": self.shops[s], "net_sales_cents": net,
                "cost_of_goods_cents": t.cost, "gross_profit_cents": net - t.cost,
                "expenses_cents": expenses, "stock_count_changes_cents": t.counts,
                "cost_corrections_cents": t.corrections,
                "net_profit_cents": net - t.cost - expenses + t.counts + t.corrections,
                "net_received_cents": t.received - t.refunded });
            assert_subset(&row, &profit["shops"][s]);
        }
    }

    /// What the owner sees of one transfer.
    async fn check_transfer(&self, transfer: &Transfer) {
        let path = format!("/transfers/{}", transfer.id);
        let shown = self.get(transfer.from, &path).await;
        assert_eq!(shown["status"], transfer.status(), "{shown}");
        assert_eq!(shown["recounted"], transfer.recounted(), "{shown}");
        let lines = shown["lines"].as_array().unwrap();
        assert_eq!(lines.len(), transfer.lines.len(), "{shown}");
        for line in &transfer.lines {
            let id = self.products[line.product];
            let found = lines.iter().find(|l| l["product_id"] == id);
            let expected = json!({ "sent_qty": line.sent, "counted_qty": line.counted,
                "missing_qty": line.missing(), "extra_qty": line.extra() });
            assert_subset(&expected, found.unwrap_or(&Value::Null));
        }
    }

    async fn check_all(&self, model: &Model) {
        for (p, id) in self.products.iter().enumerate() {
            let rows = self.get(0, &format!("/products/{id}/stock")).await;
            for s in 0..SHOPS {
                assert_eq!(
                    rows[s]["qty"], model.stock[s][p].0,
                    "quantity: shop {s} product {p}"
                );
            }
        }
        for sale in &model.sales {
            let shown = self.get(sale.shop, &format!("/sales/{}", sale.id)).await;
            let expected = json!({ "total_cents": sale.total, "returned_cents": sale.returned,
                "paid_cents": sale.paid, "due_cents": sale.due() });
            assert_subset(&expected, &shown);
            for (i, line) in sale.lines.iter().enumerate() {
                assert_eq!(
                    shown["lines"][i]["returned_qty"], line.returned,
                    "sale {}",
                    sale.id
                );
                // No product has a list price, so no price is at a level.
                assert_eq!(
                    shown["lines"][i].get("price_level"),
                    Some(&Value::Null),
                    "sale {}",
                    sale.id
                );
            }
        }
        for (s, t) in model.totals.iter().enumerate() {
            let expenses = model.expenses_of(s);
            let due: i64 = model
                .sales
                .iter()
                .filter(|sale| sale.shop == s)
                .map(Sale::due)
                .sum();
            let net = t.sales - t.returns;
            let today = json!({ "vouchers": t.vouchers, "sales_cents": t.sales,
                "returns_cents": t.returns, "net_sales_cents": net,
                "received_cents": t.received, "refunded_cents": t.refunded,
                "net_received_cents": t.received - t.refunded, "due_from_today_cents": due,
                "expenses_cents": expenses });
            assert_subset(&today, &self.get(s, "/reports/today").await);
        }
        for transfer in &model.transfers {
            self.check_transfer(transfer).await;
        }
        self.check_profit(model).await;
        self.check_books();
    }

    /// The server's own consistency check finds nothing wrong.
    fn check_books(&self) {
        assert_eq!(
            ops::check(&self.dir.path().join("model.db")).unwrap(),
            Vec::<String>::new()
        );
    }
}

/// Every field of `expected` must be in `actual` with the same value.
fn assert_subset(expected: &Value, actual: &Value) {
    match expected {
        Value::Object(fields) => {
            for (name, value) in fields {
                if value.is_object() || value.is_array() {
                    assert_subset(value, &actual[name]);
                } else {
                    assert_eq!(&actual[name], value, "field {name} of {actual}");
                }
            }
        }
        Value::Array(items) => {
            assert_eq!(
                actual.as_array().map(Vec::len),
                Some(items.len()),
                "{actual}"
            );
            for (i, item) in items.iter().enumerate() {
                assert_subset(item, &actual[i]);
            }
        }
        value => assert_eq!(actual, value),
    }
}

/// Names the failing seed and step when an assertion unwinds.
struct Trace {
    seed: u64,
    step: usize,
    doing: String,
}

impl Drop for Trace {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "FAILED at seed {} step {}: {}",
                self.seed, self.step, self.doing
            );
        }
    }
}

/// What happened at least once: an operation or rule, and whether it was accepted.
type Seen = BTreeSet<(&'static str, bool)>;

async fn run(seed: u64, seen: &mut Seen) {
    let server = Server::open().await;
    let mut model = Model::default();
    let mut rng = Rng(seed);
    let mut posted: Vec<(Call, Value)> = Vec::new();
    let mut trace = Trace {
        seed,
        step: 0,
        doing: String::new(),
    };
    for step in 0..STEPS {
        trace.step = step;
        if !posted.is_empty() && rng.chance(8) {
            let (call, answer) = posted[rng.index(posted.len())].clone();
            let (shop, op) = model.generate(&mut rng);
            let mut other = server.call(&model, shop, &op, call.key.clone());
            let same =
                (other.shop, &other.path, &other.body) == (call.shop, &call.path, &call.body);
            if !same && rng.chance(30) {
                trace.doing = format!(
                    "key of {} reused on {} {}",
                    call.path, other.path, other.body
                );
                let (status, body) = server.post(&other).await;
                assert_eq!(
                    (status, &body["error"]),
                    (409, &json!("idempotency_key_reused"))
                );
                seen.insert(("reused key", false));
            } else {
                trace.doing = format!("retry of {} {}", call.path, call.body);
                other = call;
                assert_eq!(server.post(&other).await, (200, answer));
                seen.insert(("retry", true));
            }
        } else {
            let (shop, op) = model.generate(&mut rng);
            let call = server.call(&model, shop, &op, format!("key-{seed}-{step:05}"));
            trace.doing = format!("shop {shop} {op:?}");
            let mut next = model.clone();
            let expected = next.apply(shop, &op);
            let (status, body) = server.post(&call).await;
            seen.insert((op.kind(), expected.is_ok()));
            match expected {
                Ok(fields) => {
                    assert_eq!(status, 200, "model accepts, server says {body}");
                    assert_subset(&fields, &body);
                    model = next;
                    server.learn_ids(&mut model, &op, &body).await;
                    let touched = match &op {
                        Op::Transfer(..) => model.transfers.last(),
                        Op::Count(index, _) | Op::Settle(index, _) => model.transfers.get(*index),
                        _ => None,
                    };
                    if let Some(transfer) = touched {
                        server.check_transfer(transfer).await;
                    }
                    // Often enough to catch a false alarm, without slowing every seed.
                    let rechecked = matches!(
                        op,
                        Op::VoidPurchase(_) | Op::Loose(..) | Op::Count(..) | Op::Settle(..)
                    );
                    if rechecked && seed % 2 == 1 {
                        server.check_stock(&model);
                        server.check_books();
                    }
                    seen.extend(model.noted.iter().map(|&name| (name, true)));
                    posted.push((call, body));
                }
                Err(codes) => {
                    let code = body["error"].as_str().unwrap_or_default();
                    assert!(
                        (400..500).contains(&status) && codes.contains(&code),
                        "model refuses with {codes:?}, server says {status} {body}"
                    );
                    if matches!(op, Op::VoidPurchase(_)) && code == "goods_already_used" {
                        assert_eq!(status, 409);
                    }
                    seen.extend(codes.iter().map(|&code| (code, false)));
                    if let Op::Settle(index, lines) = &op {
                        let transfer = &model.transfers[*index];
                        let held = |product| {
                            let line = transfer.line_of(product);
                            line.is_some_and(|i| transfer.lines[i].is_held())
                        };
                        if lines.iter().any(|l| l.2.is_for_missing() && held(l.0)) {
                            seen.insert(("missing settled while the goods are held", false));
                        }
                    }
                    if matches!(op, Op::Settle(..)) && codes.contains(&"not_enough_stock") {
                        seen.insert(("also sent beyond the sender's stock", false));
                    }
                    if matches!(op, Op::Settle(..)) && codes.contains(&"cost_unknown") {
                        seen.insert(("found goods that never had a cost", false));
                    }
                    assert_eq!(server.post(&call).await, (status, body), "refused retry");
                }
            }
        }
        server.check_stock(&model);
        server.check_profit(&model).await;
        if (step + 1) % FULL_CHECK_EVERY == 0 || step + 1 == STEPS {
            server.check_all(&model).await;
        }
    }
}

/// Runs the seeds on every core, each with its own server.
fn run_all(seeds: &[u64]) -> Seen {
    let next = AtomicUsize::new(0);
    let work = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut seen = Seen::new();
        while let Some(&seed) = seeds.get(next.fetch_add(1, Ordering::Relaxed)) {
            runtime.block_on(run(seed, &mut seen));
        }
        seen
    };
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..cores).map(|_| scope.spawn(work)).collect();
        let joined = workers.into_iter().map(|worker| worker.join());
        joined
            .flat_map(|seen| seen.unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect()
    })
}

#[test]
fn the_server_agrees_with_the_reference_model() {
    // For a longer search, set MODEL_SEEDS to a range such as 1000..1200.
    let extra = std::env::var("MODEL_SEEDS").map_or(0..0, |range| {
        let (start, end) = range.split_once("..").expect("a range");
        start.parse().unwrap()..end.parse().unwrap()
    });
    let seeds: Vec<u64> = SEEDS.into_iter().chain(extra).collect();
    let seen = run_all(&seeds);
    let both = [
        "sale",
        "receipt",
        "return",
        "purchase",
        "void purchase",
        "expense",
        "void expense",
        "count",
        "opening",
        "transfer",
        "transfer count",
        "settlement",
        "loose return",
    ];
    let refusals = [
        "reused key",
        "not_enough_stock",
        "total_changed",
        "credit_needs_customer",
        "paid_more_than_due",
        "returned_more_than_sold",
        "goods_already_used",
        "already_voided",
        "not_found",
        "invalid_amount",
        "invalid_quantity",
        "customer_has_unpaid_sales",
        "cost_unknown",
        "product_repeated",
        "count_missing",
        "already_received",
        "more_than_the_difference",
        "also sent beyond the sender's stock",
        "found goods that never had a cost",
        "missing settled while the goods are held",
    ];
    let situations = [
        "shop borrowed goods",
        "borrowed goods repaid by an entered cost",
        "borrowed goods given back at the void",
        "transfer or return into a shop that borrowed",
        "cost from a later entry in the shop",
        "cost from a later entry in another shop",
        "cost from an earlier entry",
        "borrowed at the booked cost",
        "void re-costing a transfer",
        "void re-costing a loose return",
        "second void of a product",
        "return after a re-cost",
        "loose return of goods the shop holds",
        "loose return of goods the shop has none of",
        "loose return naming a product twice",
        "loose return replayed before any inflow",
        "sending none of what was requested",
        "short count",
        "extra count",
        "product added at the count",
        "second count bringing more goods",
        "settled before any count",
        "missing goods back to the sender",
        "loss borne by the sender",
        "loss borne by the receiver",
        "extra goods also sent",
        "extra goods miscounted",
        "count too high holds the goods",
        "hold ended by a lower recount",
        "hold ended by settling the extra",
        "a partial settlement leaves the goods held",
        "transfer counted again",
        "recount below the miscounted settlement",
        "higher recount after miscounted units were taken back",
        "found goods the receiver holds",
        "found goods the receiver has none of",
        "found after a loss",
        "void while goods are on the way",
        "void re-costing goods on the way",
        "arrival of goods re-costed on the way",
        "zero-cost purchase",
        "zero-cost opening",
        "zero-cost count",
    ];
    let wanted = both
        .iter()
        .flat_map(|&name| [(name, true), (name, false)])
        .chain(refusals.map(|name| (name, false)))
        .chain(situations.map(|name| (name, true)))
        .chain([("retry", true)]);
    let missing: Vec<_> = wanted.filter(|item| !seen.contains(item)).collect();
    assert!(missing.is_empty(), "never exercised: {missing:?}");
}
