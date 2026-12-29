//! A very busy day in six made-up shops: about 80 people sell, take back, collect, buy,
//! send, count and pack at once, some of them wrongly, while answers get lost and the server is
//! killed. A second set of books hears only what was accepted, and in the end every figure of the
//! server has to be the one it worked out.
//!
//! It is short unless told otherwise. All of these can be set:
//!
//! | Variable | Meaning |
//! |---|---|
//! | `BUSY_SECONDS` | How long the day lasts, 12 |
//! | `BUSY_TILLS` | Tills in each shop, 4. Nine or more others work in each shop |
//! | `BUSY_PACE` | The pause after each thing a person does, in milliseconds, 100. 0 for none |
//! | `BUSY_PRODUCTS` | 300 |
//! | `BUSY_LOST` | Of 100 vouchers, how many answers get lost, and how many are sent twice, 3 |
//! | `BUSY_KILL` | Seconds between two kills of the server, 5. 0 for none |
//! | `BUSY_KILL_DB` | A command that kills the database and starts it again, run as often |
//! | `BUSY_COMPARE` | Seconds between two comparisons during the day, 0 for none |
//! | `BUSY_TROUBLE` | Troublemakers in each shop, 1 |
//! | `BUSY_SEED` | Another day |
//! | `BUSY_DB` | An existing database, for example with years of sales. New shops are added to it |
//! | `BUSY_OWNER` | The owner's name there |
//! | `BUSY_PASSWORD` | The owner's password, `long-password` |
//! | `BUSY_SERVER` | Another build of the server |
//! | `BUSY_CHECK` | 0 leaves out `check` at the end |

mod books;
mod client;
#[path = "../common/mod.rs"]
mod common;
mod dice;
mod people;

use std::collections::{BTreeSet, HashMap};
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use books::{Books, Deed, Figure, Figures, Goods, list, number, text};
use client::{Answer, Clock, Line, Request};
use common::Database;
use dice::Dice;
use people::{Person, Role, Shop, WORDS, World};

pub struct Settings {
    seconds: u64,
    tills: u64,
    pub pace: u64,
    products: u64,
    pub lost: u64,
    kill: u64,
    kill_db: Option<String>,
    compare: u64,
    trouble: u64,
    seed: u64,
    pub owner: String,
    pub password: String,
    server: String,
}

impl Settings {
    fn read() -> Self {
        let set = |name: &str, usual: u64| match env::var(name) {
            Ok(value) => value.parse().unwrap(),
            Err(_) => usual,
        };
        Self {
            seconds: set("BUSY_SECONDS", 12),
            tills: set("BUSY_TILLS", 4),
            pace: set("BUSY_PACE", 100),
            products: set("BUSY_PRODUCTS", 300),
            lost: set("BUSY_LOST", 3),
            kill: set("BUSY_KILL", 5),
            kill_db: env::var("BUSY_KILL_DB").ok(),
            compare: set("BUSY_COMPARE", 0),
            trouble: set("BUSY_TROUBLE", 1),
            seed: set("BUSY_SEED", 1),
            owner: env::var("BUSY_OWNER").unwrap_or_else(|_| "owner".to_owned()),
            password: env::var("BUSY_PASSWORD").unwrap_or_else(|_| "long-password".to_owned()),
            server: env::var("BUSY_SERVER")
                .unwrap_or_else(|_| env!("CARGO_BIN_EXE_embryo-lite").to_owned()),
        }
    }
}

