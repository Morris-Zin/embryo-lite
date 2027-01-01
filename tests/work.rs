//! The everyday work of the shops beside their vouchers.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{Database, seen};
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
    /// These cases exercise leaving after the ten-second delay.
    fn shift_underway(&self) {
        self.db.run("UPDATE attendance SET came_at = came_at - 11");
    }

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

    /// Adds what the person has in front of them.
    fn look(&self, method: &str, path: &str, token: &str, body: &mut Value) {
        seen::look(&self.db, method, path, body);
        if (method, path) == ("POST", "/stock-checks") {
            let shop = if token == self.till_a { self.a } else { self.b };
            seen::look_at_shelf(&self.db, shop, body);
        }
    }

    async fn ok(&self, method: &str, path: &str, token: &str, mut body: Value) -> Value {
        self.look(method, path, token, &mut body);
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

    async fn refused(&self, method: &str, path: &str, token: &str, mut body: Value, code: &str) {
        self.look(method, path, token, &mut body);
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
    t.shift_underway();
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
    t.shift_underway();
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

/// The only person in a day's list.
fn only(day: &Value) -> &Value {
    let people = day["people"].as_array().unwrap();
    assert_eq!(people.len(), 1, "{day}");
    &people[0]
}

fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    now.as_secs() as i64
}

#[tokio::test]
async fn a_badge_tells_whose_it_is_before_anything_is_written() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    let shown = json!({ "badge": badge });
    let look = "/attendance/look";
    let before = t.post(look, &t.till_b, shown.clone()).await;
    let person = json!({ "id": may, "name": "May", "photo": null });
    assert_eq!(before["person"], person);
    assert_eq!(
        (&before["status"], &before["shop"]),
        (&json!("none"), &Value::Null)
    );
    assert_eq!(before["has_to_ask"], false);
    let day = t.get("/attendance/today", &t.till_a).await;
    assert_eq!(only(&day)["status"], "none");

    let came = t.post(SCAN, &t.till_a, come(&badge)).await;
    assert!(came["event_id"].as_i64().is_some());
    let again = t.post(SCAN, &t.till_a, come(&badge)).await;
    assert_eq!(again["event_id"], Value::Null);
    t.always_working(t.b).await;
    t.shift_underway();
    let here = t.post(look, &t.till_b, shown.clone()).await;
    assert_eq!(
        (&here["status"], &here["shop"]),
        (&json!("here"), &json!("Shop A"))
    );
    assert_eq!(
        (&here["came_at"], &here["has_to_ask"]),
        (&json!(came["at"].as_i64().unwrap() - 11), &json!(true))
    );
    t.post(SCAN, &t.till_b, leave(&badge)).await;
    let asked = t.post(look, &t.till_a, shown.clone()).await;
    assert_eq!(
        (&asked["status"], &asked["has_to_ask"]),
        (&json!("asked"), &json!(false))
    );
    t.post(SCAN, &t.till_a, leave(&badge)).await;
    assert_eq!(t.post(look, &t.till_a, shown).await["status"], "left");

    let unknown = json!({ "badge": "made up" });
    t.refused("POST", look, &t.till_a, unknown, "unknown_badge")
        .await;
    // Naming somebody without a badge is for managers.
    let named = json!({ "person_id": may });
    t.refused("POST", look, &t.till_a, named.clone(), "forbidden")
        .await;
    let owner = t.login("owner", "owner-password", Some(t.a)).await;
    assert_eq!(t.post(look, &owner, named).await["person"], person);
}

#[tokio::test]
async fn everyone_at_the_door_sees_who_is_here_today() {
    let t = Shops::open().await;
    let (_, badge) = t.person("May", t.a).await;
    t.always_working(t.a).await;
    t.post(SCAN, &t.till_a, come(&badge)).await;
    let seen = t.get("/attendance/today", &t.till_a).await;
    assert_eq!(only(&seen)["status"], "here");
    assert_eq!(
        (&seen["start"], &seen["end"]),
        (&json!("00:00"), &json!("23:59"))
    );
    assert!(only(&seen).get("came_photo").is_none());
    let managed = t
        .get(&format!("/attendance?shop_id={}", t.a), &t.owner)
        .await;
    let mut public = only(&managed).clone();
    for field in ["came_photo", "left_photo"] {
        assert_eq!(
            public.as_object_mut().unwrap().remove(field),
            Some(Value::Null)
        );
    }
    assert_eq!(&public, only(&seen));
}

#[tokio::test]
async fn a_card_that_somebody_carries_can_be_their_badge() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    let (june, _) = t.person("June", t.b).await;
    let card = "00000000-0000-4000-8000-000000000001";
    let of = |person: i64| format!("/people/{person}/badge");
    let used = |card: &str| json!({ "card": card });
    // A scanner may add a space or a new line.
    t.ok("PUT", &of(may), &t.owner, used(&format!(" {card}\n")))
        .await;
    t.refused("POST", SCAN, &t.till_a, come(&badge), "unknown_badge")
        .await;
    assert_eq!(
        t.post(SCAN, &t.till_a, come(card)).await["person"]["id"],
        may
    );
    let spaced = format!("{card} ");
    let again = t.post(SCAN, &t.till_a, come(&spaced)).await;
    assert_eq!(again["status"], "already_here");
    t.ok("PUT", &of(may), &t.owner, used(card)).await;
    t.refused("PUT", &of(june), &t.owner, used(card), "card_in_use")
        .await;
    // Whoever stopped working here does not keep the card.
    let mut gone = json!({ "name": "May", "shop_id": t.a, "joined": "2020-01-01",
                           "monthly_pay_cents": null, "active": false });
    t.ok("PUT", &format!("/people/{may}"), &t.owner, gone.clone())
        .await;
    t.ok("PUT", &of(june), &t.owner, used(card)).await;
    assert_eq!(
        t.post(SCAN, &t.till_a, come(card)).await["person"]["id"],
        june
    );
    gone["active"] = json!(true);
    t.ok("PUT", &format!("/people/{may}"), &t.owner, gone).await;
    // Whoever knows a short number could come for somebody else.
    t.refused("PUT", &of(june), &t.owner, used("12345"), "invalid_card")
        .await;
    let manager_a = t.staff("manager-a", t.a, &["can_manage_people"]).await;
    let other = used("00000000-0000-4000-8000-000000000002");
    t.refused("PUT", &of(june), &manager_a, other, "not_found")
        .await;
}

#[tokio::test]
async fn a_month_shows_every_day_and_when_the_shop_was_open() {
    let t = Shops::open().await;
    let (may, _) = t.person("May", t.a).await;
    let (june, _) = t.person("June", t.a).await;
    let (_, _) = t.person("July", t.b).await;
    let write = |person: i64, date: &str, shop: i64, came: Option<i64>| {
        json!({ "person_id": person, "date": date, "shop_id": shop, "came_at": came,
                "left_at": came.map(|came| came + 60), "reason": "forgot" })
    };
    let nine = january_6(9);
    for body in [
        write(may, "2026-01-05", t.a, Some(nine - DAY)),
        write(may, "2026-01-06", t.b, Some(nine)),
        write(june, "2026-01-06", t.a, None),
    ] {
        t.ok("PUT", "/attendance", &t.owner, body).await;
    }
    let path = format!(
        "/attendance/days?from=2026-01-01&to=2026-01-31&shop_id={}",
        t.a
    );
    let month = t.get(&path, &t.owner).await;
    // On the 6th nobody came to this shop.
    assert_eq!(month["open"], json!(["2026-01-05"]));
    let people = month["people"].as_array().unwrap();
    let names: Vec<&Value> = people.iter().map(|person| &person["name"]).collect();
    assert_eq!(names, ["June", "May"]);
    assert_eq!(people[0]["days"][0]["came_at"], Value::Null);
    let days = people[1]["days"].as_array().unwrap();
    assert_eq!(days.len(), 2);
    assert_eq!(
        (&days[1]["date"], &days[1]["shop_id"]),
        (&json!("2026-01-06"), &json!(t.b))
    );
    let manager_b = t.staff("manager-b", t.b, &["can_manage_people"]).await;
    t.refused("GET", &path, &manager_b, Value::Null, "forbidden")
        .await;
}

#[tokio::test]
async fn a_badge_scanned_while_the_server_was_away_counts_once_a_manager_agrees() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    let manager_a = t.staff("manager-a", t.a, &["can_manage_people"]).await;
    let manager_b = t.staff("manager-b", t.b, &["can_manage_people"]).await;
    let late = "/attendance/late";
    // Two days ago at nine, so that it works at every time of the day.
    let midnight = (now() - january_6(0)).div_euclid(DAY) * DAY + january_6(0);
    let nine = midnight - 2 * DAY + 9 * 60 * 60;
    let scan = |action: &str, at: i64| json!({ "action": action, "badge": badge, "at": at, "clock_sure": false });
    for at in [now() - 8 * DAY, now() + 600] {
        t.refused("POST", late, &t.till_a, scan("come", at), "invalid_time")
            .await;
    }
    let came = id(&t.post(late, &t.till_a, scan("come", nine)).await);
    let twice = id(&t.post(late, &t.till_a, scan("come", nine + 60)).await);
    let left = id(&t.post(late, &t.till_a, scan("leave", nine + 3_600)).await);
    let summary = format!("/attendance/summary?shop_id={}", t.a);
    assert_eq!(t.get(&summary, &manager_a).await["people"][0]["present"], 0);
    assert_eq!(t.get(late, &manager_b).await, json!([]));
    let waiting = t.get(late, &manager_a).await;
    assert_eq!(waiting.as_array().unwrap().len(), 3);
    assert_eq!(
        (&waiting[0]["at"], &waiting[0]["clock_sure"]),
        (&json!(nine), &json!(false))
    );

    let answer = |id: i64| format!("/attendance/late/{id}/answer");
    let (yes, no) = (json!({ "allow": true }), json!({ "allow": false }));
    t.refused("POST", &answer(came), &manager_b, yes.clone(), "forbidden")
        .await;
    t.refused("POST", &answer(left), &manager_a, yes.clone(), "not_here")
        .await;
    t.post(&answer(came), &manager_a, yes.clone()).await;
    t.refused(
        "POST",
        &answer(came),
        &manager_a,
        yes.clone(),
        "already_answered",
    )
    .await;
    t.refused(
        "POST",
        &answer(twice),
        &manager_a,
        yes.clone(),
        "already_here",
    )
    .await;
    t.post(&answer(twice), &manager_a, no).await;
    t.post(&answer(left), &manager_a, yes).await;
    assert_eq!(t.get(late, &manager_a).await, json!([]));
    let date = "SELECT business_date::TEXT FROM attendance";
    let date: String = t.db.query(date, |row| row.get(0)).remove(0);
    let days = format!("/people/{may}/attendance?from={date}&to={date}");
    let day = &t.get(&days, &manager_a).await[0];
    assert_eq!(
        (&day["came_at"], &day["left_at"]),
        (&json!(nine), &json!(nine + 3_600))
    );
    let kinds: Vec<&Value> = (day["events"].as_array().unwrap().iter())
        .map(|event| &event["kind"])
        .collect();
    assert_eq!(kinds, ["late_came", "late_left"]);
}

/// Midnight in the shops, so many days ago.
fn midnight(days: i64) -> i64 {
    (now() - january_6(0)).div_euclid(DAY) * DAY + january_6(0) - days * DAY
}

#[tokio::test]
async fn a_late_scan_after_midnight_ends_the_evening_before() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    let (evening, morning) = (midnight(3) + 18 * 3_600, midnight(2) + 9 * 3_600);
    let date = |days: i64| {
        let days = format!("(CURRENT_TIMESTAMP AT TIME ZONE 'Asia/Yangon')::DATE - {days}");
        let found =
            t.db.query(&format!("SELECT ({days})::TEXT"), |row| row.get(0));
        found.into_iter().next().unwrap()
    };
    let (before, after): (String, String) = (date(3), date(2));
    for (date, came) in [(&before, evening), (&after, morning)] {
        let body = json!({ "person_id": may, "date": date, "shop_id": t.a, "came_at": came,
                           "left_at": null, "reason": "forgot" });
        t.ok("PUT", "/attendance", &t.owner, body).await;
    }
    let left = midnight(2) + 3_600;
    let late = json!({ "action": "leave", "badge": badge, "at": left, "clock_sure": true });
    let late = id(&t.post("/attendance/late", &t.till_a, late).await);
    let answer = format!("/attendance/late/{late}/answer");
    t.post(&answer, &t.owner, json!({ "allow": true })).await;
    let days = format!("/people/{may}/attendance?from={before}&to={after}");
    let days = t.get(&days, &t.owner).await;
    let mut left_at: Vec<&Value> = Vec::new();
    for day in days.as_array().unwrap() {
        left_at.push(&day["left_at"]);
    }
    left_at.sort_by_key(|at| at.is_null());
    assert_eq!(left_at, [&json!(left), &Value::Null]);
}

