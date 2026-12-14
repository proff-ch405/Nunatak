//! VPN status and port forwarding through gluetun's control server.
//! See docs/architecture.md, section 1, and docs/deployment.md.
//!
//! The VPN is optional. When Nunatak runs in gluetun's network namespace
//! and is given its control server address, it reads the VPN status and the
//! forwarded port, and moves the engine's listen port to follow it. Some
//! VPN providers assign a new port on every reconnect.
//!
//! gluetun requires authentication on every control route. The API key
//! (`X-API-Key`) or the user name and password come from environment
//! variables, never the config file, and are never logged.

use std::time::Duration;

use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use url::Url;

use crate::engine::PortControl;
use crate::providers::http;

pub const API_KEY_ENV: &str = "GLUETUN_API_KEY";
pub const USER_ENV: &str = "GLUETUN_USERNAME";
pub const PASSWORD_ENV: &str = "GLUETUN_PASSWORD";
const MAX_BODY: u64 = 64 * 1024;

/// The `[vpn]` section of the config file.
///
/// ```toml
/// [vpn]
/// gluetun_url = "http://127.0.0.1:8000"   # gluetun's control server
/// follow_forwarded_port = true
/// hold_when_down = true                   # pause torrents while the VPN is down
/// poll_seconds = 60
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Unset means no VPN is managed by Nunatak.
    pub gluetun_url: Option<String>,
    pub follow_forwarded_port: bool,
    /// Pause every torrent, and the HTTPS fallback, while gluetun reports
    /// that the VPN is not running. gluetun's own firewall already blocks
    /// traffic then; holding stops Nunatak from counting the stall as
    /// failures and retrying.
    pub hold_when_down: bool,
    pub poll_seconds: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            gluetun_url: None,
            follow_forwarded_port: true,
            hold_when_down: true,
            poll_seconds: 60,
        }
    }
}

/// What `/api/v1/vpn` reports.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Status {
    /// False when no VPN is configured. Traffic then goes out directly.
    pub configured: bool,
    /// gluetun's own answer, such as `"running"` or `"stopped"`.
    pub vpn: Option<String>,
    pub forwarded_port: Option<u16>,
    /// The port the engine was told to listen on, if it follows the VPN.
    pub engine_port: Option<u16>,
    /// True while transfers are paused because the VPN is down.
    pub held: bool,
    pub checked_at: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum VpnError {
    #[error(transparent)]
    Fetch(#[from] http::FetchError),
    #[error("gluetun refused the credentials; set {API_KEY_ENV}, or {USER_ENV} and {PASSWORD_ENV}")]
    Unauthorized,
    #[error("unexpected answer from gluetun: {0}")]
    Invalid(String),
}

enum Auth {
    None,
    ApiKey(HeaderValue),
    Basic(String, String),
}

pub struct Client {
    http: reqwest::Client,
    base: Url,
    auth: Auth,
}

#[derive(Deserialize)]
struct PortAnswer {
    port: u16,
}

#[derive(Deserialize)]
struct StatusAnswer {
    status: String,
}

impl Client {
    pub fn new(
        base_url: &str,
        api_key: Option<String>,
        basic: Option<(String, String)>,
    ) -> Result<Self, String> {
        let base = Url::parse(base_url).map_err(|e| format!("bad URL {base_url:?}: {e}"))?;
        let auth = match (api_key, basic) {
            (Some(key), _) => {
                let mut v = HeaderValue::from_str(&key)
                    .map_err(|_| format!("{API_KEY_ENV} is not a valid header value"))?;
                v.set_sensitive(true);
                Auth::ApiKey(v)
            }
            (None, Some((u, p))) => Auth::Basic(u, p),
            (None, None) => Auth::None,
        };
        Ok(Self {
            http: http::client().map_err(|e| e.to_string())?,
            base,
            auth,
        })
    }

    /// Reads the credentials from the environment.
    pub fn from_env(base_url: &str) -> Result<Self, String> {
        let var = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
        let basic = var(USER_ENV).zip(var(PASSWORD_ENV));
        Self::new(base_url, var(API_KEY_ENV), basic)
    }

    async fn get<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, VpnError> {
        let mut url = self.base.clone();
        url.set_path(path);
        let mut req = self.http.get(url);
        match &self.auth {
            Auth::None => {}
            Auth::ApiKey(v) => req = req.header("x-api-key", v.clone()),
            Auth::Basic(u, p) => req = req.basic_auth(u, Some(p)),
        }
        let body = match http::read(req, MAX_BODY).await {
            Ok((body, _)) => body,
            Err(http::FetchError::Status {
                status: 401 | 403, ..
            }) => {
                return Err(VpnError::Unauthorized);
            }
            Err(e) => return Err(e.into()),
        };
        serde_json::from_slice(&body).map_err(|e| VpnError::Invalid(e.to_string()))
    }

    /// `"running"`, `"stopped"` and so on.
    pub async fn vpn_status(&self) -> Result<String, VpnError> {
        Ok(self.get::<StatusAnswer>("/v1/vpn/status").await?.status)
    }

    /// The forwarded port, or `None` when there is none (gluetun says 0).
    pub async fn forwarded_port(&self) -> Result<Option<u16>, VpnError> {
        let port = self.get::<PortAnswer>("/v1/portforward").await?.port;
        Ok((port != 0).then_some(port))
    }
}

fn now() -> String {
    // RFC 3339 in UTC, to the second, without pulling in a date crate.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    let rem = secs % 86400;
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// What the poller does with gluetun's answers.
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub follow_port: bool,
    pub hold_when_down: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            follow_port: true,
            hold_when_down: true,
        }
    }
}

