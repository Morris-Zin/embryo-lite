//! Pre-orders for books that are not there yet, from the first message to the voucher.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use common::Database;
use common::lab::{Ask, Setup, id, send};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Shop {
    app: Router,
    db: Database,
    /// Signed in to shop A.
    owner: String,
    /// Sells and handles orders in shop A.
    clerk: String,
    other: String,
}

impl Shop {
    /// Two shops, five customers, and a book with the code 1 and ten pieces in shop A.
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
            let shop = json!({ "code": code, "name": code });
            setup.ok(&owner, "POST", "/shops", shop).await;
        }
        let mut tills = vec![];
        for (name, shop) in [("clerk", 1), ("other", 2)] {
            let staff =
                json!({ "username": name, "password": "long-password", "shop_ids": [shop] });
            setup.ok(&owner, "POST", "/staff", staff).await;
            tills.push(setup.login(name, None).await);
        }
        let owner = setup.login("owner", Some(1)).await;
        for number in 1..=5 {
            let customer = json!({ "name": format!("Customer {number}"), "phone": format!("0911111{number}") });
            setup
                .ok(&owner, "POST", "/parties/customers", customer)
                .await;
        }
        let book =
            json!({ "code": "B1", "name": "Grade 5", "sale_unit": "pcs", "prices": { "1": 100 } });
        setup.ok(&owner, "POST", "/products", book).await;
        let other = tills.pop().unwrap();
        let clerk = tills.pop().unwrap();
        Self {
            app,
            db,
            owner,
            clerk,
            other,
        }
    }

    async fn ask(&self, who: &str, method: &'static str, path: &str, body: Value) -> (u16, Value) {
        let key = format!("new-books-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        self.ask_with(who, &key, method, path, body).await
    }

    async fn ask_with(
        &self,
        who: &str,
        key: &str,
        method: &'static str,
        path: &str,
        body: Value,
    ) -> (u16, Value) {
        let ask = Ask {
            name: "new books",
            who: 0,
            method,
            path: path.to_owned(),
            body,
        };
        let answer = send(&self.app, who, key, &ask).await;
        assert!(answer.status < 500, "{ask:?}: {answer:?}");
        (answer.status, answer.body)
    }

    async fn ok(&self, who: &str, method: &'static str, path: &str, body: Value) -> Value {
        let (status, answer) = self.ask(who, method, path, body).await;
        assert_eq!(status, 200, "{method} {path}: {answer}");
        answer
    }

    async fn refused(&self, method: &'static str, path: &str, body: Value, code: &str) -> Value {
        let (status, answer) = self.ask(&self.clerk, method, path, body).await;
        assert!(status >= 400, "{method} {path} worked");
        assert_eq!(answer["error"], code, "{method} {path}: {answer}");
        answer["detail"].clone()
    }

    async fn book(&self, product: Option<i64>) -> String {
        let book =
            json!({ "name": "Grade 5, new", "message": "Dear {name}", "product_id": product });
        let id = id(&self.ok(&self.owner, "POST", "/new-books", book).await);
        format!("/new-books/{id}")
    }

    async fn look(&self, path: &str) -> Value {
        self.ok(&self.clerk, "GET", path, Value::Null).await
    }

    async fn says(&self, book: &str, customer: i64, answer: Value, seen: i64) -> Value {
        let mut body = json!({ "answer": "order", "qty": null, "note": "", "seen_answers": seen });
        match answer.is_number() {
            true => body["qty"] = answer,
            false => body["answer"] = answer,
        }
        let path = format!("{book}/customers/{customer}/answer");
        self.ok(&self.clerk, "POST", &path, body).await
    }

    async fn count(&self, book: &str, field: &str) -> i64 {
        self.look(book).await[field].as_i64().unwrap()
    }
}

