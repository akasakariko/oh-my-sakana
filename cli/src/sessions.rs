//! The workspace's past sessions, as the picker needs to see them.
//!
//! Rows come from the core's session store. Each transcript is still read
//! once: the picker searches what was said, and only a read tells whether it parses.

pub(crate) mod rewind;

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::Result;
use sakanacode_core::attachments;
use sakanacode_core::protocol::UserInputPayload;
use sakanacode_core::session::store::{SessionRow, SessionStore};
pub use sakanacode_core::transcript::PreviewLine;
use sakanacode_core::transcript::{self, session_file_path, Record, TranscriptSummary};

/// A session's name, or `None` when it was never named.
pub fn read_name(store: &SessionStore, id: &str) -> Option<String> {
    store.get(id).ok().flatten().and_then(|row| row.name)
}

/// A past session as the picker shows it: what the transcript says about
/// itself, plus the name given with `/rename`.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub name: Option<String>,
    pub transcript: TranscriptSummary,
}

impl SessionSummary {
    /// What this session is called on screen: its name if it has one, else
    /// the opening prompt. A name is chosen; a title is merely observed, so
    /// the name wins wherever both exist.
    pub fn label(&self) -> &str {
        match self.name.as_deref() {
            Some(name) => name,
            None if self.transcript.title.is_empty() => "(no prompt)",
            None => &self.transcript.title,
        }
    }
}

/// Every resumable session in `cwd`, newest activity first.
///
/// Transcripts the store does not know yet are indexed first, with their
/// `.name` sidecars. Best-effort: an unreadable file or a torn line is skipped,
/// never fatal. Sessions with no user message are omitted, since every launch
/// writes a system prompt.
pub fn list_sessions(store: &SessionStore, cwd: &Path) -> Vec<SessionSummary> {
    let _ = store.backfill(cwd);
    let rows = store.list(Some(cwd)).unwrap_or_default();
    sorted_summaries(&rows, cwd)
}

/// Only for an explicit choice in the interactive /resume picker. A corrupt
/// row is never a candidate, and unattended selectors remain fail-closed.
pub fn list_for_resume_picker(
    store: &SessionStore,
    cwd: &Path,
) -> Result<(Vec<SessionSummary>, usize)> {
    let _ = store.backfill(cwd);
    let (mut rows, skipped) = store.list_for_picker(cwd)?;
    if skipped > 0 {
        // A partial index may only offer unambiguously active, ordinary
        // transcripts in this workspace, never an archive or a conflict.
        use sakanacode_core::session_archive::{location, Location};
        rows.retain(|row| matches!(location(cwd, &row.id), Ok(Location::Active)));
    }
    let mut summaries = sorted_summaries(&rows, cwd);
    if skipped > 0 {
        summaries.retain(|session| !session.transcript.damaged);
    }
    Ok((summaries, skipped))
}

fn sorted_summaries(rows: &[SessionRow], cwd: &Path) -> Vec<SessionSummary> {
    let mut sessions = summarize_rows(rows, cwd);
    // Newest activity first; the id (millis-prefixed) breaks ties stably.
    sessions.sort_by(|a, b| {
        let (a, b) = (&a.transcript, &b.transcript);
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    sessions
}

/// Restore only files named by a completed archive operation. The DB is a
/// cache: discovery survives an unavailable or rebuilt index, even if the
/// only remaining display label is the ID. The picker reads no archive body.
pub fn list_archived(store: &SessionStore, cwd: &Path) -> Result<Vec<SessionSummary>> {
    let mut rows = store
        .list(Some(cwd))
        .unwrap_or_default()
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect::<std::collections::HashMap<_, _>>();
    let mut result = Vec::new();
    for id in sakanacode_core::session_archive::archived_ids(cwd)? {
        let row = rows.remove(&id);
        let fallback = transcript::id_millis(&id).unwrap_or(0);
        result.push(SessionSummary {
            name: row.as_ref().and_then(|r| r.name.clone()),
            transcript: TranscriptSummary {
                created_ms: row.as_ref().map_or(fallback, |r| r.created_ms),
                updated_ms: row.as_ref().map_or(fallback, |r| r.updated_ms),
                turns: row
                    .as_ref()
                    .map_or(0, |r| usize::try_from(r.turns).unwrap_or(usize::MAX)),
                title: row.as_ref().map_or_else(|| id.clone(), |r| r.title.clone()),
                id,
                preview: Vec::new(),
                compacted: false,
                damaged: false,
            },
        });
    }
    result.sort_by(|a, b| {
        (b.transcript.updated_ms, &b.transcript.id)
            .cmp(&(a.transcript.updated_ms, &a.transcript.id))
    });
    Ok(result)
}

fn summarize_rows(rows: &[SessionRow], cwd: &Path) -> Vec<SessionSummary> {
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(rows.len());
    if rows.len() < 4 || workers <= 1 {
        return rows
            .iter()
            .filter_map(|row| summarize_row(row, cwd))
            .collect();
    }
    let chunk_size = rows.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = rows
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .filter_map(|row| summarize_row(row, cwd))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut out = Vec::with_capacity(rows.len());
        for handle in handles {
            if let Ok(mut part) = handle.join() {
                out.append(&mut part);
            }
        }
        out
    })
}

