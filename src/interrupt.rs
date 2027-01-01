//! Stops statements from other threads.

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::{Error, Result};

/// Stops what a [`Database`](crate::Database) is doing, from any thread. Get one
/// from [`Database::interrupter`](crate::Database::interrupter).
#[derive(Debug, Clone, Default)]
pub struct Interrupter(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    interrupted: AtomicBool,
    /// Which of the next checks is the first to interrupt, or 0 for none.
    #[cfg(test)]
    countdown: AtomicU64,
}

impl Interrupter {
    /// Makes the statement that is running fail with
    /// [`Error::Interrupted`](crate::Error::Interrupted), soon after this
    /// returns. Like with any other error, it then has changed nothing, and a
    /// transaction that it is part of is aborted.
    ///
    /// A query whose rows are being read counts as running. So do a script and a
    /// closure in a transaction until they end, and this stops them even between
    /// two statements. If nothing is running, this does nothing. If the statement is just ending, or is
    /// already saving its changes, it can still succeed.
    pub fn interrupt(&self) {
        self.0.interrupted.store(true, Ordering::Relaxed);
    }

    /// Forgets an interruption that came too late for the statement before.
    pub(crate) fn clear(&self) {
        self.0.interrupted.store(false, Ordering::Relaxed);
    }

    /// Fails once for each interruption.
    pub(crate) fn check(&self) -> Result<()> {
        #[cfg(test)]
        self.count();
        // Nearly always, looking is enough, which takes less time.
        if self.0.interrupted.load(Ordering::Relaxed)
            && self.0.interrupted.swap(false, Ordering::Relaxed)
        {
            return Err(Error::Interrupted);
        }
        Ok(())
    }

    /// Interrupts at a certain check from now on, and at every one after it.
    #[cfg(test)]
    pub fn interrupt_after(&self, checks: u64) {
        self.0.countdown.store(checks, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn count(&self) {
        let left = self.0.countdown.load(Ordering::Relaxed);
        if left > 1 {
            self.0.countdown.store(left - 1, Ordering::Relaxed);
        } else if left == 1 {
            self.interrupt();
        }
    }
}
