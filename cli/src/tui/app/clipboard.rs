//! System clipboard transport and screenshot pastes. Terminals such as Warp send an empty bracketed paste
//! when the macOS clipboard holds an image and has no text representation.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Result;
use sakanacode_core::{attachments, protocol::Attachment};

#[cfg(all(not(test), target_os = "macos"))]
pub(super) fn read_png() -> Option<Vec<u8>> {
    objc2::rc::autoreleasepool(|_| png_from(&objc2_app_kit::NSPasteboard::generalPasteboard()))
}

#[cfg(all(not(test), target_os = "macos"))]
fn png_from(board: &objc2_app_kit::NSPasteboard) -> Option<Vec<u8>> {
    let data = board.dataForType(objc2_foundation::ns_string!("public.png"))?;
    let png = data.to_vec();
    png.starts_with(b"\x89PNG\r\n\x1a\n").then_some(png)
}

#[cfg(all(not(test), not(target_os = "macos")))]
pub(super) fn read_png() -> Option<Vec<u8>> {
    None
}

// A test build never opens the system pasteboard. The PTY harness supplies
// its own private slot; ordinary unit tests see an unavailable clipboard.
#[cfg(test)]
pub(super) fn read_png() -> Option<Vec<u8>> {
    #[cfg(all(unix, not(feature = "keychain")))]
    if let Some(slot) = image_pty::CLIPBOARD.get() {
        return std::fs::read(slot).ok();
    }
    None
}

#[cfg(all(test, unix, not(feature = "keychain")))]
mod image_pty {
    use clap::Parser;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    pub(super) static CLIPBOARD: OnceLock<PathBuf> = OnceLock::new();

    // The child runs the ordinary interactive CLI dispatch in a fresh PTY.
    // Only this binary's clipboard transport is replaced.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screenshots_through_fullscreen() {
        if let Some(slot) = std::env::var_os("OMS_FIXTURE_PNG_SLOT") {
            // A caller's similarly named environment variable must never
            // turn a normal test run into a CLI using their home or provider.
            let slot = PathBuf::from(slot);
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            assert_eq!(slot, home.join("clipboard.png"));
            assert_eq!(
                PathBuf::from(std::env::var_os("SAKANA_HOME").unwrap()),
                home.join("cfg")
            );
            assert_eq!(
                std::env::current_dir().unwrap().canonicalize().unwrap(),
                home.join("work").canonicalize().unwrap()
            );
            let proxy = std::env::var("HTTPS_PROXY").unwrap();
            assert!(proxy
                .strip_prefix("http://127.0.0.1:")
                .and_then(|port| port.parse::<u16>().ok())
                .is_some());
            CLIPBOARD.set(slot).unwrap();
            let args = crate::cli::Cli::parse_from(["oms", "--permission-mode", "read-only"]);
            crate::run(args).await.unwrap();
            return;
        }
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/clipboard_images.py");
        let status = std::process::Command::new("python3")
            .args(["-B", "-u"])
            .arg(fixture)
            .arg(std::env::current_exe().unwrap())
            .status()
            .expect("start the isolated screenshot PTY");
        assert!(status.success(), "fullscreen screenshot fixture: {status}");
    }
}

/// The core imports attachments by path. Stage the draft in private files
/// only at submission, dropping them as soon as the session has its copies.
pub(super) fn keep_images<'a>(
    cwd: &Path,
    session_id: &str,
    images: impl Iterator<Item = (usize, &'a [u8])>,
) -> Result<Vec<Attachment>> {
    let mut sources = Vec::new();
    let mut staged = Vec::new();
    for (number, png) in images {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(png)?;
        let mut image = attachments::inspect(file.path())?;
        image.name = format!("screenshot-{number}.png");
        staged.push(image);
        sources.push(file.into_temp_path());
    }
    attachments::keep(cwd, session_id, staged)
}

// OSC 52 is write-only. Successfully emitting it does not confirm receipt.
pub(super) enum Delivery {
    Local,
    Terminal,
}

pub(super) fn copy_text(text: &str) -> Result<Delivery, String> {
    let remote = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|k| std::env::var_os(k).is_some());
    let local_error = if !remote {
        match copy_local(text) {
            Ok(()) => return Ok(Delivery::Local),
            Err(e) => Some(e),
        }
    } else {
        None
    };
    let sequence = format!("\x1b]52;c;{}\x1b\\", BASE64.encode(text));
    crate::tui::terminal::try_emit(&sequence)
        .map(|()| Delivery::Terminal)
        .map_err(|err| match local_error {
            Some(e) => format!("{e}; OSC 52: {err}"),
            None => format!("OSC 52: {err}"),
        })
}

fn candidates() -> &'static [(&'static str, &'static [&'static str])] {
    if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command",
             "$ErrorActionPreference = 'Stop'; [Console]::InputEncoding = [Text.UTF8Encoding]::new($false); Set-Clipboard -Value ([Console]::In.ReadToEnd())"])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    }
}

