//! The connection to the database breaks at every step of every kind of voucher, before the
//! database hears of the step and after it did it. The till then sends the voucher again
//! with the same key, as the API guide says. It has to be there once: not twice, not half.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::lab::{Answer, Ask, Copy, OLD_FILES, Plan, World, difference, until};
use embryo_lite::ops;

/// Changes without a key. Sent again after they worked, they are refused, and change nothing.
const REFUSED_AGAIN: &[(&str, &str)] = &[
    ("let someone leave", "already_answered"),
    (
        "agree to a badge scanned while the server was away",
        "already_answered",
    ),
    ("deliver owed goods", "not_open"),
    ("undo a bank statement", "already_undone"),
    ("undo a match", "already_undone"),
    ("cancel an order", "not_open"),
    ("accept a counted shelf", "not_open"),
    ("hand over an order", "not_open"),
    ("deliver an order", "not_open"),
    ("cancel a delivery", "not_open"),
    ("cancel owed goods", "not_open"),
    ("cancel an arrival", "not_open"),
    ("throw a parked sale away", "not_found"),
    ("delete a product group", "not_found"),
    ("delete a subgroup", "not_found"),
];

/// Sends a voucher until somebody knows what became of it, as a till does.
async fn insist(shops: &Copy, ask: &Ask) -> Answer {
    for _ in 0..50 {
        let answer = shops.send("voucher", ask).await;
        if answer.status < 500 {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{}: no answer", ask.name);
}

/// Returns at how many steps the connection was cut.
fn cut_everywhere(world: &World, ask: &Ask) -> usize {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let calm = world.copy();
        let right = calm.send("voucher", ask).await;
        assert!(right.worked(), "{}: {right:?}", ask.name);
        let right = calm.content();
        let mut cuts = 0;
        for plan in [Plan::CutBefore, Plan::CutAfter] {
            for step in 0.. {
                let shops = world.copy();
                shops.gate.set(plan(step));
                let answer = insist(&shops, ask).await;
                let place = format!("{}, {:?}", ask.name, plan(step));
                if !shops.gate.was_reached() {
                    break;
                }
                let refusal = REFUSED_AGAIN.iter().find(|(name, _)| *name == ask.name);
                assert!(
                    answer.worked() || refusal.is_some_and(|(_, why)| answer.body["error"] == *why),
                    "{place}: {answer:?}"
                );
                let content = shops.content();
                assert!(
                    content == right,
                    "{place}:\n{}",
                    difference(&right, &content)
                );
                assert_eq!(
                    ops::check(&shops.address).unwrap(),
                    Vec::<String>::new(),
                    "{place}"
                );
                cuts += 1;
            }
        }
        cuts
    })
}

#[tokio::test]
#[ignore = "takes long: cargo test --test faults -- --ignored"]
async fn a_broken_connection_never_loses_doubles_or_halves_a_voucher() {
    let world = World::open().await;
    let changes = common::lab::share(world.changes(), "FAULTS_PART");
    world.close();
    let (next, cuts) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..common::lab::at_a_time() {
            scope.spawn(|| {
                while let Some(ask) = changes.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let made = cut_everywhere(&world, ask);
                    assert!(made > 6, "{}: only {made} steps", ask.name);
                    println!("{}: {made} cuts", ask.name);
                    cuts.fetch_add(made, Ordering::Relaxed);
                }
            });
        }
    });
    println!("{} cuts in all", cuts.into_inner());
}

/// Somebody runs the command again after it failed. Until then the old vouchers are there, all of
/// them, or the new ones, if only the answer was lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_connection_never_halves_a_file_of_the_program_before() {
    let world = World::open().await;
    world.close();
    for kind in OLD_FILES {
        cut_a_file_everywhere(&world, kind).await;
    }
}

async fn cut_a_file_everywhere(world: &World, kind: &'static str) {
    let calm = world.copy();
    let before = calm.content();
    assert_eq!(calm.import_old(kind, "X").await, Ok(6));
    let right = calm.content();
    assert_ne!(before, right);
    let mut cuts = 0;
    for plan in [Plan::CutBefore, Plan::CutAfter] {
        for step in 0.. {
            let shops = world.copy();
            shops.gate.set(plan(step));
            let first = shops.import_old(kind, "X").await;
            if !shops.gate.was_reached() {
                assert_eq!(first, Ok(6));
                break;
            }
            let left = shops.content();
            let place = format!("{kind} {:?}: {first:?}", plan(step));
            assert!(
                left == right || (first.is_err() && left == before),
                "{place}:\n{}",
                difference(&before, &left)
            );
            assert_eq!(shops.import_old(kind, "X").await, Ok(6), "{place}");
            let content = shops.content();
            assert!(
                content == right,
                "{place}:\n{}",
                difference(&right, &content)
            );
            assert_eq!(
                ops::check(&shops.address).unwrap(),
                Vec::<String>::new(),
                "{place}"
            );
            cuts += 1;
        }
    }
    println!("{cuts} cuts");
    assert!(cuts > 12, "only {cuts} cuts");
}

