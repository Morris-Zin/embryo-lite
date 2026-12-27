//! The voucher transaction with the server's job owner and a synthetic shop.
use super::*;
use crate::{carried, db, parties, vouchers::Sent};

struct Store {
    server: Connection,
    name: String,
    address: String,
}

impl Store {
    fn open(suffix: &str) -> Self {
        let base = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".into());
        let name = format!("owed_{}_{suffix}", std::process::id());
        let address = format!("{}/{name}", base.rsplit_once('/').unwrap().0);
        let server = Connection::open(&base).unwrap();
        server.batch(&format!("CREATE DATABASE {name}")).unwrap();
        let store = Self {
            server,
            name,
            address,
        };
        let db = db::prepare(&store.address, true).unwrap();
        db.batch(
            "INSERT INTO shops (code, name) VALUES ('A', 'Shop A'), ('B', 'Shop B');
                  INSERT INTO users (username, role, password_hash) VALUES ('owner', 'owner', '')",
        )
        .unwrap();
        store
    }
    fn connect(&self) -> Connection {
        Connection::open(&self.address).unwrap()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.server
            .batch(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .unwrap();
    }
}

fn send(db: &Connection, key: &str, mut body: Value) -> ApiResult<Value> {
    let mut headers = HeaderMap::new();
    headers.insert("idempotency-key", key.parse().unwrap());
    let input: NewOwed = parse(&body)?;
    body.as_object_mut().unwrap().remove("late");
    let sent = Sent::new(&headers, "owed", Some(1), &body)?;
    db.transaction(&Default::default(), |db| {
        let owner = Session::owner(db)?;
        activity::told(db, || {
            sent.once_beside(db, "owed", || input.save(db, &owner, 1))
        })
    })
}

#[test]
fn a_name_is_created_once_and_only_with_its_goods() {
    let store = Store::open("race");
    let db = store.connect();
    let entry = json!({"customer_name":"  Test   Buyer Café ၁၂  ","note":"Chair"});
    let mut bad = entry.clone();
    bad["photos"] = json!([999]);
    assert_eq!(
        send(&db, "first-key", bad).unwrap_err().code,
        "unknown_photo"
    );
    for table in ["customers", "owed_goods", "requests", "activity"] {
        assert!(
            !db.exists(&format!("SELECT 1 FROM {table}"), ()).unwrap(),
            "{table}"
        );
    }
    let start = std::sync::Barrier::new(2);
    let second = store.connect();
    let answers = std::thread::scope(|scope| {
        let gate = &start;
        let other = scope.spawn(move || {
            let db = second;
            gate.wait();
            send(
                &db,
                "second-key",
                json!({"customer_name":"test\tBUYER Cafe\u{301} 12","note":"Table"}),
            )
            .unwrap()
        });
        start.wait();
        let first = send(&db, "first-key", entry.clone()).unwrap();
        (first, other.join().unwrap())
    });
    assert_ne!(answers.0, answers.1);
    assert_eq!(send(&db, "first-key", entry).unwrap(), answers.0);
    let owner = Session::owner(&db).unwrap();
    let rows = "id,shop,at,customer,phone,note,receipt_back\nold,A,2025-01-01 09:00:00,TEST Buyer Café 12,,Lamp,false\n";
    db.transaction(&Default::default(), |db| {
        assert_eq!(
            carried::import(db, &owner, "owed-goods", rows.as_bytes())
                .unwrap()
                .unwrap(),
            1
        );
        Ok(())
    })
    .unwrap();
    let app = App::open_existing(&store.address).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let query = parse(&json!({"q":"buyer"})).unwrap();
            let Json(found) = parties::search(
                State(app.clone()),
                owner.clone(),
                Path("customers".into()),
                Query(query),
            )
            .await
            .unwrap();
            assert_eq!(found.as_array().unwrap().len(), 1);
            assert_eq!(found[0]["phone"], "");
            let query = parse(&json!({"shop_id":1,"open":true})).unwrap();
            let Json(goods) = owed(
                State(app),
                owner,
                Query(query),
                Query(DeliveryFilter { delivered: false }),
            )
            .await
            .unwrap();
            assert_eq!(goods.as_array().unwrap().len(), 3);
            for row in goods.as_array().unwrap() {
                assert_eq!(row["customer_id"], found[0]["id"]);
                assert_eq!(row["phone"], "");
            }
        });
    assert!(matches!(parties::Party::check("Test Buyer","",""),Err(e) if e.code=="phone_required"));
}

