//! Unit and integration tests for M1: SQLite schema, scoring, archival,
//! CJK+ASCII FTS5, `sqlite-vec` KNN, RRF fusion, reranking, and 4000-token
//! auto-injection.

use std::sync::Arc;

use chrono::{Duration, Utc};

use crate::{
    config::MemoryConfig,
    db::{Db, NewMemory},
    embedding::{Embedder, Reranker},
    recall::{RecallEngine, rrf_fuse},
    score::{MemoryCategory, ScoringParams, score_memory},
};

struct FakeEmbedder {
    fail: bool,
}

#[async_trait::async_trait]
impl Embedder for FakeEmbedder {
    fn model(&self) -> &str {
        "fake-embed-v1"
    }

    fn dimensions(&self) -> usize {
        4
    }

    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        if self.fail {
            anyhow::bail!("simulated embedding outage");
        }
        // Deterministic 4D embedding separating rust/sqlite/chinese topics.
        let t = text.to_lowercase();
        let v0 = if t.contains("rust") || t.contains("cargo") {
            1.0
        } else {
            0.0
        };
        let v1 = if t.contains("sqlite") || t.contains("fts") || t.contains("数据库") {
            1.0
        } else {
            0.0
        };
        let v2 = if t.contains("chorda") || t.contains("plugin") || t.contains("插件") {
            1.0
        } else {
            0.0
        };
        let v3 = if t.contains("prefer") || t.contains("偏好") || t.contains("concise") {
            1.0
        } else {
            0.1
        };
        Ok(vec![v0, v1, v2, v3])
    }
}

struct ReverseReranker {
    fail: bool,
}

#[async_trait::async_trait]
impl Reranker for ReverseReranker {
    async fn rerank(
        &self,
        _query: &str,
        documents: &[String],
        top_n: usize,
    ) -> anyhow::Result<Vec<(usize, f64)>> {
        if self.fail {
            anyhow::bail!("simulated rerank outage");
        }
        // Reverse order to prove reranker actually reorders RRF output.
        let mut out = Vec::new();
        for (rank, idx) in (0..documents.len()).rev().enumerate() {
            if rank >= top_n {
                break;
            }
            out.push((idx, 1.0 - (rank as f64) * 0.1));
        }
        Ok(out)
    }
}

#[test]
fn scoring_handles_non_decaying_and_decaying_categories() {
    let params = ScoringParams::default();
    let now = Utc::now();
    let old = now - Duration::days(365);

    // ARCHITECTURE, CONSTRAINTS, ENVIRONMENT have tau = None (no decay).
    for cat in [
        MemoryCategory::Architecture,
        MemoryCategory::Constraints,
        MemoryCategory::Environment,
    ] {
        let s = score_memory(8.0, 0, old, now, cat, &params);
        assert!((s - 8.0).abs() < 1e-9, "{cat:?} must not decay");
    }

    // CONVENTIONS decays with tau = 30d; at 30d with k = 0 it halves.
    let s30 = score_memory(
        8.0,
        0,
        now - Duration::days(30),
        now,
        MemoryCategory::Conventions,
        &params,
    );
    assert!((s30 - 4.0).abs() < 1e-6, "got {s30}");

    // PREFERENCES decays with tau = 14d; after 100d with k = 0 it drops below 0.15.
    let s100 = score_memory(
        8.0,
        0,
        now - Duration::days(100),
        now,
        MemoryCategory::Preferences,
        &params,
    );
    assert!(s100 < 0.15, "expected < 0.15, got {s100}");

    // Higher hit count k increases both amplitude and effective half-life.
    let k0 = score_memory(
        5.0,
        0,
        now - Duration::days(28),
        now,
        MemoryCategory::Preferences,
        &params,
    );
    let k5 = score_memory(
        5.0,
        5,
        now - Duration::days(28),
        now,
        MemoryCategory::Preferences,
        &params,
    );
    assert!(k5 > k0 * 2.0, "expected k=5 ({k5}) >> k=0 ({k0})");

    // Score is capped at 10.0.
    let capped = score_memory(10.0, 100, now, now, MemoryCategory::Architecture, &params);
    assert!((capped - 10.0).abs() < 1e-9);
}

#[tokio::test]
async fn auto_injection_archives_low_score_and_does_not_increment_hits() {
    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db.clone(), MemoryConfig::default()).unwrap();
    let now = Utc::now();

    let arch = recall
        .write_memory(NewMemory {
            category: MemoryCategory::Architecture,
            scope_path: "/repo/a".to_owned(),
            summary: "Uses chorda plugin kernel".to_owned(),
            content: "Full architecture details".to_owned(),
            importance: 8.0,
        })
        .await
        .unwrap();

    let stale_pref = recall
        .write_memory(NewMemory {
            category: MemoryCategory::Preferences,
            scope_path: "/repo/a".to_owned(),
            summary: "Old preference".to_owned(),
            content: "Prefer verbose logs".to_owned(),
            importance: 4.0,
        })
        .await
        .unwrap();

    // Push preference 120 days into the past so S(t) < 0.15.
    db.set_memory_hit_stats(stale_pref.id, 0, now - Duration::days(120))
        .unwrap();

    // Also add a memory in another project that must not leak into /repo/a.
    recall
        .write_memory(NewMemory {
            category: MemoryCategory::Architecture,
            scope_path: "/repo/other".to_owned(),
            summary: "Other repo secret".to_owned(),
            content: "Should not appear in /repo/a".to_owned(),
            importance: 9.0,
        })
        .await
        .unwrap();

    let injected = recall.build_injected_memories("/repo/a", now).unwrap();
    assert_eq!(injected.included, 1);
    assert_eq!(injected.archived_count, 1);
    assert!(injected.xml.contains("Uses chorda plugin kernel"));
    assert!(!injected.xml.contains("Full architecture details"));
    assert!(!injected.xml.contains("Old preference"));
    assert!(!injected.xml.contains("Other repo secret"));

    // Auto-injection MUST NOT increment hit_count.
    let arch_after = db.get_memory(arch.id).unwrap().unwrap();
    assert_eq!(arch_after.hit_count, 0);

    // The low-score preference must now be archived in SQLite.
    let pref_after = db.get_memory(stale_pref.id).unwrap().unwrap();
    assert!(pref_after.archived);

    // Explicit ctx_search still finds the archived preference AND un-archives it.
    let hits = recall
        .search("/repo/a", "verbose preference", None, 10, true)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, stale_pref.id);
    assert!(hits[0].was_archived);
    assert_eq!(hits[0].content, "Prefer verbose logs");

    let pref_revived = db.get_memory(stale_pref.id).unwrap().unwrap();
    assert!(!pref_revived.archived);
    assert_eq!(pref_revived.hit_count, 1);
}

