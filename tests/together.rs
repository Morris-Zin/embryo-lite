//! Many tills at once: selling, returning, buying, sending, counting, linking and undoing
//! the same few products. Whatever order it all happened in, the books must add up.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use common::{Database, seen};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const TILLS: u64 = 12;
const STEPS: u64 = 250;
const PRODUCTS: i64 = 6;

/// Small, and the same on every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }

    fn number(&mut self, sides: i64) -> i64 {
        1 + self.roll(sides.unsigned_abs()) as i64
    }

    fn pick<T: Clone>(&mut self, from: &Mutex<Vec<T>>) -> Option<T> {
        let from = from.lock().unwrap();
        let index = self.roll(from.len().max(1) as u64) as usize;
        from.get(index).cloned()
    }
}

/// What the tills have made so far, for the others to change.
#[derive(Default)]
struct Made {
    sales: Mutex<Vec<(usize, i64)>>,
    purchases: Mutex<Vec<(usize, i64)>>,
    sent_back: Mutex<Vec<(usize, i64)>>,
    /// Those of them that the supplier still had to pay for.
    unpaid: Mutex<Vec<(usize, i64)>>,
    transfers: Mutex<Vec<(usize, i64)>>,
    broken: Mutex<Vec<i64>>,
    /// How often each kind of request worked, and how often it was refused.
    outcomes: Mutex<BTreeMap<(&'static str, bool), u64>>,
}

#[derive(Clone)]
struct Till {
    app: Router,
    db: Arc<Database>,
    made: Arc<Made>,
    /// The owner, signed in to each shop.
    tokens: Vec<String>,
}

static NEXT_KEY: AtomicU64 = AtomicU64::new(0);

impl Till {
    async fn send(&self, token: &str, method: &str, path: &str, key: u64, body: &Value) -> Value {
        let body = match body {
            Value::Null => Body::empty(),
            body => Body::from(body.to_string()),
        };
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("idempotency-key", format!("test-key-{key}"))
            .body(body)
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert!(
            !status.is_server_error(),
            "{method} {path}: {status} {answer}"
        );
        answer
    }

    /// Posts a voucher, now and then twice at the same moment as a nervous person would.
    async fn post(
        &self,
        dice: &mut Dice,
        what: &'static str,
        shop: usize,
        path: &str,
        mut body: Value,
    ) -> Option<Value> {
        seen::look(&self.db, "POST", path, &mut body);
        let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
        let token = &self.tokens[shop];
        let once = self.send(token, "POST", path, key, &body);
        let answer = if dice.roll(5) == 0 {
            let again = self.send(token, "POST", path, key, &body);
            let (first, second) = tokio::join!(once, again);
            if first["error"].is_null() && second["error"].is_null() {
                assert_eq!(first, second, "one key, two vouchers");
            }
            match first["error"].is_null() {
                true => first,
                false => second,
            }
        } else {
            once.await
        };
        let worked = answer["error"].is_null();
        *self
            .made
            .outcomes
            .lock()
            .unwrap()
            .entry((what, worked))
            .or_default() += 1;
        worked.then_some(answer)
    }

