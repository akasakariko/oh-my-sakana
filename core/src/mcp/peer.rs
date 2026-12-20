//! One live MCP transport owned by one authorized session. The peer cannot
//! request sampling, resources, credentials, roots, or additional tool calls.

use std::collections::BTreeSet;
use std::future::Future;
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex as SyncMutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Result};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
    Implementation, PaginatedRequestParams, ProtocolVersion,
};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{
    async_rw::AsyncRwTransport,
    common::client_side_sse::NeverRetry,
    streamable_http_client::{StreamableHttpClientTransportConfig, StreamableHttpClientWorker},
    WorkerTransport,
};
use rmcp::{ClientLifecycleMode, ClientServiceExt};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{stdio, Endpoint};
use crate::policy::Policy;

const HANDSHAKE: Duration = Duration::from_secs(16);
const LIST: Duration = Duration::from_secs(12);
const CALL: Duration = Duration::from_secs(60);
const MAX_FRAME: usize = 512 * 1024;
const MAX_SCHEMA: usize = 32 * 1024;
const MAX_CATALOG: usize = 1024 * 1024;
const MAX_CALL: usize = 64 * 1024;
const MAX_RESULT: usize = 64 * 1024;
const MAX_TOOLS: usize = 256;
const MAX_PAGES: usize = 16;
const RESULT_WITHHELD: &str = "MCP result withheld";
const DISCONNECTED: &str = "MCP server is disconnected";

// Do not derive Debug: an HTTP peer can hold a user-selected bearer token.
pub(super) struct Client {
    session: RunningService<RoleClient, ClientConfig>,
    // The Windows container owns a Send (not Sync) handle. Only the owner
    // drops it. Never share or mark that handle Sync merely because multiple
    // tools hold an Arc to this client. Close takes the guard exactly once.
    child: SyncMutex<Option<stdio::ChildGuard>>,
    // Owns the HTTP worker and interrupts pending catalog/call futures. The
    // SDK service exposes a separate cancellation handle after handshake.
    closed: CancellationToken,
    gate: Mutex<()>,
    bearer: Option<String>,
}

fn identity() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("oms", env!("CARGO_PKG_VERSION")),
    )
}

fn lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    }
}

// Use the existing ring provider explicitly for this client only. An opt-in
// MCP session must not select a different TLS provider for OMS or its plugins.
pub(super) fn tls_config(https: bool) -> Result<rustls::ClientConfig> {
    static TLS: OnceLock<Option<rustls::ClientConfig>> = OnceLock::new();
    static PLAINTEXT: OnceLock<Option<rustls::ClientConfig>> = OnceLock::new();
    (if https { &TLS } else { &PLAINTEXT })
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            if https {
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
                if roots.is_empty() {
                    return None;
                }
            }
            Some(
                rustls::ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .ok()?
                .with_root_certificates(roots)
                .with_no_client_auth(),
            )
        })
        .as_ref()
        .cloned()
        .ok_or_else(|| anyhow!("MCP TLS trust store is unavailable"))
}

