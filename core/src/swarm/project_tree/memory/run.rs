//! Test-only owner integration of the real bounded memory revisions with
//! the existing scheduler. Synthetic admitted bytes and local roles are not
//! source/parent/provider enrollment. No filesystem or export is available.

use super::{MemoryTree, Revision, Snapshot};
use crate::swarm::orchestrator::project_execution::AcceptedIndependentReview;
use crate::swarm::project_tree::{
    file_digest, storage, CheckDeadline, HostVersionIndex, ProjectCheckCancellation,
    ProjectCheckEvidence, ProjectCheckReceipt, ProjectGate, ProjectReview, MAX_REVISIONS,
    MAX_TREE_BYTES,
};
use crate::swarm::{
    BuiltinProjectCheck, CheckRecord, CheckStatus, PlannedCheck, ProjectEdit, ProjectEditReceipt,
    ProjectFile, ProjectSelection,
};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(in crate::swarm) struct PortableRunTree {
    store: MemoryTree,
    checks: Vec<BuiltinProjectCheck>,
}

pub(in crate::swarm) struct PortableObservation {
    snapshot: Snapshot,
    files: Vec<ProjectFile>,
}

impl PortableObservation {
    pub(in crate::swarm) fn files(&self) -> &[ProjectFile] {
        &self.files
    }
}

pub(in crate::swarm) struct PortableCheckJob {
    snapshot: Snapshot,
    recipe: BuiltinProjectCheck,
    deadline: CheckDeadline,
    operation: CancellationToken,
}

pub(in crate::swarm) struct JoinedPortableCheck {
    job: PortableCheckJob,
    record: CheckRecord,
}

// This is deliberately not ReviewedProjectPatch and cannot be exported.
pub(in crate::swarm) struct PortableReviewedEvidence {
    review: ProjectReview,
    checks: Vec<CheckRecord>,
}

// Keep the resident-revision permit implementation behind the one owning
// test-only storage boundary. Observations and jobs themselves remain typed
// and retain the real slots; native disk callers cannot access this trait.
mod sealed {
    pub trait Sealed {}
    impl Sealed for super::PortableRunTree {}
}

pub(in crate::swarm) trait PortableFixtureTree:
    sealed::Sealed + Send + Sync
{
    fn owner(&self) -> &Arc<ProjectGate>;
    fn revision(&self) -> u64;
    fn tree_sha256(&self) -> String;
    fn selected_names(&self) -> Vec<String>;
    fn builtin_checks(&self) -> &[BuiltinProjectCheck];
    fn observe(&self, selected: &[String]) -> Result<PortableObservation>;
    fn accept_edits(
        &mut self,
        observed: PortableObservation,
        edits: Vec<ProjectEdit>,
        cancel: &CancellationToken,
    ) -> Result<ProjectEditReceipt>;
    fn review_input(&self) -> Result<ProjectReview>;
    fn prepare_check(
        &self,
        check: &PlannedCheck,
        cancel: &CancellationToken,
    ) -> Result<PortableCheckJob>;
    fn accept_check(
        &self,
        joined: JoinedPortableCheck,
        cancel: &CancellationToken,
    ) -> Result<ProjectCheckReceipt>;
    fn accept_review(
        &self,
        accepted: AcceptedIndependentReview,
        receipts: Vec<ProjectCheckReceipt>,
        input: &[CheckRecord],
        cancel: &CancellationToken,
    ) -> Result<Option<PortableReviewedEvidence>>;
    fn check_reviewed(&self, evidence: &PortableReviewedEvidence) -> Result<()>;
    fn fixture_texts(&self, path: &str) -> Result<(&str, &str)>;
}

