mod common;

use std::cell::Cell;

use axum::Router;
use common::Database;
use common::lab::{Answer, Ask, Setup, id, send};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};

const A: usize = 1;
const B: usize = 2;
const C: usize = 3;
const PRICE: i64 = 1000;

struct Shops {
    app: Router,
    _db: Database,
    tokens: Vec<String>,
    next: Cell<u64>,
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
        let mut tokens = vec![setup.login("owner", None).await];
        for code in ["A", "B", "C"] {
            let body = json!({"code":code, "name": format!("Shop {code}"), "sell_without_stock":code != "C"});
            let shop = id(&setup.ok(&tokens[0], "POST", "/shops", body).await);
            assert_eq!(shop as usize, tokens.len());
            tokens.push(setup.login("owner", Some(shop)).await);
        }
        let body =
            json!({"code":"B01", "name":"Blue bead", "sale_unit":"piece", "prices":{"1":PRICE}});
        assert_eq!(
            id(&setup.ok(&tokens[0], "POST", "/products", body).await),
            1
        );
        let body = json!({"name":"Supplier A", "phone":"1"});
        let supplier = setup
            .ok(&tokens[0], "POST", "/parties/suppliers", body)
            .await;
        assert_eq!(id(&supplier), 1);
        Self {
            app,
            _db: db,
            tokens,
            next: Cell::new(0),
        }
    }

    async fn request(&self, who: usize, path: &str, body: Value, key: &str) -> Answer {
        let method = if body.is_null() { "GET" } else { "POST" };
        let ask = Ask {
            name: "stock",
            who,
            method,
            path: path.into(),
            body,
        };
        send(&self.app, &self.tokens[who], key, &ask).await
    }

    async fn ok(&self, shop: usize, path: &str, body: Value) -> Value {
        let key = format!("stock-{}", self.next.get());
        self.next.set(self.next.get() + 1);
        let answer = self.request(shop, path, body, &key).await;
        assert!(answer.worked(), "shop {shop} {path}: {answer:?}");
        answer.body
    }

    async fn buy(&self, shop: usize, qty: i64, rate: i64) -> i64 {
        let body =
            json!({"supplier_id":1, "lines":[{"product_id":1,"qty":qty,"unit_price_cents":rate}]});
        id(&self.ok(shop, "/purchases", body).await)
    }

    async fn sell(&self, shop: usize, qty: i64) -> i64 {
        let body = json!({"paid_cents":qty * PRICE, "lines":[{"product_id":1,"qty":qty}]});
        id(&self.ok(shop, "/sales", body).await)
    }

    async fn ship(&self, from: usize, to: usize, qty: i64) -> i64 {
        let body = json!({"to_shop_id":to, "lines":[{"product_id":1,"qty":qty}]});
        id(&self.ok(from, "/transfers", body).await)
    }

    async fn count(&self, shop: usize, transfer: i64, qty: i64) {
        let body = json!({"lines":[{"product_id":1,"qty":qty}]});
        self.ok(shop, &format!("/transfers/{transfer}/count"), body)
            .await;
    }

    async fn undo(&self, purchase: i64) {
        let path = format!("/purchases/{purchase}/void");
        self.ok(0, &path, json!({"reason":"Wrong price"})).await;
    }

    async fn stock(&self, shop: usize, expected_qty: i64, transit: i64) -> Value {
        let rows = self.ok(0, "/products/1/stock", Value::Null).await;
        let row = for_shop(&rows, shop);
        assert_eq!(row["qty"], expected_qty, "{row}");
        assert_eq!(row["on_the_way_qty"], transit, "{row}");
        let path = format!("/products/1/ledger?shop_id={shop}");
        let ledger = self.ok(0, &path, Value::Null).await;
        assert_eq!(ledger["opening_qty"], 0);
        assert_eq!(ledger["closing_qty"], expected_qty);
        assert_eq!(ledger["more"], false);
        let mut balance = 0;
        for movement in ledger["moves"].as_array().unwrap().iter().rev() {
            balance += movement["qty"].as_i64().unwrap();
            assert_eq!(movement["balance"], balance, "{movement}");
        }
        assert_eq!(balance, expected_qty);
        ledger
    }

    async fn profit(&self, shop: usize, sales: i64, cost: i64, correction: i64, count: i64) {
        let report = self.ok(0, "/reports/profit", Value::Null).await;
        let row = for_shop(&report["shops"], shop);
        assert_eq!(row["net_sales_cents"], sales, "{row}");
        assert_eq!(row["cost_of_goods_cents"], cost, "{row}");
        assert_eq!(row["gross_profit_cents"], sales - cost, "{row}");
        assert_eq!(row["cost_corrections_cents"], correction, "{row}");
        assert_eq!(row["stock_count_changes_cents"], count, "{row}");
        assert_eq!(
            row["net_profit_cents"],
            sales - cost + correction + count,
            "{row}"
        );
        let path = format!("/reports/sales-profit?shop_id={shop}");
        let vouchers = self.ok(0, &path, Value::Null).await;
        assert_eq!(
            vouchers["totals"]["gross_profit_after_returns_cents"],
            sales - cost,
            "{vouchers}"
        );
    }
}

