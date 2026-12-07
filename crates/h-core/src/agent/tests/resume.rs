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
