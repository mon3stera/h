//! `h-magic-context`: chorda plugin providing SQLite-backed memory with
//! decay scoring, hybrid recall (FTS5 + optional `sqlite-vec` + RRF + optional
//! reranking), paragraph numbering (`§N§`), async Compartment compaction, and
//! background Dreamer verification.

pub mod compactor;
pub mod config;
pub mod db;
pub mod dreamer;
pub mod embedding;
pub mod organizer;
pub mod plugin;
pub mod recall;
pub mod scope;
pub mod score;
pub mod session_state;
pub mod tokenize;
pub mod tools;

#[cfg(test)]
mod tests;

pub use config::{
    ContextBudgetConfig, DreamerConfig, EmbeddingConfig, MagicContextConfig, MemoryConfig,
    RerankConfig,
};
pub use db::{
    CompartmentRow, Db, MemoryRecord, NewMemory, ParagraphRow, PendingDreamSession, SessionFactRow,
    StaleSignalRow, UpdateMemory,
};
pub use plugin::{MagicContextPlugin, ScopePath};
pub use recall::{InjectedMemories, RecallEngine, RecallHit};
pub use score::{MemoryCategory, ScoringParams, score_memory};
