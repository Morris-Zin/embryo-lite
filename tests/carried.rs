//! What comes from the program that the shops used before: that a file comes in whole and once,
//! who finds the old records, and that nothing else of the system counts them.

mod common;

use std::path::PathBuf;

use axum::Router;
use common::Database;
use common::lab::{Ask, Setup, send};
use embryo_lite::{App, admin, ops, router};
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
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
    /// Shops A and B, and the customers Aye and two called Mya.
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
        for (name, phone) in [
            ("Aye", "0911111111"),
            ("Mya", "0922222222"),
            ("Mya", "0933333333"),
        ] {
            let body = json!({ "name": name, "phone": phone });
            setup.ok(&owner, "POST", "/parties/customers", body).await;
        }
        Self {
            app,
            state,
            db,
            dir: tempfile::tempdir().unwrap(),
            owner,
        }
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let file = self.dir.path().join(name);
        std::fs::write(&file, bytes).unwrap();
        file
    }

    async fn import(&self, kind: &str, rows: &str) -> Result<usize, String> {
        let head = match kind {
            "people" => "id,name,shop,joined,monthly_pay,active,here",
            "attendance" => "id,person,date,shop,came,left",
            "arrivals" => "id,shop,at,supplier,note",
            "owed-goods" => "id,shop,at,customer,phone,note,receipt_back,here",
            "old-records" => "kind,id,shop,date,at,amount,title,status,note,details,deleted",
            "photos" => "for,id,file",
            _ => unreachable!(),
        };
        let file = self.file("rows.csv", format!("{head}\n{rows}\n").as_bytes());
        ops::import(&self.state, kind, None, &file).await
    }

    /// The import has to be refused with this, and to change nothing.
    async fn refused(&self, kind: &str, rows: &str, why: &str) {
        let before = self.everything();
        let error = self.import(kind, rows).await.unwrap_err();
        assert!(error.contains(why), "{error}");
        assert_eq!(self.everything(), before, "{kind}: {rows}");
    }

    fn everything(&self) -> Vec<String> {
        let tables = [
            "people",
            "attendance",
            "attendance_events",
            "arrivals",
            "owed_goods",
            "old_records",
            "carried",
        ];
        let rows = tables.iter().flat_map(|table| {
            let sql = format!("SELECT TO_JSONB(t)::TEXT FROM {table} t ORDER BY 1");
            self.db.query(&sql, |row| row.get(0))
        });
        rows.collect()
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

    async fn get(&self, who: &str, path: &str) -> Value {
        let (status, body) = self.ask(who, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn titles(&self, who: &str, path: &str) -> Vec<String> {
        let rows = self.get(who, path).await;
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| row["title"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Somebody who works in shop A with these rights.
    async fn staff(&self, name: &str, rights: &[&str]) -> String {
        let setup = Setup::new(&self.app, &self.db);
        let mut body = json!({ "username": name, "password": "long-password", "shop_ids": [1],
            "can_enter_expenses": false, "can_receive_goods": false });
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
payment,1,A,2026-01-05,2026-01-05 09:30:15,1500,Electronic,matched,??,"{""bank"":""Bank A""}",false
expense,1,A,2026-01-06,,300,Tea,,,,false
expense,2,A,2026-02-06,,200,Ice,,,,false
expense,3,A,2026-02-07,,900,Wrong,,,,true
expense,4,B,2026-02-07,,50.50,Rope,,,,false
cash,1,A,2026-02-08,,-400,Taxi,out,,,false
day,1,A,2026-02-08,,"12,000",Day,,,,false
bank,1,,2026-02-09,,700,Line,,,,false"#;

#[tokio::test]
async fn old_records_come_in_once_and_follow_a_newer_file() {
    let t = Shops::open().await;
    assert_eq!(t.import("old-records", OLD).await, Ok(8));
    let whole = t.get(&t.owner, "/old-records?q=bank%20a").await;
    assert_eq!(whole.as_array().unwrap().len(), 1);
    let id = whole[0]["id"].as_i64().unwrap();
    let whole = t.get(&t.owner, &format!("/old-records/{id}")).await;
    assert_eq!(
        whole,
        json!({ "id": id, "kind": "payment", "shop_id": 1, "shop": "Shop A", "date": "2026-01-05",
                "happened_at": 1_767_582_015, "amount_cents": 150_000, "title": "Electronic",
                "status": "matched", "note": "??", "deleted": false, "old_program": true,
                "details": { "bank": "Bank A" } })
    );

    let before = t.everything();
    assert_eq!(t.import("old-records", OLD).await, Ok(8));
    assert_eq!(t.everything(), before);
    let corrected = "expense,1,B,2026-01-07,,350,Tea and milk,,,,false";
    assert_eq!(t.import("old-records", corrected).await, Ok(1));
    let now = t.get(&t.owner, "/old-records?q=milk").await;
    assert_eq!(
        (&now[0]["shop_id"], &now[0]["amount_cents"]),
        (&json!(2), &json!(35_000))
    );
    assert_eq!(t.everything().len(), before.len());
    t.adds_up();
}

#[tokio::test]
async fn a_wrong_file_changes_nothing() {
    let t = Shops::open().await;
    t.import("old-records", OLD).await.unwrap();
    t.import("people", "p1,May,A,2025-01-01,,true,")
        .await
        .unwrap();
    let good = "expense,9,A,2026-01-06,,1,Good,,,,false\n";
    let tomorrow = t.day(-1);
    for (row, why) in [
        ("expense,9,A,2026-01-06,,1,Again,,,,false", "twice"),
        ("gift,10,A,2026-01-06,,1,X,,,,false", "not a kind"),
        ("cash,10,C,2026-01-06,,1,X,,,,false", "no shop"),
        ("cash,10,A,2026-1-6,,1,X,,,,false", "not like"),
        ("cash,10,A,2026-01-06,09:30,1,X,,,,false", "not like"),
        ("cash,10,A,2026-01-06,,1.234,X,,,,false", "not an amount"),
        ("cash,10,A,2026-01-06,,1,X,,,[1],false", "not a JSON object"),
        ("cash,,A,2026-01-06,,1,X,,,,false", "not an id"),
        (
            &format!("cash,10,A,{tomorrow},,1,X,,,,false"),
            "not come yet",
        ),
    ] {
        t.refused("old-records", &format!("{good}{row}"), why).await;
    }
    for (kind, rows, why) in [
        (
            "people",
            "p2,June,A,2025-01-01,,true,\np3,,A,2025-01-01,,true,",
            "name_required",
        ),
        (
            "people",
            "p2,June,A,2025-01-01,,true,1",
            "somebody else already",
        ),
        ("people", "p2,June,A,2025-01-01,,true,9", "no person 9"),
        (
            "attendance",
            "a1,p1,2026-01-05,A,2026-01-05 08:00,\na2,p9,2026-01-05,A,,",
            "p9 did not come in",
        ),
        (
            "attendance",
            "a1,p1,2026-01-05,A,2026-01-06 08:00,",
            "another day",
        ),
        (
            "attendance",
            "a1,p1,2026-01-05,A,2026-01-05 08:00,2026-01-05 07:59",
            "before they came",
        ),
        (
            "attendance",
            "a1,p1,2026-01-05,A,,2026-01-05 07:59",
            "before they came",
        ),
        (
            "attendance",
            "a1,p1,2026-01-05,A,2026-01-05 08:00,2026-01-14 09:00",
            "later than in the night",
        ),
        (
            "attendance",
            "a1,p1,2026-01-05,A,2026-01-05 08:00,2026-01-06 06:00",
            "later than in the night",
        ),
        (
            "attendance",
            "a1,p1,2026-01-05,A,,\na2,p1,2026-01-05,B,,",
            "already",
        ),
        (
            "arrivals",
            "g1,A,2026-01-05 08:00,Someone,\ng2,A,2026-01-05 08:00,,",
            "supplier_required",
        ),
        (
            "owed-goods",
            "o1,A,2026-01-05 08:00,Mya,,Cups,false,",
            "several customers",
        ),
        (
            "owed-goods",
            "o1,A,2026-01-05 08:00,Aye,0944444444,Cups,false,",
            "no customers",
        ),
        (
            "owed-goods",
            "o1,A,2026-01-05 08:00,Aye,,,false,",
            "no note",
        ),
        (
            "owed-goods",
            "o1,A,2026-01-05 08:00,Aye,,Cups,false,77",
            "unknown_reference",
        ),
    ] {
        t.refused(kind, rows, why).await;
    }
}

#[tokio::test]
async fn an_id_is_in_a_file_once() {
    let t = Shops::open().await;
    let person = "p1,May,A,2026-01-05,,true,";
    t.import("people", person).await.unwrap();
    for (kind, one, other) in [
        (
            "people",
            "p2,June,A,2026-01-05,,true,",
            "July,A,2026-01-05,,true,",
        ),
        ("attendance", "p2,p1,2026-01-05,A,,", "p1,2026-01-06,A,,"),
        (
            "arrivals",
            "p2,A,2026-01-05 08:00,Someone,",
            "A,2026-01-06 08:00,Another,",
        ),
        (
            "owed-goods",
            "p2,A,2026-01-05 08:00,Aye,,Cups,false,",
            "A,2026-01-05 08:00,Aye,,Pens,false,",
        ),
    ] {
        let twice = format!("{one}\np2,{other}");
        t.refused(kind, &twice, "p2 is in the file twice").await;
        // Also if the first one came with an earlier file.
        assert_eq!(t.import(kind, one).await, Ok(1));
        t.refused(kind, &twice, "p2 is in the file twice").await;
    }
}

#[tokio::test]
async fn attendance_that_came_in_can_be_corrected_here() {
    let t = Shops::open().await;
    t.import("people", "p1,May,A,2026-01-10,,true,")
        .await
        .unwrap();
    let joined = || {
        t.db.query("SELECT joined::TEXT FROM people", |row| {
            row.get::<_, String>(0)
        })
    };
    let days = "a1,p1,2026-01-07,A,2026-01-07 08:00,2026-01-08 05:59
a2,p1,2026-01-05,A,2026-01-05 08:00,2026-01-05 18:00
a3,p1,2026-01-11,A,,";
    t.import("attendance", days).await.unwrap();
    assert_eq!(joined(), ["2026-01-05"]);
    let setup = Setup::new(&t.app, &t.db);
    let records = "SELECT business_date::TEXT, came_at, left_at FROM attendance
                   WHERE came_at IS NOT NULL";
    let records = t.db.query(records, |row| {
        let at = |column: usize| row.get::<_, i64>(column);
        (row.get::<_, String>(0), at(1), at(2))
    });
    assert_eq!(records.len(), 2);
    for (date, came, left) in records {
        let body = json!({ "person_id": 1, "date": date, "shop_id": 1, "came_at": came + 60,
                           "left_at": left, "reason": "Came later" });
        setup.ok(&t.owner, "PUT", "/attendance", body).await;
    }
    // Who joined later was changed here since, and the same file does not change it back.
    t.db.run("UPDATE people SET joined = '2026-01-06'");
    t.import("attendance", days).await.unwrap();
    assert_eq!(joined(), ["2026-01-06"]);
}

#[tokio::test]
async fn photos_go_with_a_record_to_another_shop_and_day() {
    let t = Shops::open().await;
    let today = t.day(0);
    let rows = format!("expense,1,A,{today},,1,Tea,,,,false\nexpense,2,A,{today},,1,Ice,,,,false");
    t.import("old-records", &rows).await.unwrap();
    t.file("1.jpg", &jpeg(1));
    t.file("2.jpg", &jpeg(2));
    let photos = "old expense,1,1.jpg\nold expense,2,2.jpg";
    t.import("photos", photos).await.unwrap();
    let staff = t
        .staff("a", &["can_see_all_vouchers", "can_enter_expenses"])
        .await;
    let recent = async |who: &str, more: &str| {
        let path = format!("/photos/recent?for=old_record{more}");
        let photos = t.get(who, &path).await["photos"].take();
        let photos = photos.as_array().unwrap().iter();
        photos
            .map(|photo| photo["title"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(recent(&staff, "").await, ["Ice", "Tea"]);
    let day = t.day(1);
    let moved = format!("expense,1,B,{day},,1,Tea,,,,false");
    t.import("old-records", &moved).await.unwrap();
    assert_eq!(recent(&staff, "").await, ["Ice"]);
    assert_eq!(recent(&t.owner, "&shop_id=1").await, ["Ice"]);
    assert_eq!(recent(&t.owner, "&shop_id=2").await, ["Tea"]);
    assert_eq!(
        recent(&t.owner, &format!("&from={day}&to={day}")).await,
        ["Tea"]
    );
}

#[tokio::test]
async fn the_face_from_here_stays() {
    let t = Shops::open().await;
    t.import(
        "people",
        "p1,May,A,2025-01-01,,true,\np2,June,A,2025-01-01,,true,",
    )
    .await
    .unwrap();
    for number in 1..=3 {
        t.file(&format!("{number}.jpg"), &jpeg(number));
    }
    let faces = async || {
        let people = t.get(&t.owner, "/people").await;
        let photo = |id: i64| {
            let person = people
                .as_array()
                .unwrap()
                .iter()
                .find(|person| person["id"] == id);
            person.unwrap()["photo"].clone()
        };
        [photo(1), photo(2)]
    };
    // The first one was photographed here.
    t.import("photos", "person,p1,1.jpg").await.unwrap();
    let here = faces().await[0].clone();
    assert!(!here.is_null());
    for _ in 0..2 {
        assert_eq!(
            t.import("photos", "person,p1,2.jpg\nperson,p2,3.jpg").await,
            Ok(2)
        );
        let now = faces().await;
        assert_eq!(now[0], here);
        assert!(!now[1].is_null() && now[1] != here);
    }
}

#[tokio::test]
async fn old_records_need_the_rights_of_todays() {
    let t = Shops::open().await;
    let kinds = [
        ("payment", ""),
        ("delivery", ""),
        ("stock_check", ""),
        ("expense", "can_enter_expenses"),
        ("cash", "can_move_cash"),
        ("arrival", "can_receive_goods"),
        ("owed", "can_receive_goods"),
        ("day", "can_see_profit"),
        ("purchase", "can_see_costs"),
        ("debt", "can_see_costs"),
    ];
    let rows: Vec<_> = (kinds.iter())
        .map(|(kind, _)| format!("{kind},1,A,{},,1,{kind},,,,false", t.day(0)))
        .collect();
    t.import("old-records", &rows.join("\n")).await.unwrap();
    let mut rights: Vec<_> = kinds.iter().map(|(_, right)| *right).collect();
    rights.sort_unstable();
    rights.dedup();
    for right in rights {
        let mut has = vec!["can_see_all_vouchers"];
        has.extend(Some(right).filter(|right| !right.is_empty()));
        let who = t.staff(&format!("with {right}"), &has).await;
        let mut seen = t.titles(&who, "/old-records").await;
        seen.sort();
        let mut expected: Vec<_> = (kinds.iter())
            .filter(|(_, needed)| needed.is_empty() || *needed == right)
            .map(|(kind, _)| (*kind).to_owned())
            .collect();
        expected.sort();
        assert_eq!(seen, expected, "{right}");
    }
}

#[tokio::test]
async fn each_kind_is_seen_only_with_its_rights() {
    let t = Shops::open().await;
    let days = [0, 3, 4].map(|ago| t.day(ago));
    let rows = [
        format!("expense,1,A,{},,1,Today,,,,false", days[0]),
        format!("expense,2,A,{},,2,Last,,,,false", days[1]),
        format!("expense,3,A,{},,3,Too old,,,,false", days[2]),
        format!("expense,4,B,{},,4,Other shop,,,,false", days[0]),
        format!("expense,5,A,{},,5,Deleted,,,,true", days[0]),
        format!("day,1,A,{},,6,Whole day,,,,false", days[0]),
        format!("purchase,1,A,{},,7,Bought,,,,false", days[0]),
        format!("bank,1,A,{},,8,Bank line,,,,false", days[0]),
        format!("bank,2,,{},,9,Bank of all,,,,false", days[0]),
    ];
    t.import("old-records", &rows.join("\n")).await.unwrap();
    let plain = t
        .staff("plain", &["can_see_all_vouchers", "can_enter_expenses"])
        .await;
    let trusted = &[
        "can_see_all_vouchers",
        "can_enter_expenses",
        "can_see_profit",
        "can_see_costs",
    ];
    let trusted = t.staff("trusted", trusted).await;
    let nobody = t.staff("nobody", &["can_see_profit"]).await;
    let path = "/old-records";
    assert_eq!(t.titles(&plain, path).await, ["Today", "Last"]);
    let more = ["Bought", "Whole day", "Today", "Last"];
    assert_eq!(t.titles(&trusted, path).await, more);
    assert_eq!(t.titles(&t.owner, path).await.len(), 9);
    assert_eq!(t.ask(&nobody, path).await.0, 403);
    assert_eq!(t.ask(&plain, "/old-records?shop_id=2").await.0, 403);
    assert_eq!(t.ask(&plain, "/old-records?kind=gift").await.0, 422);
    let hidden = t.titles(&plain, "/old-records?kind=day").await;
    assert!(hidden.is_empty());

    // One by one it is the same as in the list.
    for row in t.get(&t.owner, path).await.as_array().unwrap() {
        let title = row["title"].as_str().unwrap();
        let one = format!("/old-records/{}", row["id"]);
        for (who, seen) in [(&plain, &more[2..]), (&trusted, &more[..])] {
            let status = if seen.contains(&title) { 200 } else { 404 };
            assert_eq!(t.ask(who, &one).await.0, status, "{title}");
        }
        assert_eq!(t.ask(&nobody, &one).await.0, 403);
        assert_eq!(t.ask(&t.owner, &one).await.0, 200);
    }

    let sums = t.get(&trusted, "/old-records/totals").await;
    let sums: Vec<_> = (sums.as_array().unwrap().iter())
        .map(|row| {
            let sum = |name: &str| row[name].as_i64().unwrap();
            (
                row["kind"].as_str().unwrap(),
                sum("records"),
                sum("amount_cents"),
            )
        })
        .collect();
    assert_eq!(
        sums,
        [("day", 1, 600), ("expense", 2, 300), ("purchase", 1, 700)]
    );
}

#[tokio::test]
async fn a_long_list_is_read_in_parts_and_added_up() {
    let t = Shops::open().await;
    let rows: Vec<String> = (0..250)
        .map(|n| format!("cash,{n},A,2026-01-{:02},,-{n},N{n},,,,false", n % 28 + 1))
        .collect();
    t.import("old-records", &rows.join("\n")).await.unwrap();
    let (mut seen, mut path) = (Vec::new(), "/old-records".to_owned());
    loop {
        let rows = t.get(&t.owner, &path).await;
        let rows = rows.as_array().unwrap();
        let Some(last) = rows.last() else { break };
        path = format!("/old-records?before_id={}", last["id"]);
        seen.extend(rows.iter().map(|row| {
            (
                row["date"].as_str().unwrap().to_owned(),
                row["id"].as_i64().unwrap(),
            )
        }));
    }
    assert_eq!(seen.len(), 250);
    assert!(seen.windows(2).all(|two| two[0] > two[1]));
    assert_eq!(t.titles(&t.owner, "/old-records?q=249").await, ["N249"]);
    t.import("old-records", OLD).await.unwrap();
    let months = "/old-records/totals?by=month&kind=expense&shop_id=1";
    let months = t.get(&t.owner, months).await;
    let row = |month: &str, cents: i64, date: &str| {
        json!({ "kind": "expense", "shop_id": 1, "shop": "Shop A", "month": month, "records": 1,
                "amount_cents": cents, "first_date": date, "last_date": date })
    };
    assert_eq!(
        months,
        json!([
            row("2026-02", 20_000, "2026-02-06"),
            row("2026-01", 30_000, "2026-01-06")
        ])
    );
}

#[tokio::test]
async fn people_and_open_work_go_on_here() {
    let t = Shops::open().await;
    let setup = Setup::new(&t.app, &t.db);
    let june = json!({ "name": "June", "shop_id": 1, "joined": "2026-03-01",
                       "monthly_pay_cents": 100, "active": true });
    setup.ok(&t.owner, "POST", "/people", june).await;
    let clash = "p1,May,A,2025-01-01,\"300,000\",true,\np2,June,A,2025-06-01,,true,";
    t.refused("people", clash, "person 1 here has the same name")
        .await;
    // Two called May are two people.
    let people = "p1,May,A,2025-01-01,\"300,000\",true,\np2,June,A,2025-06-01,,true,1
p3,May,B,2025-01-01,,false,";
    assert_eq!(t.import("people", people).await, Ok(3));
    let list = t.get(&t.owner, "/people").await;
    let june = list.as_array().unwrap().iter().find(|p| p["id"] == 1);
    let june = june.unwrap();
    assert_eq!(
        (&june["joined"], &june["monthly_pay_cents"]),
        (&json!("2025-06-01"), &json!(100))
    );
    assert_eq!(list.as_array().unwrap().len(), 3);

    let days = "a1,p1,2026-01-05,A,2026-01-05 08:00,2026-01-05 18:00:30
a2,p1,2026-01-06,A,,
a3,p2,2026-01-05,B,2026-01-05 09:00,2026-01-06 00:30
a4,p3,2026-01-05,B,2026-01-05 09:00,";
    assert_eq!(t.import("attendance", days).await, Ok(4));
    let arrival = "g1,A,2026-01-05 08:00,Someone,Six boxes";
    assert_eq!(t.import("arrivals", arrival).await, Ok(1));
    let owed = "o1,A,2026-01-05 08:00,Aye,+95 9 1111 1111,Cups,true,\no2,B,2026-01-05 08:00,Mya,,Pens,false,3";
    assert_eq!(t.import("owed-goods", owed).await, Ok(2));

    let events = t.db.query(
        "SELECT CONCAT_WS(' ', a.person_id, e.kind, e.at, e.shop_id) FROM attendance_events e
         JOIN attendance a ON a.id = e.attendance_id ORDER BY e.id",
        |row| row.get::<_, String>(0),
    );
    assert_eq!(
        events,
        [
            "3 came 1767576600 1",
            "3 left 1767612630 1",
            "3 absent 1",
            "1 came 1767580200 2",
            "1 left 1767636000 2",
            "4 came 1767580200 2",
        ]
    );
    let open = t.get(&t.owner, "/arrivals?open=true&shop_id=1").await;
    assert_eq!(open[0]["note"], "Six boxes");
    let open = t.get(&t.owner, "/owed-goods?open=true&shop_id=2").await;
    assert_eq!(
        (&open[0]["note"], &open[0]["customer_id"]),
        (&json!("Pens"), &json!(3))
    );

    // What was done here since stays, and nothing comes twice.
    t.db.run(
        "UPDATE people SET name = 'May the first' WHERE id = 3;
              UPDATE owed_goods SET cancelled_reason = 'x', cancelled_by = 1 WHERE id = 1",
    );
    let before = t.everything();
    for (kind, rows) in [
        ("people", people),
        ("attendance", days),
        ("arrivals", arrival),
        ("owed-goods", owed),
    ] {
        t.import(kind, rows).await.unwrap();
    }
    assert_eq!(t.everything(), before);
    t.adds_up();
}

/// A picture that no other number gives.
fn jpeg(number: u8) -> Vec<u8> {
    let mut bytes = Vec::new();
    let photo = RgbImage::from_fn(90, 60, |x, _| Rgb([number, (x / 8) as u8, 90]));
    JpegEncoder::new(&mut bytes).encode_image(&photo).unwrap();
    bytes
}

#[tokio::test]
async fn photos_come_along_and_are_seen_with_their_thing() {
    let t = Shops::open().await;
    let today = t.day(0);
    let old = format!(
        "expense,1,A,2026-01-05,,1,Old tea,,,,false\nday,1,A,{today},,1,Day,,,,false
expense,2,A,{today},,1,Tea,,,,false"
    );
    t.import("old-records", &old).await.unwrap();
    t.import("people", "p1,May,A,2025-01-01,,true,")
        .await
        .unwrap();
    t.import(
        "attendance",
        "a1,p1,2026-01-05,A,2026-01-05 08:00,2026-01-05 18:00",
    )
    .await
    .unwrap();
    t.import("arrivals", "g1,A,2026-01-05 08:00,Someone,Boxes")
        .await
        .unwrap();
    for number in 1..=6 {
        t.file(&format!("{number}.jpg"), &jpeg(number));
    }
    t.file("7.jpg", b"no photo");
    let rows = "old expense,1,1.jpg\nold expense,2,1.jpg\nold day,1,2.jpg\nperson,p1,3.jpg
came,a1,4.jpg\nleft,a1,5.jpg\narrival,g1,6.jpg";
    let wrong = format!("{rows}\narrival,g1,7.jpg\nowed,o9,6.jpg\narrival,g1,8.jpg");
    let error = t.import("photos", &wrong).await.unwrap_err();
    assert!(
        error.starts_with("3 of 10 photos did not come in"),
        "{error}"
    );
    for file in [
        "7.jpg: not a photo",
        "6.jpg: owed o9 is not here",
        "8.jpg: ",
    ] {
        assert!(error.contains(file), "{error}");
    }
    let links = "SELECT CONCAT_WS(' ', kind, of_id, business_date) FROM photo_links ORDER BY id";
    let links = || t.db.query(links, |row| row.get::<_, String>(0));
    let today = |kind: &str, id: i64| format!("{kind} {id} {today}");
    let expected = [
        "old_record 1 2026-01-05".to_owned(),
        today("old_record", 3),
        today("old_record", 2),
        "person 1 2025-01-01".to_owned(),
        "attendance 1 2026-01-05".to_owned(),
        "attendance 2 2026-01-05".to_owned(),
        "arrival 1 2026-01-05".to_owned(),
    ];
    assert_eq!(links(), expected);
    assert_eq!(t.import("photos", rows).await, Ok(7));
    assert_eq!(links(), expected);

    // Staff see the photo of what they may look up, and nobody adds or takes off one.
    let plain = t
        .staff("plain", &["can_see_all_vouchers", "can_enter_expenses"])
        .await;
    let of = |id: i64| format!("/photos?for=old_record&of={id}");
    for (id, status) in [(1, 404), (2, 404), (3, 200)] {
        assert_eq!(t.ask(&plain, &of(id)).await.0, status, "{id}");
        let photo = t.get(&t.owner, &of(id)).await[0].clone();
        assert_eq!(photo["may_remove"], false);
        // The same picture belongs to 1 and 3.
        let shown = if id == 2 { 404 } else { 200 };
        let small = format!("/photos/{}/small", photo["id"]);
        assert_eq!(t.ask(&plain, &small).await.0, shown, "{id}");
        let remove = Ask {
            name: "remove",
            who: 0,
            method: "DELETE",
            path: format!("/photos/{}?for=old_record&of={id}", photo["id"]),
            body: Value::Null,
        };
        assert_eq!(send(&t.app, &t.owner, "", &remove).await.status, 404);
    }
    // The newest photos are not hidden behind thousands of old ones.
    let recent = t.get(&t.owner, "/photos/recent").await;
    let recent = recent["photos"].as_array().unwrap().iter();
    assert!(recent.clone().count() > 0);
    assert!(recent.clone().all(|photo| photo["for"] != "old_record"));
    let recent = t.get(&plain, "/photos/recent?for=old_record").await;
    let recent = recent["photos"].as_array().unwrap().iter();
    let recent: Vec<_> = recent
        .map(|photo| photo["title"].as_str().unwrap())
        .collect();
    assert_eq!(recent, ["Tea"]);

    // Records that are taken out take their photos along, and those of others stay.
    let day = "2026-01-05";
    let gone = ops::remove_old_records(&t.state, "expense", "A", day, day).await;
    assert_eq!(gone, Ok(1));
    assert_eq!(links(), expected[1..]);
    t.adds_up();
}

#[tokio::test]
async fn a_photo_that_is_refused_leaves_nothing_behind() {
    let t = Shops::open().await;
    t.import("old-records", "delivery,1,A,2026-01-05,,1,Tea,,,,false")
        .await
        .unwrap();
    t.import("arrivals", "g1,A,2026-01-05 08:00,Someone,Boxes")
        .await
        .unwrap();
    for number in 1..=23 {
        t.file(&format!("{number}.jpg"), &jpeg(number));
    }
    let rows = |of: &str| {
        let rows: Vec<_> = (1..=23).map(|n| format!("{of},{n}.jpg")).collect();
        rows.join("\n")
    };
    let count = |kind: &str| {
        let sql = format!("SELECT COUNT(*) FROM photo_links WHERE kind = '{kind}'");
        t.db.query(&sql, |row| row.get::<_, i64>(0))
    };
    // Again and again, the same.
    for _ in 0..2 {
        let error = t.import("photos", &rows("arrival,g1")).await.unwrap_err();
        assert!(error.starts_with("3 of 23 photos did not"), "{error}");
        for file in ["21.jpg", "22.jpg", "23.jpg"] {
            let said = format!("{file}: too_many_photos");
            assert!(error.contains(&said), "{error}");
        }
        assert_eq!(count("arrival"), [20]);
        let waiting = "SELECT COUNT(*) FROM photos";
        assert_eq!(t.db.query(waiting, |row| row.get::<_, i64>(0)), [20]);
    }
    // Nobody can add to an old record later, so it keeps all of them.
    for _ in 0..2 {
        assert_eq!(t.import("photos", &rows("old delivery,1")).await, Ok(23));
        assert_eq!(count("old_record"), [23]);
    }
    t.adds_up();
}
