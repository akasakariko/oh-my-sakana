//! Independent fixed official Anthropic Worker credential and scope.
//! No secondary principal can replace the bound primary OpenAI session.
use super::{project_tree::ProjectGate, PrivateProjectWorktree};
use crate::client::restricted_budget::{anthropic_haiku, SelectedOpenAiSession};
use crate::session::client::{Conversation, IdleScratchBinding};
use std::sync::Arc;
use std::time::Instant;

pub(super) const PROFILE: &str = "anthropic";
pub(super) const MAX_SHARED_TOKENS: u64 = 1_000_000;
pub(super) const PROFILE_LABEL: &str = "builtin/anthropic";
pub(super) fn exact(provider: &str, model: &str) -> bool {
    provider == PROFILE && model == anthropic_haiku::MODEL_ID
}
pub(super) fn required_reservation(total: u64) -> u64 {
    anthropic_haiku::MAX_INPUT_TOKENS + (total / 4).clamp(16, 4096)
}
pub(super) struct AnthropicWorkerGrant {
    credential: String,
    owner: Arc<ProjectGate>,
    session: IdleScratchBinding,
    primary: SelectedOpenAiSession,
    pub(super) until: Instant,
}
impl AnthropicWorkerGrant {
    #[cfg(target_os = "linux")]
    pub(super) fn checked(
        credential: String,
        owner: Arc<ProjectGate>,
        session: IdleScratchBinding,
        primary: SelectedOpenAiSession,
        until: Instant,
    ) -> Self {
        Self {
            credential,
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
    pub(super) fn credential(&self) -> &str {
        &self.credential
    }
}
