//! Staff ask for a change of a sale, and somebody trusted allows it.

mod common;

use axum::Router;
use common::lab::{Answer, Ask, Setup, id, send};
use common::{Database, seen};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

const PEN: i64 = 1;
const CUP: i64 = 2;
const PEN_BOX: i64 = 3;
/// The day in the shops. The database's own day begins six and a half hours later.
const TODAY: &str = "(now() AT TIME ZONE 'Asia/Yangon')::DATE";

/// Shop A and shop B. Ann and Ben sell in A, Cho in B. Dan answers for both but is signed in to B.
/// Eve may answer too, but does not work in A.
struct Shops {
    app: Router,
    db: Database,
    next: AtomicU64,
    owner: String,
    ann: String,
    ben: String,
    cho: String,
    dan: String,
    eve: String,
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
        let owner = setup.login("owner", None).await;
        for code in ["A", "B"] {
            let body = json!({ "code": code, "name": format!("Shop {code}"), "history_days": 4 });
            setup.ok(&owner, "POST", "/shops", body).await;
        }
        for (code, price) in [("PEN", 1_000), ("CUP", 5_000), ("PENBOX", 9_000)] {
            let body = json!({ "code": code, "name": code, "sale_unit": "pcs",
                               "prices": { "1": price * 100 } });
            setup.ok(&owner, "POST", "/products", body).await;
        }
        let link = json!({ "base_product_id": PEN, "units": 10 });
        setup
            .ok(&owner, "PUT", &format!("/products/{PEN_BOX}/link"), link)
            .await;
        for shop in [1, 2] {
            for product in [PEN, CUP] {
                let body = json!({ "shop_id": shop, "product_id": product, "reason": "opening",
                                   "qty_change": 100, "unit_cost_cents": 40_000 });
                setup.ok(&owner, "POST", "/stock-adjustments", body).await;
            }
        }
        for (name, phone) in [("Buyer", "0911111111"), ("Other", "0922222222")] {
            let body = json!({ "name": name, "phone": phone });
            setup.ok(&owner, "POST", "/parties/customers", body).await;
        }
        let bank = json!({ "name": "Bank", "active": true });
        setup.ok(&owner, "POST", "/payment-methods", bank).await;
        let mut tokens = Vec::new();
        for (name, shops, answers, first) in [
            ("ann", vec![1], false, 1),
            ("ben", vec![1], false, 1),
            ("cho", vec![2], false, 2),
            ("dan", vec![1, 2], true, 2),
            ("eve", vec![2], true, 2),
        ] {
            let body = json!({ "username": name, "password": "long-password", "shop_ids": shops,
                               "can_fix_recent_vouchers": answers });
            setup.ok(&owner, "POST", "/staff", body).await;
            tokens.push(setup.login(name, Some(first)).await);
        }
        let [ann, ben, cho, dan, eve] = tokens.try_into().unwrap();
        Self {
            app,
            db,
            next: AtomicU64::new(0),
            owner,
            ann,
            ben,
            cho,
            dan,
            eve,
        }
    }

    async fn ask(&self, who: &str, method: &'static str, path: &str, body: Value) -> Answer {
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        self.with_key(who, method, path, body, &format!("mend-{key}"))
            .await
    }

    async fn with_key(
        &self,
        who: &str,
        method: &'static str,
        path: &str,
        mut body: Value,
        key: &str,
    ) -> Answer {
        seen::look(&self.db, method, path, &mut body);
        let ask = Ask {
            name: "",
            who: 0,
            method,
            path: path.to_owned(),
            body,
        };
        let answer = send(&self.app, who, key, &ask).await;
        assert!(answer.status < 500, "{ask:?}: {answer:?}");
        answer
    }

    async fn ok(&self, who: &str, method: &'static str, path: &str, body: Value) -> Value {
        let answer = self.ask(who, method, path, body.clone()).await;
        assert!(answer.worked(), "{method} {path} {body}: {answer:?}");
        answer.body
    }

    async fn get(&self, who: &str, path: &str) -> Value {
        self.ok(who, "GET", path, Value::Null).await
    }

    async fn refused(&self, who: &str, path: &str, body: Value, status: u16, code: &str) -> Value {
        let before = self.books();
        let answer = self.ask(who, "POST", path, body.clone()).await;
        assert_eq!(
            (answer.status, answer.body["error"].as_str()),
            (status, Some(code)),
            "{path} {body}: {answer:?}"
        );
        assert_eq!(before, self.books(), "{path} was refused");
        answer.body["detail"].clone()
    }

    /// All that a refusal must leave alone.
    fn books(&self) -> Vec<String> {
        let tables = [
            "sales",
            "sale_lines",
            "sale_returns",
            "receipts",
            "stock",
            "counters",
            "corrections",
            "activity",
            "day_totals",
            "requests",
        ];
        let one = |table| {
            self.db.query(&format!("SELECT COALESCE(STRING_AGG(t::TEXT, ' ' ORDER BY t::TEXT), '') FROM {table} t"),
                          |row| row.get::<_, String>(0)).remove(0)
        };
        tables.into_iter().map(one).collect()
    }

    /// Ann's sale of pens and cups in shop A. Gives its id and the ids of its lines.
    async fn sale(
        &self,
        customer: Option<i64>,
        pens: i64,
        cups: i64,
        paid: i64,
    ) -> (i64, i64, i64) {
        let total = pens * 100_000 + cups * 500_000;
        let body = json!({ "customer_id": customer, "paid_cents": paid, "due_cents": total - paid,
            "lines": [{ "product_id": PEN, "qty": pens }, { "product_id": CUP, "qty": cups }] });
        let sale = id(&self.ok(&self.ann, "POST", "/sales", body).await);
        let shown = self.get(&self.ann, &format!("/sales/{sale}")).await;
        (sale, id(&shown["lines"][0]), id(&shown["lines"][1]))
    }

    async fn stock(&self, product: i64) -> i64 {
        self.db
            .query(
                &format!("SELECT qty FROM stock WHERE shop_id = 1 AND product_id = {product}"),
                |row| row.get(0),
            )
            .remove(0)
    }

    /// Asks as Ann.
    async fn wish(&self, body: Value) -> i64 {
        id(&self.ok(&self.ann, "POST", "/corrections", body).await)
    }

    async fn approve(&self, who: &str, wish: i64) -> Value {
        let shown = self.get(who, &format!("/corrections/{wish}")).await;
        let refund = &shown["now"]["refund_cents"];
        self.ok(
            who,
            "POST",
            &format!("/corrections/{wish}/approve"),
            json!({ "seen_refund_cents": refund }),
        )
        .await
    }

    fn days_ago(&self, sale: i64, days: i64) {
        self.db.run(&format!(
            "INSERT INTO day_totals (shop_id, business_date)
             SELECT 1, business_date - {days} FROM sales WHERE id = {sale} ON CONFLICT DO NOTHING;
             UPDATE sales SET business_date = business_date - {days} WHERE id = {sale}"
        ));
    }

    async fn try_approve(&self, who: &str, wish: i64) -> Answer {
        let shown = self.get(who, &format!("/corrections/{wish}")).await;
        let seen = json!({ "seen_refund_cents": shown["now"]["refund_cents"] });
        self.ask(who, "POST", &format!("/corrections/{wish}/approve"), seen)
            .await
    }

    fn one(&self, sql: &str) -> i64 {
        self.db.query(sql, |row| row.get::<_, i64>(0)).remove(0)
    }

    async fn lines(&self, sale: i64) -> Vec<i64> {
        let shown = self.get(&self.owner, &format!("/sales/{sale}")).await;
        shown["lines"].as_array().unwrap().iter().map(id).collect()
    }

    async fn owner_in(&self, shop: i64) -> String {
        Setup::new(&self.app, &self.db)
            .login("owner", Some(shop))
            .await
    }

    async fn order(&self, body: Value, customer: Option<i64>, qty: i64) -> (i64, i64, i64) {
        let order = id(&self.ok(&self.ann, "POST", "/orders", body).await);
        let sale = id(&self
            .ok(
                &self.ann,
                "POST",
                "/sales",
                json!({ "customer_id": customer, "paid_cents": qty * 100_000, "order_id": order,
            "lines": [{ "product_id": PEN, "qty": qty }] }),
            )
            .await);
        (order, sale, self.lines(sale).await[0])
    }

    async fn owner_in_a(&self) -> String {
        Setup::new(&self.app, &self.db)
            .login("owner", Some(1))
            .await
    }

    fn close(self) {
        let wrong = ops::check(&self.db.address).unwrap();
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}

fn less(sale: i64, line: i64, qty: i64, reason: &str) -> Value {
    json!({ "sale_id": sale, "reason": reason,
            "less": [{ "sale_line_id": line, "qty": qty, "seen_returned_qty": 0 }] })
}

