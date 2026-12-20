//! Explicit, user-authored local notes. Reading a missing store never creates it.
//! The session, tool and model paths do not use this module.
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};

pub const MAX_NOTE_BYTES: usize = 8192;
const MAX_NOTES_PER_SCOPE: usize = 64;
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS notes (
    scope BLOB NOT NULL, name TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY(scope, name)
) WITHOUT ROWID";

/// A global namespace is distinct from every absolute workspace path.
pub struct Scope {
    workspace: Option<PathBuf>,
}

impl Scope {
    pub const fn global() -> Self {
        Self { workspace: None }
    }

    pub fn workspace(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .context("cannot resolve notes workspace")?;
        ensure!(path.is_dir(), "notes workspace must be a directory");
        Ok(Self {
            workspace: Some(path),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }

    fn key(&self) -> Vec<u8> {
        self.path().map_or_else(Vec::new, path_key)
    }
}

#[cfg(unix)]
fn path_key(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
fn path_key(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[cfg(not(any(unix, windows)))]
fn path_key(path: &Path) -> Vec<u8> {
    path.as_os_str().as_encoded_bytes().to_vec()
}

pub fn check_name(name: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "use a 1–64 character note name: start with a letter or digit, then use letters, digits, '-' or '_'"
    );
    Ok(())
}

pub fn check_body(body: &str) -> Result<()> {
    ensure!(
        body.len() <= MAX_NOTE_BYTES,
        "note exceeds the 8192-byte limit"
    );
    ensure!(!body.trim().is_empty(), "note must not be blank");
    ensure!(
        !body
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t'),
        "note contains an unsupported control character"
    );
    Ok(())
}

/// The caller supplies the user's explicitly chosen, absolute OMS home, never
/// workspace configuration. Names are bound SQLite values, not file paths.
pub struct Store {
    database: PathBuf,
}

impl Store {
    pub fn at(home: &Path) -> Result<Self> {
        ensure!(
            home.is_absolute(),
            "set SAKANA_HOME to an absolute directory for local notes"
        );
        Ok(Self {
            database: home.join("local-notes.sqlite3"),
        })
    }

    fn open(&self, write: bool, create: bool) -> Result<Option<Connection>> {
        let parent = self.database.parent().context("missing notes directory")?;
        if create {
            let mut directory = DirBuilder::new();
            directory.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                directory.mode(0o700);
            }
            directory.create(parent)?;
            let mut file = OpenOptions::new();
            file.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                file.mode(0o600);
            }
            match file.open(&self.database) {
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
        match fs::symlink_metadata(&self.database) {
            Ok(meta) => ensure!(meta.is_file(), "notes database must be a regular file"),
            Err(err) if err.kind() == ErrorKind::NotFound && !create => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        let access = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        // SQLite's Unix NOFOLLOW also rejects parent symlinks such as macOS
        // /var. Resolve the user-selected home only, not the database entry.
        #[cfg(unix)]
        let database = parent.canonicalize()?.join("local-notes.sqlite3");
        #[cfg(not(unix))]
        let database = &self.database;
        let conn = Connection::open_with_flags(database, access | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        conn.pragma_update(None, "trusted_schema", false)?;
        Ok(Some(conn))
    }

    fn existing(&self, write: bool) -> Result<Option<Connection>> {
        let Some(conn) = self.open(write, false)? else {
            return Ok(None);
        };
        let initialized = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='notes')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        Ok(initialized.then_some(conn))
    }

    pub fn list(&self, scope: &Scope) -> Result<Vec<String>> {
        let Some(conn) = self.existing(false)? else {
            return Ok(Vec::new());
        };
        let mut stmt = conn.prepare("SELECT name FROM notes WHERE scope=?1 ORDER BY name")?;
        let names = stmt
            .query_map([scope.key()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(names)
    }

    pub fn show(&self, scope: &Scope, name: &str) -> Result<Option<String>> {
        check_name(name)?;
        let Some(conn) = self.existing(false)? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                "SELECT body FROM notes WHERE scope=?1 AND name=?2",
                params![scope.key(), name],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn set(&self, scope: &Scope, name: &str, body: &str) -> Result<()> {
        check_name(name)?;
        check_body(body)?;
        let mut conn = self.open(true, true)?.context("missing notes database")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA)?;
        let key = scope.key();
        let others: usize = tx.query_row(
            "SELECT count(*) FROM notes WHERE scope=?1 AND name<>?2",
            params![key, name],
            |row| row.get(0),
        )?;
        ensure!(
            others < MAX_NOTES_PER_SCOPE,
            "note limit reached (64 per scope); delete a note first"
        );
        tx.execute(
            "INSERT INTO notes(scope, name, body) VALUES(?1, ?2, ?3)
             ON CONFLICT(scope, name) DO UPDATE SET body=excluded.body",
            params![key, name, body],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete(&self, scope: &Scope, name: &str) -> Result<()> {
        check_name(name)?;
        if let Some(conn) = self.existing(true)? {
            if conn.execute(
                "DELETE FROM notes WHERE scope=?1 AND name=?2",
                params![scope.key(), name],
            )? != 0
            {
                return Ok(());
            }
        }
        bail!("no note with that name in the selected scope")
    }
}
