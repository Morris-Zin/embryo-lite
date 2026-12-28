//! Photos: who may see one, that none is lost or kept twice, and that a backup has them all.

mod common;

use std::fs;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::Database;
use common::lab::{Setup, id};
use embryo_lite::{App, admin, photo_copies, router};
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A picture that no other number gives.
fn jpeg(number: u8, width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    let photo = RgbImage::from_fn(width, height, |x, _| Rgb([number, (x / 8) as u8, 90]));
    JpegEncoder::new(&mut bytes).encode_image(&photo).unwrap();
    bytes
}

struct Shops {
    db: Database,
    app: Router,
    owner: String,
    /// In shop 1.
    clerk: String,
    /// In shop 1 too.
    colleague: String,
    /// In shop 2, with every right.
    neighbour: String,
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
        for code in ["A", "B"] {
            let body = json!({ "code": code, "name": format!("Shop {code}"), "history_days": 4 });
            setup.ok(&owner, "POST", "/shops", body).await;
        }
        let pen =
            json!({ "code": "PEN", "name": "Pen", "sale_unit": "pcs", "prices": { "1": 1_000 } });
        setup.ok(&owner, "POST", "/products", pen).await;
        for kind in ["customers", "suppliers"] {
            let body = json!({ "name": "Someone", "phone": "0912345678" });
            let path = format!("/parties/{kind}");
            setup.ok(&owner, "POST", &path, body).await;
        }
        for (name, shop) in [("clerk", 1), ("colleague", 1), ("neighbour", 2)] {
            let mut body =
                json!({ "username": name, "password": "long-password", "shop_ids": [shop] });
            if name == "neighbour" {
                for right in common::lab::rights(&db) {
                    body[right] = json!(true);
                }
            }
            setup.ok(&owner, "POST", "/staff", body).await;
        }
        let owner = setup.login("owner", Some(1)).await;
        let clerk = setup.login("clerk", None).await;
        let colleague = setup.login("colleague", None).await;
        let neighbour = setup.login("neighbour", None).await;
        Self {
            db,
            app,
            owner,
            clerk,
            colleague,
            neighbour,
        }
    }

    async fn ask(
        &self,
        token: &str,
        method: &str,
        path: &str,
        kind: &str,
        body: Vec<u8>,
    ) -> (u16, String, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", kind)
            .body(Body::from(body))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let kind = response.headers().get("content-type");
        let kind = kind.map_or(String::new(), |kind| kind.to_str().unwrap().to_owned());
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, kind, bytes.to_vec())
    }

    async fn send(&self, token: &str, path: &str, photo: Vec<u8>) -> (u16, Value) {
        let (status, _, body) = self.ask(token, "POST", path, "image/jpeg", photo).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// The number of a photo that was just sent.
    async fn photo(&self, token: &str, path: &str, number: u8) -> i64 {
        let (status, answer) = self.send(token, path, jpeg(number, 800, 600)).await;
        assert_eq!(status, 200, "{answer}");
        id(&answer)
    }

    async fn status(&self, token: &str, method: &str, path: &str) -> u16 {
        let kind = "application/json";
        self.ask(token, method, path, kind, Vec::new()).await.0
    }

    async fn list(&self, token: &str, path: &str) -> Vec<Value> {
        let kind = "application/json";
        let (status, _, body) = self.ask(token, "GET", path, kind, Vec::new()).await;
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, 200, "{path}: {body}");
        let photos = body.get("photos").unwrap_or(&body);
        photos.as_array().unwrap().clone()
    }

    async fn ids(&self, token: &str, path: &str) -> Vec<i64> {
        self.list(token, path).await.iter().map(id).collect()
    }

    fn setup(&self) -> Setup<'_> {
        Setup::new(&self.app, &self.db)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_photo_comes_back_as_it_was_sent_and_is_kept_once() {
    let shops = Shops::open().await;
    let sent = jpeg(1, 800, 600);
    let (status, answer) = shops.send(&shops.clerk, "/photos", sent.clone()).await;
    assert_eq!(
        (status, &answer["width"], &answer["height"]),
        (200, &json!(800), &json!(600))
    );
    let path = format!("/photos/{}", id(&answer));
    let (status, kind, whole) = shops.ask(&shops.clerk, "GET", &path, "", vec![]).await;
    assert_eq!((status, kind.as_str()), (200, "image/jpeg"));
    assert_eq!(whole, sent);
    let small = format!("{path}/small");
    let (status, _, small) = shops.ask(&shops.clerk, "GET", &small, "", vec![]).await;
    assert_eq!(status, 200);
    let small = image::load_from_memory(&small).unwrap();
    assert_eq!((small.width(), small.height()), (360, 270));

    // The answer got lost, and the app sends it again, even twice at once.
    let again = || shops.send(&shops.clerk, "/photos", sent.clone());
    let (one, other) = tokio::join!(again(), again());
    assert_eq!((id(&one.1), id(&other.1)), (id(&answer), id(&answer)));
    // Somebody else's photo is another one, even of the same thing.
    let (_, theirs) = shops.send(&shops.colleague, "/photos", sent).await;
    assert_ne!(id(&theirs), id(&answer));
}

