//! MCP declarations are not a grant to connect or run. The inventory is offline.
//! Keep raw configuration and TOML errors out of both human and JSON output.

pub(super) mod profile;
mod tools;

pub(super) use tools::catalog;

use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::Result;
use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_SERVERS: usize = 128;

#[derive(Serialize)]
struct Scope {
    scope: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
    servers: Vec<Server>,
}

#[derive(Serialize)]
struct Server {
    // Never print an unchecked config key (terminal controls, huge keys).
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<&'static str>,
    status: &'static str,
}

#[derive(Deserialize)]
#[serde(tag = "transport", deny_unknown_fields)]
enum Declaration {
    #[serde(rename = "stdio")]
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
    },
    #[serde(rename = "streamable-http")]
    Http { url: String },
}

impl Declaration {
    fn kind(&self) -> Option<&'static str> {
        match self {
            Self::Stdio { command, args }
                if !command.trim().is_empty()
                    && plain_string(command)
                    && args.len() <= 64
                    && args.iter().all(|arg| plain_string(arg)) =>
            {
                Some("stdio")
            }
            Self::Http { url } => {
                let u = reqwest::Url::parse(url).ok()?;
                (plain_string(url)
                    && matches!(u.scheme(), "http" | "https")
                    && u.host_str().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.query().is_none()
                    && u.fragment().is_none())
                .then_some("streamable-http")
            }
            Self::Stdio { .. } => None,
        }
    }
}

fn plain_string(s: &str) -> bool {
    s.len() <= 4096 && !s.chars().any(char::is_control)
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn declarations(text: &str) -> Result<toml::Table, &'static str> {
    // The user's config may include credentials in other sections, and even
    // a syntax error can quote its source line. Never forward parser errors.
    let mut table: toml::Table = toml::from_str(text).map_err(|_| "invalid TOML")?;
    for key in ["runtime", "mcp", "servers"] {
        if key == "servers" && table.keys().any(|k| k != "servers") {
            return Err("unknown runtime.mcp setting");
        }
        let Some(value) = table.remove(key) else {
            return Ok(toml::Table::new());
        };
        let toml::Value::Table(next) = value else {
            return Err("expected runtime.mcp.servers to be a table");
        };
        table = next;
    }
    if table.len() > MAX_SERVERS {
        return Err("too many MCP declarations");
    }
    Ok(table)
}

fn inventory(table: toml::Table) -> Vec<Server> {
    let mut entries: Vec<_> = table.into_iter().collect();
    entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    entries
        .into_iter()
        .map(|(name, value)| {
            if !valid_name(&name) {
                return Server {
                    name: None,
                    transport: None,
                    status: "invalid name",
                };
            }
            let declaration: Option<Declaration> = value.try_into().ok();
            let transport = declaration.as_ref().and_then(Declaration::kind);
            Server {
                name: Some(name),
                transport,
                status: if transport.is_some() {
                    "declared"
                } else {
                    "invalid configuration"
                },
            }
        })
        .collect()
}

/// Use a capability rooted at the chosen scope; a workspace cannot make us
/// inspect an unrelated file by pointing its config outside the workspace.
fn read_config(root: &Path, path: &Path, optional_root: bool) -> Result<toml::Table, &'static str> {
    let dir = match Dir::open_ambient_dir(root, cap_std::ambient_authority()) {
        Ok(dir) => dir,
        Err(e) if optional_root && e.kind() == io::ErrorKind::NotFound => {
            return Ok(toml::Table::new())
        }
        Err(_) => return Err("cannot open configuration directory"),
    };
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = match dir.open_with(path, &options) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(_) => return Err("cannot open configuration"),
    };
    let meta = file
        .metadata()
        .map_err(|_| "cannot inspect configuration")?;
    if !meta.is_file() {
        return Err("configuration must be a regular file");
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err("configuration exceeds 1 MiB");
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read configuration")?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err("configuration exceeds 1 MiB");
    }
    declarations(std::str::from_utf8(&bytes).map_err(|_| "configuration is not UTF-8")?)
}

fn scope(scope: &'static str, result: Result<toml::Table, &'static str>) -> Scope {
    match result {
        Ok(table) => Scope {
            scope,
            servers: inventory(table),
            error: None,
        },
        Err(error) => Scope {
            scope,
            servers: vec![],
            error: Some(error),
        },
    }
}

fn scopes(user: Option<&Path>, cwd: &Path) -> [Scope; 2] {
    let user = user.and_then(|p| Some((p.parent()?, Path::new(p.file_name()?))));
    [
        scope(
            "user",
            user.map_or(Err("no user configuration directory"), |(root, path)| {
                read_config(root, path, true)
            }),
        ),
        scope(
            "workspace",
            read_config(cwd, Path::new(".sakana/config.toml"), false),
        ),
    ]
}

pub(super) fn offline_rows(user: Option<&Path>, cwd: &Path) -> Vec<String> {
    let mut rows = vec!["Configuration only; connections not checked.".to_owned()];
    for scope in scopes(user, cwd) {
        if let Some(error) = scope.error {
            rows.push(format!("{}: {error}", scope.scope));
        } else if scope.servers.is_empty() {
            rows.push(format!("{}: no servers declared", scope.scope));
        }
        for server in scope.servers {
            rows.push(format!(
                "{}: {}  {}  {}",
                scope.scope,
                server.name.as_deref().unwrap_or("<invalid name>"),
                server.transport.unwrap_or("-"),
                if server.transport.is_some() {
                    "configured"
                } else {
                    server.status
                }
            ));
        }
    }
    rows
}

pub(super) fn list(user: Option<&Path>, cwd: &Path, json: bool) -> Result<()> {
    let scopes = scopes(user, cwd);
    crate::ignore_broken_pipe(write_report(&mut io::stdout().lock(), &scopes, json))?;
    if scopes
        .iter()
        .any(|s| s.error.is_some() || s.servers.iter().any(|t| t.transport.is_none()))
    {
        anyhow::bail!("invalid MCP configuration; see the inventory above");
    }
    Ok(())
}

fn write_report(out: &mut impl Write, scopes: &[Scope], json: bool) -> io::Result<()> {
    if json {
        serde_json::to_writer(&mut *out, scopes)?;
        return writeln!(out);
    }
    writeln!(
        out,
        "MCP configuration (offline; no server was started or contacted)"
    )?;
    for s in scopes {
        if let Some(error) = s.error {
            writeln!(out, "{}: {error}", s.scope)?;
        } else if s.servers.is_empty() {
            writeln!(out, "{}: no servers declared", s.scope)?;
        }
        for server in &s.servers {
            writeln!(
                out,
                "{}: {}  {}  {}",
                s.scope,
                server.name.as_deref().unwrap_or("<invalid name>"),
                server.transport.unwrap_or("-"),
                server.status
            )?;
        }
    }
    Ok(())
}
