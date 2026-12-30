//! The existing bounded scheduler may drive a private project only with a
//! native, account/disclosure/budget-enrolled route. No production issuer is
//! currently available. The route below cannot be constructed from settings,
//! text, a bare API key, or model output.

use super::{
    BackendError, BoxFuture, CallUsage, PlanOutput, PlannedCheck, PlannedTask, ResolvedAssignments,
    ReviewInput, ReviewOutput, StepError, SwarmBackend, VerifyOutput, WorkerInput, WorkerOutput,
    WorkspaceDiff,
};
#[cfg(test)]
use crate::swarm::project_tree::portable_run::{
    PortableFixtureTree, PortableObservation, PortableReviewedEvidence,
};
use crate::swarm::project_tree::{CompletedProjectCheck, ProjectCheckJob};
use crate::swarm::project_tree::{ProjectGate, ProjectObservation, ProjectReview};
use crate::swarm::{
    BoardEntry, CheckStatus, PrivateProjectWorktree, ProjectCheckReceipt, ProjectEdit,
    ProjectEditReceipt, ProjectFile, ReviewedProjectPatch,
};
#[cfg(all(test, target_os = "linux"))]
use crate::swarm::{
    CheckRecord, ProjectCheckCancellation, ProjectCheckInput, ProjectLocalVerifier,
};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Actual settled Worker usage retains its original host-known assignee.
pub(super) struct SettledWorkerUsage {
    pub(super) worker_name: String,
    pub(super) usage: CallUsage,
    pub(super) unconfirmed_charge: Option<crate::swarm::ProviderUnconfirmedUsage>,
}

/// Private contract for an already host-enrolled model route. Input contains
/// only role evidence explicitly scoped by the owner. The implementation
/// must separately enforce actual provider account consent and shared
/// per-attempt budget receipts; nothing in this module sends an HTTP call.
trait ProjectRoles: Send + Sync {
    fn plan<'a>(
        &'a self,
        request: &'a str,
        scope: &'a [String],
        checks: &'a [PlannedCheck],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>>;
    fn plan_admitted<'a>(
        &'a self,
        request: &'a str,
        scope: &'a [String],
        checks: &'a [PlannedCheck],
        _: RoleAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        self.plan(request, scope, checks, cancel)
    }

    fn propose<'a>(
        &'a self,
        input: ProjectWorkerRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProjectWorkerReply, StepError>>;
    /// Private native broker receives a host-owned state handle and exact
    /// admission. The default (fixture) route does not borrow that handle.
    fn propose_admitted<'a>(
        &'a self,
        input: ProjectWorkerRequest,
        _: RoleAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProjectWorkerReply, StepError>> {
        self.propose(input, cancel)
    }

    /// A pre-dispatched role may have a settled result before the scheduler
    /// observes cancellation or an unreadable scope. Burn that one-use
    /// result and report its actual role usage, never its rejected text.
    /// Live routes with no already-settled invocation owe nothing here.
    fn discard_unaccepted_worker_usage(
        &self,
        _: &str,
        _: u32,
        _: &str,
        _: Option<&str>,
    ) -> Option<SettledWorkerUsage> {
        None
    }
    fn review<'a>(
        &'a self,
        call: IndependentReviewCall,
        input: ReviewInput,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<IndependentReviewReply, StepError>>;
    fn review_admitted<'a>(
        &'a self,
        call: IndependentReviewCall,
        input: ReviewInput,
        _: RoleAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<IndependentReviewReply, StepError>> {
        self.review(call, input, cancel)
    }
}

/// One owned fresh reviewer invocation. This ticket is host-native and
/// cannot be supplied by model text. It identifies the exact revision,
/// complete evidence and already-enrolled Reviewer assignment.
struct IndependentReviewCall {
    nonce: Arc<()>,
    round: u32,
    reviewer: String,
    evidence_sha256: String,
}
struct IndependentReviewReply {
    call: IndependentReviewCall,
    output: ReviewOutput,
}

/// Only this module's trusted route adapter can issue an accepted verdict.
/// The worktree must still check the bound ProjectReview and actual check
/// receipts against its current owner and revision.
pub(in crate::swarm) struct AcceptedIndependentReview {
    review: ProjectReview,
    verdict: crate::swarm::ReviewVerdict,
}
impl AcceptedIndependentReview {
    pub(in crate::swarm) fn into_parts(self) -> (ProjectReview, crate::swarm::ReviewVerdict) {
        (self.review, self.verdict)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) fn fixture(
        review: ProjectReview,
        verdict: crate::swarm::ReviewVerdict,
    ) -> Self {
        Self { review, verdict }
    }
}

#[derive(Clone, serde::Serialize)]
struct ProjectWorkerRequest {
    run_id: String,
    revision: u64,
    tree_sha256: String,
    request: String,
    task: PlannedTask,
    round: u32,
    owned: Vec<ProjectFile>,
    context: Vec<ProjectFile>,
    board_updates: Vec<BoardEntry>,
    repair_feedback: Option<String>,
    foreign_notes: crate::swarm::board::role_scope::ForeignWorkerNotes,
}

struct ProjectWorkerReply {
    edits: Vec<ProjectEdit>,
    summary: String,
    handoff_note: Option<String>,
    usage: CallUsage,
    publication: Option<native_worker_contract::NativeWorkerAcceptance>,
}

/// Synthetic typed checker for an exact fixture-approved check. Release
/// enrollment requires a real native immutable-source/private-output sandbox
/// receipt; a planner's command list or fixture success cannot supply it.
#[cfg(all(test, target_os = "linux"))]
trait ApprovedCheckRunner: Send {
    fn verify(
        &mut self,
        check: &PlannedCheck,
        input: &mut ProjectCheckInput<'_>,
        cancel: &ProjectCheckCancellation<'_>,
    ) -> Result<CheckRecord>;
}

trait ProjectCheckExecutor: Send + Sync {
    fn execute<'a>(
        &'a self,
        job: ProjectCheckJob,
        check: PlannedCheck,
        host: CheckAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<CompletedProjectCheck, StepError>>;
}

#[derive(Clone)]
struct CheckAdmissionHost {
    owner: Arc<ProjectGate>,
    state: Arc<Mutex<ExecutionState>>,
}
impl CheckAdmissionHost {
    fn with_current<T>(
        &self,
        job: &ProjectCheckJob,
        action: impl FnOnce(&PrivateProjectWorktree) -> Result<T>,
    ) -> Result<T> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("private project owner unavailable"))?;
        let tree = state.tree()?;
        job.ensure_current(tree)?;
        let result = action(tree);
        drop(state);
        result
    }
}

#[cfg(all(test, target_os = "linux"))]
struct FixtureCheckExecutor {
    runner: Mutex<Option<Box<dyn ApprovedCheckRunner>>>,
}
#[cfg(all(test, target_os = "linux"))]
fn fixture_check_runner(runner: Box<dyn ApprovedCheckRunner>) -> Arc<dyn ProjectCheckExecutor> {
    Arc::new(FixtureCheckExecutor {
        runner: Mutex::new(Some(runner)),
    })
}

