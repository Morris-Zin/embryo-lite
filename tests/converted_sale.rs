mod common;

use common::Database;
use common::lab::{Setup, id};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};

enum Return {
    Sound,
    Broken,
    Correction,
    SoldOut,
}

async fn open() -> (Database, axum::Router) {
    let db = Database::new();
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "long-password")
        .await
        .unwrap();
    (db, router(state))
}

async fn stock_codes(s: &Setup<'_>) -> (String, String) {
    let owner = s.login("owner", None).await;
    s.ok(
        &owner,
        "POST",
        "/shops",
        json!({"code":"A", "name":"Shop A"}),
    )
    .await;
    let clerk = s.login("owner", Some(1)).await;
    for code in ["PACK", "PEN", "CUP", "PAD"] {
        let product = json!({"code":code,"name":code,"sale_unit":"pcs","prices":{"1":600}});
        s.ok(&owner, "POST", "/products", product).await;
    }
    let supplier = json!({"name":"Supplier A","phone":"0911111111"});
    s.ok(&owner, "POST", "/parties/suppliers", supplier).await;
    (owner, clerk)
}

async fn found_good(s: &Setup<'_>, clerk: &str) {
    let waiting = s.ok(clerk, "GET", "/broken", Value::Null).await;
    let path = format!("/broken/{}/check", id(&waiting[0]));
    let result = s
        .ok(clerk, "POST", &path, json!({"outcome":"good","qty":1}))
        .await;
    assert_eq!(result["left_qty"], 0);
}

async fn change_pack(returned: Return, new_base: i64) {
    for (original, current) in [(4, 2), (1, 3), (7, 7), (10_000, 1)] {
        converted(&returned, new_base, original, current).await;
    }
}

