//! The planner: decides what to fetch and what to remove, within the
//! storage budgets. See docs/architecture.md, sections 6 and 7.
//!
//! [`decide::decide`] is a pure function from candidates, held torrents,
//! volumes and settings to a plan, so it can be tested and shown without
//! side effects. [`run_once`] loads the inputs, calls it, and in `on` mode
//! removes what the plan removes and starts an acquire job for each fetch.
//! In `dry_run` mode, the default, the plan is only logged and shown at
//! `/api/v1/plan`.
//!
//! Moving data to archive volumes is not the planner's job: every acquire
//! that finishes on a download-only volume queues a migration.

pub mod cleanup;
pub mod decide;
pub mod score;

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use tokio::sync::{Mutex, RwLock};

use crate::AppState;
use crate::jobs::acquire::{self, AcquireRequest, Origin};
use crate::storage::Role;
use crate::storage::ledger;
pub use decide::{Candidate, Decision, HeldDecision, HeldScored, Plan, Scored, VolumeState};
use score::{Breakdown, Intent, Signals, Strategy, WeightOverrides, Weights};

/// Wait after start-up before the first plan, so catalog syncs and the
/// storage check can finish.
const FIRST_RUN_DELAY: Duration = Duration::from_secs(120);
/// Scored items kept in a report.
const REPORT_TOP: usize = 100;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// The planner does not run.
    Off,
    /// The planner works out a plan and shows it, and changes nothing.
    #[default]
    DryRun,
    /// The planner starts the downloads it plans.
    On,
}

/// The `[planner]` section of the config file.
///
/// ```toml
/// [planner]                       # optional; these are the defaults
/// mode = "dry_run"                # "off", "dry_run" or "on"
/// strategy = "balanced"           # "endangered-first", "user-first" or "balanced"
/// interval_minutes = 60
/// max_active_downloads = 2
/// fill_percent = 90               # high-water mark, of each volume's budget
/// hysteresis_percent = 5          # clean-up goes down to fill_percent minus this
/// min_score = 0.0
/// allowed_security = ["safe"]     # listings with another security status are skipped
/// protected_max_tier = 0          # never remove tiers at or below this; -1 for none
/// swap_margin = 1.0               # how much better a candidate must score to replace held data
///
/// [planner.weights]               # optional; each replaces the strategy's value
/// tier = 2.0
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub mode: Mode,
    pub strategy: Strategy,
    pub weights: WeightOverrides,
    pub interval_minutes: u64,
    pub max_active_downloads: u32,
    pub fill_percent: u8,
    pub hysteresis_percent: u8,
    pub min_score: f64,
    /// Security statuses that may be fetched. A listing with no status is
    /// allowed; providers other than OpenFace do not report one.
    pub allowed_security: Vec<String>,
    /// Held torrents at this tier or a more important one (a lower number)
    /// are never removed. None protects no tier.
    pub protected_max_tier: Option<i64>,
    /// A candidate replaces held torrents only if it scores at least this
    /// much more than each of them. Infinity turns swapping off; in JSON it
    /// is written and read as null.
    #[serde(deserialize_with = "margin_or_never")]
    pub swap_margin: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::DryRun,
            strategy: Strategy::Balanced,
            weights: WeightOverrides::default(),
            interval_minutes: 60,
            max_active_downloads: 2,
            fill_percent: 90,
            hysteresis_percent: 5,
            min_score: 0.0,
            allowed_security: vec!["safe".into()],
            protected_max_tier: Some(0),
            swap_margin: 1.0,
        }
    }
}

/// True when every volume that takes downloads is held back by backpressure.
fn all_download_volumes_pressured(state: &AppState) -> bool {
    let pressured = state.pressure.borrow();
    if pressured.volumes.is_empty() {
        return false;
    }
    state
        .volumes
        .iter()
        .filter(|v| v.roles.contains(&crate::storage::Role::Download))
        .all(|v| pressured.volumes.contains(&v.name))
}

fn margin_or_never<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(d)?.unwrap_or(f64::INFINITY))
}

