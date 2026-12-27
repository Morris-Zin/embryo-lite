//! Two vouchers at the same moment, in every way that matters. One is stopped before each
//! step it takes in the database, and the other one runs as far as it can meanwhile. The
//! books and both answers have to be the same as if one had come after the other.

mod common;

use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::lab::{Answer, Ask, Copy, Plan, World, difference, until};
use embryo_lite::ops;
use serde_json::{Value, json};

/// How long a voucher that nothing seems to stop gets to end.
const QUIET: Duration = Duration::from_millis(300);

/// What is left when both are done.
struct Outcome {
    /// The books, and what the people at the tills were told.
    content: String,
    /// Nothing showed that the second one waited for the first, and it did not end either.
    unclear: bool,
}

fn without_times(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                match name.as_str() {
                    "created_at" | "accepted_at" | "recorded_at" | "seen_at" | "at" => {
                        *value = json!(!value.is_null())
                    }
                    _ => without_times(value),
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(without_times),
        _ => {}
    }
}

/// An answer without the internal numbers of new rows, which depend on who asked first.
fn told(ask: &Ask, answer: &Answer) -> String {
    let mut body = answer.body.clone();
    if ask.method != "GET" && answer.worked() {
        if let Some(fields) = body.as_object_mut() {
            fields.remove("id");
            fields.remove("event_id");
        }
        if ask.path.starts_with("/cash-counts") {
            // Shows the day as it is a moment after the count, as the guide says.
            body = Value::Null;
        }
    }
    without_times(&mut body);
    format!("told {}: {} {body}\n", ask.name, answer.status)
}

fn outcome(shops: &Copy, both: [(&Ask, &Answer); 2]) -> Outcome {
    for (ask, answer) in both {
        assert!(answer.status < 500, "{}: {answer:?}", ask.name);
    }
    let mut content = shops.content();
    let mut answers = both.map(|(ask, answer)| told(ask, answer));
    answers.sort();
    content.extend(answers);
    Outcome {
        content,
        unclear: false,
    }
}

/// One after the other.
async fn in_turn(world: &World, [first, second]: [(&str, &Ask); 2]) -> Outcome {
    let shops = world.copy();
    let one = shops.send(first.0, first.1).await;
    let two = shops.send(second.0, second.1).await;
    outcome(&shops, [(first.1, &one), (second.1, &two)])
}

/// Stops `held` before a step while `other` runs. `None` when it has no such step.
async fn at_once(world: &World, held: &Ask, other: &Ask, step: u64) -> Option<Outcome> {
    let mut shops = world.copy();
    shops.gate.set(Plan::StopBefore(step));
    let one = tokio::spawn(shops.send("held", held));
    until("stopping the first voucher", || {
        shops.gate.was_reached() || one.is_finished()
    })
    .await;
    if !shops.gate.was_reached() {
        return None;
    }
    let two = tokio::spawn(shops.send("other", other));
    // It ends, or it waits for the one that is stopped. The server itself can make it wait
    // too, for a voucher that is saved but not on the disk yet. Nothing shows that.
    let began = Instant::now();
    let mut unclear = false;
    until("running the second voucher", || {
        unclear = began.elapsed() > QUIET;
        two.is_finished() || shops.someone_waits() || unclear
    })
    .await;
    shops.gate.release();
    let limit = Duration::from_secs(20);
    let one = tokio::time::timeout(limit, one).await.expect("stuck");
    let two = tokio::time::timeout(limit, two).await.expect("stuck");
    let (one, two) = (one.unwrap(), two.unwrap());
    let mut both = outcome(&shops, [(held, &one), (other, &two)]);
    both.unclear = unclear;
    assert_eq!(
        ops::check(&shops.address).unwrap(),
        Vec::<String>::new(),
        "{} stopped at {step}, {}",
        held.name,
        other.name
    );
    Some(both)
}

#[derive(Default)]
struct Tried {
    overlaps: usize,
    unclear: usize,
    /// Describes the first wrong one.
    wrong: Option<String>,
}

async fn compare(world: &World, held: &Ask, other: &Ask) -> Tried {
    let mut tried = Tried::default();
    let before = in_turn(world, [("held", held), ("other", other)]).await;
    let after = in_turn(world, [("other", other), ("held", held)]).await;
    for step in 0.. {
        let Some(both) = at_once(world, held, other, step).await else {
            assert!(tried.overlaps > 3, "{}: too few steps", held.name);
            return tried;
        };
        tried.overlaps += 1;
        tried.unclear += usize::from(both.unclear);
        if both.content != before.content && both.content != after.content {
            let mut text = format!(
                "\"{}\" stopped at step {step} for \"{}\"\n",
                held.name, other.name
            );
            for (order, serial) in [("this first", &before), ("this last", &after)] {
                let differs = difference(&serial.content, &both.content);
                writeln!(text, "compared with {order}:\n{differs}").unwrap();
            }
            tried.wrong = Some(text);
            return tried;
        }
    }
    unreachable!()
}