#[tokio::test]
async fn a_late_scan_waits_beside_what_happened_since() {
    let t = Shops::open().await;
    let (_, badge) = t.person("May", t.a).await;
    let late = |action: &str, at: i64| json!({ "action": action, "badge": badge, "at": at, "clock_sure": true });
    let shown = json!({ "badge": badge });
    // Midnight is no time to run this, but it must not fail then.
    let at = now().max(midnight(0) + 2) - 1;
    let came = id(&t
        .post("/attendance/late", &t.till_a, late("come", at))
        .await);
    let looked = t.post("/attendance/look", &t.till_a, shown.clone()).await;
    assert_eq!(
        (&looked["status"], &looked["late_came"]),
        (&json!("none"), &json!(at))
    );
    let yes = json!({ "allow": true });
    t.post(
        &format!("/attendance/late/{came}/answer"),
        &t.owner,
        yes.clone(),
    )
    .await;
    t.shift_underway();
    let looked = t.post("/attendance/look", &t.till_a, shown).await;
    assert_eq!(
        (&looked["status"], &looked["late_came"]),
        (&json!("here"), &Value::Null)
    );

    let left = id(&t
        .post("/attendance/late", &t.till_a, late("leave", at))
        .await);
    t.always_working(t.a).await;
    t.post(SCAN, &t.till_a, leave(&badge)).await;
    t.db.run("UPDATE attendance SET asked_at = asked_at + 10");
    let answer = format!("/attendance/late/{left}/answer");
    t.refused("POST", &answer, &t.owner, yes, "asked_later")
        .await;
}

/// Seconds since 1970 of a time on 6 January 2026 in the shops.
fn january_6(hour: i64) -> i64 {
    JANUARY_6 + hour * 60 * 60
}

#[tokio::test]
async fn whoever_asked_and_then_stayed_until_the_end_has_left() {
    let t = Shops::open().await;
    let (_, badge) = t.person("May", t.a).await;
    t.always_working(t.a).await;
    // Hours can be entered twice.
    t.always_working(t.a).await;
    t.post(SCAN, &t.till_a, come(&badge)).await;
    t.shift_underway();
    let asked = t.post(SCAN, &t.till_a, leave(&badge)).await;
    assert_eq!(asked["status"], "asked");
    let none = json!({ "start": null, "end": null });
    let hours = format!("/shops/{}/hours", t.a);
    t.ok("PUT", &hours, &t.owner, none).await;
    let left = t.post(SCAN, &t.till_a, leave(&badge)).await;
    assert_eq!(left["status"], "left");
    assert_eq!(t.get("/attendance/waiting", &t.owner).await, json!([]));
}

#[tokio::test]
async fn whoever_works_past_midnight_ends_the_day_before() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    t.post(SCAN, &t.till_a, come(&badge)).await;
    t.db.run("UPDATE attendance SET came_at = came_at - 86400, business_date = business_date - 1");
    // This depends on when the test runs: only the night still belongs to the day before.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = (now.as_secs() as i64 - JANUARY_6) % DAY;
    match now < 6 * 60 * 60 {
        true => assert_eq!(
            t.post(SCAN, &t.till_a, leave(&badge)).await["status"],
            "left"
        ),
        false => {
            t.refused("POST", SCAN, &t.till_a, leave(&badge), "not_here")
                .await
        }
    }

    let correction = |came: i64, left: i64| {
        json!({ "person_id": may, "date": "2026-01-06", "shop_id": t.a,
                "came_at": january_6(came), "left_at": january_6(left), "reason": "Forgot" })
    };
    for (came, left) in [(9, 31), (-1, 17), (25, 26)] {
        let wrong = correction(came, left);
        t.refused("PUT", "/attendance", &t.owner, wrong, "invalid_time")
            .await;
    }
    t.ok("PUT", "/attendance", &t.owner, correction(20, 26))
        .await;
    // Seconds that do not make a whole minute are left out of the sum.
    t.db.run("UPDATE attendance SET left_at = left_at + 59 WHERE business_date = '2026-01-06'");
    let sum = "/attendance/summary?from=2026-01-06&to=2026-01-06";
    let sum = t.get(&format!("{sum}&shop_id={}", t.a), &t.owner).await;
    assert_eq!(sum["people"][0]["minutes"], 6 * 60);
}

#[tokio::test]
async fn a_manager_reaches_only_the_people_of_their_shop() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    let own = t.staff("manager-a", t.a, &["can_manage_people"]).await;
    let other = t.staff("manager-b", t.b, &["can_manage_people"]).await;
    let new_badge = format!("/people/{may}/badge");
    t.refused("POST", &new_badge, &other, Value::Null, "not_found")
        .await;
    t.post(SCAN, &t.till_a, come(&badge)).await;
    let days = format!("/people/{may}/attendance");
    assert_eq!(t.get(&days, &other).await, json!([]));
    assert_eq!(t.get(&days, &own).await.as_array().unwrap().len(), 1);
    // A day in shop B is for the manager there as well.
    t.db.run(&format!("UPDATE attendance SET shop_id = {}", t.b));
    assert_eq!(t.get(&days, &other).await.as_array().unwrap().len(), 1);
    assert_eq!(t.get(&days, &own).await.as_array().unwrap().len(), 1);
    t.post(&new_badge, &own, Value::Null).await;

    // Whoever works elsewhere can be written down as here, but only their manager says absent.
    let (june, _) = t.person("June", t.b).await;
    let today = t.db.query("SELECT (CURRENT_DATE - 2)::TEXT", |row| {
        row.get::<_, String>(0)
    })[0]
        .clone();
    let absent = json!({ "person_id": june, "date": today, "shop_id": t.a, "came_at": null,
                         "left_at": null, "reason": "Did not come" });
    t.refused("PUT", "/attendance", &own, absent.clone(), "forbidden")
        .await;
    // Sent twice, it is written down once.
    for _ in 0..2 {
        t.ok("PUT", "/attendance", &t.owner, absent.clone()).await;
    }
    let events =
        "SELECT COUNT(*) FROM attendance_events e JOIN attendance a ON a.id = e.attendance_id
                  WHERE a.came_at IS NULL";
    assert_eq!(t.db.query(events, |row| row.get::<_, i64>(0)), [2]);
    let stored = "SELECT shop_id FROM attendance ORDER BY id DESC LIMIT 1";
    assert_eq!(t.db.query(stored, |row| row.get::<_, i64>(0)), [t.b]);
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
    t.shift_underway();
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
    // Staff see it for the days they see vouchers of, and nobody for a day that has not come.
    let today = t.get("/me", &t.till_a).await["today"].clone();
    let path = format!("/box?date={}", today.as_str().unwrap());
    assert_eq!(t.get(&path, &t.till_a).await["balance_cents"], 350_000);
    for (who, date) in [(&t.till_a, "2020-01-01"), (&keeper, "2999-01-01")] {
        let path = format!("/box?date={date}");
        t.refused("GET", &path, who, Value::Null, "invalid_date")
            .await;
    }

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

    // A box that is no longer used can only be emptied.
    let off = json!({ "name": "Small box", "active": false });
    let path = format!("/payment-methods/{method}");
    t.ok("PUT", &path, &t.owner, off).await;
    t.refused("POST", "/cash-moves", &keeper, fill(1), "no_box")
        .await;
    let rest = json!({ "direction": "in", "amount_cents": 470_000, "box": true });
    let rest = id(&t.post("/cash-moves", &keeper, rest).await);
    let reason = json!({ "reason": "Still in use" });
    t.post(&format!("/cash-moves/{rest}/void"), &t.owner, reason)
        .await;
    let on = json!({ "name": "Small box", "active": true });
    t.ok("PUT", &path, &t.owner, on).await;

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
    // It is not tied to the undone purchase any more, so it can be cancelled.
    t.post(
        &format!("/arrivals/{arrival}/cancel"),
        &t.till_a,
        json!({ "reason": "Sent back" }),
    )
    .await;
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
    // Nobody counts a line of which nothing is on its way any more.
    t.db.run("UPDATE transfer_lines SET counted_qty = NULL, left_qty = 0");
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
    assert_eq!(
        t.get("/owed-goods?delivered=true", &t.till_a).await,
        json!([rows[1]])
    );
}

#[tokio::test]
async fn delivered_goods_follow_delivery_time_across_pages_and_midnight() {
    let t = Shops::open().await;
    let customer = t.party("customers", "Customer").await;
    let goods = json!({"customer_id":customer,"note":"Chair"});
    let old = id(&t.post("/owed-goods", &t.till_a, goods.clone()).await);
    // One page delivered in the same second, just before midnight in Yangon.
    let today = midnight(0);
    t.db.run(&format!(
        "UPDATE owed_goods SET business_date = business_date - 40, created_at = created_at - 40*86400;
         INSERT INTO owed_goods (shop_id,business_date,created_at,user_id,customer_id,note,delivered_at,delivered_by)
         SELECT shop_id,business_date+1,created_at+86400,user_id,customer_id,note,{today}-1,user_id
         FROM owed_goods CROSS JOIN generate_series(1,100)"
    ));
    let pending = id(&t.post("/owed-goods", &t.till_a, goods.clone()).await);
    let other = id(&t.post("/owed-goods", &t.till_b, goods).await);
    for (item, who) in [(other, &t.till_b), (old, &t.till_a)] {
        t.post(
            &format!("/owed-goods/{item}/deliver"),
            who,
            json!({"photo":null}),
        )
        .await;
    }
    t.db.run(&format!(
        "UPDATE owed_goods SET delivered_at = {today} WHERE id IN ({old},{other})"
    ));
    let deliveries = "/owed-goods?delivered=true";
    let rows = t.get(deliveries, &t.till_a).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(id(&rows[0]), old);
    let yesterday: String =
        t.db.query(
            "SELECT (business_date - 1)::TEXT FROM owed_goods WHERE delivered_at IS NULL",
            |row| row.get(0),
        )
        .pop()
        .unwrap();
    let both = format!("{deliveries}&from={yesterday}");
    let ids = |rows: &Value| rows.as_array().unwrap().iter().map(id).collect::<Vec<_>>();
    let tied: Vec<i64> = t.db.query(
        &format!("SELECT id FROM owed_goods WHERE delivered_at = {today}-1 ORDER BY id DESC"),
        |row| row.get(0),
    );
    assert_eq!(tied.len(), 100);
    // This till starts with only today's history, even with an earlier from.
    assert_eq!(t.get(&both, &t.till_a).await, rows);
    t.db.run(&format!(
        "UPDATE shops SET history_days = 2 WHERE id = {}",
        t.a
    ));
    let previous = t.get(&format!("{both}&to={yesterday}"), &t.till_a).await;
    assert_eq!(ids(&previous), tied);
    let first = t.get(&both, &t.till_a).await;
    let mut found = ids(&first);
    assert_eq!(found.len(), 100);
    assert_eq!(found[0], old);
    let cursor = found[99];
    t.ok(
        "PUT",
        &format!("/owed-goods/{cursor}"),
        &t.till_a,
        json!({"note":"Chair","photo":null,"receipt_back":true}),
    )
    .await;
    let next = format!("{both}&before_id={cursor}");
    let last = t.get(&next, &t.till_a).await;
    found.extend(ids(&last));
    assert_eq!(&found[1..], tied);
    assert_eq!(
        t.get(&format!("{next}&shop_id={}", t.a), &t.owner).await,
        last
    );
    for bad in [other, pending] {
        assert_eq!(
            t.get(&format!("{both}&before_id={bad}"), &t.till_a).await,
            json!([])
        );
    }
    t.refused(
        "GET",
        &format!("{deliveries}&open=true"),
        &t.till_a,
        Value::Null,
        "invalid_request",
    )
    .await;
    for path in [
        "/owed-goods",
        "/owed-goods?delivered=false",
        "/owed-goods?open=true",
    ] {
        assert_eq!(ids(&t.get(path, &t.till_a).await), [pending]);
    }
}

/// The first second of 6 January 2026 in the shops.
const JANUARY_6: i64 = 1_767_634_200;
const DAY: i64 = 24 * 60 * 60;

/// A shop that sells to customers who pay by a wallet, and the wallet's account.
struct Wallet {
    t: Shops,
    checker: String,
    method: i64,
    account: i64,
    pen: i64,
    customer: i64,
}

impl Wallet {
    async fn open() -> Self {
        let t = Shops::open().await;
        let checker = t.staff("checker", t.a, &["can_check_bank"]).await;
        let method = json!({ "name": "Wallet" });
        let method = id(&t.post("/payment-methods", &t.owner, method).await);
        let account = json!({ "method_id": method, "name": "Account 1", "since": "2026-01-01" });
        let account = id(&t.post("/bank-accounts", &t.owner, account).await);
        let pen = t.product("PEN").await;
        let customer = t.party("customers", "Customer").await;
        Self {
            t,
            checker,
            method,
            account,
            pen,
            customer,
        }
    }

    /// Sells pens for `qty` times 10,000 on 6 January and gives the number of the payment.
    async fn paid(&self, till: &str, qty: i64) -> i64 {
        let sale = json!({ "customer_id": self.customer,
                           "lines": [{ "product_id": self.pen, "qty": qty }],
                           "payments": [{ "method_id": self.method, "amount_cents": qty * 10_000 }] });
        self.t.post("/sales", till, sale).await;
        self.t
            .db
            .run("UPDATE receipts SET business_date = '2026-01-06'");
        let newest = "SELECT MAX(id) FROM receipts";
        self.t.db.query(newest, |row| row.get::<_, i64>(0))[0]
    }

    fn statement(&self, from: i64, to: i64, lines: &[(i64, i64)]) -> Value {
        let lines = lines.iter().map(|(second, amount)| {
            json!({ "at": JANUARY_6 + second, "amount_cents": amount, "sender": "Someone" })
        });
        json!({ "account_id": self.account, "from_at": JANUARY_6 + from, "to_at": JANUARY_6 + to,
                "lines": lines.collect::<Vec<_>>() })
    }

