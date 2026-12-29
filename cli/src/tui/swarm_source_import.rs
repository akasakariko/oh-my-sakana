//! Native host-only handoff for an already privately anchored snapshot. The
//! released slash/application deliberately has no issuer of this input. A
//! workspace root, config field or a chat message is not such an anchor.
#![cfg_attr(not(test), allow(dead_code))]

use anyhow::{ensure, Context, Result};
use crossterm::event::Event as TermEvent;
use oms_worktree::private_snapshot::{PrivateObjectSnapshot, SelectedFile};
use sakanacode_core::{
    session::client::Conversation,
    swarm::{
        CommittedGitObjects, PrivateSourceImportOffer, PrivateSourceImportReceipt,
        PrivateSourceSelection, SwarmHandle, SwarmHostIntake,
    },
};
use tokio::{sync::mpsc, time::Instant};

use super::{
    swarm_consent::{self, Decision},
    terminal::{AltScreen, RestoredApprovalScreen},
};

/// Constructed only from a separate host-owned Git capability and exact
/// selection supplied by trusted native code. This adapter never opens a
/// repository, obtains paths from conversation text, or picks project files.
pub(super) struct PendingPrivateSource<'a> {
    source: PrivateObjectSnapshot,
    selected: Vec<SelectedFile>,
    offer: PrivateSourceImportOffer,
    can_read: &'a dyn Fn(&str) -> bool,
}

/// The exact current native binding whose saved approval is being resolved.
pub(super) struct LiveSourceSession<'a> {
    pub(super) host: &'a SwarmHostIntake,
    pub(super) handle: &'a SwarmHandle,
    pub(super) convo: &'a Conversation,
}

impl<'a> PendingPrivateSource<'a> {
    pub(super) fn prepare(
        host: &mut SwarmHostIntake,
        handle: &SwarmHandle,
        convo: &Conversation,
        source: PrivateObjectSnapshot,
        selected: Vec<SelectedFile>,
        can_read: &'a dyn Fn(&str) -> bool,
    ) -> Result<Self> {
        ensure!(selected.len() <= 4, "too many private source files");
        let selection = PrivateSourceSelection::from_host_manifest(
            source.commit().full_hex(),
            selected
                .iter()
                .map(|f| (f.name().to_owned(), f.blob().full_hex()))
                .collect(),
        )?;
        ensure!(
            selected.iter().all(|f| can_read(f.name())),
            "private source file is outside the current native read scope"
        );
        let offer = host.prepare_private_source_import(handle, convo, selection)?;
        Ok(Self {
            source,
            selected,
            offer,
            can_read,
        })
    }

    // The real modal remains unreachable until there is a trusted source issuer.
    #[allow(dead_code)]
    pub(super) async fn review(
        &self,
        screen: &mut AltScreen,
        convo: &mut Conversation,
        input: &mut mpsc::UnboundedReceiver<TermEvent>,
        continued: &mut Option<mpsc::Receiver<()>>,
    ) -> Result<Decision> {
        swarm_consent::review(screen, &self.offer, convo, input, continued).await
    }

    /// Like scratch consent, require actual restoration proof as well as the
    /// correctly painted key input. The UI owner must drain/invalidate stray
    /// input and set `invalidated` on ordinary activity, resize or resume.
    pub(super) fn finish(
        self,
        live: LiveSourceSession<'_>,
        review: Decision,
        restored: std::io::Result<RestoredApprovalScreen>,
        current_size: Option<(u16, u16)>,
        invalidated: bool,
    ) -> Result<PrivateSourceImportReceipt> {
        let LiveSourceSession {
            host,
            handle,
            convo,
        } = live;
        let _restored =
            restored.context("private source consent screen restoration was not confirmed")?;
        let Decision::Confirmed {
            code,
            geometry,
            expires,
        } = review
        else {
            anyhow::bail!("private source was not approved")
        };
        ensure!(
            swarm_consent::confirmation_is_current(
                geometry,
                current_size,
                expires,
                Instant::now(),
                invalidated
            ),
            "private source consent no longer matches the painted selection"
        );
        let permit = host.confirm_private_source_import(
            handle,
            convo,
            self.offer,
            &code,
            expires.into_std(),
        )?;
        let capsule = {
            let can_capture = |name: &str| {
                host.recheck_private_source_import(handle, convo, &permit)
                    .is_ok()
                    && (self.can_read)(name)
            };
            let approved = self.source.approve_host_selection(
                self.source.commit(),
                self.selected,
                &can_capture,
            )?;
            self.source.capture(approved, &can_capture)?
        };
        // The byte handoff remains inside the anchored reader's current
        // authority; the broker independently compares its exact held run,
        // session and revision and commits/readbacks in one transaction.
        self.source.handoff(capsule, self.can_read, |verified| {
            let ids: Vec<_> = verified
                .files()
                .map(|(name, oid, bytes)| (name, oid.full_hex(), bytes))
                .collect();
            let entries: Vec<_> = ids
                .iter()
                .map(|(name, id, bytes)| (*name, id.as_str(), *bytes))
                .collect();
            let (commit_body, path_trees) = verified.membership_objects();
            let path_trees: Vec<_> = path_trees.collect();
            host.accept_verified_private_source(
                handle,
                convo,
                permit,
                &verified.commit().full_hex(),
                &entries,
                CommittedGitObjects {
                    commit_body,
                    path_trees: &path_trees,
                },
            )
        })?
    }
}

#[cfg(all(test, unix))]
mod tests;
