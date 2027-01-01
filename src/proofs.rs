//! Proofs about money, cost and pack units, for Kani (`cargo kani -Z stubbing`). Nothing here
//! is in the program. docs/verification.md says in plain words what they show, and what they don't.
//!
//! A proof covers every value its `any` functions allow, not samples. It also fails on any
//! overflow, division by zero or panic on the way.
//!
//! The solver cannot divide two unknown 128-bit numbers together with anything else, and runs
//! out of memory on lists of goods. So what `share` promises is proved for whole numbers of any
//! size in proofs/share.smt2, src/layers_proofs.rs is about single steps of a few goods, and
//! src/layers_every_case.rs tries every short history of them.

use crate::error::ApiResult;
use crate::links::Holder;
use crate::money::{self, MAX_CENTS, MAX_QTY, MAX_STOCK_CENTS};

pub fn any_up_to(max: i64) -> i64 {
    let value = kani::any();
    kani::assume((0..=max).contains(&value));
    value
}

pub fn any_from_one_to(max: i64) -> i64 {
    let value = any_up_to(max);
    kani::assume(value > 0);
    value
}

/// Dropping an error is a lot of work for the solver, and says nothing about money.
fn worked<T>(result: ApiResult<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            std::mem::forget(error);
            None
        }
    }
}

#[kani::proof]
fn sharing_never_overflows() {
    let (total, whole) = (any_up_to(MAX_STOCK_CENTS), any_from_one_to(i64::MAX));
    let _ = money::share(total, any_up_to(whole), whole);
}

#[kani::proof]
fn packs_become_the_right_number_of_pieces_or_are_refused() {
    let units = any_from_one_to(10_000);
    let qty: i64 = kani::any();
    let exact = i128::from(qty) * i128::from(units);
    match worked(Holder { id: 1, units }.pieces(qty)) {
        Some(pieces) => assert!(i128::from(pieces) == exact),
        None => assert!(!(1..=i128::from(MAX_QTY)).contains(&exact)),
    }
}

#[kani::proof]
fn an_amount_is_exact_or_refused() {
    let (unit, qty) = (any_up_to(MAX_CENTS), any_up_to(MAX_QTY));
    let exact = i128::from(unit) * i128::from(qty);
    match worked(money::times(unit, qty)) {
        Some(amount) => assert!(i128::from(amount) == exact),
        None => assert!(!(0..=i128::from(MAX_CENTS)).contains(&exact)),
    }
}
