//! A separate stateless host path for counted Requests. Ordinary HTTP
//! clients do not route here. A single native-confirmed role can select
//! only its already-bound official provider credential and exact request.
//! Local fixtures exercise the same bounded HTTP/1 dispatch and ledger; they
//! do not prove live TLS, billing identity, actual prices, or model results.
//! Full project swarm launch remains independently gated.

#![cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "transport enrollment is intentionally unavailable"
    )
)]

use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{http, message::Message};
use crate::swarm::{
    orchestrator::{CountedNativePermit, NativeRoleDispatch},
    SwarmRole,
};

pub mod anthropic_haiku;
pub mod bedrock_london;
#[cfg(test)]
mod loopback;
mod response;
mod wire;

pub const AUTHORITY: &str = "https://api.openai.com/v1";
pub const MODEL: &str = "gpt-6.2-sol";
pub const MINI_MODEL: &str = "gpt-6.1-terra";

/// Opt-in published model IDs, not immutable snapshots or a billing entitlement.
/// The approved ID must match both request frames and the response. No aliases
/// are expanded and retired selections never migrate implicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountedOpenAiModel {
    Gpt62Sol,
    Gpt61Terra,
}

impl CountedOpenAiModel {
    /// This explicit denial precedes credentials or network access. Keep these
    /// IDs out of normal enrollment: OpenAI shut them down on 2026-12-11.
    pub(crate) fn retired(slug: &str) -> bool {
        matches!(
            slug,
            "gpt-5" | "gpt-5-mini" | "gpt-5-2025-08-07" | "gpt-5-mini-2025-08-07"
        )
    }

    pub(crate) const RETIRED_MESSAGE: &'static str = "retired OpenAI model: explicitly select openai/gpt-6.2-sol or openai/gpt-6.1-terra; no fallback or model request";

    pub(crate) fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            MODEL => Some(Self::Gpt62Sol),
            MINI_MODEL => Some(Self::Gpt61Terra),
            _ => None,
        }
    }
    pub(crate) const fn slug(self) -> &'static str {
        match self {
            Self::Gpt62Sol => MODEL,
            Self::Gpt61Terra => MINI_MODEL,
        }
    }
}

/// Public OpenAI Standard text reference rates in USD per million tokens (2026-12-26).
/// Only for the short-context, no-cache-breakpoint contract; not an account tariff,
/// invoice or hard spending ceiling. This does not enroll a model or discover a price.
#[must_use]
pub fn published_openai_standard_rates(model_slug: &str) -> Option<crate::swarm::ModelPricing> {
    let (input, output, cached) = match CountedOpenAiModel::from_slug(model_slug)? {
        CountedOpenAiModel::Gpt62Sol => (2.0, 10.0, 0.10),
        CountedOpenAiModel::Gpt61Terra => (1.0, 5.0, 0.05),
    };
    Some(crate::swarm::ModelPricing {
        input_usd_per_million: input,
        output_usd_per_million: output,
        cached_input_usd_per_million: Some(cached),
    })
}

/// A closed set of provider/model recipients, not an account, credential or
/// permission to send. A project's foreign Worker cannot change the primary
/// session's OpenAI-only enrollment or substitute another model or region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountedRoleModel {
    OpenAi(CountedOpenAiModel),
    BedrockLondonSonnet46,
    AnthropicHaiku45,
}

impl From<CountedOpenAiModel> for CountedRoleModel {
    fn from(value: CountedOpenAiModel) -> Self {
        Self::OpenAi(value)
    }
}

impl CountedRoleModel {
    pub(crate) fn from_assignment(provider_id: &str, slug: &str) -> Option<Self> {
        match (provider_id, slug) {
            ("openai", slug) => CountedOpenAiModel::from_slug(slug).map(Self::OpenAi),
            ("bedrock-eu-west-2", bedrock_london::MODEL_ID) => Some(Self::BedrockLondonSonnet46),
            ("anthropic", anthropic_haiku::MODEL_ID) => Some(Self::AnthropicHaiku45),
            _ => None,
        }
    }

    pub(crate) const fn slug(self) -> &'static str {
        match self {
            Self::OpenAi(model) => model.slug(),
            Self::BedrockLondonSonnet46 => bedrock_london::MODEL_ID,
            Self::AnthropicHaiku45 => anthropic_haiku::MODEL_ID,
        }
    }

    pub(crate) const fn provider_id(self) -> &'static str {
        match self {
            Self::OpenAi(_) => "openai",
            Self::BedrockLondonSonnet46 => "bedrock-eu-west-2",
            Self::AnthropicHaiku45 => "anthropic",
        }
    }

    pub(crate) const fn authority(self) -> &'static str {
        match self {
            Self::OpenAi(_) => AUTHORITY,
            Self::BedrockLondonSonnet46 => "https://bedrock-runtime.eu-west-2.amazonaws.com",
            Self::AnthropicHaiku45 => anthropic_haiku::AUTHORITY,
        }
    }

    fn accepts_role(self, role: SwarmRole) -> bool {
        match self {
            Self::OpenAi(_) => role != SwarmRole::Verifier,
            Self::BedrockLondonSonnet46 | Self::AnthropicHaiku45 => role == SwarmRole::Worker,
        }
    }

    fn london_route(self, lane: Lane) -> Option<bedrock_london::Route> {
        match self {
            Self::OpenAi(_) | Self::AnthropicHaiku45 => None,
            Self::BedrockLondonSonnet46 => Some(match lane {
                Lane::Count => bedrock_london::Route::CountTokens,
                Lane::Generation => bedrock_london::Route::InvokeModel,
            }),
        }
    }

    fn url(self, lane: Lane) -> String {
        if self == Self::AnthropicHaiku45 {
            return anthropic_haiku::MESSAGE_URL.to_owned();
        }
        self.london_route(lane).map_or_else(
            || format!("{AUTHORITY}/{}", lane.path()),
            |route| format!("https://{}{}", route.host(), route.path()),
        )
    }
}

const PROVIDER_ID: &str = "builtin/openai";
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const REVISION: u16 = 1;
static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

/// Local binding to an already-selected official provider credential.
/// Neither a credential nor a remotely verified billing identity. Do not
/// serialize, log, accept from a worker, or treat it as disclosure approval.
#[derive(PartialEq, Eq)]
pub struct SelectedOpenAiSession {
    local_binding: String,
    current_model: String,
}

impl SelectedOpenAiSession {
    pub(super) fn new(local_binding: String, current_model: String) -> Self {
        Self {
            local_binding,
            current_model,
        }
    }

    pub(crate) fn current_model(&self) -> &str {
        &self.current_model
    }
}

/// Credential from the very same selected immutable client. Its header
/// stays inside the wire adapter, marked sensitive, and is never displayed.
pub struct SelectedApiCredential {
    bearer: reqwest::header::HeaderValue,
    local_binding: String,
    current_model: String,
}

impl SelectedApiCredential {
    pub(super) fn new(
        bearer: reqwest::header::HeaderValue,
        account: &SelectedOpenAiSession,
    ) -> Self {
        Self {
            bearer,
            local_binding: account.local_binding.clone(),
            current_model: account.current_model.clone(),
        }
    }

    fn matches(&self, account: &SelectedOpenAiSession) -> bool {
        self.local_binding == account.local_binding
            && self.current_model == account.current_model
            && self.bearer.is_sensitive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRunLimits {
    pub tokens: u64,
    pub count_requests: u32,
    pub generation_requests: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRunBalance {
    pub remaining_tokens: u64,
    pub remaining_counts: u32,
    pub remaining_generations: u32,
    pub frozen: bool,
}

impl ProviderRunLimits {
    pub(crate) fn beginning(self) -> ProviderRunBalance {
        ProviderRunBalance {
            remaining_tokens: self.tokens,
            remaining_counts: self.count_requests,
            remaining_generations: self.generation_requests,
            frozen: false,
        }
    }
}

/// One host-owned ledger per private project run. New role consents can
/// borrow the existing balance but cannot recreate its initial allowance.
pub struct NativeProjectBudget {
    run: u64,
    limits: ProviderRunLimits,
    account: Option<SelectedOpenAiSession>,
    state: Arc<Mutex<State>>,
}

impl NativeProjectBudget {
    pub(crate) fn new(
        limits: ProviderRunLimits,
        account: Option<&SelectedOpenAiSession>,
    ) -> Result<Self, &'static str> {
        let mut observed = NEXT_RUN.load(Ordering::Relaxed);
        let run = loop {
            let next = observed
                .checked_add(1)
                .ok_or("provider run IDs exhausted")?;
            match NEXT_RUN.compare_exchange_weak(
                observed,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(prior) => break prior,
                Err(current) => observed = current,
            }
        };
        Ok(Self {
            run,
            limits,
            account: account.map(|account| {
                SelectedOpenAiSession::new(
                    account.local_binding.clone(),
                    account.current_model.clone(),
                )
            }),
            state: Arc::new(Mutex::new(State {
                remaining: limits.tokens,
                count_left: limits.count_requests,
                send_left: limits.generation_requests,
                next: 1,
                first_freeze: None,
                retired: false,
                roles: BTreeMap::new(),
            })),
        })
    }

    pub(crate) fn limits(&self) -> ProviderRunLimits {
        self.limits
    }

    pub(crate) fn matches_account(&self, account: &SelectedOpenAiSession) -> bool {
        self.account.as_ref() == Some(account)
    }

    pub(crate) fn retire(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.retired = true;
        }
    }

    /// Final native publication uses the same mutex as receipt settlement
    /// and freeze. Hold only across a bounded in-memory acceptance, inside
    /// the owner/session gates; do not stage, dispose of disk trees or await.
    pub(crate) fn publication_gate(&self) -> Result<impl Drop + '_, &'static str> {
        let state = self
            .state
            .lock()
            .map_err(|_| "provider run ledger unavailable")?;
        if state.retired || state.first_freeze.is_some() {
            return Err("provider run budget closed before publication");
        }
        Ok(state)
    }

    /// The immutable first closure of the shared ledger, not whichever
    /// failed attempt the scheduler happens to join first.
    pub(crate) fn first_freeze(&self) -> Option<ProviderFreeze> {
        self.state.lock().ok()?.first_freeze
    }

    pub(crate) fn balance(&self) -> Result<ProviderRunBalance, &'static str> {
        let state = self
            .state
            .lock()
            .map_err(|_| "provider run ledger unavailable")?;
        let balance = ProviderRunBalance {
            remaining_tokens: state.remaining,
            remaining_counts: state.count_left,
            remaining_generations: state.send_left,
            frozen: state.first_freeze.is_some() || state.retired,
        };
        drop(state);
        Ok(balance)
    }
}

/// Token usage from the exact settled terminal receipt for this attempt.
///
/// Input is the total authenticated input after the selected provider's own
/// accounting rule: OpenAI reports subsets; London reports additive buckets.
/// Cached reads in *this normalized row* are a subset, not more tokens to add.
/// Missing or unsupported tariff evidence never invents a cost estimate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProviderAttemptUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_pricing_incomplete: bool,
}

