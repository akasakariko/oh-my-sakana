# Experimental ACP transport

This developer probe is **not a general ACP agent**. Run `oms acp --experimental` explicitly. The hidden command is not used by normal OMS, and no editor registration is installed. The probe reads no OMS config, session history, credentials or workspace files. It performs no model, network, MCP, tool or child-process calls; it does not start a daemon.

## Tested scope

Target: [ACP v1 initialization](https://agentclientprotocol.com/protocol/v1/initialization) and [stdio transport](https://agentclientprotocol.com/protocol/v1/transports), not the v2 preview. Send one UTF-8 JSON-RPC object per newline to stdin. Each reply is one flushed line on stdout. Malformed JSON gets a fixed parse error; notifications do not get replies. EOF discards per-connection negotiation state. A truncated frame or one exceeding the local 64 KiB limit (including its newline) terminates the probe with a diagnostic on stderr. Messages and credentials are never copied into diagnostics.

Send `{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}` followed by a newline. The agent returns version 1, no optional capabilities and no auth methods. If a client asks for a different major version, it must check the returned version before proceeding.

## Remaining work under #306

- No `session/new`, `session/resume` or history-replaying `session/load`. The prototype does not return mock session IDs or translate editor input into `oms exec`.
- No prompt, session update, in-flight cancellation, client filesystem, terminal, MCP or approval bridge. An ignored notification is not evidence of cancellation. An empty capability object **does not satisfy** the mandatory v1 agent methods.
- The CLI's unattended selector (`cli/src/sessions.rs::indexed_resume`) ignores zero-turn sessions and accepts names, prefixes and suffixes. ACP must instead reopen the **exact** ID in the canonical launch workspace, even immediately after creation, and refuse archived, busy, malformed or unbound records. It must not use a nearby match or a different destination.
- Creation must commit the real transcript and its index record with the original provider route before returning an ID. An in-memory fallback (`SessionStore::open_default` or `Transcript::open`) is not a resumable session. Reopen must preserve OMS provider/account, model and permission rules with no fresh-session or fallback-provider behavior. Keep a session's writer ownership across the connection and release it on EOF; prove two processes cannot claim the same active session, and that another workspace cannot adopt it.
- Normal headless startup can refresh model catalogs. Do not run that path at handshake or treat client filesystem/terminal flags as approval. Use disposable homes and a loopback fixture to verify lifecycle behavior before advertising resume. A mock client is not interoperability evidence for a shipping editor: exercise an independent ACP client before enabling support.

Upstream design references: [framing](https://github.com/SakanaAI/SakanaCode/pull/146), [initialization](https://github.com/SakanaAI/SakanaCode/pull/147), and [session setup](https://github.com/SakanaAI/SakanaCode/pull/148). The last change is not ported by this slice.
