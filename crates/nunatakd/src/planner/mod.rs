//! The planner: decides what to fetch next, within the storage budget.
//! See docs/architecture.md, sections 6 and 7.
//!
//! [`decide`] is a pure function from candidates, free space and settings to
//! a list of actions, so it can be tested and shown without side effects.
//! [`run_once`] loads the inputs, calls it, and in `on` mode starts an
//! acquire job for each fetch. In `dry_run` mode, the default, the plan is
//! only logged and shown at `/api/v1/plan`.
//!
//! The only action so far is "fetch". Migration, de-seeding and deletion
//! come with later steps.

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
/// fill_percent = 90               # of each download volume's budget
/// min_score = 0.0
/// allowed_security = ["safe"]     # listings with another security status are skipped
///
/// [planner.weights]               # optional; each replaces the strategy's value
/// tier = 2.0
/// ```
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub mode: Mode,
    pub strategy: Strategy,
    pub weights: WeightOverrides,
    pub interval_minutes: u64,
    pub max_active_downloads: u32,
    pub fill_percent: u8,
    pub min_score: f64,
    /// Security statuses that may be fetched. A listing with no status is
    /// allowed; providers other than OpenFace do not report one.
    pub allowed_security: Vec<String>,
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
            min_score: 0.0,
            allowed_security: vec!["safe".into()],
        }
    }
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
        Ok(())
    }
}

/// A listing the planner could fetch.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub provider: String,
    pub external_id: String,
    pub repo_id: String,
    pub subset: Option<String>,
    pub size: Option<u64>,
    pub security_status: Option<String>,
    /// Nunatak already holds this torrent.
    pub held: bool,
    /// A job is already working on it.
    pub busy: bool,
    pub signals: Signals,
}

/// Room for new downloads on one volume, under the fill limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Room {
    pub volume: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Fetch,
    Held,
    InProgress,
    NoRoom,
    NoSlot,
    BelowMinScore,
    SizeUnknown,
    Security,
}

impl Decision {
    fn label(self) -> &'static str {
        match self {
            Decision::Fetch => "fetch",
            Decision::Held => "held",
            Decision::InProgress => "in_progress",
            Decision::NoRoom => "no_room",
            Decision::NoSlot => "no_slot",
            Decision::BelowMinScore => "below_min_score",
            Decision::SizeUnknown => "size_unknown",
            Decision::Security => "security",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Scored {
    pub provider: String,
    pub external_id: String,
    pub repo_id: String,
    pub subset: Option<String>,
    pub size: Option<u64>,
    pub score: Breakdown,
    pub decision: Decision,
    /// Volume the planner expects the download to land on.
    pub volume: Option<String>,
}

/// The result of [`decide`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    /// Every candidate, best score first.
    pub scored: Vec<Scored>,
    /// How many candidates got each decision.
    pub counts: BTreeMap<&'static str, u64>,
}

impl Plan {
    pub fn fetches(&self) -> impl Iterator<Item = &Scored> {
        self.scored.iter().filter(|s| s.decision == Decision::Fetch)
    }
}

/// Scores every candidate and picks what to fetch: best first, while there
/// is a free download slot and a volume with room for it.
pub fn decide(candidates: Vec<Candidate>, room: &[Room], slots: u32, settings: &Settings) -> Plan {
    let weights = settings.weights();
    let mut room: Vec<Room> = room.to_vec();
    let mut slots = slots;
    let mut scored: Vec<(Candidate, Breakdown)> = candidates
        .into_iter()
        .map(|c| {
            let b = score::score(&c.signals, &weights);
            (c, b)
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.total
            .total_cmp(&a.1.total)
            .then_with(|| a.0.external_id.cmp(&b.0.external_id))
    });

    let mut out = Vec::with_capacity(scored.len());
    let mut counts = BTreeMap::new();
    for (c, b) in scored {
        let mut volume = None;
        let decision = if c.held {
            Decision::Held
        } else if c.busy {
            Decision::InProgress
        } else if c
            .security_status
            .as_ref()
            .is_some_and(|s| !settings.allowed_security.contains(s))
        {
            Decision::Security
        } else if b.total < settings.min_score {
            Decision::BelowMinScore
        } else if c.size.is_none_or(|s| s == 0) {
            Decision::SizeUnknown
        } else if slots == 0 {
            Decision::NoSlot
        } else {
            let size = c.size.unwrap_or(0);
            // The acquire job picks the volume with the most room.
            match room.iter_mut().max_by_key(|r| r.bytes) {
                Some(r) if r.bytes >= size => {
                    r.bytes -= size;
                    slots -= 1;
                    volume = Some(r.volume.clone());
                    Decision::Fetch
                }
                _ => Decision::NoRoom,
            }
        };
        *counts.entry(decision.label()).or_insert(0) += 1;
        out.push(Scored {
            provider: c.provider,
            external_id: c.external_id,
            repo_id: c.repo_id,
            subset: c.subset,
            size: c.size,
            score: b,
            decision,
            volume,
        });
    }
    Plan {
        scored: out,
        counts,
    }
}

/// Room on each usable download volume, under the fill limit.
pub async fn room(state: &AppState, fill_percent: u8) -> Result<Vec<Room>, ledger::LedgerError> {
    let probe = state.probe.read().await.clone();
    let summaries = ledger::summaries(&state.pool).await?;
    Ok(summaries
        .into_iter()
        .filter(|s| s.roles.contains(&Role::Download))
        .filter(|s| {
            probe
                .as_ref()
                .and_then(|p| p.volume(&s.name))
                .is_some_and(|v| v.ok)
        })
        .map(|s| {
            let limit = (u128::from(s.budget_bytes) * u128::from(fill_percent) / 100) as u64;
            let mut bytes = limit
                .saturating_sub(s.used_bytes)
                .saturating_sub(s.reserved_bytes);
            if let Some(disk) = probe
                .as_ref()
                .and_then(|p| p.volume(&s.name))
                .and_then(|v| v.available_bytes)
            {
                bytes = bytes.min(disk);
            }
            Room {
                volume: s.name,
                bytes,
            }
        })
        .collect())
}

/// Every current, ready listing with a torrent.
pub async fn candidates(pool: &SqlitePool) -> Result<Vec<Candidate>, sqlx::Error> {
    let rows = sqlx::query(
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
                (SELECT group_concat(i.kind) FROM intent i WHERE i.snapshot_id = l.snapshot_id)
         FROM listing l
         JOIN provider p ON p.id = l.provider_id
         JOIN snapshot s ON s.id = l.snapshot_id
         JOIN torrent t ON t.id = (SELECT max(t2.id) FROM torrent t2
                                   WHERE t2.listing_id = l.id AND t2.superseded_by IS NULL)
         WHERE l.ready = 1 AND l.stale_count = 0 AND p.enabled = 1",
    )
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
                    usage: 0.0,
                    bytes_to_fetch: if held { 0 } else { size.unwrap_or(0) },
                },
            }
        })
        .collect())
}

