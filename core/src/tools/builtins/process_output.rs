//! Bounded, draining capture for subprocess tools. Keep reading after the cap
//! so a chatty child cannot fill its pipe and stall indefinitely.

use std::future::Future;
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

use crate::constants::tool::CAPTURE_MAX_BYTES;
use crate::error::ToolCancelled;
use crate::tools::tooldefs::ToolOutput;

#[derive(Debug, Default)]
pub(super) struct CappedCapture {
    kept: Vec<u8>,
    total: u64,
}

impl CappedCapture {
    pub(super) fn render(&self, name: &str) -> String {
        let text = String::from_utf8_lossy(&self.kept);
        let dropped = self.total - self.kept.len() as u64;
        if dropped == 0 {
            text.into_owned()
        } else {
            format!(
                "{text}\n[{name} capture capped: kept first {} of {} bytes, {dropped} bytes dropped]\n",
                self.kept.len(),
                self.total,
            )
        }
    }

    async fn drain<R: AsyncRead + Unpin>(&mut self, stream: Option<R>) -> std::io::Result<()> {
        let Some(mut stream) = stream else {
            return Ok(());
        };
        let mut chunk = vec![0u8; 8192];
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            self.total += n as u64;
            let room = CAPTURE_MAX_BYTES.saturating_sub(self.kept.len());
            self.kept.extend_from_slice(&chunk[..n.min(room)]);
        }
    }
}

/// Keeps the OS exit result distinct from the legacy result's sentinel.
#[derive(Debug)]
pub struct NativeShellOutput {
    pub(crate) code: Option<i32>,
    pub(crate) tool: ToolOutput,
}

impl NativeShellOutput {
    pub(super) fn from_capture_with_notice(
        code: Option<i32>,
        elapsed: Duration,
        stdout: CappedCapture,
        stderr: CappedCapture,
        notice: Option<&str>,
    ) -> Self {
        // Preserve the result shape and transcript header used by both shells.
        // An optional leading notice (such as a host-execution marker) sits
        // above `exit code` so both the transcript and tool view show it.
        let wire_code = code.unwrap_or(-1);
        let prefix = notice.map_or_else(String::new, |line| format!("{line}\n"));
        Self {
            code,
            tool: ToolOutput {
                output: format!(
                    "{prefix}exit code {wire_code}\nelapsed {:.1}s\n{}{}",
                    elapsed.as_secs_f64(),
                    stdout.render("stdout"),
                    stderr.render("stderr"),
                ),
                exit_code: Some(wire_code),
                used: Vec::new(),
                images: Vec::new(),
            },
        }
    }
}

/// A timeout stays structured until the session knows the active model's
/// result limit: clipping one concatenated blob can hide an entire stream.
#[derive(Debug)]
pub struct CommandTimeout {
    timeout: Duration,
    out: CappedCapture,
    err: CappedCapture,
}

impl CommandTimeout {
    #[cfg(test)]
    pub(crate) fn for_test(timeout: Duration) -> Self {
        Self {
            timeout,
            out: CappedCapture::default(),
            err: CappedCapture::default(),
        }
    }

    /// Account for capture loss before either preview, then spend the remaining
    /// UTF-8 byte budget fairly. A short stream leaves its unused share to the other.
    pub(crate) fn render(&self, prefix: &str, limit: usize) -> (String, bool) {
        let mut message = format!(
            "{prefix}command timed out after {} ms",
            self.timeout.as_millis()
        );
        let summary = |name, capture: &CappedCapture| {
            let kept = capture.kept.len();
            let dropped = capture.total - kept as u64;
            format!(
                "\n{name}: captured {kept} of {} bytes ({dropped} bytes dropped)",
                capture.total
            )
        };
        message.push_str(&summary("stdout", &self.out));
        message.push_str(&summary("stderr", &self.err));
        let stdout = String::from_utf8_lossy(&self.out.kept);
        let stderr = String::from_utf8_lossy(&self.err.kept);
        const OUT: &str = "\nstdout:\n";
        const ERR: &str = "\nstderr:\n";
        let needed = message.len() + OUT.len() + ERR.len() + stdout.len() + stderr.len();
        let clipped = needed > limit;
        if clipped {
            message.push_str("\nOutput previews shortened to fit the result limit.");
        }
        let room = limit.saturating_sub(message.len() + OUT.len() + ERR.len());
        let out_bytes = stdout
            .len()
            .min((room / 2).max(room.saturating_sub(stderr.len())));
        let err_bytes = stderr.len().min(room - out_bytes);
        message.push_str(OUT);
        message.push_str(&stdout[..stdout.floor_char_boundary(out_bytes)]);
        message.push_str(ERR);
        message.push_str(&stderr[..stderr.floor_char_boundary(err_bytes)]);
        // A caller may configure a window smaller than even the labels.
        message.truncate(message.floor_char_boundary(limit.min(message.len())));
        (message, clipped)
    }
}

