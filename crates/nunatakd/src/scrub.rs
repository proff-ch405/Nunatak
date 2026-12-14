//! Periodic re-verification of the archive. See docs/architecture.md,
//! section 5 (Verify).
//!
//! Every pass hashes a small slice of the stored files, oldest check first,
//! so the whole archive is read once per cycle (90 days by default). A file
//! that no longer matches its SHA-256, or is gone, is marked corrupt and the
//! torrents that hold it are rechecked by the engine, which fetches the bad
//! pieces again. Corrupt files are checked first on the next pass, and are
//! marked verified again once they match.
//!
//! Reads are throttled so the check stays in the background. A volume whose
//! Nunatak folder is missing, such as an unmounted network share, is
//! skipped rather than reported as corrupt.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::AppState;
use crate::jobs::audit;

/// The `[verify]` section of the config file.
///
/// ```toml
/// [verify]
/// enabled = true
/// cycle_days = 90        # every file is rechecked once per cycle
/// every_minutes = 60     # how often a slice is checked
/// max_read_mib_s = 64    # read throttle while checking
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub cycle_days: u32,
    pub every_minutes: u64,
    pub max_read_mib_s: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            cycle_days: 90,
            every_minutes: 60,
            max_read_mib_s: 64,
        }
    }
}

impl Settings {
    fn every(&self) -> Duration {
        Duration::from_secs(self.every_minutes.clamp(1, 24 * 60) * 60)
    }

    /// The share of the archive one pass reads, in bytes.
    fn slice(&self, total: u64) -> u64 {
        let passes = (u64::from(self.cycle_days.max(1)) * 24 * 60)
            .div_ceil(self.every_minutes.clamp(1, 24 * 60));
        total.div_ceil(passes.max(1))
    }
}

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub checked: u32,
    pub bytes: u64,
    pub corrupt: u32,
    pub repaired: u32,
    pub skipped: u32,
}

struct Candidate {
    id: i64,
    blob_id: i64,
    volume_id: i64,
    volume: String,
    rel_path: String,
    state: String,
    sha256: String,
    size: i64,
}

enum Outcome {
    Good,
    Bad(String),
    /// Could not be read for a reason that says nothing about the file.
    Unreadable(String),
}

/// Checks one slice every `every_minutes`, until the task is dropped.
pub async fn run(state: AppState, settings: Settings) {
    if !settings.enabled {
        tracing::info!("periodic re-verification is turned off in the config file");
        return;
    }
    loop {
        tokio::time::sleep(settings.every()).await;
        match run_once(&state, &settings).await {
            Ok(r) if r.checked > 0 => tracing::info!(
                checked = r.checked,
                bytes = r.bytes,
                corrupt = r.corrupt,
                repaired = r.repaired,
                "re-verified a slice of the archive"
            ),
            Ok(_) => {}
            Err(e) => tracing::error!("re-verification failed: {e}"),
        }
    }
}

/// Checks one slice: corrupt files first, then those checked longest ago,
/// until the slice's bytes are read. At least one file is checked.
pub async fn run_once(state: &AppState, settings: &Settings) -> Result<Report, sqlx::Error> {
    let total: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(b.size), 0) FROM replica r
         JOIN blob b ON b.id = r.blob_id
         JOIN volume v ON v.id = r.volume_id
         WHERE r.state IN ('verified', 'corrupt') AND v.active = 1",
    )
    .fetch_one(&state.pool)
    .await?;
    let budget = settings.slice(total.max(0) as u64);
    let mut report = Report::default();
    // Ordered once, then read in pages, so a pass sees each file once.
    let order: Vec<i64> = sqlx::query_scalar(
        "SELECT r.id FROM replica r
         JOIN volume v ON v.id = r.volume_id
         WHERE r.state IN ('verified', 'corrupt') AND v.active = 1
         ORDER BY r.state = 'corrupt' DESC, r.verified_at IS NOT NULL, r.verified_at, r.id",
    )
    .fetch_all(&state.pool)
    .await?;
    let throttle = settings.max_read_mib_s.max(1) * 1024 * 1024;
    for id in order {
        if report.checked > 0 && report.bytes >= budget {
            break;
        }
        let Some(c) = candidate(&state.pool, id).await? else {
            continue;
        };
        let Some(root) = volume_root(state, &c.volume) else {
            report.skipped += 1;
            continue;
        };
        let path = root.join(&c.rel_path);
        let (sha, size) = (c.sha256.clone(), c.size as u64);
        let outcome = tokio::task::spawn_blocking(move || check(&path, &sha, size, throttle))
            .await
            .unwrap_or_else(|e| Outcome::Unreadable(e.to_string()));
        match outcome {
            Outcome::Good => {
                report.checked += 1;
                report.bytes += c.size as u64;
                sqlx::query(
                    "UPDATE replica SET state = 'verified',
                     verified_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                )
                .bind(c.id)
                .execute(&state.pool)
                .await?;
                if c.state == "corrupt" {
                    report.repaired += 1;
                    audit(
                        &state.pool,
                        "verify.repaired",
                        &c.rel_path,
                        serde_json::json!({"volume": c.volume}),
                    )
                    .await?;
                }
            }
            Outcome::Bad(why) => {
                report.checked += 1;
                report.bytes += c.size as u64;
                if c.state != "corrupt" {
                    report.corrupt += 1;
                    tracing::warn!(volume = %c.volume, path = %c.rel_path, "{why}");
                    sqlx::query("UPDATE replica SET state = 'corrupt' WHERE id = ?1")
                        .bind(c.id)
                        .execute(&state.pool)
                        .await?;
                    audit(
                        &state.pool,
                        "verify.corrupt",
                        &c.rel_path,
                        serde_json::json!({"volume": c.volume, "reason": why}),
                    )
                    .await?;
                }
                recheck(state, &c).await?;
            }
            Outcome::Unreadable(why) => {
                report.skipped += 1;
                tracing::warn!(volume = %c.volume, path = %c.rel_path, "cannot re-verify: {why}");
            }
        }
    }
    Ok(report)
}

