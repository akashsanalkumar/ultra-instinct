//! Per-host connection limit.
//!
//! Many servers ban clients that open too many connections. The per-adapter
//! stream count multiplies with the number of adapters, so this caps the total
//! number of simultaneous requests to one server across every adapter and every
//! download. `0` means unlimited.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

static LIMIT: AtomicU32 = AtomicU32::new(0);
static HOSTS: OnceLock<Mutex<HashMap<String, Arc<AtomicUsize>>>> = OnceLock::new();

/// Set the global limit (0 = unlimited). Applies to new requests immediately.
pub fn set_limit(n: u32) {
    LIMIT.store(n, Ordering::Relaxed);
}

pub fn limit() -> u32 {
    LIMIT.load(Ordering::Relaxed)
}

/// Holds one slot for a host until dropped.
pub struct HostPermit(Option<Arc<AtomicUsize>>);

impl Drop for HostPermit {
    fn drop(&mut self) {
        if let Some(c) = &self.0 {
            c.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

fn host_key(url: &url::Url) -> String {
    format!("{}:{}", url.host_str().unwrap_or("").to_ascii_lowercase(), url.port_or_known_default().unwrap_or(0))
}

/// Take a slot for `url`'s host, or `None` if the host is at its limit.
pub fn try_acquire(url: &url::Url) -> Option<HostPermit> {
    let max = LIMIT.load(Ordering::Relaxed) as usize;
    if max == 0 {
        return Some(HostPermit(None));
    }
    let counter = {
        let mut map = HOSTS.get_or_init(Default::default).lock().unwrap();
        // Drop entries nobody is using so the map doesn't grow forever.
        if map.len() > 256 {
            map.retain(|_, c| Arc::strong_count(c) > 1 || c.load(Ordering::Acquire) > 0);
        }
        map.entry(host_key(url)).or_default().clone()
    };
    // Reserve first, then check: two racing workers can't both slip under the limit.
    let n = counter.fetch_add(1, Ordering::AcqRel) + 1;
    if n > max {
        counter.fetch_sub(1, Ordering::AcqRel);
        return None;
    }
    Some(HostPermit(Some(counter)))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The limit is process-global, so every assertion lives in one test.
    #[test]
    fn caps_per_host_and_releases() {
        let a: url::Url = "https://a.example/file".parse().unwrap();
        let b: url::Url = "https://b.example/file".parse().unwrap();

        set_limit(0);
        let many: Vec<_> = (0..50).map(|_| try_acquire(&a).expect("unlimited")).collect();
        drop(many);

        set_limit(2);
        let p1 = try_acquire(&a).unwrap();
        let _p2 = try_acquire(&a).unwrap();
        assert!(try_acquire(&a).is_none(), "third connection to the same host is refused");
        assert!(try_acquire(&b).is_some(), "another host has its own budget");
        drop(p1);
        let _p3 = try_acquire(&a).expect("a freed slot can be reused");

        // Same host, different path or scheme-default port, shares one budget.
        let a2: url::Url = "https://A.example:443/other".parse().unwrap();
        assert!(try_acquire(&a2).is_none());
        set_limit(0);
    }
}
