//! The private transport for one configured MCP server. The caller pins its
//! executable and literal arguments before reaching here. No terminal, shell,
//! inherited secrets or model-selected executable/arguments.
use std::path::{Component, Path};
use std::pin::Pin;
#[cfg(not(windows))]
use std::process::Stdio;

use anyhow::{ensure, Context as _};
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(not(windows))]
use tokio::process::{Child, Command};

use crate::policy::Policy;
#[cfg(not(windows))]
use crate::process_tree::ProcessTree;
use crate::sandbox;

#[cfg(target_os = "macos")]
mod darwin_diagnostic;
#[cfg(test)]
mod darwin_exit_reason;
#[cfg(all(test, target_os = "macos"))]
mod darwin_fixture_logs;

pub struct ServerIo {
    pub(crate) stdin: Pin<Box<dyn AsyncWrite + Send + Unpin>>,
    pub(crate) stdout: Pin<Box<dyn AsyncRead + Send + Unpin>>,
    pub(crate) guard: ChildGuard,
}

/// Own the process even if protocol negotiation never completes. Ports and
/// sessions do not hold a process-wide registry of these guards.
pub struct ChildGuard {
    _owner: Owner,
}

enum Owner {
    #[cfg(not(windows))]
    Native { _guard: NativeGuard },
    #[cfg(target_os = "macos")]
    Diagnostic { _guard: darwin_diagnostic::Child },
    #[cfg(windows)]
    Mxc { _guard: ContainerGuard },
}

#[cfg(not(windows))]
struct NativeGuard {
    tree: Option<ProcessTree>,
    child: Option<Child>,
}

#[cfg(not(windows))]
impl Drop for NativeGuard {
    fn drop(&mut self) {
        // Kill the group while the child is ours, before waiting/reaping it.
        drop(self.tree.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = child.wait().await;
                });
            }
            // kill_on_drop also covers runtime shutdown; Tokio reaps orphans.
        }
    }
}

#[cfg(windows)]
struct ContainerGuard {
    // All process owners are kept private behind the live client's guard.
    _child: sandbox::Sandboxed,
    stderr: tokio::task::JoinHandle<()>,
}

#[cfg(windows)]
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        self.stderr.abort();
    }
}

