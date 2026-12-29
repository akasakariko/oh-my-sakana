//! Native check consent is distinct from project file, provider, generic
//! shell and patch-export approval. Never convert a permit into a mock pass.

use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use tokio_util::sync::CancellationToken;

use super::{is_inside_swarm, Conversation, SwarmHostIntake};
use crate::swarm::{
    BuiltinCheckOffer, BuiltinCheckPermit, BuiltinProjectCheck, NativeCheckOffer,
    NativeCheckPermit, NativeCheckRecipe, NativeCheckRegistration, NativeCheckRegistrationOffer,
    PrivateProjectWorktree,
};

#[allow(
    clippy::multiple_inherent_impl,
    reason = "independent native checker approval lifecycle"
)]
impl SwarmHostIntake {
    fn current_check_session(
        &self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
    ) -> Result<()> {
        ensure!(
            !is_inside_swarm()
                && tree.current_for(conversation)
                && self
                    .project_owner
                    .as_ref()
                    .is_some_and(|owner| tree.owned_by(owner)),
            "native check session or project authority changed"
        );
        Ok(())
    }

    fn next_native_check_code(&mut self) -> Result<String> {
        self.scratch_serial = self
            .scratch_serial
            .checked_add(1)
            .context("native check confirmations exhausted; reopen OMS")?;
        let code = rand::Rng::gen_range(&mut rand::thread_rng(), 0..1_000_000u32);
        Ok(format!("{code:06}{}", self.scratch_serial))
    }

    /// The declared host built-in checker is a separate release authority.
    /// Only the independently user-selected immutable recipes can enter;
    /// no model command, broad shell policy or test fixture can enroll itself.
    pub(in crate::swarm) fn prepare_builtin_project_check(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        recipe: BuiltinProjectCheck,
    ) -> Result<BuiltinCheckOffer> {
        self.epoch = Arc::new(());
        self.current_check_session(conversation, tree)?;
        let code = self.next_native_check_code()?;
        BuiltinCheckOffer::bind(tree, conversation, recipe, Arc::clone(&self.epoch), code)
    }

    pub(in crate::swarm) fn confirm_builtin_project_check(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: BuiltinCheckOffer,
        code: &str,
        expires: std::time::Instant,
        cancel: &CancellationToken,
    ) -> Result<BuiltinCheckPermit> {
        let same_epoch = Arc::ptr_eq(&self.epoch, &offer.epoch);
        self.epoch = Arc::new(());
        ensure!(
            same_epoch && !cancel.is_cancelled(),
            "built-in checker offer is no longer current"
        );
        self.current_check_session(conversation, tree)?;
        offer.confirm(tree, conversation, code, expires, cancel)
    }

    /// Separately approve the fixed trusted executable registration. The
    /// offer exposes metadata only, before opening any executable file.
    pub fn prepare_native_check_registration(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        recipe: NativeCheckRecipe,
    ) -> Result<NativeCheckRegistrationOffer> {
        self.epoch = Arc::new(());
        ensure!(
            cfg!(test),
            "native checker executable registry and isolation are not enrolled"
        );
        self.current_check_session(conversation, tree)?;
        let code = self.next_native_check_code()?;
        NativeCheckRegistrationOffer::bind(
            tree,
            conversation.session_id(),
            recipe,
            Arc::clone(&self.epoch),
            code,
        )
    }

    /// Capture the fixed executable identity only after the direct native
    /// registration confirmation. A failed attempt retires the challenge.
    pub fn confirm_native_check_registration(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: NativeCheckRegistrationOffer,
        typed_code: &str,
    ) -> Result<NativeCheckRegistration> {
        self.confirm_native_check_registration_scoped(conversation, tree, offer, typed_code, None)
    }