    async fn step(&self, dice: &mut Dice) {
        let shop = dice.roll(self.tokens.len() as u64) as usize;
        match dice.roll(27) {
            0..=9 => self.sell(dice, shop).await,
            10..=12 => self.take_back(dice).await,
            13..=14 => self.buy(dice, shop, None).await,
            15 => {
                let replaced = dice.pick(&self.made.purchases);
                if let Some((shop, purchase)) = replaced {
                    self.buy(dice, shop, Some(purchase)).await;
                }
            }
            16 => {
                if let Some((shop, purchase)) = dice.pick(&self.made.purchases) {
                    let path = format!("/purchases/{purchase}/void");
                    let body = json!({ "reason": "wrong" });
                    self.post(dice, "void", shop, &path, body).await;
                }
            }
            17..=18 => self.send_goods(dice, shop).await,
            23..=24 => self.send_back(dice, shop).await,
            25 => self.supplier_money(dice).await,
            19..=20 => self.count(dice).await,
            21 => {
                if let Some(line) = dice.pick(&self.made.broken) {
                    let path = format!("/broken/{line}/check");
                    let outcome = ["good", "damaged"][dice.roll(2) as usize];
                    let body = json!({ "qty": 1, "outcome": outcome });
                    self.post(dice, "broken", shop, &path, body).await;
                }
            }
            22 => {
                let body = json!({ "shop_id": shop + 1, "product_id": dice.number(PRODUCTS),
                    "reason": "count", "qty_change": dice.number(9) - 5,
                    "unit_cost_cents": dice.number(900) });
                self.post(dice, "adjustment", shop, "/stock-adjustments", body)
                    .await;
            }
            _ => self.change_a_product(dice).await,
        }
    }

    async fn sell(&self, dice: &mut Dice, shop: usize) {
        let lines: Vec<Value> = (0..dice.number(5))
            .map(|_| json!({ "product_id": dice.number(PRODUCTS), "qty": dice.number(4), "unit_price_cents": 1_000 }))
            .collect();
        let total: i64 = lines
            .iter()
            .map(|line| line["qty"].as_i64().unwrap() * 1_000)
            .sum();
        let paid = [total, 0, total / 3][dice.roll(3) as usize];
        let body = json!({ "customer_id": 1, "lines": lines, "paid_cents": paid,
                           "due_cents": total - paid });
        if let Some(sale) = self.post(dice, "sale", shop, "/sales", body).await {
            let id = sale["id"].as_i64().unwrap();
            self.made.sales.lock().unwrap().push((shop, id));
        }
    }

    async fn take_back(&self, dice: &mut Dice) {
        let Some((shop, sale)) = dice.pick(&self.made.sales) else {
            return;
        };
        if dice.roll(3) == 0 {
            let body = json!({ "amount_cents": 500 });
            let path = format!("/sales/{sale}/receipts");
            self.post(dice, "receipt", shop, &path, body).await;
            return;
        }
        let broken = dice.roll(3) == 0;
        self.bring_back(dice, shop, sale, broken).await;
    }

    async fn bring_back(&self, dice: &mut Dice, shop: usize, sale: i64, broken: bool) {
        let token = &self.tokens[shop];
        let shown = self
            .send(token, "GET", &format!("/sales/{sale}"), 0, &Value::Null)
            .await;
        let lines = shown["lines"].as_array().unwrap();
        let line = &lines[dice.roll(lines.len() as u64) as usize];
        let body = json!({ "sale_id": sale,
            "lines": [{ "sale_line_id": line["id"], "qty": 1, "broken": broken }] });
        let back = self.post(dice, "return", shop, "/returns", body).await;
        if let (Some(back), true) = (back, broken) {
            let path = format!("/returns/{}", back["id"]);
            let shown = self.send(token, "GET", &path, 0, &Value::Null).await;
            let id = shown["lines"][0]["id"].as_i64().unwrap();
            self.made.broken.lock().unwrap().push(id);
        }
    }

    async fn buy(&self, dice: &mut Dice, shop: usize, replaced: Option<i64>) {
        let lines: Vec<Value> = (0..dice.number(3))
            .map(|_| json!({ "product_id": dice.number(PRODUCTS), "qty": dice.number(30), "unit_price_cents": dice.number(900) }))
            .collect();
        let paid = [json!(null), json!(0), json!(300)][dice.roll(3) as usize].clone();
        let mut body = json!({ "supplier_id": 1, "lines": lines, "freight_cents": dice.roll(100),
                               "paid_cents": paid });
        if let Some(replaced) = replaced {
            body["replaces_id"] = json!(replaced);
            body["reason"] = json!("typed wrong");
        }
        let what = if replaced.is_some() {
            "correction"
        } else {
            "purchase"
        };
        if let Some(purchase) = self.post(dice, what, shop, "/purchases", body).await {
            let id = purchase["id"].as_i64().unwrap();
            self.made.purchases.lock().unwrap().push((shop, id));
        }
    }

