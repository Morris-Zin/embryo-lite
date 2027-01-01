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
    for level in [6, 0, -1, i64::MIN] {
        let odd = typed(PEN, level, Value::Null, json!(1));
        shop.refused(TYPED, odd, 422, "invalid_price_level").await;
    }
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

// ------------------------------------------------------------------ by supplier

const SUPPLIERS: &str = "/price-list/suppliers";
const SELLERS: &str = "/price-list/sellers";

impl Shop {
    /// North sells the pen and the book, South the book. Nobody bought the tape yet.
    async fn with_suppliers() -> Self {
        let shop = Self::open().await;
        for name in ["North", "South"] {
            let body = json!({ "name": name, "phone": format!("09{}", name.len() + 7_000_000) ,
                               "allow_duplicate": true });
            shop.ok("POST", "/parties/suppliers", body).await;
        }
        shop.buy(1, &[PEN, BOOK]).await;
        shop.buy(2, &[BOOK]).await;
        shop
    }

    async fn buy(&self, supplier: i64, products: &[i64]) -> i64 {
        let lines: Vec<Value> = (products.iter())
            .map(|id| json!({ "product_id": id, "qty": 1, "unit_price_cents": 50_000 }))
            .collect();
        let bought = json!({ "supplier_id": supplier, "lines": lines });
        self.ok("POST", "/purchases", bought).await["id"]
            .as_i64()
            .unwrap()
    }

    async fn sold(&self, query: &str) -> Vec<i64> {
        let path = format!("/price-list?{query}");
        let list = self.ok("GET", &path, Value::Null).await;
        let mut ids: Vec<i64> = (list["products"].as_array().unwrap().iter())
            .map(|product| product["id"].as_i64().unwrap())
            .collect();
        ids.sort_unstable();
        ids
    }

    async fn say(&self, supplier: i64, products: &[i64], sells: bool) -> Value {
        let said = json!({ "supplier_id": supplier, "products": products, "sells": sells });
        self.ok("POST", SELLERS, said).await["changed"].clone()
    }
}

#[tokio::test]
async fn the_goods_of_a_supplier_are_in_two_lists() {
    let shop = Shop::with_suppliers().await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK]);
    assert_eq!(shop.sold("supplier_id=1&sold_by=one").await, [PEN, DOZEN]);
    assert_eq!(shop.sold("supplier_id=1&sold_by=several").await, [BOOK]);
    assert_eq!(shop.sold("supplier_id=2&sold_by=one").await, [0_i64; 0]);
    assert_eq!(shop.sold("sold_by=nobody").await, [TAPE]);
    assert_eq!(shop.sold("supplier_id=1&brand=Red").await, [BOOK]);
    let all = shop.ok("GET", SUPPLIERS, Value::Null).await;
    assert_eq!(
        all,
        json!({ "nobody": 1, "suppliers": [
            { "id": 1, "name": "North", "one": 2, "several": 1 },
            { "id": 2, "name": "South", "one": 0, "several": 1 }] })
    );
    let list = shop.ok("GET", "/price-list?supplier_id=2", Value::Null);
    assert_eq!(
        list.await["products"][0]["suppliers"],
        json!([{ "id": 1, "name": "North" }, { "id": 2, "name": "South" }])
    );
}

#[tokio::test]
async fn the_prices_of_one_supplier_rise() {
    let shop = Shop::with_suppliers().await;
    let raise = json!({ "supplier_id": 1, "sold_by": "one", "levels": [1, 2, 3, 4],
                        "percent_hundredths": 500 });
    let mut change = raise.clone();
    let shown = shop.ok("POST", PREVIEW, raise).await;
    assert_eq!(shown["changed_products"], 2);
    // Meanwhile the pen is bought from somebody else too, so it is not only theirs any more.
    let other = shop.buy(2, &[PEN]).await;
    change["seen"] = shown["seen"].clone();
    shop.refused(CHANGES, change.clone(), 409, "prices_changed")
        .await;
    let gone = json!({ "reason": "Typed twice" });
    shop.ok("POST", &format!("/purchases/{other}/void"), gone)
        .await;
    shop.ok("POST", CHANGES, change).await;
    assert_eq!(shop.price(PEN, 1).await, 105_000);
    assert_eq!(shop.price(DOZEN, 1).await, 1_155_000);
    assert_eq!(shop.price(BOOK, 1).await, 33_300);
    let kept = shop.ok("GET", COPIES, Value::Null).await;
    assert_eq!(kept[0]["change"]["supplier"], "North");
    assert_eq!(kept[0]["change"]["sold_by"], "one");
}

