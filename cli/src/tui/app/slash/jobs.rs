//! Local, session-only control of active native shell calls.

use super::{App, Request};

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
    pub fn show_shell_jobs(&mut self, jobs: &[sakanacode_core::session::ShellJob]) {
        if jobs.is_empty() {
            self.note("No foreground shell jobs running.".into());
            return;
        }
        self.note("Foreground shell jobs (/jobs stop ID):".into());
        for job in jobs {
            // Reuse the existing, redacted live card preview. Ambiguous or
            // oversized provider ids must never label the wrong command.
            let preview = self
                .op
                .turn()
                .and_then(|t| {
                    let mut hits = t.tools.iter().filter(|tool| {
                        job.call_id.as_deref() == Some(tool.call_id.as_str())
                            && tool.tool == job.shell
                    });
                    let first = hits.next()?;
                    hits.next()
                        .is_none()
                        .then_some(first.preview.as_deref())
                        .flatten()
                })
                .unwrap_or(job.shell);
            let state = if job.stopping { "stopping" } else { "running" };
            let line = format!("#{}  {state} {}s  {preview}", job.id, job.elapsed.as_secs());
            self.note(line);
        }
    }
}
