//! Append-only JSONL transcript.
//!
//! One file per session under `<cwd>/.sakana/sessions/<id>.jsonl`. Every
//! message the model sees is appended as one line, in order; resume and
//! replay reconstruct history from this log alone (ARCHITECTURE §6 —
//! "trajectory == messages").
//!
//! Writes are best-effort: a disk failure logs and degrades the session to
//! in-memory only, it never aborts a turn ("errors are results", §3). The log
//! is append-only — compaction (§4) appends a record (raw messages stay), it
//! never rewrites earlier lines. Resume folds at the latest compaction.

use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use cap_fs_ext::MetadataExt;
use serde::{Deserialize, Serialize};

use crate::client::message::{Message, ToolExchange};
use crate::constants::path::{SAKANA_DIR, SESSIONS_SUBDIR};
use crate::constants::session_store::{PREVIEW_LINES, SUMMARY_CHARS};
use crate::middleware::audit::MiddlewarePointAudit;
use crate::protocol::{EventMsg, QueueMessageState, UserInputPayload};
use crate::session::client::LiveEventAnnotations;

mod workspace_gitignore;
pub(crate) use workspace_gitignore::protect_workspace_records;

/// Compaction format version stamped on every compaction record, so old
/// transcripts stay replayable under the compaction logic that wrote them.
pub const COMPACTION_FORMAT_VERSION: u32 = 1;

/// Why a compaction step was taken. Recorded for audit and training credit
/// assignment; not surfaced to frontends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    /// The model-facing view crossed the auto-compaction token limit.
    Tokens,
    /// A frontend explicitly requested compaction.
    Manual,
}

impl std::str::FromStr for CompactionReason {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("tokens") {
            Ok(Self::Tokens)
        } else if s.eq_ignore_ascii_case("manual") {
            Ok(Self::Manual)
        } else {
            Err(())
        }
    }
}

/// A displayable context measurement. A seeded history estimate is never
/// recorded here; the provider-qualified key prevents reusing a different
/// model's tokenizer or window after a resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContextObservation {
    /// Provider-qualified catalog key, not credentials or request content.
    pub model: String,
    /// Latest measured prompt size, never an estimate of a replacement history.
    pub tokens: u64,
    /// Last known limit for this exact model. Zero means unknown.
    pub window: u64,
}

// Store display provenance only on the host JSONL envelope, not as part of
// a Message accepted from an extension, sent to a model, or replayed as an
// install prompt. Old records simply lack this optional field.
mod recorded_message {
    use super::Message;
    use crate::client::message::HostMessageOrigin;
    use crate::session::edit_receipt::EditReceipt;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct RowRef<'a> {
        #[serde(flatten)]
        message: &'a Message,
        #[serde(skip_serializing_if = "Option::is_none")]
        host_origin: Option<HostMessageOrigin>,
        #[serde(skip_serializing_if = "Option::is_none")]
        edit_file_receipt: Option<&'a EditReceipt>,
    }

    impl<'a> RowRef<'a> {
        fn new(message: &'a Message) -> Self {
            Self {
                message,
                host_origin: message.host_origin,
                edit_file_receipt: None,
            }
        }
    }

    #[derive(Deserialize)]
    struct Row {
        #[serde(flatten)]
        message: Message,
        #[serde(default)]
        host_origin: Option<HostMessageOrigin>,
        // Malformed/later hints must not make a readable message disappear.
        #[serde(default, deserialize_with = "present_hint")]
        edit_file_receipt: Option<serde_json::Value>,
    }

    fn present_hint<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<serde_json::Value>, D::Error> {
        serde_json::Value::deserialize(d).map(Some)
    }

    impl Row {
        fn into_message(self, original: bool) -> Message {
            let mut message = self.message;
            if message.is_user_input()
                && message.input_origin.is_user()
                && !message.is_cmd
                && message.attachments.is_empty()
                && message.tool_output_attachments.is_empty()
            {
                message.host_origin = self.host_origin;
            }
            if original
                && message.role == "tool"
                && message.tool_interruption.is_none()
                && message.exit_code.is_none_or(|code| code == 0)
            {
                message.set_edit_file_receipt(self.edit_file_receipt.map(|v| {
                    Box::new(
                        serde_json::from_value::<EditReceipt>(v).unwrap_or(EditReceipt::Withheld),
                    )
                }));
            }
            message
        }
    }

    pub(super) fn serialize<S: Serializer>(message: &Message, s: S) -> Result<S::Ok, S::Error> {
        RowRef {
            edit_file_receipt: message.edit_file_receipt(),
            ..RowRef::new(message)
        }
        .serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Message, D::Error> {
        Ok(Row::deserialize(d)?.into_message(true))
    }

    // A compaction can retain recent rows. Preserve their host origin there
    // too, without promoting edit receipts or other skipped live fields.
    pub(super) mod replacement {
        use super::{Deserialize, Deserializer, Message, Row, RowRef, Serializer};

        pub(in crate::transcript) fn serialize<S: Serializer>(
            messages: &[Message],
            s: S,
        ) -> Result<S::Ok, S::Error> {
            s.collect_seq(messages.iter().map(RowRef::new))
        }

        pub(in crate::transcript) fn deserialize<'de, D: Deserializer<'de>>(
            d: D,
        ) -> Result<Vec<Message>, D::Error> {
            Ok(Vec::<Row>::deserialize(d)?
                .into_iter()
                .map(|r| r.into_message(false))
                .collect())
        }
    }
}

/// One line in the transcript. Internally tagged so non-message records
/// (compaction steps, §4) share the same append-only log.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    /// A message in the model-facing history.
    Message {
        /// Unix epoch millis when appended.
        ts: u64,
        #[serde(flatten, with = "recorded_message")]
        message: Message,
    },
    /// A compaction step (ARCHITECTURE §4), like codex: the folded raw messages
    /// stay above it in the log; this stores the `replacement` the live history
    /// was reset to. Resume restores `replacement`, then replays later messages.
    Compaction {
        /// Unix epoch millis when appended.
        ts: u64,
        /// Handoff summary (suffix only, without the framing prefix).
        summary: String,
        /// The history the live conversation was replaced with.
        #[serde(with = "recorded_message::replacement")]
        replacement: Vec<Message>,
        /// Why compaction ran.
        reason: CompactionReason,
        /// Context tokens just before compaction (signal for training/analytics).
        tokens_before: u64,
        /// Approximate context tokens just after compaction.
        tokens_after: u64,
        /// Compaction format version this marker was produced under.
        compaction_version: u32,
    },
    /// A middleware audit step: what modules changed (or proposed and lost) at
    /// one hook-point invocation, appended in sequence with the messages it
    /// affected. Together with the adjacent messages this keeps the trajectory
    /// reconstructable — each entry stores the side the message log lacks.
    /// Replay ignores it: it never enters model-facing history.
    Middleware {
        /// Unix epoch millis when appended.
        ts: u64,
        /// The turn this invocation belonged to.
        turn_id: String,
        /// The affected tool call, for `tool.*` points.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(flatten)]
        audit: MiddlewarePointAudit,
    },
    /// The user inputs waiting in the queue, written whenever it changes.
    /// Resume restores the last one, so a crash does not lose queued input.
    /// Images are dropped, as they are for every message in the log.
    Queue {
        /// Unix epoch millis when appended.
        ts: u64,
        pending: Vec<UserInputPayload>,
    },
    /// A user input carrying this `client_message_id` was accepted. Resume
    /// rebuilds the ids, so resending one after a restart is still a no-op.
    Accepted {
        /// Unix epoch millis when appended.
        ts: u64,
        client_message_id: String,
    },
    /// A turn ended in failure: the `Error` event its clients received.
    /// Replay shows it; it never enters model-facing history.
    TurnFailed {
        /// Unix epoch millis when appended.
        ts: u64,
        /// The turn that failed.
        turn_id: String,
        message: String,
        error_code: String,
        params: serde_json::Value,
    },
    /// Token usage metrics at each turn end.
    TokenUsage {
        /// Unix epoch millis when appended.
        ts: u64,
        context_tokens: u64,
        #[serde(default)]
        context_window: u64,
        #[serde(default)]
        compact_limit: u64,
        #[serde(default)]
        last_output_tokens: u64,
        #[serde(default)]
        total_input_tokens: u64,
        #[serde(default)]
        total_output_tokens: u64,
        #[serde(default)]
        total_cached_input_tokens: u64,
    },
}

impl Record {
    /// When the record was appended, epoch millis.
    pub fn ts(&self) -> u64 {
        match self {
            Self::Message { ts, .. }
            | Self::Compaction { ts, .. }
            | Self::Middleware { ts, .. }
            | Self::Queue { ts, .. }
            | Self::Accepted { ts, .. }
            | Self::TurnFailed { ts, .. }
            | Self::TokenUsage { ts, .. } => *ts,
        }
    }

    /// Wrap a message as a record, stamping the current time.
    pub fn message(message: Message) -> Self {
        Self::Message {
            ts: now_millis(),
            message,
        }
    }

    /// Wrap a middleware point audit as a record, stamping the current time.
    pub fn middleware(turn_id: &str, call_id: Option<String>, audit: MiddlewarePointAudit) -> Self {
        Self::Middleware {
            ts: now_millis(),
            turn_id: turn_id.to_owned(),
            call_id,
            audit,
        }
    }

    /// Snapshot the queued user inputs.
    pub fn queue<'a, I>(pending: I) -> Self
    where
        I: IntoIterator<Item = &'a UserInputPayload>,
    {
        Self::Queue {
            ts: now_millis(),
            pending: pending.into_iter().cloned().collect(),
        }
    }

