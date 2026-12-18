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
