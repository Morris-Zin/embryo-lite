//! What a professional accounting program says about the same events.
//!
//! `tests/judge/cases.json` has made-up events and the books that ERPNext kept of them, as it
//! came out of the box. `tests/judge/README.md` tells how they were made. Here the same events go
//! through our routes, and goods, money, debts and the profit of each day have to be the same.
//! Where the two differ on purpose, the case says what we do and which rule allows it.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use axum::Router;
use common::lab::{Answer, Ask, Setup, id, send};
use common::{Database, seen};
use embryo_lite::{App, admin, router};
use serde_json::{Map, Value, json};

/// One kyat, for what goods cost in random stories, and so for the profit. We share a discount in
/// whole kyat and the judge in parts of a cent, and it rounds what one piece cost. Pieces, money and
/// debts are always the same to the cent, and the stories thought of by hand come out even.
const ROUNDING: i64 = 100;

/// So that an empty or cut file is not taken for agreement. Change it with `cases.json`.
const STORIES: usize = 136;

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
            nights: 0,
        })
    }

    async fn product(&mut self, all: &mut Shops, item: &str) -> Result<i64, String> {
        if let Some(known) = self.products.get(item) {
            return Ok(*known);
        }
        let code = format!("{item}-{}", self.shops["A"].0);
        let body = json!({ "code": code, "name": code, "sale_unit": "pcs", "prices": { "1": 1_000 },
                    // "Paper/P" is one of the group Paper.
                    "group": item.split_once('/').map(|(group, _)| group) });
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
        let (kind, mut made) = match text(step, "do") {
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
                let body = match step["cost"].as_i64() {
                    // Only the list takes goods whose cost nobody says.
                    None if change > 0 => json!({ "shop_id": shop, "reason": reason,
                        "lines": [{ "product_id": product, "qty_change": change }] }),
                    cost => json!({ "shop_id": shop, "product_id": product, "reason": reason,
                        "qty_change": change, "unit_cost_cents": cost }),
                };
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
                let body = json!({ "sale_id": of_id, "keep_rest": step["keep"] == true, "lines": [{
                    "sale_line_id": sale["lines"][line]["id"], "qty": number(step, "qty"),
                    "broken": step["broken"] == true }] });
                ("returns", all.done(token, post, "/returns", body).await?)
            }
            "take_back_loose" => {
                let product = self.product(all, text(step, "item")).await?;
                let body = json!({ "customer_id": self.customer, "keep_rest": step["keep"] == true,
                    "lines": [{ "product_id": product, "qty": number(step, "qty"),
                                "unit_price_cents": number(step, "price"),
                                "broken": step["broken"] == true }] });
                ("returns", all.done(token, post, "/returns", body).await?)
            }
            "found_good" => {
                let broken = all.db.query(
                    &format!("SELECT id FROM sale_return_lines WHERE return_id = {of_id}"),
                    |row| row.get::<_, i64>(0),
                )[0];
                let path = format!("/broken/{broken}/check");
                let body = json!({ "qty": number(step, "qty"), "outcome": "good" });
                ("", all.done(token, post, &path, body).await?)
            }
            "correct" => {
                let sale = all
                    .done(token, "GET", &format!("/sales/{of_id}"), Value::Null)
                    .await?;
                let less = &step["less"];
                let line = usize::try_from(number(less, "line")).unwrap();
                let mut body = json!({ "sale_id": of_id, "reason": "typed_wrong", "less": [{
                    "sale_line_id": sale["lines"][line]["id"], "qty": number(less, "qty") }] });
                if step["more"].is_object() {
                    let (lines, total) = self.lines(all, &step["more"]).await?;
                    let paid = number(&step["more"], "paid");
                    body["more"] = json!({ "customer_id": self.customer, "lines": lines,
                        "discount_cents": number(&step["more"], "off"), "paid_cents": paid,
                        "due_cents": total - paid });
                }
                let asked = all.done(token, post, "/corrections", body).await?;
                let path = format!("/corrections/{}", id(&asked));
                let seen = all.done(token, "GET", &path, Value::Null).await?;
                let seen = json!({ "seen_refund_cents": seen["now"]["refund_cents"] });
                let path = format!("{path}/approve");
                ("", all.done(token, post, &path, seen).await?)
            }
            "replace" => {
                let (lines, _) = self.lines(all, step).await?;
                let body = json!({ "supplier_id": self.supplier, "lines": lines,
                    "discount_cents": number(step, "off"), "freight_cents": number(step, "freight"),
                    "paid_cents": number(step, "paid"), "replaces_id": of_id,
                    "reason": "typed wrong" });
                (
                    "purchases",
                    all.done(token, post, "/purchases", body).await?,
                )
            }
            "pay_back" => {
                let path = format!("/customers/{}/paybacks", self.customer);
                let ahead = all
                    .done(
                        token,
                        "GET",
                        &format!("/customers/{}/due", self.customer),
                        Value::Null,
                    )
                    .await?;
                let body =
                    json!({ "amount_cents": amount, "seen_ahead_cents": ahead["ahead_cents"] });
                ("", all.done(token, post, &path, body).await?)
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
                let body = json!({ "direction": "in", "amount_cents": amount });
                (
                    "cash-moves",
                    all.done(token, post, "/cash-moves", body).await?,
                )
            }
            "collect" => {
                // Money for no sale clears the oldest ones, and the rest stays for what comes next.
                let (path, body) = match of_id {
                    0 => {
                        // `seen::look` adds up what is owed in all shops.
                        let owed = all.db.query(
                            &format!(
                                "SELECT COALESCE(SUM(total_cents - paid_cents - credited_cents), 0)::BIGINT
                                 FROM sales WHERE customer_id = {} AND shop_id = {shop}",
                                self.customer
                            ),
                            |row| row.get::<_, i64>(0),
                        )[0];
                        (
                            format!("/customers/{}/receipts", self.customer),
                            json!({ "amount_cents": amount, "keep_rest": true,
                                    "seen_due_cents": owed }),
                        )
                    }
                    _ => (
                        format!("/sales/{of_id}/receipts"),
                        json!({ "amount_cents": amount }),
                    ),
                };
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
        if made["id"].is_null() && !kind.is_empty() {
            // The answer to a payment has only its number.
            let newest = format!("SELECT max(id) FROM {}", kind.replace('-', "_"));
            made["id"] = json!(all.db.query(&newest, |row| row.get::<_, i64>(0))[0]);
        }
        if let Some(name) = step["as"].as_str() {
            self.made.insert(name.to_owned(), (kind, made));
        }
        Ok(())
    }

    /// Goods, money, debts and the profit of each day, for each shop, as the reports have them.
    async fn books(&self, all: &mut Shops) -> Result<Value, String> {
        let owner = all.owner.clone();
        // The rows of one shop, added up.
        let of = |report: &Value, shop: i64, field: &str| -> i64 {
            let rows = report.as_array().or_else(|| report["shops"].as_array());
            let rows = rows.unwrap().iter().filter(|row| row["shop_id"] == shop);
            rows.map(|row| number(row, field)).sum()
        };
        let mut days = Vec::new();
        for day in 0..=self.nights {
            let date = all.db.query(
                &format!(
                    "SELECT ((now() AT TIME ZONE 'Asia/Yangon')::DATE - {})::TEXT",
                    self.nights - day
                ),
                |row| row.get::<_, String>(0),
            );
            let path = format!("/reports/profit?from={0}&to={0}", date[0]);
            days.push(all.done(&owner, "GET", &path, Value::Null).await?);
        }
        let mut read = async |path: &str| all.done(&owner, "GET", path, Value::Null).await;
        let report = read("/reports/profit?from=2000-01-01").await?;
        let (owed, ahead) = (read("/reports/debts").await?, read("/reports/ahead").await?);
        let owing = read("/reports/supplier-debts").await?;
        let moves = read("/cash-moves?from=2000-01-01&limit=1000").await?;
        // What the owner put into the drawer, less what the owner took out.
        let moved = |shop: i64| -> i64 {
            let rows = moves.as_array().unwrap().iter();
            rows.filter(|row| row["voided"] == false)
                .map(|row| {
                    let there = |field: &str| i64::from(row[field] == shop);
                    (there("to_shop_id") - there("from_shop_id")) * number(row, "amount_cents")
                })
                .sum()
        };
        let (mut goods, mut money, mut customers, mut suppliers, mut profit) =
            (Map::new(), Map::new(), Map::new(), Map::new(), Map::new());
        for (letter, (shop, _)) in &self.shops {
            let shop = *shop;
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
            let sum = |field: &str| of(&report, shop, field);
            let drawer = sum("net_received_cents") - sum("paid_to_suppliers_cents")
                + sum("received_from_suppliers_cents")
                - sum("freight_paid_cents")
                - sum("expenses_cents")
                + moved(shop);
            money.insert(letter.clone(), json!(drawer));
            let owes = of(&owed, shop, "due_cents") - of(&ahead, shop, "ahead_cents");
            customers.insert(letter.clone(), json!(owes));
            let owes = of(&owing, shop, "due_cents") - of(&owing, shop, "open_cents");
            suppliers.insert(letter.clone(), json!(owes));
            for (day, report) in days.iter().enumerate() {
                let earned = of(report, shop, "net_profit_cents");
                profit.insert(format!("{letter} {day}"), json!(earned));
            }
        }
        Ok(
            json!({ "goods": goods, "money": money, "customers": customers, "suppliers": suppliers,
                   "profit": profit }),
        )
    }
}

