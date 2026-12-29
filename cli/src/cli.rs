//! The command-line surface for oms, parsed with `clap`. A THIN argument
//! layer: it decides which subcommand runs and with what settings; it owns no
//! agent logic.
//!
//! Current surface:
//!   - `(none)`                      → interactive terminal UI.
//!   - `resume [ID] [--last]`        → reopen a past session (picker with no
//!     id); `--fork` opens a copy of it.
//!   - `exec [PROMPT]` / `-p`        → one headless turn; stdin when piped.
//!   - `mcp list`                    → inspect server declarations offline.
//!   - `mcp tools NAME --port PORT`  → discover tool names on a confirmed local MCP server.
//!   - `module list|check`           → inspect / validate wasm middlewares.
//!   - `module new|build`            → scaffold / build wasm plugins.
//!   - `login chatgpt`               → authorize ChatGPT plan usage.
//!   - `doctor`                      → report effective config + auth state.
//!   - `update [--check]`            → check or install an OMS release.
//!   - `show-license`                → print the license texts to stdout.
//!   - `show-third-party-licenses`   → page the license texts the build
//!     embedded (release builds only).
//!   - `--model <name>`              → model override (over SAKANA_MODEL).
//!   - `--effort <name>`             → reasoning effort override (over
//!     SAKANA_REASONING_EFFORT).
//!   - `--no-web-search`             → drop the provider's web-search tool.
//!   - `--engine <engine>`           → `builtin` or a wasm engine manifest.
//!   - `-C` / `--cwd <dir>`          → workspace the commands report on.
//!   - `--version` / `--help`        → provided by clap.

use std::path::{Path, PathBuf};

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

/// `oms` — a terminal coding agent over sakanacode-core.
#[derive(Debug, Parser)]
#[command(
    name = env!("CARGO_BIN_NAME"),
    bin_name = env!("CARGO_BIN_NAME"),
    version = crate::update::VERSION,
    about = "Oh My Sakana — a coding agent in your terminal.",
    disable_help_subcommand = true,
    after_help = "EXAMPLES:\n  oms                       launch the terminal UI\n  oms resume                pick a past session to reopen\n  oms resume --last         reopen the most recent session\n  oms resume \"flaky hunt\"    reopen a session by its /rename name\n  oms resume --last --fork  continue in a copy of the last session\n  oms exec \"fix the tests\"   run one prompt headlessly\n  echo \"prompt\" | oms -p    pipe a prompt in\n  oms exec … --json          machine-readable event stream\n  oms --engine <manifest>   run on a wasm engine module\n  oms module list            middleware modules + load status\n  oms module check <path>    validate one module (middleware or engine)\n  oms module new @me/guard --kind middleware --language rust --hooks model.before_call\n  oms module build --all     rebuild configured plugin artifacts\n  oms mcp list              inspect declared MCP servers offline\n  oms mcp tools docs --port 3659  list tool names on one trusted loopback MCP server\n  oms doctor                check provider config and sandbox\n  oms update --check        check for a newer OMS release\n  oms update                install the latest OMS release\n\nPROVIDER:\n  SAKANA_PROVIDER  Provider ID for this run (overrides the saved selection)\n  SAKANA_BASE_URL  Responses API base URL\n  SAKANA_API_KEY   Bearer token (required for the default API)\n  SAKANA_MODEL     Model ID"
)]
pub struct Cli {
    /// Run interactive chat inline with native terminal scrollback instead of fullscreen.
    #[arg(long, global = true)]
    pub classic: bool,

    /// Override the model for this run: model ID or provider/model (over SAKANA_MODEL).
    #[arg(long, value_name = "NAME", global = true)]
    pub model: Option<String>,

    /// Override the reasoning effort for this run (over
    /// SAKANA_REASONING_EFFORT). Use /effort to see the model's levels.
    #[arg(long, value_name = "NAME", global = true)]
    pub effort: Option<String>,

    /// Drop the provider's web-search tool for this run. To make it the
    /// default, put `[runtime.client] web_search = false` in
    /// `$SAKANA_HOME/config.toml`.
    #[arg(long, global = true)]
    pub no_web_search: bool,

