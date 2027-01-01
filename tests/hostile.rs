//! Rare and absurd input at every change the server knows. One or more things in a right request
//! are replaced by something that nobody should send, or only somebody tired would.
//!
//! Whatever is sent: the server answers in time and never with a fault of its own, a refused
//! request leaves no trace in any table, one that was accepted is not done twice when it is sent
//! again, and afterwards everything adds up and every list and report still opens.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `HOSTILE_ASKS` | How many requests, 1,500 |
//! | `HOSTILE_SEED` | Another run. A failure names the seed that repeats it |
//! | `HOSTILE_PLANT` | `trace`, `sum`, `twice` or `forget`: a made-up fault that this test has to notice |

mod common;
#[path = "busy/dice.rs"]
#[allow(dead_code)]
mod dice;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::lab::{Answer, Ask, Copy, World};
use dice::Dice;
use embryo_lite::ops;
use postgres::{Client, NoTls};
use serde_json::{Value, json};

/// No answer may take longer, whatever was asked.
const SLOW: Duration = Duration::from_secs(5);
/// Accepted changes in one copy of the shops before everything is looked at and a new one begins.
const ROUND: usize = 60;
/// Written without a voucher: that somebody was here.
const NO_TRACE: &[&str] = &["sessions"];

fn set(name: &str, usual: u64) -> u64 {
    std::env::var(name).map_or(usual, |value| value.parse().unwrap())
}