    /// Note an accepted input's `client_message_id`.
    pub fn accepted(client_message_id: &str) -> Self {
        Self::Accepted {
            ts: now_millis(),
            client_message_id: client_message_id.to_owned(),
        }
    }

    /// Note a turn's failure, as its `Error` event reports it.
    pub fn turn_failed(
        turn_id: &str,
        message: String,
        error_code: String,
        params: serde_json::Value,
    ) -> Self {
        Self::TurnFailed {
            ts: now_millis(),
            turn_id: turn_id.to_owned(),
            message,
            error_code,
            params,
        }
    }

    /// Note a task's settled token usage, as its `TokenUsage` event reports it.
    pub fn token_usage(
        context_tokens: u64,
        context_window: u64,
        compact_limit: u64,
        last_output_tokens: u64,
        total_input_tokens: u64,
        total_output_tokens: u64,
        total_cached_input_tokens: u64,
    ) -> Self {
        Self::TokenUsage {
            ts: now_millis(),
            context_tokens,
            context_window,
            compact_limit,
            last_output_tokens,
            total_input_tokens,
            total_output_tokens,
            total_cached_input_tokens,
        }
    }

    /// Build a compaction record (stamps time + format version). Panics if
    /// `replacement` is empty — that would wipe history on resume.
    pub fn compaction(
        summary: String,
        replacement: Vec<Message>,
        reason: CompactionReason,
        tokens_before: u64,
        tokens_after: u64,
    ) -> Self {
        assert!(
            !replacement.is_empty(),
            "compaction replacement must not be empty"
        );
        Self::Compaction {
            ts: now_millis(),
            summary,
            replacement,
            reason,
            tokens_before,
            tokens_after,
            compaction_version: COMPACTION_FORMAT_VERSION,
        }
    }
}

/// The TUI may redirect stderr to the same full filesystem as the transcript.
/// A failed diagnostic must not unwind a turn or poison the writer mutex.
pub(crate) fn diagnostic(message: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr().lock(), "{message}");
}

/// Append-only writer for one session's transcript.
///
/// The open handle holds an exclusive lock on the file until it is dropped,
/// so two processes never append to one session.
pub struct Transcript {
    writer: Mutex<Writer>,
    path: PathBuf,
    /// Another handle holds the lock: this one never writes.
    in_use: bool,
}

struct Writer {
    /// Open append handle, or `None` if the file could not be created or is
    /// locked by another handle — in which case appends are silently dropped
    /// (the session still runs in memory).
    file: Option<File>,
    /// Expected append-only length. None if a lock or any write failed, so
    /// a later caller cannot mistake an older saved prefix for the live chat.
    complete_len: Option<u64>,
}

// On Unix a forked child can briefly retain the open file description.
// Release the lock when the last transcript owner goes away, even before
// the child closes its inherited descriptor on exec.
#[cfg(unix)]
impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let _ = file.unlock();
        }
    }
}

/// A workspace-scoped index row has no corresponding transcript on disk.
#[derive(Debug)]
pub struct MissingTranscript(String);

impl std::fmt::Display for MissingTranscript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session {} has no saved transcript", self.0)
    }
}

impl Transcript {
    /// A deliberately non-persistent native host binding, not failed disk
    /// recovery. No path has been opened or will be read/written.
    pub(crate) fn native_host_memory_only() -> Self {
        Self {
            writer: Mutex::new(Writer {
                file: None,
                complete_len: None,
            }),
            path: PathBuf::new(),
            in_use: false,
        }
    }

    /// Open (creating) a writer, degrading a fresh session to memory on failure.
    pub fn open(cwd: &Path, session_id: &str) -> Self {
        match Self::try_open(cwd, session_id) {
            Ok(transcript) => transcript,
            Err(error) => {
                let path = session_file_path(cwd, session_id);
                if let TryLockError::Error(e) = &error {
                    diagnostic(format_args!(
                        "sakanacode: transcript open {}: {e}",
                        path.display()
                    ));
                }
                Self {
                    writer: Mutex::new(Writer {
                        file: None,
                        complete_len: None,
                    }),
                    path,
                    in_use: matches!(error, TryLockError::WouldBlock),
                }
            }
        }
    }

    /// Resume must own the writer before it reads history, unlike a fresh
    /// in-memory session. Never return an unlocked disk writer.
    pub(crate) fn try_open(cwd: &Path, session_id: &str) -> Result<Self, TryLockError> {
        let path = session_file_path(cwd, session_id);
        let directory = std::fs::create_dir_all(sessions_dir(cwd));
        // A session that falls back to memory may still save prompt history.
        protect_workspace_records(cwd);
        directory.map_err(TryLockError::Error)?;
        let _gate =
            crate::session_archive::active_guard(cwd, session_id).map_err(TryLockError::Error)?;
        let file = open_writer(&path)?;
        let complete_len = file.metadata().ok().map(|meta| meta.len());
        Ok(Self {
            writer: Mutex::new(Writer {
                file: Some(file),
                complete_len,
            }),
            path,
            in_use: false,
        })
    }

    /// Open an existing regular transcript without following links, taking
    /// the same exclusive writer lease as interactive clients. Read through
    /// that handle, not a second lookup which might see a replacement.
    pub(crate) fn existing(
        cwd: &Path,
        id: &str,
    ) -> Result<(
        Self,
        String,
        crate::middleware::MiddlewareState,
        cap_std::fs::Dir,
    )> {
        use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _};
        use cap_std::fs::{Dir, OpenOptions as CapOptions};
        use std::io::{Read as _, Seek as _};
        ensure!(
            !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "invalid session id"
        );
        let open_error = |e: std::io::Error| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::Error::new(e).context(MissingTranscript(id.to_owned()))
            } else {
                anyhow::Error::from(e)
            }
        };
        let dir = Dir::open_ambient_dir(cwd, cap_std::ambient_authority())
            .and_then(|dir| dir.open_dir_nofollow(SAKANA_DIR))
            .and_then(|dir| dir.open_dir_nofollow(SESSIONS_SUBDIR))
            .map_err(open_error)?;
        let name = format!("{id}.jsonl");
        ensure!(
            dir.symlink_metadata(&name).map_err(open_error)?.is_file(),
            "not a regular transcript"
        );
        let mut options = CapOptions::new();
        options.read(true).append(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
        #[cfg(windows)]
        cap_std::fs::OpenOptionsExt::share_mode(
            &mut options,
            windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ,
        );
        let file = dir.open_with(&name, &options).map_err(|e| {
            #[cfg(windows)]
            if e.raw_os_error()
                == Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32)
            {
                return anyhow::Error::new(crate::session::OpenSessionError::SessionInUse {
                    session_id: id.to_owned(),
                });
            }
            open_error(e)
        })?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "not a private regular transcript"
        );
        let mut file = file.into_std();
        #[cfg(not(windows))]
        file.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => {
                anyhow::Error::new(crate::session::OpenSessionError::SessionInUse {
                    session_id: id.to_owned(),
                })
            }
            TryLockError::Error(e) => e.into(),
        })?;
        // Another process may have opened this inode before archiving it and
        // released the lease just before our try_lock. Do not resume a stale
        // descriptor into history that is no longer named by the active path.
        let named = dir.symlink_metadata(&name).map_err(open_error)?;
        ensure!(
            named.is_file() && named.dev() == meta.dev() && named.ino() == meta.ino(),
            "the session moved before it could be resumed"
        );
        let state = read_existing_sidecars(&dir, id)?;
        file.rewind()?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let transcript = Self {
            writer: Mutex::new(Writer {
                file: Some(file),
                complete_len: Some(text.len() as u64),
            }),
            path: session_file_path(cwd, id),
            in_use: false,
        };
        Ok((transcript, text, state, dir))
    }

    /// Whether another handle, in this or another process, holds the session.
    pub const fn in_use(&self) -> bool {
        self.in_use
    }

    /// Append one record as a JSON line.
    ///
    /// Best-effort: failures log to stderr. Returns whether it was written —
    /// compaction checks this to avoid desync; message appends ignore it.
    pub fn append(&self, record: &Record) -> bool {
        self.append_with_observation(record, None)
    }

    /// Private on-disk extension. Keep the public Record enum (and every
    /// unannotated JSONL line) unchanged for existing callers.
    pub(crate) fn append_with_observation(
        &self,
        record: &Record,
        measurement: Option<&ContextObservation>,
    ) -> bool {
        #[derive(Serialize)]
        struct Observed<'a> {
            #[serde(flatten)]
            record: &'a Record,
            measurement: &'a ContextObservation,
        }
        let encoded = measurement.map_or_else(
            || serde_json::to_string(record),
            |measurement| {
                serde_json::to_string(&Observed {
                    record,
                    measurement,
                })
            },
        );
        let mut line = match encoded {
            Ok(line) => line,
            Err(e) => {
                diagnostic(format_args!("sakanacode: transcript encode failed: {e}"));
                self.writer.lock().unwrap().complete_len = None;
                return false;
            }
        };
        line.push('\n');

        let mut writer = self.writer.lock().unwrap();
        let written = writer.file.as_mut().is_some_and(|file| {
            file.write_all(line.as_bytes())
                .inspect_err(|e| {
                    diagnostic(format_args!(
                        "sakanacode: transcript write {}: {e}",
                        self.path.display()
                    ));
                })
                .is_ok()
        });
        writer.complete_len = if written {
            writer
                .complete_len
                .and_then(|len| len.checked_add(line.len() as u64))
        } else {
            None
        };
        written
    }

    /// Force appended records to disk, so a power loss costs at most what was
    /// written after the last sync. Best-effort, like `append`.
    pub fn sync(&self) -> bool {
        self.writer
            .lock()
            .unwrap()
            .file
            .as_ref()
            .is_some_and(|file| {
                file.sync_data()
                    .inspect_err(|e| {
                        diagnostic(format_args!(
                            "sakanacode: transcript sync {}: {e}",
                            self.path.display()
                        ));
                    })
                    .is_ok()
            })
    }

    /// Strict recovery check for plan approval, not ordinary best-effort logging.
    /// Read through the named file while holding the writer's exclusive lock,
    /// and reject a path that now resolves to a different file or stale prefix.
    pub(crate) fn verified_records(&self) -> Result<Vec<Record>> {
        self.verified_records_inner(false)
    }

    /// For a cross-model continuation, refuse rather than ignore unknown
    /// fields on a stored message, including nested tool and provider fields.
    pub(crate) fn verified_model_switch_records(&self) -> Result<Vec<Record>> {
        self.verified_records_inner(true)
    }

    fn verified_records_inner(&self, strict_messages: bool) -> Result<Vec<Record>> {
        use std::io::Read as _;

        let guard = self.writer.lock().unwrap();
        let len = guard
            .complete_len
            .context("the session transcript is incomplete or could not be locked")?;
        let writer = guard.file.as_ref().context("no transcript writer")?;
        writer
            .sync_data()
            .context("could not sync the planning transcript")?;
        let path = crate::pathutils::resolve_symlinks(&self.path)
            .context("could not locate the live transcript")?;
        let mut reader = crate::pathutils::open_nofollow(&path)
            .context("could not reopen the transcript for reading")?;
        // cap-std provides device/file IDs on Windows as well as Unix.
        let opened = cap_std::fs::File::from_std(writer.try_clone()?).metadata()?;
        let named = cap_std::fs::File::from_std(reader.try_clone()?).metadata()?;
        ensure!(
            opened.dev() == named.dev() && opened.ino() == named.ino(),
            "the transcript path no longer points to the live session"
        );
        ensure!(named.len() == len, "the transcript length changed");
        let mut text = String::new();
        reader
            .read_to_string(&mut text)
            .context("could not read the planning transcript")?;
        ensure!(
            text.len() as u64 == len,
            "the transcript length changed while reading"
        );
        drop(guard);
        let records = parse_records(&text)
            .map_err(|_| anyhow::anyhow!("the transcript contains a damaged record"))?;
        if strict_messages {
            for (row, record) in text.lines().filter(|s| !s.trim().is_empty()).zip(&records) {
                if matches!(record, Record::Message { .. }) {
                    ensure!(
                        serde_json::from_str::<serde_json::Value>(row)?
                            == serde_json::to_value(record)?,
                        "the transcript contains an unsupported message format"
                    );
                }
            }
        }
        Ok(records)
    }

    #[cfg(test)]
    pub(crate) fn inject_write_failure(&self) -> File {
        // Preserve the valid prefix and its lock, but make write_all fail
        // without relying on mount permissions, privileges or disk capacity.
        self.writer
            .lock()
            .unwrap()
            .file
            .replace(File::open(&self.path).unwrap())
            .unwrap()
    }

    /// Simulate transient storage failure without changing the writer's
    /// verification state when normal writes resume.
    #[cfg(test)]
    pub(crate) fn with_failed_write(&self, write: impl FnOnce()) {
        let saved = self.inject_write_failure();
        write();
        self.writer.lock().unwrap().file = Some(saved);
    }

    /// Path of the on-disk transcript (whether or not it opened successfully).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Validate a resumed session's sidecars relative to its held directory.
