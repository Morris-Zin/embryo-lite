//! Purchases with many lines and prices, which are saved in one go. It has to come out as if
//! each line and each price had been saved after the one before.

mod common;

use std::collections::HashMap;
use std::pin::Pin;
use std::time::{Duration, Instant};

use common::lab::{Answer, Ask, CLERK, CUP, Copy, OWNER_IN, PEN, Plan, World};
use embryo_lite::ops;
use serde_json::{Value, json};
use tokio::time::sleep;

/// Ten pens. `CUP_BOX` holds its own stock.
const PEN_BOX: i64 = 3;
const CUP_BOX: i64 = 4;
const OWNER: usize = OWNER_IN[1];

type Request = Pin<Box<dyn Future<Output = Answer> + Send>>;

struct Shops {
    copy: Copy,
    sent: std::cell::Cell<u64>,
}

impl Shops {
    async fn open() -> Self {
        let world = World::open().await;
        world.close();
        Self::of(&world)
    }

    fn of(world: &World) -> Self {
        let copy = world.copy();
        let sent = std::cell::Cell::new(0);
        Self { copy, sent }
    }

    fn send(
        &self,
        who: usize,
        method: &'static str,
        path: &str,
        body: Value,
    ) -> impl Future<Output = Answer> + Send + use<> {
        self.sent.set(self.sent.get() + 1);
        let ask = Ask {
            name: "purchase",
            who,
            method,
            path: path.to_owned(),
            body,
        };
        self.copy.send(&self.sent.get().to_string(), &ask)
    }

    async fn ok(&self, method: &'static str, path: &str, body: Value) -> Value {
        let answer = self.send(OWNER, method, path, body.clone()).await;
        assert!(answer.worked(), "{method} {path} {body}: {answer:?}");
        answer.body
    }

    async fn buy(&self, lines: Value) -> i64 {
        let body = json!({ "supplier_id": 1, "lines": lines });
        self.ok("POST", "/purchases", body).await["id"]
            .as_i64()
            .unwrap()
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let sql = format!("SELECT ROW(q.*)::TEXT FROM ({sql}) q");
        self.copy.query(&sql, |row| row.get(0))
    }

    fn prices(&self) -> Vec<String> {
        self.rows("SELECT product_id, level, price_cents FROM prices ORDER BY 1, 2")
    }

    /// Who changed which price from what to what, the newest last.
    fn history(&self) -> Vec<String> {
        self.rows(
            "SELECT product_id, level, old_cents, new_cents, user_id FROM price_changes ORDER BY id",
        )
    }

    fn assert_adds_up(&self) {
        let problems = ops::check(&self.copy.address).unwrap();
        assert_eq!(problems, Vec::<String>::new());
    }
}

