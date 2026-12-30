//! Control handles for in-flight native shell calls and their bounded status.
//! No new workers, process handles, command arguments or output are kept here.
//! The normal shell future owns its child, deadline, filters and cleanup.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::error::ToolCancelled;
use crate::tools::builtins::{CommandTimeout, NativeShellOutput};
use crate::tools::tooldefs::{ToolArgs, ToolOutput};

const MAX_ACTIVE: usize = 64;
const MAX_RECENT: usize = 64;
const STOPPED: &str = "shell command stopped by user; do not restart it without a new request";
// A stale TUI id cannot hit a new binding or a different session in this process.
static LAST_ID: Mutex<u64> = Mutex::new(0);

/// Mint a host-local correlation ID before the frontend's begin event. It
/// becomes a cancellable job only if the native shell is actually admitted.
pub(super) fn next_id() -> Option<u64> {
    let mut last = LAST_ID.lock().unwrap();
    *last = last.checked_add(1)?;
    Some(*last)
}

/// An admitted foreground shell invocation, which may still be starting.
/// Contains neither arguments nor output.
#[derive(Clone, Debug)]
pub struct ShellJob {
    pub id: u64,
    pub shell: &'static str,
    /// Time since registration, not process start.
    pub elapsed: Duration,
    /// Cancellation was requested; this is not a terminal outcome.
    pub stopping: bool,
}

/// Status of one native foreground call in this session. No command or result text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellJobStatus {
    /// The tool invocation is active; this does not confirm a shell spawned.
    Active,
    /// Cancellation was requested, but no terminal outcome was observed yet.
    StopRequested,
    /// The monitored process returned this code. That process may be a sandbox
    /// launcher rather than the shell itself.
    ProcessStatus(i32),
    /// The monitored process returned no numeric exit code.
    NoExitCode,
    /// The invocation failed without a confirmed process status.
    InvocationFailed,
    Cancelled,
    TimedOut,
}

impl ShellJobStatus {
    fn observed(result: &anyhow::Result<NativeShellOutput>) -> Self {
        match result {
            // Do not classify the legacy ToolOutput sentinel as an OS result.
            Ok(output) => output.code.map_or(Self::NoExitCode, Self::ProcessStatus),
            Err(e) if e.is::<ToolCancelled>() => Self::Cancelled,
            Err(e) if e.is::<CommandTimeout>() => Self::TimedOut,
            Err(_) => Self::InvocationFailed,
        }
    }
}

struct Active {
    shell: &'static str,
    registered: Instant,
    cancel: CancellationToken,
}

#[derive(Default)]
struct State {
    active: BTreeMap<u64, Active>,
    // FIFO by completion, not start ID. Terminal entries never retain a handle.
    recent: VecDeque<(u64, ShellJobStatus)>,
}

#[derive(Default)]
pub(super) struct ShellJobs(Mutex<State>);

