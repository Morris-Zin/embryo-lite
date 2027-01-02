//! Goods sold below zero, then covered, then taken back.
//!
//! After a wrong purchase is voided, goods that come back return at their right cost
//! (`a_wrong_purchase_price_can_be_undone_after_some_goods_were_sold` in `tests/api.rs`).
//! Covering a below-zero sale also makes the real cost known. These tests ask that a later
//! return, or a sale correction, put the goods back at that real cost.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{Database, seen};
use embryo_lite::{App, admin, ops, router, upgrades};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_KEY: AtomicU64 = AtomicU64::new(0);

struct Shops {
    app: Router,
    db: Database,
    owner: String,
    known: i64,
    empty: i64,
}

impl Shops {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "owner-password")
            .await
            .unwrap();
        let mut shops = Self {
            app: router(state),
            db,
            owner: String::new(),
            known: 0,
            empty: 0,
        };
        shops.owner = shops.login(None).await;
        shops.known = shops
            .ok(
                "POST",
                "/shops",
                &shops.owner,
                json!({ "code": "A", "name": "Shop A" }),
            )
            .await["id"]
            .as_i64()
            .unwrap();
        shops.empty = shops
            .ok(
                "POST",
                "/shops",
                &shops.owner,
                json!({ "code": "H", "name": "Shop H" }),
            )
            .await["id"]
            .as_i64()
            .unwrap();
        shops
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        token: &str,
        key: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("idempotency-key", key)
            .body(if body.is_null() && method != "PUT" {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call(&self, method: &str, path: &str, token: &str, mut body: Value) -> Value {
        seen::look(&self.db, method, path, &mut body);
        let key = format!("cover-key-{}", NEXT_KEY.fetch_add(1, Ordering::Relaxed));
        let (status, value) = self.send(method, path, token, &key, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {value}");
        value
    }

    async fn ok(&self, method: &str, path: &str, token: &str, body: Value) -> Value {
        self.call(method, path, token, body).await
    }

    async fn login(&self, shop: Option<i64>) -> String {
        let body = json!({ "username": "owner", "password": "owner-password", "shop_id": shop });
        self.ok("POST", "/login", "", body).await["token"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn number(&self, query: &str) -> i64 {
        self.db
            .query(&format!("SELECT ({query})::BIGINT"), |row| row.get(0))[0]
    }

    async fn profit(&self, shop: i64) -> Value {
        let report = self
            .ok("GET", "/reports/profit", &self.owner, Value::Null)
            .await;
        report["shops"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["shop_id"] == shop)
            .unwrap()
            .clone()
    }

    fn stock_here(&self, product: i64, shop: i64) -> (i64, i64) {
        (
            self.number(&format!(
                "SELECT COALESCE((SELECT qty FROM stock WHERE shop_id = {shop} AND product_id = {product}), 0)"
            )),
            self.number(&format!(
                "SELECT COALESCE((SELECT value_cents FROM stock WHERE shop_id = {shop} AND product_id = {product}), 0)"
            )),
        )
    }
}

fn assert_adds_up(t: &Shops) {
    let problems = ops::check(&t.db.address).unwrap();
    assert_eq!(problems, Vec::<String>::new());
}

/// Shop A holds 3 at 250, so a sale in Shop H with none on hand is taken to cost 250 each.
/// Shop H then sells 2 at 800, and a purchase of 5 at 400 covers that sale.
async fn covered_sale(t: &Shops) -> (i64, i64, String) {
    let product = t
        .ok(
            "POST",
            "/products",
            &t.owner,
            json!({ "code": "PAD", "name": "Pad", "sale_unit": "pcs", "prices": { "1": 800 } }),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let supplier = t
        .ok(
            "POST",
            "/parties/suppliers",
            &t.owner,
            json!({ "name": "Someone", "phone": "09222222" }),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let known = t.login(Some(t.known)).await;
    t.ok(
        "POST",
        "/purchases",
        &known,
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": product, "qty": 3, "unit_price_cents": 250 }] }),
    )
    .await;
    let empty = t.login(Some(t.empty)).await;
    let sale = t
        .ok(
            "POST",
            "/sales",
            &empty,
            json!({ "lines": [{ "product_id": product, "qty": 2 }], "paid_cents": 1_600 }),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    assert_eq!(t.profit(t.empty).await["cost_of_goods_cents"], 500);
    t.ok(
        "POST",
        "/purchases",
        &empty,
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": product, "qty": 5, "unit_price_cents": 400 }] }),
    )
    .await;
    let after_cover = t.profit(t.empty).await;
    assert_eq!(after_cover["cost_corrections_cents"], -300);
    assert_eq!(after_cover["net_profit_cents"], 800);
    assert_eq!(t.stock_here(product, t.empty), (3, 1_200));
    assert_adds_up(t);
    (product, sale, empty)
}

#[tokio::test]
async fn goods_that_come_back_after_covering_return_at_their_real_cost() {
    let t = Shops::open().await;
    let (product, sale, staff) = covered_sale(&t).await;
    let line = t.number(&format!("SELECT id FROM sale_lines WHERE sale_id = {sale}"));

    // One of the two comes back. The remaining unit really cost 400, so profit is 400.
    t.ok(
        "POST",
        "/returns",
        &staff,
        json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 1 }] }),
    )
    .await;
    let after_one = t.profit(t.empty).await;
    assert_eq!(after_one["net_sales_cents"], 800);
    assert_eq!(
        t.number("SELECT cost_cents FROM sale_return_lines"),
        400,
        "returned goods should come back at the covering cost, not the provisional 250"
    );
    assert_eq!(after_one["net_profit_cents"], 400);
    assert_eq!(t.stock_here(product, t.empty), (4, 1_600));
    assert_adds_up(&t);

    // Both come back. Nothing was sold, so profit is 0 and the purchase value is still in stock.
    t.ok(
        "POST",
        "/returns",
        &staff,
        json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 1 }] }),
    )
    .await;
    let after_both = t.profit(t.empty).await;
    assert_eq!(after_both["net_sales_cents"], 0);
    assert_eq!(after_both["net_profit_cents"], 0);
    assert_eq!(t.stock_here(product, t.empty), (5, 2_000));
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_sale_correction_after_covering_returns_at_the_real_cost() {
    let t = Shops::open().await;
    let (product, sale, staff) = covered_sale(&t).await;
    let line = t.number(&format!("SELECT id FROM sale_lines WHERE sale_id = {sale}"));
    let asked = t
        .ok(
            "POST",
            "/corrections",
            &staff,
            json!({ "sale_id": sale, "reason": "changed_mind",
                "less": [{ "sale_line_id": line, "qty": 1 }] }),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let shown = t
        .ok("GET", &format!("/corrections/{asked}"), &staff, Value::Null)
        .await;
    t.ok(
        "POST",
        &format!("/corrections/{asked}/approve"),
        &staff,
        json!({ "seen_refund_cents": shown["now"]["refund_cents"] }),
    )
    .await;
    let after = t.profit(t.empty).await;
    assert_eq!(after["net_sales_cents"], 800);
    assert_eq!(after["net_profit_cents"], 400);
    assert_eq!(t.stock_here(product, t.empty), (4, 1_600));
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_return_before_covering_still_leaves_the_books_right() {
    let t = Shops::open().await;
    let product = t
        .ok(
            "POST",
            "/products",
            &t.owner,
            json!({ "code": "PAD", "name": "Pad", "sale_unit": "pcs", "prices": { "1": 800 } }),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let supplier = t
        .ok(
            "POST",
            "/parties/suppliers",
            &t.owner,
            json!({ "name": "Someone", "phone": "09222222" }),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let empty = t.login(Some(t.empty)).await;
    t.ok(
        "POST",
        "/purchases",
        &empty,
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": product, "qty": 1, "unit_price_cents": 250 }] }),
    )
    .await;
    let sale = t
        .ok(
            "POST",
            "/sales",
            &empty,
            json!({ "lines": [{ "product_id": product, "qty": 3 }], "paid_cents": 2_400 }),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let line = t.number(&format!("SELECT id FROM sale_lines WHERE sale_id = {sale}"));
    t.ok(
        "POST",
        "/returns",
        &empty,
        json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 1 }] }),
    )
    .await;
    t.ok(
        "POST",
        "/purchases",
        &empty,
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": product, "qty": 5, "unit_price_cents": 400 }] }),
    )
    .await;
    // Two units remain sold: one at 250 and one covered at 400. Sales 1,600, cost 650, profit 950.
    let after = t.profit(t.empty).await;
    assert_eq!(after["net_sales_cents"], 1_600);
    assert_eq!(after["cost_corrections_cents"], -150);
    assert_eq!(after["net_profit_cents"], 950);
    assert_eq!(t.stock_here(product, t.empty), (4, 1_600));
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_return_from_before_the_update_keeps_its_cost() {
    let t = Shops::open().await;
    let (product, sale, staff) = covered_sale(&t).await;
    let line = t.number(&format!("SELECT id FROM sale_lines WHERE sale_id = {sale}"));
    let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 1 }] });
    t.ok("POST", "/returns", &staff, back.clone()).await;
    // As the program before this change wrote it: at 250 instead of 400.
    t.db.query(
        "WITH line AS (UPDATE sale_return_lines SET cost_cents = 250 RETURNING return_id),
              head AS (UPDATE sale_returns SET cost_cents = 250),
              shelf AS (UPDATE stock SET value_cents = 1450, layers = '{3,1200,1,250}'
                        WHERE shop_id = (SELECT MAX(shop_id) FROM sale_returns)),
              day AS (UPDATE day_totals SET returned_cost_cents = 250
                      WHERE shop_id = (SELECT MAX(shop_id) FROM sale_returns))
         UPDATE stock_moves SET value_cents = 250 WHERE kind = 'return' RETURNING id",
        |row| row.get::<_, i64>(0),
    );
    let problems = ops::check(&t.db.address).unwrap();
    assert_eq!(
        problems,
        ["stock values do not follow from their history (1)"]
    );
    t.db.query(
        "UPDATE sale_return_lines SET old_rule = true RETURNING id",
        |row| row.get::<_, i64>(0),
    );
    assert_adds_up(&t);

    // The next one comes back at its real cost.
    t.ok("POST", "/returns", &staff, back).await;
    assert_eq!(
        t.number("SELECT cost_cents FROM sale_return_lines ORDER BY id DESC LIMIT 1"),
        400
    );
    assert_eq!(t.stock_here(product, t.empty), (5, 1_850));
    assert_adds_up(&t);
}

