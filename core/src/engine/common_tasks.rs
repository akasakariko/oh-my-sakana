//! Common tasks that can be used by both builtin and WASM engines.

#[path = "compaction_tail.rs"]
mod compaction_tail;

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::client::message::Message;
use crate::client::LlmError;
use crate::constants::agent::{
    COMPACT_USER_MESSAGE_MAX_TOKENS, SUMMARIZATION_PROMPT, SUMMARY_PREFIX,
};
use crate::error::Coded;
use crate::error::CodedError;
use crate::protocol::EventMsg;
use crate::session::{
    approx_history_tokens, approx_token_count, PriorStep, Session, Step, TurnRecovery,
};
use crate::transcript::CompactionReason;

/// User message text from `history`, oldest first, excluding the system prefix
/// and prior summaries (codex's `collect_user_messages`). Assistant/tool turns
/// are dropped — only user intent is carried verbatim; the rest is in the summary.
fn collect_user_messages(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .filter(|m| m.role == "user")
        .filter_map(|m| m.content.as_deref())
        .filter(|c| !is_summary_message(c))
        .map(str::to_owned)
        .collect()
}

/// Does this text begin with the compaction summary framing? Such messages are
/// recaps, not real user input — excluded when re-collecting on a re-compaction.
fn is_summary_message(content: &str) -> bool {
    content.starts_with(&format!("{SUMMARY_PREFIX}\n"))
}

fn collect_system_prefix(history: &[Message]) -> Vec<Message> {
    history
        .iter()
        .take_while(|m| m.role == "system")
        .cloned()
        .collect()
}

fn build_compacted_history(
    system_prefix: Vec<Message>,
    user_messages: &[String],
    summary_text: &str,
    max_tokens: u64,
) -> Vec<Message> {
    let mut history = system_prefix;

    // Walk newest-first, keeping messages until the budget runs out, then put
    // them back in chronological order (codex's selection).
    let mut selected: Vec<String> = Vec::new();
    let mut remaining = max_tokens;
    for message in user_messages.iter().rev() {
        if remaining == 0 {
            break;
        }
        let tokens = approx_token_count(message);
        if tokens <= remaining {
            selected.push(message.clone());
            remaining -= tokens;
        } else {
            selected.push(truncate_to_tokens(message, remaining));
            break;
        }
    }
    selected.reverse();
    for message in selected {
        history.push(Message::user(message));
    }

    let summary = if summary_text.is_empty() {
        "(no summary available)".to_owned()
    } else {
        summary_text.to_owned()
    };
    history.push(Message::user(summary));
    history
}

/// Truncate `text` to roughly `max_tokens` (~4 chars/token), keeping the head and
/// marking the cut. Only reached when a single user message exceeds the budget.
fn truncate_to_tokens(text: &str, max_tokens: u64) -> String {
    let max_chars = (max_tokens as usize).saturating_mul(4);
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n…[truncated]");
    out
}