/// Automatic diagnostics use a narrower host allowlist than interactive MCP.
pub fn diagnostic_io_for(
    program: &Path,
    args: &[String],
    root: &Path,
    assets: sandbox::DiagnosticAssets<'_>,
    progress: &dyn Fn() -> anyhow::Result<()>,
    authorize: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<ServerIo> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let plan = sandbox::diagnostic_command_for(
            root,
            program,
            assets,
            &sandbox::PlanAudit::checking(progress),
        )?;
        launch_diagnostic_checked(plan, args, authorize)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (program, args, root, assets, progress, authorize);
        anyhow::bail!("no workspace-only diagnostics sandbox available")
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn launch_diagnostic(
    plan: sandbox::DiagnosticCommand,
    args: &[String],
) -> anyhow::Result<ServerIo> {
    launch_diagnostic_checked(plan, args, &|| Ok(()))
}
#[cfg(target_os = "linux")]
fn launch_diagnostic_checked(
    mut plan: sandbox::DiagnosticCommand,
    args: &[String],
    authorize: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<ServerIo> {
    plan.args(args);
    native_checked(plan, authorize)
}
#[cfg(target_os = "macos")]
fn launch_diagnostic_checked(
    plan: sandbox::DiagnosticCommand,
    args: &[String],
    authorize: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<ServerIo> {
    darwin_diagnostic::launch(&plan, args, authorize)
}
/// A policy combination we cannot implement with session-owned stdio.
///
/// Windows' native shell attaches a job after spawn and cannot prove ownership
/// at launch. MXC supplies that ownership, but runs a restricted process.
pub(super) fn policy_unavailable(policy: &Policy) -> Option<&'static str> {
    (cfg!(windows) && policy.is_unrestricted())
        .then_some("local stdio is unavailable in Windows Full Access mode")
}

pub(super) fn spawn_io(
    program: &Path,
    args: &[String],
    policy: &Policy,
    cwd: &Path,
) -> anyhow::Result<ServerIo> {
    let text = program.to_str().context("invalid stdio executable")?;
    ensure!(
        program.is_absolute()
            && cwd.is_absolute()
            && !program.components().any(|c| c == Component::ParentDir)
            && text.len() <= 4096
            && !text.chars().any(char::is_control),
        "expected a configured absolute stdio executable"
    );
    ensure!(
        args.len() <= 64
            && args
                .iter()
                .all(|arg| arg.len() <= 4096 && !arg.contains('\0')),
        "invalid stdio arguments"
    );
    if let Some(reason) = policy_unavailable(policy) {
        anyhow::bail!(reason);
    }

    #[cfg(windows)]
    {
        // A native local drive executable only. In particular .bat/.cmd are
        // not parsed by a command interpreter and UNC paths aren't contacted.
        use std::path::Prefix;
        ensure!(
            matches!(program.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
                && program
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
            "expected a local Windows executable"
        );
        in_container(program, args, policy, cwd)
    }

    #[cfg(not(windows))]
    {
        let mut cmd = sandbox::stdio_command(policy, cwd, text)
            .map_err(|_| anyhow::anyhow!("stdio server sandbox unavailable"))?;
        cmd.args(args);
        native(cmd)
    }
}

#[cfg(not(windows))]
fn native(cmd: Command) -> anyhow::Result<ServerIo> {
    native_checked(cmd, &|| Ok(()))
}
#[cfg(not(windows))]
fn native_checked(
    mut cmd: Command,
    authorize: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<ServerIo> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    authorize()?;
    let mut child = cmd
        .spawn()
        .map_err(|_| anyhow::anyhow!("could not start stdio server"))?;
    let tree = ProcessTree::of(&child);
    let input = child.stdin.take();
    let output = child.stdout.take();
    let guard = ChildGuard {
        _owner: Owner::Native {
            _guard: NativeGuard {
                tree: Some(tree),
                child: Some(child),
            },
        },
    };
    Ok(ServerIo {
        stdin: Box::pin(input.context("stdio server input unavailable")?),
        stdout: Box::pin(output.context("stdio server output unavailable")?),
        guard,
    })
}

#[cfg(windows)]
fn in_container(
    program: &Path,
    args: &[String],
    policy: &Policy,
    cwd: &Path,
) -> anyhow::Result<ServerIo> {
    let (mut child, input) = sandbox::mcp_stdio(policy, cwd, program, args)
        .map_err(|_| anyhow::anyhow!("stdio server sandbox unavailable"))?;
    let output = child
        .take_stdout()
        .context("stdio server output unavailable")?;
    let mut errors = child
        .take_stderr()
        .context("stdio server stderr unavailable")?;
    // Drain diagnostics to a sink, never the terminal, model, logs, or history.
    let stderr = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut errors, &mut tokio::io::sink()).await;
    });
    Ok(ServerIo {
        stdin: Box::pin(input),
        stdout: Box::pin(output),
        guard: ChildGuard {
            _owner: Owner::Mxc {
                _guard: ContainerGuard {
                    _child: child,
                    stderr,
                },
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_program_is_not_searched_on_path() {
        let cwd = std::env::current_dir().unwrap();
        assert!(spawn_io(
            Path::new("unconfigured-helper"),
            &[],
            &Policy::strict(),
            &cwd
        )
        .is_err());
    }

    #[test]
    fn unrestricted_stdio_requires_platform_owned_processes() {
        let policy = Policy::full_access();
        let reason = "local stdio is unavailable in Windows Full Access mode";
        assert_eq!(policy_unavailable(&policy), cfg!(windows).then_some(reason));
        assert_eq!(policy_unavailable(&Policy::strict()), None);
        if cfg!(windows) {
            // A plain local path tests refusal before starting any process.
            // Keep this branch type-checked by every target's test build.
            let cwd = tempfile::tempdir().unwrap();
            let program = cwd.path().join("fixture.exe");
            let Err(error) = spawn_io(&program, &[], &policy, cwd.path()) else {
                panic!("unexpected unmanaged stdio server in Windows Full Access");
            };
            assert_eq!(error.to_string(), reason);
        }
        assert_eq!(policy_unavailable(&policy.allow_network(false)), None);
    }

    // A developer container may lack a trusted host runtime or user namespace.
    // CI bypasses this developer-only probe: admitted platforms must always
    // demonstrate both protocol replies and the sentinel reaching EOF.
    #[cfg(target_os = "linux")]
    async fn developer_diagnostic_available(root: &Path, cat: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let mut plan = match sandbox::diagnostic_command(root, cat) {
            Ok(plan) => plan,
            Err(error)
                if !sandbox::diagnostic_backend_present()
                    && error.to_string() == "untrusted diagnostic launcher" =>
            {
                return false
            }
            Err(error)
                if std::fs::metadata("/usr/lib").is_ok_and(|m| m.uid() != 0)
                    && error
                        .chain()
                        .any(|cause| cause.to_string() == "untrusted installed runtime") =>
            {
                return false
            }
            Err(error) => panic!("diagnostic fixture: {error:#}"),
        };
        let probe = plan.output().await;
        if probe
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return false;
        }
        let result = probe.unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        if !result.status.success()
            && [
                "No permissions to create",
                "Creating new namespace failed",
                "Failed to create NETLINK_ROUTE socket: Operation not permitted",
            ]
            .iter()
            .any(|expected| error.contains(expected))
        {
            return false;
        }
        assert!(result.status.success(), "{error}");
        true
    }

    #[cfg(target_os = "macos")]
    async fn explain_cat_failure(root: &Path, cat: &Path, original: &ChildGuard) -> String {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let status = |guard: &ChildGuard| match &guard._owner {
            Owner::Diagnostic { _guard } => _guard.fixture_status(),
            Owner::Native { .. } => "not a diagnostic child".to_owned(),
        };
        let pid = |guard: &ChildGuard| match &guard._owner {
            Owner::Diagnostic { _guard } => _guard.fixture_pid(),
            Owner::Native { .. } => 0,
        };
        let original_status = status(original);
        // Required acceptance always uses the production /dev/null sink.
        // Only after failure run this identical, harmless executable again
        // with a bounded stderr capture to explain a failed native runner.
        let reproduced = sandbox::diagnostic_command(root, cat).and_then(|plan| {
            let (io, stderr) = darwin_diagnostic::launch_cat_fixture(&plan)?;
            Ok((io, stderr, plan.profile))
        });
        let Ok((repro, stderr, profile)) = reproduced else {
            let logs = darwin_fixture_logs::denied_operations(&[pid(original)], cat).await;
            return format!("original status {original_status}; reproducer unavailable; {logs}");
        };
        let ServerIo {
            mut stdin,
            mut stdout,
            guard,
        } = repro;
        let reply = tokio::time::timeout(Duration::from_secs(1), async {
            stdin.write_all(b"A").await?;
            stdin.flush().await?;
            stdout.read_u8().await
        })
        .await;
        let mut bytes = Vec::new();
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            stderr.take(4096).read_to_end(&mut bytes),
        )
        .await;
        let repro_status = status(&guard);
        // Both pids remain owned/unreaped until this query finishes.
        let logs = darwin_fixture_logs::denied_operations(&[pid(original), pid(&guard)], cat).await;
        let controls = darwin_fixture_logs::controls(cat, &profile).await;
        let reply = match reply {
            Ok(Ok(b'A')) => "pass",
            Ok(Ok(_)) => "unexpected-byte",
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => "eof",
            Ok(Err(_)) => "io-error",
            Err(_) => "timeout",
        };
        let stderr = if bytes.is_empty() {
            "empty"
        } else {
            "nonempty-withheld"
        };
        format!("original status {original_status}; cat reproducer reply {reply}; status {repro_status}; bounded stderr: {stderr}; {logs}; {controls}")
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn automatic_diagnostic_closes_ambient_fd_but_keeps_protocol_pipes() {
        use std::io;
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // An inheritable synthetic pipe must not affect concurrent tests or
        // the children they spawn. A one-test process owns the entire fixture.
        const WORKER: &str = "OMS_TEST_DIAGNOSTIC_PIPE_WORKER";
        const TEST: &str =
            "mcp::stdio::tests::automatic_diagnostic_closes_ambient_fd_but_keeps_protocol_pipes";
        if std::env::var_os(WORKER).is_none() {
            let r = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(WORKER, "1")
                .output()
                .unwrap();
            assert!(
                r.status.success() && String::from_utf8_lossy(&r.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&r.stderr)
            );
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let parent = ws.path().canonicalize().unwrap();
        let root = parent.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let cat = sandbox::diagnostic_cat_fixture(&parent);
        #[cfg(target_os = "linux")]
        if std::env::var_os("CI").is_none() && !developer_diagnostic_available(&root, &cat).await {
            return;
        }

        let plan = sandbox::diagnostic_command(&root, &cat).unwrap();
        // Allocate *after* command preparation, to catch a parent-time list.
        let (read, write) = io::pipe().unwrap();
        let mut sentinel = tokio::net::unix::pipe::Receiver::from_owned_fd(read.into()).unwrap();
        // SAFETY: duplicate only this synthetic pipe writer to an unoccupied
        // descriptor. F_DUPFD deliberately clears FD_CLOEXEC on the copy.
        let fd = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_DUPFD, 64) };
        assert!(fd >= 64);
        let writer = unsafe { OwnedFd::from_raw_fd(fd) };
        drop(write);
        let ServerIo {
            mut stdin,
            mut stdout,
            guard,
        } = launch_diagnostic(plan, &[]).unwrap();
        drop(writer);

        tokio::time::timeout(Duration::from_secs(10), async {
            stdin.write_all(b"A").await.unwrap();
            stdin.flush().await.unwrap();
            let first = stdout.read_u8().await;
            #[cfg(target_os = "macos")]
            if first.is_err() {
                panic!(
                    "cat fixture first reply failed; {}",
                    explain_cat_failure(&root, &cat, &guard).await
                );
            }
            assert_eq!(first.unwrap(), b'A');
            // EOF while cat is provably alive means no copy of the extra fd
            // survived. The second reply proves this wasn't process exit.
            assert_eq!(sentinel.read(&mut [0]).await.unwrap(), 0);
            stdin.write_all(b"B").await.unwrap();
            stdin.flush().await.unwrap();
            assert_eq!(stdout.read_u8().await.unwrap(), b'B');
            drop(guard);
            assert_eq!(stdout.read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .expect("diagnostic guard or descriptor ownership");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn protocol_pipes_round_trip_and_close_with_the_guard() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let ws = tempfile::tempdir().unwrap();
        for policy in [
            Policy::full_access(),
            Policy::read_only([ws.path().to_owned()]),
        ] {
            let server = spawn_io(Path::new("/bin/cat"), &[], &policy, ws.path());
            if sandbox::warning(&policy).is_some() {
                assert!(server.is_err(), "no unconfined fallback");
                continue;
            }
            let ServerIo {
                mut stdin,
                mut stdout,
                guard,
            } = server.unwrap();
            let marker = b"local-stdio-fixture\n";
            stdin.write_all(marker).await.unwrap();
            stdin.flush().await.unwrap();
            let mut reply = [0; 20];
            tokio::time::timeout(Duration::from_secs(10), stdout.read_exact(&mut reply))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&reply, marker);
            // Keep stdin open: EOF on stdout proves the guard stopped the peer,
            // not that the test happened to shut down its pipe.
            drop(guard);
            let mut byte = [0; 1];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), stdout.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
            drop(stdin);
        }
    }
}