async fn candidate(pool: &SqlitePool, id: i64) -> Result<Option<Candidate>, sqlx::Error> {
    let row: Option<(i64, i64, String, String, String, String, i64)> = sqlx::query_as(
        "SELECT r.blob_id, r.volume_id, v.name, r.rel_path, r.state, b.sha256, b.size
         FROM replica r JOIN blob b ON b.id = r.blob_id JOIN volume v ON v.id = r.volume_id
         WHERE r.id = ?1 AND r.state IN ('verified', 'corrupt')",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(blob_id, volume_id, volume, rel_path, state, sha256, size)| Candidate {
            id,
            blob_id,
            volume_id,
            volume,
            rel_path,
            state,
            sha256,
            size,
        },
    ))
}

/// The volume's root, if its Nunatak folder is there. A missing folder
/// usually means the volume is not mounted, not that files are lost.
fn volume_root(state: &AppState, name: &str) -> Option<PathBuf> {
    let spec = state.volumes.iter().find(|v| v.name == name)?;
    spec.owned_dir().is_dir().then(|| spec.path.clone())
}

/// Hashes a file, reading at most `max_bps` bytes a second.
fn check(path: &Path, sha256: &str, size: u64, max_bps: u64) -> Outcome {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Outcome::Bad("the file is missing".into());
        }
        Err(e) => return Outcome::Unreadable(e.to_string()),
    };
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut read = 0u64;
    let started = Instant::now();
    loop {
        let n = match file.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Outcome::Unreadable(e.to_string()),
        };
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        read += n as u64;
        let due = Duration::from_secs_f64(read as f64 / max_bps as f64);
        if let Some(wait) = due.checked_sub(started.elapsed()) {
            std::thread::sleep(wait);
        }
    }
    if read != size {
        return Outcome::Bad(format!("the file holds {read} bytes, not {size}"));
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if hex == sha256 {
        Outcome::Good
    } else {
        Outcome::Bad("the file no longer matches its SHA-256".into())
    }
}

/// Asks the engine to recheck every torrent on the volume that holds the
/// file, so it fetches the damaged pieces again.
async fn recheck(state: &AppState, c: &Candidate) -> Result<(), sqlx::Error> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT p.engine_name FROM placement p
         JOIN torrent_file tf ON tf.torrent_id = p.torrent_id
         WHERE p.volume_id = ?1 AND tf.blob_id = ?2 AND p.engine_name IS NOT NULL",
    )
    .bind(c.volume_id)
    .bind(c.blob_id)
    .fetch_all(&state.pool)
    .await?;
    for torrent in names {
        let command = nunatak_engine_proto::Command::Recheck {
            torrent: torrent.clone(),
        };
        if let Err(e) = state.torrents.request(command).await {
            tracing::warn!(torrent = %torrent, "cannot ask the engine to recheck: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pass_reads_its_share_of_the_cycle() {
        let s = Settings::default();
        // 90 days of hourly passes.
        assert_eq!(s.slice(90 * 24 * 1000), 1000);
        assert_eq!(s.slice(0), 0);
        let daily = Settings {
            every_minutes: 24 * 60,
            cycle_days: 30,
            ..s
        };
        assert_eq!(daily.slice(300), 10);
    }

    #[test]
    fn a_changed_or_short_file_is_bad_and_a_missing_one_too() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(matches!(check(&p, abc, 3, u64::MAX), Outcome::Good));
        assert!(matches!(check(&p, abc, 4, u64::MAX), Outcome::Bad(_)));
        std::fs::write(&p, b"abd").unwrap();
        assert!(matches!(check(&p, abc, 3, u64::MAX), Outcome::Bad(_)));
        assert!(matches!(
            check(&dir.path().join("gone"), abc, 3, u64::MAX),
            Outcome::Bad(_)
        ));
    }
}