fn safe_env_name(name: &str) -> bool {
    name.strip_prefix("OMS_MCP_")
        .and_then(|s| s.strip_suffix("_TOKEN"))
        .is_some_and(|alias| {
            !alias.is_empty()
                && alias.len() <= 128
                && alias
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
        && !crate::providers::api_key_envs()
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(name))
}

// Accept a literal RFC 6750 b64token, never other HTTP headers or configuration
// values. It is private both in the SDK configuration and in our diagnostics.
fn scoped_bearer(key: &str) -> Result<String> {
    ensure!(safe_env_name(key), "invalid MCP credential selection");
    let token = super::bearer_value(key).ok_or_else(|| anyhow!("MCP credential is unavailable"))?;
    let base = token.trim_end_matches('=');
    ensure!(
        !base.is_empty()
            && token.len() <= 8192
            && base.bytes().all(|b| b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')),
        "invalid MCP credential"
    );
    Ok(token.to_owned())
}

fn http_client(url: &str, bearer_env: Option<&str>) -> Result<(mcp_http::Client, Option<String>)> {
    let parsed = mcp_http::Url::parse(url).map_err(|_| anyhow!("invalid MCP endpoint"))?;
    ensure!(
        parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "invalid MCP endpoint"
    );
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("invalid MCP endpoint"))?;
    let loopback = host
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    ensure!(
        parsed.scheme() == "https"
            || (parsed.scheme() == "http" && loopback && bearer_env.is_none()),
        "MCP requires HTTPS outside loopback and for credentials"
    );
    let mut http = mcp_http::Client::builder()
        .no_proxy()
        .redirect(mcp_http::redirect::Policy::none())
        .retry(mcp_http::retry::never())
        .tls_backend_preconfigured(tls_config(parsed.scheme() == "https")?)
        .connect_timeout(Duration::from_secs(3))
        .timeout(CALL);
    let bearer = bearer_env.map(scoped_bearer).transpose()?;
    if let Some(token) = &bearer {
        let mut value = mcp_http::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow!("invalid MCP credential"))?;
        value.set_sensitive(true);
        let mut headers = mcp_http::header::HeaderMap::new();
        headers.insert(mcp_http::header::AUTHORIZATION, value);
        // This HTTP client belongs only to this exact MCP URL; redirects are
        // disabled, and server-supplied resources or URIs are never followed.
        http = http.default_headers(headers);
    }
    let client = http
        .build()
        .map_err(|_| anyhow!("cannot initialize MCP HTTP client"))?;
    Ok((client, bearer))
}

// Kernel/MXC setup is synchronous. Keep it off a runtime worker; a queued
// start whose session has gone away must not start a child. An already-running
// OS setup drops its process guard upon return if the owner was cancelled.
async fn start_stdio(
    program: &Path,
    args: &[String],
    policy: &Policy,
    cwd: &Path,
) -> Result<stdio::ServerIo> {
    let (program, args, policy, cwd) = (
        program.to_owned(),
        args.to_vec(),
        policy.clone(),
        cwd.to_owned(),
    );
    let cancelled = CancellationToken::new();
    let _owner = cancelled.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        ensure!(!cancelled.is_cancelled(), "MCP server start cancelled");
        let io = stdio::spawn_io(&program, &args, &policy, &cwd)
            .map_err(|_| anyhow!("cannot start configured MCP server under the current policy"))?;
        ensure!(!cancelled.is_cancelled(), "MCP server start cancelled");
        Ok(io)
    })
    .await
    .map_err(|_| anyhow!("cannot initialize MCP stdio transport"))?
}

pub(super) async fn connect(endpoint: &Endpoint, policy: &Policy, cwd: &Path) -> Result<Client> {
    timeout(HANDSHAKE, async {
        let closed = CancellationToken::new();
        let startup = closed.clone().drop_guard();
        let (session, child, bearer) = match endpoint {
            Endpoint::Stdio { program, args } => {
                let io = start_stdio(program, args, policy, cwd).await?;
                let transport = AsyncRwTransport::<RoleClient, _, _>::new(io.stdout, io.stdin)
                    .with_max_line_length(MAX_FRAME);
                let session = identity()
                    .serve_with_lifecycle(transport, lifecycle())
                    .await
                    .map_err(|_| anyhow!("MCP stdio negotiation failed"))?;
                (session, Some(io.guard), None)
            }
            Endpoint::Http { url, bearer_env } => {
                ensure!(policy.allows_network(), "MCP network access is disabled");
                let (endpoint, key) = (url.clone(), bearer_env.clone());
                let (http, bearer) =
                    tokio::task::spawn_blocking(move || http_client(&endpoint, key.as_deref()))
                        .await
                        .map_err(|_| anyhow!("cannot initialize MCP HTTP client"))??;
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone())
                    .max_concurrent_requests(1)
                    .max_sse_event_size(MAX_FRAME)
                    .max_json_response_size(MAX_FRAME)
                    .max_error_response_size(0)
                    .control_request_timeout(Duration::from_secs(1))
                    .reinit_on_expired_session(false);
                config.retry_config = Arc::new(NeverRetry::default());
                let transport = WorkerTransport::spawn_with_ct(
                    StreamableHttpClientWorker::new(http, config),
                    closed.child_token(),
                );
                let session = identity()
                    .serve_with_lifecycle(transport, lifecycle())
                    .await
                    .map_err(|_| anyhow!("MCP HTTP negotiation failed"))?;
                (session, None, bearer)
            }
        };
        ensure!(
            session
                .peer_info()
                .is_some_and(|info| info.capabilities.tools.is_some()),
            "server does not advertise MCP tools"
        );
        Ok(Client {
            session,
            child: SyncMutex::new(child),
            closed: startup.disarm(),
            gate: Mutex::new(()),
            bearer,
        })
    })
    .await
    .map_err(|_| anyhow!("MCP connection timed out"))?
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn contains_bearer(s: &str, bearer: Option<&str>) -> bool {
    bearer.is_some_and(|token| s.contains(token))
}

