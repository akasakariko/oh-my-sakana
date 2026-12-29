//! Comparison harness for single-agent vs `/swarm` runs on the same regression
//! tasks. Results from caller-supplied runners are not provider receipts.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[cfg(unix)]
use super::project_tree::retention::Reservation;
use super::project_tree::{
    retention::{RetentionLedger, MAX_SEED_BYTES, MAX_SEED_ENTRIES},
    storage,
};
use anyhow::{ensure, Context as _};
#[cfg(unix)]
use cap_fs_ext::{DirExt as _, MetadataExt as _};
use cap_std::fs::Dir;
use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::config::{
    ModelPricing, PresetLimits, ResolvedAssignments, SwarmPreset, SwarmRunOverrides,
    SwarmUserConfig,
};
#[cfg(test)]
use super::events::PlannedCheck;
use super::orchestrator::{
    run_swarm_to_completion, start_swarm_with_backend, BoxFuture, CallUsage, SwarmBackend,
    SwarmRequest,
};
use crate::policy::Policy;
#[cfg(test)]
use crate::{
    agent::AgentState,
    client::{message::Message, LlmClient},
    engine::EngineBuilder,
    project_config::{MiddlewareActivation, ToolActivation},
    protocol::EventMsg,
    session::Session,
};

/// Measured metrics for one strategy on one task.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunMetrics {
    /// True only when both signals pass; false agreement is not a pass.
    pub passed: bool,
    pub strategy_reported_pass: bool,
    pub acceptance_passed: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

/// Side-by-side comparison for one regression task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComparisonRow {
    pub task_id: String,
    pub prompt: String,
    pub single_agent: RunMetrics,
    pub swarm: RunMetrics,
}

/// What the benchmark actually measured.
///
/// No runner-supplied flag can promote fixture metrics to provider evidence.
/// A real billing adapter needs
/// its own account- and request-bound receipts before it can add such a variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonEvidence {
    RunnerReported,
}

/// Three distinct fractions with regression cases as the denominator.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BenchPassRates {
    /// The benchmark-owned acceptance predicate passed, irrespective of the runner's verdict.
    pub independent_acceptance: f64,
    /// The runner or orchestration loop itself reported success.
    pub strategy_reported: f64,
    /// The same case passed both independent acceptance and the runner's own checks.
    pub both_passed: f64,
}

/// Aggregate comparison across a regression suite.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComparisonReport {
    /// Native-only locations of retained fixture workspaces. No claim of
    /// safe recursive cleanup or provider receipts is encoded in metrics.
    #[serde(skip)]
    pub retained_workspaces: Vec<(PathBuf, String)>,
    pub evidence: ComparisonEvidence,
    pub rows: Vec<ComparisonRow>,
    pub single_agent_pass_rates: BenchPassRates,
    pub swarm_pass_rates: BenchPassRates,
    pub single_agent_total_tokens: u64,
    pub swarm_total_tokens: u64,
    pub single_agent_elapsed_ms: u64,
    pub swarm_elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_agent_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm_cost_usd: Option<f64>,
}

/// Runner abstraction for the single-agent baseline in a benchmark comparison.
pub trait SingleAgentRunner: Send + Sync {
    fn run_task<'a>(
        &'a self,
        prompt: &'a str,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, (bool, CallUsage)>;
}

/// Ordinary-session baseline used only in unit fixtures. It does not use
/// the admitted benchmark transport or reserve usage before requests.
#[cfg(test)]
pub(super) struct AgentSingleAgentRunner {
    client: LlmClient,
    checks: Vec<PlannedCheck>,
}

#[cfg(test)]
impl AgentSingleAgentRunner {
    #[must_use]
    pub(super) fn new(client: LlmClient, checks: Vec<PlannedCheck>) -> Self {
        Self { client, checks }
    }
}

