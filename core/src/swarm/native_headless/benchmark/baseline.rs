//! One bounded native Worker, an actual accepted private edit, and the same
//! isolated checker the Swarm arm uses. There is no fake planner/reviewer
//! and an accepted edit here can never become a reviewed/exportable patch.
use super::*;
use crate::swarm::{
    project_tree::builtin_check::run_builtin_check, BackendError, BuiltinCheckOffer, MessageBoard,
    NativeProjectWorkerOffer, NativeProjectWorkerSettings, PlannedTask, WorkerInput,
};
use tokio::task::JoinHandle;

struct WorkerView(NativeProjectWorkerOffer);
impl ApprovalView for WorkerView {
    fn lines(&self) -> Vec<String> {
        native_disclosure::provider_role(self.0.approval())
    }
    fn code(&self) -> &str {
        self.0.approval().code()
    }
}
struct CheckView(BuiltinCheckOffer);
impl ApprovalView for CheckView {
    fn lines(&self) -> Vec<String> {
        native_disclosure::builtin_check(&self.0)
    }
    fn code(&self) -> &str {
        self.0.code()
    }
}

/// Propagate a stop to an already dispatched real role/check; await the
/// supervised operation rather than racing it and dropping its receipt.
struct StopForward {
    signal: JoinHandle<()>,
    _cancel: tokio_util::sync::DropGuard,
}
impl Drop for StopForward {
    fn drop(&mut self) {
        self.signal.abort();
    }
}
fn forward(stop: &watch::Receiver<bool>) -> (CancellationToken, StopForward) {
    let token = CancellationToken::new();
    let child = token.clone();
    let mut stop = stop.clone();
    let signal = tokio::spawn(async move {
        wait_for_stop(&mut stop).await;
        child.cancel();
    });
    (
        token.clone(),
        StopForward {
            signal,
            _cancel: token.drop_guard(),
        },
    )
}
fn task(case: Case) -> WorkerInput {
    WorkerInput {
        round: 1,
        request: case.prompt.into(),
        task: PlannedTask {
            id: "single".into(),
            worker_name: "single-worker".into(),
            title: "Single implementation".into(),
            instructions: case.prompt.into(),
            owned_files: vec![FILE.into()],
            context_files: Vec::new(),
        },
        scoped_files_context: String::new(),
        board_updates: Vec::new(),
        repair_feedback: None,
        board: MessageBoard::new(),
    }
}
#[allow(
    clippy::multiple_inherent_impl,
    reason = "isolated single-worker benchmark arm"
)]
impl Trial<'_> {
    async fn approve_baseline(
        &self,
        surface: &Surface,
        env: &mut Environment<'_>,
        input: &WorkerInput,
        stop: &watch::Receiver<bool>,
    ) -> Result<crate::swarm::NativeProjectWorkerConsent> {
        let model = self
            .limits
            .model
            .strip_prefix("openai/")
            .context("one approved existing OpenAI account required")?;
        let view = WorkerView(env.host.prepare_native_project_worker(
            env.conversation,
            &env.tree,
            input,
            NativeProjectWorkerSettings {
                provider_id: "openai".into(),
                model_slug: model.into(),
                total_token_limit: self.per,
                total_count_requests: 1,
                total_generation_requests: 1,
                output_token_limit: (self.per / 4).clamp(16, 4096),
            },
        )?);
        let approval = surface.tty.review(&view, stop).await?;
        surface.tty.current(&approval, stop, None)?;
        let consent = env.host.confirm_native_project_worker(
            env.conversation,
            &env.tree,
            view.0,
            &approval.code,
            approval.expires,
        )?;
        surface.tty.current(&approval, stop, None)?;
        Ok(consent)
    }

    pub(super) async fn single(
        &self,
        surface: &Surface,
        mut env: Environment<'_>,
        row: &mut Measurement,
        stop: &watch::Receiver<bool>,
    ) -> Result<()> {
        let (cancel, _forward) = forward(stop);
        let checker_cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            crate::tools::builtins::prepare_pure_js_checker(vec![checker_cancel])
        })
        .await??;
        ensure!(
            !*stop.borrow() && !cancel.is_cancelled(),
            "cancelled before baseline"
        );
        let input = task(env.case);
        let consent = self
            .approve_baseline(surface, &mut env, &input, stop)
            .await?;
        row.usage = None;
        let outcome = match self.wire {
            Wire::Official => {
                env.host
                    .execute_native_project_worker(env.conversation, &env.tree, consent, &cancel)
                    .await
            }
            #[cfg(test)]
            Wire::Local(peer) => {
                env.host
                    .execute_native_project_worker_fixture(
                        env.conversation,
                        &env.tree,
                        consent,
                        &cancel,
                        peer.clone(),
                    )
                    .await
            }
            #[cfg(test)]
            _ => {
                anyhow::bail!("matched single-account experiment cannot use a second account")
            }
        };
        let pricing = self.preflight.bench_pricing();
        let mut usage = UsageSummary::default();
        let contractor = match outcome {
            Ok(contractor) => contractor,
            Err(error) => {
                if error.usage.input_tokens != 0 || error.usage.output_tokens != 0 {
                    usage.record_call(SwarmRole::Worker, error.usage, pricing);
                }
                if let Some(charge) = error.unconfirmed_charge() {
                    usage.record_unconfirmed(SwarmRole::Worker, charge);
                }
                row.usage = Some(usage);
                row.cancelled = matches!(error.kind, BackendError::Cancelled);
                row.strategy_status = match error.kind {
                    BackendError::Paused(_) => "paused",
                    BackendError::Cancelled => "cancelled",
                    BackendError::Blocked(_) => "blocked",
                    BackendError::Failed(_) => "failed",
                }
                .into();
                return Ok(());
            }
        };
        // Record the settled receipt *before* validation/acceptance. A stale,
        // malformed or cancelled edit doesn't undo a completed model call.
        let confirmed = contractor
            .settled_benchmark_usage()
            .context("no exact baseline receipt")?;
        usage.record_call(SwarmRole::Worker, confirmed, pricing);
        row.usage = Some(usage);
        contractor
            .accept_private_proposal(&mut env.tree, &input, &cancel)
            .await
            .map_err(|_| anyhow::anyhow!("baseline proposal rejected; confirmed usage retained"))?;
        row.independent_acceptance = independent_check(surface, &mut env, stop, &cancel).await?;
        row.completed =
            row.independent_acceptance.is_some() && !*stop.borrow() && !cancel.is_cancelled();
        row.strategy_status =
            "single proposal accepted; independent local check measured; not reviewed or exported"
                .into();
        Ok(())
    }
}

async fn independent_check(
    surface: &Surface,
    env: &mut Environment<'_>,
    stop: &watch::Receiver<bool>,
    cancel: &CancellationToken,
) -> Result<Option<bool>> {
    let view = CheckView(env.host.prepare_builtin_project_check(
        env.conversation,
        &env.tree,
        env.recipe.clone(),
    )?);
    let approve = surface.tty.review(&view, stop).await?;
    surface.tty.current(&approve, stop, None)?;
    let permit = env.host.confirm_builtin_project_check(
        env.conversation,
        &env.tree,
        view.0,
        &approve.code,
        approve.expires,
        cancel,
    )?;
    surface.tty.current(&approve, stop, None)?;
    let job = env.tree.prepare_check_job(cancel)?;
    let child = cancel.clone();
    let checked =
        tokio::task::spawn_blocking(move || run_builtin_check(job, permit, &child)).await??;
    let receipt = env.tree.accept_check_job(checked, cancel)?;
    Ok(acceptance(receipt.checks(), &env.recipe))
}
