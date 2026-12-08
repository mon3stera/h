//! Hybrid memory recall (FTS5 + optional `sqlite-vec` + RRF + optional Rerank)
//! and score-gated `<project_memories>` auto-injection.

use std::{collections::HashMap, sync::Arc};

use chrono::{DateTime, Utc};
use serde::Serialize;
use tiktoken_rs::o200k_base_singleton;

use crate::{
    config::MemoryConfig,
    db::{Db, MemoryRecord, NewMemory, UpdateMemory},
    embedding::{Embedder, HttpEmbedder, HttpReranker, Reranker},
    score::{MemoryCategory, ScoringParams, score_memory},
};

const RRF_K: f64 = 60.0;
const MAX_SEARCH_LIMIT: usize = 50;

#[derive(Clone, Debug, Serialize)]
pub struct RecallHit {
    pub id: i64,
    pub category: MemoryCategory,
    pub scope_path: Option<String>,
    pub summary: String,
    pub content: String,
    pub importance: f64,
    pub hit_count: u64,
    pub was_archived: bool,
    pub rank_score: f64,
}

#[derive(Clone, Debug)]
pub struct InjectedMemories {
    pub xml: String,
    pub included: usize,
    pub archived_count: usize,
    pub tokens: usize,
}

#[derive(Clone)]
pub struct RecallEngine {
    db: Db,
    config: MemoryConfig,
    embedder: Option<Arc<dyn Embedder>>,
    reranker: Option<Arc<dyn Reranker>>,
}

impl RecallEngine {
    pub fn new(db: Db, config: MemoryConfig) -> anyhow::Result<Self> {
        let embedder: Option<Arc<dyn Embedder>> = match &config.embedding {
            Some(cfg) => {
                let client = HttpEmbedder::from_config(cfg)?;
                db.ensure_vec_index(client.model(), client.dimensions())?;
                Some(Arc::new(client))
            }
            None => None,
        };
        let reranker: Option<Arc<dyn Reranker>> = match &config.rerank {
            Some(cfg) => Some(Arc::new(HttpReranker::from_config(cfg)?)),
            None => None,
        };

        Ok(Self {
            db,
            config,
            embedder,
            reranker,
        })
    }