/// An individual generation whose conservative token debit remains held.
/// This is not a confirmed bill or actual token usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProviderUnconfirmedUsage {
    pub reserved_tokens: u64,
    /// True when the synchronous generation enqueue was attempted under
    /// the actual native and budget handoff gates, not a preflight.
    pub generation_submitted: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NativeAttemptAccounting {
    pub reserved_generation: Option<u64>,
    pub generation_submitted: bool,
    pub confirmed: Option<ProviderAttemptUsage>,
}

impl NativeAttemptAccounting {
    pub fn unconfirmed(self) -> Option<ProviderUnconfirmedUsage> {
        if self.confirmed.is_some() {
            return None;
        }
        self.reserved_generation
            .map(|reserved_tokens| ProviderUnconfirmedUsage {
                reserved_tokens,
                generation_submitted: self.generation_submitted,
            })
    }
}

/// Inert output of one separately approved provider role.
///
/// A non-completed attempt returns an explicit reason and conservative held budget, never
/// fabricated usage, pricing, or an automatically applied edit.
pub struct ProviderRoleResult {
    pub(crate) pause_reason: Option<crate::swarm::PauseReason>,
    // Own wire/receipt evidence, never a sibling's freeze or cancellation.
    pub(crate) observed_failure: bool,
    pub text: Option<String>,
    pub blocked_reason: Option<String>,
    /// This invocation's settled receipt, never a delta guessed from the
    /// cumulative role totals. A rejected late result can still carry
    /// token usage that was actually settled before the final gate.
    pub confirmed_attempt_usage: Option<ProviderAttemptUsage>,
    /// This invocation only; never add this cap to confirmed usage.
    pub unconfirmed_attempt: Option<ProviderUnconfirmedUsage>,
    /// Cumulative totals for the selected role in this private run, not
    /// newly billed usage or a fresh budget for this consent.
    pub reserved_counts: u32,
    pub committed_generations: u32,
    pub confirmed_generations: u32,
    pub tokens_held_or_spent: u64,
    pub confirmed_input_tokens: Option<u64>,
    pub confirmed_output_tokens: Option<u64>,
    pub run_balance: ProviderRunBalance,
}

pub async fn execute_native_role(
    permit: CountedNativePermit<'_>,
    lease: &NativeRoleDispatch<'_>,
    credential: SelectedApiCredential,
    cancel: &CancellationToken,
) -> Result<ProviderRoleResult, &'static str> {
    if !credential.matches(lease.account()) {
        return Err("approved provider credential changed");
    }
    run_enrolled_role(permit, lease, Carrier::Official(credential), cancel).await
}

/// Only the host-owned foreign Worker grant may supply this credential.
/// The native lease binds it again before any reservation or HTTP exchange.
pub async fn execute_native_anthropic_role(
    permit: CountedNativePermit<'_>,
    lease: &NativeRoleDispatch<'_>,
    credential: String,
    cancel: &CancellationToken,
) -> Result<ProviderRoleResult, &'static str> {
    if !lease.anthropic_credential_matches(&credential) {
        return Err("approved Anthropic credential changed");
    }
    let key = anthropic_haiku::header(&credential).map_err(|_| "invalid Anthropic credential")?;
    run_enrolled_role(permit, lease, Carrier::Anthropic(key), cancel).await
}

/// Metadata is independently authorized by the native account grant, not a
/// role or generation permit. It discloses only the selected key to the fixed
/// official model resource; no project, prompt, or tool data is accepted here.
#[cfg(target_os = "linux")]
pub async fn verify_anthropic_model_metadata<F>(
    credential: &str,
    cancel: &CancellationToken,
    handoff: F,
) -> Result<(), &'static str>
where
    F: FnOnce(&mut dyn FnMut()) -> Result<(), &'static str> + Send,
{
    let key = anthropic_haiku::header(credential).map_err(|_| "invalid Anthropic credential")?;
    wire::anthropic_metadata(key, cancel, handoff)
        .await
        .map_err(|_| "Anthropic pinned model metadata unavailable or invalid")
}

#[cfg(all(test, target_os = "linux"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum FixturePausePoint {
    BeforeEnqueue(Lane),
    BeforeAcceptance,
}

/// Test-only barrier at a deterministic dispatch/receipt boundary. It
/// never substitutes a target, enables a carrier, or exposes a credential.
#[cfg(all(test, target_os = "linux"))]
pub struct FixtureDispatchPause {
    point: FixturePausePoint,
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    panic_after_resume: std::sync::atomic::AtomicBool,
}

#[cfg(all(test, target_os = "linux"))]
impl FixtureDispatchPause {
    async fn at(&self, point: FixturePausePoint) {
        if self.point == point {
            self.entered.notify_one();
            self.resume.notified().await;
            assert!(
                !self
                    .panic_after_resume
                    .load(std::sync::atomic::Ordering::Acquire),
                "synthetic native task panic after actual receipt"
            );
        }
    }

    pub(crate) async fn entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.resume.notify_one();
    }

    pub(crate) fn panic_on_release(&self) {
        self.panic_after_resume
            .store(true, std::sync::atomic::Ordering::Release);
        self.release();
    }
}

/// Test-only sealed fixture: the server binds a fresh 127.0.0.1 listener.
/// No test can supply a URL or external socket to the production connector.
#[cfg(test)]
#[derive(Clone)]
pub struct NativeRoleFixture {
    peer: loopback::Peer,
}

#[cfg(test)]
impl NativeRoleFixture {
    pub(crate) async fn start() -> Self {
        Self {
            peer: loopback::Peer::start(loopback::Recipient::OpenAi).await,
        }
    }

    pub(crate) async fn start_london() -> Self {
        Self {
            peer: loopback::Peer::start(loopback::Recipient::London).await,
        }
    }

    pub(crate) async fn start_anthropic() -> Self {
        Self {
            peer: loopback::Peer::start(loopback::Recipient::Anthropic).await,
        }
    }

    pub(crate) async fn verify_anthropic_model_metadata_fixture(
        &self,
        credential: &str,
        cancel: &CancellationToken,
        handoff: impl FnOnce(&mut dyn FnMut()) -> Result<(), &'static str> + Send,
    ) -> Result<(), &'static str> {
        let key = anthropic_haiku::fixture_header(credential)
            .map_err(|_| "fixture requires a strictly synthetic Anthropic key")?;
        wire::anthropic_metadata_fixture(key, &self.peer, cancel, handoff)
            .await
            .map_err(|_| "Anthropic pinned model metadata unavailable or invalid")
    }

    pub(crate) fn server(&self) -> Arc<wiremock::MockServer> {
        Arc::clone(&self.peer.server)
    }
}

#[cfg(all(test, target_os = "linux"))]
impl NativeRoleFixture {
    pub(crate) async fn execute_anthropic(
        self,
        permit: CountedNativePermit<'_>,
        lease: &NativeRoleDispatch<'_>,
        credential: String,
        cancel: &CancellationToken,
    ) -> Result<ProviderRoleResult, &'static str> {
        if !lease.anthropic_credential_matches(&credential) {
            return Err("approved Anthropic credential changed");
        }
        let key = anthropic_haiku::fixture_header(&credential)
            .map_err(|_| "fixture requires a strictly synthetic Anthropic key")?;
        run_enrolled_role(
            permit,
            lease,
            Carrier::AnthropicFixture(self.peer, key),
            cancel,
        )
        .await
    }

    fn pause_at(&mut self, point: FixturePausePoint) -> Arc<FixtureDispatchPause> {
        let pause = Arc::new(FixtureDispatchPause {
            point,
            entered: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
            panic_after_resume: std::sync::atomic::AtomicBool::new(false),
        });
        self.peer.pause = Some(Arc::clone(&pause));
        pause
    }

    pub(crate) fn pause_before_count_enqueue(&mut self) -> Arc<FixtureDispatchPause> {
        self.pause_at(FixturePausePoint::BeforeEnqueue(Lane::Count))
    }

    pub(crate) fn pause_before_generation_enqueue(&mut self) -> Arc<FixtureDispatchPause> {
        self.pause_at(FixturePausePoint::BeforeEnqueue(Lane::Generation))
    }

    pub(crate) fn pause_before_result_acceptance(&mut self) -> Arc<FixtureDispatchPause> {
        self.pause_at(FixturePausePoint::BeforeAcceptance)
    }

    pub(crate) async fn execute(
        self,
        permit: CountedNativePermit<'_>,
        lease: &NativeRoleDispatch<'_>,
        credential: SelectedApiCredential,
        cancel: &CancellationToken,
    ) -> Result<ProviderRoleResult, &'static str> {
        run_enrolled_role(
            permit,
            lease,
            Carrier::NativeFixture(self.peer, credential),
            cancel,
        )
        .await
    }

    /// The only London inference carrier. Neither its constructor nor its
    /// credential type exists in a release binary. The socket is owned by
    /// this test's distinct London listener, never supplied by the caller.
    pub(crate) async fn execute_london(
        self,
        permit: CountedNativePermit<'_>,
        lease: &NativeRoleDispatch<'_>,
        credential: &str,
        cancel: &CancellationToken,
    ) -> Result<ProviderRoleResult, &'static str> {
        let credential = LondonFixtureCredential::new(credential)
            .ok_or("London carrier requires a separately bound synthetic credential")?;
        run_enrolled_role(
            permit,
            lease,
            Carrier::LondonFixture(self.peer, credential),
            cancel,
        )
        .await
    }
}

