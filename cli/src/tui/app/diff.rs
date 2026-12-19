//! A local, disposable panel: nothing is appended to the model conversation,
//! composer, trace or session history.
mod snapshot;

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crossterm::event::KeyCode;
use ratatui::text::{Line, Span};

use super::super::ui;
use snapshot::{Change, Report};

pub(super) struct Viewer {
    job: Option<Receiver<Result<Report, String>>>,
    report: Report,
    note: String,
    file: usize,
    line: Option<usize>,
}

impl Viewer {
    pub fn open(root: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        // A user can reopen the panel rapidly; never pile up parallel scans.
        static RUNNING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let spawned = std::thread::Builder::new()
            .name("oms-working-tree".into())
            .spawn(move || {
                let result = match RUNNING.try_lock() {
                    Ok(_guard) => snapshot::read(&root),
                    Err(_) => Err("A scan is still finishing. Reopen /diff in a moment.".into()),
                };
                let _ = tx.send(result);
            });
        let note = if spawned.is_ok() {
            "Reading changes…"
        } else {
            "Cannot start the local scan."
        }
        .into();
        Self {
            job: spawned.ok().map(|_| rx),
            report: Report::default(),
            note,
            file: 0,
            line: None,
        }
    }

    pub const fn is_loading(&self) -> bool {
        self.job.is_some()
    }

    pub fn poll(&mut self) {
        let Some(rx) = &self.job else { return };
        match rx.try_recv() {
            Ok(Ok(report)) => {
                self.report = report;
                self.note = if !self.report.changes.is_empty() {
                    String::new()
                } else if self.report.partial {
                    "No changes confirmed; scan is incomplete.".into()
                } else {
                    "No changes in reviewed files.".into()
                };
            }
            Ok(Err(why)) => self.note = why,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.note = "Could not read the working tree.".into()
            }
        }
        self.job = None;
    }

    pub fn key(&mut self, code: KeyCode) {
        let Some(Change { lines, .. }) = self.report.changes.get(self.file) else {
            return;
        };
        let last = lines.len().saturating_sub(1);
        match (self.line, code) {
            (_, KeyCode::Enter) => self.line = self.line.is_none().then_some(0),
            (Some(_), KeyCode::Backspace) => self.line = None,
            (Some(i), KeyCode::Char('n')) => {
                self.line = Some(
                    (i + 1..lines.len())
                        .find(|&j| lines[j].starts_with("@@"))
                        .unwrap_or(i),
                )
            }
            (Some(i), KeyCode::Char('p')) => {
                self.line = Some(
                    (0..i)
                        .rev()
                        .find(|&j| lines[j].starts_with("@@"))
                        .unwrap_or(i),
                )
            }
            (Some(i), KeyCode::Up) => self.line = Some(i.saturating_sub(1)),
            (Some(i), KeyCode::Down) => self.line = Some((i + 1).min(last)),
            (Some(i), KeyCode::PageDown) => self.line = Some((i + 10).min(last)),
            (Some(i), KeyCode::PageUp) => self.line = Some(i.saturating_sub(10)),
            (None, KeyCode::Down) => self.file = (self.file + 1).min(self.report.changes.len() - 1),
            (None, KeyCode::Up) => self.file = self.file.saturating_sub(1),
            _ => {}
        }
    }

    pub fn lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let mut out = vec![ui::heading("Working tree diff")];
        let hints = if self.line.is_some() {
            ui::hints(
                &[
                    ("↑↓", "scroll"),
                    ("n/p", "hunks"),
                    ("enter", "files"),
                    ("esc", "close"),
                ],
                width,
            )
        } else {
            ui::hints(
                &[("↑↓", "file"), ("enter", "preview"), ("esc", "close")],
                width,
            )
        };
        if !self.report.notice.is_empty() {
            out.push(Line::raw(self.report.notice.clone()));
        }
        if !self.note.is_empty() {
            out.push(Line::raw(self.note.clone()));
        }
        if let Some(i) = self.line {
            let change = &self.report.changes[self.file];
            out.push(Line::raw(change.label.clone()));
            let room = height.saturating_sub(out.len() + hints.len()).max(1);
            out.extend(
                change
                    .lines
                    .iter()
                    .skip(i)
                    .take(room)
                    .cloned()
                    .map(Line::raw),
            );
        } else {
            let room = height.saturating_sub(out.len() + hints.len()).max(1);
            let top = (self.file + 1).saturating_sub(room);
            out.extend(
                self.report
                    .changes
                    .iter()
                    .enumerate()
                    .skip(top)
                    .take(room)
                    .map(|(i, c)| {
                        Line::from(vec![
                            ui::marker(i == self.file),
                            Span::styled(c.label.clone(), ui::name_style(i == self.file)),
                        ])
                    }),
            );
        }
        out.extend(hints);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_partial_scan_does_not_claim_the_worktree_is_clean() {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Report {
            partial: true,
            ..Report::default()
        }))
        .unwrap();
        let mut viewer = Viewer {
            job: Some(rx),
            report: Report::default(),
            note: String::new(),
            file: 0,
            line: None,
        };
        viewer.poll();
        assert_eq!(viewer.note, "No changes confirmed; scan is incomplete.");
    }

    // Check the complete visible rows, not just bytes a terminal driver
    // chooses to emit for cells changed since its last frame.
    #[test]
    fn next_and_previous_replace_one_offscreen_hunk_with_the_other() {
        let mut lines = vec!["@@ first @@".into(), "+AAAAAA".into()];
        lines.extend(std::iter::repeat_n("+left change".into(), 48));
        lines.extend(["@@ second @@".into(), "+ZZZZZZ".into()]);
        lines.extend(std::iter::repeat_n("+right change".into(), 48));
        let mut viewer = Viewer {
            job: None,
            report: Report {
                changes: vec![Change {
                    label: "unstaged  sample.txt".into(),
                    lines,
                }],
                ..Report::default()
            },
            note: String::new(),
            file: 0,
            line: None,
        };
        let frame = |viewer: &Viewer| {
            viewer
                .lines(155, 33)
                .into_iter()
                .map(|row| row.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        viewer.key(KeyCode::Enter);
        let first = frame(&viewer);
        assert!(
            first.contains("@@ first @@") && first.contains("AAAAAA") && !first.contains("ZZZZZZ")
        );
        viewer.key(KeyCode::Char('n'));
        let next = frame(&viewer);
        assert!(
            next.contains("@@ second @@") && next.contains("ZZZZZZ") && !next.contains("AAAAAA")
        );
        viewer.key(KeyCode::Char('p'));
        assert_eq!(frame(&viewer), first);
    }
}
