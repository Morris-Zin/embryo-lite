//! A phone may have missed the answer as well as the first attempt.
mod common;
use common::Database;
use common::lab::{Ask, CLERK, OWNER_IN, PHONE, Setup, World, id, send};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn post(path: &str, body: Value) -> Ask {
    Ask {
        name: "entry",
        who: 0,
        method: "POST",
        path: path.to_owned(),
        body,
    }
}

#[tokio::test]
async fn two_phones_and_a_lost_answer() {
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
            json!({"name":"Shop A","code":"A","history_days":7}),
        )
        .await);
    let customer = id(&setup
        .ok(
            &owner,
            "POST",
            "/parties/customers",
            json!({"name":"Customer","phone":"0912345678"}),
        )
        .await);
    let first = setup.phone(&owner, shop, "door").await;
    let second = first.clone();
    let office = setup.login("owner", Some(shop)).await;
    let at = now() - 86400;
    let late = json!({"at":at,"clock_sure":true,"shop_id":shop});
    for (path, table, mut body) in [
        (
            "/expenses",
            "expenses",
            json!({"category":"Tea","amount_cents":300}),
        ),
        ("/arrivals", "arrivals", json!({"supplier_name":"Source"})),
        (
            "/owed-goods",
            "owed_goods",
            json!({"customer_id":customer,"note":"Two chairs"}),
        ),
    ] {
        body["late"] = late.clone();
        let mut ask = post(path, body);
        let count = |table: &str| {
            db.query(&format!("SELECT count(*) FROM {table}"), |r| {
                r.get::<_, i64>(0)
            })[0]
        };
        let before = count("activity");
        let (a, b) = tokio::join!(
            send(&app, &first, table, &ask),
            send(&app, &second, table, &ask)
        );
        assert!(a.worked(), "{a:?}");
        assert_eq!(a, b);
        assert_eq!(a, send(&app, &first, table, &ask).await);
        ask.body["late"]["at"] = json!(0);
        assert_eq!(a, send(&app, &first, table, &ask).await);
        ask.body.as_object_mut().unwrap().remove("late");
        assert_eq!(a, send(&app, &first, table, &ask).await);
        ask.body["note"] = json!("Different entry");
        assert_eq!(
            send(&app, &first, table, &ask).await.body["error"],
            "idempotency_key_reused"
        );
        assert_eq!(count(table), 1);
        assert_eq!(count("activity"), before + 1);
        let date = db.query(&format!("SELECT business_date::text FROM {table}"), |r| {
            r.get::<_, String>(0)
        });
        assert_eq!(
            date,
            db.query(
                &format!("SELECT (to_timestamp({at}) AT TIME ZONE 'Asia/Yangon')::date::text"),
                |r| r.get::<_, String>(0)
            )
        );
        let rows = setup
            .ok(
                &office,
                "GET",
                &format!("{path}?from={0}&to={0}", date[0]),
                Value::Null,
            )
            .await;
        assert_eq!(rows[0]["late"]["at"], at, "{rows}");
        assert_eq!(rows[0]["late"]["clock_sure"], true);
        if path == "/owed-goods" {
            let mut edit = post(
                &format!("{path}/{}", id(&a.body)),
                json!({"version":rows[0]["version"],"note":"Three chairs","photo":null,"receipt_back":false}),
            );
            edit.method = "PUT";
            let mut competing = edit.clone();
            competing.body["note"] = json!("Four chairs");
            let (x, y) = tokio::join!(
                send(&app, &first, "edit-a", &edit),
                send(&app, &second, "edit-b", &competing)
            );
            assert_ne!(x.worked(), y.worked(), "{x:?} {y:?}");
            let (note, stale) = if x.worked() {
                ("Three chairs", y)
            } else {
                ("Four chairs", x)
            };
            assert_eq!(stale.body["error"], "changed_since");
            assert_eq!(
                db.query("SELECT note,late->>'at' FROM owed_goods", |r| (
                    r.get::<_, String>(0),
                    r.get::<_, String>(1)
                )),
                [(note.to_owned(), at.to_string())]
            );
        }
    }
    // Goods from another shop that came while the line was down.
    let person = json!({"name":"Driver","shop_id":shop,"joined":"2020-01-01"});
    let person = id(&setup.ok(&owner, "POST", "/people", person).await);
    let badge = format!("/people/{person}/badge");
    let badge = setup.ok(&owner, "POST", &badge, Value::Null).await["badge"].clone();
    let goods = json!({"between_shops":true,"badge":badge,"late":late});
    let goods = setup.ok(&first, "POST", "/arrivals", goods).await;
    assert_eq!(
        db.query(
            &format!("SELECT business_date=(to_timestamp({at}) AT TIME ZONE 'Asia/Yangon')::date AND brought_by={person} FROM arrivals WHERE between_shops AND id={}", id(&goods)),
            |r| r.get::<_, bool>(0)
        ),
        [true]
    );
    assert_eq!(
        db.query(
            "SELECT count(*) FROM activity WHERE kind='expense' AND 'late_expense'=ANY(unusual)",
            |r| r.get::<_, i64>(0)
        ),
        [1]
    );
    for at in [i64::MIN, now() - 7 * 86400 - 1, now() + 3600, i64::MAX] {
        let ask = post(
            "/expenses",
            json!({"category":"Tea","amount_cents":100,"late":{"shop_id":shop,"at":at,"clock_sure":true}}),
        );
        assert_eq!(
            send(&app, &first, "wrong-clock", &ask).await.body["error"],
            "invalid_time"
        );
    }
    let wrong = post(
        "/arrivals",
        json!({"supplier_name":"Source","late":{"shop_id":shop+1,"at":at,"clock_sure":true}}),
    );
    assert!(!send(&app, &first, "wrong-shop", &wrong).await.worked());
}

