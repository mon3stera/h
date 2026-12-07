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

#[tokio::test]
async fn ctx_memory_search_and_delete_tools_work_end_to_end() {
    use h_core::tool::TypedTool;

    use crate::tools::memory::{
        CtxDeleteArgs, CtxDeleteTool, CtxMemoryArgs, CtxMemoryTool, CtxSearchArgs, CtxSearchTool,
        MemoryWriteMethod,
    };

    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db.clone(), MemoryConfig::default()).unwrap();

    let mem_tool = CtxMemoryTool::new(recall.clone(), "/repo/demo");
    let search_tool = CtxSearchTool::new(recall.clone(), "/repo/demo");
    let del_tool = CtxDeleteTool::new(recall.clone());

    let created = mem_tool
        .call(CtxMemoryArgs {
            method: MemoryWriteMethod::Write,
            id: None,
            summary: "SQLite WAL mode enabled".to_owned(),
            content: "All sessions share ~/.h/h.db in WAL mode with busy_timeout=5000.".to_owned(),
            category: MemoryCategory::Architecture,
            importance: Some(8.0),
        })
        .await
        .unwrap();
    let created_id = created.value().id;
    assert_eq!(created.value().scope_path.as_deref(), Some("/repo/demo"));

    // Update by id.
    let updated = mem_tool
        .call(CtxMemoryArgs {
            method: MemoryWriteMethod::Update,
            id: Some(created_id),
            summary: "SQLite WAL + FTS5 enabled".to_owned(),
            content: "WAL mode with CJK+ASCII FTS5 shadow index.".to_owned(),
            category: MemoryCategory::Architecture,
            importance: None,
        })
        .await
        .unwrap();
    assert_eq!(updated.value().id, created_id);
    assert_eq!(updated.value().importance, 8.0);

    // Search by exact id returns full content.
    let by_id = search_tool
        .call(CtxSearchArgs {
            keywords: None,
            id: Some(created_id),
            category: None,
            limit: None,
        })
        .await
        .unwrap();
    assert_eq!(by_id.value().results.len(), 1);
    assert!(by_id.value().results[0].content.contains("FTS5 shadow"));

    // Search by keywords also finds it.
    let by_kw = search_tool
        .call(CtxSearchArgs {
            keywords: Some("FTS5 shadow".to_owned()),
            id: None,
            category: Some(MemoryCategory::Architecture),
            limit: Some(5),
        })
        .await
        .unwrap();
    assert_eq!(by_kw.value().results.len(), 1);
    assert_eq!(by_kw.value().results[0].id, created_id);

    // Delete removes it cleanly.
    let deleted = del_tool
        .call(CtxDeleteArgs { id: created_id })
        .await
        .unwrap();
    assert!(deleted.value().deleted);
    assert!(db.get_memory(created_id).unwrap().is_none());
}

#[tokio::test]
async fn plugin_registers_tools_and_injects_policy_and_project_memories() {
    use chorda::Kernel;
    use h_core::{plugin::PromptSink, tool::ToolSink};
    use tempfile::TempDir;

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("h.db");

    // Pre-seed one global preference so startup injection has content.
    let seed_db = Db::open(&db_path).unwrap();
    let seed_recall = RecallEngine::new(seed_db, MemoryConfig::default()).unwrap();
    seed_recall
        .write_memory(NewMemory {
            category: MemoryCategory::Preferences,
            scope_path: "/unused".to_owned(),
            summary: "Reply concisely in Chinese".to_owned(),
            content: "User prefers concise Chinese responses.".to_owned(),
            importance: 9.0,
        })
        .await
        .unwrap();

    let cfg = crate::config::MagicContextConfig {
        memory: MemoryConfig {
            db_path: db_path.to_string_lossy().into_owned(),
            ..MemoryConfig::default()
        },
        ..crate::config::MagicContextConfig::default()
    };

    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let tools = ToolSink::new();
    let prompts = PromptSink::new();

    root.provide(Arc::new(tools.clone())).await;
    root.provide(Arc::new(prompts.clone())).await;

    let fiber = root.register(crate::MagicContextPlugin::new(cfg));
    fiber.wait_ready().await.unwrap();

    let registered: Vec<String> = tools
        .take()
        .into_iter()
        .map(|c| c.tool.name().to_owned())
        .collect();
    assert!(registered.contains(&"ctx_memory".to_owned()));
    assert!(registered.contains(&"ctx_search".to_owned()));
    assert!(registered.contains(&"ctx_delete".to_owned()));
    assert!(registered.contains(&"ctx_reduce".to_owned()));
    assert!(registered.contains(&"ctx_expand".to_owned()));

    let composed = prompts.compose().join("\n");
    assert!(composed.contains("<memory_policy>"));
    assert!(composed.contains("<paragraph_control>"));
    assert!(composed.contains("ctx_search"));

    // `<project_memories>` is injected by the ContextProjector service right
    // after the static system prefix.
    let projector = fiber
        .ctx()
        .get::<h_core::pipeline::ContextProjectorService>()
        .expect("projector service published");
    let projected = projector.0.project(
        "sess-init",
        &[
            h_core::context::Message::System("harness".to_owned()),
            h_core::context::Message::User("hello".into()),
        ],
        None,
    );
    assert_eq!(projected.len(), 3);
    match &projected[1] {
        h_core::context::Message::System(xml) => {
            assert!(xml.contains("<project_memories>"));
            assert!(xml.contains("Reply concisely in Chinese"));
            assert!(!xml.contains("User prefers concise Chinese responses."));
        }
        other => panic!("expected <project_memories> system message, got {other:?}"),
    }
    match &projected[2] {
        h_core::context::Message::User(u) => assert_eq!(u.text(), "§1§ hello"),
        other => panic!("expected §1§ user message, got {other:?}"),
    }

    kernel.dispose().await;
}