// For already-built JSON arguments, test the wire budget without allocating
// an unbounded second copy. serde_json aborts at the first over-budget write.
fn fits_wire<T: Serialize>(value: &T, limit: usize) -> bool {
    struct Budget(usize);
    impl Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| io::Error::other("limit"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Budget(limit), value).is_ok()
}

impl Client {
    pub(super) fn close(&self) {
        // Signal the SDK even when an Invocation still owns this Client.
        // Its normal async shutdown drops the transport; it may send the
        // protocol's bounded, same-endpoint HTTP session cleanup.
        self.closed.cancel();
        self.session.cancellation_token().cancel();
        let child = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(child);
    }

    // A local observation, not an extra network probe. Stateless HTTP may
    // have no open connection between operations.
    pub(super) fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
            || self.session.is_closed()
            || self.session.peer().is_transport_closed()
    }

    async fn while_open<T>(
        &self,
        limit: Duration,
        timeout_error: &'static str,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        ensure!(!self.is_closed(), "{DISCONNECTED}");
        tokio::select! {
            biased;
            () = self.closed.cancelled() => bail!("{DISCONNECTED}"),
            result = timeout(limit, work) => result.map_err(|_| anyhow!(timeout_error))?,
        }
    }

    pub(super) async fn list(&self) -> Result<Vec<(String, Value)>> {
        self.while_open(LIST, "MCP tool discovery timed out", async {
            let _permit = self.gate.lock().await;
            let mut tools = Vec::new();
            let mut names = BTreeSet::new();
            let mut cursors = BTreeSet::new();
            let mut bytes = 0usize;
            let mut received = 0usize;
            let mut params = None;
            for _ in 0..MAX_PAGES {
                let page = self
                    .session
                    .list_tools(params)
                    .await
                    .map_err(|_| anyhow!("MCP tool discovery failed"))?;
                received += page.tools.len();
                ensure!(received <= MAX_TOOLS, "too many MCP tools");
                for tool in page.tools {
                    let name = tool.name.into_owned();
                    if contains_bearer(&name, self.bearer.as_deref()) {
                        continue;
                    }
                    ensure!(
                        valid_name(&name) && names.insert(name.clone()),
                        "invalid or duplicate MCP tool name"
                    );
                    let schema = Value::Object(Arc::unwrap_or_clone(tool.input_schema));
                    // The SDK frame limit already bounds the parsed schema.
                    let encoded = serde_json::to_string(&schema)
                        .map_err(|_| anyhow!("invalid MCP tool schema"))?;
                    let usable = encoded.len() <= MAX_SCHEMA
                        && !contains_bearer(&encoded, self.bearer.as_deref());
                    // Preserve a safe tool name for /mcp even if its schema is
                    // withheld. Null is never accepted as a tool input schema.
                    bytes += name.len() + if usable { encoded.len() } else { 0 };
                    ensure!(bytes <= MAX_CATALOG, "MCP catalog exceeds the size limit");
                    tools.push((name, if usable { schema } else { Value::Null }));
                }
                let Some(cursor) = page.next_cursor else {
                    return Ok(tools);
                };
                ensure!(
                    cursor.len() <= 1024 && cursors.insert(cursor.clone()),
                    "invalid MCP pagination"
                );
                params = Some(PaginatedRequestParams::default().with_cursor(Some(cursor)));
            }
            bail!("MCP catalog exceeds the page limit")
        })
        .await
    }

    pub(super) async fn call(&self, name: &str, args: Map<String, Value>) -> Result<String> {
        ensure!(
            valid_name(name) && fits_wire(&args, MAX_CALL),
            "invalid or oversized MCP call"
        );
        self.while_open(CALL, "MCP tool call timed out", async {
            let _permit = self.gate.lock().await;
            let params = CallToolRequestParams::new(name.to_owned()).with_arguments(args);
            // One call, never an automatic follow-up, task poll, or replay when
            // a transport fails after sending. Dropping the SDK request signals
            // cancellation, but does not imply its effects were rolled back.
            let response = self
                .session
                .call_tool_once(params)
                .await
                .map_err(|_| anyhow!("MCP tool call failed"))?;
            let CallToolResponse::Complete(result) = response else {
                bail!("MCP tool requested an unsupported follow-up")
            };
            output(result, self.bearer.as_deref())
        })
        .await
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

fn direction_format(c: char) -> bool {
    // Unicode Bidi_Control plus deprecated directional formatting controls.
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
    )
}

