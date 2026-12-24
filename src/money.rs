use crate::error::{ApiError, ApiResult};

/// Ten billion kyat. Millions of such vouchers still add up safely in 64 bits.
pub const MAX_CENTS: i64 = 1_000_000_000_000;
/// The most one shop's stock of one product can be worth.
pub const MAX_STOCK_CENTS: i64 = MAX_CENTS * 1_000;
pub const MAX_QTY: i64 = 100_000_000;

pub fn check_cents(value: i64) -> ApiResult<i64> {
    if (0..=MAX_CENTS).contains(&value) {
        Ok(value)
    } else {
        Err(ApiError::invalid("invalid_amount"))
    }
}

pub fn check_qty(value: i64) -> ApiResult<i64> {
    if (1..=MAX_QTY).contains(&value) {
        Ok(value)
    } else {
        Err(ApiError::invalid("invalid_quantity"))
    }
}

pub fn times(unit_cents: i64, qty: i64) -> ApiResult<i64> {
    let total = i128::from(unit_cents) * i128::from(qty);
    i64::try_from(total)
        .map_err(|_| ApiError::invalid("invalid_amount"))
        .and_then(check_cents)
}

pub fn sum(values: impl IntoIterator<Item = i64>) -> ApiResult<i64> {
    let total: i128 = values.into_iter().map(i128::from).sum();
    i64::try_from(total)
        .map_err(|_| ApiError::invalid("invalid_amount"))
        .and_then(check_cents)
}

/// The share of `total` that belongs to `part` out of `whole`, rounded down.
/// Taking every part in turn, or the whole at once, uses up `total` exactly.
pub fn share(total: i64, part: i64, whole: i64) -> i64 {
    debug_assert!(whole > 0 && (0..=whole).contains(&part));
    (i128::from(total) * i128::from(part) / i128::from(whole)) as i64
}

const KYAT: i64 = 100;

/// Like `share`, but in whole kyat if `total` is, because nobody can hand out less.
/// The last pieces get what was left over.
pub fn share_kyat(total: i64, part: i64, whole: i64) -> i64 {
    if total % KYAT != 0 {
        return share(total, part, whole);
    }
    share(total / KYAT, part, whole) * KYAT
}

/// Like `allocate`, but in whole kyat if `total` and all `weights` are.
/// No part is larger than its weight as long as `total` is not larger than all of them.
pub fn allocate_kyat(total: i64, weights: &[i64]) -> Vec<i64> {
    if weights
        .iter()
        .chain([&total])
        .any(|cents| cents % KYAT != 0)
    {
        return allocate(total, weights);
    }
    let weights: Vec<i64> = weights.iter().map(|cents| cents / KYAT).collect();
    let parts = allocate(total / KYAT, &weights);
    parts.into_iter().map(|kyat| kyat * KYAT).collect()
}

/// Splits `total` in proportion to `weights`. The parts always add up to `total`.
/// Leftover cents go to the largest remainders, then to the earliest line.
pub fn allocate(total: i64, weights: &[i64]) -> Vec<i64> {
    let whole: i128 = weights.iter().map(|w| i128::from(*w)).sum();
    if whole == 0 {
        return vec![0; weights.len()];
    }
    let mut parts = Vec::with_capacity(weights.len());
    let mut remainders = Vec::with_capacity(weights.len());
    for (index, weight) in weights.iter().enumerate() {
        let scaled = i128::from(total) * i128::from(*weight);
        parts.push((scaled / whole) as i64);
        remainders.push((scaled % whole, index));
    }
    let leftover = total - parts.iter().sum::<i64>();
    remainders.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, index) in remainders.into_iter().take(leftover as usize) {
        parts[index] += 1;
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freight_example_from_the_requirements() {
        assert_eq!(allocate(300_000, &[10, 20]), vec![100_000, 200_000]);
    }

    #[test]
    fn allocation_never_gains_or_loses_a_cent() {
        for total in 0..200 {
            for weights in [&[1, 1, 1][..], &[7, 11, 13], &[1, 0, 1_000_000], &[3]] {
                let parts = allocate(total, weights);
                assert_eq!(parts.iter().sum::<i64>(), total);
                assert!(parts.iter().all(|part| *part >= 0));
            }
        }
    }

    #[test]
    fn a_discount_in_kyat_is_shared_in_kyat() {
        assert_eq!(
            allocate_kyat(50_000, &[30_000, 70_000, 5_000]),
            [14_300, 33_300, 2_400]
        );
        assert_eq!(allocate_kyat(50, &[100, 100]), [25, 25]);
        for total in 0..=20 {
            let weights = [100, 0, 700, 1_200];
            let parts = allocate_kyat(total * 100, &weights);
            assert_eq!(parts.iter().sum::<i64>(), total * 100);
            assert!(parts.iter().zip(weights).all(|(part, most)| *part <= most));
        }
    }

    #[test]
    fn money_is_handed_out_in_kyat_and_the_last_piece_gets_the_rest() {
        let after = |total| [0, 1, 2, 3].map(|pieces| share_kyat(total, pieces, 3));
        assert_eq!(after(100_000), [0, 33_300, 66_600, 100_000]);
        assert_eq!(after(100_001), [0, 33_333, 66_667, 100_001]);
    }

    #[test]
    fn oversized_amounts_are_refused() {
        assert!(times(MAX_CENTS, 2).is_err());
        assert!(times(i64::MAX, i64::MAX).is_err());
        assert!(check_cents(-1).is_err());
        assert!(check_qty(0).is_err());
    }
}