#[tokio::test]
async fn nothing_changes_until_somebody_allows_it() {
    let shops = Shops::open().await;
    let (sale, _, cups) = shops.sale(Some(1), 5, 3, 0).await;
    let before = shops.get(&shops.ann, &format!("/sales/{sale}")).await;
    let wish = shops.wish(less(sale, cups, 2, "not_found")).await;
    assert_eq!(
        before,
        shops.get(&shops.ann, &format!("/sales/{sale}")).await
    );
    assert_eq!(shops.stock(CUP).await, 97);

    // Dan is signed in to the other shop, and hears of it.
    let waiting = shops.get(&shops.dan, "/corrections?open=true").await;
    assert_eq!(waiting.as_array().unwrap().len(), 1);
    assert_eq!(waiting[0]["asked_by"], "ann");
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    assert_eq!(
        (&shown["lines"][1]["qty"], &shown["lines"][1]["new_qty"]),
        (&json!(3), &json!(1))
    );
    assert_eq!(
        (&shown["lines"][0]["qty"], &shown["lines"][0]["new_qty"]),
        (&json!(5), &json!(5))
    );
    assert_eq!(
        shown["now"],
        json!({ "returned_cents": 1_000_000, "refund_cents": 0, "ahead_cents": 0,
                "problem": null, "right": null,
                "product_id": null, "method_id": null })
    );

    let done = shops.approve(&shops.dan, wish).await;
    assert_eq!(
        (&done["returned_cents"], &done["refund_cents"]),
        (&json!(1_000_000), &json!(0))
    );
    let after = shops.get(&shops.ann, &format!("/sales/{sale}")).await;
    assert_eq!(after["due_cents"], 1_000_000);
    assert_eq!(after["total_cents"], before["total_cents"]);
    assert_eq!(after["lines"][1]["returned_qty"], 2);
    assert_eq!(shops.stock(CUP).await, 99);

    // Ann hears the answer. The voucher that came of it is hers.
    let told = shops.get(&shops.ann, "/corrections").await;
    assert_eq!(
        (&told[0]["status"], &told[0]["answered_by"]),
        (&json!("approved"), &json!("dan"))
    );
    let back = shops.get(&shops.ann, "/returns").await;
    assert_eq!(back[0]["entered_by"], "ann");
    // The owner sees who asked and who allowed it, once.
    let lines = shops
        .get(&shops.owner, "/activity?kind=correction_done,return")
        .await;
    assert_eq!(lines.as_array().unwrap().len(), 1);
    assert_eq!(
        (&lines[0]["username"], &lines[0]["detail"]["asked_by"]),
        (&json!("dan"), &json!("ann"))
    );
    assert_eq!(lines[0]["unusual"], json!(["undone"]));
    shops.close();
}

/// The same as a return and a sale that somebody enters by hand.
#[tokio::test]
async fn swapping_goods_moves_the_same_money_and_stock_as_by_hand() {
    let mut ends = Vec::new();
    for by_hand in [false, true] {
        let shops = Shops::open().await;
        let (sale, pens, _) = shops.sale(Some(1), 7, 1, 700_000).await;
        let more = json!({ "customer_id": 1, "paid_cents": 300_000, "due_cents": 200_000,
                           "lines": [{ "product_id": CUP, "qty": 1 }] });
        let mut wish = less(sale, pens, 3, "typed_wrong");
        if by_hand {
            wish["only_this_sale"] = json!(true);
            let body = json!({ "sale_id": sale, "only_this_sale": true, "lines": wish["less"] });
            shops.ok(&shops.ann, "POST", "/returns", body).await;
            shops.ok(&shops.ann, "POST", "/sales", more).await;
        } else {
            wish["more"] = more;
            let wish = shops.wish(wish).await;
            let done = shops.approve(&shops.owner, wish).await;
            assert_eq!(
                (&done["sold_cents"], &done["paid_cents"]),
                (&json!(500_000), &json!(300_000))
            );
        }
        let mut end = Vec::new();
        for sql in [
            "SELECT CONCAT_WS('/', number, total_cents, paid_cents, credited_cents, returned_cents, user_id) FROM sales ORDER BY id",
            "SELECT CONCAT_WS('/', number, total_cents, refund_cents, cost_cents, user_id) FROM sale_returns ORDER BY id",
            "SELECT CONCAT_WS('/', number, amount_cents, user_id) FROM receipts ORDER BY id",
            "SELECT CONCAT_WS('/', product_id, shop_id, qty, value_cents) FROM stock ORDER BY product_id, shop_id",
            "SELECT TO_JSONB(t)::TEXT FROM day_totals t ORDER BY 1",
        ] {
            end.push(shops.db.query(sql, |row| row.get::<_, String>(0)));
        }
        ends.push(end);
        shops.close();
    }
    assert_eq!(ends[0], ends[1]);
}

#[tokio::test]
async fn money_goes_back_only_as_the_screen_said() {
    let shops = Shops::open().await;
    let (sale, _, cups) = shops.sale(Some(1), 1, 2, 1_100_000).await;
    let wish = shops.wish(less(sale, cups, 1, "changed_mind")).await;
    let path = format!("/corrections/{wish}/approve");
    let now = shops
        .refused(
            &shops.dan,
            &path,
            json!({ "seen_refund_cents": 0 }),
            409,
            "refund_changed",
        )
        .await;
    assert_eq!(now["seen_refund_cents"], 500_000);
    // The same key gives the same answer and changes nothing more.
    let body = json!({ "seen_refund_cents": 500_000 });
    let first = shops
        .with_key(&shops.dan, "POST", &path, body.clone(), "the-same-key")
        .await;
    let books = shops.books();
    let again = shops
        .with_key(&shops.dan, "POST", &path, body.clone(), "the-same-key")
        .await;
    assert_eq!(
        (first.body["refund_cents"].clone(), &first),
        (json!(500_000), &again)
    );
    // A colleague is told that it is done.
    let done = shops
        .refused(&shops.owner, &path, body, 409, "already_answered")
        .await;
    assert_eq!(done["status"], "approved");
    assert_eq!(books, shops.books());
    shops.close();
}

#[tokio::test]
async fn what_happened_since_is_noticed() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let wish = shops.wish(less(sale, pens, 2, "changed_mind")).await;
    let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": pens, "qty": 1 }] });
    shops.ok(&shops.ann, "POST", "/returns", back).await;
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    assert_eq!(shown["now"]["problem"], "returned_changed");
    let path = format!("/corrections/{wish}/approve");
    shops
        .refused(
            &shops.dan,
            &path,
            json!({ "seen_refund_cents": 0 }),
            409,
            "returned_changed",
        )
        .await;
    // One at a time for each sale. Withdrawing makes room for the right one.
    let mut right = less(sale, pens, 1, "changed_mind");
    right["less"][0]["seen_returned_qty"] = json!(1);
    shops
        .refused(
            &shops.ann,
            "/corrections",
            right.clone(),
            409,
            "already_asked",
        )
        .await;
    shops
        .ok(
            &shops.ann,
            "POST",
            &format!("/corrections/{wish}/withdraw"),
            Value::Null,
        )
        .await;
    let wish = shops.wish(right).await;
    shops.approve(&shops.dan, wish).await;
    shops.close();
}

#[tokio::test]
async fn only_the_right_people_ask_and_answer() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let body = less(sale, pens, 2, "changed_mind");
    // Ben sees only his own sales, and Cho works elsewhere.
    for who in [&shops.ben, &shops.cho] {
        shops
            .refused(who, "/corrections", body.clone(), 404, "not_found")
            .await;
    }
    let wish = shops.wish(body).await;
    let answers = [
        ("approve", json!({ "seen_refund_cents": 0 })),
        ("refuse", json!({ "reason": "no" })),
    ];
    for (what, body) in answers {
        let path = format!("/corrections/{wish}/{what}");
        shops
            .refused(&shops.ann, &path, body.clone(), 403, "forbidden")
            .await;
        shops
            .refused(&shops.eve, &path, body, 404, "not_found")
            .await;
    }
    for who in [&shops.ben, &shops.cho, &shops.eve] {
        assert_eq!(shops.get(who, "/corrections").await, json!([]));
        assert_eq!(
            shops
                .ask(who, "GET", &format!("/corrections/{wish}"), Value::Null)
                .await
                .status,
            404
        );
        let path = format!("/corrections/{wish}/withdraw");
        shops
            .refused(who, &path, Value::Null, 404, "not_found")
            .await;
    }
    // Whoever asked does not learn what else the customer owes.
    let mine = shops.get(&shops.ann, &format!("/corrections/{wish}")).await;
    assert!(mine.get("now").is_none(), "{mine}");
    let path = format!("/corrections/{wish}/refuse");
    shops
        .refused(
            &shops.dan,
            &path,
            json!({ "reason": " " }),
            422,
            "reason_required",
        )
        .await;
    shops
        .ok(
            &shops.dan,
            "POST",
            &path,
            json!({ "reason": "They took them" }),
        )
        .await;
    let mine = shops.get(&shops.ann, &format!("/corrections/{wish}")).await;
    assert_eq!(
        (&mine["status"], &mine["answer"]),
        (&json!("refused"), &json!("They took them"))
    );
    shops.close();
}

