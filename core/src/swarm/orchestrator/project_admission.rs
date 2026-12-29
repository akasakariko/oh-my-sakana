//! Native project-tree admission. Same idle, confined session stamp and
//! one-use host challenge as scratch, with a separate explicit manifest.

use super::{is_inside_swarm, Conversation, SwarmHostIntake};
use crate::swarm::project_tree::{ProjectGate, ProjectOwner};
use crate::swarm::{
    ApprovedProjectPatch, PrivateProjectOffer, PrivateProjectPatchOffer, PrivateProjectWorktree,
    ProjectSelection, ReviewedProjectPatch,
};
use anyhow::{ensure, Context, Result};
use std::sync::Arc;
use std::time::Instant;

#[allow(
    clippy::multiple_inherent_impl,
    reason = "native project workspace admission is kept separate"
)]
impl SwarmHostIntake {
    #[cfg(target_os = "linux")]
    pub(in crate::swarm) fn london_owner(
        &self,
        tree: &PrivateProjectWorktree,
    ) -> Result<Arc<ProjectGate>> {
        let owner = self
            .project_owner
            .as_ref()
            .filter(|owner| tree.owned_by(owner))
            .context("no current private project owner for the secondary account check")?;
        Ok(Arc::clone(&owner.0))
    }

    /// Prepare only the selected names and project binding. No file contents,
    /// filesystem working tree, worker, or account is accessed yet.
    pub fn prepare_project_worktree(
        &mut self,
        conversation: &Conversation,
        selection: ProjectSelection,
    ) -> Result<PrivateProjectOffer> {
        self.discard_pending();
        PrivateProjectWorktree::ensure_supported_platform()?;
        ensure!(
            !is_inside_swarm(),
            "recursive project swarms are not permitted"
        );
        let binding = conversation.idle_scratch_binding().context(
            "private project worktree requires an idle confined workspace-write session",
        )?;
        ensure!(
            selection.files().iter().all(|name| {
                let path = binding.cwd.join(name);
                binding.policy.check_read(&path) && binding.policy.check_write(&path)
            }),
            "project file is outside the current confined policy"
        );
        let placement = PrivateProjectWorktree::prepare_placement(&binding)?;
        let code = rand::Rng::gen_range(&mut rand::thread_rng(), 0..1_000_000u32);
        self.scratch_serial = self
            .scratch_serial
            .checked_add(1)
            .context("private project confirmations exhausted; reopen OMS")?;
        Ok(PrivateProjectOffer {
            epoch: Arc::clone(&self.epoch),
            binding,
            session: conversation.session_id().to_owned(),
            selection,
            placement,
            code: format!("{code:06}{}", self.scratch_serial),
        })
    }

    /// Only the native surface may consume this one-use confirmation. It
    /// covers the explicitly selected *current working-copy* files, not
    /// credentials, other paths, paid model calls, or writing to the checkout.
    pub fn confirm_project_worktree(
        &mut self,
        offer: PrivateProjectOffer,
        typed_code: &str,
        conversation: &Conversation,
        expires: Instant,
    ) -> Result<PrivateProjectWorktree> {
        let current = || {
            !is_inside_swarm()
                && offer.session == conversation.session_id()
                && conversation
                    .idle_scratch_binding()
                    .is_some_and(|now| offer.binding.same_as(&now))
                && Instant::now() < expires
        };
        let correct_epoch = Arc::ptr_eq(&offer.epoch, &self.epoch);
        self.discard_pending();
        ensure!(
            correct_epoch && current() && offer.code == typed_code,
            "private project confirmation expired, changed or did not match"
        );
        // Keep the inventory even when staging fails or the run is revoked.
        // This metadata is retained only after exact native user approval.
        self.project_retention = Some(offer.placement.retention());
        let gate = ProjectGate::new();
        let mut worktree = PrivateProjectWorktree::capture(
            &offer.binding,
            &offer.selection,
            Arc::clone(&gate),
            offer.placement,
        )?;
        ensure!(current(), "project session changed during capture");
        worktree.bind_origin(offer.binding, offer.session);
        self.project_owner = Some(ProjectOwner(gate));
        Ok(worktree)
    }

    /// Native-only approximate ownership inventory for the explicitly
    /// confirmed temporary parent; never provide these paths to roles.
    pub fn take_project_retention_update(&self) -> Vec<(std::path::PathBuf, &'static str)> {
        self.project_retention.as_ref().map_or_else(
            Vec::new,
            crate::swarm::project_tree::retention::RetentionLedger::take_unreported,
        )
    }