fn for_shop(rows: &Value, shop: usize) -> &Value {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row["shop_id"] == shop)
        .unwrap()
}

#[tokio::test]
async fn sales_consume_individually_priced_pieces_in_receipt_order() {
    let t = Shops::open().await;
    let mut pieces = Vec::new();
    for i in 0..18 {
        let qty = 1 + (i * 3) % 5;
        let rate = 91 + (i * 137) % 800;
        t.buy(A, qty, rate).await;
        pieces.extend(std::iter::repeat_n(rate, qty as usize));
    }
    let mut unsold = pieces.as_slice();
    let mut expected = Vec::new();
    for size in [1, 4, 9, 3, 6, 1, 8, 2, 7, 3, 1, 12] {
        if unsold.is_empty() {
            break;
        }
        let (sold, rest) = unsold.split_at(size.min(unsold.len()));
        let qty = sold.len() as i64;
        let sale = t.sell(A, qty).await;
        expected.push((sale, qty, sold.iter().sum::<i64>()));
        unsold = rest;
    }
    assert!(unsold.is_empty());
    let ledger = t.stock(A, 0, 0).await;
    let report = t.ok(0, "/reports/sales-profit", Value::Null).await;
    let vouchers = report["vouchers"].as_array().unwrap();
    assert_eq!(vouchers.len(), expected.len());
    for (i, (sale, qty, cost)) in expected.into_iter().rev().enumerate() {
        let movement = &ledger["moves"][i];
        assert_eq!(movement["ref_id"], sale);
        assert_eq!(movement["qty"], -qty);
        assert_eq!(movement["cost_cents"], -cost);
        assert_eq!(vouchers[i]["id"], sale);
        assert_eq!(vouchers[i]["cost_cents"], cost);
        assert_eq!(vouchers[i]["gross_profit_cents"], qty * PRICE - cost);
    }
    t.profit(A, pieces.len() as i64 * PRICE, pieces.iter().sum(), 0, 0)
        .await;
}

#[tokio::test]
async fn last_piece_absorbs_freight_remainder_after_discounts_and_a_free_piece() {
    let t = Shops::open().await;
    let body = json!({"supplier_id":1,"discount_cents":200,"freight_cents":101,"lines":[
        {"product_id":1,"qty":2,"unit_price_cents":1000,"discount_cents":100},
        {"product_id":1,"qty":1,"foc":true}]});
    let purchase = t.ok(A, "/purchases", body).await;
    let goods = 2 * 1000 - 100 - 200;
    let landed = goods + 101;
    assert_eq!(purchase["goods_cents"], goods);
    t.sell(A, 2).await;
    t.sell(A, 1).await;
    let ledger = t.stock(A, 0, 0).await;
    assert_eq!(ledger["moves"][2]["cost_cents"], landed);
    assert_eq!(ledger["moves"][1]["cost_cents"], -(2 * landed / 3));
    assert_eq!(ledger["moves"][0]["cost_cents"], -(landed - 2 * landed / 3));
    t.profit(A, 3 * PRICE, landed, 0, 0).await;
}

#[tokio::test]
async fn split_delivery_replaces_the_latest_estimate_only_as_goods_arrive() {
    let t = Shops::open().await;
    t.buy(A, 6, 247).await;
    let transfer = t.ship(A, B, 4).await;
    t.buy(A, 1, 701).await;
    t.sell(B, 3).await;
    t.stock(B, -3, 4).await;
    let estimate = 3 * 701;
    let saving = 701 - 247;
    t.profit(B, 3 * PRICE, estimate, 0, 0).await;
    t.count(B, transfer, 2).await;
    t.stock(B, -1, 2).await;
    t.profit(B, 3 * PRICE, estimate, 2 * saving, 0).await;
    t.count(B, transfer, 4).await;
    t.stock(B, 1, 0).await;
    t.sell(B, 1).await;
    t.profit(B, 4 * PRICE, estimate + 247, 3 * saving, 0).await;
    t.stock(A, 3, 0).await;
    t.profit(A, 0, 0, 0, 0).await;
}