#[tokio::test]
async fn an_older_sale_is_for_the_owner_and_only_its_own_debt_changes() {
    let shops = Shops::open().await;
    let (oldest, _, _) = shops.sale(Some(1), 2, 1, 0).await;
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let (yesterday, line, _) = shops.sale(Some(1), 5, 1, 1_000_000).await;
    shops.days_ago(oldest, 9);
    shops.days_ago(sale, 3);
    shops.days_ago(yesterday, 1);
    let wish = shops.wish(less(sale, pens, 2, "changed_mind")).await;
    let other = shops.wish(less(yesterday, line, 1, "changed_mind")).await;
    shops.days_ago(sale, 1);
    let path = format!("/corrections/{wish}/approve");
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    assert_eq!(shown["now"]["problem"], "too_late");
    shops
        .refused(
            &shops.dan,
            &path,
            json!({ "seen_refund_cents": 0 }),
            409,
            "too_late",
        )
        .await;
    shops.approve(&shops.owner, wish).await;
    assert_eq!(
        shops.approve(&shops.dan, other).await["refund_cents"],
        100_000
    );
    let due = |sale: i64| {
        shops.db.query(
            &format!(
                "SELECT total_cents - paid_cents - credited_cents FROM sales WHERE id = {sale}"
            ),
            |row| row.get::<_, i64>(0),
        )[0]
    };
    assert_eq!(
        (due(oldest), due(sale), due(yesterday)),
        (700_000, 800_000, 0)
    );
}

#[tokio::test]
async fn a_price_that_was_good_when_they_asked_stays_good() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(None, 5, 1, 1_000_000).await;
    let mut wish = less(sale, pens, 1, "typed_wrong");
    wish["more"] = json!({ "paid_cents": 700_000,
        "lines": [{ "product_id": CUP, "qty": 1 }, { "product_id": PEN, "qty": 2 }] });
    let wish = shops.wish(wish).await;
    for (product, price) in [(CUP, 600_000), (PEN, 110_000)] {
        shops
            .ok(
                &shops.owner,
                "PUT",
                &format!("/products/{product}/prices"),
                json!({ "1": price }),
            )
            .await;
    }
    assert_eq!(shops.approve(&shops.dan, wish).await["sold_cents"], 700_000);

    // Another price can be asked for, and only somebody who may type prices allows it.
    let (sale, _, _) = shops.sale_at(110_000, 600_000).await;
    let cheap = json!({ "sale_id": sale, "reason": "other", "note": "They bought many",
        "more": { "paid_cents": 1_000,
                  "lines": [{ "product_id": CUP, "qty": 1, "unit_price_cents": 1_000 }] } });
    let wish = shops.wish(cheap).await;
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    assert_eq!(
        (&shown["now"]["problem"], &shown["now"]["right"]),
        (&json!("forbidden"), &json!("can_type_prices"))
    );
    let path = format!("/corrections/{wish}/approve");
    shops
        .refused(
            &shops.dan,
            &path,
            json!({ "seen_refund_cents": 0 }),
            403,
            "price_not_allowed",
        )
        .await;
    shops.approve(&shops.owner, wish).await;
    shops.close();
}

impl Shops {
    async fn sale_at(&self, pen: i64, cup: i64) -> (i64, i64, i64) {
        let body = json!({ "paid_cents": pen + cup,
            "lines": [{ "product_id": PEN, "qty": 1 }, { "product_id": CUP, "qty": 1 }] });
        let sale = id(&self.ok(&self.ann, "POST", "/sales", body).await);
        let shown = self.get(&self.ann, &format!("/sales/{sale}")).await;
        (sale, id(&shown["lines"][0]), id(&shown["lines"][1]))
    }
}

#[tokio::test]
async fn wishes_that_make_no_sense_are_refused() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(None, 5, 1, 1_000_000).await;
    let (other, _, _) = shops.sale(None, 5, 1, 1_000_000).await;
    let nothing = json!({ "sale_id": sale, "reason": "typed_wrong" });
    shops
        .refused(
            &shops.ann,
            "/corrections",
            nothing,
            422,
            "nothing_to_change",
        )
        .await;
    shops
        .refused(
            &shops.ann,
            "/corrections",
            less(sale, pens, 1, "other"),
            422,
            "reason_required",
        )
        .await;
    shops
        .refused(
            &shops.ann,
            "/corrections",
            less(other, pens, 1, "not_found"),
            404,
            "not_found",
        )
        .await;
    shops
        .refused(
            &shops.ann,
            "/corrections",
            less(sale, pens, 6, "not_found"),
            409,
            "returned_more_than_sold",
        )
        .await;
    let mut twice = less(sale, pens, 3, "not_found");
    let line = twice["less"][0].clone();
    twice["less"].as_array_mut().unwrap().push(line);
    shops
        .refused(&shops.ann, "/corrections", twice, 422, "line_repeated")
        .await;
    let more = |more: Value| json!({ "sale_id": sale, "reason": "typed_wrong", "more": more });
    let lines = json!([{ "product_id": CUP, "qty": 1 }]);
    let wrong = more(json!({ "paid_cents": 1, "lines": lines }));
    shops
        .refused(&shops.ann, "/corrections", wrong, 409, "total_changed")
        .await;
    let nobody = more(json!({ "paid_cents": 0, "due_cents": 500_000, "lines": lines }));
    shops
        .refused(
            &shops.ann,
            "/corrections",
            nobody,
            422,
            "credit_needs_customer",
        )
        .await;
    let parked = more(json!({ "paid_cents": 500_000, "lines": lines, "parked_id": 1 }));
    shops
        .refused(&shops.ann, "/corrections", parked, 422, "invalid_request")
        .await;
    let method =
        more(json!({ "payments": [{ "method_id": 99, "amount_cents": 500_000 }], "lines": lines }));
    shops
        .refused(&shops.ann, "/corrections", method, 422, "unknown_reference")
        .await;
    shops.close();
}

#[tokio::test]
async fn goods_nobody_found_wait_to_be_counted() {
    let shops = Shops::open().await;
    let body = json!({ "paid_cents": 900_000, "lines": [{ "product_id": PEN_BOX, "qty": 1 }] });
    let sale = id(&shops.ok(&shops.ann, "POST", "/sales", body).await);
    let line = id(&shops.get(&shops.ann, &format!("/sales/{sale}")).await["lines"][0]);
    let wish = shops.wish(less(sale, line, 1, "not_found")).await;
    assert_eq!(shops.get(&shops.ann, "/not-found-goods").await, json!([]));
    shops.approve(&shops.dan, wish).await;
    let missing = shops.get(&shops.ann, "/not-found-goods").await;
    assert_eq!(
        (&missing[0]["product_id"], &missing[0]["qty"]),
        (&json!(PEN_BOX), &json!(1))
    );
    assert_eq!(shops.get(&shops.cho, "/not-found-goods").await, json!([]));
    // Counting the single pieces settles it, because they are one stock.
    let mut count = json!({ "lines": [{ "product_id": PEN, "qty": 90 }] });
    seen::look_at_shelf(&shops.db, 1, &mut count);
    shops.ok(&shops.ann, "POST", "/stock-checks", count).await;
    assert_eq!(shops.get(&shops.ann, "/not-found-goods").await, json!([]));
    shops.close();
}

/// What was not found was never sent, so the customer's next order can ask for it again.
#[tokio::test]
async fn an_order_knows_what_was_corrected() {
    let shops = Shops::open().await;
    for (reason, missing) in [("changed_mind", 0), ("not_found", 2)] {
        let order = json!({ "customer_id": 1, "lines": [{ "product_id": PEN, "qty": 5 }] });
        let order = id(&shops.ok(&shops.ann, "POST", "/orders", order).await);
        let body = json!({ "customer_id": 1, "paid_cents": 500_000, "order_id": order,
                           "lines": [{ "product_id": PEN, "qty": 5 }] });
        let sale = id(&shops.ok(&shops.ann, "POST", "/sales", body).await);
        let line = id(&shops.get(&shops.ann, &format!("/sales/{sale}")).await["lines"][0]);
        let mut wish = less(sale, line, 2, reason);
        wish["more"] = json!({ "customer_id": 1, "paid_cents": 500_000,
                               "lines": [{ "product_id": CUP, "qty": 1 }] });
        let wish = shops.wish(wish).await;
        shops.approve(&shops.dan, wish).await;
        let shown = shops.get(&shops.ann, &format!("/orders/{order}")).await;
        assert_eq!(
            shown["lines"][0]["missing_qty"], missing,
            "{reason}: {shown}"
        );
        assert_eq!(shown["sales"].as_array().unwrap().len(), 2);
    }
    shops.close();
}

/// The shop does not sell what it has not, and then nothing at all changes.
#[tokio::test]
async fn it_is_all_there_or_nothing_is() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(None, 5, 1, 1_000_000).await;
    let mut wish = less(sale, pens, 5, "typed_wrong");
    wish["more"] =
        json!({ "paid_cents": 100_000 * 101, "lines": [{ "product_id": PEN, "qty": 101 }] });
    let wish = shops.wish(wish).await;
    shops.db.run("UPDATE shops SET sell_without_stock = false");
    let path = format!("/corrections/{wish}/approve");
    let shown = shops
        .get(&shops.owner, &format!("/corrections/{wish}"))
        .await;
    let seen = json!({ "seen_refund_cents": shown["now"]["refund_cents"] });
    shops
        .refused(&shops.owner, &path, seen, 409, "not_enough_stock")
        .await;
    shops.close();
}