    async fn add(&self, statement: Value) -> [i64; 3] {
        let added = self
            .t
            .post("/bank-statements", &self.checker, statement)
            .await;
        ["new", "known", "found"].map(|name| added[name].as_i64().unwrap())
    }

    async fn day(&self) -> Value {
        let path = format!("/bank-day?method_id={}&date=2026-01-06", self.method);
        self.t.get(&path, &self.checker).await
    }

    /// Payments found, payments not found, and lines without a payment.
    async fn counts(&self) -> [i64; 3] {
        let path = format!(
            "/bank-days?method_id={}&from=2026-01-06&to=2026-01-06",
            self.method
        );
        let days = self.t.get(&path, &self.checker).await;
        ["found", "not_in_bank", "only_in_bank"].map(|name| days[0][name].as_i64().unwrap())
    }

    fn lines(&self) -> Vec<i64> {
        let lines = "SELECT id FROM bank_lines ORDER BY id";
        self.t.db.query(lines, |row| row.get(0))
    }
}

#[tokio::test]
async fn payments_are_found_in_the_banks_statement() {
    let w = Wallet::open().await;
    let t = &w.t;
    // Two payments of 20,000 in different shops, one of 30,000 and one of 50,000.
    for (till, qty) in [
        (&t.till_a, 2),
        (&t.till_b, 2),
        (&t.till_a, 3),
        (&t.till_a, 5),
    ] {
        w.paid(till, qty).await;
    }
    let morning = w.statement(0, DAY / 2 - 1, &[(100, 20_000), (200, 30_000)]);
    // One line cannot say which of the two payments of 20,000 it is.
    assert_eq!(w.add(morning).await, [2, 0, 1]);
    assert_eq!(w.day().await["covered"], false);

    // The whole day repeats the morning. Two lines that say the same are two payments.
    let whole = [(100, 20_000), (100, 20_000), (200, 30_000), (300, 70_000)];
    let whole = w.statement(0, DAY - 1, &whole);
    assert_eq!(w.add(whole.clone()).await, [2, 2, 2]);
    assert_eq!(w.add(whole).await, [0, 4, 0]);
    let day = w.day().await;
    assert_eq!(day["covered"], true);
    assert_eq!(day["payments"][0]["amount_cents"], 50_000);
    assert_eq!(day["payments"][0]["match_id"], Value::Null);
    assert_eq!(day["only_in_bank"].as_array().unwrap().len(), 1);
    assert_eq!(day["only_in_bank"][0]["amount_cents"], 70_000);
    assert_eq!(w.counts().await, [3, 1, 1]);

    // A payment that is entered after the statement is found when somebody looks again.
    w.paid(&t.till_b, 7).await;
    assert_eq!(w.counts().await, [3, 2, 1]);
    let find = "/bank-matches/find?from=2026-01-06&to=2026-01-06";
    assert_eq!(t.post(find, &w.checker, Value::Null).await["found"], 1);
    assert_eq!(w.counts().await, [4, 1, 0]);
}

#[tokio::test]
async fn a_second_account_must_be_covered_too() {
    let w = Wallet::open().await;
    w.paid(&w.t.till_a, 1).await;
    w.add(w.statement(0, DAY - 1, &[])).await;
    assert_eq!(w.day().await["covered"], true);
    let account =
        |since: &str| json!({ "method_id": w.method, "name": "Account 2", "since": since });
    w.t.post("/bank-accounts", &w.t.owner, account("2026-01-07"))
        .await;
    assert_eq!(w.day().await["covered"], true);
    let second = id(&w
        .t
        .post("/bank-accounts", &w.t.owner, account("2026-01-06"))
        .await);
    assert_eq!(w.day().await["covered"], false);
    let ended = json!({ "name": "Account 2", "since": "2026-01-01", "until": "2026-01-05" });
    let path = format!("/bank-accounts/{second}");
    w.t.ok("PUT", &path, &w.t.owner, ended).await;
    assert_eq!(w.day().await["covered"], true);
    // Cash is in the drawer, not in an account.
    let cash = json!({ "method_id": 1, "name": "Drawer", "since": "2026-01-01" });
    w.t.refused(
        "POST",
        "/bank-accounts",
        &w.t.owner,
        cash,
        "unknown_reference",
    )
    .await;
}

#[tokio::test]
async fn the_owner_matches_what_differs_and_says_why() {
    let w = Wallet::open().await;
    let t = &w.t;
    let payment = w.paid(&t.till_a, 5).await;
    // The bank kept a part of it, and it arrived just after midnight.
    let statement = w.statement(0, 2 * DAY - 1, &[(DAY + 5, 49_840), (DAY + 6, 700_000)]);
    assert_eq!(w.add(statement).await, [2, 0, 0]);
    let likely = format!("/receipts/{payment}/likely-lines");
    let likely = t.get(&likely, &w.checker).await;
    assert_eq!(likely.as_array().unwrap().len(), 1);
    assert_eq!(likely[0]["difference_cents"], -160);

    let path = "/bank-matches";
    let line = likely[0]["id"].clone();
    let pair =
        |reason: Value| json!({ "receipt_ids": [payment], "line_ids": [line], "reason": reason });
    let fee = pair(json!("Fee"));
    t.refused("POST", path, &w.checker, fee.clone(), "forbidden")
        .await;
    t.refused("POST", path, &t.owner, pair(Value::Null), "reason_required")
        .await;
    let made = t.post(path, &t.owner, fee.clone()).await;
    assert_eq!(made["difference_cents"], -160);
    t.refused("POST", path, &t.owner, fee, "already_matched")
        .await;
    // What was explained did not all come in, so it does not count as found.
    assert_eq!(w.counts().await[..2], [0, 0]);
    let days = format!(
        "/bank-days?method_id={}&from=2026-01-06&to=2026-01-06",
        w.method
    );
    let days = t.get(&days, &w.checker).await;
    assert_eq!(days[0]["explained"], 1);
    assert_eq!(days[0]["explained_cents"], 50_000);

    let undo = format!("/bank-matches/{}/undo", made["id"]);
    let reason = json!({ "reason": "Someone else's" });
    t.refused("POST", &undo, &w.checker, reason.clone(), "forbidden")
        .await;
    t.post(&undo, &t.owner, reason.clone()).await;
    t.refused("POST", &undo, &t.owner, reason, "already_undone")
        .await;
    assert_eq!(w.counts().await[..2], [0, 1]);

    // Without any line, the owner can still say that it is fine.
    let alone =
        |reason: Value| json!({ "receipt_ids": [payment], "line_ids": [], "reason": reason });
    t.refused(
        "POST",
        path,
        &t.owner,
        alone(Value::Null),
        "reason_required",
    )
    .await;
    t.post(path, &t.owner, alone(json!("Seen on the phone")))
        .await;
    let history = t.get(path, &w.checker).await;
    assert_eq!(history[0]["kind"], "explained");
    assert_eq!(history[1]["undone_reason"], "Someone else's");
    assert_eq!(history[1]["paid_cents"], 50_000);
    assert_eq!(history[1]["came_cents"], 49_840);
}

#[tokio::test]
async fn what_the_owner_took_apart_is_not_matched_again() {
    let w = Wallet::open().await;
    let t = &w.t;
    let payment = w.paid(&t.till_a, 1).await;
    let statement = w.statement(0, DAY - 1, &[(1, 10_000)]);
    assert_eq!(w.add(statement).await, [1, 0, 1]);
    let made = t.get("/bank-matches", &t.owner).await[0]["id"].clone();
    let undo = format!("/bank-matches/{made}/undo");
    t.post(&undo, &t.owner, json!({ "reason": "Another customer" }))
        .await;
    let find = "/bank-matches/find?from=2026-01-06&to=2026-01-06";
    assert_eq!(t.post(find, &w.checker, Value::Null).await["found"], 0);
    // By hand it can be.
    let pair = json!({ "receipt_ids": [payment], "line_ids": w.lines() });
    t.post("/bank-matches", &t.owner, pair).await;
    assert_eq!(w.counts().await, [1, 0, 0]);
}

#[tokio::test]
async fn undoing_a_payment_frees_the_lines_it_was_matched_with() {
    let w = Wallet::open().await;
    let t = &w.t;
    let first = w.paid(&t.till_a, 1).await;
    w.paid(&t.till_a, 1).await;
    let statement = w.statement(0, DAY - 1, &[(1, 10_000), (2, 10_000)]);
    assert_eq!(w.add(statement).await, [2, 0, 2]);
    let void = format!("/receipts/{first}/void");
    t.post(&void, &t.owner, json!({ "reason": "Entered twice" }))
        .await;
    // Both came in, so the other one is still found.
    assert_eq!(w.counts().await, [1, 0, 1]);
    let history = t.get("/bank-matches", &t.owner).await;
    let undone = history.as_array().unwrap().iter();
    let undone: Vec<_> = undone.filter(|made| !made["undone_at"].is_null()).collect();
    assert_eq!(undone.len(), 1);
    assert_eq!(undone[0]["undone_reason"], "payment_undone");
    let voided = json!({ "receipt_ids": [first], "line_ids": [w.lines()[0]] });
    t.refused(
        "POST",
        "/bank-matches",
        &t.owner,
        voided,
        "unknown_reference",
    )
    .await;
    // The payment that came in instead of the undone one is found again.
    w.paid(&t.till_a, 1).await;
    let find = "/bank-matches/find?from=2026-01-06&to=2026-01-06";
    assert_eq!(t.post(find, &w.checker, Value::Null).await["found"], 1);
    assert_eq!(w.counts().await, [2, 0, 0]);
}

#[tokio::test]
async fn a_payment_entered_later_does_not_get_the_blame_alone() {
    let w = Wallet::open().await;
    let t = &w.t;
    // At noon there is one payment and one line. The one that came in is entered only later.
    let invented = w.paid(&t.till_a, 1).await;
    let noon = w.statement(0, DAY / 2, &[(1, 10_000)]);
    assert_eq!(w.add(noon).await, [1, 0, 1]);
    w.paid(&t.till_b, 1).await;
    let whole = w.statement(0, DAY - 1, &[(1, 10_000)]);
    assert_eq!(w.add(whole.clone()).await, [0, 1, 0]);
    assert_eq!(w.counts().await, [0, 2, 1]);
    // Once the invented one is gone, the other is found.
    let void = format!("/receipts/{invented}/void");
    t.post(&void, &t.owner, json!({ "reason": "Never paid" }))
        .await;
    assert_eq!(w.add(whole).await, [0, 1, 1]);
    assert_eq!(w.counts().await, [1, 0, 0]);
}

#[tokio::test]
async fn what_was_taken_apart_leaves_its_equals_found() {
    let w = Wallet::open().await;
    let t = &w.t;
    for _ in 0..3 {
        w.paid(&t.till_a, 1).await;
    }
    let statement = w.statement(0, DAY - 1, &[(1, 10_000), (2, 10_000), (3, 10_000)]);
    assert_eq!(w.add(statement).await, [3, 0, 3]);
    let made = t.get("/bank-matches", &t.owner).await[0]["id"].clone();
    let undo = format!("/bank-matches/{made}/undo");
    t.post(&undo, &t.owner, json!({ "reason": "Another customer" }))
        .await;
    let find = "/bank-matches/find?from=2026-01-06&to=2026-01-06";
    assert_eq!(t.post(find, &w.checker, Value::Null).await["found"], 0);
    assert_eq!(w.counts().await, [2, 1, 1]);
}

#[tokio::test]
async fn a_statement_cannot_promise_more_than_it_shows() {
    let w = Wallet::open().await;
    let t = &w.t;
    for (wrong, code) in [
        (w.statement(0, 10, &[(11, 100)]), "outside_the_statement"),
        (w.statement(0, 10, &[(1, 0)]), "invalid_amount"),
        (w.statement(10, 0, &[]), "invalid_time"),
        (w.statement(0, 400 * 365 * DAY, &[]), "invalid_time"),
        (w.statement(0, 62 * DAY, &[]), "too_long"),
    ] {
        t.refused("POST", "/bank-statements", &w.checker, wrong, code)
            .await;
    }
    let right = w.statement(0, 10, &[]);
    t.refused("POST", "/bank-statements", &t.till_a, right, "forbidden")
        .await;
    let day = format!("/bank-day?method_id={}", w.method);
    t.refused("GET", &day, &t.till_a, Value::Null, "forbidden")
        .await;
}

#[tokio::test]
async fn whoever_checks_the_bank_does_not_see_the_drawers() {
    let w = Wallet::open().await;
    let small_box = json!({ "name": "Small box", "box": true });
    w.t.post("/payment-methods", &w.t.owner, small_box).await;
    let methods = "SELECT id FROM payment_methods WHERE cash OR box";
    let methods = w.t.db.query(methods, |row| row.get::<_, i64>(0));
    assert_eq!(methods.len(), 2);
    for method in methods {
        for view in ["bank-day", "bank-days"] {
            let path = format!("/{view}?method_id={method}");
            w.t.refused("GET", &path, &w.checker, Value::Null, "unknown_reference")
                .await;
        }
    }
}

#[tokio::test]
async fn days_that_no_calendar_has_are_refused() {
    let w = Wallet::open().await;
    for days in ["to=-9999-01-01", "from=-9999-01-01", "to=0000-01-01"] {
        let path = format!("/bank-days?method_id={}&{days}", w.method);
        w.t.refused("GET", &path, &w.checker, Value::Null, "invalid_date")
            .await;
    }
}

