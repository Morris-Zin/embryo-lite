//! Proofs about the order and the cost of goods, for Kani. Nothing here is in the program.
//!
//! Each step is the program's own code, for a shop that holds goods of one or two ages in any
//! quantity and of any value. What the two functions that divide promise is proved apart, and
//! something simpler stands for them here. Otherwise the solver runs out of memory.

use super::{Cost, Held, Layers};
use crate::error::{ApiError, ApiResult};
use crate::money::{MAX_QTY, MAX_STOCK_CENTS};
use crate::proofs::{any_from_one_to, any_up_to};

/// Stands for `money::share`. It gives any answer that proofs/share.smt2 allows, so what is
/// proved with it holds for the real one too.
fn any_share(total: i64, part: i64, whole: i64) -> i64 {
    assert!(total >= 0 && whole > 0 && (0..=whole).contains(&part));
    let share = any_up_to(total);
    kani::assume(part != whole || share == total);
    kani::assume(part != 0 || share == 0);
    share
}

/// Stands for `Layers::add`, which also makes goods of the same cost one.
fn add_apart(layers: &mut Layers, goods: Cost) {
    if goods.0 != 0 {
        layers.0.push(goods);
    }
}

fn any_goods() -> Cost {
    (any_from_one_to(MAX_QTY), any_up_to(MAX_STOCK_CENTS))
}

#[kani::proof]
#[kani::unwind(3)]
fn goods_of_the_same_cost_become_one_without_a_loss() {
    let (first, second) = (any_goods(), any_goods());
    let mut layers = Layers(vec![first]);
    layers.add(second);
    let (mut qty, mut value) = (0, 0);
    for layer in &layers.0 {
        qty += layer.0;
        value += layer.1;
    }
    assert!(qty == first.0 + second.0 && value == first.1 + second.1);
}

#[kani::proof]
#[kani::stub(crate::money::share, any_share)]
#[kani::stub(Layers::add, add_apart)]
#[kani::unwind(4)]
fn goods_that_leave_take_their_cost_with_them() {
    let (oldest, newest) = (any_goods(), any_goods());
    let mut layers = Layers(vec![oldest, newest]);
    let wanted = any_up_to(MAX_QTY);
    let taken = layers.take(wanted);
    let sum = |layers: &Layers| {
        let mut sum = (0, 0);
        for layer in &layers.0 {
            assert!(layer.0 > 0 && layer.1 >= 0);
            sum = (sum.0 + layer.0, sum.1 + layer.1);
        }
        sum
    };
    let (left, gone) = (sum(&layers), sum(&taken));
    assert!(gone.0 == wanted.min(oldest.0 + newest.0));
    assert!(left.0 + gone.0 == oldest.0 + newest.0);
    assert!(left.1 + gone.1 == oldest.1 + newest.1);
    // The newest are only touched when none of the oldest are left.
    assert!(wanted > oldest.0 || layers.0.last() == Some(&newest));
}

/// Stands for `Layers::take`, which the proof above is about, for goods of one age.
fn take_from_one(layers: &mut Layers, qty: i64) -> Layers {
    assert!(layers.0.len() == 1);
    let (held, value) = layers.0[0];
    let part = held.min(qty);
    let cost = any_share(value, part, held);
    if part == held {
        layers.0.clear();
    } else {
        layers.0[0] = (held - part, value - cost);
    }
    Layers(vec![(part, cost)])
}

#[kani::proof]
#[kani::stub(crate::money::share, any_share)]
#[kani::stub(Layers::add, add_apart)]
#[kani::stub(Layers::take, take_from_one)]
#[kani::unwind(3)]
fn goods_that_come_in_correct_what_was_sold_before_them() {
    let missing = any_goods();
    let mut shop = Held {
        layers: Layers(vec![]),
        missing,
    };
    let (qty, value) = any_goods();
    let correction = shop.put(&Layers(vec![(qty, value)]));
    let (mut held, mut worth) = (-shop.missing.0, -shop.missing.1);
    for layer in &shop.layers.0 {
        held += layer.0;
        worth += layer.1;
    }
    assert!(held == qty - missing.0);
    assert!(worth == value - missing.1 + correction);
    // Once all of it came in, nothing of the estimate is left.
    assert!(qty < missing.0 || shop.missing == (0, 0));
}

/// Stands for `scale`, which divides. Any cost is right here.
fn any_cost(_: Cost, _: i64) -> ApiResult<i64> {
    Ok(any_up_to(MAX_STOCK_CENTS / 2))
}

/// Stands for an error, which is a lot of work for the solver and says nothing about money.
fn no_error(_: &'static str) -> ApiError {
    kani::assume(false);
    unreachable!()
}

#[kani::proof]
#[kani::stub(crate::money::share, any_share)]
#[kani::stub(Layers::add, add_apart)]
#[kani::stub(Layers::take, take_from_one)]
#[kani::stub(super::scale, any_cost)]
#[kani::stub(ApiError::invalid, no_error)]
#[kani::unwind(3)]
fn goods_sold_before_they_came_in_are_owed_at_what_they_were_taken_to_cost() {
    let goods = any_goods();
    let mut shop = Held {
        layers: Layers(vec![goods]),
        missing: (0, 0),
    };
    let wanted = any_from_one_to(MAX_QTY);
    let Ok(taken) = shop.take(wanted, || Some((1, 1))) else {
        return;
    };
    let (mut held, mut worth) = (-shop.missing.0, -shop.missing.1);
    for layer in shop.layers.0.iter().chain(&taken.0) {
        held += layer.0;
        worth += layer.1;
    }
    assert!((held, worth) == goods);
    assert!(shop.missing.0 == (wanted - goods.0).max(0));
}
