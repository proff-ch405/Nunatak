//! The planner's decisions, as a pure function of its inputs.
//!
//! Three passes, in order:
//!
//! 1. **Clean up.** A volume whose committed bytes (used plus reserved) are
//!    above its high-water mark (`fill_percent` of its budget) has held
//!    torrents removed, obsolete ones first and then lowest score first,
//!    until it is below the low-water mark (`fill_percent` minus
//!    `hysteresis_percent`). The gap stops add/remove thrashing.
//! 2. **Fetch.** Candidates, best score first, while a download slot is
//!    free and there is room under the high-water mark: on a download
//!    volume, and on an archive volume too when archive-only volumes exist,
//!    since that is where the data ends up.
//! 3. **Swap.** A candidate that does not fit where its data ends up may
//!    replace held torrents there whose scores are lower than its own by at
//!    least `swap_margin`. Space on a download volume is never made this
//!    way: it frees itself as migrations finish.
//!
//! Held torrents that are pinned, followed, added by hand, at a protected
//! tier, or busy with a job are never removed.

use std::collections::BTreeMap;

use serde::Serialize;

use super::Settings;
use super::score::{self, Breakdown, Intent, Signals};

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

/// A torrent Nunatak holds and seeds.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldItem {
    pub torrent_id: i64,
    pub provider: Option<String>,
    pub external_id: Option<String>,
    pub repo_id: Option<String>,
    pub volume: String,
    /// Bytes on disk.
    pub size: u64,
    /// The provider no longer lists it, or a newer torrent replaced it.
    pub obsolete: bool,
    /// A job (a migration, say) is working on it.
    pub busy: bool,
    pub signals: Signals,
}

/// A volume's budget and what is committed on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeState {
    pub name: String,
    pub download: bool,
    pub archive: bool,
    pub budget: u64,
    /// Used plus reserved bytes.
    pub committed: u64,
    /// Free space the filesystem reports, when known.
    pub disk_available: Option<u64>,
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
    pub fn label(self) -> &'static str {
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

/// What the planner decided for a held torrent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum HeldDecision {
    Keep,
    /// Never removed by the planner, for this reason.
    Protected {
        reason: &'static str,
    },
    /// Removed because its volume is over the high-water mark.
    RemoveOverBudget,
    /// Removed to make room for a better candidate.
    RemoveForSwap {
        provider: String,
        external_id: String,
    },
}

impl HeldDecision {
    pub fn removes(&self) -> bool {
        matches!(
            self,
            HeldDecision::RemoveOverBudget | HeldDecision::RemoveForSwap { .. }
        )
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
    /// Volume the download is expected to land on.
    pub volume: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HeldScored {
    pub torrent_id: i64,
    pub provider: Option<String>,
    pub external_id: Option<String>,
    pub repo_id: Option<String>,
    pub volume: String,
    pub size: u64,
    pub obsolete: bool,
    pub score: Breakdown,
    #[serde(flatten)]
    pub decision: HeldDecision,
}

/// The result of [`decide`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    /// Every candidate, best score first.
    pub scored: Vec<Scored>,
    /// Every held torrent, lowest score first.
    pub held: Vec<HeldScored>,
    /// How many candidates got each decision.
    pub counts: BTreeMap<&'static str, u64>,
}

impl Plan {
    pub fn fetches(&self) -> impl Iterator<Item = &Scored> {
        self.scored.iter().filter(|s| s.decision == Decision::Fetch)
    }

    pub fn removals(&self) -> impl Iterator<Item = &HeldScored> {
        self.held.iter().filter(|h| h.decision.removes())
    }
}

struct Vol {
    state: VolumeState,
    high: u64,
    low: u64,
}

impl Vol {
    fn free(&self) -> u64 {
        let free = self.high.saturating_sub(self.state.committed);
        match self.state.disk_available {
            Some(disk) => free.min(disk),
            None => free,
        }
    }
}

fn percent(budget: u64, p: u8) -> u64 {
    (u128::from(budget) * u128::from(p) / 100) as u64
}

fn protection(h: &HeldItem, settings: &Settings) -> Option<&'static str> {
    match h.signals.intent {
        Some(Intent::Pin) => return Some("pinned"),
        Some(Intent::Follow) => return Some("followed"),
        Some(Intent::Manual) => return Some("manual"),
        None => {}
    }
    if let (Some(tier), Some(max)) = (h.signals.tier, settings.protected_max_tier)
        && tier <= max
        && !h.obsolete
    {
        return Some("protected_tier");
    }
    if h.busy {
        return Some("busy");
    }
    None
}

