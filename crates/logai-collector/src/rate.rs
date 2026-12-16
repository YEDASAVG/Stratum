//! Per-container token bucket.

use std::time::Instant;

#[derive(Debug)]
pub(crate) struct TokenBucket {
    capacity: f64,
    tokens: f64,
    rate: f64,
    last: Instant,
}

impl TokenBucket {
    /// `rate_per_sec` 0 means unlimited. The bucket starts full.
    pub fn new(rate_per_sec: u32, burst: u32, now: Instant) -> Self {
        let capacity = f64::from(burst.max(1));
        Self {
            capacity,
            tokens: capacity,
            rate: f64::from(rate_per_sec),
            last: now,
        }
    }

    /// Takes one token if there is one.
    pub fn try_take(&mut self, now: Instant) -> bool {
        if self.rate == 0.0 {
            return true;
        }
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn burst_then_refill_at_rate() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(10, 5, t0);
        let passed = (0..100).filter(|_| b.try_take(t0)).count();
        assert_eq!(passed, 5);
        let t1 = t0 + Duration::from_millis(500);
        let passed = (0..100).filter(|_| b.try_take(t1)).count();
        assert_eq!(passed, 5);
        // Refill never goes above the burst size.
        let t2 = t1 + Duration::from_secs(60);
        let passed = (0..100).filter(|_| b.try_take(t2)).count();
        assert_eq!(passed, 5);
    }

    #[test]
    fn zero_rate_is_unlimited() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(0, 1, t0);
        assert!((0..10_000).all(|_| b.try_take(t0)));
    }
}