#[cfg(all(test, target_os = "linux"))]
impl ProjectCheckExecutor for FixtureCheckExecutor {
    fn execute<'a>(
        &'a self,
        job: ProjectCheckJob,
        check: PlannedCheck,
        _host: CheckAdmissionHost,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<CompletedProjectCheck, StepError>> {
        Box::pin(async move {
            let mut runner = self
                .runner
                .lock()
                .map_err(|_| BackendError::Blocked("native verifier unavailable".into()))?
                .take()
                .context("native fixture verifier already owns a check")
                .map_err(state_error)?;
            let stopping = cancel.clone();
            let retention = job.retention_probe();
            let joined = tokio::task::spawn_blocking(move || {
                let checked = job.run_fixture(
                    &mut SingleCheck {
                        runner: runner.as_mut(),
                        approved: &check,
                    },
                    &stopping,
                    None,
                    None,
                );
                (runner, checked)
            })
            .await
            .map_err(|error| checker_join_error(error, &retention))?;
            let (runner, checked) = joined;
            *self
                .runner
                .lock()
                .map_err(|_| BackendError::Blocked("native verifier unavailable".into()))? =
                Some(runner);
            checked.map_err(checker_state_error)
        })
    }
}

/// Opaque enrollment bundle for the exact private project.
///
/// The release constructor is intentionally absent. Native fixtures in
/// this module bind only a harmless synthetic role/check route.
pub struct AuthorizedProjectRoute {
    owner: Arc<ProjectGate>,
    roles: Arc<dyn ProjectRoles>,
    checks: Vec<PlannedCheck>,
    verifier: Arc<dyn ProjectCheckExecutor>,
    pub(super) assignments: ResolvedAssignments,
    #[cfg(all(test, target_os = "linux"))]
    after_accept: Option<Arc<AcceptBarrier>>,
}

/// Resolved, user-visible settings prepared without reading selected project
/// content. The original native session must still be current at admission.
#[derive(Clone)]
pub struct BuiltinProjectPreflight {
    config: crate::swarm::SwarmUserConfig,
    assignments: ResolvedAssignments,
    limits: crate::swarm::PresetLimits,
    #[cfg(target_os = "linux")]
    anthropic_profile: Option<crate::providers::Provider>,
}
fn ensure_fixed_login_roles(assignments: &ResolvedAssignments) -> Result<()> {
    use crate::swarm::SwarmRole;
    ensure!([SwarmRole::Coordinator, SwarmRole::Worker, SwarmRole::Reviewer]
        .iter().all(|role| {
            let assigned = assignments.get(*role);
            assigned.provider_id == "openai" && !assigned.cross_provider
        }), "fixed OMS login repair uses only the primary native OpenAI project; no secondary disclosure or model request");
    Ok(())
}

impl BuiltinProjectPreflight {
    #[cfg(target_os = "linux")]
    pub(in crate::swarm) fn check_fixed_login_roles(&self) -> Result<()> {
        ensure_fixed_login_roles(&self.assignments)
    }
    #[cfg(target_os = "linux")]
    pub(in crate::swarm) fn bench_pricing(&self) -> Option<crate::swarm::ModelPricing> {
        let worker = self.assignments.get(crate::swarm::SwarmRole::Worker);
        self.config
            .pricing_for(&worker.provider_id, &worker.model_slug)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::swarm) fn london_worker(&self) -> bool {
        self.assignments
            .get(crate::swarm::SwarmRole::Worker)
            .provider_id
            == super::super::london_role::PROFILE
    }
    #[cfg(target_os = "linux")]
    pub(in crate::swarm) fn anthropic_profile(&self) -> Option<&crate::providers::Provider> {
        self.anthropic_profile.as_ref()
    }
    pub fn summary(&self) -> String {
        format!(
            "{}; agents {}, rounds {}, shared tokens {}",
            self.assignments.display_summary(),
            self.limits.max_agents,
            self.limits.max_rounds,
            self.limits.token_budget
        )
    }
}

fn validate_builtin_assignments(
    conversation: &crate::session::client::Conversation,
    assignments: &ResolvedAssignments,
    limits: crate::swarm::PresetLimits,
    secondary_ready: bool,
) -> Result<()> {
    ensure!(conversation.counted_swarm_session().is_some(),
        "no eligible counted default-effort model route for one or more roles; no fallback or model request");
    validate_builtin_metadata(assignments, limits, secondary_ready)
}

fn validate_builtin_metadata(
    assignments: &ResolvedAssignments,
    limits: crate::swarm::PresetLimits,
    secondary_ready: bool,
) -> Result<()> {
    use crate::{client::restricted_budget::CountedOpenAiModel, swarm::SwarmRole};
    let model_roles = [
        SwarmRole::Coordinator,
        SwarmRole::Worker,
        SwarmRole::Reviewer,
    ];
    ensure!(
        !model_roles.iter().any(|role| {
            let assignment = assignments.get(*role);
            assignment.provider_id == "openai"
                && CountedOpenAiModel::retired(&assignment.model_slug)
        }),
        CountedOpenAiModel::RETIRED_MESSAGE
    );
    ensure!(
        model_roles.iter().all(|role| {
                    let assignment = assignments.get(*role);
                    assignment.execution_kind.is_model()
                        && assignment.effort.is_none()
                        && if assignment.cross_provider {
                            secondary_ready && *role == SwarmRole::Worker
                                && !assignment.inherited_from_session
                                && (crate::swarm::london_role::exact(&assignment.provider_id, &assignment.model_slug)
                                        || crate::swarm::anthropic_role::exact(&assignment.provider_id, &assignment.model_slug))
                        } else {
                            assignment.provider_id == "openai"
                                && crate::client::restricted_budget::CountedOpenAiModel::from_slug(&assignment.model_slug).is_some()
                        }
                }),
        "no eligible counted default-effort model route for one or more roles; no fallback or model request"
    );
    let worker = assignments.get(SwarmRole::Worker);
    if crate::swarm::anthropic_role::exact(&worker.provider_id, &worker.model_slug) {
        use crate::swarm::anthropic_role::{required_reservation, MAX_SHARED_TOKENS};
        ensure!(limits.token_budget > required_reservation(limits.token_budget)
            && limits.token_budget <= MAX_SHARED_TOKENS,
            "blocked: the explicit mixed run must cover the full 200000-token Anthropic input window, Worker output cap and primary role work; no provider request");
    } else {
        ensure!(
            (16..=128_000).contains(&limits.token_budget),
            "budget {} refused; use --budget 16..128000 (inclusive) for this route",
            limits.token_budget
        );
    }
    Ok(())
}

/// Trusted frontend endpoints for one admitted built-in-only run.
pub struct BuiltinProjectBrokerHost {
    roles: NativeWorkerBrokerHost,
    checks: NativeCheckerBrokerHost,
    selected_context: Vec<String>,
    recipes: Vec<crate::swarm::BuiltinProjectCheck>,
    assignments: ResolvedAssignments,
    token_budget: u64,
}
pub enum BuiltinProjectRequest {
    Worker(Box<NativeWorkerBrokerRequest>),
    Decision(Box<NativeDecisionBrokerRequest>),
    Check(NativeCheckerBrokerRequest),
}

impl BuiltinProjectRequest {
    pub fn approval_watch(&self) -> NativeApprovalWatch {
        match self {
            Self::Worker(request) => request.approval_watch(),
            Self::Decision(request) => request.approval_watch(),
            Self::Check(request) => request.approval_watch(),
        }
    }
}

impl BuiltinProjectBrokerHost {
    pub async fn next(&mut self) -> Option<BuiltinProjectRequest> {
        tokio::select! {
            Some(role) = self.roles.next_role() => Some(match role {
                NativeProjectBrokerRequest::Worker(worker) => BuiltinProjectRequest::Worker(Box::new(worker)),
                NativeProjectBrokerRequest::Decision(decision) => BuiltinProjectRequest::Decision(Box::new(decision)),
            }),
            Some(check) = self.checks.next() => Some(BuiltinProjectRequest::Check(check)),
            else => None,
        }
    }
    pub fn selected_context(&self) -> Vec<String> {
        self.selected_context.clone()
    }

