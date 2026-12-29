//! The live chat and its replay open the JSONL through different handles.
//! Exercise that boundary on Windows too, not just the build of oms.exe.
use sakanacode_core::agent::AgentState;
use sakanacode_core::client::LlmClient;
use sakanacode_core::session::{client::Conversation, OpenSessionError};
use sakanacode_core::transcript::{read_messages, session_file_path, Record, Transcript};

fn user_record(text: &str) -> Record {
    serde_json::from_value(serde_json::json!({
        "type": "message", "ts": 1, "role": "user", "content": text
    }))
    .unwrap()
}

#[tokio::test]
async fn a_live_writer_allows_replay_but_not_a_second_resume() {
    let dir = tempfile::tempdir().unwrap();
    let state = || AgentState::new(LlmClient::new_null(), dir.path());
    let mut fresh = Conversation::spawn_unchecked(state());
    assert!(
        fresh.is_pristine(),
        "initial system instructions are not user history"
    );
    fresh.shutdown().await;
    let id = "test-session";
    let path = session_file_path(dir.path(), id);
    let writer = Transcript::open(dir.path(), id);
    assert!(writer.append(&user_record("first")));
    assert!(matches!(
        Conversation::resume_unchecked(id, state()),
        Err(OpenSessionError::SessionInUse { .. })
    ));
    assert!(writer.append(&user_record("final")));
    assert_eq!(read_messages(&path).unwrap().len(), 2);
    drop(writer);

    let mut resumed = Conversation::resume_unchecked(id, state()).unwrap();
    assert!(
        !resumed.is_pristine(),
        "live history must block a login rebind"
    );
    // Replay must still see both messages through its own reader, and no
    // fresh-session prompt may have been appended in place of the history.
    let messages = read_messages(&path).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content.as_deref(), Some("final"));
    resumed.shutdown().await;
}

#[tokio::test]
async fn a_resume_fails_if_it_cannot_open_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".sakana"), "not a directory").unwrap();
    let state = AgentState::new(LlmClient::new_null(), dir.path());
    assert!(matches!(
        Conversation::resume_unchecked("existing", state),
        Err(OpenSessionError::TranscriptUnavailable { .. })
    ));
}

// The native Windows job runs this target. Exercise publication on NTFS as
// well as the writer itself; the fullscreen/headless end-to-end tests use PTYs
// and run on Linux and macOS.
#[cfg(windows)]
#[test]
fn fresh_session_leaves_only_shareable_files_in_the_git_index() {
    use std::process::Command;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let cwd = temp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        let output = cmd
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", home.join("unused-config"))
            .arg("-c")
            .arg(format!(
                "core.excludesFile={}",
                home.join("no-excludes").display()
            ))
            .args(args)
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        output.stdout
    };
    git(&["init", "-q", "--template="]);
    let transcript = Transcript::open(&cwd, "fixture");
    assert!(transcript.append(&user_record("synthetic NTFS prompt")));
    drop(transcript);
    let records = cwd.join(".sakana");
    std::fs::write(records.join("config.toml"), b"# shared\n").unwrap();
    std::fs::write(records.join("history.jsonl"), b"\"fixture\"\n").unwrap();
    git(&["add", "-A"]);
    assert_eq!(git(&["ls-files", "-z"]), b".sakana/config.toml\0");
}