#[tokio::test]
async fn a_statement_of_the_wrong_account_can_be_taken_back() {
    let w = Wallet::open().await;
    let t = &w.t;
    w.paid(&t.till_a, 1).await;
    let whole = w.statement(0, DAY - 1, &[(1, 10_000), (2, 30_000)]);
    assert_eq!(w.add(whole.clone()).await, [2, 0, 1]);
    let newest = async || id(&t.get("/bank-statements", &w.checker).await[0]);
    let first = newest().await;
    assert_eq!(w.add(whole.clone()).await, [0, 2, 0]);
    let second = newest().await;

    let undo = |statement: i64| format!("/bank-statements/{statement}/undo");
    let reason = json!({ "reason": "Wrong account" });
    t.refused(
        "POST",
        &undo(first),
        &w.checker,
        reason.clone(),
        "forbidden",
    )
    .await;
    // The newer one relies on the lines of the first.
    let code = "newer_statement_first";
    t.refused("POST", &undo(first), &t.owner, reason.clone(), code)
        .await;
    t.post(&undo(second), &t.owner, reason.clone()).await;
    assert_eq!(w.counts().await, [1, 0, 1]);
    assert_eq!(w.day().await["covered"], true);
    t.post(&undo(first), &t.owner, reason.clone()).await;
    assert_eq!(w.counts().await, [0, 1, 0]);
    let day = w.day().await;
    assert_eq!(day["covered"], false);
    assert_eq!(day["only_in_bank"], json!([]));
    let accounts = t.get("/bank-accounts", &w.checker).await;
    assert_eq!(accounts[0]["known_to"], Value::Null);
    let gone = json!({ "receipt_ids": [], "line_ids": w.lines(), "reason": "x" });
    t.refused("POST", "/bank-matches", &t.owner, gone, "unknown_reference")
        .await;
    let again = reason.clone();
    t.refused("POST", &undo(first), &t.owner, again, "already_undone")
        .await;
    t.refused("POST", &undo(999), &t.owner, reason, "not_found")
        .await;

    // Added again, its lines count again.
    assert_eq!(w.add(whole).await, [2, 0, 1]);
    assert_eq!(w.day().await["covered"], true);
}

#[tokio::test]
async fn why_the_owner_undid_a_match_is_kept_when_its_payment_is_undone() {
    let w = Wallet::open().await;
    let t = &w.t;
    let payment = w.paid(&t.till_a, 1).await;
    w.add(w.statement(0, DAY - 1, &[(1, 10_000)])).await;
    let made = t.get("/bank-matches", &t.owner).await[0]["id"].clone();
    let undo = format!("/bank-matches/{made}/undo");
    t.post(&undo, &t.owner, json!({ "reason": "Another customer" }))
        .await;
    let void = format!("/receipts/{payment}/void");
    t.post(&void, &t.owner, json!({ "reason": "Entered twice" }))
        .await;
    let kept = t.get("/bank-matches", &t.owner).await[0]["undone_reason"].clone();
    assert_eq!(kept, "Another customer");
}

impl Shops {
    /// An order that `badge` gathered, checked and packed.
    async fn packed(&self, till: &str, badge: &str) -> i64 {
        let order = json!({ "destination": "Bus station", "note": "Ten pens" });
        let order = id(&self.post("/orders", till, order).await);
        for _ in 0..3 {
            self.stage(order, till, badge).await;
        }
        order
    }

    async fn stage(&self, order: i64, till: &str, badge: &str) -> Value {
        let path = format!("/orders/{order}");
        let status = self.get(&path, till).await["status"].clone();
        let who = json!({ "status": status, "badge": badge });
        self.post(&format!("{path}/start"), till, who.clone()).await;
        self.post(&format!("{path}/finish"), till, who).await["status"].clone()
    }
}

#[tokio::test]
async fn an_order_is_gathered_checked_packed_and_delivered() {
    let t = Shops::open().await;
    let customer = t.party("customers", "Customer").await;
    let pen = t.product("PEN").await;
    let (may, may_badge) = t.person("May", t.a).await;
    let (_, june_badge) = t.person("June", t.b).await;
    let lines = json!([{ "product_id": pen, "qty": 10 }]);
    for (wrong, code) in [
        (json!({ "lines": lines }), "customer_or_destination"),
        (json!({ "customer_id": customer }), "empty_order"),
        (
            json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 0 }] }),
            "invalid_quantity",
        ),
        (
            json!({ "customer_id": customer, "lines": [{ "product_id": 999, "qty": 1 }] }),
            "unknown_reference",
        ),
    ] {
        t.refused("POST", "/orders", &t.till_a, wrong, code).await;
    }
    let calm = json!({ "customer_id": customer, "note": "No hurry" });
    let calm = id(&t.post("/orders", &t.till_a, calm).await);
    let order = json!({ "customer_id": customer, "lines": lines, "urgent": true });
    let order = id(&t.post("/orders", &t.till_a, order).await);
    let open = t.get("/orders?open=true", &t.till_a).await;
    assert_eq!([id(&open[0]), id(&open[1])], [order, calm]);
    assert_eq!(open[0]["lines"], 1);
    assert_eq!(t.get("/orders?open=true", &t.till_b).await, json!([]));

    // Two people gather. The order moves on when both are done.
    let path = format!("/orders/{order}");
    let [start, finish] = ["start", "finish"].map(|step| format!("{path}/{step}"));
    let [may_, june] =
        [&may_badge, &june_badge].map(|badge| json!({ "status": "ordered", "badge": badge }));
    t.refused("POST", &finish, &t.till_a, may_.clone(), "not_started")
        .await;
    for who in [&may_, &may_, &june] {
        let started = t.post(&start, &t.till_a, who.clone()).await;
        assert_eq!(started["stage"], "gather");
    }
    let working = t.get("/orders?open=true", &t.till_a).await[0]["working"].clone();
    assert_eq!(working, "May, June");
    let done = t.post(&finish, &t.till_a, may_).await;
    assert_eq!(done["status"], "ordered");
    let done = t.post(&finish, &t.till_a, june).await;
    assert_eq!(done["status"], "gathered");

    // The check finds something missing, so it is gathered again.
    let back = format!("{path}/back");
    let missing = json!({ "status": "gathered", "reason": "Two are missing" });
    let key = new_key();
    for _ in 0..2 {
        // Sent again after a lost answer, it goes back once.
        let (_, answer) = t
            .send("POST", &back, &t.till_a, &key, missing.clone())
            .await;
        assert_eq!(answer["status"], "ordered");
    }
    t.refused("POST", &back, &t.till_a, missing, "moved_on")
        .await;
    let missing = json!({ "status": "ordered", "reason": "Two are missing" });
    t.refused("POST", &back, &t.till_a, missing, "nothing_done_yet")
        .await;
    for status in ["gathered", "checked", "packed"] {
        assert_eq!(t.stage(order, &t.till_a, &may_badge).await, status);
    }
    for (status, code) in [("packed", "already_packed"), ("checked", "moved_on")] {
        let again = json!({ "status": status, "badge": may_badge });
        t.refused("POST", &start, &t.till_a, again, code).await;
    }

    let brings = json!({ "order_ids": [order], "badge": june_badge });
    let delivery = id(&t.post("/deliveries", &t.till_a, brings).await);
    let proof = json!({ "photos": ["photos/1.jpg", "photos/2.jpg"] });
    let deliver = format!("/deliveries/{delivery}/deliver");
    t.refused("POST", &deliver, &t.till_b, proof.clone(), "not_found")
        .await;
    t.post(&deliver, &t.till_a, proof.clone()).await;
    t.refused("POST", &deliver, &t.till_a, proof, "not_open")
        .await;
    let deliveries = t.get("/deliveries", &t.till_a).await;
    assert_eq!(deliveries[0]["person"], "June");
    assert_eq!(
        deliveries[0]["photos"],
        json!(["photos/1.jpg", "photos/2.jpg"])
    );
    assert_eq!(id(&deliveries[0]["orders"][0]), order);

    // The voucher can come later. Everything else stays as it was delivered.
    let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 10 }],
 "due_cents": 100_000 });
    let sale = id(&t.post("/sales", &t.till_a, sale).await);
    let elsewhere = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 10 }],
 "due_cents": 100_000 });
    let elsewhere = id(&t.post("/sales", &t.till_b, elsewhere).await);
    let change = |note: &str, sale: i64| {
        json!({ "destination": null, "note": note, "photo": null, "urgent": true,
                "sale_ids": [sale] })
    };
    for (wrong, code) in [
        (change("", elsewhere), "unknown_reference"),
        (change("Another", sale), "not_open"),
    ] {
        t.refused("PUT", &path, &t.till_a, wrong, code).await;
    }
    t.ok("PUT", &path, &t.till_a, change("", sale)).await;
    let shown = t.get(&path, &t.till_a).await;
    assert_eq!(shown["status"], "delivered");
    assert_eq!(shown["sales"][0]["id"], sale);
    assert_eq!(shown["lines"][0]["qty"], 10);
    let work = shown["work"].as_array().unwrap();
    let stages: Vec<&str> = work.iter().map(|w| w["stage"].as_str().unwrap()).collect();
    assert_eq!(
        stages,
        ["gather", "gather", "back", "gather", "check", "pack"]
    );
    t.refused("GET", &path, &t.till_b, Value::Null, "not_found")
        .await;

    // An order that was gathered twice is one order.
    t.refused("GET", "/order-work", &t.till_a, Value::Null, "forbidden")
        .await;
    let helped = t.get("/order-work", &t.owner).await["people"].clone();
    assert_eq!(
        helped[1],
        json!({ "person_id": may, "name": "May", "gathered": 1, "checked": 1, "packed": 1 })
    );
    // Only the two sales moved stock.
    let stock = t.get(&format!("/products/{pen}/stock"), &t.owner).await;
    assert_eq!(stock[0]["qty"], -10);
}

#[tokio::test]
async fn goods_are_followed_to_the_gate_and_the_buyer() {
    let t = Shops::open().await;
    let (_, badge) = t.person("May", t.a).await;
    let pen = t.product("PEN").await;
    let near = t.party("customers", "Near").await;
    let far = json!({ "name": "Far", "phone": "09777777", "gate": "Gate 4" });
    let far = id(&t.post("/parties/customers", &t.owner, far).await);
    let sold = async |customer: i64, order: Value| {
        let sale = json!({ "customer_id": customer, "lines": [{ "product_id": pen, "qty": 1 }],
                           "due_cents": 10_000, "order_id": order });
        id(&t.post("/sales", &t.till_a, sale).await)
    };
    let steps = async |sale: i64| {
        let sale = t.get(&format!("/sales/{sale}"), &t.owner).await;
        let steps = sale["steps"].as_array().unwrap().clone();
        let names = steps
            .iter()
            .map(|step| step["step"].as_str().unwrap().to_owned());
        names.collect::<Vec<_>>()
    };

    // Without an order, staff mark each step.
    let sale = sold(far, Value::Null).await;
    assert_eq!(steps(sale).await, [""; 0]);
    let path = format!("/sales/{sale}/steps");
    t.post(&path, &t.till_a, json!({ "step": "at_gate" })).await;
    let wrong = id(&t.post(&path, &t.till_a, json!({ "step": "arrived" })).await);
    t.post(&path, &t.till_a, json!({ "step": "accepted" }))
        .await;
    let back = format!("/sale-steps/{wrong}/take-back");
    t.refused("POST", &back, &t.till_b, Value::Null, "not_found")
        .await;
    t.ok("POST", &back, &t.till_a, Value::Null).await;
    assert_eq!(steps(sale).await, ["at_gate", "accepted"]);
    let listed = t.get("/sales", &t.till_a).await;
    assert_eq!(listed[0]["steps"][1]["marked_by"], "till-a");
    assert!(listed[0]["steps"][1]["marked_at"].is_i64());
    t.refused(
        "POST",
        &path,
        &t.till_b,
        json!({ "step": "arrived" }),
        "not_found",
    )
    .await;
    t.refused(
        "POST",
        &path,
        &t.till_a,
        json!({ "step": "lost" }),
        "invalid_request",
    )
    .await;

    // A delivery brings goods to the gate, or to the buyer who has none. What came back is
    // nowhere, and whoever comes for an order has the goods.
    let mut orders = Vec::new();
    for customer in [near, far, near, far] {
        let order = json!({ "customer_id": customer, "note": "A pen" });
        let order = id(&t.post("/orders", &t.till_a, order).await);
        for _ in 0..3 {
            t.stage(order, &t.till_a, &badge).await;
        }
        orders.push((order, sold(customer, json!(order)).await));
    }
    let on_it: Vec<i64> = orders[..3].iter().map(|(order, _)| *order).collect();
    let delivery = json!({ "order_ids": on_it, "badge": badge });
    let delivery = id(&t.post("/deliveries", &t.till_a, delivery).await);
    let deliver = format!("/deliveries/{delivery}/deliver");
    t.post(&deliver, &t.till_a, json!({ "came_back": [on_it[2]] }))
        .await;
    t.post(
        &format!("/orders/{}/collected", orders[3].0),
        &t.till_a,
        Value::Null,
    )
    .await;
    let mut found = Vec::new();
    for (_, sale) in orders {
        found.push(steps(sale).await.concat());
    }
    assert_eq!(found, ["arrived", "at_gate", "", "arrived"]);
}

