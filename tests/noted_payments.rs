//! A payment seen in a shop that does not yet sell here is evidence only.
mod common;

use axum::Router;
use common::Database;
use common::lab::{Answer, Ask, Setup, id, send};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

const PATH: &str = "/noted-payments";

fn request(method: &'static str, path: &str, body: Value) -> Ask {
    Ask {
        name: "payment proof",
        who: 0,
        method,
        path: path.to_owned(),
        body,
    }
}

fn proof(photo: i64, reference: &str) -> Ask {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    request(
        "POST",
        PATH,
        json!({
            "method_id": 2, "amount_cents": 1500, "reference": reference, "photo_id": photo,
            "paid_at": now, "sender": "Sender", "customer_name": "Customer", "note": "Test"
        }),
    )
}

struct Shops {
    app: Router,
    db: Database,
    owner: String,
    a: String,
    b: String,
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
        for (code, shop) in [("A", 1), ("B", 2)] {
            let body =
                json!({"code": code, "name": format!("Shop {code}"), "sell_without_stock": true});
            setup.ok(&owner, "POST", "/shops", body).await;
            let staff = json!({"username": format!("staff-{code}"), "password": "long-password",
                               "shop_ids": [shop], "can_collect_debts": true});
            setup.ok(&owner, "POST", "/staff", staff).await;
        }
        for name in ["Bank A", "Bank B"] {
            setup
                .ok(
                    &owner,
                    "POST",
                    "/payment-methods",
                    json!({"name": name, "active": true}),
                )
                .await;
        }
        let a = setup.login("staff-A", None).await;
        let b = setup.login("staff-B", None).await;
        db.run(
            "INSERT INTO photos (id, shop_id, user_id, created_at, width, height, bytes, hash)
                SELECT n, CASE WHEN n = 9 THEN 2 ELSE 1 END, CASE WHEN n = 9 THEN 3 ELSE 2 END,
                       EXTRACT(EPOCH FROM now())::bigint, 1, 1, 1, n FROM generate_series(1,9) n;
                INSERT INTO photo_files SELECT id, '\\x00', '\\x00' FROM photos",
        );
        Self {
            app,
            db,
            owner,
            a,
            b,
        }
    }

    async fn get(&self, who: &str, path: &str) -> Answer {
        send(&self.app, who, "lookup", &request("GET", path, Value::Null)).await
    }

    fn count(&self, table: &str) -> i64 {
        self.db
            .query(&format!("SELECT COUNT(*) FROM {table}"), |row| row.get(0))[0]
    }

    fn no_money(&self) {
        for table in [
            "sales",
            "sale_lines",
            "receipts",
            "receipt_shares",
            "stock",
            "stock_moves",
            "cash_moves",
            "cash_counts",
            "expenses",
            "day_totals",
            "counters",
        ] {
            assert_eq!(self.count(table), 0, "{table}");
        }
    }
}

#[tokio::test]
async fn proof_and_void_leave_the_books_alone() {
    let s = Shops::open().await;
    let post = proof(1, "  A-001  ");
    let save = || send(&s.app, &s.a, "first", &post);
    let (one, two) = tokio::join!(save(), save());
    assert!(one.worked(), "{one:?}");
    assert_eq!(one, two);
    assert_eq!(s.count("noted_payments"), 1);
    assert_eq!(s.count("photo_links"), 1);
    s.no_money();
    let path = format!("{PATH}/{}", id(&one.body));
    let shown = s.get(&s.a, &path).await;
    assert!(shown.worked(), "{shown:?}");
    for field in [
        "amount_cents",
        "method_id",
        "paid_at",
        "photo_id",
        "sender",
        "customer_name",
        "note",
    ] {
        assert_eq!(shown.body[field], post.body[field], "{field}");
    }
    assert_eq!(shown.body["reference"], "A-001");
    assert_eq!(shown.body["shop_id"], 1);
    assert_eq!(shown.body["user_id"], 2);
    assert!(shown.body.get("request_key").is_none());
    assert_eq!(s.get(&s.b, &path).await.status, 404);
    assert_eq!(s.get(&s.b, "/photos/1").await.status, 404);
    assert_eq!(s.get(&s.b, "/photos/1/small").await.status, 404);
    assert_eq!(s.get(&s.b, "/noted-payments?shop_id=1").await.status, 403);
    assert_eq!(s.get(&s.b, PATH).await.body, json!([]));
    assert_eq!(s.get(&s.owner, PATH).await.body[0]["id"], one.body["id"]);
    assert_eq!(s.get(&s.a, "/photos/1").await.status, 200);
    let detach = request("DELETE", "/photos/1?for=noted_payment&of=1", Value::Null);
    assert_eq!(send(&s.app, &s.owner, "detach", &detach).await.status, 403);
    let mut changed = post.clone();
    changed.body["amount_cents"] = json!(100);
    assert_eq!(
        send(&s.app, &s.a, "first", &changed).await.body["error"],
        "idempotency_key_reused"
    );
    let undo = request(
        "POST",
        &format!("{path}/void"),
        json!({"version":1,"reason":"wrong reference"}),
    );
    assert_eq!(send(&s.app, &s.b, "undo", &undo).await.status, 404);
    let void = send(&s.app, &s.owner, "undo", &undo).await;
    assert!(void.worked(), "{void:?}");
    assert_eq!(send(&s.app, &s.owner, "undo", &undo).await, void);
    assert_eq!(send(&s.app, &s.owner, "again", &undo).await.status, 409);
    assert_eq!(save().await, one);
    let after = s.get(&s.owner, &path).await.body;
    assert_eq!(after["voided"], true);
    assert_eq!(after["void_reason"], "wrong reference");
    assert_eq!(after["voided_by"], 1);
    assert_eq!(s.get(&s.owner, "/photos/1").await.status, 200);
    s.no_money();
}