fn of(book: &Value, customer: i64) -> Value {
    let asked = book["asked"].as_array().unwrap();
    let found = asked.iter().find(|row| row["customer_id"] == customer);
    found.cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_book_goes_from_the_first_message_to_the_voucher() {
    let shop = Shop::open().await;
    let clerk = &shop.clerk;
    let mut groups = vec![];
    for (name, members) in [("Schools", json!([1, 2])), ("Important", json!([2, 3]))] {
        let group = id(&shop
            .ok(clerk, "POST", "/customer-groups", json!({ "name": name }))
            .await);
        let path = format!("/customer-groups/{group}/members");
        shop.ok(clerk, "POST", &path, json!({ "add": members }))
            .await;
        groups.push(group);
    }
    let book = shop.book(None).await;
    let chosen = json!({ "group_ids": groups });
    let path = format!("{book}/customers");
    // Customer 2 is in both and gets one message.
    assert_eq!(
        shop.ok(clerk, "POST", &path, chosen.clone()).await["added"],
        3
    );
    assert_eq!(shop.ok(clerk, "POST", &path, chosen).await["added"], 0);
    assert_eq!(shop.count(&book, "to_tell").await, 3);

    let told = json!({ "customer_ids": [1, 2], "told": true });
    shop.ok(clerk, "POST", &format!("{book}/told"), told).await;
    shop.says(&book, 1, json!(4), 0).await;
    shop.says(&book, 2, json!("later"), 0).await;
    shop.says(&book, 3, json!("no"), 0).await;
    // Somebody without Viber calls.
    shop.says(&book, 4, json!(3), 0).await;
    let now = shop.look(&book).await;
    for (field, value) in [
        ("customers", 4),
        ("to_tell", 0),
        ("later", 1),
        ("refused", 1),
        ("wanted", 2),
        ("wanted_qty", 7),
        ("waiting", 2),
        ("waiting_qty", 7),
    ] {
        assert_eq!(now[field], value, "{field}: {now}");
    }
    // Nobody can gather a book that is not there.
    assert_eq!(shop.look("/orders?open=true").await, json!([]));

    let mut wishes = json!({ "product_id": null, "customers": [{ "customer_id": 1, "qty": 4 }] });
    let make = format!("{book}/orders");
    shop.refused("POST", &make, wishes.clone(), "book_without_code")
        .await;
    let change = json!({ "name": "Grade 5, new", "about": "", "message": "", "price_cents": 100,
                         "expected_on": null, "product_id": 1, "version": now["version"] });
    shop.ok(&shop.owner, "PUT", &book, change).await;
    let bought = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 5,
                         "unit_cost_cents": 50, "seen_qty": 0 });
    shop.ok(&shop.owner, "POST", "/stock-adjustments", bought)
        .await;
    assert_eq!(shop.count(&book, "here_qty").await, 5);
    // The window was opened before the book had a code.
    let detail = (shop.refused("POST", &make, wishes.clone(), "code_changed")).await;
    assert_eq!(detail["product_id"], 1);
    wishes["product_id"] = json!(1);

    // Five came and seven are wanted, so one customer waits.
    let made = shop.ok(clerk, "POST", &make, wishes.clone()).await;
    let order = made["orders"][0]["order_id"].as_i64().unwrap();
    assert_eq!(shop.count(&book, "waiting").await, 1);
    let detail = shop.refused("POST", &make, wishes, "wishes_changed").await;
    assert_eq!(detail["customers"][0]["order_id"], order);
    let sale = json!({ "customer_id": 1, "order_id": order, "paid_cents": 300,
                       "lines": [{ "product_id": 1, "qty": 3 }] });
    let sale = shop.ok(clerk, "POST", "/sales", sale).await;
    let row = of(&shop.look(&book).await, 1);
    assert_eq!(
        (&row["sent_qty"], &row["missing_qty"]),
        (&json!(3), &json!(1)),
        "{row}"
    );
    assert_eq!(row["sales"][0]["number"], sale["number"]);
    let missed = shop.look("/customers/1/missed").await;
    assert_eq!(missed[0]["missing_qty"], 1);

    let close = format!("{book}/close");
    let wrong = json!({ "closed": true, "seen_waiting": 0 });
    let detail = shop.refused("POST", &close, wrong, "waiting_changed").await;
    assert_eq!(detail["seen_waiting"], 1);
    let right = json!({ "closed": true, "seen_waiting": 1 });
    shop.ok(clerk, "POST", &close, right).await;
    assert_eq!(shop.look("/new-books?open=true").await, json!([]));
    let late = json!({ "customer_ids": [5] });
    shop.refused("POST", &format!("{book}/customers"), late, "not_open")
        .await;
    shop.ok(clerk, "POST", &close, json!({ "closed": false }))
        .await;
    assert_eq!(shop.look("/new-books?open=true").await[0]["waiting"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_replaces_an_answer_without_having_seen_it() {
    let shop = Shop::open().await;
    let book = shop.book(Some(1)).await;
    shop.says(&book, 1, json!(4), 0).await;
    // The same again, after a lost answer.
    assert_eq!(shop.says(&book, 1, json!(4), 0).await["answers"], 1);
    let path = format!("{book}/customers/1/answer");
    let other = json!({ "answer": "no", "qty": null, "note": "", "seen_answers": 0 });
    let detail = shop.refused("POST", &path, other, "answer_changed").await;
    assert_eq!(detail["seen_answers"], 1);
    shop.says(&book, 1, json!(6), 1).await;

    // The window still shows four.
    let make = format!("{book}/orders");
    let old = json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 4 }] });
    let detail = shop.refused("POST", &make, old, "wishes_changed").await;
    assert_eq!(detail["customers"][0]["qty"], 6);
    for wrong in [
        json!([]),
        json!([{ "customer_id": 1, "qty": 6 }, { "customer_id": 1, "qty": 6 }]),
    ] {
        shop.refused(
            "POST",
            &make,
            json!({ "product_id": 1, "customers": wrong }),
            "invalid_request",
        )
        .await;
    }
    let stranger = json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 6 }, { "customer_id": 2, "qty": 1 }] });
    shop.refused("POST", &make, stranger, "wishes_changed")
        .await;
    assert_eq!(shop.look("/orders?open=true").await, json!([]));

    // Sent twice after a lost answer, it is made once.
    let wishes = json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 6 }] });
    let first = shop
        .ask_with(&shop.clerk, "the-same-key", "POST", &make, wishes.clone())
        .await;
    let again = shop
        .ask_with(&shop.clerk, "the-same-key", "POST", &make, wishes)
        .await;
    assert_eq!((first.0, &first), (200, &again));
    assert_eq!(
        shop.look("/orders?open=true")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let less = json!({ "answer": "order", "qty": 2, "note": "", "seen_answers": 2 });
    let detail = shop
        .refused("POST", &path, less.clone(), "already_an_order")
        .await;
    let order = detail["order_id"].as_i64().unwrap();
    let reason = json!({ "reason": "wants fewer" });
    shop.ok(
        &shop.clerk,
        "POST",
        &format!("/orders/{order}/cancel"),
        reason,
    )
    .await;
    assert_eq!(shop.count(&book, "wanted").await, 0);
    assert_eq!(of(&shop.look(&book).await, 1)["order_status"], "cancelled");
    shop.ok(&shop.clerk, "POST", &path, less).await;
    assert_eq!(shop.count(&book, "waiting_qty").await, 2);
    // And the same number as in the cancelled order counts as a new wish.
    let make_two = json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 2 }] });
    let made = shop.ok(&shop.clerk, "POST", &make, make_two).await;
    let order = made["orders"][0]["order_id"].as_i64().unwrap();
    let reason = json!({ "reason": "wrong button" });
    shop.ok(
        &shop.clerk,
        "POST",
        &format!("/orders/{order}/cancel"),
        reason,
    )
    .await;
    shop.says(&book, 1, json!(2), 3).await;
    assert_eq!(shop.count(&book, "waiting_qty").await, 2);
}

