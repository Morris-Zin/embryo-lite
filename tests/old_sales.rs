//! Vouchers of the program that a shop used before: what a file brings in, who finds what, and
//! that nothing else of the system counts them.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use common::Database;
use common::lab::{Ask, Setup, send};
use embryo_lite::{App, Side, admin, ops, router};
use serde_json::{Value, json};
use tempfile::TempDir;

static NEXT: AtomicU64 = AtomicU64::new(0);
const HEAD: &str = "number,kind,date,time,customer,phone,discount,other,total,paid,code,name,qty,price,amount,cost";

struct Shops {
    app: Router,
    state: App,
    db: Database,
    dir: TempDir,
    owner: String,
}

impl Shops {
    /// Shops A and B, the customer Aye, and the product PEN.
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state.clone());
        let setup = Setup::new(&app, &db);
        let owner = setup.login("owner", None).await;
        for code in ["A", "B"] {
            let shop = json!({ "code": code, "name": format!("Shop {code}"), "history_days": 4 });
            setup.ok(&owner, "POST", "/shops", shop).await;
        }
        let aye = json!({ "name": "Aye", "phone": "0911111111" });
        setup.ok(&owner, "POST", "/parties/customers", aye).await;
        let maker = json!({ "name": "Maker", "phone": "0922222222" });
        setup.ok(&owner, "POST", "/parties/suppliers", maker).await;
        let pen =
            json!({ "code": "PEN", "name": "Pen", "sale_unit": "pcs", "prices": { "1": 100_000 } });
        setup.ok(&owner, "POST", "/products", pen).await;
        Self {
            app,
            state,
            db,
            dir: tempfile::tempdir().unwrap(),
            owner,
        }
    }

    async fn import(&self, shop: &str, rows: &str) -> Result<usize, String> {
        let file = self.dir.path().join("old.csv");
        std::fs::write(&file, format!("{HEAD}\n{rows}\n")).unwrap();
        ops::import(&self.state, "old-sales", Some(shop), &file).await
    }

    async fn import_bought(&self, shop: &str, rows: &str) -> Result<usize, String> {
        let file = self.dir.path().join("bought.csv");
        let head = HEAD.replace("customer", "supplier") + ",note";
        std::fs::write(&file, format!("{head}\n{rows}\n")).unwrap();
        ops::import(&self.state, "old-purchases", Some(shop), &file).await
    }

    async fn ask(&self, who: &str, path: &str) -> (u16, Value) {
        let ask = Ask {
            name: "old sales",
            who: 0,
            method: "GET",
            path: path.to_owned(),
            body: Value::Null,
        };
        let key = format!("old-sales-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let answer = send(&self.app, who, &key, &ask).await;
        (answer.status, answer.body)
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.ask(&self.owner, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn numbers(&self, who: &str, path: &str) -> Vec<String> {
        let (status, body) = self.ask(who, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        let rows = body.as_array().unwrap().iter();
        rows.map(|row| row["number"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn staff(&self, name: &str, rights: &[&str]) -> String {
        let setup = Setup::new(&self.app, &self.db);
        let mut body = json!({ "username": name, "password": "long-password", "shop_ids": [1] });
        for right in rights {
            body[right] = json!(true);
        }
        setup.ok(&self.owner, "POST", "/staff", body).await;
        setup.login(name, None).await
    }

    fn adds_up(&self) {
        assert_eq!(ops::check(&self.db.address), Ok(vec![]));
    }

    fn day(&self, ago: i64) -> String {
        let sql = format!("SELECT ((now() AT TIME ZONE 'Asia/Yangon')::DATE - {ago})::TEXT");
        self.db.query(&sql, |row| row.get(0)).remove(0)
    }
}

const MONTH: &str = "\
V1,sale,2026-01-05,09:30,Aye,0911111111,100,2000,3900,3000,PEN,Pen,2,500,1000,600
V1,sale,2026-01-05,09:30,Aye,0911111111,100,2000,3900,3000,GONE,Old cup,3,333.33,1000,\"1,200.50\"
V2,sale,2026-01-05,10:00,Passer-by,,,,500,500,pen,Pen,1,500,500,300
R1,return,2026-01-06,,Aye,0911111111,,,500,500,PEN,Pen,1,500,500,300";

#[tokio::test]
async fn a_file_brings_in_vouchers_as_they_were() {
    let t = Shops::open().await;
    assert_eq!(t.import("A", MONTH).await, Ok(4));
    let list = t.get("/old-sales").await;
    let numbers = t.numbers(&t.owner, "/old-sales").await;
    assert_eq!(numbers, ["R1", "V2", "V1"]);
    let first = &list[2];
    assert_eq!(first["customer_id"], 1);
    assert_eq!(first["goods_cents"], 200_000);
    assert_eq!(first["other_cents"], 200_000);
    assert_eq!(first["was_due_cents"], 90_000);
    assert_eq!(first["cost_cents"], 180_050);
    // 09:30 in Yangon.
    assert_eq!(first["sold_at"], 1_767_582_000);
    assert_eq!(first["shop"], "Shop A");
    assert_eq!(list[1]["customer_id"], Value::Null);
    assert_eq!(list[1]["customer"], "Passer-by");
    let whole = t.get(&format!("/old-sales/{}", first["id"])).await;
    assert_eq!(
        whole["lines"],
        json!([
            { "product_id": 1, "code": "PEN", "name": "Pen", "qty": 2,
              "unit_price_cents": 50_000, "amount_cents": 100_000, "cost_cents": 60_000 },
            { "product_id": null, "code": "GONE", "name": "Old cup", "qty": 3,
              "unit_price_cents": 33_333, "amount_cents": 100_000, "cost_cents": 120_050 },
        ])
    );
    assert_eq!(t.ask(&t.owner, "/old-sales/99").await.0, 404);
    t.adds_up();
}

#[tokio::test]
async fn a_wrong_file_changes_nothing() {
    let t = Shops::open().await;
    t.import("A", MONTH).await.unwrap();
    let before = t.get("/old-sales").await;
    let row = |number: &str, date: &str, total: &str| {
        format!("{number},sale,{date},,,,,,{total},0,PEN,Pen,1,5,5,")
    };
    let good = row("V8", "2026-01-05", "5");
    for (bad, why) in [
        (row("V9", "2026-01-07", "6"), "do not add up"),
        (row("V9", "2999-01-07", "5"), "has not come yet"),
        (row("V9", "7.1.2026", "5"), "the date is not like"),
        (row("V8", "2026-01-07", "5"), "its lines differ"),
        (row("", "2026-01-07", "5"), "is not a voucher number"),
        (
            row("V9", "2025-12-05", "5"),
            "from 2025-12-05 to 2026-01-05, and 31 days",
        ),
        // It stands on a day that this file does not replace.
        (row("R1", "2026-01-05", "5"), "R1 of 2026-01-06 is already"),
        (
            format!("{}\n{good}", row("V9", "2026-01-07", "5")),
            "V8 is in the file twice",
        ),
        (good.replace("sale", "sold"), "the kind is neither"),
        (good.replace(",1,5,5,", ",-1,5,5,"), "invalid_quantity"),
        (
            row("V9", "2026-01-07", "6").replace(",,6,", "-1,,6,"),
            "the discount is below zero",
        ),
        (good.replace("V8", "9.1E+12"), "spoiled"),
        (
            good.replace("V8,sale,2026-01-05,", "V7,sale,2026-01-05,9.30"),
            "the time is not like",
        ),
    ] {
        let error = t.import("A", &format!("{good}\n{bad}")).await.unwrap_err();
        assert!(error.contains(why), "{why}: {error}");
        assert_eq!(t.get("/old-sales").await, before, "{why}");
    }
    assert!(t.import("X", MONTH).await.unwrap_err().contains("no shop"));
}

#[tokio::test]
async fn a_day_that_became_empty_is_replaced_too() {
    let t = Shops::open().await;
    let sale = |number: &str, day: u8| {
        format!("{number},sale,2026-01-0{day},,,,,,500,500,PEN,Pen,1,500,500,300")
    };
    let month = [sale("V1", 5), sale("V2", 6), sale("V3", 8)].join("\n");
    t.import("A", &month).await.unwrap();
    // V2 moved to the 7th, and nothing is left on the 6th.
    let moved = [sale("V1", 5), sale("V2", 7), sale("V3", 8)].join("\n");
    assert_eq!(t.import("A", &moved).await, Ok(3));
    let numbers = t.numbers(&t.owner, "/old-sales").await;
    assert_eq!(numbers, ["V3", "V2", "V1"]);
    let cancelled = [sale("V1", 5), sale("V3", 8)].join("\n");
    assert_eq!(t.import("A", &cancelled).await, Ok(2));
    assert_eq!(t.numbers(&t.owner, "/old-sales").await, ["V3", "V1"]);
    // No file can say that the last day is empty now.
    let remove = async |shop: &str, from: &str, to: &str| {
        ops::remove_old(&t.state, Side::Sales, shop, from, to).await
    };
    assert_eq!(remove("B", "2026-01-01", "2026-01-31").await, Ok(0));
    assert_eq!(remove("a", "2026-01-06", "2026-01-31").await, Ok(1));
    assert_eq!(t.numbers(&t.owner, "/old-sales").await, ["V1"]);
    assert!(remove("X", "2026-01-06", "2026-01-31").await.is_err());
    assert!(remove("A", "6.1.2026", "2026-01-31").await.is_err());
    t.adds_up();
}

#[tokio::test]
async fn two_files_for_the_same_days_are_not_both_kept() {
    let t = Shops::open().await;
    let file = |name: &str| {
        let path = t.dir.path().join(name);
        let rows: Vec<String> = (0..50)
            .map(|n| format!("{name}{n},sale,2026-01-05,,,,,,500,500,PEN,Pen,1,500,500,300"))
            .collect();
        std::fs::write(&path, format!("{HEAD}\n{}\n", rows.join("\n"))).unwrap();
        path
    };
    let (one, two) = (file("X"), file("Y"));
    for _ in 0..4 {
        let (first, second) = tokio::join!(
            ops::import(&t.state, "old-sales", Some("A"), &one),
            ops::import(&t.state, "old-sales", Some("A"), &two),
        );
        assert_eq!((first, second), (Ok(50), Ok(50)));
        let totals = t.get("/old-sales/totals?by=shop").await;
        assert_eq!(totals["totals"]["vouchers"], 50);
    }
    // The same file twice at once goes in once.
    let (first, second) = tokio::join!(
        ops::import(&t.state, "old-sales", Some("A"), &one),
        ops::import(&t.state, "old-sales", Some("A"), &one),
    );
    assert_eq!((first, second), (Ok(50), Ok(50)));
}

#[tokio::test]
async fn a_newer_file_replaces_only_its_days_of_its_shop() {
    let t = Shops::open().await;
    t.import("A", MONTH).await.unwrap();
    // The same numbers in another shop are other vouchers.
    t.import("B", MONTH).await.unwrap();
    let corrected = "V2,sale,2026-01-05,10:00,,,,,450,450,PEN,Pen,1,450,450,300";
    assert_eq!(t.import("A", corrected).await, Ok(1));
    let of = |shop: i64| format!("/old-sales?shop_id={shop}");
    assert_eq!(t.numbers(&t.owner, &of(1)).await, ["R1", "V2"]);
    assert_eq!(t.numbers(&t.owner, &of(2)).await, ["R1", "V2", "V1"]);
    assert_eq!(t.get(&of(1)).await[1]["total_cents"], 45_000);
    let lines: Vec<i64> =
        t.db.query("SELECT COUNT(*) FROM old_sale_lines", |row| row.get(0));
    assert_eq!(lines, [6]);
    t.adds_up();
}

#[tokio::test]
async fn old_vouchers_are_found_by_day_words_amount_customer_and_page() {
    let t = Shops::open().await;
    t.import("A", MONTH).await.unwrap();
    for (query, found) in [
        ("from=2026-01-06", &["R1"][..]),
        ("to=2026-01-05", &["V2", "V1"]),
        ("q=passer", &["V2"]),
        ("q=v1", &["V1"]),
        ("q=3900", &["V1"]),
        ("q=0911", &["R1", "V1"]),
        ("customer_id=1", &["R1", "V1"]),
        ("customer_id=2", &[]),
        ("unpaid=true", &["V1"]),
        ("before_id=2", &["V1"]),
    ] {
        let numbers = t.numbers(&t.owner, &format!("/old-sales?{query}")).await;
        assert_eq!(numbers, found, "{query}");
    }
}

#[tokio::test]
async fn a_list_does_not_go_on_after_a_voucher_that_was_replaced() {
    let t = Shops::open().await;
    t.import("A", MONTH).await.unwrap();
    let last = t.get("/old-sales").await[1]["id"].as_i64().unwrap();
    let rest = format!("/old-sales?before_id={last}");
    assert_eq!(t.numbers(&t.owner, &rest).await, ["V1"]);
    t.import("A", MONTH).await.unwrap();
    let (status, body) = t.ask(&t.owner, &rest).await;
    assert_eq!((status, &body["error"]), (409, &json!("changed_since")));
    let numbers = t.numbers(&t.owner, "/old-sales").await;
    assert_eq!(numbers, ["R1", "V2", "V1"]);
}

#[tokio::test]
async fn totals_add_up_the_same_in_every_way() {
    let t = Shops::open().await;
    t.import("A", MONTH).await.unwrap();
    t.import(
        "B",
        "V7,sale,2026-02-01,,Aye,0911111111,,,700,700,PEN,Pen,1,700,700,",
    )
    .await
    .unwrap();
    let by = async |by: &str| t.get(&format!("/old-sales/totals?by={by}")).await;
    let shops = by("shop").await;
    assert_eq!(
        shops["totals"],
        json!({ "vouchers": 3, "sales_cents": 510_000, "returns": 1, "returns_cents": 50_000,
                "net_sales_cents": 460_000, "other_cents": 200_000, "cost_cents": 180_050,
                "gross_profit_cents": 9_950, "without_cost": 1 })
    );
    assert_eq!(shops["rows"][0]["first_date"], "2026-01-05");
    assert_eq!(shops["rows"][0]["last_date"], "2026-01-06");
    let months = by("month").await;
    assert_eq!(months["rows"][0]["month"], "2026-02");
    let customers = by("customer").await;
    assert_eq!(customers["rows"][0]["customer"], "Aye");
    assert_eq!(customers["rows"][0]["customer_id"], 1);
    assert_eq!(customers["rows"][0]["net_sales_cents"], 410_000);
    assert_eq!(customers["rows"][1]["customer"], "Passer-by");
    let days = by("day&from=2026-01-05&to=2026-02-28").await;
    assert_eq!(days["rows"].as_array().unwrap().len(), 3);
    for way in [&shops, &months, &customers, &days] {
        assert_eq!(way["totals"], shops["totals"]);
        for field in [
            "net_sales_cents",
            "cost_cents",
            "gross_profit_cents",
            "without_cost",
        ] {
            let rows = way["rows"].as_array().unwrap().iter();
            let sum: i64 = rows.map(|row| row[field].as_i64().unwrap()).sum();
            assert_eq!(way["totals"][field], sum, "{field}");
        }
    }
    let (status, long) = t.ask(&t.owner, "/old-sales/totals?by=day").await;
    assert_eq!((status, &long["error"]), (422, &json!("period_too_long")));
}

#[tokio::test]
async fn staff_see_old_vouchers_as_far_back_as_others_and_no_costs() {
    let t = Shops::open().await;
    let sale = |number: &str, ago: i64| {
        let day = t.day(ago);
        format!("{number},sale,{day},,,,,,500,500,PEN,Pen,1,500,500,300")
    };
    let rows = [sale("NEW", 3), sale("LATE", 4)].join("\n");
    t.import("A", &rows).await.unwrap();
    t.import("B", &rows).await.unwrap();
    let head = t.staff("head", &["can_see_all_vouchers"]).await;
    let list = t.ask(&head, "/old-sales").await.1;
    assert_eq!(t.numbers(&head, "/old-sales").await, ["NEW"]);
    assert_eq!(list[0].get("cost_cents"), None);
    assert_eq!(t.ask(&head, "/old-sales?shop_id=2").await.0, 403);
    // One of them is four days old, and two are of the other shop.
    let seen = async |id: i64| t.ask(&head, &format!("/old-sales/{id}")).await;
    let (status, voucher) = seen(1).await;
    assert_eq!(status, 200);
    assert_eq!(voucher["lines"][0].get("cost_cents"), None);
    for id in 2..=4 {
        assert_eq!(seen(id).await.0, 404);
    }
    let clerk = t.staff("clerk", &[]).await;
    assert_eq!(t.ask(&clerk, "/old-sales").await.0, 403);
    let manager = t.staff("manager", &["can_see_profit"]).await;
    let (_, report) = t.ask(&manager, "/old-sales/totals?by=shop").await;
    assert_eq!(report["totals"]["vouchers"], 2);
    // Who bought is known only to those who also see the vouchers, and as far back.
    let by_customer = "/old-sales/totals?by=customer&from=2026-01-01";
    assert_eq!(t.ask(&manager, by_customer).await.0, 403);
    let both = ["can_see_profit", "can_see_all_vouchers"];
    let deputy = t.staff("deputy", &both).await;
    let (_, buyers) = t.ask(&deputy, by_customer).await;
    assert_eq!(buyers["totals"]["vouchers"], 1);
    assert_eq!(buyers["from"], t.day(3));
    for name in ["cost_cents", "gross_profit_cents", "without_cost"] {
        assert_eq!(report["totals"].get(name), None);
        assert_eq!(report["rows"][0].get(name), None);
    }
}

#[tokio::test]
async fn nothing_else_counts_old_vouchers() {
    let t = Shops::open().await;
    let day = t.day(0);
    // Some lists are only for whoever works in a shop.
    let inside = Setup::new(&t.app, &t.db).login("owner", Some(1)).await;
    let paths = [
        "/sales?shop_id=1".to_owned(),
        "/old-debts".to_owned(),
        "/receipts?shop_id=1".to_owned(),
        "/reports/today?shop_id=1".to_owned(),
        format!("/reports/profit?from=2020-01-01&to={day}"),
        format!("/reports/sales-profit?from=2020-01-01&to={day}"),
        "/reports/debts".to_owned(),
        "/products/1/stock".to_owned(),
        "/products/1/ledger?shop_id=1".to_owned(),
        "/products/1/recent-sales?all_shops=true".to_owned(),
        "/customers/1/unpaid?shop_id=1".to_owned(),
        "/cash-days?shop_id=1".to_owned(),
        "/purchases?shop_id=1".to_owned(),
        "/suppliers/1/unpaid?shop_id=1".to_owned(),
        "/price-list/suppliers".to_owned(),
    ];
    let look = async || {
        let mut seen = Vec::new();
        for path in &paths {
            seen.push(t.ask(&inside, path).await);
        }
        seen
    };
    let before = look().await;
    assert!(
        before.iter().all(|(status, _)| *status == 200),
        "{before:?}"
    );
    let sale = format!("V1,sale,{day},,Aye,0911111111,,,500,0,PEN,Pen,1,500,500,300");
    t.import("A", &sale).await.unwrap();
    let bought = format!("P1,purchase,{day},,Maker,0922222222,,,500,0,PEN,Pen,1,500,500,300,");
    t.import_bought("A", &bought).await.unwrap();
    assert_eq!(look().await, before);
    t.adds_up();
}

/// The report on what sales earned can have both, by date, and every page goes on where the last
/// one ended.
#[tokio::test]
async fn old_and_new_sales_stand_in_one_report() {
    let t = Shops::open().await;
    let (today, before) = (t.day(0), t.day(1));
    let rows = format!(
        "V1,sale,{before},09:30,Aye,0911111111,100,2000,3900,3000,PEN,Pen,2,500,1000,600
V1,sale,{before},09:30,Aye,0911111111,100,2000,3900,3000,GONE,Old cup,3,333.33,1000,700
V2,sale,{today},,,,,,500,500,PEN,Pen,1,500,500,
R1,return,{today},,Aye,0911111111,,50,550,550,PEN,Pen,1,500,500,300"
    );
    t.import("A", &rows).await.unwrap();
    let other = format!("W1,sale,{before},10:00,,,,,500,500,PEN,Pen,1,500,500,200");
    t.import("B", &other).await.unwrap();
    let setup = Setup::new(&t.app, &t.db);
    let inside = setup.login("owner", Some(1)).await;
    let opening = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 10,
                          "unit_cost_cents": 40_000 });
    setup
        .ok(&inside, "POST", "/stock-adjustments", opening)
        .await;
    let mut new = Vec::new();
    for customer in [json!(1), Value::Null] {
        let sale = json!({ "customer_id": customer, "lines": [{ "product_id": 1, "qty": 1 }],
                           "paid_cents": 100_000 });
        let sold = setup.ok(&inside, "POST", "/sales", sale).await;
        new.insert(0, sold["number"].as_str().unwrap().to_owned());
    }
    let named = |report: &Value| -> Vec<String> {
        let rows = report["vouchers"].as_array().unwrap().iter();
        rows.map(|row| row["number"].as_str().unwrap().to_owned())
            .collect()
    };
    // Only this is still owed, whatever the old voucher says.
    let owed = json!({ "shop_id": 1, "debts": [{ "customer_id": 1, "number": "V1", "date": before,
                                                  "due_cents": 40_000 }] });
    setup.ok(&t.owner, "POST", "/old-debts", owed).await;
    let path = format!("/reports/sales-profit?from={before}&to={today}");
    let only_new = t.get(&path).await;
    assert_eq!(named(&only_new), new);

    let path = format!("{path}&with_old=true");
    let both = t.get(&path).await;
    let mut all = new.clone();
    all.extend(["V2", "W1", "V1"].map(String::from));
    assert_eq!(named(&both), all);
    let totals = json!({
        "vouchers": 5, "pieces": 9, "subtotal_cents": 500_000, "discount_cents": 10_000,
        "other_cents": 200_000, "total_cents": 690_000, "paid_cents": 650_000,
        "due_cents": 40_000, "cost_cents": 230_000, "gross_profit_cents": 210_000,
        "returns_cents": 55_000, "returned_cost_cents": 30_000,
        "gross_profit_after_returns_cents": 190_000, "without_cost": 1,
    });
    assert_eq!(both["totals"], totals);
    let one = &both["vouchers"][4];
    let shown = [
        "old_program",
        "customer",
        "subtotal_cents",
        "discount_cents",
        "other_cents",
        "total_cents",
        "paid_cents",
        "due_cents",
        "cost_cents",
        "gross_profit_cents",
        "entered_by",
        "shop",
    ];
    assert_eq!(
        json!(shown.map(|name| &one[name])),
        json!([
            true, "Aye", 200_000, 10_000, 200_000, 390_000, 350_000, 40_000, 130_000, 60_000, "",
            "Shop A"
        ])
    );
    // The discount is shared, so that the lines add up to the voucher.
    let of_line = |name: &str| json!([one["lines"][0][name], one["lines"][1][name]]);
    assert_eq!(of_line("gross_profit_cents"), json!([35_000, 25_000]));
    assert_eq!(of_line("product_id"), json!([1, null]));
    assert_eq!(of_line("unit"), json!(["pcs", ""]));
    // Without a cost nobody knows what was earned.
    let unknown = &both["vouchers"][2];
    assert_eq!(unknown["gross_profit_cents"], Value::Null);
    assert_eq!(unknown["lines"][0]["gross_profit_cents"], Value::Null);

    for most in 1..=5 {
        let mut found: Vec<String> = Vec::new();
        let mut next = String::new();
        loop {
            let page = t.get(&format!("{path}&limit={most}{next}")).await;
            assert_eq!(page["totals"], totals);
            let Some(last) = page["vouchers"].as_array().unwrap().last() else {
                break;
            };
            let old = last["old_program"] == true;
            next = format!("&before_id={}&before_old={old}", last["id"]);
            found.extend(named(&page));
        }
        assert_eq!(found, all, "{most} at once");
    }
    let of_aye = t.get(&format!("{path}&customer_id=1")).await;
    assert_eq!(named(&of_aye), [new[1].as_str(), "V1"]);
    assert_eq!(of_aye["totals"], Value::Null);
    for wrong in ["supplier_id=1", "supplier_id=1&customer_id=1"] {
        let (status, why) = t.ask(&t.owner, &format!("{path}&{wrong}")).await;
        assert_eq!(
            (status, &why["error"]),
            (422, &json!("invalid_party")),
            "{wrong}"
        );
    }
    let of_shop = t.get(&format!("{path}&shop_id=2")).await;
    assert_eq!(named(&of_shop), ["W1"]);
    let gone = format!("{path}&before_old=true&before_id=999");
    assert_eq!(t.ask(&t.owner, &gone).await.0, 409);

    // Staff see their own shop, as far back as other vouchers.
    let rights = ["can_see_profit", "can_see_all_vouchers", "can_see_costs"];
    let clerk = t.staff("clerk", &rights).await;
    let older = format!("V0,sale,{},,,,,,500,500,PEN,Pen,1,500,500,300", t.day(9));
    t.import("A", &older).await.unwrap();
    let (_, mine) = t
        .ask(
            &clerk,
            "/reports/sales-profit?from=2020-01-01&with_old=true",
        )
        .await;
    assert_eq!(
        named(&mine),
        [&new[..], &["V2".into(), "V1".into()]].concat()
    );
    assert_eq!(mine["totals"]["vouchers"], 4);
    let hidden = t.staff("hidden", &rights[..2]).await;
    assert_eq!(t.ask(&hidden, &path).await.0, 403);
    t.adds_up();
}

/// Every page of a list goes on where the last one ended, however long the pages are.
async fn pages(t: &Shops, path: &str, all: &[&str]) {
    for most in 1..=all.len() + 1 {
        let mut found: Vec<String> = Vec::new();
        let mut next = String::new();
        loop {
            let page = t.get(&format!("{path}&limit={most}{next}")).await;
            let Some(last) = page.as_array().unwrap().last() else {
                break;
            };
            let old = last["old_program"] == true;
            next = format!("&before_id={}&before_old={old}", last["id"]);
            let numbers = page.as_array().unwrap().iter().map(|row| &row["number"]);
            found.extend(numbers.map(|number| number.as_str().unwrap().to_owned()));
        }
        assert_eq!(found, all, "{path}, {most} at once");
    }
}

/// In one list by date, each once: an old voucher and the debt that is left of it are the same.
#[tokio::test]
async fn old_and_new_vouchers_stand_in_one_list() {
    let t = Shops::open().await;
    let (today, before) = (t.day(0), t.day(1));
    let rows = format!(
        "V1,sale,{before},09:30,Aye,0911111111,100,2000,3900,3000,PEN,Pen,4,500,2000,600
V2,sale,{before},,Passer-by,,,,500,0,PEN,Pen,1,500,500,
V3,sale,{today},,,,,,500,600,PEN,Pen,1,500,500,
R1,return,{today},10:00,Aye,0911111111,,50,550,300,PEN,Pen,1,500,500,300"
    );
    t.import("A", &rows).await.unwrap();
    let other = format!("W1,sale,{before},10:00,,,,,500,500,PEN,Pen,1,500,500,200");
    t.import("B", &other).await.unwrap();
    let setup = Setup::new(&t.app, &t.db);
    let inside = setup.login("owner", Some(1)).await;
    let opening = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 10,
                          "unit_cost_cents": 40_000 });
    setup
        .ok(&inside, "POST", "/stock-adjustments", opening)
        .await;
    let sale = json!({ "customer_id": 1, "lines": [{ "product_id": 1, "qty": 1 }],
                       "paid_cents": 100_000 });
    let sold = setup.ok(&inside, "POST", "/sales", sale).await;
    let new = sold["number"].as_str().unwrap();
    // LOST has no old voucher, so it stands for itself.
    let debts = json!({ "shop_id": 1, "debts": [
        { "customer_id": 1, "number": "V1", "date": before, "due_cents": 70_000 },
        { "customer_id": 1, "number": "LOST", "date": before, "due_cents": 5_000 }] });
    let ids = setup.ok(&t.owner, "POST", "/old-debts", debts).await["ids"].take();

    let path = format!("/sales?from={before}");
    assert_eq!(
        t.numbers(&t.owner, &path).await,
        [new, "OLD LOST", "OLD V1"]
    );
    let path = format!("{path}&with_old=true");
    let all = [new, "V3", "OLD LOST", "W1", "V2", "V1"];
    pages(&t, &path, &all).await;
    for (query, found) in [
        ("shop_id=2", &["W1"][..]),
        ("customer_id=1", &[new, "OLD LOST", "V1"]),
        ("q=aye", &[new, "OLD LOST", "V1"]),
        ("q=v2", &["V2"]),
        ("q=old+v1", &["V1"]),
        ("q=3900", &["V1"]),
        // By the old vouchers V2 is owed too, but nobody owes it any more.
        ("unpaid=true", &["OLD LOST", "V1"]),
        ("unpaid=true&customer_id=1", &["OLD LOST", "V1"]),
        ("unpaid=true&shop_id=2", &[]),
    ] {
        pages(&t, &format!("{path}&{query}"), found).await;
    }

    let shown = async |number: &str| {
        let rows = t.get(&path).await;
        let mut rows = rows.as_array().unwrap().iter();
        let row = rows.find(|row| row["number"] == number).unwrap();
        let named = ["total_cents", "paid_cents", "due_cents", "debt_id"];
        json!(named.map(|name| &row[name]))
    };
    let debt = &ids[0];
    assert_eq!(shown("V1").await, json!([390_000, 320_000, 70_000, debt]));
    assert_eq!(shown("V2").await, json!([50_000, 50_000, 0, null]));
    assert_eq!(shown("V3").await, json!([50_000, 50_000, 0, null]));
    let paid = json!({ "amount_cents": 30_000, "method_id": 1, "seen_due_cents": 70_000 });
    let receipts = format!("/sales/{debt}/receipts");
    setup.ok(&inside, "POST", &receipts, paid).await;
    assert_eq!(shown("V1").await, json!([390_000, 350_000, 40_000, debt]));
    let paid = json!({ "amount_cents": 40_000, "method_id": 1, "seen_due_cents": 40_000 });
    setup.ok(&inside, "POST", &receipts, paid).await;
    assert_eq!(shown("V1").await, json!([390_000, 390_000, 0, debt]));
    assert_eq!(
        t.numbers(&t.owner, &format!("{path}&unpaid=true")).await,
        ["OLD LOST"]
    );

    let row = t.get(&format!("{path}&q=v1")).await[0].clone();
    let fields = [
        "customer",
        "customer_phone",
        "subtotal_cents",
        "discount_cents",
        "other_cents",
    ];
    assert_eq!(
        json!(fields.map(|name| &row[name])),
        json!(["Aye", "0911111111", 200_000, 10_000, 200_000])
    );
    // The fields of a sale of this system are all there.
    let ours = t.get(&path).await[0].clone();
    for name in ours.as_object().unwrap().keys() {
        assert!(row.get(name).is_some(), "{name}");
    }

    let returns = format!("/returns?from={before}&with_old=true");
    pages(&t, &returns, &["R1"]).await;
    pages(&t, &format!("{returns}&customer_id=1"), &["R1"]).await;
    let back = t.get(&returns).await[0].clone();
    let amounts = json!([
        back["total_cents"],
        back["refund_cents"],
        back["old_program"]
    ]);
    assert_eq!(amounts, json!([55_000, 30_000, true]));
    let gone = format!("{path}&before_old=true&before_id=999");
    assert_eq!(t.ask(&t.owner, &gone).await.0, 409);

    // A customer who has another name now is found by both, and also one whom the old voucher
    // does not name clearly.
    t.db.run("UPDATE old_sales SET customer_id = NULL WHERE number = 'V1'");
    pages(
        &t,
        &format!("{path}&customer_id=1"),
        &[new, "OLD LOST", "V1"],
    )
    .await;
    t.db.run("UPDATE customers SET name = 'Mya', search_text = 'mya' WHERE id = 1");
    for query in ["q=mya", "q=aye"] {
        let found = t.numbers(&t.owner, &format!("{path}&{query}")).await;
        assert!(found.contains(&"V1".to_owned()), "{query}: {found:?}");
    }

    // Staff find nothing old without the right to see everybody's, and no other shop's.
    let own = t.staff("own", &["can_see_profit"]).await;
    assert_eq!(t.numbers(&own, &path).await, [""; 0]);
    let all = t.staff("all", &["can_see_all_vouchers"]).await;
    let found = [new, "V3", "OLD LOST", "V2", "V1"];
    assert_eq!(t.numbers(&all, &path).await, found);
    let older = format!("V0,sale,{},,,,,,500,500,PEN,Pen,1,500,500,300", t.day(9));
    t.import("A", &older).await.unwrap();
    let far = "/sales?from=2020-01-01&with_old=true";
    assert_eq!(t.numbers(&all, far).await, found);
    t.adds_up();
}

/// Most old vouchers have no debt. Those are found by a new name or phone as well.
#[tokio::test]
async fn an_old_voucher_without_a_debt_is_found_by_the_name_of_today() {
    let t = Shops::open().await;
    let day = t.day(3);
    let row = |number: &str, kind: &str, who: &str| {
        format!("{number},{kind},{day},,{who},,,500,500,PEN,Pen,1,500,500,")
    };
    let sold = [("V1", "sale"), ("R1", "return")];
    let sold = sold.map(|(number, kind)| row(number, kind, "Aye,0911111111"));
    let other = row("V2", "sale", "Somebody,0944444444");
    t.import("A", &(sold.join("\n") + "\n" + &other))
        .await
        .unwrap();
    let bought = [("P1", "purchase"), ("B1", "return")];
    let bought = bought.map(|(number, kind)| row(number, kind, "Maker,0922222222") + ",");
    t.import_bought("A", &bought.join("\n")).await.unwrap();
    for table in ["customers", "suppliers"] {
        t.db.run(&format!(
            "UPDATE {table} SET name = 'Mya', search_text = 'mya', phone = '0933333333' WHERE id = 1"
        ));
    }
    for (list, found, before) in [
        ("sales", "V1", "aye"),
        ("returns", "R1", "aye"),
        ("purchases", "P1", "maker"),
        ("purchase-returns", "B1", "maker"),
    ] {
        for words in ["mya", "0933333333", before] {
            let path = format!("/{list}?from={day}&to={day}&with_old=true&q={words}");
            assert_eq!(t.numbers(&t.owner, &path).await, [found], "{list} {words}");
        }
    }
    t.adds_up();
}

/// The day of a debt is typed, so it can be another one than that of the old voucher. Whichever
/// days are asked for, the debt is there, and never twice.
#[tokio::test]
async fn a_debt_on_another_day_than_its_voucher_is_not_lost() {
    let t = Shops::open().await;
    let days = |rows: [(&str, i64); 2], kind: &str, who: &str| {
        rows.map(|(number, ago)| {
            let day = t.day(ago);
            format!("{number},{kind},{day},,{who},,,500,0,PEN,Pen,1,500,500,")
        })
    };
    let sold = days([("EARLY", 6), ("LATE", 2)], "sale", "Aye,0911111111");
    t.import("A", &sold.join("\n")).await.unwrap();
    let bought = days([("EARLY", 6), ("LATE", 2)], "purchase", "Maker,0922222222");
    let bought = bought.map(|row| row + ",");
    t.import_bought("A", &bought.join("\n")).await.unwrap();
    let setup = Setup::new(&t.app, &t.db);
    for (route, whose) in [
        ("/old-debts", "customer_id"),
        ("/old-supplier-debts", "supplier_id"),
    ] {
        let debt = |number: &str, ago| {
            // More than the voucher was for, as nobody checks what is typed.
            json!({ whose: 1, "number": number, "date": t.day(ago), "due_cents": 70_000 })
        };
        let debts = json!({ "shop_id": 1, "debts": [debt("EARLY", 1), debt("LATE", 8)] });
        setup.ok(&t.owner, "POST", route, debts).await;
    }
    for list in ["sales", "purchases"] {
        for (from, to, found) in [
            (9, 0, &["LATE", "EARLY"][..]),
            (3, 0, &["OLD EARLY", "LATE"]),
            (9, 4, &["EARLY", "OLD LATE"]),
            (1, 1, &["OLD EARLY"]),
            (8, 7, &["OLD LATE"]),
            (5, 3, &[]),
        ] {
            let path = format!(
                "/{list}?from={}&to={}&with_old=true",
                t.day(from),
                t.day(to)
            );
            pages(&t, &path, found).await;
            pages(&t, &format!("{path}&unpaid=true"), found).await;
            pages(&t, &format!("{path}&q=700"), found).await;
        }
        let path = format!("/{list}?from={}&with_old=true", t.day(9));
        for row in t.get(&path).await.as_array().unwrap() {
            assert_eq!(
                json!([row["paid_cents"], row["due_cents"]]),
                json!([0, 70_000])
            );
        }
    }
    // Staff see four days of vouchers, so of the first one only the debt.
    let clerk = t.staff("clerk", &["can_see_all_vouchers"]).await;
    let far = "/sales?from=2020-01-01&with_old=true";
    assert_eq!(t.numbers(&clerk, far).await, ["OLD EARLY", "LATE"]);
    t.adds_up();
}

/// The same for what was bought.
#[tokio::test]
async fn old_and_new_purchases_stand_in_one_list() {
    let t = Shops::open().await;
    let before = t.day(1);
    let rows = format!(
        "P1,purchase,{before},09:30,Maker,0922222222,100,2000,3900,3000,PEN,Pen,4,500,2000,1500,Came late
P2,purchase,{before},,Maker,0922222222,,,500,0,PEN,Pen,1,500,500,,
R1,return,{before},,Maker,0922222222,,,500,100,PEN,Pen,1,500,500,500,"
    );
    t.import_bought("A", &rows).await.unwrap();
    let setup = Setup::new(&t.app, &t.db);
    let inside = setup.login("owner", Some(1)).await;
    let bought = json!({ "supplier_id": 1, "lines": [{ "product_id": 1, "qty": 1,
                         "unit_price_cents": 40_000 }], "paid_cents": 40_000 });
    let bought = setup.ok(&inside, "POST", "/purchases", bought).await;
    let new = bought["number"].as_str().unwrap();
    let debts = json!({ "shop_id": 1, "debts": [
        { "supplier_id": 1, "number": "P1", "date": before, "due_cents": 70_000 }] });
    let ids = setup
        .ok(&t.owner, "POST", "/old-supplier-debts", debts)
        .await["ids"]
        .take();
    let path = format!("/purchases?from={before}&with_old=true");
    for (query, found) in [
        ("", &[new, "P2", "P1"][..]),
        ("&supplier_id=1", &[new, "P2", "P1"]),
        ("&q=came+late", &["P1"]),
        ("&unpaid=true", &["P1"]),
    ] {
        pages(&t, &format!("{path}{query}"), found).await;
    }
    let rows = t.get(&path).await;
    let old = &rows[2];
    let fields = [
        "goods_cents",
        "freight_cents",
        "paid_cents",
        "due_cents",
        "debt_id",
        "remark",
    ];
    assert_eq!(
        json!(fields.map(|name| &old[name])),
        json!([190_000, 200_000, 320_000, 70_000, ids[0], "Came late"])
    );
    for name in rows[0].as_object().unwrap().keys() {
        assert!(old.get(name).is_some(), "{name}");
    }
    let returns = format!("/purchase-returns?from={before}&with_old=true");
    pages(&t, &returns, &["R1"]).await;
    pages(&t, &format!("{returns}&unpaid=true"), &[]).await;
    let back = t.get(&returns).await[0].clone();
    let fields = [
        "total_cents",
        "received_cents",
        "credited_cents",
        "open_cents",
    ];
    assert_eq!(
        json!(fields.map(|name| &back[name])),
        json!([50_000, 10_000, 40_000, 0])
    );
    // What something cost is for those who may see it.
    let clerk = t.staff("clerk", &["can_see_all_vouchers"]).await;
    assert_eq!(t.numbers(&clerk, &path).await, [""; 0]);
    t.adds_up();
}

const BOUGHT: &str = "\
P1,purchase,2026-01-05,09:30:15,Maker,0922222222,100,2000,3900,3000,PEN,Pen,2,500,1000,1500,Came late
P1,purchase,2026-01-05,09:30:15,Maker,0922222222,100,2000,3900,3000,GONE,Old cup,4,250,1000,2500,Came late
P2,purchase,2026-01-05,10:00,Passer-by,,,,500,500,pen,Pen,1,500,500,,
R1,return,2026-02-06,,Maker,0922222222,,,500,500,PEN,Pen,1,500,500,500,";

/// The same code reads both, so this is about what differs.
#[tokio::test]
async fn purchases_are_kept_apart_from_sales() {
    let t = Shops::open().await;
    let (january, february) = BOUGHT.rsplit_once('\n').unwrap();
    assert_eq!(t.import_bought("A", january).await, Ok(3));
    assert_eq!(t.import_bought("A", february).await, Ok(1));
    assert_eq!(t.numbers(&t.owner, "/old-sales").await, [""; 0]);
    t.import("A", MONTH).await.unwrap();
    let all = ["R1", "P2", "P1"];
    assert_eq!(t.numbers(&t.owner, "/old-purchases").await, all);
    for (query, found) in [
        ("supplier_id=1", &["R1", "P1"][..]),
        ("supplier_id=2", &[]),
        ("q=maker", &["R1", "P1"]),
        ("unpaid=true", &["P1"]),
        ("shop_id=2", &[]),
    ] {
        let path = format!("/old-purchases?{query}");
        assert_eq!(t.numbers(&t.owner, &path).await, found, "{query}");
    }
    let id = t.get("/old-purchases").await[2]["id"].clone();
    let line = |code: &str, product: Value, qty: i64, price: i64, cost: i64| {
        json!({ "product_id": product, "code": code, "qty": qty, "unit_price_cents": price,
                "name": if code == "PEN" { "Pen" } else { "Old cup" },
                "amount_cents": 100_000, "cost_cents": cost })
    };
    assert_eq!(
        t.get(&format!("/old-purchases/{id}")).await,
        json!({ "id": id, "shop_id": 1, "shop": "Shop A", "number": "P1", "is_return": false,
                "date": "2026-01-05", "bought_at": 1_767_582_015, "supplier_id": 1,
                "supplier": "Maker", "phone": "0922222222", "goods_cents": 200_000,
                "discount_cents": 10_000, "other_cents": 200_000, "total_cents": 390_000,
                "was_paid_cents": 300_000, "was_due_cents": 90_000, "cost_cents": 400_000,
                "note": "Came late", "old_program": true,
                "lines": [line("PEN", json!(1), 2, 50_000, 150_000),
                          line("GONE", Value::Null, 4, 25_000, 250_000)] })
    );
    // A purchase that comes again replaces no sale, and the other way round.
    t.import_bought("A", january).await.unwrap();
    let remove =
        async |side| ops::remove_old(&t.state, side, "A", "2026-02-01", "2026-02-28").await;
    assert_eq!(remove(Side::Sales).await, Ok(0));
    assert_eq!(remove(Side::Purchases).await, Ok(1));
    assert_eq!(t.numbers(&t.owner, "/old-sales").await, ["R1", "V2", "V1"]);
    assert_eq!(t.numbers(&t.owner, "/old-purchases").await, ["P2", "P1"]);
    let noted = "V9,sale,2026-03-05,,,,,,500,500,PEN,Pen,1,500,500,,Note";
    let file = t.dir.path().join("noted.csv");
    std::fs::write(&file, format!("{HEAD},note\n{noted}\n")).unwrap();
    let refused = ops::import(&t.state, "old-sales", Some("A"), &file).await;
    assert!(refused.unwrap_err().contains("is not kept"));
    t.adds_up();
}

#[tokio::test]
async fn purchases_add_up_and_are_a_cost() {
    let t = Shops::open().await;
    let (january, february) = BOUGHT.rsplit_once('\n').unwrap();
    t.import_bought("A", january).await.unwrap();
    t.import_bought("A", february).await.unwrap();
    let by = async |by: &str| t.get(&format!("/old-purchases/totals?by={by}")).await;
    let shops = by("shop").await;
    let all = json!({ "vouchers": 2, "bought_cents": 440_000, "returns": 1, "returns_cents": 50_000,
                      "net_bought_cents": 390_000, "other_cents": 200_000, "cost_cents": 350_000,
                      "without_cost": 1 });
    assert_eq!(shops["totals"], all);
    let suppliers = by("supplier").await;
    assert_eq!(suppliers["rows"][0]["supplier"], "Maker");
    assert_eq!(suppliers["rows"][0]["supplier_id"], 1);
    assert_eq!(suppliers["rows"][0]["net_bought_cents"], 340_000);
    assert_eq!(suppliers["rows"][1]["supplier"], "Passer-by");
    for way in [
        by("month").await,
        by("day&from=2026-01-01&to=2026-12-31").await,
        suppliers,
    ] {
        assert_eq!(way["totals"], all);
        let rows = way["rows"].as_array().unwrap().iter();
        let sum: i64 = rows
            .map(|row| row["net_bought_cents"].as_i64().unwrap())
            .sum();
        assert_eq!(sum, 390_000);
    }

    let paths = [
        "/old-purchases",
        "/old-purchases/1",
        "/old-purchases/totals?by=shop",
    ];
    for rights in [
        &["can_see_all_vouchers", "can_see_profit"][..],
        &["can_see_costs", "can_see_profit"],
    ] {
        let who = t.staff(rights[0], rights).await;
        for path in paths {
            assert_eq!(t.ask(&who, path).await.0, 403, "{path}");
        }
    }
    let buyer = t
        .staff("buyer", &["can_see_all_vouchers", "can_see_costs"])
        .await;
    // They are older than this shop lets staff look back.
    assert_eq!(t.numbers(&buyer, paths[0]).await, [""; 0]);
    assert_eq!(t.ask(&buyer, paths[1]).await.0, 404);
    assert_eq!(t.ask(&buyer, "/old-purchases?shop_id=2").await.0, 403);
    // So no sum of a single day gives them away either.
    let today = t.day(0);
    let new = format!("P9,purchase,{today},,Maker,,,,700,700,PEN,Pen,1,700,700,300,");
    t.import_bought("A", &new).await.unwrap();
    for by in ["day", "month", "shop", "supplier"] {
        let path = format!("/old-purchases/totals?by={by}&from=2026-01-01&to=2026-01-31");
        let (status, old) = t.ask(&buyer, &path).await;
        assert_eq!((status, &old["rows"]), (200, &json!([])), "{by}");
        assert_eq!(old["totals"]["vouchers"], 0, "{by}");
        let (_, new) = t
            .ask(
                &buyer,
                &format!("/old-purchases/totals?by={by}&from={today}"),
            )
            .await;
        assert_eq!(new["totals"]["bought_cents"], 70_000, "{by}");
    }
}

/// Old lines of a product stand among the new ones by date, for those who may see them.
#[tokio::test]
async fn the_history_of_a_product_has_old_and_new_lines() {
    let t = Shops::open().await;
    let (far, near, today) = (t.day(9), t.day(2), t.day(0));
    let old = format!(
        "V1,sale,{far},09:30,Aye,0911111111,,,1000,1000,PEN,Pen,2,500,1000,600
V2,sale,{near},10:00,,,,,400,400,PEN,Pen,1,400,400,300
V2,sale,{near},10:00,,,,,400,400,GONE,Cup,1,0,0,
R1,return,{near},,Aye,0911111111,,,500,500,PEN,Pen,1,500,500,300"
    );
    assert_eq!(t.import("A", &old).await, Ok(4));
    let other = format!("W1,sale,{near},09:30,Aye,0911111111,,,450,450,PEN,Pen,1,450,450,300");
    assert_eq!(t.import("B", &other).await, Ok(1));
    let bought = format!(
        "P1,sale,{near},09:30,Maker,0922222222,,50,1100,0,PEN,Pen,3,350,1050,1100,
P1,sale,{near},09:30,Maker,0922222222,,50,1100,0,PEN,Pen,0,350,0,,"
    )
    .replace(",sale,", ",purchase,");
    assert_eq!(t.import_bought("A", &bought).await, Ok(2));

    let setup = Setup::new(&t.app, &t.db);
    let all = ["can_see_all_vouchers", "can_see_costs", "can_purchase"];
    let boss = t.staff("boss", &all).await;
    let buyer = t
        .staff("buyer", &["can_see_all_vouchers", "can_purchase"])
        .await;
    let clerk = t.staff("clerk", &[]).await;
    let sale = json!({ "lines": [{ "product_id": 1, "qty": 1 }], "paid_cents": 100_000, "customer_id": 1 });
    let new = setup.ok(&boss, "POST", "/sales", sale).await;
    let new = new["number"].as_str().unwrap().to_owned();
    let goods = json!({ "supplier_id": 1, "lines": [{ "product_id": 1, "qty": 1, "unit_price_cents": 40_000 }] });
    let got = setup.ok(&boss, "POST", "/purchases", goods).await;
    let got = got["number"].as_str().unwrap().to_owned();

    let sales = "/products/1/recent-sales";
    let joined = "/products/1/recent-sales?with_old=true";
    assert_eq!(t.numbers(&boss, sales).await, [new.as_str()], "as before");
    // V1 is further back than staff may look, and nobody sees what came back.
    assert_eq!(t.numbers(&boss, joined).await, [new.as_str(), "V2"]);
    assert_eq!(t.numbers(&clerk, joined).await, [] as [&str; 0]);
    let everywhere = format!("{joined}&all_shops=true");
    let rows = t.get(&everywhere).await;
    let shown = |row: &Value| {
        let (qty, price) = (row["qty"].as_i64(), row["unit_price_cents"].as_i64());
        format!("{} {} {qty:?} {price:?}", row["number"], row["shop"]).replace(['"', '\\'], "")
    };
    let mut lines: Vec<String> = rows.as_array().unwrap().iter().map(shown).collect();
    lines[1..3].sort();
    assert_eq!(
        lines,
        [
            format!("{new} Shop A Some(1) Some(100000)"),
            "V2 Shop A Some(1) Some(40000)".to_owned(),
            "W1 Shop B Some(1) Some(45000)".to_owned(),
            "V1 Shop A Some(2) Some(50000)".to_owned(),
        ]
    );
    assert_eq!(rows[0]["date"], today.as_str());
    assert_eq!(rows[0].get("old_program"), None);
    assert_eq!(rows[3]["old_program"], true);
    assert_eq!(rows[3]["customer"], "Aye");
    let whole = format!("/old-sales/{}", rows[3]["sale_id"]);
    let whole = t.get(&whole).await;
    assert_eq!(rows[3]["total_cents"], whole["total_cents"]);
    assert_eq!(rows[3]["created_at"], whole["sold_at"]);
    assert!(rows[3]["total_cents"].as_i64() > Some(0));
    let walk_in = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["number"] == "V2");
    assert_eq!(walk_in.unwrap()["customer"], Value::Null);
    assert_eq!(walk_in.unwrap()["foc"], false);
    let free = format!("F1,sale,{far},09:30,,,,,0,0,PEN,Pen,1,0,0,300");
    assert_eq!(t.import("B", &free).await, Ok(1));
    let (_, all) = t.ask(&t.owner, &everywhere).await;
    let given = all
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["number"] == "F1");
    assert_eq!(given.unwrap()["foc"], true);
    let his = format!("{everywhere}&customer_id=1");
    assert_eq!(t.numbers(&t.owner, &his).await, [new.as_str(), "W1", "V1"]);

    // V2 names nobody, but its debt does.
    let debts = json!({ "shop_id": 1, "debts": [
        { "customer_id": 1, "number": "V2", "date": near, "due_cents": 5_000 }] });
    setup.ok(&t.owner, "POST", "/old-debts", debts).await;
    let of_his = t.numbers(&boss, &format!("{joined}&customer_id=1")).await;
    assert_eq!(of_his, [new.as_str(), "V2"]);
    let mut of_his = t.numbers(&t.owner, &his).await;
    of_his[1..3].sort();
    assert_eq!(of_his, [new.as_str(), "V2", "W1", "V1"]);

    let purchases = "/products/1/recent-purchases?with_old=true";
    assert_eq!(
        t.numbers(&boss, purchases).await,
        [got.as_str(), "P1", "P1"]
    );
    // What something was bought for is a cost, so without that right it is only the own ones.
    assert_eq!(t.numbers(&buyer, purchases).await, [] as [&str; 0]);
    assert_eq!(t.numbers(&clerk, purchases).await, [] as [&str; 0]);
    let (_, rows) = t.ask(&boss, purchases).await;
    assert_eq!(rows[1]["supplier"], "Maker");
    assert_eq!(rows[1]["unit"], "pcs");
    assert_eq!(rows[1]["unit_price_cents"], 35_000);
    assert_eq!(rows[1]["landed_unit_cost_cents"], 36_666);
    assert_eq!(rows[2]["landed_unit_cost_cents"], Value::Null);
    t.adds_up();
}