impl ShellJobs {
    fn start(
        self: &Arc<Self>,
        shell: &'static str,
        id: u64,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Lease> {
        let mut state = self.0.lock().unwrap();
        let active = &mut state.active;
        anyhow::ensure!(
            active.len() < MAX_ACTIVE,
            "at most {MAX_ACTIVE} shell jobs may run at once"
        );
        anyhow::ensure!(!active.contains_key(&id), "shell job is already registered");
        active.insert(
            id,
            Active {
                shell,
                registered: Instant::now(),
                cancel: cancel.clone(),
            },
        );
        drop(state);
        Ok(Lease {
            owner: Arc::clone(self),
            id,
            terminal: None,
        })
    }

    pub(super) fn list(&self) -> Vec<ShellJob> {
        self.0
            .lock()
            .unwrap()
            .active
            .iter()
            .map(|(&id, job)| ShellJob {
                id,
                shell: job.shell,
                elapsed: job.registered.elapsed(),
                stopping: job.cancel.is_cancelled(),
            })
            .collect()
    }

    pub(super) fn status(&self, id: u64) -> Option<ShellJobStatus> {
        let state = self.0.lock().unwrap();
        if let Some(job) = state.active.get(&id) {
            return Some(if job.cancel.is_cancelled() {
                ShellJobStatus::StopRequested
            } else {
                ShellJobStatus::Active
            });
        }
        state
            .recent
            .iter()
            .find(|(seen, _)| *seen == id)
            .map(|(_, status)| *status)
    }

    pub(super) fn stop(&self, id: u64) -> bool {
        // Don't wake the shell while holding the registry lock; it releases
        // its lease as soon as its cancellation is acknowledged.
        let cancel = self
            .0
            .lock()
            .unwrap()
            .active
            .get(&id)
            .map(|j| j.cancel.clone());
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
    terminal: Option<ShellJobStatus>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.owner.0.lock().unwrap();
        state.active.remove(&self.id);
        // If the foreground future was dropped, no native result was observed.
        // A requested stop alone is not proof the operation ended as cancelled.
        if let Some(status) = self.terminal {
            if state.recent.len() == MAX_RECENT {
                state.recent.pop_front();
            }
            state.recent.push_back((self.id, status));
        }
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
    F: Future<Output = anyhow::Result<NativeShellOutput>>,
{
    let Some((turn, id)) = args
        .turn
        .as_ref()
        .and_then(|t| t.shell_job_id.map(|id| (t, id)))
    else {
        let explicit = args.explicit_shell_result;
        return run(args).await.map(|output| {
            if explicit {
                output.tool
            } else {
                output.into_legacy_tool()
            }
        });
    };
    let observation = turn.shell_return.clone();
    let parent = args.cancel.clone();
    let child = parent.child_token();
    let mut lease = turn.shell_jobs.start(name, id, &child)?;
    args.cancel = child.clone();
    let result = if child.is_cancelled() {
        Err(ToolCancelled("cancelled").into())
    } else {
        run(args).await
    };
    lease.terminal = Some(ShellJobStatus::observed(&result));
    if result
        .as_ref()
        .is_err_and(anyhow::Error::is::<ToolCancelled>)
        && child.is_cancelled()
        && !parent.is_cancelled()
    {
        anyhow::bail!(ToolCancelled(STOPPED));
    }
    result.map(|output| {
        if let (Some(slot), Some(monitored_status)) = (observation, output.code) {
            // The wait result says what the monitored process returned. It
            // cannot certify the outcome of a command inside the shell.
            let _ = slot.set(crate::client::message::ShellProcessObservation {
                tool: name,
                monitored_status,
            });
        }
        output.into_legacy_tool()
    })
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
        let a_lease = owner.start("bash", next_id().unwrap(), &a).unwrap();
        let b_lease = owner.start("bash", next_id().unwrap(), &b).unwrap();
        let foreign = other
            .start("bash", next_id().unwrap(), &CancellationToken::new())
            .unwrap();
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
        let id = a_lease.id;
        drop(a_lease);
        assert!(!owner.stop(id));
        turn.cancel();
        assert!(b.is_cancelled());
        drop(b_lease);
        assert!(owner.list().is_empty());
    }

    #[test]
    fn status_is_local_and_eviction_uses_completion_order() {
        let owner = Arc::new(ShellJobs::default());
        let other = ShellJobs::default();
        let token = CancellationToken::new();
        // The first ID to start finishes last and must not be evicted first.
        let early = next_id().unwrap();
        let mut slow = owner.start("bash", early, &token).unwrap();
        let first = next_id().unwrap();
        let mut lease = owner.start("bash", first, &token).unwrap();
        lease.terminal = Some(ShellJobStatus::ProcessStatus(7));
        drop(lease);
        assert_eq!(owner.status(first), Some(ShellJobStatus::ProcessStatus(7)));
        assert_eq!(other.status(first), None);
        assert!(!owner.stop(first));

        for _ in 1..MAX_RECENT {
            let mut done = owner.start("bash", next_id().unwrap(), &token).unwrap();
            done.terminal = Some(ShellJobStatus::ProcessStatus(0));
        }
        assert_eq!(owner.status(first), Some(ShellJobStatus::ProcessStatus(7)));
        assert_eq!(owner.status(early), Some(ShellJobStatus::Active));
        assert!(owner.stop(early));
        assert_eq!(owner.status(early), Some(ShellJobStatus::StopRequested));
        // The native result, not the racing stop request, is authoritative.
        slow.terminal = Some(ShellJobStatus::ProcessStatus(0));
        drop(slow);
        assert_eq!(owner.status(first), None);
        assert_eq!(owner.status(early), Some(ShellJobStatus::ProcessStatus(0)));
        assert!(owner.list().is_empty());

        let dropped = next_id().unwrap();
        let unfinished = owner
            .start("bash", dropped, &CancellationToken::new())
            .unwrap();
        assert!(owner.stop(dropped));
        drop(unfinished);
        assert_eq!(owner.status(dropped), None);
        assert_eq!(owner.0.lock().unwrap().recent.len(), MAX_RECENT);
    }

    #[test]
    fn status_does_not_parse_command_output_or_error_messages() {
        let mut tool = ToolOutput::text("cancelled; command timed out after 1 ms");
        tool.exit_code = Some(7);
        let output = NativeShellOutput {
            code: Some(7),
            tool,
        };
        assert_eq!(
            ShellJobStatus::observed(&Ok(output)),
            ShellJobStatus::ProcessStatus(7)
        );
        let looks_typed = anyhow::anyhow!("cancelled; command timed out after 1 ms");
        assert_eq!(
            ShellJobStatus::observed(&Err(looks_typed)),
            ShellJobStatus::InvocationFailed
        );
        let typed = anyhow::Error::new(ToolCancelled("fixture")).context("stopping");
        assert_eq!(
            ShellJobStatus::observed(&Err(typed)),
            ShellJobStatus::Cancelled
        );
    }

    #[test]
    fn status_distinguishes_a_real_minus_one_from_unavailable_code() {
        for (code, expected) in [
            (Some(-1), ShellJobStatus::ProcessStatus(-1)),
            (None, ShellJobStatus::NoExitCode),
        ] {
            let mut tool = ToolOutput::text("exit code -1");
            tool.exit_code = Some(-1);
            let result = NativeShellOutput { code, tool };
            assert_eq!(ShellJobStatus::observed(&Ok(result)), expected);
        }
    }

    #[test]
    fn bounded_slots_are_released_and_stale_ids_are_never_reused() {
        let owner = Arc::new(ShellJobs::default());
        let cancel = CancellationToken::new();
        let mut held: Vec<_> = (0..MAX_ACTIVE)
            .map(|_| owner.start("bash", next_id().unwrap(), &cancel).unwrap())
            .collect();
        let next = next_id().unwrap();
        assert!(owner.start("bash", next, &cancel).is_err());
        let old = held.pop().unwrap().id;
        let new = owner.start("bash", next, &cancel).unwrap();
        assert_ne!(new.id, old);
        assert!(!owner.stop(old));
    }
}