pub fn address(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

struct Server {
    process: Child,
}

impl Server {
    fn start(program: &str, db: &str, port: u16) -> Self {
        let mut process = Command::new(program)
            .arg("serve")
            .env("EMBRYO_DB", db)
            .env("EMBRYO_BIND", format!("127.0.0.1:{port}"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(line.starts_with("listening on "), "{line}");
        Self { process }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn free_port() -> u16 {
    let found = TcpListener::bind("127.0.0.1:0").unwrap();
    found.local_addr().unwrap().port()
}

#[test]
fn a_very_busy_day() {
    let settings = Settings::read();
    let own = env::var("BUSY_DB").ok();
    let db = own.is_none().then(Database::new);
    let db_address = own.unwrap_or_else(|| db.as_ref().unwrap().address.clone());
    if db.is_some() {
        create_owner(&settings, &db_address);
    }
    let port = free_port();
    let program = settings.server.clone();
    let server = Mutex::new(Some(Server::start(&program, &db_address, port)));
    let opened = Instant::now();
    let world = open_shops(settings, port);
    println!("the shops opened after {:.1?}", opened.elapsed());
    world.clock.forget();

    let mut staff: Vec<Person> = Vec::new();
    for (name, role, shop) in who_works(&world.settings) {
        let seed = world.settings.seed * 1_000 + staff.len() as u64 + 1;
        let name = format!("{}{name}", world.prefix);
        staff.push(Person::new(&world, name, role, shop, seed));
    }
    println!("{} people come to work", staff.len());
    let began = Instant::now();
    let long = Duration::from_secs(world.settings.seconds);
    thread::scope(|scope| {
        for person in &mut staff {
            scope.spawn(|| person.work());
        }
        let mut owner = Person::new(&world, "busy-no-shop".to_owned(), Role::Owner, 0, 7);
        owner.sign_in();
        let (mut kill, mut compare) = (world.settings.kill, world.settings.compare);
        while began.elapsed() < long {
            thread::sleep(Duration::from_millis(100));
            let now = began.elapsed().as_secs();
            if now * 100 >= world.settings.seconds * 85 {
                world.evening.store(true, Ordering::Relaxed);
            }
            if world.settings.kill > 0 && now >= kill {
                let mut server = server.lock().unwrap();
                drop(server.take());
                if let Some(command) = &world.settings.kill_db {
                    let done = Command::new("sh").args(["-c", command]).output().unwrap();
                    assert!(done.status.success(), "{done:?}");
                }
                *server = Some(Server::start(&program, &db_address, port));
                kill = began.elapsed().as_secs() + world.settings.kill;
            }
            if world.settings.compare > 0 && now >= compare {
                let _closed = world.gate.write().unwrap();
                compare_figures(&world, &mut owner, "during the day");
                compare = began.elapsed().as_secs() + world.settings.compare;
            }
        }
        world.over.store(true, Ordering::Relaxed);
    });
    let seconds = began.elapsed().as_secs_f64();
    world.clock.show(seconds);
    #[allow(clippy::cast_precision_loss)]
    let rate = world.saved.load(Ordering::Relaxed) as f64 / seconds;
    println!(
        "{} vouchers and other changes were saved in {seconds:.0} seconds, {rate:.0} a second, \
         {} of them sales",
        world.saved.load(Ordering::Relaxed),
        world.books.count("/sales")
    );

    let mut owner = Person::new(&world, "busy-no-shop".to_owned(), Role::Owner, 0, 8);
    owner.sign_in();
    let compared = compare_figures(&world, &mut owner, "after the day");
    if let Some(db) = &db {
        compare_worth(&world, &mut owner, &db.address);
    }
    compare_edits(&world, &mut owner);
    compare_new_prices(&world, &db_address);
    println!("{compared} figures compared");
    close_the_drawers(&world, &mut owner);
    drop(server);
    if env::var("BUSY_CHECK").as_deref() != Ok("0") {
        let checked = Command::new(&program)
            .arg("check")
            .env("EMBRYO_DB", &db_address)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&checked.stdout);
        if !said.starts_with("everything adds up") {
            let problems = String::from_utf8_lossy(&checked.stderr);
            world.books.complain(format!("check: {problems}"));
        }
    }
    for (what, (count, last)) in world.books.odd.lock().unwrap().iter() {
        println!("refused to honest people: {what}, {count} times, such as {last}");
    }
    let wrong = world.books.wrong.lock().unwrap();
    assert!(
        wrong.is_empty(),
        "{} things are wrong: {wrong:#?}",
        wrong.len()
    );
}

fn create_owner(settings: &Settings, db: &str) {
    let mut process = Command::new(&settings.server)
        .args(["create-owner", &settings.owner])
        .env("EMBRYO_DB", db)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut typing = process.stdin.take().unwrap();
    typing
        .write_all(format!("{}\n", settings.password).as_bytes())
        .unwrap();
    drop(typing);
    assert!(process.wait().unwrap().success());
}

const SHOPS: usize = 6;

fn who_works(settings: &Settings) -> Vec<(String, Role, usize)> {
    let mut staff = Vec::new();
    for shop in 0..SHOPS {
        for (role, name, count) in [
            (Role::Till, "till", settings.tills),
            (Role::Stockkeeper, "stock", 2),
            (Role::Buyer, "buyer", 2),
            (Role::Packer, "packer", 2),
            (Role::Door, "door", 1),
            (Role::Manager, "manager", 1),
            // The last shop never has less than nothing.
            (Role::Offline, "offline", u64::from(shop != SHOPS - 1)),
            (Role::Troublemaker, "trouble", settings.trouble),
        ] {
            for n in 0..count {
                staff.push((format!("{name}{shop}{n}"), role, shop));
            }
        }
    }
    staff.push(("owner".to_owned(), Role::Owner, 0));
    staff.push(("owner-no-shop".to_owned(), Role::Owner, 0));
    staff
}

/// Rights beside those that new staff have.
fn rights(role: Role) -> &'static [&'static str] {
    match role {
        Role::Till => &["can_take_old_returns", "can_see_all_vouchers"],
        Role::Stockkeeper | Role::Packer => &["can_see_all_vouchers"],
        Role::Buyer => &[
            "can_see_all_vouchers",
            "can_see_costs",
            "can_pay_suppliers",
            "can_change_prices",
            "can_fix_recent_vouchers",
        ],
        Role::Manager => &[
            "can_see_all_vouchers",
            "can_see_costs",
            "can_see_totals",
            "can_see_profit",
            "can_fix_recent_vouchers",
            "can_move_cash",
            "can_manage_people",
            "can_check_broken",
            "can_pay_suppliers",
        ],
        Role::Troublemaker => &[
            "can_see_all_vouchers",
            "can_see_costs",
            "can_take_old_returns",
            "can_pay_suppliers",
            "can_change_prices",
            "can_change_many_prices",
            "can_type_prices",
            "can_fix_recent_vouchers",
            "can_move_cash",
            "can_manage_people",
            "can_check_broken",
        ],
        _ => &[],
    }
}

/// Asks for what has to work before the shops can open.
struct Setup {
    line: Line,
    token: String,
}

impl Setup {
    fn new(port: u16, token: &str) -> Self {
        let line = Line::new(address(port));
        let token = token.to_owned();
        Self { line, token }
    }

    fn ok(&mut self, method: &str, path: &str, body: &Value) -> Value {
        // Several shops can open on the same clock tick. Their requests need distinct keys.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let since = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let bytes = match body {
            Value::Null => Vec::new(),
            body => body.to_string().into_bytes(),
        };
        let request = Request {
            method,
            path,
            token: &self.token,
            key: &format!("setup-{since}-{next}"),
            content: "application/json",
            body: &bytes,
        };
        let answer = self.line.ask(&request).unwrap();
        assert!(answer.worked(), "{method} {path} {body}: {answer:?}");
        answer.body
    }

    fn add(&mut self, path: &str, body: &Value) -> i64 {
        number(&self.ok("POST", path, body), "id")
    }
}

/// Six shops with goods, customers, suppliers and everyone who works there. Nothing here is real.
fn open_shops(settings: Settings, port: u16) -> World {
    let mut setup = Setup::new(port, "");
    let who = json!({ "username": settings.owner, "password": settings.password });
    setup.token = text(&setup.ok("POST", "/login", &who), "token");
    let since = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let prefix = format!("b{:x}", since % 0xff_ffff);

    let mut ids = HashMap::new();
    let known = setup.ok("GET", "/payment-methods", &Value::Null);
    for (name, a_box) in [("Wallet", false), ("Small box", true)] {
        let rows = known.as_array().unwrap();
        let found = match a_box {
            true => rows.iter().find(|row| row["box"] == true),
            false => rows.iter().find(|row| row["name"] == name),
        };
        let id = match found {
            Some(row) => number(row, "id"),
            None => {
                let body = json!({ "name": name, "active": true, "box": a_box });
                setup.add("/payment-methods", &body)
            }
        };
        ids.insert(name, id);
    }
    let cash = known.as_array().unwrap().iter();
    let cash = number(cash.clone().find(|row| row["cash"] == true).unwrap(), "id");

    let mut shops = Vec::new();
    for shop in 0..SHOPS {
        let letter = char::from(b'A' + u8::try_from(shop).unwrap());
        let body = json!({ "code": format!("{prefix}{letter}"), "name": format!("Shop {letter}"),
                           "history_days": 4, "sell_without_stock": shop % 3 != 2,
                           "sells_offline": true, "takes_all_payments": shop == 0 });
        let id = setup.add("/shops", &body);
        if shop % 2 == 0 {
            let hours = json!({ "start": "00:00", "end": "23:59" });
            setup.ok("PUT", &format!("/shops/{id}/hours"), &hours);
        }
        let mut badges = Vec::new();
        for n in 0..12 {
            let body = json!({ "name": format!("Person {letter}{n}"), "shop_id": id,
                               "joined": "2020-01-01", "monthly_pay_cents": 100, "active": true });
            let person = setup.add("/people", &body);
            let badge = setup.ok("POST", &format!("/people/{person}/badge"), &Value::Null);
            badges.push((person, text(&badge, "badge")));
        }
        shops.push(Shop::new(id, shop < 2, badges));
    }
    let mut suppliers = Vec::new();
    for n in 0..12 {
        let body = json!({ "name": format!("Supplier {n}"), "phone": format!("07{since}{n}"),
        });
        suppliers.push(setup.add("/parties/suppliers", &body));
    }
    let mut customers = Vec::new();
    for n in 0..60 {
        let phone = format!("08{since}{n}");
        let kind = if n < 5 { "Regular" } else { "Customer" };
        let body = json!({ "name": format!("{kind} {n}"), "phone": phone });
        customers.push(setup.add("/parties/customers", &body));
    }
    let mut goods = Goods {
        base: HashMap::new(),
        bought_in: HashMap::new(),
        cash,
        box_method: ids["Small box"],
        wallet: ids["Wallet"],
    };
    let products = add_products(&mut setup, &settings, &prefix, &mut goods);
    let books = Books::default();
    let all: Vec<i64> = shops.iter().map(|shop| shop.id).collect();
    let staff = who_works(&settings);
    thread::scope(|scope| {
        for shop in &shops {
            let (token, books, products, goods) = (&setup.token, &books, &products, &goods);
            scope.spawn(move || first_stock(port, token, shop, products, goods, books));
        }
        for part in staff.chunks(staff.len().div_ceil(4)) {
            let (token, prefix, all) = (&setup.token, &prefix, &all);
            scope.spawn(move || {
                let mut setup = Setup::new(port, token);
                for (name, role, shop) in part {
                    if *role == Role::Owner {
                        continue;
                    }
                    let mut body = json!({ "username": format!("{prefix}{name}"),
                                           "password": "long-password", "shop_ids": [all[*shop]] });
                    for right in rights(*role) {
                        body[*right] = json!(true);
                    }
                    setup.ok("POST", "/staff", &body);
                }
            });
        }
    });
    let first_day = text(&setup.ok("GET", "/me", &Value::Null), "today");
    World {
        settings,
        port,
        prefix,
        first_day,
        clock: Clock::default(),
        books,
        goods,
        shops,
        products,
        customers: Mutex::new(customers),
        edits: Mutex::default(),
        suppliers,

        photo: a_photo(),
        gate: RwLock::new(()),
        evening: AtomicBool::new(false),
        over: AtomicBool::new(false),
        saved: AtomicU64::new(0),
        overheard: Mutex::default(),
    }
}

/// Every tenth is a pack of the one before it, and every fourth is bought in tens.
fn add_products(
    setup: &mut Setup,
    settings: &Settings,
    prefix: &str,
    goods: &mut Goods,
) -> Vec<(i64, String, i64)> {
    let mut dice = Dice::new(settings.seed);
    let mut products: Vec<(i64, String, i64)> = Vec::new();
    for n in 0..settings.products {
        let words: Vec<&str> = (0..3).map(|_| WORDS[dice.pick(WORDS.len())]).collect();
        let code = format!("{prefix}{n:05}");
        let price = 100 * (5 + dice.small(400));
        let pack = n % 10 == 9;
        let tens = if !pack && n % 4 == 0 { 10 } else { 1 };
        let mut body = json!({ "code": code, "name": format!("{} {n}", words.join(" ")),
                               "sale_unit": "pcs", "brand": format!("Brand {}", n % 8),
                               "units_per_purchase_unit": tens,
                               "prices": { "1": price, "2": price * 9 / 1_000 * 100 + 100 } });
        if pack {
            body["prices"] = json!({ "1": price * 11 });
        }
        let id = setup.add("/products", &body);
        let mut base = (id, 1);
        if pack {
            base = (products.last().unwrap().0, 12);
            let link = json!({ "base_product_id": base.0, "units": base.1 });
            setup.ok("PUT", &format!("/products/{id}/link"), &link);
        }
        goods.base.insert(id, base);
        goods.bought_in.insert(id, tens);
        products.push((id, code, price));
    }
    products
}

fn first_stock(
    port: u16,
    token: &str,
    shop: &Shop,
    products: &[(i64, String, i64)],
    goods: &Goods,
    books: &Books,
) {
    let mut setup = Setup::new(port, token);
    let mut dice = Dice::new(u64::try_from(shop.id).unwrap());
    for (id, _, price) in products {
        if goods.base[id].0 != *id || dice.chance(10) {
            continue;
        }
        let body = json!({ "shop_id": shop.id, "product_id": id, "reason": "opening",
                           "qty_change": 1 + dice.small(400), "unit_cost_cents": price / 2 + 7,
                           "seen_qty": 0 });
        let answer = setup.ok("POST", "/stock-adjustments", &body);
        books.write(Deed {
            shop: shop.id,
            path: "/stock-adjustments".to_owned(),
            body,
            answer,
            known: Value::Null,
        });
    }
}

fn a_photo() -> Vec<u8> {
    let photo = image::RgbImage::from_fn(1_200, 900, |x, y| {
        let part = |n: u32| u8::try_from((x * n + y * y / 7) % 256).unwrap();
        image::Rgb([part(1), part(2), part(3)])
    });
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut bytes)
        .encode_image(&photo)
        .unwrap();
    bytes
}

// ------------------------------------------------------------------ comparing

/// What today's report shows. The profit report has the last ones too.
const FIELDS: [&str; 9] = [
    "vouchers",
    "sales_cents",
    "returns_cents",
    "received_cents",
    "refunded_cents",
    "expenses_cents",
    "paid_to_suppliers_cents",
    "received_from_suppliers_cents",
    "freight_paid_cents",
];

/// What came in, less what the profit reports say left, has to be what the goods are worth.
fn compare_worth(world: &World, owner: &mut Person, db: &str) {
    let mut look = |path: &str| owner.request("GET", path, &Value::Null, "");
    let came = world.books.add_up(&world.goods, &mut look)[&Figure::Worth];
    let today = text(&owner.get("/me"), "today");
    let days = format!("from={}&to={today}", world.first_day);
    let profit = owner.get(&format!("/reports/profit?{days}"));
    let expected = list(&profit, "shops").iter().fold(came, |worth, row| {
        worth - number(row, "cost_of_goods_cents")
            + number(row, "stock_count_changes_cents")
            + number(row, "cost_corrections_cents")
            + number(row, "supplier_returns_cents")
    });
    let sql = "SELECT ((SELECT COALESCE(SUM(value_cents), 0) FROM stock)
                     + (SELECT COALESCE(SUM(left_cents), 0) FROM transfer_lines))::BIGINT";
    // A connection of its own, because the database may have been killed since the first one.
    let mut db = postgres::Client::connect(db, postgres::NoTls).unwrap();
    let worth: i64 = db.query_one(sql, &[]).unwrap().get(0);
    if worth != expected {
        let what = format!("the goods are worth {worth} and should be {expected}");
        world.books.complain(what);
    }
}