impl std::fmt::Display for CommandTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render("", usize::MAX).0)
    }
}

impl std::error::Error for CommandTimeout {}

/// Keep the two captures outside the deadline future. Dropping that future
/// closes both readers (no detached tasks) but does not discard bytes read.
///
/// The caller owns the child and its process-tree/sandbox guard: on timeout,
/// cancellation or I/O error it must drop them, not release the guard.
pub(super) async fn collect<O, E, W>(
    stdout: Option<O>,
    stderr: Option<E>,
    wait: W,
    cancel: &CancellationToken,
    timeout: Duration,
) -> anyhow::Result<(CappedCapture, CappedCapture, Option<i32>)>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
    W: Future<Output = std::io::Result<Option<i32>>>,
{
    let mut out = CappedCapture::default();
    let mut err = CappedCapture::default();
    let result = {
        let read = async {
            let (o, e) = tokio::join!(out.drain(stdout), err.drain(stderr));
            o.context("read stdout")?;
            e.context("read stderr")
        };
        let wait = async { wait.await.context("wait for command") };
        // On Unix the process-group leader stays unreaped while a descendant
        // can still hold a pipe. MXC's wait, conversely, must run alongside
        // pipe reads so it can close descendant handles after the script exits.
        #[cfg(not(windows))]
        let run = async {
            read.await?;
            wait.await
        };
        #[cfg(windows)]
        let run = async {
            let ((), code) = tokio::try_join!(read, wait)?;
            anyhow::Ok(code)
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => anyhow::bail!(ToolCancelled("cancelled")),
            r = tokio::time::timeout(timeout, run) => r,
        }
    };
    match result {
        Ok(code) => Ok((out, err, code?)),
        Err(_) => Err(CommandTimeout { timeout, out, err }.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncWriteExt};

    #[test]
    fn real_negative_exit_and_unavailable_code_keep_distinct_provenance() {
        for code in [Some(-1), None] {
            let result = NativeShellOutput::from_capture_with_notice(
                code,
                Duration::ZERO,
                CappedCapture::default(),
                CappedCapture::default(),
                None,
            );
            assert_eq!(result.code, code);
            assert_eq!(result.tool.exit_code, Some(-1));
            assert!(result.tool.output.starts_with("exit code -1\n"));
        }
    }

    #[test]
    fn timeout_preview_uses_the_spare_share_and_respects_utf8_byte_limits() {
        let timeout = CommandTimeout {
            timeout: Duration::from_secs(1),
            out: CappedCapture {
                kept: vec![0xff; 1024],
                total: 1024,
            },
            err: CappedCapture {
                kept: b"compiler warning".to_vec(),
                total: 16,
            },
        };
        for limit in 0..512 {
            let (text, clipped) = timeout.render("error: ", limit);
            assert!(clipped && text.len() <= limit);
        }
        let (text, _) = timeout.render("error: ", 512);
        assert!(text.len() >= 510); // Unused bytes are just UTF-8 boundary rounding.
        assert!(text.ends_with("stderr:\ncompiler warning"));
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_keeps_each_bounded_stream_and_closes_readers() {
        let n = CAPTURE_MAX_BYTES + 177;
        let (mut o, stdout) = duplex(n);
        let (mut e, stderr) = duplex(64);
        o.write_all(&vec![b'x'; n]).await.unwrap();
        e.write_all(b"compiler diagnostic").await.unwrap();
        // Both writers remain open, mimicking a stalled command after output.
        let error = collect(
            Some(stdout),
            Some(stderr),
            std::future::pending(),
            &CancellationToken::new(),
            Duration::from_millis(150),
        )
        .await
        .unwrap_err();
        let text = error.to_string();
        assert!(text.starts_with("command timed out after 150 ms"));
        assert!(text.contains(&format!(
            "stdout: captured {CAPTURE_MAX_BYTES} of {n} bytes (177 bytes dropped)"
        )));
        assert!(text.ends_with("stderr:\ncompiler diagnostic"));
        assert!(text.len() <= CAPTURE_MAX_BYTES + 256);
        assert!(o.write_all(b"!").await.is_err());
        assert!(e.write_all(b"!").await.is_err());
    }
}