/// The same numbers in every run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = (self.0.wrapping_mul(6_364_136_223_846_793_005)).wrapping_add(1_442_695_040_889);
        (self.0 >> 33) % end
    }

    /// A few levels. Few different prices, so that many are as before or as the pieces cost.
    fn prices(&mut self) -> Value {
        let mut prices = json!({});
        for _ in 0..self.below(4) {
            let level = (1 + self.below(5)).to_string();
            prices[level] = match self.below(4) {
                0 => Value::Null,
                1 => json!(0),
                _ => json!((1 + self.below(3)) * 100 * [1, 10][self.below(2) as usize]),
            };
        }
        prices
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn many_prices_come_out_as_one_after_another() {
    let world = World::open().await;
    world.close();
    let (together, apart) = (Shops::of(&world), Shops::of(&world));
    let mut dice = Dice(7);
    for _ in 0..60 {
        let (mut full, mut plain, mut steps) = (Vec::new(), Vec::new(), Vec::new());
        let mut packs = Vec::new();
        for _ in 0..=dice.below(9) {
            let product = [PEN, CUP, PEN_BOX, CUP_BOX][dice.below(4) as usize];
            let mut line = json!({ "product_id": product, "qty": 1 + dice.below(5),
                                   "unit_price_cents": 100 * dice.below(9) });
            plain.push(line.clone());
            let (new, base_new) = (dice.prices(), dice.prices());
            line["new_prices"] = new.clone();
            line["base_new_prices"] = base_new.clone();
            full.push(line);
            match product {
                PEN_BOX => {
                    steps.push((PEN, base_new));
                    packs.push((PEN_BOX, new));
                }
                _ => steps.extend([(product, base_new), (product, new)]),
            }
        }
        steps.extend(packs);
        let ids = (
            together.buy(json!(full)).await,
            apart.buy(json!(plain)).await,
        );
        assert_eq!(ids.0, ids.1);
        for (product, prices) in steps {
            let path = format!("/products/{product}/prices");
            apart.ok("PUT", &path, prices).await;
        }
        assert_eq!(together.prices(), apart.prices(), "{full:?}");
        assert_eq!(together.history(), apart.history(), "{full:?}");
    }
    // What the owner reads about it is the same too, voucher by voucher.
    let told = "SELECT p.value->>'product', p.value->>'level', p.value->>'old_cents',
                       p.value->>'new_cents'
                FROM activity a, json_array_elements(a.detail::JSON->'prices') WITH ORDINALITY p
                WHERE a.detail::JSON->'prices' IS NOT NULL ORDER BY a.id, p.ordinality";
    let of_all = together.rows(told);
    assert!(of_all.len() > 200, "only {} changes", of_all.len());
    assert_eq!(of_all, apart.rows(told));
    together.assert_adds_up();
    apart.assert_adds_up();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_product_on_several_lines_keeps_the_order_of_the_voucher() {
    let shops = Shops::open().await;
    let history = shops.history().len();
    let id = shops
        .buy(json!([
            { "product_id": PEN_BOX, "qty": 1, "unit_price_cents": 3_000,
              "new_prices": { "3": 5_500 }, "base_new_prices": { "3": 500 } },
            { "product_id": CUP, "qty": 2, "unit_price_cents": 200, "new_prices": { "1": 700 } },
            { "product_id": PEN, "qty": 4, "unit_price_cents": 310, "discount_cents": 40,
              "new_prices": { "3": 600, "4": 50 } },
            { "product_id": CUP, "qty": 1, "foc": true, "new_prices": { "1": 800, "2": 900 } },
            { "product_id": PEN_BOX, "qty": 2, "unit_price_cents": 2_900,
              "new_prices": { "3": null, "4": 500 }, "base_new_prices": { "4": null } }
        ]))
        .await;
    let lines = shops.rows(&format!(
        "SELECT product_id, stock_product_id, units, stock_qty, amount_cents, foc
         FROM purchase_lines WHERE purchase_id = {id} ORDER BY id"
    ));
    assert_eq!(
        lines,
        [
            "(3,1,10,1,3000,f)",
            "(2,,1,2,400,f)",
            "(1,,1,4,1200,f)",
            "(2,,1,1,0,t)",
            "(3,1,10,2,5800,f)"
        ]
    );
    let moves = shops.rows(&format!(
        "SELECT product_id, qty, value_cents FROM stock_moves
         WHERE kind = 'purchase' AND ref_id = {id} ORDER BY id"
    ));
    assert_eq!(moves, ["(1,34,10000)", "(2,3,400)"]);
    let known = shops.rows("SELECT * FROM known_costs WHERE product_id < 3 ORDER BY product_id");
    assert_eq!(known, ["(1,34,10000,t)", "(2,3,400,t)"]);
    // The prices of the pieces come first. The box costs ten times as much where it has no price
    // of its own, so its price of 5,500 goes and comes after the piece got another one.
    assert_eq!(
        shops.history()[history..],
        [
            "(1,3,,500,1)",
            "(2,1,1000,700,1)",
            "(1,3,500,600,1)",
            "(1,4,,50,1)",
            "(2,1,700,800,1)",
            "(1,4,50,,1)",
            "(3,3,6000,5500,1)",
            "(3,3,5500,6000,1)",
            "(3,4,,500,1)"
        ]
    );
    let reason = json!({ "reason": "typed twice" });
    shops
        .ok("POST", &format!("/purchases/{id}/void"), reason)
        .await;
    shops.assert_adds_up();
}

/// Whichever mistake comes first on the voucher is the one that is told, and nothing is kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_price_keeps_nothing_of_the_purchase() {
    let shops = Shops::open().await;
    let before = shops.copy.content();
    let line = |product: i64, new_prices: Value| {
        json!({ "product_id": product, "qty": 1, "unit_price_cents": 100,
                "new_prices": new_prices })
    };
    let (same, new) = (json!({ "1": 1_000 }), json!({ "1": 1_100 }));
    let (level, amount) = (json!({ "6": 5 }), json!({ "1": -5 }));
    for (who, prices, code) in [
        (CLERK, [&same, &new, &level], "forbidden"),
        (CLERK, [&same, &level, &new], "invalid_price_level"),
        (CLERK, [&amount, &level, &new], "forbidden"),
        (OWNER, [&new, &amount, &level], "invalid_amount"),
        (OWNER, [&new, &level, &amount], "invalid_price_level"),
    ] {
        let lines = [PEN, CUP, CUP_BOX].into_iter().zip(prices);
        let lines: Vec<Value> = lines.map(|(id, new)| line(id, new.clone())).collect();
        let body = json!({ "supplier_id": 1, "lines": lines });
        let answer = shops.send(who, "POST", "/purchases", body).await;
        assert!(!answer.worked());
        assert_eq!(answer.body["error"], code, "{prices:?}");
        assert!(shops.copy.content() == before, "{prices:?}");
    }
    // Prices that are the same as before are nobody's change.
    let body = json!({ "supplier_id": 1, "lines": [line(PEN, same.clone()), line(CUP, same)] });
    let answer = shops.send(CLERK, "POST", "/purchases", body).await;
    assert!(answer.worked(), "{answer:?}");
}

/// Everyone who sells one of the goods waits until the purchase is saved. So a long one may not
/// ask the database more often than a short one.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_purchase_takes_no_more_trips_than_a_short_one() {
    let shops = Shops::open().await;
    let voucher = |lines: usize, price: usize| {
        let line = |n: usize| {
            let product = [PEN, CUP, PEN_BOX, CUP_BOX][n % 4];
            json!({ "product_id": product, "qty": 1,
                    "unit_price_cents": 100,
                    "new_prices": { "1": price + n, "2": price + n } })
        };
        json!({ "supplier_id": 1, "lines": (0..lines).map(line).collect::<Vec<_>>() })
    };
    let mut steps = Vec::new();
    // The first one only teaches the database the statements.
    for (lines, price) in [(4, 2_000), (4, 3_000), (200, 4_000)] {
        shops.copy.gate.set(Plan::StopBefore(u64::MAX));
        shops.ok("POST", "/purchases", voucher(lines, price)).await;
        steps.push(shops.copy.gate.steps());
    }
    println!("{steps:?}");
    assert!(steps[1] > 0);
    assert_eq!(steps[1], steps[2]);
}

