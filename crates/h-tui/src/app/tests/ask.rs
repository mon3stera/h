//! Questions from the agent taking over the prompt box.

use h_core::interaction::{AskAnswer, AskOption, AskQuestion};
use tokio::sync::oneshot;

use super::*;

fn ask(options: &[(&str, Option<&str>)]) -> (Request, oneshot::Receiver<AskAnswer>) {
    let (reply, answer) = oneshot::channel();

    (
        Request::Ask {
            question: AskQuestion {
                question: "which way?".to_owned(),
                options: options
                    .iter()
                    .map(|(label, description)| AskOption {
                        label: (*label).to_owned(),
                        description: description.map(str::to_owned),
                    })
                    .collect(),
            },
            reply,
        },
        answer,
    )
}

#[test]
fn a_question_takes_the_place_of_the_prompt_box() {
    let (mut app, mut terminal) = app_with_size(40, 12);
    let (request, _answer) = ask(&[("left", Some("go left")), ("right", None)]);

    app.begin_ask(request);
    let rows = drawn(&mut app, &mut terminal);

    assert!(
        rows.iter().any(|row| row.contains("which way?")),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("❯ left  go left")),
        "{rows:?}"
    );
    assert!(rows.iter().any(|row| row.contains("right")), "{rows:?}");
    assert!(
        rows.iter().any(|row| row.contains("something else")),
        "an answer the agent did not offer is always available: {rows:?}"
    );
}

#[tokio::test]
async fn choosing_an_option_answers_the_agent() {
    let (mut app, _) = app_with_size(40, 12);
    let (committer, _rx) = mpsc::channel(1);
    let (request, answer) = ask(&[("left", None), ("right", None)]);

    app.begin_ask(request);
    app.handle_key(press(KeyCode::Down, KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &committer)
        .await;

    assert_eq!(
        answer.await.unwrap(),
        AskAnswer::Option {
            index: 1,
            label: "right".to_owned(),
        }
    );
    assert!(!app.is_asking(), "the question is settled");
}

#[tokio::test]
async fn a_written_answer_reaches_the_agent() {
    let (mut app, _) = app_with_size(40, 12);
    let (committer, _rx) = mpsc::channel(1);
    let (request, answer) = ask(&[("left", None)]);

    app.begin_ask(request);
    // Up from the first row wraps onto the free-text row.
    app.handle_key(press(KeyCode::Up, KeyModifiers::NONE), &committer)
        .await;
    for character in "neither".chars() {
        app.handle_key(
            press(KeyCode::Char(character), KeyModifiers::NONE),
            &committer,
        )
        .await;
    }
    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &committer)
        .await;

    assert_eq!(
        answer.await.unwrap(),
        AskAnswer::FreeText("neither".to_owned())
    );
}

#[tokio::test]
async fn escape_cancels_the_turn_and_drops_the_pending_question() {
    let (mut app, _) = app_with_size(40, 12);
    let (committer, mut received) = mpsc::channel(1);
    let (request, answer) = ask(&[("left", None)]);

    app.begin_ask(request);
    app.handle_key(press(KeyCode::Esc, KeyModifiers::NONE), &committer)
        .await;

    assert!(
        app.is_asking(),
        "the reply stays alive until cancellation lands"
    );
    assert!(matches!(received.recv().await, Some(AgentCommand::Cancel)));

    app.handle_agent_event(AgentViewEvent::TurnFinished {
        completed: false,
        error: None,
    });

    assert!(!app.is_asking());
    assert!(
        answer.await.is_err(),
        "cancelling also drops the tool's pending reply channel"
    );
}

#[tokio::test]
async fn typing_while_asked_does_not_reach_the_prompt_box() {
    let (mut app, _) = app_with_size(40, 12);
    let (committer, _rx) = mpsc::channel(1);
    let (request, _answer) = ask(&[("left", None)]);

    app.begin_ask(request);
    for character in "hello".chars() {
        app.handle_key(
            press(KeyCode::Char(character), KeyModifiers::NONE),
            &committer,
        )
        .await;
    }

    assert!(app.is_asking(), "the question is still waiting");
    assert_eq!(
        app.input.text(),
        "",
        "keystrokes meant for the question must not land in the prompt box"
    );
}

/// The loop pulls the next request only while `!is_asking()`. This pins that
/// predicate; the `select!` arm that reads it is not itself under test.
#[tokio::test]
async fn a_second_question_waits_until_the_first_is_settled() {
    let (mut app, _) = app_with_size(40, 12);
    let (committer, _rx) = mpsc::channel(1);
    let (first, answer) = ask(&[("a", None)]);

    app.begin_ask(first);
    assert!(app.is_asking(), "the next request stays queued");

    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &committer)
        .await;

    assert!(answer.await.is_ok());
    assert!(!app.is_asking(), "now the loop may take the next one");
}

#[tokio::test]
async fn ctrl_c_outranks_a_pending_question() {
    let (mut app, _) = app_with_size(40, 12);
    let (committer, _rx) = mpsc::channel(1);
    let (request, _answer) = ask(&[("left", None)]);

    app.begin_ask(request);

    assert_eq!(
        app.handle_key(press(KeyCode::Char('c'), KeyModifiers::CONTROL), &committer)
            .await,
        Flow::Quit
    );
}
