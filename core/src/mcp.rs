//! Explicit native MCP for a single OMS conversation.
//!
//! A declaration is never
//! a grant: the frontend supplies an operator-pinned profile before launch.
//! No process-global registration or ambient subagent/Plan inheritance.
mod approval;
mod credentials;
mod ownership;
use credentials::bearer_value;
pub use credentials::capture_bearers_before_threads;
mod peer;
mod schema;
pub(crate) mod stdio;

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use futures::future::join_all;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use crate::client::protocol::ToolSpec;
use crate::error::ToolCancelled;
use crate::policy::Policy;
use crate::tools::registry::{root_registry, ModuleSpec};
use crate::tools::tooldefs::{ToolArgs, ToolImpl, ToolOutput};
use crate::tools::{ToolCapability, ToolRegistry};
pub use approval::ApprovalView;
use approval::Approvals;

/// Build the manual numeric-loopback catalog client.
///
/// A TLS-enabled reqwest needs a per-client backend even for plain
/// HTTP. Use the same established provider as live MCP; no ambient default,
/// certificate exceptions, redirects or proxy. The CLI still pins the URL.
pub fn loopback_catalog_http_builder() -> Result<mcp_http::ClientBuilder> {
    Ok(mcp_http::Client::builder()
        .tls_backend_preconfigured(peer::tls_config(false)?)
        .no_proxy()
        .redirect(mcp_http::redirect::Policy::none())
        .retry(mcp_http::retry::never()))
}

/// An endpoint fixed by the operator; no model argument selects a command,
/// network destination, header, bearer, or another client's tool.
#[derive(Clone)]
pub enum Endpoint {
    Stdio {
        program: PathBuf,
        args: Vec<String>,
    },
    Http {
        url: String,
        bearer_env: Option<String>,
    },
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stdio { .. } => "Stdio([configured])",
            Self::Http { .. } => "Http([configured])",
        })
    }
}

/// A snapshot of one operator policy, separate from the project declaration.
/// An unavailable/mismatched pinned declaration has no endpoint.
#[derive(Clone)]
pub struct ServerGrant {
    pub scope: String,
    pub name: String,
    pub endpoint: Option<Endpoint>,
    pub tools: Vec<String>,
    pub allow: Vec<(String, Map<String, Value>)>,
}
impl fmt::Debug for ServerGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerGrant")
            .field("scope", &self.scope)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

const MAX_SERVERS: usize = 16;
const MAX_TOOLS_PER_SERVER: usize = 256;
const MAX_ARGUMENTS: usize = 64 * 1024;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(8);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// What the agent model layer owns: a binding-local tool backend. Process
/// handles, protocol objects and the approval driver belong to the backend,
/// not to the general agent registry or to every subagent.
pub(crate) trait Binding: fmt::Debug + Send + Sync {
    fn close(&self);
    fn connecting(&self) -> bool;
    fn registry(&self) -> Option<&ToolRegistry>;
    fn approval(&self) -> Option<ApprovalView>;
    fn decide(&self, id: u64, allow: bool) -> bool;
    fn status(&self) -> Vec<String>;
    fn initialize<'a>(
        &'a self,
        policy: &'a Policy,
        cwd: &'a Path,
        activation: &'a crate::project_config::ToolActivation,
    ) -> futures::future::BoxFuture<'a, ()>;
}

pub(crate) struct Runtime {
    grants: Vec<ServerGrant>,
    interactive: bool,
    snapshot: OnceCell<Snapshot>,
    owners: ownership::SessionPeers<peer::Client>,
    approvals: Arc<Approvals>,
    closed: CancellationToken,
}

impl fmt::Debug for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpSession")
            .field("server_count", &self.grants.len())
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Snapshot {
    registry: ToolRegistry,
    servers: Vec<ServerStatus>,
}
struct ServerStatus {
    label: String,
    peer: Option<Arc<peer::Client>>,
    status: &'static str,
    names: Vec<String>,
}
impl ServerStatus {
    fn failed(label: String, status: &'static str) -> Self {
        Self {
            label,
            peer: None,
            status,
            names: vec![],
        }
    }
}
type Catalog = Vec<(String, Value)>;
type SessionPeer = (Arc<peer::Client>, Catalog);

