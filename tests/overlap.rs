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
}

fn without_times(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                match name.as_str() {
                    "created_at" | "accepted_at" => *value = json!(!value.is_null()),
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
    let mut content = shops.content();
    let mut answers = both.map(|(ask, answer)| told(ask, answer));
    answers.sort();
    content.extend(answers);
    Outcome { content }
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
    until("running the second voucher", || {
        two.is_finished() || shops.someone_waits() || began.elapsed() > QUIET
    })
    .await;
    shops.gate.release();
    let limit = Duration::from_secs(20);
    let one = tokio::time::timeout(limit, one).await.expect("stuck");
    let two = tokio::time::timeout(limit, two).await.expect("stuck");
    let (one, two) = (one.unwrap(), two.unwrap());
    let both = outcome(&shops, [(held, &one), (other, &two)]);
    assert_eq!(
        ops::check(&shops.address).unwrap(),
        Vec::<String>::new(),
        "{} stopped at {step}, {}",
        held.name,
        other.name
    );
    Some(both)
}

/// Returns how many overlaps were tried, and describes the first wrong one.
async fn compare(world: &World, held: &Ask, other: &Ask) -> (usize, Option<String>) {
    let before = in_turn(world, [("held", held), ("other", other)]).await;
    let after = in_turn(world, [("other", other), ("held", held)]).await;
    for step in 0.. {
        let Some(both) = at_once(world, held, other, step).await else {
            return (step as usize, None);
        };
        if both.content != before.content && both.content != after.content {
            let mut text = format!(
                "\"{}\" stopped at step {step} for \"{}\"\n",
                held.name, other.name
            );
            for (order, serial) in [("this first", &before), ("this last", &after)] {
                let differs = difference(&serial.content, &both.content);
                writeln!(text, "compared with {order}:\n{differs}").unwrap();
            }
            return (step as usize + 1, Some(text));
        }
    }
    unreachable!()
}

/// `OVERLAP_PART=2/5` runs the second fifth of all pairs, to spread them over machines.
fn part() -> (usize, usize) {
    let part = std::env::var("OVERLAP_PART").unwrap_or_else(|_| "1/1".to_owned());
    let (this, all) = part.split_once('/').unwrap();
    (this.parse::<usize>().unwrap() - 1, all.parse().unwrap())
}

#[tokio::test]
#[ignore = "takes long: cargo test --test overlap -- --ignored"]
async fn vouchers_at_the_same_moment_end_as_if_they_came_in_turn() {
    let world = World::open().await;
    let changes = world.changes();
    let others: Vec<Ask> = changes.iter().cloned().chain(world.looks()).collect();
    world.close();
    let (this, all) = part();
    let pairs: Vec<(&Ask, &Ask)> = changes
        .iter()
        .flat_map(|held| others.iter().map(move |other| (held, other)))
        .enumerate()
        .filter(|(number, _)| number % all == this)
        .map(|(_, pair)| pair)
        .collect();
    let (next, tried) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let wrong = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |cores| cores.get()) {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap();
                while let Some((held, other)) = pairs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let (count, found) = runtime.block_on(compare(&world, held, other));
                    tried.fetch_add(count, Ordering::Relaxed);
                    if let Some(found) = found {
                        wrong.lock().unwrap().push(found);
                    }
                }
            });
        }
    });
    println!("{} pairs, {} overlaps", pairs.len(), tried.into_inner());
    let wrong = wrong.into_inner().unwrap();
    assert!(
        wrong.is_empty(),
        "{} wrong pairs\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