#[tokio::test]
async fn simultaneous_duplicate_needs_deliberate_review() {
    let s = Shops::open().await;
    let a = proof(1, "X-1");
    let b = proof(9, " X-1 ");
    let (left, right) = tokio::join!(
        send(&s.app, &s.a, "left", &a),
        send(&s.app, &s.b, "right", &b)
    );
    let (winner, loser, mut retry, who) = if left.worked() {
        (left, right, b, &s.b)
    } else {
        (right, left, a, &s.a)
    };
    assert!(winner.worked(), "{winner:?}");
    assert_eq!(loser.status, 409, "{loser:?}");
    assert_eq!(loser.body["error"], "reference_already_noted");
    assert_eq!(s.count("noted_payments"), 1);
    retry.body["reviewed"] = json!(true);
    let reviewed = send(&s.app, who, "review", &retry).await;
    assert!(reviewed.worked(), "{reviewed:?}");
    let mut other = proof(2, "X-1");
    other.body["method_id"] = json!(3);
    assert!(send(&s.app, &s.a, "other", &other).await.worked());
    assert_eq!(s.count("noted_payments"), 3);
    assert_eq!(s.count("noted_payments WHERE reviewed"), 1);
    assert_eq!(s.count("photo_links"), 3);
    s.no_money();
}

#[tokio::test]
async fn first_sale_stops_new_proofs_only_in_that_shop() {
    let s = Shops::open().await;
    let post = proof(1, "A-1");
    let save = || send(&s.app, &s.a, "first", &post);
    let initial = save().await;
    assert!(initial.worked(), "{initial:?}");
    let setup = Setup::new(&s.app, &s.db);
    let item = json!({"code": "PEN", "name": "Pen", "sale_unit": "pcs", "prices": {"1": 1000}});
    let pen = id(&setup.ok(&s.owner, "POST", "/products", item).await);
    let sale = json!({"paid_cents": 1000, "lines": [{"product_id": pen, "qty": 1}]});
    setup.ok(&s.a, "POST", "/sales", sale).await;
    assert_eq!(save().await, initial);
    let mut fresh = proof(2, "A-2");
    fresh.body["reviewed"] = json!(true);
    let refused = send(&s.app, &s.a, "next", &fresh).await;
    assert_eq!(refused.status, 409, "{refused:?}");
    assert_eq!(refused.body["error"], "shop_already_selling");
    let mut in_b = proof(9, "B-1");
    in_b.body["amount_cents"] = json!(123);
    let elsewhere = send(&s.app, &s.b, "other", &in_b).await;
    assert!(elsewhere.worked(), "{elsewhere:?}");
    assert_eq!(s.count("noted_payments"), 2);
    assert_eq!(s.count("photos WHERE id=2 AND waiting"), 1);
    assert_eq!(s.count("sales"), 1);
    assert_eq!(s.count("receipts"), 1);
    assert_eq!(s.count("day_totals"), 1);
}

#[tokio::test]
async fn failed_proofs_leave_no_trace_and_revocation_blocks_replay() {
    let s = Shops::open().await;
    s.db.run(
        "UPDATE payment_methods SET active=false WHERE id=3;
              INSERT INTO payment_methods(name,box) VALUES ('Box',true)",
    );
    let initial = proof(1, "A-1");
    for (field, bad) in [
        ("method_id", json!(1)),
        ("method_id", json!(3)),
        ("method_id", json!(4)),
        ("amount_cents", json!(0)),
        ("amount_cents", json!(-1)),
        ("amount_cents", json!(1_000_000_000_001_i64)),
        ("paid_at", json!(i64::MAX)),
        ("reference", json!("X".repeat(201))),
        ("photo_id", json!(9)),
        ("photo_id", json!(99)),
        ("user_id", json!(1)),
        ("shop_id", json!(2)),
    ] {
        let mut bad_proof = initial.clone();
        bad_proof.body[field] = bad;
        let reply = send(&s.app, &s.a, "first", &bad_proof).await;
        assert!((400..500).contains(&reply.status), "{field} {reply:?}");
    }
    assert_eq!(s.count("noted_payments"), 0);
    assert_eq!(s.count("photo_links"), 0);
    assert_eq!(s.count("requests WHERE key='lab-key-first'"), 0);
    let save = || send(&s.app, &s.a, "first", &initial);
    let answer = save().await;
    assert!(answer.worked(), "{answer:?}");
    s.db.run("UPDATE users SET can_collect_debts=false WHERE id=2");
    assert_eq!(save().await.status, 403);
    assert_eq!(s.get(&s.a, PATH).await.status, 403);
    assert_eq!(s.get(&s.a, "/photos/1").await.status, 404);
    s.no_money();
}