fn read_existing_sidecars(
    dir: &cap_std::fs::Dir,
    id: &str,
) -> Result<crate::middleware::MiddlewareState> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
    use cap_std::fs::OpenOptions as CapOptions;
    // Replay must not read a linked snapshot or append events through a
    // sidecar which does not belong to this workspace.
    let mut state = crate::middleware::MiddlewareState::new();
    for suffix in [
        "events.jsonl",
        "middleware-state.json",
        "middleware-state.json.tmp",
    ] {
        let sidecar = format!("{id}.{suffix}");
        match dir.symlink_metadata(&sidecar) {
            Ok(meta) => {
                ensure!(meta.is_file(), "invalid session sidecar: {suffix}");
                let mut options = CapOptions::new();
                options.read(true).follow(FollowSymlinks::No);
                #[cfg(unix)]
                cap_std::fs::OpenOptionsExt::custom_flags(
                    &mut options,
                    libc::O_NONBLOCK | libc::O_NOCTTY,
                );
                let f = dir.open_with(sidecar, &options)?;
                let metadata = f.metadata()?;
                ensure!(
                    metadata.is_file() && metadata.nlink() == 1,
                    "linked or invalid session sidecar: {suffix}"
                );
                if suffix == "middleware-state.json" {
                    state = serde_json::from_reader(std::io::BufReader::new(f))
                        .context("invalid middleware snapshot")?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(state)
}

/// Where `cwd`'s transcripts live.
pub fn sessions_dir(cwd: &Path) -> PathBuf {
    cwd.join(SAKANA_DIR).join(SESSIONS_SUBDIR)
}

/// Path of the transcript file for `session_id` under `cwd`.
pub fn session_file_path(cwd: &Path, session_id: &str) -> PathBuf {
    sessions_dir(cwd).join(format!("{session_id}.jsonl"))
}

/// Remove the transcript and everything beside it under the session's id,
/// the `<id>.files` directory included.
pub fn remove_session_files(cwd: &Path, session_id: &str) -> std::io::Result<()> {
    // Archived sidecars stay in place. A stale cleanup must not remove them.
    let _gate = match crate::session_archive::active_guard(cwd, session_id) {
        Ok(gate) => gate,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Ok(entries) = std::fs::read_dir(sessions_dir(cwd)) else {
        return Ok(());
    };
    let prefix = format!("{session_id}.");
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// A fresh session id: epoch millis (sortable) plus random suffix (collision-safe).
pub fn new_session_id() -> String {
    format!("{:013}-{:08x}", now_millis(), rand::random::<u32>())
}

/// The epoch millis a core session id (`<millis>-<rand>`) carries.
pub fn id_millis(id: &str) -> Option<u64> {
    id.split('-').next()?.parse().ok()
}

/// One line of a session's tail, for a conversation preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewLine {
    /// `user` or `assistant`, the only roles worth showing back.
    pub role: String,
    /// One line of that message's text, flattened and clipped.
    pub text: String,
}

/// A transcript summarized in one streaming pass: what it was about, when it
/// ran, how far it got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptSummary {
    pub id: String,
    /// Epoch millis the session started: the id's millis, else the first record's.
    pub created_ms: u64,
    /// Epoch millis of the last record.
    pub updated_ms: u64,
    /// User messages.
    pub turns: usize,
    /// The first user message, one line.
    pub title: String,
    /// The last few user/assistant lines, oldest first.
    pub preview: Vec<PreviewLine>,
    pub compacted: bool,
    /// A line will not parse. [`read_records`] is strict, so a resume would
    /// start over with an empty context; callers list it and refuse it.
    pub damaged: bool,
}

/// Summarize the transcript at `path`. `None` when the file cannot be opened;
/// unparsable lines inside it are skipped and flagged.
pub fn summarize(path: &Path) -> Option<TranscriptSummary> {
    summarize_impl(path, true, one_line)
}

/// Backfill needs the index metadata, not the discarded conversation tail.
/// Parse the same complete records as a picker summary, including damage;
/// only format user inputs while still looking for the first nonempty title.
pub(crate) fn summarize_for_index(path: &Path) -> Option<TranscriptSummary> {
    summarize_impl(path, false, one_line)
}

fn summarize_impl<F: FnMut(&str) -> String>(
    path: &Path,
    include_preview: bool,
    mut format_line: F,
) -> Option<TranscriptSummary> {
    use std::io::BufRead;

    let id = path.file_stem()?.to_str()?.to_owned();
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, File::open(path).ok()?);

    let mut created = id_millis(&id);
    let mut updated = None;
    let mut turns = 0usize;
    let mut title = String::new();
    let mut preview = std::collections::VecDeque::new();
    let mut compacted = false;
    let mut damaged = false;
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Record>(&line) else {
            damaged = true;
            continue;
        };
        let ts = record.ts();
        created.get_or_insert(ts);
        updated = Some(ts);
        match record {
            Record::Message { message, .. } => {
                let is_user = match message.role.as_str() {
                    "user" => {
                        if !message.is_user_input() {
                            continue;
                        }
                        true
                    }
                    "assistant" => false,
                    // System prompts and tool results are plumbing.
                    _ => continue,
                };
                if is_user {
                    // A turn even when it is attachments alone.
                    turns += 1;
                }
                if !include_preview && (!is_user || !title.is_empty()) {
                    continue;
                }
                let text = format_line(message.content.as_deref().unwrap_or_default());
                if is_user && title.is_empty() {
                    title.clone_from(&text);
                }
                if !include_preview || text.is_empty() {
                    continue;
                }
                if preview.len() == PREVIEW_LINES {
                    preview.pop_front();
                }
                preview.push_back(PreviewLine {
                    role: message.role,
                    text,
                });
            }
            Record::Compaction { .. } => compacted = true,
            Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => {}
        }
    }

    let created_ms = created.unwrap_or(0);
    Some(TranscriptSummary {
        id,
        created_ms,
        updated_ms: updated.unwrap_or(created_ms),
        turns,
        title,
        preview: preview.into(),
        compacted,
        damaged,
    })
}

/// Flatten a message to one clipped line: whitespace runs collapse and the
/// result is capped, so a pasted file never becomes a list row.
pub fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(SUMMARY_CHARS));
    let mut chars = 0;
    let mut gap = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            // Preserve the original word-boundary cutoff: after a whole word
            // reaches the byte budget, do not start another (also for UTF-8).
            if out.len() >= SUMMARY_CHARS {
                break;
            }
            gap = !out.is_empty();
            continue;
        }
        if gap {
            out.push(' ');
            chars += 1;
            if chars == SUMMARY_CHARS {
                break;
            }
            gap = false;
        }
        out.push(ch);
        chars += 1;
        if chars == SUMMARY_CHARS {
            break;
        }
    }
    out
}

