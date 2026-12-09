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
async fn memory_presenters_show_search_hits_and_saved_content_only_in_verbose_details() {
    use h_core::tool::{DisplayBlock, ToolCall, ToolCallOutcome, ToolCallStatus, ToolRegistry};
    use serde_json::json;

    use crate::tools::{CtxMemoryPresenter, CtxMemoryTool, CtxSearchPresenter, CtxSearchTool};

    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db.clone(), MemoryConfig::default()).unwrap();
    let mut registry = ToolRegistry::new();
    registry.register_with_presenter(
        CtxMemoryTool::new(recall.clone(), "/repo/demo"),
        CtxMemoryPresenter,
    );
    registry.register_with_presenter(CtxSearchTool::new(recall, "/repo/demo"), CtxSearchPresenter);

    let mut id = None;
    for (method, category, summary, body) in [
        (
            "write",
            "ARCHITECTURE",
            " Original   summary ",
            "Original body",
        ),
        (
            "update",
            "CONSTRAINTS",
            " Updated   summary ",
            "Updated body\nSecond line",
        ),
    ] {
        let mut args = json!({
            "method": method,
            "category": category,
            "summary": summary,
            "content": format!("\n {body} \n"),
        });
        if let Some(id) = id {
            args["id"] = json!(id);
        }
        let call = ToolCall::new(method, "ctx_memory", args);
        let result = registry.call(&call).await;
        let ToolCallOutcome::Success(output) = result.outcome() else {
            panic!("expected a successful memory {method}");
        };
        let saved_id = output["id"].as_i64().unwrap();
        let stored = db.get_memory(saved_id).unwrap().unwrap();
        assert_eq!(stored.content, body);
        assert!(output.get("content").is_none());
        let header = format!("#{saved_id} [{category}] {}", stored.summary);
        let presentation = registry.present_completed(&call, &result);
        assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
        assert!(presentation.blocks.is_empty());
        assert!(matches!(
            &presentation.detail_blocks[..],
            [DisplayBlock::Summary(summary), DisplayBlock::TextOutput { content, truncated_lines: 0 }]
                if summary == &header && content == body
        ));
        id = Some(saved_id);
    }

    db.insert_memory(
        &NewMemory {
            category: MemoryCategory::Preferences,
            scope_path: "/repo/demo".to_owned(),
            summary: "Another memory".to_owned(),
            content: "A body not shown in search details".to_owned(),
            importance: 5.0,
        },
        None,
    )
    .unwrap();

    let call = ToolCall::new("search", "ctx_search", json!({}));
    let result = registry.call(&call).await;
    let ToolCallOutcome::Success(output) = result.outcome() else {
        panic!("expected a successful search");
    };
    let presentation = registry.present_completed(&call, &result);
    assert!(presentation.blocks.is_empty());
    let hits = output["results"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(presentation.detail_blocks.len(), hits.len());
    for (block, hit) in presentation.detail_blocks.iter().zip(hits) {
        let expected = format!(
            "#{} [{}] {}",
            hit["id"].as_i64().unwrap(),
            hit["category"].as_str().unwrap(),
            hit["summary"].as_str().unwrap(),
        );
        assert!(matches!(block, DisplayBlock::Summary(summary) if summary == &expected));
    }

    let call = ToolCall::new("empty", "ctx_search", json!({ "id": -1 }));
    let result = registry.call(&call).await;
    let presentation = registry.present_completed(&call, &result);
    assert!(presentation.blocks.is_empty());
    assert!(matches!(
        &presentation.detail_blocks[..],
        [DisplayBlock::Summary(summary)] if summary == "No memories found"
    ));
}

