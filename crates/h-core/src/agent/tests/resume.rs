//! Tests for resuming archived sessions under the matching upstream identity.

use super::*;

fn identified(protocol: Protocol, base_url: &str) -> Identity {
    Identity {
        protocol,
        base_url: base_url.to_owned(),
    }
}

/// Archives a one-prompt session and resumes it under the same upstream.
/// The archived base_url keeps its trailing slash while the current one
/// drops it, exercising the tolerance.
#[tokio::test]
async fn resume_accepts_an_archive_from_the_same_upstream() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::Anthropic, "https://api.deepseek.com/anthropic/"),
    });
    agent.with_archive_dir(&archive.path);
    *agent.context.histories_mut() = vec![Message::User("hello".into())];
    agent.archive().await.unwrap();
    let id = agent.context.id();

    let mut resumed = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::Anthropic, "https://api.deepseek.com/anthropic"),
    });
    resumed.with_archive_dir(&archive.path);
    resumed.resume(&id).await.unwrap();

    assert_eq!(resumed.context.prompts(), ["hello"]);
}

/// The cache statistic rides along in the archive, so a resumed session
/// shows the running totals instead of starting from zero.
#[tokio::test]
async fn session_totals_survive_archive_and_resume() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::Anthropic, "https://api.deepseek.com/anthropic"),
    });
    agent.with_archive_dir(&archive.path);
    *agent.context.histories_mut() = vec![Message::User("hello".into())];
    agent.context.add_session_usage(Usage {
        input_tokens: 100_000,
        output_tokens: 2_000,
        cached_tokens: Some(87_000),
        cache_write_tokens: Some(1_200),
    });
    agent.archive().await.unwrap();
    let id = agent.context.id();

    let mut resumed = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::Anthropic, "https://api.deepseek.com/anthropic"),
    });
    resumed.with_archive_dir(&archive.path);
    resumed.resume(&id).await.unwrap();

    assert_eq!(
        resumed.context.session_totals(),
        SessionTotals {
            input_tokens: 100_000,
            output_tokens: 2_000,
            cached_tokens: 87_000,
            cache_write_tokens: 1_200,
        }
    );

    // The view replay carries the totals, so the cache statistic is
    // visible immediately instead of waiting for the next request.
    let mut events = resumed.subscribe_view();
    resumed.rebroadcast_all_view();
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            AgentViewEvent::SessionUsage {
                input_tokens: 100_000,
                cached_tokens: 87_000,
                ..
            }
        )),
        "the resumed session replays its archived totals"
    );
}

#[tokio::test]
async fn resume_rejects_an_archive_from_another_protocol() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::Anthropic, "https://api.deepseek.com/anthropic"),
    });
    agent.with_archive_dir(&archive.path);
    *agent.context.histories_mut() = vec![Message::User("hello".into())];
    agent.archive().await.unwrap();
    let id = agent.context.id();

    let mut resumed = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::OpenAI, "https://api.deepseek.com/v1"),
    });
    resumed.with_archive_dir(&archive.path);
    let error = resumed.resume(&id).await.err().unwrap().to_string();

    assert!(error.contains("refusing to resume"));
    assert!(error.contains("anthropic @ https://api.deepseek.com/anthropic"));
    assert!(error.contains("openai @ https://api.deepseek.com/v1"));
}

#[tokio::test]
async fn resume_rejects_an_archive_from_another_provider() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::Anthropic, "https://api.anthropic.com"),
    });
    agent.with_archive_dir(&archive.path);
    *agent.context.histories_mut() = vec![Message::User("hello".into())];
    agent.archive().await.unwrap();
    let id = agent.context.id();

    let mut resumed = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::Anthropic, "https://api.deepseek.com/anthropic"),
    });
    resumed.with_archive_dir(&archive.path);
    let error = resumed.resume(&id).await.err().unwrap().to_string();

    assert!(error.contains("refusing to resume"));
    assert!(error.contains("https://api.anthropic.com"));
    assert!(error.contains("https://api.deepseek.com/anthropic"));
}

