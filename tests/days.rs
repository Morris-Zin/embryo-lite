//! Corrections, returns and undone purchases on a later day.
//!
//! The same vouchers are posted in two groups of shops. In one, everything happens on one
//! day. In the other, nights pass in between. What goods cost, what is owed and what was
//! earned has to be the same in the end, and what a day sold, and what it cost, may never
//! change once that day is over.

mod common;

use std::fmt::Write as _;

use axum::Router;
use common::lab::{Ask, Setup, difference, send};
use common::{Database, seen};
use embryo_lite::{App, admin, ops, router};
use serde_json::json;

const STEPS: usize = 130;
const SHOPS: u64 = 3;
const CODES: u64 = 3;
/// What cannot change any more once the day is over. Money received, spent and owed can: a
/// receipt that never existed is undone where it was entered.
const SETTLED: &str = "business_date, shop_id, vouchers, sales_cents, returns_cents, \
                       sold_cost_cents, returned_cost_cents, counts_cents, corrections_cents, \
                       supplier_returns_cents";

/// Small and repeatable (xorshift).
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: u64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit).cast_signed()
    }
}

struct Shops {
    db: Database,
    app: Router,
    tokens: Vec<String>,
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
        for code in ["A", "B", "C"] {
            let body = json!({ "code": code, "name": format!("Shop {code}"),
                               "sell_without_stock": code != "C" });
            setup.ok(&owner, "POST", "/shops", body).await;
        }
        for code in ["PEN", "CUP", "PENBOX"] {
            let body = json!({ "code": code, "name": code, "sale_unit": "pcs",
                               "prices": { "1": 1_000 } });
            setup.ok(&owner, "POST", "/products", body).await;
        }
        let link = json!({ "base_product_id": 1, "units": 3 });
        setup.ok(&owner, "PUT", "/products/3/link", link).await;
        for (kind, name, phone) in [
            ("customers", "Someone", "0912345678"),
            ("suppliers", "Someone", "0912345678"),
            ("suppliers", "Another", "0987654321"),
        ] {
            let body = json!({ "name": name, "phone": phone });
            setup
                .ok(&owner, "POST", &format!("/parties/{kind}"), body)
                .await;
        }
        let mut tokens = Vec::new();
        for shop in 1..=3 {
            tokens.push(setup.login("owner", Some(shop)).await);
        }
        Self { db, app, tokens }
    }

    /// Everything that happened so far was a day earlier.
    fn a_night_passes(&self) {
        let columns = self.db.query(
            "SELECT table_name::TEXT, column_name::TEXT FROM information_schema.columns
             JOIN information_schema.tables USING (table_schema, table_name)
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE' AND data_type = 'date'",
            |row| (row.get::<_, String>(0), row.get::<_, String>(1)),
        );
        for (table, column) in columns {
            // Far away first, so that no day lands on the one before it.
            for days in ["- 100001", "+ 100000"] {
                self.db
                    .run(&format!("UPDATE {table} SET {column} = {column} {days}"));
            }
        }
    }

    fn text(&self, sql: &str) -> String {
        let mut text = String::new();
        let sql = format!("SELECT x::TEXT FROM ({sql}) x ORDER BY 1");
        for line in self.db.query(&sql, |row| row.get::<_, String>(0)) {
            writeln!(text, "{line}").unwrap();
        }
        text
    }

    /// All that has to be the same however many nights there were.
    fn sums(&self) -> String {
        let columns = self.db.query(
            "SELECT column_name::TEXT FROM information_schema.columns
             WHERE table_name = 'day_totals' AND data_type = 'bigint' AND column_name <> 'shop_id'",
            |row| row.get::<_, String>(0),
        );
        let sums: Vec<String> = columns
            .iter()
            .map(|column| format!("SUM({column}) AS {column}"))
            .collect();
        [
            format!(
                "SELECT 'shop', shop_id, {} FROM day_totals GROUP BY shop_id",
                sums.join(", ")
            ),
            "SELECT 'stock', * FROM stock".to_owned(),
            "SELECT 'went back', id, shop_id, total_cents, received_cents, credited_cents, voided
             FROM purchase_returns"
                .to_owned(),
            "SELECT 'owed', id, paid_cents, credited_cents, goods_cents FROM purchases".to_owned(),
            "SELECT 'sale', id, shop_id, total_cents, returned_cents, paid_cents FROM sales"
                .to_owned(),
            "SELECT 'purchase', id, shop_id, voided FROM purchases".to_owned(),
            "SELECT 'paid', shop_id, purchase_id, SUM(amount_cents) FROM supplier_payments
             WHERE NOT voided GROUP BY shop_id, purchase_id"
                .to_owned(),
        ]
        .map(|sql| self.text(&sql))
        .concat()
    }

    fn settled(&self) -> String {
        self.text(&format!("SELECT {SETTLED} FROM day_totals"))
    }

    /// The numbers of what is there, to choose from.
    fn ids(&self, sql: &str) -> Vec<i64> {
        self.db.query(sql, |row| row.get(0))
    }
}