/// Index of the volume with the most free room among those `want` accepts,
/// if that room is at least `size`.
fn fit(vols: &[Vol], size: u64, want: impl Fn(&VolumeState) -> bool) -> Option<usize> {
    vols.iter()
        .enumerate()
        .filter(|(_, v)| want(&v.state))
        .max_by_key(|(_, v)| v.free())
        .filter(|(_, v)| v.free() >= size)
        .map(|(i, _)| i)
}

pub fn decide(
    candidates: Vec<Candidate>,
    held: Vec<HeldItem>,
    volumes: Vec<VolumeState>,
    slots: u32,
    settings: &Settings,
) -> Plan {
    let weights = settings.weights();
    let low_percent = settings
        .fill_percent
        .saturating_sub(settings.hysteresis_percent);
    let mut vols: Vec<Vol> = volumes
        .into_iter()
        .map(|state| Vol {
            high: percent(state.budget, settings.fill_percent),
            low: percent(state.budget, low_percent),
            state,
        })
        .collect();
    let two_tier = vols.iter().any(|v| v.state.archive && !v.state.download);
    // Where fetched data ends up: archive-only volumes if there are any.
    let is_destination = |v: &VolumeState| {
        if two_tier {
            v.archive && !v.download
        } else {
            v.download
        }
    };

    // Held torrents, lowest score first; obsolete ones before the rest.
    let mut held: Vec<HeldScored> = held
        .into_iter()
        .map(|h| {
            let decision = match protection(&h, settings) {
                Some(reason) => HeldDecision::Protected { reason },
                None => HeldDecision::Keep,
            };
            HeldScored {
                score: score::score(&h.signals, &weights),
                torrent_id: h.torrent_id,
                provider: h.provider,
                external_id: h.external_id,
                repo_id: h.repo_id,
                volume: h.volume,
                size: h.size,
                obsolete: h.obsolete,
                decision,
            }
        })
        .collect();
    held.sort_by(|a, b| {
        b.obsolete
            .cmp(&a.obsolete)
            .then(a.score.total.total_cmp(&b.score.total))
            .then(a.torrent_id.cmp(&b.torrent_id))
    });

    // 1. Clean up volumes over their high-water mark.
    for v in &mut vols {
        if v.state.committed <= v.high {
            continue;
        }
        for h in held.iter_mut() {
            if v.state.committed <= v.low {
                break;
            }
            if h.volume == v.state.name && h.decision == HeldDecision::Keep {
                h.decision = HeldDecision::RemoveOverBudget;
                v.state.committed = v.state.committed.saturating_sub(h.size);
            }
        }
    }

    // 2 and 3. Fetch, swapping where it pays.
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
    let mut slots = slots;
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
            let placed = if two_tier {
                // Room to download is never made by removing anything: it
                // frees itself as migrations finish.
                fit(&vols, size, |v| v.download).and_then(|d| {
                    fit(&vols, size, is_destination)
                        .or_else(|| {
                            swap(
                                &mut vols,
                                &mut held,
                                &c,
                                b.total,
                                size,
                                settings,
                                &is_destination,
                            )
                        })
                        .map(|a| (d, a))
                })
            } else {
                fit(&vols, size, |v| v.download)
                    .or_else(|| {
                        swap(
                            &mut vols,
                            &mut held,
                            &c,
                            b.total,
                            size,
                            settings,
                            &is_destination,
                        )
                    })
                    .map(|d| (d, d))
            };
            match placed {
                Some((d, a)) => {
                    vols[d].state.committed += size;
                    if a != d {
                        vols[a].state.committed += size;
                    }
                    slots -= 1;
                    volume = Some(vols[d].state.name.clone());
                    Decision::Fetch
                }
                None => Decision::NoRoom,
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
        held,
        counts,
    }
}