impl PortableFixtureTree for PortableRunTree {
    fn owner(&self) -> &Arc<ProjectGate> {
        self.owner()
    }
    fn revision(&self) -> u64 {
        self.revision()
    }
    fn tree_sha256(&self) -> String {
        self.tree_sha256()
    }
    fn selected_names(&self) -> Vec<String> {
        self.selected_files().map(str::to_owned).collect()
    }
    fn builtin_checks(&self) -> &[BuiltinProjectCheck] {
        self.builtin_checks()
    }
    fn observe(&self, selected: &[String]) -> Result<PortableObservation> {
        self.observe(selected)
    }
    fn accept_edits(
        &mut self,
        observed: PortableObservation,
        edits: Vec<ProjectEdit>,
        cancel: &CancellationToken,
    ) -> Result<ProjectEditReceipt> {
        self.accept_edits(observed, edits, cancel)
    }
    fn review_input(&self) -> Result<ProjectReview> {
        self.review_input()
    }
    fn prepare_check(
        &self,
        check: &PlannedCheck,
        cancel: &CancellationToken,
    ) -> Result<PortableCheckJob> {
        self.prepare_check(check, cancel)
    }
    fn accept_check(
        &self,
        joined: JoinedPortableCheck,
        cancel: &CancellationToken,
    ) -> Result<ProjectCheckReceipt> {
        self.accept_check(joined, cancel)
    }
    fn accept_review(
        &self,
        accepted: AcceptedIndependentReview,
        receipts: Vec<ProjectCheckReceipt>,
        input: &[CheckRecord],
        cancel: &CancellationToken,
    ) -> Result<Option<PortableReviewedEvidence>> {
        self.accept_review(accepted, receipts, input, cancel)
    }
    fn check_reviewed(&self, evidence: &PortableReviewedEvidence) -> Result<()> {
        self.check_reviewed(evidence)
    }
    fn fixture_texts(&self, path: &str) -> Result<(&str, &str)> {
        self.fixture_texts(path)
    }
}

impl PortableRunTree {
    pub(in crate::swarm) fn from_fixture(
        selection: &ProjectSelection,
        inputs: &[(&str, &str, bool)],
    ) -> Result<Self> {
        let checks = selection.builtin_checks().to_vec();
        ensure!(
            !checks.is_empty() && checks.iter().all(BuiltinProjectCheck::is_portable),
            "portable fixture requires selected JSON or pure JS checks only"
        );
        Ok(Self {
            store: MemoryTree::new(selection, inputs)?,
            checks,
        })
    }

    pub(in crate::swarm) fn owner(&self) -> &Arc<ProjectGate> {
        &self.store.owner
    }

    pub(in crate::swarm) fn bind_scheduler_token_ceiling(&self, ceiling: u64) -> Result<()> {
        self.store.owner.bind_scheduler_token_ceiling(ceiling)
    }

    pub(in crate::swarm) fn revision(&self) -> u64 {
        self.store.current.number
    }

    pub(in crate::swarm) fn tree_sha256(&self) -> String {
        self.store.current.digest.clone()
    }

    pub(in crate::swarm) fn selected_files(&self) -> impl Iterator<Item = &str> {
        self.store.current.files.keys().map(String::as_str)
    }

    pub(in crate::swarm) fn builtin_checks(&self) -> &[BuiltinProjectCheck] {
        &self.checks
    }

    fn current_snapshot(&self, snapshot: &Snapshot) -> Result<()> {
        let live = self.store.owner.live()?;
        ensure!(
            Arc::ptr_eq(&self.store.owner, &snapshot.owner)
                && Arc::ptr_eq(&self.store.current, &snapshot.data)
                && live.current.as_ref().is_some_and(
                    |index| index.matches_tree(snapshot.data.number, &snapshot.data.digest)
                ),
            "foreign or stale portable revision"
        );
        drop(live);
        Ok(())
    }

    pub(in crate::swarm) fn observe(&self, selected: &[String]) -> Result<PortableObservation> {
        let snapshot = self.store.snapshot()?;
        ensure!(
            selected.len() <= snapshot.data.files.len(),
            "too many portable worker observations"
        );
        let mut seen = BTreeSet::new();
        let mut files = Vec::with_capacity(selected.len());
        for name in selected {
            ensure!(seen.insert(name), "duplicate portable worker observation");
            let file = snapshot
                .data
                .files
                .get(name)
                .context("unselected portable worker file")?;
            files.push(ProjectFile {
                name: name.clone(),
                file_id: file.id,
                version: file.number,
                sha256: file_digest(file.bytes.as_deref(), file.executable),
                text: file.bytes.clone(),
                executable: file.executable,
                mode_change_allowed: false,
                deletion_allowed: false,
            });
        }
        self.current_snapshot(&snapshot)?;
        Ok(PortableObservation { snapshot, files })
    }