#[tokio::test]
async fn an_order_is_on_one_delivery_at_a_time() {
    let t = Shops::open().await;
    let (_, badge) = t.person("May", t.a).await;
    let first = t.packed(&t.till_a, &badge).await;
    let second = t.packed(&t.till_a, &badge).await;
    let elsewhere = t.packed(&t.till_b, &badge).await;
    let early = json!({ "destination": "Market", "note": "Pens" });
    let early = id(&t.post("/orders", &t.till_a, early).await);
    let brings = |orders: &[i64]| json!({ "order_ids": orders, "badge": badge });
    for wrong in [early, elsewhere, 999] {
        let (_, answer) = t
            .send(
                "POST",
                "/deliveries",
                &t.till_a,
                &new_key(),
                brings(&[first, wrong]),
            )
            .await;
        assert_eq!(answer["error"], "orders_not_ready");
        assert_eq!(answer["detail"]["order_ids"], json!([wrong]));
    }
    // Both want the first order, and only one gets it.
    let (key_1, key_2) = (new_key(), new_key());
    let (one, two) = tokio::join!(
        t.send(
            "POST",
            "/deliveries",
            &t.till_a,
            &key_1,
            brings(&[second, first])
        ),
        t.send("POST", "/deliveries", &t.till_a, &key_2, brings(&[first])),
    );
    let sent: Vec<&Value> = [&one, &two]
        .into_iter()
        .filter(|(status, _)| status.is_success())
        .map(|(_, answer)| answer)
        .collect();
    assert_eq!(sent.len(), 1, "{one:?} {two:?}");

    let reason = json!({ "reason": "The road is closed" });
    let order = format!("/orders/{first}");
    let back = json!({ "status": "packed", "reason": "The road is closed" });
    for (step, body) in [("back", back), ("cancel", reason.clone())] {
        let path = format!("{order}/{step}");
        t.refused("POST", &path, &t.till_a, body, "on_a_delivery")
            .await;
    }
    let delivery = format!("/deliveries/{}", sent[0]["id"]);
    let cancel = format!("{delivery}/cancel");
    t.post(&cancel, &t.till_a, reason.clone()).await;
    t.refused("POST", &cancel, &t.till_a, reason.clone(), "not_open")
        .await;
    let deliver = format!("{delivery}/deliver");
    t.refused("POST", &deliver, &t.till_a, json!({}), "not_open")
        .await;
    // The orders are free again.
    let again = t
        .post("/deliveries", &t.till_a, brings(&[first, second]))
        .await;
    let deliver = format!("/deliveries/{}/deliver", again["id"]);
    t.post(&deliver, &t.till_a, json!({})).await;
    let cancel = format!("{order}/cancel");
    t.refused("POST", &cancel, &t.till_a, reason.clone(), "not_open")
        .await;

    // A cancelled order cannot be prepared, and whoever was at it is done.
    let path = format!("/orders/{early}");
    let who = json!({ "status": "ordered", "badge": badge });
    t.post(&format!("{path}/start"), &t.till_a, who.clone())
        .await;
    t.post(&format!("{path}/cancel"), &t.till_a, reason).await;
    t.refused("POST", &format!("{path}/start"), &t.till_a, who, "not_open")
        .await;
    let shown = t.get(&path, &t.till_a).await;
    assert_eq!(shown["status"], "cancelled");
    assert_ne!(shown["work"][0]["finished_at"], Value::Null);
    let helped = t.get("/order-work", &t.owner).await["people"][0].clone();
    assert_eq!(helped["gathered"], 3);
    // The delivery that was cancelled still tells what was on it.
    let trips = t.get("/deliveries", &t.till_a).await;
    let cancelled = trips.as_array().unwrap().iter();
    let mut cancelled = cancelled.filter(|trip| trip["status"] == "cancelled");
    assert_eq!(cancelled.next().unwrap()["orders"][0]["came_back"], true);
}

#[tokio::test]
async fn orders_that_nobody_took_come_back_and_others_are_collected() {
    let t = Shops::open().await;
    let (_, badge) = t.person("May", t.a).await;
    let first = t.packed(&t.till_a, &badge).await;
    let second = t.packed(&t.till_a, &badge).await;
    let brings = json!({ "order_ids": [first, second], "badge": badge });
    let trip = id(&t.post("/deliveries", &t.till_a, brings).await);
    let deliver = format!("/deliveries/{trip}/deliver");
    for (back, code) in [
        (json!([first, second]), "nothing_delivered"),
        (json!([999]), "unknown_reference"),
    ] {
        let back = json!({ "came_back": back });
        t.refused("POST", &deliver, &t.till_a, back, code).await;
    }
    let collect = format!("/orders/{second}/collected");
    t.refused("POST", &collect, &t.till_a, Value::Null, "on_a_delivery")
        .await;
    let back = json!({ "came_back": [second] });
    t.post(&deliver, &t.till_a, back).await;
    let trip = t.get("/deliveries", &t.till_a).await[0].clone();
    let came_back = [0, 1].map(|index| trip["orders"][index]["came_back"].clone());
    assert_eq!(came_back, [json!(false), json!(true)]);
    assert_eq!(t.statuses("/orders?open=true", &t.till_a).await, ["packed"]);

    t.post(&collect, &t.till_a, Value::Null).await;
    t.refused("POST", &collect, &t.till_a, Value::Null, "not_open")
        .await;
    assert!(t.statuses("/orders?open=true", &t.till_a).await.is_empty());
    let page = "/orders?open=true&before_id=5";
    t.refused("GET", page, &t.till_a, Value::Null, "invalid_request")
        .await;

    // Entered long ago and closed today, they are still in today's list.
    t.db.run("UPDATE orders SET business_date = business_date - 40");
    let closed = t.statuses("/orders", &t.till_a).await;
    assert_eq!(closed, ["delivered", "delivered"]);
    let path = format!("/orders/{first}");
    t.get(&path, &t.till_a).await;
    // Once closed long ago, only the owner sees and changes them.
    t.db.run("UPDATE orders SET closed_on = closed_on - 40");
    t.refused("GET", &path, &t.till_a, Value::Null, "not_found")
        .await;
    let change = json!({ "destination": "Bus station", "note": "Ten pens", "photo": null,
                         "urgent": false, "sale_ids": [] });
    t.refused("PUT", &path, &t.till_a, change.clone(), "not_found")
        .await;
    t.ok("PUT", &path, &t.owner, change).await;
}

#[tokio::test]
async fn someone_who_left_the_shops_does_not_hold_an_order_up() {
    let t = Shops::open().await;
    let (may, badge) = t.person("May", t.a).await;
    let mut orders = vec![];
    for _ in 0..2 {
        let order = json!({ "destination": "Market", "note": "Pens" });
        let order = id(&t.post("/orders", &t.till_a, order).await);
        let who = json!({ "status": "ordered", "badge": badge });
        t.post(&format!("/orders/{order}/start"), &t.till_a, who)
            .await;
        orders.push(order);
    }
    let gone = json!({ "name": "May", "shop_id": t.a, "joined": "2020-01-01",
                       "monthly_pay_cents": null, "active": false });
    t.ok("PUT", &format!("/people/{may}"), &t.owner, gone).await;
    let finish = format!("/orders/{}/finish", orders[0]);
    let by_hand = json!({ "status": "ordered", "person_id": may });
    t.refused("POST", &finish, &t.till_a, by_hand.clone(), "forbidden")
        .await;
    let done = t.post(&finish, &t.owner, by_hand).await;
    assert_eq!(done["status"], "gathered");
    // Or anyone stops them.
    let back = format!("/orders/{}/back", orders[1]);
    let reason = json!({ "status": "ordered", "reason": "May has left" });
    assert_eq!(t.post(&back, &t.till_a, reason).await["status"], "ordered");
    let shown = t.get(&format!("/orders/{}", orders[1]), &t.till_a).await;
    assert_eq!(shown["work"][0]["stopped"], true);
}

#[tokio::test]
async fn an_order_says_which_of_its_goods_is_off_sale() {
    let t = Shops::open().await;
    let (pen, cup) = (t.product("PEN").await, t.product("CUP").await);
    t.db.run(&format!(
        "UPDATE products SET active = false WHERE id = {cup}"
    ));
    let order = json!({ "destination": "Market", "lines": [{ "product_id": pen, "qty": 1 },
                                                           { "product_id": cup, "qty": 1 }] });
    let (status, answer) = t
        .send("POST", "/orders", &t.till_a, &new_key(), order)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["error"], "product_off_sale");
    assert_eq!(answer["detail"]["product_id"], cup);
}

#[tokio::test]
async fn an_order_names_only_a_voucher_that_its_reader_sees() {
    let t = Shops::open().await;
    let pen = t.product("PEN").await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 10_000 });
    let other = t.staff("other", t.a, &[]).await;
    let theirs = id(&t.post("/sales", &other, sale.clone()).await);
    let own = id(&t.post("/sales", &t.till_a, sale).await);
    let order = json!({ "destination": "Market", "note": "Pens" });
    let order = id(&t.post("/orders", &t.till_a, order).await);
    let path = format!("/orders/{order}");
    let change = |note: &str, sale: i64| {
        json!({ "destination": "Market", "note": note, "photo": null, "urgent": false,
                "sale_ids": [sale] })
    };
    for (wrong, code) in [
        (change("Pens", theirs), "unknown_reference"),
        (change("Pens", 999), "unknown_reference"),
        (change(" ", own), "empty_order"),
    ] {
        t.refused("PUT", &path, &t.till_a, wrong, code).await;
    }
    t.ok("PUT", &path, &t.till_a, change("Pens", own)).await;
    // Someone else can still change the note.
    t.ok("PUT", &path, &other, change("Blue pens", own)).await;
    let second = json!({ "destination": "Market", "note": "Pens" });
    let second = id(&t.post("/orders", &t.till_a, second).await);
    let path = format!("/orders/{second}");
    t.refused(
        "PUT",
        &path,
        &t.till_a,
        change("Pens", own),
        "sale_of_another_order",
    )
    .await;
}

#[tokio::test]
async fn an_old_window_never_swaps_the_voucher_of_an_order() {
    let t = Shops::open().await;
    let pen = t.product("PEN").await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 10_000 });
    let first = id(&t.post("/sales", &t.till_a, sale.clone()).await);
    let second = id(&t.post("/sales", &t.till_a, sale).await);
    let order = json!({ "destination": "Market", "note": "Pens" });
    let order = id(&t.post("/orders", &t.till_a, order).await);
    let path = format!("/orders/{order}");
    let seen = t.get(&path, &t.till_a).await["version"].clone();
    let change = |sale: i64| {
        json!({ "destination": "Market", "note": "Pens", "photo": null, "urgent": false,
                "sale_ids": [sale], "version": seen })
    };
    t.ok("PUT", &path, &t.till_a, change(first)).await;
    // A colleague still looks at the order without a voucher.
    t.refused("PUT", &path, &t.till_a, change(second), "changed_since")
        .await;
    // Sent again after a lost answer, it is what they wanted.
    t.ok("PUT", &path, &t.till_a, change(first)).await;
    let shown = t.get(&path, &t.till_a).await;
    assert_eq!(shown["sales"].as_array().unwrap().len(), 1);
    assert_eq!(shown["sales"][0]["id"], first);
}

