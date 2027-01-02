//! What goods cost: the oldest ones leave first.
//!
//! Everything about the order of goods and their cost is in this file. Posting a voucher and
//! playing the history again (`costs`) both use it, so they cannot disagree.

use crate::error::{ApiError, ApiResult};
use crate::money;

/// A quantity and what it cost in total.
pub type Cost = (i64, i64);

/// The cost of `part` units of a known cost, rounded down.
pub fn scale((qty, value): Cost, part: i64) -> ApiResult<i64> {
    let cost = i128::from(value) * i128::from(part) / i128::from(qty);
    i64::try_from(cost)
        .ok()
        .filter(|cost| *cost <= money::MAX_STOCK_CENTS)
        .ok_or_else(|| ApiError::invalid("invalid_amount"))
}

/// Goods in the order they came in, the oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layers(Vec<Cost>);

impl Layers {
    pub fn one(qty: i64, value: i64) -> Self {
        let mut layers = Self::default();
        layers.add((qty, value));
        layers
    }

    /// From quantities and values in turn, as they are stored.
    pub fn from_numbers(numbers: &[i64]) -> Self {
        Self(
            numbers
                .chunks_exact(2)
                .map(|pair| (pair[0], pair[1]))
                .collect(),
        )
    }

    pub fn numbers(&self) -> Vec<i64> {
        self.0
            .iter()
            .flat_map(|(qty, value)| [*qty, *value])
            .collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = Cost> {
        self.0.iter().copied()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn qty(&self) -> i64 {
        self.0.iter().map(|(qty, _)| qty).sum()
    }

    pub fn value(&self) -> i64 {
        self.0.iter().map(|(_, value)| value).sum()
    }

    /// Adds goods at the back.
    pub fn add(&mut self, (qty, value): Cost) {
        if qty == 0 {
            return;
        }
        match self.0.last_mut() {
            // Neighbours that cost the same whole cents a unit are one layer, so goods that go
            // and come back don't make the list grow.
            Some((last_qty, last_value))
                if value % qty == 0
                    && *last_value % *last_qty == 0
                    && value / qty == *last_value / *last_qty =>
            {
                *last_qty += qty;
                *last_value += value;
            }
            _ => self.0.push((qty, value)),
        }
    }

    pub fn join(&mut self, others: &Self) {
        for layer in others.iter() {
            self.add(layer);
        }
    }

    /// Takes goods from the front, as many as there are up to `qty`.
    pub fn take(&mut self, mut qty: i64) -> Self {
        let mut taken = Self::default();
        let mut emptied = 0;
        for layer in &mut self.0 {
            if qty == 0 {
                break;
            }
            let part = layer.0.min(qty);
            let value = money::share(layer.1, part, layer.0);
            taken.add((part, value));
            qty -= part;
            layer.0 -= part;
            layer.1 -= value;
            emptied += usize::from(layer.0 == 0);
        }
        self.0.drain(..emptied);
        taken
    }
}

/// What a shop holds of one product, or how much more than it had it sold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    pub layers: Layers,
    /// Goods that left although the computer did not know them, and what they were taken to
    /// cost. There are no layers then.
    missing: Cost,
}

impl Held {
    /// From what is stored: below zero, the quantity and value are negative.
    pub fn stored(qty: i64, value: i64, layers: &[i64]) -> Self {
        Self {
            layers: Layers::from_numbers(layers),
            missing: if qty < 0 { (-qty, -value) } else { (0, 0) },
        }
    }

    pub fn qty(&self) -> i64 {
        self.layers.qty() - self.missing.0
    }

    pub fn value(&self) -> i64 {
        self.layers.value() - self.missing.1
    }

    pub fn missing(&self) -> Cost {
        self.missing
    }

