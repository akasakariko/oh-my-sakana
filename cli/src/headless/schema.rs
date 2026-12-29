//! The codex `exec` output contract: the JSON Lines item shapes, the turn's
//! token metrics, and the text-mode footer derived from them. Pure data —
//! no IO and no session — so the schema is testable (and reusable by a
//! future batch surface) without running a turn.

use sakanacode_core::protocol::ToolInterruption;
use serde_json::{json, Value};

use crate::web_search::{describe, Search};

/// codex-style item ids: `item_0`, `item_1`, … in emission order.
#[derive(Default)]
pub struct ItemIds(usize);

impl ItemIds {
    pub fn next(&mut self) -> String {
        let id = format!("item_{}", self.0);
        self.0 += 1;
        id
    }
}

/// A non-process tool may finish with neither output nor an exit code.
pub enum CommandPhase<'a> {
    Started,
    Finished {
        output: &'a str,
        exit_code: Option<i32>,
        interruption: Option<ToolInterruption>,
    },
}

/// The display label shared by a command's started/completed items.
pub fn command_label(tool: &str, args: &str) -> String {
    format!("{tool}({})", oneline(args))
}

/// The lifecycle event, not its payload, determines whether the item is done.
pub fn command_execution(id: &str, command: &str, phase: CommandPhase<'_>) -> Value {
    let (output, exit_code, status) = match phase {
        CommandPhase::Started => ("", None, "in_progress"),
        CommandPhase::Finished {
            output,
            exit_code,
            interruption,
        } => {
            // An acknowledged interruption has no process exit code. A
            // successful tool may also return no exit code, so use the host
            // signal rather than guessing from the output or turn status.
            let failed = interruption.is_some() || exit_code.is_some_and(|code| code != 0);
            (
                output,
                exit_code,
                if failed { "failed" } else { "completed" },
            )
        }
    };
    json!({
        "id": id,
        "type": "command_execution",
        "command": command,
        "aggregated_output": output,
        "exit_code": exit_code,
        "status": status,
    })
}

/// A codex `web_search` item, emitted once per search when it settles.
/// `action` is the provider's own, null when it reported none; `query` is
/// its one-line summary, safe to print.
pub fn web_search(id: &str, search: &Search) -> Value {
    let status = if search.failed { "failed" } else { "completed" };
    json!({
        "id": id,
        "type": "web_search",
        "query": describe(search.action.as_ref()).1,
        "action": search.action,
        "status": status,
    })
}

/// A codex `turn.failed` line.
pub fn turn_failed(message: &str) -> Value {
    json!({"type": "turn.failed", "error": {"message": message}})
}

/// The turn's token metrics, from the last `TokenUsage` event.
#[derive(Default)]
pub struct Metrics {
    pub context_tokens: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_input_tokens: u64,
}

impl Metrics {
    /// The codex `turn.completed` line: their usage fields, plus sakanacode's
    /// `context_tokens` as an extra.
    pub fn turn_completed(&self) -> Value {
        json!({
            "type": "turn.completed",
            "usage": {
                "input_tokens": self.total_input_tokens,
                "cached_input_tokens": self.total_cached_input_tokens,
                "output_tokens": self.total_output_tokens,
                "reasoning_output_tokens": 0,
                "context_tokens": self.context_tokens,
            },
        })
    }

    /// The text-mode footer value line under `tokens used`.
    pub fn footer(&self, outcome: &str, secs: f32) -> String {
        format!(
            "in {} (cached {}) · out {} · context {} · {outcome} in {secs:.1}s",
            self.total_input_tokens,
            self.total_cached_input_tokens,
            self.total_output_tokens,
            self.context_tokens
        )
    }
}

/// The word the footer ends with, from the exit code.
pub fn outcome_word(exit_code: i32) -> &'static str {
    match exit_code {
        0 => "complete",
        130 => "interrupted",
        _ => "error",
    }
}