#[cfg(test)]
impl SingleAgentRunner for AgentSingleAgentRunner {
    fn run_task<'a>(
        &'a self,
        prompt: &'a str,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, (bool, CallUsage)> {
        Box::pin(async move {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let policy = Policy::workspace_write([cwd.to_path_buf()]);
            let agent = Arc::new(
                AgentState::new(self.client.clone(), cwd)
                    .with_policy(policy)
                    .with_event_sender(tx)
                    .with_tool_activation(&ToolActivation::load_global())
                    .with_engine_builder(EngineBuilder::builtin())
                    .with_middleware_activation_config(MiddlewareActivation {
                        enabled: false,
                        ..Default::default()
                    })
                    .with_system_prompts([Message::system(
                        "Solve the requested coding task in this workspace.",
                    )])
                    .without_tool("spawn_sub_agent")
                    .without_tool("run_sub_agent")
                    .without_tool("wait_sub_tasks"),
            );
            let Ok(engine) = agent.engine_builder().build() else {
                return (false, CallUsage::default());
            };
            let session_id = format!("bench_single_{:08x}", rand::random::<u32>());
            let session = Arc::new(Session::new(&session_id, Arc::clone(&agent)).into_subagent());
            let mut run_ok = crate::local_trace::without_foreground_trace(engine.run_single_turn(
                Arc::clone(&session),
                String::new(),
                prompt.to_owned(),
                cancel,
            ))
            .await
            .is_ok();
            while let Ok(event) = rx.try_recv() {
                if matches!(event.msg, EventMsg::Error { .. }) {
                    run_ok = false;
                }
            }
            let summary = session.token_usage_summary();
            let usage = CallUsage {
                input_tokens: summary.input_tokens,
                output_tokens: summary.output_tokens,
                cached_input_tokens: summary.cached_input_tokens,
                ..Default::default()
            };
            if !run_ok || self.checks.is_empty() {
                return (false, usage);
            }
            let tool_name = if cfg!(windows) { "powershell" } else { "bash" };
            for check in &self.checks {
                let args = serde_json::json!({ "command": check.command }).to_string();
                let passed = Arc::clone(&agent)
                    .dispatch_tool(tool_name, &args, cancel, "bench-verify")
                    .await
                    .is_ok_and(|out| out.exit_code == Some(0));
                if !passed {
                    return (false, usage);
                }
            }
            (true, usage)
        })
    }
}

/// Immutable seed data for both private workspaces.
///
/// Use the exact same bytes before allowing either runner to start. No checkout,
/// global configuration, symlink, or live user session is imported.
#[derive(Clone, Default)]
pub struct BenchmarkFixture(std::collections::BTreeMap<String, Vec<u8>>);

impl BenchmarkFixture {
    /// Restrict source names to small portable relative paths. Fail before
    /// either run for duplicate, case-colliding or file/directory overlaps.
    pub fn from_files(files: Vec<(String, Vec<u8>)>) -> anyhow::Result<Self> {
        use anyhow::ensure;
        let mut seen = std::collections::BTreeSet::<String>::new();
        let mut directory_spelling = std::collections::BTreeMap::<String, String>::new();
        let mut map = std::collections::BTreeMap::new();
        ensure!(files.len() <= 64, "too many benchmark fixture files");
        for (name, bytes) in files {
            ensure!(
                !name.is_empty()
                    && name.len() <= 240
                    && bytes.len() <= 65536
                    && name.split('/').count() <= 16
                    && name.split('/').all(|part| {
                        !part.is_empty()
                            && !part.starts_with('.')
                            && !part.ends_with('.')
                            && part.len() <= 100
                            && part.bytes().all(|b| {
                                b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
                            })
                            && !reserved_component(part)
                    }),
                "invalid benchmark fixture entry"
            );
            for (slash, _) in name.match_indices('/') {
                let prefix = &name[..slash];
                let old = directory_spelling
                    .entry(prefix.to_ascii_lowercase())
                    .or_insert_with(|| prefix.to_owned());
                ensure!(old == prefix, "ambiguous benchmark fixture directory");
            }
            let folded = name.to_ascii_lowercase();
            ensure!(
                !seen.iter().any(|other| {
                    other == &folded
                        || folded.starts_with(&format!("{other}/"))
                        || other.starts_with(&format!("{folded}/"))
                }),
                "ambiguous benchmark fixture entry"
            );
            seen.insert(folded);
            map.insert(name, bytes);
        }
        Ok(Self(map))
    }

