//! What a professional accounting program says about the same events.
//!
//! `tests/judge/cases.json` has made-up events and the books that ERPNext kept of them, as it
//! came out of the box. `tests/judge/README.md` tells how they were made. Here the same events go
//! through our routes, and goods, money, debts and the profit of each day have to be the same.
//! Where the two differ on purpose, the case says what we do and which rule allows it.

mod common;

use std::collections::BTreeMap;

use axum::Router;
use common::lab::{Answer, Ask, Setup, id, send};
use common::{Database, seen};
use embryo_lite::{App, admin, router};
use serde_json::{Map, Value, json};

/// One kyat. We share a discount in whole kyat and the judge in parts of a cent, and it rounds what
/// one piece cost.
const ROUNDING: i64 = 100;

struct Shops {
    db: Database,
    app: Router,
    owner: String,
    asked: u64,
}

impl Shops {
    async fn open() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state);
        let owner = Setup::new(&app, &db).login("owner", None).await;
        Self {
            db,
            app,
            owner,
            asked: 0,
        }
    }

    async fn ask(&mut self, token: &str, method: &'static str, path: &str, body: Value) -> Answer {
        let mut ask = Ask {
            name: "event",
            who: 0,
            method,
            path: path.to_owned(),
            body,
        };
        if method == "POST" {
            seen::look(&self.db, ask.method, &ask.path, &mut ask.body);
        }
        self.asked += 1;
        send(&self.app, token, &format!("judge-{}", self.asked), &ask).await
    }

    async fn done(
        &mut self,
        token: &str,
        method: &'static str,
        path: &str,
        body: Value,
    ) -> Result<Value, String> {
        let answer = self.ask(token, method, path, body.clone()).await;
        match answer.worked() {
            true => Ok(answer.body),
            false => Err(format!("{method} {path} {body}: {answer:?}")),
        }
    }
}

/// What one case made, by the names that the case gives it.
struct Case {
    name: String,
    /// Each shop, and the owner signed in there.
    shops: BTreeMap<String, (i64, String)>,
    products: BTreeMap<String, i64>,
    made: BTreeMap<String, (&'static str, Value)>,
    customer: i64,
    supplier: i64,
    owner_money: i64,
    nights: i64,
}

fn text<'a>(step: &'a Value, field: &str) -> &'a str {
    step[field].as_str().unwrap_or_default()
}

fn number(step: &Value, field: &str) -> i64 {
    step[field].as_i64().unwrap_or(0)
}

impl Case {
    async fn open(all: &mut Shops, number: usize, name: &str) -> Result<Self, String> {
        let owner = all.owner.clone();
        let mut shops = BTreeMap::new();
        for letter in ["A", "B"] {
            let body = json!({ "code": format!("{letter}{number}"), "name": format!("Shop {letter}{number}"),
                               "sell_without_stock": true });
            let shop = id(&all.done(&owner, "POST", "/shops", body).await?);
            let token = Setup::new(&all.app, &all.db)
                .login("owner", Some(shop))
                .await;
            shops.insert(letter.to_owned(), (shop, token));
        }
        let mut party = [0; 2];
        for (place, kind) in ["customers", "suppliers"].into_iter().enumerate() {
            let body =
                json!({ "name": format!("Someone {number}"), "phone": format!("09{number:08}") });
            let made = all
                .done(&owner, "POST", &format!("/parties/{kind}"), body)
                .await?;
            party[place] = id(&made);
        }
        Ok(Self {
            name: name.to_owned(),
            shops,
            products: BTreeMap::new(),
            made: BTreeMap::new(),
            customer: party[0],
            supplier: party[1],
            owner_money: 0,
            nights: 0,
        })
    }

    async fn product(&mut self, all: &mut Shops, item: &str) -> Result<i64, String> {
        if let Some(known) = self.products.get(item) {
            return Ok(*known);
        }
        let code = format!("{item}-{}", self.shops["A"].0);
        let body =
            json!({ "code": code, "name": code, "sale_unit": "pcs", "prices": { "1": 1_000 } });
        let owner = all.owner.clone();
        let made = id(&all.done(&owner, "POST", "/products", body).await?);
        self.products.insert(item.to_owned(), made);
        Ok(made)
    }

