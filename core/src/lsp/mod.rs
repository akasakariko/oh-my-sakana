//! Default-on, session-owned C diagnostics in an approved workspace.
//! Executable authority comes from fixed trusted installed system locations
//! or an explicit operator selection, never repository or tool/model input.
mod changes;
mod correlate;
mod projection;
#[cfg(test)]
pub mod tests;
mod wire;

pub use changes::Observer;
use changes::{Changes, Snapshot};
use wire::{Client, Wire};

use anyhow::{ensure, Context as _, Result};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::agent::AgentState;
use crate::policy::Policy;
use crate::project_instructions::Workspace;
use crate::session::{bounded_diagnostic_probe, verify_workspace, Verification};

const DEADLINE: Duration = Duration::from_secs(5);
const SHUTDOWN: Duration = Duration::from_millis(250);
const MAX_NEW: usize = 8;
type Launcher = dyn Fn() -> Result<Wire> + Send + Sync;
type Availability = dyn Fn() -> bool + Send + Sync;
type TrustCheck = dyn Fn() -> Verification + Send + Sync;

struct Settings {
    enabled: bool,
    workspace: Option<PathBuf>,
    program: Option<PathBuf>,
}

impl Settings {
    fn from_env() -> Self {
        Self::from_values(
            std::env::var_os("OMS_LSP_C"),
            std::env::var_os("OMS_LSP_C_WORKSPACE"),
            std::env::var_os("OMS_LSP_CLANGD"),
        )
    }

    fn from_values(
        enabled: Option<std::ffi::OsString>,
        workspace: Option<std::ffi::OsString>,
        program: Option<std::ffi::OsString>,
    ) -> Self {
        let enabled = enabled.is_none_or(|value| {
            value.to_str().is_some_and(|s| {
                matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes")
            })
        });
        Self {
            enabled,
            workspace: workspace.map(PathBuf::from),
            program: program.map(PathBuf::from),
        }
    }
}

fn same_workspace(origin: &Workspace, path: &Path) -> bool {
    Workspace::open(path).is_ok_and(|actual| origin.same(&actual))
}

fn select_explicit(path: &Path, cwd: &Path, root: &Path, identity: &Path) -> Option<PathBuf> {
    let has_parent = path
        .components()
        .any(|c| c == std::path::Component::ParentDir);
    (path.is_absolute() && !has_parent && !path.starts_with(cwd) && !path.starts_with(root))
        .then(|| path.canonicalize().ok())
        .flatten()
        .filter(|p| !p.starts_with(identity) && p.is_file())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn trusted_installed(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    if !path.is_absolute()
        || !path
            .parent()
            .is_some_and(crate::sandbox::trusted_compiler_resource)
        || !path.symlink_metadata().is_ok_and(|m| m.uid() == 0)
    {
        return None;
    }
    let actual = path.canonicalize().ok()?;
    (crate::sandbox::trusted_compiler_resource(&actual)
        && actual
            .metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.mode() & 0o111 != 0))
    .then_some(actual)
}

