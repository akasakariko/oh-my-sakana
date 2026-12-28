# oms

`oms` is the [Oh My Sakana](../README.md) terminal frontend for [sakanacode-core](../core/README.md). The core
library runs in-process and owns the agent logic.

See the **[CLI user guide](../docs/USER_GUIDE.md#1-interactive-cli-oms-tui)**
for a walkthrough or [Support](../SUPPORT.md) for help and bug reports.

```bash
oms                        # launch the interactive terminal UI (TUI)
oms resume                 # pick a past session in this workspace to reopen
oms resume --last          # reopen the most recently active session
oms resume "flaky hunt"    # reopen a session by its /rename name or short ID
oms resume --last --fork   # continue in a copy of a session, leaving the original as it is
oms exec "fix the tests"   # run one prompt headlessly and exit
echo "prompt" | oms -p     # pipe a prompt in from stdin
oms exec … --json          # emit machine-readable JSONL event stream
oms exec … -o out.md       # write the final assistant message to a file
oms login chatgpt          # authorize ChatGPT plan usage in a browser
oms doctor                 # report effective config, auth, and sandbox state
oms update --check         # compare installed and available release versions
oms update                 # update within the verified saved channel (managed install)
oms module list            # list middleware modules + load status
oms module check <path>    # validate one module (middleware or engine)
oms module new @me/guard --kind middleware --language go --hooks tool.before_execute
oms module build guard/manifest.toml
```

## Interactive TUI (`oms` & `oms resume`)

Running `oms` (or `oms resume`) opens the interactive terminal UI in the
current workspace (`-C` / `--cwd <DIR>` overrides the workspace directory).

Interactive chat uses the alternate screen. The conversation scrolls above a
fixed composer and status. Use the wheel or Page Up / Page Down to read older
output without losing your place as replies arrive; Ctrl+End returns to live
output. Drag with the left mouse button to select transcript text or part of
your draft; releasing the button copies the highlighted text. Soft wraps
and the transcript gutter are not copied. To turn off automatic copying, set
`copy_on_select = "never"` in the `[runtime.tui]` section of the global config.
Exiting restores the previous shell screen and scrollback.
Use `oms --classic` to run inline instead, with native terminal search and text
selection. In either mode, `/copy` copies the last reply. Over SSH or without a
local clipboard tool, this uses OSC 52, which the terminal must allow.

When you approve a plan containing top-level numbered steps or Markdown task
items, OMS shows a compact checklist. Numbered steps start pending. Explicit
markers mean pending `[ ]`, active `[>]`, completed `[x]`, failed `[!]`, or
skipped `[-]`. Only `[x]` increases the completed count. The panel shows
the plan as approved; finishing a command or a turn does not change its
steps. Text-only proposals and plans with raw HTML still work without a
panel.

### Slash commands

Type `/` in the composer to open the command palette (`Up`/`Down` to select,
`Tab` to complete, `Enter` to run):

| Command | Description |
| --- | --- |
| `/help` | List the commands and keyboard shortcuts |
| `/status` | Show the session, model, reasoning effort, workspace, permissions, network, and web search state |
| `/login` | Choose a subscription or API key; `/login renew` renews ChatGPT |
| `/usage` | Show plan usage percentages and when limits reset |
| `/model [name]` | Choose a model and reasoning effort, or switch directly with `/model provider/model` |
| `/effort [level]` | Choose a reasoning effort supported by the current model |
| `/plan [task]` | [Review a plan](../docs/USER_GUIDE.md#plan-before-coding-oms), then implement here or in a fresh session |
| `/init` | [Create an `AGENTS.md` guide](../docs/USER_GUIDE.md#project-instructions-oms) in this workspace if absent |
| `/goal [objective]` | [Start or inspect a session goal](../docs/USER_GUIDE.md#session-goals-oms); use `pause`, `resume` or `clear` to manage it |
| `/learn [instruction]` | [Propose a rule or skill](../docs/USER_GUIDE.md#learning-from-a-session-oms); review, revise, approve by ID or reject |
| `/compact` | Compact the conversation to free up context |
| `/copy` | Copy the last response to the clipboard |
| `/edit [seed]` | Edit the prompt in `$VISUAL` or `$EDITOR` |
| `/clear` | Clear the screen and start a new chat |
| `/resume` | Reopen a past session in this workspace |
| `/fork` | Continue in a copy of this session |
| `/rename <name>` | Name this session so `/resume` can find it |
| `/exit` (alias: `/quit`) | Exit OMS |

### Keyboard shortcuts

| Key | Action |
| --- | --- |
| `Enter` | Submit prompt (or insert newline if the line ends with `\`) |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+Enter` / `Ctrl+J` | Insert a newline without sending |
| `Up` / `Down` | Move across lines in a multi-line draft, or recall previous / next prompt at the top/bottom edge |
| `Shift+Tab` | Live mode switching requires the built-in engine. From `workspace-write`, visit `read-only`, then Plan if available. Cancel explicitly with `/plan cancel` to restore the previous mode. The next shortcut requests `workspace-write` from `read-only`, or `read-only` from `workspace-write`. The shortcut can leave `full-access`, never enter it. |
| `Ctrl+L` | Open the sign-in picker when available, preserving the draft |
| `Ctrl+G` | Edit the current prompt in `$VISUAL` or `$EDITOR` |
| `Ctrl+T` | Collapse or expand the current task checklist above the composer. Its count reflects explicit step states, including reopened work, not an estimate from tool activity. |
| `Ctrl+O` | Open the tool call view: `/` searches calls, `n/N` step through matches, `f/r` toggle failed/running calls, and `y/Y` copy the selected command/recorded output even when folded. `End` selects the latest visible call. `Esc` clears search, then returns to chat; the turn keeps running |
| `Ctrl+Z` | Undo the last composer edit |
| `Alt+Left` / `Alt+Right` (or `Alt+B` / `Alt+F`) | Move cursor by word |
| `Ctrl+A` / `Ctrl+E` (or `Home` / `End`) | Jump to the start / end of the line |
| `Ctrl+W` / `Alt+Backspace` | Delete the word before the cursor |
| `Ctrl+U` / `Ctrl+K` | Delete to the start / end of the line |
| `Esc` | Stop the running response, close an open modal, or press twice to clear what you typed |
| `Ctrl+C` | Stop a running turn, clear non-empty input, or press twice on empty input to quit |
| `Ctrl+D` | Stop a running turn, or quit when the composer is empty |

## Headless & scripting (`oms exec` / `-p`)

Use `oms exec [PROMPT]` or `-p` / `--prompt [PROMPT]` for non-interactive
automation and shell pipelines. Omit `PROMPT` (or pass `-`) to read the prompt
from `stdin`.

Headless runs load repository instructions without a trust prompt. Only run
them on code you trust. For untrusted code, use an isolated CI runner without
access to sensitive credentials and with restricted network access.
`--deny-network` limits network access for sandboxed shell commands. OMS can still contact the model provider.

On Windows, the PowerShell tool currently requires Full Access. Read Only and
Workspace Write refuse PowerShell commands. Run `oms doctor` to inspect the
sandbox available on your system.

```sh
# Direct prompt
oms exec "run cargo test and summarize any failures"

# Stdin pipeline
echo "review the current git diff for bugs" | oms -p
cat prompt.txt | oms exec -
oms exec --resume "sample note" "Summarize the last turn"
oms exec --resume --last --json "What remains?"
printf "Continue" | oms -p --resume "$session_id"

# Machine-readable JSONL event stream on stdout + save final message
oms exec "generate release notes" --json -o RELEASE_NOTES.md
```

Headless resume selects an indexed session from the current workspace (or `-C DIR`) by ID, unambiguous partial ID, or name. It uses the recorded provider, account, and model, not the defaults for a new chat. The JSONL `thread.started.thread_id` is the original ID. An unavailable, ambiguous, busy, damaged, or queued session fails without starting another one. Scripts can distinguish selection failures via `error.code` (`session.no_match`, `session.ambiguous`, `session.missing_transcript`, or `session.locked`). Use interactive resume to resolve pending input or change the destination.

### Guarded startup for scripts (`--bare`)

`oms exec --bare "summarize the fixture"` and `printf 'summarize the fixture' | oms --bare -p --json` start a **fresh, sandboxed** run only if no additional instruction or plugin inputs are detected. A clean run uses the same base prompt, bundled skills, built-in tools and configured permissions as a normal run. The base prompt still includes the actual workspace, model and date; this is not byte-for-byte reproducibility across machines.

**What is skipped?** No existing rule or plugin is silently disabled. If the workspace has `AGENTS.md`, `CLAUDE.md`, a repository skill root, or middleware activation overrides, startup is refused. User skill roots, custom component parameters, configured disk tools and nonempty plugin installation directories also cause a refusal, even if their contents might be optional. Use normal headless mode to honor those inputs. In JSON mode a startup refusal emits a single `turn.failed` event. External engines, full access and session resume aren't supported with `--bare`.

This checks the inputs at startup. It does not freeze the filesystem, change the environment, replace repository trust or sandbox policy, guarantee provider determinism, or suppress configured protection during a turn.

### Global & headless flags

| Flag | Description |
| --- | --- |
| `-p, --prompt [PROMPT]` | Run one prompt headlessly and exit (shorthand for `exec`) |
| `-C, --cwd <DIR>` (alias: `--cd`) | Working directory for the session |
| `--model <NAME>` | Select a model ID or `provider/model` for this run, overriding `SAKANA_MODEL` |
| `--effort <NAME>` | Override `SAKANA_REASONING_EFFORT` for this run |
| `--permission-mode <MODE>` | Sandbox mode: `read-only`, `workspace-write` (default), or `full-access` |
| `--yolo` | Shorthand for `--permission-mode full-access` |
| `--deny-network` | Block network access in sandboxed shell commands |
| `--no-web-search` | Disable the provider's `web_search` tool for this run |
| `--json` | Emit JSONL events (`exec` / `-p`) |
| `-o, --output-last-message <PATH>` | Write the final assistant message to `<PATH>` (`exec` / `-p`) |

## Auth & environment

### ChatGPT subscription

Type `/login` and choose **Subscription → ChatGPT**, or use `/login chatgpt`
directly. OMS uses a saved ChatGPT login if available or opens your browser
for approval. If you already have a draft, press Ctrl+L to sign in
without clearing or submitting it. Press Esc to cancel. Use `/login renew`
to request browser approval again instead of reusing a saved sign-in.
If you sign in from an API conversation that already has messages, ChatGPT
appears in `/model` alongside your API provider. Sign-in sends no conversation
history and changes neither the current model nor your default for new sessions.
Choose a ChatGPT model explicitly when you want to switch.
After sign-in, `/effort` lists the levels offered by the selected model.

To sign in from the shell, run `oms login chatgpt` and approve plan usage.
Signing in from the shell or an empty conversation selects ChatGPT for new sessions. Registering an API key
only makes that provider available: choose `/model provider/model` to switch
and save the default. Resuming a conversation keeps its original destination.
ChatGPT mode ignores gateway settings and uses OpenAI's public
`/v1/models` and `/v1/responses` endpoints. Use `/model` to choose a model or
set `SAKANA_MODEL` to an available slug.

Set `SAKANA_CHATGPT_ACCOUNT` before login and when running the CLI to select
a separate account or workspace. The default label is `default`. Use
letters, digits, underscores or hyphens. Run `oms doctor` to check the
selected label and local session without calling OpenAI.

The CLI stores credentials in the OS keychain on keychain builds or in
`$SAKANA_HOME/credentials.json` (0600 on Unix). It refreshes access tokens
and saves the replacement refresh token automatically. Sign in again if the
session expires. Set per-app limits or disconnect the app in
[ChatGPT Settings](https://chatgpt.com/settings/usage).

### API keys and gateways

- Set `SAKANA_BASE_URL` to the API base URL, such as `http://localhost:8000/v1`.
  The CLI appends `/responses` for inference and `/models` for discovery.
- Set `SAKANA_API_KEY` in the environment when the provider requires a bearer
  token. It is required for the default Sakana API. With a custom endpoint
  and no key, the CLI omits the `Authorization` header. Gateway requests
  never use saved account keys or ChatGPT tokens.
- A custom `$SAKANA_HOME/providers.json` can contain several providers (see below).
  Each endpoint reads only its own `env_keys`. `SAKANA_HOME` defaults to `~/.sakana`.
- `SAKANA_MODEL` and `SAKANA_REASONING_EFFORT` override the defaults.
- Theme: the terminal UI asks the terminal for its background and paints a
  dark or a light palette to match; `SAKANA_THEME=dark` or `light` forces one.
- Web search: the provider's `web_search` tool is on by default. Switch it
  off for one run with `--no-web-search`, or persistently with
  `[runtime.client] web_search = false` in `$SAKANA_HOME/config.toml`.
  `doctor` reports the effective setting.
- Configuration reference: see [Configuration Reference (`config.toml`)](../docs/USER_GUIDE.md#3-configuration-reference-configtoml) for supported keys, types, precedence, and working examples.
- `oms doctor` checks local settings without contacting the provider.
  It exits non-zero if neither a custom endpoint nor a key is configured,
  or if the selected engine fails to load.

### Interactive API keys

Choose **API key** in `/login`, select a provider, check its endpoint and enter
the key in the hidden field. OMS never asks for keys in a slash argument.
Existing environment keys take priority and aren't copied into storage.
Keychain builds use the OS credential store. In the default OMS profile,
ordinary Windows builds keep API keys in **Windows Credential Manager**;
ordinary Unix builds use the private (0600) `~/.sakana/credentials.json`.
If Windows cannot store a key (including a key over 1,280 ASCII characters), the
picker offers to use it in this process only. Cancel leaves the current login
alone; choosing temporary use does not replace a previously saved key.
If Windows temporarily cannot read a saved key, restore access and retry
`/login` for that provider with the field blank. If this process has not yet established the saved key's state, a read failure
prevents it from overwriting that copy. If OMS exits during a rotation, Windows
may already have saved the replacement before the success message appears.
When unsure, restart and explicitly enter the intended key via `/login` before
sending a prompt.

To identify the local entry, open `/login`, select the exact provider and
endpoint, and note the full **Windows Credential Manager target (if saved)**
shown below the key field. You can press Esc without changing anything.
In **Credential Manager → Windows Credentials → Generic Credentials**, remove
only the entry matching that full target; hashes distinguish profiles and
endpoints. If you cannot match it, do not guess. Removing the entry prevents
future OMS processes from loading that saved copy. Quit all OMS processes that already loaded it;
`/clear` starts a conversation, not a new process. To invalidate the key itself,
revoke it at the provider. A separately configured environment key still applies.
Older Windows builds kept typed keys in memory only: enter the key once after
upgrading and use `/model` to choose it for new sessions. Changing conversations
with `/clear` does not require login. Other builds and non-default config
locations without the keychain feature use process memory only. To use an API key
across restarts there, supply the provider's environment variable. OMS remembers
only explicitly selected built-ins using empty files under
`$SAKANA_HOME/enabled-providers/`. It never copies an environment key. Removing
a marker disables automatic discovery of that built-in on the next start
(unless you explicitly configure it).

Login does not send a prompt or change an existing conversation's API provider.
Use `/model` when you want to switch. Do not change credentials for an active
conversation with history: open a fresh session to rotate the key instead.

### Multiple providers

Put the providers you want to use in `$SAKANA_HOME/providers.json`. Keep
keys in the environment, not in this file. The built-in subscription entry
is optional and uses the account authorized through `/login` or
`oms login chatgpt`. It cannot override OpenAI's endpoint or read a gateway key.

```json
{
  "providers": [
    {"id":"work", "base_url":"https://gateway.example/v1",
     "env_keys":{"api_key":"WORK_API_KEY"}, "reasoning_efforts":["low","high"]},
    {"id":"local", "base_url":"http://127.0.0.1:8000/v1", "reasoning_efforts":[]},
    {"builtin":"chatgpt"}
  ]
}
```

`/model` groups discovered models by provider. Use `/model work/atlas` to
switch without dropping the conversation; the next request (including its
conversation history) goes to the selected endpoint. For one headless run,
use `oms --model local/atlas -p "hello"`. The prefix is local to OMS: even
if providers both offer `atlas`, each receives only `atlas`, with its own
credentials. A namespaced model such as `vendor/atlas` is written
`work/vendor/atlas`. Unqualified names use the saved provider, or the first configured provider
if none has been selected. `SAKANA_PROVIDER` overrides it for that run. `--model` overrides
`SAKANA_MODEL` and the saved picker choice. A catalog failure does not
remove other providers; use an explicit model if a gateway lacks `/models`.
With a single legacy provider and no cached catalog, slash-containing names stay literal; use a bare slug to select an unprefixed model. With a catalog, an exact suffix wins, then an exact literal model ID.
New sessions record their provider/account, endpoint identity and wire model.
Opening one with `/resume` or `oms resume` restores that destination even
after a global picker change. The conversation's saved reasoning effort
also comes back when the model still offers it. An explicit `--effort`
overrides it; an unavailable level falls back to the model's current default.
A hashed binding (not the API key) identifies
API-key accounts; use a randomly generated token if your gateway needs one.
Even a legitimate key rotation needs explicit rebind because OMS cannot tell
whether the new key belongs to the same account. If the destination changes,
restore the original endpoint/key or run
`oms --model provider/model resume SESSION` to authorize the new destination.
An old transcript without provider information is
readable; choose a model explicitly before sending it. On a provider/model
switch, visible history and function calls/results carry over; private
reasoning and opaque provider output items do not.

Built-in [DeepSeek, OpenCode Go and Command Code GOAT](../docs/PROVIDER_PRESETS.md) presets use those services' official Responses routes. Models available only through other protocols are not offered by these presets.

## Updates

This section describes the managed installer and updater in the source tree.
A published **Stable** release with the managed bootstrap role is required
before these managed-install commands can work. Downloading a newer installer
does not upgrade an older release binary's capabilities. Run `oms update --help` and see the [install guide](../README.md#install).

### Managed installation

A fresh default install uses Stable. Once a compatible Stable bootstrap has
been published, an implicit fresh default (without `OMS_CHANNEL` or an existing
legacy executable) can enroll at `~/.oms-managed` on Unix or
`$HOME\oms-managed-v2` on Windows. An implicit custom installation retains
legacy behavior. Set `OMS_CHANNEL=stable` or `OMS_CHANNEL=nightly` explicitly
to require managed enrollment in a new dedicated installation directory.
Use `OMS_INSTALL_DIR` to choose that new directory; Windows requires the final
directory name `oms-managed-v2`, a fixed local NTFS volume, a trusted parent,
and no reparse-point ancestors (no UNC, FAT, or junction-backed location).
An explicit install rejection does not fall
back to a legacy Stable copy. An incumbent installation is not migrated or
overwritten by a fresh managed install. Add the directory actually reported
by the installer to PATH before any older OMS installation.

The coordinator owns the selected worker and channel for this installation.
It authenticates the official release and asset identities, verifies the
named checksum and actual archive/member bytes, and admits only compatible
worker roles. The selected channel survives process restarts. Changing the
normal application profile does not choose a different installation channel.

```sh
oms update --check            # read the active channel and its available version
oms update                    # update on that saved channel
oms update --check --channel nightly # inspect Nightly without changing channel
oms update --channel nightly  # explicitly switch to Nightly
oms update --channel stable   # explicitly switch to Stable
```

Stable means GitHub's Latest Stable release, with plain `vMAJOR.MINOR.PATCH`
tags. Nightly selects the newest published canonical Nightly prerelease
(`vMAJOR.MINOR.PATCH-nightly.YYYYMMDD.N`) by SemVer, not by publication date.
The check-only forms do not download executable assets or activate releases.
`oms update --check --verify-metadata` additionally inspects the selected
release ID and expected platform asset metadata; it does not prove those
bytes have been downloaded or that an installation changed.
An explicit cross-channel switch may intentionally select a lower SemVer;
same-channel updates never replace the active version with an older one.
Failed or refused activation leaves the previously selected release and
channel active. Restart open sessions to use the newly activated worker.

Interactive managed workers check their saved channel's metadata and can
offer a manual update. Choose **Update now** to confirm the displayed release,
**Skip for now** (or Esc) to continue, or **Skip this version** to remember
that offer within its channel. Typing before the check finishes takes
precedence. If the offer no longer fits after resize, OMS skips it for this
launch. There is no interactive startup check on source builds, headless/JSON
output, non-terminal input/output or `--deny-network`.

### Legacy installations and recovery

An older or unmanaged Stable installation continues its original Stable
updater. Existing unmanaged Nightly-stamped builds can use read-only channel
queries but cannot safely switch or self-update. A managed directory must be
opened through its coordinator; an ordinary installer refuses recognized
managed locations rather than replacing the coordinator. If an old published
bootstrap cannot manage a new installation, wait for a compatible release
instead of using a hidden command, moving binaries into the namespace, or
copying the channel receipt. An explicit Stable or Nightly request will fail
without silently choosing another channel.

Managed installs retain inactive distinct worker binaries because previous
sessions may still use them. Each successfully activated version can consume
approximately one additional binary's disk space. There is no automatic
generation garbage collection or manual rollback command. Do not remove
individual worker files, coordinator files or receipts; doing so can leave
an installation unusable. To reclaim an installation's old generations,
stop all of its OMS processes, install a compatible release into a separate
new directory, verify the new path and sessions, then remove only the
retired installation's own directories. Do not delete shared `~/.sakana`
profiles or another installation's namespace.

For release-stamped legacy builds, `oms update --check --channel stable`
and `oms update --check --channel nightly` are metadata-only and do not enroll
or switch. Other historical preview tags such as `-rc.1`, `-oms.1` or
`+build.1` are not canonical Nightlies; the old Stable updater still recognizes
historical Stable tags `v0.2.1-oms.1` and `v0.2.1-oms.2`.

For Cargo installations, rerun the original build command:

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

Source builds print a rebuild hint for plain update checks. Explicit channel
selection is unsupported; these commands do not contact GitHub to replace
the source-built executable.

## Build

The Cargo package is `sakanacode` and the executable is `oms`. The CLI uses
[prebuilt components](../core/README.md#embedded-modules) from this checkout.
To build from the repository root and run the local binary:

```bash
cd cli
cargo build --release
cargo test
cargo run --release -- --version
```
