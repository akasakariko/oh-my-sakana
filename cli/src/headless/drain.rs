//! The per-turn event pump: drain ONE submitted turn to its terminal event,
//! rendering the two output modes ([`Options::json`] decides) and appending
//! every native event to the [`EventLog`]. Returns plain values — no process
//! exit, no `Conversation` teardown — so the orchestration in `headless` (and
//! a future batch mode) can reuse it per prompt.

use std::collections::HashMap;

#[cfg(test)]
use sakanacode_core::protocol::ToolInterruption;
use sakanacode_core::protocol::{Event, EventMsg};
use sakanacode_core::session::client::{Conversation, LiveEventAnnotations};
use serde_json::{json, Value};
use tokio::io::{AsyncWrite, AsyncWriteExt, Stdout};

use super::event_log::EventLog;
use super::schema::{
    command_execution, command_label, oneline, turn_failed, web_search, CommandPhase, ItemIds,
    Metrics,
};
use super::Options;
use crate::web_search::{describe, Search, Searches};

/// Drain ONE submitted turn to its terminal event: `--json` emits the
/// codex-aligned lines; otherwise each settled assistant step prints to
/// stdout as one block (deltas are buffered — stdout cannot retract a
/// failed attempt) and tool notices go to stderr. Every native event is
/// appended to `log` in both modes. Returns `(exit_code, last_message,
/// metrics)` without touching the process or `convo`, so batch mode can
/// reuse it per prompt.
pub async fn drain_turn(
    convo: &mut Conversation,
    sub_id: &str,
    opts: &Options,
    out: &mut Stdout,
    log: &mut EventLog,
) -> (i32, String, Metrics) {
    drain_events(
        async || convo.next_event_with_annotations().await,
        sub_id,
        opts,
        out,
        log,
    )
    .await
}