/// A change that is refused even when nobody is in the way would prove nothing below.
#[tokio::test]
async fn every_kind_of_change_works_when_it_is_alone() {
    let world = World::open().await;
    let changes = world.changes();
    world.close();
    let mut refused = Vec::new();
    for ask in &changes {
        let answer = world.copy().send("alone", ask).await;
        if !answer.worked() {
            refused.push(format!("{}: {answer:?}", ask.name));
        }
    }
    assert!(refused.is_empty(), "{}", refused.join("\n"));
}

#[tokio::test]
#[ignore = "takes long: cargo test --test overlap -- --ignored"]
async fn vouchers_at_the_same_moment_end_as_if_they_came_in_turn() {
    let world = World::open().await;
    let changes = world.changes();
    let others: Vec<Ask> = changes.iter().cloned().chain(world.looks()).collect();
    world.close();
    let pairs: Vec<(&Ask, &Ask)> = changes
        .iter()
        .flat_map(|held| others.iter().map(move |other| (held, other)))
        .collect();
    let pairs = common::lab::share(pairs, "OVERLAP_PART");
    let next = AtomicUsize::new(0);
    let all_tried = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..common::lab::at_a_time() {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap();
                while let Some((held, other)) = pairs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let tried = runtime.block_on(compare(&world, held, other));
                    if let Some(wrong) = &tried.wrong {
                        // At once, because the other pairs can take an hour.
                        println!("{wrong}");
                    }
                    all_tried.lock().unwrap().push(tried);
                }
            });
        }
    });
    let all_tried = all_tried.into_inner().unwrap();
    let overlaps: usize = all_tried.iter().map(|tried| tried.overlaps).sum();
    let unclear: usize = all_tried.iter().map(|tried| tried.unclear).sum();
    println!(
        "{} pairs, {overlaps} overlaps, {unclear} unclear",
        pairs.len()
    );
    let wrong: Vec<String> = all_tried
        .into_iter()
        .filter_map(|tried| tried.wrong)
        .collect();
    assert!(
        wrong.is_empty(),
        "{} wrong pairs\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// A file of old vouchers is stopped before each of its steps. A sale does not wait for it, and
/// another file for the same days is there as a whole or not at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_of_the_program_before_holds_up_no_sale_and_mixes_with_no_other_file() {
    let world = World::open().await;
    let sale = world
        .changes()
        .into_iter()
        .find(|ask| ask.name == "sell below zero")
        .unwrap();
    world.close();
    // Records are added and replace nothing, so two files with them do not meet.
    for kind in ["old-sales", "old-purchases"] {
        stop_a_file_everywhere(&world, kind, &sale).await;
    }
}

async fn stop_a_file_everywhere(world: &World, kind: &'static str, sale: &Ask) {
    let mut results = Vec::new();
    for name in ["X", "Y"] {
        let shops = world.copy();
        assert!(shops.send("sale", sale).await.worked());
        assert_eq!(shops.import_old(kind, name).await, Ok(6));
        results.push(shops.content());
    }
    let mut steps = 0;
    for step in 0.. {
        let mut shops = world.copy();
        shops.gate.set(Plan::StopBefore(step));
        let held = tokio::spawn(shops.import_old(kind, "X"));
        until("stopping the file", || {
            shops.gate.was_reached() || held.is_finished()
        })
        .await;
        if !shops.gate.was_reached() {
            break;
        }
        let limit = Duration::from_secs(20);
        let sold = tokio::time::timeout(limit, shops.send("sale", sale)).await;
        assert!(sold.expect("the sale waits").worked(), "step {step}");
        let other = tokio::spawn(shops.import_old(kind, "Y"));
        let began = Instant::now();
        until("running the other file", || {
            other.is_finished() || shops.someone_waits() || began.elapsed() > QUIET
        })
        .await;
        shops.gate.release();
        for file in [held, other] {
            let done = tokio::time::timeout(limit, file).await.expect("stuck");
            assert_eq!(done.unwrap(), Ok(6), "step {step}");
        }
        let content = shops.content();
        assert!(
            results.contains(&content),
            "step {step}:\n{}",
            difference(&results[0], &content)
        );
        steps += 1;
    }
    assert!(steps > 6, "only {steps} steps");
}