    /// A request cannot name a new check or change the registered arguments.
    pub fn recipe(&self, name: &str, command: &str) -> Option<crate::swarm::BuiltinProjectCheck> {
        self.recipes
            .iter()
            .find(|recipe| {
                let check = recipe.planned();
                check.name == name && check.command == command
            })
            .cloned()
    }
    pub fn role_settings(&self, role: crate::swarm::SwarmRole) -> NativeProjectWorkerSettings {
        let assignment = self.assignments.get(role);
        NativeProjectWorkerSettings {
            provider_id: assignment.provider_id.clone(),
            model_slug: assignment.model_slug.clone(),
            total_token_limit: self.token_budget,
            total_count_requests: crate::swarm::BUILTIN_ROLE_PAIRS,
            total_generation_requests: crate::swarm::BUILTIN_ROLE_PAIRS,
            output_token_limit: (self.token_budget / 4).clamp(16, 4096),
        }
    }
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "bounded built-in project route issuer"
)]
impl super::SwarmHostIntake {
    /// Consume the previously approved independent project and explicit
    /// human-selected built-in recipes. No authority to send provider data
    /// is issued here: every role still requires its own native confirmation.
    #[allow(
        clippy::too_many_arguments,
        reason = "explicit native project, recipes, and resolved configuration"
    )]
    pub fn prepare_builtin_project_preflight(
        &self,
        conversation: &crate::session::client::Conversation,
        overrides: &super::SwarmRunOverrides,
        session_model: &str,
        session_effort: Option<&str>,
    ) -> Result<BuiltinProjectPreflight> {
        // A counted run must not replace an unreadable saved budget or role
        // with a factory default. Ordinary settings display remains forgiving.
        let config = crate::swarm::headless_metadata::swarm_config()?;
        let assignments = crate::swarm::resolve_role_assignments(
            session_model,
            session_effort,
            &config,
            overrides,
        )
        .map_err(|reason| anyhow::anyhow!("unsupported model/profile selection: {reason:?}"))?;
        let (_, limits) = crate::swarm::resolve_limits(&config, overrides)?;
        validate_builtin_assignments(conversation, &assignments, limits, false)?;
        Ok(BuiltinProjectPreflight {
            config,
            assignments,
            limits,
            #[cfg(target_os = "linux")]
            anthropic_profile: None,
        })
    }

    /// The dedicated headless actor already resolved one local profile from
    /// metadata. Do not use the ordinary provider registry or a second key.
    pub fn prepare_headless_project_preflight(
        &self,
        overrides: &super::SwarmRunOverrides,
        profile: &crate::swarm::NativeHeadlessProfile,
    ) -> Result<BuiltinProjectPreflight> {
        self.headless_preflight_with_registration(overrides, profile, None)
    }

    pub(in crate::swarm) fn headless_preflight_with_registration(
        &self,
        overrides: &super::SwarmRunOverrides,
        profile: &crate::swarm::NativeHeadlessProfile,
        registration: Option<&crate::swarm::london_role::LondonRegistration>,
    ) -> Result<BuiltinProjectPreflight> {
        use crate::swarm::{london_role, SwarmRole};
        profile.validate_enrolled_model()?;
        let config = crate::swarm::headless_metadata::swarm_config()?;
        let selected = overrides
            .role_models
            .get(SwarmRole::Worker)
            .or_else(|| config.roles.get(SwarmRole::Worker));
        let wants_london = selected
            .and_then(|v| v.split_once('/'))
            .is_some_and(|(p, m)| london_role::exact(p, m));
        let wants_anthropic = selected
            .and_then(|v| v.split_once('/'))
            .is_some_and(|(p, m)| crate::swarm::anthropic_role::exact(p, m));
        let (_, limits) = crate::swarm::resolve_limits(&config, overrides)?;
        #[cfg(target_os = "linux")]
        let anthropic_profile = if wants_anthropic {
            // Enforce the explicit full-window budget before any secondary
            // profile or key lookup, metadata GET or primary model work.
            use crate::swarm::anthropic_role::{required_reservation, MAX_SHARED_TOKENS, PROFILE};
            ensure!(
                config.allowed_providers.contains(PROFILE),
                "blocked: Anthropic Worker destination not explicitly allowed"
            );
            ensure!(overrides.token_budget.is_some()
                && limits.token_budget > required_reservation(limits.token_budget)
                && limits.token_budget <= MAX_SHARED_TOKENS,
                "blocked: explicitly specify a sufficiently large mixed run budget for 200000 input tokens plus Worker output and primary work; no credentials or provider request");
            Some(crate::providers::counted_headless_anthropic_profile()?)
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        ensure!(!wants_anthropic, "blocked: independent Anthropic account enrollment is available only through native Linux headless");
        let mut ids = vec![profile.provider.id.as_str()];
        if wants_anthropic {
            ids.push(crate::swarm::anthropic_role::PROFILE);
        }
        if wants_london {
            ensure!(!profile.london_id_already_used, "blocked: an ordinary profile already uses the detached London recipient ID; no credential read and no provider request");
            ensure!(config.allowed_providers.contains(london_role::PROFILE), "blocked: the London Worker destination is not explicitly allowed in local swarm settings; no provider request");
            ensure!(registration.is_some(), "blocked: no trusted separately registered London inference-only account can verify non-subscription authority; no credential read and no provider request");
            ids.push(london_role::PROFILE);
        }
        let assignments = crate::swarm::config::resolve_roles_by_id(
            &ids,
            &profile.provider.id,
            &profile.model_ref(),
            profile.effort(),
            &config,
            overrides,
        )
        .map_err(|_| anyhow::anyhow!("blocked: unsupported model/profile selection for a requested role; no provider request"))?;
        validate_builtin_metadata(
            &assignments,
            limits,
            wants_anthropic || wants_london && registration.is_some(),
        )?;
        Ok(BuiltinProjectPreflight {
            config,
            assignments,
            limits,
            #[cfg(target_os = "linux")]
            anthropic_profile,
        })
    }

    pub fn start_builtin_project(
        &self,
        conversation: &crate::session::client::Conversation,
        tree: PrivateProjectWorktree,
        prompt: String,
        overrides: super::SwarmRunOverrides,
        preflight: BuiltinProjectPreflight,
    ) -> Result<(super::SwarmHandle, BuiltinProjectBrokerHost)> {
        let (_, limits) = crate::swarm::resolve_limits(&preflight.config, &overrides)?;
        ensure!(
            limits == preflight.limits,
            "displayed native run limits changed"
        );
        self.start_builtin_project_resolved(
            conversation,
            tree,
            prompt,
            overrides,
            preflight.config,
            preflight.assignments,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "same verified native route after resolving profile assignments"
    )]
    fn start_builtin_project_resolved(
        &self,
        conversation: &crate::session::client::Conversation,
        tree: PrivateProjectWorktree,
        prompt: String,
        overrides: super::SwarmRunOverrides,
        config: crate::swarm::SwarmUserConfig,
        assignments: ResolvedAssignments,
    ) -> Result<(super::SwarmHandle, BuiltinProjectBrokerHost)> {
        use crate::swarm::resolve_limits;
        let recipes = tree.builtin_checks().to_vec();
        let fixed_login = tree.fixed_login_role_scope();
        let selected_context = if fixed_login {
            // The typed coordinator still gets selected_paths + the complete
            // check description. It does not need source to assign this one slot.
            Vec::new()
        } else {
            tree.selected_files().map(str::to_owned).collect()
        };
        if fixed_login {
            ensure_fixed_login_roles(&assignments)?;
        }
        ensure!(
            (1..=32).contains(&recipes.len()),
            "explicit relevant built-in checks required; no project tests inferred"
        );
        let mut unique = BTreeSet::new();
        for recipe in &recipes {
            recipe.check_selected(&tree)?;
            ensure!(unique.insert(recipe.path()), "duplicate built-in check");
        }
        let owner = self
            .project_owner
            .as_ref()
            .context("no native project owner")?;
        ensure!(
            tree.owned_by(owner) && tree.current_for(conversation),
            "private project session or owner changed"
        );
        let (_, limits) = resolve_limits(&config, &overrides)?;
        let worker = assignments.get(crate::swarm::SwarmRole::Worker);
        let secondary_ready =
            if crate::swarm::anthropic_role::exact(&worker.provider_id, &worker.model_slug) {
                self.anthropic_worker
                    .as_ref()
                    .is_some_and(|grant| grant.current(conversation, &tree))
            } else {
                self.london_worker
                    .as_ref()
                    .is_some_and(|grant| grant.current(conversation, &tree))
            };
        validate_builtin_assignments(conversation, &assignments, limits, secondary_ready)?;
        let (worker_registration, roles) = native_worker_broker(8)?;
        let (check_registration, checks) = native_checker_broker(8)?;
        let route = AuthorizedProjectRoute {
            owner: Arc::clone(&owner.0),
            roles: worker_registration.builtin_project_route(),
            checks: recipes
                .iter()
                .map(crate::swarm::BuiltinProjectCheck::planned)
                .collect(),
            verifier: check_registration.builtin_route(),
            assignments: assignments.clone(),
            #[cfg(all(test, target_os = "linux"))]
            after_accept: None,
        };
        let handle = self.start_authorized_project_with_config(
            conversation,
            tree,
            route,
            prompt,
            overrides,
            config,
        )?;
        Ok((
            handle,
            BuiltinProjectBrokerHost {
                roles,
                checks,
                selected_context,
                recipes,
                assignments,
                token_budget: limits.token_budget,
            },
        ))
    }
}

