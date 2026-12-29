//! Independently approved, read-only regional account check. Model use
//! requires a later, different, exact Worker disclosure. No setting or
//! bearer can enroll a production account. Control never sees project
//! bytes and cannot issue an AWS subscription, grant or model invocation.

use super::{
    trusted_tty::{ConfirmedInput, TrustedTty},
    ApprovalView, Wire,
};
use crate::client::restricted_budget::{
    bedrock_london::{self as codec, Route},
    SelectedOpenAiSession,
};
use crate::session::client::{Conversation, IdleScratchBinding};
use crate::swarm::{
    london_role::{LondonRegistration, LondonWorkerGrant},
    project_tree::ProjectGate,
    PrivateProjectWorktree, SwarmHostIntake,
};
use anyhow::{ensure, Context, Result};
use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const CHECK_AGE: Duration = Duration::from_secs(600);
const REFUSED: &str = "London read-only account check did not verify an already enabled, active in-region on-demand model; no provider role started";

pub(in crate::swarm) struct CheckedAccount {
    registration: Arc<LondonRegistration>,
    until: Instant,
}
impl CheckedAccount {
    pub(in crate::swarm) fn into_parts(self) -> (Arc<LondonRegistration>, Instant) {
        (self.registration, self.until)
    }
}

struct View<'a> {
    registration: &'a LondonRegistration,
    code: String,
}
impl ApprovalView for View<'_> {
    fn code(&self) -> &str {
        &self.code
    }
    fn lines(&self) -> Vec<String> {
        vec![
            "Separate read-only Amazon Bedrock availability approval".into(),
            format!("Local secondary profile: {}", crate::swarm::native_disclosure::quoted_path_text(self.registration.label())),
            format!("Region: {}. Pinned model: {}.", codec::REGION, codec::MODEL_ID),
            "Use this secondary profile only for these two authenticated GET requests:".into(),
            format!("GET https://{}{}", Route::Availability.host(), Route::Availability.path()),
            format!("GET https://{}{}", Route::FoundationModel.host(), Route::FoundationModel.path()),
            "No project text, source files, prompts or primary credential will be sent. A refusal, missing entitlement, wrong region or unsupported throughput stops the run.".into(),
            "This cannot subscribe, grant permissions, count tokens, invoke a model or authorize subsequent project disclosure. An account response is not proof of IAM restrictions or an estimate of charges.".into(),
            "A successful read applies only to this project, primary session and secondary registration for up to ten minutes; each billed Worker still needs its own direct approval.".into(),
        ]
    }
}

struct Scope<'a> {
    tty: &'a TrustedTty,
    input: &'a ConfirmedInput,
    stop: &'a watch::Receiver<bool>,
    owner: &'a Arc<ProjectGate>,
    conversation: &'a Conversation,
    binding: &'a IdleScratchBinding,
    primary: &'a SelectedOpenAiSession,
}
impl Scope<'_> {
    fn handoff<T>(&self, action: impl FnOnce() -> T) -> Result<T> {
        self.tty.current(self.input, self.stop, None)?;
        ensure!(
            self.conversation
                .idle_scratch_binding()
                .is_some_and(|now| self.binding.same_as(&now)),
            "secondary account approval no longer belongs to this idle session"
        );
        let owner = self.owner.live()?;
        let result = self.conversation.with_counted_swarm_handoff(
            self.binding,
            self.primary,
            self.input.expires,
            action,
        );
        drop(owner);
        result.context("secondary account approval expired or was revoked")
    }
    async fn watch<T>(&self, f: impl Future<Output = Result<T>>) -> Result<T> {
        let mut stop = self.stop.clone();
        let deadline = self
            .input
            .expires
            .min(Instant::now() + Duration::from_secs(12));
        tokio::select! {
            biased;
            () = super::wait_for_stop(&mut stop) => Err(super::ApprovalFailure::Cancelled.into()),
            () = self.owner.revocation().cancelled() => anyhow::bail!("secondary account project was revoked"),
            () = self.binding.native_revocation().cancelled() => anyhow::bail!("secondary account session was revoked"),
            () = tokio::time::sleep_until(deadline.into()) => anyhow::bail!("secondary account read timed out; no role sent"),
            result = f => result,
        }
    }
}

pub(super) async fn authorize(
    tty: &TrustedTty,
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
    stop: &watch::Receiver<bool>,
    wire: &Wire,
) -> Result<()> {
    let registration = wire
        .london_registration()
        .context("no independently established inference-only London account")?;
    let owner = host.london_owner(tree)?;
    let primary = conversation
        .counted_swarm_session()
        .context("primary session is no longer bound")?;
    let binding = conversation
        .idle_scratch_binding()
        .context("primary session is no longer idle")?;
    ensure!(
        tree.current_for(conversation) && !owner.revocation().is_cancelled(),
        "private owner or primary session changed"
    );
    let nonce = rand::Rng::gen_range(
        &mut rand::thread_rng(),
        1_000_000_000_000u64..=9_999_999_999_999u64,
    );
    let view = View {
        registration,
        code: nonce.to_string(),
    };
    let input = tty.review(&view, stop).await?;
    ensure!(
        input.code == view.code,
        "secondary account challenge mismatch"
    );
    let scope = Scope {
        tty,
        input: &input,
        stop,
        owner: &owner,
        conversation,
        binding: &binding,
        primary: &primary,
    };
    for route in [Route::Availability, Route::FoundationModel] {
        let bytes = scope
            .watch(read_once(&scope, wire, registration, route))
            .await?;
        match route {
            Route::Availability => codec::check_availability(200, "application/json", &bytes),
            Route::FoundationModel => {
                codec::check_foundation_model(200, "application/json", &bytes)
            }
            Route::CountTokens | Route::InvokeModel => anyhow::bail!(REFUSED),
        }
        .map_err(|_| anyhow::anyhow!(REFUSED))?;
    }
    // Both point-in-time observations must belong to the still selected
    // account and the original approval. They never widen an IAM principal.
    let checked = scope.handoff(|| CheckedAccount {
        registration: Arc::clone(registration),
        until: Instant::now() + CHECK_AGE,
    })?;
    let grant = LondonWorkerGrant::from_checked(checked, owner, binding, primary);
    ensure!(
        grant.current(conversation, tree),
        "secondary account or private owner changed"
    );
    host.london_worker = Some(Arc::new(grant));
    Ok(())
}