async fn run_enrolled_role(
    permit: CountedNativePermit<'_>,
    lease: &NativeRoleDispatch<'_>,
    carrier: Carrier,
    cancel: &CancellationToken,
) -> Result<ProviderRoleResult, &'static str> {
    let (native_run, role, call, budget, expires, local_account) = permit.into_parts();
    if !lease.matches_run(&native_run, role, &budget)
        || local_account != lease.account()
        || !budget.matches_account(local_account)
        || !call.model.accepts_role(role)
        || cancel.is_cancelled()
    {
        return Err("native role account changed or cancelled");
    }
    lease.handoff(|| ())?;
    let cap = call.approval.cap;
    let count = call.approval.count.clone();
    let generation = call.approval.generation.clone();
    let consent = RoutingConsent {
        enrollment: Enrollment {
            authority: call.model.authority(),
            model: call.model,
            revision: REVISION,
        },
        scope: InvocationScope::Exact {
            expires: Instant::from_std(expires),
            roles: BTreeMap::from([(role, call.approval)]),
        },
    };
    let host = CountedHost::from_run(Some(consent), &budget, carrier)
        .map_err(|_| "counted provider scope unavailable")?;
    let result = host
        .attempt_bodies(role, cap, count, generation, Some(lease), cancel)
        .await;
    let (confirmed_attempt_usage, unconfirmed_attempt) =
        summarize_attempt_accounting(lease.attempt_accounting(), &result);
    #[cfg(all(test, target_os = "linux"))]
    if let Carrier::NativeFixture(peer, _)
    | Carrier::LondonFixture(peer, _)
    | Carrier::AnthropicFixture(peer, _) = &host.wire.carrier
    {
        if let Some(pause) = &peer.pause {
            pause.at(FixturePausePoint::BeforeAcceptance).await;
        }
    }
    // First release of inert text to the caller also orders with the shared
    // budget freeze. Accounting above remains independent of publication.
    let accepted = match result {
        Ok(output) if output.usage == UsageStatus::Unconfirmed => Err(Error::UnverifiedUsage),
        Ok(output) => lease
            .handoff(|| {
                let _ledger = budget.publication_gate().map_err(Error::NativeGate)?;
                cancellation(cancel)?;
                host.scope.check_time()?;
                Ok(output)
            })
            .map_err(Error::NativeGate)
            .and_then(std::convert::identity),
        Err(error) => Err(error),
    };
    let meter = host
        .state
        .lock()
        .map_err(|_| "counted provider ledger unavailable")?
        .roles
        .get(&role)
        .copied()
        .unwrap_or_default();
    let pause_reason = accepted
        .as_ref()
        .err()
        .and_then(|error| ProviderRefusal::observed(role, host.model, error))
        .map(ProviderRefusal::pause_reason);
    let observed_failure = accepted
        .as_ref()
        .map_or_else(Error::observed_failure, |output| {
            output.nonproposal_reason.is_some()
        });
    let (text, blocked_reason) = match accepted {
        Ok(output) => (output.text, output.nonproposal_reason.map(str::to_owned)),
        Err(error) => (
            None,
            Some(format!(
                "counted role blocked: {} ({}/{})",
                error.report_reason(),
                host.model.provider_id(),
                host.model.slug()
            )),
        ),
    };
    Ok(ProviderRoleResult {
        pause_reason,
        observed_failure,
        text,
        blocked_reason,
        confirmed_attempt_usage,
        unconfirmed_attempt,
        reserved_counts: meter.count_slots,
        committed_generations: meter.committed_sends,
        confirmed_generations: meter.confirmed_sends,
        tokens_held_or_spent: meter.held_or_spent_tokens,
        confirmed_input_tokens: (meter.confirmed_sends > 0).then_some(meter.confirmed_input),
        confirmed_output_tokens: (meter.confirmed_sends > 0).then_some(meter.confirmed_output),
        run_balance: budget.balance()?,
    })
}

// Preserve the independently settled receipt even when the final native
// acceptance rejects the text. An uncertain reservation is never also
// reported as confirmed usage.
fn summarize_attempt_accounting(
    accounting: NativeAttemptAccounting,
    result: &Result<Outcome, Error>,
) -> (
    Option<ProviderAttemptUsage>,
    Option<ProviderUnconfirmedUsage>,
) {
    let confirmed = accounting.confirmed.or_else(|| {
        result
            .as_ref()
            .ok()
            .and_then(|output| output.confirmed_attempt_usage)
    });
    let unconfirmed = confirmed
        .is_none()
        .then(|| accounting.unconfirmed())
        .flatten();
    (confirmed, unconfirmed)
}

/// Exact immutable serialized request pair owned by the native confirmation.
/// The caller can display these bytes, but cannot replace either lane on
/// consumption. They contain no bearer or account fingerprint.
pub struct PreparedRoleCall {
    pub(crate) model: CountedRoleModel,
    approval: ApprovedInvocation,
}

impl PreparedRoleCall {
    pub(crate) fn prepare<M: Into<CountedRoleModel>>(
        model: M,
        instructions: &str,
        text: &str,
        cap: u64,
    ) -> Result<Self, &'static str> {
        let model = model.into();
        let (count, generation) = CountedHost::prepare_model_bodies(model, instructions, text, cap)
            .map_err(|_| "unsupported or oversized counted provider request")?;
        Ok(Self {
            model,
            approval: ApprovedInvocation {
                cap,
                count,
                generation,
            },
        })
    }

    pub(crate) fn count_json(&self) -> &str {
        std::str::from_utf8(&self.approval.count).expect("serde JSON is UTF-8")
    }

    pub(crate) fn generation_json(&self) -> &str {
        std::str::from_utf8(&self.approval.generation).expect("serde JSON is UTF-8")
    }
}

/// Separate final carrier boundary. The real issuer can supply exactly one
/// approved role and budget, but release has no independently enrolled wire
/// carrier. Do not fall back to the ordinary selected client's request path.
pub fn consume_native_role_consent(
    permit: crate::swarm::orchestrator::CountedNativePermit<'_>,
) -> Result<(), &'static str> {
    let (_native_run, role, call, budget, expires, _local_account) = permit.into_parts();
    let consent = RoutingConsent {
        enrollment: Enrollment {
            authority: call.model.authority(),
            model: call.model,
            revision: REVISION,
        },
        scope: InvocationScope::Exact {
            expires: Instant::from_std(expires),
            roles: BTreeMap::from([(role, call.approval)]),
        },
    };
    match CountedHost::from_run(Some(consent), &budget, Carrier::Unavailable) {
        Err(Error::TransportUnavailable) => {
            Err("counted provider carrier not enrolled; no model request sent")
        }
        Err(_) => Err("counted role scope refused; no model request sent"),
        Ok(_) => Err("counted provider carrier not enrolled; no model request sent"),
    }
}

