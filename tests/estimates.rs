//! Goods sold before anybody ever entered a cost of them: what they are taken to cost, where the
//! profit report shows it, and what the purchase changes when it comes.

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

/// One shop, whose group "Paper" has five goods that cost 50, 60, 70, 80 and 200 of 100.
struct Shop {
    app: Router,
    db: Database,
    token: String,
    id: i64,
    supplier: Value,
}

impl Shop {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "owner-password")
            .await
            .unwrap();
        let mut shop = Self {
            app: router(state),
            db,
            token: String::new(),
            id: 0,
            supplier: Value::Null,
        };
        shop.login(None).await;
        let body = json!({ "code": "A", "name": "Shop A" });
        shop.id = shop.ok("POST", "/shops", body).await["id"]
            .as_i64()
            .unwrap();
        shop.login(Some(shop.id)).await;
        let body = json!({ "name": "Supplier A", "phone": "09111111" });
        shop.supplier = shop.ok("POST", "/parties/suppliers", body).await["id"].clone();
        for cost in [50, 60, 70, 80, 200] {
            let product = shop.product(&format!("P{cost}"), "Paper", 100).await;
            shop.buy(product, 1, cost).await;
        }
        shop
    }

    async fn login(&mut self, shop: Option<i64>) {
        let body = json!({ "username": "owner", "password": "owner-password", "shop_id": shop });
        let token = self.ok("POST", "/login", body).await["token"].clone();
        token.as_str().unwrap().clone_into(&mut self.token);
    }

    async fn call(&self, method: &str, path: &str, mut body: Value) -> (StatusCode, Value) {
        seen::look(&self.db, method, path, &mut body);
        let key = format!("estimate-key-{}", NEXT_KEY.fetch_add(1, Ordering::Relaxed));
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .header("idempotency-key", key)
            .body(match body {
                Value::Null => Body::empty(),
                body => Body::from(body.to_string()),
            })
            .unwrap();
        let answer = self.app.clone().oneshot(request).await.unwrap();
        let status = answer.status();
        let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {answer}");
        answer
    }

    async fn product(&self, code: &str, group: &str, price: i64) -> i64 {
        let body = json!({ "code": code, "name": code, "group": group, "sale_unit": "pcs",
                           "prices": { "1": price } });
        self.ok("POST", "/products", body).await["id"]
            .as_i64()
            .unwrap()
    }

    async fn buy(&self, product: i64, qty: i64, price: i64) -> i64 {
        let line = json!({ "product_id": product, "qty": qty, "unit_price_cents": price });
        let body = json!({ "supplier_id": self.supplier, "lines": [line] });
        self.ok("POST", "/purchases", body).await["id"]
            .as_i64()
            .unwrap()
    }

    async fn void(&self, purchase: i64) {
        let path = format!("/purchases/{purchase}/void");
        self.ok("POST", &path, json!({ "reason": "Wrong" })).await;
    }

    /// Sells `line`, for which the customer pays `paid`, and gives the number of its line.
    async fn sell(&self, line: Value, paid: i64) -> (i64, i64) {
        let body = json!({ "lines": [line], "paid_cents": paid });
        let sale = self.ok("POST", "/sales", body).await["id"]
            .as_i64()
            .unwrap();
        let line = self.number(&format!("SELECT id FROM sale_lines WHERE sale_id = {sale}"));
        (sale, line)
    }

    async fn give_back(&self, (sale, line): (i64, i64), qty: i64) {
        let lines = json!([{ "sale_line_id": line, "qty": qty }]);
        self.ok(
            "POST",
            "/returns",
            json!({ "sale_id": sale, "lines": lines }),
        )
        .await;
    }

    /// Reads a file of what the shop had before this system.
    async fn opening(&self, rows: &str) -> Result<usize, String> {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("stock.csv");
        std::fs::write(&file, format!("code,qty,unit_cost\n{rows}")).unwrap();
        let state = App::open(&self.db.address).unwrap();
        ops::import(&state, "stock", Some("A"), &file).await
    }

    fn number(&self, query: &str) -> i64 {
        self.db
            .query(&format!("SELECT ({query})::BIGINT"), |row| row.get(0))[0]
    }

    fn held(&self, product: i64) -> i64 {
        self.number(&format!(
            "SELECT COALESCE(SUM(qty), 0) FROM stock WHERE product_id = {product}"
        ))
    }

    /// Cost, what of it is estimated, what of it is unknown, corrections and profit.
    async fn earned(&self) -> [i64; 5] {
        assert_eq!(ops::check(&self.db.address).unwrap(), Vec::<String>::new());
        let report = self.ok("GET", "/reports/profit", Value::Null).await;
        [
            "cost_of_goods_cents",
            "estimated_cost_cents",
            "unknown_cost_cents",
            "cost_corrections_cents",
            "net_profit_cents",
        ]
        .map(|name| report["shops"][0][name].as_i64().unwrap())
    }

    async fn link(&self, pack: i64, link: Value) {
        let body = match link {
            // `call` sends no body for null.
            Value::Null => Body::from("null"),
            link => Body::from(link.to_string()),
        };
        let request = Request::builder()
            .method("PUT")
            .uri(format!("/products/{pack}/link"))
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        let answer = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
    }

    /// A pack that came back after its link was taken away is on the shelf at its estimate.
    async fn pack_at_its_estimate(&self) -> (i64, i64) {
        let piece = self.product("PIECE", "Paper", 100).await;
        let pack = self.product("PACK", "Paper", 1_000).await;
        let line = json!({ "product_id": pack, "qty": 1 });
        let sale = self.sell(line, 1_000).await;
        self.link(pack, json!({ "base_product_id": piece, "units": 12 }))
            .await;
        self.link(pack, Value::Null).await;
        self.give_back(sale, 1).await;
        assert_eq!(self.held(pack), 1);
        (piece, pack)
    }

    /// Of how many goods somebody entered a cost.
    fn entered(&self) -> i64 {
        self.number("SELECT COUNT(*) FROM known_costs WHERE certain")
    }

    fn learned(&self) -> i64 {
        self.number("SELECT COUNT(*) FROM known_costs WHERE value_cents > 0") - 5
    }

    /// Cost of the goods sold on the first day, and what of it is still estimated.
    async fn first_day(&self) -> [i64; 2] {
        let first = "SELECT MIN(business_date)::TEXT FROM stock_moves WHERE kind = 'sale'";
        let day: String = self.db.query(first, |row| row.get(0)).remove(0);
        let path = format!("/reports/profit?from={day}&to={day}");
        let shop = self.ok("GET", &path, Value::Null).await["shops"][0].clone();
        ["cost_of_goods_cents", "estimated_cost_cents"].map(|name| shop[name].as_i64().unwrap())
    }

    /// Nobody is shown a cost of it, and nobody can add some without saying one.
    async fn cost_is_still_unknown(&self, product: i64) {
        let found = self.number(&format!(
            "SELECT COUNT(*) FROM known_costs WHERE product_id = {product} AND value_cents > 0"
        ));
        assert_eq!(found, 0);
        let body = json!({ "shop_id": self.id, "reason": "count", "lines": [
            { "product_id": product, "qty_change": 1, "seen_qty": self.held(product) }] });
        let (status, answer) = self.call("POST", "/stock-adjustments", body).await;
        assert!(status.is_client_error(), "{answer}");
        assert_eq!(answer["error"], "cost_unknown");
    }
}

