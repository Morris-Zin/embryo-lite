//! Made-up shops in which every kind of voucher can be posted, and a gate between the server
//! and its database that can stop or cut a voucher at every step it takes.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use embryo_lite::{App, admin, ops, router};
use postgres::Client;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{Database, apart, seen};

/// How long anything may take before the test counts as stuck.
const STUCK: Duration = Duration::from_secs(20);

// ------------------------------------------------------------------ requests

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl Answer {
    pub fn worked(&self) -> bool {
        self.status == 200
    }
}

/// One request. `who` is an index into `World::tokens`.
#[derive(Clone, Debug)]
pub struct Ask {
    pub name: &'static str,
    pub who: usize,
    pub method: &'static str,
    pub path: String,
    pub body: Value,
}

pub async fn send(app: &Router, token: &str, key: &str, ask: &Ask) -> Answer {
    // A phone's key comes with its own word before it.
    let sort = if token.contains(' ') { "" } else { "Bearer " };
    let body = match (&ask.body, ask.method) {
        (Value::Null, "GET" | "POST" | "DELETE") => Body::empty(),
        (body, _) => Body::from(body.to_string()),
    };
    let request = Request::builder()
        .method(ask.method)
        .uri(&ask.path)
        .header("authorization", format!("{sort}{token}"))
        .header("content-type", "application/json")
        .header("idempotency-key", format!("lab-key-{key}"))
        .body(body)
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Answer { status, body }
}

// ------------------------------------------------------------------ the shops

/// Shops A and B sell below zero, C does not. B is where most happens.
pub const OWNER_IN: [usize; 3] = [0, 1, 2];
pub const CLERK: usize = 3;
/// Not people who are signed in: what they were given to sell with while the server is away.
pub const CLERK_OFFLINE: usize = 4;
pub const OWNER_OFFLINE_IN_C: usize = 5;
/// Lies in B, and may do what a phone can be given.
pub const PHONE: usize = 6;

/// The numbers that vouchers got while the shops were set up.
#[derive(Clone, Debug, Default)]
pub struct Ids {
    pub credit_sale: i64,
    /// Its goods reached the buyer, somebody said.
    pub step: i64,
    pub credit_line: i64,
    pub paid_sale: i64,
    pub paid_line: i64,
    pub receipt: i64,
    /// It cleared a sale and a part of the next one.
    pub shared_receipt: i64,
    /// Has money with the second shop, from before and from a payment that also paid a sale.
    pub ahead_customer: i64,
    pub ahead_receipt: i64,
    group_free: i64,
    group_source: i64,
    group_target: i64,
    requested: i64,
    refused_group: i64,
    broken_group: i64,
    pub old_debt: i64,
    pub old_record: i64,
    /// See `before`.
    pub old: [i64; 3],
    /// Asked for on the credit sale: fewer pens, and a cup more.
    pub correction: i64,
    pub old_supplier_debt: i64,
    pub purchase: i64,
    pub debt_purchase: i64,
    pub supplier_payment: i64,
    pub purchase_line: i64,
    pub purchase_return: i64,
    pub supplier_refund: i64,
    pub open_return: i64,
    pub sent: i64,
    pub different: i64,
    pub broken_line: i64,
    pub expense: i64,
    pub cash_move: i64,
    pub parked: i64,
    pub parked_purchase: i64,
    pub product_group: i64,
    pub product_subgroup: i64,
    pub other_product_subgroup: i64,
    pub empty_product_group: i64,
    pub count: i64,
    pub expected: i64,
    pub arrival: i64,
    pub other_arrival: i64,
    pub owed: i64,
    pub asked: i64,
    /// A badge that was scanned while the server was away.
    pub late: i64,
    pub waiting_expense: i64,
    pub statement: i64,
    pub free_lines: [i64; 2],
    pub found: i64,
    pub noted_payment: i64,
    pub order: i64,
    pub packed: i64,
    /// Customer 1 wants two of it, and customer 2 was not asked yet.
    pub new_book: i64,
    /// Nobody was asked about it yet.
    pub other_book: i64,
    /// Customer 1 is in it.
    pub group: i64,
    /// Someone is gathering it.
    pub begun: i64,
    /// It is on its way with a packed order.
    pub delivery: i64,
    pub counted_line: i64,
    pub offline_differs: i64,
    pub price_copy: i64,
}

pub struct World {
    pub db: Database,
    pub tokens: Vec<String>,
    pub ids: Ids,
    /// Raises prices, and brings back those of a copy. Both as somebody saw them.
    raise: Value,
    bring_back: Value,
    /// When, in seconds since 1970.
    made: i64,
}

pub const PEN: i64 = 1;
pub const CUP: i64 = 2;
/// Ten pens.
pub const PEN_BOX: i64 = 3;
/// A photo that the owner has sent and that nothing names yet.
pub const WAITING_PHOTO: i64 = 71;
/// Can become a box of cups.
pub const CUP_BOX: i64 = 4;

fn delayed_expense(shop: i64, at: i64) -> Value {
    json!({"category":"Tea","amount_cents":40,"late":{"shop_id":shop,"at":at,"clock_sure":false}})
}

fn seconds() -> i64 {
    let since = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
    since.as_secs().try_into().unwrap()
}

pub fn id(answer: &Value) -> i64 {
    answer["id"].as_i64().unwrap()
}

/// Asks for things that have to work.
pub struct Setup<'a> {
    app: &'a Router,
    db: &'a Database,
    next: AtomicU64,
}

impl<'a> Setup<'a> {
    pub fn new(app: &'a Router, db: &'a Database) -> Self {
        let next = AtomicU64::new(0);
        Self { app, db, next }
    }

    pub async fn ok(
        &self,
        token: &str,
        method: &'static str,
        path: &str,
        mut body: Value,
    ) -> Value {
        seen::look(self.db, method, path, &mut body);
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        let ask = Ask {
            name: "setup",
            who: 0,
            method,
            path: path.to_owned(),
            body,
        };
        let answer = send(self.app, token, &format!("setup-{key}"), &ask).await;
        assert!(answer.worked(), "{method} {path}: {answer:?}");
        answer.body
    }

    pub async fn login(&self, name: &str, shop: Option<i64>) -> String {
        let body = json!({ "username": name, "password": "long-password", "shop_id": shop });
        let answer = self.ok("", "POST", "/login", body).await;
        answer["token"].as_str().unwrap().to_owned()
    }

    /// Adds a phone to the shop, starts it, and gives what it sends.
    pub async fn phone(&self, owner: &str, shop: i64, name: &str) -> String {
        let body = json!({ "name": name, "shop_id": shop });
        let code = self.ok(owner, "POST", "/phones", body).await["code"].clone();
        let key = format!("{:064x}", self.next.fetch_add(1, Ordering::Relaxed));
        let body = json!({ "code": code, "key": key });
        self.ok("", "POST", "/phones/enroll", body).await;
        format!("Phone {key}")
    }
}

/// Files that only bring in what can be looked up.
pub const OLD_FILES: [&str; 3] = ["old-sales", "old-purchases", "old-records"];

/// What a shop did with the program it used before, from today. Returns the ids of the sale, the
/// purchase and the record.
pub fn before(db: &Database, shop: i64, amount: i64, cost: i64) -> [i64; 3] {
    let today = "(now() AT TIME ZONE 'Asia/Yangon')::DATE";
    for (table, party, amount, note, its_note) in [
        ("old_sale", "customer", amount, "", ""),
        // What was bought is a cost.
        ("old_purchase", "supplier", cost, ", note", ", 'Late'"),
    ] {
        db.run(&format!(
            "INSERT INTO {table}s (shop_id, number, is_return, business_date, {party}_id, {party},
                                   phone, search_text, discount_cents, other_cents, total_cents,
                                   paid_cents, cost_cents{note})
             VALUES ({shop}, 'BEFORE', false, {today}, 1, 'Someone', '0912345678', 'someone', 0, 0,
                     {amount}, {amount} - 100, {cost}{its_note});
             INSERT INTO {table}_lines
             SELECT id, 1, {PEN}, 'PEN', 'Pen', 1, {amount}, {amount}, {cost} FROM {table}s
             WHERE shop_id = {shop}"
        ));
    }
    db.run(&format!(
        "INSERT INTO old_records (kind, outside_id, shop_id, business_date, amount_cents, title,
                                  status, note, details, deleted, search_text)
         VALUES ('transfer', 't-{shop}', {shop}, {today}, {amount}, 'Tea', '', '',
                 '{{}}', false, 'tea')"
    ));
    ["old_sales", "old_purchases", "old_records"].map(|table| {
        let id = format!("SELECT id FROM {table} WHERE shop_id = {shop}");
        db.query(&id, |row| row.get(0))[0]
    })
}

/// What the shop wrote down today in the program it used before: an expense, a purchase, whose
/// amount is a cost, and an expense that was deleted. Returns the id of the first.
pub fn old_records(db: &Database, shop: i64, amount: i64, cost: i64) -> i64 {
    let row = |kind: &str, id: &str, amount: i64, deleted: bool| {
        format!(
            "('{kind}', '{id}-{shop}', {shop}, (now() AT TIME ZONE 'Asia/Yangon')::DATE, {amount},
              'Thing', '', 'note', '{{}}', {deleted}, 'thing')"
        )
    };
    db.run(&format!(
        "INSERT INTO old_records (kind, outside_id, shop_id, business_date, amount_cents, title,
                                  status, note, details, deleted, search_text)
         VALUES {}, {}, {}",
        row("expense", "e", amount, false),
        row("purchase", "p", cost, false),
        row("expense", "gone", amount + 7, true)
    ));
    let id = format!("SELECT id FROM old_records WHERE outside_id = 'e-{shop}'");
    db.query(&id, |row| row.get(0))[0]
}

