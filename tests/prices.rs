//! The price list, changing many prices at once, and going back to a copy.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use common::Database;
use common::lab::{Ask, Setup, send};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};

const PEN: i64 = 1;
const DOZEN: i64 = 2;
const BOOK: i64 = 3;
const TAPE: i64 = 4;

const TYPED: &str = "/price-list/typed";
const PREVIEW: &str = "/price-list/preview";
const CHANGES: &str = "/price-list/changes";
const COPIES: &str = "/price-list/copies";

struct Shop {
    app: Router,
    db: Database,
    owner: String,
    asked: AtomicU64,
}

impl Shop {
    /// A pen, a dozen of it that costs less than twelve at price 1, a book and a tape.
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state);
        let owner = {
            let setup = Setup::new(&app, &db);
            let owner = setup.login("owner", None).await;
            let shop = json!({ "code": "A", "name": "Shop A" });
            setup.ok(&owner, "POST", "/shops", shop).await;
            for (code, brand, group, prices) in [
                ("PEN", "Blue", "Paper", json!({ "1": 100_000, "2": 90_000 })),
                ("PEN12", "Blue", "Paper", json!({ "1": 1_100_000 })),
                ("BOOK", "Red", "Paper", json!({ "1": 33_300, "3": 30_000 })),
                ("TAPE", "Red", "Tools", json!({ "1": 5_000 })),
            ] {
                let body = json!({ "code": code, "name": code, "sale_unit": "pcs", "brand": brand,
                                   "group": group, "prices": prices });
                setup.ok(&owner, "POST", "/products", body).await;
            }
            let link = json!({ "base_product_id": PEN, "units": 12 });
            let path = format!("/products/{DOZEN}/link");
            setup.ok(&owner, "PUT", &path, link).await;
            setup.login("owner", Some(1)).await
        };
        let asked = AtomicU64::new(0);
        Self {
            app,
            db,
            owner,
            asked,
        }
    }

    async fn ask(&self, who: &str, method: &'static str, path: &str, body: Value) -> (u16, Value) {
        let path = path.to_owned();
        let ask = Ask {
            name: "prices",
            who: 0,
            method,
            path,
            body,
        };
        let key = self.asked.fetch_add(1, Ordering::Relaxed);
        let answer = send(&self.app, who, &format!("prices-{key}"), &ask).await;
        (answer.status, answer.body)
    }

    async fn ok(&self, method: &'static str, path: &str, body: Value) -> Value {
        let (status, answer) = self.ask(&self.owner, method, path, body.clone()).await;
        assert_eq!(status, 200, "{method} {path} {body}: {answer}");
        answer
    }

    async fn refused(&self, path: &str, body: Value, status: u16, code: &str) -> Value {
        let answer = self.ask(&self.owner, "POST", path, body.clone()).await;
        assert_eq!(answer.0, status, "{path} {body}: {}", answer.1);
        assert_eq!(answer.1["error"], code, "{path} {body}: {}", answer.1);
        answer.1["detail"].clone()
    }

    async fn staff(&self, name: &str, rights: &[&str]) -> String {
        let mut body = json!({ "username": name, "password": "long-password", "shop_ids": [1] });
        for right in rights {
            body[right] = json!(true);
        }
        self.ok("POST", "/staff", body).await;
        Setup::new(&self.app, &self.db).login(name, Some(1)).await
    }

    /// The whole list by product number.
    async fn list(&self, who: &str) -> Value {
        let (status, answer) = self.ask(who, "GET", "/price-list", Value::Null).await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["more"], false);
        let mut list = json!({});
        for product in answer["products"].as_array().unwrap() {
            list[product["id"].to_string()] = product.clone();
        }
        list
    }

    async fn price(&self, product: i64, level: i64) -> Value {
        let shown = self
            .ok("GET", &format!("/products/{product}"), Value::Null)
            .await;
        shown["prices"][level.to_string()].clone()
    }

    async fn prices(&self) -> Vec<Value> {
        let mut prices = Vec::new();
        for product in [PEN, DOZEN, BOOK, TAPE] {
            let shown = self
                .ok("GET", &format!("/products/{product}"), Value::Null)
                .await;
            prices.push(json!([shown["prices"], shown["own_prices"]]));
        }
        prices
    }

    /// Looks at what a change does, and makes it.
    async fn change(&self, mut change: Value) -> (Value, Value) {
        let shown = self.ok("POST", PREVIEW, change.clone()).await;
        change["seen"] = shown["seen"].clone();
        let made = self.ok("POST", CHANGES, change).await;
        (shown, made)
    }
}

