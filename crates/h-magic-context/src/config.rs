//! Configuration structures for `h-magic-context`.
//!
//! Every field has a sensible default matching the RFC so users can run with
//! zero configuration (pure SQLite + FTS5) and opt in to vector embeddings,
//! reranking, or custom compaction budgets later.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const DEFAULT_DB_PATH: &str = "~/.h/h.db";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MagicContextConfig {
    #[serde(default)]
    pub context: ContextBudgetConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextBudgetConfig {
    /// Context usage fraction that triggers background Organizer compaction.
    #[serde(default = "default_trigger_ratio")]
    pub async_compact_trigger_ratio: f64,
    /// Context usage fraction that swaps in the prepared Compartment.
    #[serde(default = "default_swap_ratio")]
    pub async_compact_swap_ratio: f64,
    /// Fraction of the context window retained as raw tail when swapping.
    #[serde(default = "default_tail_keep_ratio")]
    pub tail_keep_ratio: f64,
    /// Maximum total tokens allowed for active compartments `[c1..ck]`.
    #[serde(default = "default_compartment_budget_tokens")]
    pub compartment_budget_tokens: usize,
    /// Number of most recent compartments passed as continuity references.
    #[serde(default = "default_organizer_ref_compartments")]
    pub organizer_ref_compartments: usize,
    /// Character cap per reference compartment handed to the organizer.
    #[serde(default = "default_organizer_ref_max_chars")]
    pub organizer_ref_max_chars: usize,
}

impl Default for ContextBudgetConfig {
    fn default() -> Self {
        Self {
            async_compact_trigger_ratio: default_trigger_ratio(),
            async_compact_swap_ratio: default_swap_ratio(),
            tail_keep_ratio: default_tail_keep_ratio(),
            compartment_budget_tokens: default_compartment_budget_tokens(),
            organizer_ref_compartments: default_organizer_ref_compartments(),
            organizer_ref_max_chars: default_organizer_ref_max_chars(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryConfig {
    #[serde(default = "default_db_path")]
    pub db_path: String,
    #[serde(default = "default_alpha")]
    pub alpha: f64,
    #[serde(default = "default_beta")]
    pub beta: f64,
    #[serde(default = "default_archive_threshold")]
    pub archive_threshold: f64,
    #[serde(default = "default_inject_token_budget")]
    pub inject_token_budget: usize,
    #[serde(default = "default_conventions_half_life_days")]
    pub conventions_half_life_days: f64,
    #[serde(default = "default_preferences_half_life_days")]
    pub preferences_half_life_days: f64,
    #[serde(default)]
    pub embedding: Option<EmbeddingConfig>,
    #[serde(default)]
    pub rerank: Option<RerankConfig>,
    #[serde(default)]
    pub dreamer: DreamerConfig,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            db_path: default_db_path(),
            alpha: default_alpha(),
            beta: default_beta(),
            archive_threshold: default_archive_threshold(),
            inject_token_budget: default_inject_token_budget(),
            conventions_half_life_days: default_conventions_half_life_days(),
            preferences_half_life_days: default_preferences_half_life_days(),
            embedding: None,
            rerank: None,
            dreamer: DreamerConfig::default(),
        }
    }
}

impl MemoryConfig {
    pub fn resolved_db_path(&self) -> PathBuf {
        PathBuf::from(shellexpand::tilde(&self.db_path).into_owned())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub dimensions: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RerankConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default = "default_rerank_top_n")]
    pub top_n: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DreamerConfig {
    #[serde(default = "default_dreamer_idle_minutes")]
    pub idle_minutes: u64,
    #[serde(default = "default_dreamer_max_turns")]
    pub max_turns: usize,
    #[serde(default)]
    pub model: Option<String>,
}

impl Default for DreamerConfig {
    fn default() -> Self {
        Self {
            idle_minutes: default_dreamer_idle_minutes(),
            max_turns: default_dreamer_max_turns(),
            model: None,
        }
    }
}

fn default_trigger_ratio() -> f64 {
    0.65
}

fn default_swap_ratio() -> f64 {
    0.80
}

fn default_tail_keep_ratio() -> f64 {
    0.15
}

fn default_compartment_budget_tokens() -> usize {
    40_000
}

fn default_organizer_ref_compartments() -> usize {
    6
}

fn default_organizer_ref_max_chars() -> usize {
    1_800
}

fn default_db_path() -> String {
    DEFAULT_DB_PATH.to_owned()
}

fn default_alpha() -> f64 {
    0.4
}

fn default_beta() -> f64 {
    0.2
}

fn default_archive_threshold() -> f64 {
    0.15
}

fn default_inject_token_budget() -> usize {
    4_000
}

fn default_conventions_half_life_days() -> f64 {
    30.0
}

fn default_preferences_half_life_days() -> f64 {
    14.0
}

fn default_rerank_top_n() -> usize {
    10
}

fn default_dreamer_idle_minutes() -> u64 {
    15
}

fn default_dreamer_max_turns() -> usize {
    100
}
