//! Reconcile each till payment with the goods and profit left after every part comes back.
mod common;

use common::{
    Database,
    lab::{Setup, id},
};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};

// With two paid lines we can price *every* legal split and choose the closest
// to the exact proportions. On a tie the first line gets the extra coin.
fn best_split([a, b]: [i64; 2], discount: i64) -> [i64; 2] {
    let coin = if [a, b, discount].iter().all(|v| v % 100 == 0) {
        100
    } else {
        1
    };
    let first = (0..=discount / coin)
        .rev()
        .map(|n| n * coin)
        .filter(|x| *x <= a && discount - x <= b)
        .min_by_key(|x| (x * b - (discount - x) * a).abs())
        .unwrap();
    [first, discount - first]
}

// Spread coins over pieces one at a time, saving fractional coins for later.
fn refunds(value: i64, pieces: i64) -> Vec<i64> {
    let coin = if value % 100 == 0 { 100 } else { 1 };
    let mut pending = 0;
    (0..pieces)
        .map(|_| {
            pending += value / coin;
            let give = pending / pieces;
            pending -= give * pieces;
            give * coin
        })
        .collect()
}

#[tokio::test]
async fn two_discounted_lines_and_a_gift_reconcile_at_each_refund() {
    let db = Database::new();
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "long-password")
        .await
        .unwrap();
    let app = router(state);
    let setup = Setup::new(&app, &db);
    let owner = setup.login("owner", None).await;
    let shop = id(&setup
        .ok(
            &owner,
            "POST",
            "/shops",
            json!({"code":"A","name":"Shop A"}),
        )
        .await);
    let user = setup.login("owner", Some(shop)).await;
    let get = async |path: &str| setup.ok(&user, "GET", path, Value::Null).await;
    let post = async |path: &str, body: Value| setup.ok(&user, "POST", path, body).await;
    let supplier = id(&post(
        "/parties/suppliers",
        json!({"name":"Supplier A","phone":"1"}),
    )
    .await);
    let mut products = Vec::new();
    let mut bought = Vec::new();
    let rates = [11, 17, 3];
    for (code, cost) in ["A", "B", "C"].into_iter().zip(rates) {
        let product=id(&post("/products",json!({"code":code,"name":format!("Product {code}"),"sale_unit":"piece","prices":{"1":700}})).await);
        products.push(product);
        bought.push(json!({"product_id":product,"qty":6,"unit_price_cents":cost}));
    }
    post("/purchases", json!({"supplier_id":supplier,"lines":bought})).await;
    let mut sold = 0;
    let mut cost = 0;
    let mut cases = 0;
    for coin in [1, 100] {
        for a in [1, 2, 3, 5] {
            for b in [1, 2, 3, 5] {
                let amounts = [(7 * a - 1) * coin, (7 * b - 1) * coin];
                let subtotal = amounts.iter().sum::<i64>();
                for discount in [coin, 3 * coin, subtotal - coin, subtotal] {
                    let [da, db] = best_split(amounts, discount);
                    let total = subtotal - discount;
                    let mut left = [amounts[0] - da, amounts[1] - db, 0];
                    let qty = [a, b, 1];
                    let sale=id(&post("/sales",json!({"discount_cents":discount,"paid_cents":total,
                        "lines":[
                            {"product_id":products[0],"qty":a,"unit_price_cents":7*coin,"discount_cents":coin},
                            {"product_id":products[1],"qty":b,"unit_price_cents":7*coin,"discount_cents":coin},
                            {"product_id":products[2],"qty":1,"foc":true}
                        ]})).await);
                    let path = format!("/sales/{sale}");
                    let report = get("/reports/sales-profit?limit=1").await;
                    let voucher = &report["vouchers"][0];
                    assert_eq!(id(voucher), sale);
                    assert_eq!(voucher["total_cents"], total);
                    for (i, share) in [da, db, 0].into_iter().enumerate() {
                        let line = &voucher["lines"][i];
                        assert_eq!(line["voucher_discount_cents"], share, "sale {sale}: {line}");
                        assert_eq!(line["cost_cents"], qty[i] * rates[i]);
                        assert_eq!(line["gross_profit_cents"], left[i] - qty[i] * rates[i]);
                    }
                    cases += 1;
                    sold += total;
                    let mut on_sale = a * rates[0] + b * rates[1] + rates[2];
                    cost += on_sale;
                    let mut detail = get(&path).await;
                    for i in [1, 2, 0] {
                        for (prior, amount) in refunds(left[i], qty[i]).into_iter().enumerate() {
                            let line = &detail["lines"][i];
                            assert_eq!(line["refundable_cents"], left[i]);
                            let back=post("/returns",json!({"sale_id":sale,"seen_refund_cents":amount,
                                "lines":[{"sale_line_id":id(line),"qty":1,"seen_returned_qty":prior}]})).await;
                            assert_eq!(back["refund_cents"], amount);
                            assert_eq!(back["total_cents"], amount);
                            left[i] -= amount;
                            on_sale -= rates[i];
                            let net = left.iter().sum::<i64>();
                            detail = get(&path).await;
                            assert_eq!(detail["returned_cents"], total - net);
                            assert_eq!(detail["lines"][i]["refundable_cents"], left[i]);
                            let profit = get("/reports/profit").await;
                            let shop = &profit["shops"][0];
                            assert_eq!(shop["net_received_cents"], net);
                            assert_eq!(shop["cost_of_goods_cents"], on_sale);
                            assert_eq!(shop["net_profit_cents"], net - on_sale);
                        }
                    }
                    assert_eq!(left, [0; 3]);
                }
            }
        }
    }
    for product in products {
        assert_eq!(
            get(&format!("/products/{product}/stock")).await[0]["qty"],
            6
        );
    }
    let report = get("/reports/sales-profit").await;
    let totals = &report["totals"];
    assert_eq!(totals["vouchers"], cases);
    assert_eq!(totals["total_cents"], sold);
    assert_eq!(totals["returns_cents"], sold);
    assert_eq!(totals["cost_cents"], cost);
    assert_eq!(totals["returned_cost_cents"], cost);
    assert_eq!(totals["gross_profit_after_returns_cents"], 0);
    // The page boundary must not change the period totals.
    let first = report["vouchers"].as_array().unwrap();
    assert_eq!(first.len(), 100);
    let last = id(first.last().unwrap());
    let rest = get(&format!("/reports/sales-profit?before_id={last}")).await;
    assert_eq!(rest["totals"], *totals);
    assert_eq!(rest["vouchers"].as_array().unwrap().len(), cases - 100);
}