#[allow(
    unused_variables,
    reason = "release has no secondary credential or transport issuer"
)]
async fn read_once(
    scope: &Scope<'_>,
    wire: &Wire,
    registration: &Arc<LondonRegistration>,
    route: Route,
) -> Result<Vec<u8>> {
    // Acquiring a role capability cannot call a different method or URI.
    ensure!(
        matches!(route, Route::Availability | Route::FoundationModel) && route.method() == "GET",
        REFUSED
    );
    scope.handoff(|| ())?;
    match wire {
        #[cfg(test)]
        Wire::LocalDual { london, .. } if Arc::ptr_eq(registration, london.registration()) => {
            loopback_read(scope, london, route).await
        }
        _ => anyhow::bail!(
            "no verified production secondary read-only credential issuer; no request sent"
        ),
    }
}

/// Synthetic registration has no arbitrary target/credential constructor in
/// release, and getters never return a raw provider address to role code.
#[cfg(test)]
pub(super) struct LondonFixture {
    control: Arc<wiremock::MockServer>,
    reg: Arc<LondonRegistration>,
}
#[cfg(test)]
impl LondonFixture {
    pub(super) async fn start(label: &str, credential: &str) -> Result<Self> {
        let carrier = crate::client::restricted_budget::NativeRoleFixture::start_london().await;
        Ok(Self {
            control: Arc::new(wiremock::MockServer::start().await),
            reg: LondonRegistration::synthetic(label, credential, carrier)?,
        })
    }
    pub(super) fn registration(&self) -> &Arc<LondonRegistration> {
        &self.reg
    }
    pub(super) fn control_server(&self) -> Arc<wiremock::MockServer> {
        Arc::clone(&self.control)
    }
    pub(super) fn runtime_server(&self) -> Arc<wiremock::MockServer> {
        self.reg.carrier.server()
    }
}

#[cfg(test)]
async fn loopback_read(scope: &Scope<'_>, peer: &LondonFixture, route: Route) -> Result<Vec<u8>> {
    use http::{header, HeaderValue, Request};
    use http_body_util::{BodyExt as _, Empty};
    use hyper::{body::Bytes, client::conn::http1};
    let addr = *peer.control.address();
    ensure!(
        addr.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            && addr != *peer.reg.carrier.server().address(),
        REFUSED
    );
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", peer.reg.synthetic_bearer))
        .map_err(|_| anyhow::anyhow!(REFUSED))?;
    auth.set_sensitive(true);
    let http = Request::get(route.path())
        .header(header::HOST, route.host())
        .header(header::ACCEPT, "application/json")
        .header(header::AUTHORIZATION, auth)
        .body(Empty::<Bytes>::new())
        .map_err(|_| anyhow::anyhow!(REFUSED))?;
    let socket = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|_| anyhow::anyhow!(REFUSED))?;
    let (mut sender, connection) = http1::Builder::new()
        .max_headers(64)
        .handshake(hyper_util::rt::TokioIo::new(socket))
        .await
        .map_err(|_| anyhow::anyhow!(REFUSED))?;
    let exchange = async {
        sender.ready().await.map_err(|_| anyhow::anyhow!(REFUSED))?;
        // One synchronous enqueue under both original owner and live session;
        // no other request can automatically follow a redirect/refusal.
        let reply = scope
            .handoff(|| sender.send_request(http))?
            .await
            .map_err(|_| anyhow::anyhow!(REFUSED))?;
        let (parts, mut body) = reply.into_parts();
        let media: Vec<_> = parts.headers.get_all(header::CONTENT_TYPE).iter().collect();
        ensure!(
            media.len() == 1 && !parts.headers.contains_key(header::CONTENT_ENCODING),
            REFUSED
        );
        route
            .check_response_head(
                parts.status.as_u16(),
                media[0].to_str().map_err(|_| anyhow::anyhow!(REFUSED))?,
            )
            .map_err(|_| anyhow::anyhow!(REFUSED))?;
        let max = route.max_response_bytes();
        if let Some(n) = parts.headers.get(header::CONTENT_LENGTH) {
            ensure!(
                n.to_str()
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .is_some_and(|n| n <= max),
                REFUSED
            );
        }
        let mut result = Vec::new();
        while let Some(frame) = body.frame().await {
            let bytes = frame
                .map_err(|_| anyhow::anyhow!(REFUSED))?
                .into_data()
                .map_err(|_| anyhow::anyhow!(REFUSED))?;
            ensure!(
                result
                    .len()
                    .checked_add(bytes.len())
                    .is_some_and(|n| n <= max),
                REFUSED
            );
            result.extend_from_slice(&bytes);
        }
        scope.handoff(|| result)
    };
    tokio::pin!(exchange);
    // No detached connection task. Cancelling the read drops both futures.
    tokio::select! { biased; received = &mut exchange => received, _ = connection => exchange.await }
}