#[test]
fn failed_memory_update_does_not_show_unwritten_content() {
    use h_core::tool::{DisplayBlock, Presenter, ToolCall, ToolCallResult, ToolCallStatus};
    use serde_json::json;

    use crate::tools::CtxMemoryPresenter;

    let call = ToolCall::new(
        "update",
        "ctx_memory",
        json!({ "method": "update", "id": -1, "content": "Unwritten body" }),
    );
    let result = ToolCallResult::failure(call.id().clone(), "memory #-1 does not exist");
    let presentation = CtxMemoryPresenter.completed(&call, &result);
    assert!(matches!(presentation.status, ToolCallStatus::Failed { .. }));
    assert!(presentation.detail_blocks.is_empty());
    assert!(matches!(
        &presentation.blocks[..],
        [DisplayBlock::Summary(summary)] if summary == "Failed to save memory"
    ));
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
            images: Vec::new(),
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

    // Reduce §4§ and §2-3§: active context stays completely unchanged
    // (preserving KV prompt cache and tool_use/tool_result pairing), while
    // Organizer's `snapshot_raw_range` replaces §2-4§ with a compact tombstone.
    let gen_before = runtime.generation();
    let reduce = CtxReduceTool::new(Arc::clone(&runtime));
    let res = reduce
        .call(CtxReduceArgs {
            paragraphs: ParagraphSpec::Single(4),
        })
        .await
        .unwrap();
    assert_eq!(res.value().reduced, vec![4]);
    assert_eq!(runtime.generation(), gen_before);

    reduce
        .call(CtxReduceArgs {
            paragraphs: ParagraphSpec::Text("2-3".to_owned()),
        })
        .await
        .unwrap();

    // Live projected context is untouched.
    let after_reduce = runtime.project("sess-p", &canonical, None);
    assert_eq!(after_reduce.len(), 6);
    assert!(matches!(
        &after_reduce[3],
        Message::ToolCall { call_id, .. } if call_id == "c1"
    ));
    assert!(matches!(
        &after_reduce[4],
        Message::ToolCallResult { output, .. } if output.starts_with("[call §3§ / result §4§]\nfn main()")
    ));

    // Organizer input slice directly omits reduced paragraphs §2-4§.
    let snapshot = runtime
        .snapshot_raw_range("sess-p", &canonical, None)
        .expect("raw snapshot");
    assert_eq!(snapshot.messages.len(), 2); // §1§ and §5§ only
    assert!(matches!(
        &snapshot.messages[0],
        (1, Message::User(u)) if u.text() == "first question"
    ));
    assert!(matches!(
        &snapshot.messages[1],
        (5, Message::Assistant(t)) if t == "done reading"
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
    // preserves existing §1..§5, keeps §2-4§ omitted from Organizer snapshots,
    // and assigns §6§ to the next message.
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
    let resumed_snap = resumed
        .snapshot_raw_range("sess-p", &extended, None)
        .expect("resumed snapshot");
    let seqs: Vec<i64> = resumed_snap.messages.iter().map(|(s, _)| *s).collect();
    assert_eq!(seqs, vec![1, 5, 6]);
}

#[tokio::test]
async fn ctx_search_supports_category_only_and_browse_all() {
    use h_core::tool::TypedTool;

    use crate::tools::memory::{CtxSearchArgs, CtxSearchTool};

    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db.clone(), MemoryConfig::default()).unwrap();

    let arch = recall
        .write_memory(NewMemory {
            category: MemoryCategory::Architecture,
            scope_path: "/repo/a".to_owned(),
            summary: "SQLite WAL layout".to_owned(),
            content: "Uses ~/.h/h.db in WAL mode.".to_owned(),
            importance: 8.0,
        })
        .await
        .unwrap();
    let pref = recall
        .write_memory(NewMemory {
            category: MemoryCategory::Preferences,
            scope_path: "/repo/a".to_owned(),
            summary: "Concise Chinese replies".to_owned(),
            content: "Keep responses concise.".to_owned(),
            importance: 6.0,
        })
        .await
        .unwrap();
    db.archive_memories(&[pref.id]).unwrap();

    let search = CtxSearchTool::new(recall, "/repo/a");

    // Category-only query works without keywords/id.
    let by_cat = search
        .call(CtxSearchArgs {
            keywords: None,
            id: None,
            category: Some(MemoryCategory::Architecture),
            limit: None,
        })
        .await
        .unwrap();
    assert_eq!(by_cat.value().results.len(), 1);
    assert_eq!(by_cat.value().results[0].id, arch.id);

    // Empty filters list all in-scope + global PREFERENCES (including archived, restoring them).
    let all = search
        .call(CtxSearchArgs {
            keywords: Some("   ".to_owned()),
            id: None,
            category: None,
            limit: None,
        })
        .await
        .unwrap();
    assert_eq!(all.value().results.len(), 2);
    assert!(!db.get_memory(pref.id).unwrap().unwrap().archived);
}

const SAMPLE_ORGANIZER_XML: &str = r#"<output>
  <compartments>
    <compartment title="SQLite context refactor" episode_type="refactor">
      <objective>Move memory and context management to SQLite</objective>
      <continuity>(new work unit)</continuity>
      <work_completed>
        <item>Added paragraphs and compartments tables</item>
      </work_completed>
      <decisions>
        <decision>Use WAL mode with FTS5</decision>
      </decisions>
      <current_state>
        <item>M4 compactor active</item>
      </current_state>
      <verification>
        <check status="passed">cargo test -p h-magic-context</check>
      </verification>
      <open_items>
        <none/>
      </open_items>
      <user_constraints>
        <constraint>Implement as a chorda plugin</constraint>
      </user_constraints>
      <anchors>
        <file>crates/h-magic-context/src/organizer.rs</file>
      </anchors>
    </compartment>
  </compartments>
  <facts>
    <fact importance="9">h-magic-context uses ~/.h/h.db in WAL mode</fact>
  </facts>
  <memory_maintenance>
    <stale id="1">Old Markdown topics path was replaced by SQLite</stale>
  </memory_maintenance>
</output>"#;

struct ScriptedLlm {
    responses: parking_lot::Mutex<std::collections::VecDeque<String>>,
    seen_inputs: parking_lot::Mutex<Vec<Vec<h_core::context::Message>>>,
}

#[async_trait::async_trait]
impl h_core::model::LlmRuntime for ScriptedLlm {
    async fn complete(
        &self,
        _model: Option<&str>,
        input: &[h_core::context::Message],
    ) -> anyhow::Result<Option<h_core::model::Completion>> {
        self.seen_inputs.lock().push(input.to_vec());
        let text = self
            .responses
            .lock()
            .pop_front()
            .unwrap_or_else(|| SAMPLE_ORGANIZER_XML.to_owned());
        Ok(Some(h_core::model::Completion {
            text,
            total_tokens: Some(321),
        }))
    }

    async fn run_subagent(
        &self,
        _model_override: Option<&str>,
        _system_prompt: String,
        _tools: h_core::tool::ToolSink,
        _prompt: String,
        _max_requests: usize,
    ) -> anyhow::Result<String> {
        Ok("done".to_owned())
    }
}

#[test]
fn organizer_xml_parser_validates_contract_and_extracts_all_sections() {
    use crate::organizer::parse_organizer_output;

    let parsed = parse_organizer_output(SAMPLE_ORGANIZER_XML).unwrap();
    assert_eq!(parsed.title, "SQLite context refactor");
    assert_eq!(parsed.episode_type, "refactor");
    assert!(parsed.compartment_tokens > 0);
    assert_eq!(parsed.facts.len(), 1);
    assert_eq!(parsed.facts[0].1, 9.0);
    assert_eq!(parsed.stale_signals.len(), 1);
    assert_eq!(parsed.stale_signals[0].0, 1);

    // Rejects invalid episode_type.
    let bad_episode = SAMPLE_ORGANIZER_XML.replace("refactor", "random_type");
    assert!(parse_organizer_output(&bad_episode).is_err());

    // Rejects missing section.
    let missing_anchors = SAMPLE_ORGANIZER_XML.replace(
        "<anchors>\n        <file>crates/h-magic-context/src/organizer.rs</file>\n      </anchors>",
        "",
    );
    assert!(parse_organizer_output(&missing_anchors).is_err());
}

#[tokio::test]
async fn async_compactor_triggers_at_65_swaps_at_80_excludes_reduced_and_archives_overflow() {
    use std::collections::VecDeque;

    use chorda::Kernel;
    use h_core::{
        context::Message,
        model::LlmService,
        pipeline::{CompactInput, CompactOutcome, CompactTrigger, ContextProjector},
    };

    use crate::{
        compactor::AsyncCompactor,
        config::{ContextBudgetConfig, MagicContextConfig},
        session_state::SessionRuntime,
    };

    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db.clone(), MemoryConfig::default()).unwrap();

    // Seed one active memory so `<project_memory>` appears in organizer input.
    let old_mem = recall
        .write_memory(NewMemory {
            category: MemoryCategory::Architecture,
            scope_path: "/repo/a".to_owned(),
            summary: "SQLite storage architecture".to_owned(),
            content: "Details".to_owned(),
            importance: 8.0,
        })
        .await
        .unwrap();

    // Set a tight compartment budget so a 2nd compartment triggers archiving the 1st.
    let cfg = MagicContextConfig {
        context: ContextBudgetConfig {
            compartment_budget_tokens: 180,
            ..ContextBudgetConfig::default()
        },
        ..MagicContextConfig::default()
    };

    let runtime =
        Arc::new(SessionRuntime::new(db.clone(), recall.clone(), cfg, "/repo/a").unwrap());

    // First response is malformed XML to verify the 1x automatic retry!
    let llm = Arc::new(ScriptedLlm {
        responses: parking_lot::Mutex::new(VecDeque::from([
            "<output><broken>".to_owned(),
            SAMPLE_ORGANIZER_XML.replace("id=\"1\"", &format!("id=\"{}\"", old_mem.id)),
            SAMPLE_ORGANIZER_XML.to_owned(),
        ])),
        seen_inputs: parking_lot::Mutex::new(Vec::new()),
    });

    let kernel = Kernel::new();
    let view_events = h_core::loop_plugin::ViewEvents::new();
    let mut view_rx = view_events.subscribe();
    kernel.root_ctx().provide(Arc::new(view_events)).await;
    let compactor = AsyncCompactor::new(
        Arc::clone(&runtime),
        LlmService(llm.clone()),
        kernel.root_ctx(),
    );

    let mut canonical = vec![
        Message::System("sys".to_owned()),
        Message::User("secret noisy log about SQLite".into()), // §1§ - will be reduced!
        Message::User("real architecture work on SQLite".into()), // §2§
        Message::Assistant("implemented tables".into()),       // §3§
    ];
    runtime.sync_canonical("sess-c", &canonical);
    runtime.reduce_paragraphs(&[1]).unwrap();

    // Below 65% (500 / 1000) -> Empty, organizer not called.
    let below = compactor
        .handle_compact(CompactInput {
            session_id: "sess-c".to_owned(),
            trigger: CompactTrigger::Auto,
            context_tokens: 500,
            context_window: 1000,
            canonical: canonical.clone(),
        })
        .await
        .unwrap();
    assert_eq!(below, CompactOutcome::Empty);

    // At 65% (660 / 1000) -> Scheduled asynchronously (non-blocking).
    let scheduled = compactor
        .handle_compact(CompactInput {
            session_id: "sess-c".to_owned(),
            trigger: CompactTrigger::Auto,
            context_tokens: 660,
            context_window: 1000,
            canonical: canonical.clone(),
        })
        .await
        .unwrap();
    assert_eq!(scheduled, CompactOutcome::Scheduled);

    // Append tail messages between 65% and 80% (§4§, §5§).
    canonical.push(Message::User("tail question after 65%".into()));
    canonical.push(Message::Assistant("tail reply".into()));

    // At 80% (810 / 1000) -> swaps in Compartment + keeps §4§-§5§ tail!
    let swapped = compactor
        .handle_compact(CompactInput {
            session_id: "sess-c".to_owned(),
            trigger: CompactTrigger::Auto,
            context_tokens: 810,
            context_window: 1000,
            canonical: canonical.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(
        swapped,
        CompactOutcome::Applied {
            notice: Some(ref message),
            ..
        } if message == "Compartment #1 applied (§1-3§): SQLite context refactor"
    ));

    let mut async_notices = Vec::new();
    while let Ok(event) = view_rx.try_recv() {
        if let h_core::event::AgentViewEvent::Notice(message) = event {
            async_notices.push(message);
        }
    }
    assert_eq!(
        async_notices,
        vec![
            "Generating compartment #1 (§1-3§)...".to_owned(),
            "Compartment #1 ready (§1-3§): SQLite context refactor".to_owned(),
        ]
    );

    // Verify organizer NEVER saw reduced §1§, and DID see §2§ + `<project_memory>`.
    {
        let seen = llm.seen_inputs.lock();
        let joined_first = seen[0]
            .iter()
            .map(|m| format!("{m:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined_first.contains("secret noisy log"));
        assert!(joined_first.contains("real architecture work on SQLite"));
        assert!(joined_first.contains("<project_memory>"));
    }

    // Verify facts & stale signals persisted into SQLite!
    let pending_facts = db.list_pending_facts("sess-c").unwrap();
    assert_eq!(pending_facts.len(), 1);
    assert!(pending_facts[0].fact.contains("WAL mode"));
    let pending_stale = db.list_pending_stale_signals("sess-c").unwrap();
    assert_eq!(pending_stale.len(), 1);
    assert_eq!(pending_stale[0].memory_id, old_mem.id);

    // Verify projected context now has `[sys][<project_memories>][c1][§4§][§5§]`.
    let projection = runtime.project_with_sources("sess-c", &canonical, None);
    assert_eq!(projection.memory, 1..2);
    assert_eq!(projection.compartments, 2..3);
    let projected = projection.messages;
    assert!(projected.iter().any(
        |m| matches!(m, Message::User(u) if u.text().contains("<compartment_checkpoint seq=\"1\""))
    ));
    assert!(
        projected
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.text() == "§4§ tail question after 65%"))
    );
    assert!(
        !projected
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.text().contains("real architecture work")))
    );

    // Trigger a 2nd compaction via manual `/compact`: total tokens exceed the
    // 180-token test budget, so compartment #1 is archived while #2 stays active!
    let second = compactor
        .handle_compact(CompactInput {
            session_id: "sess-c".to_owned(),
            trigger: CompactTrigger::Manual,
            context_tokens: 400,
            context_window: 1000,
            canonical: canonical.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(
        second,
        CompactOutcome::Applied {
            notice: Some(ref message),
            ..
        } if message == "Compartment #2 applied (§4-5§): SQLite context refactor"
    ));

    let mut sync_notices = Vec::new();
    while let Ok(event) = view_rx.try_recv() {
        if let h_core::event::AgentViewEvent::Notice(message) = event {
            sync_notices.push(message);
        }
    }
    assert_eq!(
        sync_notices,
        vec![
            "Generating compartment #2 (§4-5§)...".to_owned(),
            "Compartment #2 ready (§4-5§): SQLite context refactor".to_owned(),
        ]
    );

    let active_comps = db.load_compartments("sess-c", false).unwrap();
    let all_comps = db.load_compartments("sess-c", true).unwrap();
    assert_eq!(all_comps.len(), 2);
    assert_eq!(active_comps.len(), 1);
    assert_eq!(active_comps[0].seq, 2);
    assert!(all_comps[0].archived);

    let projection = runtime.project_with_sources("sess-c", &canonical, None);
    assert!(matches!(
        &projection.messages[projection.compartments],
        [Message::User(input)] if input.text().starts_with("<compartment_checkpoint seq=\"2\"")
    ));

    // A fork snapshots the projection without copying the parent's Dreamer
    // queue. The child can be loaded by a fresh projector on resume.
    runtime
        .fork_session("sess-c", "sess-fork", &canonical)
        .unwrap();
    assert!(!db.list_pending_facts("sess-c").unwrap().is_empty());
    assert!(!db.list_pending_stale_signals("sess-c").unwrap().is_empty());
    assert!(db.list_pending_facts("sess-fork").unwrap().is_empty());
    assert!(
        db.list_pending_stale_signals("sess-fork")
            .unwrap()
            .is_empty()
    );
    let inherited = db.load_compartments("sess-fork", true).unwrap();
    assert_eq!(inherited.len(), 2);
    for (copy, source) in inherited.iter().zip(all_comps) {
        assert_ne!(copy.id, source.id);
        assert_eq!(
            (copy.seq, copy.archived, &copy.xml),
            (source.seq, source.archived, &source.xml)
        );
    }

    let fork_runtime = SessionRuntime::new(
        db.clone(),
        recall.clone(),
        runtime.config().clone(),
        "/repo/a",
    )
    .unwrap();
    let fork_projection = fork_runtime.project("sess-fork", &canonical, None);
    assert_eq!(
        format!("{fork_projection:?}"),
        format!("{:?}", projection.messages)
    );
    assert!(fork_runtime.reduced_set().contains(&1));
    assert_eq!(fork_runtime.next_compartment_seq(), 3);
    canonical.push(Message::User("child question".into()));
    let child = fork_runtime.project("sess-fork", &canonical, None);
    assert!(
        matches!(child.last(), Some(Message::User(input)) if input.text() == "§6§ child question")
    );
    assert_eq!(db.load_paragraphs("sess-c").unwrap().len(), 5);

    kernel.dispose().await;
}

