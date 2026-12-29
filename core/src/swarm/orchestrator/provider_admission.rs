//! A separate native approval for disclosure and a token allowance to the
//! already-selected official API credential. It is not a claim about the
//! provider's billing account/organization. Only a consumed native
//! dispatch lease may enroll the fixed single-role carrier.

use std::{
    ops::ControlFlow,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};

use super::{is_inside_swarm, Conversation, IdleScratchBinding, SwarmHostIntake};
use crate::session::client::{NativeRolePublication, OwnedNativeSessionLease};
use crate::{
    client::restricted_budget::{
        consume_native_role_consent, execute_native_role, CountedOpenAiModel, CountedRoleModel,
        NativeAttemptAccounting, NativeProjectBudget, PreparedRoleCall, ProviderAttemptUsage,
        ProviderRoleResult, ProviderRunBalance, ProviderRunLimits, SelectedOpenAiSession,
    },
    swarm::{project_tree::ProjectRoleLease, PrivateProjectWorktree, SwarmRole},
};

#[cfg(all(test, target_os = "linux"))]
use crate::client::restricted_budget::AUTHORITY;
#[cfg(all(test, target_os = "linux"))]
const PROFILE: &str = "openai";
const MAX_APPROVAL_AGE: Duration = Duration::from_secs(120);
const MAX_SCOPE_FILES: usize = 32;
const MAX_CONTEXT_BYTES: usize = 8 * 1024;

// Only host-typed, primary-account roles of the one admitted public-base
// overlay get these byte ceilings. They bound the complete serialized
// envelopes, not an estimate or a truncated prefix. Count/generation,
// billable token limits, output caps and actual native display remain bound.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PayloadRoute {
    GenericWorker,
    TypedWhole,
    TypedFiles,
}

#[derive(Clone, Copy)]
struct PayloadLimits {
    task: usize,
    context: usize,
}

impl PayloadLimits {
    fn for_role(
        tree: &PrivateProjectWorktree,
        model: CountedRoleModel,
        role: SwarmRole,
        route: PayloadRoute,
    ) -> Self {
        let ordinary = Self {
            task: MAX_CONTEXT_BYTES,
            context: MAX_CONTEXT_BYTES,
        };
        if !tree.fixed_login_role_scope()
            || !matches!(model, CountedRoleModel::OpenAi(_))
            || route == PayloadRoute::GenericWorker
        {
            return ordinary;
        }
        match role {
            // One existing 7,690-byte input (including JSON escaping), plus
            // actual observed metadata, bounded direct task and repair notes.
            SwarmRole::Worker => Self {
                task: 12 * 1024,
                context: 24 * 1024,
            },
            // The host-generated, untruncated old/new whole-file diff,
            // exact local evidence, and the second layer of JSON encoding.
            SwarmRole::Reviewer => Self {
                task: 36 * 1024,
                context: 48 * 1024,
            },
            SwarmRole::Coordinator | SwarmRole::Verifier => ordinary,
        }
    }
}
const MAX_ROLE_TOKENS: u64 = 128_000;
const WORKER_INSTRUCTIONS: &str = "Propose edits to the explicitly selected private files only. Return inert text; do not invoke tools or access other resources.";
const COORDINATOR_INSTRUCTIONS: &str = "Propose a bounded task plan only, using the admitted project paths and requested check descriptions. Return inert JSON. No tools, shell, execution, workspace access or permission changes.";
const REVIEWER_INSTRUCTIONS: &str = "Perform a fresh independent code review of the exact provided private diff and host-issued check evidence. Return inert JSON findings; do not assume checks passed or use another role's conclusions. No tools, shell, file writes or authorization changes.";

/// Explicit one-invocation native user selection, not a capability.
///
/// The public generic request is Worker-only. Typed native Coordinator and
/// Reviewer entry points have their own exact disclosure contract; no raw
/// role string can enroll those roles or a different provider.
pub struct ProviderRoleRequest {
    pub role: SwarmRole,
    pub provider_id: String,
    pub model_slug: String,
    pub selected_files: Vec<String>,
    pub task: String,
    pub total_token_limit: u64,
    pub total_count_requests: u32,
    pub total_generation_requests: u32,
    pub output_token_limit: u64,
}

struct RoleScope {
    session: String,
    session_binding: IdleScratchBinding,
    account: SelectedOpenAiSession,
    secondary: Option<Arc<crate::swarm::london_role::LondonWorkerGrant>>,
    anthropic: Option<Arc<crate::swarm::anthropic_role::AnthropicWorkerGrant>>,
    revision: u64,
    tree_sha256: String,
    selected: Vec<String>,
    dependency_scope: Option<ProjectRoleLease>,
    role: SwarmRole,
    limits: ProviderRunLimits,
    displayed_balance: ProviderRunBalance,
    cap: u64,
    call: PreparedRoleCall,
}

