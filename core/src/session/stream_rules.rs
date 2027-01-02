//! Opt-in literal rules for the built-in foreground turn. Neither the rule
//! catalogue nor rejected drafts belong in the model's ordinary history.
mod projection;
#[cfg(test)]
mod settlement_tests;
mod visible;

pub(super) use projection::safe_cancelled_item;

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::{EventEmitter, LiveEventAnnotations, ModelStep, Session};
use crate::client::message::{Message, Reply};
use crate::client::protocol::ToolSpec;
use crate::client::response_tool_scope::ResponseToolScope;
use crate::client::{LlmClient, LlmError};
use crate::project_config::{global_config_path, load_runtime_section};
use crate::protocol::EventMsg;

const MAX_RULES: usize = 16;
const MAX_PATTERN: usize = 256;
const MAX_CORRECTION: usize = 512;
const MAX_NAME: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    enabled: bool,
    rules: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    pattern: String,
    correction: String,
}

// One KMP prefix table per literal. Work is linear in visible bytes times
// the bounded rule count; the cursor never buffers response text.
struct Rule {
    entry: Entry,
    prefix: Vec<usize>,
}

impl Rule {
    fn compile(entry: Entry) -> Result<Self, &'static str> {
        if entry.name.trim().is_empty()
            || entry.name.len() > MAX_NAME
            || !entry
                .name
                .chars()
                .all(|c| c.is_alphanumeric() || " ._-".contains(c))
        {
            return Err("use a 1–64 byte name with letters, numbers, spaces, '.', '_' or '-'");
        }
        if entry.pattern.trim().is_empty() || entry.pattern.len() > MAX_PATTERN {
            return Err("use a nonblank literal pattern of at most 256 UTF-8 bytes");
        }
        if entry.correction.trim().is_empty()
            || entry.correction.len() > MAX_CORRECTION
            || entry.correction.chars().any(char::is_control)
        {
            return Err("use a nonblank single-line correction of at most 512 UTF-8 bytes");
        }
        let bytes = entry.pattern.as_bytes();
        let mut prefix = vec![0; bytes.len()];
        for i in 1..bytes.len() {
            let mut n = prefix[i - 1];
            while n > 0 && bytes[n] != bytes[i] {
                n = prefix[n - 1];
            }
            prefix[i] = n + usize::from(bytes[n] == bytes[i]);
        }
        Ok(Self { entry, prefix })
    }
}

fn configured(path: &Path) -> Result<Option<Arc<[Rule]>>, &'static str> {
    // No usable global configuration means no affirmative opt-in, just as
    // for the other optional runtime sections. Do not echo parser errors:
    // they can contain unrelated user configuration.
    let Ok(raw) = load_runtime_section::<toml::Value>(path, "stream_rules") else {
        log::warn!("Could not read stream-rule configuration; no rules enabled");
        return Ok(None);
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let table = raw
        .as_table()
        .ok_or("expected a [runtime.stream_rules] table")?;
    match table.get("enabled") {
        None | Some(toml::Value::Boolean(false)) => return Ok(None),
        Some(toml::Value::Boolean(true)) => (),
        Some(_) => return Err("enabled must be true or false"),
    }
    let config: Config = raw
        .try_into()
        .map_err(|_| "expected rules with name, pattern and correction")?;
    if !config.enabled || !(1..=MAX_RULES).contains(&config.rules.len()) {
        return Err("configure between 1 and 16 rules");
    }
    let mut rules = Vec::<Rule>::with_capacity(config.rules.len());
    for entry in config.rules {
        if rules.iter().any(|r| r.entry.name == entry.name) {
            return Err("rule names must be unique");
        }
        rules.push(Rule::compile(entry)?);
    }
    Ok(Some(rules.into()))
}

/// Bare mode must not silently add a configured corrective instruction.
pub fn check_bare(path: &Path) -> anyhow::Result<()> {
    let configured = configured(path).map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        configured.is_none(),
        "--bare found enabled stream rules; use normal headless mode to honor them"
    );
    Ok(())
}

