//! Local, session-only status and control for native shell calls.

use sakanacode_core::session::{ShellJobOutcome, ShellJobsSnapshot};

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
        }
        if !jobs.active.is_empty() {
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
            let state = match (job.started, job.stopping) {
                (false, false) => "starting",
                (false, true) => "stopping before start",
                (true, false) => "running",
                (true, true) => "stopping",
            };
            let line = format!("#{}  {state} {}s  {preview}", job.id, job.elapsed.as_secs());
            self.note(line);
        }
        if !jobs.recent.is_empty() {
            self.note("Recent shell jobs (this session):".into());
        }
        for job in &jobs.recent {
            let status = match job.outcome {
                ShellJobOutcome::Exited(0) => "completed (exit 0)".into(),
                ShellJobOutcome::Exited(code) => format!("failed (exit {code})"),
                ShellJobOutcome::Failed => "failed".into(),
                ShellJobOutcome::TimedOut => "timed out".into(),
                ShellJobOutcome::Cancelled => "cancelled".into(),
            };
            self.note(format!("#{}  {status}  {}", job.id, job.shell));
        }
    }
}
