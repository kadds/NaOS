//! Login failure exponential backoff and rate limiting.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DECAY_WINDOW: Duration = Duration::from_secs(300);
const BASE_BACKOFF_MS: u64 = 500;
const MAX_BACKOFF_MS: u64 = 10_000;
const MAX_TRACKED_KEYS: usize = 1024;

#[derive(Clone, Debug)]
struct FailureState {
    failures: u32,
    last_failure: Instant,
}

#[derive(Debug)]
pub struct AuthRateLimiter {
    inner: Mutex<HashMap<String, FailureState>>,
    base_backoff: Duration,
    max_backoff: Duration,
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new(
            Duration::from_millis(BASE_BACKOFF_MS),
            Duration::from_millis(MAX_BACKOFF_MS),
        )
    }
}

impl AuthRateLimiter {
    pub fn new(base_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            base_backoff,
            max_backoff,
        }
    }

    fn key(peer: Option<IpAddr>, user: &str) -> String {
        match peer {
            Some(ip) => format!("{ip}:{user}"),
            None => format!("local:{user}"),
        }
    }

    /// Records a failed authentication attempt and returns the backoff delay to
    /// sleep before replying.
    pub fn record_failure(&self, peer: Option<IpAddr>, user: &str) -> Duration {
        let now = Instant::now();
        let key = Self::key(peer, user);
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_TRACKED_KEYS {
            map.retain(|_, st| now.duration_since(st.last_failure) <= DECAY_WINDOW);
        }
        let entry = map.entry(key).or_insert(FailureState {
            failures: 0,
            last_failure: now,
        });
        if now.duration_since(entry.last_failure) > DECAY_WINDOW {
            entry.failures = 0;
        }
        entry.failures = entry.failures.saturating_add(1);
        entry.last_failure = now;
        self.delay_for_count(entry.failures)
    }

    /// Clears failure history upon successful authentication.
    pub fn record_success(&self, peer: Option<IpAddr>, user: &str) {
        let key = Self::key(peer, user);
        if let Ok(mut map) = self.inner.lock() {
            map.remove(&key);
        }
    }

    pub fn failure_count(&self, peer: Option<IpAddr>, user: &str) -> u32 {
        let now = Instant::now();
        let key = Self::key(peer, user);
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&key)
            .filter(|st| now.duration_since(st.last_failure) <= DECAY_WINDOW)
            .map(|st| st.failures)
            .unwrap_or(0)
    }

    fn delay_for_count(&self, failures: u32) -> Duration {
        if failures <= 1 {
            return Duration::ZERO;
        }
        let shift = (failures - 2).min(10);
        let mult = 1u32 << shift;
        let delay = self.base_backoff.saturating_mul(mult);
        delay.min(self.max_backoff)
    }
}