    pub(super) fn confirm_native_check_registration_scoped(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: NativeCheckRegistrationOffer,
        typed_code: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<NativeCheckRegistration> {
        let same_epoch = Arc::ptr_eq(&self.epoch, &offer.epoch);
        self.epoch = Arc::new(());
        ensure!(
            same_epoch && cfg!(test),
            "native check registration offer is no longer current"
        );
        self.current_check_session(conversation, tree)?;
        let registration = offer.confirm(tree, conversation, typed_code, cancel)?;
        self.current_check_session(conversation, tree)?;
        Ok(registration)
    }

    /// Prepare a one-use native challenge for an opaque, host-enrolled
    /// exact executable/arguments recipe. No release executable registry
    /// currently exists, and an ordinary shell command cannot register one.
    pub fn prepare_native_project_check(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        registration: NativeCheckRegistration,
    ) -> Result<NativeCheckOffer> {
        self.prepare_native_project_check_scoped(conversation, tree, registration, None)
    }

    pub(super) fn prepare_native_project_check_scoped(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        registration: NativeCheckRegistration,
        cancel: Option<&CancellationToken>,
    ) -> Result<NativeCheckOffer> {
        self.epoch = Arc::new(());
        ensure!(
            cfg!(test),
            "native checker executable registry and isolation are not enrolled"
        );
        self.current_check_session(conversation, tree)?;
        let code = self.next_native_check_code()?;
        let offer = NativeCheckOffer::bind(
            tree,
            conversation,
            registration,
            Arc::clone(&self.epoch),
            code,
            cancel,
        )?;
        self.current_check_session(conversation, tree)?;
        Ok(offer)
    }

    /// A challenge can be consumed only by the same current host/session/run
    /// and unchanged private revision. Any confirmation attempt retires it.
    pub fn confirm_native_project_check(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: NativeCheckOffer,
        typed_code: &str,
    ) -> Result<NativeCheckPermit> {
        self.confirm_native_project_check_scoped(conversation, tree, offer, typed_code, None)
    }

    pub(super) fn confirm_native_project_check_scoped(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: NativeCheckOffer,
        typed_code: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<NativeCheckPermit> {
        let same_epoch = Arc::ptr_eq(&self.epoch, &offer.epoch);
        self.epoch = Arc::new(());
        ensure!(
            same_epoch && cfg!(test),
            "native check offer is no longer current"
        );
        self.current_check_session(conversation, tree)?;
        let permit = offer.confirm(
            tree,
            conversation,
            Arc::clone(&self.epoch),
            typed_code,
            cancel,
        )?;
        self.current_check_session(conversation, tree)?;
        Ok(permit)
    }

    /// Escape, resize, another native prompt or a session transition cannot
    /// leave an old checker challenge or permit active.
    pub fn cancel_native_project_check(&mut self) {
        self.epoch = Arc::new(());
    }

    /// Consume the exact one-use native check consent. No executor is
    /// enrolled, so no command starts, output directory is created or native
    /// completion receipt is produced—even when the consent itself is valid.
    pub fn begin_native_project_check(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        permit: NativeCheckPermit,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.consume_native_check_permit(conversation, tree, permit, cancel)?;
        anyhow::bail!(
            "native exact-source/private-output executor is not enrolled; no check started"
        )
    }
    // The release public method still refuses to execute after the scoped
    // lifecycle. Only a test-only typed checker may continue to a synthetic
    // job. A future real backend needs its own joined restrictive receipt.
    pub(super) fn consume_native_check_permit(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        permit: NativeCheckPermit,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let same_epoch = Arc::ptr_eq(&self.epoch, &permit.epoch);
        self.epoch = Arc::new(());
        ensure!(
            same_epoch && cfg!(test),
            "native check permit is no longer current"
        );
        self.current_check_session(conversation, tree)?;
        permit.admit_once(tree, conversation, cancel)?;
        self.current_check_session(conversation, tree)?;
        ensure!(!cancel.is_cancelled(), "native check cancelled");
        Ok(())
    }
}