    /// Native user entry while the separate provider enrollment is still
    /// absent. Create a real scoped worktree, report the precise blocker,
    /// and hold that owner instead of fabricating a worker run.
    #[allow(
        clippy::too_many_arguments,
        reason = "same native approval boundary as scratch, with manifest, prompt and limits"
    )]
    pub fn confirm_project_preview(
        &mut self,
        offer: PrivateProjectOffer,
        typed_code: &str,
        conversation: &Conversation,
        expires: Instant,
        prompt: String,
        overrides: super::SwarmRunOverrides,
    ) -> Result<super::SwarmHandle> {
        let request = super::SwarmRequest {
            prompt,
            cwd: offer.binding.cwd.clone(),
            policy: offer.binding.policy.clone(),
            session_model: "not used (private project)".into(),
            session_effort: None,
            web_search: false,
            user_config: super::SwarmUserConfig::default(),
            overrides,
            frontend_name: "oms-cli-swarm-project".into(),
            frontend_version: String::new(),
        };
        let (preset, limits) = super::resolve_limits(&request.user_config, &request.overrides)?;
        let tree = self.confirm_project_worktree(offer, typed_code, conversation, expires)?;
        let reason = format!("Private worktree staged at revision 0 ({} selected files); no workers started; full project role routing and native exact-source checker enrollment are unavailable; no files applied", tree.selected_files().len());
        let mut handle = super::spawn_terminal_handle(
            tree.run_id().to_owned(),
            request,
            preset,
            limits,
            None,
            super::SwarmOutcome::Blocked {
                reason: reason.clone(),
            },
            reason,
            None,
        );
        handle.project_tree = Some(tree);
        Ok(handle)
    }

    /// Native trusted route only. No release code can mint the required
    /// account/disclosure/budget enrollment or check executor yet. Accepting
    /// public workspace consent alone still takes the blocked preview.
    pub fn start_authorized_project(
        &self,
        conversation: &Conversation,
        tree: PrivateProjectWorktree,
        route: super::AuthorizedProjectRoute,
        prompt: String,
        overrides: super::SwarmRunOverrides,
    ) -> Result<super::SwarmHandle> {
        self.start_authorized_project_with_config(
            conversation,
            tree,
            route,
            prompt,
            overrides,
            super::SwarmUserConfig::default(),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "same resolved native project and explicit user policy"
    )]
    pub(super) fn start_authorized_project_with_config(
        &self,
        conversation: &Conversation,
        tree: PrivateProjectWorktree,
        route: super::AuthorizedProjectRoute,
        prompt: String,
        overrides: super::SwarmRunOverrides,
        config: super::SwarmUserConfig,
    ) -> Result<super::SwarmHandle> {
        ensure!(
            !is_inside_swarm()
                && tree.current_for(conversation)
                && self
                    .project_owner
                    .as_ref()
                    .is_some_and(|owner| tree.owned_by(owner)),
            "private project owner or session changed"
        );
        let assignments = route.assignments.clone();
        let request = super::SwarmRequest {
            prompt,
            cwd: std::path::PathBuf::from("private-project"),
            policy: crate::policy::Policy::strict(),
            session_model: assignments.session_model.clone(),
            session_effort: None,
            web_search: false,
            user_config: config,
            overrides,
            frontend_name: "oms-cli-swarm-private".into(),
            frontend_version: String::new(),
        };
        let (preset, limits) = super::resolve_limits(&request.user_config, &request.overrides)?;
        let project = super::ProjectExecution::new(tree, route, limits.token_budget)?;
        let backend = Arc::clone(&project) as Arc<dyn super::SwarmBackend>;
        super::start_swarm_scoped(request, preset, limits, assignments, backend, Some(project))
    }

    /// Stage confirmation for the exact reviewed bytes. A new native offer
    /// invalidates any previous unconsumed one without reopening the run.
    pub fn prepare_project_patch_export(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        reviewed: &ReviewedProjectPatch,
    ) -> Result<PrivateProjectPatchOffer> {
        self.epoch = Arc::new(());
        ensure!(
            self.project_owner
                .as_ref()
                .is_some_and(|owner| tree.owned_by(owner))
                && tree.current_for(conversation),
            "private project owner or session changed"
        );
        tree.check_reviewed(reviewed)?;
        let (destination_name, destination) = tree.prepare_export()?;
        let code = rand::Rng::gen_range(&mut rand::thread_rng(), 0..1_000_000u32);
        self.scratch_serial = self
            .scratch_serial
            .checked_add(1)
            .context("private project confirmations exhausted; reopen OMS")?;
        Ok(PrivateProjectPatchOffer {
            epoch: Arc::clone(&self.epoch),
            reviewed: reviewed.for_offer(),
            code: format!("{code:06}{}", self.scratch_serial),
            destination_name,
            destination,
        })
    }

    /// Cancel a not-yet-written export without revoking its reviewed work.
    /// A different session/revocation still retires the project owner.
    pub fn cancel_project_patch_export(&mut self) {
        self.epoch = Arc::new(());
    }

    pub fn can_retry_project_patch_export(
        &self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        reviewed: &ReviewedProjectPatch,
    ) -> bool {
        self.project_owner
            .as_ref()
            .is_some_and(|owner| tree.owned_by(owner))
            && tree.current_for(conversation)
            && tree.check_reviewed(reviewed).is_ok()
    }

    /// The native display owner must show the full immutable patch and accept
    /// current direct input. No original checkout write or Git action exists.
    pub fn confirm_project_patch_export(
        &mut self,
        conversation: &Conversation,
        tree: &PrivateProjectWorktree,
        offer: PrivateProjectPatchOffer,
        typed_code: &str,
        expires: Instant,
    ) -> Result<ApprovedProjectPatch> {
        let correct_epoch = Arc::ptr_eq(&self.epoch, &offer.epoch);
        self.epoch = Arc::new(());
        ensure!(
            correct_epoch
                && Instant::now() < expires
                && offer.code == typed_code
                && self
                    .project_owner
                    .as_ref()
                    .is_some_and(|owner| tree.owned_by(owner))
                && tree.current_for(conversation),
            "project patch confirmation expired, changed or did not match"
        );
        tree.confirm_export(offer)
    }
}