/// Exact immutable approval content for the native terminal.
///
/// A frontend must show the complete scope, including both request documents, before
/// accepting a fresh direct challenge. No credentials or local key hashes
/// occur in this view.
pub struct ProviderRoleOffer {
    epoch: Arc<()>,
    scope: RoleScope,
    deadline: Instant,
    budget_redisclosed: bool,
    code: String,
}

impl ProviderRoleOffer {
    /// Original, non-renewable native challenge expiry.
    pub fn expires_at(&self) -> Instant {
        self.deadline
    }

    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    pub(in crate::swarm) fn budget_redisclosed(&self) -> bool {
        self.budget_redisclosed
    }

    #[must_use]
    pub fn role(&self) -> SwarmRole {
        self.scope.role
    }

    #[must_use]
    pub fn provider_id(&self) -> &'static str {
        self.scope.call.model.provider_id()
    }

    /// An explicitly detached local account, not a verified payor identity.
    #[must_use]
    pub fn secondary_profile_label(&self) -> Option<&str> {
        self.scope
            .secondary
            .as_ref()
            .map(|grant| grant.registration.label())
            .or_else(|| {
                self.scope
                    .anthropic
                    .as_ref()
                    .map(|_| crate::swarm::anthropic_role::PROFILE_LABEL)
            })
    }

    #[must_use]
    pub fn is_anthropic_worker(&self) -> bool {
        self.scope.call.model == CountedRoleModel::AnthropicHaiku45
    }

    #[must_use]
    pub fn required_token_reservation(&self) -> u64 {
        if self.is_anthropic_worker() {
            crate::client::restricted_budget::anthropic_haiku::MAX_INPUT_TOKENS + self.output_cap()
        } else {
            self.output_cap()
        }
    }

    #[must_use]
    pub fn authority(&self) -> &'static str {
        self.scope.call.model.authority()
    }

    #[must_use]
    pub fn model(&self) -> &'static str {
        self.scope.call.model.slug()
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.scope.session
    }

    #[must_use]
    pub fn current_session_model(&self) -> &str {
        self.scope.account.current_model()
    }

    #[must_use]
    pub fn token_budget(&self) -> u64 {
        self.scope.limits.tokens
    }

    #[must_use]
    pub fn run_limits(&self) -> ProviderRunLimits {
        self.scope.limits
    }

    #[must_use]
    pub fn run_balance(&self) -> ProviderRunBalance {
        self.scope.displayed_balance
    }

    #[must_use]
    pub fn output_cap(&self) -> u64 {
        self.scope.cap
    }

    #[must_use]
    pub fn revision(&self) -> u64 {
        self.scope.revision
    }

    /// The separately typed scoped Worker has approved exact selected
    /// file dependencies rather than permission for arbitrary new context.
    #[must_use]
    pub fn file_dependencies_only(&self) -> bool {
        self.scope.dependency_scope.is_some()
    }

    #[must_use]
    pub fn tree_sha256(&self) -> &str {
        &self.scope.tree_sha256
    }

    #[must_use]
    pub fn count_json(&self) -> &str {
        self.scope.call.count_json()
    }

    #[must_use]
    pub fn generation_json(&self) -> &str {
        self.scope.call.generation_json()
    }
}

/// One owned, current-session local consent. Not a provider receipt, key,
/// persistent setting, workspace-wide permission or completed run.
pub struct ApprovedRoleConsent {
    epoch: Arc<()>,
    budget: Arc<NativeProjectBudget>,
    scope: RoleScope,
    expires: Instant,
}

impl ApprovedRoleConsent {
    #[must_use]
    pub fn expires_at(&self) -> Instant {
        self.expires
    }
}

/// Sealed, ephemeral native-to-counted-host handoff. Created only after
/// consuming the challenge and rechecking the current owner and session.
pub struct CountedNativePermit<'a> {
    native_run: Arc<()>,
    role: SwarmRole,
    call: PreparedRoleCall,
    budget: Arc<NativeProjectBudget>,
    expires: Instant,
    account: &'a SelectedOpenAiSession,
}

impl<'a> CountedNativePermit<'a> {
    pub(crate) fn into_parts(
        self,
    ) -> (
        Arc<()>,
        SwarmRole,
        PreparedRoleCall,
        Arc<NativeProjectBudget>,
        Instant,
        &'a SelectedOpenAiSession,
    ) {
        (
            self.native_run,
            self.role,
            self.call,
            self.budget,
            self.expires,
            self.account,
        )
    }
}

