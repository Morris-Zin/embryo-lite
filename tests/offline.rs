//! Sales that took place while the server could not be reached.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use common::lab::{Answer, Ask, CLERK, CUP, OWNER_IN, PEN, PEN_BOX, World, id, send};
use common::seen;
use embryo_lite::{App, ops, router};
use serde_json::{Value, json};
use tokio::task::JoinSet;

static NEXT: AtomicU64 = AtomicU64::new(0);
const DAY: i64 = 86_400;

struct Lab {
    app: Router,
    world: World,
}

/// What a computer got when somebody signed in.
#[derive(Clone)]
struct Pass {
    token: String,
    number: String,
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_secs() as i64
}

fn new_key() -> String {
    format!("offline-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

async fn ask(
    app: &Router,
    token: &str,
    key: &str,
    call: (&'static str, &str),
    body: Value,
) -> Answer {
    let ask = Ask {
        name: "offline",
        who: 0,
        method: call.0,
        path: call.1.to_owned(),
        body,
    };
    send(app, token, key, &ask).await
}

/// One line of pens at 1,000, paid in full.
fn pens(place: i64, qty: i64) -> Value {
    json!({ "place": place, "sold_at": now(), "paid_cents": qty * 1_000, "lines": [
        { "product_id": PEN, "qty": qty, "price_level": 1, "unit_price_cents": 1_000 }] })
}

/// The kinds of what did not match.
fn kinds(sale: &Value) -> Vec<&str> {
    let all = sale["differences"].as_array().unwrap();
    let mut kinds: Vec<&str> = all
        .iter()
        .map(|one| one["kind"].as_str().unwrap())
        .collect();
    kinds.sort_unstable();
    kinds
}

impl Lab {
    async fn open() -> Self {
        let world = World::open().await;
        let app = router(App::open(&world.db.address).unwrap());
        // The goods were there for a while when people signed in, nothing was counted since, and
        // nobody has sold offline yet.
        world.db.run(
            "UPDATE shops SET sells_offline = true;
             UPDATE stock_adjustments SET created_at = created_at - 60;
             UPDATE stock_checks SET created_at = created_at - 300 * 86400,
                    business_date = business_date - 300;
             DELETE FROM cash_counts;
             DELETE FROM offline_differences; DELETE FROM offline_sales;
             DELETE FROM offline_passes",
        );
        Self { app, world }
    }

    fn token(&self, who: usize) -> &str {
        &self.world.tokens[who]
    }

    async fn call(&self, token: &str, method: &'static str, path: &str, mut body: Value) -> Answer {
        seen::look(&self.world.db, method, path, &mut body);
        ask(&self.app, token, &new_key(), (method, path), body).await
    }

    async fn ok(&self, who: usize, method: &'static str, path: &str, body: Value) -> Value {
        let answer = self.call(self.token(who), method, path, body).await;
        assert!(answer.worked(), "{method} {path}: {answer:?}");
        answer.body
    }

    async fn get(&self, who: usize, path: &str) -> Value {
        self.ok(who, "GET", path, Value::Null).await
    }

    async fn pass(&self, who: usize) -> Pass {
        let pass = self.ok(who, "POST", "/offline-pass", Value::Null).await;
        let text = |name: &str| pass[name].as_str().unwrap().to_owned();
        Pass {
            token: text("token"),
            number: text("number"),
        }
    }

    /// The same as if it had been given out so many days ago.
    fn days_ago(&self, pass: &Pass, days: i64) {
        let number = &pass.number;
        self.world.db.run(&format!(
            "UPDATE offline_passes SET business_date = business_date - {days},
                    created_at = created_at - {days} * {DAY} WHERE number = '{number}'"
        ));
    }

    async fn record(&self, pass: &Pass, sale: Value) -> Value {
        let answer = self.call(&pass.token, "POST", "/offline-sales", sale).await;
        assert!(answer.worked(), "{answer:?}");
        answer.body
    }

    async fn refused(&self, token: &str, sale: Value, status: u16, code: &str) {
        let answer = self.call(token, "POST", "/offline-sales", sale).await;
        assert_eq!(answer.status, status, "{answer:?}");
        assert_eq!(answer.body["error"], code, "{answer:?}");
    }

    /// The newest one on the owner's list.
    async fn newest(&self) -> Value {
        self.get(OWNER_IN[0], "/offline-sales").await[0].clone()
    }

    fn number(&self, sql: &str) -> i64 {
        self.world.db.query(sql, |row| row.get(0))[0]
    }

    fn books_are_right(&self) {
        let problems = ops::check(&self.world.db.address).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_records_offline_sales_and_nothing_else() {
    let t = Lab::open().await;
    let clerk = t.token(CLERK).to_owned();
    t.world
        .db
        .run("UPDATE shops SET sells_offline = false WHERE id = 2");
    let answer = t.call(&clerk, "POST", "/offline-pass", Value::Null).await;
    assert_eq!(
        (answer.status, &answer.body["error"]),
        (403, &json!("offline_sales_off"))
    );

    // Only the owner has the switch, and a change that does not name it leaves it alone.
    let mut shop = t.get(OWNER_IN[0], "/shops").await[1].clone();
    assert_eq!(shop["sells_offline"], false);
    let path = format!("/shops/{}", shop["id"]);
    shop.as_object_mut().unwrap().remove("id");
    shop["sells_offline"] = json!(true);
    assert_eq!(t.call(&clerk, "PUT", &path, shop.clone()).await.status, 403);
    t.ok(OWNER_IN[0], "PUT", &path, shop.clone()).await;
    shop.as_object_mut().unwrap().remove("sells_offline");
    t.ok(OWNER_IN[0], "PUT", &path, shop).await;
    let shops = t.get(CLERK, "/shops").await;
    assert_eq!(shops[1]["sells_offline"], true);
    let new = json!({ "code": "N", "name": "New" });
    t.ok(OWNER_IN[0], "POST", "/shops", new).await;
    assert_eq!(t.get(CLERK, "/shops").await[3]["sells_offline"], false);

    let pass = t.pass(CLERK).await;
    assert!(pass.number.starts_with("B-T"), "{}", pass.number);
    for (method, path) in [
        ("GET", "/me"),
        ("GET", "/sales"),
        ("POST", "/offline-pass"),
        ("GET", "/offline-sales"),
        ("POST", "/logout"),
    ] {
        let answer = t.call(&pass.token, method, path, Value::Null).await;
        assert!(
            answer.status == 401 || path == "/logout",
            "{path}: {answer:?}"
        );
    }
    let sale = json!({ "paid_cents": 1_000, "lines": [{ "product_id": PEN, "qty": 1 }] });
    let answer = t.call(&pass.token, "POST", "/sales", sale.clone()).await;
    assert_eq!(answer.status, 401);

    // Nor does signing in open this route, and /sales knows no other day.
    t.refused(&clerk, pens(1, 1), 401, "unauthorized").await;
    t.refused("nobody", pens(1, 1), 401, "unauthorized").await;
    for field in ["sold_at", "place", "date", "over"] {
        let mut sale = sale.clone();
        sale[field] = json!(1);
        let answer = t.call(&clerk, "POST", "/sales", sale).await;
        assert_eq!(answer.body["error"], "invalid_request", "{field}");
    }
    t.record(&pass, pens(1, 1)).await;
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sale_keeps_its_time_its_price_and_the_number_on_its_slip() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    t.days_ago(&pass, 1);
    let sold_at = t.number("SELECT MAX(created_at) FROM offline_passes") + 7;
    let day = |ago: i64| {
        format!("SELECT TO_CHAR((NOW() AT TIME ZONE 'Asia/Yangon')::DATE - {ago}, 'YYYY-MM-DD')")
    };
    let yesterday: String = t.world.db.query(&day(1), |row| row.get(0)).remove(0);
    let before = t.number("SELECT vouchers FROM day_totals WHERE shop_id = 2");

    // Meanwhile the price went up, and the cup went off sale.
    let price = json!({ "1": 1_200 });
    t.ok(OWNER_IN[0], "PUT", "/products/1/prices", price).await;
    t.world
        .db
        .run("UPDATE products SET active = false WHERE code = 'CUP'");
    let sale = json!({ "place": 3, "sold_at": sold_at, "paid_cents": 2_600, "discount_cents": 100,
        "remark": "By torchlight", "lines": [
            { "product_id": PEN, "qty": 2, "price_level": 1, "unit_price_cents": 1_000,
              "discount_cents": 200 },
            { "product_id": PEN_BOX, "qty": 1, "price_level": 2, "unit_price_cents": 900 },
            { "product_id": CUP, "qty": 1, "price_level": 1, "unit_price_cents": 1_000, "foc": true }] });
    let saved = t.record(&pass, sale).await;
    assert_eq!(saved["offline_number"], json!(format!("{}-3", pass.number)));
    assert_eq!(saved["total_cents"], 2_600);
    // Staff do not learn what the owner will see.
    assert_eq!(saved.as_object().unwrap().len(), 4, "{saved}");

    let shown = t.get(CLERK, &format!("/sales/{}", id(&saved))).await;
    assert_eq!(shown["date"], json!(yesterday));
    assert_eq!(shown["created_at"], sold_at);
    let moved = t.number("SELECT created_at FROM stock_moves ORDER BY id DESC LIMIT 1");
    assert_eq!(moved, sold_at, "the goods left when they were sold");
    assert_eq!(shown["paid_cents"], 2_600);
    assert_eq!(shown["lines"][0]["unit_price_cents"], 1_000);
    assert_eq!(shown["payments"][0]["date"], json!(yesterday));
    let slip = shown["offline_number"].as_str().unwrap();
    for path in [
        format!("/sales?from={yesterday}&q={slip}"),
        format!(
            "/sales?from={yesterday}&q={}",
            shown["number"].as_str().unwrap()
        ),
    ] {
        let found = t.get(CLERK, &path).await;
        assert_eq!(found.as_array().unwrap().len(), 1, "{path}");
        assert_eq!(found[0]["offline_number"], slip);
    }
    let found = t
        .get(CLERK, &format!("/sales/by-number/{}", slip.to_lowercase()))
        .await;
    assert_eq!(id(&found), id(&saved));
    let today = "SELECT vouchers FROM day_totals WHERE shop_id = 2 ORDER BY business_date DESC";
    assert_eq!(t.number(today), before);

    let row = t.newest().await;
    assert_eq!(kinds(&row), ["late", "off_sale", "price"]);
    let price = row["differences"].as_array().unwrap();
    let price = price.iter().find(|one| one["kind"] == "price").unwrap();
    assert_eq!(price["paid_cents"], 1_000);
    assert_eq!(price["price_cents"], 1_200);
    assert_eq!(price["code"], "PEN");
    assert_eq!(
        (&row["sold_by"], &row["shop"]),
        (&json!("clerk"), &json!("Shop B"))
    );
    assert_eq!(
        (&row["sold_at"], &row["told_at"]),
        (&json!(sold_at), &json!(sold_at))
    );

    // It stays on the list until the owner has seen it.
    let open = "/offline-sales?open=true";
    let path = format!("/offline-sales/{}/seen", id(&saved));
    assert_eq!(t.get(OWNER_IN[0], open).await.as_array().unwrap().len(), 1);
    assert_eq!(
        t.call(t.token(CLERK), "POST", &path, Value::Null)
            .await
            .status,
        403
    );
    for _ in 0..2 {
        t.ok(OWNER_IN[0], "POST", &path, Value::Null).await;
    }
    assert_eq!(t.get(OWNER_IN[0], open).await, json!([]));
    assert_eq!(t.newest().await["seen_by"], "owner");
    let nothing = t
        .call(t.token(0), "POST", "/offline-sales/999/seen", Value::Null)
        .await;
    assert_eq!(nothing.status, 404);
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sale_is_there_once_however_often_it_comes() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    let sales = "SELECT COUNT(*) FROM sales";
    let before = t.number(sales);
    let sale = pens(1, 1);
    let mut coming = JoinSet::new();
    for _ in 0..8 {
        let (app, token, sale) = (t.app.clone(), pass.token.clone(), sale.clone());
        coming.spawn(async move {
            ask(&app, &token, "the same", ("POST", "/offline-sales"), sale).await
        });
    }
    let answers = coming.join_all().await;
    assert!(
        answers.iter().all(|one| *one == answers[0] && one.worked()),
        "{answers:?}"
    );
    // Also after a long time, when the person is signed out and the price is another one.
    t.world
        .db
        .run("DELETE FROM sessions; UPDATE requests SET created_at = 0");
    let again = ask(
        &t.app,
        &pass.token,
        "the same",
        ("POST", "/offline-sales"),
        sale,
    )
    .await;
    assert_eq!(again, answers[0]);
    assert_eq!(t.number(sales), before + 1);

    // A number belongs to one sale, whatever key it comes with.
    t.refused(&pass.token, pens(1, 1), 409, "offline_number_used")
        .await;
    let other = ask(
        &t.app,
        &pass.token,
        "the same",
        ("POST", "/offline-sales"),
        pens(2, 5),
    )
    .await;
    assert_eq!(other.body["error"], "idempotency_key_reused");
    assert_eq!(t.number(sales), before + 1);
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sale_that_was_tried_online_first_is_not_there_twice() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    let clerk = t.token(CLERK).to_owned();
    let sales = "SELECT COUNT(*) FROM sales";
    let before = t.number(sales);
    let usual = json!({ "paid_cents": 1_000, "lines": [
        { "product_id": PEN, "qty": 1, "price_level": 1, "unit_price_cents": 1_000 }] });
    let sell = async |token: &str, key: &str, path: &str, sale: &Value| {
        ask(&t.app, token, key, ("POST", path), sale.clone()).await
    };

    // The reply got lost, so the slip says the other number. It leads to the same sale.
    let first = sell(&clerk, "lost reply", "/sales", &usual).await;
    let slip = pens(1, 1);
    for _ in 0..2 {
        let second = sell(&pass.token, "lost reply", "/offline-sales", &slip).await;
        assert_eq!(second.body["id"], first.body["id"], "{second:?}");
        assert_eq!(second.body["number"], first.body["number"]);
        assert_eq!(
            second.body["offline_number"],
            json!(format!("{}-1", pass.number))
        );
    }
    assert_eq!(t.number(sales), before + 1);
    let path = format!("/sales/by-number/{}-1", pass.number);
    assert_eq!(id(&t.get(CLERK, &path).await), id(&first.body));

    // The request itself got lost, or comes long after the other one.
    let first = sell(&pass.token, "lost request", "/offline-sales", &pens(2, 1)).await;
    assert!(first.worked(), "{first:?}");
    let late = sell(&clerk, "lost request", "/sales", &usual).await;
    assert_eq!(late.body["error"], "idempotency_key_reused");
    assert_eq!(t.number(sales), before + 2);

    // Both at the same moment.
    for place in 3..15 {
        let key = format!("both-{place}");
        let sale = pens(place, 1);
        let (_, slip) = tokio::join!(
            sell(&clerk, &key, "/sales", &usual),
            sell(&pass.token, &key, "/offline-sales", &sale)
        );
        assert!(slip.worked(), "{slip:?}");
        assert_eq!(t.number(sales), before + place);
    }

    // A key of somebody else's sale leads nowhere.
    let owner = t.token(OWNER_IN[1]).to_owned();
    assert!(sell(&owner, "not yours", "/sales", &usual).await.worked());
    let other = sell(&pass.token, "not yours", "/offline-sales", &pens(20, 1)).await;
    assert_eq!(other.body["error"], "idempotency_key_reused");
    t.books_are_right();
}

/// The first attempt got no answer, and then the customer did something else.
#[tokio::test(flavor = "multi_thread")]
async fn a_sale_that_changed_after_the_first_attempt_is_written_down_too() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    let clerk = t.token(CLERK).to_owned();
    let line = |product: i64, qty: i64| json!([{ "product_id": product, "qty": qty, "price_level": 1, "unit_price_cents": 1_000 }]);
    let attempts = [
        json!({ "customer_id": 1, "due_cents": 1_000, "paid_cents": 0, "lines": line(PEN, 1) }),
        json!({ "customer_id": 1, "due_cents": 400, "paid_cents": 600, "lines": line(PEN, 1) }),
        json!({ "payments": [{ "method_id": 2, "amount_cents": 1_000 }], "lines": line(PEN, 1) }),
        json!({ "paid_cents": 1_000, "lines": line(CUP, 1) }),
        json!({ "paid_cents": 2_000, "lines": line(PEN, 2) }),
        json!({ "paid_cents": 1_000, "customer_id": 1, "lines": line(PEN, 1) }),
    ];
    let cash = "SELECT COALESCE(SUM(amount_cents), 0)::BIGINT FROM receipts WHERE method_id = 1";
    let sales = "SELECT COUNT(*) FROM sales";
    for (place, usual) in (1..).zip(attempts) {
        let key = format!("changed-{place}");
        let first = ask(&t.app, &clerk, &key, ("POST", "/sales"), usual).await;
        assert!(first.worked(), "{first:?}");
        let before = (t.number(cash), t.number(sales));
        let slip = pens(place, 1);
        let path = format!("/products/{PEN}/recent-sales");
        let history = t.get(CLERK, &path).await;
        for _ in 0..2 {
            let call = ("POST", "/offline-sales");
            let second = ask(&t.app, &pass.token, &key, call, slip.clone()).await;
            assert!(second.worked(), "{second:?}");
            assert_ne!(second.body["id"], first.body["id"]);
            let rows = t.get(CLERK, &path).await;
            assert_eq!(rows[0]["sale_id"], second.body["id"]);
            assert_eq!(&rows.as_array().unwrap()[1..], history.as_array().unwrap());
        }
        assert_eq!(
            (t.number(cash), t.number(sales)),
            (before.0 + 1_000, before.1 + 1)
        );
        let row = t.newest().await;
        assert_eq!(kinds(&row), ["sent_twice"]);
        assert_eq!(row["differences"][0]["other_sale_id"], first.body["id"]);
        assert_eq!(row["differences"][0]["other_number"], first.body["number"]);
        assert_eq!(row["open"], true);
    }
    t.books_are_right();
}

/// Money that the customer had paid ahead paid the first attempt, so it took no cash.
#[tokio::test(flavor = "multi_thread")]
async fn cash_for_a_sale_first_paid_with_money_from_before_is_not_lost() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    let (clerk, owner) = (t.token(CLERK).to_owned(), t.token(OWNER_IN[1]).to_owned());
    let who = json!({ "name": "Z", "phone": "0977" });
    let call = ("POST", "/parties/customers");
    let who = ask(&t.app, &owner, "who", call, who).await.body["id"].clone();
    let before = json!({ "shop_id": 2, "customer_id": who, "amount_cents": 1_500,
                         "seen_amount_cents": 0 });
    let before = ask(&t.app, &owner, "before", ("POST", "/old-ahead"), before).await;
    assert!(before.worked(), "{before:?}");
    let cash = "SELECT COALESCE(SUM(amount_cents), 0)::BIGINT FROM money_moves";
    let before = t.number(cash);
    let usual = json!({ "customer_id": who, "paid_cents": 0, "due_cents": 1_000,
                        "lines": [{ "product_id": PEN, "qty": 1 }] });
    let first = ask(&t.app, &clerk, "one sale", ("POST", "/sales"), usual).await;
    assert_eq!(first.body["from_ahead_cents"], 1_000, "{first:?}");
    let mut slip = pens(1, 1);
    slip["customer_id"] = who;
    let call = ("POST", "/offline-sales");
    let second = ask(&t.app, &pass.token, "one sale", call, slip).await;
    assert!(second.worked(), "{second:?}");
    assert_ne!(second.body["id"], first.body["id"]);
    assert_eq!(t.number(cash), before + 1_000);
    assert_eq!(kinds(&t.newest().await), ["sent_twice"]);
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sale_queued_before_a_change_of_shop_is_kept_for_review() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    t.record(&pass, pens(1, 1)).await;
    assert!(kinds(&t.newest().await).is_empty());

    t.world.db.run(
        "UPDATE user_shops SET shop_id = 1
        WHERE user_id = (SELECT id FROM users WHERE username = 'clerk') AND shop_id = 2",
    );
    let saved = t.record(&pass, pens(2, 1)).await;
    let review = t.newest().await;
    assert_eq!(review["shop_id"], 2);
    assert_eq!(review["sale_id"], saved["id"]);
    assert_eq!(kinds(&review), ["not_allowed"]);

    // Restoring membership affects the next receipt and keeps the earlier review.
    t.world.db.run(
        "UPDATE user_shops SET shop_id = 2
        WHERE user_id = (SELECT id FROM users WHERE username = 'clerk') AND shop_id = 1",
    );
    assert_eq!(kinds(&t.newest().await), ["not_allowed"]);
    t.record(&pass, pens(3, 1)).await;
    assert!(kinds(&t.newest().await).is_empty());

    // Owners have no shop assignments.
    t.record(&t.pass(OWNER_IN[1]).await, pens(1, 1)).await;
    assert!(kinds(&t.newest().await).is_empty());
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_hears_of_late_missing_and_repacked_sales() {
    let t = Lab::open().await;
    let owner = OWNER_IN[0];
    let pass = t.pass(CLERK).await;
    let boxes = |place: i64, units: i64| {
        json!({ "place": place, "sold_at": now(), "paid_cents": 9_000, "lines": [
            { "product_id": PEN_BOX, "qty": 1, "price_level": 1, "unit_price_cents": 9_000,
              "units": units }] })
    };
    let units = "SELECT units FROM sale_lines ORDER BY id DESC LIMIT 1";
    t.record(&pass, boxes(1, 7)).await;
    let now_units = t.number(units);
    let row = t.newest().await;
    assert!(kinds(&row).contains(&"units"), "{row}");
    let all = row["differences"].as_array().unwrap();
    let repacked = all.iter().find(|one| one["kind"] == "units").unwrap();
    assert_eq!(repacked["told_units"], 7);
    assert_eq!(repacked["units"], now_units);
    t.record(&pass, boxes(2, now_units)).await;
    assert!(!kinds(&t.newest().await).contains(&"units"));

    // Slips 3, 4 and 6 never came.
    assert_eq!(t.get(owner, "/offline-missing").await, json!([]));
    t.record(&pass, pens(5, 1)).await;
    t.record(&pass, pens(7, 1)).await;
    let gaps = |rows: &Value| -> Vec<(i64, i64)> {
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| {
            (
                row["first"].as_i64().unwrap(),
                row["last"].as_i64().unwrap(),
            )
        })
        .collect()
    };
    let missing = t.get(owner, "/offline-missing").await;
    assert_eq!(gaps(&missing), [(3, 4), (6, 6)]);
    assert_eq!(missing[0]["number"], json!(pass.number));
    t.record(&pass, pens(4, 1)).await;
    let missing = t.get(owner, "/offline-missing").await;
    assert_eq!(gaps(&missing), [(3, 3), (6, 6)]);
    let path = format!("/offline-missing/{}/seen", missing[0]["pass_id"]);
    // Slip 10 arrives while the owner is reading, so 8 and 9 were not on the screen.
    t.record(&pass, pens(10, 1)).await;
    t.ok(owner, "POST", &path, json!({ "last": 6 })).await;
    let missing = t.get(owner, "/offline-missing").await;
    assert_eq!(gaps(&missing), [(8, 9)]);
    t.ok(owner, "POST", &path, json!({ "last": i64::MAX }))
        .await;
    t.ok(owner, "POST", &path, json!({ "last": 3 })).await;
    assert_eq!(t.get(owner, "/offline-missing").await, json!([]));
    t.record(&pass, pens(12, 1)).await;
    let missing = t.get(owner, "/offline-missing").await;
    assert_eq!(gaps(&missing), [(11, 11)]);
    // One number far away would hide every gap before it.
    for far in [i64::MAX, 1_013] {
        t.refused(&pass.token, pens(far, 1), 422, "invalid_request")
            .await;
    }

    // Written into an earlier day, whoever says so and whatever the time is said to be.
    let old = t.pass(CLERK).await;
    t.days_ago(&old, 200);
    let mut sale = pens(1, 1);
    sale["sold_at"] = json!(now() - 200 * DAY);
    t.record(&old, sale).await;
    let row = t.newest().await;
    assert!(kinds(&row).contains(&"late"), "{row}");
    assert_eq!(row["open"], true);
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn goods_that_are_gone_are_never_refused() {
    let t = Lab::open().await;
    // Shop C holds three pens and refuses to go below zero.
    let c = OWNER_IN[2];
    let (first, second) = (t.pass(c).await, t.pass(c).await);
    t.record(&first, pens(1, 3)).await;
    assert_eq!(kinds(&t.newest().await), Vec::<&str>::new());
    t.record(&second, pens(1, 2)).await;
    let row = t.newest().await;
    assert_eq!(kinds(&row), ["below_zero"]);
    assert_eq!(row["differences"][0]["on_hand"], -2);
    let usual = json!({ "paid_cents": 1_000, "lines": [{ "product_id": PEN, "qty": 1 }] });
    let answer = t.call(t.token(c), "POST", "/sales", usual).await;
    assert_eq!(answer.body["error"], "not_enough_stock");

    // Somebody who was sent away meanwhile had taken the money.
    let pass = t.pass(CLERK).await;
    t.world
        .db
        .run("UPDATE users SET can_discount = false WHERE username = 'clerk'");
    let mut cheaper = pens(1, 1);
    (cheaper["discount_cents"], cheaper["paid_cents"]) = (json!(100), json!(900));
    t.record(&pass, cheaper).await;
    assert_eq!(kinds(&t.newest().await), ["not_allowed"]);
    t.record(&pass, pens(2, 1)).await;
    assert_eq!(kinds(&t.newest().await), Vec::<&str>::new());
    // A discount on one line needs the same permission as a voucher discount.
    let mut line = pens(3, 1);
    line["lines"][0]["discount_cents"] = json!(100);
    line["paid_cents"] = json!(900);
    t.record(&pass, line).await;
    assert_eq!(kinds(&t.newest().await), ["not_allowed"]);
    for change in ["can_sell = false", "can_sell = true, active = false"] {
        t.world.db.run(&format!(
            "UPDATE users SET {change} WHERE username = 'clerk'"
        ));
        let place = 4 + i64::from(change.contains("active"));
        t.record(&pass, pens(place, 1)).await;
        assert_eq!(kinds(&t.newest().await), ["not_allowed"], "{change}");
    }

    // The voucher it was parked as goes away, or is gone already.
    let owner = t.pass(OWNER_IN[1]).await;
    for place in [1, 2] {
        let mut parked = pens(place, 1);
        parked["parked_id"] = json!(t.world.ids.parked);
        t.record(&owner, parked).await;
    }
    assert_eq!(t.get(OWNER_IN[1], "/parked?kind=sale").await, json!([]));
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_clock_neither_moves_a_sale_nor_stops_it() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    t.days_ago(&pass, 2);
    let given = t.number("SELECT MAX(created_at) FROM offline_passes");
    let days = "SELECT COUNT(DISTINCT business_date) FROM sales WHERE NOT old_debt";
    for (place, told) in [
        (1, 0),
        (2, given - 60),
        (3, given + 9 * DAY),
        (4, i64::MAX),
        (5, i64::MIN),
    ] {
        let mut sale = pens(place, 1);
        sale["sold_at"] = json!(told);
        t.record(&pass, sale).await;
        let row = t.newest().await;
        let sold = row["sold_at"].as_i64().unwrap();
        assert!((given..given + DAY).contains(&sold), "{told}: {row}");
        assert_eq!(row["told_at"], json!(told));
        let expected: &[&str] = if place == 2 {
            &["late"]
        } else {
            &["clock", "late"]
        };
        assert_eq!(kinds(&row), expected, "{told}");
    }
    assert_eq!(t.number(days), 2);

    // Today, but later than now.
    let today = t.pass(CLERK).await;
    let mut early = pens(1, 1);
    early["sold_at"] = json!(now() + 3_600);
    t.record(&today, early).await;
    let row = t.newest().await;
    assert!(row["sold_at"].as_i64().unwrap() <= now());
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn counts_that_missed_a_sale_are_shown_to_the_owner() {
    let t = Lab::open().await;
    let b = OWNER_IN[1];
    let pass = t.pass(CLERK).await;
    let sold_at = now();
    let day = t.get(b, "/cash-day").await;
    let right = day["expected_cents"].as_i64().unwrap();
    let count = json!({ "counted_cents": right });
    assert_eq!(
        t.ok(b, "POST", "/cash-counts", count).await["status"],
        "closed"
    );
    let mut shelf = json!({ "lines": [{ "product_id": PEN, "qty": 1 }] });
    seen::look_at_shelf(&t.world.db, 2, &mut shelf);
    t.ok(b, "POST", "/stock-checks", shelf).await;

    let mut sale = pens(1, 1);
    sale["sold_at"] = json!(sold_at);
    t.record(&pass, sale).await;
    let row = t.newest().await;
    assert_eq!(kinds(&row), ["drawer_counted", "shelf_counted"]);
    let day = t.get(b, "/cash-day").await;
    assert_eq!(day["status"], "changed");
    assert_eq!(day["expected_cents"], right + 1_000);

    // Goods that nobody counted are fine.
    let cup = json!({ "place": 2, "sold_at": sold_at, "paid_cents": 1_000, "lines": [
        { "product_id": CUP, "qty": 1, "price_level": 1, "unit_price_cents": 1_000 }] });
    t.record(&pass, cup).await;
    assert_eq!(kinds(&t.newest().await), ["drawer_counted"]);
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sale_that_makes_no_sense_is_refused_and_can_be_sent_right() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    let sales = "SELECT COUNT(*) FROM sales";
    let before = t.number(sales);
    let changed = |field: &str, value: Value| {
        let mut sale = pens(1, 1);
        sale[field] = value;
        sale
    };
    for (sale, code) in [
        (changed("paid_cents", json!(999)), "total_changed"),
        (changed("paid_cents", json!(1_001)), "total_changed"),
        (changed("lines", json!([])), "invalid_line_count"),
        (changed("place", json!(0)), "invalid_request"),
        (changed("payments", json!([])), "invalid_request"),
        (changed("due_cents", json!(0)), "invalid_request"),
        (changed("discount_cents", json!(-1)), "invalid_amount"),
    ] {
        let status = if code == "total_changed" { 409 } else { 422 };
        t.refused(&pass.token, sale, status, code).await;
    }
    let mut unknown = pens(1, 1);
    unknown["lines"][0]["product_id"] = json!(999);
    t.refused(&pass.token, unknown, 422, "unknown_reference")
        .await;
    assert_eq!(t.number(sales), before);
    t.record(&pass, pens(1, 1)).await;
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn many_tills_come_back_at_the_same_moment() {
    const TILLS: usize = 9;
    const EACH: i64 = 12;
    let t = Lab::open().await;
    let sales = "SELECT COUNT(*) FROM sales";
    let before = t.number(sales);
    let mut tills = JoinSet::new();
    for till in 0..TILLS {
        let pass = t.pass(OWNER_IN[till % 3]).await;
        if till % 2 == 0 {
            t.days_ago(&pass, 1 + till as i64 % 3);
        }
        let (app, usual) = (t.app.clone(), t.token(OWNER_IN[till % 3]).to_owned());
        tills.spawn(async move {
            for place in 1..=EACH {
                // Two kinds of goods, named in both orders.
                let mut sale = pens(place, 1);
                let cup = json!({ "product_id": CUP, "qty": 1, "price_level": 1,
                                  "unit_price_cents": 1_000 });
                let lines = sale["lines"].as_array_mut().unwrap();
                lines.insert(till % 2, cup);
                sale["paid_cents"] = json!(2_000);
                let key = format!("till-{till}-{place}");
                let path = ("POST", "/offline-sales");
                // Every other reply gets lost, so it comes again while the first may still run.
                let first = ask(&app, &pass.token, &key, path, sale.clone());
                let again = ask(&app, &pass.token, &key, path, sale.clone());
                let (first, again) = tokio::join!(first, again);
                assert!(first.worked(), "{first:?}");
                assert_eq!(first, again);
                // Others already sell as usual.
                let body = json!({ "to_shop_id": 1 + (till + 1) % 3, "lines": [
                    { "product_id": PEN, "qty": 1 }] });
                let sent = ask(&app, &usual, &new_key(), ("POST", "/transfers"), body).await;
                assert!(
                    sent.worked() || sent.body["error"] == "not_enough_stock",
                    "{sent:?}"
                );
            }
        });
    }
    tills.join_all().await;
    let all = TILLS as i64 * EACH;
    assert_eq!(t.number(sales), before + all);
    let sold = "SELECT -SUM(qty)::BIGINT FROM stock_moves WHERE kind = 'sale' AND product_id = 1
                AND ref_id IN (SELECT sale_id FROM offline_sales)";
    assert_eq!(t.number(sold), all);
    t.books_are_right();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_salesperson_comes_along_and_never_stops_a_sale() {
    let t = Lab::open().await;
    let pass = t.pass(CLERK).await;
    for (place, person, kept) in [(1, 2, json!(2)), (2, 999, Value::Null)] {
        let mut sale = pens(place, 1);
        sale["salesperson_id"] = json!(person);
        let saved = t.record(&pass, sale).await;
        let shown = t.get(CLERK, &format!("/sales/{}", id(&saved))).await;
        assert_eq!(shown["salesperson_id"], kept);
    }
    t.books_are_right();
}