#[tokio::test]
async fn goods_without_a_cost_are_taken_to_cost_what_is_usual_in_their_group() {
    let t = Shop::open().await;
    let book = t.product("BOOK", "Paper", 1_000).await;

    // The middle one of the five costs 70 of 100. What the customer paid does not count.
    let line = json!({ "product_id": book, "qty": 1, "unit_price_cents": 900 });
    let (sale, _) = t.sell(line, 900).await;
    assert_eq!(t.earned().await, [700, 700, 0, 0, 200]);
    t.cost_is_still_unknown(book).await;
    let report = t.ok("GET", "/reports/sales-profit", Value::Null).await;
    assert_eq!(report["vouchers"][0]["id"], sale);
    let line = &report["vouchers"][0]["lines"][0];
    assert_eq!(
        (&line["cost_cents"], &line["cost_estimated"]),
        (&json!(700), &json!(true))
    );
    assert_eq!(line["cost_unknown"], Value::Null);

    // Free goods cost the shop as much as others.
    t.sell(json!({ "product_id": book, "qty": 1, "foc": true }), 0)
        .await;
    assert_eq!(t.earned().await, [1_400, 1_400, 0, 0, -500]);

    // The purchase says 650. The day of the sale keeps its cost, and the rest is corrected.
    t.buy(book, 1, 650).await;
    assert_eq!(t.earned().await, [1_400, 700, 0, 50, -450]);
    t.buy(book, 3, 650).await;
    assert_eq!(t.earned().await, [1_400, 0, 0, 100, -400]);
}

