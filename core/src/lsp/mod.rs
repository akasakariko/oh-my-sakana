//! Optional, session-owned C diagnostics. Authority comes from the operator's
//! launch environment, not a repository config, a tool argument or model text.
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
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::policy::Policy;

const DEADLINE: Duration = Duration::from_secs(5);
const SHUTDOWN: Duration = Duration::from_millis(250);
const MAX_NEW: usize = 8;
type Launcher = dyn Fn() -> Result<Wire> + Send + Sync;

pub struct Diagnostics {
    root: Arc<Path>,
    launch: Arc<Launcher>,
    launch_slot: Arc<Semaphore>,
    lane: AsyncMutex<()>,
    idle: Mutex<Option<Client>>,
    closed: CancellationToken,
    timeout: Duration,
}

impl Diagnostics {
    pub(crate) fn configured(cwd: &Path, policy: &Policy) -> Option<Self> {
        let workspace = PathBuf::from(std::env::var_os("OMS_LSP_C_WORKSPACE")?);
        let clangd = PathBuf::from(std::env::var_os("OMS_LSP_CLANGD")?);
        Self::pinned(cwd, policy, &workspace, &clangd)
    }

    fn pinned(cwd: &Path, policy: &Policy, workspace: &Path, clangd: &Path) -> Option<Self> {
        if !workspace.is_absolute() || !clangd.is_absolute() || !policy.check_read(cwd) {
            return None;
        }
        // Canonical identity is for comparing the operator's pin; keep the
        // same native path representation as OMS's own file policy for actual
        // access (Windows canonicalize may add a verbatim prefix).
        let identity = cwd.canonicalize().ok()?;
        let root = crate::pathutils::resolve_symlinks(cwd)?;
        if workspace.canonicalize().ok().as_ref() != Some(&identity) || !policy.check_read(&root) {
            return None;
        }
        // Snapshot the operator's executable selection outside this workspace.
        // A repository-controlled symlink must not choose a different binary
        // between startup and the first edit. Missing/invalid pins retain an
        // unavailable configuration, so a successful edit still explains why.
        let has_parent = clangd
            .components()
            .any(|c| c == std::path::Component::ParentDir);
        let program = (!has_parent && !clangd.starts_with(cwd) && !clangd.starts_with(&root))
            .then(|| clangd.canonicalize().ok())
            .flatten()
            .filter(|p| !p.starts_with(&identity) && p.is_file());
        let working = root.clone();
        let launch = move || {
            let installed = program
                .as_ref()
                .context("invalid installed language server")?;
            ensure!(
                installed.canonicalize().ok().as_ref() == Some(installed)
                    && working.canonicalize().ok().as_ref() == Some(&identity),
                "launch path changed"
            );
            Wire::open(installed, &working)
        };
        Some(Self::new(root, Arc::new(launch), DEADLINE))
    }

    fn new(root: PathBuf, launch: Arc<Launcher>, timeout: Duration) -> Self {
        Self {
            root: Arc::from(root),
            launch,
            launch_slot: Arc::new(Semaphore::new(1)),
            lane: AsyncMutex::default(),
            idle: Mutex::default(),
            closed: CancellationToken::new(),
            timeout,
        }
    }

    pub(crate) fn observer(&self) -> Option<Observer> {
        (!self.closed.is_cancelled()).then(|| Observer::new(Arc::clone(&self.root)))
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
        client.load_view(&virtual_root, view).await?;
        Ok(client)
    }

    async fn activate(
        &self,
        cancel: &CancellationToken,
        end: Instant,
        view: &Arc<projection::View>,
    ) -> Result<Client> {
        let idle = self.idle.lock().unwrap().take().filter(|c| c.view == *view);
        match idle {
            Some(c) => Ok(c),
            None => self.start(cancel, end, Arc::clone(view)).await,
        }
    }

    pub(crate) async fn report(
        &self,
        receipt: &Observer,
        policy: &Policy,
        cancel: &CancellationToken,
    ) -> String {
        let changes = receipt.take();
        if changes.targets().next().is_none() {
            return String::new();
        }
        let end = Instant::now() + self.timeout;
        // A failed/cancelled/partially framed client is never reused. Taking
        // its owner out of the slot also makes dropping this future safe.
        let work = async {
            let _lane = self.lane.lock().await;
            let root = Arc::clone(&self.root);
            let policy_for_read = policy.clone();
            let capture_slot = Arc::clone(&self.launch_slot).try_acquire_owned()?;
            let batch = tokio::task::spawn_blocking(move || {
                let _slot = capture_slot;
                projection::Batch::capture(&root, &policy_for_read, changes)
                    .context(Unavailable::HeaderView)
            })
            .await??;
            let mut baselines = std::collections::BTreeMap::new();
            let has_baseline = batch.changes.targets().any(|(_, (old, new))| {
                matches!((old, new), (Snapshot::Text(_), Snapshot::Text(_)))
            });
            let old = if has_baseline {
                let mut old = self.activate(cancel, end, &batch.before).await?;
                for (path, (before, after)) in batch.changes.targets() {
                    if let (Snapshot::Text(text), Snapshot::Text(_)) = (before, after) {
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
            let report = summarize(&mut client, &self.root, &batch.changes, &baselines).await?;
            let root = Arc::clone(&self.root);
            let policy = policy.clone();
            let guard = Arc::clone(&self.launch_slot).try_acquire_owned()?;
            ensure!(
                tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    batch.unchanged(&root, &policy)
                })
                .await?,
                Unavailable::Changed
            );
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
                Ok(Err(error))=>error.downcast_ref::<Unavailable>().map_or_else(
                    || unavailable("server, sandbox or file snapshot unavailable"),
                    |reason| unavailable(&reason.to_string()),
                ),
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
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::HeaderView => "local or installed header outside the bounded compiler view",
            Self::Changed => "source or header changed during diagnostics",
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
    root: &Path,
    changes: &Changes,
    baselines: &std::collections::BTreeMap<PathBuf, Arc<wire::Findings>>,
) -> Result<String> {
    let mut out = String::new();
    let mut left = MAX_NEW;
    for (path, (before, after)) in changes.targets() {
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
