//! Archive round-trips, legacy archive compatibility, and session listing.

use super::*;
use crate::{
    context::archive::{PersistHistories, archive_path_in, list_sessions_in, meta_path_in},
    input::UserInput,
};

#[test]
fn archive_path_stays_inside_the_archive_directory() {
    let path = archive_path_in(&archive_dir(), "0198e5c1-1234-7000-8000-000000000000");

    assert_eq!(path.parent(), Some(archive_dir().as_path()));
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("0198e5c1-1234-7000-8000-000000000000.archive")
    );
}

#[test]
fn metadata_sits_beside_its_histories() {
    let id = "0198e5c1-1234-7000-8000-000000000000";
    let dir = archive_dir();

    assert_eq!(
        meta_path_in(&dir, id).parent(),
        archive_path_in(&dir, id).parent()
    );
    assert_eq!(
        meta_path_in(&dir, id)
            .file_name()
            .and_then(|name| name.to_str()),
        Some("0198e5c1-1234-7000-8000-000000000000.meta")
    );
}

struct TempArchive {
    path: PathBuf,
}

impl TempArchive {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("h-archive-{}", Uuid::new_v4()));
        std_fs::create_dir_all(&path).unwrap();

        Self { path }
    }

    fn write_meta(&self, id: &str, last_modified: &str, title: &str) {
        let meta = json!({
            "id": id,
            "last_modified": last_modified,
            "title": title,
        });

        std_fs::write(meta_path_in(&self.path, id), meta.to_string()).unwrap();
    }
}