fn summarize_row(row: &SessionRow, cwd: &Path) -> Option<SessionSummary> {
    let transcript = transcript::summarize(&session_file_path(cwd, &row.id))?;
    (transcript.turns > 0).then(|| SessionSummary {
        name: row.name.clone(),
        transcript,
    })
}

/// The most recently active session in `cwd` (`resume --last`).
///
/// Whatever its state. A damaged newest session is reported by the caller,
/// never stepped over: `--last` means the last one, and quietly opening the
/// one BEFORE it — a different conversation, with no hint that a substitution
/// happened — is worse than saying the newest cannot be read.
pub fn latest_session(store: &SessionStore, cwd: &Path) -> Option<SessionSummary> {
    // The index is updated best-effort after the JSONL append. Neither its
    // ordering nor its turn counts prove which transcript was last active.
    list_sessions(store, cwd).into_iter().next()
}

/// Resolve what a person typed to the session they meant.
///
/// Tried in order of how deliberate the match is: an exact id, an exact name,
/// then the partial forms — a name they remember part of, a prefix or the
/// suffix of an id (the short form the UI prints). Names come before partial
/// ids because a name is the handle a person chose; an id is one they were
/// given.
///
/// Ambiguity resolves to `None` at every step: reopening the wrong
/// conversation is worse than refusing. Damaged sessions resolve too, so the
/// caller can say WHY it refused rather than claiming nothing matched.
pub fn resolve_session(store: &SessionStore, cwd: &Path, needle: &str) -> Option<SessionSummary> {
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    let _ = store.backfill(cwd);
    let lower = needle.to_lowercase();
    // IDs and names can narrow the search. Cached turns cannot:
    // the transcript decides whether every possible match is resumable.
    let candidates: Vec<_> = store
        .list(Some(cwd))
        .unwrap_or_default()
        .into_iter()
        .filter(|row| {
            row.id.starts_with(needle)
                || row.id.ends_with(needle)
                || row
                    .name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(&lower))
        })
        .collect();
    let sessions = summarize_rows(&candidates, cwd);
    let index = match_selector(
        needle,
        false,
        sessions
            .iter()
            .map(|s| (s.transcript.id.as_str(), s.name.as_deref())),
    )
    .ok()
    .flatten()?;
    sessions.into_iter().nth(index)
}

#[derive(Debug)]
pub enum SessionMatchError {
    Missing,
    Ambiguous,
}

impl std::fmt::Display for SessionMatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Missing => "no matching session",
            Self::Ambiguous => "ambiguous session selector",
        })
    }
}

impl std::error::Error for SessionMatchError {}

/// Unlike the picker, unattended resume may not adopt unindexed files from
/// another workspace, or fall back to a different conversation.
pub fn indexed_resume(
    store: &SessionStore,
    cwd: &Path,
    needle: Option<&str>,
    last: bool,
) -> Result<SessionRow> {
    // Keep missing/corrupt ordinary rows eligible: a damaged latest session
    // must not silently select an older one. Exclude only committed archives.
    let archived = sakanacode_core::session_archive::archived_ids(cwd)?;
    let rows: Vec<_> = store
        .list(Some(cwd))?
        .into_iter()
        .filter(|r| r.turns > 0)
        .filter_map(|row| {
            let error = if archived.contains(&row.id) {
                match sakanacode_core::session_archive::location(cwd, &row.id) {
                    Ok(sakanacode_core::session_archive::Location::Archived) => return None,
                    Ok(sakanacode_core::session_archive::Location::Active) => None,
                    Err(err) => Some(err),
                }
            } else {
                None
            };
            Some((row, error))
        })
        .collect();
    // An uncertain archive remains a candidate. Don't resume a different
    // conversation if it wins, or block an unrelated healthy selection if not.
    let (row, error) = match (needle, last) {
        (None, true) => rows.into_iter().next().ok_or_else(|| {
            anyhow::Error::new(SessionMatchError::Missing)
                .context(format!("no past sessions in {} to resume", cwd.display()))
        })?,
        (Some(needle), false) => {
            let i = match_selector(
                needle,
                true,
                rows.iter().map(|(r, _)| (r.id.as_str(), r.name.as_deref())),
            )?
            .ok_or_else(|| {
                anyhow::Error::new(SessionMatchError::Missing).context(format!(
                    "no unique session in {} matches {needle:?}",
                    cwd.display()
                ))
            })?;
            rows.into_iter().nth(i).expect("matched row")
        }
        _ => anyhow::bail!("use --resume SESSION or --resume --last"),
    };
    if let Some(error) = error {
        return Err(error.into());
    }
    Ok(row)
}