#[tokio::test]
async fn dreamer_verifies_promotes_facts_resolves_stale_and_enforces_readonly_project_tools() {
    use h_core::{
        model::{Completion, LlmRuntime, LlmService},
        tool::{ToolRegistry, ToolSink},
    };
    use serde_json::json;

    use crate::{config::DreamerConfig, db::NewCompartment, dreamer::DreamerRunner};

    struct DreamerExecutingLlm;

    #[async_trait::async_trait]
    impl LlmRuntime for DreamerExecutingLlm {
        async fn complete(
            &self,
            _model: Option<&str>,
            _input: &[h_core::context::Message],
        ) -> anyhow::Result<Option<Completion>> {
            Ok(None)
        }

        async fn run_subagent(
            &self,
            _model_override: Option<&str>,
            _system_prompt: String,
            tools: ToolSink,
            _prompt: String,
            _max_requests: usize,
        ) -> anyhow::Result<String> {
            let mut registry = ToolRegistry::new();
            let mut names = Vec::new();
            for contribution in tools.take() {
                names.push(contribution.tool.name().to_owned());
                registry.register_contribution(contribution);
            }

            // Dreamer must have read-only project tools + session/memory tools,
            // and NEVER destructive workspace tools.
            assert!(names.contains(&"read_file".to_owned()));
            assert!(names.contains(&"grep".to_owned()));
            assert!(names.contains(&"dream_list_pending".to_owned()));
            assert!(names.contains(&"ctx_memory".to_owned()));
            assert!(!names.contains(&"write_file".to_owned()));
            assert!(!names.contains(&"edit_file".to_owned()));
            assert!(!names.contains(&"bash".to_owned()));

            // 1. List pending items.
            let pending = registry
                .call(&h_core::tool::ToolCall::new(
                    "t1",
                    "dream_list_pending",
                    json!({}),
                ))
                .await;
            let pending_val: serde_json::Value =
                serde_json::from_str(&pending.into_provider_output()).unwrap();
            let fact_id = pending_val["facts"][0]["id"].as_i64().unwrap();
            let stale_id = pending_val["stale_signals"][0]["id"].as_i64().unwrap();
            let stale_mem_id = pending_val["stale_signals"][0]["memory_id"]
                .as_i64()
                .unwrap();

            // 2. Promote the verified fact via ctx_memory + dream_resolve_fact.
            let write_res = registry
                .call(&h_core::tool::ToolCall::new(
                    "t2",
                    "ctx_memory",
                    json!({
                        "method": "write",
                        "summary": "Verified WAL database path",
                        "content": "h-magic-context stores SQLite WAL state at ~/.h/h.db.",
                        "category": "ARCHITECTURE",
                        "importance": 8.5
                    }),
                ))
                .await;
            let write_val: serde_json::Value =
                serde_json::from_str(&write_res.into_provider_output()).unwrap();
            let new_mem_id = write_val["id"].as_i64().unwrap();

            registry
                .call(&h_core::tool::ToolCall::new(
                    "t3",
                    "dream_resolve_fact",
                    json!({
                        "fact_id": fact_id,
                        "decision": "promoted",
                        "promoted_memory_id": new_mem_id,
                        "note": "Verified against db.rs"
                    }),
                ))
                .await;

            // 3. Delete stale memory and resolve the signal.
            registry
                .call(&h_core::tool::ToolCall::new(
                    "t4",
                    "ctx_delete",
                    json!({ "id": stale_mem_id }),
                ))
                .await;
            registry
                .call(&h_core::tool::ToolCall::new(
                    "t5",
                    "dream_resolve_stale",
                    json!({
                        "signal_id": stale_id,
                        "decision": "resolved"
                    }),
                ))
                .await;

            Ok("Promoted 1 fact, resolved 1 stale memory.".to_owned())
        }
    }

    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db.clone(), MemoryConfig::default()).unwrap();

    let obsolete = recall
        .write_memory(NewMemory {
            category: MemoryCategory::Architecture,
            scope_path: "/repo/a".to_owned(),
            summary: "Uses Markdown topics directory".to_owned(),
            content: "Legacy Markdown memory".to_owned(),
            importance: 6.0,
        })
        .await
        .unwrap();

    db.upsert_session("sess-dream", "/repo/a", "idle", true)
        .unwrap();
    db.save_compartment_with_outputs(
        &NewCompartment {
            session_id: "sess-dream",
            scope_path: "/repo/a",
            seq: 1,
            title: "Migration",
            episode_type: "refactor",
            xml: "<compartment title=\"Migration\" episode_type=\"refactor\"/>",
            start_paragraph: 1,
            end_paragraph: 4,
            tokens: 100,
        },
        &[("h-magic-context uses ~/.h/h.db WAL".to_owned(), 8.5)],
        &[(obsolete.id, "Replaced by SQLite".to_owned())],
    )
    .unwrap();

    let kernel = chorda::Kernel::new();
    let view_events = h_core::loop_plugin::ViewEvents::new();
    let mut view_rx = view_events.subscribe();
    kernel.root_ctx().provide(Arc::new(view_events)).await;

    let runner = DreamerRunner::new(
        db.clone(),
        recall.clone(),
        LlmService(Arc::new(DreamerExecutingLlm)),
        DreamerConfig::default(),
    )
    .with_ctx(kernel.root_ctx());

    let reports = runner.sweep_idle_sessions(false).await.unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].skipped_reason.is_none());
    assert!(reports[0].summary.contains("Promoted 1 fact"));

    let mut dream_notices = Vec::new();
    while let Ok(event) = view_rx.try_recv() {
        if let h_core::event::AgentViewEvent::Notice(message) = event {
            dream_notices.push(message);
        }
    }
    assert_eq!(
        dream_notices,
        vec![
            "Dreaming started for session sess-dre (1 facts, 1 stale)...".to_owned(),
            "Dreaming finished for session sess-dre (1/1 facts, 1/1 stale resolved)".to_owned(),
        ]
    );
    kernel.dispose().await;

    // Pending queues are now empty, old memory deleted, new memory live!
    assert!(db.list_pending_facts("sess-dream").unwrap().is_empty());
    assert!(
        db.list_pending_stale_signals("sess-dream")
            .unwrap()
            .is_empty()
    );
    assert!(db.get_memory(obsolete.id).unwrap().is_none());

    let active = db.list_active_for_scope("/repo/a").unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].summary, "Verified WAL database path");
}

