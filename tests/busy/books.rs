//! A second set of books. It hears only what people asked for and that it was accepted, and works
//! out from the API guide what every figure has to be. It never looks at the server's own tables.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use serde_json::Value;

use crate::client::Answer;

/// Something that the server confirmed.
#[derive(Clone)]
pub struct Deed {
    pub shop: i64,
    pub path: String,
    pub body: Value,
    pub answer: Value,
    /// What the person knew beside the request, such as the number of the voucher they undo.
    pub known: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Figure {
    Stock(i64, i64),
    Drawer(i64),
    Box(i64),
    /// What went through the wallet.
    Wallet(i64),
    /// What a customer owes a shop.
    Customer(i64, i64),
    /// What a shop owes a supplier, less what the supplier owes for returned goods.
    Supplier(i64, i64),
    /// A field of today's report.
    Day(i64, &'static str),
    /// What all goods that came in cost.
    Worth,
}

pub type Figures = BTreeMap<Figure, i64>;

#[derive(Default)]
pub struct Books {
    deeds: Mutex<Vec<Deed>>,
    pub wrong: Mutex<Vec<String>>,
    /// Honest requests that were refused: how often, and the last one.
    pub odd: Mutex<BTreeMap<String, (u32, String)>>,
    pub new_prices: Mutex<Vec<NewPrice>>,
}

/// What a product cost in a sale, when the till had seen another price just before.
#[derive(Debug)]
pub struct NewPrice {
    pub sale: i64,
    pub product: i64,
    pub level: i64,
    pub price: i64,
}

/// What only the shops themselves know.
pub struct Goods {
    /// The product that holds the stock, and how many of it one is.
    pub base: HashMap<i64, (i64, i64)>,
    /// How many sale units are in a purchase unit.
    pub bought_in: HashMap<i64, i64>,
    pub cash: i64,
    pub box_method: i64,
    pub wallet: i64,
}

impl Goods {
    fn pieces(&self, product: i64, qty: i64) -> (i64, i64) {
        let (base, units) = self.base.get(&product).copied().unwrap_or((product, 1));
        (base, qty * units)
    }
}

pub fn number(value: &Value, field: &str) -> i64 {
    value[field].as_i64().unwrap_or(0)
}

pub fn list<'a>(value: &'a Value, field: &str) -> &'a [Value] {
    value[field].as_array().map_or(&[], Vec::as_slice)
}

fn sum(rows: &[Value], field: &str) -> i64 {
    rows.iter().map(|row| number(row, field)).sum()
}

/// An amount over lines by their size, in whole kyat if all of it is. The largest remainders get
/// what is left over, and of equal ones the earliest.
pub fn share(amount: i64, parts: &[i64]) -> Vec<i64> {
    let whole: i64 = parts.iter().sum();
    if whole == 0 || amount == 0 {
        return vec![0; parts.len()];
    }
    let kyat = amount % 100 == 0 && parts.iter().all(|part| part % 100 == 0);
    let step = i128::from(if kyat { 100 } else { 1 });
    let under = i128::from(whole) * step;
    let over = |part: i64| i128::from(amount) * i128::from(part);
    let mut got: Vec<i128> = parts.iter().map(|part| over(*part) / under).collect();
    let mut left = i128::from(amount) / step - got.iter().sum::<i128>();
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by_key(|n| (std::cmp::Reverse(over(parts[*n]) % under), *n));
    for n in order {
        if left > 0 {
            got[n] += 1;
            left -= 1;
        }
    }
    got.iter()
        .map(|part| i64::try_from(part * step).unwrap())
        .collect()
}

/// What comes back for `qty` more of a line that cost `net`.
pub fn refund(net: i64, sold: i64, returned: i64, qty: i64) -> i64 {
    let step = if net % 100 == 0 { 100 } else { 1 };
    let upto = |pieces: i64| {
        if pieces == sold {
            return net;
        }
        let exact = i128::from(net) * i128::from(pieces) / i128::from(sold);
        i64::try_from(exact).unwrap() / step * step
    };
    upto(returned + qty) - upto(returned)
}

/// Pieces of a transfer, as its events tell.
#[derive(Default)]
struct Sent {
    sent: i64,
    counted: Option<i64>,
    settled: i64,
    arrived: i64,
}