    /// Constructs a `RecallEngine` with custom embedder/reranker doubles (for
    /// tests or custom backends).
    pub fn with_components(
        db: Db,
        config: MemoryConfig,
        embedder: Option<Arc<dyn Embedder>>,
        reranker: Option<Arc<dyn Reranker>>,
    ) -> anyhow::Result<Self> {
        if let Some(emb) = &embedder {
            db.ensure_vec_index(emb.model(), emb.dimensions())?;
        }
        Ok(Self {
            db,
            config,
            embedder,
            reranker,
        })
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn config(&self) -> &MemoryConfig {
        &self.config
    }

    pub async fn write_memory(&self, new: NewMemory) -> anyhow::Result<MemoryRecord> {
        let vec = self
            .maybe_embed(&format!("{}\n{}", new.summary, new.content))
            .await;
        self.db.insert_memory(&new, vec.as_deref())
    }

    pub async fn update_memory(&self, update: UpdateMemory) -> anyhow::Result<MemoryRecord> {
        let vec = self
            .maybe_embed(&format!("{}\n{}", update.summary, update.content))
            .await;
        self.db.update_memory(&update, vec.as_deref())
    }

    pub fn delete_memory(&self, id: i64) -> anyhow::Result<bool> {
        self.db.delete_memory(id)
    }

    /// Reads one memory by exact `id`. When `record_hit` is true (e.g.
    /// `ctx_search(id=...)`), increments `hit_count`, updates `last_hit_at`,
    /// and clears `archived`.
    pub fn get_by_id(&self, id: i64, record_hit: bool) -> anyhow::Result<Option<RecallHit>> {
        let Some(rec) = self.db.get_memory(id)? else {
            return Ok(None);
        };
        let was_archived = rec.archived;
        if record_hit {
            self.db.record_recall_hits(&[id], Utc::now())?;
        }
        Ok(Some(RecallHit {
            id: rec.id,
            category: rec.category,
            scope_path: rec.scope_path,
            summary: rec.summary,
            content: rec.content,
            importance: rec.importance,
            hit_count: rec.hit_count + u64::from(record_hit),
            was_archived,
            rank_score: 1.0,
        }))
    }

    /// Hybrid recall: FTS5 BM25 + optional `sqlite-vec` KNN -> RRF fusion ->
    /// optional Rerank. Searches BOTH live and archived memories in
    /// `scope_path` (plus global `PREFERENCES`).
    ///
    /// When `record_hits` is true (`ctx_search`), every returned memory has
    /// its `hit_count` incremented, `last_hit_at` refreshed, and `archived`
    /// cleared.
    pub async fn search(
        &self,
        scope_path: &str,
        query: &str,
        category: Option<MemoryCategory>,
        limit: usize,
        record_hits: bool,
    ) -> anyhow::Result<Vec<RecallHit>> {
        let query = query.trim();
        anyhow::ensure!(!query.is_empty(), "search query must not be empty");

        let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
        let cand_limit = limit.saturating_mul(4).clamp(20, 100);

        let fts_hits = self
            .db
            .search_fts(scope_path, query, category, cand_limit)?;
        let fts_ids: Vec<i64> = fts_hits.into_iter().map(|(id, _)| id).collect();

        let vec_ids: Vec<i64> = if let Some(embedder) = &self.embedder {
            match embedder.embed(query).await {
                Ok(vec) => match self.db.search_vec(scope_path, &vec, category, cand_limit) {
                    Ok(hits) => hits.into_iter().map(|(id, _)| id).collect(),
                    Err(error) => {
                        tracing::warn!(
                            event = "magic_context.vec_search.failed",
                            error = error.to_string(),
                        );
                        Vec::new()
                    }
                },
                Err(error) => {
                    tracing::warn!(
                        event = "magic_context.embedding.failed",
                        error = error.to_string(),
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        let fused = rrf_fuse(&[&fts_ids, &vec_ids]);
        if fused.is_empty() {
            return Ok(Vec::new());
        }

        let mut candidates: Vec<(MemoryRecord, f64)> = Vec::new();
        for (id, rrf_score) in fused.into_iter().take(cand_limit) {
            if let Some(rec) = self.db.get_memory(id)? {
                candidates.push((rec, rrf_score));
            }
        }

        if let Some(reranker) = &self.reranker
            && candidates.len() > 1
        {
            let docs: Vec<String> = candidates
                .iter()
                .map(|(rec, _)| {
                    format!(
                        "[{}] {}\n{}",
                        rec.category.as_str(),
                        rec.summary,
                        rec.content
                    )
                })
                .collect();
            match reranker.rerank(query, &docs, limit).await {
                Ok(ranked) if !ranked.is_empty() => {
                    let mut reranked = Vec::with_capacity(ranked.len());
                    for (idx, rel_score) in ranked {
                        if let Some((rec, _)) = candidates.get(idx) {
                            reranked.push((rec.clone(), rel_score));
                        }
                    }
                    candidates = reranked;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        event = "magic_context.rerank.failed",
                        error = error.to_string(),
                    );
                }
            }
        }

        candidates.truncate(limit);

        let hit_ids: Vec<i64> = candidates.iter().map(|(rec, _)| rec.id).collect();
        if record_hits {
            self.db.record_recall_hits(&hit_ids, Utc::now())?;
        }

        let hits = candidates
            .into_iter()
            .map(|(rec, rank_score)| RecallHit {
                id: rec.id,
                category: rec.category,
                scope_path: rec.scope_path,
                summary: rec.summary,
                content: rec.content,
                importance: rec.importance,
                hit_count: rec.hit_count + u64::from(record_hits),
                was_archived: rec.archived,
                rank_score,
            })
            .collect();

        Ok(hits)
    }

    /// Lists both active and archived memories in `scope_path` (+ global
    /// `PREFERENCES`), optionally filtered by `category`, ranked by current
    /// memory score descending. Used when `ctx_search` is called with only
    /// `category` (or no `keywords`/`id`) to browse memories.
    pub fn list(
        &self,
        scope_path: &str,
        category: Option<MemoryCategory>,
        limit: usize,
        record_hits: bool,
    ) -> anyhow::Result<Vec<RecallHit>> {
        let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
        let now = Utc::now();
        let params = ScoringParams::from(&self.config);
        let records = self.db.list_for_scope(scope_path, category)?;

        let mut scored: Vec<(f64, MemoryRecord)> = records
            .into_iter()
            .map(|rec| {
                let s = score_memory(
                    rec.importance,
                    rec.hit_count,
                    rec.last_hit_at,
                    now,
                    rec.category,
                    &params,
                );
                (s, rec)
            })
            .collect();
        scored.sort_by(|(sa, ra), (sb, rb)| sb.total_cmp(sa).then_with(|| ra.id.cmp(&rb.id)));
        scored.truncate(limit);

        let hit_ids: Vec<i64> = scored.iter().map(|(_, r)| r.id).collect();
        if record_hits && !hit_ids.is_empty() {
            self.db.record_recall_hits(&hit_ids, now)?;
        }

        Ok(scored
            .into_iter()
            .map(|(rank_score, rec)| RecallHit {
                id: rec.id,
                category: rec.category,
                scope_path: rec.scope_path,
                summary: rec.summary,
                content: rec.content,
                importance: rec.importance,
                hit_count: rec.hit_count + u64::from(record_hits),
                was_archived: rec.archived,
                rank_score,
            })
            .collect())
    }

    /// Builds `<project_memories>` for automatic injection at session startup
    /// or compartment swap-in:
    /// - Pulls active project + global `PREFERENCES` memories
    /// - Scores each with `S(t)` without incrementing `hit_count`
    /// - Immediately archives any entry scoring `< archive_threshold` (0.15)
    /// - Emits ONLY `id` and `summary` (with category attribute), sorted by
    ///   score descending, stopping once `inject_token_budget` (4,000 tokens)
    ///   would be exceeded.
    pub fn build_injected_memories(
        &self,
        scope_path: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<InjectedMemories> {
        let params = ScoringParams::from(&self.config);
        let active = self.db.list_active_for_scope(scope_path)?;

        let mut to_archive = Vec::new();
        let mut surviving: Vec<(f64, MemoryRecord)> = Vec::new();

        for rec in active {
            let s = score_memory(
                rec.importance,
                rec.hit_count,
                rec.last_hit_at,
                now,
                rec.category,
                &params,
            );
            if s < params.archive_threshold {
                to_archive.push(rec.id);
            } else {
                surviving.push((s, rec));
            }
        }

        let archived_count = self.db.archive_memories(&to_archive)?;

        surviving.sort_by(|(sa, ra), (sb, rb)| sb.total_cmp(sa).then_with(|| ra.id.cmp(&rb.id)));

        let tokenizer = o200k_base_singleton();
        let open = "<project_memories>\n";
        let close = "</project_memories>";
        let budget = self.config.inject_token_budget;
        let wrapper_tokens = tokenizer.count_ordinary(open) + tokenizer.count_ordinary(close);

        let mut body = String::new();
        let mut used_tokens = wrapper_tokens;
        let mut included = 0_usize;

        for (_score, rec) in surviving {
            let line = format!(
                "  <memory id=\"{}\" category=\"{}\">{}</memory>\n",
                rec.id,
                rec.category.as_str(),
                xml_escape(&rec.summary)
            );
            let line_tokens = tokenizer.count_ordinary(&line);
            if used_tokens.saturating_add(line_tokens) > budget {
                break;
            }
            body.push_str(&line);
            used_tokens = used_tokens.saturating_add(line_tokens);
            included += 1;
        }

        let xml = if included == 0 {
            String::new()
        } else {
            format!("{open}{body}{close}")
        };

        Ok(InjectedMemories {
            xml,
            included,
            archived_count,
            tokens: if included == 0 { 0 } else { used_tokens },
        })
    }

    async fn maybe_embed(&self, text: &str) -> Option<Vec<f32>> {
        let embedder = self.embedder.as_ref()?;
        match embedder.embed(text).await {
            Ok(vec) => Some(vec),
            Err(error) => {
                tracing::warn!(
                    event = "magic_context.embedding.failed",
                    error = error.to_string(),
                );
                None
            }
        }
    }
}

/// Reciprocal Rank Fusion over one or more ranked id lists.
pub fn rrf_fuse(lists: &[&[i64]]) -> Vec<(i64, f64)> {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    for list in lists {
        for (rank, &id) in list.iter().enumerate() {
            *scores.entry(id).or_insert(0.0) += 1.0 / (RRF_K + (rank as f64) + 1.0);
        }
    }

    let mut ranked: Vec<(i64, f64)> = scores.into_iter().collect();
    ranked.sort_by(|(id_a, score_a), (id_b, score_b)| {
        score_b.total_cmp(score_a).then_with(|| id_a.cmp(id_b))
    });
    ranked
}

pub(crate) fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}