impl World {
    pub async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state);
        let setup = Setup::new(&app, &db);
        let owner = setup.login("owner", None).await;
        for (code, below_zero) in [("A", true), ("B", true), ("C", false)] {
            let body = json!({ "code": code, "name": format!("Shop {code}"), "history_days": 4,
                               "sell_without_stock": below_zero });
            setup.ok(&owner, "POST", "/shops", body).await;
        }
        for (code, name) in [
            ("PEN", "Pen"),
            ("CUP", "Cup"),
            ("PENBOX", "Pens"),
            ("CUPBOX", "Cups"),
        ] {
            let body = json!({ "code": code, "name": name, "sale_unit": "pcs",
                               "prices": { "1": 1_000, "2": 900 } });
            setup.ok(&owner, "POST", "/products", body).await;
        }
        let link = json!({ "base_product_id": PEN, "units": 10 });
        setup
            .ok(&owner, "PUT", &format!("/products/{PEN_BOX}/link"), link)
            .await;
        for kind in ["customers", "suppliers"] {
            let body = json!({ "name": "Someone", "phone": "0912345678" });
            setup
                .ok(&owner, "POST", &format!("/parties/{kind}"), body)
                .await;
        }
        let other = json!({ "name": "Another", "phone": "0987654321" });
        setup.ok(&owner, "POST", "/parties/suppliers", other).await;
        let bank = json!({ "name": "Bank", "active": true });
        setup.ok(&owner, "POST", "/payment-methods", bank).await;
        let clerk = json!({ "username": "clerk", "password": "long-password", "shop_ids": [2],
                            "can_fix_recent_vouchers": true });
        setup.ok(&owner, "POST", "/staff", clerk).await;

        let mut tokens = Vec::new();
        for shop in 1..=3 {
            tokens.push(setup.login("owner", Some(shop)).await);
        }
        tokens.push(setup.login("clerk", None).await);
        let mut ids = Self::vouchers(&setup, &tokens).await;
        db.run("UPDATE shops SET sells_offline = true");
        for who in [CLERK, OWNER_IN[2]] {
            let pass = setup
                .ok(&tokens[who], "POST", "/offline-pass", Value::Null)
                .await;
            tokens.push(pass["token"].as_str().unwrap().to_owned());
        }
        tokens.push(setup.phone(&tokens[OWNER_IN[1]], 2, "Phone in B").await);
        // Neither the time nor the price is right.
        let odd = json!({ "place": 9, "sold_at": 5, "paid_cents": 700, "lines": [
            { "product_id": CUP, "qty": 1, "price_level": 1, "unit_price_cents": 700 }] });
        let odd = setup
            .ok(&tokens[OWNER_OFFLINE_IN_C], "POST", "/offline-sales", odd)
            .await;
        ids.offline_differs = id(&odd);
        // One waits for a voucher, and two show the pen.
        db.run(&format!(
            "INSERT INTO photos (id, shop_id, user_id, created_at, width, height, bytes, hash, waiting)
             SELECT n, 2, 1, 0, 1, 1, 1, n, n = {WAITING_PHOTO} FROM UNNEST(ARRAY[{WAITING_PHOTO}, 72, 73]) n;
             INSERT INTO photo_files SELECT id, '\\x00', '\\x00' FROM photos;
             INSERT INTO photo_links (photo_id, kind, of_id, business_date, added_at, added_by)
             SELECT id, 'product', {PEN}, CURRENT_DATE, 0, 1 FROM photos WHERE NOT waiting ORDER BY id;
             UPDATE products SET photo_url = 'photos/72' WHERE id = {PEN}"
        ));
        Self::groups(&setup, &tokens, &mut ids).await;
        let first = tokens[OWNER_IN[0]].as_str();
        // A has not made a sale. One proof to undo and one waiting photo for a new proof.
        db.run("INSERT INTO photos (id, shop_id, user_id, created_at, width, height, bytes, hash)
                SELECT n, 1, 1, 0, 1, 1, 1, n FROM UNNEST(ARRAY[74, 75]) n;
                INSERT INTO photo_files SELECT id, '\\x00', '\\x00' FROM photos WHERE id IN (74, 75)");
        let proof = json!({ "paid_at": seconds(), "method_id": 2, "amount_cents": 901,
                            "reference": "P-1", "photo_id": 74 });
        ids.noted_payment = id(&setup.ok(first, "POST", "/noted-payments", proof).await);
        let old = json!({ "shop_id": 2, "debts": [
            { "customer_id": 1, "number": "A-1", "date": "2020-01-02", "due_cents": 1_000 }] });
        let old = setup.ok(first, "POST", "/old-debts", old).await;
        ids.old_debt = old["ids"][0].as_i64().unwrap();
        ids.old_record = old_records(&db, 2, 5_000, 3_000);
        ids.old = before(&db, 2, 5_000, 3_000);
        let old = json!({ "shop_id": 2, "debts": [
            { "supplier_id": 1, "number": "A-1", "date": "2020-01-02", "due_cents": 1_000 }] });
        let old = setup.ok(first, "POST", "/old-supplier-debts", old).await;
        ids.old_supplier_debt = old["ids"][0].as_i64().unwrap();
        let one = |seen: Option<i64>, price: i64| {
            json!({ "prices": [{ "product_id": CUP, "level": 5, "seen_cents": seen,
                                 "price_cents": price }] })
        };
        setup
            .ok(first, "POST", "/price-list/typed", one(None, 700))
            .await;
        let kept = json!({ "name": "Before" });
        ids.price_copy = id(&setup.ok(first, "POST", "/price-list/copies", kept).await);
        setup
            .ok(first, "POST", "/price-list/typed", one(Some(700), 800))
            .await;
        let mut raise = json!({ "products": [PEN, CUP], "levels": [1, 2],
                                "percent_hundredths": 1_000 });
        let mut bring_back = json!({ "all": true, "levels": [1, 2, 3, 4, 5],
                                     "copy_id": ids.price_copy });
        for change in [&mut raise, &mut bring_back] {
            let shown = setup
                .ok(first, "POST", "/price-list/preview", change.clone())
                .await;
            change["seen"] = shown["seen"].clone();
        }
        drop(app);
        Self {
            db,
            tokens,
            ids,
            raise,
            bring_back,
            made: seconds(),
        }
    }

    // Separate product and customer so the original stock counts and debts stay current.
    async fn groups(t: &Setup<'_>, tokens: &[String], ids: &mut Ids) {
        let (c, b) = (&tokens[2], &tokens[1]);
        let product = id(&t
            .ok(
                c,
                "POST",
                "/products",
                json!({"code":"PAD","name":"Pad","sale_unit":"pcs","prices":{"1":100}}),
            )
            .await);
        // A remains free of sales for the noted-payment tests. C sells four pads.
        t.ok(c, "POST", "/stock-adjustments",
             json!({"shop_id":3,"product_id":product,"reason":"opening","qty_change":4,"unit_cost_cents":50})).await;
        let customer = id(&t
            .ok(
                c,
                "POST",
                "/parties/customers",
                json!({"name":"Payer","phone":"123456789"}),
            )
            .await);
        let pay = async |who: &str, amount: i64| {
            let sale = t
                .ok(
                    who,
                    "POST",
                    "/sales",
                    json!({"customer_id":customer,
                "lines":[{"product_id":product,"qty":1}],"due_cents":100-amount,
                "payments":[{"method_id":2,"amount_cents":amount}]}),
                )
                .await;
            t.db.query(
                &format!("SELECT id FROM receipts WHERE sale_id={}", id(&sale)),
                |r| r.get::<_, i64>(0),
            )[0]
        };
        let group = async |source: i64| {
            id(&t
                .ok(
                    c,
                    "POST",
                    "/payment-groups",
                    json!({"source_receipt_id":source,"source_revision":1,
                "source_cents":20,"total_cents":42,"target_shop_id":2}),
                )
                .await)
        };
        ids.group_free = pay(c, 20).await;
        ids.group_source = pay(c, 20).await;
        ids.group_target = pay(b, 22).await;
        ids.requested = group(ids.group_source).await;
        ids.refused_group = group(pay(c, 20).await).await;
        t.ok(
            b,
            "POST",
            &format!("/payment-groups/{}/answer", ids.refused_group),
            json!({"decision":"refuse","reason":"not ours","version":1,"source_revision":1}),
        )
        .await;
        ids.broken_group = group(pay(c, 20).await).await;
        let other = pay(b, 22).await;
        t.ok(
            b,
            "POST",
            &format!("/payment-groups/{}/answer", ids.broken_group),
            json!({"decision":"link","version":1,"source_revision":1,"target_receipt_id":other,
                    "target_revision":1,"target_cents":22}),
        )
        .await;
        t.ok(
            b,
            "POST",
            &format!("/receipts/{other}/void"),
            json!({"reason":"wrong shop"}),
        )
        .await;
    }

    /// A little of everything, for others to change.
    async fn vouchers(setup: &Setup<'_>, tokens: &[String]) -> Ids {
        let mut ids = Ids::default();
        let [a, b, c] = OWNER_IN.map(|shop| tokens[shop].as_str());
        for (shop, qty) in [(1, 7), (3, 3)] {
            let body = json!({ "shop_id": shop, "product_id": PEN, "reason": "opening",
                               "qty_change": qty, "unit_cost_cents": 301 });
            setup.ok(a, "POST", "/stock-adjustments", body).await;
        }
        let buy = |qty: i64, price: i64, paid: Option<i64>| {
            json!({ "supplier_id": 1, "freight_cents": 7, "paid_cents": paid,
                    "lines": [{ "product_id": PEN, "qty": qty, "unit_price_cents": price },
                              { "product_id": CUP, "qty": 3, "unit_price_cents": 211 }] })
        };
        ids.purchase = id(&setup.ok(b, "POST", "/purchases", buy(11, 333, None)).await);
        ids.debt_purchase = id(&setup
            .ok(b, "POST", "/purchases", buy(5, 401, Some(0)))
            .await);
        let path = format!("/purchases/{}/payments", ids.debt_purchase);
        setup
            .ok(b, "POST", &path, json!({ "amount_cents": 500 }))
            .await;
        let payments = setup.ok(b, "GET", "/supplier-payments", Value::Null).await;
        ids.supplier_payment = id(&payments[0]);
        let bought = format!("/purchases/{}", ids.purchase);
        let bought = setup.ok(b, "GET", &bought, Value::Null).await;
        ids.purchase_line = id(&bought["lines"][1]);
        // The first supplier is owed something, and the second one owes something.
        for (supplier, kept) in [(1, &mut ids.purchase_return), (2, &mut ids.open_return)] {
            let back = json!({ "supplier_id": supplier, "received_cents": 100,
                "lines": [{ "product_id": PEN, "qty": 1, "unit_price_cents": 320 }] });
            *kept = id(&setup.ok(b, "POST", "/purchase-returns", back).await);
        }
        let back = format!("/purchase-returns/{}", ids.purchase_return);
        let back = setup.ok(b, "GET", &back, Value::Null).await;
        ids.supplier_refund = id(&back["refunds"][0]);

        let sell = |paid: i64, due: i64| {
            json!({ "customer_id": 1, "paid_cents": paid, "due_cents": due,
                    "lines": [{ "product_id": PEN, "qty": 4 }, { "product_id": CUP, "qty": 1 }] })
        };
        ids.credit_sale = id(&setup.ok(b, "POST", "/sales", sell(1_000, 4_000)).await);
        ids.paid_sale = id(&setup.ok(b, "POST", "/sales", sell(5_000, 0)).await);
        for (sale, line) in [
            (ids.credit_sale, &mut ids.credit_line),
            (ids.paid_sale, &mut ids.paid_line),
        ] {
            let shown = setup
                .ok(b, "GET", &format!("/sales/{sale}"), Value::Null)
                .await;
            *line = id(&shown["lines"][0]);
        }
        let wish = json!({ "sale_id": ids.credit_sale, "reason": "not_found",
            "less": [{ "sale_line_id": ids.credit_line, "qty": 2 }],
            "more": { "customer_id": 1, "paid_cents": 400, "due_cents": 600,
                      "lines": [{ "product_id": CUP, "qty": 1 }] } });
        ids.correction = id(&setup.ok(b, "POST", "/corrections", wish).await);
        let arrived = json!({ "step": "arrived" });
        let path = format!("/sales/{}/steps", ids.credit_sale);
        ids.step = id(&setup.ok(b, "POST", &path, arrived).await);
        let path = format!("/sales/{}/receipts", ids.credit_sale);
        setup
            .ok(
                b,
                "POST",
                &path,
                json!({ "amount_cents": 700, "method_id": 2 }),
            )
            .await;
        let receipts = setup.ok(b, "GET", "/receipts", Value::Null).await;
        ids.receipt = id(&receipts[0]);
        let other = json!({ "name": "Other customer", "phone": "0912" });
        setup.ok(b, "POST", "/parties/customers", other).await;
        let more = json!({ "supplier_id": 1,
            "lines": [{ "product_id": CUP, "qty": 5, "unit_price_cents": 211 }] });
        setup.ok(b, "POST", "/purchases", more).await;
        for (qty, due) in [(1, 1_000), (2, 2_000)] {
            let sale = json!({ "customer_id": 2, "paid_cents": 0, "due_cents": due,
                               "lines": [{ "product_id": CUP, "qty": qty }] });
            setup.ok(b, "POST", "/sales", sale).await;
        }
        Self::paid_ahead(setup, b, &mut ids).await;
        let shared = json!({ "amount_cents": 1_500 });
        let shared = setup.ok(b, "POST", "/customers/2/receipts", shared).await;
        ids.shared_receipt = id(&shared);
        let back = json!({ "sale_id": ids.paid_sale,
                           "lines": [{ "sale_line_id": ids.paid_line, "qty": 1, "broken": true }] });
        let back = setup.ok(b, "POST", "/returns", back).await;
        let back = setup
            .ok(b, "GET", &format!("/returns/{}", id(&back)), Value::Null)
            .await;
        ids.broken_line = id(&back["lines"][0]);

        let goods = json!({ "to_shop_id": 1, "lines": [{ "product_id": PEN, "qty": 2 },
                                                       { "product_id": CUP, "qty": 1 }] });
        ids.sent = id(&setup.ok(b, "POST", "/transfers", goods.clone()).await);
        ids.different = id(&setup.ok(b, "POST", "/transfers", goods).await);
        let path = format!("/transfers/{}/count", ids.different);
        let counted = json!({ "lines": [{ "product_id": PEN, "qty": 1 },
                                        { "product_id": CUP, "qty": 2 }] });
        setup.ok(a, "POST", &path, counted).await;

        let rent = json!({ "category": "Rent", "amount_cents": 90 });
        setup.ok(b, "POST", "/expenses", rent).await;
        ids.expense = id(&setup.ok(b, "GET", "/expenses", Value::Null).await[0]);
        let cash = json!({ "direction": "out", "amount_cents": 50, "other_shop_id": 1 });
        setup.ok(b, "POST", "/cash-moves", cash).await;
        ids.cash_move = id(&setup.ok(b, "GET", "/cash-moves", Value::Null).await[0]);
        for (kind, kept) in [
            ("sale", &mut ids.parked),
            ("purchase", &mut ids.parked_purchase),
        ] {
            let body = json!({ "kind": kind, "body": { "note": "unfinished" } });
            *kept = id(&setup.ok(b, "POST", "/parked", body).await);
        }
        let count = json!({ "counted_cents": 1 });
        let day = setup.ok(b, "POST", "/cash-counts", count).await;
        let phone = setup.phone(a, 1, "Phone in A").await;
        let waiting = setup
            .ok(&phone, "POST", "/expenses", delayed_expense(1, seconds()))
            .await;
        ids.waiting_expense = waiting["late_entry_id"].as_i64().unwrap();
        ids.count = id(day["counts"].as_array().unwrap().last().unwrap());
        ids.expected = day["expected_cents"].as_i64().unwrap();
        setup.ok(c, "GET", "/me", Value::Null).await;
        Self::everyday_work(setup, a, b, &mut ids).await;
        ids
    }

    /// People at work, goods at the door, and a bank statement.
    async fn everyday_work(setup: &Setup<'_>, a: &str, b: &str, ids: &mut Ids) {
        let whole_day = json!({ "start": "00:00", "end": "23:59" });
        setup.ok(b, "PUT", "/shops/2/hours", whole_day).await;
        for name in ["At work", "At home"] {
            let person = json!({ "name": name, "shop_id": 2, "joined": "2020-01-01",
                                 "monthly_pay_cents": 100, "active": true });
            setup.ok(b, "POST", "/people", person).await;
        }
        for action in ["come", "leave"] {
            if action == "leave" {
                setup
                    .db
                    .run("UPDATE attendance SET came_at = came_at - 11 WHERE person_id = 1");
            }
            let scan = json!({ "action": action, "person_id": 1 });
            setup.ok(b, "POST", "/attendance/scan", scan).await;
        }
        let card = json!({ "card": "the card of person 2" });
        setup.ok(b, "PUT", "/people/2/badge", card).await;
        ids.late = id(&setup.ok(b, "POST", "/attendance/late", late_scan()).await);
        ids.asked = id(&setup.ok(b, "GET", "/attendance/waiting", Value::Null).await[0]);
        for (purchase, kept) in [
            (Some(ids.purchase), &mut ids.arrival),
            (None, &mut ids.other_arrival),
        ] {
            let van = json!({ "supplier_id": 1, "note": "van" });
            *kept = id(&setup.ok(b, "POST", "/arrivals", van).await);
            if let Some(purchase) = purchase {
                let body = json!({ "purchase_id": purchase });
                setup
                    .ok(b, "PUT", &format!("/arrivals/{kept}/purchase"), body)
                    .await;
            }
        }
        let chairs = json!({ "customer_id": 1, "note": "Chairs", "sale_id": ids.paid_sale });
        ids.owed = id(&setup.ok(b, "POST", "/owed-goods", chairs).await);

        // One line is the payment that was collected for the credit sale. Two are unknown.
        let account = json!({ "method_id": 2, "name": "Account", "since": "2020-01-01" });
        setup.ok(a, "POST", "/bank-accounts", account).await;
        let now = seconds();
        let line = |amount: i64| json!({ "at": now - 1, "amount_cents": amount, "sender": "S", "reference": "R" });
        let statement = json!({ "account_id": 1, "from_at": now - 9, "to_at": now,
                                "lines": [line(700), line(41), line(42)] });
        let added = setup.ok(a, "POST", "/bank-statements", statement).await;
        assert_eq!(added["found"], 1, "{added}");
        ids.statement = id(&setup.ok(a, "GET", "/bank-statements", Value::Null).await[0]);
        ids.found = id(&setup.ok(a, "GET", "/bank-matches", Value::Null).await[0]);
        let day = setup
            .ok(a, "GET", "/bank-day?method_id=2", Value::Null)
            .await;
        let free = day["only_in_bank"].as_array().unwrap();
        ids.free_lines = [id(&free[0]), id(&free[1])];
        // Entered after the statement, so only looking again finds it.
        let late = json!({ "amount_cents": 41, "method_id": 2 });
        setup.ok(b, "POST", "/customers/2/receipts", late).await;

        let mut on_the_way = 0;
        for (stages, kept) in [
            (0, &mut ids.order),
            (3, &mut ids.packed),
            (3, &mut on_the_way),
            (0, &mut ids.begun),
        ] {
            let wanted = json!({ "customer_id": 1, "lines": [{ "product_id": PEN, "qty": 2 }] });
            *kept = id(&setup.ok(b, "POST", "/orders", wanted).await);
            for status in ["ordered", "gathered", "checked"].iter().take(stages) {
                for route in ["start", "finish"] {
                    let who = json!({ "status": status, "person_id": 1 });
                    setup
                        .ok(b, "POST", &format!("/orders/{kept}/{route}"), who)
                        .await;
                }
            }
        }
        let begin = json!({ "status": "ordered", "person_id": 1 });
        let path = format!("/orders/{}/start", ids.begun);
        setup.ok(b, "POST", &path, begin).await;
        let bring = json!({ "order_ids": [on_the_way], "person_id": 1 });
        ids.delivery = id(&setup.ok(b, "POST", "/deliveries", bring).await);
        Self::new_books(setup, b, ids).await;
        Self::product_groups(setup, b, ids).await;
        let mut counted = json!({ "lines": [{ "product_id": PEN, "qty": 1 }] });
        seen::look_at_shelf(setup.db, 2, &mut counted);
        setup.ok(b, "POST", "/stock-checks", counted).await;
        let open = setup
            .ok(b, "GET", "/stock-checks?open=true", Value::Null)
            .await;
        ids.counted_line = id(&open[0]["lines"][0]);
    }

    async fn product_groups(setup: &Setup<'_>, b: &str, ids: &mut Ids) {
        let group = json!({ "code": "7", "name": "Maps" });
        ids.product_group = id(&setup.ok(b, "POST", "/product-groups", group).await);
        for (name, kept) in [
            ("Small", &mut ids.product_subgroup),
            ("Large", &mut ids.other_product_subgroup),
        ] {
            let subgroup = json!({ "group_id": ids.product_group, "name": name });
            *kept = id(&setup.ok(b, "POST", "/product-subgroups", subgroup).await);
        }
        let empty = json!({ "name": "Globes" });
        ids.empty_product_group = id(&setup.ok(b, "POST", "/product-groups", empty).await);
    }

    async fn paid_ahead(setup: &Setup<'_>, b: &str, ids: &mut Ids) {
        let who = json!({ "name": "Ahead", "phone": "0913" });
        ids.ahead_customer = id(&setup.ok(b, "POST", "/parties/customers", who).await);
        let customer = ids.ahead_customer;
        let before = json!({ "shop_id": 2, "customer_id": customer, "amount_cents": 300 });
        setup.ok(b, "POST", "/old-ahead", before).await;
        let sale = |due: i64| {
            json!({ "customer_id": customer, "paid_cents": 1_000 - due, "due_cents": due,
                    "lines": [{ "product_id": CUP, "qty": 1 }] })
        };
        setup.ok(b, "POST", "/sales", sale(700)).await;
        let more = json!({ "amount_cents": 1_500, "keep_rest": true });
        let path = format!("/customers/{customer}/receipts");
        ids.ahead_receipt = id(&setup.ok(b, "POST", &path, more).await);
        setup.ok(b, "POST", "/sales", sale(600)).await;
    }

    async fn new_books(setup: &Setup<'_>, b: &str, ids: &mut Ids) {
        let group = json!({ "name": "Schools" });
        ids.group = id(&setup.ok(b, "POST", "/customer-groups", group).await);
        let path = format!("/customer-groups/{}/members", ids.group);
        setup.ok(b, "POST", &path, json!({ "add": [1] })).await;
        let book = json!({ "name": "Grade 5", "product_id": PEN });
        ids.new_book = id(&setup.ok(b, "POST", "/new-books", book).await);
        let other = json!({ "name": "Grade 8" });
        ids.other_book = id(&setup.ok(b, "POST", "/new-books", other).await);
        let path = format!("/new-books/{}/customers", ids.new_book);
        let both = json!({ "customer_ids": [1, 2] });
        setup.ok(b, "POST", &path, both).await;
        let two = json!({ "answer": "order", "qty": 2, "note": "", "seen_answers": 0 });
        setup.ok(b, "POST", &format!("{path}/1/answer"), two).await;
    }

    /// One of every kind of change, chosen so that they want the same goods, debts and days.
    /// Whoever asks for one saw the shops as they are in the original.
    pub fn changes(&self) -> Vec<Ask> {
        let mut changes = self.wanted();
        for ask in &mut changes {
            seen::look(&self.db, ask.method, &ask.path, &mut ask.body);
            if ask.path == "/stock-checks" {
                seen::look_at_shelf(&self.db, 2, &mut ask.body);
            }
        }
        changes
    }

    fn wanted(&self) -> Vec<Ask> {
        let ids = &self.ids;
        let (a, b, c) = (OWNER_IN[0], OWNER_IN[1], OWNER_IN[2]);
        let post = |name, who, path: String, body| Ask {
            name,
            who,
            method: "POST",
            path,
            body,
        };
        let put = |name, path: String, body| Ask {
            name,
            who: b,
            method: "PUT",
            path,
            body,
        };
        let reason = json!({ "reason": "typed wrong" });
        let sale = |product: i64, qty: i64, parked: Option<i64>| {
            json!({ "paid_cents": qty * 1_000, "parked_id": parked,
                    "lines": [{ "product_id": product, "qty": qty }] })
        };
        let purchase = |replaces: Option<i64>, parked: Option<i64>| {
            json!({ "supplier_id": 1, "freight_cents": 13, "replaces_id": replaces,
                    "parked_id": parked, "reason": replaces.map(|_| "typed wrong"),
                    "lines": [{ "product_id": CUP, "qty": 2, "unit_price_cents": 199 },
                              { "product_id": PEN, "qty": 9, "unit_price_cents": 350,
                                "new_prices": { "2": 950 } }] })
        };
        let back = |line: i64, sale: i64, qty: i64| json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": qty }] });
        let offline = |product: i64, qty: i64, price: i64| {
            json!({ "place": 1, "sold_at": self.made, "paid_cents": qty * price, "lines": [
                { "product_id": product, "qty": qty, "price_level": 1,
                  "unit_price_cents": price }] })
        };
        vec![
            post(
                "ask to group two payments",
                c,
                "/payment-groups".into(),
                json!({"source_receipt_id":ids.group_free,"source_revision":1,"source_cents":20,"total_cents":42,"target_shop_id":2}),
            ),
            post(
                "refresh a payment request",
                c,
                format!("/payment-groups/{}/ask", ids.requested),
                json!({"source_receipt_id":ids.group_source,"version":1,"source_revision":1,"source_cents":20,"total_cents":43,"target_shop_id":2}),
            ),
            post(
                "link a payment",
                b,
                format!("/payment-groups/{}/answer", ids.requested),
                json!({"decision":"link","version":1,"source_revision":1,"target_receipt_id":ids.group_target,"target_revision":1,"target_cents":22}),
            ),
            post(
                "refuse a payment",
                b,
                format!("/payment-groups/{}/answer", ids.requested),
                json!({"decision":"refuse","version":1,"source_revision":1,"reason":"not ours"}),
            ),
            post(
                "withdraw a payment request",
                c,
                format!("/payment-groups/{}/withdraw", ids.requested),
                json!({"version":1,"source_revision":1}),
            ),
            post(
                "explain a refused payment",
                c,
                format!("/payment-groups/{}/match", ids.refused_group),
                json!({"version":2,"source_revision":1,"total_cents":42,"line_id":ids.free_lines[0],"reason":"rest left open"}),
            ),
            post(
                "release a broken group",
                c,
                format!("/payment-groups/{}/release", ids.broken_group),
                json!({"version":3,"source_revision":1,"target_revision":2,"reason":"reviewed"}),
            ),
            post(
                "note a payment without a sale",
                a,
                "/noted-payments".into(),
                json!({"paid_at": self.made, "method_id": 2, "amount_cents": 902,
                       "reference": "P-2", "photo_id": 75}),
            ),
            post(
                "void a noted payment",
                a,
                format!("/noted-payments/{}/void", ids.noted_payment),
                json!({ "reason": "typed wrong", "version": 1 }),
            ),
            post(
                "raise many prices",
                a,
                "/price-list/changes".into(),
                self.raise.clone(),
            ),
            post(
                "go back to a copy of the prices",
                b,
                "/price-list/changes".into(),
                self.bring_back.clone(),
            ),
            post(
                "type prices into the list",
                c,
                "/price-list/typed".into(),
                json!({ "prices": [
                    { "product_id": PEN_BOX, "level": 2, "seen_cents": 900, "price_cents": null },
                    { "product_id": PEN, "level": 2, "seen_cents": 900, "price_cents": 800 }] }),
            ),
            post(
                "say that a supplier no longer sells something",
                a,
                "/price-list/sellers".into(),
                json!({ "supplier_id": 1, "products": [PEN_BOX], "sells": false }),
            ),
            post(
                "say that a supplier sells something",
                b,
                "/price-list/sellers".into(),
                json!({ "supplier_id": 2, "products": [PEN, CUP], "sells": true }),
            ),
            post(
                "sold offline by staff",
                CLERK_OFFLINE,
                "/offline-sales".into(),
                offline(PEN, 12, 1_000),
            ),
            post(
                "sold offline with the same number",
                CLERK_OFFLINE,
                "/offline-sales".into(),
                offline(CUP, 2, 950),
            ),
            post(
                "sold offline below zero",
                OWNER_OFFLINE_IN_C,
                "/offline-sales".into(),
                offline(PEN, 5, 1_000),
            ),
            post(
                "see what differs in an offline sale",
                a,
                format!("/offline-sales/{}/seen", ids.offline_differs),
                Value::Null,
            ),
            post("sell the last ones", c, "/sales".into(), sale(PEN, 3, None)),
            post("sell below zero", b, "/sales".into(), sale(PEN, 12, None)),
            post(
                "sell a box, as staff",
                CLERK,
                "/sales".into(),
                sale(PEN_BOX, 1, None),
            ),
            post(
                "finish a parked sale",
                b,
                "/sales".into(),
                sale(CUP, 1, Some(ids.parked)),
            ),
            post(
                "take back all",
                b,
                "/returns".into(),
                back(ids.credit_line, ids.credit_sale, 4),
            ),
            post(
                "mend a sale",
                b,
                "/returns".into(),
                json!({ "sale_id": ids.credit_sale, "only_this_sale": true,
                        "lines": [{ "sale_line_id": ids.credit_line, "qty": 4 }] }),
            ),
            post(
                "ask for a correction",
                b,
                "/corrections".into(),
                json!({ "sale_id": ids.paid_sale, "reason": "typed_wrong",
                        "less": [{ "sale_line_id": ids.paid_line, "qty": 1 }] }),
            ),
            post(
                "ask for another correction",
                b,
                "/corrections".into(),
                json!({ "sale_id": ids.paid_sale, "reason": "not_found",
                        "less": [{ "sale_line_id": ids.paid_line, "qty": 1 }] }),
            ),
            post(
                "allow a correction",
                CLERK,
                format!("/corrections/{}/approve", ids.correction),
                json!({ "seen_refund_cents": 0 }),
            ),
            post(
                "refuse a correction",
                b,
                format!("/corrections/{}/refuse", ids.correction),
                reason.clone(),
            ),
            post(
                "do without a correction",
                b,
                format!("/corrections/{}/withdraw", ids.correction),
                Value::Null,
            ),
            post(
                "take back some",
                b,
                "/returns".into(),
                back(ids.paid_line, ids.paid_sale, 2),
            ),
            post(
                "collect a debt",
                b,
                format!("/sales/{}/receipts", ids.credit_sale),
                json!({ "amount_cents": 2_300 }),
            ),
            post(
                "collect for the oldest sales",
                b,
                "/customers/1/receipts".into(),
                json!({ "amount_cents": 2_100, "method_id": 2 }),
            ),
            post(
                "sell to somebody who paid ahead",
                b,
                "/sales".into(),
                json!({ "customer_id": ids.ahead_customer, "paid_cents": 0, "due_cents": 1_000,
                        "lines": [{ "product_id": PEN, "qty": 1 }] }),
            ),
            post(
                "take more than is owed",
                b,
                format!("/customers/{}/receipts", ids.ahead_customer),
                json!({ "amount_cents": 1_300, "keep_rest": true }),
            ),
            post(
                "give back what was paid ahead",
                b,
                format!("/customers/{}/paybacks", ids.ahead_customer),
                json!({ "amount_cents": 400 }),
            ),
            post(
                "void a payment whose rest was used",
                b,
                format!("/receipts/{}/void", ids.ahead_receipt),
                reason.clone(),
            ),
            post(
                "correct what was paid ahead before",
                b,
                "/old-ahead".into(),
                json!({ "shop_id": 2, "customer_id": ids.ahead_customer, "amount_cents": 200 }),
            ),
            post(
                "bring over old debts",
                OWNER_IN[0],
                "/old-debts".into(),
                json!({ "shop_id": 2, "debts": [
                    { "customer_id": 2, "number": "A-2", "date": "2020-01-03", "due_cents": 700 },
                    { "customer_id": 1, "number": "A-3", "date": "2020-01-01", "due_cents": 500 }] }),
            ),
            post(
                "correct an old debt",
                OWNER_IN[0],
                format!("/old-debts/{}/correct", ids.old_debt),
                json!({ "due_cents": 900 }),
            ),
            post(
                "bring over old debts to suppliers",
                OWNER_IN[0],
                "/old-supplier-debts".into(),
                json!({ "shop_id": 2, "debts": [
                    { "supplier_id": 2, "number": "A-2", "date": "2020-01-03", "due_cents": 700 },
                    { "supplier_id": 1, "number": "A-3", "date": "2020-01-01", "due_cents": 500 }] }),
            ),
            post(
                "correct an old debt to a supplier",
                OWNER_IN[0],
                format!("/old-supplier-debts/{}/correct", ids.old_supplier_debt),
                json!({ "goods_cents": 1_200 }),
            ),
            post(
                "take back without a voucher",
                b,
                "/returns".into(),
                json!({ "customer_id": 1,
                        "lines": [{ "product_id": PEN, "qty": 1, "unit_price_cents": 900 }] }),
            ),
            post(
                "leave the money of a return here",
                b,
                "/returns".into(),
                json!({ "customer_id": ids.ahead_customer, "keep_rest": true,
                        "lines": [{ "product_id": PEN, "qty": 2, "unit_price_cents": 900 }] }),
            ),
            post(
                "void a receipt for several sales",
                b,
                format!("/receipts/{}/void", ids.shared_receipt),
                reason.clone(),
            ),
            post(
                "void a receipt",
                b,
                format!("/receipts/{}/void", ids.receipt),
                reason.clone(),
            ),
            post(
                "buy",
                b,
                "/purchases".into(),
                purchase(None, Some(ids.parked_purchase)),
            ),
            post(
                "buy what arrived",
                b,
                "/purchases".into(),
                json!({ "supplier_id": 1, "paid_cents": 0, "arrival_id": ids.other_arrival,
                        "lines": [{ "product_id": CUP, "qty": 5, "unit_price_cents": 200 }] }),
            ),
            post(
                "sell an order",
                b,
                "/sales".into(),
                json!({ "customer_id": 1, "paid_cents": 2_000, "order_id": ids.order,
                        "salesperson_id": 2, "lines": [{ "product_id": PEN, "qty": 2 }] }),
            ),
            post(
                "replace a purchase",
                b,
                "/purchases".into(),
                purchase(Some(ids.purchase), None),
            ),
            post(
                "void a purchase",
                b,
                format!("/purchases/{}/void", ids.purchase),
                reason.clone(),
            ),
            post(
                "void a purchase with a debt",
                b,
                format!("/purchases/{}/void", ids.debt_purchase),
                reason.clone(),
            ),
            post(
                "pay a supplier",
                b,
                format!("/purchases/{}/payments", ids.debt_purchase),
                json!({ "amount_cents": 1_918 }),
            ),
            post(
                "void a supplier payment",
                b,
                format!("/supplier-payments/{}/void", ids.supplier_payment),
                reason.clone(),
            ),
            post(
                "return goods of a purchase",
                b,
                "/purchase-returns".into(),
                json!({ "purchase_id": ids.purchase,
                        "lines": [{ "purchase_line_id": ids.purchase_line, "qty": 2 }] }),
            ),
            post(
                "return goods to a supplier",
                b,
                "/purchase-returns".into(),
                json!({ "supplier_id": 1, "received_cents": 200, "lines": [
                    { "product_id": PEN, "qty": 1, "unit_price_cents": 400 }] }),
            ),
            post(
                "take money from a supplier",
                b,
                format!("/purchase-returns/{}/receive", ids.open_return),
                json!({ "amount_cents": 220 }),
            ),
            post(
                "void money from a supplier",
                b,
                format!("/supplier-refunds/{}/void", ids.supplier_refund),
                reason.clone(),
            ),
            post(
                "void a return to a supplier",
                b,
                format!("/purchase-returns/{}/void", ids.purchase_return),
                reason.clone(),
            ),
            post(
                "send goods",
                a,
                "/transfers".into(),
                json!({ "to_shop_id": 2, "lines": [{ "product_id": PEN, "qty": 8 }] }),
            ),
            post(
                "count a transfer",
                a,
                format!("/transfers/{}/count", ids.sent),
                json!({ "lines": [{ "product_id": PEN, "qty": 2 }, { "product_id": CUP, "qty": 1 }] }),
            ),
            post(
                "correct a transfer",
                b,
                format!("/transfers/{}/correct", ids.sent),
                json!({ "lines": [{ "product_id": PEN, "qty": 1 }] }),
            ),
            post(
                "correct a counted transfer",
                b,
                format!("/transfers/{}/correct", ids.different),
                json!({ "lines": [{ "product_id": CUP, "qty": 2 }] }),
            ),
            post(
                "settle a transfer",
                b,
                format!("/transfers/{}/settle", ids.different),
                json!({ "reason": "looked for", "lines": [
                    { "product_id": PEN, "qty": 1, "outcome": "back_to_sender" },
                    { "product_id": CUP, "qty": 1, "outcome": "also_sent" }] }),
            ),
            post(
                "find broken goods good",
                a,
                format!("/broken/{}/check", ids.broken_line),
                json!({ "qty": 1, "outcome": "good" }),
            ),
            post(
                "count stock",
                b,
                "/stock-adjustments".into(),
                json!({ "shop_id": 1, "product_id": PEN, "reason": "count", "qty_change": -7 }),
            ),
            post(
                "count many goods",
                b,
                "/stock-adjustments".into(),
                json!({ "shop_id": 1, "reason": "count", "lines": [
                    { "product_id": CUP, "qty_change": 3, "unit_cost_cents": 200 },
                    { "product_id": PEN, "qty_change": -2 }] }),
            ),
            post(
                "say that goods reached the gate",
                b,
                format!("/sales/{}/steps", ids.credit_sale),
                json!({ "step": "at_gate" }),
            ),
            post(
                "take back that goods reached the buyer",
                b,
                format!("/sale-steps/{}/take-back", ids.step),
                Value::Null,
            ),
            post(
                "spend",
                b,
                "/expenses".into(),
                json!({ "category": "Tea", "amount_cents": 40 }),
            ),
            post(
                "send an expense with an uncertain clock",
                PHONE,
                "/expenses".into(),
                delayed_expense(2, self.made),
            ),
            post(
                "approve a waiting expense",
                b,
                format!("/late-entries/{}/answer", ids.waiting_expense),
                json!({"version":1,"allow":true,"count_id":null}),
            ),
            post(
                "void an expense",
                b,
                format!("/expenses/{}/void", ids.expense),
                reason.clone(),
            ),
            post(
                "move cash",
                b,
                "/cash-moves".into(),
                json!({ "direction": "out", "amount_cents": 30, "other_shop_id": 1 }),
            ),
            post(
                "void moved cash",
                b,
                format!("/cash-moves/{}/void", ids.cash_move),
                reason,
            ),
            post(
                "count the drawer",
                CLERK,
                "/cash-counts".into(),
                json!({ "counted_cents": ids.expected }),
            ),
            post(
                "accept a count",
                b,
                "/cash-counts/accept".into(),
                json!({ "shop_id": 2, "date": self.today(), "reason": "fine",
                        "count_id": ids.count, "expected_cents": ids.expected }),
            ),
            Ask {
                name: "link a box",
                who: a,
                method: "PUT",
                path: format!("/products/{CUP_BOX}/link"),
                body: json!({ "base_product_id": CUP, "units": 6 }),
            },
            Ask {
                name: "unlink a box",
                who: a,
                method: "PUT",
                path: format!("/products/{PEN_BOX}/link"),
                body: Value::Null,
            },
            Ask {
                name: "change a price",
                who: a,
                method: "PUT",
                path: format!("/products/{PEN}/prices"),
                body: json!({ "1": 1_100 }),
            },
            Ask {
                name: "take rights away",
                who: a,
                method: "PUT",
                path: "/staff".into(),
                body: self.clerk_without_rights(),
            },
            post(
                "come to work",
                b,
                "/attendance/scan".into(),
                json!({ "action": "come", "person_id": 2 }),
            ),
            post(
                "say who was absent",
                b,
                "/attendance/absences".into(),
                json!({ "absences": [{ "person_id": 2, "dates": [self.today()] }] }),
            ),
            post(
                "let someone leave",
                b,
                format!("/attendance/{}/answer", ids.asked),
                json!({ "allow": true, "note": "ill" }),
            ),
            post(
                "send a badge scanned while the server was away",
                b,
                "/attendance/late".into(),
                late_scan(),
            ),
            post(
                "agree to a badge scanned while the server was away",
                b,
                format!("/attendance/late/{}/answer", ids.late),
                json!({ "allow": true }),
            ),
            put(
                "use another card",
                "/people/2/badge".into(),
                json!({ "card": "a new card of person 2" }),
            ),
            Ask {
                name: "correct who was here",
                who: b,
                method: "PUT",
                path: "/attendance".into(),
                body: json!({ "person_id": 1, "date": self.today(), "shop_id": 2, "came_at": null,
                              "left_at": null, "reason": "mixed up" }),
            },
            post(
                "receive goods",
                b,
                "/arrivals".into(),
                json!({ "supplier_name": "Someone new" }),
            ),
            Ask {
                name: "say which purchase came",
                who: b,
                method: "PUT",
                path: format!("/arrivals/{}/purchase", ids.other_arrival),
                body: json!({ "purchase_id": ids.debt_purchase }),
            },
            post(
                "deliver owed goods",
                b,
                format!("/owed-goods/{}/deliver", ids.owed),
                json!({ "photo": null }),
            ),
            post(
                "add a bank statement",
                b,
                "/bank-statements".into(),
                json!({ "account_id": 1, "from_at": self.made - 99, "to_at": self.made, "lines": [
                    { "at": self.made - 50, "amount_cents": 700, "sender": "T", "reference": "" }] }),
            ),
            post(
                "undo a bank statement",
                b,
                format!("/bank-statements/{}/undo", ids.statement),
                json!({ "reason": "wrong account" }),
            ),
            post(
                "look for bank matches again",
                b,
                "/bank-matches/find".into(),
                Value::Null,
            ),
            post(
                "match by hand",
                b,
                "/bank-matches".into(),
                json!({ "receipt_ids": [], "line_ids": ids.free_lines, "reason": "a gift" }),
            ),
            post(
                "undo a match",
                b,
                format!("/bank-matches/{}/undo", ids.found),
                json!({ "reason": "another one" }),
            ),
            post(
                "begin an order",
                b,
                format!("/orders/{}/start", ids.order),
                json!({ "status": "ordered", "person_id": 1 }),
            ),
            post(
                "send an order back",
                b,
                format!("/orders/{}/back", ids.packed),
                json!({ "status": "packed", "reason": "missing" }),
            ),
            post(
                "bring an order",
                b,
                "/deliveries".into(),
                json!({ "order_ids": [ids.packed], "person_id": 1 }),
            ),
            post(
                "cancel an order",
                b,
                format!("/orders/{}/cancel", ids.packed),
                json!({ "reason": "not wanted" }),
            ),
            post(
                "count a shelf again",
                b,
                "/stock-checks".into(),
                json!({ "lines": [{ "product_id": PEN, "qty": 2 }, { "product_id": CUP, "qty": 9 }] }),
            ),
            post(
                "correct a counted shelf",
                b,
                format!("/stock-check-lines/{}/correct", ids.counted_line),
                json!({ "came_since_qty": 0, "went_since_qty": 0, "note": "gone",
                        "unit_cost_cents": 300 }),
            ),
            post(
                "accept a counted shelf",
                b,
                format!("/stock-check-lines/{}/accept", ids.counted_line),
                json!({ "note": "entered twice" }),
            ),
            post(
                "finish gathering",
                b,
                format!("/orders/{}/finish", ids.begun),
                json!({ "status": "ordered", "person_id": 1 }),
            ),
            post(
                "hand over an order",
                b,
                format!("/orders/{}/collected", ids.packed),
                Value::Null,
            ),
            post(
                "deliver an order",
                b,
                format!("/deliveries/{}/deliver", ids.delivery),
                json!({ "photos": [] }),
            ),
            post(
                "cancel a delivery",
                b,
                format!("/deliveries/{}/cancel", ids.delivery),
                json!({ "reason": "no car" }),
            ),
            post(
                "cancel owed goods",
                b,
                format!("/owed-goods/{}/cancel", ids.owed),
                json!({ "reason": "not wanted" }),
            ),
            post(
                "cancel an arrival",
                b,
                format!("/arrivals/{}/cancel", ids.other_arrival),
                json!({ "reason": "wrong shop" }),
            ),
            Ask {
                name: "throw a parked sale away",
                who: b,
                method: "DELETE",
                path: format!("/parked/{}", ids.parked),
                body: Value::Null,
            },
            put(
                "change a parked sale",
                format!("/parked/{}", ids.parked),
                json!({ "body": { "note": "more" }, "version": self.version("parked", ids.parked) }),
            ),
            put(
                "take goods off sale",
                format!("/products/{CUP}"),
                json!({ "code": "CUP", "barcode": null, "name": "Cup", "brand": null,
                        "group": null, "subgroup": null, "sale_unit": "pcs",
                        "purchase_unit": "pcs", "units_per_purchase_unit": 1,
                        "photo_url": null, "active": false,
                        "version": self.version("products", CUP) }),
            ),
            put(
                "change a customer",
                "/parties/customers/1".into(),
                json!({ "name": "Someone", "phone": "0912345678", "address": "Here",
                        "version": self.version("customers", 1) }),
            ),
            put(
                "change a shop",
                "/shops/2".into(),
                json!({ "code": "B", "name": "Shop B", "history_days": 4,
                        "default_price_level": 2, "scan_asks_qty": true,
                        "sell_without_stock": false, "takes_all_payments": true,
                        "uses_customer_prices": false, "version": self.version("shops", 2) }),
            ),
            put(
                "change what the vouchers of a shop say",
                "/shops/2/slip".into(),
                json!({ "name": "Shop B", "address": "1 Example Road\nExample Town",
                        "phones": "09 000 000 000", "footer": "Thank you",
                        "version": self.version("shops", 2) }),
            ),
            put(
                "change an order",
                format!("/orders/{}", ids.order),
                json!({ "destination": null, "note": "", "photo": null, "urgent": true,
                        "sale_ids": [ids.paid_sale], "version": self.version("orders", ids.order) }),
            ),
            post(
                "forget the rest of an order",
                b,
                format!("/orders/{}/settled", ids.begun),
                json!({ "settled": true }),
            ),
            post(
                "enter a new book",
                a,
                "/new-books".into(),
                json!({ "shop_id": 2, "name": "Grade 6", "price_cents": 500, "photos": [WAITING_PHOTO] }),
            ),
            put(
                "change a new book",
                format!("/new-books/{}", ids.new_book),
                json!({ "name": "Grade 5", "about": "Maths", "message": "Dear {name}", "price_cents": 700,
                        "expected_on": "2030-01-01", "product_id": CUP,
                        "version": self.version("new_books", ids.new_book) }),
            ),
            post(
                "ask a group about a new book",
                b,
                format!("/new-books/{}/customers", ids.other_book),
                json!({ "group_ids": [ids.group] }),
            ),
            post(
                "ask somebody less about a new book",
                b,
                format!("/new-books/{}/customers/remove", ids.new_book),
                json!({ "customer_ids": [2] }),
            ),
            post(
                "tell of a new book",
                b,
                format!("/new-books/{}/told", ids.new_book),
                json!({ "customer_ids": [1], "told": true }),
            ),
            post(
                "want a new book",
                b,
                format!("/new-books/{}/customers/2/answer", ids.new_book),
                json!({ "answer": "order", "qty": 3, "note": "blue", "seen_answers": 0 }),
            ),
            post(
                "want more of a new book",
                b,
                format!("/new-books/{}/customers/1/answer", ids.new_book),
                json!({ "answer": "order", "qty": 5, "note": "", "seen_answers": 1 }),
            ),
            post(
                "make orders of a new book",
                b,
                format!("/new-books/{}/orders", ids.new_book),
                json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 2 }] }),
            ),
            post(
                "end a new book",
                b,
                format!("/new-books/{}/close", ids.new_book),
                json!({ "closed": true, "seen_waiting": 1 }),
            ),
            put(
                "sort goods into a group",
                format!("/products/{CUP}"),
                json!({ "code": "CUP", "barcode": null, "name": "Cup", "brand": null,
                        "group": "7 - maps", "subgroup": "small", "sale_unit": "pcs",
                        "purchase_unit": "pcs", "units_per_purchase_unit": 1, "active": true,
                        "photo_url": null, "version": self.version("products", CUP) }),
            ),
            post(
                "add a product group",
                b,
                "/product-groups".into(),
                json!({ "name": "Rulers" }),
            ),
            put(
                "rename a product group",
                format!("/product-groups/{}", ids.product_group),
                json!({ "code": "8", "name": "Old maps", "remark": "",
                        "version": self.version("product_groups", ids.product_group) }),
            ),
            Ask {
                name: "delete a product group",
                who: b,
                method: "DELETE",
                path: format!("/product-groups/{}?version=1", ids.empty_product_group),
                body: Value::Null,
            },
            post(
                "add a subgroup",
                b,
                "/product-subgroups".into(),
                json!({ "group_id": ids.empty_product_group, "name": "Round" }),
            ),
            put(
                "rename a subgroup",
                format!("/product-subgroups/{}", ids.product_subgroup),
                json!({ "name": "Tiny",
                        "version": self.version("product_subgroups", ids.product_subgroup) }),
            ),
            Ask {
                name: "delete a subgroup",
                who: b,
                method: "DELETE",
                path: format!("/product-subgroups/{}?version=1", ids.product_subgroup),
                body: Value::Null,
            },
            post(
                "add a customer group",
                b,
                "/customer-groups".into(),
                json!({ "name": "Novels" }),
            ),
            put(
                "change a customer group",
                format!("/customer-groups/{}", ids.group),
                json!({ "name": "Novels", "active": true,
                        "version": self.version("customer_groups", ids.group) }),
            ),
            post(
                "change who is in a customer group",
                b,
                format!("/customer-groups/{}/members", ids.group),
                json!({ "add": [2], "remove": [1] }),
            ),
            put(
                "change owed goods",
                format!("/owed-goods/{}", ids.owed),
                json!({ "note": "Two chairs", "photo": null, "receipt_back": true,
                        "version": self.version("owed_goods", ids.owed) }),
            ),
            post(
                "an expense with a photo",
                b,
                "/expenses".into(),
                json!({ "category": "Rent", "amount_cents": 60, "photos": [WAITING_PHOTO] }),
            ),
            post(
                "goods at the door on the same photo",
                b,
                "/arrivals".into(),
                json!({ "supplier_id": 1, "photos": [WAITING_PHOTO] }),
            ),
            post(
                "goods from another shop",
                b,
                "/arrivals".into(),
                json!({ "between_shops": true, "badge": "the card of person 2" }),
            ),
            post(
                "owe goods to somebody new",
                b,
                "/owed-goods".into(),
                json!({ "customer_name": "New buyer", "note": "Lamp" }),
            ),
            Ask {
                name: "take the first photo off a product",
                who: b,
                method: "DELETE",
                path: format!("/photos/72?for=product&of={PEN}"),
                body: Value::Null,
            },
            put(
                "let another photo stand for a product",
                format!("/products/{PEN}/photos/73/first"),
                Value::Null,
            ),
            put(
                "change a person",
                "/people/2".into(),
                json!({ "name": "At home", "shop_id": 1, "joined": "2020-01-01",
                        "monthly_pay_cents": 200, "active": true,
                        "version": self.version("people", 2) }),
            ),
        ]
    }

    /// What a window that was opened now would send with a change.
    fn version(&self, table: &str, id: i64) -> i64 {
        seen::version(&self.db, table, id).unwrap()
    }

    /// Reports that would show a voucher that is only half there.
    pub fn looks(&self) -> Vec<Ask> {
        let look = |name, path: String| Ask {
            name,
            who: OWNER_IN[1],
            method: "GET",
            path,
            body: Value::Null,
        };
        vec![
            look("see profit", "/reports/profit".into()),
            look("see the drawer", "/cash-day".into()),
            look("see stock", format!("/products/{PEN}/stock")),
        ]
    }

    fn today(&self) -> String {
        self.db
            .query("SELECT MAX(business_date)::TEXT FROM sales", |row| {
                row.get(0)
            })
            .remove(0)
    }

    fn clerk_without_rights(&self) -> Value {
        let mut body = json!({ "user_id": 2, "shop_ids": [2], "active": true });
        for name in rights(&self.db) {
            body[name] = json!(false);
        }
        body
    }

    /// A copy of these shops, with a server of its own behind a gate.
    pub fn copy(&self) -> Copy {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!("{}_c{}", self.db.name, NEXT.fetch_add(1, Ordering::Relaxed));
        let mut server = apart(|| super::connect(&super::server()));
        let made = format!(
            "CREATE DATABASE {name} TEMPLATE {} STRATEGY FILE_COPY",
            self.db.name
        );
        apart(|| server.batch_execute(&made)).unwrap();
        let direct = super::address_of(&name);
        let gate = Gate::before(&direct);
        let state = App::open(&gate.address(&direct)).unwrap();
        Copy {
            name,
            address: direct,
            app: Some(router(state.clone())),
            state: Some(state),
            gate,
            tokens: self.tokens.clone(),
            server: Some(server),
        }
    }

    /// `copy` needs that nobody is connected to the original.
    pub fn close(&self) {
        self.db.disconnect();
    }
}