fn typed(product: i64, level: i64, seen: Value, price: Value) -> Value {
    json!({ "prices": [{ "product_id": product, "level": level, "seen_cents": seen,
                         "price_cents": price }] })
}

#[tokio::test]
async fn the_list_shows_what_the_newest_goods_cost() {
    let shop = Shop::open().await;
    let party = json!({ "name": "Someone", "phone": "0912345678" });
    shop.ok("POST", "/parties/suppliers", party).await;
    let opening = json!({ "shop_id": 1, "product_id": TAPE, "reason": "opening",
                          "qty_change": 3, "unit_cost_cents": 4_000, "seen_qty": 0 });
    shop.ok("POST", "/stock-adjustments", opening).await;
    let buy = |lines: Value, freight: i64| json!({ "supplier_id": 1, "freight_cents": freight, "lines": lines });
    let old = json!([{ "product_id": PEN, "qty": 10, "unit_price_cents": 1_000 }]);
    let old = shop.ok("POST", "/purchases", buy(old, 0)).await;
    // Three dozen and one free: 48 pens for 2,400,000 and 48,000 transport.
    let new = json!([{ "product_id": DOZEN, "qty": 3, "unit_price_cents": 800_000 },
                     { "product_id": DOZEN, "qty": 1, "unit_price_cents": 0, "foc": true }]);
    let new = shop.ok("POST", "/purchases", buy(new, 48_000)).await;

    let list = shop.list(&shop.owner).await;
    let day = list["1"]["cost"]["date"].clone();
    assert!(day.is_string());
    assert_eq!(
        list["1"]["cost"],
        json!({ "purchase_cents": 50_000, "transport_cents": 1_000, "total_cents": 51_000, "date": day })
    );
    assert_eq!(
        list["2"]["cost"],
        json!({ "purchase_cents": 600_000, "transport_cents": 12_000, "total_cents": 612_000, "date": day })
    );
    assert_eq!(list["2"]["base"], json!({ "id": PEN, "units": 12 }));
    assert_eq!(list["2"]["own_prices"], json!([1]));
    assert_eq!(
        list["2"]["prices"],
        json!({ "1": 1_100_000, "2": 1_080_000 })
    );
    assert_eq!(list["3"]["cost"], Value::Null);
    // Nobody knows how much of an opening cost was transport.
    assert_eq!(
        list["4"]["cost"],
        json!({ "purchase_cents": null, "transport_cents": null, "total_cents": 4_000, "date": null })
    );

    // The purchase before counts again when the newest one is undone.
    let undo = format!("/purchases/{}/void", new["id"]);
    shop.ok("POST", &undo, json!({ "reason": "typed wrong" }))
        .await;
    let list = shop.list(&shop.owner).await;
    assert_eq!(list["1"]["cost"]["total_cents"], 1_000);
    let undo = format!("/purchases/{}/void", old["id"]);
    shop.ok("POST", &undo, json!({ "reason": "typed wrong" }))
        .await;
    assert_eq!(
        shop.list(&shop.owner).await["1"]["cost"]["purchase_cents"],
        Value::Null
    );

    // Whoever may change prices does not learn what goods cost by that.
    let staff = shop.staff("wholesale", &["can_change_prices"]).await;
    let list = shop.list(&staff).await;
    assert_eq!(list["1"]["prices"]["1"], 100_000);
    assert_eq!(list["4"].get("cost"), None);
}