/// Two people bring new prices for the same goods, in opposite order, while others sell them.
#[tokio::test(flavor = "multi_thread")]
async fn purchases_at_the_same_time_write_down_the_right_old_prices() {
    let shops = Shops::open().await;
    let history = shops.history().len();
    for round in 0..15 {
        let line = |product: i64, price: i64| {
            json!({ "product_id": product, "qty": 2, "unit_price_cents": 300,
                    "new_prices": { "1": price } })
        };
        let mut wait = Vec::new();
        for buyer in 0..3 {
            let price = 2_000 + round * 100 + buyer * 10;
            let mut lines = [line(PEN, price), line(CUP, price), line(PEN_BOX, price)];
            if buyer == 1 {
                lines.reverse();
            }
            let body = json!({ "supplier_id": 1, "lines": lines });
            wait.push(tokio::spawn(shops.send(OWNER, "POST", "/purchases", body)));
        }
        let typed = json!({ "1": 5_000 + round });
        let path = format!("/products/{PEN}/prices");
        wait.push(tokio::spawn(shops.send(OWNER, "PUT", &path, typed)));
        for _ in 0..4 {
            let sale = json!({ "paid_cents": 1_800,
                               "lines": [{ "product_id": PEN, "qty": 1, "price_level": 2 },
                                         { "product_id": CUP, "qty": 1, "price_level": 2 }] });
            wait.push(tokio::spawn(shops.send(OWNER, "POST", "/sales", sale)));
        }
        for one in wait {
            let answer = one.await.unwrap();
            assert!(answer.worked(), "{answer:?}");
        }
    }
    let sql = "SELECT product_id, old_cents, new_cents FROM price_changes
               WHERE level = 1 ORDER BY id";
    type Change = (i64, Option<i64>, Option<i64>);
    let read = |row: &postgres::Row| (row.get(0), row.get(1), row.get(2));
    let changes: Vec<Change> = shops.copy.query(sql, read);
    assert!(shops.history().len() > history + 100);
    let mut last: HashMap<i64, Option<i64>> = HashMap::new();
    for (product, old, new) in changes {
        let before = last.insert(product, new).flatten();
        assert_eq!(before, old, "product {product}");
    }
    let sql = "SELECT product_id, price_cents FROM prices WHERE level = 1 ORDER BY 1";
    let now: Vec<(i64, i64)> = shops.copy.query(sql, |row| (row.get(0), row.get(1)));
    for (product, price) in now {
        assert_eq!(last[&product], Some(price), "product {product}");
    }
    shops.assert_adds_up();
}

