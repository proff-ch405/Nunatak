//! Volume records, usage and space reservations in the database.
//!
//! Planning uses `used + reserved`, never `used` alone. A job reserves the
//! space it will write before it starts, lowers the reservation as it writes
//! (so written bytes are not counted twice), and releases it when done.
//! Reservations can carry an expiry so a crashed job cannot hold space forever.

use std::time::Duration;

use serde::Serialize;
use sqlx::{Row, SqlitePool};

use super::{Role, VolumeSpec};

/// The current time in the database's text format. A macro so that it can
/// be joined into fixed SQL strings with `concat!`.
macro_rules! now {
    () => {
        "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"
    };
}

/// Sum of a volume's live reservations, for volume alias `v`.
macro_rules! reserved_sum {
    () => {
        concat!(
            "(SELECT coalesce(sum(r.bytes), 0) FROM reservation r WHERE r.volume_id = v.id ",
            "AND (r.expires_at IS NULL OR r.expires_at > ",
            now!(),
            "))"
        )
    };
}

macro_rules! summary_select {
    ($filter:literal) => {
        concat!(
            "SELECT v.name, v.path, v.role_download, v.role_archive, v.budget_bytes, ",
            "v.used_bytes, v.used_scanned_at, ",
            reserved_sum!(),
            " AS reserved FROM volume v WHERE v.active = 1 ",
            $filter,
            " ORDER BY v.name"
        )
    };
}

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("no active volume named {0:?}")]
    UnknownVolume(String),
    #[error(
        "volume {volume:?} has {available} bytes left in its budget; {requested} bytes were requested"
    )]
    OverBudget {
        volume: String,
        requested: u64,
        available: u64,
    },
    #[error(
        "volume {volume:?} reports {available} bytes free on disk; {requested} bytes were requested"
    )]
    DiskFull {
        volume: String,
        requested: u64,
        available: u64,
    },
    #[error("value {0} does not fit the database")]
    TooLarge(u64),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

fn to_i64(n: u64) -> Result<i64, LedgerError> {
    i64::try_from(n).map_err(|_| LedgerError::TooLarge(n))
}

