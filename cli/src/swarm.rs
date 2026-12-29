//! Headless `oms swarm` command: structured event streaming (`--json`),
//! human-readable summary output, per-role model overrides, cost presets,
//! and Ctrl-C cooperative cancellation.

use std::path::PathBuf;

use anyhow::{ensure, Result};
use clap::Args;
use sakanacode_core::swarm::{
    BuiltinProjectCheck, ProjectSelection, RoleModelsConfig, SwarmPreset, SwarmRole,
    SwarmRunOverrides,
};

use crate::cli::PermissionMode;
#[cfg(target_os = "linux")]
mod native_headless;

/// CLI arguments for `oms swarm`.
#[derive(Args, Debug, Clone)]
pub struct SwarmArgs {
    /// Compare the fixed two-case regression suite: one counted Worker vs. the normal Swarm.
    #[arg(long, requires_all = ["budget", "max_usd_micros", "tariff_micros_per_million", "pair_fee_micros"])]
    pub benchmark: bool,
    /// Whole experiment maximum in millionths of a US dollar (not an account spending limit).
    #[arg(long, requires = "benchmark")]
    pub max_usd_micros: Option<u64>,
    /// Verified all-in upper rate for every token on this account, in micro-USD per million tokens.
    #[arg(long, requires = "benchmark")]
    pub tariff_micros_per_million: Option<u64>,
    /// Verified upper extra fees per pair, including the entire input count even if no generation follows.
    #[arg(long, requires = "benchmark")]
    pub pair_fee_micros: Option<u64>,
    /// Task prompt to execute in swarm mode. Omit or pass `-` to read from stdin.
    pub prompt: Option<String>,
    /// Cost/depth preset: eco, balanced, or deep.
    #[arg(long, value_name = "PRESET")]
    pub preset: Option<String>,
    /// Maximum concurrent workers (overrides preset).
    #[arg(long, value_name = "N")]
    pub agents: Option<usize>,
    /// Maximum repair rounds (overrides preset).
    #[arg(long, value_name = "N")]
    pub rounds: Option<u32>,
    /// Shared token budget across all roles (overrides preset).
    #[arg(long, value_name = "TOKENS")]
    pub budget: Option<u64>,
    /// Provider/model override for the coordinator role.
    #[arg(long, value_name = "MODEL")]
    pub coordinator_model: Option<String>,
    /// Provider/model override for worker roles.
    #[arg(long, value_name = "MODEL")]
    pub worker_model: Option<String>,
    /// Provider/model override for the fresh reviewer role.
    #[arg(long, value_name = "MODEL")]
    pub reviewer_model: Option<String>,
    /// Unavailable: the verifier uses local checks only and rejects model overrides.
    #[arg(long, value_name = "MODEL")]
    pub verifier_model: Option<String>,
    /// Legacy intent flag; project context requires the destination in local allowed_providers.
    #[arg(long)]
    pub allow_cross_provider: bool,
    /// Explicit existing file in the project. Repeat per selected path.
    #[arg(long, value_name = "FILE")]
    pub project_file: Vec<String>,
    /// Explicit absent file allowed to be created in the private tree.
    #[arg(long, value_name = "FILE")]
    pub project_new: Vec<String>,
    #[arg(long, value_name = "FILE")]
    pub project_allow_executable: Vec<String>,
    #[arg(long, value_name = "FILE")]
    pub project_allow_delete: Vec<String>,
    /// Required host JSON syntax check on an explicitly selected file.
    #[arg(long, value_name = "FILE")]
    pub check_json: Vec<String>,
    /// Required standalone pure JS check; native immutable JSON vectors.
    #[arg(long, num_args = 2, value_names = ["FILE", "JSON_VECTORS"])]
    pub check_js: Vec<String>,
    /// Require one offline native check; select every input. A direct native confirmation of the exact frozen revision and manifest is required for each launch.
    #[arg(long, num_args = 2, value_names = ["FILE", "JSON_SPEC"], conflicts_with = "benchmark")]
    pub check_native: Vec<String>,
    /// Require the fixed offline OMS login regression. Select only --project-file cli/src/prefs.rs; local Linux verifier enrollment is required.
    #[arg(long, conflicts_with = "benchmark")]
    pub check_oms_login: bool,
}

