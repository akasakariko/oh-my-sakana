//! Rewind points are log positions, not timestamps or display labels. The log
//! retains the pre-compaction messages as well as the replacement; never offer
//! a synthetic summary, a middleware continuation, a subagent report, or a
//! point inside an open tool call.
use std::collections::HashSet;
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
    let mut points = Vec::new();
    let mut pending = HashSet::new();
    let mut number = 0;
    for (index, record) in history.iter().enumerate() {
        match record {
            Record::Compaction { replacement, .. } => {
                pending.clear();
                // A compaction supersedes only the model's view after it.
                for message in replacement {
                    if let Some(calls) = &message.tool_calls {
                        pending.extend(calls.iter().map(|c| c.id.as_str()));
                    }
                    if let Some(id) = &message.tool_call_id {
                        pending.remove(id.as_str());
                    }
                }
            }
            Record::Message { ts, message } => {
                if message.is_human_input() {
                    number += 1;
                    let text = message.content.as_deref().unwrap_or("");
                    if pending.is_empty()
                        && (!text.trim().is_empty() || !message.attachments.is_empty())
                    {
                        let label = if text.trim().is_empty() {
                            "[attached file]".to_string()
                        } else {
                            transcript::one_line(text)
                        };
                        points.push(Point {
                            record: index,
                            timestamp: *ts,
                            number,
                            label,
                        });
                    }
                }
                if let Some(calls) = &message.tool_calls {
                    pending.extend(calls.iter().map(|c| c.id.as_str()));
                }
                if let Some(id) = &message.tool_call_id {
                    pending.remove(id.as_str());
                }
            }
            _ => {}
        }
    }
    points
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