/// The names of all rights.
/// Of somebody who came a minute ago.
fn late_scan() -> Value {
    json!({ "action": "come", "badge": "the card of person 2", "at": seconds() - 60,
            "clock_sure": true })
}

pub fn rights(db: &Database) -> Vec<String> {
    db.query(
        "SELECT column_name::TEXT FROM information_schema.columns
         WHERE table_name = 'users' AND column_name LIKE 'can\\_%' ORDER BY ordinal_position",
        |row| row.get(0),
    )
}

pub struct Copy {
    name: String,
    pub address: String,
    app: Option<Router>,
    state: Option<App>,
    pub gate: Arc<Gate>,
    tokens: Vec<String>,
    server: Option<Client>,
}

impl Copy {
    /// The server stops and another one begins, with the same gate before the database.
    pub fn restart(&mut self) {
        self.app = None;
        self.state = None;
        let state = App::open(&self.gate.address(&self.address)).unwrap();
        self.app = Some(router(state.clone()));
        self.state = Some(state);
    }

    /// The same `key` means the same voucher sent again.
    pub fn send(&self, key: &str, ask: &Ask) -> impl Future<Output = Answer> + Send + use<> {
        let app = self.app.clone().unwrap();
        let (token, key, ask) = (self.tokens[ask.who].clone(), key.to_owned(), ask.clone());
        async move { send(&app, &token, &key, &ask).await }
    }

