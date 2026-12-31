//! Default-on, session-owned diagnostics in an approved workspace.
//! Executable authority comes from fixed trusted installed system locations
//! or an explicit operator selection, never repository or tool/model input.
mod adapters;
mod changes;
mod discovery;
use crate::session::client::MissingDiagnosticServers;
use adapters::Language;
use discovery::{Registry, Status};
mod correlate;
mod projection;
mod support_probe;
mod timing;
use timing::Phase;
#[cfg(test)]
pub mod tests;
mod wire;

pub use changes::Observer;
use changes::{Admission, Changes, Snapshot};
use wire::{Client, Wire};

use anyhow::{ensure, Context as _, Result};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::agent::AgentState;
use crate::policy::Policy;
use crate::project_instructions::Workspace;
#[cfg(test)]
use crate::session::bounded_diagnostic_probe;
use crate::session::{verify_workspace, Verification};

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

#[cfg(any(test, target_os = "linux"))]
fn select_explicit(path: &Path, cwd: &Path, root: &Path, identity: &Path) -> Option<PathBuf> {
    let has_parent = path
        .components()
        .any(|c| c == std::path::Component::ParentDir);
    (path.is_absolute() && !has_parent && !path.starts_with(cwd) && !path.starts_with(root))
        .then(|| path.canonicalize().ok())
        .flatten()
        .filter(|p| !p.starts_with(identity) && p.is_file())
}

#[cfg(target_os = "linux")]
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
        && actual.metadata().is_ok_and(|m| {
            m.is_file() && m.nlink() == 1 && m.mode() & 0o111 != 0 && m.mode() & 0o6000 == 0
        }))
    .then_some(actual)
}

#[cfg(all(test, target_os = "linux"))]
fn discover_installed(end: std::time::Instant) -> Option<PathBuf> {
    if std::time::Instant::now() >= end {
        return None;
    }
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

// Reject known unlaunchable paths before taking any diagnostic snapshots.
// The actual sandbox still validates its opened handles and resource grants.
#[cfg(target_os = "linux")]
fn eligible_program(program: &Path, identity: &Path, automatic: bool) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    crate::sandbox::diagnostic_backend_present()
        && !program.starts_with(identity)
        && crate::sandbox::effective_executable(program)
        && program.canonicalize().ok().as_deref() == Some(program)
        && program.metadata().is_ok_and(|m| {
            m.is_file() && m.nlink() == 1 && m.mode() & 0o111 != 0 && m.mode() & 0o6000 == 0
        })
        && (!automatic || crate::sandbox::trusted_compiler_resource(program))
}

#[cfg(not(target_os = "linux"))]
fn eligible_program(_program: &Path, _identity: &Path, _automatic: bool) -> bool {
    false
}

#[derive(Clone, Copy)]
struct Lane<'a> {
    language: Language,
    document: Option<&'a Path>,
}
struct ReportBudget {
    remaining: usize,
    proofs: Vec<(Language, Arc<projection::Batch>)>,
    guard: Admission,
}

