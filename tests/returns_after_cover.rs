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
use embryo_lite::{App, admin, ops, router};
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