    /// A file of `OLD_FILES` for shop B, as the command brings it in. Today's old vouchers of the shop
    /// are replaced by three with this name, and three records are added. It is no request, so
    /// `World::changes` has none.
    pub fn import_old(
        &self,
        kind: &'static str,
        name: &str,
    ) -> impl Future<Output = Result<usize, String>> + Send + use<> {
        let state = self.state.clone().unwrap();
        let day = &self.query(
            "SELECT (now() AT TIME ZONE 'Asia/Yangon')::DATE::TEXT",
            |row| row.get::<_, String>(0),
        )[0];
        let mut text = match kind {
            "old-records" => "kind,id,shop,date,amount,title\n",
            _ => {
                "number,kind,date,time,customer,phone,discount,other,total,paid,\
                 code,name,qty,price,amount,cost\n"
            }
        }
        .to_owned();
        let first = match kind {
            "old-purchases" => "purchase",
            _ => "sale",
        };
        for number in 1..=3 {
            for code in ["PEN", "GONE"] {
                let row = match kind {
                    "old-records" => format!("transfer,{name}{number}{code},B,{day},,To A"),
                    _ => format!(
                        "{name}{number},{first},{day},,Someone,0912345678,,,200,100,\
                         {code},Thing,1,100,100,60"
                    ),
                };
                writeln!(text, "{row}").unwrap();
            }
        }
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        async move {
            let shop = (kind != "old-records").then_some("B");
            ops::import(&state, kind, shop, file.path()).await
        }
    }

