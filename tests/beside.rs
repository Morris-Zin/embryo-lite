//! Another program that stands by: that it gets everything that is written down here, as it is
//! now and under one name, and that only one side writes down at a time.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::Request;
use common::Database;
use common::lab::{Answer, Ask, Setup, send};
use embryo_lite::{App, admin, ops, router};
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const COURIER: &str = "Courier a-long-random-key";
const KINDS: [&str; 5] = [
    "arrivals",
    "owed_goods",
    "attendance",
    "expenses",
    "payments",
];

struct Shops {
    app: Router,
    state: App,
    db: Database,
    owner: String,
    /// Works in shop B, may do everything that staff can be given here.
    clerk: String,
    /// Lies in shop B. Only a phone may say that something happened earlier.
    phone: String,
}

impl Shops {
    async fn open() -> Self {
        let db = Database::new();
        let hash = hex::encode(Sha256::digest("a-long-random-key"));
        let state = App::open(&db.address).unwrap().with_courier(&hash);
        (admin::create_owner(&state, "owner", "long-password").await).unwrap();
        let app = router(state.clone());
        let setup = Setup::new(&app, &db);
        let owner = setup.login("owner", None).await;
        for code in ["A", "B"] {
            let shop = json!({ "code": code, "name": format!("Shop {code}"), "history_days": 4 });
            setup.ok(&owner, "POST", "/shops", shop).await;
        }
        let staff = json!({ "username": "clerk", "password": "long-password", "shop_ids": [2],
                            "can_manage_people": true, "can_see_all_vouchers": true });
        setup.ok(&owner, "POST", "/staff", staff).await;
        let clerk = setup.login("clerk", None).await;
        let phone = setup.phone(&owner, 2, "Door").await;
        let customer = json!({ "name": "Aye", "phone": "0911111111" });
        (setup.ok(&owner, "POST", "/parties/customers", customer)).await;
        Self {
            app,
            state,
            db,
            owner,
            clerk,
            phone,
        }
    }

    /// Shop B with everything on this side.
    async fn followed() -> Self {
        let shops = Self::open().await;
        shops.say("here", 1).await;
        shops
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
            name: "beside",
            who: 0,
            method,
            path: path.to_owned(),
            body,
        };
        send(&self.app, token, key, &ask).await
    }

    async fn ok(&self, token: &str, key: &str, path: &str, body: Value) -> Value {
        let answer = self.ask(token, key, "POST", path, body).await;
        assert!(answer.status < 300, "{path} {answer:?}");
        answer.body
    }

    async fn put_sides(&self, sides: Value) -> Answer {
        let asked = self.ask(COURIER, "", "GET", "/outbox", Value::Null).await;
        let body = json!({ "asked": asked.body["asked"], "sides": sides });
        self.ask(COURIER, "", "PUT", "/sides", body).await
    }

    /// The courier says this about every kind of work in shop B.
    async fn say(&self, side: &str, turn: i64) -> Value {
        let one = |kind| json!({ "shop_id": 2, "kind": kind, "side": side, "turn": turn });
        let answer = self.put_sides(KINDS.map(one).into_iter().collect()).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        answer.body
    }

    async fn outbox(&self) -> Vec<Value> {
        let answer = self.ask(COURIER, "", "GET", "/outbox", Value::Null).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        answer.body["records"].as_array().unwrap().clone()
    }

    /// The other program takes all of these.
    async fn take(&self, records: &[Value]) {
        let one =
            |one: &Value| json!({ "kind": one["kind"], "here": one["here"], "seq": one["seq"] });
        let told: Vec<Value> = records.iter().map(one).collect();
        self.ok(COURIER, "", "/outbox/told", json!({ "told": told }))
            .await;
    }

    async fn copied(&self, key: &str) -> bool {
        let key = format!("lab-key-{key}");
        let answer = (self.ok(&self.clerk, "", "/copied", json!({ "keys": [key] }))).await;
        answer["copied"] == json!([key])
    }

    fn count(&self, sql: &str) -> i64 {
        self.db.query(sql, |row| row.get(0))[0]
    }

    async fn photo(&self, token: &str, query: &str) -> i64 {
        let mut bytes = Vec::new();
        let picture = RgbImage::from_pixel(8, 8, Rgb([200, 10, 10]));
        JpegEncoder::new(&mut bytes).encode_image(&picture).unwrap();
        let request = Request::post(format!("/photos{query}"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "image/jpeg")
            .body(Body::from(bytes))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 200);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        body["id"]
            .as_str()
            .map_or_else(|| body["id"].as_i64().unwrap(), |id| id.parse().unwrap())
    }

    async fn courier_photo(&self, id: &str, key: &str) -> (u16, Bytes) {
        let request = Request::get(format!("/outbox/photos/{id}"))
            .header("authorization", key)
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        (
            status,
            to_bytes(response.into_body(), usize::MAX).await.unwrap(),
        )
    }
}

fn spend(cents: i64) -> Value {
    json!({ "category": "Tea", "note": "", "amount_cents": cents, "method_id": 1 })
}

fn arrival() -> Value {
    json!({ "supplier_name": "Printer", "note": "3 boxes" })
}