#[tokio::test]
async fn goods_like_no_others_earn_nothing_until_they_are_entered() {
    let t = Shop::open().await;
    for cost in [10, 20, 30, 40] {
        let product = t.product(&format!("T{cost}"), "Toys", 100).await;
        t.buy(product, 1, cost).await;
    }
    // Four goods in the group are too few.
    let ball = t.product("BALL", "Toys", 1_000).await;
    let body = json!({ "lines": [{ "product_id": ball, "qty": 2 }], "discount_cents": 100,
                       "paid_cents": 1_900 });
    t.ok("POST", "/sales", body).await;
    assert_eq!(t.earned().await, [1_900, 0, 1_900, 0, 0]);
    t.cost_is_still_unknown(ball).await;
    let report = t.ok("GET", "/reports/sales-profit", Value::Null).await;
    let line = &report["vouchers"][0]["lines"][0];
    assert_eq!(
        (&line["cost_unknown"], &line["cost_estimated"]),
        (&json!(true), &Value::Null)
    );
    t.buy(ball, 2, 600).await;
    assert_eq!(t.earned().await, [1_900, 0, 0, 700, 700]);
}

#[tokio::test]
async fn a_return_before_the_purchase_undoes_the_sale_and_teaches_nothing() {
    let t = Shop::open().await;
    let book = t.product("BOOK", "Paper", 1_000).await;
    let sale = t.sell(json!({ "product_id": book, "qty": 3 }), 3_000).await;
    t.give_back(sale, 1).await;
    assert_eq!(t.earned().await, [1_400, 1_400, 0, 0, 600]);
    t.cost_is_still_unknown(book).await;
    t.give_back(sale, 2).await;
    assert_eq!(t.earned().await, [0, 0, 0, 0, 0]);
    t.cost_is_still_unknown(book).await;
    assert_eq!(
        t.number("SELECT SUM(value_cents) FROM stock WHERE qty = 0"),
        0
    );

    // Each sale takes back what it was taken to cost itself, and not what all missing ones were on
    // average. So the goods of the other one stay as they were.
    let odd = t.product("ODD", "", 1_000).await;
    let dear = t.sell(json!({ "product_id": odd, "qty": 1 }), 1_000).await;
    let line = json!({ "product_id": odd, "qty": 1, "unit_price_cents": 400 });
    let cheap = t.sell(line, 400).await;
    t.give_back(dear, 1).await;
    assert_eq!(t.earned().await, [400, 0, 400, 0, 0]);
    t.give_back(cheap, 1).await;
    assert_eq!(t.earned().await, [0, 0, 0, 0, 0]);

    // Somebody brings one without a voucher. It is here now, and nobody knows its cost.
    let lines = json!([{ "product_id": book, "qty": 1, "unit_price_cents": 1_000 }]);
    t.ok("POST", "/returns", json!({ "lines": lines })).await;
    let before = t.earned().await;
    // Of two that are sold next, one was here. Only the other is estimated.
    t.sell(json!({ "product_id": book, "qty": 2 }), 2_000).await;
    let after = t.earned().await;
    assert_eq!(after[0] - before[0], 700);
    assert_eq!(after[1], 700);
}