/// A general swarm model name is not a native role permit. The separate
/// full-run registration path must not infer authorization from a slug.
fn swarm_transport_ready(provider_id: &str, model: &str) -> Result<(), &'static str> {
    if provider_id == PROVIDER_ID && CountedOpenAiModel::from_slug(model).is_some() {
        Err("counted Responses transport has no verified host enrollment")
    } else {
        Err("no approved counted transport profile for the selected model")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Error {
    NoConsent,
    NativeGate(&'static str),
    UnsupportedScope,
    InvalidRequest,
    UnexpectedHttpStatus(u16),
    UnexpectedMediaType,
    ResponseTooLarge,
    InvalidResponse,
    TransportUnavailable,
    OversizedOutput,
    InsufficientBudget,
    CountLimit,
    SendLimit,
    Cancelled,
    Frozen,
    UnverifiedCount,
    UnverifiedUsage,
    ServiceTierMismatch,
    // Native-only: a complete bound response omitted its usage receipt.
    UnverifiedUsageMissing,
}

impl From<bedrock_london::WireError> for Error {
    fn from(error: bedrock_london::WireError) -> Self {
        use bedrock_london::WireError as London;
        match error {
            London::InvalidRequest => Self::InvalidRequest,
            London::HttpStatus(status) => Self::UnexpectedHttpStatus(status),
            London::MediaType => Self::UnexpectedMediaType,
            London::BodyTooLarge => Self::ResponseTooLarge,
            London::InvalidControl | London::InvalidCompletion => Self::InvalidResponse,
            London::InvalidCount => Self::UnverifiedCount,
            London::OversizedText => Self::OversizedOutput,
            London::UsageMissing => Self::UnverifiedUsageMissing,
            London::InvalidUsage => Self::UnverifiedUsage,
        }
    }
}

impl Error {
    fn report_reason(&self) -> String {
        if *self == Self::UnverifiedUsageMissing {
            "UnverifiedUsage: response did not include a usage receipt".into()
        } else if *self == Self::ServiceTierMismatch {
            "service tier mismatch: provider reported a tier outside the approved standard service; confirmed tokens retained, cost unknown, output withheld, no retry".into()
        } else if *self == Self::UnverifiedUsage {
            "UnverifiedUsage: returned usage or receipt binding could not be verified".into()
        } else {
            format!("{self:?}")
        }
    }

    fn observed_failure(&self) -> bool {
        matches!(
            self,
            Self::UnexpectedHttpStatus(_)
                | Self::UnexpectedMediaType
                | Self::ResponseTooLarge
                | Self::InvalidResponse
                | Self::TransportUnavailable
                | Self::OversizedOutput
                | Self::UnverifiedCount
                | Self::UnverifiedUsage
                | Self::UnverifiedUsageMissing
                | Self::ServiceTierMismatch
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
enum UsageStatus {
    Confirmed,
    Unconfirmed,
}

// Inert output is never interpreted as a command, tool invocation or edit.
// Generation and trusted usage can settle independently.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    nonproposal_reason: Option<&'static str>,
    response_id: response::ProviderId,
    text: Option<String>,
    usage: UsageStatus,
    confirmed_attempt_usage: Option<ProviderAttemptUsage>,
}

// Until we ship a reviewed enrollment issuer, release code cannot construct a
// scope. No caller-supplied model name, raw key, or inferred approval is one.
struct Enrollment {
    authority: &'static str,
    model: CountedRoleModel,
    revision: u16,
}
struct RoutingConsent {
    enrollment: Enrollment,
    scope: InvocationScope,
}

// Scope must be issued by the trusted host, never deserialized from worker
// text, CLI flags, or a provider response. No release issuer exists yet.
enum InvocationScope {
    Exact {
        expires: Instant,
        roles: BTreeMap<SwarmRole, ApprovedInvocation>,
    },
    #[cfg(test)]
    MemoryOnly,
}

struct ApprovedInvocation {
    cap: u64,
    count: Vec<u8>,
    generation: Vec<u8>,
}

impl InvocationScope {
    fn check_time(&self) -> Result<(), Error> {
        match self {
            Self::Exact { expires, .. } if Instant::now() >= *expires => Err(Error::NoConsent),
            Self::Exact { .. } => Ok(()),
            #[cfg(test)]
            Self::MemoryOnly => Ok(()),
        }
    }

    fn check(&self, role: SwarmRole, cap: u64, lane: Lane, bytes: &[u8]) -> Result<(), Error> {
        self.check_time()?;
        if role == SwarmRole::Verifier {
            return Err(Error::UnsupportedScope);
        }
        match self {
            Self::Exact { roles, .. } => {
                let approval = roles.get(&role).ok_or(Error::NoConsent)?;
                let exact = match lane {
                    Lane::Count => &approval.count,
                    Lane::Generation => &approval.generation,
                };
                if cap == approval.cap && bytes == exact.as_slice() {
                    Ok(())
                } else {
                    Err(Error::NoConsent)
                }
            }
            #[cfg(test)]
            Self::MemoryOnly => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Attempt {
    run: u64,
    model: CountedRoleModel,
    sequence: u64,
    revision: u16,
    // The count body omits this generation limit. Carry it through both
    // lanes, so exact count bytes cannot authorize a different reservation.
    output_cap: u64,
    role: SwarmRole,
}

// Non-cloneable local ledger handoff, not a grant for external egress.
// A retry must reserve fresh count and generation slots on the host.
struct ReservedLane {
    attempt: Attempt,
    lane: Lane,
    // Exact provider count, or the pinned Anthropic full-window bound.
    counted_input: Option<u64>,
}

struct ExchangeKey {
    lane: Lane,
    body: Arc<[u8]>,
    attempt: Attempt,
    counted_input: Option<u64>,
}

// A single owned exchange. Only the fixed official native carrier (and
// test-only listener) may consume this exact checked request on a socket.
struct BoundRequest {
    request: reqwest::Request,
    key: Arc<ExchangeKey>,
}

#[cfg(test)]
struct FixtureObservation {
    key: Arc<ExchangeKey>,
    chunks: Vec<Vec<u8>>,
}

struct BoundCount {
    origin: Arc<ExchangeKey>,
    input: u64,
}

struct BoundUsage {
    // Only meaningful after checking the provider identity, authenticated
    // response and token bounds. A contradictory tier can't authorize
    // output, but it doesn't invalidate independently verified token totals.
    service_tier_mismatch: bool,
    attempt: Attempt,
    input: u64,
    output: u64,
    cached_input: u64,
    cache_pricing_incomplete: bool,
}

struct Delivery {
    nonproposal_reason: Option<&'static str>,
    response_id: response::ProviderId,
    text: Option<String>,
    usage: Option<BoundUsage>,
}

struct ObservedDispatch {
    origin: Arc<ExchangeKey>,
    delivery: Delivery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Count,
    Generation,
}

impl Lane {
    fn path(self) -> &'static str {
        match self {
            Self::Count => "responses/input_tokens",
            Self::Generation => "responses",
        }
    }
}

// No arbitrary driver, request executor, Client, or caller-supplied socket
// can enter this boundary. Only a native role permit and selected credential
// can create the official fixed-target carrier.
enum Carrier {
    Unavailable,
    Official(SelectedApiCredential),
    Anthropic(reqwest::header::HeaderValue),
    #[cfg(test)]
    AnthropicFixture(loopback::Peer, reqwest::header::HeaderValue),
    #[cfg(test)]
    NativeFixture(loopback::Peer, SelectedApiCredential),
    #[cfg(test)]
    LondonFixture(loopback::Peer, LondonFixtureCredential),
    #[cfg(test)]
    Hermetic(fixture::Memory),
    #[cfg(test)]
    Loopback(Box<loopback::Peer>),
}

#[cfg(test)]
struct LondonFixtureCredential(reqwest::header::HeaderValue);

#[cfg(test)]
impl LondonFixtureCredential {
    fn new(raw: &str) -> Option<Self> {
        let suffix = raw.strip_prefix("oms199-fixture-london-")?;
        if suffix.is_empty()
            || suffix.len() > 96
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        let mut header = reqwest::header::HeaderValue::from_str(&format!("Bearer {raw}")).ok()?;
        header.set_sensitive(true);
        Some(Self(header))
    }
}

impl Carrier {
    /// No production path admits London. Check the enrollment *before*
    /// constructing the request client or reserving even a count slot.
    fn accepts(&self, model: CountedRoleModel) -> bool {
        match self {
            Self::Unavailable => false,
            Self::Official(_) => matches!(model, CountedRoleModel::OpenAi(_)),
            Self::Anthropic(_) => model == CountedRoleModel::AnthropicHaiku45,
            #[cfg(test)]
            Self::AnthropicFixture(peer, _) => {
                peer.recipient == loopback::Recipient::Anthropic
                    && model == CountedRoleModel::AnthropicHaiku45
            }
            #[cfg(test)]
            Self::NativeFixture(peer, _) => {
                peer.recipient == loopback::Recipient::OpenAi
                    && matches!(model, CountedRoleModel::OpenAi(_))
            }
            #[cfg(test)]
            Self::LondonFixture(peer, _) => {
                peer.recipient == loopback::Recipient::London
                    && model == CountedRoleModel::BedrockLondonSonnet46
            }
            #[cfg(test)]
            Self::Loopback(peer) => {
                peer.recipient == loopback::Recipient::OpenAi
                    && matches!(model, CountedRoleModel::OpenAi(_))
            }
            #[cfg(test)]
            Self::Hermetic(_) => matches!(model, CountedRoleModel::OpenAi(_)),
        }
    }
}

struct WireAuthority {
    http: reqwest::Client,
    carrier: Carrier,
}

impl WireAuthority {
    fn new(model: CountedRoleModel, carrier: Carrier) -> Result<Self, Error> {
        if !carrier.accepts(model) {
            return Err(Error::TransportUnavailable);
        }
        let http = reqwest::Client::builder()
            .https_only(true)
            .http1_only()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| Error::InvalidRequest)?;
        Ok(Self { http, carrier })
    }

    fn build(&self, slot: ReservedLane, exact: Vec<u8>) -> Result<BoundRequest, Error> {
        let ReservedLane {
            attempt,
            lane,
            counted_input,
        } = slot;
        if !self.carrier.accepts(attempt.model)
            || (attempt.model == CountedRoleModel::AnthropicHaiku45 && lane != Lane::Generation)
            || counted_input.is_some() != (lane == Lane::Generation)
        {
            return Err(Error::UnsupportedScope);
        }
        let body: Arc<[u8]> = exact.clone().into();
        let builder = self
            .http
            .post(attempt.model.url(lane))
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        let builder = if attempt.model.london_route(lane).is_some() {
            builder.header(reqwest::header::ACCEPT, "application/json")
        } else {
            builder
        };
        let request = builder
            .body(exact)
            .build()
            .map_err(|_| Error::InvalidRequest)?;
        let built = BoundRequest {
            request,
            key: Arc::new(ExchangeKey {
                lane,
                body,
                attempt,
                counted_input,
            }),
        };
        built.check(lane)?;
        Ok(built)
    }

    async fn exchange(
        &self,
        host: &CountedHost,
        request: BoundRequest,
        lane: Lane,
        native: Option<&NativeRoleDispatch<'_>>,
        cancel: &CancellationToken,
    ) -> Result<(Arc<ExchangeKey>, response::Body), Error> {
        cancellation(cancel)?;
        if !std::ptr::eq(self, &host.wire) || !self.carrier.accepts(request.key.attempt.model) {
            return Err(Error::NoConsent);
        }
        request.check(lane)?;
        host.handoff(&request.key, cancel, || ())?;
        match &self.carrier {
            Carrier::Unavailable => Err(Error::TransportUnavailable),
            Carrier::Anthropic(key) => {
                let lease = native.ok_or(Error::NoConsent)?;
                wire::anthropic_exchange(host, request, lease, key, cancel).await
            }
            #[cfg(test)]
            Carrier::AnthropicFixture(peer, key) => {
                wire::fixture_exchange(
                    host,
                    request,
                    native,
                    peer,
                    wire::WireCredential::Anthropic(key),
                    cancel,
                )
                .await
            }
            Carrier::Official(credential) => {
                let lease = native.ok_or(Error::NoConsent)?;
                if !credential.matches(lease.account()) {
                    return Err(Error::NoConsent);
                }
                wire::official_exchange(host, request, lease, credential, cancel).await
            }
            #[cfg(test)]
            Carrier::NativeFixture(peer, credential) => {
                let lease = native.ok_or(Error::NoConsent)?;
                if !credential.matches(lease.account()) {
                    return Err(Error::NoConsent);
                }
                wire::fixture_exchange(
                    host,
                    request,
                    Some(lease),
                    peer,
                    wire::WireCredential::OpenAi(credential),
                    cancel,
                )
                .await
            }
            #[cfg(test)]
            Carrier::LondonFixture(peer, credential) => {
                let lease = native.ok_or(Error::NoConsent)?;
                wire::fixture_exchange(
                    host,
                    request,
                    Some(lease),
                    peer,
                    wire::WireCredential::London(credential),
                    cancel,
                )
                .await
            }
            #[cfg(test)]
            Carrier::Hermetic(memory) => {
                let observed = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(Error::Cancelled),
                    seen = memory.observe(Arc::clone(&request.key)) => seen,
                };
                request.decode(observed, cancel)
            }
            #[cfg(test)]
            Carrier::Loopback(peer) => {
                wire::fixture_exchange(
                    host,
                    request,
                    native,
                    peer,
                    wire::WireCredential::None,
                    cancel,
                )
                .await
            }
        }
    }

    async fn count(
        &self,
        host: &CountedHost,
        request: BoundRequest,
        native: Option<&NativeRoleDispatch<'_>>,
        cancel: &CancellationToken,
    ) -> Result<BoundCount, Error> {
        let (origin, body) = self
            .exchange(host, request, Lane::Count, native, cancel)
            .await?;
        let input = body.counted_for(cancel, origin.attempt.model)?;
        Ok(BoundCount { origin, input })
    }

    async fn send_once(
        &self,
        host: &CountedHost,
        request: BoundRequest,
        native: Option<&NativeRoleDispatch<'_>>,
        cancel: &CancellationToken,
    ) -> Result<ObservedDispatch, Error> {
        let exact = Arc::clone(&request.key);
        let (origin, body) = self
            .exchange(host, request, Lane::Generation, native, cancel)
            .await?;
        if !origin.matches(exact.attempt, &exact, Lane::Generation) {
            return Err(Error::UnverifiedUsage);
        }
        let input = origin.counted_input.ok_or(Error::UnverifiedCount)?;
        let delivery = body.completed_for(cancel, origin.attempt, input)?;
        Ok(ObservedDispatch { origin, delivery })
    }
}

// Conservative ledger, not a claim about provider bills. An uncertain
// generation retains its reserved amount but is never counted as confirmed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RoleLedger {
    count_slots: u32,
    committed_sends: u32,
    held_or_spent_tokens: u64,
    confirmed_input: u64,
    confirmed_output: u64,
    confirmed_sends: u32,
}

#[derive(Clone, Copy)]
struct ProviderRefusal {
    role: SwarmRole,
    model: CountedRoleModel,
    http_status: u16,
}

impl ProviderRefusal {
    fn observed(role: SwarmRole, model: CountedRoleModel, error: &Error) -> Option<Self> {
        let Error::UnexpectedHttpStatus(status @ (401 | 403 | 429)) = error else {
            return None;
        };
        Some(Self {
            role,
            model,
            http_status: *status,
        })
    }

    fn pause_reason(self) -> crate::swarm::PauseReason {
        crate::swarm::PauseReason::ProviderRefused {
            role: self.role,
            provider_id: self.model.provider_id().into(),
            http_status: self.http_status,
        }
    }
}

/// Only local trusted error classifications, never raw response bytes or
/// a role's generated text. A later independently sent request may fail
/// differently, but that does not change what first closed the ledger.
#[derive(Clone, Copy)]
pub struct ProviderFreeze {
    role: SwarmRole,
    model: CountedRoleModel,
    error: Error,
}

impl ProviderFreeze {
    /// Local, typed wire/receipt evidence, not cancellation, retirement or a
    /// stale admission that happened to leave a reservation behind.
    #[cfg(target_os = "linux")]
    pub(crate) fn observed_provider_failure(self) -> bool {
        self.error.observed_failure()
    }

    pub(crate) fn terminal_outcome(
        self,
        prior: crate::swarm::SwarmOutcome,
    ) -> crate::swarm::SwarmOutcome {
        use crate::swarm::SwarmOutcome;
        if !matches!(
            prior,
            SwarmOutcome::Blocked { .. }
                | SwarmOutcome::Paused {
                    reason: crate::swarm::PauseReason::ProviderRefused { .. }
                }
        ) {
            return prior;
        }
        if let Some(refusal) = ProviderRefusal::observed(self.role, self.model, &self.error) {
            return SwarmOutcome::Paused {
                reason: refusal.pause_reason(),
            };
        }
        // Cancellation or lost authorization after reservation may close
        // the ledger conservatively. Do not replace an independent blocked
        // scheduler failure with a shutdown caused by that same failure.
        if matches!(
            self.error,
            Error::Cancelled | Error::NoConsent | Error::NativeGate(_)
        ) && matches!(prior, SwarmOutcome::Blocked { .. })
        {
            return prior;
        }
        if self.error == Error::Cancelled {
            return SwarmOutcome::Cancelled;
        }
        SwarmOutcome::Blocked {
            reason: format!(
                "counted provider run first frozen by {}: {} ({}/{})",
                self.role,
                self.error.report_reason(),
                self.model.provider_id(),
                self.model.slug()
            ),
        }
    }
}

struct State {
    remaining: u64,
    count_left: u32,
    send_left: u32,
    next: u64,
    // None means the ledger has not frozen. Set once at the actual closure
    // point; there is no second flag that can lose the non-HTTP cause.
    first_freeze: Option<ProviderFreeze>,
    retired: bool,
    roles: BTreeMap<SwarmRole, RoleLedger>,
}

impl State {
    fn freeze(&mut self, role: SwarmRole, model: CountedRoleModel, error: Error) {
        if !self.retired {
            self.first_freeze
                .get_or_insert(ProviderFreeze { role, model, error });
        }
    }
}

struct CountedHost {
    model: CountedRoleModel,
    wire: WireAuthority,
    run: u64,
    scope: InvocationScope,
    revoked: CancellationToken,
    state: Arc<Mutex<State>>,
}

struct PreCount<'a> {
    state: &'a Mutex<State>,
    attempt: Attempt,
    cap: u64,
    converted: bool,
    count: Option<ReservedLane>,
}

fn cancellation(cancel: &CancellationToken) -> Result<(), Error> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

impl CountedHost {
    #[cfg(test)]
    fn new(
        consent: Option<RoutingConsent>,
        token_budget: u64,
        count_limit: u32,
        send_limit: u32,
        carrier: Carrier,
    ) -> Result<Self, Error> {
        if consent.is_none() {
            return Err(Error::NoConsent);
        }
        let ledger = NativeProjectBudget::new(
            ProviderRunLimits {
                tokens: token_budget,
                count_requests: count_limit,
                generation_requests: send_limit,
            },
            None,
        )
        .map_err(|_| Error::Frozen)?;
        Self::from_run(consent, &ledger, carrier)
    }

    fn from_run(
        consent: Option<RoutingConsent>,
        ledger: &NativeProjectBudget,
        carrier: Carrier,
    ) -> Result<Self, Error> {
        let RoutingConsent { enrollment, scope } = consent.ok_or(Error::NoConsent)?;
        let model = enrollment.model;
        if enrollment.authority != model.authority() || enrollment.revision != REVISION {
            return Err(Error::UnsupportedScope);
        }
        let wire = WireAuthority::new(model, carrier)?;
        Ok(Self {
            model,
            wire,
            run: ledger.run,
            scope,
            revoked: CancellationToken::new(),
            state: Arc::clone(&ledger.state),
        })
    }

    fn check_open(&self, state: &State, cancel: &CancellationToken) -> Result<(), Error> {
        cancellation(cancel)?;
        if state.retired {
            return Err(Error::NoConsent);
        }
        if state.first_freeze.is_some() {
            return Err(Error::Frozen);
        }
        self.scope.check_time()
    }

    // Linearize local dispatch with revocation and ledger freeze. This
    // guarantees no new handoff after closure, not recalling transmitted bytes.
    fn handoff<T, F: FnOnce() -> T>(
        &self,
        key: &ExchangeKey,
        cancel: &CancellationToken,
        action: F,
    ) -> Result<T, Error> {
        if key.attempt.run != self.run
            || key.attempt.model != self.model
            || key.attempt.revision != REVISION
            || !self.model.accepts_role(key.attempt.role)
        {
            return Err(Error::NoConsent);
        }
        self.scope.check(
            key.attempt.role,
            key.attempt.output_cap,
            key.lane,
            &key.body,
        )?;
        let state = self.state.lock().map_err(|_| Error::Frozen)?;
        self.check_open(&state, cancel)?;
        let value = action();
        drop(state);
        Ok(value)
    }

    fn revoke(&self) -> Result<(), Error> {
        let mut state = self.state.lock().map_err(|_| Error::Frozen)?;
        state.retired = true;
        drop(state);
        self.revoked.cancel();
        Ok(())
    }

    fn reserve_count(
        &self,
        role: SwarmRole,
        cap: u64,
        cancel: &CancellationToken,
    ) -> Result<PreCount<'_>, Error> {
        let mut state = self.state.lock().map_err(|_| Error::Frozen)?;
        self.check_open(&state, cancel)?;
        if !self.model.accepts_role(role) || self.model == CountedRoleModel::AnthropicHaiku45 {
            return Err(Error::UnsupportedScope);
        }
        // Pre-reserve minimum disclosure budget and a send slot before count.
        // Consume the count-attempt allowance here, even if the subsequent
        // handoff is refused, times out or has uncertain server outcome.
        // Neither a failed count nor new role consent renews this allowance.
        let remaining = state
            .remaining
            .checked_sub(cap)
            .ok_or(Error::InsufficientBudget)?;
        let count_left = state.count_left.checked_sub(1).ok_or(Error::CountLimit)?;
        let send_left = state.send_left.checked_sub(1).ok_or(Error::SendLimit)?;
        let attempt = Attempt {
            run: self.run,
            model: self.model,
            sequence: state.next,
            revision: REVISION,
            output_cap: cap,
            role,
        };
        let next = state.next.checked_add(1).ok_or(Error::Frozen)?;
        let mut meter = state.roles.get(&role).copied().unwrap_or_default();
        meter.count_slots = meter.count_slots.checked_add(1).ok_or(Error::Frozen)?;
        meter.held_or_spent_tokens = meter
            .held_or_spent_tokens
            .checked_add(cap)
            .ok_or(Error::Frozen)?;
        state.roles.insert(role, meter);
        state.remaining = remaining;
        state.count_left = count_left;
        state.send_left = send_left;
        state.next = next;
        let reservation = PreCount {
            state: &self.state,
            attempt,
            cap,
            converted: false,
            count: Some(ReservedLane {
                attempt,
                lane: Lane::Count,
                counted_input: None,
            }),
        };
        drop(state);
        Ok(reservation)
    }

    /// There is no count lane for Anthropic. Reserve the entire pinned input
    /// window plus hard output cap atomically against the shared run ledger.
    fn reserve_anthropic(
        &self,
        role: SwarmRole,
        cap: u64,
        cancel: &CancellationToken,
    ) -> Result<ReservedLane, Error> {
        if self.model != CountedRoleModel::AnthropicHaiku45
            || role != SwarmRole::Worker
            || !(16..=anthropic_haiku::MAX_OUTPUT_TOKENS).contains(&cap)
        {
            return Err(Error::UnsupportedScope);
        }
        let debit = anthropic_haiku::MAX_INPUT_TOKENS
            .checked_add(cap)
            .ok_or(Error::Frozen)?;
        let mut state = self.state.lock().map_err(|_| Error::Frozen)?;
        self.check_open(&state, cancel)?;
        let remaining = state
            .remaining
            .checked_sub(debit)
            .ok_or(Error::InsufficientBudget)?;
        let send_left = state.send_left.checked_sub(1).ok_or(Error::SendLimit)?;
        let attempt = Attempt {
            run: self.run,
            model: self.model,
            sequence: state.next,
            revision: REVISION,
            output_cap: cap,
            role,
        };
        let next = state.next.checked_add(1).ok_or(Error::Frozen)?;
        let mut meter = state.roles.get(&role).copied().unwrap_or_default();
        meter.held_or_spent_tokens = meter
            .held_or_spent_tokens
            .checked_add(debit)
            .ok_or(Error::Frozen)?;
        meter.committed_sends = meter.committed_sends.checked_add(1).ok_or(Error::Frozen)?;
        state.roles.insert(role, meter);
        state.remaining = remaining;
        state.send_left = send_left;
        state.next = next;
        drop(state);
        Ok(ReservedLane {
            attempt,
            lane: Lane::Generation,
            counted_input: Some(anthropic_haiku::MAX_INPUT_TOKENS),
        })
    }

    #[cfg(test)]
    fn prepare_bodies(
        instructions: &str,
        text: &str,
        cap: u64,
    ) -> Result<(Vec<u8>, Vec<u8>), Error> {
        Self::prepare_model_bodies(CountedOpenAiModel::Gpt62Sol.into(), instructions, text, cap)
    }

    fn prepare_model_bodies(
        model: CountedRoleModel,
        instructions: &str,
        text: &str,
        cap: u64,
    ) -> Result<(Vec<u8>, Vec<u8>), Error> {
        if instructions.trim().is_empty()
            || text.trim().is_empty()
            || instructions
                .len()
                .checked_add(text.len())
                .is_none_or(|n| n > MAX_TEXT_BYTES)
            || !(16..=128_000).contains(&cap)
        {
            return Err(Error::InvalidRequest);
        }
        if model == CountedRoleModel::AnthropicHaiku45 {
            return Ok((
                Vec::new(),
                anthropic_haiku::prepare(instructions, text, cap)?,
            ));
        }
        let CountedRoleModel::OpenAi(model) = model else {
            return Ok(bedrock_london::PreparedCall::new(instructions, text, cap)?.into_bodies());
        };
        // Host supplies only literal instructions and one user-text turn. No
        // arbitrary request JSON, stored state, tool schemas, or replay.
        let serializer = http::Client::new(AUTHORITY, "", model.slug()).with_web_search(false);
        let mut body = serializer
            .build_request_payload(&[Message::system(instructions), Message::user(text)], &[]);
        let fields = body.as_object_mut().ok_or(Error::InvalidRequest)?;
        if fields.len() != 3
            || fields.get("model").and_then(Value::as_str) != Some(model.slug())
            || !fields.get("input").is_some_and(Value::is_array)
            || fields.remove("stream") != Some(true.into())
        {
            return Err(Error::InvalidRequest);
        }
        let count = serde_json::to_vec(&body).map_err(|_| Error::InvalidRequest)?;
        body["stream"] = false.into();
        body["store"] = false.into();
        body["truncation"] = "disabled".into();
        // Do not inherit a project's premium tier or the automatic cache-write
        // policy. The input above has no explicit breakpoints, so no cache is
        // requested. These processing options don't change the counted input.
        body["service_tier"] = "default".into();
        body["prompt_cache_options"] = serde_json::json!({"mode": "explicit"});
        body["max_output_tokens"] = cap.into();
        let generation = serde_json::to_vec(&body).map_err(|_| Error::InvalidRequest)?;
        Ok((count, generation))
    }

    fn observe_wire_result<T>(
        &self,
        role: SwarmRole,
        result: Result<T, Error>,
    ) -> Result<T, Error> {
        // Stop *new* admissions when this enrollment or quota is refused.
        // An already handed-off exchange cannot be recalled. Never search
        // for a different account, model, endpoint, or uncharged retry.
        if let Err(
            error @ (Error::UnexpectedHttpStatus(401 | 403 | 429) | Error::UnverifiedUsage),
        ) = &result
        {
            self.state
                .lock()
                .map_err(|_| Error::Frozen)?
                .freeze(role, self.model, *error);
        }
        result
    }

    fn freeze_generation_error(&self, role: SwarmRole, error: Error) -> Result<(), Error> {
        // A verified 5xx retains its reservation but permits a separately
        // approved retry. Other errors close the ledger exactly once.
        if !matches!(error, Error::UnexpectedHttpStatus(500..=599)) {
            self.state
                .lock()
                .map_err(|_| Error::Frozen)?
                .freeze(role, self.model, error);
        }
        Ok(())
    }

    // A completed, origin-bound native reply without usage is evidence
    // for this attempt, even if another already-submitted request closed
    // the common ledger first. Never admit its text, refund its debit, or
    // replace an earlier cause. Explicit retirement/cancellation/expiry
    // still outrank an incidental sibling freeze.
    fn observe_missing_usage(
        &self,
        role: SwarmRole,
        native: Option<&NativeRoleDispatch<'_>>,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let mut state = self.state.lock().map_err(|_| Error::Frozen)?;
        if let Some(lease) = native {
            cancellation(cancel)?;
            if state.retired
                || lease.session_revocation().is_cancelled()
                || lease.project_revocation().is_cancelled()
            {
                return Err(Error::NoConsent);
            }
            self.scope.check_time()?;
            state.freeze(role, self.model, Error::UnverifiedUsageMissing);
            drop(state);
            return Err(Error::UnverifiedUsageMissing);
        }
        // Preserve the existing inert/low-level non-native outcome contract.
        self.check_open(&state, cancel)?;
        state.freeze(role, self.model, Error::UnverifiedUsage);
        drop(state);
        Ok(())
    }

    // Only called after authenticating the generation's single-use exchange.
    fn settle_authenticated_usage(
        &self,
        attempt: Attempt,
        input: u64,
        receipt: BoundUsage,
        native: Option<&NativeRoleDispatch<'_>>,
        cancel: &CancellationToken,
    ) -> Result<ProviderAttemptUsage, Error> {
        let role = attempt.role;
        let cap = attempt.output_cap;
        let mut state = self.state.lock().map_err(|_| Error::Frozen)?;
        // A different outstanding role may have frozen new admissions
        // while this independently authorized generation was in flight.
        // It cannot undo an authenticated, exact billable receipt. Save
        // that settlement but do not admit its output if the gate closed.
        let accept_output = self.check_open(&state, cancel);
        let within_input = if attempt.model == CountedRoleModel::AnthropicHaiku45 {
            input == anthropic_haiku::MAX_INPUT_TOKENS && receipt.input <= input
        } else {
            receipt.input == input
        };
        if receipt.attempt != attempt || !within_input || receipt.output > cap {
            state.freeze(role, self.model, Error::UnverifiedUsage);
            return Err(Error::UnverifiedUsage);
        }
        let refund = (cap - receipt.output)
            .checked_add(input - receipt.input)
            .ok_or(Error::Frozen)?;
        let remaining = state.remaining.checked_add(refund).ok_or(Error::Frozen)?;
        let mut meter = *state.roles.get(&role).ok_or(Error::Frozen)?;
        meter.held_or_spent_tokens = meter
            .held_or_spent_tokens
            .checked_sub(refund)
            .ok_or(Error::Frozen)?;
        meter.confirmed_input = meter
            .confirmed_input
            .checked_add(receipt.input)
            .ok_or(Error::Frozen)?;
        meter.confirmed_output = meter
            .confirmed_output
            .checked_add(receipt.output)
            .ok_or(Error::Frozen)?;
        meter.confirmed_sends = meter.confirmed_sends.checked_add(1).ok_or(Error::Frozen)?;
        state.roles.insert(role, meter);
        state.remaining = remaining;
        let settled = ProviderAttemptUsage {
            input_tokens: receipt.input,
            output_tokens: receipt.output,
            cached_input_tokens: receipt.cached_input,
            cache_pricing_incomplete: receipt.cache_pricing_incomplete
                || receipt.service_tier_mismatch,
        };
        if receipt.service_tier_mismatch {
            // Freeze in the *same* critical section that refunds the unused
            // reservation. No sibling can spend it before the contract breach
            // closes admissions. Never overwrite another role's earlier cause.
            state.freeze(role, self.model, Error::ServiceTierMismatch);
        }
        if let Some(lease) = native {
            lease.record_generation_settlement(settled);
        }
        drop(state);
        accept_output?;
        if receipt.service_tier_mismatch {
            return Err(Error::ServiceTierMismatch);
        }
        Ok(settled)
    }

    /// One explicit attempt. An upstream retry must re-enter here; no
    /// automatic retries or credential/ordinary-stream fallback.
    async fn attempt_role(
        &self,
        role: SwarmRole,
        instructions: &str,
        text: &str,
        cap: u64,
        cancel: &CancellationToken,
    ) -> Result<Outcome, Error> {
        cancellation(cancel)?;
        let (count, generation) = Self::prepare_model_bodies(self.model, instructions, text, cap)?;
        self.attempt_bodies(role, cap, count, generation, None, cancel)
            .await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one exact paired authorization and invocation"
    )]
    async fn attempt_bodies(
        &self,
        role: SwarmRole,
        cap: u64,
        count: Vec<u8>,
        generation: Vec<u8>,
        native: Option<&NativeRoleDispatch<'_>>,
        cancel: &CancellationToken,
    ) -> Result<Outcome, Error> {
        cancellation(cancel)?;
        if !self.model.accepts_role(role) {
            return Err(Error::UnsupportedScope);
        }
        if !matches!(self.model, CountedRoleModel::OpenAi(_)) && native.is_none() {
            return Err(Error::NoConsent);
        }
        self.scope.check(role, cap, Lane::Count, &count)?;
        self.scope.check(role, cap, Lane::Generation, &generation)?;
        let (generation_slot, input) = if self.model == CountedRoleModel::AnthropicHaiku45 {
            if !count.is_empty() {
                return Err(Error::NoConsent);
            }
            (
                self.reserve_anthropic(role, cap, cancel)?,
                anthropic_haiku::MAX_INPUT_TOKENS,
            )
        } else {
            let mut permit = self.reserve_count(role, cap, cancel)?;
            let count = self
                .wire
                .build(permit.count.take().ok_or(Error::Frozen)?, count)?;
            let exact_count = Arc::clone(&count.key);
            let receipt =
                self.observe_wire_result(role, self.wire.count(self, count, native, cancel).await)?;
            let input = receipt.input;
            (permit.convert(self, receipt, &exact_count, cancel)?, input)
        };
        let attempt = generation_slot.attempt;
        if let Some(lease) = native {
            lease.record_generation_reservation(input.saturating_add(cap));
        }
        let request = self.wire.build(generation_slot, generation)?;
        let exact_request = Arc::clone(&request.key);
        // Cancellation after conversion retains the debit; dropping a local
        // exchange does not prove an upstream provider stopped processing.
        let observed = self.wire.send_once(self, request, native, cancel).await;
        if matches!(&observed, Err(Error::UnverifiedUsageMissing)) {
            // A received, origin-verified London reply can lack its usage
            // document. Classify it under the same cancellation/revocation/
            // first-cause rules as the equivalent OpenAI terminal receipt.
            self.observe_missing_usage(role, native, cancel)?;
            return Err(Error::UnverifiedUsageMissing);
        }
        if let Err(error) = &observed {
            self.freeze_generation_error(role, *error)?;
        }
        let ObservedDispatch {
            origin,
            delivery:
                Delivery {
                    nonproposal_reason,
                    response_id,
                    text,
                    usage,
                },
        } = observed?;
        if !origin.matches(attempt, &exact_request, Lane::Generation) {
            self.state.lock().map_err(|_| Error::Frozen)?.freeze(
                role,
                self.model,
                Error::UnverifiedUsage,
            );
            return Err(Error::UnverifiedUsage);
        }
        let (usage, confirmed_attempt_usage) = if let Some(receipt) = usage {
            let settled =
                self.settle_authenticated_usage(attempt, input, receipt, native, cancel)?;
            (UsageStatus::Confirmed, Some(settled))
        } else {
            self.observe_missing_usage(role, native, cancel)?;
            (UsageStatus::Unconfirmed, None)
        };
        if text
            .as_ref()
            .is_some_and(|text| text.len() > MAX_OUTPUT_BYTES)
        {
            return Err(Error::OversizedOutput);
        }
        Ok(Outcome {
            nonproposal_reason,
            response_id,
            text,
            usage,
            confirmed_attempt_usage,
        })
    }

    #[cfg(test)]
    async fn attempt(
        &self,
        instructions: &str,
        text: &str,
        cap: u64,
        cancel: &CancellationToken,
    ) -> Result<Outcome, Error> {
        self.attempt_role(SwarmRole::Worker, instructions, text, cap, cancel)
            .await
    }
}