#[tokio::test]
async fn chosen_products_change_only_as_far_as_the_supplier_sells_them() {
    let shop = Shop::with_suppliers().await;
    let raise = json!({ "supplier_id": 1, "products": [BOOK, TAPE], "levels": [1],
                        "add_cents": 10_000 });
    let shown = shop.ok("POST", PREVIEW, raise).await;
    assert_eq!(shown["changed_products"], 1);
    assert_eq!(shown["lines"][0]["product_id"], BOOK);
}

#[tokio::test]
async fn a_supplier_can_be_said_by_hand() {
    let shop = Shop::with_suppliers().await;
    assert_eq!(shop.say(2, &[TAPE, BOOK], true).await, 2);
    assert_eq!(shop.say(2, &[TAPE, BOOK], true).await, 0);
    assert_eq!(shop.sold("supplier_id=2").await, [BOOK, TAPE]);
    assert_eq!(shop.sold("sold_by=nobody").await, [0_i64; 0]);

    // The dozen says it for the pen too, and going back to it is possible.
    assert_eq!(shop.say(1, &[DOZEN], false).await, 1);
    assert_eq!(shop.sold("supplier_id=1").await, [BOOK]);
    assert_eq!(shop.sold("sold_by=nobody").await, [PEN, DOZEN]);
    assert_eq!(shop.say(1, &[PEN], true).await, 1);
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK]);

    // Taken away, until it is bought from them again.
    shop.say(1, &[PEN, BOOK], false).await;
    assert_eq!(shop.sold("supplier_id=1").await, [0_i64; 0]);
    shop.buy(1, &[TAPE]).await;
    assert_eq!(shop.sold("supplier_id=1").await, [TAPE]);
    shop.buy(1, &[DOZEN]).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, TAPE]);

    // Said and taken away again leaves nothing.
    shop.say(2, &[TAPE], false).await;
    assert_eq!(shop.sold("supplier_id=2").await, [BOOK]);

    let said = json!({ "supplier_id": 9, "products": [PEN], "sells": true });
    shop.refused(SELLERS, said, 422, "unknown_reference").await;
    let said = json!({ "supplier_id": 1, "products": [PEN, 99], "sells": true });
    let detail = shop.refused(SELLERS, said, 422, "unknown_reference").await;
    assert_eq!(detail["product_id"], 99);
}

#[tokio::test]
async fn who_sells_a_dozen_stays_known_when_codes_are_taken_apart() {
    let shop = Shop::with_suppliers().await;
    shop.say(1, &[PEN], false).await;
    shop.buy(2, &[DOZEN]).await;
    let link = format!("/products/{DOZEN}/link");
    shop.ok("PUT", &link, Value::Null).await;
    assert_eq!(shop.sold("supplier_id=2").await, [DOZEN, BOOK]);
    assert_eq!(shop.sold("supplier_id=1").await, [BOOK]);
}

#[tokio::test]
async fn a_file_says_who_sells_the_goods() {
    let shop = Shop::with_suppliers().await;
    let state = App::open(&shop.db.address).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("sellers.csv");
    let import = async |rows: &str| {
        std::fs::write(&file, format!("code,supplier\n{rows}")).unwrap();
        embryo_lite::ops::import(&state, "sellers", None, &file).await
    };
    assert_eq!(import("tape,north\nBOOK,South\nTAPE,South\n").await, Ok(3));
    assert_eq!(
        shop.sold("supplier_id=1&sold_by=several").await,
        [BOOK, TAPE]
    );
    let twin = json!({ "name": "South", "phone": "097777777", "allow_duplicate": true });
    shop.ok("POST", "/parties/suppliers", twin).await;
    for (rows, told) in [
        ("TAPE,South\n", "two suppliers are called South"),
        ("PEN,North\nPEN,East\n", "no supplier called East"),
        ("PEN,North\nCAR,North\n", "no product with code CAR"),
    ] {
        let refused = import(rows).await.unwrap_err();
        assert!(refused.contains(told), "{refused}");
    }
    assert_eq!(
        shop.sold("supplier_id=2").await,
        [BOOK, TAPE],
        "whole or not"
    );
}