#[tokio::test]
async fn undoing_the_purchase_brings_back_the_estimate_of_each_sale() {
    let t = Shop::open().await;
    let book = t.product("BOOK", "Paper", 1_000).await;
    t.sell(json!({ "product_id": book, "qty": 1 }), 1_000).await;
    // The price changes, so the next one is taken to cost more.
    let prices = json!({ "1": 2_000 });
    t.ok("PUT", &format!("/products/{book}/prices"), prices)
        .await;
    t.sell(json!({ "product_id": book, "qty": 1 }), 2_000).await;
    let before = t.earned().await;
    assert_eq!(before, [2_100, 2_100, 0, 0, 900]);
    let held = "SELECT value_cents FROM stock WHERE qty < 0";
    assert_eq!(t.number(held), -2_100);

    let wrong = t.buy(book, 5, 90).await;
    assert_eq!(t.earned().await[4], 2_820);
    // The others get dearer meanwhile. That changes no sale that is over.
    let other = t.product("DEAR", "Paper", 100).await;
    t.buy(other, 1, 99).await;
    t.void(wrong).await;
    assert_eq!(t.earned().await, before);
    assert_eq!(t.number(held), -2_100);
    t.cost_is_still_unknown(book).await;
}

#[tokio::test]
async fn a_pack_sold_without_a_cost_keeps_its_estimate_when_it_is_linked() {
    let t = Shop::open().await;
    let piece = t.product("PIECE", "Paper", 100).await;
    let pack = t.product("PACK", "Paper", 1_000).await;
    t.sell(json!({ "product_id": pack, "qty": 1 }), 1_000).await;
    let before = t.earned().await;
    assert_eq!(before, [700, 700, 0, 0, 300]);
    let link = json!({ "base_product_id": piece, "units": 12 });
    t.link(pack, link).await;
    assert_eq!(t.earned().await, before);
    t.cost_is_still_unknown(piece).await;
    // A dozen sold as such now costs 12 pieces at 70.
    t.sell(json!({ "product_id": pack, "qty": 1 }), 1_000).await;
    assert_eq!(t.earned().await[0], 700 + 840);
    t.buy(piece, 24, 50).await;
    assert_eq!(t.earned().await, [1_540, 0, 0, 340, 800]);
}

#[tokio::test]
async fn goods_that_only_change_places_at_an_estimate_teach_nothing() {
    let mut t = Shop::open().await;
    let (_, pack) = t.pack_at_its_estimate().await;
    // Sent back to a supplier by mistake.
    let line = json!({ "product_id": pack, "qty": 1, "unit_price_cents": 10 });
    let body = json!({ "supplier_id": t.supplier, "lines": [line] });
    let back = t.ok("POST", "/purchase-returns", body).await["id"].clone();
    let path = format!("/purchase-returns/{back}/void");
    t.ok("POST", &path, json!({ "reason": "Wrong" })).await;
    assert_eq!(t.learned(), 0);

    // Sent to another shop, which counts one more than was sent.
    let body = json!({ "code": "B", "name": "Shop B" });
    let other = t.ok("POST", "/shops", body).await["id"].as_i64().unwrap();
    let body = json!({ "to_shop_id": other, "lines": [{ "product_id": pack, "qty": 1 }] });
    let sent = t.ok("POST", "/transfers", body).await["id"].clone();
    t.login(Some(other)).await;
    let body = json!({ "lines": [{ "product_id": pack, "qty": 2 }] });
    t.ok("POST", &format!("/transfers/{sent}/count"), body)
        .await;
    assert_eq!(t.learned(), 0);
    let line = json!({ "product_id": pack, "qty": 1, "outcome": "found" });
    let body = json!({ "reason": "Found", "lines": [line] });
    t.ok("POST", &format!("/transfers/{sent}/settle"), body)
        .await;
    assert_eq!(t.learned(), 0);
    assert_eq!(
        t.number("SELECT COALESCE(SUM(value_cents), 0) FROM stock_moves WHERE kind = 'count'"),
        0
    );
    t.earned().await;

    // They become pieces.
    let t = Shop::open().await;
    let (piece, pack) = t.pack_at_its_estimate().await;
    t.link(pack, json!({ "base_product_id": piece, "units": 12 }))
        .await;
    assert_eq!(t.learned(), 0);
    t.cost_is_still_unknown(piece).await;
    t.earned().await;
}