impl BoundRequest {
    fn check(&self, lane: Lane) -> Result<(), Error> {
        let model = self.key.attempt.model;
        if model == CountedRoleModel::AnthropicHaiku45 && lane != Lane::Generation {
            return Err(Error::InvalidRequest);
        }
        let london = model.london_route(lane);
        let expected_method = london.map_or("POST", bedrock_london::Route::method);
        let accept = self.request.headers().get(reqwest::header::ACCEPT);
        let approved_headers = match london {
            Some(_) => {
                self.request.headers().len() == 2
                    && accept.is_some_and(|value| value == "application/json")
            }
            None => self.request.headers().len() == 1 && accept.is_none(),
        };
        if self.key.lane == lane
            && self.request.url().as_str() == model.url(lane)
            && self.request.method().as_str() == expected_method
            && approved_headers
            && self
                .request
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .is_some_and(|value| value == "application/json")
            && self.request.body().and_then(reqwest::Body::as_bytes) == Some(self.key.body.as_ref())
        {
            Ok(())
        } else {
            Err(Error::InvalidRequest)
        }
    }

    #[cfg(test)]
    fn decode(
        self,
        observed: FixtureObservation,
        cancel: &CancellationToken,
    ) -> Result<(Arc<ExchangeKey>, response::Body), Error> {
        // This opaque key only proves in-process pairing of one hermetic
        // exchange. It is never serialized or accepted as provider evidence.
        if !Arc::ptr_eq(&self.key, &observed.key) {
            return Err(match self.key.lane {
                Lane::Count => Error::UnverifiedCount,
                Lane::Generation => Error::UnverifiedUsage,
            });
        }
        let mut body = response::Body::for_lane(
            self.key.attempt.model,
            self.key.lane,
            200,
            "application/json",
        )?;
        for chunk in observed.chunks {
            body.push(&chunk, cancel)?;
        }
        Ok((self.key, body))
    }
}