#[tokio::test]
async fn an_answer_can_be_read_the_next_day() {
    let shops = Shops::open().await;
    shops.db.run("UPDATE shops SET history_days = 1");
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let wish = shops.wish(less(sale, pens, 2, "changed_mind")).await;
    // Midnight.
    shops.days_ago(sale, 1);
    shops.db.run(
        "UPDATE corrections SET business_date = business_date - 1, created_at = created_at - 86400",
    );
    let path = format!("/corrections/{wish}");
    assert_eq!(
        shops
            .ask(&shops.ann, "GET", &path, Value::Null)
            .await
            .status,
        200,
        "open"
    );
    shops.approve(&shops.dan, wish).await;
    let ann = shops
        .ask(&shops.ann, "GET", &path, Value::Null)
        .await
        .status;
    let dan = shops
        .ask(&shops.dan, "GET", &path, Value::Null)
        .await
        .status;
    let list = shops.get(&shops.ann, "/corrections").await;
    assert_eq!((ann, dan, list.as_array().unwrap().len()), (200, 200, 1));
}

#[tokio::test]
async fn money_paid_later_is_not_asked_for_again() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let mut wish = less(sale, pens, 5, "typed_wrong");
    wish["more"] = json!({ "customer_id": 1, "paid_cents": 200_000, "due_cents": 300_000,
        "lines": [{ "product_id": CUP, "qty": 1 }] });
    let wish = shops.wish(wish).await;
    let done = shops.approve(&shops.dan, wish).await;
    assert_eq!(done["paid_cents"], 200_000);
    let new = id(&json!({ "id": done["new_sale_id"] }));
    shops
        .ok(
            &shops.ann,
            "POST",
            &format!("/sales/{new}/receipts"),
            json!({ "amount_cents": 300_000 }),
        )
        .await;
    let shown = shops.get(&shops.ann, &format!("/corrections/{wish}")).await;
    assert_eq!(shown["paid_cents"], 200_000);
    shops.close();
}

#[tokio::test]
async fn the_lines_are_shown_as_when_they_asked() {
    let shops = Shops::open().await;
    let (sale, pens, cups) = shops.sale(Some(1), 5, 3, 0).await;
    let wish = shops.wish(less(sale, pens, 2, "changed_mind")).await;
    let before = shops.get(&shops.dan, &format!("/corrections/{wish}")).await["lines"].clone();
    let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": cups, "qty": 1 }] });
    shops.ok(&shops.ann, "POST", "/returns", back).await;
    let after = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    assert_eq!(before[1]["qty"], after["lines"][1]["qty"], "{after}");
    shops.close();
}

#[tokio::test]
async fn goods_off_sale_since_can_still_be_corrected() {
    let shops = Shops::open().await;
    let (sale, _, cups) = shops.sale(Some(1), 5, 3, 0).await;
    let mut wish = less(sale, cups, 3, "typed_wrong");
    wish["more"] = json!({ "customer_id": 1, "due_cents": 1_000_000, "lines": [{ "product_id": CUP, "qty": 2 }] });
    let wish = shops.wish(wish).await;
    shops
        .db
        .run("UPDATE products SET active = false WHERE id = 2");
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    let answer = shops.try_approve(&shops.dan, wish).await;
    assert_eq!(shown["now"]["problem"], Value::Null);
    assert!(answer.worked(), "{answer:?}");
    shops.close();
}

#[tokio::test]
async fn a_way_of_paying_that_is_gone_matters_only_for_money() {
    let shops = Shops::open().await;
    let (sale, _, cups) = shops.sale(Some(1), 5, 3, 0).await;
    let mut body = less(sale, cups, 1, "typed_wrong");
    let bank = shops.one("SELECT id FROM payment_methods WHERE name = 'Bank'");
    body["refund_method_id"] = json!(bank);
    let wish = shops.wish(body).await;
    shops
        .ok(
            &shops.owner,
            "PUT",
            &format!("/payment-methods/{bank}"),
            json!({ "name": "Bank", "active": false }),
        )
        .await;
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    let answer = shops.try_approve(&shops.dan, wish).await;
    assert_eq!(shown["now"]["problem"], Value::Null);
    assert!(answer.worked(), "{answer:?}");
    shops.close();
}

#[tokio::test]
async fn what_cannot_be_approved_any_more_is_said_before() {
    let shops = Shops::open().await;
    let (sale, _, _) = shops.sale(Some(1), 5, 3, 0).await;
    let bank = shops.one("SELECT id FROM payment_methods WHERE name = 'Bank'");
    let body = json!({ "sale_id": sale, "reason": "changed_mind", "more": { "customer_id": 1,
        "payments": [{ "method_id": bank, "amount_cents": 500_000 }], "lines": [{ "product_id": CUP, "qty": 1 }] } });
    let wish = shops.wish(body).await;
    shops
        .ok(
            &shops.owner,
            "PUT",
            &format!("/payment-methods/{bank}"),
            json!({ "name": "Bank", "active": false }),
        )
        .await;
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    let answer = shops.try_approve(&shops.dan, wish).await;
    assert_eq!(shown["now"]["problem"], "unknown_reference");
    assert_eq!(shown["now"]["method_id"], bank);
    assert_eq!(answer.body["error"], "unknown_reference", "{answer:?}");
    shops.close();
}

#[tokio::test]
async fn goods_nobody_found_are_listed_from_the_approval_on() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let wish = shops.wish(less(sale, pens, 2, "not_found")).await;
    shops.days_ago(sale, 31);
    shops.db.run("UPDATE corrections SET business_date = business_date - 31, created_at = created_at - 31*86400");
    shops.approve(&shops.owner, wish).await;
    assert_eq!(
        shops
            .get(&shops.ann, "/not-found-goods")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn counted_goods_stay_counted_when_their_code_is_linked() {
    let shops = Shops::open().await;
    shops
        .ok(
            &shops.owner,
            "POST",
            "/products",
            json!({ "code": "INK", "name": "INK", "sale_unit": "pcs", "prices": { "1": 200_000 } }),
        )
        .await;
    shops.ok(&shops.owner, "POST", "/stock-adjustments", json!({ "shop_id": 1, "product_id": 4, "reason": "opening", "qty_change": 10, "unit_cost_cents": 100_000 })).await;
    let sale = id(&shops
        .ok(
            &shops.ann,
            "POST",
            "/sales",
            json!({ "paid_cents": 400_000, "lines": [{ "product_id": 4, "qty": 2 }] }),
        )
        .await);
    let line = shops.lines(sale).await[0];
    let wish = shops.wish(less(sale, line, 1, "not_found")).await;
    shops.approve(&shops.dan, wish).await;
    let mut count = json!({ "lines": [{ "product_id": 4, "qty": 9 }] });
    seen::look_at_shelf(&shops.db, 1, &mut count);
    shops.ok(&shops.ann, "POST", "/stock-checks", count).await;
    assert_eq!(shops.get(&shops.ann, "/not-found-goods").await, json!([]));
    shops
        .ok(
            &shops.owner,
            "PUT",
            "/products/4/link",
            json!({ "base_product_id": PEN, "units": 2 }),
        )
        .await;
    assert_eq!(
        shops.get(&shops.ann, "/not-found-goods").await,
        json!([]),
        "after linking"
    );
    shops.close();
}

#[tokio::test]
async fn a_pack_that_holds_more_by_now_needs_a_new_price() {
    let shops = Shops::open().await;
    shops
        .ok(
            &shops.owner,
            "POST",
            "/products",
            json!({ "code": "PACK", "name": "PACK", "sale_unit": "pcs", "prices": {} }),
        )
        .await;
    shops
        .ok(
            &shops.owner,
            "PUT",
            "/products/4/link",
            json!({ "base_product_id": PEN, "units": 2 }),
        )
        .await;
    let (sale, _, _) = shops.sale(Some(1), 5, 1, 0).await;
    let wish = shops.wish(json!({ "sale_id": sale, "reason": "changed_mind", "more": { "customer_id": 1, "due_cents": 200_000,
        "lines": [{ "product_id": 4, "qty": 1 }] } })).await;
    shops
        .ok(
            &shops.owner,
            "PUT",
            "/products/4/link",
            json!({ "base_product_id": PEN, "units": 50 }),
        )
        .await;
    let before = shops.stock(PEN).await;
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    let answer = shops.try_approve(&shops.dan, wish).await;
    let gone = before - shops.stock(PEN).await;
    assert_eq!(shown["now"]["problem"], "pack_changed");
    assert_eq!(shown["now"]["product_id"], 4);
    assert_eq!(answer.body["error"], "pack_changed", "{answer:?}");
    assert_eq!(gone, 0);
    shops.close();
}

#[tokio::test]
async fn an_agreed_price_is_no_big_discount() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let mut wish = less(sale, pens, 1, "typed_wrong");
    wish["more"] = json!({ "customer_id": 1, "due_cents": 500_000, "lines": [{ "product_id": CUP, "qty": 1 }] });
    let wish = shops.wish(wish).await;
    shops
        .ok(
            &shops.owner,
            "PUT",
            "/products/2/prices",
            json!({ "1": 600_000 }),
        )
        .await;
    shops.approve(&shops.dan, wish).await;
    let lines = shops
        .get(&shops.owner, "/activity?kind=correction_done")
        .await;
    assert_eq!(lines[0]["unusual"], json!(["undone"]), "{lines}");
    shops.close();
}

