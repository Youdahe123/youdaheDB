//! Compaction rate limiter (#17): a token bucket in bytes per second.
//!
//! Each merged entry is charged before it is written, and the balance may go
//! negative: an entry bigger than the bucket (values run to 4 MiB) goes into
//! debt instead of waiting forever. The thread then sleeps one refill period
//! (100 ms, like RocksDB's GenericRateLimiter) at a time, re-reading the rate
//! and checking for cancellation after each, so a shutdown, a preempting
//! `compact()` or a rate change takes effect within one period.
//!
//! What is counted is merge throughput (entry bytes plus 8 bytes of framing),
//! which is about what is written: output never exceeds input. Reads are not
//! throttled, and the output's fsync lands once per table, so the limit
//! shapes page-cache writes rather than device writes.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::env::EnvRef;

/// One refill period: the longest the limiter sleeps at a time, and the most
/// it lets build up while idle.
pub(crate) const PERIOD: Duration = Duration::from_millis(100);

/// The configured rate, shared by the engine and its compaction thread.
#[derive(Default)]
pub(crate) struct Rate(AtomicU64);

impl Rate {
    /// Bytes per second; 0 is unlimited.
    pub(crate) fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn set(&self, bytes_per_sec: u64) {
        self.0.store(bytes_per_sec, Ordering::Relaxed);
    }
}

/// One job's view of the rate: its own balance and clock.
pub(crate) struct Bucket<'a> {
    env: &'a EnvRef,
    rate: &'a Rate,
    cancelled: &'a dyn Fn() -> bool,
    tokens: f64,
    last: Duration,
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "compaction cancelled")
}

impl<'a> Bucket<'a> {
    pub(crate) fn new(env: &'a EnvRef, rate: &'a Rate, cancelled: &'a dyn Fn() -> bool) -> Self {
        Bucket {
            env,
            rate,
            cancelled,
            tokens: 0.0,
            last: env.now(),
        }
    }

    fn refill(&mut self, rate: u64) {
        let now = self.env.now();
        let elapsed = now.saturating_sub(self.last).as_secs_f64();
        self.last = now;
        let burst = rate as f64 * PERIOD.as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate as f64).min(burst);
    }

    /// Takes `bytes` from the bucket, sleeping while it is in debt. Errs with
    /// Interrupted once the job is cancelled.
    pub(crate) fn charge(&mut self, bytes: u64) -> io::Result<()> {
        if (self.cancelled)() {
            return Err(interrupted());
        }
        let mut rate = self.rate.get();
        if rate == 0 {
            self.tokens = 0.0;
            self.last = self.env.now();
            return Ok(());
        }
        self.refill(rate);
        self.tokens -= bytes as f64;
        while self.tokens < 0.0 {
            let owed = Duration::from_secs_f64(-self.tokens / rate as f64);
            self.env.sleep(owed.min(PERIOD));
            if (self.cancelled)() {
                return Err(interrupted());
            }
            rate = self.rate.get();
            if rate == 0 {
                self.tokens = 0.0;
                return Ok(());
            }
            self.refill(rate);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::{Env, MemEnv};
    use std::cell::Cell;
    use std::sync::Arc;

    fn env() -> (Arc<MemEnv>, EnvRef) {
        let mem = Arc::new(MemEnv::new(17));
        let env: EnvRef = mem.clone();
        (mem, env)
    }

    #[test]
    fn unlimited_never_sleeps() {
        let (mem, env) = env();
        let rate = Rate::default();
        let never = || false;
        let mut b = Bucket::new(&env, &rate, &never);
        for _ in 0..1000 {
            b.charge(1 << 20).unwrap();
        }
        assert_eq!(mem.now(), Duration::ZERO);
    }

    #[test]
    fn a_limited_merge_takes_bytes_over_rate() {
        let (mem, env) = env();
        let rate = Rate::default();
        rate.set(1 << 20); // 1 MiB/s
        let never = || false;
        let mut b = Bucket::new(&env, &rate, &never);
        for _ in 0..(10 * 256) {
            b.charge(4096).unwrap(); // 10 MiB in all
        }
        let took = mem.now().as_secs_f64();
        assert!(
            (9.8..=10.2).contains(&took),
            "10 MiB at 1 MiB/s took {took}s"
        );
    }

    // a 4 MiB entry at 1 KiB/s owes over an hour: cancel must still land
    // within one period, not after the debt is paid
    #[test]
    fn a_huge_entry_goes_into_debt_and_cancel_lands_within_a_period() {
        let (mem, env) = env();
        let rate = Rate::default();
        rate.set(1024);
        let checks = Cell::new(0);
        let cancel_after_two = || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        };
        let mut b = Bucket::new(&env, &rate, &cancel_after_two);
        let err = b.charge(4 << 20).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(mem.now() <= PERIOD * 2, "slept {:?}", mem.now());
    }

    #[test]
    fn lifting_the_limit_mid_debt_proceeds_within_a_period() {
        let (mem, env) = env();
        let rate = Arc::new(Rate::default());
        rate.set(1024);
        let sleeps = Cell::new(0);
        let r = rate.clone();
        // the "operator" lifts the limit after the first sleep
        let check = move || {
            sleeps.set(sleeps.get() + 1);
            if sleeps.get() == 2 {
                r.set(0);
            }
            false
        };
        let mut b = Bucket::new(&env, &rate, &check);
        b.charge(4 << 20).unwrap();
        assert!(mem.now() <= PERIOD, "slept {:?}", mem.now());
    }
}
