//! The everyday work of the shops beside their vouchers.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::Database;
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_KEY: AtomicU64 = AtomicU64::new(0);

/// Two shops, their owner, and a till in each.
struct Shops {
    app: Router,
    db: Database,
    owner: String,
    a: i64,
    b: i64,
    till_a: String,
    till_b: String,
}

impl Shops {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "owner-password")
            .await
            .unwrap();
        let mut t = Self {
            app: router(state),
            db,
            owner: String::new(),
            a: 0,
            b: 0,
            till_a: String::new(),
            till_b: String::new(),
        };
        t.owner = t.login("owner", "owner-password", None).await;
        t.a = t.shop("A").await;
        t.b = t.shop("B").await;
        t.till_a = t.staff("till-a", t.a, &[]).await;
        t.till_b = t.staff("till-b", t.b, &[]).await;
        t
    }

    async fn shop(&self, code: &str) -> i64 {
        let shop = json!({ "code": code, "name": format!("Shop {code}") });
        id(&self.post("/shops", &self.owner, shop).await)
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        token: &str,
        key: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("idempotency-key", key)
            .body(match method {
                "GET" => Body::empty(),
                _ => Body::from(body.to_string()),
            })
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn ok(&self, method: &str, path: &str, token: &str, body: Value) -> Value {
        let (status, value) = self.send(method, path, token, &new_key(), body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {value}");
        value
    }

    async fn get(&self, path: &str, token: &str) -> Value {
        self.ok("GET", path, token, Value::Null).await
    }

    async fn post(&self, path: &str, token: &str, body: Value) -> Value {
        self.ok("POST", path, token, body).await
    }

    async fn refused(&self, method: &str, path: &str, token: &str, body: Value, code: &str) {
        let (status, value) = self.send(method, path, token, &new_key(), body).await;
        assert!(
            status.is_client_error(),
            "{method} {path}: {status} {value}"
        );
        assert_eq!(value["error"], code, "{method} {path}: {value}");
    }

    async fn login(&self, username: &str, password: &str, shop: Option<i64>) -> String {
        let body = json!({ "username": username, "password": password, "shop_id": shop });
        self.post("/login", "", body).await["token"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// An account with the usual rights and these.
    async fn staff(&self, name: &str, shop: i64, rights: &[&str]) -> String {
        let mut body =
            json!({ "username": name, "password": "staff-password", "shop_ids": [shop] });
        for right in rights {
            body[right] = json!(true);
        }
        self.post("/staff", &self.owner, body).await;
        self.login(name, "staff-password", Some(shop)).await
    }

    /// Someone who works in `shop`, and what their badge says.
    async fn person(&self, name: &str, shop: i64) -> (i64, String) {
        let person = json!({ "name": name, "shop_id": shop, "joined": "2020-01-01" });
        let person = id(&self.post("/people", &self.owner, person).await);
        let badge = format!("/people/{person}/badge");
        let badge = self.post(&badge, &self.owner, Value::Null).await;
        (person, badge["badge"].as_str().unwrap().to_owned())
    }

    /// Makes the whole day working time, so that nobody leaves without asking.
    async fn always_working(&self, shop: i64) {
        let hours = json!({ "start": "00:00", "end": "23:59" });
        let path = format!("/shops/{shop}/hours");
        self.ok("PUT", &path, &self.owner, hours).await;
    }
}

fn new_key() -> String {
    format!("work-key-{}", NEXT_KEY.fetch_add(1, Ordering::Relaxed))
}

fn id(value: &Value) -> i64 {
    value["id"].as_i64().unwrap()
}

fn come(badge: &str) -> Value {
    json!({ "action": "come", "badge": badge })
}

fn leave(badge: &str) -> Value {
    json!({ "action": "leave", "badge": badge })
}

const SCAN: &str = "/attendance/scan";

#[tokio::test]
async fn people_come_and_leave_in_whichever_shop_they_work_today() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    t.refused("POST", SCAN, &t.till_b, leave(&badge), "not_here")
        .await;
    let came = t.post(SCAN, &t.till_b, come(&badge)).await;
    assert_eq!(came["status"], "came");
    assert_eq!(came["person"], json!({ "id": may, "name": "May" }));
    let again = t.post(SCAN, &t.till_a, come(&badge)).await;
    assert_eq!(again["status"], "already_here");

    // The day belongs to the shop where they came in.
    let day = t
        .get(&format!("/attendance?shop_id={}", t.b), &t.owner)
        .await;
    assert_eq!(day["people"][0]["status"], "here");
    assert_eq!(day["people"][0]["usual_shop_id"], t.a);
    let usual = t
        .get(&format!("/attendance?shop_id={}", t.a), &t.owner)
        .await;
    assert_eq!(usual["people"], json!([]));

    // Shop B has no working hours, so nobody has to agree.
    let left = t.post(SCAN, &t.till_b, leave(&badge)).await;
    assert_eq!(left["status"], "left");
    for again in [come(&badge), leave(&badge)] {
        t.refused("POST", SCAN, &t.till_b, again, "already_left")
            .await;
    }
}

#[tokio::test]
async fn leaving_during_working_hours_waits_for_a_manager() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    t.always_working(t.a).await;
    let manager_a = t.staff("manager-a", t.a, &["can_manage_people"]).await;
    let manager_b = t.staff("manager-b", t.b, &["can_manage_people"]).await;
    t.post(SCAN, &t.till_a, come(&badge)).await;
    for _ in 0..2 {
        let asked = t.post(SCAN, &t.till_a, leave(&badge)).await;
        assert_eq!(asked["status"], "asked");
    }
    assert_eq!(t.get("/attendance/waiting", &manager_b).await, json!([]));
    let waiting = t.get("/attendance/waiting", &manager_a).await;
    assert_eq!(waiting.as_array().unwrap().len(), 1);
    assert_eq!(waiting[0]["name"], "May");
    let answer = format!("/attendance/{}/answer", waiting[0]["id"]);
    let no = json!({ "allow": false, "note": "Still busy" });
    t.refused("POST", &answer, &t.till_a, no.clone(), "forbidden")
        .await;
    t.refused("POST", &answer, &manager_b, no.clone(), "forbidden")
        .await;
    t.post(&answer, &manager_a, no).await;
    let yes = json!({ "allow": true });
    t.refused("POST", &answer, &manager_a, yes.clone(), "already_answered")
        .await;

    // They ask again, and have left at the time they asked, not when it was answered.
    t.post(SCAN, &t.till_a, leave(&badge)).await;
    t.db.run("UPDATE attendance SET came_at = came_at - 900, asked_at = asked_at - 600");
    let asked = t.get("/attendance/waiting", &manager_a).await[0]["asked_at"].clone();
    let left = t.post(&answer, &manager_a, yes).await;
    assert_eq!(left["left_at"], asked);
    let days = t
        .get(&format!("/people/{may}/attendance"), &manager_a)
        .await;
    assert_eq!(days[0]["left_at"], asked);
    let events = days[0]["events"].as_array().unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["came", "asked", "refused", "asked", "allowed"]);
    assert_eq!(events[2]["note"], "Still busy");
}