    /// Enable only MCP servers and tool calls in this explicit operator profile.
    #[arg(
        long,
        value_name = "ABSOLUTE_PATH",
        global = true,
        conflicts_with = "bare"
    )]
    pub mcp_profile: Option<PathBuf>,

    /// Pin the exact MCP profile bytes (required on Windows and in full-access mode).
    #[arg(long, value_name = "SHA256", global = true, requires = "mcp_profile")]
    pub mcp_profile_sha256: Option<String>,

    /// Require a fresh headless run with no extra workspace instructions, disk
    /// skills or plugins. Refuses unclassified context; does not disable policy.
    #[arg(long, global = true)]
    pub bare: bool,

    /// Engine that drives the agent loop: `builtin` (the default) or the path
    /// to a wasm engine module's manifest TOML (an optional `wasm:` prefix is
    /// accepted). A broken engine fails the run; it never falls back.
    #[arg(long, value_name = "ENGINE", global = true)]
    pub engine: Option<String>,

    /// Working directory the commands report on.
    #[arg(
        short = 'C',
        long = "cwd",
        visible_alias = "cd",
        value_name = "DIR",
        global = true
    )]
    pub cwd: Option<PathBuf>,

    /// Keep sandboxed shell commands off the network (git push, package
    /// installs), which they reach by default in read-only and
    /// workspace-write. Filesystem confinement is unchanged.
    #[arg(long, global = true)]
    pub deny_network: bool,

    /// Sandbox mode for the agent's tools. Only the canonical names are
    /// accepted — full access has exactly one spelling.
    #[arg(long, value_enum, value_name = "MODE", global = true)]
    pub permission_mode: Option<PermissionMode>,

    /// Shorthand for `--permission-mode full-access`: no OS process sandbox.
    /// Native file tools still refuse known credential paths.
    #[arg(long, global = true, conflicts_with = "permission_mode")]
    pub yolo: bool,

    /// Run one prompt headlessly and exit (shorthand for `exec`). With no
    /// value, the prompt is read from stdin: `echo "…" | oms -p`.
    /// (Cannot be combined with a subcommand — checked in `parse_args`,
    /// since clap's `conflicts_with` cannot name the subcommand slot.)
    #[arg(
        short = 'p',
        long = "prompt",
        value_name = "PROMPT",
        num_args = 0..=1,
        default_missing_value = "-"
    )]
    pub prompt: Option<String>,

    /// Machine-readable output: the codex-schema event stream for `exec` /
    /// `-p`, and JSON for `module list` and MCP inspection.
    #[arg(long, global = true)]
    pub json: bool,

    /// Headless output: write the final assistant message to this file
    /// (applies to `exec` and `-p`).
    #[arg(
        short = 'o',
        long = "output-last-message",
        value_name = "PATH",
        global = true
    )]
    pub output_last_message: Option<PathBuf>,

    #[command(flatten)]
    pub resume_args: ExecResume,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Session selection for one non-interactive turn.
