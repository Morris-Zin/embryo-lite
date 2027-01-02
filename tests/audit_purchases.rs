mod common;

use axum::Router;
use common::Database;
use common::lab::{Ask, Setup, id, send};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};

struct Shop {
    app: Router,
    owner: String,
    _db: Database,
}

impl Shop {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state);
        let setup = Setup::new(&app, &db);
        let owner = setup.login("owner", None).await;
        let shop = json!({"code":"A","name":"Shop A","sell_without_stock":false});
        setup.ok(&owner, "POST", "/shops", shop).await;
        let owner = setup.login("owner", Some(1)).await;
        let supplier = json!({"name":"Supplier A","phone":"091122333"});
        setup
            .ok(&owner, "POST", "/parties/suppliers", supplier)
            .await;
        for (code, units) in [("Ink", 3), ("Paper", 1), ("InkPack", 1)] {
            let product = json!({"code":code, "name":code, "sale_unit":"piece",
                "purchase_unit":"box", "units_per_purchase_unit":units});
            setup.ok(&owner, "POST", "/products", product).await;
        }
        let pack = json!({"base_product_id":1, "units":4});
        setup.ok(&owner, "PUT", "/products/3/link", pack).await;
        Self {
            app,
            owner,
            _db: db,
        }
    }

    async fn request(&self, key: &str, path: &str, body: Value, status: u16) -> Value {
        let ask = Ask {
            name: "audit purchase",
            who: 0,
            method: if body.is_null() { "GET" } else { "POST" },
            path: path.to_string(),
            body,
        };
        let answer = send(&self.app, &self.owner, key, &ask).await;
        assert_eq!(answer.status, status, "{ask:?}: {answer:?}");
        answer.body
    }

    async fn get(&self, path: &str) -> Value {
        self.request("read", path, Value::Null, 200).await
    }

    async fn post(&self, key: &str, path: &str, body: Value) -> Value {
        self.request(key, path, body, 200).await
    }

    async fn purchase(&self, purchase: i64) -> Value {
        self.get(&format!("/purchases/{purchase}")).await
    }

    async fn profit(&self) -> Value {
        self.get("/reports/profit").await["shops"][0].clone()
    }

    async fn ledger(&self, product: i64, qty: i64, value: i64) {
        let ledger = self.get(&format!("/products/{product}/ledger")).await;
        assert_eq!(ledger["closing_qty"], qty, "{ledger}");
        let total: i64 = ledger["moves"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["cost_cents"].as_i64().unwrap())
            .sum();
        assert_eq!(total, value, "{ledger}");
    }

    async fn balance(&self, due: i64, open: i64) {
        let debts = self.get("/reports/supplier-debts").await;
        let unpaid = self.get("/suppliers/1/unpaid").await;
        let returns = self.get("/suppliers/1/open-returns").await;
        for (rows, field, amount) in [
            (&debts, "due_cents", due),
            (&debts, "open_cents", open),
            (&unpaid, "due_cents", due),
            (&returns, "open_cents", open),
        ] {
            let total: i64 = rows
                .as_array()
                .unwrap_or_else(|| panic!("{rows}"))
                .iter()
                .map(|r| r[field].as_i64().unwrap())
                .sum();
            assert_eq!(total, amount, "{field}: {rows}");
        }
    }
}

fn paper(qty: i64, price: i64, paid: i64, freight: i64) -> Value {
    json!({"supplier_id":1, "paid_cents":paid, "freight_cents":freight,
        "lines":[{"product_id":2, "qty":qty, "unit_price_cents":price}]})
}