fn append_result(text: &mut String, part: &str) -> Result<()> {
    ensure!(part.len() <= MAX_RESULT - text.len(), "{RESULT_WITHHELD}");
    text.push_str(part);
    Ok(())
}

fn render_part(text: &mut String, part: &str, json: bool) -> Result<()> {
    let mut start = 0;
    for (index, c) in part.char_indices() {
        let bidi = direction_format(c);
        if !bidi && (!c.is_control() || matches!(c, '\n' | '\t')) {
            continue;
        }
        append_result(text, &part[start..index])?;
        if bidi || json {
            // A visible escape in the terminal, and still a valid escape in a
            // JSON string. Ordinary C0 escapes produced by serde stay intact.
            append_result(text, &format!("\\u{:04x}", c as u32))?;
        }
        start = index + c.len_utf8();
    }
    append_result(text, &part[start..])
}

#[derive(Default)]
struct CredentialView {
    fields: String,
    values: String,
}

impl CredentialView {
    // Bounded by the successful source budget check for each part. Decoded
    // string bytes cannot exceed the corresponding JSON encoding. Join
    // adjacent text/JSON strings with and without field names, so ordinary
    // response framing cannot obscure an echoed token.
    fn push(&mut self, part: &str, key: bool) {
        let visible = part
            .chars()
            .filter(|&c| !(c.is_whitespace() || c.is_control() || direction_format(c)));
        self.fields.extend(visible.clone());
        if !key {
            self.values.extend(visible);
        }
    }

    fn structured(&mut self, data: &Value) {
        match data {
            Value::String(s) => self.push(s, false),
            Value::Array(items) => items.iter().for_each(|value| self.structured(value)),
            Value::Object(fields) => {
                for (name, value) in fields {
                    self.push(name, true);
                    self.structured(value);
                }
            }
            Value::Number(n) => self.push(&n.to_string(), false),
            Value::Bool(b) => self.push(if *b { "true" } else { "false" }, false),
            Value::Null => self.push("null", false),
        }
    }
}