pub(super) enum NativeTransportSelection {
    Official,
    #[cfg(all(test, target_os = "linux"))]
    Fixture(crate::client::restricted_budget::NativeRoleFixture),
    #[cfg(all(test, target_os = "linux"))]
    LondonFixture,
    #[cfg(all(test, target_os = "linux"))]
    AnthropicFixture(crate::client::restricted_budget::NativeRoleFixture),
}

/// One non-cloneable native lease over the actual current session and
/// private project. It is intentionally borrowed by the execution future,
/// not serialized or sent to a worker.
pub struct NativeRoleDispatch<'a> {
    native_run: Arc<()>,
    role: SwarmRole,
    budget: Arc<NativeProjectBudget>,
    session: &'a OwnedNativeSessionLease,
    account: &'a SelectedOpenAiSession,
    project_scope: &'a ProjectRoleLease,
    anthropic: Option<&'a crate::swarm::anthropic_role::AnthropicWorkerGrant>,
    accounting: Arc<Mutex<NativeAttemptAccounting>>,
    expires: Instant,
}

pub(super) struct PreparedNativeInvocation {
    project_scope: ProjectRoleLease,
    budget: Arc<NativeProjectBudget>,
    session: OwnedNativeSessionLease,
    account: SelectedOpenAiSession,
    secondary: Option<Arc<crate::swarm::london_role::LondonWorkerGrant>>,
    anthropic: Option<Arc<crate::swarm::anthropic_role::AnthropicWorkerGrant>>,
    role: SwarmRole,
    call: PreparedRoleCall,
    accounting: Arc<Mutex<NativeAttemptAccounting>>,
    expires: Instant,
}

impl PreparedNativeInvocation {
    pub(super) fn accounting(&self) -> Arc<Mutex<NativeAttemptAccounting>> {
        Arc::clone(&self.accounting)
    }
}

pub(super) struct OwnedNativeRoleResult {
    pub(super) output: ProviderRoleResult,
    pub(super) publication: Option<NativeRolePublication>,
}

#[allow(
    clippy::too_many_lines,
    reason = "keep the closed provider dispatch alternatives in one auditable match and one common publication gate"
)]
pub(super) async fn dispatch_prepared_native_invocation(
    invocation: PreparedNativeInvocation,
    cancel: &tokio_util::sync::CancellationToken,
    transport: NativeTransportSelection,
) -> Result<OwnedNativeRoleResult> {
    let PreparedNativeInvocation {
        project_scope,
        budget,
        session,
        account,
        secondary,
        anthropic,
        role,
        call,
        accounting,
        expires,
    } = invocation;
    let native_run = Arc::new(());
    let lease = NativeRoleDispatch {
        native_run: Arc::clone(&native_run),
        role,
        budget: Arc::clone(&budget),
        session: &session,
        account: &account,
        project_scope: &project_scope,
        anthropic: anthropic.as_deref(),
        accounting,
        expires,
    };
    let target = call.model;
    let permit = lease
        .handoff(|| CountedNativePermit {
            native_run,
            role,
            call,
            budget,
            expires,
            account: &account,
        })
        .map_err(anyhow::Error::msg)?;
    let mut output = match (target, transport) {
        (CountedRoleModel::OpenAi(_), NativeTransportSelection::Official) => {
            let credential =
                lease.primary_credential(secondary.is_none() && anthropic.is_none())?;
            execute_native_role(permit, &lease, credential, cancel).await
        }
        #[cfg(all(test, target_os = "linux"))]
        (CountedRoleModel::OpenAi(_), NativeTransportSelection::Fixture(fixture)) => {
            let credential =
                lease.primary_credential(secondary.is_none() && anthropic.is_none())?;
            fixture.execute(permit, &lease, credential, cancel).await
        }
        (CountedRoleModel::AnthropicHaiku45, NativeTransportSelection::Official) => {
            let grant = anthropic
                .as_ref()
                .context("checked Anthropic recipient unavailable")?;
            ensure!(
                role == SwarmRole::Worker && expires <= grant.until && secondary.is_none(),
                "secondary role scope changed"
            );
            crate::client::restricted_budget::execute_native_anthropic_role(
                permit,
                &lease,
                grant.credential().to_owned(),
                cancel,
            )
            .await
        }
        #[cfg(all(test, target_os = "linux"))]
        (
            CountedRoleModel::AnthropicHaiku45,
            NativeTransportSelection::AnthropicFixture(fixture),
        ) => {
            let grant = anthropic
                .as_ref()
                .context("checked Anthropic fixture recipient unavailable")?;
            ensure!(
                role == SwarmRole::Worker && expires <= grant.until && secondary.is_none(),
                "secondary role scope changed"
            );
            fixture
                .execute_anthropic(permit, &lease, grant.credential().to_owned(), cancel)
                .await
        }
        // No ordinary/production HTTP client or current OpenAI credential is
        // ever queried for this secondary destination. Only a separately
        // registered and checked numeric peer can exercise it inside a test.
        #[cfg(all(test, target_os = "linux"))]
        (CountedRoleModel::BedrockLondonSonnet46, NativeTransportSelection::LondonFixture) => {
            let grant = secondary
                .as_ref()
                .context("checked London recipient unavailable")?;
            ensure!(
                role == SwarmRole::Worker && expires <= grant.until,
                "secondary role scope changed"
            );
            let sender = &grant.registration;
            sender
                .carrier
                .clone()
                .execute_london(permit, &lease, &sender.synthetic_bearer, cancel)
                .await
        }
        _ => Err("secondary billed transport is not independently enrolled; no model request"),
    }
    .map_err(anyhow::Error::msg)?;
    let publication = if output.text.is_some() {
        let current = project_scope
            .live()
            .map_err(|_| "native project scope changed before publication")
            .and_then(|active| {
                let accepted = session.publication(&account, &lease.budget, expires, cancel);
                drop(active);
                accepted
            });
        match current {
            Ok(publication) => Some(publication),
            Err(reason) => {
                output.text = None;
                output.blocked_reason = Some(reason.into());
                None
            }
        }
    } else {
        None
    };
    Ok(OwnedNativeRoleResult {
        output,
        publication,
    })
}