/// Where the two books differ by more than `rounding`. What one of them leaves out is nothing.
fn apart(what: &str, right: &Value, ours: &Value, rounding: i64, out: &mut Vec<String>) {
    let empty = Map::new();
    let (right, ours) = (
        right.as_object().unwrap_or(&empty),
        ours.as_object().unwrap_or(&empty),
    );
    let names: BTreeSet<&String> = right.keys().chain(ours.keys()).collect();
    for name in names {
        let read = |from: &Map<String, Value>| from.get(name).map_or(0, |n| n.as_i64().unwrap());
        let (right, ours) = (read(right), read(ours));
        if (right - ours).abs() > rounding {
            out.push(format!("{what} {name}: should be {right}, is {ours}"));
        }
    }
}

/// One side of `goods`: 0 for the pieces, 1 for what they cost.
fn side(goods: &Value, side: usize) -> Value {
    let goods = goods.as_object().unwrap().iter();
    goods
        .map(|(name, held)| (name.clone(), held[side].clone()))
        .collect()
}

/// The profit of each shop without its days.
fn without_days(profit: &Value) -> Value {
    let mut all: BTreeMap<String, i64> = BTreeMap::new();
    for (name, much) in profit.as_object().unwrap() {
        *all.entry(name[..1].to_owned()).or_default() += much.as_i64().unwrap();
    }
    json!(all)
}