fn match_selector<'a>(
    needle: &str,
    strict: bool,
    rows: impl Iterator<Item = (&'a str, Option<&'a str>)> + Clone,
) -> std::result::Result<Option<usize>, SessionMatchError> {
    let needle = needle.trim();
    if needle.is_empty() {
        return Ok(None);
    }
    let lower = needle.to_lowercase();
    // In a script an ambiguity at a higher priority must not turn into a
    // unique match for a different session at a lower priority. The picker
    // keeps its historical matching behavior.
    for tier in 0..5 {
        let mut found = rows
            .clone()
            .enumerate()
            .filter(|(_, (id, name))| match tier {
                0 => *id == needle,
                1 => name.is_some_and(|n| n.to_lowercase() == lower),
                2 => name.is_some_and(|n| n.to_lowercase().contains(&lower)),
                3 => id.starts_with(needle),
                _ => id.ends_with(needle),
            });
        if let Some((i, _)) = found.next() {
            if found.next().is_none() {
                return Ok(Some(i));
            }
            if strict {
                return Err(SessionMatchError::Ambiguous);
            }
        }
    }
    Ok(None)
}

/// Copy session `source_id` of `cwd` into a new session and return its id.
/// Inputs still queued stay with the source, the copy gets its own attached
/// files, and it is named after the source (see [`fork_name`]).
pub fn fork_session(store: &SessionStore, cwd: &Path, source_id: &str) -> Result<String> {
    // `attachments::fork` joins a kept file's path onto `cwd` again, which
    // only an absolute `cwd` survives; `-C project` gives a relative one.
    let cwd = &std::path::absolute(cwd)?;
    let history = transcript::read_records(&session_file_path(cwd, source_id))?;
    fork_records(store, cwd, source_id, history)
}

/// Copy just the supplied prefix. The caller owns the source session; its
/// transcript, queue, and workspace files are never rewritten.
fn fork_records(
    store: &SessionStore,
    cwd: &Path,
    source_id: &str,
    mut history: Vec<Record>,
) -> Result<String> {
    history.retain(|record| !matches!(record, Record::Queue { .. } | Record::Accepted { .. }));
    // An empty queue stamped now dates the fork as the newest session.
    history.push(Record::queue(std::iter::empty::<&UserInputPayload>()));
    let id = transcript::new_session_id();
    let copied = (|| -> Result<()> {
        for record in &mut history {
            // A resume rebuilds its history from the latest compaction, so
            // the messages kept there point at the copies too.
            let messages = match record {
                Record::Message { message, .. } => std::slice::from_mut(message),
                Record::Compaction { replacement, .. } => replacement.as_mut_slice(),
                _ => &mut [],
            };
            for message in messages {
                attachments::fork(cwd, source_id, cwd, &id, message)?;
            }
        }
        // Renamed into place once whole: another process listing sessions
        // indexes any `.jsonl` it finds, and never reads one twice.
        let path = session_file_path(cwd, &id);
        let partial = path.with_extension("partial");
        let mut file = BufWriter::new(File::create(&partial)?);
        for record in &history {
            serde_json::to_writer(&mut file, record)?;
            file.write_all(b"\n")?;
        }
        file.into_inner()?.sync_all()?;
        std::fs::rename(&partial, &path)?;
        // Indexed from the transcript, so the row has its title and turns
        // before the respawn registers it.
        store.backfill(cwd)?;
        if let Some(source) = store.get(source_id)? {
            store.inherit_native_route(&source, &id)?;
            store.rename(&id, &fork_name(store, cwd, &source)?)?;
        }
        Ok(())
    })();
    if copied.is_err() {
        let _ = transcript::remove_session_files(cwd, &id);
        let _ = store.delete(&id);
    }
    copied.map(|()| id)
}

