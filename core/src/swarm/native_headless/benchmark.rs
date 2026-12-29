//! Native matched-suite comparison.
//!
//! This module never calls unrestricted `AgentSingleAgentRunner`, accepts a caller-supplied runner,
//! or presents synthetic provider totals as a real invoice.
mod baseline;
#[cfg(test)]
mod fixture;
mod plan;
pub use plan::Limits;

use super::{drive, native_disclosure, wait_for_stop, ApprovalView, ProjectView, Surface, Wire};
use crate::swarm::{
    benchmark::{BenchmarkFixture, TempWorkspace},
    project_tree::retention::RetentionLedger,
    BuiltinProjectCheck, BuiltinProjectPreflight, CheckRecord, CheckStatus, NativeHeadlessProfile,
    PrivateProjectWorktree, ProjectSelection, RoleModelsConfig, SwarmHostIntake, SwarmOutcome,
    SwarmRole, SwarmRunOverrides, UsageSummary,
};
use crate::{client::LlmClient, policy::Policy, session::client::Conversation};
use anyhow::{ensure, Context as _, Result};
use plan::{Case, ExperimentView, CASES, FILE};
use serde::Serialize;
use serde_json::json;
use std::time::Instant;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// A matched run supports the enrolled default effort only. A non-default
/// choice is never replaced by the default, regardless of its source.
pub fn selected_default_effort(flag: Option<&str>) -> Result<Option<String>> {
    let env = match std::env::var("SAKANA_REASONING_EFFORT") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("invalid SAKANA_REASONING_EFFORT; benchmark requires default reasoning effort; no count request")
        }
    };
    ensure!(flag.is_none_or(|value| value.trim().is_empty())
        && env.as_deref().is_none_or(|value| value.trim().is_empty()),
        "benchmark requires default reasoning effort; remove --effort and unset SAKANA_REASONING_EFFORT; no count request");
    // Preserve a supplied but blank override as on the ordinary headless
    // path (so it clears a saved effort instead of reviving it).
    Ok(flag.map(str::to_owned).or(env))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Arm {
    SingleWorker,
    Swarm,
}

#[derive(Serialize)]
struct Measurement {
    case: &'static str,
    arm: Arm,
    independent_acceptance: Option<bool>,
    strategy_status: String,
    /// None when work might have started but no reliable report returned.
    usage: Option<UsageSummary>,
    elapsed_ms_including_approvals: u64,
    completed: bool,
    cancelled: bool,
}
impl Measurement {
    fn new(case: Case, arm: Arm) -> Self {
        Self {
            case: case.id,
            arm,
            independent_acceptance: None,
            strategy_status: "not_started".into(),
            usage: Some(UsageSummary::default()),
            elapsed_ms_including_approvals: 0,
            completed: false,
            cancelled: false,
        }
    }
}
fn acceptance(records: &[CheckRecord], recipe: &BuiltinProjectCheck) -> Option<bool> {
    let [record] = records else { return None };
    let expected = recipe.planned();
    if record.command != expected.command || record.name != expected.name {
        return None;
    }
    match (record.status, record.exit_code) {
        (CheckStatus::Passed, None) => Some(true),
        (CheckStatus::Failed, None) => Some(false),
        _ => None,
    }
}
fn overrides(model: &str, per: u64) -> SwarmRunOverrides {
    let mut roles = RoleModelsConfig::default();
    for role in [
        SwarmRole::Coordinator,
        SwarmRole::Worker,
        SwarmRole::Reviewer,
    ] {
        roles.set(role, Some(model.to_owned()));
    }
    SwarmRunOverrides {
        max_agents: Some(2),
        max_rounds: Some(2),
        token_budget: Some(per),
        role_models: roles,
        ..Default::default()
    }
}

struct Trial<'a> {
    limits: &'a Limits,
    per: u64,
    client: LlmClient,
    preflight: BuiltinProjectPreflight,
    overrides: SwarmRunOverrides,
    wire: &'a Wire,
    ledger: RetentionLedger,
}
struct Environment<'a> {
    host: &'a mut SwarmHostIntake,
    conversation: &'a Conversation,
    case: Case,
    recipe: BuiltinProjectCheck,
    tree: PrivateProjectWorktree,
}