/// The old return also filled another sale's gap, at the cost it had in the books.
#[tokio::test]
async fn an_old_return_covers_another_sale_at_the_cost_it_kept() {
    let t = Shops::open().await;
    let product =
        json!({ "code": "PEN", "name": "Pen", "sale_unit": "pcs", "prices": { "1": 800 } });
    let product = t.ok("POST", "/products", &t.owner, product).await["id"].clone();
    let supplier = json!({ "name": "Someone", "phone": "09222222" });
    let supplier = t.ok("POST", "/parties/suppliers", &t.owner, supplier).await["id"].clone();
    let staff = t.login(Some(t.empty)).await;
    let buy = |price: i64| {
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": product, "qty": 1, "unit_price_cents": price }] })
    };
    let sale = json!({ "lines": [{ "product_id": product, "qty": 1 }], "paid_cents": 800 });
    t.ok("POST", "/purchases", &staff, buy(100)).await;
    t.ok("POST", "/sales", &staff, sale.clone()).await;
    let mut back = Vec::new();
    for _ in 0..2 {
        let sale = t.ok("POST", "/sales", &staff, sale.clone()).await["id"].clone();
        let line = t.number("SELECT MAX(id) FROM sale_lines");
        back.push(json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 1 }] }));
    }
    t.ok("POST", "/purchases", &staff, buy(200)).await;
    t.ok("POST", "/returns", &staff, back[0].clone()).await;
    // As the program before this change wrote it: at 100, so the other sale stays at 100 too.
    t.db.query(
        "WITH line AS (UPDATE sale_return_lines SET cost_cents = 100, old_rule = true),
              head AS (UPDATE sale_returns SET cost_cents = 100),
              day AS (UPDATE day_totals SET returned_cost_cents = 100,
                                            corrections_cents = corrections_cents + 100
                      WHERE shop_id = (SELECT MAX(shop_id) FROM sale_returns)),
              moved AS (DELETE FROM stock_moves WHERE kind = 'correction'
                        AND id > (SELECT id FROM stock_moves WHERE kind = 'return'))
         UPDATE stock_moves SET value_cents = 100 WHERE kind = 'return' RETURNING id",
        |row| row.get::<_, i64>(0),
    );
    assert_adds_up(&t);

    t.ok("POST", "/returns", &staff, back[1].clone()).await;
    assert_eq!(
        t.number("SELECT cost_cents FROM sale_return_lines ORDER BY id DESC LIMIT 1"),
        100
    );
    assert_adds_up(&t);
}

