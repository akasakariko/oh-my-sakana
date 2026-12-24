use super::*;
use crate::client::NullHandler;
use std::sync::{Arc, Mutex};

const MODEL: &str = "fixture-model";
const ORIGIN: &str = "fixture-endpoint/login-a/model";
const PRIVATE: &str = "fixture-private-block";
const SIGNATURE: &str = "fixture-signature";
const REDACTED: &str = "fixture-redacted-block";

fn options() -> Options {
    Options {
        max_tokens: 2048,
        thinking: None,
    }
}

fn fixture<H: LlmStreamHandler>(handler: H, model: &str, origin: Option<&str>) -> Accumulator<H> {
    let req = request(
        model,
        [(&Message::user("inspect"), None)],
        &[],
        origin,
        &options(),
    )
    .unwrap();
    Accumulator::new(handler, &req)
}

fn start() -> Value {
    json!({"type":"message_start","message":{"id":"msg_fixture","type":"message","role":"assistant","content":[],"usage":{"input_tokens":10,"output_tokens":1,"cache_creation_input_tokens":2,"cache_read_input_tokens":3}}})
}
fn open(i: u32, body: Value) -> Value {
    json!({"type":"content_block_start","index":i,"content_block":body})
}
fn delta(i: u32, body: Value) -> Value {
    json!({"type":"content_block_delta","index":i,"delta":body})
}
fn close(i: u32) -> Value {
    json!({"type":"content_block_stop","index":i})
}
fn terminal(why: &str) -> Value {
    json!({"type":"message_delta","delta":{"stop_reason":why},"usage":{"output_tokens":9}})
}
fn stop() -> Value {
    json!({"type":"message_stop"})
}
fn call(id: &str, tool: &str) -> Value {
    json!({"type":"tool_use","id":id,"name":tool,"input":{}})
}
fn fragment(i: u32, s: &str) -> Value {
    delta(i, json!({"type":"input_json_delta","partial_json":s}))
}
fn event<H: LlmStreamHandler>(a: &mut Accumulator<H>, v: &Value) -> Result<bool, LlmError> {
    assert!(!a.ingest(&format!("event: {}", v["type"].as_str().unwrap()))?);
    assert!(!a.ingest(&format!("data: {v}"))?);
    a.ingest("")
}
fn batch<H: LlmStreamHandler>(a: &mut Accumulator<H>, events: &[Value]) -> Result<(), LlmError> {
    for v in events {
        event(a, v)?;
    }
    Ok(())
}
fn complete(events: &[Value], origin: Option<&str>) -> Result<Completed, LlmError> {
    let mut a = fixture(NullHandler, MODEL, origin);
    batch(&mut a, events)?;
    a.finish(false)
}

fn multi() -> Vec<Value> {
    vec![
        start(),
        open(0, json!({"type":"thinking","thinking":""})),
        delta(0, json!({"type":"thinking_delta","thinking":PRIVATE})),
        delta(0, json!({"type":"signature_delta","signature":SIGNATURE})),
        close(0),
        open(1, json!({"type":"redacted_thinking","data":REDACTED})),
        close(1),
        open(2, text_block("I'll look.")),
        close(2),
        open(3, call("id_a", "read_file")),
        open(4, call("id_b", "read_file")),
        fragment(4, "{\"path\":\""),
        fragment(3, "{\"p"),
        fragment(3, "ath\":\"a\"}"),
        fragment(4, "b\"}"),
        close(4),
        close(3),
        terminal("tool_use"),
        stop(),
    ]
}

#[derive(Default)]
struct Signals {
    usage: Vec<(Option<u64>, Option<u64>)>,
    text: String,
    thinking: Vec<bool>,
    active: usize,
    incomplete: Vec<Value>,
}
struct Sink(Arc<Mutex<Signals>>);
impl LlmStreamHandler for Sink {
    fn on_response_active(&mut self) {
        self.0.lock().unwrap().active += 1;
    }
    fn on_message_delta(&mut self, s: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().text.push_str(s);
        Ok(())
    }
    fn on_reasoning_state(&mut self, b: bool) {
        self.0.lock().unwrap().thinking.push(b);
    }
    fn on_usage_update(&mut self, i: Option<u64>, o: Option<u64>) {
        self.0.lock().unwrap().usage.push((i, o));
    }
    fn on_response_incomplete(&mut self, v: &Value) {
        self.0.lock().unwrap().incomplete.push(v.clone());
    }
}