async fn converted(returned: &Return, new_base: i64, original: i64, current: i64) {
    let (db, app) = open().await;
    let s = Setup::new(&app, &db);
    let (owner, clerk) = stock_codes(&s).await;
    let bought = if matches!(returned, Return::SoldOut) {
        2
    } else {
        3
    };
    let purchase =
        json!({"supplier_id":1,"lines":[{"product_id":1,"qty":bought,"unit_price_cents":400}]});
    s.ok(&clerk, "POST", "/purchases", purchase).await;
    let order = json!({"lines":[{"product_id":1,"qty":2}],"paid_cents":1200});
    let sale = id(&s.ok(&clerk, "POST", "/sales", order).await);
    let invoice = s
        .ok(&clerk, "GET", &format!("/sales/{sale}"), Value::Null)
        .await;
    let line = id(&invoice["lines"][0]);
    let back = |broken: bool| {
        json!({"sale_id":sale,"seen_refund_cents":600,
        "lines":[{"sale_line_id":line,"qty":1,"seen_returned_qty":0,"broken":broken}]})
    };
    if matches!(returned, Return::Broken) {
        s.ok(&clerk, "POST", "/returns", back(true)).await;
    }
    let link = "/products/1/link";
    s.ok(
        &owner,
        "PUT",
        link,
        json!({"base_product_id":2,"units":original}),
    )
    .await;
    s.ok(
        &owner,
        "PUT",
        link,
        json!({"base_product_id":new_base,"units":current}),
    )
    .await;
    let stock = async |code: i64| {
        let path = format!("/products/{code}");
        s.ok(&clerk, "GET", &path, Value::Null).await["stock_here"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(
        (stock(2).await, stock(3).await),
        ((bought - 2) * original, 0)
    );
    match returned {
        Return::SoldOut => {
            // No stock moved between the two conversions. Each of the original
            // pieces now stands for three, regardless of the pack's new price or size.
            let pieces = json!({"base_product_id":3,"units":3});
            s.ok(&owner, "PUT", "/products/2/link", pieces).await;
            s.ok(&clerk, "POST", "/returns", back(false)).await;
        }
        Return::Broken => found_good(&s, &clerk).await,
        Return::Sound => {
            let refund = s.ok(&clerk, "POST", "/returns", back(false)).await;
            assert_eq!(refund["refund_cents"], 600);
        }
        Return::Correction => {
            let ask = json!({"sale_id":sale,"reason":"not_found","less":[
                {"sale_line_id":line,"qty":1,"seen_returned_qty":0}]});
            let correction = id(&s.ok(&clerk, "POST", "/corrections", ask).await);
            let path = format!("/corrections/{correction}/approve");
            let refund = s
                .ok(&clerk, "POST", &path, json!({"seen_refund_cents":600}))
                .await;
            assert_eq!(refund["refund_cents"], 600);
        }
    }
    let restored = match returned {
        Return::SoldOut => (original, original * 3),
        _ => (2 * original, 0),
    };
    assert_eq!((stock(2).await, stock(3).await), restored);
    let history = s
        .ok(&clerk, "GET", "/products/1/recent-sales", Value::Null)
        .await;
    assert_eq!(history[0]["sale_id"], sale);
    assert_eq!(history[0]["qty"], 2);
    assert_eq!(history[0]["unit_price_cents"], 600);
    let inventory = db.query("SELECT value_cents FROM stock WHERE qty > 0", |r| {
        r.get::<_, i64>(0)
    });
    assert_eq!(inventory, [(bought - 1) * 400]);
    let profit = s.ok(&owner, "GET", "/reports/profit", Value::Null).await;
    assert_eq!(profit["shops"][0]["net_profit_cents"], 200);
    if matches!(returned, Return::Correction) {
        let missing = "/not-found-goods";
        let list = s.ok(&clerk, "GET", missing, Value::Null).await;
        assert_eq!(list[0]["qty"], 1);
        // The stock to count is the original pieces that went back, even though
        // today's pack code now refers to cups.
        let count = json!({"shop_id":1,"product_id":2,"reason":"count","qty_change":-original});
        s.ok(&owner, "POST", "/stock-adjustments", count).await;
        assert_eq!(s.ok(&clerk, "GET", missing, Value::Null).await, json!([]));
    }
    assert_eq!(ops::check(&db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn linked_return_restores_four_pieces_after_the_pack_shrinks() {
    change_pack(Return::Sound, 2).await;
}

#[tokio::test]
async fn linked_return_goes_to_the_product_that_received_the_original_stock() {
    change_pack(Return::Sound, 3).await;
}

#[tokio::test]
async fn inspecting_goods_found_good_after_relink_restores_the_original_pieces() {
    change_pack(Return::Broken, 3).await;
}

#[tokio::test]
async fn sale_correction_uses_the_pack_that_applied_at_conversion() {
    change_pack(Return::Correction, 3).await;
}

#[tokio::test]
async fn a_sale_that_emptied_the_shelf_can_return_through_two_conversions() {
    change_pack(Return::SoldOut, 3).await;
}

fn check_stock(db: &Database, expected: (i64, i64, i64)) {
    let books = db.query(
        "SELECT product_id, qty, value_cents FROM stock WHERE qty <> 0 OR value_cents <> 0",
        |r| (r.get::<_, i64>(0), r.get::<_, i64>(1), r.get::<_, i64>(2)),
    );
    assert_eq!(books, [expected]);
    assert_eq!(ops::check(&db.address).unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn unlinked_broken_return_before_pack_resized() {
    let (db, app) = open().await;
    let s = Setup::new(&app, &db);
    let (owner, clerk) = stock_codes(&s).await;
    let purchase =
        json!({"supplier_id":1,"lines":[{"product_id":1,"qty":1,"unit_price_cents":409}]});
    s.ok(&clerk, "POST", "/purchases", purchase).await;
    let loose = json!({"lines":[{"product_id":1,"qty":1,"unit_price_cents":1000,"broken":true}]});
    s.ok(&clerk, "POST", "/returns", loose).await;
    for (base, units) in [(2, 4), (3, 2)] {
        let link = json!({"base_product_id":base,"units":units});
        s.ok(&owner, "PUT", "/products/1/link", link).await;
    }

    // The pack on the shelf and the one under inspection both held four pens.
    found_good(&s, &clerk).await;
    check_stock(&db, (2, 8, 818));
    let profit = s.ok(&owner, "GET", "/reports/profit", Value::Null).await;
    assert_eq!(profit["shops"][0]["net_profit_cents"], 409 - 1000);
}

#[tokio::test]
async fn base_with_prior_unrelated_link() {
    let (db, app) = open().await;
    let s = Setup::new(&app, &db);
    let (owner, clerk) = stock_codes(&s).await;
    let buy = async |product: i64, cost: i64| {
        let purchase = json!({"supplier_id":1,"lines":[{"product_id":product,"qty":1,"unit_price_cents":cost}]});
        s.ok(&clerk, "POST", "/purchases", purchase).await;
    };
    let link = async |product: i64, base: i64, units: i64| {
        let to = json!({"base_product_id":base,"units":units});
        s.ok(&owner, "PUT", &format!("/products/{product}/link"), to)
            .await;
    };
    buy(1, 409).await;
    let order = json!({"lines":[{"product_id":1,"qty":1}],"paid_cents":600});
    let sale = id(&s.ok(&clerk, "POST", "/sales", order).await);
    let invoice = s
        .ok(&clerk, "GET", &format!("/sales/{sale}"), Value::Null)
        .await;
    link(2, 4, 8).await;
    s.ok(&owner, "PUT", "/products/2/link", Value::Null).await;
    buy(2, 101).await;
    link(1, 2, 4).await;

    // One pack of four came back after code 2 stopped standing for eight pads.
    let back = json!({"sale_id":sale,"lines":[{"sale_line_id":id(&invoice["lines"][0]),"qty":1,"broken":true}]});
    s.ok(&clerk, "POST", "/returns", back).await;
    link(1, 4, 2).await;
    link(2, 3, 3).await;
    found_good(&s, &clerk).await;
    check_stock(&db, (3, (1 + 4) * 3, 101 + 409));
    let profit = s.ok(&owner, "GET", "/reports/profit", Value::Null).await;
    assert_eq!(profit["shops"][0]["net_profit_cents"], 0);
}

/// Once the pen stands alone again, each returned pack restores its original
/// number of pens, broken or not, regardless of how many cups a pen once held.
#[tokio::test]
async fn a_piece_that_stands_alone_again_keeps_what_comes_back() {
    for (pens, cups) in [(3, 2), (1, 5), (7, 1), (11, 11)] {
        for broken in [false, true] {
            return_after_unlink(pens, cups, broken).await;
        }
    }
}

async fn return_after_unlink(pens: i64, cups: i64, broken: bool) {
    let (db, app) = open().await;
    let s = Setup::new(&app, &db);
    let (owner, clerk) = stock_codes(&s).await;
    let purchase =
        json!({"supplier_id":1,"lines":[{"product_id":1,"qty":1,"unit_price_cents":600}]});
    s.ok(&clerk, "POST", "/purchases", purchase).await;
    let order = json!({"lines":[{"product_id":1,"qty":1}],"paid_cents":600});
    let sale = id(&s.ok(&clerk, "POST", "/sales", order).await);
    let invoice = s
        .ok(&clerk, "GET", &format!("/sales/{sale}"), Value::Null)
        .await;
    let back = json!({"sale_id":sale,"lines":[{"sale_line_id":id(&invoice["lines"][0]),
            "qty":1,"broken":broken}]});
    let to_pens = json!({"base_product_id":2,"units":pens});
    s.ok(&owner, "PUT", "/products/1/link", to_pens).await;
    if broken {
        s.ok(&clerk, "POST", "/returns", back.clone()).await;
    }
    let to_cups = json!({"base_product_id":3,"units":cups});
    // The pen can only become a pack while no code stands for pens.
    s.ok(&owner, "PUT", "/products/1/link", Value::Null).await;
    s.ok(&owner, "PUT", "/products/2/link", to_cups).await;
    s.ok(&owner, "PUT", "/products/2/link", Value::Null).await;
    let to_pens = json!({"base_product_id":2,"units":pens});
    s.ok(&owner, "PUT", "/products/1/link", to_pens).await;
    if broken {
        found_good(&s, &clerk).await;
    } else {
        s.ok(&clerk, "POST", "/returns", back).await;
    }
    check_stock(&db, (2, pens, 600));
    let sold = s
        .ok(&clerk, "GET", "/products/1/recent-sales", Value::Null)
        .await;
    assert_eq!(sold[0]["sale_id"], sale);
}