/// Collapse a tool `args` blob to a single diagnostic line, clipped to 120
/// characters (chars, not bytes, so multibyte args don't truncate early).
pub fn oneline(s: &str) -> String {
    const LIMIT: usize = 120;
    let s = s.trim_start();
    let mut out = String::with_capacity(s.len().min(LIMIT));
    let mut count = 0;
    let mut gap = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            gap = !out.is_empty();
            continue;
        }
        // Only materialize a separator once a following word exists.
        if gap && count < LIMIT {
            out.push(' ');
            count += 1;
        }
        if count == LIMIT {
            // Exactly LIMIT is unchanged; this character proves overflow.
            out.pop();
            out.push('…');
            break;
        }
        out.push(ch);
        count += 1;
        gap = false;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_search::Searches;

    #[test]
    fn tool_arg_preview_matches_collapsed_unicode_scalar_boundaries() {
        // Preserve the output contract of the previous full flatten-and-clip.
        fn reference(s: &str) -> String {
            let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
            if flat.chars().count() > 120 {
                flat.chars().take(119).chain(['…']).collect()
            } else {
                flat
            }
        }
        for n in [0, 1, 117, 118, 119, 120, 121, 122] {
            for atom in ["x", "界", "🦀", "e\u{301}"] {
                for end in ["", "  ", "\t界", "\u{3000} 🦀 ", "🦀🦀", "\u{200b}"] {
                    let input = format!(" \n{}{end}", atom.repeat(n));
                    assert_eq!(oneline(&input), reference(&input));
                }
            }
        }
        let large = format!("{}{}", "🐟".repeat(119), "x ".repeat(65536));
        assert_eq!(oneline(&large), format!("{}…", "🐟".repeat(119)));
    }

    /// A settled search says what it looked for and how it ended. One that
    /// failed, or whose provider gave no action, still has its item.
    #[test]
    fn web_search_items_cover_failed_and_actionless_searches() {
        let mut searches = Searches::default();
        let action = json!({"type": "search", "query": "fugu"});
        let done = searches
            .on_event("a", "completed", Some(action.clone()))
            .1
            .expect("the finished item reports the search");
        assert_eq!(
            web_search("item_0", &done),
            json!({
                "id": "item_0",
                "type": "web_search",
                "query": "fugu",
                "action": action,
                "status": "completed",
            })
        );
        searches.on_event("b", "failed", None);
        let item = web_search("item_1", &searches.finish()[0]);
        assert_eq!(item["status"], "failed");
        assert_eq!(item["query"], "");
        assert!(item["action"].is_null());
    }

    /// The JSON lines match the codex `exec` schema a harness expects.
    #[test]
    fn json_lines_speak_the_codex_schema() {
        let mut ids = ItemIds::default();
        // A command's started/completed pair shares one item id.
        let id = ids.next();
        let label = command_label("bash", r#"{"command":"ls"}"#);
        let started = command_execution(&id, &label, CommandPhase::Started);
        assert_eq!(started["id"], "item_0");
        assert_eq!(started["type"], "command_execution");
        assert_eq!(started["status"], "in_progress");
        assert_eq!(started["exit_code"], Value::Null);
        let done = command_execution(
            &id,
            &label,
            CommandPhase::Finished {
                output: "ok",
                exit_code: Some(0),
                interruption: None,
            },
        );
        assert_eq!(done["id"], "item_0");
        assert_eq!(done["status"], "completed");
        let failed = command_execution(
            &ids.next(),
            &command_label("bash", "{}"),
            CommandPhase::Finished {
                output: "boom",
                exit_code: Some(2),
                interruption: None,
            },
        );
        assert_eq!(failed["id"], "item_1");
        assert_eq!(failed["status"], "failed");

        let m = Metrics {
            context_tokens: 1500,
            total_input_tokens: 2500,
            total_output_tokens: 250,
            total_cached_input_tokens: 1000,
        };
        let done = m.turn_completed();
        assert_eq!(done["type"], "turn.completed");
        assert_eq!(done["usage"]["input_tokens"], 2500);
        assert_eq!(done["usage"]["cached_input_tokens"], 1000);
        assert_eq!(done["usage"]["output_tokens"], 250);
        assert_eq!(done["usage"]["context_tokens"], 1500);

        let failed = turn_failed("interrupted");
        assert_eq!(failed["type"], "turn.failed");
        assert_eq!(failed["error"]["message"], "interrupted");
    }

    /// The text footer carries the metrics and the outcome.
    #[test]
    fn the_footer_reads_metrics_and_outcome() {
        let m = Metrics {
            context_tokens: 1500,
            total_input_tokens: 2500,
            total_output_tokens: 250,
            total_cached_input_tokens: 1000,
        };
        assert_eq!(
            m.footer(outcome_word(0), 1.84),
            "in 2500 (cached 1000) · out 250 · context 1500 · complete in 1.8s"
        );
        assert_eq!(outcome_word(130), "interrupted");
        assert_eq!(outcome_word(1), "error");
    }
}