/// Old or backfilled indices may not identify the saved destination. A
/// native marker can only rule out migration, never authorize a new route.
pub fn contains_native_messages(path: &Path) -> Result<bool> {
    Ok(records_contain_native_messages(&read_records(path)?))
}

pub(crate) fn records_contain_native_messages(records: &[Record]) -> bool {
    let native = |m: &Message| {
        m.anthropic.is_some()
            || m.response_origin
                .as_deref()
                .is_some_and(crate::providers::native_session_key)
    };
    records.iter().any(|record| match record {
        Record::Message { message, .. } => native(message),
        Record::Compaction { replacement, .. } => replacement.iter().any(native),
        Record::Middleware { .. }
        | Record::Queue { .. }
        | Record::Accepted { .. }
        | Record::TurnFailed { .. }
        | Record::TokenUsage { .. } => false,
    })
}

/// Read a transcript back into the raw, append-only record sequence.
///
/// Resume and offline replay call [`crate::session::rebuild`] on this
/// to reconstruct the live history (folding at the latest compaction).
pub fn read_records(path: &Path) -> Result<Vec<Record>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read transcript {}", path.display()))?;
    parse_records(&text)
}

/// Read the history once. Only small usage lines need their optional
/// persistence metadata decoded; legacy or malformed optional measurements
/// never hide otherwise readable messages.
pub(crate) fn read_for_resume(
    path: &Path,
    model: Option<&str>,
) -> Result<(Vec<Record>, Option<ContextObservation>)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read transcript {}", path.display()))?;
    parse_for_resume(&text, model)
}

pub(crate) fn parse_for_resume(
    text: &str,
    model: Option<&str>,
) -> Result<(Vec<Record>, Option<ContextObservation>)> {
    #[derive(Default, Deserialize)]
    struct Annotation {
        #[serde(default)]
        measurement: Option<ContextObservation>,
    }
    let mut latest = None;
    let records = parse_with(text, |record, line| {
        if matches!(record, Record::TokenUsage { .. }) {
            latest = serde_json::from_str::<Annotation>(line)
                .unwrap_or_default()
                .measurement
                .filter(|m| Some(m.model.as_str()) == model);
        } else if matches!(record, Record::Compaction { .. }) {
            latest = None;
        }
    })?;
    Ok((records, latest))
}

fn parse_records(text: &str) -> Result<Vec<Record>> {
    parse_with(text, |_, _| {})
}

fn parse_with<F: FnMut(&Record, &str)>(text: &str, mut inspect: F) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let record: Record =
            serde_json::from_str(line).with_context(|| format!("parse transcript line: {line}"))?;
        inspect(&record, line);
        records.push(record);
    }
    Ok(records)
}

/// Failed turns and compactions as events, with their log position and time.
fn conversation_marks(records: &[Record]) -> Vec<(usize, u64, EventMsg)> {
    let mut marks = Vec::new();
    for (position, record) in records.iter().enumerate() {
        match record {
            Record::TurnFailed {
                ts,
                message,
                error_code,
                params,
                ..
            } => marks.push((
                position,
                *ts,
                EventMsg::Error {
                    message: message.clone(),
                    error_code: error_code.clone(),
                    params: params.clone(),
                },
            )),
            Record::Compaction {
                ts,
                tokens_before,
                tokens_after,
                ..
            } => marks.push((
                position,
                *ts,
                EventMsg::Compacted {
                    tokens_before: u32::try_from(*tokens_before).unwrap_or(u32::MAX),
                    tokens_after: u32::try_from(*tokens_after).unwrap_or(u32::MAX),
                },
            )),
            Record::TokenUsage {
                ts,
                context_tokens,
                context_window,
                compact_limit,
                last_output_tokens,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
            } => marks.push((
                position,
                *ts,
                EventMsg::TokenUsage {
                    context_tokens: *context_tokens,
                    context_window: *context_window,
                    compact_limit: *compact_limit,
                    last_output_tokens: *last_output_tokens,
                    total_input_tokens: *total_input_tokens,
                    total_output_tokens: *total_output_tokens,
                    total_cached_input_tokens: *total_cached_input_tokens,
                },
            )),
            Record::Message { .. }
            | Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. } => {}
        }
    }
    marks
}

/// Log positions and one-based ordinals of rewindable prompts.
///
/// Never split a recorded call/output pair. Include raw prompts from before
/// compaction, not the synthetic messages in replacements.
pub fn rewind_prompt_positions(records: &[Record]) -> Vec<(usize, usize)> {
    let mut positions = Vec::new();
    let mut number = 0;
    let mut start = 0;
    let mut replacement = &[][..];

    for (end, record) in records.iter().enumerate() {
        if let Record::Compaction {
            replacement: next, ..
        } = record
        {
            // Resume also ignores an empty or hand-edited replacement.
            if !next.is_empty() {
                rewind_segment(
                    replacement,
                    records,
                    start..end,
                    &mut number,
                    &mut positions,
                );
                (replacement, start) = (next, end + 1);
            }
        }
    }
    rewind_segment(
        replacement,
        records,
        start..records.len(),
        &mut number,
        &mut positions,
    );
    positions
}

fn rewind_segment(
    replacement: &[Message],
    records: &[Record],
    range: std::ops::Range<usize>,
    number: &mut usize,
    positions: &mut Vec<(usize, usize)>,
) {
    let raw = records[range.clone()]
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            if let Record::Message { message, .. } = r {
                Some((range.start + i, message))
            } else {
                None
            }
        });
    // Resume repairs an orphaned call beside its announcement with an
    // unknown outcome. Only calls with recorded outputs stay open until the
    // actual output. Old logs cannot distinguish pre-crash steering from
    // post-resume prompts for orphaned calls, so use the same repaired view.
    let answered: HashSet<_> = replacement
        .iter()
        .chain(raw.clone().map(|(_, message)| message))
        .flat_map(Message::tool_exchanges)
        .filter_map(|item| match item {
            ToolExchange::Output(id) => Some(id),
            ToolExchange::Call(_) => None,
        })
        .collect();
    let mut pending = HashSet::new();
    for (position, message) in replacement
        .iter()
        .map(|message| (None, message))
        .chain(raw.map(|(position, message)| (Some(position), message)))
    {
        if let Some(position) = position.filter(|_| message.is_human_input()) {
            *number += 1;
            if pending.is_empty() {
                positions.push((position, *number));
            }
        }
        for item in message.tool_exchanges() {
            match item {
                ToolExchange::Call(id) if answered.contains(id) => {
                    pending.insert(id);
                }
                ToolExchange::Output(id) => {
                    pending.remove(id);
                }
                ToolExchange::Call(_) => {}
            }
        }
    }
}

/// A session as events, each with the time its record was written, for a
/// client that did not watch it live.
///
/// Every message as written, not folded at compactions: those only change
/// what the model sees.
pub fn history_events(path: &Path) -> Result<Vec<(u64, EventMsg)>> {
    project_history_events(path, |at, event, _| (at, event))
}

/// Replay terminal tool dispositions alongside the original events. Legacy
/// logs without this metadata keep their old exit-code interpretation.
pub fn history_events_with_interruptions(
    path: &Path,
) -> Result<Vec<(u64, EventMsg, Option<crate::protocol::ToolInterruption>)>> {
    project_history_events(path, |at, event, annotations| {
        (at, event, annotations.and_then(|a| a.details.interruption))
    })
}

/// Replay local display hints while keeping the public tool event and its
/// full model-facing output intact. Live-only install offers never replay.
pub fn history_events_with_annotations(
    path: &Path,
) -> Result<Vec<(u64, EventMsg, LiveEventAnnotations)>> {
    project_history_events(path, |at, event, annotations| {
        (at, event, annotations.unwrap_or_default())
    })
}