#[tokio::test]
async fn a_note_does_not_cost_the_place_in_the_line() {
    let shop = Shop::open().await;
    let book = shop.book(Some(1)).await;
    // The clock counts seconds.
    let later = || tokio::time::sleep(std::time::Duration::from_millis(1_100));
    let change = async |qty: Value, note: &str, seen: i64| {
        let answer = if qty.is_null() { "later" } else { "order" };
        let body = json!({ "answer": answer, "qty": qty, "note": note, "seen_answers": seen });
        let path = format!("{book}/customers/2/answer");
        shop.ok(&shop.owner, "POST", &path, body).await;
    };
    let line = async || {
        let asked = shop.look(&book).await;
        let of = |customer| {
            let one = of(&asked, customer);
            (
                one["answered_at"].as_i64().unwrap(),
                one["answered_by"].clone(),
            )
        };
        (of(2), of(1))
    };
    shop.says(&book, 2, json!(4), 0).await;
    later().await;
    shop.says(&book, 1, json!(4), 0).await;
    later().await;
    let before = line().await;
    assert!(before.0.0 < before.1.0);

    change(json!(4), "blue cover", 1).await;
    assert_eq!(line().await, before);
    change(json!(3), "blue cover", 2).await;
    assert_eq!(line().await, before);
    let seen = of(&shop.look(&book).await, 2);
    assert_eq!(
        (&seen["qty"], &seen["note"]),
        (&json!(3), &json!("blue cover"))
    );

    // Who wants more, or did not want it in between, comes after the others.
    change(json!(4), "blue cover", 3).await;
    let more = line().await;
    assert!(more.0.0 > more.1.0);
    assert_eq!((&more.0.1, &more.1), (&json!("owner"), &before.1));
    later().await;
    change(Value::Null, "", 4).await;
    later().await;
    let between = line().await;
    change(json!(1), "", 5).await;
    assert!(line().await.0.0 > between.0.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_group_can_be_taken_off_but_no_answer_is_lost() {
    let shop = Shop::open().await;
    let book = shop.book(None).await;
    let clerk = &shop.clerk;
    let all = json!({ "customer_ids": [1, 2, 3, 4, 5] });
    shop.ok(clerk, "POST", &format!("{book}/customers"), all.clone())
        .await;
    let told = |told: bool| json!({ "customer_ids": [1], "told": told });
    shop.ok(clerk, "POST", &format!("{book}/told"), told(true))
        .await;
    shop.says(&book, 2, json!(1), 0).await;
    // Answered and taken back is still something that somebody wrote.
    shop.says(&book, 3, json!("no"), 0).await;
    shop.says(&book, 3, Value::Null, 1).await;
    let left = shop
        .ok(clerk, "POST", &format!("{book}/customers/remove"), all)
        .await;
    assert_eq!((&left["removed"], &left["kept"]), (&json!(2), &json!(3)));
    shop.ok(clerk, "POST", &format!("{book}/told"), told(false))
        .await;
    assert_eq!(shop.count(&book, "to_tell").await, 2);
    let stranger = json!({ "customer_ids": [4], "told": true });
    shop.refused(
        "POST",
        &format!("{book}/told"),
        stranger,
        "unknown_reference",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn another_shop_sees_neither_books_nor_groups() {
    let shop = Shop::open().await;
    let book = shop.book(Some(1)).await;
    let group = id(&shop
        .ok(
            &shop.clerk,
            "POST",
            "/customer-groups",
            json!({ "name": "Schools" }),
        )
        .await);
    for path in ["/new-books?open=true", "/customer-groups"] {
        assert_eq!(
            shop.ok(&shop.other, "GET", path, Value::Null).await,
            json!([])
        );
        let named = format!(
            "{path}{}shop_id=1",
            if path.contains('?') { "&" } else { "?" }
        );
        assert_eq!(
            shop.ask(&shop.other, "GET", &named, Value::Null).await.0,
            403
        );
    }
    let one = json!({ "customer_ids": [1] });
    for (method, path, body) in [
        ("GET", book.clone(), Value::Null),
        ("POST", format!("{book}/customers"), one),
        ("GET", format!("/customer-groups/{group}"), Value::Null),
        (
            "POST",
            format!("/customer-groups/{group}/members"),
            json!({ "add": [1] }),
        ),
        (
            "GET",
            format!("/photos?for=new_book&of={}", &book[11..]),
            Value::Null,
        ),
    ] {
        let (status, answer) = shop.ask(&shop.other, method, &path, body).await;
        assert_eq!(status, 404, "{method} {path}: {answer}");
    }
    // Their own book cannot go to a group of shop A.
    let theirs = json!({ "shop_id": 2, "name": "Grade 6" });
    let theirs = id(&shop.ok(&shop.owner, "POST", "/new-books", theirs).await);
    let path = format!("/new-books/{theirs}/customers");
    let (_, answer) = shop
        .ask(&shop.other, "POST", &path, json!({ "group_ids": [group] }))
        .await;
    assert_eq!(answer["error"], "unknown_reference");

    // The name is free again once the group is gone.
    let gone = json!({ "name": "Schools", "active": false, "version": 1 });
    let path = format!("/customer-groups/{group}");
    shop.refused(
        "POST",
        "/customer-groups",
        json!({ "name": "Schools" }),
        "already_exists",
    )
    .await;
    shop.ok(&shop.clerk, "PUT", &path, gone).await;
    shop.ok(
        &shop.clerk,
        "POST",
        "/customer-groups",
        json!({ "name": "Schools" }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viber_number_stays_when_an_older_app_changes_the_customer() {
    let shop = Shop::open().await;
    let path = "/parties/customers/1";
    let change = |version: i64, viber: Option<Value>| {
        let mut body =
            json!({ "name": "Customer 1", "phone": "09111111", "address": "", "version": version });
        if let Some(viber) = viber {
            body["viber"] = viber;
        }
        body
    };
    let viber = async || shop.look("/parties/customers?q=Customer%201").await[0]["viber"].clone();
    shop.ok(
        &shop.clerk,
        "PUT",
        path,
        change(1, Some(json!("+95 9 222 222"))),
    )
    .await;
    assert_eq!(viber().await, "09222222");
    shop.ok(&shop.clerk, "PUT", path, change(2, None)).await;
    assert_eq!(viber().await, "09222222");
    shop.refused(
        "PUT",
        path,
        change(2, Some(json!("none"))),
        "phone_required",
    )
    .await;
    shop.ok(&shop.clerk, "PUT", path, change(2, Some(Value::Null)))
        .await;
    assert_eq!(viber().await, Value::Null);
    drop(shop.db);
}

/// Whoever enters books need not handle orders, and then learns no customer from them.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_only_enters_books_sees_the_numbers_but_no_customers() {
    let shop = Shop::open().await;
    let setup = Setup::new(&shop.app, &shop.db);
    let staff = json!({ "username": "enters", "password": "long-password", "shop_ids": [1],
                        "can_change_prices": true, "can_handle_orders": false });
    setup.ok(&shop.owner, "POST", "/staff", staff).await;
    let enters = setup.login("enters", None).await;
    let book = json!({ "name": "Grade 6", "price_cents": 0, "expected_on": "2030-05-01" });
    let book = id(&shop.ok(&enters, "POST", "/new-books", book).await);
    let book = format!("/new-books/{book}");
    shop.says(&book, 1, json!(4), 0).await;
    let seen = shop.ok(&enters, "GET", &book, Value::Null).await;
    assert_eq!((&seen["wanted_qty"], seen.get("asked")), (&json!(4), None));
    assert_eq!(seen["expected_on"], "2030-05-01");
    // The clerk handles orders and may not change prices. Entering a book needs only one of them.
    let change = json!({ "name": "Grade 6, new", "about": "", "message": "", "price_cents": 1500,
                         "expected_on": null, "product_id": null, "version": seen["version"] });
    shop.ok(&shop.clerk, "PUT", &book, change).await;
    assert_eq!(shop.look(&book).await["name"], "Grade 6, new");
    let own = json!({ "name": "Grade 9", "price_cents": 2000 });
    shop.ok(&shop.clerk, "POST", "/new-books", own).await;

    // A closed book goes out of sight with the vouchers of its day.
    let close = json!({ "closed": true, "seen_waiting": 1 });
    shop.ok(&shop.clerk, "POST", &format!("{book}/close"), close)
        .await;
    shop.look(&book).await;
    shop.db
        .run("UPDATE new_books SET closed_on = closed_on - 1");
    let (status, _) = shop.ask(&shop.clerk, "GET", &book, Value::Null).await;
    assert_eq!(status, 404);
    shop.ok(&shop.owner, "GET", &book, Value::Null).await;
}

/// Packs are counted as packs, also when their pieces were sold instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_book_that_comes_in_packs_is_counted_in_packs() {
    let shop = Shop::open().await;
    let pack = json!({ "code": "B12", "name": "Grade 5, pack", "sale_unit": "pack", "prices": { "1": 1100 } });
    let pack = id(&shop.ok(&shop.owner, "POST", "/products", pack).await);
    let link = json!({ "base_product_id": 1, "units": 12 });
    shop.ok(&shop.owner, "PUT", &format!("/products/{pack}/link"), link)
        .await;
    let bought = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 30,
                         "unit_cost_cents": 50, "seen_qty": 0 });
    shop.ok(&shop.owner, "POST", "/stock-adjustments", bought)
        .await;
    let book = shop.book(Some(pack)).await;
    assert_eq!(shop.count(&book, "here_qty").await, 2);
    shop.says(&book, 1, json!(2), 0).await;
    // Two single books on a screen from before are not two packs.
    let make = format!("{book}/orders");
    let single = json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 2 }] });
    let detail = shop.refused("POST", &make, single, "code_changed").await;
    assert_eq!(detail["product_id"], pack);
    assert_eq!(shop.look("/orders?open=true").await, json!([]));
    let wishes = json!({ "customers": [{ "customer_id": 1, "qty": 2 }] });
    shop.refused("POST", &make, wishes, "all_fields_required")
        .await;
    let wishes = json!({ "product_id": pack, "customers": [{ "customer_id": 1, "qty": 2 }] });
    let made = shop
        .ok(&shop.clerk, "POST", &format!("{book}/orders"), wishes)
        .await;
    let sale = json!({ "customer_id": 1, "order_id": made["orders"][0]["order_id"],
                       "paid_cents": 1800, "lines": [{ "product_id": 1, "qty": 18 }] });
    shop.ok(&shop.clerk, "POST", "/sales", sale).await;
    let row = of(&shop.look(&book).await, 1);
    assert_eq!(
        (&row["sent_pieces"], &row["missing_pieces"]),
        (&json!(18), &json!(6))
    );
    assert_eq!(row["sent_qty"], Value::Null);
}