    // Fixture intentionally allows one worker and whole-revision CAS only.
    // It does not claim disk's concurrent disjoint-file acceptance parity.
    pub(in crate::swarm) fn accept_edits(
        &mut self,
        observed: PortableObservation,
        edits: Vec<ProjectEdit>,
        cancel: &CancellationToken,
    ) -> Result<ProjectEditReceipt> {
        self.current_snapshot(&observed.snapshot)?;
        ensure!(
            !cancel.is_cancelled() && edits.len() <= observed.files.len(),
            "portable edit cancelled or outside observation"
        );
        let mut seen = BTreeSet::new();
        let mut size: usize = observed
            .snapshot
            .data
            .files
            .values()
            .map(|v| v.bytes.as_ref().map_or(0, String::len))
            .sum();
        let mut changes = Vec::new();
        for edit in edits {
            ensure!(seen.insert(edit.name.clone()), "duplicate portable edit");
            let old = observed
                .files
                .iter()
                .find(|file| file.name == edit.name)
                .context("portable edit outside observation")?;
            ensure!(
                edit.file_id == old.file_id
                    && edit.version == old.version
                    && edit.executable.is_none_or(|mode| mode == old.executable),
                "portable edit identity, version or mode changed"
            );
            ensure!(
                edit.before_sha256 == old.sha256,
                "portable edit before-image digest changed"
            );
            let before = old.text.as_deref().context("missing portable file")?;
            let text = edit.text.context("portable deletion is not allowed")?;
            ensure!(storage::safe_text(&text), "invalid portable text");
            if before != text {
                size = size
                    .checked_sub(before.len())
                    .and_then(|n| n.checked_add(text.len()))
                    .context("portable edit byte bound")?;
                changes.push((edit.name, text));
            }
        }
        ensure!(size <= MAX_TREE_BYTES, "portable edit byte bound");
        let mut changed_files: Vec<_> = changes.iter().map(|(name, _)| name.clone()).collect();
        changed_files.sort_unstable();
        if !changes.is_empty() {
            self.install_batch(&observed.snapshot, changes, cancel)?;
        } else {
            let live = self.store.owner.live()?;
            ensure!(
                !cancel.is_cancelled()
                    && Arc::ptr_eq(&self.store.current, &observed.snapshot.data)
                    && live
                        .current
                        .as_ref()
                        .is_some_and(|index| index.matches_tree(
                            observed.snapshot.data.number,
                            &observed.snapshot.data.digest,
                        )),
                "portable no-op retired"
            );
            drop(live);
        }
        Ok(ProjectEditReceipt {
            revision: self.revision(),
            changed_files,
            tree_sha256: self.tree_sha256(),
        })
    }

    fn install_batch(
        &mut self,
        observed: &Snapshot,
        changes: Vec<(String, String)>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let number = observed
            .data
            .number
            .checked_add(1)
            .filter(|&n| n <= MAX_REVISIONS)
            .context("portable revision bound")?;
        let slot = Arc::clone(&self.store.slots)
            .try_acquire_owned()
            .context("memory revision capacity exhausted")?;
        let mut files = observed.data.files.clone();
        for (name, text) in changes {
            let file = files.get_mut(&name).context("portable file disappeared")?;
            file.number = file
                .number
                .checked_add(1)
                .context("portable version bound")?;
            file.bytes = Some(text);
        }
        let index = HostVersionIndex::capture(number, &files);
        let mut candidate = Some(Arc::new(Revision {
            files,
            number,
            digest: index.tree_sha256.clone(),
            _slot: slot,
        }));
        let mut live = self.store.owner.live()?;
        ensure!(
            !cancel.is_cancelled()
                && Arc::ptr_eq(&self.store.owner, &observed.owner)
                && Arc::ptr_eq(&self.store.current, &observed.data)
                && live.current.as_ref().is_some_and(
                    |index| index.matches_tree(observed.data.number, &observed.data.digest)
                ),
            "portable revision or operation retired"
        );
        let old_revision = std::mem::replace(
            &mut self.store.current,
            candidate.take().expect("one prepared portable revision"),
        );
        let old_index = live.current.replace(index);
        drop(live);
        drop(candidate);
        drop(old_revision);
        drop(old_index);
        Ok(())
    }