#[tokio::test]
async fn discounts_free_boxes_and_transport_are_allocated_once() {
    let s = Shop::open().await;
    let body = json!({"supplier_id":1, "freight_cents":110, "discount_cents":150, "paid_cents":751,
    "lines":[
        {"product_id":1, "qty":2, "unit_price_cents":510, "discount_cents":20},
        {"product_id":1, "qty":1, "foc":true},
        {"product_id":2, "qty":2, "unit_price_cents":250}
    ]});
    let preview = s.post("preview", "/purchases/preview", body.clone()).await;
    assert_eq!(s.get("/products/1").await["stock_here"], 0);
    let saved = s.post("buy", "/purchases", body.clone()).await;
    assert_eq!(s.post("buy", "/purchases", body).await, saved);
    let voucher = s.purchase(id(&saved)).await;
    for row in [&preview, &saved] {
        assert_eq!(row["goods_cents"], 2 * 510 - 20 + 2 * 250 - 150, "{row}");
        for (i, units, cost) in [(0, 6, 110), (1, 3, 110), (2, 2, 235)] {
            let line = &row["lines"][i];
            assert_eq!(line["stock_qty"], units, "{row}");
            assert_eq!(line["freight_cents"], 10 * units, "{row}");
            assert_eq!(line["landed_unit_cost_cents"], cost, "{row}");
        }
    }
    assert_eq!(voucher["lines"][0]["returnable_cents"], 900);
    assert_eq!(voucher["lines"][1]["returnable_cents"], 0);
    assert_eq!(voucher["lines"][2]["returnable_cents"], 450);
    s.ledger(1, 9, 900 + 90).await;
    s.ledger(2, 2, 450 + 20).await;
    s.balance(1350 - 751, 0).await;
    let profit = s.profit().await;
    assert_eq!(profit["net_profit_cents"], 0);
    assert_eq!(profit["paid_to_suppliers_cents"], 751);
    assert_eq!(profit["freight_paid_cents"], 110);

    let back = json!({"purchase_id":id(&saved), "lines":[
        {"purchase_line_id":id(&voucher["lines"][0]), "qty":1,"seen_returned_stock_qty":0},
        {"purchase_line_id":id(&voucher["lines"][1]), "qty":1,"seen_returned_stock_qty":0}
    ]});
    let returned = s.post("back", "/purchase-returns", back).await;
    let half_in_whole_kyat = (9 / 2) * 100;
    assert_eq!(returned["total_cents"], half_in_whole_kyat);
    s.ledger(1, 3, 330).await;
    s.balance(599 - half_in_whole_kyat, 0).await;
    assert_eq!(
        s.profit().await["supplier_returns_cents"],
        half_in_whole_kyat - 6 * 110
    );
    let last = json!({"purchase_id":id(&saved), "lines":[
        {"purchase_line_id":id(&voucher["lines"][0]), "qty":1,"seen_returned_stock_qty":3}
    ]});
    let final_return = s.post("remaining", "/purchase-returns", last).await;
    assert_eq!(final_return["total_cents"], 900 - half_in_whole_kyat);
    s.ledger(1, 0, 0).await;
    s.balance(0, 900 - 599).await;
    assert_eq!(s.profit().await["net_profit_cents"], -90);
}

#[tokio::test]
async fn mixed_packs_sell_the_last_cent_of_manually_assigned_freight() {
    let s = Shop::open().await;
    let body = json!({"supplier_id":1, "freight_cents":42,
    "lines":[
        {"product_id":1, "qty":2, "unit_price_cents":300, "freight_cents":12},
        {"product_id":3, "qty":2, "unit_price_cents":450, "freight_cents":30}
    ]});
    let saved = s.post("buy", "/purchases", body).await;
    assert_eq!(saved["goods_cents"], 1500);
    assert_eq!(saved["lines"][0]["freight_cents"], 12);
    assert_eq!(saved["lines"][1]["freight_cents"], 30);
    s.ledger(1, 2 * 3 + 2 * 4, 1542).await;
    assert_eq!(s.get("/products/3").await["stock_here"], 3);
    let sale = json!({"paid_cents":3500, "lines":[
        {"product_id":3, "qty":3, "unit_price_cents":1000},
        {"product_id":1, "qty":2, "unit_price_cents":250}
    ]});
    s.post("sell", "/sales", sale).await;
    s.ledger(1, 0, 0).await;
    let profit = s.profit().await;
    assert_eq!(profit["cost_of_goods_cents"], 1542);
    assert_eq!(profit["net_profit_cents"], 3500 - 1542);
    assert_eq!(profit["freight_paid_cents"], 42);
}

