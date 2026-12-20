//! Comparison harness for single-agent vs `/swarm` runs on the same regression
//! tasks, recording actual pass rates, tokens, elapsed time, and known costs.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::config::{
    ModelPricing, PresetLimits, ResolvedAssignments, SwarmPreset, SwarmRunOverrides,
    SwarmUserConfig,
};
use super::events::PlannedCheck;
use super::orchestrator::{
    run_swarm_to_completion, start_swarm_with_backend, BoxFuture, CallUsage, SwarmBackend,
    SwarmRequest,
};
use crate::agent::AgentState;
use crate::client::message::Message;
use crate::client::LlmClient;
use crate::engine::EngineBuilder;
use crate::policy::Policy;
use crate::project_config::{MiddlewareActivation, ToolActivation};
use crate::protocol::EventMsg;
use crate::session::Session;

/// Measured metrics for one strategy on one task.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunMetrics {
    pub passed: bool,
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

/// Aggregate comparison across a regression suite.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub rows: Vec<ComparisonRow>,
    pub single_agent_pass_rate: f64,
    pub swarm_pass_rate: f64,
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

/// Real OMS single-agent baseline runner.
///
/// Backed by [`AgentState`], [`Session`], and sandboxed verification checks so
/// single-agent and `/swarm` can be evaluated on the exact same workspace
/// fixture and pass criteria.
pub struct AgentSingleAgentRunner {
    client: LlmClient,
    checks: Vec<PlannedCheck>,
}

impl AgentSingleAgentRunner {
    #[must_use]
    pub fn new(client: LlmClient, checks: Vec<PlannedCheck>) -> Self {
        Self { client, checks }
    }
}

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

/// Workspace fixture seeding callback shared by single-agent and swarm runs.
pub type WorkspaceSeeder = Arc<dyn Fn(&Path) -> anyhow::Result<()> + Send + Sync>;

/// Definition of one regression task evaluated under both single-agent and swarm.
pub struct BenchmarkCase {
    pub task_id: String,
    pub prompt: String,
    /// Optional fixture initializer applied to both isolated workspaces before running.
    pub setup: Option<WorkspaceSeeder>,
    pub single_runner: Box<dyn SingleAgentRunner>,
    pub swarm_backend: Arc<dyn SwarmBackend>,
}

struct TempWorkspace(std::path::PathBuf);

impl TempWorkspace {
    fn create() -> anyhow::Result<Self> {
        let dir = std::env::temp_dir().join(format!("oms-swarm-bench-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run each regression case in isolated temp workspaces under both single-agent
/// and swarm strategies and aggregate actual pass rates, tokens, elapsed time,
/// and known cost.
pub async fn compare_single_vs_swarm(
    cases: Vec<BenchmarkCase>,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: ResolvedAssignments,
    user_config: SwarmUserConfig,
    single_model_pricing: Option<ModelPricing>,
) -> anyhow::Result<ComparisonReport> {
    let mut rows = Vec::with_capacity(cases.len());

    for case in cases {
        let single_dir = TempWorkspace::create()?;
        if let Some(setup) = &case.setup {
            setup(single_dir.path())?;
        }
        let single_start = Instant::now();
        let (single_passed, single_usage) = case
            .single_runner
            .run_task(&case.prompt, single_dir.path(), &CancellationToken::new())
            .await;
        let single_elapsed = u64::try_from(single_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let single_cost = single_model_pricing.map(|p| {
            p.estimate_usd(
                single_usage.input_tokens,
                single_usage.output_tokens,
                single_usage.cached_input_tokens,
            )
        });
        let single_metrics = RunMetrics {
            passed: single_passed,
            input_tokens: single_usage.input_tokens,
            output_tokens: single_usage.output_tokens,
            total_tokens: single_usage
                .input_tokens
                .saturating_add(single_usage.output_tokens),
            elapsed_ms: single_elapsed,
            estimated_cost_usd: single_cost,
        };

        let swarm_dir = TempWorkspace::create()?;
        if let Some(setup) = &case.setup {
            setup(swarm_dir.path())?;
        }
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
        let handle =
            start_swarm_with_backend(req, preset, limits, assignments.clone(), case.swarm_backend)?;
        let (report, _) = run_swarm_to_completion(handle).await?;
        let swarm_metrics = RunMetrics {
            passed: report.outcome.is_verified(),
            input_tokens: report.usage.total_input_tokens,
            output_tokens: report.usage.total_output_tokens,
            total_tokens: report.usage.total_tokens,
            elapsed_ms: report.elapsed_ms,
            estimated_cost_usd: report.usage.estimated_cost_usd,
        };

        rows.push(ComparisonRow {
            task_id: case.task_id,
            prompt: case.prompt,
            single_agent: single_metrics,
            swarm: swarm_metrics,
        });
    }

    Ok(summarize_rows(rows))
}

fn summarize_rows(rows: Vec<ComparisonRow>) -> ComparisonReport {
    let count = rows.len().max(1) as f64;
    let single_passed = rows.iter().filter(|r| r.single_agent.passed).count() as f64;
    let swarm_passed = rows.iter().filter(|r| r.swarm.passed).count() as f64;
    let single_tokens = rows.iter().map(|r| r.single_agent.total_tokens).sum();
    let swarm_tokens = rows.iter().map(|r| r.swarm.total_tokens).sum();
    let single_elapsed = rows.iter().map(|r| r.single_agent.elapsed_ms).sum();
    let swarm_elapsed = rows.iter().map(|r| r.swarm.elapsed_ms).sum();
    let single_cost = sum_known_costs(rows.iter().map(|r| r.single_agent.estimated_cost_usd));
    let swarm_cost = sum_known_costs(rows.iter().map(|r| r.swarm.estimated_cost_usd));

    ComparisonReport {
        rows,
        single_agent_pass_rate: single_passed / count,
        swarm_pass_rate: swarm_passed / count,
        single_agent_total_tokens: single_tokens,
        swarm_total_tokens: swarm_tokens,
        single_agent_elapsed_ms: single_elapsed,
        swarm_elapsed_ms: swarm_elapsed,
        single_agent_cost_usd: single_cost,
        swarm_cost_usd: swarm_cost,
    }
}

fn sum_known_costs(costs: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let mut sum = 0.0f64;
    let mut any = false;
    for item in costs {
        any = true;
        sum += item?;
    }
    any.then_some(sum)
}
