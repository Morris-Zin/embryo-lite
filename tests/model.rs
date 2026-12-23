//! Random operations against the server, checked against a separate in-memory model.
//! The model is written from the business rules and shares no code with `src/`.

use std::collections::{BTreeMap, BTreeSet};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const SEEDS: [u64; 5] = [1, 7, 42, 1234, 987_654_321];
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
}

#[derive(Clone)]
struct Sale {
    id: i64,
    shop: usize,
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
    /// Product and quantity, sent to the next shop.
    Transfer(usize, i64),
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
    totals: [Totals; SHOPS],
}

fn next_shop(shop: usize) -> usize {
    (shop + 1) % SHOPS
}

impl Model {
    fn put(&mut self, shop: usize, product: usize, qty: i64, value: i64) {
        let held = &mut self.stock[shop][product];
        *held = (held.0 + qty, held.1 + value);
    }

    /// Cost of the goods taken out, or `None` if the shop holds too few.
    fn take(&mut self, shop: usize, product: usize, qty: i64) -> Option<i64> {
        let (held, value) = self.stock[shop][product];
        let cost = (qty <= held).then(|| value * qty / held)?;
        self.put(shop, product, -qty, -cost);
        Some(cost)
    }

    fn apply(&mut self, shop: usize, op: &Op) -> Outcome {
        match op {
            Op::Sale(lines, paid, customer) => {
                let mut sold = Vec::new();
                let mut broken = Vec::new();
                let mut total = 0;
                for &(product, qty, price) in lines {
                    total += qty * price;
                    let (id, amount, returned) = (0, qty * price, 0);
                    match self.take(shop, product, qty) {
                        Some(cost) => sold.push(Line {
                            id,
                            product,
                            qty,
                            amount,
                            cost,
                            returned,
                        }),
                        None => broken.push("not_enough_stock"),
                    }
                }
                if *paid > total {
                    broken.push("paid_more_than_total");
                }
                if *paid < total && !customer {
                    broken.push("credit_needs_customer");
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
                self.sales.push(Sale {
                    id,
                    shop,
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
                    self.put(shop, product, qty, back);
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
                let purchase = self.purchases.get_mut(*index).ok_or(vec!["not_found"])?;
                if purchase.voided {
                    return Err(vec!["already_voided"]);
                }
                purchase.voided = true;
                let (at, id) = (purchase.shop, purchase.id);
                let mut removed = BTreeMap::<usize, (i64, i64)>::new();
                for &(product, qty, value) in &purchase.added {
                    let sum = removed.entry(product).or_default();
                    *sum = (sum.0 + qty, sum.1 + value);
                }
                let mut broken = Vec::new();
                for (product, (qty, value)) in removed {
                    self.put(at, product, -qty, -value);
                    let (left, worth) = self.stock[at][product];
                    if left < 0 {
                        broken.push("goods_already_used");
                    } else if left == 0 {
                        // Nothing remains, so any leftover value goes to profit.
                        self.put(at, product, 0, -worth);
                        self.totals[at].counts -= worth;
                    } else if worth < 0 {
                        broken.push("true_unit_cost_needed");
                    }
                }
                if !broken.is_empty() {
                    return Err(broken);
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
            Op::Transfer(product, qty) => {
                let cost = self
                    .take(shop, *product, *qty)
                    .ok_or(vec!["not_enough_stock"])?;
                self.put(next_shop(shop), *product, *qty, cost);
                Ok(json!({}))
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
                if *count {
                    self.totals[shop].counts += value;
                }
                Ok(json!({ "on_hand": self.stock[shop][*product].0 }))
            }
        }
    }

    fn generate(&self, rng: &mut Rng) -> (usize, Op) {
        let mut shop = rng.below(SHOPS);
        let product = rng.below(UNITS.len());
        let choice = rng.below(100);
        let op = match choice {
            0..28 => {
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
            28..38 if !self.sales.is_empty() => {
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
            38..52 if !self.sales.is_empty() => {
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
            52..68 => {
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
                let freight = rng.pick(&[0, 1, 2, 100, 1_000, 10_007, 300_001]);
                Op::Purchase(lines, freight)
            }
            68..79 if !self.purchases.is_empty() => Op::VoidPurchase(if rng.chance(4) {
                self.purchases.len()
            } else {
                rng.index(self.purchases.len())
            }),
            79..84 => Op::Expense(rng.pick(&[0, 97, 1_009, 7_919])),
            84..89 if !self.expenses.is_empty() => Op::VoidExpense(rng.index(self.expenses.len())),
            89..94 => {
                let held = self.stock[shop][product].0;
                Op::Transfer(product, rng.pick(&[1, 3, 7, held.max(1), held + 1]))
            }
            _ => {
                let held = self.stock[shop][product].0;
                let change = if rng.chance(55) {
                    rng.pick(&[3, 7, 11])
                } else {
                    -rng.pick(&[1, 3, 7, held.max(1), held + 1])
                };
                Op::Adjust(product, change, rng.pick(&PRICES), rng.chance(60))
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
            Op::Transfer(product, qty) => (
                "/transfers".into(),
                json!({ "to_shop_id": self.shops[next_shop(shop)],
                    "lines": [{ "product_id": self.products[*product], "qty": qty }] }),
            ),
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
            }
        }
        let profit = self
            .get(0, "/reports/profit?from=2000-01-01&to=2100-01-01")
            .await;
        for (s, t) in model.totals.iter().enumerate() {
            let expenses: i64 = model
                .expenses
                .iter()
                .filter(|e| e.shop == s && !e.voided)
                .map(|e| e.amount)
                .sum();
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
            let row = json!({ "shop_id": self.shops[s], "net_sales_cents": net,
                "cost_of_goods_cents": t.cost, "gross_profit_cents": net - t.cost,
                "expenses_cents": expenses, "stock_count_changes_cents": t.counts,
                "net_profit_cents": net - t.cost - expenses + t.counts,
                "net_received_cents": t.received - t.refunded });
            assert_subset(&row, &profit["shops"][s]);
        }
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
                    assert_eq!(server.post(&call).await, (status, body), "refused retry");
                }
            }
        }
        server.check_stock(&model);
        if (step + 1) % FULL_CHECK_EVERY == 0 || step + 1 == STEPS {
            server.check_all(&model).await;
        }
    }
}

#[tokio::test]
async fn the_server_agrees_with_the_reference_model() {
    let mut seen = Seen::new();
    // For a longer search, set MODEL_SEEDS to a range such as 1000..1200.
    let extra = std::env::var("MODEL_SEEDS").map_or(0..0, |range| {
        let (start, end) = range.split_once("..").expect("a range");
        start.parse().unwrap()..end.parse().unwrap()
    });
    for seed in SEEDS.into_iter().chain(extra) {
        run(seed, &mut seen).await;
    }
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
    ];
    let refusals = [
        "reused key",
        "not_enough_stock",
        "paid_more_than_total",
        "credit_needs_customer",
        "paid_more_than_due",
        "returned_more_than_sold",
        "goods_already_used",
        "true_unit_cost_needed",
        "already_voided",
        "not_found",
        "invalid_amount",
        "invalid_quantity",
    ];
    let wanted = both
        .iter()
        .flat_map(|&name| [(name, true), (name, false)])
        .chain(refusals.map(|name| (name, false)))
        .chain([("retry", true)]);
    let missing: Vec<_> = wanted.filter(|item| !seen.contains(item)).collect();
    assert!(missing.is_empty(), "never exercised: {missing:?}");
}
