//! Questions about years read only a part of what happened in them. Their answers have to be the
//! same as if everything had been read.

mod common;

use std::time::Duration;

use axum::Router;
use common::Database;
use common::lab::Setup;
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};

const TODAY: &str = "(now() AT TIME ZONE 'Asia/Yangon')::DATE";

struct Shops {
    db: Database,
    app: Router,
}

/// Two shops with a pen and a cup, and a customer with debts.
async fn open() -> Shops {
    let db = Database::new();
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "long-password")
        .await
        .unwrap();
    let app = router(state);
    let setup = Setup::new(&app, &db);
    let owner = setup.login("owner", None).await;
    for code in ["A", "B"] {
        let body =
            json!({ "code": code, "name": format!("Shop {code}"), "sell_without_stock": true });
        setup.ok(&owner, "POST", "/shops", body).await;
    }
    for code in ["PEN", "CUP"] {
        let body =
            json!({ "code": code, "name": code, "sale_unit": "pcs", "prices": { "1": 1_000 } });
        setup.ok(&owner, "POST", "/products", body).await;
    }
    for (name, phone) in [
        ("Daw One", "0912345678"),
        ("U Two", "0987654321"),
        ("Ma Three", "0955555555"),
    ] {
        let body = json!({ "name": name, "phone": phone });
        setup.ok(&owner, "POST", "/parties/customers", body).await;
    }
    Shops { db, app }
}

/// A movement as the ledger shows it: id, quantity and what was left.
type Line = (i64, i64, i64);

impl Shops {
    fn number(&self, sql: &str) -> i64 {
        self.db.query(sql, |row| row.get::<_, i64>(0))[0]
    }

    /// Thousands of movements in two years, made without the server. Every 97th arrived weeks
    /// late, as a sale made offline can, some only correct a value, and on one day there are
    /// more than fit on two pages.
    fn years_go_by(&self, product: i64) {
        self.db.run(&format!(
            "INSERT INTO sales (number, shop_id, user_id, business_date, created_at, total_cents)
             VALUES ('OLD-{product}', 1, 1, {TODAY} - 700, 0, 0);
             WITH made AS (
                 SELECT n, 1 + n % 3 / 2 AS shop,
                        {TODAY} - 700 + CASE WHEN n BETWEEN 1500 AND 2100 THEN 300
                            ELSE n / 5 END - CASE WHEN n % 97 = 0 THEN 40 ELSE 0 END AS day,
                        CASE WHEN n % 50 = 0 THEN 'purchase' WHEN n % 41 = 0 THEN 'correction'
                             ELSE 'sale' END AS kind
                 FROM GENERATE_SERIES(1, 3200) n),
             line AS (
                 INSERT INTO sale_lines (sale_id, product_id, qty, list_price_cents,
                                         unit_price_cents, amount_cents, cost_cents)
                 SELECT (SELECT id FROM sales WHERE number = 'OLD-{product}'), {product}, 1, 100, 100,
                        100 + n % 7, 0
                 FROM made ORDER BY n RETURNING id)
             INSERT INTO stock_moves (shop_id, product_id, business_date, kind, ref_id, line_id, qty,
                                      value_cents, user_id, created_at)
             SELECT shop, {product}, day, kind, 1,
                    CASE WHEN kind = 'sale' THEN (SELECT MIN(id) FROM line) + n - 1 END,
                    CASE kind WHEN 'sale' THEN -1 - n % 4 WHEN 'purchase' THEN 130 ELSE 0 END,
                    CASE kind WHEN 'sale' THEN -1 - n % 4 WHEN 'purchase' THEN 130 ELSE 0 END,
                    1, (day - DATE '1970-01-01') * 86400 + n * 7919 % 50000
             FROM made ORDER BY n;
             INSERT INTO stock (shop_id, product_id, qty, value_cents, layers)
             SELECT shop_id, product_id, SUM(qty), SUM(qty), ARRAY[SUM(qty), SUM(qty)] FROM stock_moves WHERE product_id = {product}
             GROUP BY shop_id, product_id"
        ));
    }