#[tokio::test]
async fn counting_and_answering_share_a_day() {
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
            json!({"name":"Shop A","code":"A","history_days":7}),
        )
        .await);
    let office = setup.login("owner", Some(shop)).await;
    let phone = setup.phone(&owner, shop, "door").await;
    let at = now() - 86400;
    let date = db
        .query(
            &format!("SELECT (to_timestamp({at}) AT TIME ZONE 'Asia/Yangon')::date::text"),
            |r| r.get::<_, String>(0),
        )
        .pop()
        .unwrap();
    let late = |sure: bool| json!({"shop_id":shop,"clock_sure":sure,"at":at});
    let expense = |sure: bool| {
        post(
            "/expenses",
            json!({"category":"Tea","amount_cents":500,"late":late(sure)}),
        )
    };
    let counted = setup
        .ok(
            &office,
            "POST",
            "/cash-counts",
            json!({"date":date,"counted_cents":0}),
        )
        .await;
    assert_eq!(counted["status"], "closed");
    let waiting = send(&app, &phone, "before", &expense(false)).await;
    assert_eq!(waiting.body["waiting"], true, "{waiting:?}");
    let path = format!("/late-entries/{}/answer", waiting.body["late_entry_id"]);
    let accept = |count: Value| post(&path, json!({"version":1,"allow":true,"count_id":count}));
    let count = counted["counts"][0]["id"].clone();
    assert_eq!(
        send(&app, &owner, "stale", &accept(Value::Null)).await.body["error"],
        "day_changed"
    );
    let after = send(&app, &phone, "after", &expense(true)).await;
    assert_eq!(after.body["waiting"], true);
    let no = format!("/late-entries/{}/answer", after.body["late_entry_id"]);
    let reject = post(&no, json!({"version":1,"allow":false,"reason":"Duplicate"}));
    assert_eq!(send(&app, &phone, "no", &reject).await.status, 403);
    let refused = send(&app, &owner, "no", &reject).await;
    assert!(refused.worked());
    assert_eq!(refused, send(&app, &owner, "no", &reject).await);
    let arrival = setup
        .ok(
            &phone,
            "POST",
            "/arrivals",
            json!({"supplier_name":"Source","late":late(false)}),
        )
        .await;
    assert!(arrival["id"].is_number());
    let review = setup.ok(&owner, "GET", "/late-entries", Value::Null).await;
    assert_eq!(review[0]["count_id"], count);
    assert_eq!(review[0]["entered_by"], "door");
    let day = format!("/cash-day?date={date}");
    assert_eq!(
        setup.ok(&office, "GET", &day, Value::Null).await["status"],
        "closed"
    );
    let yes = accept(count);
    let (one, two) = tokio::join!(
        send(&app, &owner, "one", &yes),
        send(&app, &owner, "two", &yes)
    );
    let (saved, other, key) = if one.worked() {
        (one, two, "one")
    } else {
        (two, one, "two")
    };
    assert!(saved.worked(), "{saved:?}");
    assert_eq!(other.body["error"], "changed_since");
    assert_eq!(saved, send(&app, &owner, key, &yes).await);
    assert_eq!(waiting, send(&app, &phone, "before", &expense(false)).await);
    let changed = setup.ok(&office, "GET", &day, Value::Null).await;
    assert_eq!(changed["status"], "changed");
    assert_eq!(db.query("SELECT count(*) FROM activity WHERE kind='late_entry_answer' AND 'late_expense'=ANY(unusual)",|r|r.get::<_,i64>(0)),[1]);
    assert_eq!(changed["expected_cents"], -500);
    let history = setup
        .ok(&owner, "GET", "/late-entries?answered=true", Value::Null)
        .await;
    assert_eq!(history[0]["reason"], "Duplicate");
    assert_eq!(history[1]["posted_date"], date);
    assert_eq!(history[1]["answered_by"], "owner");
    assert_eq!(
        db.query(
            "SELECT username FROM expenses JOIN users ON users.id=expenses.user_id",
            |r| r.get::<_, String>(0)
        ),
        ["door"]
    );
    assert_eq!(
        db.query("SELECT sum(expenses_cents)::bigint FROM day_totals", |r| {
            r.get::<_, i64>(0)
        }),
        [500]
    );
    assert_eq!(
        db.query(
            "SELECT count(*) FROM activity WHERE kind='late_entry_answer'",
            |r| r.get::<_, i64>(0)
        ),
        [2]
    );

    // The owner can correct a bad clock, but the proposal and its time stay visible.
    let ahead = now() + 120;
    let mut wrong = expense(false);
    wrong.body["late"]["at"] = json!(ahead);
    wrong.body["photos"] = json!([71]);
    let failed = send(&app, &phone, "correct-clock", &wrong).await;
    assert_eq!(failed.body["error"], "unknown_photo");
    db.run(
        "INSERT INTO photos (id,shop_id,user_id,created_at,width,height,bytes,hash)
            SELECT 71,1,id,1,10,8,1,'synthetic' FROM users WHERE username='door'",
    );
    let waiting = send(&app, &phone, "correct-clock", &wrong).await;
    let entry = waiting.body["late_entry_id"].as_i64().unwrap();
    let path = format!("/late-entries/{entry}/answer");
    let mut approve = post(
        &path,
        json!({"version":1,"allow":true,"count_id":counted["counts"][0]["id"],"date":"2000-01-01"}),
    );
    assert_eq!(
        send(&app, &owner, "correct-day", &approve).await.body["error"],
        "invalid_date"
    );
    approve.body["date"] = json!(date);
    let posted = send(&app, &owner, "correct-day", &approve).await;
    assert!(posted.worked(), "{posted:?}");
    assert_eq!(db.query("SELECT e.business_date::text,(late->>'at')::bigint FROM expenses e JOIN photo_links l ON l.of_id=e.id WHERE l.kind='expense' AND photo_id=71",|r|(r.get::<_,String>(0),r.get::<_,i64>(1))),[(date,ahead)]);
    // Each race must have an order. Either the count includes the expense,
    // or the owner has to see it before it can affect the drawer.
    for n in 2..=6 {
        let at = now() - n * 86400;
        let date = db
            .query(
                &format!("SELECT (to_timestamp({at}) AT TIME ZONE 'Asia/Yangon')::date::text"),
                |r| r.get::<_, String>(0),
            )
            .pop()
            .unwrap();
        let count = post("/cash-counts", json!({"date":date,"counted_cents":0}));
        let mut entry = expense(true);
        entry.body["late"]["at"] = json!(at);
        let k = format!("count-{n}");
        let p = format!("entry-{n}");
        let (a, b) = tokio::join!(
            send(&app, &office, &k, &count),
            send(&app, &phone, &p, &entry)
        );
        assert!(a.worked() && b.worked(), "{a:?} {b:?}");
        let expected = if b.body["waiting"] == true { 0 } else { -500 };
        assert_eq!(a.body["expected_cents"], expected);
        assert_eq!(
            db.query(
                &format!("SELECT expected_cents FROM cash_counts WHERE business_date='{date}'"),
                |r| r.get::<_, i64>(0)
            ),
            [expected]
        );
    }
    assert!(embryo_lite::ops::check(&db.address).unwrap().is_empty());
}

