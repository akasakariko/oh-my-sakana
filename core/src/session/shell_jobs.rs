//! Control handles for in-flight native shell calls. No new workers, process
//! handles, command arguments or output are kept here. The normal shell future
//! owns its child, deadline, output filters and process-tree cleanup.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::error::ToolCancelled;
use crate::tools::tooldefs::{ToolArgs, ToolOutput};

const MAX_ACTIVE: usize = 64;
const STOPPED: &str = "shell command stopped by user; do not restart it without a new request";
// A stale TUI id cannot hit a new binding or a different session in this process.
static LAST_ID: Mutex<u64> = Mutex::new(0);

/// A currently executing shell call, without its arguments or output.
#[derive(Clone, Debug)]
pub struct ShellJob {
    pub id: u64,
    pub shell: &'static str,
    /// Correlates with an existing frontend tool card, never rendered as text.
    /// Unusually long provider-controlled IDs are omitted, not truncated.
    pub call_id: Option<String>,
    pub elapsed: Duration,
    pub stopping: bool,
}

struct Running {
    shell: &'static str,
    call_id: Option<String>,
    started: Instant,
    cancel: CancellationToken,
}

#[derive(Default)]
pub(super) struct ShellJobs(Mutex<BTreeMap<u64, Running>>);

impl ShellJobs {
    fn start(
        self: &Arc<Self>,
        shell: &'static str,
        call_id: &str,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Lease> {
        let mut active = self.0.lock().unwrap();
        anyhow::ensure!(
            active.len() < MAX_ACTIVE,
            "at most {MAX_ACTIVE} shell jobs may run at once"
        );
        let id = {
            let mut last = LAST_ID.lock().unwrap();
            *last = last
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("shell job IDs exhausted"))?;
            *last
        };
        active.insert(
            id,
            Running {
                shell,
                call_id: (call_id.len() <= 128).then(|| call_id.to_owned()),
                started: Instant::now(),
                cancel: cancel.clone(),
            },
        );
        drop(active);
        Ok(Lease {
            owner: Arc::clone(self),
            id,
        })
    }

    pub(super) fn list(&self) -> Vec<ShellJob> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(&id, job)| ShellJob {
                id,
                shell: job.shell,
                call_id: job.call_id.clone(),
                elapsed: job.started.elapsed(),
                stopping: job.cancel.is_cancelled(),
            })
            .collect()
    }

    pub(super) fn stop(&self, id: u64) -> bool {
        // Don't wake the shell while holding the registry lock; it releases
        // its lease as soon as its cancellation is acknowledged.
        let cancel = self.0.lock().unwrap().get(&id).map(|j| j.cancel.clone());
        let Some(cancel) = cancel else {
            return false;
        };
        cancel.cancel();
        true
    }
}

struct Lease {
    owner: Arc<ShellJobs>,
    id: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.owner.0.lock().unwrap().remove(&self.id);
    }
}

/// Wrap only the actual native shell implementation, *after* dispatch checks
/// and before spawning. Refused calls and tools shadowed by a plugin never
/// register. Dropping the foreground future also drops both child and lease.
pub async fn track<R, F>(
    mut args: ToolArgs,
    name: &'static str,
    run: R,
) -> anyhow::Result<ToolOutput>
where
    R: FnOnce(ToolArgs) -> F,
    F: Future<Output = anyhow::Result<ToolOutput>>,
{
    let Some(turn) = args.turn.as_ref().filter(|t| !t.is_subagent) else {
        return run(args).await;
    };
    let parent = args.cancel.clone();
    let child = parent.child_token();
    let _lease = turn.shell_jobs.start(name, &turn.call_id, &child)?;
    args.cancel = child.clone();
    if child.is_cancelled() {
        anyhow::bail!(ToolCancelled(if parent.is_cancelled() {
            "cancelled"
        } else {
            STOPPED
        }));
    }
    let result = run(args).await;
    if result
        .as_ref()
        .is_err_and(anyhow::Error::is::<ToolCancelled>)
        && child.is_cancelled()
        && !parent.is_cancelled()
    {
        anyhow::bail!(ToolCancelled(STOPPED));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_a_job_cannot_interrupt_its_turn_sibling_or_another_session() {
        let owner = Arc::new(ShellJobs::default());
        let other = Arc::new(ShellJobs::default());
        let turn = CancellationToken::new();
        let a = turn.child_token();
        let b = turn.child_token();
        let a_lease = owner.start("bash", "a", &a).unwrap();
        let b_lease = owner.start("bash", "b", &b).unwrap();
        let foreign = other.start("bash", "c", &CancellationToken::new()).unwrap();
        assert!(!owner.stop(foreign.id));
        assert!(!other.stop(a_lease.id));
        assert!(owner.stop(a_lease.id));
        assert!(a.is_cancelled() && !b.is_cancelled() && !turn.is_cancelled());
        let jobs = owner.list();
        assert_eq!(
            jobs.iter().map(|j| j.id).collect::<Vec<_>>(),
            [a_lease.id, b_lease.id]
        );
        assert!(jobs[0].stopping && !jobs[1].stopping);
        assert_eq!(jobs[0].call_id.as_deref(), Some("a"));
        let id = a_lease.id;
        drop(a_lease);
        assert!(!owner.stop(id));
        turn.cancel();
        assert!(b.is_cancelled());
        drop(b_lease);
        assert!(owner.list().is_empty());
    }

    #[test]
    fn bounded_slots_are_released_and_stale_ids_are_never_reused() {
        let owner = Arc::new(ShellJobs::default());
        let cancel = CancellationToken::new();
        let long = "x".repeat(129);
        let mut held: Vec<_> = (0..MAX_ACTIVE)
            .map(|_| owner.start("bash", &long, &cancel).unwrap())
            .collect();
        assert!(owner.start("bash", "extra", &cancel).is_err());
        assert!(owner.list().iter().all(|j| j.call_id.is_none()));
        let old = held.pop().unwrap().id;
        let new = owner.start("bash", "next", &cancel).unwrap();
        assert_ne!(new.id, old);
        assert!(!owner.stop(old));
    }
}