    /// Three pieces under a code of their own.
    async fn a_box(&mut self, all: &mut Shops, item: &str) -> Result<i64, String> {
        let piece = self.product(all, item).await?;
        let name = format!("{item} box");
        if let Some(known) = self.products.get(&name) {
            return Ok(*known);
        }
        let made = self.product(all, &name).await?;
        let owner = all.owner.clone();
        let link = json!({ "base_product_id": piece, "units": 3 });
        all.done(&owner, "PUT", &format!("/products/{made}/link"), link)
            .await?;
        Ok(made)
    }

    async fn lines(&mut self, all: &mut Shops, step: &Value) -> Result<(Value, i64), String> {
        let (mut lines, mut total) = (Vec::new(), 0);
        for line in step["lines"].as_array().unwrap() {
            let product = match line["box"] == true {
                true => self.a_box(all, text(line, "item")).await?,
                false => self.product(all, text(line, "item")).await?,
            };
            let (qty, price, off) = (
                number(line, "qty"),
                number(line, "price"),
                number(line, "off"),
            );
            if line["free"] == true {
                lines.push(
                    json!({ "product_id": product, "qty": qty, "unit_price_cents": price,
                                   "foc": true }),
                );
                continue;
            }
            total += qty * price - off;
            lines.push(
                json!({ "product_id": product, "qty": qty, "unit_price_cents": price,
                               "discount_cents": off }),
            );
        }
        Ok((Value::Array(lines), total - number(step, "off")))
    }

    #[allow(clippy::too_many_lines)]
    async fn step(&mut self, all: &mut Shops, step: &Value) -> Result<(), String> {
        let letter = step["shop"].as_str().unwrap_or("A");
        let (shop, token) = self.shops[letter].clone();
        let token = token.as_str();
        let amount = number(step, "amount");
        let of = self.made.get(text(step, "of")).cloned();
        let of_id = of.as_ref().map_or(0, |(_, made)| id(made));
        let post = "POST";
        let (kind, made) = match text(step, "do") {
            "night" => {
                all.db.a_night_passes();
                self.nights += 1;
                return Ok(());
            }
            "opening" | "count" => {
                let product = self.product(all, text(step, "item")).await?;
                let (reason, change) = match text(step, "do") {
                    "opening" => ("opening", number(step, "qty")),
                    _ => ("count", number(step, "change")),
                };
                let body = json!({ "shop_id": shop, "product_id": product, "reason": reason,
                    "qty_change": change, "unit_cost_cents": (change > 0).then_some(number(step, "cost")) });
                ("", all.done(token, post, "/stock-adjustments", body).await?)
            }
            "buy" => {
                let (lines, _) = self.lines(all, step).await?;
                let body = json!({ "supplier_id": self.supplier, "lines": lines,
                    "discount_cents": number(step, "off"), "freight_cents": number(step, "freight"),
                    "paid_cents": number(step, "paid") });
                (
                    "purchases",
                    all.done(token, post, "/purchases", body).await?,
                )
            }
            "sell" => {
                let (lines, total) = self.lines(all, step).await?;
                let paid = number(step, "paid");
                let body = json!({ "customer_id": self.customer, "lines": lines,
                    "discount_cents": number(step, "off"), "paid_cents": paid,
                    "due_cents": total - paid });
                ("sales", all.done(token, post, "/sales", body).await?)
            }
            "take_back" => {
                let sale = all
                    .done(token, "GET", &format!("/sales/{of_id}"), Value::Null)
                    .await?;
                let line = usize::try_from(number(step, "line")).unwrap();
                let body = json!({ "sale_id": of_id, "lines": [{
                    "sale_line_id": sale["lines"][line]["id"], "qty": number(step, "qty") }] });
                ("returns", all.done(token, post, "/returns", body).await?)
            }
            "send" => {
                let product = self.product(all, text(step, "item")).await?;
                let (to, there) = self.shops[text(step, "to")].clone();
                let goods = json!([{ "product_id": product, "qty": number(step, "qty") }]);
                let body = json!({ "to_shop_id": to, "lines": goods });
                let sent = all.done(token, post, "/transfers", body).await?;
                let path = format!("/transfers/{}/count", id(&sent));
                (
                    "",
                    all.done(&there, post, &path, json!({ "lines": goods }))
                        .await?,
                )
            }
            "send_back" => {
                let bought = all
                    .done(token, "GET", &format!("/purchases/{of_id}"), Value::Null)
                    .await?;
                let line = usize::try_from(number(step, "line")).unwrap();
                let body = json!({ "purchase_id": of_id, "lines": [{ "unit": "sale",
                    "purchase_line_id": bought["lines"][line]["id"], "qty": number(step, "qty") }] });
                (
                    "purchase-returns",
                    all.done(token, post, "/purchase-returns", body).await?,
                )
            }
            "spend" => {
                let body = json!({ "category": "Tea", "amount_cents": amount });
                ("expenses", all.done(token, post, "/expenses", body).await?)
            }
            "owner_in" => {
                self.owner_money += amount;
                let body = json!({ "direction": "in", "amount_cents": amount });
                (
                    "cash-moves",
                    all.done(token, post, "/cash-moves", body).await?,
                )
            }
            "collect" => {
                let path = format!("/sales/{of_id}/receipts");
                let body = json!({ "amount_cents": amount });
                ("receipts", all.done(token, post, &path, body).await?)
            }
            "pay" => {
                let path = format!("/purchases/{of_id}/payments");
                let body = json!({ "amount_cents": amount });
                (
                    "supplier-payments",
                    all.done(token, post, &path, body).await?,
                )
            }
            "undo" => {
                let path = format!("/{}/{of_id}/void", of.unwrap().0);
                let body = json!({ "reason": "typed wrong" });
                ("", all.done(token, post, &path, body).await?)
            }
            other => return Err(format!("unknown event {other}")),
        };
        if let Some(name) = step["as"].as_str() {
            self.made.insert(name.to_owned(), (kind, made));
        }
        Ok(())
    }

