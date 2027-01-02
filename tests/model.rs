//! Random operations against the server, checked against a separate in-memory model.
//! The model is written from the business rules and shares no code with `src/`.

mod common;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use common::Database;
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};
use tower::ServiceExt;

/// What only one of these seeds reaches, and the fixed steps do not: in 203 the new sale of a
/// correction, for another customer, joins the order of the sale. A new kind of operation, or
/// another rule, changes what each seed reaches.
const SEEDS: [u64; 25] = [
    6,
    13,
    42,
    147,
    151,
    187,
    5042,
    1234,
    2020,
    5010,
    8007,
    987_654_321,
    105,
    114,
    1001,
    203,
    213,
    3007,
    3010,
    3017,
    3026,
    3052,
    5018,
    4000,
    4003,
];
const STEPS: usize = 500;
const FULL_CHECK_EVERY: usize = 80;
const SHOPS: usize = 3;
/// Stock units in one purchase unit, per product.
const UNITS: [i64; 13] = [1, 3, 1, 7, 1, 1, 1, 1, 1, 1, 1, 3, 1];
/// Most operations are about the first products, as many as this.
const GOODS: usize = 5;
/// What `generate_unentered` adds to them: products whose costs and prices say what others of the
/// group cost, and products that are mostly sold before anybody enters them.
const PEERS: std::ops::Range<usize> = 5..10;
const LATE: std::ops::Range<usize> = 10..UNITS.len();
/// Products of a group with a cost that somebody entered and a price at level 1 that an estimate
/// needs.
const ENOUGH: usize = 5;
/// An estimate of a line is never more than this.
const MOST: i64 = 1_000_000_000_000;
const GROUPS: [&str; 8] = [
    "Group A", "Group A", "Group A", "Group A", "Group A", "Group A", "Group B", "",
];
const PRICES: [i64; 6] = [97, 101, 1_009, 7_919, 10_007, 99_991];
const MISSING: i64 = 999_999;
const SUPPLIERS: usize = 2;
const SUPPLIER_NAMES: [&str; SUPPLIERS] = ["Someone", "Second"];
/// Customers who buy on credit. Only the first has a usual price level and orders. The number
/// after the last stands for a customer the server does not know.
const CUSTOMERS: usize = 2;
const CUSTOMER_NAMES: [&str; CUSTOMERS] = ["Someone", "Another"];
/// Prices of product 0, which is never linked, at levels 1 to 3 as a run starts. The others
/// start without a list price. Level 2 is also one of the typed prices.
const LIST_PRICES: Levels = [Some(503), Some(1_009), None];
/// A price at each of the levels used here.
type Levels = [Option<i64>; 3];
/// Every shop's own level.
const DEFAULT_LEVEL: usize = 1;
/// Pieces in a packing code. Small, so that stock often covers a pack.
const PACKS: [i64; 4] = [1, 2, 3, 12];
/// The built-in cash method and the two the owner adds. Methods are numbered in this order.
const METHODS: [&str; 3] = ["Cash", "Wallet", "Bank"];
const CASH: usize = 0;
/// Everything in a run happens on one business day.
const TODAY: u32 = 0;
/// What a shop may keep in its drawer, and how far a count may be off.
const OPENINGS: [i64; 4] = [0, 1_009, 99_991, 3_000_000];
const DIFFERENCES: [i64; 4] = [0, 1, 500, 10_007];
/// Counts since the cash last changed, and wrong ones in the whole day, before the owner must look.
const TRIES: usize = 5;
const WRONG_IN_ALL: usize = 10;
/// The days of debts from before, of customers and to suppliers. Few, so that several fall on one
/// day.
const OLD_DATES: [&str; 3] = ["2020-02-29", "2023-06-15", "2023-06-16"];

/// A method as it is sent: left out, which means cash, or named.
type Method = Option<usize>;

/// Someone who works in every shop, with or without the two rights to take goods back.
struct Helper {
    name: &'static str,
    returns: bool,
    old_returns: bool,
    /// How their return without a voucher is called in what a run has seen.
    did: &'static str,
}

const HELPERS: [Helper; 4] = [
    Helper {
        name: "helper-neither",
        returns: false,
        old_returns: false,
        did: "return without a voucher by someone with neither right",
    },
    Helper {
        name: "helper-returns",
        returns: true,
        old_returns: false,
        did: "return without a voucher by someone who takes returns",
    },
    Helper {
        name: "helper-old",
        returns: false,
        old_returns: true,
        did: "return without a voucher by someone who takes only old returns",
    },
    Helper {
        name: "helper-both",
        returns: true,
        old_returns: true,
        did: "return without a voucher by someone with both rights",
    },
];

/// Staff who see all vouchers of the shops where they work: one who can only ask for a correction
/// of a sale, one who can also allow it, at any price, and one who can allow it but has no right
/// to type prices, and does not work in the last shop.
const CHANGERS: [&str; 3] = ["asker", "fixer", "clerk"];
const ASKER: Sender = Sender::Changer(0);
const FIXER: Sender = Sender::Changer(1);
const CLERK: Sender = Sender::Changer(2);
/// The clerk works in the first shops, as many as this.
const CLERK_SHOPS: usize = 2;

/// Who sends a request.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sender {
    Owner,
    /// The staff member of the shop.
    Staff,
    /// One of `HELPERS`, signed in to the shop.
    Helper(usize),
    /// One of `CHANGERS`, signed in to the shop.
    Changer(usize),
    /// The owner's pass for sales made while the server could not be reached.
    Pass,
}

impl Sender {
    fn name(self, shop: usize) -> String {
        match self {
            Sender::Owner | Sender::Pass => "owner".to_owned(),
            Sender::Staff => format!("staff{shop}"),
            Sender::Helper(h) => HELPERS[h].name.to_owned(),
            Sender::Changer(c) => CHANGERS[c].to_owned(),
        }
    }
}

/// What the price list says of the prices of a return without a voucher that staff take.
#[derive(Clone, Copy, PartialEq)]
enum Asked {
    /// No line is above any listed price of its product.
    Within,
    /// A line is above every listed price of its product.
    Above,
    /// The rule leaves room, such as a price between two listed ones, or nothing is listed.
    Unsaid,
}

fn some_method(rng: &mut Rng) -> Method {
    rng.pick(&[None, None, Some(CASH), Some(CASH), Some(1), Some(2)])
}

/// Where money went, in the words of the report of a day.
#[derive(Clone, Copy, PartialEq)]
enum Flow {
    Received,
    Refunded,
    Expenses,
    Suppliers,
    Freight,
    Moved,
    /// Money suppliers gave for returned goods.
    Returned,
}

const FLOWS: [(Flow, &str); 7] = [
    (Flow::Returned, "received_from_suppliers_cents"),
    (Flow::Received, "received_cents"),
    (Flow::Refunded, "refunded_cents"),
    (Flow::Expenses, "expenses_cents"),
    (Flow::Suppliers, "paid_to_suppliers_cents"),
    (Flow::Freight, "freight_cents"),
    (Flow::Moved, "moved_cents"),
];

/// Money that came in (above zero) or went out.
#[derive(Clone, Copy)]
struct Money {
    shop: usize,
    day: u32,
    method: usize,
    flow: Flow,
    amount: i64,
}

/// Cash moved from one drawer to another, or from or to nobody.
#[derive(Clone)]
struct CashMove {
    id: i64,
    from: Option<usize>,
    to: Option<usize>,
    amount: i64,
    voided: bool,
}

/// One count of a drawer, what it should have held at that moment, and the difference that was
/// allowed then.
#[derive(Clone)]
struct Tally {
    id: i64,
    counted: i64,
    expected: i64,
    allowed: i64,
    by_owner: bool,
    /// The owner has accepted it.
    accepted: bool,
}

impl Tally {
    fn matches(&self) -> bool {
        (self.counted - self.expected).abs() <= self.allowed
    }
}

/// What the owner sends to accept a day: what is there now, or something out of date.
#[derive(Clone, Copy, Debug)]
enum Seeing {
    Now,
    OlderCount,
    OtherAmount,
}

/// Money taken for sales, which can be voided.
#[derive(Clone)]
struct Receipt {
    id: i64,
    /// Only known of one that was taken for the customer.
    number: String,
    /// Who paid.
    who: Option<usize>,
    /// The shop that took the money.
    shop: usize,
    /// What went to each sale, by sale index.
    parts: Vec<(usize, i64)>,
    /// The rest, which the customer left with the shop that took the money.
    rest: i64,
    /// Taken for the customer and not for one chosen sale, even if it paid only one.
    shared: bool,
    method: usize,
    voided: bool,
}

impl Receipt {
    fn amount(&self) -> i64 {
        self.parts.iter().map(|part| part.1).sum::<i64>() + self.rest
    }
}

/// What a correction of a debt from before sends: what is owed now, or what was owed in all.
/// Exactly one of them is right.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Owing {
    due: Option<i64>,
    total: Option<i64>,
}

impl Owing {
    fn due(due: i64) -> Self {
        Self {
            due: Some(due),
            total: None,
        }
    }

    fn total(total: i64) -> Self {
        Self {
            due: None,
            total: Some(total),
        }
    }
}

/// Money that a customer had paid ahead and got back.
#[derive(Clone)]
struct Payback {
    number: String,
    shop: usize,
    who: usize,
    amount: i64,
}

/// Goods a customer brought back: what was handed over in money, and what was taken off each
/// sale, by sale index.
#[derive(Clone)]
struct Return {
    id: i64,
    number: String,
    shop: usize,
    refund: i64,
    /// What was not handed over but left with the shop, as money ahead.
    kept: i64,
    credits: Vec<(usize, i64)>,
    value: i64,
    /// The sale whose goods these are, where that is known.
    from: Option<usize>,
    /// Whether the goods came back without their sale.
    loose: bool,
    customer: Option<usize>,
    by: Sender,
    /// Part of a correction, which leaves the line of its own.
    corrects: bool,
}

/// A sale as a correction of another one asks for it, with the prices of that moment.
#[derive(Clone, Debug)]
struct Selling {
    items: Vec<Item>,
    level: Option<usize>,
    voucher: Option<i64>,
    paid: i64,
    customer: Option<usize>,
    parts: Vec<(usize, i64)>,
}

/// What the price list says of one line of a sale.
#[derive(Clone, Copy, Debug)]
struct Priced {
    level: usize,
    /// The customer's usual level decided it.
    customers: bool,
    list: Option<i64>,
    /// The price at every level, and what the code holds: the goods, and how many pieces of them.
    listed: Levels,
    holds: (usize, i64),
}

/// Whether the prices of a correction need the right to type prices from who approves it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Typed {
    /// Each is of the list, now or when somebody asked, or of the sale itself.
    Fine,
    NeedsRight,
    /// The rule leaves room, such as for the price that free goods keep.
    Unsaid,
}

/// A correction of a sale as somebody asks for it.
#[derive(Clone, Debug)]
struct Asking {
    sale: usize,
    by: Sender,
    reason: &'static str,
    note: Option<&'static str>,
    /// Sale line index, how many come off it, and how far off the returned ones that were seen
    /// are.
    less: Vec<(usize, i64, i64)>,
    method: Method,
    more: Option<Selling>,
}

/// A correction of a sale that somebody asked for.
#[derive(Clone)]
struct Wish {
    id: i64,
    asked: Asking,
    /// Prices of what is sold more, as they were when somebody asked.
    prices: Vec<Priced>,
    /// How many of each line of the sale had come back then.
    returned: Vec<i64>,
    status: &'static str,
    answered_by: Option<Sender>,
    answer: Option<&'static str>,
    /// The return and the sale it became, by index.
    back: Option<usize>,
    sold: Option<usize>,
}

/// Goods of a line that were not found: the shop, the code that was sold and how many of it.
#[derive(Clone)]
struct Lost {
    shop: usize,
    product: usize,
    qty: i64,
    /// The correction.
    wish: usize,
    /// The code got or lost a link after it was sold. Whose count takes the goods off the list
    /// is then not said.
    relinked: bool,
}

impl Wish {
    /// Goods that never left the shop with this sale.
    fn never_sent(&self) -> bool {
        matches!(self.asked.reason, "not_found" | "typed_wrong")
    }

    fn less(&self) -> Vec<(usize, i64, bool)> {
        let less = self.asked.less.iter();
        less.map(|&(line, qty, _)| (line, qty, false)).collect()
    }
}

/// What a request says the person saw: the right value plus this. A value cannot be below zero,
/// so a difference that would take it there goes the other way.
fn seen_sent(right: i64, off: i64) -> i64 {
    if right + off < 0 {
        right - off
    } else {
        right + off
    }
}

/// Whether a return says what would be handed back, and how far off it is.
fn some_seen(rng: &mut Rng) -> Option<i64> {
    match rng.below(100) {
        0..55 => None,
        55..88 => Some(0),
        _ => Some(rng.pick(&[1, -1, 1_009])),
    }
}

/// What a return sends as `only_this_sale`: left out, or no, which means the same, or yes.
/// Its own numbers, so that the run's operations do not depend on what is drawn here.
fn some_only(rng: &Rng) -> Option<bool> {
    let mut aside = Rng(rng.0 ^ 0x5A1E_0F1D_5A1E_0F1D);
    match aside.below(100) {
        0..55 => None,
        55..65 => Some(false),
        _ => Some(true),
    }
}

/// What a return sends as `keep_rest`: left out, or no, which means the same, or yes. Seldom yes
/// together with `only`, which is refused. Its own numbers, as above.
fn some_keep(rng: &Rng, only: bool) -> Option<bool> {
    let mut aside = Rng(rng.0 ^ 0x2EE9_2E57_2EE9_2E57);
    match aside.below(100) {
        0..8 => Some(true),
        8..18 => Some(false),
        18..45 if !only => Some(true),
        _ => None,
    }
}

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

/// A line of a sale or purchase as it is sent.
#[derive(Clone, Copy, Debug)]
struct Item {
    product: usize,
    qty: i64,
    price: Option<i64>,
    discount: Option<i64>,
    foc: bool,
    /// Price level named on the line.
    level: Option<usize>,
}

impl Item {
    /// What the line costs after its own discount, or the rule it breaks.
    /// `list` is the price used when none is typed.
    fn amount(&self, list: Option<i64>) -> Result<i64, &'static str> {
        let discount = self.discount.unwrap_or(0);
        if self.foc {
            return if discount > 0 {
                Err("discount_too_large")
            } else {
                Ok(0)
            };
        }
        let gross = self.qty * self.price.or(list).ok_or("price_missing")?;
        if discount > gross {
            return Err("discount_too_large");
        }
        Ok(gross - discount)
    }
}

/// Shares `total` in proportion to `weights`: cents left over go one each to the largest
/// remainders, and equal remainders to the earliest line.
fn split(total: i64, weights: &[i64]) -> Vec<i64> {
    let all: i64 = weights.iter().sum();
    if all == 0 {
        return vec![0; weights.len()];
    }
    let mut shares: Vec<i64> = weights.iter().map(|w| total * w / all).collect();
    // Stable sort: equal remainders stay in line order.
    let mut order: Vec<usize> = (0..weights.len()).collect();
    order.sort_by_key(|&i| -(total * weights[i] % all));
    let left = total - shares.iter().sum::<i64>();
    for &i in order.iter().take(left as usize) {
        shares[i] += 1;
    }
    shares
}

/// A voucher's discount is split in whole kyat if it and every line are whole, else in cents.
/// Says which it was.
fn split_discount(discount: i64, amounts: &[i64]) -> (Vec<i64>, bool) {
    if discount % 100 != 0 || amounts.iter().any(|a| a % 100 != 0) {
        return (split(discount, amounts), false);
    }
    let kyat: Vec<i64> = amounts.iter().map(|a| a / 100).collect();
    let shares = split(discount / 100, &kyat);
    (shares.iter().map(|share| share * 100).collect(), true)
}

/// What `r` of `qty` pieces are worth, in whole kyat if all of them are.
fn worth_of(net: i64, r: i64, qty: i64) -> i64 {
    if net % 100 == 0 {
        net / 100 * r / qty * 100
    } else {
        net * r / qty
    }
}

/// The next whole kyat, in cents.
fn whole_kyat(cents: i64) -> i64 {
    (cents + 99) / 100 * 100
}

impl Item {
    /// The same line typed in whole kyat. A discount stays on its side of the amount.
    fn in_kyat(mut self, list: Option<i64>) -> Self {
        self.price = self.price.or(list.filter(|_| !self.foc)).map(whole_kyat);
        self.discount = self.discount.map(whole_kyat);
        self
    }
}

/// Sale index and line index.
type LineId = (usize, usize);

/// What `n` of `of` pieces are worth when `k` went before them. All parts together give `total`.
fn share(total: i64, k: i64, n: i64, of: i64) -> i64 {
    total * (k + n) / of - total * k / of
}

/// What the goods of one sale line cost, in pieces of the code whose stock they left.
///
/// Pieces that were not there leave at an estimate. The next goods that come in cover them, and
/// tell what they really cost. Goods that come back on the voucher first cancel what is still
/// missing of their own line, at the estimate. Only the others have a real cost to come back at.
/// A link of the code closes the line: it covers all that is missing, like goods that come in.
#[derive(Clone, Copy, Default)]
struct Goods {
    sold: i64,
    /// The cost at the sale, with the estimate in it. Reports keep it.
    cost: i64,
    /// Pieces that are still missing, and what those are taken to cost.
    open: i64,
    estimate: i64,
    /// How many of the missing ones goods that came in have covered, and how many a return has
    /// cancelled.
    covered: i64,
    cancelled: i64,
    /// The real cost of what was in stock at the sale and of what was covered since.
    real: i64,
    /// A link of the code covered some of them. It changes no rule, and is only kept to be noted.
    linked: bool,
}

/// What of a sale comes back into stock: the pieces that cancel missing ones, and the rest.
#[derive(Clone, Copy)]
struct Again {
    cancelled: Layer,
    rest: Layer,
}

impl Again {
    fn value(&self) -> i64 {
        self.cancelled.1 + self.rest.1
    }
}

impl Goods {
    /// What comes back at the cost of the sale, `before` pieces having come back earlier.
    fn at_cost_of_sale(&self, before: i64, n: i64) -> i64 {
        share(self.cost, before, n, self.sold)
    }

    /// `n` of the missing pieces are no longer missing. Returns their part of the estimate. The
    /// parts run over what is left: 2 cents for four pieces go as 0, 0, 1 and 1.
    fn close(&mut self, n: i64) -> i64 {
        let part = share(self.estimate, 0, n, self.open);
        self.open -= n;
        self.estimate -= part;
        part
    }

    /// Goods that came in cover some of the missing pieces. With `link`, the code is being linked.
    fn cover(&mut self, (qty, cost): Layer, link: bool) {
        self.close(qty);
        self.covered += qty;
        self.real += cost;
        self.linked |= link;
    }

    /// `n` sound pieces come back on the voucher. `before` pieces came back earlier, with the
    /// broken ones, which cancelled nothing.
    fn come_back(&mut self, before: i64, n: i64) -> Again {
        let mut again = Again {
            cancelled: (0, 0),
            rest: (0, 0),
        };
        // Earlier pieces that came back at a real cost, or stay broken with the sale.
        let earlier = before - self.cancelled;
        let cancelled = n.min(self.open);
        if cancelled > 0 {
            again.cancelled = (cancelled, self.close(cancelled));
            self.cancelled += cancelled;
        }
        // Nothing of the line is missing any more when there is a rest, so all of its real cost
        // is known.
        let rest = n - cancelled;
        if rest > 0 {
            assert_eq!((self.open, self.estimate), (0, 0));
            let kept = self.sold - self.cancelled;
            again.rest = (rest, share(self.real, earlier, rest, kept));
        }
        again
    }
}

/// What a line sold below zero was taken to cost, for all its pieces, when nobody had entered a
/// cost yet. It never changes.
#[derive(Clone, Copy)]
struct Presumed {
    cost: i64,
    /// Nothing tells what such goods cost, so this is what they were sold for.
    unknown: bool,
}

#[derive(Clone)]
struct Line {
    id: i64,
    /// The code that was sold, the code whose stock moved, and the pieces in each.
    product: usize,
    stock: usize,
    units: i64,
    qty: i64,
    /// After the line's own discount.
    amount: i64,
    discount: i64,
    /// Share of the voucher's discount.
    share: i64,
    foc: bool,
    /// The price of one, before discounts.
    price: i64,
    /// The level whose price was charged, if it was a list price.
    level: Option<usize>,
    /// The cost at the sale, and what is known of the goods since.
    cost: i64,
    goods: Goods,
    /// The cost as it was booked on the day of the sale. A void does not change it.
    booked: i64,
    presumed: Option<Presumed>,
    /// How many links had been made when it was sold.
    since: usize,
    /// Broken and sound units together, and the broken ones alone.
    returned: i64,
    broken: i64,
    /// Units that a correction says were never sent.
    unsent: i64,
    /// A void has changed the cost since the sale.
    recosted: bool,
}

impl Line {
    /// Whether its code has another link now, `link`, than when it was sold.
    fn relinked(&self, link: Option<(usize, i64)>) -> bool {
        link.unwrap_or((self.product, 1)) != (self.stock, self.units)
    }

    fn net(&self) -> i64 {
        self.amount - self.share
    }

    /// What is left to refund.
    fn refundable(&self) -> i64 {
        self.net() - worth_of(self.net(), self.returned, self.qty)
    }
}

#[derive(Clone)]
struct Sale {
    id: i64,
    shop: usize,
    number: String,
    /// The customer it is made out to.
    customer: Option<usize>,
    lines: Vec<Line>,
    discount: i64,
    total: i64,
    /// The value of its own goods that came back. It does not change what is owed.
    returned: i64,
    /// All money received for it.
    paid: i64,
    /// What returns of its customer took off it, whichever sale the goods were from, and what was
    /// paid of it with money ahead.
    credited: i64,
    /// The part of `credited` that was paid with money ahead.
    ahead: i64,
    /// Money was handed back for goods of it.
    refunded: bool,
    /// The day of a debt from before. Every other sale is of today.
    old: Option<&'static str>,
    /// What was owed for a debt from before, before and after each change. The first is the entry.
    changes: Vec<(i64, i64)>,
}

impl Sale {
    fn due(&self) -> i64 {
        self.total - self.paid - self.credited
    }

    /// What was really given for it: money, and what returns took off it, but not money ahead.
    fn given(&self) -> i64 {
        self.paid + self.credited - self.ahead
    }
}

/// Goods that came in at the door: the server's id, the shop, whom it is from, and the
/// purchase it is joined to.
#[derive(Clone)]
struct Paper {
    id: i64,
    shop: usize,
    /// The supplier.
    party: usize,
    voucher: Option<usize>,
}

#[derive(Clone)]
struct Order {
    id: i64,
    shop: usize,
    /// Whether it is by the customer who buys on credit. Otherwise it has no customer.
    customer: bool,
    lines: Vec<OrderLine>,
    /// The sales it became, oldest first.
    sales: Vec<usize>,
    settled: bool,
    cancelled: bool,
}

/// A line of an order, with the stock and pack size its product had when the order was entered.
#[derive(Clone, Copy)]
struct OrderLine {
    product: usize,
    qty: i64,
    stock: usize,
    units: i64,
}

/// A quantity and its total cost.
type Layer = (i64, i64);

fn sum(layers: &[Layer]) -> Layer {
    let add = |all: Layer, layer: &Layer| (all.0 + layer.0, all.1 + layer.1);
    layers.iter().fold((0, 0), add)
}

/// Takes up to `n` pieces from the oldest layers, and returns them as the layers they were.
fn take_front(layers: &mut Vec<Layer>, n: i64) -> Vec<Layer> {
    let mut taken = Vec::new();
    let mut wanted = n;
    while wanted > 0 && !layers.is_empty() {
        let (qty, cost) = layers[0];
        if qty <= wanted {
            join(&mut taken, &[layers.remove(0)]);
        } else {
            let part = cost * wanted / qty;
            layers[0] = (qty - wanted, cost - part);
            join(&mut taken, &[(wanted, part)]);
        }
        wanted -= qty.min(wanted);
    }
    taken
}

/// Adds layers at the back. Neighbours whose pieces cost the same whole cents are one layer.
fn join(layers: &mut Vec<Layer>, others: &[Layer]) {
    for &(qty, cost) in others {
        match layers.last_mut() {
            Some(last)
                if last.1 % last.0 == 0 && cost % qty == 0 && last.1 / last.0 == cost / qty =>
            {
                *last = (last.0 + qty, last.1 + cost);
            }
            _ => layers.push((qty, cost)),
        }
    }
}

/// Whether goods count as those of a purchase where one cost `cents`. A piece of what is left of
/// goods that did not divide evenly can cost a cent more.
fn is_alike((qty, cost): Layer, cents: i64) -> bool {
    cost / qty == cents || cost == qty * (cents + 1)
}

/// Takes up to `n` pieces of goods that cost `cents` like this, the oldest of them first.
fn take_alike(layers: &mut Vec<Layer>, n: i64, cents: i64) -> Vec<Layer> {
    let mut taken = Vec::new();
    let mut wanted = n;
    let mut place = 0;
    while wanted > 0 && place < layers.len() {
        let (qty, cost) = layers[place];
        if !is_alike((qty, cost), cents) {
            place += 1;
        } else if qty <= wanted {
            taken.push(layers.remove(place));
            wanted -= qty;
        } else {
            let part = cost * wanted / qty;
            layers[place] = (qty - wanted, cost - part);
            taken.push((wanted, part));
            wanted = 0;
        }
    }
    taken
}

/// What goods that go back with their purchase can meet in the shop, the first time and when a
/// void plays it again.
const SENT_BACK: [[&str; 2]; 5] = [
    [
        "supplier return of goods that are not the oldest",
        "replayed supplier return of goods that are not the oldest",
    ],
    [
        "supplier return of goods that are partly gone",
        "replayed supplier return of goods that are partly gone",
    ],
    [
        "supplier return of goods that are all gone",
        "replayed supplier return of goods that are all gone",
    ],
    [
        "supplier return of goods that cost a cent more",
        "replayed supplier return of goods that cost a cent more",
    ],
    [
        "supplier return leaving neighbours that are one layer again",
        "replayed supplier return leaving neighbours that are one layer again",
    ],
];

/// One shop's stock of a product: layers, oldest first, or below zero the pieces it lacks.
#[derive(Clone, Default)]
struct Shelf {
    layers: Vec<Layer>,
    /// Pieces given out that were not there, and what they were taken to cost.
    owed: Layer,
    /// Whose pieces those are, oldest first: the sale line, or nobody's for what left otherwise.
    /// Goods that come in cover them in this order, but what the shop owes is taken to cost the
    /// same for every piece of it.
    queue: Vec<(Option<LineId>, i64)>,
}

impl Shelf {
    /// Quantity and value, both below zero when pieces are owed.
    fn total(&self) -> Layer {
        let (qty, cost) = sum(&self.layers);
        (qty - self.owed.0, cost - self.owed.1)
    }

    /// Takes out `n` pieces and returns them as layers. Pieces the shop does not have make a
    /// last layer, priced by `known`, a quantity and its cost, or free without it.
    fn take(&mut self, n: i64, known: Option<Layer>) -> Vec<Layer> {
        let mut taken = take_front(&mut self.layers, n);
        let short = n - sum(&taken).0;
        if short > 0 {
            let cost = known.map_or(0, |(qty, cost)| cost * short / qty);
            self.owed = (self.owed.0 + short, self.owed.1 + cost);
            self.queue.push((None, short));
            join(&mut taken, &[(short, cost)]);
        }
        taken
    }

    /// Takes out `n` pieces that go back to the supplier. `lot` is what came in with the purchase
    /// that the return names: all its goods of this product together, in the pieces of today.
    /// Goods that cost the same leave first, neighbours of the same cost become one layer, and then
    /// the oldest others leave. Without it, the oldest leave. Also returns which of `SENT_BACK` this met.
    fn send_back(
        &mut self,
        n: i64,
        lot: Option<Layer>,
        known: Option<Layer>,
    ) -> (i64, [bool; SENT_BACK.len()]) {
        let Some((pieces, landed)) = lot else {
            return (sum(&self.take(n, known)).1, Default::default());
        };
        let cents = landed * n / pieces / n;
        let oldest_stays = self.layers.first().is_some_and(|&l| !is_alike(l, cents));
        let alike = take_alike(&mut self.layers, n, cents);
        let (found, worth) = sum(&alike);
        // What lay on both sides of them can be one layer now. Nothing is joined after the others
        // have left.
        let left = std::mem::take(&mut self.layers);
        join(&mut self.layers, &left);
        let joined = self.layers.len() < left.len();
        let others = sum(&self.take(n - found, known)).1;
        let met = [
            found > 0 && oldest_stays,
            found > 0 && found < n,
            found == 0,
            alike.iter().any(|&(qty, cost)| cost == qty * (cents + 1)),
            joined,
        ];
        (worth + others, met)
    }

    /// Takes out `n` pieces for a sale line. What is missing waits in the queue in its name.
    fn sell(&mut self, n: i64, known: Option<Layer>, line: LineId) -> Goods {
        let before = self.owed;
        let cost = sum(&self.take(n, known)).1;
        let (short, estimate) = (self.owed.0 - before.0, self.owed.1 - before.1);
        if short > 0 {
            self.queue.last_mut().unwrap().0 = Some(line);
        }
        Goods {
            sold: n,
            cost,
            open: short,
            estimate,
            real: cost - estimate,
            ..Goods::default()
        }
    }

    /// Brings in layers, which first cover what is owed. Returns the cost correction: how far
    /// what the covered pieces were taken to cost differs from what they turned out to cost.
    /// Also returns which sale lines were covered, and at what cost.
    fn put(&mut self, arriving: &[Layer]) -> (i64, Vec<(LineId, Layer)>) {
        self.put_beside((0, 0), arriving)
    }

    /// The goods of one return line come in. Those that cancel missing pieces of their own line
    /// leave the queue first, and the others keep their place. The rest comes in as with `put`.
    /// What the shop owes goes down in one step for both, so it is rounded once.
    ///
    /// With `own`, as for a sale at a presumed cost, the cancelled pieces take along what they
    /// themselves were taken to cost, as far as the shop still owes that much, and the last
    /// missing piece takes all that is left. Only then the rest comes in.
    fn come_back(&mut self, line: LineId, again: &Again, own: bool) -> (i64, Vec<(LineId, Layer)>) {
        if again.cancelled.0 > 0 {
            let place = self.queue.iter().position(|entry| entry.0 == Some(line));
            let place = place.expect("missing pieces of this line");
            self.leave_queue(place, again.cancelled.0);
        }
        let rest = (again.rest.0 > 0).then_some(again.rest);
        if own && again.cancelled.0 > 0 {
            let (qty, cost) = again.cancelled;
            let (owed, worth) = self.owed;
            let gone = if owed == qty { worth } else { cost.min(worth) };
            self.owed = (owed - qty, worth - gone);
            let (diff, covered) = self.put(rest.as_slice());
            return (gone - cost + diff, covered);
        }
        self.put_beside(again.cancelled, rest.as_slice())
    }

    /// `put`, where the owed pieces in `cancelled` have left the queue already, at that value.
    fn put_beside(&mut self, cancelled: Layer, arriving: &[Layer]) -> (i64, Vec<(LineId, Layer)>) {
        let mut rest = arriving.to_vec();
        let mut lines = Vec::new();
        let covered = (self.owed.0 - cancelled.0).min(sum(&rest).0);
        let mut correction = 0;
        if cancelled.0 + covered > 0 {
            let mut used = take_front(&mut rest, covered);
            correction = self.settle(cancelled.0 + covered) - cancelled.1 - sum(&used).1;
            // The oldest missing pieces get the oldest of these goods.
            let mut left = covered;
            while left > 0 {
                let (line, missing) = self.queue[0];
                let n = missing.min(left);
                let cost = sum(&take_front(&mut used, n)).1;
                lines.extend(line.map(|line| (line, (n, cost))));
                self.leave_queue(0, n);
                left -= n;
            }
        }
        join(&mut self.layers, &rest);
        (correction, lines)
    }

    /// `n` pieces are no longer owed. Returns their part of what all of them were taken to cost.
    fn settle(&mut self, n: i64) -> i64 {
        let (owed, assumed) = self.owed;
        let dropped = assumed * n / owed;
        self.owed = (owed - n, assumed - dropped);
        dropped
    }

    fn leave_queue(&mut self, place: usize, n: i64) {
        self.queue[place].1 -= n;
        if self.queue[place].1 == 0 {
            self.queue.remove(place);
        }
    }
}

/// `added` holds stock code, pieces and landed value of each arrival, `sent` the lines as typed.
#[derive(Clone)]
struct Purchase {
    id: i64,
    shop: usize,
    number: String,
    supplier: usize,
    /// Each line as it can go back to the supplier.
    lines: Vec<Bought>,
    /// What returned goods took off it.
    credited: i64,
    added: Vec<(usize, i64, i64)>,
    sent: Vec<Item>,
    voided: bool,
    /// Stock it brought was in a code that has been linked since.
    frozen: bool,
    has_foc: bool,
    goods: i64,
    freight: i64,
    freight_method: usize,
    payments: Vec<Payment>,
    old: Option<Before>,
}

/// What only a debt from before to a supplier has.
#[derive(Clone)]
struct Before {
    date: &'static str,
    /// What was owed when it was entered, before and after each change. The first is the entry.
    changes: Vec<(i64, i64)>,
}

impl Purchase {
    fn paid(&self) -> i64 {
        let kept = self.payments.iter().filter(|p| !p.voided);
        kept.map(|p| p.amount).sum()
    }

    fn due(&self) -> i64 {
        self.goods - self.paid() - self.credited
    }

    fn void_payments(&mut self) {
        self.payments.iter_mut().for_each(|p| p.voided = true);
    }
}

#[derive(Clone)]
struct Payment {
    id: i64,
    amount: i64,
    method: usize,
    voided: bool,
}

/// One line of a purchase: its sale units, and what they cost after both discounts and without
/// transport.
#[derive(Clone)]
struct Bought {
    id: i64,
    product: usize,
    /// The code whose stock the goods joined, and the pieces in each unit then.
    stock: usize,
    per: i64,
    units: i64,
    net: i64,
    /// How many links had been made then.
    since: usize,
}

/// What a piece of a code has become through links.
#[derive(Clone, Copy)]
struct Place {
    code: usize,
    units: i64,
    /// How many links it went through.
    links: usize,
    /// The code they were of was linked since and stands alone again.
    again: bool,
    /// They stopped at a later code, which was linked since and stands alone again.
    between: bool,
}

/// How goods move that left or came in before some links were made.
#[derive(Clone, Copy)]
enum How {
    Return,
    Less,
    Good,
    ToSupplier,
}

/// By `How`: goods from before their code became a pack, which has another size or piece since,
/// goods that were a pack already, which has another size or piece since, goods that two links
/// turned into pieces, and goods whose code stands alone again.
const PLACES: [[&str; 4]; 4] = [
    [
        "return of goods from before their pack, which changed since",
        "return of a pack that changed since",
        "return through two links",
        "return while the code stands alone again",
    ],
    [
        "correction taking off goods from before their pack, which changed since",
        "correction taking off a pack that changed since",
        "correction taking off goods through two links",
        "correction taking off goods while the code stands alone again",
    ],
    [
        "found good from before their pack, which changed since",
        "pack found good that changed since",
        "found good through two links",
        "found good while the code stands alone again",
    ],
    [
        "supplier return of goods from before their pack, which changed since",
        "supplier return of a pack that changed since",
        "supplier return through two links",
        // This is refused, which is noted as such.
        "supplier return while the code stands alone again",
    ],
];

/// Goods that went back to a supplier.
#[derive(Clone)]
struct Back {
    id: i64,
    shop: usize,
    supplier: usize,
    /// Purchase index.
    purchase: Option<usize>,
    lines: Vec<BackLine>,
    total: i64,
    refunds: Vec<Payment>,
    /// What was taken off each purchase, by purchase index.
    credits: BTreeMap<usize, i64>,
    voided: bool,
    /// A code its goods left has become a packing code since, even if unlinked again.
    frozen: bool,
}

impl Back {
    fn received(&self) -> i64 {
        let kept = self.refunds.iter().filter(|p| !p.voided);
        kept.map(|p| p.amount).sum()
    }

    fn credited(&self) -> i64 {
        self.credits.values().sum()
    }

    fn open(&self) -> i64 {
        if self.voided {
            0
        } else {
            self.total - self.received() - self.credited()
        }
    }
}

#[derive(Clone)]
struct BackLine {
    /// Line of the purchase the return names.
    bought: Option<usize>,
    /// The code whose stock the goods left, and how many of its pieces.
    stock: usize,
    pieces: i64,
    /// In sale units of the code that was named.
    units: i64,
    amount: i64,
    /// Whether the price was agreed, and not left to what was paid.
    typed: bool,
    /// What the goods cost when they left, and what they should have cost without purchases
    /// voided since.
    cost: i64,
    right: i64,
}

/// Pieces of one purchase line that went back together.
#[derive(Clone, Copy)]
struct Part {
    units: i64,
    amount: i64,
    typed: bool,
}

/// What `units` more pieces of a line of `all` pieces, paid `net`, give without a price, after
/// `parts` went back in this order. Can be below nothing, or above what is left to give.
///
/// All pieces together give their share. What was given without a price counts as it is, and
/// what was given at an agreed price as the share of its place among the parts.
fn fair_for(net: i64, all: i64, parts: &[Part], units: i64) -> i64 {
    let share = |k: i64| worth_of(net, k, all);
    let (mut before, mut counted) = (0, 0);
    for part in parts {
        counted += if part.typed {
            share(before + part.units) - share(before)
        } else {
            part.amount
        };
        before += part.units;
    }
    share(before + units) - counted
}

/// A return to a supplier as it is sent.
#[derive(Clone, Debug)]
struct Returning {
    purchase: Option<usize>,
    supplier: Option<usize>,
    lines: Vec<BackSent>,
    received: Option<i64>,
    method: Method,
}

#[derive(Clone, Copy, Debug)]
struct BackSent {
    /// Index of the purchase line, where the return names a purchase.
    line: usize,
    product: usize,
    qty: i64,
    sale_unit: bool,
    price: Option<i64>,
    /// Names its product although the return names a purchase.
    bare: bool,
}

/// Broken goods taken back, and what still waits to be checked.
#[derive(Clone)]
struct Broken {
    id: i64,
    from: Origin,
    /// What each unit had become when the goods came back: a code and its pieces. Also how many
    /// links had been made by then, and through how many of them the goods went.
    held: usize,
    each: i64,
    since: usize,
    links: usize,
    /// Units taken back on this line, and those still waiting.
    qty: i64,
    left: i64,
}

#[derive(Clone, Copy)]
enum Origin {
    /// Sale index, line index, and the units of the line returned before this return line.
    Sale(usize, usize, i64),
    Loose,
}

#[derive(Clone, Copy, Debug)]
enum Outcomes {
    Damaged,
    Good,
    Missing,
}

#[derive(Clone)]
struct Expense {
    id: i64,
    shop: usize,
    amount: i64,
    method: usize,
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
    supplier_returns: i64,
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
    /// What is still on the way, in the order it was sent.
    way: Vec<Layer>,
    /// A void has changed the value of what is on the way.
    recosted: bool,
    /// How many counts have named this product.
    counts: u32,
    /// Some of it was settled as lost.
    lost: bool,
    /// A recount has taken back units put down to miscounting.
    shrunk: bool,
    /// The sender has corrected how many it sent.
    corrected: bool,
    /// Pieces the latest correction added to goods still on the way.
    added: i64,
}

impl Carried {
    fn new(product: usize, sent: i64, way: Vec<Layer>) -> Self {
        Self {
            product,
            sent,
            counted: None,
            received: 0,
            ignored: 0,
            way,
            recosted: false,
            counts: 0,
            lost: false,
            shrunk: false,
            corrected: false,
            added: 0,
        }
    }

    fn way_qty(&self) -> i64 {
        sum(&self.way).0
    }

    /// Units counted that neither arrived nor were explained.
    fn claimed(&self) -> i64 {
        (self.counted.unwrap_or(0) - self.received - self.ignored).max(0)
    }

    /// Claimed beyond what is on the way.
    fn extra(&self) -> i64 {
        (self.claimed() - self.way_qty()).max(0)
    }

    /// On the way and not claimed.
    fn missing(&self) -> i64 {
        (self.way_qty() - self.claimed()).max(0)
    }

    fn is_uncounted(&self) -> bool {
        self.way_qty() > 0 && self.counted.is_none()
    }

    fn is_open(&self) -> bool {
        self.way_qty() > 0 || self.extra() > 0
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
    /// A purchase arrival of goods that were all free.
    free: bool,
    /// One side of a code being linked.
    link: bool,
    /// The side that covers what was missing of that code.
    covers: bool,
    /// The shop did not hold all it gave out when this was posted.
    short: bool,
    /// What all its pieces were taken to cost where nobody had entered a cost.
    presumed: Option<i64>,
    /// What came in with the purchase that a return to a supplier names, in pieces of this code.
    lot: Option<Layer>,
    /// Says nothing about what the product costs: goods of a sale with such a cost that came
    /// back, the packs that a link covered at one, and goods that only changed places while
    /// nothing was known.
    silent: bool,
}

#[derive(Clone, Copy)]
enum Kind {
    /// Purchase index.
    Bought(usize),
    /// Opening stock, a positive count, or goods found again.
    Added,
    /// Added among many corrections without a cost: guessed like a return without its sale.
    Guessed,
    Removed,
    /// Onto the way, by transfer index.
    Sent(usize),
    /// Off the way into this shop, by transfer index.
    Arrived(usize),
    /// Sale index and line index.
    Sold((usize, usize)),
    /// The sale line, and how much of it had been returned before.
    Returned((usize, usize), i64),
    /// Returned from a sale that took its goods from another product's stock.
    Brought,
    /// Returned without its sale.
    Loose,
    /// Broken goods of a sale found good under the code whose stock the sale took: the sale line,
    /// how much of it was returned or decided before, and how much of it these are. Both count
    /// what left that stock. Links there and back can have made more pieces of it.
    GoodOfSale((usize, usize), i64, i64),
    /// Back to a supplier: return index and line index.
    SentBack((usize, usize)),
    /// The same goods, come back because the return was voided.
    CameBack((usize, usize)),
    /// Found good in another code than the sale took them from.
    GoodKept,
    /// Broken goods without a sale found good.
    GoodLoose,
}

impl Move {
    /// Whether goods of this value say what the product costs: bought, or entered by opening
    /// stock or a count, and neither free nor worth nothing. A guessed cost was not entered.
    fn is_certain(&self, value: i64) -> bool {
        matches!(self.kind, Kind::Bought(_) | Kind::Added)
            && value > 0
            && !self.free
            && !self.silent
    }

    /// Whether goods arrive somewhere.
    fn is_inflow(&self) -> bool {
        !matches!(
            self.kind,
            Kind::Removed | Kind::Sold(_) | Kind::Sent(_) | Kind::SentBack(_)
        )
    }
}

/// Where a replay found the cost of goods a shop does not hold.
enum Source {
    LastIn,
    FirstEntered,
    Uncertain,
    Presumed,
    Booked,
}

/// The history of one product played again. Voided purchases are not in `moves`.
///
/// A replay is made only while a purchase is voided, so every movement in it was booked before
/// the last void of the code.
#[derive(Default)]
struct Replay {
    held: [Shelf; SHOPS],
    /// Quantity and value of the latest inflow with a certain cost, and of the latest of any.
    latest: Option<(i64, i64)>,
    latest_any: Option<(i64, i64)>,
    /// The right value of each movement.
    values: Vec<i64>,
    /// Net value received by transfer.
    moved: [i64; SHOPS],
    /// Layers on the way, by transfer index.
    way: BTreeMap<usize, Vec<Layer>>,
    /// The goods of each sale line, as they are in this history.
    lines: BTreeMap<LineId, Goods>,
    noted: BTreeSet<&'static str>,
    /// What each line of a return to a supplier cost.
    sent_back: BTreeMap<(usize, usize), i64>,
    /// Shops where this replay changed what goods found good are worth.
    good_recosted: BTreeSet<usize>,
}

impl Replay {
    fn of(moves: &[Move]) -> Self {
        let mut replay = Self::default();
        for (i, step) in moves.iter().enumerate() {
            let (shop, qty) = (step.shop, step.qty);
            let value = match step.kind {
                Kind::Bought(_) | Kind::Added | Kind::Brought | Kind::GoodKept => {
                    replay.put_in(shop, &[(qty, step.booked)], step.covers);
                    step.booked
                }
                Kind::Removed => sum(&replay.take(moves, i)).1,
                Kind::SentBack(line) => {
                    let known = replay.known(moves, i);
                    let (cost, met) = replay.held[shop].send_back(qty, step.lot, known);
                    let names = SENT_BACK.iter().zip(met).filter(|found| found.1);
                    replay.noted.extend(names.map(|(names, _)| names[1]));
                    replay.sent_back.insert(line, cost);
                    cost
                }
                Kind::CameBack(line) => {
                    let value = replay.sent_back[&line];
                    replay.put(shop, &[(qty, value)]);
                    value
                }
                Kind::Sent(transfer) => {
                    let taken = replay.take(moves, i);
                    let cost = sum(&taken).1;
                    join(replay.way.entry(transfer).or_default(), &taken);
                    replay.moved[shop] -= cost;
                    cost
                }
                Kind::Arrived(transfer) => {
                    let way = replay.way.get_mut(&transfer).unwrap();
                    let arriving = take_front(way, qty);
                    let value = sum(&arriving).1;
                    replay.put(shop, &arriving);
                    replay.moved[shop] += value;
                    value
                }
                Kind::Sold(line) => {
                    // Sale lines count in packs, the movement in pieces.
                    let known = replay.known(moves, i);
                    let goods = replay.held[shop].sell(qty, known, line);
                    replay.lines.insert(line, goods);
                    goods.cost
                }
                Kind::Returned(line, before) => replay.come_back(moves, i, line, before),
                Kind::GoodOfSale(line, before, part) => {
                    let value = replay.lines[&line].at_cost_of_sale(before, part);
                    if part != qty && value != step.value {
                        replay
                            .noted
                            .insert("void re-costing goods found good after links there and back");
                    }
                    replay.put(shop, &[(qty, value)]);
                    value
                }
                Kind::Loose | Kind::GoodLoose | Kind::Guessed => {
                    let value = replay.loose_cost(moves, i);
                    replay.put(shop, &[(qty, value)]);
                    value
                }
            };
            if step.is_inflow() && !step.silent {
                replay.latest_any = Some((qty, value));
                if step.is_certain(value) {
                    replay.latest = Some((qty, value));
                }
            }
            let good = matches!(step.kind, Kind::GoodOfSale(..) | Kind::GoodLoose);
            if good && value != step.value {
                replay.good_recosted.insert(shop);
            }
            replay.values.push(value);
        }
        replay
    }

    fn put(&mut self, shop: usize, arriving: &[Layer]) {
        self.put_in(shop, arriving, false);
    }

    /// The same for goods that may be the side of a link that covers what is missing.
    fn put_in(&mut self, shop: usize, arriving: &[Layer], link: bool) {
        let done = self.held[shop].put(arriving);
        self.cover(done, link);
    }

    /// What goods that came in did to the missing pieces: the correction, and whose they were.
    fn cover(&mut self, (correction, covered): (i64, Vec<(LineId, Layer)>), link: bool) {
        if correction != 0 {
            self.noted.insert("void replay covering below zero");
        }
        for (line, part) in covered {
            self.lines.get_mut(&line).unwrap().cover(part, link);
        }
    }

    /// Goods come back on the voucher of `line`, by the same rule as the first time. What is
    /// missing is what this history leaves missing, whatever was missing then.
    fn come_back(&mut self, moves: &[Move], i: usize, line: LineId, before: i64) -> i64 {
        let Move {
            shop, qty, silent, ..
        } = moves[i];
        let goods = self.lines.get_mut(&line).unwrap();
        let again = goods.come_back(before, qty);
        let covered_otherwise =
            goods.covered > 0 && again.rest.1 != goods.at_cost_of_sale(before, again.rest.0);
        let missing = self.held[shop].owed.0;
        // The goods of a sale at a presumed cost are the ones that teach nothing.
        let done = self.held[shop].come_back(line, &again, silent);
        if silent && again.cancelled.0 > 0 {
            self.noted
                .insert("replayed return cancelling pieces at their own presumed cost");
        }
        let covers = again.rest.0 > 0 && missing > again.cancelled.0;
        if covers {
            self.cover(done, false);
        }
        if again.cancelled.0 > 0 {
            if covers {
                self.noted
                    .insert("replayed return cancelling and covering missing pieces");
            }
            self.noted
                .insert("replayed return cancelling missing pieces");
            let sold = |m: &&Move| matches!(m.kind, Kind::Sold(of) if of == line);
            if moves.iter().find(sold).is_some_and(|m| !m.short) {
                self.noted
                    .insert("replayed return cancelling pieces that were there at first");
            }
        }
        if again.rest.0 > 0 {
            if again.cancelled.0 > 0 {
                self.noted
                    .insert("replayed return partly cancelled and partly at the real cost");
            }
            if covered_otherwise {
                self.noted
                    .insert("replayed return of pieces covered at another cost");
            }
        }
        again.value()
    }

    /// The layers that movement `i` takes out, below zero if need be.
    fn take(&mut self, moves: &[Move], i: usize) -> Vec<Layer> {
        let known = self.known(moves, i);
        self.held[moves[i].shop].take(moves[i].qty, known)
    }

    /// What prices the pieces that movement `i` lacks, if it lacks some.
    fn known(&mut self, moves: &[Move], i: usize) -> Option<Layer> {
        let Move {
            shop, qty, short, ..
        } = moves[i];
        (self.held[shop].total().0 < qty).then(|| {
            if !short {
                self.noted.insert("void replay going below zero");
            }
            let (found, source) = self.known_cost(moves, i);
            self.noted.insert(match source {
                Source::LastIn => "replayed shortage costed by last_in",
                Source::FirstEntered => "replayed shortage costed by the first entered cost",
                Source::Uncertain => "replayed shortage costed by an uncertain cost",
                Source::Presumed => "replayed shortage costed by its own estimate",
                Source::Booked => "replayed shortage costed by the booked cost",
            });
            found
        })
    }

    /// Quantity and value that price movement `i` when it needs the newest known cost: the
    /// latest certain one, else the first certain cost ever entered for the code, else the
    /// latest inflow of any kind if it is worth something, else what the movement itself was taken
    /// to cost, else the latest inflow worth nothing, else what the movement was booked at. A
    /// movement that was taken to cost something itself leaves out the first cost ever entered.
    fn known_cost(&self, moves: &[Move], i: usize) -> (Layer, Source) {
        let first = || {
            let entered = |m: &&Move| m.is_certain(m.booked);
            let found = moves.iter().find(entered).map(|m| (m.qty, m.booked));
            found.filter(|_| moves[i].presumed.is_none())
        };
        if let Some(found) = self.latest {
            (found, Source::LastIn)
        } else if let Some(found) = first() {
            (found, Source::FirstEntered)
        } else if let Some(found) = self.latest_any.filter(|any| any.1 > 0) {
            (found, Source::Uncertain)
        } else if let Some(cost) = moves[i].presumed {
            ((moves[i].qty, cost), Source::Presumed)
        } else if let Some(found) = self.latest_any {
            (found, Source::Uncertain)
        } else {
            ((moves[i].qty, moves[i].booked), Source::Booked)
        }
    }

    fn loose_cost(&mut self, moves: &[Move], i: usize) -> i64 {
        let Move { qty, booked, .. } = moves[i];
        if self.latest_any.is_none() && matches!(moves[i].kind, Kind::Loose) {
            self.noted.insert("loose return replayed before any inflow");
        }
        let (units, worth) = self.known_cost(moves, i).0;
        let value = worth * qty / units;
        if value != booked && matches!(moves[i].kind, Kind::Loose) {
            self.noted.insert("void re-costing a loose return");
            if booked == 0 {
                self.noted
                    .insert("void giving a cost to a loose return booked at nothing");
            }
        }
        if value != booked && matches!(moves[i].kind, Kind::Guessed) {
            self.noted
                .insert("void re-costing goods found without a cost");
        }
        value
    }
}

#[derive(Clone, Debug)]
enum Op {
    /// Lines, price level, voucher discount, money paid, the customer if one is named, and the
    /// parts it was paid in as (method, amount). Without parts it is sent as `paid_cents`.
    Sale(
        Vec<Item>,
        Option<usize>,
        Option<i64>,
        i64,
        Option<usize>,
        Vec<(usize, i64)>,
    ),
    /// Sale index, amount and method.
    Receipt(usize, i64, Method),
    /// Customer, amount, how far off the debt that was seen is, and method.
    /// Last whether the rest stays with the shop, where that is sent.
    CustomerPays(usize, i64, i64, Method, Option<bool>),
    /// Customer, amount of the money ahead that is given back, how far off what was seen is, and
    /// method.
    Payback(usize, i64, i64, Method),
    /// Customer, what they had paid ahead before the shop began, how far off what was seen as
    /// that is, and whether staff try it.
    OldAhead(usize, i64, i64, bool),
    /// A sale in cash made while the server could not be reached: lines and the customer.
    Offline(Vec<Item>, Option<usize>),
    /// Sale index, lines of (sale line index, quantity, whether broken), the refund method, and
    /// how far off the refund that was seen is, where one is sent. Last whether only this sale is
    /// touched, and whether the rest stays with the shop, where that is sent.
    Return(
        usize,
        Vec<(usize, i64, bool)>,
        Method,
        Option<i64>,
        Option<bool>,
        Option<bool>,
    ),
    Purchase(Buying),
    SendBack(Returning),
    /// Return index, money that comes later, and method.
    Receive(usize, i64, Method),
    /// Return index.
    VoidBack(usize),
    /// Return index and index of the money that came.
    VoidRefund(usize, usize),
    /// A purchase that corrects another: its index, the reason, and the new purchase.
    Replace(usize, Option<&'static str>, Buying),
    /// The shop's switches: refuses to sell what it does not have, takes money for any shop's
    /// sales, and starts a sale at the customer's price level.
    Switch(bool, bool, bool),
    /// The credit customer's usual price level.
    CustomerPrice(Option<usize>),
    /// Purchase index, money paid later, and method.
    Pay(usize, i64, Method),
    /// Purchase index and payment index.
    VoidPayment(usize, usize),
    /// Broken entry, quantity and outcome.
    Check(usize, i64, Outcomes),
    /// Code, and the base and pieces to link it to, or nothing to unlink it.
    Link(usize, Option<(usize, i64)>),
    VoidPurchase(usize),
    Expense(i64, Method),
    VoidExpense(usize),
    /// Whether it comes in, the other shop, and the amount.
    Move(bool, Option<usize>, i64),
    VoidMove(usize),
    /// Whether staff count, and what they type.
    Drawer(bool, i64),
    /// The owner accepts today's last count.
    Accept(Seeing),
    /// Receipt index.
    VoidReceipt(usize),
    /// The shop's opening cash and allowed difference. One that is left out stays.
    CashAmounts(Option<i64>, Option<i64>),
    /// Product, quantity change, unit cost, and whether it is a count.
    Adjust(usize, i64, i64, bool),
    /// Many products of the shop at once, and whether it is a count.
    AdjustMany(Vec<Correction>, bool),
    /// Receiving shop and lines of (product, quantity, requested quantity).
    Transfer(usize, Vec<(usize, i64, Option<i64>)>),
    /// Transfer index and lines of (product, quantity counted).
    Count(usize, Vec<(usize, i64)>),
    /// Transfer index and lines of (product, quantity, explanation).
    Settle(usize, Vec<(usize, i64, Fate)>),
    /// Transfer index and lines of (product, how many were really sent).
    Correct(usize, Vec<(usize, i64)>),
    /// Code and lines of (price level, its own price, or nothing or 0 to remove it).
    Prices(usize, Vec<(usize, Option<i64>)>),
    /// A return without its sale: lines of (product, quantity, unit price, whether broken), and
    /// the customer if one is named, the refund method, and the refund that was seen and whether
    /// the rest stays with the shop as above.
    Loose(
        Vec<(usize, i64, i64, bool)>,
        Option<usize>,
        Method,
        Option<i64>,
        Option<bool>,
    ),
    /// Debts from before as (customer, number as typed, date, what is owed), and whether staff
    /// try to enter them.
    OldDebts(Vec<(usize, String, &'static str, i64)>, bool),
    /// Sale index of a debt from before, what is right of it, what the person saw as owed and,
    /// where they say it, as the total, and whether staff try it.
    CorrectOld(usize, Owing, (i64, Option<i64>), bool),
    /// The same two of debts to suppliers, with the supplier and the purchase index. A correction
    /// has what was owed when the debt was entered, and what the person saw as that.
    OldPurchases(Vec<(usize, String, &'static str, i64)>, bool),
    CorrectOldPurchase(usize, i64, i64, bool),
    /// Somebody asks for a correction of a sale.
    Ask(Asking),
    /// Correction index, how far off the refund that was seen is, and who allows it.
    Approve(usize, i64, Sender),
    /// Correction index, the reason if one is given, and who refuses.
    Refuse(usize, Option<&'static str>, Sender),
    /// Correction index. Only who asked can do it.
    Withdraw(usize),
}

/// One line of a correction of many products: the code named, the change in its units, the cost
/// of one of them where it is sent, and how far off the stock that was seen is.
#[derive(Clone, Copy, Debug)]
struct Correction {
    code: usize,
    change: i64,
    unit: Option<i64>,
    off: i64,
}

/// A purchase as it is sent: lines in purchase units, voucher discount, freight, money paid.
#[derive(Clone, Debug)]
struct Buying {
    supplier: usize,
    items: Vec<Item>,
    voucher: Option<i64>,
    freight: i64,
    paid: Option<i64>,
    method: Method,
    freight_method: Method,
}

impl Op {
    fn kind(&self) -> &'static str {
        match self {
            Op::Sale(..) => "sale",
            Op::Receipt(..) => "receipt",
            Op::CustomerPays(..) => "customer payment",
            Op::Payback(..) => "money ahead given back",
            Op::OldAhead(..) => "money ahead from before",
            Op::Offline(..) => "offline sale",
            Op::Return(..) => "return",
            Op::Purchase(..) => "purchase",
            Op::SendBack(..) => "supplier return",
            Op::Receive(..) => "supplier money",
            Op::VoidBack(_) => "void supplier return",
            Op::VoidRefund(..) => "void supplier money",
            Op::Replace(..) => "replacement",
            Op::Switch(..) => "shop switch",
            Op::CustomerPrice(_) => "customer price",
            Op::Pay(..) => "supplier payment",
            Op::VoidPayment(..) => "void payment",
            Op::Check(..) => "broken check",
            Op::VoidPurchase(_) => "void purchase",
            Op::Expense(..) => "expense",
            Op::Move(..) => "cash move",
            Op::VoidMove(_) => "void cash move",
            Op::Drawer(..) => "drawer count",
            Op::Accept(_) => "accept",
            Op::VoidReceipt(_) => "void receipt",
            Op::CashAmounts(..) => "cash amounts",
            Op::VoidExpense(_) => "void expense",
            Op::Adjust(.., true) => "count",
            Op::Adjust(.., false) => "opening",
            Op::AdjustMany(..) => "many corrections",
            Op::Transfer(..) => "transfer",
            Op::Count(..) => "transfer count",
            Op::Settle(..) => "settlement",
            Op::Correct(..) => "correction",
            Op::Prices(..) => "price change",
            Op::Loose(..) => "loose return",
            Op::Link(..) => "link",
            Op::OldDebts(..) => "old debts",
            Op::CorrectOld(..) => "old debt correction",
            Op::Ask(_) => "correction asked for",
            Op::Approve(..) => "correction approved",
            Op::Refuse(..) => "correction refused",
            Op::Withdraw(_) => "correction withdrawn",
            Op::OldPurchases(..) => "old supplier debts",
            Op::CorrectOldPurchase(..) => "old supplier debt correction",
        }
    }

    /// Only for the owner. Staff try these too.
    fn is_owners(&self) -> bool {
        matches!(
            self,
            Op::OldDebts(..)
                | Op::CorrectOld(..)
                | Op::OldPurchases(..)
                | Op::CorrectOldPurchase(..)
                | Op::OldAhead(..)
        )
    }

    /// Settings take no key.
    fn takes_key(&self) -> bool {
        !matches!(
            self,
            Op::Link(..)
                | Op::Switch(..)
                | Op::CashAmounts(..)
                | Op::CustomerPrice(_)
                | Op::Prices(..)
        )
    }
}

/// Each refusal lists every rule the request breaks; the server may name any one of them.
type Outcome = Result<Value, Vec<&'static str>>;

#[derive(Clone, Default)]
struct Model {
    /// Layers of each (shop, product).
    stock: [[Shelf; UNITS.len()]; SHOPS],
    sales: Vec<Sale>,
    purchases: Vec<Purchase>,
    backs: Vec<Back>,
    expenses: Vec<Expense>,
    transfers: Vec<Transfer>,
    totals: [Totals; SHOPS],
    /// Movements of each product, and the value each shop has booked as received by transfer.
    log: [Vec<Move>; UNITS.len()],
    moved: [[i64; UNITS.len()]; SHOPS],
    /// Base and pieces of each packing code.
    links: [Option<(usize, i64)>; UNITS.len()],
    /// Every time a code that stood alone was linked, in order: the code, its base and the pieces.
    /// Goods of the code became pieces then. A link that only changes turns nothing into pieces,
    /// as a packing code has no goods of its own.
    turned: Vec<(usize, usize, i64)>,
    /// The prices each code has of its own.
    own: [Levels; UNITS.len()],
    /// The group of each code. An empty one is none.
    groups: [&'static str; UNITS.len()],
    /// Shops that refuse a sale of what they do not have.
    strict: [bool; SHOPS],
    takes_all: [bool; SHOPS],
    uses_customer_prices: [bool; SHOPS],
    /// Shops where whoever takes returns also takes goods without a voucher.
    without_voucher: [bool; SHOPS],
    customer_level: Option<usize>,
    broken: Vec<Broken>,
    orders: Vec<Order>,
    arrivals: Vec<Paper>,
    /// Money taken for sales and paid back for returns. The rest of the money is kept with the
    /// purchases, expenses and cash moves, so that undoing them takes it along.
    taken: Vec<Money>,
    cash_moves: Vec<CashMove>,
    receipts: Vec<Receipt>,
    returns: Vec<Return>,
    wishes: Vec<Wish>,
    /// What each customer has with each shop, and how much was entered as being there from before.
    ahead: [[i64; CUSTOMERS]; SHOPS],
    from_before: [[i64; CUSTOMERS]; SHOPS],
    paybacks: Vec<Payback>,
    /// What a refused request cannot take away, because the customer got it back in money.
    missing: i64,
    /// Sales of each shop's pass.
    offline: [i64; SHOPS],
    /// How often each situation with money ahead was accepted.
    met: BTreeMap<&'static str, usize>,
    /// What corrections say was not found, until it is counted.
    lost: Vec<Lost>,
    /// The business date, which vouchers are shown with.
    today: String,
    /// What each drawer should have held when the owner last accepted the day.
    accepted_at: [Option<i64>; SHOPS],
    /// Change that stays in each drawer, and how far a count may be off.
    opening: [i64; SHOPS],
    allowed: [i64; SHOPS],
    counts: [Vec<Tally>; SHOPS],
    /// The shop whose count was just wrong, so that it is often followed up.
    miscounted: Option<usize>,
    /// Drawers whose cash has moved away from what was last counted.
    moved_on: [bool; SHOPS],
    /// How often this run sells or picks goods the shop does not have.
    short_percent: usize,
    /// Rare situations the accepted operations have reached.
    noted: BTreeSet<&'static str>,
    /// What the last refused correction of many products says with each code it may name.
    refused: Vec<(&'static str, Value)>,
    /// Accepted corrections of debts from before as they were typed, to be typed again.
    typed: Vec<(usize, Owing, (i64, Option<i64>))>,
    typed_purchases: Vec<(usize, i64, i64)>,
    /// The last change of a debt from before, if what money ahead pays of it counts as owed.
    /// Whether the list of changes tells it like this or as it is in `Sale::changes` is not said.
    without_ahead: (i64, i64),
    /// What screens showed of customers' debts from before: the sale, its due and its total.
    screens: Vec<(usize, i64, i64)>,
}

/// What can be changed of the shops and the customer.
type Settings = (
    [bool; SHOPS],
    [bool; SHOPS],
    [bool; SHOPS],
    [i64; SHOPS],
    [i64; SHOPS],
    Option<usize>,
);

impl Model {
    fn settings(&self) -> Settings {
        (
            self.strict,
            self.takes_all,
            self.uses_customer_prices,
            self.opening,
            self.allowed,
            self.customer_level,
        )
    }

    /// Whether this person may take goods back without a voucher in the shop they signed in to.
    fn may_take_loose(&self, shop: usize, who: &Helper) -> bool {
        who.old_returns || (who.returns && self.without_voucher[shop])
    }

    /// Staff give back no more than the price list asks.
    fn asked(&self, lines: &[(usize, i64, i64, bool)]) -> Asked {
        let of_line = |&(code, _, price, _): &(usize, i64, i64, bool)| {
            let listed = (1..=3).filter_map(|level| self.list_price(code, level));
            let listed: Vec<i64> = listed.collect();
            if listed.is_empty() {
                Asked::Unsaid
            } else if listed.iter().all(|&list| price <= list) {
                Asked::Within
            } else if listed.iter().all(|&list| price > list) {
                Asked::Above
            } else {
                Asked::Unsaid
            }
        };
        let lines: Vec<Asked> = lines.iter().map(of_line).collect();
        [Asked::Above, Asked::Unsaid]
            .into_iter()
            .find(|asked| lines.contains(asked))
            .unwrap_or(Asked::Within)
    }

    /// Every movement of money that stands.
    fn money(&self) -> Vec<Money> {
        let at = |shop, method, flow, amount| Money {
            shop,
            day: TODAY,
            method,
            flow,
            amount,
        };
        let mut all = self.taken.clone();
        for e in self.expenses.iter().filter(|e| !e.voided) {
            all.push(at(e.shop, e.method, Flow::Expenses, -e.amount));
        }
        for p in &self.purchases {
            let kept = p.payments.iter().filter(|payment| !payment.voided);
            all.extend(kept.map(|paid| at(p.shop, paid.method, Flow::Suppliers, -paid.amount)));
            if !p.voided && p.freight > 0 {
                all.push(at(p.shop, p.freight_method, Flow::Freight, -p.freight));
            }
        }
        for b in &self.backs {
            let kept = b.refunds.iter().filter(|r| !r.voided);
            all.extend(kept.map(|r| at(b.shop, r.method, Flow::Returned, r.amount)));
        }
        for m in self.cash_moves.iter().filter(|m| !m.voided) {
            all.extend(m.from.map(|shop| at(shop, CASH, Flow::Moved, -m.amount)));
            all.extend(m.to.map(|shop| at(shop, CASH, Flow::Moved, m.amount)));
        }
        all
    }

    fn take_money(&mut self, shop: usize, method: usize, flow: Flow, amount: i64) {
        if amount == 0 {
            return;
        }
        if method != CASH {
            self.noted.insert(if flow == Flow::Refunded {
                "refund other than in cash"
            } else {
                "money taken other than in cash"
            });
        }
        self.taken.push(Money {
            shop,
            day: TODAY,
            method,
            flow,
            amount,
        });
    }

    /// What the drawer of a shop should hold today.
    fn expected(&self, shop: usize) -> i64 {
        let cash = self.money();
        let today = cash
            .iter()
            .filter(|m| (m.shop, m.day, m.method) == (shop, TODAY, CASH));
        self.opening[shop] + today.map(|m| m.amount).sum::<i64>()
    }

    fn wrong_counts(&self, shop: usize) -> usize {
        self.counts[shop].iter().filter(|t| !t.matches()).count()
    }

    /// What is left of the counts since the cash last changed, or of the wrong ones in the whole
    /// day if that is less.
    fn tries_left(&self, shop: usize) -> usize {
        let now = self.expected(shop);
        let recent = self.counts[shop].iter().rev();
        let recent = recent.take_while(|t| t.expected == now).count();
        let wrong = self.wrong_counts(shop);
        TRIES
            .saturating_sub(recent)
            .min(WRONG_IN_ALL.saturating_sub(wrong))
    }

    /// The day's status. The cash counts as changed while it differs from what the drawer should
    /// have held at the last count, so it is unchanged again once it is back at that amount.
    fn day_status(&self, shop: usize) -> &'static str {
        let now = self.expected(shop);
        let Some(last) = self.counts[shop].last() else {
            return "open";
        };
        if self.accepted_at[shop] == Some(now) || (last.expected == now && last.matches()) {
            "closed"
        } else if self.tries_left(shop) == 0 {
            "for_owner"
        } else if last.expected != now {
            "changed"
        } else {
            "count_again"
        }
    }

    /// What a reply about today's drawer must hold.
    fn day_view(&self, shop: usize, staff: bool) -> Value {
        let status = self.day_status(shop);
        let results: Vec<Value> = self.counts[shop]
            .iter()
            .map(|t| {
                let result = if t.matches() {
                    "match"
                } else if t.counted < t.expected {
                    "short"
                } else {
                    "over"
                };
                let hidden = staff && t.by_owner;
                let reason = (!staff && t.accepted).then_some("seen");
                let mut count = json!({ "result": (!hidden).then_some(result),
                    "counted_cents": (!hidden).then_some(t.counted), "accepted_reason": reason });
                // The newest count has no id until the reply has been read.
                if t.id != 0 {
                    count["id"] = t.id.into();
                }
                count
            })
            .collect();
        let mut view = json!({ "status": status, "counts": results });
        // How many tries a closed day has left is not said.
        if status != "closed" {
            view["tries_left"] = self.tries_left(shop).into();
        }
        if !staff {
            view["expected_cents"] = self.expected(shop).into();
        }
        view
    }

    /// Notes drawers whose cash left what was counted, or came back to it.
    fn watch_drawers(&mut self) {
        for shop in 0..SHOPS {
            let Some(last) = self.counts[shop].last() else {
                continue;
            };
            if let Some(accepted) = self.accepted_at[shop] {
                if accepted != self.expected(shop) {
                    self.noted.insert("accepted day opened again");
                } else if last.expected != accepted {
                    self.noted.insert("day closed at the accepted amount");
                }
            }
            if self.wrong_counts(shop) >= WRONG_IN_ALL
                && last.expected != self.expected(shop)
                && self.day_status(shop) == "for_owner"
            {
                self.noted.insert("changed day left to the owner");
            }
            if last.expected != self.expected(shop) {
                self.moved_on[shop] = true;
                self.noted.insert("drawer changed after a count");
            } else if std::mem::take(&mut self.moved_on[shop]) {
                self.noted
                    .insert("drawer back at the amount that was counted");
            }
        }
    }

    fn count_drawer(&mut self, shop: usize, staff: bool, counted: i64) -> Outcome {
        match self.day_status(shop) {
            "closed" => return Err(vec!["already_closed"]),
            "for_owner" if staff => return Err(vec!["waiting_for_owner"]),
            "for_owner" => {
                let now = self.expected(shop);
                let recent = self.counts[shop].iter().rev();
                let recent = recent.take_while(|t| t.expected == now).count();
                self.noted.insert(if recent >= TRIES {
                    "owner counting after five wrong counts"
                } else {
                    "owner counting after ten wrong counts in all"
                });
            }
            "changed" => {
                self.noted.insert("counted again after a change");
            }
            _ => {}
        }
        let tally = Tally {
            id: 0,
            counted,
            expected: self.expected(shop),
            allowed: self.allowed[shop],
            by_owner: !staff,
            accepted: false,
        };
        let right = tally.matches();
        if right && counted != tally.expected {
            self.noted.insert("count right within the difference");
        }
        self.counts[shop].push(tally);
        // A newer count takes the place of what the owner accepted.
        self.accepted_at[shop] = None;
        self.moved_on[shop] = false;
        self.miscounted = (!right).then_some(shop);
        Ok(self.day_view(shop, staff))
    }

    fn accept(&mut self, shop: usize, seeing: Seeing) -> Outcome {
        if self.counts[shop].is_empty() {
            return Err(vec!["count_first"]);
        }
        let status = self.day_status(shop);
        let mut wrong = Vec::new();
        if status == "closed" {
            wrong.push("already_closed");
        }
        if !matches!(seeing, Seeing::Now) {
            wrong.push("day_changed");
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        let now = self.expected(shop);
        let last = self.counts[shop].last_mut().unwrap();
        if last.expected != now {
            self.noted.insert("changed day accepted");
        }
        last.accepted = true;
        self.accepted_at[shop] = Some(now);
        self.noted.insert("day accepted by the owner");
        self.miscounted = None;
        Ok(json!({}))
    }

    /// Money taken for a sale, kept as a receipt.
    fn issue(&mut self, shop: usize, sale: usize, method: usize, amount: i64) {
        if amount == 0 {
            return;
        }
        self.receipts.push(Receipt {
            id: 0,
            number: String::new(),
            who: self.sales[sale].customer,
            shop,
            parts: vec![(sale, amount)],
            rest: 0,
            shared: false,
            method,
            voided: false,
        });
        self.take_money(shop, method, Flow::Received, amount);
    }

    /// Money taken for the newest sale as it was made.
    fn issue_parts(&mut self, shop: usize, paid: i64, parts: &[(usize, i64)]) {
        let sale = self.sales.len() - 1;
        if parts.is_empty() {
            self.issue(shop, sale, CASH, paid);
        }
        for &(method, amount) in parts {
            self.issue(shop, sale, method, amount);
        }
    }

    /// Notes a situation with money ahead, and counts it.
    fn meet(&mut self, name: &'static str) {
        self.noted.insert(name);
        *self.met.entry(name).or_default() += 1;
    }

    /// What the customer owes this very shop, oldest first.
    fn own_debts(&self, shop: usize, who: usize) -> Vec<usize> {
        let mut debts: Vec<usize> = (0..self.sales.len())
            .filter(|&i| {
                let sale = &self.sales[i];
                (sale.shop, sale.customer) == (shop, Some(who)) && sale.due() > 0
            })
            .collect();
        // Stable, as in `debts`.
        debts.sort_by_key(|&i| self.date_of(i));
        debts
    }

    /// What the customer owes the shop is paid with what they have there. Returns what it was.
    fn use_ahead(&mut self, shop: usize, who: usize) -> i64 {
        let debts = self.own_debts(shop, who);
        self.use_ahead_for(shop, who, &debts)
    }

    /// The same for these sales, in this order.
    fn use_ahead_for(&mut self, shop: usize, who: usize, debts: &[usize]) -> i64 {
        let mut used = 0;
        for &i in debts {
            let part = self.sales[i].due().min(self.ahead[shop][who]);
            self.sales[i].credited += part;
            self.sales[i].ahead += part;
            self.ahead[shop][who] -= part;
            used += part;
        }
        if used > 0 && self.uses_kept(shop, who) {
            self.meet("debt or sale paid with the rest of a return");
        }
        used
    }

    /// Whether some of what returns left here must be used by now, as less than that is there.
    fn uses_kept(&self, shop: usize, who: usize) -> bool {
        let theirs = self.returns.iter();
        let theirs = theirs.filter(|r| (r.shop, r.customer) == (shop, Some(who)));
        self.ahead[shop][who] < theirs.map(|r| r.kept).sum()
    }

    /// Takes away money that is not the customer's any more: first what is still there, then what
    /// paid sales, the newest day first and of one day the newest sale. Those are owed again.
    /// Returns how many sales that were. What is missing even then was given back in money.
    fn take_ahead(
        &mut self,
        shop: usize,
        who: usize,
        amount: i64,
    ) -> Result<usize, Vec<&'static str>> {
        let there = self.ahead[shop][who].min(amount);
        self.ahead[shop][who] -= there;
        let mut left = amount - there;
        let mut paid: Vec<usize> = (0..self.sales.len())
            .filter(|&i| {
                let sale = &self.sales[i];
                (sale.shop, sale.customer) == (shop, Some(who)) && sale.ahead > 0
            })
            .collect();
        paid.sort_by_key(|&i| (self.date_of(i), i));
        let mut again = 0;
        for i in paid.into_iter().rev() {
            if left == 0 {
                break;
            }
            let part = self.sales[i].ahead.min(left);
            if part < self.sales[i].ahead {
                self.meet("sale paid ahead owed again in part");
            }
            if self.sales[i].old.is_some() {
                self.meet("old debt paid ahead owed again");
            }
            if self.sales[i].refunded {
                self.meet("sale paid ahead owed again after money was handed back");
            }
            self.sales[i].ahead -= part;
            self.sales[i].credited -= part;
            left -= part;
            again += 1;
        }
        if left > 0 {
            self.missing = left;
            return Err(vec!["money_given_back"]);
        }
        if again > 1 {
            self.meet("several sales paid ahead owed again");
        }
        Ok(again)
    }

    fn has_ahead(&self, shop: usize, who: usize) -> i64 {
        self.ahead[shop].get(who).copied().unwrap_or(0)
    }

    /// Money ahead is given back from the drawer.
    fn pay_back(
        &mut self,
        shop: usize,
        who: usize,
        amount: i64,
        off: i64,
        method: Method,
    ) -> Outcome {
        if who >= CUSTOMERS {
            return Err(vec!["not_found"]);
        }
        let mut wrong = Vec::new();
        if amount <= 0 {
            wrong.push("invalid_amount");
        }
        if off != 0 {
            wrong.push("ahead_changed");
        }
        if amount > self.has_ahead(shop, who) {
            wrong.push("more_than_ahead");
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        self.ahead[shop][who] -= amount;
        self.meet(if self.ahead[shop][who] == 0 {
            "all money ahead given back"
        } else {
            "part of the money ahead given back"
        });
        if self.uses_kept(shop, who) {
            self.meet("rest of a return given back in money");
        }
        self.totals[shop].refunded += amount;
        self.take_money(shop, method.unwrap_or(CASH), Flow::Refunded, -amount);
        self.paybacks.push(Payback {
            number: String::new(),
            shop,
            who,
            amount,
        });
        Ok(json!({ "ahead_cents": self.ahead[shop][who] }))
    }

    /// Sets what a customer had paid ahead before the shop began. No money moves.
    fn set_old_ahead(
        &mut self,
        shop: usize,
        who: usize,
        amount: i64,
        off: i64,
        staff: bool,
    ) -> Outcome {
        if staff {
            return Err(vec!["forbidden"]);
        }
        let before = self.from_before[shop][who];
        let mut wrong = Vec::new();
        if amount < 0 {
            wrong.push("invalid_amount");
        }
        if off != 0 {
            wrong.push("amount_changed");
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        self.from_before[shop][who] = amount;
        if amount >= before {
            self.ahead[shop][who] += amount - before;
            let used = self.use_ahead(shop, who);
            self.meet(match (amount > before, used) {
                (false, _) => "money from before set to what it was",
                (true, 0) => "money from before raised",
                _ => "money from before raised and paying debts",
            });
        } else {
            // Alone, as another wrong thing is told before this.
            let again = self.take_ahead(shop, who, before - amount)?;
            self.meet(match again {
                0 => "money from before lowered while it was there",
                _ => "money from before lowered after it was used",
            });
        }
        Ok(json!({ "amount_cents": amount, "ahead_cents": self.ahead[shop][who] }))
    }

    /// A sale that took place while the server could not be reached. Nothing is refused, and no
    /// money ahead is touched, as all of it was paid in cash.
    fn sell_offline(&mut self, shop: usize, items: &[Item], who: Option<usize>) -> Outcome {
        let total = items.iter().map(|i| i.qty * i.price.unwrap()).sum();
        let strict = std::mem::take(&mut self.strict[shop]);
        let done = self.sell(shop, items, None, None, total, who);
        self.strict[shop] = strict;
        done?;
        self.issue(shop, self.sales.len() - 1, CASH, total);
        self.offline[shop] += 1;
        if who.is_some_and(|who| self.ahead[shop][who] > 0) {
            self.meet("offline sale to a customer with money ahead");
        }
        Ok(json!({ "total_cents": total }))
    }

    /// The sales a shop can clear for a customer: those with something due that were made
    /// there, or anywhere if it takes money for all. The oldest business day first, then in the
    /// order in which they were made. Debts from before are of days long past.
    fn debts(&self, shop: usize, who: usize) -> Vec<usize> {
        let reach = |s: &Sale| s.shop == shop || self.takes_all[shop];
        let mut debts: Vec<usize> = (0..self.sales.len())
            .filter(|&i| {
                let sale = &self.sales[i];
                sale.customer == Some(who) && sale.due() > 0 && reach(sale)
            })
            .collect();
        // Stable: sales of one day stay in the order in which they were made.
        debts.sort_by_key(|&i| self.date_of(i));
        debts
    }

    fn date_of(&self, sale: usize) -> &str {
        self.sales[sale].old.unwrap_or(&self.today)
    }

    /// Notes what money or a return did to debts from before, before it is booked.
    fn note_old(&mut self, shop: usize, parts: &[(usize, i64)], cleared: &'static str) {
        for &(i, _) in parts {
            let sale = &self.sales[i];
            let Some(date) = sale.old else {
                continue;
            };
            let who = sale.customer;
            self.noted.insert(cleared);
            if sale.shop != shop {
                self.noted.insert("old debt cleared by another shop");
            }
            let open = |j: usize| self.sales[j].customer == who && self.sales[j].due() > 0;
            if (0..i).any(|j| self.sales[j].old.is_none() && open(j)) {
                self.noted
                    .insert("old debt cleared before a sale made earlier");
            }
            if (i + 1..self.sales.len()).any(|j| self.sales[j].old == Some(date) && open(j)) {
                self.noted.insert("old debts of one day cleared in turn");
            }
        }
    }

    fn owed(&self, shop: usize, who: usize) -> i64 {
        let debts = self.debts(shop, who);
        debts.iter().map(|&i| self.sales[i].due()).sum()
    }

    /// Whether the customer owes something that this shop cannot clear.
    fn owes_elsewhere(&self, shop: usize, who: usize) -> bool {
        let theirs = |s: &Sale| s.customer == Some(who) && s.due() > 0;
        !self.takes_all[shop] && self.sales.iter().any(|s| theirs(s) && s.shop != shop)
    }

    /// What of `amount` goes to which debt, oldest first.
    fn share_out(&self, shop: usize, who: usize, amount: i64) -> Vec<(usize, i64)> {
        let mut left = amount;
        let mut parts = Vec::new();
        for i in self.debts(shop, who) {
            let part = self.sales[i].due().min(left);
            if part > 0 {
                parts.push((i, part));
                left -= part;
            }
        }
        parts
    }

    /// A sale that money or a return went to, as the server names it.
    fn went_to(&self, sale: usize, amount: i64) -> Value {
        json!({ "sale_id": self.sales[sale].id, "number": self.sales[sale].number,
            "date": self.date_of(sale), "amount_cents": amount })
    }

    /// What a return of this worth hands back in money.
    fn refund_of(&self, shop: usize, who: Option<usize>, value: i64) -> i64 {
        who.map_or(value, |who| (value - self.owed(shop, who)).max(0))
    }

    /// What is left of the worth of goods of this sale after debts. With `only`, no other sale of
    /// the customer counts. That a part of it may stay with the shop then makes no difference.
    fn refund_of_sale(&self, shop: usize, sale: usize, only: bool, value: i64) -> i64 {
        let record = &self.sales[sale];
        if only {
            (value - record.due()).max(0)
        } else {
            self.refund_of(shop, record.customer, value)
        }
    }

    /// What a return that mends a sale does with what its own debt leaves: what goes back in
    /// money, which is never more than came in for it in money and did not go back yet, and what
    /// stays as money ahead. Without a customer nothing can stay.
    fn split_rest(&self, sale: usize, rest: i64) -> (i64, i64) {
        let record = &self.sales[sale];
        if record.customer.is_none() {
            return (rest, 0);
        }
        let of_it = self.returns.iter().filter(|r| r.from == Some(sale));
        let handed: i64 = of_it.map(|r| r.refund).sum();
        let refund = rest.min((record.paid - handed).max(0));
        (refund, rest - refund)
    }

    /// The worth of goods brought back with their sale, unless more comes back than was sold.
    fn worth(&self, sale: usize, lines: &[(usize, i64, bool)]) -> Option<i64> {
        let mut sold = self.sales[sale].lines.clone();
        let mut worth = 0;
        for &(index, qty, _) in lines {
            let line = &mut sold[index];
            if qty > line.qty - line.returned {
                return None;
            }
            let (before, after) = (line.returned, line.returned + qty);
            worth += worth_of(line.net(), after, line.qty) - worth_of(line.net(), before, line.qty);
            line.returned = after;
        }
        Some(worth)
    }

    /// The worth of a return comes off the customer's debts, and the rest is handed back, or with
    /// `keep` added to what the customer has ahead in this shop. `from` is the sale whose goods
    /// these are, where that is known.
    fn give_back(
        &mut self,
        shop: usize,
        who: Option<usize>,
        from: Option<usize>,
        value: i64,
        keep: bool,
    ) -> (i64, Value) {
        let parts = who.map_or(Vec::new(), |who| self.share_out(shop, who, value));
        let rest = value - parts.iter().map(|part| part.1).sum::<i64>();
        let (refund, kept) = if keep { (0, rest) } else { (rest, 0) };
        self.note_old(shop, &parts, "return taken off an old debt");
        for &(i, amount) in &parts {
            self.sales[i].credited += amount;
            if self.sales[i].shop != shop {
                self.noted.insert("return taken off another shop's sale");
            }
            self.noted.insert(match from {
                None => "return without a sale taken off a debt",
                Some(own) if own == i => "return taken off its own sale",
                Some(_) => "return taken off another sale",
            });
        }
        if parts.len() > 1 {
            self.noted.insert("return taken off several sales");
        }
        if value > 0 {
            if rest == 0 {
                self.noted.insert("return wholly taken off debts");
            } else if !parts.is_empty() && !keep {
                self.noted
                    .insert("return partly taken off and partly handed back");
            }
        }
        if refund > 0 {
            if who.is_some_and(|who| self.owes_elsewhere(shop, who)) {
                self.noted
                    .insert("money handed back while another shop is owed");
            }
            if let Some(own) = from {
                self.sales[own].refunded = true;
            }
        }
        if from.is_none() && who.is_none() {
            self.noted.insert("return without a sale or a customer");
        }
        if let Some(who) = who.filter(|_| keep) {
            self.keep_rest(shop, who, from, kept, &parts);
        }
        let credits = parts.iter().map(|&(i, amount)| self.went_to(i, amount));
        let credits = credits.collect::<Vec<_>>().into();
        self.returns.push(Return {
            id: 0,
            number: String::new(),
            shop,
            refund,
            kept,
            credits: parts,
            value,
            from,
            loose: from.is_none(),
            customer: who,
            by: Sender::Owner,
            corrects: false,
        });
        (refund, credits)
    }

    /// What a return leaves after the debts that it cleared stays with the shop. No money moves.
    fn keep_rest(
        &mut self,
        shop: usize,
        who: usize,
        from: Option<usize>,
        rest: i64,
        cleared: &[(usize, i64)],
    ) {
        if rest == 0 {
            self.meet("return that may leave a rest and does not");
            return;
        }
        self.meet(if from.is_none() {
            "rest of a return without a sale kept"
        } else {
            "rest of a return of a sale kept"
        });
        self.meet(if cleared.is_empty() {
            "rest of a return kept for somebody who owes nothing"
        } else {
            "rest of a return kept after clearing debts"
        });
        if cleared.iter().any(|&(i, _)| self.sales[i].shop != shop) {
            self.meet("rest of a return kept after clearing another shop's sale");
        }
        if from.is_some_and(|own| self.sales[own].ahead > 0) {
            self.meet("rest of a return of a sale paid with money ahead kept");
        }
        if self.takes_all[shop] {
            self.meet("rest of a return kept where payments for all shops are taken");
        }
        if self.owes_elsewhere(shop, who) {
            self.meet("rest of a return kept while another shop is owed");
        }
        if self.ahead[shop][who] > 0 {
            self.meet("rest of a return kept beside money ahead");
        }
        self.ahead[shop][who] += rest;
    }

    /// The worth of goods of one sale comes off what that sale still owes. Of the rest, what came
    /// in as money is handed back, and what remains is added to what the customer has ahead here.
    /// It is not used yet.
    fn give_back_only(&mut self, shop: usize, own: usize, value: i64) -> (i64, Value) {
        let sale = &self.sales[own];
        let part = sale.due().min(value);
        let rest = value - part;
        let (refund, kept) = self.split_rest(own, rest);
        let (paid, ahead) = (sale.paid, sale.ahead);
        let of_others = |r: &&Return| r.from != Some(own);
        let credits = self
            .returns
            .iter()
            .filter(of_others)
            .flat_map(|r| &r.credits);
        let by_others: i64 = credits.filter(|c| c.0 == own).map(|c| c.1).sum();
        let other_debts = sale.customer.is_some_and(|who| {
            let debts = self.debts(shop, who);
            debts.iter().any(|&i| i != own)
        });
        if other_debts && refund > 0 {
            self.noted
                .insert("return of only its sale handed back past another debt");
        }
        if other_debts && part > 0 {
            self.noted
                .insert("return of only its sale taken off it before another debt");
        }
        if part > 0 && refund > 0 {
            self.noted
                .insert("return of only its sale partly taken off and partly handed back");
        }
        if part > 0 && refund == 0 {
            self.noted
                .insert("return of only its sale wholly taken off it");
        }
        // Goods of another sale had already cleared this one.
        if rest > paid + ahead {
            self.meet("return of only its sale keeping what other goods had cleared");
        }
        if rest > 0 {
            if ahead > 0 && paid > 0 {
                self.meet("return of only its sale, paid in money and with money ahead");
            } else if ahead > 0 {
                self.meet("return of only its sale, paid only with money ahead");
            }
            if by_others > 0 {
                self.meet("return of only its sale, which another return had taken something off");
            }
        }
        if kept > 0 {
            self.meet(if refund > 0 {
                "return of only its sale handing back a part and keeping a part"
            } else {
                "return of only its sale keeping all of the rest"
            });
            if refund < paid.min(rest) {
                self.meet("return of only its sale keeping more, as money went back before");
            }
        }
        let parts = if part > 0 {
            vec![(own, part)]
        } else {
            Vec::new()
        };
        self.sales[own].credited += part;
        self.sales[own].refunded |= refund > 0;
        if let Some(who) = self.sales[own].customer {
            self.ahead[shop][who] += kept;
        }
        let credits = parts.iter().map(|&(i, amount)| self.went_to(i, amount));
        let credits = credits.collect::<Vec<_>>().into();
        self.returns.push(Return {
            id: 0,
            number: String::new(),
            shop,
            refund,
            kept,
            credits: parts,
            value,
            from: Some(own),
            loose: false,
            customer: self.sales[own].customer,
            by: Sender::Owner,
            corrects: false,
        });
        (refund, credits)
    }

    /// One payment that clears the customer's oldest debts.
    fn customer_pays(
        &mut self,
        shop: usize,
        who: usize,
        amount: i64,
        off: i64,
        method: Method,
        keep_rest: bool,
    ) -> Outcome {
        let mut wrong = Vec::new();
        if amount <= 0 {
            wrong.push("invalid_amount");
        }
        if who >= CUSTOMERS {
            wrong.push("not_found");
        } else {
            if off != 0 {
                wrong.push("due_changed");
            }
            if amount > self.owed(shop, who) && !keep_rest {
                wrong.push("paid_more_than_due");
            }
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        if self.owes_elsewhere(shop, who) {
            self.noted
                .insert("customer payment leaving another shop's debt");
        }
        let parts = self.share_out(shop, who, amount);
        self.note_old(shop, &parts, "old debt paid by a customer payment");
        let mut sales = Vec::new();
        for &(i, part) in &parts {
            self.sales[i].paid += part;
            let mut row = self.went_to(i, part);
            row["due_cents"] = self.sales[i].due().into();
            sales.push(row);
            if self.sales[i].shop != shop {
                self.noted
                    .insert("customer payment for another shop's sale");
            }
            if self.sales[i].due() > 0 {
                self.noted.insert("customer payment paying a sale in part");
            }
        }
        if parts.len() > 1 {
            self.noted.insert("customer payment over several sales");
        }
        let shops: BTreeSet<usize> = parts.iter().map(|&(i, _)| self.sales[i].shop).collect();
        if shops.len() > 1 {
            self.noted
                .insert("customer payment for sales of several shops");
        }
        let rest = amount - parts.iter().map(|part| part.1).sum::<i64>();
        if rest > 0 {
            self.meet(if parts.is_empty() {
                "payment ahead by somebody who owes nothing"
            } else {
                "payment of a debt with a rest"
            });
            if parts.iter().any(|&(i, _)| self.sales[i].shop != shop) {
                self.meet("payment for another shop's sale with a rest");
            }
            if self.owes_elsewhere(shop, who) {
                self.meet("payment ahead while another shop is owed");
            }
            self.ahead[shop][who] += rest;
        } else if keep_rest {
            self.meet("payment that may leave a rest and does not");
        }
        self.totals[shop].received += amount;
        let method = method.unwrap_or(CASH);
        self.receipts.push(Receipt {
            id: 0,
            number: String::new(),
            who: Some(who),
            shop,
            parts,
            rest,
            shared: true,
            method,
            voided: false,
        });
        self.take_money(shop, method, Flow::Received, amount);
        Ok(json!({ "due_cents": self.owed(shop, who), "sales": sales, "ahead_cents": rest }))
    }

    fn void_receipt(&mut self, index: usize) -> Outcome {
        let receipt = self.receipts.get(index).ok_or(vec!["not_found"])?.clone();
        if receipt.voided {
            return Err(vec!["already_voided"]);
        }
        if receipt
            .parts
            .iter()
            .any(|p| self.sales[p.0].customer.is_none())
        {
            return Err(vec!["credit_needs_customer"]);
        }
        for &(i, amount) in &receipt.parts {
            if self.sales[i].old.is_some() {
                self.noted.insert("void of money of an old debt");
            }
            if self.sales[i].changes.len() > 1 {
                self.noted
                    .insert("void of money of an old debt that was corrected");
            }
            let sale = &mut self.sales[i];
            sale.paid -= amount;
            if sale.refunded {
                self.noted
                    .insert("receipt voided after money was handed back");
            }
            if sale.shop != receipt.shop {
                self.noted.insert("receipt of another shop's sale voided");
            }
        }
        if receipt.parts.len() > 1 {
            self.noted.insert("void of a payment for several sales");
        }
        if let Some(who) = receipt.who {
            if receipt.rest > 0 {
                let there = self.ahead[receipt.shop][who];
                let again = self.take_ahead(receipt.shop, who, receipt.rest)?;
                self.meet(match (again, there) {
                    (0, _) => "void of a rest that was there",
                    (_, 0) => "void of a rest that was all used",
                    _ => "void of a rest that was used in part",
                });
                if !receipt.parts.is_empty() {
                    self.meet("void of a payment of debts with a rest");
                }
                if there > 0 && self.uses_kept(receipt.shop, who) {
                    self.meet("used rest of a voided payment made up for by a return");
                }
            }
            // What is owed again is paid with other money that is there.
            let shops: BTreeSet<usize> = receipt
                .parts
                .iter()
                .map(|&(i, _)| self.sales[i].shop)
                .collect();
            for shop in shops {
                if self.use_ahead(shop, who) > 0 {
                    self.meet("debt of a voided payment paid with money ahead");
                    if shop != receipt.shop {
                        self.meet("the same in another shop than took the payment");
                    }
                }
            }
        }
        self.receipts[index].voided = true;
        let amount = receipt.amount();
        self.totals[receipt.shop].received -= amount;
        self.take_money(receipt.shop, receipt.method, Flow::Received, -amount);
        Ok(json!({}))
    }

    /// Every inflow: below zero it also books the cost correction.
    fn put(&mut self, shop: usize, product: usize, arriving: &[Layer]) -> i64 {
        self.put_in(shop, product, arriving, false)
    }

    /// The same for goods that may be the side of a link that covers what is missing.
    fn put_in(&mut self, shop: usize, product: usize, arriving: &[Layer], link: bool) -> i64 {
        let qty = sum(arriving).0;
        let owed = self.stock[shop][product].owed.0;
        let done = self.stock[shop][product].put(arriving);
        self.cover(shop, done, link, qty < owed)
    }

    /// Books what goods that came in did to the missing pieces: the correction, and whose they
    /// were. `partly` says that some are still missing.
    fn cover(
        &mut self,
        shop: usize,
        (diff, covered): (i64, Vec<(LineId, Layer)>),
        link: bool,
        partly: bool,
    ) -> i64 {
        for ((sale, line), part) in covered {
            // The lines of a sale that is being made are not there yet, but nothing comes in then.
            self.sales[sale].lines[line].goods.cover(part, link);
        }
        self.totals[shop].corrections += diff;
        if diff != 0 {
            self.noted.insert(if partly {
                "stock below zero partly covered with a correction"
            } else {
                "stock below zero wholly covered with a correction"
            });
        }
        diff
    }

    fn record(&mut self, shop: usize, product: usize, qty: i64, kind: Kind, booked: i64) {
        let value = booked;
        let (free, link, covers, short) = (false, false, false, false);
        self.log[product].push(Move {
            shop,
            qty,
            kind,
            booked,
            value,
            free,
            link,
            covers,
            short,
            presumed: None,
            lot: None,
            silent: false,
        });
    }

    /// The code that holds the stock of `code`, and the pieces in one of `code`.
    fn stock_of(&self, code: usize) -> (usize, i64) {
        self.links[code].unwrap_or((code, 1))
    }

    /// What one piece of `code` is by now, which was there when `since` links had been made. Each
    /// link of its code made it that many pieces of another product, whatever happened to the pack
    /// later, and a later link of that product goes on from there. Goods that come `back` from a
    /// customer stop at the first code on this way that stands alone today. All others are where
    /// the links put them.
    fn place(&self, code: usize, since: usize, back: bool) -> Place {
        let later = &self.turned[since..];
        let again = self.links[code].is_none() && later.iter().any(|turned| turned.0 == code);
        let mut place = Place {
            code,
            units: 1,
            links: 0,
            again,
            between: false,
        };
        for &(turned, base, units) in later {
            if turned != place.code {
                continue;
            }
            if back && self.links[turned].is_none() {
                place.between = place.links > 0;
                break;
            }
            place.code = base;
            place.units *= units;
            place.links += 1;
        }
        place
    }

    /// Notes when goods of `product` go somewhere else than new ones of it would. Those that left
    /// were in units of `then`, a code and its pieces, and are now `place` for each of these.
    fn note_place(&mut self, how: How, product: usize, then: (usize, i64), place: Place) {
        let names = PLACES[how as usize];
        let now = (place.code, then.1 * place.units);
        let changed = self.links[product].is_some() && self.stock_of(product) != now;
        if changed && place.links == 1 && then.0 == product {
            self.noted.insert(names[0]);
        }
        if changed && place.links == 0 {
            self.noted.insert(names[1]);
        }
        if place.links > 1 {
            self.noted.insert(names[2]);
        }
        if place.again {
            self.noted.insert(names[3]);
        }
        if place.between {
            self.noted.insert(match how {
                How::Return => "return stopping at a code between",
                How::Less => "correction stopping at a code between",
                How::Good => "found good stopping at a code between",
                How::ToSupplier => unreachable!("goods for a supplier follow all links"),
            });
        }
    }

    /// The pieces that each line of an order was sent. What was sent of something fills the
    /// order's lines of it in their order.
    fn sent(&self, order: &Order) -> Vec<i64> {
        let mut pieces = [0; UNITS.len()];
        for line in order.sales.iter().flat_map(|&v| &self.sales[v].lines) {
            // The same code always counts as the same, with the order line's pack size.
            let ordered = order.lines.iter().find(|l| l.product == line.product);
            let (stock, units) = ordered.map_or((line.stock, line.units), |l| (l.stock, l.units));
            pieces[stock] += (line.qty - line.unsent) * units;
        }
        order
            .lines
            .iter()
            .map(|line| {
                let sent = pieces[line.stock].min(line.qty * line.units);
                pieces[line.stock] -= sent;
                sent
            })
            .collect()
    }

    /// Whether something of an order's line was ordered or bought again by the customer.
    fn had_again(&self, index: usize, line: &OrderLine) -> bool {
        let order = &self.orders[index];
        let same = |product: usize, stock: usize| product == line.product || stock == line.stock;
        let ordered = self.orders[index + 1..].iter().any(|later| {
            later.customer
                && later.shop == order.shop
                && !later.cancelled
                && later.lines.iter().any(|l| same(l.product, l.stock))
        });
        let first = order.sales[0];
        let bought = (first + 1..self.sales.len()).any(|v| {
            let sale = &self.sales[v];
            sale.customer == Some(0)
                && sale.shop == order.shop
                && !order.sales.contains(&v)
                // Goods that a correction says were never sent were not bought either.
                && (sale.lines.iter()).any(|l| l.unsent < l.qty && same(l.product, l.stock))
        });
        ordered || bought
    }

    /// One to three lines of different codes, often of what is about to be sold: the same
    /// quantity, more, less, or the same goods in another code.
    fn some_order_lines(&self, rng: &mut Rng, items: &[Item]) -> Vec<OrderLine> {
        let mut lines: Vec<OrderLine> = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let (mut product, mut qty) = (rng.below(GOODS), 1 + rng.below(5) as i64);
            if !items.is_empty() && rng.chance(75) {
                let item = items[rng.index(items.len())];
                (product, qty) = (
                    item.product,
                    (item.qty + rng.pick(&[-1, 0, 0, 1, 4])).max(1),
                );
                let stock = self.stock_of(product).0;
                let mut codes: Vec<usize> = self.packs_of(stock).iter().map(|p| p.0).collect();
                codes.push(stock);
                if rng.chance(25) {
                    product = codes[rng.index(codes.len())];
                }
            }
            if lines.iter().all(|l| l.product != product) {
                let (stock, units) = self.stock_of(product);
                lines.push(OrderLine {
                    product,
                    qty,
                    stock,
                    units,
                });
            }
        }
        lines
    }

    fn packs_of(&self, base: usize) -> Vec<(usize, i64)> {
        (0..UNITS.len())
            .filter_map(|p| self.links[p].filter(|l| l.0 == base).map(|l| (p, l.1)))
            .collect()
    }

    fn list_price(&self, code: usize, level: usize) -> Option<i64> {
        let (stock, units) = self.stock_of(code);
        let follows = || self.own[stock][level - 1].map(|price| price * units);
        self.own[code][level - 1].or_else(follows)
    }

    /// The level a line sells at: its own, the sale's, the customer's where the shop uses it
    /// and the product has that price, else the shop's. Also whether the customer's decided it.
    fn level_of(
        &self,
        shop: usize,
        code: usize,
        line: Option<usize>,
        sale: Option<usize>,
        named: bool,
    ) -> (usize, bool) {
        if let Some(level) = line.or(sale) {
            return (level, false);
        }
        let usual = self.customer_level;
        let applies = named && self.uses_customer_prices[shop];
        match usual.filter(|&level| applies && self.list_price(code, level).is_some()) {
            Some(level) => (level, true),
            None => (DEFAULT_LEVEL, false),
        }
    }

    /// Line amounts of a sale that breaks no line rule, and their sum.
    fn amounts(
        &self,
        shop: usize,
        items: &[Item],
        sale: Option<usize>,
        named: bool,
    ) -> (Vec<i64>, i64) {
        let amounts: Vec<i64> = items
            .iter()
            .map(|item| {
                let level = self.level_of(shop, item.product, item.level, sale, named).0;
                let list = self.list_price(item.product, level);
                item.amount(list).unwrap_or(0)
            })
            .collect();
        let sum = amounts.iter().sum();
        (amounts, sum)
    }

    /// Pieces the shop holds of `code`, counted in that code.
    fn on_hand(&self, shop: usize, code: usize) -> i64 {
        let (stock, units) = self.stock_of(code);
        self.stock[shop][stock].total().0.div_euclid(units)
    }

    fn is_voided(&self, step: &Move) -> bool {
        matches!(step.kind, Kind::Bought(p) if self.purchases[p].voided)
    }

    /// Cost of `qty` pieces at the newest known cost, or `None` if the product never came in.
    fn newest_cost(&self, product: usize, qty: i64) -> Option<i64> {
        let (units, worth) = self.latest(product)?;
        Some(worth * qty / units)
    }

    /// The newest known cost of one of `code`, rounded down.
    fn unit_cost(&self, code: usize) -> Option<i64> {
        let (stock, units) = self.stock_of(code);
        self.newest_cost(stock, units)
    }

    fn holds_any(&self, shop: usize, product: usize) -> bool {
        self.stock[shop][product].total().0 > 0
    }

    /// Quantity and value of the latest certain inflow anywhere, else of the latest of any.
    fn latest(&self, product: usize) -> Option<Layer> {
        let any = || self.inflows(product).next().map(|m| (m.qty, m.value));
        self.latest_certain(product).or_else(any)
    }

    /// What came in and says something about the cost, the newest first.
    fn inflows(&self, product: usize) -> impl Iterator<Item = &Move> {
        let all = self.log[product].iter().rev();
        all.filter(|m| m.is_inflow() && !m.silent && !self.is_voided(m))
    }

    fn latest_certain(&self, product: usize) -> Option<Layer> {
        let found = self.inflows(product).find(|m| m.is_certain(m.value));
        found.map(|m| (m.qty, m.value))
    }

    /// Whether goods of `product` that only change places say nothing of the cost: they are worth
    /// something, but only because of what somebody took them to cost.
    fn teaches_nothing(&self, product: usize, value: i64) -> bool {
        value > 0 && self.latest(product).is_none_or(|known| known.1 == 0)
    }

    /// What one piece of `code` probably costs: its price at level 1 times the middle share that
    /// the cost has in that price, of all codes of its group where both are known. A packing code
    /// counts if it has a price of its own and had a cost before it was linked.
    fn usual_cost(&self, code: usize) -> Option<i64> {
        let price = i128::from(self.own[code][0]?);
        let shares = self.shares(code);
        if shares.len() < ENOUGH {
            return None;
        }
        let (a, b) = (shares[(shares.len() - 1) / 2], shares[shares.len() / 2]);
        let (share, bottom) = (a.0 * b.1 + b.0 * a.1, 2 * a.1 * b.1);
        // Goods that cost more than they sell for have no real prices.
        if share > bottom {
            return None;
        }
        let top = price * share;
        let rounded = (2 * top + bottom) / (2 * bottom);
        Some(i64::try_from(rounded).unwrap().max(1))
    }

    /// The share that the cost has in the price at level 1, of every code in the group of `code`
    /// where both are known, smallest first.
    fn shares(&self, code: usize) -> Vec<(i128, i128)> {
        let group = self.groups[code];
        if group.is_empty() {
            return Vec::new();
        }
        // Each share as a fraction.
        let share = |p: usize| {
            let (qty, cost) = self.latest_certain(p)?;
            let list = self.own[p][0]?;
            Some((i128::from(cost), i128::from(qty * list)))
        };
        let mut shares: Vec<(i128, i128)> = (0..UNITS.len())
            .filter(|&p| self.groups[p] == group)
            .filter_map(share)
            .collect();
        shares.sort_by(|a, b| (a.0 * b.1).cmp(&(b.0 * a.1)));
        shares
    }

    /// What `pieces` of `code` are taken to cost where nobody entered a cost. `sold_for` is what
    /// they bring after all discounts.
    fn presume(&self, code: usize, pieces: i64, sold_for: i64) -> Presumed {
        let each = self.usual_cost(code);
        let each = each.filter(|each| each * pieces <= MOST);
        Presumed {
            cost: each.map_or(sold_for, |each| each * pieces),
            unknown: each.is_none(),
        }
    }

    /// The part of the cost of goods sold that is only estimated, and the part that is unknown,
    /// because the shop still lacks the goods. It lacks the newest that left its stock in any way
    /// and did not come back whole. Voiding a purchase is no such way.
    fn presumed_costs(&self, shop: usize) -> (i64, i64) {
        let (mut estimated, mut unknown) = (0, 0);
        for code in 0..UNITS.len() {
            let mut missing = self.stock[shop][code].owed.0;
            let out = self.log[code].iter().rev();
            for step in out.filter(|m| m.shop == shop && !m.is_inflow()) {
                let (back, is_unknown) = match step.kind {
                    Kind::Sold((sale, line)) => {
                        let line = &self.sales[sale].lines[line];
                        let is_unknown = line.presumed.is_some_and(|p| p.unknown);
                        ((line.returned - line.broken) * line.units, is_unknown)
                    }
                    _ => (0, false),
                };
                let lacking = (step.qty - back).min(missing);
                missing -= lacking;
                let part = step.presumed.map_or(0, |cost| cost * lacking / step.qty);
                *(if is_unknown {
                    &mut unknown
                } else {
                    &mut estimated
                }) += part;
            }
        }
        (estimated, unknown)
    }

    /// Cost of goods coming back without their sale: nothing, if nobody ever knew one.
    fn loose_cost(&mut self, shop: usize, product: usize, qty: i64) -> i64 {
        let cost = self.newest_cost(product, qty).unwrap_or_else(|| {
            self.noted
                .insert("loose return of goods that never had a cost");
            0
        });
        let newest = self.log[product]
            .iter()
            .rev()
            .find(|m| m.is_inflow() && !self.is_voided(m));
        let entered = |m: &Move| matches!(m.kind, Kind::Bought(_) | Kind::Added);
        if newest.is_some_and(|m| entered(m) && (m.free || m.value == 0)) {
            self.noted.insert("loose return after a free inflow");
        }
        if newest.is_some_and(|m| matches!(m.kind, Kind::Loose) && m.value == 0) && cost == 0 {
            self.noted
                .insert("loose return after another that is worth nothing");
        }
        self.noted.insert(if self.holds_any(shop, product) {
            "loose return of goods the shop holds"
        } else {
            "loose return of goods the shop has none of"
        });
        cost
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
            .all(|(&product, &(qty, _))| self.stock[shop][product].total().0 >= qty)
    }

    /// A purchase's goods can be taken back out unless they were linked since, or the shop lacks
    /// some and may not go below zero.
    fn can_void(&self, index: usize) -> bool {
        let purchase = &self.purchases[index];
        !purchase.frozen && (!self.strict[purchase.shop] || self.holds_all_of(index))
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
        if moves.iter().any(|m| m.link) {
            self.noted.insert("void replaying a link");
        }
        let replay = Replay::of(&moves);
        for (&i, &value) in kept.iter().zip(&replay.values) {
            self.log[product][i].value = value;
        }
        for shop in 0..SHOPS {
            let (mut held, mut value) = self.stock[shop][product].total();
            if shop == at {
                (held, value) = (held - removed.0, value - removed.1);
            }
            let (again, worth) = replay.held[shop].total();
            assert_eq!(again, held, "the replay lost track of the quantity");
            let transferred = replay.moved[shop] - self.moved[shop][product];
            if transferred != 0 {
                self.noted.insert("void re-costing a transfer");
            }
            let correction = worth - value - transferred;
            if correction != 0 && replay.good_recosted.contains(&shop) {
                self.noted.insert("void re-costing goods found good");
            }
            let mut carried = self.transfers.iter().flat_map(|t| &t.lines);
            if correction != 0 && carried.any(|l| l.product == product && l.corrected) {
                self.noted
                    .insert("void with a cost correction after a corrected transfer");
            }
            self.totals[shop].corrections += correction;
            self.stock[shop][product] = replay.held[shop].clone();
            self.moved[shop][product] = replay.moved[shop];
        }
        for (index, transfer) in self.transfers.iter_mut().enumerate() {
            for line in transfer.lines.iter_mut().filter(|l| l.product == product) {
                let way = replay.way.get(&index).cloned().unwrap_or_default();
                let qty = sum(&way).0;
                assert_eq!(
                    qty,
                    line.way_qty(),
                    "the replay lost track of goods on the way"
                );
                if qty > 0 {
                    self.noted.insert("void while goods are on the way");
                }
                if way != line.way {
                    self.noted.insert("void re-costing goods on the way");
                    line.way = way;
                    line.recosted = true;
                }
            }
        }
        for ((back, line), cost) in replay.sent_back {
            let back = &mut self.backs[back];
            if back.lines[line].right != cost && !back.voided {
                self.noted.insert("void re-costing goods sent back");
            }
            back.lines[line].right = cost;
        }
        let usual = self.usual_cost(product);
        for ((sale, line), goods) in replay.lines {
            let line = &mut self.sales[sale].lines[line];
            assert_eq!(
                goods.linked, line.goods.linked,
                "a void changed which lines a link covered"
            );
            if let Some(presumed) = line.presumed.filter(|p| !p.unknown && p.cost == goods.cost)
                && usual.is_some_and(|each| each * goods.sold != presumed.cost)
            {
                self.noted
                    .insert("void keeping an estimate that would be another today");
            }
            line.recosted |= line.cost != goods.cost;
            line.cost = goods.cost;
            line.goods = goods;
        }
        self.noted.extend(replay.noted);
    }

    /// The layers taken out, below zero if need be.
    fn take(&mut self, shop: usize, product: usize, qty: i64) -> Vec<Layer> {
        let known = self.latest(product);
        self.stock[shop][product].take(qty, known)
    }

    /// For what is refused when short: `None` if the shop holds too few.
    fn take_held(&mut self, shop: usize, product: usize, qty: i64) -> Option<Vec<Layer>> {
        (qty <= self.stock[shop][product].total().0).then(|| self.take(shop, product, qty))
    }

    /// The oldest units on the way reach `shop`, as the layers they are.
    fn arrive(&mut self, transfer: usize, line: usize, shop: usize, qty: i64) {
        let carried = &mut self.transfers[transfer].lines[line];
        let arriving = take_front(&mut carried.way, qty);
        let (product, value) = (carried.product, sum(&arriving).1);
        if carried.recosted {
            self.noted.insert("arrival of goods re-costed on the way");
        }
        if self.put(shop, product, &arriving) != 0 {
            self.noted
                .insert("stock below zero covered by a transfer arrival");
        }
        self.moved[shop][product] += value;
        let silent = self.teaches_nothing(product, value);
        self.record(shop, product, qty, Kind::Arrived(transfer), value);
        if silent {
            self.log[product].last_mut().unwrap().silent = true;
            self.noted.insert("arrival that says nothing of the cost");
        }
    }

    /// The claimed units reach the receiver, as far as they are on the way.
    fn let_in(&mut self, transfer: usize, line: usize) -> i64 {
        let to = self.transfers[transfer].to;
        let carried = &self.transfers[transfer].lines[line];
        let qty = carried.claimed().min(carried.way_qty());
        if qty == 0 {
            return 0;
        }
        self.arrive(transfer, line, to, qty);
        self.transfers[transfer].lines[line].received += qty;
        qty
    }

    /// Goods leave the sender's stock and join what is on the way. `None` if it holds too few.
    fn dispatch(&mut self, transfer: usize, line: usize, qty: i64) -> Option<()> {
        let from = self.transfers[transfer].from;
        let product = self.transfers[transfer].lines[line].product;
        let taken = self.take_held(from, product, qty)?;
        let cost = sum(&taken).1;
        self.moved[from][product] -= cost;
        self.record(from, product, qty, Kind::Sent(transfer), cost);
        join(&mut self.transfers[transfer].lines[line].way, &taken);
        Some(())
    }

    /// The sending shop says how many it really sent.
    fn correct(&mut self, index: usize, lines: &[(usize, i64)]) -> Outcome {
        let mut named = BTreeSet::new();
        if !lines.iter().all(|line| named.insert(line.0)) {
            return Err(vec!["product_repeated"]);
        }
        if self.sent_as_packs(index, lines) {
            return Err(vec!["linked_since"]);
        }
        let lines = self.in_pieces(lines);
        let from = self.transfers[index].from;
        let mut broken = Vec::new();
        for &(product, qty) in &lines {
            let transfer = &self.transfers[index];
            let line = transfer.line_of(product).map(|i| &transfer.lines[i]);
            let (sent, way) = line.map_or((0, 0), |line| (line.sent, line.way_qty()));
            if qty > sent && qty - sent > self.stock[from][product].total().0 {
                broken.push("not_enough_stock");
            }
            if sent - qty > way {
                broken.push("already_received");
            }
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        for (product, qty) in lines {
            let found = self.transfers[index].line_of(product);
            let i = found.unwrap_or_else(|| {
                self.noted.insert("new product added by a correction");
                let lines = &mut self.transfers[index].lines;
                lines.push(Carried::new(product, 0, Vec::new()));
                lines.len() - 1
            });
            let line = &mut self.transfers[index].lines[i];
            let (more, way, extra) = (qty - line.sent, line.way_qty(), line.extra());
            let (counted, sent) = (line.counted, line.sent);
            line.sent = qty;
            line.added = 0;
            line.corrected |= more != 0;
            if more > 0 {
                if extra > 0 {
                    self.noted.insert("correction upwards resolving an extra");
                }
                if way > 0 {
                    self.noted
                        .insert("correction upwards on goods still on the way");
                    self.transfers[index].lines[i].added = more;
                }
                self.dispatch(index, i, more).unwrap();
                // Goods the owner once ignored may be the ones the sender adds now.
                let line = &mut self.transfers[index].lines[i];
                let beyond = line.counted.unwrap_or(0) - line.received - line.way_qty();
                line.ignored = line.ignored.min(beyond.max(0));
                self.let_in(index, i);
            } else if more < 0 {
                self.noted.insert(match counted {
                    None => "correction downwards before counting",
                    Some(counted) if counted < sent => "correction downwards after a short count",
                    Some(_) => "correction downwards after a full count",
                });
                self.arrive(index, i, from, -more);
            }
        }
        Ok(json!({}))
    }

    /// True when a line names a packing code that this transfer carried before it was linked.
    fn sent_as_packs(&self, index: usize, lines: &[(usize, i64)]) -> bool {
        lines.iter().any(|&(code, _)| {
            self.links[code].is_some() && self.transfers[index].line_of(code).is_some()
        })
    }

    /// Lines in pieces of the code that holds the stock, a pack and its piece as one.
    fn in_pieces(&mut self, lines: &[(usize, i64)]) -> Vec<(usize, i64)> {
        let mut merged: Vec<(usize, i64)> = Vec::new();
        for &(code, qty) in lines {
            let (product, units) = self.stock_of(code);
            if self.links[code].is_some() {
                self.noted.insert("pack transferred");
            }
            match merged.iter_mut().find(|line| line.0 == product) {
                Some(line) => {
                    line.1 += qty * units;
                    self.noted.insert("pack and piece merged on a transfer");
                }
                None => merged.push((product, qty * units)),
            }
        }
        merged
    }

    fn send_out(&mut self, from: usize, to: usize, lines: &[(usize, i64, Option<i64>)]) -> Outcome {
        let mut broken = Vec::new();
        let mut asked = [0; UNITS.len()];
        let mut named = BTreeSet::new();
        for &(code, qty, _) in lines {
            if !named.insert(code) {
                broken.push("product_repeated");
            }
            let (product, units) = self.stock_of(code);
            asked[product] += qty * units;
            if asked[product] > 0 && asked[product] > self.stock[from][product].total().0 {
                broken.push("not_enough_stock");
            }
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        let lines: Vec<_> = lines.iter().map(|l| (l.0, l.1)).collect();
        let lines = self.in_pieces(&lines);
        let index = self.transfers.len();
        let mut carried = Vec::new();
        for (product, qty) in lines {
            let mut way = Vec::new();
            if qty > 0 {
                way = self.take_held(from, product, qty).unwrap();
                let cost = sum(&way).1;
                self.moved[from][product] -= cost;
                self.record(from, product, qty, Kind::Sent(index), cost);
            } else {
                self.noted.insert("sending none of what was requested");
            }
            carried.push(Carried::new(product, qty, way));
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
        // A code named twice is refused; its pack and piece are one.
        let mut named = BTreeSet::new();
        if !lines.iter().all(|line| named.insert(line.0)) {
            return Err(vec!["product_repeated"]);
        }
        if self.sent_as_packs(index, lines) {
            return Err(vec!["linked_since"]);
        }
        let lines = self.in_pieces(lines);
        let lines = &lines[..];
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
                lines.push(Carried::new(product, 0, Vec::new()));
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
            let (again, over) = (line.counted.is_some(), line.extra() > 0);
            line.counted = Some(qty);
            line.counts += 1;
            // Measured against what had arrived and was on the way before this count.
            let beyond = (qty - line.received - line.way_qty()).max(0);
            if beyond < line.ignored {
                self.noted.insert("recount below the miscounted settlement");
                line.ignored = beyond;
                line.shrunk = true;
            }
            let line = &self.transfers[index].lines[i];
            let beyond_way = line.way_qty() > 0 && line.claimed() > line.way_qty();
            if beyond_way {
                self.noted
                    .insert("count above what was sent with goods on the way");
            }
            let last = self.log[product].last();
            if line.added > 0
                && line.claimed() == line.added
                && last.is_some_and(|m| {
                    matches!(m.kind, Kind::Sent(t) if t == index) && m.qty == line.added
                })
            {
                self.noted
                    .insert("count of exactly what a correction added");
            }
            let arrived = self.let_in(index, i);
            if again && arrived > 0 {
                self.noted.insert("second count bringing more goods");
            }
            let line = &self.transfers[index].lines[i];
            assert!(line.extra() == 0 || line.way_qty() == 0);
            if over && lower && line.extra() == 0 {
                self.noted.insert("extra ended by a lower recount");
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
        for &(code, qty, fate) in lines {
            let (product, units) = self.stock_of(code);
            let qty = qty * units;
            if self.links[code].is_some() {
                self.noted.insert("pack settled");
            }
            let Some(i) = self.transfers[index].line_of(product) else {
                broken.push("not_found");
                continue;
            };
            let line = &self.transfers[index].lines[i];
            let over = line.extra();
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
                    // The loss comes out of the shop's stock, so a shop below zero may refuse it.
                    let Some(taken) = self.take_held(shop, product, qty) else {
                        broken.push("not_enough_stock");
                        continue;
                    };
                    let cost = sum(&taken).1;
                    self.record(shop, product, qty, Kind::Removed, cost);
                    self.totals[shop].counts -= cost;
                    self.transfers[index].lines[i].lost = true;
                }
                Fate::Found => {
                    let value = self.newest_cost(product, qty).unwrap_or_else(|| {
                        self.noted.insert("found goods that never had a cost");
                        0
                    });
                    self.noted.insert(if self.holds_any(to, product) {
                        "found goods the receiver holds"
                    } else {
                        "found goods the receiver has none of"
                    });
                    if self.transfers[index].lines[i].lost {
                        self.noted.insert("found after a loss");
                    }
                    self.put(to, product, &[(qty, value)]);
                    self.record(to, product, qty, Kind::Added, value);
                    self.totals[to].counts += value;
                    self.transfers[index].lines[i].received += qty;
                }
                Fate::AlsoSent => {
                    if self.dispatch(index, i, qty).is_none() {
                        broken.push("not_enough_stock");
                        continue;
                    }
                    self.transfers[index].lines[i].sent += qty;
                    self.noted.insert("extra goods also sent");
                }
                Fate::Miscounted => {
                    self.noted.insert("extra goods miscounted");
                    self.transfers[index].lines[i].ignored += qty;
                }
            }
            self.let_in(index, i);
            let line = &self.transfers[index].lines[i];
            assert!(line.extra() == 0 || line.way_qty() == 0);
            if over > 0 && line.extra() > 0 {
                self.noted
                    .insert("a partial settlement leaves something extra");
            }
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        Ok(json!({}))
    }

    fn void(&mut self, index: usize) {
        if self.purchases[index].has_foc {
            self.noted.insert("void of a purchase with free goods");
        }
        if !self.holds_all_of(index) {
            self.noted.insert("void leaving the shop below zero");
        }
        self.purchases[index].voided = true;
        self.purchases[index].void_payments();
        self.purchases[index].credited = 0;
        // Goods whose purchase is undone are waiting at the door again.
        for arrival in self
            .arrivals
            .iter_mut()
            .filter(|a| a.voucher == Some(index))
        {
            arrival.voucher = None;
            self.noted.insert("arrival open again after a void");
        }
        for back in &mut self.backs {
            if back.credits.remove(&index).is_some() {
                self.noted.insert("credit freed by voiding its purchase");
            }
        }
        for (product, removed) in self.brought(index) {
            self.recost(index, product, removed);
        }
    }

    /// The new purchase is posted first, so its goods can stand in for the old ones.
    fn replace(
        &mut self,
        shop: usize,
        index: usize,
        reason: Option<&str>,
        buying: &Buying,
    ) -> Outcome {
        let mut broken = Vec::new();
        if reason.is_none_or(str::is_empty) {
            broken.push("reason_required");
        }
        let mut old = None;
        match self.purchases.get(index).filter(|p| p.shop == shop) {
            None => broken.push("not_found"),
            Some(p) if p.voided => broken.push("already_voided"),
            Some(p) if p.old.is_some() => broken.push("old_debt"),
            Some(p) if p.frozen => broken.push("goods_already_used"),
            Some(_) => old = Some(index),
        }
        let ours = self.purchases.get(index).is_some_and(|p| p.shop == shop);
        if ours && self.has_returns(index) {
            broken.push("purchase_has_returns");
        }
        let used = old.is_some_and(|i| !self.holds_all_of(i));
        let fields = match self.buy(shop, buying) {
            Ok(fields) => fields,
            Err(codes) => {
                broken.extend(codes);
                return Err(broken);
            }
        };
        if old.is_some_and(|i| !self.can_void(i)) {
            broken.push("goods_already_used");
        }
        let new = self.purchases.len() - 1;
        // Transport stays with its method unless another one is given.
        if let (Some(old), None) = (old, buying.freight_method) {
            self.purchases[new].freight_method = self.purchases[old].freight_method;
            if buying.freight > 0 && self.purchases[old].freight_method != CASH {
                self.noted.insert("transport keeping its method");
            }
        }
        let goods = self.purchases[new].goods;
        if buying.paid.is_some_and(|paid| paid > goods) {
            broken.push("paid_more_than_due");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        if used {
            self.noted.insert("replacement of goods already used");
        }
        let before = self.purchases[index].paid();
        let unpaid = before < self.purchases[index].goods;
        if !unpaid && buying.paid.is_none() {
            self.noted.insert("replacement of a purchase paid in money");
        }
        if self.purchases[index].credited > 0 {
            self.noted.insert("replacement of a credited purchase");
            if buying.paid.is_none() && self.purchases[index].due() == 0 {
                self.noted
                    .insert("replacement of a purchase settled by credit");
            }
        }
        if self.purchases[index].supplier != buying.supplier {
            self.noted.insert("replacement by another supplier");
        }
        let paid = buying
            .paid
            .unwrap_or(if unpaid { before.min(goods) } else { goods });
        // The payments move over. What is now too much comes off the newest.
        let (mut kept, voided) = std::mem::take(&mut self.purchases[index].payments)
            .into_iter()
            .partition::<Vec<_>, _>(|p| !p.voided);
        self.purchases[index].payments = voided;
        if paid >= before && !kept.is_empty() {
            self.noted.insert("replacement keeping payments");
        }
        let mut over = (before - paid).max(0);
        kept.sort_by_key(|p| p.id);
        while over > 0 {
            let mut newest = kept.pop().unwrap();
            if newest.amount > over {
                newest.amount -= over;
                over = 0;
                kept.push(newest);
                self.noted.insert("replacement lowering a payment");
            } else {
                over -= newest.amount;
                newest.voided = true;
                self.purchases[index].payments.push(newest);
                self.noted
                    .insert("replacement voiding a payment by lowering");
            }
        }
        // A method that is named corrects all of them. An added payment is otherwise made like
        // the newest.
        if let Some(method) = buying.method {
            if kept.iter().any(|p| p.method != method) {
                self.noted
                    .insert("replacement changing how payments were made");
            }
            kept.iter_mut().for_each(|p| p.method = method);
        }
        let added = buying.method.or(kept.last().map(|p| p.method));
        if buying.method.is_none() && paid > before && added.is_some_and(|m| m != CASH) {
            self.noted.insert("added payment made like the newest");
        }
        self.purchases[new].payments = kept;
        let mut fields = self.pay_for(new, paid, added, fields);
        // What came in follows the corrected purchase, unless that is of another supplier. Then it
        // is open again.
        let same = self.purchases[index].supplier == buying.supplier;
        for arrival in self
            .arrivals
            .iter_mut()
            .filter(|a| a.voucher == Some(index))
        {
            arrival.voucher = same.then_some(new);
            self.noted.insert(if same {
                "arrival following a replacement"
            } else {
                "arrival open again after another supplier"
            });
        }
        self.void(index);
        let (old, new_supplier) = (self.purchases[index].supplier, buying.supplier);
        self.set_off(new_supplier, shop, Some(new));
        self.set_off(old, shop, None);
        fields["due_cents"] = self.purchases[new].due().into();
        Ok(fields)
    }

    fn apply(&mut self, shop: usize, op: &Op) -> Outcome {
        match op {
            Op::Sale(items, level, voucher, paid, customer, parts) => {
                let fields = self.sell(shop, items, *level, *voucher, *paid, *customer)?;
                self.issue_parts(shop, *paid, parts);
                if parts.len() > 1 {
                    self.noted.insert("sale paid in parts");
                }
                Ok(fields)
            }
            Op::Receipt(index, amount, method) => {
                let sale = &mut self.sales[*index];
                if sale.shop != shop && !self.takes_all[shop] {
                    return Err(vec!["not_found"]);
                }
                if *amount <= 0 {
                    return Err(vec!["invalid_amount"]);
                }
                if *amount > sale.due() {
                    return Err(vec!["paid_more_than_due"]);
                }
                sale.paid += amount;
                if sale.shop != shop {
                    self.noted.insert("receipt taken in another shop");
                }
                self.totals[shop].received += amount;
                let due = sale.due();
                if sale.old.is_some() {
                    self.noted.insert("old debt paid by its own receipt");
                }
                self.issue(shop, *index, method.unwrap_or(CASH), *amount);
                Ok(json!({ "due_cents": due }))
            }
            Op::CustomerPays(who, amount, off, method, keep) => {
                let keep = keep.unwrap_or(false);
                self.customer_pays(shop, *who, *amount, *off, *method, keep)
            }
            Op::Payback(who, amount, off, method) => {
                self.pay_back(shop, *who, *amount, *off, *method)
            }
            Op::OldAhead(who, amount, off, staff) => {
                self.set_old_ahead(shop, *who, *amount, *off, *staff)
            }
            Op::Offline(items, who) => self.sell_offline(shop, items, *who),
            Op::OldDebts(debts, staff) => self.bring_over(shop, debts, *staff),
            Op::CorrectOld(index, right, saw, staff) => {
                self.correct_old(*index, *right, *saw, *staff)
            }
            Op::Ask(asking) => self.ask(asking),
            Op::Approve(index, off, by) => self.approve(*index, *off, *by),
            Op::Refuse(index, reason, by) => self.refuse(*index, *reason, *by),
            Op::Withdraw(index) => self.withdraw(*index),
            Op::OldPurchases(debts, staff) => self.owe_from_before(shop, debts, *staff),
            Op::CorrectOldPurchase(index, goods, saw, staff) => {
                self.correct_old_purchase(*index, *goods, *saw, *staff)
            }
            Op::Return(sale, lines, method, seeing, only, keep) => {
                let (only, keep) = (only.unwrap_or(false), keep.unwrap_or(false));
                // Told before anything of the voucher is looked at.
                if only && keep {
                    return Err(vec!["invalid_request"]);
                }
                let mut wrong = Vec::new();
                if keep && self.sales[*sale].customer.is_none() {
                    wrong.push("credit_needs_customer");
                }
                let done = self.take_back(shop, *sale, lines, (only, keep), false);
                if let Err(codes) = &done {
                    wrong.extend(codes);
                } else if seeing.is_some_and(|off| off != 0) {
                    wrong.push("refund_changed");
                }
                if !wrong.is_empty() {
                    return Err(wrong);
                }
                let fields = done?;
                if seeing.is_some() {
                    self.noted.insert("return with the right refund seen");
                }
                let refund = fields["refund_cents"].as_i64().unwrap();
                self.take_money(shop, method.unwrap_or(CASH), Flow::Refunded, -refund);
                // What a sale that is mended leaves pays what else is owed here at once.
                if only
                    && fields["ahead_cents"] != 0
                    && self.use_ahead(shop, self.sales[*sale].customer.unwrap()) > 0
                {
                    self.meet("another debt paid at once with what a return of only its sale left");
                }
                Ok(fields)
            }
            Op::Purchase(buying) => {
                let fields = self.buy(shop, buying)?;
                let index = self.purchases.len() - 1;
                let goods = self.purchases[index].goods;
                let paid = buying.paid.unwrap_or(goods);
                if paid > goods {
                    return Err(vec!["paid_more_than_due"]);
                }
                let mut fields = self.pay_for(index, paid, buying.method, fields);
                self.set_off(buying.supplier, shop, Some(index));
                fields["due_cents"] = self.purchases[index].due().into();
                Ok(fields)
            }
            Op::Link(code, to) => self.link(*code, *to),
            Op::SendBack(sent) => self.send_back(shop, sent),
            Op::Receive(index, amount, method) => self.receive(*index, *amount, *method),
            Op::VoidBack(index) => self.void_back(*index),
            Op::VoidRefund(back, refund) => self.void_refund(*back, *refund),
            Op::Replace(index, reason, buying) => self.replace(shop, *index, *reason, buying),
            Op::Switch(strict, takes_all, uses_prices) => {
                self.strict[shop] = *strict;
                self.takes_all[shop] = *takes_all;
                self.uses_customer_prices[shop] = *uses_prices;
                Ok(json!({}))
            }
            Op::CustomerPrice(level) => {
                self.customer_level = *level;
                Ok(json!({}))
            }
            Op::Pay(index, amount, method) => {
                let purchase = self.purchases.get_mut(*index).ok_or(vec!["not_found"])?;
                // A voided purchase owes nothing, and the docs do not say which refusal it gets.
                let mut wrong = Vec::new();
                if *amount <= 0 {
                    wrong.push("invalid_amount");
                }
                if purchase.voided {
                    wrong.extend(["not_found", "already_voided", "paid_more_than_due"]);
                }
                if !wrong.is_empty() {
                    return Err(wrong);
                }
                if *amount > purchase.due() {
                    return Err(vec!["paid_more_than_due"]);
                }
                purchase.payments.push(Payment {
                    id: 0,
                    amount: *amount,
                    method: method.unwrap_or(CASH),
                    voided: false,
                });
                if purchase.old.is_some() {
                    self.noted.insert("old supplier debt paid");
                }
                Ok(json!({ "due_cents": self.purchases[*index].due() }))
            }
            Op::VoidPayment(index, payment) => {
                let found = self.purchases.get_mut(*index);
                let payment = found.and_then(|p| p.payments.get_mut(*payment));
                let payment = payment.ok_or(vec!["not_found"])?;
                if payment.voided {
                    return Err(vec!["already_voided"]);
                }
                payment.voided = true;
                self.noted.insert("supplier payment voided");
                let purchase = &self.purchases[*index];
                if purchase.old.is_some() {
                    self.noted.insert("payment for an old supplier debt voided");
                }
                if self.was_corrected(*index) {
                    self.noted
                        .insert("payment for a corrected old supplier debt voided");
                }
                let purchase = &self.purchases[*index];
                self.set_off(purchase.supplier, purchase.shop, None);
                Ok(json!({}))
            }
            Op::Check(entry, qty, outcome) => self.check(shop, *entry, *qty, *outcome),
            Op::VoidPurchase(index) => {
                let purchase = self.purchases.get(*index).ok_or(vec!["not_found"])?;
                if purchase.voided {
                    return Err(vec!["already_voided"]);
                }
                if purchase.old.is_some() {
                    return Err(vec!["old_debt"]);
                }
                let mut wrong = Vec::new();
                if self.has_returns(*index) {
                    wrong.push("purchase_has_returns");
                }
                if !self.can_void(*index) {
                    wrong.push("goods_already_used");
                }
                if !wrong.is_empty() {
                    return Err(wrong);
                }
                let (id, supplier, at) = (purchase.id, purchase.supplier, purchase.shop);
                if purchase.paid() > 0 {
                    self.noted.insert("purchase with payments voided");
                }
                self.void(*index);
                self.set_off(supplier, at, None);
                Ok(json!({ "id": id, "voided": true }))
            }
            Op::Expense(amount, method) => {
                if *amount <= 0 {
                    return Err(vec!["invalid_amount"]);
                }
                let (id, amount, voided) = (0, *amount, false);
                self.expenses.push(Expense {
                    id,
                    shop,
                    amount,
                    method: method.unwrap_or(CASH),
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
            Op::Move(incoming, other, amount) => {
                let mut wrong = Vec::new();
                if *amount <= 0 {
                    wrong.push("invalid_amount");
                }
                if *incoming && other.is_some() {
                    wrong.push("sender_enters_it");
                }
                if !wrong.is_empty() {
                    return Err(wrong);
                }
                let (from, to) = if *incoming {
                    (None, Some(shop))
                } else {
                    (Some(shop), *other)
                };
                if from.is_some() && to.is_some() {
                    self.noted.insert("cash moved between shops");
                }
                self.cash_moves.push(CashMove {
                    id: 0,
                    from,
                    to,
                    amount: *amount,
                    voided: false,
                });
                Ok(json!({}))
            }
            Op::VoidMove(index) => {
                let found = self.cash_moves.get_mut(*index).ok_or(vec!["not_found"])?;
                if found.voided {
                    return Err(vec!["already_voided"]);
                }
                found.voided = true;
                Ok(json!({}))
            }
            Op::Drawer(staff, counted) => self.count_drawer(shop, *staff, *counted),
            Op::Accept(seeing) => self.accept(shop, *seeing),
            Op::VoidReceipt(index) => self.void_receipt(*index),
            Op::CashAmounts(opening, allowed) => {
                self.opening[shop] = opening.unwrap_or(self.opening[shop]);
                self.allowed[shop] = allowed.unwrap_or(self.allowed[shop]);
                if !self.counts[shop].is_empty() {
                    self.noted.insert("cash amounts changed after a count");
                }
                Ok(json!({}))
            }
            Op::Transfer(to, lines) => self.send_out(shop, *to, lines),
            Op::Count(index, lines) => self.count_in(*index, lines),
            Op::Settle(index, lines) => self.settle(*index, lines),
            Op::Correct(index, lines) => self.correct(*index, lines),
            Op::Prices(code, lines) => {
                for &(level, price) in lines {
                    let price = price.filter(|&p| p != 0);
                    if price == self.list_price(*code, level) {
                        // A form sends every price back, also those that follow the piece.
                        continue;
                    }
                    if self.links[*code].is_some() {
                        self.noted.insert(if price.is_some() {
                            "packing code given its own price"
                        } else {
                            "packing code's own price removed"
                        });
                    }
                    self.own[*code][level - 1] = price;
                }
                Ok(json!({}))
            }
            Op::Loose(lines, who, method, seeing, keep) => {
                let keep = keep.unwrap_or(false);
                let mut broken = Vec::new();
                if keep && who.is_none() {
                    broken.push("credit_needs_customer");
                }
                if seeing.is_some_and(|off| off != 0) {
                    broken.push("refund_changed");
                }
                let (mut total, mut cost) = (0, 0);
                let mut named = BTreeSet::new();
                for &(code, qty, price, broken_goods) in lines {
                    let (product, units) = self.stock_of(code);
                    total += qty * price;
                    // Nothing goes back on the shelf, and no cost need be known.
                    if broken_goods {
                        self.broken.push(Broken {
                            id: 0,
                            from: Origin::Loose,
                            held: product,
                            each: units,
                            since: self.turned.len(),
                            links: 0,
                            qty,
                            left: qty,
                        });
                        self.noted.insert("broken return without a sale");
                        continue;
                    }
                    if self.links[code].is_some() {
                        self.noted.insert("pack returned without its sale");
                    }
                    let qty = qty * units;
                    let back = self.loose_cost(shop, product, qty);
                    if self.put(shop, product, &[(qty, back)]) != 0 {
                        self.noted.insert("stock below zero covered by a return");
                    }
                    self.record(shop, product, qty, Kind::Loose, back);
                    cost += back;
                    if !named.insert(product) {
                        self.noted.insert("loose return naming a product twice");
                    }
                }
                if !broken.is_empty() {
                    return Err(broken);
                }
                if seeing.is_some() {
                    self.noted.insert("return with the right refund seen");
                }
                let (refund, credits) = self.give_back(shop, *who, None, total, keep);
                let kept = self.returns.last().unwrap().kept;
                let totals = &mut self.totals[shop];
                totals.returns += total;
                totals.refunded += refund;
                totals.cost -= cost;
                self.take_money(shop, method.unwrap_or(CASH), Flow::Refunded, -refund);
                Ok(
                    json!({ "total_cents": total, "refund_cents": refund, "ahead_cents": kept,
                    "credits": credits }),
                )
            }
            Op::Adjust(code, change, unit, count) => {
                self.adjust(shop, *code, *change, Some(*unit), *count)
                    .map_err(|code| vec![code])?;
                // How a packing code's quantity is reported is not specified.
                let (product, _) = self.stock_of(*code);
                Ok(match self.links[*code] {
                    Some(_) => json!({}),
                    None => json!({ "on_hand": self.stock[shop][product].total().0 }),
                })
            }
            Op::AdjustMany(lines, count) => self.adjust_many(shop, lines, *count),
        }
    }

    /// Corrects the stock of one code by hand. Goods that are added without a cost cost as much
    /// as the newest known ones, and are remembered as guessed.
    fn adjust(
        &mut self,
        shop: usize,
        code: usize,
        change: i64,
        unit: Option<i64>,
        count: bool,
    ) -> Result<(), &'static str> {
        if change == 0 {
            return Err("invalid_quantity");
        }
        let (product, units) = self.stock_of(code);
        let pieces = change.abs() * units;
        let value = if change > 0 {
            let value = match unit {
                Some(unit) => change * unit,
                None => self.newest_cost(product, pieces).ok_or("cost_unknown")?,
            };
            self.put(shop, product, &[(pieces, value)]);
            value
        } else {
            let taken = self.take_held(shop, product, pieces);
            -sum(&taken.ok_or("not_enough_stock")?).1
        };
        let kind = match unit {
            _ if change < 0 => Kind::Removed,
            Some(_) => Kind::Added,
            None => Kind::Guessed,
        };
        self.record(shop, product, pieces, kind, value.abs());
        if value == 0 && change > 0 {
            self.noted.insert(if count {
                "zero-cost count"
            } else {
                "zero-cost opening"
            });
        }
        if count {
            self.totals[shop].counts += value;
            let before = self.lost.len();
            // A code and its packs share one stock, so counting one of them counts all.
            let lost = std::mem::take(&mut self.lost);
            let counted =
                |l: &Lost| l.shop == shop && !l.relinked && self.stock_of(l.product).0 == product;
            self.lost = lost.into_iter().filter(|l| !counted(l)).collect();
            if self.lost.len() < before {
                self.noted.insert("goods that were not found counted");
            }
        }
        Ok(())
    }

    /// All lines are saved or none. Repeated stock is told before stock that changed, and both
    /// before the first line that cannot be done.
    fn adjust_many(&mut self, shop: usize, lines: &[Correction], count: bool) -> Outcome {
        self.refused.clear();
        if lines.is_empty() || lines.len() > 500 {
            return Err(vec!["invalid_line_count"]);
        }
        let mut named = BTreeSet::new();
        let repeated = lines
            .iter()
            .find(|line| !named.insert(self.stock_of(line.code).0));
        if let Some(line) = repeated {
            let detail = json!({ "product_id": line.code });
            self.refused.push(("product_repeated", detail));
        } else {
            let changed: Vec<Value> = lines
                .iter()
                .filter(|line| line.off != 0)
                .map(|line| {
                    let held = self.stock[shop][self.stock_of(line.code).0].total().0;
                    json!({ "product_id": line.code, "seen_qty": held })
                })
                .collect();
            if !changed.is_empty() {
                self.refused
                    .push(("stock_changed", json!({ "lines": changed })));
            }
        }
        // Whether a line of nothing is told before these two is not said.
        if !self.refused.is_empty() {
            if let Some(line) = lines.iter().find(|line| line.change == 0) {
                let detail = json!({ "product_id": line.code });
                self.refused.push(("invalid_quantity", detail));
            }
            return Err(self.refused.iter().map(|r| r.0).collect());
        }
        let mut reply = Vec::new();
        for line in lines {
            let (product, _) = self.stock_of(line.code);
            let costed = line.unit.is_none() && line.change > 0;
            if let Err(code) = self.adjust(shop, line.code, line.change, line.unit, count) {
                let mut detail = json!({ "product_id": line.code });
                // In whole units of the code that the line names.
                if code == "not_enough_stock" {
                    detail["on_hand"] = self.on_hand(shop, line.code).into();
                }
                self.refused.push((code, detail));
                return Err(vec![code]);
            }
            if costed {
                self.noted.insert("many corrections costed by the newest");
                if self.links[line.code].is_some() {
                    self.noted.insert("pack corrected without a cost");
                }
            }
            if self.links[line.code].is_some() {
                self.noted.insert("pack among many corrections");
                if self.stock[shop][product].total().0 % self.stock_of(line.code).1 != 0 {
                    self.noted.insert("pack stock rounded down after many");
                }
            }
            let on_hand = self.on_hand(shop, line.code);
            reply.push(json!({ "product_id": line.code, "on_hand": on_hand }));
        }
        if lines.len() > 1 {
            self.noted.insert("several products corrected at once");
        }
        Ok(json!({ "lines": reply }))
    }

    /// The owner enters what customers owed before. All of them are saved or none.
    fn bring_over(
        &mut self,
        shop: usize,
        debts: &[(usize, String, &'static str, i64)],
        staff: bool,
    ) -> Outcome {
        if staff {
            return Err(vec!["forbidden"]);
        }
        let numbers: Vec<String> = debts
            .iter()
            .map(|debt| format!("OLD {}", debt.1.to_uppercase()))
            .collect();
        let entered = |number: &String| self.sales.iter().any(|s| &s.number == number);
        let mut broken = Vec::new();
        if numbers.iter().any(entered) {
            broken.push("already_exists");
        }
        if numbers.iter().collect::<BTreeSet<_>>().len() < numbers.len() {
            broken.push("same_number_twice");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        for (&(who, _, date, due), number) in debts.iter().zip(numbers) {
            let theirs = |s: &Sale| s.customer == Some(who) && s.old.is_none() && s.due() > 0;
            if self.sales.iter().any(theirs) {
                self.noted
                    .insert("old debt of a customer who owes for sales");
            }
            self.noted.insert(if self.takes_all[shop] {
                "old debt of a shop that takes all payments"
            } else {
                "old debt of a shop that takes only its own"
            });
            // It counts in no day's totals.
            self.sales.push(Sale {
                id: 0,
                shop,
                number,
                customer: Some(who),
                lines: Vec::new(),
                discount: 0,
                total: due,
                returned: 0,
                paid: 0,
                credited: 0,
                ahead: 0,
                refunded: false,
                old: Some(date),
                changes: vec![(0, due)],
            });
        }
        Ok(json!({}))
    }

    /// Sets what is owed now of a debt from before, or what was owed in all. In the second form
    /// only money and returns count as given for it: what money ahead had paid is there again, and
    /// then pays the oldest debts anew.
    fn correct_old(
        &mut self,
        index: usize,
        right: Owing,
        saw: (i64, Option<i64>),
        staff: bool,
    ) -> Outcome {
        let mut broken = Vec::new();
        // Which of several broken rules is told is not said.
        if right.due.is_some() == right.total.is_some() {
            broken.push("invalid_request");
        }
        if staff {
            broken.push("forbidden");
            return Err(broken);
        }
        if right.due.or(right.total).is_some_and(|sum| sum < 0) {
            broken.push("invalid_amount");
        }
        let Some(sale) = self.sales.get_mut(index) else {
            broken.push("not_found");
            return Err(broken);
        };
        let (before, total) = (sale.due(), sale.total);
        if saw.0 != before || saw.1.is_some_and(|saw| saw != total) {
            broken.push("due_changed");
        }
        if right.total.is_some_and(|total| total < sale.given()) {
            broken.push("less_than_paid");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        let (shop, who) = (sale.shop, sale.customer.unwrap());
        if sale.paid + sale.credited > 0 {
            self.noted.insert("old debt corrected after money came in");
        }
        self.noted.insert(if saw.1.is_some() {
            "old debt corrected with its total"
        } else {
            "old debt corrected without its total"
        });
        if before == 0 && sale.paid > 0 && sale.changes.len() > 1 {
            self.noted
                .insert("old debt corrected from 0 again after it was corrected and paid");
        }
        let (freed, given) = (sale.ahead, sale.given());
        let due = if let Some(due) = right.due {
            sale.total = sale.paid + sale.credited + due;
            if self.use_ahead(shop, who) > 0 {
                self.meet("old debt raised and paid with money ahead");
            }
            due
        } else {
            let total = right.total.unwrap();
            sale.credited -= freed;
            sale.ahead = 0;
            sale.total = total;
            self.without_ahead = (before + freed, total - given);
            self.ahead[shop][who] += freed;
            self.use_ahead(shop, who);
            let sale = &self.sales[index];
            let (due, again) = (sale.due(), sale.ahead);
            self.meet("old debt corrected to what it was in all");
            if given > 0 {
                self.meet("old debt corrected in all after money or goods came for it");
            }
            if total == given {
                self.meet("old debt corrected in all to what was given for it");
            }
            if again < freed {
                self.meet("old debt corrected in all giving money ahead free");
            }
            if again > freed {
                self.meet("old debt corrected in all paid with more money ahead");
            }
            due
        };
        if due == 0 {
            self.noted.insert("old debt taken away");
        }
        if due > before {
            self.noted.insert("old debt raised");
        }
        self.sales[index].changes.push((before, due));
        let now = (index, self.sales[index].due(), self.sales[index].total);
        self.screens.extend([(index, before, total), now]);
        if self.typed.contains(&(index, right, saw)) {
            self.noted.insert("old debt corrected the same way twice");
        }
        self.typed.push((index, right, saw));
        Ok(match right.total {
            Some(_) => json!({ "id": self.sales[index].id, "due_cents": now.1 }),
            None => json!({}),
        })
    }

    /// What the price list says now of each line of a sale.
    fn prices(
        &self,
        shop: usize,
        items: &[Item],
        level: Option<usize>,
        who: Option<usize>,
    ) -> Vec<Priced> {
        let priced = |item: &Item| {
            // Only the first customer has a usual price level.
            let named = who == Some(0);
            let (level, customers) = self.level_of(shop, item.product, item.level, level, named);
            let list = self.list_price(item.product, level);
            Priced {
                level,
                customers,
                list,
                listed: [1, 2, 3].map(|level| self.list_price(item.product, level)),
                holds: self.stock_of(item.product),
            }
        };
        items.iter().map(priced).collect()
    }

    /// Debts to suppliers from before. What a supplier still had to give is set off in
    /// `learn_ids`, as the ids decide which debt of one day comes first.
    fn owe_from_before(
        &mut self,
        shop: usize,
        debts: &[(usize, String, &'static str, i64)],
        staff: bool,
    ) -> Outcome {
        if staff {
            return Err(vec!["forbidden"]);
        }
        let numbers: Vec<String> = debts
            .iter()
            .map(|debt| format!("OLD {}", debt.1.to_uppercase()))
            .collect();
        let entered = |number: &String| self.purchases.iter().any(|p| &p.number == number);
        let mut broken = Vec::new();
        if numbers.iter().any(entered) {
            broken.push("already_exists");
        }
        if numbers.iter().collect::<BTreeSet<_>>().len() < numbers.len() {
            broken.push("same_number_twice");
        }
        if debts.iter().any(|d| d.1.is_empty() || d.1.len() > 40) {
            broken.push("invalid_number");
        }
        if debts.iter().any(|d| d.3 <= 0) {
            broken.push("invalid_amount");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        for (&(supplier, _, date, due), number) in debts.iter().zip(numbers) {
            // The numbers of customers are counted apart.
            if self.sales.iter().any(|s| s.number == number) {
                self.noted
                    .insert("old supplier debt with the number of a customer's");
            }
            // It is in no day's totals, stock or cash.
            self.purchases.push(Purchase {
                id: 0,
                shop,
                number,
                supplier,
                lines: Vec::new(),
                credited: 0,
                added: Vec::new(),
                sent: Vec::new(),
                voided: false,
                frozen: false,
                has_foc: false,
                goods: due,
                freight: 0,
                freight_method: CASH,
                payments: Vec::new(),
                old: Some(Before {
                    date,
                    changes: vec![(0, due)],
                }),
            });
        }
        Ok(json!({}))
    }

    /// Sets what was owed for a debt to a supplier when it was entered. Payments stay. What
    /// returned goods took off it is open again, and all that is open is set off anew.
    fn correct_old_purchase(&mut self, index: usize, goods: i64, saw: i64, staff: bool) -> Outcome {
        if staff {
            return Err(vec!["forbidden"]);
        }
        // Where a negative amount is told among these is not said.
        let mut broken = Vec::new();
        if goods < 0 {
            broken.push("invalid_amount");
        }
        let Some(purchase) = self.purchases.get_mut(index).filter(|p| p.old.is_some()) else {
            broken.push("not_found");
            return Err(broken);
        };
        let (before, paid, credited) = (purchase.goods, purchase.paid(), purchase.credited);
        if saw != before {
            broken.push("due_changed");
        } else if goods < paid {
            broken.push("less_than_paid");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        purchase.goods = goods;
        purchase.credited = 0;
        if let Some(old) = &mut purchase.old {
            old.changes.push((before, goods));
        }
        let (supplier, shop) = (purchase.supplier, purchase.shop);
        if paid > 0 {
            self.noted
                .insert("old supplier debt corrected after it was paid");
        }
        if paid > 0 && goods == paid {
            self.noted
                .insert("old supplier debt lowered to what was paid");
        }
        if credited > 0 {
            self.noted
                .insert("old supplier debt corrected after a return");
        }
        if goods == 0 {
            self.noted.insert(if credited > 0 {
                "old supplier debt taken away while a return is on it"
            } else {
                "old supplier debt taken away"
            });
        }
        if goods > before {
            self.noted.insert("old supplier debt raised");
        }
        if goods == before {
            self.noted.insert("old supplier debt set to what it was");
        }
        if self.typed_purchases.contains(&(index, goods, saw)) {
            self.noted
                .insert("old supplier debt corrected the same way twice");
        }
        self.typed_purchases.push((index, goods, saw));

        let taken = |model: &Self| -> i64 {
            let others = model.purchases.iter().enumerate();
            others
                .filter(|&(i, _)| i != index)
                .map(|(_, p)| p.credited)
                .sum()
        };
        let by_others = taken(self);
        for back in &mut self.backs {
            back.credits.remove(&index);
        }
        self.set_off(supplier, shop, None);
        let now = &self.purchases[index];
        let (due, credited_now) = (now.due(), now.credited);
        if credited_now > credited {
            self.noted
                .insert("return taken off an old supplier debt when it was raised");
        }
        if credited > 0 && taken(self) > by_others {
            self.noted
                .insert("return freed by a correction taken off another purchase");
        }
        let mut backs = self.backs.iter();
        if credited_now < credited
            && backs.any(|b| (b.supplier, b.shop) == (supplier, shop) && b.open() > 0)
        {
            self.noted
                .insert("supplier left owing by a correction of an old debt");
        }
        Ok(
            json!({ "id": self.purchases[index].id, "goods_cents": goods, "paid_cents": paid,
            "credited_cents": credited_now, "due_cents": due }),
        )
    }

    fn sell(
        &mut self,
        shop: usize,
        items: &[Item],
        level: Option<usize>,
        voucher: Option<i64>,
        paid: i64,
        who: Option<usize>,
    ) -> Outcome {
        let prices = self.prices(shop, items, level, who);
        self.sell_at(shop, items, &prices, level, voucher, paid, who)
    }

    /// A sale at these prices of the list, whatever it says now.
    #[allow(clippy::too_many_arguments)]
    fn sell_at(
        &mut self,
        shop: usize,
        items: &[Item],
        prices: &[Priced],
        level: Option<usize>,
        voucher: Option<i64>,
        paid: i64,
        who: Option<usize>,
    ) -> Outcome {
        let customer = who == Some(0);
        let mut sold = Vec::new();
        let (mut broken, mut amounts) = (Vec::new(), Vec::new());
        for (item, priced) in items.iter().zip(prices) {
            let amount = item.amount(priced.list);
            amounts.push(amount.unwrap_or(0));
            broken.extend(amount.err());
        }
        let lines_wrong = !broken.is_empty();
        let subtotal: i64 = amounts.iter().sum();
        let mut at_customers_price = false;
        let mut fell_back = false;
        let discount = voucher.unwrap_or(0);
        if !lines_wrong && discount > subtotal {
            broken.push("discount_too_large");
        }
        let (shares, in_kyat) = split_discount(discount.min(subtotal), &amounts);
        let total = subtotal - discount;
        // A line a strict shop cannot fill is refused before the total is looked at.
        let strict = self.strict[shop];
        let short = strict
            && items
                .iter()
                .any(|item| item.qty > self.on_hand(shop, item.product));
        let mut filled = true;
        for (i, item) in items.iter().enumerate() {
            let (stock, units) = self.stock_of(item.product);
            let pieces = item.qty * units;
            let line = (self.sales.len(), i);
            let before = self.stock[shop][stock].total().0;
            let goes_short = pieces > before;
            if strict && goes_short {
                filled = false;
                continue;
            }
            if goes_short {
                self.noted.insert(if self.latest(stock).is_some() {
                    "sale below zero with a known cost"
                } else {
                    "sale below zero without a known cost"
                });
            }
            if before < 0 {
                self.noted.insert("sale while already below zero");
            }
            let known = self.latest(stock);
            let presumed = (goes_short && known.is_none_or(|k| k.1 == 0))
                .then(|| self.presume(stock, pieces, amounts[i] - shares[i]));
            let known = presumed.map(|p| (pieces, p.cost)).or(known);
            let goods = self.stock[shop][stock].sell(pieces, known, line);
            let cost = goods.cost;
            self.record(shop, stock, pieces, Kind::Sold(line), cost);
            let sale = self.log[stock].last_mut().unwrap();
            (sale.short, sale.presumed) = (goes_short, presumed.map(|p| p.cost));
            // A free line keeps a price for the voucher, from the list if none is typed.
            let Priced {
                level: chosen,
                customers,
                list,
                ..
            } = prices[i];
            let usual = self.customer_level.filter(|_| {
                customer && self.uses_customer_prices[shop] && item.level.or(level).is_none()
            });
            fell_back |= item.price.is_none()
                && list.is_some()
                && usual.is_some_and(|l| self.list_price(item.product, l).is_none());
            let listed = list.is_some() && item.price.or(list) == list;
            at_customers_price |=
                customers && chosen != DEFAULT_LEVEL && item.price.is_none() && !item.foc;
            sold.push(Line {
                id: 0,
                product: item.product,
                stock,
                units,
                qty: item.qty,
                amount: amounts[i],
                discount: item.discount.unwrap_or(0),
                share: shares[i],
                foc: item.foc,
                price: item.price.or(list).unwrap_or(0),
                level: listed.then_some(chosen),
                cost,
                goods,
                booked: cost,
                presumed,
                since: self.turned.len(),
                returned: 0,
                broken: 0,
                unsent: 0,
                recosted: false,
            });
        }
        if short || !filled {
            broken.push("not_enough_stock");
        }
        if !short && !lines_wrong && discount <= subtotal {
            // The customer is only ever billed the difference, so overpaying changes the total.
            if paid > total {
                broken.push("total_changed");
            }
            if paid < total && who.is_none() {
                broken.push("credit_needs_customer");
            }
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        for line in &sold {
            if line.discount > 0 {
                self.noted.insert("line discount on a sale");
            }
            if line.foc {
                self.noted.insert("free goods on a sale");
            }
            if let Some(presumed) = line.presumed {
                self.note_presumed(line, presumed.unknown);
            }
            if self.links[line.product].is_some() {
                self.noted.insert("pack sold");
            }
            if let Some(level) = line.level.filter(|_| !line.foc)
                && self.links[line.product].is_some()
            {
                self.noted
                    .insert(if self.own[line.product][level - 1].is_some() {
                        "pack sold at its own price"
                    } else {
                        "pack sold at the price that follows"
                    });
            }
        }
        if fell_back {
            self.noted
                .insert("shop price where the customer's level has none");
        }
        if at_customers_price {
            self.noted.insert("sale at a customer's price");
        }
        if discount > 0 {
            self.noted.insert("voucher discount on a sale");
            if in_kyat {
                self.noted.insert("sale discount split in kyat");
            }
        }
        let totals = &mut self.totals[shop];
        totals.vouchers += 1;
        totals.sales += total;
        totals.received += paid;
        totals.cost += sold.iter().map(|line| line.cost).sum::<i64>();
        self.sales.push(Sale {
            id: 0,
            shop,
            number: String::new(),
            customer: who,
            lines: sold,
            discount,
            total,
            returned: 0,
            paid,
            credited: 0,
            ahead: 0,
            refunded: false,
            old: None,
            changes: Vec::new(),
        });
        let mut used = 0;
        if let Some(who) = who {
            let there = self.ahead[shop][who];
            // Only in a correction can there be older debts beside it. The new sale comes first.
            used = self.use_ahead_for(shop, who, &[self.sales.len() - 1]);
            if there > 0 {
                self.meet(match (used, total - paid - used) {
                    (0, _) => "sale paid at once leaving the money ahead",
                    (_, 0) => "sale on credit wholly paid with money ahead",
                    _ => "sale on credit partly paid with money ahead",
                });
                if used > 0 && paid > 0 {
                    self.meet("sale paid in money and with money ahead");
                }
            }
        }
        Ok(
            json!({ "total_cents": total, "paid_cents": paid, "from_ahead_cents": used,
            "due_cents": total - paid - used }),
        )
    }

    /// Which cases of goods sold before anybody entered a cost this is.
    fn note_presumed(&mut self, line: &Line, unknown: bool) {
        let priced = self.own[line.stock][0].is_some();
        let costly = self.shares(line.stock).len() >= ENOUGH;
        let mut note = |is: bool, name| {
            if is {
                self.noted.insert(name);
            }
        };
        let grouped = !self.groups[line.stock].is_empty();
        note(!unknown, "sale at an estimated cost");
        note(!unknown && line.foc, "free goods at an estimated cost");
        note(!unknown && line.units > 1, "packs at an estimated cost");
        note(unknown && line.foc, "free goods at an unknown cost");
        note(
            unknown && line.discount > 0 && line.share > 0,
            "unknown cost after both discounts",
        );
        note(unknown && !grouped, "unknown cost without a group");
        note(unknown && !priced, "unknown cost without a price");
        note(
            unknown && grouped && priced && !costly,
            "unknown cost with too few others",
        );
        note(
            unknown && grouped && priced && costly,
            "unknown cost as others cost more than their price",
        );
        let partly = line.goods.open < line.goods.sold;
        note(partly, "presumed cost of goods that were partly there");
    }

    /// Somebody asks for a correction of a sale. Nothing changes yet. Stock is not looked at.
    fn ask(&mut self, asked: &Asking) -> Outcome {
        let sale = &self.sales[asked.sale];
        let mut wrong = Vec::new();
        if asked.reason == "other" && asked.note.is_none() {
            wrong.push("reason_required");
        }
        if asked.less.is_empty() && asked.more.is_none() {
            wrong.push("nothing_to_change");
        }
        let mut before = self.wishes.iter().filter(|w| w.asked.sale == asked.sale);
        if before.clone().any(|w| w.status == "open") {
            wrong.push("already_asked");
        }
        for &(line, qty, off) in &asked.less {
            let line = &sale.lines[line];
            if off != 0 {
                wrong.push("returned_changed");
            }
            if qty > line.qty - line.returned {
                wrong.push("returned_more_than_sold");
            }
        }
        let mut prices = Vec::new();
        if let Some(more) = &asked.more {
            let mut trial = self.clone();
            trial.strict = [false; SHOPS];
            let (items, level) = (&more.items, more.level);
            prices = self.prices(sale.shop, items, level, more.customer);
            let tried = trial.sell(
                sale.shop,
                items,
                level,
                more.voucher,
                more.paid,
                more.customer,
            );
            wrong.extend(tried.err().into_iter().flatten());
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        if before.any(|w| w.status == "approved") {
            self.noted.insert("corrected sale asked about again");
        }
        self.wishes.push(Wish {
            id: 0,
            asked: asked.clone(),
            prices,
            returned: sale.lines.iter().map(|line| line.returned).collect(),
            status: "open",
            answered_by: None,
            answer: None,
            back: None,
            sold: None,
        });
        Ok(json!({}))
    }

    /// Whether goods that a correction names came back since somebody asked for it.
    fn has_moved(&self, wish: &Wish) -> bool {
        let sale = &self.sales[wish.asked.sale];
        let mut less = wish.asked.less.iter();
        less.any(|l| sale.lines[l.0].returned != wish.returned[l.0])
    }

    /// The first code to be sold that holds other goods, or another number of pieces, than when
    /// somebody asked.
    fn repacked(&self, wish: &Wish) -> Option<usize> {
        let items = wish.asked.more.iter().flat_map(|more| &more.items);
        let codes = items.map(|item| item.product);
        codes
            .zip(&wish.prices)
            .find(|&(code, then)| self.stock_of(code) != then.holds)
            .map(|(code, _)| code)
    }

    /// Whether who approves a correction needs the right to type prices. A price of the sale is
    /// good for the same product and customer, for no more goods than come off at that price, and
    /// only while the code holds what it held when it was sold.
    fn typed(&self, wish: &Wish) -> Typed {
        self.typed_at(wish, true)
    }

    /// The same as things are now, or as they were when somebody asked.
    fn typed_at(&self, wish: &Wish, now: bool) -> Typed {
        let Some(more) = &wish.asked.more else {
            return Typed::Fine;
        };
        let own = &self.sales[wish.asked.sale];
        let mut unsaid = false;
        // By product and price: how many, and what the code holds.
        let mut others: BTreeMap<(usize, i64), (i64, (usize, i64))> = BTreeMap::new();
        for (item, then) in more.items.iter().zip(&wish.prices) {
            let Some(price) = item.price else { continue };
            let since = [1, 2, 3].map(|level| self.list_price(item.product, level));
            if then.listed.contains(&Some(price)) || now && since.contains(&Some(price)) {
                continue;
            }
            if item.foc {
                unsaid = true;
                continue;
            }
            let holds = if now {
                self.stock_of(item.product)
            } else {
                then.holds
            };
            others.entry((item.product, price)).or_insert((0, holds)).0 += item.qty;
        }
        for ((product, price), (qty, holds)) in others {
            let (mut off, mut perhaps) = (0, 0);
            for &(line, less, _) in &wish.asked.less {
                let line = &own.lines[line];
                if own.customer != more.customer
                    || (line.product, line.price) != (product, price)
                    || (line.stock, line.units) != holds
                {
                    continue;
                }
                // Free goods have a price that nobody paid.
                if line.foc {
                    perhaps += less;
                } else {
                    off += less;
                }
            }
            if qty > off + perhaps {
                return Typed::NeedsRight;
            }
            unsaid |= qty > off;
        }
        if unsaid { Typed::Unsaid } else { Typed::Fine }
    }

    /// Whether a price of a correction is good only because it is one of the sale.
    fn at_own_price(&self, wish: &Wish) -> bool {
        let mut alone = wish.clone();
        alone.asked.less.clear();
        self.typed(wish) == Typed::Fine && self.typed(&alone) == Typed::NeedsRight
    }

    /// Whether a price of a correction is good only because it came on the list since.
    fn at_new_price(&self, wish: &Wish) -> bool {
        self.typed(wish) == Typed::Fine && self.typed_at(wish, false) == Typed::NeedsRight
    }

    /// Whether a price of a correction would be good if the codes still held what they held when
    /// the sale was made.
    fn at_price_of_other_goods(&self, wish: &Wish) -> bool {
        let mut before = self.clone();
        for line in &self.sales[wish.asked.sale].lines {
            let base = (line.stock, line.units);
            before.links[line.product] = (base != (line.product, 1)).then_some(base);
        }
        self.typed(wish) == Typed::NeedsRight && before.at_own_price(wish)
    }

    /// Often the clerk answers instead of the fixer, where they may. What is drawn comes from the
    /// key, so that the run's operations do not depend on it.
    fn for_clerk(&self, mut op: Op, shop: usize, key: &str) -> (Op, usize) {
        let may = |index: usize, prices: bool| {
            let wish = &self.wishes[index];
            let works = self.sales[wish.asked.sale].shop < CLERK_SHOPS;
            works && (!prices || self.typed(wish) == Typed::Fine)
        };
        let by = match &mut op {
            Op::Approve(index, _, by) if may(*index, true) => by,
            Op::Refuse(index, _, by) if may(*index, false) => by,
            _ => return (op, shop),
        };
        let sum = key
            .bytes()
            .fold(7, |n, b| (n * 137 + u64::from(b)) % 1_000_000_007);
        if *by == FIXER && Rng(sum).chance(60) {
            *by = CLERK;
        }
        let shop = if *by == CLERK {
            shop % CLERK_SHOPS
        } else {
            shop
        };
        (op, shop)
    }

    /// What approving a correction hands back in money and what it leaves as money ahead, unless
    /// its goods came back meanwhile.
    fn refund_of_wish(&self, wish: &Wish) -> Option<(i64, i64)> {
        if self.has_moved(wish) {
            return None;
        }
        let (sale, less) = (wish.asked.sale, wish.less());
        let worth = self.worth(sale, &less)?;
        let rest = self.refund_of_sale(self.sales[sale].shop, sale, true, worth);
        Some(self.split_rest(sale, rest))
    }

    /// First a return that touches only this sale, then a new sale, both or none, in the shop of
    /// the sale and in the name of who asked.
    fn approve(&mut self, index: usize, off: i64, by: Sender) -> Outcome {
        let wish = self.wishes[index].clone();
        if wish.status != "open" {
            return Err(vec!["already_answered"]);
        }
        let asked = &wish.asked;
        let (own, shop) = (asked.sale, self.sales[asked.sale].shop);
        let mut wrong = Vec::new();
        if self.has_moved(&wish) {
            wrong.push("returned_changed");
        } else if self.sales[own]
            .lines
            .iter()
            .map(|l| l.returned)
            .ne(wish.returned.iter().copied())
        {
            self.noted
                .insert("correction approved after other goods came back");
        }
        if off != 0 {
            wrong.push("refund_changed");
        }
        if self.repacked(&wish).is_some() {
            wrong.push("pack_changed");
        }
        // What the shop could give out before the goods came back.
        let short = asked.more.as_ref().is_some_and(|more| {
            let over = |i: &Item| i.qty > self.on_hand(shop, i.product);
            self.strict[shop] && more.items.iter().any(over)
        });
        let (mut back, mut sold) = (None, None);
        let (mut reply, mut kept_now) = (json!({}), 0);
        // Goods that came back meanwhile are told before anything is taken back.
        if !asked.less.is_empty() && !self.has_moved(&wish) {
            let fields = self.take_back(shop, own, &wish.less(), (true, false), true)?;
            let refund = fields["refund_cents"].as_i64().unwrap();
            kept_now = fields["ahead_cents"].as_i64().unwrap();
            reply = json!({ "ahead_cents": kept_now });
            let method = asked.method.unwrap_or(CASH);
            self.take_money(shop, method, Flow::Refunded, -refund);
            back = Some(self.returns.len() - 1);
            let record = self.returns.last_mut().unwrap();
            (record.by, record.corrects) = (asked.by, true);
            self.noted.insert(match refund {
                0 => "correction handing nothing back",
                _ => "correction handing money back",
            });
        }
        if let Some(more) = &asked.more {
            let now = self.prices(shop, &more.items, more.level, more.customer);
            let same = |(a, b): (&Priced, &Priced)| a.list == b.list;
            let kept = !now.iter().zip(&wish.prices).all(same);
            let done = self.sell_at(
                shop,
                &more.items,
                &wish.prices,
                more.level,
                more.voucher,
                more.paid,
                more.customer,
            );
            match done {
                Ok(fields) => {
                    self.issue_parts(shop, more.paid, &more.parts);
                    sold = Some(self.sales.len() - 1);
                    if fields["from_ahead_cents"] != 0 {
                        self.meet("new sale of a correction paid with money ahead");
                        let who = more.customer;
                        if kept_now > 0 && who == self.sales[own].customer {
                            self.meet("new sale of a correction paid with what its return left");
                            if self
                                .own_debts(shop, who.unwrap())
                                .iter()
                                .any(|&i| i + 1 < self.sales.len())
                            {
                                self.meet("new sale of a correction paid before an older debt");
                            }
                        }
                    }
                }
                Err(codes) => wrong.extend(codes),
            }
            if kept && more.items.iter().any(|i| i.price.is_none() && !i.foc) {
                self.noted.insert("correction at the price of before");
            }
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        // What the new sale leaves pays what else is owed here, the oldest first.
        if kept_now > 0 && self.use_ahead(shop, self.sales[own].customer.unwrap()) > 0 {
            self.meet("another debt paid with what a correction left");
        }
        if short {
            self.noted
                .insert("correction selling goods that it brings back");
        }
        self.noted.insert(match (back, sold) {
            (Some(_), None) => "correction with less",
            (None, _) => "correction with more",
            _ => "correction with less and more",
        });
        if !self.counts[shop].is_empty() {
            self.noted.insert("correction after the drawer was counted");
        }
        let mut order = self.orders.iter_mut().find(|o| o.sales.contains(&own));
        if let (Some(order), Some(new)) = (order.as_mut(), sold)
            && (!order.customer || self.sales[new].customer == Some(0))
        {
            // An order without a customer can become anyone's sale.
            order.sales.push(new);
            if self.sales[own].customer != self.sales[new].customer {
                self.noted
                    .insert("sale of a correction for another customer joins the order");
            }
            self.noted
                .insert("new sale of a correction joins the order");
        }
        if wish.never_sent() && !asked.less.is_empty() {
            for &(line, qty, _) in &asked.less {
                self.sales[own].lines[line].unsent += qty;
            }
            if order.is_some() {
                self.noted.insert("corrected goods of an order not sent");
            }
        }
        if asked.reason == "not_found" {
            for &(line, qty, _) in &asked.less {
                let line = &self.sales[own].lines[line];
                self.lost.push(Lost {
                    shop,
                    product: line.product,
                    qty,
                    wish: index,
                    relinked: line.relinked(self.links[line.product]),
                });
            }
            self.noted.insert("goods that were not found");
        }
        let wish = &mut self.wishes[index];
        (wish.status, wish.answered_by) = ("approved", Some(by));
        (wish.back, wish.sold) = (back, sold);
        Ok(reply)
    }

    fn refuse(&mut self, index: usize, reason: Option<&'static str>, by: Sender) -> Outcome {
        let moved = self.has_moved(&self.wishes[index]);
        let wish = &mut self.wishes[index];
        let mut wrong = Vec::new();
        if wish.status != "open" {
            wrong.push("already_answered");
        }
        if reason.is_none() {
            wrong.push("reason_required");
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        (wish.status, wish.answered_by, wish.answer) = ("refused", Some(by), reason);
        if moved {
            self.noted
                .insert("correction refused after its goods came back");
        }
        Ok(json!({}))
    }

    fn withdraw(&mut self, index: usize) -> Outcome {
        let moved = self.has_moved(&self.wishes[index]);
        let wish = &mut self.wishes[index];
        if wish.status != "open" {
            return Err(vec!["already_answered"]);
        }
        (wish.status, wish.answered_by) = ("withdrawn", Some(wish.asked.by));
        if moved {
            self.noted
                .insert("correction withdrawn after its goods came back");
        }
        Ok(json!({}))
    }

    /// Missing pieces of the line itself are cancelled first, at their part of the estimate. The
    /// rest comes back at the real cost of the other pieces, and may cover what is missing of
    /// other sales. Both go into stock in this order, as what the goods have become since. `less`
    /// says that a correction takes them off.
    fn take_back(
        &mut self,
        shop: usize,
        sale: usize,
        lines: &[(usize, i64, bool)],
        (only, keep): (bool, bool),
        less: bool,
    ) -> Outcome {
        let mut record = self.sales[sale].clone();
        let (mut total, mut cost) = (0, 0);
        for &(index, qty, broken) in lines {
            let line = &mut record.lines[index];
            if qty > line.qty - line.returned {
                return Err(vec!["returned_more_than_sold"]);
            }
            let (before, after) = (line.returned, line.returned + qty);
            let net = line.net();
            total += worth_of(net, after, line.qty) - worth_of(net, before, line.qty);
            if [before, after]
                .iter()
                .any(|&r| worth_of(net, r, line.qty) != net * r / line.qty)
            {
                self.noted.insert("whole kyat line returned unevenly");
            }
            line.returned = after;
            // The sale keeps the cost of broken goods, and nothing comes back.
            if broken {
                line.broken += qty;
                let place = self.place(line.stock, line.since, true);
                self.broken.push(Broken {
                    id: 0,
                    from: Origin::Sale(sale, index, before),
                    held: place.code,
                    each: line.units * place.units,
                    since: self.turned.len(),
                    links: place.links,
                    qty,
                    left: qty,
                });
                self.noted.insert("broken return of a sale");
                continue;
            }
            if line.broken > 0 {
                self.noted.insert("sound return after a broken one");
            }
            if line.recosted {
                self.noted.insert("return after a re-cost");
            }
            if (line.discount > 0 || line.share > 0) && qty < line.qty {
                self.noted.insert("discounted line returned in parts");
            }
            if line.units > 1 || line.stock != line.product {
                self.noted.insert("pack returned");
                if self.links[line.product].is_none() {
                    self.noted.insert("return after unlinking");
                }
            }
            let pieces = qty * line.units;
            let place = self.place(line.stock, line.since, true);
            let how = if less { How::Less } else { How::Return };
            self.note_place(how, line.product, (line.stock, line.units), place);
            let (stock, units) = (place.code, place.units);
            let id = (sale, index);
            // What was covered while earlier lines of this return came in is known by now.
            let goods = &mut self.sales[sale].lines[index].goods;
            let again = goods.come_back(before * line.units, pieces);
            let goods = *goods;
            let back = again.value();
            cost += back;
            self.note_again(&goods, before * line.units, &again);
            if goods.linked {
                self.noted
                    .insert("return after its code was linked while pieces were missing");
            }
            if again.cancelled.0 > 0 {
                assert_eq!(
                    (shop, stock),
                    (record.shop, line.stock),
                    "pieces are missing where they were sold"
                );
            }
            // Nothing is cancelled once the goods are of another code, so `units` is 1 if it is.
            let (rest, value) = again.rest;
            let moved = Again {
                rest: (rest * units, value),
                ..again
            };
            let (missing, worth) = self.stock[shop][stock].owed;
            let own = line.presumed.is_some();
            let (gone, cost_of_them) = again.cancelled;
            if own && gone > 0 {
                if gone < missing && cost_of_them != worth * gone / missing {
                    self.noted
                        .insert("presumed cost cancelled that is not the average");
                }
                if gone < missing && cost_of_them > worth {
                    self.noted
                        .insert("presumed cost cancelled as far as it was still owed");
                }
                if gone == missing && cost_of_them != worth {
                    self.noted
                        .insert("last missing piece cancelled with all that was left");
                }
            }
            let done = self.stock[shop][stock].come_back(id, &moved, own);
            if rest > 0 && missing > again.cancelled.0 {
                let partly = again.cancelled.0 + moved.rest.0 < missing;
                if self.cover(shop, done, false, partly) != 0 {
                    self.noted.insert("stock below zero covered by a return");
                }
                if again.cancelled.0 > 0 {
                    self.noted
                        .insert("return cancelling and covering missing pieces");
                }
            } else {
                self.totals[shop].corrections += done.0;
            }
            if stock == line.stock {
                let kind = Kind::Returned(id, before * line.units);
                self.record(shop, stock, pieces, kind, back);
            } else {
                self.noted.insert("return after a link");
                self.record(shop, stock, pieces * units, Kind::Brought, back);
            }
            if line.presumed.is_some() {
                self.log[stock].last_mut().unwrap().silent = true;
                self.noted.insert(match (again.cancelled.0, again.value()) {
                    (1.., 1..) => "return cancelling pieces at a presumed cost",
                    (0, 1..) => "return of a sale at a presumed cost whose goods came in",
                    _ => "return of a sale at a presumed cost for nothing",
                });
            }
        }
        // What was paid for it or taken off it, less the goods that already came back.
        let covered = record.paid + record.credited - record.returned;
        record.returned += total;
        for (line, now) in record.lines.iter_mut().zip(&self.sales[sale].lines) {
            line.goods = now.goods;
        }
        let who = record.customer;
        self.sales[sale] = record;
        let (refund, credits) = if only {
            let given = self.give_back_only(shop, sale, total);
            let kept = self.returns.last().unwrap().kept;
            assert!(
                given.0 + kept <= covered.max(0),
                "handed back more than came in"
            );
            given
        } else {
            self.give_back(shop, who, Some(sale), total, keep)
        };
        if self.sales[sale].ahead > 0 {
            self.meet(if less {
                "correction of a sale paid with money ahead"
            } else {
                "return of a sale paid with money ahead"
            });
        }
        if refund > 0 && who.is_some_and(|who| self.ahead[shop][who] > 0) {
            self.meet("return handed out in money beside money ahead");
        }
        let totals = &mut self.totals[shop];
        totals.returns += total;
        totals.refunded += refund;
        totals.cost -= cost;
        let kept = self.returns.last().unwrap().kept;
        Ok(
            json!({ "total_cents": total, "refund_cents": refund, "ahead_cents": kept,
            "credits": credits }),
        )
    }

    /// Which cases of goods coming back on their voucher this is.
    fn note_again(&mut self, goods: &Goods, before: i64, again: &Again) {
        if again.cancelled.0 > 0 {
            self.noted.insert("return cancelling missing pieces");
            if again.rest.0 > 0 {
                self.noted
                    .insert("return partly cancelled and partly at the real cost");
            }
        }
        let (rest, value) = again.rest;
        if goods.covered > 0 && value != goods.at_cost_of_sale(before, rest) {
            self.noted
                .insert("return of pieces covered at another cost");
        }
    }

    /// Deciding about broken goods. Good ones join the stock of `shop` as a count.
    fn check(&mut self, shop: usize, entry: usize, qty: i64, outcome: Outcomes) -> Outcome {
        let found = self.broken.get_mut(entry).ok_or(vec!["not_found"])?;
        if qty > found.left {
            return Err(vec!["more_than_waiting"]);
        }
        let decided = found.qty - found.left;
        found.left -= qty;
        let found = found.clone();
        if !matches!(outcome, Outcomes::Good) {
            return Ok(json!({}));
        }
        // The code may have become a packing code since the goods came back. They go on from what
        // that return booked them as, by the same rule.
        let place = self.place(found.held, found.since, true);
        let product = place.code;
        let pieces = qty * found.each * place.units;
        let links = found.links + place.links;
        let silent = matches!(found.from, Origin::Sale(sale, index, _)
            if self.sales[sale].lines[index].presumed.is_some());
        let (value, kind) = match found.from {
            Origin::Sale(sale, index, before) => {
                let line = &self.sales[sale].lines[index];
                let (code, then) = (line.product, (line.stock, line.units));
                let units = found.each / line.units * place.units;
                let whole = Place {
                    units,
                    links,
                    again: place.again && found.links == 0,
                    between: place.between || place.again && found.links > 0,
                    ..place
                };
                self.note_place(How::Good, code, then, whole);
                let line = &self.sales[sale].lines[index];
                // This counts units of the sale, not the pieces they became.
                let r = before + decided;
                let part = |n: i64| line.cost * n / line.qty;
                let value = part(r + qty) - part(r);
                if line.recosted {
                    self.noted.insert("found good after the cost changed");
                }
                if decided > 0 && line.cost % line.qty != 0 {
                    self.noted
                        .insert("broken line decided in parts with a remainder");
                }
                self.noted.insert("broken goods of a sale found good");
                // Under the code whose stock the sale took they stay a part of the sale, also
                // when one link took them away and another brought them back. Under any other
                // code they keep what is booked now.
                let kind = if product == line.stock {
                    if links > 0 {
                        self.noted.insert(
                            "found good under the code of the sale again after links there and back",
                        );
                    }
                    Kind::GoodOfSale((sale, index), r * line.units, qty * line.units)
                } else {
                    Kind::GoodKept
                };
                (value, kind)
            }
            Origin::Loose => {
                self.noted.insert("broken goods without a sale found good");
                if place.again {
                    self.noted
                        .insert("broken goods without a sale found good while their code stands alone again");
                }
                if place.links > 0 {
                    self.noted
                        .insert("broken goods without a sale found good after a link");
                }
                if self.holds_any(shop, product) {
                    self.noted.insert("found good where the shop holds some");
                }
                let value = self.newest_cost(product, pieces).unwrap_or(0);
                (value, Kind::GoodLoose)
            }
        };
        self.put(shop, product, &[(pieces, value)]);
        self.record(shop, product, pieces, kind, value);
        self.log[product].last_mut().unwrap().silent = silent;
        if silent {
            self.noted
                .insert("broken goods of a sale at a presumed cost found good");
        }
        self.totals[shop].counts += value;
        Ok(json!({}))
    }

    /// Records what was paid on the purchase just made.
    fn pay_for(&mut self, index: usize, paid: i64, method: Method, mut fields: Value) -> Value {
        let purchase = &mut self.purchases[index];
        let more = paid - purchase.paid();
        if more > 0 {
            purchase.payments.push(Payment {
                id: 0,
                amount: more,
                method: method.unwrap_or(CASH),
                voided: false,
            });
        }
        if purchase.due() > 0 {
            self.noted.insert("purchase partly paid");
        }
        fields["paid_cents"] = paid.into();
        fields["due_cents"] = purchase.due().into();
        fields
    }

    fn buy(&mut self, shop: usize, buying: &Buying) -> Outcome {
        let Buying {
            ref items,
            voucher,
            freight,
            ..
        } = *buying;
        if items.iter().any(|item| item.qty <= 0) {
            return Err(vec!["invalid_quantity"]);
        }
        let mut broken: Vec<_> = items
            .iter()
            .filter_map(|item| item.amount(None).err())
            .map(|code| match code {
                "price_missing" => "unit_price_required",
                code => code,
            })
            .collect();
        if !broken.is_empty() {
            return Err(broken);
        }
        let amounts: Vec<i64> = items.iter().map(|i| i.amount(None).unwrap()).collect();
        let subtotal: i64 = amounts.iter().sum();
        let discount = voucher.unwrap_or(0);
        if discount > subtotal {
            broken.push("discount_too_large");
            return Err(broken);
        }
        let (shares, in_kyat) = split_discount(discount, &amounts);
        let pieces: Vec<i64> = items
            .iter()
            .map(|i| i.qty * UNITS[i.product] * self.stock_of(i.product).1)
            .collect();
        let freights = split(freight, &pieces);
        // Stock code, pieces, landed value, goods value: one arrival for each stock.
        let mut arrivals: Vec<(usize, i64, i64, i64)> = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let stock = self.stock_of(item.product).0;
            let net = amounts[i] - shares[i];
            match arrivals.iter_mut().find(|a| a.0 == stock) {
                Some(a) => {
                    *a = (stock, a.1 + pieces[i], a.2 + net + freights[i], a.3 + net);
                    self.noted.insert("purchase lines merged");
                    if items
                        .iter()
                        .any(|o| o.product != item.product && self.stock_of(o.product).0 == stock)
                    {
                        self.noted.insert("pack and piece bought together");
                    }
                }
                None => arrivals.push((stock, pieces[i], net + freights[i], net)),
            }
        }
        for &(stock, qty, landed, goods) in &arrivals {
            self.put(shop, stock, &[(qty, landed)]);
            let bought = Kind::Bought(self.purchases.len());
            self.record(shop, stock, qty, bought, landed);
            self.log[stock].last_mut().unwrap().free = goods == 0;
            if landed == 0 {
                self.noted.insert("zero-cost purchase");
            }
            if goods == 0 && landed > 0 {
                self.noted.insert("free goods that paid freight");
            }
        }
        let mut shown = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let (stock, units) = self.stock_of(item.product);
            let arrival = arrivals.iter().find(|a| a.0 == stock).unwrap();
            // The reply counts a line in its own code, not in pieces.
            shown.push(
                json!({ "stock_qty": item.qty * UNITS[item.product], "amount_cents": amounts[i],
                "freight_cents": freights[i],
                "landed_unit_cost_cents": arrival.2 * units / arrival.1 }),
            );
            if item.discount.unwrap_or(0) > 0 {
                self.noted.insert("line discount on a purchase");
            }
            if item.foc {
                self.noted.insert("free goods on a purchase");
            }
            if self.links[item.product].is_some() {
                self.noted.insert("pack bought");
            }
        }
        if discount > 0 {
            self.noted.insert("voucher discount on a purchase");
            if in_kyat {
                self.noted.insert("purchase discount split in kyat");
            }
        }
        let lines = items.iter().enumerate().map(|(i, item)| Bought {
            id: 0,
            product: item.product,
            stock: self.stock_of(item.product).0,
            per: self.stock_of(item.product).1,
            units: item.qty * UNITS[item.product],
            net: amounts[i] - shares[i],
            since: self.turned.len(),
        });
        self.purchases.push(Purchase {
            id: 0,
            shop,
            number: String::new(),
            supplier: buying.supplier,
            lines: lines.collect(),
            credited: 0,
            added: arrivals.iter().map(|a| (a.0, a.1, a.2)).collect(),
            sent: items.clone(),
            voided: false,
            frozen: false,
            has_foc: items.iter().any(|item| item.foc),
            goods: subtotal - discount,
            freight,
            freight_method: buying.freight_method.unwrap_or(CASH),
            payments: Vec::new(),
            old: None,
        });
        let goods = subtotal - discount;
        Ok(json!({ "goods_cents": goods, "freight_cents": freight, "lines": shown }))
    }

    fn link(&mut self, code: usize, to: Option<(usize, i64)>) -> Outcome {
        let before = self.links[code];
        let done = self.link_now(code, to);
        if self.links[code] != before {
            let lost = self.lost.iter_mut().filter(|l| l.product == code);
            lost.for_each(|l| l.relinked = true);
        }
        done
    }

    fn link_now(&mut self, code: usize, to: Option<(usize, i64)>) -> Outcome {
        let Some((base, units)) = to else {
            let prices = [1, 2, 3].map(|level| self.list_price(code, level));
            if self.links[code].take().is_some() {
                // All the prices it showed stay, as its own.
                self.own[code] = prices;
                self.noted.insert("unlink");
            }
            return Ok(json!({}));
        };
        let mut broken = Vec::new();
        if base == code {
            broken.push("invalid_link");
        }
        if self.links[base].is_some() || !self.packs_of(code).is_empty() {
            broken.push("link_too_deep");
        }
        let mut lines = self.transfers.iter().flat_map(|t| &t.lines);
        if lines.any(|line| line.product == code && line.is_open()) {
            broken.push("goods_on_the_way");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        if self.links[code].replace((base, units)).is_some() {
            self.noted.insert("link changed");
        } else {
            self.turned.push((code, base, units));
            for shop in 0..SHOPS {
                let qty = self.stock[shop][code].total().0;
                if qty > 0 {
                    self.noted.insert("link of a code that holds stock");
                    self.link_layers(shop, code, base, units);
                } else if qty < 0 {
                    self.noted.insert("link of a code below zero");
                    let (packs, pieces) = (-qty, -qty * units);
                    let short = pieces > self.stock[shop][base].total().0;
                    // If the other code says nothing about the cost either, they stay at what
                    // the packs were taken to cost, and neither code learns one from it.
                    let known = self.latest(base);
                    let presumed = Some(self.stock[shop][code].owed.1)
                        .filter(|&cost| short && cost > 0 && known.is_none_or(|k| k.1 == 0));
                    let known = presumed.map(|cost| (pieces, cost)).or(known);
                    let cost = sum(&self.stock[shop][base].take(pieces, known)).1;
                    self.record(shop, base, pieces, Kind::Removed, cost);
                    let taken = self.log[base].last_mut().unwrap();
                    (taken.link, taken.short, taken.presumed) = (true, short, presumed);
                    // This is what the missing packs cost, and it covers them like goods that
                    // come in, so nothing of them is missing from here on. The pieces that the
                    // other code now lacks are nobody's, and no return cancels them.
                    self.put_in(shop, code, &[(packs, cost)], true);
                    self.record(shop, code, packs, Kind::Added, cost);
                    let covering = self.log[code].last_mut().unwrap();
                    (covering.link, covering.covers) = (true, true);
                    covering.silent = presumed.is_some();
                    if presumed.is_some() {
                        self.noted
                            .insert("link below zero to a code that never had a cost");
                    }
                }
            }
        }
        for purchase in &mut self.purchases {
            purchase.frozen |= purchase.added.iter().any(|a| a.0 == code);
        }
        for back in &mut self.backs {
            back.frozen |= back.lines.iter().any(|l| l.stock == code);
        }
        Ok(json!({}))
    }

    /// Turns a shop's packs into pieces, one layer at a time, oldest first.
    fn link_layers(&mut self, shop: usize, code: usize, base: usize, units: i64) {
        for (qty, cost) in self.stock[shop][code].layers.clone() {
            self.take(shop, code, qty);
            self.record(shop, code, qty, Kind::Removed, cost);
            self.log[code].last_mut().unwrap().link = true;
            self.put(shop, base, &[(qty * units, cost)]);
            self.record(shop, base, qty * units, Kind::Added, cost);
            let silent = self.teaches_nothing(code, cost);
            let added = self.log[base].last_mut().unwrap();
            (added.link, added.silent) = (true, silent);
            if silent {
                self.noted
                    .insert("linked stock that says nothing of the cost");
            }
        }
    }

    fn has_returns(&self, purchase: usize) -> bool {
        let mut live = self.backs.iter().filter(|b| !b.voided);
        live.any(|b| b.purchase == Some(purchase))
    }

    /// Sale units of one purchase line that went back, and what the supplier gave for them.
    fn returned(&self, purchase: usize, line: usize) -> (i64, i64) {
        let live = self.backs.iter().filter(|b| !b.voided);
        let lines = live.filter(|b| b.purchase == Some(purchase));
        let lines = lines.flat_map(|b| &b.lines);
        let named = lines.filter(|l| l.bought == Some(line));
        named.fold((0, 0), |all, l| (all.0 + l.units, all.1 + l.amount))
    }

    /// The parts of one purchase line that went back with the first `backs` returns and were not
    /// voided, in the order they were entered, and whether any was voided.
    fn parts(&self, purchase: usize, line: usize, backs: usize) -> (Vec<Part>, bool) {
        let (mut parts, mut any_voided) = (Vec::new(), false);
        let of = |b: &&Back| b.purchase == Some(purchase);
        for back in self.backs[..backs].iter().filter(of) {
            for l in back.lines.iter().filter(|l| l.bought == Some(line)) {
                if back.voided {
                    any_voided = true;
                    continue;
                }
                parts.push(Part {
                    units: l.units,
                    amount: l.amount,
                    typed: l.typed,
                });
            }
        }
        (parts, any_voided)
    }

    /// The day of a purchase. All but debts from before are of today.
    fn day_of(&self, purchase: usize) -> &str {
        let old = self.purchases[purchase].old.as_ref();
        old.map_or(&self.today, |old| old.date)
    }

    /// Every purchase, the oldest day first, and those of one day in the order of their ids.
    fn by_day(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.purchases.len()).collect();
        order.sort_by_key(|&p| self.day_of(p));
        order
    }

    /// What a shop owes a supplier for, the oldest first.
    fn owing(&self, shop: usize, supplier: usize) -> Vec<usize> {
        let owing =
            |p: &Purchase| (p.shop, p.supplier) == (shop, supplier) && !p.voided && p.due() > 0;
        let mut order = self.by_day();
        order.retain(|&p| owing(&self.purchases[p]));
        order
    }

    /// Notes what the order of a set-off did, before it is booked.
    fn note_old_purchase(&mut self, p: usize) {
        let purchase = &self.purchases[p];
        let Some(old) = &purchase.old else {
            return;
        };
        self.noted.insert("return taken off an old supplier debt");
        let date = old.date;
        let owing = self.owing(purchase.shop, purchase.supplier);
        let old_date = |i: usize| self.purchases[i].old.as_ref().map(|old| old.date);
        if owing.iter().any(|&i| i < p && old_date(i).is_none()) {
            self.noted
                .insert("old supplier debt cleared before a purchase made earlier");
        }
        if owing
            .iter()
            .any(|&i| i < p && old_date(i).is_some_and(|other| other > date))
        {
            self.noted
                .insert("old supplier debt cleared before a newer one entered earlier");
        }
        if owing.iter().any(|&i| i > p && old_date(i) == Some(date)) {
            self.noted
                .insert("old supplier debts of one day cleared in turn");
        }
    }

    /// Takes what a supplier owes a shop off what the shop owes it: returns in order, purchases
    /// by day and then in order, but `first` before the others.
    fn set_off(&mut self, supplier: usize, shop: usize, first: Option<usize>) {
        let order: Vec<usize> = first.into_iter().chain(self.by_day()).collect();
        for b in 0..self.backs.len() {
            let back = &self.backs[b];
            if (back.supplier, back.shop) != (supplier, shop) {
                continue;
            }
            for &p in &order {
                let purchase = &mut self.purchases[p];
                if purchase.voided || (purchase.supplier, purchase.shop) != (supplier, shop) {
                    continue;
                }
                let amount = self.backs[b].open().min(purchase.due());
                if amount <= 0 {
                    continue;
                }
                self.note_old_purchase(p);
                self.purchases[p].credited += amount;
                *self.backs[b].credits.entry(p).or_default() += amount;
                let own = self.backs[b].purchase;
                self.noted.insert(match own {
                    Some(own) if own == p => "return taken off its own purchase",
                    _ => "return taken off another purchase",
                });
                if self.backs[b].credits.len() > 1 {
                    self.noted.insert("return taken off two purchases");
                }
            }
        }
        let mine = |s: usize, at: usize| (s, at) == (supplier, shop);
        let mut due = self.purchases.iter();
        let due = due.any(|p| !p.voided && mine(p.supplier, p.shop) && p.due() > 0);
        let open = self.backs.iter();
        let open = open
            .filter(|b| mine(b.supplier, b.shop))
            .any(|b| b.open() > 0);
        assert!(!(due && open), "the model left both sides owing");
    }

    fn send_back(&mut self, shop: usize, sent: &Returning) -> Outcome {
        let mut broken = Vec::new();
        let mut purchase = None;
        let supplier = match sent.purchase {
            Some(index) => {
                let found = self.purchases.get(index).filter(|p| p.shop == shop);
                let Some(found) = found else {
                    return Err(vec!["not_found"]);
                };
                if found.voided {
                    return Err(vec!["already_voided"]);
                }
                if sent.supplier.is_some_and(|s| s != found.supplier) {
                    broken.push("another_supplier");
                }
                purchase = Some(index);
                found.supplier
            }
            None => sent.supplier.unwrap_or_else(|| {
                broken.push("supplier_required");
                0
            }),
        };
        if sent.lines.iter().any(|l| l.qty <= 0) {
            broken.push("invalid_quantity");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        let back = self.backs.len();
        self.backs.push(Back {
            id: 0,
            shop,
            supplier,
            purchase,
            lines: Vec::new(),
            total: 0,
            refunds: Vec::new(),
            credits: BTreeMap::new(),
            voided: false,
            frozen: false,
        });
        let mut asked = BTreeMap::<usize, i64>::new();
        // The parts of each purchase line in this return so far, also those that took no goods,
        // and what every line that lacks stock would have come to. Later lines are judged as if
        // these had gone.
        let mut here_too = BTreeMap::<usize, Vec<Part>>::new();
        let mut unfilled = 0;
        for (i, line) in sent.lines.iter().enumerate() {
            // The other lines are still looked at, as any rule may be named.
            if line.bare && purchase.is_some() {
                broken.push("purchase_or_product");
                continue;
            }
            // A debt from before has no lines, so what is named is not of it.
            if purchase.is_some_and(|p| self.purchases[p].old.is_some()) {
                broken.push("unknown_line");
                continue;
            }
            let bought = purchase.map(|p| self.purchases[p].lines[line.line].clone());
            let product = bought.as_ref().map_or(line.product, |b| b.product);
            let each = if line.sale_unit { 1 } else { UNITS[product] };
            let units = line.qty * each;
            let typed = line.price.map(|price| price * line.qty);
            // Its goods became pieces of a code that it no longer names.
            let place = bought.as_ref().map(|b| self.place(b.stock, b.since, false));
            let lost = place.is_some_and(|place| place.again);
            if lost {
                broken.push("code_linked_since");
            }
            let amount = match (purchase, &bought) {
                (Some(p), Some(bought)) => {
                    let (mut parts, any_voided) = self.parts(p, line.line, back);
                    let now = here_too.entry(line.line).or_default();
                    parts.extend_from_slice(now);
                    let before: i64 = parts.iter().map(|part| part.units).sum();
                    let given: i64 = parts.iter().map(|part| part.amount).sum();
                    // Lines of this return that came before count too, refused or not.
                    let asked = asked.entry(line.line).or_default();
                    *asked += units;
                    let held_back = self.returned(p, line.line).0;
                    let earlier = self.backs[back].lines.iter();
                    let here: i64 = earlier
                        .filter(|l| l.bought == Some(line.line))
                        .map(|l| l.units)
                        .sum();
                    if held_back - here + *asked > bought.units {
                        broken.push("more_than_bought");
                        continue;
                    }
                    let share = |k: i64| worth_of(bought.net, k, bought.units);
                    let rest = bought.net - given;
                    if typed.is_some_and(|amount| amount > rest) {
                        broken.push("more_than_paid");
                        continue;
                    }
                    let fair = fair_for(bought.net, bought.units, &parts, units);
                    if typed.is_none() && fair > rest {
                        self.noted.insert("return capped at what is left");
                    }
                    if typed.is_none()
                        && share(before + units) != bought.net * (before + units) / bought.units
                    {
                        self.noted.insert("supplier return rounded to whole kyat");
                    }
                    if typed.is_none() && bought.net == 0 {
                        self.noted.insert("free goods sent back");
                    }
                    if before > 0 {
                        self.noted.insert("line returned in parts");
                    }
                    if typed.is_none() && any_voided {
                        let plain = (share(before + units) - share(before)).min(rest);
                        if fair.min(rest).max(0) != plain {
                            self.noted
                                .insert("part after a void giving other than its plain share");
                        }
                        if fair < 0 {
                            self.noted.insert("part after a void giving nothing");
                        }
                        if parts.iter().any(|part| part.typed) {
                            self.noted
                                .insert("part after a void and beside an agreed price");
                        }
                    }
                    let amount = typed.unwrap_or(fair.min(rest).max(0));
                    now.push(Part {
                        units,
                        amount,
                        typed: typed.is_some(),
                    });
                    amount
                }
                _ => typed.unwrap_or(0),
            };
            if lost {
                continue;
            }
            // A purchase line goes back out of the stock it joined, or as the pieces that links
            // have made of its goods since.
            let mut lot = None;
            let (stock, per) = match (&bought, place) {
                (Some(b), Some(place)) => {
                    // Links since then have made more pieces of it, for the same money.
                    let (qty, landed) = self.brought(purchase.unwrap())[&b.stock];
                    lot = Some((qty * place.units, landed));
                    self.note_place(How::ToSupplier, product, (b.stock, b.per), place);
                    if (b.stock, b.per) != self.stock_of(product) {
                        self.noted.insert("supplier return after its link changed");
                    }
                    if self.links[b.stock].is_some() {
                        self.noted
                            .insert("supplier return of goods whose code became a pack");
                    }
                    (place.code, b.per * place.units)
                }
                _ => self.stock_of(product),
            };
            let pieces = units * per;
            // Never below zero, whether or not the shop sells without stock.
            if pieces > self.stock[shop][stock].total().0 {
                broken.push("not_enough_stock");
                unfilled += amount;
                continue;
            }
            if self.links[product].is_some() {
                self.noted.insert("pack sent back");
            }
            if purchase.is_some_and(|p| self.purchases[p].frozen) {
                self.noted.insert("supplier return after a link");
            }
            let known = self.latest(stock);
            let (cost, met) = self.stock[shop][stock].send_back(pieces, lot, known);
            let names = SENT_BACK.iter().zip(met).filter(|found| found.1);
            self.noted.extend(names.map(|(names, _)| names[0]));
            self.record(shop, stock, pieces, Kind::SentBack((back, i)), cost);
            self.log[stock].last_mut().unwrap().lot = lot;
            self.noted.insert(match (purchase, line.sale_unit) {
                (Some(_), false) => "purchase line sent back in purchase units",
                (Some(_), true) => "purchase line sent back in sale units",
                (None, false) => "goods sent back without their purchase",
                (None, true) => "goods without their purchase sent back in sale units",
            });
            if purchase.is_some() && line.price.is_some() {
                self.noted
                    .insert("goods sent back at a typed price of a line");
            }
            self.backs[back].total += amount;
            self.backs[back].lines.push(BackLine {
                bought: purchase.map(|_| line.line),
                stock,
                pieces,
                units,
                amount,
                typed: line.price.is_some(),
                cost,
                right: cost,
            });
        }
        let total = self.backs[back].total;
        let received = sent.received.unwrap_or(0);
        let priced = broken.iter().all(|&code| code == "not_enough_stock");
        if priced && received > total + unfilled {
            broken.push("received_more_than_due");
        }
        if !broken.is_empty() {
            return Err(broken);
        }
        let cost: i64 = self.backs[back].lines.iter().map(|l| l.cost).sum();
        self.totals[shop].supplier_returns += total - cost;
        if received > 0 {
            self.backs[back].refunds.push(Payment {
                id: 0,
                amount: received,
                method: sent.method.unwrap_or(CASH),
                voided: false,
            });
            self.noted.insert("money with a supplier return");
        }
        self.set_off(supplier, shop, purchase);
        if self.backs[back].open() > 0 {
            self.noted.insert("supplier left owing");
        }
        let made = &self.backs[back];
        Ok(json!({ "total_cents": total, "received_cents": received,
            "credited_cents": made.credited(), "open_cents": made.open() }))
    }

    fn receive(&mut self, index: usize, amount: i64, method: Method) -> Outcome {
        let back = self.backs.get_mut(index).ok_or(vec!["not_found"])?;
        let mut wrong = Vec::new();
        if amount <= 0 {
            wrong.push("invalid_amount");
        }
        if back.voided {
            wrong.push("not_found");
        } else if amount > back.open() {
            wrong.push("received_more_than_due");
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        back.refunds.push(Payment {
            id: 0,
            amount,
            method: method.unwrap_or(CASH),
            voided: false,
        });
        self.noted.insert("supplier money received later");
        Ok(json!({}))
    }

    /// Only the money is undone. The return stands, and what is open of it again comes off the
    /// purchase it belongs to first, then off the oldest others. The supplier owes the rest.
    fn void_refund(&mut self, index: usize, refund: usize) -> Outcome {
        let back = self.backs.get_mut(index).ok_or(vec!["not_found"])?;
        let refund = back.refunds.get_mut(refund).ok_or(vec!["not_found"])?;
        if refund.voided {
            return Err(vec!["already_voided"]);
        }
        refund.voided = true;
        let (supplier, shop, own) = (back.supplier, back.shop, back.purchase);
        let mut all = 0..self.purchases.len();
        if all.any(|p| {
            let of = &self.purchases[p];
            (of.supplier, of.shop) == (supplier, shop) && self.was_corrected(p)
        }) {
            self.noted
                .insert("supplier money voided after an old debt was corrected");
        }
        let owing = self.owing(shop, supplier);
        if own.is_some_and(|own| owing.contains(&own) && owing[0] != own) {
            self.noted
                .insert("supplier money voided and put on its own purchase before an older one");
        }
        if own.is_none() && owing.len() > 1 {
            self.noted
                .insert("supplier money voided of a return without a purchase");
        }
        self.set_off(supplier, shop, own);
        Ok(json!({}))
    }

    /// Whether it is a debt from before that is no longer as it was entered.
    fn was_corrected(&self, purchase: usize) -> bool {
        let old = self.purchases[purchase].old.as_ref();
        old.is_some_and(|old| old.changes.len() > 1)
    }

    fn void_back(&mut self, index: usize) -> Outcome {
        let back = self.backs.get(index).ok_or(vec!["not_found"])?.clone();
        if back.voided {
            return Err(vec!["already_voided"]);
        }
        if back.frozen {
            return Err(vec!["code_linked_since"]);
        }
        let shop = back.shop;
        for (&p, &amount) in &back.credits {
            self.purchases[p].credited -= amount;
            self.noted.insert("void of a return that had credits");
            if self.was_corrected(p) {
                self.noted
                    .insert("void of a return on a corrected old supplier debt");
            }
        }
        if back.received() > 0 {
            self.noted.insert("void of a return that had money");
        }
        {
            let back = &mut self.backs[index];
            back.voided = true;
            back.credits.clear();
            back.refunds.iter_mut().for_each(|r| r.voided = true);
        }
        let mut cost = 0;
        for (i, line) in back.lines.iter().enumerate() {
            if line.right != line.cost {
                self.noted.insert("void of a return after a re-cost");
            }
            if self.put(shop, line.stock, &[(line.pieces, line.right)]) != 0 {
                self.noted
                    .insert("voided return covering below zero with a correction");
            }
            let came = Kind::CameBack((index, i));
            let silent = self.teaches_nothing(line.stock, line.right);
            self.record(shop, line.stock, line.pieces, came, line.right);
            if silent {
                self.log[line.stock].last_mut().unwrap().silent = true;
                self.noted
                    .insert("voided supplier return that says nothing of the cost");
            }
            cost += line.right;
        }
        self.totals[shop].supplier_returns -= back.total - cost;
        self.set_off(back.supplier, shop, None);
        Ok(json!({}))
    }

    /// A return to a supplier: mostly of a purchase, mostly within what is left of its lines.
    fn generate_send_back(&self, rng: &mut Rng, shop: usize) -> (usize, Op) {
        let live: Vec<usize> = (0..self.purchases.len())
            .filter(|&i| !self.purchases[i].voided)
            .filter(|&i| self.purchases[i].old.is_none())
            .collect();
        let mut shop = shop;
        let mut purchase = None;
        let mut lines = Vec::new();
        let mut supplier = Some(rng.below(SUPPLIERS));
        if !self.purchases.is_empty() && rng.chance(70) {
            let index = if !live.is_empty() && rng.chance(95) {
                live[rng.index(live.len())]
            } else {
                rng.index(self.purchases.len())
            };
            let found = &self.purchases[index];
            purchase = Some(index);
            shop = found.shop;
            if rng.chance(3) {
                shop = (shop + 1) % SHOPS;
            }
            supplier = match rng.below(100) {
                0..3 => Some((found.supplier + 1) % SUPPLIERS),
                3..50 => Some(found.supplier),
                _ => None,
            };
            for _ in 0..1 + rng.below(2) {
                if found.old.is_some() {
                    lines.push(BackSent {
                        line: 0,
                        product: rng.below(GOODS),
                        qty: 1,
                        sale_unit: rng.chance(50),
                        price: Some(97),
                        bare: rng.chance(50),
                    });
                    continue;
                }
                let line = rng.below(found.lines.len());
                let bought = &found.lines[line];
                let (before, given) = self.returned(index, line);
                let left = bought.units - before;
                let sale_unit = rng.chance(50);
                let each = if sale_unit { 1 } else { UNITS[bought.product] };
                let most = left / each;
                let qty = if rng.chance(6) || most == 0 {
                    most + 1
                } else {
                    let part = 1 + rng.below(most as usize) as i64;
                    rng.pick(&[most, part, 1])
                };
                let fair = (bought.net - given) / qty;
                let price = rng
                    .chance(35)
                    .then(|| rng.pick(&[fair, fair, fair / 2, 0, fair + 1]));
                lines.push(BackSent {
                    line,
                    product: bought.product,
                    qty,
                    sale_unit,
                    price,
                    bare: rng.chance(3),
                });
            }
        } else {
            // Often where a debt from before is owed.
            let owed: Vec<(usize, usize)> = self
                .purchases
                .iter()
                .filter(|p| p.old.is_some() && p.due() > 0)
                .map(|p| (p.shop, p.supplier))
                .collect();
            if !owed.is_empty() && rng.chance(40) {
                let (at, to) = rng.pick(&owed);
                (shop, supplier) = (at, Some(to));
            }
            if rng.chance(3) {
                supplier = None;
            }
            // Mostly goods the shop holds, as no return goes below zero.
            let held: Vec<usize> = (0..GOODS).filter(|&p| self.on_hand(shop, p) > 0).collect();
            for _ in 0..1 + rng.below(2) {
                let product = if !held.is_empty() && rng.chance(80) {
                    rng.pick(&held)
                } else {
                    self.some_code(rng, None)
                };
                let sale_unit = rng.chance(50);
                let qty = if rng.chance(2) {
                    0
                } else {
                    rng.pick(&[1, 1, 3, 7])
                };
                lines.push(BackSent {
                    line: 0,
                    product,
                    qty,
                    sale_unit,
                    price: Some(rng.pick(&PRICES)),
                    bare: false,
                });
            }
        }
        let mut sent = Returning {
            purchase,
            supplier,
            lines,
            received: None,
            method: some_method(rng),
        };
        if rng.chance(40) {
            // What it comes to, to ask for all of it, part of it or too much.
            let tried = self.clone().send_back(shop, &sent);
            let total = tried.map_or(0, |v| v["total_cents"].as_i64().unwrap());
            sent.received = Some(rng.pick(&[0, total / 3, total / 2, total, total + 1]));
        }
        (shop, Op::SendBack(sent))
    }

    /// Money for a return, and the two voids of the returns side.
    fn generate_supplier(&self, rng: &mut Rng, shop: usize) -> Option<(usize, Op)> {
        if rng.chance(8) {
            return Some(self.generate_send_back(rng, shop));
        }
        if self.backs.is_empty() {
            return None;
        }
        let some = |rng: &mut Rng, fits: &dyn Fn(&Back) -> bool| {
            let found: Vec<usize> = (0..self.backs.len())
                .filter(|&i| fits(&self.backs[i]))
                .collect();
            if !found.is_empty() && rng.chance(85) {
                found[rng.index(found.len())]
            } else {
                rng.index(self.backs.len())
            }
        };
        if rng.chance(4) {
            let index = some(rng, &|b| b.open() > 0);
            let open = self.backs[index].open();
            let amount = rng.pick(&[open, open / 3 + 1, open / 7 + 1, open + 1, 0]);
            let shop = self.backs[index].shop;
            return Some((shop, Op::Receive(index, amount, some_method(rng))));
        }
        if rng.chance(3) {
            let index = some(rng, &|b| !b.voided);
            return Some((self.backs[index].shop, Op::VoidBack(index)));
        }
        if rng.chance(3) {
            let index = some(rng, &|b| b.received() > 0);
            let count = self.backs[index].refunds.len();
            let refund = if count == 0 { 0 } else { rng.index(count) };
            return Some((self.backs[index].shop, Op::VoidRefund(index, refund)));
        }
        None
    }

    fn expenses_of(&self, shop: usize) -> i64 {
        let kept = self.expenses.iter().filter(|e| e.shop == shop && !e.voided);
        kept.map(|e| e.amount).sum()
    }

    fn paid_to_suppliers(&self, shop: usize) -> i64 {
        let own = self.purchases.iter().filter(|p| p.shop == shop);
        own.map(Purchase::paid).sum()
    }

    fn freight_paid(&self, shop: usize) -> i64 {
        let own = self.purchases.iter();
        let own = own.filter(|p| p.shop == shop && !p.voided);
        own.map(|p| p.freight).sum()
    }

    fn received_from_suppliers(&self, shop: usize) -> i64 {
        let own = self.backs.iter().filter(|b| b.shop == shop);
        own.map(Back::received).sum()
    }

    /// Quantity `qty` of a base, sometimes written with one of its packs.
    fn in_packs(&self, rng: &mut Rng, base: usize, qty: i64) -> Vec<(usize, i64)> {
        let packs = self.packs_of(base);
        if packs.is_empty() || !rng.chance(50) {
            return vec![(base, qty)];
        }
        let (pack, units) = rng.pick(&packs);
        if qty % units == 0 && rng.chance(60) {
            vec![(pack, qty / units)]
        } else {
            vec![(pack, qty / units), (base, qty % units)]
        }
    }

    /// A product, often the pack or the piece of one already on the voucher.
    fn some_code(&self, rng: &mut Rng, first: Option<usize>) -> usize {
        if let Some(first) = first.filter(|_| rng.chance(35)) {
            let base = self.stock_of(first).0;
            let mut codes = vec![base];
            codes.extend(self.packs_of(base).iter().map(|p| p.0));
            return rng.pick(&codes);
        }
        rng.below(GOODS)
    }

    fn generate_item(
        &self,
        rng: &mut Rng,
        product: usize,
        qty: i64,
        list: Option<i64>,
        level: Option<usize>,
    ) -> Item {
        let foc = rng.chance(10);
        let price = if foc {
            rng.chance(50).then(|| rng.pick(&PRICES))
        } else if rng.chance(if list.is_some() { 30 } else { 2 }) {
            None
        } else {
            Some(rng.pick(&PRICES))
        };
        let gross = qty * price.or(list).unwrap_or(0);
        let discount = if foc {
            rng.chance(5).then_some(1)
        } else if rng.chance(20) {
            let most = if rng.chance(8) { gross + 1 } else { gross };
            Some(rng.pick(&[1.min(gross), gross / 3, most]))
        } else {
            None
        };
        Item {
            product,
            qty,
            price,
            discount,
            foc,
            level,
        }
    }

    fn generate_voucher_discount(rng: &mut Rng, subtotal: i64) -> Option<i64> {
        let most = if rng.chance(8) {
            subtotal + 1
        } else {
            subtotal
        };
        rng.chance(20)
            .then(|| rng.pick(&[1.min(subtotal), subtotal / 7, subtotal / 3, most]))
    }

    fn generate_link(&self, rng: &mut Rng) -> Op {
        let below = (1..GOODS)
            .find(|&p| self.links[p].is_none() && self.stock.iter().any(|s| s[p].total().0 < 0));
        let code = if let Some(code) = below.filter(|_| rng.chance(25)) {
            code
        } else if rng.chance(75) {
            rng.pick(&[3, 4])
        } else {
            rng.pick(&[1, 2])
        };
        // Product 0 keeps the list price, so it only asks for a link that must be refused.
        if rng.chance(8) && !self.packs_of(0).is_empty() {
            return Op::Link(0, Some((1, 2)));
        }
        if self.links[code].is_some() && rng.chance(65) {
            return Op::Link(code, None);
        }
        let base = if rng.chance(12) {
            rng.below(GOODS)
        } else {
            rng.pick(&[0, 1, 2])
        };
        Op::Link(code, Some((base, rng.pick(&PACKS))))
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
            let mut product = self.some_code(rng, lines.first().map(|l| l.0));
            if !rng.chance(5) {
                while lines.iter().any(|line| line.0 == product) {
                    product = (product + 1) % GOODS;
                }
            }
            let held = self.on_hand(shop, product);
            let (qty, requested) = if rng.chance(if held <= 0 { 70 } else { 5 }) {
                (0, Some(rng.pick(&[1, 7])))
            } else if rng.chance(5) {
                (held.max(0) + 1, None)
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
            // A code that was linked after this transfer would now be read as a pack.
            if self.links[line.product].is_some() && rng.chance(80) {
                continue;
            }
            let whole = line.sent.max(line.received);
            let counted = line.counted.unwrap_or(0);
            let qty = if line.extra() > 0 && rng.chance(20) {
                // Lower, down to what is already in stock.
                line.received + rng.below((counted - line.received) as usize) as i64
            } else if line.added > 0 && rng.chance(50) {
                line.received + line.added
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
            lines.extend(self.in_packs(rng, line.product, qty));
        }
        // Sometimes a product that never had a cost, so it is worth nothing if it is found later.
        let unpriced = (0..GOODS).find(|&p| self.newest_cost(p, 1).is_none());
        let product = unpriced
            .filter(|_| rng.chance(50))
            .unwrap_or_else(|| rng.below(GOODS));
        let base = self.stock_of(product).0;
        if mode >= 70
            && rng.chance(50)
            && transfer.line_of(base).is_none()
            && !lines.iter().any(|l| self.stock_of(l.0).0 == base)
        {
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
        let mut lines: Vec<(usize, i64, Fate)> = (0..open.len().min(1 + rng.below(2)))
            .map(|i| {
                let line = open[(first + i) % open.len()];
                let fate = if rng.chance(8) || !line.is_open() {
                    rng.pick(&FATES)
                } else if line.extra() > 0 && rng.chance(8) {
                    // Refused: nothing is missing while something is extra.
                    rng.pick(&FATES[..3])
                } else if line.extra() > 0
                    && (line.lost || self.newest_cost(line.product, 1).is_none())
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
        // Two explanations of one stock are not merged, so name each stock once.
        let mut named = BTreeSet::new();
        lines.retain(|line| named.insert(self.stock_of(line.0).0));
        for line in &mut lines {
            let packs = self.packs_of(line.0);
            if !packs.is_empty() && rng.chance(50) {
                let (pack, units) = rng.pick(&packs);
                if line.1 % units == 0 {
                    (line.0, line.1) = (pack, line.1 / units);
                }
            }
        }
        Op::Settle(index, lines)
    }

    /// The sending shop puts right how many it sent: more, fewer, too few, too many, or a
    /// product that was left off.
    fn generate_correct(&self, rng: &mut Rng) -> (usize, Op) {
        let index = self.some_transfer(rng, |t| t.status() != "done");
        let transfer = &self.transfers[index];
        let from = transfer.from;
        let mut lines = Vec::new();
        let mut named = BTreeSet::new();
        for _ in 0..1 + rng.below(2) {
            let known = &transfer.lines[rng.below(transfer.lines.len())];
            let product = if rng.chance(25) {
                self.stock_of(rng.below(GOODS)).0
            } else {
                known.product
            };
            // A code linked since would be read as a pack.
            if (self.links[product].is_some() && rng.chance(80)) || !named.insert(product) {
                continue;
            }
            let line = transfer.line_of(product).map(|i| &transfer.lines[i]);
            let (sent, way, extra) = line.map_or((0, 0, 0), |l| (l.sent, l.way_qty(), l.extra()));
            let held = self.stock[from][self.stock_of(product).0].total().0.max(0);
            let choice = rng.below(100);
            let qty = match choice {
                0..25 if extra > 0 => sent + rng.pick(&[extra, extra.min(1), extra + 3]),
                0..35 => sent + rng.pick(&[1, 3, 7, held.max(1)]).min(held.max(1)),
                35..75 if way > 0 => sent - 1 - rng.below(way.min(sent).max(1) as usize) as i64,
                75..85 => sent - way - 1,
                85..92 => sent + held + 1,
                92..96 => 0,
                _ => sent,
            };
            lines.extend(self.in_packs(rng, product, qty.max(0)));
        }
        if lines.is_empty() {
            let first = &transfer.lines[0];
            lines.push((first.product, first.sent + 1));
        }
        if rng.chance(3) {
            lines.push(lines[0]);
        }
        (from, Op::Correct(index, lines))
    }

    fn generate_prices(&self, rng: &mut Rng) -> Op {
        let packs: Vec<usize> = (0..GOODS).filter(|&p| self.links[p].is_some()).collect();
        let code = if !packs.is_empty() && rng.chance(70) {
            rng.pick(&packs)
        } else {
            rng.below(GOODS)
        };
        let level = 1 + rng.below(3);
        let price = match rng.below(10) {
            0..3 => None,
            3 => Some(0),
            _ => Some(rng.pick(&PRICES)),
        };
        Op::Prices(code, vec![(level, price)])
    }

    /// Usually fully paid, sometimes in part or too much.
    /// On a voucher in whole kyat the discount is whole too, and there more often.
    fn voucher_in_kyat(
        rng: &mut Rng,
        whole: bool,
        voucher: Option<i64>,
        subtotal: i64,
    ) -> Option<i64> {
        if !whole {
            return voucher;
        }
        let more = || {
            rng.chance(50)
                .then(|| rng.pick(&[subtotal / 7, subtotal / 3]))
        };
        voucher.or_else(more).map(whole_kyat)
    }

    fn generate_paid(rng: &mut Rng, goods: i64) -> Option<i64> {
        rng.chance(65).then(|| {
            let goods = goods.max(0);
            let most = if rng.chance(15) { goods + 1 } else { goods };
            rng.pick(&[0, goods / 3, goods / 2, most])
        })
    }

    /// No parts, which sends `paid_cents`, or up to three methods that add up to it.
    fn generate_parts(rng: &mut Rng, paid: i64) -> Vec<(usize, i64)> {
        if paid <= 0 || rng.chance(33) {
            return Vec::new();
        }
        let count = 1 + rng.below(paid.min(3) as usize);
        let first = rng.below(METHODS.len());
        let mut left = paid;
        (0..count)
            .map(|i| {
                let others = (count - i - 1) as i64;
                let amount = if others == 0 {
                    left
                } else {
                    1 + rng.below((left - others) as usize) as i64
                };
                left -= amount;
                ((first + i) % METHODS.len(), amount)
            })
            .collect()
    }

    fn generate_purchase(&self, rng: &mut Rng) -> Buying {
        let same = rng.pick(&[3, 7, 11]);
        // Half the vouchers are typed in whole kyat, with several pieces and more discounts.
        let whole = rng.chance(50);
        let mut items: Vec<Item> = Vec::new();
        for _ in 0..1 + rng.below(4) {
            let qty = if rng.chance(60) {
                same
            } else {
                rng.pick(&[1, 3, 7, 11])
            };
            let product = self.some_code(rng, items.first().map(|i| i.product));
            let qty = if whole && qty == 1 { 3 } else { qty };
            let item = self.generate_item(rng, product, qty, None, None);
            items.push(if whole { item.in_kyat(None) } else { item });
        }
        if rng.chance(6) {
            items[0].qty = 0;
        }
        let mut freight = rng.pick(&[0, 1, 2, 100, 1_000, 10_007, 300_001]);
        if rng.chance(8) {
            freight = 0;
            for item in &mut items {
                (item.price, item.discount) = (Some(0), None);
            }
        }
        // A voucher of nothing but free goods.
        if rng.chance(6) {
            for item in &mut items {
                (item.foc, item.discount) = (true, None);
            }
        }
        let subtotal: i64 = items.iter().map(|i| i.amount(None).unwrap_or(0)).sum();
        let voucher = Self::generate_voucher_discount(rng, subtotal);
        let voucher = Self::voucher_in_kyat(rng, whole, voucher, subtotal);
        let paid = Self::generate_paid(rng, subtotal - voucher.unwrap_or(0));
        Buying {
            supplier: usize::from(rng.chance(25)),
            items,
            voucher,
            freight,
            paid,
            method: some_method(rng),
            freight_method: some_method(rng),
        }
    }

    /// Mostly the old voucher typed again with a line put right, by the shop that made it.
    fn generate_replace(&self, rng: &mut Rng) -> (usize, Op) {
        let all = self.purchases.len();
        let open: Vec<usize> = (0..all)
            .filter(|&i| !self.purchases[i].voided && !self.purchases[i].frozen)
            .filter(|&i| self.purchases[i].old.is_none())
            .collect();
        let index = if rng.chance(4) {
            all
        } else if !open.is_empty() && rng.chance(85) {
            open[rng.index(open.len())]
        } else {
            rng.index(all)
        };
        // Sometimes one that returned goods have paid off, left for the server to price.
        let settled: Vec<usize> = open
            .iter()
            .copied()
            .filter(|&i| self.purchases[i].credited > 0 && self.purchases[i].due() == 0)
            .filter(|&i| !self.has_returns(i) && self.can_void(i))
            .collect();
        let by_credit = !settled.is_empty() && rng.chance(60);
        let index = if by_credit { rng.pick(&settled) } else { index };
        let old = self.purchases.get(index);
        let mut shop = old.map_or(0, |p| p.shop);
        if rng.chance(5) {
            shop = (shop + 1) % SHOPS;
        }
        let mut buying = self.generate_purchase(rng);
        // A debt from before has no lines to type again.
        if let Some(old) = old.filter(|p| p.old.is_none() && (by_credit || rng.chance(65))) {
            buying.items = old.sent.clone();
            if rng.chance(85) {
                buying.supplier = old.supplier;
            }
            buying.voucher = None;
            buying.freight = rng.pick(&[0, 100, 10_007]);
            let line = rng.below(buying.items.len());
            let item = &mut buying.items[line];
            (item.price, item.discount) = (Some(rng.pick(&PRICES)), None);
            if rng.chance(30) {
                item.qty = rng.pick(&[1, 3, 7, 11]);
            }
            buying.paid = None;
            if !by_credit && rng.chance(25) {
                let paid = old.paid();
                buying.paid = Some(rng.pick(&[0, paid / 2, paid, paid + 1]));
            }
        }
        // Which method transport has on a correction, where the old voucher had none, is not
        // said, so one is named there.
        if buying.freight > 0
            && buying.freight_method.is_none()
            && old.is_some_and(|p| p.freight == 0)
        {
            buying.freight_method = Some(rng.below(METHODS.len()));
        }
        let reason = if rng.chance(8) {
            rng.pick(&[None, Some("")])
        } else {
            Some("wrong")
        };
        (shop, Op::Replace(index, reason, buying))
    }

    /// A count that is right, just within the allowed difference, just outside it, or far off.
    fn generate_count_of_cash(&self, rng: &mut Rng, shop: usize) -> Op {
        let allowed = self.allowed[shop];
        let off = match rng.below(4) {
            0 => 0,
            1 => allowed,
            2 => allowed + 1,
            _ => allowed + rng.pick(&[1_009, 1_000_003]),
        };
        let off = if rng.chance(50) { off } else { -off };
        Op::Drawer(rng.chance(70), (self.expected(shop) + off).max(0))
    }

    fn generate_accept(rng: &mut Rng) -> Op {
        let seeing = [
            Seeing::Now,
            Seeing::Now,
            Seeing::Now,
            Seeing::Now,
            Seeing::OlderCount,
            Seeing::OtherAmount,
        ];
        Op::Accept(rng.pick(&seeing))
    }

    /// Cash moves, counts of the drawer, its two amounts, and voided receipts.
    fn generate_drawer(&self, rng: &mut Rng, shop: usize) -> Option<(usize, Op)> {
        if let Some(shop) = self.miscounted.filter(|_| rng.chance(40)) {
            return Some(if rng.chance(20) {
                (shop, Self::generate_accept(rng))
            } else {
                (shop, self.generate_count_of_cash(rng, shop))
            });
        }
        if rng.chance(6) {
            return Some((shop, self.generate_count_of_cash(rng, shop)));
        }
        if rng.chance(2) {
            return Some((shop, Self::generate_accept(rng)));
        }
        if rng.chance(1) {
            let opening = rng.chance(70).then(|| rng.pick(&OPENINGS));
            let allowed = rng.chance(70).then(|| rng.pick(&DIFFERENCES));
            return Some((shop, Op::CashAmounts(opening, allowed)));
        }
        if !self.receipts.is_empty() && rng.chance(4) {
            let shared: Vec<usize> = (0..self.receipts.len())
                .filter(|&i| self.receipts[i].shared && !self.receipts[i].voided)
                .collect();
            let index = if !shared.is_empty() && rng.chance(50) {
                shared[rng.index(shared.len())]
            } else {
                rng.index(self.receipts.len())
            };
            let mut by = self.receipts[index].shop;
            if rng.chance(20) {
                by = shop;
            }
            return Some((by, Op::VoidReceipt(index)));
        }
        if rng.chance(4) {
            let incoming = rng.chance(30);
            let other = (shop + 1 + rng.below(SHOPS - 1)) % SHOPS;
            let other = rng.chance(if incoming { 10 } else { 60 }).then_some(other);
            let amount = rng.pick(&[0, 97, 1_009, 7_919, 99_991]);
            return Some((shop, Op::Move(incoming, other, amount)));
        }
        if !self.cash_moves.is_empty() && rng.chance(3) {
            return Some((shop, Op::VoidMove(rng.index(self.cash_moves.len()))));
        }
        None
    }

    /// Mostly where something is owed: the whole debt, more than the oldest sale of it, less,
    /// or too much.
    fn generate_customer_payment(&self, rng: &mut Rng, mut shop: usize) -> (usize, Op) {
        let mut who = rng.below(CUSTOMERS);
        if rng.chance(80) {
            let owing: Vec<(usize, usize)> = (0..SHOPS)
                .flat_map(|s| (0..CUSTOMERS).map(move |c| (s, c)))
                .filter(|&(s, c)| self.owed(s, c) > 0)
                .collect();
            if !owing.is_empty() {
                (shop, who) = rng.pick(&owing);
            }
        }
        if rng.chance(3) {
            who = CUSTOMERS;
        }
        let owed = self.owed(shop, who);
        let debts = self.debts(shop, who);
        let first = debts.first().map_or(0, |&i| self.sales[i].due());
        let amount = rng.pick(&[
            owed,
            owed,
            first,
            first + 1,
            first + (owed - first) / 2,
            owed / 3 + 1,
            owed + 1,
            0,
        ]);
        let off = if rng.chance(8) {
            rng.pick(&[1, -1, 1_009])
        } else {
            0
        };
        (
            shop,
            Op::CustomerPays(who, amount, off, some_method(rng), None),
        )
    }

    /// Between the other operations, somebody pays ahead or gets it back, or something happens
    /// that meets a customer who has money with a shop.
    fn generate_ahead(&self, rng: &mut Rng) -> Option<(usize, Op)> {
        let pairs = (0..SHOPS).flat_map(|s| (0..CUSTOMERS).map(move |c| (s, c)));
        let having: Vec<(usize, usize)> = pairs.filter(|&(s, c)| self.ahead[s][c] > 0).collect();
        let (mut shop, mut who) = (rng.below(SHOPS), rng.below(CUSTOMERS));
        let choice = rng.below(100);
        if !having.is_empty() && choice >= 7 && rng.chance(85) {
            (shop, who) = rng.pick(&having);
        }
        let has = self.ahead[shop][who];
        let off = if rng.chance(8) {
            rng.pick(&[1, -1, 1_009])
        } else {
            0
        };
        let op = match choice {
            0..7 => {
                let owed = self.owed(shop, who);
                let rest = rng.pick(&[97, 1_009, 7_919, 99_991, 99_991, 1_000_003]);
                let amount = match rng.below(100) {
                    0..84 => owed + rest,
                    84..90 => owed,
                    90..96 => owed / 2 + 1,
                    _ => 0,
                };
                // Saying no is like leaving it out.
                let keep = Some(rng.chance(94));
                let who = if rng.chance(2) { CUSTOMERS } else { who };
                Op::CustomerPays(who, amount, off, some_method(rng), keep)
            }
            7..10 => {
                let amount = rng.pick(&[has, has, has / 2 + 1, has / 3 + 1, has + 1, 0, -1]);
                let who = if rng.chance(2) { CUSTOMERS } else { who };
                Op::Payback(who, amount, off, some_method(rng))
            }
            10..13 => {
                // Often where some of it may have been given back.
                let back: Vec<&Payback> = self
                    .paybacks
                    .iter()
                    .filter(|b| self.from_before[b.shop][b.who] > 0)
                    .collect();
                if !back.is_empty() && rng.chance(40) {
                    let back = back[rng.index(back.len())];
                    (shop, who) = (back.shop, back.who);
                }
                let now = self.from_before[shop][who];
                let amount = rng.pick(&[
                    now + 97,
                    now + 7_919,
                    now + 99_991,
                    now / 2,
                    now / 2,
                    now,
                    0,
                    0,
                    -1,
                ]);
                Op::OldAhead(who, amount, off, rng.chance(6))
            }
            13..16 => {
                let with_rest: Vec<usize> = (0..self.receipts.len())
                    .filter(|&i| self.receipts[i].rest > 0 && !self.receipts[i].voided)
                    .collect();
                if with_rest.is_empty() {
                    return None;
                }
                let index = with_rest[rng.index(with_rest.len())];
                shop = self.receipts[index].shop;
                Op::VoidReceipt(index)
            }
            16..18 => {
                // Money that cleared debts of somebody who has other money by now.
                let fits = |r: &Receipt| {
                    let has = |&(i, _): &(usize, i64)| {
                        let sale = &self.sales[i];
                        sale.customer
                            .is_some_and(|who| self.ahead[sale.shop][who] > 0)
                    };
                    !r.voided && r.parts.iter().any(has)
                };
                let cleared: Vec<usize> = (0..self.receipts.len())
                    .filter(|&i| fits(&self.receipts[i]))
                    .collect();
                if cleared.is_empty() {
                    return None;
                }
                let index = cleared[rng.index(cleared.len())];
                shop = self.receipts[index].shop;
                Op::VoidReceipt(index)
            }
            18..23 if has > 0 => self.generate_sale(rng, shop, Some(who), None),
            23..25 if has > 0 => {
                let count = 1 + rng.below(3);
                let debts = (0..count).map(|i| {
                    let due = rng.pick(&[97, 1_009, 7_919, has / 2 + 1]);
                    let number = format!("B-{}", self.sales.len() + i);
                    (who, number, rng.pick(&OLD_DATES), due)
                });
                Op::OldDebts(debts.collect(), false)
            }
            25..27 if has > 0 => {
                let old: Vec<usize> = (0..self.sales.len())
                    .filter(|&i| {
                        let sale = &self.sales[i];
                        sale.old.is_some() && (sale.shop, sale.customer) == (shop, Some(who))
                    })
                    .collect();
                if old.is_empty() {
                    return None;
                }
                let index = old[rng.index(old.len())];
                let (now, total) = (self.sales[index].due(), self.sales[index].total);
                let due = now + rng.pick(&[97, 1_009, has, has + 1]);
                let saw = (now, rng.chance(60).then_some(total));
                Op::CorrectOld(index, Owing::due(due), saw, false)
            }
            27..30 => {
                let items = (0..1 + rng.below(2)).map(|_| Item {
                    product: rng.below(GOODS),
                    qty: rng.pick(&[1, 1, 3]),
                    price: Some(rng.pick(&PRICES)),
                    discount: None,
                    foc: false,
                    level: Some(1 + rng.below(3)),
                });
                let items = items.collect();
                Op::Offline(items, rng.chance(90).then_some(who))
            }
            30..32 => return self.generate_kept(rng, |sale| sale.ahead > 0),
            32..33 => {
                let fits = |sale: &Sale| self.takes_all[sale.shop] && sale.customer.is_some();
                return self.generate_kept(rng, fits);
            }
            33..35 => {
                // Often where debts to other shops are cleared first.
                let all: Vec<usize> = (0..SHOPS).filter(|&s| self.takes_all[s]).collect();
                if !all.is_empty() && rng.chance(60) {
                    shop = rng.pick(&all);
                }
                let line = (
                    rng.below(GOODS),
                    rng.pick(&[1, 1, 3]),
                    rng.pick(&PRICES),
                    rng.chance(15),
                );
                let (method, seeing) = (some_method(rng), some_seen(rng));
                Op::Loose(vec![line], Some(who), method, seeing, Some(true))
            }
            // Both are always refused.
            35..36 => return self.generate_kept(rng, |sale| sale.customer.is_none()),
            36..37 => {
                let (shop, mut op) = self.generate_kept(rng, |_| true)?;
                if let Op::Return(.., only, _) = &mut op {
                    *only = Some(true);
                }
                return Some((shop, op));
            }
            // A sale is mended that was not, or not only, paid in money.
            37..40 => {
                let (shop, mut op) =
                    self.generate_kept(rng, |sale| sale.customer.is_some() && sale.credited > 0)?;
                if let Op::Return(.., only, keep) = &mut op {
                    (*only, *keep) = (Some(true), None);
                }
                return Some((shop, op));
            }
            // The same with a correction, which the other answers then meet.
            40..42 => {
                let fits = |sale: &Sale| {
                    sale.old.is_none() && sale.customer.is_some() && sale.credited > 0
                };
                let cleared: Vec<usize> = (0..self.sales.len())
                    .filter(|&i| fits(&self.sales[i]))
                    .collect();
                if cleared.is_empty() {
                    return None;
                }
                let sale = cleared[rng.index(cleared.len())];
                return Some((self.sales[sale].shop, self.generate_ask(rng, sale)));
            }
            42..44 => {
                let old: Vec<usize> = (0..self.sales.len())
                    .filter(|&i| self.sales[i].old.is_some())
                    .collect();
                let paid = |&i: &usize| self.sales[i].credited > 0;
                let paid: Vec<usize> = old.iter().copied().filter(paid).collect();
                let from = if paid.is_empty() || rng.chance(25) {
                    old
                } else {
                    paid
                };
                if from.is_empty() {
                    return None;
                }
                let index = from[rng.index(from.len())];
                let sale = &self.sales[index];
                let given = sale.given();
                let total = rng.pick(&[
                    given,
                    given,
                    given + 97,
                    given + sale.ahead / 2,
                    sale.total,
                    sale.total + 1_009,
                    given - 1,
                    0,
                ]);
                let mut right = Owing::total(total);
                // Both or neither.
                match rng.below(20) {
                    0 => right.due = Some(sale.due()),
                    1 => right.total = None,
                    _ => {}
                }
                let saw = (sale.due() + off.abs(), rng.chance(60).then_some(sale.total));
                Op::CorrectOld(index, right, saw, rng.chance(4))
            }
            _ => return None,
        };
        Some((shop, op))
    }

    /// Goods of one of the sales that fit come back, and the rest stays with the shop.
    fn generate_kept(&self, rng: &mut Rng, fits: impl Fn(&Sale) -> bool) -> Option<(usize, Op)> {
        let open = |line: &Line| line.qty - line.returned;
        let lines: Vec<(usize, usize)> = (0..self.sales.len())
            .filter(|&i| fits(&self.sales[i]))
            .flat_map(|i| (0..self.sales[i].lines.len()).map(move |line| (i, line)))
            .filter(|&(i, line)| open(&self.sales[i].lines[line]) > 0)
            .collect();
        if lines.is_empty() {
            return None;
        }
        let (sale, index) = lines[rng.index(lines.len())];
        let left = open(&self.sales[sale].lines[index]);
        let qty = rng.pick(&[left, left, 1, left / 2 + 1]);
        let back = vec![(index, qty, rng.chance(15))];
        let (method, seeing) = (some_method(rng), some_seen(rng));
        let op = Op::Return(sale, back, method, seeing, None, Some(true));
        Some((self.sales[sale].shop, op))
    }

    /// One to three debts from before, sometimes under a number that was entered already.
    fn generate_old_debts(&self, rng: &mut Rng) -> Op {
        let entered: Vec<&Sale> = self.sales.iter().filter(|s| s.old.is_some()).collect();
        let debts = (0..1 + rng.below(3))
            .map(|i| {
                let number = if !entered.is_empty() && rng.chance(8) {
                    entered[rng.index(entered.len())].number["OLD ".len()..].into()
                } else {
                    format!("A-{}", self.sales.len() + i)
                };
                let number = if rng.chance(50) {
                    number.to_lowercase()
                } else {
                    number
                };
                let due = rng.pick(&[97, 1_009, 7_919, 99_991]);
                (rng.below(CUSTOMERS), number, rng.pick(&OLD_DATES), due)
            })
            .collect();
        Op::OldDebts(debts, rng.chance(8))
    }

    fn generate_correct_old(&self, rng: &mut Rng) -> Option<Op> {
        let old: Vec<usize> = (0..self.sales.len())
            .filter(|&i| self.sales[i].old.is_some())
            .collect();
        if old.is_empty() {
            return None;
        }
        let index = if rng.chance(3) {
            self.sales.len()
        } else {
            old[rng.index(old.len())]
        };
        let staff = rng.chance(8);
        // The same once more, as if the first had never been answered.
        if !self.typed.is_empty() && rng.chance(15) {
            let (index, due, saw) = self.typed[rng.index(self.typed.len())];
            return Some(Op::CorrectOld(index, due, saw, staff));
        }
        // What was owed in all, for some of them. Its own numbers, as in `some_only`.
        let in_all = Rng(rng.0 ^ 0x701A_1701_701A_1701).chance(30);
        let right = |due: i64, index: usize| match self.sales.get(index) {
            Some(sale) if in_all => Owing::total(sale.total - sale.due() + due),
            _ => Owing::due(due),
        };
        // From a screen that shows the same due although the debt was corrected and paid since.
        let alike = |&&(i, due, total): &&(usize, i64, i64)| {
            due == self.sales[i].due() && total != self.sales[i].total
        };
        let alike: Vec<_> = self.screens.iter().filter(alike).collect();
        if !alike.is_empty() && rng.chance(25) {
            let &(index, now, total) = alike[rng.index(alike.len())];
            let due = rng.pick(&[0, now, now + 1_009, 7_919]);
            let saw = (now, rng.chance(60).then_some(total));
            return Some(Op::CorrectOld(index, right(due, index), saw, staff));
        }
        let (now, total) = self.sales.get(index).map_or((0, 0), |s| (s.due(), s.total));
        let due = if rng.chance(2) {
            -1
        } else {
            rng.pick(&[0, now, now / 2 + 1, now + 1_009, 7_919])
        };
        let off = |rng: &mut Rng| {
            if rng.chance(6) {
                rng.pick(&[1, -1, 1_009])
            } else {
                0
            }
        };
        let saw_due = seen_sent(now, off(rng));
        let saw_total = rng.chance(55).then(|| seen_sent(total, off(rng)));
        Some(Op::CorrectOld(
            index,
            right(due, index),
            (saw_due, saw_total),
            staff,
        ))
    }

    /// One to three debts to suppliers from before, often to one that still has to give something,
    /// and sometimes under a number that was entered already or is none.
    fn generate_old_purchases(&self, rng: &mut Rng, mut shop: usize) -> (usize, Op) {
        let numbers = |old: Vec<&String>| -> Vec<String> {
            old.iter().map(|n| n["OLD ".len()..].to_owned()).collect()
        };
        let ours = self.purchases.iter().filter(|p| p.old.is_some());
        let ours = numbers(ours.map(|p| &p.number).collect());
        let theirs = self.sales.iter().filter(|s| s.old.is_some());
        let theirs = numbers(theirs.map(|s| &s.number).collect());
        let open: Vec<(usize, usize)> = self
            .backs
            .iter()
            .filter(|b| b.open() > 0)
            .map(|b| (b.shop, b.supplier))
            .collect();
        let mut to = None;
        if !open.is_empty() && rng.chance(60) {
            let (at, supplier) = rng.pick(&open);
            (shop, to) = (at, Some(supplier));
        }
        let mut debts: Vec<(usize, String, &'static str, i64)> = Vec::new();
        for i in 0..1 + rng.below(3) {
            let number = match rng.below(100) {
                0..5 if !ours.is_empty() => ours[rng.index(ours.len())].clone(),
                5..8 if i > 0 => debts[0].1.clone(),
                8..12 => rng
                    .pick(&["", "12345678901234567890123456789012345678901"])
                    .into(),
                12..27 if !theirs.is_empty() => theirs[rng.index(theirs.len())].clone(),
                _ => format!("B-{}", self.purchases.len() + i),
            };
            let number = if rng.chance(50) {
                number.to_lowercase()
            } else {
                number
            };
            let due = if rng.chance(2) {
                0
            } else {
                rng.pick(&[97, 1_009, 7_919, 99_991])
            };
            let supplier = to
                .filter(|_| rng.chance(80))
                .unwrap_or_else(|| rng.below(SUPPLIERS));
            debts.push((supplier, number, rng.pick(&OLD_DATES), due));
        }
        (shop, Op::OldPurchases(debts, rng.chance(8)))
    }

    /// Something about one debt to a supplier from before: mostly a correction or a payment, else
    /// what cannot be done with it.
    fn generate_with_old_purchase(&self, rng: &mut Rng, shop: usize) -> Option<(usize, Op)> {
        let old: Vec<usize> = (0..self.purchases.len())
            .filter(|&i| self.purchases[i].old.is_some())
            .collect();
        if old.is_empty() {
            return None;
        }
        // Often where a return waits, as a debt that is raised takes it.
        let waited = |i: usize| {
            let p = &self.purchases[i];
            let mut backs = self.backs.iter();
            backs.any(|b| (b.shop, b.supplier) == (p.shop, p.supplier) && b.open() > 0)
        };
        let waiting: Vec<usize> = old.iter().copied().filter(|&i| waited(i)).collect();
        let index = if !waiting.is_empty() && rng.chance(40) {
            rng.pick(&waiting)
        } else {
            rng.pick(&old)
        };
        let purchase = &self.purchases[index];
        let (at, now) = (purchase.shop, purchase.due());
        Some(match rng.below(100) {
            0..50 => {
                // One that is not there, or that is no debt from before.
                let index = match rng.below(100) {
                    0..3 => self.purchases.len(),
                    3..6 => rng.index(self.purchases.len()),
                    _ => index,
                };
                let staff = rng.chance(8);
                let typed = &self.typed_purchases;
                if !typed.is_empty() && rng.chance(15) {
                    let (index, goods, saw) = typed[rng.index(typed.len())];
                    return Some((shop, Op::CorrectOldPurchase(index, goods, saw, staff)));
                }
                let found = self.purchases.get(index);
                let [now, paid, credited, due] =
                    found.map_or([0; 4], |p| [p.goods, p.paid(), p.credited, p.due()]);
                let other = if rng.chance(20) { -1 } else { now + 97 };
                let goods = rng.pick(&[
                    0,
                    0,
                    now,
                    now / 2 + 1,
                    now + 1_009,
                    7_919,
                    paid,
                    (paid - 1).max(0),
                    paid + credited,
                    paid + credited / 2,
                    other,
                ]);
                // Now and then what is left of it, or what it was before.
                let before = found.and_then(|p| p.old.as_ref());
                let before = before.map_or(now, |old| rng.pick(&old.changes).0);
                let saw = match rng.below(100) {
                    0..4 => due,
                    4..8 => before,
                    8..12 => seen_sent(now, rng.pick(&[1, -1, 1_009])),
                    _ => now,
                };
                (shop, Op::CorrectOldPurchase(index, goods, saw, staff))
            }
            50..58 if self.backs.iter().any(|b| b.credits.contains_key(&index)) => {
                let on = |&b: &usize| self.backs[b].credits.contains_key(&index);
                let backs: Vec<usize> = (0..self.backs.len()).filter(on).collect();
                (at, Op::VoidBack(rng.pick(&backs)))
            }
            50..70 => {
                let amount = rng.pick(&[now, now / 3 + 1, now / 7 + 1, now + 1]);
                (at, Op::Pay(index, amount, some_method(rng)))
            }
            70..80 if !purchase.payments.is_empty() => {
                let payment = rng.index(purchase.payments.len());
                (at, Op::VoidPayment(index, payment))
            }
            80..87 => (at, Op::VoidPurchase(index)),
            87..94 => {
                let reason = Some("wrong");
                (at, Op::Replace(index, reason, self.generate_purchase(rng)))
            }
            _ => {
                let line = |bare| BackSent {
                    line: 0,
                    product: 2,
                    qty: 1,
                    sale_unit: false,
                    price: Some(97),
                    bare,
                };
                let sent = Returning {
                    purchase: Some(index),
                    supplier: None,
                    lines: vec![line(rng.chance(30))],
                    received: None,
                    method: None,
                };
                (at, Op::SendBack(sent))
            }
        })
    }

    /// A correction of several products, mostly of stock that differs from line to line.
    fn generate_adjust_many(&self, rng: &mut Rng, shop: usize) -> Op {
        let many = match rng.below(200) {
            0..3 => 0,
            3 => 501,
            _ => 1 + rng.below(6),
        };
        let unpriced = (0..GOODS).find(|&p| self.newest_cost(p, 1).is_none());
        let mut lines: Vec<Correction> = Vec::new();
        let mut named = BTreeSet::new();
        for _ in 0..many {
            let mut code = match unpriced {
                Some(code) if rng.chance(15) => code,
                _ => rng.below(GOODS),
            };
            // Mostly stock that no line has named yet.
            if named.contains(&self.stock_of(code).0) && many <= 6 && !rng.chance(8) {
                let mut others = (1..GOODS).map(|k| (code + k) % GOODS);
                let Some(other) = others.find(|&p| !named.contains(&self.stock_of(p).0)) else {
                    break;
                };
                code = other;
            }
            named.insert(self.stock_of(code).0);
            let held = self.on_hand(shop, code);
            let change = if rng.chance(2) {
                0
            } else if rng.chance(if held > 0 { 50 } else { 92 }) {
                rng.pick(&[1, 3, 7, 11])
            } else if rng.chance(10) {
                -(held.max(0) + 1)
            } else {
                -rng.pick(&[1, 3.min(held.max(1)), held.max(1)])
            };
            let unit = if rng.chance(if change > 0 { 40 } else { 60 }) {
                None
            } else if rng.chance(10) {
                Some(0)
            } else {
                Some(rng.pick(&PRICES))
            };
            let off = if rng.chance(5) {
                rng.pick(&[1, -1, 7])
            } else {
                0
            };
            lines.push(Correction {
                code,
                change,
                unit,
                off,
            });
        }
        Op::AdjustMany(lines, rng.chance(60))
    }

    /// One to three lines, mostly of what the shop has. `first` is what the first line names and
    /// how many, where that is given.
    fn generate_sale(
        &self,
        rng: &mut Rng,
        shop: usize,
        who: Option<usize>,
        first: Option<(usize, i64)>,
    ) -> Op {
        let named = who == Some(0);
        let sale_level = rng.chance(15).then(|| 1 + rng.below(3));
        let whole = rng.chance(50);
        let mut items: Vec<Item> = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let mut product = self.some_code(rng, items.first().map(|i| i.product));
            // Mostly something the shop has.
            if self.on_hand(shop, product) <= 0 && !rng.chance(self.short_percent) {
                let mut others = (1..GOODS).map(|k| (product + k) % GOODS);
                let stocked = others.find(|&p| self.on_hand(shop, p) > 0);
                product = stocked.unwrap_or(product);
            }
            if let Some((forced, _)) = first.filter(|_| items.is_empty()) {
                product = forced;
            }
            let held = self.on_hand(shop, product);
            let qty = if let Some((_, qty)) = first.filter(|_| items.is_empty()) {
                qty
            } else if rng.chance(self.short_percent) {
                held.max(0) + rng.pick(&[1, 11])
            } else {
                let qtys: &[i64] = if whole { &[3, 7, 11] } else { &[1, 3, 7, 11] };
                qtys[rng.below(qtys.len())].min(held.max(1))
            };
            let level = rng.chance(8).then(|| 1 + rng.below(3));
            let chosen = self.level_of(shop, product, level, sale_level, named).0;
            let list = self.list_price(product, chosen);
            let item = self.generate_item(rng, product, qty, list, level);
            items.push(if whole { item.in_kyat(list) } else { item });
        }
        let subtotal = self.amounts(shop, &items, sale_level, named).1;
        let voucher = Self::generate_voucher_discount(rng, subtotal);
        let voucher = Self::voucher_in_kyat(rng, whole, voucher, subtotal);
        let total = (subtotal - voucher.unwrap_or(0)).max(0);
        let part = total * (1 + rng.below(6) as i64) / 7;
        let paid = rng.pick(&[total, total, 0, part, part, total + 1]);
        let parts = Self::generate_parts(rng, paid);
        Op::Sale(items, sale_level, voucher, paid, who, parts)
    }

    /// Up to two lines of the sale that is corrected, sometimes more of one than there is.
    fn generate_less(&self, rng: &mut Rng, sale: usize) -> Vec<(usize, i64, i64)> {
        let sold = &self.sales[sale].lines;
        let mut less: Vec<(usize, i64, i64)> = Vec::new();
        for _ in 0..1 + rng.below(2) {
            let index = rng.below(sold.len());
            let open = sold[index].qty - sold[index].returned;
            let qty = match open {
                0 => 1,
                _ if rng.chance(5) => open + 1,
                _ if rng.chance(40) => open,
                _ => 1 + rng.below(open as usize) as i64,
            };
            let off = if rng.chance(4) { 1 } else { 0 };
            // Whether one line can be named twice is not said.
            if less.iter().all(|l| l.0 != index) && (open > 0 || rng.chance(15)) {
                less.push((index, qty, off));
            }
        }
        // The order in which the goods of one correction come back is not said.
        less.sort_unstable();
        less
    }

    fn generate_ask(&self, rng: &mut Rng, sale: usize) -> Op {
        let record = &self.sales[sale];
        let shape = rng.below(100);
        let less = if shape < 78 {
            self.generate_less(rng, sale)
        } else {
            Vec::new()
        };
        let more = (38..97).contains(&shape).then(|| {
            // Often the same goods again, such as at another price, and sometimes all that the
            // shop then holds.
            let again = less.first().filter(|_| rng.chance(45)).map(|l| {
                let line = &record.lines[l.0];
                let held = self.on_hand(record.shop, line.product).max(0);
                let all = self.strict[record.shop] && rng.chance(60);
                (line.product, if all { held + l.1 } else { l.1 })
            });
            let who = if rng.chance(75) {
                record.customer
            } else {
                rng.pick(&[Some(0), Some(1), None])
            };
            let made = self.generate_sale(rng, record.shop, who, again);
            let Op::Sale(items, level, voucher, paid, customer, parts) = made else {
                unreachable!()
            };
            Selling {
                items,
                level,
                voucher,
                paid,
                customer,
                parts,
            }
        });
        let reasons = [
            "changed_mind",
            "not_found",
            "not_found",
            "typed_wrong",
            "other",
        ];
        let reason = rng.pick(&reasons);
        let noted = rng.chance(if reason == "other" { 85 } else { 30 });
        Op::Ask(Asking {
            sale,
            by: rng.pick(&[Sender::Owner, ASKER, ASKER, FIXER]),
            reason,
            note: noted.then_some("Shelf A"),
            less,
            method: some_method(rng),
            more,
        })
    }

    fn generate_answer(&self, rng: &mut Rng, index: usize) -> Op {
        let by = rng.pick(&[Sender::Owner, FIXER]);
        match rng.below(100) {
            0..70 => {
                let off = if rng.chance(12) {
                    rng.pick(&[1, -1, 1_009])
                } else {
                    0
                };
                Op::Approve(index, off, by)
            }
            70..84 => Op::Refuse(index, rng.chance(85).then_some("Not so"), by),
            _ => Op::Withdraw(index),
        }
    }

    /// Between the other operations, somebody asks for a correction of a sale or answers one, or
    /// goods or money of such a sale move meanwhile.
    fn generate_change(&self, rng: &mut Rng) -> Option<(usize, Op)> {
        let open: Vec<usize> = (0..self.wishes.len())
            .filter(|&i| self.wishes[i].status == "open")
            .collect();
        match rng.below(100) {
            0..12 => {
                // Debts from before have no goods to correct.
                let with_lines: Vec<usize> = (0..self.sales.len())
                    .filter(|&i| self.sales[i].old.is_none())
                    .collect();
                if with_lines.is_empty() {
                    return None;
                }
                let sale = if !open.is_empty() && rng.chance(8) {
                    self.wishes[rng.pick(&open)].asked.sale
                } else {
                    with_lines[rng.index(with_lines.len())]
                };
                Some((self.sales[sale].shop, self.generate_ask(rng, sale)))
            }
            12..23 if !open.is_empty() => {
                let index = open[rng.index(open.len())];
                let op = self.generate_answer(rng, index);
                // Who answers can be signed in to any shop.
                let shop = match op {
                    Op::Withdraw(_) => self.sales[self.wishes[index].asked.sale].shop,
                    _ => rng.below(SHOPS),
                };
                Some((shop, op))
            }
            23..24 if !self.wishes.is_empty() => {
                let index = rng.index(self.wishes.len());
                let shop = self.sales[self.wishes[index].asked.sale].shop;
                Some((shop, self.generate_answer(rng, index)))
            }
            24..27 if !open.is_empty() => {
                let sale = self.wishes[open[rng.index(open.len())]].asked.sale;
                let sold = &self.sales[sale].lines;
                let left: Vec<usize> = (0..sold.len())
                    .filter(|&i| sold[i].returned < sold[i].qty)
                    .collect();
                if left.is_empty() {
                    return None;
                }
                let lines = vec![(rng.pick(&left), 1, rng.chance(20))];
                let only = rng.pick(&[None, Some(true)]);
                let back = Op::Return(sale, lines, some_method(rng), None, only, None);
                Some((self.sales[sale].shop, back))
            }
            27..29 if !open.is_empty() => {
                let sale = self.wishes[open[rng.index(open.len())]].asked.sale;
                let due = self.sales[sale].due();
                let amount = rng.pick(&[due, due / 2 + 1]);
                let paid = Op::Receipt(sale, amount, some_method(rng));
                (due > 0).then_some((self.sales[sale].shop, paid))
            }
            29..31 if !open.is_empty() => {
                // A price of the list that somebody asked with.
                let wish = &self.wishes[open[rng.index(open.len())]];
                let more = wish.asked.more.as_ref()?;
                let mut priced = more.items.iter().zip(&wish.prices);
                let (item, priced) = priced.find(|(item, _)| item.price.is_none())?;
                let price = Some(rng.pick(&PRICES));
                let shop = self.sales[wish.asked.sale].shop;
                Some((shop, Op::Prices(item.product, vec![(priced.level, price)])))
            }
            _ => None,
        }
    }

    /// What happens around goods that are sold before anybody enters them: they are sold, come
    /// back, are bought at last and linked, and what others of their group cost and sell for
    /// changes meanwhile.
    fn generate_unentered(&self, rng: &mut Rng) -> Option<(usize, Op)> {
        let shop = rng.pick(&[0, 1, 1, 2]);
        let late = |rng: &mut Rng| LATE.start + rng.below(LATE.len());
        let found = match rng.below(100) {
            0..3 => {
                let code = rng.below(UNITS.len());
                let price = rng.chance(75).then(|| rng.pick(&PRICES));
                Op::Prices(code, vec![(1, price)])
            }
            27..33 => {
                // Mostly one without a cost, so that there are often enough of them.
                let open = PEERS.filter(|&p| self.latest_certain(p).is_none());
                let open: Vec<usize> = open.collect();
                let peer = if open.is_empty() || rng.chance(20) {
                    PEERS.start + rng.below(PEERS.len())
                } else {
                    rng.pick(&open)
                };
                // Mostly for less than it sells for.
                let any = rng.pick(&PRICES);
                let price = rng.pick(&[97, 101, 1_009, any]);
                let qty = rng.pick(&[1, 3, 7]);
                // Nobody can void what was entered by hand.
                if rng.chance(50) {
                    Op::Adjust(peer, qty, price, rng.chance(50))
                } else {
                    bought(peer, qty, price)
                }
            }
            3..13 => {
                let who = rng.below(CUSTOMERS);
                let level = rng.chance(20).then_some(2);
                let mut items = Vec::new();
                for _ in 0..1 + rng.below(3) {
                    let product = late(rng);
                    let more = rng.pick(&[1, 3, 11]);
                    let held = self.on_hand(shop, product).max(0);
                    let chosen = self.level_of(shop, product, None, level, who == 0).0;
                    let list = self.list_price(product, chosen);
                    items.push(self.generate_item(rng, product, held + more, list, None));
                }
                let subtotal = self.amounts(shop, &items, level, who == 0).1;
                let voucher = Self::generate_voucher_discount(rng, subtotal);
                Op::Sale(items, level, voucher, 0, Some(who), Vec::new())
            }
            13..17 => {
                let mut open = Vec::new();
                for (i, sale) in self.sales.iter().enumerate() {
                    let lines = sale.lines.iter().enumerate();
                    let lines = lines.filter(|(_, l)| l.presumed.is_some() && l.returned < l.qty);
                    open.extend(lines.map(|(j, l)| (i, j, l.qty - l.returned)));
                }
                if open.is_empty() {
                    return None;
                }
                let (sale, line, left) = open[rng.index(open.len())];
                let qty = 1 + rng.below(left as usize) as i64;
                let lines = vec![(line, qty, rng.chance(35))];
                let back = Op::Return(sale, lines, None, None, None, None);
                return Some((self.sales[sale].shop, back));
            }
            17..19 => {
                let mut waiting = (0..self.broken.len()).filter(|&i| {
                    let entry = &self.broken[i];
                    entry.left > 0
                        && matches!(entry.from, Origin::Sale(sale, line, _)
                            if self.sales[sale].lines[line].presumed.is_some())
                });
                let entry = waiting.next_back()?;
                Op::Check(entry, 1, Outcomes::Good)
            }
            19..21 => bought(late(rng), rng.pick(&[1, 3, 11]), rng.pick(&PRICES)),
            21..24 => {
                let fits =
                    |p: &Purchase| !p.voided && p.added.iter().any(|a| a.0 >= GOODS) && !p.frozen;
                let open: Vec<usize> = (0..self.purchases.len())
                    .filter(|&i| fits(&self.purchases[i]))
                    .collect();
                if open.is_empty() {
                    return None;
                }
                Op::VoidPurchase(open[rng.index(open.len())])
            }
            24..26 => {
                let code = late(rng);
                let to = (late(rng), rng.pick(&PACKS));
                Op::Link(code, self.links[code].is_none().then_some(to))
            }
            33..37 => {
                // Goods that are worth what somebody took them to cost change places.
                let held = (0..UNITS.len()).find_map(|p| {
                    let of = |s: &usize| self.stock[*s][p].total();
                    let shop = (0..SHOPS).find(|s| {
                        let (qty, value) = of(s);
                        qty > 0 && self.teaches_nothing(p, value)
                    })?;
                    Some((shop, p))
                });
                let (shop, code) = held?;
                let qty = 1 + rng.below(self.on_hand(shop, code).min(3) as usize) as i64;
                let op = match rng.below(3) {
                    0 => Op::Transfer((shop + 1) % SHOPS, vec![(code, qty, None)]),
                    1 => without_purchase(code, qty),
                    _ => {
                        let to = (late(rng), rng.pick(&PACKS));
                        Op::Link(code, Some(to))
                    }
                };
                return Some((shop, op));
            }
            37 => {
                let fits =
                    |b: &Back| !b.voided && b.lines.iter().any(|l| l.stock >= GOODS) && !b.frozen;
                Op::VoidBack(self.backs.iter().rposition(fits)?)
            }
            26 | 38 => {
                let line = (late(rng), rng.pick(&[1, 3]), rng.pick(&PRICES), false);
                Op::Loose(vec![line], Some(0), None, None, None)
            }
            _ => return None,
        };
        Some((shop, found))
    }

    fn generate(&self, rng: &mut Rng) -> (usize, Op) {
        let mut shop = rng.below(SHOPS);
        if let Some(found) = self.generate_drawer(rng, shop) {
            return found;
        }
        let product = rng.below(GOODS);
        if !self.sales.is_empty() && rng.chance(7) {
            return self.generate_customer_payment(rng, shop);
        }
        if rng.chance(2) {
            return (shop, self.generate_old_debts(rng));
        }
        if rng.chance(3)
            && let Some(op) = self.generate_correct_old(rng)
        {
            return (shop, op);
        }
        if rng.chance(2) {
            return self.generate_old_purchases(rng, shop);
        }
        if rng.chance(6)
            && let Some(found) = self.generate_with_old_purchase(rng, shop)
        {
            return found;
        }
        if let Some(found) = self.generate_supplier(rng, shop) {
            return found;
        }
        if rng.chance(5) {
            return (shop, self.generate_link(rng));
        }
        if rng.chance(3) {
            return (shop, self.generate_prices(rng));
        }
        if !self.transfers.is_empty() && rng.chance(5) {
            return self.generate_correct(rng);
        }
        if rng.chance(2) {
            let strict = rng.chance(if shop == 2 { 70 } else { 30 });
            return (shop, Op::Switch(strict, rng.chance(40), rng.chance(60)));
        }
        if rng.chance(2) {
            return (
                shop,
                Op::CustomerPrice(rng.pick(&[None, Some(1), Some(2), Some(2), Some(3)])),
            );
        }
        if !self.broken.is_empty() && rng.chance(6) {
            let waiting: Vec<usize> = (0..self.broken.len())
                .filter(|&i| self.broken[i].left > 0)
                .collect();
            let entry = if !waiting.is_empty() && rng.chance(90) {
                waiting[rng.index(waiting.len())]
            } else {
                rng.index(self.broken.len())
            };
            let left = self.broken[entry].left;
            let qty = if left == 0 || rng.chance(8) {
                left + 1
            } else {
                1 + rng.below(left as usize) as i64
            };
            let outcomes = [Outcomes::Good, Outcomes::Damaged, Outcomes::Missing];
            let outcome = rng.pick(&[outcomes[0], outcomes[0], outcomes[1], outcomes[2]]);
            return (shop, Op::Check(entry, qty, outcome));
        }
        if !self.purchases.is_empty() && rng.chance(4) {
            let owing: Vec<usize> = (0..self.purchases.len())
                .filter(|&i| !self.purchases[i].voided && self.purchases[i].due() > 0)
                .collect();
            let index = if !owing.is_empty() && rng.chance(85) {
                owing[rng.index(owing.len())]
            } else {
                rng.index(self.purchases.len())
            };
            let purchase = &self.purchases[index];
            let due = purchase.due();
            let amount = rng.pick(&[due, due / 3 + 1, due / 7 + 1, due + 1, 0]);
            return (purchase.shop, Op::Pay(index, amount, some_method(rng)));
        }
        if rng.chance(3) {
            let paid: Vec<usize> = (0..self.purchases.len())
                .filter(|&i| !self.purchases[i].payments.is_empty())
                .collect();
            if !paid.is_empty() {
                let index = paid[rng.index(paid.len())];
                let purchase = &self.purchases[index];
                let payment = rng.index(purchase.payments.len());
                return (purchase.shop, Op::VoidPayment(index, payment));
            }
        }
        if !self.purchases.is_empty() && rng.chance(4) {
            return self.generate_replace(rng);
        }
        if rng.chance(5) {
            return (shop, self.generate_adjust_many(rng, shop));
        }
        let choice = rng.below(100);
        let op = match choice {
            0..24 => {
                let who = match rng.below(100) {
                    0..55 => Some(0),
                    55..85 => Some(1),
                    _ => None,
                };
                self.generate_sale(rng, shop, who, None)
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
                if rng.chance(30) {
                    shop = (shop + 1 + rng.below(SHOPS - 1)) % SHOPS;
                }
                let due = self.sales[sale].due();
                let amount = rng.pick(&[due, due / 3, due / 7 + 1, due + 1, 0]);
                Op::Receipt(sale, amount, some_method(rng))
            }
            30..38 if self.sales.iter().any(|s| s.old.is_none()) => {
                // Debts from before have no lines to bring back.
                let with_lines: Vec<usize> = (0..self.sales.len())
                    .filter(|&i| self.sales[i].old.is_none())
                    .collect();
                let sale = with_lines[rng.index(with_lines.len())];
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
                        (index, qty, rng.chance(20))
                    })
                    .collect();
                let (method, seeing) = (some_method(rng), some_seen(rng));
                let only = some_only(rng);
                let keep = some_keep(rng, only == Some(true));
                Op::Return(sale, lines, method, seeing, only, keep)
            }
            38..45 => {
                let mut lines: Vec<(usize, i64, i64, bool)> = Vec::new();
                for _ in 0..1 + rng.below(3) {
                    let product = match lines.first() {
                        Some(first) if rng.chance(50) => first.0,
                        _ => rng.below(GOODS),
                    };
                    lines.push((
                        product,
                        rng.pick(&[1, 3, 7, 11]),
                        rng.pick(&PRICES),
                        rng.chance(15),
                    ));
                }
                let who = match rng.below(100) {
                    0..45 => Some(0),
                    45..75 => Some(1),
                    _ => None,
                };
                let (method, seeing) = (some_method(rng), some_seen(rng));
                Op::Loose(lines, who, method, seeing, some_keep(rng, false))
            }
            45..58 => Op::Purchase(self.generate_purchase(rng)),
            58..69 if !self.purchases.is_empty() => {
                let all = self.purchases.len();
                // Mostly one that can be voided, of any age, so its goods have often moved on.
                let open: Vec<usize> = (0..all)
                    .filter(|&i| {
                        let p = &self.purchases[i];
                        !p.voided && p.old.is_none() && self.can_void(i)
                    })
                    .collect();
                let frozen: Vec<usize> = (0..all)
                    .filter(|&i| !self.purchases[i].voided && self.purchases[i].frozen)
                    .collect();
                Op::VoidPurchase(if rng.chance(4) {
                    all
                } else if !frozen.is_empty() && rng.chance(20) {
                    rng.pick(&frozen)
                } else if !open.is_empty() && rng.chance(70) {
                    rng.pick(&open)
                } else {
                    rng.index(all)
                })
            }
            69..72 => Op::Expense(rng.pick(&[0, 97, 1_009, 7_919]), some_method(rng)),
            72..74 if !self.expenses.is_empty() => Op::VoidExpense(rng.index(self.expenses.len())),
            74..82 => self.generate_send(rng, shop),
            82..90 if !self.transfers.is_empty() => {
                let (to, op) = self.generate_count(rng);
                shop = to;
                op
            }
            90..94 if !self.transfers.is_empty() => self.generate_settle(rng),
            _ => {
                let held = self.on_hand(shop, product);
                let change = if rng.chance(55) {
                    rng.pick(&[3, 7, 11])
                } else {
                    -rng.pick(&[1, 3, 7, held.max(1), held.max(0) + 1])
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
    method: &'static str,
    shop: usize,
    path: String,
    key: String,
    body: Value,
    sender: Sender,
}

/// A request with one value from an old screen.
struct Outdated {
    call: Call,
    code: &'static str,
    detail: Value,
    /// The line that is old, in a return.
    line: usize,
}

struct Server {
    app: Router,
    db: Database,
    /// One owner session per shop.
    tokens: Vec<String>,
    shops: Vec<i64>,
    products: Vec<i64>,
    customers: [i64; CUSTOMERS],
    suppliers: Vec<i64>,
    /// One staff session per shop.
    staff: Vec<String>,
    /// For each of `HELPERS`, a session per shop.
    helpers: Vec<Vec<String>>,
    /// The same for each of `CHANGERS`.
    changers: Vec<Vec<String>>,
    /// For each shop, the owner's pass for sales made without the server.
    passes: Vec<String>,
    /// Ids of the payment methods, in the order of `METHODS`.
    methods: Vec<i64>,
    today: String,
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
        let token = match call.sender {
            Sender::Owner => &self.tokens[call.shop],
            Sender::Staff => &self.staff[call.shop],
            Sender::Helper(h) => &self.helpers[h][call.shop],
            Sender::Changer(c) => &self.changers[c][call.shop],
            Sender::Pass => &self.passes[call.shop],
        };
        self.send(call.method, &call.path, token, Some(call)).await
    }

    /// The version of the shop or customer that this changes, as it is now.
    async fn version(&self, path: &str) -> i64 {
        let (list, id) = match path.strip_prefix("/shops/") {
            Some(id) => (self.get(0, "/shops").await, id),
            None => {
                let id = path.strip_prefix("/parties/customers/").expect(path);
                (self.get(0, "/parties/customers?q=Someone").await, id)
            }
        };
        let id: i64 = id.parse().unwrap();
        let found = list.as_array().unwrap().iter().find(|r| r["id"] == id);
        found.and_then(|r| r["version"].as_i64()).expect("version")
    }

    /// Sometimes a sale is of an order, or a purchase is of goods that came in: a new one, or
    /// one from before, which may be joined already. Returns which, and says so in the call.
    async fn at_the_door(
        &self,
        model: &mut Model,
        shop: usize,
        op: &Op,
        call: &mut Call,
        rng: &mut Rng,
    ) -> Option<usize> {
        let (party, sale) = match op {
            // The second customer's sales are never of an order.
            Op::Sale(_, _, _, _, Some(1), _) => return None,
            Op::Sale(_, _, _, _, who, _) => (usize::from(who.is_some()), true),
            Op::Purchase(buying) | Op::Replace(_, _, buying) => (buying.supplier, false),
            _ => return None,
        };
        if !rng.chance(if sale { 35 } else { 25 }) {
            return None;
        }
        // Both are refused for another customer or supplier, so only fitting ones are named.
        // An order without a customer can become anyone's sale.
        let old: Vec<usize> = if sale {
            (0..model.orders.len())
                .filter(|&i| {
                    let order = &model.orders[i];
                    order.shop == shop && (!order.customer || party == 1)
                })
                .collect()
        } else {
            (0..model.arrivals.len())
                .filter(|&i| model.arrivals[i].shop == shop && model.arrivals[i].party == party)
                .collect()
        };
        // Often one that was sold before, as the rest of an order comes later.
        let going: Vec<usize> = old
            .iter()
            .copied()
            .filter(|&i| sale && !model.orders[i].sales.is_empty())
            .collect();
        let found = if !going.is_empty() && rng.chance(30) {
            going[rng.index(going.len())]
        } else if !old.is_empty() && rng.chance(40) {
            old[rng.index(old.len())]
        } else if let Op::Sale(items, ..) = op {
            let lines = if rng.chance(80) {
                model.some_order_lines(rng, items)
            } else {
                Vec::new()
            };
            let key = format!("{}-door", call.key);
            self.new_order(model, shop, party == 1, lines, key).await
        } else {
            let new = Call {
                method: "POST",
                shop,
                path: "/arrivals".into(),
                key: format!("{}-door", call.key),
                body: json!({ "supplier_id": self.suppliers[party] }),
                sender: Sender::Owner,
            };
            let (status, value) = self.post(&new).await;
            assert_eq!(status, 200, "POST /arrivals: {value}");
            model.arrivals.push(Paper {
                id: value["id"].as_i64().unwrap(),
                shop,
                party,
                voucher: None,
            });
            model.arrivals.len() - 1
        };
        if sale {
            call.body["order_id"] = model.orders[found].id.into();
            // Mostly the number of sales as it is, sometimes as an old screen had it.
            let now = model.orders[found].sales.len();
            let seen = match now {
                0 => 0,
                _ if rng.chance(65) => now,
                _ => rng.pick(&[0, now - 1, now + 1]),
            };
            if seen > 0 || rng.chance(20) {
                call.body["seen_sales"] = seen.into();
            }
        } else {
            call.body["arrival_id"] = model.arrivals[found].id.into();
        }
        Some(found)
    }

    /// Lines for an order, often of what is about to be sold: all of it, more, less, or the
    /// same goods in another code.
    async fn new_order(
        &self,
        model: &mut Model,
        shop: usize,
        customer: bool,
        lines: Vec<OrderLine>,
        key: String,
    ) -> usize {
        let mut body = if customer {
            json!({ "customer_id": self.customers[0], "note": "n" })
        } else {
            json!({ "destination": "Far", "note": "n" })
        };
        if !lines.is_empty() {
            body["lines"] = lines
                .iter()
                .map(|l| json!({ "product_id": self.products[l.product], "qty": l.qty }))
                .collect();
        }
        let new = Call {
            method: "POST",
            shop,
            path: "/orders".into(),
            key,
            body,
            sender: Sender::Owner,
        };
        let (status, value) = self.post(&new).await;
        assert_eq!(status, 200, "POST /orders: {value}");
        model.orders.push(Order {
            id: value["id"].as_i64().unwrap(),
            shop,
            customer,
            lines,
            sales: Vec::new(),
            settled: false,
            cancelled: false,
        });
        model.orders.len() - 1
    }

    /// The sales of an order as they are listed.
    fn sales_of(model: &Model, order: &Order) -> Value {
        order
            .sales
            .iter()
            .map(|&v| {
                let sale = &model.sales[v];
                json!({ "id": sale.id, "number": sale.number, "date": model.today })
            })
            .collect()
    }

    /// Every order is joined to the sales the model says, and every arrival to the purchase.
    async fn check_door(&self, model: &Model) {
        for shop in 0..SHOPS {
            let shown = self.get(shop, "/orders").await;
            for order in model.orders.iter().filter(|o| o.shop == shop) {
                let rows = shown.as_array().unwrap();
                let row = rows.iter().find(|r| r["id"] == order.id).expect("/orders");
                assert_eq!(row["sales"], Self::sales_of(model, order), "{row}");
                assert_eq!(row["settled"], order.settled, "{row}");
            }
            let shown = self.get(shop, "/arrivals").await;
            for paper in model.arrivals.iter().filter(|p| p.shop == shop) {
                let rows = shown.as_array().unwrap();
                let row = rows.iter().find(|r| r["id"] == paper.id);
                let row = row.expect("/arrivals");
                let voucher = paper.voucher.map(|v| model.purchases[v].id);
                assert_eq!(row["purchase_id"], json!(voucher), "/arrivals {row}");
            }
        }
    }

    /// One order, with what of each line was sent.
    async fn check_order(&self, model: &Model, index: usize, seen: &mut Seen) {
        let order = &model.orders[index];
        let shown = self.get(order.shop, &format!("/orders/{}", order.id)).await;
        assert_eq!(shown["sales"], Self::sales_of(model, order), "{shown}");
        assert_eq!(shown["settled"], order.settled, "{shown}");
        let lines: Vec<Value> = order
            .lines
            .iter()
            .zip(model.sent(order))
            .map(|(line, sent)| {
                let ordered = line.qty * line.units;
                let whole = sent % line.units == 0;
                if !whole {
                    seen.insert(("part of a pack sent", true));
                }
                if !order.sales.is_empty() && sent == ordered {
                    seen.insert(("order line wholly sent", true));
                }
                if sent > 0 && sent < ordered {
                    seen.insert(("order line partly sent", true));
                }
                json!({
                    "product_id": self.products[line.product],
                    "code": format!("P{}", line.product),
                    "name": "Item",
                    "qty": line.qty,
                    "unit": "pcs",
                    "units": line.units,
                    "sent_pieces": sent,
                    "missing_pieces": ordered - sent,
                    "sent_qty": whole.then(|| sent / line.units),
                    "missing_qty": whole.then(|| (ordered - sent) / line.units),
                })
            })
            .collect();
        if order.lines.len() > 1 && !order.sales.is_empty() {
            seen.insert(("order of several lines sold", true));
        }
        // An order without lines may leave the field empty.
        assert_eq!(shown["lines"], json!(lines), "{shown}");
    }

    /// What the customer ordered in a shop and did not get.
    async fn check_missed(
        &self,
        model: &Model,
        shop: usize,
        inactive: Option<usize>,
        seen: &mut Seen,
    ) {
        let mut rows = Vec::new();
        for (index, order) in model.orders.iter().enumerate().rev() {
            if !order.customer || order.shop != shop || order.sales.is_empty() {
                continue;
            }
            for (line, sent) in order.lines.iter().zip(model.sent(order)) {
                let ordered = line.qty * line.units;
                if sent == ordered {
                    continue;
                }
                if order.cancelled {
                    seen.insert(("missed of a cancelled order", true));
                    continue;
                }
                if order.settled {
                    seen.insert(("missed settled", true));
                    continue;
                }
                if model.had_again(index, line) {
                    seen.insert(("missed had again", true));
                    continue;
                }
                let (product, units) = if sent % line.units == 0 {
                    (line.product, line.units)
                } else {
                    seen.insert(("missed in pieces", true));
                    (line.stock, 1)
                };
                if inactive == Some(product) {
                    seen.insert(("missed of an inactive product", true));
                    continue;
                }
                seen.insert(("missed", true));
                rows.push(json!({
                    "order_id": order.id,
                    "date": model.today,
                    "product_id": self.products[product],
                    "code": format!("P{product}"),
                    "name": "Item",
                    "unit": "pcs",
                    "ordered_qty": ordered / units,
                    "sent_qty": sent / units,
                    "missing_qty": (ordered - sent) / units,
                }));
            }
        }
        let path = format!("/customers/{}/missed", self.customers[0]);
        let shown = self.get(shop, &path).await;
        assert_eq!(shown, json!(rows), "missed in shop {shop}");
    }

    async fn set_active(&self, product: usize, active: bool) {
        self.change_product(product, json!({ "active": active }))
            .await;
    }

    /// Sends a product as it is, but for what `body` says.
    async fn change_product(&self, product: usize, mut body: Value) {
        let path = format!("/products?ids={}", self.products[product]);
        let found = self.get(0, &path).await;
        let found = &found.as_array().unwrap_or_else(|| panic!("{found}"))[0];
        for field in [
            "active",
            "code",
            "barcode",
            "name",
            "brand",
            "group",
            "subgroup",
            "sale_unit",
            "purchase_unit",
            "units_per_purchase_unit",
            "photo_url",
            "version",
        ] {
            if body[field].is_null() {
                body[field] = found[field].clone();
            }
        }
        let call = Call {
            method: "PUT",
            shop: 0,
            path: format!("/products/{}", self.products[product]),
            key: "active-key".into(),
            body,
            sender: Sender::Owner,
        };
        let (status, value) = self.post(&call).await;
        assert_eq!(status, 200, "product {product}: {value}");
    }

    /// Between the other operations, something is done with the orders.
    async fn with_orders(&self, model: &mut Model, rng: &mut Rng, key: String, seen: &mut Seen) {
        let shop = rng.below(SHOPS);
        let open: Vec<usize> = (0..model.orders.len())
            .filter(|&i| !model.orders[i].cancelled)
            .collect();
        let sold: Vec<usize> = open
            .iter()
            .copied()
            .filter(|&i| !model.orders[i].sales.is_empty())
            .collect();
        match rng.below(100) {
            // A later order, which takes what it names off the list of what is missing.
            0..3 => {
                let lines = model.some_order_lines(rng, &[]);
                self.new_order(model, shop, true, lines, key).await;
            }
            3..9 if !sold.is_empty() => {
                let index = sold[rng.index(sold.len())];
                let settled = !model.orders[index].settled;
                model.orders[index].settled = settled;
                let order = &model.orders[index];
                let call = Call {
                    method: "POST",
                    shop: order.shop,
                    path: format!("/orders/{}/settled", order.id),
                    key,
                    body: json!({ "settled": settled }),
                    sender: Sender::Owner,
                };
                let (status, value) = self.post(&call).await;
                assert_eq!(status, 200, "settled {settled}: {value}");
                seen.insert((
                    if settled {
                        "order settled"
                    } else {
                        "order unsettled"
                    },
                    true,
                ));
                self.check_order(model, index, seen).await;
                self.check_missed(model, model.orders[index].shop, None, seen)
                    .await;
            }
            9..10 if !open.is_empty() => {
                let index = open[rng.index(open.len())];
                let order = &model.orders[index];
                let call = Call {
                    method: "POST",
                    shop: order.shop,
                    path: format!("/orders/{}/cancel", order.id),
                    key,
                    body: json!({ "reason": "r" }),
                    sender: Sender::Owner,
                };
                let (status, value) = self.post(&call).await;
                assert_eq!(status, 200, "cancel: {value}");
                model.orders[index].cancelled = true;
                seen.insert(("order cancelled", true));
            }
            10..16 if !open.is_empty() => {
                let index = open[rng.index(open.len())];
                self.name_sales(model, rng, index, key, seen).await;
            }
            16..18 if !sold.is_empty() => {
                // A product that is no longer sold is not listed as missing.
                let index = sold[rng.index(sold.len())];
                let lines = &model.orders[index].lines;
                if !lines.is_empty() {
                    let line = lines[rng.index(lines.len())];
                    self.set_active(line.product, false).await;
                    let shop = model.orders[index].shop;
                    self.check_missed(model, shop, Some(line.product), seen)
                        .await;
                    self.set_active(line.product, true).await;
                }
            }
            _ => {}
        }
        if !sold.is_empty() && rng.chance(10) {
            self.check_order(model, sold[rng.index(sold.len())], seen)
                .await;
        }
        self.check_missed(model, shop, None, seen).await;
    }

    /// The order is given the list of all its sales: one more, or one less.
    async fn name_sales(
        &self,
        model: &mut Model,
        rng: &mut Rng,
        index: usize,
        key: String,
        seen: &mut Seen,
    ) {
        let order = model.orders[index].clone();
        let mut sales = order.sales.clone();
        let fitting: Vec<usize> = (0..model.sales.len())
            .filter(|&v| {
                let sale = &model.sales[v];
                sale.shop == order.shop
                    && !sales.contains(&v)
                    && sale.customer != Some(1)
                    && sale.old.is_none()
                    && (!order.customer || sale.customer == Some(0))
            })
            .collect();
        if !sales.is_empty() && (fitting.is_empty() || rng.chance(30)) {
            sales.remove(rng.index(sales.len()));
        } else if !fitting.is_empty() {
            sales.push(fitting[rng.index(fitting.len())]);
            sales.sort_unstable();
        } else {
            return;
        }
        let other = model
            .orders
            .iter()
            .enumerate()
            .find(|&(i, o)| i != index && o.sales.iter().any(|v| sales.contains(v)));
        let path = format!("/orders/{}", order.id);
        let shown = self.get(order.shop, &path).await;
        let ids: Vec<i64> = sales.iter().map(|&v| model.sales[v].id).collect();
        let mut body = json!({ "sale_ids": ids });
        for field in ["destination", "note", "photo", "urgent", "version"] {
            body[field] = shown[field].clone();
        }
        let call = Call {
            method: "PUT",
            shop: order.shop,
            path,
            key,
            body,
            sender: Sender::Owner,
        };
        let got = self.post(&call).await;
        if let Some((_, other)) = other {
            let refused = json!({ "error": "sale_of_another_order",
                "detail": { "order_id": other.id } });
            assert_eq!(got, (409, refused));
            seen.insert(("sale_of_another_order", false));
        } else {
            assert_eq!(got.0, 200, "sales {ids:?}: {}", got.1);
            seen.insert((
                if sales.len() > order.sales.len() {
                    "sale named on an order"
                } else {
                    "sale taken off an order"
                },
                true,
            ));
            model.orders[index].sales = sales;
        }
        self.check_order(model, index, seen).await;
        self.check_missed(model, order.shop, None, seen).await;
    }

    /// The same request with one value as an old screen had it, and the refusal that fits.
    /// Nothing where the request says nothing about what was seen.
    fn outdated(&self, model: &Model, op: &Op, call: &Call, rng: &mut Rng) -> Option<Outdated> {
        let mut old = call.clone();
        let stale = |old, code, detail, line| {
            Some(Outdated {
                call: old,
                code,
                detail,
                line,
            })
        };
        if let Some(version) = call.body.get("version") {
            let version = version.as_i64().unwrap();
            old.body["version"] = (version - 1).into();
            return stale(old, "changed_since", json!({ "version": version }), 0);
        }
        if let Op::OldAhead(who, ..) = op {
            old.body["seen_amount_cents"] =
                other_than(model.from_before[call.shop][*who], false, rng).into();
            let detail = json!({ "seen_amount_cents": model.from_before[call.shop][*who] });
            return stale(old, "amount_changed", detail, 0);
        }
        if let Op::CorrectOld(index, ..) = op {
            // Either value may be the old one. Both are told.
            let field = if call.body.get("seen_total_cents").is_some() && rng.chance(50) {
                "seen_total_cents"
            } else {
                "seen_due_cents"
            };
            let seen = call.body[field].as_i64().unwrap();
            old.body[field] = other_than(seen, false, rng).into();
            let detail = model.sales.get(*index).map_or(Value::Null, both_seen);
            return stale(old, "due_changed", detail, 0);
        }
        let fields = [
            ("seen_goods_cents", "due_changed"),
            ("seen_due_cents", "due_changed"),
            ("seen_open_cents", "due_changed"),
            ("seen_ahead_cents", "ahead_changed"),
            ("seen_qty", "stock_changed"),
        ];
        for (field, code) in fields {
            if let Some(seen) = call.body.get(field) {
                let seen = seen.as_i64().unwrap();
                old.body[field] = other_than(seen, field == "seen_qty", rng).into();
                return stale(old, code, json!({ field: seen }), 0);
            }
        }
        let (field, line) = if call.path == "/returns" {
            ("seen_returned_qty", "sale_line_id")
        } else {
            ("seen_returned_stock_qty", "purchase_line_id")
        };
        let lines = call.body.get("lines")?.as_array()?;
        let with: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].get(field).is_some())
            .collect();
        if with.is_empty() {
            return None;
        }
        let i = rng.pick(&with);
        let seen = lines[i][field].as_i64().unwrap();
        old.body["lines"][i][field] = other_than(seen, false, rng).into();
        let detail = json!({ line: lines[i][line], field: seen });
        stale(old, "returned_changed", detail, i)
    }

    /// Posts what an old screen would send, and holds the answer against the model's. `expected`
    /// and `next` are what the model says of the same request with nothing old in it. Nothing may
    /// be saved.
    #[allow(clippy::too_many_arguments)]
    async fn refuse_old_screen(
        &self,
        model: &Model,
        next: &Model,
        shop: usize,
        op: &Op,
        old: Outdated,
        expected: &Outcome,
        seen: &mut Seen,
    ) {
        let (status, body) = self.post(&old.call).await;
        let kind = match op {
            Op::Receipt(..) => "old due of a sale",
            Op::CustomerPays(..) => "old due of a customer",
            Op::Payback(..) => "old money ahead",
            Op::OldAhead(..) => "old money from before",
            Op::Pay(..) => "old due of a purchase",
            Op::Receive(..) => "old money still open",
            Op::Adjust(..) => "old stock",
            Op::Return(..) => "old returns of a sale",
            Op::SendBack(..) => "old returns of a purchase",
            Op::CustomerPrice(_) => "old customer",
            Op::CorrectOld(..) => "old amount of an old debt",
            Op::CorrectOldPurchase(..) => "old amount of an old supplier debt",
            _ => "old shop",
        };
        // A record that already is as it was sent counts as saved, however old the version.
        let as_sent = old.code == "changed_since" && model.settings() == next.settings();
        let codes = expected.as_ref().err();
        // What is looked at before the old value.
        let first = codes.map_or(Vec::new(), |codes| {
            let mut first: Vec<_> = codes
                .iter()
                .copied()
                .filter(|code| {
                    [
                        "not_found",
                        "already_voided",
                        "invalid_amount",
                        "invalid_quantity",
                        "another_supplier",
                        "forbidden",
                        "unknown_line",
                        "invalid_request",
                    ]
                    .contains(code)
                })
                .collect();
            // The lines of a return of a sale are looked at one after the other.
            if let Op::Return(sale, lines, _, _, only, _) = op
                && model
                    .clone()
                    .take_back(
                        shop,
                        *sale,
                        &lines[..old.line],
                        (only.unwrap_or(false), false),
                        false,
                    )
                    .is_err()
            {
                first.push("returned_more_than_sold");
            }
            first
        });
        if as_sent {
            assert_eq!(status, 200, "{} {}: {body}", old.call.path, old.call.body);
            seen.insert(("old version of what is as sent", true));
        } else if first.is_empty() {
            let right = (409, json!({ "error": old.code, "detail": old.detail }));
            assert_eq!((status, body), right, "{} {}", old.call.path, old.call.body);
            seen.extend([(old.code, false), (kind, false)]);
            if codes.is_some() {
                seen.insert(("old value told before another rule", false));
            }
        } else {
            let code = body["error"].as_str().unwrap_or_default();
            assert!(
                (400..500).contains(&status) && first.contains(&code),
                "model refuses with {first:?}, server says {status} {body}"
            );
            seen.insert(("another rule told before the old value", false));
        }
        self.check_stock(model);
        self.check_payments(model);
        self.check_profit(model).await;
        self.check_drawers(model).await;
        self.check_supplier_debts(model).await;
        // Saving what already is there may still count the version up, which is not said.
        if let Some(version) = old.call.body.get("version").filter(|_| !as_sent) {
            let kept = version.as_i64().unwrap() + 1;
            assert_eq!(self.version(&old.call.path).await, kept);
        }
    }

    /// Says which version a change of a shop or customer was made from.
    async fn say_version(&self, call: &mut Call) {
        if call.path.starts_with("/shops/") || call.path.starts_with("/parties/") {
            call.body["version"] = self.version(&call.path).await.into();
        }
    }

    async fn get(&self, shop: usize, path: &str) -> Value {
        let (status, value) = self.send("GET", path, &self.tokens[shop], None).await;
        assert_eq!(status, 200, "GET {path}: {value}");
        value
    }

    async fn made(&self, path: &str, token: &str, body: Value) -> Value {
        let (shop, path_owned, key) = (0, path.to_owned(), "setup-key".to_owned());
        let call = Call {
            method: "POST",
            shop,
            path: path_owned,
            key,
            body,
            sender: Sender::Owner,
        };
        let (status, value) = self.send("POST", path, token, Some(&call)).await;
        assert_eq!(status, 200, "POST {path}: {value}");
        value
    }

    /// An account that works in every shop, with a session in each.
    /// Someone who works in these shops, and a session for each.
    async fn hire(&self, owner: &str, name: &str, shops: &[i64], rights: Value) -> Vec<String> {
        let mut staff = rights;
        staff["username"] = name.into();
        staff["password"] = "staff-password".into();
        staff["shop_ids"] = json!(shops);
        self.made("/staff", owner, staff).await;
        let mut tokens = Vec::new();
        for shop in shops {
            let login = json!({ "username": name, "password": "staff-password",
                "shop_id": shop });
            let token = self.made("/login", "", login).await["token"].clone();
            tokens.push(token.as_str().unwrap().to_owned());
        }
        tokens
    }

    async fn open(model: &Model) -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "owner-password")
            .await
            .unwrap();
        let mut server = Self {
            app: router(state),
            db,
            tokens: Vec::new(),
            shops: Vec::new(),
            products: Vec::new(),
            customers: [0; CUSTOMERS],
            suppliers: Vec::new(),
            staff: Vec::new(),
            helpers: Vec::new(),
            changers: Vec::new(),
            passes: Vec::new(),
            methods: Vec::new(),
            today: String::new(),
        };
        let login = json!({ "username": "owner", "password": "owner-password" });
        let owner = server.made("/login", "", login.clone()).await["token"].clone();
        let owner = owner.as_str().unwrap();
        for (s, code) in ["A", "B", "C"].into_iter().enumerate() {
            let mut shop = json!({ "code": code, "name": code });
            // Off unless it is said, and what follows leaves it as it is.
            if model.without_voucher[s] {
                shop["returns_without_voucher"] = true.into();
            }
            let id = server.made("/shops", owner, shop).await["id"].clone();
            let mut login = login.clone();
            login["shop_id"] = id.clone();
            let token = server.made("/login", "", login).await["token"].clone();
            server.tokens.push(token.as_str().unwrap().into());
            server.shops.push(id.as_i64().unwrap());
        }
        for (index, units) in UNITS.iter().enumerate() {
            let product = json!({ "code": format!("P{index}"), "name": "Item", "sale_unit": "pcs",
                "units_per_purchase_unit": units, "group": model.groups[index] });
            let id = server.made("/products", owner, product).await["id"].as_i64();
            server.products.push(id.unwrap());
        }
        // The switches as the model starts.
        for (s, id) in server.shops.iter().enumerate() {
            let mut call = Call {
                method: "PUT",
                shop: 0,
                path: format!("/shops/{id}"),
                key: "setup-key".into(),
                body: shop_body(model, s, s == 2, s == 1, s != 2),
                sender: Sender::Owner,
            };
            // Off unless it is said. What follows leaves it as it is.
            call.body["sells_offline"] = true.into();
            server.say_version(&mut call).await;
            let (status, value) = server.post(&call).await;
            assert_eq!(status, 200, "{value}");
        }
        for token in server.tokens.clone() {
            let pass = server.made("/offline-pass", &token, Value::Null).await;
            server.passes.push(pass["token"].as_str().unwrap().into());
        }
        let party = json!({ "name": "Someone", "phone": "09111111" });
        let customer = server
            .made("/parties/customers", owner, party.clone())
            .await;
        let supplier = server.made("/parties/suppliers", owner, party).await;
        let party = json!({ "name": "Another", "phone": "09222222" });
        let second_customer = server.made("/parties/customers", owner, party).await;
        server.customers = [&customer, &second_customer].map(|c| c["id"].as_i64().unwrap());
        server.suppliers.push(supplier["id"].as_i64().unwrap());
        let party = json!({ "name": "Second", "phone": "09333333" });
        let second = server.made("/parties/suppliers", owner, party).await;
        server.suppliers.push(second["id"].as_i64().unwrap());
        for (own, id) in model.own.iter().zip(&server.products) {
            let listed = (1..=3).zip(own).filter(|(_, price)| price.is_some());
            let body: Value = listed.map(|(l, p)| (l.to_string(), json!(p))).collect();
            if body == json!({}) {
                continue;
            }
            let call = Call {
                method: "PUT",
                shop: 0,
                path: format!("/products/{id}/prices"),
                key: "setup-key".into(),
                body,
                sender: Sender::Owner,
            };
            let (status, value) = server.post(&call).await;
            assert_eq!(status, 200, "{value}");
        }
        for (s, &shop) in server.shops.clone().iter().enumerate() {
            let username = format!("staff{s}");
            let staff = json!({ "username": username, "password": "staff-password",
                "shop_ids": [shop] });
            server.made("/staff", owner, staff).await;
            let login = json!({ "username": username, "password": "staff-password",
                "shop_id": shop });
            let token = server.made("/login", "", login).await["token"].clone();
            server.staff.push(token.as_str().unwrap().into());
        }
        for helper in &HELPERS {
            let rights = json!({ "can_take_returns": helper.returns,
                "can_take_old_returns": helper.old_returns });
            let tokens = server.hire(owner, helper.name, &server.shops, rights).await;
            server.helpers.push(tokens);
        }
        let may = [(false, false), (true, true), (true, false)];
        for (c, (name, (fix, price))) in CHANGERS.into_iter().zip(may).enumerate() {
            let rights = json!({ "can_see_all_vouchers": true, "can_fix_recent_vouchers": fix,
                "can_type_prices": price });
            let works = match Sender::Changer(c) {
                CLERK => &server.shops[..CLERK_SHOPS],
                _ => &server.shops[..],
            };
            let tokens = server.hire(owner, name, works, rights).await;
            server.changers.push(tokens);
        }
        for name in &METHODS[1..] {
            let method = json!({ "name": name, "active": true });
            server.made("/payment-methods", owner, method).await;
        }
        let listed = server.get(0, "/payment-methods").await;
        for (index, name) in METHODS.iter().enumerate() {
            let found = listed
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["name"] == *name);
            let found = found.unwrap_or_else(|| panic!("method {name}: {listed}"));
            assert_eq!(found["cash"], index == CASH, "{listed}");
            server.methods.push(found["id"].as_i64().unwrap());
        }
        let today = server.get(0, "/me").await["today"].clone();
        server.today = today.as_str().unwrap().into();
        server
    }

    fn call(&self, model: &Model, shop: usize, op: &Op, key: String) -> Call {
        let item = |i: &Item| {
            let mut line = json!({ "product_id": self.products[i.product], "qty": i.qty });
            if let Some(price) = i.price {
                line["unit_price_cents"] = price.into();
            }
            if let Some(discount) = i.discount {
                line["discount_cents"] = discount.into();
            }
            if i.foc {
                line["foc"] = true.into();
            }
            if let Some(level) = i.level {
                line["price_level"] = level.into();
            }
            line
        };
        let items = |lines: &[Item]| -> Vec<Value> { lines.iter().map(item).collect() };
        let mut method = "POST";
        let mut staff = false;
        let named = |body: &mut Value, field: &str, method: &Method| {
            if let Some(method) = method {
                body[field] = self.methods[*method].into();
            }
        };
        let wrong = json!({ "reason": "wrong" });
        let purchase = |buying: &Buying| {
            let mut body = json!({ "supplier_id": self.suppliers[buying.supplier],
                "freight_cents": buying.freight, "lines": items(&buying.items) });
            if let Some(voucher) = buying.voucher {
                body["discount_cents"] = voucher.into();
            }
            if let Some(paid) = buying.paid {
                body["paid_cents"] = paid.into();
            }
            named(&mut body, "method_id", &buying.method);
            named(&mut body, "freight_method_id", &buying.freight_method);
            body
        };
        let sale = |shop: usize, selling: &Selling| {
            let Selling {
                items: lines,
                level,
                voucher,
                paid,
                customer,
                parts,
            } = selling;
            let named = *customer == Some(0);
            let total = model.amounts(shop, lines, *level, named).1 - voucher.unwrap_or(0);
            let mut body = json!({ "customer_id": customer.map(|c| self.customers[c]),
                "lines": items(lines), "paid_cents": paid, "due_cents": (total - paid).max(0) });
            if let Some(level) = level {
                body["price_level"] = (*level).into();
            }
            if let Some(voucher) = voucher {
                body["discount_cents"] = (*voucher).into();
            }
            if !parts.is_empty() {
                body.as_object_mut().unwrap().remove("paid_cents");
                body["payments"] = parts
                    .iter()
                    .map(|&(method, amount)| {
                        json!({ "method_id": self.methods[method], "amount_cents": amount })
                    })
                    .collect();
            }
            body
        };
        let mut sender = Sender::Owner;
        let (path, body) = match op {
            Op::Sale(items, level, voucher, paid, customer, parts) => {
                let sent = Selling {
                    items: items.clone(),
                    level: *level,
                    voucher: *voucher,
                    paid: *paid,
                    customer: *customer,
                    parts: parts.clone(),
                };
                ("/sales".into(), sale(shop, &sent))
            }
            Op::Ask(asked) => {
                sender = asked.by;
                let record = &model.sales[asked.sale];
                let mut body = json!({ "sale_id": record.id, "reason": asked.reason });
                if let Some(note) = asked.note {
                    body["note"] = note.into();
                }
                if !asked.less.is_empty() {
                    let line = |&(i, qty, off): &(usize, i64, i64)| {
                        let line = &record.lines[i];
                        json!({ "sale_line_id": line.id, "qty": qty,
                            "seen_returned_qty": seen_sent(line.returned, off) })
                    };
                    body["less"] = asked.less.iter().map(line).collect();
                    named(&mut body, "refund_method_id", &asked.method);
                }
                if let Some(more) = &asked.more {
                    body["more"] = sale(record.shop, more);
                }
                ("/corrections".into(), body)
            }
            Op::Approve(index, off, by) => {
                sender = *by;
                let wish = &model.wishes[*index];
                let refund = model.refund_of_wish(wish).map_or(0, |parts| parts.0);
                let body = json!({ "seen_refund_cents": seen_sent(refund, *off) });
                (format!("/corrections/{}/approve", wish.id), body)
            }
            Op::Refuse(index, reason, by) => {
                sender = *by;
                let id = model.wishes[*index].id;
                let body = json!({ "reason": reason.unwrap_or("") });
                (format!("/corrections/{id}/refuse"), body)
            }
            Op::Withdraw(index) => {
                let wish = &model.wishes[*index];
                sender = wish.asked.by;
                (format!("/corrections/{}/withdraw", wish.id), Value::Null)
            }
            Op::Receipt(sale, amount, method) => {
                let sale = &model.sales[*sale];
                let mut body = json!({ "amount_cents": amount, "seen_due_cents": sale.due() });
                named(&mut body, "method_id", method);
                (format!("/sales/{}/receipts", sale.id), body)
            }
            Op::Payback(who, amount, off, method) => {
                let has = model.has_ahead(shop, *who);
                let mut body = json!({ "amount_cents": amount,
                    "seen_ahead_cents": seen_sent(has, *off) });
                named(&mut body, "method_id", method);
                let id = self.customers.get(*who).copied().unwrap_or(MISSING);
                (format!("/customers/{id}/paybacks"), body)
            }
            Op::OldAhead(who, amount, off, by_staff) => {
                staff = *by_staff;
                let now = model.from_before[shop][*who];
                let body = json!({ "shop_id": self.shops[shop],
                    "customer_id": self.customers[*who], "amount_cents": amount,
                    "seen_amount_cents": seen_sent(now, *off) });
                ("/old-ahead".into(), body)
            }
            Op::Offline(lines, who) => {
                sender = Sender::Pass;
                let now = std::time::SystemTime::now();
                let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
                let total: i64 = lines.iter().map(|i| i.qty * i.price.unwrap()).sum();
                let body = json!({ "place": model.offline[shop] + 1, "sold_at": now.as_secs(),
                    "customer_id": who.map(|who| self.customers[who]), "lines": items(lines),
                    "paid_cents": total });
                ("/offline-sales".into(), body)
            }
            Op::CustomerPays(who, amount, off, method, keep) => {
                let owed = model.owed(shop, *who);
                let mut body = json!({ "amount_cents": amount,
                    "seen_due_cents": seen_sent(owed, *off) });
                if let Some(keep) = keep {
                    body["keep_rest"] = (*keep).into();
                }
                named(&mut body, "method_id", method);
                let id = self.customers.get(*who).copied().unwrap_or(MISSING);
                (format!("/customers/{id}/receipts"), body)
            }
            Op::Return(index, lines, method, seeing, only, keep) => {
                let worth = model.worth(*index, lines);
                let sale = &model.sales[*index];
                let own = only.unwrap_or(false);
                let refund = worth.map(|worth| model.refund_of_sale(shop, *index, own, worth));
                let back = |&(i, qty, broken): &(usize, i64, bool)| {
                    let mut line = json!({ "sale_line_id": sale.lines[i].id, "qty": qty,
                        "seen_returned_qty": sale.lines[i].returned });
                    if broken {
                        line["broken"] = true.into();
                    }
                    line
                };
                let lines: Vec<Value> = lines.iter().map(back).collect();
                let mut body = json!({ "sale_id": sale.id, "lines": lines });
                if let Some(off) = seeing {
                    body["seen_refund_cents"] = seen_sent(refund.unwrap_or(0), *off).into();
                }
                if let Some(only) = only {
                    body["only_this_sale"] = (*only).into();
                }
                if let Some(keep) = keep {
                    body["keep_rest"] = (*keep).into();
                }
                named(&mut body, "refund_method_id", method);
                ("/returns".into(), body)
            }
            Op::Purchase(buying) => ("/purchases".into(), purchase(buying)),
            Op::OldDebts(debts, by_staff) => {
                staff = *by_staff;
                let debts: Vec<Value> = debts
                    .iter()
                    .map(|(who, number, date, due)| {
                        json!({ "customer_id": self.customers[*who], "number": number,
                            "date": date, "due_cents": due })
                    })
                    .collect();
                let body = json!({ "shop_id": self.shops[shop], "debts": debts });
                ("/old-debts".into(), body)
            }
            Op::CorrectOld(index, right, (saw_due, saw_total), by_staff) => {
                staff = *by_staff;
                let found = model.sales.get(*index);
                let id = found.map_or(MISSING, |s| s.id);
                let mut body = json!({ "seen_due_cents": saw_due });
                if let Some(due) = right.due {
                    body["due_cents"] = due.into();
                }
                if let Some(total) = right.total {
                    body["total_cents"] = total.into();
                }
                if let Some(total) = saw_total {
                    body["seen_total_cents"] = (*total).into();
                }
                (format!("/old-debts/{id}/correct"), body)
            }
            Op::OldPurchases(debts, by_staff) => {
                staff = *by_staff;
                let debts: Vec<Value> = debts
                    .iter()
                    .map(|(supplier, number, date, due)| {
                        json!({ "supplier_id": self.suppliers[*supplier], "number": number,
                            "date": date, "due_cents": due })
                    })
                    .collect();
                let body = json!({ "shop_id": self.shops[shop], "debts": debts });
                ("/old-supplier-debts".into(), body)
            }
            Op::CorrectOldPurchase(index, goods, saw, by_staff) => {
                staff = *by_staff;
                let found = model.purchases.get(*index);
                let id = found.map_or(MISSING, |p| p.id);
                let body = json!({ "goods_cents": goods, "seen_goods_cents": saw });
                (format!("/old-supplier-debts/{id}/correct"), body)
            }
            Op::SendBack(sent) => {
                let found = sent.purchase.and_then(|p| model.purchases.get(p));
                let line = |l: &BackSent| {
                    let mut line = json!({ "qty": l.qty });
                    if sent.purchase.is_some() && !l.bare {
                        let bought = found.and_then(|p| p.lines.get(l.line));
                        // With a debt from before, the line is of some other purchase.
                        let mut others = model.purchases.iter().flat_map(|p| &p.lines);
                        let other = || others.next().map_or(MISSING, |b| b.id);
                        line["purchase_line_id"] = bought.map_or_else(other, |b| b.id).into();
                        let back = sent.purchase.filter(|_| bought.is_some());
                        let back = back.map_or(0, |p| model.returned(p, l.line).0);
                        line["seen_returned_stock_qty"] = back.into();
                    } else {
                        line["product_id"] = self.products[l.product].into();
                    }
                    if l.sale_unit {
                        line["unit"] = "sale".into();
                    }
                    if let Some(price) = l.price {
                        line["unit_price_cents"] = price.into();
                    }
                    line
                };
                let lines: Vec<Value> = sent.lines.iter().map(line).collect();
                let mut body = json!({ "lines": lines });
                if sent.purchase.is_some() {
                    body["purchase_id"] = found.map_or(MISSING, |p| p.id).into();
                }
                if let Some(supplier) = sent.supplier {
                    body["supplier_id"] = self.suppliers[supplier].into();
                }
                if let Some(received) = sent.received {
                    body["received_cents"] = received.into();
                }
                named(&mut body, "method_id", &sent.method);
                ("/purchase-returns".into(), body)
            }
            Op::Receive(index, amount, method) => {
                let id = model.backs.get(*index).map_or(MISSING, |b| b.id);
                let open = model.backs.get(*index).map_or(0, Back::open);
                let mut body = json!({ "amount_cents": amount, "seen_open_cents": open });
                named(&mut body, "method_id", method);
                (format!("/purchase-returns/{id}/receive"), body)
            }
            Op::VoidBack(index) => {
                let id = model.backs.get(*index).map_or(MISSING, |b| b.id);
                (format!("/purchase-returns/{id}/void"), wrong)
            }
            Op::VoidRefund(back, refund) => {
                let found = model.backs.get(*back);
                let found = found.and_then(|b| b.refunds.get(*refund));
                let id = found.map_or(MISSING, |r| r.id);
                (format!("/supplier-refunds/{id}/void"), wrong)
            }
            Op::Replace(index, reason, buying) => {
                let mut body = purchase(buying);
                body["replaces_id"] = model.purchases.get(*index).map_or(MISSING, |p| p.id).into();
                if let Some(reason) = reason {
                    body["reason"] = (*reason).into();
                }
                ("/purchases".into(), body)
            }
            Op::Switch(strict, takes_all, uses_prices) => {
                method = "PUT";
                (
                    format!("/shops/{}", self.shops[shop]),
                    shop_body(model, shop, *strict, *takes_all, *uses_prices),
                )
            }
            Op::CustomerPrice(level) => {
                method = "PUT";
                (
                    format!("/parties/customers/{}", self.customers[0]),
                    json!({ "name": "Someone", "phone": "09111111", "address": "",
                        "price_level": level }),
                )
            }
            Op::Pay(index, amount, method) => {
                let id = model.purchases.get(*index).map_or(MISSING, |p| p.id);
                let due = model.purchases.get(*index).map_or(0, Purchase::due);
                let mut body = json!({ "amount_cents": amount, "seen_due_cents": due });
                named(&mut body, "method_id", method);
                (format!("/purchases/{id}/payments"), body)
            }
            Op::VoidPayment(index, payment) => {
                let found = model.purchases.get(*index);
                let id = found.and_then(|p| p.payments.get(*payment));
                let id = id.map_or(MISSING, |p| p.id);
                (format!("/supplier-payments/{id}/void"), wrong)
            }
            Op::Check(entry, qty, outcome) => {
                let id = model.broken.get(*entry).map_or(MISSING, |b| b.id);
                let outcome = match outcome {
                    Outcomes::Damaged => "damaged",
                    Outcomes::Good => "good",
                    Outcomes::Missing => "missing",
                };
                (
                    format!("/broken/{id}/check"),
                    json!({ "qty": qty, "outcome": outcome }),
                )
            }
            Op::Link(code, to) => {
                method = "PUT";
                let body = to.map_or(Value::Null, |(base, units)| {
                    json!({ "base_product_id": self.products[base], "units": units })
                });
                (format!("/products/{}/link", self.products[*code]), body)
            }
            Op::VoidPurchase(index) => {
                let id = model.purchases.get(*index).map_or(MISSING, |p| p.id);
                (format!("/purchases/{id}/void"), wrong)
            }
            Op::Expense(amount, method) => {
                let mut body = json!({ "category": "rent", "amount_cents": amount });
                named(&mut body, "method_id", method);
                ("/expenses".into(), body)
            }
            Op::Move(incoming, other, amount) => {
                let direction = if *incoming { "in" } else { "out" };
                let mut body = json!({ "direction": direction, "amount_cents": amount });
                if let Some(other) = other {
                    body["other_shop_id"] = self.shops[*other].into();
                }
                ("/cash-moves".into(), body)
            }
            Op::VoidMove(index) => {
                let id = model.cash_moves.get(*index).map_or(MISSING, |m| m.id);
                (format!("/cash-moves/{id}/void"), wrong)
            }
            Op::Drawer(by_staff, counted) => {
                staff = *by_staff;
                ("/cash-counts".into(), json!({ "counted_cents": counted }))
            }
            Op::Accept(seeing) => {
                let counts = &model.counts[shop];
                let now = model.expected(shop);
                let newest = counts.last().map_or(MISSING, |t| t.id);
                let (id, expected) = match seeing {
                    Seeing::Now => (newest, now),
                    Seeing::OlderCount => {
                        let older = counts.iter().rev().nth(1);
                        (older.map_or(MISSING, |t| t.id), now)
                    }
                    Seeing::OtherAmount => {
                        let old = counts.last().map(|t| t.expected).filter(|&e| e != now);
                        (newest, old.unwrap_or(now + 1))
                    }
                };
                (
                    "/cash-counts/accept".into(),
                    json!({ "shop_id": self.shops[shop], "date": self.today, "reason": "seen",
                        "count_id": id, "expected_cents": expected }),
                )
            }
            Op::VoidReceipt(index) => {
                let id = model.receipts.get(*index).map_or(MISSING, |r| r.id);
                (format!("/receipts/{id}/void"), wrong)
            }
            Op::CashAmounts(opening, allowed) => {
                method = "PUT";
                let mut body = shop_body(
                    model,
                    shop,
                    model.strict[shop],
                    model.takes_all[shop],
                    model.uses_customer_prices[shop],
                );
                let fields = body.as_object_mut().unwrap();
                for (name, value) in [
                    ("opening_cash_cents", opening),
                    ("cash_difference_cents", allowed),
                ] {
                    match value {
                        Some(value) => fields.insert(name.into(), (*value).into()),
                        None => fields.remove(name),
                    };
                }
                (format!("/shops/{}", self.shops[shop]), body)
            }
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
            Op::Correct(index, lines) => {
                let line = |&(p, qty): &(usize, i64)| json!({ "product_id": self.products[p], "qty": qty });
                let lines: Vec<Value> = lines.iter().map(line).collect();
                let id = model.transfers[*index].id;
                (
                    format!("/transfers/{id}/correct"),
                    json!({ "lines": lines, "note": "wrong" }),
                )
            }
            Op::Prices(code, lines) => {
                method = "PUT";
                let body: serde_json::Map<String, Value> = lines
                    .iter()
                    .map(|&(level, price)| (level.to_string(), json!(price)))
                    .collect();
                (
                    format!("/products/{}/prices", self.products[*code]),
                    body.into(),
                )
            }
            Op::Loose(lines, who, method, seeing, keep) => {
                let line = |&(p, qty, price, broken): &(usize, i64, i64, bool)| {
                    let mut line = json!({ "product_id": self.products[p], "qty": qty,
                        "unit_price_cents": price });
                    if broken {
                        line["broken"] = true.into();
                    }
                    line
                };
                let lines: Vec<Value> = lines.iter().map(line).collect();
                let mut body = json!({ "lines": lines });
                if let Some(who) = who {
                    body["customer_id"] = self.customers[*who].into();
                }
                if let Some(off) = seeing {
                    let value = match op {
                        Op::Loose(lines, ..) => lines.iter().map(|l| l.1 * l.2).sum(),
                        _ => 0,
                    };
                    let refund = model.refund_of(shop, *who, value);
                    body["seen_refund_cents"] = seen_sent(refund, *off).into();
                }
                if let Some(keep) = keep {
                    body["keep_rest"] = (*keep).into();
                }
                named(&mut body, "refund_method_id", method);
                ("/returns".into(), body)
            }
            Op::Adjust(product, change, unit, count) => (
                "/stock-adjustments".into(),
                json!({
                "shop_id": self.shops[shop], "product_id": self.products[*product],
                "reason": if *count { "count" } else { "opening" },
                "qty_change": change, "unit_cost_cents": unit,
                "seen_qty": model.stock[shop][model.stock_of(*product).0].total().0 }),
            ),
            Op::AdjustMany(lines, count) => {
                let line = |line: &Correction| {
                    let held = model.stock[shop][model.stock_of(line.code).0].total().0;
                    let mut sent = json!({
                        "product_id": self.products[line.code], "qty_change": line.change,
                        "seen_qty": held + line.off });
                    if let Some(unit) = line.unit {
                        sent["unit_cost_cents"] = unit.into();
                    }
                    sent
                };
                let lines: Vec<Value> = lines.iter().map(line).collect();
                (
                    "/stock-adjustments".into(),
                    json!({
                        "shop_id": self.shops[shop],
                        "reason": if *count { "count" } else { "opening" },
                        "note": "Shelf A", "lines": lines }),
                )
            }
        };
        Call {
            method,
            shop,
            path,
            key,
            body,
            sender: if staff { Sender::Staff } else { sender },
        }
    }

    /// The model names products by their index. This puts in the server's ids.
    fn name_products(&self, value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    if name == "product_id" {
                        *value = self.products[value.as_u64().unwrap() as usize].into();
                    } else {
                        self.name_products(value);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.name_products(item)),
            _ => {}
        }
    }

    /// Reads back the ids the server gave to whatever was just created.
    async fn learn_ids(&self, model: &mut Model, op: &Op, answer: &Value) {
        let id = answer["id"].as_i64();
        match op {
            Op::Sale(..) | Op::Offline(..) => {
                let sale = model.sales.last_mut().unwrap();
                sale.id = id.unwrap();
                sale.number = answer["number"].as_str().unwrap().into();
                let shown = self.get(sale.shop, &format!("/sales/{}", sale.id)).await;
                for (i, line) in sale.lines.iter_mut().enumerate() {
                    line.id = shown["lines"][i]["id"].as_i64().unwrap();
                }
                self.learn_receipts(model, model.sales.len() - 1);
            }
            Op::Receipt(sale, ..) => self.learn_receipts(model, *sale),
            Op::Ask(_) => model.wishes.last_mut().unwrap().id = id.unwrap(),
            Op::Approve(index, ..) => self.learn_corrected(model, *index).await,
            Op::CorrectOld(index, right, ..) if right.total.is_some() => {
                let other = model.without_ahead;
                let sale = &mut model.sales[*index];
                let listed = self
                    .pages(0, &format!("/old-debts?shop_id={}", self.shops[sale.shop]))
                    .await;
                let row = listed.iter().find(|row| row["id"] == sale.id);
                let newest = row.and_then(|row| row["changes"].as_array()?.last());
                let newest = newest.expect("changes");
                let told = ["due_before_cents", "due_cents"].map(|name| newest[name].as_i64());
                let last = sale.changes.last_mut().unwrap();
                if told == [Some(other.0), Some(other.1)] {
                    *last = other;
                }
                assert_eq!(told, [Some(last.0), Some(last.1)], "{newest}");
            }
            Op::OldDebts(debts, _) => {
                let ids = answer["ids"].as_array().expect("ids");
                assert_eq!(ids.len(), debts.len(), "{answer}");
                let from = model.sales.len() - ids.len();
                for (sale, id) in model.sales[from..].iter_mut().zip(ids) {
                    sale.id = id.as_i64().unwrap();
                }
                // Nothing names them yet, and the model keeps sales in the order of their ids.
                model.sales[from..].sort_by_key(|sale| sale.id);
                // The ids decide which debt of one day comes first.
                let shop = model.sales[from].shop;
                let mut paid = BTreeSet::new();
                for who in 0..CUSTOMERS {
                    if model.use_ahead(shop, who) > 0 {
                        model.meet("old debt paid with money ahead when it was entered");
                        paid.insert(who);
                    }
                }
                let new = &model.sales[from..];
                let both = |who: &usize| {
                    let theirs = || new.iter().filter(|s| s.customer == Some(*who));
                    theirs().any(|s| s.ahead > 0) && theirs().any(|s| s.due() > 0)
                };
                if paid.iter().any(both) {
                    model.meet("old debts entered for more than the money ahead");
                }
            }

            Op::OldPurchases(debts, _) => {
                let ids = answer["ids"].as_array().expect("ids");
                assert_eq!(ids.len(), debts.len(), "{answer}");
                let from = model.purchases.len() - ids.len();
                for (purchase, id) in model.purchases[from..].iter_mut().zip(ids) {
                    purchase.id = id.as_i64().unwrap();
                }
                model.purchases[from..].sort_by_key(|purchase| purchase.id);
                for supplier in 0..SUPPLIERS {
                    let shop = model.purchases[from].shop;
                    model.set_off(supplier, shop, None);
                }
                if model.purchases[from..].iter().any(|p| p.credited > 0) {
                    let note = "return taken off an old supplier debt when it was entered";
                    model.noted.insert(note);
                }
            }
            Op::SendBack(..) => {
                model.backs.last_mut().unwrap().id = id.unwrap();
                self.learn_refunds(model.backs.last_mut().unwrap()).await;
            }
            Op::Receive(index, ..) => self.learn_refunds(&mut model.backs[*index]).await,
            Op::Purchase(..) | Op::Replace(..) => {
                let purchase = model.purchases.last_mut().unwrap();
                purchase.id = id.unwrap();
                purchase.number = answer["number"].as_str().unwrap().into();
                let path = format!("/purchases/{}", purchase.id);
                let shown = self.get(purchase.shop, &path).await;
                for (i, line) in purchase.lines.iter_mut().enumerate() {
                    line.id = shown["lines"][i]["id"].as_i64().unwrap();
                }
                self.learn_payments(model.purchases.last_mut().unwrap());
            }
            Op::Pay(index, ..) => self.learn_payments(&mut model.purchases[*index]),
            Op::CustomerPays(..) => {
                let receipt = model.receipts.last_mut().unwrap();
                receipt.id = id.unwrap();
                receipt.number = answer["number"].as_str().expect("number").into();
            }
            Op::Payback(..) => {
                model.paybacks.last_mut().unwrap().number =
                    answer["number"].as_str().expect("number").into();
            }
            Op::Return(..) | Op::Loose(..) => {
                let back = model.returns.last_mut().unwrap();
                back.id = id.unwrap();
                back.number = answer["number"].as_str().unwrap().into();
                self.learn_broken(model);
            }
            Op::Expense(..) => model.expenses.last_mut().unwrap().id = id.unwrap(),
            Op::Move(..) => model.cash_moves.last_mut().unwrap().id = id.unwrap(),
            Op::Transfer(..) => model.transfers.last_mut().unwrap().id = id.unwrap(),
            _ => {}
        }
    }

    /// The return and the sale that a correction became.
    async fn learn_corrected(&self, model: &mut Model, index: usize) {
        let wish = &model.wishes[index];
        let shown = self.get(0, &format!("/corrections/{}", wish.id)).await;
        let number = |name: &str| shown[name].as_str().map(str::to_owned);
        let id = |name: &str| shown[name].as_i64();
        let (back, sold) = (wish.back, wish.sold);
        assert_eq!(id("return_id").is_some(), back.is_some(), "{shown}");
        assert_eq!(id("new_sale_id").is_some(), sold.is_some(), "{shown}");
        if let Some(back) = back {
            model.returns[back].id = id("return_id").unwrap();
            model.returns[back].number = number("return_number").expect("return_number");
        }
        if let (Some(sold), Some(more)) = (sold, &wish.asked.more) {
            let shop = model.sales[sold].shop;
            let now = model.prices(shop, &more.items, more.level, more.customer);
            let then = wish.prices.clone();
            let sale = &mut model.sales[sold];
            sale.id = id("new_sale_id").unwrap();
            sale.number = number("new_sale_number").expect("new_sale_number");
            let shown = self.get(sale.shop, &format!("/sales/{}", sale.id)).await;
            for (i, line) in sale.lines.iter_mut().enumerate() {
                line.id = shown["lines"][i]["id"].as_i64().unwrap();
                // Whether the level of then or of now is named, and whether the price has to be of
                // the list of then or of now for that, is not said.
                if (then[i].level, then[i].list) != (now[i].level, now[i].list) {
                    let level = shown["lines"][i]["price_level"].as_u64();
                    let level = level.map(|level| level as usize);
                    let known = [None, Some(then[i].level), Some(now[i].level)];
                    assert!(known.contains(&level), "{shown}");
                    line.level = level;
                }
            }
            self.learn_receipts(model, sold);
        }
    }

    /// The ids of the payments of a purchase that stand. Equal amounts are interchangeable.
    fn learn_payments(&self, purchase: &mut Purchase) {
        let found: Vec<(i64, i64, i64)> = self.db.query(
            &format!(
                "SELECT amount_cents, method_id, id FROM supplier_payments
                 WHERE purchase_id = {} AND NOT voided ORDER BY amount_cents, method_id, id",
                purchase.id
            ),
            |row| (row.get(0), row.get(1), row.get(2)),
        );
        let mut kept: Vec<&mut Payment> =
            purchase.payments.iter_mut().filter(|p| !p.voided).collect();
        kept.sort_by_key(|p| (p.amount, self.methods[p.method]));
        assert_eq!(
            found.iter().map(|p| (p.0, p.1)).collect::<Vec<_>>(),
            kept.iter()
                .map(|p| (p.amount, self.methods[p.method]))
                .collect::<Vec<_>>(),
            "payments of purchase {}",
            purchase.id
        );
        for (payment, (_, _, id)) in kept.into_iter().zip(found) {
            payment.id = id;
        }
    }

    /// The ids of the receipts of a sale that were just written, which are its newest.
    fn learn_receipts(&self, model: &mut Model, sale: usize) {
        let new: Vec<&mut Receipt> = model
            .receipts
            .iter_mut()
            .filter(|r| !r.shared && r.parts[0].0 == sale && r.id == 0)
            .collect();
        let mut found: Vec<(i64, i64, i64)> = self.db.query(
            &format!(
                "SELECT id, amount_cents, method_id FROM receipts WHERE sale_id = {}
                 ORDER BY id DESC LIMIT {}",
                model.sales[sale].id,
                new.len()
            ),
            |row| (row.get(0), row.get(1), row.get(2)),
        );
        assert_eq!(found.len(), new.len(), "receipts");
        // One sale's parts have each its own method.
        for receipt in new {
            let same = |f: &(i64, i64, i64)| {
                (f.1, f.2) == (receipt.amount(), self.methods[receipt.method])
            };
            let at = found.iter().position(same).expect("receipt");
            receipt.id = found.remove(at).0;
        }
    }

    /// The ids of the broken lines just taken back, which are the newest.
    fn learn_broken(&self, model: &mut Model) {
        let new = model.broken.iter().rev().take_while(|b| b.id == 0).count();
        let ids: Vec<i64> = self.db.query(
            &format!("SELECT id FROM sale_return_lines WHERE broken ORDER BY id DESC LIMIT {new}"),
            |row| row.get(0),
        );
        assert_eq!(ids.len(), new, "broken lines");
        for (entry, id) in model.broken.iter_mut().rev().zip(ids) {
            entry.id = id;
        }
    }

    /// Every payment to the supplier that stands: purchase, shop and amount.
    fn check_payments(&self, model: &Model) {
        let found: Vec<(i64, i64, i64)> = self.db.query(
            "SELECT purchase_id, shop_id, amount_cents FROM supplier_payments
             WHERE NOT voided ORDER BY 1, 2, 3",
            |row| (row.get(0), row.get(1), row.get(2)),
        );
        let mut expected = Vec::new();
        for p in &model.purchases {
            let kept = p.payments.iter().filter(|payment| !payment.voided);
            expected.extend(kept.map(|payment| (p.id, self.shops[p.shop], payment.amount)));
        }
        expected.sort_unstable();
        assert_eq!(found, expected, "supplier payments");
    }

    /// The ids of the money that came for a return. Equal amounts are interchangeable.
    async fn learn_refunds(&self, back: &mut Back) {
        let path = format!("/purchase-returns/{}", back.id);
        let shown = self.get(back.shop, &path).await;
        let mut known: BTreeSet<i64> = back.refunds.iter().map(|r| r.id).collect();
        for refund in back.refunds.iter_mut().filter(|r| r.id == 0) {
            let rows = shown["refunds"].as_array().expect("refunds");
            let found = rows.iter().find(|row| {
                !known.contains(&row["id"].as_i64().unwrap())
                    && row["amount_cents"] == refund.amount
            });
            let found = found.unwrap_or_else(|| panic!("money {}: {shown}", refund.amount));
            refund.id = found["id"].as_i64().unwrap();
            known.insert(refund.id);
        }
    }

    async fn check_back(&self, model: &Model, back: &Back) {
        let path = format!("/purchase-returns/{}", back.id);
        let shown = self.get(back.shop, &path).await;
        let expected = json!({ "total_cents": back.total, "received_cents": back.received(),
            "credited_cents": back.credited(), "open_cents": back.open(),
            "voided": back.voided });
        assert_subset(&expected, &shown);
        let lines = shown["lines"].as_array().expect("lines");
        assert_eq!(lines.len(), back.lines.len(), "{shown}");
        for (found, line) in lines.iter().zip(&back.lines) {
            let expected = json!({ "amount_cents": line.amount, "cost_cents": line.cost });
            assert_subset(&expected, found);
        }
        let pairs = |rows: &Value, id: &str| {
            let rows = rows.as_array().expect("rows").iter();
            let number = |row: &Value, name: &str| {
                let found = row[name].as_i64();
                found.unwrap_or_else(|| panic!("{name} in {row}"))
            };
            let mut all: Vec<(i64, i64)> = rows
                .map(|row| (number(row, id), number(row, "amount_cents")))
                .collect();
            all.sort_unstable();
            all
        };
        let mut credits: Vec<(i64, i64)> = back
            .credits
            .iter()
            .map(|(&p, &amount)| (model.purchases[p].id, amount))
            .collect();
        credits.sort_unstable();
        assert_eq!(pairs(&shown["credits"], "purchase_id"), credits, "{shown}");
        // Whether voided money stays listed is not said.
        if !back.voided {
            let rows = shown["refunds"].as_array().expect("refunds");
            let kept = rows.iter().filter(|r| r["voided"] != json!(true));
            let kept: Value = kept.cloned().collect::<Vec<_>>().into();
            let mut money: Vec<(i64, i64)> = back
                .refunds
                .iter()
                .filter(|r| !r.voided)
                .map(|r| (r.id, r.amount))
                .collect();
            money.sort_unstable();
            assert_eq!(pairs(&kept, "id"), money, "{shown}");
        }
    }

    async fn check_purchase(&self, model: &Model, index: usize) {
        let p = &model.purchases[index];
        let shown = self.get(p.shop, &format!("/purchases/{}", p.id)).await;
        let expected = json!({ "goods_cents": p.goods, "paid_cents": p.paid(),
            "credited_cents": p.credited, "due_cents": p.due(), "freight_cents": p.freight,
            "number": p.number, "date": model.day_of(index), "old_debt": p.old.is_some() });
        assert_subset(&expected, &shown);
        let lines = shown["lines"].as_array().map(Vec::len);
        assert_eq!(lines, Some(p.lines.len()), "{shown}");
        for (i, line) in p.lines.iter().enumerate() {
            let (units, given) = model.returned(index, i);
            let expected = json!({ "stock_qty": line.units, "returned_stock_qty": units,
                "returnable_cents": line.net - given });
            assert_subset(&expected, &shown["lines"][i]);
        }
    }

    /// The list of a shop's purchases of today, and of each day of debts from before.
    async fn check_purchase_lists(&self, model: &Model) {
        for shop in 0..SHOPS {
            for date in OLD_DATES.into_iter().chain([model.today.as_str()]) {
                for unpaid in [false, true] {
                    let mut first = format!(
                        "/purchases?from={date}&to={date}&shop_id={}",
                        self.shops[shop]
                    );
                    if unpaid {
                        first.push_str("&unpaid=true");
                    }
                    let mut listed = self.pages(shop, &first).await;
                    // Whether a voided purchase stays listed is not said.
                    listed.retain(|row| row["voided"] != json!(true));
                    let expected: Vec<Value> = (0..model.purchases.len())
                        .rev()
                        .filter(|&i| {
                            let p = &model.purchases[i];
                            p.shop == shop
                                && !p.voided
                                && model.day_of(i) == date
                                && (p.due() > 0 || !unpaid)
                        })
                        .map(|i| {
                            let p = &model.purchases[i];
                            json!({ "id": p.id, "number": p.number, "date": date,
                                "goods_cents": p.goods, "paid_cents": p.paid(),
                                "due_cents": p.due(), "old_debt": p.old.is_some() })
                        })
                        .collect();
                    assert_subset(&Value::from(expected), &Value::from(listed));
                }
            }
        }
    }

    /// Every row of a list that comes in pages. `first` already has a question in it.
    async fn pages(&self, shop: usize, first: &str) -> Vec<Value> {
        let mut path = first.to_owned();
        let mut listed = Vec::new();
        loop {
            let page = self.get(shop, &path).await;
            let page = page.as_array().expect("rows");
            let Some(last) = page.last() else {
                return listed;
            };
            path = format!("{first}&before_id={}", last["id"]);
            listed.extend(page.iter().cloned());
        }
    }

    /// The debts of customers from before of each shop, with everything that was changed.
    async fn check_old_debts(&self, model: &Model) {
        for (s, &shop) in self.shops.iter().enumerate() {
            let listed = self.pages(0, &format!("/old-debts?shop_id={shop}")).await;
            let mut expected = Vec::new();
            for sale in model.sales.iter().rev().filter(|sale| sale.shop == s) {
                let (Some(date), Some(who)) = (sale.old, sale.customer) else {
                    continue;
                };
                let change = |&(before, due): &(i64, i64)| json!({ "due_before_cents": before, "due_cents": due });
                let changes: Vec<Value> = sale.changes.iter().map(change).collect();
                expected.push(
                    json!({ "id": sale.id, "number": sale.number, "shop_id": shop,
                    "customer_id": self.customers[who], "customer": CUSTOMER_NAMES[who],
                    "date": date, "total_cents": sale.total, "paid_cents": sale.paid,
                    "credited_cents": sale.credited, "due_cents": sale.due(),
                    "changes": changes }),
                );
            }
            assert_subset(&Value::from(expected), &Value::from(listed));
        }
    }

    /// The debts to suppliers from before of each shop, with everything that was changed.
    async fn check_old_purchases(&self, model: &Model) {
        for (s, &shop) in self.shops.iter().enumerate() {
            let listed = self
                .pages(0, &format!("/old-supplier-debts?shop_id={shop}"))
                .await;
            let mut expected = Vec::new();
            for p in model.purchases.iter().rev().filter(|p| p.shop == s) {
                let Some(old) = &p.old else {
                    continue;
                };
                let change = |&(before, due): &(i64, i64)| json!({ "due_before_cents": before, "due_cents": due });
                let changes: Vec<Value> = old.changes.iter().map(change).collect();
                expected.push(json!({ "id": p.id, "number": p.number, "shop_id": shop,
                    "supplier_id": self.suppliers[p.supplier],
                    "supplier": SUPPLIER_NAMES[p.supplier], "date": old.date,
                    "goods_cents": p.goods, "paid_cents": p.paid(),
                    "credited_cents": p.credited, "due_cents": p.due(), "changes": changes }));
            }
            assert_subset(&Value::from(expected), &Value::from(listed));
        }
    }

    /// What the list of suppliers says is owed to each by the shop that asks.
    async fn check_suppliers(&self, model: &Model) {
        for shop in 0..SHOPS {
            let mut owed = Vec::new();
            for (supplier, name) in SUPPLIER_NAMES.into_iter().enumerate() {
                let owing = model.owing(shop, supplier);
                let due: i64 = owing.iter().map(|&p| model.purchases[p].due()).sum();
                let path = format!("/parties/suppliers?q={name}");
                let found = self.get(shop, &path).await;
                assert_eq!(found[0]["id"], self.suppliers[supplier], "{found}");
                assert_eq!(found[0]["due_cents"], due, "shop {shop}: {found}");
                if due > 0 {
                    owed.push((due, self.suppliers[supplier]));
                }
            }
            // The most first. Which of two equal ones comes first is not said.
            let shown = self.get(shop, "/parties/suppliers?owing=true").await;
            let number = |row: &Value, name: &str| row[name].as_i64().expect(name);
            let mut found: Vec<(i64, i64)> = shown
                .as_array()
                .expect("suppliers")
                .iter()
                .map(|row| (number(row, "due_cents"), number(row, "id")))
                .collect();
            assert!(found.is_sorted_by(|a, b| a.0 >= b.0), "{shown}");
            found.sort_unstable();
            owed.sort_unstable();
            assert_eq!(found, owed, "suppliers that shop {shop} owes");
        }
    }

    /// What each shop and supplier owe each other.
    async fn check_supplier_debts(&self, model: &Model) {
        let debts = self.get(0, "/reports/supplier-debts").await;
        let rows = debts.as_array().unwrap();
        let mut listed = 0;
        for (s, supplier) in (0..SHOPS).flat_map(|s| (0..SUPPLIERS).map(move |x| (s, x))) {
            let owing = model.owing(s, supplier);
            let due: i64 = owing.iter().map(|&p| model.purchases[p].due()).sum();
            let backs = model.backs.iter();
            let mut open: Vec<(i64, i64)> = backs
                .filter(|b| (b.shop, b.supplier) == (s, supplier) && b.open() > 0)
                .map(|b| (b.id, b.open()))
                .collect();
            open.sort_unstable();
            let owed: i64 = open.iter().map(|b| b.1).sum();
            let row = rows.iter().find(|row| {
                row["shop_id"] == self.shops[s] && row["supplier_id"] == self.suppliers[supplier]
            });
            if due == 0 && owed == 0 {
                assert!(row.is_none(), "{debts}");
            } else {
                listed += 1;
                let mut expected = json!({ "due_cents": due, "open_cents": owed });
                if let Some(&oldest) = owing.first() {
                    expected["vouchers"] = owing.len().into();
                    expected["oldest"] = model.day_of(oldest).into();
                }
                assert_subset(&expected, row.unwrap_or(&Value::Null));
            }
            let id = self.suppliers[supplier];
            let pairs = |rows: Value, name: &str| {
                let rows = rows.as_array().unwrap().clone();
                let mut all: Vec<(i64, i64)> = rows
                    .iter()
                    .map(|row| (row["id"].as_i64().unwrap(), row[name].as_i64().unwrap()))
                    .collect();
                all.sort_unstable();
                all
            };
            let unpaid = self.get(s, &format!("/suppliers/{id}/unpaid")).await;
            let mut expected: Vec<Value> = owing
                .iter()
                .map(|&i| {
                    let p = &model.purchases[i];
                    json!({ "id": p.id, "number": p.number, "date": model.day_of(i),
                        "due_cents": p.due() })
                })
                .collect();
            // The lists stop at 100.
            expected.truncate(100);
            assert_subset(&Value::from(expected), &unpaid);
            let found = self.get(s, &format!("/suppliers/{id}/open-returns")).await;
            if open.len() <= 100 {
                assert_eq!(pairs(found, "open_cents"), open, "open returns: shop {s}");
            }
        }
        assert_eq!(rows.len(), listed, "{debts}");
    }

    /// What is owed for each purchase and to the supplier, and what waits to be checked.
    async fn check_owed_and_broken(&self, model: &Model) {
        for (index, p) in model.purchases.iter().enumerate() {
            if !p.voided {
                self.check_purchase(model, index).await;
            }
        }
        for back in &model.backs {
            self.check_back(model, back).await;
        }
        self.check_supplier_debts(model).await;

        let mut waiting = Vec::new();
        let mut path = "/broken".to_owned();
        loop {
            let page = self.get(0, &path).await;
            let page = page.as_array().unwrap();
            let Some(last) = page.last() else { break };
            path = format!("/broken?before_id={}", last["id"]);
            waiting.extend(page.iter().map(|row| {
                (
                    row["id"].as_i64().unwrap(),
                    row["left_qty"].as_i64().unwrap(),
                )
            }));
        }
        let expected: Vec<(i64, i64)> = model
            .broken
            .iter()
            .rev()
            .filter(|b| b.left > 0)
            .map(|b| (b.id, b.left))
            .collect();
        assert_eq!(waiting, expected, "broken goods waiting");
    }

    fn check_stock(&self, model: &Model) {
        let rows: Vec<(i64, i64, i64, i64, Vec<i64>)> = self.db.query(
            "SELECT shop_id, product_id, qty, value_cents, layers FROM stock",
            |row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)),
        );
        for (s, shop) in model.stock.iter().enumerate() {
            for (p, expected) in shop.iter().enumerate() {
                let found = rows
                    .iter()
                    .find(|row| (row.0, row.1) == (self.shops[s], self.products[p]));
                let total = found.map_or((0, 0), |row| (row.2, row.3));
                assert_eq!(total, expected.total(), "stock: shop {s} product {p}");
                let numbers = found.map_or(&[][..], |row| &row.4);
                let layers: Vec<Layer> = numbers.chunks(2).map(|two| (two[0], two[1])).collect();
                assert_eq!(layers, expected.layers, "layers: shop {s} product {p}");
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
            let (estimated, unknown) = model.presumed_costs(s);
            let row = json!({ "estimated_cost_cents": estimated, "unknown_cost_cents": unknown,
                "shop_id": self.shops[s], "net_sales_cents": net,
                "cost_of_goods_cents": t.cost, "gross_profit_cents": net - t.cost,
                "expenses_cents": expenses, "stock_count_changes_cents": t.counts,
                "cost_corrections_cents": t.corrections,
                "supplier_returns_cents": t.supplier_returns,
                "net_profit_cents":
                    net - t.cost - expenses + t.counts + t.corrections + t.supplier_returns,
                "received_from_suppliers_cents": model.received_from_suppliers(s),
                "net_received_cents": t.received - t.refunded,
                "paid_to_suppliers_cents": model.paid_to_suppliers(s),
                "freight_paid_cents": model.freight_paid(s) });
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

    /// Every code's prices, and which of a packing code's are its own.
    async fn check_prices(&self, model: &Model) {
        for (p, id) in self.products.iter().enumerate() {
            let shown = self.get(0, &format!("/products/{id}")).await;
            let prices: serde_json::Map<String, Value> = (1..=3)
                .filter_map(|level| {
                    let price = model.list_price(p, level)?;
                    Some((level.to_string(), price.into()))
                })
                .collect();
            assert_eq!(shown["prices"], Value::from(prices), "prices: product {p}");
            if model.links[p].is_some() {
                let own: Vec<usize> = (1..=3)
                    .filter(|level| model.own[p][level - 1].is_some())
                    .collect();
                assert_eq!(shown["own_prices"], json!(own), "own prices: product {p}");
            }
        }
        self.check_costs(model).await;
    }

    /// What one sale unit of each code cost in its newest purchase in any shop, with discounts,
    /// free goods and transport, over the pieces that its goods became. Which purchase tells the
    /// cost of a code whose goods became pieces of another is not said.
    async fn check_costs(&self, model: &Model) {
        let list = self.get(0, "/price-list").await;
        for (p, id) in self.products.iter().enumerate() {
            let (stock, units) = model.stock_of(p);
            let shares = |line: &Bought| model.stock_of(line.product).0 == stock;
            let live = model.purchases.iter().rev().filter(|b| !b.voided);
            let mut live = live.filter(|b| b.lines.iter().any(shares));
            let Some(newest) = live.next() else { continue };
            let entered: Vec<i64> = newest.lines.iter().map(|l| l.units * l.per).collect();
            let freights = split(newest.freight, &entered);
            let (mut pieces, mut goods, mut freight) = (0, 0, 0);
            let mut elsewhere = false;
            for (i, line) in newest.lines.iter().enumerate().filter(|l| shares(l.1)) {
                let place = model.place(line.stock, line.since, false);
                elsewhere |= place.again || place.code != stock;
                pieces += entered[i] * place.units;
                goods += line.net;
                freight += freights[i];
            }
            if elsewhere {
                continue;
            }
            let mut products = list["products"].as_array().unwrap().iter();
            let shown = products.find(|row| row["id"] == *id).unwrap();
            let expected = json!({ "purchase_cents": goods * units / pieces,
                "total_cents": (goods + freight) * units / pieces, "date": model.today });
            assert_subset(&expected, &shown["cost"]);
        }
    }

    /// One sale as the server shows it.
    async fn check_sale(&self, model: &Model, index: usize) {
        let sale = &model.sales[index];
        let shown = self.get(sale.shop, &format!("/sales/{}", sale.id)).await;
        let lines: i64 = sale.lines.iter().map(|line| line.amount).sum();
        // A debt from before has no lines, and its whole total stands before discounts.
        let subtotal = if sale.old.is_some() {
            sale.total
        } else {
            lines
        };
        let expected = json!({ "subtotal_cents": subtotal, "discount_cents": sale.discount,
            "total_cents": sale.total, "returned_cents": sale.returned,
            "paid_cents": sale.paid, "credited_cents": sale.credited,
            "from_ahead_cents": sale.ahead,
            "due_cents": sale.due(), "number": sale.number,
            "date": model.date_of(index), "old_debt": sale.old.is_some() });
        assert_subset(&expected, &shown);
        assert_eq!(
            shown["lines"].as_array().map(Vec::len),
            Some(sale.lines.len()),
            "{shown}"
        );
        // The returns that took something off it.
        let mut credits: Vec<&Value> = shown["credits"]
            .as_array()
            .expect("credits")
            .iter()
            .collect();
        credits.sort_by_key(|c| c["return_id"].as_i64());
        let expected: Vec<Value> = model
            .returns
            .iter()
            .flat_map(|back| {
                let these = back.credits.iter().filter(|c| c.0 == index);
                these.map(|c| {
                    json!({ "return_id": back.id, "number": back.number,
                        "date": model.today, "amount_cents": c.1 })
                })
            })
            .collect();
        assert_subset(&Value::from(expected), &json!(credits));
        let mut paid: Vec<(i64, i64, Option<i64>)> = shown["payments"]
            .as_array()
            .expect("payments")
            .iter()
            .map(|p| {
                let number = |name: &str| p[name].as_i64().unwrap();
                let whole = p["receipt_cents"].as_i64();
                (number("method_id"), number("amount_cents"), whole)
            })
            .collect();
        paid.sort_unstable();
        // With each part comes what the whole payment was.
        let mut expected: Vec<(i64, i64, Option<i64>)> = model
            .receipts
            .iter()
            .filter(|r| !r.voided)
            .flat_map(|r| {
                let these = r.parts.iter().filter(|part| part.0 == index);
                these.map(|part| (self.methods[r.method], part.1, Some(r.amount())))
            })
            .collect();
        expected.sort_unstable();
        assert_eq!(paid, expected, "payments of sale {}", sale.id);
        for (i, line) in sale.lines.iter().enumerate() {
            assert_eq!(
                shown["lines"][i]["returned_qty"], line.returned,
                "sale {}",
                sale.id
            );
            assert_eq!(
                shown["lines"][i].get("price_level"),
                Some(&json!(line.level)),
                "sale {}",
                sale.id
            );
            let refundable = line.refundable();
            let expected = json!({ "product_id": self.products[line.product],
                "amount_cents": line.amount, "discount_cents": line.discount,
                "voucher_discount_cents": line.share, "refundable_cents": refundable,
                "foc": line.foc });
            assert_subset(&expected, &shown["lines"][i]);
        }
    }

    /// What a return handed back or left with the shop, and which sales it came off.
    async fn check_return(&self, model: &Model, back: &Return) {
        let shown = self.get(back.shop, &format!("/returns/{}", back.id)).await;
        let credits: Vec<Value> = back
            .credits
            .iter()
            .map(|&(i, amount)| model.went_to(i, amount))
            .collect();
        let expected = json!({ "refund_cents": back.refund, "ahead_cents": back.kept,
            "credits": credits });
        assert_subset(&expected, &shown);
    }

    /// Every return a shop took today is in its list once, with what it handed back and what it
    /// left with the shop.
    async fn check_return_list(&self, model: &Model, shop: usize) {
        let mut listed: Vec<Value> = Vec::new();
        let mut path = "/returns".to_owned();
        loop {
            let page = self.get(shop, &path).await;
            let page = page.as_array().expect("returns");
            let Some(last) = page.last() else { break };
            path = format!("/returns?before_id={}", last["id"]);
            listed.extend(page.iter().cloned());
            assert!(listed.len() <= model.returns.len(), "too many: {listed:?}");
        }
        for back in model.returns.iter().filter(|back| back.shop == shop) {
            let rows: Vec<&Value> = listed.iter().filter(|r| r["id"] == back.id).collect();
            assert_eq!(rows.len(), 1, "return {}: {listed:?}", back.id);
            let expected = json!({ "number": back.number, "total_cents": back.value,
                "refund_cents": back.refund, "ahead_cents": back.kept });
            assert_subset(&expected, rows[0]);
        }
    }

    /// What anybody who sees a correction is told of it. `by` is who looks.
    fn shown_wish(&self, model: &Model, index: usize, by: Sender) -> Value {
        let wish = &model.wishes[index];
        let sale = &model.sales[wish.asked.sale];
        let name = |by: Sender| by.name(sale.shop);
        let mut shown = json!({ "id": wish.id, "sale_id": sale.id, "sale_number": sale.number,
            "sale_date": model.today, "shop": (["A", "B", "C"][sale.shop]),
            "customer": sale.customer.map(|who| CUSTOMER_NAMES[who]),
            "asked_by": name(wish.asked.by), "mine": wish.asked.by == by,
            "reason": wish.asked.reason, "status": wish.status,
            "answered_by": wish.answered_by.map(name) });
        if let Some(note) = wish.asked.note {
            shown["note"] = note.into();
        }
        if let Some(answer) = wish.answer {
            shown["answer"] = answer.into();
        }
        if let Some(back) = wish.back.map(|back| &model.returns[back]) {
            shown["return_id"] = back.id.into();
            shown["return_number"] = back.number.clone().into();
            shown["returned_cents"] = back.value.into();
            shown["refund_cents"] = back.refund.into();
            shown["ahead_cents"] = back.kept.into();
        }
        if let Some(sold) = wish.sold.map(|sold| &model.sales[sold]) {
            shown["new_sale_id"] = sold.id.into();
            shown["new_sale_number"] = sold.number.clone().into();
            shown["sold_cents"] = sold.total.into();
            // What is paid or voided later does not change it.
            shown["paid_cents"] = wish.asked.more.as_ref().map(|more| more.paid).into();
        }
        shown
    }

    /// One correction, with the sale before and after, and what approving it would do now. Which
    /// shop somebody is signed in to makes no difference.
    async fn check_wish(&self, model: &Model, index: usize) {
        let wish = &model.wishes[index];
        let sale = &model.sales[wish.asked.sale];
        let viewers = [Sender::Owner, FIXER, ASKER, CLERK].into_iter().enumerate();
        for (v, by) in viewers {
            let shops = if by == CLERK { CLERK_SHOPS } else { SHOPS };
            let call = Call {
                method: "GET",
                shop: (index + v) % shops,
                path: format!("/corrections/{}", wish.id),
                key: String::new(),
                body: Value::Null,
                sender: by,
            };
            let (status, shown) = self.post(&call).await;
            if by == ASKER && wish.asked.by != ASKER || sale.shop >= shops {
                assert!(matches!(status, 403 | 404), "{status} {shown}");
                continue;
            }
            assert_eq!(status, 200, "{shown}");
            assert_subset(&self.shown_wish(model, index, by), &shown);
            let lines = sale.lines.iter().enumerate().map(|(i, line)| {
                let qty = line.qty - wish.returned[i];
                let less = wish.asked.less.iter().find(|l| l.0 == i);
                json!({ "qty": qty, "new_qty": qty - less.map_or(0, |l| l.1) })
            });
            let lines: Vec<Value> = lines.collect();
            assert_subset(&lines.into(), &shown["lines"]);
            if wish.status == "open" && by != ASKER {
                let now = &shown["now"];
                // Which of several problems is told is not said.
                let mut problems = Vec::new();
                if model.has_moved(wish) {
                    problems.push("returned_changed");
                } else {
                    let (refund, kept) = model.refund_of_wish(wish).unzip();
                    assert_eq!(now["refund_cents"], json!(refund), "{shown}");
                    assert_eq!(now["ahead_cents"], json!(kept), "{shown}");
                }
                let told = ["refund_cents", "ahead_cents"].map(|name| now.get(name));
                assert!(told.iter().all(Option::is_some), "{shown}");
                let null = told.map(|value| value.unwrap().is_null());
                assert_eq!(null[0], null[1], "{shown}");
                if model.repacked(wish).is_some() {
                    problems.push("pack_changed");
                }
                let typed = model.typed(wish);
                if by == CLERK && typed == Typed::NeedsRight {
                    problems.push("forbidden");
                }
                let told = now["problem"].as_str();
                let unsaid = by == CLERK && typed == Typed::Unsaid && told == Some("forbidden");
                assert!(
                    unsaid || told.map_or(problems.is_empty(), |told| problems.contains(&told)),
                    "{by:?}: {problems:?}: {shown}"
                );
                match told {
                    Some("forbidden") => assert_eq!(now["right"], "can_type_prices", "{shown}"),
                    Some("pack_changed") => {
                        assert_eq!(
                            now["product_id"],
                            json!(self.repacked_id(model, wish)),
                            "{shown}"
                        );
                    }
                    _ => {}
                }
                // This is of the moment when they asked, whatever the list says by now. With the
                // same price on several lines, which of them are too many is not said.
                let asked = model.typed_at(wish, false);
                if wish.asked.more.is_some() && asked != Typed::Unsaid {
                    let lines = shown["more"]["lines"].as_array().expect("lines of more");
                    let listed = lines.iter().all(|line| line["listed"] == true);
                    assert_eq!(listed, asked == Typed::Fine, "{shown}");
                }
            } else {
                assert_eq!(shown["now"], Value::Null, "{shown}");
            }
        }
        // The new sale is of who asked.
        if let Some(sold) = wish.sold {
            let sold = &model.sales[sold];
            let shown = self.get(sold.shop, &format!("/sales/{}", sold.id)).await;
            assert_eq!(shown["sold_by"], wish.asked.by.name(sold.shop), "{shown}");
        }
    }

    fn repacked_id(&self, model: &Model, wish: &Wish) -> Option<i64> {
        model.repacked(wish).map(|code| self.products[code])
    }

    /// All that a correction changed when it was approved.
    async fn check_approved(&self, model: &Model, index: usize, seen: &mut Seen) {
        let wish = &model.wishes[index];
        self.check_sale(model, wish.asked.sale).await;
        if let Some(back) = wish.back {
            self.check_return(model, &model.returns[back]).await;
        }
        if let Some(sold) = wish.sold {
            self.check_sale(model, sold).await;
        }
        let own = wish.asked.sale;
        if let Some(order) = model.orders.iter().position(|o| o.sales.contains(&own)) {
            self.check_order(model, order, seen).await;
        }
        let shop = model.sales[own].shop;
        self.check_missed(model, shop, None, seen).await;
        self.check_lost(model).await;
        // The owner is told that something was undone.
        let newest = self.get(0, "/activity").await[0].clone();
        assert_eq!(newest["shop_id"], self.shops[shop], "{newest}");
        assert_eq!(newest["username"], wish.answered_by.unwrap().name(shop));
        let why = newest["unusual"].as_array();
        let undone = why.is_some_and(|why| why.contains(&json!("undone")));
        assert!(undone, "{newest}");
    }

    /// The corrections that each person is shown, newest first: all that wait, those of one
    /// sale, and with `all` every one of each shop.
    async fn check_wishes(&self, model: &Model, all: bool) {
        type Fits = Box<dyn Fn(&Wish) -> bool>;
        let mut asked: Vec<(String, Fits)> =
            vec![("open=true".into(), Box::new(|w| w.status == "open"))];
        if let Some(sale) = model.wishes.last().map(|w| w.asked.sale) {
            let path = format!("sale_id={}", model.sales[sale].id);
            asked.push((path, Box::new(move |w| w.asked.sale == sale)));
        }
        if all {
            asked.push(("".into(), Box::new(|_| true)));
            for (s, id) in self.shops.iter().enumerate() {
                let shops: Vec<usize> = model.sales.iter().map(|sale| sale.shop).collect();
                let fits = move |w: &Wish| shops[w.asked.sale] == s;
                asked.push((format!("shop_id={id}"), Box::new(fits)));
            }
        }
        for (filter, fits) in &asked {
            // Who can answer sees those of every shop where they work, others only their own.
            // Which shop they signed in to makes no difference.
            let askers = (0..SHOPS).map(|shop| (ASKER, shop));
            let others = [(Sender::Owner, 0), (FIXER, 0), (CLERK, 0), (CLERK, 1)];
            for (by, shop) in others.into_iter().chain(askers) {
                // What is said of a shop where somebody does not work is not said.
                if by == CLERK && *filter == format!("shop_id={}", self.shops[CLERK_SHOPS]) {
                    continue;
                }
                let mut listed: Vec<Value> = Vec::new();
                loop {
                    let before = listed
                        .last()
                        .map_or(String::new(), |row| format!("&before_id={}", row["id"]));
                    let call = Call {
                        method: "GET",
                        shop,
                        path: format!("/corrections?{filter}{before}"),
                        key: String::new(),
                        body: Value::Null,
                        sender: by,
                    };
                    let (status, page) = self.post(&call).await;
                    assert_eq!(status, 200, "{}: {page}", call.path);
                    let page = page.as_array().expect("corrections");
                    listed.extend(page.iter().cloned());
                    if page.len() < 100 {
                        break;
                    }
                }
                let sees = |w: &Wish| match by {
                    ASKER => w.asked.by == ASKER,
                    CLERK => model.sales[w.asked.sale].shop < CLERK_SHOPS,
                    _ => true,
                };
                let expected: Vec<Value> = (0..model.wishes.len())
                    .rev()
                    .filter(|&i| fits(&model.wishes[i]) && sees(&model.wishes[i]))
                    .map(|i| self.shown_wish(model, i, by))
                    .collect();
                assert_subset(&Value::from(expected), &Value::from(listed));
            }
        }
    }

    /// Goods that corrections say were not found, until they are counted.
    async fn check_lost(&self, model: &Model) {
        for (s, &shop) in self.shops.iter().enumerate() {
            let (mut expected, mut unsaid) = (Vec::new(), BTreeSet::new());
            for (p, &id) in self.products.iter().enumerate() {
                let these = model.lost.iter().filter(|l| (l.shop, l.product) == (s, p));
                if these.clone().any(|l| l.relinked) {
                    unsaid.insert(id);
                    continue;
                }
                let qty: i64 = these.clone().map(|l| l.qty).sum();
                let wishes: BTreeSet<usize> = these.clone().map(|l| l.wish).collect();
                if qty > 0 {
                    expected.push((id, qty, (wishes.len() as i64, these.count() as i64)));
                }
            }
            expected.sort_unstable();
            let path = format!("/not-found-goods?shop_id={shop}");
            let shown = self.get(s, &path).await;
            let rows = shown.as_array().expect("goods").iter();
            let mut found: Vec<_> = rows
                .map(|row| {
                    let number = |name: &str| row[name].as_i64().expect(name);
                    assert_eq!(number("shop_id"), shop, "{row}");
                    let (id, times) = (number("product_id"), number("times"));
                    // Whether two lines of one correction count as one time or two is not said.
                    let of_it = expected.iter().find(|e| e.0 == id).map(|e| e.2);
                    let of_it = of_it.filter(|&(least, most)| (least..=most).contains(&times));
                    (id, number("qty"), of_it.unwrap_or((times, times)))
                })
                .collect();
            found.retain(|row| !unsaid.contains(&row.0));
            found.sort_unstable();
            assert_eq!(found, expected, "not found in shop {s}: {shown}");
        }
    }

    /// Before a correction is approved, the clerk tries where that takes the right to type prices
    /// or is about a shop where they do not work. `expected` is what somebody with the right gets.
    async fn try_clerk(
        &self,
        model: &Model,
        index: usize,
        call: &Call,
        expected: &Outcome,
        seen: &mut Seen,
    ) {
        let wish = &model.wishes[index];
        let away = model.sales[wish.asked.sale].shop >= CLERK_SHOPS;
        if wish.status != "open" || (!away && model.typed(wish) != Typed::NeedsRight) {
            return;
        }
        let mut tried = call.clone();
        tried.key.push_str("-clerk");
        (tried.sender, tried.shop) = (CLERK, call.shop % CLERK_SHOPS);
        let (status, body) = self.post(&tried).await;
        let code = body["error"].as_str().unwrap_or_default();
        if away {
            let fits = matches!((status, code), (403, "forbidden") | (404, "not_found"));
            assert!(fits, "correction of another shop approved: {status} {body}");
            seen.insert(("correction of another shop approved", false));
            return;
        }
        // Which of several broken rules is told first is not said.
        if expected.as_ref().is_err_and(|codes| codes.contains(&code)) {
            return;
        }
        assert_eq!(code, "price_not_allowed", "typed price: {status} {body}");
        seen.insert(("correction at a typed price without the right", false));
        if model.at_price_of_other_goods(wish) {
            seen.insert(("correction at the price of what a code held before", false));
        }
    }

    /// Before a correction is answered, somebody who may not do it tries.
    async fn try_answer(
        &self,
        model: &Model,
        op: &Op,
        call: &Call,
        rng: &mut Rng,
        seen: &mut Seen,
    ) {
        let (index, by, name) = match op {
            Op::Approve(index, ..) => (*index, ASKER, "correction approved without the right"),
            Op::Refuse(index, ..) => (*index, ASKER, "correction refused without the right"),
            Op::Withdraw(index) => {
                let others = [Sender::Owner, ASKER, FIXER];
                let others = others.map(|by| (by != model.wishes[*index].asked.by).then_some(by));
                let by = others.into_iter().flatten().nth(rng.below(2)).unwrap();
                (*index, by, "correction withdrawn by somebody else")
            }
            _ => return,
        };
        let mut tried = call.clone();
        tried.key.push_str("-other");
        tried.sender = by;
        let (status, body) = self.post(&tried).await;
        let code = body["error"].as_str().unwrap_or_default();
        let answered = model.wishes[index].status != "open" && code == "already_answered";
        assert!(
            matches!((status, code), (403, "forbidden") | (404, "not_found")) || answered,
            "{name}: {status} {body}"
        );
        if !answered {
            seen.insert((name, false));
        }
    }

    /// Everybody sees which shops take goods back without a voucher.
    async fn check_switches(&self, model: &Model) {
        let tokens = [&self.tokens[0], &self.staff[0], &self.helpers[0][1]];
        for token in tokens {
            let (status, shown) = self.send("GET", "/shops", token, None).await;
            assert_eq!(status, 200, "GET /shops: {shown}");
            for row in shown.as_array().expect("shops") {
                let shop = self.shops.iter().position(|&id| row["id"] == id).unwrap();
                assert_eq!(
                    row["returns_without_voucher"], model.without_voucher[shop],
                    "switch of shop {shop}: {row}"
                );
            }
        }
        let all = self.get(0, "/shops").await;
        assert_eq!(all.as_array().map(Vec::len), Some(SHOPS), "{all}");
    }

    /// Now and then the owner lets a shop take goods back without a voucher, or stops it.
    async fn turn_switch(
        &self,
        model: &mut Model,
        rng: &mut Rng,
        key: String,
        posted: &[(Call, Value, bool)],
        seen: &mut Seen,
    ) {
        if !rng.chance(8) {
            return;
        }
        let shop = rng.below(SHOPS);
        let on = rng.chance(50);
        let (strict, takes_all) = (model.strict[shop], model.takes_all[shop]);
        let uses_prices = model.uses_customer_prices[shop];
        let mut body = shop_body(model, shop, strict, takes_all, uses_prices);
        body["returns_without_voucher"] = on.into();
        let mut call = Call {
            method: "PUT",
            shop,
            path: format!("/shops/{}", self.shops[shop]),
            key,
            body,
            sender: Sender::Helper(rng.below(HELPERS.len())),
        };
        self.say_version(&mut call).await;
        let (status, answer) = self.post(&call).await;
        assert_eq!((status, &answer["error"]), (403, &json!("forbidden")));
        self.check_switches(model).await;
        call.sender = Sender::Owner;
        let (status, answer) = self.post(&call).await;
        assert_eq!(status, 200, "switch of shop {shop} to {on}: {answer}");
        if model.without_voucher[shop] != on {
            seen.insert(("returns without a voucher switched", on));
        }
        model.without_voucher[shop] = on;
        self.check_switches(model).await;
        // What was saved while it was on is still answered when it is sent again.
        let by_switch = posted.iter().rev().find(|(call, _, _)| {
            let Sender::Helper(h) = call.sender else {
                return false;
            };
            call.shop == shop && !model.may_take_loose(shop, &HELPERS[h])
        });
        if let Some((call, answer, _)) = by_switch {
            let again = self.post(call).await;
            assert_eq!(again, (200, answer.clone()), "saved return sent again");
            seen.insert(("return sent again after the switch went off", true));
        }
    }

    /// Before a return without a voucher is saved, everybody who may not take it tries. Then
    /// somebody who may, or the owner, is made its sender. `expected` is the owner's outcome.
    async fn try_loose(
        &self,
        model: &Model,
        lines: &[(usize, i64, i64, bool)],
        expected: &Outcome,
        call: &mut Call,
        rng: &mut Rng,
        seen: &mut Seen,
    ) {
        let asked = model.asked(lines);
        let mut may = Vec::new();
        for (h, helper) in HELPERS.iter().enumerate() {
            let allowed = model.may_take_loose(call.shop, helper);
            if allowed && asked != Asked::Above {
                may.push(h);
                continue;
            }
            let mut tried = call.clone();
            tried.sender = Sender::Helper(h);
            tried.key.push_str(&format!("-{h}"));
            let (status, body) = self.post(&tried).await;
            let code = body["error"].as_str().unwrap_or_default();
            if allowed {
                // Which of several broken rules is told first is not said.
                let also = expected.as_ref().is_err_and(|codes| codes.contains(&code));
                assert!(
                    (400..500).contains(&status) && (code == "price_not_allowed" || also),
                    "{} above the price list: {status} {body}",
                    helper.name
                );
                if code == "price_not_allowed" {
                    seen.insert(("return without a voucher above the price list", false));
                }
            } else {
                assert_eq!(
                    (status, code),
                    (403, "forbidden"),
                    "{} with the switch {}: {body}",
                    helper.name,
                    model.without_voucher[call.shop]
                );
                seen.insert((helper.did, false));
            }
        }
        self.check_stock(model);
        self.check_debts(model);
        if asked == Asked::Within && rng.chance(85) {
            call.sender = Sender::Helper(rng.pick(&may));
        }
    }

    /// The owner is told of every return without a voucher, and of no other in that way.
    async fn check_activity(&self, model: &Model) {
        for (filter, only_loose) in [("kind=return", false), ("unusual=without_voucher", true)] {
            let mut lines: Vec<Value> = Vec::new();
            loop {
                let before = lines.last().map_or(String::new(), |line: &Value| {
                    format!("&before_id={}", line["id"])
                });
                let page = self.get(0, &format!("/activity?{filter}{before}")).await;
                let page = page.as_array().expect("lines");
                lines.extend(page.iter().cloned());
                if page.len() < 100 {
                    break;
                }
            }
            let wanted = model.returns.iter();
            // A correction leaves one line for all that it does.
            let wanted = wanted.filter(|r| (r.loose || !only_loose) && !r.corrects);
            assert_eq!(lines.len(), wanted.clone().count(), "lines of {filter}");
            for back in wanted {
                let mut of_it = lines.iter().filter(|line| line["ref_id"] == back.id);
                let line = of_it
                    .next()
                    .unwrap_or_else(|| panic!("no line of {}", back.id));
                assert!(of_it.next().is_none(), "two lines of return {}", back.id);
                let marked = line["unusual"]
                    .as_array()
                    .is_some_and(|why| why.contains(&json!("without_voucher")));
                assert_eq!(marked, back.loose, "{line}");
                assert_eq!(line["kind"], "return", "{line}");
                assert_eq!(line["shop_id"], self.shops[back.shop], "{line}");
                assert_eq!(line["amount_cents"], back.value, "{line}");
                assert_eq!(line["username"], back.by.name(back.shop), "{line}");
                if back.loose {
                    assert_eq!(line["detail"]["refund_cents"], back.refund, "{line}");
                    assert_eq!(line["detail"]["without_voucher"], true, "{line}");
                    // Only said if money was left with the shop.
                    let kept = line["detail"]["ahead_cents"].as_i64();
                    assert_eq!(kept.unwrap_or(0), back.kept, "{line}");
                    let about = back.customer.map(|who| CUSTOMER_NAMES[who]);
                    assert_eq!(line["about"], json!(about), "{line}");
                }
            }
        }
    }

    /// Every sale's money, straight from the table, as it is quick.
    fn check_debts(&self, model: &Model) {
        let found: Vec<[i64; 5]> = self.db.query(
            "SELECT id, returned_cents, paid_cents, credited_cents, total_cents FROM sales
             ORDER BY id",
            |row| std::array::from_fn(|i| row.get(i)),
        );
        let expected: Vec<[i64; 5]> = model
            .sales
            .iter()
            .map(|s| [s.id, s.returned, s.paid, s.credited, s.total])
            .collect();
        assert_eq!(
            found, expected,
            "returned, paid, credited and total of the sales"
        );
    }

    /// What every customer has with every shop, what made it so, and the report of all of it.
    async fn check_ahead(&self, model: &Model) {
        let mut expected = Vec::new();
        for (s, &shop) in self.shops.iter().enumerate() {
            for (who, &customer) in self.customers.iter().enumerate() {
                let has = model.ahead[s][who];
                assert!(has >= 0, "money ahead below zero: shop {s} customer {who}");
                assert!(
                    has == 0 || model.own_debts(s, who).is_empty(),
                    "the model has money ahead beside a debt: shop {s} customer {who}"
                );
                let shown = self.get(s, &format!("/customers/{customer}/ahead")).await;
                assert_eq!(
                    shown["ahead_cents"], has,
                    "shop {s} customer {who}: {shown}"
                );
                // Also who has nothing left of what was there from before, as the amount to correct
                // is read here.
                if has > 0 || model.from_before[s][who] > 0 {
                    expected.push(
                        json!({ "customer_id": customer, "customer": CUSTOMER_NAMES[who],
                        "phone": (["09111111", "09222222"][who]), "shop_id": shop,
                        "shop": (["A", "B", "C"][s]), "ahead_cents": has,
                        "from_before_cents": model.from_before[s][who] }),
                    );
                }
                let moves = shown["moves"].as_array().expect("moves");
                // Only the newest 100 are shown.
                if moves.len() >= 100 {
                    continue;
                }
                // One for each voucher that stands. What was undone is no longer there.
                let mut found: BTreeMap<(String, String), i64> = BTreeMap::new();
                for step in moves {
                    let kind = step["kind"].as_str().expect("kind");
                    let number = match kind {
                        "from_before" => "",
                        _ => step["number"].as_str().expect("number"),
                    };
                    let date = match kind {
                        "used" => {
                            let sale = model.sales.iter().position(|s| s.number == number);
                            Some(model.date_of(sale.expect("sale")))
                        }
                        // Which day that has is not said.
                        "from_before" => None,
                        _ => Some(model.today.as_str()),
                    };
                    assert!(step["date"].is_string(), "{step}");
                    assert!(date.is_none_or(|date| step["date"] == date), "{step}");
                    let amount = step["amount_cents"].as_i64().expect("amount_cents");
                    assert_ne!(amount, 0, "{step}");
                    let twice = found.insert((kind.into(), number.into()), amount);
                    assert!(twice.is_none(), "twice: {step}: {shown}");
                }
                assert_eq!(found.values().sum::<i64>(), has, "moves: {shown}");
                let mut made = vec![("from_before", "", model.from_before[s][who])];
                let receipts = model.receipts.iter().filter(|r| !r.voided);
                made.extend(
                    receipts
                        .filter(|r| (r.shop, r.who) == (s, Some(who)))
                        .map(|r| ("paid", r.number.as_str(), r.rest)),
                );
                let sales = model.sales.iter();
                made.extend(
                    sales
                        .filter(|sale| (sale.shop, sale.customer) == (s, Some(who)))
                        .map(|sale| ("used", sale.number.as_str(), -sale.ahead)),
                );
                let returns = model.returns.iter();
                made.extend(
                    returns
                        .filter(|r| (r.shop, r.customer) == (s, Some(who)))
                        .map(|r| ("returned", r.number.as_str(), r.kept)),
                );
                let back = model.paybacks.iter();
                made.extend(
                    back.filter(|b| (b.shop, b.who) == (s, who))
                        .map(|b| ("handed_back", b.number.as_str(), -b.amount)),
                );
                let made: BTreeMap<(String, String), i64> = made
                    .into_iter()
                    .filter(|step| step.2 != 0)
                    .map(|(kind, number, sum)| ((kind.into(), number.into()), sum))
                    .collect();
                assert_eq!(found, made, "moves of shop {s} customer {who}: {shown}");
            }
        }
        let shown = self.get(0, "/reports/ahead").await;
        let mut rows = shown.as_array().expect("rows").clone();
        let number = |row: &Value, name: &str| row[name].as_i64().expect(name);
        rows.sort_by_key(|row| (number(row, "shop_id"), number(row, "customer_id")));
        expected.sort_by_key(|row| (number(row, "shop_id"), number(row, "customer_id")));
        assert_subset(&Value::from(expected), &Value::from(rows));
    }

    /// What each shop is told a customer owes: as one sum, sale by sale, and in the list of
    /// customers, which counts only the shop's own sales.
    async fn check_customers(&self, model: &Model) {
        for shop in 0..SHOPS {
            for (who, name) in ["Someone", "Another"].into_iter().enumerate() {
                let id = self.customers[who];
                let owed = model.owed(shop, who);
                let due = self.get(shop, &format!("/customers/{id}/due")).await;
                assert_eq!(
                    due,
                    json!({ "due_cents": owed, "ahead_cents": model.ahead[shop][who] }),
                    "shop {shop} customer {who}"
                );
                let unpaid = self.get(shop, &format!("/customers/{id}/unpaid")).await;
                let expected: Vec<Value> = model
                    .debts(shop, who)
                    .into_iter()
                    .map(|i| {
                        let sale = &model.sales[i];
                        json!({ "id": sale.id, "number": sale.number, "date": model.date_of(i),
                            "due_cents": sale.due() })
                    })
                    .collect();
                assert_subset(&Value::from(expected), &unpaid);
                let found = self
                    .get(shop, &format!("/parties/customers?q={name}"))
                    .await;
                let own: i64 = model
                    .sales
                    .iter()
                    .filter(|s| s.shop == shop && s.customer == Some(who))
                    .map(Sale::due)
                    .sum();
                assert_eq!(found[0]["due_cents"], own, "shop {shop}: {found}");
            }
        }
    }

    /// The report of who owes what: one row for each customer and shop.
    async fn check_debt_report(&self, model: &Model) {
        let shown = self.get(0, "/reports/debts").await;
        let mut expected = Vec::new();
        for shop in 0..SHOPS {
            for who in 0..CUSTOMERS {
                let owing: Vec<usize> = (0..model.sales.len())
                    .filter(|&i| {
                        let sale = &model.sales[i];
                        sale.shop == shop && sale.customer == Some(who) && sale.due() > 0
                    })
                    .collect();
                let Some(oldest) = owing.iter().map(|&i| model.date_of(i)).min() else {
                    continue;
                };
                let due: i64 = owing.iter().map(|&i| model.sales[i].due()).sum();
                expected.push((
                    self.shops[shop],
                    self.customers[who],
                    owing.len() as i64,
                    oldest.to_owned(),
                    due,
                ));
            }
        }
        let number = |row: &Value, name: &str| row[name].as_i64().expect(name);
        let mut found: Vec<_> = shown
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| {
                (
                    number(row, "shop_id"),
                    number(row, "customer_id"),
                    number(row, "vouchers"),
                    row["oldest"].as_str().expect("oldest").to_owned(),
                    number(row, "due_cents"),
                )
            })
            .collect();
        found.sort();
        expected.sort();
        assert_eq!(found, expected, "debts report: {shown}");
    }

    /// The list of a shop's sales of today, and of each day of debts from before.
    async fn check_sale_lists(&self, model: &Model) {
        for shop in 0..SHOPS {
            for date in OLD_DATES.into_iter().chain([model.today.as_str()]) {
                let first = format!("/sales?from={date}&to={date}&shop_id={}", self.shops[shop]);
                let mut path = first.clone();
                let mut listed = Vec::new();
                loop {
                    let page = self.get(shop, &path).await;
                    let page = page.as_array().expect("sales");
                    let Some(last) = page.last() else { break };
                    path = format!("{first}&before_id={}", last["id"]);
                    listed.extend(page.iter().cloned());
                }
                let expected: Vec<Value> = (0..model.sales.len())
                    .rev()
                    .filter(|&i| model.sales[i].shop == shop && model.date_of(i) == date)
                    .map(|i| {
                        let sale = &model.sales[i];
                        json!({ "id": sale.id, "number": sale.number, "date": date,
                            "total_cents": sale.total, "due_cents": sale.due(),
                            "old_debt": sale.old.is_some() })
                    })
                    .collect();
                assert_subset(&Value::from(expected), &Value::from(listed));
            }
        }
    }

    /// The report of what each voucher earned has no debts from before.
    async fn check_voucher_report(&self, model: &Model) {
        for (s, &shop) in self.shops.iter().enumerate() {
            let path =
                format!("/reports/sales-profit?from=2000-01-01&to=2100-01-01&shop_id={shop}");
            let shown = self.get(s, &path).await;
            let sales: Vec<&Sale> = model
                .sales
                .iter()
                .filter(|sale| sale.shop == s && sale.old.is_none())
                .collect();
            let sum = |of: fn(&Sale) -> i64| sales.iter().map(|sale| of(sale)).sum::<i64>();
            let totals = json!({ "vouchers": sales.len(), "total_cents": sum(|s| s.total),
                "paid_cents": sum(|s| s.paid), "due_cents": sum(Sale::due) });
            assert_subset(&totals, &shown["totals"]);
            let newest: Vec<Value> = sales
                .iter()
                .rev()
                .take(100)
                .map(|sale| {
                    // A line says how its cost was found only if nobody had entered one.
                    let line = |line: &Line| {
                        let is = |unknown| line.presumed.map(|p| p.unknown == unknown);
                        let is = |unknown| is(unknown).filter(|&is| is);
                        json!({ "id": line.id, "cost_cents": line.booked,
                            "cost_estimated": is(false), "cost_unknown": is(true) })
                    };
                    let lines: Vec<Value> = sale.lines.iter().map(line).collect();
                    json!({ "id": sale.id, "lines": lines })
                })
                .collect();
            assert_subset(&Value::from(newest), &shown["vouchers"]);
        }
    }

    /// When a customer bought a product in a shop: the lines of its code and of the codes that
    /// now share its stock, newest first.
    async fn check_history(&self, model: &Model, shop: usize, who: usize, product: usize) {
        let path = format!(
            "/customers/{}/products/{}",
            self.customers[who], self.products[product]
        );
        let shown = self.get(shop, &path).await;
        let mut rows = shown.as_array().expect("lines").clone();
        let number = |row: &Value, name: &str| row[name].as_i64().unwrap();
        assert!(
            rows.windows(2)
                .all(|two| number(&two[0], "sale_id") >= number(&two[1], "sale_id")),
            "newest first: {shown}"
        );
        // The order of the lines of one sale is not said.
        rows.sort_by_key(|row| (-number(row, "sale_id"), -number(row, "sale_line_id")));
        let base = model.stock_of(product).0;
        let mut expected = Vec::new();
        for sale in model.sales.iter().rev() {
            if sale.shop != shop || sale.customer != Some(who) {
                continue;
            }
            for line in sale.lines.iter().rev() {
                // Its code may share the stock now, or only have shared it when it was sold.
                if model.stock_of(line.product).0 != base && line.stock != base {
                    continue;
                }
                let refundable = line.refundable();
                expected.push(json!({ "sale_id": sale.id, "sale_line_id": line.id,
                    "number": sale.number, "date": model.today,
                    "product_id": self.products[line.product], "qty": line.qty,
                    "returned_qty": line.returned, "unit_price_cents": line.price,
                    "refundable_cents": refundable, "foc": line.foc }));
            }
        }
        expected.truncate(100);
        assert_subset(&Value::from(expected), &Value::from(rows));
    }

    /// Every payment a shop took today that stands is in its list once, whole.
    async fn check_receipts(&self, model: &Model, shop: usize) {
        let mut listed = Vec::new();
        let mut path = "/receipts".to_owned();
        loop {
            let page = self.get(shop, &path).await;
            let page = page.as_array().unwrap();
            let Some(last) = page.last() else { break };
            path = format!("/receipts?before_id={}", last["id"]);
            listed.extend(page.iter().cloned());
        }
        for receipt in model
            .receipts
            .iter()
            .filter(|r| r.shop == shop && !r.voided)
        {
            let rows: Vec<&Value> = listed.iter().filter(|r| r["id"] == receipt.id).collect();
            assert_eq!(rows.len(), 1, "receipt {}: {listed:?}", receipt.id);
            assert_eq!(rows[0]["amount_cents"], receipt.amount(), "{}", rows[0]);
            assert_eq!(rows[0]["ahead_cents"], receipt.rest, "{}", rows[0]);
            let who = receipt.who.map(|who| self.customers[who]);
            assert_eq!(rows[0]["customer_id"], json!(who), "{}", rows[0]);
            let number = |v: &Value, name: &str| v[name].as_i64().unwrap();
            // An empty list where all of it was paid ahead, as in the reply to the payment.
            let mut found: Vec<(i64, i64)> = rows[0]["sales"]
                .as_array()
                .unwrap_or_else(|| panic!("sales is not a list: {}", rows[0]))
                .iter()
                .map(|s| (number(s, "sale_id"), number(s, "amount_cents")))
                .collect();
            found.sort_unstable();
            let mut parts: Vec<(i64, i64)> = receipt
                .parts
                .iter()
                .map(|&(i, amount)| (model.sales[i].id, amount))
                .collect();
            parts.sort_unstable();
            assert_eq!(found, parts, "{}", rows[0]);
            let chosen = (!receipt.shared).then(|| model.sales[receipt.parts[0].0].id);
            assert_eq!(rows[0]["sale_id"], json!(chosen), "{}", rows[0]);
        }
    }

    async fn check_all(&self, model: &Model) {
        self.check_door(model).await;
        let mut seen = Seen::new();
        for index in 0..model.orders.len() {
            self.check_order(model, index, &mut seen).await;
        }
        for shop in 0..SHOPS {
            self.check_missed(model, shop, None, &mut seen).await;
        }
        self.check_prices(model).await;
        for (p, id) in self.products.iter().enumerate() {
            for s in 0..SHOPS {
                let shown = self.get(s, &format!("/products/{id}")).await;
                assert_eq!(
                    shown["stock_here"],
                    model.on_hand(s, p),
                    "stock here: shop {s} product {p}"
                );
            }
            let rows = self.get(0, &format!("/products/{id}/stock")).await;
            for s in 0..SHOPS {
                assert_eq!(
                    rows[s]["unit_cost_cents"],
                    json!(model.unit_cost(p)),
                    "unit cost: shop {s} product {p}"
                );
                // How a packing code's quantity is listed by shop is not specified.
                if model.links[p].is_none() {
                    assert_eq!(
                        rows[s]["qty"],
                        model.stock[s][p].total().0,
                        "quantity: shop {s} product {p}"
                    );
                }
            }
        }
        for index in 0..model.sales.len() {
            self.check_sale(model, index).await;
        }
        for back in &model.returns {
            self.check_return(model, back).await;
        }
        for index in 0..model.wishes.len() {
            self.check_wish(model, index).await;
        }
        self.check_wishes(model, true).await;
        self.check_lost(model).await;
        self.check_customers(model).await;
        self.check_ahead(model).await;
        self.check_debt_report(model).await;
        self.check_old_debts(model).await;
        self.check_old_purchases(model).await;
        self.check_sale_lists(model).await;
        self.check_voucher_report(model).await;
        for shop in 0..SHOPS {
            self.check_receipts(model, shop).await;
            self.check_return_list(model, shop).await;
            for who in 0..CUSTOMERS {
                for product in 0..UNITS.len() {
                    self.check_history(model, shop, who, product).await;
                }
            }
        }
        for (s, t) in model.totals.iter().enumerate() {
            let expenses = model.expenses_of(s);
            let due: i64 = model
                .sales
                .iter()
                .filter(|sale| sale.shop == s && sale.old.is_none())
                .map(Sale::due)
                .sum();
            let net = t.sales - t.returns;
            let today = json!({ "vouchers": t.vouchers, "sales_cents": t.sales,
                "returns_cents": t.returns, "net_sales_cents": net,
                "received_cents": t.received, "refunded_cents": t.refunded,
                "net_received_cents": t.received - t.refunded, "due_from_today_cents": due,
                "expenses_cents": expenses,
                "paid_to_suppliers_cents": model.paid_to_suppliers(s),
                "freight_paid_cents": model.freight_paid(s),
                "received_from_suppliers_cents": model.received_from_suppliers(s) });
            assert_subset(&today, &self.get(s, "/reports/today").await);
            // Staff see the transport where they see what went to suppliers.
            let (_, seen) = self
                .send("GET", "/reports/today", &self.staff[s], None)
                .await;
            let shown = |field| seen.get(field).is_some();
            assert_eq!(
                shown("freight_paid_cents"),
                shown("paid_to_suppliers_cents"),
                "{seen}"
            );
        }
        for transfer in &model.transfers {
            self.check_transfer(transfer).await;
        }
        self.check_owed_and_broken(model).await;
        self.check_purchase_lists(model).await;
        self.check_old_purchases(model).await;
        self.check_suppliers(model).await;
        self.check_profit(model).await;
        self.check_drawers(model).await;
        self.check_switches(model).await;
        self.check_activity(model).await;
        self.check_books();
    }

    /// What the owner and the staff see of today's drawer in every shop.
    async fn check_drawers(&self, model: &Model) {
        let money = model.money();
        for (s, &shop) in self.shops.iter().enumerate() {
            let path = format!("/cash-day?date={}&shop_id={shop}", self.today);
            let shown = self.get(s, &path).await;
            assert_subset(&model.day_view(s, false), &shown);
            let methods = shown["methods"].as_array().expect("methods");
            for (m, &id) in self.methods.iter().enumerate() {
                let found = methods.iter().find(|row| row["id"] == id);
                let of_method = money
                    .iter()
                    .filter(|e| (e.shop, e.day, e.method) == (s, TODAY, m));
                // The report names what went out, so only the total and the moves are signed.
                let mut total = 0;
                for (flow, field) in FLOWS {
                    let these = of_method.clone().filter(|e| e.flow == flow);
                    let sum: i64 = these.map(|e| e.amount).sum();
                    total += sum;
                    let came_in = matches!(flow, Flow::Received | Flow::Moved | Flow::Returned);
                    let out = !came_in;
                    let expected = if out { -sum } else { sum };
                    let value = found.map_or(json!(0), |row| row[field].clone());
                    assert_eq!(value, expected, "shop {s} method {m} {field}: {shown}");
                }
                let value = found.map_or(json!(0), |row| row["total_cents"].clone());
                assert_eq!(value, total, "shop {s} method {m} total_cents: {shown}");
            }
            for row in methods {
                assert!(self.methods.iter().any(|&id| row["id"] == id), "{shown}");
            }

            let (status, seen) = self.send("GET", &path, &self.staff[s], None).await;
            assert_eq!(status, 200, "staff GET {path}: {seen}");
            assert_subset(&model.day_view(s, true), &seen);
            assert_blind(&seen);

            let path = format!("/cash-days?from={0}&to={0}&shop_id={shop}", self.today);
            let days = self.get(0, &path).await;
            let status = model.day_status(s);
            let rows = days.as_array().expect("days");
            // A day that was counted is listed. Whether another is, is not said.
            assert!(rows.len() <= 1, "{days}");
            if !model.counts[s].is_empty() {
                assert_eq!(rows.len(), 1, "counted day of shop {s} not listed: {days}");
            }
            match rows.first() {
                Some(row) => assert_eq!(row["status"], status, "shop {s}: {days}"),
                None => assert_eq!(status, "open", "shop {s}: {days}, but its day is {shown}"),
            }
        }
    }

    /// The server's own consistency check finds nothing wrong.
    fn check_books(&self) {
        assert_eq!(ops::check(&self.db.address).unwrap(), Vec::<String>::new());
    }
}

/// A shop as it is set up, with its switches.
fn shop_body(
    model: &Model,
    shop: usize,
    strict: bool,
    takes_all: bool,
    uses_prices: bool,
) -> Value {
    let code = ["A", "B", "C"][shop];
    json!({ "code": code, "name": code, "history_days": 1, "default_price_level": 1,
        "scan_asks_qty": true, "sell_without_stock": !strict,
        "takes_all_payments": takes_all, "uses_customer_prices": uses_prices,
        "cash_difference_cents": model.allowed[shop], "opening_cash_cents": model.opening[shop] })
}

/// What is told when a customer's debt from before is no longer as it was seen.
fn both_seen(sale: &Sale) -> Value {
    json!({ "seen_due_cents": sale.due(), "seen_total_cents": sale.total })
}

/// A value that is no longer right. Only stock can have been below zero.
fn other_than(seen: i64, signed: bool, rng: &mut Rng) -> i64 {
    let other = rng.pick(&[0, seen - 1, seen + 1, seen + 7]);
    if other == seen || (other < 0 && !signed) {
        seen + 1
    } else {
        other
    }
}

/// A reply to staff never tells what the drawer should hold, at any depth.
fn assert_blind(reply: &Value) {
    match reply {
        Value::Object(fields) => {
            for (name, value) in fields {
                assert!(
                    name != "expected_cents" && name != "difference_cents",
                    "staff were told {name}: {reply}"
                );
                assert_blind(value);
            }
        }
        Value::Array(items) => items.iter().for_each(assert_blind),
        _ => {}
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

/// A shop's purchase at one price, fully paid.
fn bought(product: usize, qty: i64, price: i64) -> Op {
    let item = Item {
        product,
        qty,
        price: Some(price),
        discount: None,
        foc: false,
        level: None,
    };
    Op::Purchase(Buying {
        supplier: 0,
        items: vec![item],
        voucher: None,
        freight: 0,
        paid: None,
        method: None,
        freight_method: None,
    })
}

/// Four of product 2 at 101, partly paid. New, it is paid into the wallet. As a correction of
/// the purchase at `index`, no method is named.
fn paid_by_wallet(index: Option<usize>, paid: i64) -> Op {
    let Op::Purchase(mut buying) = bought(2, 4, 101) else {
        unreachable!()
    };
    buying.paid = Some(paid);
    match index {
        None => {
            buying.method = Some(1);
            Op::Purchase(buying)
        }
        Some(index) => Op::Replace(index, Some("wrong"), buying),
    }
}

/// Four of product 2 with transport. New, the transport is paid from the bank. As a correction
/// of the purchase at `index`, no method is named for it.
fn freight_by_bank(index: Option<usize>) -> Op {
    let Op::Purchase(mut buying) = bought(2, 4, 101) else {
        unreachable!()
    };
    buying.freight = 100;
    match index {
        None => {
            buying.freight_method = Some(2);
            Op::Purchase(buying)
        }
        Some(index) => Op::Replace(index, Some("wrong"), buying),
    }
}

/// Goods for the first supplier, without their purchase.
fn without_purchase(product: usize, qty: i64) -> Op {
    Op::SendBack(Returning {
        purchase: None,
        supplier: Some(0),
        lines: vec![BackSent {
            line: 0,
            product,
            qty,
            sale_unit: false,
            price: Some(101),
            bare: false,
        }],
        received: None,
        method: None,
    })
}

/// A sale of product 2 on credit, at any price.
fn sold(qty: i64) -> Op {
    sold_of(2, qty)
}

fn sold_of(product: usize, qty: i64) -> Op {
    let item = Item {
        product,
        qty,
        price: Some(200),
        discount: None,
        foc: false,
        level: None,
    };
    Op::Sale(vec![item], None, None, 0, Some(0), Vec::new())
}

/// The model after these operations, each of them accepted.
fn after(steps: &[(usize, Op)]) -> Model {
    let mut model = starting_model(0);
    for (shop, op) in steps {
        model.apply(*shop, op).unwrap();
    }
    model
}

#[test]
fn a_sale_takes_the_oldest_layers_first() {
    let model = after(&[
        (0, bought(2, 10, 100)),
        (0, bought(2, 10, 150)),
        (0, sold(12)),
    ]);
    assert_eq!(model.sales[0].lines[0].cost, 1_300);
    assert_eq!(model.stock[0][2].layers, [(8, 1_200)]);
}

#[test]
fn layers_stay_separate_on_a_transfer() {
    let mut model = after(&[
        (0, bought(2, 10, 100)),
        (0, bought(2, 10, 150)),
        (0, Op::Transfer(1, vec![(2, 12, None)])),
        (1, Op::Count(0, vec![(2, 12)])),
    ]);
    assert_eq!(model.stock[1][2].layers, [(10, 1_000), (2, 300)]);
    model.apply(1, &sold(10)).unwrap();
    assert_eq!(model.sales[0].lines[0].cost, 1_000);
}

#[test]
fn goods_coming_in_cover_what_is_owed() {
    let model = after(&[
        (0, bought(2, 10, 100)),
        (0, sold(12)),
        (0, bought(2, 5, 130)),
    ]);
    assert_eq!(model.sales[0].lines[0].cost, 1_200);
    assert_eq!(model.totals[0].corrections, -60);
    assert_eq!(model.stock[0][2].layers, [(3, 390)]);
    assert_eq!(model.stock[0][2].owed, (0, 0));
}

/// Steps for goods sold before they came in that come back on their voucher, each with what
/// shop 1 then holds of product 4, worked out by hand. The shop has none of it at first, and none
/// of product 2. `sale` and `purchase` are the numbers of the next ones.
fn early_steps(sale: usize, purchase: usize) -> Vec<(Op, Layer)> {
    let back = |nth, qty| Op::Return(sale + nth, vec![(0, qty, false)], None, None, None, None);
    let broken = |nth, qty| Op::Return(sale + nth, vec![(0, qty, true)], None, None, None, None);
    let void = |nth| Op::VoidPurchase(purchase + nth);
    let mut thirds = bought(4, 3, 334);
    if let Op::Purchase(buying) = &mut thirds {
        buying.items[0].discount = Some(2);
    }
    vec![
        // Two of three are missing, and are then covered at 1200. The three cost 3400, so the
        // first two of them come back at 2266 and the last at 1134.
        (bought(4, 1, 1_000), (1, 1_000)),
        (sold_of(4, 3), (-2, -2_000)),
        (bought(4, 10, 1_200), (8, 9_600)),
        (back(0, 2), (10, 11_866)),
        (back(0, 1), (11, 13_000)),
        // Two sales with two missing each. One of the first comes back and cancels one. Of the
        // next two that come in, each sale gets one.
        (sold_of(4, 13), (-2, -2_400)),
        (sold_of(4, 2), (-4, -4_800)),
        (back(1, 1), (-3, -3_600)),
        (bought(4, 2, 1_500), (-1, -1_200)),
        // One of these cancels the last missing one, and the other comes back at 1500.
        (back(2, 2), (1, 1_500)),
        // The other 12 of the first sale cost 14500. A broken one counts among them.
        (back(1, 2), (3, 3_916)),
        (broken(1, 1), (3, 3_916)),
        (back(1, 1), (4, 5_124)),
        // Without the ten at 1200, the 13 were sold with 12 missing at 1000. Everything that came
        // back cancels some, but for the last one of the first sale, which was in stock.
        (void(1), (-6, -6_000)),
        // The 9 of that sale that are not cancelled cost 1000 + 2 * 1500 + 6 * 1100.
        (bought(4, 8, 1_100), (2, 2_200)),
        (back(1, 2), (4, 4_556)),
        (sold_of(4, 5), (-1, -1_100)),
        (back(3, 2), (1, 1_139)),
        // A void that has nothing to do with them leaves them as they are.
        (bought(4, 1, 900), (2, 2_039)),
        (void(4), (1, 1_139)),
        (sold_of(4, 1), (0, 0)),
        (back(4, 1), (1, 1_139)),
        // Without the eight at 1100, the last two sales lack all their pieces, at 1500 each. The
        // pieces that they cancel leave with their part of what all missing ones were taken to
        // cost: 2 of 9 for 11500, and 1 of 8 for 10445.
        (void(3), (-7, -9_140)),
        // The code becomes a pack of three while seven are missing: 4 of the first sale and 3 of
        // the third. The 21 pieces taken for them cost 8400, so the 3 get 3600. One of them comes
        // back as three pieces at 1200, and one as itself after the link is gone.
        (bought(2, 30, 400), (-7, -9_140)),
        (Op::Link(4, Some((2, 3))), (0, 0)),
        (back(3, 1), (0, 0)),
        (Op::Link(4, None), (0, 0)),
        (back(3, 1), (1, 1_200)),
        (bought(4, 2, 700), (3, 2_600)),
        (void(6), (1, 1_200)),
        // Three for 1000. The first sale lacks two of six, taken to cost 666, and the second all
        // of its six, at 2000. Of four that come back, two cancel and two cover the other sale.
        // Together they are four of the eight that are missing for 2666, so 1333 comes off. In
        // two steps it would be 666 and 666.
        (thirds, (4, 2_200)),
        (sold_of(4, 6), (-2, -666)),
        (sold_of(4, 6), (-8, -2_666)),
        (back(5, 4), (-4, -1_333)),
        // The same when a void plays it again.
        (bought(4, 1, 500), (-3, -1_000)),
        (void(8), (-4, -1_333)),
    ]
}

/// What goods sold before they came in can meet when they come back on their voucher.
const EARLY_RETURNS: [&str; 10] = [
    "return cancelling and covering missing pieces",
    "replayed return cancelling and covering missing pieces",
    "return cancelling missing pieces",
    "return partly cancelled and partly at the real cost",
    "return of pieces covered at another cost",
    "replayed return cancelling missing pieces",
    "replayed return partly cancelled and partly at the real cost",
    "replayed return of pieces covered at another cost",
    "replayed return cancelling pieces that were there at first",
    "return after its code was linked while pieces were missing",
];

#[test]
fn goods_sold_early_come_back_at_what_they_cost() {
    let mut model = starting_model(0);
    for (i, (op, expected)) in early_steps(0, 0).into_iter().enumerate() {
        model.apply(1, &op).unwrap();
        assert_eq!(model.stock[1][4].total(), expected, "step {i}: {op:?}");
        // All money in goods is somewhere: in stock, in what was sold, or in a correction.
        let bought: i64 = model
            .purchases
            .iter()
            .filter(|p| !p.voided)
            .flat_map(|p| p.added.iter().map(|a| a.2))
            .sum();
        let held: i64 = model.stock[1].iter().map(|shelf| shelf.total().1).sum();
        let totals = &model.totals[1];
        assert_eq!(
            held,
            bought - totals.cost + totals.corrections,
            "step {i}: {op:?}"
        );
    }
    // Of 30 pieces of product 2, 21 stood for the packs that were missing, and one pack came back.
    assert_eq!(model.stock[1][2].layers, [(12, 4_800)]);
    for name in EARLY_RETURNS {
        assert!(model.noted.contains(name), "{name}");
    }
}

/// One step that was worked out by hand: the shop, the operation, how it is refused if it is, and
/// what the shop then holds of some products.
type Step<const N: usize> = (usize, Op, Option<&'static str>, [Layer; N]);

/// Fixed steps for goods that come back, are found good or go to the supplier after their code
/// was linked, worked out by hand, and for money from a supplier that is undone. They start with
/// empty shops, and tell the stock of `LINKED`. Product 4 becomes a pack of product 2, and product 2 one of product 0.
fn linked_steps() -> Vec<Step<3>> {
    let back = |sale, qty| Op::Return(sale, vec![(0, qty, false)], None, None, None, None);
    let broken = |sale, qty| Op::Return(sale, vec![(0, qty, true)], None, None, None, None);
    let good = |entry| Op::Check(entry, 1, Outcomes::Good);
    let less = |sale| {
        Op::Ask(Asking {
            sale,
            by: ASKER,
            reason: "typed_wrong",
            note: None,
            less: vec![(0, 1, 0)],
            method: None,
            more: None,
        })
    };
    let approve = |wish| Op::Approve(wish, 0, FIXER);
    let send = |purchase, qty, received| {
        Op::SendBack(Returning {
            purchase: Some(purchase),
            supplier: None,
            lines: vec![BackSent {
                line: 0,
                product: 0,
                qty,
                sale_unit: false,
                price: None,
                bare: false,
            }],
            received,
            method: None,
        })
    };
    let paid = |qty, price, paid| {
        let Op::Purchase(mut buying) = bought(0, qty, price) else {
            unreachable!()
        };
        buying.paid = Some(paid);
        Op::Purchase(buying)
    };
    // Two pieces for 1 cent in all.
    let Op::Purchase(mut cheap) = bought(2, 2, 1) else {
        unreachable!()
    };
    cheap.items[0].discount = Some(1);
    let link = |code, base, units| Op::Link(code, Some((base, units)));
    let none = (0, 0);
    let ok = |shop, op, held| (shop, op, None, held);
    let refused = |shop, op, code, held| (shop, op, Some(code), held);
    vec![
        // Four missing pieces are taken to cost 2 cents. They come back at 0, 0, 1 and 1.
        ok(1, Op::Purchase(cheap), [none, (2, 1), none]),
        ok(1, sold_of(2, 2), [none; 3]),
        ok(1, sold_of(2, 4), [none, (-4, -2), none]),
        ok(1, back(1, 1), [none, (-3, -2), none]),
        ok(1, back(1, 1), [none, (-2, -2), none]),
        ok(1, back(1, 1), [none, (-1, -1), none]),
        ok(1, back(1, 1), [none; 3]),
        // Of three, one was there at 1000 and one was covered at 1500. The third is missing.
        ok(1, bought(4, 1, 1_000), [(1, 1_000), none, none]),
        ok(1, sold_of(4, 3), [(-2, -2_000), none, none]),
        ok(1, bought(4, 1, 1_500), [(-1, -1_000), none, none]),
        ok(1, bought(2, 4, 101), [(-1, -1_000), (4, 404), none]),
        // Sale 3 is of fourteen at 1200.
        ok(0, bought(4, 17, 1_200), [(17, 20_400), none, none]),
        ok(0, sold_of(4, 14), [(3, 3_600), none, none]),
        ok(0, bought(2, 12, 350), [(3, 3_600), (12, 4_200), none]),
        ok(
            0,
            Op::Loose(vec![(4, 2, 101, true)], Some(1), None, None, None),
            [(3, 3_600), (12, 4_200), none],
        ),
        ok(0, broken(3, 1), [(3, 3_600), (12, 4_200), none]),
        // A pack of three: the three packs are nine pieces. In shop 1, three pieces for 303 cover
        // the missing one, so that sale cost 2803.
        ok(0, link(4, 2, 3), [none, (21, 7_800), none]),
        // Sale 4 is of four packs, which are twelve pieces at 350.
        ok(0, sold_of(4, 4), [none, (9, 3_600), none]),
        ok(0, bought(4, 2, 1_500), [none, (15, 6_600), none]),
        ok(0, broken(3, 3), [none, (15, 6_600), none]),
        ok(0, broken(4, 1), [none, (15, 6_600), none]),
        ok(
            0,
            Op::Loose(vec![(4, 2, 101, true)], Some(1), None, None, None),
            [none, (15, 6_600), none],
        ),
        // A pack of five. All that was sold, bought or taken back before stays three pieces.
        ok(0, link(4, 2, 5), [none, (15, 6_600), none]),
        ok(0, back(3, 1), [none, (18, 7_800), none]),
        ok(0, back(4, 1), [none, (21, 8_850), none]),
        ok(0, less(3), [none, (21, 8_850), none]),
        ok(0, approve(0), [none, (24, 10_050), none]),
        ok(0, less(4), [none, (24, 10_050), none]),
        ok(0, approve(1), [none, (27, 11_100), none]),
        ok(0, good(2), [none, (30, 12_300), none]),
        ok(0, good(3), [none, (33, 13_350), none]),
        // Goods of purchase 4 cost 400 a piece, and those of purchase 6 cost 500.
        ok(0, send(4, 1, None), [none, (30, 12_150), none]),
        ok(0, send(6, 1, None), [none, (27, 10_650), none]),
        // What arrives for the piece after the link changes nothing for the 2803: two of the
        // three come back at 934 each. Two of the first three pieces cover what is missing.
        ok(1, bought(4, 1, 5_000), [none, (6, 5_101), none]),
        ok(1, sold_of(2, 8), [none, (-2, -2_000), none]),
        ok(1, back(2, 1), [none, (1, 312), none]),
        ok(1, back(2, 1), [none, (4, 1_246), none]),
        // Alone again, it takes back its own goods as they were sold.
        ok(0, Op::Link(4, None), [none, (27, 10_650), none]),
        ok(0, back(3, 1), [(1, 1_200), (27, 10_650), none]),
        ok(0, less(3), [(1, 1_200), (27, 10_650), none]),
        ok(0, approve(2), [(2, 2_400), (27, 10_650), none]),
        ok(0, broken(3, 1), [(2, 2_400), (27, 10_650), none]),
        ok(0, broken(3, 1), [(2, 2_400), (27, 10_650), none]),
        ok(0, good(5), [(3, 3_600), (27, 10_650), none]),
        ok(0, good(1), [(4, 4_800), (27, 10_650), none]),
        refused(
            0,
            send(4, 1, None),
            "code_linked_since",
            [(4, 4_800), (27, 10_650), none],
        ),
        // The piece becomes two of product 0, so the goods of sale 3 are six of it. New ones of
        // the code, and those that came back while it stood alone, are seven.
        ok(0, link(2, 0, 2), [(4, 4_800), none, (54, 10_650)]),
        ok(0, link(4, 0, 7), [none, none, (82, 15_450)]),
        ok(0, back(3, 1), [none, none, (88, 16_650)]),
        ok(0, less(3), [none, none, (88, 16_650)]),
        ok(0, approve(3), [none, none, (94, 17_850)]),
        ok(0, good(6), [none, none, (101, 19_050)]),
        ok(0, good(2), [none, none, (107, 20_250)]),
        ok(0, send(4, 1, None), [none, none, (101, 19_050)]),
        // The piece stands alone again. What comes back stops there, as three pieces of it, also
        // when it was sold as the pack. Goods for the supplier are six of product 0 all the same.
        // They still cost what the pack did, 200 each.
        ok(0, Op::Link(2, None), [none, none, (101, 19_050)]),
        ok(0, back(3, 1), [none, (3, 1_200), (101, 19_050)]),
        ok(0, less(3), [none, (3, 1_200), (101, 19_050)]),
        ok(0, approve(4), [none, (6, 2_400), (101, 19_050)]),
        ok(0, back(4, 1), [none, (9, 3_450), (101, 19_050)]),
        ok(0, send(4, 1, None), [none, (9, 3_450), (95, 17_850)]),
        // Purchase 8 is owed for wholly and purchase 9 by half. Money for a return of 9 that is
        // undone comes off 9 first, 500, and then off 8.
        ok(2, paid(10, 100, 0), [none, none, (10, 1_000)]),
        ok(2, paid(10, 100, 500), [none, none, (20, 2_000)]),
        ok(2, send(9, 7, Some(700)), [none, none, (13, 1_300)]),
        ok(2, Op::VoidRefund(4, 0), [none, none, (13, 1_300)]),
        // Without a purchase the oldest comes first: 800 off 8, 300 off 10, and 100 stay open.
        ok(2, paid(3, 100, 0), [none, none, (16, 1_600)]),
        ok(
            2,
            Op::SendBack(Returning {
                purchase: None,
                supplier: Some(0),
                lines: vec![BackSent {
                    line: 0,
                    product: 0,
                    qty: 12,
                    sale_unit: false,
                    price: Some(100),
                    bare: false,
                }],
                received: Some(1_200),
                method: None,
            }),
            [none, none, (4, 400)],
        ),
        ok(2, Op::VoidRefund(5, 0), [none, none, (4, 400)]),
        // A broken one of sale 3 came back as three pieces of product 2, which stands alone.
        ok(0, good(2), [none, (12, 4_650), (95, 17_850)]),
        // The very first return was of two broken ones without a sales voucher. The code stands
        // alone again and takes one back. Its newest cost are the three pieces for 303 that
        // covered the missing one in shop 1.
        ok(0, Op::Link(4, None), [none, (12, 4_650), (95, 17_850)]),
        ok(0, good(0), [(1, 303), (12, 4_650), (95, 17_850)]),
        // Two more came back as three pieces each, and that is where one goes. Five pieces were
        // last bought for 5000.
        ok(0, good(4), [(1, 303), (15, 7_650), (95, 17_850)]),
        // A later link turns the other one into six of product 0, which now last came in as six
        // for 3000.
        ok(0, link(2, 0, 2), [(1, 303), none, (125, 25_500)]),
        ok(0, good(4), [(1, 303), none, (131, 28_500)]),
        // Linked once more, the pack is seven. But the first link after the very first return
        // made three of product 2 of what came back, and those are six now: 303 * 6 / 7.
        ok(0, link(4, 0, 7), [none, none, (138, 28_803)]),
        ok(0, good(0), [none, none, (144, 29_062)]),
    ]
}

/// The products that those steps tell the stock of.
const LINKED: [usize; 3] = [4, 2, 0];

/// What the steps for linked codes reach, besides `PLACES`.
const LINKED_STEPS: [&str; 7] = [
    "return stopping at a code between",
    "correction stopping at a code between",
    "found good stopping at a code between",
    "broken goods without a sale found good while their code stands alone again",
    "broken goods without a sale found good after a link",
    "supplier money voided and put on its own purchase before an older one",
    "supplier money voided of a return without a purchase",
];

#[test]
fn goods_stay_what_a_link_made_of_them() {
    let mut model = starting_model(0);
    let mut costs = Vec::new();
    for (i, (shop, op, refused, held)) in linked_steps().into_iter().enumerate() {
        let mut next = model.clone();
        let done = next.apply(shop, &op);
        assert_eq!(
            done.err(),
            refused.map(|code| vec![code]),
            "step {i}: {op:?}"
        );
        if refused.is_none() {
            model = next;
        }
        let now = LINKED.map(|product| model.stock[shop][product].total());
        assert_eq!(now, held, "step {i}: {op:?}");
        costs.push(model.totals[1].cost);
    }
    // The first sales cost 1 and 2 cents, and the second came back piece by piece.
    assert_eq!(costs[..7], [0, 1, 3, 3, 3, 2, 1]);
    assert_eq!(model.backs[4].credits, BTreeMap::from([(8, 200), (9, 500)]));
    assert_eq!(
        model.backs[5].credits,
        BTreeMap::from([(8, 800), (10, 300)])
    );
    assert_eq!(model.backs[5].open(), 100);
    // The last name is of what is refused.
    let names = PLACES.iter().flatten().take(15);
    for name in names.chain(&LINKED_STEPS) {
        assert!(model.noted.contains(name), "{name}");
    }
}

/// Fixed steps for goods that go back to the supplier at what they cost in their purchase, worked
/// out by hand. They start with empty shops, and tell the stock of `LINKED`.
fn costed_steps() -> Vec<Step<3>> {
    let send = |purchase, line, product, qty| {
        Op::SendBack(Returning {
            purchase,
            supplier: purchase.is_none().then_some(0),
            lines: vec![BackSent {
                line,
                product,
                qty,
                sale_unit: false,
                price: purchase.is_none().then_some(97),
                bare: false,
            }],
            received: None,
            method: None,
        })
    };
    let back = |purchase, qty| send(Some(purchase), 0, 2, qty);
    let void = Op::VoidPurchase;
    let none = (0, 0);
    // Three for 500.
    let Op::Purchase(mut thirds) = bought(4, 3, 170) else {
        unreachable!()
    };
    thirds.items[0].discount = Some(10);
    // Four paid ones and a free one with their transport are 450, so each is 90.
    let Op::Purchase(mut mixed) = bought(2, 4, 100) else {
        unreachable!()
    };
    mixed.freight = 50;
    let free = Item {
        qty: 1,
        price: None,
        foc: true,
        ..mixed.items[0]
    };
    mixed.items.push(free);
    // Two for 201.
    let Op::Purchase(mut uneven) = bought(2, 2, 101) else {
        unreachable!()
    };
    uneven.items[0].discount = Some(1);
    let two = |op, held| (1, op, None, [none, held, none]);
    // From here on shop 1 lacks three of product 2.
    let four = |op, held| (1, op, None, [held, (-3, -390), none]);
    let packs = |op, base| (1, op, None, [none, (-3, -390), base]);
    let other = |op, held| (0, op, None, [none, held, none]);
    vec![
        two(bought(2, 4, 100), (4, 400)),
        two(bought(2, 4, 150), (8, 1_000)),
        two(bought(2, 2, 100), (10, 1_200)),
        // The second purchase goes back at 150, past the oldest goods. When it is all gone, what
        // lies before and behind it at 100 is one layer.
        two(back(1, 3), (7, 750)),
        two(back(1, 1), (6, 600)),
        // Voided, they come back as the newest goods, at 150.
        two(Op::VoidBack(1), (7, 750)),
        two(Op::VoidBack(0), (10, 1_200)),
        // Six at 100 and two at 150. Nothing at 100 is left for the third purchase.
        two(sold(8), (2, 300)),
        two(back(2, 1), (1, 150)),
        two(bought(2, 3, 120), (4, 510)),
        two(bought(2, 2, 130), (6, 770)),
        two(sold(2), (4, 500)),
        // Two at 120 are left of three, so one at 130 goes too.
        two(back(3, 3), (1, 130)),
        // Without the first four, the sale lacks two, at 100, and so does the third purchase with
        // one. Those at 120 cover them all. The two at 130 are then sold, and three go back that
        // are not there, at 130 each.
        two(void(0), (-3, -390)),
        four(bought(4, 2, 100), (2, 200)),
        four(bought(4, 1, 300), (3, 500)),
        // One of three for 500 costs 166. What is left is two for 334, which is 167 each.
        four(Op::Purchase(thirds), (6, 1_000)),
        four(send(Some(7), 0, 4, 1), (5, 834)),
        four(send(Some(7), 0, 4, 1), (4, 667)),
        // It is the same without the wrong purchase before it.
        four(void(6), (3, 367)),
        (1, bought(0, 5, 40), None, [(3, 367), (-3, -390), (5, 200)]),
        // As packs of three, these are six for 200 and three for 167. One pack of three for 500
        // is now three pieces of nine, so 166, and each is 55, as in the last three.
        packs(Op::Link(4, Some((0, 3))), (14, 567)),
        packs(send(Some(7), 0, 4, 1), (11, 400)),
        // One pack of two for 200 is three pieces at 33, and not the oldest at 40.
        packs(send(Some(5), 0, 4, 1), (8, 300)),
        other(bought(2, 2, 70), (2, 140)),
        other(Op::Purchase(mixed), (7, 590)),
        other(send(Some(10), 0, 2, 1), (6, 500)),
        other(send(Some(10), 1, 2, 1), (5, 410)),
        // Without its purchase, the oldest goes.
        other(send(None, 0, 2, 1), (4, 340)),
        // One at 50 of two is left when the next ones come.
        other(bought(2, 2, 50), (6, 440)),
        other(sold(5), (1, 50)),
        other(bought(2, 1, 60), (2, 110)),
        other(bought(2, 1, 50), (3, 160)),
        // Without the one at 60, those at 50 are one layer. One of them is sold, and the other
        // goes back with the oldest of the rest.
        other(back(12, 1), (2, 100)),
        other(bought(2, 1, 80), (3, 180)),
        other(sold(1), (2, 130)),
        other(back(11, 2), (0, 0)),
        // A void that has nothing to do with them plays all of it again, to the same end.
        other(bought(2, 1, 999), (1, 999)),
        other(void(15), (0, 0)),
        // The one at 500 is sold, so the oldest of two for 201 goes back for it, at 100. The one
        // that is left costs 101, as the next one does, but they stay two layers.
        other(bought(2, 1, 500), (1, 500)),
        other(Op::Purchase(uneven), (3, 701)),
        other(sold(1), (2, 201)),
        other(bought(2, 1, 101), (3, 302)),
        other(back(16, 1), (2, 202)),
        // Also when it is played again.
        other(bought(2, 1, 999), (3, 1_201)),
        other(void(19), (2, 202)),
    ]
}

/// Fixed steps for goods that come back without their sale before anybody knew a cost, worked out
/// by hand. They start with empty shops, and tell what shop 1 holds of product 4.
fn costless_steps() -> Vec<Step<1>> {
    let back = |qty| Op::Loose(vec![(4, qty, 101, false)], Some(1), None, None, None);
    let broken = Op::Loose(vec![(4, 2, 101, true)], Some(1), None, None, None);
    let added = |change| {
        let line = Correction {
            code: 4,
            change,
            unit: None,
            off: 0,
        };
        Op::AdjustMany(vec![line], true)
    };
    let ok = |op, held| (1, op, None, [held]);
    let refused = |op, held| (1, op, Some("cost_unknown"), [held]);
    vec![
        // By hand nothing can be added without a cost, also after broken goods, which join no
        // stock.
        refused(added(1), (0, 0)),
        ok(broken, (0, 0)),
        refused(added(1), (0, 0)),
        // What comes back is worth nothing, and from then on that is the newest cost.
        ok(back(3), (3, 0)),
        ok(added(2), (5, 0)),
        ok(sold_of(4, 4), (1, 0)),
        // Nobody knows what the next ones cost, so they are taken to cost the 200 they bring.
        ok(sold_of(4, 3), (-2, -400)),
        ok(back(1), (-1, -200)),
        // One of five covers the missing one. After that a real cost is known.
        ok(bought(4, 5, 100), (4, 400)),
        ok(back(2), (6, 600)),
        ok(bought(4, 3, 150), (9, 1_050)),
        // Without the last purchase, 100 is the only cost ever entered, so all are taken to have
        // cost that: 3 + 2 - 4 - 3 + 1 + 5 + 2.
        ok(Op::VoidPurchase(1), (6, 600)),
        // Without the other one too, nobody ever knew a cost. The first stays at what it was
        // booked at, which is nothing, and the later ones follow it.
        ok(Op::VoidPurchase(0), (1, 0)),
        ok(back(1), (2, 0)),
        // A cost entered by a count is a real one as well.
        ok(Op::Adjust(4, 1, 70, true), (3, 70)),
        ok(back(2), (5, 210)),
    ]
}

#[test]
fn goods_go_back_at_what_they_cost_in_their_purchase() {
    let mut model = starting_model(0);
    let mut layers = Vec::new();
    for (i, (shop, op, _, held)) in costed_steps().into_iter().enumerate() {
        model.apply(shop, &op).unwrap();
        let now = LINKED.map(|product| model.stock[shop][product].total());
        assert_eq!(now, held, "step {i}: {op:?}");
        layers.push(LINKED.map(|product| model.stock[shop][product].layers.clone()));
    }
    assert_eq!(layers[3][1], [(4, 400), (1, 150), (2, 200)]);
    assert_eq!(layers[4][1], [(6, 600)]);
    assert_eq!(layers[6][1], [(6, 600), (4, 600)]);
    assert_eq!(layers[17][0], [(2, 200), (1, 300), (2, 334)]);
    assert_eq!(layers[19][0], [(2, 200), (1, 167)]);
    assert_eq!(layers[22][2], [(5, 200), (6, 200)]);
    assert_eq!(layers[23][2], [(5, 200), (3, 100)]);
    // The void of the first purchase costs two of them anew: one piece at 100 instead of 150, and
    // three at 130 instead of two at 120 and one at 130.
    let costs = model
        .backs
        .iter()
        .map(|b| (b.lines[0].cost, b.lines[0].right));
    assert_eq!(
        costs.collect::<Vec<_>>(),
        [
            (450, 450),
            (150, 150),
            (150, 100),
            (370, 390),
            (166, 166),
            (167, 167),
            (167, 167),
            (100, 100),
            (90, 90),
            (90, 90),
            (70, 70),
            (60, 60),
            (130, 130),
            (100, 100)
        ]
    );
    for name in SENT_BACK.iter().flatten() {
        assert!(model.noted.contains(name), "{name}");
    }
    assert_eq!(model.stock[1][2].owed, (3, 390));
    let apart = [(1, 101), (1, 101)];
    assert_eq!(layers[layers.len() - 3][1], apart);
    assert_eq!(layers[layers.len() - 1][1], apart);
}

/// What those steps reach.
const COSTLESS_STEPS: [&str; 3] = [
    "loose return of goods that never had a cost",
    "loose return after another that is worth nothing",
    "void giving a cost to a loose return booked at nothing",
];

#[test]
fn goods_without_a_known_cost_come_back_worth_nothing() {
    let mut model = starting_model(0);
    for (i, (shop, op, refused, held)) in costless_steps().into_iter().enumerate() {
        let mut next = model.clone();
        let done = next.apply(shop, &op);
        let refused = refused.map(|code| vec![code]);
        assert_eq!(done.err(), refused, "step {i}: {op:?}");
        if refused.is_none() {
            model = next;
        }
        let now = model.stock[shop][4].total();
        assert_eq!([now], held, "step {i}: {op:?}");
        // All money in goods is somewhere: in stock, in what was sold, counted or corrected.
        let bought: i64 = model
            .purchases
            .iter()
            .filter(|p| !p.voided)
            .flat_map(|p| p.added.iter().map(|a| a.2))
            .sum();
        let totals = &model.totals[shop];
        let left = bought - totals.cost + totals.counts + totals.corrections;
        assert_eq!(now.1, left, "step {i}: {op:?}");
    }
    for name in COSTLESS_STEPS {
        assert!(model.noted.contains(name), "{name}");
    }
}

/// Fixed steps for goods that come back on a sale that nobody knew a cost for, worked out by hand.
/// They tell the stock of product 4.
fn presumed_steps() -> Vec<Step<1>> {
    let back = |sale| Op::Return(sale, vec![(0, 1, false)], None, None, None, None);
    let free = |qty| {
        let Op::Sale(mut items, level, voucher, paid, who, parts) = sold_of(4, qty) else {
            unreachable!()
        };
        items[0].foc = true;
        Op::Sale(items, level, voucher, paid, who, parts)
    };
    let ok = |shop, op, held| (shop, op, None, [held]);
    vec![
        // One is taken to cost the 200 it brought, and two free ones nothing. It takes its own
        // 200 along, and nothing is left for the others.
        ok(1, sold_of(4, 1), (-1, -200)),
        ok(1, free(2), (-3, -200)),
        ok(1, back(0), (-2, 0)),
        ok(1, back(1), (-1, 0)),
        ok(1, sold_of(4, 4), (-5, -800)),
        ok(0, free(4), (-4, 0)),
        ok(0, sold_of(4, 2), (-6, -400)),
        // Goods that come in cover three of five at the average, which is 480.
        ok(1, bought(4, 3, 100), (-2, -320)),
        ok(1, back(2), (-1, -120)),
        // The last one takes the 120 that are left, and one that came in comes back at 100.
        ok(1, back(2), (0, 0)),
        ok(1, back(2), (1, 100)),
        // Four of six take 266. Of the 134 that are left, one that cost 200 takes all.
        ok(0, bought(4, 4, 100), (-2, -134)),
        ok(0, back(4), (-1, 0)),
        ok(0, back(4), (0, 0)),
    ]
}

/// Fixed steps for goods that are worth something only because of what somebody took them to
/// cost, and that then change places. Nothing learns a cost from that, so free goods that are
/// missing afterwards still cost nothing. They tell the stock of `ROUND`.
fn moved_steps() -> Vec<Step<2>> {
    let free = |product, qty| {
        let Op::Sale(mut items, level, voucher, paid, who, parts) = sold_of(product, qty) else {
            unreachable!()
        };
        items[0].foc = true;
        Op::Sale(items, level, voucher, paid, who, parts)
    };
    let loose = Op::Loose(vec![(4, 2, 101, false)], Some(1), None, None, None);
    let broken = Op::Return(0, vec![(0, 2, true)], None, None, None, None);
    let none = (0, 0);
    let ok = |shop, op, held| (shop, op, None, held);
    vec![
        ok(1, sold_of(4, 2), [(-2, -400), none]),
        ok(1, loose, [none; 2]),
        ok(1, broken, [none; 2]),
        ok(1, Op::Check(0, 2, Outcomes::Good), [(2, 400), none]),
        ok(1, Op::Transfer(0, vec![(4, 1, None)]), [(1, 200), none]),
        ok(0, Op::Count(0, vec![(4, 1)]), [(1, 200), none]),
        ok(0, free(4, 3), [(-2, 0), none]),
        ok(1, without_purchase(4, 1), [none; 2]),
        ok(1, Op::VoidBack(0), [(1, 200), none]),
        ok(0, free(4, 1), [(-3, 0), none]),
        // A pack of two. In shop 0 six pieces at 0 are missing then.
        ok(1, Op::Link(4, Some((2, 2))), [none, (2, 200)]),
        ok(1, free(2, 3), [none, (-1, 0)]),
        ok(0, free(2, 1), [none, (-7, 0)]),
    ]
}

/// Fixed steps for what of an unknown cost the profit report still shows in shop 1, worked out by
/// hand: what the shop holds of product 4, and that part.
fn missing_steps() -> Vec<(Op, Layer, i64)> {
    let back = |qty, broken| Op::Return(0, vec![(0, qty, broken)], None, None, None, None);
    let loose = Op::Loose(vec![(4, 2, 101, false)], Some(1), None, None, None);
    vec![
        (sold_of(4, 3), (-3, -600), 600),
        // Broken ones do not go on the shelf, so all three are still missing.
        (back(2, true), (-3, -600), 600),
        (back(1, false), (-2, -400), 400),
        (bought(4, 4, 100), (2, 200), 0),
        (Op::Adjust(4, -2, 101, true), (0, 0), 0),
        // Without the purchase, the two that a count took off at 200 are missing as well.
        (Op::VoidPurchase(0), (-4, -600), 400),
        // Two come in, and the two that left last are missing: those of the count.
        (loose, (-2, -300), 0),
    ]
}

#[test]
fn goods_that_left_last_are_missing() {
    let mut model = starting_model(0);
    for (i, (op, held, unknown)) in missing_steps().into_iter().enumerate() {
        model.apply(1, &op).unwrap();
        assert_eq!(model.stock[1][4].total(), held, "step {i}: {op:?}");
        assert_eq!(model.presumed_costs(1), (0, unknown), "step {i}: {op:?}");
    }
}

#[test]
fn goods_that_change_places_teach_no_presumed_cost() {
    let mut model = starting_model(0);
    for (i, (shop, op, _, held)) in moved_steps().into_iter().enumerate() {
        model.apply(shop, &op).unwrap();
        let now = ROUND.map(|product| model.stock[shop][product].total());
        assert_eq!(now, held, "step {i}: {op:?}");
    }
}

#[test]
fn goods_at_a_presumed_cost_take_their_own_cost_back() {
    let mut model = starting_model(0);
    for (i, (shop, op, _, held)) in presumed_steps().into_iter().enumerate() {
        model.apply(shop, &op).unwrap();
        let now = model.stock[shop][4].total();
        assert_eq!([now], held, "step {i}: {op:?}");
    }
    // In shop 1: 480 - 300 for the goods that came in, and 120 - 200 for the last missing one.
    // In shop 0: 266 - 400, 134 - 200 and 0 - 200.
    assert_eq!(model.totals[1].corrections, 180 - 80);
    assert_eq!(model.totals[0].corrections, -134 - 66 - 200);
}

/// Fixed steps for broken goods of a sale that a link made pieces of another code, that a link the
/// other way brought back under the code whose stock the sale took, and that are then found good.
/// Worked out by hand. Each starts with an empty shop 1 and tells what it holds of `ROUND`: A,
/// which is product 4, and B, which is product 2.
///
/// A is sold at the cost of one that shop 0 bought, and that purchase turns out to be wrong, so
/// nobody knows a cost of A any more. The sale and the goods found good stay as they were booked.
/// The first link then takes B for the missing A. That is the first cost ever entered for A, and
/// it stays when a later purchase of A is voided. So the void plays the sale at that cost.
fn round_steps() -> [(&'static str, Vec<Step<2>>); 3] {
    // Pieces for this much in all.
    let lot = |product, qty: i64, total: i64| {
        let price = (total + qty - 1) / qty;
        let Op::Purchase(mut buying) = bought(product, qty, price) else {
            unreachable!()
        };
        buying.items[0].discount = Some(price * qty - total);
        Op::Purchase(buying)
    };
    let broken = |qty| Op::Return(0, vec![(0, qty, true)], None, None, None, None);
    let good = |entry| Op::Check(entry, 1, Outcomes::Good);
    let link = |code, base, units| Op::Link(code, Some((base, units)));
    let alone = |code| Op::Link(code, None);
    let void = Op::VoidPurchase;
    let none = (0, 0);
    // `sale` is made while one A is known to cost `cost`.
    let steps = |cost, sale: Vec<(Op, [Layer; 2])>, all: Vec<(Op, [Layer; 2])>| {
        let here = |(op, held)| (1, op, None, held);
        let mut steps = vec![(0, bought(4, 1, cost), None, [(1, cost), none])];
        steps.extend(sale.into_iter().map(here));
        steps.push((0, void(0), None, [none; 2]));
        steps.extend(all.into_iter().map(here));
        steps
    };
    [
        (
            // One A costs the 300 of the three B, so the six A it became are worth 300.
            "round-one",
            steps(
                200,
                vec![(sold_of(4, 1), [(-1, -200), none])],
                vec![
                    (lot(2, 3, 300), [(-1, -200), (3, 300)]),
                    (link(4, 2, 3), [none; 2]),
                    (broken(1), [none; 2]),
                    (alone(4), [none; 2]),
                    (link(2, 4, 2), [none; 2]),
                    (good(0), [(6, 200), none]),
                    (lot(4, 1, 300), [(7, 500), none]),
                    (void(2), [(6, 300), none]),
                ],
            ),
        ),
        (
            // Five A cost 1003. Up to the first, second, third and fourth that is 200, 401, 601
            // and 802, so they are worth 200, 201, 200 and 201, each of them as six A.
            "round-parts",
            steps(
                200,
                vec![(sold_of(4, 5), [(-5, -1_000), none])],
                vec![
                    (lot(2, 15, 1_003), [(-5, -1_000), (15, 1_003)]),
                    (link(4, 2, 3), [none; 2]),
                    (broken(4), [none; 2]),
                    (alone(4), [none; 2]),
                    (link(2, 4, 2), [none; 2]),
                    (good(0), [(6, 200), none]),
                    (good(0), [(12, 400), none]),
                    // The third ends up as three B, and keeps the 200 it was booked at, whatever is
                    // voided later.
                    (alone(2), [(12, 400), none]),
                    (good(0), [(12, 400), (3, 200)]),
                    (lot(4, 1, 300), [(13, 700), (3, 200)]),
                    (void(2), [(12, 401), (3, 200)]),
                    (lot(2, 1, 50), [(12, 401), (4, 250)]),
                    (void(3), [(12, 401), (3, 200)]),
                    // The fourth is found good when the right cost of the sale is known already.
                    (link(2, 4, 2), [(18, 601), none]),
                    (good(0), [(24, 802), none]),
                    (lot(4, 1, 300), [(25, 1_102), none]),
                    (void(4), [(24, 802), none]),
                ],
            ),
        ),
        (
            // Two packs of two A cost 1203. The first is two of the four A that the sale took,
            // 601, and became twelve. The second comes back as two A, for the other 602.
            "round-packs",
            steps(
                100,
                vec![
                    (link(3, 4, 2), [none; 2]),
                    (sold_of(3, 2), [(-4, -400), none]),
                ],
                vec![
                    (alone(3), [(-4, -400), none]),
                    (lot(2, 12, 1_203), [(-4, -400), (12, 1_203)]),
                    (link(4, 2, 3), [none; 2]),
                    (broken(1), [none; 2]),
                    (alone(4), [none; 2]),
                    (link(2, 4, 2), [none; 2]),
                    (good(0), [(12, 200), none]),
                    (lot(4, 1, 300), [(13, 500), none]),
                    (void(2), [(12, 601), none]),
                    (broken(1), [(12, 601), none]),
                    (good(1), [(14, 1_203), none]),
                ],
            ),
        ),
    ]
}

/// The products that those steps tell the stock of.
const ROUND: [usize; 2] = [4, 2];

/// What they reach.
const ROUND_STEPS: [&str; 2] = [
    "found good under the code of the sale again after links there and back",
    "void re-costing goods found good after links there and back",
];

/// Plays one of `round_steps` in the model alone.
fn go_round(which: usize) {
    let (name, steps) = round_steps().into_iter().nth(which).unwrap();
    let mut model = starting_model(0);
    for (i, (shop, op, _, held)) in steps.into_iter().enumerate() {
        model.apply(shop, &op).unwrap();
        let now = ROUND.map(|product| model.stock[shop][product].total());
        assert_eq!(now, held, "{name} step {i}: {op:?}");
    }
    for note in ROUND_STEPS {
        assert!(model.noted.contains(note), "{name}: {note}");
    }
}

#[test]
fn goods_found_good_after_links_there_and_back_follow_their_sale() {
    go_round(0);
}

#[test]
fn a_part_found_good_after_links_there_and_back_counts_pieces_of_the_sale() {
    go_round(1);
}

#[test]
fn a_pack_found_good_after_links_there_and_back_counts_pieces_of_the_sale() {
    go_round(2);
}

/// Steps that were worked out by hand against an empty server of their own. `held` tells what the
/// shop holds in the end of each.
async fn script_by_hand<const N: usize>(
    seen: &mut Seen,
    name: &str,
    products: [usize; N],
    steps: impl IntoIterator<Item = Step<N>>,
) {
    let mut model = starting_model(0);
    let server = Server::open(&model).await;
    model.today.clone_from(&server.today);
    let mut rng = Rng(0);
    let mut posted = Vec::new();
    let mut trace = Trace {
        seed: 0,
        step: 0,
        doing: String::new(),
    };
    for (step, (shop, op, refused, held)) in steps.into_iter().enumerate() {
        (trace.step, trace.doing) = (step, format!("{name}: shop {shop} {op:?}"));
        let key = format!("{name}-{step:05}");
        let done = model.clone().apply(shop, &op);
        assert_eq!(done.err(), refused.map(|code| vec![code]));
        perform_step(
            &server,
            &mut model,
            &mut rng,
            shop,
            op,
            key,
            &mut posted,
            seen,
        )
        .await;
        let now = products.map(|product| model.stock[shop][product].total());
        assert_eq!(now, held);
        server.check_stock(&model);
        server.check_profit(&model).await;
        server.check_prices(&model).await;
    }
    server.check_all(&model).await;
}

#[test]
fn a_return_leaves_the_place_of_other_missing_pieces() {
    let back = |sale, qty| Op::Return(sale, vec![(0, qty, false)], None, None, None, None);
    let mut model = after(&[
        (0, bought(2, 1, 100)),
        (0, sold(3)),
        (0, sold(2)),
        (0, sold(2)),
        (0, back(1, 1)),
    ]);
    let places = |model: &Model| model.stock[0][2].queue.clone();
    let waiting = [(Some((0, 0)), 2), (Some((1, 0)), 1), (Some((2, 0)), 2)];
    assert_eq!(places(&model), waiting);
    // What is not cancelled covers the oldest missing piece of another sale.
    model.apply(0, &bought(2, 3, 150)).unwrap();
    assert_eq!(places(&model), [(Some((2, 0)), 2)]);
    model.apply(0, &back(0, 1)).unwrap();
    assert_eq!(places(&model), [(Some((2, 0)), 1)]);
    // One at 100 and two at 150 cost 400, of which the first gives 133.
    let goods = model.sales[2].lines[0].goods;
    assert_eq!((goods.covered, goods.real), (1, 133));
    assert_eq!(model.stock[0][2].total(), (-1, -100));
}

#[test]
fn a_return_line_takes_off_what_is_owed_in_one_step() {
    let mut shelf = Shelf {
        owed: (146, 1_132_518),
        queue: vec![(Some((0, 0)), 3), (Some((1, 0)), 143)],
        ..Shelf::default()
    };
    let again = Again {
        cancelled: (3, 23_000),
        rest: (6, 48_000),
    };
    let (correction, covered) = shelf.come_back((0, 0), &again, false);
    // Nine of 146 are 69812. Three and then six would be 23270 and 46541.
    assert_eq!(shelf.owed, (137, 1_132_518 - 69_812));
    assert_eq!(correction, 69_812 - 23_000 - 48_000);
    assert_eq!(covered, [((1, 0), (6, 48_000))]);
    assert_eq!(shelf.queue, [(Some((1, 0)), 137)]);
}

#[test]
fn a_return_of_only_its_sale_leaves_other_debts() {
    let Op::Sale(items, ..) = sold(3) else {
        unreachable!()
    };
    let half_paid = Op::Sale(items, None, None, 300, Some(0), Vec::new());
    let back = |qty| Op::Return(1, vec![(0, qty, false)], None, None, Some(true), None);
    let mut model = after(&[(0, bought(2, 10, 100)), (0, sold(3)), (0, half_paid)]);
    let first = model.apply(0, &back(2)).unwrap();
    assert_eq!(first["refund_cents"], 100);
    assert_eq!(model.returns[0].credits, [(1, 300)]);
    let second = model.apply(0, &back(1)).unwrap();
    assert_eq!(second["refund_cents"], 200);
    assert!(model.returns[1].credits.is_empty());
    assert_eq!((model.sales[0].due(), model.sales[1].due()), (600, 0));
}

/// Money that is taken away after it was used makes the newest sales owed again, in part where that
/// is enough, and never what was given back in money.
#[test]
fn money_taken_away_is_owed_again_for_the_newest_sales() {
    let pay = |amount| Op::CustomerPays(0, amount, 0, None, Some(true));
    let mut model = after(&[
        (0, bought(2, 10, 100)),
        (0, pay(1_000)),
        // 600, 200 and 400 on credit. The last is only paid in part.
        (0, sold(3)),
        (0, sold(1)),
        (0, sold(2)),
        // What was owed is cleared, and 300 stay.
        (0, pay(500)),
    ]);
    let dues = |model: &Model| -> Vec<i64> { model.sales.iter().map(Sale::due).collect() };
    assert_eq!((dues(&model), model.ahead[0][0]), (vec![0, 0, 0], 300));
    // 300 are there, 200 come back from the last sale and 200 from the one before it. The first
    // keeps 300 of 600.
    model.apply(0, &Op::VoidReceipt(0)).unwrap();
    assert_eq!((dues(&model), model.ahead[0][0]), (vec![300, 200, 200], 0));
    // What the other payment cleared is owed again. Its rest of 300 paid the first sale.
    model.apply(0, &Op::VoidReceipt(1)).unwrap();
    assert_eq!((dues(&model), model.ahead[0][0]), (vec![600, 200, 400], 0));
    // 100 are left of 1,300, and given back. They are missing then.
    model.apply(0, &pay(1_300)).unwrap();
    model.apply(0, &Op::Payback(0, 100, 0, None)).unwrap();
    let mut next = model.clone();
    let refused = next.apply(0, &Op::VoidReceipt(2)).unwrap_err();
    assert_eq!((refused, next.missing), (vec!["money_given_back"], 100));
    assert_eq!(model.expected(0) - model.opening[0], -1_000 + 1_300 - 100);
}

/// What customer 0 has ahead in each shop after a step, what they owe there, and how much more
/// each drawer holds than in the beginning.
type Kept = [[i64; SHOPS]; 3];

/// Fixed steps for returns whose rest stays with the shop, worked out by hand. They start with
/// empty shops, tell the stock of product 2, and need a server of their own. Every piece costs 100
/// and is sold for 200. The middle shop takes payments for all shops.
fn kept_steps() -> Vec<(Step<1>, Kept)> {
    let yes = Some(true);
    let pay = |amount| Op::CustomerPays(0, amount, 0, None, yes);
    let back = |sale, qty, off| {
        let lines = vec![(0, qty, false)];
        Op::Return(sale, lines, Some(1), Some(off), None, yes)
    };
    let loose = |qty, who| {
        let lines = vec![(2, qty, 200, false)];
        Op::Loose(lines, who, None, Some(0), yes)
    };
    let payback = |amount| Op::Payback(0, amount, 0, None);
    let to_nobody = |foc| {
        let Op::Sale(mut items, ..) = sold(1) else {
            unreachable!()
        };
        items[0].foc = foc;
        if foc {
            items[0].price = None;
        }
        let paid = if foc { 0 } else { 200 };
        Op::Sale(items, None, None, paid, None, Vec::new())
    };
    let with_only = |qty, only, keep| {
        let lines = vec![(0, qty, false)];
        Op::Return(0, lines, None, None, only, keep)
    };
    let (changed, both) = (Some("refund_changed"), Some("invalid_request"));
    let nobody = Some("credit_needs_customer");
    // The shop, what is done, what is refused, how many pieces the shop then holds, and the money.
    let steps = [
        (
            0,
            bought(2, 10, 100),
            None,
            10,
            [[0; 3], [0; 3], [-1_000, 0, 0]],
        ),
        (
            1,
            bought(2, 10, 100),
            None,
            10,
            [[0; 3], [0; 3], [-1_000, -1_000, 0]],
        ),
        (
            0,
            pay(600),
            None,
            10,
            [[600, 0, 0], [0; 3], [-400, -1_000, 0]],
        ),
        (0, sold(3), None, 7, [[0; 3], [0; 3], [-400, -1_000, 0]]),
        // One piece of a sale that was paid with money ahead.
        (
            0,
            back(0, 1, 1),
            changed,
            7,
            [[0; 3], [0; 3], [-400, -1_000, 0]],
        ),
        (
            0,
            back(0, 1, 0),
            None,
            8,
            [[200, 0, 0], [0; 3], [-400, -1_000, 0]],
        ),
        // Told before anything else, also of more pieces than were sold.
        (
            0,
            with_only(1, yes, yes),
            both,
            8,
            [[200, 0, 0], [0; 3], [-400, -1_000, 0]],
        ),
        (
            0,
            with_only(9, yes, yes),
            both,
            8,
            [[200, 0, 0], [0; 3], [-400, -1_000, 0]],
        ),
        // It pays half of the next sale. The other two pieces pay the other half, and 200 stay.
        (
            0,
            sold(2),
            None,
            6,
            [[0; 3], [200, 0, 0], [-400, -1_000, 0]],
        ),
        (
            0,
            back(0, 2, 0),
            None,
            8,
            [[200, 0, 0], [0; 3], [-400, -1_000, 0]],
        ),
        // Of 600, 200 are there, 200 come back from the newer sale and 200 from the first.
        (
            0,
            Op::VoidReceipt(0),
            None,
            8,
            [[0; 3], [400, 0, 0], [-1_000, -1_000, 0]],
        ),
        // Another shop clears both sales, and keeps the rest itself.
        (
            1,
            loose(3, Some(0)),
            None,
            13,
            [[0, 200, 0], [0; 3], [-1_000, -1_000, 0]],
        ),
        (
            1,
            pay(300),
            None,
            13,
            [[0, 500, 0], [0; 3], [-1_000, -700, 0]],
        ),
        (
            1,
            sold(2),
            None,
            11,
            [[0, 100, 0], [0; 3], [-1_000, -700, 0]],
        ),
        (
            1,
            loose(1, Some(0)),
            None,
            12,
            [[0, 300, 0], [0; 3], [-1_000, -700, 0]],
        ),
        // At least 100 of that payment were used. What came back makes up for them.
        (
            1,
            Op::VoidReceipt(1),
            None,
            12,
            [[0; 3], [0; 3], [-1_000, -1_000, 0]],
        ),
        (
            1,
            loose(2, Some(0)),
            None,
            14,
            [[0, 400, 0], [0; 3], [-1_000, -1_000, 0]],
        ),
        (
            1,
            payback(150),
            None,
            14,
            [[0, 250, 0], [0; 3], [-1_000, -1_150, 0]],
        ),
        (
            1,
            payback(250),
            None,
            14,
            [[0; 3], [0; 3], [-1_000, -1_400, 0]],
        ),
        // Nobody can have money ahead, even where nothing would be left.
        (
            1,
            to_nobody(false),
            None,
            13,
            [[0; 3], [0; 3], [-1_000, -1_200, 0]],
        ),
        (
            1,
            back(3, 1, 0),
            nobody,
            13,
            [[0; 3], [0; 3], [-1_000, -1_200, 0]],
        ),
        (
            1,
            loose(1, None),
            nobody,
            13,
            [[0; 3], [0; 3], [-1_000, -1_200, 0]],
        ),
        (
            1,
            to_nobody(true),
            None,
            12,
            [[0; 3], [0; 3], [-1_000, -1_200, 0]],
        ),
        (
            1,
            back(4, 1, 0),
            nobody,
            12,
            [[0; 3], [0; 3], [-1_000, -1_200, 0]],
        ),
        // All of it comes off the debt.
        (
            1,
            sold(1),
            None,
            11,
            [[0; 3], [0, 200, 0], [-1_000, -1_200, 0]],
        ),
        (
            1,
            back(5, 1, 0),
            None,
            12,
            [[0; 3], [0; 3], [-1_000, -1_200, 0]],
        ),
        // A shop that takes only its own keeps all, whatever is owed elsewhere.
        (
            0,
            sold(1),
            None,
            7,
            [[0; 3], [200, 0, 0], [-1_000, -1_200, 0]],
        ),
        (
            2,
            loose(1, Some(0)),
            None,
            1,
            [[0, 0, 200], [200, 0, 0], [-1_000, -1_200, 0]],
        ),
        (
            2,
            sold(1),
            None,
            0,
            [[0; 3], [200, 0, 0], [-1_000, -1_200, 0]],
        ),
        // No is like leaving it out.
        (
            2,
            with_rest_out(),
            None,
            1,
            [[0; 3], [200, 0, 0], [-1_000, -1_200, -200]],
        ),
    ];
    let with_cost = |(shop, op, refused, held, money)| {
        let step: Step<1> = (shop, op, refused, [(held, 100 * held)]);
        (step, money)
    };
    steps.into_iter().map(with_cost).collect()
}

/// A piece without its sale, whose worth is handed out as the request says no to keeping it.
fn with_rest_out() -> Op {
    Op::Loose(
        vec![(2, 1, 200, false)],
        Some(0),
        None,
        Some(0),
        Some(false),
    )
}

#[test]
fn what_a_return_leaves_is_money_ahead() {
    let mut model = starting_model(0);
    for (i, ((shop, op, refused, held), money)) in kept_steps().into_iter().enumerate() {
        let mut next = model.clone();
        let done = next.apply(shop, &op);
        assert_eq!(done.err(), refused.map(|code| vec![code]), "step {i}");
        if refused.is_none() {
            model = next;
        }
        let owed = |s| {
            model
                .own_debts(s, 0)
                .iter()
                .map(|&i| model.sales[i].due())
                .sum()
        };
        let drawer = |s| model.expected(s) - model.opening[s];
        let now = [
            std::array::from_fn(|s| model.ahead[s][0]),
            std::array::from_fn(owed),
            std::array::from_fn(drawer),
        ];
        assert_eq!(now, money, "step {i}");
        assert_eq!([model.stock[shop][2].total()], held, "step {i}");
    }
    let kept: Vec<i64> = model.returns.iter().map(|r| r.kept).collect();
    assert_eq!(kept, [200, 200, 200, 200, 400, 0, 200, 0]);
    let handed: Vec<i64> = model.returns.iter().map(|r| r.refund).collect();
    assert_eq!(handed, [0, 0, 0, 0, 0, 0, 0, 200]);
    // The goods count as returned whatever became of the money.
    let returned = model.totals.each_ref().map(|t| t.returns);
    assert_eq!(returned, [600, 1_400, 400]);
}

/// Fixed steps for sales that are mended after they were cleared with something else than money,
/// and for debts from before that are corrected to what they were in all, worked out by hand. All
/// of it is customer 0 in the first shop, with pieces of product 2 as in `kept_steps`. Each step
/// has how many pieces there are then, what is there ahead, what is owed, and the money.
#[allow(clippy::type_complexity)]
fn mending_steps() -> Vec<(Op, Option<&'static str>, i64, [i64; 3])> {
    let pay = |amount| Op::CustomerPays(0, amount, 0, None, Some(true));
    let mend = |sale, qty, off| {
        Op::Return(
            sale,
            vec![(0, qty, false)],
            None,
            Some(off),
            Some(true),
            None,
        )
    };
    let Op::Sale(three, ..) = sold(3) else {
        unreachable!()
    };
    let half_paid = Op::Sale(three, None, None, 300, Some(0), Vec::new());
    let ask = |sale, less, more, customer| {
        let Op::Sale(items, ..) = sold(more) else {
            unreachable!()
        };
        Op::Ask(Asking {
            sale,
            by: ASKER,
            reason: "typed_wrong",
            note: None,
            less: vec![(0, less, 0)],
            method: None,
            more: Some(Selling {
                items,
                level: None,
                voucher: None,
                paid: 0,
                customer: Some(customer),
                parts: Vec::new(),
            }),
        })
    };
    let approve = |wish, off| Op::Approve(wish, off, FIXER);
    let debts = vec![
        (0, "M-1".to_owned(), OLD_DATES[1], 1_000),
        (0, "M-2".to_owned(), OLD_DATES[0], 300),
    ];
    let correct =
        |sale, total, due, was| Op::CorrectOld(sale, Owing::total(total), (due, Some(was)), false);
    let both = Owing {
        due: Some(200),
        total: Some(900),
    };
    let neither = Owing {
        due: None,
        total: None,
    };
    let odd = |right| Op::CorrectOld(9, right, (200, Some(900)), false);
    let without = Op::Loose(vec![(2, 1, 200, false)], Some(0), None, Some(0), None);
    let (changed, less) = (Some("refund_changed"), Some("less_than_paid"));
    vec![
        (bought(2, 20, 100), None, 20, [0, 0, -2_000]),
        (pay(600), None, 20, [600, 0, -1_400]),
        // Sale 0 is paid with money ahead, and sale 1 is owed.
        (sold(3), None, 17, [0, 0, -1_400]),
        (sold(2), None, 15, [0, 400, -1_400]),
        // No money came in for sale 0, so none goes back. It pays sale 1. What was seen is the
        // whole rest.
        (mend(0, 1, 1), changed, 15, [0, 400, -1_400]),
        (mend(0, 1, 0), None, 16, [0, 200, -1_400]),
        (mend(0, 2, 0), None, 18, [200, 0, -1_400]),
        // Of sale 2, 300 are paid in money and 200 with what is there. 100 come off it, and 100
        // of the 300 go back. Later the other 200 do, and 200 pay sale 3.
        (half_paid, None, 15, [0, 100, -1_100]),
        (mend(2, 1, 0), None, 16, [0, 0, -1_200]),
        (sold(2), None, 14, [0, 400, -1_200]),
        (mend(2, 2, 0), None, 16, [0, 200, -1_400]),
        // Sale 4 clears with sale 3, 500 stay, and pay sale 5 and 100 of sale 6.
        (sold(1), None, 15, [0, 400, -1_400]),
        (pay(900), None, 15, [500, 0, -500]),
        (sold(2), None, 13, [100, 0, -500]),
        (sold(3), None, 10, [0, 500, -500]),
        // One piece instead of two in sale 5. The new sale 7 takes 200 first, and sale 6 the
        // other 200.
        (ask(5, 2, 1, 0), None, 10, [0, 500, -500]),
        (approve(0, 1), changed, 10, [0, 500, -500]),
        (approve(0, 0), None, 11, [0, 300, -500]),
        // Sale 6 was of another customer. What had paid it stays with this one.
        (ask(6, 3, 3, 1), None, 11, [0, 300, -500]),
        (approve(1, 0), None, 11, [300, 0, -500]),
        // The older of the debts 9 and 10 is the second.
        (Op::OldDebts(debts, false), None, 11, [0, 1_000, -500]),
        // It was 100 in all, so 200 pay the other.
        (correct(10, 100, 0, 300), None, 11, [0, 800, -500]),
        (Op::Receipt(9, 300, None), None, 11, [0, 500, -200]),
        (correct(9, 299, 500, 1_000), less, 11, [0, 500, -200]),
        (correct(9, 300, 500, 1_000), None, 11, [200, 0, -200]),
        (correct(9, 900, 0, 300), None, 11, [0, 400, -200]),
        // What goods took off it stays, like money.
        (without, None, 12, [0, 200, -200]),
        (odd(both), Some("invalid_request"), 12, [0, 200, -200]),
        (odd(neither), Some("invalid_request"), 12, [0, 200, -200]),
        (correct(9, 499, 200, 900), less, 12, [0, 200, -200]),
        (correct(9, 500, 200, 900), None, 12, [200, 0, -200]),
        (correct(9, 1_000, 0, 500), None, 12, [0, 300, -200]),
    ]
}

#[test]
fn a_mended_sale_gives_back_only_the_money_that_came_in_for_it() {
    let mut model = starting_model(0);
    for (i, (op, refused, held, money)) in mending_steps().into_iter().enumerate() {
        let mut next = model.clone();
        let done = next.apply(0, &op);
        assert_eq!(done.err(), refused.map(|code| vec![code]), "step {i}");
        if refused.is_none() {
            model = next;
        }
        if matches!(op, Op::OldDebts(..)) {
            // Against the server this waits for the ids.
            model.use_ahead(0, 0);
        }
        let owed = model.own_debts(0, 0);
        let owed = owed.iter().map(|&i| model.sales[i].due()).sum();
        let drawer = model.expected(0) - model.opening[0];
        assert_eq!([model.ahead[0][0], owed, drawer], money, "step {i}");
        assert_eq!(model.stock[0][2].total(), (held, 100 * held), "step {i}");
    }
    let given: Vec<_> = model.returns.iter().map(|r| (r.refund, r.kept)).collect();
    let mended = [(0, 200), (0, 400), (100, 0), (200, 200), (0, 400), (0, 300)];
    assert_eq!(given[..6], mended);
    // The new sale of a correction was paid before the older one.
    assert_eq!((model.sales[7].ahead, model.sales[7].due()), (200, 0));
}

/// Fixed steps for what random ones reach too seldom, above all a correction upwards on goods
/// still on the way, a count of exactly the added number, and a void that re-costs both.
async fn script(seen: &mut Seen) {
    let mut model = starting_model(2);
    model.opening = [1_000_000, 0, 1_009];
    model.allowed = [500, 0, 1];
    let server = Server::open(&model).await;
    model.today.clone_from(&server.today);
    let mut rng = Rng(0);
    let mut posted = Vec::new();
    let several_changed = [(2, 1), (4, 0), (0, -1)].map(|(code, off)| Correction {
        code,
        change: 1,
        unit: Some(101),
        off,
    });
    // Product 2 has one piece in a purchase unit.
    let steps = [
        (0, bought(2, 7, 97)),
        (0, bought(2, 11, 10_007)),
        (0, Op::Transfer(1, vec![(2, 7, None)])),
        (0, Op::Correct(0, vec![(2, 10)])),
        (1, Op::Count(0, vec![(2, 3)])),
        (0, Op::VoidPurchase(0)),
        (1, Op::Count(0, vec![(2, 10)])),
        // Extra goods that never had a cost are found at 0, and a count that rises again
        // after miscounted units were taken back.
        (0, bought(2, 11, 101)),
        (0, Op::Transfer(1, vec![(2, 5, None)])),
        (1, Op::Count(1, vec![(2, 8), (4, 3)])),
        (0, Op::Settle(1, vec![(4, 3, Fate::Found)])),
        (0, Op::Settle(1, vec![(2, 3, Fate::Miscounted)])),
        (1, Op::Count(1, vec![(2, 6)])),
        (1, Op::Count(1, vec![(2, 9)])),
        // A settlement in packs.
        (0, Op::Link(1, Some((2, 3)))),
        (0, bought(2, 30, 101)),
        (0, Op::Transfer(1, vec![(1, 2, None)])),
        (1, Op::Count(2, vec![(2, 3)])),
        (0, Op::Settle(2, vec![(1, 1, Fate::BackToSender)])),
        // A correction that pays more and names no method.
        (0, paid_by_wallet(None, 100)),
        (0, paid_by_wallet(Some(4), 300)),
        // Transport that keeps its method on a correction, and broken goods decided in part.
        (0, freight_by_bank(None)),
        (0, freight_by_bank(Some(6))),
        (
            0,
            Op::Loose(vec![(2, 3, 101, true)], Some(1), None, None, None),
        ),
        (0, Op::Check(0, 1, Outcomes::Damaged)),
        // Three of a sale whose cost does not share out evenly, decided one at a time.
        (0, bought(4, 1, 100)),
        (0, bought(4, 2, 101)),
        (0, sold_of(4, 3)),
        (0, Op::Return(0, vec![(0, 3, true)], None, None, None, None)),
        (0, Op::Check(1, 1, Outcomes::Good)),
        (0, Op::Check(1, 1, Outcomes::Good)),
        // Two of three products have changed since the screen was opened.
        (0, Op::AdjustMany(several_changed.to_vec(), true)),
    ];
    let mut steps = VecDeque::from(steps);
    let trace_seed = u64::MAX;
    let mut trace = Trace {
        seed: trace_seed,
        step: 0,
        doing: String::new(),
    };
    let (mut step, mut only_added, mut drawer_added) = (0, false, false);
    let mut changes_added = false;
    let mut old_added = false;
    let mut parts_added = false;
    while let Some((shop, op)) = steps.pop_front() {
        (trace.step, trace.doing) = (step, format!("shop {shop} {op:?}"));
        let key = format!("script-{step:05}");
        perform_step(
            &server,
            &mut model,
            &mut rng,
            shop,
            op,
            key,
            &mut posted,
            seen,
        )
        .await;
        server.check_stock(&model);
        server.check_profit(&model).await;
        server.check_drawers(&model).await;
        step += 1;
        if steps.is_empty() && !only_added {
            steps.extend(only_steps(model.sales.len()));
            only_added = true;
        } else if steps.is_empty() && !drawer_added {
            steps.extend(drawer_steps(model.expected(1)));
            drawer_added = true;
        } else if steps.is_empty() && !changes_added {
            steps.extend(change_steps(model.sales.len(), model.wishes.len()));
            changes_added = true;
        } else if steps.is_empty() && !old_added {
            steps.extend(old_debt_steps(model.sales.len(), model.receipts.len()));
            steps.extend(old_supplier_steps(model.purchases.len(), model.backs.len()));
            // The old debt of before ends with this much owed.
            steps.extend(ahead_steps(model.receipts.len() + 2, 500));
            old_added = true;
        } else if steps.is_empty() && !parts_added {
            let (purchase, back) = (model.purchases.len(), model.backs.len());
            steps.extend(part_steps(purchase, back).map(|(op, _)| (2, op)));
            parts_added = true;
        }
    }
    server.check_all(&model).await;
    count_met(&model);
}

/// Fixed steps for returns that touch only their own sale. `first` is the number of the next sale.
/// The customer owes nothing yet.
fn only_steps(first: usize) -> Vec<(usize, Op)> {
    let sell = |paid| {
        let Op::Sale(items, ..) = sold_of(4, 3) else {
            unreachable!()
        };
        Op::Sale(items, None, None, paid, Some(1), Vec::new())
    };
    let back = |sale, qty, method, off, only| {
        Op::Return(first + sale, vec![(0, qty, false)], method, off, only, None)
    };
    [
        bought(4, 12, 100),
        // The debt that must stay, a paid sale, one paid by half, and one more on credit.
        sell(0),
        sell(600),
        sell(300),
        sell(0),
        // Handed back although the customer owes for the first sale.
        back(1, 1, Some(1), Some(1), Some(true)),
        back(1, 1, Some(1), Some(0), Some(true)),
        // First off its own debt, then handed back: as much as was paid.
        back(2, 2, None, Some(0), Some(true)),
        back(2, 1, None, Some(0), Some(true)),
        back(3, 1, None, Some(0), Some(true)),
        // Usual returns take something off the first sale. Its own goods are then worth more than
        // it still owes, and nothing was ever paid for it.
        back(1, 1, None, Some(0), Some(false)),
        back(1, 1, None, Some(0), None),
        back(0, 3, None, Some(0), Some(true)),
        back(0, 1, None, None, Some(true)),
    ]
    .into_iter()
    .map(|op| (0, op))
    .collect()
}

/// Fixed steps for corrections: a price of the list that changes before the answer, a shop that
/// has the goods for the new sale only because the correction brings them back, a price of the sale
/// itself for fewer and for more goods, goods counted right before and right after they were not
/// found, a code that becomes a pack, a price that comes on the list before the answer, and a pack
/// that by the answer, or already when somebody asks, holds as many of other goods. `sale` and
/// `wish` are the numbers of the next sale and of the next correction.
fn change_steps(sale: usize, wish: usize) -> Vec<(usize, Op)> {
    let listed = |price| Op::Prices(4, vec![(1, Some(price))]);
    // How many come off the only line, and what is sold instead.
    let change = |sale, reason, off, more| {
        Op::Ask(Asking {
            sale,
            by: ASKER,
            reason,
            note: None,
            less: vec![(0, off, 0)],
            method: None,
            more,
        })
    };
    let sell = |product, qty, price, paid, customer| Selling {
        items: vec![Item {
            product,
            qty,
            price,
            discount: None,
            foc: false,
            level: None,
        }],
        level: None,
        voucher: None,
        paid,
        customer,
        parts: Vec::new(),
    };
    // As many as come off, at the price of the list.
    let ask = |sale, qty, price: i64| {
        let more = sell(4, qty, None, qty * price, None);
        change(sale, "typed_wrong", qty, Some(more))
    };
    // At the price of `sold_of`, which is not of the list, for the same customer.
    let again = |sale, product, off, qty| {
        let more = sell(product, qty, Some(200), 0, Some(0));
        change(sale, "typed_wrong", off, Some(more))
    };
    let more = sell(4, 1, Some(907), 907, None);
    let at_a_new_price = change(sale + 9, "typed_wrong", 1, Some(more));
    vec![
        (0, bought(4, 12, 100)),
        (0, listed(503)),
        (0, sold_of(4, 3)),
        (0, ask(sale, 2, 503)),
        (0, listed(701)),
        (0, Op::Approve(wish, 0, FIXER)),
        (0, ask(sale, 1, 701)),
        (0, Op::Approve(wish + 1, 0, FIXER)),
        (2, bought(4, 3, 100)),
        (2, sold_of(4, 3)),
        (2, ask(sale + 3, 3, 701)),
        (0, Op::Approve(wish + 2, 0, Sender::Owner)),
        (0, sold_of(4, 3)),
        (0, again(sale + 5, 4, 2, 1)),
        (1, Op::Approve(wish + 3, 0, CLERK)),
        (0, again(sale + 5, 4, 1, 2)),
        (0, Op::Approve(wish + 4, 0, FIXER)),
        (0, change(sale + 7, "not_found", 1, None)),
        (0, Op::Adjust(4, 1, 100, true)),
        (0, Op::Approve(wish + 5, 0, FIXER)),
        (0, Op::Adjust(4, 1, 100, true)),
        (0, bought(3, 7, 100)),
        (0, sold_of(3, 1)),
        (0, again(sale + 8, 3, 1, 1)),
        (0, Op::Link(3, Some((2, 2)))),
        (0, Op::Approve(wish + 6, 0, FIXER)),
        (0, Op::Refuse(wish + 6, Some("Not so"), FIXER)),
        (0, bought(4, 3, 100)),
        (0, sold_of(4, 1)),
        (0, at_a_new_price),
        (0, listed(907)),
        (0, Op::Approve(wish + 7, 0, CLERK)),
        // The code holds two of product 2, and then two of product 0.
        (0, bought(2, 7, 100)),
        (0, bought(0, 7, 100)),
        (0, sold_of(3, 1)),
        (0, again(sale + 11, 3, 1, 1)),
        (0, Op::Link(3, Some((0, 2)))),
        (0, Op::Approve(wish + 8, 0, FIXER)),
        (0, Op::Refuse(wish + 8, Some("Not so"), FIXER)),
        (0, again(sale + 11, 3, 1, 1)),
        (0, Op::Approve(wish + 9, 0, FIXER)),
    ]
}

/// Fixed steps for a customer's debt from before that is corrected and paid in turn, so that it
/// shows the same due with another total. `sale` and `receipt` are the numbers of the next ones.
fn old_debt_steps(sale: usize, receipt: usize) -> Vec<(usize, Op)> {
    let correct = |due, seen_due, seen_total| {
        Op::CorrectOld(sale, Owing::due(due), (seen_due, seen_total), false)
    };
    [
        Op::OldDebts(vec![(1, "Z-1".into(), OLD_DATES[1], 1_000)], false),
        correct(0, 1_000, None),
        correct(500, 0, Some(0)),
        // The same again, which the due alone gives away.
        correct(500, 0, Some(0)),
        Op::Receipt(sale, 500, None),
        // The due is 0 again. Only the total tells that something happened.
        correct(700, 0, Some(0)),
        correct(700, 0, Some(500)),
        Op::Receipt(sale, 700, None),
        // Without the total nothing tells.
        correct(300, 0, None),
        Op::VoidReceipt(receipt + 1),
        correct(0, 1_000, Some(1_500)),
        Op::VoidReceipt(receipt),
    ]
    .into_iter()
    .map(|op| (2, op))
    .collect()
}

/// Fixed steps for money paid ahead: kept after a debt is paid, used by debts and a sale, given
/// back, and taken away again. `receipt` is the number of the next one, and `owed` is what the
/// customer owes the shop before.
fn ahead_steps(receipt: usize, owed: i64) -> Vec<(usize, Op)> {
    let pay = |amount, off, keep| Op::CustomerPays(1, amount, off, None, keep);
    let back = |amount, off| Op::Payback(1, amount, off, Some(1));
    let before = |amount, off| Op::OldAhead(1, amount, off, false);
    let debt = |number: &str, date, due| (1, number.to_owned(), date, due);
    let debts = vec![
        debt("Y-1", OLD_DATES[1], 300),
        debt("Y-2", OLD_DATES[0], 900),
    ];
    let Op::Sale(items, ..) = sold_of(4, 1) else {
        unreachable!()
    };
    [
        pay(owed + 1_000, 0, None),
        pay(owed + 1_000, 1, Some(true)),
        pay(owed + 1_000, 0, Some(true)),
        // The older day is paid first, whichever was entered first: 900 of it, and 100 of 300.
        Op::OldDebts(debts, false),
        // The other 200 are paid, and 300 stay.
        before(500, 0),
        before(400, 7),
        bought(4, 2, 100),
        // Of 200, 50 are paid in cash and 150 with what is there.
        Op::Sale(items, None, None, 50, Some(1), Vec::new()),
        // 150 are left. Too much, nothing, an old screen, and a part.
        back(151, 0),
        back(0, 0),
        back(100, 1),
        back(100, 0),
        // 50 of 300 are there. The sale of today is owed again, and 100 of the newer old debt.
        before(200, 0),
        before(0, 0),
        // 900 of the 1,000 are left, as the money that was given back was some of it.
        Op::VoidReceipt(receipt),
        // 450 are owed. With 100 more the first payment can go, and then not the second.
        pay(550, 0, Some(true)),
        Op::VoidReceipt(receipt),
        Op::VoidReceipt(receipt + 2),
    ]
    .into_iter()
    .map(|op| (2, op))
    .collect()
}

/// Fixed steps for debts to a supplier from before that returned goods took something off.
/// `purchase` and `back` are the numbers of the next ones. The shop and the supplier owe each
/// other nothing yet.
fn old_supplier_steps(purchase: usize, back: usize) -> Vec<(usize, Op)> {
    let correct = |goods, seen| Op::CorrectOldPurchase(purchase, goods, seen, false);
    let Op::Purchase(mut buying) = bought(2, 10, 100) else {
        unreachable!()
    };
    (buying.supplier, buying.paid) = (1, Some(1_000));
    let line = BackSent {
        line: 0,
        product: 2,
        qty: 8,
        sale_unit: false,
        price: None,
        bare: false,
    };
    let sent = Returning {
        purchase: Some(purchase + 2),
        supplier: None,
        lines: vec![line],
        received: None,
        method: None,
    };
    [
        Op::OldPurchases(vec![(1, "Y-1".into(), OLD_DATES[0], 1_000)], false),
        Op::OldPurchases(vec![(1, "Y-2".into(), OLD_DATES[1], 700)], false),
        Op::Purchase(buying),
        // 800 come off the first.
        Op::SendBack(sent),
        correct(900, 1_000),
        correct(900, 1_000),
        // 700 go to the second, and 100 are open.
        correct(0, 900),
        correct(50, 0),
        correct(500, 50),
        Op::Pay(purchase, 400, None),
        correct(399, 50),
        correct(399, 500),
        correct(400, 500),
        Op::Receive(back, 40, None),
        correct(430, 400),
        Op::VoidRefund(back, 0),
        correct(480, 430),
        Op::VoidPayment(purchase, 0),
        Op::VoidBack(back),
    ]
    .into_iter()
    .map(|op| (2, op))
    .collect()
}

#[test]
fn a_corrected_debt_to_a_supplier_gives_back_what_returns_took_off() {
    let mut model = starting_model(0);
    let mut shown = Vec::new();
    for (shop, op) in old_supplier_steps(0, 0) {
        let refused = model.clone().apply(shop, &op).err();
        if refused.is_none() {
            model.apply(shop, &op).unwrap();
        }
        let of = |p: usize| model.purchases.get(p).map_or(0, |p| p.credited);
        let open = model.backs.first().map_or(0, Back::open);
        shown.push((of(0), of(1), open, refused.map(|codes| codes[0])));
    }
    assert_eq!(
        shown[3..],
        [
            (800, 0, 0, None),
            (800, 0, 0, None),
            (800, 0, 0, Some("due_changed")),
            (0, 700, 100, None),
            (50, 700, 50, None),
            (100, 700, 0, None),
            (100, 700, 0, None),
            (100, 700, 0, Some("due_changed")),
            (100, 700, 0, Some("less_than_paid")),
            (0, 700, 100, None),
            (0, 700, 60, None),
            (30, 700, 30, None),
            (30, 700, 70, None),
            (80, 700, 20, None),
            (100, 700, 0, None),
            (0, 0, 0, None),
        ]
    );
}

/// Fixed steps for parts of a purchase line that go back around a voided part, and what the
/// supplier gives for each line of a return. `purchase` and `back` are the numbers of the next
/// ones.
fn part_steps(purchase: usize, back: usize) -> impl Iterator<Item = (Op, Vec<i64>)> {
    // Each part is a number of pieces of product 2 and the price that was agreed, if any.
    let send = |nth: usize, parts: &[(i64, Option<i64>)]| {
        let line = |&(qty, price): &(i64, Option<i64>)| BackSent {
            line: 0,
            product: 2,
            qty,
            sale_unit: false,
            price,
            bare: false,
        };
        Op::SendBack(Returning {
            purchase: Some(purchase + nth),
            supplier: None,
            lines: parts.iter().map(line).collect(),
            received: None,
            method: None,
        })
    };
    let void = |nth: usize| (Op::VoidBack(back + nth), vec![]);
    let (one, two) = ((1, None), (2, None));
    [
        // The first 1, 2, 3 and 4 pieces are worth 100, 300, 400 and 600.
        (bought(2, 4, 150), vec![]),
        (send(0, &[one]), vec![100]),
        (send(0, &[one]), vec![200]),
        (send(0, &[one]), vec![100]),
        void(1),
        (send(0, &[two]), vec![400]),
        // The same with an agreed price, which counts for the place it now has.
        (bought(2, 4, 150), vec![]),
        (send(1, &[one]), vec![100]),
        (send(1, &[(1, Some(50))]), vec![50]),
        (send(1, &[one]), vec![100]),
        void(4),
        (send(1, &[two]), vec![400]),
        // The last two on two lines of one return.
        void(7),
        (send(1, &[one, one]), vec![200, 200]),
        // The first 1 to 5 pieces are worth 0, 0, 100, 100 and 200. Without the first two, the
        // third gave more than two pieces are worth.
        (bought(2, 5, 40), vec![]),
        (send(2, &[two]), vec![0]),
        (send(2, &[one]), vec![100]),
        void(9),
        (send(2, &[one]), vec![0]),
        (send(2, &[one]), vec![0]),
        (send(2, &[two]), vec![100]),
    ]
    .into_iter()
}

#[test]
fn parts_after_a_voided_one_give_what_all_are_worth_together() {
    let mut model = starting_model(0);
    for (step, (op, gives)) in part_steps(0, 0).enumerate() {
        model.apply(2, &op).unwrap();
        if matches!(op, Op::SendBack(_)) {
            let lines = &model.backs.last().unwrap().lines;
            let given: Vec<i64> = lines.iter().map(|l| l.amount).collect();
            assert_eq!(given, gives, "step {step}: {op:?}");
        }
    }
    let given = |p| model.returned(p, 0);
    assert_eq!(
        [given(0), given(1), given(2)],
        [(4, 600), (4, 550), (5, 200)]
    );
}

/// Fixed steps for the drawer: cash that changes and changes back after a right count, after a
/// wrong one and after five, a fifth count that is right, tries against a new amount, and a tenth
/// wrong count in all that is the first against its amount.
fn drawer_steps(start: i64) -> Vec<(usize, Op)> {
    // For shop 1, which allows no difference and holds `start` when these begin.
    let right = |more: i64| Op::Drawer(true, start + more);
    let wrong = |more: i64| Op::Drawer(true, start + more + 7);
    let give = |amount| Op::Move(true, None, amount);
    let accept = || Op::Accept(Seeing::Now);
    [
        give(10_007),
        // Index 0 stays. From here the drawer holds `start + 10_007` more.
        right(10_007),
        give(97),
        accept(),
        Op::VoidMove(1),
        right(10_007),
        accept(),
        give(101),
        wrong(10_108),
        give(97),
        Op::VoidMove(3),
        wrong(10_108),
        wrong(10_108),
        wrong(10_108),
        right(10_108),
        give(1_009),
        wrong(11_117),
        wrong(11_117),
        wrong(11_117),
        wrong(11_117),
        wrong(11_117),
        right(11_117),
        // Other cash gives new tries, and the cash of before takes them away again.
        give(97),
        Op::VoidMove(5),
        right(11_117),
        Op::VoidMove(4),
        accept(),
        wrong(10_108),
        Op::Drawer(false, 0),
        Op::Drawer(false, 0),
        accept(),
        give(503),
        // The accepted day opens, and is accepted again as it now is.
        Op::Accept(Seeing::OtherAmount),
        Op::Accept(Seeing::OlderCount),
        accept(),
        give(11),
        // The tenth wrong count in all. From here no change of the cash gives new tries.
        wrong(10_622),
        right(10_622),
        give(13),
        right(10_635),
        Op::Drawer(false, start + 10_635 + 7),
        right(10_635),
        Op::Drawer(false, start + 10_635),
        Op::CashAmounts(Some(start), None),
        Op::CashAmounts(None, Some(1)),
        Op::VoidMove(6),
    ]
    .into_iter()
    .map(|op| (1, op))
    .collect()
}

/// A run as the server is set up.
fn starting_model(short_percent: usize) -> Model {
    let mut model = Model {
        strict: [false, false, true],
        takes_all: [false, true, false],
        uses_customer_prices: [true, true, false],
        without_voucher: [false, true, false],
        short_percent,
        ..Model::default()
    };
    model.own[0] = LIST_PRICES;
    model
}

async fn run(seed: u64, seen: &mut Seen) {
    let mut rng = Rng(seed);
    let mut model = starting_model(rng.pick(&[2, 8, 35]));
    model.opening = std::array::from_fn(|_| rng.pick(&OPENINGS));
    model.allowed = std::array::from_fn(|_| rng.pick(&DIFFERENCES));
    let mut aside = Rng(seed % 1_000_003 * 1_031 + 17);
    model.groups = std::array::from_fn(|_| aside.pick(&GROUPS));
    for p in GOODS..UNITS.len() {
        let listed = PEERS.contains(&p) || aside.chance(85);
        model.own[p][0] = listed.then(|| aside.pick(&PRICES[2..]));
        if PEERS.contains(&p) {
            model.groups[p] = GROUPS[0];
        }
    }
    let server = Server::open(&model).await;
    model.today.clone_from(&server.today);
    let mut posted: Vec<(Call, Value, bool)> = Vec::new();
    let mut trace = Trace {
        seed,
        step: 0,
        doing: String::new(),
    };
    for step in 0..STEPS {
        trace.step = step;
        if !posted.is_empty() && rng.chance(8) {
            let (call, answer, cross_shop) = posted[rng.index(posted.len())].clone();
            let (shop, op) = model.generate(&mut rng);
            let mut other = server.call(&model, shop, &op, call.key.clone());
            let same =
                (other.shop, &other.path, &other.body) == (call.shop, &call.path, &call.body);
            // Staff who may not do a thing are refused for that first.
            let owners = op.is_owners();
            // What can never be done as it is written may be refused for that instead.
            let unfit = match model.clone().apply(shop, &op) {
                Err(codes)
                    if matches!(
                        op,
                        Op::OldPurchases(..)
                            | Op::CorrectOld(..)
                            | Op::CorrectOldPurchase(..)
                            | Op::Return(.., Some(true), Some(true))
                    ) =>
                {
                    codes
                }
                _ => Vec::new(),
            };
            let unfit = |code: &Value| {
                let shape = [
                    "invalid_amount",
                    "invalid_number",
                    "same_number_twice",
                    "invalid_request",
                ];
                shape.iter().any(|&why| code == why && unfit.contains(&why))
            };
            if !same
                && op.takes_key()
                && !(owners && other.sender != Sender::Owner)
                && rng.chance(30)
            {
                trace.doing = format!(
                    "key of {} reused on {} {}",
                    call.path, other.path, other.body
                );
                let (status, body) = server.post(&other).await;
                if !(status == 422 && unfit(&body["error"])) {
                    assert_eq!(
                        (status, &body["error"]),
                        (409, &json!("idempotency_key_reused"))
                    );
                }
                seen.insert(("reused key", false));
            } else {
                trace.doing = format!("retry of {} {}", call.path, call.body);
                other = call;
                let (status, again) = server.post(&other).await;
                if cross_shop && !model.takes_all[other.shop] {
                    assert_eq!(status, 404);
                    assert_eq!(
                        again,
                        json!({"error":"not_found","detail":{"already_saved":true}})
                    );
                } else if other.path.starts_with("/cash-counts") {
                    assert_eq!(status, 200);
                    // Answers with the day as it is now. The full check compares that day.
                    for field in ["shop_id", "date"] {
                        assert_eq!(again[field], answer[field]);
                    }
                } else {
                    assert_eq!((status, again), (200, answer));
                }
                seen.insert(("retry", true));
                if other.path.starts_with("/old-debts") {
                    seen.insert(("old debts sent again", true));
                }
                if other.path.starts_with("/old-supplier-debts") {
                    seen.insert(("old supplier debts sent again", true));
                }
            }
        } else {
            let (shop, op) = model.generate(&mut rng);
            let key = format!("key-{seed}-{step:05}");
            trace.doing = format!("shop {shop} {op:?}");
            perform(
                &server,
                &mut model,
                &mut rng,
                shop,
                op,
                key,
                seed % 2 == 1,
                &mut posted,
                seen,
            )
            .await;
        }
        // Its own numbers, so that the other steps do not depend on what is done here.
        let mut doors = Rng(seed % 1_000_003 * 1_009 + step as u64);
        let key = format!("orders-{seed}-{step:05}");
        server.with_orders(&mut model, &mut doors, key, seen).await;
        let mut changes = Rng(seed % 1_000_003 * 1_019 + 11 + step as u64);
        if let Some((shop, op)) = model.generate_change(&mut changes) {
            let key = format!("change-{seed}-{step:05}");
            trace.doing = format!("then shop {shop} {op:?}");
            perform(
                &server,
                &mut model,
                &mut changes,
                shop,
                op,
                key,
                seed % 2 == 1,
                &mut posted,
                seen,
            )
            .await;
        }
        let mut ahead = Rng(seed % 1_000_003 * 1_021 + 13 + step as u64);
        if let Some((shop, op)) = model.generate_ahead(&mut ahead) {
            let key = format!("ahead-{seed}-{step:05}");
            trace.doing = format!("then shop {shop} {op:?}");
            perform(
                &server,
                &mut model,
                &mut ahead,
                shop,
                op,
                key,
                seed % 2 == 1,
                &mut posted,
                seen,
            )
            .await;
        }
        let mut unentered = Rng(seed % 1_000_003 * 1_033 + 19 + step as u64);
        if unentered.chance(1) {
            let (product, group) = (unentered.below(UNITS.len()), unentered.pick(&GROUPS));
            trace.doing = format!("then product {product} joins {group:?}");
            server
                .change_product(product, json!({ "group": group }))
                .await;
            model.groups[product] = group;
        } else if let Some((shop, op)) = model.generate_unentered(&mut unentered) {
            let key = format!("unentered-{seed}-{step:05}");
            trace.doing = format!("then shop {shop} {op:?}");
            perform(
                &server,
                &mut model,
                &mut unentered,
                shop,
                op,
                key,
                seed % 2 == 1,
                &mut posted,
                seen,
            )
            .await;
        }
        let mut switches = Rng(seed % 1_000_003 * 1_013 + 7 + step as u64);
        let key = format!("switch-{seed}-{step:05}");
        server
            .turn_switch(&mut model, &mut switches, key, &posted, seen)
            .await;
        server.check_stock(&model);
        server.check_debts(&model);
        server.check_payments(&model);
        server.check_profit(&model).await;
        for shop in 0..SHOPS {
            let (estimated, unknown) = model.presumed_costs(shop);
            if estimated > 0 && unknown > 0 {
                seen.insert(("estimated and unknown cost in one profit report", true));
            }
        }
        server.check_drawers(&model).await;
        if (step + 1) % FULL_CHECK_EVERY == 0 || step + 1 == STEPS {
            server.check_all(&model).await;
        }
    }
    count_met(&model);
}

/// How often each situation with money ahead came up in all runs, and how often a request about it
/// was refused.
static MET: Mutex<BTreeMap<&'static str, usize>> = Mutex::new(BTreeMap::new());

fn count_met(model: &Model) {
    let mut all = MET.lock().unwrap();
    for (name, times) in &model.met {
        *all.entry(name).or_default() += times;
    }
}

/// Posts one fixed step. A sale or a purchase can meet an order or an arrival that is done with,
/// and is then refused for that. It is posted again until it is made, as later steps count on it.
#[allow(clippy::too_many_arguments)]
async fn perform_step(
    server: &Server,
    model: &mut Model,
    rng: &mut Rng,
    shop: usize,
    op: Op,
    key: String,
    posted: &mut Vec<(Call, Value, bool)>,
    seen: &mut Seen,
) {
    let made = |model: &Model| (model.sales.len(), model.purchases.len());
    let mut wanted = model.clone();
    let done = wanted.apply(shop, &op).is_ok();
    let before = made(model);
    let new = done && made(&wanted) != before;
    for again in 0..50 {
        let key = match again {
            0 => key.clone(),
            _ => format!("{key}-{again}"),
        };
        perform(
            server,
            model,
            rng,
            shop,
            op.clone(),
            key,
            true,
            posted,
            seen,
        )
        .await;
        if !new || made(model) != before {
            return;
        }
    }
    panic!("never made: {op:?}");
}

/// Posts one operation and holds the server's answer against the model's.
#[allow(clippy::too_many_arguments)]
async fn perform(
    server: &Server,
    model: &mut Model,
    rng: &mut Rng,
    shop: usize,
    op: Op,
    key: String,
    recheck: bool,
    posted: &mut Vec<(Call, Value, bool)>,
    seen: &mut Seen,
) {
    // Often the clerk answers, where they may.
    let (op, shop) = model.for_clerk(op, shop, &key);
    let mut call = server.call(model, shop, &op, key);
    server.say_version(&mut call).await;
    // Its own numbers, so that the run's operations do not depend on what is added here.
    let mut aside = Rng(call
        .key
        .bytes()
        .fold(0, |n, b| (n * 131 + u64::from(b)) % 1_000_000_007));
    let mut next = model.clone();
    let mut expected = next.apply(shop, &op);
    // Whether a preview minds what is paid is not said, so it is not sent.
    let overpaid = |codes: &Vec<_>| codes.contains(&"paid_more_than_due");
    if matches!(op, Op::Purchase(..)) && !expected.as_ref().is_err_and(overpaid) && rng.chance(25) {
        let mut preview = call.clone();
        preview.path = "/purchases/preview".into();
        for field in ["paid_cents", "method_id", "freight_method_id"] {
            preview.body.as_object_mut().unwrap().remove(field);
        }
        let (status, body) = server.post(&preview).await;
        match &expected {
            Ok(fields) => {
                assert_eq!(status, 200, "preview: model accepts, server says {body}");
                assert_subset(&fields["lines"], &body["lines"]);
            }
            Err(codes) => {
                let code = body["error"].as_str().unwrap_or_default();
                assert!(codes.contains(&code), "preview {codes:?}: {status} {body}");
            }
        }
        seen.insert(("preview", expected.is_ok()));
        server.check_stock(model);
    }
    // Only a return that names its sale can be about only that sale. "No" is like leaving it out.
    if matches!(op, Op::Loose(..)) {
        match Rng(aside.0 + 1).below(4) {
            0 => {
                let mut wrong = call.clone();
                wrong.key.push_str("-only");
                wrong.body["only_this_sale"] = true.into();
                let (status, body) = server.post(&wrong).await;
                let code = body["error"].as_str().unwrap_or_default();
                // Which of several broken rules is told first is not said.
                let also = expected.as_ref().is_err_and(|codes| codes.contains(&code));
                assert!(
                    (status, code) == (422, "invalid_request") || also,
                    "only this sale, without a sale: {status} {body}"
                );
                if code == "invalid_request" {
                    seen.insert(("return of only its sale without a sale", false));
                }
                server.check_stock(model);
                server.check_debts(model);
            }
            1 => call.body["only_this_sale"] = false.into(),
            _ => {}
        }
    }
    // A sale of an order, or a purchase of what came in at the door.
    let door = server
        .at_the_door(model, shop, &op, &mut call, &mut aside)
        .await;
    let (mut joined, mut sold_order) = (None, None);
    if let Some(i) = door {
        let sale = matches!(op, Op::Sale(..));
        // A sale is refused when the order was cancelled, or became another sale meanwhile.
        // This is told before the other rules of the request.
        let refused = if sale {
            let order = &model.orders[i];
            let was_seen = call.body["seen_sales"].as_u64().unwrap_or(0);
            if order.cancelled {
                let got = server.post(&call).await;
                let code = got.1["error"].as_str().unwrap_or_default();
                let fits = ["not_open", "unknown_reference", "already_sold"];
                assert!(
                    (400..500).contains(&got.0)
                        && (fits.contains(&code)
                            || expected.as_ref().is_err_and(|codes| codes.contains(&code))),
                    "sale of a cancelled order: {got:?}"
                );
                seen.insert(("sale of a cancelled order", false));
                assert_eq!(server.post(&call).await, got, "refused retry");
                server.check_door(model).await;
                return;
            }
            let newest = order.sales.last().map(|&v| model.sales[v].id);
            (was_seen != order.sales.len() as u64).then(|| {
                let detail = json!({ "sale_id": newest, "seen_sales": order.sales.len() });
                ("already_sold", detail)
            })
        } else {
            // A correction may name what the purchase it replaces was joined to.
            let replaced = match op {
                Op::Replace(index, ..) => Some(index),
                _ => None,
            };
            // A purchase that cannot be replaced at all is told before that.
            let gone = matches!(op, Op::Replace(..))
                && expected.as_ref().is_err_and(|codes| {
                    codes.contains(&"not_found")
                        || codes.contains(&"already_voided")
                        || codes.contains(&"purchase_has_returns")
                        || codes.contains(&"old_debt")
                });
            let taken = model.arrivals[i]
                .voucher
                .filter(|&v| Some(v) != replaced && !gone);
            taken.map(|voucher| {
                let id = model.purchases[voucher].id;
                ("already_entered", json!({ "purchase_id": id }))
            })
        };
        if let Some((code, detail)) = refused {
            let got = server.post(&call).await;
            assert_eq!(got, (409, json!({ "error": code, "detail": detail })));
            seen.insert((code, false));
            assert_eq!(server.post(&call).await, got, "refused retry");
            server.check_door(model).await;
            return;
        }
        // Again, as the model may have a new order or arrival by now.
        next = model.clone();
        expected = next.apply(shop, &op);
        if expected.is_ok() {
            if sale {
                let voucher = next.sales.len() - 1;
                next.orders[i].sales.push(voucher);
                joined = Some(if next.orders[i].sales.len() > 1 {
                    "another sale of an order"
                } else {
                    "sale of an order"
                });
                sold_order = Some(i);
            } else {
                next.arrivals[i].voucher = Some(next.purchases.len() - 1);
                joined = Some("purchase of an arrival");
            }
        }
    }
    // Now and then someone with an old screen comes first. Not before a request that is already
    // about an old debt, as what is right is taken from the request, nor before a correction with
    // a negative amount, nor before a return that needs a customer, as it is not said which is told
    // first.
    if aside.chance(10)
        && !matches!(op, Op::CustomerPays(_, _, off, ..) | Op::Payback(_, _, off, _)
            | Op::OldAhead(_, _, off, _) if off != 0)
        && !(matches!(
            op,
            Op::CorrectOld(..) | Op::CorrectOldPurchase(..) | Op::Payback(..) | Op::OldAhead(..)
        ) && expected.as_ref().is_err_and(|codes| {
            codes.contains(&"due_changed") || codes.contains(&"invalid_amount")
        }))
        && !(matches!(op, Op::Return(..))
            && expected
                .as_ref()
                .is_err_and(|codes| codes.contains(&"credit_needs_customer")))
        && let Some(old) = server.outdated(model, &op, &call, &mut aside)
    {
        server
            .refuse_old_screen(model, &next, shop, &op, old, &expected, seen)
            .await;
    }
    seen.extend(joined.map(|name| (name, true)));
    if let Op::Loose(lines, ..) = &op {
        // Its own numbers again.
        let mut people = Rng(aside.0 + 2);
        server
            .try_loose(model, lines, &expected, &mut call, &mut people, seen)
            .await;
    }
    server.try_answer(model, &op, &call, &mut aside, seen).await;
    if let Op::Approve(index, _, by) = op {
        // What is shown of it just before says the same as approving it does.
        server.check_wish(model, index).await;
        let typed = model.typed(&model.wishes[index]);
        if by != CLERK {
            server.try_clerk(model, index, &call, &expected, seen).await;
        } else if typed == Typed::Fine && expected.is_ok() {
            seen.insert(("correction approved without the right to type prices", true));
            if model.at_own_price(&model.wishes[index]) {
                seen.insert(("correction at a price of its sale", true));
            }
            if model.at_new_price(&model.wishes[index]) {
                seen.insert(("correction at a price that came on the list since", true));
            }
        }
    }
    let (status, body) = server.post(&call).await;
    if call.sender != Sender::Owner {
        assert_blind(&body);
    }
    seen.insert((op.kind(), expected.is_ok()));
    let keeps = matches!(op, Op::Return(.., Some(true)) | Op::Loose(.., Some(true)));
    let about = match &op {
        Op::Ask(_) => next.wishes.len().checked_sub(1),
        Op::Approve(index, ..) | Op::Refuse(index, ..) | Op::Withdraw(index) => Some(*index),
        _ => None,
    };
    match expected {
        Ok(mut fields) => {
            assert_eq!(status, 200, "model accepts, server says {body}");
            if matches!(op, Op::AdjustMany(..)) {
                server.name_products(&mut fields);
            }
            assert_subset(&fields, &body);
            // Remember whose balance the answer reveals before the payment clears it.
            // A customer receipt includes the whole balance, including debts left unpaid.
            let cross_shop = match &op {
                Op::Receipt(i, ..) => model.sales[*i].shop != shop,
                Op::CustomerPays(who, ..) => model
                    .debts(shop, *who)
                    .iter()
                    .any(|&i| model.sales[i].shop != shop),
                _ => false,
            };
            // Sales that became owed again, or were paid by themselves.
            let repaid: Vec<usize> = (0..model.sales.len())
                .filter(|&i| {
                    let state = |s: &Sale| (s.paid, s.credited, s.ahead);
                    state(&model.sales[i]) != state(&next.sales[i])
                })
                .collect();
            *model = next;
            model.watch_drawers();
            if sold_order.is_some() && model.sales.last().is_some_and(|s| s.ahead > 0) {
                model.meet("sale of an order paid with money ahead");
            }
            server.learn_ids(model, &op, &body).await;
            if keeps {
                // The money is added once, however often the request comes. What is there is
                // compared below.
                let again = server.post(&call).await;
                assert_eq!(again, (200, body.clone()), "kept rest again");
            }
            if let Some(i) = sold_order {
                server.check_order(model, i, seen).await;
                server.check_missed(model, shop, None, seen).await;
            }
            if matches!(op, Op::Drawer(..)) {
                let newest = body["counts"].as_array().and_then(|counts| counts.last());
                let id = newest.and_then(|count| count["id"].as_i64());
                model.counts[shop].last_mut().unwrap().id = id.expect("count id");
            }
            let touched = match &op {
                Op::Transfer(..) => model.transfers.last(),
                Op::Count(index, _) | Op::Settle(index, _) | Op::Correct(index, _) => {
                    model.transfers.get(*index)
                }
                _ => None,
            };
            if let Some(transfer) = touched {
                server.check_transfer(transfer).await;
            }
            // Often enough to catch a false alarm, without slowing every seed.
            let rechecked = matches!(
                op,
                Op::VoidPurchase(_)
                    | Op::Replace(..)
                    | Op::Loose(..)
                    | Op::Count(..)
                    | Op::Settle(..)
                    | Op::Correct(..)
                    | Op::Link(..)
                    | Op::Check(..)
                    | Op::SendBack(..)
                    | Op::VoidBack(_)
                    | Op::Approve(..)
                    | Op::OldPurchases(..)
                    | Op::CorrectOldPurchase(..)
            );
            if rechecked && recheck {
                server.check_stock(model);
                server.check_books();
            }
            let back = match &op {
                Op::SendBack(..) => model.backs.last(),
                Op::Receive(index, ..) | Op::VoidBack(index) | Op::VoidRefund(index, _) => {
                    model.backs.get(*index)
                }
                _ => None,
            };
            if let Some(back) = back {
                server.check_back(model, back).await;
                if let Some(purchase) = back.purchase.filter(|&p| !model.purchases[p].voided) {
                    server.check_purchase(model, purchase).await;
                }
            }
            if matches!(
                op,
                Op::SendBack(..)
                    | Op::Receive(..)
                    | Op::VoidBack(_)
                    | Op::VoidRefund(..)
                    | Op::Purchase(..)
                    | Op::Replace(..)
                    | Op::VoidPurchase(_)
                    | Op::Pay(..)
                    | Op::VoidPayment(..)
                    | Op::OldPurchases(..)
                    | Op::CorrectOldPurchase(..)
            ) {
                server.check_supplier_debts(model).await;
                server.check_suppliers(model).await;
                server.check_old_purchases(model).await;
            }
            // These may move what returns took off to other purchases of the supplier.
            let moved = match &op {
                Op::CorrectOldPurchase(index, ..) | Op::VoidPayment(index, _) => {
                    let purchase = &model.purchases[*index];
                    purchase
                        .old
                        .is_some()
                        .then_some((purchase.supplier, purchase.shop))
                }
                Op::VoidBack(index) | Op::VoidRefund(index, _) => {
                    let back = &model.backs[*index];
                    Some((back.supplier, back.shop))
                }
                _ => None,
            };
            if let Some(whose) = moved {
                for back in &model.backs {
                    if (back.supplier, back.shop) == whose {
                        server.check_back(model, back).await;
                    }
                }
                for (i, purchase) in model.purchases.iter().enumerate() {
                    if (purchase.supplier, purchase.shop) == whose && !purchase.voided {
                        server.check_purchase(model, i).await;
                    }
                }
            }
            let changed = match &op {
                Op::OldPurchases(debts, _) => {
                    model.purchases.len() - debts.len()..model.purchases.len()
                }
                Op::CorrectOldPurchase(index, ..)
                | Op::Pay(index, ..)
                | Op::VoidPayment(index, _) => *index..*index + 1,
                _ => 0..0,
            };
            for purchase in changed {
                server.check_purchase(model, purchase).await;
            }
            if matches!(op, Op::OldPurchases(..) | Op::CorrectOldPurchase(..)) {
                server.check_purchase_lists(model).await;
            }
            if matches!(op, Op::Link(..) | Op::Prices(..)) {
                server.check_prices(model).await;
            }
            let money = matches!(
                op,
                Op::Sale(..)
                    | Op::Receipt(..)
                    | Op::CustomerPays(..)
                    | Op::Payback(..)
                    | Op::OldAhead(..)
                    | Op::Offline(..)
                    | Op::Return(..)
                    | Op::Loose(..)
                    | Op::Approve(..)
                    | Op::VoidReceipt(_)
                    | Op::Switch(..)
                    | Op::OldDebts(..)
                    | Op::CorrectOld(..)
            );
            if money {
                server.check_customers(model).await;
                server.check_ahead(model).await;
                if matches!(
                    op,
                    Op::VoidReceipt(_)
                        | Op::OldAhead(..)
                        | Op::Receipt(..)
                        | Op::CorrectOld(..)
                        | Op::Return(..)
                        | Op::Approve(..)
                ) {
                    for sale in repaid {
                        server.check_sale(model, sale).await;
                    }
                }
                let new = model.sales.last();
                if matches!(op, Op::Offline(..))
                    || matches!(op, Op::Sale(..)) && new.is_some_and(|s| s.ahead > 0)
                {
                    server.check_sale(model, model.sales.len() - 1).await;
                }
                let touched = match &op {
                    Op::CustomerPays(..) => model.receipts.last(),
                    Op::VoidReceipt(index) => model.receipts.get(*index),
                    _ => None,
                };
                for &(sale, _) in touched.map_or(&[][..], |r| &r.parts) {
                    server.check_sale(model, sale).await;
                }
            }
            if matches!(op, Op::OldDebts(..) | Op::CorrectOld(..)) {
                server.check_debt_report(model).await;
                server.check_old_debts(model).await;
                server.check_sale_lists(model).await;
                server.check_voucher_report(model).await;
                let changed = match &op {
                    Op::OldDebts(debts, _) => model.sales.len() - debts.len()..model.sales.len(),
                    Op::CorrectOld(index, ..) => *index..*index + 1,
                    _ => 0..0,
                };
                for sale in changed {
                    server.check_sale(model, sale).await;
                }
            }
            if matches!(op, Op::Switch(..) | Op::CashAmounts(..)) {
                // These leave out whether goods come back without a voucher.
                server.check_switches(model).await;
            }
            if matches!(op, Op::Return(..) | Op::Loose(..)) {
                model.returns.last_mut().unwrap().by = call.sender;
                if let Sender::Helper(h) = call.sender {
                    seen.insert((HELPERS[h].did, true));
                }
                let back = model.returns.last().unwrap();
                server.check_return(model, back).await;
                for &(sale, _) in &back.credits {
                    server.check_sale(model, sale).await;
                }
                // Also the history of some customer and product.
                let (who, product) = (aside.below(CUSTOMERS), aside.below(UNITS.len()));
                server.check_history(model, back.shop, who, product).await;
            }
            if let Op::Approve(index, ..) = &op {
                server.check_approved(model, *index, seen).await;
            }
            if matches!(op, Op::Adjust(.., true) | Op::AdjustMany(_, true)) {
                server.check_lost(model).await;
            }
            seen.extend(model.noted.iter().map(|&name| (name, true)));
            if matches!(op, Op::Offline(..)) {
                // The same key at `POST /sales` would be another sale, so it is used up here.
                assert_eq!(server.post(&call).await, (200, body), "offline sale again");
            } else if op.takes_key() {
                posted.push((call, body, cross_shop));
            }
        }
        Err(codes) => {
            let code = body["error"].as_str().unwrap_or_default();
            assert!(
                (400..500).contains(&status) && codes.contains(&code),
                "model refuses with {codes:?}, server says {status} {body}"
            );
            // What is right is said with the refusal of what was seen or paid.
            let right = match &op {
                Op::Payback(who, ..) if code == "ahead_changed" => {
                    assert_eq!(status, 409, "{body}");
                    Some(json!({ "seen_ahead_cents": model.has_ahead(shop, *who) }))
                }
                Op::Payback(who, ..) if code == "more_than_ahead" => {
                    assert_eq!(status, 422, "{body}");
                    Some(json!({ "ahead_cents": model.has_ahead(shop, *who) }))
                }
                Op::OldAhead(who, ..) if code == "amount_changed" => {
                    assert_eq!(status, 409, "{body}");
                    Some(json!({ "seen_amount_cents": model.from_before[shop][*who] }))
                }
                Op::OldAhead(..) | Op::VoidReceipt(_) if code == "money_given_back" => {
                    assert_eq!(status, 409, "{body}");
                    model.meet(match &op {
                        Op::OldAhead(..) => "money from before refused, as it was given back",
                        _ => "void refused, as the rest was given back",
                    });
                    Some(json!({ "missing_cents": next.missing }))
                }
                Op::CustomerPays(who, ..) if code == "due_changed" => {
                    seen.insert(("customer payment with an old due", false));
                    Some(json!({ "seen_due_cents": model.owed(shop, *who) }))
                }
                Op::CorrectOld(index, _, saw, _) if code == "due_changed" => {
                    assert_eq!(status, 409, "{body}");
                    let sale = &model.sales[*index];
                    if saw.0 == sale.due() {
                        seen.insert(("old total of an old debt with the right due", false));
                    }
                    Some(both_seen(sale))
                }
                Op::CorrectOld(index, ..) if code == "less_than_paid" => {
                    assert_eq!(status, 422, "{body}");
                    seen.insert(("old debt corrected to less than was paid", false));
                    Some(json!({ "paid_cents": model.sales[*index].given() }))
                }
                Op::CorrectOldPurchase(index, goods, saw, _) if code == "due_changed" => {
                    assert_eq!(status, 409, "{body}");
                    if model.typed_purchases.contains(&(*index, *goods, *saw)) {
                        seen.insert(("old supplier debt corrected twice", false));
                    }
                    if *goods < model.purchases[*index].paid() {
                        seen.insert(("old goods told before less than paid", false));
                    }
                    Some(json!({ "seen_goods_cents": model.purchases[*index].goods }))
                }
                Op::CorrectOldPurchase(index, ..) if code == "less_than_paid" => {
                    assert_eq!(status, 422, "{body}");
                    Some(json!({ "paid_cents": model.purchases[*index].paid() }))
                }
                Op::CustomerPays(who, ..) if code == "paid_more_than_due" => {
                    seen.insert(("customer payment above what is owed", false));
                    Some(json!({ "due_cents": model.owed(shop, *who) }))
                }
                Op::Return(sale, lines, _, _, only, _) if code == "refund_changed" => {
                    let only = only.unwrap_or(false);
                    seen.insert(if only {
                        ("old refund of a return of only its sale", false)
                    } else {
                        ("old refund of a return of a sale", false)
                    });
                    let worth = model.worth(*sale, lines).unwrap();
                    let refund = model.refund_of_sale(shop, *sale, only, worth);
                    Some(json!({ "seen_refund_cents": refund }))
                }
                Op::Ask(asked) if code == "returned_changed" => {
                    seen.insert(("old returns of a corrected sale", false));
                    let line = asked.less.iter().find(|l| l.2 != 0).unwrap().0;
                    let line = &model.sales[asked.sale].lines[line];
                    Some(json!({ "sale_line_id": line.id, "seen_returned_qty": line.returned }))
                }
                Op::Ask(asked) if code == "returned_more_than_sold" => {
                    seen.insert(("correction above what is left", false));
                    let left = |l: &&(usize, i64, i64)| {
                        let line = &model.sales[asked.sale].lines[l.0];
                        l.1 > line.qty - line.returned
                    };
                    let line = asked.less.iter().find(left).unwrap().0;
                    let line = &model.sales[asked.sale].lines[line];
                    let left = line.qty - line.returned;
                    Some(json!({ "sale_line_id": line.id, "returnable": left }))
                }
                Op::Approve(index, ..) | Op::Refuse(index, ..) | Op::Withdraw(index)
                    if code == "already_answered" =>
                {
                    Some(json!({ "status": model.wishes[*index].status }))
                }
                Op::Approve(index, ..) if code == "refund_changed" => {
                    seen.insert(("old refund of a correction", false));
                    let refund = model.refund_of_wish(&model.wishes[*index]).map(|r| r.0);
                    Some(json!({ "seen_refund_cents": refund }))
                }
                Op::Approve(index, ..) if code == "pack_changed" => {
                    let wish = &model.wishes[*index];
                    let items = wish.asked.more.iter().flat_map(|more| &more.items);
                    let mut codes = items.map(|item| item.product).zip(&wish.prices);
                    if codes.all(|(code, then)| model.stock_of(code).1 == then.holds.1) {
                        seen.insert(("as many of other goods in a code", false));
                    }
                    let code = server.repacked_id(model, wish);
                    Some(json!({ "product_id": code }))
                }
                Op::Loose(lines, who, ..) if code == "refund_changed" => {
                    seen.insert(("old refund of a return without a sale", false));
                    let worth = lines.iter().map(|l| l.1 * l.2).sum();
                    Some(json!({ "seen_refund_cents": model.refund_of(shop, *who, worth) }))
                }
                _ => None,
            };
            if let Some(right) = right {
                assert_eq!(body["detail"], right, "{body}");
            }
            if let Op::CorrectOld(..) = op {
                if code == "invalid_request" {
                    assert_eq!(status, 422, "{body}");
                    seen.insert(("old debt corrected in both ways or in none", false));
                }
                server.check_old_debts(model).await;
                server.check_ahead(model).await;
            }
            if matches!(op, Op::Payback(..) | Op::OldAhead(..)) {
                model.meet(match code {
                    "ahead_changed" => "refused payback: ahead_changed",
                    "more_than_ahead" => "refused payback: more_than_ahead",
                    "invalid_amount" => "refused payback or amount from before: invalid_amount",
                    "amount_changed" => "refused amount from before: amount_changed",
                    "forbidden" => "refused amount from before: forbidden",
                    "money_given_back" => "refused amount from before: money_given_back",
                    _ => "refused payback to an unknown customer",
                });
                server.check_ahead(model).await;
            }
            if keeps {
                let name = match code {
                    "invalid_request" => {
                        assert_eq!(status, 422, "{body}");
                        "kept rest of a return of only its sale"
                    }
                    "credit_needs_customer" => match op {
                        Op::Loose(..) => "kept rest without a sale or a customer",
                        _ => "kept rest of a sale without a customer",
                    },
                    "refund_changed" => "old refund of a return that leaves the rest",
                    _ => "kept rest of more than was sold",
                };
                model.meet(name);
                seen.insert((name, false));
                server.check_ahead(model).await;
                server.check_debts(model);
            }
            if matches!(op, Op::AdjustMany(..)) {
                let told = next.refused.iter().find(|r| r.0 == code);
                let mut detail = told.map_or(Value::Null, |r| r.1.clone());
                server.name_products(&mut detail);
                let (at, name) = match code {
                    "invalid_line_count" => (422, "many refused for their number"),
                    "product_repeated" => (422, "many refused for repeated stock"),
                    "stock_changed" => (409, "many refused for changed stock"),
                    "not_enough_stock" => (409, "many refused for too large a taking"),
                    "cost_unknown" => (422, "many refused for an unknown cost"),
                    _ => (422, "many refused for a line of nothing"),
                };
                assert_eq!(status, at, "{body}");
                if code == "stock_changed" || code == "not_enough_stock" {
                    assert_eq!(body["detail"], detail, "{body}");
                    if detail["lines"].as_array().is_some_and(|l| l.len() > 1) {
                        seen.insert(("many refused for several changed stocks", false));
                    }
                } else if code != "invalid_line_count" {
                    assert_eq!(body["detail"]["product_id"], detail["product_id"], "{body}");
                }
                seen.insert((name, false));
            }
            if matches!(op, Op::CustomerPays(..) | Op::Payback(..)) && code == "not_found" {
                assert_eq!(status, 404);
                seen.insert(match op {
                    Op::Payback(..) => ("payback to an unknown customer", false),
                    _ => ("unknown customer paying", false),
                });
            }
            if matches!(op, Op::VoidReceipt(_)) && code == "credit_needs_customer" {
                seen.insert(("void of money of a sale without a customer", false));
            }
            if let Op::VoidPurchase(index) = &op
                && code == "goods_already_used"
            {
                assert_eq!(status, 409);
                seen.insert(if model.purchases[*index].frozen {
                    ("void refused after a link", true)
                } else {
                    ("void refused with the switch off", true)
                });
            }
            seen.extend(codes.iter().map(|&code| (code, false)));
            if code == "old_debt" {
                assert_eq!(status, 409);
                seen.insert(if matches!(op, Op::Replace(..)) {
                    ("replacement of an old supplier debt", false)
                } else {
                    ("void of an old supplier debt", false)
                });
            }
            if let Op::SendBack(sent) = &op
                && sent
                    .purchase
                    .is_some_and(|p| model.purchases[p].old.is_some())
            {
                seen.insert(("return naming an old supplier debt", false));
            }
            if matches!(op, Op::VoidPayment(..)) && code == "already_voided" {
                seen.insert(("payment voided twice", false));
            }
            if matches!(op, Op::Receipt(..)) && code == "not_found" {
                seen.insert(("receipt refused in another shop", false));
            }
            if matches!(op, Op::Approve(..)) {
                if code == "returned_changed" {
                    seen.insert(("goods of a correction came back meanwhile", false));
                }
                if code == "not_enough_stock" {
                    seen.insert(("short sale of a correction", false));
                }
            }
            if matches!(op, Op::Sale(..)) && code == "not_enough_stock" {
                seen.insert(("short sale in a strict shop", false));
            }
            if matches!(op, Op::SendBack(..)) {
                if code == "code_linked_since" {
                    seen.insert(("supplier return refused after a link", false));
                }
                if code == "not_enough_stock" && !model.strict[shop] {
                    seen.insert(("short supplier return where sales may be short", false));
                }
            }
            if let Op::Settle(index, lines) = &op {
                let transfer = &model.transfers[*index];
                let over = |product| {
                    let line = transfer.line_of(product);
                    line.is_some_and(|i| transfer.lines[i].extra() > 0)
                };
                if lines.iter().any(|l| l.2.is_for_missing() && over(l.0)) {
                    seen.insert(("missing settled while something is extra", false));
                }
            }
            if let Op::Settle(_, lines) = &op
                && codes.contains(&"not_enough_stock")
            {
                let lost = |f: &Fate| matches!(f, Fate::LostBySender | Fate::LostByReceiver);
                for (_, _, fate) in lines {
                    if matches!(fate, Fate::AlsoSent) {
                        seen.insert(("also sent beyond the sender's stock", false));
                    }
                    if lost(fate) {
                        seen.insert(("loss refused below zero", false));
                    }
                }
            }
            if matches!(op, Op::Correct(..)) {
                if code == "already_received" {
                    seen.insert(("correction below what arrived", false));
                }
                if code == "not_enough_stock" {
                    seen.insert(("correction beyond the sender's stock", false));
                }
            }
            assert_eq!(server.post(&call).await, (status, body), "refused retry");
        }
    }
    if let Some(index) = about {
        server.check_wish(model, index).await;
        server.check_wishes(model, false).await;
    }
}

/// A sale from before the shop's history comes back only with the right to old returns, whether or
/// not the shop takes goods without a voucher.
#[tokio::test]
async fn an_older_sale_needs_the_right_to_old_returns() {
    let mut model = starting_model(2);
    let server = Server::open(&model).await;
    model.today.clone_from(&server.today);
    let (mut rng, mut posted, mut seen) = (Rng(0), Vec::new(), Seen::new());
    for shop in 0..2 {
        for (step, op) in [bought(2, 11, 97), sold(3)].into_iter().enumerate() {
            let key = format!("older-{shop}-{step}");
            perform(
                &server,
                &mut model,
                &mut rng,
                shop,
                op,
                key,
                false,
                &mut posted,
                &mut seen,
            )
            .await;
        }
    }
    server
        .db
        .run("UPDATE sales SET business_date = business_date - 1");
    assert_eq!(model.without_voucher[..2], [false, true]);
    for shop in 0..2 {
        let back = Op::Return(shop, vec![(0, 1, false)], None, None, None, None);
        for (h, helper) in HELPERS.iter().enumerate() {
            let mut call = server.call(&model, shop, &back, format!("older-{shop}-by-{h}"));
            call.sender = Sender::Helper(h);
            // Whether that right is enough without the one to take returns is not said.
            if helper.old_returns && !helper.returns {
                continue;
            }
            let (status, body) = server.post(&call).await;
            if helper.old_returns {
                assert_eq!(status, 200, "{} in shop {shop}: {body}", helper.name);
            } else {
                let code = body["error"].as_str().unwrap_or_default();
                assert!(
                    matches!((status, code), (404, "not_found") | (403, "forbidden")),
                    "{} in shop {shop}: {status} {body}",
                    helper.name
                );
            }
        }
    }
}

/// Random parts of a few purchase lines go back, with and without an agreed price, and are voided
/// in between. The seeds send too little back to come to a line again after a void.
#[tokio::test]
async fn random_parts_give_the_same_around_voided_ones() {
    let mut model = starting_model(2);
    let server = Server::open(&model).await;
    model.today.clone_from(&server.today);
    let (mut rng, mut posted, mut seen) = (Rng(1), Vec::new(), Seen::new());
    for step in 0..400 {
        let live: Vec<usize> = (0..model.backs.len())
            .filter(|&b| !model.backs[b].voided)
            .filter(|&b| model.backs[b].purchase == model.purchases.len().checked_sub(1))
            .collect();
        let op = if step % 20 == 0 {
            // Whole kyat or not, and often too little for every piece to give something.
            let price = rng.pick(&[40, 60, 150, 97, 10_007]);
            bought(2, 5 + rng.below(8) as i64, price)
        } else if !live.is_empty() && rng.chance(35) {
            Op::VoidBack(rng.pick(&live))
        } else {
            let purchase = model.purchases.len() - 1;
            let bought = &model.purchases[purchase].lines[0];
            let each = bought.net / bought.units;
            let mut line = || BackSent {
                line: 0,
                product: 2,
                qty: rng.pick(&[1, 1, 2, 3]),
                sale_unit: rng.chance(50),
                price: rng
                    .chance(25)
                    .then(|| rng.pick(&[0, each / 2, each, each * 2])),
                bare: false,
            };
            let mut lines = vec![line()];
            if rng.chance(30) {
                lines.push(BackSent {
                    price: None,
                    ..lines[0]
                });
            }
            Op::SendBack(Returning {
                purchase: Some(purchase),
                supplier: None,
                lines,
                received: None,
                method: None,
            })
        };
        let key = format!("parts-{step:03}");
        perform(
            &server,
            &mut model,
            &mut rng,
            2,
            op,
            key,
            false,
            &mut posted,
            &mut seen,
        )
        .await;
        server
            .check_purchase(&model, model.purchases.len() - 1)
            .await;
    }
    server.check_all(&model).await;
    for name in [
        "part after a void giving other than its plain share",
        "part after a void giving nothing",
        "part after a void and beside an agreed price",
        "return capped at what is left",
    ] {
        assert!(seen.contains(&(name, true)), "never exercised: {name}");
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
    let mut seen = run_all(&seeds);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(script(&mut seen));
    let early = early_steps(0, 0).into_iter();
    let early = early.map(|(op, held)| (1, op, None, [held]));
    runtime.block_on(script_by_hand(&mut seen, "early", [4], early));
    runtime.block_on(script_by_hand(&mut seen, "linked", LINKED, linked_steps()));
    runtime.block_on(script_by_hand(&mut seen, "costed", LINKED, costed_steps()));
    runtime.block_on(script_by_hand(&mut seen, "costless", [4], costless_steps()));
    runtime.block_on(script_by_hand(&mut seen, "presumed", [4], presumed_steps()));
    runtime.block_on(script_by_hand(&mut seen, "moved", ROUND, moved_steps()));
    let missing = missing_steps().into_iter();
    let missing = missing.map(|(op, held, _)| (1, op, None, [held]));
    runtime.block_on(script_by_hand(&mut seen, "missing", [4], missing));
    let kept = kept_steps().into_iter().map(|(step, _)| step);
    runtime.block_on(script_by_hand(&mut seen, "kept", [2], kept));
    let mending = mending_steps().into_iter();
    let mending = mending.map(|(op, refused, held, _)| (0, op, refused, [(held, 100 * held)]));
    runtime.block_on(script_by_hand(&mut seen, "mending", [2], mending));
    for (name, steps) in round_steps() {
        runtime.block_on(script_by_hand(&mut seen, name, ROUND, steps));
    }
    let both = [
        "sale",
        "receipt",
        "customer payment",
        "money ahead given back",
        "money ahead from before",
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
        "link",
        "preview",
        "replacement",
        "supplier payment",
        "void payment",
        "broken check",
        "correction",
        "cash move",
        "void cash move",
        "drawer count",
        "accept",
        "void receipt",
        "supplier return",
        "supplier money",
        "void supplier return",
        "void supplier money",
        "old debts",
        "old debt correction",
        "old supplier debts",
        "old supplier debt correction",
        "many corrections",
        "correction asked for",
        "correction approved",
        "correction refused",
        "correction withdrawn",
    ];
    let refusals = [
        "ahead_changed",
        "more_than_ahead",
        "amount_changed",
        "money_given_back",
        "old money ahead",
        "old money from before",
        "already_asked",
        "already_answered",
        "nothing_to_change",
        "old returns of a corrected sale",
        "correction above what is left",
        "old refund of a correction",
        "goods of a correction came back meanwhile",
        "short sale of a correction",
        "correction approved without the right",
        "correction at a typed price without the right",
        "correction at the price of what a code held before",
        "as many of other goods in a code",
        "correction of another shop approved",
        "pack_changed",
        "correction refused without the right",
        "correction withdrawn by somebody else",
        "many refused for their number",
        "many refused for repeated stock",
        "many refused for changed stock",
        "many refused for several changed stocks",
        "many refused for too large a taking",
        "many refused for an unknown cost",
        "many refused for a line of nothing",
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
        "refund_changed",
        "customer payment with an old due",
        "customer payment above what is owed",
        "unknown customer paying",
        "payback to an unknown customer",
        "old refund of a return of a sale",
        "old refund of a return of only its sale",
        "return of only its sale without a sale",
        "kept rest of a return of only its sale",
        "kept rest of a sale without a customer",
        "kept rest without a sale or a customer",
        "kept rest of more than was sold",
        "old refund of a return that leaves the rest",
        "old refund of a return without a sale",
        "old due of a customer",
        "void of money of a sale without a customer",
        "cost_unknown",
        "product_repeated",
        "count_missing",
        "already_received",
        "more_than_the_difference",
        "also sent beyond the sender's stock",
        "missing settled while something is extra",
        "correction below what arrived",
        "correction beyond the sender's stock",
        "discount_too_large",
        "price_missing",
        "unit_price_required",
        "invalid_link",
        "link_too_deep",
        "goods_on_the_way",
        "reason_required",
        "short sale in a strict shop",
        "loss refused below zero",
        "more_than_waiting",
        "payment voided twice",
        "receipt refused in another shop",
        "waiting_for_owner",
        "already_closed",
        "count_first",
        "sender_enters_it",
        "day_changed",
        "more_than_bought",
        "more_than_paid",
        "received_more_than_due",
        "purchase_has_returns",
        "another_supplier",
        "supplier_required",
        "purchase_or_product",
        "code_linked_since",
        "already_sold",
        "sale_of_another_order",
        "sale of a cancelled order",
        "already_entered",
        "changed_since",
        "due_changed",
        "stock_changed",
        "returned_changed",
        "old due of a sale",
        "old due of a purchase",
        "old amount of an old debt",
        "old amount of an old supplier debt",
        "old total of an old debt with the right due",
        "old debt corrected to less than was paid",
        "old debt corrected in both ways or in none",
        "old supplier debt corrected twice",
        "old goods told before less than paid",
        "less_than_paid",
        "void of an old supplier debt",
        "replacement of an old supplier debt",
        "return naming an old supplier debt",
        "same_number_twice",
        "invalid_number",
        "already_exists",
        "forbidden",
        "old money still open",
        "old stock",
        "old returns of a sale",
        "old returns of a purchase",
        "old shop",
        "old customer",
        "old value told before another rule",
        "another rule told before the old value",
    ];
    let met = MET.lock().unwrap().clone();
    for (name, times) in &met {
        println!("{times:6} {name}");
    }
    let situations = [
        "offline sale",
        "sale paid ahead owed again in part",
        "old debt paid ahead owed again",
        "sale paid ahead owed again after money was handed back",
        "several sales paid ahead owed again",
        "all money ahead given back",
        "part of the money ahead given back",
        "money from before set to what it was",
        "money from before raised",
        "money from before raised and paying debts",
        "money from before lowered while it was there",
        "money from before lowered after it was used",
        "offline sale to a customer with money ahead",
        "payment ahead by somebody who owes nothing",
        "payment of a debt with a rest",
        "payment for another shop's sale with a rest",
        "payment ahead while another shop is owed",
        "payment that may leave a rest and does not",
        "void of a rest that was there",
        "void of a rest that was all used",
        "void of a rest that was used in part",
        "void of a payment of debts with a rest",
        "debt of a voided payment paid with money ahead",
        "the same in another shop than took the payment",
        "old debt raised and paid with money ahead",
        "sale paid at once leaving the money ahead",
        "sale on credit wholly paid with money ahead",
        "sale on credit partly paid with money ahead",
        "sale paid in money and with money ahead",
        "new sale of a correction paid with money ahead",
        "correction of a sale paid with money ahead",
        "return of a sale paid with money ahead",
        "return handed out in money beside money ahead",
        "return that may leave a rest and does not",
        "rest of a return of a sale kept",
        "rest of a return without a sale kept",
        "rest of a return kept for somebody who owes nothing",
        "rest of a return kept after clearing debts",
        "rest of a return kept after clearing another shop's sale",
        "rest of a return of a sale paid with money ahead kept",
        "rest of a return kept where payments for all shops are taken",
        "rest of a return kept while another shop is owed",
        "rest of a return kept beside money ahead",
        "debt or sale paid with the rest of a return",
        "rest of a return given back in money",
        "used rest of a voided payment made up for by a return",
        "old debt paid with money ahead when it was entered",
        "old debts entered for more than the money ahead",
        "sale of an order paid with money ahead",
        "correction with less",
        "correction with more",
        "correction with less and more",
        "correction handing nothing back",
        "correction handing money back",
        "correction at the price of before",
        "correction at a price of its sale",
        "correction at a price that came on the list since",
        "correction approved without the right to type prices",
        "correction selling goods that it brings back",
        "correction after the drawer was counted",
        "correction approved after other goods came back",
        "correction refused after its goods came back",
        "correction withdrawn after its goods came back",
        "corrected sale asked about again",
        "new sale of a correction joins the order",
        "sale of a correction for another customer joins the order",
        "corrected goods of an order not sent",
        "goods that were not found",
        "goods that were not found counted",
        "several products corrected at once",
        "many corrections costed by the newest",
        "void re-costing goods found without a cost",
        "pack among many corrections",
        "pack corrected without a cost",
        "pack stock rounded down after many",
        "old version of what is as sent",
        "sale of an order",
        "another sale of an order",
        "sale named on an order",
        "sale taken off an order",
        "order of several lines sold",
        "order line wholly sent",
        "order line partly sent",
        "part of a pack sent",
        "order settled",
        "order unsettled",
        "order cancelled",
        "missed",
        "missed in pieces",
        "missed settled",
        "missed of a cancelled order",
        "missed had again",
        "missed of an inactive product",
        "purchase of an arrival",
        "arrival open again after a void",
        "arrival following a replacement",
        "sale below zero with a known cost",
        "sale below zero without a known cost",
        "sale while already below zero",
        "stock below zero partly covered with a correction",
        "stock below zero wholly covered with a correction",
        "stock below zero covered by a transfer arrival",
        "stock below zero covered by a return",
        "void replay going below zero",
        "void replay covering below zero",
        "link of a code below zero",
        "replacement of goods already used",
        "replayed shortage costed by last_in",
        "replayed shortage costed by the first entered cost",
        "replayed shortage costed by the booked cost",
        "replayed shortage costed by its own estimate",
        "void keeping an estimate that would be another today",
        "sale at an estimated cost",
        "free goods at an estimated cost",
        "packs at an estimated cost",
        "free goods at an unknown cost",
        "unknown cost after both discounts",
        "unknown cost without a group",
        "unknown cost without a price",
        "unknown cost with too few others",
        "presumed cost of goods that were partly there",
        "return cancelling pieces at a presumed cost",
        "presumed cost cancelled that is not the average",
        "presumed cost cancelled as far as it was still owed",
        "last missing piece cancelled with all that was left",
        "replayed return cancelling pieces at their own presumed cost",
        "return of a sale at a presumed cost whose goods came in",
        "broken goods of a sale at a presumed cost found good",
        "link below zero to a code that never had a cost",
        "estimated and unknown cost in one profit report",
        "void leaving the shop below zero",
        "void refused with the switch off",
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
        "count above what was sent with goods on the way",
        "extra ended by a lower recount",
        "a partial settlement leaves something extra",
        "correction upwards resolving an extra",
        "correction upwards on goods still on the way",
        "count of exactly what a correction added",
        "correction downwards after a short count",
        "correction downwards before counting",
        "new product added by a correction",
        "void with a cost correction after a corrected transfer",
        "transfer counted again",
        "recount below the miscounted settlement",
        "higher recount after miscounted units were taken back",
        "found goods the receiver holds",
        "found goods the receiver has none of",
        "found after a loss",
        "found goods that never had a cost",
        "arrival that says nothing of the cost",
        "voided supplier return that says nothing of the cost",
        "linked stock that says nothing of the cost",
        "unknown cost as others cost more than their price",
        "void while goods are on the way",
        "void re-costing goods on the way",
        "arrival of goods re-costed on the way",
        "zero-cost purchase",
        "zero-cost opening",
        "zero-cost count",
        "line discount on a sale",
        "voucher discount on a sale",
        "line discount on a purchase",
        "voucher discount on a purchase",
        "sale discount split in kyat",
        "purchase discount split in kyat",
        "whole kyat line returned unevenly",
        "supplier return rounded to whole kyat",
        "free goods on a sale",
        "free goods on a purchase",
        "free goods that paid freight",
        "discounted line returned in parts",
        "void of a purchase with free goods",
        "purchase lines merged",
        "pack and piece bought together",
        "pack sold",
        "pack sold at its own price",
        "pack sold at the price that follows",
        "packing code given its own price",
        "packing code's own price removed",
        "pack bought",
        "pack returned",
        "pack returned without its sale",
        "pack transferred",
        "pack and piece merged on a transfer",
        "pack settled",
        "link of a code that holds stock",
        "link changed",
        "unlink",
        "return after a link",
        "return after unlinking",
        "void replaying a link",
        "void refused after a link",
        "loose return after a free inflow",
        "broken return of a sale",
        "broken return without a sale",
        "sound return after a broken one",
        "broken goods of a sale found good",
        "broken goods without a sale found good",
        "found good after the cost changed",
        "found good where the shop holds some",
        "void re-costing goods found good",
        "broken line decided in parts with a remainder",
        "purchase partly paid",
        "replacement keeping payments",
        "replacement lowering a payment",
        "replacement voiding a payment by lowering",
        "supplier payment voided",
        "purchase with payments voided",
        "receipt taken in another shop",
        "customer payment over several sales",
        "customer payment paying a sale in part",
        "customer payment for another shop's sale",
        "customer payment for sales of several shops",
        "customer payment leaving another shop's debt",
        "void of a payment for several sales",
        "receipt voided after money was handed back",
        "return taken off its own sale",
        "return taken off another sale",
        "return taken off several sales",
        "return taken off another shop's sale",
        "return without a sale taken off a debt",
        "return without a sale or a customer",
        "return wholly taken off debts",
        "return partly taken off and partly handed back",
        "money handed back while another shop is owed",
        "return with the right refund seen",
        "return of only its sale handed back past another debt",
        "return of only its sale taken off it before another debt",
        "return of only its sale partly taken off and partly handed back",
        "return of only its sale wholly taken off it",
        "return of only its sale keeping what other goods had cleared",
        "return of only its sale, paid in money and with money ahead",
        "return of only its sale, paid only with money ahead",
        "return of only its sale, which another return had taken something off",
        "return of only its sale handing back a part and keeping a part",
        "return of only its sale keeping all of the rest",
        "return of only its sale keeping more, as money went back before",
        "another debt paid at once with what a return of only its sale left",
        "new sale of a correction paid with what its return left",
        "new sale of a correction paid before an older debt",
        "another debt paid with what a correction left",
        "old debt corrected to what it was in all",
        "old debt corrected in all after money or goods came for it",
        "old debt corrected in all to what was given for it",
        "old debt corrected in all giving money ahead free",
        "old debt corrected in all paid with more money ahead",
        "sale at a customer's price",
        "shop price where the customer's level has none",
        "sale paid in parts",
        "money taken other than in cash",
        "refund other than in cash",
        "transport keeping its method",
        "cash moved between shops",
        "count right within the difference",
        "drawer changed after a count",
        "drawer back at the amount that was counted",
        "counted again after a change",
        "owner counting after five wrong counts",
        "owner counting after ten wrong counts in all",
        "day accepted by the owner",
        "changed day accepted",
        "accepted day opened again",
        "day closed at the accepted amount",
        "changed day left to the owner",
        "cash amounts changed after a count",
        "replacement changing how payments were made",
        "added payment made like the newest",
        "return taken off its own purchase",
        "return taken off another purchase",
        "return taken off two purchases",
        "credit freed by voiding its purchase",
        "replacement of a credited purchase",
        "replacement by another supplier",
        "return capped at what is left",
        "part after a void giving other than its plain share",
        "part after a void giving nothing",
        "part after a void and beside an agreed price",
        "free goods sent back",
        "line returned in parts",
        "pack sent back",
        "supplier return after a link",
        "purchase line sent back in purchase units",
        "purchase line sent back in sale units",
        "goods sent back without their purchase",
        "goods without their purchase sent back in sale units",
        "goods sent back at a typed price of a line",
        "money with a supplier return",
        "supplier left owing",
        "supplier money received later",
        "void of a return that had credits",
        "void of a return that had money",
        "void of a return after a re-cost",
        "voided return covering below zero with a correction",
        "void re-costing goods sent back",
        "supplier return after its link changed",
        "supplier return of goods whose code became a pack",
        "replacement of a purchase settled by credit",
        "old debts sent again",
        "old debt of a customer who owes for sales",
        "old debt of a shop that takes all payments",
        "old debt of a shop that takes only its own",
        "old debt paid by a customer payment",
        "old debt paid by its own receipt",
        "return taken off an old debt",
        "void of money of an old debt",
        "old debt cleared by another shop",
        "old debt cleared before a sale made earlier",
        "old debts of one day cleared in turn",
        "old debt corrected after money came in",
        "old debt taken away",
        "old debt raised",
        "old debt corrected with its total",
        "old debt corrected without its total",
        "old debt corrected from 0 again after it was corrected and paid",
        "old debt corrected the same way twice",
        "void of money of an old debt that was corrected",
        "old supplier debts sent again",
        "old supplier debt with the number of a customer's",
        "old supplier debt paid",
        "payment for an old supplier debt voided",
        "old supplier debt corrected after it was paid",
        "old supplier debt corrected after a return",
        "old supplier debt taken away",
        "old supplier debt raised",
        "old supplier debt lowered to what was paid",
        "old supplier debt taken away while a return is on it",
        "old supplier debt set to what it was",
        "old supplier debt corrected the same way twice",
        "return freed by a correction taken off another purchase",
        "supplier left owing by a correction of an old debt",
        "payment for a corrected old supplier debt voided",
        "supplier money voided after an old debt was corrected",
        "void of a return on a corrected old supplier debt",
        "return taken off an old supplier debt",
        "return taken off an old supplier debt when it was entered",
        "return taken off an old supplier debt when it was raised",
        "old supplier debt cleared before a purchase made earlier",
        "old supplier debt cleared before a newer one entered earlier",
        "old supplier debts of one day cleared in turn",
    ];
    let supplier_refusals = [
        "supplier return refused after a link",
        "short supplier return where sales may be short",
    ];
    let wanted = both
        .iter()
        .flat_map(|&name| [(name, true), (name, false)])
        .chain(refusals.map(|name| (name, false)))
        .chain(situations.map(|name| (name, true)))
        .chain(EARLY_RETURNS.map(|name| (name, true)))
        // All but the last, which is refused.
        .chain(
            PLACES
                .into_iter()
                .flatten()
                .take(15)
                .map(|name| (name, true)),
        )
        .chain(LINKED_STEPS.map(|name| (name, true)))
        .chain(SENT_BACK.into_iter().flatten().map(|name| (name, true)))
        .chain(COSTLESS_STEPS.map(|name| (name, true)))
        .chain(ROUND_STEPS.map(|name| (name, true)))
        .chain(supplier_refusals.map(|name| (name, false)))
        .chain([
            ("retry", true),
            ("shop switch", true),
            ("customer price", true),
            ("cash amounts", true),
            ("returns without a voucher switched", true),
            ("returns without a voucher switched", false),
            ("return sent again after the switch went off", true),
            ("return without a voucher above the price list", false),
            (HELPERS[0].did, false),
            (HELPERS[1].did, false),
            (HELPERS[1].did, true),
            (HELPERS[2].did, true),
            (HELPERS[3].did, true),
        ]);
    let missing: Vec<_> = wanted.filter(|item| !seen.contains(item)).collect();
    assert!(missing.is_empty(), "never exercised: {missing:?}");
}