fn to_u64(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// Brings the volume table in line with the configuration. Volumes missing
/// from the configuration are marked inactive, not deleted.
pub async fn sync_volumes(pool: &SqlitePool, specs: &[VolumeSpec]) -> Result<(), LedgerError> {
    let mut tx = crate::db::begin_write(pool).await?;
    sqlx::query("UPDATE volume SET active = 0")
        .execute(&mut *tx)
        .await?;
    for s in specs {
        sqlx::query(
            "INSERT INTO volume (name, path, role_download, role_archive, budget_bytes, active)
             VALUES (?1, ?2, ?3, ?4, ?5, 1)
             ON CONFLICT (name) DO UPDATE SET
                 path = excluded.path,
                 role_download = excluded.role_download,
                 role_archive = excluded.role_archive,
                 budget_bytes = excluded.budget_bytes,
                 active = 1",
        )
        .bind(&s.name)
        .bind(s.path.to_string_lossy())
        .bind(s.has(Role::Download))
        .bind(s.has(Role::Archive))
        .bind(to_i64(s.budget)?)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Records the result of a usage scan.
pub async fn record_usage(pool: &SqlitePool, volume: &str, used: u64) -> Result<(), LedgerError> {
    let done = sqlx::query(concat!(
        "UPDATE volume SET used_bytes = ?1, used_scanned_at = ",
        now!(),
        " WHERE name = ?2"
    ))
    .bind(to_i64(used)?)
    .bind(volume)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(LedgerError::UnknownVolume(volume.into()));
    }
    Ok(())
}

/// Deletes expired reservations and returns how many there were.
pub async fn expire(pool: &SqlitePool) -> Result<u64, LedgerError> {
    let done = sqlx::query(concat!(
        "DELETE FROM reservation WHERE expires_at IS NOT NULL AND expires_at <= ",
        now!()
    ))
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// What a reservation asks for.
#[derive(Debug, Clone)]
pub struct Request<'a> {
    pub volume: &'a str,
    pub bytes: u64,
    pub reason: &'a str,
    pub job_id: Option<i64>,
    /// Released automatically after this long.
    pub ttl: Option<Duration>,
    /// Free space the filesystem reports (from the latest probe), if known.
    pub disk_available: Option<u64>,
}

/// Reserves space on a volume, or fails without reserving anything.
///
/// The budget check and the insert are one statement, so two callers cannot
/// both take the last of the budget.
pub async fn reserve(pool: &SqlitePool, req: &Request<'_>) -> Result<i64, LedgerError> {
    if let Some(available) = req.disk_available
        && req.bytes > available
    {
        return Err(LedgerError::DiskFull {
            volume: req.volume.into(),
            requested: req.bytes,
            available,
        });
    }
    expire(pool).await?;
    let ttl = req.ttl.map(|t| format!("+{} seconds", t.as_secs()));
    let row = sqlx::query(concat!(
        "INSERT INTO reservation (volume_id, bytes, reason, job_id, expires_at) ",
        "SELECT v.id, ?1, ?2, ?3, ",
        "CASE WHEN ?4 IS NULL THEN NULL ",
        "ELSE strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?4) END ",
        "FROM volume v WHERE v.name = ?5 AND v.active = 1 ",
        "AND v.budget_bytes - v.used_bytes - ",
        reserved_sum!(),
        " >= ?1 RETURNING id"
    ))
    .bind(to_i64(req.bytes)?)
    .bind(req.reason)
    .bind(req.job_id)
    .bind(ttl)
    .bind(req.volume)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(row.get(0)),
        None => {
            let summary = summary(pool, req.volume).await?;
            Err(LedgerError::OverBudget {
                volume: req.volume.into(),
                requested: req.bytes,
                available: summary.available_bytes,
            })
        }
    }
}

/// Lowers a reservation to `bytes`, as a job writes data. Raising is refused:
/// that needs a new reservation, which is checked against the budget.
/// Returns false if the reservation is gone or `bytes` would raise it.
pub async fn shrink(pool: &SqlitePool, id: i64, bytes: u64) -> Result<bool, LedgerError> {
    let done = sqlx::query("UPDATE reservation SET bytes = ?1 WHERE id = ?2 AND ?1 <= bytes")
        .bind(to_i64(bytes)?)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Adds `bytes` to a volume's recorded usage, for data a job has just
/// written. The next scan replaces the figure with a measured one.
pub async fn add_usage(pool: &SqlitePool, volume_id: i64, bytes: u64) -> Result<(), LedgerError> {
    sqlx::query("UPDATE volume SET used_bytes = used_bytes + ?1 WHERE id = ?2")
        .bind(to_i64(bytes)?)
        .bind(volume_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Takes `bytes` off a volume's recorded usage, for data a job has just
/// deleted. Never goes below zero.
pub async fn remove_usage(
    pool: &SqlitePool,
    volume_id: i64,
    bytes: u64,
) -> Result<(), LedgerError> {
    sqlx::query("UPDATE volume SET used_bytes = max(0, used_bytes - ?1) WHERE id = ?2")
        .bind(to_i64(bytes)?)
        .bind(volume_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Releases a reservation. Releasing one that is already gone is not an error.
pub async fn release(pool: &SqlitePool, id: i64) -> Result<(), LedgerError> {
    sqlx::query("DELETE FROM reservation WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeSummary {
    pub name: String,
    pub path: String,
    pub roles: Vec<Role>,
    pub budget_bytes: u64,
    pub used_bytes: u64,
    pub used_scanned_at: Option<String>,
    pub reserved_bytes: u64,
    /// Budget left after usage and reservations.
    pub available_bytes: u64,
}

fn summary_from_row(row: &sqlx::sqlite::SqliteRow) -> VolumeSummary {
    let mut roles = Vec::new();
    if row.get::<bool, _>("role_download") {
        roles.push(Role::Download);
    }
    if row.get::<bool, _>("role_archive") {
        roles.push(Role::Archive);
    }
    let budget = to_u64(row.get("budget_bytes"));
    let used = to_u64(row.get("used_bytes"));
    let reserved = to_u64(row.get("reserved"));
    VolumeSummary {
        name: row.get("name"),
        path: row.get("path"),
        roles,
        budget_bytes: budget,
        used_bytes: used,
        used_scanned_at: row.get("used_scanned_at"),
        reserved_bytes: reserved,
        available_bytes: budget.saturating_sub(used).saturating_sub(reserved),
    }
}

/// Budget, usage and reservations for one active volume.
pub async fn summary(pool: &SqlitePool, volume: &str) -> Result<VolumeSummary, LedgerError> {
    let row = sqlx::query(summary_select!("AND v.name = ?1"))
        .bind(volume)
        .fetch_optional(pool)
        .await?;
    row.as_ref()
        .map(summary_from_row)
        .ok_or_else(|| LedgerError::UnknownVolume(volume.into()))
}

/// Budget, usage and reservations for every active volume, by name.
pub async fn summaries(pool: &SqlitePool) -> Result<Vec<VolumeSummary>, LedgerError> {
    let rows = sqlx::query(summary_select!("")).fetch_all(pool).await?;
    Ok(rows.iter().map(summary_from_row).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn spec(name: &str, budget: u64, roles: &[Role]) -> VolumeSpec {
        VolumeSpec {
            name: name.into(),
            path: format!("/data/{name}").into(),
            roles: roles.to_vec(),
            budget,
        }
    }

    fn request(volume: &str, bytes: u64) -> Request<'_> {
        Request {
            volume,
            bytes,
            reason: "test",
            job_id: None,
            ttl: None,
            disk_available: None,
        }
    }

    async fn pool_with(specs: &[VolumeSpec]) -> SqlitePool {
        let pool = db::open_in_memory().await.unwrap();
        sync_volumes(&pool, specs).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn sync_updates_and_deactivates() {
        let pool = pool_with(&[
            spec("fast", 100, &[Role::Download]),
            spec("bulk", 1000, &[Role::Archive]),
        ])
        .await;
        sync_volumes(
            &pool,
            &[spec("fast", 200, &[Role::Download, Role::Archive])],
        )
        .await
        .unwrap();

        let all = summaries(&pool).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "fast");
        assert_eq!(all[0].budget_bytes, 200);
        assert_eq!(all[0].roles, vec![Role::Download, Role::Archive]);
        // The removed volume's row is kept, inactive.
        let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM volume WHERE active = 0")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn reservations_respect_budget_and_usage() {
        let pool = pool_with(&[spec("v", 1000, &[Role::Download, Role::Archive])]).await;
        record_usage(&pool, "v", 300).await.unwrap();

        let first = reserve(&pool, &request("v", 500)).await.unwrap();
        let err = reserve(&pool, &request("v", 201)).await.unwrap_err();
        assert!(matches!(
            err,
            LedgerError::OverBudget { available: 200, .. }
        ));
        reserve(&pool, &request("v", 200)).await.unwrap();
        assert_eq!(summary(&pool, "v").await.unwrap().available_bytes, 0);

        // As the job writes, usage rises and its reservation shrinks.
        record_usage(&pool, "v", 600).await.unwrap();
        assert!(shrink(&pool, first, 200).await.unwrap());
        assert!(
            !shrink(&pool, first, 400).await.unwrap(),
            "raising is refused"
        );
        assert_eq!(summary(&pool, "v").await.unwrap().available_bytes, 0);

        release(&pool, first).await.unwrap();
        let s = summary(&pool, "v").await.unwrap();
        assert_eq!(
            (s.used_bytes, s.reserved_bytes, s.available_bytes),
            (600, 200, 200)
        );
    }

    #[tokio::test]
    async fn disk_space_and_unknown_volumes_are_checked() {
        let pool = pool_with(&[spec("v", 1000, &[Role::Download, Role::Archive])]).await;
        let mut req = request("v", 100);
        req.disk_available = Some(50);
        assert!(matches!(
            reserve(&pool, &req).await.unwrap_err(),
            LedgerError::DiskFull { .. }
        ));
        assert!(matches!(
            reserve(&pool, &request("nope", 1)).await.unwrap_err(),
            LedgerError::UnknownVolume(_)
        ));
        assert!(matches!(
            record_usage(&pool, "nope", 1).await.unwrap_err(),
            LedgerError::UnknownVolume(_)
        ));
    }

    #[tokio::test]
    async fn expired_reservations_free_their_space() {
        let pool = pool_with(&[spec("v", 100, &[Role::Download, Role::Archive])]).await;
        let mut req = request("v", 100);
        req.ttl = Some(Duration::from_secs(3600));
        reserve(&pool, &req).await.unwrap();
        assert!(reserve(&pool, &request("v", 1)).await.is_err());

        // Move the expiry into the past.
        sqlx::query("UPDATE reservation SET expires_at = '2000-01-01T00:00:00.000Z'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(summary(&pool, "v").await.unwrap().available_bytes, 100);
        reserve(&pool, &request("v", 100)).await.unwrap();
        let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM reservation")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1, "the expired row was deleted");
    }

    #[tokio::test]
    async fn concurrent_reservations_cannot_overcommit() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::open(&dir.path().join("t.db")).await.unwrap();
        sync_volumes(&pool, &[spec("v", 1000, &[Role::Download, Role::Archive])])
            .await
            .unwrap();

        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let pool = pool.clone();
                tokio::spawn(async move { reserve(&pool, &request("v", 100)).await.is_ok() })
            })
            .collect();
        let mut granted = 0;
        for t in tasks {
            if t.await.unwrap() {
                granted += 1;
            }
        }
        assert_eq!(granted, 10);
        assert_eq!(summary(&pool, "v").await.unwrap().reserved_bytes, 1000);
    }
}