    #[cfg(unix)]
    pub(super) fn install(&self, workspace: &TempWorkspace) -> anyhow::Result<()> {
        use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
        use cap_std::fs::{DirBuilder, DirBuilderExt as _, OpenOptions, OpenOptionsExt as _};
        use std::io::Write as _;
        workspace.check_empty()?;
        let mut directories = std::collections::BTreeMap::<PathBuf, Dir>::new();
        for (name, bytes) in &self.0 {
            let rel = Path::new(name);
            let mut current = workspace.anchor.try_clone()?;
            let mut key = PathBuf::new();
            for component in rel
                .parent()
                .context("benchmark fixture parent absent")?
                .components()
            {
                key.push(component);
                let child = if let Some(expected) = directories.get(&key) {
                    let child = current.open_dir_nofollow(component.as_os_str())?;
                    ensure!(
                        storage::dir_identity(&child)? == storage::dir_identity(expected)?,
                        "fixture directory changed"
                    );
                    child
                } else {
                    let mut builder = DirBuilder::new();
                    builder.mode(0o700);
                    current.create_dir_with(component.as_os_str(), &builder)?;
                    let child = current.open_dir_nofollow(component.as_os_str())?;
                    ensure!(
                        child.entries()?.next().is_none(),
                        "new benchmark fixture directory is not empty"
                    );
                    directories.insert(key.clone(), child.try_clone()?);
                    child
                };
                TempWorkspace::owner_only(&child.dir_metadata()?, 0o700)?;
                current = child;
            }
            let mut options = OpenOptions::new();
            options
                .write(true)
                .create_new(true)
                .mode(0o600)
                .follow(FollowSymlinks::No);
            let mut file = current.open_with(
                rel.file_name().context("benchmark fixture leaf absent")?,
                &options,
            )?;
            let metadata = file.metadata()?;
            TempWorkspace::owner_only(&metadata, 0o600)?;
            ensure!(
                metadata.is_file() && metadata.nlink() == 1,
                "benchmark fixture file not exclusive"
            );
            file.write_all(bytes)?;
        }
        workspace.check_identity()?;
        workspace.reservation.validated();
        Ok(())
    }

    #[cfg(not(unix))]
    fn install(&self, _: &TempWorkspace) -> anyhow::Result<()> {
        anyhow::bail!("native private benchmark ACL proof is unavailable")
    }

    fn footprint(&self) -> (usize, usize) {
        (
            self.0.values().map(Vec::len).sum(),
            self.0.keys().map(|n| n.split('/').count()).sum(),
        )
    }
}

fn reserved_component(part: &str) -> bool {
    let base = part.split('.').next().unwrap_or("").to_ascii_uppercase();
    matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((base.starts_with("COM") || base.starts_with("LPT"))
            && base.len() == 4
            && matches!(base.as_bytes()[3], b'1'..=b'9'))
}

/// The benchmark author's host-side predicate.
///
/// This is compiled harness code,
/// never a shell command from a model, a plan, or the tested repository.
/// The same predicate judges both arms, including a runner claiming success.
pub type AcceptanceCheck = Arc<dyn Fn(&Path) -> anyhow::Result<bool> + Send + Sync>;

pub struct BenchmarkCase {
    pub task_id: String,
    pub prompt: String,
    pub fixture: BenchmarkFixture,
    pub acceptance: AcceptanceCheck,
    pub single_runner: Box<dyn SingleAgentRunner>,
    pub swarm_backend: Arc<dyn SwarmBackend>,
}

pub(super) struct TempWorkspace {
    root: PathBuf,
    anchor: Dir,
    #[cfg(unix)]
    reservation: Reservation,
}

