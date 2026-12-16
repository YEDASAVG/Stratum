//! Rate limit for warnings that could otherwise fire once per log.
//!
//! Section 5.3 forbids per-entry logging above `debug`: with a collector
//! that reads Stratum's own output, a warning per lost log would feed
//! itself. Lossy paths count instead and report the count now and then.

use std::time::Duration;

use tokio::time::Instant;

/// Counts events and says when to report them: the first event right
/// away, then at most once per `every`, with the count since the last
/// report.
#[derive(Debug)]
pub struct LogThrottle {
    every: Duration,
    last: Option<Instant>,
    pending: u64,
}

impl LogThrottle {
    pub fn new(every: Duration) -> Self {
        Self {
            every,
            last: None,
            pending: 0,
        }
    }

    /// Adds `n` events. Returns the count to report now, if a report is
    /// due (and clears it). `add(0, now)` only checks.
    pub fn add(&mut self, n: u64, now: Instant) -> Option<u64> {
        self.pending = self.pending.saturating_add(n);
        if self.pending == 0 {
            return None;
        }
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < self.every)
        {
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.pending))
    }

    /// Events not reported yet (and clears them), for a final report.
    pub fn take(&mut self) -> u64 {
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_the_first_event_then_at_most_once_per_interval() {
        let start = Instant::now();
        let every = Duration::from_secs(10);
        let mut t = LogThrottle::new(every);
        assert_eq!(t.add(0, start), None, "nothing to report");
        assert_eq!(t.add(1, start), Some(1), "the first event is reported");
        // 2000 more events inside the interval: no report.
        for i in 0..2000 {
            let now = start + Duration::from_millis(i);
            assert_eq!(t.add(1, now), None);
        }
        // Once the interval has passed, one report with the whole count.
        assert_eq!(t.add(3, start + every), Some(2003));
        assert_eq!(t.add(0, start + every * 2), None);
        assert_eq!(
            t.add(5, start + every * 2 + Duration::from_secs(1)),
            Some(5)
        );
        assert_eq!(t.add(2, start + every * 2 + Duration::from_secs(2)), None);
        assert_eq!(t.take(), 2);
        assert_eq!(t.take(), 0);
    }
}