#[test]
fn snapshot_never_splits_parallel_tool_batch_and_projector_guards_orphaned_results() {
    use h_core::{context::Message, pipeline::ContextProjector};

    use crate::{config::MagicContextConfig, db::NewCompartment, session_state::SessionRuntime};

    let db = Db::open_in_memory().unwrap();
    let recall = RecallEngine::new(db.clone(), MemoryConfig::default()).unwrap();
    let runtime = SessionRuntime::new(
        db.clone(),
        recall.clone(),
        MagicContextConfig::default(),
        "/repo/a",
    )
    .unwrap();

    // §1§ user, §2-4§ parallel ToolCalls, §5-7§ parallel ToolCallResults, §8§ assistant
    let canonical = vec![
        Message::System("sys".to_owned()),
        Message::User("inspect three files".into()), // §1§
        Message::ToolCall {
            call_id: "c1".to_owned(),
            name: "grep".to_owned(),
            arguments: "{}".to_owned(),
        }, // §2§
        Message::ToolCall {
            call_id: "c2".to_owned(),
            name: "grep".to_owned(),
            arguments: "{}".to_owned(),
        }, // §3§
        Message::ToolCall {
            call_id: "c3".to_owned(),
            name: "grep".to_owned(),
            arguments: "{}".to_owned(),
        }, // §4§
        Message::ToolCallResult {
            call_id: "c1".to_owned(),
            output: "first result payload".to_owned(),
            summary: None,
            images: Vec::new(),
        }, // §5§
        Message::ToolCallResult {
            call_id: "c2".to_owned(),
            output: "second result payload".to_owned(),
            summary: None,
            images: Vec::new(),
        }, // §6§
        Message::ToolCallResult {
            call_id: "c3".to_owned(),
            output: "third result payload".to_owned(),
            summary: None,
            images: Vec::new(),
        }, // §7§
        Message::Assistant("summary of findings".into()), // §8§
    ];

    // Pick a small tail budget that would naively land right after §5§ (c1's result).
    let snap = runtime
        .snapshot_raw_range("sess-batch", &canonical, Some(25))
        .expect("snapshot");
    // Must step back before §2§ so §2-7§ stay together in the tail!
    assert_eq!(snap.start_seq, 1);
    assert_eq!(snap.end_seq, 1);

    // Defensive guard: even if an older compartment persisted end_paragraph=5
    // (splitting the batch), project() never emits an orphaned ToolCallResult.
    runtime
        .commit_compartment(
            &NewCompartment {
                session_id: "sess-batch",
                scope_path: "/repo/a",
                seq: 1,
                title: "Legacy split",
                episode_type: "feature",
                xml: "<compartment title=\"Legacy split\" episode_type=\"feature\"/>",
                start_paragraph: 1,
                end_paragraph: 5,
                tokens: 30,
            },
            &[],
            &[],
        )
        .unwrap();

    let projected = runtime.project("sess-batch", &canonical, None);
    assert!(
        !projected
            .iter()
            .any(|m| matches!(m, Message::ToolCallResult { .. })),
        "orphaned tool results must not be emitted as ToolCallResult"
    );
    assert!(projected.iter().any(|m| matches!(
        m,
        Message::User(u) if u.text().contains("[§6§ tool output (call compacted)]")
    )));
}

#[test]
fn dreamer_defaults_to_100_max_turns_and_enforces_strict_admission_rules() {
    use crate::{config::DreamerConfig, dreamer::DREAMER_SYSTEM_PROMPT};

    assert_eq!(DreamerConfig::default().max_turns, 100);
    assert!(DREAMER_SYSTEM_PROMPT.contains("High Re-discovery Cost"));
    assert!(DREAMER_SYSTEM_PROMPT.contains("One Memory, One Topic"));
    assert!(DREAMER_SYSTEM_PROMPT.contains("No Volatile Details"));
    assert!(DREAMER_SYSTEM_PROMPT.contains("ZERO PROMOTIONS IS NORMAL"));
}