/// Orders made while the book had the code of its pieces need as many pieces when it has the code
/// of the pack, and the other way round.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_free_counts_in_pieces_when_the_code_changes() {
    let shop = Shop::open().await;
    let pack = json!({ "code": "B10", "name": "Grade 5, pack", "sale_unit": "pack", "prices": { "1": 900 } });
    let pack = id(&shop.ok(&shop.owner, "POST", "/products", pack).await);
    let other =
        json!({ "code": "C1", "name": "Grade 6", "sale_unit": "pcs", "prices": { "1": 100 } });
    let other = id(&shop.ok(&shop.owner, "POST", "/products", other).await);
    let link = json!({ "base_product_id": 1, "units": 10 });
    shop.ok(&shop.owner, "PUT", &format!("/products/{pack}/link"), link)
        .await;
    let book = shop.book(None).await;
    assert_eq!(shop.look(&book).await["free_qty"], Value::Null);
    let code = async |product: i64| {
        let version = shop.count(&book, "version").await;
        let body = json!({ "name": "Grade 5, new", "about": "", "message": "", "price_cents": null,
                           "expected_on": null, "product_id": product, "version": version });
        shop.ok(&shop.owner, "PUT", &book, body).await;
        shop.count(&book, "free_qty").await
    };
    assert_eq!(code(1).await, 0);
    let bought = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 100,
                         "unit_cost_cents": 50, "seen_qty": 0 });
    shop.ok(&shop.owner, "POST", "/stock-adjustments", bought)
        .await;
    let order = async |product: i64, customer: i64, qty: i64| {
        shop.says(&book, customer, json!(qty), 0).await;
        let wishes = json!({ "product_id": product,
                             "customers": [{ "customer_id": customer, "qty": qty }] });
        let make = format!("{book}/orders");
        let made = shop.ok(&shop.clerk, "POST", &make, wishes).await;
        made["orders"][0]["order_id"].as_i64().unwrap()
    };

    let first = order(1, 1, 10).await;
    assert_eq!(shop.count(&book, "free_qty").await, 90);
    assert_eq!(code(pack).await, 9);
    let second = order(pack, 2, 3).await;
    assert_eq!(shop.count(&book, "free_qty").await, 6);
    assert_eq!(code(1).await, 60);
    // What was sent has left the stock and is not needed any more.
    let sale = json!({ "customer_id": 1, "order_id": first, "paid_cents": 400,
                       "lines": [{ "product_id": 1, "qty": 4 }] });
    shop.ok(&shop.clerk, "POST", "/sales", sale).await;
    assert_eq!(shop.count(&book, "free_qty").await, 60);
    assert_eq!(code(pack).await, 6);
    // Another book takes nothing from these.
    assert_eq!(code(other).await, 0);
    assert_eq!(code(1).await, 60);
    // The customer does not want the rest, or does after all.
    let settle = format!("/orders/{first}/settled");
    for (settled, free) in [(true, 66), (false, 60)] {
        shop.ok(&shop.clerk, "POST", &settle, json!({ "settled": settled }))
            .await;
        assert_eq!(shop.count(&book, "free_qty").await, free);
    }
    let cancel = format!("/orders/{second}/cancel");
    shop.ok(&shop.clerk, "POST", &cancel, json!({ "reason": "enough" }))
        .await;
    assert_eq!(shop.count(&book, "free_qty").await, 90);
    // The rest goes with a later order: until it is sold it is still to be taken, and then it is
    // not taken twice.
    let again = json!({ "customer_id": 1, "lines": [{ "product_id": 1, "qty": 6 }] });
    let again = shop.ok(&shop.clerk, "POST", "/orders", again).await;
    assert_eq!(shop.count(&book, "free_qty").await, 90);
    // In parts: what is sent comes off, and the others go on waiting.
    for qty in [1, 5] {
        let sale = json!({ "customer_id": 1, "order_id": again["id"], "paid_cents": qty * 100,
                           "seen_sales": i32::from(qty == 5),
                           "lines": [{ "product_id": 1, "qty": qty }] });
        shop.ok(&shop.clerk, "POST", "/sales", sale).await;
        assert_eq!(shop.count(&book, "free_qty").await, 90, "{qty} sent");
    }
}