#[tokio::test]
async fn a_proof_waits_for_an_uncommitted_sale_before_deciding() {
    let s = Shops::open().await;
    let setup = Setup::new(&s.app, &s.db);
    let item = json!({"code":"PEN", "name":"Pen", "sale_unit":"pcs", "prices":{"1":1000}});
    let pen = id(&setup.ok(&s.owner, "POST", "/products", item).await);
    // Keep the sale uncommitted after it has taken its shop foreign key.
    s.db.run(
        "SELECT pg_advisory_lock(771,12);
              CREATE FUNCTION hold_first_sale() RETURNS TRIGGER LANGUAGE plpgsql AS $$
              BEGIN PERFORM pg_advisory_xact_lock(771,12); RETURN NULL; END $$;
              CREATE CONSTRAINT TRIGGER wait_for_till AFTER INSERT ON sales
              DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hold_first_sale()",
    );
    let sale = request(
        "POST",
        "/sales",
        json!({"paid_cents":1000, "lines":[{"product_id":pen, "qty":1}]}),
    );
    let at_till = |ask: Ask, key: &'static str| {
        let app = s.app.clone();
        let token = s.a.clone();
        tokio::spawn(async move { send(&app, &token, key, &ask).await })
    };
    let first = at_till(sale, "sale");
    let blocked =
        || s.count("pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock'");
    common::lab::until("the sale to reach commit", || {
        blocked() >= 1 || first.is_finished()
    })
    .await;
    assert!(!first.is_finished());
    let second = at_till(proof(1, "concurrent"), "note");
    common::lab::until("the note to wait", || {
        blocked() >= 2 || second.is_finished()
    })
    .await;
    let waited = !second.is_finished();
    s.db.run("SELECT pg_advisory_unlock(771,12)");
    let receipt = first.await.unwrap();
    let reply = second.await.unwrap();
    assert!(receipt.worked(), "{receipt:?}");
    assert!(waited && reply.status == 409, "{reply:?}");
    assert_eq!(reply.body["error"], "shop_already_selling");
    assert_eq!(s.count("noted_payments"), 0);
    assert_eq!(s.count("photos WHERE id=1 AND waiting"), 1);
}

#[tokio::test]
async fn proof_is_immutable_and_one_photo_cannot_be_used_twice() {
    let s = Shops::open().await;
    let one = proof(1, "one");
    let two = proof(1, "two");
    let (a, b) = tokio::join!(
        send(&s.app, &s.a, "one", &one),
        send(&s.app, &s.a, "two", &two)
    );
    let (saved, refused) = if a.worked() { (a, b) } else { (b, a) };
    assert!(saved.worked(), "{saved:?}");
    assert_eq!(refused.body["error"], "photo_already_noted");
    let key = id(&saved.body);
    let path = format!("/photos?for=noted_payment&of={key}");
    let shown = s.get(&s.owner, &path).await;
    assert_eq!(shown.body[0]["id"], 1);
    assert_eq!(shown.body[0]["may_remove"], false);
    assert_eq!(s.get(&s.b, &path).await.status, 404);
    let attach = request(
        "POST",
        "/arrivals",
        json!({"supplier_name":"A","photos":[1]}),
    );
    assert_eq!(
        send(&s.app, &s.a, "share", &attach).await.body["error"],
        "unknown_photo"
    );
    assert_eq!(s.count("arrivals"), 0);
    assert_eq!(s.count("photo_links"), 1);
    assert_eq!(s.count("activity WHERE kind='noted_payment'"), 1);
    let check = || embryo_lite::ops::check(&s.db.address).unwrap();
    assert!(check().is_empty());
    s.db.run("UPDATE photo_links SET removed_at=1,removed_by=1 WHERE photo_id=1");
    assert!(check().iter().any(|p| p.contains("noted payment")));
    s.no_money();
}

