# Use MCP servers in an OMS session

OMS can discover and call tools on an operator-selected **local stdio** server
or a **Streamable HTTP** server. The TUI and `oms exec` use the same session
registry and permission checks. With no operator profile, MCP stays offline.
Resources, prompts, OAuth and server-initiated sampling are not supported.

## Connect your first server

1. Declare the actual server in the user config (`$SAKANA_HOME/config.toml`,
   normally `~/.sakana/config.toml`) or in `.sakana/config.toml` in the
   workspace. For example, for an already running local MCP service:

   ```toml
   [runtime.mcp.servers.reference]
   transport = "streamable-http"
   url = "http://127.0.0.1:3659/mcp"
   ```

2. Outside the workspace, create a private operator profile. Pin the exact
   declaration and list the tools the model may request; a repository
   declaration alone never authorizes a connection or process. Example
   `~/.config/oms/mcp.toml` for that **user** declaration:

   ```toml
   [[server]]
   scope = "user"
   name = "reference"
   transport = "streamable-http"
   url = "http://127.0.0.1:3659/mcp"
   tools = ["lookup"]

   # Optional: only this one exact argument object may run without a prompt.
   [[server.allow]]
   tool = "lookup"
   arguments = { term = "manual" }
   ```

   For stdio, instead pin an absolute path and literal arguments in both
   files: e.g. `transport = "stdio"`, `command = "/opt/manuals/bin/mcp-server"`,
   `args = ["--format", "text"]`. Use only an installed program and arguments
   you trust, including scripts and any files they load. No shell syntax is
   expanded. Selecting this profile authorizes OMS to **start** that process
   during discovery; the per-tool prompt is not a process-start prompt. A
   pinned path and argv do not verify the contents of an executable or script.
   Use a trusted installation, private protocol pipes, and the least access
   the service needs. OMS supplies no terminal or ambient credentials.

   In a confined session the process must run in that session's OS sandbox.
   If the backend is unavailable, no process starts. On Unix, explicitly
   selecting Full Access instead runs the approved command **without an OS
   sandbox**. On Windows, local stdio requires a confined read-only or
   workspace-write session and the existing MXC process container. Windows
   Full Access does not start local stdio peers; configured HTTP peers obey
   their own network and credential checks.

3. Start OMS with the profile. Use `/mcp` to see which servers were available
   in this session and their advertised tool names. Multiple scopes/servers
   may offer a tool with the same name; each receives a distinct provider-safe
   name. Only tools enabled for the corresponding server are offered.

   ```sh
   oms --mcp-profile "$HOME/.config/oms/mcp.toml"
   oms --mcp-profile "$HOME/.config/oms/mcp.toml" exec "Use reference to look up manual"
   ```

   In the TUI review the server, tool and **complete** arguments; **F8** grants
   one call, **Enter/Esc** denies it. Headless runs cannot prompt: arguments
   not exactly preapproved are refused. `arguments_json = '{"term":null}'`
   can express JSON values TOML does not have. A timed-out tool call isn't
   automatically retried; the remote service might have already processed it.

## Trust, status and limits

- In `scope = "workspace"`, use a matching workspace declaration AND the
  independent operator profile. If the target changes, it stops matching
  and is not contacted. Server credentials never come from the workspace.
  Choose an absolute, regular operator-controlled file outside all workspace
  roots and shared temporary areas. Supply its **real, nonsymlinked path**:
  neither the file nor an intervening directory may be a symlink (including
  a symlinked `~/.config`). The file must have a single hard link. On Unix
  the file and its directories must be yours or root's and not writable by
  group/others. Keep the file private (`chmod 600` on Unix).
- Windows and full-access sessions require `--mcp-profile-sha256 <digest>`
  for the exact, independently reviewed profile bytes; this optional pin
  can also be used in other modes. Obtain it once from your trusted copy
  (e.g. `shasum -a 256` or `Get-FileHash -Algorithm SHA256`) and keep it in
  the trusted launch command. Do not compute it automatically from an
  unreviewed file at each start.
- For remote hosts use HTTPS. Plain HTTP is limited to numeric loopback;
  proxies, redirects and ambient credentials are not used. To authenticate,
  set `bearer_env` **only in the operator profile** and use a fixed HTTPS
  endpoint. The variable name must be `OMS_MCP_<SERVER>_TOKEN`: uppercase
  the server name and replace hyphens with underscores. For example,
  `reference` uses `OMS_MCP_REFERENCE_TOKEN` and `team-docs` uses
  `OMS_MCP_TEAM_DOCS_TOKEN`. Supply its value privately in the environment
  before starting OMS. The variable is removed from the ambient environment;
  the HTTP client receives it only for the one authorized server. Stdio
  peers never inherit these tokens. Do not put secrets in URLs, command
  arguments or config. Provider keys are not forwarded. A selected HTTP
  server necessarily receives the token and arguments you authorize for it.
- The registry belongs to one conversation binding, not all projects in the
  process. Rebinding re-evaluates the current session's policy. Plan, side
  questions and subagents do not inherit MCP. `--bare` and external engines
  cannot use a profile. `--deny-network` denies HTTP transport.
- `/mcp` shows discovery, available tools and locally observed disconnects
  while the panel is open; it does not ping remote servers or maintain
  a background monitor when closed. Closing a session ends its client
  connections and owned stdio processes; it does not stop remote HTTP servers.
  One unavailable server does not end a session or disable healthy peers. Discovery has an eight-second budget
  per server; calls have a thirty-second deadline. Results are ordinary
  untrusted tool data (text/structured data), **not** system instructions;
  embedded resources, tool annotations and server instructions are not
  followed. Unsupported schemas/tools are reported without exposing them
  for execution. Credentials, raw configuration and raw server errors are
  not part of the status display.