/// Thirty lines are the newest thirty of both.
#[tokio::test]
async fn a_long_history_of_a_product_is_cut_after_both_were_joined() {
    let t = Shops::open().await;
    let day = t.day(1);
    let rows: Vec<String> = (10..50)
        .map(|n| format!("V{n},sale,{day},09:30,,,,,500,500,PEN,Pen,1,500,500,300"))
        .collect();
    assert_eq!(t.import("A", &rows.join("\n")).await, Ok(40));
    let boss = t.staff("boss", &["can_see_all_vouchers"]).await;
    let setup = Setup::new(&t.app, &t.db);
    let sale = json!({ "lines": [{ "product_id": 1, "qty": 1 }], "paid_cents": 100_000 });
    let new = setup.ok(&boss, "POST", "/sales", sale).await;
    let found = t
        .numbers(&boss, "/products/1/recent-sales?with_old=true")
        .await;
    assert_eq!(found.len(), 30);
    assert_eq!(found[0], new["number"].as_str().unwrap());
    assert_eq!((found[1].as_str(), found[29].as_str()), ("V49", "V21"));
}

/// What was sold while the line was down comes late, with its own day.
#[tokio::test]
async fn late_sales_do_not_push_newer_ones_out_of_the_history() {
    let t = Shops::open().await;
    let boss = t.staff("boss", &["can_see_all_vouchers"]).await;
    let setup = Setup::new(&t.app, &t.db);
    let sale = json!({ "lines": [{ "product_id": 1, "qty": 1 }], "paid_cents": 100_000 });
    let mut sold = Vec::new();
    for _ in 0..33 {
        let one = setup.ok(&boss, "POST", "/sales", sale.clone()).await;
        sold.push(one["number"].as_str().unwrap().to_owned());
    }
    // All but the first two are of yesterday.
    let sql = "SELECT id FROM sales ORDER BY id LIMIT 1 OFFSET 2";
    let third: i64 = t.db.query(sql, |row| row.get(0)).remove(0);
    for (table, id) in [("sales", "id"), ("stock_moves", "ref_id")] {
        t.db.run(&format!(
            "UPDATE {table} SET business_date = business_date - 1 WHERE {id} >= {third}"
        ));
    }
    let path = "/products/1/recent-sales";
    let before = t.numbers(&boss, path).await;
    assert_eq!((before.len(), &before[0]), (30, &sold[32]), "as it was");
    let found = t.numbers(&boss, &format!("{path}?with_old=true")).await;
    assert_eq!(found.len(), 30);
    assert_eq!(found[..3], [&sold[1][..], &sold[0], &sold[32]]);
}

