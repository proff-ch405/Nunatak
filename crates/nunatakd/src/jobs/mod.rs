//! Long-running work kept in the `job` table, so it survives restarts and
//! shows in the UI. See docs/architecture.md, section 6.
//!
//! Each job is driven by its own task. A job is a series of steps; after
//! every step its progress is written to the database, so a restart picks it
//! up at the last finished step. Steps are written so that running one
//! twice does no harm.

pub mod acquire;
pub mod crossseed;
pub mod fallback;
pub mod hash;
pub mod hfadd;
pub mod import;
pub mod migrate;
pub mod rolling;
pub mod seeding;
pub mod selection;
pub mod verify;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use tokio::sync::Semaphore;

use crate::AppState;

/// How often a job that is waiting (for a download, say) looks again.
pub const DEFAULT_POLL: Duration = Duration::from_secs(5);
/// Longest wait before retrying a step that failed for a passing reason,
/// such as the engine restarting.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(300);
/// Files hashed at once across all jobs. Hashing is limited by disk reads,
/// and one or two readers suit most storage.
const HASHERS: usize = 2;

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error("no job {0}")]
    NotFound(i64),
    #[error("job {id} is {state}, so it cannot be {action}")]
    WrongState {
        id: i64,
        state: String,
        action: &'static str,
    },
    #[error("that torrent already has a job in progress")]
    Busy,
}

/// Keeps track of which jobs have a task driving them.
pub struct Runner {
    driving: Mutex<HashSet<i64>>,
    poll: Duration,
    pub(crate) hashers: Semaphore,
    /// One gate per (from, to) volume pair, limiting copies between them.
    pairs: Mutex<HashMap<(String, String), Arc<Semaphore>>>,
}

impl Runner {
    /// The gate for copies from one volume to another, made on first use
    /// with `per_pair` permits.
    pub(crate) fn pair_gate(&self, from: &str, to: &str, per_pair: u8) -> Arc<Semaphore> {
        let mut pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        pairs
            .entry((from.to_owned(), to.to_owned()))
            .or_insert_with(|| Arc::new(Semaphore::new(usize::from(per_pair.max(1)))))
            .clone()
    }

