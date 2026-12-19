//! One bounded checkpoint for a live TUI binding. This is independent of
//! prompt selection and never participates in a conversation fork.
use std::path::Path;

use sakanacode_core::learn::{ProjectCheckpoint, Proposal};
use sakanacode_core::policy::Policy;

const COVERAGE: &str = "Only the latest approved project /learn edit is covered. Shell commands, ordinary file tools and global edits are not tracked.";

#[derive(Default)]
pub(super) enum FileCheckpoints {
    #[default]
    Off,
    On(Option<ProjectCheckpoint>),
}

impl FileCheckpoints {
    pub(super) fn approve(
        &mut self,
        proposal: Proposal,
        id: &str,
        policy: &Policy,
    ) -> anyhow::Result<()> {
        match self {
            Self::Off => proposal.approve(id, policy),
            Self::On(last) => {
                if let Some(checkpoint) = proposal.approve_with_checkpoint(id, policy)? {
                    *last = Some(checkpoint);
                }
                Ok(())
            }
        }
    }

    pub(super) fn command(&mut self, args: &str, cwd: &Path, policy: &Policy) -> String {
        match args {
            "files on" => {
                if matches!(self, Self::Off) {
                    *self = Self::On(None);
                }
                format!("Checkpoint capture is on for this live session. {COVERAGE}")
            }
            "files off" => {
                *self = Self::Off;
                "Checkpoint capture is off; the saved checkpoint was cleared.".into()
            }
            "files" => match self {
                Self::Off => format!(
                    "File checkpoints are off. Use /rewind files on before an edit. {COVERAGE}"
                ),
                Self::On(None) => {
                    format!("No approved project edit has been captured yet. {COVERAGE}")
                }
                Self::On(Some(last)) => format!("{}\n{COVERAGE}", last.preview(cwd, policy)),
            },
            _ => "Usage: /rewind | /rewind files [on|off]".into(),
        }
    }
}