#[tokio::test]
async fn the_list_can_be_filtered() {
    let shop = Shop::open().await;
    for (query, codes) in [
        ("brand=Blue", vec!["PEN", "PEN12"]),
        ("brand=Red&group=Paper", vec!["BOOK"]),
        ("q=pen%2012", vec!["PEN12"]),
        ("brand=Green", vec![]),
    ] {
        let found = shop
            .ok("GET", &format!("/price-list?{query}"), Value::Null)
            .await;
        let found: Vec<&str> = found["products"]
            .as_array()
            .unwrap()
            .iter()
            .map(|product| product["code"].as_str().unwrap())
            .collect();
        assert_eq!(found, codes, "{query}");
    }
}

#[tokio::test]
async fn a_typed_price_is_saved_only_over_the_one_that_was_seen() {
    let shop = Shop::open().await;
    let saved = shop
        .ok("POST", TYPED, typed(PEN, 1, json!(100_000), json!(120_000)))
        .await;
    assert_eq!(saved["products"][0]["prices"]["1"], 120_000);
    // The same again, as after a lost answer.
    shop.ok("POST", TYPED, typed(PEN, 1, json!(100_000), json!(120_000)))
        .await;
    let other = typed(PEN, 1, json!(100_000), json!(110_000));
    let now = shop.refused(TYPED, other, 409, "price_changed").await;
    assert_eq!(
        now,
        json!({ "product_id": PEN, "level": 1, "seen_cents": 120_000 })
    );
    assert_eq!(shop.price(PEN, 1).await, 120_000);

    // A dozen gets its own price, and follows its piece again without one.
    let own = typed(DOZEN, 2, json!(1_080_000), json!(1_000_000));
    shop.ok("POST", TYPED, own).await;
    assert_eq!(shop.price(DOZEN, 2).await, 1_000_000);
    let none = typed(DOZEN, 2, json!(1_000_000), Value::Null);
    shop.ok("POST", TYPED, none.clone()).await;
    shop.ok("POST", TYPED, none).await;
    assert_eq!(shop.price(DOZEN, 2).await, 1_080_000);

    // All or nothing.
    let two = json!({ "prices": [
        { "product_id": TAPE, "level": 1, "seen_cents": 5_000, "price_cents": 6_000 },
        { "product_id": BOOK, "level": 1, "seen_cents": 1, "price_cents": 6_000 }] });
    shop.refused(TYPED, two, 409, "price_changed").await;
    assert_eq!(shop.price(TAPE, 1).await, 5_000);
    let odd = typed(PEN, 6, Value::Null, json!(1));
    shop.refused(TYPED, odd, 422, "invalid_price_level").await;
}

#[tokio::test]
async fn prices_rise_by_a_percentage_for_the_chosen_numbers() {
    let shop = Shop::open().await;
    let raise = json!({ "brands": ["Red"], "levels": [1], "percent_hundredths": 500,
                        "round_to_cents": 1_000 });
    let (shown, made) = shop.change(raise).await;
    // 333 Ks becomes 349.65, so 350. 50 Ks becomes 52.5, so it stays at 50.
    assert_eq!(
        (&shown["changed_prices"], &shown["same_prices"]),
        (&json!(1), &json!(1))
    );
    assert_eq!(made["changed_products"], 1);
    let line = &shown["lines"][0];
    assert_eq!(
        (&line["code"], &line["unit"]),
        (&json!("BOOK"), &json!("pcs"))
    );
    assert_eq!(
        line["prices"],
        json!([{ "level": 1, "old_cents": 33_300, "new_cents": 35_000, "follows": false }])
    );
    assert_eq!(shop.price(BOOK, 1).await, 35_000);
    assert_eq!(shop.price(BOOK, 3).await, 30_000, "another number");
    assert_eq!(shop.price(TAPE, 1).await, 5_000, "50 Ks can't rise to 52.5");
    assert_eq!(shop.price(PEN, 1).await, 100_000, "another brand");
}

