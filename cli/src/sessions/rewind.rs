//! Rewind points are log positions, not timestamps or display labels. The log
//! retains the pre-compaction messages as well as the replacement; never offer
//! a synthetic summary or a non-human input, or split a recorded call/output
//! pair. A call that lost its output is repaired by the normal resume path.
use std::path::Path;

use anyhow::{ensure, Result};
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::transcript::{self, Record};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    record: usize,
    timestamp: u64,
    pub(crate) number: usize,
    pub(crate) label: String,
}

// Avoid decoding a huge transcript synchronously in the interactive loop.
// An unavailable rewind never prevents ordinary resume, viewing, or /fork.
const MAX_LOG_BYTES: u64 = 32 * 1024 * 1024;

fn read(cwd: &Path, id: &str) -> Result<Vec<Record>> {
    let path = transcript::session_file_path(cwd, id);
    ensure!(
        path.metadata()?.len() <= MAX_LOG_BYTES,
        "Transcript too large to rewind"
    );
    transcript::read_records(&path)
}

pub(crate) fn list(cwd: &Path, id: &str) -> Result<Vec<Point>> {
    Ok(points(&read(cwd, id)?))
}

fn points(history: &[Record]) -> Vec<Point> {
    transcript::rewind_prompt_positions(history)
        .into_iter()
        .filter_map(|(record, number)| {
            let Record::Message { ts, message } = &history[record] else {
                return None;
            };
            let text = message.content.as_deref().unwrap_or("");
            let label = if !text.trim().is_empty() {
                transcript::one_line(text)
            } else if !message.attachments.is_empty() {
                "[attached file]".to_string()
            } else {
                return None;
            };
            Some(Point {
                record,
                timestamp: *ts,
                number,
                label,
            })
        })
        .collect()
}

