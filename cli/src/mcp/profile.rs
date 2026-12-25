//! Operator-selected grants, separate from both levels of MCP declarations.
//! A project's declaration can satisfy a pin but cannot set or widen a grant.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::net::IpAddr;
use std::path::{Component, Path};

use anyhow::{anyhow, ensure, Result};
use cap_fs_ext::{DirExt as _, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
use sakanacode_core::mcp::{Endpoint, ServerGrant};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use super::{plain_string, read_config, valid_name, Declaration};

const MAX_BYTES: u64 = 64 * 1024;
const MAX_SERVERS: usize = 16;
const MAX_TOOLS: usize = 64;
const MAX_ALLOWS: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    server: Vec<toml::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    scope: String,
    name: String,
    transport: String,
    command: Option<String>,
    args: Option<Vec<String>>,
    url: Option<String>,
    bearer_env: Option<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    allow: Vec<ExactCall>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExactCall {
    tool: String,
    arguments: Option<toml::Table>,
    /// TOML has no null; use this exact JSON object when the tool needs it.
    arguments_json: Option<String>,
}

fn file_error() -> anyhow::Error {
    anyhow!("cannot open a trusted MCP profile; choose an absolute, regular file outside the workspace and shared temporary directories")
}

#[cfg(unix)]
fn owner_controlled(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: geteuid takes no arguments and accesses no user memory.
    let uid = unsafe { libc::geteuid() };
    (meta.uid() == uid || meta.uid() == 0) && meta.mode() & 0o022 == 0
}

#[cfg(unix)]
fn verify_directory(dir: &Dir) -> Result<()> {
    // Inspect the already-open directory, not a fresh ambient path.
    let meta = dir
        .open(".")
        .and_then(|f| f.into_std().metadata())
        .map_err(|_| file_error())?;
    ensure!(
        owner_controlled(&meta),
        "MCP profile directories must be owner-controlled"
    );
    Ok(())
}

#[cfg(not(unix))]
fn verify_directory(_: &Dir) -> Result<()> {
    // On these platforms an independently pinned digest is required instead.
    Ok(())
}

fn normal_local_absolute(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
            || path
                .components()
                .any(|p| matches!(p, Component::Normal(s) if s.to_string_lossy().contains(':')))
        {
            return false;
        }
    }
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

const WORKSPACE_PROFILE: &str = "MCP profile must be outside workspace write roots";

/// Keep handles to every workspace root (including the enclosing checkout
/// and registered linked Git directories) for this profile open. An unknown
/// boundary is not evidence of separation.
fn profile_workspace_roots(cwd: &Path, physical: &Path) -> Result<Vec<Dir>> {
    let roots = crate::spawn::workspace_roots(cwd);
    ensure!(!roots.is_empty(), "cannot verify MCP workspace roots");
    ensure!(
        !roots.iter().any(|root| physical.starts_with(root)),
        WORKSPACE_PROFILE
    );
    roots
        .iter()
        .map(|root| {
            Dir::open_ambient_dir(root, cap_std::ambient_authority()).map_err(|_| file_error())
        })
        .collect()
}

fn directory_id(dir: &Dir) -> Result<(u64, u64)> {
    let metadata = dir.dir_metadata().map_err(|_| file_error())?;
    let inode = metadata.ino();
    ensure!(inode != 0, "cannot verify MCP directory identity");
    Ok((metadata.dev(), inode))
}

/// Check the directory actually opened in the no-follow walk, so a second
/// spelling of a workspace root is not mistaken for an outside directory.
fn verify_profile_directory(dir: &Dir, workspace: &[Dir]) -> Result<()> {
    ensure!(!workspace.is_empty(), "cannot verify MCP workspace roots");
    let here = directory_id(dir)?;
    for root in workspace {
        ensure!(here != directory_id(root)?, WORKSPACE_PROFILE);
    }
    verify_directory(dir)
}

fn read_profile(path: &Path, cwd: &Path, expected: Option<&str>) -> Result<String> {
    ensure!(
        normal_local_absolute(path),
        "MCP profile must be an absolute local path"
    );
    ensure!(
        cfg!(unix) || expected.is_some(),
        "on this platform a trusted --mcp-profile-sha256 is required"
    );
    if let Some(digest) = expected {
        ensure!(
            digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid MCP profile SHA-256"
        );
    }
    let physical = std::fs::canonicalize(path).map_err(|_| file_error())?;
    ensure!(
        normal_local_absolute(&physical),
        "MCP profile must be local"
    );
    let cwd = std::fs::canonicalize(cwd).map_err(|_| file_error())?;
    let workspace = profile_workspace_roots(&cwd, &physical)?;
    let temp = std::env::temp_dir().canonicalize().ok();
    ensure!(
        !temp.as_ref().is_some_and(|t| physical.starts_with(t))
            && !["/tmp", "/private/tmp", "/private/var/folders", "/dev"]
                .iter()
                .any(|p| physical.starts_with(p)),
        "MCP profile must be outside shared temporary directories"
    );

    let root = path.ancestors().last().ok_or_else(file_error)?;
    let mut dir =
        Dir::open_ambient_dir(root, cap_std::ambient_authority()).map_err(|_| file_error())?;
    verify_profile_directory(&dir, &workspace)?;
    let parent = path.parent().ok_or_else(file_error)?;
    for component in parent
        .strip_prefix(root)
        .map_err(|_| file_error())?
        .components()
    {
        let Component::Normal(part) = component else {
            return Err(file_error());
        };
        dir = dir.open_dir_nofollow(part).map_err(|_| file_error())?;
        verify_profile_directory(&dir, &workspace)?;
    }
    let name = path.file_name().ok_or_else(file_error)?;
    let pre = dir.symlink_metadata(name).map_err(|_| file_error())?;
    ensure!(
        pre.is_file() && pre.len() <= MAX_BYTES,
        "MCP profile must be a regular file no larger than 64 KiB"
    );
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK | libc::O_NOCTTY);
    let file = dir.open_with(name, &opts).map_err(|_| file_error())?;
    let meta = file.metadata().map_err(|_| file_error())?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= MAX_BYTES,
        "MCP profile must be a single regular file no larger than 64 KiB"
    );
    let file = file.into_std();
    #[cfg(unix)]
    ensure!(
        owner_controlled(&file.metadata().map_err(|_| file_error())?),
        "MCP profile must be owner-controlled"
    );
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| file_error())?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "MCP profile is too large");
    if let Some(digest) = expected {
        ensure!(
            format!("{:x}", Sha256::digest(&bytes)).eq_ignore_ascii_case(digest),
            "MCP profile SHA-256 mismatch"
        );
    }
    String::from_utf8(bytes).map_err(|_| anyhow!("invalid MCP profile encoding"))
}

