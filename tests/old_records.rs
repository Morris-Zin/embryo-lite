//! Expenses, moved money and transfers of the program that a shop used before: that a file comes
//! in whole and once, who finds what, and that nothing else of the system counts them.

mod common;

use axum::Router;
use common::Database;
use common::lab::{Ask, Setup, send};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Shops {
    app: Router,
    state: App,
    db: Database,
    dir: TempDir,
    owner: String,
}

impl Shops {
    /// Shops A and B.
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
        Self {
            app,
            state,
            db,
            dir: tempfile::tempdir().unwrap(),
            owner,
        }
    }

    async fn import(&self, rows: &str) -> Result<usize, String> {
        let head = "kind,id,shop,date,time,amount,title,status,note,details,deleted";
        let file = self.dir.path().join("rows.csv");
        std::fs::write(&file, format!("{head}\n{rows}\n")).unwrap();
        ops::import(&self.state, "old-records", None, &file).await
    }

    fn everything(&self) -> Vec<String> {
        let sql = "SELECT TO_JSONB(t)::TEXT FROM old_records t ORDER BY id";
        self.db.query(sql, |row| row.get(0))
    }

    async fn ask(&self, who: &str, path: &str) -> (u16, Value) {
        let ask = Ask {
            name: "old records",
            who: 0,
            method: "GET",
            path: path.to_owned(),
            body: Value::Null,
        };
        let answer = send(&self.app, who, "", &ask).await;
        (answer.status, answer.body)
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.ask(&self.owner, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn titles(&self, who: &str, path: &str) -> Vec<String> {
        let (status, rows) = self.ask(who, path).await;
        assert_eq!(status, 200, "{path}: {rows}");
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| row["title"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Somebody who works in shop A with these rights.
    async fn staff(&self, name: &str, rights: &[&str]) -> String {
        let setup = Setup::new(&self.app, &self.db);
        let mut body = json!({ "username": name, "password": "long-password", "shop_ids": [1],
                               "can_enter_expenses": false });
        for right in rights {
            body[right] = json!(true);
        }
        setup.ok(&self.owner, "POST", "/staff", body).await;
        setup.login(name, None).await
    }

    fn day(&self, ago: i64) -> String {
        let sql = format!("SELECT ((now() AT TIME ZONE 'Asia/Yangon')::DATE - {ago})::TEXT");
        self.db.query(&sql, |row| row.get(0)).remove(0)
    }

    fn adds_up(&self) {
        assert_eq!(ops::check(&self.db.address), Ok(vec![]));
    }
}

const OLD: &str = r#"
ledger_expense,1,A,2026-01-05,09:30:15,1500,Tea,,With milk??,"{""number"":""EX-77"", ""kind_id"": ""9f4-1500""}",
ledger_expense,2,A,2026-02-06,,200,Ice,,,,false
ledger_expense,3,A,2026-02-07,,900,Wrong,,,,true
ledger_expense,4,B,2026-02-07,,50.50,Tea,,,,false
ledger_withdrawal,1,A,2026-02-08,,"12,000",,,,,
money_move,1,,2026-02-09,,-700,Safe to bank,,,,
transfer,1,A,2026-02-10,16:05,,Shop A to Shop B,,,,"#;

#[tokio::test]
async fn records_come_in_once_and_follow_a_newer_file() {
    let t = Shops::open().await;
    assert_eq!(t.import(OLD).await, Ok(7));
    let list = t.get("/old-records?q=ex-77").await;
    let id = list[0]["id"].as_i64().unwrap();
    let whole = json!({ "id": id, "kind": "ledger_expense", "shop_id": 1, "shop": "Shop A",
                        "date": "2026-01-05", "happened_at": 1_767_582_015,
                        "amount_cents": 150_000, "title": "Tea", "status": "",
                        "note": "With milk??", "deleted": false, "old_program": true,
                        "details": { "number": "EX-77", "kind_id": "9f4-1500" } });
    assert_eq!(list, json!([whole]));
    assert_eq!(t.get(&format!("/old-records/{id}")).await, whole);
    assert_eq!(t.titles(&t.owner, "/old-records?q=1500").await, ["Tea"]);
    // Nobody knows such an id, so it must not be what a number is found by.
    assert_eq!(t.get("/old-records?q=9f4").await, json!([]));

    let before = t.everything();
    assert_eq!(t.import(OLD).await, Ok(7));
    assert_eq!(t.everything(), before);
    let corrected = "ledger_expense,1,B,2026-01-07,,350,Tea and milk,,,,";
    assert_eq!(t.import(corrected).await, Ok(1));
    let now = t.get("/old-records?q=tea%20and").await;
    assert_eq!(
        (&now[0]["id"], &now[0]["shop_id"], &now[0]["amount_cents"]),
        (&json!(id), &json!(2), &json!(35_000))
    );
    assert_eq!(t.everything().len(), before.len());
    t.adds_up();
}

#[tokio::test]
async fn a_wrong_file_changes_nothing() {
    let t = Shops::open().await;
    t.import(OLD).await.unwrap();
    let before = t.everything();
    let tomorrow = t.day(-1);
    for (row, why) in [
        ("transfer,9,A,2026-01-06,,1,Again,,,,", "twice"),
        ("gift,10,A,2026-01-06,,1,X,,,,", "not a kind"),
        ("transfer,10,C,2026-01-06,,1,X,,,,", "no shop"),
        ("transfer,10,A,6.1.2026,,1,X,,,,", "not like"),
        ("transfer,10,A,2026-01-06,9.30,1,X,,,,", "not like"),
        ("transfer,10,A,2026-01-06,,1.234,X,,,,", "not an amount"),
        ("transfer,10,A,2026-01-06,,1,X,,,[1],", "not a JSON object"),
        ("transfer,,A,2026-01-06,,1,X,,,,", "is not an id"),
        (&format!("transfer,10,A,{tomorrow},,1,X,,,,"), "not come"),
    ] {
        let rows = format!("transfer,9,A,2026-01-06,,1,Good,,,,\n{row}");
        let error = t.import(&rows).await.unwrap_err();
        assert!(error.contains(why), "{why}: {error}");
        assert_eq!(t.everything(), before, "{row}");
    }
}

#[tokio::test]
async fn each_kind_is_seen_only_with_its_rights() {
    let t = Shops::open().await;
    let days = [0, 3, 4].map(|ago| t.day(ago));
    let rows = [
        format!("ledger_expense,1,A,{},,1,Today,,,,", days[0]),
        format!("ledger_expense,2,A,{},,2,Last,,,,", days[1]),
        format!("ledger_expense,3,A,{},,3,Too old,,,,", days[2]),
        format!("ledger_expense,4,B,{},,4,Other shop,,,,", days[0]),
        format!("ledger_expense,5,A,{},,5,Deleted,,,,true", days[0]),
        format!("ledger_withdrawal,1,A,{},,6,Taken,,,,", days[0]),
        format!("money_move,1,A,{},,7,Moved,,,,", days[0]),
        format!("transfer,1,A,{},,,Sent,,,,", days[0]),
        format!("transfer,2,,{},,,Of no shop,,,,", days[0]),
    ];
    t.import(&rows.join("\n")).await.unwrap();
    let sees = ["can_see_all_vouchers"];
    let plain = t.staff("plain", &sees).await;
    let every = [
        "can_see_all_vouchers",
        "can_enter_expenses",
        "can_move_cash",
        "can_see_profit",
        "can_see_costs",
    ];
    let trusted = t.staff("trusted", &every).await;
    let nobody = t.staff("nobody", &every[1..]).await;
    let path = "/old-records";
    assert_eq!(t.titles(&plain, path).await, ["Sent"]);
    let most = ["Sent", "Today", "Last"];
    assert_eq!(t.titles(&trusted, path).await, most);
    assert_eq!(t.titles(&t.owner, path).await.len(), 9);
    assert_eq!(t.ask(&nobody, path).await.0, 403);
    assert_eq!(t.ask(&trusted, "/old-records?shop_id=2").await.0, 403);
    assert_eq!(t.ask(&trusted, "/old-records?kind=gift").await.0, 422);
    let hidden = t.titles(&trusted, "/old-records?kind=money_move").await;
    assert!(hidden.is_empty());
    // One by one it is the same as in the list.
    for row in t.get(path).await.as_array().unwrap() {
        let title = row["title"].as_str().unwrap();
        let one = format!("/old-records/{}", row["id"]);
        for (who, seen) in [(&plain, &most[..1]), (&trusted, &most[..])] {
            let status = if seen.contains(&title) { 200 } else { 404 };
            assert_eq!(t.ask(who, &one).await.0, status, "{title}");
        }
        assert_eq!(t.ask(&nobody, &one).await.0, 403);
    }
    // Neither do the sums tell more than the list.
    assert_eq!(t.ask(&plain, "/old-records/totals").await.0, 403);
    let (_, sums) = t.ask(&trusted, "/old-records/totals").await;
    let sums = sums.as_array().unwrap().iter();
    let sums: Vec<_> = sums
        .map(|row| (row["kind"].clone(), row["amount_cents"].clone()))
        .collect();
    assert_eq!(
        sums,
        [
            (json!("ledger_expense"), json!(300)),
            (json!("transfer"), json!(0))
        ]
    );
}

#[tokio::test]
async fn what_a_purchase_cost_beside_its_goods_needs_the_right_to_see_costs() {
    let t = Shops::open().await;
    let day = t.day(1);
    let rows = ["ledger_purchase_cost", "ledger_payment", "ledger_debt"]
        .map(|kind| format!("{kind},1,A,{day},,900,{kind},,,,"));
    t.import(&rows.join("\n")).await.unwrap();
    let plain = t.staff("plain", &["can_see_all_vouchers"]).await;
    let costs = ["can_see_all_vouchers", "can_see_costs"];
    let buyer = t.staff("buyer", &costs).await;
    let mut seen = t.titles(&plain, "/old-records").await;
    seen.sort();
    assert_eq!(seen, ["ledger_debt", "ledger_payment"]);
    assert_eq!(t.titles(&buyer, "/old-records").await.len(), 3);
}

#[tokio::test]
async fn a_long_list_is_read_in_parts() {
    let t = Shops::open().await;
    let rows: Vec<String> = (0..250)
        .map(|n| format!("transfer,{n},A,2026-01-{:02},,,N{n},,,,", n % 28 + 1))
        .collect();
    t.import(&rows.join("\n")).await.unwrap();
    let (mut seen, mut path) = (Vec::new(), "/old-records".to_owned());
    loop {
        let rows = t.get(&path).await;
        let rows = rows.as_array().unwrap();
        let Some(last) = rows.last() else { break };
        path = format!("/old-records?before_id={}", last["id"]);
        seen.extend(rows.iter().map(|row| {
            let day = row["date"].as_str().unwrap().to_owned();
            (day, row["id"].as_i64().unwrap())
        }));
    }
    assert_eq!(seen.len(), 250);
    assert!(seen.windows(2).all(|two| two[0] > two[1]));
}

#[tokio::test]
async fn records_add_up_and_can_be_taken_out() {
    let t = Shops::open().await;
    t.import(OLD).await.unwrap();
    let sum = |row: &Value| (row["records"].clone(), row["amount_cents"].clone());
    let months = t
        .get("/old-records/totals?by=month&kind=ledger_expense")
        .await;
    let months = months.as_array().unwrap();
    assert_eq!(months.len(), 3);
    assert_eq!(months[0]["month"], "2026-02");
    assert_eq!(
        (&months[0]["shop"], sum(&months[0])),
        (&json!("Shop A"), (json!(1), json!(20_000)))
    );
    assert_eq!(sum(&months[1]), (json!(1), json!(5_050)));
    assert_eq!(
        (&months[2]["month"], sum(&months[2])),
        (&json!("2026-01"), (json!(1), json!(150_000)))
    );
    let titles = t
        .get("/old-records/totals?by=title&kind=ledger_expense")
        .await;
    assert_eq!(
        titles,
        json!([
            { "kind": "ledger_expense", "title": "Tea", "records": 2, "amount_cents": 155_050,
              "first_date": "2026-01-05", "last_date": "2026-02-07" },
            { "kind": "ledger_expense", "title": "Ice", "records": 1, "amount_cents": 20_000,
              "first_date": "2026-02-06", "last_date": "2026-02-06" }
        ])
    );

    let last = t.get("/old-records?kind=ledger_expense").await[1]["id"].clone();
    let remove = async |kind: &str, shop: &str, from: &str| {
        ops::remove_old_records(&t.state, kind, shop, from, "2026-02-28").await
    };
    assert!(remove("gift", "A", "2026-02-01").await.is_err());
    assert!(remove("ledger_expense", "X", "2026-02-01").await.is_err());
    assert_eq!(remove("ledger_expense", "A", "2026-02-01").await, Ok(2));
    let left = t.titles(&t.owner, "/old-records?kind=ledger_expense").await;
    assert_eq!(left, ["Tea", "Tea"]);
    assert_eq!(t.everything().len(), 5);
    // Nobody knows any more where that page ended.
    let (status, body) = t
        .ask(&t.owner, &format!("/old-records?before_id={last}"))
        .await;
    assert_eq!((status, &body["error"]), (409, &json!("changed_since")));
}

#[tokio::test]
async fn nothing_else_counts_records() {
    let t = Shops::open().await;
    let day = t.day(0);
    let paths = [
        "/reports/today?shop_id=1".to_owned(),
        format!("/reports/profit?from=2020-01-01&to={day}"),
        "/cash-days?shop_id=1".to_owned(),
        "/expenses?shop_id=1".to_owned(),
        "/transfers?shop_id=1".to_owned(),
    ];
    let look = async || {
        let mut seen = Vec::new();
        for path in &paths {
            seen.push(t.ask(&t.owner, path).await);
        }
        seen
    };
    let before = look().await;
    assert!(
        before.iter().all(|(status, _)| *status == 200),
        "{before:?}"
    );
    let rows = [
        "ledger_expense",
        "ledger_withdrawal",
        "money_move",
        "ledger_payment",
        "ledger_debt",
        "ledger_purchase_cost",
        "transfer",
    ]
    .map(|kind| format!("{kind},1,A,{day},,900,Tea,,,,"));
    t.import(&rows.join("\n")).await.unwrap();
    assert_eq!(look().await, before);
    t.adds_up();
}

/// The figures are worked out by hand: goods without transport, returns taken off, and goods
/// without a cost in the sales but in no profit.
#[tokio::test]
async fn the_profit_report_counts_the_old_program_only_when_asked() {
    let t = Shops::open().await;
    let day = t.day(3);
    let head = "number,kind,date,time,customer,phone,discount,other,total,paid,\
                code,name,qty,price,amount,cost";
    let sold = [
        format!("V1,sale,{day},,,,100,50,950,950,PEN,Pen,1,1000,1000,500"),
        format!("V2,sale,{day},,,,,,300,0,CUP,Cup,1,300,300,"),
        format!("R1,return,{day},,,,,,200,200,PEN,Pen,1,200,200,100"),
    ];
    let file = t.dir.path().join("sold.csv");
    std::fs::write(&file, format!("{head}\n{}\n", sold.join("\n"))).unwrap();
    ops::import(&t.state, "old-sales", Some("A"), &file)
        .await
        .unwrap();
    let spent = [
        format!("ledger_expense,1,A,{day},,50,Tea,,,,"),
        format!("ledger_expense,2,A,{day},,70,Taken back,,,,true"),
        format!("ledger_expense,3,A,{},,90,Another day,,,,", t.day(9)),
        format!("ledger_withdrawal,1,A,{day},,900,Drawn,,,,"),
        format!("ledger_purchase_cost,1,A,{day},,800,In the cost already,,,,"),
        format!("ledger_payment,1,A,{day},,600,Paid a debt,,,,"),
        format!("ledger_debt,1,A,{day},,600,Owed,,,,"),
    ];
    t.import(&spent.join("\n")).await.unwrap();
    let setup = Setup::new(&t.app, &t.db);
    let inside = setup.login("owner", Some(1)).await;
    let tea = json!({ "category": "Tea", "note": "", "amount_cents": 2_000, "method_id": 1 });
    setup.ok(&inside, "POST", "/expenses", tea).await;

    let path = format!("/reports/profit?from={day}&to={}", t.day(0));
    let plain = t.get(&path).await;
    assert_eq!(plain["shops"][0]["net_sales_cents"], 0);
    assert_eq!(plain["shops"][0]["expenses_cents"], 2_000);
    assert_eq!(plain["shops"][0].get("without_cost_cents"), None);

    let both = t.get(&format!("{path}&with_old=true")).await;
    let shop = &both["shops"][0];
    let fields = [
        "net_sales_cents",
        "cost_of_goods_cents",
        "without_cost_cents",
        "gross_profit_cents",
        "expenses_cents",
        "net_profit_cents",
        "net_received_cents",
        "paid_to_suppliers_cents",
    ];
    assert_eq!(
        json!(fields.map(|name| &shop[name])),
        json!([100_000, 40_000, 30_000, 30_000, 7_000, 23_000, null, null])
    );
    // The other shop has nothing from before, so all of it is known.
    let mut other = both["shops"][1].clone();
    assert_eq!(other["without_cost_cents"].take(), 0);
    other.as_object_mut().unwrap().remove("without_cost_cents");
    assert_eq!(other, plain["shops"][1]);

    let one = t.get(&format!("{path}&with_old=true&shop_id=2")).await;
    assert_eq!(one["shops"].as_array().unwrap().len(), 1);
    assert_eq!(one["shops"][0]["net_sales_cents"], 0);

    // Whoever may not see old vouchers doesn't learn of them here.
    let clerk = t.staff("clerk", &["can_see_profit"]).await;
    let (_, seen) = t.ask(&clerk, &format!("{path}&with_old=true")).await;
    assert_eq!(seen["shops"][0], plain["shops"][0]);
    let all = ["can_see_profit", "can_see_all_vouchers"];
    let deputy = t.staff("deputy", &all).await;
    let (_, seen) = t.ask(&deputy, &format!("{path}&with_old=true")).await;
    assert_eq!(seen["shops"], json!([shop]));
}

/// The amount of an old expense can be missing in the file.
#[tokio::test]
async fn an_old_expense_without_an_amount_does_not_stop_the_profit_report() {
    let t = Shops::open().await;
    let day = t.day(3);
    t.import(&format!("ledger_expense,1,A,{day},,,Tea,,,,"))
        .await
        .unwrap();
    let path = format!("/reports/profit?from={day}&to={day}&with_old=true");
    assert_eq!(t.get(&path).await["shops"][0]["expenses_cents"], 0);
}

#[tokio::test]
async fn old_expenses_are_in_the_list_of_expenses_only_when_asked() {
    let t = Shops::open().await;
    let day = t.day(3);
    let details = r#""{""number"":""X1"",""account"":""Small box"",""person"":""May""}""#;
    let rows = [
        format!("ledger_expense,1,A,{day},,50,Tea,,For guests,{details},"),
        format!("ledger_expense,2,A,{day},,,,,,,"),
        format!("ledger_expense,3,A,{day},,70,Taken back,,,,true"),
        format!("ledger_expense,4,B,{},,60,Rent,,,,", t.day(2)),
        format!("ledger_withdrawal,1,A,{day},,900,Drawn,,,,"),
        format!("expense,1,A,{day},,-80,Another book,,,,"),
    ];
    t.import(&rows.join("\n")).await.unwrap();
    let setup = Setup::new(&t.app, &t.db);
    let inside = setup.login("owner", Some(1)).await;
    let ice = json!({ "category": "Ice", "note": "", "amount_cents": 2_000, "method_id": 1 });
    setup.ok(&inside, "POST", "/expenses", ice).await;

    let path = format!("/expenses?from={day}");
    let what = |list: &Value| -> Value {
        let rows = list.as_array().unwrap().iter();
        rows.map(|row| row["category"].clone()).collect()
    };
    assert_eq!(what(&t.get(&path).await), json!(["Ice"]));
    let all = t.get(&format!("{path}&with_old=true")).await;
    assert_eq!(what(&all), json!(["Ice", "Rent", null, "Tea"]));
    let names = |row: &Value| -> Vec<String> {
        let mut names: Vec<String> = row.as_object().unwrap().keys().cloned().collect();
        names.retain(|name| name != "old_program");
        names
    };
    assert_eq!(names(&all[0]), names(&all[3]));
    let tea = &all[3];
    let fields = [
        "number",
        "method",
        "entered_by",
        "note",
        "amount_cents",
        "shop",
    ];
    assert_eq!(
        json!(fields.map(|name| &tea[name])),
        json!(["X1", "Small box", "May", "For guests", 5_000, "Shop A"])
    );
    assert_eq!(all[2]["amount_cents"], Value::Null);

    // One at a time, the same.
    let (mut next, mut read) = (String::new(), Vec::new());
    loop {
        let page = t.get(&format!("{path}&with_old=true&limit=1{next}")).await;
        let Some(last) = page.as_array().unwrap().last().cloned() else {
            break;
        };
        let old = last["old_program"] == true;
        next = format!("&before_id={}&before_old={old}", last["id"]);
        read.push(last);
    }
    assert_eq!(json!(read), all);
    for (words, found) in [("guests", "Tea"), ("x1", "Tea"), ("ic", "Ice")] {
        let list = t.get(&format!("{path}&with_old=true&q={words}")).await;
        assert_eq!(what(&list), json!([found]), "{words}");
    }

    // Nobody learns of them who doesn't see them in the list of old records.
    for rights in [&["can_see_all_vouchers"][..], &["can_enter_expenses"]] {
        let who = t.staff(rights[0], rights).await;
        let (_, plain) = t.ask(&who, &path).await;
        let (_, seen) = t.ask(&who, &format!("{path}&with_old=true")).await;
        assert_eq!(seen, plain, "{rights:?}");
    }
    let both = ["can_see_all_vouchers", "can_enter_expenses"];
    let deputy = t.staff("deputy", &both).await;
    let (_, seen) = t.ask(&deputy, &format!("{path}&with_old=true")).await;
    assert_eq!(what(&seen), json!(["Ice", null, "Tea"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn old_transfers_are_in_the_list_of_transfers_of_both_shops_only_when_asked() {
    let t = Shops::open().await;
    let [early, day, today] = [3, 2, 0].map(|ago| t.day(ago));
    let to = |shop: &str, number: &str| {
        format!(r#""{{""to_shop"":""{shop}"",""number"":""{number}""}}""#)
    };
    let rows = [
        format!(
            "transfer,1,A,{early},,,A to B,,Two boxes,{},",
            to("b", "X1")
        ),
        format!("transfer,2,B,{day},,,B to A,,,{},", to("A", "X2")),
        format!("transfer,3,A,{day},,,A to C,,,{},", to("C", "X3")),
        format!("transfer,4,A,{day},,,Taken back,,,{},true", to("B", "X4")),
        format!("transfer,5,,{day},,,Of no shop,,,,"),
        format!("transfer,6,A,{},,,Long ago,,,{},", t.day(40), to("B", "X6")),
        format!("ledger_expense,1,A,{day},,50,Tea,,,,"),
    ];
    t.import(&rows.join("\n")).await.unwrap();
    // Of this system: one on a day that also has old ones, one of today.
    for (number, day) in [("N1", &day), ("N2", &today)] {
        t.db.query(
            &format!(
                "INSERT INTO transfers (number, shop_id, to_shop_id, user_id, business_date,
                                        last_date)
                 VALUES ('{number}', 1, 2, 1, '{day}', '{day}') RETURNING id"
            ),
            |row| row.get::<_, i64>(0),
        );
    }

    let path = format!("/transfers?from={early}");
    let what = |list: &Value| -> Vec<String> {
        let rows = list.as_array().unwrap().iter();
        rows.map(|row| row["number"].as_str().unwrap_or("?").to_owned())
            .collect()
    };
    assert_eq!(what(&t.get(&path).await), ["N2", "N1"]);
    let all = t.get(&format!("{path}&with_old=true")).await;
    assert_eq!(what(&all), ["N2", "N1", "?", "X3", "X2", "X1"]);
    let names = |row: &Value| -> Vec<String> {
        let mut names: Vec<String> = row.as_object().unwrap().keys().cloned().collect();
        names.retain(|name| name != "old_program");
        names
    };
    assert_eq!(names(&all[0]), names(&all[5]));
    let ends = |row: &Value| {
        json!([
            row["from_shop_id"],
            row["from_shop"],
            row["to_shop_id"],
            row["to_shop"],
            row["status"]
        ])
    };
    assert_eq!(ends(&all[5]), json!([1, "Shop A", 2, "Shop B", null]));
    assert_eq!(ends(&all[3]), json!([1, "Shop A", null, "C", null]));

    // One at a time, the same, for all shops and for one.
    for shop in ["", "&shop_id=2"] {
        let path = format!("{path}&with_old=true{shop}");
        let (mut next, mut read) = (String::new(), Vec::new());
        loop {
            let page = t.get(&format!("{path}&limit=1{next}")).await;
            let Some(last) = page.as_array().unwrap().last().cloned() else {
                break;
            };
            let old = last["old_program"] == true;
            next = format!("&before_id={}&before_old={old}", last["id"]);
            read.push(last);
        }
        assert_eq!(json!(read), t.get(&path).await, "{shop}");
    }
    for (asked, found) in [
        ("shop_id=2", &["N2", "N1", "X2", "X1"][..]),
        ("other_shop_id=2", &["N2", "N1", "X2", "X1"]),
        ("shop_id=1&other_shop_id=2", &["N2", "N1", "X2", "X1"]),
        ("shop_id=2&other_shop_id=2", &[]),
        (&format!("to={early}"), &["X1"]),
    ] {
        let list = t.get(&format!("{path}&with_old=true&{asked}")).await;
        assert_eq!(what(&list), found, "{asked}");
    }
    // None of them waits for anybody.
    let open = t.get("/transfers?open=true&with_old=true").await;
    assert_eq!(open, json!([]));

    // The shop that got the goods sees them too, within its days, and what was noted with them.
    let setup = Setup::new(&t.app, &t.db);
    let mut tokens = Vec::new();
    for (name, everyones) in [("all", true), ("own", false)] {
        let body = json!({ "username": name, "password": "long-password", "shop_ids": [2],
                           "can_transfer": true, "can_see_all_vouchers": everyones });
        setup.ok(&t.owner, "POST", "/staff", body).await;
        tokens.push(setup.login(name, None).await);
    }
    let long = "/transfers?from=2026-01-01&with_old=true";
    let (_, seen) = t.ask(&tokens[0], long).await;
    assert_eq!(what(&seen), ["N2", "N1", "X2", "X1"]);
    let (_, plain) = t.ask(&tokens[1], long).await;
    assert_eq!(what(&plain), ["N2", "N1"]);
    let record = |row: &Value| format!("/old-records/{}", row["id"]);
    let (status, two_boxes) = t.ask(&tokens[0], &record(&all[5])).await;
    assert_eq!((status, &two_boxes["note"]), (200, &json!("Two boxes")));
    assert_eq!(t.ask(&tokens[0], &record(&all[3])).await.0, 404);
    assert_eq!(t.ask(&tokens[1], &record(&all[5])).await.0, 403);
    let whole = t.get("/transfers?from=2020-01-01&with_old=true").await;
    assert_eq!(what(&whole).last().unwrap(), "X6");
    let too_old = record(whole.as_array().unwrap().last().unwrap());
    assert_eq!(t.ask(&tokens[0], &too_old).await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn old_moved_money_is_in_the_list_of_cash_moves_only_for_an_owner_who_asks() {
    let t = Shops::open().await;
    let [early, day] = [3, 2].map(|ago| t.day(ago));
    let rows = [
        format!(
            r#"ledger_withdrawal,1,A,{early},,900,,,Rice,"{{""number"":""D1"",""account"":""Small box"",""person"":""May""}}","#
        ),
        format!(r#"money_move,2,B,{day},,500,Bank to till,,,"{{""number"":""M1""}}","#),
        format!(r#"money_move,3,A,{day},,700,Till to bank,,,"{{""number"":""M2""}}","#),
        format!("money_move,4,A,{day},,1,Taken back,,,,true"),
        format!("ledger_expense,1,A,{day},,50,Tea,,,,"),
        format!("cash,1,A,{day},,60,Another book,,,,"),
    ];
    t.import(&rows.join("\n")).await.unwrap();
    for (number, day) in [("N1", &early), ("N2", &day)] {
        t.db.query(
            &format!(
                "INSERT INTO cash_moves (number, shop_id, from_shop_id, user_id, business_date,
                                         amount_cents)
                 VALUES ('{number}', 1, 1, 1, '{day}', 100) RETURNING id"
            ),
            |row| row.get::<_, i64>(0),
        );
    }
    let what = |list: &Value| -> Vec<String> {
        let rows = list.as_array().unwrap().iter();
        rows.map(|row| row["number"].as_str().unwrap().to_owned())
            .collect()
    };
    let path = format!("/cash-moves?from={early}");
    assert_eq!(what(&t.get(&path).await), ["N2", "N1"]);
    let all = t.get(&format!("{path}&with_old=true")).await;
    assert_eq!(what(&all), ["N2", "M2", "M1", "N1", "D1"]);
    let mut names = Vec::new();
    for row in [&all[0], &all[4]] {
        let mut of: Vec<&String> = row.as_object().unwrap().keys().collect();
        of.retain(|name| !["old_program", "kind", "title", "account"].contains(&name.as_str()));
        names.push(of);
    }
    assert_eq!(names[0], names[1]);
    let taken = ["kind", "account", "entered_by", "note", "amount_cents"].map(|name| &all[4][name]);
    assert_eq!(
        json!(taken),
        json!(["ledger_withdrawal", "Small box", "May", "Rice", 90_000])
    );
    assert_eq!(all[1]["title"], "Till to bank");

    for (shop, found) in [
        ("", &["N2", "M2", "M1", "N1", "D1"][..]),
        ("&shop_id=1", &["N2", "M2", "N1", "D1"]),
        ("&shop_id=2", &["M1"]),
    ] {
        let path = format!("{path}&with_old=true{shop}");
        let (mut next, mut read) = (String::new(), Vec::new());
        loop {
            let page = t.get(&format!("{path}&limit=1{next}")).await;
            let Some(last) = page.as_array().unwrap().last().cloned() else {
                break;
            };
            let old = last["old_program"] == true;
            next = format!("&before_id={}&before_old={old}", last["id"]);
            read.push(last);
        }
        assert_eq!(what(&json!(read)), found, "{shop}");
        assert_eq!(json!(read), t.get(&path).await, "{shop}");
    }

    let rights = [
        "can_move_cash",
        "can_see_all_vouchers",
        "can_see_profit",
        "can_enter_expenses",
    ];
    let deputy = t.staff("deputy", &rights).await;
    let (_, plain) = t.ask(&deputy, &path).await;
    let (_, seen) = t.ask(&deputy, &format!("{path}&with_old=true")).await;
    assert_eq!(what(&seen), ["N2", "N1"]);
    assert_eq!(seen, plain);
}