#[tokio::test]
async fn goods_that_come_back_after_a_link_keep_the_cost_known_then() {
    let t = Shops::open().await;
    let mut codes = Vec::new();
    for code in ["DOZEN", "PIECE"] {
        let product =
            json!({ "code": code, "name": code, "sale_unit": "pcs", "prices": { "1": 800 } });
        codes.push(t.ok("POST", "/products", &t.owner, product).await["id"].clone());
    }
    let supplier = json!({ "name": "Someone", "phone": "09222222" });
    let supplier = t.ok("POST", "/parties/suppliers", &t.owner, supplier).await["id"].clone();
    let buy = |code: usize, qty: i64, price: i64| {
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": codes[code], "qty": qty, "unit_price_cents": price }] })
    };
    let staff = t.login(Some(t.empty)).await;
    t.ok("POST", "/purchases", &staff, buy(0, 1, 600)).await;
    t.ok("POST", "/purchases", &staff, buy(1, 1, 100)).await;
    let sale = json!({ "lines": [{ "product_id": codes[0], "qty": 3 }], "paid_cents": 2_400 });
    let sale = t.ok("POST", "/sales", &staff, sale).await["id"].clone();
    // One of the two missing packs is covered at 900. The link gives the other one's four pieces
    // the 100 that is there and three more at the same estimate.
    t.ok("POST", "/purchases", &staff, buy(0, 1, 900)).await;
    let link = json!({ "base_product_id": codes[1], "units": 4 });
    let path = format!("/products/{}/link", codes[0]);
    t.ok("PUT", &path, &t.owner, link).await;
    assert_adds_up(&t);
    t.ok("POST", "/purchases", &staff, buy(1, 10, 500)).await;
    let line = t.number("SELECT id FROM sale_lines");
    let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 3 }] });
    t.ok("POST", "/returns", &staff, back).await;
    assert_eq!(
        t.number("SELECT cost_cents FROM sale_return_lines"),
        600 + 900 + 400
    );
    assert_adds_up(&t);
}