impl Trial<'_> {
    async fn arm(
        &self,
        surface: &mut Surface,
        row: &mut Measurement,
        case: Case,
        stop: &watch::Receiver<bool>,
    ) -> Result<()> {
        let recipe = BuiltinProjectCheck::javascript(FILE.into(), case.vectors)?;
        let fixture =
            BenchmarkFixture::from_files(vec![(FILE.into(), case.seed.as_bytes().to_vec())])?;
        let seed = TempWorkspace::create_native(&self.ledger, &fixture)?;
        fixture.install(&seed)?;
        crate::swarm::validate_native_headless_storage(seed.path())?;
        let mut host = SwarmHostIntake::default();
        let mut conversation = Conversation::spawn_native_swarm_host(
            self.client.clone(),
            seed.path(),
            Policy::workspace_write([seed.path().to_owned()]).allow_network(true),
        )?;
        let started = Instant::now();
        let result = self
            .admit(surface, &mut host, &conversation, row, case, recipe, stop)
            .await;
        let retained = host.take_project_retention_update();
        let private_shown = surface.tty.report_retention(&retained).await;
        conversation.shutdown().await;
        row.elapsed_ms_including_approvals =
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        private_shown?;
        result
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "dedicated arm, its host-bound terminal, project and local oracle"
    )]
    async fn admit(
        &self,
        surface: &mut Surface,
        host: &mut SwarmHostIntake,
        conversation: &Conversation,
        row: &mut Measurement,
        case: Case,
        recipe: BuiltinProjectCheck,
        stop: &watch::Receiver<bool>,
    ) -> Result<()> {
        let selection =
            ProjectSelection::new(vec![FILE.into()])?.with_builtin_checks(vec![recipe.clone()])?;
        let offer = host.prepare_project_worktree(conversation, selection)?;
        let view = ProjectView(
            offer,
            format!(
                "Matched benchmark case {}: {}. {} No patch export.",
                case.id,
                if row.arm == Arm::SingleWorker {
                    "single implementation, no review"
                } else {
                    "normal swarm"
                },
                self.preflight.summary()
            ),
        );
        let input = surface.tty.review(&view, stop).await?;
        surface.tty.current(&input, stop, None)?;
        let tree =
            host.confirm_project_worktree(view.0, &input.code, conversation, input.expires)?;
        // A race at the seed name can never substitute other source bytes for
        // the inert data approved by the suite-wide disclosure.
        let observation = tree.observe(&[FILE.into()])?;
        let [file] = observation.files() else {
            anyhow::bail!("benchmark seed scope changed")
        };
        ensure!(
            file.name == FILE
                && file.text.as_deref() == Some(case.seed)
                && !file.executable
                && !file.deletion_allowed
                && !file.mode_change_allowed,
            "benchmark seed changed; no model request"
        );
        surface.tty.current(&input, stop, None)?;
        let env = Environment {
            host,
            conversation,
            case,
            recipe,
            tree,
        };
        match row.arm {
            Arm::SingleWorker => self.single(surface, env, row, stop).await,
            Arm::Swarm => self.swarm(surface, env, row, stop).await,
        }
    }
    async fn swarm(
        &self,
        surface: &mut Surface,
        env: Environment<'_>,
        row: &mut Measurement,
        stop: &watch::Receiver<bool>,
    ) -> Result<()> {
        let (mut handle, mut broker) = env.host.start_builtin_project(
            env.conversation,
            env.tree,
            env.case.prompt.into(),
            self.overrides.clone(),
            self.preflight.clone(),
        )?;
        row.usage = None; // never infer zero after an unreported or unjoined call
        let result = drive(
            surface,
            &mut handle,
            &mut broker,
            env.host,
            env.conversation,
            stop,
            self.wire,
        )
        .await?;
        row.usage = Some(result.report.usage.clone());
        row.independent_acceptance = acceptance(&result.report.checks, &env.recipe);
        row.cancelled = matches!(result.report.outcome, SwarmOutcome::Cancelled);
        row.strategy_status = result.report.outcome.label().into();
        row.completed = matches!(
            result.report.outcome,
            SwarmOutcome::Verified
                | SwarmOutcome::NoProgress { .. }
                | SwarmOutcome::MaxRoundsReached { .. }
        ) && row.independent_acceptance.is_some()
            && result.report.usage.held_unconfirmed_tokens == 0;
        if let Some(error) = result.output_error {
            return Err(error);
        }
        Ok(())
    }
}

fn fraction(rows: &[Measurement], arm: Arm) -> Option<f64> {
    let matching: Vec<_> = rows.iter().filter(|row| row.arm == arm).collect();
    if matching.len() != CASES.len()
        || matching
            .iter()
            .any(|row| !row.completed || row.independent_acceptance.is_none())
    {
        return None;
    }
    Some(
        f64::from(
            u32::try_from(
                matching
                    .iter()
                    .filter(|row| row.independent_acceptance == Some(true))
                    .count(),
            )
            .ok()?,
        ) / 2.,
    )
}