    /// Goods go back to the supplier, from a purchase or from nobody knows which.
    async fn send_back(&self, dice: &mut Dice, shop: usize) {
        let from = match dice.roll(3) {
            0 => None,
            _ => dice.pick(&self.made.purchases),
        };
        let (shop, mut body) = match from {
            Some((shop, purchase)) => {
                let path = format!("/purchases/{purchase}");
                let shown = self
                    .send(&self.tokens[shop], "GET", &path, 0, &Value::Null)
                    .await;
                let lines = shown["lines"].as_array().unwrap();
                let line = &lines[dice.roll(lines.len() as u64) as usize]["id"];
                let line = json!({ "purchase_line_id": line, "qty": dice.number(6) });
                (shop, json!({ "purchase_id": purchase, "lines": [line] }))
            }
            None => {
                let line = json!({ "product_id": dice.number(PRODUCTS), "qty": dice.number(6),
                                   "unit_price_cents": dice.number(900) });
                // Nothing is owed to this one, so there is money to come.
                (shop, json!({ "supplier_id": 2, "lines": [line] }))
            }
        };
        body["received_cents"] = json!(dice.roll(2) * 50);
        let back = self
            .post(dice, "sent back", shop, "/purchase-returns", body)
            .await;
        if let Some(back) = back {
            let id = back["id"].as_i64().unwrap();
            self.made.sent_back.lock().unwrap().push((shop, id));
            if back["open_cents"].as_i64().unwrap() > 0 {
                self.made.unpaid.lock().unwrap().push((shop, id));
            }
        }
    }

    /// A supplier or a shop pays something, or a return to the supplier was wrong.
    async fn supplier_money(&self, dice: &mut Dice) {
        let what = dice.roll(3);
        let made = match what {
            0 => &self.made.purchases,
            1 => &self.made.unpaid,
            _ => &self.made.sent_back,
        };
        let Some((shop, id)) = dice.pick(made) else {
            return;
        };
        let amount = json!({ "amount_cents": 40 });
        let (what, path, body) = match what {
            0 => ("supplier paid", format!("/purchases/{id}/payments"), amount),
            1 => (
                "supplier pays",
                format!("/purchase-returns/{id}/receive"),
                amount,
            ),
            _ => (
                "sending back undone",
                format!("/purchase-returns/{id}/void"),
                json!({ "reason": "wrong" }),
            ),
        };
        self.post(dice, what, shop, &path, body).await;
    }

    async fn send_goods(&self, dice: &mut Dice, shop: usize) {
        let to = (shop + 1) % self.tokens.len();
        let first = dice.number(PRODUCTS - 1);
        let body = json!({ "to_shop_id": to + 1, "lines": [
            { "product_id": first + 1, "qty": dice.number(5) },
            { "product_id": first, "qty": dice.number(5) }] });
        if let Some(sent) = self.post(dice, "transfer", shop, "/transfers", body).await {
            let id = sent["id"].as_i64().unwrap();
            self.made.transfers.lock().unwrap().push((shop, id));
        }
    }

