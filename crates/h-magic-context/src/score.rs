//! Memory categories and decay-aware LRU/spaced-repetition scoring.
//!
//! Score formula:
//!   S(t) = min(10, I_0 * (1 + alpha * ln(1 + k)) * exp(-ln(2) / tau_eff * dt))
//!   tau_eff = tau * (1 + beta * k)
//!
//! - `ARCHITECTURE`, `CONSTRAINTS`, `ENVIRONMENT` have `tau = None` (no decay).
//! - `CONVENTIONS` defaults to `tau = 30` days.
//! - `PREFERENCES` defaults to `tau = 14` days and is global across projects.
//! - `dt` is elapsed days since `last_hit_at`. Auto-injection does not count as
//!   a hit; only explicit `ctx_search` recall increments `k` and updates
//!   `last_hit_at`.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::MemoryConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MemoryCategory {
    Architecture,
    Constraints,
    Conventions,
    Preferences,
    Environment,
}

impl MemoryCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Architecture => "ARCHITECTURE",
            Self::Constraints => "CONSTRAINTS",
            Self::Conventions => "CONVENTIONS",
            Self::Preferences => "PREFERENCES",
            Self::Environment => "ENVIRONMENT",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "ARCHITECTURE" => Ok(Self::Architecture),
            "CONSTRAINTS" => Ok(Self::Constraints),
            "CONVENTIONS" => Ok(Self::Conventions),
            "PREFERENCES" => Ok(Self::Preferences),
            "ENVIRONMENT" => Ok(Self::Environment),
            other => anyhow::bail!(
                "unknown memory category {other:?}; expected one of ARCHITECTURE, CONSTRAINTS, CONVENTIONS, PREFERENCES, ENVIRONMENT"
            ),
        }
    }

    /// Only `PREFERENCES` memories are shared across unrelated projects.
    pub const fn is_global(self) -> bool {
        matches!(self, Self::Preferences)
    }

    /// Base half-life `tau` in days, or `None` when the category never decays.
    pub fn half_life_days(self, params: &ScoringParams) -> Option<f64> {
        match self {
            Self::Architecture | Self::Constraints | Self::Environment => None,
            Self::Conventions => Some(params.conventions_half_life_days),
            Self::Preferences => Some(params.preferences_half_life_days),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ScoringParams {
    pub alpha: f64,
    pub beta: f64,
    pub archive_threshold: f64,
    pub conventions_half_life_days: f64,
    pub preferences_half_life_days: f64,
}

impl Default for ScoringParams {
    fn default() -> Self {
        Self {
            alpha: 0.4,
            beta: 0.2,
            archive_threshold: 0.15,
            conventions_half_life_days: 30.0,
            preferences_half_life_days: 14.0,
        }
    }
}

impl From<&MemoryConfig> for ScoringParams {
    fn from(config: &MemoryConfig) -> Self {
        Self {
            alpha: config.alpha,
            beta: config.beta,
            archive_threshold: config.archive_threshold,
            conventions_half_life_days: config.conventions_half_life_days,
            preferences_half_life_days: config.preferences_half_life_days,
        }
    }
}

/// Computes `S(t)` in `[0.0, 10.0]`.
pub fn score_memory(
    importance: f64,
    hit_count: u64,
    last_hit_at: DateTime<Utc>,
    now: DateTime<Utc>,
    category: MemoryCategory,
    params: &ScoringParams,
) -> f64 {
    let i0 = importance.clamp(0.0, 10.0);
    let k = hit_count as f64;
    let boost = 1.0 + params.alpha * (1.0 + k).ln();

    let decay = match category.half_life_days(params) {
        None => 1.0,
        Some(tau) if tau <= 0.0 => 0.0,
        Some(tau) => {
            let elapsed_secs = (now - last_hit_at).num_milliseconds().max(0) as f64 / 1_000.0;
            let dt_days = elapsed_secs / 86_400.0;
            let tau_eff = tau * (1.0 + params.beta * k);
            (-(std::f64::consts::LN_2 / tau_eff) * dt_days).exp()
        }
    };

    (i0 * boost * decay).clamp(0.0, 10.0)
}