impl Settings {
    pub fn weights(&self) -> Weights {
        self.weights.apply(self.strategy.weights())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.fill_percent == 0 || self.fill_percent > 100 {
            return Err("planner.fill_percent must be between 1 and 100".into());
        }
        if self.interval_minutes == 0 {
            return Err("planner.interval_minutes must be at least 1".into());
        }
        let w = self.weights();
        let all = [w.tier, w.scarcity, w.intent, w.usage, w.size];
        if all.iter().any(|x| !x.is_finite() || *x < 0.0) {
            return Err("planner weights must be zero or positive numbers".into());
        }
        if !self.min_score.is_finite() {
            return Err("planner.min_score must be a number".into());
        }
        if self.hysteresis_percent >= self.fill_percent {
            return Err("planner.hysteresis_percent must be less than fill_percent".into());
        }
        if self.swap_margin.is_nan() || self.swap_margin < 0.0 {
            return Err("planner.swap_margin must be zero or more".into());
        }
        Ok(())
    }
}

/// Every usable volume's budget and committed bytes.
pub async fn volumes(state: &AppState) -> Result<Vec<VolumeState>, ledger::LedgerError> {
    let probe = state.probe.read().await.clone();
    let summaries = ledger::summaries(&state.pool).await?;
    Ok(summaries
        .into_iter()
        .filter_map(|s| {
            let p = probe.as_ref().and_then(|p| p.volume(&s.name))?;
            if !p.ok {
                return None;
            }
            Some(VolumeState {
                download: s.roles.contains(&Role::Download),
                archive: s.roles.contains(&Role::Archive),
                budget: s.budget_bytes,
                committed: s.used_bytes.saturating_add(s.reserved_bytes),
                disk_available: p.available_bytes,
                name: s.name,
            })
        })
        .collect())
}

/// SQL for a listing's intents as a comma-separated list, with `l` the
/// listing and `s` its snapshot. A followed repository makes every one of
/// its revisions followed.
#[macro_export]
#[doc(hidden)]
macro_rules! intents_sql {
    () => {
        "coalesce((SELECT group_concat(i.kind) FROM intent i
                     WHERE i.snapshot_id = l.snapshot_id), '')
         || CASE WHEN EXISTS (SELECT 1 FROM follow fw WHERE fw.repo_type = s.repo_type
                              AND fw.repo_id = s.repo_id) THEN ',follow' ELSE '' END"
    };
}

/// Every current, ready listing with a torrent.
pub async fn candidates(pool: &SqlitePool) -> Result<Vec<Candidate>, sqlx::Error> {
    let rows = sqlx::query(concat!(
        "SELECT p.name, l.external_id, s.repo_id, l.subset,
                coalesce(l.size_bytes,
                         (SELECT sum(f.size) FROM snapshot_file f WHERE f.snapshot_id = l.snapshot_id)),
                l.security_status, l.tier, l.seeders, l.slice_min_seeders,
                EXISTS (SELECT 1 FROM placement pl WHERE pl.torrent_id = t.id
                        AND pl.engine_state = 'seeding'),
                EXISTS (SELECT 1 FROM job j WHERE j.torrent_id = t.id
                        AND j.state IN ('queued', 'running'))
                OR EXISTS (SELECT 1 FROM placement pl WHERE pl.torrent_id = t.id
                           AND pl.engine_state IS NOT 'seeding'),
                ",
        crate::intents_sql!(),
        ",
         (SELECT u.served_count FROM snapshot_usage u WHERE u.snapshot_id = s.id),
         (SELECT u.views FROM snapshot_usage u WHERE u.snapshot_id = s.id)",
        "
         FROM listing l
         JOIN provider p ON p.id = l.provider_id
         JOIN snapshot s ON s.id = l.snapshot_id
         JOIN torrent t ON t.id = (SELECT max(t2.id) FROM torrent t2
                                   WHERE t2.listing_id = l.id AND t2.superseded_by IS NULL)
         WHERE l.ready = 1 AND l.stale_count = 0 AND p.enabled = 1"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let size: Option<i64> = row.get(4);
            let size = size.and_then(|n| u64::try_from(n).ok());
            let held: bool = row.get(9);
            let intents: Option<String> = row.get(11);
            let intent = intents
                .as_deref()
                .unwrap_or("")
                .split(',')
                .filter_map(Intent::parse)
                .max();
            Candidate {
                provider: row.get(0),
                external_id: row.get(1),
                repo_id: row.get(2),
                subset: row.get(3),
                size,
                security_status: row.get(5),
                held,
                busy: row.get(10),
                signals: Signals {
                    tier: row.get(6),
                    seeders: row.get(7),
                    slice_min_seeders: row.get(8),
                    intent,
                    usage: crate::stats::usage_score(
                        row.get::<Option<i64>, _>(12).unwrap_or(0),
                        row.get::<Option<i64>, _>(13).unwrap_or(0),
                    ),
                    bytes_to_fetch: if held { 0 } else { size.unwrap_or(0) },
                },
            }
        })
        .collect())
}