/// When the line is silent, the counter app sends the same request over a new connection while the
/// first may still be under way. It does so for these paths, and for all that end in `/receipts`.
/// Whoever takes the key away from one of them has to take it out of the app first.
const SENT_BESIDE: [&str; 11] = [
    "/sales",
    "/offline-sales",
    "/returns",
    "/purchases",
    "/purchase-returns",
    "/transfers",
    "/cash-moves",
    "/cash-counts",
    "/expenses",
    "/orders",
    "/stock-checks",
];

#[tokio::test(flavor = "multi_thread")]
async fn what_the_app_sends_twice_at_once_is_done_once() {
    let world = World::open().await;
    let mut changes = world.changes();
    world.close();
    changes
        .retain(|ask| SENT_BESIDE.contains(&ask.path.as_str()) || ask.path.ends_with("/receipts"));
    changes.push(Ask {
        name: "write an order",
        who: common::lab::OWNER_IN[0],
        method: "POST",
        path: "/orders".into(),
        body: serde_json::json!({ "customer_id": 1, "lines": [{ "product_id": 1, "qty": 2 }] }),
    });
    for path in SENT_BESIDE {
        assert!(changes.iter().any(|ask| ask.path == path), "{path}");
    }
    let mut met = std::collections::BTreeSet::new();
    for ask in &changes {
        let calm = world.copy();
        let alone = calm.send("same", ask).await;
        assert!(alone.worked(), "{}: {alone:?}", ask.name);
        let right = calm.content();
        // The first has been taken for new, and is not saved yet.
        let mut shops = world.copy();
        shops.gate.set(Plan::StopBefore(5));
        let one = tokio::spawn(shops.send("same", ask));
        until("stopping the first", || {
            shops.gate.was_reached() || one.is_finished()
        })
        .await;
        let two = tokio::spawn(shops.send("same", ask));
        let began = std::time::Instant::now();
        until("running the second", || {
            let waits = shops.someone_waits();
            if waits {
                met.insert(ask.path.clone());
            }
            waits || two.is_finished() || began.elapsed() > Duration::from_millis(500)
        })
        .await;
        shops.gate.release();
        let (one, two) = (one.await.unwrap(), two.await.unwrap());
        assert!(one.worked() && two.worked(), "{}: {two:?}", ask.name);
        if ask.path != "/cash-counts" {
            // Its answer shows the day as it is by then.
            assert_eq!(one.body, two.body, "{}", ask.name);
        }
        let content = shops.content();
        assert!(
            content == right,
            "{}:\n{}",
            ask.name,
            difference(&right, &content)
        );
    }
    println!("{} kinds met on their way", met.len());
    assert!(met.len() > 8, "{met:?}");
}

/// While a sale is saved but not yet on the disk, a crash can still lose it. So whoever looks
/// is not shown it before it is there.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_shown_a_sale_that_a_crash_could_still_lose() {
    let world = World::open().await;
    let sale = world
        .changes()
        .into_iter()
        .find(|ask| ask.name == "sell below zero")
        .unwrap();
    world.close();
    let look = |path: &str| Ask {
        name: "look",
        who: 1,
        method: "GET",
        path: path.into(),
        body: serde_json::Value::Null,
    };
    let looks = [
        look("/sales"),
        look("/products/1/stock"),
        look("/reports/today"),
        look("/cash-day"),
        Ask {
            method: "POST",
            body: serde_json::json!({ "paths": ["/sales"] }),
            ..look("/together")
        },
    ];
    let mut waited = 0;
    for step in 0.. {
        let shops = world.copy();
        let mut before = Vec::new();
        for look in &looks {
            before.push(shops.send("", look).await.body);
        }
        let saved = shops.content();
        shops.gate.set(Plan::StopBefore(step));
        let selling = tokio::spawn(shops.send("held", &sale));
        until("stopping the sale", || {
            shops.gate.was_reached() || selling.is_finished()
        })
        .await;
        if !shops.gate.was_reached() {
            break;
        }
        let can_be_seen = shops.content() != saved;
        for (look, before) in looks.iter().zip(before) {
            let quick = Duration::from_millis(500);
            match tokio::time::timeout(quick, shops.send("", look)).await {
                Ok(answer) => assert_eq!(answer.body, before, "step {step}, {}", look.path),
                Err(_) => waited += usize::from(can_be_seen),
            }
        }
        shops.gate.release();
        assert!(selling.await.unwrap().worked());
    }
    assert!(waited >= looks.len(), "only {waited} waited");
}
