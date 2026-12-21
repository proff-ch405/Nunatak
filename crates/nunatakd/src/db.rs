//! The metadata database: SQLite on local storage.
//!
//! The database must not live on a network share: SQLite's file locking is
//! not reliable over NFS. It holds metadata only and stays small.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

/// File name of the database inside the data directory.
pub const DB_FILE: &str = "nunatak.db";

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("cannot open database {path}: {source}")]
    Open { path: String, source: sqlx::Error },
    #[error("cannot apply database migrations: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
}

fn options() -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(10))
}

/// Begins a transaction that writes. `BEGIN IMMEDIATE` takes SQLite's write
/// lock at the start, so while another writer holds it this one waits (up
/// to the busy timeout). A plain `BEGIN` reads first and can fail at once
/// with "database is locked" when it later tries to write after another
/// writer committed.
pub async fn begin_write(
    pool: &SqlitePool,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error> {
    pool.begin_with("BEGIN IMMEDIATE").await
}

/// Opens (creating if needed) the database at `path` and applies migrations.
pub async fn open(path: &Path) -> Result<SqlitePool, DbError> {
    let opts = options().filename(path).create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await
        .map_err(|source| DbError::Open {
            path: path.display().to_string(),
            source,
        })?;
    migrate(&pool).await?;
    Ok(pool)
}

/// Opens a private in-memory database with migrations applied. For tests.
pub async fn open_in_memory() -> Result<SqlitePool, DbError> {
    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .expect("static URL parses")
        .foreign_keys(true);
    // One connection: each in-memory connection would otherwise be its own database.
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .map_err(|source| DbError::Open {
            path: ":memory:".into(),
            source,
        })?;
    migrate(&pool).await?;
    Ok(pool)
}

async fn migrate(pool: &SqlitePool) -> Result<(), DbError> {
    sqlx::migrate!("./migrations").run(pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_apply_and_enforce_constraints() {
        let pool = open_in_memory().await.unwrap();

        // A volume needs at least one role.
        let err = sqlx::query(
            "INSERT INTO volume (name, path, role_download, role_archive, budget_bytes)
             VALUES ('x', '/x', 0, 0, 1)",
        )
        .execute(&pool)
        .await;
        assert!(err.is_err());

        // A torrent needs at least one infohash.
        let err = sqlx::query("INSERT INTO torrent (name) VALUES ('t')")
            .execute(&pool)
            .await;
        assert!(err.is_err());

        // Foreign keys are enforced.
        let err = sqlx::query(
            "INSERT INTO reservation (volume_id, bytes, reason) VALUES (999, 1, 'test')",
        )
        .execute(&pool)
        .await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn file_database_is_created_and_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILE);
        let pool = open(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO volume (name, path, role_download, role_archive, budget_bytes)
             VALUES ('a', '/a', 1, 1, 10)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let pool = open(&path).await.unwrap();
        let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM volume")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1);
    }
}
