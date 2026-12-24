//! A difference that was found on the shelf is never corrected twice.
//!
//! Tries every order of three steps of counting, correcting, selling and linking, and every
//! order of four in which something can happen between counting and saving the count.
//! `SHELF_STEPS=4` tries four of the first kind too, which takes two minutes. What is really on the shelf is known
//! here, and everybody counts right. So whenever the owner may correct what a count found, the
//! books must be right afterwards.

mod common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::lab::{Ask, CUP, CUP_BOX, Copy, World, id};
use embryo_lite::ops;
use serde_json::{Value, json};

const STEPS: [Step; 6] = [
    Step::Count,
    Step::ByHand,
    Step::Sell,
    Step::Link,
    Step::CorrectNewest,
    Step::CorrectOldest,
];

/// The same, but counting and saving the count are two steps.
const SLOWLY: [Step; 6] = [
    Step::Look,
    Step::Save,
    Step::ByHand,
    Step::Sell,
    Step::Link,
    Step::CorrectNewest,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Someone counts and saves it at once.
    Count,
    /// Someone counts, and saves it later.
    Look,
    /// The oldest count that is not saved yet.
    Save,
    /// The owner corrects the stock without looking at any count.
    ByHand,
    Sell,
    /// Makes a box of cups, or takes the link away again.
    Link,
    CorrectNewest,
    CorrectOldest,
}

struct Shelf {
    shops: Copy,
    asked: usize,
    really: i64,
    linked: bool,
    /// Every line of every count.
    lines: Vec<i64>,
    /// How many there were, and the newest movement then.
    counted: VecDeque<(i64, Value)>,
}

impl Shelf {
    async fn ask(&mut self, method: &'static str, path: &str, body: Value) -> (bool, Value) {
        let ask = Ask {
            name: "shelf",
            who: 1,
            method,
            path: path.to_owned(),
            body,
        };
        self.asked += 1;
        let answer = self
            .shops
            .send(&format!("shelf-{}", self.asked), &ask)
            .await;
        assert!(answer.status < 500, "{answer:?}");
        (answer.worked(), answer.body)
    }

    async fn in_the_books(&mut self) -> i64 {
        let path = format!("/products/{CUP}/stock");
        let (_, stock) = self.ask("GET", &path, Value::Null).await;
        let here = stock.as_array().unwrap().iter();
        let mut here = here.filter(|row| row["shop_id"] == 2);
        here.next().map_or(0, |row| row["qty"].as_i64().unwrap())
    }

    async fn look(&mut self) {
        let path = format!("/products?ids={CUP}&counting=true");
        let (_, shown) = self.ask("GET", &path, Value::Null).await;
        let mark = shown[0]["last_move"].clone();
        self.counted.push_back((self.really, mark));
    }

    async fn save(&mut self) {
        let Some((qty, mark)) = self.counted.pop_front() else {
            return;
        };
        let lines = json!([{ "product_id": CUP, "qty": qty, "last_move": mark }]);
        let (worked, answer) = self
            .ask("POST", "/stock-checks", json!({ "lines": lines }))
            .await;
        if !worked {
            // Something moved, so it has to be counted again.
            assert_eq!(answer["error"], "moved_since", "{answer}");
            return;
        }
        assert_eq!(qty, self.really, "an old count was saved");
        let (_, checks) = self.ask("GET", "/stock-checks", Value::Null).await;
        self.lines.push(id(&checks[0]["lines"][0]));
    }