#[derive(clap::Args, Debug, Default)]
pub struct ExecResume {
    /// Continue this workspace's indexed session by ID or name, or use --resume --last.
    #[arg(long, value_name = "SESSION", num_args = 0..=1)]
    pub resume: Option<Option<String>>,
    /// With --resume, use the most recent session in this workspace.
    #[arg(long, requires = "resume")]
    pub last: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Developer-only ACP transport probe, not an editor agent.
    #[command(hide = true)]
    Acp {
        /// Explicitly enable the transport-only preview.
        #[arg(long)]
        experimental: bool,
    },
    /// Run one prompt without the UI and exit — the scripting surface.
    /// Omit PROMPT (or pass `-`) to read it from stdin.
    Exec {
        /// The prompt to run.
        prompt: Option<String>,
        #[command(flatten)]
        resume_args: ExecResume,
    },
    /// Run a task with multi-worker /swarm orchestration, independent review,
    /// verification checks, and bounded repair rounds.
    Swarm(Box<crate::swarm::SwarmArgs>),
    /// Reopen a past session of this workspace in the terminal UI.
    ///
    /// With no argument the session picker opens; `--last` takes the most
    /// recent one without asking.
    Resume {
        /// The session to reopen: the name given with `/rename`, or any part
        /// of it — otherwise a session id, whole or unambiguously partial
        /// (the short form `/status` and the picker print).
        #[arg(group = "target")]
        session: Option<String>,
        /// Reopen the most recently active session without the picker.
        #[arg(long, conflicts_with = "session", group = "target")]
        last: bool,
        /// Open a copy of that session, leaving the original as it is.
        #[arg(long, requires = "target")]
        fork: bool,
    },
    /// Manage explicitly saved, opt-in local notes (no model or session required).
    Notes {
        #[command(subcommand)]
        cmd: crate::notes::NotesCommand,
    },
    /// Inspect the proposed usage-data format offline. Never collects or sends usage.
    Telemetry {
        #[command(subcommand)]
        cmd: crate::telemetry::TelemetryCommand,
    },
    /// Inspect MCP declarations or query one explicitly confirmed local catalog.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Inspect and validate the project's wasm middleware modules.
    Module {
        #[command(subcommand)]
        cmd: ModuleCmd,
    },
    /// Continue with ChatGPT in the system browser.
    Login {
        /// Account provider to authorize.
        #[arg(default_value = "chatgpt", value_parser = ["chatgpt"])]
        provider: String,
    },
    /// Check the model endpoint, authentication, and workspace.
    Doctor,
    /// Update standalone OMS or inspect release metadata.
    Update {
        /// Show update status without installing; Nightly-stamped builds query Nightly metadata by default.
        #[arg(long)]
        check: bool,
        /// With --check: Inspect latest metadata for this channel without switching, downloading, or installing. Otherwise switch channels (managed installs only).
        #[arg(long, value_enum)]
        channel: Option<crate::update::Channel>,
        /// Inspect official artifact identities without downloading bytes or switching.
        #[arg(long, requires_all = ["channel", "check"])]
        verify_metadata: bool,
    },
    /// Print the official install command instead of creating a legacy managed layout.
    #[command(hide = true)]
    Install,
    /// Print the complete license texts and required notices for this build.
    /// The output goes to stdout and can be saved with
    /// `oms show-license > licenses.txt`. It works offline.
    ShowLicense,
    /// Page the third-party license texts this binary embeds with `less`.
    ///
    /// Only builds that embed them — the release CLI, whose build reads
    /// `SAKANA_CODE_BUILD_THIRD_PARTY_LICENSE_FILE` — carry this command at
    /// all; `cli/build.rs` decides.
    #[cfg(has_third_party_licenses)]
    ShowThirdPartyLicenses,
}

/// MCP configuration and read-only tool discovery.
#[derive(Debug, Subcommand)]
pub enum McpCmd {
    /// Validate and list server declarations by scope; never connect or execute.
    List,
    /// Query tool names only from one user-declared http://127.0.0.1:PORT/mcp endpoint.
    Tools {
        /// Exact server name in user config; workspace entries cannot select a target.
        name: String,
        /// Confirm the port of the local MCP server you trust for this request.
        #[arg(long)]
        port: std::num::NonZeroU16,
    },
}