/// Internal host-only admission handle. It can be used for synchronous
/// native offer/confirmation, not exposed to a model or held across an
/// approval dialog or an HTTP await.
#[derive(Clone)]
struct RoleAdmissionHost {
    owner: Arc<ProjectGate>,
    assignment: crate::swarm::RoleAssignment,
    scheduler_token_ceiling: u64,
    state: Arc<Mutex<ExecutionState>>,
}

impl RoleAdmissionHost {
    fn clamp_settings(
        &self,
        mut settings: crate::swarm::NativeProjectWorkerSettings,
    ) -> Result<crate::swarm::NativeProjectWorkerSettings> {
        settings.total_token_limit = settings.total_token_limit.min(self.scheduler_token_ceiling);
        ensure!(
            settings.output_token_limit <= settings.total_token_limit,
            "requested output cap exceeds the effective scheduler and user token ceiling"
        );
        Ok(settings)
    }

    fn with_state<T>(&self, action: impl FnOnce(&ExecutionState) -> Result<T>) -> Result<T> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("private project state unavailable"))?;
        ensure!(
            state.tree()?.owns_gate(&self.owner),
            "role admission crossed project owner"
        );
        let result = action(&state);
        drop(state);
        result
    }
    fn session_revocation(&self) -> Result<CancellationToken> {
        self.with_tree(|tree| {
            tree.native_session_revocation()
                .context("missing native project session binding")
        })
    }

    fn with_tree<T>(&self, action: impl FnOnce(&PrivateProjectWorktree) -> Result<T>) -> Result<T> {
        self.with_state(|state| action(state.tree()?))
    }
}

// The release route still carries only the private disk tree. The portable
// variant is available to the sealed internal test route, not to callers,
// native brokers, consent issuance, or export.
#[cfg_attr(
    test,
    allow(
        clippy::large_enum_variant,
        reason = "preserve the release disk owner layout; only the sealed test route is boxed"
    )
)]
enum ProjectRunTree {
    Disk(PrivateProjectWorktree),
    #[cfg(test)]
    Portable(Box<dyn PortableFixtureTree>),
}

enum RunObservation {
    Disk(ProjectObservation),
    #[cfg(test)]
    Portable(PortableObservation),
}

enum RunReviewed {
    Disk(ReviewedProjectPatch),
    #[cfg(test)]
    Portable(PortableReviewedEvidence),
}
impl RunReviewed {
    fn disk(&self) -> Result<&ReviewedProjectPatch> {
        match self {
            Self::Disk(reviewed) => Ok(reviewed),
            #[cfg(test)]
            Self::Portable(_) => anyhow::bail!("portable fixture evidence is not exportable"),
        }
    }
    fn into_disk(self) -> Result<ReviewedProjectPatch> {
        match self {
            Self::Disk(reviewed) => Ok(reviewed),
            #[cfg(test)]
            Self::Portable(_) => anyhow::bail!("portable fixture evidence is not exportable"),
        }
    }
}

enum RunVerifier {
    Disk(Arc<dyn ProjectCheckExecutor>),
    #[cfg(test)]
    Portable,
}
impl RunVerifier {
    fn disk(&self) -> Result<&Arc<dyn ProjectCheckExecutor>> {
        match self {
            Self::Disk(verifier) => Ok(verifier),
            #[cfg(test)]
            Self::Portable => anyhow::bail!("portable fixture cannot invoke a native checker"),
        }
    }
}

impl ProjectRunTree {
    fn disk(&self) -> Result<&PrivateProjectWorktree> {
        match self {
            Self::Disk(tree) => Ok(tree),
            #[cfg(test)]
            Self::Portable(_) => anyhow::bail!("portable fixture has no native disk authority"),
        }
    }
    fn disk_mut(&mut self) -> Result<&mut PrivateProjectWorktree> {
        match self {
            Self::Disk(tree) => Ok(tree),
            #[cfg(test)]
            Self::Portable(_) => anyhow::bail!("portable fixture has no native disk authority"),
        }
    }
    fn into_disk(self) -> Result<PrivateProjectWorktree> {
        match self {
            Self::Disk(tree) => Ok(tree),
            #[cfg(test)]
            Self::Portable(_) => anyhow::bail!("portable fixture cannot be exported"),
        }
    }
    #[cfg(test)]
    fn portable(&self) -> Result<&dyn PortableFixtureTree> {
        match self {
            Self::Portable(tree) => Ok(tree.as_ref()),
            Self::Disk(_) => anyhow::bail!("not a portable fixture"),
        }
    }
    #[cfg(test)]
    fn portable_mut(&mut self) -> Result<&mut (dyn PortableFixtureTree + '_)> {
        match self {
            Self::Portable(tree) => Ok(tree.as_mut()),
            Self::Disk(_) => anyhow::bail!("not a portable fixture"),
        }
    }
    fn selected_names(&self) -> Vec<String> {
        match self {
            Self::Disk(tree) => tree.selected_files().map(str::to_owned).collect(),
            #[cfg(test)]
            Self::Portable(tree) => tree.selected_names(),
        }
    }
    fn builtin_checks(&self) -> &[crate::swarm::BuiltinProjectCheck] {
        match self {
            Self::Disk(tree) => tree.builtin_checks(),
            #[cfg(test)]
            Self::Portable(tree) => tree.builtin_checks(),
        }
    }
    fn native_session_revocation(&self) -> Option<CancellationToken> {
        match self {
            Self::Disk(tree) => tree.native_session_revocation(),
            #[cfg(test)]
            Self::Portable(_) => None,
        }
    }
    fn review_input(&self) -> Result<ProjectReview> {
        match self {
            Self::Disk(tree) => tree.review_input(),
            #[cfg(test)]
            Self::Portable(tree) => tree.review_input(),
        }
    }
    fn check_reviewed(&self, reviewed: &RunReviewed) -> Result<()> {
        match (self, reviewed) {
            (Self::Disk(tree), RunReviewed::Disk(reviewed)) => tree.check_reviewed(reviewed),
            #[cfg(test)]
            (Self::Portable(tree), RunReviewed::Portable(reviewed)) => {
                tree.check_reviewed(reviewed)
            }
            #[cfg(test)]
            _ => anyhow::bail!("reviewed evidence belongs to a different storage route"),
        }
    }
}

