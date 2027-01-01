//! Who did what and when: every change leaves one line, and only the owner reads them.

mod common;

use common::lab::{
    Answer, Ask, CLERK, CLERK_OFFLINE, CUP, Copy, OWNER_OFFLINE_IN_C, PEN, PEN_BOX, PHONE, World,
    send,
};
use embryo_lite::{App, router};
use serde_json::{Value, json};

/// Who a line is of, its kind, and why it is unusual.
type Line = (i64, String, Option<Vec<String>>);

fn lines(db: &Copy, after: i64) -> Vec<Line> {
    let sql = format!("SELECT user_id, kind, unusual FROM activity WHERE id > {after} ORDER BY id");
    db.query(&sql, |row| (row.get(0), row.get(1), row.get(2)))
}

fn newest(db: &Copy) -> i64 {
    db.query("SELECT COALESCE(MAX(id), 0) FROM activity", |row| {
        row.get(0)
    })[0]
}

/// Why the owner should look at it, for changes that undo something.
fn expected(ask: &Ask) -> Option<&'static [&'static str]> {
    let undone = ask.path.ends_with("/void") || !ask.body["replaces_id"].is_null();
    match () {
        () if undone && ask.path == "/purchases" => Some(&["undone", "price_changed"]),
        () if undone => Some(&["undone"]),
        () => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_change_leaves_one_line_of_the_right_account() {
    let world = World::open().await;
    let changes = world.changes();
    world.close();
    let owner = 1;
    let clerk = 2;
    // After the one in A.
    let phone = 4;
    let mut wrong = Vec::new();
    for ask in &changes {
        let shops = world.copy();
        let before = newest(&shops);
        let first = shops.send("once", ask).await;
        assert!(first.worked(), "{}: {first:?}", ask.name);
        let left = lines(&shops, before);
        let user = match ask.who {
            CLERK | CLERK_OFFLINE => clerk,
            PHONE => phone,
            _ => owner,
        };
        match &left[..] {
            [(who, _, unusual)] if *who == user => {
                if let Some(why) = expected(ask)
                    && unusual.as_deref().unwrap_or_default() != why
                {
                    wrong.push(format!("{}: unusual {unusual:?}", ask.name));
                }
            }
            _ => wrong.push(format!("{}: {left:?}", ask.name)),
        }
        // Its answer got lost, so it is sent again.
        let again = shops.send("once", ask).await;
        assert!(again.status < 500, "{}: {again:?}", ask.name);
        if lines(&shops, before) != left {
            wrong.push(format!("{}: another line when sent again", ask.name));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

struct Shops {
    app: axum::Router,
    world: World,
    asked: std::cell::Cell<usize>,
}

impl Shops {
    async fn open() -> Self {
        let world = World::open().await;
        let app = router(App::open(&world.db.address).unwrap());
        let asked = std::cell::Cell::new(0);
        Self { app, world, asked }
    }

    async fn ask(&self, who: usize, method: &'static str, path: &str, body: Value) -> Answer {
        let key = self.asked.get();
        self.asked.set(key + 1);
        let path = path.to_owned();
        let ask = Ask {
            name: "activity",
            who,
            method,
            path,
            body,
        };
        send(
            &self.app,
            &self.world.tokens[who],
            &format!("activity-{key}"),
            &ask,
        )
        .await
    }

    async fn ok(&self, who: usize, method: &'static str, path: &str, body: Value) -> Value {
        let answer = self.ask(who, method, path, body.clone()).await;
        assert!(answer.worked(), "{method} {path} {body}: {answer:?}");
        answer.body
    }

    async fn list(&self, filter: &str) -> Vec<Value> {
        let list = self
            .ok(0, "GET", &format!("/activity{filter}"), Value::Null)
            .await;
        list.as_array().unwrap().clone()
    }

    fn held(&self, product: i64, shop: i64) -> i64 {
        let sql = format!(
            "SELECT COALESCE(SUM(qty), 0)::BIGINT FROM stock
             WHERE product_id = {product} AND shop_id = {shop}"
        );
        self.world.db.query(&sql, |row| row.get(0))[0]
    }

    async fn sell(&self, who: usize, body: Value) -> Value {
        self.ok(who, "POST", "/sales", body).await;
        self.list("").await[0].clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sale_says_how_much_was_given_away_and_what_was_not_there() {
    let shops = Shops::open().await;
    let line = |qty: i64, more: Value| {
        let mut line = json!({ "product_id": PEN, "qty": qty });
        line.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        line
    };
    let held = "SELECT qty FROM stock WHERE product_id = 1 AND shop_id = 2";
    let held = shops.world.db.query(held, |row| row.get::<_, i64>(0))[0];
    let more = json!({ "shop_id": 2, "product_id": PEN, "reason": "count", "seen_qty": held,
                       "qty_change": 100, "unit_cost_cents": 300 });
    shops.ok(1, "POST", "/stock-adjustments", more).await;
    let usual = shops
        .sell(
            1,
            json!({ "paid_cents": 1_000, "lines": [line(1, json!({}))] }),
        )
        .await;
    assert_eq!(usual["unusual"], Value::Null, "{usual}");
    assert_eq!(
        (&usual["kind"], &usual["amount_cents"]),
        (&json!("sale"), &json!(1_000))
    );
    assert_eq!(
        (&usual["username"], &usual["shop"]),
        (&json!("owner"), &json!("Shop B"))
    );
    // 9% off, and 10%.
    for (discount, why) in [(180, Value::Null), (200, json!(["big_discount"]))] {
        let body = json!({ "paid_cents": 2_000 - discount, "discount_cents": discount,
                           "lines": [line(2, json!({}))] });
        let told = shops.sell(1, body).await;
        assert_eq!(told["unusual"], why, "{told}");
        assert_eq!(told["detail"]["discount_cents"], discount);
    }
    // The same in other ways: one of ten off a line, one free, a price typed too low.
    for (paid, lines) in [
        (900, json!([line(1, json!({ "discount_cents": 100 }))])),
        (
            1_000,
            json!([line(1, json!({})), line(1, json!({ "foc": true }))]),
        ),
        (850, json!([line(1, json!({ "unit_price_cents": 850 }))])),
    ] {
        let told = shops
            .sell(1, json!({ "paid_cents": paid, "lines": lines }))
            .await;
        assert_eq!(told["unusual"], json!(["big_discount"]), "{told}");
    }
    // Once, until there is stock again. A shop that knows its stock badly would hear of nothing
    // else.
    let many = json!({ "paid_cents": 500_000, "lines": [line(500, json!({}))] });
    for why in [json!(["below_zero"]), Value::Null] {
        let told = shops.sell(1, many.clone()).await;
        assert_eq!(told["unusual"], why, "{told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stock_and_prices_changed_by_hand_are_unusual() {
    let shops = Shops::open().await;
    let held = shops.world.db.query(
        "SELECT qty FROM stock WHERE product_id = 1 AND shop_id = 1",
        |row| row.get::<_, i64>(0),
    )[0];
    let mut seen = held;
    for (change, why) in [(3, Value::Null), (-2, json!(["stock_reduced"]))] {
        let body = json!({ "shop_id": 1, "product_id": PEN, "reason": "count", "note": "Shelf",
                           "qty_change": change, "unit_cost_cents": 300, "seen_qty": seen });
        shops.ok(1, "POST", "/stock-adjustments", body).await;
        seen += change;
        let told = &shops.list("").await[0];
        assert_eq!(told["kind"], "stock_correction");
        assert_eq!(told["unusual"], why);
        // Where the stock is, not where the owner sits.
        assert_eq!(told["shop"], "Shop A");
        assert_eq!(told["label"], "PEN Pen");
        assert_eq!(
            told["detail"],
            json!({ "reason": "count", "note": "Shelf",
                    "goods": [{ "product": "PEN Pen", "qty_change": change }] })
        );
    }
    let path = format!("/products/{CUP}/prices");
    shops.ok(0, "PUT", &path, json!({ "1": 1_200 })).await;
    let told = shops.list("?unusual=price_changed").await[0].clone();
    assert_eq!(
        told["detail"]["prices"],
        json!([{ "product": "CUP Cup", "level": 1, "old_cents": 1_000, "new_cents": 1_200 }])
    );
    // It is that already.
    shops.ok(0, "PUT", &path, json!({ "1": 1_200 })).await;
    assert_eq!(shops.list("").await[0], told);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_says_what_it_was_before() {
    let shops = Shops::open().await;
    let staff = shops.ok(0, "GET", "/staff", Value::Null).await[0].clone();
    let mut body = staff.clone();
    let id = body.as_object_mut().unwrap().remove("id").unwrap();
    body.as_object_mut().unwrap().remove("username");
    body["user_id"] = id;
    body["can_change_prices"] = json!(true);
    body["shop_ids"] = json!([1, 2]);
    shops.ok(0, "PUT", "/staff", body).await;
    let told = &shops.list("?kind=account_change").await[0];
    assert_eq!(told["label"], "clerk");
    assert_eq!(
        told["detail"]["changes"],
        json!({ "can_change_prices": [false, true], "shops": [["B"], ["A", "B"]] })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_can_be_narrowed_and_paged() {
    let shops = Shops::open().await;
    shops.world.db.run(
        "INSERT INTO activity (at, user_id, shop_id, kind, unusual)
         SELECT 1000000 + n / 7, 1 + n % 2, 1 + n % 3, CASE n % 5 WHEN 0 THEN 'sale' ELSE 'expense' END,
                CASE n % 10 WHEN 0 THEN ARRAY['undone'] END
         FROM GENERATE_SERIES(1, 250) n",
    );
    // 1,000,000 seconds after 1970 it was 20:16 in Yangon.
    let day = "from=1970-01-12&to=1970-01-12";
    let mut seen = Vec::new();
    let mut before = String::new();
    loop {
        let page = shops.list(&format!("?{day}{before}")).await;
        let Some(last) = page.last() else { break };
        before = format!("&before_id={}", last["id"]);
        seen.extend(page);
    }
    let order: Vec<(i64, i64)> = (seen.iter())
        .map(|row| (row["at"].as_i64().unwrap(), row["id"].as_i64().unwrap()))
        .collect();
    assert_eq!(order.len(), 250);
    assert!(order.is_sorted_by(|one, next| one > next));
    for (filter, count) in [
        ("&kind=sale", 50),
        ("&kind=sale,expense&user_id=2&shop_id=1", 42),
        ("&unusual=true", 25),
        ("&unusual=undone&user_id=1", 25),
        ("&unusual=below_zero", 0),
        ("&user_id=99", 0),
    ] {
        let found = shops.list(&format!("?{day}{filter}")).await.len();
        assert_eq!(found, count, "{filter}");
    }
    assert_eq!(shops.list("?from=1970-01-11&to=1970-01-11").await.len(), 0);
    let path = format!("/activity/accounts?{day}");
    let accounts = shops.ok(0, "GET", &path, Value::Null).await;
    assert_eq!(accounts[0]["username"], "owner");
    assert_eq!(accounts[1]["username"], "clerk");
    assert_eq!(
        (&accounts[0]["lines"], &accounts[0]["unusual"]),
        (&json!(125), &json!(25))
    );
    for wrong in [
        "?kind=nothing",
        "?unusual=maybe",
        "?from=2020-01-01&to=2022-01-01",
        "?from=2020-01-02&to=2020-01-01",
        "?user=1",
    ] {
        let answer = shops
            .ask(0, "GET", &format!("/activity{wrong}"), Value::Null)
            .await;
        assert!([400, 422].contains(&answer.status), "{wrong}: {answer:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_in_and_selling_without_the_server_are_told_of() {
    let shops = Shops::open().await;
    let login = json!({ "username": "clerk", "password": "long-password" });
    let token = shops.ok(0, "POST", "/login", login).await["token"].clone();
    let told = &shops.list("").await[0];
    assert_eq!(
        (&told["kind"], &told["username"], &told["shop"]),
        (&json!("sign_in"), &json!("clerk"), &json!("Shop B"))
    );
    assert_eq!(told["detail"], json!({ "how": "password" }));
    let ask = Ask {
        name: "leave",
        who: 0,
        method: "POST",
        path: "/logout".into(),
        body: Value::Null,
    };
    for _ in 0..2 {
        send(&shops.app, token.as_str().unwrap(), "leaving", &ask).await;
    }
    let list = shops.list("").await;
    assert_eq!(
        (&list[0]["kind"], &list[1]["kind"]),
        (&json!("sign_out"), &json!("sign_in"))
    );
    let sold = shops.world.db.query(
        "SELECT p.created_at FROM offline_passes p ORDER BY id DESC LIMIT 1",
        |row| row.get::<_, i64>(0),
    )[0];
    let sale = json!({ "place": 1, "sold_at": sold, "paid_cents": 1_000, "lines": [
        { "product_id": PEN, "qty": 1, "price_level": 1, "unit_price_cents": 1_000 }] });
    shops
        .ok(OWNER_OFFLINE_IN_C, "POST", "/offline-sales", sale)
        .await;
    let told = &shops.list("").await[0];
    assert_eq!(
        (&told["kind"], &told["shop"], &told["detail"]["sold_at"]),
        (&json!("sale"), &json!("Shop C"), &json!(sold))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_reads_it() {
    let shops = Shops::open().await;
    shops.world.db.run(
        "UPDATE users SET can_see_totals = true, can_see_profit = true, can_see_all_vouchers = true
         WHERE username = 'clerk'",
    );
    for path in ["/activity", "/activity/accounts"] {
        let answer = shops.ask(CLERK, "GET", path, Value::Null).await;
        assert_eq!(answer.status, 403, "{path}: {answer:?}");
        let answer = shops.ask(CLERK_OFFLINE, "GET", path, Value::Null).await;
        assert_eq!(answer.status, 401, "{path}: {answer:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_counts_in_the_shop_it_is_about_and_not_where_the_owner_signed_in() {
    let shops = Shops::open().await;
    let ids = shops.world.ids.clone();
    let reason = json!({ "reason": "Twice" });
    for (path, kind) in [
        (
            format!("/arrivals/{}/cancel", ids.other_arrival),
            "arrival_cancel",
        ),
        (format!("/orders/{}/cancel", ids.order), "order_cancel"),
        (
            format!("/sale-steps/{}/take-back", ids.step),
            "sale_step_back",
        ),
    ] {
        shops.ok(0, "POST", &path, reason.clone()).await;
        let told = &shops.list("?shop_id=2").await[0];
        assert_eq!(told["kind"], kind, "{told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_changes_nothing_on_the_screen_yet_is_told_of_too() {
    let shops = Shops::open().await;
    // The box has a price of its own that is what ten pieces cost. Without it, it follows them.
    for (product, price) in [(PEN_BOX, 9_000), (PEN, 900)] {
        let path = format!("/products/{product}/prices");
        shops.ok(1, "PUT", &path, json!({ "1": price })).await;
    }
    let path = format!("/products/{PEN_BOX}/prices");
    for _ in 0..2 {
        shops.ok(1, "PUT", &path, json!({ "1": null })).await;
        let told = &shops.list("").await[..2];
        assert_eq!(told[0]["detail"]["prices"][0]["new_cents"], 9_000);
        assert_eq!(told[0]["ref_id"], PEN_BOX);
        assert_eq!(told[1]["ref_id"], PEN);
    }
    // The usual sale was saved, but the till never heard of it and sends its slip as well.
    let sold = shops.world.db.query(
        "SELECT p.created_at FROM offline_passes p ORDER BY id DESC LIMIT 1",
        |row| row.get::<_, i64>(0),
    )[0];
    let more = json!({ "shop_id": 3, "product_id": CUP, "reason": "count", "qty_change": 5,
                       "unit_cost_cents": 300, "seen_qty": shops.held(CUP, 3) });
    shops.ok(1, "POST", "/stock-adjustments", more).await;
    let line = json!({ "product_id": CUP, "qty": 1, "price_level": 1, "unit_price_cents": 700 });
    let sale = json!({ "paid_cents": 700, "lines": [line] });
    let mut slip = sale.clone();
    slip["place"] = json!(1);
    slip["sold_at"] = json!(sold);
    for (who, path, body, kind) in [
        (2, "/sales", &sale, "sale"),
        (
            OWNER_OFFLINE_IN_C,
            "/offline-sales",
            &slip,
            "offline_linked",
        ),
        (
            OWNER_OFFLINE_IN_C,
            "/offline-sales",
            &slip,
            "offline_linked",
        ),
    ] {
        let ask = Ask {
            name: "slip",
            who,
            method: "POST",
            path: path.into(),
            body: body.clone(),
        };
        let token = &shops.world.tokens[who];
        let answer = send(&shops.app, token, "the-same", &ask).await;
        assert!(answer.worked(), "{path}: {answer:?}");
        let told = shops.list("?shop_id=3").await;
        assert_eq!(told[0]["kind"], kind, "{told:?}");
        assert_eq!(told[(kind != "sale") as usize]["kind"], "sale");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_window_checks_order_and_fetches_one_large_change() {
    let shops = Shops::open().await;
    let path = "/activity?from=1970-01-12&to=1970-01-12&kind=sale";
    let get = |suffix: &str| {
        let path = format!("{path}{suffix}");
        let shops = &shops;
        async move { shops.ok(0, "GET", &path, Value::Null).await }
    };
    assert_eq!(get("&known=").await, Value::Null);
    shops.world.db.run(
        "INSERT INTO activity (at,user_id,kind,detail)
         SELECT 1000000+n,1,'sale',json_build_object('note', repeat('x',2000))
         FROM generate_series(1,101) n",
    );
    let page = get("&compact=true&known=").await;
    assert_eq!(page.as_array().unwrap().len(), 100);
    assert_eq!(page[0]["detail"], json!({"deferred":true}));
    let first = get(&format!("&id={}", page[0]["id"])).await;
    assert_eq!(first.as_array().unwrap().len(), 1);
    assert_eq!(first[0]["detail"]["note"], "x".repeat(2000));
    let ids = page
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].to_string())
        .collect::<Vec<_>>()
        .join(",");
    let known = format!("&compact=true&known={ids}");
    assert_eq!(get(&known).await, Value::Null);
    assert_eq!(get(&format!("{known}&shop_id=1")).await, json!([]));
    assert!(get(&format!("{known}&live=true")).await["today"].is_string());
    let sale = shops.world.ids.credit_sale;
    let sold = shops
        .ok(0, "GET", &format!("/sales/{sale}"), Value::Null)
        .await;
    let watch = format!(
        "{known}&watch=sale,{sale},{},{},{}",
        sold["paid_cents"], sold["credited_cents"], sold["returned_cents"]
    );
    assert_eq!(get(&format!("{watch},0")).await, Value::Null);
    assert_eq!(get(&format!("{watch},1")).await, json!({"refresh":true}));
    let other = shops
        .ask(CLERK, "GET", &format!("{path}{known}"), Value::Null)
        .await;
    assert_eq!(other.status, 403);
    shops
        .world
        .db
        .run("INSERT INTO activity(at,user_id,kind) VALUES(1000099,1,'sale')");
    let changed = get(&known).await;
    assert_eq!(changed[0], page[0]);
    assert_ne!(changed[2], page[2]);
    assert_eq!(changed, get("&compact=true").await);
    for bad in ["-1", "1,,2", "0", "1,2,x", &format!("{ids},1")] {
        assert_eq!(
            shops
                .ask(0, "GET", &format!("{path}&known={bad}"), Value::Null)
                .await
                .status,
            422
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn activity_page_preserves_escaped_text_nulls_and_nested_json_when_a_balance_changes() {
    let shops = Shops::open().await;
    shops.world.db.run(
        r#"INSERT INTO activity(at,user_id,kind,label,detail,unusual)
        VALUES (1000001,1,'sale','စာအုပ် "A"', '{"items":[null,{"a":"b\\c"}]}', ARRAY['big_discount']),
               (1000000,1,'sale',NULL,NULL,NULL)"#,
    );
    let path = "/activity?from=1970-01-12&to=1970-01-12&kind=sale";
    let rows = shops.ok(0, "GET", path, Value::Null).await;
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["label"], "စာအုပ် \"A\"");
    assert_eq!(rows[0]["detail"], json!({"items":[null,{"a":"b\\c"}]}));
    assert_eq!(rows[0]["unusual"], json!(["big_discount"]));
    for field in [
        "shop",
        "shop_id",
        "detail",
        "unusual",
        "amount_cents",
        "label",
        "about",
        "ref_id",
    ] {
        assert_eq!(rows[1].get(field), Some(&Value::Null));
    }
    let refresh = format!(
        "{path}&compact=true&known=&watch=sale,{},0,0,0,1",
        shops.world.ids.credit_sale
    );
    assert_eq!(
        shops.ok(0, "GET", &refresh, Value::Null).await,
        json!({"refresh":true,"rows":rows})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn history_cannot_void_money_moved_to_a_corrected_purchase() {
    // Another amount, and the same one: then only the purchase tells that it is another payment.
    for paid in [300, 500] {
        let shops = Shops::open().await;
        let events = shops.list("?kind=supplier_payment&compact=true").await;
        let payment = shops.world.ids.supplier_payment;
        let event = events.iter().find(|a| a["ref_id"] == payment).unwrap();
        let path = format!("/supplier-payments/{payment}/void");
        let body = json!({"reason":"duplicate","activity_id":event["id"]});
        let correction = json!({"supplier_id":1,"replaces_id":shops.world.ids.debt_purchase,
            "reason":"wrong quantity","paid_cents":paid,
            "lines":[{"product_id":PEN,"qty":4,"unit_price_cents":401}]});
        let new = shops.ok(1, "POST", "/purchases", correction).await;
        let denied = shops.ask(1, "POST", &path, body).await;
        assert_eq!(denied.body["error"], "changed_since");
        let bought = shops
            .ok(1, "GET", &format!("/purchases/{}", new["id"]), Value::Null)
            .await;
        assert_eq!(bought["paid_cents"], paid);
        assert_eq!(bought["payments"][0]["id"], payment);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleted_group_history_preserves_ambiguous_names_and_empty_values() {
    let shops = Shops::open().await;
    let group = json!({"name":"A - Goods","code":"","remark":"Shelf B"});
    let id = shops.ok(0, "POST", "/product-groups", group.clone()).await["id"].clone();
    let sub = json!({"name":"Blue","group_id":id});
    let child = shops.ok(0, "POST", "/product-subgroups", sub.clone()).await["id"].clone();
    let delete = |route: &str, id: &Value| format!("/{route}/{id}?version=1");
    shops
        .ok(
            0,
            "DELETE",
            &delete("product-subgroups", &child),
            Value::Null,
        )
        .await;
    let before = shops.list("?kind=product_subgroup_delete").await[0]["detail"]["before"].clone();
    assert_eq!(before, sub);
    let restored = shops.ok(0, "POST", "/product-subgroups", before).await;
    shops
        .ok(
            0,
            "DELETE",
            &delete("product-subgroups", &restored["id"]),
            Value::Null,
        )
        .await;
    shops
        .ok(0, "DELETE", &delete("product-groups", &id), Value::Null)
        .await;
    let before = shops.list("?kind=product_group_delete").await[0]["detail"]["before"].clone();
    assert_eq!(before, group);
    let restored = shops.ok(0, "POST", "/product-groups", before).await;
    assert_ne!(restored["id"], id);
    assert_eq!(restored["group"], group["name"]);
    assert!(
        !shops
            .ask(0, "POST", "/product-groups", group)
            .await
            .worked()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn voiding_history_rechecks_payments_and_refunds_after_confirmation() {
    let shops = Shops::open().await;
    let ids = &shops.world.ids;
    for (route, id, children, paid) in [
        ("purchases", ids.debt_purchase, "payments", "paid_cents"),
        (
            "purchase-returns",
            ids.open_return,
            "refunds",
            "received_cents",
        ),
    ] {
        let path = format!("/{route}/{id}");
        let seen = |v: &Value| {
            json!({"reason":"wrong order","seen_settlement":{
            "ids":v[children].as_array().unwrap().iter().map(|p| &p["id"]).collect::<Vec<_>>(),
            "paid_cents":v[paid],"credited_cents":v["credited_cents"],
            "freight_cents":v["freight_cents"].as_i64().unwrap_or_default()}})
        };
        let before = shops.ok(1, "GET", &path, Value::Null).await;
        shops
            .ok(
                1,
                "POST",
                &format!(
                    "{path}/{}",
                    if children == "refunds" {
                        "receive"
                    } else {
                        children
                    }
                ),
                if children == "payments" {
                    json!({"amount_cents":10,"seen_due_cents":before["due_cents"]})
                } else {
                    json!({"amount_cents":10,"seen_open_cents":before["open_cents"]})
                },
            )
            .await;
        let nowhere = format!("/{route}/999999/void");
        let refused = shops.ask(1, "POST", &nowhere, seen(&before)).await;
        assert_eq!(refused.status, 404, "{refused:?}");
        let undo = format!("{path}/void");
        let refused = shops.ask(1, "POST", &undo, seen(&before)).await;
        assert_eq!(refused.status, 409, "{refused:?}");
        let after = shops.ok(1, "GET", &path, Value::Null).await;
        assert_eq!(after[paid], before[paid].as_i64().unwrap() + 10);
        shops.ok(1, "POST", &undo, seen(&after)).await;
        assert_eq!(shops.ok(1, "GET", &path, Value::Null).await["voided"], true);
    }
    for kind in ["customers", "suppliers"] {
        let path = format!("/parties/{kind}/1");
        let exact = shops.ok(0, "GET", &path, Value::Null).await;
        assert_eq!(exact["id"], 1);
        assert!(exact["version"].is_i64());
        assert_eq!(
            shops.ask(CLERK, "GET", &path, Value::Null).await.status,
            403
        );
    }
}