/// Chooses what happens next.
fn next(dice: &mut Dice, shops: &Shops) -> Ask {
    let who = usize::try_from(dice.below(SHOPS)).unwrap();
    let shop = who as i64 + 1;
    let product = 1 + dice.below(CODES);
    let (qty, cost) = (1 + dice.below(6), 100 + dice.below(300));
    let price = 900 + dice.below(300);
    let mut choose = |sql: &str| {
        let ids = shops.ids(&format!("{sql} ORDER BY 1"));
        match ids.len() as u64 {
            0 => 999_999,
            count => ids[usize::try_from(dice.below(count)).unwrap()],
        }
    };
    let purchase = choose("SELECT id FROM purchases WHERE NOT voided");
    let sale_line = choose("SELECT id FROM sale_lines");
    let sale = choose(&format!(
        "SELECT sale_id FROM sale_lines WHERE id = {sale_line}"
    ));
    let transfer = choose("SELECT id FROM transfers");
    let owing = choose("SELECT id FROM sales WHERE total_cents - returned_cents > paid_cents");
    let payment = choose("SELECT id FROM supplier_payments WHERE NOT voided");
    let of = |table: &str, id: i64| {
        let shop = shops.ids(&format!("SELECT shop_id FROM {table} WHERE id = {id}"));
        shop.first().map_or(who, |shop| *shop as usize - 1)
    };
    let of_transfer = |column: &str| {
        let shop = shops.ids(&format!(
            "SELECT {column} FROM transfers WHERE id = {transfer}"
        ));
        shop.first().map_or(who, |shop| *shop as usize - 1)
    };
    let bought_line = choose("SELECT id FROM purchase_lines");
    let bought_in = choose(&format!(
        "SELECT purchase_id FROM purchase_lines WHERE id = {bought_line}"
    ));
    let went_back = choose("SELECT id FROM purchase_returns WHERE NOT voided");
    let open_return = choose(
        "SELECT id FROM purchase_returns
         WHERE NOT voided AND received_cents + credited_cents < total_cents",
    );
    let refund = choose("SELECT id FROM supplier_refunds WHERE NOT voided");
    let unpaid = choose(
        "SELECT id FROM purchases WHERE NOT voided AND paid_cents + credited_cents < goods_cents",
    );
    let supplier = 1 + dice.below(2);
    let received = dice.below(2) * cost;
    let line = json!([{ "product_id": product, "qty": qty }]);
    let bought = |replaces: Option<i64>, paid: Option<i64>| {
        json!({ "supplier_id": supplier, "freight_cents": cost % 5, "paid_cents": paid,
                "replaces_id": replaces, "reason": replaces.map(|_| "typed wrong"),
                "lines": [{ "product_id": product, "qty": qty, "unit_price_cents": cost }] })
    };
    let (name, who, path, body) = match dice.below(36) {
        20..=22 => (
            "send back by purchase",
            of("purchases", bought_in),
            "/purchase-returns".to_owned(),
            json!({ "purchase_id": bought_in, "received_cents": received,
                    "lines": [{ "purchase_line_id": bought_line, "qty": 1 + qty / 2,
                                "unit_price_cents": (qty % 2 == 0).then_some(cost) }] }),
        ),
        23..=25 => (
            "send back",
            who,
            "/purchase-returns".to_owned(),
            json!({ "supplier_id": supplier, "received_cents": received,
                    "lines": [{ "product_id": product, "qty": qty, "unit_price_cents": cost }] }),
        ),
        26..=27 => (
            "receive money",
            of("purchase_returns", open_return),
            format!("/purchase-returns/{open_return}/receive"),
            json!({ "amount_cents": cost / 2 }),
        ),
        28..=29 => (
            "void a return",
            of("purchase_returns", went_back),
            format!("/purchase-returns/{went_back}/void"),
            json!({ "reason": "typed wrong" }),
        ),
        30..=31 => (
            "void a refund",
            of("supplier_refunds", refund),
            format!("/supplier-refunds/{refund}/void"),
            json!({ "reason": "typed wrong" }),
        ),
        32..=33 => (
            "pay a supplier",
            of("purchases", unpaid),
            format!("/purchases/{unpaid}/payments"),
            json!({ "amount_cents": cost / 2 }),
        ),
        0..=5 => {
            let paid = dice.below(2) * qty * price;
            let body = json!({ "customer_id": 1, "paid_cents": paid,
                "due_cents": qty * price - paid,
                "lines": [{ "product_id": product, "qty": qty, "unit_price_cents": price }] });
            ("sell", who, "/sales".to_owned(), body)
        }
        6..=8 => {
            let paid = (dice.below(3) == 0).then_some(0);
            ("buy", who, "/purchases".into(), bought(None, paid))
        }
        9..=10 => (
            "replace a purchase",
            of("purchases", purchase),
            "/purchases".into(),
            bought(Some(purchase), None),
        ),
        11..=12 => (
            "void a purchase",
            of("purchases", purchase),
            format!("/purchases/{purchase}/void"),
            json!({ "reason": "typed wrong" }),
        ),
        13..=14 => (
            "take back",
            of("sales", sale),
            "/returns".into(),
            json!({ "sale_id": sale, "lines": [{ "sale_line_id": sale_line, "qty": 1 + qty / 3 }] }),
        ),
        15 => (
            "send",
            who,
            "/transfers".into(),
            json!({ "to_shop_id": 1 + (shop + dice.below(2)) % 3, "lines": line }),
        ),
        16 => (
            "count a transfer",
            of_transfer("to_shop_id"),
            format!("/transfers/{transfer}/count"),
            json!({ "lines": line }),
        ),
        17 | 34..=35 => (
            "correct a transfer",
            of_transfer("shop_id"),
            format!("/transfers/{transfer}/correct"),
            json!({ "lines": line }),
        ),
        18 => match dice.below(2) {
            0 => (
                "collect",
                of("sales", owing),
                format!("/sales/{owing}/receipts"),
                json!({ "amount_cents": 1 + dice.below(900) }),
            ),
            _ => (
                "void a payment",
                of("supplier_payments", payment),
                format!("/supplier-payments/{payment}/void"),
                json!({ "reason": "typed wrong" }),
            ),
        },
        _ => (
            "count stock",
            who,
            "/stock-adjustments".into(),
            json!({ "shop_id": shop, "product_id": product, "reason": "count",
                    "qty_change": dice.below(9) - 4, "unit_cost_cents": null }),
        ),
    };
    Ask {
        name,
        who,
        method: "POST",
        path,
        body,
    }
}

