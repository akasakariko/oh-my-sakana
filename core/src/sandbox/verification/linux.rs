//! For bwrap, only its already-FD-pinned OMS inner bootstrap can report on
//! this private duplex socket. It starts clean, applies Landlock, closes all
//! nonstandard FDs, and calls inner() before executing any project program.
use crate::policy::Policy;
use crate::process_tree::ProcessTree;
use anyhow::{ensure, Context as _, Result};
use std::io::{self, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use tokio::io::AsyncReadExt as _;

const STARTED: u8 = b'S';
const EXITED: u8 = b'X';

pub(in crate::sandbox) fn inner(command: &mut Command) -> io::Result<()> {
    // This capability is not stdout/stderr. It was installed on fd 0 by the
    // host. The duplicate is CLOEXEC, and the actual verifier gets null stdio.
    // It must not be possible for a project process to attach to its verifier
    // supervisor and acquire that descriptor.
    // SAFETY: scalar prctl option only; it removes process inspection authority.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    super::argv::install(command)?;
    let mut child = command.spawn()?;
    control.write_all(&[STARTED])?;
    let code = child
        .wait()?
        .code()
        .ok_or_else(|| io::Error::other("verifier signalled"))?;
    control.write_all(&[EXITED])?;
    control.write_all(&code.to_be_bytes())
}

pub(super) async fn run(policy: &Policy, cwd: &Path, argv: &[&str]) -> Result<i32> {
    let (mut command, wrapped) = super::super::linux::verification_command(policy, cwd, argv[0])?;
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    super::super::detach_from_terminal(&mut command);
    for key in crate::providers::api_key_envs() {
        command.env_remove(key);
    }
    let mut control = if wrapped {
        let (host, bootstrap) = UnixStream::pair()?;
        host.set_nonblocking(true)?;
        command.stdin(Stdio::from(OwnedFd::from(bootstrap)));
        Some(tokio::net::UnixStream::from_std(host)?)
    } else {
        command.stdin(Stdio::null());
        super::argv::install(command.as_std_mut())?;
        None
    };
    let mut child = command.spawn()?;
    drop(command); // Drop the parent copy of the bootstrap socket before requiring EOF.
    let _tree = ProcessTree::of(&child);
    if let Some(stream) = &mut control {
        let (code, launcher) =
            tokio::try_join!(completed(stream), async { Ok(child.wait().await?) })?;
        ensure!(launcher.success(), "verification launcher did not complete");
        return Ok(code);
    }
    // Command::spawn completed the target exec or returned an error. This
    // PID is the verifier itself, never a shell or sandbox wrapper.
    child.wait().await?.code().context("verifier signalled")
}

async fn completed(stream: &mut tokio::net::UnixStream) -> Result<i32> {
    let mut msg = [0; 6];
    stream.read_exact(&mut msg).await?;
    ensure!(
        msg[0] == STARTED && msg[1] == EXITED,
        "no completed verifier receipt"
    );
    let mut tail = [0];
    ensure!(
        stream.read(&mut tail).await? == 0,
        "invalid verifier receipt size"
    );
    Ok(i32::from_be_bytes([msg[2], msg[3], msg[4], msg[5]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    const METHOD: &str = "sandbox::verification::linux::tests::isolated_completion_control";
    const CASE: &str = "OMS_LIBTEST_TYPED_VERIFICATION_CASE";

    #[test]
    #[ignore = "isolated, loopback-only supervisor fixture; never a substitute for native sandbox acceptance"]
    fn isolated_completion_control() {
        let Ok(selected) = std::env::var(CASE) else {
            return;
        };
        match selected.as_str() {
            "failed" => inner(&mut Command::new("/usr/bin/false")).unwrap(),
            "passed" => inner(&mut Command::new("/usr/bin/true")).unwrap(),
            "missing" => assert!(inner(&mut Command::new("/oms249-nonexistent")).is_err()),
            _ => panic!("unknown test case"),
        }
    }

    #[tokio::test]
    async fn private_completion_channel_reports_only_a_started_and_exited_process() {
        for (case, expected) in [("passed", Some(0)), ("failed", Some(1)), ("missing", None)] {
            let (socket, bootstrap) = UnixStream::pair().unwrap();
            socket.set_nonblocking(true).unwrap();
            let mut socket = tokio::net::UnixStream::from_std(socket).unwrap();
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", METHOD, "--ignored", "--nocapture"])
                .env(CASE, case)
                .stdin(Stdio::from(OwnedFd::from(bootstrap)))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let actual =
                tokio::time::timeout(std::time::Duration::from_secs(10), completed(&mut socket))
                    .await
                    .unwrap()
                    .ok();
            assert!(child.wait().await.unwrap().success());
            assert_eq!(actual, expected, "{case}");
        }
    }
}