/// A broken piece becomes 12 of another code, and 144 of its own once the link is turned round.
/// Together they still cost what the one piece did. Gives the code, a supplier and somebody who
/// works there.
async fn turned_round(t: &Shops) -> (i64, Value, String) {
    let mut codes = Vec::new();
    for code in ["A", "B"] {
        let product =
            json!({ "code": code, "name": code, "sale_unit": "pcs", "prices": { "1": 800 } });
        codes.push(t.ok("POST", "/products", &t.owner, product).await["id"].clone());
    }
    let supplier = json!({ "name": "Someone", "phone": "09222222" });
    let supplier = t.ok("POST", "/parties/suppliers", &t.owner, supplier).await["id"].clone();
    let staff = t.login(Some(t.empty)).await;
    let buy = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": codes[0], "qty": 1, "unit_price_cents": 100 }] });
    t.ok("POST", "/purchases", &staff, buy).await;
    let link = async |code: usize, to: Value| {
        let path = format!("/products/{}/link", codes[code]);
        t.ok("PUT", &path, &t.owner, to).await;
    };
    let sale = json!({ "lines": [{ "product_id": codes[0], "qty": 1 }], "paid_cents": 800 });
    let sale = t.ok("POST", "/sales", &staff, sale).await["id"].clone();
    let line = t.number("SELECT id FROM sale_lines");
    link(0, json!({ "base_product_id": codes[1], "units": 12 })).await;
    let back = json!({ "sale_id": sale,
                       "lines": [{ "sale_line_id": line, "qty": 1, "broken": true }] });
    t.ok("POST", "/returns", &staff, back).await;
    link(0, Value::Null).await;
    link(1, json!({ "base_product_id": codes[0], "units": 12 })).await;
    let waiting = t.ok("GET", "/broken", &staff, Value::Null).await[0]["id"].clone();
    let good = json!({ "outcome": "good", "qty": 1 });
    t.ok("POST", &format!("/broken/{waiting}/check"), &staff, good)
        .await;
    assert_eq!(
        t.stock_here(codes[0].as_i64().unwrap(), t.empty),
        (144, 100)
    );
    assert_adds_up(t);
    (codes[0].as_i64().unwrap(), supplier, staff)
}

#[tokio::test]
async fn a_link_turned_round_while_goods_wait_keeps_their_cost() {
    let t = Shops::open().await;
    let (product, _, staff) = turned_round(&t).await;

    // One more than there is, at the newest known cost of 100. All of them come back.
    let sale = json!({ "lines": [{ "product_id": product, "qty": 145 }], "paid_cents": 116_000 });
    let sale = t.ok("POST", "/sales", &staff, sale).await["id"].clone();
    let line = t.number("SELECT MAX(id) FROM sale_lines");
    let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 145 }] });
    t.ok("POST", "/returns", &staff, back).await;
    assert_eq!(t.stock_here(product, t.empty), (144, 100));
    assert_adds_up(&t);
}

