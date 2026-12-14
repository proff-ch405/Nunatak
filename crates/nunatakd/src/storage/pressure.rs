//! Backpressure: when the archive accepts data more slowly than downloads
//! arrive, the download volume fills. See docs/architecture.md, section 6
//! ("Backpressure").
//!
//! For each volume that only downloads (its data later moves to an archive
//! volume), used plus reserved space is compared with its budget:
//!
//! - at or above the high-water mark (default 80%) the volume is under
//!   pressure: no new download is placed on it, and the engine's download
//!   rate is held to the archive's measured write rate, when known;
//! - below the low-water mark (default 60%) normal work resumes.
//!
//! With one volume, or volumes that both download and archive, this never
//! triggers. Measured rates come from migrations (`volume.write_bps`).

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::AppState;
use crate::storage::Role;
use crate::storage::ledger;

const EVERY: Duration = Duration::from_secs(30);

/// The `[backpressure]` section of the config file.
///
/// ```toml
/// [backpressure]
/// high_water_percent = 80
/// low_water_percent = 60
/// rolling = true
/// copies_per_pair = 1
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub high_water_percent: u8,
    pub low_water_percent: u8,
    /// Fetch a torrent larger than every download volume a few files at a
    /// time, moving each to the archive as it completes. Off: such a
    /// torrent downloads straight onto an archive volume.
    pub rolling: bool,
    /// Files copied at once from one volume to another. One suits most
    /// storage; fast arrays may do better with two or more.
    pub copies_per_pair: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            high_water_percent: 80,
            low_water_percent: 60,
            rolling: true,
            copies_per_pair: 1,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        if self.high_water_percent > 100 || self.low_water_percent >= self.high_water_percent {
            return Err(
                "[backpressure] needs low_water_percent below high_water_percent, at most 100"
                    .into(),
            );
        }
        if self.copies_per_pair == 0 {
            return Err("[backpressure] copies_per_pair must be at least 1".into());
        }
        Ok(())
    }
}

/// What `/api/v1/storage` reports under `pressure`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct State {
    /// Download volumes that take no new downloads until migrations free
    /// space.
    pub volumes: Vec<String>,
    /// The download rate the engine is held to, bytes per second.
    pub download_limit: Option<u64>,
}

pub type Shared = Arc<watch::Sender<State>>;

pub fn shared() -> Shared {
    Arc::new(watch::channel(State::default()).0)
}

/// A volume's fill as a percentage of its budget.
fn fill(used: u64, reserved: u64, budget: u64) -> u64 {
    if budget == 0 {
        return 100;
    }
    (used.saturating_add(reserved)).saturating_mul(100) / budget
}

/// Works out the new state from the volumes and the previous state.
pub fn evaluate(
    settings: &Settings,
    volumes: &[ledger::VolumeSummary],
    archive_rates: &[f64],
    previous: &State,
) -> State {
    let has_archive = volumes
        .iter()
        .any(|v| v.roles.contains(&Role::Archive) && !v.roles.contains(&Role::Download));
    let mut pressured = Vec::new();
    if has_archive {
        for v in volumes
            .iter()
            .filter(|v| v.roles.contains(&Role::Download) && !v.roles.contains(&Role::Archive))
        {
            let f = fill(v.used_bytes, v.reserved_bytes, v.budget_bytes);
            let was = previous.volumes.contains(&v.name);
            let on = if was {
                f >= u64::from(settings.low_water_percent)
            } else {
                f >= u64::from(settings.high_water_percent)
            };
            if on {
                pressured.push(v.name.clone());
            }
        }
    }
    let limit = (!pressured.is_empty())
        .then(|| {
            archive_rates
                .iter()
                .copied()
                .filter(|r| *r > 0.0)
                .fold(None, |m: Option<f64>, r| Some(m.map_or(r, |m| m.max(r))))
        })
        .flatten()
        // Never below 1 MB/s: a slow first sample must not stall downloads.
        .map(|r| (r as u64).max(1_000_000));
    State {
        volumes: pressured,
        download_limit: limit,
    }
}

