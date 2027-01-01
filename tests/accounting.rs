//! The rules of accounting that hold whatever the shops do. docs/accounting.md names them.
//!
//! Random vouchers go through the routes. After every one of them, what the reports show has to
//! balance: goods, money and debts are worth what the shops began with and what they earned. None
//! of it works out what a voucher should do. `tests/model.rs` does that. So a rule that both the
//! server and the model have wrong in the same way, and that loses money or makes some, is found
//! here.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use axum::Router;
use common::lab::{Answer, Ask, Setup, World, send};
use common::{Database, seen};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};

const SHOPS: i64 = 3;
/// Before anything that happens here.
const BEGINNING: &str = "2000-01-01";

/// Small and repeatable (xorshift).
struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Self {
        Self((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    fn below(&mut self, limit: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit.cast_unsigned()).cast_signed()
    }

    fn one_in(&mut self, times: i64) -> bool {
        self.below(times) == 0
    }

    fn of<T: Copy>(&mut self, all: &[T]) -> Option<T> {
        let chosen = self.below(i64::try_from(all.len()).unwrap().max(1));
        all.get(usize::try_from(chosen).unwrap()).copied()
    }

    /// Mostly whole kyat, and sometimes a few cents.
    fn amount(&mut self, limit: i64) -> i64 {
        match self.one_in(3) {
            true => 1 + self.below(limit),
            false => 100 * (1 + self.below(limit / 100)),
        }
    }
}

/// What the owner can read about all shops together.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Figures {
    goods: i64,
    money: i64,
    customers_owe: i64,
    owed_to_suppliers: i64,
    suppliers_owe: i64,
    paid_ahead: i64,
    profit: i64,
}

impl Figures {
    /// What the shops have and are owed, less what they owe.
    fn worth(&self) -> i64 {
        self.goods + self.money + self.customers_owe + self.suppliers_owe
            - self.owed_to_suppliers
            - self.paid_ahead
    }
}

fn sum(rows: &Value, field: &str) -> i64 {
    let rows = rows.as_array().unwrap();
    rows.iter().map(|row| row[field].as_i64().unwrap()).sum()
}

struct Shops {
    db: Database,
    app: Router,
    owner: String,
    /// The owner in each shop.
    tokens: Vec<String>,
    asked: u64,
    /// What the shops had before they began: goods and debts that the owner entered.
    began_with: i64,
}

impl Shops {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state);
        let setup = Setup::new(&app, &db);
        let owner = setup.login("owner", None).await;
        for code in ["A", "B", "C"] {
            let body = json!({ "code": code, "name": format!("Shop {code}"),
                               "sell_without_stock": code != "C",
                               "takes_all_payments": code == "A" });
            setup.ok(&owner, "POST", "/shops", body).await;
        }
        for code in ["PEN", "CUP", "PENBOX", "CUPBOX"] {
            let body = json!({ "code": code, "name": code, "sale_unit": "pcs",
                               "prices": { "1": 1_000 } });
            setup.ok(&owner, "POST", "/products", body).await;
        }
        let link = json!({ "base_product_id": 1, "units": 3 });
        setup.ok(&owner, "PUT", "/products/3/link", link).await;
        for (kind, name, phone) in [
            ("customers", "Someone", "0912345678"),
            ("customers", "Another", "0987654321"),
            ("suppliers", "Someone", "0912345678"),
            ("suppliers", "Another", "0987654321"),
        ] {
            let body = json!({ "name": name, "phone": phone });
            setup
                .ok(&owner, "POST", &format!("/parties/{kind}"), body)
                .await;
        }
        for (name, small) in [("Bank", false), ("Box", true)] {
            let body = json!({ "name": name, "active": true, "box": small });
            setup.ok(&owner, "POST", "/payment-methods", body).await;
        }
        let mut tokens = Vec::new();
        for shop in 1..=SHOPS {
            tokens.push(setup.login("owner", Some(shop)).await);
        }
        Self {
            db,
            app,
            owner,
            tokens,
            asked: 0,
            began_with: 0,
        }
    }

    async fn ask(&mut self, ask: &Ask) -> Answer {
        let mut ask = ask.clone();
        self.look_in_this_shop(&mut ask);
        seen::look(&self.db, ask.method, &ask.path, &mut ask.body);
        if let Some(wish) = ask.path.strip_suffix("/approve") {
            let now = self.read(wish).await["now"]["refund_cents"].clone();
            ask.body["seen_refund_cents"] = json!(now.as_i64().unwrap_or(0));
        }
        self.asked += 1;
        let key = format!("books-{}", self.asked);
        let answer = send(&self.app, &self.tokens[ask.who], &key, &ask).await;
        assert!(answer.status < 500, "{ask:?}: {answer:?}");
        answer
    }

    /// What a customer owes or has ahead is asked for as the shop sees it that takes the money.
    /// `seen::look` adds up all shops, and then the request would be refused.
    fn look_in_this_shop(&self, ask: &mut Ask) {
        let shop = ask.who + 1;
        let Some(path) = ask.path.strip_prefix("/customers/") else {
            return;
        };
        let (field, sql) = match path.split_once('/') {
            Some((customer, "receipts")) => (
                "seen_due_cents",
                format!(
                    "SELECT COALESCE(SUM(total_cents - paid_cents - credited_cents), 0)::BIGINT
                     FROM sales WHERE customer_id = {customer} AND (shop_id = {shop}
                         OR (SELECT takes_all_payments FROM shops WHERE id = {shop}))"
                ),
            ),
            Some((customer, "paybacks")) => (
                "seen_ahead_cents",
                format!(
                    "SELECT COALESCE(SUM(amount_cents), 0)::BIGINT FROM customer_ahead
                     WHERE customer_id = {customer} AND shop_id = {shop}"
                ),
            ),
            _ => return,
        };
        ask.body[field] = json!(self.number(&sql));
    }

    async fn read(&self, path: &str) -> Value {
        read(&self.app, &self.owner, path).await
    }

    fn numbers(&self, sql: &str) -> Vec<i64> {
        self.db.query(sql, |row| row.get(0))
    }

    fn number(&self, sql: &str) -> Option<i64> {
        self.numbers(sql).first().copied()
    }
}

