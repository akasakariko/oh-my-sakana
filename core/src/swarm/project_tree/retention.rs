//! A bounded native-only inventory. mkdir and subsequent open do not prove
//! the opened entry was created by this process; never recursively delete it.
#[cfg(any(unix, test))]
use anyhow::{ensure, Result};
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(any(unix, test))]
use std::sync::Mutex;

#[cfg(any(unix, test))]
pub(in crate::swarm) const MAX_DIRECTORIES: usize = 64;
pub(in crate::swarm) const MAX_SEED_BYTES: usize = 64 * 1024 * 1024;
pub(in crate::swarm) const MAX_SEED_ENTRIES: usize = 32768;

#[cfg(any(unix, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Possible,
    Created,
    Validated,
    NotCreated,
}

#[cfg(any(unix, test))]
struct Entry {
    path: PathBuf,
    status: Status,
    reported: bool,
}

#[cfg(any(unix, test))]
#[derive(Default)]
struct Ledger {
    entries: Vec<Entry>,
    bytes: usize,
    seed_entries: usize,
}

#[cfg(any(unix, test))]
#[derive(Clone, Default)]
pub(in crate::swarm) struct RetentionLedger(Arc<Mutex<Ledger>>);

#[cfg(not(any(unix, test)))]
#[derive(Clone, Default)]
pub(in crate::swarm) struct RetentionLedger {
    _unsupported: (),
}

#[cfg(any(unix, test))]
pub(in crate::swarm) struct Reservation {
    ledger: RetentionLedger,
    index: usize,
}

#[cfg(any(unix, test))]
impl RetentionLedger {
    pub(in crate::swarm) fn reserve(
        &self,
        path: PathBuf,
        bytes: usize,
        entries: usize,
    ) -> Result<Reservation> {
        let mut ledger = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("private retention ledger unavailable"))?;
        let next_bytes = ledger.bytes.checked_add(bytes);
        let next_entries = ledger.seed_entries.checked_add(entries);
        ensure!(ledger.entries.len() < MAX_DIRECTORIES
            && next_bytes.is_some_and(|v| v <= MAX_SEED_BYTES)
            && next_entries.is_some_and(|v| v <= MAX_SEED_ENTRIES),
            "private retention limit reached; stop and inspect recognized artifacts before another approved run");
        let index = ledger.entries.len();
        ledger.bytes = next_bytes.expect("validated seed bytes");
        ledger.seed_entries = next_entries.expect("validated seed entries");
        ledger.entries.push(Entry {
            path,
            status: Status::Possible,
            reported: false,
        });
        drop(ledger);
        Ok(Reservation {
            ledger: self.clone(),
            index,
        })
    }

    /// Only the approving native host receives location metadata.
    /// A possible entry is not a claim that this process created the path.
    pub(in crate::swarm) fn take_unreported(&self) -> Vec<(PathBuf, &'static str)> {
        let Ok(mut ledger) = self.0.lock() else {
            return Vec::new();
        };
        ledger
            .entries
            .iter_mut()
            .filter_map(|entry| {
                if entry.reported {
                    return None;
                }
                let status = entry.status.label()?;
                entry.reported = true;
                Some((entry.path.clone(), status))
            })
            .collect()
    }
    /// Snapshot, not a drain: the native benchmark owner retains the ledger
    /// even after the comparison future returns or is dropped.
    pub(in crate::swarm) fn snapshot(&self) -> Vec<(PathBuf, &'static str)> {
        let Ok(ledger) = self.0.lock() else {
            return Vec::new();
        };
        ledger
            .entries
            .iter()
            .filter_map(|entry| Some((entry.path.clone(), entry.status.label()?)))
            .collect()
    }
}

#[cfg(not(any(unix, test)))]
impl RetentionLedger {
    pub(in crate::swarm) fn take_unreported(&self) -> Vec<(PathBuf, &'static str)> {
        Vec::new()
    }
    pub(in crate::swarm) fn snapshot(&self) -> Vec<(PathBuf, &'static str)> {
        Vec::new()
    }
}

#[cfg(any(unix, test))]
impl Status {
    fn label(self) -> Option<&'static str> {
        match self {
            Self::Possible => Some("creation uncertain"),
            Self::Created => {
                Some("directory creation observed; contents/cleanup ownership unproven")
            }
            Self::Validated => {
                Some("private data validated at staging; cleanup ownership unproven")
            }
            Self::NotCreated => None,
        }
    }
}

#[cfg(any(unix, test))]
impl Reservation {
    fn set(&self, status: Status) {
        // A poisoned ledger is not permission to remove any directory.
        if let Ok(mut ledger) = self.ledger.0.lock() {
            if let Some(entry) = ledger.entries.get_mut(self.index) {
                entry.status = status;
            }
        }
    }

    pub(in crate::swarm) fn created(&self) {
        self.set(Status::Created);
    }
    pub(in crate::swarm) fn not_created(&self) {
        self.set(Status::NotCreated);
    }
    pub(in crate::swarm) fn validated(&self) {
        self.set(Status::Validated);
    }
}

/// Per-operation observation survives panic/join failure, independently of
/// the run-wide inventory. It cannot be used as proof of cleanup ownership.
#[derive(Clone, Default)]
pub(super) struct ArtifactWitness(Arc<std::sync::atomic::AtomicU8>);
impl ArtifactWitness {
    #[cfg(unix)]
    pub(super) fn possible(&self) {
        self.0.store(1, std::sync::atomic::Ordering::Release);
    }
    #[cfg(unix)]
    pub(super) fn created(&self) {
        self.0.store(2, std::sync::atomic::Ordering::Release);
    }
    #[cfg(unix)]
    pub(super) fn not_created(&self) {
        self.0.store(0, std::sync::atomic::Ordering::Release);
    }
    fn label(&self) -> &'static str {
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            0 => "not created",
            2 => "retained",
            _ => "creation uncertain; not cleaned",
        }
    }
}

#[derive(Clone, Default)]
pub(in crate::swarm) struct CheckRetention {
    pub(super) source: ArtifactWitness,
    pub(super) output: ArtifactWitness,
}
impl CheckRetention {
    pub(in crate::swarm) fn note(&self) -> String {
        format!(
            "synthetic check source: {}; output: {}; nothing applied",
            self.source.label(),
            self.output.label()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_retention_counts_attempts_and_not_occupied_paths() {
        let ledger = RetentionLedger::default();
        for index in 0..MAX_DIRECTORIES {
            let entry = ledger
                .reserve(PathBuf::from(format!("fixture-{index}")), 1, 1)
                .unwrap();
            if index == 0 {
                entry.not_created();
            } else if index == 1 {
                entry.validated();
            } else {
                entry.created();
            }
        }
        assert!(ledger.reserve("another".into(), 1, 1).is_err());
        let reported = ledger.take_unreported();
        assert_eq!(reported.len(), MAX_DIRECTORIES - 1);
        assert!(reported
            .iter()
            .all(|(path, _)| path != std::path::Path::new("fixture-0")));
        assert!(ledger.take_unreported().is_empty());
    }
}