/// Whatever a till had not seen yet, somebody has to have made that price.
fn compare_new_prices(world: &World, db: &str) {
    let mut db = postgres::Client::connect(db, postgres::NoTls).unwrap();
    // A packing code without a price of its own costs what its pieces cost.
    let sql = "SELECT EXISTS (
        SELECT 1 FROM price_changes c
        JOIN products p ON p.id = $1
        WHERE c.level = $2 AND (c.product_id = p.id AND c.new_cents = $3
            OR c.product_id = p.base_product_id AND c.new_cents * p.base_units = $3))";
    let new_prices = world.books.new_prices.lock().unwrap();
    for new in new_prices.iter() {
        let made: bool = db
            .query_one(sql, &[&new.product, &new.level, &new.price])
            .unwrap()
            .get(0);
        if !made {
            let what = format!("sale {}: nobody made the price of {new:?}", new.sale);
            world.books.complain(what);
        }
    }
    println!("{} prices were new to a till", new_prices.len());
}

/// Every correction of a customer added something to what the one before had written.
fn compare_edits(world: &World, owner: &mut Person) {
    let shown = owner.get("/parties/customers?q=Regular");
    for row in shown.as_array().unwrap() {
        let edits = world.edits.lock().unwrap();
        let Some(added) = edits.get(&number(row, "id")) else {
            continue;
        };
        let address = text(row, "address");
        // The oldest ones are cut off when there is no more room.
        let newest = added.len().saturating_sub(50);
        for one in &added[newest..] {
            if !address.contains(one) {
                let what = format!("{one} was added to {row} and is gone");
                world.books.complain(what);
            }
        }
    }
}
/// Compares every figure with the second set of books. Nobody may save anything meanwhile.
fn compare_figures(world: &World, owner: &mut Person, when: &str) -> usize {
    let mut ours = {
        let mut kept: HashMap<String, Answer> = HashMap::new();
        let mut look = |path: &str| {
            let found = kept.entry(path.to_owned());
            found
                .or_insert_with(|| owner.request("GET", path, &Value::Null, ""))
                .clone()
        };
        world.books.add_up(&world.goods, &mut look)
    };
    // What a customer owes is only asked of those who are named.
    ours.retain(|figure, _| !matches!(figure, Figure::Customer(_, 0)));
    ours.remove(&Figure::Worth);
    let mut theirs = Figures::new();
    let (from, to) = (&world.first_day, &text(&owner.get("/me"), "today"));
    let bases: BTreeSet<i64> = world.goods.base.values().map(|(base, _)| *base).collect();
    let bases: Vec<String> = bases.iter().map(ToString::to_string).collect();
    for some in bases.chunks(400) {
        let shown = owner.get(&format!("/products?ids={}&stock=all", some.join(",")));
        for product in shown.as_array().unwrap() {
            for row in list(product, "stock") {
                let at = Figure::Stock(number(row, "shop_id"), number(product, "id"));
                theirs.insert(at, number(row, "qty"));
            }
        }
    }
    for shop in &world.shops {
        let shop = shop.id;
        // The day may have changed since the first voucher.
        let days = owner.get(&format!("/cash-days?shop_id={shop}&from={from}&to={to}"));
        let days = days.as_array().unwrap();
        let expected = days.iter().map(|day| number(day, "expected_cents")).sum();
        theirs.insert(Figure::Drawer(shop), expected);
        let mut wallet = 0;
        for day in days {
            let day = owner.get(&format!(
                "/cash-day?shop_id={shop}&date={}",
                text(day, "date")
            ));
            let methods = list(&day, "methods").iter();
            wallet += methods
                .filter(|method| number(method, "id") == world.goods.wallet)
                .map(|method| number(method, "total_cents"))
                .sum::<i64>();
        }
        theirs.insert(Figure::Wallet(shop), wallet);
        let small = owner.get(&format!("/box?shop_id={shop}"));
        theirs.insert(Figure::Box(shop), number(&small, "balance_cents"));
        if from == to {
            let today = owner.get(&format!("/reports/today?shop_id={shop}"));
            for field in FIELDS {
                theirs.insert(Figure::Day(shop, field), number(&today, field));
            }
        }
    }
    let profit = owner.get(&format!("/reports/profit?from={from}&to={to}"));
    for row in list(&profit, "shops") {
        let day = |field| Figure::Day(number(row, "shop_id"), field);
        for (all, plus, minus) in [
            ("net_sales_cents", "sales_cents", "returns_cents"),
            ("net_received_cents", "received_cents", "refunded_cents"),
        ] {
            let of = |field| ours.get(&day(field)).copied().unwrap_or(0);
            let expected = of(plus) - of(minus);
            ours.insert(day(all), expected);
            theirs.insert(day(all), number(row, all));
        }
        for field in FIELDS.iter().copied().skip(5) {
            theirs.insert(day(field), number(row, field));
        }
    }
    if from != to {
        let only_today = &FIELDS[..5];
        ours.retain(|figure, _| !matches!(figure, Figure::Day(_, f) if only_today.contains(f)));
    }
    let ids: BTreeSet<i64> = world.shops.iter().map(|shop| shop.id).collect();
    let debts = owner.get("/reports/debts");
    for row in debts.as_array().unwrap() {
        let at = Figure::Customer(number(row, "shop_id"), number(row, "customer_id"));
        theirs.insert(at, number(row, "due_cents"));
    }
    let debts = owner.get("/reports/supplier-debts");
    for row in debts.as_array().unwrap() {
        let at = Figure::Supplier(number(row, "shop_id"), number(row, "supplier_id"));
        let net = number(row, "due_cents") - number(row, "open_cents");
        theirs.insert(at, net);
    }
    let shop_of = |figure: &Figure| match *figure {
        Figure::Stock(shop, _)
        | Figure::Drawer(shop)
        | Figure::Box(shop)
        | Figure::Wallet(shop)
        | Figure::Customer(shop, _)
        | Figure::Supplier(shop, _)
        | Figure::Day(shop, _) => shop,
        Figure::Worth => 0,
    };
    let last = world.shops.last().unwrap().id;
    for (figure, qty) in &theirs {
        if matches!(figure, Figure::Stock(shop, _) if *shop == last) && *qty < 0 {
            world.books.complain(format!("{when}, {figure:?} is {qty}"));
        }
    }
    let all: BTreeSet<Figure> = ours.keys().chain(theirs.keys()).copied().collect();
    let mut compared = 0;
    for figure in all.iter().filter(|figure| ids.contains(&shop_of(figure))) {
        let at = |figures: &Figures| figures.get(figure).copied().unwrap_or(0);
        compared += 1;
        if at(&ours) != at(&theirs) {
            let (ours, theirs) = (at(&ours), at(&theirs));
            let what = format!("{when}, {figure:?} is {theirs} and should be {ours}");
            world.books.complain(what);
        }
    }
    compared
}

/// Every drawer is counted right, and the day has to be closed by that.
fn close_the_drawers(world: &World, owner: &mut Person) {
    for shop in &world.shops {
        let shop = shop.id;
        owner.sign_in_to(&json!(shop));
        let day = owner.get("/cash-day");
        if day["status"] == "closed" {
            continue;
        }
        let body = json!({ "counted_cents": day["expected_cents"] });
        let counted = owner.save("/cash-counts", &body, Value::Null);
        let expected = number(&day, "expected_cents");
        if counted.body["status"] != "closed" && expected >= 0 {
            let what = format!("the drawer of shop {shop} does not close: {counted:?}");
            world.books.complain(what);
        }
    }
}