/// The name for a fork of `source`: its label with a `(fork)` suffix,
/// numbered past the names `cwd` already has, so each fork can be resumed by
/// name. A fork's own suffix is dropped first: a fork of a fork counts on
/// rather than stacking suffixes.
fn fork_name(store: &SessionStore, cwd: &Path, source: &SessionRow) -> Result<String> {
    let label = source.label();
    let base = match label.rsplit_once(" (fork") {
        Some((base, rest))
            if rest
                .strip_suffix(')')
                .is_some_and(|n| n.trim().bytes().all(|b| b.is_ascii_digit())) =>
        {
            base
        }
        _ => label,
    };
    let taken: Vec<_> = store
        .list(Some(cwd))?
        .into_iter()
        .filter_map(|row| row.name)
        .collect();
    Ok((1u32..)
        .map(|n| match n {
            1 => format!("{base} (fork)"),
            n => format!("{base} (fork {n})"),
        })
        .find(|name| !taken.contains(name))
        .expect("an unbounded range has a free number"))
}

/// Transcript fixtures for tests across this crate.
///
/// Records are written as the JSONL the core produces rather than through its
/// writer: the writer takes a `Message`, and that type is deliberately not
/// nameable from a frontend. Parsing stays the core's — every fixture is read
/// back through `read_records` — so a format change surfaces as a failing
/// test here rather than as a silent behaviour change.
#[cfg(test)]
pub(crate) mod fixture {
    use std::path::PathBuf;