/// Keep records strictly before the selected input, including only earlier
/// compactions. The newly open composer lets the user choose the alternative
/// prompt; neither the selected input nor anything after it is submitted.
pub(crate) fn fork_before(
    store: &SessionStore,
    cwd: &Path,
    source: &str,
    point: &Point,
) -> Result<String> {
    let cwd = std::path::absolute(cwd)?;
    let mut history = read(&cwd, source)?;
    ensure!(
        points(&history).contains(point),
        "Prompt is no longer available"
    );
    history.truncate(point.record);
    super::fork_records(store, &cwd, source, history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::fixture::{calls, compaction, message, result, seed};
    use sakanacode_core::transcript::session_file_path;

    #[test]
    fn picks_only_real_inputs_at_coherent_tool_boundaries() {
        let (cwd, id) = seed("rewind_inputs", &[
            message("user", "same"), calls("checking", "c1", "read_file", "{}"),
            message("user", "steered in the middle"), result("c1", None, "read"),
            r#"{"type":"message","ts":1,"role":"user","author":"worker","content":"not a prompt"}"#.into(),
            compaction("synthetic checkpoint"), message("user", "same"),
        ]);
        let choices = list(&cwd, &id).unwrap();
        assert_eq!(
            choices
                .iter()
                .map(|p| (p.number, p.label.as_str()))
                .collect::<Vec<_>>(),
            [(1, "same"), (3, "same")]
        );
        assert_ne!(choices[0], choices[1]);
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn rewind_after_a_crash_keeps_the_unknown_outcome_without_retrying() {
        let (cwd, id) = seed(
            "rewind_recovered",
            &[
                message("user", "original prompt"),
                calls("interrupted", "lost", "read_file", "{}"),
                message("user", "prompt after resume"),
                message("assistant", "reply after resume"),
            ],
        );
        let choices = list(&cwd, &id).unwrap();
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[1].label, "prompt after resume");
        let store = SessionStore::open(&cwd.join("index.sqlite")).unwrap();
        store.backfill(&cwd).unwrap();
        let source = session_file_path(&cwd, &id);
        let original = std::fs::read(&source).unwrap();
        let fork = fork_before(&store, &cwd, &id, &choices[1]).unwrap();
        let copied = transcript::read_records(&session_file_path(&cwd, &fork)).unwrap();
        let rebuilt = sakanacode_core::session::rebuild(copied);
        assert_eq!(rebuilt.len(), 3);
        assert_eq!(rebuilt[0].content.as_deref(), Some("original prompt"));
        assert_eq!(rebuilt[2].tool_call_id.as_deref(), Some("lost"));
        let result: serde_json::Value =
            serde_json::from_str(rebuilt[2].content.as_deref().unwrap()).unwrap();
        assert_eq!(result["error"]["execution_status"], "unknown");
        assert_eq!(std::fs::read(&source).unwrap(), original);
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn rewind_waits_for_raw_tool_outputs_without_trusting_typed_overrides() {
        let mut empty: serde_json::Value =
            serde_json::from_str(&compaction("ignored empty replacement")).unwrap();
        empty["replacement"] = serde_json::json!([]);
        let (cwd, id) = seed(
            "rewind_raw_calls",
            &[
                message("user", "before tools"),
                r#"{"type":"message","ts":1,"role":"assistant","response_items":[{"type":"function_call","call_id":"raw","name":"read_file","arguments":"{}"}]}"#.into(),
                empty.to_string(),
                message("user", "not while the call is open"),
                r#"{"type":"message","ts":1,"role":"tool","tool_call_id":"wrong","response_items":[{"type":"function_call_output","call_id":"raw","output":"done"}]}"#.into(),
                message("user", "after the recorded result"),
            ],
        );
        let choices = list(&cwd, &id).unwrap();
        assert_eq!(
            choices
                .iter()
                .map(|p| (p.record, p.number, p.label.as_str()))
                .collect::<Vec<_>>(),
            [(0, 1, "before tools"), (5, 3, "after the recorded result")]
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn rewind_uses_the_tool_calls_kept_by_each_compaction() {
        let mut kept: serde_json::Value = serde_json::from_str(&compaction("replacement")).unwrap();
        kept["replacement"] = serde_json::json!([
            {"role":"user","content":"not a selectable prompt"},
            {"role":"assistant", "response_items":[
                {"type":"function_call","call_id":"retained","name":"read_file","arguments":"{}"}
            ]}
        ]);
        let (cwd, id) = seed(
            "rewind_compaction_tools",
            &[
                message("user", "before compaction"),
                calls("orphaned", "old", "read_file", "{}"),
                message("user", "after orphaned call"),
                kept.to_string(),
                message("user", "inside retained tool pair"),
                result("retained", None, "recorded"),
                message("user", "after recorded output"),
            ],
        );
        let choices = list(&cwd, &id).unwrap();
        assert_eq!(
            choices
                .iter()
                .map(|p| (p.record, p.number))
                .collect::<Vec<_>>(),
            [(0, 1), (2, 2), (6, 4)]
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn rewind_skips_marked_continuations_but_keeps_unmarked_prompts() {
        let (cwd, id) = seed(
            "rewind_origin",
            &[
                message("user", "keep going"),
                r#"{"type":"message","ts":1,"role":"user","content":"keep going","input_origin":{"by":"middleware","module_id":"@test/auto"}}"#.into(),
                message("user", "keep going"),
            ],
        );
        let choices = list(&cwd, &id).unwrap();
        assert_eq!(
            choices
                .iter()
                .map(|p| (p.record, p.number, p.label.as_str()))
                .collect::<Vec<_>>(),
            [(0, 1, "keep going"), (2, 2, "keep going")]
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn rewind_excludes_the_selected_turn_and_never_restores_project_files() {
        let (cwd, id) = seed(
            "rewind_prefix",
            &[
                message("system", "root"),
                message("user", "first"),
                message("assistant", "kept"),
                compaction("earlier compaction"),
                message("user", "retry from here"),
                message("assistant", "discarded reply"),
                compaction("later compaction"),
            ],
        );
        let visible_file = cwd.join("user-edit.txt");
        std::fs::write(&visible_file, "independent edit").unwrap();
        let source = session_file_path(&cwd, &id);
        let original = std::fs::read(&source).unwrap();
        let store = SessionStore::open(&cwd.join("index.sqlite")).unwrap();
        store.backfill(&cwd).unwrap();
        let choices = list(&cwd, &id).unwrap();
        let fork = fork_before(&store, &cwd, &id, &choices[1]).unwrap();
        let fork_text = std::fs::read_to_string(session_file_path(&cwd, &fork)).unwrap();
        assert!(fork_text.contains("earlier compaction") && fork_text.contains("kept"));
        assert!(
            !fork_text.contains("retry from here")
                && !fork_text.contains("later compaction")
                && !fork_text.contains("discarded reply")
        );
        let fresh = fork_before(&store, &cwd, &id, &choices[0]).unwrap();
        assert_eq!(store.get(&fresh).unwrap().unwrap().turns, 0);
        assert_eq!(std::fs::read(source).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(visible_file).unwrap(),
            "independent edit"
        );
        let _ = std::fs::remove_dir_all(cwd);
    }
}