/// The newest revision of each repository followed with `auto_fetch`, one
/// listing per part (the best-seeded), skipping parts already held, being
/// fetched, cancelled, or failed in the last day.
async fn followed_fetches(
    pool: &SqlitePool,
    settings: &Settings,
) -> Result<Vec<(String, String, String, Vec<String>)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT p.name, l.external_id, s.repo_id, coalesce(l.subset, ''), l.security_status,
                fw.file_filter
         FROM follow fw
         JOIN snapshot s ON s.id = (
             SELECT s2.id FROM snapshot s2
             WHERE s2.repo_type = fw.repo_type AND s2.repo_id = fw.repo_id
               AND s2.revision IS NOT NULL
               AND EXISTS (SELECT 1 FROM listing l2 JOIN torrent t2 ON t2.listing_id = l2.id
                           WHERE l2.snapshot_id = s2.id AND l2.ready = 1 AND l2.stale_count = 0)
             ORDER BY s2.first_seen_at DESC, s2.id DESC LIMIT 1)
         JOIN listing l ON l.snapshot_id = s.id AND l.ready = 1 AND l.stale_count = 0
         JOIN provider p ON p.id = l.provider_id AND p.enabled = 1
         WHERE fw.auto_fetch = 1
           AND EXISTS (SELECT 1 FROM torrent t WHERE t.listing_id = l.id
                       AND t.superseded_by IS NULL)
           AND NOT EXISTS (
               SELECT 1 FROM listing lx JOIN torrent tx ON tx.listing_id = lx.id
               WHERE lx.snapshot_id = s.id
                 AND coalesce(lx.subset, '') = coalesce(l.subset, '')
                 AND (EXISTS (SELECT 1 FROM placement px WHERE px.torrent_id = tx.id)
                      OR EXISTS (SELECT 1 FROM job jx WHERE jx.torrent_id = tx.id
                                 AND (jx.state IN ('queued', 'running', 'cancelled')
                                      OR (jx.state = 'failed'
                                          AND jx.updated_at > strftime('%Y-%m-%dT%H:%M:%fZ',
                                                                       'now', '-1 day'))))))
         ORDER BY s.repo_id, coalesce(l.subset, ''), coalesce(l.seeders, -1) DESC, l.id",
    )
    .fetch_all(pool)
    .await?;
    let mut out: Vec<(String, String, String, Vec<String>)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for r in rows {
        let repo_id: String = r.get(2);
        let subset: String = r.get(3);
        let security: Option<String> = r.get(4);
        if security.is_some_and(|s| !settings.allowed_security.contains(&s)) {
            continue;
        }
        if seen.insert((repo_id.clone(), subset)) {
            let filter = crate::jobs::selection::Selection::from_json(
                r.get::<Option<String>, _>(5).as_deref(),
            );
            out.push((r.get(0), r.get(1), repo_id, filter.patterns().to_vec()));
        }
    }
    Ok(out)
}