struct ExecutionState {
    tree: Option<ProjectRunTree>,
    checked: Vec<ProjectCheckReceipt>,
    reviewed: Option<RunReviewed>,
    receipts: BTreeMap<(u32, String), ProjectEditReceipt>,
}

impl ExecutionState {
    fn run_tree(&self) -> Result<&ProjectRunTree> {
        self.tree
            .as_ref()
            .context("private project is no longer owned by this run")
    }
    fn run_tree_mut(&mut self) -> Result<&mut ProjectRunTree> {
        self.tree
            .as_mut()
            .context("private project is no longer owned by this run")
    }
    // Native brokers/approval and export continue to require the disk tree.
    fn tree(&self) -> Result<&PrivateProjectWorktree> {
        self.run_tree()?.disk()
    }
    fn tree_mut(&mut self) -> Result<&mut PrivateProjectWorktree> {
        self.run_tree_mut()?.disk_mut()
    }
}

pub(super) struct ProjectExecution {
    owner: Arc<ProjectGate>,
    roles: Arc<dyn ProjectRoles>,
    checks: Vec<PlannedCheck>,
    reviewer: String,
    worker_assignment: crate::swarm::RoleAssignment,
    coordinator_assignment: crate::swarm::RoleAssignment,
    reviewer_assignment: crate::swarm::RoleAssignment,
    scheduler_token_ceiling: u64,
    verifier: RunVerifier,
    state: Arc<Mutex<ExecutionState>>,
    #[cfg(test)]
    reject_js_preflight: std::sync::atomic::AtomicBool,
    #[cfg(all(test, target_os = "linux"))]
    after_accept: Option<Arc<AcceptBarrier>>,
}

#[cfg(all(test, target_os = "linux"))]
struct AcceptBarrier {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[cfg(all(test, target_os = "linux"))]
impl AcceptBarrier {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }
}

fn checker_state_error(error: anyhow::Error) -> StepError {
    // Retain the outer context and actual root cause, never arbitrary paths
    // or unbounded backend strings in the role-facing report.
    let sanitize = |cause: &dyn std::error::Error| {
        let message = cause.to_string();
        let mut safe = String::new();
        for word in message.split_whitespace().take(48) {
            let word = if word.contains('/') || word.contains('\\') {
                "[path omitted]"
            } else {
                word
            };
            if !safe.is_empty() {
                safe.push(' ');
            }
            safe.extend(
                word.chars()
                    .filter(|ch| !ch.is_control())
                    .take(192usize.saturating_sub(safe.chars().count())),
            );
            if safe.chars().count() >= 192 {
                break;
            }
        }
        safe
    };
    let chain: Vec<_> = error.chain().collect();
    let mut parts: Vec<_> = chain.iter().take(3).map(|cause| sanitize(*cause)).collect();
    if chain.len() > 3 {
        parts.push(sanitize(*chain.last().expect("nonempty error chain")));
    }
    BackendError::Blocked(parts.join(": ")).into()
}

#[cfg(all(test, target_os = "linux"))]
fn checker_join_error(
    error: tokio::task::JoinError,
    retention: &crate::swarm::project_tree::retention::CheckRetention,
) -> StepError {
    let reason = if error.is_panic() {
        "synthetic checker panicked"
    } else {
        "synthetic checker did not join"
    };
    BackendError::Blocked(format!("{reason}; {}", retention.note())).into()
}

fn state_error(error: anyhow::Error) -> StepError {
    BackendError::Blocked(error.to_string()).into()
}
fn with_usage(error: anyhow::Error, usage: CallUsage) -> StepError {
    StepError::new(BackendError::Blocked(error.to_string()), usage)
}

impl ProjectExecution {
    pub(super) fn required_checks(&self) -> &[PlannedCheck] {
        &self.checks
    }

    pub(super) fn foreign_repair_tasks(
        &self,
        tasks: &[crate::swarm::PlannedTask],
        verdict: &crate::swarm::ReviewVerdict,
        failed: &[&crate::swarm::CheckRecord],
    ) -> Result<Option<std::collections::HashSet<String>>> {
        if !self.worker_assignment.cross_provider
            || !crate::swarm::anthropic_role::exact(
                &self.worker_assignment.provider_id,
                &self.worker_assignment.model_slug,
            )
        {
            return Ok(None);
        }
        let state = self.state()?;
        crate::swarm::board::role_scope::localized_repair_tasks(
            tasks,
            verdict,
            failed,
            state.tree()?.builtin_checks(),
        )
        .map(Some)
    }

    pub(super) fn first_provider_freeze(
        &self,
    ) -> Option<crate::client::restricted_budget::ProviderFreeze> {
        self.owner.first_provider_freeze()
    }

    pub(super) fn project_run_id(&self) -> &str {
        self.owner.run_id()
    }

    pub(super) fn new(
        tree: PrivateProjectWorktree,
        route: AuthorizedProjectRoute,
        scheduler_token_ceiling: u64,
    ) -> Result<Arc<Self>> {
        ensure!(
            tree.owns_gate(&route.owner),
            "model route belongs to a different private project"
        );
        drop(route.owner.live()?);
        tree.bind_scheduler_token_ceiling(scheduler_token_ceiling)?;
        let names: BTreeSet<_> = route.checks.iter().map(|c| c.name.as_str()).collect();
        ensure!(
            !names.is_empty() && names.len() == route.checks.len() && names.len() <= 32,
            "explicit unique required checks are needed for the private project"
        );
        let assignment = route.assignments.get(crate::swarm::SwarmRole::Reviewer);
        ensure!(
            assignment.role == crate::swarm::SwarmRole::Reviewer
                && assignment.execution_kind.is_model(),
            "independent reviewer role is not enrolled"
        );
        let reviewer = format!("{}:{}", assignment.provider_id, assignment.model_slug);
        let reviewer_assignment = assignment.clone();
        let coordinator_assignment = route
            .assignments
            .get(crate::swarm::SwarmRole::Coordinator)
            .clone();
        ensure!(
            coordinator_assignment.role == crate::swarm::SwarmRole::Coordinator
                && coordinator_assignment.execution_kind.is_model(),
            "Coordinator model assignment not enrolled"
        );

        let worker_assignment = route
            .assignments
            .get(crate::swarm::SwarmRole::Worker)
            .clone();
        ensure!(
            worker_assignment.role == crate::swarm::SwarmRole::Worker
                && worker_assignment.execution_kind.is_model(),
            "Worker model assignment is not enrolled"
        );
        Ok(Arc::new(Self {
            owner: route.owner,
            roles: route.roles,
            checks: route.checks,
            reviewer,
            worker_assignment,
            coordinator_assignment,
            reviewer_assignment,
            scheduler_token_ceiling,
            verifier: RunVerifier::Disk(route.verifier),
            #[cfg(all(test, target_os = "linux"))]
            after_accept: route.after_accept,
            #[cfg(test)]
            reject_js_preflight: std::sync::atomic::AtomicBool::new(false),
            state: Arc::new(Mutex::new(ExecutionState {
                tree: Some(ProjectRunTree::Disk(tree)),
                checked: Vec::new(),
                reviewed: None,
                receipts: BTreeMap::new(),
            })),
        }))
    }

