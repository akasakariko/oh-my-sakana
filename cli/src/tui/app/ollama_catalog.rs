//! Scope discovery to the actual interactive session, not the process default.
use sakanacode_core::{model_catalog, providers};
use tokio::sync::oneshot;

pub(super) enum Discovery {
    Idle,
    Selected(&'static providers::Provider),
    Waiting(&'static providers::Provider, oneshot::Receiver<bool>),
}

impl Discovery {
    pub(super) fn for_model(reference: &str) -> Self {
        providers::selection(reference)
            .ok()
            .filter(|(p, _)| p.is_ollama())
            .map_or(Self::Idle, |(p, _)| Self::Selected(p))
    }

    pub(super) fn pending(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub(super) fn poll(&mut self, model: &str, eligible: bool) -> bool {
        let (Self::Selected(bound) | Self::Waiting(bound, _)) = self else {
            return false;
        };
        // Registry entries are immutable and include the canonical origin.
        // Never deliver a completion or dispatch a check for another binding.
        if !eligible || !providers::selection(model).is_ok_and(|(p, _)| p == *bound) {
            *self = Self::Idle;
            return false;
        }
        match self {
            Self::Selected(provider) => {
                let provider = *provider;
                let (mut tx, rx) = oneshot::channel();
                tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = tx.closed() => {}
                        result = model_catalog::refresh_provider(provider) => { let _ = tx.send(result.is_ok()); }
                    }
                });
                *self = Self::Waiting(provider, rx);
                false
            }
            Self::Waiting(_, rx) => match rx.try_recv() {
                Ok(arrived) => {
                    *self = Self::Idle;
                    arrived
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    *self = Self::Idle;
                    false
                }
                Err(oneshot::error::TryRecvError::Empty) => false,
            },
            Self::Idle => false,
        }
    }
}