/// `oms module …`: the module inspection commands.
#[derive(Debug, Subcommand)]
pub enum ModuleCmd {
    /// List configured modules with their live load status.
    ///
    /// Runs the same full load probe a session performs; exits non-zero if
    /// any ENABLED module is broken.
    List {
        /// Show the full error log under each failing module.
        #[arg(short, long)]
        verbose: bool,
    },
    /// Validate one module manifest (full load probe: manifest, compile,
    /// instantiate).
    Check {
        /// Path to the module's manifest TOML.
        manifest: PathBuf,
    },
    /// Scaffold an in-tree plugin project.
    New {
        /// Plugin id, such as `@me/guard`. The final segment is the directory.
        name: String,
        /// Plugin runtime kind.
        #[arg(long, value_enum)]
        kind: PluginKind,
        /// Source language for the generated plugin.
        #[arg(long, value_enum)]
        language: PluginLanguage,
        /// Middleware hooks, comma-separated. Required for middleware plugins.
        #[arg(long, value_delimiter = ',')]
        hooks: Vec<String>,
        /// Permitted middleware actions, comma-separated.
        #[arg(long, value_delimiter = ',')]
        actions: Vec<String>,
        /// Local Rust SDK crate path; relative paths are resolved from the working directory.
        /// Omit to use the crates.io `sakanacode-sdk` dependency.
        #[arg(long, value_name = "PATH")]
        rust_sdk_path: Option<PathBuf>,
    },
    /// Build in-tree plugin artifacts from their manifest metadata.
    Build {
        /// Plugin manifests to build.
        #[arg(value_name = "MANIFEST", required_unless_present = "all")]
        manifests: Vec<PathBuf>,
        /// Discover every manifest carrying a `[build]` table below the cwd.
        #[arg(long, conflicts_with = "manifests")]
        all: bool,
        /// Rebuild in temporary storage and fail if an artifact is stale.
        #[arg(long)]
        check: bool,
    },
}

/// Plugin kinds supported by the scaffold and build workflows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PluginKind {
    Middleware,
    Tool,
    Engine,
}

/// Source languages supported by the plugin scaffold workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PluginLanguage {
    Go,
    Rust,
}

/// The CLI's mode names. Kebab-case only (clap `ValueEnum`), so the
/// dangerous mode cannot be reached through an alias or a spelling variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PermissionMode {
    ReadOnly,
    WorkspaceWrite,
    FullAccess,
}

impl Cli {
    /// Parse `std::env::args`, exiting (via clap) on `--help`/`--version`/
    /// errors — and on `-p` combined with a subcommand, which clap cannot
    /// express as a conflict itself.
    pub fn parse_args() -> Self {
        let args = Self::try_parse().unwrap_or_else(|error| {
            // Only the failing invocation is parsed again. Clap's own
            // partial matches distinguish subcommands from option values;
            // they are never used to dispatch a command or accept an option.
            if error.use_stderr()
                && Self::command().ignore_errors(true).try_get_matches().is_ok_and(|matches| {
                    matches
                        .subcommand_matches("telemetry")
                        .is_some_and(|telemetry| telemetry.subcommand_matches("validate").is_some())
                })
            {
                clap::Error::raw(
                    error.kind(),
                    "invalid options for 'oms telemetry validate'; pipe one synthetic JSON object to stdin (see --help)\n",
                )
                .exit();
            }
            error.exit()
        });
        if args.mcp_profile.is_some()
            && !matches!(
                &args.command,
                None | Some(Command::Resume { .. } | Command::Exec { .. })
            )
        {
            clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--mcp-profile is available only for interactive or headless sessions",
            )
            .exit();
        }
        if args.prompt.is_some() && args.command.is_some() {
            clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "'-p/--prompt' cannot be combined with a subcommand; use `exec` directly\n",
            )
            .exit();
        }
        if args.bare && args.prompt.is_none() && !matches!(args.command, Some(Command::Exec { .. }))
        {
            clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "'--bare' is only available with 'exec' or '-p'\n",
            )
            .exit();
        }
        if args.resume_args.resume.is_some() && args.prompt.is_none() {
            clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "use --resume with `oms -p` or after `oms exec`\n",
            )
            .exit();
        }
        args
    }

    /// The sandbox mode this invocation runs under: `--yolo` and
    /// `--permission-mode` are explicit; the default is workspace-write.
    pub fn sandbox_mode(&self) -> PermissionMode {
        if self.yolo {
            return PermissionMode::FullAccess;
        }
        match self.permission_mode {
            Some(mode) => mode,
            None => PermissionMode::WorkspaceWrite,
        }
    }
}

