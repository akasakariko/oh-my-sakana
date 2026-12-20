//! Offline CLI only: an explicit note is not a session, an agent tool or an instruction.
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use sakanacode_core::saved_notes::{check_name, Scope, Store, MAX_NOTE_BYTES};
use serde_json::{json, Value};

#[derive(Debug, Subcommand)]
pub(crate) enum NotesCommand {
    /// List names, not contents. Defaults to global notes plus this exact workspace.
    List {
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
    },
    /// Read one saved note from exactly one scope.
    Show(Target),
    /// Create or replace a note using UTF-8 text from stdin; finish with EOF.
    Set(Target),
    /// Delete one named note from exactly one scope.
    Delete(Target),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum ScopeArg {
    Global,
    Workspace,
}

#[derive(Args, Debug)]
pub(crate) struct Target {
    /// Select global (all workspaces) or workspace (this exact directory).
    #[arg(long, value_enum)]
    scope: ScopeArg,
    /// 1 to 64 ASCII letters, digits, hyphens or underscores; start with a letter or digit.
    name: String,
}

impl ScopeArg {
    fn resolve(self, cwd: Option<&Path>) -> Result<Scope> {
        match (self, cwd) {
            (Self::Global, _) => Ok(Scope::global()),
            (Self::Workspace, Some(path)) => Scope::workspace(path),
            (Self::Workspace, None) => Scope::workspace(&std::env::current_dir()?),
        }
    }
}

fn label(scope: &Scope) -> String {
    match scope.path() {
        Some(path) => format!("workspace {path:?}"),
        None => String::from("global (all workspaces)"),
    }
}

fn record(scope: &Scope, name: &str) -> Value {
    json!({
        "scope": if scope.path().is_some() { "workspace" } else { "global" },
        "workspace": scope.path().map(|path| path.to_string_lossy()),
        "name": name,
    })
}

fn list(store: &Store, requested: Option<ScopeArg>, cwd: Option<&Path>, json: bool) -> Result<()> {
    let kinds: &[ScopeArg] = match requested {
        None => &[ScopeArg::Global, ScopeArg::Workspace],
        Some(ScopeArg::Global) => &[ScopeArg::Global],
        Some(ScopeArg::Workspace) => &[ScopeArg::Workspace],
    };
    let mut records = Vec::new();
    let mut out = io::stdout().lock();
    for &kind in kinds {
        let scope = kind.resolve(cwd)?;
        for name in store.list(&scope)? {
            if json {
                records.push(record(&scope, &name));
            } else {
                writeln!(out, "{}: {name}", label(&scope))?;
            }
        }
    }
    if json {
        writeln!(out, "{}", json!(records))?;
    }
    out.flush().context("could not write note list to stdout")
}

pub(crate) fn run(cmd: NotesCommand, cwd: Option<&Path>, json: bool) -> Result<()> {
    ensure!(
        std::env::var_os("OMS_LOCAL_NOTES").as_deref() == Some(std::ffi::OsStr::new("1")),
        "local notes are disabled; explicitly set OMS_LOCAL_NOTES=1 to use them"
    );
    let home = std::env::var_os("SAKANA_HOME")
        .map(PathBuf::from)
        .or_else(sakanacode_core::project_config::global_config_dir)
        .context("cannot find a user home for local notes; set an absolute SAKANA_HOME")?;
    let store = Store::at(&home)?;
    let target = match &cmd {
        NotesCommand::List { scope } => return list(&store, *scope, cwd, json),
        NotesCommand::Show(target) | NotesCommand::Set(target) | NotesCommand::Delete(target) => {
            target
        }
    };
    check_name(&target.name)?;
    let scope = target.scope.resolve(cwd)?;
    let name = &target.name;
    let mut info = record(&scope, name);
    let message = match &cmd {
        NotesCommand::Show(_) => {
            let body = store
                .show(&scope, name)?
                .context("no note with that name in the selected scope")?;
            let mut out = io::stdout().lock();
            let written = if json {
                info["body"] = json!(body);
                writeln!(out, "{info}")
            } else {
                out.write_all(body.as_bytes())
            };
            return written
                .and_then(|()| out.flush())
                .context("could not write note to stdout");
        }
        NotesCommand::Set(_) => {
            let stdin = io::stdin();
            {
                let mut err = io::stderr().lock();
                writeln!(err, "Saving {name} to {}.", label(&scope))?;
                if stdin.is_terminal() {
                    writeln!(err, "Enter UTF-8 text, then end input with EOF; cancel to leave the note unchanged.")?;
                }
                err.flush()?;
            }
            let mut input = Vec::new();
            stdin
                .lock()
                .take(MAX_NOTE_BYTES as u64 + 1)
                .read_to_end(&mut input)
                .context("could not read note input")?;
            ensure!(
                input.len() <= MAX_NOTE_BYTES,
                "note input exceeds 8192 bytes"
            );
            // At the byte limit the bounded read may end inside a UTF-8
            // character. Report size overflow before examining text encoding.
            let input = String::from_utf8(input).context("note input must be valid UTF-8")?;
            store.set(&scope, name, &input.replace("\r\n", "\n"))?;
            "saved"
        }
        NotesCommand::Delete(_) => {
            store.delete(&scope, name)?;
            "deleted"
        }
        NotesCommand::List { .. } => unreachable!("handled above"),
    };
    let mut out = io::stdout().lock();
    if json {
        info["status"] = json!(message);
        writeln!(out, "{info}")?;
    } else {
        writeln!(out, "{message} {name} ({})", label(&scope))?;
    }
    out.flush().context("could not write note status to stdout")
}
