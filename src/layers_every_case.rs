//! Every short history of a product on one shelf, for `layers`. Not in the program.
//!
//! The rule is written down a second time below, as simply as possible and without layers that
//! become one. After every step of every history both must hold the same goods and value.

use std::collections::VecDeque;

use crate::layers::{Cost, Held, Layers};
use crate::money;

/// What goods cost that were sold before anything was known about them.
const KNOWN: Cost = (3, 7);

#[derive(Clone, Copy, Debug)]
enum Step {
    In(Cost),
    Out(i64),
    /// The goods that left last come back, at what they left for.
    Back,
}

/// The rule in its simplest form: one lot for everything that ever came in.
#[derive(Clone, Default)]
struct Plain {
    lots: VecDeque<Cost>,
    early: Cost,
}

impl Plain {
    fn put(&mut self, goods: &[Cost]) -> i64 {
        let mut difference = 0;
        let mut goods: VecDeque<Cost> = goods.to_vec().into();
        // All that was sold early and is covered now, at one time.
        let covered = goods.iter().map(|lot| lot.0).sum::<i64>().min(self.early.0);
        if covered > 0 {
            let assumed = self.early.1 * covered / self.early.0;
            let real: i64 = Self::oldest(&mut goods, covered)
                .iter()
                .map(|lot| lot.1)
                .sum();
            self.early = (self.early.0 - covered, self.early.1 - assumed);
            difference = assumed - real;
        }
        self.lots.extend(goods);
        difference
    }

    fn take(&mut self, qty: i64) -> Vec<Cost> {
        let mut taken = Self::oldest(&mut self.lots, qty);
        let short = qty - taken.iter().map(|lot| lot.0).sum::<i64>();
        if short > 0 {
            let value = KNOWN.1 * short / KNOWN.0;
            self.early = (self.early.0 + short, self.early.1 + value);
            taken.push((short, value));
        }
        taken
    }

    fn oldest(lots: &mut VecDeque<Cost>, mut qty: i64) -> Vec<Cost> {
        let mut taken = Vec::new();
        while qty > 0
            && let Some((held, value)) = lots.pop_front()
        {
            let part = held.min(qty);
            let cost = value * part / held;
            taken.push((part, cost));
            if part < held {
                lots.push_front((held - part, value - cost));
            }
            qty -= part;
        }
        taken
    }
}

fn total<'a>(lots: impl IntoIterator<Item = &'a Cost>) -> Cost {
    lots.into_iter()
        .fold((0, 0), |sum, lot| (sum.0 + lot.0, sum.1 + lot.1))
}

#[derive(Clone, Default)]
struct Shelf {
    real: Held,
    plain: Plain,
    left: (Layers, Vec<Cost>),
    /// All that came in, less all that went out, less what was booked as a difference.
    books: Cost,
}

impl Shelf {
    fn step(&mut self, step: Step) {
        match step {
            Step::In((qty, value)) => {
                let difference = self.real.put(&Layers::one(qty, value));
                assert_eq!(difference, self.plain.put(&[(qty, value)]));
                self.books = (self.books.0 + qty, self.books.1 + value + difference);
            }
            Step::Out(qty) => {
                let taken = self.real.take(qty, || Some(KNOWN)).unwrap();
                let plain = self.plain.take(qty);
                assert_eq!((taken.qty(), taken.value()), total(&plain));
                assert_eq!(taken.qty(), qty);
                self.books = (self.books.0 - qty, self.books.1 - taken.value());
                self.left = (taken, plain);
            }
            Step::Back => {
                let (goods, plain) = std::mem::take(&mut self.left);
                let difference = self.real.put(&goods);
                assert_eq!(difference, self.plain.put(&plain));
                self.books.0 += goods.qty();
                self.books.1 += goods.value() + difference;
            }
        }
        let (held, plain) = (&self.real, &self.plain);
        let expected = total(&plain.lots);
        assert_eq!(held.qty(), expected.0 - plain.early.0);
        assert_eq!(held.value(), expected.1 - plain.early.1);
        assert_eq!((held.qty(), held.value()), self.books);
        assert!(held.layers.iter().all(|(qty, value)| qty > 0 && value >= 0));
        assert_eq!(held.layers.is_empty(), held.qty() <= 0);
        // What the database keeps is enough to go on from.
        let stored = Held::stored(held.qty(), held.value(), &held.layers.numbers());
        assert_eq!(&stored, held);
    }
}

fn try_all(shelf: &Shelf, steps: &[Step], further: usize, tried: &mut u64) {
    for step in steps {
        let mut next = shelf.clone();
        next.step(*step);
        *tried += 1;
        if further > 1 {
            try_all(&next, steps, further - 1, tried);
        }
    }
}

#[test]
fn every_short_history_costs_what_the_rule_says() {
    let mut steps = vec![Step::Back];
    steps.extend((1..=3).flat_map(|qty| (0..=4).map(move |value| Step::In((qty, value)))));
    steps.extend((1..=4).map(Step::Out));
    let mut tried = 0;
    try_all(&Shelf::default(), &steps, 5, &mut tried);
    assert_eq!(tried, (1..=5).map(|n| 20_u64.pow(n)).sum::<u64>());
}

#[test]
fn every_small_amount_is_split_fairly_to_the_last_cent() {
    let mut tried = 0;
    for total in 0..=12_i64 {
        for number in 0..7_i64.pow(4) {
            let weights: Vec<i64> = (0..4).map(|place| number / 7_i64.pow(place) % 7).collect();
            let whole: i64 = weights.iter().sum();
            let parts = money::allocate(total, &weights);
            tried += 1;
            if whole == 0 {
                assert_eq!(parts, [0; 4]);
                continue;
            }
            assert_eq!(parts.iter().sum::<i64>(), total);
            for (part, weight) in parts.iter().zip(&weights) {
                // Less than one cent from the exact share, and nothing for nothing.
                assert!((part * whole - total * weight).abs() < whole);
                assert!(*weight > 0 || *part == 0);
            }
        }
    }
    assert_eq!(tried, 13 * 7_i64.pow(4));
}
