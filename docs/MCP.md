# Inspect MCP server declarations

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
implemented by this command; these are separate steps in #30.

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
