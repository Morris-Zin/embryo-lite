//! Returns of sales made before the goods were entered.
mod common;

use common::{
    Database,
    lab::{Setup, id},
};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};

struct Shop {
    app: axum::Router,
    db: Database,
    user: String,
    next: std::cell::Cell<u64>,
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
        setup
            .ok(
                &owner,
                "POST",
                "/shops",
                json!({"code":"A","name":"Shop A","sell_without_stock":true}),
            )
            .await;
        let user = setup.login("owner", Some(1)).await;
        setup
            .ok(
                &user,
                "POST",
                "/products",
                json!({"code":"A","name":"Item A","sale_unit":"piece","prices":{"1":1000}}),
            )
            .await;
        setup
            .ok(
                &user,
                "POST",
                "/parties/suppliers",
                json!({"name":"Supplier A","phone":"1"}),
            )
            .await;
        Self {
            app,
            db,
            user,
            next: std::cell::Cell::new(0),
        }
    }

    async fn ok(&self, path: &str, body: Value) -> Value {
        let n = self.next.get();
        self.next.set(n + 1);
        let method = if body.is_null() { "GET" } else { "POST" };
        let ask = common::lab::Ask {
            name: "return",
            who: 0,
            method,
            path: path.to_owned(),
            body,
        };
        let reply = common::lab::send(&self.app, &self.user, &format!("early-{n}"), &ask).await;
        assert!(reply.worked(), "{path}: {reply:?}");
        reply.body
    }

    async fn buy(&self, qty: i64, cost: i64, freight: i64) -> i64 {
        id(&self
            .ok(
                "/purchases",
                json!({"supplier_id":1,"freight_cents":freight,
            "lines":[{"product_id":1,"qty":qty,"unit_price_cents":cost}]}),
            )
            .await)
    }

    async fn sell(&self, qty: i64) -> i64 {
        id(&self
            .ok(
                "/sales",
                json!({"paid_cents":qty*1000,"lines":[{"product_id":1,"qty":qty}]}),
            )
            .await)
    }

    async fn back(&self, sale: i64, qty: i64, broken: bool) {
        let line = &self.ok(&format!("/sales/{sale}"), Value::Null).await["lines"][0];
        let returned=self.ok("/returns",json!({"sale_id":sale,"lines":[
            {"sale_line_id":id(line),"qty":qty,"broken":broken,"seen_returned_qty":line["returned_qty"]}]})).await;
        assert_eq!(returned["refund_cents"], 1000 * qty);
    }

    async fn books(&self, qty: i64, cost: i64, net: i64) {
        let stock = self.db.query(
            "SELECT qty,value_cents FROM stock WHERE shop_id=1 AND product_id=1",
            |r| (r.get::<_, i64>(0), r.get::<_, i64>(1)),
        );
        let report = self.ok("/reports/profit", Value::Null).await;
        let actual = report["shops"][0]["net_profit_cents"].as_i64().unwrap();
        assert_eq!((stock[0], actual), ((qty, cost), net), "{report}");
        assert_eq!(ops::check(&self.db.address).unwrap(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn returned_after_the_missing_purchase_is_booked() {
    let s = Shop::open().await;
    let sale = s.sell(1).await;
    s.books(-1, 0, 1000).await;
    s.buy(1, 403, 0).await;
    s.books(0, 0, 597).await;
    s.back(sale, 1, false).await;
    s.books(1, 403, 0).await;
    s.sell(1).await;
    s.books(0, 0, 597).await;
}

#[tokio::test]
async fn replenishments_price_early_sales_in_order_even_when_the_second_comes_back_first() {
    let s = Shop::open().await;
    let a = s.sell(2).await;
    let b = s.sell(1).await;
    s.buy(2, 203, 1).await;
    s.buy(1, 410, 0).await;
    s.buy(1, 99, 0).await;
    s.back(b, 1, false).await;
    s.books(2, 509, 2000 - 407).await;
    s.back(a, 1, false).await;
    s.books(3, 712, 1000 - 204).await;
    s.back(a, 1, false).await;
    s.books(4, 916, 0).await;
}

#[tokio::test]
async fn a_cheaper_replacement_reverses_the_overestimate_too() {
    let s = Shop::open().await;
    s.buy(1, 600, 0).await;
    s.sell(1).await;
    let sale = s.sell(1).await;
    s.buy(1, 90, 0).await;
    s.back(sale, 1, false).await;
    s.books(1, 90, 400).await;
}

#[tokio::test]
async fn a_good_piece_checked_later_recovers_the_cost_of_replenishment() {
    let s = Shop::open().await;
    let sale = s.sell(2).await;
    s.buy(2, 403, 0).await;
    s.back(sale, 2, true).await;
    s.books(0, 0, -806).await;
    let line = id(&s.ok("/broken", Value::Null).await[0]);
    s.ok(
        &format!("/broken/{line}/check"),
        json!({"qty":1,"outcome":"good","note":"intact"}),
    )
    .await;
    s.books(1, 403, -403).await;
    s.ok(
        &format!("/broken/{line}/check"),
        json!({"qty":1,"outcome":"damaged","note":"split"}),
    )
    .await;
    s.books(1, 403, -403).await;
    let checked = s.ok("/broken/checked", Value::Null).await;
    let checked = checked.as_array().unwrap();
    assert_eq!(checked.len(), 2);
    for decision in checked {
        assert_eq!(decision["cost_cents"], 403);
    }
}

#[tokio::test]
async fn replay_after_an_unrelated_later_purchase_is_voided_keeps_the_return_cost() {
    let s = Shop::open().await;
    let sale = s.sell(1).await;
    s.buy(1, 320, 0).await;
    s.back(sale, 1, false).await;
    let wrong = s.buy(1, 970, 0).await;
    s.ok(
        &format!("/purchases/{wrong}/void"),
        json!({"reason":"duplicate"}),
    )
    .await;
    s.books(1, 320, 0).await;
}

#[tokio::test]
async fn a_return_before_any_delivery_cancels_the_shortage() {
    let s = Shop::open().await;
    let sale = s.sell(1).await;
    s.back(sale, 1, false).await;
    s.books(0, 0, 0).await;
    s.buy(1, 403, 0).await;
    s.books(1, 403, 0).await;
}

#[tokio::test]
async fn partial_refund_before_receipt_does_not_take_cost_away_from_the_last_piece() {
    let s = Shop::open().await;
    let sale = s.sell(2).await;
    s.back(sale, 1, false).await;
    s.books(-1, 0, 1000).await;
    s.buy(1, 403, 0).await;
    s.books(0, 0, 597).await;
    s.back(sale, 1, false).await;
    s.books(1, 403, 0).await;
}

#[tokio::test]
async fn same_sale_returned_between_deliveries_still_owns_all_the_cost() {
    let s = Shop::open().await;
    let sale = s.sell(3).await;
    s.buy(1, 400, 0).await;
    s.back(sale, 1, false).await;
    s.buy(1, 400, 0).await;
    s.back(sale, 2, false).await;
    s.books(2, 800, 0).await;
}

#[tokio::test]
async fn undo_the_replenishment_then_use_the_replacement_cost() {
    let s = Shop::open().await;
    let sale = s.sell(1).await;
    let wrong = s.buy(1, 999, 0).await;
    s.ok(
        &format!("/purchases/{wrong}/void"),
        json!({"reason":"wrong purchase"}),
    )
    .await;
    s.buy(1, 460, 0).await;
    s.back(sale, 1, false).await;
    s.books(1, 460, 0).await;
}

#[tokio::test]
async fn second_of_two_unfilled_sales_returns_first() {
    let s = Shop::open().await;
    let first = s.sell(1).await;
    let second = s.sell(1).await;
    s.back(second, 1, false).await;
    s.buy(1, 409, 0).await;
    s.back(first, 1, false).await;
    s.books(1, 409, 0).await;
}

#[tokio::test]
async fn inspecting_the_last_piece_first_cancels_its_own_shortage() {
    let s = Shop::open().await;
    let sale = s.sell(2).await;
    s.back(sale, 1, true).await;
    s.back(sale, 1, true).await;
    let list = s.ok("/broken", Value::Null).await;
    let found = async |i: usize| {
        s.ok(
            &format!("/broken/{}/check", id(&list[i])),
            json!({"qty":1,"outcome":"good"}),
        )
        .await
    };
    found(0).await;
    s.buy(1, 409, 0).await;
    found(1).await;
    s.books(1, 409, 0).await;
}

#[tokio::test]
async fn mixed_stock_and_provisional_costs_reconcile_on_the_last_return() {
    let s = Shop::open().await;
    s.buy(1, 302, 0).await;
    s.buy(1, 498, 0).await;
    let sale = s.sell(3).await;
    s.back(sale, 1, false).await;
    s.buy(1, 409, 0).await;
    s.back(sale, 2, false).await;
    s.books(3, 302 + 498 + 409, 0).await;
}

async fn sold_out_pack(broken: bool) {
    let s = Shop::open().await;
    let t = Setup::new(&s.app, &s.db);
    for code in ["B", "C"] {
        s.ok(
            "/products",
            json!({"code":code,"name":code,"sale_unit":"piece","prices":{"1":300}}),
        )
        .await;
    }
    let sale = s.sell(1).await;
    let link = async |base: i64, units: i64| {
        t.ok(
            &s.user,
            "PUT",
            "/products/1/link",
            json!({"base_product_id":base,"units":units}),
        )
        .await
    };
    link(2, 4).await;
    if broken {
        link(3, 2).await;
    }
    s.ok(
        "/purchases",
        json!({"supplier_id":1,"lines":[{"product_id":2,"qty":4,"unit_price_cents":109}]}),
    )
    .await;
    s.back(sale, 1, broken).await;
    if broken {
        let line = id(&s.ok("/broken", Value::Null).await[0]);
        s.ok(
            &format!("/broken/{line}/check"),
            json!({"qty":1,"outcome":"good"}),
        )
        .await;
    }
    let held = s.db.query(
        "SELECT product_id,qty,value_cents FROM stock WHERE qty<>0 OR value_cents<>0",
        |r| (r.get::<_, i64>(0), r.get::<_, i64>(1), r.get::<_, i64>(2)),
    );
    let profit = s.ok("/reports/profit", Value::Null).await;
    assert_eq!(held, vec![(2, 4, 436)]);
    assert_eq!(profit["shops"][0]["net_profit_cents"], 0);
    assert_eq!(ops::check(&s.db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_purchase_of_pieces_covers_a_sale_of_packs_before_linking() {
    sold_out_pack(false).await;
}

#[tokio::test]
async fn a_new_pack_size_does_not_redirect_the_late_cost_or_the_recovered_pieces() {
    sold_out_pack(true).await;
}

#[tokio::test]
async fn checked_in_another_shop_before_the_cost_is_known() {
    let s = Shop::open().await;
    let t = Setup::new(&s.app, &s.db);
    s.ok("/shops", json!({"code":"B","name":"Shop B"})).await;
    let b = t.login("owner", Some(2)).await;
    let sale = s.sell(1).await;
    s.back(sale, 1, true).await;
    let line = id(&s.ok("/broken", Value::Null).await[0]);
    t.ok(
        &b,
        "POST",
        &format!("/broken/{line}/check"),
        json!({"qty":1,"outcome":"good"}),
    )
    .await;
    s.buy(1, 409, 0).await;
    let price = s.ok("/broken/checked", Value::Null).await;
    let profit = s.ok("/reports/profit", Value::Null).await;
    let held =
        s.db.query("SELECT qty,value_cents FROM stock WHERE shop_id=2", |r| {
            (r.get::<_, i64>(0), r.get::<_, i64>(1))
        });
    assert_eq!(held, vec![(1, 409)]);
    assert_eq!(price[0]["cost_cents"], 409);
    assert_eq!(profit["shops"][0]["net_profit_cents"], -409);
    assert_eq!(profit["shops"][1]["net_profit_cents"], 409);
    assert_eq!(ops::check(&s.db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn one_return_includes_delivered_and_still_missing_pieces() {
    let s = Shop::open().await;
    let sale = s.sell(3).await;
    s.buy(1, 409, 0).await;
    s.back(sale, 3, false).await;
    s.books(1, 409, 0).await;
}

#[tokio::test]
async fn a_receipt_is_divided_once_even_when_there_is_stock_left() {
    let s = Shop::open().await;
    s.sell(7).await;
    let b = s.sell(3).await;
    s.buy(11, 1804, 8).await;
    // Eleven pieces cost 19852. The first seven cost 12633, the first ten
    // cost 18047. The second sale therefore cost 5414, the last piece 1805.
    s.back(b, 1, false).await;
    s.books(2, 1805 + 5414 / 3, 9000 - 18047 + 5414 / 3).await;
    s.back(b, 2, false).await;
    s.books(4, 1805 + 5414, 7000 - 12633).await;
}

#[tokio::test]
async fn replacing_an_estimate_does_not_move_a_cent_between_the_other_pieces() {
    let s = Shop::open().await;
    s.buy(4, 100, 2).await;
    s.sell(4).await;
    let sale = s.sell(4).await;
    s.back(sale, 2, true).await;
    let line = id(&s.ok("/broken", Value::Null).await[0]);
    for _ in 0..2 {
        s.ok(
            &format!("/broken/{line}/check"),
            json!({"qty":1,"outcome":"damaged"}),
        )
        .await;
    }
    // 402 / 4 assigns 100, 101, 100, 101. Replacing the first estimate
    // must leave the second one at 101 until that piece itself arrives.
    s.buy(1, 203, 0).await;
    let mut costs: Vec<_> = s
        .ok("/broken/checked", Value::Null)
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["cost_cents"].as_i64().unwrap())
        .collect();
    costs.sort();
    assert_eq!(costs, [101, 203]);
}

#[tokio::test]
async fn the_first_line_of_a_refund_can_supply_the_second() {
    let s = Shop::open().await;
    let t = Setup::new(&s.app, &s.db);
    s.ok("/shops", json!({"code":"B","name":"Shop B"})).await;
    let b = t.login("owner", Some(2)).await;
    s.buy(1, 101, 0).await;
    t.ok(
        &b,
        "POST",
        "/purchases",
        json!({"supplier_id":1,"lines":[{"product_id":1,"qty":1,"unit_price_cents":7}]}),
    )
    .await;
    let sale = id(&s
        .ok(
            "/sales",
            json!({"paid_cents":2000,"lines":[
                {"product_id":1,"qty":1}, {"product_id":1,"qty":1}
            ]}),
        )
        .await);
    let lines = &s.ok(&format!("/sales/{sale}"), Value::Null).await["lines"];
    s.ok(
        "/returns",
        json!({"sale_id":sale,"lines":[
            {"sale_line_id":id(&lines[0]),"qty":1,"seen_returned_qty":0},
            {"sale_line_id":id(&lines[1]),"qty":1,"seen_returned_qty":0}
        ]}),
    )
    .await;
    let report = s.ok("/reports/profit", Value::Null).await;
    let shop = &report["shops"][0];
    assert_eq!(shop["cost_of_goods_cents"], 108 - 202);
    assert_eq!(shop["cost_corrections_cents"], 7 - 101);
    s.books(1, 101, 0).await;
}

impl Shop {
    async fn recover_in_second_shop(&self, qty: i64) -> String {
        let t = Setup::new(&self.app, &self.db);
        self.ok(
            "/shops",
            json!({"code":"B","name":"Shop B","sell_without_stock":true}),
        )
        .await;
        let b = t.login("owner", Some(2)).await;
        let sale = self.sell(qty).await;
        self.back(sale, qty, true).await;
        let line = id(&self.ok("/broken", Value::Null).await[0]);
        t.ok(
            &b,
            "POST",
            &format!("/broken/{line}/check"),
            json!({"qty":qty,"outcome":"good"}),
        )
        .await;
        b
    }

    async fn other_code(&self) {
        self.ok(
            "/products",
            json!({"code":"B","name":"Item B","sale_unit":"piece","prices":{"1":300}}),
        )
        .await;
    }

    async fn pieces(&self, qty: i64, cost: i64) {
        self.ok(
            "/purchases",
            json!({"supplier_id":1,"lines":[{"product_id":2,"qty":qty,"unit_price_cents":cost}]}),
        )
        .await;
    }

    fn only_stock(&self, shop: i64, product: i64, qty: i64, cost: i64) {
        let held=self.db.query("SELECT shop_id, product_id, qty, value_cents FROM stock WHERE qty<>0 OR value_cents<>0",
            |r|(r.get::<_,i64>(0),r.get::<_,i64>(1),r.get::<_,i64>(2),r.get::<_,i64>(3)));
        assert_eq!(held, vec![(shop, product, qty, cost)]);
        assert_eq!(ops::check(&self.db.address).unwrap(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_piece_sent_home_before_pricing_recovers_the_cost_once() {
    let s = Shop::open().await;
    let b = s.recover_in_second_shop(2).await;
    let lines = json!([{"product_id":1,"qty":1}]);
    let t = Setup::new(&s.app, &s.db);
    let transfer = id(&t
        .ok(
            &b,
            "POST",
            "/transfers",
            json!({"to_shop_id":1,"lines":lines}),
        )
        .await);
    s.ok(
        &format!("/transfers/{transfer}/count"),
        json!({"lines":lines}),
    )
    .await;
    s.buy(1, 307, 0).await;
    s.only_stock(2, 1, 1, 307);
}

#[tokio::test]
async fn a_piece_sold_and_checked_good_twice_before_the_purchase() {
    let s = Shop::open().await;
    let b = s.recover_in_second_shop(2).await;
    let t = Setup::new(&s.app, &s.db);
    let sale = id(&t
        .ok(
            &b,
            "POST",
            "/sales",
            json!({"paid_cents":2000,"lines":[{"product_id":1,"qty":2}]}),
        )
        .await);
    let line = id(&t
        .ok(&b, "GET", &format!("/sales/{sale}"), Value::Null)
        .await["lines"][0]);
    t.ok(&b,"POST","/returns",json!({"sale_id":sale,"lines":[{"sale_line_id":line,"qty":1,"broken":true,"seen_returned_qty":0}]})).await;
    let line = id(&s.ok("/broken", Value::Null).await[0]);
    s.ok(
        &format!("/broken/{line}/check"),
        json!({"qty":1,"outcome":"good"}),
    )
    .await;
    s.buy(1, 307, 0).await;
    let report = s.ok("/reports/profit", Value::Null).await;
    let net: i64 = report["shops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["net_profit_cents"].as_i64().unwrap())
        .sum();
    assert_eq!(net, 1000 - 307);
    assert_eq!(ops::check(&s.db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_good_pack_recovered_in_another_shop_is_priced_after_conversion() {
    let s = Shop::open().await;
    s.other_code().await;
    s.recover_in_second_shop(1).await;
    let t = Setup::new(&s.app, &s.db);
    t.ok(
        &s.user,
        "PUT",
        "/products/1/link",
        json!({"base_product_id":2,"units":4}),
    )
    .await;
    s.pieces(4, 103).await;
    s.only_stock(2, 2, 4, 412);
    let report = s.ok("/reports/profit", Value::Null).await;
    assert_eq!(report["shops"][0]["net_profit_cents"], -412);
    assert_eq!(report["shops"][1]["net_profit_cents"], 412);
}

/// The second code never had a recovery of its own. It only got one along with the first.
#[tokio::test]
async fn a_good_pack_recovered_in_another_shop_is_priced_after_two_conversions() {
    let s = Shop::open().await;
    s.other_code().await;
    s.ok(
        "/products",
        json!({"code":"C","name":"Item C","sale_unit":"piece","prices":{"1":100}}),
    )
    .await;
    s.recover_in_second_shop(1).await;
    let t = Setup::new(&s.app, &s.db);
    let link = |base: i64, units: i64| json!({"base_product_id":base,"units":units});
    t.ok(&s.user, "PUT", "/products/1/link", link(2, 4)).await;
    t.ok(&s.user, "PUT", "/products/1/link", Value::Null).await;
    t.ok(&s.user, "PUT", "/products/2/link", link(3, 3)).await;
    s.ok(
        "/purchases",
        json!({"supplier_id":1,"lines":[{"product_id":3,"qty":12,"unit_price_cents":103}]}),
    )
    .await;
    s.only_stock(2, 3, 12, 1236);
}

async fn unlink_before_return(before: bool, again: bool) {
    let s = Shop::open().await;
    s.other_code().await;
    let t = Setup::new(&s.app, &s.db);
    let sale = s.sell(if !before && !again { 2 } else { 1 }).await;
    t.ok(
        &s.user,
        "PUT",
        "/products/1/link",
        json!({"base_product_id":2,"units":4}),
    )
    .await;
    if !before && !again {
        s.pieces(4, 103).await;
        s.pieces(4, 105).await;
    }
    t.ok(&s.user, "PUT", "/products/1/link", Value::Null).await;
    if again {
        t.ok(
            &s.user,
            "PUT",
            "/products/2/link",
            json!({"base_product_id":1,"units":3}),
        )
        .await;
        s.buy(12, 103, 0).await;
    }
    s.back(sale, 1, false).await;
    if before {
        s.pieces(4, 103).await;
    }
    if again {
        s.only_stock(1, 1, 12, 1236);
    } else {
        s.only_stock(1, 2, 4, 412);
    }
    let report = s.ok("/reports/profit", Value::Null).await;
    assert_eq!(
        report["shops"][0]["net_profit_cents"],
        if before || again { 0 } else { 1000 - 420 }
    );
}

#[tokio::test]
async fn a_cancelled_pack_stays_with_its_shortage_after_unlink() {
    unlink_before_return(true, false).await;
}

#[tokio::test]
async fn unlinking_does_not_average_two_deliveries_of_a_missing_pack() {
    unlink_before_return(false, false).await;
}

#[tokio::test]
async fn the_stock_code_can_be_the_original_code_again_after_two_conversions() {
    unlink_before_return(false, true).await;
}

async fn resold_before_conversion(qty: i64) {
    let s = Shop::open().await;
    s.other_code().await;
    let b = s.recover_in_second_shop(qty).await;
    let t = Setup::new(&s.app, &s.db);
    let resale = t
        .ok(
            &b,
            "POST",
            "/sales",
            json!({"paid_cents":1000,"lines":[{"product_id":1,"qty":1}]}),
        )
        .await;
    t.ok(
        &s.user,
        "PUT",
        "/products/1/link",
        json!({"base_product_id":2,"units":4}),
    )
    .await;
    s.pieces(4 * qty, 103).await;
    if qty == 2 {
        s.only_stock(2, 2, 4, 412);
    }
    assert_eq!(ops::check(&s.db.address).unwrap(), Vec::<String>::new());
    let report = s.ok("/reports/profit", Value::Null).await;
    let net: i64 = report["shops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["net_profit_cents"].as_i64().unwrap())
        .sum();
    assert_eq!(net, 1000 - 412);
    let detail = t
        .ok(&b, "GET", &format!("/sales/{}", id(&resale)), Value::Null)
        .await;
    let line = id(&detail["lines"][0]);
    t.ok(
        &b,
        "POST",
        "/returns",
        json!({"sale_id":id(&resale),"lines":[
            {"sale_line_id":line,"qty":1,"seen_returned_qty":0}
        ]}),
    )
    .await;
    s.only_stock(2, 2, 4 * qty, 412 * qty);
    let report = s.ok("/reports/profit", Value::Null).await;
    let net: i64 = report["shops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["net_profit_cents"].as_i64().unwrap())
        .sum();
    assert_eq!(net, 0);
}

#[tokio::test]
async fn a_partly_sold_recovery_carries_only_the_unsold_pieces_through_conversion() {
    resold_before_conversion(2).await;
}

#[tokio::test]
async fn a_sale_before_conversion_can_return_at_the_cost_entered_later() {
    resold_before_conversion(1).await;
}

async fn resold_and_refunded_before_delivery(link_before_refund: bool) {
    let s = Shop::open().await;
    s.other_code().await;
    let b = s.recover_in_second_shop(1).await;
    let t = Setup::new(&s.app, &s.db);
    let sale = id(&t
        .ok(
            &b,
            "POST",
            "/sales",
            json!({"paid_cents":1000,"lines":[{"product_id":1,"qty":1}]}),
        )
        .await);
    let line = id(&t
        .ok(&b, "GET", &format!("/sales/{sale}"), Value::Null)
        .await["lines"][0]);
    let link = async || {
        t.ok(
            &s.user,
            "PUT",
            "/products/1/link",
            json!({"base_product_id":2,"units":4}),
        )
        .await;
    };
    if link_before_refund {
        link().await;
    }
    t.ok(
        &b,
        "POST",
        "/returns",
        json!({"sale_id":sale,"lines":[{"sale_line_id":line,"qty":1,"seen_returned_qty":0}]}),
    )
    .await;
    if !link_before_refund {
        link().await;
    }
    s.pieces(4, 103).await;
    s.only_stock(2, 2, 4, 412);
    let report = s.ok("/reports/profit", Value::Null).await;
    assert_eq!(report["shops"][0]["net_profit_cents"], -412);
    assert_eq!(report["shops"][1]["net_profit_cents"], 412);
}

#[tokio::test]
async fn the_second_sale_was_refunded_before_conversion_and_delivery() {
    resold_and_refunded_before_delivery(false).await;
}

#[tokio::test]
async fn the_second_sale_was_refunded_between_conversion_and_delivery() {
    resold_and_refunded_before_delivery(true).await;
}

#[tokio::test]
async fn recovered_goods_reached_a_third_shop_before_conversion() {
    let s = Shop::open().await;
    s.other_code().await;
    let b = s.recover_in_second_shop(1).await;
    s.ok("/shops", json!({"code":"C","name":"Shop C"})).await;
    let t = Setup::new(&s.app, &s.db);
    let lines = json!([{"product_id":1,"qty":1}]);
    let tr = id(&t
        .ok(
            &b,
            "POST",
            "/transfers",
            json!({"to_shop_id":3,"lines":lines}),
        )
        .await);
    let c = t.login("owner", Some(3)).await;
    t.ok(
        &c,
        "POST",
        &format!("/transfers/{tr}/count"),
        json!({"lines":lines}),
    )
    .await;
    t.ok(
        &s.user,
        "PUT",
        "/products/1/link",
        json!({"base_product_id":2,"units":4}),
    )
    .await;
    s.pieces(4, 103).await;
    s.only_stock(3, 2, 4, 412);
    let report = s.ok("/reports/profit", Value::Null).await;
    assert_eq!(report["shops"][0]["net_profit_cents"], -412);
    assert_eq!(report["shops"][1]["net_profit_cents"], 412);
    assert_eq!(report["shops"][2]["net_profit_cents"], 0);
}

#[tokio::test]
async fn converting_a_shortage_uses_the_lot_just_converted_in_an_earlier_shop() {
    let s = Shop::open().await;
    s.other_code().await;
    s.ok(
        "/shops",
        json!({"code":"B","name":"Shop B","sell_without_stock":true}),
    )
    .await;
    s.buy(1, 103, 0).await;
    s.pieces(1, 409).await;
    let t = Setup::new(&s.app, &s.db);
    let b = t.login("owner", Some(2)).await;
    t.ok(
        &b,
        "POST",
        "/sales",
        json!({"paid_cents":1000,"lines":[{"product_id":1,"qty":1}]}),
    )
    .await;
    t.ok(
        &s.user,
        "PUT",
        "/products/1/link",
        json!({"base_product_id":2,"units":4}),
    )
    .await;
    // Convert in shop order. Shop A's pack has just supplied the latest
    // four-piece lot at 103, so the shortage is still one pack worth 103.
    let held = s.db.query(
        "SELECT shop_id,qty,value_cents FROM stock WHERE product_id=2 ORDER BY shop_id",
        |r| (r.get::<_, i64>(0), r.get::<_, i64>(1), r.get::<_, i64>(2)),
    );
    assert_eq!(held, [(1, 5, 512), (2, -4, -103)]);
    assert_eq!(ops::check(&s.db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_loose_return_checked_elsewhere_does_not_freeze_a_voided_price() {
    let s = Shop::open().await;
    let t = Setup::new(&s.app, &s.db);
    s.ok("/shops", json!({"code":"B","name":"Shop B"})).await;
    let b = t.login("owner", Some(2)).await;
    let purchase = s.buy(2, 100, 1).await;
    let detail = s.ok(&format!("/purchases/{purchase}"), Value::Null).await;
    let back = json!({"purchase_id":purchase, "lines":[
        {"purchase_line_id":id(&detail["lines"][0]), "qty":1, "seen_returned_stock_qty":0}
    ]});
    let supplier = id(&s.ok("/purchase-returns", back).await);
    let reason = json!({"reason":"Entered by mistake"});
    s.ok(
        &format!("/purchase-returns/{supplier}/void"),
        reason.clone(),
    )
    .await;

    // Without a sale there is no cost due from the shop that took these back.
    let broken = json!({"lines":[{"product_id":1,"qty":4,"unit_price_cents":100,"broken":true}]});
    t.ok(&b, "POST", "/returns", broken).await;
    let line = id(&s.ok("/broken", Value::Null).await[0]);
    let path = format!("/broken/{line}/check");
    let pair = json!({"qty":2,"outcome":"good"});
    s.ok(&path, pair.clone()).await;
    t.ok(&b, "POST", &path, pair).await;
    let stock = || {
        s.db.query(
            "SELECT qty,value_cents FROM stock WHERE product_id=1 ORDER BY shop_id",
            |r| (r.get::<_, i64>(0), r.get::<_, i64>(1)),
        )
    };
    assert_eq!(stock(), [(4, 402), (2, 201)]);

    // The only rate left is the one piece brought back from the supplier
    // at 100. Each pair is worth 200, including the second inspection.
    s.ok(&format!("/purchases/{purchase}/void"), reason).await;
    assert_eq!(stock(), [(2, 200), (2, 200)]);
    assert!(ops::check(&s.db.address).unwrap().is_empty());
}

/// Two of three packs sold here are found good in shop B, one of them never entered here. The
/// newest cost of a piece then rests on that lot, and the lot on what the missing pack costs.
#[tokio::test(flavor = "multi_thread")]
async fn a_purchase_can_be_undone_when_the_newest_cost_rests_on_recovered_packs() {
    let shop = Shop::open().await;
    let setup = Setup::new(&shop.app, &shop.db);
    let owner = setup.login("owner", None).await;
    let b = json!({"code":"B","name":"Shop B","sell_without_stock":true});
    setup.ok(&owner, "POST", "/shops", b).await;
    let pack = json!({"code":"P","name":"Pack P","sale_unit":"pack","prices":{"1":4000}});
    setup.ok(&owner, "POST", "/products", pack).await;
    let other = setup.login("owner", Some(2)).await;
    let buy = |product: i64, qty: i64, cost: i64| json!({"supplier_id":1,"lines":[{"product_id":product,"qty":qty,"unit_price_cents":cost}]});
    let sell = |qty: i64| json!({"paid_cents":qty*4000,"lines":[{"product_id":2,"qty":qty}]});
    let back = |sale: i64, line: i64, qty: i64, broken: bool| {
        json!({"sale_id":sale,"lines":[
            {"sale_line_id":line,"qty":qty,"broken":broken,"seen_returned_qty":0}]})
    };
    shop.ok("/purchases", buy(1, 1, 20_400)).await;
    shop.ok("/purchases", buy(2, 1, 81_600)).await;
    setup.ok(&other, "POST", "/sales", sell(3)).await;
    setup.ok(&other, "POST", "/sales", sell(5)).await;
    let purchase = buy(2, 4, 187_200);
    setup.ok(&other, "POST", "/purchases", purchase).await;
    let sale = id(&shop.ok("/sales", sell(3)).await);
    let line = |sale: i64| {
        let sql = format!("SELECT id FROM sale_lines WHERE sale_id = {sale}");
        shop.db.query(&sql, |row| row.get::<_, i64>(0))[0]
    };
    shop.ok("/returns", back(sale, line(sale), 2, true)).await;
    let broken = shop.db.query("SELECT id FROM sale_return_lines", |row| {
        row.get::<_, i64>(0)
    })[0];
    let good = json!({"qty":2,"outcome":"good","note":""});
    let check = format!("/broken/{broken}/check");
    setup.ok(&other, "POST", &check, good).await;
    setup.ok(&other, "POST", "/sales", sell(3)).await;
    let purchase = buy(2, 3, 139_200);
    setup.ok(&other, "POST", "/purchases", purchase).await;
    let wrong = setup
        .ok(&other, "POST", "/purchases", buy(1, 5, 32_400))
        .await;
    let link = json!({"base_product_id":1,"units":4});
    setup.ok(&owner, "PUT", "/products/2/link", link).await;
    let second = back(2, line(2), 2, false);
    setup.ok(&other, "POST", "/returns", second).await;
    let path = format!("/purchases/{}/void", id(&wrong));
    let reason = json!({"reason":"wrong goods"});
    setup.ok(&other, "POST", &path, reason).await;
    // What `embryo-lite check` and every upgrade look at.
    assert_eq!(ops::check(&shop.db.address).unwrap(), Vec::<String>::new());
}
