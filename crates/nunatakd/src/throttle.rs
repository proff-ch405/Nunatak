//! One bandwidth cap shared by every client download, so downloads to a
//! laptop do not starve seeding. See docs/architecture.md, §8.
//!
//! A virtual clock: each chunk books the time it needs at the cap, after
//! the chunks booked before it, and waits until its slot starts. Bursts
//! are limited to one second's worth.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::body::Body;
use futures_util::StreamExt;

#[derive(Debug)]
pub struct Throttle {
    /// Bytes per second; 0 means no cap.
    rate: std::sync::atomic::AtomicU64,
    next: Mutex<Instant>,
}

impl Throttle {
    pub fn new(rate: u64) -> Self {
        Self {
            rate: std::sync::atomic::AtomicU64::new(rate),
            next: Mutex::new(Instant::now()),
        }
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Changes the cap, for downloads in progress too; 0 for none.
    pub fn set_rate(&self, rate: u64) {
        self.rate.store(rate, std::sync::atomic::Ordering::Relaxed);
    }

    /// How long to wait before sending `bytes`.
    fn book(&self, bytes: usize) -> Duration {
        let rate = self.rate();
        if rate == 0 {
            return Duration::ZERO;
        }
        let now = Instant::now();
        let mut next = self.next.lock().expect("throttle lock");
        // Unused time is not saved up beyond one second.
        let earliest = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        let start = (*next).max(earliest);
        let cost = Duration::from_secs_f64(bytes as f64 / rate as f64);
        *next = start + cost;
        start.saturating_duration_since(now)
    }

    pub async fn wait(&self, bytes: usize) {
        let wait = self.book(bytes);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    /// Wraps a response body so it is sent no faster than the cap.
    pub fn body(self: &std::sync::Arc<Self>, body: Body) -> Body {
        let throttle = self.clone();
        let stream = body.into_data_stream().then(move |chunk| {
            let throttle = throttle.clone();
            async move {
                if let Ok(bytes) = &chunk {
                    throttle.wait(bytes.len()).await;
                }
                chunk
            }
        });
        Body::from_stream(stream)
    }
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_cap_never_waits() {
        let t = Throttle::new(0);
        assert_eq!(t.book(1 << 30), Duration::ZERO);
    }

    #[test]
    fn chunks_queue_behind_each_other_at_the_cap() {
        let t = Throttle::new(1000);
        // The first second's burst goes at once.
        assert!(t.book(1000) <= Duration::from_millis(5));
        let w = t.book(1000);
        assert!(
            w >= Duration::from_millis(900) && w <= Duration::from_millis(1100),
            "{w:?}"
        );
        let w = t.book(500);
        assert!(w >= Duration::from_millis(1900), "{w:?}");
    }
}