    fn state(&self) -> Result<std::sync::MutexGuard<'_, ExecutionState>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("private project owner unavailable"))
    }
    /// No paid role request starts unless all selected checker infrastructure
    /// is available. After scope consent, preparation runs off the UI thread
    /// without reading project source: a native case checks its authorized
    /// installed ELF closure without holding a project lock or executing it.
    async fn prepare_required_checker(&self, cancel: &CancellationToken) -> Result<(), StepError> {
        let (session, fixed_login, native_recipe) = {
            let state = self.state().map_err(state_error)?;
            let tree = state.run_tree().map_err(state_error)?;
            let recipes = tree.builtin_checks();
            let fixed = recipes
                .iter()
                .any(crate::swarm::BuiltinProjectCheck::is_oms_login);
            let native = recipes
                .iter()
                .find(|recipe| recipe.is_approved_native())
                .cloned();
            if !fixed
                && native.is_none()
                && !recipes
                    .iter()
                    .any(|recipe| recipe.javascript_oracle().is_some())
            {
                return Ok(());
            }
            let session = tree.native_session_revocation();
            drop(state);
            (session, fixed, native)
        };
        let retired = || {
            cancel.is_cancelled()
                || self.owner.revocation().is_cancelled()
                || session
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
        };
        if retired() {
            return Err(BackendError::Cancelled.into());
        }
        let mut cancels = vec![cancel.clone(), self.owner.revocation().clone()];
        if let Some(token) = &session {
            cancels.push(token.clone());
        }
        #[cfg(test)]
        let reject = self
            .reject_js_preflight
            .load(std::sync::atomic::Ordering::Acquire);
        let fixed_state = fixed_login.then(|| Arc::clone(&self.state));
        let approved_native = native_recipe.is_some();
        let prepared = tokio::task::spawn_blocking(move || {
            if let Some(recipe) = native_recipe {
                return recipe.prepare_native_role(&cancels);
            }
            if let Some(state) = fixed_state {
                ensure!(
                    crate::swarm::BuiltinProjectCheck::oms_login_available(),
                    "fixed OMS login worker unavailable"
                );
                // A healthy general service does not establish that this
                // request's original project remains independently enrolled.
                let guard = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("private owner unavailable"))?;
                return crate::swarm::BuiltinProjectCheck::oms_login()
                    .check_selected(guard.tree()?);
            }
            #[cfg(test)]
            ensure!(!reject, "fixture VM unavailable");
            crate::tools::builtins::prepare_pure_js_checker(cancels)
        })
        .await;
        if retired() {
            return Err(BackendError::Cancelled.into());
        }
        drop(self.owner.live().map_err(state_error)?);
        if !matches!(prepared, Ok(Ok(()))) {
            let reason = if fixed_login {
                "required fixed OMS login worker or project enrollment unavailable; no provider role request sent"
            } else if approved_native {
                "required approved native ELF closure or offline sandbox is unavailable; no provider role request sent"
            } else {
                "required pure JS checker unavailable; no provider role request sent"
            };
            return Err(BackendError::Blocked(reason.into()).into());
        }
        Ok(())
    }

    pub(super) fn stop(&self) {
        self.owner.revoke();
    }
    pub(super) fn begin_round(&self) -> Result<()> {
        let mut state = self.state()?;
        state.checked.clear();
        state.reviewed = None;
        state.receipts.clear();
        drop(state);
        Ok(())
    }

    pub(super) fn take_receipt(&self, round: u32, task: &str) -> Result<ProjectEditReceipt> {
        self.state()?
            .receipts
            .remove(&(round, task.to_owned()))
            .context("private task has no host edit receipt")
    }

    pub(super) fn current_diff(&self) -> Result<WorkspaceDiff> {
        let state = self.state()?;
        let review = state.run_tree()?.review_input()?;
        drop(state);
        Ok(workspace_diff(&review))
    }

    pub(super) fn ready(&self) -> Result<()> {
        let state = self.state()?;
        let reviewed = state
            .reviewed
            .as_ref()
            .context("private project has no current reviewed patch")?;
        let current = state.run_tree()?.check_reviewed(reviewed);
        drop(state);
        current
    }

    pub(super) fn take_verified(&self) -> Result<(PrivateProjectWorktree, ReviewedProjectPatch)> {
        let mut state = self.state()?;
        // Refuse a portable result before consuming either tree or evidence.
        state.tree()?.check_reviewed(
            state
                .reviewed
                .as_ref()
                .context("private reviewed patch is unavailable")?
                .disk()?,
        )?;
        let reviewed = state
            .reviewed
            .take()
            .context("private reviewed patch is unavailable")?
            .into_disk()?;
        let tree = state
            .tree
            .take()
            .context("private reviewed tree is unavailable")?
            .into_disk()?;
        drop(state);
        Ok((tree, reviewed))
    }

    /// The final coordinator fold may retire the original settled receipt
    /// by its host task/round even if that task was reassigned. Preserve the
    /// original assignee: the replacement cannot claim the old role spend.
    pub(super) fn reconcile_worker_usage(
        &self,
        round: u32,
        task: &PlannedTask,
    ) -> Option<SettledWorkerUsage> {
        self.roles
            .discard_unaccepted_worker_usage(self.owner.run_id(), round, &task.id, None)
    }

    fn worker_admission(
        &self,
        input: &WorkerInput,
    ) -> Result<(RunObservation, ProjectWorkerRequest)> {
        let state = self.state()?;
        let tree = state.run_tree()?;
        let admitted = match tree {
            ProjectRunTree::Disk(tree) => {
                let (observed, request) = project_worker_admission(tree, input)?;
                (RunObservation::Disk(observed), request)
            }
            #[cfg(test)]
            ProjectRunTree::Portable(tree) => {
                let (observed, request) = portable_worker_admission(tree.as_ref(), input)?;
                (RunObservation::Portable(observed), request)
            }
        };
        drop(state);
        Ok(admitted)
    }

    fn commit_worker(
        &self,
        input: &WorkerInput,
        observed: RunObservation,
        reply: ProjectWorkerReply,
        cancel: &CancellationToken,
    ) -> Result<WorkerOutput, StepError> {
        let mut state = self.state().map_err(|e| with_usage(e, reply.usage))?;
        let receipt = match observed {
            RunObservation::Disk(observed) => {
                let tree = state.tree_mut().map_err(|e| with_usage(e, reply.usage))?;
                match reply.publication {
                    Some(publication) => publication.accept(tree, observed, reply.edits, cancel),
                    None if cfg!(test) => tree.accept_edits(observed, reply.edits, cancel),
                    None => Err(anyhow::anyhow!(
                        "native worker reply lacks a current publication stamp"
                    )),
                }
            }
            #[cfg(test)]
            RunObservation::Portable(observed) => {
                if reply.publication.is_some() {
                    return Err(with_usage(
                        anyhow::anyhow!("portable fixture cannot consume a native publication"),
                        reply.usage,
                    ));
                }
                state
                    .run_tree_mut()
                    .and_then(ProjectRunTree::portable_mut)
                    .and_then(|tree| tree.accept_edits(observed, reply.edits, cancel))
            }
        }
        .map_err(|e| with_usage(e, reply.usage))?;
        state
            .receipts
            .insert((input.round, input.task.id.clone()), receipt);
        drop(state);
        Ok(WorkerOutput {
            summary: reply.summary,
            handoff_note: reply.handoff_note,
            usage: reply.usage,
        })
    }

    #[cfg(test)]
    async fn verify_portable_check(
        &self,
        check: &PlannedCheck,
        cancel: &CancellationToken,
    ) -> Result<VerifyOutput, StepError> {
        let job = {
            let state = self.state().map_err(state_error)?;
            state
                .run_tree()
                .and_then(ProjectRunTree::portable)
                .and_then(|tree| tree.prepare_check(check, cancel))
                .map_err(state_error)?
        };
        let joined = job.execute().await.map_err(checker_state_error)?;
        let mut state = self.state().map_err(state_error)?;
        let checked = state
            .run_tree()
            .and_then(ProjectRunTree::portable)
            .and_then(|tree| tree.accept_check(joined, cancel))
            .map_err(checker_state_error)?;
        let actual = checked
            .checks()
            .first()
            .context("portable checker produced no record")
            .map_err(state_error)?
            .clone();
        state.checked.push(checked);
        drop(state);
        Ok(VerifyOutput {
            check: actual,
            usage: CallUsage::default(),
        })
    }

    fn accept_reviewer(
        &self,
        fresh: ProjectReview,
        input: &ReviewInput,
        out: &ReviewOutput,
        cancel: &CancellationToken,
    ) -> Result<(), StepError> {
        let mut state = self.state().map_err(|e| with_usage(e, out.usage))?;
        let checked = std::mem::take(&mut state.checked);
        if cancel.is_cancelled() {
            return Err(StepError::new(BackendError::Cancelled, out.usage));
        }
        #[cfg(test)]
        if let ProjectRunTree::Portable(tree) =
            state.run_tree().map_err(|e| with_usage(e, out.usage))?
        {
            // Even a failed round must carry exact real joined evidence.
            let accepted = AcceptedIndependentReview {
                review: fresh,
                verdict: out.verdict.clone(),
            };
            let reviewed = tree
                .accept_review(accepted, checked, &input.checks, cancel)
                .map_err(|e| with_usage(e, out.usage))?;
            state.reviewed = reviewed.map(RunReviewed::Portable);
            return Ok(());
        }
        // Repairable failed checks or findings do not produce an export receipt.
        if out.verdict.has_blocking_findings()
            || input.checks.iter().any(|c| c.status != CheckStatus::Passed)
        {
            return Ok(());
        }
        let tree = state.tree().map_err(|e| with_usage(e, out.usage))?;
        let combined = tree
            .combine_checks(checked)
            .map_err(|e| with_usage(e, out.usage))?;
        if combined.checks() != input.checks {
            return Err(StepError::new(
                BackendError::Blocked(
                    "review check evidence differs from the accepted private receipts".into(),
                ),
                out.usage,
            ));
        }
        let evidence = AcceptedIndependentReview {
            review: fresh,
            verdict: out.verdict.clone(),
        };
        let reviewed = tree
            .accept_review(evidence, combined)
            .map_err(|e| with_usage(e, out.usage))?;
        state.reviewed = Some(RunReviewed::Disk(reviewed));
        drop(state);
        Ok(())
    }
}