    /// What the ledger has to say, from every movement there ever was.
    fn every_movement(&self, product: i64, shop: Option<i64>, from: &str, to: &str) -> Value {
        let shop = shop.map_or("true".to_owned(), |shop| format!("m.shop_id = {shop}"));
        let of = format!("FROM stock_moves m WHERE m.product_id = {product} AND {shop}");
        let (from, to) = (format!("'{from}'::DATE"), format!("'{to}'::DATE"));
        let sum = |until: String| {
            self.number(&format!(
                "SELECT COALESCE(SUM(qty), 0)::BIGINT {of} AND m.business_date {until}"
            ))
        };
        let span = format!("m.business_date BETWEEN {from} AND {to}");
        let totals = self.db.query(
            &format!(
                "SELECT kind, COALESCE(SUM(qty) FILTER (WHERE qty > 0), 0)::BIGINT,
                        COALESCE(-SUM(qty) FILTER (WHERE qty < 0), 0)::BIGINT
                 {of} AND {span} AND qty <> 0 GROUP BY kind"
            ),
            |row| {
                let (came, went) = (row.get::<_, i64>(1), row.get::<_, i64>(2));
                (
                    row.get::<_, String>(0),
                    json!({ "in_qty": came, "out_qty": went }),
                )
            },
        );
        json!({
            "opening_qty": sum(format!("< {from}")),
            "closing_qty": sum(format!("<= {to}")),
            "totals": Value::Object(totals.into_iter().collect()),
            "sold_cents": self.number(&format!(
                "SELECT COALESCE(SUM((SELECT amount_cents FROM sale_lines WHERE id = m.line_id)), 0)::BIGINT
                 {of} AND {span} AND kind = 'sale' AND qty <> 0")),
        })
    }

    fn every_line(&self, product: i64, shop: Option<i64>, from: &str, to: &str) -> Vec<Line> {
        let shop = shop.map_or("true".to_owned(), |shop| format!("shop_id = {shop}"));
        self.db.query(
            &format!(
                "SELECT id, qty, balance FROM (
                     SELECT *, (SUM(qty) OVER (ORDER BY business_date, created_at, id))::BIGINT AS balance
                     FROM stock_moves WHERE product_id = {product} AND {shop}) m
                 WHERE business_date BETWEEN '{from}' AND '{to}' AND qty <> 0
                 ORDER BY business_date DESC, created_at DESC, id DESC"
            ),
            |row| (row.get(0), row.get(1), row.get(2)),
        )
    }

    /// The first pages of the ledger, and the last one.
    async fn right_ledger(&self, owner: &str, product: i64, shop: Option<i64>, days: (i64, i64)) {
        let day = |ago: i64| {
            let sql = format!("SELECT ({TODAY} - {ago})::TEXT");
            self.db.query(&sql, |row| row.get::<_, String>(0)).remove(0)
        };
        let (from, to) = (day(days.0), day(days.1));
        let setup = Setup::new(&self.app, &self.db);
        let lines = self.every_line(product, shop, &from, &to);
        let sums = self.every_movement(product, shop, &from, &to);
        let named = shop.map_or(String::new(), |shop| format!("&shop_id={shop}"));
        let path = format!("/products/{product}/ledger?from={from}&to={to}{named}");
        for start in [0, 200, 400, 2200, lines.len().saturating_sub(3)] {
            if start > lines.len() {
                continue;
            }
            let after = match start {
                0 => String::new(),
                _ => format!("&before_id={}", lines[start - 1].0),
            };
            let answer = setup
                .ok(owner, "GET", &format!("{path}{after}"), Value::Null)
                .await;
            for (name, sum) in sums.as_object().unwrap() {
                assert_eq!(&answer[name], sum, "{name} of {path}");
            }
            let shown: Vec<Line> = (answer["moves"].as_array().unwrap().iter())
                .map(|line| {
                    let number = |name: &str| line[name].as_i64().unwrap();
                    (number("id"), number("qty"), number("balance"))
                })
                .collect();
            let end = lines.len().min(start + 200);
            assert!(shown == lines[start..end], "{path}{after}");
            assert_eq!(answer["more"], end < lines.len(), "{path}{after}");
        }
    }

    /// The same sums of both products at once.
    async fn right_heads(&self, owner: &str, shop: Option<i64>, days: (i64, i64)) {
        let day = |ago: i64| {
            let sql = format!("SELECT ({TODAY} - {ago})::TEXT");
            self.db.query(&sql, |row| row.get::<_, String>(0)).remove(0)
        };
        let (from, to) = (day(days.0), day(days.1));
        let named = shop.map_or(String::new(), |shop| format!("&shop_id={shop}"));
        let path = format!("/stock-ledger?ids=2,1&from={from}&to={to}{named}");
        let setup = Setup::new(&self.app, &self.db);
        let answer = setup.ok(owner, "GET", &path, Value::Null).await;
        for (place, product) in [(0, 2), (1, 1)] {
            let head = &answer["products"][place];
            let sums = self.every_movement(product, shop, &from, &to);
            assert_eq!(head["id"], product, "{path}");
            for name in ["opening_qty", "closing_qty", "totals"] {
                assert_eq!(head[name], sums[name], "{name} of {product}, {path}");
            }
            for name in ["in_qty", "out_qty"] {
                let all = sums["totals"].as_object().unwrap().values();
                let sum: i64 = all.map(|kind| kind[name].as_i64().unwrap()).sum();
                assert_eq!(head[name], sum, "{name} of {product}, {path}");
            }
        }
    }
}

const SPANS: [(i64, i64); 9] = [
    (800, 0),
    (700, 0),
    (400, 0),
    (400, 399),
    (400, 400),
    (430, 100),
    (620, 590),
    (61, 30),
    (0, 0),
];

#[tokio::test]
async fn a_ledger_of_years_is_right() {
    let shops = open().await;
    let setup = Setup::new(&shops.app, &shops.db);
    let owner = setup.login("owner", Some(1)).await;
    shops.years_go_by(2);
    shops.years_go_by(1);

    // The first who asks reads every movement, and lets them be added up.
    let blocks = "SELECT COUNT(DISTINCT last_move) FROM move_blocks WHERE product_id = 1";
    assert_eq!(shops.number(blocks), 0);
    shops.right_ledger(&owner, 1, None, (800, 0)).await;
    for _ in 0..200 {
        if shops.number(blocks) == 6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(shops.number(blocks), 6);
    // Nobody asked about the cup.
    let cup = "SELECT COUNT(*) FROM move_blocks WHERE product_id = 2";
    assert_eq!(shops.number(cup), 0);

    for shop in [None, Some(1), Some(2)] {
        for span in SPANS {
            shops.right_ledger(&owner, 1, shop, span).await;
            shops.right_heads(&owner, shop, span).await;
        }
    }
    // The list of many products lets the movements of the cup be added up too.
    for _ in 0..200 {
        if shops.number(cup) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(shops.number(cup) > 0);
    for span in SPANS {
        shops.right_heads(&owner, Some(1), span).await;
    }

    // What happens from now on counts too.
    let sale = json!({ "lines": [{ "product_id": 1, "qty": 2, "unit_price_cents": 1_000 }],
                       "paid_cents": 2_000, "price_level": 1 });
    setup.ok(&owner, "POST", "/sales", sale).await;
    for span in [(800, 0), (0, 0)] {
        shops.right_ledger(&owner, 1, None, span).await;
        shops.right_heads(&owner, None, span).await;
    }
    let wrong = |what: &str| {
        let found = ops::check(&shops.db.address).unwrap();
        found.iter().any(|line| line.contains(what))
    };
    let (sums, gap) = ("added up stock movements", "are in no block");
    assert!(!wrong(sums) && !wrong(gap));
    // The others are right, so only the gap tells.
    shops.db.run(
        "DELETE FROM move_blocks WHERE product_id = 1 AND last_move =
             (SELECT MIN(last_move) FROM move_blocks WHERE product_id = 1)",
    );
    assert!(!wrong(sums) && wrong(gap));
    shops
        .db
        .run("UPDATE move_blocks SET sold_cents = sold_cents + 1 WHERE shop_id = 2");
    assert!(wrong(sums));
}

/// Every sale and payment is moved this many days back.
fn long_ago(shops: &Shops, days: i64) {
    for table in [
        "sales",
        "receipts",
        "stock_moves",
        "day_totals",
        "cash_counts",
    ] {
        // Far away first, so that no day lands on the one before it.
        for by in [-100_000 - days, 100_000] {
            shops.db.run(&format!(
                "UPDATE {table} SET business_date = business_date + {by} WHERE business_date > {TODAY} - 30
                     OR business_date < {TODAY} - 50000"
            ));
        }
    }
}

#[tokio::test]
async fn words_are_found_years_later() {
    let shops = open().await;
    let setup = Setup::new(&shops.app, &shops.db);
    let owner = setup.login("owner", Some(1)).await;
    let other = setup.login("owner", Some(2)).await;
    // Signed in to no shop, so that the lists are of both.
    let everywhere = setup.login("owner", None).await;
    let sell = async |who: &str, customer: Value, paid: i64, remark: Value| {
        let sale = json!({
            "lines": [{ "product_id": 1, "qty": 123, "unit_price_cents": 1_000 }],
            "customer_id": customer, "paid_cents": paid, "due_cents": 123_000 - paid, "price_level": 1, "remark": remark,
        });
        setup.ok(who, "POST", "/sales", sale).await["id"]
            .as_i64()
            .unwrap()
    };
    let one = sell(&owner, json!(1), 0, Value::Null).await;
    let paid = sell(&owner, json!(1), 123_000, json!("Blue Lid")).await;
    let two = sell(&other, json!(2), 5_000, Value::Null).await;
    let nobody = sell(&owner, Value::Null, 123_000, json!("for Daw One")).await;
    long_ago(&shops, 400);
    // Paid later, for whatever was the oldest.
    let pay = json!({ "amount_cents": 50_000 });
    setup.ok(&owner, "POST", "/customers/1/receipts", pay).await;
    long_ago(&shops, 200);

    let numbers = |table: &str, condition: &str| {
        let sql = format!(
            "SELECT id FROM {table} v WHERE {condition} ORDER BY business_date DESC, id DESC"
        );
        shops.db.query(&sql, |row| row.get::<_, i64>(0))
    };
    let receipts = |sale: i64| numbers("receipts", &format!("sale_id = {sale}"));
    let of_one: Vec<i64> = numbers("receipts", &format!("customer_id = 1 OR sale_id = {paid}"));
    assert_eq!(of_one.len(), 2);
    let all = numbers("receipts", "true");
    let found = async |path: &str| -> Vec<i64> {
        let day = format!("SELECT ({TODAY} - 700)::TEXT");
        let day = shops
            .db
            .query(&day, |row| row.get::<_, String>(0))
            .remove(0);
        let rows = setup
            .ok(
                &everywhere,
                "GET",
                &format!("{path}&from={day}"),
                Value::Null,
            )
            .await;
        let rows = rows.as_array().unwrap();
        rows.iter().map(|row| row["id"].as_i64().unwrap()).collect()
    };

    assert_eq!(found("/sales?q=Daw%20One").await, [nobody, paid, one]);
    assert_eq!(found("/sales?q=daw").await, [nobody, paid, one]);
    assert_eq!(found("/sales?q=0912345678").await, [paid, one]);
    assert_eq!(found("/sales?q=912345678").await, [paid, one]);
    assert_eq!(found("/sales?q=0987654321").await, [two]);
    assert_eq!(
        found("/sales?q=0987654321&shop_id=1").await,
        Vec::<i64>::new()
    );
    assert_eq!(found("/sales?q=bluelid").await, [paid]);
    assert_eq!(found("/sales?q=daw&unpaid=true").await, [one]);
    assert_eq!(found("/sales?q=daw&customer_id=1").await, [paid, one]);
    assert_eq!(found("/sales?q=b-s-000001").await, [two]);
    assert_eq!(found("/sales?q=1230").await, [nobody, two, paid, one]);
    assert_eq!(found("/sales?q=nothing").await, Vec::<i64>::new());
    // Somebody without any vouchers.
    assert_eq!(found("/sales?q=three").await, Vec::<i64>::new());
    assert_eq!(found("/receipts?q=three").await, Vec::<i64>::new());

    assert_eq!(found("/receipts?q=daw").await, of_one);
    assert_eq!(found("/receipts?q=0912345678").await, of_one);
    assert_eq!(found("/receipts?q=u%20two").await, receipts(two));
    assert_eq!(
        found("/receipts?q=000001").await,
        all.iter()
            .copied()
            .filter(|id| {
                let sql = format!(
                    "SELECT COUNT(*) FROM receipts v WHERE id = {id} AND (number LIKE '%000001'
            OR sale_id IN ({one}, {two})
            OR EXISTS (SELECT 1 FROM receipt_shares WHERE receipt_id = v.id AND sale_id = {one}))"
                );
                shops.number(&sql) == 1
            })
            .collect::<Vec<i64>>()
    );

    // Debts from before keep the number of the program or book that they were in.
    let old = json!({ "shop_id": 1, "debts": [
        { "customer_id": 3, "number": "INV/42", "date": "2020-01-02", "due_cents": 10_000 },
        { "customer_id": 3, "number": "0977777777", "date": "2020-01-03", "due_cents": 9_000 }] });
    let old = setup.ok(&owner, "POST", "/old-debts", old).await;
    let old: Vec<i64> = (old["ids"].as_array().unwrap().iter())
        .map(|id| id.as_i64().unwrap())
        .collect();
    shops.db.run(&format!(
        "UPDATE sales SET business_date = {TODAY} - 300 WHERE old_debt"
    ));
    let pay = json!({ "amount_cents": 500 });
    let path = format!("/sales/{}/receipts", old[0]);
    setup.ok(&owner, "POST", &path, pay).await;
    let pay = json!({ "amount_cents": 15_000 });
    setup.ok(&owner, "POST", "/customers/3/receipts", pay).await;
    let settled = numbers(
        "receipts",
        "id > 0 AND (SELECT COUNT(*) FROM receipt_parts p JOIN sales s
        ON s.id = p.sale_id WHERE p.receipt_id = v.id AND s.old_debt) > 0",
    );
    assert_eq!(settled.len(), 2);
    assert_eq!(found("/sales?q=inv").await, [old[0]]);
    assert_eq!(found("/sales?q=0977777777").await, [old[1]]);
    assert_eq!(found("/receipts?q=inv/42").await, settled);
    assert_eq!(found("/receipts?q=0977777777").await, settled[..1]);

    // It paid for two, whose numbers are shown together.
    assert_eq!(found("/receipts?q=/old").await, settled[..1]);

    // A shop's code can look like a phone number.
    shops.db.run(&format!(
        "UPDATE shops SET code = '012345678' WHERE id = 2;
         UPDATE sales SET number = '012345678-S-000001' WHERE id = {two}"
    ));
    assert_eq!(found("/sales?q=012345678").await, [two]);

    // A counter can get as long as a phone number.
    shops.db.run(&format!(
        "UPDATE counters SET last = 2091234567 WHERE kind = 'S' AND shop_id = 1;
         UPDATE sales SET number = 'A-S-2091234567' WHERE id = {nobody}"
    ));
    assert_eq!(found("/sales?q=091234567").await, [nobody, paid, one]);
}

#[tokio::test]
async fn cash_days_of_a_year_are_those_of_each_day() {
    let shops = open().await;
    let setup = Setup::new(&shops.app, &shops.db);
    let owner = setup.login("owner", Some(1)).await;
    let other = setup.login("owner", Some(2)).await;
    let mut round = 0;
    for days in [500, 90, 40, 31] {
        round += 1;
        for (who, times) in [(&owner, 1), (&other, round % 2)] {
            for _ in 0..times {
                let sale = json!({
                    "lines": [{ "product_id": 1, "qty": round, "unit_price_cents": 1_000 }],
                    "paid_cents": round * 1_000, "price_level": 1,
                });
                setup.ok(who, "POST", "/sales", sale).await;
            }
        }
        let spent = json!({ "category": "Tea", "amount_cents": 300 });
        setup.ok(&other, "POST", "/expenses", spent).await;
        if round > 2 {
            let counted = json!({ "counted_cents": 5_000 });
            setup.ok(&owner, "POST", "/cash-counts", counted).await;
        }
        for table in [
            "sales",
            "receipts",
            "expenses",
            "day_totals",
            "cash_counts",
            "stock_moves",
        ] {
            for by in [-100_000 - days, 100_000] {
                shops.db.run(&format!(
                    "UPDATE {table} SET business_date = business_date + {by}
                     WHERE business_date > {TODAY} - 30 OR business_date < {TODAY} - 50000"
                ));
            }
        }
    }
    let day = |ago: i64| {
        let sql = format!("SELECT ({TODAY} - {ago})::TEXT");
        shops
            .db
            .query(&sql, |row| row.get::<_, String>(0))
            .remove(0)
    };
    for shop in ["", "&shop_id=1", "&shop_id=2"] {
        let mut each = Vec::new();
        for ago in [31, 40, 90, 500] {
            let path = format!("/cash-days?from={0}&to={0}{shop}", day(ago));
            let rows = setup.ok(&owner, "GET", &path, Value::Null).await;
            each.extend(rows.as_array().unwrap().iter().cloned());
        }
        assert!(each.len() >= 4, "{each:?}");
        let path = format!("/cash-days?from={}{shop}", day(900));
        let all = setup.ok(&owner, "GET", &path, Value::Null).await;
        assert_eq!(all, Value::Array(each));
        let path = format!("/cash-days?from={}&to={}{shop}", day(5), day(9));
        assert_eq!(setup.ok(&owner, "GET", &path, Value::Null).await, json!([]));
    }
}