/// An action the planner took or would take.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Action {
    /// "fetch" or "remove".
    pub kind: &'static str,
    pub provider: Option<String>,
    pub external_id: Option<String>,
    pub repo_id: Option<String>,
    pub torrent_id: Option<i64>,
    pub size: Option<u64>,
    pub volume: Option<String>,
    pub score: Breakdown,
    /// Why a removal was planned: "over_budget" or "swap".
    pub reason: Option<&'static str>,
    /// Set when a fetch was carried out: the job it started.
    pub job_id: Option<i64>,
    /// Set when the action was carried out.
    pub done: bool,
    pub error: Option<String>,
}

/// What `/api/v1/plan` shows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub generated_at: String,
    pub mode: Mode,
    pub strategy: Strategy,
    pub weights: Weights,
    pub volumes: Vec<VolumeState>,
    pub free_slots: u32,
    pub candidates: usize,
    pub counts: BTreeMap<&'static str, u64>,
    /// Removals first, then fetches.
    pub actions: Vec<Action>,
    /// The best-scoring candidates and what was decided for each.
    pub top: Vec<Scored>,
    /// The lowest-scoring held torrents and what was decided for each.
    pub held: Vec<HeldScored>,
}

/// The planner's settings and its latest report.
pub struct Planner {
    /// The settings in use: the config file's, or those saved from the web UI.
    settings: std::sync::RwLock<Settings>,
    /// The config file's settings, restored by a reset.
    file: Settings,
    /// Whether the settings in use were saved from the web UI.
    saved: std::sync::atomic::AtomicBool,
    report: RwLock<Option<Report>>,
    running: Mutex<()>,
}