/// Unattended recovery trims in [`Session::stream_step`] and keeps the last
/// exchange. Other callers trim the oldest exchange here on overflow.
async fn stream_summary_with_trim(
    session: &Session,
    id: &str,
    mut input: Vec<Message>,
    cancel: &CancellationToken,
    mut recovery: Option<&mut TurnRecovery>,
    mut preferred: Option<crate::client::LlmClient>,
) -> Result<String, LlmError> {
    loop {
        match session
            .stream_step(
                id,
                &mut input,
                Step::Summary(preferred.take().map(Box::new)),
                cancel,
                recovery.as_deref_mut(),
            )
            .await
        {
            Ok(reply) => return Ok(reply.message().content.clone().unwrap_or_default()),
            Err(LlmError::ContextWindowExceeded(msg)) if recovery.is_none() => {
                if session.trim_summary_exchange(&mut input, false) {
                    crate::local_trace::Span::start(crate::local_trace::Kind::RetryRecovery)
                        .finish(crate::local_trace::Outcome::Ok);
                    continue;
                }
                // Trimmed everything and it still overflows: the summarization
                // prompt itself exceeds the window. Annotate so it's diagnosable.
                return Err(LlmError::ContextWindowExceeded(format!(
                    "compaction overflowed even after trimming all history; \
                     the summarization prompt may exceed the context window: {msg}"
                )));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Compaction itself replaces history with plain user texts and a recap.
/// No assistant end exists in that representation. Only remove an older
/// text in front of the recap, retaining both the recap and newest input.
fn can_drop_first_compacted_text(rows: &[Message]) -> bool {
    let recap = |m: &Message| m.is_compaction_recap;
    let plain = |m: &Message| {
        m.is_human_input()
            && !m.is_cmd
            && m.attachments.is_empty()
            && m.tool_calls.is_none()
            && m.tool_call_id.is_none()
            && m.response_items.is_empty()
            && m.anthropic.is_none()
            && m.content.is_some()
    };
    rows.iter().all(plain)
        && rows.first().is_some_and(|m| !recap(m))
        && rows.iter().skip(1).any(recap)
        && rows.iter().skip(1).any(|m| !recap(m))
}

/// Remove the oldest exchange (a user message + the assistant/tool messages up
/// to the next user) after the system prefix; keeps the prefix and trailing
/// prompt. Returns `false` when only prefix + prompt remain. Removing a whole
/// exchange — not one message — keeps the request valid (no orphaned tool result).
/// With `whole`, only user input ends an exchange, not a tool's image, and the
/// last exchange stays.
pub fn trim_oldest_exchange(input: &mut Vec<Message>, whole: bool, floor: usize) -> bool {
    // The leading system messages form the prefix; the summarization prompt
    // is last or just before a recovery hint.
    let start = input
        .iter()
        .position(|m| m.role != "system")
        .unwrap_or(input.len());
    let prompt = input
        .iter()
        .rposition(|m| m.content.as_deref() == Some(SUMMARIZATION_PROMPT))
        .unwrap_or_else(|| input.len().saturating_sub(1));
    if start >= prompt {
        return false;
    }
    let ends = |m: &Message| {
        if whole {
            m.is_user_input()
                && m.tool_output_attachments.is_empty()
                && !m.content.as_deref().is_some_and(is_summary_message)
        } else {
            m.role == "user"
        }
    };
    // The native codec supplies the row after the first completed exchange.
    // Do not search forward from it: a later user row may be steering in
    // another tool round, not the beginning of a removable exchange.
    let end = if floor > prompt {
        if !can_drop_first_compacted_text(&input[start..prompt]) {
            return false;
        }
        start + 1
    } else if floor > 0 {
        if floor < prompt
            && !(input[floor].is_user_input() && input[floor].tool_output_attachments.is_empty())
        {
            return false;
        }
        floor
    } else {
        (start + 1..prompt)
            .find(|&i| ends(&input[i]))
            .unwrap_or(prompt)
    };
    if whole && end == prompt {
        return false;
    }
    input.drain(start..end);
    true
}

/// Wrap `message` in a [`Coded`] that carries the code and parameters of
/// `error`.
///
/// Keeps the LLM failure's own code (for example `llm.usage_limit_reached`) so
/// the frontends can explain it, instead of reporting a generic `compaction`.
fn with_llm_code(message: anyhow::Error, error: &LlmError) -> Coded<anyhow::Error> {
    let mut coded = Coded::new(message, &error.code());
    for (key, value) in error.params().iter() {
        coded = coded.with_param(key, value);
    }
    coded
}

/// Run one compaction. `Ok(true)` if the history was replaced, `Ok(false)` if
/// there was nothing to fold. Emits only the final `Compacted` event.
///
/// Call only when every tool call has its result. The system prefix leads the
/// replacement; the recap is always its final row.
pub async fn run_compaction(
    session: &Session,
    id: &str,
    reason: CompactionReason,
    cancel: &CancellationToken,
    recovery: Option<&mut TurnRecovery>,
    prior: Option<PriorStep>,
) -> Result<bool, Coded<anyhow::Error>> {
    use crate::local_trace::{Kind, Outcome, Span};
    let span = Span::start(Kind::Compaction);
    let result = compact(session, id, reason, cancel, recovery, prior).await;
    span.finish(match result {
        Err(_) => Outcome::Error,
        Ok(false) if cancel.is_cancelled() => Outcome::Cancelled,
        Ok(false) => Outcome::Skipped,
        Ok(true) => Outcome::Ok,
    });
    result
}

async fn compact(
    session: &Session,
    id: &str,
    reason: CompactionReason,
    cancel: &CancellationToken,
    mut recovery: Option<&mut TurnRecovery>,
    prior: Option<PriorStep>,
) -> Result<bool, Coded<anyhow::Error>> {
    let (snapshot, completed_tail) = session.compaction_snapshot();
    let user_messages = collect_user_messages(&snapshot);
    // Nothing but the system prefix (and maybe a prior summary): nothing to fold.
    if user_messages.is_empty() {
        return Ok(false);
    }

    let tokens_before = session.compaction_tokens();

    // Input = the whole current history + the summarization request.
    let mut input = session.with_current_default_prompt(snapshot.clone());
    input.push(Message::user(SUMMARIZATION_PROMPT));

    let optimized = if let Some(prior) = prior {
        session.checked_summary(id, &snapshot, prior).await
    } else {
        None
    };
    let summary = stream_summary_with_trim(
        session,
        id,
        input,
        cancel,
        recovery.as_deref_mut(),
        optimized,
    )
    .await
    .map_err(|e| {
        let message = anyhow::anyhow!("compaction failed (reason={e})");
        with_llm_code(message, &e)
    })?;
    if cancel.is_cancelled() {
        // Interrupted mid-summary: skip compacting this turn (not an error).
        return Ok(false);
    }
    if summary.trim().is_empty() {
        return Err(Coded::new(
            anyhow::anyhow!("compaction produced an empty summary"),
            "compaction",
        ));
    }
    let summary_text = format!("{SUMMARY_PREFIX}\n{summary}");

    // Replace the history: system prefix + recent user messages + summary.
    let system_prefix = collect_system_prefix(&snapshot);
    let mut replacement = build_compacted_history(
        system_prefix,
        &user_messages,
        &summary_text,
        COMPACT_USER_MESSAGE_MAX_TOKENS,
    );
    let keep = session
        .compact_config
        .compact_keep_recent_tokens
        .unwrap_or(0);
    if let Some(completed) = completed_tail.filter(|_| keep > 0) {
        let limit = session.compact_limit();
        let headroom = limit
            .saturating_sub(approx_history_tokens(&replacement))
            .saturating_sub(1);
        compaction_tail::retain(
            &snapshot,
            &mut replacement,
            keep.min(limit / 8).min(headroom),
            completed,
        );
    }
    let tokens_after = approx_history_tokens(&replacement);

    // If the record can't be persisted, apply_compaction leaves history intact —
    // bail rather than diverge on-disk (raw) from in-memory (compacted).
    if !session.apply_compaction(replacement, summary, reason, tokens_before, tokens_after) {
        return Err(Coded::new(
            anyhow::anyhow!("compaction record could not be persisted; keeping full history"),
            "compaction",
        ));
    }
    if let Some(state) = recovery {
        state.compacted();
    }
    // Seed the live token estimate so the trigger clears until the next real
    // call reports usage for the (now smaller) history.
    session.set_context_tokens(tokens_after);
    session.emit(
        id,
        EventMsg::Compacted {
            tokens_before: u32::try_from(tokens_before).unwrap_or(u32::MAX),
            tokens_after: u32::try_from(tokens_after).unwrap_or(u32::MAX),
        },
    );
    Ok(true)
}

/// Start a compaction as its own cancellable task.
///
/// Settles through
/// [`Session::emit_turn_complete`], so the terminal is preceded by a
/// `TokenUsage` event like every other task terminal. The single emission
/// point for a compaction lifecycle — engines must end a compaction through
/// here rather than emitting the terminal themselves.
pub fn spawn_compaction(session: Arc<Session>, id: String, reason: CompactionReason) {
    Arc::clone(&session).spawn_task(
        &id.clone(),
        async move |session, cancel| match run_compaction(
            &session, &id, reason, &cancel, None, None,
        )
        .await
        {
            Ok(_) => session.emit_turn_complete(&id),
            Err(e) => session.emit_turn_failed(&id, &e),
        },
    );
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::policy::Policy;
    use crate::protocol::Event;

    fn agent_state(cwd: &Path, tx: tokio::sync::mpsc::UnboundedSender<Event>) -> Arc<AgentState> {
        Arc::new(
            AgentState::default_with_client(LlmClient::new_http("http://localhost", "k", "m"))
                .with_policy(Policy::full_access())
                .with_cwd(cwd)
                .with_event_sender(tx),
        )
    }

    async fn mount_read_tail_streams(server: &wiremock::MockServer) {
        use serde_json::{json, Value};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, Request, ResponseTemplate};
        let summary = |request: &Request| {
            request.body_json::<Value>().unwrap()["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"] == SUMMARIZATION_PROMPT)
        };
        let tool_result = |request: &Request| {
            request.body_json::<Value>().unwrap()["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "tool")
        };
        let stream = |delta: Value, finish: &str| {
            let event = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            ResponseTemplate::new(200).set_body_raw(
                format!("data: {event}\n\ndata: [DONE]\n\n"),
                "text/event-stream",
            )
        };
        Mock::given(method("POST")).and(path("/chat/completions"))
            .and(move |r: &Request| !summary(r) && !tool_result(r))
            .respond_with(stream(json!({"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read_file","arguments":r#"{"path":"example.rs"}"#}}]}),"tool_calls"))
            .expect(1).mount(server).await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(move |r: &Request| !summary(r) && tool_result(r))
            .respond_with(stream(json!({"content":"finished"}), "stop"))
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(summary)
            .respond_with(stream(json!({"content":"summary"}), "stop"))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Isolate the actual global configuration lookup, without touching the
    /// developer's config or racing other tests' environment. This witness
    /// also compiles unchanged on the pre-feature baseline.
    #[tokio::test]
    async fn configured_compaction_keeps_the_finished_read_in_live_and_resumed_history() {
        const CHILD: &str = "OMS_TEST_COMPACT_READ_TAIL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            std::fs::write(
                home.path().join("config.toml"),
                "[runtime.context]\ncompact_keep_recent_tokens = 2048\n",
            )
            .unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "engine::common_tasks::tests::configured_compaction_keeps_the_finished_read_in_live_and_resumed_history"])
                .env(CHILD,"1").env("SAKANA_HOME",home.path())
                .env_remove("SAKANA_AUTO_COMPACT_TOKEN_LIMIT")
                .output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use wiremock::MockServer;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("example.rs"),
            "unique synthetic file content",
        )
        .unwrap();
        let server = MockServer::start().await;
        mount_read_tail_streams(&server).await;
        let client = LlmClient::Http(crate::client::HttpClient::standard_chat_fixture(
            &server.uri(),
        ));
        let (agent, mut events) = AgentState::test_with_cwd_and_event_rx(client, dir.path());
        let session = Session::new("read-tail", Arc::clone(&agent));
        crate::engine::builtin::run_turn(
            &session,
            "read",
            &crate::protocol::UserInputPayload::new("read example.rs"),
            &CancellationToken::new(),
        )
        .await;
        assert!(
            std::iter::from_fn(|| events.try_recv().ok()).any(|e| e.msg == EventMsg::TurnComplete)
        );
        session.record(Message::user("What was in that file?"));
        assert!(run_compaction(
            &session,
            "turn",
            CompactionReason::Tokens,
            &CancellationToken::new(),
            None,
            None
        )
        .await
        .unwrap());
        let live = session.messages();
        drop(session);
        let resumed = Session::resume("read-tail".into(), agent).unwrap();
        for history in [live, resumed.messages()] {
            let i = history
                .iter()
                .position(|m| {
                    m.role == "tool"
                        && m.tool_call_id.as_deref() == Some("c1")
                        && m.content
                            .as_deref()
                            .is_some_and(|s| s.contains("unique synthetic file content"))
                })
                .expect("complete recent read must survive compaction");
            assert_eq!(history[i - 1].tool_calls.as_ref().unwrap()[0].id, "c1");
            assert_eq!(history[i + 1].content.as_deref(), Some("finished"));
            assert_eq!(
                history[i + 2].content.as_deref(),
                Some("What was in that file?")
            );
            assert!(history.last().unwrap().is_compaction_recap);
        }
        server.verify().await;
    }

    /// Model cancellation may leave a nonempty partial assistant message.
    /// A real aborted host terminal is not sufficient to grant a receipt,
    /// even with ordinary tool call/results that look perfectly paired.
    #[tokio::test]
    async fn aborted_partial_read_is_not_retained_live_or_after_resume() {
        for reopen in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (agent, _rx) = AgentState::test_with_cwd_and_event_rx(
                LlmClient::new_flaky_mock(0, LlmError::Other("unused".into()), "summary"),
                dir.path(),
            );
            let mut session = Session::new("aborted-read", Arc::clone(&agent));
            session.compact_config.compact_keep_recent_tokens = Some(2048);
            let start = session.begin_tail_observation();
            session.record(Message::user("read example.rs"));
            let call: Message = serde_json::from_value(serde_json::json!({
                "role":"assistant", "tool_calls":[{"id":"c1","type":"function","function":{"name":"read_file","arguments":r#"{"path":"example.rs"}"#}}]
            })).unwrap();
            session.record(call);
            session.record(Message::tool_result("c1", "unique synthetic file content"));
            session.record(Message::assistant("unfinished but nonempty"));
            let cancel = CancellationToken::new();
            cancel.cancel();
            session.finish_turn_aborted("aborted").await;
            assert!(session.compaction_snapshot().1.is_none());
            // Even if a caller were to attempt to mark a just-cancelled
            // turn, no new completion receipt can be published.
            session.complete_tail_observation(start, &cancel);
            assert!(session.compaction_snapshot().1.is_none());
            if reopen {
                drop(session);
                session = Session::resume("aborted-read".into(), agent).unwrap();
                session.compact_config.compact_keep_recent_tokens = Some(2048);
            }
            assert!(session.compaction_snapshot().1.is_none());
            assert!(run_compaction(
                &session,
                "summary",
                CompactionReason::Manual,
                &CancellationToken::new(),
                None,
                None
            )
            .await
            .unwrap());
            assert!(!session.messages().iter().any(|m| m.role == "tool"));
        }
    }

    #[test]
    fn a_pasted_recap_does_not_mark_unanswered_inputs_as_compacted() {
        let mut rows = vec![
            Message::user("first pending input"),
            Message::user("later input"),
            Message::user(format!("{SUMMARY_PREFIX}\nnotes from last time")),
            Message::user(SUMMARIZATION_PROMPT),
        ];
        let before = serde_json::to_vec(&rows).unwrap();
        let no_end = rows.len();
        assert!(!trim_oldest_exchange(&mut rows, true, no_end));
        assert_eq!(before, serde_json::to_vec(&rows).unwrap());
    }

    #[test]
    fn resume_marks_only_the_recorded_final_recap() {
        use crate::transcript::Record;
        let text = "notes";
        let paste = || Message::user(format!("{SUMMARY_PREFIX}\n{text}"));
        let records = vec![
            Record::compaction(
                text.into(),
                vec![Message::user("older"), paste()],
                CompactionReason::Manual,
                100,
                10,
            ),
            Record::message(paste()),
        ];
        let encoded = serde_json::to_vec(&records).unwrap();
        assert!(!String::from_utf8_lossy(&encoded).contains("is_compaction_recap"));
        let mut history = crate::session::rebuild(serde_json::from_slice(&encoded).unwrap());
        assert_eq!(
            history
                .iter()
                .map(|m| m.is_compaction_recap)
                .collect::<Vec<_>>(),
            [false, true, false]
        );
        history.push(Message::user(SUMMARIZATION_PROMPT));
        let no_end = history.len();
        assert!(trim_oldest_exchange(&mut history, true, no_end));
        assert_eq!(history.len(), 3);
        assert!(history[0].is_compaction_recap);
        assert!(!history[1].is_compaction_recap);
    }

    /// Compact the same kept files twice, crossing a real transcript reopen.
    /// Check the request parts as well as the persisted replacement: a filename
    /// in the transcript alone does not mean a provider received the image.
    #[tokio::test]
    async fn user_images_survive_manual_compaction_and_resume() {
        use serde_json::{json, Value};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let event =
            json!({"choices":[{"index":0,"delta":{"content":"summary"},"finish_reason":"stop"}]});
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("data: {event}\n\ndata: [DONE]\n\n"),
                "text/event-stream",
            ))
            .expect(4)
            .mount(&server)
            .await;
        let client = LlmClient::Http(crate::client::HttpClient::standard_chat_fixture(
            &server.uri(),
        ));
        let (agent, _events) = AgentState::test_with_cwd_and_event_rx(client, dir.path());
        const ID: &str = "compact-images";
        let mut session = Session::new(ID, Arc::clone(&agent));
        let mut expected = Vec::new();
        for (i, prompt) in ["caption", ""].into_iter().enumerate() {
            let name = dir.path().join(format!("shot-{i}.png"));
            image::RgbaImage::from_pixel(1, 1, image::Rgba([i as u8, 2, 3, 255]))
                .save(&name)
                .unwrap();
            let kept = crate::attachments::keep(
                dir.path(),
                ID,
                vec![crate::attachments::inspect(&name).unwrap()],
            )
            .unwrap();
            expected.push(crate::attachments::data_url(dir.path(), ID, &kept[0]).unwrap());
            let mut row = Message::user(prompt);
            row.attachments = kept;
            session.record(row);
        }
        let mut snapshots = Vec::new();
        for _ in 0..2 {
            assert!(run_compaction(
                &session,
                "manual",
                CompactionReason::Manual,
                &CancellationToken::new(),
                None,
                None
            )
            .await
            .unwrap());
            let live = session.messages();
            drop(session);
            session = Session::resume(ID.into(), Arc::clone(&agent)).unwrap();
            session
                .call_llm("next", &CancellationToken::new())
                .await
                .unwrap();
            for history in [live, session.messages()] {
                let retained: Vec<_> = history
                    .iter()
                    .filter(|m| !m.attachments.is_empty())
                    .map(|m| (m.content.clone(), m.attachments.len()))
                    .collect();
                snapshots.push(retained);
            }
        }
        let mut ordinary = Vec::new();
        for request in server.received_requests().await.unwrap() {
            let body: Value = request.body_json().unwrap();
            let images: Vec<_> = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .filter_map(|p| p["image_url"]["url"].as_str().map(str::to_owned))
                .collect();
            let is_summary = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"] == SUMMARIZATION_PROMPT);
            if is_summary {
                assert!(images.is_empty(), "do not add images to summary requests");
            } else {
                ordinary.push(images);
            }
        }
        server.verify().await;
        assert_eq!(ordinary.len(), 2);
        let wanted = [(Some("caption".to_owned()), 1), (Some(String::new()), 1)];
        for snapshot in snapshots {
            assert_eq!(snapshot, wanted, "ordinary request images: {ordinary:?}");
        }
        for images in ordinary {
            assert_eq!(images, expected);
        }
    }

    /// A typed overflow trims the oldest exchange and re-asks instead of
    /// failing the compaction.
    #[tokio::test]
    async fn compaction_trims_on_typed_overflow_and_succeeds() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let client = LlmClient::new_flaky_mock(
            1,
            LlmError::ContextWindowExceeded("prompt too long".to_owned()),
            "the summary",
        );
        let state = AgentState::default_with_client(client)
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_event_sender(tx);
        let session = Arc::new(Session::new("s".to_owned(), Arc::new(state)));
        session.record(Message::user("first question"));
        session.record(Message::user("second question"));

        // The first call overflows, one trim drops the oldest exchange, and
        // the mock's next call succeeds.
        let compacted = run_compaction(
            &session,
            "sub-1",
            CompactionReason::Manual,
            &CancellationToken::new(),
            None,
            None,
        )
        .await
        .expect("trim must recover the compaction");
        assert!(compacted);

        let mut saw_compacted = false;
        while let Ok(event) = rx.try_recv() {
            saw_compacted |= matches!(event.msg, EventMsg::Compacted { .. });
            assert!(
                !matches!(event.msg, EventMsg::StreamRetry { .. }),
                "overflow is fatal for the attempt, not a transient retry"
            );
        }
        assert!(saw_compacted);
    }

    /// Recovery drops older exchanges within the turn's retries, never the last.
    #[tokio::test]
    async fn recovery_trims_only_an_older_exchange() {
        for (questions, failures, compacts) in [(2, 1, true), (1, 1, false), (10, 9, false)] {
            let cwd = tempfile::tempdir().unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
            let overflow = LlmError::ContextWindowExceeded("prompt too long".to_owned());
            let client = LlmClient::new_flaky_mock(failures, overflow, "ok");
            let state = AgentState::default_with_client(client)
                .with_policy(Policy::full_access())
                .with_cwd(cwd.path())
                .with_event_sender(tx);
            let session = Session::new("s".to_owned(), Arc::new(state));
            for i in 0..questions {
                session.record(Message::user(format!("question {i}")));
            }
            let mut recovery = TurnRecovery::default();
            let result = run_compaction(
                &session,
                "turn",
                CompactionReason::Tokens,
                &CancellationToken::new(),
                Some(&mut recovery),
                None,
            )
            .await;
            assert_eq!(result.is_ok(), compacts);
            let retries = std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|e| matches!(e.msg, EventMsg::StreamRetry { .. }))
                .count();
            assert_eq!(retries, (questions - 1).min(TurnRecovery::MAX_RETRIES));
        }
    }

    /// Neither a tool's image nor a sub-agent report ends an exchange, so no
    /// result loses its call.
    #[test]
    fn recovery_trim_keeps_tool_batches_and_the_prompt() {
        let mut image = Message::user("(image from the previous tool call)");
        image.tool_output_attachments.push(Default::default());
        let mut input = vec![
            Message::system("rules"),
            Message::user("first"),
            Message::assistant("calls a and b"),
            Message::tool_result("a", "out"),
            image,
            Message::tool_result("b", "out"),
            Message::sub_agent("report", "helper"),
            Message::user("second"),
            Message::user(SUMMARIZATION_PROMPT),
            Message::user("hint"),
        ];
        assert!(trim_oldest_exchange(&mut input, true, 0));
        assert!(!trim_oldest_exchange(&mut input, true, 0));
        let texts: Vec<_> = input.iter().filter_map(|m| m.content.as_deref()).collect();
        assert_eq!(texts, ["rules", "second", SUMMARIZATION_PROMPT, "hint"]);
    }

    /// A compaction task settles with `TokenUsage` immediately before its
    /// terminal — the invariant every engine gets by ending compactions
    /// through [`spawn_compaction`] instead of emitting terminals directly.
    #[tokio::test]
    async fn compaction_terminal_is_preceded_by_token_usage() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let session = Arc::new(Session::new("s".to_owned(), agent_state(&cwd, tx)));

        // Empty history: run_compaction folds nothing and no LLM is called,
        // but the lifecycle must still settle with the usage/terminal pair.
        assert!(!session.set_busy());
        spawn_compaction(
            Arc::clone(&session),
            "sub-1".to_owned(),
            CompactionReason::Manual,
        );

        let mut msgs = Vec::new();
        let deadline = std::time::Duration::from_secs(10);
        tokio::time::timeout(deadline, async {
            while let Some(ev) = rx.recv().await {
                let done = matches!(ev.msg, EventMsg::TurnComplete);
                msgs.push(ev.msg);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("compaction task should settle");

        assert!(
            matches!(msgs[msgs.len() - 2], EventMsg::TokenUsage { .. }),
            "terminal must be preceded by TokenUsage, got {msgs:?}"
        );
    }

    /// When compaction fails because of an LLM error (such as a usage limit),
    /// both `run_compaction` and `spawn_compaction` preserve the underlying
    /// `LlmError` code and parameters instead of masking them as `"compaction"`.
    #[tokio::test]
    async fn compaction_preserves_underlying_llm_error_code_and_params() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let resets_at = jiff::Timestamp::from_second(1_795_543_200).unwrap();
        let client = LlmClient::new_flaky_mock(
            1,
            LlmError::UsageLimitReached {
                message: "Subscription weekly limit is exhausted.".to_owned(),
                resets_at: Some(resets_at),
            },
            "unused",
        );
        let state = AgentState::default_with_client(client)
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_event_sender(tx);
        let session = Arc::new(Session::new("s".to_owned(), Arc::new(state)));
        session.record(Message::user("hello"));

        assert!(!session.set_busy());
        spawn_compaction(
            Arc::clone(&session),
            "sub-1".to_owned(),
            CompactionReason::Manual,
        );

        let (message, error_code, params) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(ev) = rx.recv().await {
                    if let EventMsg::Error {
                        message,
                        error_code,
                        params,
                    } = ev.msg
                    {
                        return (message, error_code, params);
                    }
                }
                panic!("expected Error event");
            })
            .await
            .expect("compaction task should fail with Error");

        assert!(message.starts_with("compaction failed"), "{message}");
        assert_eq!(error_code, "llm.usage_limit_reached");
        assert_eq!(
            params["server_message"],
            "Subscription weekly limit is exhausted."
        );
        assert_eq!(params["resets_at"], serde_json::json!(resets_at));
    }
}