/// What went stays what it was when a pack holds another number later. The same code stays the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_pack_that_went_keeps_its_pieces_when_it_holds_others_later() {
    let shop = Shop::open().await;
    let pack = json!({ "code": "B6", "name": "Grade 5, pack", "sale_unit": "pack", "prices": { "1": 900 } });
    let pack = id(&shop.ok(&shop.owner, "POST", "/products", pack).await);
    let holds = async |units: i64| {
        let link = json!({ "base_product_id": 1, "units": units });
        let path = format!("/products/{pack}/link");
        shop.ok(&shop.owner, "PUT", &path, link).await;
    };
    holds(6).await;
    let bought = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 100,
                         "unit_cost_cents": 50, "seen_qty": 0 });
    shop.ok(&shop.owner, "POST", "/stock-adjustments", bought)
        .await;
    let sell = async |customer: i64, order: Value, product: i64, qty: i64| {
        let price = if product == pack { 900 } else { 100 };
        let mut sale = json!({ "customer_id": customer, "paid_cents": qty * price,
                               "lines": [{ "product_id": product, "qty": qty }] });
        if order.is_number() {
            sale["order_id"] = order;
        }
        shop.ok(&shop.clerk, "POST", "/sales", sale).await;
    };
    // Ten single books: four go, and the other six as a pack in another sale.
    let singles = shop.book(Some(1)).await;
    // Two packs: one goes, and the other in another sale.
    let packs = shop.book(Some(pack)).await;
    for (book, product, customer, qty, first) in [(&singles, 1, 1, 10, 4), (&packs, pack, 2, 2, 1)]
    {
        shop.says(book, customer, json!(qty), 0).await;
        let wishes = json!({ "product_id": product,
                             "customers": [{ "customer_id": customer, "qty": qty }] });
        let make = format!("{book}/orders");
        let made = shop.ok(&shop.clerk, "POST", &make, wishes).await;
        let order = made["orders"][0]["order_id"].clone();
        sell(customer, order, product, first).await;
        sell(customer, Value::Null, pack, 1).await;
    }
    // 100 - 10 - 12 are here, and nobody waits for any.
    let path = format!("/products/{pack}/recent-sales");
    let sold = shop.ok(&shop.clerk, "GET", &path, Value::Null).await;
    assert_eq!(sold.as_array().unwrap().len(), 3);
    for units in [6, 2, 13, 1, 78, 79, 10_000] {
        holds(units).await;
        assert_eq!(shop.ok(&shop.clerk, "GET", &path, Value::Null).await, sold);
        assert_eq!(shop.count(&singles, "free_qty").await, 78, "{units}");
        assert_eq!(shop.count(&packs, "free_qty").await, 78 / units, "{units}");
    }
}