#[tokio::test]
async fn only_who_buys_learns_the_name_of_a_supplier() {
    let shop = Shop::with_suppliers().await;
    let prices = ["can_change_prices", "can_change_many_prices"];
    let raise = json!({ "supplier_id": 1, "levels": [1], "percent_hundredths": 500 });
    shop.change(raise.clone()).await;

    let mut body = json!({ "username": "prices", "password": "long-password", "shop_ids": [1],
                           "can_purchase": false });
    for right in prices {
        body[right] = json!(true);
    }
    shop.ok("POST", "/staff", body).await;
    let clerk = Setup::new(&shop.app, &shop.db)
        .login("prices", Some(1))
        .await;
    let (status, kept) = shop.ask(&clerk, "GET", COPIES, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(kept[0]["change"]["percent_hundredths"], 500);
    for told in ["supplier", "supplier_id"] {
        assert_eq!(kept[0]["change"].get(told), None, "{kept}");
    }
    let (status, list) = shop.ask(&clerk, "GET", "/price-list", Value::Null).await;
    assert_eq!(
        (status, &list["products"][0]["suppliers"]),
        (200, &Value::Null)
    );
    for (method, path) in [
        ("GET", SUPPLIERS),
        ("GET", "/price-list?supplier_id=1"),
        ("POST", PREVIEW),
        ("POST", CHANGES),
    ] {
        let body = if method == "GET" {
            Value::Null
        } else {
            raise.clone()
        };
        let (status, told) = shop.ask(&clerk, method, path, body).await;
        assert_eq!(status, 403, "{method} {path}: {told}");
    }
}

#[tokio::test]
async fn a_corrected_or_undone_purchase_moves_the_goods_to_the_right_supplier() {
    let shop = Shop::with_suppliers().await;
    let wrong = shop.buy(1, &[TAPE]).await;
    assert_eq!(
        shop.sold("supplier_id=1&sold_by=one").await,
        [PEN, DOZEN, TAPE]
    );
    let right = json!({ "supplier_id": 2, "replaces_id": wrong, "reason": "Other supplier",
                        "lines": [{ "product_id": TAPE, "qty": 1, "unit_price_cents": 50_000 }] });
    let right = shop.ok("POST", "/purchases", right).await;
    assert_eq!(shop.sold("supplier_id=2&sold_by=one").await, [TAPE]);
    assert_eq!(shop.sold("supplier_id=1&sold_by=one").await, [PEN, DOZEN]);

    // Taken away by hand, then the purchase is undone: nobody sells it, and nothing is left.
    shop.say(2, &[TAPE, TAPE], false).await;
    let undo = json!({ "reason": "Typed twice" });
    let path = format!("/purchases/{}/void", right["id"]);
    shop.ok("POST", &path, undo).await;
    assert_eq!(shop.sold("sold_by=nobody").await, [TAPE]);
    assert_eq!(shop.say(2, &[TAPE], true).await, 1);
    assert_eq!(shop.sold("supplier_id=2").await, [BOOK, TAPE]);
    assert_eq!(shop.say(2, &[TAPE], false).await, 1);
    assert_eq!(shop.sold("sold_by=nobody").await, [TAPE]);
}

#[tokio::test]
async fn both_codes_belong_to_the_supplier_once_they_are_linked() {
    let shop = Shop::with_suppliers().await;
    let link = format!("/products/{DOZEN}/link");
    shop.ok("PUT", &link, Value::Null).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, BOOK]);
    shop.say(2, &[DOZEN], true).await;
    assert_eq!(shop.sold("supplier_id=2").await, [DOZEN, BOOK]);
    let linked = json!({ "base_product_id": PEN, "units": 12 });
    shop.ok("PUT", &link, linked).await;
    assert_eq!(
        shop.sold("supplier_id=1&sold_by=several").await,
        [PEN, DOZEN, BOOK]
    );
    assert_eq!(shop.sold("supplier_id=2&sold_by=one").await, [0_i64; 0]);
}