#[tokio::test]
async fn a_colleague_hears_who_asked() {
    let shops = Shops::open().await;
    shops
        .db
        .run("UPDATE users SET can_see_all_vouchers = true WHERE username = 'ben'");
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    shops.wish(less(sale, pens, 1, "typed_wrong")).await;
    let answer = shops
        .ask(
            &shops.ben,
            "POST",
            "/corrections",
            less(sale, pens, 1, "typed_wrong"),
        )
        .await;
    assert_eq!(answer.body["error"], "already_asked", "{answer:?}");
    assert_eq!(answer.body["detail"]["asked_by"], "ann");
    shops.close();
}

#[tokio::test]
async fn odd_text_is_refused_at_once() {
    let shops = Shops::open().await;
    let (sale, _, _) = shops.sale(Some(1), 5, 1, 0).await;
    let body = json!({ "sale_id": sale, "reason": "changed_mind", "more": { "customer_id": 1, "due_cents": 500_000,
        "remark": "a\u{0}b", "lines": [{ "product_id": CUP, "qty": 1 }] } });
    let asked = shops.ask(&shops.ann, "POST", "/corrections", body).await;
    assert_eq!(asked.body["error"], "invalid_text", "{asked:?}");
    shops.close();
}

#[tokio::test]
async fn the_right_customer_stays_on_an_order_without_one() {
    let shops = Shops::open().await;
    let (order, sale, line) = shops
        .order(
            json!({ "destination": "Gate 1", "lines": [{ "product_id": PEN, "qty": 5 }] }),
            None,
            5,
        )
        .await;
    let mut b = less(sale, line, 5, "typed_wrong");
    b["more"] = json!({ "customer_id": 1, "paid_cents": 500_000, "lines": [{ "product_id": PEN, "qty": 5 }] });
    let wish = shops.wish(b).await;
    shops.approve(&shops.dan, wish).await;
    let shown = shops.get(&shops.ann, &format!("/orders/{order}")).await;
    assert_eq!(shown["lines"][0]["missing_qty"], 0, "{shown}");
    shops.close();
}

/// 3 of 5 sent, the other 2 on a sale of their own, and those were not found.
#[tokio::test]
async fn goods_nobody_found_are_missing_on_an_older_order_too() {
    let shops = Shops::open().await;
    shops
        .order(
            json!({ "customer_id": 1, "lines": [{ "product_id": PEN, "qty": 5 }] }),
            Some(1),
            3,
        )
        .await;
    assert_eq!(
        shops.get(&shops.ann, "/customers/1/missed").await[0]["missing_qty"],
        2
    );
    let sale = id(&shops.ok(&shops.ann, "POST", "/sales", json!({ "customer_id": 1, "paid_cents": 200_000, "lines": [{ "product_id": PEN, "qty": 2 }] })).await);
    assert_eq!(
        shops.get(&shops.ann, "/customers/1/missed").await,
        json!([])
    );
    let line = shops.lines(sale).await[0];
    let wish = shops.wish(less(sale, line, 2, "not_found")).await;
    shops.approve(&shops.dan, wish).await;
    assert_eq!(
        shops.get(&shops.ann, "/customers/1/missed").await[0]["missing_qty"],
        2
    );
    shops.close();
}

/// Ann, who may work in both shops, signed in to the other one.
#[tokio::test]
async fn people_see_their_own_wishes_from_every_shop() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let wish = shops.wish(less(sale, pens, 1, "changed_mind")).await;
    shops.db.run(
        "INSERT INTO user_shops (shop_id, user_id) SELECT 2, id FROM users WHERE username = 'ann'",
    );
    let there = Setup::new(&shops.app, &shops.db)
        .login("ann", Some(2))
        .await;
    let list = shops.get(&there, "/corrections").await;
    let w = shops
        .ask(
            &there,
            "POST",
            &format!("/corrections/{wish}/withdraw"),
            Value::Null,
        )
        .await;
    assert!(w.worked(), "{w:?}");
    assert_eq!(list.as_array().unwrap().len(), 1);
    shops.close();
}

#[tokio::test]
async fn a_special_price_is_not_for_everybody() {
    let shops = Shops::open().await;
    shops
        .db
        .run("UPDATE users SET can_see_all_vouchers = true WHERE username = 'ann'");
    let sale = id(&shops.ok(&shops.owner_in(1).await, "POST", "/sales", json!({ "customer_id": 1, "paid_cents": 1_000, "lines": [{ "product_id": CUP, "qty": 1, "unit_price_cents": 1_000 }] })).await);
    let wish = shops.wish(json!({ "sale_id": sale, "reason": "changed_mind", "more": { "customer_id": 2, "paid_cents": 90_000, "lines": [{ "product_id": CUP, "qty": 90, "unit_price_cents": 1_000 }] } })).await;
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    let answer = shops.try_approve(&shops.dan, wish).await;
    assert_eq!(shown["more"]["lines"][0]["listed"], false);
    assert_eq!(shown["now"]["right"], "can_type_prices");
    assert_eq!(answer.body["error"], "price_not_allowed", "{answer:?}");
    shops.close();
}

/// A discount on the whole voucher: what comes off is worth less than what the screen says.
#[tokio::test]
async fn the_approver_sees_what_comes_off() {
    let shops = Shops::open().await;
    let sale = id(&shops
        .ok(
            &shops.owner_in(1).await,
            "POST",
            "/sales",
            json!({ "customer_id": 1, "discount_cents": 450_000, "due_cents": 1_050_000,
        "lines": [{ "product_id": CUP, "qty": 3 }] }),
        )
        .await);
    let line = shops.lines(sale).await[0];
    let wish = id(&shops
        .ok(
            &shops.owner,
            "POST",
            "/corrections",
            less(sale, line, 3, "changed_mind"),
        )
        .await);
    let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
    let done = shops.approve(&shops.dan, wish).await;
    assert_eq!(done["returned_cents"], 1_050_000);
    assert_eq!(shown["now"]["returned_cents"], 1_050_000);
    assert_eq!(shown["sale_discount_cents"], 450_000);
    shops.close();
}

impl Shops {
    async fn prices(&self, product: i64, prices: Value) {
        self.ok(
            &self.owner,
            "PUT",
            &format!("/products/{product}/prices"),
            prices,
        )
        .await;
    }

    fn grant(&self, who: &str, right: &str, on: bool) {
        self.db.run(&format!(
            "UPDATE users SET {right} = {on} WHERE username = '{who}'"
        ));
    }

    async fn shown(&self, who: &str, wish: i64) -> Value {
        self.get(who, &format!("/corrections/{wish}")).await
    }

    async fn unusual(&self) -> Value {
        self.get(&self.owner, "/activity?kind=correction_done,sale")
            .await
    }
}

#[tokio::test]
async fn a_cheap_price_of_the_list_is_told_to_the_owner_as_by_hand() {
    let shops = Shops::open().await;
    shops
        .prices(CUP, json!({ "1": 500_000, "2": 100_000 }))
        .await;
    let more = json!({ "customer_id": 1, "paid_cents": 1_000_000,
        "lines": [{ "product_id": CUP, "qty": 10, "unit_price_cents": 100_000 }] });
    let by_hand = id(&shops.ok(&shops.ann, "POST", "/sales", more.clone()).await);
    let all = shops.unusual().await;
    let line = all
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["ref_id"] == by_hand)
        .unwrap()
        .clone();
    assert_eq!(line["unusual"], json!(["big_discount"]), "by hand");
    let (sale, _, _) = shops.sale(Some(1), 5, 1, 0).await;
    let wish = shops
        .wish(json!({ "sale_id": sale, "reason": "changed_mind", "more": more }))
        .await;
    shops.approve(&shops.dan, wish).await;
    let all = shops.unusual().await;
    assert_eq!(all[0]["kind"], "correction_done");
    assert_eq!(
        all[0]["unusual"],
        json!(["undone", "big_discount"]),
        "by correction"
    );
}

/// The box held 10 when it was sold, and 50 when somebody asked.
#[tokio::test]
async fn a_special_price_is_not_for_a_bigger_pack() {
    let shops = Shops::open().await;
    let owner = shops.owner_in(1).await;
    // A box of 10 for 5,000 as a favour.
    let sale = id(&shops
        .ok(
            &owner,
            "POST",
            "/sales",
            json!({ "customer_id": 1, "paid_cents": 500_000,
        "lines": [{ "product_id": PEN_BOX, "qty": 1, "unit_price_cents": 500_000 }] }),
        )
        .await);
    let line = shops.lines(sale).await[0];
    shops
        .ok(
            &shops.owner,
            "PUT",
            &format!("/products/{PEN_BOX}/link"),
            json!({ "base_product_id": PEN, "units": 50 }),
        )
        .await;
    shops.prices(PEN_BOX, json!({ "1": 4_500_000 })).await;
    shops.grant("ann", "can_see_all_vouchers", true);
    let mut wish = less(sale, line, 1, "typed_wrong");
    wish["more"] = json!({ "customer_id": 1, "paid_cents": 500_000,
        "lines": [{ "product_id": PEN_BOX, "qty": 1, "unit_price_cents": 500_000 }] });
    let wish = shops.wish(wish).await;
    let shown = shops.shown(&shops.dan, wish).await;
    assert_eq!(shown["now"]["right"], "can_type_prices");
    let answer = shops.try_approve(&shops.dan, wish).await;
    assert!(
        !answer.worked(),
        "40 pens more left for nothing, and nobody was told"
    );
}