pub struct Turn {
    rules: Arc<[Rule]>,
    // A turn can have multiple model steps (tools or explicit steering).
    // Keep the budget across them, but never reinject a spent correction.
    used: bool,
    applied: Option<usize>,
    // Only the native Messages route binds subsequent private replay to the
    // correction itself. Commit this synthetic control only with its answer.
    native_control: Option<Message>,
}

/// What may be returned from one guarded model request after the user
/// cancellation token and the completed protocol evidence were reconciled.
#[derive(Debug, PartialEq, Eq)]
enum AttemptState {
    Validated,
    Interrupted,
    Discard,
}

pub(super) struct Attempt {
    rules: Arc<[Rule]>,
    view: visible::VisibleText,
    hit: Option<usize>,
    stop: CancellationToken,
    text_only: bool,
    action: bool,
    invalid_output: bool,
    complete_calls: Option<bool>,
    tool_scope: ResponseToolScope,
}

impl Attempt {
    fn new(turn: &Turn, stop: CancellationToken) -> Self {
        Self {
            rules: Arc::clone(&turn.rules),
            view: visible::VisibleText::default(),
            hit: None,
            stop,
            text_only: turn.corrected(),
            action: false,
            invalid_output: false,
            complete_calls: None,
            tool_scope: ResponseToolScope::default(),
        }
    }
    pub(super) const fn is_text_only(&self) -> bool {
        self.text_only
    }
    pub(super) fn reset_transport(&mut self) {
        self.view = visible::VisibleText::default();
    }
    pub(super) fn inspect(&mut self, text: &str) -> bool {
        if self.hit.is_some() || self.action {
            return false;
        }
        self.hit = self.view.push(text, &self.rules);
        if self.hit.is_some() {
            self.stop.cancel();
            return false;
        }
        true
    }
    fn settled(&mut self, text: &str) {
        let mut view = visible::VisibleText::default();
        self.hit = view.push(text, &self.rules).or_else(|| view.finish());
    }
    pub(super) fn observe_action(&mut self) {
        if self.text_only {
            self.action = true;
            self.stop.cancel();
        }
    }
    pub(super) fn observe_output(
        &mut self,
        done: &std::collections::BTreeMap<usize, serde_json::Value>,
        envelope: Option<&serde_json::Value>,
        streamed: &str,
        parts: &crate::client::FinalizedResponseParts,
    ) -> Option<String> {
        self.tool_scope = parts.tool_scope().clone();
        self.complete_calls = Some(projection::calls_agree(&self.tool_scope, done, envelope));
        let Ok(fallback) =
            projection::reconcile_terminal(done, envelope, streamed, self.text_only, parts)
        else {
            self.invalid_output = true;
            return None;
        };
        fallback
    }
    fn validate(&mut self, turn: &Turn, result: &Result<Reply, LlmError>) -> Result<(), LlmError> {
        if self.action || self.invalid_output {
            return Err(if self.text_only {
                turn.refusal()
            } else {
                LlmError::Other("Stream rules: stopped; the final public assistant output could not be verified. No local tool was run for this response.".into())
            });
        }
        // A native transport can return cancelled_empty for a real live
        // match. Do not replace the second rule with an empty-answer error.
        if self.hit.is_some() {
            return Ok(());
        }
        if let Ok(reply) = result {
            let message = reply.message();
            if self.text_only {
                turn.check_reply(message)?;
            } else {
                self.settled(message.content.as_deref().unwrap_or_default());
                if self.hit.is_none()
                    && self.complete_calls.is_some_and(|agree| {
                        !agree || !projection::completed_calls(&self.tool_scope, message)
                    })
                {
                    return Err(LlmError::Other("Stream rules: stopped; a local call lacked a matching completed Responses item. No local tool was run for this response.".into()));
                }
            }
        }
        Ok(())
    }