#[tokio::test]
async fn what_an_order_left_out_is_shown_until_it_is_ordered_again() {
    let t = Shops::open().await;
    let [pen, cup, bag, dozen] = [
        t.product("PEN").await,
        t.product("CUP").await,
        t.product("BAG").await,
        t.product("DOZEN").await,
    ];
    let link = json!({ "base_product_id": pen, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    let customer = json!({ "name": "Someone", "phone": "0911" });
    let customer = id(&t.post("/parties/customers", &t.owner, customer).await);
    let lines = |of: &[(i64, i64)]| -> Value {
        let line = |(product, qty): &(i64, i64)| json!({ "product_id": product, "qty": qty });
        of.iter().map(line).collect()
    };
    let order = |of: &[(i64, i64)]| json!({ "customer_id": customer, "lines": lines(of) });
    let sale = |of: &[(i64, i64)], order: Option<i64>, seen: i64| {
        let pieces: i64 = of.iter().map(|(_, qty)| qty).sum();
        json!({ "customer_id": customer, "lines": lines(of), "paid_cents": pieces * 10_000,
                "order_id": order, "seen_sales": seen })
    };
    let missed = format!("/customers/{customer}/missed");
    let seen = async || -> Vec<[i64; 4]> {
        let rows = t.get(&missed, &t.till_a).await;
        let row = |row: &Value| {
            ["product_id", "ordered_qty", "sent_qty", "missing_qty"]
                .map(|field| row[field].as_i64().unwrap())
        };
        rows.as_array().unwrap().iter().map(row).collect()
    };

    // Two dozen, ten cups and a bag were ordered. Six pens over a dozen and six cups came.
    let first = order(&[(dozen, 2), (cup, 10), (bag, 1)]);
    let first = id(&t.post("/orders", &t.till_a, first).await);
    assert_eq!(seen().await, [] as [[i64; 4]; 0]);
    let some = sale(&[(dozen, 1), (cup, 6)], Some(first), 0);
    t.post("/sales", &t.till_a, some).await;
    assert_eq!(
        seen().await,
        [[dozen, 2, 1, 1], [cup, 10, 6, 4], [bag, 1, 0, 1]]
    );
    let more = sale(&[(pen, 6), (cup, 1)], Some(first), 1);
    t.post("/sales", &t.till_a, more).await;
    // Half a dozen can only be asked for in pieces.
    assert_eq!(
        seen().await,
        [[pen, 24, 18, 6], [cup, 10, 7, 3], [bag, 1, 0, 1]]
    );
    let shown = t.get(&format!("/orders/{first}"), &t.till_a).await;
    assert_eq!(shown["sales"].as_array().unwrap().len(), 2);
    let line = &shown["lines"][0];
    assert_eq!([&line["sent_pieces"], &line["missing_pieces"]], [18, 6]);
    assert_eq!(line["missing_qty"], Value::Null);
    assert_eq!(shown["lines"][1]["missing_qty"], 3);
    assert_eq!(t.get(&missed, &t.till_b).await, json!([]));

    // Bought or ordered again, in packs or pieces, it is not missed any more.
    t.post("/sales", &t.till_a, sale(&[(bag, 1)], None, 0))
        .await;
    t.post("/sales", &t.till_a, sale(&[(cup, 1)], Some(first), 2))
        .await;
    let again = id(&t.post("/orders", &t.till_a, order(&[(pen, 1)])).await);
    assert_eq!(seen().await, [[cup, 10, 8, 2]]);
    let nothing = json!({ "reason": "typed wrong" });
    t.ok(
        "POST",
        &format!("/orders/{again}/cancel"),
        &t.till_a,
        nothing,
    )
    .await;
    assert_eq!(seen().await.len(), 2);

    // What a dozen is from now on changes nothing about this order.
    let link = format!("/products/{dozen}/link");
    t.ok("PUT", &link, &t.owner, Value::Null).await;
    assert_eq!(seen().await, [[pen, 24, 18, 6], [cup, 10, 8, 2]]);

    // Weeks later the order is too old to be opened, but the rest can be sent or forgotten.
    let path = format!("/orders/{first}");
    t.db.run(&format!(
        "UPDATE orders SET status = 'delivered', business_date = CURRENT_DATE - 40,
                closed_on = CURRENT_DATE - 40 WHERE id = {first}"
    ));
    t.refused("GET", &path, &t.till_a, Value::Null, "not_found")
        .await;
    t.post("/sales", &t.till_a, sale(&[(cup, 1)], Some(first), 3))
        .await;
    assert_eq!(seen().await, [[pen, 24, 18, 6], [cup, 10, 9, 1]]);
    for settled in [true, false] {
        let body = json!({ "settled": settled });
        t.ok("POST", &format!("{path}/settled"), &t.till_a, body)
            .await;
        assert_eq!(seen().await.is_empty(), settled);
    }
}

#[tokio::test]
async fn no_till_waits_for_people_who_ask_for_long_lists() {
    let t = Shops::open().await;
    let pen = t.product("PEN").await;
    let method = id(&t
        .post("/payment-methods", &t.owner, json!({ "name": "Pay A" }))
        .await);
    let bank_days = format!("/bank-days?method_id={method}");
    let one_buyer = format!("/products/{pen}/recent-sales?customer_id=1");
    let lists = [
        "/assorted?q=pen",
        "/products/lately",
        "/cash-days",
        &bank_days,
        "/stock-checks",
        "/sales?from=2020-01-01&q=someone",
        "/receipts?from=2020-01-01&q=someone",
        &one_buyer,
    ];
    let owner = t.login("owner", "owner-password", Some(t.a)).await;
    for path in lists.into_iter().chain(["/copy"]) {
        t.get(path, &owner).await;
    }
    // From here on they take as long as this test likes.
    t.db.run("BEGIN; LOCK TABLE sales, orders, cash_counts, bank_lines, stock_checks");
    let mut asked = tokio::task::JoinSet::new();
    for path in lists {
        let request = Request::builder()
            .uri(path)
            .header("authorization", format!("Bearer {owner}"))
            .body(Body::empty())
            .unwrap();
        asked.spawn(t.app.clone().oneshot(request));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    for path in [&format!("/products/{pen}"), "/products?q=pen", "/copy"] {
        let answer = tokio::time::timeout(Duration::from_secs(3), t.get(path, &t.till_a));
        assert!(answer.await.is_ok(), "{path} waited");
    }
    assert!(asked.try_join_next().is_none(), "a list did not take long");
    t.db.run("COMMIT");
    while let Some(answer) = asked.join_next().await {
        assert_eq!(answer.unwrap().unwrap().status(), StatusCode::OK);
    }
}

impl Shops {
    async fn adjust(&self, shop: i64, product: i64, reason: &str, qty: i64) {
        let change = json!({ "shop_id": shop, "product_id": product, "reason": reason,
                             "qty_change": qty, "unit_cost_cents": 100 });
        self.post("/stock-adjustments", &self.owner, change).await;
    }

    async fn in_stock(&self, shop: i64, product: i64) -> i64 {
        let stock = self
            .get(&format!("/products/{product}/stock"), &self.owner)
            .await;
        let rows = stock.as_array().unwrap().iter();
        let mut here = rows.filter(|row| row["shop_id"] == shop);
        here.next().unwrap()["qty"].as_i64().unwrap()
    }

    async fn counted(&self, till: &str, lines: &[(i64, i64)]) -> Value {
        let lines: Vec<Value> = lines
            .iter()
            .map(|(product, qty)| json!({ "product_id": product, "qty": qty }))
            .collect();
        self.post("/stock-checks", till, json!({ "lines": lines }))
            .await
    }

    /// Every line of the newest check in shop A.
    async fn check_lines(&self) -> Vec<Value> {
        let checks = self.get("/stock-checks", &self.till_a).await;
        checks[0]["lines"].as_array().unwrap().clone()
    }
}

#[tokio::test]
async fn what_was_counted_corrects_the_stock_once_the_owner_agrees() {
    let t = Shops::open().await;
    let [pen, cup, bag] = [
        t.product("PEN").await,
        t.product("CUP").await,
        t.product("BAG").await,
    ];
    let (_, badge) = t.person("May", t.b).await;
    t.adjust(t.a, pen, "opening", 10).await;
    t.adjust(t.a, cup, "opening", 10).await;
    let check = json!({ "badges": [badge], "note": "Top shelf",
        "lines": [{ "product_id": pen, "qty": 7 }, { "product_id": cup, "qty": 12 },
                  { "product_id": bag, "qty": 0 }] });
    let made = t.post("/stock-checks", &t.till_a, check).await;
    assert_eq!(made["differs"], 2);
    let open = "/stock-checks?open=true";
    let checks = t.get(open, &t.owner).await;
    assert_eq!(checks[0]["counted_by"], "May");
    let lines = checks[0]["lines"].as_array().unwrap();
    let seen: Vec<_> = (lines.iter())
        .map(|line| (line["difference_qty"].as_i64(), line["status"].as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            (Some(-3), Some("open")),
            (Some(2), Some("open")),
            (Some(0), Some("same"))
        ]
    );
    assert_eq!(t.get(open, &t.till_b).await, json!([]));
    // Counting alone moves nothing.
    assert_eq!(t.in_stock(t.a, pen).await, 10);

    // A sale after the count does not matter: only the difference is corrected.
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 1 }], "paid_cents": 10_000 });
    t.post("/sales", &t.till_a, sale).await;
    let correct = |line: &Value| format!("/stock-check-lines/{}/correct", line["id"]);
    let agreed = json!({ "came_since_qty": 0, "went_since_qty": 0, "note": "Three are lost" });
    t.refused(
        "POST",
        &correct(&lines[0]),
        &t.till_a,
        agreed.clone(),
        "forbidden",
    )
    .await;
    let answer = t.post(&correct(&lines[0]), &t.owner, agreed.clone()).await;
    assert_eq!(answer["on_hand"], 6);
    t.refused(
        "POST",
        &correct(&lines[0]),
        &t.owner,
        agreed.clone(),
        "not_open",
    )
    .await;
    // The owner says what goods cost that were found.
    let correct_cup = correct(&lines[1]);
    let code = "unit_cost_required";
    t.refused("POST", &correct_cup, &t.owner, agreed.clone(), code)
        .await;
    let mut priced = agreed.clone();
    priced["unit_cost_cents"] = json!(100);
    t.post(&correct_cup, &t.owner, priced).await;
    assert_eq!(t.in_stock(t.a, cup).await, 12);
    let newest = t.get("/stock-adjustments", &t.owner).await[0].clone();
    assert_eq!(newest["unit_cost_cents"], 100);
    assert_eq!(newest["note"], "Three are lost");
    assert_eq!(t.get(open, &t.owner).await, json!([]));
    assert_eq!(t.check_lines().await[0]["status"], "corrected");
    assert_eq!(t.check_lines().await[0]["answered_by"], "owner");
    // What the owner wrote is not for the shop.
    assert_eq!(t.check_lines().await[0]["answer"], Value::Null);
    let answered = t.get("/stock-checks", &t.owner).await[0]["lines"][0].clone();
    assert_eq!(answered["answer"], "Three are lost");

    t.counted(&t.till_a, &[(bag, 1)]).await;
    let bag_line = t.check_lines().await[0].clone();
    // An open one is shown whatever days are asked for.
    let old = format!("{open}&to=2020-01-01");
    assert_eq!(t.get(&old, &t.owner).await.as_array().unwrap().len(), 1);
    let accept = format!("/stock-check-lines/{}/accept", bag_line["id"]);
    let why = json!({ "note": "It is a customer's" });
    t.refused("POST", &accept, &t.till_a, why.clone(), "forbidden")
        .await;
    t.post(&accept, &t.owner, why.clone()).await;
    t.refused("POST", &accept, &t.owner, why.clone(), "not_open")
        .await;
    let none = "/stock-check-lines/999/accept";
    t.refused("POST", none, &t.owner, why, "not_found").await;
    assert_eq!(t.in_stock(t.a, bag).await, 0);
}

#[tokio::test]
async fn a_difference_is_never_corrected_twice() {
    let t = Shops::open().await;
    let pen = t.product("PEN").await;
    t.adjust(t.a, pen, "opening", 10).await;
    let correct = |line: &Value| format!("/stock-check-lines/{}/correct", line["id"]);
    let agreed = json!({ "came_since_qty": 0, "went_since_qty": 0 });

    // Counted again: only the newest count is open.
    t.counted(&t.till_a, &[(pen, 7)]).await;
    let first = t.check_lines().await[0].clone();
    t.counted(&t.till_a, &[(pen, 8)]).await;
    let second = t.check_lines().await[0].clone();
    t.refused(
        "POST",
        &correct(&first),
        &t.owner,
        agreed.clone(),
        "not_open",
    )
    .await;
    // Counted until it fits, the difference still waits for the owner.
    let made = t.counted(&t.till_a, &[(pen, 10)]).await;
    assert_eq!(made["differs"], 1);
    let third = t.check_lines().await[0].clone();
    assert_eq!(third["difference_qty"], 0);
    assert_eq!(third["earlier_difference_qty"], -3);
    let code = "nothing_to_correct";
    t.refused("POST", &correct(&third), &t.owner, agreed.clone(), code)
        .await;
    let accept = format!("/stock-check-lines/{}/accept", third["id"]);
    t.post(
        &accept,
        &t.owner,
        json!({ "note": "Counted wrong at first" }),
    )
    .await;
    t.counted(&t.till_a, &[(pen, 8)]).await;
    let last = t.check_lines().await[0].clone();
    assert_eq!(last["earlier_difference_qty"], Value::Null);
    // Corrected by hand meanwhile.
    t.adjust(t.a, pen, "count", -2).await;
    t.refused(
        "POST",
        &correct(&second),
        &t.owner,
        agreed.clone(),
        "not_open",
    )
    .await;
    t.refused(
        "POST",
        &correct(&last),
        &t.owner,
        agreed.clone(),
        "not_open",
    )
    .await;
    assert_eq!(t.in_stock(t.a, pen).await, 8);

    // A purchase that is entered after its goods were counted explains the difference.
    t.counted(&t.till_a, &[(pen, 13)]).await;
    let supplier = t.party("suppliers", "Supplier").await;
    let purchase = json!({ "supplier_id": supplier,
        "lines": [{ "product_id": pen, "qty": 5, "unit_price_cents": 100 }] });
    t.post("/purchases", &t.till_a, purchase).await;
    let line = t.check_lines().await[0].clone();
    assert_eq!(line["came_since_qty"], 5);
    t.refused("POST", &correct(&line), &t.owner, agreed, "goods_moved")
        .await;
    let accept = format!("/stock-check-lines/{}/accept", line["id"]);
    t.post(&accept, &t.owner, json!({ "note": "Entered later" }))
        .await;
    assert_eq!(t.in_stock(t.a, pen).await, 13);

    // Both corrections at once make one.
    t.counted(&t.till_a, &[(pen, 10)]).await;
    let line = correct(&t.check_lines().await[0]);
    let (one, two) = (new_key(), new_key());
    let agreed = json!({ "came_since_qty": 0, "went_since_qty": 0 });
    let (one, two) = tokio::join!(
        t.send("POST", &line, &t.owner, &one, agreed.clone()),
        t.send("POST", &line, &t.owner, &two, agreed),
    );
    assert_ne!(one.0.is_success(), two.0.is_success());
    assert_eq!(t.in_stock(t.a, pen).await, 10);
}