/// Frees `size` on one destination volume by marking held torrents whose
/// score is below `score - swap_margin` for removal. Returns the volume, or
/// None (and marks nothing) if no volume can be freed enough.
fn swap(
    vols: &mut [Vol],
    held: &mut [HeldScored],
    c: &Candidate,
    score: f64,
    size: u64,
    settings: &Settings,
    is_destination: &impl Fn(&VolumeState) -> bool,
) -> Option<usize> {
    if !settings.swap_margin.is_finite() {
        return None;
    }
    let threshold = score - settings.swap_margin;
    let mut best: Option<(usize, Vec<usize>)> = None;
    for (vi, v) in vols.iter().enumerate() {
        if !is_destination(&v.state) {
            continue;
        }
        let mut free = v.free();
        let mut picked = Vec::new();
        // `held` is already lowest score first.
        for (hi, h) in held.iter().enumerate() {
            if free >= size {
                break;
            }
            if h.volume == v.state.name
                && h.decision == HeldDecision::Keep
                && h.score.total < threshold
            {
                free += h.size;
                picked.push(hi);
            }
        }
        if free >= size && best.as_ref().is_none_or(|(_, p)| picked.len() < p.len()) {
            best = Some((vi, picked));
        }
    }
    let (vi, picked) = best?;
    for hi in picked {
        let h = &mut held[hi];
        h.decision = HeldDecision::RemoveForSwap {
            provider: c.provider.clone(),
            external_id: c.external_id.clone(),
        };
        vols[vi].state.committed = vols[vi].state.committed.saturating_sub(h.size);
    }
    Some(vi)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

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

    fn held(id: i64, volume: &str, size: u64, seeders: i64) -> HeldItem {
        HeldItem {
            torrent_id: id,
            provider: Some("openface".into()),
            external_id: Some(format!("h{id}")),
            repo_id: Some(format!("org/h{id}")),
            volume: volume.into(),
            size,
            obsolete: false,
            busy: false,
            signals: Signals {
                tier: Some(2),
                seeders: Some(seeders),
                ..Signals::default()
            },
        }
    }

    fn vol(name: &str, download: bool, archive: bool, budget: u64, committed: u64) -> VolumeState {
        VolumeState {
            name: name.into(),
            download,
            archive,
            budget,
            committed,
            disk_available: None,
        }
    }

    fn one(budget: u64, committed: u64) -> Vec<VolumeState> {
        vec![vol("main", true, true, budget, committed)]
    }

    fn decisions(plan: &Plan) -> Vec<(&str, Decision)> {
        plan.scored
            .iter()
            .map(|s| (s.external_id.as_str(), s.decision))
            .collect()
    }

    fn removed(plan: &Plan) -> Vec<i64> {
        plan.removals().map(|h| h.torrent_id).collect()
    }

    fn no_swaps() -> Settings {
        Settings {
            swap_margin: f64::INFINITY,
            ..Settings::default()
        }
    }

    #[test]
    fn fetches_best_first_within_room_and_slots() {
        let c = vec![
            cand("common", GB, 20),
            cand("rare", GB, 0),
            cand("big", 50 * GB, 1),
        ];
        // 90% of 11 GB leaves 9.9 GB.
        let plan = decide(c.clone(), vec![], one(11 * GB, 0), 5, &Settings::default());
        assert_eq!(
            decisions(&plan),
            vec![
                ("rare", Decision::Fetch),
                ("big", Decision::NoRoom),
                ("common", Decision::Fetch),
            ]
        );
        assert_eq!(plan.counts["fetch"], 2);

        let plan = decide(c, vec![], one(11 * GB, 0), 1, &Settings::default());
        assert_eq!(plan.fetches().count(), 1);
        assert_eq!(plan.counts["no_slot"], 2);
    }

    #[test]
    fn skips_held_busy_unsafe_unknown_and_low_scores() {
        let mut held_c = cand("held", 10, 0);
        held_c.held = true;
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
            vec![held_c, busy, unsafe_, unlabelled, unknown, low],
            vec![],
            one(10_000, 0),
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
    fn spreads_over_download_volumes_like_the_acquire_job() {
        // Room under 90%: a has 100 bytes, b has 61.
        let vols = vec![vol("a", true, true, 112, 0), vol("b", true, true, 68, 0)];
        let plan = decide(
            vec![cand("x", 50, 0), cand("y", 50, 0), cand("z", 50, 0)],
            vec![],
            vols,
            9,
            &Settings::default(),
        );
        let volumes: Vec<_> = plan.fetches().map(|s| s.volume.clone().unwrap()).collect();
        assert_eq!(volumes, vec!["a", "b", "a"]);
    }

    #[test]
    fn two_tier_needs_room_on_the_archive_too() {
        let vols = vec![
            vol("fast", true, false, 100 * GB, 0),
            vol("bulk", false, true, 1000 * GB, 895 * GB),
        ];
        let plan = decide(vec![cand("x", 10 * GB, 0)], vec![], vols, 2, &no_swaps());
        assert_eq!(plan.scored[0].decision, Decision::NoRoom);
    }

    #[test]
    fn over_budget_removes_obsolete_then_lowest_until_the_low_mark() {
        // 100 GB budget: high 90, low 85. 95 committed.
        let mut obsolete = held(1, "main", 3 * GB, 0);
        obsolete.obsolete = true;
        let mut pinned = held(2, "main", 50 * GB, 100);
        pinned.signals.intent = Some(Intent::Pin);
        let common = held(3, "main", 4 * GB, 100);
        let rare = held(4, "main", 4 * GB, 0);
        let mut tier0 = held(5, "main", 4 * GB, 100);
        tier0.signals.tier = Some(0);
        let plan = decide(
            vec![],
            vec![obsolete, pinned, common, rare, tier0],
            one(100 * GB, 95 * GB),
            2,
            &Settings::default(),
        );
        // 95 - 3 (obsolete) = 92, - 4 (common, lowest score) = 88, - 4 (rare) = 84.
        assert_eq!(removed(&plan), vec![1, 3, 4]);
        let reasons: Vec<_> = plan
            .held
            .iter()
            .filter_map(|h| match &h.decision {
                HeldDecision::Protected { reason } => Some((h.torrent_id, *reason)),
                _ => None,
            })
            .collect();
        assert!(reasons.contains(&(2, "pinned")));
        assert!(reasons.contains(&(5, "protected_tier")));
    }

    #[test]
    fn hysteresis_leaves_a_volume_between_the_marks_alone() {
        let plan = decide(
            vec![],
            vec![held(1, "main", GB, 100)],
            one(100 * GB, 88 * GB),
            2,
            &Settings::default(),
        );
        assert_eq!(removed(&plan), Vec::<i64>::new());
    }

    #[test]
    fn swaps_only_for_a_clearly_better_candidate() {
        // Full volume: 90 of 100 GB committed.
        let vols = one(100 * GB, 90 * GB);
        let weak = held(1, "main", 10 * GB, 50);
        let mut strong = held(2, "main", 10 * GB, 0);
        strong.signals.tier = Some(1);
        let plan = decide(
            vec![cand("rare", 8 * GB, 0)],
            vec![weak.clone(), strong.clone()],
            vols.clone(),
            2,
            &Settings::default(),
        );
        assert_eq!(plan.scored[0].decision, Decision::Fetch, "{plan:#?}");
        assert_eq!(removed(&plan), vec![1]);
        assert!(matches!(
            &plan.held.iter().find(|h| h.torrent_id == 1).unwrap().decision,
            HeldDecision::RemoveForSwap { external_id, .. } if external_id == "rare"
        ));

        // Not by enough: a common candidate does not displace anything.
        let plan = decide(
            vec![cand("common", 8 * GB, 40)],
            vec![weak, strong],
            vols.clone(),
            2,
            &Settings::default(),
        );
        assert_eq!(plan.scored[0].decision, Decision::NoRoom);
        assert!(removed(&plan).is_empty());

        // Turned off.
        let plan = decide(
            vec![cand("rare", 8 * GB, 0)],
            vec![held(1, "main", 10 * GB, 50)],
            vols,
            2,
            &no_swaps(),
        );
        assert_eq!(plan.scored[0].decision, Decision::NoRoom);
    }

    #[test]
    fn swaps_free_the_archive_not_the_download_volume() {
        let vols = vec![
            vol("fast", true, false, 100 * GB, 0),
            vol("bulk", false, true, 100 * GB, 90 * GB),
        ];
        let plan = decide(
            vec![cand("rare", 8 * GB, 0)],
            vec![held(1, "bulk", 10 * GB, 50)],
            vols.clone(),
            2,
            &Settings::default(),
        );
        assert_eq!(plan.scored[0].decision, Decision::Fetch);
        assert_eq!(plan.scored[0].volume.as_deref(), Some("fast"));
        assert_eq!(removed(&plan), vec![1]);

        // A full download volume waits for migrations instead.
        let vols = vec![
            vol("fast", true, false, 100 * GB, 90 * GB),
            vol("bulk", false, true, 100 * GB, 0),
        ];
        let plan = decide(
            vec![cand("rare", 8 * GB, 0)],
            vec![held(1, "fast", 10 * GB, 50)],
            vols,
            2,
            &Settings::default(),
        );
        assert_eq!(plan.scored[0].decision, Decision::NoRoom);
        assert!(removed(&plan).is_empty());
    }
}