    /// True once some voucher here waits for another one.
    pub fn someone_waits(&mut self) -> bool {
        let sql = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                  WHERE datname = $1 AND wait_event_type = 'Lock')";
        let name = self.name.clone();
        let server = self.server.as_mut().unwrap();
        apart(|| server.query_one(sql, &[&name]).unwrap().get(0))
    }

    /// Everything in the database, except numbers that depend on the order in which things
    /// were tried, and times.
    pub fn content(&self) -> String {
        let address = self.address.clone();
        apart(move || content(&mut super::connect(&address)))
    }

    pub fn query<T: Send>(&self, sql: &str, read: impl Fn(&postgres::Row) -> T + Send) -> Vec<T> {
        let rows = |mut client: Client| client.query(sql, &[]).unwrap().iter().map(read).collect();
        let address = self.address.clone();
        apart(move || rows(super::connect(&address)))
    }
}

/// Copies that are being dropped.
static LEAVING: Mutex<VecDeque<JoinHandle<()>>> = Mutex::new(VecDeque::new());

impl Drop for World {
    fn drop(&mut self) {
        for one in LEAVING.lock().unwrap().drain(..) {
            let _ = one.join();
        }
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        self.app = None;
        self.state = None;
        self.gate.close();
        let sql = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
        let server = self.server.take();
        // Dropping takes longer than most of what is tried, so nobody waits for it. On another
        // thread to the end, because a client cannot stop inside an async test.
        let dropped = thread::spawn(move || {
            server.map(|mut server| server.batch_execute(&sql));
        });
        let mut leaving = LEAVING.lock().unwrap();
        leaving.push_back(dropped);
        let late = match leaving.len() > 60 {
            true => leaving.pop_front(),
            false => None,
        };
        drop(leaving);
        late.map(|late| late.join());
    }
}