async fn drain_events(
    mut next_event: impl std::ops::AsyncFnMut() -> Option<(Event, LiveEventAnnotations)>,
    sub_id: &str,
    opts: &Options,
    out: &mut (impl AsyncWrite + Unpin),
    log: &mut EventLog,
) -> (i32, String, Metrics) {
    let mut exit_code = 0;
    let mut saw_terminal = false;
    // The in-flight model step's streamed text; committed to stdout only
    // when the step settles, discarded when a retry abandons the attempt.
    let mut step_buffer = String::new();
    let mut guarded_preview = false;
    // Offsets in `step_buffer` where a web search fell between two pieces of
    // text: the final message joins the pieces with nothing between them.
    let mut breaks: Vec<usize> = Vec::new();
    let mut searches = Searches::default();
    let mut last_message = String::new();
    let mut metrics = Metrics::default();
    let mut items = ItemIds::default();
    // call_id → (item id, display label): both lifecycle items share the
    // same id and bounded argument preview. No raw arguments are retained
    // here merely to recreate the completed item's label.
    let mut open_tools: HashMap<String, (String, String)> = HashMap::new();

    // A continuation runs under a NEW submission id, so the chain is followed
    // by adopting that id.
    let mut current_id = sub_id.to_string();
    // The continuation the host announced, until it starts or is dropped.
    let mut awaiting_continuation: Option<String> = None;

    while let Some((ev, annotations)) = next_event().await {
        let interruption = annotations.details.interruption;
        log.append(&ev);
        // The host abandoned the continuation it announced: the run is over.
        if let EventMsg::AutoContinuationDropped {
            submission_id,
            interrupted,
            detail,
            ..
        } = &ev.msg
        {
            if awaiting_continuation.as_deref() == Some(submission_id.as_str()) {
                // The chain stopped before completing: a failure, whatever
                // the predecessor turn did. 130 is the interrupt convention.
                exit_code = if *interrupted { 130 } else { 1 };
                let note = if *interrupted {
                    "interrupted".to_string()
                } else {
                    format!("continuation stopped: {detail}")
                };
                emit_terminal(out, opts, turn_failed(&note), &note).await;
                saw_terminal = true;
                break;
            }
            continue;
        }
        // The awaited continuation can fail before starting a turn, under an
        // id `current_id` has not adopted yet.
        if awaiting_continuation.as_deref() == Some(ev.id.as_str()) {
            if let EventMsg::Error { message, .. } = &ev.msg {
                exit_code = 1;
                emit_terminal(
                    out,
                    opts,
                    turn_failed(message),
                    &format!("error: {message}"),
                )
                .await;
                saw_terminal = true;
                break;
            }
        }
        // Only the announced continuation's own turn: a user message queued
        // ahead of it starts first, and is not the chain.
        if awaiting_continuation.as_deref() == Some(ev.id.as_str())
            && matches!(ev.msg, EventMsg::TurnStarted)
        {
            current_id = ev.id.clone();
            awaiting_continuation = None;
        }
        // Only OUR submission's events reach the payload streams. Foreign
        // ids (module-spawned subtasks, busy rejections) are recorded in the
        // log above but never rendered as this turn's output.
        if ev.id != current_id {
            continue;
        }
        // A web search is reported once: when its finished item arrives,
        // when text follows it, or when the reply or the turn ends.
        let settled = match &ev.msg {
            EventMsg::WebSearchCall {
                item_id,
                status,
                action,
                ..
            } => {
                let (first, done) = searches.on_event(item_id, status, action.clone());
                // Back-to-back searches share one break.
                if first && !step_buffer.is_empty() && breaks.last() != Some(&step_buffer.len()) {
                    breaks.push(step_buffer.len());
                }
                done.into_iter().collect()
            }
            EventMsg::AgentMessageDelta { .. } => searches.on_text(),
            EventMsg::AgentMessage { .. } | EventMsg::TurnAborted | EventMsg::Error { .. } => {
                searches.finish()
            }
            _ => Vec::new(),
        };
        report_searches(out, opts, &mut items, settled).await;
        if opts.json {
            let json_line: Option<Value> = match &ev.msg {
                EventMsg::TurnStarted => Some(json!({"type": "turn.started"})),
                // Tool-call-only steps carry an EMPTY message — skip them, or
                // they would pollute the item stream and clobber `-o`.
                EventMsg::AgentMessage { text, .. } if text.is_empty() => None,
                // The JSON item stays as stored.
                EventMsg::AgentMessage { text, .. } => Some(json!({
                    "type": "item.completed",
                    "item": {"id": items.next(), "type": "agent_message", "text": text},
                })),
                EventMsg::ToolCallBegin {
                    call_id,
                    tool,
                    args,
                } => {
                    let id = items.next();
                    let label = command_label(tool, args);
                    let started = json!({
                        "type": "item.started",
                        "item": command_execution(&id, &label, CommandPhase::Started),
                    });
                    open_tools.insert(call_id.clone(), (id, label));
                    Some(started)
                }
                EventMsg::ToolCallEnd {
                    call_id,
                    output,
                    exit_code: code,
                    ..
                } => {
                    let (id, label) = open_tools
                        .remove(call_id)
                        .unwrap_or_else(|| (items.next(), command_label("", "")));
                    Some(json!({
                        "type": "item.completed",
                        "item": command_execution(&id, &label, CommandPhase::Finished { output, exit_code: *code, interruption }),
                    }))
                }
                // Informational: the core is retrying a transient API failure.
                // Not a terminal — the exit code is unaffected.
                EventMsg::StreamRetry {
                    attempt,
                    max_attempts,
                    message,
                } => Some(json!({
                    "type": "turn.retrying",
                    "attempt": attempt,
                    "max_attempts": max_attempts,
                    "message": message,
                })),
                // The chain emits one terminal, when it settles.
                EventMsg::TurnComplete if awaiting_continuation.is_some() => None,
                EventMsg::TurnComplete => Some(metrics.turn_completed()),
                EventMsg::TurnAborted => Some(turn_failed("interrupted")),
                EventMsg::Error { message, .. } => Some(turn_failed(message)),
                _ => None,
            };
            if let Some(line) = &json_line {
                let mut bytes = line.to_string().into_bytes();
                bytes.push(b'\n');
                let _ = out.write_all(&bytes).await;
                let _ = out.flush().await;
            }
        }
        match ev.msg {
            EventMsg::AgentMessageDelta { delta } => {
                guarded_preview |= annotations.stream_rule_draft;
                step_buffer.push_str(&delta);
            }
            EventMsg::AgentMessage { text, .. } => {
                // A guarded preview cannot stand in for an empty settled answer.
                // Preserve the ordinary unguarded fallback and search breaks.
                let streamed = std::mem::take(&mut step_buffer);
                let breaks = std::mem::take(&mut breaks);
                let stored = !text.is_empty();
                let preview = std::mem::take(&mut guarded_preview);
                let settled = without_pragmas(&if (!preview && text.trim().is_empty())
                    || text == streamed
                {
                    with_breaks(streamed, &breaks)
                } else {
                    text
                });
                if !opts.json && !settled.trim().is_empty() {
                    let _ = out.write_all(settled.as_bytes()).await;
                    finish_line(out).await;
                }
                // `-o` saves what a script reads.
                if stored {
                    last_message = settled;
                }
            }
            EventMsg::ToolCallBegin { tool, args, .. } if !opts.json => {
                eprintln!("  · {tool}({})", oneline(&args));
            }
            EventMsg::ToolCallEnd {
                exit_code: Some(code),
                ..
            } if !opts.json => {
                eprintln!("  · exit {code}");
            }
            EventMsg::Compacted {
                tokens_before,
                tokens_after,
            } if !opts.json => {
                eprintln!("  · compacted {tokens_before} → {tokens_after} tokens");
            }
            EventMsg::StreamRetry {
                attempt,
                max_attempts,
                message,
            } => {
                // Drop the failed attempt's text; the retry re-streams it.
                step_buffer.clear();
                guarded_preview = false;
                breaks.clear();
                searches.retry();
                match max_attempts {
                    _ if opts.json => {}
                    _ if annotations.stream_rule_retry => eprintln!("  · {message}"),
                    Some(max_attempts) => eprintln!("  · reconnecting {attempt}/{max_attempts}"),
                    None => eprintln!("  · reconnecting {attempt}"),
                }
            }
            EventMsg::TokenUsage {
                context_tokens,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
                ..
            } => {
                metrics.context_tokens = context_tokens;
                metrics.total_input_tokens = total_input_tokens;
                metrics.total_output_tokens = total_output_tokens;
                metrics.total_cached_input_tokens = total_cached_input_tokens;
            }
            // A module scheduled the next turn: this turn's terminal is not
            // the run's terminal.
            EventMsg::AutoContinuation { submission_id, .. } => {
                awaiting_continuation = Some(submission_id);
            }
            EventMsg::TurnComplete => {
                if awaiting_continuation.is_some() {
                    if std::mem::take(&mut guarded_preview) {
                        step_buffer.clear();
                        breaks.clear();
                    }
                    continue;
                }
                saw_terminal = true;
                break;
            }
            EventMsg::TurnAborted => {
                saw_terminal = true;
                if !opts.json {
                    // Legacy streams expose their partial answer on Esc. A guarded
                    // draft was never accepted and stdout cannot retract it.
                    if !guarded_preview {
                        let partial = without_pragmas(&with_breaks(
                            std::mem::take(&mut step_buffer),
                            &breaks,
                        ));
                        if !partial.trim().is_empty() {
                            let _ = out.write_all(partial.as_bytes()).await;
                            finish_line(out).await;
                        }
                    }
                    eprintln!("[interrupted]");
                }
                exit_code = 130;
                break;
            }
            EventMsg::Error { message, .. } => {
                saw_terminal = true;
                if !opts.json {
                    // The buffer belongs to the failed attempt; drop it.
                    eprintln!("error: {message}");
                }
                exit_code = 1;
                break;
            }
            _ => {}
        }
    }

    // A stream that ends without OUR terminal event is a failure, never a
    // success: exit 1 so a harness cannot score a dead run as complete.
    if !saw_terminal {
        if opts.json {
            let line = turn_failed("event stream ended without a terminal event");
            let _ = out.write_all(line.to_string().as_bytes()).await;
            let _ = out.write_all(b"\n").await;
            let _ = out.flush().await;
        } else {
            eprintln!("error: event stream ended without a terminal event");
        }
        exit_code = 1;
    }

    // A closed stream may end with only buffered deltas. Flush before the
    // caller can use process::exit, which does not run destructors.
    log.flush();
    (exit_code, last_message, metrics)
}

