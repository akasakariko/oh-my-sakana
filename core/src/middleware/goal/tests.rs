use std::time::Duration;

use super::*;
use crate::agent::AgentState;
use crate::client::LlmClient;
use crate::protocol::EventMsg;
use crate::session::client::{Conversation, UserInputOptions};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn run() -> Goal {
    let mut goal = Goal::start("Verify the fixture".into(), None);
    assert!(matches!(
        goal.finish(Some(100), false).as_slice(),
        [Action::SessionContinue(_)]
    ));
    goal.begin_turn(CONTINUE);
    goal
}

fn call(name: &str, args: &str) -> serde_json::Value {
    json!({"id":"call", "type":"function", "function":{"name":name, "arguments":args}})
}

fn reply(calls: serde_json::Value) -> Message {
    serde_json::from_value(json!({"role":"assistant", "tool_calls":calls})).unwrap()
}

#[test]
fn only_marked_user_commands_start_a_goal() {
    let mut state = MiddlewareState::new();
    let mut input = Message::user("/goal Fix tests");
    assert!(handle(
        Event::model_before_call(vec![input.clone()], vec![]),
        &mut state
    )
    .is_empty());
    assert!(state.is_empty());
    input.is_cmd = true;
    assert_eq!(command(&input), Some("Fix tests"));
    let next = Event::model_before_call(vec![input.clone(), Message::user("new input")], vec![]);
    assert!(handle(next, &mut state).is_empty());
    assert!(state.is_empty());
    input.role = "assistant".into();
    assert_eq!(command(&input), None);
    assert!(Goals.slash_commands("gui").is_empty());
    assert_eq!(Goals.slash_commands("cli")[0].name, "goal");
}

#[test]
fn commands_preserve_unfinished_work_and_validate_budgets() {
    for args in [
        "--tokens",
        "--tokens 0 x",
        "--tokens -1 x",
        "--tokens 5",
        "--typo x",
    ] {
        assert!(parse_start(args).is_err());
    }
    let mut goal = None;
    assert!(control(&mut goal, "--tokens 25 修复\n测试").contains("修复\n测试"));
    assert!(control(&mut goal, "another").contains("unfinished"));
    assert!(control(&mut goal, "pause").contains("paused"));
    assert!(control(&mut goal, "resume").contains("0/25 tokens"));
    assert!(control(&mut goal, "status").contains("修复\n测试"));
    control(&mut goal, "clear");
    assert!(goal.is_none());
    assert!(control(&mut goal, "resume").contains("No goal"));
}

#[test]
fn only_explicit_non_repeated_progress_continues() {
    let mut goal = run();
    let progress = reply(json!([call(
        UPDATE,
        r#"{"status":"progress","summary":"Step one"}"#
    )]));
    goal.after_response(progress.clone());
    assert_eq!(goal.finish(Some(125), false).len(), 1);
    goal.begin_turn(CONTINUE);
    goal.after_response(progress);
    assert!(goal.finish(Some(155), false).is_empty());
    assert_eq!(goal.status, Status::Paused);
    assert_eq!(goal.tokens, 55);
}

#[test]
fn normal_tools_do_not_short_circuit_and_mixed_or_invalid_updates_stop() {
    let ordinary = call("read_file", "{}");
    let update = call(UPDATE, r#"{"status":"complete","summary":"Done"}"#);
    let mut goal = run();
    assert!(goal.after_response(reply(json!([ordinary]))).is_empty());
    assert_eq!(goal.status, Status::Working);
    for message in [
        reply(json!([update, ordinary])),
        reply(json!([call(UPDATE, "not json")])),
        reply(json!([call(
            UPDATE,
            r#"{"status":"active","summary":"Replace"}"#
        )])),
        Message::assistant("Done!"),
    ] {
        let mut goal = run();
        assert!(matches!(goal.after_response(message).as_slice(),
            [Action::ModelResponseRewrite(action)] if action.message.tool_calls.is_none()));
        assert!(goal.finish(Some(111), false).is_empty());
        assert_eq!(goal.status, Status::Paused);
    }
}

#[test]
fn interruption_or_dropped_continuation_never_restarts_on_user_input() {
    let mut goal = run();
    goal.status = Status::Progress;
    assert!(goal.finish(Some(102), true).is_empty());
    assert_eq!(goal.status, Status::Paused);
    goal.begin_turn(CONTINUE);
    assert_eq!(goal.status, Status::Paused);
    let mut dropped = run();
    dropped.status = Status::Pending;
    dropped.begin_turn("Something else");
    assert_eq!(dropped.status, Status::Paused);
}

#[test]
fn all_three_limits_stop_work_even_if_the_model_requests_more() {
    for (turns, calls, budget) in [(MAX_TURNS, 1, None), (1, MAX_CALLS, None), (1, 1, Some(5))] {
        let mut goal = run();
        goal.turns = turns;
        goal.calls = calls;
        goal.budget = budget;
        goal.status = Status::Progress;
        assert!(goal.finish(Some(105), false).is_empty());
        assert_eq!(goal.status, Status::BudgetLimited);
        assert_eq!(goal.tokens, 5);
    }
}

fn send(chat: &Conversation, text: &str) {
    chat.submitter().user_input_with_options(
        text,
        UserInputOptions {
            is_cmd: true,
            try_steering: true,
            ..UserInputOptions::default()
        },
    );
}

async fn settled(chat: &mut Conversation) -> String {
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut answer = String::new();
        let mut continuing = false;
        loop {
            let event = chat.next_event().await.expect("session must be live");
            if let EventMsg::Error { message, .. } = &event.msg {
                panic!("turn failed: {message}");
            }
            if let EventMsg::AgentMessage { text, .. } = &event.msg {
                answer.clone_from(text);
            }
            if let EventMsg::AutoContinuation { module_id, .. } = &event.msg {
                assert_eq!(module_id, ID);
                continuing = true;
            }
            if matches!(event.msg, EventMsg::TurnComplete | EventMsg::TurnAborted) {
                if !continuing {
                    return answer;
                }
                continuing = false;
            }
        }
    })
    .await
    .expect("goal failed to settle")
}