impl Binding for Runtime {
    fn close(&self) {
        self.closed.cancel();
        self.owners.finish(peer::Client::close);
    }
    fn connecting(&self) -> bool {
        !self.closed.is_cancelled() && self.snapshot.get().is_none()
    }
    fn registry(&self) -> Option<&ToolRegistry> {
        if self.closed.is_cancelled() {
            return None;
        }
        self.snapshot.get().map(|s| &s.registry)
    }
    fn approval(&self) -> Option<ApprovalView> {
        if self.closed.is_cancelled() {
            return None;
        }
        self.approvals.first()
    }
    fn decide(&self, id: u64, allow: bool) -> bool {
        !self.closed.is_cancelled() && self.approvals.decide(id, allow)
    }
    fn status(&self) -> Vec<String> {
        if self.closed.is_cancelled() {
            return vec!["MCP session closed".into()];
        }
        let Some(snapshot) = self.snapshot.get() else {
            return vec!["Connecting to operator-configured MCP servers...".into()];
        };
        if snapshot.servers.is_empty() {
            return vec!["No MCP servers enabled in the operator profile.".into()];
        }
        let mut rows = vec!["Session MCP servers and tools".to_owned()];
        for server in &snapshot.servers {
            let state = if server.peer.as_ref().is_some_and(|p| p.is_closed()) {
                "disconnected"
            } else {
                server.status
            };
            rows.push(format!("{}: {state}", server.label));
            for name in &server.names {
                rows.push(format!("  {name}"));
            }
        }
        rows
    }

    fn initialize<'a>(
        &'a self,
        policy: &'a Policy,
        cwd: &'a Path,
        activation: &'a crate::project_config::ToolActivation,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            tokio::select! {biased; ()=self.closed.cancelled()=>(), _=self.snapshot.get_or_init(|| self.discover(policy,cwd,activation))=>()}
        })
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.close();
    }
}

impl Runtime {
    pub(crate) fn new(grants: Vec<ServerGrant>, interactive: bool) -> Self {
        Self {
            grants,
            interactive,
            snapshot: OnceCell::new(),
            owners: ownership::SessionPeers::default(),
            approvals: Arc::new(Approvals::default()),
            closed: CancellationToken::new(),
        }
    }

