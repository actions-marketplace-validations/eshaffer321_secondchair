//! Wall-clock abstraction for deterministic time handling.

use chrono::{DateTime, Utc};

/// Source of current UTC timestamps.
pub trait Clock: Send + Sync {
    /// Returns the current UTC timestamp.
    fn now(&self) -> DateTime<Utc>;
}

/// Production [`Clock`] backed by [`Utc::now`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use chrono::{DateTime, Utc};

    use super::Clock;

    #[derive(Debug, Clone, Copy)]
    pub(crate) struct FixedClock(DateTime<Utc>);

    impl FixedClock {
        pub(crate) const fn new(now: DateTime<Utc>) -> Self {
            Self(now)
        }
    }

    impl Clock for FixedClock {
        fn now(&self) -> DateTime<Utc> {
            self.0
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;

    #[test]
    fn system_clock_returns_current_utc_time() {
        let before = Utc::now();
        let now = SystemClock.now();
        let after = Utc::now();
        assert!(now >= before - TimeDelta::seconds(1));
        assert!(now <= after + TimeDelta::seconds(1));
    }
}