#[test]
fn choose_the_buyer_or_follow_the_sale() {
    let store = Store::open("choice");
    let db = store.connect();
    for name in [json!({}), json!({"customer_name":"Buyer","customer_id":1})] {
        let mut input = name;
        input["note"] = json!("Desk");
        assert_eq!(
            send(&db, "choose-key", input).unwrap_err().code,
            "invalid_request"
        );
    }
    let named = json!({"customer_name":"Buyer","customer_phone":"09-123","note":"Desk"});
    send(&db, "create-key", named.clone()).unwrap();
    let other = parties::Party::check("BUYER", "09456", "Private").unwrap();
    other.insert(&db, parties::Kind::Customers, true).unwrap();
    // Only the first is local. A matching phone also finds the other.
    let named = json!({"customer_name":"Buyer","note":"Desk"});
    send(&db, "only-here", named.clone()).unwrap();
    assert!(
        db.exists("SELECT 1 FROM owed_goods WHERE id=2 AND customer_id=1", ())
            .unwrap()
    );
    db.batch(
        "INSERT INTO orders (shop_id, business_date, created_at, user_id, customer_id, note)
              VALUES (1, CURRENT_DATE, 1, 1, 2, 'Chair')",
    )
    .unwrap();
    let err = send(&db, "choose-key", named.clone()).unwrap_err();
    assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
    assert_eq!(err.code, "which_customer");
    assert_eq!(
        err.detail,
        json!([{"id":1,"name":"Buyer","phone":"09123","here":true},{"id":2,"name":"BUYER","phone":"09456","here":true}])
    );
    let choice = json!({"customer_id":2,"note":"Desk"});
    let saved = send(&db, "choose-key", choice.clone()).unwrap();
    assert_eq!(send(&db, "choose-key", choice).unwrap(), saved);
    assert_eq!(
        send(&db, "choose-key", named.clone()).unwrap_err().code,
        "idempotency_key_reused"
    );
    db.batch("INSERT INTO sales (number,shop_id,customer_id,user_id,business_date,created_at,total_cents)
              VALUES ('A1',1,2,1,CURRENT_DATE,1,100)").unwrap();
    for wrong in [json!({"customer_name":"Another"}), json!({"customer_id":1})] {
        let mut request = wrong;
        request["note"] = json!("Chair");
        request["sale_id"] = json!(1);
        assert_eq!(
            send(&db, "sale-key", request).unwrap_err().code,
            "unknown_reference"
        );
    }
    let mut mismatch = named.clone();
    mismatch["sale_id"] = json!(1);
    mismatch["customer_phone"] = json!("09123");
    assert_eq!(
        send(&db, "sale-key", mismatch).unwrap_err().code,
        "unknown_reference"
    );
    let mut late = named;
    late["sale_id"] = json!(1);
    late["late"] = json!({"shop_id":1,"clock_sure":true,"at":clock::now()-86400});
    send(&db, "sale-key", late).unwrap();
    assert!(
        db.exists(
            "SELECT 1 FROM owed_goods WHERE customer_id=2 AND sale_id=1 AND late IS NOT NULL",
            ()
        )
        .unwrap()
    );
    send(
        &db,
        "sale-key-id",
        json!({"customer_id":2,"sale_id":1,"note":"Shelf"}),
    )
    .unwrap();
    assert!(!db.exists("SELECT 1 FROM customers WHERE id>2", ()).unwrap());
    send(
        &db,
        "space-key",
        json!({"customer_name":"Buy er","note":"Shelf"}),
    )
    .unwrap();
    assert!(
        db.exists(
            "SELECT 1 FROM customers WHERE name='Buy er' AND phone=''",
            ()
        )
        .unwrap()
    );
}

#[test]
fn another_shops_customer_needs_a_choice_or_a_matching_phone() {
    let store = Store::open("elsewhere");
    let db = store.connect();
    for name in ["Sample", "Double", "Local"] {
        parties::Party::check(name, "09123", "")
            .unwrap()
            .insert(&db, parties::Kind::Customers, true)
            .unwrap();
    }
    db.batch("INSERT INTO sales (number,shop_id,customer_id,user_id,business_date,created_at,total_cents,old_debt)
              VALUES ('B1',2,1,1,CURRENT_DATE,1,100,false), ('B2',2,2,1,CURRENT_DATE,1,100,false),
                     ('A1',1,3,1,CURRENT_DATE,1,100,true)").unwrap();
    let name = json!({"customer_name":"Sam\u{200b}ple","note":"Lamp"});
    let error = send(&db, "sample-key", name.clone()).unwrap_err();
    assert_eq!(error.code, "which_customer");
    assert_eq!(
        error.detail,
        json!([{"id":1,"name":"Sample","phone":"09123","here":false}])
    );
    let mut phone = name;
    phone["customer_phone"] = json!("09876");
    assert_eq!(
        send(&db, "sample-key", phone.clone()).unwrap_err().code,
        "which_customer"
    );
    phone["customer_phone"] = json!("09-123");
    send(&db, "sample-key", phone).unwrap();
    assert!(
        db.exists(
            "SELECT 1 FROM owed_goods WHERE shop_id=1 AND customer_id=1",
            ()
        )
        .unwrap()
    );
    send(
        &db,
        "debt-key",
        json!({"customer_name":"Local","note":"Desk"}),
    )
    .unwrap();
    assert!(
        db.exists("SELECT 1 FROM owed_goods WHERE customer_id=3", ())
            .unwrap()
    );
    assert_eq!(
        send(
            &db,
            "wrong-key",
            json!({"customer_name":"Local","customer_phone":"09124","note":"Desk"})
        )
        .unwrap_err()
        .code,
        "which_customer"
    );

    let double = json!({"customer_name":"Double","note":"Box"});
    assert_eq!(
        send(&db, "other-key", double.clone()).unwrap_err().code,
        "which_customer"
    );
    let mut fresh = double.clone();
    fresh["new_customer"] = json!(true);
    let mut bad = fresh.clone();
    bad["photos"] = json!([999]);
    assert_eq!(
        send(&db, "other-key", bad).unwrap_err().code,
        "unknown_photo"
    );
    let start = std::sync::Barrier::new(2);
    let second = store.connect();
    let other = fresh.clone();
    let (first, second) = std::thread::scope(|scope| {
        let gate = &start;
        let attempt = scope.spawn(move || {
            gate.wait();
            send(&second, "raced-key", other)
        });
        start.wait();
        (
            send(&db, "other-key", fresh.clone()),
            attempt.join().unwrap(),
        )
    });
    let (key, created, stale) = match (first, second) {
        (Ok(answer), Err(error)) => ("other-key", answer, error),
        (Err(error), Ok(answer)) => ("raced-key", answer, error),
        _ => panic!("only the first explicit choice can create a new customer"),
    };
    assert_eq!(stale.code, "which_customer");
    assert_eq!(stale.detail[0]["here"], false);
    assert_eq!(stale.detail[1]["here"], true);
    assert_eq!(send(&db, key, fresh).unwrap(), created);
    send(&db, "local-now", double).unwrap();
    assert!(
        db.exists(
            "SELECT 1 FROM customers WHERE name='Double' HAVING COUNT(*)=2",
            ()
        )
        .unwrap()
    );
    assert!(
        !db.exists("SELECT 1 FROM owed_goods WHERE customer_id=2", ())
            .unwrap()
    );
}

#[test]
fn a_known_phone_asks_and_a_new_phone_tells_two_people_apart() {
    let store = Store::open("phones");
    let db = store.connect();
    let goods = |name: &str, phone: &str, new: bool| json!({"customer_name":name,"customer_phone":phone,"new_customer":new,"note":"Desk"});
    let customers = || -> i64 {
        db.query_one("SELECT COUNT(*) FROM customers", (), |row| row.get(0))
            .unwrap()
    };
    send(&db, "first-key", goods("Sample", "09111", false)).unwrap();
    // Most likely the same person under another spelling.
    let error = send(&db, "other-key", goods("Sampel", "09-111", false)).unwrap_err();
    assert_eq!(error.code, "which_customer");
    assert_eq!(
        error.detail,
        json!([{"id":1,"name":"Sample","phone":"09111","here":true}])
    );
    assert_eq!(customers(), 1);
    // Two people can share a phone.
    send(&db, "other-key", goods("Sampel", "09-111", true)).unwrap();
    assert_eq!(customers(), 2);
    send(&db, "again-key", goods("Sampel", "09111", false)).unwrap();
    assert_eq!(customers(), 2);

    // Somebody else of the same name.
    let error = send(&db, "second-key", goods("Sample", "09777", false)).unwrap_err();
    assert_eq!(error.code, "which_customer");
    send(&db, "second-key", goods("Sample", "09777", true)).unwrap();
    assert_eq!(customers(), 3);
    // The same person once more is not made twice.
    let error = send(&db, "third-key", goods("Sample", "09777", true)).unwrap_err();
    assert_eq!(error.code, "which_customer");
    // Without a phone nothing tells a third one apart.
    let error = send(&db, "fourth-key", goods("Sample", "", true)).unwrap_err();
    assert_eq!(error.code, "which_customer");
    assert_eq!(customers(), 3);

    // The owner sees who made each of the three, in the line of the goods.
    let made: Vec<Option<String>> = db
        .query(
            "SELECT detail->>'new_customer' FROM activity WHERE kind = 'owed' ORDER BY id",
            (),
            |row| row.get(0),
        )
        .unwrap();
    let made: Vec<_> = made.iter().map(Option::as_deref).collect();
    assert_eq!(made, [Some("Sample"), Some("Sampel"), None, Some("Sample")]);
}
