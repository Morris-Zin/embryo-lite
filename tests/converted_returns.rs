mod common;

use axum::Router;
use common::Database;
use common::lab::{Setup, id};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};

struct Shop {
    app: Router,
    db: Database,
}

impl Shop {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        Self {
            app: router(state),
            db,
        }
    }

    async fn setup(&self) -> (Setup<'_>, String) {
        let t = Setup::new(&self.app, &self.db);
        let owner = t.login("owner", None).await;
        t.ok(
            &owner,
            "POST",
            "/shops",
            json!({"code":"A","name":"Shop A","sell_without_stock":false}),
        )
        .await;
        let owner = t.login("owner", Some(1)).await;
        t.ok(
            &owner,
            "POST",
            "/parties/suppliers",
            json!({"name":"Supplier A","phone":"1"}),
        )
        .await;
        for code in ["Blue", "Pack", "Green"] {
            let product = json!({"code":code, "name":code, "sale_unit":"piece"});
            t.ok(&owner, "POST", "/products", product).await;
        }
        (t, owner)
    }
}

async fn buy(t: &Setup<'_>, owner: &str, product: i64, qty: i64, price: i64) -> (i64, i64) {
    let body = json!({"supplier_id":1,"lines":[{"product_id":product,"qty":qty,"unit_price_cents":price}]});
    let bought = t.ok(owner, "POST", "/purchases?show=true", body).await;
    (id(&bought), id(&bought["voucher"]["lines"][0]))
}

async fn link(t: &Setup<'_>, owner: &str, base: i64, units: i64) {
    t.ok(
        owner,
        "PUT",
        "/products/2/link",
        json!({"base_product_id":base,"units":units}),
    )
    .await;
}

async fn held(t: &Setup<'_>, owner: &str, product: i64, expected: i64) {
    let path = format!("/products/{product}");
    let product = t.ok(owner, "GET", &path, Value::Null).await;
    assert_eq!(product["stock_here"], expected, "{product}");
}

#[tokio::test]
async fn changed_pack_size_does_not_reprice_an_already_converted_purchase() {
    let shop = Shop::open().await;
    let (t, owner) = shop.setup().await;
    let (purchase, line) = buy(&t, &owner, 2, 2, 400).await;
    link(&t, &owner, 1, 4).await;
    held(&t, &owner, 1, 8).await;
    let first = json!({"purchase_id":purchase, "lines":[
        {"purchase_line_id":line,"qty":1,"unit_price_cents":300,"seen_returned_stock_qty":0}
    ]});
    t.ok(&owner, "POST", "/purchase-returns", first).await;
    held(&t, &owner, 1, 4).await;
    link(&t, &owner, 1, 2).await;
    let last = json!({"purchase_id":purchase, "lines":[
        {"purchase_line_id":line,"qty":1,"seen_returned_stock_qty":1}
    ]});
    let returned = t.ok(&owner, "POST", "/purchase-returns", last).await;
    assert_eq!(returned["total_cents"], 400);
    held(&t, &owner, 1, 0).await;
    let profit = t.ok(&owner, "GET", "/reports/profit", Value::Null).await;
    assert_eq!(profit["shops"][0]["supplier_returns_cents"], 300 - 400);
    let path = format!("/purchase-returns/{}/void", id(&returned));
    t.ok(&owner, "POST", &path, json!({"reason":"Sent one only"}))
        .await;
    held(&t, &owner, 1, 4).await;
}

#[tokio::test]
async fn changing_the_base_does_not_take_another_products_stock() {
    let shop = Shop::open().await;
    let (t, owner) = shop.setup().await;
    let (purchase, line) = buy(&t, &owner, 2, 2, 400).await;
    link(&t, &owner, 1, 4).await;
    buy(&t, &owner, 3, 5, 90).await;
    link(&t, &owner, 3, 2).await;
    let back = json!({"purchase_id":purchase, "lines":[
        {"purchase_line_id":line,"qty":1,"seen_returned_stock_qty":0}
    ]});
    t.ok(&owner, "POST", "/purchase-returns", back).await;
    held(&t, &owner, 3, 5).await;
    held(&t, &owner, 1, 4).await;
    let profit = t.ok(&owner, "GET", "/reports/profit", Value::Null).await;
    assert_eq!(profit["shops"][0]["supplier_returns_cents"], 0);
}

#[tokio::test]
async fn each_standalone_purchase_keeps_its_first_conversion_after_it_arrived() {
    let shop = Shop::open().await;
    let (t, owner) = shop.setup().await;
    let first = buy(&t, &owner, 2, 2, 400).await;
    link(&t, &owner, 1, 4).await;
    t.ok(&owner, "PUT", "/products/2/link", Value::Null).await;
    let second = buy(&t, &owner, 2, 2, 300).await;
    link(&t, &owner, 3, 3).await;
    for (purchase, line) in [second, first] {
        let back = json!({"purchase_id":purchase, "lines":[
            {"purchase_line_id":line,"qty":1,"seen_returned_stock_qty":0}
        ]});
        t.ok(&owner, "POST", "/purchase-returns", back).await;
    }
    held(&t, &owner, 3, 3).await;
    held(&t, &owner, 1, 4).await;
}

#[tokio::test]
async fn converted_goods_can_be_converted_again_under_their_original_base() {
    let shop = Shop::open().await;
    let (t, owner) = shop.setup().await;
    let (purchase, line) = buy(&t, &owner, 2, 2, 600).await;
    link(&t, &owner, 1, 4).await;
    link(&t, &owner, 3, 2).await;
    let twice = json!({"base_product_id":3,"units":3});
    t.ok(&owner, "PUT", "/products/1/link", twice).await;
    held(&t, &owner, 3, 2 * 4 * 3).await;
    let back = json!({"purchase_id":purchase, "lines":[
        {"purchase_line_id":line,"qty":1,"seen_returned_stock_qty":0}
    ]});
    t.ok(&owner, "POST", "/purchase-returns", back).await;
    held(&t, &owner, 3, 4 * 3).await;
    let profit = t.ok(&owner, "GET", "/reports/profit", Value::Null).await;
    assert_eq!(profit["shops"][0]["supplier_returns_cents"], 0);
}

#[test]
fn upgrade_records_the_conversion_known_at_the_time() {
    let db = Database::new();
    db.run(include_str!("old.sql"));
    let before = db.query(
        "SELECT id, linked_after_move, base_product_id, base_units FROM products
         WHERE base_product_id IS NOT NULL ORDER BY id",
        |row| [0, 1, 2, 3].map(|i| row.get::<_, i64>(i)),
    );
    assert!(!before.is_empty());
    db.disconnect();
    embryo_lite::upgrades::upgrade(&db.address).unwrap();
    let after = db.query(
        "SELECT product_id, linked_after_move, base_product_id, units FROM product_conversions
         ORDER BY product_id",
        |row| [0, 1, 2, 3].map(|i| row.get::<_, i64>(i)),
    );
    assert_eq!(before, after);
}
