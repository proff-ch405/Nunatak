//! Priority scores. See docs/architecture.md, section 7.
//!
//! ```text
//! score = w_tier     * tier_weight(tier)
//!       + w_scarcity * scarcity(seeders, slice minimum)
//!       + w_intent   * intent_weight(pin | follow | manual)
//!       + w_usage    * usage(...)
//!       - w_size     * size_cost(bytes still to fetch)
//! ```
//!
//! Every term is between 0 and 1 before weighting, so the weights read as
//! the relative importance of each signal.

use serde::{Deserialize, Serialize};

/// Named weight presets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Rare and high-tier items first, whatever the user follows.
    EndangeredFirst,
    /// What the user pins and follows first.
    UserFirst,
    #[default]
    Balanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weights {
    pub tier: f64,
    pub scarcity: f64,
    pub intent: f64,
    pub usage: f64,
    pub size: f64,
}

impl Strategy {
    pub fn weights(self) -> Weights {
        match self {
            Strategy::EndangeredFirst => Weights {
                tier: 3.0,
                scarcity: 4.0,
                intent: 1.0,
                usage: 0.5,
                size: 1.0,
            },
            Strategy::UserFirst => Weights {
                tier: 1.0,
                scarcity: 1.0,
                intent: 5.0,
                usage: 2.0,
                size: 1.0,
            },
            Strategy::Balanced => Weights {
                tier: 2.0,
                scarcity: 2.0,
                intent: 2.0,
                usage: 1.0,
                size: 1.0,
            },
        }
    }
}

/// Weights given in the config file replace those of the strategy one by one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WeightOverrides {
    pub tier: Option<f64>,
    pub scarcity: Option<f64>,
    pub intent: Option<f64>,
    pub usage: Option<f64>,
    pub size: Option<f64>,
}

impl WeightOverrides {
    pub fn apply(&self, mut w: Weights) -> Weights {
        w.tier = self.tier.unwrap_or(w.tier);
        w.scarcity = self.scarcity.unwrap_or(w.scarcity);
        w.intent = self.intent.unwrap_or(w.intent);
        w.usage = self.usage.unwrap_or(w.usage);
        w.size = self.size.unwrap_or(w.size);
        w
    }
}

/// Why the user wants something kept, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    Manual,
    Follow,
    Pin,
}

impl Intent {
    pub fn parse(kind: &str) -> Option<Intent> {
        match kind {
            "pin" => Some(Intent::Pin),
            "follow" => Some(Intent::Follow),
            "manual" => Some(Intent::Manual),
            _ => None,
        }
    }
}

/// What scoring needs to know about one listing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Signals {
    /// OpenFace tier: 0 is the most important.
    pub tier: Option<i64>,
    pub seeders: Option<i64>,
    /// Lowest seeder count across slices, where the provider reports it.
    pub slice_min_seeders: Option<i64>,
    pub intent: Option<Intent>,
    /// Not measured yet; always 0 for now.
    pub usage: f64,
    /// Bytes still to fetch: 0 when the data is already held.
    pub bytes_to_fetch: u64,
}

/// A score and the terms that make it up, after weighting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Breakdown {
    pub total: f64,
    pub tier: f64,
    pub scarcity: f64,
    pub intent: f64,
    pub usage: f64,
    pub size: f64,
}

pub fn tier_weight(tier: Option<i64>) -> f64 {
    match tier {
        Some(0) => 1.0,
        Some(1) => 0.6,
        Some(2) => 0.3,
        _ => 0.0,
    }
}

/// `1 / (1 + seeders)`, using the scarcest slice when there are slices.
/// An unknown count scores as if there were one seeder.
pub fn scarcity(seeders: Option<i64>, slice_min: Option<i64>) -> f64 {
    let seeders = match (seeders, slice_min) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => 1,
    };
    1.0 / (1.0 + seeders.max(0) as f64)
}

pub fn intent_weight(intent: Option<Intent>) -> f64 {
    match intent {
        Some(Intent::Pin) => 1.0,
        Some(Intent::Follow) => 0.7,
        Some(Intent::Manual) => 0.5,
        None => 0.0,
    }
}

/// Grows with the logarithm of the size: 1 GB costs about 0.1, 1 TB 1.0.
/// Data already held costs nothing.
pub fn size_cost(bytes: u64) -> f64 {
    const GB: f64 = 1e9;
    let gb = bytes as f64 / GB;
    ((1.0 + gb).ln() / (1.0 + 1000.0f64).ln()).min(1.5)
}

pub fn score(s: &Signals, w: &Weights) -> Breakdown {
    let tier = w.tier * tier_weight(s.tier);
    let scarcity = w.scarcity * scarcity(s.seeders, s.slice_min_seeders);
    let intent = w.intent * intent_weight(s.intent);
    let usage = w.usage * s.usage.clamp(0.0, 1.0);
    let size = w.size * size_cost(s.bytes_to_fetch);
    Breakdown {
        total: tier + scarcity + intent + usage - size,
        tier,
        scarcity,
        intent,
        usage,
        size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rarer_and_higher_tier_scores_higher() {
        let w = Strategy::Balanced.weights();
        let base = Signals {
            tier: Some(1),
            seeders: Some(5),
            bytes_to_fetch: 10_000_000_000,
            ..Signals::default()
        };
        let rare = Signals {
            seeders: Some(0),
            ..base.clone()
        };
        let tier0 = Signals {
            tier: Some(0),
            ..base.clone()
        };
        assert!(score(&rare, &w).total > score(&base, &w).total);
        assert!(score(&tier0, &w).total > score(&base, &w).total);
    }

    #[test]
    fn slice_minimum_counts() {
        assert_eq!(scarcity(Some(20), Some(0)), 1.0);
        assert_eq!(scarcity(None, None), 0.5);
        assert_eq!(scarcity(Some(-3), None), 1.0);
    }

    #[test]
    fn held_data_costs_nothing_and_size_grows_slowly() {
        assert_eq!(size_cost(0), 0.0);
        let gb = size_cost(1_000_000_000);
        let tb = size_cost(1_000_000_000_000);
        assert!(gb > 0.05 && gb < 0.15, "{gb}");
        assert!((tb - 1.0).abs() < 0.01, "{tb}");
    }

    #[test]
    fn strategies_differ_on_user_intent() {
        let followed = Signals {
            intent: Some(Intent::Follow),
            seeders: Some(30),
            ..Signals::default()
        };
        let rare = Signals {
            seeders: Some(0),
            tier: Some(0),
            ..Signals::default()
        };
        let user = Strategy::UserFirst.weights();
        let endangered = Strategy::EndangeredFirst.weights();
        assert!(score(&rare, &endangered).total > score(&followed, &endangered).total);
        let tilted = WeightOverrides {
            intent: Some(20.0),
            ..WeightOverrides::default()
        }
        .apply(user);
        assert!(score(&followed, &tilted).total > score(&rare, &tilted).total);
    }
}