#[tokio::test]
async fn what_goods_were_sold_for_never_becomes_their_cost() {
    let t = Shop::open().await;
    let piece = t.product("PIECE", "", 100).await;
    let pack = t.product("PACK", "", 1_000).await;
    let line = json!({ "product_id": pack, "qty": 1 });
    let (sale, line) = t.sell(line, 1_000).await;
    let other = json!([{ "product_id": pack, "qty": 1, "unit_price_cents": 1_000 }]);
    t.ok("POST", "/returns", json!({ "lines": other })).await;
    let broken = json!([{ "sale_line_id": line, "qty": 1, "broken": true }]);
    let body = json!({ "sale_id": sale, "lines": broken });
    t.ok("POST", "/returns", body).await;
    let id = t.number("SELECT MAX(id) FROM sale_return_lines");
    let body = json!({ "qty": 1, "outcome": "good" });
    t.ok("POST", &format!("/broken/{id}/check"), body).await;
    t.link(pack, json!({ "base_product_id": piece, "units": 10 }))
        .await;
    assert_eq!(t.learned(), 0);
    t.earned().await;
}

#[tokio::test]
async fn prices_that_are_not_real_ones_neither_make_a_cost_nor_stop_a_sale() {
    let t = Shop::open().await;
    for n in 0..5 {
        let product = t.product(&format!("G{n}"), "Gold", 1).await;
        t.buy(product, 1, 1_000_000_000).await;
    }
    for price in [2_000_000, 20_000_000_000_i64] {
        let ring = t.product(&format!("R{price}"), "Gold", price).await;
        t.sell(json!({ "product_id": ring, "qty": 1 }), price).await;
    }
    assert_eq!(t.earned().await, [20_002_000_000, 0, 20_002_000_000, 0, 0]);
    // More than a voucher can be worth.
    let dear = t.product("DEAR", "Paper", 900_000_000_000).await;
    let line = json!({ "product_id": dear, "qty": 100, "unit_price_cents": 1 });
    t.sell(line, 100).await;
    assert_eq!(t.earned().await[2], 20_002_000_100);
}

#[tokio::test]
async fn the_report_of_a_day_tells_only_of_its_own_goods_that_are_still_missing() {
    let t = Shop::open().await;
    let book = t.product("BOOK", "Paper", 1_000).await;
    let pen = t.product("PEN", "Paper", 1_000).await;
    t.sell(json!({ "product_id": book, "qty": 1 }), 1_000).await;
    t.buy(book, 1, 650).await;
    let back = t.sell(json!({ "product_id": pen, "qty": 1 }), 1_000).await;
    t.give_back(back, 1).await;
    // The book cost 65 of 100, so the middle is halfway between that and 70 by now.
    t.sell(json!({ "product_id": pen, "qty": 3 }), 3_000).await;
    assert_eq!(t.first_day().await, [2_725, 2_025]);
    t.db.a_night_passes();
    // Both are short again, one of them at the cost that is known by now.
    t.sell(json!({ "product_id": book, "qty": 1 }), 1_000).await;
    t.sell(json!({ "product_id": pen, "qty": 2 }), 2_000).await;
    assert_eq!(t.first_day().await, [2_725, 2_025]);
    // What comes in is for the oldest.
    t.buy(pen, 2, 700).await;
    assert_eq!(t.first_day().await, [2_725, 675]);
    t.buy(pen, 1, 700).await;
    assert_eq!(t.first_day().await, [2_725, 0]);
    // Two of the second day are left.
    assert_eq!(t.earned().await[1], 1_350);

    // What comes back broken is still missing, and lost.
    let t = Shop::open().await;
    let book = t.product("BOOK", "Paper", 1_000).await;
    let (sale, line) = t.sell(json!({ "product_id": book, "qty": 2 }), 2_000).await;
    let broken = json!([{ "sale_line_id": line, "qty": 1, "broken": true }]);
    let body = json!({ "sale_id": sale, "lines": broken });
    t.ok("POST", "/returns", body).await;
    assert_eq!(t.earned().await, [1_400, 1_400, 0, 0, -400]);

    // A pack that became pieces is still missing, also when the link is taken away.
    let t = Shop::open().await;
    let piece = t.product("PIECE", "Paper", 100).await;
    let pack = t.product("PACK", "Paper", 1_000).await;
    t.sell(json!({ "product_id": pack, "qty": 1 }), 1_000).await;
    t.link(pack, json!({ "base_product_id": piece, "units": 12 }))
        .await;
    t.link(pack, Value::Null).await;
    assert_eq!(t.earned().await[1], 700);
}