/// Columns that name another row by its internal number. What they mean stays visible: who,
/// where and which product.
const KEPT: &[&str] = &[
    "shop_id",
    "from_shop_id",
    "to_shop_id",
    "product_id",
    "stock_product_id",
    "base_product_id",
    "customer_id",
    "supplier_id",
    "user_id",
    "method_id",
    "refund_method_id",
    "freight_method_id",
];
/// Only whether it happened.
const TIMES: &[&str] = &[
    "at",
    "added_at",
    "removed_at",
    "came_at",
    "left_at",
    "asked_at",
    "delivered_at",
    "marked_at",
    "told_at",
    "taken_back_at",
    "undone_at",
    "voided_at",
    "recorded_at",
    "seen_at",
    "started_at",
    "finished_at",
    "answered_at",
];
const LEFT_OUT: &[&str] = &[
    "id",
    "created_at",
    "accepted_at",
    "expires_at",
    "version",
    "last_move",
    "linked_after_move",
    // Holds internal numbers.
    "response",
];

/// Asks for every table. Working it out takes longer than most answers.
fn whole_book(client: &mut Client) -> String {
    let columns = client
        .query(
            "SELECT c.table_name::TEXT, c.column_name::TEXT FROM information_schema.columns c
             JOIN information_schema.tables t USING (table_schema, table_name)
             WHERE t.table_schema = 'public' AND t.table_type = 'BASE TABLE'
               AND t.table_name NOT IN ('sessions', 'schema_version')
             ORDER BY 1, c.ordinal_position",
            &[],
        )
        .unwrap();
    let mut tables: Vec<(String, Vec<String>)> = Vec::new();
    for row in &columns {
        let (table, column): (String, String) = (row.get(0), row.get(1));
        if tables.last().is_none_or(|(last, _)| *last != table) {
            tables.push((table.clone(), Vec::new()));
        }
        let internal = column.ends_with("_id") && !KEPT.contains(&column.as_str());
        if !internal && !LEFT_OUT.contains(&column.as_str()) {
            let shown = match column.as_str() {
                time if TIMES.contains(&time) => format!("{time} IS NULL"),
                // A cut after nextval burns a number even when the save rolls
                // back. Compare the initial marks exactly and, for a later
                // link, which shops have moved the goods since that link.
                "count_from" => "ROW(LEAST(count_from, 1), ARRAY(
                    SELECT s.shop_id FROM stock s
                    WHERE s.product_id = COALESCE(products.base_product_id, products.id)
                      AND s.last_move > products.count_from ORDER BY s.shop_id))"
                    .to_owned(),
                // Who it is, because a try that broke off uses up a number of a new customer.
                "customer_id" => format!(
                    "(SELECT ROW(c.name, c.phone)::TEXT FROM customers c
                      WHERE c.id = {table}.customer_id)"
                ),
                _ => column,
            };
            tables.last_mut().unwrap().1.push(shown);
        }
    }
    let parts: Vec<String> = tables
        .iter()
        .map(|(table, columns)| {
            format!(
                "SELECT '{table}' AS t, ROW({})::TEXT AS r FROM {table}",
                columns.join(", ")
            )
        })
        .collect();
    format!(
        "SELECT t, r FROM ({}) x ORDER BY t, r",
        parts.join(" UNION ALL ")
    )
}

