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
        ("expense,10,A,2026-01-06,,1,X,,,,", "not a kind"),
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
    assert!(remove("expense", "A", "2026-02-01").await.is_err());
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
        "transfer",
    ]
    .map(|kind| format!("{kind},1,A,{day},,900,Tea,,,,"));
    t.import(&rows.join("\n")).await.unwrap();
    assert_eq!(look().await, before);
    t.adds_up();
}