fn discover_installed(end: std::time::Instant) -> Option<PathBuf> {
    if std::time::Instant::now() >= end {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        // Fixed system package locations only (never PATH or a project
        // executable). Support distro packages named clangd-N as well.
        trusted_installed(Path::new("/usr/bin/clangd")).or_else(|| {
            (14..=99)
                .rev()
                .take_while(|_| std::time::Instant::now() < end)
                .find_map(|version| {
                    trusted_installed(&PathBuf::from(format!("/usr/bin/clangd-{version}")))
                })
        })
    }
    #[cfg(target_os = "macos")]
    {
        // Skip /usr/bin/clangd: this may be a dynamic Xcode selection shim.
        ["/Library/Developer/CommandLineTools/usr/bin/clangd",
         "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clangd"]
            .into_iter().take_while(|_| std::time::Instant::now() < end)
            .find_map(|path| trusted_installed(Path::new(path)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

// Reject known unlaunchable paths before taking any diagnostic snapshots.
// The actual sandbox still validates its opened handles and resource grants.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn eligible_program(program: &Path, identity: &Path, automatic: bool) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    crate::sandbox::diagnostic_backend_present()
        && !program.starts_with(identity)
        && program.canonicalize().ok().as_deref() == Some(program)
        && program
            .metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.mode() & 0o111 != 0)
        && (!automatic || crate::sandbox::trusted_compiler_resource(program))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn eligible_program(_program: &Path, _identity: &Path, _automatic: bool) -> bool {
    false
}

pub struct Diagnostics {
    root: Arc<Path>,
    origin: Option<Arc<Workspace>>,
    trust: Option<Arc<TrustCheck>>,
    available: Option<Arc<Availability>>,
    launch: Arc<Launcher>,
    launch_slot: Arc<Semaphore>,
    lane: AsyncMutex<()>,
    idle: Mutex<Option<Client>>,
    closed: CancellationToken,
    timeout: Duration,
}

impl Diagnostics {
    pub(crate) fn configured(agent: &AgentState) -> Option<Self> {
        Self::configured_with(agent, Settings::from_env(), discover_installed)
    }

    fn configured_with(
        agent: &AgentState,
        settings: Settings,
        discover: impl Fn(std::time::Instant) -> Option<PathBuf> + Send + Sync + 'static,
    ) -> Option<Self> {
        if !settings.enabled || agent.parent_agent().is_some() || agent.planning {
            return None;
        }
        let (origin, deferred) = agent.middleware_host().agent_rules.diagnostic_workspace()?;
        let cwd = agent.cwd();
        if !same_workspace(&origin, cwd) {
            return None;
        }
        let workspace = settings.workspace.as_deref().unwrap_or(cwd);
        Self::select(
            cwd,
            agent.policy(),
            workspace,
            settings.program.as_deref(),
            Some(origin),
            deferred,
            discover,
        )
    }

    #[cfg(test)]
    fn pinned(cwd: &Path, policy: &Policy, workspace: &Path, clangd: &Path) -> Option<Self> {
        if !clangd.is_absolute() {
            return None;
        }
        Self::select(cwd, policy, workspace, Some(clangd), None, false, |_| None)
    }

    fn select(
        cwd: &Path,
        policy: &Policy,
        workspace: &Path,
        requested: Option<&Path>,
        origin: Option<Arc<Workspace>>,
        deferred: bool,
        discover: impl Fn(std::time::Instant) -> Option<PathBuf> + Send + Sync + 'static,
    ) -> Option<Self> {
        if !workspace.is_absolute() || !policy.check_read(cwd) || !policy.check_write(cwd) {
            return None;
        }
        let identity = cwd.canonicalize().ok()?;
        let root = crate::pathutils::resolve_symlinks(cwd)?;
        if workspace.canonicalize().ok().as_ref() != Some(&identity) || !policy.check_read(&root) {
            return None;
        }
        // Check availability only once an eligible writer needs its baseline.
        // Reuse the bounded foreground probe; never start the process until a
        // successful commit. A bad explicit pin never earns a fallback.
        let requested = requested.map(Path::to_owned);
        let automatic = requested.is_none();
        let working = root.clone();
        let approved = origin.as_ref().map(Arc::clone);
        let location = identity.clone();
        let cwd = cwd.to_owned();
        let selected_root = root.clone();
        let find = Arc::new(move |end| {
            let selected = requested.as_ref().map_or_else(
                || discover(end),
                |path| select_explicit(path, &cwd, &selected_root, &location),
            )?;
            (std::time::Instant::now() < end && eligible_program(&selected, &location, automatic))
                .then_some(selected)
        });
        let chosen = Arc::new(OnceLock::<Option<PathBuf>>::new());
        let selected = Arc::new(move || {
            chosen
                .get_or_init(|| {
                    let find = Arc::clone(&find);
                    bounded_diagnostic_probe(move |end| find(end)).flatten()
                })
                .clone()
        });
        let probe = Arc::clone(&selected);
        let launch = move || {
            let installed = selected().context("installed language server unavailable")?;
            ensure!(
                eligible_program(&installed, &identity, automatic)
                    && working.canonicalize().ok().as_ref() == Some(&identity)
                    && approved
                        .as_ref()
                        .is_none_or(|o| same_workspace(o, &working)),
                "launch path changed"
            );
            Wire::open(&installed, &working)
        };
        let mut diagnostics = Self::new(root, Arc::new(launch), DEADLINE);
        if deferred {
            let retained = origin.as_ref().map(Arc::clone);
            diagnostics.trust = Some(Arc::new(move || {
                retained
                    .as_ref()
                    .map_or(Verification::Unavailable, |origin| {
                        verify_workspace(Arc::clone(origin))
                    })
            }));
        }
        diagnostics.origin = origin;
        diagnostics.available = Some(Arc::new(move || probe().is_some()));
        Some(diagnostics)
    }

    fn new(root: PathBuf, launch: Arc<Launcher>, timeout: Duration) -> Self {
        Self {
            root: Arc::from(root),
            origin: None,
            trust: None,
            available: None,
            launch,
            launch_slot: Arc::new(Semaphore::new(1)),
            lane: AsyncMutex::default(),
            idle: Mutex::default(),
            closed: CancellationToken::new(),
            timeout,
        }
    }

    pub(crate) fn observer(&self) -> Option<Observer> {
        (!self.closed.is_cancelled()
            && self
                .origin
                .as_ref()
                .is_none_or(|o| same_workspace(o, &self.root)))
        .then(|| {
            Observer::new(
                Arc::clone(&self.root),
                self.origin.as_ref().map(Arc::clone),
                self.trust.as_ref().map(Arc::clone),
                self.available.as_ref().map(Arc::clone),
            )
        })
    }

    async fn start(
        &self,
        cancel: &CancellationToken,
        end: Instant,
        view: Arc<projection::View>,
    ) -> Result<Client> {
        let open = Arc::clone(&self.launch);
        let slot = Arc::clone(&self.launch_slot).try_acquire_owned()?;
        let stopped = self.closed.clone();
        let cancelled = cancel.clone();
        // Some OS process managers are synchronous. If a timeout wins, the
        // one launch slot stays occupied until this job releases its guard.
        let wire = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            ensure!(
                !stopped.is_cancelled() && !cancelled.is_cancelled() && Instant::now() < end,
                "closed"
            );
            open()
        })
        .await??;
        let virtual_root = projection::virtual_root(&self.root);
        let root = reqwest::Url::from_directory_path(&virtual_root)
            .map_err(|()| anyhow::anyhow!("invalid workspace URI"))?;
        let mut client = Client::initialize(wire, root.as_str()).await?;
        client.load_view(&virtual_root, view, self).await?;
        Ok(client)
    }

    async fn activate(
        &self,
        cancel: &CancellationToken,
        end: Instant,
        view: &Arc<projection::View>,
    ) -> Result<Client> {
        self.require_current_trust().await?;
        let idle = self.idle.lock().unwrap().take().filter(|c| c.view == *view);
        match idle {
            Some(c) => Ok(c),
            None => self.start(cancel, end, Arc::clone(view)).await,
        }
    }

    fn discard_idle(&self) {
        let idle = self.idle.lock().unwrap().take();
        drop(idle);
    }

    // A headless cwd-only rule snapshot is intentionally dynamic. The
    // ordinary interactive snapshot remains pinned; only this optional
    // diagnostic capability needs separate, fresh admission for every
    // writer and before transmitting another editor view to the peer.
    async fn require_current_trust(&self) -> Result<()> {
        let Some(check) = self.trust.as_ref().map(Arc::clone) else {
            return Ok(());
        };
        let result = tokio::task::spawn_blocking(move || check())
            .await
            .unwrap_or(Verification::Unavailable);
        match result {
            Verification::Approved => Ok(()),
            Verification::Refused => {
                self.discard_idle();
                Err(Unavailable::TrustRefused.into())
            }
            Verification::Unavailable => {
                self.discard_idle();
                Err(Unavailable::TrustUnknown.into())
            }
        }
    }

    fn unavailable_reason(&self, receipt: &Observer) -> Option<&'static str> {
        if receipt.verification() == Some(Verification::Unavailable) {
            Some("workspace trust could not be verified")
        } else if self
            .available
            .as_ref()
            .is_some_and(|available| !available())
        {
            Some("installed language server unavailable")
        } else {
            None
        }
    }

    async fn capture_batch(&self, policy: &Policy, changes: Changes) -> Result<projection::Batch> {
        // A patch can change both source files and the dynamic prompt itself.
        // Recheck after the writer commits, before reading any dependencies.
        self.require_current_trust().await?;
        let root = Arc::clone(&self.root);
        let policy = policy.clone();
        let origin = self.origin.as_ref().map(Arc::clone);
        let capture_slot = Arc::clone(&self.launch_slot).try_acquire_owned()?;
        tokio::task::spawn_blocking(move || {
            let _slot = capture_slot;
            ensure!(
                origin.as_ref().is_none_or(|o| same_workspace(o, &root)),
                Unavailable::Changed
            );
            let batch = projection::Batch::capture(&root, &policy, changes, origin.as_deref())
                .context(Unavailable::HeaderView)?;
            ensure!(
                origin.as_ref().is_none_or(|o| same_workspace(o, &root)),
                Unavailable::Changed
            );
            Ok(batch)
        })
        .await?
    }

    pub(crate) async fn report(
        &self,
        receipt: &Observer,
        policy: &Policy,
        cancel: &CancellationToken,
    ) -> String {
        let changes = receipt.take();
        let verification = receipt.verification();
        if matches!(
            verification,
            Some(Verification::Refused | Verification::Unavailable)
        ) {
            self.discard_idle();
        }
        // An earlier file in a compound writer may already have a snapshot.
        // A refused later admission invalidates the entire receipt, even if
        // trust is restored before the writer returns.
        if verification == Some(Verification::Refused) {
            return String::new();
        }
        if changes.targets().next().is_none() {
            return String::new();
        }
        if let Some(reason) = self.unavailable_reason(receipt) {
            return unavailable(reason);
        }
        let end = Instant::now() + self.timeout;
        // A failed/cancelled/partially framed client is never reused. Taking
        // its owner out of the slot also makes dropping this future safe.
        let work = async {
            let _lane = self.lane.lock().await;

            let batch = self.capture_batch(policy, changes).await?;
            let mut baselines = std::collections::BTreeMap::new();
            let has_baseline = batch.changes.targets().any(|(_, (old, new))| {
                matches!((old, new), (Snapshot::Text(_), Snapshot::Text(_)))
            });
            let old = if has_baseline {
                let mut old = self.activate(cancel, end, &batch.before).await?;
                for (path, (before, after)) in batch.changes.targets() {
                    if let (Snapshot::Text(text), Snapshot::Text(_)) = (before, after) {
                        self.require_current_trust().await?;
                        baselines.insert(
                            path.clone(),
                            old.check(
                                source_uri(&self.root, path)?.as_str(),
                                text,
                                path.extension().is_some_and(|ext| ext == "h"),
                            )
                            .await?,
                        );
                    }
                }
                // Never run two children simultaneously. A dependency edit
                // invalidates every cached result in the old epoch.
                (batch.before == batch.after).then_some(old)
            } else {
                None
            };
            let mut client = match old {
                Some(client) => client,
                None => self.activate(cancel, end, &batch.after).await?,
            };
            let report = summarize(&mut client, self, &batch.changes, &baselines).await?;
            // The last compiler response is another asynchronous boundary.
            // Dynamic admission may have expired during that wait: recheck
            // before reopening any of the final source or header snapshots.
            self.require_current_trust().await?;
            let root = Arc::clone(&self.root);
            let policy = policy.clone();
            let origin = self.origin.as_ref().map(Arc::clone);
            let guard = Arc::clone(&self.launch_slot).try_acquire_owned()?;
            let unchanged = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                origin.as_ref().is_none_or(|o| same_workspace(o, &root))
                    && batch.unchanged(&root, &policy, origin.as_deref())
                    && origin.as_ref().is_none_or(|o| same_workspace(o, &root))
            })
            .await?;
            // Revocation during final verification must also take precedence
            // over a concurrent file change or any computed diagnostics.
            self.require_current_trust().await?;
            ensure!(unchanged, Unavailable::Changed);
            let mut idle = self.idle.lock().unwrap();
            ensure!(
                !cancel.is_cancelled() && !self.closed.is_cancelled(),
                "closed"
            );
            *idle = Some(client);
            drop(idle);
            Ok::<_, anyhow::Error>(report)
        };
        tokio::select! { biased;
            ()=self.closed.cancelled()=> unavailable("session closed"),
            ()=cancel.cancelled()=> unavailable("cancelled"),
            result=tokio::time::timeout_at(end,work)=>match result {
                Ok(Ok(report))=>report,
                Ok(Err(error))=>match error.downcast_ref::<Unavailable>() {
                    Some(Unavailable::TrustRefused) => String::new(),
                    Some(reason) => unavailable(&reason.to_string()),
                    None => unavailable("server, sandbox or file snapshot unavailable"),
                },
                Err(_)=>unavailable("language server timed out"),
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        if let Some(client) = self.disconnect() {
            // The OS process-tree guard still terminates a silent server.
            let _ = tokio::time::timeout(SHUTDOWN, client.shutdown()).await;
        }
    }

    pub(crate) fn stop(&self) {
        drop(self.disconnect());
    }

    fn disconnect(&self) -> Option<Client> {
        self.closed.cancel();
        self.idle.lock().unwrap().take()
    }
}

