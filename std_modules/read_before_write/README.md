# Read-before-write enforcer middleware

An OMS WebAssembly middleware (Rust) that refuses to overwrite an existing file
the session has neither read nor written — and says why, so the model can fix it
on the next turn.

## What it does

- Hook points: `tool.after_execute` (track) and `tool.before_execute` (gate).
- **Track.** Every path a read, a write, an edit or a patch touches becomes
  *known* to the session: `{absolute path -> at_ms}` in the module's own state.
  Any read counts, a paged or shortened one included. A read that fails
  *because the file is not there* counts too — the model now knows the path is
  empty.
- **Gate.** Only a call that replaces a whole file is gated: `write_file`, a
  patch's `*** Add File:`, and the destination of a patch's move.

| target | decision |
| --- | --- |
| known to the session | allowed |
| under one of the module's roots, not on disk | allowed: the write creates it |
| on disk, never read or written here | **denied**, "read it first" |
| outside the module's roots, never read or written here | **denied**, see *Beyond the sandbox* |

- The host turns the deny reason into the tool result the model sees
  (`tool call denied by middleware @std/read-before-write: …`), so a denial is a
  correction the model can act on, not a dead end.

## What is never denied

- An in-place edit (`edit_file`, a patch's `*** Update File:`): the tool
  verifies its own anchors.
- A deletion (`*** Delete File:`).
- A write to a file that demonstrably is not there yet.
- A write to a file the session has read or written, whatever happened to it
  since: staleness is not tracked.
- A call with no recognizable path argument (see `path_keys`).
- Any tool not classified as a write.

## Beyond the sandbox

The host shows the module three roots: the session cwd, `~/.sakana` and
`~/.agents`. The tool policy can be wider than that. For a target it cannot
inspect, the module cannot tell an absent file from an existing one — WASI
reports both as `NotFound` — so absence only counts under one of those roots,
where a directory holding the path can be seen. A new file in directories that
do not exist yet is a plain creation there. Everywhere else an unknown path is
denied rather than waved through, whatever the sandbox shows above the roots:
an uninspectable target is exactly where a silent overwrite would hide.

The module names the two home directories itself, from the `home` the host
reports. If the host stops preopening one, writes there are denied until read.

That gate still has to be openable, or the model just reaches for `bash`. A read
in the same session is what opens it: content comes back, or the read fails as
missing, and either way the path is now known and the write goes through.

Making the module's filesystem view follow the active tool policy is a host
change — the preopens are chosen by the host, not the module.

## Tool classification

Classification is name-based so wasm and MCP tools can opt in without a core
change:

| kind   | matched when                                                                 |
| ------ | ---------------------------------------------------------------------------- |
| read   | `tool_name` is in `read_tools`                                               |
| write  | `tool_name` is in `write_tools`, unless the tool's declared `capabilities` carry no `fs_write` |
| edit   | `tool_name` is in `edit_tools`: an in-place edit of the `path_keys` file     |
| patch  | `tool_name` is in `patch_tools`: the V4A headers in `input` name the files   |

It has to be name-based. The declared `capabilities` reach the module at
`tool.before_execute` only, so a classifier that gated a call it could not also
record would deny that file's next write. The declaration is honoured where it
arrives, but only to *drop* the gate: a tool that declared no `fs_write` can
never write, and that direction needs no counterpart on the recording side.

Reads are deliberately list-only: a search tool is read-only but does not show
the model the file.

## Parameters

Set in `manifest.toml`; edit them without recompiling the component.

| parameter           | default                             | meaning                                          |
| ------------------- | ----------------------------------- | ------------------------------------------------ |
| `read_tools`        | `["read_file"]`                     | tools whose success means "the model saw this"   |
| `write_tools`       | `["write_file"]`                    | tools that replace a file's contents             |
| `edit_tools`        | `["edit_file"]`                     | in-place exact-replacement tools                 |
| `patch_tools`       | `["apply_patch"]`                   | tools taking a V4A patch as `input`              |
| `path_keys`         | `["path", "file_path", "filename"]` | argument names that carry the path; a call naming two different files is gated on both and records neither |
| `absent_result_markers` | `["(os error 2)", "(os error 3)"]` | endings of a failed read's message that prove the file is gone: the OS not-found codes |
| `max_tracked_files` | `128`                               | table cap; the oldest entries are evicted first  |
| `unread_message`    | see manifest                        | deny reason for an existing file never read or written here |
| `unverifiable_message` | see manifest                     | deny reason for an unknown target outside the roots |

`{path}` in any message is replaced with the absolute target path.

## Known limits

Cooperative protection for classified file tools, not universal write
enforcement:

- **`bash` is not gated, and not tracked.** `printf > file` bypasses this
  entirely, and a file `bash` created is unknown to the session: the next
  `write_file` over it is denied until it is read.
- **A subagent has its own table.** It starts empty and nothing flows back to
  the parent, so each side must read a file the other one wrote before
  overwriting it.
- **Staleness is not detected.** A file read earlier and changed since — by
  `bash`, another tool, or the user's editor — is still known, and may be
  overwritten.
- **A later handler can change the input.** `tool.before_execute` handlers are
  chained, and each sees the call as the previous one left it: a
  `tool.input.rewrite` after this module can change the path it just cleared.
  `priority = -100` puts it last by default.
- **Check-to-write race.** The target is inspected at `tool.before_execute`;
  the write happens after the gate returns.
- **A failing gate is an open gate.** Any error or timeout inside this module
  becomes "no actions", and the write proceeds. The gate only `stat`s the
  target, so its cost does not scale with the file.

## Build

OMS ships a prebuilt `read_before_write.wasm` next to `manifest.toml`.
After editing this module, follow the [component rebuild example](../../core/README.md#embedded-modules)
from the repository root. It builds this module, copies the binary into
`std_modules/read_before_write/`, and rebuilds the CLI. Building the core
alone only embeds the existing binary.

## Enable / disable in a project

Registered by the process and active by default. Its project-local switch lives
at `<project>/.sakana/config.toml`:

```toml
[runtime.middleware_activation]
enabled = true

[runtime.middleware_activation.modules]
"@std/read-before-write" = false
```

## Capabilities / security

- The manifest sets `[links] wasi = true` so the module can `stat` a write
  target. The host preopens its roots **read-only**; no write access and no
  network access are granted, and the module never reads file contents.
- Only `tool.decision` is permitted; any other action the module might emit is
  dropped by the host permission gate.
- Paths are resolved textually (`.` and `..` collapse, relative paths join the
  cwd) and whitespace is kept, as the tools keep it. Symlinks are not followed — two spellings that reach the same file
  through a link are two entries, which costs an extra read, never a lost file.
- A link whose destination is missing counts as on disk: the write would
  replace the link itself.

## Notes / limits

- State is session-local and capped at 64 KiB by the host; `max_tracked_files`
  keeps the table well inside that.
- A write denied at `tool.before_execute` never reaches `tool.after_execute`, so
  a denial leaves the table untouched.