#[tokio::test]
async fn business_day_and_shop_history_apply_to_every_view_of_a_proof() {
    let s = Shops::open().await;
    let phone = Setup::new(&s.app, &s.db).phone(&s.owner, 1, "door").await;
    let mut old = proof(1, "old");
    // The last second of a previous business day. The date in UTC is still the same
    // until this second. One second later is a new day in the shop.
    let offset = 6 * 3600 + 30 * 60;
    let boundary = (old.body["paid_at"].as_i64().unwrap() + offset) / 86400 * 86400 - offset;
    old.body["paid_at"] = json!(boundary - 1);
    let save = || send(&s.app, &phone, "yesterday", &old);
    assert_eq!(save().await.status, 403);
    s.db.run("UPDATE shops SET history_days=3 WHERE id=1");
    let older = save().await;
    assert!(older.worked(), "{older:?}");
    let mut new = proof(2, "new");
    new.body["paid_at"] = json!(boundary);
    let today = send(&s.app, &s.a, "today", &new).await;
    assert!(today.worked(), "{today:?}");
    let path = format!("{PATH}/{}", id(&older.body));
    let old_day = s.get(&s.a, &path).await.body["date"]
        .as_str()
        .unwrap()
        .to_owned();
    let list = format!("{PATH}?from={old_day}&to={old_day}");
    assert_eq!(s.get(&s.a, &list).await.body[0]["id"], older.body["id"]);
    let current = s.get(&s.a, PATH).await.body;
    assert_eq!(current.as_array().unwrap().len(), 1);
    assert_eq!(current[0]["id"], today.body["id"]);
    let page = format!("{PATH}?from={old_day}&before_id={}", id(&today.body));
    assert_eq!(s.get(&s.owner, &page).await.body[0]["id"], older.body["id"]);
    s.db.run("UPDATE shops SET history_days=1 WHERE id=1");
    assert_eq!(s.get(&s.a, &path).await.status, 404);
    assert_eq!(s.get(&s.a, &list).await.body, json!([]));
    assert_eq!(s.get(&s.a, "/photos/1").await.status, 404);
    assert_eq!(s.get(&s.owner, "/photos/1").await.status, 200);
    let recent = "/photos/recent?for=noted_payment";
    assert_eq!(
        s.get(&s.a, recent).await.body["photos"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        s.get(&s.owner, recent).await.body["photos"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    s.no_money();
}

#[tokio::test]
async fn one_owner_can_void_once_after_a_method_is_retired() {
    let s = Shops::open().await;
    for (photo, reference) in [(1, "first"), (2, "second")] {
        let mut note = proof(photo, reference);
        note.body["amount_cents"] = json!(1500 + photo);
        let reply = send(&s.app, &s.a, reference, &note).await;
        assert!(reply.worked(), "{reply:?}");
    }
    s.db.run("UPDATE payment_methods SET active=false WHERE id=2");
    let mut undo = request(
        "POST",
        "/noted-payments/1/void",
        json!({"version":1,"reason":"   "}),
    );
    let bad = send(&s.app, &s.owner, "void", &undo).await;
    assert_eq!(bad.body["error"], "reason_required");
    undo.body["reason"] = json!("wrong picture");
    let (one, two) = tokio::join!(
        send(&s.app, &s.owner, "void", &undo),
        send(&s.app, &s.owner, "other", &undo)
    );
    let (key, loser) = if one.worked() {
        ("void", two)
    } else {
        assert!(two.worked(), "{two:?}");
        ("other", one)
    };
    assert_eq!(loser.body["error"], "already_voided");
    undo.path = "/noted-payments/2/void".into();
    assert_eq!(
        send(&s.app, &s.owner, key, &undo).await.body["error"],
        "idempotency_key_reused"
    );
    assert_eq!(s.count("noted_payments WHERE voided AND version=2"), 1);
    assert_eq!(s.count("noted_payments WHERE NOT voided AND version=1"), 1);
    assert_eq!(s.count("activity WHERE kind='noted_payment_void'"), 1);
    s.no_money();
}

#[tokio::test]
async fn existing_proof_can_be_checked_before_photo_bytes_are_restored() {
    let s = Shops::open().await;
    let ok = send(&s.app, &s.a, "one", &proof(1, "A")).await;
    assert!(ok.worked(), "{ok:?}");
    // As in a database backup, only the names have come back so far.
    s.db.run("DELETE FROM photo_files");
    assert_eq!(s.get(&s.a, "/noted-payments/1").await.body["photo_id"], 1);
    let faults = embryo_lite::ops::check(&s.db.address).unwrap();
    assert!(faults.is_empty(), "{faults:?}");
}

#[tokio::test]
async fn waiting_photo_without_its_picture_cannot_become_proof() {
    let s = Shops::open().await;
    s.db.run("DELETE FROM photo_files WHERE photo_id=1");
    let refused = send(&s.app, &s.a, "one", &proof(1, "A")).await;
    assert_eq!(refused.body["error"], "unknown_photo", "{refused:?}");
    assert_eq!(s.count("noted_payments"), 0);
    assert_eq!(s.count("photos WHERE id=1 AND waiting"), 1);
}

#[tokio::test]
async fn invalid_photo_cannot_probe_references_in_another_shop() {
    let s = Shops::open().await;
    let ok = send(&s.app, &s.a, "one", &proof(1, "A")).await;
    assert!(ok.worked(), "{ok:?}");
    let unseen = send(&s.app, &s.b, "fake", &proof(888, "missing")).await;
    assert_eq!(unseen.body["error"], "unknown_photo");
    let used = send(&s.app, &s.b, "fake", &proof(888, "A")).await;
    assert_eq!(unseen, used);
}

#[tokio::test]
async fn access_to_yesterday_is_checked_after_waiting_for_the_shop() {
    let s = Shops::open().await;
    s.db.run("UPDATE shops SET history_days=3 WHERE id=1");
    s.db.run("BEGIN; UPDATE shops SET history_days=1 WHERE id=1");
    let mut old = proof(1, "A");
    old.body["paid_at"] = json!(old.body["paid_at"].as_i64().unwrap() - 86400);
    let app = s.app.clone();
    let who = s.a.clone();
    let post = tokio::spawn(async move { send(&app, &who, "old", &old).await });
    common::lab::until("the shop to be locked", || {
        post.is_finished()
            || s.count(
                "pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock'",
            ) >= 1
    })
    .await;
    let waited = !post.is_finished();
    s.db.run("COMMIT");
    assert!(waited, "the request never waited for the shop");
    let reply = post.await.unwrap();
    assert_eq!(reply.status, 403, "{reply:?}");
    assert_eq!(s.count("noted_payments"), 0);
}

#[tokio::test]
async fn optional_fields_and_only_four_fields_in_the_other_shop_warning() {
    let s = Shops::open().await;
    let mut ask = proof(1, "A");
    let fields = ask.body.as_object_mut().unwrap();
    for field in ["photo_id", "reference", "sender", "customer_name", "note"] {
        fields.remove(field);
    }
    let first = send(&s.app, &s.a, "first", &ask).await;
    assert!(first.worked(), "{first:?}");
    let a = &s.get(&s.a, PATH).await.body[0];
    assert!(a["reference"].is_null() && a["photo_id"].is_null());
    let mut next = proof(9, "B");
    let warning = send(&s.app, &s.b, "third", &next).await;
    assert_eq!(warning.status, 409);
    assert_eq!(warning.body["error"], "amount_already_noted");
    assert_eq!(
        warning.body["detail"],
        json!({"earlier":[{"shop":"Shop A",
        "paid_at":ask.body["paid_at"],"amount_cents":1500,"note":""}]})
    );
    assert_eq!(s.count("photos WHERE id=9 AND waiting"), 1);
    next.body["reviewed"] = json!(true);
    assert!(send(&s.app, &s.b, "third", &next).await.worked());
    let mut cross = proof(2, "B");
    cross.body["amount_cents"] = json!(1601);
    let warning = send(&s.app, &s.a, "fourth", &cross).await;
    assert_eq!(warning.body["error"], "reference_already_noted");
    assert_eq!(warning.body["detail"], json!({"earlier":[]}));
    assert!(embryo_lite::ops::check(&s.db.address).unwrap().is_empty());
    s.no_money();
}

/// Phones that read only the last digits of a number. Many payments share those.
#[tokio::test]
async fn the_end_of_a_number_warns_only_with_the_same_amount_on_the_same_day() {
    let s = Shops::open().await;
    let mut keys = 0;
    let mut note = async |reference: &str, cents: i64, reviewed: bool| {
        keys += 1;
        let mut ask = proof(1, reference);
        ask.body.as_object_mut().unwrap().remove("photo_id");
        ask.body["amount_cents"] = json!(cents);
        ask.body["reviewed"] = json!(reviewed);
        send(&s.app, &s.a, &format!("end-{keys}"), &ask).await
    };
    let twice = "reference_already_noted";
    assert!(note("4321", 1500, false).await.worked());
    assert!(note("4321", 1600, false).await.worked());
    assert_eq!(note("4321", 1500, false).await.body["error"], twice);
    // Somebody typed the whole number, or a bank's file had it.
    assert_eq!(note("0100994321", 1600, false).await.body["error"], twice);
    assert!(note("0100994321", 1700, false).await.worked());
    assert_eq!(note("4321", 1700, false).await.body["error"], twice);
    assert!(note("4322", 1700, false).await.worked());
    // One phone notes four digits, another one six, whichever comes first.
    assert!(note("4321", 1800, false).await.worked());
    assert_eq!(note("994321", 1800, false).await.body["error"], twice);
    assert!(note("994321", 1900, false).await.worked());
    assert_eq!(note("4321", 1900, false).await.body["error"], twice);
    assert!(note("884321", 1900, false).await.worked());
    // The whole number is one payment, whatever else was typed.
    assert_eq!(note("0100994321", 9900, false).await.body["error"], twice);
    assert!(note("4321", 1500, true).await.worked());
    s.db.run(
        "UPDATE noted_payments SET business_date = business_date - 1, paid_at = paid_at - 86400",
    );
    assert!(note("4321", 1500, false).await.worked());
    assert_eq!(note("0100994321", 9900, false).await.body["error"], twice);
}

#[tokio::test]
async fn a_colleague_in_the_same_shop_can_void_today_with_the_seen_version() {
    let s = Shops::open().await;
    let setup = Setup::new(&s.app, &s.db);
    setup
        .ok(
            &s.owner,
            "POST",
            "/staff",
            json!({
        "username":"colleague","password":"long-password","shop_ids":[1],
        "can_collect_debts":true}),
        )
        .await;
    let other = setup.login("colleague", None).await;
    let ok = send(&s.app, &s.a, "one", &proof(1, "A")).await;
    assert!(ok.worked(), "{ok:?}");
    let undo = request(
        "POST",
        "/noted-payments/1/void",
        json!({"version":1,"reason":"wrong number"}),
    );
    let mut stale = undo.clone();
    stale.body.as_object_mut().unwrap().remove("version");
    assert_eq!(
        send(&s.app, &other, "void", &stale).await.body["error"],
        "all_fields_required"
    );
    stale.body["version"] = json!(0);
    let refused = send(&s.app, &other, "void", &stale).await;
    assert_eq!(refused.body["error"], "changed_since");
    assert_eq!(refused.body["detail"], json!({"version":1}));
    assert_eq!(s.count("noted_payments WHERE voided"), 0);
    let void = send(&s.app, &other, "void", &undo).await;
    assert!(void.worked(), "{void:?}");
    assert_eq!(send(&s.app, &other, "void", &undo).await, void);
    let replay = send(&s.app, &s.a, "void", &undo).await;
    assert_eq!(replay.body["error"], "idempotency_key_reused", "{replay:?}");
    assert_eq!(s.count("noted_payments WHERE voided_by=4"), 1);
    let corrected = send(&s.app, &s.a, "two", &proof(2, "A")).await;
    assert!(corrected.worked(), "{corrected:?}");
    s.no_money();
}

#[tokio::test]
async fn an_earlier_offline_sale_stops_today_but_leaves_the_days_before_open() {
    let s = Shops::open().await;
    let phone = Setup::new(&s.app, &s.db).phone(&s.owner, 1, "door").await;
    s.db.run("UPDATE shops SET history_days=4, sells_offline=true WHERE id=1");
    let setup = Setup::new(&s.app, &s.db);
    let item = json!({"code":"PEN","name":"Pen","sale_unit":"pcs","prices":{"1":1000}});
    let pen = id(&setup.ok(&s.owner, "POST", "/products", item).await);
    let pass = setup.ok(&s.a, "POST", "/offline-pass", Value::Null).await;
    s.db.run("UPDATE offline_passes SET business_date=business_date-1,created_at=created_at-86400");
    let yesterday = pass["now"].as_i64().unwrap() - 86400;
    let sale = json!({"place":1,"sold_at":yesterday,"paid_cents":1000,"lines":[
        {"product_id":pen,"qty":1,"price_level":1,"unit_price_cents":1000}]});
    let earlier = setup
        .ok(
            pass["token"].as_str().unwrap(),
            "POST",
            "/offline-sales",
            sale,
        )
        .await;
    let mut note = proof(1, "A");
    for paid_at in [yesterday + 86400, yesterday] {
        note.body["paid_at"] = json!(paid_at);
        let refused = send(&s.app, &phone, "proof", &note).await;
        assert_eq!(refused.body["error"], "shop_already_selling", "{refused:?}");
    }
    note.body["paid_at"] = json!(yesterday - 86400);
    let previous = send(&s.app, &phone, "proof", &note).await;
    assert!(previous.worked(), "{previous:?}");
    let undo = request(
        "POST",
        "/noted-payments/1/void",
        json!({"version":1,"reason":"wrong day"}),
    );
    assert_eq!(send(&s.app, &s.a, "void", &undo).await.status, 403);
    assert!(send(&s.app, &s.owner, "void", &undo).await.worked());

    // A second sale today remains. Returning yesterday's only sale reopens
    // yesterday for late notes, but the sale today still counts.
    let today = json!({"paid_cents":1000,"lines":[{"product_id":pen,"qty":1}]});
    setup.ok(&s.a, "POST", "/sales", today).await;
    let owner = setup.login("owner", Some(1)).await;
    let first = s
        .get(&owner, &format!("/sales/{}", id(&earlier)))
        .await
        .body;
    let back =
        json!({"sale_id":first["id"],"lines":[{"sale_line_id":first["lines"][0]["id"],"qty":1}]});
    setup.ok(&owner, "POST", "/returns", back).await;
    let mut late = proof(2, "late");
    assert_eq!(
        send(&s.app, &s.a, "late", &late).await.body["error"],
        "shop_already_selling"
    );
    late.body["paid_at"] = json!(yesterday);
    let saved = send(&s.app, &phone, "late", &late).await;
    assert!(saved.worked(), "{saved:?}");
    assert!(embryo_lite::ops::check(&s.db.address).unwrap().is_empty());
}

#[tokio::test]
async fn a_staff_member_cannot_replay_the_owners_void_in_another_shop() {
    let s = Shops::open().await;
    let owner = Setup::new(&s.app, &s.db).login("owner", Some(1)).await;
    let ok = send(&s.app, &s.b, "first", &proof(9, "B")).await;
    assert!(ok.worked(), "{ok:?}");
    let undo = request(
        "POST",
        "/noted-payments/1/void",
        json!({"version":1,"reason":"wrong amount"}),
    );
    assert_eq!(send(&s.app, &s.a, "void", &undo).await.status, 404);
    let void = send(&s.app, &owner, "void", &undo).await;
    assert!(void.worked(), "{void:?}");
    let replay = send(&s.app, &s.a, "void", &undo).await;
    assert_eq!(replay.body["error"], "idempotency_key_reused", "{replay:?}");
    assert_eq!(send(&s.app, &owner, "void", &undo).await, void);
    assert_eq!(s.count("activity WHERE kind='noted_payment_void'"), 1);
}

#[tokio::test]
async fn the_five_newest_matching_payments_are_the_only_exception_to_shop_privacy() {
    let s = Shops::open().await;
    let setup = Setup::new(&s.app, &s.db);
    let phone = setup.phone(&s.owner, 1, "door").await;
    let phone_b = setup.phone(&s.owner, 2, "desk").await;
    s.db.run("UPDATE shops SET history_days=4");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // Use a complete day so this also runs during the first seconds after midnight.
    let midnight = (now + 23400) / 86400 * 86400 - 23400 - 86400;
    let stamp = midnight + 300;
    let mut entry = request(
        "POST",
        PATH,
        json!({
            "method_id":2, "paid_at":stamp, "amount_cents":777, "sender":"Private",
            "customer_name":"Private"
        }),
    );
    for (n, offset) in [6, 5, 2, 3, 4, 1, 7].into_iter().enumerate() {
        entry.body["note"] = json!(format!("P{offset}"));
        entry.body["reference"] = json!(format!("R{offset}"));
        entry.body["paid_at"] = json!(stamp + offset);
        let answer = send(&s.app, &phone, &format!("entry{n}"), &entry).await;
        assert!(answer.worked(), "{answer:?}");
    }
    let undo = request(
        "POST",
        "/noted-payments/7/void",
        json!({"version":1,"reason":"duplicate"}),
    );
    assert!(send(&s.app, &s.owner, "void", &undo).await.worked());
    let mut other = request(
        "POST",
        PATH,
        json!({"method_id":2,"paid_at":stamp+20,"amount_cents":777}),
    );
    for (field, value) in [
        ("method_id", 3),
        ("amount_cents", 778),
        ("paid_at", stamp + 86400),
    ] {
        let mut outside = other.clone();
        outside.body[field] = json!(value);
        let reply = send(&s.app, &phone, field, &outside).await;
        assert!(reply.worked(), "{reply:?}");
    }
    let warning = send(&s.app, &phone_b, "other", &other).await;
    assert_eq!(warning.body["error"], "amount_already_noted", "{warning:?}");
    let expected: Vec<Value> = (2..=6)
        .rev()
        .map(|n| {
            json!({
                "shop":"Shop A","note":format!("P{n}"),"paid_at":stamp+n,"amount_cents":777
            })
        })
        .collect();
    assert_eq!(warning.body["detail"], json!({"earlier":expected}));
    assert_eq!(s.get(&s.b, "/noted-payments/1").await.status, 404);
    assert_eq!(s.get(&s.b, "/noted-payments?shop_id=1").await.status, 403);
    other.body["reviewed"] = json!(true);
    assert!(send(&s.app, &phone_b, "other", &other).await.worked());
    s.no_money();
}

async fn upload(s: &Shops) -> i64 {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use image::codecs::jpeg::JpegEncoder;
    use image::{Rgb, RgbImage};
    use tower::ServiceExt;
    let mut bytes = Vec::new();
    let picture = RgbImage::from_pixel(64, 64, Rgb([21, 150, 57]));
    JpegEncoder::new(&mut bytes).encode_image(&picture).unwrap();
    let ask = Request::post("/photos")
        .header("authorization", format!("Bearer {}", s.a))
        .header("content-type", "image/jpeg")
        .body(Body::from(bytes))
        .unwrap();
    let reply = s.app.clone().oneshot(ask).await.unwrap();
    assert_eq!(reply.status(), 200);
    let bytes = to_bytes(reply.into_body(), usize::MAX).await.unwrap();
    id(&serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn the_same_picture_can_be_used_to_correct_a_voided_payment() {
    let s = Shops::open().await;
    let photo = upload(&s).await;
    let first = send(&s.app, &s.a, "first", &proof(photo, "A")).await;
    assert!(first.worked(), "{first:?}");
    let undo = request(
        "POST",
        "/noted-payments/1/void",
        json!({"version":1,"reason":"amount"}),
    );
    assert!(send(&s.app, &s.a, "void", &undo).await.worked());
    let again = upload(&s).await;
    assert_eq!(photo, again);
    let mut corrected = proof(again, "A");
    corrected.body["amount_cents"] = json!(6500);
    let posted = send(&s.app, &s.a, "correct", &corrected).await;
    assert!(posted.worked(), "{posted:?}");
    assert_eq!(
        s.count("photo_links WHERE kind='noted_payment' AND removed_at IS NULL"),
        2
    );
    assert_eq!(s.count("noted_payments WHERE NOT voided"), 1);
    assert_eq!(s.count("noted_payments WHERE voided"), 1);
    assert_eq!(s.get(&s.b, &format!("/photos/{photo}")).await.status, 404);
    corrected.body["reviewed"] = json!(true);
    let duplicate = send(&s.app, &s.a, "again", &corrected).await;
    assert_eq!(
        duplicate.body["error"], "photo_already_noted",
        "{duplicate:?}"
    );
    assert!(embryo_lite::ops::check(&s.db.address).unwrap().is_empty());
    s.no_money();
}

#[tokio::test]
async fn a_clock_five_minutes_fast_does_not_lose_the_proof() {
    let s = Shops::open().await;
    let mut post = proof(1, "clock");
    let now = post.body["paid_at"].as_i64().unwrap();
    post.body["paid_at"] = json!(now + 600);
    let refused = send(&s.app, &s.a, "clock", &post).await;
    assert_eq!(refused.body["error"], "invalid_time");
    post.body["paid_at"] = json!(now + 300);
    let ok = send(&s.app, &s.a, "clock", &post).await;
    assert!(ok.worked(), "{ok:?}");
    assert_eq!(
        s.get(&s.a, "/noted-payments/1").await.body["paid_at"],
        now + 300
    );
    s.no_money();
}

#[tokio::test]
async fn only_visible_voided_photos_can_be_reused_in_the_same_shop() {
    let s = Shops::open().await;
    let phone = Setup::new(&s.app, &s.db).phone(&s.owner, 1, "door").await;
    s.db.run("UPDATE shops SET history_days=3");
    let mut old = proof(1, "old");
    old.body["paid_at"] = json!(old.body["paid_at"].as_i64().unwrap() - 86400);
    assert!(send(&s.app, &phone, "old", &old).await.worked());
    s.db.run("UPDATE shops SET history_days=1");
    let try_again = proof(1, "new");
    let denied = || send(&s.app, &s.a, "again", &try_again);
    assert_eq!(denied().await.body["error"], "unknown_photo");
    let undo = request(
        "POST",
        "/noted-payments/1/void",
        json!({"version":1,"reason":"wrong day"}),
    );
    assert!(send(&s.app, &s.owner, "undo", &undo).await.worked());
    assert_eq!(denied().await.body["error"], "unknown_photo");
    s.db.run("UPDATE shops SET history_days=3");
    assert_eq!(
        send(&s.app, &s.b, "again", &try_again).await.body["error"],
        "unknown_photo"
    );
    assert!(denied().await.worked());
}

#[tokio::test]
async fn an_assistant_connection_is_not_a_payment_signer() {
    let s = Shops::open().await;
    let posted = send(&s.app, &s.a, "one", &proof(1, "A")).await;
    assert!(posted.worked(), "{posted:?}");
    let grant = request(
        "POST",
        "/agents",
        json!({"name":"Helper","user_id":1,"shop_id":1,"key":true,
        "sees_vouchers":true,"sees_money":true,"prepares":true}),
    );
    let helper = send(&s.app, &s.owner, "grant", &grant).await;
    assert!(helper.worked(), "{helper:?}");
    let token = helper.body["token"].as_str().unwrap();
    let undo = request(
        "POST",
        "/noted-payments/1/void",
        json!({"version":1,"reason":"mistake"}),
    );
    for ask in [proof(2, "B"), undo] {
        let answer = send(&s.app, token, "assistant", &ask).await;
        assert!([401, 403].contains(&answer.status), "{answer:?}");
    }
    for path in [
        PATH,
        "/noted-payments/1",
        "/photos/1",
        "/photos/1/small",
        "/photos?for=noted_payment&of=1",
        "/photos/counts?for=noted_payment&of=1",
    ] {
        let answer = s.get(token, path).await;
        assert!([401, 403].contains(&answer.status), "{path} {answer:?}");
    }
    assert_eq!(s.count("noted_payments WHERE NOT voided"), 1);
    s.no_money();
}

#[tokio::test]
async fn every_piece_including_free_goods_must_come_back_before_notes_resume() {
    let s = Shops::open().await;
    let setup = Setup::new(&s.app, &s.db);
    let item = json!({"code":"PEN","name":"Pen","sale_unit":"pcs","prices":{"1":1000}});
    let pen = id(&setup.ok(&s.owner, "POST", "/products", item).await);
    let sale = json!({"paid_cents":2000,"lines":[{"product_id":pen,"qty":2},
        {"product_id":pen,"qty":1,"foc":true}]});
    let sold = setup.ok(&s.a, "POST", "/sales", sale).await;
    let shown = s.get(&s.a, &format!("/sales/{}", id(&sold))).await.body;
    let note = proof(1, "after-return");
    for line in [0, 0, 1] {
        let refused = send(&s.app, &s.a, "after", &note).await;
        assert_eq!(refused.body["error"], "shop_already_selling", "{refused:?}");
        let back = json!({"sale_id":sold["id"],"lines":[{"sale_line_id":shown["lines"][line]["id"],"qty":1}]});
        setup.ok(&s.a, "POST", "/returns", back).await;
    }
    let saved = send(&s.app, &s.a, "after", &note).await;
    assert!(saved.worked(), "{saved:?}");
    assert_eq!(saved, send(&s.app, &s.a, "after", &note).await);
    assert_eq!(s.count("noted_payments"), 1);
    assert_eq!(s.count("sale_lines WHERE qty>returned_qty"), 0);
    assert!(embryo_lite::ops::check(&s.db.address).unwrap().is_empty());
}

#[tokio::test]
async fn staff_at_a_desk_note_only_what_comes_in_today() {
    let s = Shops::open().await;
    s.db.run("UPDATE shops SET history_days=7");
    let mut old = proof(1, "old");
    old.body["paid_at"] = json!(old.body["paid_at"].as_i64().unwrap() - 86400);
    for reviewed in [false, true] {
        old.body["reviewed"] = json!(reviewed);
        let refused = send(&s.app, &s.a, "old", &old).await;
        assert_eq!(refused.status, 403, "{refused:?}");
    }
    let count = |r: &postgres::Row| r.get::<_, i64>(0);
    assert_eq!(
        s.db.query("SELECT COUNT(*) FROM noted_payments", count),
        [0]
    );
    let office = Setup::new(&s.app, &s.db).login("owner", Some(1)).await;
    let phone = Setup::new(&s.app, &s.db);
    let phone = phone.phone(&office, 1, "door").await;
    assert!(send(&s.app, &phone, "old", &old).await.worked());
    let mut other = proof(1, "other");
    other.body["paid_at"] = old.body["paid_at"].clone();
    other.body["amount_cents"] = json!(77);
    other.body.as_object_mut().unwrap().remove("photo_id");
    assert!(send(&s.app, &office, "other", &other).await.worked());
    s.no_money();
}

#[tokio::test]
async fn the_last_five_proofs_merge_shops_and_break_ties_by_id() {
    let s = Shops::open().await;
    let setup = Setup::new(&s.app, &s.db);
    setup
        .ok(
            &s.owner,
            "POST",
            "/shops",
            json!({"code":"C","name":"Shop C"}),
        )
        .await;
    let third = setup.login("owner", Some(3)).await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut ask = request(
        "POST",
        PATH,
        json!({
            "method_id":2, "amount_cents":1000, "paid_at":now, "reviewed":true
        }),
    );
    for i in 0..16 {
        let who = if i >= 14 {
            &third
        } else if i % 2 == 0 {
            &s.a
        } else {
            &s.b
        };
        ask.body["note"] = json!(i.to_string());
        let result = send(&s.app, who, &format!("proof-{i}"), &ask).await;
        assert!(result.worked(), "{result:?}");
    }
    ask.body["reviewed"] = json!(false);
    let warning = send(&s.app, &third, "next-proof", &ask).await;
    assert_eq!(warning.body["error"], "amount_already_noted");
    let expected: Vec<_> = (9..=13)
        .rev()
        .map(|i| {
            json!({
                "shop": if i % 2 == 0 { "Shop A" } else { "Shop B" },
                "note":i.to_string(), "paid_at":now,"amount_cents":1000
            })
        })
        .collect();
    assert_eq!(warning.body["detail"], json!({"earlier":expected}));
}