    /// Returns whether the owner was allowed to correct a count.
    async fn step(&mut self, step: Step) -> bool {
        match step {
            Step::Count => {
                self.look().await;
                self.save().await;
            }
            Step::Look => self.look().await,
            Step::Save => self.save().await,
            Step::ByHand => {
                let seen = self.in_the_books().await;
                let difference = self.really - seen;
                if difference != 0 {
                    let body = json!({ "shop_id": 2, "product_id": CUP, "reason": "count",
                                       "qty_change": difference, "unit_cost_cents": 200,
                                       "seen_qty": seen });
                    let (worked, answer) = self.ask("POST", "/stock-adjustments", body).await;
                    assert!(worked, "{answer}");
                }
            }
            Step::Sell => {
                let body = json!({ "paid_cents": 1_000,
                                   "lines": [{ "product_id": CUP, "qty": 1 }] });
                let (worked, answer) = self.ask("POST", "/sales", body).await;
                assert!(worked, "{answer}");
                self.really -= 1;
            }
            Step::Link => {
                let body = match self.linked {
                    true => Value::Null,
                    false => json!({ "base_product_id": CUP, "units": 6 }),
                };
                let path = format!("/products/{CUP_BOX}/link");
                let (worked, answer) = self.ask("PUT", &path, body).await;
                assert!(worked, "{answer}");
                self.linked = !self.linked;
            }
            Step::CorrectNewest | Step::CorrectOldest => {
                let line = match step {
                    Step::CorrectNewest => self.lines.last(),
                    _ => self.lines.first(),
                };
                let Some(line) = line.copied() else {
                    return false;
                };
                let path = format!("/stock-check-lines/{line}/correct");
                let mut body = json!({ "came_since_qty": 0, "went_since_qty": 0,
                                       "unit_cost_cents": 200 });
                let (mut worked, answer) = self.ask("POST", &path, body.clone()).await;
                if answer["error"] == "goods_moved" {
                    // The owner looks at what moved, and corrects all the same.
                    for field in ["came_since_qty", "went_since_qty"] {
                        body[field] = answer["detail"][field].clone();
                    }
                    worked = self.ask("POST", &path, body).await.0;
                }
                return worked;
            }
        }
        false
    }
}

/// Returns how many corrections were allowed.
async fn try_out(world: &World, found: i64, steps: &[Step]) -> usize {
    let mut shelf = Shelf {
        shops: world.copy(),
        asked: 0,
        really: 0,
        linked: false,
        lines: Vec::new(),
        counted: VecDeque::new(),
    };
    // Enough cups to sell some and still miss some.
    let cups = json!({ "shop_id": 2, "product_id": CUP, "reason": "opening", "qty_change": 9,
                       "unit_cost_cents": 200, "seen_qty": shelf.in_the_books().await });
    let (worked, answer) = shelf.ask("POST", "/stock-adjustments", cups).await;
    assert!(worked, "{answer}");
    shelf.really = shelf.in_the_books().await + found;
    let mut corrected = 0;
    for step in steps {
        if shelf.step(*step).await {
            corrected += 1;
            let books = shelf.in_the_books().await;
            assert_eq!(books, shelf.really, "{found:+} on the shelf, {steps:?}");
        }
    }
    let wrong = ops::check(&shelf.shops.address).unwrap();
    assert!(wrong.is_empty(), "{steps:?}: {wrong:?}");
    corrected
}

/// Tries every order of so many steps in which something can be corrected at all.
async fn every_order(steps: &[Step], longest: u32, can_correct: fn(&[Step]) -> bool) {
    let world = World::open().await;
    world.close();
    let orders = steps.len().pow(longest);
    let (next, corrected) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap();
                loop {
                    let number = next.fetch_add(1, Ordering::Relaxed);
                    if number >= 2 * orders {
                        break;
                    }
                    let found = if number < orders { 3 } else { -1 };
                    let order: Vec<Step> = (0..longest)
                        .map(|place| steps[number / steps.len().pow(place) % steps.len()])
                        .collect();
                    if can_correct(&order) {
                        let count = runtime.block_on(try_out(&world, found, &order));
                        corrected.fetch_add(count, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let corrected = corrected.into_inner();
    println!("{corrected} corrections");
    assert!(corrected > 20, "only {corrected}");
}

#[tokio::test]
async fn one_difference_is_never_corrected_twice() {
    let longest = std::env::var("SHELF_STEPS").map_or(3, |steps| steps.parse().unwrap());
    every_order(&STEPS, longest, |order| order.contains(&Step::Count)).await;
}

#[tokio::test]
async fn nothing_that_moves_during_a_count_is_taken_for_a_difference() {
    every_order(&SLOWLY, 4, |order| {
        let look = order.iter().position(|step| *step == Step::Look);
        let save = order.iter().rposition(|step| *step == Step::Save);
        look.is_some_and(|look| save > Some(look)) && order.contains(&Step::CorrectNewest)
    })
    .await;
}