async fn read(app: &Router, owner: &str, path: &str) -> Value {
    let ask = Ask {
        name: "read",
        who: 0,
        method: "GET",
        path: path.to_owned(),
        body: Value::Null,
    };
    let answer = send(app, owner, "", &ask).await;
    assert!(answer.worked(), "{path}: {answer:?}");
    answer.body
}

/// What a profit report says about money that came and went, without cash that was only moved.
fn money(shops: &Value) -> i64 {
    sum(shops, "net_received_cents") - sum(shops, "paid_to_suppliers_cents")
        + sum(shops, "received_from_suppliers_cents")
        - sum(shops, "freight_paid_cents")
        - sum(shops, "expenses_cents")
}

/// Everything comes from the reports, except what the goods are worth, which no report shows.
async fn figures(app: &Router, owner: &str, db: &Database) -> Figures {
    let profit = read(app, owner, &format!("/reports/profit?from={BEGINNING}")).await;
    let customers = read(app, owner, "/reports/debts").await;
    let suppliers = read(app, owner, "/reports/supplier-debts").await;
    let ahead = read(app, owner, "/reports/ahead").await;
    let goods = db.query(
        "SELECT ((SELECT COALESCE(SUM(value_cents), 0) FROM stock)
               + (SELECT COALESCE(SUM(left_cents), 0) FROM transfer_lines))::BIGINT",
        |row| row.get(0),
    )[0];
    Figures {
        goods,
        money: money(&profit["shops"]),
        customers_owe: sum(&customers, "due_cents"),
        owed_to_suppliers: sum(&suppliers, "due_cents"),
        suppliers_owe: sum(&suppliers, "open_cents"),
        paid_ahead: sum(&ahead, "ahead_cents"),
        profit: sum(&profit["shops"], "net_profit_cents"),
    }
}

/// What can be undone, and how to ask for it.
fn undo(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "buy" => ("purchases", "purchases"),
        "spend" => ("expenses", "expenses"),
        "collect" | "collect for several" => ("receipts", "receipts"),
        "pay a supplier" => ("supplier_payments", "supplier-payments"),
        "send back" | "send back by purchase" => ("purchase_returns", "purchase-returns"),
        "receive money" => ("supplier_refunds", "supplier-refunds"),
        "move cash" => ("cash_moves", "cash-moves"),
        _ => return None,
    })
}

fn post(name: &'static str, shop: i64, path: String, body: Value) -> Ask {
    Ask {
        name,
        who: usize::try_from(shop - 1).unwrap(),
        method: "POST",
        path,
        body,
    }
}