    async fn discover(
        &self,
        policy: &Policy,
        cwd: &Path,
        activation: &crate::project_config::ToolActivation,
    ) -> Snapshot {
        let mut snapshot = Snapshot::default();
        let mut labels = BTreeSet::new();
        if self.grants.len() > MAX_SERVERS
            || !self.grants.iter().all(|g| {
                matches!(g.scope.as_str(), "workspace" | "user")
                    && schema::identifier(&g.name)
                    && labels.insert((&g.scope, &g.name))
            })
        {
            snapshot.servers.push(ServerStatus::failed(
                "profile".into(),
                "invalid configuration",
            ));
            return snapshot;
        }
        // Concurrent, each with its own wall-clock bound: an unresponsive
        // sibling cannot multiply the discovery budget by the server count.
        let catalogs = join_all(
            self.grants
                .iter()
                .map(|g| discover_one(g, policy, cwd, activation, &self.owners)),
        )
        .await;
        for (grant, result) in self.grants.iter().zip(catalogs) {
            let label = format!("{}/{}", grant.scope, grant.name);
            match result {
                Err(reason) => snapshot.servers.push(ServerStatus::failed(label, reason)),
                Ok((peer, tools)) => {
                    let mut status = ServerStatus {
                        label,
                        peer: Some(Arc::clone(&peer)),
                        status: "connected",
                        names: vec![],
                    };
                    for (native, schema) in tools {
                        if !grant.tools.contains(&native) {
                            status.names.push(format!("{native} (not enabled)"));
                            continue;
                        }
                        let name = wire_name(&grant.scope, &grant.name, &native);
                        if snapshot.registry.contains_name(&name)
                            || root_registry().contains_name(&name)
                        {
                            status.names.push(format!("{native} (name already used)"));
                            continue;
                        }
                        let Some(parameters) = schema::parameters(&schema) else {
                            status.names.push(format!("{native} (input schema unsupported or withheld; bounded, self-contained objects only; see docs/MCP.md)"));
                            continue;
                        };
                        let spec = ToolSpec::mcp(
                            &name,
                            &format!("Operator-enabled MCP tool {native} on {}.", status.label),
                            parameters,
                        );
                        let endpoint = grant.endpoint.as_ref().expect("success needs an endpoint");
                        let cap = match endpoint {
                            Endpoint::Stdio { .. } => ToolCapability::ProcessExec,
                            Endpoint::Http { .. } => ToolCapability::Network,
                        };
                        let tool = Arc::new(Invocation {
                            client: Arc::clone(&peer),
                            native: native.clone(),
                            server: status.label.clone(),
                            approve: Arc::clone(&self.approvals),
                            closed: self.closed.clone(),
                            interactive: self.interactive,
                            policy: policy.clone(),
                            cwd: cwd.to_owned(),
                            cap,
                            preapproved: grant
                                .allow
                                .iter()
                                .filter(|(t, _)| t == &native)
                                .map(|(_, args)| args.clone())
                                .collect(),
                        });
                        let module = Arc::new(ModuleSpec::new(
                            &format!("@mcp/{}", status.label),
                            &status.label,
                            "Operator-enabled MCP server",
                            true,
                        ));
                        snapshot.registry.register(
                            &module,
                            spec,
                            ToolImpl::from_async_fn(move |args| Arc::clone(&tool).run(args)),
                            vec![cap],
                        );
                        status.names.push(status_tool(&native, &name, activation));
                    }
                    snapshot.servers.push(status);
                }
            }
        }
        snapshot
    }
}

// An installed tool may still be disabled in this session. Rendering a status
// row must not grant or remove anything from the authoritative registry.
fn status_tool(
    native: &str,
    wire: &str,
    activation: &crate::project_config::ToolActivation,
) -> String {
    if activation.tool_disabled(wire) {
        format!("{native} (disabled by session settings)")
    } else {
        format!("{native} -> {wire}")
    }
}

async fn discover_one(
    g: &ServerGrant,
    policy: &Policy,
    cwd: &Path,
    activation: &crate::project_config::ToolActivation,
    owners: &ownership::SessionPeers<peer::Client>,
) -> Result<SessionPeer, &'static str> {
    if !activation.module_enabled(&format!("@mcp/{}/{}", g.scope, g.name), true) {
        return Err("disabled by session settings");
    }
    let endpoint = g
        .endpoint
        .as_ref()
        .ok_or("declaration does not match the operator profile")?;
    if matches!(endpoint, Endpoint::Stdio { .. }) {
        if let Some(reason) = stdio::policy_unavailable(policy) {
            return Err(reason);
        }
    }
    if matches!(endpoint, Endpoint::Http { .. }) && !policy.allows_network() {
        return Err("network denied by session policy");
    }
    if g.tools.len() > MAX_TOOLS_PER_SERVER
        || !g.tools.iter().all(|n| schema::identifier(n))
        || g.allow.len() > 128
    {
        return Err("invalid tool grants");
    }
    let result = tokio::time::timeout(DISCOVERY_TIMEOUT, async {
        let client = Arc::new(peer::connect(endpoint, policy, cwd).await?);
        ensure!(
            owners.attach(&client, peer::Client::close),
            "MCP session closed"
        );
        let tools = client.list().await?;
        ensure!(
            tools.len() <= MAX_TOOLS_PER_SERVER
                && tools.iter().all(|(name, _)| schema::identifier(name)),
            "unsupported catalog"
        );
        Ok::<_, anyhow::Error>((client, tools))
    })
    .await;
    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(_)) => Err("unavailable"),
        Err(_) => Err("connection timed out"),
    }
}