    /// Goods, money, debts and the profit of each day, as the reports have them.
    async fn books(&self, all: &mut Shops) -> Result<Value, String> {
        let owner = all.owner.clone();
        let mine: Vec<i64> = self.shops.values().map(|(shop, _)| *shop).collect();
        let rows = |report: &Value, field: &str| -> i64 {
            let rows = report
                .as_array()
                .or_else(|| report["shops"].as_array())
                .unwrap();
            rows.iter()
                .filter(|row| mine.contains(&row["shop_id"].as_i64().unwrap()))
                .map(|row| number(row, field))
                .sum()
        };
        let mut goods = Map::new();
        for (letter, (shop, _)) in &self.shops {
            for (item, product) in &self.products {
                let held = all.db.query(
                    &format!(
                        "SELECT qty, value_cents FROM stock WHERE shop_id = {shop}
                             AND product_id = {product} AND (qty <> 0 OR value_cents <> 0)"
                    ),
                    |row| (row.get::<_, i64>(0), row.get::<_, i64>(1)),
                );
                if let [(qty, value)] = held[..] {
                    goods.insert(format!("{letter} {item}"), json!([qty, value]));
                }
            }
        }
        let report = all
            .done(
                &owner,
                "GET",
                "/reports/profit?from=2000-01-01",
                Value::Null,
            )
            .await?;
        let money = rows(&report, "net_received_cents") - rows(&report, "paid_to_suppliers_cents")
            + rows(&report, "received_from_suppliers_cents")
            - rows(&report, "freight_paid_cents")
            - rows(&report, "expenses_cents")
            + self.owner_money;
        let mut days = Map::new();
        for day in 0..=self.nights {
            let date = all.db.query(
                &format!(
                    "SELECT ((now() AT TIME ZONE 'Asia/Yangon')::DATE - {})::TEXT",
                    self.nights - day
                ),
                |row| row.get::<_, String>(0),
            );
            let path = format!("/reports/profit?from={0}&to={0}", date[0]);
            let report = all.done(&owner, "GET", &path, Value::Null).await?;
            let profit = rows(&report, "net_profit_cents");
            if profit != 0 {
                days.insert(day.to_string(), json!(profit));
            }
        }
        let mut of = async |path: &str| all.done(&owner, "GET", path, Value::Null).await;
        let (owed, ahead) = (of("/reports/debts").await?, of("/reports/ahead").await?);
        let suppliers = of("/reports/supplier-debts").await?;
        Ok(json!({
            "goods": goods,
            "stock": goods.values().map(|held| held[1].as_i64().unwrap()).sum::<i64>(),
            "money": money,
            "customers": rows(&owed, "due_cents") - rows(&ahead, "ahead_cents"),
            "suppliers": rows(&suppliers, "due_cents") - rows(&suppliers, "open_cents"),
            "profit": rows(&report, "net_profit_cents"),
            "by_day": days,
        }))
    }
}

