//! A missing install is actionable only if this host can actually run the
//! same restricted transport. This fixed empty-argument utility gets no
//! project source, user input, environment, installation or shell authority.
use super::Admission;
use anyhow::Result;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Semaphore;

#[cfg(target_os = "linux")]
mod linux_cat;

#[derive(Default)]
pub(super) struct Probe {
    #[cfg(test)]
    fixture: std::sync::Mutex<Option<Box<dyn Fn() -> bool + Send + Sync>>>,
}

impl Probe {
    #[cfg(test)]
    pub(super) fn seed(&self, yes: bool) {
        self.seed_with(move || yes);
    }
    #[cfg(test)]
    pub(super) fn seed_with(&self, check: impl Fn() -> bool + Send + Sync + 'static) {
        *self.fixture.lock().unwrap() = Some(Box::new(check));
    }

    /// Never reuse success from another committed write. A package inode can
    /// stay identical while a kernel or loader ceases to permit this sandbox.
    pub(super) async fn usable(
        &self,
        root: &Arc<Path>,
        slot: &Arc<Semaphore>,
        guard: &Admission,
    ) -> Result<bool> {
        guard.check().await?;
        #[cfg(test)]
        if let Some(check) = self.fixture.lock().unwrap().as_ref() {
            return Ok(check());
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let Ok(permit) = Arc::clone(slot).try_acquire_owned() else {
                return Ok(false);
            };
            let mut sample = guard.clone();
            sample.end = sample
                .end
                .min(tokio::time::Instant::now() + std::time::Duration::from_millis(950));
            let result =
                tokio::time::timeout_at(sample.end, native::run(Arc::clone(root), permit, sample))
                    .await;
            guard.check().await?;
            Ok(matches!(result, Ok(Ok(()))))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (root, slot);
            Ok(false)
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native {
    use super::*;
    use crate::sandbox::{DiagnosticAssets, DiagnosticManifest, DiagnosticProfile};
    use anyhow::{ensure, Context as _};
    #[cfg(target_os = "linux")]
    const CAT: &str = "/usr/bin/cat";
    #[cfg(target_os = "macos")]
    const CAT: &str = "/bin/cat";

    pub(super) async fn run(
        root: Arc<Path>,
        permit: tokio::sync::OwnedSemaphorePermit,
        guard: Admission,
    ) -> Result<()> {
        let token = guard.clone();
        let (io, _permit) = tokio::task::spawn_blocking(move || {
            token.check_now()?;
            // Do not accept a project-selected binary, even a syntactically
            // valid pin. This is always the literal, installed OS utility.
            let trusted = |path: &Path| {
                super::super::trusted_installed(path).as_deref() == Some(path)
                    && super::super::eligible_program(path, &root, true)
            };
            #[cfg(target_os = "linux")]
            let path =
                super::linux_cat::select(Path::new("/usr/bin/gnucat"), Path::new(CAT), trusted)?;
            #[cfg(target_os = "macos")]
            let path = {
                let path = Path::new(CAT);
                ensure!(trusted(path), "untrusted sandbox capability utility");
                path
            };
            let assets = DiagnosticAssets {
                profile: DiagnosticProfile::Minimal,
                files: &[],
                env: &[],
                clang_resource_dir: None,
                cpp_includes: &[],
            };
            let progress = || token.progress();
            let evidence = DiagnosticManifest::capture(&progress, |audit| {
                drop(crate::sandbox::diagnostic_command_for(
                    &root, path, assets, audit,
                )?);
                Ok(())
            })?;
            let io =
                crate::mcp::stdio::diagnostic_io_for(path, &[], &root, assets, &progress, &|| {
                    ensure!(
                        evidence.current(&progress),
                        "sandbox capability resources changed"
                    );
                    #[cfg(target_os = "linux")]
                    ensure!(trusted(path), "sandbox capability utility changed");
                    token.check_now()
                })?;
            Ok::<_, anyhow::Error>((io, permit))
        })
        .await
        .context("sandbox capability planner")??;
        guard.check().await?;
        // Keep the OS-owned process guard through the final EOF. Cancellation,
        // timeouts and malformed output drop it without accepting a proof.
        let crate::mcp::stdio::ServerIo {
            stdin,
            stdout,
            guard: child,
        } = io;
        exchange(stdin, stdout).await?;
        drop(child);
        guard.check().await?;
        Ok(())
    }
    /// Only these literal bytes can ever enter this process. A child which
    /// merely exits, produces trailing data, or retains a pipe is not evidence.
    async fn exchange(
        mut write: impl tokio::io::AsyncWrite + Unpin,
        mut read: impl tokio::io::AsyncRead + Unpin,
    ) -> Result<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        const PROOF: &[u8; 8] = b"OMS-LSP\n";
        write.write_all(PROOF).await?;
        write.shutdown().await?;
        drop(write);
        let mut bytes = [0u8; 8];
        read.read_exact(&mut bytes).await?;
        ensure!(
            &bytes == PROOF && read.read(&mut bytes[..1]).await? == 0,
            "unverified diagnostic sandbox"
        );
        Ok(())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        #[tokio::test]
        async fn capability_requires_exact_public_challenge_and_eof() {
            for (returned, yes) in [
                (&b"OMS-LSP\n"[..], true),
                (&b""[..], false),
                (&b"OMS-X"[..], false),
                (&b"OMS-LSP\nx"[..], false),
            ] {
                let (client, server) = tokio::io::duplex(32);
                let (rx, tx) = tokio::io::split(client);
                let (mut peer_in, mut peer_out) = tokio::io::split(server);
                let peer = async {
                    let mut challenge = Vec::new();
                    peer_in.read_to_end(&mut challenge).await.unwrap();
                    assert_eq!(challenge, b"OMS-LSP\n");
                    peer_out.write_all(returned).await.unwrap();
                    peer_out.shutdown().await.unwrap();
                };
                let (result, ()) = tokio::join!(exchange(tx, rx), peer);
                assert_eq!(result.is_ok(), yes);
            }
        }
    }
}