/// Lines of goods with and without a discount, and what they come to.
fn lines(dice: &mut Dice, limit: i64) -> (Value, i64) {
    let mut total = 0;
    let lines: Vec<Value> = (0..=dice.below(3))
        .map(|_| {
            let (product, qty, price) = (1 + dice.below(4), 1 + dice.below(7), dice.amount(limit));
            if dice.one_in(8) {
                return json!({ "product_id": product, "qty": qty, "foc": true,
                               "unit_price_cents": price });
            }
            let most = qty * price;
            let off = if dice.one_in(3) { dice.below(most) } else { 0 };
            total += most - off;
            json!({ "product_id": product, "qty": qty, "unit_price_cents": price,
                    "discount_cents": off })
        })
        .collect();
    (Value::Array(lines), total)
}

/// Takes something off a whole voucher, and pays all of the rest, some of it or nothing.
fn discount_and_paid(dice: &mut Dice, total: i64) -> (i64, i64) {
    let off = if dice.one_in(3) {
        dice.below(total + 1)
    } else {
        0
    };
    let paid = match dice.below(3) {
        0 => 0,
        1 => dice.below(total - off + 1),
        _ => total - off,
    };
    (off, paid)
}

fn sale(dice: &mut Dice) -> Value {
    let (lines, total) = lines(dice, 2_000);
    let (off, paid) = discount_and_paid(dice, total);
    let cash = dice.below(paid + 1);
    let payments: Vec<Value> = [(1, cash), (2, paid - cash)]
        .into_iter()
        .filter(|(_, amount)| *amount > 0)
        .map(|(method, amount)| json!({ "method_id": method, "amount_cents": amount }))
        .collect();
    json!({ "customer_id": 1 + dice.below(2), "lines": lines, "discount_cents": off,
            "payments": payments, "due_cents": total - off - paid })
}

fn purchase(dice: &mut Dice, replaces: Option<i64>) -> Value {
    let (lines, total) = lines(dice, 900);
    let (off, paid) = discount_and_paid(dice, total);
    let freight = if dice.one_in(2) { dice.amount(500) } else { 0 };
    json!({ "supplier_id": 1 + dice.below(2), "lines": lines, "discount_cents": off,
            "freight_cents": freight, "paid_cents": (!dice.one_in(4)).then_some(paid),
            "method_id": 1 + dice.below(2), "freight_method_id": 1 + dice.below(2),
            "replaces_id": replaces, "reason": replaces.map(|_| "typed wrong") })
}