#[derive(Debug)]
enum Unavailable {
    HeaderView,
    Changed,
    TrustRefused,
    TrustUnknown,
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::HeaderView => "local or installed header outside the bounded compiler view",
            Self::Changed => "source or header changed during diagnostics",
            Self::TrustRefused => "workspace trust no longer approved",
            Self::TrustUnknown => "workspace trust could not be verified",
        })
    }
}

impl std::error::Error for Unavailable {}

fn unavailable(reason: &str) -> String {
    format!("\n[LSP diagnostics unavailable: {reason}; edit kept]")
}

fn label(s: &str, limit: usize) -> String {
    s.chars().take(limit).map(|c| if c.is_control() || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { ' ' } else { c }).collect()
}

fn append_new(out: &mut String, file: &str, delta: correlate::Delta<'_>, left: &mut usize) {
    let count = delta.new.len();
    let _ = write!(out, "\n[LSP {file}: ");
    match delta.counts {
        correlate::Counts::Complete { cleared } => {
            let _ = write!(out, "{count} new, {cleared} cleared");
        }
        correlate::Counts::Partial {
            baseline_omitted,
            current_omitted,
        } => {
            if baseline_omitted != 0 {
                let _ = write!(
                    out,
                    "baseline truncated ({baseline_omitted} entries omitted); "
                );
            }
            if current_omitted != 0 {
                let _ = write!(
                    out,
                    "current report truncated ({current_omitted} entries omitted); "
                );
            }
            if baseline_omitted != 0 {
                out.push_str("new and cleared not determined");
            } else if count == 0 {
                out.push_str("no new diagnostics confirmed in sample; cleared not determined");
            } else {
                let _ = write!(out, "at least {count} new; cleared not determined");
            }
        }
    }
    if count > *left {
        let _ = write!(out, "; showing {} of {count} confirmed rows", *left);
    }
    out.push(']');
    for d in delta.new.into_iter().take(*left) {
        let severity = match d.severity {
            Some(1) => "error",
            Some(2) => "warning",
            Some(3) => "information",
            Some(4) => "hint",
            _ => "unspecified",
        };
        let start = &d.range.start;
        let end = &d.range.end;
        let _ = write!(
            out,
            "\n  {file}:{}:{}-{}:{} {severity}: {}",
            u64::from(start.line) + 1,
            u64::from(start.character) + 1,
            u64::from(end.line) + 1,
            u64::from(end.character) + 1,
            label(&d.message, 240)
        );
        *left -= 1;
    }
}

