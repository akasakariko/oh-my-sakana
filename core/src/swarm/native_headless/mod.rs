//! Explicit scoped headless native route, separate from normal --prompt and
//! from the model-authored chat stream. Only TrustedTty can confirm offers.
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::ops::ControlFlow;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::policy::Policy;
use crate::session::client::Conversation;
use crate::swarm::{
    BuiltinProjectBrokerHost, BuiltinProjectRequest, NativeBuiltinCheckerDispatch,
    NativeBuiltinCheckerOffer, NativeDecisionBrokerDispatch, NativeDecisionBrokerOffer,
    NativeRoleCompletion, NativeWorkerBrokerDispatch, NativeWorkerBrokerOffer,
    PrivateProjectPatchOffer, ProjectSelection, SwarmEvent, SwarmHandle, SwarmHostIntake,
    SwarmOutcome, SwarmReport, SwarmRole,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use tokio::sync::watch;

use self::trusted_tty::{ApprovalFailure, TrustedTty};
mod anthropic;
pub mod benchmark;
pub(in crate::swarm) mod london;
mod trusted_tty;
use super::native_disclosure;

trait ApprovalView: Sync {
    fn lines(&self) -> Vec<String>;
    fn code(&self) -> &str;
    fn native_watch(&self) -> Option<super::NativeApprovalWatch> {
        None
    }
}
struct ProjectView(super::PrivateProjectOffer, String);
impl ApprovalView for ProjectView {
    fn lines(&self) -> Vec<String> {
        native_disclosure::project_scope(&self.0, Some(&self.1))
    }
    fn code(&self) -> &str {
        self.0.code()
    }
}

const PROMPT_LIMIT: usize = 64 * 1024;
const REPORT_WAIT: Duration = Duration::from_secs(5);

/// Reopen only the exact inherited descriptor without altering its open-file
/// flags. Accept local regular files, pipes and a non-TTY output sink. This
/// ensures a stalled pipe cannot keep a provider approval or cancellation
/// reader stuck in an uninterruptible stdout writer.
fn independent_descriptor(number: u8, read: bool) -> Result<File> {
    let path = format!("/proc/self/fd/{number}");
    let original = std::fs::metadata(&path).context("required inherited descriptor unavailable")?;
    let kind = original.file_type();
    ensure!(
        kind.is_file() || kind.is_fifo() || (!read && kind.is_char_device()),
        "unsupported headless input/output descriptor"
    );
    let file = if kind.is_file() {
        // Duplicate the actual descriptor for a regular file. Unlike
        // reopening /proc/self/fd/N, this preserves and advances its current
        // offset without changing inherited status flags.
        // SAFETY: fcntl returns a fresh owned fd referring to the same open file.
        let duplicate = unsafe { libc::fcntl(i32::from(number), libc::F_DUPFD_CLOEXEC, 3) };
        if duplicate < 0 {
            return Err(io::Error::last_os_error().into());
        }
        File::from(unsafe { OwnedFd::from_raw_fd(duplicate) })
    } else {
        // Pipes have no seek offset. Reopen their stream nonblocking without
        // modifying the caller's descriptor flags.
        let mut options = OpenOptions::new();
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY);
        if read {
            options.read(true);
        } else {
            options.write(true);
        }
        options
            .open(&path)
            .context("cannot open independent headless input/output descriptor")?
    };
    let opened = file.metadata()?;
    ensure!(
        opened.dev() == original.dev() && opened.ino() == original.ino() && !file.is_terminal(),
        "headless input/output destination changed or is a terminal"
    );
    Ok(file)
}

async fn task_prompt(prompt: Option<&str>, stop: &watch::Receiver<bool>) -> Result<String> {
    if let Some(prompt) = prompt.filter(|p| *p != "-") {
        ensure!(
            !prompt.trim().is_empty() && prompt.len() <= PROMPT_LIMIT,
            "missing task prompt or prompt exceeds 64 KiB"
        );
        return Ok(prompt.to_owned());
    }
    ensure!(
        !io::stdin().is_terminal(),
        "pass the task prompt as an argument or pipe it in; approvals never use stdin"
    );
    let mut input = independent_descriptor(0, true)?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        ensure!(!*stop.borrow(), "cancelled before task admission");
        match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                ensure!(
                    bytes.len().saturating_add(n) <= PROMPT_LIMIT,
                    "prompt exceeds 64 KiB"
                );
                bytes.extend_from_slice(&chunk[..n]);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let prompt = String::from_utf8(bytes)?;
    ensure!(!prompt.trim().is_empty(), "missing task prompt");
    Ok(prompt)
}