impl Drop for TempArchive {
    fn drop(&mut self) {
        let _ = std_fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
async fn archived_histories_survive_a_resume() {
    let archive = TempArchive::new();
    let mut context = context_with_prompt("session-1", "teach me borrow checking");
    context.set_token_count(Some(2_400));

    context.archive_in(&archive.path).await.unwrap();
    let resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();

    assert_eq!(resumed.id, "session-1");
    assert_eq!(resumed.token_count(), Some(2_400));
    assert!(
        matches!(
            resumed.histories.as_slice(),
            [Message::User(prompt)] if prompt.text() == "teach me borrow checking"
        ),
        "unexpected histories: {:?}",
        resumed.histories.len()
    );
}

#[tokio::test]
async fn rearchiving_replaces_the_session_without_leaving_temporary_files() {
    let archive = TempArchive::new();
    let mut context = context_with_prompt("session-1", "first prompt");

    context.archive_in(&archive.path).await.unwrap();
    context
        .histories_mut()
        .push(Message::Assistant("first answer".to_owned()));
    context.archive_in(&archive.path).await.unwrap();

    let resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();
    let entries = std_fs::read_dir(&archive.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();

    assert!(matches!(
        resumed.histories(),
        [Message::User(prompt), Message::Assistant(answer)]
            if prompt.text() == "first prompt" && answer == "first answer"
    ));
    assert!(
        entries
            .iter()
            .all(|name| !name.to_string_lossy().ends_with(".tmp"))
    );
}

#[test]
fn archives_without_a_token_count_remain_readable() {
    let persisted = serde_json::from_value::<PersistHistories>(json!({
        "id": "older-session",
        "histories": []
    }))
    .unwrap();

    assert_eq!(persisted.token_count, None);
    assert_eq!(persisted.session_totals, SessionTotals::default());
}

#[tokio::test]
async fn session_totals_survive_archive_and_resume() {
    let archive = TempArchive::new();
    let mut context = context_with_prompt("session-1", "teach me borrow checking");
    context.add_session_usage(Usage {
        input_tokens: 50,
        output_tokens: 4,
        cached_tokens: Some(40),
        cache_write_tokens: Some(30),
    });
    context.add_session_usage(Usage {
        input_tokens: 60,
        output_tokens: 5,
        cached_tokens: Some(50),
        cache_write_tokens: Some(10),
    });

    context.archive_in(&archive.path).await.unwrap();
    let resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();

    assert_eq!(
        resumed.session_totals(),
        SessionTotals {
            input_tokens: 110,
            output_tokens: 9,
            cached_tokens: 90,
            cache_write_tokens: 40,
        }
    );
}

#[test]
fn archives_with_legacy_text_prompts_remain_readable() {
    let persisted = serde_json::from_value::<PersistHistories>(json!({
        "id": "older-session",
        "histories": [{ "User": "old prompt" }]
    }))
    .unwrap();

    assert!(matches!(
        persisted.histories.as_slice(),
        [Message::User(input)] if input.text() == "old prompt" && !input.has_images()
    ));
}

#[tokio::test]
async fn image_prompts_survive_archive_and_resume() {
    let archive = TempArchive::new();
    let image = crate::input::Image::new("image/png", [1, 2, 3], 2, 2).unwrap();
    let mut context = Context::new();

    context.id = "session-1".to_owned();
    context
        .histories_mut()
        .push(Message::User(UserInput::from_text_and_images(
            "inspect".to_owned(),
            vec![image],
        )));
    context.archive_in(&archive.path).await.unwrap();

    let resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();

    assert!(matches!(
        resumed.histories(),
        [Message::User(input)]
            if input.text() == "inspect"
                && input.image_count() == 1
                && input.images().next().unwrap().byte_len() == 3
    ));
}

#[tokio::test]
async fn provider_compactions_survive_archive_and_resume() {
    let archive = TempArchive::new();
    let mut context = context_with_prompt("session-1", "inspect the project");
    context.apply_compaction(compaction("cmp-1"));

    context.archive_in(&archive.path).await.unwrap();
    let resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();

    assert!(matches!(
        resumed.provider_messages().as_slice(),
        [Message::Compaction(compaction)]
            if serde_json::from_slice::<Value>(compaction.state()).unwrap()[0]["id"] == "cmp-1"
    ));
}

#[tokio::test]
async fn frozen_outputs_and_the_completed_turn_counter_survive_resume() {
    let (archive, tools) = (TempArchive::new(), exploratory_tools());
    let mut context = Context::new();
    context.id = "session-1".to_owned();
    *context.histories_mut() = vec![
        tool_call("read-1", "read_file"),
        tool_result("read-1", read_summary("a.rs", 10)),
    ];

    context.complete_turn(NonZeroUsize::new(2).unwrap(), &tools);
    context.archive_in(&archive.path).await.unwrap();

    let mut resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();
    resumed.complete_turn(NonZeroUsize::new(2).unwrap(), &tools);

    assert_eq!(resumed.histories().len(), 2);
    assert!(matches!(
        resumed.provider_messages().as_slice(),
        [
            Message::ToolCall { call_id: call, .. },
            Message::ToolCallResult { call_id: result, output, .. },
        ] if call == "read-1"
            && result == call
            && output == &compacted_output("read_file", "Read 10 lines from \"a.rs\".")
    ));

    resumed.archive_in(&archive.path).await.unwrap();
    let resumed_again = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();

    assert!(matches!(
        resumed_again.provider_messages().as_slice(),
        [
            Message::ToolCall { call_id: call, .. },
            Message::ToolCallResult { call_id: result, output, .. },
        ] if call == "read-1"
            && result == call
            && output == &compacted_output("read_file", "Read 10 lines from \"a.rs\".")
    ));
}

#[tokio::test]
async fn reasoning_items_survive_archive_and_resume_byte_for_byte() {
    let archive = TempArchive::new();
    let reasoning =
        br#"{"type":"reasoning","id":"rs-1","summary":[],"encrypted_content":"opaque"}"#.to_vec();
    let mut context = context_with_prompt("session-1", "inspect the project");

    context
        .histories_mut()
        .push(Message::Reasoning(reasoning.clone()));
    context.archive_in(&archive.path).await.unwrap();

    let resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();

    assert!(matches!(
        resumed.histories(),
        [Message::User(_), Message::Reasoning(item)] if item == &reasoning
    ));
    assert!(matches!(
        resumed.provider_messages().as_slice(),
        [Message::User(_), Message::Reasoning(item)] if item == &reasoning
    ));
}

#[tokio::test]
async fn search_items_survive_archive_and_resume_with_provider_state() {
    let archive = TempArchive::new();
    let state = br#"{"type":"web_search_call","id":"ws-1","status":"completed"}"#.to_vec();
    let search = Search::new(
        "ws-1",
        SearchStatus::Succeeded,
        Some(SearchAction::Query {
            query: "Rust async runtimes".to_owned(),
            sources: vec![SearchSource::new("https://tokio.rs", None)],
        }),
        state.clone(),
    );
    let mut context = context_with_prompt("session-1", "search the web");

    context
        .histories_mut()
        .push(Message::Search(search.clone()));
    context.archive_in(&archive.path).await.unwrap();

    let resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();

    assert!(matches!(
        resumed.histories(),
        [Message::User(_), Message::Search(item)] if item == &search
    ));
    assert!(matches!(
        resumed.provider_messages().as_slice(),
        [Message::User(_), Message::Search(item)] if item.state() == state
    ));
}

#[tokio::test]
async fn archiving_creates_the_directory_it_writes_into() {
    let archive = TempArchive::new();
    let nested = archive.path.join("archive");
    let context = context_with_prompt("session-1", "teach me borrow checking");

    context.archive_in(&nested).await.unwrap();

    let sessions = list_sessions_in(&nested).await.unwrap();

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "session-1");
}

#[tokio::test]
async fn identity_survives_archive_and_resume() {
    let archive = TempArchive::new();
    let mut context = context_with_prompt("session-1", "teach me borrow checking");
    context.set_identity(Some(Identity {
        protocol: Protocol::Anthropic,
        base_url: "https://api.deepseek.com/anthropic".to_owned(),
    }));
    context.archive_in(&archive.path).await.unwrap();

    let resumed = Context::resume_in(&archive.path, "session-1")
        .await
        .unwrap();

    assert_eq!(
        resumed.identity(),
        Some(&Identity {
            protocol: Protocol::Anthropic,
            base_url: "https://api.deepseek.com/anthropic".to_owned(),
        })
    );

    // The index carries the same identity, so the picker can filter
    // without reading the archive.
    let sessions = list_sessions_in(&archive.path).await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].identity,
        Some(Identity {
            protocol: Protocol::Anthropic,
            base_url: "https://api.deepseek.com/anthropic".to_owned(),
        })
    );
}

