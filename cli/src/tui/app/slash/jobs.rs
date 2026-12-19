//! Local, session-only status and control for native shell calls.

use sakanacode_core::session::{ShellJobOutcome, ShellJobProcess, ShellJobsSnapshot};

use super::{App, Request};
use crate::tui::app::op::Operation;

pub(super) fn run(app: &mut App, args: &str) {
    let mut words = args.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (None, None, None) => app.request = Some(Request::ShellJobs(None)),
        (Some("stop"), Some(id), None) => {
            let number = id.strip_prefix('#').unwrap_or(id);
            if let Some(id) = number
                .parse::<u64>()
                .ok()
                .filter(|&n| n != 0 && number.bytes().all(|c| c.is_ascii_digit()))
            {
                app.request = Some(Request::ShellJobs(Some(id)));
            } else {
                app.note("Usage: /jobs or /jobs stop ID".into());
            }
        }
        _ => app.note("Usage: /jobs or /jobs stop ID".into()),
    }
}

impl App {
    pub fn show_shell_jobs(&mut self, jobs: &ShellJobsSnapshot) {
        if jobs.active.is_empty() {
            self.note("No foreground shell jobs running.".into());
        } else {
            self.note("Foreground shell jobs (/jobs stop ID):".into());
        }
        for job in &jobs.active {
            // Reuse the existing redacted preview for this exact native call.
            // An event not yet received means no preview, never a best guess.
            let preview = match &self.op {
                Operation::Turn(t) => t
                    .tools
                    .iter()
                    .find(|tool| tool.shell_job_id == Some(job.id)),
                _ => None,
            }
            .and_then(|tool| tool.preview.as_deref())
            .unwrap_or(job.shell);
            let state = match (job.process, job.stopping) {
                (None, false) => "starting",
                (None, true) => "stopping before start",
                (Some(ShellJobProcess::Launcher), false) => "launcher active (shell unconfirmed)",
                (Some(ShellJobProcess::Launcher), true) => "stopping launcher (shell unconfirmed)",
                (Some(ShellJobProcess::Shell), false) => "running",
                (Some(ShellJobProcess::Shell), true) => "stopping",
            };
            let line = format!("#{}  {state} {}s  {preview}", job.id, job.elapsed.as_secs());
            self.note(line);
        }
        if !jobs.recent.is_empty() {
            self.note("Recent shell jobs (this session):".into());
        }
        for job in &jobs.recent {
            let mut status = match job.outcome {
                ShellJobOutcome::Exited(code) if job.process == ShellJobProcess::Launcher => {
                    format!("launcher exit {code}")
                }
                ShellJobOutcome::Exited(0) => "completed (exit 0)".into(),
                ShellJobOutcome::Exited(code) => format!("failed (exit {code})"),
                ShellJobOutcome::Failed => "failed".into(),
                ShellJobOutcome::TimedOut => "timed out".into(),
                ShellJobOutcome::Cancelled => "cancelled".into(),
            };
            if job.process == ShellJobProcess::Launcher {
                status.push_str(" (shell unconfirmed)");
            }
            self.note(format!("#{}  {status}  {}", job.id, job.shell));
        }
    }
}