/// What one shop sees of what runs out.
async fn running_out(t: &Shops, who: &str, query: &str) -> Value {
    let (status, body) = t.ask(who, &format!("/reports/running-out?{query}")).await;
    assert_eq!(status, 200, "{body}");
    body
}

/// Sales of the program from before: how many pens on each of the last days, yesterday first.
fn pens(t: &Shops, name: &str, each_day: &[i64]) -> String {
    let rows = each_day.iter().enumerate().map(|(i, qty)| {
        let day = t.day(i as i64 + 1);
        format!("{name}{i},sale,{day},,,,,,500,500,PEN,Pen,{qty},500,500,300")
    });
    rows.collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn what_runs_out_counts_a_sale_that_is_in_both_programs_once() {
    let t = Shops::open().await;
    let setup = Setup::new(&t.app, &t.db);
    let inside = setup.login("owner", Some(1)).await;
    let box_of = json!({ "code": "BOX", "name": "Box of pens", "sale_unit": "box",
                         "prices": { "1": 900_000 } });
    setup.ok(&t.owner, "POST", "/products", box_of).await;
    let link = json!({ "base_product_id": 1, "units": 10 });
    setup.ok(&t.owner, "PUT", "/products/2/link", link).await;
    for (shop, qty) in [(1, 60), (2, 7)] {
        let opening = json!({ "shop_id": shop, "product_id": 1, "reason": "opening",
                              "qty_change": qty, "unit_cost_cents": 40_000 });
        setup
            .ok(&t.owner, "POST", "/stock-adjustments", opening)
            .await;
    }
    // Yesterday in this system: a box and two pens, and one of the pens came back.
    let sale = json!({ "lines": [{ "product_id": 2, "qty": 1 }, { "product_id": 1, "qty": 2 }],
                       "paid_cents": 1_100_000 });
    let sold = setup.ok(&inside, "POST", "/sales", sale).await;
    let line =
        t.db.query("SELECT id FROM sale_lines WHERE product_id = 1", |row| {
            row.get::<_, i64>(0)
        })[0];
    let back = json!({ "sale_id": sold["id"], "lines": [{ "sale_line_id": line, "qty": 1 }] });
    setup.ok(&inside, "POST", "/returns", back).await;
    t.db.a_night_passes();
    // The same 11 were entered in the other program too, and 9 on each of the six days before.
    t.import("A", &pens(&t, "V", &[11, 9, 9, 9, 9, 9]))
        .await
        .unwrap();

    // Six days say nothing yet.
    let report = running_out(&t, &t.owner, "within=90").await;
    assert_eq!(report["shops"][0]["days"], 6);
    assert_eq!(report["shops"][0]["products"], json!([]));

    t.import("A", &pens(&t, "W", &[11, 9, 9, 9, 9, 9, 9]))
        .await
        .unwrap();
    let report = running_out(&t, &t.owner, "").await;
    assert_eq!(report["to"], t.day(1));
    assert_eq!(report["from"], t.day(28));
    let shop = &report["shops"][0];
    assert_eq!(shop["days"], 7);
    assert_eq!(shop["last_sale_date"], t.day(1));
    // 65 in 7 days, and 49 are left. Nobody counts the box as a product of its own.
    let pen = json!({ "product_id": 1, "code": "PEN", "name": "Pen", "unit": "pcs", "stock_qty": 49,
                      "sold_qty": 65, "days_left": 5, "elsewhere": [{ "shop_id": 2, "qty": 7 }] });
    assert_eq!(shop["products"], json!([pen]));
    assert_eq!(shop["count"], 1);
    // Shop B has never sold anything, here or before.
    let other = &report["shops"][1];
    assert_eq!(
        (&other["days"], &other["products"]),
        (&json!(0), &json!([]))
    );
    assert_eq!(other["last_sale_date"], Value::Null);

    // It is in the list exactly as long as it lasts.
    let many = |report: &Value| report["shops"][0]["count"].as_i64();
    assert_eq!(
        many(&running_out(&t, &t.owner, "within=4&shop_id=1").await),
        Some(0)
    );
    assert_eq!(
        many(&running_out(&t, &t.owner, "within=5&shop_id=1").await),
        Some(1)
    );
    for wrong in ["-1", "91"] {
        let path = format!("/reports/running-out?within={wrong}");
        assert_eq!(t.ask(&t.owner, &path).await.0, 422);
    }
}

#[tokio::test]
async fn what_runs_out_leaves_out_one_large_order_and_what_nobody_sells_any_more() {
    let t = Shops::open().await;
    let setup = Setup::new(&t.app, &t.db);
    for code in ["BULK", "OLD", "GONE"] {
        let product =
            json!({ "code": code, "name": code, "sale_unit": "pcs", "prices": { "1": 100 } });
        setup.ok(&t.owner, "POST", "/products", product).await;
    }
    let mut rows = pens(&t, "V", &[1; 8]);
    for ago in 1..=8 {
        let day = t.day(ago);
        // A large order on two days, and something that has no stock record at all.
        if ago < 3 {
            rows += &format!("\nB{ago},sale,{day},,,,,,500,500,BULK,Bulk,500,1,500,300");
        }
        rows += &format!("\nG{ago},sale,{day},,,,,,500,500,GONE,Gone,2,250,500,300");
        rows += &format!("\nR{ago},return,{day},,,,,,500,500,GONE,Gone,1,250,500,300");
        rows += &format!("\nO{ago},sale,{day},,,,,,500,500,OLD,Old,5,100,500,300");
    }
    t.import("A", &rows).await.unwrap();
    t.db.run("UPDATE products SET active = false WHERE code = 'OLD'");
    let staff = t
        .staff("seller", &["can_see_totals", "can_see_all_vouchers"])
        .await;
    let report = running_out(&t, &staff, "").await;
    assert_eq!(report["shops"].as_array().unwrap().len(), 1);
    let products = report["shops"][0]["products"].as_array().unwrap().iter();
    let seen: Vec<_> = products
        .map(|one| {
            (
                one["code"].as_str().unwrap(),
                one["sold_qty"].as_i64().unwrap(),
                &one["days_left"],
            )
        })
        .collect();
    assert_eq!(seen, [("PEN", 8, &json!(0)), ("GONE", 8, &json!(0))]);

    // Who may not see what other shops have does not learn it here.
    assert!(report["shops"][0]["products"][0]["elsewhere"].is_array());
    t.db.run("UPDATE users SET can_see_other_shops_stock = false WHERE username = 'seller'");
    let report = running_out(&t, &staff, "").await;
    assert_eq!(report["shops"][0]["products"][0].get("elsewhere"), None);
    assert_ne!(t.ask(&staff, "/reports/running-out?shop_id=2").await.0, 200);
}

#[tokio::test]
async fn what_runs_out_follows_the_link_of_today_and_a_box_outlives_its_piece() {
    let t = Shops::open().await;
    let setup = Setup::new(&t.app, &t.db);
    let inside = setup.login("owner", Some(1)).await;
    for code in ["BOX", "INK"] {
        let product =
            json!({ "code": code, "name": code, "sale_unit": "pcs", "prices": { "1": 900_000 } });
        setup.ok(&t.owner, "POST", "/products", product).await;
    }
    let link = |piece: i64| json!({ "base_product_id": piece, "units": 10 });
    setup.ok(&t.owner, "PUT", "/products/2/link", link(1)).await;
    let opening = json!({ "shop_id": 1, "product_id": 1, "reason": "opening", "qty_change": 100,
                          "unit_cost_cents": 40_000 });
    setup
        .ok(&t.owner, "POST", "/stock-adjustments", opening)
        .await;
    for _ in 0..8 {
        let sale = json!({ "lines": [{ "product_id": 2, "qty": 1 }], "paid_cents": 900_000 });
        setup.ok(&inside, "POST", "/sales", sale).await;
        t.db.a_night_passes();
    }
    t.import("A", &pens(&t, "V", &[1; 8]).replace("PEN,Pen", "BOX,Box"))
        .await
        .unwrap();
    let seen = async || {
        let report = running_out(&t, &t.owner, "shop_id=1").await;
        let products = report["shops"][0]["products"].as_array().unwrap().clone();
        let short = |one: &Value| json!([one["code"], one["stock_qty"], one["sold_qty"]]);
        products.iter().map(short).collect::<Vec<_>>()
    };
    assert_eq!(seen().await, [json!(["PEN", 20, 80])]);
    // Nobody sells single pens any more, but the boxes still go.
    t.db.run("UPDATE products SET active = false WHERE code = 'PEN'");
    assert_eq!(seen().await, [json!(["PEN", 20, 80])]);
    t.db.run("UPDATE products SET active = false WHERE code = 'BOX'");
    assert!(seen().await.is_empty());
    t.db.run("UPDATE products SET active = true");
    // Boxes do not take pens any more, so the pens last.
    setup
        .ok(&t.owner, "PUT", "/products/2/link", Value::Null)
        .await;
    assert_eq!(seen().await, [json!(["BOX", 0, 8])]);
    setup.ok(&t.owner, "PUT", "/products/2/link", link(3)).await;
    assert_eq!(seen().await, [json!(["INK", 0, 80])]);
}

/// What came back in both programs is taken off once, also if the sales differ.
#[tokio::test]
async fn what_runs_out_takes_each_return_off_once() {
    let t = Shops::open().await;
    let setup = Setup::new(&t.app, &t.db);
    let inside = setup.login("owner", Some(1)).await;
    let sell = async |qty: i64| {
        let sale =
            json!({ "lines": [{ "product_id": 1, "qty": qty }], "paid_cents": qty * 100_000 });
        setup.ok(&inside, "POST", "/sales", sale).await["id"].clone()
    };
    let take_back = async |sale: &Value, qty: i64| {
        let line = format!("SELECT MIN(id) FROM sale_lines WHERE sale_id = {sale}");
        let line = t.db.query(&line, |row| row.get::<_, i64>(0))[0];
        let back = json!({ "sale_id": sale, "lines": [{ "sale_line_id": line, "qty": qty }] });
        setup.ok(&inside, "POST", "/returns", back).await;
    };
    let sold = async || {
        let report = running_out(&t, &t.owner, "shop_id=1").await;
        report["shops"][0]["products"][0]["sold_qty"].clone()
    };
    let large = sell(300).await;
    for _ in 0..40 {
        t.db.a_night_passes();
    }
    let sale = sell(10).await;
    take_back(&sale, 2).await;
    t.db.a_night_passes();
    // The other program knows only half of that sale, but the whole return.
    let day = t.day(1);
    let mut rows = pens(&t, "V", &[5, 1, 1, 1, 1, 1, 1]);
    rows += &format!("\nR,return,{day},,,,,,500,500,PEN,Pen,2,250,500,300");
    t.import("A", &rows).await.unwrap();
    assert_eq!(sold().await, 10 - 2 + 6);
    // Somebody notices today that it was five too many. What is sold and brought back today is
    // not in these days at all.
    take_back(&sale, 5).await;
    let new = sell(3).await;
    take_back(&new, 3).await;
    assert_eq!(sold().await, 10 - 7 + 6);
    // A large order of long ago was never counted, so it is not taken off when it comes back.
    take_back(&large, 300).await;
    assert_eq!(sold().await, 10 - 7 + 6);
}
