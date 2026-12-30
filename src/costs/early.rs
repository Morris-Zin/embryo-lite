//! Which pieces were missing when a sale left the shelf. Held continues to
//! account for the aggregate provisional value, including its rounding.
//! Here we only attribute receipts to sale lines for subsequent returns.

use super::{Basis, Sold, missing};
use crate::error::{ApiError, ApiResult};
use crate::layers::Layers;
use crate::money;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

/// An interval of one sale, in pieces of the current stock code. Movements
/// other than sales can also create a shortage after a purchase is voided.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Shortage {
    pub line: Option<i64>,
    pub start: i64,
    pub qty: i64,
}

/// A link carries the outstanding sales to the new stock code. Their old
/// purchases can no longer be undone. Keep the basis at this point in time
/// so replay can price them without consulting a later version of the link.
#[derive(Serialize, Deserialize)]
struct Converted {
    /// Other shops may have sold these same goods again before the link.
    recoveries: BTreeSet<i64>,
    missing: VecDeque<Shortage>,
    costs: BTreeMap<i64, Vec<i64>>,
}

pub(super) fn pack(
    queue: &VecDeque<Shortage>,
    basis: &HashMap<i64, Basis>,
    units: i64,
    recoveries: BTreeSet<i64>,
) -> ApiResult<String> {
    let mut costs = BTreeMap::new();
    let mut missing_pieces = queue.clone();
    let scale = |n: i64| {
        n.checked_mul(units)
            .ok_or_else(|| ApiError::invalid("invalid_quantity"))
    };
    for part in &mut missing_pieces {
        part.start = scale(part.start)?;
        part.qty = scale(part.qty)?;
        if let Some(line) = part.line {
            let mut layers = basis.get(&line).ok_or_else(missing)?.numbers();
            for slice in layers.chunks_exact_mut(4) {
                for n in &mut slice[..3] {
                    *n = scale(*n)?;
                }
            }
            costs.insert(line, layers);
        }
    }
    serde_json::to_string(&Converted {
        recoveries,
        missing: missing_pieces,
        costs,
    })
    .map_err(|_| missing())
}

pub(super) fn unpack(
    queue: &mut VecDeque<Shortage>,
    basis: &mut HashMap<i64, Basis>,
    data: &str,
    taken: Layers,
    short: i64,
) -> ApiResult<BTreeSet<i64>> {
    let Converted {
        recoveries,
        missing: mut debts,
        costs,
    } = serde_json::from_str(data).map_err(|_| missing())?;
    for (line, numbers) in costs {
        basis.insert(line, Basis::from_numbers(&numbers));
    }
    // What is already on hand settles the first sales at once. The rest
    // still waits, at the estimate of the new stock code.
    let ready = taken.qty() - short.max(0);
    fill(&mut debts.clone(), basis, taken, None)?;
    discard(&mut debts, ready)?;
    queue.append(&mut debts);
    Ok(recoveries)
}

fn discard(queue: &mut VecDeque<Shortage>, mut qty: i64) -> ApiResult<()> {
    while qty > 0 {
        let part = queue.front_mut().ok_or_else(missing)?;
        let n = part.qty.min(qty);
        part.start += n;
        part.qty -= n;
        qty -= n;
        if part.qty == 0 {
            queue.pop_front();
        }
    }
    Ok(())
}

/// A single refund can both cancel undelivered pieces and put priced goods
/// back on the shelf. The former must leave the shortage at their own value
/// before the remaining goods cover any other debt or go into stock.
pub(super) fn returned(
    queue: &VecDeque<Shortage>,
    basis: &Basis,
    sale: Sold,
    qty: i64,
    price: i64,
) -> Layers {
    let start = sale.returned_before * (basis.qty() / sale.pieces);
    let (mut absent, mut estimate) = (0, 0);
    for debt in queue.iter().filter(|d| d.line == Some(sale.line)) {
        let low = start.max(debt.start);
        let high = (start + qty).min(debt.start + debt.qty);
        if low < high {
            absent += high - low;
            estimate += basis.share(low, high - low);
        }
    }
    let mut parts = Layers::one(absent, estimate);
    parts.add((qty - absent, price - estimate));
    parts
}

/// Returning a missing piece cancels that piece, even if it is the second
/// sale or the second decision about broken goods. Only the rest is a delivery.
fn cancel(queue: &mut VecDeque<Shortage>, line: i64, start: i64, end: i64) -> i64 {
    let mut cancelled = 0;
    let mut i = 0;
    while i < queue.len() {
        let old = queue[i];
        let low = start.max(old.start);
        let high = end.min(old.start + old.qty);
        if old.line != Some(line) || low >= high {
            i += 1;
            continue;
        }
        queue.remove(i);
        cancelled += high - low;
        if low > old.start {
            queue.insert(
                i,
                Shortage {
                    qty: low - old.start,
                    ..old
                },
            );
            i += 1;
        }
        if high < old.start + old.qty {
            queue.insert(
                i,
                Shortage {
                    start: high,
                    qty: old.start + old.qty - high,
                    ..old
                },
            );
            i += 1;
        }
    }
    cancelled
}

pub(super) fn fill(
    queue: &mut VecDeque<Shortage>,
    basis: &mut HashMap<i64, Basis>,
    mut goods: Layers,
    back: Option<(Sold, i64)>,
) -> ApiResult<()> {
    if let Some((sale, qty)) = back {
        let factor = basis.get(&sale.line).map_or(1, |b| b.qty() / sale.pieces);
        let start = sale.returned_before * factor;
        let cancelled = cancel(queue, sale.line, start, start + qty);
        goods.take(cancelled);
    }
    // Divide each receipt at cumulative boundaries, including its unsold
    // tail. Rounding the covered total and then dividing it loses a cent.
    for (qty, value) in goods.iter() {
        let mut used = 0;
        while used < qty {
            let Some(&debt) = queue.front() else {
                return Ok(());
            };
            let n = debt.qty.min(qty - used);
            if let Some(line) = debt.line {
                let cost = money::share(value, used + n, qty) - money::share(value, used, qty);
                basis
                    .get_mut(&line)
                    .ok_or_else(missing)?
                    .replace(debt.start, n, cost);
            }
            used += n;
            discard(queue, n)?;
        }
    }
    Ok(())
}