impl TempWorkspace {
    pub(super) fn create(
        ledger: &RetentionLedger,
        fixture: &BenchmarkFixture,
    ) -> anyhow::Result<Self> {
        Self::create_with(ledger, fixture, |_| Ok(()), |_| Ok(()))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn create_native(
        ledger: &RetentionLedger,
        fixture: &BenchmarkFixture,
    ) -> anyhow::Result<Self> {
        Self::create_with(ledger, fixture, super::validate_native_layout, |_| Ok(()))
    }

    #[cfg(unix)]
    fn create_with(
        ledger: &RetentionLedger,
        fixture: &BenchmarkFixture,
        before_create: impl FnOnce(&Path) -> anyhow::Result<()>,
        after_create: impl FnOnce(&Path) -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        use cap_std::fs::{DirBuilder, DirBuilderExt as _};
        storage::ensure_private_platform()?;
        let parent = crate::pathutils::resolve_symlinks(&std::env::temp_dir())
            .context("private benchmark parent unavailable")?;
        let parent_dir = storage::open_absolute_directory(&parent)?;
        storage::validate_local_acl_filesystem(&parent_dir)?;
        for ancestor in parent.ancestors() {
            let dir = storage::open_absolute_directory(ancestor)?;
            storage::require_trusted_parent(&dir)?;
            ensure!(
                !storage::has_entry(&dir, ".git")?
                    && !(storage::has_entry(&dir, "HEAD")? && storage::has_entry(&dir, "objects")?),
                "private benchmark parent inside Git context"
            );
        }
        ensure!(
            ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"]
                .iter()
                .all(|name| std::env::var_os(name).is_none()),
            "inherited Git workspace association is not allowed"
        );
        ensure!(
            storage::dir_identity(&storage::open_absolute_directory(&parent)?)?
                == storage::dir_identity(&parent_dir)?,
            "benchmark parent changed"
        );
        let name = format!("oms-swarm-bench-{}", uuid::Uuid::new_v4());
        let root = parent.join(&name);
        before_create(&root)?;
        let (bytes, entries) = fixture.footprint();
        let reservation = ledger.reserve(root.clone(), bytes, entries)?;
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        if let Err(error) = parent_dir.create_dir_with(&name, &builder) {
            reservation.not_created();
            return Err(error.into());
        }
        reservation.created();
        after_create(&root)?;
        let anchor = parent_dir.open_dir_nofollow(&name)?;
        let workspace = Self {
            root,
            anchor,
            reservation,
        };
        workspace.check_empty()?;
        Ok(workspace)
    }

    #[cfg(not(unix))]
    fn create_with(
        _: &RetentionLedger,
        _: &BenchmarkFixture,
        _: impl FnOnce(&Path) -> anyhow::Result<()>,
        _: impl FnOnce(&Path) -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        anyhow::bail!("native private benchmark ACL proof is unavailable")
    }

    #[cfg(unix)]
    fn owner_only(meta: &cap_std::fs::Metadata, mode: u32) -> anyhow::Result<()> {
        use cap_std::fs::MetadataExt as U;
        // SAFETY: only obtains the uid of this process, no pointers or state changes.
        ensure!(
            U::uid(meta) == unsafe { libc::geteuid() } && U::mode(meta) & 0o7777 == mode,
            "benchmark fixture owner-only protection not proven"
        );
        Ok(())
    }

    fn check_identity(&self) -> anyhow::Result<()> {
        let current = storage::open_absolute_directory(&self.root)?;
        #[cfg(unix)]
        Self::owner_only(&current.dir_metadata()?, 0o700)?;
        ensure!(
            storage::dir_identity(&current)? == storage::dir_identity(&self.anchor)?,
            "benchmark workspace identity changed"
        );
        Ok(())
    }

    #[cfg(unix)]
    fn check_empty(&self) -> anyhow::Result<()> {
        self.check_identity()?;
        ensure!(
            self.anchor.entries()?.next().is_none(),
            "benchmark workspace is no longer empty"
        );
        Ok(())
    }

    pub(super) fn path(&self) -> &Path {
        &self.root
    }
}
// No destructive Drop: a reopened name is not proof that a directory and
// all of its current contents belong to the benchmark.

#[derive(Debug)]
pub struct BenchmarkRetentionError {
    cause: anyhow::Error,
    pub retained_workspaces: Vec<(PathBuf, String)>,
}
impl std::fmt::Display for BenchmarkRetentionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let root = self.cause.root_cause().to_string();
        let safe = root
            .split_whitespace()
            .take(32)
            .map(|word| {
                if word.contains('/') || word.contains('\\') {
                    "[path omitted]"
                } else {
                    word
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        write!(formatter, "benchmark failed: {}; {} retained or uncertain workspace(s); inspect recognized artifacts only", safe.chars().filter(|c| !c.is_control()).take(256).collect::<String>(), self.retained_workspaces.len())
    }
}
impl std::error::Error for BenchmarkRetentionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.root_cause())
    }
}

