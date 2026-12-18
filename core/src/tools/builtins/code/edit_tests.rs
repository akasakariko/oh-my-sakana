use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::tests::agent;
use crate::agent::AgentState;
use crate::client::protocol::{FunctionCall, ToolCall};
use crate::client::LlmClient;
use crate::policy::Policy;
use crate::project_config::{MiddlewareActivation, ToolActivation};
use crate::session::Session;
use crate::tools::tooldefs::ToolOutput;
use crate::tools::ToolCapability;

fn editing() -> ToolActivation {
    let mut a = ToolActivation::default();
    a.set_module_enabled("@std/codemode-edit".into(), true);
    a
}

fn editor(path: &Path) -> AgentState {
    agent(path).with_tool_activation(&editing())
}

async fn submit(
    agent: AgentState,
    script: &str,
    token: &CancellationToken,
) -> anyhow::Result<ToolOutput> {
    Arc::new(agent)
        .dispatch_tool(
            "code_edit",
            &json!({"code":script}).to_string(),
            token,
            "edit-test",
        )
        .await
}

#[tokio::test]
async fn separate_opt_in_and_project_checks() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("counts.json"), "[1,2,3]").unwrap();
    let script = r#"
        const numbers = JSON.parse(await tools.read({path:"counts.json"}));
        if (!numbers.every(Number.isInteger)) throw Error("invalid count");
        return {path:"total.txt", content:String(numbers.reduce((sum,n)=>sum+n,0))};
    "#;
    for off in [
        agent(tmp.path()), // read-only Code Mode enabled
        agent(tmp.path()).with_tool_activation(&ToolActivation::default()),
        AgentState::planner(LlmClient::new_null(), tmp.path()).with_tool_activation(&editing()),
    ] {
        assert!(!off.tool_specs().iter().any(|t| t.name() == "code_edit"));
        assert!(submit(off, script, &CancellationToken::new())
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown tool"));
    }
    let profile = editor(tmp.path());
    assert_eq!(
        profile.declared_tool_capabilities("code_edit"),
        [ToolCapability::FsRead, ToolCapability::FsWrite]
    );
    let output = submit(profile, script, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        output.used,
        [ToolCapability::FsRead, ToolCapability::FsWrite]
    );
    assert_eq!(output.output, "wrote 1 bytes to total.txt");
    assert_eq!(
        fs::read_to_string(tmp.path().join("total.txt")).unwrap(),
        "6"
    );
}

#[tokio::test]
async fn gates_a_computed_overwrite_and_preserves_the_ordinary_read_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("count");
    fs::write(&file, "3").unwrap();
    let profile = editor(tmp.path())
        .with_middleware_activation_config(MiddlewareActivation::default())
        .with_policy(Policy::workspace_write([tmp.path().to_owned()]));
    let session = Session::new("code-edit-test", Arc::new(profile));
    let token = CancellationToken::new();
    let call = |name: &str, args: serde_json::Value, id: &str| {
        session.call_tool(
            "turn",
            ToolCall {
                id: id.to_owned(),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: args.to_string(),
                },
            },
            &token,
        )
    };
    let script = json!({"code":"const n = Number(await tools.read({path:'count'})); return {path:'count',content:String(n+1)}"});
    let (reason, status) = call("code_edit", script.clone(), "unread").await.unwrap();
    assert_eq!(status, Some(1));
    assert!(reason.contains("read-before-write"), "{reason}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "3");
    let (_, status) = call("read_file", json!({"path":"count"}), "regular-read")
        .await
        .unwrap();
    assert_eq!(status, None);
    let (result, status) = call("code_edit", script, "known").await.unwrap();
    assert_eq!(status, None);
    assert!(result.contains("wrote 1 bytes"), "{result}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "4");
}

#[tokio::test]
async fn refuses_disabled_writer_and_read_only_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let token = CancellationToken::new();
    let src = "return {path:'out',content:'sample'}";
    let mut off = editing();
    off.set_module_enabled("@std/fs".into(), false);
    for profile in [
        editor(tmp.path()).without_tool("write_file"),
        editor(tmp.path()).with_tool_activation(&off),
    ] {
        assert!(submit(profile, src, &token)
            .await
            .unwrap_err()
            .to_string()
            .contains("write_file is disabled"));
    }
    let result = submit(
        editor(tmp.path()).with_policy(Policy::read_only([tmp.path().to_owned()])),
        src,
        &token,
    )
    .await
    .unwrap();
    assert_eq!(result.exit_code, Some(1));
    assert!(result.used.is_empty());
    assert!(!tmp.path().join("out").exists());
}

#[tokio::test]
async fn failed_cancelled_or_oversize_preparation_cannot_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path();
    let token = CancellationToken::new();
    for script in [
        "throw Error('invalid project data')",
        "return {path:'out',content:'魚'.repeat(5500)}",
        "return {path:'.hidden',content:'sample'}",
        "return {path:'../out',content:'sample'}",
        "await Promise.all(Array.from(Array(32),()=>tools.ls())); return {path:'out',content:'sample'}",
    ] {
        assert!(submit(editor(path),script,&token).await.is_err(),"{script}");
    }
    token.cancel();
    assert!(
        submit(editor(path), "return {path:'out',content:'sample'}", &token)
            .await
            .is_err()
    );
    assert_eq!(fs::read_dir(path).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn fixed_path_does_not_redirect_through_local_aliases() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("work");
    let sibling = tmp.path().join("reference");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    let note = sibling.join("note");
    fs::write(&note, "original").unwrap();
    symlink(&note, root.join("shortcut")).unwrap();
    symlink(&sibling, root.join("folder")).unwrap();
    for path in ["shortcut", "folder/note"] {
        let script = format!("return {{path:'{path}',content:'changed'}}");
        let result = submit(editor(&root), &script, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(1));
    }
    assert_eq!(fs::read_to_string(note).unwrap(), "original");
}