fn tool_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn https_or_loopback(url: &str) -> bool {
    if !plain_string(url) || url.trim() != url || url.contains('\\') {
        return false;
    }
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    if u.host_str().is_none()
        || u.query().is_some()
        || u.fragment().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.port() == Some(0)
    {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if scheme == "https" {
        return true;
    }
    if scheme != "http" {
        return false;
    }
    let host = authority
        .strip_prefix('[')
        .and_then(|s| s.split_once(']').map(|(h, _)| h))
        .unwrap_or_else(|| authority.split(':').next().unwrap_or(""));
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn endpoint(pin: &Pin, d: Declaration) -> Option<Endpoint> {
    d.kind()?;
    match d {
        Declaration::Stdio { command, args }
            if pin.transport == "stdio"
                && pin.url.is_none()
                && pin.bearer_env.is_none()
                && pin.command.as_ref() == Some(&command)
                && pin.args.as_deref().unwrap_or(&[]) == args
                && normal_local_absolute(Path::new(&command)) =>
        {
            Some(Endpoint::Stdio {
                program: command.into(),
                args,
            })
        }
        Declaration::Http { url }
            if pin.transport == "streamable-http"
                && pin.command.is_none()
                && pin.args.is_none()
                && pin.url.as_ref() == Some(&url)
                && https_or_loopback(&url) =>
        {
            let approved_env = format!(
                "OMS_MCP_{}_TOKEN",
                pin.name.to_ascii_uppercase().replace('-', "_")
            );
            if pin
                .bearer_env
                .as_ref()
                .is_some_and(|s| s != &approved_env || !url.starts_with("https://"))
            {
                return None;
            }
            Some(Endpoint::Http {
                url,
                bearer_env: pin.bearer_env.clone(),
            })
        }
        _ => None,
    }
}

/// TOML and JSON are not interchangeable (e.g. dates and non-finite floats).
/// Convert only unambiguous JSON values; do not silently broaden exact grants.
fn json_value(v: toml::Value, depth: usize) -> Option<Value> {
    use toml::Value as T;
    if depth > 8 {
        return None;
    }
    match v {
        T::String(s) if s.len() <= 4096 => Some(Value::String(s)),
        T::Integer(i) => Some(Value::from(i)),
        T::Float(f) => serde_json::Number::from_f64(f).map(Value::Number),
        T::Boolean(b) => Some(Value::Bool(b)),
        T::Array(a) if a.len() <= 64 => a
            .into_iter()
            .map(|x| json_value(x, depth + 1))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        T::Table(t) if t.len() <= 64 => t
            .into_iter()
            .map(|(k, v)| {
                if !plain_string(&k) || k.len() > 128 {
                    return None;
                }
                Some((k, json_value(v, depth + 1)?))
            })
            .collect::<Option<Map<_, _>>>()
            .map(Value::Object),
        _ => None,
    }
}

fn exact_arguments(
    arguments: Option<toml::Table>,
    json: Option<String>,
) -> Option<Map<String, Value>> {
    let value = match (arguments, json) {
        (Some(table), None) => json_value(toml::Value::Table(table), 0)?,
        (None, Some(text)) if text.len() <= 16 * 1024 => {
            let value = serde_json::from_str(&text).ok()?;
            if !bounded_json(&value, 0) {
                return None;
            }
            value
        }
        _ => return None,
    };
    match value {
        Value::Object(a) => Some(a),
        _ => None,
    }
}

fn bounded_json(v: &Value, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    match v {
        Value::String(s) => s.len() <= 4096,
        Value::Object(t) => {
            t.len() <= 64
                && t.iter()
                    .all(|(k, v)| k.len() <= 128 && plain_string(k) && bounded_json(v, depth + 1))
        }
        Value::Array(a) => a.len() <= 64 && a.iter().all(|v| bounded_json(v, depth + 1)),
        Value::Bool(_) | Value::Null | Value::Number(_) => true,
    }
}

/// Converting a TOML Value back into a typed DTO stringifies dates. Reject
/// them before that conversion, including dates inside exact arguments.
fn retained_types(value: &toml::Value, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    match value {
        toml::Value::Array(items) => items.iter().all(|item| retained_types(item, depth + 1)),
        toml::Value::Table(table) => table.values().all(|item| retained_types(item, depth + 1)),
        toml::Value::Datetime(_) => false,
        toml::Value::Float(v) => v.is_finite(),
        _ => true,
    }
}

fn bound(pin: Pin, declaration: Option<&toml::Value>) -> Option<ServerGrant> {
    if pin.tools.len() > MAX_TOOLS || pin.allow.len() > MAX_ALLOWS {
        return None;
    }
    let names: BTreeSet<_> = pin.tools.iter().map(String::as_str).collect();
    if names.len() != pin.tools.len() || !names.iter().all(|n| tool_name(n)) {
        return None;
    }
    let declaration = declaration?;
    if !retained_types(declaration, 0) {
        return None;
    }
    let endpoint = endpoint(&pin, declaration.clone().try_into().ok()?)?;
    let allow = pin
        .allow
        .into_iter()
        .map(|e| {
            if !names.contains(e.tool.as_str()) {
                return None;
            }
            let a = exact_arguments(e.arguments, e.arguments_json)?;
            Some((e.tool, a))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(ServerGrant {
        scope: pin.scope,
        name: pin.name,
        endpoint: Some(endpoint),
        tools: pin.tools,
        allow,
    })
}

fn identity(t: &toml::Value) -> Option<(&str, &str)> {
    let scope = t.get("scope")?.as_str()?;
    let name = t.get("name")?.as_str()?;
    (matches!(scope, "user" | "workspace") && valid_name(name)).then_some((scope, name))
}

fn resolve(text: &str, user: &toml::Table, workspace: &toml::Table) -> Result<Vec<ServerGrant>> {
    let document: Document = toml::from_str(text)
        .map_err(|_| anyhow!("invalid MCP profile TOML or top-level fields"))?;
    ensure!(
        document.server.len() <= MAX_SERVERS,
        "too many MCP servers in profile"
    );
    let mut counts = BTreeMap::new();
    let mut env_counts = BTreeMap::new();
    for t in &document.server {
        if let Some((s, n)) = identity(t) {
            *counts.entry((s.to_owned(), n.to_owned())).or_insert(0usize) += 1;
        }
        if let Some(e) = t.get("bearer_env").and_then(toml::Value::as_str) {
            *env_counts.entry(e.to_owned()).or_insert(0usize) += 1;
        }
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for t in document.server {
        let Some((scope, name)) = identity(&t) else {
            continue;
        };
        let key = (scope.to_owned(), name.to_owned());
        if !seen.insert(key.clone()) {
            continue;
        }
        let dec = if scope == "user" { user } else { workspace };
        let grant = (retained_types(&t, 0)
            && counts.get(&key) == Some(&1)
            && !t
                .get("bearer_env")
                .and_then(toml::Value::as_str)
                .is_some_and(|e| env_counts.get(e) != Some(&1)))
        .then(|| bound(t.clone().try_into().ok()?, dec.get(name)))
        .flatten();
        out.push(grant.unwrap_or_else(|| ServerGrant {
            scope: key.0,
            name: key.1,
            endpoint: None,
            tools: Vec::new(),
            allow: Vec::new(),
        }));
    }
    Ok(out)
}

/// A syntactically bad or untrusted profile starts nothing. A mismatched server
/// in an otherwise valid profile does not disable the other servers.
pub(crate) fn load(
    profile: &Path,
    user: Option<&Path>,
    cwd: &Path,
    expected_sha256: Option<&str>,
) -> Result<Vec<ServerGrant>> {
    let text = read_profile(profile, cwd, expected_sha256)?;
    let user = user
        .filter(|p| p.is_absolute())
        .and_then(|p| Some((p.parent()?, p.file_name()?)))
        .and_then(|(root, name)| read_config(root, Path::new(name), true).ok())
        .unwrap_or_default();
    let workspace = read_config(cwd, Path::new(".sakana/config.toml"), false).unwrap_or_default();
    resolve(&text, &user, &workspace)
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://example.invalid/mcp";
    const PROFILE: &str = r#"
[[server]]
scope = "workspace"
name = "demo"
transport = "streamable-http"
url = "https://example.invalid/mcp"
bearer_env = "OMS_MCP_DEMO_TOKEN"
tools = ["echo"]
[[server.allow]]
tool = "echo"
arguments = { text = "ping", flags = [true, false] }
[[server.allow]]
tool = "echo"
arguments_json = '{"text":null}'
"#;

    fn declarations(name: &str, url: &str) -> toml::Table {
        let mut d = toml::Table::new();
        d.insert(
            "transport".into(),
            toml::Value::String("streamable-http".into()),
        );
        d.insert("url".into(), toml::Value::String(url.into()));
        let mut out = toml::Table::new();
        out.insert(name.into(), toml::Value::Table(d));
        out
    }

    #[test]
    fn exact_scope_endpoint_and_argument_object_only() {
        let d = declarations("demo", URL);
        let grants = resolve(PROFILE, &toml::Table::new(), &d).unwrap();
        assert_eq!(grants.len(), 1);
        let g = &grants[0];
        assert!(
            matches!(&g.endpoint, Some(Endpoint::Http {url,bearer_env:Some(key)}) if url==URL && key=="OMS_MCP_DEMO_TOKEN")
        );
        assert_eq!(g.tools, ["echo"]);
        assert_eq!(g.allow.len(), 2);
        assert_eq!(g.allow[0].0, "echo");
        assert_eq!(
            Value::Object(g.allow[0].1.clone()),
            serde_json::json!({"text":"ping","flags":[true,false]})
        );
        assert_eq!(
            Value::Object(g.allow[1].1.clone()),
            serde_json::json!({"text":null})
        );

        // A user declaration is not a fallback for a workspace pin.
        let wrong_scope = resolve(PROFILE, &d, &toml::Table::new()).unwrap();
        assert!(wrong_scope[0].endpoint.is_none());
        let mismatch = resolve(
            PROFILE,
            &d,
            &declarations("demo", "https://other.invalid/mcp"),
        )
        .unwrap();
        assert!(mismatch[0].endpoint.is_none());
        assert!(mismatch[0].allow.is_empty());
    }

    #[test]
    fn one_bad_or_duplicate_declaration_does_not_disable_an_independent_server() {
        let mut d = declarations("demo", URL);
        d.extend(declarations("local", "http://127.0.0.1:4881/mcp"));
        let profile=format!("{PROFILE}{PROFILE}\n[[server]]\nscope='workspace'\nname='local'\ntransport='streamable-http'\nurl='http://127.0.0.1:4881/mcp'\n");
        let g = resolve(&profile, &toml::Table::new(), &d).unwrap();
        assert_eq!(g.len(), 2);
        assert!(g[0].endpoint.is_none());
        assert!(g[1].endpoint.is_some());
        assert!(g[1].tools.is_empty());
        assert!(g[1].allow.is_empty());
    }

    #[test]
    fn only_the_dedicated_secret_for_an_https_server_may_be_named() {
        assert!(https_or_loopback("http://[::1]:4881/mcp"));
        assert!(!https_or_loopback("http://example.invalid/mcp"));
        assert!(!https_or_loopback("https://example.invalid/mcp?key=unused"));
        let d = declarations("demo", URL);
        for text in [
            PROFILE.replace("OMS_MCP_DEMO_TOKEN", "UNRELATED_TEST_KEY"),
            PROFILE.replace("tool = \"echo\"", "tool = \"nope\""),
            PROFILE.replace("tools = [\"echo\"]", "tools = [\"echo\", \"echo\"]"),
        ] {
            assert!(resolve(&text, &toml::Table::new(), &d).unwrap()[0]
                .endpoint
                .is_none());
        }
        let local = "http://127.0.0.1:4881/mcp";
        assert!(resolve(
            &PROFILE.replace(URL, local),
            &toml::Table::new(),
            &declarations("demo", local)
        )
        .unwrap()[0]
            .endpoint
            .is_none());
    }

    #[test]
    fn unknown_arguments_do_not_convert_into_empty_preauthorization() {
        let d = declarations("demo", URL);
        for replacement in [
            "arguments_json = '[]'",
            "extra = 'no-argument'",
            "arguments = { value = 1979-05-27 }",
            "arguments = {}\narguments_json = '{}'",
            "arguments_json = 'not JSON'",
        ] {
            let text = PROFILE.replace(
                "arguments = { text = \"ping\", flags = [true, false] }",
                replacement,
            );
            assert!(
                resolve(&text, &toml::Table::new(), &d).unwrap()[0]
                    .endpoint
                    .is_none(),
                "{replacement}"
            );
        }
    }

    #[test]
    fn stdio_pins_a_literal_absolute_program_and_argv() {
        let program = if cfg!(windows) {
            r"C:\trusted\echo.exe"
        } else {
            "/opt/trusted/echo"
        };
        let table = |args: &[&str]| {
            let entry: toml::Table = toml::from_str(&format!(
                "transport='stdio'\ncommand='{program}'\nargs = {:?}",
                args
            ))
            .unwrap();
            let mut d = toml::Table::new();
            d.insert("fixture".into(), toml::Value::Table(entry));
            d
        };
        let pin=format!("[[server]]\nscope='user'\nname='fixture'\ntransport='stdio'\ncommand='{program}'\nargs=['--echo']\ntools=['echo']\n");
        assert!(matches!(
            resolve(&pin, &table(&["--echo"]), &toml::Table::new()).unwrap()[0].endpoint,
            Some(Endpoint::Stdio { .. })
        ));
        assert!(
            resolve(&pin, &table(&["--other"]), &toml::Table::new()).unwrap()[0]
                .endpoint
                .is_none()
        );
        let no_command = pin.replace(program, "echo");
        assert!(
            resolve(&no_command, &table(&["--echo"]), &toml::Table::new()).unwrap()[0]
                .endpoint
                .is_none()
        );
    }

    #[test]
    fn workspace_profile_is_rejected_even_with_an_expected_digest() {
        let cwd = tempfile::tempdir().unwrap();
        let profile = cwd.path().join("fixture.toml");
        std::fs::write(&profile, PROFILE.as_bytes()).unwrap();
        let digest = format!("{:x}", Sha256::digest(PROFILE.as_bytes()));
        let err = read_profile(&profile, cwd.path(), Some(&digest)).unwrap_err();
        assert_eq!(err.to_string(), WORKSPACE_PROFILE);
    }

    // Use a separate process: HOME belongs to all tests in a libtest process.
    // This calls the profile reader only; it neither resolves nor invokes a tool.
    #[cfg(unix)]
    #[test]
    fn uncertain_home_still_refuses_a_workspace_profile() {
        let fixture = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mcp::profile::tests::workspace_profile_is_rejected_even_with_an_expected_digest",
            ])
            .env("HOME", fixture.path().join("not-created"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn profile_workspace_boundary_is_structural_and_fails_closed() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let repo = base.join("checkout");
        let cwd = repo.join("sub");
        let outside = base.join("operator");
        // The outside control must be owner-controlled even under umask 002.
        let mut directories = std::fs::DirBuilder::new();
        directories.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut directories, 0o700);
        for dir in [&repo.join(".git"), &cwd, &outside] {
            directories.create(dir).unwrap();
        }
        let location = outside.join("profile.toml");
        let workspace = profile_workspace_roots(&cwd, &location).unwrap();
        let open = |p: &Path| Dir::open_ambient_dir(p, cap_std::ambient_authority()).unwrap();
        assert!(verify_profile_directory(&open(&outside), &workspace).is_ok());
        assert_eq!(
            verify_profile_directory(&open(&repo), &workspace)
                .unwrap_err()
                .to_string(),
            WORKSPACE_PROFILE
        );
        assert_eq!(
            profile_workspace_roots(&cwd, &repo.join(".git/config"))
                .unwrap_err()
                .to_string(),
            WORKSPACE_PROFILE
        );
        assert!(profile_workspace_roots(&base.join("missing"), &location).is_err());
        assert!(verify_profile_directory(&open(&outside), &[]).is_err());
    }
}