impl Books {
    pub fn write(&self, deed: Deed) {
        self.deeds.lock().unwrap().push(deed);
    }

    pub fn complain(&self, what: String) {
        eprintln!("WRONG: {what}");
        self.wrong.lock().unwrap().push(what);
    }

    /// Whether a voucher got its number from a request of its own.
    pub fn gave(&self, number: &str) -> bool {
        let deeds = self.deeds.lock().unwrap();
        deeds.iter().any(|deed| deed.answer["number"] == number)
    }
    pub fn count(&self, path: &str) -> usize {
        let deeds = self.deeds.lock().unwrap();
        deeds.iter().filter(|deed| deed.path == path).count()
    }

    /// Everything that was confirmed so far, added up. `look` asks the server for what a request
    /// only names, such as the goods of a sale line.
    #[allow(clippy::too_many_lines)]
    pub fn add_up(&self, goods: &Goods, mut look: impl FnMut(&str) -> Answer) -> Figures {
        let deeds = self.deeds.lock().unwrap().clone();
        let mut undone: HashSet<String> = HashSet::new();
        let mut numbers: HashSet<String> = HashSet::new();
        let mut sales: HashMap<i64, (i64, i64)> = HashMap::new();
        let mut owed: HashMap<i64, (i64, i64)> = HashMap::new();
        for deed in &deeds {
            if deed.path.ends_with("/void") {
                undone.insert(text(&deed.known, "number"));
            }
            if let Some(old) = deed.body["replaces_id"].as_i64() {
                undone.insert(format!("purchase {old}"));
            }
            let given = text(&deed.answer, "number");
            if !given.is_empty() && !numbers.insert(given.clone()) {
                self.complain(format!("two vouchers have the number {given}"));
            }
            if deed.path == "/old-debts" {
                let ids = list(&deed.answer, "ids").iter();
                for (id, debt) in ids.zip(list(&deed.body, "debts")) {
                    let whose = (number(&deed.body, "shop_id"), number(debt, "customer_id"));
                    sales.insert(id.as_i64().unwrap(), whose);
                }
            }
            if deed.path == "/old-supplier-debts" {
                let ids = list(&deed.answer, "ids").iter();
                for (id, debt) in ids.zip(list(&deed.body, "debts")) {
                    let whose = (number(&deed.body, "shop_id"), number(debt, "supplier_id"));
                    owed.insert(id.as_i64().unwrap(), whose);
                }
            }
            if deed.path == "/sales" || deed.path == "/offline-sales" {
                let customer = number(&deed.body, "customer_id");
                if sales
                    .insert(number(&deed.answer, "id"), (deed.shop, customer))
                    .is_some()
                {
                    self.complain(format!("two sales have the id of {given}"));
                }
            }
        }
        let mut figures = Figures::new();
        for deed in &deeds {
            let mut add = |figure, amount: i64| *figures.entry(figure).or_default() += amount;
            let (shop, body, answer) = (deed.shop, &deed.body, &deed.answer);
            let given = text(answer, "number");
            if undone.contains(&given) {
                continue;
            }
            if deed.path.starts_with("/receipts/")
                && !numbers.contains(&text(&deed.known, "number"))
            {
                // Money that was taken together with its sale, and so has no request of its own.
                let known = &deed.known;
                let (amount, home) = (number(known, "amount_cents"), number(known, "shop_id"));
                let customer = sales[&number(known, "sale_id")].1;
                add(Figure::Customer(home, customer), amount);
                add(Figure::Day(home, "received_cents"), -amount);
                if known["method"] == "Wallet" {
                    add(Figure::Wallet(home), -amount);
                } else {
                    add(Figure::Drawer(home), -amount);
                }
                continue;
            }
            let cash = |field: &str| body[field].is_null() || number(body, field) == goods.cash;
            let parts: Vec<&str> = deed.path.trim_start_matches('/').split('/').collect();
            let id = parts.get(1).and_then(|id| id.parse::<i64>().ok());
            match (parts[0], id, parts.get(2).copied()) {
                ("sales", None, _) => {
                    let total = number(answer, "total_cents");
                    let payments = list(body, "payments");
                    let paid = number(body, "paid_cents") + sum(payments, "amount_cents");
                    if total != paid + number(body, "due_cents") {
                        self.complain(format!("sale {given} has the total {total}: {body}"));
                    }
                    for line in list(body, "lines") {
                        let (product, qty) =
                            goods.pieces(number(line, "product_id"), number(line, "qty"));
                        add(Figure::Stock(shop, product), -qty);
                    }
                    let customer = number(body, "customer_id");
                    add(Figure::Customer(shop, customer), total - paid);
                    let in_cash = payments
                        .iter()
                        .filter(|part| {
                            part["method_id"].is_null() || number(part, "method_id") == goods.cash
                        })
                        .map(|part| number(part, "amount_cents"))
                        .sum::<i64>()
                        + number(body, "paid_cents");
                    add(Figure::Drawer(shop), in_cash);
                    add(Figure::Wallet(shop), paid - in_cash);
                    add(Figure::Day(shop, "vouchers"), 1);
                    add(Figure::Day(shop, "sales_cents"), total);
                    add(Figure::Day(shop, "received_cents"), paid);
                }
                ("offline-sales", None, _) => {
                    let paid = number(body, "paid_cents");
                    if number(answer, "total_cents") != paid {
                        self.complain(format!("offline sale {answer} for {body}"));
                    }
                    for line in list(body, "lines") {
                        let (product, qty) =
                            goods.pieces(number(line, "product_id"), number(line, "qty"));
                        add(Figure::Stock(shop, product), -qty);
                    }
                    add(Figure::Drawer(shop), paid);
                    add(Figure::Day(shop, "vouchers"), 1);
                    add(Figure::Day(shop, "sales_cents"), paid);
                    add(Figure::Day(shop, "received_cents"), paid);
                }
                ("sales" | "customers", Some(id), Some("receipts")) => {
                    let amount = number(body, "amount_cents");
                    if parts[0] == "sales" {
                        let (home, customer) = sales[&id];
                        add(Figure::Customer(home, customer), -amount);
                    } else {
                        // The debt can be another shop's.
                        let cleared = list(answer, "sales");
                        if sum(cleared, "amount_cents") != amount {
                            self.complain(format!("{amount} were paid and cleared {answer}"));
                        }
                        for part in cleared {
                            let (home, customer) = sales[&number(part, "sale_id")];
                            if customer != id {
                                self.complain(format!("{id} paid for {customer}: {answer}"));
                            }
                            add(Figure::Customer(home, id), -number(part, "amount_cents"));
                        }
                    }
                    if cash("method_id") {
                        add(Figure::Drawer(shop), amount);
                    } else if number(body, "method_id") == goods.wallet {
                        add(Figure::Wallet(shop), amount);
                    }
                    add(Figure::Day(shop, "received_cents"), amount);
                }
                ("returns", None, _) => {
                    let sale = body["sale_id"].as_i64();
                    let value = number(answer, "total_cents");
                    let refund = number(answer, "refund_cents");
                    let mut expected = 0;
                    let lines = sale.map(|sale| look(&format!("/sales/{sale}")).body);
                    for line in list(body, "lines") {
                        let qty = number(line, "qty");
                        let product = match &lines {
                            None => {
                                expected += qty * number(line, "unit_price_cents");
                                number(line, "product_id")
                            }
                            Some(sale) => {
                                let of = number(line, "sale_line_id");
                                let sold = list(sale, "lines");
                                let sold = sold.iter().find(|sold| number(sold, "id") == of);
                                let sold = sold.unwrap();
                                let net = number(sold, "amount_cents")
                                    - number(sold, "voucher_discount_cents");
                                let before = number(line, "seen_returned_qty");
                                // A second line of the same goods goes on where the first ended.
                                let same = list(body, "lines").iter();
                                let same: i64 = same
                                    .take_while(|other| !std::ptr::eq(*other, line))
                                    .filter(|other| number(other, "sale_line_id") == of)
                                    .map(|other| number(other, "qty"))
                                    .sum();
                                expected +=
                                    self::refund(net, number(sold, "qty"), before + same, qty);
                                number(sold, "product_id")
                            }
                        };
                        let (product, qty) = goods.pieces(product, qty);
                        if line["broken"] != true {
                            add(Figure::Stock(shop, product), qty);
                        }
                    }
                    if value != expected || refund < 0 || refund > value {
                        self.complain(format!(
                            "return {given} gives {value}, of it {refund} by hand, and not \
                             {expected}: {body}"
                        ));
                    }
                    let customer = match sale {
                        Some(sale) => sales[&sale].1,
                        None => number(body, "customer_id"),
                    };
                    // Only people who may collect debts are told which ones it took something off.
                    let mut shown = answer.clone();
                    if refund < value && answer["credits"].is_null() {
                        shown = look(&format!("/returns/{}", number(answer, "id"))).body;
                    }
                    let credits = list(&shown, "credits");
                    if sum(credits, "amount_cents") != value - refund {
                        self.complain(format!("return {given} does not add up: {answer}"));
                    }
                    for part in credits {
                        let (home, whose) = sales[&number(part, "sale_id")];
                        if whose != customer {
                            self.complain(format!("return {given} credits {whose}: {answer}"));
                        }
                        add(
                            Figure::Customer(home, customer),
                            -number(part, "amount_cents"),
                        );
                    }
                    if cash("method_id") {
                        add(Figure::Drawer(shop), -refund);
                    }
                    add(Figure::Day(shop, "returns_cents"), value);
                    add(Figure::Day(shop, "refunded_cents"), refund);
                }
                ("purchases", None, _) => {
                    let this = format!("purchase {}", number(answer, "id"));
                    let lines = list(body, "lines");
                    let worth = |line: &Value| match line["foc"] == true {
                        true => 0,
                        false => {
                            number(line, "qty") * number(line, "unit_price_cents")
                                - number(line, "discount_cents")
                        }
                    };
                    let value: i64 =
                        lines.iter().map(worth).sum::<i64>() - number(body, "discount_cents");
                    let paid = body["paid_cents"].as_i64().unwrap_or(value);
                    if number(answer, "goods_cents") != value
                        || number(answer, "paid_cents") != paid
                    {
                        self.complain(format!(
                            "purchase {given}: {answer}, not {value} with {paid} paid: {body}"
                        ));
                    }
                    if undone.contains(&this) {
                        continue;
                    }
                    for line in lines {
                        let product = number(line, "product_id");
                        let units = goods.bought_in.get(&product).copied().unwrap_or(1);
                        let (product, qty) = goods.pieces(product, number(line, "qty") * units);
                        add(Figure::Stock(shop, product), qty);
                    }
                    let supplier = number(body, "supplier_id");
                    let freight = number(body, "freight_cents");
                    add(Figure::Supplier(shop, supplier), value - paid);
                    add(Figure::Day(shop, "paid_to_suppliers_cents"), paid);
                    add(Figure::Day(shop, "freight_paid_cents"), freight);
                    add(Figure::Worth, value + freight);
                    if cash("method_id") {
                        add(Figure::Drawer(shop), -paid);
                    }
                    if cash("freight_method_id") {
                        add(Figure::Drawer(shop), -freight);
                    }
                }
                ("purchases", Some(id), Some("payments")) => {
                    // Undone together with its purchase.
                    let of = text(&deed.known, "purchase");
                    if undone.contains(&format!("purchase {id}")) || undone.contains(&of) {
                        continue;
                    }
                    let amount = number(body, "amount_cents");
                    let supplier = number(&deed.known, "supplier_id");
                    add(Figure::Supplier(shop, supplier), -amount);
                    add(Figure::Day(shop, "paid_to_suppliers_cents"), amount);
                    if cash("method_id") {
                        add(Figure::Drawer(shop), -amount);
                    }
                }
                ("purchase-returns", None, _) => {
                    let value = number(answer, "total_cents");
                    let received = number(body, "received_cents");
                    let bought = body["purchase_id"]
                        .as_i64()
                        .map(|purchase| look(&format!("/purchases/{purchase}")).body);
                    let mut expected = 0;
                    for line in list(body, "lines") {
                        let (mut product, mut units) = (number(line, "product_id"), 1);
                        if let Some(bought) = &bought {
                            let of = number(line, "purchase_line_id");
                            let rows = list(bought, "lines");
                            let row = rows.iter().find(|row| number(row, "id") == of).unwrap();
                            product = number(row, "product_id");
                            let net =
                                number(row, "amount_cents") - number(row, "voucher_discount_cents");
                            if line["unit_price_cents"].is_null() {
                                expected += self::refund(
                                    net,
                                    number(row, "stock_qty"),
                                    number(line, "seen_returned_stock_qty"),
                                    number(line, "qty"),
                                );
                            }
                        }
                        if line["unit"] != "sale" {
                            units = goods.bought_in.get(&product).copied().unwrap_or(1);
                        }
                        expected += number(line, "qty") * number(line, "unit_price_cents");
                        let (product, qty) = goods.pieces(product, number(line, "qty") * units);
                        add(Figure::Stock(shop, product), -qty);
                    }
                    if value != expected {
                        self.complain(format!(
                            "return to a supplier {given} gives {value}, not {expected}: {body}"
                        ));
                    }
                    add(Figure::Worth, -value);
                    let supplier = match &bought {
                        Some(bought) => number(bought, "supplier_id"),
                        None => number(body, "supplier_id"),
                    };
                    add(Figure::Supplier(shop, supplier), received - value);
                    add(Figure::Day(shop, "received_from_suppliers_cents"), received);
                    if cash("method_id") {
                        add(Figure::Drawer(shop), received);
                    }
                }
                ("purchase-returns", Some(_), Some("receive")) => {
                    if undone.contains(&text(&deed.known, "of")) {
                        continue;
                    }
                    let amount = number(body, "amount_cents");
                    add(
                        Figure::Supplier(shop, number(&deed.known, "supplier_id")),
                        amount,
                    );
                    add(Figure::Day(shop, "received_from_suppliers_cents"), amount);
                    if cash("method_id") {
                        add(Figure::Drawer(shop), amount);
                    }
                }
                ("expenses", None, _) => {
                    let amount = number(body, "amount_cents");
                    add(Figure::Day(shop, "expenses_cents"), amount);
                    if cash("method_id") {
                        add(Figure::Drawer(shop), -amount);
                    } else if number(body, "method_id") == goods.box_method {
                        add(Figure::Box(shop), -amount);
                    } else {
                        add(Figure::Wallet(shop), -amount);
                    }
                }
                ("cash-moves", None, _) => {
                    let mut amount = number(body, "amount_cents");
                    if body["direction"] == "in" {
                        amount = -amount;
                    }
                    add(Figure::Drawer(shop), -amount);
                    if let Some(other) = body["other_shop_id"].as_i64() {
                        add(Figure::Drawer(other), amount);
                    }
                    if body["box"] == true {
                        add(Figure::Box(shop), amount);
                    }
                }
                ("stock-adjustments", None, _) if body["lines"].is_array() => {
                    for line in list(body, "lines") {
                        let (product, qty) =
                            goods.pieces(number(line, "product_id"), number(line, "qty_change"));
                        add(Figure::Stock(number(body, "shop_id"), product), qty);
                    }
                }
                ("stock-adjustments", None, _) => {
                    let (product, qty) =
                        goods.pieces(number(body, "product_id"), number(body, "qty_change"));
                    add(Figure::Stock(number(body, "shop_id"), product), qty);
                    if body["reason"] == "opening" {
                        add(Figure::Worth, qty * number(body, "unit_cost_cents"));
                    }
                }
                ("stock-check-lines", Some(_), Some("correct")) => {
                    let known = &deed.known;
                    let at = Figure::Stock(number(known, "shop_id"), number(known, "product_id"));
                    add(at, number(known, "difference_qty"));
                }
                ("broken", Some(_), Some("check")) if body["outcome"] == "good" => {
                    let (product, qty) =
                        goods.pieces(number(&deed.known, "product_id"), number(body, "qty"));
                    add(Figure::Stock(shop, product), qty);
                }
                ("old-debts", None, _) => {
                    let home = number(body, "shop_id");
                    for debt in list(body, "debts") {
                        let at = Figure::Customer(home, number(debt, "customer_id"));
                        add(at, number(debt, "due_cents"));
                    }
                }
                ("old-debts", Some(id), Some("correct")) => {
                    let (home, customer) = sales[&id];
                    let more = number(body, "due_cents") - number(body, "seen_due_cents");
                    add(Figure::Customer(home, customer), more);
                }
                ("old-supplier-debts", None, _) => {
                    let home = number(body, "shop_id");
                    for debt in list(body, "debts") {
                        let at = Figure::Supplier(home, number(debt, "supplier_id"));
                        add(at, number(debt, "due_cents"));
                    }
                }
                ("old-supplier-debts", Some(id), Some("correct")) => {
                    let (home, supplier) = owed[&id];
                    let more = number(body, "goods_cents") - number(body, "seen_goods_cents");
                    add(Figure::Supplier(home, supplier), more);
                }
                ("transfers", None, _) => {
                    let id = number(answer, "id");
                    let shown = look(&format!("/transfers/{id}")).body;
                    self.transfer(goods, deed, &shown, &deeds, &mut figures);
                }
                _ => {}
            }
        }
        figures
    }

