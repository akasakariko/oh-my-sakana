//! `@std/powershell` — Windows shell execution, run under the session's OS
//! sandbox (Microsoft MXC). Without one, confined permission modes refuse
//! execution rather than run unsandboxed.

use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context;
use base64::Engine as _;
use path_clean::PathClean;

use super::process_output::{collect, NativeShellOutput};
use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::error::ToolCancelled;
use crate::process_tree::ProcessTree;
use crate::sandbox;
use crate::tools::macros::define_tool;
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::ToolImpl;
use crate::tools::ToolCapability;

pub(super) struct PowerShellModule;

impl BuiltinModule for PowerShellModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/powershell",
            "PowerShell",
            "Run Windows PowerShell commands, sandboxed by Microsoft MXC outside Full Access.",
            true,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        vec![(
            powershell_spec(),
            ToolImpl::from_async_fn(|args| {
                crate::session::shell_jobs::track(args, "powershell", powershell)
            }),
            vec![ToolCapability::ProcessExec],
        )]
    }
}

define_tool!(
    name = "powershell",
    description = "Run a Windows PowerShell command and return its stdout/stderr and exit code. Outside Full Access it runs in a sandbox: Read Only prohibits workspace writes, Workspace Write confines them to the workspace, the network may be closed, and Git-for-Windows bash and other MSYS tools (sh, sed, grep from Git's usr\\bin) cannot start, so use PowerShell and native programs.",
    args = {
        command: String => ( type = "string", description = "PowerShell script to execute (not Bash syntax)." ),
        workdir: Option<String> => (
            type = "string",
            description = "Working directory, relative to the session directory or absolute. Defaults to the session directory."
        ),
        timeout_ms: Option<u64> => (
            type = "integer",
            description = "Time limit in milliseconds (default 600000; max 1800000). On expiry the shell process is killed; the timeout error includes bounded stdout and stderr captured so far."
        ),
    },
    required = ["command"],
    spec_fn = powershell_spec,
    async fn powershell(args, cwd, policy, cancel) -> NativeShellOutput {
        if cancel.is_cancelled() { anyhow::bail!(ToolCancelled("cancelled")); }
        let workdir = args
            .workdir
            .map_or_else(|| cwd.clone(), |w| cwd.join(&w).clean());

        // -EncodedCommand is UTF-16LE Base64, so quotes and multiline/non-ASCII
        // scripts survive the Windows process command-line quoting intact.
        let script = format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); {}",
            args.command
        );
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let flags = ["-NoLogo", "-NoProfile", "-NonInteractive", "-OutputFormat", "Text", "-EncodedCommand"];
        let timeout =
            std::time::Duration::from_millis(args.timeout_ms.unwrap_or(600_000).min(1_800_000));
        let started = std::time::Instant::now();

        let host_match = policy.match_host_command(&args.command, &workdir);
        let host_notice = host_match
            .as_ref()
            .map(|matched| crate::host_exec::format_host_exec_marker(&matched.name, &matched.path));
        let (stdout, stderr, code) = if let Some(matched) = &host_match {
            let exec_dir = std::fs::canonicalize(&workdir).unwrap_or_else(|_| workdir.clone());
            let mut cmd = sandbox::unsandboxed_program(&exec_dir, &matched.path);
            cmd.args(&matched.args);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            use std::os::windows::process::CommandExt as _;
            cmd.as_std_mut().creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            let mut child = cmd
                .spawn()
                .with_context(|| format!("spawn {}", matched.name))
                .map_err(|err| match &host_notice {
                    Some(notice) => err.context(notice.clone()),
                    None => err,
                })?;
            let tree = ProcessTree::of(&child);
            let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
            let wait = async { child.wait().await.map(|s| s.code()) };
            let ran = match collect(stdout, stderr, wait, &cancel, timeout).await {
                Ok(ran) => ran,
                Err(err) => {
                    if err.is::<ToolCancelled>() {
                        return Err(err);
                    }
                    if let Some(notice) = host_notice {
                        return Err(err.context(notice));
                    }
                    return Err(err);
                }
            };
            tree.release();
            ran
        } else if policy.is_unrestricted() {
            let mut cmd = sandbox::command(&policy, &workdir, "powershell.exe")?;
            cmd.args(flags)
                .arg(encoded)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            // A GUI launch must not flash a console window for each tool call.
            use std::os::windows::process::CommandExt as _;
            cmd.as_std_mut().creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            let mut child = cmd.spawn().context("spawn powershell.exe")?;
            // Dropped on cancel or timeout: kills everything the script started.
            let tree = ProcessTree::of(&child);
            let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
            let wait = async { child.wait().await.map(|s| s.code()) };
            let ran = collect(stdout, stderr, wait, &cancel, timeout).await?;
            tree.release();
            ran
        } else {
            // The sandbox (MXC) starts the process itself; dropped on cancel or
            // timeout, it kills everything the script started. Do not bypass it
            // merely because powershell.exe is available on the host.
            let line = format!("{} -EncodedCommand {encoded}", sandbox::powershell_prefix()?);
            let mut child = sandbox::spawn(&policy, dirs::home_dir().as_deref(), &workdir, &line)?;
            let (stdout, stderr) = (child.take_stdout(), child.take_stderr());
            let wait = async { child.wait().await.map(Some) };
            collect(stdout, stderr, wait, &cancel, timeout).await?
        };
        Ok(NativeShellOutput::from_capture_with_notice(
            code,
            started.elapsed(),
            stdout,
            stderr,
            host_notice.as_deref(),
        ))
    }
);

