//! Black-box inventory: every read is from an isolated, synthetic user/workspace.
use std::fs;
use std::process::{Command, Output};

use serde_json::{json, Value};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("home")).unwrap();
        fs::create_dir_all(root.path().join("work/.sakana")).unwrap();
        Self { root }
    }

    fn write(&self, relative: &str, text: &str) {
        fs::write(self.root.path().join(relative), text).unwrap();
    }

    fn list(&self, as_json: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oms"));
        command
            .env("SAKANA_HOME", self.root.path().join("home"))
            // Nothing about provider startup should be consulted.
            .env("SAKANA_PROVIDER", "not-installed")
            .env("SAKANA_API_KEY", "synthetic-not-used")
            .args(["mcp", "list", "-C"])
            .arg(self.root.path().join("work"));
        if as_json {
            command.arg("--json");
        }
        command.output().unwrap()
    }
}

#[test]
fn empty_scopes_require_no_accounts_or_state() {
    let f = Fixture::new();
    let out = f.list(true);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!([{"scope":"user","servers":[]},{"scope":"workspace","servers":[]}])
    );
    assert_eq!(fs::read_dir(f.root.path().join("home")).unwrap().count(), 0);
}

#[test]
fn same_server_name_keeps_both_scopes_without_running_or_revealing_configuration() {
    let f = Fixture::new();
    f.write(
        "home/config.toml",
        r#"
[runtime.mcp.servers.docs]
transport = "stdio"
command = "not-a-real-process"
args = ["synthetic-argument-for-redaction"]
"#,
    );
    f.write(
        "work/.sakana/config.toml",
        r#"
[runtime.mcp.servers.docs]
transport = "streamable-http"
url = "http://127.0.0.1:9/synthetic-endpoint-for-redaction"
"#,
    );
    let out = f.list(true);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!([
            {"scope":"user","servers":[{"name":"docs","transport":"stdio","status":"declared"}]},
            {"scope":"workspace","servers":[{"name":"docs","transport":"streamable-http","status":"declared"}]}
        ])
    );
    let human = f.list(false);
    assert!(human.status.success());
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("offline") && text.contains("workspace: docs"));
    for hidden in [
        "not-a-real-process",
        "synthetic-argument",
        "synthetic-endpoint",
        "127.0.0.1",
    ] {
        assert!(!text.contains(hidden));
    }
}

#[test]
fn invalid_declaration_does_not_hide_a_valid_sibling() {
    let f = Fixture::new();
    f.write(
        "home/config.toml",
        r#"
[runtime.mcp.servers.second]
transport = "stdio"
command = "example"
[runtime.mcp.servers.first]
transport = "streamable-http"
url = "https://user:synthetic-secret@example.invalid/mcp"
"#,
    );
    let out = f.list(true);
    assert!(!out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        result[0]["servers"],
        json!([
            {"name":"first","status":"invalid configuration"},
            {"name":"second","transport":"stdio","status":"declared"}
        ])
    );
    assert!(!String::from_utf8(out.stderr)
        .unwrap()
        .contains("synthetic-secret"));
}

#[test]
fn malformed_file_and_unsafe_name_are_not_echoed() {
    let f = Fixture::new();
    f.write(
        "home/config.toml",
        "key = synthetic-private-malformed-value\n",
    );
    f.write(
        "work/.sakana/config.toml",
        r#"
[runtime.mcp.servers."unsafe name"]
transport = "stdio"
command = "not-run"
"#,
    );
    let out = f.list(true);
    assert!(!out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        result,
        json!([
            {"scope":"user","error":"invalid TOML","servers":[]},
            {"scope":"workspace","servers":[{"status":"invalid name"}]}
        ])
    );
    assert!(!String::from_utf8(out.stderr)
        .unwrap()
        .contains("synthetic-private"));
}

#[test]
fn rejects_unsupported_or_mistyped_settings_instead_of_accepting_them() {
    let f = Fixture::new();
    f.write(
        "home/config.toml",
        r#"
[runtime.mcp.servers.bad_args]
transport = "stdio"
command = "example"
args = [1]
[runtime.mcp.servers.wrong_scheme]
transport = "streamable-http"
url = "file:///not-opened"
[runtime.mcp.servers.unhandled]
transport = "stdio"
command = "example"
env = { TOKEN = "synthetic-not-printed" }
"#,
    );
    let out = f.list(true);
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success());
    assert_eq!(result[0]["servers"].as_array().unwrap().len(), 3);
    for item in result[0]["servers"].as_array().unwrap() {
        assert_eq!(item["status"], "invalid configuration");
    }
}

#[test]
fn oversized_config_is_not_read_as_an_empty_server_list() {
    let f = Fixture::new();
    f.write("work/.sakana/config.toml", &" ".repeat(1024 * 1024 + 1));
    let out = f.list(true);
    assert!(!out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result[1]["error"], "configuration exceeds 1 MiB");
}

#[test]
fn inventory_does_not_connect_to_a_declared_loopback_server() {
    use std::io::ErrorKind;
    use std::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let f = Fixture::new();
    f.write(
        "work/.sakana/config.toml",
        &format!(
            "[runtime.mcp.servers.local]\ntransport='streamable-http'\nurl='http://{}/mcp'\n",
            listener.local_addr().unwrap()
        ),
    );
    assert!(f.list(true).status.success());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock));
}

#[cfg(unix)]
#[test]
fn declaring_a_local_command_does_not_launch_it() {
    let f = Fixture::new();
    let marker = f.root.path().join("started");
    let arg = toml::Value::String(marker.to_str().unwrap().to_owned());
    f.write(
        "work/.sakana/config.toml",
        &format!(
            "[runtime.mcp.servers.sample]\ntransport='stdio'\ncommand='touch'\nargs=[{arg}]\n"
        ),
    );
    assert!(f.list(true).status.success());
    assert!(!marker.exists());
}

#[path = "mcp/tools.rs"]
mod tools;
