//! Only a successfully spawned, normally exited program under the current
//! session policy can contribute a status. No shell or log parsing.
use crate::policy::Policy;
use anyhow::{ensure, Context as _, Result};
use std::path::Path;
use std::process::Stdio;
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
mod argv;
#[cfg(target_os = "linux")]
pub(super) mod linux;

pub async fn run<'a, A: Iterator<Item = &'a str>>(
    policy: &Policy,
    cwd: &Path,
    argv: A,
    cancellation: &CancellationToken,
) -> Result<i32> {
    let argv: Vec<_> = argv.collect();
    ensure!(!argv.is_empty(), "empty verifier");
    let run = async {
        if policy.is_unrestricted() {
            // Only when the current live session ALREADY has full access.
            // Never reached from an unsupported or failed restricted backend.
            #[cfg(windows)]
            let program = super::windows::verified_program(argv[0])?;
            #[cfg(windows)]
            let program = program.as_str();
            #[cfg(not(windows))]
            let program = argv[0];
            let mut command = super::command(policy, cwd, program)?;
            command
                .args(&argv[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            #[cfg(unix)]
            argv::install(command.as_std_mut())?;
            let mut child = command.spawn()?;
            let _tree = crate::process_tree::ProcessTree::of(&child);
            return child
                .wait()
                .await?
                .code()
                .context("verifier did not exit normally");
        }
        #[cfg(target_os = "linux")]
        {
            linux::run(policy, cwd, &argv).await
        }
        #[cfg(windows)]
        {
            super::windows::verified_exit(policy, cwd, &argv).await
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            anyhow::bail!("no authenticated verifier process handle on this backend")
        }
    };
    tokio::select! {
        biased;
        () = cancellation.cancelled() => anyhow::bail!("verification cancelled"),
        outcome = tokio::time::timeout(std::time::Duration::from_secs(120),run) => {
            let status: i32 = outcome??;
            ensure!(status >= 0, "no normal verifier exit");
            Ok(status)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn restricted_macos_never_starts_or_records_a_verifier() {
        let work = tempfile::tempdir().unwrap();
        let token = CancellationToken::new();
        for policy in [
            Policy::workspace_write([work.path().to_path_buf()]),
            Policy::read_only([work.path().to_path_buf()]),
        ] {
            assert!(run(
                &policy,
                work.path(),
                ["/usr/bin/touch", "no-side-effect"].into_iter(),
                &token
            )
            .await
            .is_err());
            assert!(!work.path().join("no-side-effect").exists());
        }
    }

    #[tokio::test]
    async fn normal_selected_program_exit_not_launch_failure() {
        let work = tempfile::tempdir().unwrap();
        let work = work.path();
        let name = "./verify";
        let selected = work.join("verify");
        let policy = Policy::full_access(); // explicitly exercising this mode only
        let token = CancellationToken::new();
        assert!(run(&policy, work, [name].into_iter(), &token)
            .await
            .is_err());
        std::fs::write(&selected, [0xfe, 0xff]).unwrap();
        std::fs::set_permissions(&selected, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(run(&policy, work, [name].into_iter(), &token)
            .await
            .is_err());
        std::fs::write(&selected, "#!/bin/sh\nexit 7\n").unwrap();
        assert_eq!(
            run(&policy, work, [name].into_iter(), &token)
                .await
                .unwrap(),
            7
        );
        token.cancel();
        assert!(run(&policy, work, [name].into_iter(), &token)
            .await
            .is_err());
    }
}
