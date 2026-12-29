//! A native secondary role must not silently miss a verification failure, or
//! see the primary transcript just because a global repair was requested.
//! Keep provenance locally. Only small file-scoped details, shown verbatim
//! in the separate one-use native approval, are eligible for its next call.

use super::{BoardEntry, BoardEntryKind, MessageBoard, NewBoardEntry};
use crate::swarm::{
    BuiltinProjectCheck, CheckRecord, CheckStatus, FindingSeverity, PlannedTask, ReviewFinding,
    ReviewVerdict, SwarmRole,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct ScopeIndex {
    // A seq can be registered only when the scheduler publishes the actual
    // output of an admitted Worker, under the same lock as the board append.
    pub(super) handoffs: HashMap<u64, Vec<String>>,
    repair: Option<RoundEvidence>,
}

struct RoundEvidence {
    round: u32,
    blocking_review_without_file: bool,
    findings: Vec<ReviewFinding>,
    // No raw verifier stdout, test vectors, or full review transcript.
    failed: Vec<(String, String)>,
}

#[derive(Clone, Default, Serialize)]
pub(in crate::swarm) struct ForeignWorkerNotes {
    // Not sent as raw JSON; only the locally checked fields below are sent.
    unscoped_blocker: bool,
    pub(in crate::swarm) failures: Vec<RepairNote>,
    pub(in crate::swarm) handoffs: Vec<HandoffNote>,
}

#[derive(Clone, Serialize)]
pub(in crate::swarm) struct RepairNote {
    round: u32,
    file: String,
    kind: &'static str,
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggestion: Option<String>,
}

#[derive(Clone, Serialize)]
pub(in crate::swarm) struct HandoffNote {
    round: u32,
    from: String,
    shared_files: Vec<String>,
    summary: String,
}

impl ForeignWorkerNotes {
    pub(in crate::swarm) fn require_actionable_repair(
        &self,
        requested: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!requested || (!self.unscoped_blocker && !self.failures.is_empty()),
            "repair evidence cannot be scoped to this secondary Worker's selected files; no new Worker request sent. Provide a file-specific review finding or choose a same-provider run");
        Ok(())
    }
}

/// Only native published evidence and declared owners select recipients.
/// Unknown/global failures are not licensed to wake or bill another provider.
pub(in crate::swarm) fn localized_repair_tasks(
    tasks: &[PlannedTask],
    verdict: &ReviewVerdict,
    failed: &[&CheckRecord],
    recipes: &[BuiltinProjectCheck],
) -> anyhow::Result<HashSet<String>> {
    const NO_SCOPE: &str = "secondary repair blocked: a required failure is not attributable to a selected file and assigned owner; no new Worker request sent";
    let mut owners = HashSet::new();
    let mut enroll = |path: &str| {
        let mut matched = false;
        for task in tasks
            .iter()
            .filter(|t| t.owned_files.iter().any(|f| f == path))
        {
            matched = true;
            owners.insert(task.id.clone());
        }
        anyhow::ensure!(matched, "{NO_SCOPE}");
        anyhow::Ok(())
    };
    let mut any_finding = false;
    for f in verdict
        .findings
        .iter()
        .filter(|f| f.severity == FindingSeverity::Blocking)
    {
        let path = f.file.as_deref().ok_or_else(|| anyhow::anyhow!(NO_SCOPE))?;
        enroll(path)?;
        any_finding = true;
    }
    anyhow::ensure!(verdict.approved || any_finding, "{NO_SCOPE}");
    for record in failed {
        let recipe = recipes
            .iter()
            .find(|r| {
                let item = r.planned();
                record.status == CheckStatus::Failed
                    && item.name == record.name
                    && item.command == record.command
            })
            .ok_or_else(|| anyhow::anyhow!(NO_SCOPE))?;
        if let Some(inputs) = recipe
            .native_input_paths()
            .filter(|inputs| inputs.len() > 1)
        {
            // The primary file labels the recipe; it isn't a diagnosis of
            // which private file failed. Don't retry or disclose to another
            // account without a separately attributed reviewer finding.
            anyhow::ensure!(
                verdict.findings.iter().any(|finding| finding.severity
                    == FindingSeverity::Blocking
                    && finding
                        .file
                        .as_ref()
                        .is_some_and(|file| inputs.contains(file))),
                "{NO_SCOPE}"
            );
        } else {
            enroll(recipe.path())?;
        }
    }
    Ok(owners)
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "host-only secondary disclosure projection"
)]
impl MessageBoard {
    pub(in crate::swarm) fn post_worker_handoff(
        &self,
        draft: NewBoardEntry,
        files: &[String],
    ) -> BoardEntry {
        self.post_with_scope(draft, Some(files), |_| true)
            .expect("unconditional Worker handoff")
    }