/// A table of its own that hears of every row that is really written, in the same transaction.
const LISTEN: &str = "
    CREATE SCHEMA lab;
    CREATE UNLOGGED TABLE lab.touched (name TEXT);
    CREATE FUNCTION lab.touch() RETURNS trigger LANGUAGE plpgsql AS
        $$ BEGIN INSERT INTO lab.touched VALUES (TG_TABLE_NAME); RETURN NULL; END $$;
    DO $$ DECLARE t RECORD; BEGIN
        FOR t IN SELECT tablename FROM pg_tables WHERE schemaname = 'public' LOOP
            EXECUTE format('CREATE TRIGGER lab_touch AFTER INSERT OR UPDATE OR DELETE ON %I
                            FOR EACH ROW EXECUTE FUNCTION lab.touch()', t.tablename);
        END LOOP; END $$;";

fn odd_number(dice: &mut Dice, old: i64) -> Value {
    const ODD: [i64; 18] = [
        0,
        -1,
        1,
        2,
        99,
        100,
        101,
        999_999,
        1_000_001,
        10_000_000,
        2_147_483_647,
        2_147_483_648,
        1_000_000_000_000,
        9_007_199_254_740_993,
        92_233_720_368_547_758,
        i64::MAX - 1,
        i64::MAX,
        i64::MIN,
    ];
    match dice.below(12) {
        0 => json!(old.saturating_add(1)),
        1 => json!(old.saturating_sub(1)),
        2 => json!(old.saturating_mul(10)),
        3 => json!(old / 10),
        4 => json!(old.saturating_mul(12)),
        5 => json!(old.saturating_neg()),
        6 => json!(old as f64 + 0.5),
        7 => serde_json::from_str("1e300").unwrap(),
        _ => json!(ODD[dice.pick(ODD.len())]),
    }
}

fn odd_text(dice: &mut Dice) -> Value {
    const ODD: [&str; 22] = [
        "",
        " ",
        "\n\t",
        "0",
        "-1",
        "၁၂၃",
        "ကိုအောင်",
        "\u{0}",
        "a\u{0}b",
        "\u{200b}",
        "\u{202e}abc",
        "👨‍👩‍👧",
        "'; DROP TABLE sales; --",
        "%_%",
        "\\",
        "NaN",
        "null",
        "2026-02-30",
        "0001-01-01",
        "9999-12-31",
        "99999-01-01",
        "-4713-01-01",
    ];
    match dice.below(25) {
        0 => json!("x".repeat(1_000)),
        1 => json!("က".repeat(20_000)),
        2 => json!("1".repeat(400)),
        _ => json!(ODD[dice.pick(ODD.len())]),
    }
}

fn odd(dice: &mut Dice, old: &Value) -> Value {
    if dice.chance(20) {
        return match dice.below(7) {
            0 => Value::Null,
            1 => json!(true),
            2 => json!([]),
            3 => json!({}),
            4 => json!([old, old]),
            5 => odd_text(dice),
            _ => odd_number(dice, 1),
        };
    }
    match old {
        Value::Number(number) => odd_number(dice, number.as_i64().unwrap_or(1)),
        Value::Bool(yes) => json!(!yes),
        Value::String(_) => odd_text(dice),
        _ => odd_number(dice, 1),
    }
}

/// Changes one thing somewhere in the body.
fn spoil(dice: &mut Dice, body: &mut Value, fields: &[(String, Value)]) {
    match body {
        Value::Object(map) => {
            if map.is_empty() || dice.chance(12) {
                // A field that belongs to another kind of request, or that was left out.
                let (name, value) = &fields[dice.pick(fields.len())];
                map.insert(name.clone(), value.clone());
                return;
            }
            let name = map.keys().nth(dice.pick(map.len())).unwrap().clone();
            if dice.chance(8) {
                map.remove(&name);
                return;
            }
            let deep = matches!(&map[&name], Value::Object(_) | Value::Array(_));
            let old = map.get_mut(&name).unwrap();
            match deep && dice.chance(85) {
                true => spoil(dice, old, fields),
                false => *old = odd(dice, old),
            }
        }
        Value::Array(items) if !items.is_empty() => {
            let at = dice.pick(items.len());
            match dice.below(10) {
                0 => items.push(items[at].clone()),
                1 => drop(items.remove(at)),
                2 if items.len() < 50 => {
                    let many = vec![items[at].clone(); 700];
                    items.extend(many);
                }
                _ => match items[at].is_object() {
                    true => spoil(dice, &mut items[at], fields),
                    false => items[at] = odd(dice, &items[at].clone()),
                },
            }
        }
        other => *other = odd(dice, &other.clone()),
    }
}

fn spoil_path(dice: &mut Dice, path: &mut String) {
    let parts: Vec<&str> = path.split('/').collect();
    let numbers = parts.iter().enumerate();
    let numbers = numbers.filter(|(_, part)| part.parse::<i64>().is_ok());
    let places: Vec<usize> = numbers.map(|(at, _)| at).collect();
    if places.is_empty() {
        return;
    }
    const ODD: [&str; 12] = [
        "0",
        "-1",
        "1",
        "2",
        "3",
        "4",
        "9223372036854775807",
        "9223372036854775808",
        "1.5",
        "x",
        "%00",
        "%E1%80%81",
    ];
    let at = places[dice.pick(places.len())];
    let mut parts: Vec<String> = parts.into_iter().map(str::to_owned).collect();
    parts[at] = ODD[dice.pick(ODD.len())].to_owned();
    *path = parts.join("/");
}

fn all_fields(asks: &[Ask]) -> Vec<(String, Value)> {
    fn walk(value: &Value, found: &mut BTreeMap<String, Value>) {
        match value {
            Value::Object(map) => {
                for (name, value) in map {
                    found.entry(name.clone()).or_insert_with(|| value.clone());
                    walk(value, found);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, found)),
            _ => {}
        }
    }
    let mut found = BTreeMap::new();
    asks.iter().for_each(|ask| walk(&ask.body, &mut found));
    found.into_iter().collect()
}

/// Every list, report and voucher, with numbers that exist.
fn looks() -> Vec<String> {
    let source = include_str!("../src/lib.rs");
    let mut found = Vec::new();
    for piece in source.split(".route(").skip(1) {
        let path = piece.split('"').nth(1).unwrap();
        if !piece.split(".route").next().unwrap().contains("get(") || path == "/outbox" {
            continue;
        }
        let path = path
            .replace("{kind}", "customers")
            .replace("{product}", "1")
            .replace("{number}", "1");
        for id in 1..=if path.contains("{id}") { 3 } else { 1 } {
            let path = path.replace("{id}", &id.to_string());
            for filter in [
                "",
                "?from=2000-01-01&to=2100-01-01",
                "?shop_id=2&q=1",
                // The days of the bank need one way of paying.
                "?method_id=2",
            ] {
                found.push(format!("{path}{filter}"));
            }
        }
    }
    found
}

/// Every path that the API guide marks with **key**: a second sending must be harmless there.
fn promised() -> BTreeSet<String> {
    let guide = include_str!("../docs/api.md");
    let mut marked = BTreeSet::new();
    let mut before = String::new();
    for text in guide.split("` **key**") {
        let written = text.rsplit('`').next().unwrap();
        if let Some(path) = written.strip_prefix("POST ") {
            before = path.to_owned();
        } else if let (true, Some((up, _))) = (written.starts_with('/'), before.rsplit_once('/')) {
            // `/orders/{id}/start` and then only `/finish`.
            before = format!("{up}{written}");
        } else {
            continue;
        }
        marked.insert(before.clone());
    }
    assert!(marked.len() > 50, "the guide marks only {marked:?}");
    marked
}

/// `/sales/12/receipts?x=1` as the guide writes it: `/sales/{id}/receipts`.
fn route(path: &str) -> String {
    let path = path.split('?').next().unwrap();
    let parts = path.split('/').map(|part| match part.parse::<i64>() {
        Ok(_) => "{id}",
        Err(_) => part,
    });
    parts.collect::<Vec<_>>().join("/")
}

struct Seat<'a> {
    world: &'a World,
    asks: &'a [Ask],
    fields: &'a [(String, Value)],
    looks: &'a [String],
    promised: &'a BTreeSet<String>,
    runtime: tokio::runtime::Runtime,
}

