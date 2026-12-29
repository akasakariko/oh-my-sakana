//! One volatile JSON document per live session binding. A ticket holds data,
//! not a session, VM, file handle or permission. Replacing the allocation
//! invalidates every older ticket (including reset from {} to {}).
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{ensure, Context, Result};
use tokio_util::sync::CancellationToken;

pub(crate) struct CodeState(Mutex<Option<Arc<str>>>);

impl Default for CodeState {
    fn default() -> Self {
        Self(Mutex::new(Some(Arc::from("{}"))))
    }
}

impl CodeState {
    pub(crate) fn snapshot(&self, cancel: &CancellationToken) -> Result<Arc<str>> {
        let current = self.0.lock().unwrap();
        ensure!(
            !cancel.is_cancelled(),
            crate::error::ToolCancelled("code cancelled")
        );
        current.clone().context("code state binding has ended")
    }

    pub(crate) fn replace(
        &self,
        previous: Option<&Arc<str>>,
        value: Arc<str>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut slot = self.0.lock().unwrap();
        ensure!(
            !cancel.is_cancelled(),
            crate::error::ToolCancelled("code cancelled")
        );
        let current = slot.as_ref().context("code state binding has ended")?;
        ensure!(
            previous.is_none_or(|expected| Arc::ptr_eq(current, expected)),
            "code state changed during execution; retry"
        );
        *slot = Some(value);
        Ok(())
    }

    pub(crate) fn close(&self) {
        *self.0.lock().unwrap() = None;
    }
}

/// Only the built-in code tool can stage a change. The session settles it
/// after the outer result's filters/limits; a dropped call just drops its proposal.
pub(crate) struct CodeCall {
    pub(crate) store: Arc<CodeState>,
    pending: OnceLock<Mutation>,
}

struct Mutation {
    previous: Option<Arc<str>>,
    value: Arc<str>,
    deadline: Option<tokio::time::Instant>,
}

impl CodeCall {
    pub(crate) fn new(store: &Arc<CodeState>) -> Self {
        Self {
            store: Arc::clone(store),
            pending: OnceLock::new(),
        }
    }

    pub(crate) fn stage(
        &self,
        previous: Option<Arc<str>>,
        value: Arc<str>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<()> {
        ensure!(
            self.pending
                .set(Mutation {
                    previous,
                    value,
                    deadline
                })
                .is_ok(),
            "duplicate code state update"
        );
        Ok(())
    }

    pub(crate) fn settle(&self, clean: bool, cancel: &CancellationToken) -> Result<()> {
        let Some(update) = self.pending.get() else {
            return Ok(());
        };
        ensure!(
            !cancel.is_cancelled(),
            crate::error::ToolCancelled("code cancelled")
        );
        ensure!(clean, "code result was filtered; state not saved");
        ensure!(
            update
                .deadline
                .is_none_or(|d| tokio::time::Instant::now() < d),
            "code timed out"
        );
        self.store
            .replace(update.previous.as_ref(), Arc::clone(&update.value), cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::policy::Policy;
    use crate::session::Session;

    #[tokio::test]
    async fn reset_race_cancel_and_permission_rebind_reject_old_completions() {
        let root = tempfile::tempdir().unwrap();
        let profile = |policy| {
            Arc::new(AgentState::new(LlmClient::new_null(), root.path()).with_policy(policy))
        };
        let first = Session::new("state-rebind", profile(Policy::full_access()));
        let data = &first.code_state;
        let token = CancellationToken::new();
        let original = data.snapshot(&token).unwrap();
        data.replace(None, Arc::from("{}"), &token).unwrap();
        assert!(data
            .replace(Some(&original), Arc::from("{}"), &token)
            .is_err());
        let current = data.snapshot(&token).unwrap();
        data.replace(Some(&current), Arc::from(r#"{"a":1}"#), &token)
            .unwrap();
        assert!(data
            .replace(Some(&current), Arc::from("{}"), &token)
            .is_err());
        let late = data.snapshot(&token).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(data.replace(Some(&late), Arc::from("{}"), &cancel).is_err());
        assert_eq!(&*data.snapshot(&token).unwrap(), r#"{"a":1}"#);
        for (clean, cancelled, expired) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let pending = CodeCall::new(data);
            pending
                .stage(
                    Some(Arc::clone(&late)),
                    Arc::from("{}"),
                    expired.then(tokio::time::Instant::now),
                )
                .unwrap();
            assert!(pending
                .settle(clean, if cancelled { &cancel } else { &token })
                .is_err());
            assert_eq!(&*data.snapshot(&token).unwrap(), r#"{"a":1}"#);
        }
        let rebound = first.rebind_after_publication(profile(Policy::strict()));
        assert!(data.replace(Some(&late), Arc::from("{}"), &token).is_err());
        assert!(data.snapshot(&token).is_err());
        assert_eq!(&*rebound.code_state.snapshot(&token).unwrap(), "{}");
    }
}