/// Chooses what happens next. `None` when what it needs is not there yet.
#[allow(clippy::too_many_lines)]
fn next(dice: &mut Dice, shops: &Shops) -> Option<Ask> {
    let any = 1 + dice.below(SHOPS);
    let other = 1 + any % SHOPS;
    let (qty, amount) = (1 + dice.below(5), dice.amount(1_500));
    let method = 1 + dice.below(2);
    let kind = dice.below(67);
    let mut choose = |sql: &str| {
        let found = shops.db.query(&format!("{sql} ORDER BY 1, 2"), |row| {
            (row.get::<_, i64>(0), row.get::<_, i64>(1))
        });
        dice.of(&found)
    };
    let reason = json!({ "reason": "typed wrong" });
    let void = |name, of: (i64, i64), route: &str| {
        post(
            name,
            of.1,
            format!("/{route}/{}/void", of.0),
            reason.clone(),
        )
    };
    Some(match kind {
        0..=9 => post("sell", any, "/sales".into(), sale(dice)),
        10..=14 => post("buy", any, "/purchases".into(), purchase(dice, None)),
        15 => {
            let (old, shop) = choose("SELECT id, shop_id FROM purchases WHERE NOT voided")?;
            let body = purchase(dice, Some(old));
            post("replace a purchase", shop, "/purchases".into(), body)
        }
        16..=17 => {
            let of = choose("SELECT id, shop_id FROM purchases WHERE NOT voided")?;
            void("void a purchase", of, "purchases")
        }
        18..=22 => {
            let (line, shop) = choose(
                "SELECT l.id, s.shop_id FROM sale_lines l JOIN sales s ON s.id = l.sale_id
                 WHERE l.returned_qty < l.qty",
            )?;
            let sale = shops.number(&format!("SELECT sale_id FROM sale_lines WHERE id = {line}"));
            let left = shops.number(&format!(
                "SELECT qty - returned_qty FROM sale_lines WHERE id = {line}"
            ))?;
            let body = json!({ "sale_id": sale, "refund_method_id": method,
                "only_this_sale": dice.one_in(3),
                "lines": [{ "sale_line_id": line, "qty": 1 + dice.below(left),
                            "broken": dice.one_in(3) }] });
            post("take back", shop, "/returns".into(), body)
        }
        23..=24 => {
            let body = json!({ "customer_id": (qty > 1).then_some(1 + qty % 2),
                "lines": [{ "product_id": 1 + dice.below(4), "qty": qty,
                            "unit_price_cents": amount, "broken": dice.one_in(3) }] });
            post("take back without a voucher", any, "/returns".into(), body)
        }
        25..=27 => {
            let (line, left) =
                choose("SELECT id, broken_left FROM sale_return_lines WHERE broken_left > 0")?;
            let outcome =
                ["damaged", "good", "good", "missing"][usize::try_from(amount % 4).ok()?];
            let body = json!({ "qty": 1 + dice.below(left), "outcome": outcome });
            post(
                "decide about broken goods",
                any,
                format!("/broken/{line}/check"),
                body,
            )
        }
        28..=30 => {
            let (sale, mut shop) = choose(
                "SELECT id, shop_id FROM sales WHERE total_cents > paid_cents + credited_cents",
            )?;
            // The first shop takes money for all of them.
            if dice.one_in(3) {
                shop = 1;
            }
            let due = shops.number(&format!(
                "SELECT total_cents - paid_cents - credited_cents FROM sales WHERE id = {sale}"
            ))?;
            let body = json!({ "amount_cents": 1 + dice.below(due), "method_id": method });
            post("collect", shop, format!("/sales/{sale}/receipts"), body)
        }
        31 => {
            let customer = 1 + dice.below(2);
            let path = format!("/customers/{customer}/receipts");
            let body = json!({ "amount_cents": amount, "method_id": method, "keep_rest": true });
            post("collect for several", any, path, body)
        }
        32..=33 => {
            let of = choose("SELECT id, shop_id FROM receipts WHERE NOT voided")?;
            void("void a payment", of, "receipts")
        }
        34..=35 => {
            let (line, shop) = choose(
                "SELECT l.id, p.shop_id FROM purchase_lines l JOIN purchases p ON p.id = l.purchase_id
                 WHERE NOT p.voided AND l.returned_stock_qty < l.stock_qty",
            )?;
            let bought = shops.number(&format!(
                "SELECT purchase_id FROM purchase_lines WHERE id = {line}"
            ));
            let body = json!({ "purchase_id": bought, "received_cents": dice.below(2) * 50,
                "method_id": method, "lines": [{ "purchase_line_id": line, "qty": 1 + qty / 2,
                    "unit": "sale", "unit_price_cents": dice.one_in(2).then_some(amount) }] });
            post(
                "send back by purchase",
                shop,
                "/purchase-returns".into(),
                body,
            )
        }
        36..=37 => {
            let body = json!({ "supplier_id": 1 + dice.below(2), "method_id": method,
                "received_cents": dice.below(2) * amount,
                "lines": [{ "product_id": 1 + dice.below(4), "qty": 1 + qty / 2,
                            "unit_price_cents": amount }] });
            post("send back", any, "/purchase-returns".into(), body)
        }
        38 => {
            let (back, shop) = choose(
                "SELECT id, shop_id FROM purchase_returns
                 WHERE NOT voided AND received_cents + credited_cents < total_cents",
            )?;
            let left = shops.number(&format!(
                "SELECT total_cents - received_cents - credited_cents FROM purchase_returns
                 WHERE id = {back}"
            ))?;
            let body = json!({ "amount_cents": 1 + dice.below(left), "method_id": method });
            post(
                "receive money",
                shop,
                format!("/purchase-returns/{back}/receive"),
                body,
            )
        }
        39 => {
            let of = choose("SELECT id, shop_id FROM purchase_returns WHERE NOT voided")?;
            void("void a return to a supplier", of, "purchase-returns")
        }
        40 => {
            let of = choose("SELECT id, shop_id FROM supplier_refunds WHERE NOT voided")?;
            void("void money from a supplier", of, "supplier-refunds")
        }
        41..=42 => {
            let (bought, shop) = choose(
                "SELECT id, shop_id FROM purchases
                 WHERE NOT voided AND paid_cents + credited_cents < goods_cents",
            )?;
            let due = shops.number(&format!(
                "SELECT goods_cents - paid_cents - credited_cents FROM purchases WHERE id = {bought}"
            ))?;
            let body = json!({ "amount_cents": 1 + dice.below(due), "method_id": method });
            post(
                "pay a supplier",
                shop,
                format!("/purchases/{bought}/payments"),
                body,
            )
        }
        43 => {
            let of = choose("SELECT id, shop_id FROM supplier_payments WHERE NOT voided")?;
            void("void a payment to a supplier", of, "supplier-payments")
        }
        44 => {
            let body = json!({ "category": "Tea", "amount_cents": amount,
                               "method_id": 1 + dice.below(3) });
            post("spend", any, "/expenses".into(), body)
        }
        45 => {
            let of = choose("SELECT id, shop_id FROM expenses WHERE NOT voided")?;
            void("void an expense", of, "expenses")
        }
        46 => {
            let out = dice.one_in(2);
            let small = dice.one_in(3);
            let body = json!({ "direction": if out { "out" } else { "in" }, "box": small,
                "amount_cents": amount, "other_shop_id": (out && !small).then_some(other) });
            post("move cash", any, "/cash-moves".into(), body)
        }
        47..=48 => {
            let goods = json!([{ "product_id": 1 + dice.below(4), "qty": qty }]);
            let body = json!({ "to_shop_id": other, "lines": goods });
            post("send", any, "/transfers".into(), body)
        }
        49..=51 => {
            let (sent, to) = choose(
                "SELECT t.id, t.to_shop_id FROM transfers t JOIN transfer_lines l
                 ON l.transfer_id = t.id WHERE l.counted_qty IS NULL",
            )?;
            let (product, qty) = (
                format!("SELECT product_id FROM transfer_lines WHERE transfer_id = {sent}"),
                format!("SELECT qty FROM transfer_lines WHERE transfer_id = {sent}"),
            );
            let arrived = (shops.number(&qty)? + dice.below(4) - 1).max(0);
            let counted = json!([{ "product_id": shops.number(&product), "qty": arrived }]);
            let path = format!("/transfers/{sent}/count");
            post("count a transfer", to, path, json!({ "lines": counted }))
        }
        52 => {
            let (sent, shop) = choose("SELECT id, shop_id FROM transfers")?;
            let product = shops.number(&format!(
                "SELECT product_id FROM transfer_lines WHERE transfer_id = {sent}"
            ));
            let body = json!({ "lines": [{ "product_id": product, "qty": qty }] });
            post(
                "correct a transfer",
                shop,
                format!("/transfers/{sent}/correct"),
                body,
            )
        }
        53..=54 => {
            let (sent, line) = choose(
                "SELECT transfer_id, id FROM transfer_lines
                 WHERE left_qty > 0 OR counted_qty > received_qty + ignored_qty",
            )?;
            let of = |what: &str| {
                shops.number(&format!(
                    "SELECT {what} FROM transfer_lines WHERE id = {line}"
                ))
            };
            let missing = of("left_qty")?;
            let (left, outcomes) = match missing {
                0 => (
                    of("counted_qty - received_qty - ignored_qty")?,
                    ["also_sent", "found", "miscounted"],
                ),
                _ => (
                    missing,
                    ["back_to_sender", "lost_by_sender", "lost_by_receiver"],
                ),
            };
            let body = json!({ "reason": "looked", "lines": [{ "product_id": of("product_id"),
                "qty": 1 + dice.below(left), "outcome": dice.of(&outcomes) }] });
            post(
                "settle a transfer",
                any,
                format!("/transfers/{sent}/settle"),
                body,
            )
        }
        55..=56 => {
            let body = json!({ "shop_id": any, "product_id": 1 + dice.below(4), "reason": "count",
                "qty_change": dice.below(9) - 4,
                "unit_cost_cents": dice.one_in(3).then_some(amount) });
            post("count stock", any, "/stock-adjustments".into(), body)
        }
        57 => {
            let (code, units) = (4, dice.below(4));
            let body = match units {
                0 => Value::Null,
                _ => json!({ "base_product_id": 2, "units": units }),
            };
            Ask {
                method: "PUT",
                ..post("link a code", any, format!("/products/{code}/link"), body)
            }
        }
        58 => {
            let (line, shop) = choose(
                "SELECT l.id, s.shop_id FROM sale_lines l JOIN sales s ON s.id = l.sale_id
                 WHERE l.returned_qty < l.qty AND NOT EXISTS
                     (SELECT 1 FROM corrections c WHERE c.sale_id = s.id AND c.status = 'open')",
            )?;
            let sold = shops.number(&format!("SELECT sale_id FROM sale_lines WHERE id = {line}"));
            let body = json!({ "sale_id": sold, "reason": "typed_wrong",
                "less": [{ "sale_line_id": line, "qty": 1 }],
                "more": dice.one_in(2).then(|| sale(dice)) });
            post("ask for a correction", shop, "/corrections".into(), body)
        }
        59 | 60 => {
            let path = format!("/customers/{}/receipts", 1 + dice.below(2));
            let body =
                json!({ "amount_cents": amount * 9, "method_id": method, "keep_rest": true });
            post("pay ahead", any, path, body)
        }
        61..=64 => {
            let (customer, shop) =
                choose("SELECT customer_id, shop_id FROM customer_ahead WHERE amount_cents > 0")?;
            // Sometimes more than there is, which is refused.
            let body = json!({ "amount_cents": amount, "method_id": method });
            post(
                "pay back what was paid ahead",
                shop,
                format!("/customers/{customer}/paybacks"),
                body,
            )
        }
        _ => {
            let (wish, shop) = choose(
                "SELECT c.id, s.shop_id FROM corrections c JOIN sales s ON s.id = c.sale_id
                 WHERE c.status = 'open'",
            )?;
            post(
                "allow a correction",
                shop,
                format!("/corrections/{wish}/approve"),
                json!({}),
            )
        }
    })
}

