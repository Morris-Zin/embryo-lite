//! Phones that lie in a shop and stay signed in: how one begins, what it opens and what it does
//! not, and that it stops at once when somebody switches it off.

mod common;

use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::response::Response;
use common::Database;
use common::lab::{Answer, Ask, Setup, send};
use embryo_lite::{App, admin, router};
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Shops {
    app: Router,
    db: Database,
    owner: String,
    /// Manages the people of shop B.
    manager: String,
}

fn key(digit: char) -> String {
    digit.to_string().repeat(64)
}

impl Shops {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        (admin::create_owner(&state, "owner", "long-password").await).unwrap();
        let app = router(state);
        let setup = Setup::new(&app, &db);
        let owner = setup.login("owner", None).await;
        for code in ["A", "B"] {
            let shop = json!({ "code": code, "name": format!("Shop {code}"), "history_days": 4 });
            setup.ok(&owner, "POST", "/shops", shop).await;
        }
        let staff = json!({ "username": "manager", "password": "long-password", "shop_ids": [2],
                            "can_manage_people": true });
        setup.ok(&owner, "POST", "/staff", staff).await;
        let manager = setup.login("manager", None).await;
        let customer = json!({ "name": "Aye", "phone": "0911111111" });
        (setup.ok(&owner, "POST", "/parties/customers", customer)).await;
        let method = json!({ "name": "Pay" });
        setup.ok(&owner, "POST", "/payment-methods", method).await;
        Self {
            app,
            db,
            owner,
            manager,
        }
    }

    async fn ask(
        &self,
        token: &str,
        key: &str,
        method: &'static str,
        path: &str,
        body: Value,
    ) -> Answer {
        let ask = Ask {
            name: "phone",
            who: 0,
            method,
            path: path.to_owned(),
            body,
        };
        send(&self.app, token, key, &ask).await
    }

    async fn post(&self, token: &str, path: &str, body: Value) -> Answer {
        self.ask(token, path, "POST", path, body).await
    }

    async fn get(&self, token: &str, path: &str) -> Answer {
        self.ask(token, "", "GET", path, Value::Null).await
    }

    /// Adds a phone and gives its id and code.
    async fn add(&self, token: &str, body: Value) -> (i64, String) {
        let answer = self.post(token, "/phones", body).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        (
            answer.body["id"].as_i64().unwrap(),
            answer.body["code"].as_str().unwrap().to_owned(),
        )
    }

    async fn begin(&self, code: &str, key: &str) -> Answer {
        (self.post("", "/phones/enroll", json!({ "code": code, "key": key }))).await
    }

    /// A phone that has begun: its id and what it sends.
    async fn phone(&self, name: &str, digit: char) -> (i64, String) {
        let (id, code) = self.add(&self.manager, json!({ "name": name })).await;
        assert_eq!(self.begin(&code, &key(digit)).await.status, 200);
        (id, format!("Phone {}", key(digit)))
    }

    /// Takes a small picture and gives its number. The same picture would be the same photo.
    async fn photo(&self, token: &str, query: &str, red: u8) -> i64 {
        let response = self.send_photo(token, query, red).await;
        assert_eq!(response.status(), 200);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    async fn status_of_photo(&self, token: &str, query: &str, red: u8) -> u16 {
        let response = self.send_photo(token, query, red).await;
        response.status().as_u16()
    }

    async fn send_photo(&self, token: &str, query: &str, red: u8) -> Response {
        let mut bytes = Vec::new();
        let picture = RgbImage::from_pixel(8, 8, Rgb([red, 10, 10]));
        JpegEncoder::new(&mut bytes).encode_image(&picture).unwrap();
        let request = Request::post(format!("/photos{query}"))
            .header("authorization", token)
            .header("content-type", "image/jpeg")
            .body(Body::from(bytes))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn status(&self, token: &str, path: &str) -> u16 {
        let request = Request::get(path).header("authorization", token);
        let request = request.body(Body::empty()).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        response.status().as_u16()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db.query(sql, |row| row.get(0))[0]
    }
}

fn spend(cents: i64) -> Value {
    json!({ "category": "Tea", "note": "", "amount_cents": cents, "method_id": 1 })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_works_once_and_a_lost_answer_can_be_asked_again() {
    let shops = Shops::open().await;
    let (id, code) = shops.add(&shops.manager, json!({ "name": "Door" })).await;
    let none = shops.begin("wrong", &key('1')).await;
    assert_eq!(
        (none.status, &none.body["error"]),
        (422, &json!("unknown_code"))
    );
    // Weak keys are not taken.
    assert_eq!(shops.begin(&code, "1234").await.status, 422);

    let first = shops.begin(&code, &key('1')).await;
    assert_eq!(first.status, 200, "{first:?}");
    assert_eq!(
        first.body,
        json!({ "id": id, "name": "door", "shop_id": 2 })
    );
    // The same phone asks again, because the answer got lost.
    assert_eq!(shops.begin(&code, &key('1')).await.body, first.body);
    // Somebody who saw the code comes too late.
    assert_eq!(shops.begin(&code, &key('2')).await.status, 422);
    let me = shops.get(&format!("Phone {}", key('1')), "/me").await;
    assert_eq!(
        (&me.body["user_id"], &me.body["shop_id"]),
        (&json!(id), &json!(2))
    );
    assert_eq!(
        shops
            .get(&format!("Phone {}", key('2')), "/me")
            .await
            .status,
        401
    );
    // Its key is not a session, and a session is not a key.
    assert_eq!(shops.get(&key('1'), "/me").await.status, 401);
    let owner = format!("Phone {}", shops.owner);
    assert_eq!(shops.get(&owner, "/me").await.status, 401);

    // Two phones with one code at the same moment: one of them begins.
    let (_, code) = shops.add(&shops.manager, json!({ "name": "Desk" })).await;
    let (three, four) = (key('3'), key('4'));
    let both = tokio::join!(shops.begin(&code, &three), shops.begin(&code, &four));
    let mut both = [both.0.status, both.1.status];
    both.sort();
    assert_eq!(both, [200, 422]);

    // Ten minutes.
    let (late, code) = shops.add(&shops.manager, json!({ "name": "Late" })).await;
    shops
        .db
        .run("UPDATE phones SET code_until = code_until - 601 WHERE code_hash IS NOT NULL");
    assert_eq!(shops.begin(&code, &key('5')).await.status, 422);
    let again = shops
        .post(&shops.manager, &format!("/phones/{late}/code"), Value::Null)
        .await;
    let code = again.body["code"].as_str().unwrap().to_owned();
    assert_eq!(shops.begin(&code, &key('5')).await.status, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_moves_to_another_place_with_its_key_and_leaves_its_name() {
    let shops = Shops::open().await;
    let (old, phone) = shops.phone("Door", '1').await;
    // Nobody can look like somebody who works there.
    let same = json!({ "name": "MANAGER" });
    let answer = shops.post(&shops.manager, "/phones", same).await;
    assert_eq!(answer.status, 409, "{answer:?}");

    let (new, code) = shops.add(&shops.manager, json!({ "name": "Desk" })).await;
    // A wrong code leaves it where it is.
    assert_eq!(shops.begin("wrong", &key('1')).await.body["id"], old);
    assert_eq!(shops.begin(&code, &key('1')).await.body["id"], new);
    assert_eq!(shops.get(&phone, "/me").await.body["user_id"], new);

    // One takes the place of another that was switched off, under the same name.
    let end = format!("/phones/{old}/end");
    assert_eq!(
        (shops.post(&shops.manager, &end, Value::Null).await).status,
        200
    );
    shops.phone("Door", '2').await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sees_what_the_shop_spent_today_and_takes_back_its_own() {
    let shops = Shops::open().await;
    let (id, phone) = shops.phone("Door", '1').await;
    let (_, other) = shops.phone("Desk", '2').await;
    let spent = async |who: &str, cents: i64| {
        let key = cents.to_string();
        let answer = shops
            .ask(who, &key, "POST", "/expenses", spend(cents))
            .await;
        answer.body["id"].clone()
    };
    let own = spent(&phone, 500).await;
    let old = spent(&phone, 600).await;
    let others = spent(&other, 700).await;
    let seen = async |who: &str| {
        let list = shops.get(who, "/expenses?from=2020-01-01").await.body;
        let rows = list.as_array().unwrap().iter();
        rows.map(|row| row["amount_cents"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(seen(&phone).await, [700, 600, 500]);
    shops.db.run(&format!(
        "UPDATE expenses SET business_date = business_date - 1 WHERE id = {old}"
    ));
    assert_eq!(seen(&other).await, [700, 500]);
    let void = async |who: &str, expense: &Value| {
        let path = format!("/expenses/{expense}/void");
        shops.post(who, &path, json!({ "reason": "wrong" })).await
    };
    for expense in [&old, &others] {
        let answer = void(&phone, expense).await;
        assert_eq!(answer.status, 403, "{answer:?}");
    }
    assert_eq!(void(&phone, &own).await.status, 200);
    let sql = format!("SELECT COUNT(*) FROM voids WHERE user_id = {id}");
    assert_eq!(shops.count(&sql), 1);
    // Without the right to expenses there is nothing of it.
    shops.db.run(&format!(
        "UPDATE users SET can_enter_expenses = false WHERE id = {id}"
    ));
    assert_eq!(void(&phone, &own).await.status, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sees_todays_payments_and_takes_back_its_own() {
    let shops = Shops::open().await;
    let (_, phone) = shops.phone("Door", '1').await;
    let (_, other) = shops.phone("Desk", '2').await;
    let method = json!({ "name": "Another" });
    let method = (shops.ask(&shops.owner, "", "POST", "/payment-methods", method)).await;
    assert_eq!(method.status, 200, "{method:?}");
    let now: i64 = shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT");
    let note = async |who: &str, cents: i64| {
        let body = json!({ "method_id": method.body["id"], "amount_cents": cents, "paid_at": now });
        let key = cents.to_string();
        let answer = shops.ask(who, &key, "POST", "/noted-payments", body).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        answer.body["id"].clone()
    };
    let own = note(&phone, 500).await;
    let old = note(&phone, 600).await;
    let others = note(&other, 700).await;
    shops.db.run(&format!(
        "UPDATE noted_payments SET business_date = business_date - 1,
             paid_at = paid_at - 86400 WHERE id = {old}"
    ));
    let list = shops.get(&phone, "/noted-payments?from=2020-01-01").await;
    let rows = list.body.as_array().unwrap().iter();
    let seen: Vec<&Value> = rows.map(|row| &row["amount_cents"]).collect();
    assert_eq!(seen, [700, 500]);
    for (payment, status) in [(&own, 200), (&others, 200), (&old, 404)] {
        let path = format!("/noted-payments/{payment}");
        assert_eq!(shops.get(&phone, &path).await.status, status);
    }
    for (payment, status) in [(&others, 403), (&old, 403), (&own, 200)] {
        let path = format!("/noted-payments/{payment}/void");
        let version = shops.count(&format!(
            "SELECT version FROM noted_payments WHERE id = {payment}"
        ));
        let body = json!({ "version": version, "reason": "wrong" });
        let answer = shops.post(&phone, &path, body).await;
        assert_eq!(answer.status, status, "{answer:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sees_the_photos_of_what_it_may_see() {
    let shops = Shops::open().await;
    let (_, phone) = shops.phone("Door", '1').await;
    let (_, other) = shops.phone("Desk", '2').await;
    let made = async |who: &str, cents: i64, red: u8| {
        let key = cents.to_string();
        let answer = (shops.ask(who, &key, "POST", "/expenses", spend(cents))).await;
        let id = answer.body["id"].clone();
        let photo = shops
            .photo(who, &format!("?for=expense&of={id}"), red)
            .await;
        (id, photo)
    };
    let (own, first) = made(&phone, 500, 10).await;
    let (others, second) = made(&other, 700, 20).await;
    let theirs = others.clone();
    let (old, third) = made(&other, 600, 30).await;
    let day = "business_date = business_date - 1";
    shops
        .db
        .run(&format!("UPDATE expenses SET {day} WHERE id = {old}"));
    for (id, photo, status) in [(own, first, 200), (others, second, 200), (old, third, 404)] {
        let list = (shops.get(&phone, &format!("/photos?for=expense&of={id}"))).await;
        assert_eq!(list.status, status, "{list:?}");
        if status == 200 {
            assert_eq!(list.body[0]["id"], photo);
        }
        let small = format!("/photos/{photo}/small");
        assert_eq!(shops.status(&phone, &small).await, status);
    }
    // It sees what the others spent, but only they add to it.
    let more = format!("?for=expense&of={theirs}");
    assert_eq!(shops.status_of_photo(&phone, &more, 50).await, 404);
    let arrival = json!({ "supplier_name": "Printer", "note": "3 boxes" });
    let arrival = shops.post(&other, "/arrivals", arrival).await.body["id"].clone();
    shops
        .photo(&other, &format!("?for=arrival&of={arrival}"), 40)
        .await;
    let list = (shops.get(&phone, &format!("/photos?for=arrival&of={arrival}"))).await;
    assert_eq!(list.body.as_array().unwrap().len(), 1, "{list:?}");
    // Not those of another shop.
    let body = json!({ "name": "Far", "shop_id": 1 });
    let (_, code) = shops.add(&shops.owner, body).await;
    assert_eq!(shops.begin(&code, &key('3')).await.status, 200);
    let there = format!("Phone {}", key('3'));
    let list = (shops.get(&there, &format!("/photos?for=arrival&of={arrival}"))).await;
    assert_eq!(list.status, 404, "{list:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sends_what_it_kept_while_the_line_was_down() {
    let shops = Shops::open().await;
    let (id, phone) = shops.phone("Door", '1').await;
    let now = shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT");
    let send = async |cents: i64, at: i64, sure: bool, shop: i64, photos: &[i64]| {
        let mut body = spend(cents);
        body["late"] = json!({ "at": at, "clock_sure": sure, "shop_id": shop });
        body["photos"] = json!(photos);
        let key = cents.to_string();
        shops.ask(&phone, &key, "POST", "/expenses", body).await
    };
    let photo = shops.photo(&phone, "", 10).await;
    let yesterday = send(500, now - 86_400, true, 2, &[photo]).await;
    assert_eq!(yesterday.status, 200, "{yesterday:?}");
    let id_of = &yesterday.body["id"];
    let sql = format!(
        "SELECT COUNT(*) FROM expenses WHERE id = {id_of} AND user_id = {id}
             AND business_date = (now() AT TIME ZONE 'Asia/Yangon')::DATE - 1"
    );
    assert_eq!(shops.count(&sql), 1);
    // It sees and takes back only what was spent today, also of its own.
    let list = shops.get(&phone, "/expenses?from=2020-01-01").await.body;
    assert_eq!(list, json!([]));
    let void = format!("/expenses/{id_of}/void");
    let void = shops
        .post(&phone, &void, json!({ "reason": "wrong" }))
        .await;
    assert_eq!(void.status, 403, "{void:?}");

    // Written down before the phone came to this shop.
    assert_eq!(send(600, now, true, 1, &[]).await.status, 403);
    let photo = shops.photo(&phone, "", 20).await;
    for (cents, at) in [(700, 0), (800, i64::MAX), (900, i64::MIN)] {
        let photos = if at == 0 { vec![photo] } else { vec![] };
        let waits = send(cents, at, false, 2, &photos).await;
        assert_eq!(waits.body["waiting"], true, "{waits:?}");
        let of = &waits.body["late_entry_id"];
        for path in [
            "/late-entries".to_owned(),
            format!("/photos?for=late_entry&of={of}"),
        ] {
            assert_eq!(shops.get(&phone, &path).await.status, 403, "{path}");
        }
    }
    let waiting = shops.get(&shops.owner, "/late-entries").await;
    assert_eq!(waiting.status, 200, "{waiting:?}");
    assert_eq!(waiting.body.as_array().unwrap().len(), 3);
    let day = shops.get(&shops.owner, "/cash-day?shop_id=2").await;
    assert_eq!(day.body["waiting_expenses_cents"], 2_400, "{day:?}");
    assert_eq!(shops.get(&shops.owner, "/activity").await.status, 200);

    // Nothing of it is left open once the owner answered, also when the phone is gone.
    let end = format!("/phones/{id}/end");
    let ended = shops.post(&shops.manager, &end, Value::Null).await;
    assert_eq!(ended.status, 200);
    let today = shops.db.query(
        "SELECT ((now() AT TIME ZONE 'Asia/Yangon')::DATE)::TEXT",
        |row| row.get::<_, String>(0),
    );
    for (index, row) in waiting.body.as_array().unwrap().iter().enumerate() {
        let path = format!("/late-entries/{}/answer", row["id"]);
        let body = json!({ "version": 1, "allow": true, "count_id": null, "date": today[0] });
        let key = format!("answer {index}");
        let answer = shops.ask(&shops.owner, &key, "POST", &path, body).await;
        assert_eq!(answer.status, 200, "{answer:?}");
    }
    let spent = format!("SELECT COUNT(*) FROM expenses WHERE user_id = {id}");
    assert_eq!(shops.count(&spent), 4);
    let expenses = shops.get(&shops.owner, "/expenses?shop_id=2").await;
    assert_eq!(expenses.body.as_array().unwrap().len(), 3, "{expenses:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_does_its_work_in_its_own_name_and_shop() {
    let shops = Shops::open().await;
    let (id, phone) = shops.phone("Door", '1').await;
    let arrival = json!({ "supplier_name": "Printer", "note": "3 boxes" });
    let owed = json!({ "customer_id": 1, "note": "1 box" });
    for (path, body) in [
        ("/arrivals", arrival),
        ("/owed-goods", owed),
        ("/expenses", spend(500)),
        (
            "/parties/customers",
            json!({ "name": "Mya", "phone": "0922222222" }),
        ),
    ] {
        let first = shops.post(&phone, path, body.clone()).await;
        assert_eq!(first.status, 200, "{path} {first:?}");
        if path.starts_with("/parties") {
            continue;
        }
        let again = shops.post(&phone, path, body).await;
        assert_eq!(again.body, first.body, "{path}");
    }
    for table in ["arrivals", "owed_goods", "expenses"] {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE shop_id = 2 AND user_id = {id}");
        assert_eq!(shops.count(&sql), 1, "{table}");
    }
    for path in [
        "/arrivals",
        "/owed-goods?open=true",
        "/expenses",
        "/expenses/categories",
        "/attendance/today",
        "/payment-methods",
        "/noted-payments",
        "/parties/customers?q=ay",
    ] {
        assert_eq!(shops.get(&phone, path).await.status, 200, "{path}");
    }
    // It keeps working under a new key, and an entry sent again under it is still the same one.
    let code = shops
        .post(&shops.manager, &format!("/phones/{id}/code"), Value::Null)
        .await;
    assert_eq!(shops.get(&phone, "/me").await.status, 200);
    let code = code.body["code"].as_str().unwrap().to_owned();
    assert_eq!(shops.begin(&code, &key('2')).await.status, 200);
    assert_eq!(shops.get(&phone, "/me").await.status, 401);
    let renewed = format!("Phone {}", key('2'));
    let sent = shops.post(&renewed, "/expenses", spend(500)).await;
    assert_eq!(sent.status, 200, "{sent:?}");
    assert_eq!(shops.count("SELECT COUNT(*) FROM expenses"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_opens_nothing_else() {
    let shops = Shops::open().await;
    let (id, phone) = shops.phone("Door", '1').await;
    let refused = [
        ("GET", "/products"),
        ("GET", "/stock"),
        ("GET", "/people"),
        ("GET", "/phones"),
        ("GET", "/shops"),
        ("GET", "/sales"),
        ("GET", "/parties/suppliers?q=a"),
        ("GET", "/parties/Customers?q=a"),
        ("GET", "/reports/day"),
        ("GET", "/activity"),
        ("GET", "/photos?for=attendance&of=1"),
        ("GET", "/photos?for=sale&of=1"),
        ("GET", "/photos?for=product&of=1"),
        ("GET", "/photos/recent"),
        ("GET", "//me"),
        ("GET", "/me/"),
        ("GET", "/%6de"),
        ("PUT", "/parties/customers/1"),
        ("PUT", "/password"),
        ("DELETE", "/photos/1"),
        ("POST", "/sales"),
        ("POST", "/receipts"),
        ("POST", "/customer-payments"),
        ("GET", "/debts"),
        ("GET", "/bank-matches"),
        ("POST", "/phones"),
        ("POST", "/switch-shop"),
        ("POST", "/together"),
        ("POST", "/offline-pass"),
        ("POST", "/logout"),
        ("POST", "/mcp"),
    ];
    for (method, path) in refused {
        let body = match (method, path) {
            (_, "/together") => json!({ "paths": ["/products"] }),
            ("GET" | "DELETE", _) => Value::Null,
            _ => json!({}),
        };
        let answer = shops.ask(&phone, path, method, path, body).await;
        // A path with another spelling is no route at all, and signing out needs a session.
        assert!(
            [401, 403, 404, 405, 422].contains(&answer.status),
            "{method} {path} {answer:?}"
        );
        assert!(
            answer.status != 422 || method != "GET",
            "{method} {path} {answer:?}"
        );
    }
    let me = shops.get(&phone, "/me").await.body;
    let rights = me
        .as_object()
        .unwrap()
        .iter()
        .filter(|(name, _)| name.starts_with("can_"));
    let given: Vec<&str> = (rights.filter(|(_, value)| **value == json!(true)))
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(given.len(), 5, "{given:?}");

    // It is an account, but nobody can sign in to it, change it or let an assistant ask for it.
    for password in ["", "long-password"] {
        let login = json!({ "username": "door", "password": password });
        assert_eq!(shops.post("", "/login", login).await.status, 401);
    }
    let staff = shops.get(&shops.owner, "/staff").await.body;
    assert_eq!(staff.as_array().unwrap().len(), 1, "{staff}");
    let password = json!({ "user_id": id, "password": "long-password" });
    let changed = shops
        .ask(&shops.owner, "", "PUT", "/password", password)
        .await;
    assert_eq!(changed.status, 404);
    let mut account = staff[0].clone();
    account.as_object_mut().unwrap().remove("username");
    account.as_object_mut().unwrap().remove("id");
    account["user_id"] = json!(id);
    account["version"] = json!(1);
    let changed = shops.ask(&shops.owner, "", "PUT", "/staff", account).await;
    assert_eq!(changed.status, 404, "{changed:?}");
    let agent = json!({ "name": "N", "user_id": id, "shop_id": 2 });
    assert_eq!(shops.post(&shops.owner, "/agents", agent).await.status, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn who_may_add_a_phone_and_switch_it_off() {
    let shops = Shops::open().await;
    // A manager cannot reach another shop.
    let elsewhere = json!({ "name": "Far", "shop_id": 1 });
    assert_eq!(
        shops
            .post(&shops.manager, "/phones", elsewhere.clone())
            .await
            .status,
        403
    );
    let (far, _) = shops.add(&shops.owner, elsewhere).await;
    for path in [format!("/phones/{far}/end"), format!("/phones/{far}/code")] {
        assert_eq!(
            shops.post(&shops.manager, &path, Value::Null).await.status,
            404
        );
    }
    // Neither a person nor nobody is a phone.
    for id in [1, 2, 99] {
        let path = format!("/phones/{id}/end");
        assert_eq!(
            shops.post(&shops.owner, &path, Value::Null).await.status,
            404
        );
    }
    let taken = shops
        .post(&shops.manager, "/phones", json!({ "name": "Far" }))
        .await;
    assert_eq!(taken.status, 409, "{taken:?}");
    // The owner has to say which shop.
    let nowhere = shops
        .post(&shops.owner, "/phones", json!({ "name": "N" }))
        .await;
    assert_eq!(nowhere.status, 422, "{nowhere:?}");

    let (id, phone) = shops.phone("Door", '1').await;
    // Whoever lost a right cannot hand it out, also not by letting a phone begin again.
    shops
        .db
        .run("UPDATE users SET can_enter_expenses = false WHERE username = 'manager'");
    let more = shops
        .post(&shops.manager, "/phones", json!({ "name": "More" }))
        .await;
    assert_eq!(more.status, 403, "{more:?}");
    let code = shops
        .post(&shops.manager, &format!("/phones/{id}/code"), Value::Null)
        .await;
    assert_eq!(code.status, 403, "{code:?}");
    let less = json!({ "name": "Less", "can_enter_expenses": false });
    let (_, code) = shops.add(&shops.manager, less).await;
    assert_eq!(shops.begin(&code, &key('7')).await.status, 200);
    let small = format!("Phone {}", key('7'));
    assert_eq!(shops.post(&small, "/expenses", spend(5)).await.status, 403);

    let list = shops.get(&shops.manager, "/phones").await.body;
    let seen: Vec<_> = (list.as_array().unwrap().iter())
        .map(|row| {
            (
                row["name"].as_str().unwrap(),
                row["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(seen, [("less", "on"), ("door", "on")]);
    let off = format!("/phones/{id}/end");
    for _ in 0..2 {
        assert_eq!(
            shops.post(&shops.manager, &off, Value::Null).await.status,
            200
        );
    }
    assert_eq!(shops.get(&phone, "/me").await.status, 401);
    assert_eq!(shops.post(&phone, "/expenses", spend(5)).await.status, 401);
    let code = shops
        .post(&shops.owner, &format!("/phones/{id}/code"), Value::Null)
        .await;
    assert_eq!(code.status, 409);
    let lines = "SELECT COUNT(*) FROM activity WHERE kind = 'phone_end'";
    assert_eq!(shops.count(lines), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_nobody_used_for_30_days_has_to_begin_again() {
    let shops = Shops::open().await;
    let (_, phone) = shops.phone("Door", '1').await;
    let day = 24 * 60 * 60;
    let age = |days: i64| {
        let sql = format!("UPDATE phones SET seen_at = seen_at - {}", days * day);
        shops.db.run(&sql);
    };
    age(29);
    assert_eq!(shops.post(&phone, "/expenses", spend(5)).await.status, 200);
    // That was a use.
    age(29);
    assert_eq!(shops.get(&phone, "/me").await.status, 200);
    age(2);
    assert_eq!(shops.get(&phone, "/me").await.status, 401);
    assert_eq!(shops.post(&phone, "/arrivals", json!({})).await.status, 401);
    let list = shops.get(&shops.owner, "/phones").await.body;
    assert_eq!(list[0]["status"], "unused");
    // Asking again as if an answer had got lost does not help.
    assert_eq!(shops.begin("wrong", &key('1')).await.status, 422);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_taken_keeps_no_phone_on() {
    let shops = Shops::open().await;
    let (id, phone) = shops.phone("Door", '1').await;
    shops.phone(&format!("Door #{id}"), '2').await;
    let end = format!("/phones/{id}/end");
    let answer = shops.post(&shops.manager, &end, Value::Null).await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(shops.get(&phone, "/me").await.status, 401);
}

/// What a phone gets with no right at all, and with each one alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sees_only_what_it_was_given() {
    let shops = Shops::open().await;
    // Of the day, by somebody else, with a photo.
    let salary = shops
        .ask(&shops.manager, "1", "POST", "/expenses", spend(500))
        .await;
    let salary = salary.body["id"].clone();
    let photo = shops
        .photo(
            &format!("Bearer {}", shops.manager),
            &format!("?for=expense&of={salary}"),
            10,
        )
        .await;
    let goods = json!({ "supplier_name": "Printer", "note": "3 boxes" });
    let goods = shops.post(&shops.manager, "/arrivals", goods).await;
    assert_eq!(goods.status, 200, "{goods:?}");
    let goods = &goods.body["id"];
    let proof = shops
        .photo(&format!("Bearer {}", shops.manager), "", 20)
        .await;
    let paid = shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT");
    let paid = json!({ "method_id": 2, "amount_cents": 700, "paid_at": paid, "photo_id": proof });
    let paid = shops.post(&shops.manager, "/noted-payments", paid).await;
    assert_eq!(paid.status, 200, "{paid:?}");
    let paid = &paid.body["id"];
    let rights = [
        "can_record_attendance",
        "can_receive_goods",
        "can_enter_expenses",
        "can_add_customers",
        "can_collect_debts",
    ];
    let [attendance, receive, expenses, customers, payments] = rights;
    let paths = [
        ("/attendance/today".to_owned(), vec![attendance]),
        ("/arrivals".to_owned(), vec![receive]),
        ("/owed-goods".to_owned(), vec![receive]),
        ("/owed-goods?delivered=true".to_owned(), vec![receive]),
        (format!("/photos?for=arrival&of={goods}"), vec![receive]),
        ("/expenses".to_owned(), vec![expenses]),
        ("/expenses?q=tea".to_owned(), vec![expenses]),
        ("/expenses/categories".to_owned(), vec![expenses]),
        (format!("/photos?for=expense&of={salary}"), vec![expenses]),
        (format!("/photos/{photo}/small"), vec![expenses]),
        (format!("/photos/{photo}"), vec![expenses]),
        ("/parties/customers?q=".to_owned(), vec![customers, receive]),
        ("/noted-payments".to_owned(), vec![payments]),
        (format!("/noted-payments/{paid}"), vec![payments]),
        (
            format!("/photos?for=noted_payment&of={paid}"),
            vec![payments],
        ),
        (format!("/photos/{proof}/small"), vec![payments]),
        (format!("/photos/{proof}"), vec![payments]),
    ];
    for (index, given) in [None].into_iter().chain(rights.map(Some)).enumerate() {
        let mut body = json!({ "name": format!("phone {index}") });
        for right in rights {
            body[right] = json!(given == Some(right));
        }
        let (_, code) = shops.add(&shops.manager, body).await;
        let key = index.to_string().repeat(64);
        assert_eq!(shops.begin(&code, &key).await.status, 200);
        let phone = format!("Phone {key}");
        for (path, needed) in &paths {
            let status = shops.status(&phone, path).await;
            let may = given.is_some_and(|given| needed.contains(&given));
            let refused = if path.starts_with("/photos/") {
                404
            } else {
                403
            };
            assert_eq!(status, if may { 200 } else { refused }, "{given:?} {path}");
        }
        // To make a customer of a new name takes both rights.
        let named = json!({ "customer_name": "Nobody yet", "note": "1 box" });
        let named = shops.post(&phone, "/owed-goods", named).await;
        assert_eq!(named.status, 403, "{given:?} {named:?}");
        let made = "SELECT COUNT(*) FROM customers WHERE name = 'Nobody yet'";
        assert_eq!(shops.count(made), 0);
        let more = format!("?for=expense&of={salary}");
        let more = shops.status_of_photo(&phone, &more, 40).await;
        assert!([403, 404].contains(&more), "{given:?} {more}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_finds_customers_a_few_at_a_time() {
    let shops = Shops::open().await;
    let (_, phone) = shops.phone("Door", '1').await;
    shops.db.run(
        "INSERT INTO customers (name, phone, address, search_text)
         SELECT 'Buyer ' || n, '09' || n, '', 'buyer' || n FROM generate_series(1, 100) n",
    );
    for (who, most) in [(&phone, 30), (&shops.manager, 100)] {
        let list = shops
            .get(who, "/parties/customers?q=buyer&limit=5000")
            .await;
        assert_eq!(list.body.as_array().unwrap().len(), most);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_begins_twice_at_once_is_told_that_it_worked() {
    let shops = Shops::open().await;
    let (id, _) = shops.phone("Door", '1').await;
    // With the key that it has, and with a new one.
    for key in [key('1'), key('2')] {
        let path = format!("/phones/{id}/code");
        let code = shops.post(&shops.manager, &path, Value::Null).await;
        let code = code.body["code"].as_str().unwrap();
        // Holds up both until the other one is there too.
        let address = shops.db.address.clone();
        let (locked, wait) = tokio::sync::oneshot::channel();
        let holder = std::thread::spawn(move || {
            let mut other = postgres::Client::connect(&address, postgres::NoTls).unwrap();
            let lock = "BEGIN; SELECT 1 FROM phones FOR UPDATE";
            other.batch_execute(lock).unwrap();
            locked.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(400));
            other.batch_execute("COMMIT").unwrap();
        });
        wait.await.unwrap();
        let (a, b) = tokio::join!(shops.begin(code, &key), shops.begin(code, &key));
        holder.join().unwrap();
        assert_eq!((a.status, b.status), (200, 200), "{a:?} {b:?}");
        let me = shops.get(&format!("Phone {key}"), "/me").await;
        assert_eq!(me.body["user_id"], id, "{me:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_key_for_two_places_at_once_opens_one() {
    let shops = Shops::open().await;
    for round in 0..15 {
        let name = |which: &str| json!({ "name": format!("{which} {round}") });
        let (first, one) = shops.add(&shops.manager, name("one")).await;
        let (second, two) = shops.add(&shops.manager, name("two")).await;
        let key = key('7');
        let (a, b) = tokio::join!(shops.begin(&one, &key), shops.begin(&two, &key));
        for answer in [&a, &b] {
            assert!([200, 409, 422].contains(&answer.status), "{answer:?}");
        }
        assert!(a.status == 200 || b.status == 200, "{a:?} {b:?}");
        let now = shops.get(&format!("Phone {key}"), "/me").await;
        assert_eq!(now.status, 200);
        let id = now.body["user_id"].as_i64().unwrap();
        assert!([first, second].contains(&id));
        // Two phones with one code: it works once.
        let (_, code) = shops.add(&shops.manager, name("three")).await;
        let keys = ['8', '9'].map(|digit| format!("{}{round:02}", &self::key(digit)[2..]));
        let (a, b) = tokio::join!(shops.begin(&code, &keys[0]), shops.begin(&code, &keys[1]));
        let mut both = [a.status, b.status];
        both.sort_unstable();
        assert_eq!(both, [200, 422]);
    }
}

/// Whoever switches a phone off waits for the entry that is being saved, and none comes after.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_switched_off_while_it_saves() {
    let shops = Shops::open().await;
    let (id, phone) = shops.phone("Door", '1').await;
    // Holds up the expense for a while after the phone was let in.
    let address = shops.db.address.clone();
    let (locked, wait) = tokio::sync::oneshot::channel();
    let holder = std::thread::spawn(move || {
        let mut other = postgres::Client::connect(&address, postgres::NoTls).unwrap();
        let lock = "BEGIN; LOCK TABLE expenses IN EXCLUSIVE MODE";
        other.batch_execute(lock).unwrap();
        locked.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        other.batch_execute("COMMIT").unwrap();
    });
    wait.await.unwrap();
    let off = format!("/phones/{id}/end");
    let end = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let ended = shops.post(&shops.manager, &off, Value::Null).await;
        (ended, shops.count("SELECT COUNT(*) FROM expenses"))
    };
    let (saved, (ended, there)) = tokio::join!(shops.post(&phone, "/expenses", spend(5)), end);
    holder.join().unwrap();
    assert_eq!(
        (saved.status, ended.status, there),
        (200, 200, 1),
        "{saved:?} {ended:?}"
    );
    assert_eq!(shops.post(&phone, "/expenses", spend(6)).await.status, 401);
}
