# Read-before-write enforcer middleware

An OMS WebAssembly middleware (Rust) that refuses to overwrite an existing file
the session has neither read nor written — and says why, so the model can fix it
on the next turn.

## Read coverage (component source)

The source uses the host's final `native_file_read_observation` on a real
native `read_file` result. Only `full` grants native replacement credit, for
the actual unambiguous path argument. A partial page, shortened or invalid
text, transformed output, a failed read or omitted metadata does not. Reading
several pages is not combined into a full receipt. V1 timestamps do not
establish full reads. This is a cooperative, session-local hint about the
model result, not a file identity, revision check, or atomic write guarantee.

A configured non-native reader can separately grant cooperative (not native)
credit on an unblocked path. Edits, patches and writes do not turn a partial
native observation into full credit. Another full native read can clear it.
The host and embedded component must both be rebuilt to ship these semantics.

| target of a whole write, patch add or move | decision |
| --- | --- |
| whole-read or cooperative credit | allowed |
| proven absent in a visible root | allowed: the write creates it |
| present or uninspectable without credit | denied |

## What is never denied

- An in-place edit (`edit_file`, a patch's `*** Update File:`): the tool
  verifies its own anchors.
- A deletion (`*** Delete File:`).
- A write to a file that demonstrably is not there yet.
- A write to a file with qualifying credit, whatever happened to it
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

A complete native read can establish credit for an existing file outside the
visible roots. A native not-found message alone does not establish absence;
the module cannot authorize creation there from that message.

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
| `read_tools`        | `["read_file"]`                     | native reader plus explicitly configured cooperative readers   |
| `write_tools`       | `["write_file"]`                    | tools that replace a file's contents             |
| `edit_tools`        | `["edit_file"]`                     | in-place exact-replacement tools                 |
| `patch_tools`       | `["apply_patch"]`                   | tools taking a V4A patch as `input`              |
| `path_keys`         | `["path", "file_path", "filename"]` | argument names that carry the path; a call naming two different files is gated on both and records neither |
| `absent_result_markers` | `["(os error 2)", "(os error 3)"]` | legacy missing-result hints for configured non-native readers only |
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
  through a link may be distinct entries. The guard does not establish filesystem identity.
- A link whose destination is missing counts as on disk: the write would
  replace the link itself.

## Notes / limits

- State is session-local and capped at 64 KiB by the host; `max_tracked_files`
  bounds entry count and oversized serialized state is dropped conservatively.
- A write denied at `tool.before_execute` never reaches `tool.after_execute`, so
  a denial leaves the table untouched.
