mod common;

use common::Database;
use common::lab::{Setup, id};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};

async fn undo_refund(linked: bool, cash: i64, later_payment: i64, expected: [i64; 2]) {
    let db = Database::new();
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "long-password")
        .await
        .unwrap();
    let app = router(state);
    let setup = Setup::new(&app, &db);
    let owner = setup.login("owner", None).await;
    let shop = json!({"code":"A","name":"Shop A"});
    setup.ok(&owner, "POST", "/shops", shop).await;
    let owner = setup.login("owner", Some(1)).await;
    let supplier = json!({"name":"Supplier A","phone":"091122333"});
    setup
        .ok(&owner, "POST", "/parties/suppliers", supplier)
        .await;
    let product = json!({"code":"Ink", "name":"Ink", "sale_unit":"piece"});
    setup.ok(&owner, "POST", "/products", product).await;

    let buy = json!({"supplier_id":1, "paid_cents":0,
        "lines":[{"product_id":1, "qty":2, "unit_price_cents":200}]});
    let first = id(&setup.ok(&owner, "POST", "/purchases", buy.clone()).await);
    let second = id(&setup.ok(&owner, "POST", "/purchases", buy).await);
    let newest = format!("/purchases/{second}");
    let back = if linked {
        let purchase = setup.ok(&owner, "GET", &newest, Value::Null).await;
        let line = id(&purchase["lines"][0]);
        json!({"purchase_id":second, "received_cents":cash,
            "lines":[{"purchase_line_id":line,"qty":1,"seen_returned_stock_qty":0}]})
    } else {
        json!({"supplier_id":1, "received_cents":cash,
            "lines":[{"product_id":1,"qty":1,"unit_price_cents":200}]})
    };
    let saved = setup.ok(&owner, "POST", "/purchase-returns", back).await;
    let path = format!("/purchase-returns/{}", id(&saved));
    let returned = setup.ok(&owner, "GET", &path, Value::Null).await;
    assert_eq!(returned["credited_cents"], 200 - cash);
    if later_payment > 0 {
        let pay = json!({"amount_cents":later_payment,"seen_due_cents":400 - (200 - cash)});
        setup
            .ok(&owner, "POST", &format!("{newest}/payments"), pay)
            .await;
    }
    let refund = id(&returned["refunds"][0]);
    let undo = format!("/supplier-refunds/{refund}/void");
    setup
        .ok(&owner, "POST", &undo, json!({"reason":"no cash came"}))
        .await;

    let returned = setup.ok(&owner, "GET", &path, Value::Null).await;
    assert_eq!(returned["received_cents"], 0);
    assert_eq!(returned["credited_cents"], 200);
    assert_eq!(returned["open_cents"], 0);
    for (purchase, credit, paid) in [
        (first, expected[0], 0),
        (second, expected[1], later_payment),
    ] {
        let path = format!("/purchases/{purchase}");
        let voucher = setup.ok(&owner, "GET", &path, Value::Null).await;
        assert_eq!(voucher["credited_cents"], credit, "{path}");
        assert_eq!(voucher["due_cents"], 400 - credit - paid);
    }
}

#[tokio::test]
async fn voiding_a_refund_credits_the_linked_purchase_first() {
    undo_refund(true, 200, 0, [0, 200]).await;
}

#[tokio::test]
async fn voiding_a_partial_refund_only_spills_the_excess_to_older_debts() {
    undo_refund(true, 150, 310, [110, 90]).await;
}

#[tokio::test]
async fn voiding_an_unlinked_refund_keeps_oldest_first() {
    undo_refund(false, 200, 0, [200, 0]).await;
}
