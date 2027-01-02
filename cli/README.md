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
oms update --check         # Stable build: compare versions without installing
oms update                 # Stable build: install a newer stable release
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

On supported Linux hosts, after a successful edit in a trusted workspace, OMS may offer installation
instructions for a missing diagnostics server. Press `F2` to read the local
guide or `Esc` for **Not now**. Typing and pasting go straight to your draft.
The offer waits for an idle, empty composer and appears at most once per server
in that interactive session. It never opens a website, installs software, or
asks you to turn diagnostics on. Headless commands do not show the offer.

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
| `Ctrl+V` | In fullscreen on macOS, attach a PNG from the system clipboard. Backspace removes a whole `[Image #N]` marker; Ctrl+S stashes and restores it with the draft. Linux and Windows currently have no image clipboard reader. |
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

When starting inside a Git checkout, ancestor `AGENTS.md` files require workspace trust. Start interactive `oms` in the same directory to review and approve them before running a script. Cwd-only instructions retain the usual fresh headless behavior.

### Guarded startup for scripts (`--bare`)

`oms exec --bare "summarize the fixture"` and `printf 'summarize the fixture' | oms --bare -p --json` start a **fresh, sandboxed** run only if no additional instruction or plugin inputs are detected. A clean run uses the same base prompt, bundled skills, built-in tools and configured permissions as a normal run. The base prompt still includes the actual workspace, model and date; this is not byte-for-byte reproducibility across machines.

**What is skipped?** No existing rule or plugin is silently disabled. If the workspace has a local or inherited `AGENTS.md`, a local `CLAUDE.md`, a repository skill root, or middleware activation overrides, startup is refused. User skill roots, custom component parameters, configured disk tools and nonempty plugin installation directories also cause a refusal, even if their contents might be optional. Use normal headless mode to honor those inputs. In JSON mode a startup refusal emits a single `turn.failed` event. External engines, full access and session resume aren't supported with `--bare`.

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

For a managed Stable or Nightly installation, see [release channels](../docs/RELEASE_CHANNELS.md). `oms update --check` reports its installed channel and versions; `oms update` follows the saved channel, and `oms update --channel stable|nightly` explicitly switches. The startup prompt follows the same saved channel. These commands require a published compatible Stable bootstrap; they do not convert an existing standalone executable. The details below describe standalone builds.

This section describes `main`; older binaries may not include channel queries or
Nightly update protection. Check `oms update --help` for available options.

On an interactive Stable release build, OMS checks its GitHub Releases metadata in the
background. Choose **Update now** to run the manual updater, **Skip for now**
(or Esc) to continue, or **Skip this version** to remember only the offered
release across workspaces. Typing before the check finishes takes precedence.
If the full offer no longer fits after a resize, OMS skips it for this launch.
Navigation and confirmation wait for the picker to repaint after a resize;
if the offer hasn't displayed at all, keys still go to the chat composer.
There is no startup check for Nightly-stamped builds, source builds, headless/JSON
output, non-terminal input/output or `--deny-network`.

For a [prebuilt Stable installation](../README.md#install), run `oms update --check`
to compare versions without downloading the archive. Run `oms update` to
install a newer stable release. OMS verifies the archive checksum and
replaces only the running `oms` binary. Restart open sessions to use the new version.

On a Nightly-stamped build, plain `oms update --check` compares the installed build
with the newest Nightly in GitHub release metadata. This read-only check uses the
build stamp, not a saved channel preference. Plain `oms update` still refuses to
install an update rather than switching to Stable.

To inspect either channel from a release-stamped build:

```sh
oms update --check --channel stable
oms update --check --channel nightly
```

These commands fetch release metadata only. They do not download an archive,
verify the installed channel, switch channels, or save a channel preference.

Stable releases use plain `vMAJOR.MINOR.PATCH` tags. For a fix, increment the
patch number (for example, `v0.2.3` to `v0.2.4`). New tags with a suffix such
as `-rc.1`, `-oms.1` or `+build.1` are published as previews. Download previews
from their release assets, not the stable installer. The updater still recognizes
the two historical stable tags `v0.2.1-oms.1` and `v0.2.1-oms.2`.

For Cargo installations, rerun the original build command, for example:

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

On source builds, plain `oms update` and `oms update --check` print a rebuild
hint. Explicit `--channel` queries are unavailable. None of these commands
contacts GitHub or replaces the binary on a source build.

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

## Stream rules (optional)

The built-in engine can interrupt an unwanted phrase in a foreground answer and try one correction, in both the TUI and `oms exec`. Rules are off by default. In the **user** config (`$SAKANA_HOME/config.toml`, normally `~/.sakana/config.toml`):

```toml
[runtime.stream_rules]
enabled = true

[[runtime.stream_rules.rules]]
name = "Skip the boilerplate"
pattern = "As an AI language model"
correction = "Start with the answer itself."
```

Use 1–16 uniquely named, case-sensitive **literals**, not regexes. A pattern may span streamed chunks; matching uses the assistant’s public Markdown text, not reasoning, tool arguments/results or OMS hidden `<!-- pragma[...] -->` metadata. Literal code examples, Markdown punctuation, and ordinary HTML comments remain source text; renderers may display them differently. Ambiguous incomplete markup is settled only when enough text arrives or a complete answer ends. The earliest completed match wins; ties use config order. Names are limited to 64 UTF-8 bytes, patterns to 256, single-line corrections to 512. The project's config cannot opt you in. Set `enabled = false` or remove the section to turn it off.

The notice names the rule. In the TUI, the current response is a live preview until it passes the check. A rejected draft is removed, not saved as an assistant answer. Earlier accepted replies and completed tool cards stay in place. Only the matching correction is sent to the selected provider, as user input for the **one text-only retry**. Do not put secrets in corrections. The native Anthropic Messages route keeps the original tool schemas for signed history but sends `tool_choice: none`. Only on that route, the accepted correction is also recorded as a host-generated control, not as a new human prompt, so the signed reply remains replayable. Completed tools and their results stay in history; no tool, hosted search or tool request returned by the correction is executed by OMS. A second match in the same turn, or an attempted action from the correction, stops the turn. So does a correction with no visible answer (for example, only a hidden pragma). When a provider supplies final public text without streaming it, the same rules apply. Conflicting public text, an unverified action, or a failed response mislabeled as complete stops the turn before a local tool runs. Private reasoning is never a substitute for an answer. An interrupted correction is not a reply: plain `oms exec` does not print it, and reply middleware does not receive an empty answer to rewrite. On a genuine interrupt, OMS does not retry or retain unverified final text; an unambiguous finished call can still have its ordinary aborted result. Send another prompt to request further work. Outside the correction, existing tool permissions and approvals are unchanged. On a ChatGPT subscription, a local call must match the `sakana` namespace and a function actually offered in that request; an API-key endpoint cannot claim that namespace. Rules do not run in summaries, subagents, custom engines, or middleware-only responses. Headless `--bare` refuses an enabled ruleset rather than silently ignoring it.