#[tokio::test]
async fn the_old_price_of_a_smaller_pack_needs_the_right_too() {
    let shops = Shops::open().await;
    let sale = id(&shops.ok(&shops.ann, "POST", "/sales", json!({ "customer_id": 1, "due_cents": 2_700_000, "lines": [{ "product_id": PEN_BOX, "qty": 3 }] })).await);
    let line = shops.lines(sale).await[0];
    shops
        .ok(
            &shops.owner,
            "PUT",
            &format!("/products/{PEN_BOX}/link"),
            json!({ "base_product_id": PEN, "units": 20 }),
        )
        .await;
    shops.prices(PEN_BOX, json!({ "1": 1_800_000 })).await;
    // By hand Ann cannot do it.
    let more = json!({ "customer_id": 1, "due_cents": 1_800_000, "lines": [{ "product_id": PEN_BOX, "qty": 2, "unit_price_cents": 900_000 }] });
    let by_hand = shops.ask(&shops.ann, "POST", "/sales", more.clone()).await;
    assert_eq!(by_hand.body["error"], "price_not_allowed");
    let mut wish = less(sale, line, 3, "typed_wrong");
    wish["more"] = more;
    let wish = shops.wish(wish).await;
    let shown = shops.shown(&shops.dan, wish).await;
    assert_eq!(shown["now"]["right"], "can_type_prices");
    let answer = shops.try_approve(&shops.dan, wish).await;
    assert!(
        !answer.worked(),
        "2 boxes of 20 for the price of 2 boxes of 10"
    );
}

/// A count from before the approval is used to correct the stock after it.
#[tokio::test]
async fn an_older_count_does_not_settle_what_was_not_found() {
    let shops = Shops::open().await;
    // The computer has 100 cups, the shelf 94. Five are sold, one of them is not there.
    let (sale, _, cups) = shops.sale(Some(1), 1, 95, 0).await;
    // Computer 5, shelf 0.
    let mut count = json!({ "lines": [{ "product_id": CUP, "qty": 0 }] });
    seen::look_at_shelf(&shops.db, 1, &mut count);
    shops.ok(&shops.ann, "POST", "/stock-checks", count).await;
    let wish = shops.wish(less(sale, cups, 1, "not_found")).await;
    shops.approve(&shops.dan, wish).await;
    assert_eq!(
        shops
            .get(&shops.ann, "/not-found-goods")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let open = shops.get(&shops.owner, "/stock-checks?open=true").await;
    let line = id(&open[0]["lines"][0]);
    let a = shops
        .ask(
            &shops.owner,
            "POST",
            &format!("/stock-check-lines/{line}/correct"),
            json!({ "came_since_qty": 1, "went_since_qty": 0 }),
        )
        .await;
    assert!(a.worked(), "{a:?}");
    let list = shops.get(&shops.ann, "/not-found-goods").await;
    assert!(
        shops.stock(CUP).await == 0 || list.as_array().unwrap().len() == 1,
        "the computer still has {} that is nowhere, and nobody is told to count: {list}",
        shops.stock(CUP).await
    );
}

#[tokio::test]
async fn goods_nobody_found_can_be_settled_by_the_owner() {
    for many in [false, true] {
        let shops = Shops::open().await;
        let (sale, pens, cups) = shops.sale(Some(1), 5, 2, 0).await;
        let mut b = less(sale, pens, 1, "not_found");
        b["less"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "sale_line_id": cups, "qty": 2, "seen_returned_qty": 0 }));
        let wish = shops.wish(b).await;
        shops.approve(&shops.dan, wish).await;
        assert_eq!(
            shops
                .get(&shops.ann, "/not-found-goods")
                .await
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let line = |p: i64, why: &str| match many {
            false => json!({ "shop_id": 1, "product_id": p, "reason": why, "qty_change": -1 }),
            true => {
                json!({ "shop_id": 1, "reason": why, "note": "n", "lines": [{ "product_id": p, "qty_change": -1 }] })
            }
        };
        let a = shops
            .ask(
                &shops.owner,
                "POST",
                "/stock-adjustments",
                line(CUP, "count"),
            )
            .await;
        assert!(a.worked(), "{a:?}");
        let list = shops.get(&shops.ann, "/not-found-goods").await;
        assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
        assert_eq!(list[0]["product_id"], PEN);
        // The other shop's count says nothing about this one.
        let mut count = json!({ "lines": [{ "product_id": PEN, "qty": 90 }] });
        seen::look_at_shelf(&shops.db, 2, &mut count);
        shops.ok(&shops.cho, "POST", "/stock-checks", count).await;
        assert_eq!(
            shops
                .get(&shops.ann, "/not-found-goods")
                .await
                .as_array()
                .unwrap()
                .len(),
            1
        );
        shops.close();
    }
}

#[tokio::test]
async fn the_same_goods_on_two_lines_are_one_correction() {
    let shops = Shops::open().await;
    let sale = id(&shops.ok(&shops.ann, "POST", "/sales", json!({ "paid_cents": 300_000, "lines": [{ "product_id": PEN, "qty": 1 }, { "product_id": PEN, "qty": 2 }] })).await);
    let l = shops.lines(sale).await;
    let mut b = less(sale, l[0], 1, "not_found");
    b["less"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "sale_line_id": l[1], "qty": 2, "seen_returned_qty": 0 }));
    let wish = shops.wish(b).await;
    shops.approve(&shops.dan, wish).await;
    let list = shops.get(&shops.ann, "/not-found-goods").await;
    assert_eq!(list[0]["qty"], 3);
    assert_eq!(list[0]["times"], 1, "{list}");
}

#[tokio::test]
async fn goods_off_sale_are_not_sold_in_a_larger_number() {
    let shops = Shops::open().await;
    let (sale, _, cups) = shops.sale(Some(1), 5, 3, 0).await;
    let mut b = less(sale, cups, 3, "typed_wrong");
    b["more"] = json!({ "customer_id": 1, "due_cents": 2_000_000, "lines": [{ "product_id": CUP, "qty": 4 }] });
    let wish = shops.wish(b.clone()).await;
    shops
        .db
        .run("UPDATE products SET active = false WHERE id = 2");
    let shown = shops.shown(&shops.dan, wish).await;
    assert_eq!(
        (&shown["now"]["problem"], &shown["now"]["product_id"]),
        (&json!("product_off_sale"), &json!(CUP))
    );
    let a = shops.try_approve(&shops.dan, wish).await;
    assert_eq!(a.body["error"], "product_off_sale");
    shops
        .ok(
            &shops.ann,
            "POST",
            &format!("/corrections/{wish}/withdraw"),
            Value::Null,
        )
        .await;
    let a = shops
        .ask(&shops.ann, "POST", "/corrections", b.clone())
        .await;
    assert_eq!(a.body["error"], "product_off_sale");
    b["more"] = json!({ "customer_id": 2, "due_cents": 1_500_000, "lines": [{ "product_id": CUP, "qty": 2 }, { "product_id": CUP, "qty": 1 }] });
    let wish = shops.wish(b).await;
    shops.approve(&shops.dan, wish).await;
    shops.close();
}

#[tokio::test]
async fn a_discount_needs_the_right_of_whoever_allows_it() {
    let shops = Shops::open().await;
    let (sale, _, cups) = shops.sale(Some(1), 5, 3, 0).await;
    shops.grant("dan", "can_discount", false);
    for more in [
        json!({ "customer_id": 1, "due_cents": 400_000, "discount_cents": 100_000, "lines": [{ "product_id": CUP, "qty": 1 }] }),
        json!({ "customer_id": 1, "due_cents": 400_000, "lines": [{ "product_id": CUP, "qty": 1, "discount_cents": 100_000 }] }),
        json!({ "customer_id": 1, "lines": [{ "product_id": CUP, "qty": 1, "foc": true }] }),
        json!({ "customer_id": 1, "due_cents": 1, "lines": [{ "product_id": CUP, "qty": 1, "unit_price_cents": 1 }] }),
    ] {
        let mut b = less(sale, cups, 1, "typed_wrong");
        b["more"] = more;
        let wish = shops.wish(b).await;
        let shown = shops.shown(&shops.dan, wish).await;
        assert_eq!(shown["now"]["problem"], "forbidden", "{shown}");
        let a = shops.try_approve(&shops.dan, wish).await;
        assert_eq!(a.status, 403, "{a:?}");
        shops
            .ok(
                &shops.dan,
                "POST",
                &format!("/corrections/{wish}/refuse"),
                json!({ "reason": "x" }),
            )
            .await;
    }
    shops.close();
}