/// The numbers customers want count in the unit of the book's code. Whoever changes it has seen all
/// of them, and whoever writes one down has seen the code.
#[tokio::test(flavor = "multi_thread")]
async fn no_wish_changes_its_unit_unseen() {
    let shop = Shop::open().await;
    let pack = json!({ "code": "B10", "name": "Grade 5, pack", "sale_unit": "pack", "prices": { "1": 900 } });
    let pack = id(&shop.ok(&shop.owner, "POST", "/products", pack).await);
    let body = json!({ "name": "Caf\u{e9}", "product_id": 1 });
    let made = shop.ok(&shop.owner, "POST", "/new-books", body).await;
    assert_eq!(made["version"], 1);
    let book = format!("/new-books/{}", made["id"]);
    let change = |name: &str, product: Value, version: i64| {
        json!({ "name": name, "about": "", "message": "", "price_cents": null,
                "expected_on": null, "product_id": product, "version": version })
    };
    // The same letters in another spelling change nothing, and the answer says so.
    let same = change("Cafe\u{301}", json!(1), 1);
    let saved = shop.ok(&shop.owner, "PUT", &book, same).await;
    assert_eq!(saved["version"], 1);

    // A colleague writes down four while the owner has the book open.
    shop.says(&book, 1, json!(4), 0).await;
    let path = |seen: i64| format!("{book}?seen_waiting_qty={seen}");
    let packs = change("Caf\u{e9}", json!(pack), 1);
    let (status, answer) = shop.ask(&shop.owner, "PUT", &path(0), packs).await;
    assert_eq!((status, &answer["error"]), (409, &json!("waiting_changed")));
    assert_eq!(answer["detail"]["seen_waiting_qty"], 4);
    assert_eq!(shop.count(&book, "product_id").await, 1);
    // Other changes do not depend on it.
    let named = change("Grade 5", json!(1), 1);
    let saved = shop.ok(&shop.owner, "PUT", &path(0), named).await;
    assert_eq!(saved["version"], 2);
    let packs = change("Grade 5", json!(pack), 2);
    let saved = shop.ok(&shop.owner, "PUT", &path(4), packs.clone()).await;
    assert_eq!(saved["version"], 3);
    // Sent again after a lost answer, also when somebody ordered meanwhile.
    shop.says(&book, 2, json!(1), 0).await;
    let again = shop.ok(&shop.owner, "PUT", &path(4), packs).await;
    assert_eq!(again["version"], 3);

    // The other way round: the clerk still sees single books.
    let wants = json!({ "answer": "order", "qty": 6, "note": "", "seen_answers": 1 });
    let answer = |seen: i64| format!("{book}/customers/1/answer?seen_product_id={seen}");
    let detail = shop
        .refused("POST", &answer(1), wants, "code_changed")
        .await;
    assert_eq!(detail["seen_product_id"], pack);
    let later = json!({ "answer": "later", "qty": null, "note": "", "seen_answers": 1 });
    shop.ok(&shop.clerk, "POST", &answer(1), later).await;
    let wants = json!({ "answer": "order", "qty": 6, "note": "", "seen_answers": 2 });
    shop.ok(&shop.clerk, "POST", &answer(pack), wants.clone())
        .await;
    // Sent again, it is the answer that is there.
    shop.ok(&shop.clerk, "POST", &answer(1), wants).await;
}