#[tokio::test]
async fn two_scans_at_once_make_one_record() {
    let t = Shops::open().await;
    let (_, badge) = t.person("May", t.a).await;
    let (first, second) = tokio::join!(
        t.post(SCAN, &t.till_a, come(&badge)),
        t.post(SCAN, &t.till_b, come(&badge))
    );
    let mut answers = [first["status"].clone(), second["status"].clone()];
    answers.sort_by_key(|status| status.to_string());
    assert_eq!(answers, ["already_here", "came"]);
    let count = |sql: &str| t.db.query(sql, |row| row.get::<_, i64>(0))[0];
    assert_eq!(count("SELECT COUNT(*) FROM attendance"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM attendance_events"), 1);

    // A scan sent again after a lost answer changes nothing either.
    let key = new_key();
    for _ in 0..2 {
        let (_, left) = t.send("POST", SCAN, &t.till_a, &key, leave(&badge)).await;
        assert_eq!(left["status"], "left");
    }
    assert_eq!(count("SELECT COUNT(*) FROM attendance_events"), 2);
}

#[tokio::test]
async fn an_old_badge_and_someone_who_left_the_shops_are_refused() {
    let t = Shops::open().await;
    let (may, old) = t.person("May", t.a).await;
    let badge = format!("/people/{may}/badge");
    let new = t.post(&badge, &t.owner, Value::Null).await["badge"].clone();
    let new = new.as_str().unwrap();
    t.refused("POST", SCAN, &t.till_a, come(&old), "unknown_badge")
        .await;
    // Only a manager can write someone in without a badge.
    let by_hand = json!({ "action": "come", "person_id": may });
    t.refused("POST", SCAN, &t.till_a, by_hand.clone(), "forbidden")
        .await;
    let manager = t.staff("manager", t.a, &["can_manage_people"]).await;
    t.post(SCAN, &manager, by_hand).await;
    assert_eq!(
        t.post(SCAN, &t.till_a, come(new)).await["status"],
        "already_here"
    );
    let gone = json!({ "name": "May", "shop_id": t.a, "joined": "2020-01-01",
                       "monthly_pay_cents": null, "active": false });
    t.ok("PUT", &format!("/people/{may}"), &t.owner, gone).await;
    t.refused("POST", SCAN, &t.till_a, leave(new), "unknown_badge")
        .await;
    // Nothing that is stored lets anyone make a badge.
    let kept = t.db.query("SELECT badge_hash FROM people", |row| {
        row.get::<_, String>(0)
    });
    assert_ne!(kept[0], new);
}

#[tokio::test]
async fn absences_and_corrections_add_up_for_pay() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    let manager = t.staff("manager", t.a, &["can_manage_people"]).await;
    let other = t.staff("other", t.b, &["can_manage_people"]).await;
    let absent = |dates: Value| json!({ "absences": [{ "person_id": may, "dates": dates }] });
    let path = "/attendance/absences";
    let days = json!(["2026-01-05", "2026-01-06"]);
    t.refused("POST", path, &other, absent(days.clone()), "forbidden")
        .await;
    for wrong in ["2019-12-31", "2999-01-01"] {
        t.refused(
            "POST",
            path,
            &manager,
            absent(json!([wrong])),
            "invalid_date",
        )
        .await;
    }
    assert_eq!(
        t.post(path, &manager, absent(days.clone())).await["added"],
        2
    );
    assert_eq!(t.post(path, &manager, absent(days)).await["added"], 0);

    // 2026-01-06 from 08:00 to 17:30 after all.
    let from = 1_767_663_000;
    let fixed = |came: Value, left: Value| {
        json!({ "person_id": may, "date": "2026-01-06", "shop_id": t.a, "came_at": came,
                "left_at": left, "reason": "Forgot the badge" })
    };
    for (came, left) in [
        (json!(from - 86_400), Value::Null),
        (json!(from), json!(from - 1)),
        (Value::Null, json!(from)),
    ] {
        let wrong = fixed(came, left);
        t.refused("PUT", "/attendance", &manager, wrong, "invalid_time")
            .await;
    }
    let right = fixed(json!(from), json!(from + 34_200));
    t.refused("PUT", "/attendance", &other, right.clone(), "forbidden")
        .await;
    t.ok("PUT", "/attendance", &manager, right).await;
    let month = "/attendance/summary?from=2026-01-01&to=2026-01-31";
    let month = t.get(month, &manager).await;
    let row = &month["people"][0];
    assert_eq!(row["present"], 1);
    assert_eq!(row["absent"], 1);
    assert_eq!(row["never_left"], 0);
    assert_eq!(row["minutes"], 570);

    // Whoever was written down as absent and comes after all is here.
    let today = t.get("/attendance", &manager).await["date"].clone();
    t.post(path, &manager, absent(json!([today]))).await;
    let status = async || t.get("/attendance", &manager).await["people"][0]["status"].clone();
    assert_eq!(status().await, "absent");
    t.refused("POST", SCAN, &t.till_a, leave(&badge), "not_here")
        .await;
    t.post(SCAN, &t.till_a, come(&badge)).await;
    assert_eq!(status().await, "here");
}

#[tokio::test]
async fn only_the_owner_sees_pay() {
    let t = Shops::open().await;
    let person = json!({ "name": "May", "shop_id": t.a, "monthly_pay_cents": 30_000_000 });
    t.refused("POST", "/people", &t.till_a, person.clone(), "forbidden")
        .await;
    t.post("/people", &t.owner, person).await;
    let manager = t.staff("manager", t.a, &["can_manage_people"]).await;
    let seen = t.get("/people", &t.owner).await;
    assert_eq!(seen[0]["monthly_pay_cents"], 30_000_000);
    let seen = t.get("/people", &manager).await;
    assert_eq!(seen[0]["name"], "May");
    assert!(seen[0].get("monthly_pay_cents").is_none());
    for path in ["/people", "/attendance", "/attendance/summary"] {
        t.refused("GET", path, &t.till_a, Value::Null, "forbidden")
            .await;
    }
}

#[tokio::test]
async fn the_small_box_is_filled_from_the_drawer_and_pays_small_expenses() {
    let t = Shops::open().await;
    let keeper = t.staff("keeper", t.a, &["can_move_cash"]).await;
    let fill = |amount: i64| json!({ "direction": "out", "amount_cents": amount, "box": true });
    t.refused("POST", "/cash-moves", &keeper, fill(1), "no_box")
        .await;
    t.refused("GET", "/box", &keeper, Value::Null, "no_box")
        .await;
    let method = json!({ "name": "Small box", "box": true });
    let method = id(&t.post("/payment-methods", &t.owner, method).await);
    let second = json!({ "name": "Another box", "box": true });
    let (status, _) = t
        .send("POST", "/payment-methods", &t.owner, &new_key(), second)
        .await;
    assert!(status.is_client_error());

    let tea =
        |amount: i64| json!({ "category": "Tea", "amount_cents": amount, "method_id": method });
    t.post("/cash-moves", &keeper, fill(500_000)).await;
    let first = id(&t.post("/expenses", &t.till_a, tea(120_000)).await);
    t.post("/expenses", &t.till_a, tea(30_000)).await;
    let in_box = async || {
        let held = t.get("/box", &t.till_a).await;
        ["balance_cents", "put_in_cents", "spent_cents"].map(|name| held[name].as_i64().unwrap())
    };
    assert_eq!(in_box().await, [350_000, 500_000, 150_000]);

    // The drawer gave the money away when the box was filled, not when it was spent, and the
    // expenses count as expenses once.
    let day = format!("/cash-day?shop_id={}", t.a);
    let drawer = async || t.get(&day, &t.owner).await["expected_cents"].clone();
    assert_eq!(drawer().await, -500_000);
    let today = format!("/reports/today?shop_id={}", t.a);
    let today = t.get(&today, &t.owner).await;
    assert_eq!(today["expenses_cents"], 150_000);

    // Some goes back, and an expense is undone.
    let back = json!({ "direction": "in", "amount_cents": 50_000, "box": true });
    let back = id(&t.post("/cash-moves", &keeper, back).await);
    assert_eq!(in_box().await, [300_000, 450_000, 150_000]);
    assert_eq!(drawer().await, -450_000);
    let reason = json!({ "reason": "Wrong" });
    t.post(&format!("/expenses/{first}/void"), &t.owner, reason.clone())
        .await;
    t.post(&format!("/cash-moves/{back}/void"), &t.owner, reason)
        .await;
    assert_eq!(in_box().await, [470_000, 500_000, 30_000]);
    assert_eq!(drawer().await, -500_000);

    // Shop B has a box of its own, and customers cannot pay into any.
    assert_eq!(t.get("/box", &t.till_b).await["balance_cents"], 0);
    let to_shop = json!({ "direction": "out", "amount_cents": 1, "box": true,
                          "other_shop_id": t.b });
    t.refused("POST", "/cash-moves", &keeper, to_shop, "invalid_request")
        .await;
    let by_method = &t.get(&day, &t.owner).await["methods"][1];
    assert_eq!(by_method["total_cents"], 470_000);
}

impl Shops {
    async fn party(&self, kind: &str, name: &str) -> i64 {
        let party = json!({ "name": name, "phone": "0911111111" });
        id(&self
            .post(&format!("/parties/{kind}"), &self.owner, party)
            .await)
    }

    async fn product(&self, code: &str) -> i64 {
        let product = json!({ "code": code, "name": format!("Product {code}"),
                              "sale_unit": "pcs", "prices": { "1": 10_000 } });
        id(&self.post("/products", &self.owner, product).await)
    }

    async fn statuses(&self, path: &str, token: &str) -> Vec<String> {
        let rows = self.get(path, token).await;
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| row["status"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[tokio::test]
async fn an_arrival_stays_open_until_its_purchase_is_entered() {
    let t = Shops::open().await;
    let supplier = t.party("suppliers", "Supplier").await;
    let pen = t.product("PEN").await;
    let (_, badge) = t.person("May", t.b).await;
    for wrong in [
        json!({}),
        json!({ "supplier_id": supplier, "supplier_name": "Someone" }),
    ] {
        t.refused("POST", "/arrivals", &t.till_a, wrong, "one_source")
            .await;
    }
    let boxes = json!({ "supplier_id": supplier, "badge": badge, "note": "Three boxes" });
    let arrival = id(&t.post("/arrivals", &t.till_a, boxes).await);
    let new_name = json!({ "supplier_name": "Someone new" });
    let mistake = id(&t.post("/arrivals", &t.till_a, new_name).await);
    let open = "/arrivals?open=true";
    let rows = t.get(open, &t.till_a).await;
    assert_eq!(rows[1]["brought_by"], "May");
    assert_eq!(rows[1]["supplier"], "Supplier");
    assert_eq!(t.get(open, &t.till_b).await, json!([]));

    let reason = json!({ "reason": "Entered twice" });
    let cancel = format!("/arrivals/{mistake}/cancel");
    t.refused("POST", &cancel, &t.till_b, reason.clone(), "not_found")
        .await;
    t.post(&cancel, &t.till_a, reason.clone()).await;
    t.refused("POST", &cancel, &t.till_a, reason.clone(), "not_open")
        .await;

    // Old ones are never lost from sight, although this shop shows only today's vouchers.
    t.db.run("UPDATE arrivals SET business_date = business_date - 40");
    assert_eq!(t.statuses("/arrivals", &t.till_a).await.len(), 0);
    assert_eq!(t.statuses(open, &t.till_a).await, ["open"]);
    let bought = |price: i64, replaces: Value| {
        json!({ "supplier_id": supplier, "replaces_id": replaces, "reason": "Wrong price",
                "lines": [{ "product_id": pen, "qty": 1, "unit_price_cents": price }] })
    };
    let first = id(&t
        .post("/purchases", &t.till_a, bought(500, Value::Null))
        .await);
    let elsewhere = id(&t
        .post("/purchases", &t.till_b, bought(500, Value::Null))
        .await);
    let link = format!("/arrivals/{arrival}/purchase");
    let as_purchase = |purchase: i64| json!({ "purchase_id": purchase });
    t.refused(
        "PUT",
        &link,
        &t.till_a,
        as_purchase(elsewhere),
        "unknown_reference",
    )
    .await;
    t.ok("PUT", &link, &t.till_a, as_purchase(first)).await;
    assert!(t.statuses(open, &t.till_a).await.is_empty());

    // A correction keeps the link. Undoing the purchase opens the arrival again.
    let second = id(&t
        .post("/purchases", &t.till_a, bought(600, json!(first)))
        .await);
    assert!(t.statuses(open, &t.till_a).await.is_empty());
    t.post(&format!("/purchases/{second}/void"), &t.owner, reason)
        .await;
    assert_eq!(t.statuses(open, &t.till_a).await, ["open"]);
    // Nothing here moved stock beside the purchases.
    let stock = t.get(&format!("/products/{pen}/stock"), &t.owner).await;
    assert_eq!(stock[0]["qty"], 0);
}

#[tokio::test]
async fn goods_from_another_shop_are_open_until_they_are_counted() {
    let t = Shops::open().await;
    let pen = t.product("PEN").await;
    let stock = json!({ "shop_id": t.a, "product_id": pen, "reason": "opening",
                        "qty_change": 5, "unit_cost_cents": 100 });
    t.post("/stock-adjustments", &t.owner, stock).await;
    let lines = json!([{ "product_id": pen, "qty": 3 }]);
    let sent = json!({ "to_shop_id": t.b, "lines": lines });
    let sent = id(&t.post("/transfers", &t.till_a, sent).await);
    let arrival = json!({ "transfer_id": sent });
    t.refused(
        "POST",
        "/arrivals",
        &t.till_a,
        arrival.clone(),
        "unknown_reference",
    )
    .await;
    let arrival = id(&t.post("/arrivals", &t.till_b, arrival).await);
    assert_eq!(t.statuses("/arrivals", &t.till_b).await, ["open"]);
    let link = format!("/arrivals/{arrival}/purchase");
    let nothing = json!({ "purchase_id": null });
    t.refused("PUT", &link, &t.till_b, nothing, "not_open")
        .await;
    let count = format!("/transfers/{sent}/count");
    t.post(&count, &t.till_b, json!({ "lines": lines })).await;
    assert_eq!(t.statuses("/arrivals", &t.till_b).await, ["done"]);
}

#[tokio::test]
async fn goods_owed_to_a_customer_are_listed_until_they_are_delivered() {
    let t = Shops::open().await;
    let customer = t.party("customers", "Customer").await;
    let owed = |note: &str| json!({ "customer_id": customer, "note": note });
    t.refused(
        "POST",
        "/owed-goods",
        &t.till_a,
        owed("  "),
        "note_required",
    )
    .await;
    let first = id(&t.post("/owed-goods", &t.till_a, owed("Two chairs")).await);
    let second = id(&t.post("/owed-goods", &t.till_a, owed("A table")).await);
    let unknown = json!({ "customer_id": customer, "note": "x", "sale_id": 999 });
    t.refused(
        "POST",
        "/owed-goods",
        &t.till_a,
        unknown,
        "unknown_reference",
    )
    .await;
    let open = "/owed-goods?open=true";
    assert_eq!(t.statuses(open, &t.till_a).await.len(), 2);
    assert!(t.statuses(open, &t.till_b).await.is_empty());

    let deliver = format!("/owed-goods/{first}/deliver");
    let proof = json!({ "photo": "photos/1.jpg" });
    t.refused("POST", &deliver, &t.till_b, proof.clone(), "not_found")
        .await;
    t.post(&deliver, &t.till_a, proof.clone()).await;
    t.refused("POST", &deliver, &t.till_a, proof, "not_open")
        .await;
    // The signed receipt often comes back later, but what was delivered stays as it was.
    let path = format!("/owed-goods/{first}");
    let change = |note: &str| json!({ "note": note, "photo": null, "receipt_back": true });
    t.refused("PUT", &path, &t.till_a, change("Four chairs"), "not_open")
        .await;
    t.ok("PUT", &path, &t.till_a, change("Two chairs")).await;
    let reason = json!({ "reason": "Customer took it along" });
    let cancel = |id: i64| format!("/owed-goods/{id}/cancel");
    t.refused(
        "POST",
        &cancel(first),
        &t.till_a,
        reason.clone(),
        "not_open",
    )
    .await;
    t.post(&cancel(second), &t.till_a, reason).await;
    let rows = t.get("/owed-goods", &t.till_a).await;
    assert_eq!(rows[0]["status"], "cancelled");
    assert_eq!(rows[1]["status"], "done");
    assert_eq!(rows[1]["receipt_back"], true);
    assert_eq!(rows[1]["delivered_by"], "till-a");
}
