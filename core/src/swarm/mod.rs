//! Frontend-agnostic `/swarm` orchestration.
//!
//! Multi-worker planning, serialized overlapping writes, fresh independent
//! review, verification checks, bounded repair rounds, per-role model routing,
//! cost presets, and shared message board.
//!
//! The injection APIs accept trusted caller implementations:
//! ```
//! use sakanacode_core::swarm::{benchmark, orchestrator, start_swarm_with_backend};
//! let _ = start_swarm_with_backend;
//! let _: Option<&dyn orchestrator::SwarmBackend> = None;
//! let _: Option<&dyn benchmark::SingleAgentRunner> = None;
//! ```
//! The unrestricted stock adapters are unit-test fixtures, not library APIs:
//! ```compile_fail
//! let _: Option<&sakanacode_core::swarm::AgentSwarmBackend> = None;
//! ```
//! ```compile_fail
//! let _: Option<&sakanacode_core::swarm::orchestrator::AgentSwarmBackend> = None;
//! ```
//! ```compile_fail
//! let _: Option<&sakanacode_core::swarm::benchmark::AgentSingleAgentRunner> = None;
//! ```

mod anthropic_role;
/// Shared ledger request cap for a user-approved native project run.
pub(in crate::swarm) const BUILTIN_ROLE_PAIRS: u32 = 32;

pub mod benchmark;
pub mod board;
pub mod config;
pub mod events;
pub(crate) mod headless_metadata;
mod headless_profile;
mod london_role;
pub mod native_disclosure;
#[cfg(target_os = "linux")]
pub mod native_headless;
pub mod orchestrator;
mod project_tree;
mod sqlite_authority;
pub mod workspace;

#[cfg(test)]
mod tests;

pub use crate::client::restricted_budget::{
    ProviderAttemptUsage, ProviderRoleResult, ProviderRunBalance, ProviderRunLimits,
    ProviderUnconfirmedUsage,
};
pub use board::{BoardEntry, BoardEntryKind, MessageBoard, NewBoardEntry};
pub use config::{
    parse_swarm_slash_args, resolve_limits, resolve_role_assignments,
    resolve_role_assignments_with_providers, ModelPricing, PauseReason, PresetLimits,
    ResolvedAssignments, RoleAssignment, RoleExecutionKind, RoleModelsConfig, RoleUsage,
    SwarmPreset, SwarmRole, SwarmRunOverrides, SwarmSlashAction, SwarmUserConfig, UsageSummary,
};
pub use events::{
    CheckRecord, CheckStatus, FindingSeverity, PlannedCheck, PlannedTask, ReviewFinding,
    ReviewVerdict, RosterEntry, SwarmEvent, SwarmOutcome, SwarmPlan, SwarmReport, TaskRecord,
    TaskStatus, WorkerState,
};
pub use headless_metadata::SavedModelSelection;
pub use headless_profile::NativeHeadlessProfile;
pub use orchestrator::{
    is_inside_swarm, run_swarm_to_completion, start_swarm, start_swarm_with_backend,
    ApprovedRoleConsent, AuthorizedProjectRoute, BackendError, BoxFuture, CallUsage, PlanOutput,
    PrivateScratchOffer, ProviderRoleOffer, ProviderRoleRequest, ReviewInput, ReviewOutput,
    StepError, SwarmBackend, SwarmHandle, SwarmHostIntake, SwarmRequest, SwarmSnapshot,
    VerifyOutput, WorkerInput, WorkerOutput, SWARM_ENV_GUARD,
};
pub use orchestrator::{
    native_checker_broker, native_worker_broker, BuiltinProjectBrokerHost, BuiltinProjectPreflight,
    BuiltinProjectRequest, NativeApprovalRetirement, NativeApprovalWatch,
    NativeBuiltinCheckerDispatch, NativeBuiltinCheckerOffer, NativeCheckerBrokerHost,
    NativeCheckerBrokerOffer, NativeCheckerBrokerRegistration, NativeCheckerBrokerRequest,
    NativeDecisionBrokerDispatch, NativeDecisionBrokerOffer, NativeDecisionBrokerRequest,
    NativeProjectBrokerRequest, NativeProjectDecisionConsent, NativeProjectDecisionOffer,
    NativeProjectDecisionResult, NativeProjectDecisionSettings, NativeProjectReviewAnalysis,
    NativeProjectWorkerConsent, NativeProjectWorkerContractor, NativeProjectWorkerOffer,
    NativeProjectWorkerSettings, NativeReviewerRequest, NativeRoleCompletion,
    NativeWorkerBrokerDispatch, NativeWorkerBrokerHost, NativeWorkerBrokerOffer,
    NativeWorkerBrokerRegistration, NativeWorkerBrokerRequest,
};
#[cfg(feature = "private-committed-source")]
pub use orchestrator::{
    CommittedGitObjects, PrivateSourceImportOffer, PrivateSourceImportPermit,
    PrivateSourceImportReceipt, PrivateSourceSelection,
};
pub use project_tree::builtin_check::{BuiltinCheckOffer, BuiltinCheckPermit, BuiltinProjectCheck};
pub use project_tree::native_check::{
    NativeCheckOffer, NativeCheckPermit, NativeCheckRecipe, NativeCheckRegistration,
    NativeCheckRegistrationOffer,
};
pub use project_tree::{
    ApprovedProjectPatch, PrivateProjectOffer, PrivateProjectPatchOffer, PrivateProjectWorktree,
    ProjectCheckCancellation, ProjectCheckEvidence, ProjectCheckInput, ProjectCheckReceipt,
    ProjectEdit, ProjectEditReceipt, ProjectFile, ProjectLocalVerifier, ProjectObservation,
    ProjectReview, ProjectSelection, ReviewedProjectPatch,
};
pub use workspace::{WorkspaceDiff, WorkspaceSnapshot, WriteContention, WriteCoordinator};

