mod common;

use axum::Router;
use common::Database;
use common::lab::{Answer, Ask, Setup, id, send};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};

const PRICE: i64 = 417;
const COST: i64 = 117;

struct Books {
    app: Router,
    db: Database,
    owner: String,
    a: String,
    b: String,
    buyer: i64,
    item: i64,
}

struct Day {
    sales: i64,
    returns: i64,
    units_kept: i64,
    received: i64,
    refunded: i64,
    due_today: i64,
    drawer: i64,
}

fn amounts(row: &Value, fields: &[(&str, i64)]) {
    for &(field, expected) in fields {
        assert_eq!(row[field], expected, "{field} in {row}");
    }
}

impl Books {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state);
        let s = Setup::new(&app, &db);
        let owner = s.login("owner", None).await;
        for code in ["A", "B"] {
            let shop = json!({"code":code, "name":format!("Shop {code}"), "history_days":4,
                "takes_all_payments":code == "B"});
            s.ok(&owner, "POST", "/shops", shop).await;
        }
        let a = s.login("owner", Some(1)).await;
        let b = s.login("owner", Some(2)).await;
        let product = json!({"code":"T", "name":"Tea", "sale_unit":"pcs", "prices":{"1":PRICE}});
        let item = id(&s.ok(&owner, "POST", "/products", product).await);
        let customer = json!({"name":"Buyer A", "phone":"0911111111", "credit_limit_cents":1});
        let buyer = id(&s.ok(&owner, "POST", "/parties/customers", customer).await);
        for shop in [1, 2] {
            let opening = json!({"shop_id":shop, "product_id":item, "qty_change":100,
                "reason":"opening", "unit_cost_cents":COST});
            s.ok(&owner, "POST", "/stock-adjustments", opening).await;
        }
        Self {
            app,
            db,
            owner,
            a,
            b,
            buyer,
            item,
        }
    }

    async fn get(&self, who: &str, path: &str) -> Value {
        Setup::new(&self.app, &self.db)
            .ok(who, "GET", path, Value::Null)
            .await
    }

    async fn attempt(&self, who: &str, key: &str, path: &str, body: Value) -> Answer {
        let ask = Ask {
            name: "audit",
            who: 0,
            method: "POST",
            path: path.to_owned(),
            body,
        };
        send(&self.app, who, key, &ask).await
    }

    async fn post(&self, who: &str, key: &str, path: &str, body: Value) -> Value {
        let reply = self.attempt(who, key, path, body).await;
        assert!(reply.worked(), "{key} {path}: {reply:?}");
        reply.body
    }

    async fn denied(&self, key: &str, path: &str, body: Value, error: &str) {
        let reply = self.attempt(&self.a, key, path, body).await;
        assert_eq!(reply.body["error"], error, "{key}: {reply:?}");
    }

    async fn debt(&self, shop: i64, date: &str, amount: i64) -> i64 {
        let debt = json!({"shop_id":shop,"debts":[{"customer_id":self.buyer,
            "number":date,"date":date,"due_cents":amount}]});
        let saved = self.post(&self.owner, date, "/old-debts", debt).await;
        saved["ids"][0].as_i64().unwrap()
    }

    async fn sale(&self, voucher: i64) -> Value {
        self.get(&self.owner, &format!("/sales/{voucher}")).await
    }

    async fn day(&self, shop: i64, day: Day) {
        let net = day.sales - day.returns;
        let money = day.received - day.refunded;
        let cost = day.units_kept * COST;
        let report = |path: &str| format!("/{path}?shop_id={shop}");
        let today = self.get(&self.owner, &report("reports/today")).await;
        amounts(
            &today,
            &[
                ("sales_cents", day.sales),
                ("returns_cents", day.returns),
                ("net_sales_cents", net),
                ("received_cents", day.received),
                ("refunded_cents", day.refunded),
                ("net_received_cents", money),
                ("due_from_today_cents", day.due_today),
            ],
        );
        let drawer = self.get(&self.owner, &report("cash-day")).await;
        amounts(&drawer, &[("expected_cents", day.drawer)]);
        let earnings = self.get(&self.owner, &report("reports/profit")).await;
        amounts(
            &earnings["shops"][0],
            &[
                ("net_sales_cents", net),
                ("cost_of_goods_cents", cost),
                ("gross_profit_cents", net - cost),
                ("net_received_cents", money),
            ],
        );
        let sales = self.get(&self.owner, &report("reports/sales-profit")).await;
        amounts(
            &sales["totals"],
            &[
                ("total_cents", day.sales),
                ("due_cents", day.due_today),
                ("returns_cents", day.returns),
                ("gross_profit_after_returns_cents", net - cost),
            ],
        );
        assert_eq!(ops::check(&self.db.address).unwrap(), Vec::<String>::new());
    }
}

