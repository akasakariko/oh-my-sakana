//! The index of sessions across workspaces.
//!
//! SQLite at `$SAKANA_HOME/sessions.db`, shared by every frontend. The
//! transcript stays the trajectory; a row is what a list needs, and
//! [`SessionStore::backfill`] rebuilds rows from transcripts.
//!
//! A frontend opens the store and hands it to `AgentState::with_session_store`;
//! core never opens one itself. Writes from a session are best-effort. Schema
//! changes append an `M::up` to [`migrations`]; shipped entries are never edited.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use rusqlite_migration::{Migrations, M};

use crate::agent::UiKind;
use crate::constants::path::SESSION_STORE_DB_FILE as DB_FILE;
use crate::constants::session_store::{BUSY_TIMEOUT, NAME_SIDECAR};
use crate::transcript::{self, Record};

fn migrations() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(SCHEMA_V1),
        M::up(SCHEMA_V2),
        M::up("ALTER TABLE sessions ADD COLUMN provider TEXT"),
    ])
}

const SCHEMA_V1: &str = r#"
CREATE TABLE sessions (
  id               TEXT PRIMARY KEY,
  project          TEXT NOT NULL,
  ui_kind          TEXT,
  title            TEXT NOT NULL DEFAULT '',
  name             TEXT,
  model            TEXT NOT NULL DEFAULT '',
  reasoning_effort TEXT NOT NULL DEFAULT '',
  turns            INTEGER NOT NULL DEFAULT 0,
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL
);
CREATE INDEX idx_sessions_project_updated ON sessions(project, updated_at DESC);
"#;

// A NULL name means no title; existing non-NULL names were all chosen manually.
const SCHEMA_V2: &str = r#"
ALTER TABLE sessions ADD COLUMN name_is_manual INTEGER NOT NULL DEFAULT 0;
UPDATE sessions SET name_is_manual = 1 WHERE name IS NOT NULL;
"#;

const SELECT_SESSION_BY_ID: &str = "SELECT id, project, ui_kind, title, name, model, reasoning_effort, \
                                    turns, created_at, updated_at, name_is_manual, provider FROM sessions \
                                    WHERE id = ?1";
const SELECT_SESSIONS_BY_PROJECT: &str = "SELECT id, project, ui_kind, title, name, model, reasoning_effort, \
                                          turns, created_at, updated_at, name_is_manual, provider FROM sessions \
                                          WHERE project = ?1 ORDER BY updated_at DESC, id DESC";
const SELECT_ALL_SESSIONS: &str = "SELECT id, project, ui_kind, title, name, model, reasoning_effort, \
                                   turns, created_at, updated_at, name_is_manual, provider FROM sessions \
                                   ORDER BY updated_at DESC, id DESC";

/// One session, as the index knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    /// The transcript's file stem.
    pub id: String,
    /// The workspace the transcript lives under.
    pub project: PathBuf,
    /// The frontend that last opened it (`UiKind`'s display form); `None` when
    /// rebuilt from a transcript.
    pub ui_kind: Option<String>,
    /// The first user message, one line; shown when no title has been set.
    pub title: String,
    /// The displayed title when set, whether chosen by a person or generated.
    pub name: Option<String>,
    /// Whether the set name is user-chosen, rather than automatically generated.
    pub name_is_manual: bool,
    /// Provider/account namespace, absent from legacy session rows.
    pub provider: Option<String>,
    pub model: String,
    pub reasoning_effort: String,
    /// User messages so far.
    pub turns: u64,
    /// Unix epoch millis.
    pub created_ms: u64,
    /// Unix epoch millis of the last record appended.
    pub updated_ms: u64,
}

impl SessionRow {
    /// What to call the session on screen: its set title, else the opening prompt.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.title)
    }
}

#[derive(Debug)]
pub struct SessionStore {
    conn: Mutex<Connection>,
}

impl SessionStore {
    /// The default location, `$SAKANA_HOME/sessions.db`; `None` without a home.
    pub fn default_path() -> Option<PathBuf> {
        Some(crate::project_config::global_config_dir()?.join(DB_FILE))
    }