#[derive(Default)]
struct Count {
    asked: u64,
    accepted: u64,
    /// Sent again with a key that the server had kept.
    keyed: u64,
    refused: BTreeMap<String, u64>,
    slowest: Duration,
}

/// What went wrong, and everything that was accepted before it.
type Fault = String;

fn short(value: &Value) -> String {
    let text = value.to_string();
    match text.char_indices().nth(600) {
        Some((end, _)) => format!("{}… ({} bytes)", &text[..end], text.len()),
        None => text,
    }
}

impl Seat<'_> {
    fn send(&self, shops: &Copy, key: &str, ask: &Ask, count: &mut Count) -> Answer {
        let began = Instant::now();
        let sent = shops.send(key, ask);
        let answer = self.runtime.block_on(async {
            // In a task, so that a panic is a fault to report.
            let task = tokio::spawn(sent);
            match tokio::time::timeout(4 * SLOW, task).await {
                Ok(Ok(answer)) => answer,
                Ok(Err(panic)) => Answer {
                    status: 599,
                    body: json!(panic.to_string()),
                },
                Err(_) => Answer {
                    status: 598,
                    body: json!("no answer"),
                },
            }
        });
        let took = began.elapsed();
        count.slowest = count.slowest.max(took);
        match took > SLOW && answer.status < 500 {
            true => Answer {
                status: 597,
                body: json!(format!("slow, {took:?}")),
            },
            false => answer,
        }
    }

    /// One copy of the shops, until enough was accepted or asked.
    fn round(&self, seed: u64, upto: u64, count: &mut Count) -> Result<(), Fault> {
        let mut dice = Dice::new(seed);
        let shops = self.world.copy();
        let mut book = Client::connect(&shops.address, NoTls).unwrap();
        let plant = std::env::var("HOSTILE_PLANT").unwrap_or_default();
        let (mut accepted, mut story) = (0, String::new());
        let mut asked = 0;
        while accepted < ROUND && asked < upto {
            asked += 1;
            count.asked += 1;
            let mut ask = self.asks[dice.pick(self.asks.len())].clone();
            if dice.chance(97) {
                for _ in 0..=dice.below(3) * dice.below(2) {
                    spoil(&mut dice, &mut ask.body, self.fields);
                }
            }
            if dice.chance(15) {
                spoil_path(&mut dice, &mut ask.path);
            }
            if dice.chance(10) {
                ask.who = dice.pick(7);
            }
            book.batch_execute("TRUNCATE lab.touched").unwrap();
            let key = format!("{seed}-{asked}");
            let answer = self.send(&shops, &key, &ask, count);
            let line = format!(
                "{} as {}: {} {} {} -> {} {}",
                ask.name,
                ask.who,
                ask.method,
                ask.path,
                short(&ask.body),
                answer.status,
                short(&answer.body)
            );
            let before = story.clone();
            let fault =
                |what: &str| Err(format!("{what}, seed {seed}\n{line}\nbefore it:\n{before}"));
            if answer.status >= 500 {
                return fault("a fault of the server");
            }
            if plant == "trace" && answer.status == 422 && asked > 50 {
                book.batch_execute("UPDATE stock SET qty = qty").unwrap();
            }
            let traces = self.traces(&mut book);
            if !answer.worked() {
                if !traces.is_empty() {
                    return fault(&format!("refused, but written: {traces}"));
                }
                let why = answer.body["error"].as_str().unwrap_or("no reason");
                *count
                    .refused
                    .entry(format!("{} {why}", answer.status))
                    .or_default() += 1;
                continue;
            }
            accepted += 1;
            count.accepted += 1;
            writeln!(story, "{line}").unwrap();
            if plant == "sum" && accepted == 20 {
                book.batch_execute(
                    "UPDATE stock SET value_cents = value_cents + 1 WHERE value_cents > 0",
                )
                .unwrap();
            }
            if dice.chance(20) {
                // Sent again with the same key. Where the server keeps the key, this gives the same
                // answer or a refusal, and writes nothing at all.
                let keyed = book
                    .query_opt("SELECT 1 FROM requests WHERE key LIKE '%' || $1", &[&key])
                    .unwrap()
                    .is_some();
                count.keyed += u64::from(keyed);
                let forgets = plant == "forget" && ask.path == "/expenses";
                if ask.method == "POST"
                    && self.promised.contains(&route(&ask.path))
                    && (!keyed || forgets)
                {
                    return fault("accepted, but its key was not kept");
                }
                book.batch_execute("TRUNCATE lab.touched").unwrap();
                let once_more = match plant == "twice" && ask.path.ends_with("/receipts") {
                    true => format!("{key}-other"),
                    false => key,
                };
                let again = self.send(&shops, &once_more, &ask, count);
                let traces = self.traces(&mut book);
                if again.status >= 500 {
                    return fault(&format!("sent again: {} {}", again.status, again.body));
                }
                if (keyed || !again.worked()) && !traces.is_empty() {
                    return fault(&format!("sent again and written again: {traces}"));
                }
                if keyed && again.worked() && again.body != answer.body {
                    return fault(&format!("sent again, another answer: {}", again.body));
                }
            }
        }
        let problems = ops::check(&shops.address)
            .unwrap_or_else(|error| vec![format!("check itself failed: {error}")]);
        if !problems.is_empty() {
            return Err(format!(
                "does not add up, seed {seed}: {problems:?}\nbefore it:\n{story}"
            ));
        }
        for path in self.looks {
            let look = Ask {
                name: "look",
                who: 1,
                method: "GET",
                path: path.clone(),
                body: Value::Null,
            };
            let answer = self.send(&shops, "", &look, count);
            let bank = path.starts_with("/bank-day") && path.ends_with("?method_id=2");
            if answer.status >= 500 || (bank && !answer.worked()) {
                return Err(format!(
                    "can no longer be opened, seed {seed}: {path} -> {} {}\nbefore it:\n{story}",
                    answer.status, answer.body
                ));
            }
        }
        Ok(())
    }

    fn traces(&self, book: &mut Client) -> String {
        let rows = book
            .query(
                "SELECT name, COUNT(*) FROM lab.touched GROUP BY name ORDER BY name",
                &[],
            )
            .unwrap();
        let rows = rows
            .iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, i64>(1)));
        let rows = rows.filter(|(name, _)| !NO_TRACE.contains(&name.as_str()));
        let rows: Vec<String> = rows.map(|(name, many)| format!("{name} {many}")).collect();
        rows.join(", ")
    }
}

