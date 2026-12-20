//! The private transport for one configured MCP server. The caller pins its
//! executable and literal arguments before reaching here. No terminal, shell,
//! inherited secrets or model-selected executable/arguments.
use std::path::{Component, Path};
use std::pin::Pin;
use std::process::Stdio;

use anyhow::{ensure, Context as _};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::{Child, Command};

use crate::policy::Policy;
use crate::process_tree::ProcessTree;
use crate::sandbox;

pub(super) struct ServerIo {
    pub(super) stdin: Pin<Box<dyn AsyncWrite + Send + Unpin>>,
    pub(super) stdout: Pin<Box<dyn AsyncRead + Send + Unpin>>,
    pub(super) guard: ChildGuard,
}

/// Own the process even if protocol negotiation never completes. Ports and
/// sessions do not hold a process-wide registry of these guards.
pub(super) struct ChildGuard {
    _owner: Owner,
}

enum Owner {
    Native {
        _guard: NativeGuard,
    },
    #[cfg(windows)]
    Mxc {
        _guard: ContainerGuard,
    },
}

struct NativeGuard {
    tree: Option<ProcessTree>,
    child: Option<Child>,
}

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
    // MxcProcess is Send, not Sync. No concurrent operations are needed; the
    // guard's owner releases it (including the container and its children).
    _child: std::sync::Mutex<sandbox::Sandboxed>,
    stderr: tokio::task::JoinHandle<()>,
}

#[cfg(windows)]
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        self.stderr.abort();
    }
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
        if !policy.is_unrestricted() {
            return in_container(program, args, policy, cwd);
        }
    }

    #[cfg(not(windows))]
    let mut cmd = sandbox::stdio_command(policy, cwd, text)
        .map_err(|_| anyhow::anyhow!("stdio server sandbox unavailable"))?;
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = Command::new(program);
        cmd.current_dir(cwd)
            .env_clear()
            .envs(sandbox::mcp_environment()?)
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd
    };
    cmd.args(args);
    native(cmd)
}

fn native(mut cmd: Command) -> anyhow::Result<ServerIo> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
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
                    _child: std::sync::Mutex::new(child),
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
