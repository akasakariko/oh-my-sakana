//! Deterministic user cancellation on either side of the real HTTP future.
//! No sleeps, process signals, or production test hooks.
use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{projection, tests::turn, Attempt, AttemptState, Turn};
use crate::client::message::{Message, Reply};
use crate::client::{FinalizedResponseParts, LlmClient, LlmError, LlmStreamHandler};

#[derive(Clone, Copy)]
enum Issue {
    MissingDone,
    ConflictingText,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum When {
    TerminalCallback,
    AfterHttp,
    NoInterrupt,
}

struct Observer {
    attempt: Attempt,
    user_cancel: CancellationToken,
    when: When,
    settled: bool,
}

impl LlmStreamHandler for &mut Observer {
    fn guards_response_projection(&self) -> bool {
        true
    }

    fn retain_interrupted_action_item(
        &self,
        item: &Value,
        evidence: &FinalizedResponseParts,
    ) -> bool {
        projection::safe_cancelled_item(evidence.tool_scope(), item)
    }

    fn on_message_delta(&mut self, text: &str) -> anyhow::Result<()> {
        assert!(self.attempt.inspect(text));
        Ok(())
    }

    fn on_settled_output(
        &mut self,
        done: &BTreeMap<usize, Value>,
        envelope: Option<&Value>,
        streamed: &str,
        parts: &FinalizedResponseParts,
    ) -> Option<String> {
        assert!(
            !parts.invalid,
            "this disagreement is checked only by the session"
        );
        assert!(!self.settled);
        self.settled = true;
        let fallback = self.attempt.observe_output(done, envelope, streamed, parts);
        if self.when == When::TerminalCallback {
            self.user_cancel.cancel();
        }
        fallback
    }
}

fn frames(issue: Issue) -> String {
    let completed = json!({"type":"function_call","call_id":"genuine","name":"read_file",
                           "arguments":r#"{"path":"fixture.txt"}"#});
    let mut events = vec![
        json!({"type":"response.output_text.delta","output_index":0,"delta":"Delivered."}),
        json!({"type":"response.output_item.done","output_index":1,"item":completed}),
    ];
    match issue {
        Issue::MissingDone => {
            events.push(json!({"type":"response.output_item.added","output_index":2,"item":
                              {"type":"function_call","call_id":"not-finished","name":"read_file"}}));
            events.push(json!({"type":"response.function_call_arguments.delta",
                               "output_index":2,"delta":r#"{"path":"pending.txt"}"#}));
        }
        Issue::ConflictingText => events.push(
            json!({"type":"response.output_item.done","output_index":0,"item":
            {"type":"message","role":"assistant","content":"Different final item."}}),
        ),
    }
    events.push(json!({"type":"response.completed","response":{"status":"completed"}}));
    let mut sse = String::new();
    for event in events {
        writeln!(sse, "data: {event}\n").unwrap();
    }
    sse
}

fn check_interrupted(reply: &Reply) {
    let message = reply.message();
    assert_eq!(message.content.as_deref(), Some("Delivered."));
    let calls = message.tool_calls.as_deref().unwrap();
    assert_eq!(
        calls.len(),
        1,
        "unfinished arguments are not an action receipt"
    );
    assert_eq!(calls[0].id, "genuine");
    let replay = message.to_response_items();
    assert_eq!(replay.len(), 2);
    assert_eq!(
        replay[0],
        json!({"role":"assistant","content":"Delivered."})
    );
    assert_eq!(replay[1]["call_id"], "genuine");
    assert_eq!(replay[1]["arguments"], r#"{"path":"fixture.txt"}"#);
}

async fn response(issue: Issue, when: When) -> (Turn, Observer, Result<Reply, LlmError>) {
    request(frames(issue), when).await
}

async fn request(sse: String, when: When) -> (Turn, Observer, Result<Reply, LlmError>) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let turn = turn(&["unused literal"]);
    let cancel = CancellationToken::new();
    let stop = cancel.child_token();
    let mut observer = Observer {
        attempt: Attempt::new(&turn, stop.clone()),
        user_cancel: cancel.clone(),
        when,
        settled: false,
    };
    let client = LlmClient::new_http(server.uri(), "fixture", "test");
    let result = client
        .stream(&[Message::user("hello")], &[], &mut observer, &stop)
        .await;
    assert!(observer.settled);
    assert_eq!(cancel.is_cancelled(), when == When::TerminalCallback);
    assert!(
        result.is_ok(),
        "the actual HTTP terminal succeeded: {result:?}"
    );
    server.verify().await;
    (turn, observer, result)
}

#[tokio::test]
async fn actual_user_cancel_inside_successful_terminal_callback_keeps_only_verified_history() {
    for issue in [Issue::MissingDone, Issue::ConflictingText] {
        let (mut turn, mut observer, mut result) = response(issue, When::TerminalCallback).await;
        check_interrupted(result.as_ref().unwrap());
        assert_eq!(
            turn.finish_attempt(&mut observer.attempt, &mut result, &observer.user_cancel)
                .unwrap(),
            AttemptState::Interrupted
        );
        check_interrupted(result.as_ref().unwrap());
    }
}

#[tokio::test]
async fn actual_user_cancel_after_http_return_before_session_validation_keeps_only_verified_history(
) {
    for issue in [Issue::MissingDone, Issue::ConflictingText] {
        let (mut turn, mut observer, mut result) = response(issue, When::AfterHttp).await;
        let reply = result.as_ref().unwrap();
        // The normal result really is still unverified. The transient receipt
        // is not serialization authority or a second provider message.
        let serialized = serde_json::to_value(reply).unwrap();
        assert!(serialized.get("guarded_interruption").is_none());
        match issue {
            Issue::MissingDone => assert_eq!(reply.message().tool_calls.as_ref().unwrap().len(), 2),
            Issue::ConflictingText => assert_eq!(
                reply.message().response_items[0]["content"],
                "Different final item."
            ),
        }
        observer.user_cancel.cancel();
        assert_eq!(
            turn.finish_attempt(&mut observer.attempt, &mut result, &observer.user_cancel)
                .unwrap(),
            AttemptState::Interrupted
        );
        check_interrupted(result.as_ref().unwrap());
    }
}

#[tokio::test]
async fn uninterrupted_session_still_refuses_the_unverified_normal_result() {
    for issue in [Issue::MissingDone, Issue::ConflictingText] {
        let (mut turn, mut observer, mut result) = response(issue, When::NoInterrupt).await;
        let error = turn
            .finish_attempt(&mut observer.attempt, &mut result, &observer.user_cancel)
            .unwrap_err();
        assert!(error.to_string().contains("No local tool was run"));
    }
}

// Both the regular and the interrupted record use the same actual completed
// item. Field order and whitespace in a second valid JSON argument object
// are not an instruction to erase the first receipt.
fn argument_frames(equivalent: bool) -> String {
    let raw = json!({"type":"function_call","call_id":"selected","name":"read_file",
                    "arguments":r#"{"path":"fixture.txt","limit":3}"#});
    let sibling = json!({"type":"function_call","call_id":"sibling","name":"read_file",
                        "arguments":r#"{"path":"other.txt"}"#});
    let mut other = raw.clone();
    other["arguments"] = if equivalent {
        json!(r#"{ "limit": 3, "path": "fixture.txt" }"#)
    } else {
        json!(r#"{ "limit": 3, "path": "different.txt" }"#)
    };
    let mut frames = String::new();
    for (index, item) in [&raw, &sibling].into_iter().enumerate() {
        let event = json!({"type":"response.output_item.done","output_index":index,"item":item});
        writeln!(frames, "data: {event}\n").unwrap();
    }
    let terminal = json!({"type":"response.completed","response":{"output":[other,sibling]}});
    writeln!(frames, "data: {terminal}\n").unwrap();
    frames
}

async fn verify_cancelled_arguments(when: When) {
    for equivalent in [false, true] {
        let (mut turn, mut observer, mut result) = request(argument_frames(equivalent), when).await;
        assert_eq!(observer.attempt.complete_calls, Some(equivalent));
        if when == When::AfterHttp {
            assert_eq!(
                result
                    .as_ref()
                    .unwrap()
                    .message()
                    .tool_calls
                    .as_ref()
                    .unwrap()
                    .len(),
                2
            );
            observer.user_cancel.cancel();
        }
        assert_eq!(
            turn.finish_attempt(&mut observer.attempt, &mut result, &observer.user_cancel)
                .unwrap(),
            AttemptState::Interrupted
        );
        let reply = result.unwrap();
        let message = reply.message();
        let calls = message.tool_calls.as_ref().unwrap();
        let replay = message.to_response_items();
        let expected: &[&str] = if equivalent {
            &["selected", "sibling"]
        } else {
            &["sibling"]
        };
        assert_eq!(
            calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            replay
                .iter()
                .map(|i| i["call_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        if equivalent {
            assert_eq!(
                calls[0].function.arguments,
                r#"{"path":"fixture.txt","limit":3}"#
            );
            assert_eq!(replay[0]["arguments"], calls[0].function.arguments);
        }
    }
}

#[tokio::test]
async fn completed_call_arguments_racing_terminal_callback_keep_equivalent_but_not_changed() {
    verify_cancelled_arguments(When::TerminalCallback).await;
}

#[tokio::test]
async fn completed_call_arguments_with_cancel_after_http_keep_equivalent_but_not_changed() {
    verify_cancelled_arguments(When::AfterHttp).await;
}
