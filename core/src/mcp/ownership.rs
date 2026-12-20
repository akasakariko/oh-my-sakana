//! Binding-level ownership of live protocol peers, independent of tool and
//! agent handles kept alive by other work.
use std::sync::{Arc, Mutex, PoisonError, Weak};

pub(super) struct SessionPeers<T> {
    // None is permanently closed. A peer is added before discovery can use
    // it, not after publishing a catalog. No transport operation runs locked.
    peers: Mutex<Option<Vec<Weak<T>>>>,
}

impl<T> Default for SessionPeers<T> {
    fn default() -> Self {
        Self {
            peers: Mutex::new(Some(Vec::new())),
        }
    }
}

impl<T> SessionPeers<T> {
    pub(super) fn attach(&self, peer: &Arc<T>, close: impl FnOnce(&T)) -> bool {
        {
            let mut guard = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(peers) = guard.as_mut() {
                peers.retain(|old| old.strong_count() != 0);
                peers.push(Arc::downgrade(peer));
                return true;
            }
        }
        // A concurrent handshake completed after shutdown. End its own
        // transport immediately rather than list or expose it.
        close(peer);
        false
    }

    pub(super) fn finish(&self, close: impl Fn(&T)) {
        let peers = self
            .peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        for peer in peers.into_iter().flatten().filter_map(|w| w.upgrade()) {
            close(&peer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn close(counter: &AtomicUsize) {
        counter.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn retained_peers_end_on_shutdown_and_late_peers_never_join() {
        let owners = SessionPeers::default();
        let existing = Arc::new(AtomicUsize::new(0));
        let retained_by_tools = Arc::clone(&existing);
        assert!(owners.attach(&existing, close));
        drop(existing);
        owners.finish(close);
        assert_eq!(retained_by_tools.load(Ordering::SeqCst), 1);
        let late = Arc::new(AtomicUsize::new(0));
        assert!(!owners.attach(&late, close));
        assert_eq!(late.load(Ordering::SeqCst), 1);
        owners.finish(close);
        assert_eq!(retained_by_tools.load(Ordering::SeqCst), 1);
    }
}