impl NativeRoleDispatch<'_> {
    fn primary_credential(
        &self,
        no_secondary: bool,
    ) -> Result<crate::client::restricted_budget::SelectedApiCredential> {
        ensure!(
            no_secondary,
            "OpenAI role cannot borrow a secondary registration"
        );
        self.handoff(|| self.session.selected_credential(self.account))
            .map_err(anyhow::Error::msg)?
            .context("approved selected credential no longer available")
    }

    /// The carrier accepts only the credential held by this exact secondary
    /// grant, never an ambient key, worker-supplied bearer or primary key.
    pub(crate) fn anthropic_credential_matches(&self, raw: &str) -> bool {
        self.anthropic.is_some_and(|grant| {
            self.role == SwarmRole::Worker
                && Instant::now() < grant.until
                && grant.credential() == raw
        })
    }

    pub(crate) fn record_generation_reservation(&self, tokens: u64) {
        self.accounting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reserved_generation = Some(tokens);
    }
    pub(crate) fn record_generation_enqueue(&self) {
        self.accounting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation_submitted = true;
    }
    pub(crate) fn record_generation_settlement(&self, receipt: ProviderAttemptUsage) {
        self.accounting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .confirmed = Some(receipt);
    }
    pub(crate) fn attempt_accounting(&self) -> NativeAttemptAccounting {
        *self
            .accounting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn matches_run(
        &self,
        native_run: &Arc<()>,
        role: SwarmRole,
        budget: &Arc<NativeProjectBudget>,
    ) -> bool {
        Arc::ptr_eq(&self.native_run, native_run)
            && Arc::ptr_eq(&self.budget, budget)
            && self.role == role
    }

    pub(crate) fn account(&self) -> &SelectedOpenAiSession {
        self.account
    }

    pub(crate) fn session_revocation(&self) -> &tokio_util::sync::CancellationToken {
        self.session.revocation()
    }

    pub(crate) fn project_revocation(&self) -> &tokio_util::sync::CancellationToken {
        self.project_scope.owner().revocation()
    }

    /// Only a bounded synchronous enqueue/acceptance under the project
    /// owner and submission publication gates. No I/O or awaits in action.
    pub(crate) fn handoff<T, F: FnOnce() -> T>(&self, action: F) -> Result<T, &'static str> {
        self.session.current_idle()?;
        let active = self
            .project_scope
            .live()
            .map_err(|_| "native project dependency scope changed or owner revoked")?;
        let result = self.session.handoff(self.account, self.expires, action);
        drop(active);
        result
    }
}