/// Local metadata-only eligibility for the already enrolled counted native
/// project route. Does not read a key, send a request or authorize a role.
pub fn counted_project_profile_supported(provider: &crate::providers::Provider) -> bool {
    provider.preset == Some(crate::providers::Preset::OpenAi)
        && provider.resolved_base_url() == crate::client::restricted_budget::AUTHORITY
}

/// Metadata-only admission before CLI profile/credential reads or file logging.
///
/// Source files and private host storage are distinct even through existing
/// symlinks. The project may live below HOME or the system temporary directory,
/// but must never contain either, or overlap the dedicated profile directory.
/// This is a startup separation check, not a new filesystem grant.
pub fn validate_native_headless_storage(project: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::{ensure, Context};
    let original = project
        .canonicalize()
        .context("blocked: source project unavailable")?;
    ensure!(
        original.is_dir(),
        "blocked: source project is not a directory"
    );
    validate_native_layout(&original)
}

/// The caller supplies a canonical ancestor plus a fixed, single, opaque
/// child name. Check every independent host storage path before creating a
/// source, not just after a temporary directory already exists.
fn validate_native_layout(original: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::{ensure, Context as _};
    use std::path::{Path, PathBuf};
    let resolve = |path: &Path| -> anyhow::Result<PathBuf> {
        let absolute = std::path::absolute(path)?;
        crate::pathutils::resolve_symlinks(&absolute)
            .context("blocked: cannot establish separate native host storage")
    };
    let home = resolve(&std::env::home_dir().context("blocked: no local home profile")?)?;
    let config = resolve(
        &crate::project_config::global_config_dir()
            .context("blocked: no separate OMS profile directory")?,
    )?;
    let temporary = resolve(&std::env::temp_dir())?;
    ensure!(
        !home.starts_with(original)
            && !temporary.starts_with(original)
            && !config.starts_with(original)
            && !original.starts_with(&config),
        "blocked: native host storage overlaps the source project; no provider request"
    );
    // Fixed paths read by the enrolled OpenAI profile, registry admission and
    // local swarm settings. Refuse an alias back into the project as well;
    // merely comparing the top-level profile directory is insufficient.
    for name in [
        "state.json",
        "config.toml",
        "providers.json",
        "credentials.json",
        "enabled-providers",
        "provider-routes",
        "provider-routes/azure-openai.json",
        "provider-routes/nvidia-nim.json",
        "provider-routes/mistral.json",
        "provider-routes/groq.json",
        "provider-routes/xai.json",
    ] {
        let storage = resolve(&config.join(name))?;
        ensure!(
            !storage.starts_with(original) && !original.starts_with(&storage),
            "blocked: native host profile path overlaps the source project; no provider request"
        );
    }
    Ok(())
}