fn retention_paths(ledger: &RetentionLedger) -> Vec<(PathBuf, String)> {
    ledger
        .snapshot()
        .into_iter()
        .map(|(path, status)| (path, status.to_owned()))
        .collect()
}

fn validate_suite(cases: &[BenchmarkCase]) -> anyhow::Result<()> {
    ensure!(
        !cases.is_empty(),
        "no regression tasks: no pass rate is available"
    );
    ensure!(cases.len() <= 16, "too many benchmark regression tasks");
    let mut bytes = 0usize;
    let mut entries = 0usize;
    for case in cases {
        ensure!(
            case.task_id.len() <= 128 && case.prompt.len() <= 16384,
            "benchmark metadata too large"
        );
        let (b, e) = case.fixture.footprint();
        bytes += 2 * b;
        entries += 2 * e;
    }
    ensure!(
        bytes <= MAX_SEED_BYTES && entries <= MAX_SEED_ENTRIES,
        "benchmark fixture seed retention limit"
    );
    Ok(())
}

/// A one-use native caller-owned comparison inventory. It outlives the
/// borrowed comparison future. Locations alone never prove cleanup ownership.
///
/// A dropped future may have started a runner that has not joined. A caller
/// must not infer that retained data is safe to remove from an interruption.
#[derive(Default)]
pub struct BenchmarkRunOwner {
    ledger: RetentionLedger,
    state: BenchmarkRunState,
    cancel: CancellationToken,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BenchmarkRunState {
    #[default]
    Ready,
    /// No terminal report was returned. Execution may not have joined.
    Interrupted,
    /// A result was returned, not a blanket cleanup or billing receipt.
    Returned,
}
impl BenchmarkRunOwner {
    #[must_use]
    pub fn state(&self) -> BenchmarkRunState {
        self.state
    }