#[tokio::test]
async fn what_was_said_by_hand_outlives_the_purchase_that_said_the_same() {
    let shop = Shop::with_suppliers().await;
    let undo = async |purchase: i64| {
        let path = format!("/purchases/{purchase}/void");
        shop.ok("POST", &path, json!({ "reason": "Typed twice" }))
            .await;
    };
    let wrong = shop.buy(1, &[TAPE]).await;
    shop.say(1, &[TAPE], true).await;
    undo(wrong).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK, TAPE]);

    shop.say(1, &[BOOK], false).await;
    let again = shop.buy(1, &[BOOK]).await;
    shop.say(1, &[BOOK], true).await;
    undo(again).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK, TAPE]);

    // Said for the dozen only, and it stays with both.
    shop.say(2, &[DOZEN], true).await;
    shop.ok("PUT", &format!("/products/{DOZEN}/link"), Value::Null)
        .await;
    assert_eq!(shop.sold("supplier_id=2").await, [PEN, DOZEN, BOOK]);
}

#[tokio::test]
async fn a_correction_of_an_old_purchase_brings_nothing_back() {
    let shop = Shop::with_suppliers().await;
    let correct = async |old: i64, products: &[i64]| {
        let lines: Vec<Value> = (products.iter())
            .map(|id| json!({ "product_id": id, "qty": 1, "unit_price_cents": 40_000 }))
            .collect();
        let right = json!({ "supplier_id": 1, "replaces_id": old, "reason": "Other price",
                            "lines": lines });
        let made = shop.ok("POST", "/purchases", right).await;
        made["id"].as_i64().unwrap()
    };
    let old = shop.buy(1, &[PEN, TAPE]).await;
    shop.say(1, &[TAPE, BOOK], false).await;
    let old = correct(old, &[PEN, TAPE]).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN]);
    // And once more. Goods that were not in it before are news.
    let old = correct(old, &[PEN, TAPE, BOOK]).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK]);

    // The dozen instead of the pen is the same goods.
    shop.say(1, &[PEN], false).await;
    let old = correct(old, &[DOZEN, TAPE, BOOK]).await;
    assert_eq!(shop.sold("supplier_id=1").await, [BOOK]);

    // A real purchase since then still counts after the older one is corrected.
    shop.buy(1, &[TAPE]).await;
    correct(old, &[PEN, TAPE]).await;
    assert_eq!(shop.sold("supplier_id=1").await, [TAPE]);
}

#[tokio::test]
async fn a_corrected_old_purchase_is_not_news_when_the_newer_one_goes() {
    let shop = Shop::with_suppliers().await;
    let undo = async |purchase: i64| {
        let path = format!("/purchases/{purchase}/void");
        shop.ok("POST", &path, json!({ "reason": "Typed twice" }))
            .await;
    };
    let correct = async |old: i64, products: &[i64]| {
        let lines: Vec<Value> = (products.iter())
            .map(|id| json!({ "product_id": id, "qty": 1, "unit_price_cents": 40_000 }))
            .collect();
        let right = json!({ "supplier_id": 1, "replaces_id": old, "reason": "Other price",
                            "lines": lines });
        let made = shop.ok("POST", "/purchases", right).await;
        made["id"].as_i64().unwrap()
    };
    let old = shop.buy(1, &[TAPE]).await;
    shop.say(1, &[TAPE], false).await;
    let newer = shop.buy(1, &[TAPE]).await;
    let old = correct(old, &[TAPE]).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK, TAPE]);
    undo(newer).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK]);

    // The same when the tape was the mistake in the newer one, and the old one changes again.
    let newer = shop.buy(1, &[TAPE, BOOK]).await;
    correct(old, &[TAPE]).await;
    correct(newer, &[BOOK]).await;
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_correction_that_is_just_being_saved_brings_nothing_back() {
    let shop = Shop::with_suppliers().await;
    let old = shop.buy(1, &[TAPE]).await;
    let right = json!({ "supplier_id": 1, "replaces_id": old, "reason": "Other price",
                        "lines": [{ "product_id": TAPE, "qty": 1, "unit_price_cents": 40_000 }] });
    // The correction has its lines, and waits before it undoes the old purchase.
    shop.db
        .run("BEGIN; LOCK TABLE voids IN ACCESS EXCLUSIVE MODE");
    tokio::join!(shop.ok("POST", "/purchases", right), async {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert_eq!(shop.say(1, &[TAPE], false).await, 1);
        shop.db.run("COMMIT");
    });
    assert_eq!(shop.sold("supplier_id=1").await, [PEN, DOZEN, BOOK]);
}