fn content(client: &mut Client) -> String {
    static SQL: OnceLock<String> = OnceLock::new();
    let sql = SQL.get_or_init(|| whole_book(client));
    let mut text = String::new();
    for row in client.query(sql, &[]).unwrap() {
        writeln!(
            text,
            "{} {}",
            row.get::<_, String>(0),
            row.get::<_, String>(1)
        )
        .unwrap();
    }
    text
}

/// The lines that only one of two contents has.
pub fn difference(one: &str, other: &str) -> String {
    let mut text = String::new();
    for (mark, from, without) in [('-', one, other), ('+', other, one)] {
        let mut rest: Vec<&str> = without.lines().collect();
        for line in from.lines() {
            match rest.iter().position(|other| *other == line) {
                Some(found) => drop(rest.swap_remove(found)),
                None => writeln!(text, "{mark} {line}").unwrap(),
            }
        }
    }
    text
}

// ------------------------------------------------------------------ the gate

/// What happens to the first voucher that comes by after `Gate::set`. Steps count from 0.
/// Preparing a statement changes nothing and is not a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Pass,
    /// Waits before this step until `Gate::release`.
    StopBefore(u64),
    /// The connection breaks, and the database never hears of this step.
    CutBefore(u64),
    /// The database does this step, and the connection breaks before the server hears of it.
    CutAfter(u64),
}