#[tokio::test]
async fn an_answer_is_shown_for_three_days() {
    let shops = Shops::open().await;
    shops.db.run("UPDATE shops SET history_days = 1");
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let wish = shops.wish(less(sale, pens, 1, "changed_mind")).await;
    shops.approve(&shops.dan, wish).await;
    for (days, there) in [(2, true), (3, false)] {
        shops.db.run(&format!(
            "UPDATE corrections SET answered_on = {TODAY} - {days}"
        ));
        for who in [&shops.ann, &shops.dan] {
            let n = shops
                .get(who, "/corrections")
                .await
                .as_array()
                .unwrap()
                .len();
            assert_eq!(n == 1, there, "{days}");
        }
        assert_eq!(
            shops
                .get(&shops.owner, "/corrections")
                .await
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn a_special_price_does_not_grow() {
    let shops = Shops::open().await;
    shops.grant("ann", "can_see_all_vouchers", true);
    let owner = shops.owner_in(1).await;
    let sale = id(&shops.ok(&owner, "POST", "/sales", json!({ "customer_id": 1, "paid_cents": 2_000, "lines": [{ "product_id": CUP, "qty": 2, "unit_price_cents": 1_000 }] })).await);
    let l = shops.lines(sale).await[0];
    for (off, on, same, listed) in [(1, 2, 1, false), (1, 1, 2, false), (2, 2, 1, true)] {
        let mut b = less(sale, l, off, "typed_wrong");
        b["more"] = json!({ "customer_id": same, "paid_cents": on * 1_000, "lines": [{ "product_id": CUP, "qty": on, "unit_price_cents": 1_000 }] });
        let wish = shops.wish(b).await;
        let shown = shops.shown(&shops.dan, wish).await;
        assert_eq!(shown["more"]["lines"][0]["listed"], listed);
        let a = shops.try_approve(&shops.dan, wish).await;
        assert_eq!(a.worked(), listed, "{a:?}");
        if !listed {
            shops
                .ok(
                    &shops.dan,
                    "POST",
                    &format!("/corrections/{wish}/refuse"),
                    json!({ "reason": "x" }),
                )
                .await;
        }
    }
    // Split over two lines it is still counted together.
    let new = shops.one("SELECT MAX(id) FROM sales");
    let l = shops.lines(new).await[0];
    let mut b = less(new, l, 1, "typed_wrong");
    b["more"] = json!({ "customer_id": 1, "paid_cents": 2_000, "lines": [{ "product_id": CUP, "qty": 1, "unit_price_cents": 1_000 }, { "product_id": CUP, "qty": 1, "unit_price_cents": 1_000 }] });
    let wish = shops.wish(b).await;
    assert!(!shops.try_approve(&shops.dan, wish).await.worked());
    shops.close();
}

/// The new sale is of somebody else than the order.
#[tokio::test]
async fn another_customer_does_not_get_into_an_order() {
    let shops = Shops::open().await;
    let body = json!({ "customer_id": 1, "lines": [{ "product_id": PEN, "qty": 5 }] });
    let (order, sale, line) = shops.order(body, Some(1), 5).await;
    let mut wish = less(sale, line, 5, "typed_wrong");
    wish["more"] = json!({ "customer_id": 2, "paid_cents": 500_000, "lines": [{ "product_id": PEN, "qty": 5 }] });
    let wish = shops.wish(wish).await;
    shops.approve(&shops.dan, wish).await;
    let shown = shops.get(&shops.ann, &format!("/orders/{order}")).await;
    assert_eq!(shown["sales"].as_array().unwrap().len(), 1, "{shown}");
    assert_eq!(shown["lines"][0]["missing_qty"], 5, "{shown}");
    shops.close();
}

#[tokio::test]
async fn goods_nobody_found_are_listed_for_thirty_days() {
    let shops = Shops::open().await;
    let (sale, pens, _) = shops.sale(Some(1), 5, 1, 0).await;
    let wish = shops.wish(less(sale, pens, 1, "not_found")).await;
    shops.approve(&shops.dan, wish).await;
    for (days, there) in [(29, 1), (30, 0)] {
        shops.db.run(&format!(
            "UPDATE not_found_goods SET business_date = {TODAY} - {days}"
        ));
        let list = shops.get(&shops.ann, "/not-found-goods").await;
        assert_eq!(list.as_array().unwrap().len(), there, "{days} days");
    }
}

/// Both lines have the same price, and only one of them had to be cheaper to get it.
#[tokio::test]
async fn the_order_of_the_lines_hides_no_discount() {
    let shops = Shops::open().await;
    let first = shops.sale(Some(1), 5, 1, 0).await.0;
    let second = shops.sale(Some(1), 5, 1, 0).await.0;
    shops
        .prices(CUP, json!({ "1": 100_000, "2": 20_000 }))
        .await;
    let (few, many) = (
        json!({ "product_id": CUP, "qty": 1, "price_level": 2, "unit_price_cents": 20_000 }),
        json!({ "product_id": CUP, "qty": 4, "price_level": 1, "unit_price_cents": 20_000 }),
    );
    for (sale, lines) in [(first, json!([few, many])), (second, json!([many, few]))] {
        let more = json!({ "customer_id": 1, "paid_cents": 100_000, "lines": lines });
        shops.ok(&shops.ann, "POST", "/sales", more.clone()).await;
        let by_hand = shops.unusual().await[0].clone();
        assert_eq!(by_hand["unusual"], json!(["big_discount"]), "{lines}");
        let wish = json!({ "sale_id": sale, "reason": "changed_mind", "more": more });
        let wish = shops.wish(wish).await;
        shops.approve(&shops.dan, wish).await;
        let told = shops.unusual().await[0].clone();
        assert_eq!(
            told["unusual"],
            json!(["undone", "big_discount"]),
            "{lines}"
        );
    }
    shops.close();
}

#[tokio::test]
async fn a_price_that_came_on_the_list_since_needs_no_right() {
    let shops = Shops::open().await;
    let (sale, _, _) = shops.sale(Some(1), 5, 1, 0).await;
    let more = json!({ "customer_id": 1, "paid_cents": 12_300,
        "lines": [{ "product_id": CUP, "qty": 1, "unit_price_cents": 12_300 }] });
    let wish = shops
        .wish(json!({ "sale_id": sale, "reason": "changed_mind", "more": more }))
        .await;
    let now = shops.shown(&shops.dan, wish).await["now"].clone();
    assert_eq!(now["right"], "can_type_prices");
    shops
        .prices(CUP, json!({ "1": 500_000, "2": 12_300 }))
        .await;
    let now = shops.shown(&shops.dan, wish).await["now"].clone();
    assert_eq!(
        (&now["problem"], &now["right"]),
        (&json!(null), &json!(null))
    );
    shops.approve(&shops.dan, wish).await;
    shops.close();
}

/// The box held ten pens, and holds ten cups by now.
#[tokio::test]
async fn a_box_of_other_goods_needs_a_new_price() {
    let shops = Shops::open().await;
    let (sale, _, _) = shops.sale(Some(1), 5, 1, 0).await;
    let more = json!({ "customer_id": 1, "paid_cents": 900_000,
        "lines": [{ "product_id": PEN_BOX, "qty": 1 }] });
    let wish = shops
        .wish(json!({ "sale_id": sale, "reason": "changed_mind", "more": more }))
        .await;
    let link = json!({ "base_product_id": CUP, "units": 10 });
    let path = format!("/products/{PEN_BOX}/link");
    shops.ok(&shops.owner, "PUT", &path, link).await;
    let now = shops.shown(&shops.dan, wish).await["now"].clone();
    assert_eq!(now["problem"], "pack_changed");
    let answer = shops.try_approve(&shops.dan, wish).await;
    assert_eq!(answer.body["error"], "pack_changed");
    shops.close();
}

/// One box of ten comes off, and one of fifty would go out.
#[tokio::test]
async fn a_bigger_box_off_sale_is_not_the_same_goods() {
    let shops = Shops::open().await;
    let sale = json!({ "customer_id": 1, "paid_cents": 900_000,
        "lines": [{ "product_id": PEN_BOX, "qty": 1 }] });
    let sale = id(&shops.ok(&shops.ann, "POST", "/sales", sale).await);
    let line = shops.lines(sale).await[0];
    let link = json!({ "base_product_id": PEN, "units": 50 });
    let path = format!("/products/{PEN_BOX}/link");
    shops.ok(&shops.owner, "PUT", &path, link).await;
    shops.db.run(&format!(
        "UPDATE products SET active = FALSE WHERE id = {PEN_BOX}"
    ));
    let mut wish = less(sale, line, 1, "typed_wrong");
    wish["more"] = json!({ "customer_id": 1, "paid_cents": 900_000, "discount_cents": 0,
        "lines": [{ "product_id": PEN_BOX, "qty": 1, "unit_price_cents": 900_000 }] });
    shops
        .refused(&shops.ann, "/corrections", wish, 422, "product_off_sale")
        .await;
    shops.close();
}

#[tokio::test]
async fn the_new_sale_keeps_the_salesperson() {
    let shops = Shops::open().await;
    for name in ["First", "Second"] {
        let person = json!({ "name": name, "shop_id": 1, "joined": "2026-01-01",
                             "monthly_pay_cents": null, "active": true });
        shops.ok(&shops.owner, "POST", "/people", person).await;
    }
    // Left out, as by an older app, it stays. Another one can be chosen.
    for (chosen, name) in [(Value::Null, "First"), (json!(2), "Second")] {
        let body = json!({ "paid_cents": 100_000, "salesperson_id": 1,
                           "lines": [{ "product_id": PEN, "qty": 1 }] });
        let sale = id(&shops.ok(&shops.ann, "POST", "/sales", body).await);
        let line = shops.lines(sale).await[0];
        let mut wish = less(sale, line, 1, "typed_wrong");
        wish["more"] = json!({ "paid_cents": 500_000, "salesperson_id": chosen,
                               "lines": [{ "product_id": CUP, "qty": 1 }] });
        let wish = shops.wish(wish).await;
        let shown = shops.get(&shops.dan, &format!("/corrections/{wish}")).await;
        assert_eq!(shown["more"]["salesperson"], name);
        shops.approve(&shops.dan, wish).await;
        let sales = shops.get(&shops.ann, "/sales").await;
        assert_eq!(sales[0]["salesperson"], name);
        assert_eq!(sales[1]["salesperson"], "First");
    }
    let body = json!({ "paid_cents": 100_000, "lines": [{ "product_id": PEN, "qty": 1 }] });
    let sale = id(&shops.ok(&shops.ann, "POST", "/sales", body).await);
    let mut wish = less(sale, shops.lines(sale).await[0], 1, "typed_wrong");
    wish["more"] = json!({ "paid_cents": 500_000, "salesperson_id": 99,
                           "lines": [{ "product_id": CUP, "qty": 1 }] });
    shops
        .refused(&shops.ann, "/corrections", wish, 422, "unknown_reference")
        .await;
    shops.close();
}

#[tokio::test]
async fn a_correction_does_not_tell_a_hidden_salesperson() {
    let shops = Shops::open().await;
    let person = json!({ "name": "First", "shop_id": 1, "joined": "2026-01-01",
                         "monthly_pay_cents": null, "active": true });
    shops.ok(&shops.owner, "POST", "/people", person).await;
    let body = json!({ "paid_cents": 100_000, "salesperson_id": 1,
                       "lines": [{ "product_id": PEN, "qty": 1 }] });
    let sale = id(&shops.ok(&shops.ann, "POST", "/sales", body).await);
    let mut wish = less(sale, shops.lines(sale).await[0], 1, "typed_wrong");
    wish["more"] = json!({ "paid_cents": 500_000, "lines": [{ "product_id": CUP, "qty": 1 }] });
    // The owner asks, so nothing here says that it was Ann's sale.
    let wish = id(&shops.ok(&shops.owner, "POST", "/corrections", wish).await);
    let setup = Setup::new(&shops.app, &shops.db);
    let dan = setup.login("dan", Some(1)).await;
    let found = shops.get(&dan, "/sales/by-number/A-S-000001").await;
    assert_eq!(found["sold_by"], Value::Null);
    assert_eq!(found["salesperson"], Value::Null);
    let shown = shops.get(&dan, &format!("/corrections/{wish}")).await;
    assert_eq!(shown["more"]["salesperson"], Value::Null, "{shown}");
    // The new sale has it all the same, and goods that only come off have nothing to hide.
    shops.approve(&shops.dan, wish).await;
    assert_eq!(
        shops.one("SELECT COUNT(*) FROM sales WHERE salesperson_id = 1"),
        2
    );
    let body = json!({ "paid_cents": 100_000, "lines": [{ "product_id": PEN, "qty": 1 }] });
    let sale = id(&shops.ok(&shops.ann, "POST", "/sales", body).await);
    let wish = less(sale, shops.lines(sale).await[0], 1, "typed_wrong");
    let wish = id(&shops.ok(&shops.owner, "POST", "/corrections", wish).await);
    let shown = shops.get(&dan, &format!("/corrections/{wish}")).await;
    assert_eq!(shown["more"], Value::Null);
    shops.close();
}

/// Money that a customer paid ahead, and goods of theirs that came back, can have paid for a sale
/// that was typed wrong. No money came in for it, so none goes out when it is mended.
#[tokio::test]
async fn what_was_paid_ahead_stays_when_a_sale_is_mended() {
    for (new_buyer, by_hand) in [(1, false), (2, false), (1, true), (2, true)] {
        let shops = Shops::open().await;
        let owner = shops.owner_in_a().await;
        let money = json!({ "amount_cents": 200_000, "keep_rest": true });
        let pay = "/customers/1/receipts";
        shops.ok(&owner, "POST", pay, money).await;
        // 1,000,000, of which 200,000 was paid ahead, and another one of 300,000.
        let buy = |buyer: i64, qty: i64, due: i64, less: i64| {
            json!({ "customer_id": buyer, "paid_cents": 0, "due_cents": due,
                    "lines": [{ "product_id": PEN, "qty": qty, "discount_cents": less }] })
        };
        let wrong = shops
            .ok(&owner, "POST", "/sales", buy(1, 10, 1_000_000, 0))
            .await;
        assert_eq!(wrong["from_ahead_cents"], 200_000);
        shops
            .ok(&owner, "POST", "/sales", buy(1, 3, 300_000, 0))
            .await;
        let drawer = shops.get(&owner, "/cash-day?shop_id=1").await["expected_cents"].clone();

        let line = shops.get(&owner, &format!("/sales/{}", wrong["id"])).await["lines"][0]["id"]
            .as_i64()
            .unwrap();
        let sale = wrong["id"].as_i64().unwrap();
        let mut wish = less(sale, line, 10, "typed_wrong");
        // It was 900,000.
        let right = buy(new_buyer, 10, 900_000, 100_000);
        if by_hand {
            let back = json!({ "sale_id": sale, "only_this_sale": true, "lines": wish["less"],
                               "seen_refund_cents": 200_000 });
            let back = shops.ok(&owner, "POST", "/returns", back).await;
            assert_eq!(
                (&back["refund_cents"], &back["ahead_cents"]),
                (&json!(0), &json!(200_000))
            );
            shops.ok(&owner, "POST", "/sales", right).await;
        } else {
            wish["more"] = right;
            let wish = shops.ok(&owner, "POST", "/corrections", wish).await["id"].clone();
            let path = format!("/corrections/{wish}");
            let now = shops.get(&owner, &path).await["now"].clone();
            assert_eq!(
                (&now["refund_cents"], &now["ahead_cents"]),
                (&json!(0), &json!(200_000))
            );
            let done = json!({ "seen_refund_cents": 0 });
            let done = shops
                .ok(&owner, "POST", &format!("{path}/approve"), done)
                .await;
            assert_eq!(
                (&done["refund_cents"], &done["ahead_cents"]),
                (&json!(0), &json!(200_000))
            );
            assert_eq!(shops.get(&owner, &path).await["ahead_cents"], 200_000);
        }
        // The money is used up in any case, because the customer owes more than that.
        let owed = match new_buyer {
            1 => [1_000_000, 0],
            _ => [100_000, 900_000],
        };
        for (customer, due) in [1, 2].into_iter().zip(owed) {
            assert_eq!(
                shops
                    .get(&owner, &format!("/customers/{customer}/due"))
                    .await,
                json!({ "due_cents": due, "ahead_cents": 0 }),
                "customer {customer}, new sale for {new_buyer}, by hand: {by_hand}"
            );
        }
        let after = shops.get(&owner, "/cash-day?shop_id=1").await["expected_cents"].clone();
        assert_eq!(after, drawer);
        shops.close();
    }
}

/// The money that came in for it goes back first, and never more than that.
#[tokio::test]
async fn a_mended_sale_hands_back_what_was_paid_for_it_and_keeps_the_rest() {
    let shops = Shops::open().await;
    let owner = shops.owner_in_a().await;
    let goods = |qty: i64| json!({ "customer_id": 1, "lines": [{ "product_id": PEN, "qty": qty, "unit_price_cents": 100_000 }] });
    let sale = json!({ "customer_id": 1, "paid_cents": 500_000, "due_cents": 500_000,
                       "lines": [{ "product_id": PEN, "qty": 10 }] });
    let sale = shops.ok(&owner, "POST", "/sales", sale).await["id"].clone();
    // Other goods that came back take 300,000 off it.
    shops.ok(&owner, "POST", "/returns", goods(3)).await;
    let line = shops.get(&owner, &format!("/sales/{sale}")).await["lines"][0]["id"].clone();
    let back = |before: i64, qty: i64, left: i64| {
        json!({ "sale_id": sale, "only_this_sale": true, "seen_refund_cents": left,
                "lines": [{ "sale_line_id": line, "qty": qty, "seen_returned_qty": before }] })
    };
    // 200,000 is still owed for it.
    for (before, qty, left, money, ahead) in [
        (0, 3, 100_000, 100_000, 0),
        (3, 5, 500_000, 400_000, 100_000),
        (8, 2, 200_000, 0, 200_000),
    ] {
        let back = shops
            .ok(&owner, "POST", "/returns", back(before, qty, left))
            .await;
        assert_eq!(
            (&back["refund_cents"], &back["ahead_cents"]),
            (&json!(money), &json!(ahead)),
            "{back}"
        );
    }
    assert_eq!(
        shops.get(&owner, "/customers/1/due").await,
        json!({ "due_cents": 0, "ahead_cents": 300_000 })
    );
    shops.close();
}