/// What nobody found never left the shop, so the customer still waits for it.
#[tokio::test]
async fn goods_nobody_found_are_still_kept_for_the_customer() {
    let shop = Shop::open().await;
    let book = shop.book(Some(1)).await;
    let bought = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 100,
                         "unit_cost_cents": 50, "seen_qty": 0 });
    shop.ok(&shop.owner, "POST", "/stock-adjustments", bought)
        .await;
    shop.says(&book, 1, json!(10), 0).await;
    let wishes = json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 10 }] });
    let made = shop
        .ok(&shop.clerk, "POST", &format!("{book}/orders"), wishes)
        .await;
    let order = &made["orders"][0]["order_id"];
    let sale = json!({ "customer_id": 1, "order_id": order, "paid_cents": 400,
                       "lines": [{ "product_id": 1, "qty": 4 }] });
    shop.ok(&shop.clerk, "POST", "/sales", sale).await;
    assert_eq!(shop.count(&book, "free_qty").await, 90);
    // The rest is bought without the order.
    let sale = json!({ "customer_id": 1, "paid_cents": 600,
                       "lines": [{ "product_id": 1, "qty": 6 }] });
    let sale = id(&shop.ok(&shop.clerk, "POST", "/sales", sale).await);
    assert_eq!(shop.count(&book, "free_qty").await, 90);
    let line = &shop.look(&format!("/sales/{sale}")).await["lines"][0]["id"];
    let wish = json!({ "sale_id": sale, "reason": "not_found",
                       "less": [{ "sale_line_id": line, "qty": 6, "seen_returned_qty": 0 }] });
    let wish = id(&shop.ok(&shop.clerk, "POST", "/corrections", wish).await);
    let approve = format!("/corrections/{wish}/approve");
    shop.ok(
        &shop.owner,
        "POST",
        &approve,
        json!({ "seen_refund_cents": 600 }),
    )
    .await;
    assert_eq!(shop.count(&book, "free_qty").await, 90);
}

