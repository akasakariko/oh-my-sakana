//! System clipboard transport and screenshot pastes. Terminals such as Warp send an empty bracketed paste
//! when the macOS clipboard holds an image and has no text representation.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Result;
use sakanacode_core::{attachments, protocol::Attachment};

#[cfg(target_os = "macos")]
pub(super) fn read_png() -> Option<Vec<u8>> {
    objc2::rc::autoreleasepool(|_| png_from(&objc2_app_kit::NSPasteboard::generalPasteboard()))
}

#[cfg(target_os = "macos")]
fn png_from(board: &objc2_app_kit::NSPasteboard) -> Option<Vec<u8>> {
    let data = board.dataForType(objc2_foundation::ns_string!("public.png"))?;
    let png = data.to_vec();
    png.starts_with(b"\x89PNG\r\n\x1a\n").then_some(png)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn read_png() -> Option<Vec<u8>> {
    None
}

/// The core imports attachments by path. Stage the draft in private files
/// only at submission, dropping them as soon as the session has its copies.
pub(super) fn keep_images<'a>(
    cwd: &Path,
    session_id: &str,
    images: impl Iterator<Item = &'a [u8]>,
) -> Result<Vec<Attachment>> {
    let mut sources = Vec::new();
    let mut staged = Vec::new();
    for (index, png) in images.enumerate() {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(png)?;
        let mut image = attachments::inspect(file.path())?;
        image.name = format!("screenshot-{}.png", index + 1);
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

fn copy_local(text: &str) -> Result<(), String> {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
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
    };

    let mut failures = Vec::new();
    for (program, args) in candidates {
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
