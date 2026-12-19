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