/// Emit the run's one terminal: a JSON line under `--json`, else a stderr
/// note. For the chain-settling paths, which end the run outside the match.
async fn emit_terminal(
    out: &mut (impl AsyncWrite + Unpin),
    opts: &Options,
    line: Value,
    note: &str,
) {
    if opts.json {
        let _ = out.write_all(line.to_string().as_bytes()).await;
        let _ = out.write_all(b"\n").await;
        let _ = out.flush().await;
    } else {
        eprintln!("[{note}]");
    }
}

/// `text` without the pragma comments a module asked the model to append
/// (`@std/session-title`): directives for the host, not output for a script.
/// Any other HTML comment is the model's own text and passes through.
pub(crate) fn without_pragmas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("<!--") {
        let Some(len) = rest[at + 4..].find("-->") else {
            break;
        };
        let end = at + 4 + len + 3;
        // Modules trim the comment body before matching their marker.
        if rest[at + 4..at + 4 + len]
            .trim_start()
            .starts_with("pragma[")
        {
            // The whitespace that set the pragma apart goes with it.
            out.push_str(rest[..at].trim_end());
        } else {
            out.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// `text` with a paragraph break at each of `breaks` (ascending byte
/// offsets). A break with no text after it separates nothing and is dropped.
fn with_breaks(mut text: String, breaks: &[usize]) -> String {
    let end = text.len();
    for &at in breaks.iter().rev().filter(|&&at| at < end) {
        text.insert_str(at, "\n\n");
    }
    text
}

/// Report settled web searches: codex `web_search` items under `--json`,
/// else notes on stderr.
async fn report_searches(
    out: &mut (impl AsyncWrite + Unpin),
    opts: &Options,
    items: &mut ItemIds,
    searches: Vec<Search>,
) {
    for search in searches {
        if opts.json {
            let line = json!({
                "type": "item.completed",
                "item": web_search(&items.next(), &search),
            });
            let _ = out.write_all(line.to_string().as_bytes()).await;
            let _ = out.write_all(b"\n").await;
            let _ = out.flush().await;
        } else {
            let query = describe(search.action.as_ref()).1;
            let failed = if search.failed { " failed" } else { "" };
            eprintln!("  · web_search({query}){failed}");
        }
    }
}

/// Terminate the stdout payload with a trailing newline.
async fn finish_line(out: &mut (impl AsyncWrite + Unpin)) {
    let _ = out.write_all(b"\n").await;
    let _ = out.flush().await;
}

#[cfg(test)]
mod tests {
    use super::{with_breaks, without_pragmas};

    #[tokio::test]
    async fn headless_json_distinguishes_cancelled_and_empty_tools() {
        use super::{drain_events, Event, EventLog, EventMsg, Options, ToolInterruption};
        use serde_json::Value;

        let opts = Options {
            bare: false,
            mcp_profile: Default::default(),
            json: true,
            output_last_message: None,
            store: std::sync::Arc::new(sakanacode_core::session::store::SessionStore::in_memory()),
            resume: None,
        };
        let event = |msg| Event {
            id: "turn".into(),
            sender_id: "agent".into(),
            msg,
        };
        let mut events = vec![(event(EventMsg::TurnStarted), None)];
        for (call_id, tool, output, exit_code, interruption) in [
            ("empty", "tool", "", None, None),
            ("success", "bash", "build passed", Some(0), None),
            ("failure", "bash", "build failed", Some(2), None),
            (
                "cancelled",
                "bash",
                "build cancelled",
                None,
                Some(ToolInterruption::Cancelled),
            ),
        ] {
            events.push((
                event(EventMsg::ToolCallBegin {
                    call_id: call_id.into(),
                    tool: tool.into(),
                    args: "{}".into(),
                }),
                None,
            ));
            events.push((
                event(EventMsg::ToolCallEnd {
                    call_id: call_id.into(),
                    output: output.into(),
                    exit_code,
                    images: Vec::new(),
                }),
                interruption,
            ));
        }
        events.push((event(EventMsg::TurnAborted), None));

        let mut events = events.into_iter();
        let mut stdout = Vec::new();
        let mut log = EventLog::from_file(std::path::Path::new("unused"), None);
        let (exit, _, _) = drain_events(
            async || {
                events.next().map(|(ev, flag)| {
                    let mut annotations = super::LiveEventAnnotations::default();
                    annotations.details.interruption = flag;
                    (ev, annotations)
                })
            },
            "turn",
            &opts,
            &mut stdout,
            &mut log,
        )
        .await;

        assert_eq!(exit, 130);
        let lines: Vec<Value> = std::str::from_utf8(&stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 10);
        assert_eq!(lines[0]["type"], "turn.started");
        assert_eq!(lines[9]["type"], "turn.failed");
        assert_eq!(lines[9]["error"]["message"], "interrupted");
        for (pair, status, output, code) in [
            (1, "completed", "", None),
            (3, "completed", "build passed", Some(0)),
            (5, "failed", "build failed", Some(2)),
            (7, "failed", "build cancelled", None),
        ] {
            let start = &lines[pair];
            let end = &lines[pair + 1];
            assert_eq!(start["type"], "item.started");
            assert_eq!(start["item"]["status"], "in_progress");
            assert_eq!(end["type"], "item.completed");
            assert_eq!(start["item"]["id"], end["item"]["id"]);
            assert_eq!(end["item"]["aggregated_output"], output);
            assert_eq!(end["item"]["exit_code"], serde_json::json!(code));
            assert_eq!(end["item"]["status"], status, "{output}");
        }
    }

    #[tokio::test]
    async fn headless_json_retains_exact_tool_labels_across_retries_and_reused_ids() {
        use super::{drain_events, Event, EventLog, EventMsg, Options, ToolInterruption};
        use serde_json::{json, Value};

        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::beside(&dir.path().join("session.jsonl"));
        let opts = Options {
            bare: false,
            mcp_profile: Default::default(),
            json: true,
            output_last_message: None,
            store: std::sync::Arc::new(sakanacode_core::session::store::SessionStore::in_memory()),
            resume: None,
        };
        let event = |id: &str, msg| Event {
            id: id.into(),
            sender_id: "agent".into(),
            msg,
        };
        let begin = |id: &str, tool: &str, args: &str| EventMsg::ToolCallBegin {
            call_id: id.into(),
            tool: tool.into(),
            args: args.into(),
        };
        let end = |id: &str| EventMsg::ToolCallEnd {
            call_id: id.into(),
            output: "result".into(),
            exit_code: None,
            images: Vec::new(),
        };
        let long = format!("{}{}", "界".repeat(119), "x".repeat(4 * 1024 * 1024));
        let expected = format!("read_file({}…)", "界".repeat(119));
        let mut events = vec![
            (event("turn", EventMsg::TurnStarted), None),
            (event("turn", begin("long", "read_file", &long)), None),
            (
                event(
                    "turn",
                    EventMsg::StreamRetry {
                        attempt: 1,
                        max_attempts: Some(3),
                        message: "retry".into(),
                    },
                ),
                None,
            ),
            (event("foreign", begin("long", "foreign", "foreign")), None),
            (event("turn", end("long")), None),
            (event("turn", begin("reused", "first", "a")), None),
            (event("turn", begin("reused", "second", "b")), None),
            (
                event("turn", end("reused")),
                Some(ToolInterruption::Cancelled),
            ),
            (event("turn", end("missing")), None),
            (event("turn", EventMsg::TurnAborted), None),
        ]
        .into_iter();
        let mut stdout = Vec::new();
        let (exit, _, _) = drain_events(
            async || {
                events.next().map(|(ev, flag)| {
                    let mut annotations = super::LiveEventAnnotations::default();
                    annotations.details.interruption = flag;
                    (ev, annotations)
                })
            },
            "turn",
            &opts,
            &mut stdout,
            &mut log,
        )
        .await;
        assert_eq!(exit, 130);
        let lines: Vec<Value> = std::str::from_utf8(&stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 9);
        assert_eq!(lines[0]["type"], "turn.started");
        assert_eq!(lines[2]["type"], "turn.retrying");
        assert_eq!(lines[8]["type"], "turn.failed");
        for (idx, id, label, status) in [
            (1, "item_0", expected.as_str(), "in_progress"),
            (3, "item_0", expected.as_str(), "completed"),
            (4, "item_1", "first(a)", "in_progress"),
            (5, "item_2", "second(b)", "in_progress"),
            (6, "item_2", "second(b)", "failed"),
            (7, "item_3", "()", "completed"),
        ] {
            let started = status == "in_progress";
            assert_eq!(
                lines[idx],
                json!({
                    "type": if started { "item.started" } else { "item.completed" },
                    "item": {
                        "id": id,
                        "type": "command_execution",
                        "command": label,
                        "status": status,
                        "aggregated_output": if started { "" } else { "result" },
                        "exit_code": null,
                    }
                })
            );
        }
        let events: Vec<Event> = std::fs::read_to_string(log.path().unwrap())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 10);
        assert!(matches!(&events[1].msg, EventMsg::ToolCallBegin { args, .. } if args == &long));
        assert_eq!(events[3].id, "foreign");
    }

    #[tokio::test]
    async fn unaccepted_rule_drafts_are_not_plain_stdout_or_last_message() {
        use super::{drain_events, Event, EventLog, EventMsg, LiveEventAnnotations, Options};

        let opts = Options {
            bare: false,
            mcp_profile: Default::default(),
            json: false,
            output_last_message: None,
            store: std::sync::Arc::new(sakanacode_core::session::store::SessionStore::in_memory()),
            resume: None,
        };
        for guarded in [false, true] {
            for settle_empty in [false, true] {
                let stream = |s: &str| EventMsg::AgentMessageDelta { delta: s.into() };
                let settle = |s: &str| EventMsg::AgentMessage {
                    text: s.into(),
                    response_id: None,
                };
                let mut steps = vec![
                    (stream("accepted"), guarded),
                    (settle("accepted"), false),
                    (stream("unsettled"), guarded),
                ];
                if settle_empty {
                    steps.push((settle(""), false));
                }
                steps.push((EventMsg::TurnAborted, false));
                let mut steps = steps.into_iter();
                let mut out = Vec::new();
                let mut log = EventLog::from_file(std::path::Path::new("unused"), None);
                let (exit, last, _) = drain_events(
                    async || {
                        steps.next().map(|(msg, preview)| {
                            let mut annotations = LiveEventAnnotations::default();
                            annotations.stream_rule_draft = preview;
                            (
                                Event {
                                    id: "s".into(),
                                    sender_id: "agent".into(),
                                    msg,
                                },
                                annotations,
                            )
                        })
                    },
                    "s",
                    &opts,
                    &mut out,
                    &mut log,
                )
                .await;
                assert_eq!(exit, 130);
                assert_eq!(last, "accepted");
                assert_eq!(
                    String::from_utf8(out).unwrap(),
                    if guarded {
                        "accepted\n"
                    } else {
                        "accepted\nunsettled\n"
                    }
                );
            }
        }
    }

    #[tokio::test]
    async fn a_closed_stream_flushes_the_last_delta_before_returning_failure() {
        use super::{drain_events, Event, EventLog, EventMsg, Options};

        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::beside(&dir.path().join("session.jsonl"));
        let opts = Options {
            bare: false,
            mcp_profile: Default::default(),
            json: false,
            output_last_message: None,
            store: std::sync::Arc::new(sakanacode_core::session::store::SessionStore::in_memory()),
            resume: None,
        };
        let mut events = Some(Event {
            id: "turn".into(),
            sender_id: "agent".into(),
            msg: EventMsg::AgentMessageDelta {
                delta: "last chunk".into(),
            },
        });
        let (exit, _, _) = drain_events(
            async || {
                events
                    .take()
                    .map(|event| (event, super::LiveEventAnnotations::default()))
            },
            "turn",
            &opts,
            &mut tokio::io::stdout(),
            &mut log,
        )
        .await;
        assert_eq!(exit, 1);
        // No terminal event, and the writer is still alive exactly as it is
        // immediately before process::exit.
        let data = std::fs::read_to_string(log.path().unwrap()).unwrap();
        assert!(data.ends_with('\n'));
        let event: Event = serde_json::from_str(&data).unwrap();
        assert!(
            matches!(event.msg, EventMsg::AgentMessageDelta { delta } if delta == "last chunk")
        );
    }

    /// The pieces of a reply around its web searches read as paragraphs.
    #[test]
    fn breaks_separate_the_text_around_a_search() {
        let joined = "Searching.Searching again.Answer.".to_string();
        assert_eq!(
            with_breaks(joined.clone(), &[10, 26]),
            "Searching.\n\nSearching again.\n\nAnswer."
        );
        assert_eq!(with_breaks(joined.clone(), &[]), joined);
        // A search with no text after it leaves no trailing blank lines.
        assert_eq!(with_breaks("Searching.".to_string(), &[10]), "Searching.");
    }

    #[test]
    fn pragma_comments_leave_the_text_output() {
        let pragma = r#"<!--pragma[@std/session-title] {"title":"Rust errors"}-->"#;
        assert_eq!(without_pragmas(&format!("Done.\n\n{pragma}")), "Done.");
        assert_eq!(without_pragmas(&format!("a {pragma} b")), "a b");
        assert_eq!(without_pragmas(pragma), "");
        // Spelled with padding or over two lines, as the module's parser accepts.
        let padded = "Done.\n<!-- pragma[@std/session-title]\n{\"title\":\"Rust\"} -->";
        assert_eq!(without_pragmas(padded), "Done.");
        assert_eq!(
            without_pragmas("<!-- a --> x <!--pragma[y] 1-->"),
            "<!-- a --> x"
        );
        // The model's own comments, and an unclosed pragma, are its text.
        let html = "<!-- header -->\n<p>hi</p>";
        assert_eq!(without_pragmas(html), html);
        assert_eq!(without_pragmas("x <!--pragma[y] {"), "x <!--pragma[y] {");
    }
}
