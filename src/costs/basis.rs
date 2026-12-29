//! Cost of a slice of a sale, including pieces still waiting for a delivery.
//! A slice remembers where it lay in its original lot. For example, four
//! pieces worth 402 cost 100, 101, 100 and 101 in that order. Replacing the
//! first estimate must leave the next one at 101, even though 302 / 3 is 100.

use crate::money;

#[derive(Clone, Copy)]
struct Slice {
    qty: i64,
    offset: i64,
    whole: i64,
    cost: i64,
}

impl Slice {
    fn priced(qty: i64, cost: i64) -> Self {
        Self {
            qty,
            offset: 0,
            whole: qty,
            cost,
        }
    }

    fn through(self, qty: i64) -> i64 {
        money::share(self.cost, self.offset + qty, self.whole)
    }
}

pub struct Basis(Vec<Slice>);

impl Basis {
    pub(super) fn sale(held: i64, paid: i64, short: i64, estimate: i64) -> Self {
        let mut lots = Vec::new();
        if held > 0 {
            lots.push(Slice::priced(held, paid));
        }
        lots.push(Slice::priced(short, estimate));
        Self(lots)
    }

    pub fn from_numbers(numbers: &[i64]) -> Self {
        Self(
            numbers
                .chunks_exact(4)
                .map(|s| Slice {
                    qty: s[0],
                    offset: s[1],
                    whole: s[2],
                    cost: s[3],
                })
                .collect(),
        )
    }

    pub(super) fn numbers(&self) -> Vec<i64> {
        self.0
            .iter()
            .flat_map(|s| [s.qty, s.offset, s.whole, s.cost])
            .collect()
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn qty(&self) -> i64 {
        self.0.iter().map(|s| s.qty).sum()
    }

    pub(super) fn value(&self) -> i64 {
        self.share(0, self.qty())
    }

    pub(super) fn share(&self, before: i64, qty: i64) -> i64 {
        let mut start = 0;
        let mut cost = 0;
        for lot in &self.0 {
            let at = |n: i64| lot.through((n - start).clamp(0, lot.qty));
            cost += at(before + qty) - at(before);
            start += lot.qty;
        }
        cost
    }

    /// Split at the exact boundaries of the priced interval, retaining the
    /// numerator and denominator on both sides, even for out-of-order returns.
    fn split(&mut self, mut position: i64) -> usize {
        for i in 0..self.0.len() {
            if position == 0 {
                return i;
            }
            let lot = self.0[i];
            if position < lot.qty {
                self.0[i].qty = position;
                self.0.insert(
                    i + 1,
                    Slice {
                        qty: lot.qty - position,
                        offset: lot.offset + position,
                        ..lot
                    },
                );
                return i + 1;
            }
            position -= lot.qty;
        }
        debug_assert_eq!(position, 0);
        self.0.len()
    }

    pub(super) fn replace(&mut self, start: i64, n: i64, cost: i64) {
        let from = self.split(start);
        let to = self.split(start + n);
        self.0.splice(from..to, [Slice::priced(n, cost)]);
    }
}
