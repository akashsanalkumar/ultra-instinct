//! Token-bucket speed limiter, shareable across streams, downloads or a whole queue.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub struct RateLimiter {
    /// Bytes per second; 0 = unlimited. Can be changed live.
    rate: AtomicU64,
    state: Mutex<(f64, Instant)>,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self { rate: AtomicU64::new(bytes_per_sec), state: Mutex::new((0.0, Instant::now())) }
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Wait until `n` bytes may be consumed.
    pub async fn acquire(&self, n: u64) {
        let rate = self.rate();
        if rate == 0 {
            return;
        }
        let wait = {
            let mut st = self.state.lock().unwrap();
            let now = Instant::now();
            // Refill; burst capped at 1/4 s worth of bytes.
            let burst = rate as f64 / 4.0;
            st.0 = (st.0 + now.duration_since(st.1).as_secs_f64() * rate as f64).min(burst);
            st.1 = now;
            st.0 -= n as f64;
            if st.0 >= 0.0 { Duration::ZERO } else { Duration::from_secs_f64(-st.0 / rate as f64) }
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn limits_throughput() {
        let l = RateLimiter::new(1_000_000);
        let t = Instant::now();
        for _ in 0..10 {
            l.acquire(100_000).await;
        }
        // 1 MB at 1 MB/s from an empty bucket: ~1 s.
        let e = t.elapsed();
        assert!(e >= Duration::from_millis(800) && e < Duration::from_millis(1600), "{e:?}");
    }
}