#[tokio::test]
async fn undoing_one_of_two_purchases_leaves_what_the_other_one_alone_gives() {
    let mut all = Vec::new();
    for wrong in [false, true] {
        let t = Shop::open().await;
        let book = t.product("BOOK", "Paper", 1_000).await;
        t.sell(json!({ "product_id": book, "qty": 3 }), 3_000).await;
        let first = match wrong {
            true => t.buy(book, 1, 90).await,
            false => 0,
        };
        t.buy(book, 1, 650).await;
        if wrong {
            t.void(first).await;
        }
        all.push(t.earned().await);
    }
    assert_eq!(all, [[2_100, 1_400, 0, 50, 950]; 2]);
}

/// Without a cost they would count as free, and whatever they are sold for as profit. Five goods
/// of the group usually cost 70 of 100, also those further down in the file.
#[tokio::test]
async fn goods_that_were_here_before_without_a_cost_have_an_estimated_one() {
    let t = Shop::open().await;
    let shelf = t.product("SHELF", "Paper", 1_000).await;
    let gone = t.product("GONE", "Paper", 1_000).await;
    let alone = t.product("ALONE", "", 1_000).await;
    let gift = t.product("GIFT", "Paper", 1_000).await;
    let rows = "SHELF,3,\nGONE,-5,\nALONE,2,\nGIFT,1,0\n";
    t.opening(rows).await.unwrap();
    let worth = |product: i64| {
        let of = format!("SELECT value_cents FROM stock WHERE product_id = {product}");
        t.number(&of)
    };
    assert_eq!(worth(shelf), 2_100);
    assert_eq!(worth(gone), -3_500);
    // Nothing is like it, so it earns nothing at its list price.
    assert_eq!(worth(alone), 2_000);
    // Somebody wrote that it cost nothing.
    assert_eq!(worth(gift), 0);
    // None of these is a cost that somebody entered.
    assert_eq!(t.entered(), 5);
    // The other program sold what is missing, so nothing is estimated in this report.
    assert_eq!(t.earned().await, [0, 0, 0, 0, 0]);

    t.sell(json!({ "product_id": shelf, "qty": 1 }), 1_000)
        .await;
    assert_eq!(t.earned().await, [700, 0, 0, 0, 300]);
    // One more than before is missing now, at the same cost.
    let sale = t.sell(json!({ "product_id": gone, "qty": 1 }), 1_000).await;
    assert_eq!(t.earned().await, [1_400, 0, 0, 0, 600]);

    // What comes in corrects the estimate, and a purchase that is undone brings it back.
    let wrong = t.buy(gone, 6, 690).await;
    assert_eq!(t.earned().await, [1_400, 0, 0, 60, 660]);
    t.void(wrong).await;
    assert_eq!(worth(gone), -4_200);
    assert_eq!(t.earned().await, [1_400, 0, 0, 0, 600]);
    t.give_back(sale, 1).await;
    assert_eq!(worth(gone), -3_500);
    let first = t.buy(shelf, 1, 720).await;
    t.void(first).await;
    assert_eq!(worth(shelf), 1_400);
    assert_eq!(t.earned().await, [700, 0, 0, 0, 300]);
    assert_eq!(t.entered(), 5);
}