/// Checks gluetun once and updates `status`, moving the engine's port when
/// the forwarded port changed and holding transfers while the VPN is down.
pub async fn check_once(
    client: &Client,
    status: &watch::Sender<Status>,
    control: Option<&PortControl>,
) {
    check(client, status, control, Policy::default()).await;
}

pub async fn check(
    client: &Client,
    status: &watch::Sender<Status>,
    control: Option<&PortControl>,
    policy: Policy,
) {
    let vpn = client.vpn_status().await;
    // Not asked when the status could not be read either.
    let forwarded = match &vpn {
        Ok(_) => Some(client.forwarded_port().await),
        Err(_) => None,
    };
    let mut engine_port = control.and_then(PortControl::get);
    if policy.follow_port
        && let (Some(control), Some(Ok(Some(p)))) = (control, &forwarded)
        && engine_port != Some(*p)
    {
        tracing::info!(
            port = p,
            "VPN forwarded port changed; moving the engine to it"
        );
        control.set(Some(*p));
        engine_port = Some(*p);
    }
    // gluetun answered: hold exactly while it says the VPN is not running.
    // gluetun did not answer: keep the previous hold. Its firewall decides
    // whether traffic flows either way.
    if let (Some(control), Ok(state)) = (control, &vpn) {
        let hold = policy.hold_when_down && state != "running";
        if hold != control.held() {
            if hold {
                tracing::warn!(state = %state, "VPN is down; pausing transfers");
            } else {
                tracing::info!("VPN is running; resuming transfers");
            }
            control.set_hold(hold);
        }
    }
    let held = control.is_some_and(PortControl::held);
    let error = match (&vpn, &forwarded) {
        (Err(e), _) | (Ok(_), Some(Err(e))) => Some(e.to_string()),
        _ => None,
    };
    if let Some(e) = &error {
        tracing::warn!("VPN: {e}");
    }
    status.send_modify(|s| {
        s.configured = true;
        s.vpn = vpn.ok();
        // Keep the last port known while gluetun cannot be read.
        if let Some(Ok(p)) = forwarded {
            s.forwarded_port = p;
        }
        s.engine_port = engine_port.filter(|_| policy.follow_port);
        s.held = held;
        s.checked_at = Some(now());
        s.error = error;
    });
}

/// Polls gluetun until the task is dropped.
pub async fn run(
    settings: Settings,
    client: Client,
    status: watch::Sender<Status>,
    control: Option<PortControl>,
) {
    let every = Duration::from_secs(settings.poll_seconds.clamp(10, 3600));
    let policy = Policy {
        follow_port: settings.follow_forwarded_port,
        hold_when_down: settings.hold_when_down,
    };
    loop {
        check(&client, &status, control.as_ref(), policy).await;
        tokio::time::sleep(every).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_rfc3339() {
        let t = now();
        assert_eq!(t.len(), 20);
        assert!(t.starts_with("20") && t.ends_with('Z'));
    }
}