/// What the shops had before. It is what the owner says, so the sum is known here.
async fn begin(shops: &mut Shops, dice: &mut Dice) {
    for shop in 1..=SHOPS {
        // Goods of which nobody ever said a cost get one from whatever comes in next, anywhere.
        // So each has one here, or undoing a purchase would not bring back what was before it.
        for product in [1, 2, 4] {
            let (qty, cost) = (1 + dice.below(9), dice.amount(600));
            let body = json!({ "shop_id": shop, "product_id": product, "reason": "opening",
                               "qty_change": qty, "unit_cost_cents": cost });
            let goods = post("begin", shop, "/stock-adjustments".into(), body);
            let answer = shops.ask(&goods).await;
            assert!(answer.worked(), "{goods:?}: {answer:?}");
            shops.began_with += qty * cost;
        }
        let (owes, owed) = (dice.amount(2_000), dice.amount(2_000));
        let debt = |party: &str, due: i64| {
            json!({ "shop_id": shop, "debts": [{ party: 1, "number": format!("N-{shop}"),
                                                 "date": "2020-01-02", "due_cents": due }] })
        };
        let customer = post(
            "begin",
            shop,
            "/old-debts".into(),
            debt("customer_id", owes),
        );
        let path = "/old-supplier-debts".to_owned();
        let supplier = post("begin", shop, path, debt("supplier_id", owed));
        for ask in [customer, supplier] {
            let answer = shops.ask(&ask).await;
            assert!(answer.worked(), "{ask:?}: {answer:?}");
        }
        shops.began_with += owes - owed;
    }
}