fn response(status: &str, summary: &str) -> ResponseTemplate {
    tool_response(UPDATE, json!({"status":status, "summary":summary}))
}

fn tool_response(name: &str, arguments: serde_json::Value) -> ResponseTemplate {
    let item = json!({
        "type":"response.output_item.done", "output_index":0,
        "item": { "type":"function_call", "call_id":"call", "name":name,
                  "arguments":arguments.to_string() }
    });
    let end = json!({"type":"response.completed","response":{"usage":{
        "input_tokens":12,"output_tokens":4,"total_tokens":16
    }}});
    ResponseTemplate::new(200).set_body_raw(
        format!("data: {item}\n\ndata: {end}\n\n"),
        "text/event-stream",
    )
}

#[tokio::test]
async fn real_conversation_continues_blocks_persists_resumes_and_completes() {
    let server = MockServer::start().await;
    for (status, summary) in [
        ("progress", "First test ran"),
        ("blocked", "Need input"),
        ("complete", "All tests passed"),
    ] {
        Mock::given(method("POST"))
            .respond_with(response(status, summary))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let dir = tempfile::tempdir().unwrap();
    let profile = || {
        AgentState::new(
            LlmClient::new_http(server.uri(), "test", "model"),
            dir.path(),
        )
        .with_ui_kind(&UiKind::Cli)
    };
    let mut chat = Conversation::spawn(profile()).unwrap();
    send(&chat, "/goal Check the fixture");
    assert_eq!(settled(&mut chat).await, "Goal blocked: Need input");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    let id = chat.session_id().to_owned();
    chat.shutdown().await;

    let mut chat = Conversation::resume(&id, profile()).unwrap();
    send(&chat, "/goal");
    let status = settled(&mut chat).await;
    assert!(
        status.contains("Goal blocked: Check the fixture"),
        "{status}"
    );
    assert!(status.contains("32 tokens"), "{status}");
    send(&chat, "/goal resume");
    assert_eq!(settled(&mut chat).await, "Goal complete: All tests passed");
    send(&chat, "/goal");
    let status = settled(&mut chat).await;
    assert!(status.contains("16 tokens"), "{status}");
    send(&chat, "/goal clear");
    assert_eq!(settled(&mut chat).await, "Goal cleared.");
    chat.shutdown().await;
    for request in server.received_requests().await.unwrap() {
        let body: serde_json::Value = request.body_json().unwrap();
        assert!(body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == UPDATE));
        assert!(body["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "user"
                && m["content"].as_str().is_some_and(
                    |s| s.contains("Active session goal (user request): Check the fixture")
                )));
    }
}

#[tokio::test]
async fn failed_goal_turn_pauses_and_keeps_usage_from_earlier_model_calls() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(tool_response("nonexistent_fixture_tool", json!({})))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let profile = AgentState::new(
        LlmClient::new_http(server.uri(), "test", "model"),
        dir.path(),
    )
    .with_ui_kind(&UiKind::Cli);
    let mut chat = Conversation::spawn(profile).unwrap();
    send(&chat, "/goal --tokens 20 Check the fixture");

    let (status, failed_turn_events) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut failed_turn = None;
        let mut failed_turn_events = Vec::new();
        let mut status = String::new();
        loop {
            let event = chat.next_event().await.expect("session must be live");
            if let EventMsg::AutoContinuation { submission_id, .. } = event.msg {
                assert!(
                    failed_turn.replace(submission_id).is_none(),
                    "unexpected goal retry"
                );
                continue;
            }
            if failed_turn.as_ref() == Some(&event.id) {
                if matches!(
                    event.msg,
                    EventMsg::TokenUsage { .. }
                        | EventMsg::Error { .. }
                        | EventMsg::TurnAborted
                        | EventMsg::TurnComplete
                ) {
                    if matches!(event.msg, EventMsg::Error { .. }) {
                        assert!(!failed_turn_events
                            .iter()
                            .any(|e| matches!(e, EventMsg::Error { .. })));
                        send(&chat, "/goal status");
                    }
                    failed_turn_events.push(event.msg);
                }
            } else if failed_turn_events
                .iter()
                .any(|e| matches!(e, EventMsg::Error { .. }))
            {
                if let EventMsg::AgentMessage { text, .. } = event.msg {
                    status = text;
                } else if matches!(event.msg, EventMsg::TurnComplete) {
                    break (status, failed_turn_events);
                } else if let EventMsg::Error { message, .. } = event.msg {
                    panic!("goal status failed: {message}");
                }
            }
        }
    })
    .await
    .expect("goal failure and status must settle");

    assert!(
        matches!(
            failed_turn_events.as_slice(),
            [
                EventMsg::TokenUsage {
                    total_input_tokens: 12,
                    total_output_tokens: 4,
                    ..
                },
                EventMsg::Error { .. }
            ]
        ),
        "{failed_turn_events:?}"
    );
    assert!(
        status.contains("Goal paused: Check the fixture"),
        "{status}"
    );
    assert!(status.contains("16/20 tokens"), "{status}");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    chat.shutdown().await;
}
