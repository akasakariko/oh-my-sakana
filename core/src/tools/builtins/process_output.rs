//! Bounded, draining capture for subprocess tools. Keep reading after the cap
//! so a chatty child cannot fill its pipe and stall indefinitely.

use std::future::Future;
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

use crate::constants::tool::CAPTURE_MAX_BYTES;
use crate::error::ToolCancelled;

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
) -> anyhow::Result<(CappedCapture, CappedCapture, i32)>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
    W: Future<Output = std::io::Result<i32>>,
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
        Err(_) => anyhow::bail!(
            "command timed out after {} ms\nstdout:\n{}\nstderr:\n{}",
            timeout.as_millis(),
            out.render("stdout"),
            err.render("stderr"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncWriteExt};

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
        assert!(text.starts_with("command timed out after 150 ms\nstdout:\nx"));
        assert!(text.contains(&format!("[stdout capture capped: kept first {CAPTURE_MAX_BYTES} of {n} bytes, 177 bytes dropped]")));
        assert!(text.ends_with("stderr:\ncompiler diagnostic"));
        assert!(text.len() <= CAPTURE_MAX_BYTES + 256);
        assert!(o.write_all(b"!").await.is_err());
        assert!(e.write_all(b"!").await.is_err());
    }
}