    /// The receiver counts, or the sender corrects, or the owner settles what is missing.
    async fn count(&self, dice: &mut Dice) {
        let Some((from, transfer)) = dice.pick(&self.made.transfers) else {
            return;
        };
        let path = format!("/transfers/{transfer}");
        let token = &self.tokens[from];
        let shown = self.send(token, "GET", &path, 0, &Value::Null).await;
        let lines = shown["lines"].as_array().unwrap();
        let to = (from + 1) % self.tokens.len();
        let missing: Vec<Value> = lines
            .iter()
            .filter(|line| line["missing_qty"].as_i64() > Some(0))
            .map(|line| {
                json!({ "product_id": line["product_id"], "qty": line["missing_qty"],
                        "outcome": "lost_by_sender" })
            })
            .collect();
        // Few transfers get this far, so whoever finds one often settles it.
        if !missing.is_empty() && dice.roll(3) > 0 {
            let body = json!({ "reason": "gone", "lines": missing });
            self.post(dice, "settlement", from, &format!("{path}/settle"), body)
                .await;
            return;
        }
        let (what, shop, end) = match dice.roll(4) {
            0 => ("sent more or less", from, "correct"),
            _ => ("count", to, "count"),
        };
        let lines: Vec<Value> = lines
            .iter()
            .map(|line| {
                let sent = line["sent_qty"].as_i64().unwrap();
                json!({ "product_id": line["product_id"],
                        "qty": (sent + dice.number(3) - 2).max(0) })
            })
            .collect();
        self.post(
            dice,
            what,
            shop,
            &format!("{path}/{end}"),
            json!({ "lines": lines }),
        )
        .await;
    }

    /// The last product becomes a pack of the first, or stands alone again.
    async fn change_a_product(&self, dice: &mut Dice) {
        let body = match dice.roll(2) {
            0 => json!({ "base_product_id": 1, "units": 3 }),
            _ => Value::Null,
        };
        let path = format!("/products/{PRODUCTS}/link");
        let body = Body::from(body.to_string());
        let request = Request::put(path)
            .header("authorization", format!("Bearer {}", self.tokens[0]))
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert!(!response.status().is_server_error());
        let prices = json!({ "1": 1_000, "2": dice.number(900) });
        let path = format!("/products/{}/prices", dice.number(PRODUCTS));
        self.send(&self.tokens[0], "PUT", &path, 0, &prices).await;
        let found = self
            .send(&self.tokens[0], "GET", "/products?q=thing", 0, &Value::Null)
            .await;
        assert_eq!(found.as_array().unwrap().len() as i64, PRODUCTS);
    }
}

/// Three shops, some goods and one owner who is signed in to each shop.
async fn open_shops(db: &Arc<Database>) -> Till {
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "owner-password")
        .await
        .unwrap();
    let mut till = Till {
        app: router(state),
        db: db.clone(),
        made: Arc::default(),
        tokens: Vec::new(),
    };
    let login = json!({ "username": "owner", "password": "owner-password" });
    let owner = till.send("", "POST", "/login", 0, &login).await["token"].clone();
    let owner = owner.as_str().unwrap();
    for shop in 1..=3 {
        let body = json!({ "code": format!("S{shop}"), "name": "Shop" });
        till.send(owner, "POST", "/shops", 0, &body).await;
    }
    for product in 1..=PRODUCTS {
        let body = json!({ "code": format!("P{product}"), "name": format!("Thing {product}"),
                           "sale_unit": "pcs", "prices": { "1": 1_000 } });
        till.send(owner, "POST", "/products", 0, &body).await;
    }
    for (kind, phone) in [
        ("customers", "0912345678"),
        ("suppliers", "0912345678"),
        ("suppliers", "0987654321"),
    ] {
        let body = json!({ "name": "Someone", "phone": phone });
        let made = till
            .send(owner, "POST", &format!("/parties/{kind}"), 0, &body)
            .await;
        assert!(made["error"].is_null(), "{kind}: {made}");
    }
    for shop in 1..=3 {
        let mut login = login.clone();
        login["shop_id"] = json!(shop);
        let answer = till.send("", "POST", "/login", 0, &login).await;
        till.tokens
            .push(answer["token"].as_str().unwrap().to_owned());
    }
    till
}

