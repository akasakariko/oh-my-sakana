//! Control handles for in-flight native shell calls. No new workers, process
//! handles, command arguments or output are kept here. The normal shell future
//! owns its child, deadline, output filters and process-tree cleanup.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::error::ToolCancelled;
use crate::tools::tooldefs::{ToolArgs, ToolOutput};

const MAX_ACTIVE: usize = 64;
const MAX_RECENT: usize = 16;
const MAX_RESULT_AGE: Duration = Duration::from_secs(600);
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

/// An admitted native shell call, without its arguments or output.
#[derive(Clone, Debug)]
pub struct ShellJob {
    pub id: u64,
    pub shell: &'static str,
    pub elapsed: Duration,
    pub process: Option<ShellJobProcess>,
    pub stopping: bool,
}

/// Which executable the native API actually acknowledged. A launcher's
/// lifetime and exit code do not establish that the inner shell ran.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellJobProcess {
    Shell,
    Launcher,
}

/// A native result is published only after the originating call's filters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellJobOutcome {
    Exited(i32),
    Failed,
    TimedOut,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecentShellJob {
    pub id: u64,
    pub shell: &'static str,
    pub process: ShellJobProcess,
    /// Outcome of the job; an exit code belongs to `process`.
    pub outcome: ShellJobOutcome,
}

#[derive(Default)]
pub struct ShellJobsSnapshot {
    pub active: Vec<ShellJob>,
    pub recent: Vec<RecentShellJob>,
}

/// Per-invocation metadata only. Shared with the existing native lease so it
/// can outlive that lease until the result filters finish. It stores no output.
pub struct NativeObservation {
    owner: Weak<ShellJobs>,
    id: u64,
    state: Mutex<Observed>,
}

#[derive(Clone, Copy, Default)]
struct Observed {
    started: Option<(Instant, ShellJobProcess)>,
    exit_code: Option<i32>,
    settled: bool,
}

impl NativeObservation {
    pub(super) fn new(owner: &Arc<ShellJobs>, id: u64) -> Self {
        Self {
            owner: Arc::downgrade(owner),
            id,
            state: Mutex::default(),
        }
    }

    pub(super) fn finish(&self, owner: &ShellJobs, shell: &str, settlement: Settlement) {
        let name = match shell {
            "bash" => "bash",
            "powershell" => "powershell",
            _ => return,
        };
        owner.finish(self.id, name, self, settlement);
    }

    fn belongs_to(&self, owner: &ShellJobs, id: u64) -> bool {
        self.id == id && std::ptr::eq(self.owner.as_ptr(), owner)
    }

    // Inspect the executable of the very command we spawned, not policy,
    // its arguments, or a guessed list of launcher names. Linux's direct
    // Landlock path and its bwrap path can use the same policy.
    pub fn started_command(&self, command: &tokio::process::Command, shell: &str) {
        self.started(
            if command.as_std().get_program() == std::ffi::OsStr::new(shell) {
                ShellJobProcess::Shell
            } else {
                ShellJobProcess::Launcher
            },
        );
    }

    pub fn started(&self, process: ShellJobProcess) {
        self.state.lock().unwrap().started = Some((Instant::now(), process));
    }

    pub fn exited(&self, exit_code: Option<i32>) {
        self.state.lock().unwrap().exit_code = exit_code;
    }
}

#[derive(Clone, Copy)]
pub(super) enum Settlement {
    Returned,
    Failed,
    TimedOut,
    Cancelled,
}

struct Running {
    shell: &'static str,
    admitted: Instant,
    observation: Arc<NativeObservation>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct Jobs {
    active: BTreeMap<u64, Running>,
    recent: VecDeque<(Instant, RecentShellJob)>,
}

#[derive(Default)]
pub(super) struct ShellJobs(Mutex<Jobs>);

impl ShellJobs {
    fn start(
        self: &Arc<Self>,
        shell: &'static str,
        id: u64,
        cancel: &CancellationToken,
        observation: Arc<NativeObservation>,
    ) -> anyhow::Result<Lease> {
        anyhow::ensure!(
            observation.belongs_to(self, id),
            "shell observation does not belong to this job"
        );
        let mut state = self.0.lock().unwrap();
        let active = &mut state.active;
        anyhow::ensure!(
            active.len() < MAX_ACTIVE,
            "at most {MAX_ACTIVE} shell jobs may run at once"
        );
        anyhow::ensure!(!active.contains_key(&id), "shell job is already registered");
        active.insert(
            id,
            Running {
                shell,
                admitted: Instant::now(),
                observation,
                cancel: cancel.clone(),
            },
        );
        drop(state);
        Ok(Lease {
            owner: Arc::clone(self),
            id,
        })
    }

    pub(super) fn list(&self) -> Vec<ShellJob> {
        active_rows(&self.0.lock().unwrap().active)
    }