#[tokio::test]
async fn opening_stock_without_a_cost_is_compared_with_all_of_its_file() {
    let t = Shop::open().await;
    let first = t.product("FIRST", "Ink", 1_000).await;
    let mut rows = String::from("FIRST,1,\n");
    for cost in [1, 2, 3, 4, 5] {
        t.product(&format!("INK{cost}"), "Ink", 1_000).await;
        rows += &format!("INK{cost},1,{cost}\n");
    }
    // One of these two cost 4, which is the best that is known of the other.
    let parts = t.product("PARTS", "Ink", 1_000).await;
    rows += "parts,1,\nPARTS,1,4\n";
    assert_eq!(t.opening(&rows).await, Ok(8));
    let worth = |product: i64| {
        let of = format!("SELECT value_cents FROM stock WHERE product_id = {product}");
        t.number(&of)
    };
    // The middle of 1, 2, 3, 4, 4 and 5.
    assert_eq!(worth(first), 350);
    assert_eq!(worth(parts), 800);
    assert_eq!(t.earned().await, [0, 0, 0, 0, 0]);
    // Rows apart are refused as before, also where one has no cost.
    t.product("APART", "Ink", 1_000).await;
    t.product("OTHER", "Ink", 1_000).await;
    let error = t.opening("APART,1,5\nOTHER,1,5\nAPART,1,\n").await;
    assert_eq!(error, Err("record 3: APART: already_has_stock".into()));
}

/// Other goods are only compared with costs that somebody entered.
#[tokio::test]
async fn an_estimate_from_the_first_day_stays_uncertain_whatever_becomes_of_the_goods() {
    let t = Shop::open().await;
    let shelf = t.product("SHELF", "Paper", 1_000).await;
    let pack = t.product("PACK", "Paper", 1_000).await;
    let early = t.product("EARLY", "Paper", 1_000).await;
    let last = t.product("LAST", "Paper", 1_000).await;
    let a = t.product("PIECEA", "Paper", 100).await;
    let b = t.product("PIECEB", "Paper", 100).await;
    let c = t.product("PIECEC", "Paper", 100).await;
    let rows = "SHELF,3,\nPACK,3,\nPIECEB,100,\nLAST,1,\n";
    t.opening(rows).await.unwrap();
    let cost = |product: i64| {
        let of = format!("SELECT value_cents / qty FROM known_costs WHERE product_id = {product}");
        t.number(&of)
    };
    for product in [shelf, pack] {
        let sale = t
            .sell(json!({ "product_id": product, "qty": 1 }), 1_000)
            .await;
        t.give_back(sale, 1).await;
        assert_eq!(cost(product), 700);
    }
    t.link(pack, json!({ "base_product_id": a, "units": 10 }))
        .await;
    assert_eq!(cost(a), 70);
    // One that was sold too early comes out of pieces that are worth an estimate.
    t.sell(json!({ "product_id": early, "qty": 1 }), 1_000)
        .await;
    t.link(early, json!({ "base_product_id": b, "units": 12 }))
        .await;
    assert_eq!(t.held(b), 88);
    assert_eq!(t.entered(), 5);

    // A wrong purchase changes that only until it is undone.
    let wrong = t.buy(shelf, 1, 900).await;
    assert_eq!((cost(shelf), t.entered()), (900, 6));
    t.void(wrong).await;
    assert_eq!((cost(shelf), t.entered()), (700, 5));

    // Once only bought goods are left, their cost is that of the pieces.
    t.sell(json!({ "product_id": last, "qty": 1 }), 1_000).await;
    t.buy(last, 2, 600).await;
    t.link(last, json!({ "base_product_id": c, "units": 10 }))
        .await;
    assert_eq!((cost(c), t.entered()), (60, 7));
    t.earned().await;
}