/// Editing a packing code locks its piece code too, and so does buying it with new prices. If each
/// of them held one and waited for the other, everybody who sells those goods would wait as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_packing_code_is_edited_while_it_is_bought() {
    let mut shops = Shops::open().await;
    let kind = |code: &str| {
        json!({ "code": code, "name": code, "sale_unit": "pcs", "purchase_unit": "pcs",
                "units_per_purchase_unit": 1, "active": true, "barcode": null,
                "brand": null, "group": null, "subgroup": null, "photo_url": null })
    };
    for edit_first in [true, false] {
        for step in 0.. {
            let mut made = Vec::new();
            for name in ["pack", "piece"] {
                let body = kind(&format!("{name} {edit_first} {step}"));
                let product = shops.ok("POST", "/products", body).await;
                made.push(product["id"].as_i64().unwrap());
            }
            let (pack, piece) = (made[0], made[1]);
            assert!(pack < piece);
            let path = format!("/products/{pack}");
            let link = json!({ "base_product_id": piece, "units": 10 });
            shops.ok("PUT", &format!("{path}/link"), link).await;
            let mut body = kind(&format!("pack {edit_first} {step}"));
            // Refused, but the answer tells which version there is.
            body["name"] = json!("changed");
            body["version"] = json!(-1);
            let old = shops.send(OWNER, "PUT", &path, body.clone()).await;
            body["version"] = old.body["detail"]["version"].clone();
            assert!(body["version"].is_i64(), "{old:?}");
            let edit = shops.send(OWNER, "PUT", &path, body);
            let line = json!({ "product_id": pack, "qty": 1, "unit_price_cents": 100,
                               "new_prices": { "1": 9_000 }, "base_new_prices": { "1": 950 } });
            let body = json!({ "supplier_id": 1, "lines": [line] });
            let purchase = shops.send(OWNER, "POST", "/purchases", body);

            shops.copy.gate.set(Plan::StopBefore(step));
            let (held, other): (Request, Request) = match edit_first {
                true => (Box::pin(edit), Box::pin(purchase)),
                false => (Box::pin(purchase), Box::pin(edit)),
            };
            let held = tokio::spawn(held);
            while !shops.copy.gate.was_reached() && !held.is_finished() {
                sleep(Duration::from_millis(1)).await;
            }
            let last = !shops.copy.gate.was_reached();
            let other = tokio::spawn(other);
            let began = Instant::now();
            while !other.is_finished()
                && !shops.copy.someone_waits()
                && began.elapsed() < Duration::from_millis(500)
            {
                sleep(Duration::from_millis(1)).await;
            }
            shops.copy.gate.release();
            for answer in [held.await.unwrap(), other.await.unwrap()] {
                // The edit is refused if it did not see the prices of the purchase.
                let refused = answer.body["error"] == "changed_since";
                assert!(answer.worked() || refused, "{answer:?}");
            }
            if last {
                assert!(step > 3);
                break;
            }
        }
    }
    shops.assert_adds_up();
    // The database counts them a moment later.
    sleep(Duration::from_secs(1)).await;
    let sql = "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()";
    assert_eq!(shops.copy.query(sql, |row| row.get::<_, i64>(0)), [0]);
}