#[tokio::test]
async fn a_dozen_rises_once_and_not_twice() {
    let shop = Shop::open().await;
    let raise = json!({ "brands": ["Blue"], "levels": [1, 2, 3, 4, 5],
                        "percent_hundredths": 1_000 });
    let (shown, _) = shop.change(raise).await;
    assert_eq!(shown["packs_left"], 0);
    // At price 2 it follows the pen, and has no price of its own afterwards either.
    assert_eq!(
        shop.prices().await[..2],
        [
            json!([{ "1": 110_000, "2": 99_000 }, null]),
            json!([{ "1": 1_210_000, "2": 1_188_000 }, [1]])
        ]
    );
    let follows = &shown["lines"][1]["prices"][1];
    assert_eq!(
        *follows,
        json!({ "level": 2, "old_cents": 1_080_000, "new_cents": 1_188_000, "follows": true })
    );

    // Only the pen: the dozen with its own price stays, and the person is told.
    let pen = json!({ "products": [PEN], "levels": [1, 2], "add_cents": 10_000 });
    let (shown, _) = shop.change(pen).await;
    assert_eq!(shown["packs_left"], 1);
    assert_eq!(shop.price(PEN, 1).await, 120_000);
    assert_eq!(shop.price(DOZEN, 1).await, 1_210_000);
    assert_eq!(shop.price(DOZEN, 2).await, 109_000 * 12);
    // Only the dozen, where it followed: it gets its own price.
    let dozen = json!({ "products": [DOZEN], "levels": [2], "set_cents": 1_250_000 });
    shop.change(dozen).await;
    assert_eq!(shop.price(DOZEN, 2).await, 1_250_000);
    assert_eq!(shop.price(PEN, 2).await, 109_000);
}

#[tokio::test]
async fn two_people_never_raise_prices_twice_unseen() {
    let shop = Shop::open().await;
    let mut raise = json!({ "all": true, "levels": [1], "percent_hundredths": 500 });
    let seen = shop.ok("POST", PREVIEW, raise.clone()).await["seen"].clone();
    shop.refused(CHANGES, raise.clone(), 422, "all_fields_required")
        .await;
    raise["seen"] = seen;
    shop.ok("POST", CHANGES, raise.clone()).await;
    let once = shop.prices().await;
    shop.refused(CHANGES, raise.clone(), 409, "prices_changed")
        .await;
    assert_eq!(shop.prices().await, once);
    let copies = shop.ok("GET", COPIES, Value::Null).await;
    assert_eq!(copies.as_array().unwrap().len(), 1, "a refusal keeps none");
    // The mark is of this change only.
    let mut other = json!({ "all": true, "levels": [1], "percent_hundredths": 500 });
    let seen = shop.ok("POST", PREVIEW, other.clone()).await["seen"].clone();
    other["percent_hundredths"] = json!(600);
    other["seen"] = seen;
    shop.refused(CHANGES, other, 409, "prices_changed").await;
}

#[tokio::test]
async fn an_answer_that_got_lost_does_not_raise_prices_again() {
    let shop = Shop::open().await;
    let mut raise = json!({ "all": true, "levels": [1], "percent_hundredths": 500 });
    raise["seen"] = shop.ok("POST", PREVIEW, raise.clone()).await["seen"].clone();
    let ask = Ask {
        name: "raise",
        who: 0,
        method: "POST",
        path: CHANGES.to_owned(),
        body: raise,
    };
    let first = send(&shop.app, &shop.owner, "same", &ask).await;
    let once = shop.prices().await;
    assert!(first.worked());
    assert_eq!(send(&shop.app, &shop.owner, "same", &ask).await, first);
    assert_eq!(shop.prices().await, once);
}