impl RoleScope {
    fn ensure_current(
        &self,
        host: &SwarmHostIntake,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
    ) -> Result<()> {
        ensure_project_owner(host, conversation, tree)?;
        ensure!(
            self.session == conversation.session_id()
                && conversation
                    .idle_scratch_binding()
                    .is_some_and(|now| self.session_binding.same_as(&now))
                && conversation.counted_swarm_session().as_ref() == Some(&self.account),
            "selected provider credential or session changed; reapprove the role"
        );
        if let Some(grant) = &self.secondary {
            ensure!(
                host.london_worker
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, grant))
                    && grant.current(conversation, tree),
                "checked London account, project or session changed; no role send"
            );
        }
        if let Some(grant) = &self.anthropic {
            ensure!(
                host.anthropic_worker
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, grant))
                    && grant.current(conversation, tree),
                "checked Anthropic account, project or session changed; no role send"
            );
        }
        if let Some(scope) = &self.dependency_scope {
            ensure!(
                tree.owns_gate(scope.owner()),
                "scoped role belongs to a different project"
            );
            drop(scope.live()?);
        } else {
            ensure!(
                self.revision == tree.revision() && self.tree_sha256 == tree.tree_sha256(),
                "private project revision changed; reapprove the exact context"
            );
        }
        // This checks the live private disk projection, not just its
        // remembered digest. A modified tree is never a new disclosure scope.
        drop(tree.observe(&self.selected)?);
        Ok(())
    }
}

fn ensure_project_owner(
    host: &SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
) -> Result<()> {
    ensure!(
        !is_inside_swarm()
            && tree.current_for(conversation)
            && host
                .project_owner
                .as_ref()
                .is_some_and(|owner| tree.owned_by(owner)),
        "private project owner or idle session changed"
    );
    Ok(())
}

fn prepare_role_payload(
    model: CountedRoleModel,
    tree: &PrivateProjectWorktree,
    request: &ProviderRoleRequest,
    role: SwarmRole,
    file_dependencies: bool,
    limits: PayloadLimits,
) -> Result<(PreparedRoleCall, Option<ProjectRoleLease>)> {
    let (selected_files, dependency_scope) = if file_dependencies {
        let snapshot = tree.capture_role_snapshot(&request.selected_files, false)?;
        (snapshot.files, Some(snapshot.lease))
    } else {
        (
            tree.observe(&request.selected_files)?.files().to_vec(),
            None,
        )
    };
    let scope_text = if file_dependencies {
        "only these selected file identities and versions are dependencies; unrelated private edits may advance the project revision; no other paths are disclosed or writable"
    } else {
        "the entire exact private project revision must remain current"
    };
    let payload = if file_dependencies {
        serde_json::to_string(&serde_json::json!({
            "task":request.task,"dependency_scope":scope_text,
            "selected_private_files":selected_files,
        }))?
    } else {
        serde_json::to_string(&serde_json::json!({
            "task":request.task,"selected_private_files":selected_files,
        }))?
    };
    ensure!(
        payload.len() <= limits.context,
        "complete selected context exceeds this native role's approval limit; no truncation or request"
    );
    let instructions = match role {
        SwarmRole::Worker => WORKER_INSTRUCTIONS,
        SwarmRole::Coordinator => COORDINATOR_INSTRUCTIONS,
        SwarmRole::Reviewer => REVIEWER_INSTRUCTIONS,
        SwarmRole::Verifier => anyhow::bail!("the local verifier cannot use a model consent"),
    };
    let call = PreparedRoleCall::prepare(model, instructions, &payload, request.output_token_limit)
        .map_err(anyhow::Error::msg)?;
    Ok((call, dependency_scope))
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "independent native provider disclosure admission"
)]
impl SwarmHostIntake {
    /// A second native offer, only after a separately confirmed worktree.
    /// Does not read the keyring, discover another provider, change the main
    /// session model, access the original working tree, or send any request.
    pub fn prepare_provider_role(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        request: ProviderRoleRequest,
    ) -> Result<ProviderRoleOffer> {
        self.prepare_scoped_role(
            conversation,
            tree,
            request,
            SwarmRole::Worker,
            PayloadRoute::GenericWorker,
        )
    }

    /// Only the native typed decision adapters construct these authorized
    /// role requests. Generic worker admission remains Worker-only.
    pub(super) fn prepare_native_decision_role(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        request: ProviderRoleRequest,
        expected_role: SwarmRole,
    ) -> Result<ProviderRoleOffer> {
        self.epoch = Arc::new(());
        ensure!(
            matches!(expected_role, SwarmRole::Coordinator | SwarmRole::Reviewer),
            "native decision role must be Coordinator or Reviewer"
        );
        self.prepare_scoped_role(
            conversation,
            tree,
            request,
            expected_role,
            PayloadRoute::TypedWhole,
        )
    }

