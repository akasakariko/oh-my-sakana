//! Decision-only contract test for the rebuilt first-party component.
//! No OS write tool is registered or dispatched. Only this TempDir is preopened.
use super::*;
use serde_json::json;

async fn invoke(
    module: &Impl,
    roots: &[PathBuf],
    state: &Arc<Mutex<Value>>,
    event: &Value,
) -> Value {
    let output = module
        .invoke_impl(
            &LlmClient::new_null(),
            roots,
            &event.to_string(),
            Arc::clone(state),
        )
        .await
        .unwrap();
    serde_json::from_str(&output).unwrap()
}

#[tokio::test]
async fn repaired_component_requires_complete_native_receipt_before_allowing_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let roots = [temp.path().to_path_buf()];
    let sample = temp.path().join("sample.txt");
    const ORIGINAL: &[u8] = b"one\ntwo\n";
    std::fs::write(&sample, ORIGINAL).unwrap();

    let embedded = crate::std_modules::MIDDLEWARE
        .iter()
        .find(|m| m.locator() == "embedded:read_before_write.wasm")
        .unwrap();
    let module = Impl::embedded(embedded.manifest().unwrap(), embedded.wasm()).unwrap();
    let state = Arc::new(Mutex::new(Value::Null));
    let mut observed: Value = serde_json::from_str(include_str!(
        "../../protocol/testdata/valid/middleware/v0/events/tool-after-native-read.json"
    ))
    .unwrap();
    let mut pending: Value = serde_json::from_str(include_str!(
        "../../protocol/testdata/valid/middleware/v0/events/tool-before-execute.json"
    ))
    .unwrap();
    for envelope in [&mut observed, &mut pending] {
        envelope["runtime"]["cwd"] = json!(temp.path());
        envelope["runtime"]["home"] = json!("");
        envelope["module_id"] = json!("@std/read-before-write");
    }
    pending["payload"]["tool_name"] = json!("write_file");
    pending["payload"]["capabilities"] = json!(["fs_write"]);
    // Only path classification is exercised; do not supply a write payload.
    pending["payload"]["tool_input"] = json!(r#"{"path":"sample.txt"}"#);

    // A positive control must establish the candidate's actual V2 state
    // through the embedded guest. Stop before other cases on a stale build.
    let positive = invoke(&module, &roots, &state, &observed).await;
    assert_eq!(positive["actions"], json!([]));
    let initial_state = state.lock().unwrap().clone();
    assert_eq!(initial_state["version"], json!(2), "stale guard component");
    let entries = initial_state["entries"].as_object().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries.values().next().unwrap()["credit"], json!("full"));
    assert_eq!(
        invoke(&module, &roots, &state, &pending).await["actions"],
        json!([])
    );

    for coverage in [Some("partial"), None] {
        // Start both independent negative controls from an actual complete
        // receipt, so a stale "incomplete" from the prior case cannot pass.
        observed["payload"]["native_file_read_observation"] = json!("full");
        let full = invoke(&module, &roots, &state, &observed).await;
        assert_eq!(full["actions"], json!([]));
        let allowed = invoke(&module, &roots, &state, &pending).await;
        assert_eq!(allowed["actions"], json!([]));
        let fields = observed["payload"].as_object_mut().unwrap();
        if let Some(value) = coverage {
            fields.insert("native_file_read_observation".to_owned(), json!(value));
        } else {
            fields.remove("native_file_read_observation");
        }
        let notice = invoke(&module, &roots, &state, &observed).await;
        assert_eq!(notice["actions"], json!([]));
        let result = invoke(&module, &roots, &state, &pending).await;
        let actions = result["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["type"], json!("tool.decision"));
        assert_eq!(actions[0]["decision"], json!("deny"));
        assert_eq!(std::fs::read(&sample).unwrap(), ORIGINAL);
    }

    pending["payload"]["tool_input"] = json!(r#"{"path":"new.txt"}"#);
    assert_eq!(
        invoke(&module, &roots, &state, &pending).await["actions"],
        json!([])
    );
    pending["payload"]["tool_name"] = json!("edit_file");
    pending["payload"]["tool_input"] =
        json!(r#"{"file_path":"sample.txt","old_string":"one","new_string":"1"}"#);
    assert_eq!(
        invoke(&module, &roots, &state, &pending).await["actions"],
        json!([])
    );
    assert!(!temp.path().join("new.txt").exists());
    assert_eq!(std::fs::read(&sample).unwrap(), ORIGINAL);
}