fn project_worker_admission(
    tree: &PrivateProjectWorktree,
    input: &WorkerInput,
) -> Result<(ProjectObservation, ProjectWorkerRequest)> {
    let owned = tree.observe(&input.task.owned_files)?;
    let context = tree.observe(&input.task.context_files)?;
    let request = ProjectWorkerRequest {
        run_id: tree.run_id().to_owned(),
        revision: tree.revision(),
        tree_sha256: tree.tree_sha256(),
        request: input.request.clone(),
        task: input.task.clone(),
        round: input.round,
        owned: owned.files().to_vec(),
        context: context.files().to_vec(),
        board_updates: input.board_updates.clone(),
        repair_feedback: input.repair_feedback.clone(),
        foreign_notes: input.board.foreign_worker_notes(
            &input.task,
            input.round,
            &input.board_updates,
            tree.builtin_checks(),
        ),
    };
    Ok((owned, request))
}

#[cfg(test)]
fn portable_worker_admission(
    tree: &dyn PortableFixtureTree,
    input: &WorkerInput,
) -> Result<(PortableObservation, ProjectWorkerRequest)> {
    let owned = tree.observe(&input.task.owned_files)?;
    let context = tree.observe(&input.task.context_files)?;
    let request = ProjectWorkerRequest {
        run_id: tree.owner().run_id().to_owned(),
        revision: tree.revision(),
        tree_sha256: tree.tree_sha256(),
        request: input.request.clone(),
        task: input.task.clone(),
        round: input.round,
        owned: owned.files().to_vec(),
        context: context.files().to_vec(),
        board_updates: input.board_updates.clone(),
        repair_feedback: input.repair_feedback.clone(),
        foreign_notes: input.board.foreign_worker_notes(
            &input.task,
            input.round,
            &input.board_updates,
            tree.builtin_checks(),
        ),
    };
    drop(context);
    Ok((owned, request))
}

fn workspace_diff(review: &ProjectReview) -> WorkspaceDiff {
    WorkspaceDiff {
        changed_files: review.changed_files().to_vec(),
        unified_diff: review.patch().to_owned(),
        diff_hash: format!("{:x}", Sha256::digest(review.patch().as_bytes())),
    }
}

fn review_fingerprint(
    review: &ProjectReview,
    input: &ReviewInput,
    reviewer: &str,
) -> Result<String> {
    let mut hash = Sha256::new();
    for bytes in [
        review.revision().to_be_bytes().to_vec(),
        review.tree_sha256().as_bytes().to_vec(),
        input.round.to_be_bytes().to_vec(),
        reviewer.as_bytes().to_vec(),
        input.request.as_bytes().to_vec(),
        input.diff.unified_diff.as_bytes().to_vec(),
        serde_json::to_vec(&input.checks)?,
        serde_json::to_vec(&input.user_corrections)?,
    ] {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn same_checks(a: &[PlannedCheck], b: &[PlannedCheck]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.name == b.name && a.command == b.command)
}

#[cfg(all(test, target_os = "linux"))]
struct SingleCheck<'a> {
    runner: &'a mut dyn ApprovedCheckRunner,
    approved: &'a PlannedCheck,
}
#[cfg(all(test, target_os = "linux"))]
impl ProjectLocalVerifier for SingleCheck<'_> {
    fn verify(
        &mut self,
        input: &mut ProjectCheckInput<'_>,
        cancel: &ProjectCheckCancellation<'_>,
    ) -> Result<Vec<CheckRecord>> {
        let actual = self.runner.verify(self.approved, input, cancel)?;
        ensure!(
            actual.name == self.approved.name && actual.command == self.approved.command,
            "native checker returned different evidence"
        );
        Ok(vec![actual])
    }
}

