use super::{
    mpsc, oneshot, Arc, BackendError, CancellationToken, MessageBoard, PathBuf, PlannedTask,
    Policy, Semaphore, StepError, SwarmBackend, SwarmEvent, WorkerInput, WorkerOutput,
    WorkspaceSnapshot, WriteCoordinator,
};
use crate::swarm::workspace::WriteLease;
use tokio::sync::OwnedSemaphorePermit;

pub(super) type WorkerCompletion = (usize, PlannedTask, Result<WorkerOutput, StepError>);
type HeldResult = (WorkerCompletion, Option<(OwnedSemaphorePermit, WriteLease)>);

/// Per-round state shared by queued tasks. Slot and lease ownership stays
/// with the completed result until the coordinator has published its handoff.
pub(super) struct WorkerRound {
    pub(super) semaphore: Arc<Semaphore>,
    pub(super) writes: WriteCoordinator,
    pub(super) cancel: CancellationToken,
    pub(super) backend: Arc<dyn SwarmBackend>,
    pub(super) cwd: PathBuf,
    pub(super) policy: Policy,
    pub(super) baseline: Option<Arc<WorkspaceSnapshot>>,
    pub(super) board: MessageBoard,
    pub(super) request: String,
    pub(super) feedback: Option<String>,
    pub(super) repair_recipients: Option<std::collections::HashSet<String>>,
    pub(super) round: u32,
    pub(super) events: mpsc::UnboundedSender<SwarmEvent>,
    pub(super) starts: mpsc::UnboundedSender<(usize, oneshot::Sender<()>)>,
}

impl WorkerRound {
    pub(super) async fn execute(&self, idx: usize, planned: PlannedTask) -> HeldResult {
        let permit = tokio::select! {
            () = self.cancel.cancelled() => return ((idx, planned, Err(BackendError::Cancelled.into())), None),
            res = Arc::clone(&self.semaphore).acquire_owned() => {
                let Ok(permit) = res else { return ((idx, planned, Err(BackendError::Cancelled.into())), None); };
                permit
            }
        };
        let Some(lease) = self
            .writes
            .acquire(
                &planned.worker_name,
                &planned.owned_files,
                &self.cancel,
                |conflict| {
                    let _ = self.events.send(SwarmEvent::WriteConflictSerialized {
                        file: conflict.file,
                        waiting_worker: conflict.waiting_worker,
                        holding_worker: conflict.holding_worker,
                    });
                },
            )
            .await
        else {
            return ((idx, planned, Err(BackendError::Cancelled.into())), None);
        };
        let result = self.run_admitted(idx, &planned).await;
        ((idx, planned, result), Some((permit, lease)))
    }

    async fn run_admitted(
        &self,
        idx: usize,
        planned: &PlannedTask,
    ) -> Result<WorkerOutput, StepError> {
        if self.cancel.is_cancelled() {
            return Err(BackendError::Cancelled.into());
        }
        let scoped_files_context = if let Some(baseline) = &self.baseline {
            let paths: Vec<_> = planned
                .context_files
                .iter()
                .chain(&planned.owned_files)
                .cloned()
                .collect();
            let cancel = self.cancel.clone();
            let policy = self.policy.clone();
            let baseline = Arc::clone(baseline);
            // Context and unread board updates must follow predecessor handoffs.
            match tokio::task::spawn_blocking(move || {
                baseline.scoped_context_while(&paths, 32 * 1024, &policy, || !cancel.is_cancelled())
            })
            .await
            {
                Ok(Some(context)) if !self.cancel.is_cancelled() => context,
                Ok(_) => return Err(BackendError::Cancelled.into()),
                Err(_) => {
                    return Err(BackendError::Blocked(
                        "worker context read did not complete".into(),
                    )
                    .into())
                }
            }
        } else {
            // An enrolled private backend receives only host-issued private
            // observations, never ambient or original-checkout contents.
            String::new()
        };
        // Publish a start only after admission; the backend never precedes the
        // coordinator's snapshot. Revocation still cancels an unpublished start.
        let (ack, observed) = oneshot::channel();
        self.starts
            .send((idx, ack))
            .map_err(|_| StepError::from(BackendError::Cancelled))?;
        if observed.await.is_err() || self.cancel.is_cancelled() {
            return Err(BackendError::Cancelled.into());
        }
        let input = WorkerInput {
            round: self.round,
            request: self.request.clone(),
            task: planned.clone(),
            scoped_files_context,
            board_updates: self
                .board
                .drain_worker_input(&planned.worker_name, &planned.id),
            repair_feedback: self
                .feedback
                .as_ref()
                .filter(|_| {
                    self.repair_recipients
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&planned.id))
                })
                .cloned(),
            board: self.board.clone(),
        };
        self.backend
            .run_worker(input, &self.cwd, &self.cancel)
            .await
    }
}