#[tokio::test(flavor = "multi_thread")]
async fn anything_that_is_no_usable_photo_is_refused() {
    let shops = Shops::open().await;
    let clerk = &shops.clerk;
    let (status, answer) = shops.send(clerk, "/photos", b"<html>".to_vec()).await;
    assert_eq!((status, &answer["error"]), (422, &json!("invalid_photo")));
    let mut cut = jpeg(1, 800, 600);
    cut.truncate(300);
    assert_eq!(shops.send(clerk, "/photos", cut).await.0, 422);
    let (status, answer) = shops.send(clerk, "/photos", vec![0; 1_600_000]).await;
    assert_eq!((status, &answer["error"]), (413, &json!("too_large")));
    let png = shops
        .ask(clerk, "POST", "/photos", "image/png", vec![1])
        .await;
    assert_eq!(png.0, 415);
    let (status, _) = shops.send("nobody", "/photos", jpeg(1, 9, 9)).await;
    assert_eq!(status, 401);
    for wrong in [
        "?for=product",
        "?of=1",
        "?for=nothing&of=1",
        "?for=sale&of=99",
    ] {
        let path = format!("/photos{wrong}");
        let (status, answer) = shops.send(clerk, &path, jpeg(1, 9, 9)).await;
        assert!([422, 404].contains(&status), "{wrong}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_photo_is_seen_by_whoever_sees_its_voucher_and_by_nobody_else() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let photo = shops.photo(&shops.clerk, "/photos", 1).await;
    let path = format!("/photos/{photo}");
    // While it waits, only the one who sent it sees it. Not even the owner knows of it.
    for (token, expected) in [
        (&shops.clerk, 200),
        (&shops.colleague, 404),
        (&shops.neighbour, 404),
        (&shops.owner, 404),
    ] {
        assert_eq!(shops.status(token, "GET", &path).await, expected);
    }

    let rent = json!({ "category": "Rent", "amount_cents": 500, "photos": [photo] });
    let rent = id(&setup.ok(&shops.clerk, "POST", "/expenses", rent).await);
    let of = format!("/photos?for=expense&of={rent}");
    assert_eq!(shops.ids(&shops.clerk, &of).await, [photo]);
    assert_eq!(shops.ids(&shops.owner, &of).await, [photo]);
    for (token, expected) in [
        (&shops.clerk, 200),
        (&shops.colleague, 404),
        (&shops.neighbour, 404),
        (&shops.owner, 200),
    ] {
        for path in [&path, &format!("{path}/small"), &of] {
            assert_eq!(shops.status(token, "GET", path).await, expected, "{path}");
        }
        let seen = shops.ids(token, "/photos/recent").await;
        assert_eq!(seen.len(), usize::from(expected == 200));
    }
    // With the right to see everyone's vouchers, everyone's photos too.
    shops
        .db
        .run("UPDATE users SET can_see_all_vouchers = true WHERE username = 'colleague'");
    assert_eq!(shops.status(&shops.colleague, "GET", &path).await, 200);
    // Vouchers leave the history after some days, and so do their photos.
    shops
        .db
        .run("UPDATE expenses SET business_date = business_date - 30");
    assert_eq!(shops.status(&shops.clerk, "GET", &path).await, 404);
    assert_eq!(shops.status(&shops.owner, "GET", &path).await, 200);
    assert!(shops.ids(&shops.clerk, "/photos/recent").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_purchase_shows_its_photo_only_to_whoever_sees_what_it_cost() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let photo = shops.photo(&shops.clerk, "/photos", 1).await;
    let buy = |replaces: Option<i64>, photos: &[i64]| {
        json!({ "supplier_id": 1, "photos": photos, "replaces_id": replaces,
                "reason": replaces.map(|_| "typed wrong"),
                "lines": [{ "product_id": 1, "qty": 2, "unit_price_cents": 300 }] })
    };
    let bought = setup
        .ok(&shops.clerk, "POST", "/purchases", buy(None, &[photo]))
        .await;
    let path = format!("/photos/{photo}");
    shops
        .db
        .run("UPDATE users SET can_see_all_vouchers = true WHERE username = 'colleague'");
    assert_eq!(shops.status(&shops.clerk, "GET", &path).await, 200);
    assert_eq!(shops.status(&shops.colleague, "GET", &path).await, 404);
    shops
        .db
        .run("UPDATE users SET can_see_costs = true WHERE username = 'colleague'");
    assert_eq!(shops.status(&shops.colleague, "GET", &path).await, 200);

    // The corrected purchase shows the same paper, and what was added to it.
    let another = shops.photo(&shops.clerk, "/photos", 2).await;
    let right = buy(Some(id(&bought)), &[another]);
    let right = setup.ok(&shops.clerk, "POST", "/purchases", right).await;
    let of = format!("/photos?for=purchase&of={}", id(&right));
    assert_eq!(shops.ids(&shops.clerk, &of).await, [photo, another]);
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_reaches_a_photo_by_naming_it_on_a_voucher_of_their_own() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let photo = shops.photo(&shops.clerk, "/photos", 1).await;
    let rent = |photo: i64| json!({ "category": "Rent", "amount_cents": 5, "photos": [photo] });
    let expense = |token: &str, photo: i64| {
        let body = rent(photo).to_string();
        let request = Request::post("/expenses")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("idempotency-key", format!("photo-test-{token}-{photo}"))
            .body(Body::from(body))
            .unwrap();
        let app = shops.app.clone();
        async move { app.oneshot(request).await.unwrap().status() }
    };
    let refused = StatusCode::UNPROCESSABLE_ENTITY;
    assert_eq!(expense(&shops.neighbour, photo).await, refused);
    assert_eq!(expense(&shops.neighbour, 12345).await, refused);
    let count = "SELECT COUNT(*) FROM expenses";
    let saved = |shops: &Shops| shops.db.query(count, |row| row.get::<_, i64>(0))[0];
    assert_eq!(saved(&shops), 0);

    setup
        .ok(&shops.clerk, "POST", "/expenses", rent(photo))
        .await;
    // It belongs to a voucher now, so a colleague who knows the number cannot take it either.
    assert_eq!(expense(&shops.colleague, photo).await, refused);
    // The one who sent it can name it again: one page can hold several orders.
    let order = json!({ "customer_id": 1, "photos": [photo] });
    let order = setup.ok(&shops.clerk, "POST", "/orders", order).await;
    let of = format!("/photos?for=order&of={}", id(&order));
    // Everyone who handles orders sees it now, because it is part of an order.
    assert_eq!(shops.ids(&shops.colleague, &of).await, [photo]);
    let path = format!("/photos/{photo}");
    assert_eq!(shops.status(&shops.colleague, "GET", &path).await, 200);
    assert_eq!(shops.status(&shops.neighbour, "GET", &path).await, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_payment_shows_the_photos_of_its_sale_too() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let (first, later) = (
        shops.photo(&shops.clerk, "/photos", 1).await,
        shops.photo(&shops.clerk, "/photos", 2).await,
    );
    let sale = json!({ "customer_id": 1, "paid_cents": 400, "due_cents": 600, "photos": [first],
                       "lines": [{ "product_id": 1, "qty": 1 }] });
    let sale = id(&setup.ok(&shops.clerk, "POST", "/sales", sale).await);
    let rest = json!({ "amount_cents": 600, "photos": [later] });
    let path = format!("/sales/{sale}/receipts");
    setup.ok(&shops.clerk, "POST", &path, rest).await;
    let receipts = setup
        .ok(&shops.owner, "GET", "/receipts", Value::Null)
        .await;
    let of = format!("/photos?for=receipt&of={}", id(&receipts[0]));
    assert_eq!(shops.ids(&shops.owner, &of).await, [later, first]);
    let of = format!("/photos?for=receipt&of={}", id(&receipts[1]));
    assert_eq!(shops.ids(&shops.owner, &of).await, [first]);
}

/// Money for all that a customer owes belongs to no single sale. Its photo, such as a picture of
/// the transfer, has to be found all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_payment_for_several_sales_shows_its_photo_too() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    for _ in 0..2 {
        let sale = json!({ "customer_id": 1, "paid_cents": 0, "due_cents": 1_000,
                           "lines": [{ "product_id": 1, "qty": 1 }] });
        let sale = id(&setup.ok(&shops.clerk, "POST", "/sales", sale).await);
        let of = format!("/photos?for=sale&of={sale}");
        shops.photo(&shops.clerk, &of, 2).await;
    }
    let money = json!({ "amount_cents": 1_500, "seen_due_cents": 2_000 });
    let path = "/customers/1/receipts";
    let receipt = id(&setup.ok(&shops.owner, "POST", path, money).await);
    let of = format!("/photos?for=receipt&of={receipt}");
    let photo = shops.photo(&shops.owner, &of, 1).await;
    assert_eq!(shops.ids(&shops.owner, &of).await, [photo]);
    // Those of the sales it paid for stay with them.
    let count = format!("/photos/counts?for=receipt&of={receipt}");
    let count = setup.ok(&shops.owner, "GET", &count, Value::Null).await;
    assert_eq!(count, json!({ receipt.to_string(): 1 }));
    let all = "/photos/recent?for=receipt";
    let all = setup.ok(&shops.owner, "GET", all, Value::Null).await;
    assert_eq!(all["photos"][0]["id"], photo);
    // Also after it was undone.
    let void = format!("/receipts/{receipt}/void");
    let reason = json!({ "reason": "Typed twice" });
    setup.ok(&shops.owner, "POST", &void, reason).await;
    assert_eq!(shops.ids(&shops.owner, &of).await, [photo]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_still_sees_what_was_taken_off() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let rent = json!({ "category": "Rent", "amount_cents": 500 });
    let rent = id(&setup.ok(&shops.clerk, "POST", "/expenses", rent).await);
    let of = format!("/photos?for=expense&of={rent}");
    let photo = shops.photo(&shops.clerk, &of, 1).await;
    let off = format!("/photos/{photo}?for=expense&of={rent}");
    let path = format!("/photos/{photo}");
    assert_eq!(
        shops.list(&shops.clerk, &of).await[0]["may_remove"],
        json!(true)
    );
    shops
        .db
        .run("UPDATE users SET can_see_all_vouchers = true WHERE username = 'colleague'");
    assert_eq!(
        shops.list(&shops.colleague, &of).await[0]["may_remove"],
        json!(false)
    );
    assert_eq!(shops.status(&shops.colleague, "DELETE", &off).await, 403);
    // Only on the same day.
    let day = |by: i64| format!("UPDATE photo_links SET business_date = business_date + {by}");
    shops.db.run(&day(-1));
    assert_eq!(shops.status(&shops.clerk, "DELETE", &off).await, 403);
    shops.db.run(&day(1));
    for _ in 0..2 {
        assert_eq!(shops.status(&shops.clerk, "DELETE", &off).await, 200);
    }
    assert!(shops.ids(&shops.clerk, &of).await.is_empty());
    assert_eq!(shops.status(&shops.clerk, "GET", &path).await, 404);
    let kept = &shops.list(&shops.owner, &of).await[0];
    assert_eq!(kept["removed_by"], "clerk");
    assert_eq!(shops.status(&shops.owner, "GET", &path).await, 200);
    // Sent again, it is there again.
    assert_eq!(shops.photo(&shops.clerk, &of, 1).await, photo);
    assert_eq!(shops.ids(&shops.clerk, &of).await, [photo]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_photo_stands_for_the_product() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let of = "/photos?for=product&of=1";
    let shown = || async {
        let product = setup
            .ok(&shops.clerk, "GET", "/products/1", Value::Null)
            .await;
        product["photo_url"].clone()
    };
    let (status, answer) = shops.send(&shops.clerk, of, jpeg(1, 9, 9)).await;
    assert_eq!(
        (status, &answer["detail"]["right"]),
        (403, &json!("can_change_prices"))
    );
    let one = shops.photo(&shops.owner, of, 1).await;
    let two = shops.photo(&shops.owner, of, 2).await;
    assert_eq!(shown().await, format!("photos/{one}"));
    assert_eq!(shops.ids(&shops.neighbour, of).await, [one, two]);
    let path = format!("/photos/{one}/small");
    assert_eq!(shops.status(&shops.neighbour, "GET", &path).await, 200);

    let path = format!("/products/1/photos/{two}/first");
    assert_eq!(shops.status(&shops.clerk, "PUT", &path).await, 403);
    assert_eq!(shops.status(&shops.owner, "PUT", &path).await, 200);
    assert_eq!(shown().await, format!("photos/{two}"));
    assert_eq!(shops.ids(&shops.clerk, of).await, [two, one]);
    // The next one takes its place, and after the last one there is none.
    for (photo, left) in [(two, json!(format!("photos/{one}"))), (one, Value::Null)] {
        let off = format!("/photos/{photo}?for=product&of=1");
        assert_eq!(shops.status(&shops.owner, "DELETE", &off).await, 200);
        assert_eq!(shown().await, left);
    }
    let gone = format!("/products/1/photos/{one}/first");
    assert_eq!(shops.status(&shops.owner, "PUT", &gone).await, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_photo_that_nothing_names_goes_after_a_month() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let kept = shops.photo(&shops.clerk, "/photos", 1).await;
    let rent = json!({ "category": "Rent", "amount_cents": 500, "photos": [kept] });
    setup.ok(&shops.clerk, "POST", "/expenses", rent).await;
    let unused = shops.photo(&shops.clerk, "/photos", 2).await;
    let fresh = shops.photo(&shops.clerk, "/photos", 3).await;
    shops.db.run(&format!(
        "UPDATE photos SET created_at = created_at - 31 * 86400 WHERE id <> {fresh}"
    ));
    // Whoever sends the next one tidies up.
    let next = shops.photo(&shops.clerk, "/photos", 4).await;
    for (photo, expected) in [(kept, 200), (unused, 404), (fresh, 200), (next, 200)] {
        let path = format!("/photos/{photo}");
        assert_eq!(shops.status(&shops.clerk, "GET", &path).await, expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_list_of_all_photos_goes_on_where_it_ended() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let mut sent = Vec::new();
    for part in 0..5 {
        let mut photos = Vec::new();
        for number in 0..15 {
            photos.push(
                shops
                    .photo(&shops.clerk, "/photos", part * 15 + number)
                    .await,
            );
        }
        let body =
            json!({ "category": format!("Rent {part}"), "amount_cents": 5, "photos": photos });
        setup.ok(&shops.clerk, "POST", "/expenses", body).await;
        sent.extend(photos);
    }
    sent.reverse();
    let mut seen = Vec::new();
    let mut path = "/photos/recent?for=expense".to_owned();
    loop {
        let part = setup.ok(&shops.clerk, "GET", &path, Value::Null).await;
        let photos = part["photos"].as_array().unwrap();
        assert!(photos.len() <= 60);
        assert!(photos.iter().all(|photo| photo["title"].is_string()));
        seen.extend(photos.iter().map(id));
        match part["before"].as_i64() {
            Some(before) => path = format!("/photos/recent?for=expense&before={before}"),
            None => break,
        }
    }
    assert_eq!(seen, sent);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_has_every_photo_once_and_brings_it_back() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let folder = tempfile::tempdir().unwrap();
    let photo = shops.photo(&shops.clerk, "/photos", 1).await;
    // It may still be deleted.
    let save = || photo_copies::save(&shops.db.address, folder.path()).unwrap();
    assert_eq!(save(), (0, 0));
    let rent = json!({ "category": "Rent", "amount_cents": 500, "photos": [photo] });
    setup.ok(&shops.clerk, "POST", "/expenses", rent).await;
    assert_eq!([save(), save()], [(1, 0), (0, 0)]);
    let restore = || photo_copies::restore(&shops.db.address, folder.path());
    assert_eq!(restore().unwrap(), (0, 0));

    let small = format!("/photos/{photo}/small");
    let before = shops.ask(&shops.clerk, "GET", &small, "", vec![]).await;
    shops.db.run("DELETE FROM photo_files");
    assert_eq!(shops.status(&shops.clerk, "GET", &small).await, 404);
    assert_eq!(restore().unwrap(), (1, 0));
    let after = shops.ask(&shops.clerk, "GET", &small, "", vec![]).await;
    assert!(before == after);

    let month = fs::read_dir(folder.path()).unwrap().next().unwrap();
    let file = fs::read_dir(month.unwrap().path()).unwrap().next().unwrap();
    let file = file.unwrap().path();
    // A file that was cut off is written again.
    fs::write(&file, "").unwrap();
    assert_eq!([save(), save()], [(1, 0), (0, 0)]);
    // A damaged one is not put in the place of the photo.
    shops.db.run("DELETE FROM photo_files");
    fs::write(&file, jpeg(9, 9, 9)).unwrap();
    assert_eq!(restore().unwrap(), (0, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn faces_are_for_the_door_and_photos_taken_there_for_the_manager() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let person = json!({ "name": "Someone", "shop_id": 1, "joined": "2020-01-01" });
    setup.ok(&shops.owner, "POST", "/people", person).await;
    let card = json!({ "card": "the card of person 1" });
    setup.ok(&shops.owner, "PUT", "/people/1/badge", card).await;
    let shown = json!({ "badge": "the card of person 1" });
    let face = shops
        .photo(&shops.owner, "/photos?for=person&of=1", 1)
        .await;
    let looked = setup.ok(&shops.clerk, "POST", "/attendance/look", shown);
    assert_eq!(looked.await["person"]["photo"], face);
    let face = format!("/photos/{face}/small");
    assert_eq!(shops.status(&shops.clerk, "GET", &face).await, 200);

    // It was scanned while the server was away, and the photo comes after it.
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let late = json!({ "action": "come", "badge": "the card of person 1", "at": now - 60,
                       "clock_sure": true });
    let late = id(&setup
        .ok(&shops.clerk, "POST", "/attendance/late", late)
        .await);
    let of = format!("/photos?for=late_scan&of={late}");
    let door = shops.photo(&shops.clerk, &of, 2).await;
    let (status, _) = shops.send(&shops.neighbour, &of, jpeg(3, 800, 600)).await;
    assert_ne!(status, 200);
    let list = "/attendance/late";
    let waiting = setup.ok(&shops.owner, "GET", list, Value::Null).await;
    assert_eq!(waiting[0]["photo"], door);
    let answer = format!("/attendance/late/{late}/answer");
    let yes = json!({ "allow": true });
    setup.ok(&shops.owner, "POST", &answer, yes).await;
    let days = setup.ok(&shops.owner, "GET", "/people/1/attendance", Value::Null);
    let days = days.await;
    let event = &days[0]["events"][0];
    assert_eq!(
        (&event["kind"], &event["photo"]),
        (&json!("late_came"), &json!(door))
    );
    let door = format!("/photos/{door}");
    assert_eq!(shops.status(&shops.owner, "GET", &door).await, 200);
    assert_eq!(shops.status(&shops.colleague, "GET", &door).await, 404);

    // One that comes after the answer belongs to that day too, and one taken off is gone.
    let second = shops.photo(&shops.clerk, &of, 4).await;
    let days = setup.ok(&shops.owner, "GET", "/people/1/attendance", Value::Null);
    let days = days.await;
    assert_eq!(days[0]["events"][0]["photo"], second);
    let kinds = "SELECT DISTINCT kind FROM photo_links WHERE kind <> 'person'";
    let kinds: Vec<String> = shops.db.query(kinds, |row| row.get(0));
    assert_eq!(kinds, ["attendance"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_leaves_in_another_shop_is_still_seen_by_the_manager_of_that_day() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let person = json!({ "name": "Someone", "shop_id": 2, "joined": "2020-01-01" });
    setup.ok(&shops.owner, "POST", "/people", person).await;
    let card = json!({ "card": "the card of person 1" });
    setup.ok(&shops.owner, "PUT", "/people/1/badge", card).await;
    let scan = |action: &str| json!({ "action": action, "badge": "the card of person 1" });
    let path = "/attendance/scan";
    setup.ok(&shops.neighbour, "POST", path, scan("come")).await;
    shops.db.run("UPDATE attendance SET came_at = came_at - 11");
    let left = setup.ok(&shops.clerk, "POST", path, scan("leave")).await;
    let of = format!("/photos?for=attendance&of={}", left["event_id"]);
    let photo = shops.photo(&shops.clerk, &of, 1).await;
    let day = setup.ok(&shops.neighbour, "GET", "/attendance", Value::Null);
    assert_eq!(day.await["people"][0]["left_photo"], photo);
    let photo = format!("/photos/{photo}");
    assert_eq!(shops.status(&shops.neighbour, "GET", &photo).await, 200);
}

/// A backup has no pictures of photos that still wait. They must not come back as numbers
/// without a picture, and one without a picture must not hold up the next backup.
#[tokio::test(flavor = "multi_thread")]
async fn a_photo_without_its_picture_gets_it_back_and_holds_nothing_up() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let folder = tempfile::tempdir().unwrap();
    let save = || photo_copies::save(&shops.db.address, folder.path()).unwrap();
    let waiting = shops.photo(&shops.clerk, "/photos", 1).await;
    shops.db.run("DELETE FROM photo_files");
    assert_eq!(shops.photo(&shops.clerk, "/photos", 1).await, waiting);
    let path = format!("/photos/{waiting}");
    assert_eq!(shops.status(&shops.clerk, "GET", &path).await, 200);
    shops.db.run("DELETE FROM photo_files");
    photo_copies::restore(&shops.db.address, folder.path()).unwrap();
    assert_eq!(shops.status(&shops.clerk, "GET", &path).await, 404);
    let mut photos = Vec::new();
    for number in 1..4 {
        photos.push(shops.photo(&shops.clerk, "/photos", number).await);
    }
    let rent = json!({ "category": "Rent", "amount_cents": 500, "photos": photos });
    setup.ok(&shops.clerk, "POST", "/expenses", rent).await;
    let lost = format!("DELETE FROM photo_files WHERE photo_id = {}", photos[1]);
    shops.db.run(&lost);
    assert_eq!([save(), save()], [(2, 1), (0, 1)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_photo_twice_in_one_voucher_is_there_once() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let (one, two) = (
        shops.photo(&shops.clerk, "/photos", 1).await,
        shops.photo(&shops.clerk, "/photos", 2).await,
    );
    let rent =
        json!({ "category": "Rent", "amount_cents": 500, "photos": [two, one, two, two, one] });
    let rent = id(&setup.ok(&shops.clerk, "POST", "/expenses", rent).await);
    let of = format!("/photos?for=expense&of={rent}");
    assert_eq!(shops.ids(&shops.clerk, &of).await, [two, one]);
    let path = format!("/photos/counts?for=expense&of={rent},{}", rent + 1);
    let two = json!({ rent.to_string(): 2 });
    for (who, seen) in [
        (&shops.clerk, two.clone()),
        (&shops.owner, two),
        (&shops.neighbour, json!({})),
    ] {
        assert_eq!(setup.ok(who, "GET", &path, Value::Null).await, seen);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_receiving_shop_sees_photos_of_goods_and_cash_on_the_way() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let goods = json!({ "supplier_id": 1,
        "lines": [{ "product_id": 1, "qty": 5, "unit_price_cents": 300 }] });
    setup.ok(&shops.owner, "POST", "/purchases", goods).await;
    let goods = json!({ "to_shop_id": 2, "lines": [{ "product_id": 1, "qty": 2 }] });
    let goods = id(&setup.ok(&shops.owner, "POST", "/transfers", goods).await);
    let cash = json!({ "direction": "out", "other_shop_id": 2, "amount_cents": 100, "note": "x" });
    let cash = id(&setup.ok(&shops.owner, "POST", "/cash-moves", cash).await);
    let goods = format!("/photos?for=transfer&of={goods}");
    let cash = format!("/photos?for=cash_move&of={cash}");
    let one = shops.photo(&shops.owner, &goods, 1).await;
    let two = shops.photo(&shops.owner, &cash, 2).await;
    let there = &shops.neighbour;
    assert_eq!(shops.ids(there, &goods).await, [one]);
    assert_eq!(shops.ids(there, &cash).await, [two]);
    assert_eq!(shops.ids(there, "/photos/recent").await, [two, one]);
    // Goods that nobody counted yet stay in view however old they are.
    shops
        .db
        .run("UPDATE transfers SET business_date = business_date - 30, last_date = last_date - 30");
    assert_eq!(shops.ids(there, &goods).await, [one]);
    shops
        .db
        .run("UPDATE transfer_lines SET left_qty = 0, left_cents = 0, received_qty = qty");
    assert_eq!(shops.status(there, "GET", &goods).await, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_photo_of_many_things_is_seen_through_any_of_them() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let photo = shops.photo(&shops.clerk, "/photos", 1).await;
    let order = json!({ "customer_id": 1, "photos": [photo] });
    setup.ok(&shops.clerk, "POST", "/orders", order).await;
    for _ in 0..60 {
        let rent = json!({ "category": "Rent", "amount_cents": 5, "photos": [photo] });
        setup.ok(&shops.clerk, "POST", "/expenses", rent).await;
    }
    let path = format!("/photos/{photo}");
    assert_eq!(shops.status(&shops.colleague, "GET", &path).await, 200);
}

/// Several phones add to one voucher in the same moment.
#[tokio::test(flavor = "multi_thread")]
async fn the_limit_holds_for_photos_at_the_same_moment() {
    let shops = Shops::open().await;
    let setup = shops.setup();
    let rent = json!({ "category": "Rent", "amount_cents": 500 });
    let rent = id(&setup.ok(&shops.clerk, "POST", "/expenses", rent).await);
    let of = format!("/photos?for=expense&of={rent}");
    for number in 0..19 {
        shops.photo(&shops.clerk, &of, number).await;
    }
    // Widens the moment between counting and saving.
    shops.db.run(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN PERFORM pg_sleep(0.3); RETURN NULL; END $$;
         CREATE CONSTRAINT TRIGGER slow AFTER INSERT ON photo_links
             INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow()",
    );
    let send = |number| shops.send(&shops.clerk, &of, jpeg(number, 80, 60));
    let (a, b, c, d) = tokio::join!(send(19), send(20), send(21), send(22));
    let kept = [a, b, c, d].iter().filter(|sent| sent.0 == 200).count();
    assert_eq!(kept, 1);
    assert_eq!(shops.ids(&shops.clerk, &of).await.len(), 20);
}