/// Re-evaluates once and applies the result.
pub async fn check_once(state: &AppState, settings: &Settings) -> Result<(), sqlx::Error> {
    let volumes = ledger::summaries(&state.pool)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    let rates: Vec<f64> = sqlx::query_scalar(
        "SELECT write_bps FROM volume
         WHERE role_archive = 1 AND role_download = 0 AND write_bps IS NOT NULL AND active = 1",
    )
    .fetch_all(&state.pool)
    .await?;
    let previous = state.pressure.borrow().clone();
    let next = evaluate(settings, &volumes, &rates, &previous);
    if next != previous {
        if next.volumes.is_empty() {
            tracing::info!("download volumes have room again; new downloads resume");
        } else {
            tracing::warn!(
                volumes = ?next.volumes,
                limit = ?next.download_limit,
                "download volumes are filling faster than the archive takes data; holding new downloads"
            );
        }
        if let Some(control) = &state.engine_control {
            control.set_download_limit(next.download_limit);
        }
        state.pressure.send_replace(next);
    }
    Ok(())
}

pub fn spawn(state: &AppState, settings: Settings) {
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = check_once(&state, &settings).await {
                tracing::warn!("cannot check backpressure: {e}");
            }
            tokio::time::sleep(EVERY).await;
        }
    });
}

/// Records a measured copy rate for an archive volume, as a moving average.
pub async fn record_write_rate(
    pool: &sqlx::SqlitePool,
    volume: &str,
    bytes: u64,
    secs: f64,
) -> Result<(), sqlx::Error> {
    // Small files say more about latency than throughput.
    if bytes < 1 << 20 || secs <= 0.0 {
        return Ok(());
    }
    let sample = bytes as f64 / secs;
    sqlx::query(
        "UPDATE volume SET write_bps = CASE WHEN write_bps IS NULL THEN ?2
                                            ELSE write_bps * 0.7 + ?2 * 0.3 END
         WHERE name = ?1",
    )
    .bind(volume)
    .bind(sample)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vol(name: &str, roles: Vec<Role>, used: u64) -> ledger::VolumeSummary {
        ledger::VolumeSummary {
            name: name.into(),
            path: String::new(),
            roles,
            budget_bytes: 100,
            used_bytes: used,
            used_scanned_at: None,
            reserved_bytes: 0,
            available_bytes: 100 - used,
        }
    }

    #[test]
    fn pressure_starts_at_the_high_mark_and_ends_below_the_low_mark() {
        let s = Settings::default();
        let archive = vol("bulk", vec![Role::Archive], 10);
        let at = |used| vec![vol("fast", vec![Role::Download], used), archive.clone()];
        let off = State::default();
        assert!(evaluate(&s, &at(79), &[], &off).volumes.is_empty());
        let on = evaluate(&s, &at(80), &[50e6], &off);
        assert_eq!(on.volumes, vec!["fast"]);
        assert_eq!(on.download_limit, Some(50_000_000));
        // Between the marks it stays as it was.
        assert_eq!(evaluate(&s, &at(70), &[50e6], &on).volumes, vec!["fast"]);
        assert!(evaluate(&s, &at(70), &[], &off).volumes.is_empty());
        assert!(evaluate(&s, &at(59), &[50e6], &on).volumes.is_empty());
        // Unmeasured archive: hold new downloads, but no rate limit.
        assert_eq!(evaluate(&s, &at(90), &[], &off).download_limit, None);
    }

    #[test]
    fn one_volume_with_both_roles_never_has_pressure() {
        let s = Settings::default();
        let v = vec![vol("main", vec![Role::Download, Role::Archive], 99)];
        assert!(evaluate(&s, &v, &[], &State::default()).volumes.is_empty());
    }
}