#[tokio::test]
async fn every_change_can_be_taken_back() {
    let shop = Shop::open().await;
    let before = shop.prices().await;
    let raise = json!({ "all": true, "levels": [1, 2, 3], "percent_hundredths": 730 });
    let (_, made) = shop.change(raise).await;
    // The dozen gets a price that it did not have, and so does the tape.
    let set = json!({ "products": [DOZEN, TAPE], "levels": [2], "set_cents": 700 });
    shop.change(set).await;
    assert_ne!(shop.prices().await, before);

    let copies = shop.ok("GET", COPIES, Value::Null).await;
    assert_eq!(copies[1]["id"], made["copy_id"]);
    assert_eq!(copies[1]["change"]["percent_hundredths"], 730);
    assert_eq!(
        copies[1]["change"]["changed_prices"],
        made["changed_prices"]
    );
    assert_eq!(copies[1]["username"], "owner");
    let back = json!({ "all": true, "levels": [1, 2, 3, 4, 5], "copy_id": made["copy_id"] });
    let (shown, undone) = shop.change(back).await;
    assert_eq!(shown["not_in_copy"], 0);
    assert_eq!(shop.prices().await, before);

    // Going back can be taken back too.
    let again = json!({ "products": [PEN], "levels": [1], "copy_id": undone["copy_id"] });
    shop.change(again).await;
    assert_eq!(shop.price(PEN, 1).await, 107_300);
    let missing = json!({ "all": true, "levels": [1], "copy_id": 99 });
    shop.refused(PREVIEW, missing, 404, "not_found").await;
}

#[tokio::test]
async fn a_copy_can_be_kept_by_hand() {
    let shop = Shop::open().await;
    let kept = shop
        .ok("POST", COPIES, json!({ "name": "Before the new year" }))
        .await;
    shop.refused(COPIES, json!({ "name": " " }), 422, "name_required")
        .await;
    let copies = shop.ok("GET", COPIES, Value::Null).await;
    assert_eq!(copies[0]["id"], kept["id"]);
    assert_eq!(copies[0]["name"], "Before the new year");
    assert_eq!(copies[0]["change"], Value::Null);
    // Nothing is different yet.
    let mut back = json!({ "all": true, "levels": [1], "copy_id": kept["id"] });
    back["seen"] = shop.ok("POST", PREVIEW, back.clone()).await["seen"].clone();
    shop.refused(CHANGES, back, 422, "nothing_to_change").await;
}

#[tokio::test]
async fn a_change_that_makes_no_sense_is_refused() {
    let shop = Shop::open().await;
    let cheaper = json!({ "all": true, "levels": [1], "add_cents": -5_000 });
    let detail = shop.refused(PREVIEW, cheaper, 422, "price_too_low").await;
    assert_eq!(detail["product_ids"], json!([TAPE]));
    for (change, code) in [
        (json!({ "levels": [1], "add_cents": 100 }), "which_products"),
        (
            json!({ "brands": ["Red"], "all": true, "levels": [1], "add_cents": 100 }),
            "which_products",
        ),
        (json!({ "all": true, "levels": [1] }), "which_change"),
        (
            json!({ "all": true, "levels": [1], "add_cents": 100, "percent_hundredths": 1 }),
            "which_change",
        ),
        (
            json!({ "all": true, "levels": [], "add_cents": 100 }),
            "invalid_price_level",
        ),
        (
            json!({ "all": true, "levels": [6], "add_cents": 100 }),
            "invalid_price_level",
        ),
        (
            json!({ "all": true, "levels": [1], "percent_hundredths": -10_000 }),
            "invalid_amount",
        ),
        (
            json!({ "all": true, "levels": [1], "add_cents": 100, "round_to_cents": 150 }),
            "invalid_rounding",
        ),
    ] {
        shop.refused(PREVIEW, change, 422, code).await;
    }
}