async fn discounted_credit_sale(net: i64, cumulative: [i64; 3]) {
    let s = Books::open().await;
    let old = s.debt(1, "2021-01-02", 250).await;
    let subtotal = 3 * PRICE - 120;
    let discount = subtotal - net;
    let body = json!({"customer_id":s.buyer, "paid_cents":201, "due_cents":net-201,
        "discount_cents":discount,"lines":[{"product_id":s.item,"qty":3,"discount_cents":120}]});
    let sale = s.post(&s.a, "sale", "/sales", body).await;
    amounts(
        &sale,
        &[
            ("subtotal_cents", subtotal),
            ("discount_cents", discount),
            ("total_cents", net),
        ],
    );
    let voucher = id(&sale);
    let line = &s.sale(voucher).await["lines"][0];
    amounts(
        line,
        &[
            ("amount_cents", subtotal),
            ("voucher_discount_cents", discount),
            ("refundable_cents", net),
        ],
    );
    let due_path = format!("/customers/{}/due", s.buyer);
    let mut due = 250 + net - 201;
    let mut credited = 0;
    let mut returned = 0;
    for (seen, value) in (0..3).zip(cumulative) {
        let amount = value - returned;
        let refund = (amount - due).max(0);
        let mut back = json!({"sale_id":voucher,"seen_refund_cents":refund,
            "lines":[{"sale_line_id":id(line),"qty":1,"seen_returned_qty":seen}]});
        if seen == 2 {
            back["seen_refund_cents"] = json!(refund - 1);
            s.denied("stale-refund", "/returns", back.clone(), "refund_changed")
                .await;
            back["seen_refund_cents"] = json!(refund);
        }
        let key = format!("back-{seen}");
        let saved = s.post(&s.a, &key, "/returns", back.clone()).await;
        amounts(&saved, &[("total_cents", amount), ("refund_cents", refund)]);
        assert_eq!(s.post(&s.a, &key, "/returns", back.clone()).await, saved);
        if seen == 0 {
            amounts(
                &saved["credits"][0],
                &[("sale_id", old), ("amount_cents", 250)],
            );
            amounts(
                &saved["credits"][1],
                &[("sale_id", voucher), ("amount_cents", amount - 250)],
            );
            s.denied("stale-quantity", "/returns", back, "returned_changed")
                .await;
            let path = format!("/customers/{}/receipts", s.buyer);
            let pay = json!({"seen_due_cents":due-amount,"amount_cents":177});
            s.post(&s.a, "paid-later", &path, pay).await;
            due -= 177;
        }
        credited += amount - refund;
        due -= amount - refund;
        returned = value;
        amounts(&s.get(&s.a, &due_path).await, &[("due_cents", due)]);
        let detail = s.sale(voucher).await;
        amounts(
            &detail,
            &[
                ("due_cents", due),
                ("returned_cents", value),
                ("credited_cents", credited - 250),
                ("paid_cents", 378),
            ],
        );
        amounts(
            &detail["lines"][0],
            &[
                ("returned_qty", seen + 1),
                ("refundable_cents", net - value),
            ],
        );
    }
    amounts(
        &s.sale(old).await,
        &[("due_cents", 0), ("credited_cents", 250)],
    );
    s.day(
        1,
        Day {
            sales: net,
            returns: net,
            units_kept: 0,
            received: 378,
            refunded: 128,
            due_today: 0,
            drawer: 250,
        },
    )
    .await;
}