async fn compare(seed: u64) -> Vec<&'static str> {
    let (calm, nights) = (Shops::open().await, Shops::open().await);
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut told = Vec::new();
    let mut worked = Vec::new();
    for step in 0..STEPS {
        if dice.below(4) == 0 {
            nights.a_night_passes();
        }
        let before = nights.settled();
        let mut ask = next(&mut dice, &calm);
        seen::look(&calm.db, ask.method, &ask.path, &mut ask.body);
        let key = format!("day-{step}");
        let (one, other) = tokio::join!(
            send(&calm.app, &calm.tokens[ask.who], &key, &ask),
            send(&nights.app, &nights.tokens[ask.who], &key, &ask)
        );
        told.push(format!(
            "{} {} {} {}: {}",
            ask.name, ask.who, ask.path, ask.body, one.status
        ));
        let place = || format!("seed {seed}, step {step}\n{}", told.join("\n"));
        assert!(one.status < 500, "{one:?}\n{}", place());
        assert_eq!(
            (one.status, &one.body["error"]),
            (other.status, &other.body["error"]),
            "{}",
            place()
        );
        worked.extend(one.worked().then_some(ask.name));
        let (one, other) = (calm.sums(), nights.sums());
        assert!(one == other, "{}\n{}", difference(&one, &other), place());
        // Only the day it is in the shops may be new or different.
        let today = nights.text("SELECT (now() AT TIME ZONE 'Asia/Yangon')::DATE");
        let today = today.trim_matches(['(', ')', '\n']);
        let after = nights.settled();
        for line in difference(&before, &after).lines() {
            assert!(
                line.contains(today),
                "an old day changed: {line}\n{}",
                place()
            );
        }
        if step % 10 == 9 {
            for shops in [&calm, &nights] {
                let wrong = ops::check(&shops.db.address).unwrap();
                assert!(wrong.is_empty(), "{wrong:?}\n{}", place());
            }
        }
    }
    worked
}

/// `DAYS_SEEDS=100` tries more.
#[test]
fn a_night_between_two_vouchers_changes_no_cost_and_no_old_day() {
    let seeds = std::env::var("DAYS_SEEDS").map_or(8, |seeds| seeds.parse().unwrap());
    let next = std::sync::atomic::AtomicU64::new(1);
    let worked = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap();
                loop {
                    let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if seed > seeds {
                        break;
                    }
                    let done = runtime.block_on(compare(seed));
                    worked.lock().unwrap().extend(done);
                }
            });
        }
    });
    let worked = worked.into_inner().unwrap();
    println!("{} vouchers", worked.len());
    assert!(worked.len() as u64 > seeds * STEPS as u64 / 3);
    let kinds: std::collections::BTreeSet<&str> = worked.into_iter().collect();
    assert_eq!(kinds.len(), 17, "only {kinds:?}");
}