#[tokio::test]
async fn going_back_leaves_products_alone_that_are_newer() {
    let shop = Shop::open().await;
    let kept = shop.ok("POST", COPIES, json!({ "name": "Before" })).await;
    let prices = json!({ "1": 300_000, "4": 250_000 });
    let new = json!({ "code": "BOOK10", "name": "Books", "sale_unit": "box", "prices": prices });
    let new = shop.ok("POST", "/products", new).await["id"]
        .as_i64()
        .unwrap();
    let link = json!({ "base_product_id": BOOK, "units": 10 });
    shop.ok("PUT", &format!("/products/{new}/link"), link).await;
    let raise = json!({ "products": [BOOK], "levels": [1], "percent_hundredths": 1000 });
    shop.change(raise).await;
    let back = json!({ "all": true, "levels": [1, 2, 3, 4, 5], "copy_id": kept["id"] });
    let (shown, _) = shop.change(back).await;
    assert!(shown["not_in_copy"].as_i64() >= Some(2));
    assert_eq!(shop.price(new, 1).await, 300_000);
    assert_eq!(shop.price(new, 4).await, 250_000);
}

#[tokio::test]
async fn going_back_works_after_a_dozen_was_taken_apart_from_its_piece() {
    let shop = Shop::open().await;
    let raise = json!({ "all": true, "levels": [2], "percent_hundredths": 1000 });
    let (_, made) = shop.change(raise).await;
    shop.ok("PUT", &format!("/products/{DOZEN}/link"), Value::Null)
        .await;
    assert_eq!(shop.price(DOZEN, 2).await, 1_188_000);
    let back = json!({ "all": true, "levels": [2], "copy_id": made["copy_id"] });
    shop.change(back).await;
    assert_eq!(shop.price(DOZEN, 2).await, 1_080_000);
}

#[tokio::test]
async fn a_piece_and_its_dozen_can_be_typed_together() {
    let shop = Shop::open().await;
    let pen =
        json!({ "product_id": PEN, "level": 2, "seen_cents": 90_000, "price_cents": 100_000 });
    let dozen = |new: i64| json!({ "product_id": DOZEN, "level": 2, "seen_cents": 1_080_000, "price_cents": new });
    let both = json!({ "prices": [dozen(1_150_000), pen] });
    shop.ok("POST", TYPED, both.clone()).await;
    assert_eq!(shop.price(PEN, 2).await, 100_000);
    assert_eq!(shop.price(DOZEN, 2).await, 1_150_000);
    // An answer can get lost, so the same can come again.
    shop.ok("POST", TYPED, both).await;
    let old = json!({ "prices": [dozen(1_160_000)] });
    shop.refused(TYPED, old, 409, "price_changed").await;
}

#[tokio::test]
async fn one_cheap_product_does_not_stop_a_price_cut() {
    let shop = Shop::open().await;
    let cut = json!({ "all": true, "levels": [1], "percent_hundredths": -500,
                      "round_to_cents": 20_000 });
    let (shown, _) = shop.change(cut).await;
    assert!(shown["same_prices"].as_i64() >= Some(1));
    assert_eq!(shop.price(TAPE, 1).await, 5_000);
}

#[tokio::test]
async fn costs_follow_the_goods_when_codes_are_linked_and_taken_apart() {
    let shop = Shop::open().await;
    let party = json!({ "name": "Someone", "phone": "0912345678" });
    shop.ok("POST", "/parties/suppliers", party).await;
    let buy = |id: i64, price: i64| {
        json!({ "supplier_id": 1, "freight_cents": 0,
                "lines": [{ "product_id": id, "qty": 10, "unit_price_cents": price }] })
    };
    let cost =
        async |id: i64| shop.list(&shop.owner).await[id.to_string()]["cost"]["total_cents"].clone();
    let link = format!("/products/{TAPE}/link");
    shop.ok("POST", "/purchases", buy(BOOK, 1_000)).await;
    shop.ok("POST", "/purchases", buy(TAPE, 20_000)).await;
    let linked = json!({ "base_product_id": BOOK, "units": 10 });
    shop.ok("PUT", &link, linked).await;
    assert_eq!(cost(TAPE).await, 20_000);
    assert_eq!(cost(BOOK).await, 2_000);
    shop.ok("POST", "/purchases", buy(TAPE, 30_000)).await;
    assert_eq!(cost(BOOK).await, 3_000);
    shop.ok("PUT", &link, Value::Null).await;
    assert_eq!(cost(TAPE).await, 30_000);
}