#[test]
fn public_history_with_interleaved_tool_text_is_not_marked_for_switch() {
    let mut events = vec![
        start(),
        open(0, text_block("before")),
        close(0),
        open(1, call("read-1", "read_file")),
        fragment(1, r#"{"path":"a"}"#),
        close(1),
    ];
    let mut canonical = events.clone();
    canonical.extend([terminal("tool_use"), stop()]);
    assert!(complete(&canonical, Some(ORIGIN)).unwrap().public_only);
    events.extend([
        open(2, text_block("after")),
        close(2),
        terminal("tool_use"),
        stop(),
    ]);
    assert!(!complete(&events, Some(ORIGIN)).unwrap().public_only);
}

#[test]
fn streams_text_and_reports_absolute_usage_across_trailers() {
    let signals = Arc::new(Mutex::new(Signals::default()));
    let mut a = fixture(Sink(Arc::clone(&signals)), MODEL, Some(ORIGIN));
    batch(
        &mut a,
        &[
            start(),
            open(0, text_block("Hel")),
            delta(0, json!({"type":"text_delta","text":"lo 🐟"})),
            json!({"type":"ping"}),
            close(0),
            json!({"type":"message_delta","delta":{},"usage":{"output_tokens":7}}),
            terminal("end_turn"),
            stop(),
        ],
    )
    .unwrap();
    let done = a.finish(false).unwrap();
    assert_eq!(done.reply.message().content.as_deref(), Some("Hello 🐟"));
    assert!(done.replay.is_none());
    let u = done.reply.usage().unwrap();
    assert_eq!(
        (
            u.prompt_tokens,
            u.completion_tokens,
            u.total_tokens,
            u.cached_prompt_tokens
        ),
        (15, 9, 24, 3)
    );
    let signals = signals.lock().unwrap();
    assert_eq!(signals.active, 1);
    assert_eq!(signals.text, "Hello 🐟");
    assert_eq!(
        signals.usage,
        [
            (Some(15), Some(1)),
            (Some(15), Some(7)),
            (Some(15), Some(9))
        ]
    );
}

#[test]
fn missing_usage_does_not_invent_zero_token_counts() {
    let mut initial = start();
    initial["message"]["usage"] = Value::Null;
    let c = complete(
        &[
            initial,
            open(0, text_block("OK")),
            close(0),
            terminal("end_turn"),
            stop(),
        ],
        Some(ORIGIN),
    )
    .unwrap();
    assert!(c.reply.usage().is_none());
}

#[test]
fn native_system_tool_schema_and_capability_options() {
    let tool = ToolSpec::function(
        "read_file".into(),
        "Read it".into(),
        json!({
      "type":"object","properties":{"path":{"type":"string","description":"File","enum":["a","b"]}},
      "required":["path"]}),
    )
    .unwrap();
    let msgs = [
        Message::system("policy one"),
        Message::system("policy two"),
        Message::user("read"),
    ];
    let build = |opts: &Options| {
        request(
            MODEL,
            msgs.iter().map(|m| (m, None)),
            std::slice::from_ref(&tool),
            Some(ORIGIN),
            opts,
        )
    };
    let r = build(&options()).unwrap().body;
    assert_eq!(
        r["system"],
        json!([
            text_block("policy one"),
            {"type":"text","text":"policy two","cache_control":{"type":"ephemeral"}}
        ])
    );
    assert_eq!(
        r["messages"],
        json!([{"role":"user","content":[{"type":"text","text":"read","cache_control":{"type":"ephemeral"}}]}])
    );
    assert_eq!(r["tools"][0]["cache_control"], json!({"type":"ephemeral"}));
    assert_eq!(
        r["tools"][0]["input_schema"],
        tool.to_json_value()["parameters"]
    );
    assert!(r["tools"][0].get("function").is_none());
    assert!(r.get("thinking").is_none());
    assert_eq!(
        build(&Options {
            thinking: Some(Thinking::Adaptive),
            ..options()
        })
        .unwrap()
        .body["thinking"],
        json!({"type":"adaptive"})
    );
    assert_eq!(
        build(&Options {
            thinking: Some(Thinking::Budget(1024)),
            ..options()
        })
        .unwrap()
        .body["thinking"],
        json!({"type":"enabled","budget_tokens":1024})
    );
    for n in [1023, 2048] {
        assert!(build(&Options {
            thinking: Some(Thinking::Budget(n)),
            ..options()
        })
        .is_err());
    }
    assert!(build(&Options {
        max_tokens: 0,
        ..options()
    })
    .is_err());
}

#[test]
fn parallel_tools_round_trip_ids_results_and_opaque_blocks_in_order() {
    let signals = Arc::new(Mutex::new(Signals::default()));
    let mut a = fixture(Sink(Arc::clone(&signals)), MODEL, Some(ORIGIN));
    batch(&mut a, &multi()).unwrap();
    let done = a.finish(false).unwrap();
    let m = done.reply.message();
    assert!(m.response_items.is_empty());
    let public = serde_json::to_string(&done.reply).unwrap();
    for private in [PRIVATE, SIGNATURE, REDACTED] {
        assert!(!public.contains(private));
    }
    let calls = m.tool_calls.as_ref().unwrap();
    assert_eq!(calls[0].id, "id_a");
    assert_eq!(calls[1].id, "id_b");
    assert_eq!(calls[0].function.arguments, r#"{"path":"a"}"#);
    assert_eq!(calls[1].function.arguments, r#"{"path":"b"}"#);
    let user = Message::user("inspect");
    // A faster second tool can finish first. Keep the transcript order and link by ID.
    let b = Message::tool_result("id_b", "contents b");
    let mut err = Message::tool_result("id_a", "could not read");
    err.exit_code = Some(1);
    let follow = Message::user("summarize");
    let history = [
        (&user, None),
        (m, done.replay.as_ref()),
        (&b, None),
        (&err, None),
        (&follow, None),
    ];
    let r = request(MODEL, history, &[], Some(ORIGIN), &options())
        .unwrap()
        .body;
    let blocks = &r["messages"][1]["content"];
    assert_eq!(
        blocks[0],
        json!({"type":"thinking","thinking":PRIVATE,"signature":SIGNATURE})
    );
    assert_eq!(
        blocks[1],
        json!({"type":"redacted_thinking","data":REDACTED})
    );
    assert_eq!(blocks[2], text_block("I'll look."));
    assert_eq!(blocks[3]["id"], "id_a");
    assert_eq!(blocks[4]["id"], "id_b");
    assert_eq!(
        r["messages"][2],
        json!({"role":"user","content":[
      {"type":"tool_result","tool_use_id":"id_b","content":"contents b"},
      {"type":"tool_result","tool_use_id":"id_a","content":"could not read","is_error":true},
      {"type":"text","text":"summarize","cache_control":{"type":"ephemeral"}}]})
    );
    let signals = signals.lock().unwrap();
    assert_eq!(signals.thinking, [true, false]);
    assert_eq!(signals.text, "I'll look.");
}

#[test]
fn switched_endpoint_login_or_model_get_only_portable_content() {
    let done = complete(&multi(), Some(ORIGIN)).unwrap();
    let u = Message::user("inspect");
    let a = Message::tool_result("id_a", "a");
    let b = Message::tool_result("id_b", "b");
    let h = [
        (&u, None),
        (done.reply.message(), done.replay.as_ref()),
        (&a, None),
        (&b, None),
    ];
    for (model, origin) in [
        (MODEL, None),
        (MODEL, Some("other-endpoint/login-a/model")),
        (MODEL, Some("fixture-endpoint/login-b/model")),
        ("other-model", Some(ORIGIN)),
    ] {
        let wire = request(model, h, &[], origin, &options()).unwrap().body;
        for s in [PRIVATE, SIGNATURE, REDACTED, ORIGIN, "msg_fixture"] {
            assert!(!wire.to_string().contains(s));
        }
        assert_eq!(wire["messages"][1]["content"][1]["id"], "id_a");
    }
    let edited = done.reply.message().clone().with_content("rewrite");
    let h = [
        (&u, None),
        (&edited, done.replay.as_ref()),
        (&a, None),
        (&b, None),
    ];
    assert!(request(MODEL, h, &[], Some(ORIGIN), &options()).is_err());
    assert!(complete(&multi(), None).is_err());
}

#[test]
fn every_eof_or_cancel_boundary_suppresses_tool_calls_and_replay() {
    let frames = multi();
    for n in 0..=frames.len() {
        let mut a = fixture(NullHandler, MODEL, Some(ORIGIN));
        batch(&mut a, &frames[..n]).unwrap();
        let done = a.finish(true).unwrap();
        assert!(done.replay.is_none());
        assert!(done.reply.message().tool_calls.is_none());
        if n < frames.len() {
            assert!(complete(&frames[..n], Some(ORIGIN)).is_err());
        }
    }
}

#[test]
fn malformed_streams_are_not_dispatchable_even_if_ingest_error_is_ignored() {
    let changed = |old: Value, new: Value| {
        let mut v = multi();
        let i = v.iter().position(|val| *val == old).unwrap();
        v[i] = new;
        v
    };
    for frames in [
        changed(close(4), close(10)),
        changed(fragment(4, "b\"}"), fragment(4, "not-closed")),
        changed(
            open(4, call("id_b", "read_file")),
            open(4, call("id_a", "read_file")),
        ),
        changed(
            open(4, call("id_b", "read_file")),
            open(3, call("id_b", "read_file")),
        ),
        changed(close(0), json!({"type":"ping"})),
        changed(terminal("tool_use"), terminal("end_turn")),
        changed(terminal("tool_use"), terminal("max_tokens")),
        changed(terminal("tool_use"), terminal("pause_turn")),
        changed(
            delta(0, json!({"type":"signature_delta","signature":SIGNATURE})),
            json!({"type":"ping"}),
        ),
        vec![
            start(),
            open(0, call("c", "f")),
            fragment(0, "[1]"),
            close(0),
            terminal("tool_use"),
            stop(),
        ],
        vec![
            start(),
            open(0, text_block("x")),
            close(0),
            terminal("tool_use"),
            stop(),
        ],
        vec![
            start(),
            open(0, call("c", "f")),
            close(0),
            fragment(0, "{}"),
            terminal("tool_use"),
            stop(),
        ],
    ] {
        let mut a = fixture(NullHandler, MODEL, Some(ORIGIN));
        let _ = batch(&mut a, &frames);
        assert!(a.finish(false).is_err());
    }
}

#[test]
fn server_errors_redact_upstream_details_and_never_dispatch() {
    for (kind, code) in [
        ("authentication_error", "invalid_api_key"),
        ("rate_limit_error", "rate_limit_error"),
        ("fixture-echoed-secret", "api_error"),
    ] {
        let mut a = fixture(NullHandler, MODEL, Some(ORIGIN));
        let v = multi();
        batch(&mut a, &v[..v.len() - 2]).unwrap();
        let err = event(
            &mut a,
            &json!({"type":"error","error":{"type":kind,"message":"fixture-echoed-secret"}}),
        )
        .unwrap_err();
        assert!(
            matches!(err,LlmError::Api{code:Some(c),message} if c==code&&!message.contains("fixture-echoed-secret"))
        );
        assert!(a.finish(false).is_err());
    }
}

#[test]
fn incomplete_stop_reports_usage_and_refusal_never_dispatches() {
    let v = multi();
    for (why, code) in [
        ("max_tokens", "max_output_tokens"),
        ("refusal", "content_filter"),
        ("model_context_window_exceeded", "context_length_exceeded"),
    ] {
        let observations = Arc::new(Mutex::new(Signals::default()));
        let mut a = fixture(Sink(Arc::clone(&observations)), MODEL, Some(ORIGIN));
        batch(&mut a, &v[..v.len() - 2]).unwrap();
        batch(&mut a, &[terminal(why), stop()]).unwrap();
        assert!(a.finish(false).is_err());
        assert_eq!(
            observations.lock().unwrap().incomplete[0],
            json!({"incomplete_details":{"reason":code},"usage":{"input_tokens":15,"output_tokens":9,"total_tokens":24,"input_tokens_details":{"cached_tokens":3}}})
        );
    }
}

#[test]
fn incomplete_or_unmatched_history_is_rejected_before_request() {
    let d = complete(&multi(), Some(ORIGIN)).unwrap();
    let u = Message::user("inspect");
    let wrong = Message::tool_result("other", "bad");
    let a = Message::tool_result("id_a", "a");
    let b = Message::tool_result("id_b", "b");
    let m = d.reply.message();
    for h in [
        vec![&u, &wrong],
        vec![&u, m, &a],
        vec![&u, m, &a, &u, &b],
        vec![&u, m, &a, &a],
        vec![&u, m, &a, &b, m, &a, &b],
    ] {
        assert!(request(
            MODEL,
            h.into_iter().map(|m| (m, None)),
            &[],
            Some(ORIGIN),
            &options()
        )
        .is_err());
    }
}

#[test]
fn sse_multiline_dispatch_requires_blank_line_and_consistent_event_name() {
    let mut a = fixture(NullHandler, MODEL, Some(ORIGIN));
    for line in [": heartbeat","", "event: message_start","data: {\"type\":\"message_start\",",
      "data: \"message\":{\"id\":\"fixture\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}","\r"]
    {assert!(!a.ingest(line).unwrap());}
    batch(
        &mut a,
        &[
            open(0, call("empty_call", "noop")),
            close(0),
            terminal("tool_use"),
        ],
    )
    .unwrap();
    a.ingest("event: message_stop").unwrap();
    a.ingest("data: {\"type\":\"message_stop\"}").unwrap();
    assert!(a.finish(false).is_err());
    let mut a = fixture(NullHandler, MODEL, Some(ORIGIN));
    a.ingest("event: ping").unwrap();
    a.ingest("data: {\"type\":\"message_stop\"}").unwrap();
    assert!(a.ingest("").is_err());
}

#[test]
fn sse_event_budget_counts_utf8_and_separators_and_resets_after_dispatch() {
    let mut a = fixture(NullHandler, MODEL, Some(ORIGIN));
    // JSON permits whitespace between the opening brace and the first key.
    a.ingest("data: {").unwrap();
    let rest = r#""type":"ping","note":"魚"}"#;
    let padding = MAX_EVENT_DATA_BYTES - a.data.len() - rest.len() - 1;
    let line = format!("data: {}{rest}", " ".repeat(padding));
    assert!(!a.ingest(&line).unwrap());
    assert_eq!(a.data.len(), MAX_EVENT_DATA_BYTES);
    assert!(!a.ingest("").unwrap());
    assert!(a.data.is_empty());
    assert!(!a.ingest(r#"data: {"type":"ping"}"#).unwrap());
    assert!(!a.ingest("").unwrap());
}

#[test]
fn sse_event_budget_rejects_before_appending_and_poisons_the_frame() {
    let mut a = fixture(NullHandler, MODEL, Some(ORIGIN));
    let remaining = "魚".len();
    a.data = " ".repeat(MAX_EVENT_DATA_BYTES - remaining);
    let error = a.ingest("data: 魚").unwrap_err();
    assert!(
        matches!(error, LlmError::Stream(ref reason) if reason == "Invalid Anthropic Messages stream: event data exceeds size limit")
    );
    assert_eq!(a.data.len(), MAX_EVENT_DATA_BYTES - remaining);
    assert!(a.failed);
    assert!(a.ingest("").is_err());
}

#[test]
fn dropping_open_thinking_clears_indicator_and_does_not_print_bytes() {
    let signals = Arc::new(Mutex::new(Signals::default()));
    {
        let mut a = fixture(Sink(Arc::clone(&signals)), MODEL, Some(ORIGIN));
        batch(&mut a, &multi()[..3]).unwrap();
    }
    let signals = signals.lock().unwrap();
    assert_eq!(signals.thinking, [true, false]);
    assert!(signals.text.is_empty());
    drop(signals);
}

#[test]
fn mutated_request_context_cannot_replay_native_thinking() {
    let completed = complete(&multi(), Some(ORIGIN)).unwrap();
    let original = Message::user("inspect");
    let altered = Message::user("different prompt");
    let system = Message::system("late changed system");
    let tool =
        ToolSpec::function("extra".into(), "changed".into(), json!({"type":"object"})).unwrap();
    let m = completed.reply.message();
    let replay = completed.replay.as_ref();
    let a = Message::tool_result("id_a", "a");
    let b = Message::tool_result("id_b", "b");
    let changed_prompt = [(&altered, None), (m, replay), (&a, None), (&b, None)];
    let original_history = [(&original, None), (m, replay), (&a, None), (&b, None)];
    let changed_system = [
        (&original, None),
        (m, replay),
        (&a, None),
        (&b, None),
        (&system, None),
    ];
    assert!(request(MODEL, original_history, &[], Some(ORIGIN), &options()).is_ok());
    assert!(request(MODEL, changed_prompt, &[], Some(ORIGIN), &options()).is_err());
    assert!(request(MODEL, changed_system, &[], Some(ORIGIN), &options()).is_err());
    assert!(request(MODEL, original_history, &[tool], Some(ORIGIN), &options()).is_err());
}

#[test]
fn real_partial_json_at_token_cutoff_preserves_session_billing_without_calls() {
    let seen = Arc::new(Mutex::new(Signals::default()));
    let mut a = fixture(Sink(Arc::clone(&seen)), MODEL, Some(ORIGIN));
    batch(
        &mut a,
        &[
            start(),
            open(0, call("id", "read_file")),
            fragment(0, "{\"path\":\"half"),
            close(0),
            terminal("max_tokens"),
            stop(),
        ],
    )
    .unwrap();
    assert!(
        matches!(a.finish(false),Err(LlmError::Api{code:Some(c),..}) if c=="max_output_tokens")
    );
    let seen = seen.lock().unwrap();
    let wire = &seen.incomplete[0]["usage"];
    let u = crate::client::sse_handler::response_usage(wire)
        .expect("session billing consumer must see this usage");
    assert_eq!(
        (
            u.prompt_tokens,
            u.completion_tokens,
            u.total_tokens,
            u.cached_prompt_tokens
        ),
        (15, 9, 24, 3)
    );
    drop(seen);
    // A tool_use stop, on the other hand, may never turn an unfinished value into {}.
    assert!(complete(
        &[
            start(),
            open(0, call("id", "read_file")),
            fragment(0, "{\"path\":"),
            close(0),
            terminal("tool_use"),
            stop()
        ],
        Some(ORIGIN)
    )
    .is_err());
}

#[test]
fn incomplete_usage_with_only_output_leaves_total_and_input_absent() {
    let seen = Arc::new(Mutex::new(Signals::default()));
    let mut a = fixture(Sink(Arc::clone(&seen)), MODEL, Some(ORIGIN));
    let mut first = start();
    first["message"]["usage"] = Value::Null;
    batch(&mut a, &[first, terminal("max_tokens"), stop()]).unwrap();
    assert!(a.finish(false).is_err());
    let seen = seen.lock().unwrap();
    let wire = &seen.incomplete[0]["usage"];
    assert_eq!(wire["output_tokens"], 9);
    assert!(wire.get("total_tokens").is_none() && wire.get("input_tokens").is_none());
    assert!(crate::client::sse_handler::response_usage(wire).is_none());
    drop(seen);
}

#[test]
fn complete_text_at_token_cap_reports_totals_to_the_session_usage_parser() {
    let obs = Arc::new(Mutex::new(Signals::default()));
    let mut a = fixture(Sink(Arc::clone(&obs)), MODEL, Some(ORIGIN));
    batch(
        &mut a,
        &[
            start(),
            open(0, text_block("cut")),
            close(0),
            terminal("max_tokens"),
            stop(),
        ],
    )
    .unwrap();
    assert!(a.finish(false).is_err());
    let obs = obs.lock().unwrap();
    let u = crate::client::sse_handler::response_usage(&obs.incomplete[0]["usage"]).unwrap();
    assert_eq!(
        (
            u.prompt_tokens,
            u.completion_tokens,
            u.total_tokens,
            u.cached_prompt_tokens
        ),
        (15, 9, 24, 3)
    );
    drop(obs);
}

#[test]
fn active_native_tool_loop_requires_one_unchanged_thinking_configuration() {
    let ask = Message::user("inspect");
    let a = Message::tool_result("id_a", "a");
    let b = Message::tool_result("id_b", "b");
    let extra = Message::user("Please summarize the results");
    let modes = [0u8, 1, 2, 3];
    let setting = |i| match i {
        0 => None,
        1 => Some(Thinking::Adaptive),
        2 => Some(Thinking::Budget(1024)),
        _ => Some(Thinking::Budget(1500)),
    };
    for original in modes {
        let opts = Options {
            thinking: setting(original),
            ..options()
        };
        let first = request(MODEL, [(&ask, None)], &[], Some(ORIGIN), &opts).unwrap();
        let mut acc = Accumulator::new(NullHandler, &first);
        batch(&mut acc, &multi()).unwrap();
        let d = acc.finish(false).unwrap();
        let round = [
            (&ask, None),
            (d.reply.message(), d.replay.as_ref()),
            (&a, None),
            (&b, None),
            (&extra, None),
        ];
        for next in modes {
            let opts = Options {
                thinking: setting(next),
                ..options()
            };
            let wire = request(MODEL, round, &[], Some(ORIGIN), &opts);
            assert_eq!(wire.is_ok(), original == next);
            if original != next {
                assert!(matches!(wire, Err(LlmError::Other(_))));
            }
        }
        let continuation = request(MODEL, round, &[], Some(ORIGIN), &opts).unwrap();
        let mut acc = Accumulator::new(NullHandler, &continuation);
        batch(
            &mut acc,
            &[
                start(),
                open(0, text_block("final")),
                close(0),
                terminal("end_turn"),
                stop(),
            ],
        )
        .unwrap();
        let final_reply = acc.finish(false).unwrap();
        let follow = Message::user("Next question");
        let h = [
            (&ask, None),
            (d.reply.message(), d.replay.as_ref()),
            (&a, None),
            (&b, None),
            (&extra, None),
            (final_reply.reply.message(), final_reply.replay.as_ref()),
            (&follow, None),
        ];
        for next in modes {
            let wire = request(
                MODEL,
                h,
                &[],
                Some(ORIGIN),
                &Options {
                    thinking: setting(next),
                    ..options()
                },
            )
            .unwrap();
            assert_eq!(
                wire.body["messages"][1]["content"][0]["signature"],
                SIGNATURE
            );
        }
    }
}

#[test]
fn missing_origin_for_tools_or_thinking_is_nonretryable() {
    let ask = Message::user("inspect");
    let tool =
        ToolSpec::function("read_file".into(), "Read".into(), json!({"type":"object"})).unwrap();
    for origin in [None, Some(" ")] {
        assert!(matches!(
            request(
                MODEL,
                [(&ask, None)],
                std::slice::from_ref(&tool),
                origin,
                &options()
            ),
            Err(LlmError::Other(_))
        ));
        assert!(matches!(
            request(
                MODEL,
                [(&ask, None)],
                &[],
                origin,
                &Options {
                    thinking: Some(Thinking::Adaptive),
                    ..options()
                }
            ),
            Err(LlmError::Other(_))
        ));
    }
    // Even if a server emits an unsolicited signed call for a text-only
    // unbound request, it is a local binding error, not a retryable stream.
    assert!(matches!(complete(&multi(), None), Err(LlmError::Other(_))));
}

#[test]
fn explicit_disabled_is_distinct_from_provider_default_during_a_tool_loop() {
    let user = Message::user("inspect");
    let off = Options {
        thinking: Some(Thinking::Disabled),
        ..options()
    };
    let original = request(MODEL, [(&user, None)], &[], Some(ORIGIN), &off).unwrap();
    assert_eq!(original.body["thinking"], json!({"type":"disabled"}));
    let mut acc = Accumulator::new(NullHandler, &original);
    batch(
        &mut acc,
        &[
            start(),
            open(0, call("id", "noop")),
            close(0),
            terminal("tool_use"),
            stop(),
        ],
    )
    .unwrap();
    let d = acc.finish(false).unwrap();
    let result = Message::tool_result("id", "ok");
    let round = [
        (&user, None),
        (d.reply.message(), d.replay.as_ref()),
        (&result, None),
    ];
    assert!(request(MODEL, round, &[], Some(ORIGIN), &off).is_ok());
    assert!(request(MODEL, round, &[], Some(ORIGIN), &options()).is_err());
}

#[test]
fn empty_native_completion_allows_only_a_genuinely_new_user_turn() {
    let u = Message::user("inspect");
    let a = Message::tool_result("id_a", "a");
    let b = Message::tool_result("id_b", "b");
    let d = complete(&multi(), Some(ORIGIN)).unwrap();
    let history = [
        (&u, None),
        (d.reply.message(), d.replay.as_ref()),
        (&a, None),
        (&b, None),
    ];
    let req = request(MODEL, history, &[], Some(ORIGIN), &options()).unwrap();
    let mut acc = Accumulator::new(NullHandler, &req);
    batch(&mut acc, &[start(), terminal("end_turn"), stop()]).unwrap();
    let empty = acc.finish(false).unwrap();
    let follow = Message::user("new question");
    let next = Options {
        thinking: Some(Thinking::Adaptive),
        ..options()
    };
    let build = |m, r| {
        request(
            MODEL,
            [
                history[0],
                history[1],
                history[2],
                history[3],
                (m, r),
                (&follow, None),
            ],
            &[],
            Some(ORIGIN),
            &next,
        )
    };
    let valid = build(empty.reply.message(), empty.replay.as_ref())
        .expect("true empty terminal closes the tool round");
    assert_eq!(
        valid.body["messages"][2]["content"][1]["type"],
        "tool_result"
    );
    assert_eq!(
        valid.body["messages"][3],
        json!({"role":"user","content":[{"type":"text","text":"new question","cache_control":{"type":"ephemeral"}}]})
    );
    assert!(request(
        MODEL,
        [
            history[0],
            history[1],
            history[2],
            history[3],
            (empty.reply.message(), empty.replay.as_ref())
        ],
        &[],
        Some(ORIGIN),
        &options()
    )
    .is_err());
    let placeholder =
        Message::assistant("").with_response_id(empty.reply.message().response_id.clone());
    assert!(build(&placeholder, None).is_err());
    // Neither a copied generic ID, a cancelled response nor a foreign native
    // end can act as the closure receipt for this login.
    assert!(build(&placeholder, empty.replay.as_ref()).is_err());
    let cancelled = Accumulator::new(NullHandler, &req).finish(true).unwrap();
    assert!(build(cancelled.reply.message(), cancelled.replay.as_ref()).is_err());
    let foreign = complete(
        &[start(), terminal("end_turn"), stop()],
        Some("different-login"),
    )
    .unwrap();
    assert!(build(foreign.reply.message(), foreign.replay.as_ref()).is_err());
    let wrong_history = complete(&[start(), terminal("end_turn"), stop()], Some(ORIGIN)).unwrap();
    assert!(build(wrong_history.reply.message(), wrong_history.replay.as_ref()).is_err());
}

#[test]
fn empty_completion_receipt_round_trips_without_private_content() {
    let u = Message::user("inspect");
    let a = Message::tool_result("id_a", "a");
    let b = Message::tool_result("id_b", "b");
    let d = complete(&multi(), Some(ORIGIN)).unwrap();
    let h = [
        (&u, None),
        (d.reply.message(), d.replay.as_ref()),
        (&a, None),
        (&b, None),
    ];
    let req = request(MODEL, h, &[], Some(ORIGIN), &options()).unwrap();
    let mut acc = Accumulator::new(NullHandler, &req);
    batch(&mut acc, &[start(), terminal("end_turn"), stop()]).unwrap();
    let empty = acc.finish(false).unwrap();
    let serialized =
        serde_json::to_string(&empty.replay.as_ref().unwrap().empty_end().unwrap()).unwrap();
    for secret in ["inspect", "read_file", PRIVATE, SIGNATURE, REDACTED] {
        assert!(!serialized.contains(secret));
    }
    let receipt: EmptyEnd = serde_json::from_str(&serialized).unwrap();
    let recovered = receipt.replay();
    let next = Message::user("new user turn");
    // Once the round has completed, ordinary restart may shed opaque bytes.
    // Receipt matching uses the portable history and never reinvents them.
    let r = request(
        MODEL,
        [
            (&u, None),
            (d.reply.message(), None),
            (&a, None),
            (&b, None),
            (empty.reply.message(), Some(&recovered)),
            (&next, None),
        ],
        &[],
        Some(ORIGIN),
        &Options {
            thinking: Some(Thinking::Adaptive),
            ..options()
        },
    )
    .unwrap();
    assert!(!r.body.to_string().contains(SIGNATURE));
    assert_eq!(r.body["messages"][3]["content"][0]["text"], "new user turn");
}

#[test]
fn prompt_cache_breakpoints_preserve_prefix_and_skip_thinking() {
    let tool = ToolSpec::function(
        "read_file".into(),
        "Read".into(),
        json!({"type":"object","properties":{"path":{"type":"string","description":"File path"}},"required":["path"]}),
    )
    .unwrap();
    let ephemeral = json!({"type":"ephemeral"});
    let sys = Message::system("stable policy");
    let ask = Message::user("inspect");
    let first = request(
        MODEL,
        [(&sys, None), (&ask, None)],
        std::slice::from_ref(&tool),
        Some(ORIGIN),
        &options(),
    )
    .unwrap();
    assert_eq!(first.body["tools"][0]["cache_control"], ephemeral);
    assert_eq!(first.body["system"][0]["cache_control"], ephemeral);
    assert_eq!(
        first.body["messages"][0]["content"][0]["cache_control"],
        ephemeral
    );

    let mut acc = Accumulator::new(NullHandler, &first);
    batch(&mut acc, &multi()).unwrap();
    let reply = acc.finish(false).unwrap();
    let a = Message::tool_result("id_a", "a");
    let b = Message::tool_result("id_b", "b");
    let second = request(
        MODEL,
        [
            (&sys, None),
            (&ask, None),
            (reply.reply.message(), reply.replay.as_ref()),
            (&a, None),
            (&b, None),
        ],
        std::slice::from_ref(&tool),
        Some(ORIGIN),
        &options(),
    )
    .unwrap();
    assert!(second.body["messages"][0]["content"][0]
        .get("cache_control")
        .is_none());
    for block in second.body["messages"][1]["content"].as_array().unwrap() {
        assert!(block.get("cache_control").is_none());
    }
    assert_eq!(
        second.body["messages"][2]["content"][1]["cache_control"],
        ephemeral
    );
}