#[tokio::test]
async fn linked_supplier_credit_uses_its_own_purchase_first_also_for_cost() {
    let s = Shop::open().await;
    let first = id(&s.post("first", "/purchases", paper(2, 200, 300, 20)).await);
    let second = id(&s.post("second", "/purchases", paper(4, 300, 1000, 0)).await);
    let line = id(&s.purchase(second).await["lines"][0]);
    let back = json!({"purchase_id":second,"received_cents":350,"lines":[
        {"purchase_line_id":line,"qty":2,"seen_returned_stock_qty":0}
    ]});
    let saved = s.post("back", "/purchase-returns", back.clone()).await;
    let path = format!("/purchase-returns/{}", id(&saved));
    let returned = s.get(&path).await;
    assert_eq!(returned["total_cents"], 600);
    assert_eq!(returned["lines"][0]["cost_cents"], 2 * 300);
    assert_eq!(returned["credited_cents"], 250);
    assert_eq!(s.purchase(second).await["credited_cents"], 200);
    assert_eq!(s.purchase(first).await["credited_cents"], 50);
    s.balance(50, 0).await;
    // The older two at 210 stay, and two at 300.
    s.ledger(2, 4, 2 * 210 + 2 * 300).await;
    let stale = s.request("stale", "/purchase-returns", back, 409).await;
    assert_eq!(stale["error"], "returned_changed");
    let profit = s.profit().await;
    assert_eq!(profit["received_from_suppliers_cents"], 350);
    assert_eq!(profit["supplier_returns_cents"], 0);
    assert_eq!(profit["net_profit_cents"], 0);
    let void = json!({"reason":"wrong delivery"});
    let blocked = s
        .request(
            "try",
            &format!("/purchases/{second}/void"),
            void.clone(),
            409,
        )
        .await;
    assert_eq!(blocked["error"], "purchase_has_returns");
    s.post("undo", &format!("{path}/void"), void).await;
    s.balance(300, 0).await;
    s.ledger(2, 6, 1620).await;
    let profit = s.profit().await;
    assert_eq!(profit["net_profit_cents"], 0);
    assert_eq!(profit["received_from_suppliers_cents"], 0);
}

#[tokio::test]
async fn replacing_a_purchase_after_a_sale_reprices_only_the_cost_correction() {
    let s = Shop::open().await;
    let original = id(&s.post("buy", "/purchases", paper(3, 200, 200, 15)).await);
    let pay = format!("/purchases/{original}/payments");
    let payment = json!({"amount_cents":150, "seen_due_cents":400});
    let paid = s.post("pay", &pay, payment.clone()).await;
    assert_eq!(s.post("pay", &pay, payment.clone()).await, paid);
    assert_eq!(
        s.request("stale", &pay, payment, 409).await["error"],
        "due_changed"
    );
    s.balance(250, 0).await;
    let sell = json!({"paid_cents":800,"lines":[{"product_id":2,"qty":2,"unit_price_cents":400}]});
    s.post("sell", "/sales", sell).await;
    let replacement = json!({"supplier_id":1,"replaces_id":original, "reason":"rate and transport",
        "freight_cents":30,"lines":[{"product_id":2,"qty":3,"unit_price_cents":250}]});
    let fixed = s.post("correct", "/purchases", replacement).await;
    s.balance(750 - 350, 0).await;
    assert_eq!(s.purchase(id(&fixed)).await["paid_cents"], 350);
    let profit = s.profit().await;
    assert_eq!(profit["cost_of_goods_cents"], 410);
    assert_eq!(profit["cost_corrections_cents"], 410 - 520);
    assert_eq!(profit["net_profit_cents"], 800 - 520);
    assert_eq!(profit["freight_paid_cents"], 30);
    assert_eq!(profit["paid_to_suppliers_cents"], 350);
    s.ledger(2, 1, 780 - 410).await;
    let sell = json!({"paid_cents":400,"lines":[{"product_id":2,"qty":1,"unit_price_cents":400}]});
    s.post("last", "/sales", sell).await;
    let profit = s.profit().await;
    assert_eq!(profit["cost_of_goods_cents"], 410 + 260);
    assert_eq!(profit["net_profit_cents"], 1200 - 780);
    assert_eq!(s.get("/products/2").await["stock_here"], 0);
}