    pub(in crate::swarm) fn review_input(&self) -> Result<ProjectReview> {
        let snapshot = self.store.snapshot()?;
        let mut patch = String::new();
        let mut files = Vec::new();
        for (name, current) in &snapshot.data.files {
            let before = &self.store.baseline.files[name];
            if before.bytes != current.bytes {
                storage::append_file_patch(
                    &mut patch,
                    name,
                    before.bytes.as_deref(),
                    before.executable,
                    current.bytes.as_deref(),
                    current.executable,
                );
                files.push(name.clone());
            }
        }
        self.current_snapshot(&snapshot)?;
        Ok(ProjectReview {
            owner: Arc::clone(&snapshot.owner),
            revision: snapshot.data.number,
            tree_sha256: snapshot.data.digest.clone(),
            patch,
            files,
        })
    }

    pub(in crate::swarm) fn prepare_check(
        &self,
        check: &PlannedCheck,
        cancel: &CancellationToken,
    ) -> Result<PortableCheckJob> {
        ensure!(!cancel.is_cancelled(), "portable check cancelled");
        let recipe = self
            .checks
            .iter()
            .find(|recipe| {
                let plan = recipe.planned();
                plan.name == check.name && plan.command == check.command
            })
            .context("portable check is outside exact fixture selection")?;
        Ok(PortableCheckJob {
            snapshot: self.store.snapshot()?,
            recipe: recipe.clone(),
            deadline: CheckDeadline::new(Instant::now() + Duration::from_secs(120)),
            operation: cancel.clone(),
        })
    }

    pub(in crate::swarm) fn accept_check(
        &self,
        joined: JoinedPortableCheck,
        cancel: &CancellationToken,
    ) -> Result<ProjectCheckReceipt> {
        let plan = joined.job.recipe.planned();
        let live = self.store.owner.live()?;
        ensure!(
            Arc::ptr_eq(&self.store.owner, &joined.job.snapshot.owner)
                && Arc::ptr_eq(&self.store.current, &joined.job.snapshot.data)
                && live
                    .current
                    .as_ref()
                    .is_some_and(|index| index.matches_tree(
                        joined.job.snapshot.data.number,
                        &joined.job.snapshot.data.digest,
                    ))
                && !cancel.is_cancelled()
                && !joined.job.operation.is_cancelled()
                && !joined.job.deadline.expired()
                && self.checks.contains(&joined.job.recipe)
                && plan.name == joined.record.name
                && plan.command == joined.record.command
                && joined.record.exit_code.is_none()
                && matches!(
                    joined.record.status,
                    CheckStatus::Passed | CheckStatus::Failed
                ),
            "portable checker completion retired or differs from exact selection"
        );
        let receipt = ProjectCheckReceipt {
            owner: Arc::clone(&joined.job.snapshot.owner),
            revision: joined.job.snapshot.data.number,
            digest: joined.job.snapshot.data.digest.clone(),
            checks: vec![joined.record],
            // Real typed evaluation, not SyntheticTypedFixture. This owner
            // cannot issue native approval or exportable readiness.
            evidence: ProjectCheckEvidence::BuiltinHostChecks,
        };
        drop(live);
        Ok(receipt)
    }

    pub(in crate::swarm) fn accept_review(
        &self,
        accepted: AcceptedIndependentReview,
        receipts: Vec<ProjectCheckReceipt>,
        input: &[CheckRecord],
        cancel: &CancellationToken,
    ) -> Result<Option<PortableReviewedEvidence>> {
        let (review, verdict) = accepted.into_parts();
        let live = self.store.owner.live()?;
        ensure!(
            !cancel.is_cancelled()
                && Arc::ptr_eq(&review.owner, &self.store.owner)
                && self.revision() == review.revision
                && self.store.current.digest == review.tree_sha256
                && live
                    .current
                    .as_ref()
                    .is_some_and(|index| index.matches_tree(review.revision, &review.tree_sha256))
                && receipts.len() == self.checks.len()
                && input.len() == receipts.len(),
            "portable review lacks exact current checker evidence"
        );
        for ((receipt, recipe), actual) in receipts.iter().zip(&self.checks).zip(input) {
            let plan = recipe.planned();
            ensure!(
                Arc::ptr_eq(&receipt.owner, &self.store.owner)
                    && receipt.revision == review.revision
                    && receipt.digest == review.tree_sha256
                    && receipt.evidence == ProjectCheckEvidence::BuiltinHostChecks
                    && receipt.checks.as_slice() == std::slice::from_ref(actual)
                    && actual.name == plan.name
                    && actual.command == plan.command,
                "portable review received foreign, stale or mismatched check receipt"
            );
        }
        let evidence = (verdict.approved
            && !verdict.has_blocking_findings()
            && input
                .iter()
                .all(|record| record.status == CheckStatus::Passed))
        .then(|| PortableReviewedEvidence {
            review,
            checks: input.to_vec(),
        });
        drop(live);
        Ok(evidence)
    }