/// Pick a known display protocol before starting a possibly side-effecting
/// helper. An installed wl-copy alone does not mean this is a Wayland session.
fn auto_candidates(
    wayland: bool,
    x11: bool,
) -> impl Iterator<Item = (&'static str, &'static [&'static str])> {
    candidates()
        .iter()
        .copied()
        .filter(move |(program, _)| match *program {
            "wl-copy" => wayland,
            "xclip" | "xsel" => x11,
            _ => true,
        })
}

fn copy_local(text: &str) -> Result<(), String> {
    let mut failures = Vec::new();
    for (program, args) in candidates() {
        match pipe_to_command(program, args, text) {
            Ok(()) => return Ok(()),
            Err(err) => failures.push(err),
        }
    }
    Err(failures.join("; "))
}

fn pipe_to_command(program: &str, args: &[&str], text: &str) -> Result<(), String> {
    // No pipe on stdout or stderr: xclip and wl-copy leave a process behind
    // that holds the clipboard, and it would keep a pipe open for as long.
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(text.as_bytes()),
        None => Ok(()),
    };
    let status = child.wait().map_err(|e| format!("{program}: {e}"))?;
    if !status.success() {
        return Err(format!("{program} exited with {status}"));
    }
    written.map_err(|e| format!("{program}: {e}"))
}

const AUTO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// A released gesture owns at most one helper. No queued text or retries
/// after spawn: even a failed helper may already have modified the clipboard.
pub(super) struct AutoCopy {
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<anyhow::Result<&'static str>>>,
}

impl AutoCopy {
    pub(super) fn start(text: String) -> Result<Self, &'static str> {
        let remote = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|k| std::env::var_os(k).is_some());
        if !remote {
            let present = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
            let wayland = present("WAYLAND_DISPLAY") || present("WAYLAND_SOCKET");
            let x11 = present("DISPLAY");
            for (program, args) in auto_candidates(wayland, x11) {
                let mut command = tokio::process::Command::new(program);
                command
                    .args(args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                if let Ok(child) = command.spawn() {
                    return Ok(Self::own(child, text));
                }
            }
        }
        // All spawns failed, or no local helper was attempted. Only this
        // pre-spawn path may fall back to OSC 52, serialized with drawing.
        let sequence = format!("\x1b]52;c;{}\x1b\\", BASE64.encode(&text));
        Err(match crate::tui::terminal::try_emit(&sequence) {
            Ok(()) => "Sent to terminal clipboard (OSC 52) ",
            Err(_) => "Clipboard unavailable ",
        })
    }

    fn own(mut child: tokio::process::Child, text: String) -> Self {
        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let completed = tokio::select! {
                biased;
                _ = &mut cancelled => false,
                _ = tokio::time::sleep(AUTO_TIMEOUT) => false,
                ok = async {
                    let Some(mut input) = child.stdin.take() else { return false };
                    let wrote = input.write_all(text.as_bytes()).await.is_ok();
                    drop(input);
                    let result = child.wait().await;
                    wrote && result.is_ok_and(|status| status.success())
                } => ok,
            };
            if completed {
                Ok("Copied ")
            } else {
                // Dropping the write future closes its stdin. Kill and await
                // the exact direct child before acknowledging cancellation.
                if child.try_wait()?.is_none() {
                    let _ = child.start_kill();
                    // Retain ownership even if the OS cannot kill immediately.
                    child.wait().await?;
                }
                Ok("Clipboard unavailable ")
            }
        });
        Self {
            cancel: Some(cancel),
            task: Some(task),
        }
    }

    pub(super) async fn finish(&mut self) -> &'static str {
        let Some(task) = self.task.as_mut() else {
            return "Clipboard unavailable ";
        };
        let result = task.await;
        self.task = None;
        result
            .ok()
            .and_then(Result::ok)
            .unwrap_or("Clipboard unavailable ")
    }

    pub(super) async fn cancel_and_reap(&mut self) -> anyhow::Result<()> {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        // Do not transfer ownership of the screen if reaping cannot be
        // confirmed. Keep the owned handle on timeout.
        let Some(task) = self.task.as_mut() else {
            return Ok(());
        };
        let result = tokio::time::timeout(AUTO_TIMEOUT, task)
            .await
            .map_err(|_| {
                anyhow::anyhow!("Clipboard helper did not stop before terminal handoff")
            })?;
        self.task = None;
        result.map_err(|_| anyhow::anyhow!("Clipboard helper task failed"))??;
        Ok(())
    }
}

impl Drop for AutoCopy {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        // Worker normally reaps before handoff/shutdown. An abnormal drop
        // still cancels it; kill_on_drop covers runtime teardown.
    }
}

#[cfg(all(test, target_os = "linux"))]
mod auto_backend_tests {
    use super::auto_candidates;

    #[test]
    fn auto_copy_selects_display_before_spawn() {
        let programs = |wayland, x11| {
            auto_candidates(wayland, x11)
                .map(|(program, _)| program)
                .collect::<Vec<_>>()
        };
        assert_eq!(programs(false, true), ["xclip", "xsel"]);
        assert_eq!(programs(true, false), ["wl-copy"]);
        assert_eq!(programs(true, true), ["wl-copy", "xclip", "xsel"]);
        assert!(programs(false, false).is_empty());
    }
}