struct State {
    plan: Plan,
    /// The connection of the voucher that the plan is for.
    chosen: Option<u64>,
    steps: u64,
    /// The plan's step was reached.
    reached: bool,
    released: bool,
    closed: bool,
    streams: Vec<TcpStream>,
}

pub struct Gate {
    port: u16,
    target: String,
    state: Mutex<State>,
    changed: Condvar,
    connections: AtomicU64,
}

enum Order {
    Send,
    Cut,
    SendAndCut,
}

impl Gate {
    fn before(direct: &str) -> Arc<Self> {
        let host = direct.split('@').nth(1).unwrap().split('/').next().unwrap();
        let target = match host.contains(':') {
            true => host.to_owned(),
            false => format!("{host}:5432"),
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Arc::new(Self {
            port: listener.local_addr().unwrap().port(),
            target,
            state: Mutex::new(State {
                plan: Plan::Pass,
                chosen: None,
                steps: 0,
                reached: false,
                released: false,
                closed: false,
                streams: Vec::new(),
            }),
            changed: Condvar::new(),
            connections: AtomicU64::new(0),
        });
        let accepting = gate.clone();
        thread::spawn(move || {
            for client in listener.incoming() {
                if accepting.state.lock().unwrap().closed {
                    return;
                }
                let (Ok(client), gate) = (client, accepting.clone()) else {
                    return;
                };
                thread::spawn(move || drop(gate.carry(client)));
            }
        });
        gate
    }

    fn address(&self, direct: &str) -> String {
        let (user, rest) = direct.split_once('@').unwrap();
        let path = rest.split_once('/').unwrap().1;
        format!("{user}@127.0.0.1:{}/{path}", self.port)
    }

    pub fn set(&self, plan: Plan) {
        let mut state = self.state.lock().unwrap();
        state.plan = plan;
        state.chosen = None;
        state.steps = 0;
        state.reached = false;
        state.released = false;
    }

    pub fn release(&self) {
        self.state.lock().unwrap().released = true;
        self.changed.notify_all();
    }

    pub fn was_reached(&self) -> bool {
        self.state.lock().unwrap().reached
    }

    /// How many steps the voucher took, if the plan was to stop it before one it never reached.
    pub fn steps(&self) -> u64 {
        self.state.lock().unwrap().steps
    }

    fn close(&self) {
        {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            state.released = true;
            for stream in state.streams.drain(..) {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        self.changed.notify_all();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }

    /// Carries one connection, both ways, until either side ends it.
    fn carry(self: Arc<Self>, mut client: TcpStream) -> io::Result<()> {
        let number = self.connections.fetch_add(1, Ordering::Relaxed);
        let mut length = [0; 4];
        client.read_exact(&mut length)?;
        let mut hello = vec![0; u32::from_be_bytes(length) as usize - 4];
        client.read_exact(&mut hello)?;
        // The connections that save vouchers do not wait for the disk when they commit.
        let writes = String::from_utf8_lossy(&hello).contains("synchronous_commit=off");
        let mut database = TcpStream::connect(&self.target)?;
        client.set_nodelay(true)?;
        database.set_nodelay(true)?;
        {
            let mut state = self.state.lock().unwrap();
            state.streams.push(client.try_clone()?);
            state.streams.push(database.try_clone()?);
        }
        database.write_all(&[&length[..], &hello].concat())?;

        let line = Arc::new(Line::default());
        let back = {
            let (from, to, line) = (database.try_clone()?, client.try_clone()?, line.clone());
            thread::spawn(move || drop(bring_back(from, to, &line)))
        };
        let done = self.send_on(number, writes, &mut client, &mut database, &line);
        let _ = client.shutdown(Shutdown::Both);
        let _ = database.shutdown(Shutdown::Both);
        line.end();
        let _ = back.join();
        done
    }

    /// Groups what the server says into steps that the database answers one by one.
    fn send_on(
        &self,
        number: u64,
        writes: bool,
        client: &mut TcpStream,
        database: &mut TcpStream,
        line: &Line,
    ) -> io::Result<()> {
        let mut from = io::BufReader::new(client);
        let (mut step, mut prepares) = (Vec::new(), false);
        loop {
            let kind = message(&mut from, &mut step)?;
            prepares |= kind == b'P';
            if !matches!(kind, b'S' | b'Q' | b'X') {
                continue;
            }
            let order = match writes && !prepares && kind != b'X' {
                true => self.ask(number, line),
                false => Order::Send,
            };
            match order {
                Order::Send => {
                    line.sent();
                    database.write_all(&step)?;
                }
                Order::Cut => return Ok(()),
                Order::SendAndCut => {
                    line.sent_and_hide();
                    database.write_all(&step)?;
                    line.wait_for_all();
                    return Ok(());
                }
            }
            step.clear();
            prepares = false;
        }
    }

    fn ask(&self, number: u64, line: &Line) -> Order {
        let mut state = self.state.lock().unwrap();
        if state.plan == Plan::Pass || state.released {
            return Order::Send;
        }
        if *state.chosen.get_or_insert(number) != number {
            return Order::Send;
        }
        let step = state.steps;
        state.steps += 1;
        match state.plan {
            Plan::StopBefore(at) if at == step => {
                drop(state);
                // Everything before it has taken effect.
                line.wait_for_all();
                state = self.state.lock().unwrap();
                state.reached = true;
                while !state.released {
                    state = self.changed.wait(state).unwrap();
                }
                Order::Send
            }
            Plan::CutBefore(at) if at == step => {
                state.reached = true;
                state.released = true;
                Order::Cut
            }
            Plan::CutAfter(at) if at == step => {
                state.reached = true;
                state.released = true;
                Order::SendAndCut
            }
            _ => Order::Send,
        }
    }
}

/// How many steps the database still has to answer.
#[derive(Default)]
struct Line {
    open: Mutex<(u64, Option<u64>, bool)>,
    answered: Condvar,
}

impl Line {
    fn sent(&self) {
        self.open.lock().unwrap().0 += 1;
    }

    /// The answer to this step and later ones stays here.
    fn sent_and_hide(&self) {
        let mut open = self.open.lock().unwrap();
        open.1 = Some(open.0);
        open.0 += 1;
    }

    /// Whether the answer that comes now may be passed on.
    fn shows(&self) -> bool {
        self.open.lock().unwrap().1 != Some(0)
    }

    fn one_answered(&self) {
        let mut open = self.open.lock().unwrap();
        open.0 = open.0.saturating_sub(1);
        open.1 = open.1.map(|before| before.saturating_sub(1));
        self.answered.notify_all();
    }

    fn end(&self) {
        self.open.lock().unwrap().2 = true;
        self.answered.notify_all();
    }

    fn wait_for_all(&self) {
        let mut open = self.open.lock().unwrap();
        while open.0 > 0 && !open.2 {
            open = self.answered.wait(open).unwrap();
        }
    }
}

fn bring_back(from: TcpStream, mut to: TcpStream, line: &Line) -> io::Result<()> {
    let mut from = io::BufReader::new(from);
    let (mut waiting, mut greeted) = (Vec::new(), false);
    let result = loop {
        let kind = match message(&mut from, &mut waiting) {
            Ok(kind) => kind,
            Err(error) => break Err(error),
        };
        if line.shows() {
            // Whole answers travel at once, unless they are long.
            if (kind == b'Z' || waiting.len() > 8_192 || !greeted)
                && to.write_all(&waiting).is_err()
            {
                break Ok(());
            }
            if kind == b'Z' || waiting.len() > 8_192 || !greeted {
                waiting.clear();
            }
        } else {
            waiting.clear();
        }
        if kind == b'Z' {
            // The first one only says that the connection is ready.
            if greeted {
                line.one_answered();
            }
            greeted = true;
        }
    };
    line.end();
    let _ = to.shutdown(Shutdown::Both);
    result
}

/// Adds one message to `into` and returns its kind.
fn message(from: &mut impl Read, into: &mut Vec<u8>) -> io::Result<u8> {
    let mut head = [0; 5];
    from.read_exact(&mut head)?;
    let length = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize - 4;
    into.extend_from_slice(&head);
    let start = into.len();
    into.resize(start + length, 0);
    from.read_exact(&mut into[start..])?;
    Ok(head[0])
}

/// Waits until `done` says so, and complains when that never happens.
pub async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < STUCK, "stuck: {what}");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// All of them, or with `OVERLAP_PART=2/5` every fifth one from the second on, to spread them
/// over machines. `name` is that of the variable.
pub fn share<T>(all: Vec<T>, name: &str) -> Vec<T> {
    let Ok(part) = std::env::var(name) else {
        return all;
    };
    let (this, parts) = part.split_once('/').unwrap();
    let (this, parts): (usize, usize) = (this.parse().unwrap(), parts.parse().unwrap());
    assert!((1..=parts).contains(&this), "{name}={part}");
    all.into_iter().skip(this - 1).step_by(parts).collect()
}

/// How many copies of the shops are tried side by side. Each one mostly waits, so that is
/// more than there are cores.
pub fn at_a_time() -> usize {
    3 * std::thread::available_parallelism().map_or(4, |cores| cores.get())
}