    pub fn new(poll: Duration) -> Self {
        Self {
            driving: Mutex::new(HashSet::new()),
            poll,
            hashers: Semaphore::new(HASHERS),
            pairs: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for Runner {
    fn default() -> Self {
        Self::new(DEFAULT_POLL)
    }
}

/// A job as the API shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Job {
    pub id: i64,
    pub kind: String,
    pub state: String,
    pub torrent_id: Option<i64>,
    pub target: serde_json::Value,
    pub progress: Option<serde_json::Value>,
    pub attempts: i64,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Selects jobs with the given clauses. A macro so the SQL stays fixed.
macro_rules! job_select {
    ($rest:literal) => {
        concat!(
            "SELECT id, kind, state, torrent_id, target_json, progress_json, ",
            "attempts, error, created_at, updated_at FROM job ",
            $rest
        )
    };
}

fn job_from_row(row: &sqlx::sqlite::SqliteRow) -> Job {
    let json = |text: Option<String>| text.and_then(|t| serde_json::from_str(&t).ok());
    Job {
        id: row.get(0),
        kind: row.get(1),
        state: row.get(2),
        torrent_id: row.get(3),
        target: json(Some(row.get(4))).unwrap_or(serde_json::Value::Null),
        progress: json(row.get(5)),
        attempts: row.get(6),
        error: row.get(7),
        created_at: row.get(8),
        updated_at: row.get(9),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JobQuery {
    pub state: Option<String>,
    pub limit: Option<u32>,
}

pub async fn get(pool: &SqlitePool, id: i64) -> Result<Job, JobError> {
    let row = sqlx::query(job_select!("WHERE id = ?1"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(job_from_row).ok_or(JobError::NotFound(id))
}

/// Newest first.
pub async fn list(pool: &SqlitePool, query: &JobQuery) -> Result<Vec<Job>, JobError> {
    let rows = sqlx::query(job_select!(
        "WHERE ?1 IS NULL OR state = ?1 ORDER BY id DESC LIMIT ?2"
    ))
    .bind(&query.state)
    .bind(i64::from(query.limit.unwrap_or(100).min(1000)))
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(job_from_row).collect())
}

/// Records an action the daemon took in the audit log.
pub async fn audit(
    pool: &SqlitePool,
    action: &str,
    target: &str,
    detail: serde_json::Value,
) -> Result<(), sqlx::Error> {
    audit_as(pool, "nunatakd", action, target, detail).await
}

/// Records an action in the audit log. `actor` is "admin" for what the
/// admin did through the API, "nunatakd" for what the daemon did itself.
pub async fn audit_as(
    pool: &SqlitePool,
    actor: &str,
    action: &str,
    target: &str,
    detail: serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (actor, action, target, detail_json) VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(actor)
    .bind(action)
    .bind(target)
    .bind(detail.to_string())
    .execute(pool)
    .await?;
    Ok(())
}

/// What a step asks the driver to do next.
pub(crate) enum Next {
    /// Run the next step now.
    Continue,
    /// Look again after the poll interval.
    Wait,
    /// The job is finished.
    Done,
}

/// Why a step did not finish.
#[derive(Debug)]
pub(crate) enum StepError {
    /// Try the same step again later, for example while the engine restarts.
    Retry(String),
    /// Give up: the job fails with this reason.
    Fail(String),
}

impl From<sqlx::Error> for StepError {
    fn from(e: sqlx::Error) -> Self {
        StepError::Retry(format!("database: {e}"))
    }
}

/// Starts a task for every queued or running job. Called at start-up.
pub async fn resume_all(state: &AppState) -> Result<usize, JobError> {
    let ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM job WHERE state IN ('queued', 'running') ORDER BY id")
            .fetch_all(&state.pool)
            .await?;
    for &id in &ids {
        spawn(state, id);
    }
    // Torrents still on a download-only volume, for example after an
    // archive volume was added to the config.
    let seeding: Vec<i64> =
        sqlx::query_scalar("SELECT torrent_id FROM placement WHERE engine_state = 'seeding'")
            .fetch_all(&state.pool)
            .await?;
    let mut queued = 0;
    for torrent in seeding {
        if migrate::queue(state, torrent).await?.is_some() {
            queued += 1;
        }
    }
    Ok(ids.len() + queued)
}

/// Starts a task to drive job `id`, unless one is already driving it.
pub fn spawn(state: &AppState, id: i64) {
    if !state.jobs.driving.lock().expect("jobs lock").insert(id) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        drive(&state, id).await;
        state.jobs.driving.lock().expect("jobs lock").remove(&id);
        // A retry that came in as this task was ending found it still
        // registered and started nothing.
        if get(&state.pool, id)
            .await
            .is_ok_and(|j| j.state == "queued")
        {
            spawn(&state, id);
        }
    });
}

async fn drive(state: &AppState, id: i64) {
    // A job retried while its old task was still winding down is queued
    // again; the same task then runs it from the start.
    while drive_once(state, id).await {}
}

/// Runs a job until it ends. Returns true if it was queued again meanwhile.
async fn drive_once(state: &AppState, id: i64) -> bool {
    let started = sqlx::query(concat!(
        "UPDATE job SET state = 'running', attempts = attempts + 1, error = NULL, ",
        "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') ",
        "WHERE id = ?1 AND state IN ('queued', 'running') RETURNING kind"
    ))
    .bind(id)
    .fetch_optional(&state.pool)
    .await;
    let kind: String = match started {
        Ok(Some(row)) => row.get(0),
        Ok(None) => return false,
        Err(e) => {
            tracing::error!(job = id, "cannot start job: {e}");
            return false;
        }
    };
    let mut retry_wait = state.jobs.poll;
    loop {
        // Stop if the job was cancelled while the last step ran.
        match get(&state.pool, id).await {
            Ok(job) if job.state == "running" => {}
            Ok(job) => return job.state == "queued",
            Err(e) => {
                tracing::error!(job = id, "cannot read job: {e}");
                tokio::time::sleep(retry_wait).await;
                continue;
            }
        }
        let result = match kind.as_str() {
            acquire::KIND => acquire::step(state, id).await,
            migrate::KIND => migrate::step(state, id).await,
            hfadd::KIND => hfadd::step(state, id).await,
            verify::KIND => verify::step(state, id).await,
            import::KIND => import::step(state, id).await,
            other => Err(StepError::Fail(format!("unknown job kind {other:?}"))),
        };
        match result {
            Ok(Next::Continue) => retry_wait = state.jobs.poll,
            Ok(Next::Wait) => {
                retry_wait = state.jobs.poll;
                tokio::time::sleep(state.jobs.poll).await;
            }
            Ok(Next::Done) => {
                finish(&state.pool, id, "succeeded", None).await;
                tracing::info!(job = id, kind = %kind, "job finished");
                return false;
            }
            Err(StepError::Retry(why)) => {
                tracing::warn!(job = id, "job waiting to retry: {why}");
                note(&state.pool, id, &why).await;
                tokio::time::sleep(retry_wait).await;
                retry_wait = (retry_wait * 2).min(MAX_RETRY_WAIT);
            }
            Err(StepError::Fail(why)) => {
                tracing::warn!(job = id, kind = %kind, "job failed: {why}");
                clean_up(state, &kind, id).await;
                finish(&state.pool, id, "failed", Some(&why)).await;
                return false;
            }
        }
    }
}

async fn clean_up(state: &AppState, kind: &str, id: i64) {
    match kind {
        acquire::KIND => acquire::clean_up(state, id).await,
        migrate::KIND => migrate::clean_up(state, id).await,
        hfadd::KIND => hfadd::clean_up(state, id).await,
        import::KIND => import::clean_up(state, id).await,
        _ => {}
    }
}

/// Sets a final state, unless the job already left `running`.
async fn finish(pool: &SqlitePool, id: i64, to: &str, error: Option<&str>) {
    let done = sqlx::query(concat!(
        "UPDATE job SET state = ?2, error = ?3, ",
        "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') ",
        "WHERE id = ?1 AND state = 'running'"
    ))
    .bind(id)
    .bind(to)
    .bind(error)
    .execute(pool)
    .await;
    if let Err(e) = done {
        tracing::error!(job = id, "cannot record job state {to}: {e}");
    }
}

/// Records why a job is waiting, without failing it.
async fn note(pool: &SqlitePool, id: i64, why: &str) {
    let done = sqlx::query(concat!(
        "UPDATE job SET error = ?2, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') ",
        "WHERE id = ?1 AND state = 'running'"
    ))
    .bind(id)
    .bind(why)
    .execute(pool)
    .await;
    if let Err(e) = done {
        tracing::error!(job = id, "cannot record job note: {e}");
    }
}

/// Saves a step's progress, unless the job left `running`. Returns false if
/// it did, so the step can stop.
pub(crate) async fn save_progress<P: Serialize>(
    pool: &SqlitePool,
    id: i64,
    progress: &P,
) -> Result<bool, sqlx::Error> {
    let text = serde_json::to_string(progress).expect("progress serializes");
    let done = sqlx::query(concat!(
        "UPDATE job SET progress_json = ?2, error = NULL, ",
        "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') ",
        "WHERE id = ?1 AND state = 'running'"
    ))
    .bind(id)
    .bind(text)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Cancels a queued or running job and undoes what it started.
pub async fn cancel(state: &AppState, id: i64) -> Result<Job, JobError> {
    let job = get(&state.pool, id).await?;
    let changed = sqlx::query(concat!(
        "UPDATE job SET state = 'cancelled', ",
        "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') ",
        "WHERE id = ?1 AND state IN ('queued', 'running')"
    ))
    .bind(id)
    .execute(&state.pool)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(JobError::WrongState {
            id,
            state: job.state,
            action: "cancelled",
        });
    }
    clean_up(state, &job.kind, id).await;
    audit(
        &state.pool,
        "job.cancel",
        &format!("job/{id}"),
        serde_json::json!({ "kind": job.kind }),
    )
    .await?;
    get(&state.pool, id).await
}

/// Queues a failed or cancelled job again, from the start.
pub async fn retry(state: &AppState, id: i64) -> Result<Job, JobError> {
    let job = get(&state.pool, id).await?;
    let changed = sqlx::query(concat!(
        "UPDATE job SET state = 'queued', error = NULL, progress_json = NULL, ",
        "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') ",
        "WHERE id = ?1 AND state IN ('failed', 'cancelled')"
    ))
    .bind(id)
    .execute(&state.pool)
    .await;
    match changed {
        Ok(c) if c.rows_affected() == 1 => {}
        Ok(_) => {
            return Err(JobError::WrongState {
                id,
                state: job.state,
                action: "retried",
            });
        }
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return Err(JobError::Busy),
        Err(e) => return Err(e.into()),
    }
    spawn(state, id);
    get(&state.pool, id).await
}