    /// Open (creating) the store at `path` and bring its schema up to date.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open session store {}", path.display()))?;
        // WAL cannot be set inside a transaction, and each migration runs in one.
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.pragma_update(None, "synchronous", "NORMAL").ok();
        conn.pragma_update(None, "temp_store", "MEMORY").ok();
        conn.pragma_update(None, "cache_size", -16_000i64).ok();
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Self::prepared(conn)
    }

    /// The store at [`Self::default_path`], or an in-memory one when it cannot
    /// be opened, logged once.
    pub fn open_default() -> Self {
        let opened = Self::default_path()
            .ok_or_else(|| anyhow::anyhow!("no home folder for $SAKANA_HOME"))
            .and_then(|path| Self::open(&path));
        opened.unwrap_or_else(|e| {
            log::warn!("session index unavailable ({e:#}); indexing this run only");
            Self::in_memory()
        })
    }

    pub fn in_memory() -> Self {
        Self::prepared(Connection::open_in_memory().expect("an in-memory sqlite"))
            .expect("the schema applies to an empty database")
    }

    fn prepared(mut conn: Connection) -> Result<Self> {
        migrations()
            .to_latest(&mut conn)
            .context("migrate session store")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let conn = self.conn.lock().expect("session store mutex poisoned");
        Ok(f(&conn)?)
    }

    /// SQLite reports an empty primary database filename for temporary and
    /// in-memory connections. Those stores work for this run, not cold resume.
    pub(crate) fn is_persistently_backed(&self) -> Result<bool> {
        self.with_conn(|conn| conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_database_list WHERE name = 'main' AND length(file) > 0)",
            [], |row| row.get(0)))
    }

    /// Change only the existing row for this writer's original route. A
    /// missing/cleared/stale binding must never be recreated by a live pick.
    pub(crate) fn switch_recorded_native_model(
        &self,
        id: &str,
        cwd: &Path,
        key: &str,
        old_model: &str,
        model: &str,
        effort: Option<&str>,
    ) -> Result<()> {
        let changed = self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET model = ?5, reasoning_effort = COALESCE(?6, '')
             WHERE id = ?1 AND project = ?2 AND provider = ?3 AND model = ?4",
                params![id, project_key(cwd), key, old_model, model, effort],
            )
        })?;
        anyhow::ensure!(
            changed == 1,
            "the saved session binding no longer matches the live conversation"
        );
        Ok(())
    }

    /// A mode-only transition selects no new binding. A read-only index
    /// is sufficient, but a missing or stale route/model/effort never is.
    pub(crate) fn verify_recorded_native_binding(
        &self,
        id: &str,
        cwd: &Path,
        key: &str,
        model: &str,
        effort: Option<&str>,
    ) -> Result<()> {
        let matches: bool = self.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions
             WHERE id = ?1 AND project = ?2 AND provider = ?3 AND model = ?4
             AND reasoning_effort = COALESCE(?5, ''))",
                params![id, project_key(cwd), key, model, effort],
                |row| row.get(0),
            )
        })?;
        anyhow::ensure!(
            matches,
            "the saved session binding no longer matches the live conversation"
        );
        Ok(())
    }

    /// A fork of an indexed native transcript keeps the source's recorded
    /// route. The copy is still unbound here; never replace another owner.
    pub fn inherit_native_route(&self, source: &SessionRow, fork_id: &str) -> Result<()> {
        let Some(key) = source
            .provider
            .as_deref()
            .filter(|k| crate::providers::native_session_key(k))
        else {
            return Ok(());
        };
        let count = self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions AS dst SET (provider, model, reasoning_effort) =
                (SELECT provider, model, reasoning_effort FROM sessions WHERE id = ?1)
             WHERE dst.id = ?2 AND dst.provider IS NULL AND EXISTS (
                SELECT 1 FROM sessions AS src WHERE src.id = ?1 AND src.project = dst.project
                AND src.provider = ?3 AND src.model = ?4)",
                params![source.id, fork_id, key, source.model],
            )
        })?;
        anyhow::ensure!(
            count == 1,
            "could not retain the original native API route for the copied conversation"
        );
        Ok(())
    }

    /// Register a spawn or resume. A new row dates from the id's millis; a
    /// known row only learns its opener, model and effort.
    pub fn opened(
        &self,
        id: &str,
        project: &Path,
        ui_kind: &UiKind,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        self.opened_with_provider(id, project, ui_kind, None, model, effort)
    }

    pub(crate) fn opened_with_provider(
        &self,
        id: &str,
        project: &Path,
        ui_kind: &UiKind,
        provider: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        let created = transcript::id_millis(id).unwrap_or_else(transcript::now_millis);
        let ui_kind = (!matches!(ui_kind, UiKind::Unknown)).then(|| ui_kind.to_string());
        self.with_conn(|conn| {
            conn.prepare_cached(
                "INSERT INTO sessions
                   (id, project, ui_kind, model, reasoning_effort, created_at, updated_at, provider)
                 VALUES (?1, ?2, ?3, COALESCE(?4, ''), COALESCE(?5, ''), ?6, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                   project = excluded.project,
                   ui_kind = COALESCE(?3, ui_kind),
                   provider = CASE WHEN ?4 IS NOT NULL THEN ?7 ELSE provider END,
                   model = COALESCE(?4, model),
                   reasoning_effort = CASE WHEN ?7 IS NOT NULL THEN COALESCE(?5, '') ELSE COALESCE(?5, reasoning_effort) END",
            )?
            .execute(params![
                id,
                project_key(project),
                ui_kind,
                model,
                effort,
                created,
                provider
            ])?;
            Ok(())
        })
    }

    /// Mirror an appended record: `updated_at`, a turn per user message, the
    /// first one as title. Reads a record as [`transcript::summarize`] does, so
    /// live and backfilled rows agree.
    pub fn touch(&self, id: &str, record: &Record) -> Result<()> {
        let (turn, title) = match record {
            Record::Message { message, .. } if message.is_user_input() => (
                1, // increment turn counter only after a user message.
                // suggest one-line title only from the user message.
                transcript::one_line(message.content.as_deref().unwrap_or_default()),
            ),
            Record::Message { .. }
            | Record::Compaction { .. }
            | Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => (0, String::new()),
        };
        self.with_conn(|conn| {
            conn.prepare_cached(
                "UPDATE sessions SET
                   updated_at = ?2,
                   turns = turns + ?3,
                   title = CASE WHEN title = '' THEN ?4 ELSE title END
                 WHERE id = ?1",
            )?
            .execute(params![id, record.ts(), turn, title])?;
            Ok(())
        })
    }

    /// Set a manual title, or clear any title with an empty one.
    pub fn rename(&self, id: &str, name: &str) -> Result<()> {
        let name = name.trim();
        self.with_conn(|conn| {
            conn.prepare_cached(
                "UPDATE sessions SET name = ?2,
                   name_is_manual = ?2 IS NOT NULL
                 WHERE id = ?1",
            )?
            .execute(params![id, (!name.is_empty()).then_some(name)])?;
            Ok(())
        })
    }

    /// Try to store a generated title and report if it changed.
    ///
    /// This function returns `Ok(false)` when `title` does not satisfy the format, or
    /// the previous title is identical to the new one. The database error is propagated
    /// as `anyhow::Error`.
    pub(crate) fn set_generated_title(&self, id: &str, title: &str) -> Result<bool> {
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 120 {
            return Ok(false);
        }
        self.with_conn(|conn| {
            Ok(conn
                .prepare_cached(
                    "UPDATE sessions SET name = ?2 WHERE id = ?1 AND name_is_manual = 0
                     AND name IS NOT ?2",
                )?
                .execute(params![id, title])?
                > 0)
        })
    }

    pub(crate) fn label(&self, id: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            conn.prepare_cached("SELECT COALESCE(name, title) FROM sessions WHERE id = ?1")?
                .query_row([id], |r| r.get(0))
                .optional()
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<SessionRow>> {
        self.with_conn(|conn| {
            conn.prepare_cached(SELECT_SESSION_BY_ID)?
                .query_row([id], session_row)
                .optional()
        })
    }

    /// Sessions of `project`, or of every project, newest activity first.
    pub fn list(&self, project: Option<&Path>) -> Result<Vec<SessionRow>> {
        self.with_conn(|conn| match project {
            Some(project) => conn
                .prepare_cached(SELECT_SESSIONS_BY_PROJECT)?
                .query_map([project_key(project)], session_row)?
                .collect(),
            None => conn
                .prepare_cached(SELECT_ALL_SESSIONS)?
                .query_map([], session_row)?
                .collect(),
        })
    }

    /// Rows for an explicit in-session picker. A malformed column only
    /// disqualifies its own row. Cursor, query, and database errors still
    /// fail the whole listing. Automatic selection must use strict list().
    pub fn list_for_picker(&self, project: &Path) -> Result<(Vec<SessionRow>, usize)> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(SELECT_SESSIONS_BY_PROJECT)?;
            let mut rows = stmt.query([project_key(project)])?;
            let mut result = Vec::new();
            let mut skipped = 0;
            while let Some(row) = rows.next()? {
                match session_row(row) {
                    Ok(valid) => result.push(valid),
                    Err(rusqlite::Error::InvalidColumnType(..)) => skipped += 1,
                    Err(e) => return Err(e),
                }
            }
            Ok((result, skipped))
        })
    }

    /// Drop the row. The transcript is the caller's to remove.
    pub fn delete(&self, id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.prepare_cached("DELETE FROM sessions WHERE id = ?1")?
                .execute([id])?;
            Ok(())
        })
    }

    /// Index every transcript under `project` that has no row there, with its
    /// `.name` sidecar. A row the id already has follows the transcript to this
    /// project, so a moved folder lists again once it is opened at its new
    /// path. Unreadable files are skipped.
    pub fn backfill(&self, project: &Path) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(transcript::sessions_dir(project)) else {
            return Ok(());
        };
        let key = project_key(project);
        let known: HashSet<String> = self.with_conn(|conn| {
            conn.prepare_cached("SELECT id FROM sessions WHERE project = ?1")?
                .query_map([&key], |r| r.get(0))?
                .collect()
        })?;
        let pending: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "jsonl")
                    && path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .is_some_and(|id| !id.ends_with(".events") && !known.contains(id))
            })
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let rows = summarize_for_backfill(&pending);
        if rows.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO sessions
                       (id, project, title, name, name_is_manual, turns, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?4 IS NOT NULL, ?5, ?6, ?7)
                     ON CONFLICT(id) DO UPDATE SET project = excluded.project",
                )?;
                for (summary, name) in &rows {
                    stmt.execute(params![
                        summary.id,
                        key,
                        summary.title,
                        name,
                        summary.turns as u64,
                        summary.created_ms,
                        summary.updated_ms,
                    ])?;
                }
            }
            tx.commit()
        })
    }
}

