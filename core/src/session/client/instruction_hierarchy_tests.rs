//! Exercise the same checked conversation and before-call middleware as the CLI.
use super::Conversation;
use crate::agent::{AgentState, UiKind};
use crate::client::{message::Message, LlmClient};
use crate::session::{self, OpenSessionError};
use std::{fs, path::Path, process::Command};

#[tokio::test]
async fn approved_nested_instructions_reach_the_cli_request_once() {
    // The trust store is process-global: give this test a private process and
    // home rather than changing other tests' environment or touching user data.
    const CHILD: &str = "OMS_TEST_NESTED_RULES_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.env_clear();
        for key in [
            "PATH",
            "SystemRoot",
            "WINDIR",
            "LD_LIBRARY_PATH",
            "TMPDIR",
            "TEMP",
            "TMP",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        for key in [
            "HOME",
            "USERPROFILE",
            "SAKANA_HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
        ] {
            cmd.env(key, home.path());
        }
        let child = cmd.env(CHILD, "1").args(["--exact", "session::client::instruction_hierarchy_tests::approved_nested_instructions_reach_the_cli_request_once", "--nocapture"]).output().unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("checkout");
    let leaf = root.join("pkg/missing/app");
    fs::create_dir_all(&leaf).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join("AGENTS.md"), "OA_RULE_ROOT").unwrap();
    fs::write(root.join("pkg/AGENTS.md"), "OA_RULE_PACKAGE").unwrap();
    fs::write(leaf.join("AGENTS.md"), "OA_RULE_LEAF").unwrap();
    fs::write(temp.path().join("AGENTS.md"), "OA_RULE_OUTSIDE").unwrap();
    let profile =
        |cwd: &Path| AgentState::new(LlmClient::new_null(), cwd).with_ui_kind(&UiKind::Cli);
    let Err(OpenSessionError::TrustRequired { signature, .. }) =
        Conversation::spawn(profile(&leaf))
    else {
        panic!("fixture must ask for trust before opening");
    };
    session::trust_signature(&signature).unwrap();
    let mut convo = Conversation::spawn(profile(&leaf)).unwrap();
    let live = convo.session.upgrade().unwrap();
    let turn = session::tool_context(&live.agent_state, &live.id, "fixture", true);
    let (messages, _, _) = live
        .middleware_host()
        .reduce_model_request(turn, vec![Message::system("base")], &mut Vec::new())
        .await;
    let prompt = messages[0].content.as_deref().unwrap();
    assert!(
        prompt.contains("OA_RULE_LEAF"),
        "local rule control missing"
    );
    let mut previous = None;
    for marker in ["OA_RULE_ROOT", "OA_RULE_PACKAGE", "OA_RULE_LEAF"] {
        assert_eq!(
            prompt.matches(marker).count(),
            1,
            "expected {marker} exactly once"
        );
        let pos = prompt.find(marker).unwrap();
        assert!(previous.is_none_or(|before| before < pos));
        previous = Some(pos);
    }
    assert!(!prompt.contains("OA_RULE_OUTSIDE"));
    fs::write(root.join("AGENTS.md"), "OA_RULE_CHANGED").unwrap();
    assert!(matches!(
        Conversation::spawn(profile(&leaf)),
        Err(OpenSessionError::TrustRequired { .. })
    ));
    let turn = session::tool_context(&live.agent_state, &live.id, "fixture-2", true);
    let (messages, _, _) = live
        .middleware_host()
        .reduce_model_request(turn, vec![Message::system("base")], &mut Vec::new())
        .await;
    let prompt = messages[0].content.as_deref().unwrap();
    assert!(prompt.contains("OA_RULE_ROOT") && !prompt.contains("OA_RULE_CHANGED"));
    drop(live);
    convo.shutdown().await;
}