fn project_history_events<T>(
    path: &Path,
    row: impl Fn(u64, EventMsg, Option<LiveEventAnnotations>) -> T,
) -> Result<Vec<T>> {
    let records = read_records(path)?;
    let queued = records.iter().rev().find_map(|record| {
        if let Record::Queue { ts, pending } = record {
            Some((*ts, pending.clone()))
        } else {
            None
        }
    });

    let mut marks = conversation_marks(&records).into_iter().peekable();

    let mut events = Vec::new();
    for ((position, ts), mut message) in crate::session::replay_timed(records) {
        // Log order, not time: a failure and the next input can share a millisecond.
        while let Some((_, marked_at, mark)) = marks.next_if(|(mark, ..)| *mark < position) {
            events.push(row(marked_at, mark, None));
        }
        if message.is_stream_rule_correction() {
            if let Some(text) = message.content {
                events.push(row(ts, EventMsg::StreamRuleNotice { text }, None));
            }
            continue;
        }
        if message.role == "user" && !message.is_user_input() {
            continue;
        }
        let edit_file_receipt = message.take_edit_file_receipt();
        let text = message.content.filter(|text| !text.trim().is_empty());
        match message.role.as_str() {
            // A message may be attachments alone.
            "user" if text.is_some() || !message.attachments.is_empty() => {
                let input = UserInputPayload::new(text.unwrap_or_default())
                    .with_attachments(message.attachments);
                events.push(row(ts, EventMsg::UserMessage(input), None));
            }
            "assistant" => {
                // Provider searches are not function calls. Their completed
                // output items are the durable record for the Activity list;
                // the original wire indexes and text interleaving are not kept.
                for (index, item) in message.response_items.iter().enumerate() {
                    if item["type"] != "web_search_call" {
                        continue;
                    }
                    let Some(item_id) = item.get("id").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    events.push(row(
                        ts,
                        EventMsg::WebSearchCall {
                            item_id: item_id.to_owned(),
                            output_index: u32::try_from(index).unwrap_or(u32::MAX),
                            status: item
                                .get("status")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("completed")
                                .to_owned(),
                            action: item.get("action").cloned(),
                        },
                        None,
                    ));
                }
                let response_id = message.response_id;
                events.extend(
                    text.map(|text| row(ts, EventMsg::AgentMessage { text, response_id }, None)),
                );
                events.extend(message.tool_calls.into_iter().flatten().map(|call| {
                    row(
                        ts,
                        EventMsg::ToolCallBegin {
                            call_id: call.id,
                            tool: call.function.name,
                            args: call.function.arguments,
                        },
                        None,
                    )
                }));
            }
            "tool" => events.push(row(
                ts,
                EventMsg::ToolCallEnd {
                    call_id: message.tool_call_id.unwrap_or_default(),
                    output: text.unwrap_or_default(),
                    exit_code: message.exit_code,
                    images: Vec::new(),
                },
                Some(LiveEventAnnotations {
                    details: crate::session::client::EventDetails {
                        interruption: message.tool_interruption,
                        ..Default::default()
                    },
                    edit_file_receipt,
                    ..Default::default()
                }),
            )),
            // System prompts are setup, not conversation.
            _ => {}
        }
    }
    events.extend(marks.map(|(_, marked_at, mark)| row(marked_at, mark, None)));
    if let Some((ts, pending)) = queued {
        append_queued_history(&mut events, ts, pending, &row);
    }
    Ok(events)
}

fn append_queued_history<T>(
    events: &mut Vec<T>,
    ts: u64,
    pending: Vec<UserInputPayload>,
    row: &impl Fn(u64, EventMsg, Option<LiveEventAnnotations>) -> T,
) {
    for input in pending {
        let client_message_id = input.client_message_id().to_owned();
        events.push(row(ts, EventMsg::UserMessage(input), None));
        if !client_message_id.is_empty() {
            events.push(row(
                ts,
                EventMsg::QueueMessageState {
                    client_message_id,
                    state: QueueMessageState::Queued,
                },
                None,
            ));
        }
    }
}