struct ReportOutput {
    file: File,
    json: bool,
    stop_new_reports: Option<watch::Receiver<bool>>,
}
impl ReportOutput {
    fn open(json: bool) -> Result<Self> {
        Ok(Self {
            file: independent_descriptor(1, false)?,
            json,
            stop_new_reports: None,
        })
    }
    async fn write(
        &mut self,
        text: &str,
        stop: &watch::Receiver<bool>,
        terminal: bool,
    ) -> Result<()> {
        let expires = Instant::now() + REPORT_WAIT;
        let mut left = text.as_bytes();
        while !left.is_empty() {
            // First stop: still deliver the terminal report. Explicit second
            // stop: even that report may be skipped. Neither signal truncates
            // a started line: its original output deadline still applies.
            // Cancellation of owned work is handled independently.
            if left.len() == text.len()
                && ((!terminal && *stop.borrow())
                    || self.stop_new_reports.as_ref().is_some_and(|s| *s.borrow()))
            {
                return Ok(());
            }
            ensure!(Instant::now() < expires, "headless report output timed out");
            match self.file.write(left) {
                Ok(0) => anyhow::bail!("headless report output closed"),
                Ok(n) => left = &left[n..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
    async fn event(&mut self, event: &SwarmEvent, stop: &watch::Receiver<bool>) -> Result<()> {
        if self.json {
            self.write(&format!("{}\n", serde_json::to_string(event)?), stop, false)
                .await?;
        }
        Ok(())
    }
    async fn final_report(
        &mut self,
        report: &SwarmReport,
        exported: Value,
        stop: &watch::Receiver<bool>,
    ) -> Result<()> {
        if self.json {
            let mut value = serde_json::to_value(SwarmEvent::Finished {
                report: Box::new(report.clone()),
            })?;
            value["patch_export"] = exported;
            self.write(&format!("{value}\n"), stop, true).await
        } else {
            let text = format!("{}\nPatch export: {exported}\n", report.render_text());
            self.write(&text, stop, true).await
        }
    }
}

enum Pending {
    Worker(NativeWorkerBrokerOffer),
    Decision(NativeDecisionBrokerOffer),
    Check(NativeBuiltinCheckerOffer),
}
impl ApprovalView for Pending {
    fn lines(&self) -> Vec<String> {
        match self {
            Self::Worker(offer) => native_disclosure::provider_role(offer.approval().approval()),
            Self::Decision(offer) => native_disclosure::provider_role(offer.approval().approval()),
            Self::Check(offer) => native_disclosure::builtin_check(offer.approval()),
        }
    }
    fn code(&self) -> &str {
        match self {
            Self::Worker(offer) => offer.approval().approval().code(),
            Self::Decision(offer) => offer.approval().approval().code(),
            Self::Check(offer) => offer.approval().code(),
        }
    }
    fn native_watch(&self) -> Option<crate::swarm::NativeApprovalWatch> {
        Some(match self {
            Self::Worker(offer) => offer.approval_watch(),
            Self::Decision(offer) => offer.approval_watch(),
            Self::Check(offer) => offer.approval_watch(),
        })
    }
}

impl Pending {
    fn prepare(
        request: BuiltinProjectRequest,
        broker: &BuiltinProjectBrokerHost,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
    ) -> Result<Self> {
        let result = match request {
            BuiltinProjectRequest::Worker(request) => request
                .prepare(host, conversation, broker.role_settings(SwarmRole::Worker))
                .map(Self::Worker),
            BuiltinProjectRequest::Decision(request) => {
                let role = request.role();
                let context = if role == SwarmRole::Coordinator {
                    broker.selected_context()
                } else {
                    Vec::new()
                };
                request
                    .prepare(host, conversation, context, broker.role_settings(role))
                    .map(Self::Decision)
            }
            BuiltinProjectRequest::Check(request) => {
                let Some(recipe) = broker.recipe(request.name(), request.declared_command()) else {
                    request.reject();
                    anyhow::bail!("required checker not enrolled; no substitute check ran");
                };
                request
                    .prepare_builtin(host, conversation, recipe)
                    .map(Self::Check)
            }
        };
        result.map_err(|error| {
            anyhow::anyhow!("native request could not be prepared: {}", error.kind)
        })
    }
    fn reject(self) {
        match self {
            Self::Worker(offer) => offer.reject(),
            Self::Decision(offer) => offer.reject(),
            Self::Check(offer) => offer.reject(),
        }
    }
    fn confirm(
        self,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        code: &str,
        expiry: Instant,
    ) -> Result<ControlFlow<Self, ConfirmedDispatch>> {
        let dispatch = match self {
            Self::Worker(offer) => offer
                .confirm_or_redisclose(host, conversation, code, expiry)
                .map(|result| match result {
                    ControlFlow::Continue(dispatch) => {
                        ControlFlow::Continue(ConfirmedDispatch::Worker(dispatch))
                    }
                    ControlFlow::Break(fresh) => ControlFlow::Break(Self::Worker(*fresh)),
                }),
            Self::Decision(offer) => offer
                .confirm(host, conversation, code, expiry)
                .map(|dispatch| ControlFlow::Continue(ConfirmedDispatch::Decision(dispatch))),
            Self::Check(offer) => offer
                .confirm(host, conversation, code, expiry)
                .map(|dispatch| ControlFlow::Continue(ConfirmedDispatch::Check(dispatch))),
        };
        dispatch.map_err(|error| anyhow::anyhow!("native approval no longer valid: {}", error.kind))
    }
}

enum ConfirmedDispatch {
    Worker(NativeWorkerBrokerDispatch),
    Decision(NativeDecisionBrokerDispatch),
    Check(NativeBuiltinCheckerDispatch),
}
/// A release build has exactly one wire option: the enrolled provider. The
/// private test alternative owns its numeric loopback listener; it accepts
/// no address, external account, approval callback or command-line option.
enum Wire {
    Official,
    #[cfg(test)]
    Local(crate::client::restricted_budget::NativeRoleFixture),
    #[cfg(test)]
    LocalDual {
        primary: crate::client::restricted_budget::NativeRoleFixture,
        london: london::LondonFixture,
    },
    #[cfg(test)]
    LocalAnthropic {
        primary: crate::client::restricted_budget::NativeRoleFixture,
        anthropic: crate::client::restricted_budget::NativeRoleFixture,
    },
}
impl Wire {
    fn london_registration(
        &self,
    ) -> Option<&std::sync::Arc<super::london_role::LondonRegistration>> {
        match self {
            #[cfg(test)]
            Self::LocalDual { london, .. } => Some(london.registration()),
            _ => None,
        }
    }
}
impl ConfirmedDispatch {
    fn start(self, wire: &Wire) -> NativeRoleCompletion {
        match (self, wire) {
            (Self::Check(dispatch), _) => dispatch.start(),
            (Self::Worker(dispatch), Wire::Official) => dispatch.start(),
            (Self::Decision(dispatch), Wire::Official) => dispatch.start(),
            #[cfg(test)]
            (Self::Worker(dispatch), Wire::Local(peer)) => dispatch.start_fixture(peer.clone()),
            #[cfg(test)]
            (Self::Decision(dispatch), Wire::Local(peer)) => dispatch.start_fixture(peer.clone()),
            #[cfg(test)]
            (Self::Decision(dispatch), Wire::LocalDual { primary, .. }) => {
                dispatch.start_fixture(primary.clone())
            }
            #[cfg(test)]
            (Self::Worker(dispatch), Wire::LocalDual { primary, .. }) => {
                if dispatch.is_london_worker() {
                    dispatch.start_london_fixture()
                } else {
                    dispatch.start_fixture(primary.clone())
                }
            }
            #[cfg(test)]
            (Self::Decision(dispatch), Wire::LocalAnthropic { primary, .. }) => {
                dispatch.start_fixture(primary.clone())
            }
            #[cfg(test)]
            (Self::Worker(dispatch), Wire::LocalAnthropic { primary, anthropic }) => {
                if dispatch.is_anthropic_worker() {
                    dispatch.start_anthropic_fixture(anthropic.clone())
                } else {
                    dispatch.start_fixture(primary.clone())
                }
            }
        }
    }
}

struct ExportView(PrivateProjectPatchOffer);
impl ApprovalView for ExportView {
    fn lines(&self) -> Vec<String> {
        let offer = &self.0;
        vec![
            "Separate reviewed private patch export; this never applies to the original checkout."
                .into(),
            format!("Revision: {} / SHA256 {}", offer.revision(), offer.digest()),
            format!(
                "Explicit private destination: {}",
                native_disclosure::quoted_path_text(
                    offer
                        .destination()
                        .to_str()
                        .expect("native export path exact display")
                )
            ),
            "Exact reviewed patch (escaped for terminal display):".into(),
            native_disclosure::quoted_path_text(offer.patch()),
            "Data-only patch file. No provider request, Git or original project modification."
                .into(),
        ]
    }
    fn code(&self) -> &str {
        self.0.code()
    }
}

enum ExportResult {
    Recorded(Value),
    ApprovalFailed(ApprovalFailure),
}

impl ExportResult {
    fn finish(self, run: &SwarmOutcome) -> (Value, i32) {
        match self {
            Self::Recorded(report) => (report, run.exit_code()),
            Self::ApprovalFailed(failure) => {
                // Only SIGINT observed by the still-pending approval interrupts
                // the command. A typed "no" or a stop after commit is not that.
                let code = if failure == ApprovalFailure::Cancelled {
                    130
                } else {
                    run.exit_code()
                };
                (
                    json!({"status":"not_exported","reason":failure.reason(),"original_applied":false}),
                    code,
                )
            }
        }
    }
}

async fn export_verified(
    tty: &TrustedTty,
    handle: &mut SwarmHandle,
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
    stop: &watch::Receiver<bool>,
) -> ExportResult {
    let Ok((tree, reviewed)) = handle.take_verified_project() else {
        return ExportResult::Recorded(
            json!({"status":"not_exported","reason":"no current verified reaped artifact","original_applied":false}),
        );
    };
    let Ok(offer) = host.prepare_project_patch_export(conversation, &tree, &reviewed) else {
        return ExportResult::Recorded(
            json!({"status":"not_exported","reason":"private export admission unavailable","original_applied":false}),
        );
    };
    let view = ExportView(offer);
    let input = match tty.review(&view, stop).await {
        Ok(input) => input,
        Err(error) => {
            host.cancel_project_patch_export();
            return ExportResult::ApprovalFailed(ApprovalFailure::classify(&error));
        }
    };
    if let Err(error) = tty.current(&input, stop, None) {
        host.cancel_project_patch_export();
        return ExportResult::ApprovalFailed(ApprovalFailure::classify(&error));
    }
    ExportResult::Recorded(host.confirm_project_patch_export(conversation,&tree,view.0,&input.code,input.expires)
        .map_or_else(
            |_| json!({"status":"not_exported","reason":"reviewed export was refused","original_applied":false}),
            |patch| json!({"status":"exported","destination_shown_on_native_tty":true,"sha256":patch.sha256(),"original_applied":false}),
        ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrontendStop {
    Approval(ApprovalFailure),
    /// The broker already withdrew this exact offer after the active run's
    /// provider ledger froze. The joined scheduler, not the reader, owns why.
    RetiredAfterProviderFreeze,
    HostPrepare,
    HostConfirm,
    Output,
    RunCancelled,
}
impl FrontendStop {
    fn after_refusal(self, user_stop: bool, provider_failed: impl FnOnce() -> bool) -> Self {
        if !matches!(self, Self::Approval(ApprovalFailure::Retired)) {
            return self;
        }
        if user_stop {
            Self::RunCancelled
        } else if provider_failed() {
            Self::RetiredAfterProviderFreeze
        } else {
            self
        }
    }
    fn replaces_outcome(
        self,
        joined: &SwarmOutcome,
        provider_failed: impl FnOnce() -> bool,
    ) -> bool {
        // Never release an artifact on a withdrawn approval. The scheduler
        // alone owns its non-success cause, including a prior user stop.
        if matches!(self, Self::RetiredAfterProviderFreeze) {
            return joined.is_verified();
        }
        // For an explicit stop drive() called handle.stop(). The scheduler
        // checks that token in finish(): if it observed the stop before fixing
        // its outcome, the joined report is Cancelled, not Paused/Blocked.
        // Do not overwrite an already-fixed, evidenced provider terminal.
        if matches!(
            self,
            Self::RunCancelled | Self::Approval(ApprovalFailure::Cancelled)
        ) && matches!(
            joined,
            SwarmOutcome::Paused {
                reason: crate::swarm::PauseReason::ProviderRefused { .. }
            } | SwarmOutcome::Blocked { .. }
        ) && provider_failed()
        {
            return false;
        }
        !joined.is_verified()
    }
    fn apply_after_join(self, report: &mut SwarmReport, provider_failed: impl FnOnce() -> bool) {
        if !self.replaces_outcome(&report.outcome, provider_failed) {
            return;
        }
        let reason = self.reason();
        report.outcome = if self.cancelled() {
            SwarmOutcome::Cancelled
        } else {
            SwarmOutcome::Blocked {
                reason: reason.into(),
            }
        };
        report.summary = if matches!(self, Self::RunCancelled | Self::Output) {
            format!("{reason}. Previously settled usage retained.")
        } else {
            format!("{reason}; no request from the refused approval started. Previously settled usage retained.")
        };
    }
    fn reason(self) -> &'static str {
        match self {
            Self::Approval(failure) => failure.reason(),
            Self::RetiredAfterProviderFreeze => {
                "native approval retired after the provider run froze; no verified result"
            }
            Self::HostPrepare => "native role or required checker admission failed",
            Self::HostConfirm => "native host could not confirm the current exact request",
            Self::Output => "headless report output unavailable; stopped and joined",
            Self::RunCancelled => {
                "user stopped the run; earlier dispatched requests may have started"
            }
        }
    }
    fn cancelled(self) -> bool {
        matches!(self, Self::RunCancelled)
            || matches!(self, Self::Approval(failure) if failure.is_cancelled())
    }
}

struct DriveResult {
    report: SwarmReport,
    output_error: Option<anyhow::Error>,
}

/// Wait only for the boolean state, not a borrow guard that could cross a
/// sibling select branch and prevent the signal sender from advancing.
async fn wait_for_stop(receiver: &mut watch::Receiver<bool>) {
    let _ = receiver.wait_for(|value| *value).await;
}

async fn approve_dispatch(
    tty: &TrustedTty,
    mut offer: Pending,
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
    stop: &watch::Receiver<bool>,
    wire: &Wire,
    provider_failed: impl Fn() -> bool + Send + Sync,
) -> std::result::Result<NativeRoleCompletion, FrontendStop> {
    // Observe the exact offer's withdrawal and the owned ledger *before*
    // rejecting or dropping anything. A later freeze caused by cleanup
    // must not retroactively masquerade as the reason for a refusal.
    let failure = |error: &anyhow::Error| {
        FrontendStop::Approval(ApprovalFailure::classify(error))
            .after_refusal(*stop.borrow(), &provider_failed)
    };
    loop {
        let watch = offer.native_watch();
        let input = match tty.review(&offer, stop).await {
            Ok(input) => input,
            Err(error) => {
                let refused = failure(&error);
                offer.reject();
                return Err(refused);
            }
        };
        if let Err(error) = tty.current(&input, stop, watch.as_ref()) {
            let refused = failure(&error);
            offer.reject();
            return Err(refused);
        }
        let dispatch = offer
            .confirm(host, conversation, &input.code, input.expires)
            .map_err(|_| FrontendStop::HostConfirm)?;
        // Confirmation is not dispatch. Recheck the same native TTY and the
        // original offer lease again just before transferring to its supervisor.
        tty.current(&input, stop, watch.as_ref())
            .map_err(|error| failure(&error))?;
        match dispatch {
            ControlFlow::Continue(dispatch) => return Ok(dispatch.start(wire)),
            // Never interpret the old keystrokes as consent to the new balance.
            ControlFlow::Break(fresh) => offer = fresh,
        }
    }
}

async fn drive(
    surface: &mut Surface,
    handle: &mut SwarmHandle,
    broker: &mut BuiltinProjectBrokerHost,
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
    stop: &watch::Receiver<bool>,
    wire: &Wire,
) -> Result<DriveResult> {
    let Surface { tty, output } = surface;
    let mut stopping = false;
    let mut broker_open = true;
    let mut output_error = None;
    let mut frontend_stop = None;
    let mut completions = Vec::new();
    let mut signal = stop.clone();
    // A signal during terminal review/output must retire queued and active
    // role operations immediately, even when the actor awaits the tty.
    let mut forward_stop = stop.clone();
    let run_cancel = handle.cancel_token();
    let forward = tokio::spawn(async move {
        wait_for_stop(&mut forward_stop).await;
        run_cancel.cancel();
    });
    let mut result = loop {
        tokio::select! {
            biased;
            () = wait_for_stop(&mut signal), if !stopping => {
                frontend_stop.get_or_insert(FrontendStop::RunCancelled);
                handle.stop();
                stopping = true;
            }
            event = handle.events.recv() => match event {
                Some(SwarmEvent::Finished { report }) => break Ok(*report),
                Some(event) => if output_error.is_none() {
                    if let Err(error) = output.event(&event, stop).await {
                        output_error = Some(error);
                        frontend_stop.get_or_insert(FrontendStop::Output);
                        handle.stop();
                        stopping = true;
                    }
                },
                None => break Err(anyhow::anyhow!("swarm disconnected before its final report")),
            },
            request = broker.next(), if !stopping && broker_open => match request {
                Some(request) => {
                    #[cfg(test)]
                    london_fixture_tests::inject_correction(wire, handle, &request);
                    let Ok(offer)=Pending::prepare(request,broker,host,conversation) else {
                        frontend_stop.get_or_insert(FrontendStop::HostPrepare);
                        handle.stop();
                        stopping=true;
                        continue;
                    };
                    match approve_dispatch(tty,offer,host,conversation,stop,wire, || handle.first_freeze_is_provider_failure()).await {
                        Ok(completion)=>completions.push(completion),
                        Err(refused)=>{
                            frontend_stop.get_or_insert(refused);
                            // A withdrawn offer can never dispatch. Do not turn
                            // an already-frozen peer's terminal result into a
                            // new global cancellation while the scheduler folds it.
                            if !matches!(refused, FrontendStop::RetiredAfterProviderFreeze) {
                                handle.stop();
                            }
                            stopping=true;
                        }
                    }
                    if *stop.borrow() { handle.stop(); stopping = true; }
                },
                None => broker_open = false,
            }
        }
    };
    // Retire on any disconnected outcome, and always join every supervisor
    // as well as the scheduler before terminal reporting or artifact access.
    if result.is_err() {
        handle.stop();
    }
    let reap = handle.reap().await;
    let mut joined = reap.is_ok();
    for completion in completions {
        joined &= completion.wait().await.is_ok();
    }
    forward.abort();
    let _ = forward.await;
    if let (Some(stopped), Ok(report)) = (frontend_stop, &mut result) {
        stopped.apply_after_join(report, || handle.first_freeze_is_provider_failure());
    }
    if !joined {
        if let Ok(report) = &mut result {
            report.outcome = SwarmOutcome::Blocked {
                reason: "native role or scheduler supervisor did not join cleanly".into(),
            };
            report.summary = "Native work did not join cleanly; no verified artifact".into();
        }
        handle.stop();
    }
    Ok(DriveResult {
        report: result?,
        output_error,
    })
}

/// Non-authorizing options parsed by the native CLI. A native foreground tty
/// and each exact one-use approval are independently required by this driver.
pub struct Options<'a> {
    pub cwd: &'a Path,
    pub prompt: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub selection: ProjectSelection,
    pub overrides: super::SwarmRunOverrides,
    pub version: &'a str,
    pub deny_network: bool,
}

pub struct Surface {
    tty: TrustedTty,
    output: ReportOutput,
}

impl Surface {
    /// Call before ordinary CLI settings, profile, logging or provider startup.
    pub fn probe() -> Result<()> {
        trusted_tty::probe()
    }

    pub fn open(json: bool) -> Result<Self> {
        Ok(Self {
            tty: TrustedTty::open()?,
            output: ReportOutput::open(json)?,
        })
    }
    pub fn is_cancelled(error: &anyhow::Error) -> bool {
        ApprovalFailure::classify(error).is_cancelled()
    }
    /// A separate, latched second interrupt can abandon unstarted stdout
    /// records (including a blocked final report), never a supervisor join,
    /// a local retention notice or a record that has already written bytes.
    pub fn stop_new_reports_on(&mut self, interrupt: watch::Receiver<bool>) {
        self.output.stop_new_reports = Some(interrupt);
    }
    pub async fn report_failure(&mut self, text: &str, stop: &watch::Receiver<bool>) -> Result<()> {
        self.output.write(text, stop, true).await
    }
    pub async fn execute(
        &mut self,
        options: Options<'_>,
        stop: &watch::Receiver<bool>,
    ) -> Result<i32> {
        self.execute_using(options, stop, &Wire::Official).await
    }
    async fn execute_using(
        &mut self,
        options: Options<'_>,
        stop: &watch::Receiver<bool>,
        wire: &Wire,
    ) -> Result<i32> {
        let Options {
            cwd,
            prompt,
            model,
            effort,
            selection,
            overrides,
            version,
            deny_network,
        } = options;
        // Fail before opening even a provider profile/credential, let alone
        // starting billable model work, when this optional worker is absent.
        let fixed_login = selection
            .builtin_checks()
            .iter()
            .any(super::BuiltinProjectCheck::is_oms_login);
        if selection.needs_worker_preflight() {
            ensure!(!*stop.borrow(), "cancelled before local verifier readiness");
            let chosen = selection.clone();
            tokio::task::spawn_blocking(move || chosen.preflight_builtin_worker())
                .await
                .context("local verifier readiness did not join")??;
        }
        let prompt = task_prompt(prompt, stop).await?;
        super::config::check_native_prompt(&prompt)?;
        ensure!(!*stop.borrow(), "cancelled before provider preparation");
        super::validate_native_headless_storage(cwd)?;
        let profile = super::NativeHeadlessProfile::resolve(model, effort)?;
        let mut host = SwarmHostIntake::default();
        // Model/effort, exact configured roles and budget are pure metadata. A
        // request that cannot run must not open even the selected credential vault.
        let preflight = host.headless_preflight_with_registration(
            &overrides,
            &profile,
            wire.london_registration().map(AsRef::as_ref),
        )?;
        if fixed_login {
            preflight.check_fixed_login_roles()?;
        }
        let london_worker = preflight.london_worker();
        let client = profile.client("oms-cli-swarm", version)?;
        let policy = Policy::workspace_write([cwd.to_owned()]).allow_network(!deny_network);
        let mut conversation = Conversation::spawn_native_swarm_host(client, cwd, policy)?;
        let result = async {
        let offer = host.prepare_project_worktree(&conversation, selection)?;
        let view = ProjectView(offer,preflight.summary());
        let input = self.tty.review(&view, stop).await?;
        self.tty.current(&input, stop, None)?;
        let ProjectView(offer, _) = view;
        let tree = host.confirm_project_worktree(offer, &input.code, &conversation, input.expires)?;
        self.tty.current(&input, stop, None)?;
        ensure!(!*stop.borrow(), "cancelled before any provider role request");
        if london_worker {
            // No coordinator or model invocation starts until the foreign
            // account was independently checked by read-only consent. This
            // is still not consent to disclose the Worker task or code.
            london::authorize(&self.tty, &mut host, &conversation, &tree, stop, wire).await?;
        }
        if let Some(profile) = preflight.anthropic_profile() {
            anthropic::authorize(&self.tty, &mut host, &conversation, &tree, profile, stop, wire).await?;
        }
        let (mut handle, mut broker) = host.start_builtin_project(&conversation, tree, prompt, overrides, preflight)?;
        let driven = drive(self, &mut handle, &mut broker, &mut host, &conversation, stop, wire).await?;
        let export = if driven.report.outcome.is_verified() && driven.output_error.is_none() {
            export_verified(&self.tty, &mut handle, &mut host, &conversation, stop).await
        } else {
            ExportResult::Recorded(json!({"status":"not_exported","reason":"run not verified or report output unavailable","original_applied":false}))
        };
        Ok::<_, anyhow::Error>((driven, export))
    }.await;
        // Actual retained/unknown private storage inventory is only revealed on
        // the still trusted local controlling terminal, even on refusal/failure.
        let retained = host.take_project_retention_update();
        let retention_shown = self.tty.report_retention(&retained).await.is_ok();
        conversation.shutdown().await;
        let (driven, export) = result.map_err(|error| {
            if !retention_shown && !retained.is_empty() {
                error.context(
                "private retention notice could not be displayed on the local controlling terminal",
            )
            } else {
                error
            }
        })?;
        if let Some(error) = driven.output_error {
            return Err(error);
        }
        let (mut export, code) = export.finish(&driven.report.outcome);
        export["retention_notice"] = if retained.is_empty() {
            json!("none")
        } else if retention_shown {
            json!("shown_on_native_tty")
        } else {
            json!("native_tty_unavailable_no_paths_disclosed")
        };
        self.output
            .final_report(&driven.report, export, stop)
            .await?;
        Ok(code)
    }
}

#[cfg(test)]
pub(in crate::swarm) fn fixture_native_approval_pages(lines: &[String]) -> Result<Vec<String>> {
    trusted_tty::approval_pages(lines, (80, 24))
}

#[cfg(test)]
mod driver_fixture;
#[cfg(test)]
mod report_output_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_correlated_broker_retirement_yields_to_the_joined_report() {
        use FrontendStop::{Approval, RetiredAfterProviderFreeze, RunCancelled};
        let retired = Approval(ApprovalFailure::Retired);
        assert_eq!(
            retired.after_refusal(false, || true),
            RetiredAfterProviderFreeze
        );
        assert_eq!(retired.after_refusal(false, || false), retired);
        assert_eq!(
            retired.after_refusal(true, || panic!("user stopped first")),
            RunCancelled
        );
        for independent in [
            Approval(ApprovalFailure::UserRejected),
            Approval(ApprovalFailure::Cancelled),
            Approval(ApprovalFailure::Expired),
            Approval(ApprovalFailure::TerminalChanged),
            Approval(ApprovalFailure::InputInvalid),
            Approval(ApprovalFailure::TerminalUnavailable),
            FrontendStop::HostPrepare,
            FrontendStop::HostConfirm,
        ] {
            assert_eq!(
                independent.after_refusal(false, || panic!("unrelated ledger")),
                independent
            );
        }
        let blocked = SwarmOutcome::Blocked {
            reason: "scheduler evidence".into(),
        };
        let paused = SwarmOutcome::Paused {
            reason: crate::swarm::PauseReason::ProviderRefused {
                role: SwarmRole::Worker,
                provider_id: "openai".into(),
                http_status: 429,
            },
        };
        let earlier_stop = SwarmOutcome::Cancelled;
        for scheduler_first in [&paused, &blocked] {
            assert!(!RetiredAfterProviderFreeze.replaces_outcome(scheduler_first, || true));
            for signal in [RunCancelled, Approval(ApprovalFailure::Cancelled)] {
                assert!(!signal.replaces_outcome(scheduler_first, || true));
                assert!(signal.replaces_outcome(scheduler_first, || false));
                assert!(signal.replaces_outcome(&earlier_stop, || panic!(
                    "no retroactive provider priority"
                )));
            }
            for independent in [
                Approval(ApprovalFailure::UserRejected),
                Approval(ApprovalFailure::Expired),
                Approval(ApprovalFailure::TerminalChanged),
                retired,
            ] {
                assert!(independent
                    .replaces_outcome(scheduler_first, || panic!("independent frontend failure")));
            }
        }
        assert!(!RetiredAfterProviderFreeze.replaces_outcome(&earlier_stop, || true));
        assert!(RetiredAfterProviderFreeze.replaces_outcome(&SwarmOutcome::Verified, || true));
    }

    #[test]
    fn headless_export_refusal_reports_exact_typed_reason_without_path() {
        for failure in [
            ApprovalFailure::UserRejected,
            ApprovalFailure::Cancelled,
            ApprovalFailure::Expired,
            ApprovalFailure::Retired,
            ApprovalFailure::TerminalChanged,
            ApprovalFailure::InputInvalid,
            ApprovalFailure::TerminalUnavailable,
        ] {
            let (report, code) =
                ExportResult::ApprovalFailed(failure).finish(&SwarmOutcome::Verified);
            assert_eq!(
                code,
                if failure == ApprovalFailure::Cancelled {
                    130
                } else {
                    0
                }
            );
            assert_eq!(report["reason"], failure.reason());
            assert_eq!(report["status"], "not_exported");
            assert_eq!(report["original_applied"], false);
            assert_eq!(report.as_object().unwrap().len(), 3);
        }
    }

    #[tokio::test]
    async fn headless_prompt_offset_fixture_child() {
        if std::env::var_os("OMS199_PROMPT_OFFSET_FIXTURE").is_none() {
            return;
        }
        let (_sender, stop) = watch::channel(false);
        let actual = task_prompt(None, &stop).await.unwrap();
        assert_eq!(actual, "ordinary task suffix");
        writeln!(std::io::stdout().lock(), "PROMPT_OFFSET_OK").unwrap();
    }
}

#[cfg(test)]
mod london_fixture_tests;

#[cfg(test)]
mod anthropic_contract_fixture;