/// Preserve zero, missing price and incomplete attribution as different results.
fn totals(rows: &[Measurement], arm: Arm) -> serde_json::Value {
    let selected: Vec<_> = rows.iter().filter(|row| row.arm == arm).collect();
    let all = selected.len() == CASES.len()
        && selected
            .iter()
            .all(|row| row.completed && row.usage.is_some());
    let known: Vec<_> = selected
        .iter()
        .filter_map(|row| row.usage.as_ref())
        .collect();
    let held = known.iter().map(|u| u.held_unconfirmed_tokens).sum::<u64>();
    let cost = (all && held == 0)
        .then(|| {
            known.iter().try_fold(0.0, |acc, u| {
                crate::swarm::config::known_usd(acc + u.estimated_cost_usd?)
            })
        })
        .flatten();
    json!({
        "completed_cases": selected.iter().filter(|row| row.completed).count(),
        "confirmed_token_subtotal": known.iter().map(|u|u.total_tokens).sum::<u64>(),
        "held_unconfirmed_token_subtotal": held,
        "missing_usage_rows": selected.len()-known.len(),
        "elapsed_ms_including_approvals": selected.iter().map(|row|row.elapsed_ms_including_approvals).fold(0u64,u64::saturating_add),
        "estimated_usd_for_completed_strategy": cost
    })
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "isolated opt-in comparison, not normal headless work"
)]
impl Surface {
    pub async fn compare_fixed(
        &mut self,
        limits: Limits,
        effort: Option<&str>,
        version: &str,
        stop: &watch::Receiver<bool>,
    ) -> Result<i32> {
        self.compare_using(limits, effort, version, stop, &Wire::Official)
            .await
    }
    async fn compare_using(
        &mut self,
        limits: Limits,
        effort: Option<&str>,
        version: &str,
        stop: &watch::Receiver<bool>,
        wire: &Wire,
    ) -> Result<i32> {
        let effort = selected_default_effort(effort)?;
        let per = limits.arm_tokens()?;
        ensure!(!*stop.borrow(), "comparison cancelled before admission");
        // Reject an operator-misconfigured TMPDIR inside the account/profile
        // even before profile lookup or a tty challenge. Each actual fresh
        // seed name is checked independently against the same alias rules.
        let parent = crate::pathutils::resolve_symlinks(&std::env::temp_dir())
            .context("cannot resolve the private benchmark parent")?;
        crate::swarm::validate_native_layout(&parent.join("oms-swarm-benchmark-preflight"))?;
        let profile = NativeHeadlessProfile::resolve(Some(&limits.model), effort.as_deref())?;
        ensure!(
            profile.model_ref() == limits.model,
            "selected account/model changed"
        );
        let choices = overrides(&limits.model, per);
        let preflight =
            SwarmHostIntake::default().prepare_headless_project_preflight(&choices, &profile)?;
        let view = ExperimentView::new(&limits, per, &profile.provider.cache_key());
        let approval = self.tty.review(&view, stop).await?;
        self.tty.current(&approval, stop, None)?;
        // No key is read until the actual owner has seen the suite, ceilings,
        // disclosure and account. Subsequent legs clone this immutable client.
        let client = profile.client("oms-native-benchmark", version)?;
        let trial = Trial {
            limits: &limits,
            per,
            preflight,
            overrides: choices,
            client,
            wire,
            ledger: RetentionLedger::default(),
        };
        let mut rows = Vec::with_capacity(4);
        let mut suite_stopped = false;
        'cases: for (index, case) in CASES.into_iter().enumerate() {
            // Counterbalance warmup/order between the two tiny cases.
            let order = if index == 0 {
                [Arm::SingleWorker, Arm::Swarm]
            } else {
                [Arm::Swarm, Arm::SingleWorker]
            };
            for arm in order {
                if *stop.borrow() {
                    suite_stopped = true;
                    break 'cases;
                }
                let mut row = Measurement::new(case, arm);
                if let Err(error) = trial.arm(self, &mut row, case, stop).await {
                    row.cancelled |= Self::is_cancelled(&error);
                    row.strategy_status = if row.cancelled {
                        "cancelled"
                    } else {
                        "blocked or incomplete"
                    }
                    .into();
                    row.completed = false;
                }
                let go = row.completed && !*stop.borrow();
                rows.push(row);
                if !go {
                    suite_stopped = true;
                    break 'cases;
                }
            }
        }
        let seeds = trial.ledger.take_unreported();
        let notice = self.tty.report_retention(&seeds).await.is_ok();
        let complete = !suite_stopped && rows.len() == 4 && notice;
        let cancelled = *stop.borrow() || rows.iter().any(|row| row.cancelled);
        let report = json!({"event":"fixed_regression_comparison","complete":complete, "cancelled":cancelled,
            "model":limits.model,"max_total_tokens":limits.tokens,"cap_tokens_per_arm":per,
            "max_usd_micros":limits.ceiling_micros,"conditional_upper_usd_micros":u64::try_from(limits.upper_micros(per))?,
            "billing":{"maximum_extra_micros_per_count_generation_pair":limits.pair_fee,
                       "upper_generation_tariff_micros_per_million":limits.rate_per_million,
                       "actual_invoice_usd":null,"estimates_include_count_endpoint_or_other_fees":false},
            "attribution":"enrolled generation receipts; configured generation-token costs, if present, are estimates, not invoices",
            "timing":"wall time per arm including interactive approvals",
            "single_acceptance_rate":fraction(&rows,Arm::SingleWorker),"swarm_acceptance_rate":fraction(&rows,Arm::Swarm),
            "single_totals":totals(&rows,Arm::SingleWorker),"swarm_totals":totals(&rows,Arm::Swarm),"arms":rows,"private_seed_inventory_shown":notice,"patches_exported":false});
        self.output
            .write(&format!("{report}\n"), stop, true)
            .await?;
        Ok(if complete {
            0
        } else if cancelled {
            130
        } else {
            1
        })
    }
}