#[tokio::test]
async fn dropping_a_matching_pack_price_reaches_the_till_without_changing_the_amount() {
    let shop = Shop::open().await;
    shop.ok("PUT", "/products/2/prices", json!({"1": 1_200_000}))
        .await;
    let copy = shop.ok("GET", "/copy", Value::Null).await;
    let history = shop.ok("GET", "/products/2/prices", Value::Null).await;
    let old = shop.ok("GET", "/products/2", Value::Null).await;
    assert_eq!(old["own_prices"], json!([1]));

    shop.ok("PUT", "/products/2/prices", json!({"1": null}))
        .await;
    let now = shop.ok("GET", "/products/2", Value::Null).await;
    assert_eq!(now["own_prices"], json!([]));
    assert_eq!(now["prices"], old["prices"]);
    assert_eq!(
        shop.ok("GET", "/products/2/prices", Value::Null).await,
        history
    );
    assert_ne!(now["version"], old["version"]);
    shop.ok("PUT", "/products/2/prices", json!({"1": 0})).await;
    assert_eq!(shop.ok("GET", "/products/2", Value::Null).await, now);

    tokio::time::sleep(std::time::Duration::from_millis(5_100)).await;
    let after = copy["after"].as_str().unwrap();
    let delta = shop
        .ok("GET", &format!("/copy?after={after}"), Value::Null)
        .await;
    assert_eq!(delta["anew"], false);
    assert_eq!(delta["products"].as_array().unwrap().len(), 1);
    assert_eq!(delta["products"][0]["id"], DOZEN);
    assert_eq!(delta["products"][0]["own_prices"], json!([]));
    let fresh = shop.ok("GET", "/copy", Value::Null).await;
    let pack = fresh["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == DOZEN)
        .unwrap();
    assert_eq!(pack, &delta["products"][0]);
}

#[tokio::test]
async fn a_copy_restores_a_matching_pack_price_and_undo_restores_the_link() {
    let shop = Shop::open().await;
    shop.ok("PUT", "/products/2/prices", json!({"1": 1_200_000}))
        .await;
    let copy = shop.ok("POST", COPIES, json!({"name": "Box"})).await;
    shop.ok("PUT", "/products/2/prices", json!({"1": null}))
        .await;
    let before = shop.ok("GET", "/products/2", Value::Null).await;
    let change = json!({"products":[DOZEN], "levels":[1], "copy_id":copy["id"]});
    let (preview, made) = shop.change(change).await;
    assert_eq!(preview["changed_prices"], 1);
    assert_eq!(made["changed_products"], 1);
    let own = shop.ok("GET", "/products/2", Value::Null).await;
    assert_eq!(own["own_prices"], json!([1]));
    assert_ne!(before["version"], own["version"]);
    let undo = json!({"products":[DOZEN], "levels":[1], "copy_id":made["copy_id"]});
    shop.change(undo).await;
    let after = shop.ok("GET", "/products/2", Value::Null).await;
    assert_eq!(after["own_prices"], json!([]));
    assert_ne!(own["version"], after["version"]);
    shop.ok("PUT", "/products/1/prices", json!({"1": 101_000}))
        .await;
    assert_eq!(shop.price(DOZEN, 1).await, 1_212_000);
}