/// The whole point of splitting the files: a listing must not read histories.
#[tokio::test]
async fn listing_reads_titles_without_the_histories_file() {
    let archive = TempArchive::new();
    let context = context_with_prompt("session-1", "teach me borrow checking");

    context.archive_in(&archive.path).await.unwrap();
    std_fs::remove_file(archive_path_in(&archive.path, "session-1")).unwrap();

    let sessions = list_sessions_in(&archive.path).await.unwrap();

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "session-1");
    assert_eq!(sessions[0].title, "teach me borrow checking");
}

#[tokio::test]
async fn listing_puts_the_most_recent_session_first() {
    let archive = TempArchive::new();

    archive.write_meta("older", "2026-07-20T10:00:00Z", "older session");
    archive.write_meta("newest", "2026-07-26T10:00:00Z", "newest session");
    archive.write_meta("middle", "2026-07-24T10:00:00Z", "middle session");

    let ids = list_sessions_in(&archive.path)
        .await
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect::<Vec<_>>();

    assert_eq!(ids, ["newest", "middle", "older"]);
}

#[tokio::test]
async fn listing_skips_a_corrupt_metadata_file() {
    let archive = TempArchive::new();

    archive.write_meta("intact", "2026-07-26T10:00:00Z", "intact session");
    std_fs::write(meta_path_in(&archive.path, "truncated"), "{\"id\":").unwrap();

    let sessions = list_sessions_in(&archive.path).await.unwrap();

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "intact");
}

#[tokio::test]
async fn listing_ignores_files_that_are_not_metadata() {
    let archive = TempArchive::new();

    archive.write_meta("intact", "2026-07-26T10:00:00Z", "intact session");
    std_fs::write(archive_path_in(&archive.path, "intact"), "{}").unwrap();
    std_fs::write(archive.path.join("notes.txt"), "scratch").unwrap();

    let sessions = list_sessions_in(&archive.path).await.unwrap();

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "intact");
}

#[tokio::test]
async fn listing_an_absent_archive_directory_is_empty() {
    let missing = std::env::temp_dir().join(format!("h-archive-{}", Uuid::new_v4()));

    assert!(list_sessions_in(&missing).await.unwrap().is_empty());
}