/// What was bought beside the order comes off its rest, but only as far as it left the shop.
#[tokio::test]
async fn only_the_part_that_was_found_comes_off_what_is_kept() {
    let shop = Shop::open().await;
    let book = shop.book(Some(1)).await;
    let bought = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 100,
                         "unit_cost_cents": 50, "seen_qty": 0 });
    shop.ok(&shop.owner, "POST", "/stock-adjustments", bought)
        .await;
    shop.says(&book, 1, json!(10), 0).await;
    let wishes = json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 10 }] });
    let made = shop
        .ok(&shop.clerk, "POST", &format!("{book}/orders"), wishes)
        .await;
    let order = &made["orders"][0]["order_id"];
    // One of the four on the order is not found, and two of the five that are bought beside it.
    for (order, qty, gone) in [(order, 4, 1), (&Value::Null, 5, 2)] {
        let sale = json!({ "customer_id": 1, "order_id": order, "paid_cents": qty * 100,
                           "lines": [{ "product_id": 1, "qty": qty }] });
        let sale = id(&shop.ok(&shop.clerk, "POST", "/sales", sale).await);
        assert_eq!(shop.count(&book, "free_qty").await, 90);
        let line = &shop.look(&format!("/sales/{sale}")).await["lines"][0]["id"];
        let wish = json!({ "sale_id": sale, "reason": "not_found",
                           "less": [{ "sale_line_id": line, "qty": gone, "seen_returned_qty": 0 }] });
        let wish = id(&shop.ok(&shop.clerk, "POST", "/corrections", wish).await);
        let approve = format!("/corrections/{wish}/approve");
        let seen = json!({ "seen_refund_cents": gone * 100 });
        shop.ok(&shop.owner, "POST", &approve, seen).await;
        assert_eq!(shop.count(&book, "free_qty").await, 90);
    }
}

/// A pack that went counts for the goods that were in it, and not also for those it is linked to
/// later.
#[tokio::test(flavor = "multi_thread")]
async fn a_pack_that_went_counts_for_its_goods_of_that_day_only() {
    let shop = Shop::open().await;
    let product = async |code: &str, price: i64| {
        let body =
            json!({ "code": code, "name": code, "sale_unit": "pcs", "prices": { "1": price } });
        id(&shop.ok(&shop.owner, "POST", "/products", body).await)
    };
    let (other, pack) = (product("B2", 100).await, product("B6", 900).await);
    let link = async |base: i64| {
        let link = json!({ "base_product_id": base, "units": 6 });
        let path = format!("/products/{pack}/link");
        shop.ok(&shop.owner, "PUT", &path, link).await;
    };
    link(1).await;
    let mut books = Vec::new();
    for product in [1, other] {
        let bought = json!({ "shop_id": 1, "product_id": product, "reason": "opening",
                             "qty_change": 50, "unit_cost_cents": 50, "seen_qty": 0 });
        shop.ok(&shop.owner, "POST", "/stock-adjustments", bought)
            .await;
        let book = shop.book(Some(product)).await;
        shop.says(&book, 1, json!(10), 0).await;
        let wishes = json!({ "product_id": product,
                             "customers": [{ "customer_id": 1, "qty": 10 }] });
        let make = format!("{book}/orders");
        let made = shop.ok(&shop.clerk, "POST", &make, wishes).await;
        let sale = json!({ "customer_id": 1, "order_id": made["orders"][0]["order_id"],
                           "paid_cents": 400, "lines": [{ "product_id": product, "qty": 4 }] });
        shop.ok(&shop.clerk, "POST", "/sales", sale).await;
        books.push(book);
    }
    let sale = json!({ "customer_id": 1, "paid_cents": 900,
                       "lines": [{ "product_id": pack, "qty": 1 }] });
    shop.ok(&shop.clerk, "POST", "/sales", sale).await;
    // Of the first all ten went. Of the other six are still to go.
    let path = format!("/products/{pack}/recent-sales?customer_id=1");
    let sold = shop.ok(&shop.clerk, "GET", &path, Value::Null).await;
    assert_eq!(sold.as_array().unwrap().len(), 1);
    for base in [1, other, 1, other] {
        link(base).await;
        assert_eq!(shop.ok(&shop.clerk, "GET", &path, Value::Null).await, sold);
        assert_eq!(shop.count(&books[0], "free_qty").await, 40);
        assert_eq!(shop.count(&books[1], "free_qty").await, 40);
    }
}
