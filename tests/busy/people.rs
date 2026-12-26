//! Who works in the shops, and what they do all day.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::books::{Books, Deed, Goods, NewPrice, list, number, refund, share, text};
use crate::client::{Answer, Clock, Line, Request};
use crate::dice::Dice;
use crate::{Settings, address};

pub struct World {
    pub settings: Settings,
    pub port: u16,
    pub prefix: String,
    pub first_day: String,
    pub clock: Clock,
    pub books: Books,
    pub goods: Goods,
    pub shops: Vec<Shop>,
    /// Products that can be bought and sold, the popular ones first.
    pub products: Vec<(i64, String, i64)>,
    pub customers: Mutex<Vec<i64>>,
    /// What was added to a customer's address.
    pub edits: Mutex<BTreeMap<i64, Vec<String>>>,
    pub suppliers: Vec<i64>,

    pub photo: Vec<u8>,
    /// Closed while the figures are compared: whoever wants to save something waits.
    pub gate: RwLock<()>,
    pub evening: AtomicBool,
    pub over: AtomicBool,
    pub saved: AtomicU64,
    /// Requests that other people sent, for whoever does things wrong.
    pub overheard: Mutex<Vec<(usize, String, Value, Value)>>,
}

pub struct Shop {
    pub id: i64,
    pub wholesale: bool,
    pub badges: Vec<(i64, String)>,
    /// What colleagues did lately, so that several people work on the same things.
    pub sales: Mutex<Vec<i64>>,
    pub purchases: Mutex<Vec<i64>>,
    /// Numbers of the money that was collected later.
    pub receipts: Mutex<Vec<String>>,
}

impl Shop {
    pub fn new(id: i64, wholesale: bool, badges: Vec<(i64, String)>) -> Self {
        Self {
            id,
            wholesale,
            badges,
            sales: Mutex::default(),
            purchases: Mutex::default(),
            receipts: Mutex::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Till,
    Stockkeeper,
    Buyer,
    Packer,
    Door,
    Manager,
    Offline,
    /// Presses everything twice, from old windows and with nonsense in it.
    Troublemaker,
    Owner,
}

pub struct Person<'a> {
    pub world: &'a World,
    pub name: String,
    pub role: Role,
    pub shop: usize,
    pub dice: Dice,
    pub line: Line,
    pub token: String,
}

const PASSWORD: &str = "long-password";
pub const WORDS: [&str; 12] = [
    "red", "blue", "pen", "book", "cup", "grade", "soap", "paper", "bag", "gel", "smal", "ruler",
];

impl<'a> Person<'a> {
    pub fn new(world: &'a World, name: String, role: Role, shop: usize, seed: u64) -> Self {
        let line = Line::new(address(world.port));
        let token = String::new();
        let dice = Dice::new(seed);
        Self {
            world,
            name,
            role,
            shop,
            dice,
            line,
            token,
        }
    }

    fn here(&self) -> &'a Shop {
        &self.world.shops[self.shop]
    }

    fn key(&mut self) -> String {
        format!("busy-{:016x}{:016x}", self.dice.next(), self.dice.next())
    }

    // -------------------------------------------------------------- asking

    /// Asks until there is an answer. A key makes that safe.
    pub fn request(&mut self, method: &str, path: &str, body: &Value, key: &str) -> Answer {
        let bytes = if body.is_null() && method != "PUT" {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        };
        let token = self.token.clone();
        let request = Request {
            method,
            path,
            token: &token,
            key,
            content: "application/json",
            body: &bytes,
        };
        self.insist(&request)
    }

