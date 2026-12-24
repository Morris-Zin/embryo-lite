//! Which vouchers may not be on the disk yet although others can see them already.
//!
//! An answer that shows such a voucher waits until it is there. Otherwise someone could be
//! told about a voucher that a crash loses a moment later.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use tokio::sync::Notify;

#[derive(Default)]
pub struct Unflushed {
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    /// How many vouchers there were so far. Each one has its number.
    count: u64,
    open: BTreeSet<u64>,
    /// How often it turned out that nobody can say whether a voucher was lost.
    doubts: u64,
}

/// Taken before anything is read from the database.
#[derive(Clone, Copy)]
pub struct Start {
    doubts: u64,
}

/// What an answer can have seen.
#[derive(Clone, Copy)]
pub struct Seen {
    vouchers: u64,
    start: Start,
}

/// A voucher that others can see and that may not be on the disk.
pub struct Voucher {
    number: u64,
    unflushed: Arc<Unflushed>,
    /// Tries a new connection to the database, and tells whether it works.
    try_again: Option<Box<dyn Fn() -> bool + Send>>,
}

impl Unflushed {
    pub fn start(&self) -> Start {
        Start {
            doubts: self.state().doubts,
        }
    }

    /// Call it once everything has been read.
    pub fn seen(&self, start: Start) -> Seen {
        Seen {
            vouchers: self.state().count,
            start,
        }
    }

    /// Call it before others can see the voucher.
    pub fn add(self: &Arc<Self>, try_again: impl Fn() -> bool + Send + 'static) -> Voucher {
        let mut state = self.state();
        state.count += 1;
        let number = state.count;
        state.open.insert(number);
        Voucher {
            number,
            unflushed: self.clone(),
            try_again: Some(Box::new(try_again)),
        }
    }

    /// Waits until every voucher that was seen is on the disk. False when one of them may be
    /// lost, and everything has to be read again.
    pub async fn wait(&self, seen: Seen) -> bool {
        loop {
            let mut changed = std::pin::pin!(self.changed.notified());
            changed.as_mut().enable();
            {
                let state = self.state();
                if state.doubts != seen.start.doubts {
                    return false;
                }
                if state
                    .open
                    .first()
                    .is_none_or(|first| *first > seen.vouchers)
                {
                    return true;
                }
            }
            changed.await;
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Voucher {
    /// It is on the disk, or was never saved.
    pub fn settled(mut self) {
        self.try_again = None;
        self.unflushed.state().open.remove(&self.number);
        self.unflushed.changed.notify_waiters();
    }
}

/// Nobody knows whether the voucher is on the disk. Once a new connection has written the log
/// there, it is safe or gone. Whoever began before that has to look again.
impl Drop for Voucher {
    fn drop(&mut self) {
        let Some(try_again) = self.try_again.take() else {
            return;
        };
        let (number, unflushed) = (self.number, self.unflushed.clone());
        thread::spawn(move || {
            while !try_again() {
                thread::sleep(Duration::from_millis(100));
            }
            let mut state = unflushed.state();
            state.open.remove(&number);
            state.doubts += 1;
            drop(state);
            unflushed.changed.notify_waiters();
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::time::timeout;

    use super::*;

    const SOON: Duration = Duration::from_millis(200);

    #[tokio::test]
    async fn an_answer_waits_for_the_vouchers_it_can_have_seen() {
        let unflushed = Arc::new(Unflushed::default());
        let start = unflushed.start();
        assert!(unflushed.wait(unflushed.seen(start)).await);

        let first = unflushed.add(|| true);
        let seen = unflushed.seen(start);
        let later = unflushed.add(|| true);
        assert!(timeout(SOON, unflushed.wait(seen)).await.is_err());
        first.settled();
        assert!(timeout(SOON, unflushed.wait(seen)).await.unwrap());
        later.settled();
    }

    #[tokio::test]
    async fn whoever_can_have_seen_a_lost_voucher_looks_again() {
        let unflushed = Arc::new(Unflushed::default());
        let back = Arc::new(AtomicBool::new(false));
        let database = back.clone();
        let start = unflushed.start();
        drop(unflushed.add(move || database.load(Ordering::SeqCst)));
        let seen = unflushed.seen(start);
        // The database is not back, so nobody can tell yet.
        assert!(timeout(SOON, unflushed.wait(seen)).await.is_err());
        back.store(true, Ordering::SeqCst);
        assert!(!unflushed.wait(seen).await);
        assert!(!unflushed.wait(seen).await);
        assert!(unflushed.wait(unflushed.seen(unflushed.start())).await);
    }
}
