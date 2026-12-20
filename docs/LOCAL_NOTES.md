# Explicit local notes

Use `oms notes` to save a test command for one workspace or a preference you want
to look up later. The **`oms notes` commands are off by default**. Enable them in
a shell with `export OMS_LOCAL_NOTES=1` (PowerShell: `$env:OMS_LOCAL_NOTES = '1'`).
No workspace settings can opt you in. Unsetting the variable disables the
commands; any existing database and saved notes stay on disk.

```sh
# Use global for a name available in any workspace:
printf '%s\n' 'Prefer concise replies.' | oms notes set --scope global style

# Use -C for the exact working directory; its canonical location is printed
# before OMS reads the note from stdin. Reuse that directory to find it later.
printf '%s\n' 'cargo test --locked' | oms -C ./my-project notes set --scope workspace tests
oms -C ./my-project notes list
oms -C ./my-project notes show --scope workspace tests

# To edit, set the same name in the same scope again.
printf '%s\n' 'cargo test --all-targets' | oms -C ./my-project notes set --scope workspace tests
oms -C ./my-project notes delete --scope workspace tests
oms notes delete --scope global style
```

An omitted `-C` means the current directory. Workspace notes are keyed by
the exact canonical directory, not a recursive Git root; subdirectories, a
moved project and other worktrees do not share them. Global and workspace
notes with the same name coexist. `list` returns names from both scopes for
that invocation; pass `--scope global` or `--scope workspace` to limit it.
Add `--json` for machine-readable results. `show` without JSON prints only the
saved text. `set` accepts UTF-8 stdin (8 KiB maximum, CRLF normalized to LF);
each scope holds up to 64 names.

All scopes share one local SQLite file, `$SAKANA_HOME/local-notes.sqlite3`
(normally `~/.sakana/local-notes.sqlite3`). Set an **absolute** `SAKANA_HOME`
if overriding it. Scope controls what `oms notes` selects, not who can read the
file. Local processes running as your OS account, including tools that already
have file access, may be able to read the unencrypted database even when
`oms notes` is off. This feature does not change file access permissions for
tools or guarantee secrecy. Do not save credentials or other secrets.
Deleting a note removes it from the commands' results; it is not secure
erasure and does not remove backups.

Empty reads never create storage. Only explicit `set` commands save text:
no conversation history or tool output is collected, and notes are not synced
or sent as telemetry. These commands are for **manual lookup**: OMS does not
automatically insert notes into model prompts or treat them as instructions.
