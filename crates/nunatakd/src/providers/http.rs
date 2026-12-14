//! HTTP plumbing shared by provider adapters.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How long to leave a host alone after it answers 429 or 503 without
/// saying how long to wait.
pub const DEFAULT_BACK_OFF: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("server answered HTTP {status}")]
    Status {
        status: u16,
        retry_after: Option<Duration>,
    },
    #[error("answer is larger than {0} bytes")]
    TooLarge(u64),
}

impl FetchError {
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            FetchError::Status { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, FetchError::Status { status: 404, .. })
    }
}

/// A client with Nunatak's user agent and sane timeouts.
pub fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(concat!("nunatak/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(120))
        .build()
}

/// A client for large downloads: no limit on the whole transfer, but one
/// that stalls for a minute is given up.
pub fn download_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(concat!("nunatak/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()
}

/// Sends `req` and reads at most `max` bytes of a successful answer.
/// Returns the body and the response headers.
pub async fn read(
    req: reqwest::RequestBuilder,
    max: u64,
) -> Result<(Vec<u8>, reqwest::header::HeaderMap), FetchError> {
    let mut resp = req.send().await?;
    let status = resp.status();
    if !status.is_success() {
        let retry_after = retry_after(resp.headers());
        return Err(FetchError::Status {
            status: status.as_u16(),
            retry_after,
        });
    }
    if resp.content_length().is_some_and(|n| n > max) {
        return Err(FetchError::TooLarge(max));
    }
    let headers = resp.headers().clone();
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() as u64 > max {
            return Err(FetchError::TooLarge(max));
        }
    }
    Ok((body, headers))
}

/// The `Retry-After` header as a number of seconds, when it is one.
pub fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// Per-host limits for large downloads: at most `per_host` transfers to one
/// host at a time, and none while the host has asked us to wait.
#[derive(Debug)]
pub struct HostLimits {
    per_host: usize,
    hosts: Mutex<HashMap<String, Arc<HostGate>>>,
}

#[derive(Debug)]
struct HostGate {
    permits: Arc<Semaphore>,
    until: Mutex<Option<Instant>>,
}

impl HostLimits {
    pub fn new(per_host: usize) -> Self {
        Self {
            per_host: per_host.max(1),
            hosts: Mutex::new(HashMap::new()),
        }
    }

    fn gate(&self, host: &str) -> Arc<HostGate> {
        let mut hosts = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        hosts
            .entry(host.to_owned())
            .or_insert_with(|| {
                Arc::new(HostGate {
                    permits: Arc::new(Semaphore::new(self.per_host)),
                    until: Mutex::new(None),
                })
            })
            .clone()
    }

    /// How much longer `host` asked us to wait, if at all.
    pub fn waiting(&self, host: &str) -> Option<Duration> {
        let gate = self.gate(host);
        let until = *gate.until.lock().unwrap_or_else(|e| e.into_inner());
        until.and_then(|u| u.checked_duration_since(Instant::now()))
    }

    /// Waits for a free transfer slot on `host`. Fails with the time left
    /// when the host has asked us to wait, so the caller can retry later
    /// instead of holding a slot.
    pub async fn enter(&self, host: &str) -> Result<OwnedSemaphorePermit, Duration> {
        if let Some(left) = self.waiting(host) {
            return Err(left);
        }
        let permits = self.gate(host).permits.clone();
        let permit = permits
            .acquire_owned()
            .await
            .map_err(|_| DEFAULT_BACK_OFF)?;
        // It may have answered 429 to someone else while we queued.
        match self.waiting(host) {
            Some(left) => Err(left),
            None => Ok(permit),
        }
    }

    /// Leaves `host` alone for `wait`. A longer wait already set stays.
    pub fn back_off(&self, host: &str, wait: Duration) {
        let gate = self.gate(host);
        let mut until = gate.until.lock().unwrap_or_else(|e| e.into_inner());
        let new = Instant::now() + wait;
        if until.is_none_or(|u| u < new) {
            *until = Some(new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hosts_are_limited_and_back_off_separately() {
        let limits = HostLimits::new(1);
        let a = limits.enter("a.example").await.unwrap();
        // b is not held up by a.
        let b = limits.enter("b.example").await.unwrap();
        // A second transfer to a waits for the first.
        let waiting = tokio::time::timeout(Duration::from_millis(50), limits.enter("a.example"));
        assert!(waiting.await.is_err());
        drop(a);
        let a2 = limits.enter("a.example").await.unwrap();
        drop(a2);
        drop(b);

        limits.back_off("a.example", Duration::from_secs(30));
        let left = limits.enter("a.example").await.unwrap_err();
        assert!(left > Duration::from_secs(25));
        assert!(limits.enter("b.example").await.is_ok());
        // A shorter request does not cut the wait.
        limits.back_off("a.example", Duration::from_secs(1));
        assert!(limits.waiting("a.example").unwrap() > Duration::from_secs(25));
    }
}