// Preserve useful ASCII names without concatenation ambiguity. A checked,
// fixed-length suffix binds the full (scope, server, remote name) tuple;
// a collision with ANY existing module is declined, never overwritten.
fn wire_name(scope: &str, server: &str, tool: &str) -> String {
    let mut digest = Sha256::new();
    for s in [scope, server, tool] {
        digest.update(s.as_bytes());
        digest.update([0]);
    }
    let d = digest.finalize();
    let readable = |s: &str| {
        s.chars()
            .take(18)
            .map(|c| if c == '.' { '_' } else { c })
            .collect::<String>()
    };
    let mut name = format!(
        "mcp_{}_{}_{}_",
        if scope == "user" { "u" } else { "w" },
        readable(server),
        readable(tool)
    );
    for b in &d[..8] {
        write!(name, "{b:02x}").expect("string writes do not fail");
    }
    name
}

struct Invocation {
    client: Arc<peer::Client>,
    native: String,
    server: String,
    approve: Arc<Approvals>,
    closed: CancellationToken,
    interactive: bool,
    preapproved: Vec<Map<String, Value>>,
    policy: Policy,
    cwd: PathBuf,
    cap: ToolCapability,
}
impl Invocation {
    async fn run(self: Arc<Self>, args: ToolArgs) -> Result<ToolOutput> {
        // This same guard runs even for a direct (non-provider) dispatch.
        // Permission/policy is rebound by creating a new conversation binding.
        ensure!(
            args.cwd() == self.cwd && args.policy() == &self.policy && !args.agent_state().planning,
            "MCP binding is unavailable"
        );
        ensure!(
            args.turn.is_some(),
            "MCP requires an ordinary session tool call"
        );
        ensure!(!self.client.is_closed(), "MCP server is disconnected");
        let object = args
            .args()
            .as_object()
            .context("MCP arguments must be an object")?;
        ensure!(
            serde_json::to_vec(&object)?.len() <= MAX_ARGUMENTS,
            "MCP arguments exceed the size limit"
        );
        if !self.preapproved.contains(object) {
            if !self.interactive {
                bail!("MCP tool arguments are not preapproved for headless execution");
            }
            self.approve
                .request(
                    &self.server,
                    &self.native,
                    object,
                    args.cancel(),
                    &self.closed,
                )
                .await?;
        }
        let text = tokio::select! {
            biased;
            ()=args.cancel().cancelled()=>return Err(ToolCancelled("MCP call cancelled").into()),
            ()=self.closed.cancelled()=>return Err(ToolCancelled("MCP binding closed").into()),
            res=tokio::time::timeout(CALL_TIMEOUT,self.client.call(&self.native,object.clone()))=>res.context("MCP call timed out; not retried")??,
        };
        // The provider receives an ordinary tool result, never a system,
        // developer or user message. No resource references are followed.
        Ok(ToolOutput::text(text).with_used([self.cap]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn status_distinguishes_session_disabled_names_even_when_the_profile_enables_both() {
        let river = wire_name("user", "river", "echo");
        let lake = wire_name("workspace", "lake", "echo");
        let mut activation = crate::project_config::ToolActivation::default();
        activation.disable_tool(&river);
        assert_eq!(
            status_tool("echo", &river, &activation),
            "echo (disabled by session settings)"
        );
        assert_eq!(
            status_tool("echo", &lake, &activation),
            format!("echo -> {lake}")
        );
    }

    #[test]
    fn stable_wire_names_disambiguate_scopes_servers_and_normalized_names() {
        let names = [
            wire_name("workspace", "a_b", "c"),
            wire_name("user", "a_b", "c"),
            wire_name("user", "a", "b_c"),
            wire_name("user", "a.b", "c"),
        ];
        assert_eq!(names.iter().collect::<BTreeSet<_>>().len(), 4);
        assert!(names.iter().all(|s| s.len() <= 64));
        assert_eq!(names[0], wire_name("workspace", "a_b", "c"));
    }
}
