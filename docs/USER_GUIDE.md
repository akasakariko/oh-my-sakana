# Oh My Sakana User Guide

See [explicit local notes](LOCAL_NOTES.md) for optional, manually saved global and workspace notes.

[English](USER_GUIDE.md) | [日本語](USER_GUIDE_JA.md)

Oh My Sakana (OMS) is a terminal coding agent for macOS, Linux, and x86_64 Windows. Interactive `oms` sessions and headless `oms exec` runs use the same Rust core (`sakanacode-core`), skills, and WebAssembly plugins.

---

## Contents

1. [Interactive CLI (`oms` TUI)](#1-interactive-cli-oms-tui)
   - [Installation & Authentication](#installation--authentication)
   - [Starting & Resuming Sessions](#starting--resuming-sessions)
   - [Slash Commands](#slash-commands)
   - [CLI Keyboard Shortcuts](#cli-keyboard-shortcuts)
   - [Permission Modes & Sandboxing](#permission-modes--sandboxing)
2. [Headless & Scripting (`oms exec` / `-p`)](#2-headless--scripting-oms-exec---p)
   - [One-Shot Execution & Stdin Piping](#one-shot-execution--stdin-piping)
   - [JSON Event Streams & Output Files](#json-event-streams--output-files)
   - [CLI Flags Reference](#cli-flags-reference)
   - [Environment Variables & Storage Paths](#environment-variables--storage-paths)
3. [Configuration Reference (`config.toml`)](#3-configuration-reference-configtoml)
   - [Precedence Order](#precedence-order)
   - [Configuration Scopes & Paths](#configuration-scopes--paths)
   - [Supported Keys & Sections](#supported-keys--sections)
   - [Native MCP servers: configuration, approval and tool calls](MCP.md)
   - [Example Configurations](#example-configurations)

---

## 1. Interactive CLI (`oms` TUI)

### Installation & Authentication

For [prebuilt Stable OMS on macOS, Linux, or Windows](../README.md#install), use
`oms update --check` to compare versions and `oms update` to install a
newer stable release. Updates are manual. For Nightly, see the
[CLI update guide](../cli/README.md#updates).

To install or update from source:

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

Open `oms` and type `/login`. Choose **Subscription → ChatGPT** for browser
sign-in, or **API key → provider** to enter a masked key. OpenAI API, DeepSeek,
OpenCode Go, Command Code GOAT, Vercel Token Pass, and your configured endpoints appear in the menu.
Check the endpoint shown before entering a key. API login fetches only model
metadata. Use `/model` to explicitly select the destination for your next turn.
If you have a draft, press Ctrl+L to sign in without clearing or submitting it.
Use `/login renew` to open the browser even when a saved sign-in is available.
For future runs and headless use, see the [sign-in instructions](../cli/README.md#auth--environment).
An environment key takes precedence. Otherwise the picker tells you where the
key will be kept: the OS store on keychain-enabled builds, Windows Credential
Manager in the default Windows profile, an owner-only (0600) vault in the
default Unix profile, or memory for this process. Keys
are not stored in `providers.json`, prompt history, or model preferences. Set
`SAKANA_API_KEY` for the default Sakana API. For a local Responses API server, use its base URL and
model ID. Supply a key only if that server requires one.

```sh
export SAKANA_BASE_URL=http://127.0.0.1:8000/v1
export SAKANA_MODEL=your-model-id
oms doctor            # Check local settings without sending a model request
```

With a custom endpoint and no key, requests omit the `Authorization` header.
These settings also apply to headless runs and resumed sessions.

To configure [DeepSeek, OpenCode Go, or Command Code GOAT](PROVIDER_PRESETS.md)
without the interactive picker, set the matching API key in your environment.
With several providers enabled in `~/.sakana/providers.json`, use `/model` to browse models or
`/model provider/model` to switch directly. See [multiple providers](../cli/README.md#multiple-providers)
for configuration examples and how OMS handles resumed sessions.

### Starting & Resuming Sessions

```sh
oms                        # Launch interactive TUI in the current directory
oms -C /path/to/repo       # Launch interactive TUI in a specific workspace
oms resume                 # Open interactive picker of past sessions in this workspace
oms resume --last          # Reopen the most recently active session immediately
oms resume "auth refactor" # Reopen a session by its /rename title or short session ID
oms resume --last --fork   # Continue in a copy of a session (by name, ID, or --last); the original is left as it is
```

Session transcripts, tool output, attachments and archived transcripts live in the workspace's `.sakana/sessions/`. Interactive prompt history is `.sakana/history.jsonl`. Run `oms resume` in the same workspace.

OMS creates `.sakana/.gitignore` for local records when opening a session, unless the file already exists. The default patterns are `/sessions/`, `/history.jsonl`, `/relocation/` (for workspaces with relocated Sakana Code records) and `/.gitignore`. Temporary rule files (`/.oms-gitignore-*.tmp`) left by an interrupted setup are ignored too. Project config and skills remain shareable. If you maintain your own `.sakana/.gitignore`, add the patterns you want yourself. If the directory is read-only or the file cannot be created, OMS continues; check the index before committing.

From the workspace, run `git ls-files -- .sakana/sessions .sakana/history.jsonl .sakana/relocation` to list records already tracked, and `git diff --cached --name-only -- .sakana` to check what is staged. Ignore rules do not untrack files, remove earlier commits or back up local sessions. Keep `SAKANA_HOME` outside a repository: its global session index, diagnostic log and credentials are not protected by project rules.

Interactive chat uses fullscreen by default. The prompt and status stay at
the bottom while the conversation scrolls. Use the mouse wheel or Page Up /
Page Down to read history; new output does not pull you back. Ctrl+End
returns to live output. Exiting restores the shell and its scrollback. For
native terminal scrolling, selection and search, start `oms --classic`.

### Slash Commands

Type `/` in the composer to open the command palette (`↑`/`↓` to select, `Tab` to complete, `Enter` to run):

| Command | Description |
| --- | --- |
| `/help` | List all slash commands and keyboard shortcuts |
| `/btw QUESTION`, `/btw`, F6 | Ask the current provider one temporary, tool-free side question, even during a running turn. F6 keeps an existing draft; Esc or Ctrl+C closes only the side panel. It sends your typed question and up to 12 recent **activity categories**, not chat text, filenames, tool results or attachments. Include any non-sensitive details you want explained yourself. Side usage, if reported, appears in the panel, not the main counter. OMS does not save the question or answer to prompt/session history; your provider may still bill or retain the request. |
| `/status` | Show active session ID/name, model, effort, workspace, permission mode, network, and web search state |
| `/jobs`, `/jobs status ID`, `/jobs stop ID` | List active foreground Bash/PowerShell calls, check one by ID, or request its cancellation without interrupting its turn or siblings. The ID is local, not an OS PID. See [foreground shell jobs](#foreground-shell-jobs). |
| `/login` | Choose subscription or API-key sign-in |
| `/usage` | Show plan usage percentages and window/weekly reset times |
| `/model [name]` | Open the interactive model + reasoning effort picker (or switch directly) |
| `/effort [level]` | Choose a reasoning effort supported by the current model |
| `/plan [task]` | [Plan before coding](#plan-before-coding-oms) and decide when to implement |
| `/init` | [Create a project guide](#project-instructions-oms) if the workspace has no `AGENTS.md` |
| `/goal [objective]` | Set or inspect a persistent session goal; see [Session goals](#session-goals-oms) |
| `/learn [instruction]` | [Review a rule or skill before saving it](#learning-from-a-session-oms) |
| `/compact` | Compact conversation history to free up context window space |
| `/copy` | Copy the last response to the clipboard |
| `/edit [seed]` | Edit the current prompt draft in `$VISUAL` or `$EDITOR` |
| `/clear` | Clear the terminal screen **and its scrollback** (including earlier shell output), then start a fresh chat session. Saved sessions are not deleted. |
| `/resume` | Open the session picker to switch to a past session in this workspace; keep terminal scrollback |
| `/rewind` | Fork the conversation **before** the selected prompt and enter a different one. Double Esc on an empty, idle composer opens the same picker. The original remains in `/resume`, and terminal scrollback is preserved. Project files and shell side effects are not restored. Prompts inside a pending tool call cannot be used as branch points; transcripts over 32 MiB are not opened by the picker. |
| `/rewind files [on\|off]` | Inspect the last approved project `/learn` edit without restoring anything. Capture is off until enabled. |
| `/fork` | Copy the current session into a new one and continue there; the original stays in `/resume` |
| `/rename <name>` | Give the current session a memorable name for `/resume` (empty clears the name) |
| `/exit` (alias: `/quit`) | Quit OMS |

`/rewind` skips automated middleware continuations when their source was
recorded. Older logs didn't distinguish them from human prompts, so the
picker still shows unmarked inputs. After a crash, a missing tool result
remains an unknown outcome; rewinding does not rerun that tool.

To check a project rule or skill after approving a `/learn` proposal, first run
`/rewind files on`. After approval, `/rewind files` shows the reviewed change
and whether the current file still matches the bytes OMS wrote. If someone
has since edited or removed the file, the preview leaves it alone and never
prints their new text. It compares content, not permissions or file identity.

Only the **latest successful project** `/learn approve` is captured. Its bounded
reviewed base (including uncommitted text) and approved result stay in memory
for this TUI binding; there is no checkpoint file. `/rewind files off`, a
session switch, a model/permission rebind, or exit discards it. The preview is
not tied to a selected prompt; it cannot restore files. Ordinary file tools,
shell commands, global lessons, and edits made before enabling capture have no
checkpoint here.

### Foreground shell jobs

`/jobs` lists up to 64 admitted foreground calls in the live session. An
active entry means OMS is handling the invocation, not that the shell process
has started. `/jobs stop ID` requests cancellation; it does not confirm a
cancelled outcome.

`/jobs status ID` can query the last 64 observed outcomes after they leave the
active list. A numeric status comes from the monitored process, which can be
the sandbox launcher rather than the shell. A returned status does not prove
that the shell started or exited. A process can also return no exit code, or
the invocation can report failure, cancellation, or timeout. An evicted ID
or an invocation dropped before reporting an outcome has no known status.

Job status belongs to the current live agent binding, not the saved
conversation. Rebuilding that binding, such as by changing the model or
permission mode or by signing in when it switches the active agent, clears
the history even if the conversation stays open with the same ID. Resuming a
conversation does not restore its job status. A missing record does not tell
you how that call ended. IDs can repeat after OMS restarts; use only IDs from
the current live binding.

The status history contains no command text or output. Normal results stay in
the tool card. This does not run commands in the background.

### Plan before coding (OMS)

In the interactive CLI, enter `/plan` or start with a task, for example
`/plan Find out why the parser drops empty fields`. Discuss the approach in
ordinary messages. Even in full-access mode, the planner only has native
project reads and bounded literal search. It cannot run a shell, edit files,
search the web, call plugins or start subagents. OMS still saves the
conversation as usual.

After a complete proposal, use ↑/↓ and Enter to choose:

- **Implement in this session** keeps the discussion and tool results.
- **Clear context and implement in a new session** passes only the approved
  plan to a new chat in the same project. The old chat remains in `/resume`.
- **Stay in Plan mode** (default, also Esc) lets you ask for changes.

If the planner sends ordinary text instead of a standalone proposal, OMS stays
read-only. Type `/plan` to preview exactly what would be implemented. For a
single block with surrounding commentary, only the block is offered. Empty,
broken or multiple blocks can't be approved; use `/plan reformat` to ask
the planner to restate one complete proposal.

Scroll up to review a long proposal. Type `/plan` to reopen the
choices or `/plan cancel` to leave without running anything. Implementation
restores the permissions you started with, including read-only restrictions.
If OMS cannot verify the saved discussion, neither implementation choice
starts. The live plan stays available to review with `/plan` or copy with
`/copy`; retry requires a new approval.
Plan mode is interactive only: resuming a saved chat does not resume this
mode or automatically implement a proposal.

**Task checklist.** For work with several steps, OMS asks the agent to send a
checklist before starting, or when a simple request grows. Its first
`update_tasks` report appears above the prompt automatically; quick questions
need no list. An approved list in `/plan` can also start a checklist. Press
**Ctrl+T** to collapse it to a progress count or expand it again. New reports
leave a collapsed list collapsed and never change the approved instructions.
The header shows the current completed/total count, the reported active step,
and elapsed turn time while the turn is running. A green ✓ marks a completed
row, yellow ● the active row, and muted ○ a pending row (! failed, – skipped).
If review uncovers more work, the agent can reopen just the affected rows in
place. Reopening a completed step immediately reduces the count; unrelated
steps keep their order and status. Progress is agent-reported, never inferred from command output. The
next turn starts without the previous checklist.

### Project instructions (OMS)

Start `oms` in the directory you want to document (or use `oms -C <dir>`),
then enter `/init` with no arguments. If `AGENTS.md` already exists there, the
CLI skips the model call and leaves it alone.

Like [Codex's `/init`](https://developers.openai.com/codex/cli/slash-commands/),
this starts a normal model turn, not a fixed template or an `oms init` shell
command. The model inspects the project and writes a guide covering its layout,
build and test commands, and contribution conventions. Normal tool permissions
apply. In read-only mode the model is asked to show a draft instead.

Review the file before committing it. The built-in instructions loader includes
it after you review it and restart the interactive session. Inside a Git checkout, the loader also includes
approved `AGENTS.md` files from the nearest checkout root down to that directory.
More specific rules come last. A linked worktree uses its own files, not the
primary checkout's. Outside Git, only the current directory is considered.
Editing a rule requires approval on the next launch; the current interactive
process retains the text that was approved. Use `/learn` to propose rules later.

### Session goals (OMS)

In this fork's interactive CLI, try a goal with a concrete acceptance check:

```text
/goal Fix the failing parser tests, run the suite and report the results
/goal
/goal pause
/goal resume
/goal clear
```

`/goal` (or `/goal status`) shows the objective, status, latest report and run usage. The goal is saved with the session. After reopening with `oms resume`, inspect it and use `/goal resume` to continue. Clear unfinished work before replacing it. Clearing the goal does not erase chat history.

The `@oms/goal` middleware asks the model to call `update_goal` with evidence. A new progress report starts another turn. Completion, a blocker, an interruption (Esc or Ctrl+C), or missing, invalid or repeated progress stops the loop. The model reports verification; the CLI does not independently judge success. Use `/goal pause` for the next model boundary, or interrupt to stop the current request. Existing tool permissions and host continuation limits still apply.

Each start or explicit resume allows up to 8 goal turns or 32 model calls. For an optional soft token limit, start with e.g. `/goal --tokens 20000 Fix the parser tests`. The limit uses provider-reported input plus output tokens and is checked **between turns**, so one turn can exceed it. Resuming starts a fresh allowance. This command requires a tool-calling model; it is not a background job or a headless `oms exec` command.

### Learning from a session (OMS)

```text
/learn
/learn Always run vitest with --pool=forks in this project
/learn show
/learn revise Limit this rule to the integration tests
/learn approve <id>
/learn reject
```

Run `/learn` after correcting a mistake. It compares recent messages, looks for a
reusable fix, and can return **no lesson**. With an instruction, it focuses on
that request instead. Use `/learn -- <instruction>` to teach text starting with
a command word. Only the interactive CLI supports this command.

The current model receives a bounded selection of recent user/assistant text
and excerpts from existing instructions in the chosen scope. The request has
no tools or web search. Tool output and attachments are excluded. Common
credential patterns are filtered, but do not include secrets.

The CLI shows an in-memory `learning_proposal.md` preview: type, scope, reason,
target and exact change. A rule goes in the project's `AGENTS.md`; a procedure
becomes `.agents/skills/<name>/SKILL.md`. Existing skills (including those in
`.sakana/skills`) are updated in place. To target a **user skill** instead, use
`/learn --global <instruction>` (same skill directories under your home).
OMS does not load a global `AGENTS.md`.

Nothing is written until you type `/learn approve` with the preview's current ID.
`show` redisplays it, `revise` requests a new preview and ID, and `reject`
cancels or discards it. A new prompt, a session change, or an intervening file
edit invalidates the approval. Read-only sessions and protected skill directories
(including in default workspace-write mode) give a **preview only**: apply the
shown change manually if appropriate. This never changes permissions or marks the
project trusted. Reopen the CLI to refresh skill commands.

### Run and share a local command

In an idle fullscreen chat, type the first `!` yourself, add a short, single-line
command, then press Enter to review it and **F8** to run. Enter or a paste
alone never starts a process. Use `\!` to guarantee a literal leading exclamation
mark. Detected pastes and recalled prefixes are ordinary text. A very short
unbracketed paste can appear as typing and open the review, but F8 is still
required to run. Multiline commands and
attachments are refused. OMS uses this session’s native Bash or PowerShell
runner, workspace and permissions; it does not raise permissions.

Esc or Ctrl+C cancels a running command. The exit status and bounded output
appear locally as an editable result. Press F5 to share that result with the
conversation, or Ctrl+C to keep it local. Enter never shares a local result.

### CLI Keyboard Shortcuts

| Key | Action |
| --- | --- |
| `Enter` | Submit prompt (or insert newline if the line ends with `\`) |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+Enter` / `Ctrl+J` | Insert a newline without sending |
| `Up` / `Down` | Move cursor across lines in a multi-line draft, or recall previous / next prompt at the top/bottom edge |
| `Shift+Tab` | Live mode switching requires the built-in engine. From `workspace-write`, switch to `read-only`, then Plan if available. Cancel explicitly with `/plan cancel` to restore the previous mode. The next shortcut requests `workspace-write` from `read-only`, or `read-only` from `workspace-write`. Never enters `full-access`. |
| `Ctrl+L` | Open the sign-in picker when available, preserving the draft |
| `Ctrl+G` | Open the current draft in `$VISUAL` or `$EDITOR` |
| `Ctrl+O` | Open the tool call view: `/` searches calls, `n/N` step through matches, `f/r` toggle failed/running calls, and `y/Y` copy the selected command/recorded output even when folded. `End` selects the latest visible call. `Esc` clears search, then returns to chat; the turn keeps running |
| `Ctrl+Z` | Undo the last composer edit |
| `Alt+Left` / `Alt+Right` (or `Alt+B` / `Alt+F`) | Move cursor backward / forward by word |
| `Ctrl+A` / `Ctrl+E` (or `Home` / `End`) | Jump to the start / end of the line |
| `Ctrl+W` / `Alt+Backspace` | Delete word before cursor |
| `Ctrl+U` / `Ctrl+K` | Delete to start / end of line |
| `Esc` | Interrupt a running turn, close an open modal panel, or press twice to clear the composer draft |
| `Ctrl+C` | Interrupt a running turn, clear non-empty input, or press twice on empty input to quit |
| `Ctrl+D` | Interrupt a running turn, or quit immediately when composer is empty |

Tool call rows start with a right-facing `><>`. If the card has fewer than
40 columns available, or the console needs a compact marker, it shows `◆`
instead. The tool name stays in the same column as a call changes state;
failed and cancelled calls are labeled even without color.

### Permission Modes & Sandboxing

When idle, `Shift+Tab` first narrows `workspace-write` to `read-only`. From `read-only`, it opens Plan if `/plan` is available; otherwise it returns to `workspace-write`. If starting Plan fails, the current mode is unchanged: press `Shift+Tab` again to request `workspace-write`, or type `/plan` to retry. The shortcut never discards an active planner, even an empty one. Use `/plan` to review, or `/plan cancel` to return without implementing. If you entered Plan from `read-only`, the next `Shift+Tab` after cancellation requests `workspace-write`. If you typed `/plan` from `workspace-write`, cancellation restores `workspace-write`, so the next shortcut requests `read-only`. `full-access` is startup-only: the shortcut can leave it, never enter it. Live permission changes and Plan entry use only the saved conversation; temporary tool-image bytes are not carried over. A custom engine, unsettled input, an incomplete transcript, or a mismatched saved native route leaves the current session and mode unchanged. The startup permission modes are:

- **`workspace-write` (Default):** File writes and shell commands are confined to the workspace directory and temporary directories; `.git/hooks`, `.git/config`, `.cargo/config.toml`, and `.sakana` are protected from modification by file tools. Outbound network access is enabled by default (disable with `--deny-network`).
- **`read-only`:** Tools can read files but cannot write to disk; outbound network access in shell commands stays enabled (disable with `--deny-network`).
- **`full-access` (or `--yolo`):** Disables OS sandboxing completely.

Native file tools refuse reads and writes to **known credential paths** in
all three modes, even if the workspace includes your home. Confined shell
processes receive the same home-relative protection list. It includes whole
stores such as the SSH and DSH directories (regardless of the names inside),
the Codex and Claude login files, and the [platform-specific Claude Desktop
configuration](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers).
For [OpenCode](https://opencode.ai/docs/cli/providers/), the default protection
includes its configuration, legacy login file, and v2 release database and
standard SQLite sidecars. A finite set of common credential names is also
reserved at the home root, for example `auth.json`, `tokens.json`, and
`.env.production`. This does not block `project/auth.json`, `.env.example`,
or neighboring skill files. Tools that need files inside a
protected store may therefore stop working. On Linux, a confined command
may also be unable to create a new sibling directly in a directory that holds
a reserved name; an ordinary project subdirectory remains writable in
workspace-write mode. If a test or CI account places its home under
`/tmp`, this restriction also applies to the shared temp root. For programs
that honor `TMPDIR`, create a private scratch directory alongside (not
inside) that temporary home before starting OMS, and set `TMPDIR` to it.
Programs that require creating files directly under `/tmp` may still fail.

The native file tools and confined processes require the account's home to
resolve to an existing absolute directory. Without it, OMS refuses access
rather than treating the protected list as empty, including inside the
workspace. Configure a valid home for the account running OMS before retrying.

This is a path policy for known stores, not a scan for secret contents or
a guarantee about every application's custom storage. It doesn't change
OMS's own login flow. The native file-tool check is **not** an OS sandbox
for full-access commands; use a confined session for untrusted work.

On Windows, confined PowerShell requires the native process-isolation backend (MXC). If the host cannot provide it, OMS refuses the command instead of running it unconfined. Check the active backend with `oms doctor`.

On macOS, shell sandboxing uses `/usr/bin/sandbox-exec`. On Linux 6.2+, Landlock and seccomp are always enforced.

Bubblewrap (`/usr/bin/bwrap`) is required to provide the workspace-write protections. OMS does not bundle bubblewrap, so users must install it separately.

If bubblewrap is unavailable or cannot run, OMS falls back to Landlock and seccomp with reduced sandbox protection. In this mode, sensitive workspace paths such as `.git/hooks`, `.git/config`, `.cargo/config.toml`, and `.sakana` may be modified by shell commands. A warning is displayed in the TUI at startup.

Run `oms doctor` to check the active sandbox configuration.

---

## 2. Headless & Scripting (`oms exec` / `-p`)

Use `oms exec` or the `-p` / `--prompt` shorthand to run one turn non-interactively in scripts, CI pipelines, or shell pipelines.

Headless runs load repository instructions without a trust prompt. Only run them on code you trust. For untrusted code, use an isolated CI runner without access to sensitive credentials and with restricted network access. `--deny-network` limits shell commands, not OMS’s own model connection.

### One-Shot Execution & Stdin Piping

```sh
# Pass the prompt as an argument
oms exec "run cargo test and fix any failing unit tests"
oms -p "summarize the architecture of core/src/engine"

# Pipe input from stdin (omit the prompt argument or pass '-')
echo "review the current git diff for bugs" | oms -p
cat prompt.txt | oms exec -
```

In headless mode, progress and tool activity stream to `stderr` (when `stderr` is a terminal) and the final assistant response is printed to `stdout`.

The built-in engine retries each token limit once, and again after each reply it accepts, up to 8 retries per turn. On context overflow, it caps the tool results in that request at 8 KiB each. If every result is already at most 8 KiB, the cap is half the largest result, with a 1 KiB minimum. The engine retries only when this shortens the request. It keeps both ends of each shortened result and sends those results shortened until compaction replaces them. Later tool results are sent whole. If a compaction summary still overflows, the engine retries it without the oldest complete exchange, but never without the last one. The transcript stays intact.

If the provider reports `max_output_tokens` on an incomplete response, the engine discards that response and asks for a shorter answer or a smaller tool call. No local tools from the incomplete response run. If recovery is unsafe or fails, the command exits with status 1.

### JSON Event Streams & Output Files

- **Structured JSONL stream (`--json`):** Emits one JSON event per line to `stdout` covering session startup, tool invocations, streaming deltas, token usage, and turn completion:
  ```sh
  oms exec "list all public structs in core/src/lib.rs" --json
  ```
- **Save final response (`-o` / `--output-last-message <PATH>`):** Writes only the final assistant message text to `<PATH>`:
  ```sh
  oms exec "draft release notes for the last 5 commits" -o RELEASE_NOTES.md
  ```

### CLI Flags Reference

All global flags can be used with interactive `oms`, `oms resume`, or headless `oms exec` / `-p`:

| Flag | Description |
| --- | --- |
| `-p, --prompt [PROMPT]` | Run one prompt headlessly and exit (reads stdin when `PROMPT` is omitted or `-`) |
| `-C, --cwd <DIR>` (alias: `--cd`) | Set the working directory for the session |
| `--model <NAME>` | Override the model for this run (overrides `SAKANA_MODEL`) |
| `--effort <NAME>` | Override `SAKANA_REASONING_EFFORT` for this run |
| `--permission-mode <MODE>` | Sandbox mode: `read-only`, `workspace-write`, or `full-access` |
| `--yolo` | Shorthand for `--permission-mode full-access` (no sandbox) |
| `--deny-network` | Block network access inside sandboxed shell commands (in `read-only` and `workspace-write`) |
| `--no-web-search` | Disable the provider's `web_search` tool for this run |
| `--engine <ENGINE>` | Agent loop engine: `builtin` (default) or path to a Wasm engine `manifest.toml` |
| `--json` | Emit machine-readable JSONL events (`exec` / `-p`) or JSON array (`module list`) |
| `-o, --output-last-message <PATH>` | Write the final assistant message to `<PATH>` (`exec` / `-p`) |

### Environment Variables & Storage Paths

#### Environment Variables

| Variable | Description |
| --- | --- |
| `SAKANA_API_KEY` | Bearer token for model requests, required for the default API |
| `SAKANA_BASE_URL` | API base URL override (default: `https://api.sakana.ai/v1`) |
| `SAKANA_PROVIDER` | Default provider ID, such as `chatgpt` or `deepseek` |
| `SAKANA_MODEL` | Default model ID or `provider/model` |
| `SAKANA_REASONING_EFFORT` | Default reasoning effort for the selected model |
| `SAKANA_HOME` | Base directory for user config, the session index, and user skills (default: `~/.sakana`) |
| `SAKANA_THEME` | Force CLI theme palette (`dark` or `light`) |

#### User and project files (`$SAKANA_HOME` defaults to `~/.sakana`)

| Path | Purpose |
| --- | --- |
| `~/.sakana/config.toml` | User configuration (default model, `[runtime.client] web_search`, registered Wasm tool manifests) |
| `~/.sakana/credentials.json` | ChatGPT and plugin credentials on builds without the OS keychain (`0600` on Unix). |
| `<project>/.sakana/sessions/<id>.jsonl` | Conversation transcripts and event trajectories |
| `~/.sakana/skills/<name>/SKILL.md` | User-level skills loaded across all workspaces |
| `~/.agents/skills/<name>/SKILL.md` | User-level skills shared with other agents |
| `<project>/.sakana/skills/<name>/SKILL.md` | Project-level skills (override user skills of the same name) |
| `<project>/.agents/skills/<name>/SKILL.md` | Project-level skills shared through the repository |
| `<project>/AGENTS.md` | Project instructions automatically loaded into the agent's context |
| `~/.sakana/cli-log.txt` | Application and runtime diagnostic logs |

For skills with the same name, project skills take priority over user skills; within each scope, `.agents/skills` takes priority over `.sakana/skills`.

**If a linked skill is missing:** a link is not permission to open a new location. The
built-in WASI loader can read a relative link that resolves inside an existing
read-only mount. For a shared checkout outside those mounts, copy the needed skill
into one of the user skill directories above. There is no additional trusted-root
setting in this change.

Check the CLI log (the `log` line of `oms doctor`) for `skills_loader:` warnings.
It names the logical scope (for example, `project .agents/skills`) and reports a
visible but unavailable root, or a count of unavailable entries; it does not
record link targets. A root the sandbox cannot see at all is indistinguishable
from an absent optional root. A missing or unreadable declaration does not hide
readable siblings or a readable copy at lower precedence.

---

## 3. Configuration Reference (`config.toml`)

OMS supports declarative, hand-authored TOML configuration files at both the user level and project level. API keys and credentials are never stored in `config.toml`.

### Precedence Order

For settings available from more than one source, explicit CLI flags take precedence over environment variables, then the applicable config file, then built-in defaults. The config files cover different settings: the project file controls middleware activation and does not override global settings.

### Configuration Scopes & Paths

| Scope | Location | Purpose & Behavior |
| --- | --- | --- |
| **Global / User** | `~/.sakana/config.toml`<br>(or `$SAKANA_HOME/config.toml`) | Shared across all workspaces. Common settings include `[runtime.client]`, `[runtime.context]`, `[runtime.tool_activation]`, `[runtime.tool_services]`, and `[runtime.component_parameters]`. |
| **Project / Workspace** | `<workspace>/.sakana/config.toml` | Can be committed to version control. Controls `[runtime.middleware_activation]` for that workspace. Individual middleware modules are enabled unless explicitly disabled or the master switch is off. |

> **Security Note:** Do not put API keys or credentials in `config.toml`. Supply the CLI model key through the provider environment.

### Supported Keys & Sections

All configuration sections are organized under `[runtime.<section>]` tables. Saving one section preserves all sibling `[runtime.*]` sections.

| Section | Key | Type | Default | Scope | Description |
| --- | --- | --- | --- | --- | --- |
| `[runtime.client]` | `web_search` | boolean | `true` | Global | Controls whether the CLI enables the provider-side web search tool by default. Set to `false` to disable web search across CLI runs (can also be disabled per run with `--no-web-search`). |
| `[runtime.context]` | `auto_compact_tokens` | integer | Derived from model | Global | Threshold in tokens at which automatic conversation history compaction triggers. When unset, the threshold is automatically calculated from the active model's context window. |
| `[runtime.context]` | `compact_keep_recent_tokens` | integer | 0 (off) | Global | At an existing compaction, retain observed plain-text `read_file` output from the immediately preceding successfully completed live builtin turn, only if it contains an eligible file-read-only exchange and fits (including the native read's own pagination or line-truncation notices). It does not search older turns; the observed native read receipt is not proof that the whole file was read. Requires the Standard Chat codec and a strictly recognized portable event schema (xAI, Groq and Mistral use this codec; provider-specific or unknown fields, such as Groq extensions, can disable retention for a turn). Older or resumed exchanges are not newly admitted. This is an approximate size budget, capped at 4,096 and at one eighth of the trigger. Does not trigger earlier compaction. Private/native provider state, intercepted or rewritten reads, host-truncated results, interrupted, mixed-tool, or oversized exchanges are not copied. |
| `[runtime.tool_activation.modules]` | `"<module-id>"` | boolean | Module default | Global | Explicitly enable (`true`) or disable (`false`) individual tool modules by ID (e.g., `"@std/fs"`, `"@std/shell"`, `"@std/continue"`). Omitted modules keep their own default. |
| `[runtime.tool_services."<module-id>"]` | `"<service-id>"` | boolean | Manifest default | Global | Granular service toggles for multi-service modules (e.g., enabling or disabling specific Google Workspace services). |
| `[runtime.component_parameters.components."<module-id>"]` | `<parameter-name>` | string / integer / boolean | Manifest default | Global | Overrides default parameters declared under `[parameters]` in an extension manifest (e.g. `max_bytes = 40000` for `@std/output-limit`). |
| `[runtime.middleware_activation]` | `enabled` | boolean | `true` | Project | Master switch for all middleware in the workspace. Setting `enabled = false` stops all middleware from executing in this project. |
| `[runtime.middleware_activation.modules]` | `"<module-id>"` | boolean | `true` (opt-out) | Project | Per-module middleware activation in the project. Projects are opt-out: any omitted module remains enabled. Set to `false` to disable a specific middleware for this project. |

### Example Configurations

#### Global Configuration (`~/.sakana/config.toml`)

```toml
# ~/.sakana/config.toml — Global User Configuration

[runtime.client]
# Enable or disable server-side web search by default in the CLI
web_search = true

[runtime.context]
# Explicitly set the token threshold for automatic conversation compaction
auto_compact_tokens = 272000

[runtime.tool_activation.modules]
# Explicit tool module overrides
"@std/fs" = true
"@std/shell" = true
"@std/continue" = false

[runtime.component_parameters.components."@std/output-limit"]
# Override max_bytes for @std/output-limit (values below 1024 are clamped to 1024)
max_bytes = 40000
```

#### Project-Level Configuration (`<workspace>/.sakana/config.toml`)

```toml
# .sakana/config.toml — Project Configuration (committed to git)

[runtime.middleware_activation]
# Master switch for middleware in this workspace
enabled = true

[runtime.middleware_activation.modules]
# Selectively disable specific middleware for this repository
"@std/agents-md-loader" = true
"@std/read-before-write" = true
"@std/output-limit" = false
```

### Hashline editing

New sessions include `read_hashlines` and `edit_hashlines` by default. These
tools let the model edit a range without repeating the old text. They leave
`read_file`, `edit_file` and `apply_patch` unchanged.

To disable both hashline tools, add the following setting to the global
`$SAKANA_HOME/config.toml` (normally `~/.sakana/config.toml`) and start a new
session.

```toml
[runtime.tool_activation.modules]
"@std/hashline" = false
```

#### Using hashline tools

1. Call `read_hashlines` with `{"path":"example.txt"}`. The header identifies
   the snapshot of the entire file. Each row starts with a 1-based line
   number and a short check value. Use `offset` and `limit` for other pages
   (defaults 1 and 200). The 32 KiB page limit includes the header.
   A single row that cannot fit on a page returns an error.
2. Copy the snapshot and the anchors before the `|` into one
   `edit_hashlines` call. All edits refer to the original file, in any order.
   For example, a read of `example.txt` might return the following page.

```text
[snapshot cc5a1fa80166cdc894c8fda7c346dedf, 5 lines]
1#b3142b|Title
2#70e787|Old paragraph
3#424c75|Continued
4#d57384|Obsolete
5#eff4bd|Footer
```

This call inserts a blank line, replaces two lines and deletes one.

```json
{
  "path": "example.txt",
  "snapshot": "cc5a1fa80166cdc894c8fda7c346dedf",
  "edits": [
    {"op": "after", "start": "1#b3142b", "lines": [""]},
    {"start": "2#70e787", "end": "3#424c75", "lines": ["New paragraph"]},
    {"start": "4#d57384", "lines": []}
  ]
}
```

The default operation is `replace` with an inclusive, optional `end`.
Use `before` or `after` with one anchor for insertion. Supply one string per
new line without CR, LF or NUL. Use `[""]` for a blank line and `[]` to
delete. Choose distinct anchors even for repeated text.
Ranges must be disjoint and two insertions cannot share a gap.

The original and edited files must be UTF-8 text without NUL, up to 4 MiB.
Use `write_file` for a new file. For an existing empty file, call `read_file`
before `write_file`. Hashline reads do not grant a whole-file overwrite.
Normal read and write policies apply. Edits refuse read-only targets and
require actual write access to the file, not just its directory. The staged
replacement must match the original owner and access controls; hashline
refuses files with permissions or extended metadata it cannot verify or
preserve. On Linux this requires a recognized local POSIX filesystem
(ext2/3/4, XFS, Btrfs, F2FS or tmpfs); network, stacked and unknown
filesystems are refused. On macOS, files with extended attributes or resource
forks that a replacement would discard are refused. Windows requires full
128-bit file IDs for the target, stage and parent; if that identity cannot be
verified, the checked edit is refused. An ordinary editor remains
available and keeps its existing behavior. Hashline edits
preserve CRLF and the file mode. When an edit joins a bare CR and an empty LF
row, that empty row uses CRLF so the two lines do not collapse into one.

The snapshot covers the resolved path and every byte, including line endings.
A change on another page, an invalid anchor or a conflict rejects the entire
batch. Read again before retrying or making another edit. The checked edit
holds the original file lock and validates its bytes and location just
before atomic replacement. On Linux, macOS and Windows, OMS native and Wasm
file tools coordinate that publication through a directory gate, including
ordinary writes and removals. A checked edit holds that gate from staging
through publication or cleanup. It verifies that the temporary name still
identifies the private file it opened. If that check detects another entry,
it refuses to publish or remove it. A busy gate may require a retry. Checked
edits refuse to write when the gate is unavailable. On Unix an ordinary
writer without directory-read or filesystem locking support keeps its legacy
behavior; on Windows the gate is local to the logon session. An unrelated editor,
shell command or other nonparticipating writer can still change a directory entry
between the last check and its rename or removal: this is not filesystem-wide
compare-and-swap. The
gate orders file publication; it does not change how a legacy editor selects
content before its own, later write.

#### Comparing hashline and exact replacement

Run `uv run --with tiktoken scripts/hashline_bench.py cli/target/debug/oms`
after building the CLI. A scripted local Responses server drives the real
tools, first comparing the default, disabled, and enabled wire requests,
then through seven tasks covering a long range, duplicate lines, Unicode
with CRLF, insertion, deletion and two changes after the read but before
the edit. Separate concurrent file-tool tests exercise the publication gate. Each run enables
one editing format and allows one retry after a fresh read. Success requires
the expected final bytes; a mismatch makes the command fail. Retries depend
on the tool reply, not on the expected final file.

| Editing format | Success | Retries | Input tokens | Output tokens | Total tokens |
| --- | ---: | ---: | ---: | ---: | ---: |
| Exact replacement | 7/7 | 1 | 56,735 | 1,705 | 58,440 |
| Hashline | 7/7 | 2 | 63,234 | 924 | 64,158 |

In one Linux sample, replacing 80 lines used 117 output tokens with hashline and
1,193 with exact replacement. Hashline added input for line labels and
retried once more when an unrelated line changed. Counts use `o200k_base`
on compact JSON for each request's instructions, tools and input, plus the
returned calls and final text. Paths and snapshot values affect these
estimates. The script measures a fixed strategy without a live model.

<a id="read-only-code-mode-opt-in"></a>

### Read-only code mode

New sessions offer the model the read-only `code` tool outside `/plan`; no
setup or slash command is needed. To opt out, set the following in
`~/.sakana/config.toml` (or `$SAKANA_HOME/config.toml`) and start a new
session. Remove the entry to restore the default. Project config cannot
override this choice. The independent `code_edit` tool remains off by default.

```toml
[runtime.tool_activation.modules]
"@std/codemode" = false
```

Try asking OMS:
“Use code to count TODOs in the Rust files immediately under src/; show
only the counts.” The tool takes a JSON object with one `code` string, an
async JavaScript function body. For example:

```js
const paths = (await tools.ls({path: "src"})).filter(p => p.endsWith(".rs"));
return await Promise.all(paths.slice(0, 31).map(async name => ({
    name,
    lines: (await tools.grep({path: "src/" + name, pattern: "TODO"})).length
})));
```

As in [Pi's codemode](https://github.com/earendil-works/pi/blob/01ff087bc6b839e10ddb984d2d59cb1ded8a0245/packages/coding-agent/docs/codemode.md),
a fresh QuickJS guest can loop, filter and use `Promise.allSettled` to handle
individual errors. Only `text(value)` and the final return value go back to
the model on success. Ordinary calls carry no state. For a multi-step task,
the model can request working data on an individual call by passing
`{"state":"use","code":"state.values = [2,4,6]; return state.values.length"}`.
A later `{"state":"use","code":"return Math.max(...state.values)"}` returns
`6` without reloading those values. Only properties of the `state` object
are kept, as at most **8 KiB of UTF-8 JSON**. No live JS variables, functions,
tool handles, approvals, or VM instances carry over. Nested tool calls always
go through the normal checks again.

Use `{"state":"inspect"}` to return the JSON or `{"state":"reset"}` to clear it;
neither takes code. The slot exists only in this live session and is cleared on
agent/permission rebind or session end. A live middleware registration, reload,
or parameter refresh invalidates the slot and already-running state operations. Resume, fork, and other sessions start
empty. A stateful nested call audits which middleware action ran, not the raw
input or output it changed. Normal tool arguments and explicitly returned or
inspected values can enter conversation history; reset does not erase them. Failed or
cancelled scripts, oversized state, or filtered/truncated results do not commit. Overlapping stateful calls use the same snapshot only until
one commits or resets; the other returns a conflict and may be retried.
`code_edit` never receives this slot.

- `await tools.read({path})` (alias `read_file`) returns UTF-8 text.
  For a larger file, use `tools.read({path, offset: 101, limit: 8})` to get
  lines 101–108 as plain text. When either range option is present, offset
  defaults to 1 and limit to 32 (maximum 48). Past EOF returns empty text;
  scanning beyond 4 MiB or clipping a requested line fails rather than
  returning incomplete text.
  `tools.grep({path, pattern})` filters a whole file (up to 128 KiB) for a literal substring.
  `tools.ls({path: "."})` lists immediate names, with `/` on directories.
  Use `tools.ls({path, prefix})` to narrow wide listings by a literal name prefix.
  Listings must fit in 16 KiB. If a result filter changes the JSON into other
  text, the listing rejects rather than exposing the unfiltered names.
- Only relative project paths are allowed. Hidden entries, links and parent
  traversal are excluded, even with full access. The filesystem module,
  `read_file`, session policy, tool gates and result filters still apply.
  If a filter marks a file result as truncated, `read`, `read_file` and
  `grep` reject it rather than let the script treat partial data as complete.
  An intermediate read does not authorize overwriting
  the file. Code mode is unavailable in `/plan`.
- This subset does not expose shell, edits, networking, other tools, external
  modules or a Node runtime. It does not replace regular tools or subagents.
- Per invocation: 16 KiB source and 16 KiB final output (marked if truncated);
  5 seconds of execution, 16 MiB JS heap in 32 MiB WebAssembly memory; up to
  32 requests (4 concurrent), 128 KiB per unpaged file and 1,024 directory entries.
  Narrow large queries or use the ordinary paged `read_file` tool.

### Prepare one project file with Code Mode (separate opt-in)

Set `"@std/codemode-edit" = true` under the **global**
`[runtime.tool_activation.modules]` and start a new session. This adds
`code_edit`. It does not change `code`, and enabling the read-only module
alone never enables editing. Neither tool is available in plan mode.

A script may gather input and check project data in the existing isolated
guest. Return one object with a visible project-relative filename and the
complete UTF-8 contents (up to 16 KiB). For example, to generate a total:

```js
const counts = JSON.parse(await tools.read({path: "counts.json"}));
if (!Array.isArray(counts) || !counts.every(Number.isInteger)) {
    throw Error("counts.json must contain an array of integers");
}
return {path: "total.txt", content: counts.reduce((a, b) => a + b, 0) + "\n"};
```

Like [Pi’s nested tool calls](https://github.com/earendil-works/pi/blob/2f5b9b232ba0e1fc7d0669979dd67c27c81acd02/packages/coding-agent/src/extensions/codemode/tool.ts),
this uses a session tool rather than granting JavaScript direct filesystem
access. Unlike Pi’s general dispatcher, OMS submits only one final write,
and only after the script finishes successfully. OMS calls the
enabled native `write_file` with its own permission checks, middleware and
fixed project path; it returns the write result, not the proposed contents.
A denied or approval-required write does not run. When read-before-write is
active, overwriting an existing, unknown file still requires an ordinary
`read_file` call. A read inside the script cannot grant this permission.
The write counts toward the 32-call budget. The five-second deadline covers
preparation and admission; once an atomic write starts, OMS waits for its
actual result. There is no shell, test runner, network, arbitrary tool
dispatch, or multi-file transaction. Use normal tools for those workflows.

### Offline usage-report preview

Run `oms telemetry preview` to inspect a fixed, synthetic example or pipe it to
`oms telemetry validate` to check its format. Neither command collects or
sends data. See the [exact fields and privacy boundaries](TELEMETRY_PREVIEW.md).

### Local turn tracing (opt-in)

Run the same read-only task in two new sessions, with the same model and
unchanged files. For the first run explicitly disable [read-only Code Mode](#read-only-code-mode)
in your global config; for the second remove that override.
Enable tracing in each OMS process, for example:

```sh
OMS_LOCAL_TRACE=1 oms exec "Read a.txt and b.txt and report their lengths."
python3 scripts/trace_summary.py --timeline "${SAKANA_HOME:-$HOME/.sakana}"/traces/*.jsonl
```

Run the Python command from the source checkout. Each opted-in process writes
at most one randomly named JSONL file under the absolute OMS home. Each line
contains numeric session/turn/span identifiers (local to this run), a fixed
operation and outcome, and a monotonic start offset and duration in microseconds.
Sort by sequence, not file order: overlapping spans finish in different orders.
A turn row is the terminal marker and covers the other spans. A resumed process
gets fresh trace IDs; these are not transcript IDs.

Count actual Responses POST attempts, including retries and compaction model
calls. Transport backoff is timed separately; recovery retries without a backoff
are point events. Tool spans count requested top-level calls; `code_tool`
identifies `code` / `code_edit`, not each internal read. Check which tools the
model actually chose. Only terminal usage fields reported by the provider are
included, never context estimates. An absent token count is unknown, not zero.
The summary refuses exact totals for incomplete turns or missing usage.
Synchronous and asynchronous child-agent requests are both excluded; only the
parent tool span is timed. These are foreground measurements, not whole-account billing.

For a paired measurement, run the **same task** once per fresh `oms exec`
process as above, with identical input files, model and reasoning settings.
Verify the tool results and the final answer in each run. The private trace
alone cannot show whether the tools ran or the tasks did equivalent work. Use the two compact JSONL files from these runs, in order:

```sh
python3 scripts/trace_summary.py --compare plain.jsonl code.jsonl
```

This prints plain and Code Mode totals and their signed difference (Code Mode
minus plain) for model request attempts, input tokens, output tokens and
top-level ordinary/Code Mode tool attempts. Each side must contain one
complete turn that reported success. The plain trace must record an ordinary
attempt with status `ok` and no Code Mode attempt; the other must record a
Code Mode attempt with status `ok`. These are attempted requests, not proof
of execution. For example, an approval interruption or a middleware
short-circuit can produce an `ok` status without the requested tool running.
Exclude runs where the intended work did not happen. Missing provider usage
makes that particular total and its delta unknown. Retries and compaction requests count; operations
inside a batch are not extra model requests. The command only reads the two
files and never contacts a model. A pair is an observation, not a savings
estimate: repeat matched runs to see variability. The numbers from the
local mock-provider test are synthetic, not a token benchmark.

For OpenTelemetry-compatible tools, choose the local OTLP/JSON format instead:

```sh
OMS_LOCAL_TRACE=otlp oms exec "Read a.txt and b.txt and report their lengths."
# One OTLP ExportTraceServiceRequest per line; read locally, e.g. with jq.
jq -c '.resourceSpans[].scopeSpans[].spans[] | {name,startTimeUnixNano,endTimeUnixNano}' \
  "${SAKANA_HOME:-$HOME/.sakana}"/traces/otlp/*.jsonl
```

This uses the same bounded writer and the same foreground observations as the
compact format, but writes under `traces/otlp/` rather than `traces/`. A turn
is one trace, with phase spans parented to its turn span. Each process gets a
random `service.instance.id`; group sessions by that ID and the opaque
`oms.session` attribute, not by file paths or transcript IDs. Nanosecond epoch
timestamps are derived from a single clock reading at turn start plus monotonic
offsets (microsecond resolution). `oms.seq` reports start order, not file order.
Missing sequence numbers or a missing turn span indicate that the trace is
incomplete. The turn span records the first terminal notification, the one
that settles the frontend. If the engine emits another terminal notification,
an `oms.turn_terminal` point span records its later outcome without replacing
or duplicating the turn span. Provider-reported, representable counts appear as
`gen_ai.usage.input_tokens` and `gen_ai.usage.output_tokens` on model spans;
missing counts remain unknown. Use `OMS_LOCAL_TRACE=1` with the comparison
script above if you want compact numeric totals.

There is no collector, network exporter or automatic tracing via `OTEL_*`
environment variables. Without
`OMS_LOCAL_TRACE=1` or `OMS_LOCAL_TRACE=otlp` no trace directory is created. Trace records exclude
message text, tool names/arguments/results, errors, paths, repository names,
user/account IDs and credentials. This applies to these files, not to OMS's
separate session transcripts or application logs. Keep your OMS home on a local
drive outside shared or version-controlled directories. The writer drops records if
its 256-entry queue fills, the file reaches 8 MiB, or writing fails. Abrupt
exit can lose the tail. Delete old trace files when you no longer need them.


### Archive a workspace session (Linux and macOS)

Run `/archive` in the TUI and choose an idle conversation. It disappears from
`/resume` and the recent-session list. To bring it back, use `/restore` in
the same workspace, then `/resume` to continue it. Esc cancels either picker.
If the session index cannot be read, `/restore` lists archived files by
their session IDs instead of their titles. Headless resume still requires a
readable index; it never guesses a conversation from filenames.

An archive stays on disk in the **same workspace**. OMS atomically renames
the transcript without replacing another file; the original ID, workspace,
index metadata and companion files stay intact. No file copy, source
deletion or cross-device move is performed. If OMS stops during the switch,
check `/restore` and `/resume` after restarting: the operation is either
already committed or unchanged. If both names exist, OMS does not overwrite
either. This is organization, not a backup, export, or privacy feature.
