//! Local, session-only control of active native shell calls.

use super::{App, Request};
use crate::tui::app::op::Operation;

pub(super) fn run(app: &mut App, args: &str) {
    let mut words = args.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (None, None, None) => app.request = Some(Request::ShellJobs(None)),
        (Some(action @ ("stop" | "status")), Some(id), None) => {
            let number = id.strip_prefix('#').unwrap_or(id);
            if let Some(id) = number
                .parse::<u64>()
                .ok()
                .filter(|&n| n != 0 && number.bytes().all(|c| c.is_ascii_digit()))
            {
                app.request = Some(if action == "stop" {
                    Request::ShellJobs(Some(id))
                } else {
                    Request::ShellJobStatus(id)
                });
            } else {
                app.note("Usage: /jobs, /jobs status ID, or /jobs stop ID".into());
            }
        }
        _ => app.note("Usage: /jobs, /jobs status ID, or /jobs stop ID".into()),
    }
}

impl App {
    pub fn show_shell_job_status(
        &mut self,
        id: u64,
        status: Option<sakanacode_core::session::ShellJobStatus>,
    ) {
        use sakanacode_core::session::ShellJobStatus as Status;
        let state = match status {
            Some(Status::Running) => "running",
            Some(Status::Stopping) => "stopping",
            Some(Status::Exited(code)) => {
                self.note(format!("Shell job #{id}: exited with code {code}."));
                return;
            }
            Some(Status::Finished) => "finished without an exit code",
            Some(Status::Failed) => "failed",
            Some(Status::Cancelled) => "cancelled",
            Some(Status::TimedOut) => "timed out",
            None => {
                self.note(format!(
                    "No known status for shell job #{id} in this session."
                ));
                return;
            }
        };
        self.note(format!("Shell job #{id}: {state}."));
    }

    pub fn show_shell_jobs(&mut self, jobs: &[sakanacode_core::session::ShellJob]) {
        if jobs.is_empty() {
            self.note("No foreground shell jobs running.".into());
            return;
        }
        self.note("Foreground shell jobs (/jobs stop ID):".into());
        for job in jobs {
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
            let state = if job.stopping { "stopping" } else { "running" };
            let line = format!("#{}  {state} {}s  {preview}", job.id, job.elapsed.as_secs());
            self.note(line);
        }
    }
}