/// A report for several days is the sum of those for each of them, and the drawer, the box and
/// the bank had the same money as the profit report says.
async fn days_add_up(shops: &Shops, seed: u64) {
    let whole = shops
        .read(&format!("/reports/profit?from={BEGINNING}"))
        .await;
    let days = shops.db.query(
        "SELECT DISTINCT business_date::TEXT FROM (
             SELECT business_date FROM day_totals UNION SELECT business_date FROM money_moves) d",
        |row| row.get::<_, String>(0),
    );
    let mut sums: BTreeMap<(i64, String), i64> = BTreeMap::new();
    let (mut counted, mut moved) = (0, 0);
    for day in &days {
        let report = shops
            .read(&format!("/reports/profit?from={day}&to={day}"))
            .await;
        for row in report["shops"].as_array().unwrap() {
            for (field, value) in row.as_object().unwrap() {
                if field.ends_with("_cents") {
                    let shop = row["shop_id"].as_i64().unwrap();
                    *sums.entry((shop, field.clone())).or_default() += value.as_i64().unwrap();
                }
            }
        }
        for shop in 1..=SHOPS {
            let drawer = shops
                .read(&format!("/cash-day?date={day}&shop_id={shop}"))
                .await;
            counted += sum(&drawer["methods"], "total_cents");
            moved += sum(&drawer["methods"], "moved_cents");
        }
    }
    for row in whole["shops"].as_array().unwrap() {
        for (field, value) in row.as_object().unwrap() {
            if field.ends_with("_cents") {
                let key = (row["shop_id"].as_i64().unwrap(), field.clone());
                assert_eq!(
                    value.as_i64(),
                    sums.get(&key).copied(),
                    "seed {seed}: {key:?}"
                );
            }
        }
    }
    assert_eq!(
        counted - moved,
        money(&whole["shops"]),
        "seed {seed}: the drawers and the profit report have different money"
    );
}

