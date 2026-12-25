//! Inline file completion. The UI handles tokens and editing only. A single
//! lazy worker coalesces requests, builds the workspace index and ranks names.
mod index;
mod token;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};

use self::index::Index;
use self::token::Token;
use super::super::ui;
use super::composer::Composer;
use super::App;

struct Job {
    id: u64,
    query: String,
    recent: Vec<String>,
}

struct Reply {
    id: u64,
    paths: Vec<String>,
    partial: bool,
}

struct Worker {
    tx: SyncSender<Job>,
    rx: Receiver<Reply>,
}

impl Worker {
    fn start(root: PathBuf) -> Option<Self> {
        let (tx, jobs) = mpsc::sync_channel::<Job>(1);
        let (results, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("oms-file-mentions".into())
            .spawn(move || {
                let mut cache: Option<(Instant, Index)> = None;
                let mut scoped: Option<(String, Index)> = None;
                while let Ok(mut job) = jobs.recv() {
                    if cache
                        .as_ref()
                        .is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(30))
                    {
                        cache = Some((Instant::now(), Index::load(&root, "")));
                        scoped = None;
                    }
                    if let Ok(latest) = jobs.try_recv() {
                        job = latest;
                    }
                    let index = &cache.as_ref().unwrap().1;
                    let mut paths = index.matches(&job.query, &job.recent);
                    // A large checkout may exhaust the broad walk before reaching
                    // this folder. The narrower walk has a fresh bounded budget.
                    let mut partial = index.partial;
                    if let Some((scope, _)) = job
                        .query
                        .rsplit_once('/')
                        .filter(|(s, _)| index.partial && !s.is_empty())
                    {
                        if scoped.as_ref().is_none_or(|(old, _)| old != scope) {
                            scoped = Some((scope.into(), Index::load(&root, scope)));
                        }
                        let narrow = &scoped.as_ref().unwrap().1;
                        let matches = narrow.matches(&job.query, &job.recent);
                        if !matches.is_empty() {
                            paths = matches;
                            partial = narrow.partial;
                        }
                    }
                    if results
                        .send(Reply {
                            id: job.id,
                            paths,
                            partial,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { tx, rx })
    }
}

#[derive(Default)]
pub(super) struct Mentions {
    worker: Option<Worker>,
    current: Option<Token>,
    dismissed: Option<Token>,
    pending: Option<Job>,
    id: u64,
    recent: Vec<String>,
    paths: Vec<String>,
    ready: bool,
    partial: bool,
    selected: usize,
}

impl Mentions {
    fn change(&mut self, root: &Path, token: Option<Token>) {
        if token == self.dismissed && token.is_some() {
            return;
        }
        self.dismissed = None;
        if token == self.current {
            return;
        }
        self.current = token;
        self.id = self.id.wrapping_add(1);
        self.selected = 0;
        self.ready = false;
        self.partial = false;
        self.paths.clear();
        self.pending = self.current.as_ref().map(|t| Job {
            id: self.id,
            query: t.query.clone(),
            recent: self.recent.clone(),
        });
        if self.pending.is_some() && self.worker.is_none() {
            self.worker = Worker::start(root.into());
            if self.worker.is_none() {
                self.pending = None;
                self.ready = true;
            }
        }
    }

    fn poll(&mut self) {
        let Some(worker) = &self.worker else {
            return;
        };
        if let Some(job) = self.pending.take() {
            match worker.tx.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(job)) => self.pending = Some(job),
                Err(TrySendError::Disconnected(_)) => self.ready = true,
            }
        }
        for reply in worker.rx.try_iter() {
            if reply.id == self.id && self.current.is_some() {
                self.paths = reply.paths;
                self.partial = reply.partial;
                self.ready = true;
            }
        }
    }

    pub const fn is_busy(&self) -> bool {
        self.pending.is_some() || (self.current.is_some() && !self.ready)
    }

    pub fn height(&self) -> usize {
        if self.current.is_some() {
            1 + self.paths.len()
        } else {
            0
        }
    }

    pub fn lines(&self, limit: usize) -> Vec<Line<'static>> {
        let status = if !self.ready {
            "Finding files…"
        } else if self.partial {
            "Files (partial; type a directory/ to narrow)"
        } else if self.paths.is_empty() {
            "No matching files"
        } else {
            "Files"
        };
        let mut lines = Vec::new();
        if limit > 1 || self.paths.is_empty() {
            lines.push(Line::from(format!(
                "  {status} · ↑↓ browse · tab insert · esc dismiss"
            )));
        }
        let room = limit.saturating_sub(lines.len());
        let skip = (self.selected + 1).saturating_sub(room);
        lines.extend(
            self.paths
                .iter()
                .enumerate()
                .skip(skip)
                .take(room)
                .map(|(i, path)| {
                    let selected = i == self.selected;
                    Line::from(vec![
                        ui::marker(selected),
                        Span::styled(path.clone(), ui::name_style(selected)),
                    ])
                }),
        );
        lines.truncate(limit);
        lines
    }

    pub(super) fn key(&mut self, key: KeyEvent, composer: &mut Composer) -> bool {
        if key.modifiers != KeyModifiers::NONE || self.current.is_none() {
            return false;
        }
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                let n = self.paths.len();
                if n > 0 {
                    self.selected = if key.code == KeyCode::Up {
                        (self.selected + n - 1) % n
                    } else {
                        (self.selected + 1) % n
                    };
                }
            }
            KeyCode::Esc => {
                self.dismissed = self.current.take();
            }
            KeyCode::Tab => {
                let Some(path) = self.paths.get(self.selected) else {
                    return true;
                };
                let t = self.current.take().unwrap();
                composer.complete(t.span, &token::spell(path, &t.suffix));
                self.recent.retain(|s| s != path);
                self.recent.insert(0, path.clone());
                self.recent.truncate(16);
                self.dismissed = token::at(&composer.text, composer.cursor);
            }
            _ => return false,
        }
        true
    }
}

