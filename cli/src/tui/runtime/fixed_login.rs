//! Shared pre-consent readiness for a fixed OMS login worker or an approved
//! native case verifier. The query may wait on an unhealthy local service.
//! It never owns a terminal, grant, source byte or provider. Keep the
//! ordinary event loop free; even a late healthy reply is not consent.
use anyhow::{Context as _, Result};
use crossterm::event::{Event, KeyEventKind};
use sakanacode_core::swarm::{ProjectSelection, SwarmRunOverrides};
use tokio::sync::oneshot;

pub(super) struct Scope {
    pub session: String,
    pub prompt: String,
    pub overrides: SwarmRunOverrides,
    pub selection: ProjectSelection,
    pub guide_command: Option<String>,
}

pub(super) struct Probe {
    scope: Option<Scope>,
    reply: oneshot::Receiver<Result<()>>,
}

impl Probe {
    pub fn start(scope: Scope) -> Result<Self> {
        let selection = scope.selection.clone();
        Self::start_with(scope, move || selection.preflight_builtin_worker())
    }

    fn start_with(
        scope: Scope,
        query: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let (tx, reply) = oneshot::channel();
        // Only one may be in flight. If its originating scope is cancelled,
        // keep receiving this bounded metadata-only operation, with no new
        // probe queued behind it. A terminal exit needn't wait for it.
        let _thread = std::thread::Builder::new()
            .name("oms-check-readiness".into())
            .spawn(move || {
                let _ = tx.send(query());
            })
            .context("could not start the local verifier readiness check")?;
        Ok(Self {
            scope: Some(scope),
            reply,
        })
    }

    pub fn retire(&mut self) -> bool {
        self.scope.take().is_some()
    }

    pub async fn reply(&mut self) -> Result<()> {
        (&mut self.reply)
            .await
            .context("local verifier readiness check stopped")?
    }

    pub fn current(self, session: &str, queued_input: bool) -> Option<Scope> {
        self.scope
            .filter(|scope| scope.session == session && !queued_input)
    }
}

/// Never steal focus from newly typed/pasted text or a changed viewport.
/// A keyboard release is not a new user action after submitting the scope.
pub(super) fn retires_on_input(ev: &Event) -> bool {
    match ev {
        Event::Key(key) => key.kind != KeyEventKind::Release,
        Event::FocusGained => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use sakanacode_core::swarm::BuiltinProjectCheck;
    use std::time::Duration;

    fn scope() -> Scope {
        Scope {
            session: "one".into(),
            prompt: "task".into(),
            overrides: Default::default(),
            selection: ProjectSelection::new(vec![BuiltinProjectCheck::OMS_LOGIN_PATH.into()])
                .unwrap()
                .with_builtin_checks(vec![BuiltinProjectCheck::oms_login()])
                .unwrap(),
            guide_command: Some("/swarm task".into()),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fixed_login_slow_hello_never_blocks_input_or_revives_a_retired_scope() {
        let (started, seen) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let mut probe = Probe::start_with(scope(), move || {
            assert!(started.send(()).is_ok());
            wait.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), seen)
            .await
            .unwrap()
            .unwrap();
        // This is the same single-threaded executor that drives the terminal.
        // The checker only answers after we process ordinary input here.
        assert!(retires_on_input(&Event::Paste("ordinary draft".into())));
        assert!(probe.retire());
        assert!(!probe.retire());
        release.send(()).unwrap();
        probe.reply().await.unwrap();
        assert!(probe.current("one", false).is_none());
        let changed = Probe::start_with(scope(), || Ok(())).unwrap();
        assert!(changed.current("two", false).is_none());
        let queued = Probe::start_with(scope(), || Ok(())).unwrap();
        assert!(queued.current("one", true).is_none());
        assert!(!retires_on_input(&Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('r'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))));
    }
}