impl ExchangeKey {
    // The sealed exchange checked the single-use request before consuming it.
    // An echoed provider ID or identical bytes from another exchange do not match.
    fn matches(self: &Arc<Self>, attempt: Attempt, key: &Arc<Self>, lane: Lane) -> bool {
        self.attempt == attempt && self.lane == lane && Arc::ptr_eq(self, key)
    }
}

impl PreCount<'_> {
    fn convert(
        &mut self,
        host: &CountedHost,
        receipt: BoundCount,
        expected: &Arc<ExchangeKey>,
        cancel: &CancellationToken,
    ) -> Result<ReservedLane, Error> {
        if !std::ptr::eq(self.state, host.state.as_ref())
            || !receipt.origin.matches(self.attempt, expected, Lane::Count)
        {
            return Err(Error::UnverifiedCount);
        }
        if self.converted || self.count.is_some() {
            return Err(Error::Frozen);
        }
        // These OpenAI routes enroll only standard short-context pricing.
        // A larger exact count is never permission to incur the long tariff,
        // even when a mixed-provider run has a larger aggregate token budget.
        if matches!(self.attempt.model, CountedRoleModel::OpenAi(_)) && receipt.input > 272_000 {
            return Err(Error::UnsupportedScope);
        }
        let mut state = self.state.lock().map_err(|_| Error::Frozen)?;
        host.check_open(&state, cancel)?;
        let remaining = state
            .remaining
            .checked_sub(receipt.input)
            .ok_or(Error::InsufficientBudget)?;
        let mut meter = *state.roles.get(&self.attempt.role).ok_or(Error::Frozen)?;
        meter.held_or_spent_tokens = meter
            .held_or_spent_tokens
            .checked_add(receipt.input)
            .ok_or(Error::Frozen)?;
        meter.committed_sends = meter.committed_sends.checked_add(1).ok_or(Error::Frozen)?;
        state.roles.insert(self.attempt.role, meter);
        state.remaining = remaining;
        self.converted = true;
        drop(state);
        Ok(ReservedLane {
            attempt: self.attempt,
            lane: Lane::Generation,
            counted_input: Some(receipt.input),
        })
    }
}