    fn insist(&mut self, request: &Request) -> Answer {
        let began = Instant::now();
        loop {
            let asked = Instant::now();
            let answer = self.line.ask(request);
            let clock = &self.world.clock;
            clock.note(request.method, request.path, asked, answer.as_ref());
            match answer {
                Some(answer) if answer.status < 500 => {
                    if answer.status == 401 && self.role != Role::Troublemaker {
                        self.world
                            .books
                            .complain(format!("{} was signed out", self.name));
                    }
                    // Else a request with a mistake in it would never test anything, quietly.
                    if answer.code() == "invalid_request" && self.role != Role::Troublemaker {
                        let (method, path) = (request.method, request.path);
                        let body = String::from_utf8_lossy(request.body);
                        let body: String = body.chars().take(400).collect();
                        let what = format!("{method} {path} is not a request: {body}");
                        self.world.books.complain(what);
                    }
                    return answer;
                }
                other => {
                    if let Some(answer) = other.filter(|answer| answer.code() == "internal") {
                        let (method, path) = (request.method, request.path);
                        let body = String::from_utf8_lossy(request.body);
                        let body: String = body.chars().take(400).collect();
                        let what = format!("{method} {path} {body}: {answer:?}");
                        self.world.books.complain(what);
                        return answer;
                    }
                    assert!(
                        began.elapsed() < Duration::from_secs(120),
                        "no answer to {} {}",
                        request.method,
                        request.path
                    );
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    pub fn get(&mut self, path: &str) -> Value {
        let answer = self.request("GET", path, &Value::Null, "");
        if answer.worked() {
            answer.body
        } else {
            Value::Null
        }
    }

    /// Saves something and writes it into the second set of books. Now and then the answer gets
    /// lost, or the button is pressed twice.
    pub fn save(&mut self, path: &str, body: &Value, known: Value) -> Answer {
        let key = self.key();
        self.save_as(path, body, known, &key)
    }

    fn save_as(&mut self, path: &str, body: &Value, known: Value, key: &str) -> Answer {
        let world = self.world;
        let _open = world.gate.read().unwrap();
        let token = self.token.clone();
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        };
        let request = Request {
            method: "POST",
            path,
            token: &token,
            key,
            content: "application/json",
            body: &bytes,
        };
        let percent = world.settings.lost;
        let mut sent_twice = true;
        let mut answer = if self.dice.chance(percent) {
            let after = Duration::from_micros(self.dice.below(6_000));
            self.line.send_and_leave(&request, after);
            self.insist(&request)
        } else if self.dice.chance(percent) {
            let mut other = Line::new(address(world.port));
            let (answer, second) = thread::scope(|scope| {
                let second = scope.spawn(|| other.ask(&request));
                let answer = self.insist(&request);
                (answer, second.join().unwrap())
            });
            match second {
                Some(second) if second.worked() && !answer.worked() => second,
                Some(second) if second.worked() && second != answer && path != "/cash-counts" => {
                    let what = format!("{path} pressed twice gave {answer:?} and {second:?}");
                    world.books.complain(what);
                    answer
                }
                _ => answer,
            }
        } else {
            sent_twice = false;
            self.insist(&request)
        };
        // One of the two can be refused and the other one accepted a moment later, when the
        // goods or the money are there. Asking again tells.
        if sent_twice && !answer.worked() {
            answer = self.insist(&request);
        }
        if answer.worked() {
            world.saved.fetch_add(1, Ordering::Relaxed);
            world.books.write(Deed {
                shop: self.here().id,
                path: path.to_owned(),
                body: body.clone(),
                answer: answer.body.clone(),
                known: known.clone(),
            });
        }
        if self.role != Role::Troublemaker {
            let mut heard = world.overheard.lock().unwrap();
            if heard.len() < 300 {
                heard.push((self.shop, path.to_owned(), body.clone(), known));
            } else {
                let at = self.dice.pick(300);
                heard[at] = (self.shop, path.to_owned(), body.clone(), known);
            }
        }
        answer
    }

    pub fn sign_in(&mut self) {
        let shop = match self.role {
            Role::Owner if self.name.ends_with("no-shop") => Value::Null,
            _ => json!(self.here().id),
        };
        self.sign_in_to(&shop);
    }

    pub fn sign_in_to(&mut self, shop: &Value) {
        let name = match self.role {
            Role::Owner => &self.world.settings.owner,
            _ => &self.name,
        };
        let password = match self.role {
            Role::Owner => &self.world.settings.password,
            _ => PASSWORD,
        };
        let body = json!({ "username": name, "password": password, "shop_id": shop });
        self.token = String::new();
        loop {
            let answer = self.request("POST", "/login", &body, "");
            if answer.worked() {
                self.token = text(&answer.body, "token");
                break;
            }
            assert!(answer.status == 429 || answer.status >= 500, "{answer:?}");
            thread::sleep(Duration::from_millis(200));
        }
        self.get("/me");
        self.get("/shops");
    }

    // -------------------------------------------------------------- the day

    pub fn work(&mut self) {
        self.sign_in();
        if self.role == Role::Door {
            self.everyone_comes();
        }
        let mut pass = Value::Null;
        while !self.world.over.load(Ordering::Relaxed) {
            let evening = self.world.evening.load(Ordering::Relaxed);
            match self.role {
                Role::Till => self.serve_a_customer(),
                Role::Stockkeeper => self.keep_stock(),
                Role::Buyer => self.buy(),
                Role::Packer => self.pack(),
                Role::Door => self.watch_the_door(evening),
                Role::Manager => self.manage(evening),
                Role::Offline => self.sell_offline(&mut pass),
                Role::Troublemaker => self.make_trouble(),
                Role::Owner => self.own(),
            }
            let pace = self.world.settings.pace;
            if pace > 0 {
                thread::sleep(Duration::from_millis(self.dice.below(2 * pace)));
            }
        }
    }

    fn serve_a_customer(&mut self) {
        match self.dice.below(100) {
            0..58 => {
                self.sell(None, None);
            }
            58..66 => self.look_something_up(),
            66..74 => self.take_back(),
            74..76 => self.take_back_without_voucher(),
            76..83 => self.collect(),
            83..87 => self.park(),
            87..90 => self.new_customer(),
            90..95 => {
                self.get("/sales");
                if let Some(sale) = self.recent_sale() {
                    self.get(&format!("/sales/{sale}"));
                }
            }
            95 => self.spend(),
            96 => self.correct_customer(),
            97..99 => {
                self.get("/copy");
            }
            _ => self.sell_with_photo(),
        }
    }

    fn a_customer(&mut self) -> i64 {
        let customers = self.world.customers.lock().unwrap();
        let at = self.dice.popular(customers.len());
        customers[at]
    }

    fn recent_sale(&mut self) -> Option<i64> {
        let sales = self.here().sales.lock().unwrap();
        (!sales.is_empty()).then(|| sales[self.dice.pick(sales.len())])
    }

    /// Finds some goods the way people do: scanning, typing a word, or from a list.
    fn find_goods(&mut self, wanted: usize) -> Vec<Value> {
        let mut found = Vec::new();
        if wanted > 8 || self.dice.chance(30) {
            let ids: Vec<String> = (0..wanted)
                .map(|_| self.dice.popular(self.world.products.len()))
                .map(|at| self.world.products[at].0.to_string())
                .collect();
            let shown = self.get(&format!("/products?ids={}&stock=all", ids.join(",")));
            found.extend(shown.as_array().cloned().unwrap_or_default());
        } else {
            for _ in 0..wanted {
                if self.dice.chance(15) {
                    let word = WORDS[self.dice.pick(WORDS.len())];
                    self.get(&format!("/products?q={word}"));
                }
                let at = self.dice.popular(self.world.products.len());
                let (id, code, _) = &self.world.products[at];
                let shown = self.get(&format!("/products?q={code}"));
                // One that is off sale is not found, but others with a similar code are.
                let shown = shown.as_array().cloned().unwrap_or_default();
                found.extend(shown.into_iter().find(|one| number(one, "id") == *id));
            }
        }
        found.retain(|product| !product["prices"]["1"].is_null());
        found.dedup_by_key(|product| number(product, "id"));
        found
    }

    /// Returns the sale's number when it was saved.
    fn sell(&mut self, extra: Option<(&str, i64)>, customer: Option<i64>) -> Option<i64> {
        let wholesale = self.here().wholesale;
        let wanted = match (wholesale, self.dice.below(100)) {
            (_, 0..2) => 60,
            (true, _) => 2 + self.dice.pick(20),
            (false, _) => 1 + self.dice.pick(5),
        };
        let mut goods = self.find_goods(wanted);
        let named = customer.is_some() || self.dice.chance(if wholesale { 70 } else { 15 });
        let customer = customer.or_else(|| named.then(|| self.a_customer()));
        let level = if wholesale { 2 } else { 1 };
        // Someone may change a price meanwhile, or take the last one.
        for _ in 0..4 {
            if goods.is_empty() {
                return None;
            }
            let (mut lines, mut prices, mut amounts) = (Vec::new(), Vec::new(), Vec::new());
            for product in &goods {
                let qty = 1 + self.dice.small(if wholesale { 30 } else { 5 });
                let price = number(&product["prices"], &level.to_string());
                let mut line = json!({ "product_id": product["id"], "qty": qty });
                let mut amount = qty * price;
                if self.dice.chance(3) {
                    line["foc"] = json!(true);
                    amount = 0;
                } else if self.dice.chance(5) {
                    let off = amount / 1_000 * 50;
                    line["discount_cents"] = json!(off);
                    amount -= off;
                }
                lines.push(line);
                prices.push(price);
                amounts.push(amount);
            }
            let subtotal: i64 = amounts.iter().sum();
            let odd = if self.dice.chance(20) { 1 } else { 100 };
            let discount = match self.dice.below(10) {
                0 => subtotal / 20 / odd * odd,
                _ => 0,
            };
            let total = subtotal - discount;
            let owed = match self.dice.below(100) {
                0..20 if customer.is_some() => total,
                20..30 if customer.is_some() => total / 3,
                _ => 0,
            };
            let mut body = json!({ "customer_id": customer, "price_level": level, "lines": lines,
                                   "discount_cents": discount, "due_cents": owed });
            let paid = total - owed;
            if paid > 1 && self.dice.chance(25) {
                let part = if self.dice.chance(50) { paid } else { paid / 2 };
                let mut payments =
                    vec![json!({ "method_id": self.world.goods.wallet, "amount_cents": part })];
                if part < paid {
                    let cash =
                        json!({ "method_id": self.world.goods.cash, "amount_cents": paid - part });
                    payments.push(cash);
                }
                body["payments"] = json!(payments);
            } else {
                body["paid_cents"] = json!(paid);
            }
            if let Some((field, id)) = extra {
                match field {
                    "photo" => body["photos"] = json!([id]),
                    _ => body[field] = json!(id),
                }
            }
            let answer = self.save("/sales", &body, Value::Null);
            if answer.worked() {
                let id = number(&answer.body, "id");
                if number(&answer.body, "total_cents") != total {
                    let what = format!("sale {id} costs {}, not {total}: {body}", answer.body);
                    self.world.books.complain(what);
                }
                self.check_shares(id, &body, &prices);
                let mut sales = self.here().sales.lock().unwrap();
                if sales.len() > 40 {
                    sales.remove(0);
                }
                sales.push(id);
                return Some(id);
            }
            match answer.code() {
                "not_enough_stock" => {
                    let gone = number(&answer.body["detail"], "product_id");
                    let before = goods.len();
                    goods.retain(|p| number(p, "id") != gone && number(&p["base"], "id") != gone);
                    if goods.len() == before {
                        return None;
                    }
                }
                "total_changed" | "price_missing" | "product_off_sale" => {
                    let ids: Vec<String> = goods.iter().map(|p| p["id"].to_string()).collect();
                    let shown = self.get(&format!("/products?ids={}", ids.join(",")));
                    goods = shown.as_array().cloned().unwrap_or_default();
                }
                "discount_too_large" | "already_sold" | "parked_gone" => return None,
                _ => {
                    self.unexpected("/sales", &body, &answer);
                    return None;
                }
            }
        }
        None
    }

    /// Now and then somebody looks whether the discount was shared as the guide says.
    fn check_shares(&mut self, sale: i64, body: &Value, prices: &[i64]) {
        let discount = number(body, "discount_cents");
        if discount == 0 {
            return;
        }
        let shown = self.get(&format!("/sales/{sale}"));
        let (sent, lines) = (list(body, "lines"), list(&shown, "lines"));
        let mut right = sent.len() == lines.len();
        // Prices can change just before the sale so that the total stays what was expected. Then
        // the sale is saved, and a line costs something else than the till thought.
        let mut amounts = Vec::new();
        for ((sent, line), seen) in sent.iter().zip(lines).zip(prices) {
            let price = number(line, "unit_price_cents");
            if price != *seen {
                let new = NewPrice {
                    sale,
                    product: number(sent, "product_id"),
                    level: number(body, "price_level"),
                    price,
                };
                self.world.books.new_prices.lock().unwrap().push(new);
            }
            let amount = match sent["foc"] == true {
                true => 0,
                false => number(sent, "qty") * price - number(sent, "discount_cents"),
            };
            right &= ["product_id", "qty", "discount_cents"]
                .iter()
                .all(|field| number(sent, field) == number(line, field));
            right &= (sent["foc"] == true) == (line["foc"] == true);
            right &= number(line, "amount_cents") == amount;
            amounts.push(amount);
        }
        let got: Vec<i64> = lines
            .iter()
            .map(|line| number(line, "voucher_discount_cents"))
            .collect();
        if !right || got != share(discount, &amounts) {
            let what = format!(
                "sale {sale}: {discount} over {amounts:?} became {got:?}, {body} became {lines:?}"
            );
            self.world.books.complain(what);
        }
    }

    /// An honest request that was refused for a reason nobody at the counter could understand.
    fn unexpected(&self, path: &str, body: &Value, answer: &Answer) {
        let (status, code) = (answer.status, answer.code());
        let fine = [
            "changed_since",
            "due_changed",
            "returned_changed",
            "refund_changed",
            "stock_changed",
            "moved_since",
            "already_voided",
            "too_many_lookups",
            "not_enough_stock",
            "forbidden",
            "product_off_sale",
        ];
        if self.role != Role::Troublemaker && !fine.contains(&code) {
            let body: String = body.to_string().chars().take(600).collect();
            let mut odd = self.world.books.odd.lock().unwrap();
            let count = odd
                .entry(format!("{path} {status} {code}"))
                .or_insert((0, String::new()));
            count.0 += 1;
            count.1 = format!("{body} -> {}", answer.body);
        }
    }

    fn look_something_up(&mut self) {
        let at = self.dice.popular(self.world.products.len());
        let (id, code, _) = &self.world.products[at];
        match self.dice.below(6) {
            0 => {
                let half: String = code.chars().take(5).collect();
                self.get(&format!("/products?q={half}"));
            }
            1 => {
                self.get(&format!("/products/{id}/stock"));
            }
            2 => {
                self.get(&format!("/products/{id}/recent-sales"));
            }
            3 => {
                let (a, b) = (self.dice.pick(WORDS.len()), self.dice.pick(WORDS.len()));
                self.get(&format!("/products?q={}%20{}", WORDS[a], WORDS[b]));
            }
            4 => {
                self.get("/parties/customers?q=customer%201");
            }
            _ => {
                let customer = self.a_customer();
                self.get(&format!("/customers/{customer}/products/{id}"));
            }
        }
    }

    fn take_back(&mut self) {
        let Some(sale) = self.recent_sale() else {
            return;
        };
        let shown = self.get(&format!("/sales/{sale}"));
        let mut left: Vec<&Value> = list(&shown, "lines")
            .iter()
            .filter(|line| number(line, "qty") > number(line, "returned_qty"))
            .collect();
        if left.is_empty() {
            return;
        }
        while left.len() > 1 && self.dice.chance(60) {
            left.remove(self.dice.pick(left.len()));
        }
        let mut worth = 0;
        let mut lines = Vec::new();
        for line in left {
            let (sold, before) = (number(line, "qty"), number(line, "returned_qty"));
            let qty = 1 + self.dice.small(sold - before);
            worth += refund(
                number(line, "amount_cents") - number(line, "voucher_discount_cents"),
                sold,
                before,
                qty,
            );
            let mut back = json!({ "sale_line_id": line["id"], "qty": qty,
                                   "seen_returned_qty": before });
            if self.dice.chance(10) {
                back["broken"] = json!(true);
            }
            lines.push(back);
        }
        let mut body = json!({ "sale_id": sale, "lines": lines });
        if let Some(customer) = shown["customer_id"].as_i64()
            && self.dice.chance(50)
        {
            let due = self.get(&format!("/customers/{customer}/due"));
            body["seen_refund_cents"] = json!((worth - number(&due, "due_cents")).max(0));
        }
        let answer = self.save("/returns", &body, Value::Null);
        if !answer.worked() {
            self.unexpected("/returns", &body, &answer);
        } else if self.dice.chance(20) {
            self.get(&format!("/returns/{}", number(&answer.body, "id")));
        }
    }

    fn take_back_without_voucher(&mut self) {
        let goods = self.find_goods(1);
        let Some(product) = goods.first() else {
            return;
        };
        let qty = 1 + self.dice.small(3);
        let mut body = json!({ "lines": [{ "product_id": product["id"], "qty": qty,
                                           "unit_price_cents": product["prices"]["1"] }] });
        if self.dice.chance(60) {
            body["customer_id"] = json!(self.a_customer());
        }
        let answer = self.save("/returns", &body, Value::Null);
        let fine = ["cost_unknown", "price_not_allowed"];
        if !answer.worked() && !fine.contains(&answer.code()) {
            self.unexpected("/returns", &body, &answer);
        }
    }

    fn collect(&mut self) {
        let customer = self.a_customer();
        let shown = self.get(&format!("/customers/{customer}/unpaid"));
        let unpaid = list(&json!({ "l": shown }), "l").to_vec();
        if unpaid.is_empty() {
            return;
        }
        let one = self.dice.chance(40);
        let sale = &unpaid[self.dice.pick(unpaid.len())];
        let due = if one {
            number(sale, "due_cents")
        } else {
            unpaid.iter().map(|sale| number(sale, "due_cents")).sum()
        };
        let amount = if self.dice.chance(50) {
            due
        } else {
            (due / 2).max(1)
        };
        let method = match self.dice.chance(40) {
            true => self.world.goods.wallet,
            false => self.world.goods.cash,
        };
        let body = json!({ "amount_cents": amount, "seen_due_cents": due, "method_id": method });
        let path = if one {
            format!("/sales/{}/receipts", sale["id"])
        } else {
            format!("/customers/{customer}/receipts")
        };
        let answer = self.save(&path, &body, Value::Null);
        if answer.worked() {
            let mut receipts = self.here().receipts.lock().unwrap();
            receipts.push(text(&answer.body, "number"));
        } else {
            self.unexpected("/receipts", &body, &answer);
        }
    }

    fn park(&mut self) {
        let body = json!({ "kind": "sale", "body": { "lines": [{ "product_id": 1, "qty": 2 }] } });
        let answer = self.save("/parked", &body, Value::Null);
        let mine = self.get("/parked?kind=sale");
        let mine = list(&json!({ "l": mine }), "l").to_vec();
        if let Some(old) = mine.last() {
            let id = number(old, "id");
            match self.dice.below(4) {
                0 => {
                    let body = json!({ "body": { "lines": [] }, "version": old["version"] });
                    self.request("PUT", &format!("/parked/{id}"), &body, "");
                }
                1 => {
                    self.request("DELETE", &format!("/parked/{id}"), &Value::Null, "");
                }
                _ => {
                    self.sell(Some(("parked_id", id)), None);
                }
            }
        } else if !answer.worked() {
            self.unexpected("/parked", &body, &answer);
        }
    }

    fn new_customer(&mut self) {
        let phone = format!("09{:09}", self.dice.below(1_000_000_000));
        let body = json!({ "name": format!("Customer {phone}"), "phone": phone });
        let answer = self.request("POST", "/parties/customers", &body, "");
        if answer.worked() {
            let mut customers = self.world.customers.lock().unwrap();
            customers.push(number(&answer.body, "id"));
        } else {
            self.unexpected("/parties/customers", &body, &answer);
        }
    }

    /// Several people correct the same few customers, and none of it may get lost.
    fn correct_customer(&mut self) {
        let id = self.world.customers.lock().unwrap()[self.dice.pick(5)];
        let shown = self.get("/parties/customers?q=Regular");
        let rows = shown.as_array().cloned().unwrap_or_default();
        let Some(row) = rows.iter().find(|row| number(row, "id") == id) else {
            return;
        };
        let mut address = text(row, "address");
        address.truncate(400);
        let address = format!("{:06x} {address}", self.dice.below(1 << 24));
        let body = json!({ "name": row["name"], "phone": row["phone"], "address": address,
                           "version": row["version"] });
        let world = self.world;
        let _open = world.gate.read().unwrap();
        let answer = self.request("PUT", &format!("/parties/customers/{id}"), &body, "");
        if answer.worked() {
            let new = address.split(' ').next().unwrap_or_default().to_owned();
            world.edits.lock().unwrap().entry(id).or_default().push(new);
        } else {
            self.unexpected("/parties/customers/#", &body, &answer);
        }
    }
    fn spend(&mut self) {
        let what = ["Tea", "Rent", "Bus", "Bags"][self.dice.pick(4)];
        let method = match self.dice.below(3) {
            0 => json!(self.world.goods.box_method),
            1 => json!(self.world.goods.wallet),
            _ => Value::Null,
        };
        let amount = 100 * (1 + self.dice.small(500));
        let body = json!({ "category": what, "amount_cents": amount, "method_id": method });
        let answer = self.save("/expenses", &body, Value::Null);
        if !answer.worked() {
            self.unexpected("/expenses", &body, &answer);
        }
    }

    fn send_photo(&mut self) -> Option<i64> {
        let token = self.token.clone();
        let request = Request {
            method: "POST",
            path: "/photos",
            token: &token,
            key: "",
            content: "image/jpeg",
            body: &self.world.photo,
        };
        let answer = self.insist(&request);
        if !answer.worked() {
            self.unexpected("/photos", &Value::Null, &answer);
            return None;
        }
        Some(number(&answer.body, "id"))
    }

    fn sell_with_photo(&mut self) {
        if let Some(photo) = self.send_photo()
            && let Some(sale) = self.sell(Some(("photo", photo)), None)
        {
            let shown = self.get(&format!("/photos?for=sale&of={sale}"));
            if !shown.to_string().contains(&format!("\"id\":{photo}")) {
                let what = format!("sale {sale} lost its photo {photo}: {shown}");
                self.world.books.complain(what);
            }
            self.get(&format!("/photos/{photo}/small"));
        }
    }

    // -------------------------------------------------------------- stock

    fn keep_stock(&mut self) {
        match self.dice.below(10) {
            0..3 => self.send_goods(),
            3..6 => self.count_arrived(),
            6 => self.correct_sent(),
            7..9 => self.count_shelf(),
            _ => {
                let supplier = self.world.suppliers[self.dice.pick(self.world.suppliers.len())];
                let body = json!({ "supplier_id": supplier, "note": "van" });
                self.save("/arrivals", &body, Value::Null);
                self.get("/arrivals?open=true");
            }
        }
    }

    fn send_goods(&mut self) {
        let wanted = 1 + self.dice.pick(8);
        let goods = self.find_goods(wanted);
        let mut lines: Vec<Value> = Vec::new();
        let mut seen = Vec::new();
        for product in &goods {
            let base = product["base"]["id"]
                .as_i64()
                .unwrap_or(number(product, "id"));
            let here = number(product, "stock_here");
            if here > 0 && !seen.contains(&base) {
                seen.push(base);
                let qty = 1 + self.dice.small(here.min(10));
                lines.push(json!({ "product_id": product["id"], "qty": qty }));
            }
        }
        if lines.is_empty() {
            return;
        }
        let other = (self.shop + 1 + self.dice.pick(5)) % self.world.shops.len();
        let body = json!({ "to_shop_id": self.world.shops[other].id, "lines": lines });
        let answer = self.save("/transfers", &body, Value::Null);
        if !answer.worked() {
            self.unexpected("/transfers", &body, &answer);
        }
    }

    fn open_transfer(&mut self, side: &str) -> Option<Value> {
        let open = self.get("/transfers?open=true");
        let here = self.here().id;
        let ids: Vec<i64> = open
            .as_array()?
            .iter()
            .filter(|transfer| number(transfer, side) == here)
            .map(|transfer| number(transfer, "id"))
            .collect();
        if ids.is_empty() {
            return None;
        }
        let id = ids[self.dice.pick(ids.len())];
        let shown = self.get(&format!("/transfers/{id}"));
        (!shown.is_null()).then_some(shown)
    }

    fn count_arrived(&mut self) {
        let Some(transfer) = self.open_transfer("to_shop_id") else {
            return;
        };
        let lines: Vec<Value> = list(&transfer, "lines")
            .iter()
            .map(|line| {
                let sent = number(line, "sent_qty");
                let qty = match self.dice.below(20) {
                    0 => sent + 1,
                    1 => (sent - 1).max(0),
                    _ => sent,
                };
                json!({ "product_id": line["product_id"], "qty": qty })
            })
            .collect();
        let body = json!({ "lines": lines });
        let path = format!("/transfers/{}/count", transfer["id"]);
        let answer = self.save(&path, &body, Value::Null);
        if !answer.worked() && !["already_received", "count_missing"].contains(&answer.code()) {
            self.unexpected("/transfers/#/count", &body, &answer);
        }
    }

    fn correct_sent(&mut self) {
        let Some(transfer) = self.open_transfer("from_shop_id") else {
            return;
        };
        let lines = list(&transfer, "lines");
        if lines.is_empty() {
            return;
        }
        let line = &lines[self.dice.pick(lines.len())];
        let qty = (number(line, "sent_qty") + if self.dice.chance(50) { 1 } else { -1 }).max(0);
        let body = json!({ "lines": [{ "product_id": line["product_id"], "qty": qty }] });
        let path = format!("/transfers/{}/correct", transfer["id"]);
        let answer = self.save(&path, &body, Value::Null);
        if !answer.worked() && answer.code() != "already_received" {
            self.unexpected("/transfers/#/correct", &body, &answer);
        }
    }

    fn count_shelf(&mut self) {
        let at = self.dice.pick(self.world.products.len());
        let id = self.world.goods.base[&self.world.products[at].0].0;
        let shown = self.get(&format!("/products?counting=true&ids={id}"));
        let product = &shown[0];
        let here = number(product, "stock_here").max(0);
        let qty = match self.dice.below(6) {
            0 => here + 1,
            1 => (here - 1).max(0),
            _ => here,
        };
        let body = json!({ "lines": [{ "product_id": id, "qty": qty,
                                       "last_move": number(product, "last_move") }] });
        let answer = self.save("/stock-checks", &body, Value::Null);
        if !answer.worked() {
            self.unexpected("/stock-checks", &body, &answer);
        }
    }

    // -------------------------------------------------------------- buying

    fn buy(&mut self) {
        match self.dice.below(12) {
            0..5 => self.purchase(None),
            5 => self.replace_purchase(),
            6 => self.void_purchase(),
            7 | 8 => self.pay_supplier(),
            9 => self.send_back(),
            10 => self.take_money_back(),
            _ => {
                self.get("/purchases");
                self.get("/supplier-payments");
                let at = self.dice.popular(self.world.products.len());
                let id = self.world.products[at].0;
                self.get(&format!("/products/{id}/recent-purchases"));
            }
        }
    }

    fn purchase(&mut self, replaces: Option<&Value>) {
        let wanted = 1 + self.dice.pick(15);
        let goods = self.find_goods(wanted);
        let (mut lines, mut value) = (Vec::new(), 0);
        for product in &goods {
            let price = number(&product["prices"], "1") * 3 / 5
                * number(product, "units_per_purchase_unit").max(1);
            let qty = 1 + self.dice.small(40);
            let mut line = json!({ "product_id": product["id"], "qty": qty,
                                   "unit_price_cents": price });
            if self.dice.chance(5) {
                line["foc"] = json!(true);
            } else {
                value += qty * price;
            }
            if self.dice.chance(8) && product["base"].is_null() {
                let old = number(&product["prices"], "1");
                let new = old + 100 * (self.dice.small(5) - 2);
                line["new_prices"] = json!({ "1": new.max(500) });
            }
            lines.push(line);
        }
        if lines.is_empty() {
            return;
        }
        let supplier = self.world.suppliers[self.dice.pick(self.world.suppliers.len())];
        let discount = if self.dice.chance(15) { value / 50 } else { 0 };
        value -= discount;
        let mut body = json!({ "supplier_id": supplier, "lines": lines, "discount_cents": discount,
                               "freight_cents": self.dice.small(90_000) });
        body["paid_cents"] = json!(match self.dice.below(4) {
            _ if replaces.is_some() => value,
            0 | 1 => value,
            2 => 0,
            _ => value / 3,
        });
        if let Some(old) = replaces {
            body["replaces_id"] = old["id"].clone();
            body["reason"] = json!("typed wrong");
        }
        if self.dice.chance(40) {
            let shown = self.request("POST", "/purchases/preview", &body, "");
            if shown.worked() && number(&shown.body, "goods_cents") != value {
                let what = format!("preview {} is not {value}: {body}", shown.body);
                self.world.books.complain(what);
            }
        }
        let answer = self.save("/purchases", &body, Value::Null);
        if answer.worked() {
            let mut purchases = self.here().purchases.lock().unwrap();
            if purchases.len() > 20 {
                purchases.remove(0);
            }
            purchases.push(number(&answer.body, "id"));
        } else if replaces.is_none() {
            self.unexpected("/purchases", &body, &answer);
        }
    }

    fn a_purchase(&mut self) -> Option<Value> {
        let id = {
            let purchases = self.here().purchases.lock().unwrap();
            (!purchases.is_empty()).then(|| purchases[self.dice.pick(purchases.len())])?
        };
        let shown = self.get(&format!("/purchases/{id}"));
        (!shown.is_null() && shown["voided"] == false).then_some(shown)
    }

    fn replace_purchase(&mut self) {
        // Payments of their own stay with those that were bought on credit.
        if let Some(old) = self.a_purchase()
            && list(&old, "payments").len() == 1
            && number(&old, "due_cents") == 0
        {
            self.purchase(Some(&old));
        }
    }

    fn void_purchase(&mut self) {
        let Some(old) = self.a_purchase() else {
            return;
        };
        let body = json!({ "reason": "typed twice" });
        let known = json!({ "number": old["number"] });
        let answer = self.save(&format!("/purchases/{}/void", old["id"]), &body, known);
        let fine = ["purchase_has_returns", "goods_already_used"];
        if !answer.worked() && !fine.contains(&answer.code()) {
            self.unexpected("/purchases/#/void", &body, &answer);
        }
    }

    fn pay_supplier(&mut self) {
        let supplier = self.world.suppliers[self.dice.pick(self.world.suppliers.len())];
        let unpaid = self.get(&format!("/suppliers/{supplier}/unpaid"));
        let unpaid = list(&json!({ "l": unpaid }), "l").to_vec();
        if unpaid.is_empty() {
            return;
        }
        let purchase = &unpaid[self.dice.pick(unpaid.len())];
        let due = number(purchase, "due_cents");
        let amount = if self.dice.chance(60) {
            due
        } else {
            (due / 2).max(1)
        };
        let body = json!({ "amount_cents": amount, "seen_due_cents": due });
        let known = json!({ "supplier_id": supplier, "purchase": purchase["number"] });
        let path = format!("/purchases/{}/payments", purchase["id"]);
        let answer = self.save(&path, &body, known);
        if !answer.worked() {
            self.unexpected("/purchases/#/payments", &body, &answer);
        } else if self.dice.chance(15) {
            self.void_from_list("/supplier-payments", &text(&answer.body, "number"));
        }
    }

    /// Finds the voucher that was just saved and undoes it.
    fn void_from_list(&mut self, list_path: &str, wanted: &str) {
        let shown = self.get(list_path);
        let rows = shown.as_array().cloned().unwrap_or_default();
        let Some(row) = rows.iter().find(|row| row["number"] == wanted) else {
            return;
        };
        let body = json!({ "reason": "typed wrong" });
        let path = format!("{list_path}/{}/void", row["id"]);
        let answer = self.save(&path, &body, json!({ "number": wanted }));
        if !answer.worked() {
            self.unexpected(&format!("{list_path}/#/void"), &body, &answer);
        }
    }

    fn send_back(&mut self) {
        let mut body = if self.dice.chance(70) {
            let Some(bought) = self.a_purchase() else {
                return;
            };
            let lines = list(&bought, "lines");
            let line = &lines[self.dice.pick(lines.len())];
            let left = number(line, "stock_qty") - number(line, "returned_stock_qty");
            if left == 0 {
                return;
            }
            let qty = 1 + self.dice.small(left.min(6));
            json!({ "purchase_id": bought["id"], "lines": [{ "purchase_line_id": line["id"],
                    "qty": qty, "unit": "sale", "seen_returned_stock_qty": line["returned_stock_qty"] }] })
        } else {
            let goods = self.find_goods(1);
            let Some(product) = goods.first() else {
                return;
            };
            let supplier = self.world.suppliers[self.dice.pick(self.world.suppliers.len())];
            json!({ "supplier_id": supplier, "lines": [{ "product_id": product["id"], "qty": 1,
                    "unit": "sale", "unit_price_cents": number(&product["prices"], "1") / 2 }] })
        };
        if self.dice.chance(30) {
            body["received_cents"] = json!(100);
        }
        let answer = self.save("/purchase-returns", &body, Value::Null);
        let fine = ["received_more_than_due", "code_linked_since"];
        if !answer.worked() {
            if !fine.contains(&answer.code()) {
                self.unexpected("/purchase-returns", &body, &answer);
            }
        } else if self.dice.chance(15) {
            let path = format!("/purchase-returns/{}/void", number(&answer.body, "id"));
            let known = json!({ "number": answer.body["number"] });
            self.save(&path, &json!({ "reason": "typed wrong" }), known);
        }
    }

    fn take_money_back(&mut self) {
        let supplier = self.world.suppliers[self.dice.pick(self.world.suppliers.len())];
        let open = self.get(&format!("/suppliers/{supplier}/open-returns"));
        let Some(back) = open.get(0) else {
            return;
        };
        let due = number(back, "open_cents");
        let body = json!({ "amount_cents": (due / 2).max(1), "seen_open_cents": due });
        let known = json!({ "supplier_id": supplier, "of": back["number"] });
        let path = format!("/purchase-returns/{}/receive", back["id"]);
        let answer = self.save(&path, &body, known);
        if !answer.worked() {
            self.unexpected("/purchase-returns/#/receive", &body, &answer);
        }
    }

    // -------------------------------------------------------------- orders

    fn a_badge(&mut self) -> String {
        let badges = &self.here().badges;
        badges[self.dice.pick(badges.len())].1.clone()
    }

    /// Marks how far the goods of a sale are, and now and then that was a mistake.
    fn follow_goods(&mut self) {
        let Some(sale) = self.recent_sale() else {
            return;
        };
        let step = ["at_gate", "accepted", "arrived"][self.dice.pick(3)];
        let body = json!({ "step": step });
        let answer = self.save(&format!("/sales/{sale}/steps"), &body, Value::Null);
        if !answer.worked() {
            if answer.code() != "not_found" {
                self.unexpected("/sales/#/steps", &body, &answer);
            }
            return;
        }
        let mark = number(&answer.body, "id");
        if self.dice.chance(70) {
            return;
        }
        let path = format!("/sale-steps/{mark}/take-back");
        let answer = self.save(&path, &Value::Null, Value::Null);
        if !answer.worked() {
            self.unexpected("/sale-steps/#/take-back", &Value::Null, &answer);
            return;
        }
        let shown = self.get(&format!("/sales/{sale}"));
        if list(&shown, "steps")
            .iter()
            .any(|one| number(one, "id") == mark)
        {
            let what = format!("mark {mark} of sale {sale} was taken back and is still there");
            self.world.books.complain(what);
        }
    }
    fn pack(&mut self) {
        if self.dice.chance(25) {
            let wanted = 1 + self.dice.pick(10);
            let goods = self.find_goods(wanted);
            let lines: Vec<Value> = goods
                .iter()
                .map(|p| json!({ "product_id": p["id"], "qty": 1 + self.dice.small(10) }))
                .collect();
            let body = json!({ "customer_id": self.a_customer(), "lines": lines,
                               "note": "by phone", "urgent": self.dice.chance(10) });
            let answer = self.save("/orders", &body, Value::Null);
            if !answer.worked() {
                self.unexpected("/orders", &body, &answer);
            }
            return;
        }
        if self.dice.chance(15) {
            self.follow_goods();
            return;
        }
        let open = self.get("/orders?open=true");
        let open = open.as_array().cloned().unwrap_or_default();
        if open.is_empty() {
            return;
        }
        // The first ones are wanted most, so colleagues often take the same.
        let order = &open[self.dice.popular(open.len())];
        let (id, status) = (number(order, "id"), text(order, "status"));
        if self.dice.chance(5) {
            let mut body = json!({ "reason": "something is missing" });
            let step = if self.dice.chance(60) {
                body["status"] = json!(status);
                "back"
            } else {
                "cancel"
            };
            self.save(&format!("/orders/{id}/{step}"), &body, Value::Null);
            return;
        }
        if status != "packed" {
            let body = json!({ "status": status, "badge": self.a_badge() });
            if self
                .save(&format!("/orders/{id}/start"), &body, Value::Null)
                .worked()
            {
                self.get(&format!("/orders/{id}"));
                self.save(&format!("/orders/{id}/finish"), &body, Value::Null);
            }
        } else if list(order, "sales").is_empty() {
            self.sell(Some(("order_id", id)), order["customer_id"].as_i64());
        } else if self.dice.chance(30) {
            self.save(
                &format!("/orders/{id}/collected"),
                &Value::Null,
                Value::Null,
            );
        } else {
            let body = json!({ "order_ids": [id], "badge": self.a_badge() });
            let answer = self.save("/deliveries", &body, Value::Null);
            if answer.worked() {
                let delivery = format!("/deliveries/{}", number(&answer.body, "id"));
                if self.dice.chance(15) {
                    let body = json!({ "reason": "nobody there" });
                    self.save(&format!("{delivery}/cancel"), &body, Value::Null);
                    return;
                }
                let path = format!("{delivery}/deliver");
                let photos = json!({ "photos": ["photos/1.jpg"] });
                self.save(&path, &photos, Value::Null);
            }
        }
    }

    // -------------------------------------------------------------- people

    fn scan(&mut self, action: &str, badge: &str) -> Answer {
        self.request("POST", "/attendance/look", &json!({ "badge": badge }), "");
        let body = json!({ "action": action, "badge": badge });
        self.save("/attendance/scan", &body, Value::Null)
    }

    fn everyone_comes(&mut self) {
        for (_, badge) in &self.here().badges {
            let answer = self.scan("come", badge);
            let status = answer.body["status"].as_str().unwrap_or("").to_owned();
            if status != "came" && status != "already_here" {
                self.unexpected("/attendance/scan", &json!(badge), &answer);
            }
            thread::sleep(Duration::from_millis(self.world.settings.pace / 4));
        }
    }

    fn watch_the_door(&mut self, evening: bool) {
        self.get("/attendance/today");
        let badge = self.a_badge();
        let action = if evening { "leave" } else { "come" };
        self.scan(action, &badge);
        if self.dice.chance(10) {
            self.scan("come", "a card from somewhere else");
        }
    }

    fn manage(&mut self, evening: bool) {
        match self.dice.below(if evening { 5 } else { 12 }) {
            0 | 1 => {
                let day = self.get("/cash-day");
                if text(&day, "status") == "closed" {
                    return;
                }
                let body = json!({ "counted_cents": self.dice.small(1_000_000) });
                self.save("/cash-counts", &body, Value::Null);
            }
            2 | 3 => {
                let waiting = self.get("/attendance/waiting");
                if let Some(asked) = waiting.get(0) {
                    let path = format!("/attendance/{}/answer", asked["id"]);
                    self.save(&path, &json!({ "allow": true, "note": "" }), Value::Null);
                }
            }
            4 => {
                self.get("/reports/today");
                self.get("/reports/profit");
            }
            5 | 6 => self.move_cash(),
            7 => {
                self.spend();
                let shown = self.get("/expenses");
                if self.dice.chance(40)
                    && let Some(newest) = shown.get(0)
                    && newest["voided"] == false
                {
                    self.void_from_list("/expenses", &text(newest, "number"));
                }
            }
            8 | 9 => {
                let waiting = self.get("/broken");
                if let Some(broken) = waiting.get(0) {
                    let outcome = if self.dice.chance(50) {
                        "good"
                    } else {
                        "damaged"
                    };
                    let body = json!({ "qty": 1, "outcome": outcome });
                    let known = json!({ "product_id": broken["product_id"] });
                    let path = format!("/broken/{}/check", broken["id"]);
                    self.save(&path, &body, known);
                }
            }
            10 => {
                let shown = self.get("/receipts");
                if self.dice.chance(40) {
                    self.void_first_money(shown.as_array().map_or(&[], Vec::as_slice));
                    return;
                }
                let later = self.here().receipts.lock().unwrap().pop();
                if let Some(receipt) = later {
                    self.void_from_list("/receipts", &receipt);
                }
            }
            _ => {
                self.get("/photos/recent");
                self.get("/sales?q=customer");
            }
        }
    }

    /// The money that was written down with a customer's sale never came.
    fn void_first_money(&mut self, rows: &[Value]) {
        for row in rows.iter().filter(|row| row["voided"] == false) {
            let Some(sale) = row["sale_id"].as_i64() else {
                continue;
            };
            let shown = self.get(&format!("/sales/{sale}"));
            let mut known = row.clone();
            known["shop_id"] = json!(self.here().id);
            let first = list(&shown, "payments").first().cloned();
            let taken_with_it = first.is_some_and(|first| first["number"] == row["number"])
                && shown["old_debt"] == false
                && !self.world.books.gave(&text(row, "number"));
            if !taken_with_it || shown["customer_id"].is_null() || self.dice.chance(50) {
                continue;
            }
            let body = json!({ "reason": "never came" });
            let answer = self.save(&format!("/receipts/{}/void", row["id"]), &body, known);
            if !answer.worked() {
                self.unexpected("/receipts/#/void", &body, &answer);
            }
            return;
        }
    }
    fn move_cash(&mut self) {
        let amount = 100 * (1 + self.dice.small(5_000));
        let mut body = json!({ "direction": "out", "amount_cents": amount });
        match self.dice.below(4) {
            0 => {
                let other = (self.shop + 1 + self.dice.pick(5)) % self.world.shops.len();
                body["other_shop_id"] = json!(self.world.shops[other].id);
            }
            1 => body["box"] = json!(true),
            2 => body["direction"] = json!("in"),
            _ => {}
        }
        let answer = self.save("/cash-moves", &body, Value::Null);
        if !answer.worked() {
            self.unexpected("/cash-moves", &body, &answer);
        } else if self.dice.chance(20) {
            self.void_from_list("/cash-moves", &text(&answer.body, "number"));
        }
    }

    /// The till keeps selling while it cannot reach the server, and sends it all afterwards.
    fn sell_offline(&mut self, pass: &mut Value) {
        if pass.is_null() {
            let answer = self.request("POST", "/offline-pass", &Value::Null, "");
            if !answer.worked() {
                self.unexpected("/offline-pass", &Value::Null, &answer);
                return;
            }
            *pass = answer.body;
            pass["place"] = json!(0);
        }
        let session = self.token.clone();
        let mut waiting = Vec::new();
        for _ in 0..=self.dice.pick(6) {
            let wanted = 1 + self.dice.pick(4);
            let goods = self.find_goods(wanted);
            let (mut lines, mut total) = (Vec::new(), 0);
            for product in &goods {
                let (qty, price) = (1 + self.dice.small(4), number(&product["prices"], "1"));
                total += qty * price;
                lines.push(
                    json!({ "product_id": product["id"], "qty": qty, "price_level": 1,
                                   "unit_price_cents": price }),
                );
            }
            if lines.is_empty() {
                continue;
            }
            pass["place"] = json!(number(pass, "place") + 1);
            waiting.push(json!({ "place": pass["place"], "sold_at": pass["now"],
                                 "paid_cents": total, "lines": lines }));
        }
        self.token = text(pass, "token");
        for sale in waiting {
            let answer = self.save("/offline-sales", &sale, Value::Null);
            if !answer.worked() {
                self.unexpected("/offline-sales", &sale, &answer);
            }
        }
        self.token = session;
    }

    // -------------------------------------------------------------- the owner

    fn own(&mut self) {
        match self.dice.below(20) {
            16 => self.enter_old_debts(),
            17 => self.change_rights(),
            18 => self.edit_product(),
            19 => self.look_at_bank(),
            0 => {
                self.get("/reports/profit");
                self.get("/reports/debts");
                self.get("/reports/supplier-debts");
            }
            1 => {
                self.get("/reports/sales-profit");
            }
            2 => {
                let shop = self.dice.pick(self.world.shops.len());
                let id = self.world.shops[shop].id;
                self.get(&format!("/reports/today?shop_id={id}"));
                self.get(&format!("/sales?shop_id={id}"));
            }
            3 | 4 => self.settle(),
            5..8 => self.change_price(),
            8 => self.change_many_prices(),
            9..12 => self.answer_shelf(),
            12 => {
                self.get("/cash-days");
                self.get("/voids");
                self.get("/offline-sales?open=true");
                self.get("/offline-missing");
            }
            13 => {
                self.get("/stock-below-zero");
                self.get("/order-work");
            }
            14 => self.correct_many(),
            _ => {
                self.get("/copy");
                self.get("/price-list?q=pen");
                self.get("/attendance/summary");
            }
        }
    }

    /// Someone counted a whole shelf of a shop, and the owner enters all differences at once.
    fn correct_many(&mut self) {
        let shops = &self.world.shops;
        let shop = shops[self.dice.pick(shops.len())].id;
        let wanted = 2 + self.dice.pick(40);
        let mut held = BTreeSet::new();
        for _ in 0..wanted {
            let at = self.dice.pick(self.world.products.len());
            held.insert(self.world.goods.base[&self.world.products[at].0].0);
        }
        let ids: Vec<String> = held.iter().map(ToString::to_string).collect();
        let shown = self.get(&format!("/products?ids={}&stock=all", ids.join(",")));
        let mut lines = Vec::new();
        for product in shown.as_array().into_iter().flatten() {
            let rows = list(product, "stock").iter();
            let seen = rows.filter(|row| row["shop_id"] == shop);
            let seen: i64 = seen.map(|row| number(row, "qty")).sum();
            let found = seen < 5 || self.dice.chance(50);
            let mut line = json!({ "product_id": product["id"], "seen_qty": seen,
                                   "qty_change": if found { self.dice.small(9) } else { -self.dice.small(3) } });
            if line["qty_change"] == 0 {
                line["qty_change"] = json!(1);
            }
            if found && self.dice.chance(40) {
                line["unit_cost_cents"] = json!(1_000 + self.dice.small(90_000));
            }
            lines.push(line);
        }
        if lines.is_empty() {
            return;
        }
        let mut body =
            json!({ "shop_id": shop, "reason": "count", "note": "a shelf", "lines": lines });
        for _ in 0..6 {
            let answer = self.save("/stock-adjustments", &body, Value::Null);
            if answer.code() != "stock_changed" {
                if !answer.worked() && answer.code() != "cost_unknown" {
                    self.unexpected("/stock-adjustments", &body, &answer);
                }
                return;
            }
            // Only the ones that somebody sold meanwhile are looked at again.
            let changed = list(&answer.body["detail"], "lines").to_vec();
            if changed.is_empty() {
                let what = format!("a refused correction names no product: {answer:?}");
                self.world.books.complain(what);
                return;
            }
            for line in body["lines"].as_array_mut().unwrap() {
                let now = changed
                    .iter()
                    .find(|one| one["product_id"] == line["product_id"]);
                if let Some(now) = now {
                    line["seen_qty"] = now["seen_qty"].clone();
                }
            }
        }
    }
    fn settle(&mut self) {
        let open = self.get("/transfers?open=true");
        let rows = open.as_array().cloned().unwrap_or_default();
        let Some(row) = rows.iter().find(|row| row["status"] == "different") else {
            return;
        };
        let shown = self.get(&format!("/transfers/{}", row["id"]));
        let mut lines = Vec::new();
        for line in list(&shown, "lines") {
            let (missing, extra) = (number(line, "missing_qty"), number(line, "extra_qty"));
            let (qty, outcome) = match self.dice.below(2) {
                0 if missing > 0 => (missing, "back_to_sender"),
                _ if missing > 0 => (missing, "lost_by_sender"),
                0 if extra > 0 => (extra, "also_sent"),
                _ if extra > 0 => (extra, "miscounted"),
                _ => continue,
            };
            lines.push(json!({ "product_id": line["product_id"], "qty": qty, "outcome": outcome }));
        }
        if lines.is_empty() {
            return;
        }
        let body = json!({ "reason": "asked both shops", "lines": lines });
        let path = format!("/transfers/{}/settle", row["id"]);
        let answer = self.save(&path, &body, Value::Null);
        if !answer.worked() && answer.code() != "more_than_the_difference" {
            self.unexpected("/transfers/#/settle", &body, &answer);
        }
    }

    fn change_price(&mut self) {
        let at = self.dice.popular(self.world.products.len());
        let id = self.world.products[at].0;
        let shown = self.get(&format!("/products/{id}"));
        let old = number(&shown["prices"], "1");
        let new = (old + 100 * (self.dice.small(9) - 4)).max(500);
        let body = json!({ "1": new });
        let answer = self.request("PUT", &format!("/products/{id}/prices"), &body, "");
        if !answer.worked() {
            self.unexpected("/products/#/prices", &body, &answer);
        }
    }

    fn change_many_prices(&mut self) {
        let brand = format!("Brand {}", self.dice.below(8));
        let up = if self.dice.chance(50) { 100 } else { -100 };
        let mut body = json!({ "brands": [brand], "levels": [1, 2], "percent_hundredths": up });
        let shown = self.request("POST", "/price-list/preview", &body, "");
        if !shown.worked() {
            return;
        }
        body["seen"] = shown.body["seen"].clone();
        let answer = self.save("/price-list/changes", &body, Value::Null);
        let fine = ["prices_changed", "nothing_to_change"];
        if !answer.worked() && !fine.contains(&answer.code()) {
            self.unexpected("/price-list/changes", &body, &answer);
        }
    }

    fn enter_old_debts(&mut self) {
        let shop = &self.world.shops[self.dice.pick(self.world.shops.len())];
        let (path, party, id) = match self.dice.chance(50) {
            true => ("/old-debts", "customer_id", self.a_customer()),
            false => {
                let suppliers = &self.world.suppliers;
                let supplier = suppliers[self.dice.pick(suppliers.len())];
                ("/old-supplier-debts", "supplier_id", supplier)
            }
        };
        if self.dice.chance(50) {
            let number = format!("{}-{}", self.world.prefix, self.dice.below(1 << 40));
            let due = 100 * (1 + self.dice.small(9_000));
            let body = json!({ "shop_id": shop.id, "debts": [{ party: id,
                "number": number, "date": "2020-01-02", "due_cents": due }] });
            let answer = self.save(path, &body, Value::Null);
            if !answer.worked() {
                self.unexpected(path, &body, &answer);
            }
            return;
        }
        let shown = self.get(&format!("{path}?shop_id={}", shop.id));
        if let Some(debt) = shown.get(self.dice.pick(4)) {
            let (due, goods) = (number(debt, "due_cents"), number(debt, "goods_cents"));
            let body = match party {
                // What is left stays above what was paid.
                "supplier_id" => {
                    json!({ "seen_goods_cents": goods, "goods_cents": goods + 100 - due / 2 })
                }
                _ => json!({ "seen_due_cents": due, "due_cents": due / 2 + 100,
                             "seen_total_cents": debt["total_cents"] }),
            };
            let correct = format!("{path}/{}/correct", debt["id"]);
            let answer = self.save(&correct, &body, Value::Null);
            if !answer.worked() {
                self.unexpected(&format!("{path}/#/correct"), &body, &answer);
            }
        }
    }

    /// Takes a right away from somebody at a till, who only notices when it is needed.
    fn change_rights(&mut self) {
        let shown = self.get("/staff");
        let mut tills = shown.as_array().cloned().unwrap_or_default();
        tills
            .retain(|row| text(row, "username").starts_with(&format!("{}till", self.world.prefix)));
        if tills.is_empty() {
            return;
        }
        let mut one = tills.swap_remove(self.dice.pick(tills.len()));
        one["user_id"] = one["id"].clone();
        if let Some(fields) = one.as_object_mut() {
            let sent = ["user_id", "shop_ids", "active", "version"];
            fields.retain(|name, _| name.starts_with("can_") || sent.contains(&name.as_str()));
        }
        let rights = ["can_discount", "can_take_old_returns", "can_collect_debts"];
        let right = rights[self.dice.pick(3)];
        one[right] = json!(one[right] != true);
        let answer = self.request("PUT", "/staff", &one, "");
        if !answer.worked() {
            self.unexpected("/staff", &one, &answer);
        }
    }

    fn edit_product(&mut self) {
        let at = self.dice.popular(self.world.products.len());
        let id = self.world.products[at].0;
        let mut product = self.get(&format!("/products/{id}"));
        if product.is_null() {
            return;
        }
        product["active"] = json!(product["active"] != true || self.dice.chance(70));
        let name = text(&product, "name");
        product["name"] = json!(format!("{} new", name.trim_end_matches(" new")));
        if let Some(fields) = product.as_object_mut() {
            let shown_only = ["id", "base", "packs", "own_prices", "stock_here", "prices"];
            fields.retain(|name, _| !shown_only.contains(&name.as_str()));
        }
        let answer = self.request("PUT", &format!("/products/{id}"), &product, "");
        if !answer.worked() {
            self.unexpected("/products/#", &product, &answer);
        }
    }

    fn look_at_bank(&mut self) {
        let wallet = self.world.goods.wallet;
        self.request("POST", "/bank-matches/find", &Value::Null, "");
        self.get(&format!("/bank-days?method_id={wallet}"));
        self.get(&format!("/bank-day?method_id={wallet}"));
    }
    fn answer_shelf(&mut self) {
        let shown = self.get("/stock-checks?open=true");
        let mut open = Vec::new();
        for check in shown.as_array().into_iter().flatten() {
            for line in list(check, "lines") {
                if line["status"] == "open" {
                    let mut line = line.clone();
                    line["shop_id"] = check["shop_id"].clone();
                    open.push(line);
                }
            }
        }
        if open.is_empty() {
            return;
        }
        let line = &open[self.dice.pick(open.len())];
        let id = number(line, "id");
        if self.dice.chance(30) || number(line, "difference_qty") == 0 {
            let body = json!({ "note": "entered twice" });
            self.save(
                &format!("/stock-check-lines/{id}/accept"),
                &body,
                Value::Null,
            );
            return;
        }
        let body = json!({ "came_since_qty": line["came_since_qty"], "note": "counted",
                           "went_since_qty": line["went_since_qty"], "unit_cost_cents": 30_000 });
        let path = format!("/stock-check-lines/{id}/correct");
        let answer = self.save(&path, &body, line.clone());
        if !answer.worked() && !["goods_moved", "not_open"].contains(&answer.code()) {
            self.unexpected("/stock-check-lines/#/correct", &body, &answer);
        }
    }

    // -------------------------------------------------------------- trouble

    fn make_trouble(&mut self) {
        let heard = {
            let heard = self.world.overheard.lock().unwrap();
            if heard.is_empty() {
                return;
            }
            heard[self.dice.pick(heard.len())].clone()
        };
        let (shop, path, mut body, known) = heard;
        if shop != self.shop && self.dice.chance(80) {
            return;
        }
        match self.dice.below(10) {
            // The same button once more, from a window that was left open.
            0..3 => {
                self.save(&path, &body, known);
            }
            3..7 => {
                for _ in 0..=self.dice.pick(2) {
                    self.dice.spoil(&mut body);
                }
                self.save(&path, &body, known);
            }
            // The same key for something else.
            7 => {
                let key = self.key();
                let first = self.save_as(&path, &body, known.clone(), &key);
                self.dice.spoil(&mut body);
                if !first.worked() {
                    // A refused request leaves its key free.
                    self.save_as(&path, &body, known, &key);
                    return;
                }
                let second = self.request("POST", &path, &body, &key);
                if second.worked() && first != second {
                    let what = format!("one key for two things at {path}: {body}");
                    self.world.books.complain(what);
                }
            }
            8 => {
                let bytes = body.to_string().into_bytes();
                let token = self.token.clone();
                let request = Request {
                    method: "POST",
                    path: &path,
                    token: &token,
                    key: "never-arrives-in-full",
                    content: "application/json",
                    body: &bytes,
                };
                let part = self.dice.pick(bytes.len() + 100);
                self.line.send_a_part(&request, part.min(bytes.len() + 60));
                let length = self.dice.pick(300);
                let rubbish: Vec<u8> = (0..length).map(|_| self.dice.next() as u8).collect();
                self.line.send_rubbish(&rubbish);
            }
            _ => {
                let odd = [
                    "/sales/0",
                    "/sales/-1",
                    "/sales/99999999999999999999",
                    "/products?q=%00",
                    "/products?q=%F0%9F%92%A5",
                    "/products?ids=1,,2",
                    "/sales?from=2026-13-45",
                    "/sales?from=0001-01-01&to=9999-12-31",
                    "/sales?before_id=-9223372036854775808",
                    "/reports/profit?from=9999-12-31&to=0001-01-01",
                    "/parties/customers?q=%25_%27%22%5C",
                    "/copy?after=nonsense",
                    "/photos/recent?before=9223372036854775807",
                    "/cash-day?date=1900-01-01",
                    "/sales/by-number/%27%3B--",
                ];
                let path = odd[self.dice.pick(odd.len())];
                self.get(path);
            }
        }
    }
}