#[tokio::test]
async fn returning_three_pieces_of_a_1001_cent_sale_clears_old_debt_then_refunds() {
    discounted_credit_sale(1001, [333, 667, 1001]).await;
}

#[tokio::test]
async fn whole_kyat_rounding_leaves_the_remaining_kyat_for_the_last_piece() {
    discounted_credit_sale(1000, [300, 600, 1000]).await;
}

#[tokio::test]
async fn one_receipt_clears_both_shops_oldest_first_and_void_restores_each_debt() {
    let s = Books::open().await;
    let old_b = s.debt(2, "2021-01-02", 333).await;
    let old_a = s.debt(1, "2021-01-01", 255).await;
    let purchase = |qty: i64, paid: i64| {
        json!({"customer_id":s.buyer,
        "paid_cents":paid,"due_cents":qty*PRICE-paid,"lines":[{"product_id":s.item,"qty":qty}]})
    };
    let new_a = id(&s.post(&s.a, "a-sale", "/sales", purchase(2, 101)).await);
    let new_b = id(&s.post(&s.b, "b-sale", "/sales", purchase(1, 0)).await);
    let path = format!("/customers/{}/receipts", s.buyer);
    let pay = json!({"seen_due_cents":1738,"amount_cents":788});
    let unpaid = format!("/customers/{}/unpaid", s.buyer);
    let owing = "/parties/customers?owing=true";
    for (who, expected) in [(&s.a, 988), (&s.b, 750), (&s.owner, 1738)] {
        let list = s.get(who, owing).await;
        amounts(&list[0], &[("due_cents", expected)]);
    }
    assert_eq!(s.get(&s.a, &unpaid).await.as_array().unwrap().len(), 2);
    assert_eq!(s.get(&s.b, &unpaid).await.as_array().unwrap().len(), 4);
    s.denied("local", &path, pay.clone(), "due_changed").await;
    let paid = s.post(&s.b, "both", &path, pay.clone()).await;
    amounts(&paid, &[("due_cents", 950)]);
    let parts = paid["sales"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    for (part, (sale, amount, left)) in
        parts
            .iter()
            .zip([(old_a, 255, 0), (old_b, 333, 0), (new_a, 200, 533)])
    {
        amounts(
            part,
            &[
                ("sale_id", sale),
                ("amount_cents", amount),
                ("due_cents", left),
            ],
        );
    }
    amounts(
        &s.sale(new_a).await,
        &[("paid_cents", 301), ("due_cents", 533)],
    );
    amounts(
        &s.sale(new_b).await,
        &[("paid_cents", 0), ("due_cents", 417)],
    );
    let balances = s.get(&s.owner, "/reports/debts").await;
    let mut due: Vec<_> = balances
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["due_cents"].as_i64().unwrap())
        .collect();
    due.sort();
    assert_eq!(due, [417, 533]);
    s.day(
        1,
        Day {
            sales: 834,
            returns: 0,
            units_kept: 2,
            received: 101,
            refunded: 0,
            due_today: 533,
            drawer: 101,
        },
    )
    .await;
    s.day(
        2,
        Day {
            sales: 417,
            returns: 0,
            units_kept: 1,
            received: 788,
            refunded: 0,
            due_today: 417,
            drawer: 788,
        },
    )
    .await;

    let undo = format!("/receipts/{}/void", id(&paid));
    s.post(&s.b, "undo", &undo, json!({"reason":"Wrong payer"}))
        .await;
    assert_eq!(s.post(&s.b, "both", &path, pay).await, paid);
    for (sale, left) in [(old_a, 255), (old_b, 333), (new_a, 733), (new_b, 417)] {
        amounts(&s.sale(sale).await, &[("due_cents", left)]);
    }
    s.day(
        1,
        Day {
            sales: 834,
            returns: 0,
            units_kept: 2,
            received: 101,
            refunded: 0,
            due_today: 733,
            drawer: 101,
        },
    )
    .await;
    s.day(
        2,
        Day {
            sales: 417,
            returns: 0,
            units_kept: 1,
            received: 0,
            refunded: 0,
            due_today: 417,
            drawer: 0,
        },
    )
    .await;
}

