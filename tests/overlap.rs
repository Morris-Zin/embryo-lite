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

/// Requests that change something, or look like it, and are not among the changes of
/// `World`. Only the ordinary tests cover them.
const NOT_OVERLAPPED: &[(&str, &str)] = &[
    // They look, and change no record of the shops.
    ("POST", "/products/likely"),
    ("POST", "/price-list/preview"),
    ("POST", "/purchases/preview"),
    ("POST", "/attendance/look"),
    // Signing in, and assistants, which only read and park.
    ("POST", "/mcp"),
    ("POST", "/login"),
    ("POST", "/logout"),
    ("POST", "/switch-shop"),
    ("PUT", "/password"),
    ("POST", "/authorize"),
    ("POST", "/token"),
    ("POST", "/agents"),
    ("POST", "/agents/{id}/end"),
    // New records that nobody else can know yet.
    ("POST", "/offline-pass"),
    ("POST", "/shops"),
    ("POST", "/staff"),
    ("POST", "/people"),
    ("POST", "/products"),
    ("POST", "/photos"),
    ("POST", "/short-names"),
    ("POST", "/parties/{kind}"),
    ("POST", "/payment-methods"),
    ("POST", "/bank-accounts"),
    ("POST", "/price-list/copies"),
    ("POST", "/parked"),
    ("POST", "/orders"),
    ("POST", "/owed-goods"),
    // Each answer has a new secret in it, so no two are the same.
    ("POST", "/people/{id}/badge"),
    // Changes to a record without goods or money in it.
    ("POST", "/offline-missing/{pass_id}/seen"),
    ("PUT", "/payment-methods/{id}"),
    ("PUT", "/bank-accounts/{id}"),
    ("PUT", "/short-names/{id}"),
    ("PUT", "/shops/{id}/hours"),
    ("POST", "/bank-matches/find"),
];

/// Whether a path such as "/sales/7/receipts" belongs to "/sales/{id}/receipts".
fn is_of(path: &str, route: &str) -> bool {
    let path = path.split('?').next().unwrap();
    path.split('/').count() == route.split('/').count()
        && (path.split('/').zip(route.split('/')))
            .all(|(part, name)| part == name || name.starts_with('{'))
}

/// Every request that changes something is an example or named above, and not both.
fn nothing_is_forgotten(changes: &[Ask]) {
    let routes: Vec<_> = (common::real_routes().into_iter())
        .filter(|(method, _)| method != "GET")
        .collect();
    let (mut forgotten, mut needless) = (Vec::new(), Vec::new());
    for (method, route) in &routes {
        let overlapped =
            (changes.iter()).any(|ask| ask.method == method.as_str() && is_of(&ask.path, route));
        match (overlapped, NOT_OVERLAPPED.contains(&(method, route))) {
            (false, false) => forgotten.push(format!("{method} {route}")),
            (true, true) => needless.push(format!("{method} {route}")),
            _ => {}
        }
    }
    for &(method, route) in NOT_OVERLAPPED {
        if !routes.contains(&(method.to_owned(), route.to_owned())) {
            needless.push(format!("{method} {route}"));
        }
    }
    assert!(
        forgotten.is_empty(),
        "add an example to `wanted` in tests/common/lab.rs, so that it is cut off and \
         overlapped, or name it in NOT_OVERLAPPED if that proves nothing: {forgotten:?}"
    );
    assert!(
        needless.is_empty(),
        "take these out of NOT_OVERLAPPED: {needless:?}"
    );
}

/// A change that is refused even when nobody is in the way would prove nothing below.
#[tokio::test]
async fn every_kind_of_change_works_when_it_is_alone() {
    let world = World::open().await;
    let changes = world.changes();
    world.close();
    nothing_is_forgotten(&changes);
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