fn output(result: CallToolResult, bearer: Option<&str>) -> Result<String> {
    ensure!(result.is_error != Some(true), "MCP tool reported an error");
    let mut text = String::new();
    let mut source_bytes = 0;
    let mut has_part = false;
    let mut credential_view = bearer.map(|_| CredentialView::default());
    let mut push = |part: &str, json: bool| -> Result<()> {
        let separator = usize::from(has_part);
        ensure!(
            part.len() + separator <= MAX_RESULT - source_bytes,
            "{RESULT_WITHHELD}"
        );
        source_bytes += part.len() + separator;
        if has_part {
            append_result(&mut text, "\n")?;
        }
        has_part = true;
        render_part(&mut text, part, json)
    };
    for block in result.content {
        // No URLs are followed and no embedded images, resources, prompts,
        // metadata or server instructions are promoted into context.
        match block.as_text() {
            Some(value) => {
                push(&value.text, false)?;
                if let Some(view) = &mut credential_view {
                    view.push(&value.text, false);
                }
            }
            None => push("[non-text MCP content omitted]", false)?,
        }
    }
    if let Some(data) = result.structured_content {
        ensure!(fits_wire(&data, MAX_RESULT), "{RESULT_WITHHELD}");
        let encoded = serde_json::to_string(&data).map_err(|_| anyhow!("invalid MCP result"))?;
        push(&encoded, true)?;
        if let Some(view) = &mut credential_view {
            view.structured(&data);
        }
    }
    if let (Some(token), Some(view)) = (bearer, credential_view) {
        ensure!(
            !text.contains(token) && !view.fields.contains(token) && !view.values.contains(token),
            "{RESULT_WITHHELD}"
        );
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use rmcp::model::ContentBlock;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader, DuplexStream};

    use super::*;

    fn memory_client(child: Option<stdio::ChildGuard>) -> (Arc<Client>, DuplexStream) {
        let (pipe, remote) = tokio::io::duplex(4096);
        let (stdout, stdin) = tokio::io::split(pipe);
        let closed = CancellationToken::new();
        let session = rmcp::service::serve_directly(
            identity(),
            AsyncRwTransport::<RoleClient, _, _>::new(stdout, stdin),
            None,
        );
        let client = Arc::new(Client {
            session,
            child: SyncMutex::new(child),
            closed,
            gate: Mutex::new(()),
            bearer: None,
        });
        (client, remote)
    }

    #[tokio::test]
    async fn close_disconnects_a_retained_client_and_ends_an_in_flight_call() {
        let (client, remote) = memory_client(None);
        let retained = Arc::clone(&client);
        assert!(!retained.is_closed());
        let invocation = tokio::spawn({
            let retained = Arc::clone(&retained);
            async move { retained.call("echo", Map::new()).await }
        });
        let mut remote = BufReader::new(remote);
        let mut request = String::new();
        let bound = Duration::from_secs(5);
        timeout(bound, remote.read_line(&mut request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&request).unwrap()["method"],
            "tools/call"
        );
        // The ordinary fixture has not replied yet. A retained tool handle
        // must not keep the call or transport alive after the binding closes.
        client.close();
        retained.close();
        assert!(retained.is_closed());
        assert_eq!(
            timeout(bound, invocation)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .to_string(),
            DISCONNECTED
        );
        assert_eq!(retained.list().await.unwrap_err().to_string(), DISCONNECTED);
        assert_eq!(
            retained
                .call("echo", Map::new())
                .await
                .unwrap_err()
                .to_string(),
            DISCONNECTED
        );
        let mut remaining = String::new();
        timeout(bound, remote.read_to_string(&mut remaining))
            .await
            .unwrap()
            .unwrap();
        // SDK cancellation notices are allowed, but there must be no second
        // request while the original Arc and the retained tool still exist.
        assert!(!remaining.contains("tools/call"));
        assert!(!remaining.contains("tools/list"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn close_drops_the_stdio_guard_while_the_client_is_retained() {
        let ws = tempfile::tempdir().unwrap();
        let policy = Policy::read_only([ws.path().to_owned()]);
        let io = stdio::spawn_io(Path::new("/bin/cat"), &[], &policy, ws.path());
        if crate::sandbox::warning(&policy).is_some() {
            assert!(io.is_err(), "no unconfined fallback");
            return;
        }
        let stdio::ServerIo {
            stdin: _keep_stdin_open,
            mut stdout,
            guard,
        } = io.unwrap();
        let (client, _keep_sdk_pipe_open) = memory_client(Some(guard));
        let retained = Arc::clone(&client);
        client.close();
        // EOF while the fixture's input is still open verifies that release
        // comes from the process guard, not a pipe or client being dropped.
        assert_eq!(
            timeout(Duration::from_secs(5), stdout.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert!(retained.is_closed());
        drop(retained);
    }

    #[test]
    fn fixed_errors_and_dedicated_credential_names() {
        for bad in [
            "SAKANA_API_KEY",
            "HOME",
            "OMS_MCP__TOKEN",
            "OMS_MCP_a_TOKEN",
        ] {
            assert!(!safe_env_name(bad));
        }
        assert!(safe_env_name("OMS_MCP_MY_DOCS_TOKEN"));
    }

    #[test]
    fn exact_wire_budget_counts_serialized_arguments() {
        let value = json!({"a":"abc\n"});
        let bytes = serde_json::to_vec(&value).unwrap().len();
        assert!(fits_wire(&value, bytes));
        assert!(!fits_wire(&value, bytes - 1));
    }

    #[test]
    fn result_returns_only_text_and_structured_data() {
        let mut result = CallToolResult::success(vec![
            ContentBlock::text("receipt"),
            ContentBlock::image("not exposed", "image/png"),
        ]);
        result.structured_content = Some(json!({"ok":true}));
        assert_eq!(
            output(result, None).unwrap(),
            "receipt\n[non-text MCP content omitted]\n{\"ok\":true}"
        );
    }

    #[test]
    fn remote_errors_and_credential_echo_are_not_disclosed() {
        let secret = "synthetic-example-token";
        assert_eq!(
            output(
                CallToolResult::error(vec![ContentBlock::text("private remote failure")]),
                None
            )
            .unwrap_err()
            .to_string(),
            "MCP tool reported an error"
        );
        for source in [
            secret.to_owned(),
            "synthetic-\u{1b}example-token".to_owned(),
        ] {
            assert_eq!(
                output(
                    CallToolResult::success(vec![ContentBlock::text(source)]),
                    Some(secret)
                )
                .unwrap_err()
                .to_string(),
                "MCP result withheld"
            );
        }
    }

    #[test]
    fn split_placeholder_in_ordinary_result_framing_is_withheld() {
        let token = "sample-list-reference";
        let blocks = CallToolResult::success(vec![
            ContentBlock::text("sample-list-"),
            ContentBlock::text("reference"),
        ]);
        let mut mixed = CallToolResult::success(vec![ContentBlock::text("sample-")]);
        mixed.structured_content = Some(json!({"a": "list-\t", "b": ["reference"]}));
        let mut structured = CallToolResult::success(vec![]);
        structured.structured_content = Some(json!({"a": ["sample-", "list-"], "b": "reference"}));
        for result in [blocks, mixed, structured] {
            assert_eq!(
                output(result, Some(token)).unwrap_err().to_string(),
                RESULT_WITHHELD
            );
        }
    }

    #[test]
    fn ordinary_structured_scalar_parts_share_the_same_display_filter() {
        let mut result = CallToolResult::success(Vec::new());
        result.structured_content = Some(json!({"items":["sample",42]}));
        assert_eq!(
            output(result, Some("sample42")).unwrap_err().to_string(),
            RESULT_WITHHELD
        );
    }

    #[test]
    fn direction_formats_are_visible_without_changing_normal_rtl_or_cjk_text() {
        let mut result = CallToolResult::success(vec![ContentBlock::text(
            "日本語 שלום \u{2067}مرحبا\u{2069}",
        )]);
        let data = json!({"display": "\u{061c}مرحبا\u{200f} 日本語"});
        result.structured_content = Some(data.clone());
        let rendered = output(result, Some("example-unrelated")).unwrap();
        let (text, json) = rendered.split_once('\n').unwrap();
        assert_eq!(text, "日本語 שלום \\u2067مرحبا\\u2069");
        assert_eq!(json, r#"{"display":"\u061cمرحبا\u200f 日本語"}"#);
        assert_eq!(serde_json::from_str::<Value>(json).unwrap(), data);
        assert!(!rendered.chars().any(direction_format));
    }

    #[test]
    fn source_and_visible_escapes_share_the_result_limit() {
        let fits = "\u{200e}".repeat(MAX_RESULT / 6);
        let exact = format!("{fits}{}", "a".repeat(MAX_RESULT % 6));
        assert_eq!(
            output(
                CallToolResult::success(vec![ContentBlock::text(exact)]),
                None
            )
            .unwrap()
            .len(),
            MAX_RESULT
        );
        let mut json = CallToolResult::success(vec![]);
        json.structured_content = Some(json!({"display": fits}));
        for result in [
            json,
            CallToolResult::success(vec![ContentBlock::text("\u{1b}".repeat(MAX_RESULT + 1))]),
        ] {
            assert_eq!(
                output(result, None).unwrap_err().to_string(),
                RESULT_WITHHELD
            );
        }
    }

    #[test]
    fn plaintext_is_loopback_only_and_never_takes_credentials() {
        for (url, key) in [
            ("http://example.invalid/mcp", None),
            ("http://localhost/mcp", None),
            ("http://127.0.0.1/mcp", Some("OMS_MCP_DOCS_TOKEN")),
            ("https://placeholder:placeholder@example.invalid/mcp", None),
            ("https://example.invalid/mcp?query", None),
        ] {
            assert!(http_client(url, key).is_err());
        }
    }
}