#[cfg(test)]
mod tests {
    use super::super::testing::{cwd, nocancel, nopolicy, tool_args};
    use super::*;

    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::constants::tool::CAPTURE_MAX_BYTES;
    use crate::policy::Policy;
    use crate::tools::tooldefs::{ToolArgs, ToolOutput};
    use tokio_util::sync::CancellationToken;

    async fn powershell(args: ToolArgs) -> anyhow::Result<ToolOutput> {
        super::powershell(args).await.map(|result| result.tool)
    }

    #[tokio::test]
    async fn windows_native_shell_preserves_a_real_minus_one_exit() {
        let output = super::powershell(tool_args(
            r#"{"command":"exit -1"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(output.code, Some(-1));
        assert_eq!(output.tool.exit_code, Some(-1));
    }

    async fn run(command: &str, policy: &Policy) -> anyhow::Result<ToolOutput> {
        let args = serde_json::json!({ "command": command }).to_string();
        powershell(tool_args(
            &args,
            &cwd(),
            policy,
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
    }

    fn assert_unavailable(error: &anyhow::Error, policy: &Policy) {
        assert!(
            std::env::var_os("OMS_REQUIRE_LIVE_MXC").is_none(),
            "expected live MXC: {error:#}"
        );
        assert!(
            matches!(sandbox::warning(policy), Some(sandbox::Warning::NoShell(_))),
            "capable host failed to launch: {error:#}"
        );
        assert!(
            error.to_string().contains("refusing to run unsandboxed"),
            "{error:#}"
        );
    }

    /// Confined modes run in the sandbox where MXC is available, and
    /// refuse to run anywhere else.
    #[tokio::test]
    async fn confined_modes_run_sandboxed_or_fail_closed() {
        // Under the real home, like a project (see `sandbox::windows`).
        let ws = tempfile::Builder::new()
            .prefix("sakanacode_ro_")
            .tempdir_in(dirs::home_dir().unwrap())
            .unwrap();
        let args = serde_json::json!({ "command": "Write-Output 'live-read-only'; Set-Content probe.txt x; exit 3" }).to_string();
        let result = powershell(tool_args(
            &args,
            ws.path(),
            &Policy::read_only([ws.path().to_owned()]),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await;
        let written = ws.path().join("probe.txt").exists();
        match result {
            Ok(output) => {
                assert_eq!(output.exit_code, Some(3), "{}", output.output);
                assert!(
                    output
                        .output
                        .lines()
                        .any(|line| line.trim() == "live-read-only"),
                    "{}",
                    output.output
                );
                assert!(!written, "a read-only command wrote the workspace");
            }
            Err(error) => {
                assert!(!written);
                assert_unavailable(&error, &Policy::read_only([ws.path().to_owned()]));
            }
        }
    }

    /// `npm` and `pnpm` are `.ps1` wrappers, so scripts must run confined too.
    #[tokio::test]
    async fn confined_modes_run_ps1_scripts() {
        // Under the real home, like a project (see `sandbox::windows`).
        let ws = tempfile::Builder::new()
            .prefix("sakanacode_ps1_")
            .tempdir_in(dirs::home_dir().unwrap())
            .unwrap();
        std::fs::write(ws.path().join("hello.ps1"), "'ps1 ran'").unwrap();
        let args = serde_json::json!({ "command": "$ErrorActionPreference='Stop'; Write-Output 'live-workspace-write'; .\\hello.ps1" }).to_string();
        let result = powershell(tool_args(
            &args,
            ws.path(),
            &Policy::workspace_write([ws.path().to_owned()]),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await;
        match result {
            Ok(output) => {
                assert!(
                    output
                        .output
                        .lines()
                        .any(|line| line.trim() == "live-workspace-write"),
                    "{}",
                    output.output
                );
                // Unsigned local scripts are allowed only when the effective host policy permits them.
                let permits = sandbox::powershell_prefix()
                    .unwrap()
                    .contains("-ExecutionPolicy RemoteSigned ");
                assert_eq!(output.exit_code == Some(0), permits, "{}", output.output);
                assert_eq!(
                    output.output.lines().any(|line| line.trim() == "ps1 ran"),
                    permits,
                    "{}",
                    output.output
                );
            }
            // No MXC here: refused, as `confined_modes_run_sandboxed_or_fail_closed` checks.
            Err(error) => {
                assert_unavailable(&error, &Policy::workspace_write([ws.path().to_owned()]));
            }
        }
    }

    #[tokio::test]
    async fn runs_unicode_script_and_reports_exit_code() {
        let output = run("Write-Output '日本語'", &nopolicy()).await.unwrap();
        assert_eq!(output.exit_code, Some(0));
        assert!(output.output.contains("日本語"), "{}", output.output);
        assert!(output.output.starts_with("exit code 0\nelapsed "));

        let failed = run("exit 7", &nopolicy()).await.unwrap();
        assert_eq!(failed.exit_code, Some(7));
    }

    #[tokio::test]
    async fn workdir_resolves_relative_to_session() {
        let directory = tempfile::tempdir().unwrap();
        let child = directory.path().join("subdir");
        std::fs::create_dir_all(&child).unwrap();
        let args = serde_json::json!({ "command": "(Get-Location).Path", "workdir": "subdir" })
            .to_string();
        let output = powershell(tool_args(
            &args,
            directory.path(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(output.exit_code, Some(0));
        let actual = output.output.lines().nth(2).unwrap().trim();
        assert_eq!(
            std::fs::canonicalize(actual).unwrap(),
            std::fs::canonicalize(child).unwrap()
        );
    }

    #[tokio::test]
    async fn captured_output_is_bounded() {
        let command = format!("[Console]::Write('x' * {})", CAPTURE_MAX_BYTES + 100);
        let output = run(&command, &nopolicy()).await.unwrap();
        assert!(output.output.contains("[stdout capture capped:"));
        assert!(output.output.len() <= CAPTURE_MAX_BYTES + 256);
    }

    #[tokio::test]
    async fn cancellation_stops_a_running_command() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = powershell(tool_args(
            r#"{"command":"Start-Sleep -Seconds 30"}"#,
            &cwd(),
            &nopolicy(),
            &cancel,
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await;
        assert!(result.unwrap_err().to_string().contains("cancelled"));
    }

    #[tokio::test]
    async fn timeout_keeps_output_from_a_running_command() {
        let result = powershell(tool_args(
            r#"{"command":"[Console]::Out.Write('compile status'); [Console]::Error.Write('compiler warning'); Start-Sleep -Seconds 30","timeout_ms":5000}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("timed out"), "{message}");
        assert!(message.contains("stdout:\ncompile status"), "{message}");
        assert!(message.contains("stderr:\ncompiler warning"), "{message}");
    }

    #[tokio::test]
    async fn missing_command_is_rejected() {
        let result = powershell(tool_args(
            "{}",
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await;
        assert!(result.is_err());
    }
}
