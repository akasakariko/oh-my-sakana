//! A validated headless continuation owns the existing writer throughout
//! client preparation, replay and submission. Dropping it only releases the lock.

use cap_std::fs::Dir;
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{ensure, Context as _, Result};

use super::{restore, trusted_repos, Session};
use crate::agent::AgentState;
use crate::client::message::Message;
use crate::transcript::{self, ContextObservation, Record, Transcript};

/// Sidecars belonging to one validated session directory and ID.
#[derive(Clone, Debug)]
pub struct SessionSidecars {
    dir: Arc<Dir>,
    id: String,
}

impl SessionSidecars {
    /// Open/create this session's append-only native event log, without
    /// resolving the workspace again. No other filename is accepted.
    ///
    /// # Errors
    /// Returns an error if this regular file cannot be safely opened.
    pub fn open_events(&self) -> Result<std::fs::File> {
        use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
        let name = format!("{}.events.jsonl", self.id);
        let mut options = cap_std::fs::OpenOptions::new();
        options.append(true).create(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
        let f = self.dir.open_with(name, &options)?;
        let meta = f.metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "invalid session event log"
        );
        Ok(f.into_std())
    }

    pub(crate) fn write_state(&self, state: &crate::middleware::MiddlewareState) -> io::Result<()> {
        let name = format!("{}.middleware-state.json", self.id);
        if state.is_empty() {
            return match self.dir.remove_file(&name) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        crate::pathutils::write_atomic_in_dir(
            &self.dir,
            Path::new(&name),
            &serde_json::to_vec(state)?,
        )
    }
}

/// A locked, validated history ready for one unattended turn.
pub struct HeadlessResume {
    id: String,
    project: PathBuf,
    parents: Arc<crate::project_instructions::RuleSnapshot>,
    files: SessionSidecars,
    transcript: Transcript,
    history: Vec<Message>,
    state: crate::middleware::MiddlewareState,
    accepted: VecDeque<String>,
    observed: Option<ContextObservation>,
}

impl HeadlessResume {
    /// Acquire and validate an existing transcript before contacting a provider.
    ///
    /// # Errors
    /// Untrusted projects, missing/busy files, damaged records and queued input
    /// fail closed without opening an engine or changing the source session.
    pub fn open(cwd: &Path, id: &str, catalog_ref: &str) -> Result<Self> {
        let project = cwd.canonicalize()?;
        let parents = trusted_repos::ensure_trusted(&project, id)?;
        let (transcript, text, state, dir) = Transcript::existing(&project, id)?;
        // A syntactically valid final object is still unsafe to append to if
        // the previous writer did not finish its newline.
        ensure!(
            text.ends_with('\n'),
            "session {id} has an incomplete final record"
        );
        let (records, observed) = transcript::parse_for_resume(&text, Some(catalog_ref))
            .map_err(|_| anyhow::anyhow!("session {id} has a damaged transcript"))?;
        ensure!(
            records
                .iter()
                .any(|r| matches!(r, Record::Message {message, ..} if message.is_user_input())),
            "session has no saved user turn"
        );
        let (history, queue, accepted) = restore(records);
        ensure!(
            queue.is_empty(),
            "session has queued input; resolve it interactively before headless resume"
        );
        Ok(Self {
            id: id.to_owned(),
            project,
            parents,
            files: SessionSidecars {
                dir: Arc::new(dir),
                id: id.to_owned(),
            },
            transcript,
            history,
            accepted,
            state,
            observed,
        })
    }

    pub(super) fn approved_rules(&self) -> Arc<crate::project_instructions::RuleSnapshot> {
        Arc::clone(&self.parents)
    }

    /// Keep sidecar I/O in the same directory as the acquired writer.
    pub fn sidecars(&self) -> SessionSidecars {
        self.files.clone()
    }

    pub(super) fn into_session(self, agent: Arc<AgentState>) -> Result<Session> {
        let row = agent
            .session_store()
            .context("no session index")?
            .get(&self.id)?
            .context("missing indexed session")?;
        let key = agent
            .client()
            .provider_key()
            .context("no provider identity")?;
        ensure!(
            self.project == agent.cwd().canonicalize()?
                && row.project == self.project
                && row.provider.as_deref() == Some(key)
                && agent.client().model_id() == Some(row.model.as_str()),
            "session workspace or destination changed"
        );
        // A legacy workspace can resume here without first opening a fresh transcript.
        transcript::protect_workspace_records(&self.project);
        Ok(Session::resume_parts(
            self.id,
            Arc::new(self.transcript),
            agent,
            (self.history, Vec::new(), self.accepted),
            self.observed,
            Some((self.files, self.state)),
        ))
    }
}