impl Drop for PreCount<'_> {
    fn drop(&mut self) {
        if self.converted {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            if let (Some(tokens), Some(sends)) = (
                state.remaining.checked_add(self.cap),
                state.send_left.checked_add(1),
            ) {
                if let Some(mut meter) = state.roles.get(&self.attempt.role).copied() {
                    if let Some(held) = meter.held_or_spent_tokens.checked_sub(self.cap) {
                        meter.held_or_spent_tokens = held;
                        state.roles.insert(self.attempt.role, meter);
                        // Only the unused generation reservation is returned.
                        // The count slot and cumulative reserved count remain
                        // consumed, regardless of whether HTTP was observed.
                        state.remaining = tokens;
                        state.send_left = sends;
                    } else {
                        state.freeze(self.attempt.role, self.attempt.model, Error::Frozen);
                    }
                } else {
                    state.freeze(self.attempt.role, self.attempt.model, Error::Frozen);
                }
            } else {
                state.freeze(self.attempt.role, self.attempt.model, Error::Frozen);
            }
        }
    }
}

#[cfg(test)]
mod fixture {
    use super::*;

    #[derive(Default)]
    pub(super) struct Memory {
        pub(super) no_count: bool,
        pub(super) count_override: Option<u32>,
        pub(super) crossed_count: bool,
        pub(super) duplicate_terminal: bool,
        pub(super) truncated: bool,
        pub(super) incomplete: bool,
        pub(super) reasoning_status: Option<&'static str>,
        pub(super) swap_generation: bool,
        pub(super) prior_generation: Mutex<Option<Arc<ExchangeKey>>>,
        pub(super) provider_ids: Mutex<Vec<String>>,
        pub(super) calls: Mutex<Vec<(Lane, Attempt, Value)>>,
        pub(super) crossed_usage: bool,
        pub(super) unconfirmed: bool,
        pub(super) oversize: bool,
        pub(super) pause: Option<Lane>,
        pub(super) entered: tokio::sync::Notify,
        pub(super) resume: tokio::sync::Notify,
    }

    impl Memory {
        async fn record(&self, lane: Lane, attempt: Attempt, bytes: &[u8]) {
            let json = serde_json::from_slice(bytes).unwrap();
            self.calls.lock().unwrap().push((lane, attempt, json));
            if self.pause == Some(lane) {
                self.entered.notify_one();
                self.resume.notified().await;
            }
        }

        pub(super) async fn observe(&self, key: Arc<ExchangeKey>) -> FixtureObservation {
            self.record(key.lane, key.attempt, &key.body).await;
            let mut observed = Arc::clone(&key);
            let bytes = match key.lane {
                Lane::Count => {
                    if self.crossed_count {
                        // A fabricated ID with identical visible values
                        // cannot pass opaque allocation binding.
                        observed = Arc::new(ExchangeKey {
                            lane: key.lane,
                            body: Arc::clone(&key.body),
                            attempt: key.attempt,
                            counted_input: key.counted_input,
                        });
                    }
                    if self.no_count {
                        br#"{"object":"response.input_tokens"}"#.to_vec()
                    } else {
                        serde_json::to_vec(&serde_json::json!({
                            "object":"response.input_tokens", "input_tokens":self.count_override.unwrap_or(3)
                        })).unwrap()
                    }
                }
                Lane::Generation => {
                    if self.crossed_usage {
                        observed = Arc::new(ExchangeKey {
                            lane: key.lane,
                            body: Arc::clone(&key.body),
                            attempt: key.attempt,
                            counted_input: key.counted_input,
                        });
                    }
                    if self.swap_generation {
                        let mut prior = self.prior_generation.lock().unwrap();
                        if let Some(old) = prior.replace(Arc::clone(&key)) {
                            observed = old;
                        }
                    }
                    self.provider_bytes()
                }
            };
            FixtureObservation {
                key: observed,
                chunks: bytes.chunks(64).map(<[u8]>::to_vec).collect(),
            }
        }

        fn provider_bytes(&self) -> Vec<u8> {
            // Assigned after the fixture observes the outgoing exchange.
            // The authority does not predict it or require an ID echo.
            static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(1);
            let id = format!(
                "fixture-opaque-provider-{}",
                NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
            );
            self.provider_ids.lock().unwrap().push(id.clone());
            let mut reasoning =
                serde_json::json!({"type": "reasoning", "id": "rs_fixture", "summary": []});
            if let Some(status) = self.reasoning_status {
                reasoning["status"] = status.into();
            }
            let json = serde_json::json!({
                "id": id,
                "object": "response","service_tier":"default",
                "model": MODEL,
                "status": if self.incomplete { "incomplete" } else { "completed" },
                "output": [
                    reasoning,
                    {"type": "message", "role": "assistant", "status": "completed",
                     "content": [{"type": "output_text", "text": if self.oversize {
                        "x".repeat(MAX_OUTPUT_BYTES + 1)
                     } else { "Inert fixture text".to_owned() }}]}
                ],
                "usage": (!self.unconfirmed).then(|| serde_json::json!({
                    "input_tokens": 3, "output_tokens": 2, "total_tokens": 5, "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}
                })),
            });
            let mut bytes = serde_json::to_vec(&json).unwrap();
            if self.duplicate_terminal {
                bytes.extend_from_within(..);
            }
            if self.truncated {
                bytes.pop();
            }
            bytes
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fixture::Memory, *};

    fn synthetic_host(
        budget: u64,
        count_limit: u32,
        send_limit: u32,
        memory: Memory,
    ) -> CountedHost {
        CountedHost::new(
            Some(synthetic_consent()),
            budget,
            count_limit,
            send_limit,
            Carrier::Hermetic(memory),
        )
        .unwrap()
    }

    fn memory(host: &CountedHost) -> &Memory {
        let Carrier::Hermetic(memory) = &host.wire.carrier else {
            panic!("expected sealed hermetic carrier")
        };
        memory
    }

    fn assert_output(host: &CountedHost, actual: Result<Outcome, Error>, usage: UsageStatus) {
        let actual = actual.unwrap();
        assert_eq!(actual.text.as_deref(), Some("Inert fixture text"));
        assert_eq!(actual.usage, usage);
        assert_eq!(
            actual.confirmed_attempt_usage,
            (usage == UsageStatus::Confirmed).then_some(ProviderAttemptUsage {
                input_tokens: 3,
                output_tokens: 2,
                ..ProviderAttemptUsage::default()
            }),
        );
        let ids = memory(host).provider_ids.lock().unwrap();
        assert_eq!(actual.response_id.as_str(), ids.last().unwrap());
    }

    fn synthetic_consent() -> RoutingConsent {
        RoutingConsent {
            enrollment: Enrollment {
                authority: AUTHORITY,
                model: CountedOpenAiModel::Gpt62Sol.into(),
                revision: REVISION,
            },
            scope: InvocationScope::MemoryOnly,
        }
    }

    #[test]
    fn restricted_budget_missing_scope_denies_without_constructing_a_host() {
        assert_eq!(
            swarm_transport_ready(PROVIDER_ID, MODEL),
            Err("counted Responses transport has no verified host enrollment")
        );
        assert_eq!(
            swarm_transport_ready("gateway", MODEL),
            Err("no approved counted transport profile for the selected model")
        );
        assert!(matches!(
            CountedHost::new(None, 100, 2, 2, Carrier::Unavailable),
            Err(Error::NoConsent)
        ));
        assert!(matches!(
            CountedHost::new(Some(synthetic_consent()), 100, 2, 2, Carrier::Unavailable),
            Err(Error::TransportUnavailable)
        ));
        let mut bad = synthetic_consent();
        bad.enrollment.revision += 1;
        assert!(matches!(
            CountedHost::new(Some(bad), 100, 2, 2, Carrier::Unavailable),
            Err(Error::UnsupportedScope)
        ));
    }

