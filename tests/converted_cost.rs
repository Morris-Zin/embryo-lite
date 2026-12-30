mod common;

use common::Database;
use common::lab::{Setup, id};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};

async fn setup_shop(setup: &Setup<'_>) -> String {
    let owner = setup.login("owner", None).await;
    let shop = json!({"code":"A", "name":"Shop A"});
    setup.ok(&owner, "POST", "/shops", shop).await;
    let owner = setup.login("owner", Some(1)).await;
    let supplier = json!({"name":"Supplier A","phone":"091122333"});
    setup
        .ok(&owner, "POST", "/parties/suppliers", supplier)
        .await;
    for name in ["Pen", "Pack"] {
        let product = json!({"code":name, "name":name, "sale_unit":"unit"});
        setup.ok(&owner, "POST", "/products", product).await;
    }
    owner
}

async fn link(setup: &Setup<'_>, owner: &str, pieces: i64) {
    let body = json!({"base_product_id":1, "units":pieces});
    setup.ok(owner, "PUT", "/products/2/link", body).await;
}

async fn check_cost(setup: &Setup<'_>, owner: &str, product: i64, goods: i64, freight: i64) {
    let path = format!("/products/{product}/cost");
    let single = setup.ok(owner, "GET", &path, Value::Null).await;
    let list = setup.ok(owner, "GET", "/price-list", Value::Null).await;
    let listed = list["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| id(row) == product)
        .unwrap();
    assert_eq!(listed["cost"], single["cost"]);
    assert_eq!(single["cost"]["total_cents"], goods + freight, "{path}");
    assert_eq!(single["cost"]["purchase_cents"], goods);
    assert_eq!(single["cost"]["transport_cents"], freight);
}

#[tokio::test]
async fn resizing_a_pack_does_not_change_the_cost_of_pieces_already_received() {
    let db = Database::new();
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "long-password")
        .await
        .unwrap();
    let app = router(state);
    let setup = Setup::new(&app, &db);
    let owner = setup_shop(&setup).await;
    let buy = json!({"supplier_id":1,"lines":[{"product_id":2,"qty":2,"unit_price_cents":400}]});
    let bought = setup.ok(&owner, "POST", "/purchases", buy).await;
    link(&setup, &owner, 4).await;
    check_cost(&setup, &owner, 1, 100, 0).await;
    link(&setup, &owner, 2).await;
    let stock = setup.ok(&owner, "GET", "/products/1", Value::Null).await;
    assert_eq!(stock["stock_here"], 8);
    check_cost(&setup, &owner, 1, 100, 0).await;
    check_cost(&setup, &owner, 2, 200, 0).await;

    let path = format!("/purchases/{}", id(&bought));
    let voucher = setup.ok(&owner, "GET", &path, Value::Null).await;
    let recent = setup
        .ok(&owner, "GET", "/products/2/recent-purchases", Value::Null)
        .await;
    assert_eq!(voucher["lines"][0]["landed_unit_cost_cents"], 400);
    assert_eq!(recent[0]["landed_unit_cost_cents"], 400);
    setup
        .ok(&owner, "PUT", "/products/2/link", Value::Null)
        .await;
    check_cost(&setup, &owner, 2, 400, 0).await;
}

#[tokio::test]
async fn mixed_purchase_uses_the_conversion_after_that_purchase_for_discount_and_freight() {
    let db = Database::new();
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "long-password")
        .await
        .unwrap();
    let app = router(state);
    let setup = Setup::new(&app, &db);
    let owner = setup_shop(&setup).await;
    let old = json!({"supplier_id":1,"lines":[{"product_id":2,"qty":1,"unit_price_cents":600}]});
    setup.ok(&owner, "POST", "/purchases", old).await;
    link(&setup, &owner, 3).await;
    setup
        .ok(&owner, "PUT", "/products/2/link", Value::Null)
        .await;

    let buy = json!({"supplier_id":1,"discount_cents":100,"freight_cents":100,"lines":[
        {"product_id":1,"qty":2,"unit_price_cents":110,"discount_cents":20},
        {"product_id":2,"qty":2,"unit_price_cents":400}
    ]});
    setup.ok(&owner, "POST", "/purchases", buy).await;
    link(&setup, &owner, 4).await;
    link(&setup, &owner, 2).await;
    let pieces = 2 + 2 * 4;
    let goods = (2 * 110 - 20 + 2 * 400 - 100) / pieces;
    check_cost(&setup, &owner, 1, goods, 100 / pieces).await;
    check_cost(&setup, &owner, 2, 2 * goods, 200 / pieces).await;
}

async fn convert_twice(already_packed: bool) {
    let db = Database::new();
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "long-password")
        .await
        .unwrap();
    let app = router(state);
    let setup = Setup::new(&app, &db);
    let owner = setup_shop(&setup).await;
    let product = json!({"code":"Piece","name":"Piece","sale_unit":"unit"});
    setup.ok(&owner, "POST", "/products", product).await;
    if already_packed {
        link(&setup, &owner, 4).await;
    }
    let buy = json!({"supplier_id":1,"freight_cents":120,
        "lines":[{"product_id":2,"qty":2,"unit_price_cents":600}]});
    setup.ok(&owner, "POST", "/purchases", buy).await;
    if !already_packed {
        link(&setup, &owner, 4).await;
    }

    // New packs contain two pieces. Each of the eight units already in
    // stock has become three pieces, so that receipt paid for 24 pieces.
    for (code, units) in [(2, 2), (1, 3)] {
        let body = json!({"base_product_id":3,"units":units});
        setup
            .ok(&owner, "PUT", &format!("/products/{code}/link"), body)
            .await;
    }
    let pieces = 2 * 4 * 3;
    let books = db.query(
        "SELECT product_id, qty, value_cents FROM stock WHERE qty <> 0",
        |r| (r.get::<_, i64>(0), r.get::<_, i64>(1), r.get::<_, i64>(2)),
    );
    assert_eq!(books, [(3, pieces, 1200 + 120)]);
    for (code, units) in [(3, 1), (1, 3), (2, 2)] {
        check_cost(
            &setup,
            &owner,
            code,
            1200 * units / pieces,
            120 * units / pieces,
        )
        .await;
    }
}

#[tokio::test]
async fn price_list_follows_both_conversions_of_a_standalone_purchase() {
    convert_twice(false).await;
}

#[tokio::test]
async fn price_list_follows_the_original_pieces_of_a_purchase_made_in_packs() {
    convert_twice(true).await;
}