#[tokio::test]
async fn boxes_and_pieces_are_counted_as_one_stock() {
    let t = Shops::open().await;
    let piece = t.product("PEN").await;
    let dozen = t.product("PEN12").await;
    t.counted(&t.till_a, &[(dozen, 1), (piece, 1)]).await;
    let link = json!({ "base_product_id": piece, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    // They were counted as two stocks, and now they are one.
    let status = |line: &Value| line["status"] == "overtaken";
    assert!(t.check_lines().await.iter().all(status));
    t.adjust(t.a, piece, "opening", 30).await;
    t.counted(&t.till_a, &[(dozen, 2), (piece, 5)]).await;
    let lines = t.check_lines().await;
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["product_id"], piece);
    assert_eq!(lines[0]["counted_qty"], 29);
    assert_eq!(lines[0]["difference_qty"], -1);
    for (wrong, code) in [
        (json!({ "lines": [] }), "invalid_request"),
        (
            json!({ "lines": [{ "product_id": piece, "qty": -1 }] }),
            "invalid_quantity",
        ),
        (
            json!({ "lines": [{ "product_id": piece, "qty": 1 }], "badges": ["old"] }),
            "unknown_badge",
        ),
    ] {
        t.refused("POST", "/stock-checks", &t.till_a, wrong, code)
            .await;
    }
}

/// Goods can be on the shelf before the books know them. Once the books do, the difference
/// that was found is explained, and the owner sees it.
#[tokio::test]
async fn returns_and_broken_goods_can_explain_a_difference() {
    let t = Shops::open().await;
    let pen = t.product("PEN").await;
    t.adjust(t.a, pen, "opening", 10).await;
    let sale = json!({ "lines": [{ "product_id": pen, "qty": 5 }], "paid_cents": 50_000 });
    let sale = id(&t.post("/sales", &t.till_a, sale).await);
    let shown = t.get(&format!("/sales/{sale}"), &t.till_a).await;
    let sold = shown["lines"][0]["id"].clone();
    let back = |qty: i64, broken: bool| {
        json!({ "sale_id": sale,
                "lines": [{ "sale_line_id": sold, "qty": qty, "broken": broken }] })
    };
    // Three come back as broken and are put on the shelf all the same.
    t.post("/returns", &t.till_a, back(3, true)).await;
    t.counted(&t.till_a, &[(pen, 8)]).await;
    let since = async || {
        let line = t.check_lines().await[0].clone();
        assert_eq!(line["difference_qty"], 3);
        [
            line["came_since_qty"].clone(),
            line["went_since_qty"].clone(),
        ]
    };
    assert_eq!(since().await, [0, 0]);
    let waiting = t.get("/broken", &t.till_a).await[0]["id"].clone();
    let good = json!({ "qty": 3, "outcome": "good", "note": "Nothing wrong" });
    let checker = t.staff("checker", t.a, &["can_check_broken"]).await;
    t.post(&format!("/broken/{waiting}/check"), &checker, good)
        .await;
    assert_eq!(since().await, [3, 0]);
    let ledger = t.get(&format!("/products/{pen}/ledger"), &t.owner).await;
    let newest = &ledger["moves"][0];
    assert_eq!(
        (&newest["kind"], &newest["qty"]),
        (&json!("count"), &json!(3))
    );
    assert_eq!(newest["cause"], "not_broken");
    assert_eq!(newest["note"], "Nothing wrong");
    // The rest of the sale never happened.
    t.post("/returns", &t.till_a, back(2, false)).await;
    assert_eq!(since().await, [5, 0]);
    let line = t.check_lines().await[0]["id"].clone();
    let old = json!({ "came_since_qty": 0, "went_since_qty": 0, "unit_cost_cents": 100 });
    let correct = format!("/stock-check-lines/{line}/correct");
    t.refused("POST", &correct, &t.owner, old, "goods_moved")
        .await;
    assert_eq!(t.in_stock(t.a, pen).await, 10);
}

#[tokio::test]
async fn whoever_chooses_an_assortment_sees_what_is_here_and_sells() {
    let t = Shops::open().await;
    let customer = t.party("customers", "Customer").await;
    let supplier = t.party("suppliers", "Supplier").await;
    let mut goods = Vec::new();
    for code in ["STAR1", "STAR2", "STAR3", "STAR4", "MOON1"] {
        goods.push(t.product(code).await);
    }
    let [slow, best, dozen, gone, other] = goods[..] else {
        panic!("five products")
    };
    // The third is a dozen of the second.
    let link = json!({ "base_product_id": best, "units": 12 });
    t.ok("PUT", &format!("/products/{dozen}/link"), &t.owner, link)
        .await;
    let lines: Vec<Value> = [(slow, 5), (best, 40), (other, 9)]
        .map(|(id, qty)| json!({ "product_id": id, "qty": qty, "unit_price_cents": 5_000 }))
        .into();
    let owner = t.login("owner", "owner-password", Some(t.a)).await;
    t.post(
        "/purchases",
        &owner,
        json!({ "supplier_id": supplier, "lines": lines }),
    )
    .await;
    let sell = |customer: Option<i64>, product: i64, qty: i64| {
        json!({ "customer_id": customer, "paid_cents": qty * 10_000,
                "lines": [{ "product_id": product, "qty": qty }] })
    };
    t.post("/sales", &t.till_a, sell(Some(customer), best, 3))
        .await;
    t.post("/sales", &t.till_a, sell(Some(customer), best, 2))
        .await;
    let undone = id(&t.post("/sales", &t.till_a, sell(None, slow, 4)).await);
    let voucher = t.get(&format!("/sales/{undone}"), &t.till_a).await;
    let line = &voucher["lines"][0];
    t.post(
        "/returns",
        &t.till_a,
        json!({ "sale_id": undone,
                "lines": [{ "sale_line_id": line["id"], "qty": 4, "seen_returned_qty": 0 }] }),
    )
    .await;

    let path = format!("/assorted?q=star&customer_id={customer}");
    let told = t.get(&path, &t.till_a).await;
    let today = t.get("/me", &t.till_a).await["today"].clone();
    let shown: Vec<Value> = told["products"].as_array().unwrap().clone();
    let ids: Vec<i64> = shown.iter().map(id).collect();
    assert_eq!(ids, [best, slow, dozen], "{told}");
    assert!(!ids.contains(&gone));
    assert_eq!(shown[0]["left_qty"], 35);
    assert_eq!(shown[0]["last_bought"], today);
    assert_eq!(shown[0]["last_bought_qty"], 2);
    // What came back counts for nothing, and the dozens are as many as the pieces make.
    assert_eq!(
        [&shown[1]["left_qty"], &shown[1]["sells"]],
        [&json!(5), &json!(false)]
    );
    assert_eq!(shown[1]["last_bought"], Value::Null);
    assert_eq!(shown[2]["left_qty"], 2);
    // Only somebody who sees totals is told how many were sold.
    assert_eq!(shown[0].get("sold_qty"), None);
    let seller = t.staff("chief", t.a, &["can_see_totals"]).await;
    assert_eq!(
        t.get(&path, &seller).await["products"][0]["sold_qty"],
        json!(5)
    );
    assert_eq!(
        t.get(&path, &t.till_b).await["products"],
        json!([]),
        "nothing is in the other shop"
    );
    t.refused(
        "GET",
        "/assorted?q=%20",
        &t.till_a,
        Value::Null,
        "words_required",
    )
    .await;

    // What sells lately, by how often, without what came back whole. Only the names.
    let lately = t.get("/products/lately", &t.till_a).await;
    let names = json!([{ "code": "STAR2", "name": lately[0]["name"] }]);
    assert_eq!(lately, names);
    assert_eq!(t.get("/products/lately", &t.till_b).await, json!([]));

    // The last time may be longer ago than the vouchers that this person can open.
    let before: String = today.as_str().unwrap().into();
    (t.db).run("UPDATE sales SET business_date = business_date - 50");
    let old = t.get(&path, &seller).await["products"][0].clone();
    assert!(
        old["last_bought"].as_str().unwrap() < before.as_str(),
        "{old}"
    );
    assert_eq!(old["last_bought_qty"], 2);

    // Nobody goes through all customers with it. Without a customer it tells of no voucher.
    let mut refused = 0;
    for _ in 0..40 {
        let (status, _) = t.send("GET", &path, &t.till_a, "", Value::Null).await;
        refused += i64::from(status == StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(refused, 11, "29 more are allowed after the first");
    t.get("/assorted?q=star", &t.till_a).await;
}

#[tokio::test]
async fn leaving_immediately_does_not_end_a_shift_or_ask_for_permission() {
    let t = Shops::open().await;
    let (_, badge) = t.person("May", t.a).await;
    t.always_working(t.b).await;
    assert_eq!(
        t.post(SCAN, &t.till_b, come(&badge)).await["status"],
        "came"
    );
    assert_eq!(
        t.post(SCAN, &t.till_a, come(&badge)).await["status"],
        "already_here"
    );
    let key = new_key();
    let (status, answer) = t.send("POST", SCAN, &t.till_b, &key, leave(&badge)).await;
    assert_eq!(answer["error"], "too_soon", "{status} {answer}");
    assert_eq!(status, StatusCode::CONFLICT);
    for till in [&t.till_a, &t.till_b] {
        t.refused(
            "POST",
            "/attendance/look",
            till,
            json!({"badge":badge}),
            "too_soon",
        )
        .await;
        t.refused("POST", SCAN, till, leave(&badge), "too_soon")
            .await;
    }
    assert_eq!(t.get("/attendance/waiting", &t.owner).await, json!([]));
    assert_eq!(
        t.db.query(
            "SELECT left_at IS NULL AND asked_at IS NULL AND came_at IS NOT NULL FROM attendance",
            |r| r.get::<_, bool>(0)
        ),
        [true]
    );
    assert_eq!(
        t.db.query("SELECT count(*) FROM attendance_events", |r| r
            .get::<_, i64>(0)),
        [1]
    );
    assert_eq!(
        t.db.query(
            "SELECT count(*) FROM activity WHERE kind='attendance'",
            |r| r.get::<_, i64>(0)
        ),
        [1]
    );
    t.shift_underway();
    let (status, answer) = t.send("POST", SCAN, &t.till_a, &key, leave(&badge)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["status"], "left");
    assert_eq!(
        t.db.query("SELECT count(*) FROM attendance_events", |r| r
            .get::<_, i64>(0)),
        [2]
    );
}

#[tokio::test]
async fn another_shop_can_send_goods_without_a_transfer_voucher() {
    let t = Shops::open().await;
    let (_, badge) = t.person("Courier", t.b).await;
    let path = "/arrivals";
    let body = json!({"between_shops":true,"badge":badge,"photo":"box.jpg","note":"Two boxes"});
    let key = new_key();
    let saved = t.send("POST", path, &t.till_a, &key, body.clone()).await;
    assert_eq!(saved.0, StatusCode::OK, "{saved:?}");
    assert_eq!(
        t.send("POST", path, &t.till_a, &key, body.clone()).await,
        saved
    );
    let mut changed = body.clone();
    changed["note"] = json!("Three boxes");
    assert_eq!(
        t.send("POST", path, &t.till_a, &key, changed).await.1["error"],
        "idempotency_key_reused"
    );
    for (field, value) in [
        ("supplier_id", json!(1)),
        ("supplier_name", json!("Other")),
        ("transfer_id", json!(1)),
    ] {
        let mut mixed = body.clone();
        mixed[field] = value;
        t.refused("POST", path, &t.till_a, mixed, "one_source")
            .await;
    }
    t.refused(
        "POST",
        path,
        &t.till_a,
        json!({"between_shops":false,"badge":badge}),
        "one_source",
    )
    .await;
    for invalid in [
        json!({"between_shops":true}),
        json!({"between_shops":true,"badge":"missing"}),
    ] {
        t.refused("POST", path, &t.till_a, invalid, "unknown_badge")
            .await;
    }
    let arrival = id(&saved.1);
    let open = "/arrivals?open=true";
    let rows = t.get(path, &t.till_a).await;
    assert_eq!(rows[0]["status"], "done");
    assert_eq!(t.get(open, &t.till_a).await, json!([]));
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let row = &rows[0];
    assert_eq!(row["id"], arrival);
    assert_eq!(row["between_shops"], true);
    assert_eq!(row["brought_by"], "Courier");
    assert_eq!(row["note"], body["note"]);
    assert_eq!(row["photo"], body["photo"]);
    for field in [
        "supplier",
        "supplier_id",
        "transfer_id",
        "transfer",
        "from_shop",
        "purchase_id",
    ] {
        assert_eq!(row[field], Value::Null);
    }
    assert_eq!(t.get(path, &t.till_b).await, json!([]));
    let empty = |table: &str| {
        t.db.query(&format!("SELECT 1 FROM {table}"), |_| ())
            .is_empty()
    };
    for table in [
        "suppliers",
        "purchases",
        "transfers",
        "stock",
        "stock_moves",
        "known_costs",
    ] {
        assert!(empty(table), "{table}");
    }
    let supplier = t.party("suppliers", "Supplier").await;
    let pen = t.product("PEN").await;
    let mut purchase = json!({"supplier_id":supplier,"lines":[{"product_id":pen,"qty":1,"unit_price_cents":100}],"arrival_id":arrival});
    t.refused(
        "POST",
        "/purchases",
        &t.till_a,
        purchase.clone(),
        "not_open",
    )
    .await;
    for table in ["purchases", "stock_moves", "known_costs"] {
        assert!(empty(table), "{table}");
    }
    purchase["arrival_id"] = Value::Null;
    let bought = id(&t.post("/purchases", &t.till_a, purchase).await);
    for link in [json!(bought), Value::Null] {
        t.refused(
            "PUT",
            &format!("/arrivals/{arrival}/purchase"),
            &t.till_a,
            json!({"purchase_id":link}),
            "not_open",
        )
        .await;
    }
    let cancel = format!("/arrivals/{arrival}/cancel");
    t.refused(
        "POST",
        &cancel,
        &t.till_a,
        json!({"reason":" "}),
        "reason_required",
    )
    .await;
    let reason = json!({"reason":"Duplicate"});
    t.post(&cancel, &t.till_a, reason.clone()).await;
    t.refused("POST", &cancel, &t.till_a, reason, "not_open")
        .await;
    assert_eq!(t.send("POST", path, &t.till_a, &key, body).await, saved);
    assert_eq!(t.get(open, &t.till_a).await, json!([]));
    assert_eq!(t.statuses(path, &t.till_a).await, ["cancelled"]);
    assert_eq!(
        t.get(path, &t.till_a).await[0]["cancelled_reason"],
        "Duplicate"
    );
}

#[tokio::test]
async fn signing_in_with_a_badge_needs_the_owner_and_a_photo() {
    let t = Shops::open().await;
    let (person, badge) = t.person("Person A", t.b).await;
    let begin = "/badge-login/begin";
    let scan = json!({"badge":badge});
    t.refused("POST", begin, "", scan.clone(), "wrong_login")
        .await;
    let mut staff = t.get("/staff", &t.owner).await[0].take();
    let user = staff["id"].take();
    staff.as_object_mut().unwrap().remove("id");
    staff.as_object_mut().unwrap().remove("username");
    staff["user_id"] = user.clone();
    staff["badge_person_id"] = json!(person);
    t.refused("PUT", "/staff", &t.owner, staff.clone(), "check_badge")
        .await;
    staff["badge_person_version"] = t.get("/people", &t.owner).await[0]["version"].clone();
    t.refused("PUT", "/staff", &t.till_b, staff.clone(), "forbidden")
        .await;
    t.ok("PUT", "/staff", &t.owner, staff.clone()).await;
    assert_eq!(
        t.get("/staff", &t.owner).await[0]["badge_person_id"],
        person
    );
    let answer = t.post(begin, "", scan.clone()).await;
    assert!(answer["left"].is_boolean());
    assert!(answer["token"].is_null());
    let verify = "/badge-login/verify";
    let photos = json!({"challenge":answer["challenge"],"front":"0102","turned":"0102"});
    for _ in 0..2 {
        t.refused("POST", verify, "", photos.clone(), "wrong_login")
            .await;
    }
    t.db.run(&format!(
        "INSERT INTO sessions(token_hash,user_id,shop_id,expires_at,badge_id)
        VALUES ('example', {user}, {}, 4000000000, (SELECT id FROM user_badges))",
        t.a
    ));
    let replacement = t
        .post(&format!("/people/{person}/badge"), &t.owner, Value::Null)
        .await;
    for card in [scan, replacement] {
        t.refused("POST", begin, "", card, "wrong_login").await;
    }
    assert!(t.get("/staff", &t.owner).await[0]["badge_person_id"].is_null());
    assert!(
        t.db.query("SELECT 1 FROM sessions WHERE badge_id IS NOT NULL", |_| ())
            .is_empty()
    );
    assert_eq!(t.get("/me", &t.till_a).await["user_id"], user);
    t.refused("PUT", "/staff", &t.owner, staff, "check_badge")
        .await;
}

#[tokio::test]
async fn unreadable_photos_are_counted_and_an_account_with_a_badge_can_be_switched_off() {
    let t = Shops::open().await;
    let (person, badge) = t.person("Person A", t.b).await;
    let mut staff = t.get("/staff", &t.owner).await[0].take();
    let user = staff["id"].take();
    staff.as_object_mut().unwrap().remove("id");
    staff.as_object_mut().unwrap().remove("username");
    staff["user_id"] = user;
    staff["badge_person_id"] = json!(person);
    staff["badge_person_version"] = t.get("/people", &t.owner).await[0]["version"].clone();
    t.ok("PUT", "/staff", &t.owner, staff.clone()).await;

    // Scanning the good card again before each try must not start the count anew.
    for error in ["wrong_login"; 5].into_iter().chain(["try_again_later"]) {
        let scan = json!({"badge":badge});
        let answer = t.post("/badge-login/begin", "", scan).await;
        let photos = json!({"challenge":answer["challenge"],"front":"0102","turned":"0103"});
        t.refused("POST", "/badge-login/verify", "", photos, error)
            .await;
    }

    // The app sends the account back as it got it, with its badge.
    staff["version"] = t.get("/staff", &t.owner).await[0]["version"].clone();
    staff["active"] = json!(false);
    t.ok("PUT", "/staff", &t.owner, staff).await;
    let staff = t.get("/staff", &t.owner).await[0].take();
    assert_eq!(staff["active"], false);
    assert!(staff["badge_person_id"].is_null());
    t.refused("GET", "/me", &t.till_a, Value::Null, "unauthorized")
        .await;
}

#[tokio::test]
async fn a_card_and_one_photo_sign_in_also_in_the_dark_and_from_an_older_app() {
    let t = Shops::open().await;
    let (person, badge) = t.person("Person A", t.b).await;
    let version = t.get("/people", &t.owner).await[0]["version"].clone();
    let link = json!({"badge_person_id": person, "badge_person_version": version});
    t.ok("PUT", "/staff", &t.owner, account(&t, link).await)
        .await;
    let mut dark = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut dark)
        .encode_image(&image::RgbImage::new(320, 240))
        .unwrap();
    let dark = hex::encode(dark);
    // The same picture twice, as from a covered camera. The last one is from an older app.
    for more in [json!({}), json!({}), json!({"turned": "0102"})] {
        let begun = t
            .post("/badge-login/begin", "", json!({ "badge": badge }))
            .await;
        assert_eq!(begun["left"], true);
        let mut photo = json!({"challenge": begun["challenge"], "front": dark});
        let fields = photo.as_object_mut().unwrap();
        fields.extend(more.as_object().unwrap().clone());
        let verify = "/badge-login/verify";
        let session = t.post(verify, "", photo.clone()).await;
        let token = session["token"].as_str().unwrap();
        assert_eq!(t.get("/me", token).await["owner"], false);
        // Whoever heard the request cannot use it again.
        t.refused("POST", verify, "", photo, "wrong_login").await;
    }
    let kept = "SELECT 1 FROM photo_links WHERE kind = 'sign_in' AND removed_at IS NULL";
    assert_eq!(t.db.query(kept, |_| ()).len(), 3);
}

/// The account of the first till with other values, as an app sends it.
async fn account(t: &Shops, change: Value) -> Value {
    let mut staff = t.get("/staff", &t.owner).await[0].take();
    let fields = staff.as_object_mut().unwrap();
    let id = fields.remove("id").unwrap();
    fields.insert("user_id".into(), id);
    for field in ["username", "badges", "badge_person_id"] {
        fields.remove(field);
    }
    fields.extend(change.as_object().unwrap().clone());
    staff
}

#[tokio::test]
async fn several_workers_sign_in_to_one_account_each_with_their_own_card() {
    let t = Shops::open().await;
    let mut cards = Vec::new();
    for name in ["Person A", "Person B", "Person C"] {
        cards.push(t.person(name, t.b).await);
    }
    let person = |n: usize| cards[n].0;
    let people = t.get("/people", &t.owner).await;
    let version = |id: i64| {
        let mut people = people.as_array().unwrap().iter();
        people.find(|one| one["id"] == id).unwrap()["version"].clone()
    };
    let new = |id: i64| json!({ "person_id": id, "version": version(id) });
    let only = |ids: &[i64]| -> Value { ids.iter().map(|id| json!({ "person_id": id })).collect() };
    let opens = async |n: usize| {
        let (status, _) = t
            .send(
                "POST",
                "/badge-login/begin",
                "",
                "",
                json!({ "badge": cards[n].1 }),
            )
            .await;
        status == 200
    };
    let signed_in = || {
        t.db.query(
            "SELECT b.person_id FROM sessions s JOIN user_badges b ON b.id = s.badge_id ORDER BY 1",
            |row| row.get::<_, i64>(0),
        )
    };
    let sign_in = |person: i64| {
        t.db.run(&format!(
            "INSERT INTO sessions (token_hash, user_id, shop_id, expires_at, badge_id)
             SELECT 'card ' || id, user_id, {}, 4000000000, id FROM user_badges WHERE person_id = {person}",
            t.a
        ));
    };

    // Nobody is taken on without what the owner saw of them, and then nobody at all.
    let wrong = json!([new(person(0)), { "person_id": person(1) }]);
    let staff = account(&t, json!({ "badges": wrong })).await;
    t.refused("PUT", "/staff", &t.owner, staff, "check_badge")
        .await;
    assert!(!opens(0).await);
    let both = json!([new(person(0)), new(person(1)), new(person(1))]);
    let staff = account(&t, json!({ "badges": both })).await;
    t.ok("PUT", "/staff", &t.owner, staff.clone()).await;
    // The same once more, after a lost answer.
    t.ok("PUT", "/staff", &t.owner, staff).await;
    let shown = t.get("/staff", &t.owner).await[0].take();
    assert_eq!(shown["badges"], only(&[person(0), person(1)]));
    assert_eq!(shown["badge_person_id"], person(0));
    assert_eq!(
        [opens(0).await, opens(1).await, opens(2).await],
        [true, true, false]
    );
    let line = t.get("/activity?kind=account_change", &t.owner).await[0].take();
    let names = [0, 1].map(|n| format!("Person {} ({})", ["A", "B"][n], person(n)));
    assert_eq!(line["detail"]["changes"]["badges"], json!([null, names]));

    // Another account cannot take one of them, also not beside a good one.
    let other = t.get("/staff", &t.owner).await[1].take();
    let mut taken = account(&t, json!({ "badges": [new(person(2)), new(person(1))] })).await;
    for (from, to) in [
        ("id", "user_id"),
        ("version", "version"),
        ("shop_ids", "shop_ids"),
    ] {
        taken[to] = other[from].clone();
    }
    t.refused("PUT", "/staff", &t.owner, taken, "already_exists")
        .await;
    assert!(!opens(2).await);

    // Without the field everybody stays. Who stays needs no version, also after a change of theirs.
    t.db.run("UPDATE people SET version = version + 1");
    let staff = account(&t, json!({ "can_sell": false })).await;
    t.ok("PUT", "/staff", &t.owner, staff).await;
    sign_in(person(0));
    sign_in(person(1));
    let staff = account(&t, json!({ "badges": only(&[person(1)]) })).await;
    t.ok("PUT", "/staff", &t.owner, staff).await;
    assert_eq!(
        signed_in(),
        [person(1)],
        "only the one taken off is signed out"
    );
    assert_eq!([opens(0).await, opens(1).await], [false, true]);

    // A new card for one of them ends the old one's, and an owner who had seen both is told.
    let of = |n: usize| {
        let sql = format!("SELECT version FROM people WHERE id = {}", person(n));
        let version = t.db.query(&sql, |row| row.get::<_, i64>(0))[0];
        json!({ "person_id": person(n), "version": version })
    };
    let staff = account(&t, json!({ "badges": [{ "person_id": person(1) }, of(0)] })).await;
    t.ok("PUT", "/staff", &t.owner, staff).await;
    sign_in(person(0));
    let seen = account(&t, json!({ "badges": only(&[person(0), person(1)]) })).await;
    let new_card = format!("/people/{}/badge", person(1));
    t.post(&new_card, &t.owner, Value::Null).await;
    assert_eq!(signed_in(), [person(0)]);
    t.refused("PUT", "/staff", &t.owner, seen, "check_badge")
        .await;
    let seen = account(&t, json!({})).await;
    let gone = json!({ "badges": [{ "person_id": person(0) }, of(2)] });
    let staff = account(&t, gone).await;
    t.ok("PUT", "/staff", &t.owner, staff).await;
    let mut stale = seen;
    stale["badges"] = json!([]);
    t.refused("PUT", "/staff", &t.owner, stale, "changed_since")
        .await;

    // An app that knows one card changes only the first.
    let first = json!({ "badge_person_id": person(2), "badge_person_version": of(2)["version"] });
    let staff = account(&t, first).await;
    t.ok("PUT", "/staff", &t.owner, staff).await;
    let badges = async || t.get("/staff", &t.owner).await[0]["badges"].take();
    assert_eq!(badges().await, only(&[person(2)]));
    let staff = account(&t, json!({ "badges": [{ "person_id": person(2) }, of(0)] })).await;
    t.ok("PUT", "/staff", &t.owner, staff).await;
    let old = json!({ "badge_person_id": person(1), "badge_person_version": of(1)["version"] });
    let staff = account(&t, old).await;
    t.ok("PUT", "/staff", &t.owner, staff).await;
    assert_eq!(
        badges().await,
        only(&[person(1), person(0)]),
        "in its place"
    );
    let zero = account(&t, json!({ "badge_person_id": 0 })).await;
    t.ok("PUT", "/staff", &t.owner, zero.clone()).await;
    assert_eq!(badges().await, only(&[person(0)]));
    t.refused("PUT", "/staff", &t.owner, zero, "changed_since")
        .await;
    assert_eq!(badges().await, only(&[person(0)]));

    let staff = account(&t, json!({ "active": false, "badges": [of(2)] })).await;
    t.ok("PUT", "/staff", &t.owner, staff).await;
    assert_eq!(badges().await, json!([]));
}