#[tokio::test]
async fn paragraph_reduce_expand_tool_pairing_and_resume_continuity() {
    use h_core::{context::Message, pipeline::ContextProjector, tool::TypedTool};

    use crate::{
        config::MagicContextConfig,
        session_state::SessionRuntime,
        tools::paragraph::{
            CtxExpandArgs, CtxExpandTool, CtxReduceArgs, CtxReduceTool, ParagraphSpec,
            parse_paragraph_spec,
        },
    };

    // Range parser handles strings, §-decorated tokens, and mixed lists.
    assert_eq!(
        parse_paragraph_spec(&ParagraphSpec::Text("1, §2§, 4-6".to_owned())).unwrap(),
        vec![1, 2, 4, 5, 6]
    );

    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db.clone(), MemoryConfig::default()).unwrap();
    let runtime = Arc::new(
        SessionRuntime::new(
            db.clone(),
            recall.clone(),
            MagicContextConfig::default(),
            "/repo/a",
        )
        .unwrap(),
    );

    let canonical = vec![
        Message::System("sys".to_owned()),
        Message::User("first question".into()),     // §1§
        Message::Assistant("checking file".into()), // §2§
        Message::ToolCall {
            call_id: "c1".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"a.rs"}"#.to_owned(),
        }, // §3§
        Message::ToolCallResult {
            call_id: "c1".to_owned(),
            output: "fn main() {}".to_owned(),
            summary: None,
        }, // §4§
        Message::Assistant("done reading".into()),  // §5§
    ];

    let initial = runtime.project("sess-p", &canonical, None);
    // System + 5 canonical items.
    assert_eq!(initial.len(), 6);
    assert!(matches!(&initial[1], Message::User(u) if u.text() == "§1§ first question"));
    assert!(matches!(
        &initial[4],
        Message::ToolCallResult { output, .. } if output.starts_with("[call §3§ / result §4§]\nfn main()")
    ));

    // Reduce §4§ (only the tool result): ToolCall §3§ stays valid and §4§ becomes placeholder.
    let gen_before = runtime.generation();
    let reduce = CtxReduceTool::new(Arc::clone(&runtime));
    let res = reduce
        .call(CtxReduceArgs {
            paragraphs: ParagraphSpec::Single(4),
        })
        .await
        .unwrap();
    assert_eq!(res.value().reduced, vec![4]);
    assert!(runtime.generation() > gen_before);

    let after_result_reduce = runtime.project("sess-p", &canonical, None);
    assert!(matches!(
        &after_result_reduce[3],
        Message::ToolCall { call_id, .. } if call_id == "c1"
    ));
    assert!(matches!(
        &after_result_reduce[4],
        Message::ToolCallResult { output, .. } if output == "[§4§ reduced — use ctx_expand to restore]"
    ));

    // Reduce §2§ and §3§: §2§, §3§, and paired §4§ collapse together into one tombstone!
    reduce
        .call(CtxReduceArgs {
            paragraphs: ParagraphSpec::Text("2-3".to_owned()),
        })
        .await
        .unwrap();
    let after_pair_reduce = runtime.project("sess-p", &canonical, None);
    assert_eq!(after_pair_reduce.len(), 4); // sys, §1§, tombstone(§2-4§), §5§
    assert!(matches!(
        &after_pair_reduce[2],
        Message::User(u) if u.text() == "[§2-4§ reduced — use ctx_expand to restore]"
    ));
    assert!(matches!(
        &after_pair_reduce[3],
        Message::Assistant(t) if t == "§5§ done reading"
    ));

    // ctx_expand recovers the exact original text of §2-4§ from SQLite.
    let expand = CtxExpandTool::new(Arc::clone(&runtime));
    let expanded = expand
        .call(CtxExpandArgs {
            paragraphs: ParagraphSpec::Text("2-4".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(expanded.value().paragraphs.len(), 3);
    assert_eq!(expanded.value().paragraphs[0].content, "checking file");
    assert_eq!(expanded.value().paragraphs[2].content, "fn main() {}");
    assert!(expanded.value().paragraphs[2].was_reduced);

    // Simulating `--resume` with a fresh SessionRuntime on the same SQLite DB
    // preserves existing §1..§5, keeps §2-4§ reduced, and assigns §6§ to the next message.
    let resumed = Arc::new(
        SessionRuntime::new(db, recall, MagicContextConfig::default(), "/repo/a").unwrap(),
    );
    let mut extended = canonical.clone();
    extended.push(Message::User("follow-up after resume".into()));
    let resumed_proj = resumed.project("sess-p", &extended, None);
    assert!(matches!(
        resumed_proj.last(),
        Some(Message::User(u)) if u.text() == "§6§ follow-up after resume"
    ));
    assert!(resumed_proj
        .iter()
        .any(|m| matches!(m, Message::User(u) if u.text() == "[§2-4§ reduced — use ctx_expand to restore]")));
}