#[tokio::test]
async fn goods_without_a_known_cost_are_charged_once_on_replenishment() {
    let t = Shops::open().await;
    t.sell(B, 5).await;
    // Nothing is like them, so they earn nothing until somebody enters them.
    t.profit(B, 5 * PRICE, 5 * PRICE, 0, 0).await;
    t.buy(B, 2, 310).await;
    t.stock(B, -3, 0).await;
    t.profit(B, 5 * PRICE, 5 * PRICE, 2 * (PRICE - 310), 0)
        .await;
    t.buy(B, 6, 420).await;
    t.sell(B, 3).await;
    t.stock(B, 0, 0).await;
    let corrected = 5 * PRICE - (2 * 310 + 3 * 420);
    t.profit(B, 8 * PRICE, 5 * PRICE + 3 * 420, corrected, 0)
        .await;
}

#[tokio::test]
async fn void_reprices_two_transfers_and_a_later_return_in_the_right_shops() {
    let t = Shops::open().await;
    let wrong = t.buy(A, 5, 920).await;
    t.buy(A, 7, 310).await;
    t.sell(A, 1).await;
    let first = t.ship(A, B, 4).await;
    t.count(B, first, 4).await;
    t.sell(B, 1).await;
    let second = t.ship(B, C, 2).await;
    t.count(C, second, 2).await;
    let sale = t.sell(C, 2).await;
    t.undo(wrong).await;
    let saving = 920 - 310;
    for (shop, qty, sold) in [(A, 2, 1), (B, 1, 1), (C, 0, 2)] {
        t.stock(shop, qty, 0).await;
        t.profit(shop, sold * PRICE, sold * 920, sold * saving, 0)
            .await;
    }
    let receipt = t.ok(C, &format!("/sales/{sale}"), Value::Null).await;
    let line = id(&receipt["lines"][0]);
    let body =
        json!({"sale_id":sale,"lines":[{"sale_line_id":line,"qty":2,"seen_returned_qty":0}]});
    t.ok(C, "/returns", body).await;
    t.stock(C, 2, 0).await;
    t.profit(C, 0, 2 * saving, 2 * saving, 0).await;
    t.sell(C, 1).await;
    t.profit(C, PRICE, 2 * saving + 310, 2 * saving, 0).await;
}

#[tokio::test]
async fn a_refused_void_can_be_retried_once_after_stock_is_available() {
    let t = Shops::open().await;
    let purchase = t.buy(C, 4, 140).await;
    t.sell(C, 3).await;
    let path = format!("/purchases/{purchase}/void");
    let undo = || t.request(C, &path, json!({"reason":"Duplicate"}), "undo-purchase");
    let refused = undo().await;
    assert_eq!(refused.status, 409);
    assert_eq!(refused.body["error"], "goods_already_used");
    assert_eq!(refused.body["detail"]["on_hand"], 1);
    t.stock(C, 1, 0).await;
    t.profit(C, 3 * PRICE, 3 * 140, 0, 0).await;
    t.buy(C, 5, 70).await;
    let reply = undo().await;
    assert!(reply.worked(), "{reply:?}");
    assert_eq!(undo().await, reply);
    t.stock(C, 2, 0).await;
    t.profit(C, 3 * PRICE, 3 * 140, 3 * (140 - 70), 0).await;
}

#[tokio::test]
async fn goods_lost_in_transit_are_recognized_at_the_corrected_cost() {
    let t = Shops::open().await;
    let wrong = t.buy(A, 4, 870).await;
    t.buy(A, 4, 345).await;
    let transfer = t.ship(A, B, 4).await;
    t.count(B, transfer, 3).await;
    t.sell(B, 2).await;
    let path = format!("/transfers/{transfer}/settle");
    let body = json!({"reason":"One gone","lines":[{"product_id":1,"qty":1,"outcome":"lost_by_receiver"}]});
    t.ok(0, &path, body).await;
    t.stock(B, 1, 0).await;
    t.profit(B, 2 * PRICE, 2 * 870, 0, -870).await;
    t.undo(wrong).await;
    t.profit(B, 2 * PRICE, 2 * 870, 3 * (870 - 345), -870).await;
    t.profit(A, 0, 0, 0, 0).await;
    t.sell(B, 1).await;
    t.profit(B, 3 * PRICE, 2 * 870 + 345, 3 * (870 - 345), -870)
        .await;
    t.stock(A, 0, 0).await;
    t.stock(B, 0, 0).await;
}

#[tokio::test]
async fn several_early_sales_at_different_estimates_are_fully_reconciled() {
    let t = Shops::open().await;
    t.buy(A, 1, 220).await;
    t.sell(B, 2).await;
    t.buy(A, 1, 570).await;
    t.sell(B, 2).await;
    let estimate = 2 * 220 + 2 * 570;
    t.profit(B, 4 * PRICE, estimate, 0, 0).await;
    t.buy(B, 3, 370).await;
    t.stock(B, -1, 0).await;
    t.buy(B, 2, 615).await;
    let difference = estimate - (3 * 370 + 615);
    t.profit(B, 4 * PRICE, estimate, difference, 0).await;
    t.sell(B, 1).await;
    t.profit(B, 5 * PRICE, estimate + 615, difference, 0).await;
    t.stock(B, 0, 0).await;
}