impl SwarmBackend for ProjectExecution {
    fn plan<'a>(
        &'a self,
        request: &'a str,
        _: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async move {
            drop(self.owner.live().map_err(state_error)?);
            self.prepare_required_checker(cancel).await?;
            let scope: Vec<String> = self
                .state()
                .map_err(state_error)?
                .run_tree()
                .map_err(state_error)?
                .selected_names();
            let admission = RoleAdmissionHost {
                owner: Arc::clone(&self.owner),
                assignment: self.coordinator_assignment.clone(),
                scheduler_token_ceiling: self.scheduler_token_ceiling,
                state: Arc::clone(&self.state),
            };
            let planned = self
                .roles
                .plan_admitted(request, &scope, &self.checks, admission, cancel)
                .await?;
            let scoped = |paths: &[String]| {
                paths.len() <= scope.len()
                    && paths.iter().all(|path| scope.contains(path))
                    && paths.iter().collect::<BTreeSet<_>>().len() == paths.len()
            };
            if !same_checks(&planned.plan.checks, &self.checks)
                || planned.plan.tasks.is_empty()
                || planned.plan.tasks.len() > 128
                || planned
                    .plan
                    .tasks
                    .iter()
                    .any(|task| !scoped(&task.owned_files) || !scoped(&task.context_files))
            {
                return Err(StepError::new(
                    BackendError::Blocked(
                        "plan exceeds the confirmed project files or required native checks".into(),
                    ),
                    planned.usage,
                ));
            }
            Ok(planned)
        })
    }

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        _: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            let discard = |kind| {
                StepError::new(
                    kind,
                    self.roles
                        .discard_unaccepted_worker_usage(
                            self.owner.run_id(),
                            input.round,
                            &input.task.id,
                            Some(&input.task.worker_name),
                        )
                        .map_or_else(CallUsage::default, |receipt| receipt.usage),
                )
            };
            if cancel.is_cancelled() {
                return Err(discard(BackendError::Cancelled));
            }
            let (observation, request) = self
                .worker_admission(&input)
                .map_err(|error| discard(BackendError::Blocked(error.to_string())))?;
            let live = self
                .owner
                .live()
                .map_err(|error| discard(BackendError::Blocked(error.to_string())))?;
            drop(live);
            if cancel.is_cancelled() {
                return Err(discard(BackendError::Cancelled));
            }
            let admission = RoleAdmissionHost {
                owner: Arc::clone(&self.owner),
                assignment: self.worker_assignment.clone(),
                scheduler_token_ceiling: self.scheduler_token_ceiling,
                state: Arc::clone(&self.state),
            };
            let reply = self
                .roles
                .propose_admitted(request, admission, cancel)
                .await?;
            // The generic scheduler also checks cancellation before publishing
            // completion; the host's commit gate independently checks it.
            let accepted = self.commit_worker(&input, observation, reply, cancel);
            #[cfg(all(test, target_os = "linux"))]
            if let (Ok(_), Some(barrier)) = (&accepted, &self.after_accept) {
                barrier.entered.notify_one();
                barrier.release.notified().await;
            }
            accepted
        })
    }

    fn review<'a>(
        &'a self,
        input: ReviewInput,
        _: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async move {
            let fresh = self
                .state()
                .map_err(state_error)?
                .run_tree()
                .map_err(state_error)?
                .review_input()
                .map_err(state_error)?;
            let exact = workspace_diff(&fresh);
            if exact.diff_hash != input.diff.diff_hash
                || exact.unified_diff != input.diff.unified_diff
                || exact.changed_files != input.diff.changed_files
            {
                return Err(BackendError::Blocked(
                    "private review input changed before review".into(),
                )
                .into());
            }
            drop(self.owner.live().map_err(state_error)?);
            if cancel.is_cancelled() {
                return Err(BackendError::Cancelled.into());
            }
            let nonce = Arc::new(());
            let evidence_sha256 =
                review_fingerprint(&fresh, &input, &self.reviewer).map_err(state_error)?;
            let call = IndependentReviewCall {
                nonce: Arc::clone(&nonce),
                round: input.round,
                reviewer: self.reviewer.clone(),
                evidence_sha256: evidence_sha256.clone(),
            };
            let admission = RoleAdmissionHost {
                owner: Arc::clone(&self.owner),
                assignment: self.reviewer_assignment.clone(),
                scheduler_token_ceiling: self.scheduler_token_ceiling,
                state: Arc::clone(&self.state),
            };
            let reply = self
                .roles
                .review_admitted(call, input.clone(), admission, cancel)
                .await?;
            if !Arc::ptr_eq(&reply.call.nonce, &nonce)
                || reply.call.round != input.round
                || reply.call.reviewer != self.reviewer
                || reply.call.evidence_sha256 != evidence_sha256
            {
                return Err(StepError::new(
                    BackendError::Blocked(
                        "fresh independent reviewer did not return this exact authorized evidence"
                            .into(),
                    ),
                    reply.output.usage,
                ));
            }
            self.accept_reviewer(fresh, &input, &reply.output, cancel)?;
            Ok(reply.output)
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        _: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            if !self
                .checks
                .iter()
                .any(|approved| approved.name == check.name && approved.command == check.command)
            {
                return Err(BackendError::Blocked(
                    "local verification check is outside native approval".into(),
                )
                .into());
            }
            #[cfg(test)]
            if matches!(&self.verifier, RunVerifier::Portable) {
                return self.verify_portable_check(check, cancel).await;
            }
            let host = CheckAdmissionHost {
                owner: Arc::clone(&self.owner),
                state: Arc::clone(&self.state),
            };
            let job = {
                let state = self.state().map_err(state_error)?;
                state
                    .tree()
                    .map_err(state_error)?
                    .prepare_check_job(cancel)
                    .map_err(state_error)?
            };
            // The owned executor is driven without any borrowed project
            // lock; it may await an independent native approval or join.
            let completed = self
                .verifier
                .disk()
                .map_err(state_error)?
                .execute(job, check.clone(), host, cancel)
                .await?;
            let mut state = self.state().map_err(state_error)?;
            let checked = state
                .tree()
                .map_err(state_error)?
                .accept_check_job(completed, cancel)
                .map_err(checker_state_error)?;
            let actual = checked
                .checks()
                .first()
                .context("required native check produced no record")
                .map_err(state_error)?
                .clone();
            state.checked.push(checked);
            drop(state);
            Ok(VerifyOutput {
                check: actual,
                usage: CallUsage::default(),
            })
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod oms_login_payload_tests;

mod native_decision_contract;
pub use native_decision_contract::{
    NativeProjectDecisionConsent, NativeProjectDecisionOffer, NativeProjectDecisionResult,
    NativeProjectDecisionSettings, NativeProjectReviewAnalysis, NativeReviewerRequest,
};
mod native_checker_broker;
pub use native_checker_broker::{
    native_checker_broker, NativeBuiltinCheckerDispatch, NativeBuiltinCheckerOffer,
    NativeCheckerBrokerHost, NativeCheckerBrokerOffer, NativeCheckerBrokerRegistration,
    NativeCheckerBrokerRequest,
};
mod native_broker_lifecycle;
pub use native_broker_lifecycle::{
    NativeApprovalRetirement, NativeApprovalWatch, NativeRoleCompletion,
};
mod native_decision_broker;
pub use native_decision_broker::{
    NativeDecisionBrokerDispatch, NativeDecisionBrokerOffer, NativeDecisionBrokerRequest,
};
mod native_worker_broker;
pub use native_worker_broker::{
    native_worker_broker, NativeProjectBrokerRequest, NativeWorkerBrokerDispatch,
    NativeWorkerBrokerHost, NativeWorkerBrokerOffer, NativeWorkerBrokerRegistration,
    NativeWorkerBrokerRequest,
};
mod native_worker_contract;
pub use native_worker_contract::{
    NativeProjectWorkerConsent, NativeProjectWorkerContractor, NativeProjectWorkerOffer,
    NativeProjectWorkerSettings,
};

#[cfg(test)]
mod portable_tests;
#[cfg(all(test, target_os = "linux"))]
mod tests;