    /// A scratch workspace holding one transcript built from `lines`.
    /// Returns the workspace and the session id written into it.
    pub(crate) fn seed(tag: &str, lines: &[String]) -> (PathBuf, String) {
        let cwd = std::env::temp_dir().join(format!("sakanacode_tx_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        let id = "0000000009000-ffffffff".to_string();
        write(&cwd, &id, lines);
        (cwd, id)
    }

    /// Write one transcript into `cwd` under `id`.
    pub(crate) fn write(cwd: &std::path::Path, id: &str, lines: &[String]) {
        let path = sakanacode_core::transcript::session_file_path(cwd, id);
        std::fs::create_dir_all(path.parent().expect("a sessions dir")).unwrap();
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    }

    pub(crate) fn message(role: &str, content: &str) -> String {
        format!(
            r#"{{"type":"message","ts":1,"role":"{role}","content":{}}}"#,
            serde_json::to_string(content).unwrap()
        )
    }

    /// A message stamped at `ts`, for tests that assert on recency.
    pub(crate) fn message_at(ts: u64, role: &str, content: &str) -> String {
        format!(
            r#"{{"type":"message","ts":{ts},"role":"{role}","content":{}}}"#,
            serde_json::to_string(content).unwrap()
        )
    }

    /// An assistant message carrying one tool call.
    pub(crate) fn calls(content: &str, id: &str, tool: &str, args: &str) -> String {
        format!(
            r#"{{"type":"message","ts":1,"role":"assistant","content":{},"tool_calls":[{{"id":"{id}","type":"function","function":{{"name":"{tool}","arguments":{}}}}}]}}"#,
            serde_json::to_string(content).unwrap(),
            serde_json::to_string(args).unwrap()
        )
    }

    /// The tool result answering `call_id`; a shell call records its exit
    /// code beside the output.
    pub(crate) fn result(call_id: &str, exit_code: Option<i32>, output: &str) -> String {
        format!(
            r#"{{"type":"message","ts":1,"role":"tool","tool_call_id":"{call_id}","exit_code":{},"content":{}}}"#,
            serde_json::to_string(&exit_code).unwrap(),
            serde_json::to_string(output).unwrap()
        )
    }

    /// A compaction record replacing the history with one user message.
    pub(crate) fn compaction(replacement: &str) -> String {
        format!(
            r#"{{"type":"compaction","ts":2,"summary":"s","replacement":[{{"role":"user","content":{}}}],"reason":"manual","tokens_before":100,"tokens_after":10,"compaction_version":1}}"#,
            serde_json::to_string(replacement).unwrap()
        )
    }

    /// A settled turn's token usage record.
    pub(crate) fn token_usage(context_tokens: u64) -> String {
        format!(
            r#"{{"type":"token_usage","ts":3,"context_tokens":{context_tokens},"context_window":128000,"compact_limit":108800,"last_output_tokens":10,"total_input_tokens":{context_tokens},"total_output_tokens":10,"total_cached_input_tokens":0}}"#,
        )
    }
}

// ── tests ─────────────────────────────────────────────────────────────────
// Seeds real transcripts in the core's format and lists them through a store
// of their own, so the listing is checked against what the core produces.
#[cfg(test)]
mod tests {
    use super::*;
    use fixture::{message, message_at};
    use sakanacode_core::transcript::session_file_path;

    /// A scratch workspace of its own, so parallel tests never share a
    /// sessions directory.
    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sakanacode_sessions_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A store beside the workspace, so the test owns both.
    fn store_in(cwd: &Path) -> SessionStore {
        SessionStore::open(&cwd.join("sessions.db")).unwrap()
    }

    /// Write one session: system prompt, then the given user/assistant turns.
    /// The timestamp carries the id's millis, so recency ordering is exact.
    fn seed_session(cwd: &Path, id: &str, turns: &[(&str, &str)]) {
        let ts = transcript::id_millis(id).unwrap_or(1);
        let mut lines = vec![message("system", "you are sakanacode")];
        lines.extend(turns.iter().map(|(role, text)| message_at(ts, role, text)));
        fixture::write(cwd, id, &lines);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn indexed_resume_scopes_archive_conflicts_to_selected_session() {
        use sakanacode_core::session_archive::{set_location, Location};

        let project = tempfile::tempdir().unwrap();
        let cwd = project.path();
        let store = store_in(cwd);
        let older = "0000000001000-aaaaaaaa";
        let newer = "0000000002000-bbbbbbbb";
        for id in [older, newer] {
            seed_session(cwd, id, &[("user", id)]);
        }
        store.backfill(cwd).unwrap();
        set_location(cwd, newer, Location::Archived).unwrap();
        assert_eq!(indexed_resume(&store, cwd, None, true).unwrap().id, older);
        // Put a second synthetic transcript beside the archive: unlike an
        // archive, this conflict must stay eligible and fail only if selected.
        seed_session(cwd, newer, &[("user", "conflicting newest")]);
        for needle in [Some(newer), None] {
            let err = indexed_resume(&store, cwd, needle, needle.is_none()).unwrap_err();
            assert!(
                err.to_string().contains("both archived and active"),
                "{err:#}"
            );
        }
        assert_eq!(
            indexed_resume(&store, cwd, Some(older), false).unwrap().id,
            older
        );
        let newest = "0000000003000-cccccccc";
        seed_session(cwd, newest, &[("user", "healthy newest")]);
        store.backfill(cwd).unwrap();
        assert_eq!(indexed_resume(&store, cwd, None, true).unwrap().id, newest);
    }

    /// The listing carries what a picker row needs — title from the first
    /// user message, turn count, tail preview — and hides the plumbing.
    #[test]
    fn list_sessions_summarizes_and_orders_by_recency() {
        let cwd = tmp_dir("list");
        let store = store_in(&cwd);
        seed_session(
            &cwd,
            "0000000001000-aaaaaaaa",
            &[("user", "fix the flaky test"), ("assistant", "found it")],
        );
        seed_session(
            &cwd,
            "0000000002000-bbbbbbbb",
            &[("user", "port the picker"), ("assistant", "on it")],
        );
        // System-only: a launch that never got a prompt is not resumable.
        seed_session(&cwd, "0000000003000-cccccccc", &[]);

        let sessions = list_sessions(&store, &cwd);
        assert_eq!(sessions.len(), 2, "system-only session must be hidden");
        // Newest activity first.
        assert_eq!(sessions[0].transcript.id, "0000000002000-bbbbbbbb");
        assert_eq!(sessions[0].transcript.title, "port the picker");
        assert_eq!(sessions[0].transcript.turns, 1);
        assert!(!sessions[0].transcript.compacted);
        // The preview is the conversation tail only — no system prompt.
        assert_eq!(
            sessions[0]
                .transcript
                .preview
                .iter()
                .map(|l| (l.role.as_str(), l.text.as_str()))
                .collect::<Vec<_>>(),
            vec![("user", "port the picker"), ("assistant", "on it")]
        );
        assert_eq!(sessions[1].transcript.id, "0000000001000-aaaaaaaa");
        assert_eq!(
            latest_session(&store, &cwd).unwrap().transcript.id,
            "0000000002000-bbbbbbbb"
        );
        // The transcripts were indexed on the way, so another frontend sees them.
        assert_eq!(store.list(Some(&cwd)).unwrap().len(), 3);

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn latest_uses_transcript_activity_not_index_order() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let store = store_in(cwd);
        let a = "0000000001000-aaaaaaaa";
        let b = "0000000002000-bbbbbbbb";
        seed_session(cwd, a, &[("user", "first")]);
        seed_session(cwd, b, &[("user", "second")]);
        store.backfill(cwd).unwrap();
        // JSONL was written successfully, but its best-effort index touch was missed.
        fixture::write(
            cwd,
            a,
            &[
                message_at(1000, "user", "first"),
                message_at(3000, "assistant", "later"),
            ],
        );
        assert_eq!(store.list(Some(cwd)).unwrap()[0].id, b);
        assert_eq!(latest_session(&store, cwd).unwrap().transcript.id, a);
    }

    #[test]
    fn selector_checks_transcript_eligibility_before_resolving_names_or_ids() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let store = store_in(cwd);
        let a = "0000000001000-aaaaaaaa";
        let b = "0000000002000-bbbbbbbb";
        seed_session(cwd, a, &[]);
        seed_session(cwd, b, &[("user", "indexed")]);
        store.backfill(cwd).unwrap();
        store.rename(a, "shared work").unwrap();
        store.rename(b, "shared work").unwrap();

        fixture::write(cwd, a, &[message_at(3000, "user", "newer than the index")]);
        assert_eq!(store.get(a).unwrap().unwrap().turns, 0);
        assert_eq!(latest_session(&store, cwd).unwrap().transcript.id, a);
        let by = |needle: &str| resolve_session(&store, cwd, needle).map(|s| s.transcript.id);
        assert_eq!(by(a).as_deref(), Some(a));
        assert_eq!(by("aaaaaaaa").as_deref(), Some(a));
        assert!(by("shared work").is_none(), "duplicate exact name");
        assert!(by("SHARED").is_none(), "duplicate partial name");

        // Conversely, a positive cached count must not make a system-only
        // transcript eligible or let its name hide the real session.
        seed_session(cwd, b, &[]);
        assert_eq!(store.get(b).unwrap().unwrap().turns, 1);
        assert_eq!(by("shared work").as_deref(), Some(a));
        assert!(by(b).is_none());
        store.rename(b, a).unwrap();
        seed_session(cwd, b, &[("user", "name collides with a real id")]);
        assert_eq!(by(a).as_deref(), Some(a), "eligible exact id wins");
    }

    /// A fork is a session of its own holding the same conversation: it lists
    /// as the newest, the source is untouched, and input the source had
    /// accepted or still queued is not carried into the copy.
    #[test]
    fn fork_session_copies_the_conversation_into_a_new_session() {
        let cwd = tmp_dir("fork");
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        seed_session(
            &cwd,
            source,
            &[("user", "fix the flaky test"), ("assistant", "found it")],
        );
        let path = session_file_path(&cwd, source);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"accepted\",\"ts\":2,\"client_message_id\":\"m1\"}\n");
        text.push_str("{\"type\":\"queue\",\"ts\":3,\"pending\":[{\"text\":\"later\"}]}\n");
        std::fs::write(&path, &text).unwrap();

        let fork = fork_session(&store, &cwd, source).unwrap();

        assert_ne!(fork, source);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let records = transcript::read_records(&session_file_path(&cwd, &fork)).unwrap();
        let contents: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                Record::Message { message, .. } => message.content.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(
            contents,
            ["you are sakanacode", "fix the flaky test", "found it"]
        );
        assert!(
            matches!(&records[3..], [Record::Queue { pending, .. }] if pending.is_empty()),
            "only an empty queue follows the messages"
        );
        let sessions = list_sessions(&store, &cwd);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].transcript.id, fork, "the fork is the newest");
        assert_eq!(sessions[0].label(), "fix the flaky test (fork)");
        assert_eq!(store.get(&fork).unwrap().unwrap().turns, 1);
        let transcripts = std::fs::read_dir(transcript::sessions_dir(&cwd)).unwrap();
        assert_eq!(transcripts.count(), 2, "nothing half-written is left");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Forks are named after their source and numbered apart, a fork of a
    /// fork included, so `resume <name>` finds exactly one.
    #[test]
    fn forks_are_named_after_their_source_and_numbered_apart() {
        let cwd = tmp_dir("fork_names");
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        seed_session(&cwd, source, &[("user", "fix the flaky test")]);
        store.backfill(&cwd).unwrap();
        store.rename(source, "flaky hunt").unwrap();

        let first = fork_session(&store, &cwd, source).unwrap();
        let second = fork_session(&store, &cwd, source).unwrap();
        let of_a_fork = fork_session(&store, &cwd, &first).unwrap();

        let names = [first, second, of_a_fork].map(|id| read_name(&store, &id).unwrap());
        assert_eq!(
            names,
            [
                "flaky hunt (fork)",
                "flaky hunt (fork 2)",
                "flaky hunt (fork 3)"
            ]
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A fork has its own copies of the files its history refers to, so it
    /// outlives the source: in the messages, and in the compacted history a
    /// resume rebuilds from. The workspace is relative, as `-C project` gives
    /// it.
    #[test]
    fn fork_session_copies_the_attached_files() {
        let cwd = Path::new("target").join(format!("fork_files_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(&cwd).unwrap();
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        let notes = std::path::absolute(cwd.join("notes.txt")).unwrap();
        std::fs::write(&notes, "notes").unwrap();
        let kept =
            attachments::keep(&cwd, source, vec![attachments::inspect(&notes).unwrap()]).unwrap();
        let user = serde_json::json!({"role": "user", "content": "read it", "attachments": kept});
        let mut message = user.clone();
        message["type"] = "message".into();
        message["ts"] = 1000.into();
        let compaction = serde_json::json!({
            "type": "compaction", "ts": 2000, "summary": "s", "replacement": [user],
            "reason": "manual", "tokens_before": 100, "tokens_after": 10, "compaction_version": 1,
        });
        fixture::write(&cwd, source, &[message.to_string(), compaction.to_string()]);

        let fork = fork_session(&store, &cwd, source).unwrap();
        transcript::remove_session_files(&cwd, source).unwrap();

        let records = transcript::read_records(&session_file_path(&cwd, &fork)).unwrap();
        let copied: Vec<_> = records
            .iter()
            .flat_map(|record| match record {
                Record::Message { message, .. } => std::slice::from_ref(message),
                Record::Compaction { replacement, .. } => replacement.as_slice(),
                _ => &[],
            })
            .collect();
        assert_eq!(copied.len(), 2, "the message and its compacted copy");
        for message in copied {
            let copy = attachments::resolve(&cwd, &fork, &message.attachments[0]).unwrap();
            assert_eq!(std::fs::read_to_string(copy).unwrap(), "notes");
        }

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A torn line loses that record, not the session — but the session is
    /// FLAGGED, because the core's reader is strict: one bad line and a
    /// resume starts fresh under the same id, appending to the broken log.
    /// Listing it as resumable would be a promise we cannot keep.
    #[test]
    fn a_torn_line_marks_the_session_damaged() {
        let cwd = tmp_dir("corrupt");
        let store = store_in(&cwd);
        let id = "0000000004000-dddddddd";
        seed_session(&cwd, id, &[("user", "keep going")]);
        let path = session_file_path(&cwd, id);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"messa\n");
        std::fs::write(&path, text).unwrap();

        let sessions = list_sessions(&store, &cwd);
        assert_eq!(sessions.len(), 1, "still listed, so it can be explained");
        assert_eq!(sessions[0].transcript.title, "keep going");
        assert_eq!(sessions[0].transcript.created_ms, 4000);
        assert!(sessions[0].transcript.damaged);

        // Both non-interactive paths surface it rather than working around
        // it: `--last` returns it damaged, and a named id resolves, so the
        // caller refuses by name instead of substituting another session.
        assert!(latest_session(&store, &cwd).is_some_and(|s| s.transcript.damaged));
        assert!(resolve_session(&store, &cwd, id).is_some_and(|s| s.transcript.damaged));

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// `--last` reports the newest session even when it is damaged. Skipping
    /// to the one before it would open a DIFFERENT conversation with nothing
    /// on screen to say so.
    #[test]
    fn latest_session_does_not_step_over_a_damaged_newest() {
        let cwd = tmp_dir("latest");
        let store = store_in(&cwd);
        seed_session(&cwd, "0000000001000-aaaaaaaa", &[("user", "the good one")]);
        seed_session(&cwd, "0000000002000-bbbbbbbb", &[("user", "the torn one")]);
        let path = session_file_path(&cwd, "0000000002000-bbbbbbbb");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"messa\n");
        std::fs::write(&path, text).unwrap();

        let latest = latest_session(&store, &cwd).expect("the newest session");
        assert_eq!(
            latest.transcript.id, "0000000002000-bbbbbbbb",
            "the newest, not the newest usable"
        );
        assert!(
            latest.transcript.damaged,
            "so the caller can refuse it by name"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Ids resolve exactly or by unique prefix; ambiguity fails closed so a
    /// `resume` never reopens a session the user didn't name.
    #[test]
    fn resolve_session_prefers_exact_then_unique_prefix() {
        let cwd = tmp_dir("resolve");
        let store = store_in(&cwd);
        seed_session(&cwd, "0000000005000-abcd0000", &[("user", "one")]);
        seed_session(&cwd, "0000000006000-abcd1111", &[("user", "two")]);
        let by = |needle: &str| resolve_session(&store, &cwd, needle).map(|s| s.transcript.id);

        assert_eq!(
            by("0000000005000-abcd0000").as_deref(),
            Some("0000000005000-abcd0000")
        );
        assert_eq!(by("0000000006").as_deref(), Some("0000000006000-abcd1111"));
        // The suffix is what the UI shows, so it resolves too — the two ids
        // here share everything but their tail.
        assert_eq!(by("abcd1111").as_deref(), Some("0000000006000-abcd1111"));
        // Shared prefix: ambiguous, so nothing is opened.
        assert!(by("00000000").is_none());
        assert!(by("nope").is_none());
        assert!(by("  ").is_none());

        let _ = std::fs::remove_dir_all(&cwd);
    }

    // ── names ────────────────────────────────────────────────────────────

    /// A name round-trips through the store and takes over the row label,
    /// while the opening prompt stays available underneath as the title.
    #[test]
    fn a_named_session_is_labelled_by_its_name() {
        let cwd = tmp_dir("named");
        let store = store_in(&cwd);
        let id = "0000000008000-abcdef01";
        seed_session(&cwd, id, &[("user", "cat README.md for me")]);
        assert_eq!(
            list_sessions(&store, &cwd)[0].label(),
            "cat README.md for me"
        );

        store.rename(id, "the readme spelunk").unwrap();
        let session = list_sessions(&store, &cwd).remove(0);
        assert_eq!(session.name.as_deref(), Some("the readme spelunk"));
        assert_eq!(session.label(), "the readme spelunk");
        assert_eq!(
            session.transcript.title, "cat README.md for me",
            "the prompt is kept"
        );
        assert_eq!(read_name(&store, id).as_deref(), Some("the readme spelunk"));

        // Clearing hands the label back to the title.
        store.rename(id, "").unwrap();
        assert_eq!(read_name(&store, id), None);
        assert_eq!(
            list_sessions(&store, &cwd)[0].label(),
            "cat README.md for me"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A name is the handle a person chose, so it resolves ahead of the id
    /// they were given — exactly, then by any part they remember.
    #[test]
    fn resolve_session_finds_a_session_by_name() {
        let cwd = tmp_dir("byname");
        let store = store_in(&cwd);
        seed_session(&cwd, "0000000001000-aaaaaaaa", &[("user", "one")]);
        seed_session(&cwd, "0000000002000-bbbbbbbb", &[("user", "two")]);
        // Listing indexes the transcripts; names need their rows.
        list_sessions(&store, &cwd);
        store
            .rename("0000000001000-aaaaaaaa", "the flaky wasm hunt")
            .unwrap();
        store
            .rename("0000000002000-bbbbbbbb", "release notes")
            .unwrap();

        let by = |needle: &str| resolve_session(&store, &cwd, needle).map(|s| s.transcript.id);
        assert_eq!(
            by("the flaky wasm hunt").as_deref(),
            Some("0000000001000-aaaaaaaa")
        );
        assert_eq!(
            by("THE FLAKY WASM HUNT").as_deref(),
            Some("0000000001000-aaaaaaaa")
        );
        assert_eq!(
            by("flaky").as_deref(),
            Some("0000000001000-aaaaaaaa"),
            "part of it"
        );
        assert_eq!(by("notes").as_deref(), Some("0000000002000-bbbbbbbb"));
        // Ids still work, and ambiguity still fails closed.
        assert_eq!(by("bbbbbbbb").as_deref(), Some("0000000002000-bbbbbbbb"));
        assert!(by("e").is_none(), "matches both names, so it names neither");

        let _ = std::fs::remove_dir_all(&cwd);
    }
}