#[tokio::test]
async fn return_of_every_piece_reconciles_to_goods_only() {
    let s = Shop::open().await;
    for (n, price) in [1000, 1001, 2, 1_000_000_007].into_iter().enumerate() {
        let body = json!({"supplier_id":1,"freight_cents":7,
            "lines":[{"product_id":1,"qty":1,"unit_price_cents":price}]});
        let buy = id(&s.post(&format!("buy{n}"), "/purchases", body).await);
        let line = id(&s.purchase(buy).await["lines"][0]);
        let mut credited = 0;
        for piece in 0..3 {
            let request = json!({"purchase_id":buy, "lines":[
                {"purchase_line_id":line,"qty":1,"unit":"sale","seen_returned_stock_qty":piece}
            ]});
            let key = format!("return{n}-{piece}");
            let result = s.post(&key, "/purchase-returns", request.clone()).await;
            assert_eq!(s.post(&key, "/purchase-returns", request).await, result);
            let value = result["total_cents"].as_i64().unwrap();
            credited += value;
            let quantum = if price % 100 == 0 { 100 } else { 1 };
            assert_eq!(value % quantum, 0);
            assert!((3 * credited - price * (piece + 1)).abs() < 3 * quantum);
            let saved = s.purchase(buy).await;
            assert_eq!(saved["lines"][0]["returnable_cents"], price - credited);
            assert_eq!(saved["lines"][0]["returned_stock_qty"], piece + 1);
        }
        assert_eq!(credited, price);
        s.ledger(1, 0, 0).await;
        assert_eq!(
            s.profit().await["supplier_returns_cents"],
            -7 * (n as i64 + 1)
        );
    }
}

#[tokio::test]
async fn open_credit_goes_to_next_unpaid_invoice_and_reappears_after_undo() {
    let s = Shop::open().await;
    s.post("buy", "/purchases", paper(3, 170, 510, 0)).await;
    let free_return = json!({"supplier_id":1, "received_cents":30,
        "lines":[{"product_id":2, "qty":2, "unit_price_cents":130}]});
    let saved = s.post("back", "/purchase-returns", free_return).await;
    let path = format!("/purchase-returns/{}", id(&saved));
    s.balance(0, 230).await;
    let second = s.post("future", "/purchases", paper(2, 100, 50, 0)).await;
    s.balance(0, 80).await;
    assert_eq!(s.purchase(id(&second)).await["credited_cents"], 150);
    let receive = format!("{path}/receive");
    let stale = json!({"amount_cents":80,"seen_open_cents":230});
    assert_eq!(
        s.request("money", &receive, stale, 409).await["error"],
        "due_changed"
    );
    let money = json!({"amount_cents":80,"seen_open_cents":80});
    s.post("money", &receive, money).await;
    s.balance(0, 0).await;
    let profit = s.profit().await;
    assert_eq!(profit["supplier_returns_cents"], 260 - 340);
    assert_eq!(profit["received_from_suppliers_cents"], 110);
    let undo = json!({"reason":"duplicate invoice"});
    s.post(
        "void-buy",
        &format!("/purchases/{}/void", id(&second)),
        undo.clone(),
    )
    .await;
    s.balance(0, 150).await;
    let refund = &s.get(&path).await["refunds"];
    let later = refund
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["amount_cents"] == 80)
        .unwrap();
    s.post(
        "void-refund",
        &format!("/supplier-refunds/{}/void", id(later)),
        undo,
    )
    .await;
    s.balance(0, 230).await;
    let profit = s.profit().await;
    assert_eq!(profit["received_from_suppliers_cents"], 30);
    assert_eq!(profit["net_profit_cents"], -80);
    s.ledger(2, 1, 170).await;
}