pub struct Diagnostics {
    root: Arc<Path>,
    registry: Option<Arc<Registry>>,
    support_probe: support_probe::Probe,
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
        // On unsupported systems do not even construct an observer: no extra
        // snapshots, discovery, timing reports or install offers after an edit.
        cfg!(target_os = "linux")
            .then(|| Self::configured_registry(agent))
            .flatten()
    }

    fn configured_registry(agent: &AgentState) -> Option<Self> {
        let global = Settings::from_values(std::env::var_os("OMS_LSP"), None, None);
        if !global.enabled || agent.planning || agent.parent_agent().is_some() {
            return None;
        }
        let (origin, deferred) = agent.middleware_host().agent_rules.diagnostic_workspace()?;
        let cwd = agent.cwd();
        let policy = agent.policy();
        if !same_workspace(&origin, cwd)
            || !cwd.is_absolute()
            || !policy.check_read(cwd)
            || !policy.check_write(cwd)
        {
            return None;
        }
        let root = crate::pathutils::resolve_symlinks(cwd)?;
        if !policy.check_read(&root) {
            return None;
        }
        let registry = Arc::new(Registry::new(&root, Settings::from_env())?);
        let mut s = Self::new(
            root,
            Arc::new(|| anyhow::bail!("no fixture launcher")),
            DEADLINE,
        );
        if deferred {
            let o = Arc::clone(&origin);
            s.trust = Some(Arc::new(move || verify_workspace(Arc::clone(&o))));
        }
        s.origin = Some(origin);
        s.registry = Some(registry);
        Some(s)
    }

    #[cfg(test)]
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

    #[cfg(test)]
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
            registry: None,
            support_probe: support_probe::Probe::default(),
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
            let mut observer = Observer::new(
                Arc::clone(&self.root),
                self.origin.as_ref().map(Arc::clone),
                self.trust.as_ref().map(Arc::clone),
                self.available.as_ref().map(Arc::clone),
            );
            observer.registry = self.registry.clone();
            observer.set_session(&self.closed);
            observer
        })
    }

    #[cfg(test)]
    async fn start(
        &self,
        cancel: &CancellationToken,
        end: Instant,
        view: Arc<projection::View>,
    ) -> Result<Client> {
        let receipt = self.observer().context("workspace changed")?;
        let guard = Admission::new(&receipt, cancel, &self.closed, end);
        self.start_for(&guard, view, Language::C, None).await
    }

    async fn start_for(
        &self,
        guard: &Admission,
        view: Arc<projection::View>,
        lang: Language,
        epoch: Option<&Path>,
    ) -> Result<Client> {
        let virtual_root = if lang == Language::Rust {
            PathBuf::from(adapters::RUST_EMPTY)
                .parent()
                .context("invalid detached crate")?
                .to_owned()
        } else {
            projection::virtual_root(&self.root)
        };
        let uri = reqwest::Url::from_directory_path(&virtual_root)
            .map_err(|()| anyhow::anyhow!("invalid virtual root"))?;
        let doc = epoch
            .map(|p| source_uri_for(&self.root, p, lang))
            .transpose()?;
        let spec = adapters::recipe(
            lang,
            uri.as_str(),
            doc.as_ref().map_or("", reqwest::Url::as_str),
        )
        .context("incompatible language adapter")?;
        ensure!(
            !spec.server.is_empty()
                && spec.docs.starts_with("https://")
                && (lang.clang() || !spec.candidates.is_empty()),
            "incomplete built-in diagnostic recipe"
        );
        let (wire, spec) = self.prepare_wire(guard, lang, spec).await?;
        let mut client = match Client::initialize(
            wire,
            uri.as_str(),
            lang,
            epoch.map(Path::to_owned),
            spec,
            self.registry.is_some(),
        )
        .await
        {
            Ok(client) => client,
            Err(e) if matches!(e.downcast_ref::<Unavailable>(), Some(Unavailable::WrongPin)) => {
                if let Some(reg) = &self.registry {
                    reg.failed(lang, Status::WrongPin);
                }
                return Err(e);
            }
            Err(e) => {
                guard.check().await?;
                if let Some(reg) = &self.registry {
                    reg.failed(lang, Status::Unavailable);
                }
                return Err(e.context(Unavailable::Initialize));
            }
        };
        guard.timing.enter(Phase::Overlay);
        client.load_view(&virtual_root, view, guard).await?;
        Ok(client)
    }
    async fn prepare_wire(
        &self,
        guard: &Admission,
        lang: Language,
        mut spec: adapters::Recipe,
    ) -> Result<(Wire, adapters::Recipe)> {
        guard.timing.enter(Phase::SandboxPlan);
        let registry = self.registry.clone();
        let root = Arc::clone(&self.root);
        let origin = self.origin.clone();
        let fixture = Arc::clone(&self.launch);
        let slot = Arc::clone(&self.launch_slot).try_acquire_owned()?;
        let admission = guard.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            admission.check_now()?;
            if let Some(reg) = registry {
                admission.timing.enter(Phase::Package);
                let token = admission.clone();
                let Status::Ready(program) =
                    reg.status_with(lang, move || token.progress().is_ok())
                else {
                    anyhow::bail!("installed language server unavailable")
                };
                anyhow::ensure!(
                    origin.as_ref().is_none_or(|o| same_workspace(o, &root))
                        && reg.still_eligible(lang, &program),
                    "launch path changed"
                );
                admission.timing.enter(Phase::SandboxPlan);
                adapters::complete_installed(lang, &root, &program, &mut spec, &|| {
                    admission.progress()
                })?;
                admission.progress()?;
                let wire = Wire::open_for(
                    &program,
                    &root,
                    lang,
                    &spec,
                    &|| admission.progress(),
                    &|| {
                        admission.timing.enter(Phase::Package);
                        let token = admission.clone();
                        anyhow::ensure!(
                            reg.status_with(lang, move || token.progress().is_ok())
                                == Status::Ready(program.clone()),
                            "package changed"
                        );
                        admission.authorize_launch()
                    },
                )?;
                Ok::<_, anyhow::Error>((wire, spec))
            } else {
                admission.authorize_launch()?;
                Ok((fixture()?, spec))
            }
        })
        .await?;
        if prepared.is_ok() {
            guard.timing.enter(Phase::PeerInit);
        }
        guard.check().await?;
        prepared.map_err(|e| {
            if e.is::<Unavailable>() {
                return e;
            }

            if let Some(reg) = &self.registry {
                reg.failed(lang, Status::Unavailable);
            }
            e.context(Unavailable::Launch)
        })
    }
    async fn activate(
        &self,
        guard: &Admission,
        view: &Arc<projection::View>,
        lang: Language,
        epoch: Option<&Path>,
    ) -> Result<Client> {
        guard.check().await?;
        if let Some(reg) = &self.registry {
            if !matches!(reg.status_async(lang, guard).await?, Status::Ready(_)) {
                self.discard_idle();
                anyhow::bail!(Unavailable::Launch)
            }
        }
        guard.check().await?;
        let idle = self
            .idle
            .lock()
            .unwrap()
            .take()
            .filter(|c| c.view == *view && c.language == lang && c.epoch.as_deref() == epoch);
        match idle {
            Some(c) => Ok(c),
            None => self.start_for(guard, Arc::clone(view), lang, epoch).await,
        }
    }

    fn discard_idle(&self) {
        let idle = self.idle.lock().unwrap().take();
        drop(idle);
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

    async fn capture_batch(
        &self,
        policy: &Policy,
        changes: Changes,
        lang: Language,
        guard: &Admission,
    ) -> Result<projection::Batch> {
        guard.timing.enter(Phase::Projection);
        guard.check().await?;
        let root = Arc::clone(&self.root);
        let policy = policy.clone();
        let admission = guard.clone();
        let slot = Arc::clone(&self.launch_slot).try_acquire_owned()?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            admission.check_now()?;
            let captured = projection::Batch::capture(&root, &policy, changes, lang, &admission);
            admission.check_now()?;
            captured.context(Unavailable::HeaderView)
        })
        .await?
    }
    #[cfg(test)]
    pub(crate) async fn report(
        &self,
        receipt: &Observer,
        policy: &Policy,
        cancel: &CancellationToken,
    ) -> String {
        self.report_with_notices(receipt, policy, cancel).await.0
    }
    pub(crate) async fn report_with_notices(
        &self,
        receipt: &Observer,
        policy: &Policy,
        cancel: &CancellationToken,
    ) -> (String, MissingDiagnosticServers) {
        let changes = receipt.take();
        let verification = receipt.verification();
        if matches!(
            verification,
            Some(Verification::Refused | Verification::Unavailable)
        ) {
            self.discard_idle();
        }
        if verification == Some(Verification::Refused) || changes.targets().next().is_none() {
            return Default::default();
        }
        if let Some(reason) = self.unavailable_reason(receipt) {
            return (unavailable(reason), MissingDiagnosticServers::default());
        }
        let end = Instant::now() + self.timeout;
        let guard = Admission::new(receipt, cancel, &self.closed, end);
        let mut budget = ReportBudget {
            remaining: MAX_NEW,
            proofs: Vec::new(),
            guard: guard.clone(),
        };
        let Some(registry) = &self.registry else {
            return (
                self.report_lane(
                    changes,
                    policy,
                    Lane {
                        language: Language::C,
                        document: None,
                    },
                    &mut budget,
                )
                .await
                .unwrap_or_else(|cause| {
                    if matches!(cause, Unavailable::TrustRefused) {
                        String::new()
                    } else {
                        unavailable(&cause.to_string())
                    }
                }),
                MissingDiagnosticServers::default(),
            );
        };
        let work = self.report_groups(registry, changes, policy, &mut budget);
        tokio::select! {biased;
            ()=self.closed.cancelled()=>(unavailable("session closed"),MissingDiagnosticServers::default()),
            ()=cancel.cancelled()=>(unavailable("cancelled"),MissingDiagnosticServers::default()),
            result=tokio::time::timeout_at(end,work)=>match result{
                Ok(Ok(r))=>r,
                Ok(Err(e)) if matches!(e.downcast_ref::<Unavailable>(),Some(Unavailable::TrustRefused))=>{self.discard_idle();Default::default()},
                Ok(Err(e))=>{
                    self.discard_idle();
                    let msg = e.downcast_ref::<Unavailable>().map_or_else(
                        || unavailable("workspace trust or current edit could not be verified"),
                        |reason| reason.report(&guard)
                    );
                    (msg,MissingDiagnosticServers::default())
                },
                Err(_)=>(guard.timing.timeout_report(),MissingDiagnosticServers::default()),
            }
        }
    }
    async fn report_groups(
        &self,
        registry: &Arc<Registry>,
        changes: Changes,
        policy: &Policy,
        budget: &mut ReportBudget,
    ) -> Result<(String, MissingDiagnosticServers)> {
        let guard = budget.guard.clone();
        // C and C++ use a dependency epoch; other languages are standalone
        // admitted documents. At most one guarded process is retained for the
        // session; changing the language, real document identity or view drops it.
        let mut groups =
            std::collections::BTreeMap::<(Language, Option<PathBuf>), Vec<PathBuf>>::new();
        for (p, _) in changes.targets() {
            if let Some(lang) = Language::from_path(p) {
                groups
                    .entry((lang, (!lang.clang()).then(|| p.clone())))
                    .or_default()
                    .push(p.clone());
            }
        }
        let mixed = groups.len() > 1;
        let mut out = String::new();
        let mut notices = MissingDiagnosticServers::default();
        let mut absent = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for ((lang, epoch), paths) in groups {
            guard.check().await?;
            let status = registry.status_async(lang, &guard).await?;
            match status {
                Status::Ready(_) => {
                    let group = changes.group(lang, &paths);
                    let result = self
                        .report_lane(
                            group,
                            policy,
                            Lane {
                                language: lang,
                                document: epoch.as_deref(),
                            },
                            budget,
                        )
                        .await?;
                    if !result.is_empty() && !lang.clang() {
                        if let Some(spec) = adapters::template(lang) {
                            let _ = write!(out, "\n[LSP {}: {}]", lang.id(), spec.scope);
                        }
                    }
                    out.push_str(&result);
                }
                Status::Disabled => {}
                Status::ConfirmedMissing => {
                    if seen.insert(lang.server_id()) {
                        absent.push(lang);
                    }
                }
                status @ (Status::Unsupported
                | Status::UnsafeOrWrongPin
                | Status::WrongPin
                | Status::Unavailable) => {
                    self.discard_idle();
                    if seen.insert(lang.server_id()) {
                        let _ = write!(
                            out,
                            "\n[LSP diagnostics unavailable: {}: {}; edit kept]",
                            lang.id(),
                            status.reason()
                        );
                    }
                }
            }
        }
        if changes.targets_omitted() {
            out.push_str("\n[LSP: additional files not checked (per-edit limit)]");
        }
        self.report_absent(registry, absent, &guard, &mut out, &mut notices)
            .await?;
        guard.timing.enter(Phase::Verify);
        guard.check().await?;
        if mixed {
            self.recheck_mixed(registry, policy, budget).await?;
        }
        ensure!(
            self.origin
                .as_ref()
                .is_none_or(|o| same_workspace(o, &self.root)),
            Unavailable::Changed
        );
        guard.check().await?;
        Ok::<_, anyhow::Error>((out, notices))
    }
    async fn report_absent(
        &self,
        registry: &Arc<Registry>,
        absent: Vec<Language>,
        guard: &Admission,
        out: &mut String,
        notices: &mut MissingDiagnosticServers,
    ) -> Result<()> {
        // A mixed committed edit gets at most one real kernel challenge, and
        // only if at least one known package is still confirmed absent.
        let mut still_missing = Vec::new();
        for lang in absent {
            if registry.status_async(lang, guard).await? == Status::ConfirmedMissing {
                still_missing.push(lang);
            } else {
                let _ = write!(
                    out,
                    "\n[LSP diagnostics unavailable: {}: installation changed; edit kept]",
                    lang.id()
                );
            }
        }
        if still_missing.is_empty() {
            return Ok(());
        }
        let supported = self.offer_backend(guard).await?;
        for lang in still_missing {
            let status = if supported
                && registry.status_async(lang, guard).await? == Status::ConfirmedMissing
            {
                notices.insert(lang.server_id());
                Status::ConfirmedMissing
            } else {
                Status::Unavailable
            };
            let _ = write!(
                out,
                "\n[LSP diagnostics unavailable: {}: {}; edit kept]",
                lang.id(),
                status.reason()
            );
        }
        Ok(())
    }
    async fn offer_backend(&self, guard: &Admission) -> Result<bool> {
        guard.timing.enter(Phase::SandboxPlan);
        let _lane = self.lane.lock().await;
        self.discard_idle();
        self.support_probe
            .usable(&self.root, &self.launch_slot, guard)
            .await
    }

    async fn recheck_mixed(
        &self,
        registry: &Arc<Registry>,
        policy: &Policy,
        budget: &mut ReportBudget,
    ) -> Result<()> {
        let guard = budget.guard.clone();
        // An earlier language's files or included headers may have
        // changed while another peer was working. Do not publish a
        // mixed result based on checks performed at different times.
        if !budget.proofs.is_empty() {
            let root = Arc::clone(&self.root);
            let policy = policy.clone();
            let proofs = std::mem::take(&mut budget.proofs);
            for (lang, _) in &proofs {
                ensure!(
                    matches!(
                        registry.status_async(*lang, &guard).await?,
                        Status::Ready(_)
                    ),
                    Unavailable::Launch
                );
            }
            guard.timing.enter(Phase::Verify);
            let permit = Arc::clone(&self.launch_slot).try_acquire_owned()?;
            let audit = guard.clone();
            let current = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                for (_, batch) in proofs {
                    if !batch.unchanged(&root, &policy, &audit)? {
                        return Ok::<_, anyhow::Error>(false);
                    }
                }
                Ok(true)
            })
            .await??;
            guard.check().await?;
            ensure!(current, Unavailable::Changed);
        }
        Ok(())
    }
    async fn report_lane(
        &self,
        changes: Changes,
        policy: &Policy,
        lane: Lane<'_>,
        budget: &mut ReportBudget,
    ) -> Result<String, Unavailable> {
        let Lane {
            language: lang,
            document: epoch,
        } = lane;
        let guard = budget.guard.clone();
        let cancel = &guard.cancel;
        let end = guard.end;
        // A failed/cancelled/partially framed client is never reused. Taking
        // its owner out of the slot also makes dropping this future safe.
        let work = async {
            guard.timing.enter(Phase::Route);
            let _lane = self.lane.lock().await;

            let batch = Arc::new(self.capture_batch(policy, changes, lang, &guard).await?);
            let mut baselines = std::collections::BTreeMap::new();
            let has_baseline = batch.changes.targets().any(|(_, (old, new))| {
                matches!((old, new), (Snapshot::Text(_), Snapshot::Text(_)))
            });
            let old = if has_baseline {
                let mut old = self.activate(&guard, &batch.before, lang, epoch).await?;
                guard.timing.enter(Phase::Baseline);
                for (path, (before, after)) in batch.changes.targets() {
                    if let (Snapshot::Text(text), Snapshot::Text(_)) = (before, after) {
                        guard.check().await?;
                        baselines.insert(
                            path.clone(),
                            old.check_guarded(
                                source_uri_for(&self.root, path, lang)?.as_str(),
                                text,
                                lang.clang() && Language::header(path),
                                Some(&guard),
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
                None => self.activate(&guard, &batch.after, lang, epoch).await?,
            };
            guard.timing.enter(Phase::Edited);
            let mut left = budget.remaining;
            let report = summarize(
                &mut client,
                &self.root,
                &guard,
                &batch.changes,
                &baselines,
                &mut left,
            )
            .await?;
            guard.timing.enter(Phase::Verify);
            // The last compiler response is another asynchronous boundary.
            // Dynamic admission may have expired during that wait: recheck
            // before reopening any of the final source or header snapshots.
            guard.check().await?;
            let root = Arc::clone(&self.root);
            let policy = policy.clone();
            let slot = Arc::clone(&self.launch_slot).try_acquire_owned()?;
            let checked = Arc::clone(&batch);
            let audit = guard.clone();
            let unchanged = tokio::task::spawn_blocking(move || {
                let _slot = slot;
                checked.unchanged(&root, &policy, &audit)
            })
            .await??;
            // Revocation during final verification must also take precedence
            // over a concurrent file change or any computed diagnostics.
            guard.check().await?;
            ensure!(unchanged, Unavailable::Changed);
            if let Some(reg) = &self.registry {
                ensure!(
                    matches!(reg.status_async(lang, &guard).await?, Status::Ready(_)),
                    Unavailable::Launch
                );
            }
            let mut idle = self.idle.lock().unwrap();
            ensure!(
                !cancel.is_cancelled() && !self.closed.is_cancelled(),
                "closed"
            );
            *idle = Some(client);
            drop(idle);
            budget.remaining = left;
            budget.proofs.push((lang, batch));
            Ok::<_, anyhow::Error>(report)
        };
        tokio::select! { biased;
            ()=self.closed.cancelled()=>Ok(unavailable("session closed")),
            ()=cancel.cancelled()=>Ok(unavailable("cancelled")),
            result=tokio::time::timeout_at(end,work)=>match result {
                Ok(Ok(report))=>Ok(report),
                Ok(Err(error))=>match error.downcast_ref::<Unavailable>() {
                    Some(Unavailable::TrustRefused) => {self.discard_idle();Err(Unavailable::TrustRefused)},
                    Some(Unavailable::TrustUnknown) => {self.discard_idle();Err(Unavailable::TrustUnknown)},
                    Some(reason) => Ok(reason.report(&guard)),
                    None => Ok(unavailable("server, sandbox or file snapshot unavailable")),
                },
                Err(_)=>Ok(guard.timing.timeout_report()),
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
    Closed,
    Cancelled,
    Timeout,
    WrongPin,
    Launch,
    Initialize,
    HeaderView,
    Changed,
    TrustRefused,
    TrustUnknown,
}

impl Unavailable {
    fn report(&self, guard: &Admission) -> String {
        if matches!(self, Self::Timeout) {
            guard.timing.timeout_report()
        } else {
            unavailable(&self.to_string())
        }
    }
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Closed => "session closed",
            Self::Cancelled => "cancelled",
            Self::Timeout => "language server timed out",
            Self::WrongPin => {
                "installed language server identity or version does not match the approved package"
            }
            Self::Launch => "could not start sandboxed language server",
            Self::Initialize => "language server initialization did not complete",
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
        correlate::Counts::Uncertain => {
            let _=write!(out,"diagnostic locations ambiguous; new and cleared not determined; showing {} current findings]",count.min(*left));
            append_rows(out, file, delta.new.into_iter(), left);
            return;
        }
        correlate::Counts::UncertainPartial {
            baseline_omitted,
            current_omitted,
        } => {
            append_sample_summary(out, baseline_omitted, current_omitted, count.min(*left));
            append_rows(out, file, delta.new.into_iter(), left);
            return;
        }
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
    append_rows(out, file, delta.new.into_iter(), left);
}
fn append_sample_summary(
    out: &mut String,
    baseline_omitted: usize,
    current_omitted: usize,
    shown: usize,
) {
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
    let _ = write!(
        out,
        "new and cleared not determined; showing {shown} current diagnostics]"
    );
}

fn append_rows<'a>(
    out: &mut String,
    file: &str,
    rows: impl Iterator<Item = &'a wire::Diagnostic>,
    left: &mut usize,
) {
    for d in rows.take(*left) {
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

fn source_uri_for(root: &Path, path: &Path, lang: Language) -> Result<reqwest::Url> {
    let rel = path.strip_prefix(root)?;
    if lang == Language::Rust {
        return reqwest::Url::from_file_path(adapters::RUST_EMPTY)
            .map_err(|()| anyhow::anyhow!("invalid detached source URI"));
    }
    let name = if lang.clang() {
        rel
    } else {
        Path::new(rel.file_name().context("missing file name")?)
    };
    reqwest::Url::from_file_path(projection::virtual_root(root).join(name))
        .map_err(|()| anyhow::anyhow!("invalid file URI"))
}

fn append_comparison(
    out: &mut String,
    name: &str,
    lang: Language,
    text: (&str, &str),
    observations: (&wire::Findings, &wire::Findings),
    left: &mut usize,
) {
    let (initial, now) = observations;
    if initial.incomplete || now.incomplete {
        let _ = write!(out, "\n[LSP {name}: partial compiler analysis; ");
        append_sample_summary(out, initial.omitted, now.omitted, now.rows.len().min(*left));
        append_rows(out, name, now.rows.iter(), left);
    } else {
        append_new(
            out,
            name,
            correlate::delta_for(lang, text.0, text.1, initial, now),
            left,
        );
    }
}
async fn summarize(
    client: &mut Client,
    root: &Path,
    guard: &Admission,
    changes: &Changes,
    baselines: &std::collections::BTreeMap<PathBuf, Arc<wire::Findings>>,
    left: &mut usize,
) -> Result<String> {
    let mut out = String::new();
    for (path, (before, after)) in changes.targets() {
        guard.check().await?;
        let uri = source_uri_for(root, path, client.language)?;
        let uri = uri.as_str();
        let header = client.language.clang() && Language::header(path);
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
            let now = client.check_guarded(uri, new, header, Some(guard)).await?;
            append_comparison(
                &mut out,
                &name,
                client.language,
                (previous, new),
                (&initial, &now),
                left,
            );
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