/// One run of random vouchers with nights in between. Returns the kinds that worked.
async fn run(seed: u64, steps: usize) -> BTreeSet<&'static str> {
    let mut shops = Shops::open().await;
    let mut dice = Dice::new(seed);
    begin(&mut shops, &mut dice).await;
    let (mut done, mut undone) = (BTreeSet::new(), 0);
    let mut before = figures(&shops.app, &shops.owner, &shops.db).await;
    assert_eq!(before.worth(), shops.began_with, "seed {seed}: {before:?}");
    for step in 0..steps {
        if dice.one_in(8) {
            shops.db.a_night_passes();
        }
        let Some(ask) = next(&mut dice, &shops) else {
            continue;
        };
        let answer = shops.ask(&ask).await;
        let told = format!("seed {seed}, step {step}: {ask:?}\n{answer:?}");
        let after = figures(&shops.app, &shops.owner, &shops.db).await;
        assert_eq!(
            after.worth(),
            shops.began_with + after.profit,
            "{told}\nbefore {before:?}\nafter  {after:?}"
        );
        if !answer.worked() {
            assert_eq!(before, after, "refused, and something changed: {told}");
            continue;
        }
        done.insert(ask.name);
        let wrong = ops::check(&shops.db.address).unwrap();
        assert!(wrong.is_empty(), "{told}\n{wrong:#?}");
        if let Some((table, route)) = undo(ask.name)
            && dice.one_in(3)
        {
            let newest = shops
                .number(&format!("SELECT MAX(id) FROM {table}"))
                .unwrap();
            let body = json!({ "reason": "typed wrong" });
            let back = Ask {
                who: ask.who,
                ..post("undo", 1, format!("/{route}/{newest}/void"), body)
            };
            let answer = shops.ask(&back).await;
            let now = figures(&shops.app, &shops.owner, &shops.db).await;
            if answer.worked() {
                undone += 1;
                assert_eq!(before, now, "undone, but not as before: {told}\n{answer:?}");
            } else {
                assert_eq!(after, now, "refused, and something changed: {back:?}");
            }
            before = now;
        } else {
            before = after;
        }
    }
    assert!(undone > 0, "seed {seed} undid nothing");
    days_add_up(&shops, seed).await;
    done
}

/// `ACCOUNTING_SEEDS=100` tries more, and `ACCOUNTING_FROM=100` other ones.
#[test]
fn the_books_balance_whatever_the_shops_do() {
    let number =
        |name: &str, usual: u64| std::env::var(name).map_or(usual, |text| text.parse().unwrap());
    let (from, seeds) = (number("ACCOUNTING_FROM", 0), number("ACCOUNTING_SEEDS", 8));
    let steps = usize::try_from(number("ACCOUNTING_STEPS", 150)).unwrap();
    let done: BTreeSet<&str> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..4)
            .map(|first| {
                scope.spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    let mut done = BTreeSet::new();
                    for seed in (from..from + seeds).skip(first).step_by(4) {
                        done.extend(rt.block_on(run(seed, steps)));
                    }
                    done
                })
            })
            .collect();
        runs.into_iter()
            .flat_map(|run| run.join().unwrap())
            .collect()
    });
    // Otherwise a rule could be right only because nothing of its kind happened.
    for kind in KINDS {
        assert!(
            done.contains(kind),
            "never worked: {kind}. Worked: {done:?}"
        );
    }
}

const KINDS: [&str; 30] = [
    "sell",
    "buy",
    "replace a purchase",
    "void a purchase",
    "take back",
    "take back without a voucher",
    "decide about broken goods",
    "collect",
    "collect for several",
    "void a payment",
    "send back by purchase",
    "send back",
    "receive money",
    "void a return to a supplier",
    "void money from a supplier",
    "pay a supplier",
    "void a payment to a supplier",
    "spend",
    "void an expense",
    "move cash",
    "send",
    "count a transfer",
    "correct a transfer",
    "settle a transfer",
    "count stock",
    "link a code",
    "ask for a correction",
    "allow a correction",
    "pay ahead",
    "pay back what was paid ahead",
];