/// The arguments, after the program name, that reopen `session_id` in `cwd`
/// under the restrictions it runs with. `engine` is a wasm engine's manifest;
/// `None` for the built-in engine. `None` when a path is not UTF-8.
///
/// Every restriction a launch can ask for is carried: the mode, a network
/// denial, web search turned off. Full access is left out: a terminal runs
/// this unattended, so it may narrow what the session can do and never widen
/// it.
pub fn resume_args(
    session_id: &str,
    cwd: &Path,
    engine: Option<&Path>,
    mode: PermissionMode,
    allow_network: bool,
    web_search: bool,
) -> Option<Vec<String>> {
    let mut args = vec!["resume", session_id, "-C", cwd.to_str()?];
    if let Some(engine) = engine {
        args.extend(["--engine", engine.to_str()?]);
    }
    let mode_name = mode.to_possible_value()?;
    if mode != PermissionMode::FullAccess {
        args.extend(["--permission-mode", mode_name.get_name()]);
    }
    if !allow_network {
        args.push("--deny-network");
    }
    if !web_search {
        args.push("--no-web-search");
    }
    Some(args.into_iter().map(str::to_owned).collect())
}

#[cfg(test)]
mod tests {
    //! Exercises the REAL clap parser: we drive `Cli::try_parse_from(...)` and
    //! never `parse_args()` (which would exit the process).

    use super::*;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Cli {
        let mut full = vec!["oms"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full).expect("expected successful parse")
    }

    #[test]
    fn mcp_profile_is_explicit_and_conflicts_with_bare() {
        let args = parse(&["exec", "--mcp-profile", "/config/mcp.toml", "hello"]);
        assert_eq!(
            args.mcp_profile.as_deref(),
            Some(Path::new("/config/mcp.toml"))
        );
        assert!(parse(&["exec", "hello"]).mcp_profile.is_none());
        assert!(Cli::try_parse_from([
            "oms",
            "exec",
            "--bare",
            "--mcp-profile",
            "/config/mcp.toml"
        ])
        .is_err());
        assert!(Cli::try_parse_from(["oms", "exec", "--mcp-profile-sha256", "bad"]).is_err());
    }