    /// Takes goods out. Those that are not there cost what the newest known goods cost, or 0
    /// if nothing is known.
    pub fn take(&mut self, qty: i64, known: impl FnOnce() -> Option<Cost>) -> ApiResult<Layers> {
        let mut taken = self.layers.take(qty);
        let short = qty - taken.qty();
        if short > 0 {
            let value = known().map_or(Ok(0), |known| scale(known, short))?;
            taken.add((short, value));
            self.missing.0 += short;
            self.missing.1 += value;
            if self.missing.1 > money::MAX_STOCK_CENTS {
                return Err(ApiError::invalid("invalid_amount"));
            }
        }
        Ok(taken)
    }

    /// Adds goods. They first replace the ones that left before they came in. Returns the
    /// change in value because those were taken to cost more, or less, than they did.
    pub fn put(&mut self, goods: &Layers) -> i64 {
        let mut goods = goods.clone();
        let owed = self.missing.0.min(goods.qty());
        let mut difference = 0;
        if owed > 0 {
            let assumed = money::share(self.missing.1, owed, self.missing.0);
            self.missing.0 -= owed;
            self.missing.1 -= assumed;
            difference = assumed - goods.take(owed).value();
        }
        self.layers.join(&goods);
        difference
    }

    /// Goods that came back from a sale, of which `own` were never there when it was made.
    pub fn put_back(&mut self, own: Cost, goods: &Layers) -> i64 {
        let mut goods = goods.clone();
        goods.take(own.0);
        self.cancel(own) + self.put(&goods)
    }

    /// Goods that left although the computer did not know them, and that are back. Nobody waits
    /// for them any more, so what they were taken to cost goes with them. The others are missing
    /// at what is left. Returns the change in value, as `put` does.
    fn cancel(&mut self, (qty, value): Cost) -> i64 {
        let gone = match qty >= self.missing.0 {
            true => self.missing.1,
            false => value.min(self.missing.1),
        };
        self.missing.0 -= qty;
        self.missing.1 -= gone;
        gone - value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(layers: &[i64]) -> Held {
        Held::stored(1, 0, layers)
    }

    #[test]
    fn the_oldest_goods_leave_first() {
        let mut shop = held(&[10, 1_000, 10, 1_500]);
        let taken = shop.take(12, || None).unwrap();
        assert_eq!(taken.numbers(), [10, 1_000, 2, 300]);
        assert_eq!((shop.qty(), shop.value()), (8, 1_200));
    }

    #[test]
    fn the_last_unit_takes_what_is_left_over() {
        let mut layers = Layers::one(3, 100);
        let costs = [1, 1, 1].map(|qty| layers.take(qty).value());
        assert_eq!(costs, [33, 33, 34]);
        assert!(layers.is_empty());
    }

    #[test]
    fn goods_sold_too_early_get_their_real_cost() {
        let mut shop = held(&[10, 1_000]);
        assert_eq!(shop.take(12, || Some((10, 1_000))).unwrap().value(), 1_200);
        assert_eq!((shop.qty(), shop.value()), (-2, -200));
        assert_eq!(shop.put(&Layers::one(5, 650)), -60);
        assert_eq!(shop, held(&[3, 390]));
    }

    #[test]
    fn goods_that_come_back_take_their_own_estimate_with_them() {
        let mut shop = held(&[]);
        for cost in [700, 100, 400] {
            shop.take(1, || Some((1, cost))).unwrap();
        }
        assert_eq!(shop.cancel((1, 100)), 0);
        assert_eq!((shop.qty(), shop.value()), (-2, -1_100));
        // Each of the two covers half, whatever it was taken to cost itself.
        assert_eq!(shop.put(&Layers::one(1, 500)), 50);
        assert_eq!(shop.cancel((1, 400)), 150);
        assert_eq!((shop.qty(), shop.value()), (0, 0));
    }

    #[test]
    fn only_layers_of_the_same_whole_cost_become_one() {
        let mut layers = Layers::one(2, 20);
        layers.add((1, 10));
        layers.add((3, 31));
        layers.add((3, 31));
        assert_eq!(layers.numbers(), [3, 30, 3, 31, 3, 31]);
    }
}

#[cfg(kani)]
#[path = "layers_proofs.rs"]
mod proofs;