    pub(in crate::swarm) fn check_reviewed(
        &self,
        evidence: &PortableReviewedEvidence,
    ) -> Result<()> {
        let live = self.store.owner.live()?;
        ensure!(
            Arc::ptr_eq(&evidence.review.owner, &self.store.owner)
                && self.revision() == evidence.review.revision
                && self.store.current.digest == evidence.review.tree_sha256
                && live.current.as_ref().is_some_and(|index| index
                    .matches_tree(evidence.review.revision, &evidence.review.tree_sha256))
                && evidence.checks.len() == self.checks.len()
                && evidence
                    .checks
                    .iter()
                    .all(|record| record.status == CheckStatus::Passed),
            "portable reviewed evidence is not current"
        );
        drop(live);
        Ok(())
    }

    pub(in crate::swarm) fn fixture_texts(&self, path: &str) -> Result<(&str, &str)> {
        self.store.texts(&self.store.snapshot()?, path)
    }
}

impl PortableCheckJob {
    // The only constructor of JoinedPortableCheck joins actual evaluation;
    // no caller can supply a result record or skip the blocking execution.
    pub(in crate::swarm) async fn execute(self) -> Result<JoinedPortableCheck> {
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let stopping = ProjectCheckCancellation {
                owner: self.snapshot.owner.revocation(),
                external: &self.operation,
                session: None,
                deadline: Some(&self.deadline),
            };
            ensure!(
                !stopping.is_cancelled(),
                "portable checker retired before start"
            );
            let selected = self
                .snapshot
                .data
                .files
                .get(self.recipe.path())
                .context("portable checker input is not selected")?;
            let (status, output) = self
                .recipe
                .run_portable_bytes(selected.bytes.as_deref(), &stopping)?;
            ensure!(
                !stopping.is_cancelled(),
                "portable checker retired after execution"
            );
            let plan = self.recipe.planned();
            Ok(JoinedPortableCheck {
                job: self,
                record: CheckRecord {
                    name: plan.name,
                    command: plan.command,
                    status,
                    exit_code: None,
                    output,
                    duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                },
            })
        })
        .await
        .context("portable checker did not join")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn actual_portable_checker_refuses_expired_launch_and_joined_completion() {
        let selection = ProjectSelection::new(vec!["a.json".into()])
            .unwrap()
            .with_builtin_json_checks(vec!["a.json".into()])
            .unwrap();
        let tree = PortableRunTree::from_fixture(&selection, &[("a.json", "{}", false)]).unwrap();
        let cancel = CancellationToken::new();
        let check = tree.builtin_checks()[0].planned();
        let retired = {
            let mut expired = Some(tree.prepare_check(&check, &cancel).unwrap());
            expired.as_mut().unwrap().deadline = CheckDeadline::new(Instant::now());
            let run = expired.take().unwrap().execute();
            drop(expired);
            run.await
        };
        assert!(retired.is_err());
        drop(retired);
        let retired = {
            let mut joined = tree
                .prepare_check(&check, &cancel)
                .unwrap()
                .execute()
                .await
                .unwrap();
            assert_eq!(joined.record.status, CheckStatus::Passed);
            joined.job.deadline = CheckDeadline::new(Instant::now());
            tree.accept_check(joined, &cancel)
        };
        assert!(retired.is_err());
        drop(tree);
    }
}