impl Planner {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings: std::sync::RwLock::new(settings.clone()),
            file: settings,
            saved: std::sync::atomic::AtomicBool::new(false),
            report: RwLock::new(None),
            running: Mutex::new(()),
        }
    }

    /// The settings in use now.
    pub fn settings(&self) -> Settings {
        self.settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The config file's settings.
    pub fn file_settings(&self) -> &Settings {
        &self.file
    }

    /// Whether the settings in use were saved from the web UI.
    pub fn is_saved(&self) -> bool {
        self.saved.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn put(&self, settings: Settings, saved: bool) {
        *self
            .settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
        self.saved
            .store(saved, std::sync::atomic::Ordering::Relaxed);
    }

    pub async fn report(&self) -> Option<Report> {
        self.report.read().await.clone()
    }
}

impl Default for Planner {
    fn default() -> Self {
        Self::new(Settings::default())
    }
}

/// Key of the planner's section in the `setting` table.
const SETTING_KEY: &str = "planner";

/// Applies settings saved from the web UI, if any. A saved value that no
/// longer parses or validates is ignored with a warning.
pub async fn load_saved(state: &AppState) -> Result<(), sqlx::Error> {
    let text: Option<String> = sqlx::query_scalar("SELECT value_json FROM setting WHERE key = ?1")
        .bind(SETTING_KEY)
        .fetch_optional(&state.pool)
        .await?;
    let Some(text) = text else { return Ok(()) };
    match serde_json::from_str::<Settings>(&text)
        .map_err(|e| e.to_string())
        .and_then(|s| s.validate().map(|()| s))
    {
        Ok(settings) => {
            tracing::info!("planner settings saved in the web UI replace the config file's");
            state.planner.put(settings, true);
        }
        Err(e) => tracing::warn!("ignoring saved planner settings: {e}"),
    }
    Ok(())
}

/// Checks, saves and applies new settings. They take effect at the next plan.
pub async fn save(state: &AppState, settings: Settings) -> Result<(), SettingsError> {
    settings.validate().map_err(SettingsError::Invalid)?;
    let json =
        serde_json::to_string(&settings).map_err(|e| SettingsError::Invalid(e.to_string()))?;
    sqlx::query(
        "INSERT INTO setting (key, value_json) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .bind(SETTING_KEY)
    .bind(&json)
    .execute(&state.pool)
    .await?;
    crate::jobs::audit_as(
        &state.pool,
        "admin",
        "settings.planner",
        SETTING_KEY,
        serde_json::from_str(&json).unwrap_or_default(),
    )
    .await?;
    state.planner.put(settings, true);
    Ok(())
}

/// Goes back to the config file's settings.
pub async fn reset(state: &AppState) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM setting WHERE key = ?1")
        .bind(SETTING_KEY)
        .execute(&state.pool)
        .await?;
    crate::jobs::audit_as(
        &state.pool,
        "admin",
        "settings.planner.reset",
        SETTING_KEY,
        serde_json::Value::Null,
    )
    .await?;
    state.planner.put(state.planner.file.clone(), false);
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("the planner is turned off")]
    Off,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Ledger(#[from] ledger::LedgerError),
}

/// Works out a plan and, in `on` mode, carries it out.
pub async fn run_once(state: &AppState) -> Result<Report, PlanError> {
    let planner = &state.planner;
    let settings = &planner.settings();
    if settings.mode == Mode::Off {
        return Err(PlanError::Off);
    }
    let _one_at_a_time = planner.running.lock().await;
    let carry_out = settings.mode == Mode::On;

    let volumes = volumes(state).await?;
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM job WHERE kind = ?1 AND state IN ('queued', 'running')",
    )
    .bind(acquire::KIND)
    .fetch_one(&state.pool)
    .await?;
    let mut slots = settings
        .max_active_downloads
        .saturating_sub(u32::try_from(active).unwrap_or(u32::MAX));
    if all_download_volumes_pressured(state) {
        tracing::info!("no new downloads: the download volumes are waiting for the archive");
        slots = 0;
    }

    // New revisions of repositories followed with auto_fetch come first.
    // The admin asked for them, so they are fetched in dry-run mode too.
    let mut actions = Vec::new();
    for (provider, external_id, repo_id, files) in followed_fetches(&state.pool, settings).await? {
        if slots == 0 {
            break;
        }
        let mut action = Action {
            kind: "fetch",
            provider: Some(provider.clone()),
            external_id: Some(external_id.clone()),
            repo_id: Some(repo_id),
            torrent_id: None,
            size: None,
            volume: None,
            score: Breakdown::default(),
            reason: Some("followed"),
            job_id: None,
            done: false,
            error: None,
        };
        let req = AcquireRequest {
            provider: provider.clone(),
            external_id: external_id.clone(),
            files,
        };
        match acquire::create(state, &req, Origin::Planner).await {
            Ok(job) => {
                action.job_id = Some(job.id);
                action.done = true;
                slots -= 1;
            }
            Err(e) => action.error = Some(e.to_string()),
        }
        crate::jobs::audit(
            &state.pool,
            "plan.fetch_followed",
            &format!("{provider}/{external_id}"),
            serde_json::json!({ "job": action.job_id, "error": action.error }),
        )
        .await?;
        actions.push(action);
    }

    let candidates = candidates(&state.pool).await?;
    let held = cleanup::held(&state.pool).await?;
    let count = candidates.len();
    let plan = decide::decide(candidates, held, volumes.clone(), slots, settings);

    // Removals first, so the space is free before downloads reserve it.
    for h in plan.removals() {
        let reason = match h.decision {
            HeldDecision::RemoveForSwap { .. } => "swap",
            _ => "over_budget",
        };
        let mut action = Action {
            kind: "remove",
            provider: h.provider.clone(),
            external_id: h.external_id.clone(),
            repo_id: h.repo_id.clone(),
            torrent_id: Some(h.torrent_id),
            size: Some(h.size),
            volume: Some(h.volume.clone()),
            score: h.score,
            reason: Some(reason),
            job_id: None,
            done: false,
            error: None,
        };
        if carry_out {
            match cleanup::remove(state, h.torrent_id).await {
                Ok(_) => action.done = true,
                Err(e) => action.error = Some(e.to_string()),
            }
            crate::jobs::audit(
                &state.pool,
                "plan.remove",
                &format!("torrent/{}", h.torrent_id),
                serde_json::json!({
                    "reason": reason,
                    "decision": h.decision,
                    "score": h.score,
                    "size": h.size,
                    "volume": h.volume,
                    "error": action.error,
                }),
            )
            .await?;
        }
        actions.push(action);
    }
    for s in plan.fetches() {
        let mut action = Action {
            kind: "fetch",
            provider: Some(s.provider.clone()),
            external_id: Some(s.external_id.clone()),
            repo_id: Some(s.repo_id.clone()),
            torrent_id: None,
            size: s.size,
            volume: s.volume.clone(),
            score: s.score,
            reason: None,
            job_id: None,
            done: false,
            error: None,
        };
        if carry_out {
            let req = AcquireRequest {
                provider: s.provider.clone(),
                external_id: s.external_id.clone(),
                files: Vec::new(),
            };
            match acquire::create(state, &req, Origin::Planner).await {
                Ok(job) => {
                    action.job_id = Some(job.id);
                    action.done = true;
                }
                Err(e) => action.error = Some(e.to_string()),
            }
            crate::jobs::audit(
                &state.pool,
                "plan.fetch",
                &format!("{}/{}", s.provider, s.external_id),
                serde_json::json!({
                    "score": s.score,
                    "size": s.size,
                    "job": action.job_id,
                    "error": action.error,
                }),
            )
            .await?;
        }
        actions.push(action);
    }

    let generated_at: String = sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')")
        .fetch_one(&state.pool)
        .await?;
    let report = Report {
        generated_at,
        mode: settings.mode,
        strategy: settings.strategy,
        weights: settings.weights(),
        volumes,
        free_slots: slots,
        candidates: count,
        counts: plan.counts.clone(),
        actions,
        top: plan.scored.into_iter().take(REPORT_TOP).collect(),
        held: plan.held.into_iter().take(REPORT_TOP).collect(),
    };
    for a in &report.actions {
        tracing::info!(
            dry_run = !carry_out,
            kind = a.kind,
            reason = a.reason,
            provider = a.provider.as_deref(),
            external_id = a.external_id.as_deref(),
            size = a.size,
            score = a.score.total,
            job = a.job_id,
            error = a.error.as_deref(),
            "plan action"
        );
    }
    tracing::info!(
        mode = ?settings.mode,
        candidates = count,
        actions = report.actions.len(),
        "plan ready"
    );
    *planner.report.write().await = Some(report.clone());
    Ok(report)
}

