//! Two independent owners in the real headless broker. Only the two model
//! peers are synthetic; the test never manufactures a check, verdict receipt,
//! usage record, edit receipt, or user approval for the scheduler.
use super::{FILE, INITIAL, PRIVATE_REQUEST};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

pub(super) const OTHER_FILE: &str = "other.json";
pub(super) const OTHER_INITIAL: &str = "unrelated initial JSON label B_PRIVATE_INPUT\n";
const BAD_A: &str = "needs second pass A_PRIVATE_INVALID\n";
const FIXED_A: &str = "{\"inert_result\":\"A_PRIVATE_FINAL\"}\n";
const FIXED_B: &str = "{\"inert_result\":\"B_PRIVATE_FINAL\"}\n";
const REVIEW_TEXT: &str = "Return the assigned valid object";
const TRANSCRIPT: &str = "LOCAL_REVIEW_TRANSCRIPT_199";

pub(super) fn active(mode: &str) -> bool {
    matches!(mode, "both_pass_unrelated" | "repair_only_owner")
}

pub(super) fn plan(dec: &Value) -> Result<Value> {
    ensure!(
        dec["request"] == PRIVATE_REQUEST && dec["selected_paths"] == json!([OTHER_FILE, FILE]),
        "both selected paths and primary request must reach the coordinator"
    );
    let tasks = [(FILE, "fix-a", "owner_a"), (OTHER_FILE, "fix-b", "owner_b")]
        .map(|(file, id, worker)| json!({"id":id, "worker_name":worker,
            "title":"Repair this file only", "instructions":"Return valid JSON for your owned file only",
            "owned_files":[file],"context_files":[]}));
    Ok(json!({"summary":"Repair two independently owned files",
        "tasks":tasks, "checks":dec["required_check_descriptions"]}))
}

pub(super) fn review(mode: &str, dec: &Value) -> Result<Value> {
    let round = dec["round"].as_u64().context("review round")?;
    let reject = mode == "repair_only_owner" && round == 1;
    ensure!(
        round == 1 || (mode == "repair_only_owner" && round == 2),
        "unexpected reviewer round"
    );
    let checks = dec["check_records"].as_array().context("check records")?;
    ensure!(
        checks.len() == 2 && dec["selected_paths"] == json!([OTHER_FILE, FILE]),
        "both selected files and their complete real check records are required"
    );
    let diff = dec["exact_diff"]
        .as_str()
        .context("exact current private diff")?;
    for (file, added, expected) in [
        (OTHER_FILE, FIXED_B, "passed"),
        (
            FILE,
            if reject { BAD_A } else { FIXED_A },
            if reject { "failed" } else { "passed" },
        ),
    ] {
        let command = format!("builtin:json-syntax {file}");
        let name = format!("JSON syntax: {file}");
        let added = format!("+{}", added.trim_end());
        ensure!(
            checks
                .iter()
                .filter(|r| r["name"] == name
                    && r["command"] == command
                    && r["status"] == expected
                    && r["exit_code"].is_null())
                .count()
                == 1
                && diff.lines().any(|line| line == added),
            "review must inspect each real check and both files' current changes"
        );
    }
    if reject {
        Ok(json!({"approved":false,"summary":TRANSCRIPT,"findings":[
            {"id":"only-A","severity":"blocking","file":FILE,
             "summary":REVIEW_TEXT,"suggestion":"Repair only your own JSON syntax"}]}))
    } else {
        ensure!(
            !diff.contains(BAD_A.trim_end()),
            "post-repair review saw stale diff"
        );
        Ok(
            json!({"approved":true,"summary":"Both current file edits and both checks passed","findings":[]}),
        )
    }
}

pub(super) fn edit(mode: &str, payload: &Value, inner: &Value, directive: &Value) -> Result<Value> {
    let files = inner["selected_private_files"]
        .as_array()
        .context("assigned file list")?;
    ensure!(
        files.len() == 1
            && payload.as_object().is_some_and(|v| v.len() == 7)
            && directive.get("request").is_none()
            && directive["task"]["context_files"] == json!([]),
        "unexpected foreign Worker fields"
    );
    let file = &files[0];
    let name = file["name"].as_str().context("assigned name")?;
    let (owner, other_name, own_input, neighbor_marks) = match name {
        FILE => (
            "owner_a",
            OTHER_FILE,
            INITIAL,
            ["B_PRIVATE_INPUT", "B_PRIVATE_FINAL"],
        ),
        OTHER_FILE => (
            "owner_b",
            FILE,
            OTHER_INITIAL,
            ["A_PRIVATE_FINAL", "A_PRIVATE_INVALID"],
        ),
        _ => anyhow::bail!("foreign Worker got an unassigned file"),
    };
    let wire = payload.to_string();
    ensure!(
        !wire.contains(other_name)
            && !wire.contains(TRANSCRIPT)
            && neighbor_marks.iter().all(|mark| !wire.contains(mark))
            && directive["task"]["worker_name"] == owner
            && directive["task"]["owned_files"] == json!([name])
            && directive["file_scoped_handoffs"] == json!([]),
        "foreign Worker received a neighbor's material or the wrong assignment"
    );
    let round = directive["round"].as_u64().context("Worker round")?;
    let notes = directive["file_scoped_repair_evidence"]
        .as_array()
        .context("repair notes")?;
    let output = match (round, name) {
        (1, FILE | OTHER_FILE) => {
            ensure!(
                file["text"] == own_input
                    && notes.is_empty()
                    && directive["repair_requested"] == false,
                "incorrect first Worker input"
            );
            if name == OTHER_FILE {
                FIXED_B
            } else if mode == "repair_only_owner" {
                BAD_A
            } else {
                FIXED_A
            }
        }
        (2, FILE) if mode == "repair_only_owner" => {
            ensure!(
                file["text"] == BAD_A
                    && directive["repair_requested"] == true
                    && notes.len() == 2
                    && notes.iter().all(|n| n["round"] == 1 && n["file"] == FILE)
                    && notes
                        .iter()
                        .any(|n| n["kind"] == "independent_review" && n["summary"] == REVIEW_TEXT)
                    && notes.iter().any(|n| n["kind"] == "failed_check"
                        && n["summary"]
                            .as_str()
                            .is_some_and(|s| s.contains("JSON syntax"))),
                "owner A needs current failing contents and both separately scoped reasons"
            );
            FIXED_A
        }
        _ => anyhow::bail!("unexpected Worker call: the successful owner must never rerun"),
    };
    Ok(
        json!({"summary":"Repair the assigned file","handoff_note":null,"edits":[{
        "name":name,"file_id":file["file_id"],"version":file["version"],
        "before_sha256":file["sha256"],"text":output}]}),
    )
}