    /// Native-only, non-draining inventory, including ambiguous creations.
    #[must_use]
    pub fn retained_workspaces(&self) -> Vec<(PathBuf, String)> {
        retention_paths(&self.ledger)
    }
}

/// Compare trusted caller-supplied runners in separate fixture directories.
///
/// Pass rates use the shared acceptance predicate and each runner's verdict.
/// Usage is runner-reported; costs are estimates from caller-supplied rates.
/// This harness neither authorizes provider calls nor enforces a provider cap.
pub async fn compare_single_vs_swarm(
    owner: &mut BenchmarkRunOwner,
    cases: Vec<BenchmarkCase>,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: ResolvedAssignments,
    user_config: SwarmUserConfig,
    single_model_pricing: Option<ModelPricing>,
) -> anyhow::Result<ComparisonReport> {
    validate_suite(&cases)?;
    ensure!(
        owner.state == BenchmarkRunState::Ready,
        "benchmark run owner has already been used"
    );
    // While this future borrows the owner, outside code cannot read state.
    // If dropped after admission, this state deliberately survives instead of
    // manufacturing a terminal report or deleting possible artifacts.
    owner.state = BenchmarkRunState::Interrupted;
    let cancel = owner.cancel.clone();
    let _stop_on_drop = cancel.clone().drop_guard();
    let result = std::panic::AssertUnwindSafe(compare_retained(
        cases,
        preset,
        limits,
        assignments,
        user_config,
        single_model_pricing,
        &owner.ledger,
        &cancel,
    ))
    .catch_unwind()
    .await;
    let result = result.unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "benchmark runner panicked; no metrics accepted"
        ))
    });
    let retained_workspaces = owner.retained_workspaces();
    owner.state = BenchmarkRunState::Returned;
    match result {
        Ok(mut report) => {
            report.retained_workspaces = retained_workspaces;
            Ok(report)
        }
        Err(cause) => Err(BenchmarkRetentionError {
            cause,
            retained_workspaces,
        }
        .into()),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "the two benchmark arms retain the same suite options and native inventory"
)]
async fn compare_retained(
    cases: Vec<BenchmarkCase>,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: ResolvedAssignments,
    user_config: SwarmUserConfig,
    single_model_pricing: Option<ModelPricing>,
    ledger: &RetentionLedger,
    cancel: &CancellationToken,
) -> anyhow::Result<ComparisonReport> {
    let mut rows = Vec::with_capacity(cases.len());

    for case in cases {
        ensure!(!cancel.is_cancelled(), "benchmark comparison cancelled");
        let single_dir = TempWorkspace::create(ledger, &case.fixture)?;
        let swarm_dir = TempWorkspace::create(ledger, &case.fixture)?;
        case.fixture.install(&single_dir)?;
        case.fixture.install(&swarm_dir)?;
        single_dir.check_identity()?;
        swarm_dir.check_identity()?;
        let single_start = Instant::now();
        let (single_reported_pass, single_usage) = case
            .single_runner
            .run_task(&case.prompt, single_dir.path(), cancel)
            .await;
        single_dir.check_identity()?;
        let single_accepted = (case.acceptance)(single_dir.path())
            .with_context(|| format!("could not evaluate baseline result for {}", case.task_id))?;
        single_dir.check_identity()?;
        swarm_dir.check_identity()?;
        let single_elapsed = u64::try_from(single_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let single_cost = single_model_pricing
            .filter(|_| !single_usage.cache_pricing_incomplete)
            .and_then(|p| {
                p.estimate_usd(
                    single_usage.input_tokens,
                    single_usage.output_tokens,
                    single_usage.cached_input_tokens,
                )
            });
        let single_metrics = RunMetrics {
            passed: single_reported_pass && single_accepted,
            strategy_reported_pass: single_reported_pass,
            acceptance_passed: single_accepted,
            input_tokens: single_usage.input_tokens,
            output_tokens: single_usage.output_tokens,
            total_tokens: single_usage
                .input_tokens
                .checked_add(single_usage.output_tokens)
                .context("baseline token total overflowed")?,
            elapsed_ms: single_elapsed,
            estimated_cost_usd: single_cost,
        };

        ensure!(!cancel.is_cancelled(), "benchmark comparison cancelled");
        let req = SwarmRequest {
            prompt: case.prompt.clone(),
            cwd: swarm_dir.path().to_path_buf(),
            policy: Policy::workspace_write([swarm_dir.path().to_path_buf()]),
            session_model: assignments.session_model.clone(),
            session_effort: None,
            web_search: false,
            user_config: user_config.clone(),
            overrides: SwarmRunOverrides {
                preset: Some(preset),
                max_agents: Some(limits.max_agents),
                max_rounds: Some(limits.max_rounds),
                token_budget: Some(limits.token_budget),
                ..SwarmRunOverrides::default()
            },
            frontend_name: "oms-benchmark".to_owned(),
            frontend_version: "0.0.0".to_owned(),
        };
        let swarm_start = Instant::now();
        let handle =
            start_swarm_with_backend(req, preset, limits, assignments.clone(), case.swarm_backend)?;
        let (report, _) = run_swarm_to_completion(handle).await?;
        swarm_dir.check_identity()?;
        let swarm_accepted = (case.acceptance)(swarm_dir.path())
            .with_context(|| format!("could not evaluate swarm result for {}", case.task_id))?;
        swarm_dir.check_identity()?;
        let swarm_reported_pass = report.outcome.is_verified();
        let swarm_metrics = RunMetrics {
            passed: swarm_reported_pass && swarm_accepted,
            strategy_reported_pass: swarm_reported_pass,
            acceptance_passed: swarm_accepted,
            input_tokens: report.usage.total_input_tokens,
            output_tokens: report.usage.total_output_tokens,
            total_tokens: report.usage.total_tokens,
            elapsed_ms: u64::try_from(swarm_start.elapsed().as_millis()).unwrap_or(u64::MAX),
            estimated_cost_usd: report.usage.estimated_cost_usd,
        };

        rows.push(ComparisonRow {
            task_id: case.task_id,
            prompt: case.prompt,
            single_agent: single_metrics,
            swarm: swarm_metrics,
        });
    }

    summarize_rows(rows)
}

fn checked_total(mut values: impl Iterator<Item = u64>) -> anyhow::Result<u64> {
    values
        .try_fold(0u64, u64::checked_add)
        .context("benchmark metric total overflowed")
}

fn summarize_rows(rows: Vec<ComparisonRow>) -> anyhow::Result<ComparisonReport> {
    anyhow::ensure!(
        !rows.is_empty(),
        "an empty benchmark suite has no pass rates"
    );
    let rates = |measure: fn(&ComparisonRow) -> &RunMetrics| {
        let mut accepted = 0usize;
        let mut reported = 0usize;
        let mut both = 0usize;
        for row in &rows {
            let m = measure(row);
            accepted += usize::from(m.acceptance_passed);
            reported += usize::from(m.strategy_reported_pass);
            both += usize::from(m.acceptance_passed && m.strategy_reported_pass);
        }
        let n = rows.len() as f64;
        BenchPassRates {
            independent_acceptance: accepted as f64 / n,
            strategy_reported: reported as f64 / n,
            both_passed: both as f64 / n,
        }
    };
    let single_agent_pass_rates = rates(|r| &r.single_agent);
    let swarm_pass_rates = rates(|r| &r.swarm);
    let single_tokens = checked_total(rows.iter().map(|r| r.single_agent.total_tokens))?;
    let swarm_tokens = checked_total(rows.iter().map(|r| r.swarm.total_tokens))?;
    let single_elapsed = checked_total(rows.iter().map(|r| r.single_agent.elapsed_ms))?;
    let swarm_elapsed = checked_total(rows.iter().map(|r| r.swarm.elapsed_ms))?;
    let single_cost = sum_known_costs(rows.iter().map(|r| r.single_agent.estimated_cost_usd));
    let swarm_cost = sum_known_costs(rows.iter().map(|r| r.swarm.estimated_cost_usd));

    Ok(ComparisonReport {
        retained_workspaces: Vec::new(),
        evidence: ComparisonEvidence::RunnerReported,
        rows,
        single_agent_pass_rates,
        swarm_pass_rates,
        single_agent_total_tokens: single_tokens,
        swarm_total_tokens: swarm_tokens,
        single_agent_elapsed_ms: single_elapsed,
        swarm_elapsed_ms: swarm_elapsed,
        single_agent_cost_usd: single_cost,
        swarm_cost_usd: swarm_cost,
    })
}

fn sum_known_costs(costs: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let mut sum = 0.0f64;
    let mut any = false;
    for item in costs {
        any = true;
        sum += super::config::known_usd(item?)?;
    }
    any.then_some(sum).and_then(super::config::known_usd)
}

#[cfg(test)]
mod rate_tests {
    use super::{summarize_rows, BenchPassRates, ComparisonRow, RunMetrics};

    #[test]
    fn comparison_cost_never_reports_unpriced_negative_or_unrepresentable_totals() {
        let sum = |values: &[Option<f64>]| super::sum_known_costs(values.iter().copied());
        assert_eq!(sum(&[Some(0.0)]), Some(0.0));
        assert_eq!(sum(&[None, Some(0.0)]), None);
        assert_eq!(sum(&[Some(-1.0), Some(2.0)]), None);
        assert_eq!(sum(&[Some(f64::NAN)]), None);
        assert_eq!(sum(&[Some(f64::MAX), Some(f64::MAX)]), None);
    }

    #[test]
    fn independent_acceptance_self_report_and_conjunction_have_distinct_numerators() {
        fn metrics(accepted: bool, reported: bool) -> RunMetrics {
            RunMetrics {
                acceptance_passed: accepted,
                strategy_reported_pass: reported,
                passed: accepted && reported,
                ..RunMetrics::default()
            }
        }
        // Exactly five matched cases; the arms disagree in opposite directions.
        let pairs = [
            (true, true),
            (true, false),
            (false, true),
            (false, true),
            (false, false),
        ];
        let rows = pairs
            .into_iter()
            .enumerate()
            .map(|(i, (a, r))| ComparisonRow {
                task_id: i.to_string(),
                prompt: "fixture".into(),
                single_agent: metrics(a, r),
                swarm: metrics(r, a),
            })
            .collect();
        let result = summarize_rows(rows).unwrap();
        assert_eq!(
            result.single_agent_pass_rates,
            BenchPassRates {
                independent_acceptance: 2.0 / 5.0,
                strategy_reported: 3.0 / 5.0,
                both_passed: 1.0 / 5.0
            }
        );
        assert_eq!(
            result.swarm_pass_rates,
            BenchPassRates {
                independent_acceptance: 3.0 / 5.0,
                strategy_reported: 2.0 / 5.0,
                both_passed: 1.0 / 5.0
            }
        );
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(
            json["single_agent_pass_rates"]["independent_acceptance"],
            2.0 / 5.0
        );
        assert_eq!(json["swarm_pass_rates"]["strategy_reported"], 2.0 / 5.0);
        assert!(json.get("single_agent_pass_rate").is_none());
        assert!(summarize_rows(Vec::new()).is_err());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod retention_tests {
    use super::*;

    #[test]
    fn benchmark_does_not_clean_unproven_fixture_replacement() {
        use std::os::unix::fs::DirBuilderExt as _;
        let ledger = RetentionLedger::default();
        let fixture =
            BenchmarkFixture::from_files(vec![("fixture.txt".into(), b"ordinary".to_vec())])
                .unwrap();
        let result = TempWorkspace::create_with(
            &ledger,
            &fixture,
            |_| Ok(()),
            |path| {
                std::fs::rename(path, path.with_extension("fixture-created"))?;
                std::fs::DirBuilder::new().mode(0o700).create(path)?;
                std::fs::write(path.join("fixture-sentinel"), "ordinary sentinel")?;
                Ok(())
            },
        );
        assert!(result.is_err());
        let retained = retention_paths(&ledger);
        assert_eq!(retained.len(), 1);
        let (path, status) = &retained[0];
        assert!(status.contains("unproven"));
        assert!(!path.join("fixture.txt").exists());
        assert_eq!(
            std::fs::read_to_string(path.join("fixture-sentinel")).unwrap(),
            "ordinary sentinel"
        );
        std::fs::remove_file(path.join("fixture-sentinel")).unwrap();
        std::fs::remove_dir(path).unwrap();
        std::fs::remove_dir(path.with_extension("fixture-created")).unwrap();
    }

    #[test]
    fn benchmark_fixture_depth_and_seed_budget_are_bounded() {
        let too_deep = vec!["a"; 17].join("/");
        assert!(BenchmarkFixture::from_files(vec![(too_deep, vec![])]).is_err());
        let ledger = RetentionLedger::default();
        assert!(ledger
            .reserve("/inert-not-created".into(), MAX_SEED_BYTES + 1, 1)
            .is_err());
        assert!(ledger
            .reserve("/inert-not-created".into(), 1, MAX_SEED_ENTRIES + 1)
            .is_err());
        assert!(ledger.take_unreported().is_empty());
    }
}
