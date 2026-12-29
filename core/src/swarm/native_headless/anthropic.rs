//! Separately approve the one existing fixed official account model GET.
//! The very same credential is retained for later one-use Worker approvals.
use super::{
    trusted_tty::{ConfirmedInput, TrustedTty},
    ApprovalView, Wire,
};
use crate::client::restricted_budget::{
    anthropic_haiku, verify_anthropic_model_metadata, SelectedOpenAiSession,
};
use crate::session::client::{Conversation, IdleScratchBinding};
use crate::swarm::{
    anthropic_role::{AnthropicWorkerGrant, PROFILE_LABEL},
    project_tree::ProjectGate,
    PrivateProjectWorktree, SwarmHostIntake,
};
use anyhow::{ensure, Context, Result};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

struct View {
    code: String,
    source: &'static str,
}
impl ApprovalView for View {
    fn code(&self) -> &str {
        &self.code
    }
    fn lines(&self) -> Vec<String> {
        vec![
            "Separate read-only official Anthropic account model approval".into(),
            format!("Existing selected secondary profile: {PROFILE_LABEL}. Pinned local credential source: {}.", self.source),
            format!("GET {}", anthropic_haiku::MODEL_METADATA_URL),
            "Verify this exact model ID, 200000 maximum input tokens and 64000 maximum output tokens; no alternate account, endpoint or model discovery.".into(),
            "Only authenticated model metadata; no project files, task, prompt or primary credential. No generation is approved. This is not proof of billing identity or spend.".into(),
            "Every later foreign Worker disclosure and generation needs a new, complete native approval; same selected credential only.".into(),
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
    // The actual synchronous HTTP enqueue must run under the owner and
    // current primary-session publication gates, not merely a pre-check.
    fn enqueue(&self, send: &mut dyn FnMut()) -> Result<(), &'static str> {
        const DENIED: &str = "secondary account metadata approval expired or revoked";
        self.tty
            .current(self.input, self.stop, None)
            .map_err(|_| DENIED)?;
        let owner = self.owner.live().map_err(|_| DENIED)?;
        let result = self.conversation.with_counted_swarm_handoff(
            self.binding,
            self.primary,
            self.input.expires,
            send,
        );
        drop(owner);
        result.ok_or(DENIED)
    }

    fn check(&self) -> Result<()> {
        self.tty.current(self.input, self.stop, None)?;
        ensure!(
            self.conversation
                .idle_scratch_binding()
                .is_some_and(|now| self.binding.same_as(&now)),
            "secondary account approval no longer belongs to this idle session"
        );
        let owner = self.owner.live()?;
        let current = self.conversation.with_counted_swarm_handoff(
            self.binding,
            self.primary,
            self.input.expires,
            || (),
        );
        drop(owner);
        current.context("secondary account approval expired or revoked")
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "independent native metadata approval binds the exact existing account, held project/session and trusted tty"
)]
pub(super) async fn authorize(
    tty: &TrustedTty,
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
    profile: &crate::providers::Provider,
    stop: &watch::Receiver<bool>,
    wire: &Wire,
) -> Result<()> {
    // The only supported issuer is this native foreground path.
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
    let (credential, source) = profile
        .native_anthropic_worker_key()?
        .filter(|(key, _)| !key.trim().is_empty())
        .context("selected official Anthropic credential unavailable; no request")?;
    let view = View {
        source,
        code: rand::Rng::gen_range(
            &mut rand::thread_rng(),
            1_000_000_000_000u64..=9_999_999_999_999u64,
        )
        .to_string(),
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
    scope.check()?;
    let cancel = CancellationToken::new();
    let mut stop = stop.clone();
    let deadline = input.expires.min(Instant::now() + Duration::from_secs(12));
    let f = async {
        match wire {
            Wire::Official => {
                verify_anthropic_model_metadata(&credential, &cancel, |send| scope.enqueue(send))
                    .await
            }
            #[cfg(test)]
            Wire::LocalAnthropic { anthropic, .. } => {
                anthropic
                    .verify_anthropic_model_metadata_fixture(&credential, &cancel, |send| {
                        scope.enqueue(send)
                    })
                    .await
            }
            #[cfg(test)]
            _ => Err("no authorized local Anthropic fixture; no request"),
        }
    };
    let result = tokio::select! {
        biased;
        () = super::wait_for_stop(&mut stop) => Err(super::ApprovalFailure::Cancelled.into()),
        () = owner.revocation().cancelled() => Err(anyhow::anyhow!("secondary account project revoked")),
        () = binding.native_revocation().cancelled() => Err(anyhow::anyhow!("secondary account session revoked")),
        () = tokio::time::sleep_until(deadline.into()) => Err(anyhow::anyhow!("secondary account metadata timed out; no role sent")),
        result = f => result.map_err(anyhow::Error::msg),
    };
    cancel.cancel();
    result?;
    scope.check()?;
    let grant = AnthropicWorkerGrant::checked(
        credential,
        owner,
        binding,
        primary,
        Instant::now() + Duration::from_secs(600),
    );
    ensure!(
        grant.current(conversation, tree),
        "secondary account or private owner changed"
    );
    host.anthropic_worker = Some(Arc::new(grant));
    Ok(())
}