impl SwarmArgs {
    pub fn project_selection(&self) -> Result<ProjectSelection> {
        if self.project_file.is_empty()
            && self.project_new.is_empty()
            && self.check_json.is_empty()
            && self.check_js.is_empty()
            && self.check_native.is_empty()
            && !self.check_oms_login
        {
            return Err(sakanacode_core::swarm::SwarmHostIntake::default()
                .model_launch_denial()
                .into());
        }
        ensure!(self.check_js.len().is_multiple_of(2),
            "blocked: each --check-js requires an exact file and JSON vector array; no provider request");
        ensure!(matches!(self.check_native.len(), 0 | 2),
            "blocked: --check-native requires one primary file and one complete JSON spec; no provider request");
        let mut checks = self
            .check_json
            .iter()
            .cloned()
            .map(BuiltinProjectCheck::json)
            .collect::<Result<Vec<_>>>()?;
        for pair in self.check_js.as_chunks::<2>().0 {
            checks.push(BuiltinProjectCheck::javascript(pair[0].clone(), &pair[1])?);
        }
        if let [path, json] = self.check_native.as_slice() {
            checks.push(BuiltinProjectCheck::approved_native(path.clone(), json)?);
        }
        if self.check_oms_login {
            checks.push(BuiltinProjectCheck::oms_login());
        }
        ensure!(
            !checks.is_empty(),
            "blocked: explicit relevant registered built-in checks required; no provider request"
        );
        ProjectSelection::with_manifest(
            self.project_file.clone(),
            self.project_new.clone(),
            self.project_allow_executable.clone(),
            self.project_allow_delete.clone(),
        )?
        .with_builtin_checks(checks)
    }

    pub fn to_overrides(&self) -> Result<SwarmRunOverrides> {
        let preset = self
            .preset
            .as_deref()
            .map(str::parse::<SwarmPreset>)
            .transpose()?;
        let mut role_models = RoleModelsConfig::default();
        role_models.set(SwarmRole::Coordinator, self.coordinator_model.clone());
        role_models.set(SwarmRole::Worker, self.worker_model.clone());
        role_models.set(SwarmRole::Reviewer, self.reviewer_model.clone());
        role_models.set(SwarmRole::Verifier, self.verifier_model.clone());
        Ok(SwarmRunOverrides {
            preset,
            max_agents: self.agents,
            max_rounds: self.rounds,
            token_budget: self.budget,
            role_models,
            allow_cross_provider_context: self.allow_cross_provider,
        })
    }
}

/// Early preflight before general startup settings/catalogs or any request.
pub fn preflight(args: &crate::cli::Cli, swarm: &SwarmArgs) -> Result<()> {
    if swarm.benchmark {
        ensure!(swarm.prompt.is_none() && swarm.project_file.is_empty() && swarm.project_new.is_empty()
            && swarm.project_allow_executable.is_empty() && swarm.project_allow_delete.is_empty()
            && swarm.check_json.is_empty() && swarm.check_js.is_empty() && swarm.check_native.is_empty() && !swarm.check_oms_login
            && swarm.preset.is_none() && swarm.agents.is_none() && swarm.rounds.is_none()
            && swarm.coordinator_model.is_none() && swarm.worker_model.is_none() && swarm.reviewer_model.is_none()
            && swarm.verifier_model.is_none() && !swarm.allow_cross_provider
            && args.model.as_deref().is_some_and(|id| id.starts_with("openai/")) && !args.deny_network,
            "benchmark requires an explicitly selected openai/MODEL; it accepts only its own regression tasks, one existing profile and no arbitrary project/role options");
        #[cfg(target_os = "linux")]
        {
            sakanacode_core::swarm::native_headless::benchmark::selected_default_effort(
                args.effort.as_deref(),
            )?;
            native_headless::benchmark_limits(args, swarm)?.arm_tokens()?;
        }
    } else {
        swarm.project_selection()?;
        swarm.to_overrides()?;
    }
    ensure!(args.sandbox_mode() == PermissionMode::WorkspaceWrite
        && args.engine.as_deref().is_none_or(|engine| engine == "builtin")
        && args.mcp_profile.is_none() && !args.bare
        && args.resume_args.resume.is_none()
        && args.output_last_message.is_none(),
        "blocked: native headless swarm requires a fresh builtin workspace-write session, explicit project/check scope and redirected stdout (no MCP, bare, resume or -o); no provider request");
    ensure!(
        !sakanacode_core::swarm::is_inside_swarm(),
        "blocked: recursive swarm invocations are not permitted"
    );
    #[cfg(target_os = "linux")]
    {
        sakanacode_core::swarm::native_headless::Surface::probe()?;
        if swarm.benchmark {
            Ok(()) // the driver creates and validates separate inert seed directories
        } else {
            let project = args.cwd.clone().map_or_else(std::env::current_dir, Ok)?;
            sakanacode_core::swarm::validate_native_headless_storage(&project)
        }
    }
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("blocked: trusted foreground headless swarm approval is only enrolled on Linux; no provider request")
}