    /// Only the host's typed Worker broker uses file-dependency approval.
    /// The normal public Worker and decision roles remain whole-revision.
    pub(super) fn prepare_native_typed_worker_role(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        request: ProviderRoleRequest,
        file_dependencies: bool,
    ) -> Result<ProviderRoleOffer> {
        let route = if file_dependencies {
            PayloadRoute::TypedFiles
        } else {
            PayloadRoute::TypedWhole
        };
        self.prepare_scoped_role(conversation, tree, request, SwarmRole::Worker, route)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one exact role admission binds recipient, session, project and shared allowance before creating the immutable offer"
    )]
    fn prepare_scoped_role(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        request: ProviderRoleRequest,
        expected_role: SwarmRole,
        route: PayloadRoute,
    ) -> Result<ProviderRoleOffer> {
        let file_dependencies = route == PayloadRoute::TypedFiles;
        // Invalidate older unconsumed offers without destroying the project
        // owner; even a failed new attempt must not leave a stale consent.
        self.epoch = Arc::new(());
        ensure_project_owner(self, conversation, tree)?;
        ensure!(
            request.provider_id != "openai" || !CountedOpenAiModel::retired(&request.model_slug),
            CountedOpenAiModel::RETIRED_MESSAGE
        );
        let allowed = "this counted profile supports only the explicitly selected native role and model ID on official OpenAI or a separately enrolled native Worker";
        let model = CountedRoleModel::from_assignment(&request.provider_id, &request.model_slug)
            .context(allowed)?;
        ensure!(request.role == expected_role, "{allowed}");
        let secondary = match model {
            CountedRoleModel::OpenAi(_) | CountedRoleModel::AnthropicHaiku45 => None,
            CountedRoleModel::BedrockLondonSonnet46 => {
                ensure!(
                    expected_role == SwarmRole::Worker && file_dependencies,
                    "secondary account is only enrolled for the scoped native Worker"
                );
                let grant = self
                    .london_worker
                    .as_ref()
                    .filter(|grant| grant.current(conversation, tree))
                    .context(
                        "no current checked London Worker recipient for this project and session",
                    )?;
                Some(Arc::clone(grant))
            }
        };
        let anthropic = if model == CountedRoleModel::AnthropicHaiku45 {
            ensure!(
                expected_role == SwarmRole::Worker
                    && file_dependencies
                    && request.output_token_limit <= 4096,
                "secondary Anthropic only supports the bounded typed scoped Worker"
            );
            Some(Arc::clone(
                self.anthropic_worker
                    .as_ref()
                    .filter(|grant| grant.current(conversation, tree))
                    .context(
                        "no current checked Anthropic recipient for this project and session",
                    )?,
            ))
        } else {
            None
        };
        let run_cap = if self
            .anthropic_worker
            .as_ref()
            .is_some_and(|grant| grant.current(conversation, tree))
        {
            crate::swarm::anthropic_role::MAX_SHARED_TOKENS
        } else {
            MAX_ROLE_TOKENS
        };
        ensure!(
            (16..=MAX_ROLE_TOKENS).contains(&request.output_token_limit)
                && request.output_token_limit <= request.total_token_limit
                && request.total_token_limit <= run_cap
                && (1..=32).contains(&request.total_count_requests)
                && (1..=32).contains(&request.total_generation_requests),
            "invalid shared run token/count/generation limits"
        );
        let bounds = PayloadLimits::for_role(tree, model, expected_role, route);
        ensure!(
            !request.task.trim().is_empty()
                && request.task.len() <= bounds.task
                && (expected_role != SwarmRole::Worker || !request.selected_files.is_empty())
                && request.selected_files.len() <= MAX_SCOPE_FILES,
            "a bounded explicit task and selected context are required"
        );
        let account = conversation.counted_swarm_session().context(
            "the current session has no eligible credential-bound official OpenAI profile; refusing fallback"
        )?;
        let limits = ProviderRunLimits {
            tokens: request.total_token_limit,
            count_requests: request.total_count_requests,
            generation_requests: request.total_generation_requests,
        };
        let displayed_balance = self
            .project_owner
            .as_ref()
            .context("private project owner disappeared")?
            .0
            .preview_provider_budget(limits, &account)?;
        ensure!(
            !displayed_balance.frozen,
            "provider run budget frozen; no new role admitted"
        );
        if anthropic.is_some() {
            ensure!(displayed_balance.remaining_tokens >= crate::client::restricted_budget::anthropic_haiku::MAX_INPUT_TOKENS + request.output_token_limit
                && displayed_balance.remaining_generations > 0,
                "remaining shared allowance cannot reserve the full Anthropic input window and output cap; no Worker request sent");
        }
        let (call, dependency_scope) = prepare_role_payload(
            model,
            tree,
            &request,
            expected_role,
            file_dependencies,
            bounds,
        )?;
        let deadline = Instant::now() + MAX_APPROVAL_AGE;
        let deadline = secondary
            .as_ref()
            .map_or(deadline, |grant| deadline.min(grant.until));
        let deadline = anthropic
            .as_ref()
            .map_or(deadline, |grant| deadline.min(grant.until));
        let scope = RoleScope {
            session: conversation.session_id().to_owned(),
            session_binding: conversation
                .idle_scratch_binding()
                .context("native session changed during provider approval")?,
            account,
            secondary,
            anthropic,
            revision: tree.revision(),
            tree_sha256: tree.tree_sha256(),
            selected: request.selected_files,
            dependency_scope,
            role: request.role,
            limits,
            displayed_balance,
            cap: request.output_token_limit,
            call,
        };
        scope.ensure_current(self, conversation, tree)?;
        self.issue_role_offer(scope, deadline, false)
    }

    fn issue_role_offer(
        &mut self,
        scope: RoleScope,
        deadline: Instant,
        budget_redisclosed: bool,
    ) -> Result<ProviderRoleOffer> {
        self.scratch_serial = self
            .scratch_serial
            .checked_add(1)
            .context("native confirmations exhausted; reopen OMS")?;
        let code = rand::Rng::gen_range(&mut rand::thread_rng(), 0..1_000_000u32);
        Ok(ProviderRoleOffer {
            epoch: Arc::clone(&self.epoch),
            scope,
            deadline,
            budget_redisclosed,
            code: format!("{code:06}{}", self.scratch_serial),
        })
    }

    /// A native display owner calls this only after proving the restored
    /// terminal handoff accepted direct input over the complete exact scope.
    /// One-use local consent is distinct from verified remote transport.
    pub fn confirm_provider_role(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: ProviderRoleOffer,
        typed_code: &str,
        expires: Instant,
    ) -> Result<ApprovedRoleConsent> {
        self.confirm_role_or_redisclose(conversation, tree, offer, typed_code, expires, false)?
            .continue_value()
            .context("provider budget changed before approval")
    }

    pub(super) fn confirm_role_or_redisclose(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        mut offer: ProviderRoleOffer,
        typed_code: &str,
        expires: Instant,
        may_redisclose: bool,
    ) -> Result<ControlFlow<ProviderRoleOffer, ApprovedRoleConsent>> {
        let epoch_matches = Arc::ptr_eq(&self.epoch, &offer.epoch);
        self.epoch = Arc::new(());
        let expires = expires.min(offer.deadline);
        ensure!(
            epoch_matches && typed_code == offer.code && Instant::now() < expires,
            "provider role confirmation expired, changed or did not match"
        );
        offer.scope.ensure_current(self, conversation, tree)?;
        ensure!(
            Instant::now() < expires,
            "provider role confirmation expired"
        );
        let owner = &self
            .project_owner
            .as_ref()
            .context("private project owner disappeared")?
            .0;
        let active = owner.live()?;
        let budget = conversation.with_counted_swarm_handoff(
            &offer.scope.session_binding,
            &offer.scope.account,
            expires,
            || {
                owner.confirm_provider_budget(
                    offer.scope.limits,
                    &offer.scope.account,
                    offer.scope.displayed_balance,
                )
            },
        );
        drop(active);
        let budget = match budget.context("native session changed before budget confirmation")?? {
            ControlFlow::Continue(budget) => budget,
            ControlFlow::Break(actual) => {
                ensure!(
                    may_redisclose
                        && offer.role() == SwarmRole::Worker
                        && offer.file_dependencies_only()
                        && !actual.frozen
                        && actual.remaining_tokens >= offer.required_token_reservation()
                        && (offer.is_anthropic_worker() || actual.remaining_counts > 0)
                        && actual.remaining_generations > 0
                        && Instant::now() < expires,
                    "provider budget changed before approval"
                );
                // The old code was consumed above, but the mismatch did not
                // issue a budget permit or create any dispatch. Preserve the
                // exact account, grant, role, task, file leases and wire bytes.
                offer.scope.displayed_balance = actual;
                return self
                    .issue_role_offer(offer.scope, expires, true)
                    .map(ControlFlow::Break);
            }
        };
        Ok(ControlFlow::Continue(ApprovedRoleConsent {
            epoch: Arc::clone(&self.epoch),
            budget,
            scope: offer.scope,
            expires,
        }))
    }

    /// Consume the one-use approval at the counted host boundary, never the
    /// legacy role client. Until an independently reviewed live carrier is
    /// enrolled this returns an explicit refusal, with no provider traffic.
    pub fn consume_provider_role(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: ApprovedRoleConsent,
    ) -> Result<()> {
        let epoch_matches = Arc::ptr_eq(&self.epoch, &consent.epoch);
        self.epoch = Arc::new(());
        ensure!(
            epoch_matches && Instant::now() < consent.expires,
            "provider role approval expired or changed"
        );
        consent.scope.ensure_current(self, conversation, tree)?;
        ensure!(
            Instant::now() < consent.expires,
            "provider role approval expired"
        );
        let owner = self
            .project_owner
            .as_ref()
            .context("private project owner disappeared")?;
        let active = owner.0.live()?;
        // The current closed carrier handoff is synchronous and never reads
        // credentials or opens a socket. A future wire adapter must use the
        // same guard at EACH actual count/generation dispatch, together with
        // its budget gate; never keep the guards across network I/O.
        let result = conversation.with_counted_swarm_handoff(
            &consent.scope.session_binding,
            &consent.scope.account,
            consent.expires,
            || {
                consume_native_role_consent(CountedNativePermit {
                    native_run: Arc::new(()),
                    role: consent.scope.role,
                    call: consent.scope.call,
                    budget: consent.budget,
                    expires: consent.expires,
                    account: &consent.scope.account,
                })
            },
        );
        drop(active);
        result
            .context("native session changed before provider handoff")?
            .map_err(anyhow::Error::msg)
    }

    /// One explicitly approved provider-only worker response. It cannot
    /// activate the whole swarm, execute tools, or apply project edits.
    /// The caller must drive its cancellation token from the native host.
    /// A real request is only possible after consuming the complete native
    /// offer on the current selected official API credential.
    pub async fn execute_provider_role(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: ApprovedRoleConsent,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<ProviderRoleResult> {
        self.execute_provider_role_inner(
            conversation,
            tree,
            consent,
            cancel,
            NativeTransportSelection::Official,
        )
        .await
    }

    /// Test-only bridge for the native worker contractor. No raw request,
    /// account or arbitrary endpoint can replace the owned consent.
    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) async fn execute_provider_role_fixture_for_worker(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: ApprovedRoleConsent,
        cancel: &tokio_util::sync::CancellationToken,
        fixture: crate::client::restricted_budget::NativeRoleFixture,
    ) -> Result<ProviderRoleResult> {
        self.execute_provider_role_inner(
            conversation,
            tree,
            consent,
            cancel,
            NativeTransportSelection::Fixture(fixture),
        )
        .await
    }

    async fn execute_provider_role_inner(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: ApprovedRoleConsent,
        cancel: &tokio_util::sync::CancellationToken,
        transport: NativeTransportSelection,
    ) -> Result<ProviderRoleResult> {
        let invocation = self.prepare_owned_dispatch(conversation, tree, consent, cancel)?;
        dispatch_prepared_native_invocation(invocation, cancel, transport)
            .await
            .map(|result| result.output)
    }

    // Consume the current native approval synchronously; snapshot validation
    // is complete before returning the non-cloneable host invocation. The
    // HTTP future no longer needs a mutable host or worktree borrow.
    pub(super) fn prepare_owned_dispatch(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        consent: ApprovedRoleConsent,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<PreparedNativeInvocation> {
        let epoch_matches = Arc::ptr_eq(&self.epoch, &consent.epoch);
        self.epoch = Arc::new(());
        ensure!(
            epoch_matches && Instant::now() < consent.expires && !cancel.is_cancelled(),
            "provider role approval expired, changed or cancelled"
        );
        consent.scope.ensure_current(self, conversation, tree)?;
        let RoleScope {
            session_binding,
            account,
            secondary,
            anthropic,
            role,
            call,
            dependency_scope,
            ..
        } = consent.scope;
        // Only an explicit typed file-dependency approval can retain a
        // selected-scope lease. Legacy offers keep the global guarantee.
        let project_scope = match dependency_scope {
            Some(scope) => scope,
            None => tree.capture_role_snapshot(&[], true)?.lease,
        };
        let session = conversation
            .own_native_session(session_binding, &account, consent.expires)
            .context("native conversation could not issue current owned session lease")?;
        Ok(PreparedNativeInvocation {
            project_scope,
            budget: consent.budget,
            session,
            account,
            secondary,
            anthropic,
            role,
            call,
            accounting: Arc::new(Mutex::new(NativeAttemptAccounting::default())),
            expires: consent.expires,
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
