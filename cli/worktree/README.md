# Local working tree review

This private CLI component reads the session's workspace, not a model session
baseline. A change already present when OMS started is included. Staged compares
HEAD to the index; unstaged compares the index to raw local bytes. A path can
appear twice. No user or model is credited with the edits.

It reads ordinary SHA-1 repositories with an in-workspace Git directory, loose
and packed objects, and ordinary indexes. It never launches Git or loads Git
config, alternates, attributes, hooks, external diff/clean filters, textconv,
or remote objects. Consequently, CRLF conversions and other configured filters
can differ from Git's porcelain. Repository ignore files and info/exclude are
honored, not user-global ignore files. Linked worktrees, repositories above the
workspace, sparse/split indexes, and submodule contents are not opened.
An ordinary `git add -N` (intent-to-add) entry has no staged contents. Its
working file appears as an unstaged addition, including empty files; a missing
working file is labeled explicitly. A removal already staged for the same
HEAD path is shown independently. Non-regular or unreadable intended files
are not previewed. Other paths remain reviewable.
Unmerged index paths appear once as `conflicted`, with the stages actually
present (base, ours, theirs). No side is chosen, previewed, or written. Other
paths keep their normal staged, unstaged, or untracked comparisons. If a
conflicted path is now a directory, its untracked children are not scanned and
the view is labeled partial. A conflicted `.gitignore` likewise withholds the
affected untracked subtree until the ignore file is resolved. Missing, special,
and symlinked data are not followed outside the root.

OMS session transcripts, history, credentials, logs, traces and runtime state
are omitted under any `.sakana` directory, even if accidentally tracked.
Ordinary project config and skills remain visible. The same exclusions apply
to a custom OMS home in the workspace, including historical paths and reserved
staging names. The custom home spelling and its on-disk location are both
considered when deciding what to exclude.

Each permitted tracked file is read from the anchored workspace root. Git
index stat data is not evidence of raw-byte equality, and parent handles are
not reused across files. On Linux with `openat2`, a nested parent can be
resolved in one no-symlinks lookup; the portable walk opens each component
without following links. Both paths use the same checks on the opened file.
The UI only holds a bounded in-memory result. Limits include 128 changed entries, 256 KiB of
text per input, 192 preview lines, 16,384 index entries and directory visits,
64 MiB of packed data, and an eight-second scan budget. A limited scan is
marked partial. A tracked working file too large to compare is listed as
unreviewed, not assumed changed or clean. Unavailable repository metadata is an
error, not a clean tree.

Run the Git fixtures with the normal CLI tests, or independently with
`cargo test --manifest-path cli/worktree/Cargo.toml`.