/// Read a transcript back into the raw model-facing message history.
///
/// Non-message records (compaction steps) are skipped — this is the full
/// lossless trajectory, not the compacted view. Use [`read_records`] to also
/// recover compaction steps.
pub fn read_messages(path: &Path) -> Result<Vec<Message>> {
    Ok(read_records(path)?
        .into_iter()
        .filter_map(|record| match record {
            Record::Message { message, .. } => Some(message),
            Record::Middleware { .. }
            | Record::Compaction { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => None,
        })
        .collect())
}

/// Create the append-only file and acquire sole writer ownership before exposing it.
fn open_writer(path: &Path) -> Result<File, TryLockError> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        // Exclude other writers atomically at open, but allow readers on other
        // handles (resume, history, verified_records). LockFileEx on the data
        // itself would also deny those reads, even inside this process.
        options.share_mode(FILE_SHARE_READ).open(path).map_err(|e| {
            if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                TryLockError::WouldBlock
            } else {
                TryLockError::Error(e)
            }
        })
    }
    #[cfg(not(windows))]
    {
        // Use the same transcript lock as previous Unix clients.
        let file = options.open(path).map_err(TryLockError::Error)?;
        file.try_lock()?;
        Ok(file)
    }
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_failed_append_child(ready: &str, print_panic: &str, complete: &str) {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        // A broken fixture must not turn this regression into a false green.
        let probe = std::io::stderr().write_all(b"probe");
        #[cfg(target_os = "linux")]
        assert_eq!(probe.unwrap_err().raw_os_error(), Some(libc::ENOSPC));
        #[cfg(not(target_os = "linux"))]
        assert!(probe.is_err());

        #[cfg(target_os = "linux")]
        let mut file = OpenOptions::new().write(true).open("/dev/full").unwrap();
        #[cfg(not(target_os = "linux"))]
        let temp = tempfile::NamedTempFile::new().unwrap();
        #[cfg(not(target_os = "linux"))]
        let mut file = File::open(temp.path()).unwrap();
        let probe = file.write_all(b"probe");
        #[cfg(target_os = "linux")]
        assert_eq!(probe.unwrap_err().raw_os_error(), Some(libc::ENOSPC));
        #[cfg(not(target_os = "linux"))]
        assert!(probe.is_err());

        let tx = Transcript {
            writer: Mutex::new(Writer {
                file: Some(file),
                complete_len: Some(0),
            }),
            path: PathBuf::from("synthetic-session.jsonl"),
            in_use: false,
        };
        let record = Record::message(Message::user("fixture"));
        // The test harness may have printed its heading without a newline.
        let mark = |marker| {
            let mut out = std::io::stdout().lock();
            writeln!(out, "\n{marker}").unwrap();
            out.flush().unwrap();
        };
        mark(ready);
        let written = match catch_unwind(AssertUnwindSafe(|| tx.append(&record))) {
            Ok(written) => written,
            Err(payload) => {
                // A red baseline must be a panic from the actual stderr
                // diagnostic, not an unrelated failure during setup.
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied());
                if message.is_some_and(|s| s.starts_with("failed printing to stderr:")) {
                    mark(print_panic);
                }
                panic!("transcript append panicked");
            }
        };
        assert!(!written);
        assert_eq!(tx.writer.lock().unwrap().complete_len, None);
        mark(complete);
    }

    /// Exercise both failures inside the real append path without filling a disk
    /// or changing the test runner's stderr. Linux can simulate ENOSPC for both
    /// writes; elsewhere a read-only transcript and closed pipe model I/O failure.
    #[test]
    fn failed_append_with_unwritable_stderr() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        const CHILD: &str = "OMS_TEST_FAILED_APPEND_WITH_UNWRITABLE_STDERR";
        const READY: &str = "OMS_APPEND_FIXTURE_READY";
        const PRINT_PANIC: &str = "OMS_APPEND_STDERR_PANIC";
        const COMPLETE: &str = "OMS_APPEND_FIXTURE_COMPLETE";
        if std::env::var_os(CHILD).is_some() {
            run_failed_append_child(READY, PRINT_PANIC, COMPLETE);
            return;
        }

        #[cfg(target_os = "linux")]
        let sink = Stdio::from(OpenOptions::new().write(true).open("/dev/full").unwrap());
        #[cfg(not(target_os = "linux"))]
        let sink = {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            Stdio::from(writer)
        };
        // A disposable file avoids blocking on a full stdout pipe while
        // polling, and avoids needing to manipulate the parent's stderr.
        let output = tempfile::NamedTempFile::new().unwrap();
        let fixture_dir = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env_clear();
        #[cfg(windows)]
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", system_root);
        }
        let mut child = command
            .args([
                "--exact",
                "transcript::tests::failed_append_with_unwritable_stderr",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("TMPDIR", fixture_dir.path())
            .env("TMP", fixture_dir.path())
            .env("TEMP", fixture_dir.path())
            .stdout(output.reopen().unwrap())
            .stderr(sink)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    child.wait().unwrap();
                    panic!("isolated append fixture failed to exit before deadline");
                }
            }
        };
        let stdout = std::fs::read_to_string(output.path()).unwrap();
        let has_marker = |marker| stdout.lines().any(|line| line == marker);
        assert!(
            has_marker(READY),
            "isolated append fixture did not initialize"
        );
        assert!(
            !has_marker(PRINT_PANIC),
            "reproduced append panic while printing to unwritable stderr"
        );
        assert!(
            status.success() && has_marker(COMPLETE) && stdout.contains("1 passed"),
            "isolated append fixture did not complete"
        );
    }

    /// A second handle on a held session never writes, so two processes can
    /// not interleave one log; the lock goes with the first handle.
    fn attachment() -> crate::protocol::Attachment {
        crate::protocol::Attachment {
            name: "notes.txt".to_owned(),
            mime: "text/plain".to_owned(),
            size: 12,
            sha256: "ab".repeat(32),
            path: None,
            data_url: String::new(),
        }
    }

    #[test]
    fn only_the_host_codec_restores_correction_provenance() {
        use crate::client::message::HostMessageOrigin::StreamRuleCorrection;
        use serde_json::json;

        let message = Message::stream_rule_correction("plain cue".into());
        assert!(!message.is_user_input() && !message.is_human_input());
        let saved = serde_json::to_value(Record::message(message.clone())).unwrap();
        assert_eq!(saved["host_origin"], "stream_rule_correction");
        assert!(saved.get("input_origin").is_none());
        assert!(serde_json::to_value(&message)
            .unwrap()
            .get("host_origin")
            .is_none());
        // Even using exactly the host's spelling in a generic extension
        // message, submitted input, or middleware ID does not grant it.
        let generic: Message = serde_json::from_value(saved.clone()).unwrap();
        assert!(generic.is_human_input());
        let input: UserInputPayload = serde_json::from_value(json!({
            "text":"ordinary continuation","host_origin":"stream_rule_correction",
            "origin":{"by":"middleware","module_id":"@oms/stream-rules"}
        }))
        .unwrap();
        let ordinary = Message::user_from_input(&input);
        assert!(ordinary.is_user_input() && !ordinary.is_human_input());
        assert!(ordinary.host_origin.is_none());
        let Record::Message {
            message: decoded, ..
        } = serde_json::from_value(saved).unwrap()
        else {
            panic!("message");
        };
        assert_eq!(decoded.host_origin, Some(StreamRuleCorrection));
        let record = Record::compaction(
            "summary".into(),
            vec![ordinary, message],
            CompactionReason::Manual,
            10,
            4,
        );
        let encoded = serde_json::to_value(record).unwrap();
        assert!(encoded["replacement"][0].get("host_origin").is_none());
        let Record::Compaction { replacement, .. } = serde_json::from_value(encoded).unwrap()
        else {
            panic!("compaction");
        };
        assert!(replacement[0].is_user_input());
        assert_eq!(replacement[1].host_origin, Some(StreamRuleCorrection));
    }

    #[test]
    fn attachment_only_prompt_and_real_module_collision_preserve_live_and_backfilled_counts() {
        use crate::{agent::UiKind, session::store::SessionStore};

        let cwd = tempfile::tempdir().unwrap();
        let id = "0000000005000-abcdef00";
        let tx = Transcript::open(cwd.path(), id);
        let store = SessionStore::in_memory();
        store
            .opened(id, cwd.path(), &UiKind::Cli, None, None)
            .unwrap();
        let mut image_only = Message::user("");
        image_only.attachments.push(attachment());
        let fake = UserInputPayload::synthetic("ordinary module", "@oms/stream-rules");
        for message in [
            image_only,
            Message::stream_rule_correction("not a prompt".into()),
            Message::user("first titled human question"),
            Message::user_from_input(&fake),
        ] {
            let r = Record::message(message);
            assert!(tx.append(&r));
            store.touch(id, &r).unwrap();
        }
        let path = session_file_path(cwd.path(), id);
        let summary = summarize(&path).unwrap();
        assert_eq!(summary.turns, 3);
        assert_eq!(summary.title, "first titled human question");
        assert_eq!(
            summary
                .preview
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            ["first titled human question", "ordinary module"]
        );
        let backfill = SessionStore::in_memory();
        backfill.backfill(cwd.path()).unwrap();
        for index in [store, backfill] {
            let row = index.get(id).unwrap().unwrap();
            assert_eq!(
                (row.turns, row.title.as_str()),
                (3, "first titled human question")
            );
        }
        let events: Vec<_> = history_events(&path)
            .unwrap()
            .into_iter()
            .map(|(_, event)| event)
            .collect();
        assert!(matches!(&events[..], [
            EventMsg::UserMessage(att), EventMsg::StreamRuleNotice { text },
            EventMsg::UserMessage(human), EventMsg::UserMessage(module)
        ] if att.attachments().len() == 1 && text == "not a prompt" && human.text() == "first titled human question" && module.text() == "ordinary module"));
        let positions = rewind_prompt_positions(&read_records(&path).unwrap());
        assert_eq!(positions.len(), 2);
    }

    /// The conversation as the events a live client would have received,
    /// each at its record's time; system prompts and queue bookkeeping drop
    /// out.
    #[test]
    fn history_events_replays_the_conversation() {
        use crate::client::protocol::{FunctionCall, ToolCall};

        let before = now_millis();
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "h");
        let attachment = attachment();
        let mut asked = Message::user("list files");
        asked.attachments = vec![attachment.clone()];
        let mut listed = Message::tool_result("call_1", "a.txt");
        listed.exit_code = Some(0);
        tx.append(&Record::message(Message::system("be helpful")));
        tx.append(&Record::message(asked));
        tx.append(&Record::message(
            Message::assistant("looking").with_tool_calls([ToolCall {
                id: "call_1".to_owned(),
                kind: "function".to_owned(),
                function: FunctionCall {
                    name: "bash".to_owned(),
                    arguments: r#"{"cmd":"ls"}"#.to_owned(),
                },
            }]),
        ));
        tx.append(&Record::message(listed));
        tx.append(&Record::accepted("c1"));
        tx.append(&Record::message(
            Message::assistant("one file").with_response_id(Some("resp_1".to_owned())),
        ));

        let events = history_events(&session_file_path(cwd.path(), "h")).unwrap();
        assert!(events.iter().all(|(ts, _)| *ts >= before));
        assert_eq!(
            events.into_iter().map(|(_, msg)| msg).collect::<Vec<_>>(),
            [
                EventMsg::UserMessage(
                    UserInputPayload::new("list files").with_attachments(vec![attachment])
                ),
                EventMsg::AgentMessage {
                    text: "looking".to_owned(),
                    response_id: None,
                },
                EventMsg::ToolCallBegin {
                    call_id: "call_1".to_owned(),
                    tool: "bash".to_owned(),
                    args: r#"{"cmd":"ls"}"#.to_owned(),
                },
                EventMsg::ToolCallEnd {
                    call_id: "call_1".to_owned(),
                    output: "a.txt".to_owned(),
                    exit_code: Some(0),
                    images: Vec::new(),
                },
                EventMsg::AgentMessage {
                    text: "one file".to_owned(),
                    response_id: Some("resp_1".to_owned()),
                },
            ]
        );
    }

    /// A failed turn replays as its `Error`, between the input that failed
    /// and the next one even when all share a millisecond, and stays out of
    /// the model's history.
    #[test]
    fn history_events_replays_a_failed_turn_in_place() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "f");
        let params = serde_json::json!({ "status": 401 });
        let message = |message| Record::Message { ts: 7, message };
        tx.append(&message(Message::user("first")));
        tx.append(&Record::TurnFailed {
            ts: 7,
            turn_id: "turn-1".to_owned(),
            message: "api error 401".to_owned(),
            error_code: "llm.http.401".to_owned(),
            params: params.clone(),
        });
        tx.append(&message(Message::user("again")));
        tx.append(&message(Message::assistant("done")));

        let path = session_file_path(cwd.path(), "f");
        let events: Vec<_> = history_events(&path)
            .unwrap()
            .into_iter()
            .map(|(_, msg)| msg)
            .collect();
        assert_eq!(
            events,
            [
                EventMsg::UserMessage(UserInputPayload::new("first")),
                EventMsg::Error {
                    message: "api error 401".to_owned(),
                    error_code: "llm.http.401".to_owned(),
                    params,
                },
                EventMsg::UserMessage(UserInputPayload::new("again")),
                EventMsg::AgentMessage {
                    text: "done".to_owned(),
                    response_id: None,
                },
            ]
        );
        assert_eq!(read_messages(&path).unwrap().len(), 3);
    }

    #[test]
    fn sub_agent_reports_stay_in_model_history_but_not_in_chat_history() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "h");
        tx.append(&Record::message(Message::user("question")));
        tx.append(&Record::message(Message {
            author: Some("agent-child".to_owned()),
            ..Message::user("child report")
        }));
        tx.append(&Record::message(Message::assistant("answer")));

        let path = session_file_path(cwd.path(), "h");
        let stored = read_messages(&path).unwrap();
        assert_eq!(stored[1].author.as_deref(), Some("agent-child"));
        assert_eq!(stored[1].content.as_deref(), Some("child report"));
        assert_eq!(summarize(&path).unwrap().turns, 1);
        assert_eq!(
            history_events(&path)
                .unwrap()
                .into_iter()
                .map(|(_, msg)| msg)
                .collect::<Vec<_>>(),
            [
                EventMsg::UserMessage(UserInputPayload::new("question")),
                EventMsg::AgentMessage {
                    text: "answer".to_owned(),
                    response_id: None,
                }
            ]
        );
    }

    /// A compaction changes what the model keeps, not what was said: the
    /// replay shows the original messages. A message of attachments alone is
    /// still a message.
    #[test]
    fn history_events_keeps_what_was_said_across_compaction() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "h");
        let mut picture = Message::user("");
        picture.attachments = vec![attachment()];
        tx.append(&Record::message(Message::user("first")));
        tx.append(&Record::message(Message::assistant("one")));
        tx.append(&Record::compaction(
            "so far".to_owned(),
            vec![Message::assistant("summary")],
            CompactionReason::Tokens,
            100,
            10,
        ));
        tx.append(&Record::message(picture));
        tx.append(&Record::message(Message::assistant("two")));

        let events = history_events(&session_file_path(cwd.path(), "h")).unwrap();
        assert_eq!(
            events.into_iter().map(|(_, msg)| msg).collect::<Vec<_>>(),
            [
                EventMsg::UserMessage(UserInputPayload::new("first")),
                EventMsg::AgentMessage {
                    text: "one".to_owned(),
                    response_id: None,
                },
                EventMsg::Compacted {
                    tokens_before: 100,
                    tokens_after: 10,
                },
                EventMsg::UserMessage(
                    UserInputPayload::new("").with_attachments(vec![attachment()])
                ),
                EventMsg::AgentMessage {
                    text: "two".to_owned(),
                    response_id: None,
                },
            ]
        );
    }

    #[test]
    fn history_events_restores_provider_web_searches_from_output_items() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "search");
        tx.append(&Record::message(Message::user("find it")));
        tx.append(&Record::message(Message::assistant("Found it.").with_response_items([
            serde_json::json!({ "id": "msg_1", "type": "message" }),
            serde_json::json!({ "id": "ws_1", "type": "web_search_call", "status": "completed", "action": { "type": "search", "query": "first" } }),
            serde_json::json!({ "id": "ws_2", "type": "web_search_call", "status": "completed", "action": { "type": "search", "queries": ["second", "third"] } }),
        ])));

        let events = history_events(&session_file_path(cwd.path(), "search")).unwrap();
        assert_eq!(
            events.into_iter().map(|(_, msg)| msg).collect::<Vec<_>>(),
            [
                EventMsg::UserMessage(UserInputPayload::new("find it")),
                EventMsg::WebSearchCall {
                    item_id: "ws_1".to_owned(),
                    output_index: 1,
                    status: "completed".to_owned(),
                    action: Some(serde_json::json!({ "type": "search", "query": "first" })),
                },
                EventMsg::WebSearchCall {
                    item_id: "ws_2".to_owned(),
                    output_index: 2,
                    status: "completed".to_owned(),
                    action: Some(
                        serde_json::json!({ "type": "search", "queries": ["second", "third"] })
                    ),
                },
                EventMsg::AgentMessage {
                    text: "Found it.".to_owned(),
                    response_id: None
                },
            ]
        );
    }

    #[test]
    fn a_held_transcript_is_not_written_by_a_second_handle() {
        let cwd = tempfile::tempdir().unwrap();
        let first = Transcript::open(cwd.path(), "held");
        assert!(!first.in_use());
        let second = Transcript::open(cwd.path(), "held");
        assert!(second.in_use());
        assert!(!second.append(&Record::message(Message::user("from the second"))));
        assert!(first.append(&Record::message(Message::user("from the first"))));

        // A forked child can still hold a copy of the descriptor before exec.
        #[cfg(unix)]
        let _inherited = {
            let writer = first.writer.lock().unwrap();
            writer.file.as_ref().unwrap().try_clone().unwrap()
        };
        drop(first);
        drop(second);
        assert!(!Transcript::open(cwd.path(), "held").in_use());
        let messages = read_messages(&session_file_path(cwd.path(), "held")).unwrap();
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn sync_reports_whether_the_log_is_on_disk() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "sess-sync");
        tx.append(&Record::message(Message::user("hi")));
        assert!(tx.sync());

        // A log that could not be opened has nothing to sync.
        let blocked = cwd.path().join("blocked");
        std::fs::write(&blocked, "a file where the .sakana dir would go").unwrap();
        assert!(!Transcript::open(&blocked, "sess-sync").sync());
    }

    #[test]
    fn one_line_preserves_word_byte_and_character_cutoffs() {
        assert_eq!(one_line("  \t\n\u{3000}"), "");
        assert_eq!(one_line("  hé\t\n\u{3000}世  "), "hé 世");
        // A multibyte word can reach the byte cutoff before the scalar cap.
        let mixed = "界".repeat(SUMMARY_CHARS.div_ceil(3));
        assert_eq!(one_line(&format!("{mixed} next")), mixed);
        // A single uninterrupted paste ends exactly at the scalar cap.
        let paste = "界".repeat(SUMMARY_CHARS * 100);
        assert_eq!(one_line(&paste), "界".repeat(SUMMARY_CHARS));
        // The collapsed separator itself can be the last retained character.
        let near = "a".repeat(SUMMARY_CHARS - 1);
        assert_eq!(one_line(&format!("{near}  next")), format!("{near} "));
    }

    /// Flattened, clipped title; user turns only; the tail without plumbing;
    /// a torn line flagged, not hidden.
    #[test]
    fn summarize_reads_title_turns_tail_and_damage() {
        let cwd = tempfile::tempdir().unwrap();
        let id = "0000000007000-eeeeeeee";
        let long = "x".repeat(400);
        {
            let tx = Transcript::open(cwd.path(), id);
            tx.append(&Record::Message {
                ts: 7001,
                message: Message::system("be helpful"),
            });
            tx.append(&Record::Message {
                ts: 7002,
                message: Message::user("first line\n\nsecond   line"),
            });
            tx.append(&Record::Message {
                ts: 7003,
                message: Message::assistant(&long),
            });
            tx.append(&Record::Message {
                ts: 7004,
                message: Message::tool_result("call_1", "plumbing"),
            });
            let mut picture = Message::user("");
            picture.attachments = vec![attachment()];
            tx.append(&Record::Message {
                ts: 7005,
                message: picture,
            });
        }
        let path = session_file_path(cwd.path(), id);
        let summary = summarize(&path).unwrap();
        assert_eq!(summary.title, "first line second line");
        assert_eq!(
            (summary.created_ms, summary.updated_ms, summary.turns),
            (7000, 7005, 2)
        );
        assert_eq!(
            summary.preview.len(),
            2,
            "no system prompt, tool result or wordless message"
        );
        assert_eq!(summary.preview[1].text.chars().count(), 200);
        assert!(!summary.compacted && !summary.damaged);

        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"messa\n");
        std::fs::write(&path, text).unwrap();
        let summary = summarize(&path).unwrap();
        assert!(summary.damaged);
        assert_eq!(summary.turns, 2, "the rest of the log still counts");

        let files = sessions_dir(cwd.path()).join(format!("{id}.files"));
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("shot.png"), b"png").unwrap();
        remove_session_files(cwd.path(), id).unwrap();
        assert!(!path.exists() && !files.exists());
        remove_session_files(cwd.path(), id).unwrap();
    }

    #[test]
    fn index_summary_avoids_discarded_preview_formatting() {
        let cwd = tempfile::tempdir().unwrap();
        // Deliberately use a nonstandard ID to test first-record timestamp
        // fallback instead of deriving the creation time from its filename.
        let path = cwd.path().join("legacy.jsonl");
        let mut writer = std::io::BufWriter::new(File::create(&path).unwrap());
        let mut append = |record: Record| {
            serde_json::to_writer(&mut writer, &record).unwrap();
            writer.write_all(b"\n").unwrap();
        };
        let msg = |ts, message| Record::Message { ts, message };
        let mut attachment_only = Message::user("");
        attachment_only.attachments = vec![attachment()];
        for (ts, message) in [
            (10, Message::system("system")),
            (11, Message::assistant("assistant before title")),
            (12, Message::user("   \t\n")),
            (13, attachment_only),
            (
                14,
                Message::sub_agent("report, not a user turn", "subagent"),
            ),
            (15, Message::user("  héllo\n  世界")),
            (16, Message::tool_result("call", "tool")),
        ] {
            append(msg(ts, message));
        }
        let long = "x".repeat(512);
        for i in 0..4096 {
            append(msg(100 + i * 2, Message::user(&long)));
            append(msg(101 + i * 2, Message::assistant(&long)));
        }
        append(Record::Compaction {
            ts: 9000,
            summary: "summary".into(),
            replacement: vec![Message::user("compacted")],
            reason: CompactionReason::Tokens,
            tokens_before: 1234,
            tokens_after: 56,
            compaction_version: COMPACTION_FORMAT_VERSION,
        });
        writer
            .write_all(br#"{"type":"message","ts":"bad"}"#)
            .unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
        drop(writer);

        // Observe actual formatting calls during the identical complete JSONL
        // scan, not a timing threshold or a model of allocator internals.
        let mut full_calls = 0;
        let mut full_capacity = 0;
        let mut full = summarize_impl(&path, true, |s| {
            full_calls += 1;
            let text = one_line(s);
            full_capacity += text.capacity();
            text
        })
        .unwrap();
        assert_eq!(full, summarize(&path).unwrap());
        assert_eq!(full.title, "héllo 世界");
        assert_eq!(
            (full.created_ms, full.updated_ms, full.turns),
            (10, 9000, 4099)
        );
        assert!(full.compacted && full.damaged);
        assert_eq!(full.preview.len(), PREVIEW_LINES);
        assert_eq!(full_calls, 8196);
        full.preview.clear();

        let mut index_calls = 0;
        let mut index_capacity = 0;
        let index = summarize_impl(&path, false, |s| {
            index_calls += 1;
            let text = one_line(s);
            index_capacity += text.capacity();
            text
        })
        .unwrap();
        assert_eq!(index, full);
        assert_eq!(index, summarize_for_index(&path).unwrap());
        assert_eq!(index_calls, 3);
        // 8192 long user/assistant messages no longer each produce a
        // 200-byte preview buffer. This is aggregate returned String
        // capacity, not peak memory, allocation count, or end-to-end RSS.
        assert!(full_capacity - index_capacity >= 8192 * SUMMARY_CHARS);
        assert!(summarize_for_index(&cwd.path().join("missing.jsonl")).is_none());
        // Keep existing empty/undecodable read behavior and an all-blank
        // title indistinguishable from a full summary except for previews.
        for bytes in [
            b"".as_slice(),
            b"\xff\n".as_slice(),
            br#"{"type":"message","ts":42,"role":"user","content":"  \t "}"#.as_slice(),
        ] {
            std::fs::write(&path, bytes).unwrap();
            let mut expected = summarize(&path).unwrap();
            expected.preview.clear();
            assert_eq!(summarize_for_index(&path).unwrap(), expected);
        }
    }

    #[test]
    fn middleware_record_round_trips_and_is_not_a_message() {
        use crate::middleware::audit::{AppliedMiddlewareAction, RejectedMiddlewareAction};

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-mw";
        let tx = Transcript::open(&cwd, id);
        tx.append(&Record::message(Message::tool_result(
            "call_1",
            "compressed",
        )));
        tx.append(&Record::middleware(
            "turn-1",
            Some("call_1".to_owned()),
            MiddlewarePointAudit {
                point: "tool.after_execute".to_owned(),
                applied: vec![AppliedMiddlewareAction {
                    module_id: "@test/compress".to_owned(),
                    action: "tool.result.rewrite".to_owned(),
                    before: Some("the original giant output".to_owned()),
                    after: None,
                }],
                rejected: vec![RejectedMiddlewareAction {
                    module_id: "@test/other".to_owned(),
                    action: "tool.short_circuit".to_owned(),
                    bytes: 42,
                }],
            },
        ));

        // Fully round-trips through the jsonl, flattened fields intact.
        let path = session_file_path(&cwd, id);
        let records = read_records(&path).unwrap();
        assert_eq!(records.len(), 2);
        match &records[1] {
            Record::Middleware {
                turn_id,
                call_id,
                audit,
                ..
            } => {
                assert_eq!(turn_id, "turn-1");
                assert_eq!(call_id.as_deref(), Some("call_1"));
                assert_eq!(audit.point, "tool.after_execute");
                assert_eq!(
                    audit.applied[0].before.as_deref(),
                    Some("the original giant output")
                );
                assert_eq!(audit.rejected[0].bytes, 42);
            }
            other @ (Record::Message { .. }
            | Record::Compaction { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. }) => {
                panic!("expected middleware record, got {other:?}")
            }
        }

        // Audit-only: never surfaces as a model-facing message.
        let msgs = read_messages(&path).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, "tool");
    }

    #[test]
    fn append_then_read_round_trips_messages() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-1";
        let tx = Transcript::open(&cwd, id);
        tx.append(&Record::message(Message::system("sys")));
        tx.append(&Record::message(Message::user("hi")));
        tx.append(&Record::message(Message::tool_result("call_1", "ok")));

        let msgs = read_messages(&session_file_path(&cwd, id)).unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[1].role, "user");
        assert_eq!(msgs[1].content.as_deref(), Some("hi"));
        assert_eq!(msgs[2].role, "tool");
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("call_1"));
    }

    #[test]
    fn file_lands_under_sakanacode_sessions() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let tx = Transcript::open(&cwd, "abc");
        assert_eq!(tx.path(), cwd.join(".sakana/sessions/abc.jsonl").as_path());
        assert!(tx.path().exists());
    }

    #[test]
    fn line_is_tagged_and_timestamped() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let tx = Transcript::open(&cwd, "s");
        tx.append(&Record::message(Message::user("yo")));
        let raw = std::fs::read_to_string(session_file_path(&cwd, "s")).unwrap();
        let line = raw.lines().next().unwrap();
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["type"], "message");
        assert_eq!(v["role"], "user");
        assert_eq!(v["content"], "yo");
        assert!(v["ts"].is_number());
    }

    #[test]
    fn appends_accumulate_across_reopen() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "k";
        Transcript::open(&cwd, id).append(&Record::message(Message::user("one")));
        // A second handle (e.g. a respawned conversation) appends, never truncates.
        Transcript::open(&cwd, id).append(&Record::message(Message::user("two")));
        let msgs = read_messages(&session_file_path(&cwd, id)).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content.as_deref(), Some("one"));
        assert_eq!(msgs[1].content.as_deref(), Some("two"));
    }

    #[test]
    fn compaction_record_round_trips_and_is_skipped_by_read_messages() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "c";
        let tx = Transcript::open(&cwd, id);
        tx.append(&Record::message(Message::system("sys")));
        tx.append(&Record::message(Message::user("u1")));
        let replacement = vec![Message::system("sys"), Message::user("did the work")];
        tx.append(&Record::compaction(
            "did the work".to_owned(),
            replacement,
            CompactionReason::Tokens,
            1234,
            56,
        ));

        // read_records keeps the compaction step verbatim.
        let records = read_records(&session_file_path(&cwd, id)).unwrap();
        assert_eq!(records.len(), 3);
        match &records[2] {
            Record::Compaction {
                summary,
                replacement,
                reason,
                tokens_before,
                tokens_after,
                compaction_version,
                ..
            } => {
                assert_eq!(summary, "did the work");
                assert_eq!(replacement.len(), 2);
                assert_eq!(replacement[1].content.as_deref(), Some("did the work"));
                assert_eq!(*reason, CompactionReason::Tokens);
                assert_eq!(*tokens_before, 1234);
                assert_eq!(*tokens_after, 56);
                assert_eq!(*compaction_version, COMPACTION_FORMAT_VERSION);
            }
            other @ (Record::Message { .. }
            | Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. }) => {
                panic!("expected compaction, got {other:?}")
            }
        }

        // read_messages drops it: the raw trajectory is messages only.
        let msgs = read_messages(&session_file_path(&cwd, id)).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].content.as_deref(), Some("u1"));
    }

    #[test]
    fn token_usage_record_replays_in_history_events_and_is_not_a_message() {
        let cwd = tempfile::tempdir().unwrap();
        let id = "u";
        let tx = Transcript::open(cwd.path(), id);
        tx.append(&Record::message(Message::user("hi")));
        tx.append(&Record::message(Message::assistant("hello")));
        tx.append(&Record::token_usage(
            1_500, 128_000, 108_800, 50, 2_500, 250, 1_200,
        ));

        let path = session_file_path(cwd.path(), id);
        let events: Vec<_> = history_events(&path)
            .unwrap()
            .into_iter()
            .map(|(_, msg)| msg)
            .collect();
        assert_eq!(
            events,
            [
                EventMsg::UserMessage(UserInputPayload::new("hi")),
                EventMsg::AgentMessage {
                    text: "hello".to_owned(),
                    response_id: None,
                },
                EventMsg::TokenUsage {
                    context_tokens: 1_500,
                    context_window: 128_000,
                    compact_limit: 108_800,
                    last_output_tokens: 50,
                    total_input_tokens: 2_500,
                    total_output_tokens: 250,
                    total_cached_input_tokens: 1_200,
                },
            ]
        );
        assert_eq!(read_messages(&path).unwrap().len(), 2);
    }

    #[test]
    fn new_session_id_is_unique_and_sortable() {
        let a = new_session_id();
        let b = new_session_id();
        assert_ne!(a, b);
        // Millis prefix keeps ids lexicographically time-ordered.
        assert!(a.len() >= 13 && a.contains('-'));
    }
    /// A transcript as an older release wrote it: messages carry only the
    /// fields that existed then (no `response_origin`, no
    /// `tool_interruption`), and a token-usage line has just
    /// `context_tokens`. Upgrading must replay the whole history, fold the
    /// compaction, and default the fields added since.
    #[test]
    fn legacy_transcript_lines_still_replay() {
        let cwd = tempfile::tempdir().unwrap();
        let path = session_file_path(cwd.path(), "legacy");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"message\",\"ts\":1000,\"role\":\"system\",\"content\":\"be helpful\"}\n",
                "{\"type\":\"message\",\"ts\":1001,\"role\":\"user\",\"content\":\"fix the bug\"}\n",
                "{\"type\":\"message\",\"ts\":1002,\"role\":\"assistant\",\"tool_calls\":[{\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}\n",
                "{\"type\":\"message\",\"ts\":1003,\"role\":\"tool\",\"content\":\"file body\",\"tool_call_id\":\"call_1\"}\n",
                "{\"type\":\"token_usage\",\"ts\":1004,\"context_tokens\":4200}\n",
                "{\"type\":\"compaction\",\"ts\":1005,\"summary\":\"fixed it\",\"replacement\":[{\"role\":\"user\",\"content\":\"summary: fixed it\"}],\"reason\":\"tokens\",\"tokens_before\":9000,\"tokens_after\":120,\"compaction_version\":1}\n",
                "{\"type\":\"message\",\"ts\":1006,\"role\":\"user\",\"content\":\"and the tests?\"}\n",
                "{\"type\":\"accepted\",\"ts\":1007,\"client_message_id\":\"m-1\"}\n",
            ),
        )
        .unwrap();

        let records = read_records(&path).unwrap();
        assert_eq!(records.len(), 8);
        let usage = records.iter().find_map(|r| {
            if let Record::TokenUsage {
                context_tokens,
                context_window,
                total_input_tokens,
                ..
            } = r
            {
                Some((*context_tokens, *context_window, *total_input_tokens))
            } else {
                None
            }
        });
        assert_eq!(usage, Some((4200, 0, 0)), "fields added later default");

        let messages = read_messages(&path).unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[1].content.as_deref(), Some("fix the bug"));
        assert_eq!(
            messages[2].tool_calls.as_ref().unwrap()[0].function.name,
            "read_file"
        );
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_1"));

        // Resume folds at the compaction: replacement + what came after.
        let resumed = crate::session::rebuild(records);
        let texts: Vec<_> = resumed
            .iter()
            .filter_map(|m| m.content.as_deref())
            .collect();
        assert_eq!(texts, ["summary: fixed it", "and the tests?"]);
    }
}