/// A legacy archive carries no identity, so nothing can be matched; the
/// strict policy rejects it outright.
#[tokio::test]
async fn resume_rejects_an_archive_without_identity_tracking() {
    let archive = TempArchive::new();
    let mut context = Context::new();
    *context.histories_mut() = vec![Message::User("hello".into())];
    context.archive_in(&archive.path).await.unwrap();
    let id = context.id();

    let mut resumed = Agent::new(IdentifiedProvider {
        identity: identified(Protocol::Anthropic, "https://api.deepseek.com/anthropic"),
    });
    resumed.with_archive_dir(&archive.path);
    let error = resumed.resume(&id).await.err().unwrap().to_string();

    assert!(error.contains("predates upstream identity tracking"));
}

#[tokio::test]
async fn fork_saves_independent_parent_and_child_archives() {
    use crate::pipeline::{AgentSessionBound, AgentSessionClosed};

    let archive = TempArchive::new();
    let identity = identified(Protocol::OpenAI, "https://example.test/v1");
    let mut agent = Agent::new(IdentifiedProvider {
        identity: identity.clone(),
    });
    agent
        .with_archive_dir(&archive.path)
        .with_system_prompt("instructions");
    agent.append_prompt("parent question".into());
    agent
        .context
        .histories_mut()
        .push(Message::Assistant("parent answer".into()));
    agent.context.add_session_usage(Usage {
        input_tokens: 500,
        output_tokens: 100,
        cached_tokens: Some(400),
        cache_write_tokens: None,
    });
    let parent_id = agent.session_id();
    let kernel = chorda::Kernel::new();
    let ctx = kernel.root_ctx();
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::clone(&lifecycle);
    ctx.on::<AgentSessionClosed, _, _>(move |event| {
        let closed = Arc::clone(&closed);
        async move {
            closed.lock().unwrap().push(("closed", event.0.session_id));
        }
    });
    let bound = Arc::clone(&lifecycle);
    ctx.on::<AgentSessionBound, _, _>(move |event| {
        let bound = Arc::clone(&bound);
        async move {
            bound.lock().unwrap().push(("bound", event.0.session_id));
        }
    });
    agent.with_kernel_ctx(ctx);
    let mut events = agent.subscribe_view();

    agent.run_command(Command::Fork).await.unwrap();
    let fork_id = agent.session_id();
    assert_ne!(parent_id, fork_id);
    assert_eq!(agent.prompts(), ["parent question"]);
    assert_eq!(agent.context.session_totals(), SessionTotals::default());
    assert_eq!(
        *lifecycle.lock().unwrap(),
        [("closed", parent_id.clone()), ("bound", fork_id.clone())]
    );
    assert!(
        matches!(events.try_recv().unwrap(), AgentViewEvent::SessionForked {
        parent_id: ref parent, session_id: ref child,
    } if parent == &parent_id && child == &fork_id)
    );
    assert!(
        drain(&mut events)
            .iter()
            .any(|event| matches!(event, AgentViewEvent::CommandFinished(Command::Fork)))
    );

    let mut child = Agent::new(IdentifiedProvider {
        identity: identity.clone(),
    });
    child.with_archive_dir(&archive.path);
    child.resume(&fork_id).await.unwrap();
    assert_eq!(
        child.prompts(),
        ["parent question"],
        "the child is saved immediately"
    );
    assert_eq!(child.context.session_totals(), SessionTotals::default());

    agent.append_prompt("child question".into());
    agent.archive().await.unwrap();
    let metadata: Value = serde_json::from_slice(
        &std_fs::read(archive.path.join(format!("{fork_id}.meta"))).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["forked_from"], parent_id);
    child.resume(&fork_id).await.unwrap();
    assert_eq!(child.prompts(), ["parent question", "child question"]);
    child.resume(&parent_id).await.unwrap();
    assert_eq!(child.prompts(), ["parent question"]);
    assert_eq!(child.context.session_totals().input_tokens, 500);
    kernel.dispose().await;
}

#[tokio::test]
async fn fork_without_a_conversation_keeps_the_current_session() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(TestProvider);
    agent.with_archive_dir(&archive.path);
    let parent_id = agent.session_id();
    let mut events = agent.subscribe_view();
    assert!(agent.run_command(Command::Fork).await.is_err());
    assert_eq!(agent.session_id(), parent_id);
    assert_eq!(std_fs::read_dir(&archive.path).unwrap().count(), 0);
    assert!(
        matches!(events.try_recv().unwrap(), AgentViewEvent::Err(message) if message.contains("no conversation"))
    );
    assert!(matches!(
        events.try_recv().unwrap(),
        AgentViewEvent::CommandFinished(Command::Fork)
    ));
}