#[tokio::test(flavor = "multi_thread")]
async fn without_sides_nothing_waits_and_nobody_else_is_the_courier() {
    let shops = Shops::open().await;
    shops.ok(&shops.clerk, "e", "/expenses", spend(500)).await;
    shops.ok(&shops.clerk, "a", "/arrivals", arrival()).await;
    assert_eq!(shops.count("SELECT COUNT(*) FROM outbox"), 0);
    assert_eq!(shops.count("SELECT COUNT(*) FROM carried"), 0);
    let wrong = "Courier another-key".to_owned();
    for token in [&shops.owner, &shops.clerk, &wrong, &String::new()] {
        for (method, path, body) in [
            ("GET", "/outbox", Value::Null),
            ("POST", "/outbox/told", json!({ "told": [] })),
            ("PUT", "/sides", json!({ "asked": 1, "sides": [] })),
        ] {
            let answer = shops.ask(token, "", method, path, body).await;
            assert_eq!(answer.status, 401, "{method} {path}");
        }
    }
    // The courier opens nothing else, and a server without one lets nobody in.
    for path in ["/me", "/expenses", "/sides", "/photos/recent"] {
        assert_eq!(
            shops
                .ask(COURIER, "", "GET", path, Value::Null)
                .await
                .status,
            401
        );
    }
    let without = Shops {
        app: router(App::open(&shops.db.address).unwrap()),
        ..shops
    };
    assert_eq!(
        without
            .ask(COURIER, "", "GET", "/outbox", Value::Null)
            .await
            .status,
        401
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn everything_goes_over_as_it_is_now_and_under_one_name() {
    let shops = Shops::followed().await;
    let clerk = &shops.clerk;
    let person = json!({ "name": "Mya", "shop_id": 2, "joined": "2026-01-01" });
    let person = shops.ok(&shops.owner, "p", "/people", person).await["id"].clone();
    let expense = shops.ok(clerk, "e", "/expenses", spend(500)).await["id"].clone();
    let photo = shops.photo(clerk, "").await;
    let mut with_photo = arrival();
    with_photo["photos"] = json!([photo]);
    let arrived = shops.ok(clerk, "a", "/arrivals", with_photo).await["id"].clone();
    let owed = json!({ "customer_id": 1, "note": "1 box" });
    let owed = shops.ok(clerk, "o", "/owed-goods", owed).await["id"].clone();
    let scan = json!({ "action": "come", "person_id": person });
    let scan = shops.ok(clerk, "s", "/attendance/scan", scan).await;
    let late = json!({ "action": "come", "person_id": person, "at": 1, "clock_sure": true });
    // Too old, so it is no record.
    assert_eq!(
        shops
            .ask(clerk, "l", "POST", "/attendance/late", late)
            .await
            .status,
        422
    );

    let first = shops.outbox().await;
    let kinds: Vec<&str> = first
        .iter()
        .map(|one| one["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["person", "expense", "arrival", "owed", "attendance"]
    );
    let record = |kind: &str| {
        let found = first.iter().find(|one| one["kind"] == kind).unwrap();
        assert_eq!(
            (&found["shop_id"], &found["shop"]),
            (&json!(2), &json!("B"))
        );
        found["record"].clone()
    };
    assert_eq!(record("expense")["id"], "lab-key-e");
    assert_eq!(record("expense")["amount_cents"], 500);
    assert_eq!(record("expense")["voided"], false);
    assert!(record("expense")["created_at"].as_i64().unwrap() > 0);
    assert_eq!(record("arrival")["supplier"], "Printer");
    assert_eq!(record("arrival")["photos"], json!([photo.to_string()]));
    assert_eq!(record("owed")["customer"], "Aye");
    let day = record("attendance");
    assert_eq!(day["person"], record("person")["id"]);
    assert_eq!(day["scans"], json!(["lab-key-s"]));
    assert_eq!(day["came_at"], scan["at"]);

    // The courier can fetch the photo, and nobody else can this way.
    let (status, bytes) = shops.courier_photo(&photo.to_string(), COURIER).await;
    assert_eq!((status, &bytes[..2]), (200, &b"\xFF\xD8"[..]));
    let person_key = format!("Bearer {clerk}");
    assert_eq!(
        shops.courier_photo(&photo.to_string(), &person_key).await.0,
        401
    );

    // A phone keeps its entry until the other program has it.
    for key in ["e", "a", "o", "s"] {
        assert!(!shops.copied(key).await, "{key}");
    }
    shops.take(&first).await;
    for key in ["e", "a", "o", "s"] {
        assert!(shops.copied(key).await, "{key}");
    }
    assert_eq!(shops.outbox().await, Vec::<Value>::new());

    // What happens to them later goes over as well, under the same name.
    let reason = json!({ "reason": "typed wrong" });
    shops
        .ok(
            &shops.owner,
            "v",
            &format!("/expenses/{expense}/void"),
            reason.clone(),
        )
        .await;
    shops
        .ok(clerk, "", &format!("/arrivals/{arrived}/cancel"), reason)
        .await;
    shops
        .ok(clerk, "", &format!("/owed-goods/{owed}/deliver"), json!({}))
        .await;
    let event = &scan["event_id"];
    shops
        .photo(clerk, &format!("?for=attendance&of={event}"))
        .await;
    let second = shops.outbox().await;
    let kinds: Vec<&str> = second
        .iter()
        .map(|one| one["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["expense", "arrival", "owed", "attendance"]);
    assert_eq!(second[0]["record"]["voided"], true);
    assert_eq!(second[1]["record"]["cancelled_reason"], "typed wrong");
    assert!(second[2]["record"]["delivered_at"].is_i64());
    assert_eq!(
        second[3]["record"]["came_photos"].as_array().unwrap().len(),
        1
    );
    for (before, after) in first[1..].iter().zip(&second) {
        assert_eq!(before["record"]["id"], after["record"]["id"]);
    }
    assert!(!shops.copied("e").await);
}

/// The answer to an entry can get lost, and an owner says yes or no much later.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_can_ask_what_became_of_its_entries() {
    let shops = Shops::followed().await;
    let (owner, door) = (&shops.owner, &shops.phone);
    let now = shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT");
    let saved = async |who: &str, keys: &[&str]| -> Vec<Value> {
        let keys: Vec<String> = keys.iter().map(|key| format!("lab-key-{key}")).collect();
        let answer = shops.ok(who, "", "/copied", json!({ "keys": keys })).await;
        assert_eq!(answer["copied"], json!([]));
        answer["saved"].as_array().unwrap().clone()
    };
    let line = |key: &str, kind: &str, id: &Value, status: Value| json!({ "key": format!("lab-key-{key}"), "kind": kind, "id": id, "status": status });
    let mut badges = Vec::new();
    for name in ["Mya", "Hla"] {
        let person = json!({ "name": name, "shop_id": 2, "joined": "2026-01-01" });
        let person = shops.ok(owner, name, "/people", person).await["id"].clone();
        let path = format!("/people/{person}/badge");
        badges.push(shops.ok(owner, "", &path, json!({})).await["badge"].clone());
    }

    let arrived = shops.ok(door, "a", "/arrivals", arrival()).await["id"].clone();
    let owed = json!({ "customer_id": 1, "note": "1 box" });
    let owed = shops.ok(door, "o", "/owed-goods", owed).await["id"].clone();
    let spent = shops.ok(door, "e", "/expenses", spend(500)).await["id"].clone();
    let method = json!({ "name": "E-Pay" });
    let method = shops.ok(owner, "m", "/payment-methods", method).await["id"].clone();
    let paid = json!({ "method_id": method, "amount_cents": 700, "paid_at": now });
    let paid = shops.ok(door, "p", "/noted-payments", paid).await["id"].clone();
    let scan = json!({ "action": "come", "badge": badges[0] });
    let scan = shops.ok(door, "s", "/attendance/scan", scan).await["event_id"].clone();
    let mut late = Vec::new();
    for key in ["yes", "no"] {
        let body = json!({ "action": "come", "badge": badges[1], "at": now, "clock_sure": true });
        late.push(shops.ok(door, key, "/attendance/late", body).await["id"].clone());
    }
    let mut waits = Vec::new();
    for key in ["pay", "nay"] {
        let mut body = spend(600);
        body["late"] = json!({ "at": now, "clock_sure": false, "shop_id": 2 });
        waits.push(shops.ok(door, key, "/expenses", body).await["late_entry_id"].clone());
    }

    let plain = ["a", "o", "e", "p", "s", "nobody"];
    let expected = vec![
        line("a", "arrival", &arrived, Value::Null),
        line("e", "expense", &spent, Value::Null),
        line("o", "owed", &owed, Value::Null),
        line("p", "payment", &paid, Value::Null),
        line("s", "scan", &scan, json!("came")),
    ];
    assert_eq!(saved(door, &plain).await, expected);
    // Not for a colleague in the same shop.
    assert_eq!(saved(&shops.clerk, &plain).await, Vec::<Value>::new());

    let asked = ["nay", "no", "pay", "yes"];
    let answered = |yes: &str, no: &str| {
        vec![
            line("nay", "late_expense", &waits[1], json!(no)),
            line("no", "late_scan", &late[1], json!(no)),
            line("pay", "late_expense", &waits[0], json!(yes)),
            line("yes", "late_scan", &late[0], json!(yes)),
        ]
    };
    assert_eq!(saved(door, &asked).await, answered("waiting", "waiting"));
    for (id, allow) in late.iter().zip([true, false]) {
        let path = format!("/attendance/late/{id}/answer");
        shops.ok(owner, "", &path, json!({ "allow": allow })).await;
    }
    let date = shops.db.query::<String>(
        "SELECT business_date::TEXT FROM late_entries LIMIT 1",
        |row| row.get(0),
    );
    let yes = json!({ "allow": true, "version": 1, "count_id": null, "date": date[0] });
    let no = json!({ "allow": false, "version": 1, "reason": "not ours" });
    for (id, body) in waits.iter().zip([yes, no]) {
        let path = format!("/late-entries/{id}/answer");
        shops.ok(owner, &format!("answer-{id}"), &path, body).await;
    }
    assert_eq!(saved(door, &asked).await, answered("accepted", "refused"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expense_that_waits_for_the_owner_goes_over_once() {
    let shops = Shops::followed().await;
    let (owner, door) = (&shops.owner, &shops.phone);
    let hour_ago = shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT") - 3600;
    let late = |at: i64, cents: i64| {
        let mut body = spend(cents);
        body["late"] = json!({ "at": at, "clock_sure": false, "shop_id": 2 });
        body
    };
    let mut waiting = Vec::new();
    for (key, cents) in [("yes", 700), ("no", 800), ("fast", 900)] {
        let body = late(hour_ago, cents);
        let answer = shops.ok(door, key, "/expenses", body).await;
        assert_eq!(answer["waiting"], true);
        waiting.push(answer["late_entry_id"].clone());
    }
    let answer = async |entry: &Value, key: &str, body: Value| {
        let path = format!("/late-entries/{entry}/answer");
        shops.ask(owner, key, "POST", &path, body).await
    };
    let date = shops.db.query::<String>(
        "SELECT business_date::TEXT FROM late_entries LIMIT 1",
        |row| row.get(0),
    );
    let yes = json!({ "allow": true, "version": 1, "count_id": null, "date": date[0] });
    // The other program has not heard of this one before the owner accepts it.
    assert_eq!(answer(&waiting[2], "y3", yes.clone()).await.status, 200);

    let first = shops.outbox().await;
    let shown = |records: &[Value]| -> Vec<(String, String, i64, bool)> {
        let one = |one: &Value| {
            let record = &one["record"];
            (
                one["kind"].as_str().unwrap().to_owned(),
                record["id"].as_str().unwrap().replace("lab-key-", ""),
                record["amount_cents"].as_i64().unwrap(),
                record["voided"].as_bool().unwrap(),
            )
        };
        records.iter().map(one).collect()
    };
    let line = |kind: &str, id: &str, cents: i64, voided: bool| {
        (kind.to_owned(), id.to_owned(), cents, voided)
    };
    assert_eq!(
        shown(&first),
        [
            line("late_expense", "yes", 700, false),
            line("late_expense", "no", 800, false),
            line("late_expense", "fast", 900, false),
            // Under the same name, and newer.
            line("expense", "fast", 900, false),
        ]
    );
    assert_eq!(first[3]["record"]["created_at"], hour_ago);
    assert!(!shops.copied("yes").await);
    shops.take(&first).await;
    for key in ["yes", "no", "fast"] {
        assert!(shops.copied(key).await, "{key}");
    }

    assert_eq!(answer(&waiting[0], "y1", yes.clone()).await.status, 200);
    let no = json!({ "allow": false, "version": 1, "reason": "not ours" });
    assert_eq!(answer(&waiting[1], "y2", no).await.status, 200);
    let second = shops.outbox().await;
    assert_eq!(
        shown(&second),
        [
            line("expense", "yes", 700, false),
            line("late_expense", "no", 800, true),
        ]
    );

    // After a way back the other program has the word.
    let more = shops.ok(door, "more", "/expenses", late(hour_ago, 100));
    let more = more.await["late_entry_id"].clone();
    shops.say("there", 2).await;
    let refused = shops.ask(door, "l", "POST", "/expenses", late(hour_ago, 100));
    assert_eq!(refused.await.body["error"], "other_side");
    let refused = answer(&more, "y4", yes).await;
    assert_eq!(refused.body["error"], "other_side", "{refused:?}");
}

/// A phone may say anything about a time that it is not sure of.
#[tokio::test(flavor = "multi_thread")]
async fn a_clock_that_shows_no_time_at_all_holds_nothing_up() {
    let shops = Shops::followed().await;
    for (key, at) in [("high", i64::MAX), ("low", i64::MIN), ("zero", 0)] {
        let mut body = arrival();
        body["late"] = json!({ "at": at, "clock_sure": false, "shop_id": 2 });
        shops.ok(&shops.phone, key, "/arrivals", body).await;
    }
    let records = shops.outbox().await;
    assert_eq!(records.len(), 3);
    let now = shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT");
    for one in &records {
        let written = one["record"]["created_at"].as_i64().unwrap();
        assert!((now - 60..=now).contains(&written), "{one}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_while_the_courier_is_on_the_way_is_not_forgotten() {
    let shops = Shops::followed().await;
    let id = shops.ok(&shops.clerk, "a", "/arrivals", arrival()).await["id"].clone();
    let before = shops.outbox().await;
    let reason = json!({ "reason": "twice" });
    shops
        .ok(&shops.clerk, "", &format!("/arrivals/{id}/cancel"), reason)
        .await;
    shops.take(&before).await;
    assert!(!shops.copied("a").await);
    let after = shops.outbox().await;
    assert_eq!(after[0]["record"]["cancelled_reason"], "twice");
    shops.take(&after).await;
    // An older answer that comes late changes nothing.
    shops.take(&before).await;
    assert!(shops.copied("a").await);

    // What the other program refuses holds up nothing, and the owner sees why.
    shops.ok(&shops.clerk, "b", "/arrivals", arrival()).await;
    let one = shops.outbox().await.remove(0);
    let told = json!({ "told": [{ "kind": one["kind"], "here": one["here"], "seq": one["seq"],
                                  "refused": "changed there" }] });
    shops.ok(COURIER, "", "/outbox/told", told).await;
    shops.ok(&shops.clerk, "c", "/arrivals", arrival()).await;
    assert_eq!(shops.outbox().await.len(), 1);
    let seen = shops
        .ask(&shops.owner, "", "GET", "/sides", Value::Null)
        .await
        .body;
    assert_eq!(
        (&seen["waiting"], &seen["refused"][0]["why"]),
        (&json!(1), &json!("changed there"))
    );
    let seen = shops
        .ask(&shops.clerk, "", "GET", "/sides", Value::Null)
        .await
        .body;
    assert!(seen["refused"].is_null() && seen["sides"].as_array().unwrap().len() == 5);
    shops
        .ok(&shops.owner, "", "/outbox/again", Value::Null)
        .await;
    assert_eq!(shops.outbox().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_one_side_writes_down() {
    let shops = Shops::followed().await;
    let clerk = &shops.clerk;
    let id = shops.ok(clerk, "a", "/arrivals", arrival()).await["id"].clone();
    // The owner goes back. This side closes at once.
    let stop = json!({ "shop_id": 2, "kind": "arrivals", "turn": 2 });
    assert_eq!(
        shops
            .ask(clerk, "", "POST", "/sides/stop", stop.clone())
            .await
            .status,
        403
    );
    for _ in 0..2 {
        let answer = shops
            .ok(&shops.owner, "", "/sides/stop", stop.clone())
            .await;
        assert_eq!(answer, json!({ "side": "closing", "turn": 2 }));
    }
    let refused = shops.ask(clerk, "b", "POST", "/arrivals", arrival()).await;
    assert_eq!(
        (refused.status, &refused.body["error"]),
        (409, &json!("other_side"))
    );
    let cancel = format!("/arrivals/{id}/cancel");
    let reason = json!({ "reason": "twice" });
    assert_eq!(
        shops.ask(clerk, "", "POST", &cancel, reason).await.status,
        409
    );
    // The answer to the one that was saved is still there, in case it got lost.
    assert_eq!(shops.ok(clerk, "a", "/arrivals", arrival()).await["id"], id);
    // Other work goes on, and so does what waits to go over.
    shops.ok(clerk, "e", "/expenses", spend(500)).await;
    assert_eq!(shops.outbox().await.len(), 2);

    // The courier has not heard of it yet. That does not open it again.
    shops.say("here", 1).await;
    assert_eq!(
        shops
            .ask(clerk, "b", "POST", "/arrivals", arrival())
            .await
            .status,
        409
    );
    let now = shops.say("there", 2).await;
    assert!(
        now.as_array()
            .unwrap()
            .iter()
            .all(|one| one["side"] == "there")
    );
    assert_eq!(
        shops
            .ask(clerk, "f", "POST", "/expenses", spend(5))
            .await
            .status,
        409
    );
    shops.say("here", 2).await;
    assert_eq!(
        shops
            .ask(clerk, "f", "POST", "/expenses", spend(5))
            .await
            .status,
        409
    );
    shops.say("here", 3).await;
    // The refused ones used up no key.
    shops.ok(clerk, "b", "/arrivals", arrival()).await;
    let late = shops
        .ask(&shops.owner, "", "POST", "/sides/stop", stop)
        .await;
    assert_eq!(
        (late.status, &late.body["error"]),
        (409, &json!("already_changed"))
    );

    // A phone was at the other side in the meantime and saw turn 4 there.
    let heard = json!({ "kind": "arrivals", "turn": 4 });
    shops.ok(clerk, "", "/sides/heard", heard.clone()).await;
    assert_eq!(
        shops
            .ask(clerk, "c", "POST", "/arrivals", arrival())
            .await
            .status,
        409
    );
    shops.say("here", 3).await;
    // It was wrong about that.
    shops.ok(clerk, "c", "/arrivals", arrival()).await;
    shops
        .ok(
            clerk,
            "",
            "/sides/heard",
            json!({ "kind": "arrivals", "turn": 3 }),
        )
        .await;
    shops.ok(clerk, "d", "/arrivals", arrival()).await;

    // Shop A has no other side.
    let far =
        shops.put_sides(json!([{ "shop_id": 2, "kind": "sales", "side": "here", "turn": 1 }]));
    assert!(far.await.status >= 400);
}

/// The server was away. The shops may have gone back since, so it first has to ask.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_starts_again_waits_for_the_courier() {
    let shops = Shops::followed().await;
    shops.ok(&shops.clerk, "a", "/arrivals", arrival()).await;
    shops.state.begin().await.unwrap();
    let refused = shops
        .ask(&shops.clerk, "b", "POST", "/arrivals", arrival())
        .await;
    assert_eq!(refused.body["error"], "other_side");
    // What it had not told yet goes over even so, and the courier hears that it is needed.
    let answer = shops.ask(COURIER, "", "GET", "/outbox", Value::Null).await;
    assert_eq!(answer.body["records"].as_array().unwrap().len(), 1);
    assert_eq!(answer.body["ask"], true);
    shops.say("here", 1).await;
    let answer = shops.ask(COURIER, "", "GET", "/outbox", Value::Null).await;
    assert_eq!(answer.body["ask"], false);
    shops.ok(&shops.clerk, "b", "/arrivals", arrival()).await;
}

/// It may have been put back from a backup of the time before there were sides.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_sides_that_starts_again_waits_for_the_courier_too() {
    let shops = Shops::open().await;
    shops.ok(&shops.clerk, "a", "/arrivals", arrival()).await;
    shops.state.begin().await.unwrap();
    let ask = async || {
        let answer = shops.ask(COURIER, "", "GET", "/outbox", Value::Null).await;
        answer.body["ask"].clone()
    };
    assert_eq!(ask().await, true);
    let refused = shops.ask(&shops.clerk, "b", "POST", "/arrivals", arrival());
    assert_eq!(refused.await.body["error"], "other_side");
    let nothing = json!({ "asked": 0, "sides": [] });
    let answer = shops.ask(COURIER, "", "PUT", "/sides", nothing).await;
    assert_eq!((answer.status, ask().await), (200, json!(true)));
    assert_eq!(shops.put_sides(json!([])).await.status, 200);
    assert_eq!(ask().await, false);
    shops.ok(&shops.clerk, "b", "/arrivals", arrival()).await;

    // Without a courier nobody would ever say anything.
    let alone = App::open(&shops.db.address).unwrap();
    alone.begin().await.unwrap();
    shops.ok(&shops.clerk, "c", "/arrivals", arrival()).await;
}

/// The database was put back while the server ran, so it still believes that it is open.
#[tokio::test(flavor = "multi_thread")]
async fn work_that_lacks_something_stays_closed_until_the_next_change() {
    let shops = Shops::followed().await;
    let save = async |key: &str| {
        let answer = (shops.ask(&shops.clerk, key, "POST", "/arrivals", arrival())).await;
        answer.status
    };
    assert_eq!(save("a").await, 200);
    let lacking = json!([{ "shop_id": 2, "kind": "arrivals", "side": "here", "turn": 1,
                           "lacks": true }]);
    assert_eq!(shops.put_sides(lacking.clone()).await.status, 200);
    assert_eq!(save("b").await, 409);
    // From a second courier that has not heard of it.
    shops.say("here", 1).await;
    assert_eq!(save("b").await, 409);
    shops.say("closing", 2).await;
    assert_eq!(shops.put_sides(lacking).await.status, 200);
    shops.say("here", 2).await;
    assert_eq!(save("b").await, 200);
}

/// The courier read from one server and answers another, because a backup was put back meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_for_the_server_before_the_backup_counts_for_nothing() {
    let shops = Shops::followed().await;
    shops.ok(&shops.clerk, "a", "/arrivals", arrival()).await;
    let read = async || {
        shops
            .ask(COURIER, "", "GET", "/outbox", Value::Null)
            .await
            .body
    };
    let say = async |asked: &Value, was: i64, now: i64| {
        let sides = json!([{ "shop_id": 2, "kind": "arrivals", "side": "there", "turn": 2 }]);
        let look = json!({ "was": was, "now": now });
        let body = json!({ "asked": asked, "sides": sides, "look": look });
        let answer = shops.ask(COURIER, "", "PUT", "/sides", body).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        let rows = answer.body.as_array().unwrap().clone();
        let its = rows.iter().find(|row| row["kind"] == "arrivals").unwrap();
        (its["side"].clone(), read().await["look"].clone())
    };
    let first = read().await;
    assert_eq!(first["look"], 0);
    let told = |was: i64, now: i64| {
        let one = &first["records"][0];
        let one = json!({ "kind": one["kind"], "here": one["here"], "seq": one["seq"] });
        json!({ "told": [one], "look": { "was": was, "now": now } })
    };
    let answer = shops
        .ask(COURIER, "", "POST", "/outbox/told", told(9, 10))
        .await;
    assert_eq!((answer.status, shops.outbox().await.len()), (409, 1));
    shops.ok(COURIER, "", "/outbox/told", told(0, 7)).await;
    assert_eq!(shops.outbox().await.len(), 0);

    let asked = &first["asked"];
    assert_eq!(say(asked, 8, 9).await, (json!("here"), json!(7)));
    // An answer that is only late is as good as before, and never lowers the number.
    assert_eq!(say(asked, 0, 3).await, (json!("there"), json!(7)));
    // A start draws another number, not the next.
    shops.state.begin().await.unwrap();
    let after = read().await["asked"].as_i64().unwrap();
    assert!((after - asked.as_i64().unwrap()).abs() > 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_after_a_backup_gets_a_higher_number_than_the_other_side_knows() {
    let shops = Shops::followed().await;
    let look = async || {
        shops
            .ask(COURIER, "", "GET", "/outbox", Value::Null)
            .await
            .body
    };
    shops.ok(&shops.clerk, "a", "/arrivals", arrival()).await;
    let first = look().await["seq"].as_i64().unwrap();
    // The sequence of a database that was put back can be ahead of its rows.
    shops
        .db
        .run("SELECT setval('outbox_seq', last_value + 32) FROM outbox_seq");
    let now = look().await;
    assert_eq!(now["seq"], first);
    assert_eq!(now["sides"].as_array().unwrap().len(), KINDS.len());
    for (newest, at_least) in [
        (first + 1000, first + 1001),
        (5, first + 1002),
        (first + 5000, first + 5001),
    ] {
        if newest == first + 5000 {
            // One that gave out no number yet gives out the one that it stands at.
            let sql = format!("SELECT setval('outbox_seq', {newest}, false)");
            shops.db.run(&sql);
        }
        let body = json!({ "asked": look().await["asked"], "sides": [], "newest": newest });
        let answer = shops.ask(COURIER, "", "PUT", "/sides", body).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        shops
            .ok(&shops.clerk, &newest.to_string(), "/arrivals", arrival())
            .await;
        assert_eq!(look().await["seq"], at_least);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_nobody_has_said_anything_about_is_not_written_down_here() {
    let shops = Shops::open().await;
    // Before there are sides, everything is.
    let person = json!({ "name": "Mya", "shop_id": 2, "joined": "2026-01-01" });
    let person = (shops.ok(&shops.owner, "p", "/people", person).await)["id"].clone();
    shops.ok(&shops.clerk, "e", "/expenses", spend(500)).await;
    let one = |kind| json!([{ "shop_id": 2, "kind": kind, "side": "here", "turn": 1 }]);
    assert_eq!(shops.put_sides(one("arrivals")).await.status, 200);
    let refused = shops.ask(&shops.clerk, "f", "POST", "/expenses", spend(600));
    assert_eq!(refused.await.body["error"], "other_side");
    // Nobody but this server has these, so the phone keeps them.
    assert!(!shops.copied("e").await && !shops.copied("f").await);

    // Somebody who was added before goes over with the first scan.
    assert_eq!(shops.put_sides(one("attendance")).await.status, 200);
    let scan = json!({ "action": "come", "person_id": person });
    shops
        .ok(&shops.clerk, "s", "/attendance/scan", scan.clone())
        .await;
    let records = shops.outbox().await;
    let kinds: Vec<_> = records.iter().map(|one| &one["kind"]).collect();
    assert_eq!(kinds, ["person", "attendance"]);
    assert_eq!(records[1]["record"]["person"], records[0]["record"]["id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_from_before_a_report_opens_nothing() {
    let shops = Shops::followed().await;
    let clerk = &shops.clerk;
    let read = shops.ask(COURIER, "", "GET", "/outbox", Value::Null).await;
    let sides = json!([{ "shop_id": 2, "kind": "arrivals", "side": "here", "turn": 1 }]);
    let late = json!({ "asked": read.body["asked"], "sides": sides });
    // The courier is on its way while a phone hears of a newer turn.
    let heard = json!({ "kind": "arrivals", "turn": 2 });
    shops.ok(clerk, "", "/sides/heard", heard).await;
    let answer = shops.ask(COURIER, "", "PUT", "/sides", late.clone()).await;
    assert_eq!(answer.status, 200, "{answer:?}");
    let refused = shops.ask(clerk, "a", "POST", "/arrivals", arrival()).await;
    assert_eq!(refused.body["error"], "other_side");
    // The same after a restart.
    shops.say("here", 1).await;
    shops.ok(clerk, "a", "/arrivals", arrival()).await;
    shops.state.begin().await.unwrap();
    shops.ask(COURIER, "", "PUT", "/sides", late).await;
    let refused = shops.ask(clerk, "b", "POST", "/arrivals", arrival()).await;
    assert_eq!(refused.body["error"], "other_side");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_closes_first_and_opens_with_the_same_turn() {
    let shops = Shops::open().await;
    let clerk = &shops.clerk;
    let save = async |key: &str| {
        let answer = shops.ask(clerk, key, "POST", "/arrivals", arrival()).await;
        answer.status
    };
    shops.say("closing", 1).await;
    assert_eq!(save("a").await, 409);
    shops.say("here", 1).await;
    assert_eq!(save("a").await, 200);
    // From a second courier that was slow.
    shops.say("closing", 1).await;
    assert_eq!(save("b").await, 200);
    shops.say("closing", 2).await;
    shops.say("there", 2).await;
    shops.say("here", 2).await;
    assert_eq!(save("c").await, 409);
}

/// The vouchers of goods are written down here, whichever side the arrivals are on.
#[tokio::test(flavor = "multi_thread")]
async fn a_purchase_of_goods_that_arrived_goes_on_after_a_way_back() {
    let shops = Shops::followed().await;
    let owner = &shops.owner;
    let clerk = &shops.clerk;
    let id = shops.ok(clerk, "a", "/arrivals", arrival()).await["id"].clone();
    shops.take(&shops.outbox().await).await;
    let goods = json!({ "code": "PEN", "name": "Pen", "sale_unit": "pcs", "prices": {} });
    let product = shops.ok(owner, "g", "/products", goods).await["id"].clone();
    let supplier = json!({ "name": "Printer", "phone": "0922222222" });
    let supplier = (shops.ok(owner, "s", "/parties/suppliers", supplier)).await["id"].clone();
    shops
        .db
        .run("UPDATE users SET can_purchase = true, can_see_costs = true WHERE username = 'clerk'");
    shops.say("there", 2).await;
    let purchase = json!({ "supplier_id": supplier, "arrival_id": id,
        "lines": [{ "product_id": product, "qty": 5, "unit_price_cents": 100 }] });
    let bought = shops.ok(clerk, "b", "/purchases", purchase).await["id"].clone();
    let void = format!("/purchases/{bought}/void");
    shops
        .ok(owner, "v", &void, json!({ "reason": "wrong" }))
        .await;
    assert_eq!(shops.outbox().await, Vec::<Value>::new());
}

/// An entry was sent to the other side, the answer got lost, and then the work came here.
#[tokio::test(flavor = "multi_thread")]
async fn what_came_from_the_other_side_is_not_written_down_twice() {
    let shops = Shops::open().await;
    shops.say("there", 1).await;
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("rows.csv");
    let import = async |kind: &str, rows: &str| {
        std::fs::write(&file, rows).unwrap();
        ops::import(&shops.state, kind, None, &file).await.unwrap()
    };
    // It comes in although the other side has the work, and does not go back.
    import(
        "arrivals",
        "id,shop,at,supplier,note\nlab-key-a,B,2026-12-01 08:00:00,Printer,\n",
    )
    .await;
    import(
        "old-records",
        "kind,id,shop,date,at,amount,title,status,note,details,deleted\n\
         expense,lab-key-e,B,2026-12-01,,5,Tea,,,,false\n",
    )
    .await;
    shops.say("here", 2).await;
    assert_eq!(shops.outbox().await, Vec::<Value>::new());
    let known = shops.ok(&shops.clerk, "a", "/arrivals", arrival()).await;
    assert_eq!(known, json!({ "id": 1, "known": true }));
    let known = shops.ok(&shops.clerk, "e", "/expenses", spend(500)).await;
    assert_eq!(known, json!({ "old_record_id": 1, "known": true }));
    assert_eq!(shops.count("SELECT COUNT(*) FROM arrivals"), 1);
    assert_eq!(shops.count("SELECT COUNT(*) FROM expenses"), 0);
    assert!(shops.copied("a").await);
    // Changed here, it goes back under the name it had there.
    let reason = json!({ "reason": "twice" });
    shops
        .ok(&shops.clerk, "", "/arrivals/1/cancel", reason)
        .await;
    assert_eq!(shops.outbox().await[0]["record"]["id"], "lab-key-a");
}

/// Many save while the owner goes back. Each entry is either saved, and goes over, or refused.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_saved_after_the_side_closed() {
    const SAVERS: usize = 32;
    let shops = Arc::new(Shops::followed().await);
    let mut saving = tokio::task::JoinSet::new();
    for one in 0..SAVERS {
        let shops = shops.clone();
        // Goes on until it is refused, so that the side closes in the middle however slow this is.
        saving.spawn(async move {
            for saved in 0.. {
                let key = format!("many-{one}-{saved}");
                let answer = shops.ask(&shops.clerk, &key, "POST", "/arrivals", arrival());
                match answer.await.status {
                    200 => {}
                    409 => return saved,
                    other => panic!("{other}"),
                }
            }
            unreachable!()
        });
    }
    while shops.count("SELECT COUNT(*) FROM arrivals") < 20 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let stop = json!({ "shop_id": 2, "kind": "arrivals", "turn": 2 });
    shops.ok(&shops.owner, "", "/sides/stop", stop).await;
    let when_closed = shops.count("SELECT COUNT(*) FROM arrivals");
    let refused = tokio::time::timeout(Duration::from_secs(60), saving.join_all()).await;
    let refused = refused.expect("a side that has closed still saves");
    assert_eq!(refused.len(), SAVERS);
    let saved: usize = refused.iter().sum();
    assert_eq!(shops.count("SELECT COUNT(*) FROM arrivals"), saved as i64);
    assert_eq!(
        when_closed, saved as i64,
        "one was saved after the side had closed"
    );
    let mut gone = 0;
    loop {
        let some = shops.outbox().await;
        if some.is_empty() {
            break;
        }
        gone += some.len();
        shops.take(&some).await;
    }
    assert_eq!(gone, saved);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_electronic_payment_goes_over_with_its_proof_and_can_be_taken_back_there() {
    let shops = Shops::followed().await;
    let clerk = &shops.clerk;
    let method = json!({ "name": "Pay" });
    shops.ok(&shops.owner, "", "/payment-methods", method).await;
    let method: i64 = shops.count("SELECT id FROM payment_methods WHERE name = 'Pay'");
    let photo = shops.photo(clerk, "").await;
    let paid_at = shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT");
    let body = |amount: i64, photo: Option<i64>| {
        json!({ "method_id": method, "amount_cents": amount, "paid_at": paid_at,
                "reference": format!("ref {amount}"), "sender": "Aye", "customer_name": "Aye",
                "note": "books", "photo_id": photo })
    };
    let noted = shops.ok(clerk, "pay", "/noted-payments", body(700, Some(photo)));
    let noted = noted.await["id"].clone();

    let first = shops.outbox().await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["kind"], "payment");
    let record = &first[0]["record"];
    assert_eq!(record["id"], "lab-key-pay");
    assert_eq!(record["amount_cents"], 700);
    assert_eq!(record["method"], "Pay");
    assert_eq!(record["paid_at"], paid_at);
    assert_eq!(record["reference"], "ref 700");
    assert_eq!(record["customer_name"], "Aye");
    assert_eq!(record["photos"], json!([photo.to_string()]));
    assert_eq!(record["voided"], false);
    let proof = shops.courier_photo(&photo.to_string(), COURIER).await;
    assert_eq!(proof.0, 200);
    assert!(!shops.copied("pay").await);
    shops.take(&first).await;
    assert!(shops.copied("pay").await);

    // Taken back: the other side hears of it under the same name.
    let undo = json!({ "version": 1, "reason": "typed twice" });
    let path = format!("/noted-payments/{noted}/void");
    shops.ok(clerk, "undo", &path, undo).await;
    let second = shops.outbox().await;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0]["record"]["id"], "lab-key-pay");
    assert_eq!(second[0]["record"]["voided"], true);

    // One that the other side has already is not written down twice.
    (shops.db)
        .run("INSERT INTO carried (kind, outside_id, id) VALUES ('payment', 'lab-key-there', 77)");
    let known = shops
        .ok(clerk, "there", "/noted-payments", body(800, None))
        .await;
    assert_eq!(known, json!({ "id": 77, "known": true }));

    // And with the payments on the other side, none is.
    shops.say("there", 2).await;
    let refused = shops
        .ask(clerk, "late", "POST", "/noted-payments", body(900, None))
        .await;
    assert_eq!(
        (refused.status, &refused.body["error"]),
        (409, &json!("other_side"))
    );
    assert_eq!(shops.count("SELECT COUNT(*) FROM noted_payments"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_need_not_keep_a_scan_for_ever() {
    let shops = Shops::followed().await;
    let one = |kind| json!({ "shop_id": 1, "kind": kind, "side": "here", "turn": 1 });
    let answer = shops.put_sides(KINDS.map(one).into_iter().collect()).await;
    assert_eq!(answer.status, 200, "{answer:?}");
    let person = json!({ "name": "Mya", "shop_id": 1, "joined": "2026-01-01" });
    let person = shops.ok(&shops.owner, "p", "/people", person).await["id"].clone();
    let staff = json!({ "username": "other", "password": "long-password", "shop_ids": [1],
                        "can_manage_people": true });
    shops.ok(&shops.owner, "", "/staff", staff).await;
    let other = Setup::new(&shops.app, &shops.db).login("other", None).await;
    let scan = |action| json!({ "action": action, "person_id": person });

    let came = shops
        .ok(&other, "come", "/attendance/scan", scan("come"))
        .await;
    assert_eq!(
        (&came["status"], &came["known"]),
        (&json!("came"), &Value::Null)
    );
    // The second time nothing is saved, so there is nothing to wait for.
    let again = shops
        .ok(&other, "again", "/attendance/scan", scan("come"))
        .await;
    assert_eq!(
        (&again["status"], &again["known"]),
        (&json!("already_here"), &json!(true))
    );

    // They came in shop A and leave in shop B. The phone there hears that it went over.
    shops
        .db
        .run("UPDATE attendance SET came_at = came_at - 7200");
    let clerk = &shops.clerk;
    shops
        .ok(clerk, "leave", "/attendance/scan", scan("leave"))
        .await;
    assert!(!shops.copied("leave").await);
    shops.take(&shops.outbox().await).await;
    assert!(shops.copied("leave").await);
    // Not its own.
    assert!(!shops.copied("come").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn goods_from_another_shop_go_over_with_who_brought_them() {
    let shops = Shops::followed().await;
    let person = json!({ "name": "Mya", "shop_id": 2, "joined": "2026-01-01" });
    let person = shops.ok(&shops.owner, "p", "/people", person).await["id"].clone();
    let badge = format!("/people/{person}/badge");
    let badge = shops.ok(&shops.owner, "b", &badge, Value::Null).await["badge"].clone();
    let goods = json!({ "between_shops": true, "badge": badge, "note": "2 boxes" });
    shops.ok(&shops.clerk, "a", "/arrivals", goods).await;
    let records = shops.outbox().await;
    let record = |kind: &str| {
        let found = records.iter().find(|one| one["kind"] == kind);
        found.unwrap()["record"].clone()
    };
    let arrival = record("arrival");
    assert_eq!(arrival["brought_by"], record("person")["id"]);
    assert_eq!(
        (&arrival["supplier"], &arrival["from_shop"]),
        (&Value::Null, &Value::Null)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn goods_still_owed_go_over_again_with_the_new_phone_and_name() {
    let shops = Shops::followed().await;
    let clerk = &shops.clerk;
    let put = async |path: &str, version: i64, name: &str, phone: &str, address: &str| {
        let body = json!({ "name": name, "phone": phone, "address": address, "version": version });
        shops.ask(&shops.owner, "", "PUT", path, body).await
    };
    let owe = async |key: &str| {
        let goods = json!({ "customer_name": "Name Only", "note": "1 box" });
        shops.ok(clerk, key, "/owed-goods", goods).await["id"].clone()
    };
    let (open, done, gone) = (owe("o1").await, owe("o2").await, owe("o3").await);
    let ended = [
        (format!("/owed-goods/{done}/deliver"), json!({})),
        (
            format!("/owed-goods/{gone}/cancel"),
            json!({ "reason": "typed wrong" }),
        ),
    ];
    for (path, body) in ended {
        shops.ok(clerk, "", &path, body).await;
    }
    let first = shops.outbox().await;
    assert!(first.iter().all(|one| one["record"]["phone"] == ""));
    shops.take(&first).await;

    // The address alone does not go over, and can be changed without a phone.
    let path = "/parties/customers/2";
    let version = || shops.count("SELECT version FROM customers WHERE id = 2");
    let answer = put(path, version(), "Name Only", "", "Main street").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(shops.outbox().await, Vec::<Value>::new());

    let answer = put(path, version(), "Name Only", "09777", "Main street").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert!(!shops.copied("o1").await);
    let again = shops.outbox().await;
    assert_eq!(again.len(), 1, "{again:?}");
    assert_eq!(again[0]["here"], open);
    assert_eq!(again[0]["record"]["phone"], "09777");
    assert_eq!(again[0]["record"]["id"], "lab-key-o1");
    shops.take(&again).await;

    // Once there is a phone it stays.
    let answer = put(path, version(), "Name Only", " ", "Main street").await;
    assert_eq!(answer.body["error"], "phone_required", "{answer:?}");
    let answer = put(path, version(), "Other Name", "09777", "Main street").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(shops.outbox().await[0]["record"]["customer"], "Other Name");
    shops.take(&shops.outbox().await).await;

    // While the side closes, it still goes over.
    shops.say("closing", 2).await;
    let answer = put(path, version(), "Other Name", "09666", "").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(shops.outbox().await[0]["record"]["phone"], "09666");
    shops.take(&shops.outbox().await).await;

    // Nothing of this is refused or told once the other side writes it down.
    shops.say("there", 2).await;
    let answer = put(path, version(), "Other Name", "09888", "").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(shops.outbox().await, Vec::<Value>::new());

    // Nor after a restored backup, because what is here can be old.
    let lacks = json!([{ "shop_id": 2, "kind": "owed_goods", "side": "here", "turn": 3,
                         "lacks": true }]);
    assert_eq!(shops.put_sides(lacks).await.status, 200);
    let answer = put(path, version(), "Other Name", "09999", "").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(shops.outbox().await, Vec::<Value>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn goods_that_arrived_go_over_again_with_the_new_name_of_the_supplier() {
    let shops = Shops::followed().await;
    let supplier = json!({ "name": "Print House", "phone": "0922222222" });
    let supplier = (shops.ok(&shops.owner, "", "/parties/suppliers", supplier)).await;
    let id = supplier["id"].clone();
    let goods = json!({ "supplier_id": id, "note": "2 boxes" });
    shops.ok(&shops.clerk, "a", "/arrivals", goods).await;
    shops.take(&shops.outbox().await).await;
    let version = shops.count("SELECT version FROM suppliers");
    let body = json!({ "name": "Paper House", "phone": "0922222222", "address": "",
                       "version": version });
    let path = format!("/parties/suppliers/{id}");
    let answer = shops.ask(&shops.owner, "", "PUT", &path, body).await;
    assert_eq!(answer.status, 200, "{answer:?}");
    let again = shops.outbox().await;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0]["record"]["supplier"], "Paper House");
}

/// The goods are saved but not finished yet when the phone changes, so the change waits for them.
#[tokio::test(flavor = "multi_thread")]
async fn goods_that_are_being_saved_do_not_miss_the_new_phone() {
    let shops = Shops::followed().await;
    let body = json!({ "name": "Aye", "phone": "0933333333", "address": "",
                       "version": shops.count("SELECT version FROM customers") });
    shops.db.run(
        "BEGIN; INSERT INTO owed_goods (shop_id, business_date, created_at, user_id, customer_id, note)
                VALUES (2, (now() AT TIME ZONE 'Asia/Yangon')::DATE, 1, 1, 1, '1 box')",
    );
    let change = shops.ask(&shops.owner, "", "PUT", "/parties/customers/1", body);
    let finish = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        shops.db.run("COMMIT");
    };
    let (answer, ()) = tokio::join!(change, finish);
    assert_eq!(answer.status, 200, "{answer:?}");
    let seen = shops.outbox().await;
    assert_eq!(seen[0]["record"]["phone"], "0933333333");
    // The insert drew the first number. The change has to tell it once more.
    assert!(seen[0]["seq"].as_i64() > Some(1), "{seen:?}");
}

/// A payment that is being noted has the shop and then asks for the side.
#[tokio::test(flavor = "multi_thread")]
async fn a_side_closes_without_getting_stuck_with_what_is_being_saved() {
    let shops = Shops::followed().await;
    (shops.db).run("BEGIN; SELECT 1 FROM shops WHERE id = 2 FOR UPDATE");
    let stop = json!({ "shop_id": 2, "kind": "payments", "turn": 2 });
    let stop = shops.ask(&shops.owner, "", "POST", "/sides/stop", stop);
    let save = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        // Less than PostgreSQL takes to find out that two wait for each other.
        shops.db.run(
            "SET LOCAL lock_timeout = '300ms';
             SELECT 1 FROM sides WHERE shop_id = 2 AND kind = 'payments' FOR SHARE; COMMIT",
        );
    };
    let (answer, ()) = tokio::join!(stop, save);
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(answer.body["side"], "closing");
}

// ------------------------------------------------------------------ the work comes here again

impl Shops {
    async fn import(&self, kind: &str, rows: &str) -> Result<usize, String> {
        let head = match kind {
            "changes" => "kind,id,decided,record",
            "brought" => "shop,kind,turn",
            "old-records" => "kind,id,shop,date,at,amount,title,status,note,details,deleted",
            "owed-goods" => "id,shop,at,customer,phone,note,receipt_back,here",
            _ => unreachable!(),
        };
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("rows.csv");
        std::fs::write(&file, format!("{head}\n{rows}\n")).unwrap();
        ops::import(&self.state, kind, None, &file).await
    }

    async fn change(&self, kind: &str, id: &str, record: Value) -> Result<usize, String> {
        self.decide(kind, id, false, record).await
    }

    async fn decide(
        &self,
        kind: &str,
        id: &str,
        decided: bool,
        record: Value,
    ) -> Result<usize, String> {
        let record = match record {
            Value::Null => String::new(),
            record => record.to_string().replace('"', "\"\""),
        };
        let row = format!("{kind},{id},{decided},\"{record}\"");
        self.import("changes", &row).await
    }

    fn text(&self, sql: &str) -> String {
        self.db.query(sql, |row| row.get(0)).remove(0)
    }

    fn today(&self) -> String {
        self.text("SELECT ((now() AT TIME ZONE 'Asia/Yangon')::DATE)::TEXT")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_went_on_at_the_other_side_goes_on_here_as_it_is_there() {
    let shops = Shops::followed().await;
    let (owner, clerk) = (&shops.owner, &shops.clerk);
    let person = json!({ "name": "Mya", "shop_id": 2, "joined": "2026-01-01" });
    let person = shops.ok(owner, "p", "/people", person).await["id"].clone();
    shops.ok(clerk, "a", "/arrivals", arrival()).await;
    shops.ok(clerk, "b", "/arrivals", arrival()).await;
    let owed = json!({ "customer_id": 1, "note": "1 box" });
    shops.ok(clerk, "o", "/owed-goods", owed).await;
    let scan = json!({ "action": "come", "person_id": person });
    let came = shops.ok(clerk, "s", "/attendance/scan", scan).await["at"].clone();
    let waiting = shops.outbox().await;
    let named = |kind: &str| {
        let found = waiting.iter().find(|one| one["kind"] == kind).unwrap();
        found["record"]["id"].as_str().unwrap().to_owned()
    };
    let (person, day) = (named("person"), named("attendance"));
    let today = shops.today();
    let cancelled = json!({ "date": today, "supplier": "Printer", "note": "3 boxes",
                            "cancelled": true });
    let why = shops.change("arrival", "lab-key-a", cancelled.clone());
    assert!(why.await.unwrap_err().contains("writes it down itself"));
    shops.say("there", 2).await;
    let why = shops.change("arrival", "lab-key-a", cancelled.clone());
    assert!(why.await.unwrap_err().contains("not told of it yet"));
    shops.take(&waiting).await;
    let why = shops.change("arrival", "lab-key-x", cancelled.clone());
    assert!(why.await.unwrap_err().contains("not here"));

    // The day of the new time, which can be the day before.
    shops.db.run(&format!(
        "SET embryo.carrying = 'on'; UPDATE attendance_events SET at = at - 7200;
         UPDATE attendance SET came_at = came_at - 7200,
             business_date = (TO_TIMESTAMP({came} - 7000) AT TIME ZONE 'Asia/Yangon')::DATE"
    ));
    let at = |ago: i64| {
        shops.text(&format!("SELECT TO_CHAR(TO_TIMESTAMP({came} - {ago}) AT TIME ZONE 'Asia/Yangon', 'YYYY-MM-DD HH24:MI:SS')"))
    };
    let worked = shops.text("SELECT business_date::TEXT FROM attendance");
    let changes = [
        ("arrival", "lab-key-a", cancelled),
        (
            "arrival",
            "lab-key-b",
            json!({ "date": today, "supplier": "Binder", "note": "4 boxes", "cancelled": false,
                    "brought_by": person }),
        ),
        (
            "owed",
            "lab-key-o",
            json!({ "note": "2 boxes", "receipt_back": true, "delivered": at(60),
                    "cancelled": false }),
        ),
        (
            "attendance",
            &*day,
            json!({ "now": "other-name", "date": worked, "shop": "A", "came": at(7000),
                    "left": at(60) }),
        ),
        (
            "person",
            &*person,
            json!({ "name": "Mya Mya", "shop": "A", "joined": "2026-02-01", "active": false,
                    "monthly_pay": "300000" }),
        ),
    ];
    let after = |sql: &str| shops.text(sql);
    let rows = "SELECT CONCAT_WS(' | ',
        (SELECT STRING_AGG(CONCAT_WS(',', supplier_name, note, brought_by, cancelled_reason), ' ' ORDER BY id) FROM arrivals),
        (SELECT CONCAT_WS(',', note, receipt_back, delivered_at IS NOT NULL, delivered_by, cancelled_reason) FROM owed_goods),
        (SELECT CONCAT_WS(',', shop_id, left_at - came_at) FROM attendance),
        (SELECT STRING_AGG(kind, ',' ORDER BY id) FROM attendance_events),
        (SELECT CONCAT_WS(',', name, shop_id, joined, active, monthly_pay_cents) FROM people),
        (SELECT outside_id FROM carried WHERE kind = 'attendance'))";
    for round in 1..=2 {
        for (kind, id, record) in &changes {
            let done = shops.change(kind, id, record.clone()).await;
            assert_eq!(done, Ok(1), "{kind} {round}");
        }
        assert_eq!(
            after(rows),
            "Printer,3 boxes,changed in the program before Binder,4 boxes,1 | 2 boxes,t,t,1 | \
             1,6940 | came,corrected_came,left | Mya Mya,1,2026-02-01,f,30000000 | other-name",
            "{round}"
        );
    }
    // Nothing of it goes back, and what is open again there is open again here.
    assert_eq!(shops.outbox().await, Vec::<Value>::new());
    let open = json!({ "note": "2 boxes", "receipt_back": false, "cancelled": false,
                       "customer": { "name": "aye", "phone": "09 1111 1111" } });
    assert_eq!(shops.change("owed", "lab-key-o", open).await, Ok(1));
    let away = json!({ "date": worked, "shop": "A" });
    assert_eq!(shops.change("attendance", "other-name", away).await, Ok(1));
    let open = json!({ "date": today, "note": null, "supplier": null, "cancelled": false });
    assert_eq!(shops.change("arrival", "lab-key-a", open).await, Ok(1));
    assert_eq!(
        after(rows),
        "(no name), Binder,4 boxes,1 | 2 boxes,f,f | 1 | came,corrected_came,left,absent | \
         Mya Mya,1,2026-02-01,f,30000000 | other-name"
    );
    // A file comes in whole or not at all.
    let wrong = "arrival,lab-key-a,false,\narrival,lab-key-b,false,{}";
    assert!(shops.import("changes", wrong).await.is_err());
    let twice = "arrival,lab-key-a,false,\narrival,lab-key-a,false,";
    let why = shops.import("changes", twice).await.unwrap_err();
    assert!(why.contains("twice"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn money_that_changed_at_the_other_side_counts_once() {
    let shops = Shops::followed().await;
    let (owner, clerk) = (&shops.owner, &shops.clerk);
    let method = json!({ "name": "Pay" });
    shops.ok(owner, "", "/payment-methods", method).await;
    let method: i64 = shops.count("SELECT id FROM payment_methods WHERE name = 'Pay'");
    for (key, cents) in [("e", 500), ("f", 700)] {
        shops.ok(clerk, key, "/expenses", spend(cents)).await;
    }
    let mut late = spend(900);
    let hour_ago = shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT - 3600");
    late["late"] = json!({ "at": hour_ago, "clock_sure": false, "shop_id": 2 });
    let late = shops.ok(&shops.phone, "l", "/expenses", late).await;
    let paid = json!({ "method_id": method, "amount_cents": 700, "reference": "ref 1",
        "paid_at": shops.count("SELECT EXTRACT(EPOCH FROM now())::BIGINT") });
    shops.ok(clerk, "pay", "/noted-payments", paid).await;
    shops.take(&shops.outbox().await).await;
    shops.say("there", 2).await;

    // As an old record it would be there twice.
    let today = shops.today();
    let old = |kind: &str, id: &str| format!("{kind},lab-key-{id},B,{today},,6,Tea,,,,false");
    for (kind, id) in [("expense", "e"), ("payment", "pay")] {
        let why = shops.import("old-records", &old(kind, id)).await;
        assert!(why.unwrap_err().contains("still open or counted here"));
    }
    for round in 1..=2 {
        for (kind, id) in [("expense", "e"), ("payment", "pay")] {
            let id_there = format!("lab-key-{id}");
            assert_eq!(shops.change(kind, &id_there, json!({})).await, Ok(1));
            assert_eq!(shops.import("old-records", &old(kind, id)).await, Ok(1));
        }
        let counted = "SELECT CONCAT_WS(' ',
            (SELECT SUM(amount_cents) FROM expenses WHERE NOT voided),
            (SELECT COUNT(*) FROM voids),
            (SELECT COUNT(*) FROM noted_payments WHERE NOT voided),
            (SELECT COUNT(*) FROM old_records))";
        assert_eq!(shops.text(counted), "700 1 0 2", "{round}");
    }
    assert_eq!(late["waiting"], true);
    assert_eq!(shops.change("expense", "lab-key-l", json!({})).await, Ok(1));
    let waiting = "SELECT COUNT(*) FROM late_entries WHERE answered_at IS NULL";
    assert_eq!(shops.count(waiting), 0);
    // The money of the day was counted with it.
    shops.db.run(&format!(
        "INSERT INTO cash_counts (shop_id, business_date, counted_cents, expected_cents,
             opening_cents, allowed_cents, user_id, created_at)
         VALUES (2, '{today}', 0, 0, 0, 0, 1, 1)"
    ));
    let why = shops.change("expense", "lab-key-f", json!({})).await;
    assert!(why.unwrap_err().contains("counted here"));
    let done = shops.decide("expense", "lab-key-f", true, json!({})).await;
    assert_eq!(done, Ok(1));
    assert_eq!(shops.outbox().await, Vec::<Value>::new());
}

/// The shops can come here one after another, and people work in all of them.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_moves_into_a_shop_that_writes_it_down_here() {
    let shops = Shops::followed().await;
    let (owner, clerk) = (&shops.owner, &shops.clerk);
    let person = json!({ "name": "Mya", "shop_id": 2, "joined": "2026-01-01" });
    let person = shops.ok(owner, "p", "/people", person).await["id"].clone();
    let scan = json!({ "action": "come", "person_id": person });
    shops.ok(clerk, "s", "/attendance/scan", scan).await;
    let waiting = shops.outbox().await;
    let named = |kind: &str| {
        let found = waiting.iter().find(|one| one["kind"] == kind).unwrap();
        found["record"]["id"].as_str().unwrap().to_owned()
    };
    shops.take(&waiting).await;
    let sides = async |of_a: &str, turn: i64| {
        let one = |shop: i64, side: &str, turn: i64| json!({ "shop_id": shop, "kind": "attendance", "side": side, "turn": turn });
        let both = json!([one(1, of_a, turn), one(2, "there", 2)]);
        let answer = shops.put_sides(both).await;
        assert_eq!(answer.status, 200, "{answer:?}");
    };
    let changes = [
        (
            "person",
            named("person"),
            json!({ "name": "Mya", "shop": "A", "joined": "2026-01-01", "active": true }),
        ),
        (
            "attendance",
            named("attendance"),
            json!({ "date": shops.today(), "shop": "A" }),
        ),
    ];
    let places =
        "SELECT CONCAT_WS(' ', (SELECT shop_id FROM people), (SELECT shop_id FROM attendance))";
    sides("here", 1).await;
    for (kind, id, record) in &changes {
        let why = shops.change(kind, id, record.clone()).await;
        assert!(
            why.is_err_and(|why| why.contains("writes it down itself")),
            "{kind}"
        );
    }
    assert_eq!(shops.text(places), "2 2");
    sides("there", 2).await;
    for (kind, id, record) in &changes {
        assert_eq!(
            shops.change(kind, id, record.clone()).await,
            Ok(1),
            "{kind}"
        );
    }
    assert_eq!(shops.text(places), "1 1");
}

/// Photos are looked for by day.
#[tokio::test(flavor = "multi_thread")]
async fn photos_go_to_the_new_day_with_what_they_show() {
    let shops = Shops::followed().await;
    let clerk = &shops.clerk;
    let person = json!({ "name": "Mya", "shop_id": 2, "joined": "2026-01-01" });
    let person = shops.ok(&shops.owner, "p", "/people", person).await["id"].clone();
    let came = shops.ok(
        clerk,
        "s",
        "/attendance/scan",
        json!({ "action": "come", "person_id": person }),
    );
    let came = came.await["event_id"].clone();
    let goods = shops.ok(clerk, "a", "/arrivals", arrival()).await["id"].clone();
    shops
        .photo(clerk, &format!("?for=attendance&of={came}"))
        .await;
    shops
        .photo(clerk, &format!("?for=arrival&of={goods}"))
        .await;
    let waiting = shops.outbox().await;
    let day = waiting
        .iter()
        .find(|one| one["kind"] == "attendance")
        .unwrap();
    let day = day["record"]["id"].as_str().unwrap().to_owned();
    shops.take(&waiting).await;
    shops.say("there", 2).await;
    let before = "2026-01-05";
    let now = json!({ "date": before, "supplier": "Printer", "cancelled": false });
    assert_eq!(shops.change("arrival", "lab-key-a", now).await, Ok(1));
    let now = json!({ "date": before, "shop": "B", "came": format!("{before} 08:00") });
    assert_eq!(shops.change("attendance", &day, now).await, Ok(1));
    let days =
        "SELECT STRING_AGG(kind || ' ' || business_date, ', ' ORDER BY kind) FROM photo_links";
    assert_eq!(
        shops.text(days),
        format!("arrival {before}, attendance {before}")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_photo_of_a_person_stays_when_the_same_file_comes_again() {
    let shops = Shops::followed().await;
    let person = json!({ "name": "Mya", "shop_id": 2, "joined": "2026-01-01" });
    shops.ok(&shops.owner, "p", "/people", person).await;
    let folder = tempfile::tempdir().unwrap();
    let id = shops.outbox().await[0]["record"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    shops.take(&shops.outbox().await).await;
    shops.say("there", 2).await;
    let photo = async |name: &str, shade: u8| {
        let picture = RgbImage::from_pixel(8, 8, Rgb([shade, 10, 10]));
        picture
            .save(folder.path().join(format!("{name}.jpg")))
            .unwrap();
        let list = folder.path().join(format!("{name}.csv"));
        std::fs::write(&list, format!("for,id,file\nperson,{id},{name}.jpg\n")).unwrap();
        ops::import(&shops.state, "photos", None, &list)
            .await
            .unwrap();
        let bytes = std::fs::read(folder.path().join(format!("{name}.jpg"))).unwrap();
        hex::encode(Sha256::digest(bytes))
    };
    let shown =
        "SELECT STRING_AGG(p.hash, ' ') FROM photo_links l JOIN photos p ON p.id = l.photo_id";
    let first = photo("first", 200).await;
    assert_eq!(shops.text(shown), first);
    let change = json!({ "name": "Mya", "shop": "B", "joined": "2026-01-01", "active": true,
                         "old_photos": [first] });
    assert_eq!(shops.change("person", &id, change.clone()).await, Ok(1));
    let second = photo("second", 90).await;
    assert_ne!(first, second);
    assert_eq!(shops.text(shown), second);
    assert_eq!(shops.change("person", &id, change).await, Ok(1));
    assert_eq!(shops.text(shown), second);
}

/// Both programs changed it, and the other one did not take what this one has.
#[tokio::test(flavor = "multi_thread")]
async fn what_both_changed_waits_for_a_person() {
    let shops = Shops::followed().await;
    shops.ok(&shops.clerk, "a", "/arrivals", arrival()).await;
    let mut told = shops.outbox().await[0].clone();
    told["refused"] = json!("changed_there");
    let told = json!({ "told": [{ "kind": told["kind"], "here": told["here"], "seq": told["seq"],
                                  "refused": told["refused"] }] });
    shops.ok(COURIER, "", "/outbox/told", told).await;
    shops.say("there", 2).await;
    let now = json!({ "date": shops.today(), "supplier": "Printer", "cancelled": true });
    let why = shops.change("arrival", "lab-key-a", now.clone()).await;
    assert!(why.unwrap_err().contains("changed_there"));
    let done = shops.decide("arrival", "lab-key-a", true, now).await;
    assert_eq!(done, Ok(1));
    // Whoever tries it all again sends nothing old over the newer.
    shops.ok(&shops.owner, "", "/outbox/again", json!({})).await;
    assert_eq!(shops.outbox().await, Vec::<Value>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn this_server_says_for_which_change_everything_was_brought() {
    let shops = Shops::followed().await;
    let brought = async || {
        let asked = shops.ask(COURIER, "", "GET", "/outbox", Value::Null).await;
        let sides = asked.body["sides"].as_array().unwrap().clone();
        let found = sides.iter().find(|one| one["kind"] == "arrivals").unwrap();
        found["brought"].clone()
    };
    // Not while the work is here, not for a change that nobody told this server of.
    for turn in [1, 2] {
        let row = format!("B,arrivals,{turn}");
        let why = shops.import("brought", &row).await.unwrap_err();
        assert!(why.contains("does not know"), "{why}");
    }
    shops.say("there", 2).await;
    assert!(shops.import("brought", "B,arrivals,2").await.is_err());
    shops.say("closing", 3).await;
    assert_eq!(brought().await, Value::Null);
    assert_eq!(shops.import("brought", "B,arrivals,3").await, Ok(1));
    assert_eq!(brought().await, 3);
    let one = json!([{ "shop_id": 2, "kind": "arrivals", "side": "here", "turn": 3 }]);
    let said = shops.put_sides(one).await;
    let said = said.body.as_array().unwrap().clone();
    assert_eq!(
        said.iter().find(|one| one["kind"] == "arrivals").unwrap()["brought"],
        3
    );
    // The same file again does no harm. The next time, it counts for nothing.
    assert_eq!(shops.import("brought", "B,arrivals,3").await, Ok(1));
    shops.say("closing", 5).await;
    assert_ne!(brought().await, 5);
    assert!(shops.import("brought", "B,arrivals,3").await.is_err());
}