/// One example of every kind of change that `changes()` knows, in random order. So a new kind is
/// tried here as soon as it has an example. What an earlier one always got in the way of is tried
/// alone, so that each of them worked at least once.
#[tokio::test]
async fn the_books_balance_after_every_kind_of_change() {
    let (mut all, mut worked) = (BTreeSet::new(), BTreeSet::new());
    for seed in 0..3 {
        let world = World::open().await;
        let app = router(App::open(&world.db.address).unwrap());
        let (mut dice, mut left) = (Dice::new(seed), world.changes());
        all.extend(left.iter().map(|ask| ask.name));
        while !left.is_empty() {
            let chosen = dice.below(i64::try_from(left.len()).unwrap());
            let ask = left.swap_remove(usize::try_from(chosen).unwrap());
            let key = format!("books-{}", left.len());
            let answer = send(&app, &world.tokens[ask.who], &key, &ask).await;
            let wrong = ops::check(&world.db.address).unwrap();
            assert!(
                wrong.is_empty(),
                "seed {seed}: {ask:?}\n{answer:?}\n{wrong:#?}"
            );
            if answer.worked() {
                worked.insert(ask.name);
            }
        }
    }
    for name in all.difference(&worked) {
        let world = World::open().await;
        let app = router(App::open(&world.db.address).unwrap());
        let ask = world.changes().into_iter().find(|ask| ask.name == *name);
        let ask = ask.unwrap();
        let answer = send(&app, &world.tokens[ask.who], "alone", &ask).await;
        assert!(answer.worked(), "{ask:?}: {answer:?}");
        let wrong = ops::check(&world.db.address).unwrap();
        assert!(wrong.is_empty(), "{ask:?}\n{wrong:#?}");
    }
}

/// Does what has to work.
async fn done(shops: &mut Shops, path: &str, body: Value) -> Value {
    let answer = shops.ask(&post("must work", 1, path.into(), body)).await;
    assert!(answer.worked(), "{path}: {answer:?}");
    answer.body
}

/// The example in docs/accounting.md, and what the page says is only nearly right.
#[tokio::test]
async fn the_page_about_the_rules_tells_the_truth() {
    let mut shops = Shops::open().await;
    let all = &mut shops;
    done(
        all,
        "/cash-moves",
        json!({ "direction": "in", "amount_cents": 10_000 }),
    )
    .await;
    let pens = json!([{ "product_id": 1, "qty": 10, "unit_price_cents": 500 }]);
    let bought = json!({ "supplier_id": 1, "freight_cents": 300, "lines": pens });
    done(all, "/purchases", bought).await;
    let pens = json!([{ "product_id": 1, "qty": 4, "unit_price_cents": 800 }]);
    let sold = json!({ "customer_id": 1, "paid_cents": 2_000, "due_cents": 1_200, "lines": pens });
    let sale = common::lab::id(&done(all, "/sales", sold).await);
    let now = async |shops: &Shops| figures(&shops.app, &shops.owner, &shops.db).await;
    let example = now(all).await;
    assert_eq!((example.goods, example.customers_owe), (3_180, 1_200));
    // The owner's money is not in `money`, which leaves out what was only moved.
    assert_eq!((example.money + 10_000, example.profit), (6_700, 1_080));
    assert_eq!(example.worth() + 10_000, 11_080);

    // The drawer should hold 6,700. What is missing is no loss.
    done(all, "/cash-counts", json!({ "counted_cents": 6_000 })).await;
    let day = all.read("/cash-day?shop_id=1").await;
    assert_eq!(day["expected_cents"], 6_700);
    let last = day["counts"].as_array().unwrap().last().unwrap()["id"].clone();
    let accept = json!({ "shop_id": 1, "date": day["date"], "reason": "gone", "count_id": last,
                         "expected_cents": 6_700 });
    done(all, "/cash-counts/accept", accept).await;
    assert_eq!(now(all).await, example);

    // A debt that is given up.
    let path = format!("/sales/{sale}/receipts");
    done(all, &path, json!({ "amount_cents": 1_200 })).await;
    let lost = json!({ "category": "Never paid", "amount_cents": 1_200 });
    done(all, "/expenses", lost).await;
    let after = now(all).await;
    assert_eq!((after.customers_owe, after.money), (0, example.money));
    assert_eq!(after.profit, example.profit - 1_200);
}
