//! Host-owned versioned working tree. A model receives only bounded, selected
//! text and proposes whole-file replacements against admitted observations.
//! The original project's filesystem and Git administration are never writable
//! here. Each accepted revision has a real, separate private disk projection;
//! it is verified against the authoritative bytes, not trusted as a receipt.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::CheckRecord;
use crate::session::client::IdleScratchBinding;

mod approved_native;
pub(in crate::swarm) mod builtin_check;
pub(in crate::swarm) mod fixed_login;
mod memory;
#[cfg(test)]
pub(in crate::swarm) use memory::run as portable_run;
pub(in crate::swarm) mod native_check;
pub(in crate::swarm) mod retention;
mod source;
pub(super) mod storage;

const MAX_FILES: usize = 128;
const MAX_FILE_BYTES: usize = 128 * 1024;
const MAX_TREE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REVISIONS: u64 = 512;

/// Only paths explicitly selected on the trusted native surface. No wildcard,
/// resolved aliases, hidden administrative files, or ambient path discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSelection {
    files: Vec<String>,
    absent: BTreeSet<String>,
    executable_changes: BTreeSet<String>,
    deletions: BTreeSet<String>,
    builtin_checks: Vec<builtin_check::BuiltinProjectCheck>,
}

fn no_file_descendants(names: &BTreeSet<String>) -> bool {
    names.iter().all(|name| {
        !name
            .match_indices('/')
            .any(|(idx, _)| names.contains(&name[..idx]))
    })
}

fn version_paths_have_no_descendants(files: &BTreeMap<String, Version>) -> bool {
    let folded: BTreeSet<_> = files.keys().map(|name| name.to_ascii_lowercase()).collect();
    folded.len() == files.len() && no_file_descendants(&folded)
}

impl ProjectSelection {
    pub fn new(files: Vec<String>) -> Result<Self> {
        Self::with_manifest(files, Vec::new(), Vec::new(), Vec::new())
    }

    /// Exact finite existing and absent file spellings. Executable mode may
    /// change only for paths separately listed in the native approval.
    pub fn with_manifest(
        mut files: Vec<String>,
        new_files: Vec<String>,
        executable_changes: Vec<String>,
        deletion_changes: Vec<String>,
    ) -> Result<Self> {
        let absent: BTreeSet<_> = new_files.iter().cloned().collect();
        ensure!(
            absent.len() == new_files.len(),
            "duplicate new project file"
        );
        files.extend(new_files);
        ensure!(
            !files.is_empty() && files.len() <= MAX_FILES,
            "invalid project selection size"
        );
        let mut names = BTreeSet::new();
        for file in &files {
            ensure!(
                storage::safe_relative_name(file) && names.insert(file.to_ascii_lowercase()),
                "invalid or duplicate project selection path"
            );
        }
        ensure!(
            no_file_descendants(&names),
            "project selection contains a file and its descendant"
        );
        files.sort_unstable();
        let allowed_modes: BTreeSet<_> = executable_changes.iter().cloned().collect();
        ensure!(
            allowed_modes.len() == executable_changes.len()
                && allowed_modes.iter().all(|name| files.contains(name)),
            "executable changes require an explicitly selected project path"
        );
        let deletions: BTreeSet<_> = deletion_changes.iter().cloned().collect();
        ensure!(
            deletions.len() == deletion_changes.len()
                && deletions.iter().all(|name| files.contains(name)),
            "deletion requires an explicitly selected project path"
        );
        Ok(Self {
            files,
            absent,
            executable_changes: allowed_modes,
            deletions,
            builtin_checks: Vec::new(),
        })
    }
    /// The fixed OMS image accepts exactly one existing, non-deletable text
    /// file. This is a pure shape check for native selection surfaces; it does
    /// not open a project, grant consent, or establish operator enrollment.
    pub fn supports_oms_login_manifest(&self) -> bool {
        self.files.len() == 1
            && self.files[0] == fixed_login::PATH
            && self.absent.is_empty()
            && self.deletions.is_empty()
            && self.executable_changes.is_empty()
    }
    /// Parsing a native selection is not enrollment, code execution or consent.
    pub fn needs_worker_preflight(&self) -> bool {
        self.builtin_checks
            .iter()
            .any(|recipe| recipe.is_oms_login() || recipe.is_approved_native())
    }

    /// Metadata-only optional worker availability before profile or model work.
    pub fn preflight_builtin_worker(&self) -> Result<()> {
        if self
            .builtin_checks
            .iter()
            .any(builtin_check::BuiltinProjectCheck::is_oms_login)
        {
            ensure!(
                self.supports_oms_login_manifest() && self.builtin_checks.len() == 1,
                "the fixed OMS login check accepts only the single existing prefs.rs overlay"
            );
            ensure!(fixed_login::available(),
                "fixed OMS login verifier unavailable: a healthy independently enrolled local worker is required; no fallback or model request");
        }
        for recipe in &self.builtin_checks {
            recipe.preflight_approved_native()?;
        }
        Ok(())
    }

    /// Explicit checks entered on the trusted native command surface.
    pub fn with_builtin_json_checks(self, paths: Vec<String>) -> Result<Self> {
        let checks = paths
            .into_iter()
            .map(builtin_check::BuiltinProjectCheck::json)
            .collect::<Result<Vec<_>>>()?;
        self.with_builtin_checks(checks)
    }
    pub fn with_builtin_checks(
        mut self,
        checks: Vec<builtin_check::BuiltinProjectCheck>,
    ) -> Result<Self> {
        ensure!(
            self.builtin_checks.is_empty() && checks.len() <= 32,
            "too many or repeated built-in check selections"
        );
        if checks
            .iter()
            .any(builtin_check::BuiltinProjectCheck::is_oms_login)
        {
            ensure!(checks.len() == 1 && self.supports_oms_login_manifest(),
                "fixed OMS login requires only existing cli/src/prefs.rs; no additional files, checks, create, delete, or mode permissions");
        }
        let mut names = BTreeSet::new();
        let mut oracle_bytes = 0usize;
        for recipe in &checks {
            if let Some(native) = recipe.native_spec() {
                ensure!(
                    checks.len() == 1,
                    "select one approved native recipe per run; its receipt cannot cover other checks"
                );
                ensure!(
                    native.inputs().iter().all(|path| self.files.contains(path)),
                    "every approved native input must be explicitly selected; no files discovered"
                );
                ensure!(native.inputs().iter().all(|p| !self.is_new(p) && !self.can_delete(p) && !self.can_change_executable(p)),
                    "approved native inputs must be existing text files without deletion or executable-mode permissions");
            }
            ensure!(
                self.files.iter().any(|name| name == recipe.path()) && names.insert(recipe.path()),
                "built-in check must name an explicitly selected unique project file"
            );
            oracle_bytes = oracle_bytes.saturating_add(
                recipe
                    .javascript_oracle()
                    .map_or(0, |(json, _, _)| json.len()),
            );
        }
        ensure!(
            oracle_bytes <= builtin_check::MAX_JS_ORACLE_BYTES,
            "total JS oracles exceed 4 KiB per run"
        );
        self.builtin_checks = checks;
        Ok(self)
    }
    pub fn builtin_checks(&self) -> &[builtin_check::BuiltinProjectCheck] {
        &self.builtin_checks
    }

    pub fn files(&self) -> &[String] {
        &self.files
    }
    pub fn is_new(&self, name: &str) -> bool {
        self.absent.contains(name)
    }
    pub fn can_change_executable(&self, name: &str) -> bool {
        self.executable_changes.contains(name)
    }
    pub fn can_delete(&self, name: &str) -> bool {
        self.deletions.contains(name)
    }
}