    #[tokio::test]
    async fn restricted_budget_real_serializer_and_driver_share_exact_attempt() {
        let host = synthetic_host(19, 2, 1, Memory::default());
        let cancel = CancellationToken::new();
        assert!(memory(&host).provider_ids.lock().unwrap().is_empty());
        assert_output(
            &host,
            host.attempt("Instructions", "Fixture 乐山", 16, &cancel)
                .await,
            UsageStatus::Confirmed,
        );
        {
            let calls = memory(&host).calls.lock().unwrap();
            let [(first, first_id, count), (second, second_id, sent)] = calls.as_slice() else {
                panic!("one count and one send");
            };
            assert_eq!(
                (*first, *second, first_id, second_id),
                (Lane::Count, Lane::Generation, first_id, first_id)
            );
            assert_eq!(count["model"], sent["model"]);
            assert_eq!(count["model"], MODEL);
            assert_eq!(count["input"], sent["input"]);
            assert_eq!(count["input"][0]["content"], "Instructions");
            assert_eq!(count["input"][1]["content"], "Fixture 乐山");
            assert_eq!(sent["max_output_tokens"], 16);
            assert_eq!(sent["store"], false);
            assert_eq!(sent["service_tier"], "default");
            assert_eq!(
                sent["prompt_cache_options"],
                serde_json::json!({"mode":"explicit"})
            );
            assert!(
                count.get("service_tier").is_none() && count.get("prompt_cache_options").is_none()
            );
            assert!(!sent["input"]
                .to_string()
                .contains("prompt_cache_breakpoint"));
            assert!(sent.get("previous_response_id").is_none());
            drop(calls);
        }
        assert_eq!(host.state.lock().unwrap().remaining, 14);
        assert_eq!(
            host.attempt("Instructions", "Retry", 16, &cancel).await,
            Err(Error::InsufficientBudget)
        );
        assert_eq!(memory(&host).calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn restricted_budget_reference_tariffs_are_for_the_two_explicit_model_ids_only() {
        for (id, input, output, cached) in [(MODEL, 2.0, 10.0, 0.10), (MINI_MODEL, 1.0, 5.0, 0.05)]
        {
            let rates = published_openai_standard_rates(id).unwrap();
            assert_eq!(rates.input_usd_per_million.to_bits(), f64::to_bits(input));
            assert_eq!(rates.output_usd_per_million.to_bits(), f64::to_bits(output));
            assert_eq!(
                rates.cached_input_usd_per_million.map(f64::to_bits),
                Some(f64::to_bits(cached))
            );
        }
        for id in [
            "gpt-5",
            "gpt-5-mini-2025-08-07",
            "gpt-6.2-sol-latest",
            "unknown",
        ] {
            assert!(published_openai_standard_rates(id).is_none());
        }
    }

    #[tokio::test]
    async fn restricted_budget_will_not_buy_long_context_at_a_different_tariff() {
        let host = synthetic_host(
            500_000,
            1,
            1,
            Memory {
                count_override: Some(272_001),
                ..Default::default()
            },
        );
        assert_eq!(
            host.attempt(
                "Scope",
                "Count this inert request",
                16,
                &CancellationToken::new()
            )
            .await,
            Err(Error::UnsupportedScope)
        );
        let calls = memory(&host).calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, Lane::Count);
        let state = host.state.lock().unwrap();
        assert_eq!(
            (state.remaining, state.count_left, state.send_left),
            (500_000, 0, 1)
        );
    }

    #[tokio::test]
    async fn restricted_budget_precount_rejects_cancel_and_charges_only_one_retry() {
        let host = synthetic_host(16, 1, 1, Memory::default());
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            host.attempt("Instructions", "Cancelled", 16, &cancelled)
                .await,
            Err(Error::Cancelled)
        );
        let cancel = CancellationToken::new();
        assert_eq!(
            host.attempt("Instructions", "Underfunded", 17, &cancel)
                .await,
            Err(Error::InsufficientBudget)
        );
        assert!(memory(&host).calls.lock().unwrap().is_empty());
        assert_eq!(
            host.attempt("Instructions", "Too many input tokens", 16, &cancel)
                .await,
            Err(Error::InsufficientBudget)
        );
        assert_eq!(
            host.attempt("Instructions", "No count quota", 16, &cancel)
                .await,
            Err(Error::CountLimit)
        );
        assert_eq!(memory(&host).calls.lock().unwrap().len(), 1);
        let state = host.state.lock().unwrap();
        assert_eq!(
            (state.remaining, state.count_left, state.send_left),
            (16, 0, 1)
        );
    }

    #[tokio::test]
    async fn restricted_budget_send_quota_denies_before_count_despite_remaining_tokens() {
        let host = synthetic_host(40, 2, 1, Memory::default());
        let cancel = CancellationToken::new();
        assert_output(
            &host,
            host.attempt("Instructions", "Allowed", 16, &cancel).await,
            UsageStatus::Confirmed,
        );
        assert_eq!(
            host.attempt("Instructions", "No send quota", 16, &cancel)
                .await,
            Err(Error::SendLimit)
        );
        assert_eq!(memory(&host).calls.lock().unwrap().len(), 2);
        let state = host.state.lock().unwrap();
        assert_eq!(
            (state.remaining, state.count_left, state.send_left),
            (35, 1, 0)
        );
    }

    #[tokio::test]
    async fn restricted_budget_cancels_count_and_generation_during_hermetic_handoff() {
        for (lane, expected_calls, expected_state) in [
            (Lane::Count, 1, (19, 1, 1)),
            (Lane::Generation, 2, (0, 1, 0)),
        ] {
            let host = synthetic_host(
                19,
                2,
                1,
                Memory {
                    pause: Some(lane),
                    ..Default::default()
                },
            );
            let cancel = CancellationToken::new();
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let (result, _) = tokio::join!(
                    host.attempt("Instructions", "Fixture", 16, &cancel),
                    async {
                        memory(&host).entered.notified().await;
                        cancel.cancel();
                    }
                );
                result
            })
            .await
            .unwrap();
            assert_eq!(result, Err(Error::Cancelled));
            assert_eq!(memory(&host).calls.lock().unwrap().len(), expected_calls);
            let state = host.state.lock().unwrap();
            assert_eq!(
                (state.remaining, state.count_left, state.send_left),
                expected_state
            );
        }
    }

    #[tokio::test]
    async fn restricted_budget_concurrent_pending_count_holds_cap_before_disclosure() {
        let host = synthetic_host(
            19,
            2,
            2,
            Memory {
                pause: Some(Lane::Count),
                ..Default::default()
            },
        );
        let cancel = CancellationToken::new();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let (winner, denied) =
                tokio::join!(host.attempt("Instructions", "Winner", 16, &cancel), async {
                    let carrier = memory(&host);
                    carrier.entered.notified().await;
                    let denied = host
                        .attempt("Instructions", "Must not disclose", 16, &cancel)
                        .await;
                    carrier.resume.notify_one();
                    denied
                });
            (winner, denied)
        })
        .await
        .unwrap();
        assert_output(&host, result.0, UsageStatus::Confirmed);
        assert_eq!(result.1, Err(Error::InsufficientBudget));
        let calls = memory(&host).calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls
            .iter()
            .all(|(_, _, body)| body["input"][1]["content"] == "Winner"));
        drop(calls);
    }

    #[tokio::test]
    async fn restricted_budget_oversized_text_is_never_returned_as_generation() {
        let host = synthetic_host(
            19,
            1,
            1,
            Memory {
                oversize: true,
                unconfirmed: true,
                ..Default::default()
            },
        );
        assert_eq!(
            host.attempt("Instructions", "Fixture", 16, &CancellationToken::new())
                .await,
            Err(Error::OversizedOutput)
        );
        assert_eq!(host.state.lock().unwrap().remaining, 0);
    }

    #[tokio::test]
    async fn restricted_budget_missing_count_never_reaches_generation() {
        for driver in [
            Memory {
                no_count: true,
                ..Default::default()
            },
            Memory {
                crossed_count: true,
                ..Default::default()
            },
        ] {
            let host = synthetic_host(19, 1, 1, driver);
            let cancel = CancellationToken::new();
            assert_eq!(
                host.attempt("Instructions", "Fixture", 16, &cancel).await,
                Err(Error::UnverifiedCount)
            );
            let calls = memory(&host).calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, Lane::Count);
            let state = host.state.lock().unwrap();
            assert_eq!(
                (state.remaining, state.count_left, state.send_left),
                (19, 0, 1)
            );
        }
    }

    #[tokio::test]
    async fn restricted_budget_denies_duplicate_incomplete_or_truncated_terminal_without_refund() {
        for driver in [
            Memory {
                duplicate_terminal: true,
                ..Default::default()
            },
            Memory {
                truncated: true,
                ..Default::default()
            },
            Memory {
                incomplete: true,
                ..Default::default()
            },
        ] {
            let host = synthetic_host(19, 1, 1, driver);
            let cancel = CancellationToken::new();
            assert_eq!(
                host.attempt("Instructions", "Fixture", 16, &cancel).await,
                Err(Error::InvalidResponse)
            );
            assert_eq!(host.state.lock().unwrap().remaining, 0);
        }
    }

    #[tokio::test]
    async fn restricted_budget_does_not_refund_uncertain_or_detached_usage() {
        for detached in [false, true] {
            let driver = Memory {
                unconfirmed: !detached,
                crossed_usage: detached,
                ..Default::default()
            };
            let host = synthetic_host(64, 3, 3, driver);
            let cancel = CancellationToken::new();
            let outcome = host.attempt("Instructions", "Fixture", 16, &cancel).await;
            if detached {
                assert_eq!(outcome, Err(Error::UnverifiedUsage));
            } else {
                assert_output(&host, outcome, UsageStatus::Unconfirmed);
            }
            let snapshot = {
                let state = host.state.lock().unwrap();
                (
                    state.remaining,
                    state.count_left,
                    state.send_left,
                    state.first_freeze.is_some(),
                )
            };
            assert_eq!(snapshot, (45, 2, 2, true));
            let before = memory(&host).calls.lock().unwrap().len();
            assert_eq!(before, 2);
            assert_eq!(
                host.attempt("Instructions", "Second role must not disclose", 16, &cancel)
                    .await,
                Err(Error::Frozen)
            );
            assert_eq!(memory(&host).calls.lock().unwrap().len(), before);
        }
    }

    #[tokio::test]
    async fn restricted_budget_rejects_prior_exchange_even_for_identical_request_bytes() {
        let host = synthetic_host(
            40,
            2,
            2,
            Memory {
                swap_generation: true,
                ..Default::default()
            },
        );
        let cancel = CancellationToken::new();
        assert_output(
            &host,
            host.attempt("Instructions", "Same fixture", 16, &cancel)
                .await,
            UsageStatus::Confirmed,
        );
        assert_eq!(
            host.attempt("Instructions", "Same fixture", 16, &cancel)
                .await,
            Err(Error::UnverifiedUsage)
        );
        let calls = memory(&host).calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[1].2, calls[3].2);
        assert_ne!(calls[1].1, calls[3].1);
        let state = host.state.lock().unwrap();
        assert_eq!(state.remaining, 16);
        assert!(state.first_freeze.is_some());
        drop(state);
        drop(calls);
    }

    #[tokio::test]
    async fn restricted_budget_reasoning_status_is_optional_but_not_incomplete() {
        for (status, accepted) in [
            (None, true),
            (Some("completed"), true),
            (Some("in_progress"), false),
            (Some("incomplete"), false),
        ] {
            let host = synthetic_host(
                19,
                1,
                1,
                Memory {
                    reasoning_status: status,
                    ..Default::default()
                },
            );
            let result = host
                .attempt("Instructions", "Fixture", 16, &CancellationToken::new())
                .await;
            if accepted {
                assert_output(&host, result, UsageStatus::Confirmed);
                assert_eq!(host.state.lock().unwrap().remaining, 14);
            } else {
                assert_eq!(result, Err(Error::InvalidResponse));
                assert_eq!(host.state.lock().unwrap().remaining, 0);
            }
        }
    }
}