pub async fn run(cwd: PathBuf, args: &crate::cli::Cli, swarm: SwarmArgs) -> Result<()> {
    #[cfg(target_os = "linux")]
    return native_headless::run(cwd, args, swarm).await;
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cwd, args, swarm);
        anyhow::bail!("blocked: trusted foreground headless swarm approval is only enrolled on Linux; no provider request")
    }
}

#[cfg(test)]
mod fixed_login_tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::{error::ErrorKind, Parser};
    use sakanacode_core::swarm::{parse_swarm_slash_args, SwarmSlashAction};

    const FILE: &str = "cli/src/prefs.rs";
    const FLAG: &str = "--check-oms-login";

    fn parse(args: &[&str]) -> std::result::Result<Box<SwarmArgs>, clap::Error> {
        let cli = Cli::try_parse_from(["oms", "swarm"].into_iter().chain(args.iter().copied()))?;
        let Some(Command::Swarm(swarm)) = cli.command else {
            panic!("expected swarm subcommand");
        };
        Ok(swarm)
    }

    #[test]
    fn fixed_login_uses_the_same_exact_recipe_in_both_native_parsers() {
        let prompt = "repair saved login --keep verbatim";
        let args = parse(&[FLAG, "--budget", "731", "--project-file", FILE, prompt]).unwrap();
        assert_eq!(args.budget, Some(731));
        assert_eq!(args.prompt.as_deref(), Some(prompt));
        let selection = args.project_selection().unwrap();
        assert_eq!(
            selection.builtin_checks(),
            &[BuiltinProjectCheck::oms_login()]
        );
        assert_eq!(selection.files(), &[FILE]);
        let SwarmSlashAction::ProjectRun {
            prompt: slash_prompt,
            overrides,
            selection: slash_selection,
        } = parse_swarm_slash_args(&format!(
            "{FLAG} --project-file {FILE} --budget 731 {prompt}"
        ))
        .unwrap()
        else {
            panic!("fixed flag must not fall back to scratch or the bare guide");
        };
        assert_eq!(
            (slash_prompt.as_str(), overrides.token_budget),
            (prompt, Some(731))
        );
        assert_eq!(selection, slash_selection);
    }

    #[test]
    fn fixed_login_rejects_unspecified_or_wider_scopes_and_never_silently_drops_checks() {
        for other in [
            &[][..],
            &["--project-file", "cli/src/PREFS.rs"],
            &["--project-new", FILE],
            &["--project-file", FILE, "--project-file", "other.rs"],
            &["--project-file", FILE, "--project-allow-executable", FILE],
            &["--project-file", FILE, "--project-allow-delete", FILE],
            &["--project-file", FILE, "--check-json", FILE],
            &["--project-file", FILE, FLAG],
        ] {
            let all = [other, &[FLAG, "repair"]].concat();
            let cli_refused = parse(&all).map_or(true, |args| args.project_selection().is_err());
            assert!(cli_refused, "CLI accepted invalid fixed scope: {all:?}");
            assert!(
                parse_swarm_slash_args(&all.join(" ")).is_err(),
                "slash accepted {all:?}"
            );
        }
        assert!(parse(&[
            "--check-oms-login=another",
            "--project-file",
            FILE,
            "repair"
        ])
        .is_err());
        assert!(parse_swarm_slash_args("--check-oms-login=another repair").is_err());
        assert_eq!(
            parse(&[
                "--benchmark",
                "--budget",
                "64",
                "--max-usd-micros",
                "1",
                "--tariff-micros-per-million",
                "1",
                "--pair-fee-micros",
                "0",
                FLAG
            ])
            .unwrap_err()
            .kind(),
            ErrorKind::ArgumentConflict,
        );
    }

    #[test]
    fn fixed_login_is_an_explicit_swarm_flag_not_an_ordinary_startup_default() {
        assert!(Cli::try_parse_from(["oms"]).unwrap().command.is_none());
        assert!(Cli::try_parse_from(["oms", FLAG]).is_err());
        let top = Cli::try_parse_from(["oms", "--help"]).unwrap_err();
        assert_eq!(top.kind(), ErrorKind::DisplayHelp);
        assert!(!top.to_string().contains(FLAG));
        let help = parse(&["--help"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        let text = help.to_string();
        for expected in [FLAG, FILE, "--check-json", "--check-js"] {
            assert!(text.contains(expected), "missing help: {expected}");
        }
        assert!(!parse(&["task"]).unwrap().check_oms_login);
    }

    #[test]
    fn approved_native_intake_consumes_exactly_one_private_manifest_in_both_parsers() {
        let json = serde_json::json!({
            "program":{"path":"/usr/bin/mawk","sha256":"0".repeat(64)},
            "argv":["-f","/work/rules.awk"],"cwd":"/work",
            "inputs":["rules.awk","input.txt"],"runtime":[],
            "cases":[{"stdin":"private input","expected_stdout":"PRIVATE_NATIVE_ORACLE"}],
            "timeout_ms":5000
        });
        let spec = serde_json::to_string_pretty(&json).unwrap();
        let args = [
            "--project-file",
            "rules.awk",
            "--project-file",
            "input.txt",
            "--check-native",
            "rules.awk",
            &spec,
            "--budget",
            "731",
            "fix behavior",
        ];
        let cli = parse(&args).unwrap();
        let selected = cli.project_selection().unwrap();
        let SwarmSlashAction::ProjectRun {
            prompt,
            overrides,
            selection,
        } = parse_swarm_slash_args(&args.join(" ")).unwrap()
        else {
            panic!("expected project")
        };
        assert_eq!(selected, selection);
        assert_eq!(prompt, "fix behavior");
        assert_eq!(overrides.token_budget, Some(731));
        assert!(selected.needs_worker_preflight());
        let plan = selected.builtin_checks()[0].planned();
        assert!(plan
            .command
            .starts_with("builtin:approved-native rules.awk manifest-sha256:"));
        for private in [
            "PRIVATE_NATIVE_ORACLE",
            "private input",
            "input.txt",
            "/usr/bin",
            "/work",
            "timeout_ms",
        ] {
            assert!(!plan.name.contains(private) && !plan.command.contains(private));
        }
        for bad in [
            vec![
                "--project-file",
                "rules.awk",
                "--check-native",
                "rules.awk",
                &spec,
                "fix",
            ],
            vec![
                "--project-file",
                "rules.awk",
                "--project-file",
                "input.txt",
                "--check-native",
                "rules.awk",
                &spec,
                "--check-js",
                "absent.js",
                "[]",
                "fix",
            ],
            vec![
                "--project-file",
                "rules.awk",
                "--project-file",
                "input.txt",
                "--check-native",
                "rules.awk",
                &spec,
                "--check-native",
                "rules.awk",
                &spec,
                "fix",
            ],
        ] {
            assert!(parse(&bad).map_or(true, |c| c.project_selection().is_err()));
            assert!(parse_swarm_slash_args(&bad.join(" ")).is_err());
        }
        assert!(parse_swarm_slash_args(&format!(
            "fix the behavior --check-native rules.awk {spec}"
        ))
        .is_err());
        assert!(parse_swarm_slash_args(
            "--project-file rules.awk --check-native rules.awk {} broken"
        )
        .is_err());
        assert!(parse(&["--help"])
            .unwrap_err()
            .to_string()
            .contains("--check-native"));
    }
}