    /// The server keeps the order in which a transfer was counted and corrected. Nothing may be
    /// in it that nobody did, or be missing.
    fn transfer(
        &self,
        goods: &Goods,
        deed: &Deed,
        shown: &Value,
        deeds: &[Deed],
        figures: &mut Figures,
    ) {
        let (from, to) = (deed.shop, number(&deed.body, "to_shop_id"));
        let mut lines: BTreeMap<i64, Sent> = BTreeMap::new();
        for line in list(&deed.body, "lines") {
            let (product, qty) = goods.pieces(number(line, "product_id"), number(line, "qty"));
            let line = lines.entry(product).or_default();
            line.sent += qty;
            *figures.entry(Figure::Stock(from, product)).or_default() -= qty;
        }
        let id = number(&deed.answer, "id");
        let mut told: Vec<(i64, String, i64)> = Vec::new();
        for (step, kind) in [
            ("count", "counted"),
            ("correct", "corrected"),
            ("settle", ""),
        ] {
            let path = format!("/transfers/{id}/{step}");
            for deed in deeds.iter().filter(|deed| deed.path == path) {
                let mut one: BTreeMap<(i64, String), i64> = BTreeMap::new();
                for line in list(&deed.body, "lines") {
                    let kind = line["outcome"].as_str().unwrap_or(kind).to_owned();
                    let (product, qty) =
                        goods.pieces(number(line, "product_id"), number(line, "qty"));
                    *one.entry((product, kind)).or_default() += qty;
                }
                told.extend(one.into_iter().map(|((p, k), q)| (p, k, q)));
            }
        }
        let mut heard: Vec<(i64, String, i64)> = Vec::new();
        for event in list(shown, "events") {
            let (product, qty) = (number(event, "product_id"), number(event, "qty"));
            let kind = text(event, "kind");
            let line = lines.entry(product).or_default();
            let mut add = |shop, qty: i64| {
                *figures.entry(Figure::Stock(shop, product)).or_default() += qty;
            };
            match kind.as_str() {
                "counted" => line.counted = Some(qty),
                "corrected" => {
                    add(from, line.sent - qty);
                    line.sent = qty;
                }
                "back_to_sender" => {
                    add(from, qty);
                    line.settled += qty;
                }
                "lost_by_sender" | "lost_by_receiver" => line.settled += qty,
                "also_sent" => {
                    add(from, -qty);
                    line.sent += qty;
                }
                "found" => {
                    add(to, qty);
                    line.settled -= qty;
                    line.arrived += qty;
                }
                _ => {}
            }
            let arrived = line.counted.unwrap_or(0).min(line.sent - line.settled);
            if arrived > line.arrived {
                add(to, arrived - line.arrived);
                line.arrived = arrived;
            }
            heard.push((product, kind, qty));
        }
        told.sort();
        heard.sort();
        let missing: Vec<_> = told.iter().filter(|event| !heard.contains(event)).collect();
        if !missing.is_empty() || heard.len() > told.len() {
            self.complain(format!(
                "transfer {id} has the events {heard:?}, but people did {told:?}"
            ));
        }
    }
}

pub fn text(value: &Value, field: &str) -> String {
    value[field].as_str().unwrap_or("").to_owned()
}