    pub(in crate::swarm) fn record_round_scope(
        &self,
        round: u32,
        verdict: &ReviewVerdict,
        failed: &[&CheckRecord],
    ) {
        let findings: Vec<_> = verdict
            .findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::Blocking)
            .cloned()
            .collect();
        let record = RoundEvidence {
            round,
            blocking_review_without_file: (!verdict.approved && findings.is_empty())
                || findings
                    .iter()
                    .any(|f| f.file.as_deref().is_none_or(str::is_empty)),
            findings,
            failed: failed
                .iter()
                .filter(|c| c.status == CheckStatus::Failed)
                .map(|c| (c.name.clone(), c.command.clone()))
                .collect(),
        };
        self.state.lock().unwrap().scope.repair = Some(record);
    }

    pub(in crate::swarm) fn foreign_worker_notes(
        &self,
        task: &PlannedTask,
        round: u32,
        entries: &[BoardEntry],
        recipes: &[BuiltinProjectCheck],
    ) -> ForeignWorkerNotes {
        let visible = |path: &str| {
            task.owned_files
                .iter()
                .chain(&task.context_files)
                .any(|s| s == path)
        };
        let guard = self.state.lock().unwrap();
        let mut result = ForeignWorkerNotes::default();
        if let Some(evidence) = guard
            .scope
            .repair
            .as_ref()
            .filter(|r| r.round.checked_add(1) == Some(round))
        {
            result.unscoped_blocker = evidence.blocking_review_without_file;
            result
                .failures
                .extend(evidence.findings.iter().filter_map(|finding| {
                    let file = finding.file.as_ref().filter(|f| visible(f))?;
                    Some(RepairNote {
                        round: evidence.round,
                        file: file.clone(),
                        kind: "independent_review",
                        summary: finding.summary.clone(),
                        suggestion: finding.suggestion.clone(),
                    })
                }));
            for recipe in recipes.iter().filter(|r| visible(r.path())) {
                let check = recipe.planned();
                if evidence.failed.contains(&(check.name, check.command)) {
                    let text = if let Some(inputs) = recipe.native_input_paths() {
                        if inputs.len() > 1 {
                            // Only the independent file-specific finding
                            // above can legitimately go to this worker.
                            continue;
                        }
                        "The selected file did not pass its approved offline native cases. Recheck the assigned behavior; the command, cases, oracle and output are not disclosed."
                    } else if recipe.javascript_oracle().is_some() {
                        "The pure JavaScript behavior did not pass the enrolled host check. Recheck the function against the assigned task; the private oracle is not disclosed."
                    } else {
                        "The selected file did not pass its required JSON syntax check. Return one syntactically valid JSON value."
                    };
                    result.failures.push(RepairNote {
                        round: evidence.round,
                        file: recipe.path().to_owned(),
                        kind: "failed_check",
                        summary: text.to_owned(),
                        suggestion: None,
                    });
                }
            }
        }
        for entry in entries.iter().filter(|e| {
            e.kind == BoardEntryKind::Handoff
                && e.role == SwarmRole::Worker
                && e.author != task.worker_name
        }) {
            let Some(source_files) = guard.scope.handoffs.get(&entry.seq) else {
                continue;
            };
            // A caller manufacturing WorkerInput cannot substitute a different
            // message under the sequence of a legitimate published handoff.
            let Some(index) = entry
                .seq
                .checked_sub(1)
                .and_then(|i| usize::try_from(i).ok())
            else {
                continue;
            };
            if guard.entries.get(index) != Some(entry) {
                continue;
            }
            let shared_files: Vec<_> = source_files
                .iter()
                .filter(|f| visible(f))
                .cloned()
                .collect();
            if !shared_files.is_empty() {
                result.handoffs.push(HandoffNote {
                    round: entry.round,
                    from: entry.author.clone(),
                    shared_files,
                    summary: "The producing Worker finished its pass on the shared files. Use the current selected file contents for this handoff; other private paths and the source Worker's free-text note are not forwarded.".into(),
                });
            }
        }
        drop(guard);
        result
    }
}

#[cfg(test)]
mod tests;