    pub(super) fn observe_kind(&mut self, kind: Option<&str>) {
        if !matches!(kind, Some("reasoning" | "message")) {
            self.observe_action();
        }
    }
}

impl Turn {
    pub fn for_session(session: &Session) -> Result<Option<Self>, LlmError> {
        if session.is_subagent || session.current_turn_synthetic() {
            return Ok(None);
        }
        let Some(path) = global_config_path() else {
            return Ok(None);
        };
        configured(&path)
            .map(|rules| {
                rules.map(|rules| Self {
                    rules,
                    applied: None,
                    used: false,
                    native_control: None,
                })
            })
            .map_err(|error| LlmError::Other(format!("Invalid stream rules: {error}")))
    }

    pub(super) fn begin_step(&mut self) {
        self.applied = None;
        self.native_control = None;
    }

    pub(super) fn take_control(&mut self) -> Option<Message> {
        self.native_control.take()
    }

    fn control(&self, index: usize) -> Message {
        let rule = &self.rules[index].entry;
        Message::stream_rule_correction(format!(
            "Stream rule '{}': {} Respond with text only; do not repeat any tool action.",
            rule.name, rule.correction
        ))
    }

    pub(super) const fn corrected(&self) -> bool {
        self.applied.is_some()
    }

    fn refusal(&self) -> LlmError {
        let name = &self.rules[self.applied.expect("correction in progress")]
            .entry
            .name;
        LlmError::Other(format!("Stream rule '{name}': stopped; the correction did not produce a verified text-only assistant answer. No local tool was run for the correction."))
    }

    fn exhausted(&self, index: usize) -> LlmError {
        LlmError::Other(format!(
            "Stream rule '{}': stopped; the one correction for this turn was already used.",
            self.rules[index].entry.name
        ))
    }

    /// A corrective answer must remain text-only and contain actual visible
    /// source, including after any model.after_response substitution.
    pub(super) fn check_reply(&self, reply: &Message) -> Result<(), LlmError> {
        if self.corrected() {
            if !projection::is_text_answer(reply) {
                return Err(self.refusal());
            }
            let mut view = visible::VisibleText::default();
            if let Some(index) = view
                .push(reply.content.as_deref().unwrap_or_default(), &self.rules)
                .or_else(|| view.finish())
            {
                return Err(self.exhausted(index));
            }
            if !view.has_settled_text() {
                return Err(self.refusal());
            }
        }
        Ok(())
    }

    /// Keep model history equal to the previously checked text for Responses.
    /// Never relabel/copy opaque native reasoning or a signature to do this.
    pub(super) fn settle_reply(
        &self,
        before: &Message,
        after: &mut Message,
        rewritten: bool,
    ) -> Result<(), LlmError> {
        if self.corrected() {
            self.check_reply(after)?;
            if self.native_control.is_some() && rewritten {
                // Model-response rewrites discard the native proof, even if
                // they render the same words. Never present that as signed.
                return Err(self.refusal());
            }
            if !before.response_items.is_empty() || !after.response_items.is_empty() {
                after.response_items.clear(); // ordinary assistant text is authoritative
            }
        } else if !rewritten {
            projection::retain_public_text(after);
        }
        Ok(())
    }

    fn finish_attempt(
        &mut self,
        attempt: &mut Attempt,
        result: &mut Result<Reply, LlmError>,
        cancel: &CancellationToken,
    ) -> Result<AttemptState, LlmError> {
        let valid = if cancel.is_cancelled() {
            Ok(())
        } else {
            attempt.validate(self, result)
        };
        if !cancel.is_cancelled() {
            valid?;
            if let Ok(reply) = result {
                reply.clear_guarded_interruption();
            }
            return Ok(AttemptState::Validated);
        }
        // A real interrupt wins even when the HTTP future just returned a
        // successful terminal. Never expose a corrective reply to middleware.
        if self.corrected() || attempt.hit.is_some() {
            self.begin_step();
            return Ok(AttemptState::Discard);
        }
        if let Ok(reply) = result {
            reply.apply_guarded_interruption();
        }
        Ok(AttemptState::Interrupted)
    }