fn source_uri(root: &Path, path: &Path) -> Result<reqwest::Url> {
    reqwest::Url::from_file_path(projection::virtual_root(root).join(path.strip_prefix(root)?))
        .map_err(|()| anyhow::anyhow!("invalid file URI"))
}

async fn summarize(
    client: &mut Client,
    diagnostics: &Diagnostics,
    changes: &Changes,
    baselines: &std::collections::BTreeMap<PathBuf, Arc<wire::Findings>>,
) -> Result<String> {
    let mut out = String::new();
    let mut left = MAX_NEW;
    let root = diagnostics.root.as_ref();
    for (path, (before, after)) in changes.targets() {
        diagnostics.require_current_trust().await?;
        let uri = source_uri(root, path)?;
        let uri = uri.as_str();
        let header = path.extension().is_some_and(|ext| ext == "h");
        let name = label(
            path.strip_prefix(root)?
                .to_str()
                .context("non-UTF-8 file name")?,
            160,
        );
        if after == &Snapshot::Missing {
            client.close_document(uri).await?;
            let _ = write!(out, "\n[LSP {name}: deleted]");
        } else if let (Snapshot::Text(new), true) = (after, before != &Snapshot::Unavailable) {
            let (initial, previous) = if let Snapshot::Text(old) = before {
                (
                    Arc::clone(baselines.get(path).context("missing baseline")?),
                    old.as_str(),
                )
            } else {
                if !header {
                    client.close_document(uri).await?;
                }
                (Arc::default(), "")
            };
            let now = client.check(uri, new, header).await?;
            let delta = correlate::delta(previous, new, &initial, &now);
            append_new(&mut out, &name, delta, &mut left);
        } else {
            client.close_document(uri).await?;
            let _ = write!(
                out,
                "\n[LSP {name}: diagnostics unavailable; bounded UTF-8 snapshots required]"
            );
        }
    }
    if changes.targets_omitted() {
        out.push_str("\n[LSP: additional files not checked (per-edit limit)]");
    }
    Ok(out)
}
