//! One deliberate, name-and-port-pinned read of a local server's tool catalog.
//! This is not part of provider, session, or tool-registry startup.
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::num::NonZeroU16;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use rmcp::model::{
    ClientCapabilities, ClientConfig, Implementation, PaginatedRequestParams, ProtocolVersion,
};
use rmcp::service::{Peer, RoleClient};
use rmcp::transport::{
    streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
};
use rmcp::{ClientLifecycleMode, ClientServiceExt};
use serde::Serialize;

use super::{read_config, valid_name, Declaration};

const DEADLINE: Duration = Duration::from_secs(12);
const MAX_PAGE_BYTES: usize = 256 * 1024;
const MAX_PAGES: usize = 16;
const MAX_CURSOR_BYTES: usize = 1024;
const MAX_TOOLS: usize = 256;

/// Construct the destination from the operator's port, never from a server or
/// workspace string. The user declaration must agree exactly; there is no DNS,
/// workspace fallback, URL token, or implicit approval on a future invocation.
fn confirmed_endpoint(user: Option<&Path>, name: &str, port: NonZeroU16) -> Result<String> {
    ensure!(valid_name(name), "invalid MCP server name");
    let user = user
        .filter(|p| p.is_absolute())
        .context(
            "MCP discovery requires an absolute user configuration location; set SAKANA_HOME to an absolute path",
        )?;
    let mut table = read_config(
        user.parent()
            .context("missing user configuration directory")?,
        Path::new(
            user.file_name()
                .context("missing user configuration filename")?,
        ),
        true,
    )
    .map_err(|e| anyhow!("{e}"))?;
    let declaration = table
        .remove(name)
        .context("server is not declared in user configuration")?;
    let declaration: Declaration = declaration
        .try_into()
        .map_err(|_| anyhow!("invalid user MCP declaration"))?;
    let expected = format!("http://127.0.0.1:{port}/mcp");
    ensure!(matches!(declaration, Declaration::Http { url } if url == expected),
        "expected a user-declared streamable-http server matching the confirmed loopback port and /mcp path");
    Ok(expected)
}

async fn tool_names(peer: &Peer<RoleClient>) -> Result<BTreeSet<String>> {
    ensure!(
        peer.peer_info()
            .is_some_and(|info| info.capabilities.tools.is_some()),
        "server does not advertise MCP tools"
    );
    let mut names = BTreeSet::new();
    let mut cursors = BTreeSet::new();
    let mut params = None;
    for _ in 0..MAX_PAGES {
        let page = peer
            .list_tools(params)
            .await
            .map_err(|_| anyhow!("MCP tool listing failed"))?;
        ensure!(
            names.len() + page.tools.len() <= MAX_TOOLS,
            "MCP catalog exceeds the tool limit"
        );
        for tool in page.tools {
            // Emit only names, never descriptions, instructions, schemas, icons
            // or server errors. No registry mutation or model-facing call.
            let name = tool.name.into_owned();
            ensure!(
                !name.is_empty()
                    && name.len() <= 128
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')),
                "MCP catalog contains an unsupported tool name"
            );
            ensure!(
                names.insert(name),
                "MCP catalog contains a duplicate tool name"
            );
        }
        let Some(cursor) = page.next_cursor else {
            return Ok(names);
        };
        // The cursor is opaque; Some("") is a valid request for another
        // page. Bound resource use and reject a cursor we have already seen.
        ensure!(
            cursor.len() <= MAX_CURSOR_BYTES,
            "MCP catalog cursor exceeds {MAX_CURSOR_BYTES} bytes"
        );
        ensure!(
            cursors.insert(cursor.clone()),
            "MCP catalog returned a repeated cursor"
        );
        params = Some(PaginatedRequestParams::default().with_cursor(Some(cursor)));
    }
    anyhow::bail!("MCP catalog exceeds the page limit")
}

async fn fetch(endpoint: String) -> Result<BTreeSet<String>> {
    let http = mcp_http::Client::builder()
        .no_proxy()
        .redirect(mcp_http::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| anyhow!("could not initialize the MCP HTTP client"))?;
    let config = StreamableHttpClientTransportConfig::with_uri(endpoint)
        .max_concurrent_requests(1)
        .max_sse_event_size(MAX_PAGE_BYTES)
        .max_json_response_size(MAX_PAGE_BYTES)
        .max_error_response_size(0)
        .control_request_timeout(Duration::from_secs(1))
        .reinit_on_expired_session(false);
    let transport = StreamableHttpClientTransport::with_client(http, config);
    // No roots, sampling, elicitation, environment, session or provider credentials.
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("oms-catalog", env!("CARGO_PKG_VERSION")),
    )
    .serve_with_lifecycle(
        transport,
        ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        },
    )
    .await
    .map_err(|_| anyhow!("could not negotiate MCP with the confirmed local server"))?;
    let result = tool_names(client.peer()).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), client.cancel()).await;
    result
}

#[derive(Serialize)]
struct Catalog<'a> {
    server: &'a str,
    tools: BTreeSet<String>,
}

pub(crate) async fn catalog(
    user: Option<&Path>,
    name: &str,
    port: NonZeroU16,
    json: bool,
) -> Result<()> {
    let endpoint = confirmed_endpoint(user, name, port)?;
    let tools = tokio::time::timeout(DEADLINE, fetch(endpoint))
        .await
        .context("MCP discovery timed out")??;
    let catalog = Catalog {
        server: name,
        tools,
    };
    crate::ignore_broken_pipe(write_catalog(&mut io::stdout().lock(), &catalog, json))?;
    Ok(())
}

fn write_catalog(out: &mut impl Write, catalog: &Catalog<'_>, json: bool) -> io::Result<()> {
    if json {
        serde_json::to_writer(&mut *out, catalog)?;
        return writeln!(out);
    }
    writeln!(
        out,
        "MCP server {}: {} tools (catalog only)",
        catalog.server,
        catalog.tools.len()
    )?;
    for tool in &catalog.tools {
        writeln!(out, "  {tool}")?;
    }
    Ok(())
}