    pub(super) fn snapshot(&self) -> ShellJobsSnapshot {
        self.snapshot_at(Instant::now())
    }

    fn snapshot_at(&self, now: Instant) -> ShellJobsSnapshot {
        let mut state = self.0.lock().unwrap();
        prune_recent(&mut state.recent, now);
        ShellJobsSnapshot {
            active: active_rows(&state.active),
            recent: state.recent.iter().map(|(_, job)| *job).collect(),
        }
    }

    pub(super) fn finish(
        &self,
        id: u64,
        shell: &'static str,
        observation: &NativeObservation,
        settlement: Settlement,
    ) {
        self.finish_at(id, shell, observation, settlement, Instant::now());
    }

    fn finish_at(
        &self,
        id: u64,
        shell: &'static str,
        observation: &NativeObservation,
        settlement: Settlement,
        now: Instant,
    ) {
        if !observation.belongs_to(self, id) {
            return;
        }
        let mut state = self.0.lock().unwrap();
        if state.active.contains_key(&id) {
            return;
        }
        let (process, exit_code) = {
            let mut observed = observation.state.lock().unwrap();
            // Admission or a plugin result is not an observed process.
            let Some((_, process)) = observed.started else {
                return;
            };
            if observed.settled {
                return;
            }
            observed.settled = true;
            (process, observed.exit_code)
        };
        let outcome = match settlement {
            Settlement::Returned => {
                exit_code.map_or(ShellJobOutcome::Failed, ShellJobOutcome::Exited)
            }
            Settlement::Failed => ShellJobOutcome::Failed,
            Settlement::TimedOut => ShellJobOutcome::TimedOut,
            Settlement::Cancelled => ShellJobOutcome::Cancelled,
        };
        prune_recent(&mut state.recent, now);
        state.recent.push_front((
            now,
            RecentShellJob {
                id,
                shell,
                process,
                outcome,
            },
        ));
        state.recent.truncate(MAX_RECENT);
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

fn prune_recent(recent: &mut VecDeque<(Instant, RecentShellJob)>, now: Instant) {
    recent.retain(|(published, _)| now.saturating_duration_since(*published) < MAX_RESULT_AGE);
}

fn active_rows(active: &BTreeMap<u64, Running>) -> Vec<ShellJob> {
    active
        .iter()
        .map(|(&id, job)| {
            let started = job.observation.state.lock().unwrap().started;
            ShellJob {
                id,
                shell: job.shell,
                elapsed: started.map_or(job.admitted, |(when, _)| when).elapsed(),
                process: started.map(|(_, process)| process),
                stopping: job.cancel.is_cancelled(),
            }
        })
        .collect()
}

struct Lease {
    owner: Arc<ShellJobs>,
    id: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.owner.0.lock().unwrap().active.remove(&self.id);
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
    let Some((turn, id, observation)) = args.turn.as_ref().and_then(|turn| {
        let (id, observation) = turn.shell_job_id.zip(turn.shell_observation.as_ref())?;
        Some((turn, id, observation))
    }) else {
        return run(args).await;
    };
    let parent = args.cancel.clone();
    let child = parent.child_token();
    let _lease = turn
        .shell_jobs
        .start(name, id, &child, Arc::clone(observation))?;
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

    fn admit(owner: &Arc<ShellJobs>, token: &CancellationToken) -> (Lease, Arc<NativeObservation>) {
        let id = next_id().unwrap();
        let observation = Arc::new(NativeObservation::new(owner, id));
        let lease = owner
            .start("bash", id, token, Arc::clone(&observation))
            .unwrap();
        (lease, observation)
    }

    #[test]
    fn stopping_a_job_cannot_interrupt_its_turn_sibling_or_another_session() {
        let owner = Arc::new(ShellJobs::default());
        let other = Arc::new(ShellJobs::default());
        let turn = CancellationToken::new();
        let a = turn.child_token();
        let b = turn.child_token();
        let (a_lease, _) = admit(&owner, &a);
        let (b_lease, _) = admit(&owner, &b);
        let (foreign, _) = admit(&other, &CancellationToken::new());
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
    fn bounded_slots_are_released_and_stale_ids_are_never_reused() {
        let owner = Arc::new(ShellJobs::default());
        let cancel = CancellationToken::new();
        let mut held: Vec<_> = (0..MAX_ACTIVE).map(|_| admit(&owner, &cancel).0).collect();
        let next = next_id().unwrap();
        let observation = Arc::new(NativeObservation::new(&owner, next));
        assert!(owner
            .start("bash", next, &cancel, Arc::clone(&observation))
            .is_err());
        let old = held.pop().unwrap().id;
        let new = owner.start("bash", next, &cancel, observation).unwrap();
        assert_ne!(new.id, old);
        assert!(!owner.stop(old));
    }

    #[test]
    fn lease_is_starting_until_the_native_runner_confirms_start() {
        let owner = Arc::new(ShellJobs::default());
        let (lease, observation) = admit(&owner, &CancellationToken::new());
        assert_eq!(owner.list()[0].process, None);
        observation.started(ShellJobProcess::Shell);
        assert_eq!(owner.list()[0].process, Some(ShellJobProcess::Shell));
        let id = lease.id;
        observation.exited(Some(0));
        drop(lease);
        assert!(owner.list().is_empty());
        assert!(owner.snapshot().recent.is_empty());
        owner.finish(id, "bash", &observation, Settlement::Returned);
        assert_eq!(
            owner.snapshot().recent[0].outcome,
            ShellJobOutcome::Exited(0)
        );
        assert!(!owner.stop(id));
    }

    #[test]
    fn observed_exit_belongs_to_the_spawned_process_not_the_requested_shell() {
        let owner = Arc::new(ShellJobs::default());
        for (program, process) in [
            ("bash", ShellJobProcess::Shell),
            ("fixture-launcher", ShellJobProcess::Launcher),
        ] {
            let (lease, observation) = admit(&owner, &CancellationToken::new());
            // Only a synthetic launch observation; no sandbox or child needed.
            let command = tokio::process::Command::new(program);
            observation.started_command(&command, "bash");
            assert_eq!(owner.list()[0].process, Some(process));
            observation.exited(Some(2));
            let id = lease.id;
            drop(lease);
            owner.finish(id, "bash", &observation, Settlement::Returned);
            let job = owner.snapshot().recent[0];
            assert_eq!(
                (job.process, job.outcome),
                (process, ShellJobOutcome::Exited(2))
            );
        }
    }

    #[test]
    fn only_started_and_post_filter_results_are_listed_with_observed_exit_codes() {
        let owner = Arc::new(ShellJobs::default());
        let (unstarted, observation) = admit(&owner, &CancellationToken::new());
        let id = unstarted.id;
        drop(unstarted);
        owner.finish(id, "bash", &observation, Settlement::Failed);
        assert!(owner.snapshot().recent.is_empty());
        for (settlement, observed_code, outcome) in [
            (Settlement::Returned, Some(2), ShellJobOutcome::Exited(2)),
            (Settlement::Returned, None, ShellJobOutcome::Failed),
            (Settlement::Failed, None, ShellJobOutcome::Failed),
            (Settlement::TimedOut, None, ShellJobOutcome::TimedOut),
            (Settlement::Cancelled, None, ShellJobOutcome::Cancelled),
        ] {
            let (lease, observation) = admit(&owner, &CancellationToken::new());
            observation.started(ShellJobProcess::Shell);
            observation.exited(observed_code);
            let id = lease.id;
            owner.finish(id, "bash", &observation, settlement);
            assert!(!owner.snapshot().recent.iter().any(|job| job.id == id));
            drop(lease);
            owner.finish(id, "bash", &observation, settlement);
            assert_eq!(
                owner.snapshot().recent[0],
                RecentShellJob {
                    id,
                    shell: "bash",
                    process: ShellJobProcess::Shell,
                    outcome
                }
            );
        }
    }

    #[test]
    fn completed_metadata_is_bounded_pinned_to_this_binding_and_not_restored() {
        let owner = Arc::new(ShellJobs::default());
        let new_binding = Arc::new(ShellJobs::default());
        let token = CancellationToken::new();
        let now = Instant::now();
        let mut ids = Vec::new();
        for _ in 0..MAX_RECENT + 2 {
            let (lease, observation) = admit(&owner, &token);
            observation.started(ShellJobProcess::Shell);
            observation.exited(Some(0));
            let id = lease.id;
            drop(lease);
            owner.finish_at(id, "bash", &observation, Settlement::Returned, now);
            new_binding.finish_at(id, "bash", &observation, Settlement::Returned, now);
            owner.finish_at(id + 1, "bash", &observation, Settlement::Failed, now);
            owner.finish_at(id, "bash", &observation, Settlement::Failed, now);
            ids.push(id);
        }
        let listed = owner.snapshot_at(now);
        assert_eq!(listed.recent.len(), MAX_RECENT);
        assert_eq!(
            listed.recent.iter().map(|j| j.id).collect::<Vec<_>>(),
            ids.into_iter().rev().take(MAX_RECENT).collect::<Vec<_>>()
        );
        assert!(listed
            .recent
            .iter()
            .all(|j| j.outcome == ShellJobOutcome::Exited(0)));
        assert!(new_binding.snapshot_at(now).recent.is_empty());
        let (active, _) = admit(&owner, &token);
        assert_eq!(
            owner
                .snapshot_at(now + MAX_RESULT_AGE - Duration::from_nanos(1))
                .recent
                .len(),
            MAX_RECENT
        );
        let expired = owner.snapshot_at(now + MAX_RESULT_AGE);
        assert!(expired.recent.is_empty());
        assert_eq!(expired.active[0].id, active.id);
    }
}
