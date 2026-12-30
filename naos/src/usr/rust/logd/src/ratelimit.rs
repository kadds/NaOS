//! Per-unit token-bucket rate limiter to prevent a runaway service from flooding
//! logd's memory ring or disk.

use std::collections::BTreeMap;

/// Default burst capacity per unit (records).
pub const DEFAULT_BURST: u32 = 1000;
/// Default sustained refill rate per unit (records per second).
pub const DEFAULT_RATE_PER_SEC: u32 = 200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RateLimitDecision {
    /// Admit the record normally.
    Allow,
    /// Admit the record and first emit a recovery notice reporting `suppressed` dropped records.
    AllowWithNotice { suppressed: u64 },
    /// Drop the record and emit a one-time rate-limit warning for this suppression burst.
    SuppressWithWarning,
    /// Drop the record silently (warning already emitted for this burst).
    Suppress,
}

struct Bucket {
    tokens_milli: u64,
    last_us: u64,
    suppressed: u64,
    warned: bool,
}

pub struct UnitRateLimiter {
    burst_milli: u64,
    rate_per_sec: u64,
    buckets: BTreeMap<String, Bucket>,
}

impl UnitRateLimiter {
    pub fn new(burst: u32, rate_per_sec: u32) -> Self {
        Self {
            burst_milli: (burst.max(1) as u64) * 1000,
            rate_per_sec: rate_per_sec.max(1) as u64,
            buckets: BTreeMap::new(),
        }
    }

    pub fn default_config() -> Self {
        Self::new(DEFAULT_BURST, DEFAULT_RATE_PER_SEC)
    }

    pub fn check(&mut self, unit: &str, now_us: u64) -> RateLimitDecision {
        let bucket = self
            .buckets
            .entry(unit.to_string())
            .or_insert_with(|| Bucket {
                tokens_milli: self.burst_milli,
                last_us: now_us,
                suppressed: 0,
                warned: false,
            });

        if now_us > bucket.last_us {
            let elapsed_us = now_us - bucket.last_us;
            // tokens_milli += elapsed_us * rate_per_sec / 1000
            let refill = elapsed_us.saturating_mul(self.rate_per_sec) / 1000;
            bucket.tokens_milli = bucket.tokens_milli.saturating_add(refill).min(self.burst_milli);
            bucket.last_us = now_us;
        }

        if bucket.tokens_milli >= 1000 {
            bucket.tokens_milli -= 1000;
            if bucket.suppressed > 0 {
                let suppressed = bucket.suppressed;
                bucket.suppressed = 0;
                bucket.warned = false;
                RateLimitDecision::AllowWithNotice { suppressed }
            } else {
                RateLimitDecision::Allow
            }
        } else {
            bucket.suppressed += 1;
            if !bucket.warned {
                bucket.warned = true;
                RateLimitDecision::SuppressWithWarning
            } else {
                RateLimitDecision::Suppress
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_allows_burst_suppresses_excess_and_recovers() {
        let mut rl = UnitRateLimiter::new(3, 10); // 3 burst, 10/sec (1 per 100ms)
        assert_eq!(rl.check("noisy", 0), RateLimitDecision::Allow);
        assert_eq!(rl.check("noisy", 0), RateLimitDecision::Allow);
        assert_eq!(rl.check("noisy", 0), RateLimitDecision::Allow);
        assert_eq!(rl.check("noisy", 0), RateLimitDecision::SuppressWithWarning);
        assert_eq!(rl.check("noisy", 0), RateLimitDecision::Suppress);
        assert_eq!(rl.check("noisy", 0), RateLimitDecision::Suppress);

        // Other units are unaffected
        assert_eq!(rl.check("healthy", 0), RateLimitDecision::Allow);

        // After 150ms, 1 token refilled -> recovers with suppressed count = 3
        assert_eq!(
            rl.check("noisy", 150_000),
            RateLimitDecision::AllowWithNotice { suppressed: 3 }
        );
    }
}