fn summarize_one_for_backfill(
    path: &Path,
) -> Option<(transcript::TranscriptSummary, Option<String>)> {
    let summary = transcript::summarize_for_index(path)?;
    let name = std::fs::read_to_string(path.with_extension(NAME_SIDECAR))
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    Some((summary, name))
}

fn summarize_for_backfill(
    paths: &[PathBuf],
) -> Vec<(transcript::TranscriptSummary, Option<String>)> {
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(paths.len());
    if paths.len() < 4 || workers <= 1 {
        return paths
            .iter()
            .filter_map(|path| summarize_one_for_backfill(path))
            .collect();
    }
    let chunk_size = paths.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .filter_map(|path| summarize_one_for_backfill(path))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut out = Vec::with_capacity(paths.len());
        for handle in handles {
            if let Ok(mut part) = handle.join() {
                out.append(&mut part);
            }
        }
        out
    })
}

/// One spelling per directory, so `-C .`, a symlink and the absolute path
/// all find the same rows.
fn project_key(project: &Path) -> String {
    let absolute = std::path::absolute(project).unwrap_or_else(|_| project.to_path_buf());
    absolute
        .canonicalize()
        .unwrap_or(absolute)
        .to_string_lossy()
        .into_owned()
}

fn session_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        project: PathBuf::from(r.get::<_, String>(1)?),
        ui_kind: r.get(2)?,
        title: r.get(3)?,
        name: r.get(4)?,
        name_is_manual: r.get(10)?,
        provider: r.get(11)?,
        model: r.get(5)?,
        reasoning_effort: r.get(6)?,
        turns: r.get(7)?,
        created_ms: r.get(8)?,
        updated_ms: r.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::message::Message;
    use crate::transcript::{session_file_path, Transcript};

    #[test]
    fn confined_mode_read_only_index_matches_every_saved_binding_field() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let store = SessionStore::in_memory();
        let key = "anthropic-messages/ordinary-index-fixture";
        store
            .opened_with_provider(
                "id",
                cwd,
                &UiKind::Cli,
                Some(key),
                Some("first"),
                Some("low"),
            )
            .unwrap();
        store
            .with_conn(|conn| conn.pragma_update(None, "query_only", true))
            .unwrap();
        // This connection accepts reads only. Even a no-op UPDATE fails.
        assert!(store
            .switch_recorded_native_model("id", cwd, key, "first", "first", Some("low"))
            .is_err());
        store
            .verify_recorded_native_binding("id", cwd, key, "first", Some("low"))
            .unwrap();
        let missing_project = cwd.join("other");
        for (id, project, provider, model, effort) in [
            ("absent", cwd, key, "first", Some("low")),
            ("id", missing_project.as_path(), key, "first", Some("low")),
            ("id", cwd, "other", "first", Some("low")),
            ("id", cwd, key, "second", Some("low")),
            ("id", cwd, key, "first", Some("high")),
            ("id", cwd, key, "first", None),
        ] {
            assert!(store
                .verify_recorded_native_binding(id, project, provider, model, effort)
                .is_err());
        }
    }

    #[test]
    fn public_history_native_fork_inherits_original_selection() {
        let temp = tempfile::tempdir().unwrap();
        let store = store(temp.path());
        let key = "anthropic-messages/ordinary-fixture";
        store
            .opened_with_provider(
                "source",
                temp.path(),
                &UiKind::Cli,
                Some(key),
                Some("a"),
                None,
            )
            .unwrap();
        store
            .opened_with_provider("fork", temp.path(), &UiKind::Cli, None, None, None)
            .unwrap();
        store
            .inherit_native_route(&store.get("source").unwrap().unwrap(), "fork")
            .unwrap();
        let fork = store.get("fork").unwrap().unwrap();
        assert_eq!(fork.provider.as_deref(), Some(key));
        assert_eq!(fork.model, "a");
    }

    #[test]
    fn public_history_index_switch_requires_original_row_binding_not_cached_turns() {
        let temp = tempfile::tempdir().unwrap();
        let store = store(temp.path());
        let key = "anthropic-messages/builtin/fixture";
        let pick = || store.switch_recorded_native_model("id", temp.path(), key, "a", "b", None);
        assert!(pick().is_err());
        for known in [None, Some("other")] {
            store
                .opened_with_provider("id", temp.path(), &UiKind::Cli, known, Some("a"), None)
                .unwrap();
            assert!(pick().is_err());
        }
        store
            .opened_with_provider("id", temp.path(), &UiKind::Cli, Some(key), Some("c"), None)
            .unwrap();
        assert!(pick().is_err());
        store
            .opened_with_provider("id", temp.path(), &UiKind::Cli, Some(key), Some("a"), None)
            .unwrap();
        assert_eq!(store.get("id").unwrap().unwrap().turns, 0);
        pick().unwrap();
        assert_eq!(store.get("id").unwrap().unwrap().model, "b");
    }

    fn store(dir: &Path) -> SessionStore {
        SessionStore::open(&dir.join("sessions.db")).unwrap()
    }

    fn message_at(ts: u64, message: Message) -> Record {
        Record::Message { ts, message }
    }

    /// A row dates from its id; records set `updated_at`, user messages count
    /// as turns and the first becomes the title; reopening is not activity.
    #[test]
    fn opened_and_touch_build_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let project = dir.path().join("proj");
        let id = "0000000005000-abcd0000";

        store
            .opened(id, &project, &UiKind::Cli, Some("fugu"), Some("high"))
            .unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!((row.created_ms, row.updated_ms, row.turns), (5000, 5000, 0));
        assert_eq!(row.ui_kind.as_deref(), Some("cli"));
        assert_eq!(row.model, "fugu");
        assert_eq!(row.project, project);

        let long = "x".repeat(400);
        store
            .touch(id, &message_at(5001, Message::system("be helpful")))
            .unwrap();
        store
            .touch(
                id,
                &message_at(5002, Message::user("fix the\n flaky  test")),
            )
            .unwrap();
        store
            .touch(id, &message_at(5003, Message::assistant("found it")))
            .unwrap();
        store
            .touch(id, &message_at(5004, Message::user(&long)))
            .unwrap();
        // Attachments alone are a turn too.
        store
            .touch(id, &message_at(5005, Message::user("")))
            .unwrap();
        store
            .touch(
                id,
                &message_at(
                    5006,
                    Message {
                        author: Some("agent-child".to_owned()),
                        ..Message::user("child report")
                    },
                ),
            )
            .unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!((row.turns, row.updated_ms), (3, 5006));
        assert_eq!(row.title, "fix the flaky test");
        assert!(!row.name_is_manual);

        store
            .opened(id, &project, &UiKind::Gui, Some("fugu-max"), None)
            .unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!(row.ui_kind.as_deref(), Some("gui"));
        assert_eq!(row.model, "fugu-max");
        assert_eq!(
            row.reasoning_effort, "high",
            "no effort given changes nothing"
        );
        assert_eq!((row.updated_ms, row.turns), (5006, 3));
        assert!(store.get("nope").unwrap().is_none());
    }

    /// The name is the label while set; clearing hands the label back.
    #[test]
    fn name_wins_over_title_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = "0000000001000-aaaaaaaa";
        store
            .opened(id, dir.path(), &UiKind::Cli, None, None)
            .unwrap();
        store
            .touch(id, &Record::message(Message::user("cat README.md for me")))
            .unwrap();
        assert_eq!(
            store.get(id).unwrap().unwrap().label(),
            "cat README.md for me"
        );

        store.rename(id, "  the readme spelunk ").unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!(row.name.as_deref(), Some("the readme spelunk"));
        assert!(row.name_is_manual);
        assert_eq!(row.label(), "the readme spelunk");

        store.rename(id, "").unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!(row.name, None);
        assert!(!row.name_is_manual);
        assert_eq!(row.label(), "cat README.md for me");
    }

    #[test]
    fn generated_titles_persist_without_overwriting_manual_names_or_activity() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = "0000000001000-aaaaaaaa";
        store
            .opened(id, dir.path(), &UiKind::Gui, None, None)
            .unwrap();
        store
            .touch(id, &Record::message(Message::user("How do I fix this?")))
            .unwrap();
        let updated_ms = store.get(id).unwrap().unwrap().updated_ms;

        assert!(store
            .set_generated_title(id, "  Rust build errors  ")
            .unwrap());
        let row = store.get(id).unwrap().unwrap();
        assert_eq!(row.label(), "Rust build errors");
        assert!(!row.name_is_manual);
        assert_eq!(row.updated_ms, updated_ms);
        assert!(!store.set_generated_title(id, "Rust build errors").unwrap());
        assert!(store
            .set_generated_title(id, "Rust dependency errors")
            .unwrap());

        store.rename(id, "My project").unwrap();
        assert!(!store.set_generated_title(id, "Ignored").unwrap());
        assert_eq!(store.get(id).unwrap().unwrap().label(), "My project");
        store.rename(id, "").unwrap();
        assert_eq!(
            store.get(id).unwrap().unwrap().label(),
            "How do I fix this?"
        );
        assert!(store.set_generated_title(id, "New topic").unwrap());
        assert!(!store.set_generated_title(id, "   ").unwrap());
        assert!(!store.set_generated_title(id, &"x".repeat(121)).unwrap());
        assert!(!store.set_generated_title("missing", "Title").unwrap());
    }

    /// Listing is newest activity first, by project or across all of them.
    #[test]
    fn list_orders_by_activity_and_filters_by_project() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for (id, project) in [
            ("0000000001000-aaaaaaaa", &a),
            ("0000000002000-bbbbbbbb", &a),
            ("0000000003000-cccccccc", &b),
        ] {
            store.opened(id, project, &UiKind::Cli, None, None).unwrap();
        }
        store
            .touch(
                "0000000001000-aaaaaaaa",
                &message_at(9000, Message::user("old but busy")),
            )
            .unwrap();

        let ids = |rows: Vec<SessionRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(
            ids(store.list(Some(&a)).unwrap()),
            ["0000000001000-aaaaaaaa", "0000000002000-bbbbbbbb"]
        );
        assert_eq!(
            ids(store.list(None).unwrap()),
            [
                "0000000001000-aaaaaaaa",
                "0000000003000-cccccccc",
                "0000000002000-bbbbbbbb"
            ]
        );
        store.delete("0000000001000-aaaaaaaa").unwrap();
        assert_eq!(
            ids(store.list(Some(&a)).unwrap()),
            ["0000000002000-bbbbbbbb"]
        );
    }

    /// A transcript with no row is indexed from the log with its name sidecar
    /// and no opener; rows already present are left alone, names included.
    #[test]
    fn backfill_indexes_transcripts_and_imports_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let project = dir.path().join("proj");
        let old = "0000000004000-dddddddd";
        {
            let tx = Transcript::open(&project, old);
            tx.append(&message_at(4001, Message::system("be helpful")));
            tx.append(&message_at(4500, Message::user("port the picker")));
            tx.append(&message_at(4600, Message::assistant("on it")));
        }
        std::fs::write(
            session_file_path(&project, old).with_extension("name"),
            "the picker port\n",
        )
        .unwrap();
        let live = "0000000005000-eeeeeeee";
        Transcript::open(&project, live).append(&Record::message(Message::user("live")));
        store
            .opened(live, &project, &UiKind::Cli, None, None)
            .unwrap();
        store.rename(live, "chosen here").unwrap();
        std::fs::write(
            session_file_path(&project, live).with_extension("name"),
            "stale sidecar\n",
        )
        .unwrap();

        store.backfill(&project).unwrap();
        let row = store.get(old).unwrap().unwrap();
        assert_eq!(row.title, "port the picker");
        assert_eq!(row.name.as_deref(), Some("the picker port"));
        assert!(row.name_is_manual);
        assert_eq!(row.ui_kind, None);
        assert_eq!((row.turns, row.created_ms, row.updated_ms), (1, 4000, 4600));
        assert_eq!(row.project, project.canonicalize().unwrap());
        assert_eq!(
            store.get(live).unwrap().unwrap().name.as_deref(),
            Some("chosen here")
        );
        store.backfill(&project).unwrap();
        store.backfill(&dir.path().join("empty")).unwrap();
        assert_eq!(store.list(Some(&project)).unwrap().len(), 2);
    }

    #[test]
    fn backfill_skips_headless_event_logs() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let project = dir.path().join("proj");
        let id = "0000000007000-abcdef12";
        Transcript::open(&project, id).append(&Record::message(Message::user("hello")));
        let events = session_file_path(&project, id).with_extension("events.jsonl");
        let metrics = r#"{"id":"s","sender_id":"agent","msg":{"type":"turn_started"}}"#;
        std::fs::write(&events, metrics).unwrap();

        for _ in 0..2 {
            store.backfill(&project).unwrap();
            let rows = store.list(Some(&project)).unwrap();
            assert_eq!(rows.len(), 1, "only the transcript should be indexed");
            assert_eq!(rows[0].id, id);
            assert_eq!(rows[0].title, "hello");
            assert_eq!(std::fs::read_to_string(&events).unwrap(), metrics);
        }
    }

    /// A folder moved on disk lists again once it is indexed at its new path:
    /// its rows follow the transcripts, name and all.
    #[test]
    fn backfill_follows_a_moved_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let before = dir.path().join("before");
        let id = "0000000006000-ffffffff";
        Transcript::open(&before, id).append(&Record::message(Message::user("hi")));
        store.opened(id, &before, &UiKind::Gui, None, None).unwrap();
        store.rename(id, "kept").unwrap();

        let after = dir.path().join("after");
        std::fs::rename(&before, &after).unwrap();
        store.backfill(&after).unwrap();

        let rows = store.list(Some(&after)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].project, after.canonicalize().unwrap());
        assert_eq!(rows[0].name.as_deref(), Some("kept"));
        assert!(store.list(Some(&before)).unwrap().is_empty());
    }
    /// A `sessions.db` written by an older release (schema v1, before
    /// `name_is_manual` and `provider` existed) must migrate in place:
    /// every row survives, a set name counts as manually chosen (the v2
    /// backfill), and reopening the migrated file is a no-op.
    #[test]
    fn schema_v1_database_migrates_without_losing_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute(
                "INSERT INTO sessions (id, project, ui_kind, title, name, model,
                 reasoning_effort, turns, created_at, updated_at) VALUES
                 ('0000000001000-aaaaaaaa', '/work/a', 'cli', 'first prompt',
                  'kept name', 'fugu', 'high', 3, 1000, 2000),
                 ('0000000002000-bbbbbbbb', '/work/b', NULL, 'second prompt',
                  NULL, '', '', 1, 2000, 3000)",
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
        }

        let store = SessionStore::open(&path).unwrap();
        let named = store.get("0000000001000-aaaaaaaa").unwrap().unwrap();
        assert_eq!(named.label(), "kept name");
        assert!(named.name_is_manual, "v1 names were all chosen manually");
        assert_eq!(named.provider, None);
        assert_eq!(
            (named.turns, named.created_ms, named.updated_ms),
            (3, 1000, 2000)
        );
        assert_eq!(named.model, "fugu");
        let unnamed = store.get("0000000002000-bbbbbbbb").unwrap().unwrap();
        assert_eq!(unnamed.label(), "second prompt");
        assert!(!unnamed.name_is_manual);
        assert_eq!(store.list(None).unwrap().len(), 2);

        // The migrated store takes new writes, provider included.
        store
            .opened_with_provider(
                "0000000001000-aaaaaaaa",
                Path::new("/work/a"),
                &UiKind::Cli,
                Some("sakana"),
                Some("fugu"),
                Some("high"),
            )
            .unwrap();
        drop(store);
        let reopened = SessionStore::open(&path).unwrap();
        let row = reopened.get("0000000001000-aaaaaaaa").unwrap().unwrap();
        assert_eq!(row.provider.as_deref(), Some("sakana"));
        assert_eq!(row.label(), "kept name");
        assert_eq!(reopened.list(None).unwrap().len(), 2);
    }

    /// Schema v2 (shipped through v0.2.11) gains only the `provider`
    /// column: a generated (non-manual) title must not turn manual, and
    /// rows keep every field.
    #[test]
    fn schema_v2_database_migrates_without_losing_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute_batch(SCHEMA_V2).unwrap();
            conn.execute(
                "INSERT INTO sessions (id, project, ui_kind, title, name, model,
                 reasoning_effort, turns, created_at, updated_at, name_is_manual)
                 VALUES ('0000000001000-aaaaaaaa', '/work/a', 'cli', 'prompt',
                         'generated title', 'fugu', 'low', 2, 1000, 2000, 0)",
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 2).unwrap();
        }

        let store = SessionStore::open(&path).unwrap();
        let row = store.get("0000000001000-aaaaaaaa").unwrap().unwrap();
        assert_eq!(row.label(), "generated title");
        assert!(!row.name_is_manual);
        assert_eq!(row.provider, None);
        assert_eq!((row.turns, row.updated_ms), (2, 2000));
    }
}