/// The same numbers under the same names, apart from rounding.
fn same(one: &Value, other: &Value) -> bool {
    match (one, other) {
        (Value::Number(a), Value::Number(b)) => {
            (a.as_i64().unwrap() - b.as_i64().unwrap()).abs() <= ROUNDING
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            // A day on which nothing but rounding was earned may be missing.
            a.keys()
                .chain(b.keys())
                .all(|key| match (a.get(key), b.get(key)) {
                    (Some(a), Some(b)) => same(a, b),
                    (Some(only), None) | (None, Some(only)) => same(only, &json!(0)),
                    (None, None) => true,
                })
        }
        _ => one == other,
    }
}

async fn books_of(all: &mut Shops, number: usize, case: &Value) -> Result<Value, String> {
    let mut ours = Case::open(all, number, text(case, "name")).await?;
    for step in case["steps"].as_array().unwrap() {
        ours.step(all, step)
            .await
            .map_err(|why| format!("{}: {why}", ours.name))?;
    }
    ours.books(all).await
}

/// Every so many-th story, so that the parts run side by side.
async fn agrees(part: usize, parts: usize) {
    let cases: Vec<Value> = serde_json::from_str(include_str!("judge/cases.json")).unwrap();
    let only = std::env::var("JUDGE_CASE").unwrap_or_default();
    let mut all = Shops::open().await;
    let mut wrong = Vec::new();
    for (number, case) in cases.iter().enumerate() {
        if number % parts != part || !text(case, "name").contains(&only) {
            continue;
        }
        let books = books_of(&mut all, number, case).await;
        // `ours` is what we do on purpose, and `why` has the reason.
        let mut right = case["judge"].as_object().unwrap().clone();
        right.remove("refused");
        for (what, much) in case["ours"].as_object().into_iter().flatten() {
            right.insert(what.clone(), much.clone());
        }
        for what in case["not_compared"].as_array().into_iter().flatten() {
            right.remove(what.as_str().unwrap());
        }
        // What the makers of the standard print counts more than either program.
        right.extend(case["published"].as_object().cloned().into_iter().flatten());
        assert!(right.contains_key("money") && right.contains_key("suppliers"));
        match books {
            Ok(books) if right.iter().all(|(what, much)| same(much, &books[what])) => {}
            other => wrong.push(format!(
                "{} {}\n  should be {}\n  is        {}",
                case["name"],
                case["steps"],
                Value::Object(right),
                other.map_or_else(|why| why, |books| books.to_string())
            )),
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {}:\n{}",
        wrong.len(),
        cases.len(),
        wrong.join("\n")
    );
}

#[tokio::test]
async fn a_professional_program_keeps_the_same_books_1() {
    agrees(0, 4).await;
}

#[tokio::test]
async fn a_professional_program_keeps_the_same_books_2() {
    agrees(1, 4).await;
}

#[tokio::test]
async fn a_professional_program_keeps_the_same_books_3() {
    agrees(2, 4).await;
}

#[tokio::test]
async fn a_professional_program_keeps_the_same_books_4() {
    agrees(3, 4).await;
}