#[tokio::test]
async fn a_lost_online_reply_and_a_clock_that_started_again() {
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
            json!({"name":"Shop A","code":"A","history_days":7}),
        )
        .await);
    let customer = id(&setup
        .ok(
            &owner,
            "POST",
            "/parties/customers",
            json!({"name":"Customer","phone":"0912345678"}),
        )
        .await);
    setup.ok(&owner,"POST","/staff",json!({"username":"clerk","password":"long-password","shop_ids":[shop],"can_close_day":true})).await;
    let clerk = setup.login("clerk", Some(shop)).await;
    let phone = setup.phone(&owner, shop, "door").await;
    let late = json!({"at":0,"clock_sure":false,"shop_id":shop});
    let mut tea = post("/expenses", json!({"category":"Tea","amount_cents":110}));
    let saved = send(&app, &phone, "online", &tea).await;
    assert!(saved.worked());
    tea.body["late"] = late.clone();
    assert_eq!(saved, send(&app, &phone, "online", &tea).await);
    tea.body["amount_cents"] = json!(111);
    assert_eq!(
        send(&app, &phone, "online", &tea).await.body["error"],
        "idempotency_key_reused"
    );
    tea.body["amount_cents"] = json!(110);
    tea.body["late"]["shop_id"] = json!(shop + 1);
    assert_eq!(send(&app, &phone, "online", &tea).await.status, 403);
    assert_eq!(
        db.query("SELECT count(*) FROM expenses", |r| r.get::<_, i64>(0)),
        [1]
    );
    assert_eq!(
        setup.ok(&owner, "GET", "/late-entries", Value::Null).await,
        json!([])
    );
    let method = id(&setup
        .ok(&owner, "POST", "/payment-methods", json!({"name":"Wallet"}))
        .await);
    tea.body["method_id"] = json!(method);
    tea.body["late"] = late.clone();
    let waiting = send(&app, &phone, "offline", &tea).await;
    assert_eq!(waiting.body["waiting"], true);
    let screen = setup.ok(&clerk, "GET", "/cash-day", Value::Null).await;
    assert_eq!(screen["has_waiting_expenses"], true);
    assert!(screen.get("waiting_expenses").is_none());
    assert!(screen.get("waiting_expenses_cents").is_none());
    let drawer = format!("/cash-day?shop_id={shop}");
    let totals = setup.ok(&owner, "GET", &drawer, Value::Null).await;
    assert_eq!(totals["waiting_expenses"], 1);
    assert_eq!(totals["waiting_expenses_cents"], 110);
    let cash = post(
        "/expenses",
        json!({"category":"Tea","amount_cents":70,"late":late}),
    );
    let proposal = send(&app, &phone, "cash-wait", &cash).await;
    assert!(proposal.worked());
    for who in [&clerk, &setup.login("owner", Some(shop)).await] {
        let blocked = send(
            &app,
            who,
            "blocked-count",
            &post("/cash-counts", json!({"counted_cents":0})),
        )
        .await;
        assert_eq!(blocked.body["error"], "waiting_for_owner");
    }
    assert_eq!(
        setup.ok(&clerk, "GET", "/cash-day", Value::Null).await,
        screen
    );
    assert!(screen.get("expected_cents").is_none());
    setup
        .ok(
            &owner,
            "POST",
            &format!("/late-entries/{}/answer", proposal.body["late_entry_id"]),
            json!({"version":1,"allow":false,"reason":"Duplicate"}),
        )
        .await;
    // Only the wallet is waiting. It cannot change what is in the drawer.
    let counted = setup
        .ok(&clerk, "POST", "/cash-counts", json!({"counted_cents":0}))
        .await;
    assert_eq!(counted["has_waiting_expenses"], true);
    assert_eq!(counted["counts"].as_array().unwrap().len(), 1);
    let list = setup.ok(&owner, "GET", "/late-entries", Value::Null).await;
    assert_eq!(list[0]["needs_date"], true);
    assert_eq!(list[0]["late"]["at"], 0);
    setup
        .ok(
            &owner,
            "PUT",
            &format!("/payment-methods/{method}"),
            json!({"name":"Wallet","active":false}),
        )
        .await;
    assert_eq!(
        send(
            &app,
            &clerk,
            "disabled",
            &post(
                "/expenses",
                json!({"method_id":method,"category":"Tea","amount_cents":110})
            )
        )
        .await
        .body["error"],
        "unknown_reference"
    );
    let path = format!("/late-entries/{}/answer", id(&list[0]));
    let mut answer = post(
        &path,
        json!({"version":1,"allow":true,"count_id":list[0]["count_id"]}),
    );
    assert_eq!(
        send(&app, &owner, "answer", &answer).await.body["error"],
        "invalid_date"
    );
    answer.body["date"] = list[0]["date"].clone();
    let accepted = send(&app, &owner, "answer", &answer).await;
    assert!(accepted.worked(), "{accepted:?}");
    assert_eq!(
        db.query(
            "SELECT method_id FROM expenses WHERE late IS NOT NULL",
            |r| r.get::<_, i64>(0)
        ),
        [method]
    );
    assert_eq!(
        setup.ok(&clerk, "GET", "/cash-day", Value::Null).await["has_waiting_expenses"],
        false
    );
    let sure = json!({"shop_id":shop,"clock_sure":true,"at":now()-86400});
    let mut disabled = post(
        "/expenses",
        json!({"method_id":987654,"category":"Tea","amount_cents":120,"late":sure}),
    );
    assert_eq!(
        send(&app, &phone, "missing-method", &disabled).await.body["error"],
        "unknown_reference"
    );
    disabled.body["method_id"] = json!(method);
    let pending = send(&app, &phone, "disabled-late", &disabled).await;
    assert_eq!(pending.body["waiting"], true);
    assert_eq!(
        pending,
        send(&app, &phone, "disabled-late", &disabled).await
    );
    assert_eq!(
        db.query("SELECT COUNT(*) FROM expenses", |r| r.get::<_, i64>(0)),
        [2]
    );
    let list = setup.ok(&owner, "GET", "/late-entries", Value::Null).await;
    assert_eq!(list[0]["method_active"], false);
    assert_eq!(list[0]["count_id"], Value::Null);
    let approve = post(
        &format!("/late-entries/{}/answer", id(&list[0])),
        json!({"version":1,"allow":true,"count_id":null}),
    );
    let approved = send(&app, &owner, "approve-disabled", &approve).await;
    assert!(approved.worked(), "{approved:?}");
    assert_eq!(
        approved,
        send(&app, &owner, "approve-disabled", &approve).await
    );
    assert_eq!(
        db.query(
            "SELECT method_id FROM expenses WHERE amount_cents=120",
            |r| r.get::<_, i64>(0)
        ),
        [method]
    );
    for (path, body) in [
        ("/arrivals", json!({"supplier_name":"Source","late":late})),
        (
            "/owed-goods",
            json!({"customer_id":customer,"note":"Chair","late":{"shop_id":shop,"clock_sure":false,"at":i64::MAX}}),
        ),
    ] {
        let row = setup.ok(&phone, "POST", path, body.clone()).await;
        let history = setup
            .ok(&clerk, "GET", &format!("{path}?open=true"), Value::Null)
            .await;
        assert_eq!(history[0]["id"], row["id"]);
        assert_eq!(history[0]["late"]["at"], body["late"]["at"]);
        assert_eq!(history[0]["late"]["clock_sure"], false);
        assert_eq!(
            history[0]["date"],
            db.query(
                &format!(
                    "SELECT (to_timestamp({}) AT TIME ZONE 'Asia/Yangon')::date::text",
                    history[0]["created_at"]
                ),
                |r| r.get::<_, String>(0)
            )[0]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_phone_may_say_that_it_was_earlier() {
    let world = World::open().await;
    world.close();
    let copy = world.copy();
    let late = json!({"at":now() - 86400,"clock_sure":true,"shop_id":2});
    let entries = [
        ("/expenses", json!({"category":"Tea","amount_cents":300})),
        ("/arrivals", json!({"supplier_name":"Source"})),
        ("/owed-goods", json!({"customer_id":1,"note":"Two chairs"})),
    ];
    let before = copy.content();
    for (path, body) in &entries {
        for who in [OWNER_IN[1], CLERK] {
            for sure in [true, false] {
                let mut ask = post(path, body.clone());
                ask.who = who;
                ask.body["late"] = late.clone();
                ask.body["late"]["clock_sure"] = json!(sure);
                let answer = copy.send(&format!("{path}-{who}-{sure}"), &ask).await;
                assert_eq!(answer.status, 403, "{path} by {who}: {answer:?}");
            }
        }
    }
    assert_eq!(before, copy.content());
    for (path, body) in entries {
        let mut ask = post(path, body);
        ask.who = PHONE;
        ask.body["late"] = late.clone();
        assert!(copy.send(path, &ask).await.worked(), "{path}");
    }
}