#[tokio::test]
async fn agreed_price_on_loose_pieces_does_not_change_remaining_box_price() {
    let s = Shop::open().await;
    let body = json!({"supplier_id":1, "freight_cents":6,
        "lines":[{"product_id":1,"qty":2,"unit_price_cents":300}]});
    let buy = id(&s.post("buy", "/purchases", body).await);
    let line = id(&s.purchase(buy).await["lines"][0]);
    let agreed = json!({"purchase_id":buy, "lines":[
        {"purchase_line_id":line,"qty":2,"unit":"sale","unit_price_cents":70,"seen_returned_stock_qty":0}
    ]});
    let first = s.post("loose", "/purchase-returns", agreed).await;
    assert_eq!(first["total_cents"], 140);
    let sealed = json!({"purchase_id":buy, "lines":[
        {"purchase_line_id":line,"qty":1,"seen_returned_stock_qty":2}
    ]});
    let second = s.post("box", "/purchase-returns", sealed).await;
    assert_eq!(second["total_cents"], 300);
    let last = json!({"purchase_id":buy, "lines":[
        {"purchase_line_id":line,"qty":1,"unit":"sale","seen_returned_stock_qty":5}
    ]});
    let third = s.post("last", "/purchase-returns", last).await;
    assert_eq!(third["total_cents"], 100);
    s.balance(0, 540).await;
    s.ledger(1, 0, 0).await;
    assert_eq!(s.profit().await["supplier_returns_cents"], 540 - 606);

    let undo = format!("/purchase-returns/{}/void", id(&first));
    s.post(
        "void",
        &undo,
        json!({"reason":"supplier paid regular price"}),
    )
    .await;
    s.balance(0, 400).await;
    s.ledger(1, 2, 202).await;
    let final_two = json!({"purchase_id":buy, "lines":[
        {"purchase_line_id":line,"qty":2,"unit":"sale","seen_returned_stock_qty":4}
    ]});
    let corrected = s.post("again", "/purchase-returns", final_two).await;
    assert_eq!(corrected["total_cents"], 200);
    s.balance(0, 600).await;
    s.ledger(1, 0, 0).await;
    assert_eq!(s.profit().await["supplier_returns_cents"], -6);
}

#[tokio::test]
async fn preview_conserves_every_cent_of_freight_for_asymmetric_purchase_units() {
    let s = Shop::open().await;
    for boxes in [1, 5, 11] {
        for sheets in [1, 4, 13] {
            for freight in [0, 1, 7, 101, 25_001] {
                let body = json!({"supplier_id":1,"freight_cents":freight,
                    "lines":[{"product_id":1,"qty":boxes,"unit_price_cents":319},
                             {"product_id":2,"qty":sheets,"unit_price_cents":271}]});
                let key = format!("p-{boxes}-{sheets}-{freight}");
                let preview = s.post(&key, "/purchases/preview", body).await;
                let total_units = boxes * 3 + sheets;
                let mut allocated = 0;
                for (i, units, cost) in [(0, boxes * 3, boxes * 319), (1, sheets, sheets * 271)] {
                    let line = &preview["lines"][i];
                    let charge = line["freight_cents"].as_i64().unwrap();
                    allocated += charge;
                    assert!(
                        (charge * total_units - freight * units).abs() < total_units,
                        "{preview}"
                    );
                    assert_eq!(line["unit_freight_cents"], charge / units);
                    assert_eq!(line["landed_unit_cost_cents"], (cost + charge) / units);
                }
                assert_eq!(allocated, freight);
                assert_eq!(preview["goods_cents"], boxes * 319 + sheets * 271);
            }
        }
    }
    assert_eq!(s.get("/purchases").await, json!([]));
    s.balance(0, 0).await;
    s.ledger(1, 0, 0).await;
    s.ledger(2, 0, 0).await;
}