    pub(super) async fn stream(
        &mut self,
        client: &LlmClient,
        messages: &mut Vec<Message>,
        tools: &[ToolSpec],
        handler: &mut EventEmitter<'_>,
        cancel: &CancellationToken,
    ) -> Result<ModelStep<Reply>, LlmError> {
        loop {
            // A rule interrupts this one HTTP stream, not the user's turn.
            let stop = cancel.child_token();
            handler.rule = Some(Box::new(Attempt::new(self, stop.clone())));
            let mut result = if let Some(index) = self.applied {
                if cancel.is_cancelled() {
                    self.begin_step();
                    handler.rule = None;
                    return Ok(ControlFlow::Break(()));
                }
                let (request, native_schema) = client.clone().for_stream_correction();
                let control = self.control(index);
                messages.push(control);
                // Disabling transport retries must not disable Esc/Ctrl-C:
                // race the entire response future, including a stalled error body.
                let result = tokio::select! {
                    biased;
                    () = stop.cancelled() => Ok(Reply::cancelled_empty()),
                    result = request.stream(messages, if native_schema { tools } else { &[] }, &mut *handler, &stop) => result,
                };
                let control = messages.pop();
                if native_schema {
                    self.native_control = control;
                }
                result
            } else {
                client.stream(messages, tools, &mut *handler, &stop).await
            };
            let mut attempt = handler.rule.take().expect("active stream rule observer");
            match self.finish_attempt(&mut attempt, &mut result, cancel)? {
                AttemptState::Discard => return Ok(ControlFlow::Break(())),
                AttemptState::Interrupted => return result.map(ControlFlow::Continue),
                AttemptState::Validated => (),
            }
            let Some(index) = attempt.hit else {
                let reply = if let Some(corrected) = self.applied {
                    result.map_err(|error| {
                        LlmError::Other(format!(
                        "Stream rule '{}': stopped; its only corrective request failed: {error}",
                        self.rules[corrected].entry.name
                    ))
                    })
                } else {
                    result
                };
                return reply.map(ControlFlow::Continue);
            };
            let session = handler.session;
            if let Ok(reply) = &result {
                if let Some(usage) = reply.usage() {
                    session.record_usage(usage);
                }
            }
            session.live_progress.lock().unwrap().finish();
            let rule = &self.rules[index].entry;
            if self.used {
                return Err(self.exhausted(index));
            }
            self.used = true;
            self.applied = Some(index);
            session.agent_state.emit_with_annotations(handler.id, EventMsg::StreamRetry {
                attempt:1, max_attempts:Some(1),
                message:format!("Stream rule '{}': interrupted this response; retrying once with a text-only correction.", rule.name),
            }, LiveEventAnnotations{stream_rule_retry:true, ..LiveEventAnnotations::default()});
            session
                .live_progress
                .lock()
                .unwrap()
                .begin(handler.id, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str) -> Rule {
        Rule::compile(Entry {
            name: "例1".into(),
            pattern: pattern.into(),
            correction: "直答".into(),
        })
        .unwrap()
    }

    pub(super) fn turn(patterns: &[&str]) -> Turn {
        Turn {
            rules: patterns.iter().map(|p| rule(p)).collect::<Vec<_>>().into(),
            used: false,
            applied: None,
            native_control: None,
        }
    }

    #[test]
    fn literal_matches_across_every_unicode_cut_and_overlapping_prefix() {
        let turn = turn(&["aab😀猫"]);
        let text = "略aaaaab😀猫完";
        for left in text.char_indices().map(|(i, _)| i) {
            for right in text.char_indices().map(|(i, _)| i).filter(|&i| i >= left) {
                let stop = CancellationToken::new();
                let mut attempt = Attempt::new(&turn, stop.clone());
                for chunk in [&text[..left], &text[left..right], &text[right..]] {
                    attempt.inspect(chunk);
                }
                assert!(stop.is_cancelled());
                assert_eq!(attempt.hit, Some(0));
            }
        }
        let mut cursor = Attempt::new(&turn, CancellationToken::new());
        assert!(cursor.inspect("aaaaab😀"));
        cursor.reset_transport(); // a reconnect is not the same visible text stream
        assert!(cursor.inspect("猫"));
        assert!(cursor.inspect("aaB😀猫"));
    }

    #[test]
    fn earliest_end_wins_and_configuration_order_breaks_ties() {
        let competing = turn(&["catapult", "cat", "at"]);
        let mut attempt = Attempt::new(&competing, CancellationToken::new());
        assert!(!attempt.inspect("catapult"));
        assert_eq!(attempt.hit, Some(1));
        let turn = turn(&[".*", "x+y"]);
        let mut attempt = Attempt::new(&turn, CancellationToken::new());
        assert!(attempt.inspect("one xxy and a long line"));
        assert!(!attempt.inspect("x+y"));
    }

    #[test]
    fn config_requires_explicit_opt_in_and_valid_bounded_literals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(configured(&path).unwrap().is_none());
        std::fs::write(
            &path,
            "[runtime.stream_rules]\nenabled=false\nrules='unused'",
        )
        .unwrap();
        assert!(configured(&path).unwrap().is_none());
        assert!(check_bare(&path).is_ok());
        let entry =
            "[[runtime.stream_rules.rules]]\nname='中文'\npattern='呀'\ncorrection='精简'\n";
        let enabled = "[runtime.stream_rules]\nenabled=true\n";
        std::fs::write(&path, format!("{enabled}{entry}")).unwrap();
        assert_eq!(configured(&path).unwrap().unwrap().len(), 1);
        assert!(check_bare(&path).is_err());
        for bad in [
            format!("{entry}{entry}"),
            entry.replace("呀", &"猫".repeat(86)),
            entry.replace("中文", "bad/name"),
            entry.replace("精简", &"x".repeat(513)),
            String::new(),
        ] {
            std::fs::write(&path, format!("{enabled}{bad}")).unwrap();
            assert!(configured(&path).is_err());
        }
    }

    #[test]
    fn a_corrective_rewrite_cannot_restore_a_hit_or_answer_with_invisible_metadata() {
        let mut turn = turn(&["first", "second"]);
        turn.used = true;
        turn.applied = Some(0);
        let clean = Message::assistant("clean reply");
        let mut changed = Message::assistant("se<!--pragma[x]-->cond");
        let err = turn.settle_reply(&clean, &mut changed, true).unwrap_err();
        assert!(err.to_string().contains("already used"));
        for hidden in [
            " \n<!--pragma[x] text -->",
            "<!--pragma[x] first --><!-- pragma[y] second -->\u{3000}",
        ] {
            assert!(turn.check_reply(&Message::assistant(hidden)).is_err());
        }
        for visible in [
            "`<!--pragma[x] example -->`",
            "<!--pragma[x] unclosed",
            "例 <!--pragma[x] first -->",
        ] {
            assert!(turn.check_reply(&Message::assistant(visible)).is_ok());
        }
    }

    #[test]
    fn correction_rejects_hidden_and_rewritten_calls_before_dispatch() {
        let mut turn = turn(&["no"]);
        let raw = Message::assistant("okay").with_response_items([serde_json::json!({
            "type":"function_call", "call_id":"fresh-id", "name":"write_file", "arguments":"{}"
        })]);
        assert!(turn.check_reply(&raw).is_ok());
        turn.used = true;
        turn.applied = Some(0);
        assert!(turn.check_reply(&raw).is_err());
        assert!(turn.check_reply(&Message::assistant("fine")).is_ok());
        turn.begin_step();
        assert!(turn.used && !turn.corrected());
    }
}
