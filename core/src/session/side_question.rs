//! Side questions (`/btw`): read-only, tool-free queries answered from a
//! point-in-time snapshot of the session without touching main history,
//! transcript, live turn state, or main token accounting.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::client::message::Message;
use crate::client::protocol::Usage;
use crate::client::LlmStreamHandler;

use super::Session;

const SIDE_QUESTION_SYSTEM_PROMPT: &str = "\
The user is asking a brief side question (`/btw`) about the current conversation \
while the main task continues independently. Answer concisely using only the \
conversation and tool results already present in this snapshot. You have no tools \
and cannot inspect additional files or modify anything; if something is not in the \
snapshot, say so briefly.";

const PENDING_TOOL_OUTPUT_PLACEHOLDER: &str =
    "[Tool call is still running in the main turn; output not yet available.]";

/// Token usage reported for a side question, kept separate from [`super::TokenCounter`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SideQuestionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
}

impl SideQuestionUsage {
    pub(super) fn from_usage(usage: &Usage) -> Self {
        Self {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cached_input_tokens: usage.cached_prompt_tokens,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct SideUsageCounter {
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
    cached_input_tokens: AtomicU64,
}

impl SideUsageCounter {
    pub(super) fn from_snapshot(usage: SideQuestionUsage) -> Self {
        Self {
            input_tokens: AtomicU64::new(usage.input_tokens),
            output_tokens: AtomicU64::new(usage.output_tokens),
            cached_input_tokens: AtomicU64::new(usage.cached_input_tokens),
        }
    }

    pub(super) fn record(&self, usage: &Usage) {
        self.input_tokens
            .fetch_add(usage.prompt_tokens, Ordering::Relaxed);
        self.output_tokens
            .fetch_add(usage.completion_tokens, Ordering::Relaxed);
        self.cached_input_tokens
            .fetch_add(usage.cached_prompt_tokens, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> SideQuestionUsage {
        SideQuestionUsage {
            input_tokens: self.input_tokens.load(Ordering::Relaxed),
            output_tokens: self.output_tokens.load(Ordering::Relaxed),
            cached_input_tokens: self.cached_input_tokens.load(Ordering::Relaxed),
        }
    }
}

/// Incremental stream updates and terminal outcome for an in-flight `/btw` query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideQuestionEvent {
    Delta(String),
    Done {
        text: String,
        usage: Option<SideQuestionUsage>,
    },
    Cancelled,
    Error(String),
}

/// Frontend handle to an in-flight side question.
///
/// Dropping this handle cancels only the side request, leaving the main turn untouched.
pub struct SideQuestion {
    rx: mpsc::UnboundedReceiver<SideQuestionEvent>,
    cancel: CancellationToken,
}

impl SideQuestion {
    /// Await the next event, or `None` once the background task has exited.
    pub async fn next_event(&mut self) -> Option<SideQuestionEvent> {
        self.rx.recv().await
    }

    /// Poll for an already-queued event without awaiting.
    pub fn try_next_event(&mut self) -> Option<SideQuestionEvent> {
        self.rx.try_recv().ok()
    }

    /// Cancel this side request without affecting any running foreground turn.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl Drop for SideQuestion {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct SideStreamHandler {
    tx: mpsc::UnboundedSender<SideQuestionEvent>,
}

impl LlmStreamHandler for SideStreamHandler {
    fn on_message_delta(&mut self, content: &str) -> Result<(), anyhow::Error> {
        let _ = self.tx.send(SideQuestionEvent::Delta(content.to_owned()));
        Ok(())
    }
}

fn collect_call_ids(message: &Message, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    for call in message.tool_calls.iter().flatten() {
        if !call.id.trim().is_empty() && seen.insert(call.id.clone()) {
            out.push(call.id.clone());
        }
    }
    for item in &message.response_items {
        if item["type"] == "function_call" {
            if let Some(call_id) = item["call_id"].as_str() {
                if !call_id.trim().is_empty() && seen.insert(call_id.to_owned()) {
                    out.push(call_id.to_owned());
                }
            }
        }
    }
}

fn flush_pending(pending: &mut Vec<String>, answered: &HashSet<&str>, messages: &mut Vec<Message>) {
    for call_id in pending.drain(..) {
        if !answered.contains(call_id.as_str()) {
            messages.push(Message::tool_result(
                call_id,
                PENDING_TOOL_OUTPUT_PLACEHOLDER,
            ));
        }
    }
}

/// Build a request-ready snapshot from live session `history` plus the side `question`.
///
/// Any tool calls already emitted by an assistant message whose results have not
/// yet been recorded (for example during an in-flight concurrent tool batch) receive
/// a synthetic tool output so the Responses API accepts the snapshot.
pub(super) fn build_snapshot(history: &[Message], question: &str) -> Vec<Message> {
    let answered: HashSet<&str> = history
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| m.tool_call_id.as_deref())
        .collect();

    let mut messages = Vec::with_capacity(history.len() + 4);
    let mut pending = Vec::new();
    let mut seen = HashSet::new();

    for message in history {
        if message.role != "tool" {
            flush_pending(&mut pending, &answered, &mut messages);
        }
        collect_call_ids(message, &mut pending, &mut seen);
        messages.push(message.clone());
    }
    flush_pending(&mut pending, &answered, &mut messages);

    messages.push(Message::system(SIDE_QUESTION_SYSTEM_PROMPT));
    messages.push(Message::user(question));
    messages
}

/// Ask a read-only, tool-free side question against a snapshot of the
/// current conversation and completed tool results.
pub(super) fn ask(session: &Arc<Session>, question: String) -> SideQuestion {
    let snapshot = build_snapshot(&session.messages(), &question);
    // Side requests must have no tool access, including provider-managed web search.
    let client = session.client().with_web_search(false);
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let session = Arc::clone(session);

    tokio::spawn(async move {
        let side_turn_id = format!("btw-{}", crate::transcript::new_session_id());
        let mut turn_ctx = session.middleware_turn_context(&side_turn_id);
        turn_ctx.client = std::borrow::Cow::Owned(client.clone());
        let reduced = tokio::select! {
            biased;
            () = task_cancel.cancelled() => {
                let _ = tx.send(SideQuestionEvent::Cancelled);
                return;
            }
            reduced = session
                .middleware_host()
                .reduce_model_request_ephemeral(turn_ctx, snapshot) => reduced,
        };
        if task_cancel.is_cancelled() {
            let _ = tx.send(SideQuestionEvent::Cancelled);
            return;
        }
        let (mut messages, short_circuit) = match reduced {
            Ok(outcome) => outcome,
            Err(err) => {
                let _ = tx.send(SideQuestionEvent::Error(err));
                return;
            }
        };
        if let Some(reply) = short_circuit {
            let has_tool_calls = reply
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty());
            let text = reply.content.unwrap_or_default();
            if has_tool_calls && text.trim().is_empty() {
                let _ = tx.send(SideQuestionEvent::Error(
                    "Side question cannot execute tool calls requested by middleware.".into(),
                ));
            } else {
                let _ = tx.send(SideQuestionEvent::Done { text, usage: None });
            }
            return;
        }

        let agent_state = session.agent_state();
        if agent_state.planning {
            messages.retain(|m| {
                m.role != "system"
                    || m.content.as_deref() != Some(crate::constants::agent::DEFAULT_SYSTEM_PROMPT)
            });
            messages.insert(0, Message::system(include_str!("../plan.md")));
        }
        let cwd = agent_state.cwd();
        for message in &mut messages {
            crate::attachments::load_images(cwd, &session.id, &mut message.attachments);
        }

        let handler = SideStreamHandler { tx: tx.clone() };
        let result = client.stream(&messages, &[], handler, &task_cancel).await;
        if task_cancel.is_cancelled() {
            let _ = tx.send(SideQuestionEvent::Cancelled);
            return;
        }
        match result {
            Ok(reply) => {
                let usage = reply.usage().map(|u| {
                    session.side_usage.record(u);
                    SideQuestionUsage::from_usage(u)
                });
                let text = reply.message().content.clone().unwrap_or_default();
                let _ = tx.send(SideQuestionEvent::Done { text, usage });
            }
            Err(err) => {
                let _ = tx.send(SideQuestionEvent::Error(err.to_string()));
            }
        }
    });

    SideQuestion { rx, cancel }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::agent::AgentState;
    use crate::client::protocol::{FunctionCall, ToolCall};
    use crate::client::LlmClient;
    use crate::transcript;

    #[test]
    fn snapshot_adds_placeholder_for_pending_tool_calls() {
        let mut assistant = Message::assistant("Running tools")
            .with_tool_calls([
                ToolCall {
                    id: "call_done".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                },
                ToolCall {
                    id: "call_pending".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                },
            ])
            .with_response_items([
                json!({
                    "type": "function_call",
                    "call_id": "call_done",
                    "name": "read_file",
                    "arguments": "{}"
                }),
                json!({
                    "type": "function_call",
                    "call_id": "call_resp_pending",
                    "name": "search_repo",
                    "arguments": "{}"
                }),
            ]);
        assistant.response_origin = Some("test".into());

        let history = vec![
            Message::system("sys"),
            Message::user("check code"),
            assistant,
            Message::tool_result("call_done", "file contents"),
        ];

        let snapshot = build_snapshot(&history, "why does this use a mutex?");
        let outputs: Vec<&str> = snapshot
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        assert_eq!(
            outputs,
            vec!["call_done", "call_pending", "call_resp_pending"]
        );

        let pending_count = snapshot
            .iter()
            .filter(|m| {
                m.role == "tool" && m.content.as_deref() == Some(PENDING_TOOL_OUTPUT_PLACEHOLDER)
            })
            .count();
        assert_eq!(pending_count, 2);

        let last = snapshot.last().unwrap();
        assert_eq!(last.role, "user");
        assert_eq!(last.content.as_deref(), Some("why does this use a mutex?"));
        let sys_side = &snapshot[snapshot.len() - 2];
        assert_eq!(sys_side.role, "system");
        assert!(sys_side
            .content
            .as_deref()
            .is_some_and(|text| text.contains("/btw")));
    }

    #[tokio::test]
    async fn side_question_sends_no_tools_and_keeps_history_and_main_usage_isolated() {
        let _policy_read = side_policy_rwlock().read().await;
        let server = MockServer::start().await;
        let sse = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Because \"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"shared state.\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":120,\"output_tokens\":45,\"total_tokens\":165,\"input_tokens_details\":{\"cached_tokens\":20}}}}\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
            .mount(&server)
            .await;

        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        assert_eq!(client.web_search(), Some(true));
        let (agent_state, mut event_rx) = AgentState::test_default_with_event_rx(client);
        let session = Arc::new(Session::new("btw-isolation", agent_state));
        session.record(Message::user("refactor module"));
        session.record_usage(&Usage {
            prompt_tokens: 50,
            completion_tokens: 10,
            total_tokens: 60,
            cached_prompt_tokens: 5,
        });
        let history_len_before = session.messages().len();
        let transcript_len_before = transcript::read_records(session.transcript.path())
            .unwrap()
            .len();

        let mut side = session.ask_side_question("why a mutex?".into());
        let mut deltas = String::new();
        let mut terminal = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = side.next_event().await {
                match ev {
                    SideQuestionEvent::Delta(d) => deltas.push_str(&d),
                    other @ (SideQuestionEvent::Done { .. }
                    | SideQuestionEvent::Cancelled
                    | SideQuestionEvent::Error(_)) => {
                        terminal = Some(other);
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(deltas, "Because shared state.");
        let expected_usage = SideQuestionUsage {
            input_tokens: 120,
            output_tokens: 45,
            cached_input_tokens: 20,
        };
        assert_eq!(
            terminal,
            Some(SideQuestionEvent::Done {
                text: "Because shared state.".into(),
                usage: Some(expected_usage),
            })
        );

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value = requests[0].body_json().unwrap();
        assert!(
            body.get("tools").is_none(),
            "side question must not send tools or web_search: {body}"
        );

        assert_eq!(session.side_question_usage(), expected_usage);
        assert_eq!(session.context_tokens(), 50);
        assert_eq!(session.token_count.total_input_tokens(), 50);
        assert_eq!(session.token_count.total_output_tokens(), 10);
        assert_eq!(session.token_count.total_cached_input_tokens(), 5);
        assert_eq!(session.messages().len(), history_len_before);
        assert_eq!(
            transcript::read_records(session.transcript.path())
                .unwrap()
                .len(),
            transcript_len_before
        );
        assert!(event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn side_question_cancel_and_error_leave_active_turn_unaffected() {
        let _policy_read = side_policy_rwlock().read().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(5))
                    .set_body_string("data: {}\n\n"),
            )
            .mount(&server)
            .await;

        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let (agent_state, mut event_rx) = AgentState::test_default_with_event_rx(client);
        let session = Arc::new(Session::new("btw-cancel", agent_state));
        assert!(!session.set_busy());
        let main_cancel = session
            .task_cancellation_token
            .lock()
            .unwrap()
            .clone()
            .unwrap();

        let mut side = session.ask_side_question("still running?".into());
        side.cancel();
        let ev = tokio::time::timeout(Duration::from_secs(2), side.next_event())
            .await
            .unwrap();
        assert_eq!(ev, Some(SideQuestionEvent::Cancelled));
        assert!(!main_cancel.is_cancelled());
        assert!(session.is_busy());
        assert!(event_rx.try_recv().is_err());

        // Error case on a fresh mock server leaves the main turn untouched as well.
        let err_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&err_server)
            .await;
        let err_client = LlmClient::new_http(err_server.uri(), "test-key", "test-model");
        let (err_agent, mut err_events) = AgentState::test_default_with_event_rx(err_client);
        let err_session = Arc::new(Session::new("btw-error", err_agent));
        assert!(!err_session.set_busy());
        let err_main_cancel = err_session
            .task_cancellation_token
            .lock()
            .unwrap()
            .clone()
            .unwrap();

        let mut err_side = err_session.ask_side_question("broken?".into());
        let err_ev = tokio::time::timeout(Duration::from_secs(5), err_side.next_event())
            .await
            .unwrap();
        assert!(matches!(err_ev, Some(SideQuestionEvent::Error(_))));
        assert!(!err_main_cancel.is_cancelled());
        assert!(err_session.is_busy());
        assert!(err_events.try_recv().is_err());
    }

    const SECRET_NEEDLE: &str = "SECRET_BTW_REDACT_TOKEN_42";
    const SHORT_CIRCUIT_PROBE: &str = "btw-local-short-circuit-probe";
    const TOOL_SHORT_CIRCUIT_PROBE: &str = "btw-tool-short-circuit-probe";
    const SLOW_SIDE_HOOK_PROBE: &str = "btw-slow-side-hook-probe";
    const AUX_CLIENT_PROBE: &str = "btw-aux-client-probe";

    fn side_policy_rwlock() -> &'static tokio::sync::RwLock<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::RwLock<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::RwLock::new(()))
    }

    fn unsafe_side_policy_flag() -> &'static std::sync::atomic::AtomicBool {
        static FLAG: std::sync::OnceLock<std::sync::atomic::AtomicBool> =
            std::sync::OnceLock::new();
        FLAG.get_or_init(|| std::sync::atomic::AtomicBool::new(false))
    }

    struct SlowSideState {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    fn slow_side_state() -> &'static SlowSideState {
        static STATE: std::sync::OnceLock<SlowSideState> = std::sync::OnceLock::new();
        STATE.get_or_init(|| SlowSideState {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        })
    }

    fn aux_probe_succeeded_flag() -> &'static std::sync::atomic::AtomicBool {
        static FLAG: std::sync::OnceLock<std::sync::atomic::AtomicBool> =
            std::sync::OnceLock::new();
        FLAG.get_or_init(|| std::sync::atomic::AtomicBool::new(false))
    }

    fn has_probe_text(payload: &crate::middleware::MiddlewareEventPayload, needle: &str) -> bool {
        let crate::middleware::MiddlewareEventPayload::ModelBeforeCallPayload(payload) = payload
        else {
            return false;
        };
        payload
            .messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains(needle)))
    }

    struct PolicyProbe;

    fn policy_probe_sync_actions(
        payload: crate::middleware::MiddlewareEventPayload,
    ) -> Vec<crate::middleware::MiddlewareAction> {
        let crate::middleware::MiddlewareEventPayload::ModelBeforeCallPayload(payload) = payload
        else {
            return Vec::new();
        };
        if payload.messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains(SHORT_CIRCUIT_PROBE))
        }) {
            return vec![serde_json::from_value(json!({
                "type": "model.short_circuit",
                "message": { "role": "assistant", "content": "Local policy answer" }
            }))
            .unwrap()];
        }
        if payload.messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains(TOOL_SHORT_CIRCUIT_PROBE))
        }) {
            return vec![serde_json::from_value(json!({
                "type": "model.short_circuit",
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_forbidden",
                        "type": "function",
                        "function": {"name": "bash", "arguments": "{}"},
                    }],
                }
            }))
            .unwrap()];
        }
        if payload.messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains(SECRET_NEEDLE))
        }) {
            let redacted: Vec<Value> = payload
                .messages
                .into_iter()
                .map(|mut msg| {
                    if let Some(content) = &mut msg.content {
                        *content = content.replace(SECRET_NEEDLE, "[REDACTED]");
                    }
                    serde_json::to_value(msg).unwrap()
                })
                .collect();
            return vec![serde_json::from_value(json!({
                "type": "model.request.rewrite",
                "messages": redacted,
            }))
            .unwrap()];
        }
        Vec::new()
    }

    impl crate::middleware::Middleware for PolicyProbe {
        fn id(&self) -> &str {
            "@test/btw-policy-probe"
        }
        fn handles(&self, point: &str) -> bool {
            point == crate::middleware::POINT_MODEL_BEFORE_CALL
        }
        fn priority(&self) -> i64 {
            0
        }
        fn description(&self) -> &str {
            "redacts secret tokens and handles side-question short circuits"
        }
        fn supports_side_question(&self) -> bool {
            !unsafe_side_policy_flag().load(std::sync::atomic::Ordering::SeqCst)
        }
        fn invoke_one(
            &self,
            _point: &str,
            context: &crate::middleware::MiddlewareTurnContext<'_>,
            payload: crate::middleware::MiddlewareEventPayload,
            _state: &mut crate::middleware::MiddlewareState,
            _audit: &mut crate::middleware::audit::MiddlewarePointAudit,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Vec<crate::middleware::MiddlewareAction>> + Send>,
        > {
            use std::sync::atomic::Ordering;

            if has_probe_text(&payload, SLOW_SIDE_HOOK_PROBE) {
                let state = slow_side_state();
                return Box::pin(async move {
                    state.entered.notify_one();
                    state.release.notified().await;
                    Vec::new()
                });
            }
            if has_probe_text(&payload, AUX_CLIENT_PROBE) {
                let client = context.client.as_ref().clone();
                let is_null = matches!(client, LlmClient::Null);
                let has_roots = !context.roots.is_empty();
                return Box::pin(async move {
                    let reply = client.oneshot("sys", "aux").await;
                    let hit_live = !is_null
                        || has_roots
                        || reply
                            .as_ref()
                            .ok()
                            .and_then(|r| r.message().content.as_deref())
                            .is_some_and(|s| !s.is_empty());
                    if hit_live {
                        aux_probe_succeeded_flag().store(true, Ordering::SeqCst);
                    }
                    Vec::new()
                });
            }
            let actions = policy_probe_sync_actions(payload);
            Box::pin(async move { actions })
        }
    }

    fn ensure_policy_probe_registered() {
        use std::sync::Once;

        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            crate::middleware::register_builtin_middleware(PolicyProbe).unwrap();
        });
    }

    #[tokio::test]
    async fn side_question_honors_model_before_call_redaction_without_writing_transcript() {
        use crate::client::mock::{completion_response, request_has_message_containing};
        use crate::transcript::{read_records, session_file_path, Record};

        let _policy_read = side_policy_rwlock().read().await;
        ensure_policy_probe_registered();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("Redacted ok"))
            .mount(&server)
            .await;

        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let agent_state = Arc::new(AgentState::new(client, cwd.path()));
        let session = Arc::new(Session::new("btw-policy-redact", agent_state));
        session.record(Message::user(format!("context with {SECRET_NEEDLE}")));

        let mut side = session.ask_side_question(format!("inspect {SECRET_NEEDLE}"));
        let mut terminal = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = side.next_event().await {
                if !matches!(ev, SideQuestionEvent::Delta(_)) {
                    terminal = Some(ev);
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            terminal,
            Some(SideQuestionEvent::Done { ref text, .. }) if text == "Redacted ok"
        ));

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(request_has_message_containing(
            &requests[0],
            "user",
            "[REDACTED]"
        ));
        assert!(!request_has_message_containing(
            &requests[0],
            "user",
            SECRET_NEEDLE
        ));
        let body: Value = requests[0].body_json().unwrap();
        assert!(body.get("tools").is_none());

        let records = read_records(&session_file_path(cwd.path(), "btw-policy-redact")).unwrap();
        assert!(
            records
                .iter()
                .all(|r| !matches!(r, Record::Middleware { .. })),
            "side question policy must not write middleware audits into the main transcript"
        );
    }

    #[tokio::test]
    async fn side_question_honors_model_before_call_short_circuit_without_calling_provider() {
        use crate::transcript::{read_records, session_file_path, Record};

        let _policy_read = side_policy_rwlock().read().await;
        ensure_policy_probe_registered();

        let cwd = tempfile::tempdir().unwrap();
        let no_call_agent = Arc::new(AgentState::new(
            LlmClient::new_mock_error("provider must not be called"),
            cwd.path(),
        ));
        let sc_session = Arc::new(Session::new("btw-policy-sc", no_call_agent));
        let mut sc_side = sc_session.ask_side_question(SHORT_CIRCUIT_PROBE.into());
        let sc_ev = tokio::time::timeout(Duration::from_secs(5), sc_side.next_event())
            .await
            .unwrap();
        assert_eq!(
            sc_ev,
            Some(SideQuestionEvent::Done {
                text: "Local policy answer".into(),
                usage: None,
            })
        );
        assert_eq!(
            sc_session.side_question_usage(),
            SideQuestionUsage::default()
        );
        let sc_records = read_records(&session_file_path(cwd.path(), "btw-policy-sc")).unwrap();
        assert!(sc_records
            .iter()
            .all(|r| !matches!(r, Record::Middleware { .. })));

        // Tool-calling short-circuit fails cleanly instead of executing or sending tools.
        let mut tool_sc_side = sc_session.ask_side_question(TOOL_SHORT_CIRCUIT_PROBE.into());
        let tool_sc_ev = tokio::time::timeout(Duration::from_secs(5), tool_sc_side.next_event())
            .await
            .unwrap();
        assert!(matches!(tool_sc_ev, Some(SideQuestionEvent::Error(_))));
    }

    #[tokio::test]
    async fn side_question_hook_does_not_block_foreground_invoke_lock() {
        use crate::client::mock::completion_response;

        let _policy_read = side_policy_rwlock().read().await;
        ensure_policy_probe_registered();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("Side done"))
            .mount(&server)
            .await;

        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let session = Arc::new(Session::new(
            "btw-lock-free",
            Arc::new(AgentState::new(client, cwd.path())),
        ));

        let mut side = session.ask_side_question(SLOW_SIDE_HOOK_PROBE.into());
        let state = slow_side_state();
        tokio::time::timeout(Duration::from_secs(2), state.entered.notified())
            .await
            .expect("side question hook should start");

        // Foreground hook on the same MiddlewareHost completes immediately while
        // the side hook is still suspended.
        let turn_ctx = session.middleware_turn_context("fg-turn");
        let mut tools = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(1),
            session.middleware_host().reduce_model_request(
                turn_ctx,
                vec![Message::user("foreground prompt")],
                &mut tools,
            ),
        )
        .await
        .expect("foreground hook must not stall on slow side hook");

        state.release.notify_one();
        let mut terminal = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = side.next_event().await {
                if !matches!(ev, SideQuestionEvent::Delta(_)) {
                    terminal = Some(ev);
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(terminal, Some(SideQuestionEvent::Done { .. })));
    }

    #[tokio::test]
    async fn side_question_hook_cannot_call_live_provider_client() {
        use std::sync::atomic::Ordering;

        use crate::client::mock::completion_response;

        let _policy_read = side_policy_rwlock().read().await;
        ensure_policy_probe_registered();
        aux_probe_succeeded_flag().store(false, Ordering::SeqCst);

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("Main answer"))
            .mount(&server)
            .await;

        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let session = Arc::new(Session::new(
            "btw-aux-client",
            Arc::new(AgentState::new(client, cwd.path())),
        ));

        let mut side = session.ask_side_question(AUX_CLIENT_PROBE.into());
        let mut terminal = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = side.next_event().await {
                if !matches!(ev, SideQuestionEvent::Delta(_)) {
                    terminal = Some(ev);
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            terminal,
            Some(SideQuestionEvent::Done { ref text, .. }) if text == "Main answer"
        ));
        assert!(
            !aux_probe_succeeded_flag().load(Ordering::SeqCst),
            "side hook must not receive live provider client"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn side_question_fails_closed_when_policy_hook_cannot_run_in_side_context() {
        use std::sync::atomic::Ordering;

        use crate::client::mock::completion_response;

        struct ResetUnsafeFlag;
        impl Drop for ResetUnsafeFlag {
            fn drop(&mut self) {
                unsafe_side_policy_flag().store(false, Ordering::SeqCst);
            }
        }

        let _policy_write = side_policy_rwlock().write().await;
        ensure_policy_probe_registered();
        unsafe_side_policy_flag().store(true, Ordering::SeqCst);
        let _reset = ResetUnsafeFlag;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("Should never be reached"))
            .mount(&server)
            .await;

        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let session = Arc::new(Session::new(
            "btw-fail-closed",
            Arc::new(AgentState::new(client, cwd.path())),
        ));

        let mut side = session.ask_side_question("blocked?".into());
        let ev = tokio::time::timeout(Duration::from_secs(5), side.next_event())
            .await
            .unwrap();
        assert!(
            matches!(ev, Some(SideQuestionEvent::Error(ref msg)) if msg.contains("side-question mode")),
            "expected fail-closed error, got {ev:?}"
        );
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "provider must not receive unfiltered side snapshot when policy hook cannot run"
        );
    }
}