/// An action the planner took or would take.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Action {
    pub kind: &'static str,
    pub provider: String,
    pub external_id: String,
    pub repo_id: String,
    pub size: Option<u64>,
    pub volume: Option<String>,
    pub score: Breakdown,
    /// Set when the action was carried out: the job it started.
    pub job_id: Option<i64>,
    pub error: Option<String>,
}

/// What `/api/v1/plan` shows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub generated_at: String,
    pub mode: Mode,
    pub strategy: Strategy,
    pub weights: Weights,
    pub room: Vec<Room>,
    pub free_slots: u32,
    pub candidates: usize,
    pub counts: BTreeMap<&'static str, u64>,
    pub actions: Vec<Action>,
    /// The best-scoring candidates and what was decided for each.
    pub top: Vec<Scored>,
}

/// The planner's settings and its latest report.
pub struct Planner {
    pub settings: Settings,
    report: RwLock<Option<Report>>,
    running: Mutex<()>,
}

impl Planner {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            report: RwLock::new(None),
            running: Mutex::new(()),
        }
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

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("the planner is turned off in the config file")]
    Off,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Ledger(#[from] ledger::LedgerError),
}

/// Works out a plan and, in `on` mode, carries it out.
pub async fn run_once(state: &AppState) -> Result<Report, PlanError> {
    let planner = &state.planner;
    let settings = &planner.settings;
    if settings.mode == Mode::Off {
        return Err(PlanError::Off);
    }
    let _one_at_a_time = planner.running.lock().await;

    let room = room(state, settings.fill_percent).await?;
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM job WHERE kind = ?1 AND state IN ('queued', 'running')",
    )
    .bind(acquire::KIND)
    .fetch_one(&state.pool)
    .await?;
    let slots = settings
        .max_active_downloads
        .saturating_sub(u32::try_from(active).unwrap_or(u32::MAX));
    let candidates = candidates(&state.pool).await?;
    let count = candidates.len();
    let plan = decide(candidates, &room, slots, settings);

    let mut actions = Vec::new();
    for s in plan.fetches() {
        let mut action = Action {
            kind: "fetch",
            provider: s.provider.clone(),
            external_id: s.external_id.clone(),
            repo_id: s.repo_id.clone(),
            size: s.size,
            volume: s.volume.clone(),
            score: s.score,
            job_id: None,
            error: None,
        };
        if settings.mode == Mode::On {
            let req = AcquireRequest {
                provider: s.provider.clone(),
                external_id: s.external_id.clone(),
            };
            match acquire::create(state, &req, Origin::Planner).await {
                Ok(job) => action.job_id = Some(job.id),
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
        room,
        free_slots: slots,
        candidates: count,
        counts: plan.counts.clone(),
        actions,
        top: plan.scored.into_iter().take(REPORT_TOP).collect(),
    };
    for a in &report.actions {
        tracing::info!(
            dry_run = settings.mode == Mode::DryRun,
            provider = %a.provider,
            external_id = %a.external_id,
            size = a.size,
            score = a.score.total,
            job = a.job_id,
            error = a.error.as_deref(),
            "plan: fetch"
        );
    }
    tracing::info!(
        mode = ?settings.mode,
        candidates = count,
        fetches = report.actions.len(),
        "plan ready"
    );
    *planner.report.write().await = Some(report.clone());
    Ok(report)
}

/// Plans on the configured interval until the daemon stops.
pub async fn run(state: AppState) {
    let settings = state.planner.settings.clone();
    if settings.mode == Mode::Off {
        tracing::info!("the planner is turned off in the config file");
        return;
    }
    tokio::time::sleep(FIRST_RUN_DELAY).await;
    let interval = Duration::from_secs(settings.interval_minutes * 60);
    loop {
        if let Err(e) = run_once(&state).await {
            tracing::error!("planning failed: {e}");
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: &str, size: u64, seeders: i64) -> Candidate {
        Candidate {
            provider: "openface".into(),
            external_id: id.into(),
            repo_id: format!("org/{id}"),
            subset: None,
            size: Some(size),
            security_status: Some("safe".into()),
            held: false,
            busy: false,
            signals: Signals {
                tier: Some(1),
                seeders: Some(seeders),
                bytes_to_fetch: size,
                ..Signals::default()
            },
        }
    }

    fn room(bytes: u64) -> Vec<Room> {
        vec![Room {
            volume: "main".into(),
            bytes,
        }]
    }

    fn decisions(plan: &Plan) -> Vec<(&str, Decision)> {
        plan.scored
            .iter()
            .map(|s| (s.external_id.as_str(), s.decision))
            .collect()
    }

    #[test]
    fn fetches_best_first_within_room_and_slots() {
        let gb = 1_000_000_000;
        let c = vec![
            cand("common", gb, 20),
            cand("rare", gb, 0),
            cand("big", 50 * gb, 1),
        ];
        let plan = decide(c.clone(), &room(10 * gb), 5, &Settings::default());
        assert_eq!(
            decisions(&plan),
            vec![
                ("rare", Decision::Fetch),
                ("big", Decision::NoRoom),
                ("common", Decision::Fetch),
            ]
        );
        assert_eq!(plan.counts["fetch"], 2);

        let plan = decide(c, &room(10 * gb), 1, &Settings::default());
        assert_eq!(plan.fetches().count(), 1);
        assert_eq!(plan.counts["no_slot"], 2);
    }

    #[test]
    fn skips_held_busy_unsafe_unknown_and_low_scores() {
        let mut held = cand("held", 10, 0);
        held.held = true;
        let mut busy = cand("busy", 10, 0);
        busy.busy = true;
        let mut unsafe_ = cand("unsafe", 10, 0);
        unsafe_.security_status = Some("flagged".into());
        let mut unlabelled = cand("unlabelled", 10, 0);
        unlabelled.security_status = None;
        let mut unknown = cand("unknown", 10, 0);
        unknown.size = None;
        let mut low = cand("low", 10, 1000);
        low.signals.tier = None;
        let settings = Settings {
            min_score: 0.1,
            ..Settings::default()
        };
        let plan = decide(
            vec![held, busy, unsafe_, unlabelled, unknown, low],
            &room(1000),
            9,
            &settings,
        );
        let mut d = decisions(&plan);
        d.sort_by_key(|(id, _)| *id);
        assert_eq!(
            d,
            vec![
                ("busy", Decision::InProgress),
                ("held", Decision::Held),
                ("low", Decision::BelowMinScore),
                ("unknown", Decision::SizeUnknown),
                ("unlabelled", Decision::Fetch),
                ("unsafe", Decision::Security),
            ]
        );
    }

    #[test]
    fn spreads_over_volumes_like_the_acquire_job() {
        let rooms = vec![
            Room {
                volume: "a".into(),
                bytes: 100,
            },
            Room {
                volume: "b".into(),
                bytes: 60,
            },
        ];
        let plan = decide(
            vec![cand("x", 50, 0), cand("y", 50, 0), cand("z", 50, 0)],
            &rooms,
            9,
            &Settings::default(),
        );
        let volumes: Vec<_> = plan.fetches().map(|s| s.volume.clone().unwrap()).collect();
        assert_eq!(volumes, vec!["a", "b", "a"]);
    }

    #[test]
    fn settings_are_checked() {
        assert!(Settings::default().validate().is_ok());
        let bad = Settings {
            fill_percent: 0,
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
        let parsed: Settings =
            toml::from_str("mode = \"on\"\nstrategy = \"endangered-first\"\n[weights]\ntier = 9\n")
                .unwrap();
        assert_eq!(parsed.mode, Mode::On);
        assert_eq!(parsed.weights().tier, 9.0);
        assert_eq!(parsed.weights().scarcity, 4.0);
    }
}
