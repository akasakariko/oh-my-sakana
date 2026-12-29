//! One volatile JSON document per live session binding. A ticket holds data,
//! not a session, VM, file handle or permission. Replacing the allocation
//! invalidates every older ticket (including reset from {} to {}).
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{ensure, Context, Result};
use tokio_util::sync::CancellationToken;

use crate::middleware::MiddlewareHost;

pub struct CodeState(Mutex<Slot>);

struct Slot {
    value: Option<Arc<str>>,
    binding: Option<Arc<()>>,
}

fn owned_binding(binding: Option<&Arc<()>>) -> Option<Arc<()>> {
    binding.cloned()
}

fn same_binding(a: Option<&Arc<()>>, b: Option<&Arc<()>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

impl Default for CodeState {
    fn default() -> Self {
        Self(Mutex::new(Slot {
            value: Some(Arc::from("{}")),
            binding: None,
        }))
    }
}

impl CodeState {
    pub(crate) fn snapshot(&self, cancel: &CancellationToken) -> Result<Arc<str>> {
        let current = self.0.lock().unwrap();
        ensure!(
            !cancel.is_cancelled(),
            crate::error::ToolCancelled("code cancelled")
        );
        current
            .value
            .clone()
            .context("code state binding has ended")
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
        let current = slot
            .value
            .as_ref()
            .context("code state binding has ended")?;
        ensure!(
            previous.is_none_or(|expected| Arc::ptr_eq(current, expected)),
            "code state changed during execution; retry"
        );
        slot.value = Some(value);
        drop(slot);
        Ok(())
    }

    fn observe_binding(&self, binding: Option<&Arc<()>>) {
        let mut slot = self.0.lock().unwrap();
        if slot.value.is_some() && !same_binding(slot.binding.as_ref(), binding) {
            slot.value = Some(Arc::from("{}"));
            slot.binding = binding.cloned();
        }
    }

    pub(crate) fn close(&self) {
        self.0.lock().unwrap().value = None;
    }
}

/// Only the built-in code tool can stage a change. The session settles it
/// after the outer result's filters/limits; a dropped call just drops its proposal.
pub struct CodeCall {
    store: Arc<CodeState>,
    binding: Option<Arc<()>>,
    read_ticket: OnceLock<Arc<str>>,
    pending: OnceLock<Mutation>,
}

struct Mutation {
    previous: Option<Arc<str>>,
    value: Arc<str>,
    deadline: Option<tokio::time::Instant>,
}

impl CodeCall {
    pub(crate) fn new(store: &Arc<CodeState>, host: &MiddlewareHost) -> Self {
        Self {
            store: Arc::clone(store),
            binding: host.with_code_binding(owned_binding),
            read_ticket: OnceLock::new(),
            pending: OnceLock::new(),
        }
    }

    fn checked<T>(&self, host: &MiddlewareHost, f: impl FnOnce() -> Result<T>) -> Result<T> {
        host.with_code_binding(|now| {
            self.store.observe_binding(now);
            ensure!(
                same_binding(self.binding.as_ref(), now),
                "code state binding changed; retry"
            );
            f()
        })
    }

    pub(crate) fn snapshot(
        &self,
        host: &MiddlewareHost,
        token: &CancellationToken,
    ) -> Result<Arc<str>> {
        self.checked(host, || self.store.snapshot(token))
    }

    /// Take the read ticket before entering the guest: both success outputs
    /// and ordinary error diagnostics must belong to a still-live binding.
    pub(crate) fn read(
        &self,
        host: &MiddlewareHost,
        token: &CancellationToken,
    ) -> Result<Arc<str>> {
        let current = self.snapshot(host, token)?;
        ensure!(
            self.read_ticket.set(Arc::clone(&current)).is_ok(),
            "duplicate code state read"
        );
        Ok(current)
    }

    pub(crate) fn has_read_ticket(&self) -> bool {
        self.read_ticket.get().is_some()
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

    pub(crate) fn settle(
        &self,
        host: &MiddlewareHost,
        clean: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if self.read_ticket.get().is_none() && self.pending.get().is_none() {
            return Ok(());
        }
        self.checked(host, || {
            if let Some(ticket) = self.read_ticket.get() {
                ensure!(
                    Arc::ptr_eq(ticket, &self.store.snapshot(cancel)?),
                    "code state changed during execution; retry"
                );
            }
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
        })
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
            Arc::new(
                AgentState::new(LlmClient::new_null(), root.path())
                    .with_policy(policy)
                    .with_middleware_activation_config(
                        crate::project_config::MiddlewareActivation {
                            // This test exercises explicit rebind. Independently tested live
                            // registry reloads in unrelated libtests must not race its setup.
                            enabled: false,
                            ..Default::default()
                        },
                    ),
            )
        };
        let first = Session::new("state-rebind", profile(Policy::full_access()));
        let data = &first.code_state;
        let token = CancellationToken::new();
        let original = CodeCall::new(data, first.middleware_host())
            .read(first.middleware_host(), &token)
            .unwrap();
        data.replace(None, Arc::from("{}"), &token).unwrap();
        assert!(data
            .replace(Some(&original), Arc::from("{}"), &token)
            .is_err());
        let seed = CodeCall::new(data, first.middleware_host());
        let current = seed.read(first.middleware_host(), &token).unwrap();
        seed.stage(Some(Arc::clone(&current)), Arc::from(r#"{"a":1}"#), None)
            .unwrap();
        seed.settle(first.middleware_host(), true, &token).unwrap();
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
            let pending = CodeCall::new(data, first.middleware_host());
            let before = pending.read(first.middleware_host(), &token).unwrap();
            pending
                .stage(
                    Some(before),
                    Arc::from("{}"),
                    expired.then(tokio::time::Instant::now),
                )
                .unwrap();
            assert!(pending
                .settle(
                    first.middleware_host(),
                    clean,
                    if cancelled { &cancel } else { &token }
                )
                .is_err());
            assert_eq!(&*data.snapshot(&token).unwrap(), r#"{"a":1}"#);
        }
        let rebound = first.rebind_after_publication(profile(Policy::strict()));
        assert!(data.replace(Some(&late), Arc::from("{}"), &token).is_err());
        assert!(data.snapshot(&token).is_err());
        assert_eq!(&*rebound.code_state.snapshot(&token).unwrap(), "{}");
    }
}