#[tokio::test]
async fn payment_before_correction_changes_refund_without_paying_unrelated_debt() {
    let s = Books::open().await;
    let old = s.debt(1, "2021-01-02", 250).await;
    let bank = s
        .post(
            &s.owner,
            "bank",
            "/payment-methods",
            json!({"name":"Card","active":true}),
        )
        .await;
    let body = json!({"customer_id":s.buyer,"paid_cents":351,"due_cents":900,
        "lines":[{"product_id":s.item,"qty":3}]});
    let sale = id(&s.post(&s.a, "sale", "/sales", body).await);
    let line = id(&s.sale(sale).await["lines"][0]);
    let ask = json!({"sale_id":sale,"reason":"typed_wrong",
        "less":[{"sale_line_id":line,"qty":2,"seen_returned_qty":0}],
        "more":{"customer_id":s.buyer,"paid_cents":300,"due_cents":117,
            "lines":[{"product_id":s.item,"qty":1}]}});
    let change = s.post(&s.a, "ask", "/corrections", ask).await;
    let path = format!("/corrections/{}", id(&change));
    let before = s.get(&s.a, &path).await;
    amounts(
        &before["now"],
        &[("returned_cents", 834), ("refund_cents", 0)],
    );
    let pay = format!("/sales/{sale}/receipts");
    let card = json!({"method_id":id(&bank),"seen_due_cents":900,"amount_cents":220});
    s.post(&s.a, "later", &pay, card).await;
    let approve = format!("{path}/approve");
    s.denied(
        "approve",
        &approve,
        json!({"seen_refund_cents":0}),
        "refund_changed",
    )
    .await;
    s.day(
        1,
        Day {
            sales: 1251,
            returns: 0,
            units_kept: 3,
            received: 571,
            refunded: 0,
            due_today: 680,
            drawer: 351,
        },
    )
    .await;
    let yes = json!({"seen_refund_cents":154});
    let approved = s.post(&s.a, "approve", &approve, yes.clone()).await;
    assert_eq!(s.post(&s.a, "approve", &approve, yes).await, approved);
    let saved = s.get(&s.a, &path).await;
    amounts(
        &saved,
        &[
            ("returned_cents", 834),
            ("refund_cents", 154),
            ("sold_cents", 417),
            ("paid_cents", 300),
        ],
    );
    amounts(
        &s.sale(old).await,
        &[("due_cents", 250), ("credited_cents", 0)],
    );
    amounts(
        &s.sale(sale).await,
        &[
            ("due_cents", 0),
            ("credited_cents", 680),
            ("paid_cents", 571),
        ],
    );
    s.day(
        1,
        Day {
            sales: 1668,
            returns: 834,
            units_kept: 2,
            received: 871,
            refunded: 154,
            due_today: 117,
            drawer: 497,
        },
    )
    .await;

    let payments = s.get(&s.a, "/receipts").await;
    let card = payments
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["amount_cents"] == 220)
        .unwrap();
    let undo = format!("/receipts/{}/void", id(card));
    s.post(&s.a, "undo", &undo, json!({"reason":"Card failed"}))
        .await;
    amounts(
        &s.sale(sale).await,
        &[
            ("due_cents", 220),
            ("credited_cents", 680),
            ("paid_cents", 351),
        ],
    );
    s.day(
        1,
        Day {
            sales: 1668,
            returns: 834,
            units_kept: 2,
            received: 651,
            refunded: 154,
            due_today: 337,
            drawer: 497,
        },
    )
    .await;
}