/// What is wrong with our books of this case.
fn differences(case: &Value, ours: &Value) -> Vec<String> {
    let mut right = case["judge"].as_object().unwrap().clone();
    // `ours` is what we do on purpose, and `why` has the reason. What the makers of the standard
    // print counts more than either program.
    for more in ["ours", "published"] {
        right.extend(case[more].as_object().cloned().into_iter().flatten());
    }
    for what in ["goods", "money", "customers", "suppliers", "profit"] {
        assert!(right.contains_key(what), "{what} is missing in {case}");
    }
    let left_out = |what: &str| {
        let list = case["not_compared"].as_array();
        list.is_some_and(|list| list.iter().any(|one| one == what))
    };
    let random = text(case, "name").starts_with("random");
    assert!(random || case["not_compared"].is_null(), "{case}");
    let rounding = if random { ROUNDING } else { 0 };
    let mut out = Vec::new();
    for what in ["money", "customers", "suppliers"] {
        apart(what, &right[what], &ours[what], 0, &mut out);
    }
    let (goods, held) = (&right["goods"], &ours["goods"]);
    apart("pieces", &side(goods, 0), &side(held, 0), 0, &mut out);
    if left_out("costs") {
        return out;
    }
    apart("goods", &side(goods, 1), &side(held, 1), rounding, &mut out);
    let (profit, earned) = (&right["profit"], &ours["profit"]);
    if left_out("days") {
        let (profit, earned) = (without_days(profit), without_days(earned));
        apart("profit", &profit, &earned, rounding, &mut out);
    } else {
        apart("profit", profit, earned, rounding, &mut out);
    }
    out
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
    assert_eq!(cases.len(), STORIES, "stories are missing");
    let only = std::env::var("JUDGE_CASE").unwrap_or_default();
    let asked = |case: &Value| text(case, "name").contains(&only);
    assert!(cases.iter().any(asked), "no story is called {only}");
    let mut all = Shops::open().await;
    let mut wrong = Vec::new();
    for (number, case) in cases.iter().enumerate() {
        if number % parts != part || !asked(case) {
            continue;
        }
        let found = match books_of(&mut all, number, case).await {
            Ok(books) => differences(case, &books),
            Err(why) => vec![why],
        };
        if !found.is_empty() {
            let found = found.join("\n  ");
            wrong.push(format!("{} {}\n  {found}", case["name"], case["steps"]));
        }
    }
    let wrong_ones = wrong.len();
    assert!(wrong.is_empty(), "{wrong_ones}:\n{}", wrong.join("\n"));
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
