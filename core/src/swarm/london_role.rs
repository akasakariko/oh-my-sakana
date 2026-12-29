//! Finite detached secondary account for the native counted Worker.
//!
//! Unlike a model name, local allow-list, AWS bearer, or successful control
//! response, the registration represents an independently established,
//! inference-only principal that cannot enable Marketplace subscriptions.
//! There is no production issuer for that guarantee. A release build cannot
//! reach a London control or model endpoint from any user setting.

use super::project_tree::ProjectGate;
use super::PrivateProjectWorktree;
use crate::client::restricted_budget::SelectedOpenAiSession;
use crate::session::client::{Conversation, IdleScratchBinding};
use std::sync::Arc;
use std::time::Instant;

pub(super) const PROFILE: &str = "bedrock-eu-west-2";
pub(super) fn exact(provider: &str, model: &str) -> bool {
    provider == PROFILE && model == crate::client::restricted_budget::bedrock_london::MODEL_ID
}

/// Opaque independently selected recipient. A label is for direct display,
/// not proof of a remote account number, permissions or billing identity.
pub(super) struct LondonRegistration {
    label: String,
    #[cfg(all(test, target_os = "linux"))]
    pub(super) carrier: crate::client::restricted_budget::NativeRoleFixture,
    #[cfg(all(test, target_os = "linux"))]
    pub(super) synthetic_bearer: String,
}

impl LondonRegistration {
    pub(super) fn label(&self) -> &str {
        &self.label
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn synthetic(
        label: &str,
        bearer: &str,
        carrier: crate::client::restricted_budget::NativeRoleFixture,
    ) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(
            (1..=48).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                && label.starts_with("fixture-"),
            "invalid synthetic profile label"
        );
        anyhow::ensure!(
            (1..=128).contains(&bearer.len())
                && bearer
                    .strip_prefix("oms199-fixture-london-")
                    .is_some_and(|s| !s.is_empty()
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))),
            "invalid synthetic London credential"
        );
        Ok(Arc::new(Self {
            label: label.to_owned(),
            synthetic_bearer: bearer.to_owned(),
            carrier,
        }))
    }
}

/// Read-only preflight receipt bound to this owner, primary session and
/// separately registered, finite secondary identity. Still not consent to
/// send a count or invoke: each exact scoped Worker needs a new challenge.
pub(super) struct LondonWorkerGrant {
    pub(super) registration: Arc<LondonRegistration>,
    owner: Arc<ProjectGate>,
    session: IdleScratchBinding,
    primary: SelectedOpenAiSession,
    pub(super) until: Instant,
}

impl LondonWorkerGrant {
    #[cfg(target_os = "linux")]
    pub(super) fn from_checked(
        checked: super::native_headless::london::CheckedAccount,
        owner: Arc<ProjectGate>,
        session: IdleScratchBinding,
        primary: SelectedOpenAiSession,
    ) -> Self {
        let (registration, until) = checked.into_parts();
        Self {
            registration,
            owner,
            session,
            primary,
            until,
        }
    }

    pub(super) fn current(
        &self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
    ) -> bool {
        Instant::now() < self.until
            && !self.owner.revocation().is_cancelled()
            && tree.owns_gate(&self.owner)
            && tree.current_for(conversation)
            && conversation
                .idle_scratch_binding()
                .is_some_and(|now| self.session.same_as(&now))
            && conversation.counted_swarm_session().as_ref() == Some(&self.primary)
    }
}