impl App {
    pub(super) fn sync_mentions(&mut self) {
        let t = if self.modal.is_none()
            && self.tool_view.is_none()
            && self.history_search.is_none()
            && !self.history.walking()
            && !self.composer.text.starts_with('/')
        {
            token::at(&self.composer.text, self.composer.cursor).filter(|t| {
                !self
                    .composer
                    .label_ranges()
                    .iter()
                    .any(|label| label.start < t.span.end && t.span.start < label.end)
            })
        } else {
            None
        };
        self.mentions.change(&self.cwd, t);
        self.mentions.poll();
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{k, mk_in};
    use super::*;
    use crossterm::event::Event;

    fn ctrl(app: &mut App, c: char) {
        app.on_term_event(Event::Key(KeyEvent::new(
            KeyCode::Char(c),
            KeyModifiers::CONTROL,
        )));
    }
    fn ready(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.mentions.ready {
            app.on_tick();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[tokio::test]
    async fn inline_completion_preserves_draft_cursor_undo_and_key_ownership() {
        let root = tempfile::tempdir().unwrap();
        for file in ["a.txt", "日本 a.txt"] {
            std::fs::write(root.path().join(file), "").unwrap();
        }
        let mut app = mk_in(root.path().into());
        app.on_term_event(Event::Paste("first @a:2-5 tail".into()));
        assert!(app.mentions.worker.is_none());
        app.composer.cursor = "first @a".len();
        app.sync_mentions();
        ready(&mut app);
        assert_eq!(app.mentions.paths, ["a.txt", "日本 a.txt"]);
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Tab));
        assert_eq!(app.composer.text, "first @\"日本 a.txt\":2-5 tail");
        assert_eq!(app.composer.cursor, "first @\"日本 a.txt\":2-5".len());
        assert_eq!(app.mentions.height(), 0);
        ctrl(&mut app, 'z');
        assert_eq!(app.composer.text, "first @a:2-5 tail");
        assert_eq!(app.composer.cursor, "first @a".len());
        ready(&mut app);
        assert_eq!(app.mentions.paths[0], "日本 a.txt");
        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.clear_armed);
        assert_eq!(app.mentions.height(), 0);
        ctrl(&mut app, 's');
        assert!(app.composer.is_empty());
        ctrl(&mut app, 's');
        assert_eq!(app.composer.text, "first @a:2-5 tail");
        assert_eq!(app.composer.cursor, "first @a".len());
    }
    #[tokio::test]
    async fn tab_after_a_mouse_drag_discards_stale_byte_offsets_before_edit_and_undo() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::layout::Rect;

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("日本a.txt"), "").unwrap();
        let mut app = mk_in(root.path().into());
        app.composer.set("@a".into());
        app.sync_mentions();
        ready(&mut app);
        let row = 0..app.composer.text.len();
        app.prompt_mouse
            .frame(Rect::new(0, 0, 20, 1), std::slice::from_ref(&row), 0);
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        app.mouse_selection(mouse(MouseEventKind::Down(MouseButton::Left), 2));
        app.mouse_selection(mouse(MouseEventKind::Drag(MouseButton::Left), 3));
        app.mouse_selection(mouse(MouseEventKind::Up(MouseButton::Left), 3));
        assert_eq!(app.composer.selection(), Some(0..2));
        app.on_term_event(k(KeyCode::Tab));
        assert_eq!(app.composer.text, "@日本a.txt");
        // Byte 2, formerly past "a", now splits 日.
        app.on_term_event(k(KeyCode::Char('!')));
        assert_eq!(app.composer.text, "@日本a.txt!");
        assert!(app.composer.undo());
        assert_eq!(app.composer.text, "@日本a.txt");
        assert!(app.composer.undo());
        assert_eq!(app.composer.text, "@a");
    }

    #[tokio::test]
    async fn completing_an_unfinished_quote_keeps_text_after_caret() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("design notes.md"), "").unwrap();
        let mut app = mk_in(root.path().into());
        app.on_term_event(Event::Paste(
            r#"please check @"des before publishing"#.into(),
        ));
        app.composer.cursor = r#"please check @"des"#.len();
        app.sync_mentions();
        ready(&mut app);
        assert_eq!(app.mentions.paths, ["design notes.md"]);
        app.on_term_event(k(KeyCode::Tab));
        assert_eq!(
            app.composer.text,
            r#"please check @"design notes.md" before publishing"#
        );
        assert_eq!(
            app.composer.cursor,
            r#"please check @"design notes.md""#.len()
        );
    }
}
