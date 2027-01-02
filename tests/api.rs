mod common;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{Database, seen};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

static NEXT_KEY: AtomicU64 = AtomicU64::new(0);

struct Shops {
    app: Router,
    dir: TempDir,
    db: Database,
    owner: String,
    retail: i64,
    wholesale: i64,
}

impl Shops {
    async fn open() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "owner-password")
            .await
            .unwrap();
        let mut shops = Self {
            app: router(state),
            dir,
            db,
            owner: String::new(),
            retail: 0,
            wholesale: 0,
        };
        shops.owner = shops.login("owner", "owner-password", None).await;
        shops.retail = shops
            .ok(
                "POST",
                "/shops",
                &shops.owner,
                json!({ "code": "A", "name": "Shop A" }),
            )
            .await["id"]
            .as_i64()
            .unwrap();
        shops.wholesale = shops
            .ok(
                "POST",
                "/shops",
                &shops.owner,
                json!({ "code": "B", "name": "Shop B", "history_days": 62, "default_price_level": 2 }),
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

    async fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        mut body: Value,
    ) -> (StatusCode, Value) {
        seen::look(&self.db, method, path, &mut body);
        let key = format!("test-key-{}", NEXT_KEY.fetch_add(1, Ordering::Relaxed));
        self.send(method, path, token, &key, body).await
    }

    async fn ok(&self, method: &str, path: &str, token: &str, body: Value) -> Value {
        let (status, value) = self.call(method, path, token, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {value}");
        value
    }

    async fn refused(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Value,
        code: &str,
    ) -> Value {
        let (status, value) = self.call(method, path, token, body).await;
        assert!(
            status.is_client_error(),
            "{method} {path}: {status} {value}"
        );
        assert_eq!(value["error"], code, "{method} {path}: {value}");
        value["detail"].clone()
    }

    async fn login(&self, username: &str, password: &str, shop: Option<i64>) -> String {
        let body = json!({ "username": username, "password": password, "shop_id": shop });
        self.ok("POST", "/login", "", body).await["token"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn staff(&self, name: &str, shops: &[i64], can_change_prices: bool) -> String {
        self.ok(
            "POST",
            "/staff",
            &self.owner,
            json!({ "username": name, "password": "staff-password", "shop_ids": shops,
                    "can_change_prices": can_change_prices }),
        )
        .await;
        self.login(name, "staff-password", Some(shops[0])).await
    }

    /// Gives a staff member exactly these rights in one shop.
    async fn trust(&self, name: &str, shop: i64, rights: &[&str]) {
        let id = self.number(&format!("SELECT id FROM users WHERE username = '{name}'"));
        let mut body = json!({ "user_id": id, "shop_ids": [shop], "active": true });
        let staff = self.ok("GET", "/staff", &self.owner, Value::Null).await;
        for name in staff[0].as_object().unwrap().keys() {
            if let Some(right) = name.strip_prefix("can_") {
                body[name] = json!(rights.contains(&right));
            }
        }
        self.ok("PUT", "/staff", &self.owner, body).await;
    }

    fn today(&self) -> String {
        format!("/reports/today?shop_id={}", self.retail)
    }

    async fn product(&self, code: &str, prices: Value) -> i64 {
        self.ok(
            "POST",
            "/products",
            &self.owner,
            json!({ "code": code, "name": format!("Product {code}"), "sale_unit": "pcs", "prices": prices }),
        )
        .await["id"]
            .as_i64()
            .unwrap()
    }

    async fn opening(&self, shop: i64, product: i64, qty: i64, unit_cost: i64) {
        self.ok(
            "POST",
            "/stock-adjustments",
            &self.owner,
            json!({ "shop_id": shop, "product_id": product, "reason": "opening",
                    "qty_change": qty, "unit_cost_cents": unit_cost }),
        )
        .await;
    }

    async fn party(&self, kind: &str, phone: &str) -> i64 {
        self.ok(
            "POST",
            &format!("/parties/{kind}"),
            &self.owner,
            json!({ "name": "Someone", "phone": phone }),
        )
        .await["id"]
            .as_i64()
            .unwrap()
    }

    /// Sends goods and counts them all in at the other shop.
    async fn moved(&self, from: &str, to: &str, shop: i64, product: i64, qty: i64) {
        let lines = json!([{ "product_id": product, "qty": qty }]);
        let send = json!({ "to_shop_id": shop, "lines": lines });
        let sent = self.ok("POST", "/transfers", from, send).await["id"].clone();
        let count = format!("/transfers/{sent}/count");
        self.ok("POST", &count, to, json!({ "lines": lines })).await;
    }

    async fn stock(&self, product: i64, shop: i64) -> i64 {
        let rows = self
            .ok(
                "GET",
                &format!("/products/{product}/stock"),
                &self.owner,
                Value::Null,
            )
            .await;
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row["shop_id"] == shop)
            .unwrap()["qty"]
            .as_i64()
            .unwrap()
    }

    fn sql(&self, statement: &str) {
        self.db.run(statement);
    }

    fn number(&self, query: &str) -> i64 {
        self.db
            .query(&format!("SELECT ({query})::BIGINT"), |row| row.get(0))[0]
    }
}

#[tokio::test]
async fn a_sale_uses_the_shops_price_level_and_its_own_stock() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 50_000, "2": 40_000 })).await;
    t.opening(t.retail, pen, 10, 30_000).await;
    t.opening(t.wholesale, pen, 10, 30_000).await;
    let retail = t.staff("a", &[t.retail], false).await;
    let wholesale = t.staff("b", &[t.wholesale], false).await;

    let line = json!([{ "product_id": pen, "qty": 3 }]);
    let sale = t
        .ok(
            "POST",
            "/sales",
            &retail,
            json!({ "lines": line, "paid_cents": 150_000 }),
        )
        .await;
    assert_eq!(sale["total_cents"], 150_000);
    assert_eq!(sale["number"], "A-S-000001");
    let sale = t
        .ok(
            "POST",
            "/sales",
            &wholesale,
            json!({ "lines": line, "paid_cents": 120_000 }),
        )
        .await;
    assert_eq!(sale["total_cents"], 120_000);
    assert_eq!(t.stock(pen, t.retail).await, 7);
    assert_eq!(t.stock(pen, t.wholesale).await, 7);
}

#[tokio::test]
async fn a_sale_accepts_five_hundred_lines_and_refuses_one_more() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 501, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let sale = |n: usize| {
        let lines = vec![json!({ "product_id": pen, "qty": 1 }); n];
        json!({ "lines": lines, "paid_cents": n * 100 })
    };
    t.refused("POST", "/sales", &staff, sale(501), "invalid_line_count")
        .await;
    assert_eq!(t.stock(pen, t.retail).await, 501);
    let sold = t.ok("POST", "/sales", &staff, sale(500)).await;
    assert_eq!(sold["total_cents"], 50_000);
    assert_eq!(t.stock(pen, t.retail).await, 1);
}

#[tokio::test]
async fn a_failed_sale_leaves_nothing_behind() {
    let t = Shops::open().await;
    t.sql("UPDATE shops SET sell_without_stock = false");
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let ink = t.product("INK", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let lines = json!([{ "product_id": pen, "qty": 5 }, { "product_id": ink, "qty": 1 }]);
    t.refused(
        "POST",
        "/sales",
        &staff,
        json!({ "lines": lines, "paid_cents": 600 }),
        "not_enough_stock",
    )
    .await;
    assert_eq!(t.stock(pen, t.retail).await, 5);
    assert_eq!(t.number("SELECT COUNT(*) FROM sales"), 0);
    assert_eq!(t.number("SELECT COUNT(*) FROM counters"), 0);
    assert_eq!(
        t.number("SELECT COUNT(*) FROM stock_moves WHERE kind = 'sale'"),
        0
    );
}

#[tokio::test]
async fn a_sale_retry_matches_the_body_saved_by_earlier_servers() {
    use sha2::{Digest, Sha256};

    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let mut sale = json!({
        "lines": [{"qty": 1, "product_id": pen}], "paid_cents": 100,
        "remark": "စာအုပ် \"A\"\n", "customer_id": null
    });
    let key = "earlier-sale";
    let old = format!("sale\nSome({})\n{sale}", t.retail);
    let (status, _) = t.send("POST", "/sales", &staff, key, sale.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let fingerprints = t.db.query(
        "SELECT fingerprint FROM requests WHERE key = 'earlier-sale'",
        |row| row.get::<_, String>(0),
    );
    assert_eq!(fingerprints, [hex::encode(Sha256::digest(old))]);
    sale["discount_cents"] = json!(0);
    let (status, answer) = t.send("POST", "/sales", &staff, key, sale).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"], "idempotency_key_reused");
    assert_eq!(t.stock(pen, t.retail).await, 4);
}

#[tokio::test]
async fn a_saved_sale_does_not_wait_for_somebody_moving_its_goods() {
    use std::time::Duration;

    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let colleague = t.staff("b", &[t.retail], false).await;
    let other = t.staff("c", &[t.wholesale], false).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
    let send = |who, body| t.send("POST", "/sales", who, "moving-goods", body);
    let saved = send(&staff, sale.clone()).await;
    assert_eq!(saved.0, StatusCode::OK);

    t.db.run(&format!(
        "BEGIN; SELECT pg_advisory_xact_lock({pen}::BIGINT)"
    ));
    let replies = tokio::time::timeout(Duration::from_secs(5), async {
        let mut changed = sale.clone();
        changed["discount_cents"] = json!(0);
        tokio::join!(
            send(&colleague, sale.clone()),
            send(&other, sale.clone()),
            send(&staff, changed),
            send("nobody", sale.clone())
        )
    })
    .await;
    t.db.run("ROLLBACK");
    let (again, wrong_shop, wrong_body, unknown) = replies.unwrap();
    assert_eq!(again, saved);
    for (status, body) in [wrong_shop, wrong_body] {
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "idempotency_key_reused");
    }
    assert_eq!(unknown.0, StatusCode::UNAUTHORIZED);
    assert_eq!(t.stock(pen, t.retail).await, 4);
}

#[tokio::test]
async fn a_late_refusal_restores_the_shelves_and_two_tills_can_retry_once() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let other = t.staff("b", &[t.retail], false).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 },
                                 { "product_id": pen, "qty": 2 }], "paid_cents": 300 });
    let send = |who, body| t.send("POST", "/sales", who, "late-photo", body);
    let mut missing = sale.clone();
    missing["photos"] = json!([999]);
    let (_, refused) = send(&staff, missing).await;
    assert_eq!(refused["error"], "unknown_photo");
    assert_eq!(t.stock(pen, t.retail).await, 5);
    assert_eq!(
        t.number("SELECT COUNT(*) FROM requests WHERE key = 'late-photo'"),
        0
    );
    assert_eq!(t.number("SELECT COUNT(*) FROM sales"), 0);
    assert_eq!(
        t.number("SELECT COUNT(*) FROM stock_moves WHERE kind = 'sale'"),
        0
    );
    let (first, second) = tokio::join!(send(&staff, sale.clone()), send(&other, sale));
    assert_eq!(first, second);
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(first.1["number"], "A-S-000001");
    assert_eq!(t.stock(pen, t.retail).await, 2);
    assert_eq!(t.number("SELECT COUNT(*) FROM receipts"), 1);
    assert_eq!(
        t.number("SELECT COUNT(*) FROM activity WHERE kind = 'sale'"),
        1
    );
    assert_eq!(
        t.number(
            "SELECT COUNT(*) FROM stock_moves m JOIN sale_lines l
                         ON l.id = m.line_id AND l.sale_id = m.ref_id
                         WHERE m.kind = 'sale' AND l.product_id = m.product_id
                           AND l.qty = -m.qty AND l.cost_cents = -m.value_cents"
        ),
        2
    );
}

#[tokio::test]
async fn retrying_a_lost_reply_posts_once() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
    let retries = (0..8).map(|_| t.send("POST", "/sales", &staff, "same-key-1", sale.clone()));
    let mut answers = Vec::new();
    for retry in retries {
        answers.push(retry.await);
    }
    assert!(
        answers.iter().all(|answer| answer == &answers[0]),
        "{answers:?}"
    );
    assert_eq!(t.stock(pen, t.retail).await, 4);

    let other = json!({ "lines": [{ "product_id": pen, "qty": 2 }], "paid_cents": 200 });
    let (status, body) = t.send("POST", "/sales", &staff, "same-key-1", other).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::CONFLICT, &json!("idempotency_key_reused"))
    );
}

#[tokio::test]
async fn a_saved_voucher_comes_back_as_its_page_shows_it() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let cap = t.product("CAP", json!({ "1": 500 })).await;
    t.opening(t.retail, pen, 20, 600).await;
    t.opening(t.retail, cap, 20, 300).await;
    let rights = ["sell", "discount", "take_returns"];
    let staff = t.staff("a", &[t.retail], false).await;
    let other = t.staff("b", &[t.retail], false).await;
    t.trust("a", t.retail, &rights).await;
    let customer = t.party("customers", "09111111").await;
    let sale = json!({ "customer_id": customer, "paid_cents": 1_000, "due_cents": 1_600,
        "discount_cents": 200, "remark": "for the school",
        "lines": [{ "product_id": pen, "qty": 3, "discount_cents": 200 },
                  { "product_id": cap, "qty": 1, "foc": true }] });

    // Whoever does not ask for it gets what they always got.
    let (_, plain) = t
        .send("POST", "/sales", &staff, "show-key-1", sale.clone())
        .await;
    assert!(plain["id"].is_i64() && plain.get("voucher").is_none());

    let post = "/sales?show=true";
    let (_, first) = t
        .send("POST", post, &staff, "show-key-2", sale.clone())
        .await;
    let page = format!("/sales/{}", first["id"]);
    let shown = t.ok("GET", &page, &staff, Value::Null).await;
    assert_eq!(first["voucher"], shown);
    assert_eq!(shown["due_cents"], 1_600);

    // The answer was lost, and goods came back before the same sale was sent again.
    let back = json!({ "sale_id": first["id"],
        "lines": [{ "sale_line_id": shown["lines"][0]["id"], "qty": 1 }] });
    t.ok("POST", "/returns", &staff, back).await;
    let (_, again) = t
        .send("POST", post, &staff, "show-key-2", sale.clone())
        .await;
    let now = t.ok("GET", &page, &staff, Value::Null).await;
    assert_ne!(now, shown);
    assert_eq!(again["voucher"], now);
    let known = |answer: &Value| {
        let mut answer = answer.clone();
        answer.as_object_mut().unwrap().remove("voucher");
        answer
    };
    assert_eq!(known(&again), known(&first));

    // A colleague may send it again, but not see it.
    let (status, theirs) = t.send("POST", post, &other, "show-key-2", sale).await;
    assert_eq!((status, &theirs), (StatusCode::OK, &known(&first)));
    let nothing = json!({ "lines": [], "paid_cents": 0 });
    t.refused("POST", post, &staff, nothing, "invalid_line_count")
        .await;

    let supplier = t.party("suppliers", "09222222").await;
    let purchase = json!({ "supplier_id": supplier, "freight_cents": 300, "discount_cents": 100,
        "paid_cents": 500, "lines": [{ "product_id": pen, "qty": 5, "unit_price_cents": 600 }] });
    let post = "/purchases?show=true";
    let buyer = t.login("owner", "owner-password", Some(t.retail)).await;
    let (_, bought) = t.send("POST", post, &buyer, "show-key-3", purchase).await;
    let page = format!("/purchases/{}", bought["id"]);
    let shown = t.ok("GET", &page, &t.owner, Value::Null).await;
    assert_eq!(bought["voucher"], shown);
    let line = &shown["lines"][0];
    assert_eq!(line["landed_unit_cost_cents"], 640);
    assert_eq!(line.get("base_unit_cost_cents"), Some(&Value::Null));
    for private in ["units", "stock_product_id", "pieces", "landed"] {
        assert!(line.get(private).is_none(), "{private}");
    }
    assert_eq!(shown["lines"][0]["product_id"], pen);
}

#[tokio::test]
async fn the_sales_page_agrees_with_one_voucher_and_the_list_of_all_shops() {
    let t = Shops::open().await;
    let item = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, item, 20, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let other = t.staff("b", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let sale = json!({ "customer_id": customer, "paid_cents": 150, "due_cents": 50,
        "remark": "စာအုပ်", "lines": [{ "product_id": item, "qty": 2 }] });
    for who in [&staff, &other, &staff] {
        t.ok("POST", "/sales", who, sale.clone()).await;
    }
    let page = t.ok("GET", "/sales", &staff, Value::Null).await;
    let all = t.ok("GET", "/sales", &t.owner, Value::Null).await;
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert_eq!(page, json!([all[0], all[2]]));
    let first = t.ok("GET", "/sales?limit=1", &staff, Value::Null).await;
    assert_eq!(first, json!([page[0]]));
    let next = format!("/sales?before_id={}", page[0]["id"]);
    assert_eq!(
        t.ok("GET", &next, &staff, Value::Null).await,
        json!([page[1]])
    );
    let path = format!("/sales/{}", page[0]["id"]);
    let mut detail = t.ok("GET", &path, &staff, Value::Null).await;
    let fields = detail.as_object_mut().unwrap();
    for extra in ["payments", "credits", "lines"] {
        fields.remove(extra);
    }
    detail["shop"] = json!("Shop A");
    detail["shop_id"] = json!(t.retail);
    assert_eq!(detail, page[0]);
}

/// The till hears that a sale is saved even if the voucher cannot be shown, and soon.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_voucher_that_cannot_be_shown_is_still_saved() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let sale = json!({ "paid_cents": 100, "lines": [{ "product_id": pen, "qty": 1 }] });
    // Only the page of a sale asks for these. The first time they do not come, then they are gone.
    let rename = "ALTER TABLE sale_return_lines RENAME TO elsewhere";
    for (key, broken, whole) in [
        ("unshown-1", "BEGIN; LOCK TABLE sale_return_lines", "COMMIT"),
        (
            "unshown-2",
            rename,
            "ALTER TABLE elsewhere RENAME TO sale_return_lines",
        ),
    ] {
        t.sql(broken);
        let sent = std::time::Instant::now();
        let (status, saved) = t
            .send("POST", "/sales?show=true", &staff, key, sale.clone())
            .await;
        let took = sent.elapsed();
        t.sql(whole);
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert!(saved["number"].is_string() && saved.get("voucher").is_none());
        assert!(took.as_secs() < 4, "{took:?}");
        // The till asks for it by itself, or sends the same key again. Nothing is sold twice.
        let (_, again) = t
            .send("POST", "/sales?show=true", &staff, key, sale.clone())
            .await;
        assert_eq!(again["id"], saved["id"]);
        let page = format!("/sales/{}", saved["id"]);
        let shown = t.ok("GET", &page, &staff, Value::Null).await;
        assert_eq!(again["voucher"], shown);
    }
    // An app that asks for less, or more, still sends the same sale.
    let (_, plain) = t.send("POST", "/sales", &staff, "unshown-1", sale).await;
    assert!(plain["id"].is_i64() && plain.get("voucher").is_none());
    assert_eq!(t.number("SELECT COUNT(*) FROM sales"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_tills_cannot_sell_the_same_last_item() {
    let t = Shops::open().await;
    t.sql("UPDATE shops SET sell_without_stock = false");
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let mut tills = tokio::task::JoinSet::new();
    for till in 0..30 {
        let request = Request::post("/sales")
            .header("authorization", format!("Bearer {staff}"))
            .header("content-type", "application/json")
            .header("idempotency-key", format!("till-key-{till}"))
            .body(Body::from(
                json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 })
                    .to_string(),
            ))
            .unwrap();
        tills.spawn(t.app.clone().oneshot(request));
    }
    let mut sold = 0;
    while let Some(result) = tills.join_next().await {
        sold += usize::from(result.unwrap().unwrap().status() == StatusCode::OK);
    }
    assert_eq!(sold, 10);
    assert_eq!(t.stock(pen, t.retail).await, 0);
    assert_eq!(t.number("SELECT SUM(value_cents) FROM stock"), 0);
}

#[tokio::test]
async fn credit_part_payment_and_returns_keep_the_balance_right() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 10, 333).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let line = json!([{ "product_id": pen, "qty": 10 }]);

    t.refused(
        "POST",
        "/sales",
        &staff,
        json!({ "lines": line, "paid_cents": 1, "due_cents": 9_999 }),
        "credit_needs_customer",
    )
    .await;
    t.refused(
        "POST",
        "/sales",
        &staff,
        json!({ "lines": line, "paid_cents": 10_001 }),
        "total_changed",
    )
    .await;
    let sale = t
        .ok(
            "POST",
            "/sales",
            &staff,
            json!({ "customer_id": customer, "lines": line, "paid_cents": 4_000, "due_cents": 6_000 }),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let receipts = format!("/sales/{sale}/receipts");
    let paid = t
        .ok("POST", &receipts, &staff, json!({ "amount_cents": 3_000 }))
        .await;
    assert_eq!(paid["due_cents"], 3_000);
    t.refused(
        "POST",
        &receipts,
        &staff,
        json!({ "amount_cents": 3_001 }),
        "paid_more_than_due",
    )
    .await;

    let detail = t
        .ok("GET", &format!("/sales/{sale}"), &staff, Value::Null)
        .await;
    let sale_line = detail["lines"][0]["id"].as_i64().unwrap();
    let back =
        |qty: i64| json!({ "sale_id": sale, "lines": [{ "sale_line_id": sale_line, "qty": qty }] });
    // 2,000 back only lowers the debt. The next 4,000 clears 1,000 of debt and refunds 3,000.
    assert_eq!(
        t.ok("POST", "/returns", &staff, back(2)).await["refund_cents"],
        0
    );
    assert_eq!(
        t.ok("POST", "/returns", &staff, back(4)).await["refund_cents"],
        3_000
    );
    t.refused(
        "POST",
        "/returns",
        &staff,
        back(5),
        "returned_more_than_sold",
    )
    .await;
    assert_eq!(
        t.ok("POST", "/returns", &staff, back(4)).await["refund_cents"],
        4_000
    );

    let detail = t
        .ok("GET", &format!("/sales/{sale}"), &staff, Value::Null)
        .await;
    assert_eq!(detail["due_cents"], 0);
    assert_eq!(detail["paid_cents"], 7_000);
    assert_eq!(detail["credited_cents"], 3_000);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 3_330);

    let today = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(today["net_sales_cents"], 0);
    assert_eq!(today["received_cents"], 7_000);
    assert_eq!(today["refunded_cents"], 7_000);
}

#[tokio::test]
async fn return_values_are_stock_even_when_the_refund_is_small() {
    let t = Shops::open().await;
    let staff = t.staff("clerk", &[t.retail], false).await;
    t.trust("clerk", t.retail, &["take_returns", "take_old_returns"])
        .await;
    let item = t.product("ITEM", json!({"1": 100})).await;
    let pack = t.product("PACK", json!({"1": 200})).await;
    t.ok(
        "PUT",
        &format!("/products/{pack}/link"),
        &t.owner,
        json!({"base_product_id": item, "units": 2}),
    )
    .await;
    let line = |code, qty| json!({"product_id":code, "qty":qty, "unit_price_cents":100});
    // Even when an earlier item has no cost, reject the invalid pack first.
    let bad = json!({"lines":[line(item,1), line(pack,50_000_001)]});
    t.refused("POST", "/returns", &staff, bad, "invalid_quantity")
        .await;

    t.opening(t.wholesale, item, 1, 600_000_000_001).await;
    let body = json!({"lines":[line(pack,1),line(item,1)]});
    let saved = t.ok("POST", "/returns", &staff, body).await;
    assert_eq!(saved["refund_cents"], 200);
    assert!(saved.get("cost_cents").is_none());
    assert_eq!(
        t.number("SELECT cost_cents FROM sale_returns"),
        1_800_000_000_003
    );
    assert_eq!(
        t.number("SELECT value_cents FROM stock WHERE qty = 3"),
        1_800_000_000_003
    );

    let other = t.product("OTHER", json!({"1": 100})).await;
    t.opening(t.wholesale, other, 1, 600_000_000_001).await;
    // The stock safety limit still applies, with no valuation details.
    for lines in [
        json!([line(item, 2000)]),
        json!([line(item, 1000), line(other, 1000)]),
    ] {
        let detail = t
            .refused(
                "POST",
                "/returns",
                &staff,
                json!({"lines":lines}),
                "invalid_amount",
            )
            .await;
        assert!(detail.is_null());
    }
    assert_eq!(t.number("SELECT count(*) FROM sale_returns"), 1);
    assert_eq!(t.stock(item, t.retail).await, 3);

    // The same valuation applies if a returned pack is found to be usable later.
    let mut damaged = line(pack, 1);
    damaged["broken"] = json!(true);
    t.ok("POST", "/returns", &staff, json!({"lines":[damaged]}))
        .await;
    let waiting = t.ok("GET", "/broken", &t.owner, Value::Null).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let path = format!("/broken/{}/check", waiting[0]["id"]);
    t.ok("POST", &path, &here, json!({"qty":1,"outcome":"good"}))
        .await;
    assert_eq!(
        t.number("SELECT value_cents FROM stock WHERE qty = 5"),
        3_000_000_000_005
    );
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_return_without_a_voucher_needs_the_right_and_takes_the_known_cost() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let body = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 2, "unit_price_cents": 900 }] });
    t.refused("POST", "/returns", &staff, body, "forbidden")
        .await;
    t.trust("a", t.retail, &["sell", "take_returns", "take_old_returns"])
        .await;
    let lines = json!([{ "product_id": pen, "qty": 2, "unit_price_cents": 900 }]);
    let body = json!({ "customer_id": customer, "lines": lines });
    // Nobody ever entered a cost. The goods are here all the same, and worth nothing so far.
    let done = t.ok("POST", "/returns", &staff, body.clone()).await;
    assert_eq!(done["refund_cents"], 1_800);
    assert_eq!(t.stock(pen, t.retail).await, 2);
    assert_eq!(t.number("SELECT SUM(value_cents) FROM stock"), 0);
    t.opening(t.wholesale, pen, 5, 600).await;
    t.ok("POST", "/returns", &staff, body).await;
    assert_eq!(
        t.number("SELECT value_cents FROM stock WHERE qty = 4"),
        1_200
    );
    assert_adds_up(&t);
}

#[tokio::test]
async fn purchase_freight_reaches_landed_cost_and_prices() {
    let t = Shops::open().await;
    let book = t.product("BOOK", json!({ "1": 150_000 })).await;
    let pencil = t.product("PENCIL", json!({ "1": 80_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let buyer = t.staff("buyer", &[t.retail], true).await;
    let clerk = t.staff("clerk", &[t.retail], false).await;
    let purchase = |new_prices: Value| {
        json!({
            "supplier_id": supplier, "freight_cents": 300_000,
            "lines": [
                { "product_id": book, "qty": 10, "unit_price_cents": 100_000, "new_prices": new_prices },
                { "product_id": pencil, "qty": 20, "unit_price_cents": 50_000 },
            ],
        })
    };

    let preview = t
        .ok("POST", "/purchases/preview", &buyer, purchase(json!({})))
        .await;
    assert_eq!(preview["lines"][0]["landed_unit_cost_cents"], 110_000);
    assert_eq!(preview["lines"][0]["current_prices"]["1"], 150_000);
    assert_eq!(t.stock(book, t.retail).await, 0);

    t.refused(
        "POST",
        "/purchases",
        &clerk,
        purchase(json!({ "1": 160_000 })),
        "forbidden",
    )
    .await;
    assert_eq!(t.stock(book, t.retail).await, 0);
    // Sending back an unchanged price is not a price change.
    t.ok(
        "POST",
        "/purchases",
        &clerk,
        purchase(json!({ "1": 150_000 })),
    )
    .await;
    assert_eq!(t.number("SELECT COUNT(*) FROM price_changes"), 2);

    let done = t
        .ok(
            "POST",
            "/purchases",
            &buyer,
            purchase(json!({ "1": 160_000, "4": 140_000 })),
        )
        .await;
    assert_eq!(done["lines"][0]["landed_unit_cost_cents"], 110_000);
    assert_eq!(done["lines"][1]["landed_unit_cost_cents"], 60_000);
    let found = t.ok("GET", "/products?q=book", &buyer, Value::Null).await;
    assert_eq!(found[0]["prices"], json!({ "1": 160_000, "4": 140_000 }));
    assert_eq!(found[0]["stock_here"], 20);
}

#[tokio::test]
async fn manual_freight_must_add_up_and_boxes_become_pieces() {
    let t = Shops::open().await;
    let supplier = t.party("suppliers", "09222222").await;
    let boxed = t
        .ok(
            "POST",
            "/products",
            &t.owner,
            json!({ "code": "BOX", "name": "Boxed", "sale_unit": "pcs", "purchase_unit": "box",
                    "units_per_purchase_unit": 12 }),
        )
        .await["id"]
        .clone();
    let single = t.product("ONE", json!({})).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let purchase = |first: Value, second: Value| {
        json!({ "supplier_id": supplier, "freight_cents": 1_000, "lines": [
            { "product_id": boxed, "qty": 2, "unit_price_cents": 12_000, "freight_cents": first },
            { "product_id": single, "qty": 1, "unit_price_cents": 500, "freight_cents": second },
        ]})
    };
    t.refused(
        "POST",
        "/purchases",
        &staff,
        purchase(json!(900), json!(99)),
        "freight_does_not_add_up",
    )
    .await;
    t.refused(
        "POST",
        "/purchases",
        &staff,
        purchase(json!(900), Value::Null),
        "freight_missing_on_some_lines",
    )
    .await;
    let done = t
        .ok(
            "POST",
            "/purchases",
            &staff,
            purchase(json!(960), json!(40)),
        )
        .await;
    assert_eq!(done["lines"][0]["stock_qty"], 24);
    assert_eq!(done["lines"][0]["landed_unit_cost_cents"], 1_040);
    assert_eq!(
        t.number("SELECT SUM(value_cents) FROM stock"),
        24_000 + 500 + 1_000
    );
}

#[tokio::test]
async fn staff_see_only_their_shop_and_their_history() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "2": 90 })).await;
    let mut sales = Vec::new();
    let retail = t.staff("a", &[t.retail], false).await;
    let wholesale = t.staff("b", &[t.wholesale], false).await;
    for (shop, token) in [(t.retail, &retail), (t.wholesale, &wholesale)] {
        t.opening(shop, pen, 5, 60).await;
        let body = json!({ "lines": [{ "product_id": pen, "qty": 1, "price_level": 1 }], "paid_cents": 100 });
        sales.push(
            t.ok("POST", "/sales", token, body).await["id"]
                .as_i64()
                .unwrap(),
        );
    }
    let (a, b) = (sales[0], sales[1]);

    for path in [
        "/reports/profit".to_owned(),
        format!("/sales?shop_id={}", t.wholesale),
        format!("/reports/today?shop_id={}", t.wholesale),
    ] {
        t.refused("GET", &path, &retail, Value::Null, "forbidden")
            .await;
    }
    t.refused(
        "GET",
        &format!("/sales/{b}"),
        &retail,
        Value::Null,
        "not_found",
    )
    .await;
    t.refused(
        "POST",
        &format!("/sales/{b}/receipts"),
        &retail,
        json!({ "amount_cents": 1 }),
        "not_found",
    )
    .await;
    t.refused(
        "POST",
        "/returns",
        &retail,
        json!({ "sale_id": b, "lines": [{ "sale_line_id": 2, "qty": 1 }] }),
        "not_found",
    )
    .await;

    // Everything was sold "yesterday": outside retail history, inside wholesale history.
    t.sql("UPDATE sales SET business_date = business_date - 1");
    let all = "/sales?from=2000-01-01";
    assert_eq!(t.ok("GET", all, &retail, Value::Null).await, json!([]));
    t.refused(
        "GET",
        &format!("/sales/{a}"),
        &retail,
        Value::Null,
        "not_found",
    )
    .await;
    assert_eq!(
        t.ok("GET", all, &wholesale, Value::Null)
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    t.sql("UPDATE sales SET business_date = business_date - 61");
    assert_eq!(t.ok("GET", all, &wholesale, Value::Null).await, json!([]));
    let seen = t
        .ok(
            "GET",
            &format!("{all}&shop_id={}", t.retail),
            &t.owner,
            Value::Null,
        )
        .await;
    assert_eq!(seen.as_array().unwrap().len(), 1);
    // Other shops' stock needs a right.
    t.trust("a", t.retail, &["sell"]).await;
    assert_eq!(
        t.ok(
            "GET",
            &format!("/products/{pen}/stock"),
            &retail,
            Value::Null
        )
        .await,
        json!([{ "shop_id": t.retail, "shop": "Shop A", "qty": 4, "on_the_way_qty": 0 }])
    );
}

#[tokio::test]
async fn staff_cannot_do_owner_work_and_lose_access_at_once() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let staff = t.staff("a", &[t.retail], false).await;
    t.refused(
        "POST",
        "/shops",
        &staff,
        json!({ "code": "X", "name": "X" }),
        "forbidden",
    )
    .await;
    t.refused(
        "POST",
        "/staff",
        &staff,
        json!({ "username": "x", "password": "12345678", "shop_ids": [] }),
        "forbidden",
    )
    .await;
    t.refused(
        "POST",
        "/stock-adjustments",
        &staff,
        json!({ "shop_id": t.retail, "product_id": pen, "reason": "count", "qty_change": 1, "unit_cost_cents": 1 }),
        "forbidden",
    )
    .await;
    t.refused(
        "PUT",
        &format!("/products/{pen}/prices"),
        &staff,
        json!({ "1": 1 }),
        "forbidden",
    )
    .await;

    t.trust("a", t.wholesale, &[]).await;
    t.refused("GET", "/sales", &staff, Value::Null, "unauthorized")
        .await;
    t.login("a", "staff-password", Some(t.wholesale)).await;
}

#[tokio::test]
async fn login_locks_after_repeated_wrong_passwords() {
    let t = Shops::open().await;
    let try_login = |password: &str| json!({ "username": "owner", "password": password });
    for _ in 0..5 {
        t.refused("POST", "/login", "", try_login("wrong"), "wrong_login")
            .await;
    }
    t.refused(
        "POST",
        "/login",
        "",
        try_login("owner-password"),
        "try_again_later",
    )
    .await;
    t.refused(
        "GET",
        "/shops",
        "made-up-token",
        Value::Null,
        "unauthorized",
    )
    .await;
    let signed_out = t.call("POST", "/logout", &t.owner, Value::Null).await;
    assert_eq!(signed_out.0, StatusCode::NO_CONTENT);
    t.refused("GET", "/shops", &t.owner, Value::Null, "unauthorized")
        .await;
}

#[tokio::test]
async fn a_duplicate_phone_is_flagged_but_can_be_kept() {
    let t = Shops::open().await;
    let first = t.party("customers", "+95 9 123 456 789").await;
    let again = json!({ "name": "Other", "phone": "၀၉ ၁၂၃၄၅၆၇၈၉" });
    let matches = t
        .refused(
            "POST",
            "/parties/customers",
            &t.owner,
            again.clone(),
            "possible_duplicate",
        )
        .await;
    assert_eq!(matches[0]["id"], first);
    let mut confirmed = again;
    confirmed["allow_duplicate"] = json!(true);
    t.ok("POST", "/parties/customers", &t.owner, confirmed)
        .await;
    let found = t
        .ok("GET", "/parties/customers?q=123456", &t.owner, Value::Null)
        .await;
    assert_eq!(found.as_array().unwrap().len(), 2);
    let found = t
        .ok("GET", "/parties/customers?q=%25", &t.owner, Value::Null)
        .await;
    assert_eq!(found, json!([]));
}

#[tokio::test]
async fn an_exact_code_never_returns_a_similar_product() {
    let t = Shops::open().await;
    t.product("PEN-1", json!({})).await;
    t.product("PEN-10", json!({})).await;
    let found = t
        .ok("GET", "/products?q=pen-1", &t.owner, Value::Null)
        .await;
    assert_eq!(found.as_array().unwrap().len(), 1);
    assert_eq!(found[0]["code"], "PEN-1");
    let found = t.ok("GET", "/products?q=pen", &t.owner, Value::Null).await;
    assert_eq!(found.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn branch_profit_counts_each_cost_once() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    t.ok(
        "POST",
        "/purchases",
        &staff,
        json!({ "supplier_id": supplier, "freight_cents": 1_000,
                "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 500 }] }),
    )
    .await;
    let sale = t
        .ok(
            "POST",
            "/sales",
            &staff,
            json!({ "lines": [{ "product_id": pen, "qty": 5 }], "paid_cents": 5_000 }),
        )
        .await["id"]
        .clone();
    let detail = t
        .ok("GET", &format!("/sales/{sale}"), &staff, Value::Null)
        .await;
    t.ok(
        "POST",
        "/returns",
        &staff,
        json!({ "sale_id": sale, "lines": [{ "sale_line_id": detail["lines"][0]["id"], "qty": 1 }] }),
    )
    .await;
    t.ok(
        "POST",
        "/expenses",
        &staff,
        json!({ "category": "Electricity", "amount_cents": 700 }),
    )
    .await;
    t.ok(
        "POST",
        "/stock-adjustments",
        &t.owner,
        json!({ "shop_id": t.retail, "product_id": pen, "reason": "count", "qty_change": -1 }),
    )
    .await;

    let report = t.ok("GET", "/reports/profit", &t.owner, Value::Null).await;
    let shop = &report["shops"][0];
    assert_eq!(shop["net_sales_cents"], 4_000);
    assert_eq!(shop["cost_of_goods_cents"], 2_400);
    assert_eq!(shop["gross_profit_cents"], 1_600);
    assert_eq!(shop["expenses_cents"], 700);
    assert_eq!(shop["stock_count_changes_cents"], -600);
    assert_eq!(shop["net_profit_cents"], 300);
    assert_eq!(shop["net_received_cents"], 4_000);
    assert_eq!(report["shops"][1]["net_profit_cents"], 0);
    // What is left in stock plus what was used equals what was bought.
    assert_eq!(
        t.number("SELECT SUM(value_cents) FROM stock"),
        6_000 - 2_400 - 600
    );
    assert_eq!(
        t.number("SELECT SUM(value_cents) FROM stock_moves"),
        t.number("SELECT SUM(value_cents) FROM stock")
    );
}

#[tokio::test]
async fn staff_sell_at_a_listed_price_unless_trusted_with_others() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "4": 70 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let sale = |price: i64| json!({ "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": price }], "paid_cents": price });
    t.refused("POST", "/sales", &staff, sale(99), "price_not_allowed")
        .await;
    t.ok("POST", "/sales", &staff, sale(70)).await;
    let special =
        json!({ "price_level": 4, "lines": [{ "product_id": pen, "qty": 2 }], "paid_cents": 140 });
    t.ok("POST", "/sales", &staff, special).await;
    let missing =
        json!({ "price_level": 3, "lines": [{ "product_id": pen, "qty": 2 }], "paid_cents": 0 });
    t.refused("POST", "/sales", &staff, missing, "price_missing")
        .await;
    t.trust("a", t.retail, &["sell", "take_returns", "take_old_returns"])
        .await;
    let back = |price: i64| {
        json!({ "customer_id": customer,
                "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": price }] })
    };
    t.refused("POST", "/returns", &staff, back(101), "price_not_allowed")
        .await;
    t.ok("POST", "/returns", &staff, back(100)).await;

    t.trust("a", t.retail, &["sell", "type_prices"]).await;
    t.ok("POST", "/sales", &staff, sale(99)).await;
}

#[tokio::test]
async fn an_old_debt_can_still_be_paid_but_not_browsed() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let other = t.staff("b", &[t.wholesale], false).await;
    let customer = t.party("customers", "09111111").await;
    let body = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 0, "due_cents": 100 });
    let sale = t.ok("POST", "/sales", &staff, body).await["id"]
        .as_i64()
        .unwrap();
    t.sql("UPDATE sales SET business_date = business_date - 90");

    let unpaid = format!("/customers/{customer}/unpaid");
    assert_eq!(t.ok("GET", &unpaid, &other, Value::Null).await, json!([]));
    let mine = t.ok("GET", &unpaid, &staff, Value::Null).await;
    assert_eq!(mine[0]["due_cents"], 100);
    t.refused(
        "GET",
        &format!("/sales/{sale}"),
        &staff,
        Value::Null,
        "not_found",
    )
    .await;
    let pay = format!("/sales/{sale}/receipts");
    t.refused(
        "POST",
        &pay,
        &other,
        json!({ "amount_cents": 100 }),
        "not_found",
    )
    .await;
    t.ok("POST", &pay, &staff, json!({ "amount_cents": 100 }))
        .await;
    assert_eq!(t.ok("GET", &unpaid, &staff, Value::Null).await, json!([]));
    let receipts = t.ok("GET", "/receipts", &staff, Value::Null).await;
    assert_eq!(receipts[0]["amount_cents"], 100);
}

#[tokio::test]
async fn only_the_owner_can_void_and_only_while_goods_remain() {
    let t = Shops::open().await;
    t.sql("UPDATE shops SET sell_without_stock = false");
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let buy = |qty: i64, price: i64| {
        json!({ "supplier_id": supplier, "freight_cents": 7,
                "lines": [{ "product_id": pen, "qty": qty, "unit_price_cents": price },
                          { "product_id": pen, "qty": 1, "unit_price_cents": price }] })
    };
    // Taking the last goods off the shelf is allowed even when going below zero is not.
    let only = t.ok("POST", "/purchases", &staff, buy(2, 500)).await["id"].clone();
    t.ok(
        "POST",
        &format!("/purchases/{only}/void"),
        &t.owner,
        json!({ "reason": "wrong delivery" }),
    )
    .await;
    assert_eq!(t.stock(pen, t.retail).await, 0);

    let first = t.ok("POST", "/purchases", &staff, buy(10, 500)).await["id"].clone();
    let before = t.number("SELECT value_cents FROM stock");
    let second = t.ok("POST", "/purchases", &staff, buy(2, 90_000)).await["id"].clone();
    let reason = json!({ "reason": "typed the wrong price" });
    t.refused(
        "POST",
        &format!("/purchases/{second}/void"),
        &staff,
        reason.clone(),
        "forbidden",
    )
    .await;
    t.ok(
        "POST",
        &format!("/purchases/{second}/void"),
        &t.owner,
        reason.clone(),
    )
    .await;
    t.refused(
        "POST",
        &format!("/purchases/{second}/void"),
        &t.owner,
        reason.clone(),
        "already_voided",
    )
    .await;
    assert_eq!(t.number("SELECT value_cents FROM stock"), before);
    assert_eq!(t.stock(pen, t.retail).await, 11);

    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 1_000 });
    t.ok("POST", "/sales", &staff, sale).await;
    t.refused(
        "POST",
        &format!("/purchases/{first}/void"),
        &t.owner,
        reason.clone(),
        "goods_already_used",
    )
    .await;

    let expense = t
        .ok(
            "POST",
            "/expenses",
            &staff,
            json!({ "category": "Rent", "amount_cents": 50 }),
        )
        .await["id"]
        .clone();
    t.ok(
        "POST",
        &format!("/expenses/{expense}/void"),
        &t.owner,
        reason,
    )
    .await;
    let today = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(today["expenses_cents"], 0);
    let listed = t.ok("GET", "/purchases", &staff, Value::Null).await;
    assert_eq!(listed[0]["voided"], true);
    assert_eq!(listed[1]["voided"], false);
    let shown = t
        .ok("GET", &format!("/purchases/{first}"), &staff, Value::Null)
        .await;
    assert_eq!(shown["lines"].as_array().unwrap().len(), 2);
    assert_eq!(ops::check(&t.db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_new_password_signs_the_person_out() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let staff_id = t.number("SELECT id FROM users WHERE username = 'a'");
    let owner_id = t.number("SELECT id FROM users WHERE role = 'owner'");
    // Several people can share a sign-in, so not even its own password is theirs to change.
    for change in [
        json!({ "current_password": "staff-password", "password": "another-password" }),
        json!({ "user_id": staff_id, "current_password": "staff-password", "password": "another-password" }),
        json!({ "user_id": owner_id, "password": "another-password" }),
    ] {
        t.refused("PUT", "/password", &staff, change, "forbidden")
            .await;
    }
    t.ok("GET", "/me", &staff, Value::Null).await;
    let new = json!({ "user_id": staff_id, "password": "another-password" });
    t.ok("PUT", "/password", &t.owner, new).await;
    t.refused("GET", "/me", &staff, Value::Null, "unauthorized")
        .await;
    let again = t.login("a", "another-password", None).await;
    assert_eq!(
        t.ok("GET", "/me", &again, Value::Null).await["shop_id"],
        t.retail
    );
    let wrong = json!({ "current_password": "nope", "password": "another-password" });
    t.refused("PUT", "/password", &t.owner, wrong, "wrong_login")
        .await;
    let right = json!({ "current_password": "owner-password", "password": "another-password" });
    t.ok("PUT", "/password", &t.owner, right).await;
    t.refused("GET", "/me", &t.owner, Value::Null, "unauthorized")
        .await;
}

#[tokio::test]
async fn imports_are_whole_or_nothing() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("rows.csv");
    let header = "code,barcode,name,brand,group,subgroup,sale_unit,purchase_unit,units_per_purchase_unit,price1,price2,price3,price4,price5";
    std::fs::write(&file, format!("\u{feff}{header}\nP1,885001,ဘောပင်,,,,pcs,,,\"1,500\",1400,,,\nP2,,Book,,,,pcs,,,12.345,,,,\n")).unwrap();
    let error = ops::import(&state, "products", None, &file)
        .await
        .unwrap_err();
    assert!(error.starts_with("record 2:"), "{error}");
    assert_eq!(t.number("SELECT COUNT(*) FROM products"), 0);

    std::fs::write(
        &file,
        format!("{header}\nP1,885001,ဘောပင်,,,,pcs,box,12,\"1,500\",1400,,,\n"),
    )
    .unwrap();
    assert_eq!(ops::import(&state, "products", None, &file).await, Ok(1));
    std::fs::write(&file, "code,qty,unit_cost\nP1,10,900\n").unwrap();
    assert_eq!(ops::import(&state, "stock", Some("A"), &file).await, Ok(1));
    assert!(
        ops::import(&state, "stock", Some("A"), &file)
            .await
            .is_err()
    );
    let found = t
        .ok("GET", "/products?q=885001", &t.owner, Value::Null)
        .await;
    assert_eq!(found[0]["prices"], json!({ "1": 150_000, "2": 140_000 }));

    assert_adds_up(&t);
    t.sql("UPDATE stock SET qty = qty + 1, layers[1] = layers[1] + 1");
    // Both the movements and the replayed history disagree with it.
    assert_eq!(ops::check(&t.db.address).unwrap().len(), 2);
}

#[tokio::test]
async fn a_price_change_never_turns_into_a_silent_debt() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 1_000 });
    t.ok(
        "PUT",
        &format!("/products/{pen}/prices"),
        &t.owner,
        json!({ "1": 1_500 }),
    )
    .await;
    let detail = t
        .refused("POST", "/sales", &staff, sale, "total_changed")
        .await;
    assert_eq!(detail["total_cents"], 1_500);
}

#[tokio::test]
async fn an_empty_price_never_sells_goods_for_free() {
    let t = Shops::open().await;
    let pen = t
        .product("PEN", json!({ "1": 100, "2": 0, "5": null }))
        .await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let free = |line: Value| json!({ "lines": [line], "paid_cents": 0 });
    let level = free(json!({ "product_id": pen, "qty": 1, "price_level": 2 }));
    t.refused("POST", "/sales", &staff, level, "price_missing")
        .await;
    let typed = free(json!({ "product_id": pen, "qty": 1, "unit_price_cents": 0 }));
    t.refused("POST", "/sales", &staff, typed, "price_not_allowed")
        .await;
    let left = t
        .ok(
            "PUT",
            &format!("/products/{pen}/prices"),
            &t.owner,
            json!({ "1": null, "3": 90 }),
        )
        .await;
    assert_eq!(left, json!({ "3": 90 }));
}

#[tokio::test]
async fn old_returns_need_the_right_and_clear_the_debt_first() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let sale = t
        .ok(
            "POST",
            "/sales",
            &staff,
            json!({ "customer_id": customer, "paid_cents": 0, "due_cents": 3_000,
            "lines": [{ "product_id": pen, "qty": 3 }] }),
        )
        .await;
    t.sql("UPDATE sales SET business_date = business_date - 1");
    let find = format!("/sales/by-number/{}", sale["number"].as_str().unwrap());
    let back = json!({ "sale_id": sale["id"], "lines": [{ "sale_line_id": 1, "qty": 1 }] });
    t.refused("GET", &find, &staff, Value::Null, "not_found")
        .await;
    t.refused("POST", "/returns", &staff, back.clone(), "not_found")
        .await;

    t.trust("a", t.retail, &["sell", "take_returns", "take_old_returns"])
        .await;
    let loose = json!({ "customer_id": customer,
                        "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 1_000 }] });
    let answer = t.ok("POST", "/returns", &staff, loose).await;
    assert_eq!(answer["refund_cents"], 0);
    assert_eq!(
        t.ok("GET", &find, &staff, Value::Null).await["lines"][0]["qty"],
        3
    );
    assert_eq!(
        t.ok("POST", "/returns", &staff, back).await["refund_cents"],
        0
    );
    let debts = t.ok("GET", "/reports/debts", &t.owner, Value::Null).await;
    assert_eq!(debts[0]["due_cents"], 1_000);
    t.refused("GET", "/reports/debts", &staff, Value::Null, "forbidden")
        .await;
}

#[tokio::test]
async fn a_shop_can_take_goods_back_without_a_voucher_and_the_owner_hears_of_each() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let loose = |customer: Value, price: i64| {
        json!({ "customer_id": customer,
                "lines": [{ "product_id": pen, "qty": 2, "unit_price_cents": price }] })
    };
    let refused =
        |answer: &'static str, body: Value| t.refused("POST", "/returns", &staff, body, answer);
    let switch = async |on: Option<bool>| {
        let shops = t.ok("GET", "/shops", &t.owner, Value::Null).await;
        let shops = shops.as_array().unwrap().iter();
        let mut shop = shops
            .clone()
            .find(|it| it["id"] == t.retail)
            .unwrap()
            .clone();
        let fields = shop.as_object_mut().unwrap();
        fields.remove("id");
        match on {
            Some(on) => fields.insert("returns_without_voucher".into(), json!(on)),
            None => fields.remove("returns_without_voucher"),
        };
        let path = format!("/shops/{}", t.retail);
        t.refused("PUT", &path, &staff, shop.clone(), "forbidden")
            .await;
        t.ok("PUT", &path, &t.owner, shop).await;
    };
    let open = async || {
        let shops = t.ok("GET", "/shops", &staff, Value::Null).await;
        let shops = shops.as_array().unwrap().iter();
        let shop = shops.clone().find(|it| it["id"] == t.retail).unwrap();
        shop["returns_without_voucher"].clone()
    };

    assert_eq!(open().await, false);
    refused("forbidden", loose(Value::Null, 1_000)).await;

    switch(Some(true)).await;
    assert_eq!(open().await, true);
    let answer = t
        .ok("POST", "/returns", &staff, loose(Value::Null, 1_000))
        .await;
    assert_eq!(answer["refund_cents"], 2_000);
    t.ok("POST", "/returns", &staff, loose(json!(customer), 900))
        .await;
    // No more than the price list asks.
    refused("price_not_allowed", loose(Value::Null, 1_001)).await;

    // An app that does not know the switch leaves it alone.
    switch(None).await;
    assert_eq!(open().await, true);

    // Whoever may take nothing back can't do it this way either.
    t.trust("a", t.retail, &["sell"]).await;
    refused("forbidden", loose(Value::Null, 1_000)).await;
    t.trust("a", t.retail, &["sell", "take_returns"]).await;

    // An older sale still needs the right of its own.
    let sale = json!({ "paid_cents": 1_000, "lines": [{ "product_id": pen, "qty": 1 }] });
    let sale = t.ok("POST", "/sales", &staff, sale).await;
    let line = &t
        .ok(
            "GET",
            &format!("/sales/{}", sale["id"]),
            &staff,
            Value::Null,
        )
        .await["lines"][0]["id"];
    let back = json!({ "sale_id": sale["id"], "lines": [{ "sale_line_id": line, "qty": 1 }] });
    t.sql("UPDATE sales SET business_date = business_date - 1");
    refused("not_found", back).await;

    switch(Some(false)).await;
    refused("forbidden", loose(Value::Null, 1_000)).await;
    t.trust("a", t.retail, &["take_old_returns"]).await;
    t.ok("POST", "/returns", &staff, loose(Value::Null, 1_000))
        .await;

    let told = t
        .ok(
            "GET",
            "/activity?unusual=without_voucher",
            &t.owner,
            Value::Null,
        )
        .await;
    let told = told.as_array().unwrap();
    let facts: Vec<_> = told
        .iter()
        .map(|line| {
            assert_eq!(line["kind"], "return");
            assert_eq!(line["username"], "a");
            let named = !line["about"].is_null();
            (line["amount_cents"].as_i64().unwrap(), named)
        })
        .collect();
    assert_eq!(facts, [(2_000, false), (1_800, true), (2_000, false)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_return_that_waited_while_the_owner_switched_it_off_is_refused() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    t.sql("UPDATE shops SET returns_without_voucher = true");
    t.db.run(&format!(
        "BEGIN; SELECT 1 FROM customers WHERE id = {customer} FOR UPDATE"
    ));
    let loose = json!({ "customer_id": customer,
                        "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 1_000 }] });
    tokio::join!(
        t.refused("POST", "/returns", &staff, loose, "forbidden"),
        async {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            t.db.run("UPDATE shops SET returns_without_voucher = false; COMMIT");
        }
    );
    assert_eq!(t.number("SELECT COUNT(*) FROM sale_returns"), 0);
}

#[tokio::test]
async fn a_mistyped_receipt_can_be_voided_by_the_owner() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 10, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let sale = t
        .ok(
            "POST",
            "/sales",
            &staff,
            json!({ "customer_id": customer, "paid_cents": 0, "due_cents": 5_000,
            "lines": [{ "product_id": pen, "qty": 5 }] }),
        )
        .await["id"]
        .clone();
    t.ok(
        "POST",
        &format!("/sales/{sale}/receipts"),
        &staff,
        json!({ "amount_cents": 5_000 }),
    )
    .await;
    let reason = json!({ "reason": "extra zero" });
    t.refused(
        "POST",
        "/receipts/1/void",
        &staff,
        reason.clone(),
        "forbidden",
    )
    .await;
    t.ok("POST", "/receipts/1/void", &t.owner, reason.clone())
        .await;
    t.refused(
        "POST",
        "/receipts/1/void",
        &t.owner,
        reason.clone(),
        "already_voided",
    )
    .await;
    assert_eq!(
        t.ok("GET", &format!("/sales/{sale}"), &staff, Value::Null)
            .await["due_cents"],
        5_000
    );
    assert_eq!(
        t.ok("GET", &t.today(), &t.owner, Value::Null).await["received_cents"],
        0
    );

    t.ok(
        "POST",
        &format!("/sales/{sale}/receipts"),
        &staff,
        json!({ "amount_cents": 5_000 }),
    )
    .await;
    let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": 1, "qty": 1 }] });
    assert_eq!(
        t.ok("POST", "/returns", &staff, back).await["refund_cents"],
        1_000
    );
    // The money was given back, but it never came in. So all of the sale is owed again.
    t.ok("POST", "/receipts/2/void", &t.owner, reason.clone())
        .await;
    assert_eq!(
        t.ok("GET", &format!("/sales/{sale}"), &staff, Value::Null)
            .await["due_cents"],
        5_000
    );

    let cash = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 1_000 });
    t.ok("POST", "/sales", &staff, cash).await;
    t.refused(
        "POST",
        "/receipts/3/void",
        &t.owner,
        reason,
        "credit_needs_customer",
    )
    .await;
    assert_eq!(ops::check(&t.db.address).unwrap(), Vec::<String>::new());
}

/// Sells `qty` of a product on credit, on a day so many days ago. Gives the sale's id.
async fn on_credit(t: &Shops, who: &str, customer: i64, product: i64, qty: i64, ago: i64) -> i64 {
    let sale = json!({ "customer_id": customer, "paid_cents": 0, "due_cents": qty * 1_000,
                       "lines": [{ "product_id": product, "qty": qty }] });
    let id = t.ok("POST", "/sales", who, sale).await["id"]
        .as_i64()
        .unwrap();
    t.sql(&format!(
        "UPDATE sales SET business_date = business_date - {ago} WHERE id = {id}"
    ));
    id
}

/// Moves the daily totals to where `on_credit` put the sales.
fn settle_days(t: &Shops) {
    t.sql(
        "UPDATE day_totals SET vouchers = 0, sales_cents = 0, due_cents = 0, paid_cents = 0;
         INSERT INTO day_totals (shop_id, business_date, vouchers, sales_cents, due_cents, paid_cents)
         SELECT shop_id, business_date, COUNT(*), SUM(total_cents),
                SUM(total_cents - paid_cents - credited_cents), SUM(paid_cents)
         FROM sales GROUP BY 1, 2
         ON CONFLICT (shop_id, business_date) DO UPDATE SET vouchers = excluded.vouchers,
             sales_cents = excluded.sales_cents, due_cents = excluded.due_cents,
             paid_cents = excluded.paid_cents",
    );
}

fn dues(t: &Shops) -> Vec<i64> {
    let sql = "SELECT total_cents - paid_cents - credited_cents FROM sales ORDER BY id";
    t.db.query(sql, |row| row.get(0))
}

#[tokio::test]
async fn one_payment_clears_the_oldest_sales_first() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let other = t.party("customers", "09222222").await;
    // Entered in another order than the days they were made on.
    let newest = on_credit(&t, &staff, customer, pen, 3, 0).await;
    let oldest = on_credit(&t, &staff, customer, pen, 2, 2).await;
    let middle = on_credit(&t, &staff, customer, pen, 4, 1).await;
    on_credit(&t, &staff, other, pen, 5, 3).await;
    settle_days(&t);

    let unpaid = format!("/customers/{customer}/unpaid");
    let order: Vec<Value> = t
        .ok("GET", &unpaid, &staff, Value::Null)
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].clone())
        .collect();
    assert_eq!(order, [oldest, middle, newest]);

    let pay = format!("/customers/{customer}/receipts");
    let money = |amount: i64, seen: i64| json!({ "amount_cents": amount, "seen_due_cents": seen });
    for (amount, seen, code) in [
        (0, 9_000, "invalid_amount"),
        (100, 8_999, "due_changed"),
        (9_001, 9_000, "paid_more_than_due"),
    ] {
        t.refused("POST", &pay, &staff, money(amount, seen), code)
            .await;
    }
    let nobody = money(1, 0);
    t.refused(
        "POST",
        "/customers/99/receipts",
        &staff,
        nobody,
        "not_found",
    )
    .await;
    let paid = t.ok("POST", &pay, &staff, money(4_500, 9_000)).await;
    assert_eq!(paid["due_cents"], 4_500);
    let parts = |of: &Value, field: &str| -> Vec<i64> {
        let rows = of.as_array().unwrap().iter();
        rows.map(|row| row[field].as_i64().unwrap()).collect()
    };
    assert_eq!(parts(&paid["sales"], "sale_id"), [oldest, middle]);
    assert_eq!(parts(&paid["sales"], "amount_cents"), [2_000, 2_500]);
    assert_eq!(parts(&paid["sales"], "due_cents"), [0, 1_500]);
    assert_eq!(dues(&t), [3_000, 0, 1_500, 5_000]);

    // One receipt, found by the number of any sale it paid.
    let number = t
        .ok("GET", &format!("/sales/{middle}"), &t.owner, Value::Null)
        .await["number"]
        .clone();
    let path = format!("/receipts?q={}", number.as_str().unwrap());
    let receipts = t.ok("GET", &path, &staff, Value::Null).await;
    assert_eq!(receipts.as_array().unwrap().len(), 1);
    assert_eq!(receipts[0]["amount_cents"], 4_500);
    assert_eq!(receipts[0]["number"], paid["number"]);
    assert_eq!(receipts[0]["customer"], "Someone");
    assert_eq!(parts(&receipts[0]["sales"], "sale_id"), [oldest, middle]);
    let shown = t
        .ok("GET", &format!("/sales/{middle}"), &t.owner, Value::Null)
        .await;
    assert_eq!(shown["payments"][0]["amount_cents"], 2_500);
    assert_eq!(shown["payments"][0]["receipt_cents"], 4_500);

    // A bank statement shows one amount for it, so it is compared as one.
    let bank = json!({ "name": "Bank", "active": true });
    let bank = t.ok("POST", "/payment-methods", &t.owner, bank).await["id"].clone();
    t.sql(&format!("UPDATE receipts SET method_id = {bank}"));
    let day = format!("/bank-day?method_id={bank}");
    let day = t.ok("GET", &day, &t.owner, Value::Null).await;
    assert_eq!(day["payments"].as_array().unwrap().len(), 1);
    assert_eq!(day["payments"][0]["amount_cents"], 4_500);
    assert_eq!(day["payments"][0]["customer"], "Someone");
    let sales = day["payments"][0]["sale"].as_str().unwrap();
    assert!(sales.contains(number.as_str().unwrap()));

    // Staff who may not see debts do not learn that it paid for others too.
    let teller = t.staff("teller", &[t.retail], false).await;
    t.trust("teller", t.retail, &["see_all_vouchers"]).await;
    let shown = t
        .ok("GET", &format!("/sales/{newest}"), &teller, Value::Null)
        .await;
    assert_eq!(shown.get("credits"), None);

    // Undone as a whole.
    let void = format!("/receipts/{}/void", paid["id"]);
    let reason = json!({ "reason": "wrong customer" });
    t.ok("POST", &void, &t.owner, reason.clone()).await;
    assert_eq!(dues(&t), [3_000, 2_000, 4_000, 5_000]);
    t.refused("POST", &void, &t.owner, reason, "already_voided")
        .await;
    assert_adds_up(&t);

    // Paying the exact balance clears every sale once, even if the reply is lost.
    let settle = || t.send("POST", &pay, &staff, "settle-all", money(9_000, 9_000));
    let (status, receipt) = settle().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receipt["due_cents"], 0);
    assert_eq!(
        parts(&receipt["sales"], "amount_cents"),
        [2_000, 4_000, 3_000]
    );
    assert_eq!(settle().await, (status, receipt));
    assert_eq!(dues(&t), [0, 0, 0, 5_000]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn goods_that_come_back_clear_the_oldest_debt() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let rights = ["sell", "take_returns", "take_old_returns"];
    t.trust("a", t.retail, &rights).await;
    let customer = t.party("customers", "09111111").await;
    let oldest = on_credit(&t, &staff, customer, pen, 2, 2).await;
    let newest = on_credit(&t, &staff, customer, pen, 4, 0).await;
    let paid = json!({ "customer_id": customer, "paid_cents": 3_000,
                       "lines": [{ "product_id": pen, "qty": 3 }] });
    let paid = t.ok("POST", "/sales", &staff, paid).await["id"].clone();
    settle_days(&t);

    // From the newest voucher, off the oldest one.
    let back = |sale: &Value, line: i64, qty: i64| json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": qty }] });
    let answer = t.ok("POST", "/returns", &staff, back(&json!(newest), 2, 1));
    assert_eq!(answer.await["refund_cents"], 0);
    assert_eq!(dues(&t), [1_000, 4_000, 0]);
    // The counter knows how much is owed, but not for what.
    let due = format!("/customers/{customer}/due");
    let due = t.ok("GET", &due, &staff, Value::Null).await;
    assert_eq!(due, json!({ "due_cents": 5_000, "ahead_cents": 0 }));
    let mut wrong = back(&paid, 3, 3);
    wrong["seen_refund_cents"] = json!(3_000);
    let now = t
        .refused("POST", "/returns", &staff, wrong, "refund_changed")
        .await;
    assert_eq!(now["seen_refund_cents"], 0);
    // Goods that were paid for clear what is owed for others.
    let answer = t.ok("POST", "/returns", &staff, back(&paid, 3, 3)).await;
    assert_eq!(answer["refund_cents"], 0);
    assert_eq!(dues(&t), [0, 2_000, 0]);
    let path = format!("/returns/{}", answer["id"]);
    let shown = t.ok("GET", &path, &t.owner, Value::Null).await;
    let credits: Vec<_> = shown["credits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["sale_id"].clone(), row["amount_cents"].clone()))
        .collect();
    assert_eq!(
        credits,
        [(json!(oldest), json!(1_000)), (json!(newest), json!(2_000))]
    );
    let shown = t.ok("GET", &path, &staff, Value::Null).await;
    assert_eq!(shown.get("credits"), None);
    // Without a voucher too. What nothing is owed for goes back in money.
    let loose = json!({ "customer_id": customer,
                        "seen_refund_cents": 1_000,
                        "lines": [{ "product_id": pen, "qty": 3, "unit_price_cents": 1_000 }] });
    let answer = t.ok("POST", "/returns", &staff, loose).await;
    assert_eq!(answer["refund_cents"], 1_000);
    assert_eq!(answer.get("credits"), None);
    assert_eq!(dues(&t), [0, 0, 0]);
    let shown = t
        .ok("GET", &format!("/sales/{newest}"), &t.owner, Value::Null)
        .await;
    assert_eq!(shown["credits"].as_array().unwrap().len(), 2);
    assert_eq!(
        [
            &shown["paid_cents"],
            &shown["credited_cents"],
            &shown["returned_cents"]
        ],
        [0, 4_000, 1_000]
    );
    // Somebody who is not a customer gets all of it in money.
    let walk_in = json!({ "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 900 }] });
    let answer = t.ok("POST", "/returns", &staff, walk_in).await;
    assert_eq!(answer["refund_cents"], 900);
    assert_adds_up(&t);
}

#[tokio::test]
async fn mending_a_sale_of_today_leaves_the_other_debts_alone() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let wallet = json!({ "name": "Wallet" });
    let wallet = t.ok("POST", "/payment-methods", &t.owner, wallet).await["id"].clone();
    on_credit(&t, &staff, customer, pen, 2, 1).await;
    settle_days(&t);
    let sell = |customer: Value, paid: i64, due: i64| {
        json!({ "customer_id": customer, "paid_cents": paid, "due_cents": due,
                "lines": [{ "product_id": pen, "qty": 5 }] })
    };
    let mut sales = Vec::new();
    for sale in [
        sell(json!(customer), 5_000, 0),
        sell(json!(customer), 3_000, 2_000),
        sell(Value::Null, 5_000, 0),
    ] {
        sales.push(t.ok("POST", "/sales", &staff, sale).await["id"].clone());
    }
    let back = |sale: usize, qty: i64, refund: i64| {
        json!({ "sale_id": sales[sale], "only_this_sale": true, "seen_refund_cents": refund,
                "lines": [{ "sale_line_id": sale + 2, "qty": qty }] })
    };

    // Paid in full: all of it goes back, with the method of the request, though more is owed.
    let now = t
        .refused(
            "POST",
            "/returns",
            &staff,
            back(0, 5, 3_000),
            "refund_changed",
        )
        .await;
    assert_eq!(now, json!({ "seen_refund_cents": 5_000 }));
    let mut whole = back(0, 5, 5_000);
    whole["refund_method_id"] = wallet;
    whole["lines"][0]["seen_returned_qty"] = json!(0);
    let (status, answer) = t
        .send("POST", "/returns", &staff, "mend-once", whole.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let again = t.send("POST", "/returns", &staff, "mend-once", whole).await;
    assert_eq!(again, (status, answer.clone()));
    assert_eq!(answer["refund_cents"], 5_000);
    assert_eq!(dues(&t), [2_000, 0, 2_000, 0]);
    let path = format!("/returns/{}", answer["id"]);
    let shown = t.ok("GET", &path, &t.owner, Value::Null).await;
    assert_eq!(
        [&shown["refund_method"], &shown["credits"]],
        [&json!("Wallet"), &json!([])]
    );

    // Paid in part, and brought back in two parts: first off its own debt, the rest in money.
    let answer = t.ok("POST", "/returns", &staff, back(1, 1, 0)).await;
    assert_eq!(answer["refund_cents"], 0);
    assert_eq!(dues(&t), [2_000, 0, 1_000, 0]);
    let answer = t.ok("POST", "/returns", &staff, back(1, 4, 3_000)).await;
    assert_eq!(answer["refund_cents"], 3_000);
    assert_eq!(dues(&t), [2_000, 0, 0, 0]);
    let path = format!("/returns/{}", answer["id"]);
    let shown = t.ok("GET", &path, &t.owner, Value::Null).await;
    let credits = shown["credits"].as_array().unwrap();
    assert_eq!(credits.len(), 1);
    assert_eq!(
        [&credits[0]["sale_id"], &credits[0]["amount_cents"]],
        [&sales[1], &json!(1_000)]
    );

    // Somebody who is not a customer.
    let answer = t.ok("POST", "/returns", &staff, back(2, 5, 5_000)).await;
    assert_eq!(answer["refund_cents"], 5_000);
    // No sale gave back more than was paid for it.
    let more = "SELECT COUNT(*) FROM sales s WHERE paid_cents <
                    (SELECT SUM(refund_cents) FROM sale_returns WHERE sale_id = s.id)";
    assert_eq!(t.number(more), 0);
    let today = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(today["net_sales_cents"], 0);
    assert_eq!(today["received_cents"], 13_000);
    assert_eq!(today["refunded_cents"], 13_000);
    let did = t
        .ok("GET", "/activity?kind=return", &t.owner, Value::Null)
        .await;
    assert_eq!(did.as_array().unwrap().len(), 4, "{did}");
    assert_adds_up(&t);

    // The payment of the mended sale never came: the customer owes what was handed out for it.
    let receipt = t.number(&format!(
        "SELECT receipt_id FROM receipt_parts WHERE sale_id = {}",
        sales[1]
    ));
    let void = format!("/receipts/{receipt}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "never came" }))
        .await;
    assert_eq!(dues(&t), [2_000, 0, 3_000, 0]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn only_a_known_sale_of_today_is_mended() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.retail], false).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let customer = t.party("customers", "09111111").await;
    let sale = on_credit(&t, &staff, customer, pen, 5, 0).await;
    let back = |only: bool| {
        json!({ "sale_id": sale, "only_this_sale": only,
                "lines": [{ "sale_line_id": 1, "qty": 1 }] })
    };
    let loose = |only: bool| {
        json!({ "customer_id": customer, "only_this_sale": only,
                "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 1_000 }] })
    };
    t.refused("POST", "/returns", &here, loose(true), "invalid_request")
        .await;
    t.ok("POST", "/returns", &here, loose(false)).await;
    t.ok("POST", "/returns", &bob, back(true)).await;
    assert_eq!(dues(&t), [3_000]);
    // Trying amounts on a colleague's sale counts as looking it up.
    let mut guess = back(true);
    guess["seen_refund_cents"] = json!(1);
    for _ in 0..30 {
        t.refused("POST", "/returns", &bob, guess.clone(), "refund_changed")
            .await;
    }
    t.refused("POST", "/returns", &bob, guess, "too_many_lookups")
        .await;

    t.sql("UPDATE sales SET business_date = business_date - 1");
    settle_days(&t);
    t.trust("a", t.retail, &["take_returns", "take_old_returns"])
        .await;
    for who in [&staff, &here] {
        t.refused("POST", "/returns", who, back(true), "too_late")
            .await;
        t.ok("POST", "/returns", who, back(false)).await;
    }
    assert_adds_up(&t);
}

#[tokio::test]
async fn debts_from_before_are_cleared_first_and_count_in_no_day() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let rights = ["sell", "take_returns", "take_old_returns", "collect_debts"];
    t.trust("a", t.retail, &rights).await;
    let customer = t.party("customers", "09111111").await;
    on_credit(&t, &staff, customer, pen, 2, 2).await;
    settle_days(&t);
    let earned = format!("/reports/sales-profit?shop_id={}&from=2020-01-01", t.retail);
    let day = t.ok("GET", &t.today(), &t.owner, Value::Null).await;

    let old = |number: &str, date: &str, due: i64| json!({ "customer_id": customer, "number": number, "date": date, "due_cents": due });
    let all = |debts: Value| json!({ "shop_id": t.retail, "debts": debts });
    let two = all(json!([
        old("B 7", "2024-05-02", 3_000),
        old("b6", "2024-05-01", 500)
    ]));
    t.refused("POST", "/old-debts", &staff, two.clone(), "forbidden")
        .await;
    let ids = t.ok("POST", "/old-debts", &t.owner, two).await["ids"].take();
    for (wrong, why) in [
        (json!([]), "invalid_request"),
        (json!([old(" ", "2024-05-01", 5)]), "invalid_number"),
        (json!([old("X", "2024-13-01", 5)]), "invalid_date"),
        (json!([old("X", "2999-01-01", 5)]), "invalid_date"),
        (json!([old("X", "0000-05-01", 5)]), "invalid_date"),
        (json!([old("X", "2024-05-01", 0)]), "invalid_amount"),
        (
            json!([old("x", "2024-05-01", 5), old("X", "2024-05-01", 5)]),
            "same_number_twice",
        ),
        (
            json!([old("X", "2024-05-01", 5), old("B6", "2024-05-01", 5)]),
            "already_exists",
        ),
        (
            json!([{ "customer_id": 99, "number": "X", "date": "2024-05-01", "due_cents": 5 }]),
            "unknown_reference",
        ),
    ] {
        t.refused("POST", "/old-debts", &t.owner, all(wrong), why)
            .await;
    }
    assert_eq!(t.number("SELECT COUNT(*) FROM sales WHERE old_debt"), 2);
    assert_eq!(t.ok("GET", &t.today(), &t.owner, Value::Null).await, day);
    let profit = t.ok("GET", &earned, &t.owner, Value::Null).await;
    assert_eq!(profit["vouchers"].as_array().unwrap().len(), 1);
    assert_adds_up(&t);

    // An amount that was copied wrong. Whoever looked before that is told.
    let path = format!("/old-debts/{}/correct", ids[0]);
    let right = json!({ "due_cents": 2_000, "seen_due_cents": 3_000 });
    t.ok("POST", &path, &t.owner, right.clone()).await;
    t.refused("POST", &path, &t.owner, right, "due_changed")
        .await;
    let pay = format!("/customers/{customer}/receipts");
    let stale = json!({ "amount_cents": 1_000, "seen_due_cents": 5_500 });
    t.refused("POST", &pay, &staff, stale, "due_changed").await;

    // The oldest of all first, and a return clears the next.
    let paid = json!({ "amount_cents": 1_000, "seen_due_cents": 4_500 });
    let paid = t.ok("POST", &pay, &staff, paid).await;
    let numbers: Vec<_> = (paid["sales"].as_array().unwrap().iter())
        .map(|sale| sale["number"].clone())
        .collect();
    assert_eq!(numbers, ["OLD B6", "OLD B 7"]);
    let back = json!({ "sale_id": 1, "lines": [{ "sale_line_id": 1, "qty": 1 }] });
    let back = t.ok("POST", "/returns", &staff, back).await;
    assert_eq!(back["refund_cents"], 0);
    assert_eq!(dues(&t), [2_000, 500, 0]);
    let shown = t.ok("GET", "/old-debts", &t.owner, Value::Null).await;
    assert_eq!(shown[1]["due_cents"], 500);
    let changes = shown[1]["changes"].as_array().unwrap().iter();
    let changes = changes.map(|it| [it["due_before_cents"].clone(), it["due_cents"].clone()]);
    assert_eq!(changes.collect::<Vec<_>>(), [[0, 3_000], [3_000, 2_000]]);
    let shown = t
        .ok("GET", &format!("/sales/{}", ids[0]), &t.owner, Value::Null)
        .await;
    assert_eq!(
        [&shown["old_debt"], &shown["lines"]],
        [&json!(true), &json!([])]
    );
    assert_adds_up(&t);
}

#[tokio::test]
async fn an_old_debt_batch_of_five_hundred_is_posted_once() {
    let t = Shops::open().await;
    let supplier = t.party("suppliers", "09222222").await;
    let path = "/old-supplier-debts";
    let batch = |count: usize| {
        let debts: Vec<_> = (1..=count)
            .map(|n| {
                json!({ "supplier_id": supplier, "number": format!("B{n}"),
                             "date": "2024-05-01", "due_cents": 100 })
            })
            .collect();
        json!({ "shop_id": t.retail, "debts": debts })
    };
    t.refused("POST", path, &t.owner, batch(501), "invalid_request")
        .await;
    let post = |body| t.send("POST", path, &t.owner, "debt-batch-1", body);
    let (status, saved) = post(batch(500)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["ids"].as_array().unwrap().len(), 500);
    assert_eq!(post(batch(500)).await, (status, saved));
    let (status, changed) = post(batch(499)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(changed["error"], "idempotency_key_reused");
    let owed = t
        .ok(
            "GET",
            "/parties/suppliers?owing=true",
            &t.owner,
            Value::Null,
        )
        .await;
    assert_eq!(owed[0]["due_cents"], 50_000);
}

#[tokio::test]
async fn an_old_debt_to_a_supplier_is_a_purchase_without_goods() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let rights = [
        "purchase",
        "correct_purchases",
        "pay_suppliers",
        "see_costs",
        "fix_recent_vouchers",
    ];
    t.trust("a", t.retail, &rights).await;
    let supplier = t.party("suppliers", "09222222").await;
    let buy = |qty: i64, replaces: Value| {
        json!({ "supplier_id": supplier, "paid_cents": 0, "replaces_id": replaces, "reason": "typo",
                "lines": [{ "product_id": pen, "qty": qty, "unit_price_cents": 100 }] })
    };
    let back = |qty: i64| {
        json!({ "supplier_id": supplier,
                "lines": [{ "product_id": pen, "qty": qty, "unit_price_cents": 100 }] })
    };
    // The supplier still has to give something for goods that went back.
    let returned = t.ok("POST", "/purchase-returns", &staff, back(4)).await;
    assert_eq!(returned["open_cents"], 400);
    let day = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    let stock = t.number("SELECT SUM(value_cents)::BIGINT FROM stock");

    let old = |number: &str, date: &str, due: i64| json!({ "supplier_id": supplier, "number": number, "date": date, "due_cents": due });
    let all = |debts: Value| json!({ "shop_id": t.retail, "debts": debts });
    let two = all(json!([
        old("B 7", "2024-05-02", 3_000),
        old("b6", "2024-05-01", 500)
    ]));
    let route = "/old-supplier-debts";
    t.refused("POST", route, &staff, two.clone(), "forbidden")
        .await;
    let ids = t.ok("POST", route, &t.owner, two).await["ids"].take();
    let whose = json!({ "customer_id": 1, "number": "X", "date": "2024-05-01", "due_cents": 5 });
    let nobody = json!({ "supplier_id": 99, "number": "X", "date": "2024-05-01", "due_cents": 5 });
    for (wrong, why) in [
        (json!([whose]), "invalid_request"),
        (json!([nobody]), "unknown_reference"),
        (json!([old("X", "2999-01-01", 5)]), "invalid_date"),
        (
            json!([old("X", "2024-05-01", 5), old("B6", "2024-05-01", 5)]),
            "already_exists",
        ),
    ] {
        t.refused("POST", route, &t.owner, all(wrong), why).await;
    }
    // No day, stock or seller has it. The return took its 400 off the oldest.
    assert_eq!(t.ok("GET", &t.today(), &t.owner, Value::Null).await, day);
    assert_eq!(
        t.number("SELECT SUM(value_cents)::BIGINT FROM stock"),
        stock
    );
    assert_eq!(t.number("SELECT COUNT(*) FROM sold_by"), 0);
    let shown = t.ok("GET", route, &t.owner, Value::Null).await;
    assert_eq!(
        [&shown[0]["number"], &shown[1]["number"]],
        ["OLD B6", "OLD B 7"]
    );
    assert_eq!(
        [&shown[0]["due_cents"], &shown[1]["due_cents"]],
        [100, 3_000]
    );
    assert_adds_up(&t);

    // What was bought here is newer, so it comes last.
    let bought = t
        .ok("POST", "/purchases", &staff, buy(3, Value::Null))
        .await;
    let unpaid = format!("/suppliers/{supplier}/unpaid");
    let dues = async || {
        let list = t.ok("GET", &unpaid, &staff, Value::Null).await;
        let list = list.as_array().unwrap().iter();
        list.map(|it| it["due_cents"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(dues().await, [100, 3_000, 300]);
    let returned = t.ok("POST", "/purchase-returns", &staff, back(2)).await;
    assert_eq!(
        [&returned["credited_cents"], &returned["open_cents"]],
        [200, 0]
    );
    assert_eq!(dues().await, [2_900, 300]);
    let old_one = format!("/purchases/{}", ids[0]);
    let pay = format!("{old_one}/payments");
    let paid = json!({ "amount_cents": 900, "seen_due_cents": 2_900 });
    assert_eq!(t.ok("POST", &pay, &staff, paid).await["due_cents"], 2_000);
    let owed = t
        .ok("GET", "/reports/supplier-debts", &t.owner, Value::Null)
        .await;
    assert_eq!([&owed[0]["due_cents"], &owed[0]["vouchers"]], [2_300, 2]);
    assert_eq!(owed[0]["oldest"], "2024-05-02");

    // It has no goods that could be undone, replaced, sent back or have arrived.
    let why = json!({ "reason": "typo" });
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let void = format!("{old_one}/void");
    let instead = buy(1, ids[0].clone());
    for (who, answer) in [(&here, "old_debt"), (&staff, "too_late")] {
        t.refused("POST", &void, who, why.clone(), answer).await;
        t.refused("POST", "/purchases", who, instead.clone(), answer)
            .await;
    }
    let mut from = back(1);
    from["purchase_id"] = ids[0].clone();
    t.refused(
        "POST",
        "/purchase-returns",
        &here,
        from,
        "purchase_or_product",
    )
    .await;
    let came = json!({ "supplier_id": supplier });
    let came = t.ok("POST", "/arrivals", &here, came).await;
    let came = format!("/arrivals/{}/purchase", came["id"]);
    let entered = json!({ "purchase_id": ids[0] });
    t.refused("PUT", &came, &here, entered, "unknown_reference")
        .await;
    let shown = t.ok("GET", &old_one, &t.owner, Value::Null).await;
    assert_eq!(
        [
            &shown["old_debt"],
            &shown["lines"],
            &shown["credited_cents"]
        ],
        [&json!(true), &json!([]), &json!(100)]
    );
    let new_one = format!("/purchases/{}", bought["id"]);
    let new_one = t.ok("GET", &new_one, &t.owner, Value::Null).await;
    assert_eq!(new_one["old_debt"], false);

    // Too much was copied. What was paid for it stays.
    let correct = format!("{route}/{}/correct", ids[0]);
    let change = |to: i64, seen: i64| json!({ "goods_cents": to, "seen_goods_cents": seen });
    let paid = t
        .refused(
            "POST",
            &correct,
            &t.owner,
            change(899, 3_000),
            "less_than_paid",
        )
        .await;
    assert_eq!(paid["paid_cents"], 900);
    let less = t.ok("POST", &correct, &t.owner, change(1_000, 3_000)).await;
    assert_eq!([&less["credited_cents"], &less["due_cents"]], [100, 0]);
    let now = t
        .refused(
            "POST",
            &correct,
            &t.owner,
            change(1_000, 3_000),
            "due_changed",
        )
        .await;
    assert_eq!(now["seen_goods_cents"], 1_000);
    assert_eq!(dues().await, [300]);
    // A payment that is undone is owed again, and an ordinary purchase is no old debt.
    let payments = t.ok("GET", "/supplier-payments", &staff, Value::Null).await;
    let void = format!("/supplier-payments/{}/void", payments[0]["id"]);
    t.ok("POST", &void, &t.owner, why).await;
    assert_eq!(dues().await, [900, 300]);
    let path = format!("{route}/{}/correct", bought["id"]);
    t.refused("POST", &path, &t.owner, change(0, 300), "not_found")
        .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_wrong_debt_to_a_supplier_does_not_keep_what_the_supplier_owes() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let supplier = t.party("suppliers", "09222222").await;
    let back = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 4, "unit_price_cents": 100 }] });
    let back = t.ok("POST", "/purchase-returns", &here, back).await;
    let debt = |number: &str, day: &str, due: i64| json!({ "supplier_id": supplier, "number": number, "date": day, "due_cents": due });
    let route = "/old-supplier-debts";
    let wrong = json!({ "shop_id": t.retail, "debts": [debt("WRONG", "2024-01-01", 1_000)] });
    let wrong = t.ok("POST", route, &t.owner, wrong).await["ids"][0].clone();
    let correct = format!("{route}/{wrong}/correct");
    let change = |to: i64, seen: i64| json!({ "goods_cents": to, "seen_goods_cents": seen });
    let books = || {
        ["due", "open"].map(|what| {
            t.number(match what {
                "due" => {
                    "SELECT SUM(goods_cents - paid_cents - credited_cents)::BIGINT FROM purchases"
                }
                _ => "SELECT total_cents - credited_cents FROM purchase_returns",
            })
        })
    };
    assert_eq!(books(), [600, 0]);
    // It was only 300, so the supplier still owes 100. Then it turns out not to exist at all.
    let less = t.ok("POST", &correct, &t.owner, change(300, 1_000)).await;
    assert_eq!([&less["credited_cents"], &less["due_cents"]], [300, 0]);
    assert_eq!(books(), [0, 100]);
    t.ok("POST", &correct, &t.owner, change(0, 300)).await;
    assert_eq!(books(), [0, 400]);
    assert_adds_up(&t);
    // A second click, or somebody who looked before that, adds nothing more.
    t.ok("POST", &correct, &t.owner, change(350, 0)).await;
    t.refused("POST", &correct, &t.owner, change(350, 0), "due_changed")
        .await;
    assert_eq!(books(), [0, 50]);
    // A real one that is newer gets what the wrong one had.
    let real = json!({ "shop_id": t.retail, "debts": [debt("REAL", "2024-01-02", 500)] });
    t.ok("POST", route, &t.owner, real).await;
    assert_eq!(books(), [450, 0]);
    t.ok("POST", &correct, &t.owner, change(0, 350)).await;
    assert_eq!(books(), [100, 0]);
    let void = format!("/purchase-returns/{}/void", back["id"]);
    t.ok("POST", &void, &t.owner, json!({ "reason": "typo" }))
        .await;
    assert_eq!(books(), [500, 400]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_debt_that_was_corrected_and_paid_is_not_corrected_again() {
    let t = Shops::open().await;
    let customer = t.party("customers", "09111111").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let one = json!({ "shop_id": t.retail, "debts": [
        { "customer_id": customer, "number": "V1", "date": "2024-01-01", "due_cents": 500 }] });
    let id = t.ok("POST", "/old-debts", &t.owner, one).await["ids"][0].clone();
    let correct = format!("/old-debts/{id}/correct");
    let change = |to: i64, seen: i64, total: i64| json!({ "due_cents": to, "seen_due_cents": seen, "seen_total_cents": total });
    t.ok("POST", &correct, &t.owner, change(0, 500, 500)).await;
    t.ok("POST", &correct, &t.owner, change(1_000, 0, 0)).await;
    let pay = json!({ "amount_cents": 1_000, "seen_due_cents": 1_000 });
    t.ok(
        "POST",
        &format!("/customers/{customer}/receipts"),
        &here,
        pay,
    )
    .await;
    let now = t
        .refused(
            "POST",
            &correct,
            &t.owner,
            change(1_000, 0, 0),
            "due_changed",
        )
        .await;
    assert_eq!(now["seen_total_cents"], 1_000);
    assert_adds_up(&t);
}

#[tokio::test]
async fn trying_refunds_does_not_show_what_a_customer_owes() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.retail], false).await;
    t.trust("bob", t.retail, &["take_returns", "take_old_returns"])
        .await;
    let customer = t.party("customers", "09111111").await;
    on_credit(&t, &ann, customer, pen, 7, 0).await;
    let due = format!("/customers/{customer}/due");
    for _ in 0..30 {
        t.ok("GET", &due, &bob, Value::Null).await;
    }
    // Neither a right nor a wrong guess says anything more.
    for qty in [5, 9] {
        let guess = json!({ "customer_id": customer, "seen_refund_cents": 0, "refund_method_id": 999,
            "lines": [{ "product_id": pen, "qty": qty, "unit_price_cents": 1_000 }] });
        t.refused("POST", "/returns", &bob, guess, "too_many_lookups")
            .await;
    }
}

#[tokio::test]
async fn a_shop_that_takes_payments_for_all_clears_debts_of_all() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000, "2": 1_000 })).await;
    t.opening(t.retail, pen, 9, 60).await;
    t.opening(t.wholesale, pen, 9, 60).await;
    let [here, there] =
        [t.retail, t.wholesale].map(|shop| t.login("owner", "owner-password", Some(shop)));
    let (here, there) = (here.await, there.await);
    let customer = t.party("customers", "09111111").await;
    on_credit(&t, &there, customer, pen, 2, 1).await;
    on_credit(&t, &here, customer, pen, 1, 0).await;
    settle_days(&t);
    let pay = format!("/customers/{customer}/receipts");
    let too_much = json!({ "amount_cents": 2_000, "seen_due_cents": 1_000 });
    t.refused("POST", &pay, &here, too_much, "paid_more_than_due")
        .await;
    t.sql(&format!(
        "UPDATE shops SET takes_all_payments = true WHERE id = {}",
        t.retail
    ));
    t.ok("POST", &pay, &here, json!({ "amount_cents": 500 }))
        .await;
    assert_eq!(dues(&t), [1_500, 1_000]);
    let back = json!({ "sale_id": 2, "lines": [{ "sale_line_id": 2, "qty": 1 }] });
    t.ok("POST", "/returns", &here, back).await;
    assert_eq!(dues(&t), [500, 1_000]);
    assert_adds_up(&t);
}

/// What a customer has with the shop that `token` works in.
async fn ahead(t: &Shops, token: &str, customer: i64) -> i64 {
    let path = format!("/customers/{customer}/ahead");
    let found = t.ok("GET", &path, token, Value::Null).await;
    let sum: i64 = (found["moves"].as_array().unwrap().iter())
        .map(|it| it["amount_cents"].as_i64().unwrap())
        .sum();
    assert_eq!(found["ahead_cents"], sum, "{found}");
    sum
}

#[tokio::test]
async fn money_paid_ahead_pays_what_the_customer_buys_next() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    on_credit(&t, &staff, customer, pen, 2, 1).await;
    settle_days(&t);
    let pay = format!("/customers/{customer}/receipts");
    let money = |keep: bool| json!({ "amount_cents": 5_500, "keep_rest": keep });
    t.refused("POST", &pay, &staff, money(false), "paid_more_than_due")
        .await;
    let paid = t.ok("POST", &pay, &staff, money(true)).await;
    assert_eq!(paid["due_cents"], 0);
    assert_eq!(paid["ahead_cents"], 3_500);
    assert_eq!(paid["sales"][0]["amount_cents"], 2_000);
    let listed = t.ok("GET", "/receipts", &staff, Value::Null).await;
    assert_eq!(listed[0]["amount_cents"], 5_500);
    assert_eq!(listed[0]["ahead_cents"], 3_500);
    let due = format!("/customers/{customer}/due");
    let due = t.ok("GET", &due, &staff, Value::Null).await;
    assert_eq!(due, json!({ "due_cents": 0, "ahead_cents": 3_500 }));
    assert_eq!(ahead(&t, &staff, customer).await, 3_500);
    assert_adds_up(&t);

    // Cash now is not touched. What is left to pay comes out of it, as far as it goes.
    let sale = |qty: i64, paid: i64| {
        json!({ "customer_id": customer, "paid_cents": paid, "due_cents": qty * 1_000 - paid,
                "lines": [{ "product_id": pen, "qty": qty }] })
    };
    let cash = t.ok("POST", "/sales", &staff, sale(1, 1_000)).await;
    assert_eq!(cash["from_ahead_cents"], 0);
    let first = t.ok("POST", "/sales", &staff, sale(2, 500)).await;
    assert_eq!(first["from_ahead_cents"], 1_500);
    assert_eq!(first["due_cents"], 0);
    assert_eq!(ahead(&t, &staff, customer).await, 2_000);
    let second = t.ok("POST", "/sales", &staff, sale(3, 0)).await;
    assert_eq!(second["from_ahead_cents"], 2_000);
    assert_eq!(second["due_cents"], 1_000);
    assert_eq!(second["paid_cents"], 0);
    assert_eq!(ahead(&t, &staff, customer).await, 0);
    let path = format!("/sales/{}", second["id"]);
    let shown = t.ok("GET", &path, &staff, Value::Null).await;
    assert_eq!(shown["from_ahead_cents"], 2_000);
    assert_eq!(shown["due_cents"], 1_000);
    let report = format!("/reports/sales-profit?shop_id={}", t.retail);
    let report = t.ok("GET", &report, &t.owner, Value::Null).await;
    let listed = [
        t.ok("GET", "/sales", &staff, Value::Null).await,
        t.ok("GET", "/sales", &t.owner, Value::Null).await,
        t.ok(
            "GET",
            &format!("/sales?customer_id={customer}"),
            &staff,
            Value::Null,
        )
        .await,
        report["vouchers"].clone(),
    ];
    for list in listed {
        let used = |at: usize| list[at]["from_ahead_cents"].clone();
        assert_eq!([used(0), used(1), used(2)], [2_000, 1_500, 0], "{list}");
    }
    assert_adds_up(&t);

    // Without the payment, the newest sales that its rest paid are owed again.
    let day = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    let void = format!("/receipts/{}/void", paid["id"]);
    let why = json!({ "reason": "never paid" });
    t.ok("POST", &void, &t.owner, why).await;
    let owed = "SELECT SUM(total_cents - paid_cents - credited_cents)::BIGINT FROM sales";
    assert_eq!(t.number(owed), 2_000 + 1_500 + 3_000);
    assert_eq!(ahead(&t, &staff, customer).await, 0);
    let after = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    let took = |day: &Value| day["received_cents"].as_i64().unwrap();
    assert_eq!(took(&after), took(&day) - 5_500);
    assert_adds_up(&t);
}

#[tokio::test]
async fn money_paid_ahead_can_be_given_back_but_only_once() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let pay = format!("/customers/{customer}/receipts");
    let money = json!({ "amount_cents": 4_000, "keep_rest": true });
    let paid = t.ok("POST", &pay, &staff, money).await;
    on_credit(&t, &staff, customer, pen, 1, 0).await;
    assert_eq!(ahead(&t, &staff, customer).await, 3_000);

    let back = format!("/customers/{customer}/paybacks");
    let nobody = json!({ "amount_cents": 1, "seen_ahead_cents": 0 });
    t.refused(
        "POST",
        "/customers/99/paybacks",
        &staff,
        nobody,
        "not_found",
    )
    .await;
    let want = |amount: i64, seen: i64| json!({ "amount_cents": amount, "seen_ahead_cents": seen });
    for (amount, seen, code) in [
        (0, 3_000, "invalid_amount"),
        (-5, 3_000, "invalid_amount"),
        (100, 4_000, "ahead_changed"),
        (3_001, 3_000, "more_than_ahead"),
    ] {
        t.refused("POST", &back, &staff, want(amount, seen), code)
            .await;
    }
    let given = t.ok("POST", &back, &staff, want(2_500, 3_000)).await;
    assert_eq!(given["ahead_cents"], 500);
    assert_eq!(given["number"], "A-PB-000001");
    let day = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(day["refunded_cents"], 2_500, "{day}");
    assert_adds_up(&t);

    // The money is gone, so the payment stays.
    let void = format!("/receipts/{}/void", paid["id"]);
    let why = json!({ "reason": "never paid" });
    let (code, answer) = t.call("POST", &void, &t.owner, why.clone()).await;
    assert_eq!(code, 409);
    assert_eq!(answer["error"], "money_given_back");
    assert_eq!(answer["detail"]["missing_cents"], 2_500, "{answer}");
    assert_eq!(ahead(&t, &staff, customer).await, 500);

    // Given back by mistake: take it in again.
    let again = json!({ "amount_cents": 2_500, "keep_rest": true });
    t.ok("POST", &pay, &staff, again).await;
    t.ok("POST", &void, &t.owner, why).await;
    assert_eq!(ahead(&t, &staff, customer).await, 0);
    assert_eq!(dues(&t), [1_000]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn nobody_finds_out_what_everybody_paid_ahead_by_trying_to_give_it_back() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let before = json!({ "shop_id": t.retail, "customer_id": customer, "amount_cents": 700 });
    t.ok("POST", "/old-ahead", &t.owner, before).await;
    let back = format!("/customers/{customer}/paybacks");
    let wrong = [
        (
            json!({ "amount_cents": 1, "seen_ahead_cents": -1 }),
            "ahead_changed",
        ),
        (
            json!({ "amount_cents": 701, "seen_ahead_cents": 700 }),
            "more_than_ahead",
        ),
    ];
    for (body, code) in wrong.iter().cycle().take(30) {
        t.refused("POST", &back, &staff, body.clone(), code).await;
    }
    for (body, _) in &wrong {
        let detail = t.refused("POST", &back, &staff, body.clone(), "too_many_lookups");
        assert_eq!(detail.await, Value::Null);
    }
    assert_eq!(
        t.number("SELECT SUM(amount_cents)::BIGINT FROM customer_ahead"),
        700
    );
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let (body, code) = &wrong[0];
    t.refused("POST", &back, &owner, body.clone(), code).await;
    t.ok("POST", &back, &owner, json!({ "amount_cents": 700 }))
        .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn the_money_of_a_return_can_stay_for_the_next_purchase() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let sale = |qty: i64, paid: i64| {
        json!({ "customer_id": customer, "paid_cents": paid, "due_cents": qty * 1_000 - paid,
                "lines": [{ "product_id": pen, "qty": qty }] })
    };
    let paid = t.ok("POST", "/sales", &staff, sale(6, 6_000)).await;
    let shown = format!("/sales/{}", paid["id"]);
    let line = t.ok("GET", &shown, &staff, Value::Null).await["lines"][0]["id"].clone();
    t.ok("POST", "/sales", &staff, sale(2, 500)).await;
    let back = |qty: i64, before: i64, seen: i64, keep: bool| {
        json!({ "sale_id": paid["id"], "seen_refund_cents": seen, "keep_rest": keep,
                "lines": [{ "sale_line_id": line, "qty": qty, "seen_returned_qty": before }] })
    };

    // What is owed comes first. All of the rest stays, and no money leaves the drawer.
    let changed = t
        .refused(
            "POST",
            "/returns",
            &staff,
            back(4, 0, 0, true),
            "refund_changed",
        )
        .await;
    assert_eq!(changed["seen_refund_cents"], 2_500);
    let kept = t
        .ok("POST", "/returns", &staff, back(4, 0, 2_500, true))
        .await;
    assert_eq!(kept["total_cents"], 4_000);
    assert_eq!(kept["refund_cents"], 0);
    assert_eq!(kept["ahead_cents"], 2_500);
    assert_eq!(ahead(&t, &staff, customer).await, 2_500);
    let listed = t.ok("GET", "/returns", &staff, Value::Null).await;
    assert_eq!(listed[0]["refund_cents"], 0);
    assert_eq!(listed[0]["ahead_cents"], 2_500);
    let moves = format!("/customers/{customer}/ahead");
    let moves = t.ok("GET", &moves, &staff, Value::Null).await;
    assert_eq!(moves["moves"][0]["kind"], "returned");
    assert_eq!(moves["moves"][0]["number"], kept["number"]);
    let day = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(day["refunded_cents"], 0, "{day}");
    assert_adds_up(&t);

    // The next purchase takes it, and what comes back of that can stay or be handed out again.
    let next = t.ok("POST", "/sales", &staff, sale(2, 0)).await;
    assert_eq!(next["from_ahead_cents"], 2_000);
    assert_eq!(next["due_cents"], 0);
    let handed = t
        .ok("POST", "/returns", &staff, back(1, 4, 1_000, false))
        .await;
    assert_eq!(handed["refund_cents"], 1_000);
    assert_eq!(handed["ahead_cents"], 0);
    let give = format!("/customers/{customer}/paybacks");
    let all = json!({ "amount_cents": 500, "seen_ahead_cents": 500 });
    t.ok("POST", &give, &staff, all).await;
    let day = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(day["refunded_cents"], 1_500);
    assert_adds_up(&t);

    // Where nothing is left after the debts, nothing stays.
    t.ok("POST", "/sales", &staff, sale(3, 0)).await;
    let none = t.ok("POST", "/returns", &staff, back(1, 5, 0, true)).await;
    assert_eq!(none["ahead_cents"], 0);
    assert_eq!(ahead(&t, &staff, customer).await, 0);
    assert_adds_up(&t);
}

#[tokio::test]
async fn the_money_of_a_return_stays_only_for_a_known_customer() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let customer = t.party("customers", "09111111").await;
    let loose = |who: Value| {
        json!({ "customer_id": who, "keep_rest": true,
                "lines": [{ "product_id": pen, "qty": 3, "unit_price_cents": 1_000 }] })
    };
    let nobody = loose(Value::Null);
    t.refused("POST", "/returns", &owner, nobody, "credit_needs_customer")
        .await;
    let mut mended = json!({ "only_this_sale": true, "keep_rest": true });
    let sale = json!({ "customer_id": customer, "paid_cents": 1_000, "due_cents": 0,
                       "lines": [{ "product_id": pen, "qty": 1 }] });
    mended["sale_id"] = t.ok("POST", "/sales", &owner, sale).await["id"].clone();
    mended["lines"] = json!([{ "sale_line_id": 1, "qty": 1, "seen_returned_qty": 0 }]);
    t.refused("POST", "/returns", &owner, mended, "invalid_request")
        .await;
    assert_eq!(t.number("SELECT COUNT(*) FROM sale_returns"), 0);
    assert_adds_up(&t);

    // The same once more counts once.
    let mut first = Value::Null;
    for _ in 0..2 {
        let body = loose(json!(customer));
        let sent = t.send("POST", "/returns", &owner, "kept-once", body);
        let (status, answer) = sent.await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["ahead_cents"], 3_000);
        assert!(first.is_null() || first == answer);
        first = answer;
    }
    assert_eq!(ahead(&t, &owner, customer).await, 3_000);
    assert_adds_up(&t);
}

/// What a voided payment left here is made up with what a return left, before sales are owed again.
#[tokio::test]
async fn a_voided_payment_takes_only_its_own_rest_of_what_returns_left() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let customer = t.party("customers", "09111111").await;
    let pay = format!("/customers/{customer}/receipts");
    let money = json!({ "amount_cents": 2_000, "keep_rest": true });
    let paid = t.ok("POST", &pay, &owner, money).await;
    let back = json!({ "customer_id": customer, "keep_rest": true,
                       "lines": [{ "product_id": pen, "qty": 3, "unit_price_cents": 1_000 }] });
    t.ok("POST", "/returns", &owner, back).await;
    let sale = json!({ "customer_id": customer, "paid_cents": 0, "due_cents": 4_000,
                       "lines": [{ "product_id": pen, "qty": 4 }] });
    let sale = t.ok("POST", "/sales", &owner, sale).await;
    assert_eq!(sale["from_ahead_cents"], 4_000);
    let void = format!("/receipts/{}/void", paid["id"]);
    t.ok("POST", &void, &owner, json!({ "reason": "never paid" }))
        .await;
    let due = format!("/customers/{customer}/due");
    let due = t.ok("GET", &due, &owner, Value::Null).await;
    assert_eq!(due, json!({ "due_cents": 1_000, "ahead_cents": 0 }));
    assert_adds_up(&t);
}

#[tokio::test]
async fn money_paid_ahead_stays_in_its_shop() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000, "2": 1_000 })).await;
    t.opening(t.retail, pen, 9, 60).await;
    t.opening(t.wholesale, pen, 9, 60).await;
    let [here, there] =
        [t.retail, t.wholesale].map(|shop| t.login("owner", "owner-password", Some(shop)));
    let (here, there) = (here.await, there.await);
    t.sql(&format!(
        "UPDATE shops SET takes_all_payments = true WHERE id = {}",
        t.retail
    ));
    let customer = t.party("customers", "09111111").await;
    on_credit(&t, &there, customer, pen, 2, 0).await;
    // One payment for the debt of the other shop, and the rest stays where it was taken.
    let pay = format!("/customers/{customer}/receipts");
    let money = json!({ "amount_cents": 3_000, "keep_rest": true });
    let paid = t.ok("POST", &pay, &here, money).await;
    assert_eq!(ahead(&t, &here, customer).await, 1_000);
    assert_eq!(ahead(&t, &there, customer).await, 0);
    on_credit(&t, &there, customer, pen, 1, 0).await;
    assert_eq!(dues(&t), [0, 1_000]);
    assert_eq!(ahead(&t, &here, customer).await, 1_000);
    assert_adds_up(&t);

    // Money from before in the other shop pays what is owed again there.
    let before = json!({ "shop_id": t.wholesale, "customer_id": customer, "amount_cents": 1_700 });
    t.ok("POST", "/old-ahead", &here, before).await;
    assert_eq!(dues(&t), [0, 0]);
    assert_eq!(ahead(&t, &there, customer).await, 700);
    let why = json!({ "reason": "never paid" });
    let void = format!("/receipts/{}/void", paid["id"]);
    t.ok("POST", &void, &here, why).await;
    assert_eq!(dues(&t), [1_300, 0]);
    assert_eq!(ahead(&t, &here, customer).await, 0);
    assert_eq!(ahead(&t, &there, customer).await, 0);
    assert_adds_up(&t);
}

#[tokio::test]
async fn what_was_paid_ahead_before_is_entered_and_corrected_by_the_owner() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let day = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    let set = |amount: i64, seen: i64| {
        json!({ "shop_id": t.retail, "customer_id": customer, "amount_cents": amount,
                "seen_amount_cents": seen })
    };
    t.refused("POST", "/old-ahead", &staff, set(900, 0), "forbidden")
        .await;
    for (amount, seen, code) in [(900, 5, "amount_changed"), (-1, 0, "invalid_amount")] {
        t.refused("POST", "/old-ahead", &t.owner, set(amount, seen), code)
            .await;
    }
    for (field, code) in [
        ("shop_id", "unknown_shop"),
        ("customer_id", "unknown_customer"),
    ] {
        let mut wrong = set(900, 0);
        wrong[field] = json!(99);
        t.refused("POST", "/old-ahead", &t.owner, wrong, code).await;
    }
    t.ok("POST", "/old-ahead", &t.owner, set(2_400, 0)).await;
    // The same once more changes nothing, and the list of changes does not show it.
    t.ok("POST", "/old-ahead", &t.owner, set(2_400, 2_400))
        .await;
    let told = "SELECT COUNT(*) FROM activity WHERE kind = 'old_ahead'";
    assert_eq!(t.number(told), 1);
    let (owner, was) = (&t.owner, set(1, 0));
    let changed = t.refused("POST", "/old-ahead", owner, was, "amount_changed");
    assert_eq!(changed.await["seen_amount_cents"], 2_400);
    let list = t.ok("GET", "/reports/ahead", &t.owner, Value::Null).await;
    assert_eq!(list[0]["ahead_cents"], 2_400);
    assert_eq!(list[0]["from_before_cents"], 2_400);
    // It is in the cash of no day.
    let after = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(day, after);

    // An old debt of the same shop is paid from it, and owed again when there was less.
    let debt = json!({ "shop_id": t.retail, "debts": [{ "customer_id": customer, "number": "V1",
                       "date": "2024-05-01", "due_cents": 1_000 }] });
    t.ok("POST", "/old-debts", &t.owner, debt).await;
    on_credit(&t, &staff, customer, pen, 1, 0).await;
    assert_eq!(dues(&t), [0, 0]);
    assert_eq!(ahead(&t, &staff, customer).await, 400);
    assert_adds_up(&t);
    let less = t
        .ok("POST", "/old-ahead", &t.owner, set(1_300, 2_400))
        .await;
    assert_eq!(less["ahead_cents"], 0);
    assert_eq!(dues(&t), [0, 700]);
    assert_adds_up(&t);
    let more = t
        .ok("POST", "/old-ahead", &t.owner, set(2_100, 1_300))
        .await;
    assert_eq!(more["ahead_cents"], 100);
    assert_eq!(dues(&t), [0, 0]);
    // The old debt was larger than somebody wrote.
    let larger = json!({ "due_cents": 250, "seen_due_cents": 0, "seen_total_cents": 1_000 });
    let larger = t.ok("POST", "/old-debts/1/correct", &t.owner, larger).await;
    assert_eq!(larger["due_cents"], 150);
    assert_eq!(ahead(&t, &staff, customer).await, 0);
    t.ok("POST", "/old-ahead", &t.owner, set(0, 2_100)).await;
    assert_eq!(dues(&t), [1_250, 1_000]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn goods_paid_with_money_from_before_can_come_back() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let pay = format!("/customers/{customer}/receipts");
    let money = json!({ "amount_cents": 2_000, "keep_rest": true });
    let paid = t.ok("POST", &pay, &staff, money).await;
    on_credit(&t, &staff, customer, pen, 2, 0).await;
    let back = json!({ "sale_id": 1, "lines": [{ "sale_line_id": 1, "qty": 1 }] });
    let back = t.ok("POST", "/returns", &staff, back).await;
    assert_eq!(back["refund_cents"], 1_000);
    assert_eq!(ahead(&t, &staff, customer).await, 0);
    assert_adds_up(&t);
    let void = format!("/receipts/{}/void", paid["id"]);
    let why = json!({ "reason": "never paid" });
    t.ok("POST", &void, &t.owner, why).await;
    assert_eq!(dues(&t), [2_000]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn money_paid_ahead_can_be_imported() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("ahead.csv");
    for (name, again) in [("Aye", false), ("Ba", true)] {
        let one = json!({ "name": name, "phone": "0911111111", "allow_duplicate": again });
        t.ok("POST", "/parties/customers", &t.owner, one).await;
    }
    let good = "0911111111,ba,\"1,500\"";
    for (rows, why) in [
        ("0911111111,,5", "unknown_customer"),
        ("0911111111,Cho,5", "unknown_customer"),
        ("9.11E+08,Ba,5", "spoiled"),
        ("0911111111,Aye,0", "invalid_amount"),
        ("0911111111,Aye,-3", "amount"),
        ("0911111111,BA,7", "already_exists"),
    ] {
        std::fs::write(&file, format!("phone,name,amount\n{good}\n{rows}\n")).unwrap();
        let error = ops::import(&state, "ahead", Some("A"), &file).await;
        let error = error.unwrap_err();
        assert!(error.contains(why), "{rows}: {error}");
        assert_eq!(t.number("SELECT COUNT(*) FROM old_ahead"), 0);
    }
    std::fs::write(&file, format!("phone,name,amount\n{good}\n")).unwrap();
    assert_eq!(ops::import(&state, "ahead", Some("A"), &file).await, Ok(1));
    assert_eq!(ops::import(&state, "ahead", Some("B"), &file).await, Ok(1));
    let error = ops::import(&state, "ahead", Some("A"), &file).await;
    assert!(error.unwrap_err().contains("already_exists"));
    let list = t.ok("GET", "/reports/ahead", &t.owner, Value::Null).await;
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["customer"], "Ba");
    assert_eq!(list[0]["ahead_cents"], 150_000);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_customer_who_brings_something_back_is_shown_when_they_bought_it() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let cup = t.product("CUP", json!({ "1": 1_000 })).await;
    for product in [pen, cup] {
        t.opening(t.retail, product, 90, 60).await;
    }
    let ann = t.staff("ann", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let other = t.party("customers", "09222222").await;
    let old = on_credit(&t, &ann, customer, pen, 2, 40).await;
    let new = on_credit(&t, &ann, customer, pen, 3, 0).await;
    on_credit(&t, &ann, customer, cup, 3, 0).await;
    on_credit(&t, &ann, other, pen, 3, 0).await;
    let back = json!({ "sale_id": new, "lines": [{ "sale_line_id": 2, "qty": 1 }] });
    t.ok("POST", "/returns", &ann, back).await;

    let path = format!("/customers/{customer}/products/{pen}");
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let rows = t.ok("GET", &path, &owner, Value::Null).await;
    let found: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            [
                "sale_id",
                "sale_line_id",
                "qty",
                "returned_qty",
                "refundable_cents",
            ]
            .map(|field| row[field].as_i64().unwrap())
        })
        .collect();
    assert_eq!(found, [[new, 2, 3, 1, 2_000], [old, 1, 2, 0, 2_000]]);

    // Without the right, only the days that staff see.
    let ids = |rows: Value| -> Vec<i64> {
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| row["sale_id"].as_i64().unwrap()).collect()
    };
    assert_eq!(ids(t.ok("GET", &path, &bob, Value::Null).await), [new]);
    for _ in 1..30 {
        t.ok("GET", &path, &bob, Value::Null).await;
    }
    t.refused("GET", &path, &bob, Value::Null, "too_many_lookups")
        .await;
    for _ in 0..31 {
        t.ok("GET", &path, &ann, Value::Null).await;
    }
}

#[tokio::test]
async fn a_transfer_moves_stock_at_cost_and_both_shops_see_it() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.wholesale, pen, 2, 0).await;
    t.opening(t.wholesale, pen, 8, 1_000).await;
    let sender = t.staff("b", &[t.wholesale], false).await;
    let receiver = t.staff("a", &[t.retail], false).await;
    let send = |to: i64, qty: i64| json!({ "to_shop_id": to, "lines": [{ "product_id": pen, "qty": qty }] });
    t.refused(
        "POST",
        "/transfers",
        &sender,
        send(t.wholesale, 1),
        "same_shop",
    )
    .await;
    t.refused(
        "POST",
        "/transfers",
        &sender,
        send(t.retail, 11),
        "not_enough_stock",
    )
    .await;
    t.refused(
        "POST",
        "/transfers",
        &receiver,
        send(t.wholesale, 1),
        "not_enough_stock",
    )
    .await;
    let sent = t.ok("POST", "/transfers", &sender, send(t.retail, 3)).await["id"].clone();
    let everywhere = format!("/products/{pen}/stock");
    let shown = t.ok("GET", &everywhere, &t.owner, Value::Null).await;
    assert_eq!(
        (&shown[0]["qty"], &shown[0]["on_the_way_qty"]),
        (&json!(0), &json!(3))
    );
    assert_eq!(shown[1]["qty"], 7);
    let shown = t.ok("GET", &everywhere, &receiver, Value::Null).await;
    assert_eq!(shown[0]["on_the_way_qty"], 3);
    let shown = t
        .ok("GET", &format!("/transfers/{sent}"), &receiver, Value::Null)
        .await;
    assert_eq!(shown["status"], "on_the_way");
    assert_eq!(shown["lines"][0]["product_id"], pen);
    assert_eq!(shown["lines"][0]["sent_qty"], 3);
    assert_adds_up(&t);

    let count = json!({ "lines": [{ "product_id": pen, "qty": 3 }] });
    let path = format!("/transfers/{sent}/count");
    t.refused("POST", &path, &sender, count.clone(), "not_found")
        .await;
    t.ok("POST", &path, &receiver, count).await;
    assert_eq!(
        t.number("SELECT value_cents FROM stock WHERE qty = 3"),
        1_000
    );
    assert_eq!(t.number("SELECT SUM(value_cents) FROM stock"), 8_000);
    for token in [&sender, &receiver] {
        assert_eq!(
            t.ok("GET", "/transfers", token, Value::Null)
                .await
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let shown = t
            .ok("GET", &format!("/transfers/{sent}"), token, Value::Null)
            .await;
        assert_eq!(shown["lines"][0]["sent_qty"], 3);
        assert_eq!(shown["status"], "done");
    }
    t.sql("INSERT INTO shops (code, name) VALUES ('C', 'Shop C')");
    let outsider = t.staff("c", &[3], false).await;
    t.refused(
        "GET",
        &format!("/transfers/{sent}"),
        &outsider,
        Value::Null,
        "not_found",
    )
    .await;
    assert_eq!(ops::check(&t.db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_right_password_never_locks_and_a_stranger_cannot_lock_out_the_owner() {
    let t = Shops::open().await;
    t.staff("a", &[t.retail, t.wholesale], false).await;
    let no_shop = json!({ "username": "a", "password": "staff-password" });
    for _ in 0..8 {
        t.refused("POST", "/login", "", no_shop.clone(), "choose_a_shop")
            .await;
    }
    t.login("a", "staff-password", Some(t.retail)).await;

    let from = |address: &str, name: &str, password: &str| {
        Request::post("/login")
            .header("content-type", "application/json")
            .header("x-forwarded-for", format!("10.0.0.1, {address}"))
            .body(Body::from(
                json!({ "username": name, "password": password }).to_string(),
            ))
            .unwrap()
    };
    for name in ["owner", "nobody"] {
        for expected in [401, 401, 401, 401, 401, 429] {
            let response = t
                .app
                .clone()
                .oneshot(from("203.0.113.9", name, "wrong"))
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{name}");
        }
    }
    let response = t
        .app
        .clone()
        .oneshot(from("203.0.113.7", "owner", "owner-password"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn setup_mistakes_are_refused_clearly() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 2, 60).await;
    let staff = t.staff("a", &[t.retail, t.retail], false).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
    t.ok("POST", "/sales", &staff, sale).await;
    let shop = format!("/shops/{}", t.retail);
    t.refused(
        "PUT",
        &shop,
        &t.owner,
        json!({ "code": "Z", "name": "Shop A", "history_days": 1, "default_price_level": 1, "scan_asks_qty": true, "sell_without_stock": true, "takes_all_payments": false, "uses_customer_prices": false }),
        "shop_code_in_use",
    )
    .await;
    t.ok(
        "PUT",
        &shop,
        &t.owner,
        json!({ "code": "A", "name": "New name", "history_days": 2, "default_price_level": 1, "scan_asks_qty": false, "sell_without_stock": true, "takes_all_payments": false, "uses_customer_prices": false }),
    )
    .await;
    let shops = t.ok("GET", "/shops", &staff, Value::Null).await;
    let asks: Vec<_> = (0..2).map(|n| shops[n]["scan_asks_qty"].clone()).collect();
    assert_eq!(asks, [false, true]);
    let forgot =
        json!({ "code": "A", "name": "New name", "history_days": 2, "default_price_level": 1 });
    t.refused("PUT", &shop, &t.owner, forgot, "all_fields_required")
        .await;

    let product = |code: &str, barcode: Value| json!({ "code": code, "barcode": barcode, "name": "N", "sale_unit": "pcs" });
    t.refused(
        "POST",
        "/products",
        &t.owner,
        product("X", json!("pen")),
        "already_exists",
    )
    .await;
    let mut edit = product("PEN", json!("885"));
    edit["prices"] = json!({ "1": 200 });
    edit["active"] = json!(false);
    t.refused(
        "PUT",
        &format!("/products/{pen}"),
        &t.owner,
        edit.clone(),
        "all_fields_required",
    )
    .await;
    for field in ["brand", "group", "subgroup", "photo_url"] {
        edit[field] = Value::Null;
    }
    edit["purchase_unit"] = json!("box");
    edit["units_per_purchase_unit"] = json!(12);
    t.ok("PUT", &format!("/products/{pen}"), &t.owner, edit)
        .await;
    t.refused(
        "POST",
        "/products",
        &t.owner,
        product("885", Value::Null),
        "already_exists",
    )
    .await;
    // Scanning it shows it is off sale. A similar product must not appear in its place.
    t.product("PEN-12", json!({ "1": 900 })).await;
    let scanned = t.ok("GET", "/products?q=PEN", &staff, Value::Null).await;
    assert_eq!(scanned.as_array().unwrap().len(), 1);
    assert_eq!(
        (&scanned[0]["active"], &scanned[0]["exact"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(
        t.ok("GET", "/products?q=PEN", &t.owner, Value::Null).await[0]["prices"],
        json!({ "1": 200 })
    );
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 200 });
    t.refused("POST", "/sales", &staff, sale, "product_off_sale")
        .await;

    let long = json!({ "category": "Rent", "note": "x".repeat(501), "amount_cents": 1 });
    t.refused("POST", "/expenses", &staff, long, "text_too_long")
        .await;
    let huge = json!({ "category": "Rent", "amount_cents": 1_000_000_000_001_i64 });
    t.refused("POST", "/expenses", &staff, huge, "invalid_amount")
        .await;
}

#[tokio::test]
async fn a_name_with_a_digit_does_not_match_every_phone() {
    let t = Shops::open().await;
    for index in 0..35 {
        let body = json!({ "name": format!("A{index}"), "phone": format!("0955500{index:02}") });
        t.ok("POST", "/parties/customers", &t.owner, body).await;
    }
    t.ok(
        "POST",
        "/parties/customers",
        &t.owner,
        json!({ "name": "Mya Shop 5", "phone": "0911" }),
    )
    .await;
    let found = t
        .ok(
            "GET",
            "/parties/customers?q=Shop%205",
            &t.owner,
            Value::Null,
        )
        .await;
    assert_eq!(found.as_array().unwrap().len(), 1);
    let taken = json!({ "name": "A1", "phone": "0911", "address": "" });
    t.refused(
        "PUT",
        "/parties/customers/2",
        &t.owner,
        taken,
        "possible_duplicate",
    )
    .await;
}

/// Net profit per shop, in shop order.
async fn profits(t: &Shops) -> Vec<i64> {
    let report = t.ok("GET", "/reports/profit", &t.owner, Value::Null).await;
    let shops = report["shops"].as_array().unwrap();
    shops
        .iter()
        .map(|shop| shop["net_profit_cents"].as_i64().unwrap())
        .collect()
}

fn assert_adds_up(t: &Shops) {
    let problems = ops::check(&t.db.address).unwrap();
    assert_eq!(problems, Vec::<String>::new());
}

#[tokio::test]
async fn a_wrong_purchase_price_can_be_undone_after_some_goods_were_sold() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 15_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let wrong = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 1_000_000 }] });
    let purchase = t.ok("POST", "/purchases", &staff, wrong).await["id"].clone();
    t.opening(t.retail, pen, 100, 10_000).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 50 }], "paid_cents": 750_000 });
    let sale = t.ok("POST", "/sales", &staff, sale).await["id"].clone();

    let void = format!("/purchases/{purchase}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "typo" }))
        .await;
    assert_eq!(profits(&t).await[0], 250_000);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 500_000);
    let report = t.ok("GET", "/reports/profit", &t.owner, Value::Null).await;
    assert_eq!(report["shops"][0]["stock_count_changes_cents"], 0);
    assert_ne!(report["shops"][0]["cost_corrections_cents"], 0);

    // Goods that come back later return at their right cost too.
    let line = t.number("SELECT id FROM sale_lines");
    let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 50 }] });
    t.ok("POST", "/returns", &staff, back).await;
    assert_eq!(profits(&t).await[0], 0);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 1_000_000);
    assert_adds_up(&t);
}

#[tokio::test]
async fn undoing_a_purchase_puts_every_shop_the_goods_reached_right() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 15_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    t.opening(t.retail, pen, 10, 10_000).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let second = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let wrong = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 1_000_000 }] });
    let purchase = t.ok("POST", "/purchases", &first, wrong).await["id"].clone();
    let send = json!({ "to_shop_id": t.wholesale, "lines": [{ "product_id": pen, "qty": 5 }] });
    let sent = t.ok("POST", "/transfers", &first, send).await["id"].clone();
    let all = json!({ "lines": [{ "product_id": pen, "qty": 5 }] });
    t.ok("POST", &format!("/transfers/{sent}/count"), &second, all)
        .await;
    let sale = json!({ "price_level": 1, "lines": [{ "product_id": pen, "qty": 4 }], "paid_cents": 60_000 });
    t.ok("POST", "/sales", &second, sale).await;

    let void = format!("/purchases/{purchase}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "typo" }))
        .await;
    assert_eq!(profits(&t).await, [0, 20_000]);
    assert_eq!(t.number("SELECT SUM(qty) FROM stock"), 6);
    assert_eq!(t.number("SELECT SUM(value_cents) FROM stock"), 60_000);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_wrong_purchase_that_is_sold_out_is_replaced_and_then_undone() {
    let t = Shops::open().await;
    t.sql("UPDATE shops SET sell_without_stock = false");
    let pen = t.product("PEN", json!({ "1": 15_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let buy = |price: i64| {
        json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": price }] })
    };
    let purchase = t.ok("POST", "/purchases", &staff, buy(1_000)).await["id"].clone();
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 7 }], "paid_cents": 105_000 });
    t.ok("POST", "/sales", &staff, sale).await;

    let void = format!("/purchases/{purchase}/void");
    let reason = json!({ "reason": "typo" });
    let detail = t
        .refused(
            "POST",
            &void,
            &t.owner,
            reason.clone(),
            "goods_already_used",
        )
        .await;
    assert_eq!(detail["on_hand"], 3);
    t.ok("POST", "/purchases", &staff, buy(10_000)).await;
    t.ok("POST", &void, &t.owner, reason).await;
    assert_eq!(profits(&t).await[0], 35_000);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 30_000);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_wrong_cost_does_not_survive_in_goods_that_moved_or_came_back() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 15_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let customer = t.party("customers", "09111111").await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let second = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let buy = |price: i64| {
        json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 20, "unit_price_cents": price }] })
    };
    t.opening(t.wholesale, pen, 10, 100).await;
    let wrong = t.ok("POST", "/purchases", &first, buy(900)).await["id"].clone();
    t.moved(&first, &second, t.wholesale, pen, 10).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 5 }], "paid_cents": 75_000 });
    t.ok("POST", "/sales", &first, sale).await;
    t.moved(&second, &first, t.retail, pen, 20).await;
    t.ok("POST", "/purchases", &first, buy(90)).await;
    let void = format!("/purchases/{wrong}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "typo" }))
        .await;
    // Without it, the first shop sent and sold goods it never had, at the only
    // cost known then: 100 each. All that came back cost the same.
    assert_eq!(t.number("SELECT SUM(value_cents) FROM stock"), 2_300);
    assert_eq!(profits(&t).await, [74_500, 0]);

    // Loose goods, twice in one return, at a shop that holds none.
    let back = json!({ "customer_id": customer, "lines": [
        { "product_id": pen, "qty": 1, "unit_price_cents": 1 },
        { "product_id": pen, "qty": 3, "unit_price_cents": 1 }] });
    t.ok("POST", "/returns", &second, back).await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_short_delivery_stays_open_until_it_is_explained() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let ink = t.product("INK", json!({ "1": 1_000 })).await;
    let cap = t.product("CAP", json!({ "1": 1_000 })).await;
    for product in [pen, ink, cap] {
        t.opening(t.wholesale, product, 20, 100).await;
    }
    let sender = t.staff("b", &[t.wholesale], false).await;
    let receiver = t.staff("a", &[t.retail], false).await;
    let send = json!({ "to_shop_id": t.retail, "lines": [
        { "product_id": pen, "requested_qty": 10, "qty": 8 },
        { "product_id": ink, "requested_qty": 5, "qty": 0 }] });
    let sent = t.ok("POST", "/transfers", &sender, send).await["id"].clone();
    // It is still listed when the receiving shop only sees today.
    t.sql("UPDATE transfers SET business_date = '2020-01-01'");
    let open = t
        .ok("GET", "/transfers?open=true", &receiver, Value::Null)
        .await;
    assert_eq!(open[0]["status"], "on_the_way");

    let count = format!("/transfers/{sent}/count");
    let line = |product: i64, qty: i64| json!({ "product_id": product, "qty": qty });
    let forgot = json!({ "lines": [line(cap, 2)] });
    let detail = t
        .refused("POST", &count, &receiver, forgot, "count_missing")
        .await;
    assert_eq!(detail["product_ids"], json!([pen]));
    // One pen is missing, and two caps nobody wrote down came along.
    let counted = json!({ "lines": [line(pen, 6), line(cap, 2)] });
    let answer = t.ok("POST", &count, &receiver, counted).await;
    assert_eq!(answer["lines"][0]["different"], true);
    assert_eq!(answer["lines"][0]["missing_qty"], 2);
    let shown = t
        .ok("GET", &format!("/transfers/{sent}"), &t.owner, Value::Null)
        .await;
    assert_eq!(shown["lines"][0]["missing_qty"], 2);
    assert_eq!(shown["lines"][2]["extra_qty"], 2);
    assert_eq!(t.stock(pen, t.retail).await, 6);
    assert_eq!(t.stock(cap, t.retail).await, 0);
    assert_adds_up(&t);

    // One turns up later. The first count stays on record.
    let later = json!({ "lines": [line(pen, 7)], "note": "behind the shelf" });
    t.ok("POST", &count, &receiver, later).await;
    let fewer = json!({ "lines": [line(pen, 5)] });
    t.refused("POST", &count, &receiver, fewer, "already_received")
        .await;

    let settle = format!("/transfers/{sent}/settle");
    let decide = |product: i64, qty: i64, outcome: &str| {
        json!({ "reason": "checked", "lines": [
            { "product_id": product, "qty": qty, "outcome": outcome }] })
    };
    let lost = decide(pen, 1, "lost_by_sender");
    t.refused("POST", &settle, &sender, lost.clone(), "forbidden")
        .await;
    let many = decide(pen, 2, "lost_by_sender");
    t.refused("POST", &settle, &t.owner, many, "more_than_the_difference")
        .await;
    t.ok("POST", &settle, &t.owner, lost).await;
    t.ok("POST", &settle, &t.owner, decide(cap, 1, "also_sent"))
        .await;
    t.ok("POST", &settle, &t.owner, decide(cap, 1, "miscounted"))
        .await;
    let open = t
        .ok("GET", "/transfers?open=true", &t.owner, Value::Null)
        .await;
    assert_eq!(open, json!([]));
    assert_eq!(t.stock(cap, t.retail).await, 1);
    assert_eq!(t.stock(cap, t.wholesale).await, 19);
    assert_eq!(t.stock(pen, t.wholesale).await, 12);
    assert_eq!(profits(&t).await, [0, -100]);
    let shown = t
        .ok("GET", &format!("/transfers/{sent}"), &t.owner, Value::Null)
        .await;
    assert_eq!(shown["events"].as_array().unwrap().len(), 6);
    assert_eq!(shown["events"][0]["qty"], 6);
    assert_eq!(shown["recounted"], true);

    // The lost pen turns up after all, and a wrong high count is not forgiven twice.
    let all = json!({ "lines": [line(pen, 8), line(cap, 1)] });
    t.ok("POST", &count, &receiver, all).await;
    t.ok("POST", &settle, &t.owner, decide(pen, 1, "found"))
        .await;
    assert_eq!(profits(&t).await, [100, -100]);
    // The stock ledger says which transfer it was, and what the owner decided.
    let ledger = format!("/products/{pen}/ledger");
    let ledger = t.ok("GET", &ledger, &t.owner, Value::Null).await;
    let decided: Vec<_> = (ledger["moves"].as_array().unwrap().iter())
        .filter(|row| row["kind"] == "count")
        .map(|row| (&row["cause"], &row["note"], &row["ref_id"], &row["qty"]))
        .collect();
    let (why, of) = (json!("checked"), json!(sent));
    let (found, lost) = (json!("found"), json!("lost_by_sender"));
    assert_eq!(
        decided,
        [
            (&found, &why, &of, &json!(1)),
            (&lost, &why, &of, &json!(-1))
        ]
    );
    t.ok(
        "POST",
        &count,
        &receiver,
        json!({ "lines": [line(cap, 2)] }),
    )
    .await;
    let open = t
        .ok("GET", "/transfers?open=true", &t.owner, Value::Null)
        .await;
    assert_eq!(open[0]["status"], "different");
    t.ok("POST", &settle, &t.owner, decide(cap, 1, "miscounted"))
        .await;
    assert_adds_up(&t);

    // A finished transfer follows the shop's history, for counting as for looking.
    t.sql("UPDATE transfers SET last_date = '2020-01-01'");
    let again = json!({ "lines": [line(pen, 9)] });
    t.refused("POST", &count, &receiver, again, "not_found")
        .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_count_that_is_too_high_takes_in_what_was_sent() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.wholesale, pen, 17, 100).await;
    let sender = t.staff("b", &[t.wholesale], false).await;
    let receiver = t.staff("a", &[t.retail], false).await;
    let line = |qty: i64| json!({ "lines": [{ "product_id": pen, "qty": qty }] });
    let mut send = line(17);
    send["to_shop_id"] = json!(t.retail);
    let sent = t.ok("POST", "/transfers", &sender, send.clone()).await["id"].clone();
    let count = format!("/transfers/{sent}/count");
    let answer = t.ok("POST", &count, &receiver, line(999)).await;
    assert_eq!(answer["lines"][0]["different"], true);
    assert_eq!(answer["lines"][0]["extra_qty"], 982);
    assert_eq!(t.stock(pen, t.retail).await, 17);
    let path = format!("/transfers/{sent}");
    let shown = t.ok("GET", &path, &t.owner, Value::Null).await;
    assert_eq!(shown["lines"][0]["extra_qty"], 982);
    assert_eq!(shown["lines"][0]["missing_qty"], 0);
    assert_adds_up(&t);
    // A right count ends it.
    t.ok("POST", &count, &receiver, line(17)).await;
    assert_eq!(t.stock(pen, t.retail).await, 17);
    assert_adds_up(&t);

    // Otherwise the owner settles the extra.
    t.opening(t.wholesale, pen, 17, 100).await;
    let sent = t.ok("POST", "/transfers", &sender, send).await["id"].clone();
    t.opening(t.wholesale, pen, 1, 999).await;
    let count = format!("/transfers/{sent}/count");
    t.ok("POST", &count, &receiver, line(20)).await;
    let settle = format!("/transfers/{sent}/settle");
    let decide = |qty: i64, outcome: &str| {
        json!({ "reason": "checked", "lines": [
            { "product_id": pen, "qty": qty, "outcome": outcome }] })
    };
    let lost = decide(1, "lost_by_sender");
    t.refused("POST", &settle, &t.owner, lost, "more_than_the_difference")
        .await;
    // One more was sent, at its own cost.
    t.ok("POST", &settle, &t.owner, decide(1, "also_sent"))
        .await;
    assert_eq!(t.stock(pen, t.retail).await, 35);
    assert_adds_up(&t);
    t.ok("POST", &settle, &t.owner, decide(2, "miscounted"))
        .await;
    assert_eq!(t.stock(pen, t.retail).await, 35);
    let value = "SELECT SUM(value_cents) FROM stock";
    assert_eq!(t.number(value), 34 * 100 + 999);
    assert_adds_up(&t);
}

#[tokio::test]
async fn saved_vouchers_show_who_sold_and_at_which_price() {
    let t = Shops::open().await;
    let pen = t.ok("POST", "/products", &t.owner, json!({ "code": "PEN", "name": "Pen",
        "group": "Paper", "subgroup": "Pens", "sale_unit": "pcs", "prices": { "1": 100, "2": 90 } }))
        .await["id"].clone();
    t.opening(t.retail, pen.as_i64().unwrap(), 9, 10).await;
    let customer = t.party("customers", "09111111").await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let sale = json!({ "customer_id": customer, "price_level": 2, "paid_cents": 280, "lines": [
        { "product_id": pen, "qty": 1 },
        { "product_id": pen, "qty": 1, "price_level": 1 },
        { "product_id": pen, "qty": 1, "price_level": 1, "unit_price_cents": 90 }] });
    let sale = t.ok("POST", "/sales", &staff, sale).await["id"].clone();
    let shown = t
        .ok("GET", &format!("/sales/{sale}"), &staff, Value::Null)
        .await;
    assert_eq!(shown["sold_by"], "a");
    assert_eq!(shown["customer_phone"], "09111111");
    let levels: Vec<_> = (0..3)
        .map(|n| shown["lines"][n]["price_level"].clone())
        .collect();
    assert_eq!(levels, [json!(2), json!(1), Value::Null]);
    assert_eq!(shown["lines"][0]["group"], "Paper");
    assert_eq!(shown["lines"][0]["subgroup"], "Pens");
    let list = t.ok("GET", "/sales", &staff, Value::Null).await;
    assert_eq!(list[0]["sold_by"], "a");

    let buy = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 10 }] });
    let bought = t.ok("POST", "/purchases", &staff, buy).await["id"].clone();
    let shown = t
        .ok("GET", &format!("/purchases/{bought}"), &staff, Value::Null)
        .await;
    assert_eq!(shown["supplier_phone"], "09222222");
    assert_eq!(shown["lines"][0]["group"], "Paper");
    assert_eq!(shown["lines"][0]["subgroup"], "Pens");
}

#[tokio::test]
async fn the_till_can_see_what_a_product_sold_for_before() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "2": 90 })).await;
    let ink = t.product("INK", json!({ "1": 100 })).await;
    let customer = t.party("customers", "09111111").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let other = t.staff("b", &[t.wholesale], false).await;
    for shop in [t.retail, t.wholesale] {
        t.opening(shop, pen, 50, 7).await;
    }
    t.opening(t.retail, ink, 50, 7).await;
    let sell = |customer: Option<i64>, lines: Value, paid: i64| json!({ "customer_id": customer, "lines": lines, "paid_cents": paid });
    let line = |product: i64, qty: i64, level: i64| json!({ "product_id": product, "qty": qty, "price_level": level });
    let twice = json!([line(pen, 1, 1), line(ink, 1, 1), line(pen, 2, 2)]);
    let known = t
        .ok("POST", "/sales", &staff, sell(Some(customer), twice, 380))
        .await;
    t.ok(
        "POST",
        "/sales",
        &other,
        sell(None, json!([line(pen, 9, 1)]), 900),
    )
    .await;
    t.ok(
        "POST",
        "/sales",
        &staff,
        sell(None, json!([line(pen, 3, 1)]), 300),
    )
    .await;

    let path = format!("/products/{pen}/recent-sales");
    let rows = t.ok("GET", &path, &staff, Value::Null).await;
    let quantities: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["qty"].clone())
        .collect();
    assert_eq!(quantities, [3, 2, 1]);
    assert_eq!(rows[0]["customer"], Value::Null);
    let theirs = format!("{path}?customer_id={customer}");
    let rows = t.ok("GET", &theirs, &staff, Value::Null).await;
    assert_eq!(rows.as_array().unwrap().len(), 2);
    // Without a customer, only the time and the total tell one voucher from another.
    let whole = format!("/sales/{}", known["id"]);
    let whole = t.ok("GET", &whole, &staff, Value::Null).await;
    assert!(whole["created_at"].as_i64() > Some(0) && whole["total_cents"].as_i64() > Some(0));
    assert_eq!(
        rows[0],
        json!({ "sale_id": known["id"], "number": known["number"],
        "created_at": whole["created_at"], "total_cents": whole["total_cents"],
        "date": rows[0]["date"], "customer": "Someone", "qty": 2, "unit_price_cents": 90, "foc": false })
    );

    // Only the newest 30, and nothing from before the days this shop shows.
    for _ in 0..30 {
        t.ok(
            "POST",
            "/sales",
            &staff,
            sell(None, json!([line(pen, 1, 1)]), 100),
        )
        .await;
    }
    let rows = t.ok("GET", &path, &staff, Value::Null).await;
    assert_eq!(rows.as_array().unwrap().len(), 30);
    t.sql("UPDATE sales SET business_date = '2020-01-01'");
    t.sql("UPDATE stock_moves SET business_date = '2020-01-01'");
    assert_eq!(t.ok("GET", &path, &staff, Value::Null).await, json!([]));
}

#[tokio::test]
async fn only_the_owner_sees_unit_costs_beside_stock() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let path = format!("/products/{pen}/stock");
    let rows = t.ok("GET", &path, &t.owner, Value::Null).await;
    assert_eq!(rows[0]["unit_cost_cents"], Value::Null);
    t.opening(t.retail, pen, 1, 100).await;
    t.opening(t.retail, pen, 2, 101).await;
    for row in t
        .ok("GET", &path, &t.owner, Value::Null)
        .await
        .as_array()
        .unwrap()
    {
        // What the newest ones cost, also where none is held.
        assert_eq!(row["unit_cost_cents"], 101);
    }
    let rows = t.ok("GET", &path, &staff, Value::Null).await;
    assert!(rows[0].get("unit_cost_cents").is_none());
}

#[tokio::test]
async fn sold_out_goods_are_not_imported_again() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("rows.csv");
    let pen = t.product("P1", json!({ "1": 1_000 })).await;
    std::fs::write(&file, "code,qty,unit_cost\nP1,10,5\n").unwrap();
    assert_eq!(ops::import(&state, "stock", Some("A"), &file).await, Ok(1));
    let till = t.login("owner", "owner-password", Some(t.retail)).await;
    let all = json!({ "paid_cents": 10_000, "lines": [{ "product_id": pen, "qty": 10 }] });
    t.ok("POST", "/sales", &till, all).await;
    let again = ops::import(&state, "stock", Some("A"), &file).await;
    assert_eq!(again, Err("record 1: P1: already_has_stock".into()));
    // Another shop still can.
    assert_eq!(ops::import(&state, "stock", Some("B"), &file).await, Ok(1));
    assert_adds_up(&t);
}

/// What the old goods cost decides the profit of the first months.
#[tokio::test]
async fn opening_stock_keeps_the_order_in_which_it_was_bought() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("rows.csv");
    let pen = t.product("P1", json!({ "1": 1_000 })).await;
    t.product("P2", json!({ "1": 1_000 })).await;
    let import = async |rows: &str| {
        std::fs::write(&file, format!("code,qty,unit_cost\n{rows}")).unwrap();
        ops::import(&state, "stock", Some("A"), &file).await
    };
    // Rows apart, a row twice, and parts of what is missing.
    for (rows, wrong) in [
        (
            "P1,3,5\nP2,1,5\nP1,4,6\n",
            "record 3: P1: already_has_stock",
        ),
        ("P1,3,5\np1,3,5\n", "record 2: p1: already_has_stock"),
        ("P1,-3,5\nP1,4,6\n", "record 2: P1: below_zero_in_parts"),
        ("P1,3,5\nP1,-4,6\n", "record 2: P1: below_zero_in_parts"),
        ("P1,0,5\n", "record 1: P1: invalid_quantity"),
    ] {
        assert_eq!(import(rows).await, Err(wrong.into()), "{rows}");
        assert_eq!(t.number("SELECT COUNT(*) FROM stock_moves"), 0);
    }
    // Some of them were sold here before the file came.
    let till = t.login("owner", "owner-password", Some(t.retail)).await;
    let sell = async |qty: i64| {
        let lines = json!([{ "product_id": pen, "qty": qty }]);
        let sale = json!({ "paid_cents": qty * 1_000, "lines": lines });
        t.ok("POST", "/sales", &till, sale).await;
        t.number("SELECT cost_cents FROM sale_lines ORDER BY id DESC LIMIT 1")
    };
    // Nobody knows their cost yet, so they earn nothing.
    assert_eq!(sell(4).await, 4_000);
    assert_eq!(import("P1,3,5\nP1,4,\nP1,2,7\n").await, Ok(3));
    // Three at 5 and one without a cost are gone.
    let value = "SELECT value_cents FROM stock WHERE qty = 5";
    assert_eq!(t.number(value), 1_400);
    assert_eq!(sell(4).await, 700);
    // What is sold too early costs as much as the newest.
    assert_eq!(sell(2).await, 1_400);
    let again = import("P1,3,5\nP1,4,\nP1,2,7\n").await;
    assert_eq!(again, Err("record 1: P1: already_has_stock".into()));
    assert_adds_up(&t);
}

/// The old program sold goods before anybody entered them.
#[tokio::test]
async fn opening_stock_below_zero_is_covered_by_what_comes_in() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("rows.csv");
    let pen = t.product("P1", json!({ "1": 1_000 })).await;
    let ink = t.product("P2", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    std::fs::write(&file, "code,qty,unit_cost\nP1,-5,5\nP2,-2,\n").unwrap();
    let import = async |shop| ops::import(&state, "stock", Some(shop), &file).await;
    assert_eq!(import("A").await, Ok(2));
    let again = import("A").await;
    assert_eq!(again, Err("record 1: P1: already_has_stock".into()));
    let worth = |product: i64| {
        let of = |what| {
            t.number(&format!(
                "SELECT {what} FROM stock WHERE product_id = {product}"
            ))
        };
        (of("qty"), of("value_cents"))
    };
    let before = (worth(pen), worth(ink));
    assert_eq!(before, ((-5, -2_500), (-2, 0)));
    assert_adds_up(&t);

    let till = t.login("owner", "owner-password", Some(t.retail)).await;
    let lines = json!([{ "product_id": pen, "qty": 1 }, { "product_id": ink, "qty": 1 }]);
    let sale = json!({ "paid_cents": 2_000, "lines": lines });
    let sale = t.ok("POST", "/sales", &till, sale).await["id"].clone();
    // The cost in the file is the best that is known. None was known for the ink, so it costs
    // what it was sold for.
    let costs = "SELECT SUM(cost_cents) FROM sale_lines";
    assert_eq!(t.number(costs), 500 + 1_000);

    let buy = |id: i64| json!({ "product_id": id, "qty": 10, "unit_price_cents": 600 });
    let bought = json!({ "supplier_id": supplier, "lines": [buy(pen), buy(ink)] });
    let bought = t.ok("POST", "/purchases", &till, bought).await["id"].clone();
    assert_eq!((worth(pen), worth(ink)), ((4, 2_400), (7, 4_200)));
    let differences = "SELECT SUM(value_cents) FROM stock_moves WHERE kind = 'correction'";
    assert_eq!(t.number(differences), -(6 * 100 + 3 * 600 - 1_000));
    assert_adds_up(&t);

    // Undone, everything is as if it had never come.
    let void = format!("/purchases/{bought}/void");
    t.ok("POST", &void, &till, json!({ "reason": "Typed twice" }))
        .await;
    assert_eq!((worth(pen), worth(ink)), ((-6, -3_000), (-3, -1_000)));
    assert_eq!(t.number(differences), 0);
    assert_adds_up(&t);

    // The goods of the sale come back, and what was missing before is missing again.
    let lines = t
        .ok("GET", &format!("/sales/{sale}"), &till, Value::Null)
        .await["lines"]
        .clone();
    let back = |at: usize| json!({ "sale_line_id": lines[at]["id"], "qty": 1 });
    let back = json!({ "sale_id": sale, "lines": [back(0), back(1)] });
    t.ok("POST", "/returns", &till, back).await;
    assert_eq!((worth(pen), worth(ink)), before);
    assert_adds_up(&t);
}

/// Packs that were missing in the old program are missing pieces once their code is linked.
#[tokio::test]
async fn packs_missing_from_the_start_become_pieces() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("rows.csv");
    let pen = t.product("P1", json!({ "1": 100 })).await;
    let dozen = t.product("P12", json!({ "1": 1_200 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    std::fs::write(&file, "code,qty,unit_cost\nP12,-2,6\nP1,5,1\nP1,5,\n").unwrap();
    let imported = ops::import(&state, "stock", Some("A"), &file).await;
    assert_eq!(imported, Ok(3));
    let till = t.login("owner", "owner-password", Some(t.retail)).await;
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &till, link)
        .await;
    assert_eq!(t.stock(pen, t.retail).await, 10 - 24);
    assert_adds_up(&t);
    let line = json!({ "product_id": dozen, "qty": 3, "unit_price_cents": 1_200 });
    let bought = json!({ "supplier_id": supplier, "lines": [line] });
    let bought = t.ok("POST", "/purchases", &till, bought).await["id"].clone();
    assert_eq!(t.stock(pen, t.retail).await, 22);
    assert_adds_up(&t);
    let void = format!("/purchases/{bought}/void");
    t.ok("POST", &void, &till, json!({ "reason": "Typed twice" }))
        .await;
    assert_eq!(t.stock(pen, t.retail).await, -14);
    assert_adds_up(&t);
}

/// PostgreSQL has room for only some thousand locks, so an import cannot take one for each row.
#[tokio::test]
async fn a_big_shop_is_imported_at_once_or_not_at_all() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("rows.csv");
    let mut goods = "code,name,sale_unit,pack_of,pack_units\n".to_owned();
    let mut stock = "code,qty,unit_cost\n".to_owned();
    const PIECES: i64 = 13_000;
    for at in 0..PIECES {
        goods += &format!("P{at},Pen {at},pcs,,\nD{at},Dozen {at},doz,P{at},12\n");
        stock += &format!("P{at},10,5\n");
    }
    std::fs::write(&file, goods).unwrap();
    let imported = ops::import(&state, "products", None, &file).await;
    assert_eq!(imported, Ok(2 * PIECES as usize));

    std::fs::write(&file, format!("{stock}P0,10,5\n")).unwrap();
    let error = ops::import(&state, "stock", Some("A"), &file).await;
    let expected = format!("record {}: P0: already_has_stock", PIECES + 1);
    assert_eq!(error, Err(expected));
    assert_eq!(t.number("SELECT COUNT(*) FROM stock"), 0);
    assert_eq!(t.number("SELECT COUNT(*) FROM stock_moves"), 0);

    std::fs::write(&file, stock).unwrap();
    let imported = ops::import(&state, "stock", Some("A"), &file).await;
    assert_eq!(imported, Ok(PIECES as usize));
    assert_eq!(
        t.number("SELECT SUM(value_cents) FROM stock"),
        PIECES * 5_000
    );
    assert_adds_up(&t);
}

#[tokio::test]
async fn people_who_share_a_phone_are_told_apart_by_name() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("rows.csv");
    let import = async |kind: &str, shop: Option<&str>, text: &str| {
        std::fs::write(&file, text).unwrap();
        ops::import(&state, kind, shop, &file).await
    };
    for kind in ["customers", "suppliers"] {
        // The same person twice stops the whole file.
        let twice = "name,phone\nAye Aye,0911111111\nMya,0911111111\nAYE  aye,+95911111111\n";
        let error = import(kind, None, twice).await.unwrap_err();
        assert!(error.contains("already_exists"), "{error}");
        assert_eq!(t.number(&format!("SELECT COUNT(*) FROM {kind}")), 0);

        let family = "name,phone\nAye Aye,0911111111\nMya,0911111111\n";
        assert_eq!(import(kind, None, family).await, Ok(2));
        let error = import(kind, None, family).await.unwrap_err();
        assert!(error.contains("already_exists"), "{error}");
        let path = format!("/parties/{kind}?q=0911111111");
        let found = t.ok("GET", &path, &t.owner, Value::Null).await;
        let names: Vec<_> = found
            .as_array()
            .unwrap()
            .iter()
            .map(|it| &it["name"])
            .collect();
        assert_eq!(names, ["Aye Aye", "Mya"]);

        // A new address is no reason to ask again. A new name is.
        let path = format!("/parties/{kind}/{}", found[1]["id"]);
        let mut edit = json!({ "name": "Mya", "phone": "0911111111", "address": "Market",
                               "version": found[1]["version"] });
        t.ok("PUT", &path, &t.owner, edit.clone()).await;
        edit["version"] = json!(found[1]["version"].as_i64().unwrap() + 1);
        edit["name"] = json!("Aye Aye");
        t.refused("PUT", &path, &t.owner, edit, "possible_duplicate")
            .await;
    }

    // Each one's debts go to the right person.
    let debts = "phone,name,number,date,due\n0911111111,Mya,7,2025-02-01,500\n\
                 0911111111,Aye Aye,8,2025-02-01,900\n";
    assert_eq!(import("debts", Some("A"), debts).await, Ok(2));
    let debts = t.ok("GET", "/reports/debts", &t.owner, Value::Null).await;
    let mut owed: Vec<_> = debts
        .as_array()
        .unwrap()
        .iter()
        .map(|it| {
            (
                it["customer"].as_str().unwrap(),
                it["due_cents"].as_i64().unwrap(),
            )
        })
        .collect();
    owed.sort();
    assert_eq!(owed, [("Aye Aye", 90_000), ("Mya", 50_000)]);
}

#[tokio::test]
async fn old_debts_can_be_imported() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("debts.csv");
    for (name, again) in [("Aye", false), ("Ba", true)] {
        let one = json!({ "name": name, "phone": "0911111111", "allow_duplicate": again });
        t.ok("POST", "/parties/customers", &t.owner, one).await;
    }
    let good = "0911111111,ba,V1,2026-01-02,\"1,500\"";
    for (rows, why) in [
        ("0911111111,,V1,2026-01-02,5", "unknown_customer"),
        ("0922222222,,V1,2026-01-02,5", "unknown_customer"),
        ("0911111111,Cho,V1,2026-01-02,5", "unknown_customer"),
        ("9.11E+08,Ba,V1,2026-01-02,5", "spoiled"),
        ("0911111111,Ba,V2,2999-01-02,5", "invalid_date"),
        ("0911111111,Ba,V2,2026-01-02,0", "invalid_amount"),
        ("0911111111,Aye,v1,2026-01-03,5", "{\"number\":\"V1\"}"),
    ] {
        let text = format!("phone,name,number,date,due\n{good}\n{rows}\n");
        std::fs::write(&file, text).unwrap();
        let error = ops::import(&state, "debts", Some("A"), &file).await;
        let error = error.unwrap_err();
        assert!(error.contains(why), "{error}");
        assert_eq!(t.number("SELECT COUNT(*) FROM sales"), 0);
    }
    std::fs::write(&file, format!("phone,name,number,date,due\n{good}\n")).unwrap();
    assert_eq!(ops::import(&state, "debts", Some("A"), &file).await, Ok(1));
    let error = ops::import(&state, "debts", Some("A"), &file).await;
    assert!(error.unwrap_err().contains("already_exists"));
    let debts = t.ok("GET", "/old-debts", &t.owner, Value::Null).await;
    assert_eq!(debts[0]["customer"], "Ba");
    assert_eq!(debts[0]["due_cents"], 150_000);
    assert_adds_up(&t);
}

/// The files hold the customers in another order than the tills meet them.
#[tokio::test(flavor = "multi_thread")]
async fn what_customers_owe_and_paid_ahead_can_be_imported_while_shops_sell() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.sql("UPDATE shops SET sell_without_stock = true");
    let mut people = Vec::new();
    for n in 0..30 {
        let phone = format!("0911111{n:03}");
        people.push((t.party("customers", &phone).await, phone));
    }
    let name = t.db.query("SELECT name FROM customers LIMIT 1", |row| {
        row.get::<_, String>(0)
    });
    let (till, state) = (
        t.login("owner", "owner-password", Some(t.retail)).await,
        App::open(&t.db.address).unwrap(),
    );
    let (shops, people, till, state) = (&t, &people, &till, &state);
    let sell = |till_number: usize| async move {
        for n in 0..40 {
            let (customer, _) = people[29 - (n * 7 + till_number * 13) % 30];
            let sale = json!({ "customer_id": customer, "paid_cents": 0, "due_cents": 1_000,
                               "lines": [{ "product_id": pen, "qty": 1 }] });
            shops.ok("POST", "/sales", till, sale).await;
        }
    };
    let name = &name[0];
    let load = async move {
        for (round, kind) in ["debts", "ahead", "debts"].into_iter().enumerate() {
            let mut rows = match kind {
                "debts" => "phone,name,number,date,due\n".to_owned(),
                _ => "phone,name,amount\n".to_owned(),
            };
            for (n, (_, phone)) in people.iter().enumerate() {
                rows += &match kind {
                    "debts" => format!(
                        "{phone},{name},R{round}-{n},2020-01-{:02},50\n",
                        28 - n % 28
                    ),
                    _ => format!("{phone},{name},75\n"),
                };
            }
            let file = shops.dir.path().join(format!("{round}.csv"));
            std::fs::write(&file, rows).unwrap();
            assert_eq!(
                ops::import(state, kind, Some("A"), &file).await,
                Ok(30),
                "{kind}"
            );
        }
    };
    tokio::join!(sell(1), sell(2), load, sell(3));
    let deadlocks = "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()";
    assert_eq!(t.number(deadlocks), 0);
    assert_adds_up(&t);
}

#[tokio::test]
async fn old_debts_to_suppliers_can_be_imported() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("debts.csv");
    for (name, again) in [("Shin", false), ("Mill", true)] {
        let one = json!({ "name": name, "phone": "0911111111", "allow_duplicate": again });
        t.ok("POST", "/parties/suppliers", &t.owner, one).await;
    }
    let only_a_customer = json!({ "name": "Ba", "phone": "0911111111" });
    t.ok("POST", "/parties/customers", &t.owner, only_a_customer)
        .await;
    let good = "0911111111,mill,V1,2026-01-02,\"1,500\"";
    let write = |rows: &str| {
        std::fs::write(&file, format!("phone,name,number,date,due\n{good}\n{rows}")).unwrap();
    };
    write("0911111111,Ba,V2,2026-01-02,5\n");
    let error = ops::import(&state, "supplier-debts", Some("A"), &file).await;
    assert!(error.unwrap_err().contains("unknown_supplier"));
    assert_eq!(t.number("SELECT COUNT(*) FROM purchases"), 0);
    write("");
    let import = async || ops::import(&state, "supplier-debts", Some("A"), &file).await;
    assert_eq!(import().await, Ok(1));
    assert!(import().await.unwrap_err().contains("already_exists"));
    let debts = t
        .ok("GET", "/old-supplier-debts", &t.owner, Value::Null)
        .await;
    assert_eq!(debts[0]["supplier"], "Mill");
    assert_eq!(debts[0]["due_cents"], 150_000);
    // Together they may be worth more than one voucher can be.
    let many = (0..3_000).map(|n| format!("0911111111,Mill,M{n},2026-01-02,3400000\n"));
    let many = format!("phone,name,number,date,due\n{}", many.collect::<String>());
    std::fs::write(&file, many).unwrap();
    assert_eq!(import().await, Ok(3_000));
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_file_spoiled_by_a_spreadsheet_is_refused() {
    let t = Shops::open().await;
    let state = App::open(&t.db.address).unwrap();
    let file = t.dir.path().join("rows.csv");
    for (kind, text) in [
        (
            "products",
            "code,name,sale_unit,barcode\nP1,Pen,pcs,8.85E+12\n",
        ),
        ("products", "code,name,sale_unit\nP1,??????,pcs\n"),
        ("products", "code,name,sale_unit\nP1,Pen,??\n"),
        ("customers", "name,phone\nAye,9.71E+09\n"),
    ] {
        std::fs::write(&file, text).unwrap();
        let error = ops::import(&state, kind, None, &file).await.unwrap_err();
        assert!(error.contains("spoiled"), "{error}");
    }
    // A code may look a little like such a number.
    std::fs::write(&file, "code,name,sale_unit\n8E12,Pen?,pcs\n").unwrap();
    assert_eq!(ops::import(&state, "products", None, &file).await, Ok(1));
}

#[tokio::test]
async fn the_name_that_was_typed_comes_first() {
    let t = Shops::open().await;
    for number in 0..40 {
        let one =
            json!({ "name": format!("Customer {number}"), "phone": format!("09{number:07}") });
        t.ok("POST", "/parties/customers", &t.owner, one).await;
    }
    let tome = json!({ "name": "Tome", "phone": "0911111111" });
    t.ok("POST", "/parties/customers", &t.owner, tome).await;
    let staff = t.staff("a", &[t.retail], false).await;
    for who in [&t.owner, &staff] {
        for (typed, first) in [
            ("tome", "Tome"),
            ("customer%203", "Customer 3"),
            ("Customer3", "Customer 3"),
        ] {
            let path = format!("/parties/customers?q={typed}");
            let found = t.ok("GET", &path, who, Value::Null).await;
            assert_eq!(found[0]["name"], first);
        }
        let found = t.ok("GET", "/parties/customers?q=customer%203", who, Value::Null);
        assert_eq!(found.await[1]["name"], "Customer 30");
        let all = t.ok("GET", "/parties/customers?q=", who, Value::Null).await;
        assert_eq!(all[1]["name"], "Customer 1");
    }
}

#[tokio::test]
async fn parts_of_a_name_or_phone_find_only_the_whole_match() {
    let t = Shops::open().await;
    for kind in ["customers", "suppliers"] {
        let path = format!("/parties/{kind}");
        for (name, phone) in [
            ("A 12345", "09003"),
            ("B12", "345"),
            ("C", "09123456789"),
            ("A 123 45", "09888"),
            ("မြန်မာ", "09444"),
        ] {
            let person = json!({ "name": name, "phone": phone });
            t.ok("POST", &path, &t.owner, person).await;
        }
        // B12 and 345 together have the same triples as 12345. The two names
        // spelled alike are in name order before a match by phone.
        let ids = async |text: &str| {
            let search = format!("{path}?q={text}");
            let found = t.ok("GET", &search, &t.owner, Value::Null).await;
            found
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["id"].as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("12345").await, [4, 1, 3]);
        assert_eq!(ids("A+123+45").await, [4, 1]);
        assert_eq!(ids("1+2+345").await, [4, 1, 3]);
        assert_eq!(ids("%2B959123456789").await, [3]);
        assert_eq!(ids("%2B95003").await, [1]);
        assert_eq!(ids("%E1%81%89%E1%81%81%E1%81%82%E1%81%83").await, [3]); // ၉၁၂၃
        assert_eq!(ids("%E1%80%99%E1%80%BC%E1%80%94").await, [5]); // မြန
        assert_eq!(ids("B1").await, [2]);
        let edit = json!({"name":"D","phone":"07777","address":"","version":1});
        t.ok("PUT", &format!("{path}/3"), &t.owner, edit).await;
        assert_eq!(ids("12345").await, [4, 1]);
        assert_eq!(ids("7777").await, [3]);
    }
}

#[tokio::test]
async fn a_page_can_ask_for_everybody() {
    let t = Shops::open().await;
    for kind in ["customers", "suppliers"] {
        for number in 0..35 {
            let one = json!({ "name": format!("Mya {number}"), "phone": format!("09{number:07}") });
            t.ok("POST", &format!("/parties/{kind}"), &t.owner, one)
                .await;
        }
    }
    let owed = |customer: i64| json!({ "customer_id": customer, "number": customer.to_string(), "date": "2024-05-01", "due_cents": 100 * customer });
    let debts: Vec<Value> = (1..=3).map(owed).collect();
    let debts = json!({ "shop_id": t.retail, "debts": debts });
    t.ok("POST", "/old-debts", &t.owner, debts).await;

    let staff = t.staff("a", &[t.retail], false).await;
    let ids = async |who: &str, path: &str| -> Vec<i64> {
        let found = t.ok("GET", path, who, Value::Null).await;
        let found = found.as_array().unwrap().iter();
        found.map(|one| one["id"].as_i64().unwrap()).collect()
    };
    // The owner's list has what each of them owes, and staff's has not: two questions.
    for (who, kind) in [
        (&t.owner, "customers"),
        (&staff, "customers"),
        (&t.owner, "suppliers"),
    ] {
        let path = format!("/parties/{kind}?q=");
        let page = ids(who, &path).await;
        assert_eq!(page.len(), 30);
        let all = ids(who, &format!("{path}&limit=5000")).await;
        assert_eq!(all[..30], page);
        assert_eq!(all.iter().collect::<HashSet<_>>().len(), 35);
        assert_eq!(ids(who, &format!("{path}&limit=99999999")).await, all);
        assert_eq!(ids(who, &format!("{path}&limit=2")).await, page[..2]);
        assert_eq!(ids(who, &format!("{path}&limit=-1")).await, page[..1]);
    }
    let owing = "/parties/customers?owing=true";
    assert_eq!(ids(&t.owner, owing).await, [3, 2, 1]);
    assert_eq!(ids(&t.owner, &format!("{owing}&limit=2")).await, [3, 2]);
}

#[tokio::test]
async fn packing_codes_can_be_imported_before_their_pieces() {
    let t = Shops::open().await;
    let file = t.dir.path().join("products.csv");
    let state = App::open(&t.db.address).unwrap();
    let rows = |last: &str| {
        format!(
            "code,name,sale_unit,price1,pack_of,pack_units\nDOZ,Dozen,doz,110,BOOK,12\n{last}\n"
        )
    };
    std::fs::write(&file, rows("BOOK,Book,pcs,10,,5")).unwrap();
    let error = ops::import(&state, "products", None, &file)
        .await
        .unwrap_err();
    assert!(error.contains("belong together"), "{error}");
    std::fs::write(&file, rows("BOOK,Book,pcs,10,,")).unwrap();
    assert_eq!(ops::import(&state, "products", None, &file).await, Ok(2));
    let found = t.ok("GET", "/products?q=DOZ", &t.owner, Value::Null).await;
    assert_eq!(found[0]["prices"]["1"], 11_000);
    std::fs::write(&file, "code,qty,unit_cost\nDOZ,1,5\n").unwrap();
    let error = ops::import(&state, "stock", Some("A"), &file)
        .await
        .unwrap_err();
    assert!(error.contains("enter_stock_in_pieces"), "{error}");
}

#[tokio::test]
async fn a_dozen_and_its_books_share_one_stock() {
    let t = Shops::open().await;
    t.sql("UPDATE shops SET sell_without_stock = false");
    let book = t.product("BOOK", json!({ "1": 1_000, "2": 900 })).await;
    let dozen = t.product("DOZEN", json!({ "1": 11_500 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let customer = t.party("customers", "09111111").await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    // Both hold stock before they are linked.
    t.opening(t.retail, book, 5, 500).await;
    t.opening(t.retail, dozen, 1, 6_000).await;
    let sale = json!({ "lines": [{ "product_id": dozen, "qty": 1 }], "paid_cents": 11_500 });
    let old = t.ok("POST", "/sales", &first, sale).await["id"].clone();
    t.opening(t.retail, dozen, 1, 6_000).await;

    let path = format!("/products/{dozen}/link");
    let link = json!({ "base_product_id": book, "units": 12 });
    let staff = t.staff("a", &[t.retail], false).await;
    t.refused("PUT", &path, &staff, link.clone(), "forbidden")
        .await;
    let itself = json!({ "base_product_id": dozen, "units": 12 });
    t.refused("PUT", &path, &first, itself, "invalid_link")
        .await;
    t.ok("PUT", &path, &first, link).await;
    let deeper = json!({ "base_product_id": dozen, "units": 2 });
    let up = format!("/products/{book}/link");
    t.refused("PUT", &up, &first, deeper, "link_too_deep").await;

    let shown = t
        .ok("GET", &format!("/products/{dozen}"), &staff, Value::Null)
        .await;
    // Its own price stays, and the one it lacks is that of twelve books.
    assert_eq!(shown["prices"], json!({ "1": 11_500, "2": 10_800 }));
    assert_eq!(shown["own_prices"], json!([1]));
    assert_eq!(shown["stock_here"], 1);
    assert_eq!(shown["base"]["code"], "BOOK");
    assert_eq!(shown["base"]["units"], 12);
    assert_eq!(shown["base"]["stock_here"], 17);
    let shown = t
        .ok("GET", &format!("/products/{book}"), &staff, Value::Null)
        .await;
    assert_eq!(shown["base"], Value::Null);
    assert_eq!(shown["packs"][0]["id"], dozen);
    let stock = t
        .ok(
            "GET",
            &format!("/products/{dozen}/stock"),
            &first,
            Value::Null,
        )
        .await;
    assert_eq!(stock[0]["qty"], 1);
    assert_eq!(stock[0]["loose_qty"], 5);
    assert_eq!(stock[0]["base_qty"], 17);
    assert_eq!(stock[0]["unit_cost_cents"], 6_000);
    let prices = format!("/products/{dozen}/prices");
    let own = json!({ "1": null, "2": 10_000 });
    let answer = t.ok("PUT", &prices, &first, own).await;
    assert_eq!(answer, json!({ "1": 12_000, "2": 10_000 }));
    let answer = t.ok("PUT", &prices, &first, json!({ "2": null })).await;
    assert_eq!(answer, json!({ "1": 12_000, "2": 10_800 }));
    let history = t
        .ok(
            "GET",
            &format!("/products/{dozen}/prices"),
            &first,
            Value::Null,
        )
        .await;
    assert_eq!(history[0]["new_cents"], 10_800);
    assert_adds_up(&t);

    // Only the dozen's price is typed. The cost of one book follows.
    let buy = json!({ "supplier_id": supplier, "freight_cents": 120, "lines": [{
        "product_id": dozen, "qty": 2, "unit_price_cents": 7_200,
        "base_new_prices": { "1": 1_100 } }] });
    let preview = t
        .ok("POST", "/purchases/preview", &first, buy.clone())
        .await;
    assert_eq!(preview["lines"][0]["base_prices"]["1"], 1_000);
    let bought = t.ok("POST", "/purchases", &first, buy).await;
    assert_eq!(bought["lines"][0]["stock_qty"], 2);
    assert_eq!(bought["lines"][0]["base_unit_cost_cents"], 605);
    assert_eq!(bought["lines"][0]["landed_unit_cost_cents"], 7_260);
    let path = format!("/purchases/{}", bought["id"]);
    let saved = t.ok("GET", &path, &first, Value::Null).await;
    assert_eq!(saved["lines"][0]["base_unit_cost_cents"], 605);
    assert!(saved["lines"][0].get("pieces").is_none());
    assert_eq!(t.stock(book, t.retail).await, 41);

    // Selling either code lowers both, and the shortage counts both.
    let line = |product: i64, qty: i64| json!({ "product_id": product, "qty": qty });
    let sell = |lines: Value, paid: i64| json!({ "lines": lines, "paid_cents": paid });
    let many = sell(json!([line(dozen, 3), line(book, 6)]), 46_200);
    t.refused("POST", "/sales", &staff, many, "not_enough_stock")
        .await;
    let mixed = sell(json!([line(dozen, 1), line(book, 2)]), 15_400);
    let sold = t.ok("POST", "/sales", &staff, mixed).await["id"].clone();
    assert_eq!(t.stock(book, t.retail).await, 27);

    // Both the sale from before the link and the one after it come back as books.
    for (sale, expected) in [(&old, 39), (&sold, 51)] {
        let shown = t
            .ok("GET", &format!("/sales/{sale}"), &first, Value::Null)
            .await;
        let back = json!({ "sale_id": sale,
            "lines": [{ "sale_line_id": shown["lines"][0]["id"], "qty": 1 }] });
        t.ok("POST", "/returns", &first, back).await;
        assert_eq!(t.stock(book, t.retail).await, expected);
        assert_adds_up(&t);
    }
    let loose = json!({ "customer_id": customer,
        "lines": [{ "product_id": dozen, "qty": 1, "unit_price_cents": 13_200 }] });
    t.ok("POST", "/returns", &first, loose).await;
    assert_eq!(t.stock(book, t.retail).await, 63);

    // A dozen and five books travel as one line of 17.
    let send = json!({ "to_shop_id": t.wholesale, "lines": [line(dozen, 1), line(book, 5)] });
    let sent = t.ok("POST", "/transfers", &first, send).await["id"].clone();
    let shown = t
        .ok("GET", &format!("/transfers/{sent}"), &first, Value::Null)
        .await;
    assert_eq!(shown["lines"].as_array().unwrap().len(), 1);
    assert_eq!(shown["lines"][0]["sent_qty"], 17);
    let second = t.staff("b", &[t.wholesale], false).await;
    let count = json!({ "lines": [line(book, 5), line(dozen, 1)] });
    t.ok("POST", &format!("/transfers/{sent}/count"), &second, count)
        .await;
    assert_eq!(t.stock(book, t.wholesale).await, 17);
    let void = format!("/purchases/{}/void", bought["id"]);
    t.ok("POST", &void, &first, json!({ "reason": "typo" }))
        .await;
    assert_adds_up(&t);

    // Alone again: no stock, and the prices it had.
    let path = format!("/products/{dozen}/link");
    t.ok("PUT", &path, &first, Value::Null).await;
    let shown = t
        .ok("GET", &format!("/products/{dozen}"), &first, Value::Null)
        .await;
    assert_eq!(shown["prices"], json!({ "1": 13_200, "2": 10_800 }));
    assert_eq!(shown["stock_here"], 0);
    assert_adds_up(&t);
}

#[tokio::test]
async fn discounts_lower_the_total_and_what_a_return_pays_back() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let cap = t.product("CAP", json!({ "1": 500 })).await;
    for product in [pen, cap] {
        t.opening(t.retail, product, 20, 100).await;
    }
    let staff = t.staff("a", &[t.retail], false).await;
    let sale = |paid: i64| {
        json!({ "paid_cents": paid, "discount_cents": 350, "lines": [
        { "product_id": pen, "qty": 3, "discount_cents": 500 },
        { "product_id": cap, "qty": 2 },
        { "product_id": cap, "qty": 1, "foc": true }] })
    };
    let detail = t
        .refused("POST", "/sales", &staff, sale(3_500), "total_changed")
        .await;
    assert_eq!(detail["total_cents"], 3_150);
    let sold = t.ok("POST", "/sales", &staff, sale(3_150)).await;
    assert_eq!(sold["subtotal_cents"], 3_500);
    let shown = t
        .ok(
            "GET",
            &format!("/sales/{}", sold["id"]),
            &staff,
            Value::Null,
        )
        .await;
    assert_eq!(shown["subtotal_cents"], 3_500);
    assert_eq!(shown["discount_cents"], 350);
    let of =
        |field: &str| -> Vec<Value> { (0..3).map(|n| shown["lines"][n][field].clone()).collect() };
    assert_eq!(of("amount_cents"), [2_500, 1_000, 0]);
    assert_eq!(of("voucher_discount_cents"), [250, 100, 0]);
    assert_eq!(of("refundable_cents"), [2_250, 900, 0]);
    assert_eq!(of("foc"), [false, false, true]);
    assert_eq!(shown["lines"][2]["unit_price_cents"], 500);
    assert_eq!(t.stock(cap, t.retail).await, 17);

    let back = json!({ "sale_id": sold["id"], "lines": [
        { "sale_line_id": shown["lines"][0]["id"], "qty": 1 },
        { "sale_line_id": shown["lines"][2]["id"], "qty": 1 }] });
    let answer = t.ok("POST", "/returns", &staff, back).await;
    assert_eq!(answer["refund_cents"], 750);
    let shown = t
        .ok(
            "GET",
            &format!("/sales/{}", sold["id"]),
            &staff,
            Value::Null,
        )
        .await;
    assert_eq!(shown["lines"][0]["refundable_cents"], 1_500);
    assert_adds_up(&t);

    let line = |extra: Value| {
        let mut line = json!({ "product_id": pen, "qty": 1 });
        line.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({ "lines": [line], "paid_cents": 0 })
    };
    for extra in [
        json!({ "discount_cents": 1_001 }),
        json!({ "foc": true, "discount_cents": 1 }),
    ] {
        t.refused("POST", "/sales", &staff, line(extra), "discount_too_large")
            .await;
    }
    t.refused(
        "POST",
        "/sales",
        &staff,
        line(json!({ "discount_cents": -1 })),
        "invalid_amount",
    )
    .await;
    t.trust("a", t.retail, &["sell"]).await;
    for extra in [json!({ "discount_cents": 1_000 }), json!({ "foc": true })] {
        let detail = t
            .refused("POST", "/sales", &staff, line(extra), "forbidden")
            .await;
        assert_eq!(detail["right"], "can_discount");
    }
}

#[tokio::test]
async fn free_and_discounted_purchases_lower_the_cost() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let gift = t.product("GIFT", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let customer = t.party("customers", "09111111").await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = |lines: Value, discount: i64| json!({ "supplier_id": supplier, "lines": lines, "discount_cents": discount });
    // Ten at 110 less 100, one free: 1,000 less 10 for eleven.
    let lines = json!([
        { "product_id": pen, "qty": 10, "unit_price_cents": 110, "discount_cents": 100 },
        { "product_id": pen, "qty": 1, "foc": true }]);
    let bought = t.ok("POST", "/purchases", &first, buy(lines, 10)).await;
    assert_eq!(bought["subtotal_cents"], 1_000);
    assert_eq!(bought["goods_cents"], 990);
    for n in 0..2 {
        assert_eq!(bought["lines"][n]["landed_unit_cost_cents"], 90);
    }
    let saved = t
        .ok(
            "GET",
            &format!("/purchases/{}", bought["id"]),
            &first,
            Value::Null,
        )
        .await;
    assert_eq!(saved["subtotal_cents"], 1_000);
    assert_eq!(saved["lines"][1]["landed_unit_cost_cents"], 90);
    assert_eq!(saved["lines"][1]["foc"], true);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 990);

    // A gift says nothing about what goods cost, so a return elsewhere still uses 90.
    let lines = json!([{ "product_id": pen, "qty": 5, "foc": true }, { "product_id": gift, "qty": 1, "foc": true }]);
    t.ok("POST", "/purchases", &first, buy(lines, 0)).await;
    let second = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let back = json!({ "customer_id": customer, "lines": [
        { "product_id": pen, "qty": 1, "unit_price_cents": 1 },
        { "product_id": gift, "qty": 1, "unit_price_cents": 1 }] });
    t.ok("POST", "/returns", &second, back).await;
    let value = format!(
        "SELECT SUM(value_cents) FROM stock WHERE shop_id = {}",
        t.wholesale
    );
    assert_eq!(t.number(&value), 90);
    let price = json!([{ "product_id": pen, "qty": 1 }]);
    t.refused(
        "POST",
        "/purchases",
        &first,
        buy(price, 0),
        "unit_price_required",
    )
    .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn undoing_a_purchase_also_corrects_goods_on_the_way() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 15_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    t.opening(t.retail, pen, 10, 100).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let second = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let wrong = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 90_000 }] });
    let purchase = t.ok("POST", "/purchases", &first, wrong).await["id"].clone();
    let lines = json!([{ "product_id": pen, "qty": 4 }]);
    let send = json!({ "to_shop_id": t.wholesale, "lines": lines });
    let sent = t.ok("POST", "/transfers", &first, send).await["id"].clone();
    let void = format!("/purchases/{purchase}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "typo" }))
        .await;
    assert_adds_up(&t);
    let count = format!("/transfers/{sent}/count");
    t.ok("POST", &count, &second, json!({ "lines": lines }))
        .await;
    assert_eq!(profits(&t).await, [0, 0]);
    assert_eq!(t.number("SELECT SUM(value_cents) FROM stock"), 1_000);
    assert_adds_up(&t);
}

#[tokio::test]
async fn text_that_looks_the_same_is_found_and_never_doubled() {
    let t = Shops::open().await;
    let product = |code: &str, name: &str| json!({ "code": code, "name": name, "brand": "Sun", "sale_unit": "pcs" });
    let add = |body| t.ok("POST", "/products", &t.owner, body);
    add(product("8850", "ကော်ဖီမစ် ထုပ်")).await;
    add(product("N1", "ခွင\u{1037}\u{103A} 100% A_B")).await;
    for q in [
        "၈၈၅၀",
        "ကော်ဖီ မစ်",
        "မစ်ထုပ်",
        "ထုပ် ကော်ဖီ",
        "sun ထုပ်",
        "ခွင\u{103A}\u{1037}",
        "100%",
        "a_b",
    ] {
        let q: String = q.bytes().map(|byte| format!("%{byte:02X}")).collect();
        let found = t
            .ok("GET", &format!("/products?q={q}"), &t.owner, Value::Null)
            .await;
        assert_eq!(found.as_array().unwrap().len(), 1, "{q}: {found}");
    }
    for code in ["8850\u{200B}", "၈၈၅၀"] {
        let detail = t
            .refused(
                "POST",
                "/products",
                &t.owner,
                product(code, "B"),
                "already_exists",
            )
            .await;
        assert_eq!(detail["product_id"], 1);
    }
    let none = t
        .ok("GET", "/products?q=a%25b", &t.owner, Value::Null)
        .await;
    assert_eq!(none, json!([]));
}

#[tokio::test]
async fn relinking_to_an_older_piece_cannot_reuse_a_pack_version() {
    let t = Shops::open().await;
    let cheap = t.product("A", json!({"1":100})).await;
    let dear = t.product("B", json!({"1":200})).await;
    let pack = t.product("BOX", json!({})).await;
    let path = format!("/products/{pack}");
    let link = format!("{path}/link");
    t.ok(
        "PUT",
        &link,
        &t.owner,
        json!({"base_product_id":dear,"units":6}),
    )
    .await;
    let mut edit = t.ok("GET", &path, &t.owner, Value::Null).await;
    assert_eq!(edit["prices"]["1"], 1_200);
    // The next link revision rises by exactly what the piece price revision loses.
    t.product("C", json!({})).await;
    t.ok(
        "PUT",
        &link,
        &t.owner,
        json!({"base_product_id":cheap,"units":6}),
    )
    .await;
    let now = t.ok("GET", &path, &t.owner, Value::Null).await;
    assert!(now["version"].as_i64().unwrap() > edit["version"].as_i64().unwrap());
    for field in ["id", "base", "packs", "own_prices", "stock_here"] {
        edit.as_object_mut().unwrap().remove(field);
    }
    edit["name"] = json!("New box");
    t.refused("PUT", &path, &t.owner, edit, "changed_since")
        .await;
    assert_eq!(now["prices"]["1"], 600);
    assert_eq!(t.ok("GET", &path, &t.owner, Value::Null).await, now);
    t.ok("PUT", &link, &t.owner, Value::Null).await;
    let unlinked = t.ok("GET", &path, &t.owner, Value::Null).await;
    assert!(unlinked["version"].as_i64().unwrap() > now["version"].as_i64().unwrap());
    assert_eq!(unlinked["prices"], now["prices"]);
}

#[tokio::test]
async fn signed_out_requests_are_refused_before_parsing_the_voucher_or_customer_query() {
    let t = Shops::open().await;
    t.call("POST", "/logout", &t.owner, Value::Null).await;
    for path in ["/sales/abc", "/parties/customers?limit=no"] {
        t.refused("GET", path, &t.owner, Value::Null, "unauthorized")
            .await;
    }
}

#[tokio::test]
async fn till_search_and_count_match_the_product_list_for_pieces_and_packs() {
    let t = Shops::open().await;
    let staff = t.staff("seller", &[t.retail], false).await;
    let piece = t.product("PEN", json!({"1": 103, "4": 90})).await;
    let big = t.product("PEN12", json!({"2": 500, "4": 0})).await;
    let small = t.product("PEN6", json!({})).await;
    let empty = t.product("PEN0", json!({})).await;
    for (id, units) in [(big, 12), (small, 6)] {
        t.ok(
            "PUT",
            &format!("/products/{id}/link"),
            &t.owner,
            json!({"base_product_id":piece,"units":units}),
        )
        .await;
    }
    t.opening(t.retail, piece, 17, 52).await;
    let path = format!("/products?ids={piece},{big},{small},{empty}&counting=true");
    let products = t.ok("GET", &path, &staff, Value::Null).await;
    for (at, code) in ["pen", "PEN12", "pen6", "PEN0"].iter().enumerate() {
        let mut wanted = products[at].clone();
        wanted["exact"] = json!(true);
        let path = format!("/products?q={code}&counting=true");
        let scanned = t.ok("GET", &path, &staff, Value::Null).await;
        assert_eq!(scanned, json!([wanted]));
    }
    let named = t
        .ok(
            "GET",
            "/products?q=product&counting=true",
            &staff,
            Value::Null,
        )
        .await;
    assert_eq!(named.as_array().unwrap().len(), 4);
    for mut product in named.as_array().unwrap().iter().cloned() {
        assert_eq!(
            product.as_object_mut().unwrap().remove("exact"),
            Some(json!(false))
        );
        assert!(products.as_array().unwrap().contains(&product));
    }

    let spaced = t.product("PEN BOX", json!({"1":700})).await;
    let found = t
        .ok("GET", "/products?q=pen%20box", &staff, Value::Null)
        .await;
    assert_eq!(found.as_array().unwrap().len(), 1);
    assert_eq!(found[0]["id"], spaced);
    assert_eq!(found[0]["exact"], true);
    let broad = t
        .ok("GET", "/products?q=product", &staff, Value::Null)
        .await;
    assert_eq!(broad.as_array().unwrap().len(), 5);
    assert!(
        broad
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["exact"] == false)
    );
}

#[tokio::test]
async fn repeated_searches_and_scans_follow_each_shops_sales_and_prices() {
    let t = Shops::open().await;
    let piece = t
        .product("PEN", json!({ "1": 100, "2": 90, "3": 80 }))
        .await;
    let pack = t.product("PENBOX", json!({ "3": 440, "1": 550 })).await;
    let seller = t.login("owner", "owner-password", Some(t.retail)).await;
    let other = t.login("owner", "owner-password", Some(t.wholesale)).await;
    t.opening(t.retail, piece, 19, 50).await;
    t.opening(t.wholesale, piece, 6, 50).await;
    let link = json!({ "base_product_id": piece, "units": 6 });
    t.ok("PUT", &format!("/products/{pack}/link"), &seller, link)
        .await;
    let search = async |token: &str| {
        let found = t.ok("GET", "/products?q=penbo", token, Value::Null).await;
        assert_eq!(found[0]["exact"], false);
        assert_eq!(found[0]["id"], pack);
        found[0].clone()
    };
    let before = search(&seller).await;
    assert_eq!(before["stock_here"], 3);
    assert_eq!(before["own_prices"], json!([1, 3]));
    assert_eq!(before["prices"], json!({ "1": 550, "2": 540, "3": 440 }));
    assert_eq!(search(&other).await["stock_here"], 1);
    assert_eq!(search(&t.owner).await["stock_here"], Value::Null);
    t.ok(
        "PUT",
        &format!("/products/{piece}/prices"),
        &seller,
        json!({ "2": 85 }),
    )
    .await;
    let fresh = search(&seller).await;
    assert_eq!(fresh["prices"]["2"], 510);
    assert_ne!(fresh["version"], before["version"]);
    let sale = json!({ "paid_cents": 1160, "lines": [
        { "product_id": pack, "qty": 1, "price_level": 2 },
        { "product_id": piece, "qty": 1 },
        { "product_id": pack, "qty": 1 }] });
    t.ok("POST", "/sales", &seller, sale).await;
    let mut after = search(&seller).await;
    assert_eq!(after["stock_here"], 1);
    assert_eq!(after["base"]["stock_here"], 6);
    after["exact"] = json!(true);
    let scan = t
        .ok("GET", "/products?q=penbox", &seller, Value::Null)
        .await;
    assert_eq!(scan, json!([after]));
    assert_adds_up(&t);
}

#[tokio::test]
async fn an_order_can_name_the_same_product_by_code_barcode_and_part_of_its_name() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let add = |code: &str, barcode: &str, active: bool| {
        json!({
            "code": code, "barcode": barcode, "name": "Blue Pencil",
            "sale_unit": "pcs", "active": active
        })
    };
    let first = t
        .ok("POST", "/products", &t.owner, add("BP1", "901", true))
        .await["id"]
        .clone();
    let other = t
        .ok("POST", "/products", &t.owner, add("BP2", "902", false))
        .await["id"]
        .clone();
    let line = [
        "bp1",
        " blue pencil ",
        " ",
        " ၉၀၁ ",
        "BP2",
        "blue pencil",
        "902",
        "zzz",
        "BP1",
        "901",
    ];
    let body = json!({ "texts": line.repeat(10), "most": 10 });
    let order = t.ok("POST", "/products/likely", &staff, body.clone()).await;
    let exact = &order[0][0];
    assert_eq!(exact["id"], first);
    assert_eq!(exact["exact"], true);
    assert_eq!(exact["points"], 3000);
    let mut similar = order[1][0].clone();
    assert_eq!(similar["exact"], false);
    assert!(similar["points"].as_i64().unwrap() < 1000);
    similar["points"] = json!(3000);
    similar["exact"] = json!(true);
    assert_eq!(&similar, exact);
    assert_eq!(order[4][0]["id"], other);
    assert_eq!(order[4][0]["active"], false);
    assert_eq!(order.as_array().unwrap().len(), 100);
    let expected = json!([
        order[0],
        order[1],
        [],
        order[0],
        order[4],
        order[1],
        order[4],
        [],
        order[0],
        order[0]
    ]);
    assert_eq!(order[1].as_array().unwrap().len(), 1);
    for lines in order.as_array().unwrap().chunks_exact(10) {
        assert_eq!(lines, expected.as_array().unwrap());
    }
    let owner = t.ok("POST", "/products/likely", &t.owner, body).await;
    assert_eq!(owner[1].as_array().unwrap().len(), 2);
    assert_eq!(owner[1][0]["id"], first);
    assert_eq!(owner[1][1]["id"], other);
}

#[tokio::test]
async fn linked_codes_share_a_count_and_keep_their_own_prices_and_stock_units() {
    let t = Shops::open().await;
    let piece = t.product("P", json!({"1":100,"5":80})).await;
    let pack = t.product("PACK", json!({"1":550})).await;
    let pair = t.product("PAIR", json!({})).await;
    for (id, units) in [(pack, 6), (pair, 2)] {
        let link = json!({"base_product_id":piece,"units":units});
        t.ok("PUT", &format!("/products/{id}/link"), &t.owner, link)
            .await;
    }
    let staff = t.staff("a", &[t.retail], false).await;
    let path = format!("/products?ids={pair},{piece},{pack},{pair}&stock=all&counting=true");
    let before = t.ok("GET", &path, &staff, Value::Null).await;
    assert_eq!(before[0]["last_move"], 0);
    assert_eq!(before[0]["own_prices"], json!([]));
    assert_eq!(before[0]["prices"], json!({"1":200,"5":160}));
    assert_eq!(before[2]["prices"], json!({"1":550,"5":480}));
    assert_eq!(before[1]["packs"][0]["id"], pair);
    assert_eq!(before[1]["packs"][1]["id"], pack);
    t.opening(t.retail, piece, 5, 42).await;
    let sale = json!({"lines":[{"product_id":pack, "qty":1}],"paid_cents":550});
    t.ok("POST", "/sales", &staff, sale).await;
    t.trust("a", t.retail, &[]).await;
    let found = t.ok("GET", &path, &staff, Value::Null).await;
    assert_eq!(found.as_array().unwrap().len(), 3);
    assert_ne!(found[0]["last_move"], 0);
    for (index, id) in [pair, piece, pack].into_iter().enumerate() {
        assert_eq!(found[index]["id"], id);
        assert_eq!(found[index]["last_move"], found[0]["last_move"]);
        assert_eq!(found[index]["stock_here"], -1);
        let stock = &found[index]["stock"];
        assert_eq!(stock.as_array().unwrap().len(), 1);
        assert_eq!(stock[0]["shop_id"], t.retail);
        assert!(stock[0].get("unit_cost_cents").is_none());
    }
    assert_eq!(found[0]["stock"][0]["loose_qty"], 1);
    assert_eq!(found[2]["stock"][0]["loose_qty"], 5);
    assert_adds_up(&t);
}

#[tokio::test]
async fn half_remembered_and_short_names_find_the_goods() {
    let t = Shops::open().await;
    for (code, name) in [
        ("RB1", "5 River Bend Math"),
        ("RB2", "6 River Bend Math"),
        ("RB3", "6 River Bend Science"),
    ] {
        let body = json!({ "code": code, "name": name, "sale_unit": "pcs" });
        t.ok("POST", "/products", &t.owner, body).await;
    }
    let first = async |q: &str| {
        let path = format!("/products?q={}", q.replace(' ', "%20"));
        let found = t.ok("GET", &path, &t.owner, Value::Null).await;
        found[0]["code"].as_str().unwrap_or("nothing").to_owned()
    };
    assert_eq!(first("6 rivr math").await, "RB2");
    assert_eq!(first("hb 6").await, "nothing");

    let short = json!({ "short": " HB ", "means": "River Bend" });
    let id = t.ok("POST", "/short-names", &t.owner, short.clone()).await["id"].clone();
    let again = t.refused("POST", "/short-names", &t.owner, short, "already_exists");
    assert_eq!(again.await["field"], "short");
    assert_ne!(first("hb 6").await, "nothing");
    assert_eq!(first("hb 6 science").await, "RB3");
    for most in [1, 2, 1] {
        let body = json!({ "texts": ["river bend"], "most": most });
        let found = t.ok("POST", "/products/likely", &t.owner, body).await;
        assert_eq!(found[0].as_array().unwrap().len(), most);
    }
    let copy = t.ok("GET", "/copy", &t.owner, Value::Null).await;
    assert_eq!(copy["short_names"], json!([["hb", "River Bend"]]));

    let texts = json!({ "texts": ["hb 6 scence", "", "rb1", "wxyz"], "most": 2 });
    let found = t.ok("POST", "/products/likely", &t.owner, texts).await;
    let codes = |list: &Value| -> Vec<Value> {
        let list = list.as_array().unwrap();
        list.iter().map(|product| product["code"].clone()).collect()
    };
    assert_eq!(codes(&found[0])[0], "RB3");
    let points = |at: usize| found[0][at]["points"].as_i64().unwrap();
    assert!(points(0) > 700 && points(0) - points(1) > 100, "{found}");
    assert_eq!(codes(&found[2]), ["RB1"]);
    assert_eq!(found[2][0]["points"], 3000);
    assert_eq!((&found[1], &found[3]), (&json!([]), &json!([])));
    let many = json!({ "texts": vec!["pen"; 101], "most": 2 });
    t.refused(
        "POST",
        "/products/likely",
        &t.owner,
        many,
        "too_many_at_once",
    )
    .await;

    let two = json!({ "short": "h b", "means": "River Bend" });
    t.refused("POST", "/short-names", &t.owner, two, "short_is_one_word")
        .await;
    let long = json!({ "short": "lg", "means": "one two three four five six seven" });
    t.refused("POST", "/short-names", &t.owner, long, "means_too_long")
        .await;
    let listed = t.ok("GET", "/short-names", &t.owner, Value::Null).await;
    let off = json!({ "short": "hb", "means": "River Bend", "active": false,
        "version": listed[0]["version"] });
    let path = format!("/short-names/{id}");
    t.ok("PUT", &path, &t.owner, off).await;
    assert_eq!(first("hb 6").await, "nothing");
}

#[tokio::test]
async fn an_off_sale_product_can_be_found_and_put_back_by_name() {
    let t = Shops::open().await;
    let body = json!({ "code": "P1", "name": "Soap", "sale_unit": "pcs", "active": false });
    let id = t.ok("POST", "/products", &t.owner, body).await["id"].clone();
    let staff = t.staff("a", &[t.retail], false).await;
    let hidden = t.ok("GET", "/products?q=soa", &staff, Value::Null).await;
    assert_eq!(hidden, json!([]));
    let found = t.ok("GET", "/products?q=soa", &t.owner, Value::Null).await;
    assert_eq!(found[0]["id"], id);
    let again = t.ok("GET", "/products?q=soa", &staff, Value::Null).await;
    assert_eq!(again, json!([]));
    let mut whole = json!({});
    let shown = t
        .ok("GET", &format!("/products/{id}"), &t.owner, Value::Null)
        .await;
    let fields = [
        "code",
        "barcode",
        "name",
        "brand",
        "group",
        "subgroup",
        "sale_unit",
        "purchase_unit",
        "units_per_purchase_unit",
    ];
    for field in fields {
        whole[field] = shown[field].clone();
    }
    let detail = t
        .refused(
            "PUT",
            &format!("/products/{id}"),
            &t.owner,
            whole.clone(),
            "all_fields_required",
        )
        .await;
    assert_eq!(detail["missing"], json!(["active", "photo_url"]));
    whole["active"] = json!(true);
    whole["photo_url"] = Value::Null;
    t.ok("PUT", &format!("/products/{id}"), &t.owner, whole)
        .await;
    let found = t.ok("GET", "/products?q=soa", &staff, Value::Null).await;
    assert_eq!(found[0]["active"], true);
}

#[tokio::test]
async fn every_error_has_the_same_shape() {
    let t = Shops::open().await;
    let nothing = Value::Null;
    for (method, path, body, code) in [
        (
            "POST",
            "/login",
            json!({ "username": "a" }),
            "invalid_request",
        ),
        ("GET", "/sales/abc", nothing.clone(), "invalid_request"),
        (
            "GET",
            "/sales?before_id=x",
            nothing.clone(),
            "invalid_request",
        ),
        ("GET", "/nowhere", nothing.clone(), "not_found"),
        ("DELETE", "/sales", nothing.clone(), "method_not_allowed"),
    ] {
        t.refused(method, path, &t.owner, body, code).await;
    }
}

#[tokio::test]
async fn a_loose_return_ignores_the_cost_of_a_voided_purchase() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 150_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let customer = t.party("customers", "09111111").await;
    t.opening(t.retail, pen, 1, 100_000).await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 150_000 });
    t.ok("POST", "/sales", &owner, sale).await;
    let wrong = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 10_000_000 }] });
    let purchase = t.ok("POST", "/purchases", &owner, wrong).await["id"].clone();
    t.ok(
        "POST",
        &format!("/purchases/{purchase}/void"),
        &owner,
        json!({ "reason": "typo" }),
    )
    .await;
    let back = json!({ "customer_id": customer,
        "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 150_000 }] });
    t.ok("POST", "/returns", &owner, back).await;
    let report = t.ok("GET", "/reports/profit", &owner, Value::Null).await;
    assert_eq!(report["shops"][0]["net_profit_cents"], 0);
}

#[tokio::test]
async fn long_searches_and_letter_case_are_handled() {
    let t = Shops::open().await;
    let long = "x".repeat(20_000);
    assert_eq!(
        t.ok("GET", &format!("/products?q={long}"), &t.owner, Value::Null)
            .await,
        json!([])
    );
    let product = |code: &str, barcode: Value| json!({ "code": code, "barcode": barcode, "name": "N", "sale_unit": "pcs" });
    t.ok("POST", "/products", &t.owner, product("Q1", json!("ABC")))
        .await;
    t.refused(
        "POST",
        "/products",
        &t.owner,
        product("abc", Value::Null),
        "already_exists",
    )
    .await;
    t.sql("INSERT INTO stock_moves (shop_id, product_id, business_date, kind, ref_id, qty, value_cents, user_id,
                                    created_at)
           VALUES (1, 1, '2026-01-01', 'sale', 999, 0, 0, 1, 0)");
    assert_eq!(ops::check(&t.db.address).unwrap().len(), 1);
}

#[tokio::test]
async fn covered_sale_returns_and_corrections_restore_the_actual_cost() {
    for (qty, correct) in [(1, false), (2, false), (1, true), (2, true)] {
        let t = Shops::open().await;
        let pad = t.product("PAD", json!({ "1": 800 })).await;
        let supplier = t.party("suppliers", "09222222").await;
        let other = t.login("owner", "owner-password", Some(t.wholesale)).await;
        let here = t.login("owner", "owner-password", Some(t.retail)).await;
        let buy = |qty: i64, price: i64| {
            json!({ "supplier_id": supplier,
            "lines": [{ "product_id": pad, "qty": qty, "unit_price_cents": price }] })
        };
        t.ok("POST", "/purchases", &other, buy(3, 250)).await;
        let sale = json!({ "lines": [{ "product_id": pad, "qty": 2 }], "paid_cents": 1_600 });
        let sale = t.ok("POST", "/sales", &here, sale).await["id"].clone();
        let line = t.number("SELECT id FROM sale_lines");
        t.ok("POST", "/purchases", &here, buy(5, 400)).await;
        assert_eq!(profits(&t).await, [800, 0]);
        let back = json!([{ "sale_line_id": line, "qty": qty }]);
        if correct {
            let ask = json!({ "sale_id": sale, "reason": "changed_mind", "less": back });
            let id = t.ok("POST", "/corrections", &here, ask).await["id"].clone();
            let approve = format!("/corrections/{id}/approve");
            t.ok(
                "POST",
                &approve,
                &here,
                json!({ "seen_refund_cents": qty * 800 }),
            )
            .await;
        } else {
            let request = json!({ "sale_id": sale, "lines": back });
            t.ok("POST", "/returns", &here, request).await;
        }
        assert_eq!(t.number("SELECT returned_qty FROM sale_lines"), qty);
        assert_eq!(
            t.number("SELECT cost_cents FROM sale_return_lines"),
            400 * qty
        );
        assert_eq!(t.number("SELECT cost_cents FROM sale_lines"), 500);
        let report = t.ok("GET", "/reports/profit", &t.owner, Value::Null).await;
        let shop = &report["shops"][0];
        assert_eq!(shop["cost_corrections_cents"], -300);
        assert_eq!(shop["net_sales_cents"], (2 - qty) * 800);
        assert_eq!(shop["net_profit_cents"], (2 - qty) * 400);
        assert_eq!(t.stock(pad, t.retail).await, 3 + qty);
        assert_eq!(
            t.number("SELECT value_cents FROM stock WHERE shop_id = 1"),
            (3 + qty) * 400
        );
        assert_eq!(
            t.number("SELECT value_cents FROM stock WHERE shop_id = 2"),
            750
        );
        assert_adds_up(&t);
    }
}

#[tokio::test]
async fn covered_sales_keep_fifo_order_and_share_the_last_cent() {
    let t = Shops::open().await;
    let pad = t.product("PAD", json!({ "1": 800 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let sell =
        |qty: i64| json!({ "lines": [{ "product_id": pad, "qty": qty }], "paid_cents": 800 * qty });
    let buy = |qty: i64, price: i64| {
        json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pad, "qty": qty, "unit_price_cents": price }] })
    };
    // No known cost. The first sale takes 101 and 100. The next takes the remaining
    // 100 and two at 51. Returning these three one at a time must restore 202 exactly.
    let first = t.ok("POST", "/sales", &here, sell(2)).await["id"].clone();
    let next = t.ok("POST", "/sales", &here, sell(3)).await["id"].clone();
    t.ok("POST", "/purchases", &here, buy(1, 101)).await;
    t.ok("POST", "/purchases", &here, buy(2, 100)).await;
    t.ok("POST", "/purchases", &here, buy(2, 51)).await;
    let line = t.number("SELECT MAX(id) FROM sale_lines");
    for cost in [67, 67, 68] {
        let back = json!({ "sale_id": next, "lines": [{ "sale_line_id": line, "qty": 1 }] });
        t.ok("POST", "/returns", &here, back).await;
        assert_eq!(
            t.number("SELECT cost_cents FROM sale_return_lines ORDER BY id DESC LIMIT 1"),
            cost
        );
        assert_adds_up(&t);
    }
    let line = t.number("SELECT MIN(id) FROM sale_lines");
    let back = json!({ "sale_id": first, "lines": [{ "sale_line_id": line, "qty": 2 }] });
    t.ok("POST", "/returns", &here, back).await;
    assert_eq!(t.number("SELECT value_cents FROM stock"), 403);
    assert_eq!(profits(&t).await, [0, 0]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn covered_sale_keeps_the_cost_already_returned_before_cover() {
    let t = Shops::open().await;
    let pad = t.product("PAD", json!({ "1": 800 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    t.opening(t.retail, pad, 1, 250).await;
    let sale = json!({ "lines": [{ "product_id": pad, "qty": 3 }], "paid_cents": 2_400 });
    let sale = t.ok("POST", "/sales", &here, sale).await["id"].clone();
    let line = t.number("SELECT id FROM sale_lines");
    let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 1 }] });
    t.ok("POST", "/returns", &here, back.clone()).await;
    let buy = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pad, "qty": 5, "unit_price_cents": 400 }] });
    t.ok("POST", "/purchases", &here, buy).await;
    assert_eq!(profits(&t).await, [950, 0]);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 1_600);
    // The first return kept 250. The other two now share 250 + 400.
    for profit in [475, 0] {
        t.ok("POST", "/returns", &here, back.clone()).await;
        assert_eq!(profits(&t).await, [profit, 0]);
        assert_adds_up(&t);
    }
    assert_eq!(t.number("SELECT value_cents FROM stock"), 2_250);
    assert_eq!(
        t.number("SELECT SUM(cost_cents) FROM sale_return_lines"),
        900
    );
}

#[tokio::test]
async fn covered_sale_cancels_missing_pieces_before_putting_goods_back() {
    for split in [false, true] {
        let t = Shops::open().await;
        let pad = t.product("PAD", json!({ "1": 800 })).await;
        let supplier = t.party("suppliers", "09222222").await;
        let here = t.login("owner", "owner-password", Some(t.retail)).await;
        t.opening(t.wholesale, pad, 3, 250).await;
        let lines = if split {
            json!([{ "product_id": pad, "qty": 1 }, { "product_id": pad, "qty": 1 }])
        } else {
            json!([{ "product_id": pad, "qty": 2 }])
        };
        let sale = json!({ "lines": lines, "paid_cents": 1_600 });
        let sale = t.ok("POST", "/sales", &here, sale).await["id"].clone();
        let buy = json!({ "supplier_id": supplier,
            "lines": [{ "product_id": pad, "qty": 1, "unit_price_cents": 400 }] });
        t.ok("POST", "/purchases", &here, buy).await;
        let lines = if split {
            json!([{ "sale_line_id": 1, "qty": 1 }, { "sale_line_id": 2, "qty": 1 }])
        } else {
            json!([{ "sale_line_id": 1, "qty": 2 }])
        };
        t.ok(
            "POST",
            "/returns",
            &here,
            json!({ "sale_id": sale, "lines": lines }),
        )
        .await;
        assert_eq!(
            t.number("SELECT value_cents FROM stock WHERE shop_id = 1"),
            400
        );
        assert_eq!(profits(&t).await, [0, 0]);
        assert_adds_up(&t);
    }
}

#[tokio::test]
async fn covered_sale_uses_the_replacement_purchase_even_after_another_delivery() {
    let t = Shops::open().await;
    let pad = t.product("PAD", json!({ "1": 800 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    t.opening(t.wholesale, pad, 2, 500).await;
    let sale = json!({ "lines": [{ "product_id": pad, "qty": 2 }], "paid_cents": 1_600 });
    let sale = t.ok("POST", "/sales", &here, sale).await["id"].clone();
    let line = t.number("SELECT id FROM sale_lines");
    let buy = |qty: i64, price: i64| {
        json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pad, "qty": qty, "unit_price_cents": price }] })
    };
    let wrong = t.ok("POST", "/purchases", &here, buy(2, 600)).await["id"].clone();
    t.ok("POST", "/purchases", &here, buy(2, 350)).await;
    t.ok(
        "POST",
        &format!("/purchases/{wrong}/void"),
        &t.owner,
        json!({ "reason": "typo" }),
    )
    .await;
    t.ok("POST", "/purchases", &here, buy(1, 700)).await;
    let mut back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": 2 }] });
    seen::look(&t.db, "POST", "/returns", &mut back);
    for _ in 0..2 {
        let (status, body) = t
            .send(
                "POST",
                "/returns",
                &here,
                "return-after-cover",
                back.clone(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(t.number("SELECT cost_cents FROM sale_return_lines"), 700);
    assert_eq!(
        t.number("SELECT value_cents FROM stock WHERE shop_id = 1"),
        1_400
    );
    assert_eq!(profits(&t).await, [0, 0]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn covered_sale_can_receive_pieces_from_a_pack_on_the_same_return() {
    let t = Shops::open().await;
    let pack = t.product("PACK", json!({ "1": 800 })).await;
    let piece = t.product("PIECE", json!({ "1": 400 })).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    t.opening(t.retail, pack, 1, 600).await;
    let sale = json!({ "lines": [{ "product_id": pack, "qty": 1 },
        { "product_id": piece, "qty": 2 }], "paid_cents": 1_600 });
    let sale = t.ok("POST", "/sales", &here, sale).await["id"].clone();
    let supplier = t.party("suppliers", "09222222").await;
    let buy = json!({ "supplier_id": supplier, "lines": [{ "product_id": piece, "qty": 1, "unit_price_cents": 400 }] });
    t.ok("POST", "/purchases", &here, buy).await;
    let link = json!({ "base_product_id": piece, "units": 2 });
    t.ok("PUT", &format!("/products/{pack}/link"), &here, link)
        .await;
    let back = json!({ "sale_id": sale,
        "lines": [{ "sale_line_id": 1, "qty": 1 }, { "sale_line_id": 2, "qty": 2 }] });
    t.ok("POST", "/returns", &here, back).await;
    assert_eq!(t.number("SELECT SUM(value_cents) FROM stock"), 1_000);
    assert_eq!(profits(&t).await, [0, 0]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn goods_the_computer_does_not_know_can_be_sold_until_the_owner_says_no() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let new = t.product("NEW", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let sell = |product: i64, qty: i64| json!({ "lines": [{ "product_id": product, "qty": qty }], "paid_cents": qty * 1_000 });
    let buy = |product: i64, qty: i64, price: i64| {
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": product, "qty": qty, "unit_price_cents": price }] })
    };
    // Two are known at 100 each. The other three are taken to cost the same.
    t.opening(t.retail, pen, 2, 100).await;
    t.ok("POST", "/sales", &staff, sell(pen, 5)).await;
    assert_eq!(t.stock(pen, t.retail).await, -3);
    assert_eq!(profits(&t).await, [4_500, 0]);
    assert_adds_up(&t);
    let low = t
        .ok("GET", "/stock-below-zero", &t.owner, Value::Null)
        .await;
    assert_eq!(low[0]["product_id"], pen);
    assert_eq!(low[0]["qty"], -3);

    // One comes at 130 and ten at 120. The three sold early really cost 370.
    t.ok("POST", "/purchases", &first, buy(pen, 1, 130)).await;
    assert_eq!(t.number("SELECT value_cents FROM stock"), -200);
    t.ok("POST", "/purchases", &first, buy(pen, 10, 120)).await;
    assert_eq!(t.stock(pen, t.retail).await, 8);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 960);
    assert_eq!(profits(&t).await, [4_430, 0]);
    assert_adds_up(&t);

    // Voiding a purchase, then selling below zero again, still adds up when all is replayed.
    let gone = t.ok("POST", "/purchases", &first, buy(pen, 2, 500)).await["id"].clone();
    let void = format!("/purchases/{gone}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "twice" }))
        .await;
    assert_eq!(t.number("SELECT value_cents FROM stock"), 960);
    t.ok("POST", "/sales", &staff, sell(pen, 11)).await;
    assert_eq!(t.number("SELECT value_cents FROM stock"), -360);
    assert_adds_up(&t);
    t.ok("POST", "/purchases", &first, buy(pen, 11, 120)).await;
    assert_eq!(t.number("SELECT value_cents FROM stock"), 960);
    assert_eq!(profits(&t).await, [14_110, 0]);

    // Nobody knows what these cost until they are entered.
    t.ok("POST", "/sales", &staff, sell(new, 1)).await;
    t.ok("POST", "/purchases", &first, buy(new, 2, 400)).await;
    assert_eq!(profits(&t).await, [14_110 + 600, 0]);

    // Goods that are not there cannot be sent, and the owner can stop such sales.
    let send = json!({ "to_shop_id": t.wholesale, "lines": [{ "product_id": pen, "qty": 9 }] });
    t.refused("POST", "/transfers", &staff, send, "not_enough_stock")
        .await;
    let shop = json!({ "code": "A", "name": "Shop A", "history_days": 1, "default_price_level": 1,
        "scan_asks_qty": true, "sell_without_stock": false, "takes_all_payments": false, "uses_customer_prices": false });
    t.ok("PUT", &format!("/shops/{}", t.retail), &t.owner, shop)
        .await;
    let detail = t
        .refused("POST", "/sales", &staff, sell(pen, 9), "not_enough_stock")
        .await;
    assert_eq!(detail["on_hand"], 8);
    assert_adds_up(&t);
}

#[tokio::test]
async fn packs_sold_below_zero_can_still_be_linked() {
    let t = Shops::open().await;
    let book = t.product("BOOK", json!({ "1": 100 })).await;
    let dozen = t.product("DOZEN", json!({ "1": 1_200 })).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    t.opening(t.retail, book, 5, 50).await;
    t.opening(t.retail, dozen, 1, 660).await;
    let sale = json!({ "lines": [{ "product_id": dozen, "qty": 2 }], "paid_cents": 2_400 });
    t.ok("POST", "/sales", &first, sale).await;
    let link = json!({ "base_product_id": book, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &first, link)
        .await;
    assert_eq!(t.stock(book, t.retail).await, -7);
    let shown = t
        .ok("GET", &format!("/products/{dozen}"), &first, Value::Null)
        .await;
    assert_eq!(shown["stock_here"], -1);
    assert_eq!(shown["base"]["stock_here"], -7);
    // The dozen was taken to cost 660, but twelve books cost 600.
    assert_eq!(profits(&t).await, [2_400 - 660 - 660 + 60, 0]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn staff_only_do_and_see_what_the_owner_allows() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let customer = t.party("customers", "09111111").await;
    let supplier = t.party("suppliers", "09222222").await;
    t.opening(t.retail, pen, 50, 60).await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.retail], false).await;
    let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 1 }],
        "paid_cents": 50, "due_cents": 50, "remark": " first one " });
    let sold = t.ok("POST", "/sales", &ann, sale.clone()).await;
    let buy = json!({ "supplier_id": supplier, "remark": "late truck",
        "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 60 }] });
    let bought = t.ok("POST", "/purchases", &ann, buy.clone()).await;
    let expense = json!({ "category": "Tea", "amount_cents": 5 });
    t.ok("POST", "/expenses", &ann, expense.clone()).await;
    let shown = t
        .ok("GET", &format!("/sales/{}", sold["id"]), &ann, Value::Null)
        .await;
    assert_eq!(shown["remark"], "first one");
    let list = t.ok("GET", "/purchases", &ann, Value::Null).await;
    assert_eq!(list[0]["remark"], "late truck");

    // Nothing Ann made shows up for Bob, in any list or by its number.
    let recent = format!("/products/{pen}/recent-sales");
    for path in [
        "/sales",
        "/receipts",
        "/returns",
        "/purchases",
        "/expenses",
        &recent,
    ] {
        assert_eq!(
            t.ok("GET", path, &bob, Value::Null).await,
            json!([]),
            "{path}"
        );
    }
    for path in [
        format!("/sales/{}", sold["id"]),
        format!("/purchases/{}", bought["id"]),
    ] {
        t.refused("GET", &path, &bob, Value::Null, "not_found")
            .await;
    }
    // Totals, profit, costs and accounts are closed to both.
    for (path, right) in [
        ("/reports/today", json!("can_see_totals")),
        ("/reports/profit", json!("can_see_profit")),
        ("/reports/sales-profit", json!("can_see_profit")),
        ("/reports/debts", json!("can_see_profit")),
        ("/staff", Value::Null),
        ("/stock-below-zero", Value::Null),
    ] {
        let detail = t.refused("GET", path, &ann, Value::Null, "forbidden").await;
        assert_eq!(detail["right"], right, "{path}");
    }
    let me = t.ok("GET", "/me", &ann, Value::Null).await;
    assert_eq!(me["can_sell"], true);
    assert_eq!(me["can_see_totals"], false);
    assert_eq!(me["today"].as_str().unwrap().len(), 10);

    // A return finds the sale by the number on the receipt, but not a whole day of them.
    let number = format!("/sales/by-number/{}", sold["number"].as_str().unwrap());
    for _ in 0..30 {
        t.ok("GET", &number, &bob, Value::Null).await;
    }
    t.refused("GET", &number, &bob, Value::Null, "too_many_lookups")
        .await;
    t.ok("GET", &number, &ann, Value::Null).await;

    // With no rights at all, every kind of work is refused.
    t.trust("bob", t.retail, &[]).await;
    let line = json!([{ "product_id": pen, "qty": 1 }]);
    let person = json!({ "name": "N", "phone": "09333333", "address": "" });
    let back = json!({ "sale_id": sold["id"], "lines": [{ "sale_line_id": 1, "qty": 1 }] });
    let null = Value::Null;
    for (method, path, body, right) in [
        ("POST", "/sales".to_owned(), sale, "can_sell"),
        ("POST", "/purchases".into(), buy.clone(), "can_purchase"),
        ("POST", "/purchases/preview".into(), buy, "can_purchase"),
        (
            "GET",
            "/parties/suppliers".into(),
            null.clone(),
            "can_purchase",
        ),
        (
            "POST",
            "/parties/suppliers".into(),
            person.clone(),
            "can_purchase",
        ),
        (
            "POST",
            "/parties/customers".into(),
            person.clone(),
            "can_add_customers",
        ),
        (
            "PUT",
            format!("/parties/customers/{customer}"),
            person,
            "can_add_customers",
        ),
        (
            "GET",
            format!("/customers/{customer}/unpaid"),
            null.clone(),
            "can_collect_debts",
        ),
        (
            "POST",
            format!("/sales/{}/receipts", sold["id"]),
            json!({ "amount_cents": 1 }),
            "can_collect_debts",
        ),
        ("GET", number, null.clone(), "can_take_returns"),
        ("POST", "/returns".into(), back, "can_take_returns"),
        (
            "POST",
            "/transfers".into(),
            json!({ "to_shop_id": t.wholesale, "lines": line }),
            "can_transfer",
        ),
        ("GET", "/transfers".into(), null.clone(), "can_transfer"),
        ("POST", "/expenses".into(), expense, "can_enter_expenses"),
        (
            "POST",
            "/parked".into(),
            json!({ "kind": "sale", "body": {} }),
            "can_sell",
        ),
        (
            "PUT",
            format!("/products/{pen}/link"),
            null,
            "can_change_prices",
        ),
    ] {
        let detail = t.refused(method, &path, &bob, body, "forbidden").await;
        assert_eq!(detail["right"], right, "{method} {path}");
    }

    // Each view opens with its own right, and only for this shop.
    t.trust(
        "bob",
        t.retail,
        &["see_all_vouchers", "see_totals", "see_profit"],
    )
    .await;
    assert_eq!(
        t.ok("GET", "/sales", &bob, Value::Null).await[0]["sold_by"],
        "ann"
    );
    assert_eq!(
        t.ok("GET", "/purchases", &bob, Value::Null).await,
        json!([])
    );
    assert_eq!(
        t.ok("GET", "/reports/today", &bob, Value::Null).await["vouchers"],
        1
    );
    let profit = t.ok("GET", "/reports/profit", &bob, Value::Null).await;
    assert_eq!(profit["shops"].as_array().unwrap().len(), 1);
    let other = format!("/reports/profit?shop_id={}", t.wholesale);
    t.refused("GET", &other, &bob, Value::Null, "forbidden")
        .await;
    assert_eq!(
        t.ok("GET", "/reports/debts", &bob, Value::Null).await[0]["due_cents"],
        50
    );
    let stock = format!("/products/{pen}/stock");
    let rows = t.ok("GET", &stock, &bob, Value::Null).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert!(rows[0].get("unit_cost_cents").is_none());
    t.trust(
        "bob",
        t.retail,
        &["see_all_vouchers", "see_costs", "see_other_shops_stock"],
    )
    .await;
    assert_eq!(
        t.ok("GET", "/purchases", &bob, Value::Null).await[0]["entered_by"],
        "ann"
    );
    let rows = t.ok("GET", &stock, &bob, Value::Null).await;
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["unit_cost_cents"], 60);
    assert_eq!(rows[0]["on_the_way_qty"], 0);
}

#[tokio::test]
async fn staff_correct_their_own_purchase_on_the_same_day() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.retail], false).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = |price: i64, replaces: Value| {
        json!({ "supplier_id": supplier, "replaces_id": replaces, "reason": "typo",
            "lines": [{ "product_id": pen, "qty": 5, "unit_price_cents": price }] })
    };
    let wrong = t
        .ok("POST", "/purchases", &ann, buy(900, Value::Null))
        .await["id"]
        .clone();
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 4 }], "paid_cents": 4_000 });
    t.ok("POST", "/sales", &ann, sale).await;
    t.refused(
        "POST",
        "/purchases",
        &bob,
        buy(90, wrong.clone()),
        "not_found",
    )
    .await;
    let mut unsaid = buy(90, wrong.clone());
    unsaid["reason"] = json!(" ");
    t.refused("POST", "/purchases", &ann, unsaid, "reason_required")
        .await;
    let right = t
        .ok("POST", "/purchases", &ann, buy(90, wrong.clone()))
        .await["id"]
        .clone();
    assert_eq!(t.stock(pen, t.retail).await, 1);
    assert_eq!(profits(&t).await, [4_000 - 360, 0]);
    let shown = t
        .ok("GET", &format!("/purchases/{wrong}"), &ann, Value::Null)
        .await;
    assert_eq!(shown["voided"], true);
    t.refused("POST", "/purchases", &ann, buy(80, wrong), "already_voided")
        .await;
    assert_adds_up(&t);

    t.sql("UPDATE purchases SET business_date = business_date - 1");
    t.refused(
        "POST",
        "/purchases",
        &ann,
        buy(80, right.clone()),
        "too_late",
    )
    .await;
    t.ok("POST", "/purchases", &first, buy(80, right)).await;
    assert_eq!(profits(&t).await, [4_000 - 320, 0]);
}

#[tokio::test]
async fn an_unfinished_voucher_waits_and_is_saved_once() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    let ann = t.staff("ann", &[t.retail, t.wholesale], false).await;
    let bob = t.staff("bob", &[t.retail], false).await;
    let park = json!({ "kind": "sale", "body": { "lines": [1, "a note"] } });
    let id = t.ok("POST", "/parked", &ann, park.clone()).await["id"].clone();
    let path = format!("/parked/{id}");
    let change = json!({ "body": { "lines": [2] } });
    t.refused("PUT", &path, &bob, change.clone(), "not_found")
        .await;
    t.refused("DELETE", &path, &bob, Value::Null, "not_found")
        .await;
    t.ok("PUT", &path, &ann, change).await;
    let kept = t.ok("GET", "/parked?kind=sale", &ann, Value::Null).await;
    assert_eq!(kept[0]["body"], json!({ "lines": [2] }));
    let elsewhere = t.login("ann", "staff-password", Some(t.wholesale)).await;
    for (token, kind) in [(&bob, "sale"), (&ann, "purchase"), (&elsewhere, "sale")] {
        let path = format!("/parked?kind={kind}");
        assert_eq!(t.ok("GET", &path, token, Value::Null).await, json!([]));
    }
    let sale = |paid: i64| json!({ "parked_id": id, "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": paid });
    // A refused sale leaves it waiting.
    t.refused("POST", "/sales", &ann, sale(99), "total_changed")
        .await;
    t.refused("POST", "/sales", &bob, sale(100), "parked_gone")
        .await;
    t.ok("POST", "/sales", &ann, sale(100)).await;
    t.refused("POST", "/sales", &ann, sale(100), "parked_gone")
        .await;
    assert_eq!(t.stock(pen, t.retail).await, 4);
    let id = t.ok("POST", "/parked", &ann, park).await["id"].clone();
    t.ok("DELETE", &format!("/parked/{id}"), &ann, Value::Null)
        .await;
    assert_eq!(t.number("SELECT COUNT(*) FROM parked"), 0);
}

#[tokio::test]
async fn refusals_do_not_tell_what_others_sold() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let customer = t.party("customers", "09111111").await;
    t.opening(t.retail, pen, 50, 60).await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.retail], false).await;
    let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 3 }],
        "paid_cents": 0, "due_cents": 300 });
    let sold = t.ok("POST", "/sales", &ann, sale).await;
    let id = &sold["id"];
    let back = |qty: i64| json!({ "sale_id": id, "lines": [{ "sale_line_id": 1, "qty": qty }] });
    let pay = |cents: i64| json!({ "amount_cents": cents });
    let receipts = format!("/sales/{id}/receipts");

    let detail = t
        .refused("POST", "/returns", &ann, back(4), "returned_more_than_sold")
        .await;
    assert_eq!(detail["returnable"], 3);
    let detail = t
        .refused("POST", &receipts, &ann, pay(301), "paid_more_than_due")
        .await;
    assert_eq!(detail["due_cents"], 300);
    let number = format!("/sales/by-number/{}", sold["number"].as_str().unwrap());
    let found = t.ok("GET", &number, &bob, Value::Null).await;
    assert_eq!(found["sold_by"], Value::Null);

    // Bob still helps Ann's customer, but his refusals say nothing and are counted.
    let detail = t
        .refused("POST", "/returns", &bob, back(4), "returned_more_than_sold")
        .await;
    assert_eq!(detail, Value::Null);
    t.ok("POST", "/returns", &bob, back(1)).await;
    t.ok("POST", &receipts, &bob, pay(100)).await;
    let unpaid = format!("/customers/{customer}/unpaid");
    assert_eq!(
        t.ok("GET", &unpaid, &bob, Value::Null).await[0]["due_cents"],
        100
    );
    for _ in 3..30 {
        let detail = t
            .refused("POST", &receipts, &bob, pay(101), "paid_more_than_due")
            .await;
        assert_eq!(detail, Value::Null);
    }
    for (method, path, body) in [
        ("POST", receipts.as_str(), pay(1)),
        ("POST", "/returns", back(1)),
        ("GET", &unpaid, Value::Null),
    ] {
        t.refused(method, path, &bob, body, "too_many_lookups")
            .await;
    }
    t.ok("GET", &unpaid, &ann, Value::Null).await;
}

#[tokio::test]
async fn a_purchase_of_the_wrong_goods_can_be_undone_after_early_sales() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let ink = t.product("INK", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let second = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let sell = |qty: i64| json!({ "lines": [{ "product_id": pen, "qty": qty }], "paid_cents": qty * 1_000 });
    let buy = |product: i64, qty: i64, replaces: Value| {
        json!({ "supplier_id": supplier, "replaces_id": replaces, "reason": "typo",
            "lines": [{ "product_id": product, "qty": qty, "unit_price_cents": 80 }] })
    };
    t.opening(t.wholesale, pen, 10, 50).await;
    t.ok("POST", "/sales", &first, sell(3)).await;
    assert_eq!(profits(&t).await, [2_850, 0]);
    // Ten pens were entered, but ink came.
    let wrong = t
        .ok("POST", "/purchases", &first, buy(pen, 10, Value::Null))
        .await["id"]
        .clone();
    assert_eq!(profits(&t).await, [2_760, 0]);
    t.ok("POST", "/purchases", &first, buy(ink, 10, wrong))
        .await;
    assert_eq!(t.stock(pen, t.retail).await, -3);
    assert_eq!(t.stock(ink, t.retail).await, 10);
    assert_eq!(profits(&t).await, [2_850, 0]);
    assert_adds_up(&t);

    // Undoing a purchase in one shop does not change what another shop's early sales cost.
    t.ok("POST", "/purchases", &second, buy(pen, 10, Value::Null))
        .await;
    let extra = t
        .ok("POST", "/purchases", &second, buy(pen, 1, Value::Null))
        .await["id"]
        .clone();
    let void = format!("/purchases/{extra}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "twice" }))
        .await;
    assert_eq!(profits(&t).await, [2_850, 0]);
    assert_adds_up(&t);

    // Where stock must match, goods that were used cannot be taken back.
    let used = t
        .ok("POST", "/purchases", &first, buy(pen, 5, Value::Null))
        .await["id"]
        .clone();
    t.sql("UPDATE shops SET sell_without_stock = false");
    let void = format!("/purchases/{used}/void");
    t.refused(
        "POST",
        &void,
        &t.owner,
        json!({ "reason": "typo" }),
        "goods_already_used",
    )
    .await;
}

#[tokio::test]
async fn returns_before_and_after_a_link_was_removed_share_one_cost() {
    let t = Shops::open().await;
    let pack = t.product("PACK", json!({ "1": 1_000 })).await;
    let piece = t.product("PIECE", json!({ "1": 100 })).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let supplier = t.party("suppliers", "09222222").await;
    let buy = json!({ "supplier_id": supplier, "freight_cents": 100,
        "lines": [{ "product_id": pack, "qty": 7, "unit_price_cents": 0, "foc": true }] });
    t.ok("POST", "/purchases", &first, buy.clone()).await;
    let sale = json!({ "lines": [{ "product_id": pack, "qty": 7 }], "paid_cents": 7_000 });
    let sold = t.ok("POST", "/sales", &first, sale).await["id"].clone();
    let link = format!("/products/{pack}/link");
    let to = json!({ "base_product_id": piece, "units": 12 });
    t.ok("PUT", &link, &first, to).await;
    let back = |qty: i64| json!({ "sale_id": sold, "lines": [{ "sale_line_id": 1, "qty": qty }] });
    t.ok("POST", "/returns", &first, back(3)).await;
    t.ok("PUT", &link, &first, Value::Null).await;
    t.ok("POST", "/returns", &first, back(2)).await;
    // 42 of the 100 went to the pieces, so 71 less 42 comes back now.
    let value = "SELECT value_cents FROM stock WHERE product_id = 1";
    assert_eq!(t.number(value), 29);
    assert_adds_up(&t);
    let extra = t.ok("POST", "/purchases", &first, buy).await["id"].clone();
    let void = format!("/purchases/{extra}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "twice" }))
        .await;
    assert_eq!(t.number(value), 29);
    assert_adds_up(&t);
}

#[tokio::test]
async fn many_products_come_back_from_one_request() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let ink = t.product("INK", json!({ "1": 200 })).await;
    let pack = t.product("INK-12", json!({})).await;
    t.opening(t.retail, ink, 30, 150).await;
    t.opening(t.wholesale, ink, 7, 150).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let link = json!({ "base_product_id": ink, "units": 12 });
    t.ok("PUT", &format!("/products/{pack}/link"), &first, link)
        .await;
    let staff = t.staff("a", &[t.retail], false).await;

    for token in [&first, &staff] {
        let path = format!("/products?ids={pack},999999,{pen},{ink}&stock=all");
        let found = t.ok("GET", &path, token, Value::Null).await;
        assert_eq!(found.as_array().unwrap().len(), 3);
        for (index, id) in [pack, pen, ink].into_iter().enumerate() {
            let mut one = t
                .ok("GET", &format!("/products/{id}"), token, Value::Null)
                .await;
            let path = format!("/products/{id}/stock");
            one["stock"] = t.ok("GET", &path, token, Value::Null).await;
            assert_eq!(found[index], one);
        }
    }
    let ink_here = t.ok("GET", "/products?q=INK&stock=all", &staff, Value::Null);
    let ink_here = ink_here.await;
    assert_eq!(ink_here[0]["exact"], true);
    assert_eq!(ink_here[0]["stock"].as_array().unwrap().len(), 2);
    let plain = t.ok("GET", "/products?q=INK", &staff, Value::Null).await;
    assert!(plain[0].get("stock").is_none());

    for (path, code) in [
        ("/products?ids=1,x".to_owned(), "invalid_ids"),
        ("/products?ids=".to_owned(), "invalid_ids"),
        (
            format!("/products?ids={}", "1,".repeat(500) + "1"),
            "invalid_ids",
        ),
        ("/products?q=INK&stock=here".to_owned(), "invalid_stock"),
    ] {
        t.refused("GET", &path, &staff, Value::Null, code).await;
    }
}

#[tokio::test]
async fn broken_goods_never_reach_the_shelf_until_someone_finds_them_good() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let customer = t.party("customers", "09111111").await;
    t.opening(t.retail, pen, 10, 60).await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let head = t.staff("head", &[t.wholesale], false).await;
    let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 5 }],
        "paid_cents": 500 });
    let sold = t.ok("POST", "/sales", &ann, sale).await["id"].clone();
    let line = |qty: i64, broken: bool| json!({ "sale_line_id": 1, "qty": qty, "broken": broken });
    let back = json!({ "sale_id": sold, "lines": [line(1, false), line(3, true)] });
    let back = t.ok("POST", "/returns", &ann, back).await;
    assert_eq!(back["refund_cents"], 400);
    assert_eq!(t.stock(pen, t.retail).await, 6);
    // One sold for 100, and four left the shelf for good at 60 each.
    assert_eq!(profits(&t).await, [100 - 240, 0]);
    assert_adds_up(&t);
    let shown = t
        .ok(
            "GET",
            &format!("/returns/{}", back["id"]),
            &ann,
            Value::Null,
        )
        .await;
    assert_eq!(shown["lines"][1]["broken"], true);

    // Ann sees what waits. Only someone with the right decides, and only once.
    let list = t.ok("GET", "/broken", &ann, Value::Null).await;
    assert_eq!(list[0]["left_qty"], 3);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(t.ok("GET", "/broken", &head, Value::Null).await, json!([]));
    let path = format!("/broken/{}/check", list[0]["id"]);
    let decide = |qty: i64, outcome: &str| json!({ "qty": qty, "outcome": outcome, "note": "n" });
    let detail = t
        .refused("POST", &path, &head, decide(1, "damaged"), "forbidden")
        .await;
    assert_eq!(detail["right"], "can_check_broken");
    t.trust("head", t.wholesale, &["check_broken"]).await;
    assert_eq!(
        t.ok("GET", "/broken", &head, Value::Null).await[0]["left_qty"],
        3
    );
    t.ok("POST", &path, &head, decide(1, "damaged")).await;
    t.refused("POST", &path, &head, decide(1, "missing"), "forbidden")
        .await;
    t.ok("POST", &path, &head, decide(1, "good")).await;
    let detail = t
        .refused(
            "POST",
            &path,
            &head,
            decide(2, "damaged"),
            "more_than_waiting",
        )
        .await;
    assert_eq!(detail["left_qty"], 1);
    t.ok("POST", &path, &t.owner, decide(1, "missing")).await;
    assert_eq!(t.stock(pen, t.wholesale).await, 1);
    assert_eq!(profits(&t).await, [100 - 240, 60]);
    assert_adds_up(&t);
    let done = t.ok("GET", "/broken/checked", &head, Value::Null).await;
    assert_eq!(done.as_array().unwrap().len(), 3);
    assert!(done[0].get("cost_cents").is_none() && done[0].get("checked_by").is_none());
    let done = t.ok("GET", "/broken/checked", &t.owner, Value::Null).await;
    assert_eq!(
        (&done[2]["cost_cents"], &done[2]["outcome"]),
        (&json!(60), &json!("damaged"))
    );

    // The rest of the sale comes back at its own cost, also after broken ones.
    let rest = json!({ "sale_id": sold, "lines": [line(1, false)] });
    t.ok("POST", "/returns", &ann, rest).await;
    assert_eq!(
        t.number("SELECT value_cents FROM stock WHERE shop_id = 1"),
        420
    );
    // Without a voucher, the shop loses what it paid back.
    t.trust("ann", t.retail, &["take_old_returns"]).await;
    let loose = json!({ "customer_id": customer, "lines": [
        { "product_id": pen, "qty": 1, "unit_price_cents": 90, "broken": true }] });
    t.ok("POST", "/returns", &ann, loose).await;
    assert_eq!(profits(&t).await, [-180 - 90, 60]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn broken_history_shares_every_cent_even_across_pages() {
    let t = Shops::open().await;
    let item = t.product("P", json!({"1": 200})).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let supplier = t.party("suppliers", "09222222").await;
    for (qty, price) in [(102, 100), (1, 200)] {
        t.ok(
            "POST",
            "/purchases",
            &here,
            json!({"supplier_id":supplier,
            "lines":[{"product_id":item,"qty":qty,"unit_price_cents":price}]}),
        )
        .await;
    }
    let sale = t
        .ok(
            "POST",
            "/sales",
            &here,
            json!({"paid_cents":20600,
        "lines":[{"product_id":item,"qty":103}]}),
        )
        .await;
    // The first piece is already back. The rest wait for inspection.
    let back = t
        .ok(
            "POST",
            "/returns",
            &here,
            json!({"sale_id":sale["id"],"lines":[
        {"sale_line_id":1,"qty":1}, {"sale_line_id":1,"qty":102,"broken":true}]}),
        )
        .await;
    assert_eq!(back["refund_cents"], 20600);
    for _ in 0..102 {
        t.ok(
            "POST",
            "/broken/2/check",
            &here,
            json!({"qty":1,"outcome":"good"}),
        )
        .await;
    }
    let first = t.ok("GET", "/broken/checked", &here, Value::Null).await;
    assert_eq!(first.as_array().unwrap().len(), 100);
    let path = format!("/broken/checked?before_id={}", first[99]["id"]);
    let rest = t.ok("GET", &path, &here, Value::Null).await;
    assert_eq!(rest.as_array().unwrap().len(), 2);
    let mut value = 100; // The first piece, returned intact.
    let checks = rest
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .chain(first.as_array().unwrap().iter().rev());
    for (i, check) in checks.enumerate() {
        value += check["cost_cents"].as_i64().unwrap();
        assert_eq!(value, 10_400 * (i as i64 + 2) / 103);
    }
    assert_eq!(value, t.number("SELECT value_cents FROM stock"));
    assert_adds_up(&t);
}

#[tokio::test]
async fn broken_history_can_show_a_whole_large_line() {
    let t = Shops::open().await;
    let item = t.product("P", json!({"1": 100_000})).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let qty = 10_000_000;
    let value = 1_000_000_000_000_i64;
    t.opening(t.retail, item, qty, 100_000).await;
    let sale = t
        .ok(
            "POST",
            "/sales",
            &here,
            json!({"paid_cents":value,
        "lines":[{"product_id":item,"qty":qty}]}),
        )
        .await;
    t.ok(
        "POST",
        "/returns",
        &here,
        json!({"sale_id":sale["id"],
        "lines":[{"sale_line_id":1,"qty":qty,"broken":true}]}),
    )
    .await;
    t.ok(
        "POST",
        "/broken/1/check",
        &here,
        json!({"qty":qty,"outcome":"good"}),
    )
    .await;
    let history = t.ok("GET", "/broken/checked", &here, Value::Null).await;
    assert_eq!(history[0]["cost_cents"], value);
    assert_eq!(t.number("SELECT value_cents FROM stock"), value);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_replayed_history_skips_broken_goods() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = |price: i64| {
        json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 7, "unit_price_cents": price }] })
    };
    t.ok("POST", "/purchases", &first, buy(10)).await;
    let wrong = t.ok("POST", "/purchases", &first, buy(1_000)).await["id"].clone();
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 5 }], "paid_cents": 500 });
    let sold = t.ok("POST", "/sales", &first, sale).await["id"].clone();
    let back = json!({ "sale_id": sold, "lines": [
        { "sale_line_id": 1, "qty": 2, "broken": true }, { "sale_line_id": 1, "qty": 1 }] });
    t.ok("POST", "/returns", &first, back).await;
    let void = format!("/purchases/{wrong}/void");
    t.ok("POST", &void, &t.owner, json!({ "reason": "typo" }))
        .await;
    assert_eq!(t.stock(pen, t.retail).await, 3);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 30);
    assert_eq!(profits(&t).await, [200 - 40, 0]);
    assert_adds_up(&t);
}

#[tokio::test]
async fn what_a_supplier_is_owed_follows_every_payment() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = |qty: i64, paid: Value, replaces: Value| {
        json!({ "supplier_id": supplier, "freight_cents": 70, "paid_cents": paid,
            "replaces_id": replaces, "reason": "typo",
            "lines": [{ "product_id": pen, "qty": qty, "unit_price_cents": 50 }] })
    };
    let full = t
        .ok("POST", "/purchases", &ann, buy(2, Value::Null, Value::Null))
        .await;
    assert_eq!(
        (&full["paid_cents"], &full["due_cents"]),
        (&json!(100), &json!(0))
    );
    let detail = t
        .refused(
            "POST",
            "/purchases",
            &ann,
            buy(2, json!(101), Value::Null),
            "paid_more_than_due",
        )
        .await;
    assert_eq!(detail["due_cents"], 100);
    let part = t
        .ok("POST", "/purchases", &ann, buy(10, json!(200), Value::Null))
        .await;
    assert_eq!(part["due_cents"], 300);

    let unpaid = format!("/suppliers/{supplier}/unpaid");
    let pay = format!("/purchases/{}/payments", part["id"]);
    for (method, path) in [
        ("GET", &*unpaid),
        ("GET", "/reports/supplier-debts"),
        ("POST", &*pay),
    ] {
        let body = if method == "POST" {
            json!({ "amount_cents": 1 })
        } else {
            Value::Null
        };
        let detail = t.refused(method, path, &ann, body, "forbidden").await;
        assert_eq!(detail["right"], "can_pay_suppliers");
    }
    t.trust(
        "ann",
        t.retail,
        &["pay_suppliers", "purchase", "correct_purchases"],
    )
    .await;
    let amount = |cents: i64| json!({ "amount_cents": cents });
    t.refused("POST", &pay, &ann, amount(301), "paid_more_than_due")
        .await;
    assert_eq!(
        t.ok("POST", &pay, &ann, amount(120)).await["due_cents"],
        180
    );
    assert_eq!(
        t.ok("GET", &unpaid, &ann, Value::Null).await[0]["due_cents"],
        180
    );
    let debts = t
        .ok("GET", "/reports/supplier-debts", &t.owner, Value::Null)
        .await;
    assert_eq!(
        (&debts[0]["due_cents"], &debts[0]["vouchers"]),
        (&json!(180), &json!(1))
    );
    let today = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(today["paid_to_suppliers_cents"], 420);

    // Nine came, not ten. What was paid stays paid.
    let fixed = t
        .ok(
            "POST",
            "/purchases",
            &ann,
            buy(9, Value::Null, part["id"].clone()),
        )
        .await;
    assert_eq!(
        (&fixed["paid_cents"], &fixed["due_cents"]),
        (&json!(320), &json!(130))
    );
    assert_eq!(
        t.number("SELECT COUNT(*) FROM supplier_payments WHERE NOT voided"),
        3
    );
    let payments = t.ok("GET", "/supplier-payments", &ann, Value::Null).await;
    assert_eq!(payments[0]["purchase_number"], fixed["number"]);
    let void = format!("/supplier-payments/{}/void", payments[0]["id"]);
    let reason = json!({ "reason": "typo" });
    t.ok("POST", &void, &t.owner, reason.clone()).await;
    assert_eq!(
        t.ok("GET", &unpaid, &ann, Value::Null).await[0]["due_cents"],
        250
    );
    assert_adds_up(&t);

    // A smaller amount replaces the payments, and a void forgets them.
    let less = t
        .ok(
            "POST",
            "/purchases",
            &first,
            buy(9, json!(10), fixed["id"].clone()),
        )
        .await;
    assert_eq!(less["due_cents"], 440);
    let void = format!("/purchases/{}/void", less["id"]);
    t.ok("POST", &void, &t.owner, reason).await;
    assert_eq!(t.ok("GET", &unpaid, &ann, Value::Null).await, json!([]));
    let today = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(today["paid_to_suppliers_cents"], 100);
    assert_adds_up(&t);

    // The first purchase was entirely on credit. Remove its whole payment.
    let credit = buy(2, json!(0), full["id"].clone());
    let fixed = t.ok("POST", "/purchases", &first, credit).await;
    assert_eq!(fixed["due_cents"], 100);
    let today = t.ok("GET", &t.today(), &t.owner, Value::Null).await;
    assert_eq!(today["paid_to_suppliers_cents"], 0);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_trusted_assistant_fixes_the_last_days_only() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let kay = t.staff("kay", &[t.retail], false).await;
    let far = t.staff("far", &[t.wholesale], false).await;
    let buy = |replaces: Value| {
        json!({ "supplier_id": supplier, "replaces_id": replaces, "reason": "typo",
        "lines": [{ "product_id": pen, "qty": 5, "unit_price_cents": 50 }] })
    };
    let reason = json!({ "reason": "typo" });
    let wrong = t.ok("POST", "/purchases", &ann, buy(Value::Null)).await["id"].clone();
    let other = t.ok("POST", "/purchases", &ann, buy(Value::Null)).await["id"].clone();
    let tea = json!({ "category": "Tea", "amount_cents": 5 });
    let tea = t.ok("POST", "/expenses", &ann, tea).await["id"].clone();
    let void = format!("/purchases/{other}/void");
    let detail = t
        .refused("POST", &void, &kay, reason.clone(), "forbidden")
        .await;
    assert_eq!(detail["right"], "can_fix_recent_vouchers");
    t.trust("kay", t.retail, &["purchase", "fix_recent_vouchers"])
        .await;
    t.trust("far", t.wholesale, &["purchase", "fix_recent_vouchers"])
        .await;
    t.refused("POST", &void, &far, reason.clone(), "not_found")
        .await;
    t.refused("POST", "/purchases", &far, buy(wrong.clone()), "not_found")
        .await;

    for table in ["purchases", "expenses"] {
        t.sql(&format!(
            "UPDATE {table} SET business_date = business_date - 4"
        ));
    }
    t.refused("POST", "/purchases", &kay, buy(wrong.clone()), "too_late")
        .await;
    let tea = format!("/expenses/{tea}/void");
    for path in [&void, &tea] {
        t.refused("POST", path, &kay, reason.clone(), "too_late")
            .await;
    }
    for table in ["purchases", "expenses"] {
        t.sql(&format!(
            "UPDATE {table} SET business_date = business_date + 1"
        ));
    }
    t.ok("POST", "/purchases", &kay, buy(wrong)).await;
    t.ok("POST", &void, &kay, reason.clone()).await;
    t.ok("POST", &tea, &kay, reason).await;
    assert_eq!(t.stock(pen, t.retail).await, 5);
}

#[tokio::test]
async fn a_debt_can_be_paid_where_the_owner_allows_it() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let customer = t.party("customers", "09111111").await;
    t.opening(t.retail, pen, 5, 60).await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.wholesale], false).await;
    let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 3 }],
        "paid_cents": 0, "due_cents": 300 });
    let id = t.ok("POST", "/sales", &ann, sale).await["id"].clone();
    let pay = format!("/sales/{id}/receipts");
    let unpaid = format!("/customers/{customer}/unpaid");
    assert_eq!(t.ok("GET", &unpaid, &bob, Value::Null).await, json!([]));
    t.refused(
        "POST",
        &pay,
        &bob,
        json!({ "amount_cents": 100 }),
        "not_found",
    )
    .await;

    let shop = json!({ "code": "B", "name": "Shop B", "history_days": 8, "default_price_level": 2,
        "scan_asks_qty": true, "sell_without_stock": true, "takes_all_payments": true, "uses_customer_prices": false });
    t.ok("PUT", &format!("/shops/{}", t.wholesale), &t.owner, shop)
        .await;
    let owed = t.ok("GET", &unpaid, &bob, Value::Null).await;
    assert_eq!(
        (&owed[0]["shop"], &owed[0]["due_cents"]),
        (&json!("Shop A"), &json!(300))
    );
    t.ok("POST", &pay, &bob, json!({ "amount_cents": 100 }))
        .await;
    // The money is in shop B, and the debt was in shop A.
    let profit = t.ok("GET", "/reports/profit", &t.owner, Value::Null).await;
    assert_eq!(profit["shops"][0]["net_received_cents"], 0);
    assert_eq!(profit["shops"][1]["net_received_cents"], 100);
    assert_eq!(
        t.ok("GET", &unpaid, &ann, Value::Null).await[0]["due_cents"],
        200
    );
    // Seeing or returning the sale is still for its own shop.
    t.refused(
        "GET",
        &format!("/sales/{id}"),
        &bob,
        Value::Null,
        "not_found",
    )
    .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_product_can_have_a_picture() {
    let t = Shops::open().await;
    let new =
        |url: &str| json!({ "code": "PEN", "name": "Pen", "sale_unit": "pc", "photo_url": url });
    t.refused(
        "POST",
        "/products",
        &t.owner,
        new("http://a/b.jpg"),
        "invalid_photo_url",
    )
    .await;
    t.ok("POST", "/products", &t.owner, new("https://a/b.jpg"))
        .await;
    let found = t.ok("GET", "/products?q=PEN", &t.owner, Value::Null).await;
    assert_eq!(found[0]["photo_url"], "https://a/b.jpg");
}

#[tokio::test]
async fn a_customer_can_have_a_usual_price() {
    let t = Shops::open().await;
    let pen = t
        .product("PEN", json!({ "1": 100, "2": 90, "3": 80 }))
        .await;
    t.opening(t.retail, pen, 9, 10).await;
    t.opening(t.wholesale, pen, 9, 10).await;
    let customer = t.party("customers", "09111111").await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.wholesale], false).await;
    let path = format!("/parties/customers/{customer}");
    let profile = |level: Value| json!({ "name": "Daw Mya", "phone": "09111111", "address": "", "price_level": level });
    let detail = t
        .refused("PUT", &path, &bob, profile(json!(2)), "forbidden")
        .await;
    assert_eq!(detail["right"], "can_change_prices");
    t.refused(
        "PUT",
        &path,
        &t.owner,
        profile(json!(6)),
        "invalid_price_level",
    )
    .await;
    t.ok("PUT", &path, &t.owner, profile(json!(2))).await;
    // Staff can change the rest, with the same number or without it.
    t.ok("PUT", &path, &bob, profile(json!(2))).await;
    let plain = json!({ "name": "Daw Mya", "phone": "09111111", "address": "Hpa-An" });
    t.ok("PUT", &path, &bob, plain).await;
    let found = t
        .ok("GET", "/parties/customers?q=mya", &bob, Value::Null)
        .await;
    assert_eq!(found[0]["price_level"], 2);

    t.sql("UPDATE shops SET default_price_level = 1");
    t.sql(&format!(
        "UPDATE shops SET uses_customer_prices = true WHERE id = {}",
        t.wholesale
    ));
    let sale = |level: Value, paid: i64| {
        json!({ "customer_id": customer, "price_level": level, "paid_cents": paid,
            "lines": [{ "product_id": pen, "qty": 1 }] })
    };
    t.ok("POST", "/sales", &bob, sale(Value::Null, 90)).await;
    t.ok("POST", "/sales", &bob, sale(json!(3), 80)).await;
    t.ok("POST", "/sales", &ann, sale(Value::Null, 100)).await;
    let walk_in = json!({ "paid_cents": 100, "lines": [{ "product_id": pen, "qty": 1 }] });
    t.ok("POST", "/sales", &bob, walk_in).await;
    t.ok("PUT", &path, &t.owner, profile(Value::Null)).await;
    t.ok("POST", "/sales", &bob, sale(Value::Null, 100)).await;
}

#[tokio::test]
async fn goods_found_good_follow_a_corrected_purchase() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let second = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let buy = |price: i64, replaces: Value| {
        json!({ "supplier_id": supplier, "replaces_id": replaces, "reason": "typo",
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": price }] })
    };
    let wrong = t
        .ok("POST", "/purchases", &first, buy(6_000, Value::Null))
        .await["id"]
        .clone();
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 5 }], "paid_cents": 500 });
    let sold = t.ok("POST", "/sales", &first, sale).await["id"].clone();
    let back =
        json!({ "sale_id": sold, "lines": [{ "sale_line_id": 1, "qty": 3, "broken": true }] });
    t.ok("POST", "/returns", &first, back).await;
    let path = format!(
        "/broken/{}/check",
        t.ok("GET", "/broken", &first, Value::Null).await[0]["id"]
    );
    for outcome in ["good", "damaged", "good"] {
        t.ok(
            "POST",
            &path,
            &second,
            json!({ "qty": 1, "outcome": outcome }),
        )
        .await;
    }
    assert_eq!(profits(&t).await, [200 - 30_000, 12_000]);
    t.ok("POST", "/purchases", &first, buy(60, wrong)).await;
    assert_eq!(profits(&t).await, [200 - 300, 120]);
    assert_eq!(
        t.number("SELECT value_cents FROM stock WHERE shop_id = 2"),
        120
    );
    assert_eq!(t.number("SELECT value_cents FROM known_costs"), 600);
    assert_adds_up(&t);
}

#[tokio::test]
async fn the_owner_sees_who_undid_what_and_payments_keep_their_day() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let kay = t.staff("kay", &[t.retail], false).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = |qty: i64, paid: Value, replaces: Value| {
        json!({ "supplier_id": supplier, "paid_cents": paid, "replaces_id": replaces, "reason": "typo",
        "lines": [{ "product_id": pen, "qty": qty, "unit_price_cents": 50 }] })
    };
    // Ann cannot make the owner's payment disappear.
    let bought = t
        .ok("POST", "/purchases", &ann, buy(10, json!(0), Value::Null))
        .await["id"]
        .clone();
    let pay = format!("/purchases/{bought}/payments");
    t.ok("POST", &pay, &first, json!({ "amount_cents": 500 }))
        .await;
    let detail = t
        .refused(
            "POST",
            "/purchases",
            &ann,
            buy(10, json!(0), bought.clone()),
            "forbidden",
        )
        .await;
    assert_eq!(detail["right"], "can_pay_suppliers");

    // Nine came, not ten. The payment gets smaller and stays on its day.
    t.sql("UPDATE supplier_payments SET business_date = '2020-01-01'");
    let fixed = t
        .ok("POST", "/purchases", &first, buy(9, Value::Null, bought))
        .await["id"]
        .clone();
    assert_eq!(
        t.number(
            "SELECT SUM(amount_cents) FROM supplier_payments WHERE business_date = '2020-01-01'"
        ),
        450
    );
    assert_adds_up(&t);
    // Payments that old put the purchase out of an assistant's reach.
    t.trust("kay", t.retail, &["fix_recent_vouchers", "enter_expenses"])
        .await;
    let void = format!("/purchases/{fixed}/void");
    t.refused("POST", &void, &kay, json!({ "reason": "typo" }), "too_late")
        .await;

    let tea = json!({ "category": "Tea", "amount_cents": 5 });
    let tea = t.ok("POST", "/expenses", &ann, tea).await["id"].clone();
    let void = format!("/expenses/{tea}/void");
    t.ok("POST", &void, &kay, json!({ "reason": "not ours" }))
        .await;
    t.refused("GET", "/voids", &kay, Value::Null, "forbidden")
        .await;
    let voids = t.ok("GET", "/voids", &t.owner, Value::Null).await;
    assert_eq!(voids.as_array().unwrap().len(), 2);
    for (field, value) in [
        ("kind", "expense"),
        ("entered_by", "ann"),
        ("voided_by", "kay"),
        ("reason", "not ours"),
    ] {
        assert_eq!(voids[0][field], value);
    }
}

#[tokio::test]
async fn debts_of_other_shops_are_counted_as_lookups() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "2": 90 })).await;
    let customer = t.party("customers", "09111111").await;
    t.opening(t.retail, pen, 5, 60).await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let bob = t.staff("bob", &[t.wholesale], false).await;
    t.trust(
        "bob",
        t.wholesale,
        &["collect_debts", "see_all_vouchers", "sell"],
    )
    .await;
    t.sql("UPDATE shops SET takes_all_payments = true, uses_customer_prices = true");
    let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 3 }],
        "paid_cents": 0, "due_cents": 300 });
    let id = t.ok("POST", "/sales", &ann, sale).await["id"].clone();
    let pay = format!("/sales/{id}/receipts");
    let too_much = json!({ "amount_cents": 1_000 });
    let detail = t
        .refused("POST", &pay, &bob, too_much, "paid_more_than_due")
        .await;
    assert_eq!(detail, Value::Null);
    let unpaid = format!("/customers/{customer}/unpaid");
    for _ in 1..30 {
        t.ok("GET", &unpaid, &bob, Value::Null).await;
    }
    t.refused("GET", &unpaid, &bob, Value::Null, "too_many_lookups")
        .await;
    let at_shop = t.login("owner", "owner-password", Some(t.retail)).await;
    for _ in 0..31 {
        t.ok("GET", &unpaid, &at_shop, Value::Null).await;
    }

    // A product without the customer's price is sold at the shop's.
    t.sql("UPDATE customers SET price_level = 5");
    let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 1 }],
        "paid_cents": 100 });
    t.sql("UPDATE shops SET default_price_level = 1");
    t.ok("POST", "/sales", &bob, sale).await;
}

#[tokio::test]
async fn the_sender_can_correct_a_transfer() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let ink = t.product("INK", json!({ "1": 1_000 })).await;
    t.opening(t.wholesale, pen, 10, 100).await;
    t.opening(t.wholesale, ink, 10, 50).await;
    let sender = t.staff("b", &[t.wholesale], false).await;
    let receiver = t.staff("a", &[t.retail], false).await;
    let line = |product: i64, qty: i64| json!({ "lines": [{ "product_id": product, "qty": qty }] });
    let mut send = line(pen, 5);
    send["to_shop_id"] = json!(t.retail);
    let sent = t.ok("POST", "/transfers", &sender, send).await["id"].clone();
    let path = format!("/transfers/{sent}");
    let [count, correct] = ["count", "correct"].map(|act| format!("{path}/{act}"));
    t.opening(t.wholesale, pen, 5, 220).await;

    // Seven came. Two were forgotten on the voucher, and they left at the cost of the oldest goods there.
    let answer = t.ok("POST", &count, &receiver, line(pen, 7)).await;
    assert_eq!(answer["lines"][0]["extra_qty"], 2);
    assert_eq!(t.stock(pen, t.retail).await, 5);
    t.refused("POST", &correct, &receiver, line(pen, 7), "not_found")
        .await;
    t.refused("POST", &correct, &sender, line(pen, 99), "not_enough_stock")
        .await;
    t.ok("POST", &correct, &sender, line(pen, 7)).await;
    assert_eq!(t.stock(pen, t.retail).await, 7);
    assert_eq!(t.stock(pen, t.wholesale).await, 8);
    assert_eq!(
        t.number("SELECT value_cents FROM stock WHERE shop_id = 1 AND product_id = 1"),
        500 + 2 * 100
    );
    let shown = t.ok("GET", &path, &receiver, Value::Null).await;
    assert_eq!(shown["status"], "done");
    assert_eq!(shown["events"][1]["kind"], "corrected");
    let detail = t
        .refused("POST", &correct, &sender, line(pen, 6), "already_received")
        .await;
    assert_eq!(detail["lowest_qty"], 7);

    // A forgotten product joins the voucher. Three of its four never left after all.
    t.ok("POST", &correct, &sender, line(ink, 4)).await;
    assert_eq!(t.stock(ink, t.wholesale).await, 6);
    t.ok("POST", &count, &receiver, line(ink, 1)).await;
    t.ok("POST", &correct, &sender, line(ink, 1)).await;
    assert_eq!(t.stock(ink, t.wholesale).await, 9);
    let shown = t.ok("GET", &path, &sender, Value::Null).await;
    assert_eq!(shown["status"], "done");
    assert_adds_up(&t);

    // Finished on another day, it is closed to staff who are not trusted with that.
    t.sql("UPDATE transfers SET business_date = business_date - 1");
    t.refused("POST", &correct, &sender, line(ink, 2), "forbidden")
        .await;
    t.trust("b", t.wholesale, &["fix_recent_vouchers", "transfer"])
        .await;
    t.ok("POST", &correct, &sender, line(ink, 2)).await;
    t.ok("POST", &count, &receiver, line(ink, 2)).await;
    t.sql("UPDATE transfers SET business_date = '2020-01-01'");
    t.refused("POST", &correct, &sender, line(ink, 3), "too_late")
        .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_long_past_lists_the_newest_vouchers_of_one_shop_only() {
    let t = Shops::open().await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    // Every third expense is the other shop's. Long enough to be read from the newest back.
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3300)
         INSERT INTO expenses (id, number, shop_id, user_id, business_date, category, amount_cents, method_id)
         SELECT i, 'X-' || i, CASE i % 3 WHEN 0 THEN {} ELSE {} END, 1,
                DATE '2024-01-01' + i / 10, 'rent', 100, 1 FROM n",
        t.wholesale, t.retail
    ));
    for (path, newest) in [
        ("/expenses?from=2000-01-01", 3299),
        ("/expenses?from=2000-01-01&before_id=1000", 998),
        // Too few days for that, so these come from the index.
        ("/expenses?from=2024-11-01", 3299),
        ("/expenses?from=2000-01-01&to=2024-01-31", 308),
    ] {
        let found = t.ok("GET", path, &owner, Value::Null).await;
        let ids: Vec<i64> = found
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect();
        let expected: Vec<i64> = (1..=newest)
            .rev()
            .filter(|id| id % 3 != 0)
            .take(100)
            .collect();
        assert_eq!(ids, expected, "{path}");
    }
}

#[tokio::test]
async fn a_correction_takes_back_ignored_goods_and_knows_old_packs() {
    let t = Shops::open().await;
    let book = t.product("BOOK", json!({ "1": 1_000 })).await;
    let dozen = t.product("DOZEN", json!({ "1": 11_500 })).await;
    t.opening(t.wholesale, dozen, 100, 600).await;
    let first = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let second = t.login("owner", "owner-password", Some(t.retail)).await;
    let line = |qty: i64| json!({ "lines": [{ "product_id": dozen, "qty": qty }] });
    let mut send = line(12);
    send["to_shop_id"] = json!(t.retail);
    let sent = t.ok("POST", "/transfers", &first, send).await["id"].clone();
    let [count, settle, correct] =
        ["count", "settle", "correct"].map(|act| format!("/transfers/{sent}/{act}"));
    t.ok("POST", &count, &second, line(14)).await;
    let ignored = json!({ "reason": "checked", "lines": [
        { "product_id": dozen, "qty": 2, "outcome": "miscounted" }] });
    t.ok("POST", &settle, &t.owner, ignored).await;
    let answer = t.ok("POST", &correct, &first, line(14)).await;
    assert_eq!(answer["lines"][0]["different"], false);
    assert_eq!(t.stock(dozen, t.retail).await, 14);
    assert_adds_up(&t);

    // The voucher is in dozens, and the dozen is now twelve books.
    let link = json!({ "base_product_id": book, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &first, link)
        .await;
    for (path, token) in [(&correct, &first), (&count, &second)] {
        t.refused("POST", path, token, line(15), "linked_since")
            .await;
    }
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_dozen_keeps_the_price_typed_beside_a_new_piece_price() {
    let t = Shops::open().await;
    let book = t.product("BOOK", json!({ "1": 1_000 })).await;
    let dozen = t.product("DOZEN", json!({})).await;
    let supplier = t.party("suppliers", "09222222").await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let link = json!({ "base_product_id": book, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &first, link)
        .await;
    let buy = json!({ "supplier_id": supplier, "lines": [
        { "product_id": dozen, "qty": 1, "unit_price_cents": 6_000, "new_prices": { "1": 12_000 } },
        { "product_id": book, "qty": 1, "unit_price_cents": 500, "new_prices": { "1": 1_100 } }] });
    t.ok("POST", "/purchases", &first, buy).await;
    let shown = t
        .ok("GET", &format!("/products/{dozen}"), &first, Value::Null)
        .await;
    assert_eq!(shown["prices"], json!({ "1": 12_000 }));
}

#[tokio::test]
async fn the_owner_sees_what_each_voucher_earned() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 200, "2": 180 })).await;
    let ink = t.product("INK", json!({ "1": 500, "2": 500 })).await;
    t.opening(t.retail, pen, 10, 100).await;
    t.opening(t.retail, pen, 10, 150).await;
    t.opening(t.retail, ink, 5, 300).await;
    t.opening(t.wholesale, ink, 5, 300).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;

    // Twelve pens cost ten times 100 and twice 150. The voucher's discount of 60 is shared.
    let sale = json!({ "customer_id": customer, "discount_cents": 60, "remark": "Monday",
        "lines": [{ "product_id": pen, "qty": 12, "price_level": 2 }, { "product_id": ink, "qty": 1 },
                  { "product_id": ink, "qty": 1, "foc": true }],
        "paid_cents": 600, "due_cents": 2_000 });
    let sold = t.ok("POST", "/sales", &staff, sale).await;
    let other = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let sale = json!({ "lines": [{ "product_id": ink, "qty": 2 }], "paid_cents": 1_000 });
    t.ok("POST", "/sales", &other, sale).await;

    let path = "/reports/sales-profit";
    let report = t.ok("GET", path, &t.owner, Value::Null).await;
    let vouchers = report["vouchers"].as_array().unwrap();
    assert_eq!(vouchers.len(), 2);
    assert_eq!(vouchers[0]["shop_id"], t.wholesale);
    let voucher = &vouchers[1];
    assert_eq!(voucher["number"], sold["number"]);
    assert_eq!(voucher["customer"], "Someone");
    assert_eq!(voucher["remark"], "Monday");
    let cents = |row: &Value, names: &[&str]| -> Vec<i64> {
        let number = |name: &&str| row[format!("{name}_cents")].as_i64().unwrap();
        names.iter().map(number).collect()
    };
    let shown = [
        "subtotal",
        "discount",
        "total",
        "paid",
        "due",
        "cost",
        "gross_profit",
    ];
    assert_eq!(
        cents(voucher, &shown),
        [2_660, 60, 2_600, 600, 2_000, 1_900, 700]
    );
    let lines = voucher["lines"].as_array().unwrap();
    assert_eq!(
        (&lines[0]["code"], &lines[0]["price_level"]),
        (&json!("PEN"), &json!(2))
    );
    let of_line = ["amount", "voucher_discount", "cost", "gross_profit"];
    let shown: Vec<_> = lines.iter().map(|line| cents(line, &of_line)).collect();
    assert_eq!(
        shown,
        [
            [2_160, 49, 1_300, 811],
            [500, 11, 300, 189],
            [0, 0, 300, -300]
        ]
    );
    assert_eq!(lines[2]["foc"], true);

    // Returned goods are shown apart, and the end agrees with the profit report.
    let line = &lines[0]["id"];
    let back = json!({ "sale_id": voucher["id"], "lines": [{ "sale_line_id": line, "qty": 3 }] });
    t.ok("POST", "/returns", &staff, back).await;
    let of_shop = format!("{path}?shop_id={}", t.retail);
    let report = t.ok("GET", &of_shop, &t.owner, Value::Null).await;
    let totals = &report["totals"];
    assert_eq!(
        (&totals["vouchers"], &totals["pieces"]),
        (&json!(1), &json!(14))
    );
    let all = [
        "subtotal",
        "discount",
        "total",
        "paid",
        "cost",
        "gross_profit",
        "returned_cost",
    ];
    assert_eq!(
        cents(totals, &all),
        [2_660, 60, 2_600, 600, 1_900, 700, 325]
    );
    let profit = t.ok("GET", "/reports/profit", &t.owner, Value::Null).await;
    assert_eq!(
        totals["gross_profit_after_returns_cents"],
        profit["shops"][0]["gross_profit_cents"]
    );
    assert_adds_up(&t);

    // Pages follow each other, and staff with the right see their own shop.
    let next = format!("{path}?before_id={}", vouchers[0]["id"]);
    let page = t.ok("GET", &next, &t.owner, Value::Null).await;
    assert_eq!(page["vouchers"].as_array().unwrap().len(), 1);
    assert_eq!(page["vouchers"][0]["id"], voucher["id"]);
    t.sql("UPDATE users SET can_see_profit = true");
    let detail = t
        .refused("GET", path, &staff, Value::Null, "forbidden")
        .await;
    assert_eq!(detail["right"], "can_see_all_vouchers");
    t.sql("UPDATE users SET can_see_all_vouchers = true, can_see_costs = true");
    let mine = t.ok("GET", path, &staff, Value::Null).await;
    assert_eq!(mine["totals"]["vouchers"], 1);
    let theirs = format!("{path}?shop_id={}", t.wholesale);
    t.refused("GET", &theirs, &staff, Value::Null, "forbidden")
        .await;
}

#[tokio::test]
async fn earnings_keep_every_field_of_a_sale_at_a_typed_price() {
    let t = Shops::open().await;
    let path = "/reports/sales-profit";
    let empty = t.ok("GET", path, &t.owner, Value::Null).await;
    assert_eq!(empty["vouchers"], json!([]));

    let pen = t.product("PEN", json!({ "1": 200 })).await;
    t.opening(t.retail, pen, 10, 100).await;
    let seller = t.login("owner", "owner-password", Some(t.retail)).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 3,
        "unit_price_cents": 173, "discount_cents": 9 }],
        "discount_cents": 7, "paid_cents": 503 });
    let sold = t.ok("POST", "/sales", &seller, sale).await;
    let detail = format!("/sales/{}", sold["id"]);
    let saved = t.ok("GET", &detail, &seller, Value::Null).await;
    let report = t.ok("GET", path, &t.owner, Value::Null).await;
    assert_eq!(
        report["vouchers"],
        json!([{
            "id": sold["id"], "number": sold["number"], "date": saved["date"],
            "created_at": saved["created_at"], "shop_id": t.retail, "shop": "Shop A",
            "customer": null, "entered_by": "owner", "remark": null,
            "salesperson_id": null, "salesperson": null,
            "subtotal_cents": 510, "discount_cents": 7, "total_cents": 503,
            "returned_cents": 0, "paid_cents": 503, "from_ahead_cents": 0, "credited_cents": 0, "due_cents": 0,
            "cost_cents": 300, "gross_profit_cents": 203,
            "lines": [{
                "sale_id": sold["id"], "id": saved["lines"][0]["id"], "product_id": pen,
                "code": "PEN", "name": "Product PEN", "unit": "pcs", "qty": 3,
                "foc": false, "price_level": null, "unit_price_cents": 173,
                "discount_cents": 9, "voucher_discount_cents": 7,
                "amount_cents": 510, "cost_cents": 300, "gross_profit_cents": 203
            }]
        }])
    );
}

#[tokio::test]
async fn long_pages_of_what_vouchers_earned_hold_the_same_as_short_ones() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 200, "2": 200 })).await;
    for shop in [t.retail, t.wholesale] {
        t.opening(shop, pen, 100, 100).await;
        let seller = t.login("owner", "owner-password", Some(shop)).await;
        for qty in 1..=55 {
            let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 + qty % 2 }],
                "paid_cents": 200 * (1 + qty % 2) });
            t.ok("POST", "/sales", &seller, sale).await;
        }
    }
    let ask = async |more: String| {
        let path = format!("/reports/sales-profit?limit={more}");
        t.ok("GET", &path, &t.owner, Value::Null).await
    };
    let list = |page: &Value| page["vouchers"].as_array().unwrap().clone();

    let short = t
        .ok("GET", "/reports/sales-profit", &t.owner, Value::Null)
        .await;
    let mut all = list(&short);
    assert_eq!(all.len(), 100);
    let rest = ask(format!("100&before_id={}", all[99]["id"])).await;
    all.extend(list(&rest));
    assert_eq!(all.len(), 110);

    let long = ask("1000".into()).await;
    assert_eq!(list(&long), all);
    assert_eq!(long["totals"], short["totals"]);
    let after = ask(format!("7&before_id={}", all[102]["id"])).await;
    assert_eq!(list(&after), all[103..]);
    // Nobody gets more than the server can hold, and nothing breaks over an odd number.
    assert_eq!(list(&ask("999999".into()).await), all);
    assert_eq!(list(&ask("-5".into()).await), all[..1]);
}

#[tokio::test]
async fn long_pages_of_vouchers_hold_the_same_as_short_ones() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 200, "2": 200 })).await;
    for shop in [t.retail, t.wholesale] {
        t.opening(shop, pen, 100, 100).await;
        let seller = t.login("owner", "owner-password", Some(shop)).await;
        for _ in 0..55 {
            let one = json!([{ "product_id": pen, "qty": 1 }]);
            let sale = json!({ "lines": one, "paid_cents": 200 });
            t.ok("POST", "/sales", &seller, sale).await;
        }
    }
    let list = async |path: &str| {
        let rows = t.ok("GET", path, &t.owner, Value::Null).await;
        rows.as_array().unwrap().clone()
    };
    let mut all = list("/sales").await;
    assert_eq!(all.len(), 100);
    all.extend(list(&format!("/sales?before_id={}", all[99]["id"])).await);
    assert_eq!(all.len(), 110);
    assert_eq!(list("/sales?limit=1000").await, all);
    assert_eq!(list("/sales?limit=999999").await, all);
    let after = format!("/sales?limit=7&before_id={}", all[102]["id"]);
    assert_eq!(list(&after).await, all[103..]);
    let one_shop = list(&format!("/sales?limit=1000&shop_id={}", t.retail)).await;
    assert_eq!(one_shop.len(), 55);

    let seller = t.login("owner", "owner-password", Some(t.retail)).await;
    for amount in 1..=3 {
        let spent = json!({ "category": "Rent", "amount_cents": amount * 100 });
        let spent = t.ok("POST", "/expenses", &seller, spent).await;
        let void = format!("/expenses/{}/void", spent["id"]);
        t.ok("POST", &void, &t.owner, json!({ "reason": "typo" }))
            .await;
        let out = json!({ "direction": "in", "amount_cents": amount * 100 });
        t.ok("POST", "/cash-moves", &seller, out).await;
        let send = json!({ "to_shop_id": t.wholesale, "lines": [{ "product_id": pen, "qty": 1 }] });
        t.ok("POST", "/transfers", &seller, send).await;
    }
    for path in ["/expenses", "/voids", "/cash-moves", "/transfers"] {
        let all = list(path).await;
        assert_eq!(all.len(), 3, "{path}");
        assert_eq!(list(&format!("{path}?limit=2")).await, all[..2], "{path}");
        assert_eq!(list(&format!("{path}?limit=1000")).await, all, "{path}");
    }
}

#[tokio::test]
async fn vouchers_are_listed_for_one_customer_supplier_or_other_shop() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let there = t.login("owner", "owner-password", Some(t.wholesale)).await;
    t.opening(t.retail, pen, 50, 60).await;
    t.opening(t.wholesale, pen, 50, 60).await;
    // They all have the same name.
    let mut lists = Vec::new();
    for number in 1..=2 {
        let customer = t.party("customers", &format!("0911111{number}")).await;
        let supplier = t.party("suppliers", &format!("0922222{number}")).await;
        let sale = json!({ "customer_id": customer, "paid_cents": 0, "due_cents": 500,
            "lines": [{ "product_id": pen, "qty": 5 }] });
        let sale = t.ok("POST", "/sales", &here, sale).await;
        let shown = format!("/sales/{}", sale["id"]);
        let shown = t.ok("GET", &shown, &here, Value::Null).await;
        let line = &shown["lines"][0]["id"];
        let pay = format!("/sales/{}/receipts", sale["id"]);
        let paid = json!({ "amount_cents": 100, "seen_due_cents": 500 });
        t.ok("POST", &pay, &here, paid).await;
        let paid = json!({ "id": t.number("SELECT MAX(id) FROM receipts") });
        // This one is for the customer, not for one sale.
        let pay = format!("/customers/{customer}/receipts");
        let also = json!({ "amount_cents": 100, "seen_due_cents": 400 });
        let also = t.ok("POST", &pay, &here, also).await;
        let back = json!({ "sale_id": sale["id"], "lines": [{ "sale_line_id": line, "qty": 1 }] });
        let back = t.ok("POST", "/returns", &here, back).await;
        let goods = |qty: i64| json!([{ "product_id": pen, "qty": qty, "unit_price_cents": 60 }]);
        let bought = json!({ "supplier_id": supplier, "paid_cents": 0, "lines": goods(5) });
        let bought = t.ok("POST", "/purchases", &here, bought).await;
        let pay = format!("/purchases/{}/payments", bought["id"]);
        let money = json!({ "amount_cents": 60, "seen_due_cents": 300 });
        t.ok("POST", &pay, &here, money).await;
        let money = json!({ "id": t.number("SELECT MAX(id) FROM supplier_payments") });
        let sent = json!({ "supplier_id": supplier, "lines": goods(1) });
        let sent = t.ok("POST", "/purchase-returns", &here, sent).await;
        lists.extend([
            ("sales", "customer_id", customer, vec![sale]),
            ("receipts", "customer_id", customer, vec![also, paid]),
            ("returns", "customer_id", customer, vec![back]),
            ("purchases", "supplier_id", supplier, vec![bought]),
            ("supplier-payments", "supplier_id", supplier, vec![money]),
            ("purchase-returns", "supplier_id", supplier, vec![sent]),
        ]);
    }
    let ids = |rows: &Value| -> Vec<Value> {
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| row["id"].clone()).collect()
    };
    for (list, name, party, expected) in &lists {
        let expected: Vec<_> = expected.iter().map(|it| it["id"].clone()).collect();
        for who in [&here, &t.owner] {
            let path = format!("/{list}?from=2020-01-01&{name}={party}");
            let rows = t.ok("GET", &path, who, Value::Null).await;
            assert_eq!(ids(&rows), expected, "{path}");
            assert_eq!(rows[0][name], *party, "{path}");
            let next = format!("{path}&before_id={}", expected[0]);
            let rows = t.ok("GET", &next, who, Value::Null).await;
            assert_eq!(ids(&rows), expected[1..], "{next}");
        }
        let path = format!("/{list}?{name}={party}&q=nobody");
        assert_eq!(t.ok("GET", &path, &here, Value::Null).await, json!([]));
        let path = format!("/{list}?{name}={party}");
        assert_eq!(t.ok("GET", &path, &there, Value::Null).await, json!([]));
        // The other kind of person would silently be everybody.
        let other = match *name {
            "customer_id" => "supplier_id",
            _ => "customer_id",
        };
        let path = format!("/{list}?{other}={party}");
        t.refused("GET", &path, &here, Value::Null, "invalid_party")
            .await;
    }
    let path = "/expenses?customer_id=1";
    t.refused("GET", path, &here, Value::Null, "invalid_party")
        .await;

    // Naming a customer shows staff no colleague's sale.
    let staff = t.staff("a", &[t.retail], false).await;
    let path = format!("/sales?customer_id={}", lists[0].2);
    assert_eq!(t.ok("GET", &path, &staff, Value::Null).await, json!([]));

    let third =
        json!({ "code": "C", "name": "Shop C", "history_days": 30, "default_price_level": 1 });
    let third = t.ok("POST", "/shops", &t.owner, third).await["id"].clone();
    let send =
        |shop: Value| json!({ "to_shop_id": shop, "lines": [{ "product_id": pen, "qty": 1 }] });
    let mut sent = Vec::new();
    for (from, to) in [
        (&here, json!(t.wholesale)),
        (&there, json!(t.retail)),
        (&here, third.clone()),
        (&there, third.clone()),
    ] {
        sent.push(t.ok("POST", "/transfers", from, send(to)).await["id"].clone());
    }
    for (who, other, expected) in [
        (&here, json!(t.wholesale), vec![1, 0]),
        (&here, third.clone(), vec![2]),
        (&here, json!(t.retail), vec![]),
        (&t.owner, third, vec![3, 2]),
    ] {
        let expected: Vec<_> = expected
            .into_iter()
            .map(|at: usize| sent[at].clone())
            .collect();
        for open in ["", "&open=true"] {
            let path = format!("/transfers?other_shop_id={other}{open}");
            let rows = t.ok("GET", &path, who, Value::Null).await;
            assert_eq!(ids(&rows), expected, "{path}");
        }
    }
}

#[tokio::test]
async fn whoever_pays_suppliers_can_find_them() {
    let t = Shops::open().await;
    let supplier = t.party("suppliers", "09222222").await;
    let ann = t.staff("ann", &[t.retail], false).await;
    let path = "/parties/suppliers?q=some";
    for (rights, may) in [
        (&["sell"][..], false),
        (&["purchase"], true),
        (&["pay_suppliers"], true),
    ] {
        t.trust("ann", t.retail, rights).await;
        if may {
            let found = t.ok("GET", path, &ann, Value::Null).await;
            assert_eq!(found[0]["id"], supplier, "{rights:?}");
        } else {
            let detail = t.refused("GET", path, &ann, Value::Null, "forbidden").await;
            assert_eq!(detail["right"], "can_purchase");
        }
    }
    let new = json!({ "name": "New", "phone": "09333333" });
    t.refused("POST", "/parties/suppliers", &ann, new, "forbidden")
        .await;
}

#[tokio::test]
async fn groups_are_made_renamed_and_deleted() {
    let t = Shops::open().await;
    let trusted = t.staff("a", &[t.retail], true).await;
    let pens = json!({ "code": "၀12", "name": " Pens " });
    let pens = t.ok("POST", "/product-groups", &trusted, pens).await;
    assert_eq!(pens["group"], "012 - Pens");
    let blue = json!({ "group_id": pens["id"], "name": "Blue pens" });
    let blue = t.ok("POST", "/product-subgroups", &trusted, blue).await;
    // An empty group can be chosen too.
    let choices = t
        .ok("GET", "/products/choices", &trusted, Value::Null)
        .await;
    let groups = json!([{ "name": "012 - Pens", "subgroups": ["Blue pens"] }]);
    assert_eq!(choices["groups"], groups);
    // Capital letters and spaces make no other group, wherever the name comes from.
    let same = json!({ "name": "012 -  PENS" });
    t.refused("POST", "/product-groups", &trusted, same, "already_exists")
        .await;
    let same = json!({ "group_id": pens["id"], "name": "blue  PENS" });
    t.refused(
        "POST",
        "/product-subgroups",
        &trusted,
        same,
        "already_exists",
    )
    .await;
    let pen = |code: &str, group: &str, subgroup: &str| {
        json!({ "code": code, "name": code, "sale_unit": "pcs", "group": group,
                "subgroup": subgroup, "prices": { "1": 100 } })
    };
    for (code, group, subgroup) in [
        ("P1", "012 - pens", "bluepens"),
        ("P2", "012-Pens", "Red pens"),
        ("C1", "7 - Cups", "Blue pens"),
    ] {
        let id = t
            .ok("POST", "/products", &trusted, pen(code, group, subgroup))
            .await;
        assert!(id["id"].is_i64());
    }
    let shown = async |code: &str| {
        let found = t
            .ok("GET", &format!("/products?q={code}"), &trusted, Value::Null)
            .await;
        found[0].clone()
    };
    let sorted = async |code: &str| {
        let product = shown(code).await;
        [product["group"].clone(), product["subgroup"].clone()]
    };
    assert_eq!(sorted("P1").await, ["012 - Pens", "Blue pens"]);
    assert_eq!(sorted("P2").await, ["012 - Pens", "Red pens"]);
    assert_eq!(sorted("C1").await, ["7 - Cups", "Blue pens"]);
    let digits = pen("C2", "၇ - Cups", "Blue pens");
    t.ok("POST", "/products", &trusted, digits).await;
    assert_eq!(sorted("C2").await, ["7 - Cups", "Blue pens"]);
    let digits = pen("D1", "၁၂ - Maps ၅", "Large");
    t.ok("POST", "/products", &trusted, digits).await;
    assert_eq!(sorted("D1").await, ["12 - Maps ၅", "Large"]);
    t.sql("DELETE FROM product_subgroups WHERE name = 'Large'");
    t.sql("DELETE FROM product_groups WHERE name = 'Maps ၅'");

    let list = t.ok("GET", "/product-groups", &trusted, Value::Null).await;
    assert_eq!(list[1]["code"], "7", "{list}");
    assert_eq!(list[1]["name"], "Cups");
    let names = |group: &Value| -> Vec<Value> {
        let subgroups = group["subgroups"].as_array().unwrap();
        subgroups.iter().map(|one| one["name"].clone()).collect()
    };
    assert_eq!(names(&list[0]), ["Blue pens", "Red pens"]);
    assert_eq!(names(&list[1]), ["Blue pens"]);

    // A new name goes to all goods, and an open window with the old one is told.
    let window = shown("P1").await;
    let untouched = shown("C1").await;
    let path = format!("/product-groups/{}", pens["id"]);
    let new = json!({ "code": "3", "name": "Writing", "remark": "all", "version": 1 });
    let renamed = t.ok("PUT", &path, &trusted, new.clone()).await;
    assert_eq!(renamed["group"], "3 - Writing");
    let version = |product: &Value| product["version"].as_i64().unwrap();
    let after_group = version(&shown("P1").await);
    assert!(after_group > version(&window));
    let path_blue = format!("/product-subgroups/{}", blue["id"]);
    let new_blue = json!({ "name": "BLUE", "version": 1 });
    t.ok("PUT", &path_blue, &trusted, new_blue).await;
    assert!(version(&shown("P1").await) > after_group);
    assert_eq!(sorted("P1").await, ["3 - Writing", "BLUE"]);
    assert_eq!(sorted("P2").await, ["3 - Writing", "Red pens"]);
    assert_eq!(shown("C1").await, untouched);
    let mut old = window.clone();
    let fields = old.as_object_mut().unwrap();
    fields.retain(|field, _| {
        let sent = "code barcode name brand group subgroup sale_unit purchase_unit
                    units_per_purchase_unit active photo_url version";
        sent.split_whitespace().any(|one| one == field)
    });
    old["name"] = json!("Other");
    let product = format!("/products/{}", window["id"]);
    t.refused("PUT", &product, &trusted, old, "changed_since")
        .await;
    // The same change again counts as saved, another one from the old window does not.
    t.ok("PUT", &path, &trusted, new).await;
    let other = json!({ "code": "4", "name": "Writing", "remark": "", "version": 1 });
    t.refused("PUT", &path, &trusted, other, "changed_since")
        .await;
    let cups = json!({ "code": "7", "name": "cups", "remark": "", "version": 2 });
    let taken = t
        .refused("PUT", &path, &trusted, cups, "already_exists")
        .await;
    assert_eq!(taken["field"], "name");
    // What is left out would be emptied.
    let part = json!({ "name": "Writing", "version": 2 });
    t.refused("PUT", &path, &trusted, part, "all_fields_required")
        .await;

    // Only what holds nothing any more is deleted, by someone who saw it as it is.
    let left = t
        .refused(
            "DELETE",
            &format!("{path}?version=2"),
            &trusted,
            Value::Null,
            "group_in_use",
        )
        .await;
    assert_eq!(left, json!({ "products": 2, "subgroups": 2 }));
    let blue = |version: i64| format!("{path_blue}?version={version}");
    let left = t
        .refused("DELETE", &blue(2), &trusted, Value::Null, "group_in_use")
        .await;
    assert_eq!(left, json!({ "products": 1 }));
    t.sql("UPDATE products SET product_group = NULL, subgroup = NULL WHERE code NOT LIKE 'C%'");
    t.refused("DELETE", &blue(1), &trusted, Value::Null, "changed_since")
        .await;
    t.ok("DELETE", &blue(2), &trusted, Value::Null).await;
    let red = t.number("SELECT id FROM product_subgroups WHERE name = 'Red pens'");
    let red = format!("/product-subgroups/{red}?version=1");
    t.ok("DELETE", &red, &trusted, Value::Null).await;
    let gone = format!("{path}?version=2");
    t.ok("DELETE", &gone, &trusted, Value::Null).await;
    t.refused("DELETE", &gone, &trusted, Value::Null, "not_found")
        .await;
    assert_eq!(t.number("SELECT COUNT(*) FROM product_groups"), 1);

    // The longest name that a product can have as its group.
    for (length, fits) in [(200, true), (201, false)] {
        let name = "x".repeat(length - "12 - ".len());
        let long = json!({ "code": "12", "name": name });
        match fits {
            true => t.ok("POST", "/product-groups", &trusted, long).await,
            false => {
                t.refused("POST", "/product-groups", &trusted, long, "text_too_long")
                    .await
            }
        };
    }
}

#[tokio::test]
async fn goods_are_browsed_and_old_vouchers_are_searched() {
    let t = Shops::open().await;
    for (code, group, subgroup, brand) in [
        ("A1", "Paper", Some("Books"), Some("Star")),
        ("A2", "Paper", Some("Cards"), None),
        ("A3", "Paper", None, Some("Moon")),
        ("B1", "Pens", None, Some("Star")),
    ] {
        let body = json!({ "code": code, "name": format!("Thing {code}"), "sale_unit": "pcs",
            "purchase_unit": "box", "group": group, "subgroup": subgroup, "brand": brand,
            "prices": { "1": 100 } });
        t.ok("POST", "/products", &t.owner, body).await;
    }
    let staff = t.staff("a", &[t.retail], false).await;
    assert_eq!(
        t.ok("GET", "/products/choices", &staff, Value::Null).await,
        json!({ "brands": ["Moon", "Star"], "units": ["box", "pcs"], "groups": [
            { "name": "Paper", "subgroups": ["Books", "Cards"] }, { "name": "Pens", "subgroups": [] }] })
    );
    let codes = async |query: &str| -> Vec<String> {
        let found = t
            .ok("GET", &format!("/products?{query}"), &staff, Value::Null)
            .await;
        let code = |row: &Value| row["code"].as_str().unwrap().to_owned();
        found.as_array().unwrap().iter().map(code).collect()
    };
    assert_eq!(codes("group=Paper").await, ["A1", "A2", "A3"]);
    assert_eq!(codes("group=Paper&after_id=1").await, ["A2", "A3"]);
    assert_eq!(codes("group=Paper&subgroup=Books").await, ["A1"]);
    assert_eq!(codes("brand=Star&q=thing%20b").await, ["B1"]);
    for number in 0..31 {
        t.product(&format!("M{number}"), json!({ "1": 100 })).await;
    }
    assert_eq!(codes("").await.len(), 30);

    let customer = t.party("customers", "09123123").await;
    t.sql("UPDATE shops SET history_days = 1");
    let sale = |customer: Value, paid: i64, remark: &str| {
        json!({ "customer_id": customer, "lines": [{ "product_id": 1, "qty": 1 }],
                "paid_cents": paid, "due_cents": 100 - paid, "remark": remark })
    };
    t.ok("POST", "/sales", &staff, sale(json!(customer), 40, ""))
        .await;
    t.ok("POST", "/sales", &staff, sale(Value::Null, 100, "Blue Bag"))
        .await;
    let found = async |path: &str| -> usize {
        let rows = t.ok("GET", path, &staff, Value::Null).await;
        rows.as_array().unwrap().len()
    };
    for (query, count) in [
        ("q=some%20one", 1),
        ("q=9123", 1),
        ("q=blueb", 1),
        ("q=-000", 2),
        ("q=nobody", 0),
        ("unpaid=true", 1),
        ("unpaid=true&q=blue", 0),
    ] {
        assert_eq!(found(&format!("/sales?{query}")).await, count, "{query}");
    }
    assert_eq!(found("/receipts?q=someone").await, 1);
    for list in ["returns", "purchases?unpaid=true", "supplier-payments"] {
        let mark = if list.contains('?') { '&' } else { '?' };
        assert_eq!(found(&format!("/{list}{mark}q=x")).await, 0);
    }
    t.refused(
        "GET",
        "/receipts?unpaid=true",
        &staff,
        Value::Null,
        "invalid_unpaid",
    )
    .await;
    for category in ["Tea", "Rent", "Tea"] {
        let body = json!({ "category": category, "amount_cents": 5 });
        t.ok("POST", "/expenses", &staff, body).await;
    }
    let used = t
        .ok("GET", "/expenses/categories", &staff, Value::Null)
        .await;
    assert_eq!(used, json!(["Tea", "Rent"]));
    assert_eq!(found("/expenses?q=rent").await, 1);
}

#[tokio::test]
async fn a_restarted_database_costs_no_request() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
    let staff = t.staff("a", &[t.retail], false).await;
    for _ in 0..3 {
        t.ok("POST", "/sales", &staff, sale.clone()).await;
        t.sql(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE datname = current_database() AND pid <> pg_backend_pid()",
        );
    }
    t.refused("GET", "/products?q=%00", "", Value::Null, "unauthorized")
        .await;
    t.refused(
        "GET",
        "/products?q=%00",
        &staff,
        Value::Null,
        "invalid_text",
    )
    .await;
    assert_adds_up(&t);
}

async fn wait_for_counter(t: &Shops) {
    let blocked = "SELECT COUNT(*) FROM pg_stat_activity
                       WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid))";
    for _ in 0..500 {
        t.db.run("SELECT pg_stat_clear_snapshot()");
        if t.number(blocked) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(t.number(blocked) > 0);
}

#[tokio::test]
async fn a_wait_for_a_number_only_delays_another_shop_during_purchase_replay() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "2": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    t.opening(t.wholesale, pen, 5, 60).await;
    let a = t.staff("a", &[t.retail], false).await;
    let b = t.staff("b", &[t.wholesale], false).await;
    let sale = json!({"lines":[{"product_id":pen,"qty":1}], "paid_cents":100});
    t.ok("POST", "/sales", &a, sale.clone()).await;
    let hold = || {
        t.db.run(&format!(
            "BEGIN; SELECT 1 FROM counters WHERE shop_id = {} AND kind = 'R' FOR UPDATE",
            t.retail
        ))
    };
    hold();
    let (_, other) = tokio::join!(t.ok("POST", "/sales", &a, sale.clone()), async {
        wait_for_counter(&t).await;
        let other = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            t.ok("POST", "/sales", &b, sale.clone()),
        )
        .await;
        t.db.run("ROLLBACK");
        other
    });
    other.unwrap();

    // With a history being replayed, the sale must hold the exclusive
    // product lock so no newer movement can commit ahead of it.
    hold();
    let undoing = i64::MIN + pen;
    t.db.run(&format!(
        "SELECT pg_advisory_xact_lock(({undoing})::BIGINT)"
    ));
    tokio::join!(t.ok("POST", "/sales", &a, sale), async {
        wait_for_counter(&t).await;
        let shared = t.number(&format!(
            "SELECT pg_try_advisory_xact_lock_shared({pen}::BIGINT)::INT"
        ));
        t.db.run("ROLLBACK");
        assert_eq!(shared, 0);
    });
    assert_eq!(t.stock(pen, t.retail).await, 2);
    assert_eq!(t.stock(pen, t.wholesale).await, 4);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_sale_checks_the_payment_method_after_waiting_for_its_number() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let bank = t
        .ok("POST", "/payment-methods", &t.owner, json!({"name":"Bank"}))
        .await["id"]
        .clone();
    let lines = json!([{"product_id":pen,"qty":1}]);
    t.ok(
        "POST",
        "/sales",
        &staff,
        json!({"lines":lines,"paid_cents":100}),
    )
    .await;

    t.db.run(&format!(
        "BEGIN; SELECT 1 FROM counters WHERE shop_id = {} AND kind = 'R' FOR UPDATE",
        t.retail
    ));
    let sale = json!({"lines":lines, "payments":[{"method_id":bank,"amount_cents":100}]});
    let (result, ()) = tokio::join!(t.call("POST", "/sales", &staff, sale), async {
        wait_for_counter(&t).await;
        t.ok(
            "PUT",
            &format!("/payment-methods/{bank}"),
            &t.owner,
            json!({"name":"Bank","active":false}),
        )
        .await;
        t.db.run("ROLLBACK");
    });
    assert_eq!(result.1["error"], "unknown_reference");
    assert_eq!(t.stock(pen, t.retail).await, 4);
    assert_eq!(t.number("SELECT COUNT(*) FROM sales"), 1);
    assert_eq!(t.number("SELECT COUNT(*) FROM receipts"), 1);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_sale_is_paid_in_parts_by_different_methods() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 10_000 })).await;
    let staff = t.staff("a", &[t.retail], false).await;
    t.refused(
        "POST",
        "/payment-methods",
        &staff,
        json!({ "name": "Wallet" }),
        "forbidden",
    )
    .await;
    let mut ids = Vec::new();
    for name in ["Wallet", "Bank"] {
        let body = json!({ "name": name });
        let saved = t.ok("POST", "/payment-methods", &t.owner, body).await;
        ids.push(saved["id"].clone());
    }
    let (wallet, bank) = (&ids[0], &ids[1]);
    let methods = t.ok("GET", "/payment-methods", &staff, Value::Null).await;
    assert_eq!(methods[0]["cash"], true);
    assert_eq!(methods[1]["name"], "Wallet");
    let cash = &methods[0]["id"];

    let sale = |rest: Value| {
        let mut body = json!({ "lines": [{ "product_id": pen, "qty": 1 }] });
        for (name, value) in rest.as_object().unwrap() {
            body[name] = value.clone();
        }
        body
    };
    let parts = json!([{ "amount_cents": 4_000 }, { "method_id": wallet, "amount_cents": 6_000 }]);
    let sold = t
        .ok("POST", "/sales", &staff, sale(json!({ "payments": parts })))
        .await;
    assert_eq!(sold["paid_cents"], 10_000);
    let detail = format!("/sales/{}", sold["id"]);
    let detail = t.ok("GET", &detail, &staff, Value::Null).await;
    let paid: Vec<_> = detail["payments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| (part["method"].clone(), part["amount_cents"].clone()))
        .collect();
    assert_eq!(
        paid,
        [
            (json!("Cash"), json!(4_000)),
            (json!("Wallet"), json!(6_000))
        ]
    );
    let receipts = t.ok("GET", "/receipts", &staff, Value::Null).await;
    assert_eq!(receipts[0]["method"], "Wallet");
    assert_ne!(receipts[0]["number"], receipts[1]["number"]);

    let whole = |method: &Value| json!([{ "method_id": method, "amount_cents": 10_000 }]);
    for (rest, code) in [
        (
            json!({ "paid_cents": 10_000, "payments": whole(wallet) }),
            "paid_twice",
        ),
        (json!({}), "total_changed"),
        (
            json!({ "payments": [{ "method_id": wallet, "amount_cents": 5_000 },
                                 { "method_id": wallet, "amount_cents": 5_000 }] }),
            "method_twice",
        ),
        (
            json!({ "payments": [{ "amount_cents": 10_000 }, { "method_id": bank, "amount_cents": 0 }] }),
            "invalid_amount",
        ),
        (
            json!({ "payments": whole(&json!(999)) }),
            "unknown_reference",
        ),
    ] {
        t.refused("POST", "/sales", &staff, sale(rest), code).await;
    }

    // Old vouchers keep the name of a method that is no longer used.
    let path = format!("/payment-methods/{bank}");
    let off = json!({ "name": "Bank", "active": false });
    t.ok("PUT", &path, &t.owner, off).await;
    let by_bank = sale(json!({ "payments": whole(bank) }));
    t.refused("POST", "/sales", &staff, by_bank, "unknown_reference")
        .await;
    let path = format!("/payment-methods/{cash}");
    let off = json!({ "name": "Cash", "active": false });
    t.refused("PUT", &path, &t.owner, off, "cash_is_always_there")
        .await;
    let renamed = json!({ "name": "Notes and coins", "active": true });
    t.ok("PUT", &path, &t.owner, renamed).await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn staff_count_the_drawer_without_learning_what_it_should_hold() {
    let t = Shops::open().await;
    let shop = format!("/shops/{}", t.retail);
    let mut settings = t.ok("GET", "/shops", &t.owner, Value::Null).await[0].take();
    settings.as_object_mut().unwrap().remove("id");
    settings["cash_difference_cents"] = json!(500);
    settings["opening_cash_cents"] = json!(20_000);
    t.ok("PUT", &shop, &t.owner, settings).await;

    let pen = t.product("PEN", json!({ "1": 10_000 })).await;
    let customer = t.party("customers", "09111111").await;
    let supplier = t.party("suppliers", "09222222").await;
    let wallet = json!({ "name": "Wallet" });
    let wallet = t.ok("POST", "/payment-methods", &t.owner, wallet).await["id"].clone();
    let staff = t.staff("a", &[t.retail], false).await;

    // 40,000 owed of 100,000, and 25,000 of the rest in cash.
    let sold = json!({
        "customer_id": customer, "lines": [{ "product_id": pen, "qty": 10 }], "due_cents": 40_000,
        "payments": [{ "amount_cents": 25_000 }, { "method_id": wallet, "amount_cents": 35_000 }],
    });
    let sold = t.ok("POST", "/sales", &staff, sold).await["id"].clone();
    let debt = format!("/sales/{sold}/receipts");
    for body in [
        json!({ "amount_cents": 30_000 }),
        json!({ "amount_cents": 10_000, "method_id": wallet }),
    ] {
        t.ok("POST", &debt, &staff, body).await;
    }
    let line = t
        .ok("GET", &format!("/sales/{sold}"), &staff, Value::Null)
        .await["lines"][0]["id"]
        .clone();
    for body in [
        json!({ "sale_id": sold, "lines": [{ "sale_line_id": line, "qty": 1 }] }),
        json!({ "sale_id": sold, "lines": [{ "sale_line_id": line, "qty": 1 }], "refund_method_id": wallet }),
    ] {
        t.ok("POST", "/returns", &staff, body).await;
    }
    let tea = json!({ "category": "Tea", "amount_cents": 3_000 });
    let tea = t.ok("POST", "/expenses", &staff, tea).await["id"].clone();
    let rent = json!({ "category": "Rent", "amount_cents": 9_000, "method_id": wallet });
    t.ok("POST", "/expenses", &staff, rent).await;
    // The goods by wallet, their transport in cash.
    let bought = json!({ "supplier_id": supplier, "freight_cents": 2_000, "method_id": wallet,
                         "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 5_000 }] });
    t.ok("POST", "/purchases", &staff, bought).await;

    // 20,000 change + 25,000 + 30,000 - 10,000 back - 3,000 tea - 2,000 transport.
    let right = 60_000;
    let count = |amount: i64| json!({ "counted_cents": amount });
    let first = t
        .ok("POST", "/cash-counts", &staff, count(right - 501))
        .await;
    assert_eq!(first["status"], "count_again");
    assert_eq!(first["tries_left"], 4);
    assert_eq!(first["counts"][0]["result"], "short");
    for hidden in ["expected_cents", "difference_cents", "methods"] {
        assert!(!first.to_string().contains(hidden), "{first}");
    }
    for left in [3, 2, 1] {
        let next = t
            .ok("POST", "/cash-counts", &staff, count(right - 501))
            .await;
        assert_eq!(next["status"], "count_again");
        assert_eq!(next["tries_left"], left);
    }
    let last = t
        .ok("POST", "/cash-counts", &staff, count(right + 501))
        .await;
    assert_eq!(last["status"], "for_owner");
    assert_eq!(last["tries_left"], 0);
    assert_eq!(last["counts"][4]["result"], "over");
    t.refused(
        "POST",
        "/cash-counts",
        &staff,
        count(right),
        "waiting_for_owner",
    )
    .await;

    let day = format!("/cash-day?shop_id={}", t.retail);
    let seen = t.ok("GET", &day, &t.owner, Value::Null).await;
    assert_eq!(seen["expected_cents"], right);
    assert_eq!(seen["counts"][4]["difference_cents"], 501);
    let cash = &seen["methods"][0];
    for (field, amount) in [
        ("received_cents", 55_000),
        ("refunded_cents", 10_000),
        ("expenses_cents", 3_000),
        ("freight_cents", 2_000),
        ("paid_to_suppliers_cents", 0),
        ("total_cents", 40_000),
    ] {
        assert_eq!(cash[field], amount, "{field}");
    }
    assert_eq!(
        seen["methods"][1]["total_cents"],
        35_000 + 10_000 - 10_000 - 9_000 - 5_000
    );

    let accept = json!({ "shop_id": t.retail, "date": seen["date"], "reason": "Found in the bag",
                         "count_id": seen["counts"][4]["id"], "expected_cents": right });
    let mut unseen = accept.clone();
    unseen["count_id"] = seen["counts"][0]["id"].clone();
    t.refused(
        "POST",
        "/cash-counts/accept",
        &t.owner,
        unseen,
        "day_changed",
    )
    .await;
    t.refused(
        "POST",
        "/cash-counts/accept",
        &staff,
        accept.clone(),
        "forbidden",
    )
    .await;
    let closed = t
        .ok("POST", "/cash-counts/accept", &t.owner, accept.clone())
        .await;
    assert_eq!(closed["status"], "closed");
    t.refused(
        "POST",
        "/cash-counts/accept",
        &t.owner,
        accept.clone(),
        "already_closed",
    )
    .await;
    t.refused(
        "POST",
        "/cash-counts",
        &staff,
        count(right),
        "already_closed",
    )
    .await;

    // Undoing a voucher opens the day again, with new tries.
    let undo = json!({ "reason": "Wrong amount" });
    t.ok("POST", &format!("/expenses/{tea}/void"), &t.owner, undo)
        .await;
    let days = t.ok("GET", "/cash-days", &t.owner, Value::Null).await;
    assert_eq!(days[0]["status"], "changed");
    assert_eq!(days[0]["difference_cents"], 501 - 3_000);
    t.refused(
        "POST",
        "/cash-counts/accept",
        &t.owner,
        accept,
        "day_changed",
    )
    .await;
    let again = t
        .ok("POST", "/cash-counts", &staff, count(right + 3_000 - 500))
        .await;
    assert_eq!(again["status"], "closed");
    assert_eq!(again["counts"][5]["result"], "match");

    // So does a customer's payment that never came. Going back brings back the closed day.
    let receipts = t.ok("GET", "/receipts", &staff, Value::Null).await;
    let paid = receipts.as_array().unwrap();
    let paid = paid.iter().find(|row| row["amount_cents"] == 30_000);
    let undo = format!("/receipts/{}/void", paid.unwrap()["id"]);
    let reason = json!({ "reason": "Never came" });
    t.ok("POST", &undo, &t.owner, reason).await;
    let after = t.ok("GET", "/cash-day", &staff, Value::Null).await;
    assert_eq!(after["status"], "changed");
    let paid = json!({ "amount_cents": 30_000 });
    t.ok("POST", &debt, &staff, paid).await;
    let after = t.ok("GET", "/cash-day", &staff, Value::Null).await;
    assert_eq!(after["status"], "closed");

    // Only somebody who may count sees the day, and nobody counts a day that has not come.
    let tomorrow = json!({ "counted_cents": 0, "date": "2999-01-01" });
    t.refused("POST", "/cash-counts", &staff, tomorrow, "invalid_date")
        .await;
    t.trust("a", t.retail, &["sell"]).await;
    t.refused("GET", "/cash-day", &staff, Value::Null, "forbidden")
        .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn cash_that_goes_to_another_shop_leaves_one_drawer_and_joins_the_other() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let other = t.staff("b", &[t.wholesale], false).await;
    let send = |shop: Value, amount: i64| json!({ "direction": "out", "amount_cents": amount, "other_shop_id": shop });
    t.refused(
        "POST",
        "/cash-moves",
        &staff,
        send(json!(t.wholesale), 700),
        "forbidden",
    )
    .await;
    t.trust("a", t.retail, &["move_cash", "close_day"]).await;
    t.trust("b", t.wholesale, &["move_cash", "close_day"]).await;
    for (body, code) in [
        (send(json!(t.retail), 700), "same_shop"),
        (send(json!(t.wholesale), 0), "invalid_amount"),
        (send(json!(999), 700), "unknown_reference"),
        (
            json!({ "direction": "in", "amount_cents": 1, "other_shop_id": t.wholesale }),
            "sender_enters_it",
        ),
    ] {
        t.refused("POST", "/cash-moves", &staff, body, code).await;
    }
    let sent = t
        .ok("POST", "/cash-moves", &staff, send(json!(t.wholesale), 700))
        .await["id"]
        .clone();
    t.ok("POST", "/cash-moves", &staff, send(Value::Null, 200))
        .await;
    let change = json!({ "direction": "in", "amount_cents": 1_000 });
    t.ok("POST", "/cash-moves", &staff, change).await;

    let came = t.ok("GET", "/cash-moves", &other, Value::Null).await;
    assert_eq!(came.as_array().unwrap().len(), 1);
    assert_eq!(came[0]["from_shop"], "Shop A");
    let expected = async |shop: i64| {
        let day = format!("/cash-day?shop_id={shop}");
        t.ok("GET", &day, &t.owner, Value::Null).await["expected_cents"].clone()
    };
    assert_eq!(expected(t.retail).await, 100);
    assert_eq!(expected(t.wholesale).await, 700);
    let counted = json!({ "counted_cents": 700 });
    let closed = t.ok("POST", "/cash-counts", &other, counted).await;
    assert_eq!(closed["status"], "closed");

    let undo = json!({ "reason": "Never went" });
    t.ok("POST", &format!("/cash-moves/{sent}/void"), &t.owner, undo)
        .await;
    assert_eq!(expected(t.retail).await, 800);
    let day = t.ok("GET", "/cash-day", &other, Value::Null).await;
    assert_eq!(day["status"], "changed");
    let voids = t.ok("GET", "/voids", &t.owner, Value::Null).await;
    assert_eq!(voids[0]["kind"], "cash_move");
}

#[tokio::test]
async fn a_corrected_purchase_keeps_the_day_its_transport_was_paid() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 10_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let buyer = t.staff("a", &[t.retail], false).await;
    let bought = |freight: i64| {
        json!({ "supplier_id": supplier, "freight_cents": freight,
                "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 5_000 }] })
    };
    let wrong = t.ok("POST", "/purchases", &buyer, bought(900)).await["id"].clone();
    t.sql(
        "UPDATE purchases SET business_date = business_date - 1, freight_date = freight_date - 1;
         UPDATE supplier_payments SET business_date = business_date - 1;
         UPDATE stock_moves SET business_date = business_date - 1",
    );
    let mut right = bought(400);
    right["replaces_id"] = wrong;
    right["reason"] = json!("Wrong transport");
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    t.ok("POST", "/purchases", &owner, right).await;
    let days: Vec<(i64, i64)> = t.db.query(
        "SELECT CURRENT_DATE - business_date AS age, -SUM(amount_cents)::BIGINT FROM money_moves
         GROUP BY 1",
        |row| (i64::from(row.get::<_, i32>(0)), row.get(1)),
    );
    assert_eq!(days.len(), 1, "{days:?}");
    assert_eq!(days[0].1, 5_400);
    let today = t.ok("GET", &t.today(), &owner, Value::Null).await;
    assert_eq!(today["freight_paid_cents"], 0);
    let all = "/reports/profit?from=2000-01-01";
    let profit = t.ok("GET", all, &owner, Value::Null).await;
    assert_eq!(profit["shops"][0]["freight_paid_cents"], 400);
}

#[tokio::test]
async fn changing_the_days_cash_does_not_let_staff_guess_what_the_drawer_holds() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let change = json!({ "direction": "in", "amount_cents": 100_000 });
    t.ok("POST", "/cash-moves", &owner, change).await;
    let count = |amount: i64| json!({ "counted_cents": amount });
    let mut day = Value::Null;
    for tries in [
        [50_000, 75_000, 62_000, 68_000, 65_000],
        [60_000, 61_000, 63_000, 64_000, 66_000],
    ] {
        for amount in tries {
            day = t.ok("POST", "/cash-counts", &staff, count(amount)).await;
        }
        assert_eq!(day["status"], "for_owner");
        let tea = json!({ "category": "Tea", "amount_cents": 1 });
        t.ok("POST", "/expenses", &staff, tea).await;
    }
    t.refused(
        "POST",
        "/cash-counts",
        &staff,
        count(80_000),
        "waiting_for_owner",
    )
    .await;

    // The owner's own count is not a hint either, also not for someone who sends it again.
    let key = "the-owners-count";
    let counted = t
        .send("POST", "/cash-counts", &owner, key, count(99_998))
        .await
        .1;
    assert_eq!(counted["status"], "closed");
    assert_eq!(counted["counts"][10]["difference_cents"], 0);
    let copied = t
        .send("POST", "/cash-counts", &staff, key, count(99_998))
        .await
        .1;
    assert_eq!(copied["status"], "closed");
    assert!(!copied.to_string().contains("99998"), "{copied}");
    assert!(!copied.to_string().contains("expected_cents"), "{copied}");
    assert_eq!(copied["counts"][10]["result"], Value::Null);
}

#[tokio::test]
async fn new_change_in_the_drawer_counts_from_today() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let open_with = async |amount: i64| {
        let mut settings = t.ok("GET", "/shops", &t.owner, Value::Null).await[0].take();
        settings.as_object_mut().unwrap().remove("id");
        settings["opening_cash_cents"] = json!(amount);
        let shop = format!("/shops/{}", t.retail);
        t.ok("PUT", &shop, &t.owner, settings).await;
    };
    open_with(20_000).await;
    let body = json!({ "counted_cents": 20_000 });
    let day = t.ok("POST", "/cash-counts", &staff, body.clone()).await;
    assert_eq!(day["status"], "closed");
    t.sql("UPDATE cash_counts SET business_date = business_date - 1");
    let mut yesterday = body.clone();
    yesterday["date"] = json!(
        t.db.query("SELECT business_date::TEXT FROM cash_counts", |row| row
            .get::<_, String>(
            0
        ))[0]
    );
    t.ok("POST", "/cash-counts", &staff, body).await;
    open_with(50_000).await;
    let days = t
        .ok("GET", "/cash-days?from=2000-01-01", &t.owner, Value::Null)
        .await;
    assert_eq!(days[0]["status"], "changed");
    assert_eq!(days[0]["expected_cents"], 50_000);
    assert_eq!(days[1]["status"], "closed");
    assert_eq!(days[1]["expected_cents"], 20_000);
    // Yesterday can be counted although staff see only today's vouchers.
    t.refused("POST", "/cash-counts", &staff, yesterday, "already_closed")
        .await;
}

#[tokio::test]
async fn a_corrected_purchase_also_corrects_how_it_was_paid() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 10_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let buyer = t.staff("a", &[t.retail], false).await;
    let wallet = json!({ "name": "Wallet" });
    let wallet = t.ok("POST", "/payment-methods", &t.owner, wallet).await["id"].clone();
    let bought = |price: i64, replaces: Value, method: Value| {
        json!({ "supplier_id": supplier, "replaces_id": replaces, "reason": "Mistake",
                "method_id": method,
                "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": price }] })
    };
    let paid = async || {
        let day = format!("/cash-day?shop_id={}", t.retail);
        let day = t.ok("GET", &day, &t.owner, Value::Null).await;
        let of = |method: usize| day["methods"][method]["paid_to_suppliers_cents"].clone();
        (of(0), of(1))
    };
    let first = bought(5_000, Value::Null, Value::Null);
    let first = t.ok("POST", "/purchases", &buyer, first).await["id"].clone();
    assert_eq!(paid().await, (json!(5_000), json!(0)));
    let unknown = bought(5_000, first.clone(), json!(999));
    t.refused("POST", "/purchases", &buyer, unknown, "unknown_reference")
        .await;
    let second = bought(5_000, first, wallet);
    let second = t.ok("POST", "/purchases", &buyer, second).await["id"].clone();
    assert_eq!(paid().await, (json!(0), json!(5_000)));
    // More to pay, and nothing said about how: like before.
    let third = bought(6_000, second, Value::Null);
    t.ok("POST", "/purchases", &buyer, third).await;
    assert_eq!(paid().await, (json!(0), json!(6_000)));
    assert_adds_up(&t);
}

#[tokio::test]
async fn transport_paid_long_ago_is_the_owners_to_undo() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 10_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let bought = json!({ "supplier_id": supplier, "freight_cents": 900, "paid_cents": 0,
                         "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 5_000 }] });
    let bought = t.ok("POST", "/purchases", &staff, bought).await["id"].clone();
    t.sql("UPDATE purchases SET freight_date = freight_date - 30");
    t.trust("a", t.retail, &["fix_recent_vouchers"]).await;
    let void = format!("/purchases/{bought}/void");
    let reason = json!({ "reason": "Wrong" });
    t.refused("POST", &void, &staff, reason.clone(), "too_late")
        .await;
    t.ok("POST", &void, &t.owner, reason).await;
}

/// Follows `/copy` to its end, as a computer in a shop does.
async fn fetch_copy(t: &Shops, token: &str, after: &str) -> Value {
    let path = format!("/copy?after={after}");
    let answer = t.ok("GET", &path, token, Value::Null).await;
    assert_eq!(answer["more"], false);
    answer
}

/// The copy is read again only every five seconds.
async fn later() {
    tokio::time::sleep(std::time::Duration::from_millis(5_100)).await;
}

#[tokio::test]
async fn a_shops_copy_holds_what_the_product_pages_show() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "2": 90 })).await;
    let dozen = t.product("PEN12", json!({ "2": 1_000 })).await;
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    t.opening(t.retail, pen, 30, 60).await;
    t.opening(t.wholesale, pen, 50, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let lines = json!([{ "product_id": pen, "qty": 7 }]);
    let send = json!({ "to_shop_id": t.wholesale, "lines": lines });
    t.ok("POST", "/transfers", &staff, send).await;

    let copy = fetch_copy(&t, &staff, "").await;
    assert_eq!(copy["anew"], true);
    assert_eq!(
        copy["stock"],
        json!([[pen, t.retail, 23, 0], [pen, t.wholesale, 50, 7]])
    );
    let shown = t
        .ok(
            "GET",
            &format!("/products?ids={pen},{dozen}"),
            &staff,
            Value::Null,
        )
        .await;
    for (copied, shown) in copy["products"]
        .as_array()
        .unwrap()
        .iter()
        .zip(shown.as_array().unwrap())
    {
        // Empty fields are left out, and so is the stock, which comes by itself.
        let mut expected = shown.clone();
        expected.as_object_mut().unwrap().remove("stock_here");
        expected.as_object_mut().unwrap().remove("version");
        if let Some(base) = expected["base"].as_object_mut() {
            base.remove("stock_here");
        }
        expected
            .as_object_mut()
            .unwrap()
            .retain(|_, value| !value.is_null());
        let mut copied = copied.clone();
        assert!(copied["search_text"].take().is_string());
        copied.as_object_mut().unwrap().remove("search_text");
        assert_eq!(copied, expected);
    }
    // Nobody can work out a cost from it.
    assert!(!copy.to_string().contains("cost"));

    let sale = json!({ "lines": [{ "product_id": pen, "qty": 3 }], "paid_cents": 300 });
    t.ok("POST", "/sales", &staff, sale).await;
    let prices = format!("/products/{pen}/prices");
    t.ok("PUT", &prices, &t.owner, json!({ "1": 120 })).await;
    later().await;
    let news = fetch_copy(&t, &staff, copy["after"].as_str().unwrap()).await;
    assert_eq!(news["anew"], false);
    assert_eq!(news["stock"], json!([[pen, t.retail, 20, 0]]));
    let named: Vec<&Value> = news["products"].as_array().unwrap().iter().collect();
    // The dozen follows the piece at the level where it has no price of its own.
    assert_eq!(named.len(), 2);
    assert_eq!(named[0]["prices"], json!({ "1": 120, "2": 90 }));
    assert_eq!(named[1]["prices"], json!({ "1": 1_440, "2": 1_000 }));
    let nothing = fetch_copy(&t, &staff, news["after"].as_str().unwrap()).await;
    assert_eq!(
        (&nothing["products"], &nothing["stock"]),
        (&json!([]), &json!([]))
    );
}

#[tokio::test]
async fn a_copy_notices_an_override_removed_at_the_same_amount_and_a_late_commit() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({"1": 103})).await;
    let six = t.product("SIX", json!({"1": 600})).await;
    let other = t.product("OTHER", json!({"1": 101})).await;
    let link = json!({"base_product_id": pen, "units": 6});
    t.ok("PUT", &format!("/products/{six}/link"), &t.owner, link)
        .await;
    t.ok(
        "PUT",
        &format!("/products/{pen}/prices"),
        &t.owner,
        json!({"1": 100}),
    )
    .await;

    // This transaction is already open when the first copy is read, but
    // commits after a second writer. Its ID is lower than that writer's.
    t.sql(&format!(
        "BEGIN; UPDATE prices SET price_cents = 108 WHERE product_id = {other}"
    ));
    let first = fetch_copy(&t, &t.owner, "").await;
    assert_eq!(first["products"][1]["own_prices"], json!([1]));
    assert_eq!(first["products"][2]["prices"]["1"], 101);
    t.ok(
        "PUT",
        &format!("/products/{six}/prices"),
        &t.owner,
        json!({"1": null}),
    )
    .await;
    let clerk = t.staff("seller", &[t.retail], false).await;
    t.opening(t.retail, pen, 12, 61).await;
    let send = json!({"to_shop_id": t.wholesale, "lines": [{"product_id": pen, "qty": 7}]});
    let transfer = t.ok("POST", "/transfers", &clerk, send).await["id"].clone();
    later().await;
    let next = fetch_copy(&t, &t.owner, first["after"].as_str().unwrap()).await;
    assert_eq!(next["products"].as_array().unwrap().len(), 1);
    assert_eq!(next["products"][0]["id"], six);
    assert_eq!(next["products"][0]["prices"]["1"], 600);
    assert_eq!(next["products"][0]["own_prices"], json!([]));
    let full = fetch_copy(&t, &t.owner, "").await;
    // The changed pack now follows both unchanged products in change order.
    assert_eq!(
        full["products"],
        json!([
            first["products"][0],
            first["products"][2],
            next["products"][0]
        ])
    );
    assert_eq!(
        next["stock"],
        json!([[pen, t.retail, 5, 0], [pen, t.wholesale, 0, 7]])
    );

    t.sql("COMMIT");
    let buyer = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let lines = json!({"lines": [{"product_id": pen, "qty": 7}]});
    t.ok(
        "POST",
        &format!("/transfers/{transfer}/count"),
        &buyer,
        lines,
    )
    .await;
    later().await;
    let last = fetch_copy(&t, &t.owner, next["after"].as_str().unwrap()).await;
    assert_eq!(last["products"].as_array().unwrap().len(), 1);
    assert_eq!(last["products"][0]["id"], other);
    assert_eq!(last["products"][0]["prices"]["1"], 108);
    assert_eq!(last["stock"], json!([[pen, t.wholesale, 7, 0]]));
    assert_eq!(ops::check(&t.db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_copy_holds_only_what_its_reader_may_see() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 30, 60).await;
    t.opening(t.wholesale, pen, 50, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let all = fetch_copy(&t, &staff, "").await;
    assert_eq!(all["stock"].as_array().unwrap().len(), 2);

    // Once the right is taken away, the computer is told to throw its copy away.
    t.trust("a", t.retail, &["sell"]).await;
    let staff = t.login("a", "staff-password", Some(t.retail)).await;
    let own = fetch_copy(&t, &staff, all["after"].as_str().unwrap()).await;
    assert_eq!(own["anew"], true);
    assert_eq!(own["stock"], json!([[pen, t.retail, 30, 0]]));
    assert_eq!(own["shops"].as_array().unwrap().len(), 1);

    let (status, _) = t.call("GET", "/copy", "nobody", Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // The owner without a shop gets the same as one who is signed in to a shop.
    let without = fetch_copy(&t, &t.owner, "").await;
    assert_eq!(without["anew"], true);
    assert_eq!(without["shops"], all["shops"]);
}

#[tokio::test]
async fn staff_go_on_in_another_shop_without_the_password() {
    let t = Shops::open().await;
    let old = t.staff("a", &[t.retail, t.wholesale], false).await;
    let to = |shop: i64| json!({ "shop_id": shop });
    t.ok(
        "POST",
        "/shops",
        &t.owner,
        json!({ "code": "C", "name": "Shop C" }),
    )
    .await;
    let third = t.number("SELECT id FROM shops WHERE code = 'C'");
    t.refused("POST", "/switch-shop", &old, to(third), "forbidden")
        .await;
    let moved = t.ok("POST", "/switch-shop", &old, to(t.wholesale)).await;
    assert_eq!(moved["shop_id"], t.wholesale);
    let new = moved["token"].as_str().unwrap();
    let me = t.ok("GET", "/me", new, Value::Null).await;
    assert_eq!(me["shop_id"], t.wholesale);
    t.refused("GET", "/me", &old, Value::Null, "unauthorized")
        .await;
    assert_eq!(
        t.number("SELECT COUNT(*) FROM sessions WHERE user_id > 1"),
        1
    );
    // The owner can also look at all shops again.
    let owner = t.ok("POST", "/switch-shop", &t.owner, to(t.retail)).await;
    let owner = owner["token"].as_str().unwrap().to_owned();
    let none = json!({ "shop_id": null });
    let owner = t.ok("POST", "/switch-shop", &owner, none).await;
    assert_eq!(owner["shop_id"], Value::Null);
}

#[tokio::test]
async fn what_was_paid_before_is_shown_to_whoever_may_see_it() {
    let t = Shops::open().await;
    let dozen = t.product("DOZEN", json!({ "1": 12_000 })).await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    let supplier = t.party("suppliers", "09222222").await;
    let wallet = json!({ "name": "Wallet" });
    let wallet = t.ok("POST", "/payment-methods", &t.owner, wallet).await["id"].clone();
    let buyer = t.staff("a", &[t.retail], false).await;
    let other = t.staff("b", &[t.retail], false).await;
    let bought = json!({
        "supplier_id": supplier, "freight_cents": 600, "method_id": wallet,
        "lines": [{ "product_id": dozen, "qty": 2, "unit_price_cents": 6_000 }],
    });
    let bought = t.ok("POST", "/purchases", &buyer, bought).await["id"].clone();

    let path = format!("/products/{dozen}/recent-purchases");
    let mine = t.ok("GET", &path, &buyer, Value::Null).await;
    assert_eq!(mine[0]["purchase_id"], bought);
    assert_eq!(mine[0]["qty"], 2);
    assert_eq!(mine[0]["unit_price_cents"], 6_000);
    assert_eq!(mine[0]["landed_unit_cost_cents"], 6_300);
    assert_eq!(mine[0]["supplier"], "Someone");
    assert_eq!(
        t.ok("GET", &path, &other, Value::Null).await,
        json!([]),
        "someone else's purchase"
    );
    t.trust(
        "b",
        t.retail,
        &["purchase", "see_all_vouchers", "see_costs"],
    )
    .await;
    assert_eq!(t.ok("GET", &path, &other, Value::Null).await, mine);
    t.trust("b", t.retail, &["see_all_vouchers", "see_costs"])
        .await;
    t.refused("GET", &path, &other, Value::Null, "forbidden")
        .await;

    let detail = format!("/purchases/{bought}");
    let detail = t.ok("GET", &detail, &buyer, Value::Null).await;
    assert_eq!(detail["freight_method"], "Cash");
    assert_eq!(detail["payments"][0]["method"], "Wallet");
    assert_eq!(detail["payments"][0]["amount_cents"], 12_000);
    assert!(detail["created_at"].as_i64().unwrap() > 1_700_000_000);
    let undo = json!({ "reason": "Wrong" });
    t.ok("POST", &format!("/purchases/{bought}/void"), &t.owner, undo)
        .await;
    assert_eq!(t.ok("GET", &path, &buyer, Value::Null).await, json!([]));
}

#[tokio::test]
async fn only_who_may_see_debts_finds_customers_by_what_they_owe() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000, "2": 1_000 })).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let other = t.staff("b", &[t.wholesale], false).await;
    let mut customers = Vec::new();
    for (phone, qty, owed) in [("09111", 3, 1_000), ("09222", 5, 5_000), ("09333", 1, 0)] {
        let customer = t.party("customers", phone).await;
        let sale = json!({ "customer_id": customer, "due_cents": owed,
                           "paid_cents": qty * 1_000 - owed,
                           "lines": [{ "product_id": pen, "qty": qty }] });
        t.ok("POST", "/sales", &staff, sale).await;
        customers.push(customer);
    }
    let elsewhere = json!({ "customer_id": customers[0], "due_cents": 7_000,
                            "lines": [{ "product_id": pen, "qty": 7 }] });
    t.ok("POST", "/sales", &other, elsewhere).await;

    let owing = "/parties/customers?owing=true";
    t.refused("GET", owing, &staff, Value::Null, "forbidden")
        .await;
    let found = t
        .ok("GET", "/parties/customers?q=09111", &staff, Value::Null)
        .await;
    assert_eq!(found[0].get("due_cents"), None);
    t.trust("a", t.retail, &["see_profit"]).await;
    let debts = async |token: &str| -> Vec<(i64, i64)> {
        let rows = t.ok("GET", owing, token, Value::Null).await;
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| {
            let field = |name: &str| row[name].as_i64().unwrap();
            (field("id"), field("due_cents"))
        })
        .collect()
    };
    assert_eq!(
        debts(&staff).await,
        [(customers[1], 5_000), (customers[0], 1_000)]
    );
    assert_eq!(
        debts(&t.owner).await,
        [(customers[0], 8_000), (customers[1], 5_000)]
    );
    let found = t
        .ok("GET", "/parties/customers?q=09111", &staff, Value::Null)
        .await;
    assert_eq!(found[0]["due_cents"], 1_000);

    // Taking payments for all shops does not open the other shops' debts as a list.
    t.sql("UPDATE shops SET takes_all_payments = true");
    assert_eq!(
        debts(&staff).await,
        [(customers[1], 5_000), (customers[0], 1_000)]
    );

    // Vouchers are found by the amount that staff remember, and only by the whole of it.
    let list = async |path: &str| {
        let rows = t.ok("GET", path, &staff, Value::Null).await;
        rows.as_array().unwrap().len()
    };
    assert_eq!(list("/sales?q=50").await, 1);
    assert_eq!(list("/sales?q=5").await, 0);
    let rows = t.ok("GET", "/sales?q=50", &staff, Value::Null).await;
    assert!(rows[0]["created_at"].as_i64().unwrap() > 1_700_000_000);

    let supplier = t.party("suppliers", "09444").await;
    let bought = json!({ "supplier_id": supplier, "paid_cents": 200,
                         "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 900 }] });
    t.ok("POST", "/purchases", &other, bought).await;
    let activity = t
        .ok("GET", "/activity?kind=purchase", &t.owner, Value::Null)
        .await;
    assert_eq!(activity[0]["detail"]["due_cents"], 700);
    let owed = "/parties/suppliers?owing=true";
    let owed = t.ok("GET", owed, &t.owner, Value::Null).await;
    assert_eq!(owed[0]["due_cents"], 700);
}

#[tokio::test]
async fn customers_have_a_gate_and_suppliers_a_bank_account() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = json!({ "name": "Daw Mya", "phone": "09111111", "gate": "Gate 4",
                           "gate_address": "Road 1", "gate_opens": "08:00" });
    let new = t.ok("POST", "/parties/customers", &staff, customer).await;
    let path = format!("/parties/customers/{}", new["id"]);
    let change = |more: Value| {
        let mut body = json!({ "name": "Daw Mya", "phone": "09111111", "address": "" });
        let fields = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(fields);
        body
    };
    // How much may be owed is not for everyone to say.
    let limit = change(json!({ "credit_limit_cents": 500_000 }));
    let refused = t
        .refused("PUT", &path, &staff, limit.clone(), "forbidden")
        .await;
    assert_eq!(refused["right"], "can_change_prices");
    t.ok("PUT", &path, &t.owner, limit).await;
    // What is left out stays, and null empties it.
    let less = change(json!({ "gate_address": null, "gate_closes": "17:30",
                              "credit_limit_cents": 500_000, "bank_account": null }));
    t.ok("PUT", &path, &staff, less).await;
    for who in [&staff, &t.owner] {
        let found = t
            .ok("GET", "/parties/customers?q=mya", who, Value::Null)
            .await;
        let found = &found[0];
        assert_eq!(found["gate"], "Gate 4");
        assert_eq!(found["gate_address"], Value::Null);
        assert_eq!(found["gate_opens"], "08:00");
        assert_eq!(found["gate_closes"], "17:30");
        assert_eq!(found["credit_limit_cents"], 500_000);
        assert_eq!(found.get("bank_account"), None);
    }
    // Whoever has an old limit on the screen learns that, and is not told to ask for a right.
    let mut old = change(json!({ "address": "Road 2", "credit_limit_cents": null }));
    old["version"] = json!(1);
    t.refused("PUT", &path, &staff, old, "changed_since").await;
    for (wrong, code) in [
        (json!({ "gate_opens": "8am" }), "invalid_time"),
        (json!({ "gate_opens": "08:00 AM" }), "invalid_time"),
        (json!({ "credit_limit_cents": -1 }), "invalid_amount"),
        (json!({ "bank_account": "1" }), "invalid_request"),
    ] {
        t.refused("PUT", &path, &t.owner, change(wrong), code).await;
    }
    // The limit is only there to warn: more than that can be sold.
    let pen = t.product("PEN", json!({ "1": 600_000 })).await;
    t.opening(t.retail, pen, 5, 10).await;
    let sale = json!({ "customer_id": new["id"], "due_cents": 600_000,
                       "lines": [{ "product_id": pen, "qty": 1 }] });
    t.ok("POST", "/sales", &staff, sale).await;

    let supplier = json!({ "name": "Maker", "phone": "09222222", "bank_account": "Bank 1, 12 34",
                           "credit_limit_cents": 900_000, "credit_days": 30 });
    t.ok("POST", "/parties/suppliers", &t.owner, supplier).await;
    let found = t
        .ok("GET", "/parties/suppliers", &t.owner, Value::Null)
        .await;
    assert_eq!(found[0]["bank_account"], "Bank 1, 12 34");
    assert_eq!(found[0]["credit_limit_cents"], 900_000);
    assert_eq!(found[0]["credit_days"], 30);
    // Whoever may change a supplier may write down where to pay them, and the owner sees who did.
    let path = format!("/parties/suppliers/{}", found[0]["id"]);
    let bank = json!({ "name": "Maker", "phone": "09222222", "address": "",
                       "bank_account": "Bank 2, 56 78", "credit_limit_cents": 900_000 });
    t.ok("PUT", &path, &staff, bank.clone()).await;
    let mut limit = bank;
    limit["credit_limit_cents"] = json!(1);
    let refused = t.refused("PUT", &path, &staff, limit, "forbidden").await;
    assert_eq!(refused["right"], "can_pay_suppliers");
    let seen = t
        .ok(
            "GET",
            "/activity?kind=supplier_change",
            &t.owner,
            Value::Null,
        )
        .await;
    assert_eq!(seen.as_array().unwrap().len(), 1);
    let line = seen[0].to_string();
    for part in ["Bank 1, 12 34", "Bank 2, 56 78"] {
        assert!(line.contains(part), "{line}");
    }
    let new = json!({ "name": "Other maker", "phone": "09333333", "bank_account": " Bank 3 " });
    t.ok("POST", "/parties/suppliers", &staff, new).await;
    let none = json!({ "name": "Third maker", "phone": "09444444", "bank_account": "" });
    t.ok("POST", "/parties/suppliers", &staff, none).await;
    let seen = t
        .ok("GET", "/activity?kind=supplier", &t.owner, Value::Null)
        .await;
    assert_eq!(seen[0]["detail"].get("bank_account"), None);
    assert_eq!(seen[1]["detail"]["bank_account"], "Bank 3");
}

#[tokio::test]
async fn many_goods_are_corrected_at_once_or_none() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let cup = t.product("CUP", json!({ "1": 1_000 })).await;
    let ink = t.product("INK", json!({ "1": 1_000 })).await;
    let dozen = t.product("PEN12", json!({ "1": 9_000 })).await;
    t.ok(
        "PUT",
        &format!("/products/{dozen}/link"),
        &t.owner,
        json!({ "base_product_id": pen, "units": 12 }),
    )
    .await;
    t.opening(t.retail, pen, 30, 400).await;
    t.opening(t.retail, cup, 5, 700).await;
    let line = |product: i64, change: i64, seen: i64| json!({ "product_id": product, "qty_change": change, "seen_qty": seen });
    let body = |lines: Vec<Value>| json!({ "shop_id": t.retail, "reason": "count", "note": "Shelf 1", "lines": lines });
    let held = async |product: i64| {
        let path = format!("/products/{product}/stock");
        let shops = t.ok("GET", &path, &t.owner, Value::Null).await;
        let mut shops = shops.as_array().unwrap().iter();
        let here = shops.find(|shop| shop["shop_id"] == t.retail);
        here.map_or(0, |shop| shop["qty"].as_i64().unwrap())
    };
    let path = "/stock-adjustments";
    for (wrong, code, product) in [
        (line(cup, -6, 5), "not_enough_stock", cup),
        (line(cup, 0, 5), "invalid_quantity", cup),
        (line(ink, 1, 0), "cost_unknown", ink),
        (line(dozen, 1, 30), "product_repeated", dozen),
        (line(999, 1, 0), "unknown_reference", 999),
    ] {
        let lines = body(vec![line(pen, -3, 30), wrong]);
        let detail = t.refused("POST", path, &t.owner, lines, code).await;
        assert_eq!(detail["product_id"], product, "{code}");
    }
    let lines = body(vec![line(dozen, -3, 30)]);
    let detail = t
        .refused("POST", path, &t.owner, lines, "not_enough_stock")
        .await;
    assert_eq!(detail, json!({ "product_id": dozen, "on_hand": 2 }));
    t.refused("POST", path, &t.owner, body(vec![]), "invalid_line_count")
        .await;
    assert_eq!(held(pen).await, 30);

    // Goods that are found cost as much as the newest ones, unless a line says otherwise.
    let mut found = line(ink, 2, 0);
    found["unit_cost_cents"] = json!(50);
    let lines = body(vec![line(dozen, -1, 30), line(cup, 2, 5), found]);
    let (status, saved) = t.send("POST", path, &t.owner, "many-key", lines).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let again = t
        .send("POST", path, &t.owner, "many-key", body(vec![]))
        .await;
    let reused = json!("idempotency_key_reused");
    assert_eq!(
        (again.0, &again.1["error"]),
        (StatusCode::CONFLICT, &reused)
    );
    let expected = json!([{ "product_id": dozen, "on_hand": 1 }, { "product_id": cup, "on_hand": 7 },
                          { "product_id": ink, "on_hand": 2 }]);
    assert_eq!(saved["lines"], expected);
    assert_eq!(
        (held(pen).await, held(cup).await, held(ink).await),
        (18, 7, 2)
    );
    let worth = |product: i64| {
        t.number(&format!(
            "SELECT value_cents FROM stock WHERE product_id = {product} AND qty > 0"
        ))
    };
    assert_eq!((worth(pen), worth(cup), worth(ink)), (7_200, 4_900, 100));
    let listed = t.ok("GET", path, &t.owner, Value::Null).await;
    assert_eq!(listed[0]["code"], "INK");
    assert_eq!(listed[2]["qty_change"], -1);
    assert_eq!(listed[2]["note"], "Shelf 1");
    assert_adds_up(&t);
}

#[tokio::test]
async fn found_goods_lose_the_cost_of_a_purchase_that_was_wrong() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    t.opening(t.retail, pen, 10, 100).await;
    let there = t.login("owner", "owner-password", Some(t.retail)).await;
    let wrong = json!({ "supplier_id": supplier, "paid_cents": 0,
                        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 1_000 }] });
    let wrong = t.ok("POST", "/purchases", &there, wrong).await;
    let found = json!({ "shop_id": t.retail, "reason": "count",
                        "lines": [{ "product_id": pen, "qty_change": 5, "seen_qty": 20 }] });
    t.ok("POST", "/stock-adjustments", &there, found).await;
    let worth = "SELECT value_cents FROM stock WHERE qty > 0";
    assert_eq!(t.number(worth), 16_000);
    let void = format!("/purchases/{}/void", wrong["id"]);
    t.ok("POST", &void, &there, json!({ "reason": "typed wrong" }))
        .await;
    assert_eq!(t.number(worth), 1_500);
    assert_eq!(t.number("SELECT value_cents / qty FROM known_costs"), 100);
    assert_adds_up(&t);
}

#[tokio::test]
async fn stock_corrections_say_why() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    let body = json!({ "shop_id": t.retail, "product_id": pen, "reason": "count", "qty_change": 3,
                       "unit_cost_cents": 500, "note": "Found behind the shelf" });
    t.ok("POST", "/stock-adjustments", &t.owner, body).await;
    t.opening(t.wholesale, pen, 5, 400).await;
    let all = t
        .ok("GET", "/stock-adjustments", &t.owner, Value::Null)
        .await;
    assert_eq!(all[0]["note"], "");
    assert_eq!(all[1]["note"], "Found behind the shelf");
    assert_eq!(all[1]["qty_change"], 3);
    let one = format!("/stock-adjustments?shop_id={}", t.retail);
    let one = t.ok("GET", &one, &t.owner, Value::Null).await;
    assert_eq!(one.as_array().unwrap().len(), 1);
    let staff = t.staff("a", &[t.retail], false).await;
    t.refused(
        "GET",
        "/stock-adjustments",
        &staff,
        Value::Null,
        "forbidden",
    )
    .await;
}

#[tokio::test]
async fn a_new_shop_keeps_the_amounts_it_is_given() {
    let t = Shops::open().await;
    let shop = json!({ "code": "N1", "name": "New", "opening_cash_cents": 100_000,
                       "cash_difference_cents": 600_000 });
    let new = t.ok("POST", "/shops", &t.owner, shop).await["id"].take();
    let shops = t.ok("GET", "/shops", &t.owner, Value::Null).await;
    let shop = (shops.as_array().unwrap().iter())
        .find(|shop| shop["id"] == new)
        .unwrap();
    assert_eq!(shop["opening_cash_cents"], 100_000);
    assert_eq!(shop["cash_difference_cents"], 600_000);
}

#[tokio::test]
async fn staff_do_not_learn_what_the_drawer_may_miss_or_what_goods_cost() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let shops = t.ok("GET", "/shops", &staff, Value::Null).await;
    assert_eq!(shops[0]["code"], "A");
    for field in ["cash_difference_cents", "opening_cash_cents"] {
        assert_eq!(shops[0].get(field), None, "{field}");
        let shops = t.ok("GET", "/shops", &t.owner, Value::Null).await;
        assert_eq!(shops[0][field], 0, "{field}");
    }
    let paid = async || {
        let report = t.ok("GET", &t.today(), &staff, Value::Null).await;
        let paid = report.get("paid_to_suppliers_cents").cloned();
        assert_eq!(report.get("freight_paid_cents").cloned(), paid);
        paid
    };
    t.trust("a", t.retail, &["see_totals"]).await;
    assert_eq!(paid().await, None);
    for right in ["see_costs", "pay_suppliers"] {
        t.trust("a", t.retail, &["see_totals", right]).await;
        assert_eq!(paid().await, Some(json!(0)), "{right}");
    }
}

#[tokio::test]
async fn parts_of_a_voucher_come_back_in_whole_kyat_and_the_rest_with_the_last() {
    let t = Shops::open().await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let pen = t.product("PEN", json!({ "1": 25_000 })).await;
    let cap = t.product("CAP", json!({ "1": 70_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let goods = json!({ "supplier_id": supplier, "discount_cents": 50_000, "lines": [
        { "product_id": pen, "qty": 7, "unit_price_cents": 20_000 },
        { "product_id": cap, "qty": 7, "unit_price_cents": 50_000 }] });
    let bought = bought(&t, &owner, goods).await;

    let sale = json!({ "discount_cents": 50_000, "paid_cents": 335_000, "lines": [
        { "product_id": pen, "qty": 7 }, { "product_id": cap, "qty": 3 }] });
    let sold = t.ok("POST", "/sales", &owner, sale).await["id"].clone();
    let path = format!("/sales/{sold}");
    let mut handed_out = 0;
    for (line, pieces) in [(0, 7), (1, 3)] {
        for returned in 0..pieces {
            let shown = t.ok("GET", &path, &owner, Value::Null).await["lines"][line].clone();
            let left = shown["refundable_cents"].as_i64().unwrap();
            let back = json!({ "sale_id": sold, "lines": [
                { "sale_line_id": shown["id"], "qty": 1, "seen_returned_qty": returned }] });
            let answer = t.ok("POST", "/returns", &owner, back).await;
            let refund = answer["refund_cents"].as_i64().unwrap();
            assert_eq!((refund % 100, left % 100), (0, 0));
            assert!(returned + 1 < pieces || refund == left);
            handed_out += refund;
        }
    }
    assert_eq!(handed_out, 335_000);

    let mut given = 0;
    for line in bought["lines"].as_array().unwrap() {
        for _ in 0..7 {
            let back = json!({ "supplier_id": supplier, "purchase_id": bought["id"],
                "lines": [{ "purchase_line_id": line["id"], "qty": 1 }] });
            let answer = t.ok("POST", "/purchase-returns", &owner, back).await;
            let amount = answer["total_cents"].as_i64().unwrap();
            assert_eq!(amount % 100, 0);
            given += amount;
        }
    }
    assert_eq!(given, 440_000);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_return_from_before_whole_kyat_is_not_paid_twice() {
    let t = Shops::open().await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let pen = t.product("PEN", json!({ "1": 50_000 })).await;
    let sale = json!({ "discount_cents": 50_000, "paid_cents": 100_000,
                       "lines": [{ "product_id": pen, "qty": 3 }] });
    let sold = t.ok("POST", "/sales", &owner, sale).await["id"].clone();
    let path = format!("/sales/{sold}");
    let line = t.ok("GET", &path, &owner, Value::Null).await["lines"][0]["id"].clone();
    let back = |qty: i64, seen: i64| {
        json!({ "sale_id": sold, "lines": [
            { "sale_line_id": line, "qty": qty, "seen_returned_qty": seen }] })
    };
    t.ok("POST", "/returns", &owner, back(1, 0)).await;
    t.sql(
        "UPDATE sale_return_lines SET amount_cents = 33333;
         UPDATE sale_returns SET total_cents = 33333, refund_cents = 33333;
         UPDATE sales SET returned_cents = 33333",
    );
    let shown = t.ok("GET", &path, &owner, Value::Null).await;
    assert_eq!(shown["lines"][0]["refundable_cents"], 66_667);
    let answer = t.ok("POST", "/returns", &owner, back(2, 1)).await;
    assert_eq!(answer["refund_cents"], 66_667);
}

#[tokio::test]
async fn reports_show_transport_paid_until_the_purchase_is_undone() {
    let t = Shops::open().await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let pen = t.product("PEN", json!({ "1": 25_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let goods = json!({ "supplier_id": supplier, "freight_cents": 3_000, "lines": [
        { "product_id": pen, "qty": 2, "unit_price_cents": 20_000 }] });
    let bought = bought(&t, &owner, goods).await;
    let paid = async || {
        let today = t.ok("GET", &t.today(), &owner, Value::Null).await;
        let profit = t.ok("GET", "/reports/profit", &owner, Value::Null).await;
        let of = |shop: i64| {
            let shops = profit["shops"].as_array().unwrap();
            let row = shops.iter().find(|row| row["shop_id"] == shop).unwrap();
            row["freight_paid_cents"].clone()
        };
        assert_eq!(today["freight_paid_cents"], of(t.retail));
        [of(t.retail), of(t.wholesale)]
    };
    assert_eq!(paid().await, [3_000, 0]);
    let void = format!("/purchases/{}/void", bought["id"]);
    t.ok("POST", &void, &owner, json!({ "reason": "typo" }))
        .await;
    assert_eq!(paid().await, [0, 0]);
}

/// Buys `qty` pieces, sold and stocked one by one, and returns the purchase as it is shown.
async fn bought(t: &Shops, token: &str, body: Value) -> Value {
    let id = t.ok("POST", "/purchases", token, body).await["id"].clone();
    let path = format!("/purchases/{id}");
    t.ok("GET", &path, token, Value::Null).await
}

#[tokio::test]
async fn goods_go_back_to_the_supplier() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    t.opening(t.retail, pen, 5, 80).await;
    t.trust("a", t.retail, &["purchase", "pay_suppliers"]).await;
    // 1,000 less 10 off, of which 400 is paid. The transport does not come back.
    let purchase = json!({ "supplier_id": supplier, "discount_cents": 10, "paid_cents": 400,
        "freight_cents": 200, "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 100 }] });
    let purchase = bought(&t, &staff, purchase).await;
    let line = purchase["lines"][0]["id"].clone();

    let back = |qty: i64, received: i64| {
        json!({ "purchase_id": purchase["id"], "received_cents": received, "remark": "wrong color",
            "lines": [{ "purchase_line_id": line, "qty": qty }] })
    };
    let detail = t
        .refused(
            "POST",
            "/purchase-returns",
            &staff,
            back(11, 0),
            "more_than_bought",
        )
        .await;
    assert_eq!(detail["left_stock_qty"], 10);
    let detail = t
        .refused(
            "POST",
            "/purchase-returns",
            &staff,
            back(3, 298),
            "received_more_than_due",
        )
        .await;
    assert_eq!(detail["due_cents"], 297);
    let first = t.ok("POST", "/purchase-returns", &staff, back(3, 97)).await;
    assert_eq!(first["number"], "A-PR-000001");
    assert_eq!(
        [
            &first["total_cents"],
            &first["received_cents"],
            &first["credited_cents"],
            &first["open_cents"]
        ],
        [297, 97, 200, 0]
    );
    // Three of these very goods left, which cost 119 each with the transport. Those that cost 80
    // are older and stay.
    assert_eq!(t.number("SELECT qty FROM stock"), 12);
    assert_eq!(
        t.number("SELECT value_cents FROM stock"),
        5 * 80 + 1_190 - 357
    );
    let shown = t
        .ok(
            "GET",
            &format!("/purchases/{}", purchase["id"]),
            &staff,
            Value::Null,
        )
        .await;
    assert_eq!([&shown["credited_cents"], &shown["due_cents"]], [200, 390]);
    assert_eq!(shown["lines"][0]["returned_stock_qty"], 3);
    assert_eq!(shown["lines"][0]["returnable_cents"], 693);
    assert_eq!(shown["returns"][0]["number"], "A-PR-000001");
    assert_adds_up(&t);

    // Only the transport is lost, 20 each. The money is in the drawer.
    let report = t.ok("GET", "/reports/profit", &t.owner, Value::Null).await;
    assert_eq!(report["shops"][0]["supplier_returns_cents"], 297 - 357);
    assert_eq!(report["shops"][0]["net_profit_cents"], -60);
    assert_eq!(report["shops"][0]["received_from_suppliers_cents"], 97);
    let day = t
        .ok(
            "GET",
            &format!("/cash-day?shop_id={}", t.retail),
            &t.owner,
            Value::Null,
        )
        .await;
    assert_eq!(day["expected_cents"], 97 - 400 - 200);

    // The rest goes back for a lower price. Then the last cent of the line is not worth more.
    let mut cheap = back(7, 0);
    cheap["lines"][0]["unit_price_cents"] = json!(100);
    let detail = t
        .refused(
            "POST",
            "/purchase-returns",
            &staff,
            cheap.clone(),
            "more_than_paid",
        )
        .await;
    assert_eq!(detail["left_cents"], 693);
    cheap["lines"][0]["unit_price_cents"] = json!(90);
    let second = t.ok("POST", "/purchase-returns", &staff, cheap).await;
    // The shop owed 390 of the 630, so the supplier owes 240.
    assert_eq!(
        [&second["credited_cents"], &second["open_cents"]],
        [390, 240]
    );
    t.refused(
        "POST",
        "/purchase-returns",
        &staff,
        back(1, 0),
        "more_than_bought",
    )
    .await;
    let debts = t
        .ok("GET", "/reports/supplier-debts", &t.owner, Value::Null)
        .await;
    assert_eq!(
        [
            &debts[0]["due_cents"],
            &debts[0]["open_cents"],
            &debts[0]["vouchers"]
        ],
        [0, 240, 0]
    );

    let list = t.ok("GET", "/purchase-returns", &staff, Value::Null).await;
    assert_eq!([&list[0]["open_cents"], &list[1]["open_cents"]], [240, 0]);
    let list = t
        .ok(
            "GET",
            "/purchase-returns?unpaid=true&q=color",
            &staff,
            Value::Null,
        )
        .await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    let shown = t
        .ok(
            "GET",
            &format!("/purchase-returns/{}", first["id"]),
            &t.owner,
            Value::Null,
        )
        .await;
    assert_eq!(shown["lines"][0]["cost_cents"], 357);
    assert_eq!(shown["lines"][0]["unit"], "purchase");
    assert_eq!(shown["refunds"][0]["amount_cents"], 97);
    assert_eq!(shown["credits"][0]["amount_cents"], 200);
    let shown = t
        .ok(
            "GET",
            &format!("/purchase-returns/{}", first["id"]),
            &staff,
            Value::Null,
        )
        .await;
    assert_eq!(shown["lines"][0].get("cost_cents"), None);
    assert_adds_up(&t);
}

#[tokio::test]
async fn what_a_supplier_owes_is_received_or_comes_off_the_next_purchase() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = |qty: i64, paid: Value| {
        json!({ "supplier_id": supplier, "paid_cents": paid,
            "lines": [{ "product_id": pen, "qty": qty, "unit_price_cents": 100 }] })
    };
    t.ok("POST", "/purchases", &staff, buy(20, Value::Null))
        .await;
    // Nobody knows from which purchase, so the price has to be typed.
    let loose = |price: Value| {
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": pen, "qty": 5, "unit": "sale", "unit_price_cents": price }] })
    };
    t.refused(
        "POST",
        "/purchase-returns",
        &staff,
        loose(Value::Null),
        "unit_price_required",
    )
    .await;
    let back = t
        .ok("POST", "/purchase-returns", &here, loose(json!(100)))
        .await;
    assert_eq!(back["open_cents"], 500);

    let open = format!("/suppliers/{supplier}/open-returns");
    t.refused("GET", &open, &staff, Value::Null, "forbidden")
        .await;
    let open = t.ok("GET", &open, &here, Value::Null).await;
    assert_eq!(
        [&open[0]["id"], &open[0]["open_cents"]],
        [&back["id"], &json!(500)]
    );
    let receive = format!("/purchase-returns/{}/receive", back["id"]);
    let amount = |cents: i64| json!({ "amount_cents": cents });
    t.refused("POST", &receive, &staff, amount(1), "forbidden")
        .await;
    let detail = t
        .refused(
            "POST",
            &receive,
            &here,
            amount(501),
            "received_more_than_due",
        )
        .await;
    assert_eq!(detail["due_cents"], 500);
    let money = t.ok("POST", &receive, &here, amount(150)).await;
    assert_eq!(money["open_cents"], 350);

    // The next purchases take the rest: 200 of a paid part, then all of another one.
    let next = t.ok("POST", "/purchases", &staff, buy(4, json!(200))).await;
    assert_eq!([&next["credited_cents"], &next["due_cents"]], [200, 0]);
    let last = t.ok("POST", "/purchases", &staff, buy(4, json!(0))).await;
    assert_eq!([&last["credited_cents"], &last["due_cents"]], [150, 250]);
    let pay = format!("/purchases/{}/payments", last["id"]);
    let detail = t
        .refused("POST", &pay, &here, amount(251), "paid_more_than_due")
        .await;
    assert_eq!(detail["due_cents"], 250);
    assert_adds_up(&t);

    // Undoing the first of them frees 200, which the other one takes.
    let reason = json!({ "reason": "typo" });
    let void = format!("/purchases/{}/void", next["id"]);
    t.ok("POST", &void, &here, reason.clone()).await;
    let due = "SELECT goods_cents - paid_cents - credited_cents FROM purchases WHERE id = ";
    assert_eq!(t.number(&format!("{due}{}", last["id"])), 50);
    // The money never came, so that is owed too.
    let refund = t.number("SELECT id FROM supplier_refunds");
    let void = format!("/supplier-refunds/{refund}/void");
    t.ok("POST", &void, &here, reason.clone()).await;
    assert_eq!(t.number(&format!("{due}{}", last["id"])), 0);
    assert_eq!(
        t.number("SELECT total_cents - credited_cents FROM purchase_returns"),
        100
    );
    assert_adds_up(&t);

    // A correction gives the credit up and takes it again.
    let mut right = buy(3, Value::Null);
    right["replaces_id"] = last["id"].clone();
    right["reason"] = json!("three");
    let right = t.ok("POST", "/purchases", &staff, right).await;
    assert_eq!([&right["paid_cents"], &right["credited_cents"]], [0, 300]);
    assert_adds_up(&t);

    // Without the return everything is owed again.
    let void = format!("/purchase-returns/{}/void", back["id"]);
    t.ok("POST", &void, &here, reason).await;
    assert_eq!(t.number(&format!("{due}{}", right["id"])), 300);
    assert_eq!(t.number("SELECT qty FROM stock"), 23);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 2_300);
    assert_eq!(profits(&t).await[0], 0);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_wrong_return_to_the_supplier_is_undone() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = |price: i64| {
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": price }] })
    };
    let wrong = t.ok("POST", "/purchases", &staff, buy(900)).await;
    let purchase = bought(&t, &staff, buy(100)).await;
    let back = json!({ "purchase_id": purchase["id"], "received_cents": 400,
        "lines": [{ "purchase_line_id": purchase["lines"][0]["id"], "qty": 4 }] });
    let back = t.ok("POST", "/purchase-returns", &staff, back).await;
    // They left at what they cost. The older goods, whose cost was typed wrong, stay.
    assert_eq!(profits(&t).await[0], 0);
    assert_eq!(
        t.number("SELECT value_cents FROM stock"),
        10 * 900 + 6 * 100
    );

    let reason = json!({ "reason": "typo" });
    let void = format!("/purchases/{}/void", purchase["id"]);
    let detail = t
        .refused("POST", &void, &here, reason.clone(), "purchase_has_returns")
        .await;
    assert_eq!(detail["returns"], json!([back["number"]]));
    let mut correct = buy(110);
    correct["replaces_id"] = purchase["id"].clone();
    correct["reason"] = json!("typo");
    t.refused(
        "POST",
        "/purchases",
        &staff,
        correct,
        "purchase_has_returns",
    )
    .await;

    // Without the wrong purchase it is the same, also when they come back.
    t.ok(
        "POST",
        &format!("/purchases/{}/void", wrong["id"]),
        &here,
        reason.clone(),
    )
    .await;
    assert_eq!(profits(&t).await[0], 0);
    assert_eq!(t.number("SELECT value_cents FROM stock"), 600);
    assert_adds_up(&t);
    let void_back = format!("/purchase-returns/{}/void", back["id"]);
    t.refused("POST", &void_back, &staff, reason.clone(), "forbidden")
        .await;
    t.ok("POST", &void_back, &here, reason.clone()).await;
    t.refused("POST", &void_back, &here, reason.clone(), "already_voided")
        .await;
    assert_eq!(t.number("SELECT value_cents FROM stock"), 1_000);
    assert_eq!(profits(&t).await[0], 0);
    assert_eq!(
        t.number("SELECT COUNT(*) FROM money_moves WHERE kind = 'supplier_refund'"),
        0
    );
    let undone = t.ok("GET", "/voids", &t.owner, Value::Null).await;
    assert_eq!(undone[0]["kind"], "purchase_return");
    // Now the purchase can go as well.
    t.ok("POST", &void, &here, reason).await;
    assert_adds_up(&t);
}

/// Some of the goods that go back were sold meanwhile, so others leave for them. What those cost
/// was typed wrong.
#[tokio::test]
async fn others_that_went_back_instead_cost_less_once_a_wrong_purchase_is_undone() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = |price: i64| {
        json!({ "supplier_id": supplier,
            "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": price }] })
    };
    let first = bought(&t, &here, buy(100)).await;
    let wrong = t.ok("POST", "/purchases", &here, buy(900)).await;
    t.ok("POST", "/purchases", &here, buy(110)).await;
    let sale = json!({ "paid_cents": 2_400, "lines": [{ "product_id": pen, "qty": 8 }] });
    t.ok("POST", "/sales", &here, sale).await;
    let back = json!({ "purchase_id": first["id"],
        "lines": [{ "purchase_line_id": first["lines"][0]["id"], "qty": 4 }] });
    let back = t.ok("POST", "/purchase-returns", &here, back).await;
    let gained = async || {
        let report = t.ok("GET", "/reports/profit", &t.owner, Value::Null).await;
        let shop = &report["shops"][0];
        shop["supplier_returns_cents"].as_i64().unwrap()
            + shop["cost_corrections_cents"].as_i64().unwrap()
    };
    let held = || t.number("SELECT value_cents FROM stock");
    assert_eq!(gained().await, 400 - (2 * 100 + 2 * 900));
    assert_eq!(held(), 8 * 900 + 10 * 110);
    assert_adds_up(&t);

    let reason = json!({ "reason": "typo" });
    let void = format!("/purchases/{}/void", wrong["id"]);
    t.ok("POST", &void, &here, reason.clone()).await;
    assert_eq!(gained().await, 400 - (2 * 100 + 2 * 110));
    assert_eq!(held(), 8 * 110);
    assert_adds_up(&t);
    let void = format!("/purchase-returns/{}/void", back["id"]);
    t.ok("POST", &void, &here, reason).await;
    assert_eq!(gained().await, 0);
    assert_eq!(held(), 2 * 100 + 10 * 110);
    assert_adds_up(&t);
}

#[tokio::test]
async fn packs_that_became_pieces_go_back_at_what_they_cost() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let dozen = t.product("PEN12", json!({ "1": 3_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    t.opening(t.retail, pen, 30, 80).await;
    // 7 for 1,001 in all with the transport, so 143 each.
    let purchase = json!({ "supplier_id": supplier, "freight_cents": 21, "lines": [
        { "product_id": dozen, "qty": 7, "unit_price_cents": 140 }] });
    let purchase = bought(&t, &here, purchase).await;
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &here, link)
        .await;
    let back = json!({ "purchase_id": purchase["id"],
        "lines": [{ "purchase_line_id": purchase["lines"][0]["id"], "qty": 2 }] });
    t.ok("POST", "/purchase-returns", &here, back).await;
    let left = format!("SELECT value_cents FROM stock WHERE product_id = {pen}");
    assert_eq!(t.number(&left), 30 * 80 + 1_001 - 286);
    assert_eq!(profits(&t).await[0], 2 * 140 - 286);
    assert_adds_up(&t);
}

#[tokio::test]
async fn boxes_and_linked_codes_go_back_by_the_piece() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let dozen = t.product("PEN12", json!({ "1": 3_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let link = |units: i64| json!({ "base_product_id": pen, "units": units });
    t.ok("PUT", &format!("/products/{dozen}/link"), &here, link(12))
        .await;
    let purchase = json!({ "supplier_id": supplier, "paid_cents": 0, "lines": [
        { "product_id": dozen, "qty": 5, "unit_price_cents": 1_200 },
        { "product_id": dozen, "qty": 1, "foc": true }] });
    let purchase = bought(&t, &here, purchase).await;
    let back = |line: usize, qty: i64| {
        json!({ "purchase_id": purchase["id"],
            "lines": [{ "purchase_line_id": purchase["lines"][line]["id"], "qty": qty }] })
    };
    // A dozen still has the twelve pieces it came with.
    t.ok("PUT", &format!("/products/{dozen}/link"), &here, link(10))
        .await;
    let paid = t.ok("POST", "/purchase-returns", &here, back(0, 2)).await;
    assert_eq!(paid["total_cents"], 2_400);
    let free = t.ok("POST", "/purchase-returns", &here, back(1, 1)).await;
    assert_eq!(free["total_cents"], 0);
    assert_eq!(
        t.number(&format!("SELECT qty FROM stock WHERE product_id = {pen}")),
        36
    );
    assert_adds_up(&t);

    // Not more than there is, unless the shop sells what the computer does not know.
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 30 }], "paid_cents": 9_000 });
    t.ok("POST", "/sales", &here, sale).await;
    // Also not where people may sell what the computer does not know.
    let detail = t
        .refused(
            "POST",
            "/purchase-returns",
            &here,
            back(0, 1),
            "not_enough_stock",
        )
        .await;
    assert_eq!(detail["on_hand"], 6);
    assert_adds_up(&t);
}

/// Parts are rounded to whole kyat. Whatever is undone in between, all of it gives what was paid.
#[tokio::test]
async fn undoing_a_part_that_went_back_loses_nothing_of_what_was_paid() {
    let t = Shops::open().await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let pen = t.product("PEN", json!({ "1": 500 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    // One voucher after the other for a line of four that cost 600 cents: how many go back, at which
    // agreed price for each, whether it is undone at the end of this list, and what it gives.
    let undone = true;
    let kept = false;
    for (name, parts, then) in [
        // The first and the last piece give 100, the two between them 200.
        (
            "the middle one",
            vec![
                (1, None, kept, 100),
                (1, None, undone, 200),
                (1, None, kept, 100),
            ],
            vec![(2, None, 400)],
        ),
        (
            "the rest in two parts",
            vec![
                (1, None, kept, 100),
                (1, None, undone, 200),
                (1, None, kept, 100),
            ],
            vec![(1, None, 200), (1, None, 200)],
        ),
        (
            "both small ones",
            vec![
                (1, None, undone, 100),
                (1, None, kept, 200),
                (1, None, undone, 100),
            ],
            vec![(1, None, 100), (2, None, 300)],
        ),
        // Whoever agreed on less does not get the difference back with the other pieces.
        (
            "beside an agreed price",
            vec![
                (1, None, undone, 100),
                (1, Some(50), kept, 50),
                (1, None, kept, 100),
            ],
            vec![(2, None, 400)],
        ),
        (
            "the agreed price itself",
            vec![
                (1, None, kept, 100),
                (1, Some(50), undone, 50),
                (1, None, kept, 100),
            ],
            vec![(2, None, 400)],
        ),
        // Never more than was paid.
        (
            "beside a high agreed price",
            vec![
                (1, None, undone, 100),
                (1, Some(450), kept, 450),
                (1, None, kept, 50),
            ],
            vec![(2, None, 100)],
        ),
    ] {
        let bought = json!({ "supplier_id": supplier, "discount_cents": 200,
                             "lines": [{ "product_id": pen, "qty": 4, "unit_price_cents": 200 }] });
        let bought = t.ok("POST", "/purchases", &here, bought).await["id"].clone();
        let path = format!("/purchases/{bought}");
        let send = async |qty: i64, price: Option<i64>| {
            let line = t.ok("GET", &path, &here, Value::Null).await["lines"][0].take();
            let mut back = json!({ "purchase_line_id": line["id"], "qty": qty,
                                   "seen_returned_stock_qty": line["returned_stock_qty"] });
            if let Some(price) = price {
                back["unit_price_cents"] = json!(price);
            }
            let body = json!({ "purchase_id": bought, "lines": [back] });
            t.ok("POST", "/purchase-returns", &here, body).await
        };
        let mut wrong = vec![];
        for (qty, price, undo, gives) in parts {
            let back = send(qty, price).await;
            assert_eq!(back["total_cents"], gives, "{name}, before");
            if undo {
                wrong.push(format!("/purchase-returns/{}/void", back["id"]));
            }
        }
        for void in wrong {
            let reason = json!({ "reason": "Typed twice" });
            t.ok("POST", &void, &here, reason).await;
        }
        for (qty, price, gives) in then {
            assert_eq!(send(qty, price).await["total_cents"], gives, "{name}");
        }
        let line = t.ok("GET", &path, &here, Value::Null).await["lines"][0].take();
        assert_eq!(line["returned_stock_qty"], 4, "{name}");
    }
    assert_adds_up(&t);
}

#[tokio::test]
async fn returned_goods_are_taken_from_the_code_that_holds_them_now() {
    let t = Shops::open().await;
    let cup = t.product("CUP", json!({ "1": 300 })).await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let dozen = t.product("PEN12", json!({ "1": 3_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let link = async |id: i64, body: Value| {
        t.ok("PUT", &format!("/products/{id}/link"), &here, body)
            .await
    };
    let buy = async || {
        let body = json!({ "supplier_id": supplier,
            "lines": [{ "product_id": dozen, "qty": 5, "unit_price_cents": 1_200 }] });
        let bought = bought(&t, &here, body).await;
        json!({ "purchase_id": bought["id"],
            "lines": [{ "purchase_line_id": bought["lines"][0]["id"], "qty": 2 }] })
    };
    let held = |id: i64| t.number(&format!("SELECT qty FROM stock WHERE product_id = {id}"));

    // The dozen held its own stock, which became pieces.
    let back = buy().await;
    link(dozen, json!({ "base_product_id": pen, "units": 12 })).await;
    t.ok("POST", "/purchase-returns", &here, back.clone()).await;
    assert_eq!(held(pen), 36);
    // Alone again it holds nothing, and nobody knows where its goods are.
    link(dozen, Value::Null).await;
    t.refused(
        "POST",
        "/purchase-returns",
        &here,
        back,
        "code_linked_since",
    )
    .await;

    // The pieces it came with became pieces of another code.
    link(dozen, json!({ "base_product_id": pen, "units": 12 })).await;
    let back = buy().await;
    link(dozen, Value::Null).await;
    link(pen, json!({ "base_product_id": cup, "units": 2 })).await;
    let back = t.ok("POST", "/purchase-returns", &here, back).await;
    assert_eq!((held(pen), held(cup)), (0, 2 * (36 + 60 - 24)));
    let void = format!("/purchase-returns/{}/void", back["id"]);
    let reason = json!({ "reason": "typo" });
    t.ok("POST", &void, &here, reason.clone()).await;
    assert_eq!(held(cup), 2 * (36 + 60));
    t.refused(
        "POST",
        "/purchase-returns/99/void",
        &here,
        reason,
        "not_found",
    )
    .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn retry_receipts_follow_the_collecting_shops_current_reach() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({"1":300, "2":300})).await;
    let customer = t.party("customers", "09111111").await;
    let here = t.staff("here", &[t.retail], false).await;
    let away = t.staff("away", &[t.wholesale], false).await;
    let sale = json!({"customer_id":customer, "paid_cents":0, "due_cents":300,
        "lines":[{"product_id":pen,"qty":1}]});
    t.opening(t.retail, pen, 1, 100).await;
    t.opening(t.wholesale, pen, 1, 100).await;
    let local = t.ok("POST", "/sales", &here, sale.clone()).await;
    let remote = t.ok("POST", "/sales", &away, sale).await;
    t.trust("here", t.retail, &["collect_debts"]).await;
    for (path, key, due) in [
        (format!("/customers/{customer}/receipts"), "all-shops", 600),
        (format!("/sales/{}/receipts", remote["id"]), "one-sale", 300),
    ] {
        let body = json!({"amount_cents":100,"seen_due_cents":due});
        let post = || t.send("POST", &path, &here, key, body.clone());
        t.sql("UPDATE shops SET takes_all_payments = true");
        let saved = post().await;
        assert_eq!(saved.0, StatusCode::OK, "{saved:?}");
        assert_eq!(saved.1["due_cents"], due - 100);
        if due == 600 {
            // The allocation is local but the total includes both shops.
            assert_eq!(saved.1["sales"][0]["sale_id"], local["id"]);
        }
        t.sql("UPDATE shops SET takes_all_payments = false");
        assert_eq!(
            post().await,
            (
                StatusCode::NOT_FOUND,
                json!({"error":"not_found","detail":{"already_saved":true}})
            )
        );
        t.sql("UPDATE shops SET takes_all_payments = true");
        assert_eq!(post().await, saved);
    }
    t.sql("UPDATE requests SET fingerprint = split_part(fingerprint, ':', 1), response = (response::jsonb - '_across_shops')::text WHERE key = 'all-shops'");
    t.sql("UPDATE shops SET takes_all_payments = false");
    let path = format!("/customers/{customer}/receipts");
    let body = json!({"amount_cents":100,"seen_due_cents":600});
    let legacy = t.send("POST", &path, &here, "all-shops", body).await;
    assert_eq!(
        legacy,
        (
            StatusCode::NOT_FOUND,
            json!({"error":"not_found","detail":null})
        )
    );
    assert_eq!(t.number("SELECT count(*) FROM receipts"), 2);
    assert_adds_up(&t);
}

async fn check_payment_retry(kind: &str) {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({"1": 300})).await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let staff = t.staff("alex", &[t.retail], false).await;
    let other = t.staff("sam", &[t.retail], false).await;
    let (path, right) = if kind == "purchase" {
        let supplier = t.party("suppliers", "09222222").await;
        let body = json!({"supplier_id":supplier, "paid_cents":0,
            "lines":[{"product_id":pen,"qty":3,"unit_price_cents":100}]});
        let purchase = t.ok("POST", "/purchases", &owner, body).await;
        (
            format!("/purchases/{}/payments", purchase["id"]),
            "pay_suppliers",
        )
    } else {
        let customer = t.party("customers", "09111111").await;
        t.opening(t.retail, pen, 1, 100).await;
        let body = json!({"customer_id":customer, "paid_cents":0, "due_cents":300,
            "lines":[{"product_id":pen,"qty":1}]});
        let sale = t.ok("POST", "/sales", &owner, body).await;
        let path = if kind == "sale" {
            format!("/sales/{}/receipts", sale["id"])
        } else {
            format!("/customers/{customer}/receipts")
        };
        (path, "collect_debts")
    };
    let body = json!({"amount_cents":100,"seen_due_cents":300});
    let key = "one-payment";
    t.trust("alex", t.retail, &[]).await;
    let refused = t.send("POST", &path, &staff, key, body.clone()).await;
    assert_eq!(refused.0, StatusCode::FORBIDDEN);
    assert!(refused.1["detail"].get("already_saved").is_none());
    t.trust("alex", t.retail, &[right]).await;
    let answer = t.send("POST", &path, &staff, key, body.clone()).await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    assert_eq!(answer.1["due_cents"], 200);
    assert!(answer.1.get("_across_shops").is_none());
    t.trust("alex", t.retail, &[]).await;
    let again = t.login("alex", "staff-password", Some(t.retail)).await;
    let denied = t.send("POST", &path, &again, key, body.clone()).await;
    assert_eq!(denied.0, StatusCode::FORBIDDEN);
    assert_eq!(
        denied.1,
        json!({"error":"forbidden","detail":{"already_saved":true}})
    );
    t.trust("sam", t.retail, &[]).await;
    assert_eq!(
        t.send("POST", &path, &other, key, body.clone()).await,
        refused
    );
    t.trust("alex", t.retail, &[right]).await;
    assert_eq!(
        t.send("POST", &path, &again, key, body.clone()).await,
        answer
    );
    // Replies saved before actor information was recorded.
    t.sql("UPDATE requests SET fingerprint = split_part(fingerprint, ':', 1), response = (response::jsonb - '_across_shops')::text WHERE key = 'one-payment'");
    t.trust("alex", t.retail, &[]).await;
    assert_eq!(
        t.send("POST", &path, &again, key, body.clone()).await,
        refused
    );
    assert_eq!(t.send("POST", &path, &owner, key, body).await, answer);
    if kind == "purchase" {
        assert_eq!(t.number("SELECT count(*) FROM supplier_payments"), 1);
    } else {
        assert_eq!(t.number("SELECT count(*) FROM receipts"), 1);
        assert_eq!(
            t.number("SELECT count(*) FROM receipt_shares"),
            i64::from(kind == "customer")
        );
    }
    assert_adds_up(&t);
}

#[tokio::test]
async fn retry_supplier_payment() {
    check_payment_retry("purchase").await;
}

#[tokio::test]
async fn retry_customer_receipt() {
    check_payment_retry("customer").await;
}

#[tokio::test]
async fn retry_sale_receipt() {
    check_payment_retry("sale").await;
}

#[tokio::test]
async fn retry_supplier_return_shows_only_the_current_callers_balance_fields() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({"1": 300})).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("buyer", &[t.retail], false).await;
    let owner = t.login("owner", "owner-password", Some(t.retail)).await;
    let bought = json!({"supplier_id": supplier, "paid_cents": 90,
        "lines": [{"product_id": pen, "qty": 3, "unit_price_cents": 100}]});
    t.ok("POST", "/purchases", &owner, bought).await;
    let body = json!({"supplier_id":supplier, "lines":[{"product_id":pen,"qty":1,"unit_price_cents":300}]});
    for (key, first, next, credit) in [
        ("owner-first", &owner, &staff, 210),
        ("buyer-first", &staff, &owner, 0),
    ] {
        let mut original = None;
        for who in [first, next, first] {
            let (status, answer) = t
                .send("POST", "/purchase-returns", who, key, body.clone())
                .await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let saved = original.get_or_insert_with(|| answer.clone());
            assert_eq!(answer["id"], saved["id"]);
            if who == first {
                assert_eq!(&answer, saved);
            }
            assert_eq!(answer["total_cents"], 300);
            if who == &owner {
                assert_eq!(answer["open_cents"], 300 - credit);
                assert_eq!(answer["credited_cents"], credit);
            } else {
                for field in ["open_cents", "credited_cents", "credits"] {
                    assert!(answer.get(field).is_none());
                }
            }
        }
    }
    t.trust("buyer", t.retail, &[]).await;
    for (key, saved) in [
        ("owner-first", false),
        ("buyer-first", true),
        ("fresh-key", false),
    ] {
        let (status, answer) = t
            .send("POST", "/purchase-returns", &staff, key, body.clone())
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            answer["detail"].get("already_saved"),
            saved.then_some(&Value::Bool(true))
        );
    }
    t.trust("buyer", t.wholesale, &["purchase"]).await;
    let away = t.login("buyer", "staff-password", Some(t.wholesale)).await;
    for token in [&staff, &away] {
        let (status, answer) = t
            .send(
                "POST",
                "/purchase-returns",
                token,
                "buyer-first",
                body.clone(),
            )
            .await;
        assert_eq!(
            status,
            if token == &staff {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::CONFLICT
            }
        );
        assert!(answer["detail"].get("already_saved").is_none());
    }
    assert_eq!(t.stock(pen, t.retail).await, 1);
    assert_eq!(t.number("SELECT count(*) FROM purchase_returns"), 2);
    assert_adds_up(&t);
}

#[tokio::test]
async fn retry_transfer_respects_current_rights_and_history_without_editing_again() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({"1": 300})).await;
    t.opening(t.wholesale, pen, 5, 100).await;
    let sender = t.staff("sender", &[t.wholesale], false).await;
    let receiver = t.staff("receiver", &[t.retail], false).await;
    let send = json!({"to_shop_id":t.retail,"lines":[{"product_id":pen,"qty":2}]});
    let id = t.ok("POST", "/transfers", &sender, send).await["id"].clone();
    let body = json!({"lines":[{"product_id":pen,"qty":3}]});
    let mut retries = vec![];
    for (action, token, name, shop) in [
        ("count", &receiver, "receiver", t.retail),
        ("correct", &sender, "sender", t.wholesale),
    ] {
        let path = format!("/transfers/{id}/{action}");
        let key = format!("retry-{action}");
        let answer = t.send("POST", &path, token, &key, body.clone()).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
        retries.push((path, key, token, name, shop, answer));
    }
    let events = t.number("SELECT count(*) FROM transfer_events");
    t.sql("UPDATE transfers SET business_date = business_date - 1");
    for (path, key, token, name, shop, answer) in retries {
        let retry = || t.send("POST", &path, token, &key, body.clone());
        t.trust(name, shop, &[]).await;
        assert_eq!(
            retry().await,
            (
                StatusCode::FORBIDDEN,
                json!({"error":"forbidden","detail":{"already_saved":true}})
            )
        );
        t.trust(name, shop, &["transfer"]).await;
        // A repeat reads the saved answer, even if a new correction would need extra rights.
        assert_eq!(retry().await, answer);
        t.sql("UPDATE transfers SET last_date = last_date - 100");
        assert_eq!(
            retry().await,
            (
                StatusCode::NOT_FOUND,
                json!({"error":"not_found","detail":{"already_saved":true}})
            )
        );
        t.sql("UPDATE transfers SET last_date = last_date + 100");
    }
    assert_eq!(t.number("SELECT count(*) FROM transfer_events"), events);
    assert_eq!(t.stock(pen, t.retail).await, 3);
}

#[tokio::test]
async fn retry_supplier_refund_still_needs_payment_access() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({"1": 300})).await;
    let supplier = t.party("suppliers", "09222222").await;
    t.opening(t.retail, pen, 1, 100).await;
    let buyer = t.staff("buyer", &[t.retail], false).await;
    let body =
        json!({"supplier_id":supplier,"lines":[{"product_id":pen,"qty":1,"unit_price_cents":300}]});
    let returned = t.ok("POST", "/purchase-returns", &buyer, body).await;
    let path = format!("/purchase-returns/{}/receive", returned["id"]);
    let post = || {
        t.send(
            "POST",
            &path,
            &buyer,
            "one-refund",
            json!({"amount_cents":100,"seen_open_cents":300}),
        )
    };
    t.trust("buyer", t.retail, &["pay_suppliers"]).await;
    let answer = post().await;
    assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
    assert_eq!(answer.1["open_cents"], 200);
    t.trust("buyer", t.retail, &["purchase"]).await;
    assert_eq!(
        post().await,
        (
            StatusCode::FORBIDDEN,
            json!({"error":"forbidden","detail":{"already_saved":true}})
        )
    );
    t.trust("buyer", t.retail, &["pay_suppliers"]).await;
    assert_eq!(post().await, answer);
    assert_eq!(t.number("SELECT count(*) FROM supplier_refunds"), 1);
    assert_adds_up(&t);
}

#[tokio::test]
async fn whoever_may_not_see_debts_does_not_learn_them_from_a_return() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let staff = t.staff("a", &[t.retail], false).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let line = json!([{ "product_id": pen, "qty": 5, "unit_price_cents": 100 }]);
    let debt = json!({ "supplier_id": supplier, "paid_cents": 77, "lines": line });
    t.ok("POST", "/purchases", &here, debt).await;
    let back = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 9_000 }] });
    let back = t.ok("POST", "/purchase-returns", &staff, back).await;
    let path = format!("/purchase-returns/{}", back["id"]);
    let shown = t.ok("GET", &path, &staff, Value::Null).await;
    let list = t.ok("GET", "/purchase-returns", &staff, Value::Null).await;
    for answer in [&back, &shown, &list[0]] {
        assert_eq!(answer["total_cents"], 9_000);
        for secret in ["credited_cents", "open_cents", "credits"] {
            assert_eq!(answer.get(secret), None);
        }
    }
    let unpaid = "/purchase-returns?unpaid=true";
    t.refused("GET", unpaid, &staff, Value::Null, "forbidden")
        .await;
    let shown = t.ok("GET", &path, &here, Value::Null).await;
    assert_eq!(
        [&shown["credited_cents"], &shown["open_cents"]],
        [423, 8_577]
    );
    // Reuse the same route across permission changes. Payment rights and
    // cost visibility are independent, even for the very same item.
    assert_eq!(shown["lines"][0]["cost_cents"], 100);
    for (costs, debts) in [
        (false, false),
        (true, false),
        (false, true),
        (true, true),
        (false, false),
    ] {
        let mut rights = vec!["purchase"];
        if costs {
            rights.push("see_costs");
        }
        if debts {
            rights.push("pay_suppliers");
        }
        t.trust("a", t.retail, &rights).await;
        let current = t.ok("GET", &path, &staff, Value::Null).await;
        let mut expected = shown.clone();
        if !costs {
            expected["lines"][0]
                .as_object_mut()
                .unwrap()
                .remove("cost_cents");
        }
        if !debts {
            for field in ["credited_cents", "open_cents", "credits"] {
                expected.as_object_mut().unwrap().remove(field);
            }
        }
        assert_eq!(current, expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_payment_that_moves_to_another_supplier_is_voided_there() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 300 })).await;
    let first = t.party("suppliers", "09222222").await;
    let second = t.party("suppliers", "09333333").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let line = json!([{ "product_id": pen, "qty": 10, "unit_price_cents": 100 }]);
    let buy = json!({ "supplier_id": first, "lines": line });
    let purchase = t.ok("POST", "/purchases", &here, buy).await;
    let back = json!({ "supplier_id": second,
        "lines": [{ "product_id": pen, "qty": 5, "unit_price_cents": 100 }] });
    t.ok("POST", "/purchase-returns", &here, back).await;

    t.db.run(&format!(
        "BEGIN; SELECT 1 FROM suppliers WHERE id = {first} FOR UPDATE"
    ));
    let correct = json!({ "supplier_id": second, "replaces_id": purchase["id"],
        "reason": "typo", "lines": line });
    let wait = || tokio::time::sleep(std::time::Duration::from_millis(400));
    let payment = "/supplier-payments/1/void";
    tokio::join!(
        t.ok("POST", "/purchases", &here, correct),
        async {
            wait().await;
            t.ok("POST", payment, &here, json!({ "reason": "typo" }))
                .await
        },
        async {
            wait().await;
            wait().await;
            t.db.run("COMMIT");
        }
    );
    let due = "SELECT goods_cents - paid_cents - credited_cents FROM purchases WHERE NOT voided";
    assert_eq!(t.number(due), 500);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_colleagues_new_price_is_not_undone_by_an_old_form() {
    let t = Shops::open().await;
    let cup = t.product("CUP", json!({ "1": 1_000, "2": 900 })).await;
    let dozen = t.product("DOZEN", json!({})).await;
    let link = json!({ "base_product_id": cup, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    let read = async |id: i64| {
        let found = t
            .ok("GET", &format!("/products?ids={id}"), &t.owner, Value::Null)
            .await;
        found[0].clone()
    };
    let form = |product: &Value, name: &str, prices: &Value| {
        let mut form = json!({ "name": name, "prices": prices });
        for field in "code barcode brand group subgroup sale_unit purchase_unit
                      units_per_purchase_unit active photo_url version"
            .split_whitespace()
        {
            form[field] = product[field].clone();
        }
        form
    };
    let raise = async |cents: i64| {
        let path = format!("/products/{cup}/prices");
        t.ok("PUT", &path, &t.owner, json!({ "1": cents })).await;
    };

    let path = format!("/products/{cup}");
    let old = read(cup).await;
    raise(1_500).await;
    let stale = form(&old, "Tea cup", &old["prices"]);
    let detail = t
        .refused("PUT", &path, &t.owner, stale, "changed_since")
        .await;
    let now = read(cup).await;
    assert_eq!(now["prices"]["1"], 1_500);
    assert_eq!(now["name"], old["name"]);
    assert_eq!(detail["version"], now["version"]);
    t.ok(
        "PUT",
        &path,
        &t.owner,
        form(&now, "Tea cup", &now["prices"]),
    )
    .await;

    // A box without a price of its own shows what the pieces in it cost.
    let path = format!("/products/{dozen}");
    let old = read(dozen).await;
    assert_eq!(old["prices"]["1"], 18_000);
    raise(2_000).await;
    let stale = form(&old, "Twelve cups", &old["prices"]);
    t.refused("PUT", &path, &t.owner, stale, "changed_since")
        .await;
    let now = read(dozen).await;
    assert_eq!(now["prices"]["1"], 24_000);
    t.ok(
        "PUT",
        &path,
        &t.owner,
        form(&now, "Twelve cups", &now["prices"]),
    )
    .await;
    raise(2_500).await;
    assert_eq!(read(dozen).await["prices"]["1"], 30_000);
}

#[tokio::test]
async fn a_changed_cost_does_not_make_anyone_count_again() {
    let t = Shops::open().await;
    let cup = t.product("CUP", json!({ "1": 1_000 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let there = t.login("owner", "owner-password", Some(t.wholesale)).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let bought = json!({ "supplier_id": supplier, "freight_cents": 0,
                         "lines": [{ "product_id": cup, "qty": 10, "unit_price_cents": 500 }] });
    t.ok("POST", "/purchases", &there, bought.clone()).await;
    let mut dearer = bought;
    dearer["lines"][0]["unit_price_cents"] = json!(700);
    let purchase = t.ok("POST", "/purchases", &there, dearer.clone()).await;
    t.moved(&there, &here, t.retail, cup, 14).await;

    let look = format!("/products?ids={cup}&counting=true");
    let seen = t.ok("GET", &look, &here, Value::Null).await[0]["last_move"].clone();
    let costs = "SELECT COUNT(*) FROM stock_moves WHERE qty = 0";
    assert_eq!(t.number(costs), 0);
    dearer["lines"][0]["unit_price_cents"] = json!(600);
    dearer["replaces_id"] = purchase["id"].clone();
    dearer["reason"] = json!("typed wrong");
    t.ok("POST", "/purchases", &there, dearer).await;
    assert!(
        t.number(costs) > 0,
        "the cost of the goods here did not change"
    );
    let count = json!({ "lines": [{ "product_id": cup, "qty": 14, "last_move": seen }] });
    t.ok("POST", "/stock-checks", &here, count.clone()).await;

    let sale = json!({ "paid_cents": 1_000, "lines": [{ "product_id": cup, "qty": 1 }] });
    t.ok("POST", "/sales", &here, sale).await;
    t.refused("POST", "/stock-checks", &here, count, "moved_since")
        .await;
}

#[tokio::test]
async fn an_arrival_is_open_again_when_the_supplier_was_wrong() {
    let t = Shops::open().await;
    let cup = t.product("CUP", json!({ "1": 1_000 })).await;
    let right = t.party("suppliers", "09222222").await;
    let wrong = t.party("suppliers", "09333333").await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let goods = json!({ "supplier_id": wrong, "photo": "a/1.jpg" });
    let arrival = t.ok("POST", "/arrivals", &here, goods).await["id"].clone();
    let bought = |supplier: i64| {
        json!({ "supplier_id": supplier, "freight_cents": 0,
                "lines": [{ "product_id": cup, "qty": 10, "unit_price_cents": 500 }] })
    };
    let mut first = bought(wrong);
    first["arrival_id"] = arrival.clone();
    let first = t.ok("POST", "/purchases", &here, first).await["id"].clone();
    let holds = format!("SELECT COALESCE(purchase_id, 0) FROM arrivals WHERE id = {arrival}");
    assert_eq!(t.number(&holds), first.as_i64().unwrap());

    let mut same = bought(wrong);
    same["replaces_id"] = first;
    same["reason"] = json!("typed wrong");
    let same = t.ok("POST", "/purchases", &here, same).await["id"].clone();
    assert_eq!(t.number(&holds), same.as_i64().unwrap());

    let mut other = bought(right);
    other["replaces_id"] = same;
    other["reason"] = json!("other supplier");
    t.ok("POST", "/purchases", &here, other).await;
    assert_eq!(t.number(&holds), 0);
}

#[tokio::test]
async fn an_app_can_ask_what_the_server_offers() {
    let shops = Shops::open().await;
    let request = Request::get("/health").body(Body::empty()).unwrap();
    let reply = shops.app.clone().oneshot(request).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.headers()["api"], embryo_lite::API.to_string());
    assert_eq!(reply.headers()["oldest"], embryo_lite::OLDEST.to_string());
    let body = to_bytes(reply.into_body(), 100).await.unwrap();
    assert_eq!(body, "ok");
}

#[tokio::test]
async fn a_shop_can_hold_goods_worth_more_than_one_voucher_may_be() {
    let t = Shops::open().await;
    let gold = t.product("GOLD", json!({ "1": 100 })).await;
    // Each of these is worth the most that one voucher may be.
    for held in [100, 200, 300] {
        t.opening(t.retail, gold, 100, 10_000_000_000).await;
        assert_eq!(t.stock(gold, t.retail).await, held);
    }
    assert_adds_up(&t);
}

#[tokio::test]
async fn staff_never_see_goods_on_the_way_between_other_shops() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.wholesale, pen, 5, 60).await;
    let elsewhere = json!({ "code": "C", "name": "Shop C" });
    let elsewhere = t.ok("POST", "/shops", &t.owner, elsewhere).await["id"]
        .as_i64()
        .unwrap();
    let sender = t.staff("b", &[t.wholesale], false).await;
    let send = json!({ "to_shop_id": t.retail, "lines": [{ "product_id": pen, "qty": 1 }] });
    t.ok("POST", "/transfers", &sender, send).await;
    let stranger = t.staff("c", &[elsewhere], false).await;
    for (who, seen) in [(&sender, 1), (&stranger, 0), (&t.owner, 1)] {
        for list in ["/transfers?open=true", "/transfers"] {
            let shown = t.ok("GET", list, who, Value::Null).await;
            assert_eq!(shown.as_array().unwrap().len(), seen, "{list}");
        }
    }
}

#[tokio::test]
async fn correcting_a_purchase_needs_a_right_to_change_how_a_colleague_paid() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let bank = json!({ "name": "Bank", "active": true });
    let bank = t.ok("POST", "/payment-methods", &t.owner, bank).await["id"].clone();
    let ann = t.staff("ann", &[t.retail], false).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    let buy = json!({ "supplier_id": supplier, "paid_cents": 0,
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 50 }] });
    let bought = t.ok("POST", "/purchases", &ann, buy.clone()).await["id"].clone();
    let pay = format!("/purchases/{bought}/payments");
    t.ok("POST", &pay, &first, json!({ "amount_cents": 500 }))
        .await;
    let mut other = buy;
    other["paid_cents"] = json!(500);
    other["replaces_id"] = bought;
    other["reason"] = json!("typo");
    other["method_id"] = bank;
    let detail = t
        .refused("POST", "/purchases", &ann, other.clone(), "forbidden")
        .await;
    assert_eq!(detail["right"], "can_pay_suppliers");
    t.ok("POST", "/purchases", &first, other).await;
}

#[tokio::test]
async fn a_linked_box_still_shows_what_it_sold_for_before() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let dozen = t.product("DOZEN", json!({ "1": 1_100 })).await;
    let first = t.login("owner", "owner-password", Some(t.retail)).await;
    for product in [pen, dozen] {
        t.opening(t.retail, product, 50, 7).await;
    }
    let sell = |product: i64, qty: i64, paid: i64| json!({ "lines": [{ "product_id": product, "qty": qty }], "paid_cents": paid });
    t.ok("POST", "/sales", &first, sell(dozen, 1, 1_100)).await;
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &first, link)
        .await;
    t.ok("POST", "/sales", &first, sell(dozen, 2, 2_200)).await;
    t.ok("POST", "/sales", &first, sell(pen, 5, 500)).await;
    for (product, sold) in [(dozen, json!([2, 1])), (pen, json!([5]))] {
        let path = format!("/products/{product}/recent-sales");
        let rows = t.ok("GET", &path, &first, Value::Null).await;
        let rows: Vec<_> = (rows.as_array().unwrap().iter())
            .map(|row| row["qty"].clone())
            .collect();
        assert_eq!(json!(rows), sold);
    }
}

/// A sale made offline has the day it was made, but is saved after sales of later days. So has an
/// old debt.
#[tokio::test]
async fn sales_that_arrive_late_are_among_the_recent_ones() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let dozen = t.product("DOZEN", json!({ "1": 1_100 })).await;
    let cup = t.product("CUP", json!({ "1": 100 })).await;
    for product in [pen, dozen, cup] {
        t.opening(t.retail, product, 5_000, 7).await;
    }
    let staff = [
        t.staff("a", &[t.retail], false).await,
        t.staff("b", &[t.retail], false).await,
    ];
    let customer = t.party("customers", "09111111").await;
    t.sql(&format!(
        "INSERT INTO sales (number, shop_id, customer_id, user_id, business_date, created_at,
             total_cents, old_debt)
         SELECT 'OLD', {}, {customer}, 1, (now() AT TIME ZONE 'Asia/Yangon')::DATE, 0, 100, true",
        t.retail
    ));
    // The same on every run.
    let mut number: i64 = 7;
    let mut roll = |sides: i64| {
        number = number * 48_271 % 2_147_483_647;
        number % sides
    };
    // The newest last: who sold how many of what, and how long ago.
    let mut sold = Vec::new();
    for place in 0..90 {
        if place == 45 {
            let link = json!({ "base_product_id": pen, "units": 12 });
            let path = format!("/products/{dozen}/link");
            t.ok("PUT", &path, &t.owner, link).await;
        }
        let (who, product) = (roll(2) as usize, [pen, pen, dozen, cup][roll(4) as usize]);
        let days = if roll(3) == 0 {
            roll(5)
        } else {
            2 - place / 31
        };
        let price = if product == dozen { 1_100 } else { 100 };
        let sale = json!({ "lines": [{ "product_id": product, "qty": place + 1 }],
                           "paid_cents": price * (place + 1) });
        let sale = t.ok("POST", "/sales", &staff[who], sale).await["id"].clone();
        for (table, field) in [("sales", "id"), ("stock_moves", "kind = 'sale' AND ref_id")] {
            t.sql(&format!(
                "UPDATE {table} SET business_date = business_date - {days} WHERE {field} = {sale}"
            ));
        }
        sold.push((who, product, days, place + 1));
    }
    for history in 1..=5 {
        t.sql(&format!("UPDATE shops SET history_days = {history}"));
        for product in [pen, dozen, cup] {
            for (who, token) in staff.iter().enumerate() {
                let path = format!("/products/{product}/recent-sales");
                let rows = t.ok("GET", &path, token, Value::Null).await;
                let rows = rows.as_array().unwrap().iter();
                let told: Vec<_> = rows.map(|row| row["qty"].as_i64().unwrap()).collect();
                let wanted: Vec<_> = (sold.iter().rev())
                    .filter(|sale| (sale.0, sale.1) == (who, product) && sale.2 < history)
                    .map(|sale| sale.3)
                    .take(30)
                    .collect();
                assert_eq!(
                    told, wanted,
                    "{history} days, person {who}, product {product}"
                );
            }
        }
    }
}

/// `kind`, `qty` and `balance` of every line, the newest first.
fn balances(moves: &Value) -> Vec<(String, i64, i64)> {
    (moves["moves"].as_array().unwrap().iter())
        .map(|row| {
            let kind = row["kind"].as_str().unwrap().to_owned();
            let number = |name: &str| row[name].as_i64().unwrap();
            (kind, number("qty"), number("balance"))
        })
        .collect()
}

#[tokio::test]
async fn the_owner_sees_what_moved_the_stock_and_what_was_left_each_time() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let supplier = t.party("suppliers", "1").await;
    let here = t.staff("a", &[t.retail], false).await;
    let there = t.staff("b", &[t.wholesale], false).await;
    t.opening(t.retail, pen, 50, 40).await;
    let line = |qty: i64| json!([{ "product_id": pen, "qty": qty }]);
    let sale = json!({ "lines": line(5), "paid_cents": 500 });
    let sale = t.ok("POST", "/sales", &here, sale).await;
    let sold = format!("/sales/{}", sale["id"]);
    let sold = t.ok("GET", &sold, &here, Value::Null).await;
    let back = json!({ "sale_id": sale["id"],
        "lines": [{ "sale_line_id": sold["lines"][0]["id"], "qty": 2 }] });
    t.ok("POST", "/returns", &here, back).await;
    let bought = json!({ "supplier_id": supplier, "freight_cents": 0,
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 40 }] });
    let bought = t.ok("POST", "/purchases", &here, bought).await;
    let undo = format!("/purchases/{}/void", bought["id"]);
    t.ok("POST", &undo, &t.owner, json!({ "reason": "Wrong" }))
        .await;
    t.moved(&here, &there, t.wholesale, pen, 7).await;

    let path = format!("/products/{pen}/moves");
    let at = |shop: i64| format!("{path}?shop_id={shop}");
    let moves = t.ok("GET", &at(t.retail), &t.owner, Value::Null).await;
    let line = |kind: &str, qty: i64, balance: i64| (kind.to_owned(), qty, balance);
    assert_eq!(
        balances(&moves),
        [
            line("transfer", -7, 40),
            line("void", -10, 47),
            line("purchase", 10, 57),
            line("return", 2, 47),
            line("sale", -5, 45),
            line("opening", 50, 50),
        ]
    );
    let rows = &moves["moves"];
    assert_eq!(rows[4]["number"], sale["number"]);
    assert_eq!(rows[4]["ref_id"], sale["id"]);
    assert_eq!(rows[4]["username"], "a");
    assert_eq!(rows[4]["date"], sold["date"]);
    assert_eq!(rows[1]["number"], bought["number"]);
    assert_eq!(rows[5]["number"], Value::Null);
    assert_eq!(moves["more"], false);
    let theirs = t.ok("GET", &at(t.wholesale), &t.owner, Value::Null).await;
    assert_eq!(balances(&theirs), [line("transfer", 7, 7)]);
    assert_ne!(rows[0]["other_shop"], Value::Null);
    assert_ne!(rows[0]["other_shop"], theirs["moves"][0]["other_shop"]);

    // The owner names a shop, or is in one. Nobody else sees any of it.
    t.refused("GET", &path, &t.owner, Value::Null, "choose_a_shop")
        .await;
    t.refused("GET", &path, &here, Value::Null, "forbidden")
        .await;
    let unknown = format!("/products/999/moves?shop_id={}", t.retail);
    t.refused("GET", &unknown, &t.owner, Value::Null, "not_found")
        .await;
}

#[tokio::test]
async fn the_balance_goes_on_over_pages_and_counts_a_packing_code_in_pieces() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let dozen = t.product("DOZEN", json!({})).await;
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    let staff = t.staff("a", &[t.retail], false).await;
    t.opening(t.retail, pen, 200, 40).await;
    let sale = |product: i64, paid: i64| json!({ "lines": [{ "product_id": product, "qty": 1 }], "paid_cents": paid });
    t.ok("POST", "/sales", &staff, sale(dozen, 1_200)).await;
    for _ in 0..58 {
        t.ok("POST", "/sales", &staff, sale(pen, 100)).await;
    }

    let mut balance = 130;
    let mut seen = Vec::new();
    let mut before = String::new();
    loop {
        let path = format!("/products/{dozen}/moves?shop_id={}{before}", t.retail);
        let page = t.ok("GET", &path, &t.owner, Value::Null).await;
        assert_eq!(
            (&page["product_id"], &page["unit"]),
            (&json!(pen), &json!("pcs"))
        );
        for (_, qty, left) in balances(&page) {
            assert_eq!(left, balance);
            balance -= qty;
            seen.push(qty);
        }
        if page["more"] == false {
            break;
        }
        assert_eq!(page["moves"].as_array().unwrap().len(), 50);
        before = format!("&before_id={}", page["moves"][49]["id"]);
    }
    assert_eq!(balance, 0, "before the first line there was nothing");
    assert_eq!(seen.len(), 60);
    assert_eq!(seen[58..], [-12, 200]);
}

#[tokio::test]
async fn the_stock_ledger_goes_from_the_opening_to_the_closing_balance_and_says_why() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let dozen = t.product("DOZEN", json!({ "1": 1_100 })).await;
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    let supplier = t.party("suppliers", "1").await;
    let here = t.staff("a", &[t.retail], false).await;
    let there = t.staff("b", &[t.wholesale], false).await;
    t.opening(t.retail, pen, 50, 40).await;
    t.sql("UPDATE stock_moves SET business_date = business_date - 2");

    let line = |product: i64, qty: i64| json!([{ "product_id": product, "qty": qty }]);
    let sale = json!({ "lines": line(dozen, 1), "paid_cents": 1_100, "remark": "Gift" });
    let sale = t.ok("POST", "/sales", &here, sale).await;
    let sold = format!("/sales/{}", sale["id"]);
    let sold = t.ok("GET", &sold, &here, Value::Null).await;
    t.sql("UPDATE stock_moves SET business_date = business_date - 1 WHERE kind = 'sale'");
    let back = json!({ "sale_id": sale["id"],
        "lines": [{ "sale_line_id": sold["lines"][0]["id"], "qty": 1 }] });
    t.ok("POST", "/returns", &here, back).await;
    let bought = json!({ "supplier_id": supplier, "freight_cents": 60,
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 40 },
                  { "product_id": dozen, "qty": 2, "unit_price_cents": 480 }] });
    let bought = t.ok("POST", "/purchases", &here, bought).await;
    t.moved(&here, &there, t.wholesale, pen, 7).await;
    let lost = json!({ "shop_id": t.retail, "product_id": dozen, "reason": "count",
        "qty_change": -1, "seen_qty": 77, "note": "Shelf had less" });
    t.ok("POST", "/stock-adjustments", &t.owner, lost).await;
    let undo = format!("/purchases/{}/void", bought["id"]);
    t.ok("POST", &undo, &t.owner, json!({ "reason": "Wrong" }))
        .await;

    let ledger = async |product: i64, query: String| {
        let path = format!("/products/{product}/ledger?{query}");
        t.ok("GET", &path, &t.owner, Value::Null).await
    };
    let day = |ago: i64| {
        let sql = format!(
            "SELECT (business_date + 2 - {ago})::TEXT FROM stock_moves WHERE kind = 'opening'"
        );
        t.db.query::<String>(&sql, |row| row.get(0)).remove(0)
    };
    let line = |kind: &str, qty: i64, balance: i64| (kind.to_owned(), qty, balance);
    let shop = format!("shop_id={}", t.retail);

    // From before anything was there. A packing code answers for its piece.
    let all = ledger(dozen, format!("{shop}&from=2000-01-01")).await;
    assert_eq!((&all["code"], &all["unit"]), (&json!("PEN"), &json!("pcs")));
    assert_eq!(
        (&all["opening_qty"], &all["closing_qty"]),
        (&json!(0), &json!(31))
    );
    let rows = [
        line("void", -34, 31),
        line("count", -12, 65),
        line("transfer", -7, 77),
        line("purchase", 34, 84),
        line("return", 12, 50),
        line("sale", -12, 38),
        line("opening", 50, 50),
    ];
    assert_eq!(balances(&all), rows);
    assert_eq!(all["totals"]["sale"], json!({ "in_qty": 0, "out_qty": 12 }));
    assert_eq!(
        all["totals"]["purchase"],
        json!({ "in_qty": 34, "out_qty": 0 })
    );
    assert_eq!(all["sold_cents"], 1_100);
    let moves = &all["moves"];
    assert_eq!(moves[0]["note"], "Wrong");
    assert_eq!(moves[1]["note"], "Shelf had less");
    assert_eq!(moves[1]["goods"][0]["code"], "DOZEN");
    assert_eq!(
        (&moves[1]["number"], &moves[1]["username"]),
        (&Value::Null, &json!("owner"))
    );
    assert_ne!(moves[2]["other_shop"], Value::Null);
    assert_eq!(moves[3]["party"], "Someone");
    assert_eq!(moves[3]["cost_cents"], 1_420);
    assert_eq!(
        moves[3]["goods"],
        json!([
            { "code": "PEN", "qty": 10, "unit": "pcs", "unit_price_cents": 40,
              "amount_cents": 400, "foc": false },
            { "code": "DOZEN", "qty": 2, "unit": "pcs", "unit_price_cents": 480,
              "amount_cents": 960, "foc": false },
        ])
    );
    assert_eq!(moves[5]["number"], sale["number"]);
    assert_eq!(moves[5]["note"], "Gift");
    assert_eq!(moves[5]["created_at"], sold["created_at"]);
    assert_eq!(moves[5]["goods"][0]["unit_price_cents"], 1_100);

    // Only some days: the balances are the same as in the whole ledger.
    let yesterday = ledger(pen, format!("{shop}&from={0}&to={0}", day(1))).await;
    assert_eq!(balances(&yesterday), rows[5..6]);
    assert_eq!(
        (&yesterday["opening_qty"], &yesterday["closing_qty"]),
        (&json!(50), &json!(38))
    );
    let today = ledger(pen, format!("{shop}&from={}", day(0))).await;
    assert_eq!(balances(&today), rows[..5]);
    assert_eq!(today["opening_qty"], 38);
    assert_eq!(today["sold_cents"], 0);
    let before = ledger(pen, format!("{shop}&from=2000-01-01&to={}", day(3))).await;
    assert_eq!(before["moves"], json!([]));
    assert_eq!(before["totals"], json!({}));
    assert_eq!(
        (&before["opening_qty"], &before["closing_qty"]),
        (&json!(0), &json!(0))
    );

    // Every shop together: what one sends and another receives leaves the sum as it was.
    let every = ledger(pen, "from=2000-01-01".to_owned()).await;
    assert_eq!(every["closing_qty"], 38);
    assert_eq!(
        every["totals"]["transfer"],
        json!({ "in_qty": 7, "out_qty": 7 })
    );
    assert_eq!(every["moves"][2]["shop_id"], t.wholesale);
    assert_eq!(every["moves"][2]["balance"], 84);

    let path = format!("/products/{pen}/ledger");
    t.refused("GET", &path, &here, Value::Null, "forbidden")
        .await;
    let turned = format!("{path}?from={}&to={}", day(0), day(1));
    t.refused("GET", &turned, &t.owner, Value::Null, "invalid_date")
        .await;
    t.refused(
        "GET",
        "/products/999/ledger",
        &t.owner,
        Value::Null,
        "not_found",
    )
    .await;
}

#[tokio::test]
async fn many_products_show_what_came_and_went() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let dozen = t.product("DOZEN", json!({ "1": 1_100 })).await;
    let cup = t.product("CUP", json!({ "1": 500 })).await;
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    let supplier = t.party("suppliers", "1").await;
    let here = t.staff("a", &[t.retail], false).await;
    let there = t.staff("b", &[t.wholesale], false).await;
    t.opening(t.retail, pen, 50, 40).await;
    t.sql("UPDATE stock_moves SET business_date = business_date - 1");
    let day = |ago: i64| {
        let sql = format!(
            "SELECT (business_date + 1 - {ago})::TEXT FROM stock_moves WHERE kind = 'opening'"
        );
        t.db.query::<String>(&sql, |row| row.get(0)).remove(0)
    };
    let (today, yesterday) = (day(0), day(1));

    let buy = async |qty: i64| {
        let body = json!({ "supplier_id": supplier,
            "lines": [{ "product_id": pen, "qty": qty, "unit_price_cents": 40 }] });
        t.ok("POST", "/purchases", &here, body).await["id"].clone()
    };
    buy(30).await;
    let wrong = buy(34).await;
    t.moved(&here, &there, t.wholesale, pen, 7).await;
    let line = json!([{ "product_id": dozen, "qty": 1 }]);
    let sale = json!({ "lines": line, "paid_cents": 1_100 });
    t.ok("POST", "/sales", &here, sale).await;
    let undo = format!("/purchases/{wrong}/void");
    t.ok("POST", &undo, &t.owner, json!({ "reason": "Wrong" }))
        .await;

    let many = async |who: &str, query: String| {
        let path = format!("/stock-ledger?{query}");
        t.ok("GET", &path, who, Value::Null).await
    };
    let row = |line: &Value| {
        [
            "id",
            "product_id",
            "opening_qty",
            "in_qty",
            "out_qty",
            "closing_qty",
        ]
        .map(|name| line[name].as_i64().unwrap())
    };
    let rows = |answer: &Value| -> Vec<_> {
        answer["products"]
            .as_array()
            .unwrap()
            .iter()
            .map(row)
            .collect()
    };
    // The purchase that was undone neither came nor went. A packing code has the numbers of its
    // piece, and what does not exist or comes again is left out.
    let all = format!("ids={dozen},999,{cup},{pen},{cup}&from={today}");
    let shop = many(&t.owner, format!("{all}&shop_id={}", t.retail)).await;
    assert_eq!(
        rows(&shop),
        [
            [dozen, pen, 50, 30, 19, 61],
            [cup, cup, 0, 0, 0, 0],
            [pen, pen, 50, 30, 19, 61]
        ]
    );
    let line = &shop["products"][0];
    assert_eq!(line["unit"], "pcs");
    assert_eq!(
        line["totals"]["void"],
        json!({ "in_qty": 0, "out_qty": 34 })
    );
    assert!(line.get("behind").is_none());
    assert_eq!((&shop["from"], &shop["to"]), (&json!(today), &json!(today)));
    // All shops together: a transfer came and went.
    let every = many(&t.owner, all).await;
    assert_eq!(rows(&every)[2], [pen, pen, 50, 37, 19, 68]);
    let first = format!("ids={pen}&from={yesterday}&to={yesterday}");
    assert_eq!(
        rows(&many(&t.owner, first).await),
        [[pen, pen, 0, 50, 0, 50]]
    );

    // Undone on a later day, it left on that day.
    let old = buy(5).await;
    t.sql(
        "UPDATE stock_moves SET business_date = business_date - 1
           WHERE id = (SELECT MAX(id) FROM stock_moves)",
    );
    let undo = format!("/purchases/{old}/void");
    t.ok("POST", &undo, &t.owner, json!({ "reason": "Wrong" }))
        .await;
    let shop = format!("&shop_id={}", t.retail);
    let now = many(&t.owner, format!("ids={pen}&from={today}{shop}")).await;
    assert_eq!(rows(&now), [[pen, pen, 55, 30, 24, 61]]);

    // The same with goods that went back to the supplier: 3 and 4 today, of which the 4 came
    // again, and 2 yesterday that came again today.
    let send = async |qty: i64| {
        let body = json!({ "supplier_id": supplier,
            "lines": [{ "product_id": cup, "qty": qty, "unit_price_cents": 40 }] });
        t.ok("POST", "/purchase-returns", &here, body).await["id"].clone()
    };
    t.opening(t.retail, cup, 20, 40).await;
    let old = send(2).await;
    t.sql(
        "UPDATE stock_moves SET business_date = business_date - 1
           WHERE id >= (SELECT MAX(id) - 1 FROM stock_moves)",
    );
    send(3).await;
    for sent in [send(4).await, old] {
        let undo = format!("/purchase-returns/{sent}/void");
        t.ok("POST", &undo, &t.owner, json!({ "reason": "Wrong" }))
            .await;
    }
    let now = many(&t.owner, format!("ids={cup}&from={today}{shop}")).await;
    assert_eq!(rows(&now), [[cup, cup, 18, 2, 3, 17]]);

    // Staff who may see it get their own shop.
    let path = format!("/stock-ledger?ids={pen}");
    t.refused("GET", &path, &there, Value::Null, "forbidden")
        .await;
    t.trust("b", t.wholesale, &["see_ledger"]).await;
    let seen = many(&there, format!("ids={pen}&from={today}")).await;
    assert_eq!(seen["shop_id"], t.wholesale);
    assert_eq!(rows(&seen), [[pen, pen, 0, 7, 0, 7]]);
    let far = format!("{path}{shop}");
    t.refused("GET", &far, &there, Value::Null, "forbidden")
        .await;

    let hundred = vec![pen.to_string(); 101].join(",");
    for ids in ["", "1,x", &hundred] {
        let path = format!("/stock-ledger?ids={ids}");
        t.refused("GET", &path, &t.owner, Value::Null, "invalid_ids")
            .await;
    }
    let turned = format!("{path}&from={today}&to={yesterday}");
    t.refused("GET", &turned, &t.owner, Value::Null, "invalid_date")
        .await;
}

#[tokio::test]
async fn the_owner_chooses_who_sees_the_stock_ledger_of_their_shop() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let supplier = t.party("suppliers", "1").await;
    let here = t.staff("a", &[t.retail], false).await;
    let there = t.staff("b", &[t.wholesale], false).await;
    t.opening(t.retail, pen, 50, 40).await;
    t.opening(t.wholesale, pen, 9, 40).await;
    let bought = json!({ "supplier_id": supplier, "remark": "Cheap at 35",
        "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 35 }] });
    t.ok("POST", "/purchases", &here, bought).await;
    let line = json!([{ "product_id": pen, "qty": 2 }]);
    let sale = json!({ "lines": line, "paid_cents": 200, "remark": "Gift" });
    t.ok("POST", "/sales", &here, sale).await;
    let lost = json!({ "shop_id": t.retail, "product_id": pen, "reason": "count",
        "qty_change": -1, "seen_qty": 58, "note": "Shelf had less" });
    t.ok("POST", "/stock-adjustments", &t.owner, lost).await;

    let path = format!("/products/{pen}/ledger");
    let refused = t
        .refused("GET", &path, &here, Value::Null, "forbidden")
        .await;
    assert_eq!(refused["right"], "can_see_ledger");

    t.trust("a", t.retail, &["see_ledger"]).await;
    let seen = t.ok("GET", &path, &here, Value::Null).await;
    assert_eq!(seen["shop_id"], t.retail);
    assert_eq!(seen["closing_qty"], 57);
    let kinds = balances(&seen);
    let kinds: Vec<_> = kinds.iter().map(|(kind, qty, _)| (&**kind, *qty)).collect();
    let all = [
        ("count", -1),
        ("sale", -2),
        ("purchase", 10),
        ("opening", 50),
    ];
    assert_eq!(kinds, all);
    // What the shop paid stays hidden, what it sold for and why it was corrected do not.
    let moves = &seen["moves"];
    assert_eq!(moves[0]["note"], "Shelf had less");
    assert_eq!(moves[1]["note"], "Gift");
    assert_eq!(moves[1]["goods"][0]["unit_price_cents"], 100);
    for field in ["party", "note"] {
        assert_eq!(moves[2][field], Value::Null);
    }
    for line in moves.as_array().unwrap() {
        assert_eq!(line["cost_cents"], Value::Null);
    }
    for line in [2, 3] {
        let goods = &moves[line]["goods"][0];
        assert_eq!(goods["unit_price_cents"], Value::Null);
        assert_eq!(goods["amount_cents"], Value::Null);
    }
    assert_eq!(moves[2]["goods"][0]["qty"], 10);
    let far = format!("{path}?shop_id={}", t.wholesale);
    t.refused("GET", &far, &here, Value::Null, "forbidden")
        .await;
    t.refused("GET", &path, &there, Value::Null, "forbidden")
        .await;

    t.trust("a", t.retail, &["see_ledger", "see_costs"]).await;
    let seen = t.ok("GET", &path, &here, Value::Null).await;
    assert_eq!(seen["moves"][2]["goods"][0]["unit_price_cents"], 35);
    assert_eq!(seen["moves"][2]["party"], "Someone");

    // An app that does not know this right yet leaves it as it is. All others must be named.
    let id = t.number("SELECT id FROM users WHERE username = 'a'");
    let person = async || {
        let staff = t.ok("GET", "/staff", &t.owner, Value::Null).await;
        let mut staff = staff.as_array().unwrap().clone();
        staff.retain(|person| person["id"] == id);
        staff.remove(0)
    };
    for given in [true, false] {
        let mut body = person().await;
        let fields = body.as_object_mut().unwrap();
        fields.remove("username");
        fields.remove("id");
        fields.insert("user_id".into(), json!(id));
        fields.insert("can_see_ledger".into(), json!(given));
        t.ok("PUT", "/staff", &t.owner, body.clone()).await;
        let fields = body.as_object_mut().unwrap();
        fields.remove("can_see_ledger");
        fields.insert("version".into(), person().await["version"].clone());
        fields.insert("can_sell".into(), json!(!given));
        t.ok("PUT", "/staff", &t.owner, body).await;
        let person = person().await;
        assert_eq!(person["can_see_ledger"], given);
        assert_eq!(person["can_sell"], !given);
    }
}

#[tokio::test]
async fn each_shop_has_its_own_heading_on_its_vouchers() {
    let t = Shops::open().await;
    let staff = t.staff("a", &[t.retail], false).await;
    let (own, other) = (
        format!("/shops/{}/slip", t.retail),
        format!("/shops/{}/slip", t.wholesale),
    );
    let shop = async |id: i64| {
        let shops = t.ok("GET", "/shops", &staff, Value::Null).await;
        let mut shops = shops.as_array().unwrap().clone();
        shops.retain(|shop| shop["id"] == id);
        shops.remove(0)
    };
    let empty = json!({ "name": "", "address": "", "phones": "", "footer": "" });
    let (before, far) = (shop(t.retail).await, shop(t.wholesale).await);
    assert_eq!(before["slip"], empty);

    let slip = json!({ "name": "Shop A", "address": "1 Example Road\nExample Town",
        "phones": "09 000 000 000, 09 000 000 001", "footer": "ကျေးဇူးတင်ပါသည်" });
    let at = |slip: &Value, version: &Value| {
        let mut body = slip.clone();
        body["version"] = version.clone();
        body
    };
    // Whoever changes a phone number can lead customers elsewhere, so the owner decides who may.
    let body = at(&slip, &before["version"]);
    let refused = t
        .refused("PUT", &own, &staff, body.clone(), "forbidden")
        .await;
    assert_eq!(refused["right"], "can_change_slip");
    t.trust("a", t.retail, &["change_slip"]).await;
    t.ok("PUT", &own, &staff, body.clone()).await;
    t.refused(
        "PUT",
        &other,
        &staff,
        at(&slip, &far["version"]),
        "forbidden",
    )
    .await;
    let saved = shop(t.retail).await;
    assert_eq!(saved["slip"], slip);
    assert_eq!(shop(t.wholesale).await, far);

    // The same again is no change, and an older one does not undo it.
    t.ok("PUT", &own, &staff, body).await;
    assert_eq!(shop(t.retail).await["version"], saved["version"]);
    t.refused(
        "PUT",
        &own,
        &t.owner,
        at(&empty, &before["version"]),
        "changed_since",
    )
    .await;

    // The owner finds the old and the new number in the history.
    let told = t
        .ok("GET", "/activity?kind=shop_change", &t.owner, Value::Null)
        .await;
    let lines = told.as_array().unwrap();
    assert_eq!(lines.len(), 1, "{told}");
    assert_eq!(lines[0]["username"], "a");
    assert!(
        lines[0]["detail"]["changes"]
            .to_string()
            .contains("09 000 000 001"),
        "{told}"
    );

    // Changing the shop leaves it alone, unless it says something about it.
    let mut whole = t.ok("GET", "/shops", &t.owner, Value::Null).await;
    let whole = whole.as_array_mut().unwrap();
    let mut whole = whole.remove(whole.iter().position(|it| it["id"] == t.retail).unwrap());
    let path = format!("/shops/{}", t.retail);
    whole.as_object_mut().unwrap().remove("id");
    let kept = whole.as_object_mut().unwrap().remove("slip").unwrap();
    whole["name"] = json!("Another name");
    t.ok("PUT", &path, &t.owner, whole.clone()).await;
    let now = shop(t.retail).await;
    assert_eq!(now["slip"], kept);
    whole["slip"] = empty.clone();
    whole["version"] = now["version"].clone();
    t.ok("PUT", &path, &t.owner, whole).await;
    let now = shop(t.retail).await;
    assert_eq!(now["slip"], empty);

    // What a printer could take for a command, and what no paper has room for.
    for (field, text, code) in [
        ("name", "Shop\u{1b}A".to_owned(), "invalid_text"),
        ("name", "Shop\nA".to_owned(), "invalid_text"),
        ("address", "Here\tthere".to_owned(), "invalid_text"),
        ("address", "x".repeat(301), "text_too_long"),
        ("phones", "0".repeat(201), "text_too_long"),
    ] {
        let mut body = at(&empty, &now["version"]);
        body[field] = json!(text);
        t.refused("PUT", &own, &t.owner, body, code).await;
    }
    let nowhere = at(&slip, &json!(1));
    t.refused("PUT", "/shops/999/slip", &t.owner, nowhere, "not_found")
        .await;
}

#[tokio::test]
async fn the_stock_ledger_does_not_tell_staff_who_settled_a_difference_or_why() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.wholesale, pen, 9, 40).await;
    let sender = t.staff("b", &[t.wholesale], false).await;
    let receiver = t.staff("a", &[t.retail], false).await;
    t.trust("b", t.wholesale, &["transfer", "see_ledger"]).await;
    t.trust(
        "a",
        t.retail,
        &[
            "transfer",
            "see_ledger",
            "check_broken",
            "sell",
            "take_returns",
        ],
    )
    .await;
    let line = |qty: i64| json!([{ "product_id": pen, "qty": qty }]);
    let send = json!({ "to_shop_id": t.retail, "lines": line(9) });
    let sent = t.ok("POST", "/transfers", &sender, send).await["id"].clone();
    let count = format!("/transfers/{sent}/count");
    t.ok("POST", &count, &receiver, json!({ "lines": line(5) }))
        .await;
    let settle = format!("/transfers/{sent}/settle");
    let path = format!("/products/{pen}/ledger");
    let settled = [
        ("lost_by_sender", t.wholesale, &sender, 2),
        ("lost_by_receiver", t.retail, &receiver, 1),
        ("found", t.retail, &receiver, 1),
    ];
    for (outcome, shop, staff, qty) in settled {
        if outcome == "found" {
            t.ok("POST", &count, &receiver, json!({ "lines": line(7) }))
                .await;
        }
        let decided = json!({ "product_id": pen, "qty": qty, "outcome": outcome });
        let body = json!({ "reason": "I think B took them", "lines": [decided] });
        t.ok("POST", &settle, &t.owner, body).await;
        // They see what was decided, as on the transfer itself, and the owner sees everything.
        let whole = format!("{path}?shop_id={shop}");
        let told = t.ok("GET", &whole, &t.owner, Value::Null).await;
        let seen = t.ok("GET", &path, staff, Value::Null).await;
        let of = |ledger: &Value| {
            let mut moves = ledger["moves"].as_array().unwrap().iter();
            moves.find(|line| line["cause"] == outcome).unwrap().clone()
        };
        let (told, seen) = (of(&told), of(&seen));
        assert_eq!(told["note"], "I think B took them");
        assert_eq!(told["username"], "owner");
        assert_eq!(seen["note"], Value::Null, "{outcome}");
        assert_eq!(seen["username"], Value::Null, "{outcome}");
        assert_eq!(
            (&seen["qty"], &seen["number"]),
            (&told["qty"], &told["number"])
        );
    }

    // Who decided about broken goods is for the owner too.
    let sale = json!({ "lines": line(2), "paid_cents": 200 });
    let sold = t.ok("POST", "/sales", &receiver, sale).await["id"].clone();
    let back = json!({ "sale_id": sold,
        "lines": [{ "sale_line_id": 1, "qty": 1, "broken": true }] });
    t.ok("POST", "/returns", &receiver, back).await;
    let waiting = t.ok("GET", "/broken", &t.owner, Value::Null).await[0]["id"].clone();
    let good = json!({ "qty": 1, "outcome": "good", "note": "Not even opened" });
    t.ok("POST", &format!("/broken/{waiting}/check"), &receiver, good)
        .await;
    let seen = t.ok("GET", &path, &receiver, Value::Null).await;
    assert_eq!(seen["moves"][0]["cause"], "not_broken");
    assert_eq!(seen["moves"][0]["username"], Value::Null);
    assert_eq!(seen["moves"][0]["note"], Value::Null);
}

#[tokio::test]
async fn the_stock_ledger_goes_on_over_pages_and_puts_a_late_sale_where_it_was_made() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let staff = t.staff("a", &[t.retail], false).await;
    t.opening(t.retail, pen, 500, 40).await;
    for _ in 0..204 {
        let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
        t.ok("POST", "/sales", &staff, sale).await;
    }
    // The newest arrived last, but was sold right after the opening stock was written down.
    t.sql(
        "UPDATE stock_moves SET created_at = 1_000 WHERE kind = 'opening';
           UPDATE stock_moves SET created_at = 1_001
           WHERE id = (SELECT MAX(id) FROM stock_moves)",
    );
    let path = format!("/products/{pen}/ledger");
    let first = t.ok("GET", &path, &t.owner, Value::Null).await;
    assert_eq!(first["more"], true);
    let rows = first["moves"].as_array().unwrap();
    assert_eq!((rows.len(), &rows[0]["balance"]), (200, &json!(296)));
    let next = format!("{path}?before_id={}", rows[199]["id"]);
    let next = t.ok("GET", &next, &t.owner, Value::Null).await;
    assert_eq!(next["more"], false);
    let line = |kind: &str, qty: i64, balance: i64| (kind.to_owned(), qty, balance);
    assert_eq!(
        balances(&next),
        [
            line("sale", -1, 496),
            line("sale", -1, 497),
            line("sale", -1, 498),
            line("sale", -1, 499),
            line("opening", 500, 500),
        ]
    );
    let newest = t.number("SELECT MAX(id) FROM stock_moves");
    assert_eq!(next["moves"][3]["id"], newest);
}

#[tokio::test]
async fn only_the_owner_sees_the_latest_sales_and_purchases_of_every_shop() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "2": 100 })).await;
    let supplier = t.party("suppliers", "1").await;
    let here = t.staff("a", &[t.retail], false).await;
    let there = t.staff("b", &[t.wholesale], false).await;
    let everything = ["see_all_vouchers", "see_costs", "see_profit", "purchase"];
    for staff in [&here, &there] {
        let bought = json!({ "supplier_id": supplier, "freight_cents": 100,
            "lines": [{ "product_id": pen, "qty": 10, "unit_price_cents": 40 }] });
        t.ok("POST", "/purchases", staff, bought).await;
        let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
        t.ok("POST", "/sales", staff, sale).await;
    }
    t.trust("a", t.retail, &everything).await;
    for kind in ["recent-sales", "recent-purchases"] {
        let path = format!("/products/{pen}/{kind}");
        let all = format!("{path}?all_shops=true");
        let own = t.ok("GET", &path, &here, Value::Null).await;
        assert_eq!(own.as_array().unwrap().len(), 1);
        assert_eq!(own[0].get("shop"), None, "as it was before");
        let rows = t.ok("GET", &all, &t.owner, Value::Null).await;
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_ne!(rows[0]["shop"], rows[1]["shop"]);
        assert_eq!(rows[1]["number"], own[0]["number"]);
        t.refused("GET", &all, &here, Value::Null, "forbidden")
            .await;
        // Without a shop the owner still has to say which.
        t.refused("GET", &path, &t.owner, Value::Null, "choose_a_shop")
            .await;
    }

    let cost = format!("/products/{pen}/cost");
    let shown = t.ok("GET", &cost, &here, Value::Null).await;
    assert_eq!(
        shown["cost"],
        json!({ "purchase_cents": 40, "transport_cents": 10, "total_cents": 50, "date": shown["cost"]["date"] })
    );
    t.refused("GET", &cost, &there, Value::Null, "forbidden")
        .await;
    let list = t.ok("GET", "/price-list", &t.owner, Value::Null).await;
    assert_eq!(list["products"][0]["cost"], shown["cost"]);
    let new = t.product("NEW", json!({})).await;
    let nothing = format!("/products/{new}/cost");
    assert_eq!(
        t.ok("GET", &nothing, &here, Value::Null).await,
        json!({ "cost": null })
    );
}

#[tokio::test]
async fn the_next_number_is_the_one_that_the_next_voucher_gets() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let next = async |token: &str, path: &str| t.ok("GET", path, token, Value::Null).await;
    let all = format!("/next-numbers?shop_id={}", t.retail);
    assert_eq!(next(&t.owner, &all).await.as_object().unwrap().len(), 10);
    let mine = next(&staff, "/next-numbers").await;
    assert_eq!(mine.get("SP"), None);
    assert_eq!(mine["S"], "A-S-000001");
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
    for _ in 0..2 {
        let expected = next(&staff, "/next-numbers").await["S"].clone();
        let sold = t.ok("POST", "/sales", &staff, sale.clone()).await;
        assert_eq!(sold["number"], expected);
    }
    t.sql("UPDATE counters SET last = 999999 WHERE kind = 'S'");
    let expected = next(&staff, "/next-numbers").await["S"].clone();
    assert_eq!(expected, "A-S-1000000");
    let sold = t.ok("POST", "/sales", &staff, sale).await;
    assert_eq!(sold["number"], expected);

    let other = format!("/next-numbers?shop_id={}", t.wholesale);
    t.refused("GET", &other, &staff, Value::Null, "forbidden")
        .await;
    assert_eq!(next(&t.owner, &other).await["S"], "B-S-000001");
    let nowhere = "/next-numbers";
    t.refused("GET", nowhere, &t.owner, Value::Null, "choose_a_shop")
        .await;
}

#[tokio::test]
async fn an_owner_without_a_shop_sees_the_lists_of_all_shops() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "2": 100 })).await;
    let supplier = t.party("suppliers", "09222222").await;
    let shops = [t.retail, t.wholesale];
    let mut tills = Vec::new();
    for shop in shops {
        t.opening(shop, pen, 500, 7).await;
        tills.push(t.login("owner", "owner-password", Some(shop)).await);
    }
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
    let buy = json!({ "supplier_id": supplier, "freight_cents": 0,
        "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": 50 }] });
    let tea = json!({ "category": "Tea", "amount_cents": 1 });
    for round in 0..60 {
        for till in &tills {
            t.ok("POST", "/sales", till, sale.clone()).await;
            if round == 0 {
                let bought = t.ok("POST", "/purchases", till, buy.clone()).await;
                let back = json!({ "supplier_id": supplier, "purchase_id": bought["id"],
                    "lines": [{ "purchase_line_id": purchase_line(&t, &bought).await, "qty": 1 }] });
                t.ok("POST", "/purchase-returns", till, back).await;
                t.ok("POST", "/expenses", till, tea.clone()).await;
            }
        }
    }
    let send = json!({ "other_shop_id": t.wholesale, "amount_cents": 5, "direction": "out" });
    t.ok("POST", "/cash-moves", &tills[0], send).await;

    // A sale of yesterday with the highest number still comes last.
    t.sql(
        "UPDATE sales SET business_date = business_date - 1
         WHERE id IN (SELECT MAX(id) FROM sales GROUP BY shop_id)",
    );
    let place = |row: &Value| (row["date"].to_string(), row["id"].as_i64().unwrap());
    let mut seen = Vec::new();
    let mut path = "/sales?from=2000-01-01".to_owned();
    for size in [100, 20, 0] {
        let page = t.ok("GET", &path, &t.owner, Value::Null).await;
        let page = page.as_array().unwrap().clone();
        assert_eq!(page.len(), size);
        if let Some(last) = page.last() {
            path = format!("/sales?from=2000-01-01&before_id={}", last["id"]);
        }
        seen.extend(page);
    }
    assert!(seen.windows(2).all(|two| place(&two[0]) > place(&two[1])));
    for shop in shops {
        let own = format!("/sales?from=2000-01-01&shop_id={shop}");
        let own = t.ok("GET", &own, &t.owner, Value::Null).await;
        let of_shop: Vec<_> = seen.iter().filter(|row| row["shop_id"] == shop).collect();
        assert_eq!(json!(of_shop), own);
    }

    for list in [
        "purchases",
        "purchase-returns",
        "supplier-payments",
        "expenses",
    ] {
        let rows = t
            .ok("GET", &format!("/{list}"), &t.owner, Value::Null)
            .await;
        let names: Vec<_> = (rows.as_array().unwrap().iter())
            .map(|row| (row["shop_id"].as_i64().unwrap(), row["shop"].clone()))
            .collect();
        let expected = [(t.wholesale, json!("Shop B")), (t.retail, json!("Shop A"))];
        assert_eq!(names, expected, "{list}");
        let one = t
            .ok("GET", &format!("/{list}"), &tills[0], Value::Null)
            .await;
        assert_eq!(one.as_array().unwrap().len(), 1, "{list}");
    }
    let receipts = t.ok("GET", "/receipts", &t.owner, Value::Null).await;
    assert_eq!(receipts.as_array().unwrap().len(), 100);
    // Money that went from one shop to the other is one move.
    let moves = t.ok("GET", "/cash-moves", &t.owner, Value::Null).await;
    assert_eq!(moves.as_array().unwrap().len(), 1);
}

/// The first line of a purchase that was just made.
async fn purchase_line(t: &Shops, bought: &Value) -> Value {
    let path = format!("/purchases/{}", bought["id"]);
    t.ok("GET", &path, &t.owner, Value::Null).await["lines"][0]["id"].clone()
}

#[tokio::test]
async fn a_sale_says_who_served_the_customer() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100 })).await;
    t.opening(t.retail, pen, 9, 10).await;
    let mut people = Vec::new();
    for (name, shop) in [("Zaw", t.retail), ("Aye", t.wholesale), ("Gone", t.retail)] {
        let person = json!({ "name": name, "shop_id": shop, "joined": "2026-01-01",
                             "monthly_pay_cents": 100, "active": true });
        people.push(t.ok("POST", "/people", &t.owner, person).await["id"].clone());
    }
    let gone = json!({ "name": "Gone", "shop_id": t.retail, "joined": "2026-01-01",
                       "monthly_pay_cents": 100, "active": false, "version": 1 });
    t.ok("PUT", &format!("/people/{}", people[2]), &t.owner, gone)
        .await;
    let ann = t.staff("a", &[t.retail], false).await;
    let bob = t.staff("b", &[t.retail], false).await;

    // The people of this shop first, no pay, and nobody who left.
    let list = t.ok("GET", "/salespeople", &ann, Value::Null).await;
    let names: Vec<_> = (list.as_array().unwrap().iter())
        .map(|one| one["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Zaw", "Aye"]);
    let fields: Vec<_> = list[0].as_object().unwrap().keys().collect();
    assert_eq!(fields, ["id", "name", "shop"]);

    let sell = |person: &Value| {
        json!({ "paid_cents": 100, "salesperson_id": person,
                "lines": [{ "product_id": pen, "qty": 1, "price_level": 1 }] })
    };
    // A list on a screen can be older than the day somebody left.
    for (place, name) in [(1, "Aye"), (2, "Gone")] {
        let sold = t.ok("POST", "/sales", &ann, sell(&people[place])).await;
        let path = format!("/sales/{}", sold["id"]);
        let shown = t.ok("GET", &path, &ann, Value::Null).await;
        assert_eq!(shown["salesperson"], name);
        assert_eq!(shown["salesperson_id"], people[place]);
        assert_eq!(shown["sold_by"], "a");
        let list = t.ok("GET", "/sales", &ann, Value::Null).await;
        assert_eq!(list[0]["salesperson"], name);
        let path = "/reports/sales-profit?limit=1";
        let report = t.ok("GET", path, &t.owner, Value::Null).await;
        assert_eq!(report["vouchers"][0]["salesperson"], name);
        assert_eq!(report["vouchers"][0]["salesperson_id"], people[place]);
        assert_eq!(report["vouchers"][0]["entered_by"], "a");
        // Who looks for a return learns it as little as the account.
        let path = format!("/sales/by-number/{}", sold["number"].as_str().unwrap());
        let found = t.ok("GET", &path, &bob, Value::Null).await;
        assert_eq!(found["salesperson"], Value::Null);
        assert_eq!(found["salesperson_id"], Value::Null);
    }
    let sold = t.ok("POST", "/sales", &ann, sell(&Value::Null)).await;
    let path = format!("/sales/{}", sold["id"]);
    let shown = t.ok("GET", &path, &ann, Value::Null).await;
    assert_eq!(shown["salesperson"], Value::Null);
    t.refused(
        "POST",
        "/sales",
        &ann,
        sell(&json!(999)),
        "unknown_reference",
    )
    .await;
    assert_adds_up(&t);
}

#[tokio::test]
async fn counts_cannot_change_units_between_scanning_and_saving() {
    let t = Shops::open().await;
    let piece = t.product("EA", json!({"1":100})).await;
    let other = t.product("OTHER", json!({"1":100})).await;
    let pack = t.product("BOX", json!({})).await;
    let here = t.login("owner", "owner-password", Some(t.retail)).await;
    let path = format!("/products/{pack}/link");
    let read = async |qty| {
        let scan = t
            .ok("GET", "/products?q=BOX&counting=true", &here, Value::Null)
            .await;
        let list = t
            .ok(
                "GET",
                &format!("/products?ids={pack}&stock=all&counting=true"),
                &here,
                Value::Null,
            )
            .await;
        assert_eq!(scan[0]["last_move"], list[0]["last_move"]);
        json!({"lines":[{"product_id": pack, "qty":qty, "last_move":scan[0]["last_move"]}]})
    };
    let stale = async |count| {
        let err = t
            .refused("POST", "/stock-checks", &here, count, "moved_since")
            .await;
        assert_eq!(err["product_ids"], json!([pack]));
    };
    let six = json!({"base_product_id":piece,"units":6});
    let four = json!({"base_product_id":piece,"units":4});
    // No stock row in either shop yet. Even the first link changes what a count means.
    let loose = read(2).await;
    t.ok("PUT", &path, &t.owner, six.clone()).await;
    stale(loose).await;
    let empty = read(2).await;
    t.ok(
        "PUT",
        &path,
        &t.owner,
        json!({"base_product_id":other,"units":6}),
    )
    .await;
    stale(empty).await;
    let linked = read(2).await;
    t.ok("PUT", &path, &t.owner, Value::Null).await;
    stale(linked).await;

    t.ok("PUT", &path, &t.owner, six).await;
    t.opening(t.retail, piece, 12, 50).await;
    let two_boxes = read(2).await;
    t.ok("PUT", &path, &t.owner, four.clone()).await;
    stale(two_boxes).await;
    assert_eq!(t.number("SELECT COUNT(*) FROM stock_checks"), 0);
    let three_boxes = read(3).await;
    t.ok("PUT", &path, &t.owner, four.clone()).await;
    let saved = t.ok("POST", "/stock-checks", &here, three_boxes).await;
    assert_eq!(saved["differs"], 0);

    // Repeating that link must also leave an unanswered shortage visible.
    t.ok("POST", "/stock-checks", &here, read(2).await).await;
    let open = async || {
        t.ok("GET", "/stock-checks?open=true", &here, Value::Null)
            .await
    };
    let before = open().await;
    assert_eq!(before.as_array().unwrap().len(), 1);
    t.ok("PUT", &path, &t.owner, four).await;
    assert_eq!(open().await, before);
    assert_adds_up(&t);
}

#[tokio::test]
async fn a_stale_inherited_price_above_the_input_limit_requires_a_reload() {
    let t = Shops::open().await;
    let piece = t.product("PIECE", json!({"1":500_000_000_001_i64})).await;
    let pack = t.product("PACK", json!({})).await;
    let path = format!("/products/{pack}");
    let resize = async |units| {
        t.ok(
            "PUT",
            &format!("{path}/link"),
            &t.owner,
            json!({"base_product_id":piece,"units":units}),
        )
        .await;
    };
    resize(2).await;
    let mut edit = t.ok("GET", &path, &t.owner, Value::Null).await;
    assert_eq!(edit["prices"]["1"], 1_000_000_000_002_i64);
    for field in ["id", "base", "packs", "own_prices", "stock_here"] {
        edit.as_object_mut().unwrap().remove(field);
    }
    resize(3).await;
    let now = t.ok("GET", &path, &t.owner, Value::Null).await;
    let conflict = t
        .refused("PUT", &path, &t.owner, edit.clone(), "changed_since")
        .await;
    assert_eq!(conflict["version"], now["version"]);
    edit["version"] = now["version"].clone();
    t.refused("PUT", &path, &t.owner, edit, "invalid_amount")
        .await;
    assert_eq!(t.ok("GET", &path, &t.owner, Value::Null).await, now);
}

#[tokio::test]
async fn a_new_shop_cannot_save_an_old_count_during_a_resize() {
    let t = Shops::open().await;
    let piece = t.product("EA", json!({"1":100})).await;
    let pack = t.product("BOX", json!({})).await;
    let path = format!("/products/{pack}/link");
    let resize = async |units| {
        t.ok(
            "PUT",
            &path,
            &t.owner,
            json!({"base_product_id":piece,"units":units}),
        )
        .await;
    };
    resize(6).await;
    t.opening(t.retail, piece, 12, 50).await;
    // A shop opening during a link edit can still see the old pack.
    // It has no stock rows to record the change when the edit commits.
    t.db.run(&format!(
        "BEGIN; SELECT 1 FROM products WHERE id = {pack} FOR UPDATE"
    ));
    let (_, (here, old)) = tokio::join!(resize(5), async {
        let sql = "SELECT COUNT(*) FROM pg_locks WHERE NOT granted AND pid IN
                       (SELECT pid FROM pg_stat_activity WHERE datname = current_database())";
        for _ in 0..200 {
            t.db.run("SELECT pg_stat_clear_snapshot()");
            if t.number(sql) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(t.number(sql) > 0);
        let shop = t
            .ok(
                "POST",
                "/shops",
                &t.owner,
                json!({"code":"C","name":"Shop C"}),
            )
            .await;
        let here = t
            .login("owner", "owner-password", shop["id"].as_i64())
            .await;
        let scan = t
            .ok("GET", "/products?q=BOX&counting=true", &here, Value::Null)
            .await;
        t.db.run("COMMIT");
        (here, scan[0].clone())
    });
    assert_eq!(old["base"]["units"], 6);
    let count = json!({"lines":[{"product_id":pack,"qty":2,"last_move":old["last_move"]}]});
    t.refused("POST", "/stock-checks", &here, count, "moved_since")
        .await;
    let scan = t
        .ok("GET", "/products?q=BOX&counting=true", &here, Value::Null)
        .await;
    assert_eq!(scan[0]["base"]["units"], 5);
    assert_eq!(t.number("SELECT COUNT(*) FROM stock"), 1);
}

/// A movement can be saved after one with a higher number from another shop. Undoing a purchase
/// must wait for both, or the replay would miss the first.
#[tokio::test(flavor = "multi_thread")]
async fn undoing_a_purchase_waits_for_sales_of_other_shops_that_are_not_saved_yet() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 100, "2": 100 })).await;
    t.opening(t.retail, pen, 5, 60).await;
    t.opening(t.wholesale, pen, 5, 60).await;
    let supplier = t.party("suppliers", "09222222").await;
    let a = t.staff("a", &[t.retail], false).await;
    let b = t.staff("b", &[t.wholesale], false).await;
    let bought = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 3, "unit_price_cents": 70 }] });
    let bought = t.ok("POST", "/purchases", &a, bought).await["id"].clone();
    // The first shop's sale has the number of its movement and then waits for us.
    t.db.run(&format!(
        "CREATE FUNCTION linger() RETURNS TRIGGER LANGUAGE plpgsql AS
             $$ BEGIN PERFORM pg_advisory_xact_lock(-7); RETURN NULL; END $$;
         CREATE TRIGGER linger AFTER INSERT ON stock_moves FOR EACH ROW
             WHEN (NEW.kind = 'sale' AND NEW.shop_id = {}) EXECUTE FUNCTION linger();
         SELECT pg_advisory_lock(-7)",
        t.retail
    ));
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 100 });
    let waiting = async |many: i64| {
        let asleep = "SELECT COUNT(*) FROM pg_stat_activity
                      WHERE datname = CURRENT_DATABASE() AND wait_event = 'advisory'";
        for _ in 0..1000 {
            t.db.run("SELECT pg_stat_clear_snapshot()");
            if t.number(asleep) == many {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        t.db.run("SELECT pg_advisory_unlock(-7)");
        panic!("nobody waits");
    };
    let void = format!("/purchases/{bought}/void");
    tokio::join!(t.ok("POST", "/sales", &a, sale.clone()), async {
        waiting(1).await;
        t.ok("POST", "/sales", &b, sale).await;
        assert_eq!(t.number("SELECT COUNT(*) FROM sales"), 1);
        tokio::join!(
            t.ok("POST", &void, &t.owner, json!({ "reason": "typo" })),
            async {
                waiting(2).await;
                t.db.run("SELECT pg_advisory_unlock(-7)");
            }
        );
    });
    assert_eq!(t.stock(pen, t.retail).await, 4);
    assert_eq!(t.stock(pen, t.wholesale).await, 4);
    assert_adds_up(&t);
}

/// Money ahead pays an old debt by itself. When that was never owed, the money is there again.
#[tokio::test]
async fn a_wrong_old_debt_does_not_keep_what_was_paid_ahead() {
    let t = Shops::open().await;
    let pen = t.product("PEN", json!({ "1": 1_000 })).await;
    t.opening(t.retail, pen, 90, 60).await;
    let staff = t.staff("a", &[t.retail], false).await;
    let customer = t.party("customers", "09111111").await;
    let pay = format!("/customers/{customer}/receipts");
    let money = json!({ "amount_cents": 3_000, "keep_rest": true });
    t.ok("POST", &pay, &staff, money).await;
    let debt = json!({ "shop_id": t.retail, "debts": [{ "customer_id": customer, "number": "V1",
                       "date": "2024-05-01", "due_cents": 3_500 }] });
    t.ok("POST", "/old-debts", &t.owner, debt).await;
    on_credit(&t, &staff, customer, pen, 1, 0).await;
    assert_eq!(dues(&t), [500, 1_000]);
    let correct = |total: i64, due: i64, seen: i64| json!({ "total_cents": total, "seen_due_cents": due, "seen_total_cents": seen });
    let path = "/old-debts/1/correct";
    // It was 800. The other 2,200 pay the sale.
    let less = t.ok("POST", path, &t.owner, correct(800, 500, 3_500)).await;
    assert_eq!(less["due_cents"], 0);
    assert_eq!(dues(&t), [0, 0]);
    assert_eq!(ahead(&t, &staff, customer).await, 1_200);
    assert_adds_up(&t);
    // It was never there.
    t.ok("POST", path, &t.owner, correct(0, 0, 800)).await;
    assert_eq!(ahead(&t, &staff, customer).await, 2_000);
    assert_adds_up(&t);

    // Money that came in for it stays. That payment has to be voided first.
    t.ok("POST", path, &t.owner, correct(2_600, 0, 0)).await;
    assert_eq!(dues(&t), [600, 0]);
    t.ok("POST", &pay, &staff, json!({ "amount_cents": 600 }))
        .await;
    let refused = t.refused(
        "POST",
        path,
        &t.owner,
        correct(599, 0, 2_600),
        "less_than_paid",
    );
    assert_eq!(refused.await["paid_cents"], 600);
    assert_eq!(ahead(&t, &staff, customer).await, 0);
    let mut both = correct(700, 0, 2_600);
    both["due_cents"] = json!(0);
    for wrong in [both, json!({ "seen_due_cents": 0 })] {
        t.refused("POST", path, &t.owner, wrong, "invalid_request")
            .await;
    }
    t.ok("POST", path, &t.owner, correct(600, 0, 2_600)).await;
    assert_eq!(ahead(&t, &staff, customer).await, 2_000);
    assert_adds_up(&t);
}
