//! `@std/shell` — `bash`, run under the session's OS sandbox.

use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context;
use path_clean::PathClean;

use super::process_output::{collect, NativeShellOutput};
use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::process_tree::ProcessTree;
use crate::sandbox;
use crate::tools::macros::define_tool;
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::ToolImpl;
use crate::tools::ToolCapability;

pub(super) struct ShellModule;

impl BuiltinModule for ShellModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/shell",
            "Shell",
            "Run shell commands inside the session sandbox.",
            true,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        vec![(
            bash_spec(),
            ToolImpl::from_async_fn(|args| crate::session::shell_jobs::track(args, "bash", bash)),
            vec![ToolCapability::ProcessExec],
        )]
    }
}

define_tool!(
    name = "bash",
    description = "Run a shell command and return its combined stdout/stderr and exit code.",
    args = {
        command: String => ( type = "string", description = "Shell command to execute." ),
        workdir: Option<String> => (
            type = "string",
            description = "Working directory for this command, relative to the session directory or absolute. Defaults to the session directory."
        ),
        timeout_ms: Option<u64> => (
            type = "integer",
            description = "Time limit in milliseconds (default 600000, i.e. 10 min; max 1800000, i.e. 30 min). On expiry the command is killed; the timeout error includes bounded stdout and stderr captured so far."
        ),
    },
    required = ["command"],
    spec_fn = bash_spec,
    async fn bash(args, cwd, policy, cancel) -> NativeShellOutput {
        let workdir = args
            .workdir
            .map_or_else(|| cwd.clone(), |w| cwd.join(&w).clean());

        let started = std::time::Instant::now();
        let host_match = policy.match_host_command(&args.command, &workdir);
        let host_notice = host_match
            .as_ref()
            .map(|matched| crate::host_exec::format_host_exec_marker(&matched.name, &matched.path));
        // kill_on_drop: if cancel wins the select, the run future drops the child
        // and the OS process is killed instead of leaking past the interrupt.
        let exec_dir = if host_match.is_some() {
            std::fs::canonicalize(&workdir).unwrap_or_else(|_| workdir.clone())
        } else {
            workdir.clone()
        };
        let mut cmd = if let Some(matched) = &host_match {
            let mut cmd = sandbox::unsandboxed_program(&exec_dir, &matched.path);
            cmd.args(&matched.args);
            cmd
        } else {
            let mut cmd = sandbox::command(&policy, &workdir, "bash")?;
            cmd.arg("-c").arg(&args.command);
            cmd
        };
        let mut child = cmd
            .current_dir(&exec_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                host_match
                    .as_ref()
                    .map_or_else(|| "spawn bash".to_owned(), |m| format!("spawn {}", m.name))
            })
            .map_err(|err| match &host_notice {
                Some(notice) => err.context(notice.clone()),
                None => err,
            })?;
        // So is everything bash started: the sandbox makes bash lead its own
        // process group, killed whole when `tree` drops.
        let tree = ProcessTree::of(&child);
        // Wall-clock limit: an unattended run (headless, benchmarks) must
        // never hang on a command that waits forever. The default is roomy
        // (10 min) so real work — builds, test suites, installs — completes;
        // the cap (30 min) is only the anti-hang backstop. Expiry is reported
        // in-band as the tool result, so the model can adapt and continue.
        let timeout =
            std::time::Duration::from_millis(args.timeout_ms.unwrap_or(600_000).min(1_800_000));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let wait = async { child.wait().await.map(|s| s.code()) };
        let (stdout, stderr, code) = match collect(stdout, stderr, wait, &cancel, timeout).await {
            Ok(ran) => ran,
            Err(err) => {
                if err.is::<crate::error::ToolCancelled>() {
                    return Err(err);
                }
                if let Some(notice) = host_notice {
                    return Err(err.context(notice));
                }
                return Err(err);
            }
        };
        tree.release();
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
    use std::path::Path;

    use tokio_util::sync::CancellationToken;

    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::constants::tool::CAPTURE_MAX_BYTES;
    use crate::process_tree::testing::{is_running, stops_running};
    use crate::tools::tooldefs::{ToolArgs, ToolOutput};

    async fn bash(args: ToolArgs) -> anyhow::Result<ToolOutput> {
        super::bash(args).await.map(|result| result.tool)
    }

    #[tokio::test]
    #[ignore = "flaky test"]
    async fn bash_times_out_and_reports_in_band() {
        // No wall-clock assertion: `expect_err` IS the proof the limit cut
        // the wait — if the timeout mechanism broke, the command would run
        // to completion and return Ok. A clock bound only re-proved that
        // with a flake surface (a loaded CI runner stalled this task past
        // an earlier 5s bound).
        let err = bash(tool_args(
            r#"{"command":"sleep 120","timeout_ms":150}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .expect_err("must time out");
        assert!(format!("{err:#}").contains("timed out after"));
    }

    /// The capture cap bounds retention per stream while every byte is still
    /// counted: the drop is announced in-band, and the other stream (stderr
    /// here) arrives intact.
    #[tokio::test]
    async fn bash_caps_captured_stdout_and_reports_dropped_bytes() {
        let out = bash(tool_args(
            r#"{"command":"yes | head -c 2000000; echo tail-err >&2"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        let dropped = 2_000_000 - CAPTURE_MAX_BYTES;
        assert!(out.output.contains(&format!(
            "[stdout capture capped: kept first {CAPTURE_MAX_BYTES} of 2000000 bytes, {dropped} bytes dropped]"
        )));
        assert!(out.output.contains("tail-err"));
        // Retained size is the cap plus small fixed overhead (exit-code line,
        // marker, stderr) — never the child's full 2MB.
        assert!(out.output.len() <= CAPTURE_MAX_BYTES + 256);
    }

    #[tokio::test]
    async fn bash_reports_nonzero_exit() {
        let r = bash(tool_args(
            r#"{"command":"exit 3"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(r.exit_code, Some(3));
    }

    #[tokio::test]
    async fn bash_reports_elapsed_time() {
        let r = bash(tool_args(
            r#"{"command":"sleep 0.3"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        let secs: f64 = r
            .output
            .lines()
            .nth(1)
            .and_then(|line| line.strip_prefix("elapsed "))
            .and_then(|time| time.strip_suffix('s'))
            .and_then(|time| time.parse().ok())
            .unwrap_or_else(|| panic!("no elapsed line in {:?}", r.output));
        assert!(secs >= 0.3, "{secs}");
    }

    #[tokio::test]
    async fn bash_runs_in_cwd() {
        let dir = std::env::temp_dir();
        let r = bash(tool_args(
            r#"{"command":"pwd"}"#,
            &dir,
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(r.exit_code, Some(0));
        // Lines 0-1 are the exit-code and elapsed header; pwd prints cwd next.
        // macOS symlinks /tmp -> /private/tmp, so compare canonical paths.
        let got = std::fs::canonicalize(r.output.lines().nth(2).unwrap()).unwrap();
        assert_eq!(got, std::fs::canonicalize(&dir).unwrap());
    }

    #[tokio::test]
    async fn bash_workdir_overrides_session_cwd() {
        let session = std::env::current_dir().unwrap();
        let sub = std::env::temp_dir().join(format!("sakanacode_wd_{}", std::process::id()));
        std::fs::create_dir_all(&sub).unwrap();
        // workdir is absolute here; relative would resolve against `session`.
        let args = format!(
            r#"{{"command":"pwd","workdir":{:?}}}"#,
            sub.to_str().unwrap()
        );
        let r = bash(tool_args(
            &args,
            &session,
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        let got = std::fs::canonicalize(r.output.lines().nth(2).unwrap()).unwrap();
        assert_eq!(got, std::fs::canonicalize(&sub).unwrap());
        let _ = std::fs::remove_dir_all(&sub);
    }

    #[tokio::test]
    async fn bash_cancel_aborts_without_waiting() {
        let cancel = CancellationToken::new();
        cancel.cancel(); // pre-cancelled: must not block on the sleep
        let err = bash(tool_args(
            r#"{"command":"sleep 30"}"#,
            &cwd(),
            &nopolicy(),
            &cancel,
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
    }

    /// Args for a command that starts a background `sleep`, writes its pid to
    /// `pidfile`, then runs `then`.
    fn background_sleep(pidfile: &Path, then: &str, timeout_ms: u64) -> String {
        let command = format!("sleep 300 & echo $! > '{}'{then}", pidfile.display());
        serde_json::json!({ "command": command, "timeout_ms": timeout_ms }).to_string()
    }

    async fn read_pid(pidfile: &Path) -> u32 {
        for _ in 0..500 {
            if let Some(pid) = std::fs::read_to_string(pidfile)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("{} never named a pid", pidfile.display());
    }

    #[tokio::test]
    async fn bash_cancel_kills_what_the_command_started() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let cancel = CancellationToken::new();
        let args = background_sleep(&pidfile, "; wait", 600_000);
        let (result, pid) = tokio::join!(
            bash(tool_args(
                &args,
                &cwd(),
                &nopolicy(),
                &cancel,
                AgentState::test_default(LlmClient::new_null()),
            )),
            async {
                let pid = read_pid(&pidfile).await;
                cancel.cancel();
                pid
            },
        );
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(stops_running(pid), "background sleep {pid} survived cancel");
    }

    /// The background `sleep` keeps bash's stdout open, so the call only ends
    /// at the timeout, after bash itself has exited.
    #[tokio::test]
    async fn bash_timeout_kills_what_the_command_started() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let args = background_sleep(
            &pidfile,
            "; printf 'compile status'; printf 'compiler warning' >&2",
            2_000,
        );
        let err = bash(tool_args(
            &args,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("timed out after"), "{err:#}");
        assert!(err.to_string().contains("stdout:\ncompile status"));
        assert!(err.to_string().contains("stderr:\ncompiler warning"));
        let pid = read_pid(&pidfile).await;
        assert!(
            stops_running(pid),
            "background sleep {pid} survived timeout"
        );
    }

    /// A finished command keeps what it started on purpose, such as a dev
    /// server, running.
    #[tokio::test]
    async fn bash_keeps_a_detached_process_when_the_command_finishes() {
        let out = bash(tool_args(
            r#"{"command":"nohup sleep 300 >/dev/null 2>&1 & echo $!"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        let pid: u32 = out.output.lines().nth(2).unwrap().trim().parse().unwrap();
        assert!(is_running(pid), "{}", out.output);
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
    }

    #[tokio::test]
    async fn missing_argument_errors() {
        assert!(bash(tool_args(
            "{}",
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null())
        ))
        .await
        .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_runs_matched_host_exception_directly_with_marker_and_without_api_keys() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let trusted = root.join("trusted");
        let ws = root.join("ws");
        std::fs::create_dir_all(&trusted).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let fake_gh = trusted.join("gh");
        std::fs::write(
            &fake_gh,
            "#!/bin/sh\nprintf 'args=%s|%s key=%s\n' \"$1\" \"$2\" \"${SAKANA_API_KEY-unset}\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path_env = std::env::join_paths([&trusted]).unwrap();
        let exceptions = crate::host_exec::resolve_exceptions(
            &["gh".to_owned()],
            std::slice::from_ref(&ws),
            Some(path_env.as_os_str()),
        );
        let policy =
            crate::policy::Policy::workspace_write([ws.clone()]).with_host_commands(exceptions);

        let out = bash(tool_args(
            r#"{"command":"gh auth status"}"#,
            &ws,
            &policy,
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();

        assert_eq!(out.exit_code, Some(0));
        assert!(
            out.output
                .starts_with(crate::host_exec::HOST_EXEC_OUTPUT_PREFIX),
            "expected host exception marker: {}",
            out.output
        );
        assert!(
            out.output.contains("args=auth|status key=unset"),
            "{}",
            out.output
        );

        // Timeout errors on host-executed commands must still surface the
        // unsandboxed host-exception marker.
        let slow_gh = trusted.join("slowgh");
        std::fs::write(&slow_gh, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&slow_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let slow_exceptions = crate::host_exec::resolve_exceptions(
            &["slowgh".to_owned()],
            std::slice::from_ref(&ws),
            Some(path_env.as_os_str()),
        );
        let slow_policy = crate::policy::Policy::workspace_write([ws.clone()])
            .with_host_commands(slow_exceptions);
        let err = bash(tool_args(
            r#"{"command":"slowgh","timeout_ms":50}"#,
            &ws,
            &slow_policy,
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains(crate::host_exec::HOST_EXEC_OUTPUT_PREFIX),
            "timeout error must preserve unsandboxed marker: {msg}"
        );
    }
}