#[tokio::test]
async fn competing_repayments_overpayment_and_changed_retries_leave_one_exact_balance() {
    let s = Books::open().await;
    let invoice = json!({"customer_id":s.buyer,"paid_cents":0,"due_cents":417,
        "lines":[{"product_id":s.item,"qty":1}]});
    let sale = id(&s.post(&s.a, "sale", "/sales", invoice).await);
    let direct = format!("/sales/{sale}/receipts");
    let shared = format!("/customers/{}/receipts", s.buyer);
    let money = |due: i64, amount: i64| json!({"amount_cents":amount,"seen_due_cents":due});
    s.denied("over-one", &direct, money(417, 418), "paid_more_than_due")
        .await;
    s.denied("over-all", &shared, money(417, 418), "paid_more_than_due")
        .await;
    let (first, second) = tokio::join!(
        s.attempt(&s.a, "one", &direct, money(417, 200)),
        s.attempt(&s.a, "all", &shared, money(417, 200))
    );
    assert_ne!(first.worked(), second.worked(), "{first:?} {second:?}");
    let (key, path, loser) = if first.worked() {
        ("one", &direct, second)
    } else {
        ("all", &shared, first)
    };
    assert_eq!(loser.body["error"], "due_changed", "{loser:?}");
    s.denied(key, path, money(417, 201), "idempotency_key_reused")
        .await;
    amounts(
        &s.sale(sale).await,
        &[("paid_cents", 200), ("due_cents", 217)],
    );
    s.post(&s.a, "settle", &shared, money(217, 217)).await;
    amounts(
        &s.sale(sale).await,
        &[("paid_cents", 417), ("due_cents", 0)],
    );
    assert_eq!(s.get(&s.owner, "/reports/debts").await, json!([]));
    s.day(
        1,
        Day {
            sales: 417,
            returns: 0,
            units_kept: 1,
            received: 417,
            refunded: 0,
            due_today: 0,
            drawer: 417,
        },
    )
    .await;
}

#[tokio::test]
async fn correcting_an_old_debt_changes_another_shops_refund_and_void_reopens_only_the_payment() {
    let s = Books::open().await;
    let old = s.debt(1, "2021-01-02", 300).await;
    let path = format!("/customers/{}/receipts", s.buyer);
    let pay = json!({"amount_cents":130, "seen_due_cents":300});
    let receipt = s.post(&s.b, "pay", &path, pay).await;
    let order = json!({"customer_id":s.buyer, "paid_cents":417,
        "lines":[{"product_id":s.item,"qty":1}]});
    let sale = id(&s.post(&s.b, "tea", "/sales", order).await);
    let line = id(&s.sale(sale).await["lines"][0]);
    let due = format!("/customers/{}/due", s.buyer);
    amounts(&s.get(&s.b, &due).await, &[("due_cents", 170)]);
    let correct = format!("/old-debts/{old}/correct");
    let change = json!({"seen_total_cents":300,"seen_due_cents":170,"due_cents":100});
    s.post(&s.owner, "correct", &correct, change).await;
    let back = |refund: i64| {
        json!({"sale_id":sale,"seen_refund_cents":refund,
        "lines":[{"sale_line_id":line,"qty":1,"seen_returned_qty":0}]})
    };
    let stale = s.attempt(&s.b, "back", "/returns", back(247)).await;
    assert_eq!(stale.body["error"], "refund_changed", "{stale:?}");
    let saved = s.post(&s.b, "back", "/returns", back(317)).await;
    amounts(&saved, &[("total_cents", 417), ("refund_cents", 317)]);
    amounts(
        &saved["credits"][0],
        &[("sale_id", old), ("amount_cents", 100)],
    );
    let undo = format!("/receipts/{}/void", id(&receipt));
    s.post(&s.b, "undo", &undo, json!({"reason":"Wrong payer"}))
        .await;
    amounts(
        &s.sale(old).await,
        &[
            ("total_cents", 230),
            ("credited_cents", 100),
            ("paid_cents", 0),
            ("due_cents", 130),
        ],
    );
    amounts(&s.get(&s.b, &due).await, &[("due_cents", 130)]);
    s.day(
        2,
        Day {
            sales: 417,
            returns: 417,
            units_kept: 0,
            received: 417,
            refunded: 317,
            due_today: 0,
            drawer: 100,
        },
    )
    .await;
}