    fn try_parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut full = vec!["oms"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full)
    }

    /// The command a terminal is told to run reopens that exact session.
    #[test]
    fn resume_args_parse_back_to_the_session_they_name() {
        let (cwd, engine) = (Path::new("/my repo"), Path::new("/e/engine.toml"));
        let (id, mode) = ("0001795543200-00c0ffee", PermissionMode::WorkspaceWrite);
        let args = resume_args(id, cwd, Some(engine), mode, true, true).unwrap();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let cli = parse(&args);
        match &cli.command {
            Some(Command::Resume {
                session,
                last,
                fork,
            }) => {
                assert_eq!(session.as_deref(), Some(id));
                assert!(!last && !fork);
            }
            other => panic!("expected Resume, got {other:?}"),
        }
        assert_eq!(cli.cwd.as_deref(), Some(cwd));
        assert_eq!(cli.engine.as_deref(), Some("/e/engine.toml"));
        assert_eq!((cli.sandbox_mode(), cli.deny_network), (mode, false));
        assert!(!cli.no_web_search);

        let builtin = resume_args(id, cwd, None, mode, true, true).unwrap();
        assert!(!builtin.iter().any(|arg| arg == "--engine"));
    }

    /// A restore keeps the session's restrictions and never widens them:
    /// read-only, a network denial and web search off come back; full access
    /// does not.
    #[test]
    fn resume_args_carry_restrictions_and_no_grants() {
        let restored = |mode, allow_network, web_search| {
            let cwd = Path::new("/r");
            let args = resume_args(
                "0001795543200-00c0ffee",
                cwd,
                None,
                mode,
                allow_network,
                web_search,
            );
            let args = args.unwrap();
            let cli = parse(&args.iter().map(String::as_str).collect::<Vec<_>>());
            (cli.sandbox_mode(), !cli.deny_network, !cli.no_web_search)
        };
        assert_eq!(
            restored(PermissionMode::ReadOnly, false, false),
            (PermissionMode::ReadOnly, false, false)
        );
        assert_eq!(
            restored(PermissionMode::FullAccess, false, false),
            (PermissionMode::WorkspaceWrite, false, false)
        );
    }

    // Bare invocation parses to no subcommand — the terminal UI.
    #[test]
    fn no_args_launches_the_tui() {
        assert!(parse(&[]).command.is_none());
    }

    /// `exec` takes an optional prompt and the output flags; bare `-p` (the
    /// stdin shape) parses as the `-` sentinel; `-p` with a value carries it.
    #[test]
    fn exec_and_prompt_shorthand() {
        let r = parse(&["exec", "fix it", "--json", "-o", "out.md"]);
        match &r.command {
            Some(Command::Exec { prompt, .. }) => assert_eq!(prompt.as_deref(), Some("fix it")),
            other => panic!("expected Exec, got {other:?}"),
        }
        assert!(r.json);
        assert_eq!(
            r.output_last_message.as_deref(),
            Some(std::path::Path::new("out.md"))
        );
        assert!(matches!(
            parse(&["exec"]).command,
            Some(Command::Exec { prompt: None, .. })
        ));
        // The output flags ride the `-p` shorthand too.
        let r = parse(&["-p", "hello", "--json", "-o", "out.md"]);
        assert!(r.json && r.prompt.is_some() && r.output_last_message.is_some());
        assert_eq!(parse(&["-p"]).prompt.as_deref(), Some("-"));
        assert_eq!(parse(&["-p", "hello"]).prompt.as_deref(), Some("hello"));
        // `-p` plus a subcommand parses, but `parse_args` rejects it (clap
        // cannot express a conflict against the subcommand slot).
        let both = parse(&["-p", "hello", "doctor"]);
        assert!(both.prompt.is_some() && both.command.is_some());
    }

    /// `resume` takes an optional id OR `--last`, never both — an explicit
    /// id and "whatever ran last" are contradictory instructions.
    #[test]
    fn resume_takes_an_id_or_last() {
        assert!(matches!(
            parse(&["resume"]).command,
            Some(Command::Resume {
                session: None,
                last: false,
                fork: false
            })
        ));
        match parse(&["resume", "0199ab"]).command {
            Some(Command::Resume { session, last, .. }) => {
                assert_eq!(session.as_deref(), Some("0199ab"));
                assert!(!last);
            }
            other => panic!("expected Resume, got {other:?}"),
        }
        assert!(matches!(
            parse(&["resume", "--last"]).command,
            Some(Command::Resume {
                session: None,
                last: true,
                fork: false
            })
        ));
        assert!(try_parse(&["resume", "--last", "0199ab"]).is_err());
        // `--fork` copies the session named either way, so it needs one named.
        for target in ["0199ab", "--last"] {
            assert!(matches!(
                parse(&["resume", target, "--fork"]).command,
                Some(Command::Resume { fork: true, .. })
            ));
        }
        assert!(try_parse(&["resume", "--fork"]).is_err());
        // Global flags ride it like every other subcommand.
        assert_eq!(
            parse(&["resume", "--last", "-C", "/repo"]).cwd.as_deref(),
            Some(std::path::Path::new("/repo"))
        );
    }

    #[test]
    fn only_chatgpt_has_a_login_command() {
        assert!(matches!(
            parse(&["login", "chatgpt"]).command,
            Some(Command::Login { .. })
        ));
        assert!(try_parse(&["login", "sakana"]).is_err());
        assert!(try_parse(&["logout"]).is_err());
        assert!(matches!(parse(&["doctor"]).command, Some(Command::Doctor)));
    }

    /// The license command exists exactly when the build embedded the texts,
    /// which is what `cli/build.rs` turns into this cfg.
    #[cfg(has_third_party_licenses)]
    #[test]
    fn the_license_command_is_offered_when_the_texts_are_embedded() {
        assert!(matches!(
            parse(&["show-third-party-licenses"]).command,
            Some(Command::ShowThirdPartyLicenses)
        ));
    }

    #[test]
    fn the_show_license_command_parses() {
        assert!(matches!(
            parse(&["show-license"]).command,
            Some(Command::ShowLicense)
        ));
    }

    #[cfg(not(has_third_party_licenses))]
    #[test]
    fn the_license_command_is_absent_without_embedded_texts() {
        assert!(try_parse(&["show-third-party-licenses"]).is_err());
    }

    #[test]
    fn module_subcommands_parse() {
        assert!(matches!(
            parse(&["module", "list"]).command,
            Some(Command::Module {
                cmd: ModuleCmd::List { verbose: false }
            })
        ));
        assert!(matches!(
            parse(&["module", "list", "-v"]).command,
            Some(Command::Module {
                cmd: ModuleCmd::List { verbose: true }
            })
        ));
        match parse(&["module", "check", "m/fugu.module.toml"]).command {
            Some(Command::Module {
                cmd: ModuleCmd::Check { manifest },
            }) => assert_eq!(manifest, PathBuf::from("m/fugu.module.toml")),
            other => panic!("expected Module Check, got {other:?}"),
        }
        match parse(&[
            "module",
            "new",
            "@me/guard",
            "--kind",
            "middleware",
            "--language",
            "rust",
            "--hooks",
            "model.before_call,tool.before_execute",
            "--actions",
            "tool.decision,model.system.append",
        ])
        .command
        {
            Some(Command::Module {
                cmd:
                    ModuleCmd::New {
                        name,
                        kind,
                        language,
                        hooks,
                        actions,
                        rust_sdk_path,
                    },
            }) => {
                assert_eq!(name, "@me/guard");
                assert_eq!(kind, PluginKind::Middleware);
                assert_eq!(language, PluginLanguage::Rust);
                assert_eq!(hooks, vec!["model.before_call", "tool.before_execute"]);
                assert_eq!(actions, vec!["tool.decision", "model.system.append"]);
                assert_eq!(rust_sdk_path, None);
            }
            other => panic!("expected Module New, got {other:?}"),
        }
        match parse(&[
            "module",
            "new",
            "@me/local",
            "--kind",
            "tool",
            "--language",
            "rust",
            "--rust-sdk-path",
            "sdk/rust",
        ])
        .command
        {
            Some(Command::Module {
                cmd: ModuleCmd::New { rust_sdk_path, .. },
            }) => assert_eq!(rust_sdk_path, Some(PathBuf::from("sdk/rust"))),
            other => panic!("expected Module New with Rust SDK path, got {other:?}"),
        }
        assert!(try_parse(&[
            "module",
            "new",
            "@me/guard",
            "--kind",
            "middleware",
            "--language",
            "rust",
            "--hooks",
            "model.before_call",
            "--register"
        ])
        .is_err());
        assert!(try_parse(&[
            "module",
            "new",
            "@me/guard",
            "--kind",
            "middleware",
            "--hooks",
            "model.before_call"
        ])
        .is_err());
        assert!(matches!(
            parse(&[
                "module",
                "build",
                "one/manifest.toml",
                "two/manifest.toml",
                "--check"
            ])
            .command,
            Some(Command::Module {
                cmd: ModuleCmd::Build {
                    all: false,
                    check: true,
                    ..
                }
            })
        ));
        assert!(matches!(
            parse(&["module", "build", "--all"]).command,
            Some(Command::Module {
                cmd: ModuleCmd::Build {
                    all: true,
                    check: false,
                    ..
                }
            })
        ));
        assert!(try_parse(&["module", "build"]).is_err());
        assert!(try_parse(&["module", "build", "manifest.toml", "--all"]).is_err());
        // A bare `module` needs a subcommand.
        assert!(try_parse(&["module"]).is_err());
    }

    // Global flags work before or after the subcommand.
    #[test]
    fn model_and_cwd_flags() {
        let r = parse(&["doctor", "--model", "fugu-pro", "-C", "/repo"]);
        assert_eq!(r.model.as_deref(), Some("fugu-pro"));
        assert_eq!(r.cwd.as_deref(), Some(std::path::Path::new("/repo")));
        let r2 = parse(&["--model", "fugu-pro", "doctor"]);
        assert_eq!(r2.model.as_deref(), Some("fugu-pro"));
        assert!(matches!(r2.command, Some(Command::Doctor)));
        // `--cd` is a visible alias for `--cwd`.
        let r3 = parse(&["doctor", "--cd", "/x"]);
        assert_eq!(r3.cwd.as_deref(), Some(std::path::Path::new("/x")));
    }

    // `--no-web-search` is a global boolean flag; absent leaves web search on.
    #[test]
    fn no_web_search_flag() {
        assert!(!parse(&["doctor"]).no_web_search);
        assert!(parse(&["--no-web-search", "doctor"]).no_web_search);
        assert!(parse(&["doctor", "--no-web-search"]).no_web_search);
    }

    // `--model` with no value is a parse error, not silently unset.
    #[test]
    fn model_requires_value() {
        assert!(try_parse(&["doctor", "--model"]).is_err());
    }

    // `--engine` is global (before or after the subcommand), optional, and
    // requires a value.
    #[test]
    fn engine_flag() {
        assert!(parse(&[]).engine.is_none());
        assert_eq!(
            parse(&["--engine", "builtin"]).engine.as_deref(),
            Some("builtin")
        );
        let r = parse(&["exec", "hi", "--engine", "engines/std/manifest.toml"]);
        assert_eq!(r.engine.as_deref(), Some("engines/std/manifest.toml"));
        let r2 = parse(&["--engine", "wasm:/e/manifest.toml", "doctor"]);
        assert_eq!(r2.engine.as_deref(), Some("wasm:/e/manifest.toml"));
        assert!(try_parse(&["--engine"]).is_err());
    }

    // Version is `-V`/`--version`; `-v` is NOT version.
    // Mode flags: canonical names only; --yolo is the explicit shorthand;
    // the two cannot be combined; the default is workspace-write.
    #[test]
    fn permission_mode_flags() {
        assert_eq!(parse(&[]).sandbox_mode(), PermissionMode::WorkspaceWrite);
        assert_eq!(
            parse(&["--permission-mode", "read-only"]).sandbox_mode(),
            PermissionMode::ReadOnly
        );
        assert_eq!(
            parse(&["--permission-mode", "workspace-write"]).sandbox_mode(),
            PermissionMode::WorkspaceWrite
        );
        assert_eq!(
            parse(&["--permission-mode", "full-access"]).sandbox_mode(),
            PermissionMode::FullAccess
        );
        assert_eq!(
            parse(&["--yolo"]).sandbox_mode(),
            PermissionMode::FullAccess
        );
    }

    #[test]
    fn deny_network_is_off_by_default_and_global() {
        assert!(!parse(&[]).deny_network);
        assert!(parse(&["--deny-network"]).deny_network);
        let r = parse(&["doctor", "--deny-network"]);
        assert!(r.deny_network);
        assert!(matches!(r.command, Some(Command::Doctor)));
    }

    // The dangerous mode has exactly one spelling — aliases and variants fail
    // closed at parse time.
    #[test]
    fn full_access_has_no_aliases() {
        for bad in [
            "full",
            "FULL-ACCESS",
            "danger-full-access",
            "yolo",
            "full_access",
        ] {
            assert!(
                try_parse(&["--permission-mode", bad]).is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert!(try_parse(&["--yolo", "--permission-mode", "read-only"]).is_err());
    }

    #[test]
    fn version_and_help() {
        let version = try_parse(&["--version"]).unwrap_err();
        assert_eq!(version.kind(), ErrorKind::DisplayVersion);
        assert_eq!(
            version.to_string().trim(),
            format!("oms {}", crate::update::VERSION)
        );
        assert_eq!(
            try_parse(&["-V"]).unwrap_err().kind(),
            ErrorKind::DisplayVersion
        );
        let err = try_parse(&["-v"]).unwrap_err();
        assert_ne!(err.kind(), ErrorKind::DisplayVersion);
        let help = try_parse(&["--help"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        let text = help.to_string();
        assert!(text.contains("Usage: oms "));
        assert!(text.contains("oms resume --last"));
        assert!(!text.contains("sakana "));
    }
}