/// Prepared metadata only. The current session/policy and exact native
/// confirmation must match again before any selected contents are captured.
pub struct PrivateProjectOffer {
    pub(super) epoch: Arc<()>,
    pub(super) binding: IdleScratchBinding,
    pub(super) session: String,
    pub(super) selection: ProjectSelection,
    pub(super) placement: storage::ProjectPlacement,
    pub(super) code: String,
}

impl PrivateProjectOffer {
    pub fn builtin_checks(&self) -> &[builtin_check::BuiltinProjectCheck] {
        self.selection.builtin_checks()
    }
    pub fn files(&self) -> &[String] {
        self.selection.files()
    }
    pub fn is_new(&self, name: &str) -> bool {
        self.selection.is_new(name)
    }
    pub fn can_change_executable(&self, name: &str) -> bool {
        self.selection.can_change_executable(name)
    }
    pub fn can_delete(&self, name: &str) -> bool {
        self.selection.can_delete(name)
    }
    pub fn project(&self) -> &std::path::Path {
        self.placement.original_path()
    }
    pub fn retention_parent(&self) -> &std::path::Path {
        self.placement.retention_parent()
    }
    pub fn session_id(&self) -> &str {
        &self.session
    }
    pub fn code(&self) -> &str {
        &self.code
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Version {
    id: u32,
    number: u64,
    bytes: Option<String>,
    executable: bool,
    mode_change_allowed: bool,
    deletion_allowed: bool,
}

/// Exact observation exposed to the admitted worker, without a writable path
/// capability, original project path, credential, or filesystem handle.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProjectFile {
    pub name: String,
    pub file_id: u32,
    pub version: u64,
    pub sha256: String,
    /// None is an explicitly admitted absent/deleted path, never an empty file.
    pub text: Option<String>,
    pub executable: bool,
    pub mode_change_allowed: bool,
    pub deletion_allowed: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectEdit {
    pub name: String,
    pub file_id: u32,
    pub version: u64,
    pub before_sha256: String,
    /// An explicit null deletes the selected file in the private tree only.
    /// An omitted field is malformed, not implicit deletion.
    #[serde(deserialize_with = "required_nullable_text")]
    pub text: Option<String>,
    #[serde(default)]
    pub executable: Option<bool>,
}

fn required_nullable_text<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    serde::Deserialize::deserialize(deserializer)
}

/// One-use host-issued observation. Only the host—not a provider response—can
/// construct this scope. Distinct task observations can coexist.
pub struct ProjectObservation {
    owner: Arc<ProjectGate>,
    files: Vec<ProjectFile>,
}

impl ProjectObservation {
    pub fn files(&self) -> &[ProjectFile] {
        &self.files
    }
}

#[derive(Debug, PartialEq, Eq, Clone, serde::Serialize)]
pub struct ProjectEditReceipt {
    pub revision: u64,
    pub changed_files: Vec<String>,
    pub tree_sha256: String,
}

/// A complete, untruncated review input for the exact current private
/// revision. A stale revision cannot be exported using a previous verdict.
pub struct ProjectReview {
    owner: Arc<ProjectGate>,
    revision: u64,
    tree_sha256: String,
    patch: String,
    files: Vec<String>,
}

impl ProjectReview {
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn tree_sha256(&self) -> &str {
        &self.tree_sha256
    }
    pub fn patch(&self) -> &str {
        &self.patch
    }
    pub fn changed_files(&self) -> &[String] {
        &self.files
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileRevision {
    name: String,
    file_id: u32,
    version: u64,
    sha256: String,
}

struct HostVersionIndex {
    revision: u64,
    tree_sha256: String,
    files: BTreeMap<String, FileRevision>,
}

impl HostVersionIndex {
    /// An approved whole-tree revision is current only when both the
    /// monotonically changing revision and its complete tree digest match.
    fn matches_tree(&self, revision: u64, tree_sha256: &str) -> bool {
        self.revision == revision && self.tree_sha256 == tree_sha256
    }

    fn capture(revision: u64, files: &BTreeMap<String, Version>) -> Self {
        Self {
            revision,
            tree_sha256: tree_digest(files),
            files: files
                .iter()
                .map(|(name, version)| {
                    (
                        name.clone(),
                        FileRevision {
                            name: name.clone(),
                            file_id: version.id,
                            version: version.number,
                            sha256: file_digest(version.bytes.as_deref(), version.executable),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// The native owner publishes its version index under the same gate as an
/// accepted private-tree swap. No filesystem operation is needed to check
/// an already issued exact scope against this authoritative index.
pub(super) struct ProjectGateState {
    active: bool,
    current: Option<HostVersionIndex>,
}

enum DependencyScope {
    Whole { revision: u64, digest: String },
    Files(Vec<FileRevision>),
}

/// Host-issued, immutable dependency lease. A Files lease represents only
/// explicit observed selected files; an unrelated accepted edit does not
/// invalidate it. A whole-project role (plan/review) remains globally exact.
/// Neither lease can read files, approve provider disclosure or write data.
pub(super) struct ProjectRoleLease {
    owner: Arc<ProjectGate>,
    scope: DependencyScope,
}

impl ProjectRoleLease {
    pub(super) fn owner(&self) -> &Arc<ProjectGate> {
        &self.owner
    }

    pub(super) fn live(&self) -> Result<std::sync::MutexGuard<'_, ProjectGateState>> {
        let live = self.owner.live()?;
        let current = live
            .current
            .as_ref()
            .context("private owner has no published version")?;
        let matches = match &self.scope {
            DependencyScope::Whole { revision, digest } => current.matches_tree(*revision, digest),
            DependencyScope::Files(files) => files
                .iter()
                .all(|expected| current.files.get(&expected.name) == Some(expected)),
        };
        ensure!(
            matches,
            "private role dependency versions changed; a fresh exact approval is required"
        );
        Ok(live)
    }
}

/// A host-captured role snapshot owns only approved selected bytes. Its
/// private dependency lease is checked by the owner, never supplied by a
/// model or reconstructed from its text.
pub(super) struct ProjectRoleSnapshot {
    pub(super) lease: ProjectRoleLease,
    pub(super) files: Vec<ProjectFile>,
}

/// Revocation and acceptance share the host's small synchronization gate.
/// Dropping the native session owner closes it; a tentative disk projection
/// prepared before that close cannot be installed afterwards.
pub(super) struct ProjectGate {
    run_id: String,
    active: Mutex<ProjectGateState>,
    stopped: CancellationToken,
    scheduler_token_ceiling: AtomicU64,
    provider_budget: Mutex<Option<Arc<crate::client::restricted_budget::NativeProjectBudget>>>,
}

impl ProjectGate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            run_id: format!("project-{:032x}", rand::random::<u128>()),
            active: Mutex::new(ProjectGateState {
                active: true,
                current: None,
            }),
            stopped: CancellationToken::new(),
            scheduler_token_ceiling: AtomicU64::new(0),
            provider_budget: Mutex::new(None),
        })
    }
    pub(super) fn run_id(&self) -> &str {
        &self.run_id
    }
    pub(super) fn revoke(&self) {
        if let Ok(mut active) = self.active.lock() {
            active.active = false;
        }
        self.stopped.cancel();
        if let Ok(slot) = self.provider_budget.lock() {
            if let Some(budget) = slot.as_ref() {
                budget.retire();
            }
        }
    }
    /// Bind the scheduler's actual --budget as an immutable outer ceiling
    /// before any role request. A pre-existing larger provider ledger may
    /// not be carried into this scheduler as a wider spending authority.
    fn bind_scheduler_token_ceiling(&self, ceiling: u64) -> Result<()> {
        ensure!(ceiling > 0, "invalid scheduler token ceiling");
        let active = self.live()?;
        let slot = self
            .provider_budget
            .lock()
            .map_err(|_| anyhow::anyhow!("provider run budget unavailable"))?;
        ensure!(
            slot.as_ref()
                .is_none_or(|budget| budget.limits().tokens <= ceiling),
            "existing provider run allowance exceeds the scheduler token ceiling"
        );
        let previous = self.scheduler_token_ceiling.load(Ordering::Acquire);
        ensure!(
            previous == 0 || previous == ceiling,
            "scheduler token ceiling cannot be reset"
        );
        self.scheduler_token_ceiling
            .store(ceiling, Ordering::Release);
        drop(slot);
        drop(active);
        Ok(())
    }

    fn check_scheduler_ceiling(&self, allowance: u64) -> Result<()> {
        let ceiling = self.scheduler_token_ceiling.load(Ordering::Acquire);
        ensure!(
            ceiling == 0 || allowance <= ceiling,
            "provider role allowance exceeds the scheduler --budget ceiling"
        );
        Ok(())
    }

    pub(super) fn first_provider_freeze(
        &self,
    ) -> Option<crate::client::restricted_budget::ProviderFreeze> {
        let budget = self.provider_budget.lock().ok()?.clone()?;
        budget.first_freeze()
    }

    /// Scheduler-only admission query; observing the live balance grants no
    /// new authority. Actual reservation is still atomic at HTTP handoff.
    pub(super) fn existing_provider_balance(
        &self,
    ) -> Result<crate::client::restricted_budget::ProviderRunBalance> {
        let budget = self
            .provider_budget
            .lock()
            .map_err(|_| anyhow::anyhow!("provider run budget unavailable"))?
            .as_ref()
            .cloned()
            .context("provider run budget not yet established")?;
        budget.balance().map_err(anyhow::Error::msg)
    }

    pub(super) fn preview_provider_budget(
        &self,
        limits: crate::client::restricted_budget::ProviderRunLimits,
        account: &crate::client::restricted_budget::SelectedOpenAiSession,
    ) -> Result<crate::client::restricted_budget::ProviderRunBalance> {
        self.check_scheduler_ceiling(limits.tokens)?;
        let slot = self
            .provider_budget
            .lock()
            .map_err(|_| anyhow::anyhow!("provider run budget unavailable"))?;
        let balance = match slot.as_ref() {
            Some(budget) => {
                ensure!(
                    budget.limits() == limits,
                    "a new role consent cannot change the existing project run budget"
                );
                ensure!(
                    budget.matches_account(account),
                    "the project run budget belongs to a different selected credential"
                );
                budget.balance().map_err(anyhow::Error::msg)?
            }
            None => limits.beginning(),
        };
        drop(slot);
        Ok(balance)
    }

    // Called by native confirmation while the project owner and submission
    // handoff are both live. Exactly one immutable allowance per owner.
    pub(super) fn confirm_provider_budget(
        &self,
        limits: crate::client::restricted_budget::ProviderRunLimits,
        account: &crate::client::restricted_budget::SelectedOpenAiSession,
        displayed: crate::client::restricted_budget::ProviderRunBalance,
    ) -> Result<
        std::ops::ControlFlow<
            crate::client::restricted_budget::ProviderRunBalance,
            Arc<crate::client::restricted_budget::NativeProjectBudget>,
        >,
    > {
        use crate::client::restricted_budget::NativeProjectBudget;
        self.check_scheduler_ceiling(limits.tokens)?;
        let mut slot = self
            .provider_budget
            .lock()
            .map_err(|_| anyhow::anyhow!("provider run budget unavailable"))?;
        let budget = if let Some(budget) = slot.as_ref() {
            ensure!(
                budget.limits() == limits,
                "a new role consent cannot change the existing project run budget"
            );
            ensure!(
                budget.matches_account(account),
                "the project run budget belongs to a different selected credential"
            );
            Arc::clone(budget)
        } else {
            ensure!(
                limits.beginning() == displayed,
                "provider budget changed before approval"
            );
            let budget = Arc::new(
                NativeProjectBudget::new(limits, Some(account)).map_err(anyhow::Error::msg)?,
            );
            *slot = Some(Arc::clone(&budget));
            budget
        };
        let actual = budget.balance().map_err(anyhow::Error::msg)?;
        drop(slot);
        // A mismatch grants no ledger or invocation. Keep this distinct from
        // revocation, stale dependencies, invalid accounts and failed checks.
        Ok(if actual == displayed {
            std::ops::ControlFlow::Continue(budget)
        } else {
            std::ops::ControlFlow::Break(actual)
        })
    }

    pub(super) fn revocation(&self) -> &CancellationToken {
        &self.stopped
    }

    pub(super) fn live(&self) -> Result<std::sync::MutexGuard<'_, ProjectGateState>> {
        let active = self
            .active
            .lock()
            .map_err(|_| anyhow::anyhow!("private project authority unavailable"))?;
        ensure!(active.active, "private project authority revoked");
        Ok(active)
    }
}

pub(super) struct ProjectOwner(pub(super) Arc<ProjectGate>);
impl Drop for ProjectOwner {
    fn drop(&mut self) {
        self.0.revoke();
    }
}

/// Kept by the native host. Does not execute a tool, resolve a provider or
/// allow a worker to access the original project. Disk paths stay host-only.
pub struct PrivateProjectWorktree {
    owner: Arc<ProjectGate>,
    revision: u64,
    baseline: BTreeMap<String, Version>,
    files: BTreeMap<String, Version>,
    disk: storage::PrivateDiskTree,
    placement: Arc<storage::ProjectPlacement>,
    builtin_checks: Vec<builtin_check::BuiltinProjectCheck>,
    origin: Option<(IdleScratchBinding, String)>,
    #[cfg(all(test, target_os = "linux"))]
    before_native_install: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Drop for PrivateProjectWorktree {
    fn drop(&mut self) {
        self.revoke();
    }
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn file_digest(bytes: Option<&str>, executable: bool) -> String {
    let mut hash = Sha256::new();
    hash.update([u8::from(bytes.is_some()), u8::from(executable)]);
    if let Some(bytes) = bytes {
        hash.update(bytes.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn tree_digest(files: &BTreeMap<String, Version>) -> String {
    let mut hasher = Sha256::new();
    for (name, file) in files {
        hasher.update((name.len() as u64).to_be_bytes());
        hasher.update(name.as_bytes());
        hasher.update(file.id.to_be_bytes());
        hasher.update(file.number.to_be_bytes());
        hasher.update(file_digest(file.bytes.as_deref(), file.executable).as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

impl PrivateProjectWorktree {
    pub(super) fn ensure_supported_platform() -> Result<()> {
        storage::ensure_private_platform()
    }

    pub(super) fn prepare_placement(
        binding: &IdleScratchBinding,
    ) -> Result<storage::ProjectPlacement> {
        storage::ProjectPlacement::for_project(&binding.cwd)
    }

    pub(super) fn capture(
        binding: &IdleScratchBinding,
        chosen: &ProjectSelection,
        owner: Arc<ProjectGate>,
        placement: storage::ProjectPlacement,
    ) -> Result<Self> {
        let fixed = chosen
            .builtin_checks()
            .iter()
            .any(builtin_check::BuiltinProjectCheck::is_oms_login);
        if fixed {
            ensure!(
                chosen.supports_oms_login_manifest() && chosen.builtin_checks().len() == 1,
                "fixed OMS login cannot capture another source or overlay mode"
            );
            // Only after project consent. Never discover .git or read
            // neighboring files to guess this was the intended project.
            builtin_check::check_oms_login_origin(&placement)?;
        }
        let captured = storage::capture_project(binding, chosen, &placement)?;
        let files = captured
            .into_iter()
            .enumerate()
            .map(|(i, (name, captured))| {
                let mode_change_allowed = chosen.can_change_executable(&name);
                let deletion_allowed = chosen.can_delete(&name);
                (
                    name,
                    Version {
                        id: (i + 1) as u32,
                        number: 0,
                        bytes: captured.bytes,
                        executable: captured.executable,
                        mode_change_allowed,
                        deletion_allowed,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        if fixed {
            builtin_check::check_oms_login_baseline(&files)?;
        }
        // Once source capture is separately approved, reject unsuitable
        // input modes before private staging or any provider/account work.
        for recipe in chosen.builtin_checks() {
            recipe.check_native_files(&files)?;
        }
        let mut tree = Self::from_confirmed_snapshot(files, owner, placement)?;
        tree.builtin_checks = chosen.builtin_checks().to_vec();
        Ok(tree)
    }

    fn from_confirmed_snapshot(
        files: BTreeMap<String, Version>,
        owner: Arc<ProjectGate>,
        placement: storage::ProjectPlacement,
    ) -> Result<Self> {
        ensure!(
            version_paths_have_no_descendants(&files),
            "private snapshot contains conflicting file ancestry"
        );
        let cancel = CancellationToken::new();
        let disk = storage::PrivateDiskTree::stage(&placement, &files, &cancel)?;
        let index = HostVersionIndex::capture(0, &files);
        let mut live = owner.live()?;
        ensure!(
            live.current.is_none(),
            "private owner already has a published version"
        );
        live.current = Some(index);
        drop(live);
        Ok(Self {
            owner,
            revision: 0,
            baseline: files.clone(),
            files,
            disk,
            placement: Arc::new(placement),
            builtin_checks: Vec::new(),
            #[cfg(all(test, target_os = "linux"))]
            before_native_install: None,
            origin: None,
        })
    }

    pub(super) fn bind_scheduler_token_ceiling(&self, ceiling: u64) -> Result<()> {
        self.owner.bind_scheduler_token_ceiling(ceiling)
    }

    pub(super) fn bind_origin(&mut self, binding: IdleScratchBinding, session: String) {
        self.origin = Some((binding, session));
    }
    pub(super) fn native_session_revocation(&self) -> Option<CancellationToken> {
        self.origin
            .as_ref()
            .map(|(binding, _)| binding.native_revocation().clone())
    }

    pub(super) fn current_for(&self, conversation: &crate::session::client::Conversation) -> bool {
        self.origin.as_ref().is_some_and(|(binding, session)| {
            conversation.session_id() == session
                && conversation
                    .idle_scratch_binding()
                    .is_some_and(|now| binding.same_as(&now))
        })
    }
    pub(super) fn owns_gate(&self, gate: &Arc<ProjectGate>) -> bool {
        Arc::ptr_eq(&self.owner, gate)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture_gate(&self) -> Arc<ProjectGate> {
        Arc::clone(&self.owner)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture_invalidate_before_native_install(
        &mut self,
        invalidate: impl FnOnce() + Send + Sync + 'static,
    ) {
        self.before_native_install = Some(Box::new(invalidate));
    }

    pub(super) fn owned_by(&self, owner: &ProjectOwner) -> bool {
        Arc::ptr_eq(&self.owner, &owner.0)
    }
    pub(super) fn revoke(&self) {
        self.owner.revoke();
    }
    pub fn run_id(&self) -> &str {
        self.owner.run_id()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn tree_sha256(&self) -> String {
        tree_digest(&self.files)
    }
    pub(super) fn builtin_checks(&self) -> &[builtin_check::BuiltinProjectCheck] {
        &self.builtin_checks
    }

    /// Set only by native capture of the singleton fixed-login selection.
    /// Not a checker or disclosure grant. Every typed role still requires
    /// a genuine independent approval over its complete immutable requests.
    pub(in crate::swarm) fn fixed_login_role_scope(&self) -> bool {
        matches!(self.builtin_checks.as_slice(), [recipe] if recipe.is_oms_login())
            && self.files.len() == 1
            && self.files.contains_key(fixed_login::PATH)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) fn fixture_fixed_role_envelopes_only(&mut self) -> Result<()> {
        // No application authority. The native checker still revalidates the
        // actual operator enrollment at selection, dispatch and acceptance.
        builtin_check::check_oms_login_baseline(&self.baseline)?;
        ensure!(
            self.builtin_checks.is_empty(),
            "already contains check recipes"
        );
        self.builtin_checks = vec![builtin_check::BuiltinProjectCheck::oms_login()];
        Ok(())
    }

    pub fn selected_files(&self) -> impl ExactSizeIterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Snapshot only already-admitted selected bytes and their host-known
    /// dependency identities. Whole-project egress remains conservative.
    pub(super) fn capture_role_snapshot(
        &self,
        selected: &[String],
        whole_project: bool,
    ) -> Result<ProjectRoleSnapshot> {
        let observed = self.observe(selected)?;
        ensure!(
            whole_project || !observed.files.is_empty(),
            "a scoped worker needs observed dependencies"
        );
        let scope = if whole_project {
            DependencyScope::Whole {
                revision: self.revision,
                digest: self.tree_sha256(),
            }
        } else {
            DependencyScope::Files(
                observed
                    .files
                    .iter()
                    .map(|file| FileRevision {
                        name: file.name.clone(),
                        file_id: file.file_id,
                        version: file.version,
                        sha256: file.sha256.clone(),
                    })
                    .collect(),
            )
        };
        let lease = ProjectRoleLease {
            owner: Arc::clone(&self.owner),
            scope,
        };
        drop(lease.live()?);
        Ok(ProjectRoleSnapshot {
            lease,
            files: observed.files,
        })
    }

    /// Check actual files first; an altered projection is evidence of a
    /// damaged tree, never a new baseline or an accepted worker result.
    pub fn observe(&self, selected: &[String]) -> Result<ProjectObservation> {
        self.disk.check(&self.files)?;
        let _live = self.owner.live()?;
        ensure!(
            selected.len() <= self.files.len(),
            "too many requested project files"
        );
        let mut seen = BTreeSet::new();
        let mut files = Vec::with_capacity(selected.len());
        for name in selected {
            ensure!(seen.insert(name), "duplicate worker observation");
            let file = self
                .files
                .get(name)
                .context("worker scope is outside the approved project selection")?;
            files.push(ProjectFile {
                name: name.clone(),
                file_id: file.id,
                version: file.number,
                sha256: file_digest(file.bytes.as_deref(), file.executable),
                text: file.bytes.clone(),
                executable: file.executable,
                mode_change_allowed: file.mode_change_allowed,
                deletion_allowed: file.deletion_allowed,
            });
        }
        Ok(ProjectObservation {
            owner: Arc::clone(&self.owner),
            files,
        })
    }

    /// The native run owner serializes this call. Validate every proposal
    /// against its own admitted observation and the current file version; no
    /// partial changes and no fallback on conflict. A disjoint completion can
    /// succeed even if a different file advanced the global revision.
    pub fn accept_edits(
        &mut self,
        observation: ProjectObservation,
        edits: Vec<ProjectEdit>,
        cancel: &CancellationToken,
    ) -> Result<ProjectEditReceipt> {
        self.accept_edits_bound(observation, edits, cancel, None)
    }

    pub(super) fn accept_native_worker_edits(
        &mut self,
        observation: ProjectObservation,
        edits: Vec<ProjectEdit>,
        cancel: &CancellationToken,
        publication: &crate::session::client::NativeRolePublication,
    ) -> Result<ProjectEditReceipt> {
        self.accept_edits_bound(observation, edits, cancel, Some(publication))
    }

    fn accept_edits_bound(
        &mut self,
        observation: ProjectObservation,
        edits: Vec<ProjectEdit>,
        cancel: &CancellationToken,
        publication: Option<&crate::session::client::NativeRolePublication>,
    ) -> Result<ProjectEditReceipt> {
        ensure!(
            Arc::ptr_eq(&self.owner, &observation.owner),
            "foreign worker observation"
        );
        ensure!(!cancel.is_cancelled(), "project execution cancelled");
        let live = self.owner.live()?;
        if let Some(stamp) = publication {
            stamp
                .commit(cancel, || ())
                .map_err(|(_, reason)| anyhow::anyhow!(reason))?;
        }
        drop(live);
        ensure!(edits.len() <= observation.files.len(), "too many edits");
        self.disk.check(&self.files)?;
        let mut next = self.files.clone();
        let mut seen = BTreeSet::new();
        let mut changed = Vec::new();
        for edit in edits {
            ensure!(seen.insert(edit.name.clone()), "duplicate project edit");
            let old = observation
                .files
                .iter()
                .find(|f| f.name == edit.name)
                .context("edit outside worker observation")?;
            ensure!(
                old.file_id == edit.file_id && old.version == edit.version,
                "edit identity or version does not match its host-issued observation"
            );
            ensure!(
                old.sha256 == edit.before_sha256,
                "edit before-image does not match its host-issued observation"
            );
            let current = next
                .get_mut(&edit.name)
                .context("file is not in the private tree")?;
            ensure!(
                current.id == old.file_id
                    && current.number == old.version
                    && current.bytes == old.text
                    && current.executable == old.executable,
                "project file changed; request a fresh observation"
            );
            ensure!(
                edit.text.as_deref().is_none_or(storage::safe_text),
                "edit exceeds the approved plain text bounds"
            );
            ensure!(
                edit.text.is_some() || current.bytes.is_none() || current.deletion_allowed,
                "deletion is outside the approved project scope"
            );
            let executable = edit.executable.unwrap_or(current.executable);
            ensure!((executable == current.executable || current.mode_change_allowed)
                && (edit.text.is_some() || edit.executable.is_none()),
                "executable mode change is outside the approved project scope or targets an absent file");
            if current.bytes != edit.text || current.executable != executable {
                current.number = current
                    .number
                    .checked_add(1)
                    .context("file version exhausted")?;
                current.bytes = edit.text;
                current.executable = executable;
                changed.push(edit.name);
            }
        }
        ensure!(
            next.values()
                .map(|v| v.bytes.as_ref().map_or(0, String::len))
                .sum::<usize>()
                <= MAX_TREE_BYTES,
            "project tree byte budget exceeded"
        );
        if !changed.is_empty() {
            self.install_version(next, cancel, publication)?;
        } else {
            let _live = self.owner.live()?;
            ensure!(!cancel.is_cancelled(), "project execution cancelled");
            if let Some(stamp) = publication {
                stamp
                    .commit(cancel, || ())
                    .map_err(|(_, reason)| anyhow::anyhow!(reason))?;
            }
        }
        changed.sort_unstable();
        Ok(ProjectEditReceipt {
            revision: self.revision,
            changed_files: changed,
            tree_sha256: self.tree_sha256(),
        })
    }

    fn install_version(
        &mut self,
        next: BTreeMap<String, Version>,
        cancel: &CancellationToken,
        publication: Option<&crate::session::client::NativeRolePublication>,
    ) -> Result<()> {
        ensure!(
            version_paths_have_no_descendants(&next),
            "private revision contains conflicting file ancestry"
        );
        let revision = self
            .revision
            .checked_add(1)
            .filter(|&n| n <= MAX_REVISIONS)
            .context("project revision budget exceeded")?;
        let staged = storage::PrivateDiskTree::stage(&self.placement, &next, cancel)?;
        // Check the prior tree and the staged tree before the single
        // owner advances its authoritative revision. Cancelled staging
        // never replaces a previously accepted revision.
        self.disk.check(&self.files)?;
        staged.check(&next)?;
        #[cfg(all(test, target_os = "linux"))]
        if publication.is_some() {
            if let Some(before_install) = self.before_native_install.take() {
                before_install();
            }
        }
        let next_index = HostVersionIndex::capture(revision, &next);
        let mut pending = Some((staged, next, next_index));
        let mut retired = None;
        let owner = Arc::clone(&self.owner);
        let mut live = owner.live()?;
        ensure!(!cancel.is_cancelled(), "project execution cancelled");
        let mut install = || {
            // The closure borrows pending; declining publication cannot
            // drop a disk tree while the short owner/session locks are held.
            let (staged, next, index) = pending.take().expect("one staged private revision");
            retired = Some(std::mem::replace(&mut self.disk, staged));
            self.files = next;
            self.revision = revision;
            live.current = Some(index);
        };
        let installed = if let Some(stamp) = publication {
            stamp
                .commit(cancel, install)
                .map_err(|(_, reason)| anyhow::anyhow!(reason))
        } else {
            install();
            Ok(())
        };
        drop(live);
        // Both rejected staging and old accepted disk cleanup are outside
        // the owner/session gates, even if revocation preceded the swap.
        drop(pending);
        drop(retired);
        installed
    }

    /// A complete, Git-compatible replacement patch. Unlike display-oriented
    /// excerpts this preserves CRLF, UTF-8,
    /// empty files and lack of a final newline, without truncating changes.
    pub fn review_input(&self) -> Result<ProjectReview> {
        self.disk.check(&self.files)?;
        let _live = self.owner.live()?;
        let mut patch = String::new();
        let mut files = Vec::new();
        for (name, current) in &self.files {
            let before = &self.baseline[name];
            let changed = before.bytes != current.bytes
                || (current.bytes.is_some() && before.executable != current.executable);
            if changed {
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
        Ok(ProjectReview {
            owner: Arc::clone(&self.owner),
            revision: self.revision,
            tree_sha256: self.tree_sha256(),
            patch,
            files,
        })
    }

    /// Capture a bounded immutable checker job from the host's current
    /// private version. This does not execute a checker; it owns only the
    /// already approved finite snapshot and pinned private placement.
    pub(super) fn prepare_check_job(&self, cancel: &CancellationToken) -> Result<ProjectCheckJob> {
        self.disk.check(&self.files)?;
        let _live = self.owner.live()?;
        ensure!(!cancel.is_cancelled(), "project verification cancelled");
        let session = self.native_session_revocation();
        ensure!(
            session.as_ref().is_none_or(|token| !token.is_cancelled()),
            "native check session changed"
        );
        Ok(ProjectCheckJob {
            owner: Arc::clone(&self.owner),
            revision: self.revision,
            digest: self.tree_sha256(),
            files: self.files.clone(),
            placement: Arc::clone(&self.placement),
            session,
            retention: retention::CheckRetention::default(),
        })
    }

    /// Only the current owner may turn a joined checker completion into
    /// evidence. No stale job, selected-file mutation or cancelled check
    /// can become the independent review's accepted receipt.
    pub(super) fn accept_check_job(
        &self,
        completed: CompletedProjectCheck,
        cancel: &CancellationToken,
    ) -> Result<ProjectCheckReceipt> {
        ensure!(
            completed.evidence.is_enrolled(),
            "checker completion provenance is not enrolled"
        );
        if self
            .builtin_checks
            .iter()
            .any(builtin_check::BuiltinProjectCheck::is_oms_login)
            || completed.evidence == ProjectCheckEvidence::FixedOmsLogin
        {
            let [recipe] = self.builtin_checks.as_slice() else {
                anyhow::bail!("fixed OMS login receipt cannot cover additional files or checks");
            };
            let planned = recipe.planned();
            ensure!(
                recipe.is_oms_login()
                    && completed.evidence == ProjectCheckEvidence::FixedOmsLogin
                    && completed.session.is_some()
                    && completed.deadline.is_some()
                    && matches!(completed.checks.as_slice(), [actual] if
                        planned.name == actual.name && planned.command == actual.command
                        && matches!(actual.status, super::CheckStatus::Passed | super::CheckStatus::Failed)),
                "fixed OMS login requires a joined host receipt for its only enrolled overlay"
            );
            recipe.check_selected(self)?;
        }
        if self
            .builtin_checks
            .iter()
            .any(builtin_check::BuiltinProjectCheck::is_approved_native)
            || completed.evidence == ProjectCheckEvidence::ApprovedNativeCases
        {
            let [recipe] = self.builtin_checks.as_slice() else {
                anyhow::bail!("approved native case evidence requires one selected recipe");
            };
            let planned = recipe.planned();
            ensure!(
                recipe.is_approved_native()
                    && completed.evidence == ProjectCheckEvidence::ApprovedNativeCases
                    && completed.session.is_some()
                    && completed.deadline.is_some()
                    && matches!(completed.checks.as_slice(), [actual] if
                        planned.name == actual.name && planned.command == actual.command
                        && matches!(actual.status, super::CheckStatus::Passed | super::CheckStatus::Failed)),
                "approved native case evidence must come from the matching joined host check"
            );
            recipe.check_selected(self)?;
        }
        let retained = if completed.evidence == ProjectCheckEvidence::SyntheticTypedFixture {
            format!("; {}", completed.retention.note())
        } else {
            String::new()
        };
        self.disk
            .check(&self.files)
            .with_context(|| format!("private check acceptance failed{retained}"))?;
        let _live = self
            .owner
            .live()
            .with_context(|| format!("private check acceptance failed{retained}"))?;
        ensure!(
            Arc::ptr_eq(&self.owner, &completed.owner)
                && self.revision == completed.revision
                && self.tree_sha256() == completed.digest
                && !cancel.is_cancelled()
                && !completed.operation.is_cancelled()
                && completed
                    .deadline
                    .as_ref()
                    .is_none_or(|deadline| !deadline.expired())
                && completed
                    .session
                    .as_ref()
                    .is_none_or(|token| !token.is_cancelled()),
            "native checker completion no longer matches the current private revision/session{retained}"
        );
        Ok(ProjectCheckReceipt {
            owner: completed.owner,
            revision: completed.revision,
            digest: completed.digest,
            checks: completed.checks,
            evidence: completed.evidence,
        })
    }

    /// Convenience for existing data-only fixtures. The product scheduler
    /// uses the same owned job and rechecks it after joined execution.
    pub fn verify_current<V: ProjectLocalVerifier>(
        &self,
        verifier: &mut V,
        cancel: &CancellationToken,
    ) -> Result<ProjectCheckReceipt> {
        ensure!(cfg!(test), "synthetic checker fixtures are not enrolled");
        let job = self.prepare_check_job(cancel)?;
        let completed = job.run_fixture(verifier, cancel, None, None)?;
        self.accept_check_job(completed, cancel)
    }

    pub(super) fn validate_reviewer_evidence(&self, receipt: &ProjectCheckReceipt) -> Result<()> {
        ensure!(
            receipt.evidence.is_enrolled(),
            "real native checker evidence is not enrolled for independent reviewer approval"
        );
        ensure!(
            Arc::ptr_eq(&self.owner, &receipt.owner)
                && self.revision == receipt.revision
                && self.tree_sha256() == receipt.digest
                && !receipt.checks.is_empty(),
            "reviewer check evidence is empty, foreign or belongs to an older private revision"
        );
        self.disk.check(&self.files)?;
        drop(self.owner.live()?);
        Ok(())
    }

    /// Immutable disclosure of current host-issued records. Unlike a check
    /// receipt, this read-only view cannot authorize a reviewed artifact.
    pub(super) fn reviewer_disclosure(
        &self,
        receipts: &[&ProjectCheckReceipt],
    ) -> Result<ProjectCheckDisclosure> {
        ensure!(
            !receipts.is_empty(),
            "no current host check receipt for independent review"
        );
        let evidence = receipts[0].evidence;
        let mut checks = Vec::new();
        for receipt in receipts {
            self.validate_reviewer_evidence(receipt)?;
            ensure!(
                receipt.evidence == evidence,
                "verification evidence mixed checker authority"
            );
            checks.extend_from_slice(receipt.checks());
        }
        ensure!(
            !checks.is_empty() && checks.len() <= 32,
            "invalid independent review evidence count"
        );
        Ok(ProjectCheckDisclosure {
            owner: Arc::clone(&self.owner),
            revision: self.revision,
            digest: self.tree_sha256(),
            checks,
            evidence,
        })
    }

    pub(super) fn validate_check_disclosure(
        &self,
        disclosure: &ProjectCheckDisclosure,
    ) -> Result<()> {
        ensure!(
            disclosure.evidence.is_enrolled()
                && Arc::ptr_eq(&self.owner, &disclosure.owner)
                && self.revision == disclosure.revision
                && self.tree_sha256() == disclosure.digest
                && !disclosure.checks.is_empty(),
            "the reviewer disclosure lacks current enrolled host check evidence"
        );
        self.disk.check(&self.files)?;
        drop(self.owner.live()?);
        Ok(())
    }

    pub(super) fn combine_checks(
        &self,
        receipts: Vec<ProjectCheckReceipt>,
    ) -> Result<ProjectCheckReceipt> {
        self.disk.check(&self.files)?;
        let _live = self.owner.live()?;
        let digest = self.tree_sha256();
        let evidence = receipts.first().context("no check receipts")?.evidence;
        ensure!(evidence.is_enrolled(), "checker provenance is not enrolled");
        let mut checks = Vec::new();
        for receipt in receipts {
            ensure!(
                Arc::ptr_eq(&receipt.owner, &self.owner)
                    && receipt.revision == self.revision
                    && receipt.digest == digest
                    && receipt.evidence == evidence,
                "verification evidence crossed project revisions or check authority"
            );
            checks.extend(receipt.checks);
        }
        Ok(ProjectCheckReceipt {
            owner: Arc::clone(&self.owner),
            revision: self.revision,
            digest,
            checks,
            evidence,
        })
    }

    pub(super) fn accept_review(
        &self,
        accepted: super::orchestrator::project_execution::AcceptedIndependentReview,
        checked: ProjectCheckReceipt,
    ) -> Result<ReviewedProjectPatch> {
        ensure!(
            checked.evidence.is_enrolled(),
            "real project export requires independently enrolled native verification evidence"
        );
        let (review, verdict) = accepted.into_parts();
        self.disk.check(&self.files)?;
        let _live = self.owner.live()?;
        ensure!(
            self.is_review_current(&review)
                && Arc::ptr_eq(&checked.owner, &self.owner)
                && checked.revision == self.revision
                && checked.digest == self.tree_sha256(),
            "review or verification belongs to an older or different project revision"
        );
        ensure!(
            verdict.approved
                && !verdict.has_blocking_findings()
                && !checked.checks.is_empty()
                && checked
                    .checks
                    .iter()
                    .all(|check| check.status == super::CheckStatus::Passed),
            "independent review or required verification is incomplete"
        );
        Ok(ReviewedProjectPatch {
            review: Arc::new(review),
            exported: Arc::new(Mutex::new(false)),
        })
    }

    fn is_review_current(&self, review: &ProjectReview) -> bool {
        Arc::ptr_eq(&self.owner, &review.owner)
            && self.revision == review.revision
            && self.tree_sha256() == review.tree_sha256
    }

    pub(super) fn prepare_export(&self) -> Result<(String, std::path::PathBuf)> {
        self.placement.prepare_export_name()
    }

    pub(super) fn confirm_export(
        &self,
        offer: PrivateProjectPatchOffer,
    ) -> Result<ApprovedProjectPatch> {
        self.check_reviewed(&offer.reviewed)?;
        let live = self.owner.live()?;
        let mut exported = offer.reviewed.export_state()?;
        ensure!(!*exported, "this reviewed patch has already been exported");
        let sha256 = offer.digest();
        let export = storage::PrivateDiskTree::export_patch(
            &self.placement,
            &offer.destination_name,
            offer.patch(),
        )?;
        *exported = true;
        drop(exported);
        drop(live);
        Ok(ApprovedProjectPatch {
            patch: offer.reviewed.review.patch.clone(),
            sha256,
            destination: offer.destination,
            export,
        })
    }

    pub(super) fn check_reviewed(&self, reviewed: &ReviewedProjectPatch) -> Result<()> {
        self.disk.check(&self.files)?;
        let _live = self.owner.live()?;
        ensure!(
            self.is_review_current(&reviewed.review),
            "reviewed patch is no longer current"
        );
        ensure!(
            !*reviewed.export_state()?,
            "this reviewed patch has already been exported"
        );
        Ok(())
    }
}

/// Host-owned exact-version input. It can outlive a short execution-state
/// borrow, but it carries no permission to start an external command.
pub(super) struct ProjectCheckJob {
    owner: Arc<ProjectGate>,
    revision: u64,
    digest: String,
    files: BTreeMap<String, Version>,
    placement: Arc<storage::ProjectPlacement>,
    session: Option<CancellationToken>,
    retention: retention::CheckRetention,
}

/// The exact absolute execution deadline survives dispatch, execution, join,
/// and final host receipt acceptance. Only the fixed OMS login recipe has a
/// separately approved, longer execution window after the short launch gate.
pub(super) struct CheckDeadline {
    expires: std::time::Instant,
    #[cfg(all(test, target_os = "linux"))]
    controlled: Option<Arc<FixtureCheckClock>>,
}
impl CheckDeadline {
    pub(super) fn new(expires: std::time::Instant) -> Self {
        Self {
            expires,
            #[cfg(all(test, target_os = "linux"))]
            controlled: None,
        }
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn expires_at(&self) -> std::time::Instant {
        self.expires
    }
    pub(super) fn expired(&self) -> bool {
        #[cfg(all(test, target_os = "linux"))]
        if self
            .controlled
            .as_ref()
            .is_some_and(|clock| clock.expired.load(std::sync::atomic::Ordering::Acquire))
        {
            return true;
        }
        std::time::Instant::now() >= self.expires
    }
    async fn wait_expired(&self) {
        if self.expired() {
            return;
        }
        #[cfg(all(test, target_os = "linux"))]
        if let Some(clock) = &self.controlled {
            tokio::select! {
                ()=tokio::time::sleep_until(tokio::time::Instant::from_std(self.expires))=>{},
                ()=clock.wake.notified()=>{},
            }
            return;
        }
        tokio::time::sleep_until(tokio::time::Instant::from_std(self.expires)).await;
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn controlled(expires: std::time::Instant) -> (Self, Arc<FixtureCheckClock>) {
        let clock = Arc::new(FixtureCheckClock {
            expired: std::sync::atomic::AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
        });
        (
            Self {
                expires,
                controlled: Some(Arc::clone(&clock)),
            },
            clock,
        )
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(super) struct FixtureCheckClock {
    expired: std::sync::atomic::AtomicBool,
    wake: tokio::sync::Notify,
}
#[cfg(all(test, target_os = "linux"))]
impl FixtureCheckClock {
    pub(super) fn expire(&self) {
        self.expired
            .store(true, std::sync::atomic::Ordering::Release);
        self.wake.notify_one();
    }
}

pub(super) struct CompletedProjectCheck {
    owner: Arc<ProjectGate>,
    revision: u64,
    digest: String,
    session: Option<CancellationToken>,
    operation: CancellationToken,
    deadline: Option<CheckDeadline>,
    retention: retention::CheckRetention,
    evidence: ProjectCheckEvidence,
    checks: Vec<CheckRecord>,
}

impl ProjectCheckJob {
    pub(super) fn run_fixture<V: ProjectLocalVerifier>(
        self,
        verifier: &mut V,
        cancel: &CancellationToken,
        reserved_output: Option<&std::path::Path>,
        deadline: Option<CheckDeadline>,
    ) -> Result<CompletedProjectCheck> {
        ensure!(cfg!(test), "native verifier execution is not enrolled");
        let stopping = ProjectCheckCancellation {
            owner: &self.owner.stopped,
            external: cancel,
            session: self.session.as_ref(),
            deadline: deadline.as_ref(),
        };
        ensure!(!stopping.is_cancelled(), "project verification cancelled");
        let retention = self.retention.clone();
        let result = (|| -> Result<Vec<CheckRecord>> {
            let check_tree = storage::PrivateDiskTree::stage_observed(
                &self.placement,
                &self.files,
                cancel,
                &retention.source,
            )?;
            ensure!(!stopping.is_cancelled(), "project verification cancelled");
            let output_tree = if let Some(target) = reserved_output {
                storage::PrivateDiskTree::stage_fixture_output(
                    &self.placement,
                    target,
                    cancel,
                    &retention.output,
                )?
            } else {
                storage::PrivateDiskTree::stage_observed(
                    &self.placement,
                    &BTreeMap::new(),
                    cancel,
                    &retention.output,
                )?
            };
            let checked = (|| -> Result<Vec<CheckRecord>> {
                let mut input = ProjectCheckInput {
                    files: &self.files,
                    output: output_tree,
                    written: 0,
                    output_files: 0,
                    #[cfg(all(test, target_os = "linux"))]
                    source_fixture: &check_tree,
                };
                ensure!(!stopping.is_cancelled(), "project verification cancelled");
                let checks = verifier.verify(&mut input, &stopping)?;
                drop(input);
                check_tree.check_selected(&self.files)?;
                let live = self.owner.live()?;
                ensure!(!stopping.is_cancelled(), "project verification cancelled");
                drop(live);
                Ok(checks)
            })();
            let mut checks = checked?;
            for record in &mut checks {
                let _ = write!(
                    record.output,
                    "\n{}. Automatic deletion ownership unproven.",
                    retention.note()
                );
            }
            Ok(checks)
        })();
        let checks = result.with_context(|| retention.note())?;
        Ok(CompletedProjectCheck {
            owner: self.owner,
            revision: self.revision,
            digest: self.digest,
            session: self.session,
            operation: cancel.clone(),
            deadline,
            retention,
            evidence: ProjectCheckEvidence::SyntheticTypedFixture,
            checks,
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn retention_probe(&self) -> retention::CheckRetention {
        self.retention.clone()
    }

    pub(super) fn run_id(&self) -> &str {
        self.owner.run_id()
    }
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }
    pub(super) fn tree_sha256(&self) -> &str {
        &self.digest
    }
    pub(super) fn selected_files(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }
    pub(super) fn session_revocation(&self) -> Option<CancellationToken> {
        self.session.clone()
    }
    pub(super) fn ensure_current(&self, tree: &PrivateProjectWorktree) -> Result<()> {
        ensure!(
            tree.owns_gate(&self.owner)
                && tree.revision() == self.revision
                && tree.tree_sha256() == self.digest
                && self
                    .session
                    .as_ref()
                    .is_none_or(|session| !session.is_cancelled()),
            "checker approval belongs to another private revision/session"
        );
        tree.disk.check(&tree.files)?;
        drop(tree.owner.live()?);
        Ok(())
    }
}

/// Explicit provenance: synthetic typed fixture results must never stand in
/// for a real native read-only-source, writable-output sandbox receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectCheckEvidence {
    SyntheticTypedFixture,
    /// Actual host-enrolled checks on the selected immutable revision.
    /// Each command identifies its JSON or pure JS recipe. This authority
    /// never stands in for fixture or native OS-process evidence.
    BuiltinHostChecks,
    /// A joined fixed-worker application result on one explicitly admitted
    /// immutable prefs.rs overlay and a pinned public OMS image. No other
    /// checkout file, native command or arbitrary project was exercised.
    FixedOmsLogin,
    /// Joined, isolated offline cases of precisely one user-declared
    /// program/argv/runtime/selected-input/oracle manifest. Not a claim
    /// about any other application behavior, environment or command.
    ApprovedNativeCases,
}
impl ProjectCheckEvidence {
    fn is_enrolled(self) -> bool {
        match self {
            Self::SyntheticTypedFixture => cfg!(test),
            Self::BuiltinHostChecks | Self::FixedOmsLogin | Self::ApprovedNativeCases => true,
        }
    }
}

/// Host-issued read-only check disclosure. It is intentionally not a
/// ProjectCheckReceipt and no reviewed-patch API accepts it.
pub(super) struct ProjectCheckDisclosure {
    owner: Arc<ProjectGate>,
    revision: u64,
    digest: String,
    checks: Vec<CheckRecord>,
    evidence: ProjectCheckEvidence,
}

impl ProjectCheckDisclosure {
    pub(super) fn checks(&self) -> &[CheckRecord] {
        &self.checks
    }
    pub(super) fn evidence(&self) -> ProjectCheckEvidence {
        self.evidence
    }
}

/// Receipt associated with this exact projected tree and evidence provenance.
pub struct ProjectCheckReceipt {
    owner: Arc<ProjectGate>,
    revision: u64,
    digest: String,
    checks: Vec<CheckRecord>,
    evidence: ProjectCheckEvidence,
}
impl ProjectCheckReceipt {
    pub fn evidence(&self) -> ProjectCheckEvidence {
        self.evidence
    }
    pub fn checks(&self) -> &[CheckRecord] {
        &self.checks
    }
}

/// Cancellation from either the native owner or the current check.
pub struct ProjectCheckCancellation<'a> {
    owner: &'a CancellationToken,
    external: &'a CancellationToken,
    session: Option<&'a CancellationToken>,
    deadline: Option<&'a CheckDeadline>,
}
impl ProjectCheckCancellation<'_> {
    pub fn is_cancelled(&self) -> bool {
        self.owner.is_cancelled()
            || self.external.is_cancelled()
            || self.session.is_some_and(CancellationToken::is_cancelled)
            || self.deadline.is_some_and(CheckDeadline::expired)
    }
    pub async fn cancelled(&self) {
        tokio::select! {
            () = self.owner.cancelled() => {},
            () = self.external.cancelled() => {},
            () = async {
                if let Some(session)=self.session{session.cancelled().await;}else{std::future::pending::<()>().await;}
            } => {},
            ()=async{
                if let Some(deadline)=self.deadline{deadline.wait_expired().await;}else{std::future::pending::<()>().await;}
            }=>{}
        }
    }
}

/// Data-only immutable check input without a project filesystem capability.
///
/// A trusted typed fixture
/// can read exactly the approved revision and create only bounded ordinary
/// data output in a detached directory. This is not an OS sandbox for arbitrary
/// executable commands and does not authorize a release checker.
pub struct ProjectCheckInput<'a> {
    files: &'a BTreeMap<String, Version>,
    output: storage::PrivateDiskTree,
    written: usize,
    output_files: usize,
    #[cfg(all(test, target_os = "linux"))]
    source_fixture: &'a storage::PrivateDiskTree,
}
impl ProjectCheckInput<'_> {
    /// Explicit absent slots return None; unselected names return an error.
    pub fn read_selected(&self, name: &str) -> Result<Option<&str>> {
        Ok(self
            .files
            .get(name)
            .context("check source is outside selected revision")?
            .bytes
            .as_deref())
    }

    /// Bounded generated text output does not change any source input and is
    /// retained privately rather than copied or applied to the reviewed project.
    pub fn write_output(&mut self, name: &str, text: &str) -> Result<()> {
        ensure!(
            storage::safe_relative_name(name)
                && storage::safe_text(text)
                && self.output_files < MAX_FILES
                && text.len() <= MAX_TREE_BYTES - self.written,
            "fixture output is outside the admitted ordinary data bounds"
        );
        // Failed partial writes can also retain bytes/directories. Charge
        // the bounded attempt first; refusal never makes space reusable.
        self.written += text.len();
        self.output_files += 1;
        self.output.write_check_output(name, text)?;
        Ok(())
    }

    // Only adversarial synthetic tests can inspect the private physical
    // paths to prove post-check tampering is rejected. A release role has
    // no such interface and receives no native receipt.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture_source_path(&self) -> &std::path::Path {
        self.source_fixture.host_root()
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture_output_path(&self) -> &std::path::Path {
        self.output.host_root()
    }
}

/// Trusted synthetic data-only checker. No production OS check issuer exists.
pub trait ProjectLocalVerifier {
    fn verify(
        &mut self,
        input: &mut ProjectCheckInput<'_>,
        cancel: &ProjectCheckCancellation<'_>,
    ) -> Result<Vec<CheckRecord>>;
}

/// Export only after trusted native code accepts a current complete review
/// and actual passed check evidence. Does not overwrite the original project.
pub struct ReviewedProjectPatch {
    review: Arc<ProjectReview>,
    exported: Arc<Mutex<bool>>,
}
impl ReviewedProjectPatch {
    pub(super) fn for_offer(&self) -> Self {
        Self {
            review: Arc::clone(&self.review),
            exported: Arc::clone(&self.exported),
        }
    }
    fn export_state(&self) -> Result<std::sync::MutexGuard<'_, bool>> {
        self.exported
            .lock()
            .map_err(|_| anyhow::anyhow!("private reviewed patch state unavailable"))
    }
}

/// New native confirmation for a complete current patch. Its immutable
/// bytes—not a generated summary—are the content the frontend must show.
pub struct PrivateProjectPatchOffer {
    pub(super) epoch: Arc<()>,
    pub(super) reviewed: ReviewedProjectPatch,
    pub(super) code: String,
    pub(super) destination_name: String,
    pub(super) destination: std::path::PathBuf,
}
impl PrivateProjectPatchOffer {
    pub fn destination(&self) -> &std::path::Path {
        &self.destination
    }
    pub fn patch(&self) -> &str {
        self.reviewed.review.patch()
    }
    pub fn digest(&self) -> String {
        digest(self.patch().as_bytes())
    }
    pub fn revision(&self) -> u64 {
        self.reviewed.review.revision()
    }
    pub fn code(&self) -> &str {
        &self.code
    }
}

/// Explicitly approved data-only export.
///
/// The application never runs Git apply or writes the original checkout.
/// Outside editors are not governed by this revision gate; the operator
/// can save or reconcile the patch independently.
pub struct ApprovedProjectPatch {
    patch: String,
    sha256: String,
    destination: std::path::PathBuf,
    export: storage::PrivateDiskTree,
}
impl ApprovedProjectPatch {
    pub fn text(&self) -> &str {
        &self.patch
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn destination(&self) -> &std::path::Path {
        debug_assert_eq!(self.destination.parent(), Some(self.export.host_root()));
        &self.destination
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn discard_fixture(self) {
        self.export.discard_confirmed_fixture(&self.patch);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
#[cfg(all(test, not(target_os = "linux")))]
#[test]
fn project_worktree_refuses_platform_without_owner_only_creation() {
    assert!(PrivateProjectWorktree::ensure_supported_platform().is_err());
}