#[tokio::test]
async fn transfer_and_strict_sale_rejections_preserve_the_last_piece() {
    let t = Shops::open().await;
    t.buy(C, 1, 321).await;
    t.buy(A, 1, 654).await;
    let lines = json!([{"product_id":1,"qty":2}]);
    let sale = json!({"lines":lines,"paid_cents":2*PRICE});
    let transfer = json!({"lines":lines,"to_shop_id":B});
    let attempts = [(C, "/sales", sale), (A, "/transfers", transfer)];
    for (shop, path, body) in attempts {
        let answer = t
            .request(shop, path, body, &format!("rejected-{shop}"))
            .await;
        assert_eq!(answer.status, 409, "{answer:?}");
        assert_eq!(answer.body["error"], "not_enough_stock");
        assert_eq!(answer.body["detail"]["on_hand"], 1);
        t.stock(shop, 1, 0).await;
        t.profit(shop, 0, 0, 0, 0).await;
    }
    t.sell(A, 1).await;
    t.sell(C, 1).await;
    t.profit(A, PRICE, 654, 0, 0).await;
    t.profit(C, PRICE, 321, 0, 0).await;
}

#[tokio::test]
async fn a_transfer_keeps_its_cost_without_overwriting_a_newer_purchase_estimate() {
    let t = Shops::open().await;
    t.buy(A, 4, 640).await;
    let transfer = t.ship(A, B, 4).await;
    t.buy(C, 1, 770).await;
    t.count(B, transfer, 4).await;
    t.sell(A, 1).await;
    let stock = t.ok(0, "/products/1/stock", Value::Null).await;
    assert_eq!(for_shop(&stock, A)["unit_cost_cents"], 770);
    t.profit(A, PRICE, 770, 0, 0).await;
    t.sell(B, 1).await;
    t.profit(B, PRICE, 640, 0, 0).await;
    t.buy(A, 1, 810).await;
    t.profit(A, PRICE, 770, 770 - 810, 0).await;
}

#[tokio::test]
async fn void_while_goods_are_in_transit_then_count_and_sell_the_rest() {
    let t = Shops::open().await;
    let wrong = t.buy(A, 3, 355).await;
    t.buy(A, 3, 402).await;
    let transfer = t.ship(A, B, 3).await;
    t.count(B, transfer, 1).await;
    t.sell(B, 1).await;
    t.undo(wrong).await;
    t.count(B, transfer, 3).await;
    t.sell(B, 2).await;
    t.stock(A, 0, 0).await;
    t.stock(B, 0, 0).await;
    t.profit(A, 0, 0, 0, 0).await;
    t.profit(B, 3 * PRICE, 355 + 2 * 402, 355 - 402, 0).await;
}

#[tokio::test]
async fn a_transfer_increased_after_an_extra_count_carries_the_new_lot_cost() {
    let t = Shops::open().await;
    t.buy(A, 3, 125).await;
    let transfer = t.ship(A, B, 3).await;
    t.count(B, transfer, 5).await;
    t.sell(B, 4).await;
    t.buy(A, 5, 800).await;
    let path = format!("/transfers/{transfer}/correct");
    let body = json!({"lines":[{"product_id":1, "qty":5}]});
    t.ok(A, &path, body).await;
    t.stock(B, 1, 0).await;
    t.stock(A, 3, 0).await;
    t.sell(B, 1).await;
    t.profit(B, 5 * PRICE, 4 * 125 + 800, 125 - 800, 0).await;
    t.profit(A, 0, 0, 0, 0).await;
}

#[tokio::test]
async fn successive_counts_preserve_the_sender_lot_order_behind_local_stock() {
    let t = Shops::open().await;
    t.buy(B, 1, 720).await;
    t.buy(A, 2, 101).await;
    t.buy(A, 4, 243).await;
    let transfer = t.ship(A, B, 5).await;
    t.count(B, transfer, 3).await;
    t.sell(B, 2).await;
    t.profit(B, 2 * PRICE, 720 + 101, 0, 0).await;
    t.count(B, transfer, 5).await;
    t.sell(B, 2).await;
    t.profit(B, 4 * PRICE, 720 + 2 * 101 + 243, 0, 0).await;
    t.sell(B, 2).await;
    t.profit(B, 6 * PRICE, 720 + 2 * 101 + 3 * 243, 0, 0).await;
    t.stock(B, 0, 0).await;
    t.stock(A, 1, 0).await;
    t.sell(A, 1).await;
    t.profit(A, PRICE, 243, 0, 0).await;
}