- OMS withholds ordinary text or structured results that would expose the
  configured bearer, including contiguous data split by ordinary response
  framing. It makes invisible direction-formatting controls visible while
  preserving ordinary Arabic, Hebrew, Japanese and other text. A service
  you authorize necessarily receives its credential and can transform or
  re-encode data; no client can promise to recognize every transformation.
  Trust the endpoint and give it a narrowly scoped, revocable credential.

### Which tool schemas work?

OMS advertises **self-contained input schemas declaring `type: "object"`**,
not every JSON Schema dialect. The original constraints must fit the subset;
an unsupported constraint makes that tool unavailable, not less restrictive.
Other compatible tools on the same server still work.

- Primitive types and type unions, boolean subschemas; `properties`, `required`,
  `additionalProperties`; `items`, `prefixItems`, `uniqueItems`; `not`, `allOf`,
  `anyOf`, `oneOf`; `const` and `enum` with scalar literals.
- Numeric `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`,
  `multipleOf`; `minLength/maxLength`, `minItems/maxItems`, and
  `minProperties/maxProperties`. Identifier-valued `format` is passed through.
- References can point to one local `#/$defs/NAME` or `#/definitions/NAME`.
  They are expanded within bounds; a cyclic reference, external reference or
  simultaneous `$ref` and `allOf` on one node is not supported. No schema or
  URL is fetched. Names and string literal choices use ASCII letters, digits,
  `_`, `-`, or `.` (empty string choices are also accepted).
- Maximum schema size is 16 KiB before **and** after expansion, nesting depth
  10 and 256 visited nodes. Objects, required lists and enums have up to 64
  entries; combination/tuple arrays have up to 32.
- In particular, regex `pattern` / `patternProperties`, conditional schemas
  (`if/then/else`) and `unevaluatedProperties` are not supported. Server prose,
  examples, defaults and annotations do not become model instructions.
  When an enabled tool cannot be safely described, `/mcp` reports its schema
  as unsupported or withheld; that tool is neither advertised nor callable.

## Inspect declarations without connecting

Use `oms mcp list` or `oms mcp list --json` to check which Model Context
Protocol servers have been **declared** in your user and workspace config.
This command works offline, without a model provider or account. It does
not start a child process, connect to an endpoint, call a tool, or send
anything to a model. A declaration is **not** a permission grant.

The user source is `$SAKANA_HOME/config.toml` (default
`~/.sakana/config.toml`). The workspace source is
`<workspace>/.sakana/config.toml`. Select a workspace with `-C`.
These sources are listed separately, even if both declare the same name.
The inspector does not choose a winner or enable either declaration.

```toml
[runtime.mcp.servers.manuals]
transport = "stdio"
command = "my-manuals-server"
args = ["--format", "text"]

[runtime.mcp.servers.reference]
transport = "streamable-http"
url = "http://127.0.0.1:3659/mcp"
```

A server name is 1–64 ASCII letters, digits, underscores or hyphens and
must begin with a letter or digit. The inventory checks nonempty stdio
commands and optional string arguments (up to 64), or an HTTP(S) URL
without embedded credentials, query or fragment. It prints only the
scope, validated name, transport and declaration status, not executable
paths, arguments, URLs or config excerpts. Do not put secrets in these
declarations. Unknown declaration settings (including headers or `env`)
are rejected, not silently interpreted.

A missing config is fine. A malformed config or entry produces a nonzero
exit status; valid entries in other scopes (and other entries in a
well-formed document) remain visible. Config files are limited to 1 MiB
and each scope can declare up to 128 servers. An invalid server name is
not echoed. No MCP discovery, connection, or agent tool invocation is
implemented by this offline command; start a session with a profile for that.

## Read the tool names on a trusted local server

For example, if the user configuration above declares `reference` at
`http://127.0.0.1:3659/mcp`, run:

```sh
oms mcp tools reference --port 3659
oms mcp tools reference --port 3659 --json
```

This is an **explicit network request** to that one already-running server.
Check that you trust the local service listening on the port. Naming the
server and confirming its port are required every time. Discovery requires
an absolute user configuration location: if you set `SAKANA_HOME`, give it
an absolute path, not one relative to your current directory. The offline
`oms mcp list` inventory does not grant permission to connect.

A workspace declaration, hostname, redirect, alternate path, stdio command,
remote URL, or declaration with additional options cannot select a
destination. The command respects `--deny-network` and does not use a proxy, authenticate,
launch a process, register/call an advertised tool, or contact a model.

OMS uses the official MCP Rust client to negotiate Streamable HTTP and read
`tools/list` pages. It displays only sorted tool names, not descriptions,
schemas, instructions or raw server errors. The human and JSON reports are
printed only with a complete catalog. A request is limited to 12 seconds, 16
pages, 256 tools, 256 KiB per JSON response/SSE event, and 1,024 UTF-8 bytes
per cursor. Cursors are opaque and passed back unchanged, including an
empty string. An unsupported name, duplicate tool name, repeated cursor or
exceeded limit produces an error, not a partial success. Tool names can use
ASCII letters, digits, dots, hyphens and underscores and must be 1–128 bytes.
Stdio, authenticated/remote discovery, session integration and tool execution
remain outside this command.