/// Programs before version 45 took the 144 pieces for pieces of the sale when a purchase was
/// voided later.
#[tokio::test]
async fn the_upgrade_corrects_what_a_turned_link_made_wrong() {
    let mut t = Shops::open().await;
    let (product, supplier, staff) = turned_round(&t).await;
    let buy = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": product, "qty": 1, "unit_price_cents": 500 }] });
    let late = t.ok("POST", "/purchases", &staff, buy).await["id"].clone();
    let reason = json!({ "reason": "Wrong goods" });
    t.ok("POST", &format!("/purchases/{late}/void"), &t.owner, reason)
        .await;
    assert_adds_up(&t);

    // What such a program booked with that void, in its tables.
    t.app = Router::new();
    t.db.run(&format!(
        "INSERT INTO stock_moves (shop_id, product_id, business_date, kind, ref_id, qty,
                                  value_cents, user_id, created_at)
         SELECT shop_id, product_id, business_date, 'correction', ref_id, 0, 14300, user_id,
                created_at
         FROM stock_moves WHERE kind = 'void';
         UPDATE stock SET value_cents = 14400, layers = '{{144,14400}}'
         WHERE shop_id = {} AND product_id = {product};
         DROP TABLE product_conversions;
         ALTER TABLE sale_return_lines DROP COLUMN old_rule, DROP COLUMN last_conversion_id;
         UPDATE schema_version SET version = 43",
        t.empty
    ));
    // The cards that open an account were kept elsewhere then.
    t.db.run(
        "DROP TABLE user_badges CASCADE;
         ALTER TABLE sessions DROP COLUMN badge_id;
         DROP TRIGGER forget_badge ON people;
         DROP FUNCTION forget_badge()",
    );
    t.db.run(include_str!("../src/upgrades/badge.sql"));
    // Nobody could pay ahead.
    t.db.run(
        "ALTER TABLE receipts DROP COLUMN ahead_cents CASCADE;
         ALTER TABLE sale_returns DROP COLUMN ahead_cents CASCADE;
         DROP TABLE ahead_paybacks, ahead_uses, old_ahead, customer_ahead CASCADE;
         DROP FUNCTION payback_added()",
    );
    // Nothing was added up in advance.
    t.db.run(
        "DROP TABLE move_blocks; DROP FUNCTION add_up_moves; DROP INDEX sales_remark;
         DROP INDEX IF EXISTS receipts_customer",
    );
    // No cost was estimated.
    t.db.run(
        "ALTER TABLE stock_moves DROP COLUMN estimated_cents, DROP COLUMN cost_unknown;
         ALTER TABLE purchase_return_lines DROP COLUMN bought_cents",
    );
    t.db.disconnect();
    assert_eq!(upgrades::upgrade(&t.db.address), Ok(43));
    assert_eq!(t.stock_here(product, t.empty), (144, 100));
    assert_adds_up(&t);
    let corrected = "SELECT SUM(value_cents)::BIGINT FROM stock_moves WHERE kind = 'correction'";
    assert_eq!(t.number(corrected), 0);
}

/// Three cost 101 and four were sold. One comes back broken, then two sound ones: the first of
/// them was never there, the other is the second of the three.
#[tokio::test]
async fn a_broken_piece_from_before_keeps_the_last_cent_right() {
    let t = Shops::open().await;
    let product =
        json!({ "code": "PEN", "name": "Pen", "sale_unit": "pcs", "prices": { "1": 800 } });
    let product = t.ok("POST", "/products", &t.owner, product).await["id"].clone();
    let supplier = json!({ "name": "Someone", "phone": "09222222" });
    let supplier = t.ok("POST", "/parties/suppliers", &t.owner, supplier).await["id"].clone();
    let staff = t.login(Some(t.empty)).await;
    let buy = json!({ "supplier_id": supplier, "discount_cents": 1,
        "lines": [{ "product_id": product, "qty": 3, "unit_price_cents": 34 }] });
    t.ok("POST", "/purchases", &staff, buy).await;
    let sale = json!({ "lines": [{ "product_id": product, "qty": 4 }], "paid_cents": 3_200 });
    let sale = t.ok("POST", "/sales", &staff, sale).await["id"].clone();
    let line = t.number("SELECT id FROM sale_lines");
    for (qty, broken) in [(1, true), (2, false)] {
        let back = json!({ "sale_id": sale,
                           "lines": [{ "sale_line_id": line, "qty": qty, "broken": broken }] });
        t.ok("POST", "/returns", &staff, back).await;
    }
    assert_eq!(t.stock_here(product.as_i64().unwrap(), t.empty), (1, 34));
    assert_adds_up(&t);
}