#[tokio::test]
async fn auto_injection_respects_token_budget() {
    let db = Db::open_in_memory().unwrap();
    let cfg = MemoryConfig {
        inject_token_budget: 60,
        ..MemoryConfig::default()
    };
    let recall = RecallEngine::new(db, cfg).unwrap();

    for i in 0..15 {
        recall
            .write_memory(NewMemory {
                category: MemoryCategory::Architecture,
                scope_path: "/repo/a".to_owned(),
                summary: format!(
                    "Architectural decision number {i} describing subsystem wiring and boundaries"
                ),
                content: "body".to_owned(),
                importance: 9.0 - (i as f64) * 0.1,
            })
            .await
            .unwrap();
    }

    let injected = recall
        .build_injected_memories("/repo/a", Utc::now())
        .unwrap();
    assert!(injected.included > 0);
    assert!(injected.included < 15);
    assert!(injected.tokens <= 60);
    // Highest-scored item (#0) must appear first.
    assert!(injected.xml.contains("decision number 0"));
}

#[tokio::test]
async fn bilingual_fts5_finds_chinese_and_english_memories() {
    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db, MemoryConfig::default()).unwrap();

    recall
        .write_memory(NewMemory {
            category: MemoryCategory::Architecture,
            scope_path: "/repo/a".to_owned(),
            summary: "记忆系统采用异步压缩与SQLite持久化".to_owned(),
            content: "达到65%启动organizer，达到80%替换compartment".to_owned(),
            importance: 8.0,
        })
        .await
        .unwrap();

    let cn_hits = recall
        .search("/repo/a", "异步压缩 持久化", None, 5, true)
        .await
        .unwrap();
    assert_eq!(cn_hits.len(), 1);
    assert!(cn_hits[0].summary.contains("SQLite"));

    let mixed_hits = recall
        .search("/repo/a", "compartment 80", None, 5, true)
        .await
        .unwrap();
    assert_eq!(mixed_hits.len(), 1);
}

#[tokio::test]
async fn hybrid_vec_rrf_and_optional_rerank_work_and_degrade_gracefully() {
    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::with_components(
        db.clone(),
        MemoryConfig::default(),
        Some(Arc::new(FakeEmbedder { fail: false })),
        Some(Arc::new(ReverseReranker { fail: false })),
    )
    .unwrap();

    let m1 = recall
        .write_memory(NewMemory {
            category: MemoryCategory::Architecture,
            scope_path: "/repo/a".to_owned(),
            summary: "SQLite FTS5 数据库索引".to_owned(),
            content: "Uses SQLite WAL and FTS5".to_owned(),
            importance: 8.0,
        })
        .await
        .unwrap();
    let m2 = recall
        .write_memory(NewMemory {
            category: MemoryCategory::Architecture,
            scope_path: "/repo/a".to_owned(),
            summary: "Chorda plugin architecture".to_owned(),
            content: "SQLite lives in a chorda plugin".to_owned(),
            importance: 7.0,
        })
        .await
        .unwrap();

    // Verify RRF combines two ranked lists properly.
    let fused = rrf_fuse(&[&[m1.id, m2.id], &[m2.id, m1.id]]);
    assert_eq!(fused.len(), 2);
    assert!((fused[0].1 - fused[1].1).abs() < 1e-12);

    // Hybrid search with ReverseReranker succeeds and returns both hits.
    let hits = recall
        .search("/repo/a", "sqlite", None, 10, false)
        .await
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].id, m2.id, "reranker reversed the candidate list");

    // Failing embedder + failing reranker degrades gracefully back to FTS5.
    let degraded = RecallEngine::with_components(
        db,
        MemoryConfig::default(),
        Some(Arc::new(FakeEmbedder { fail: true })),
        Some(Arc::new(ReverseReranker { fail: true })),
    )
    .unwrap();
    let fallback_hits = degraded
        .search("/repo/a", "sqlite", None, 10, false)
        .await
        .unwrap();
    assert_eq!(fallback_hits.len(), 2);
    assert_eq!(fallback_hits[0].id, m1.id);
}

#[test]
fn dream_lease_prevents_concurrent_double_acquisition() {
    let db = Db::open_in_memory().unwrap();
    db.upsert_session("sess-1", "/repo/a", "idle", true)
        .unwrap();

    assert!(
        db.try_acquire_dream_lease("sess-1", "worker-a", 300)
            .unwrap()
    );
    assert!(
        !db.try_acquire_dream_lease("sess-1", "worker-b", 300)
            .unwrap()
    );

    db.release_dream_lease("sess-1", "worker-a", true).unwrap();
    assert!(
        db.try_acquire_dream_lease("sess-1", "worker-b", 300)
            .unwrap()
    );
}