#[tokio::test(flavor = "multi_thread")]
async fn whatever_happens_at_once_the_books_add_up() {
    let db = Arc::new(Database::new());
    let till = open_shops(&db).await;
    // The other two sell far more than they have, which leaves nothing to send away.
    db.run("UPDATE shops SET sell_without_stock = false WHERE id = 3");

    let work: Vec<_> = (1..=TILLS)
        .map(|number| {
            let till = till.clone();
            tokio::spawn(async move {
                let mut dice = Dice(number.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                for _ in 0..STEPS {
                    till.step(&mut dice).await;
                }
            })
        })
        .collect();
    for till in work {
        till.await.unwrap();
    }

    let outcomes = till.made.outcomes.lock().unwrap().clone();
    for what in [
        "sale",
        "return",
        "receipt",
        "purchase",
        "correction",
        "void",
        "sent back",
        "sending back undone",
        "supplier paid",
        "supplier pays",
        "transfer",
        "count",
        "sent more or less",
        "settlement",
        "broken",
        "adjustment",
    ] {
        let worked = outcomes.get(&(what, true)).copied().unwrap_or(0);
        assert!(worked > 0, "too few to prove anything: {what} {outcomes:?}");
    }
    // Compare the order used for recent prices with the actual movements,
    // within each shop, including different tills and changes of link.
    let out_of_order = db.query(
        "SELECT id FROM (
            SELECT l.id, m.id AS movement, LAG(m.id) OVER (
                PARTITION BY m.shop_id, l.product_id ORDER BY l.sale_id, l.id) AS previous
            FROM sale_lines l LEFT JOIN stock_moves m
              ON m.kind = 'sale' AND m.ref_id = l.sale_id AND m.line_id = l.id
         ) ordered WHERE movement IS NULL OR movement <= previous",
        |row| row.get::<_, i64>(0),
    );
    assert!(out_of_order.is_empty(), "sale lines {out_of_order:?}");
    assert_eq!(ops::check(&db.address).unwrap(), Vec::<String>::new());
}

/// Payments and returns for sales of another day or shop change what two days add up to.
#[tokio::test(flavor = "multi_thread")]
async fn old_and_new_sales_never_wait_for_each_other_in_a_circle() {
    let db = Arc::new(Database::new());
    let till = open_shops(&db).await;
    let sale = |paid: i64| {
        json!({ "customer_id": 1, "paid_cents": paid, "due_cents": 1_000 - paid,
                "lines": [{ "product_id": 1, "qty": 1 }] })
    };
    let mut old = Vec::new();
    db.run("UPDATE shops SET history_days = 9, takes_all_payments = true");
    for number in 0..120 {
        if number == 60 {
            for table in ["sales", "stock_moves", "day_totals"] {
                db.run(&format!(
                    "UPDATE {table} SET business_date = business_date - 1"
                ));
            }
        }
        let shop = number % 2;
        let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
        let token = &till.tokens[shop];
        let sold = till.send(token, "POST", "/sales", key, &sale(0)).await;
        old.push((shop, sold["id"].as_i64().unwrap()));
    }
    let old = Arc::new(old);
    let work: Vec<_> = (0..6)
        .map(|worker| {
            let (till, old) = (till.clone(), old.clone());
            tokio::spawn(async move {
                let mut dice = Dice(worker + 1);
                for &(shop, id) in old.iter() {
                    let path = format!("/sales/{id}/receipts");
                    match worker {
                        0..2 => {
                            let made = till.post(&mut dice, "sale", shop, "/sales", sale(1_000));
                            assert!(made.await.is_some());
                        }
                        2 => till.bring_back(&mut dice, shop, id, false).await,
                        // Each shop takes money for what the other one sold.
                        _ if shop as u64 == worker % 2 => {
                            for _ in 0..6 {
                                let body = json!({ "amount_cents": 1 });
                                till.post(&mut dice, "receipt", 1 - shop, &path, body).await;
                            }
                        }
                        _ => {}
                    }
                }
            })
        })
        .collect();
    for till in work {
        till.await.unwrap();
    }
    let deadlocks = db.query(
        "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()",
        |row| row.get::<_, i64>(0),
    );
    assert_eq!(deadlocks, [0]);
    assert_eq!(ops::check(&db.address).unwrap(), Vec::<String>::new());
}