#[tokio::test]
async fn whatever_is_sent_nothing_breaks() {
    let world = World::open().await;
    world.db.run(LISTEN);
    let asks = world.changes();
    world.close();
    let (fields, looks, promised) = (all_fields(&asks), looks(), promised());
    assert!(looks.len() > 200, "only {} lists", looks.len());
    let wanted = set("HOSTILE_ASKS", 1_500);
    let first = set("HOSTILE_SEED", 1);
    let next = AtomicU64::new(first);
    let (done, faults) = (Mutex::new(Count::default()), Mutex::new(BTreeMap::new()));
    let seats = std::thread::available_parallelism().map_or(4, |cores| cores.get());
    std::thread::scope(|scope| {
        for _ in 0..seats {
            scope.spawn(|| {
                let seat = Seat {
                    world: &world,
                    asks: &asks,
                    fields: &fields,
                    looks: &looks,
                    promised: &promised,
                    runtime: tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .build()
                        .unwrap(),
                };
                while done.lock().unwrap().asked < wanted {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    let mut count = Count::default();
                    let end = seat.round(seed, wanted.min(1_500), &mut count);
                    let mut all = done.lock().unwrap();
                    all.asked += count.asked;
                    all.accepted += count.accepted;
                    all.keyed += count.keyed;
                    all.slowest = all.slowest.max(count.slowest);
                    for (why, many) in count.refused {
                        *all.refused.entry(why).or_default() += many;
                    }
                    drop(all);
                    if let Err(fault) = end {
                        // The same fault again adds nothing. Its first lines say which one it is.
                        let kind: String = fault
                            .split(", seed")
                            .next()
                            .unwrap()
                            .chars()
                            .chain(fault.lines().nth(1).unwrap_or("").chars().take(40))
                            .collect();
                        let mut faults = faults.lock().unwrap();
                        let (many, _) = faults.entry(kind).or_insert((0, fault));
                        *many += 1;
                    }
                }
            });
        }
    });
    let (done, faults) = (done.into_inner().unwrap(), faults.into_inner().unwrap());
    println!(
        "{} asked, {} accepted, {} sent again with a kept key, slowest {:?}, refused for {} reasons: {:?}",
        done.asked,
        done.accepted,
        done.keyed,
        done.slowest,
        done.refused.len(),
        done.refused
    );
    for (many, fault) in faults.values() {
        println!("\n===== {many} times: {fault}");
    }
    assert!(done.keyed > 0 && done.refused.len() > 10);
    assert!(faults.is_empty(), "{} kinds of faults", faults.len());
}