/// Plans on the configured interval until the daemon stops. The settings
/// are read again before each plan, so changes from the web UI apply
/// without a restart; while the planner is off it checks once a minute.
pub async fn run(state: AppState) {
    tokio::time::sleep(FIRST_RUN_DELAY).await;
    loop {
        let settings = state.planner.settings();
        if settings.mode == Mode::Off {
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        if let Err(e) = run_once(&state).await {
            tracing::error!("planning failed: {e}");
        }
        tokio::time::sleep(Duration::from_secs(settings.interval_minutes * 60)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_checked() {
        assert!(Settings::default().validate().is_ok());
        let bad = Settings {
            fill_percent: 0,
            ..Settings::default()
        };
        assert!(bad.validate().is_err());
        let bad = Settings {
            hysteresis_percent: 90,
            ..Settings::default()
        };
        assert!(bad.validate().is_err());
        let bad = Settings {
            weights: WeightOverrides {
                size: Some(-1.0),
                ..WeightOverrides::default()
            },
            ..Settings::default()
        };
        assert!(bad.validate().is_err());
        let parsed: Settings = toml::from_str(
            "mode = \"on\"\nstrategy = \"endangered-first\"\nprotected_max_tier = -1\n[weights]\ntier = 9\n",
        )
        .unwrap();
        assert_eq!(parsed.mode, Mode::On);
        assert_eq!(parsed.weights().tier, 9.0);
        assert_eq!(parsed.weights().scarcity, 4.0);
        assert_eq!(parsed.protected_max_tier, Some(-1));
    }
}
