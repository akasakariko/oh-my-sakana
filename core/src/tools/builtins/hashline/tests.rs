use std::fs;
use std::path::Path;

use serde_json::Value;

use super::*;
use crate::agent::AgentState;
use crate::client::protocol::{FunctionCall, ToolCall};
use crate::client::LlmClient;
use crate::policy::Policy;
use crate::project_config::ToolActivation;
use crate::session::Session;

fn editor(root: &Path) -> Arc<AgentState> {
    Arc::new(
        AgentState::new(LlmClient::new_null(), root)
            .with_policy(Policy::workspace_write([root.to_owned()])),
    )
}

async fn call(agent: &Arc<AgentState>, tool: &str, input: Value) -> Result<String> {
    Ok(Arc::clone(agent)
        .dispatch_tool(
            tool,
            &input.to_string(),
            &CancellationToken::new(),
            "hashline-test",
        )
        .await?
        .output)
}

fn parse(rows: &str) -> (&str, Vec<&str>) {
    let mut it = rows.lines();
    let snapshot = it
        .next()
        .unwrap()
        .strip_prefix("[snapshot ")
        .unwrap()
        .split_once(',')
        .unwrap()
        .0;
    (
        snapshot,
        it.map(|row| row.split_once('|').unwrap().0).collect(),
    )
}

#[tokio::test]
async fn hashline_is_enabled_by_default_unless_disabled_or_planning() {
    let dir = tempfile::tempdir().unwrap();
    let active = editor(dir.path());
    let mut activation = ToolActivation::default();
    activation.set_module_enabled("@std/hashline".into(), false);
    let disabled =
        AgentState::new(LlmClient::new_null(), dir.path()).with_tool_activation(&activation);
    for name in ["read_hashlines", "edit_hashlines"] {
        assert!(active.tool_specs().iter().any(|s| s.name() == name));
    }
    for name in ["read_file", "edit_file", "apply_patch"] {
        assert!(active.tool_specs().iter().any(|s| s.name() == name));
        assert!(disabled.tool_specs().iter().any(|s| s.name() == name));
    }
    activation.set_module_enabled("@std/hashline".into(), true);
    let planner =
        AgentState::planner(LlmClient::new_null(), dir.path()).with_tool_activation(&activation);
    for state in [disabled, planner] {
        let off = Arc::new(state);
        for name in ["read_hashlines", "edit_hashlines"] {
            assert!(!off.tool_specs().iter().any(|s| s.name() == name));
            assert!(call(&off, name, json!({}))
                .await
                .unwrap_err()
                .to_string()
                .contains("unknown tool"));
        }
    }
    assert_eq!(
        active.declared_tool_capabilities("read_hashlines"),
        [FsRead]
    );
    assert_eq!(
        active.declared_tool_capabilities("edit_hashlines"),
        [FsRead, FsWrite]
    );
}

#[tokio::test]
async fn session_allows_anchored_edits_but_a_page_does_not_authorize_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test");
    fs::write(&file, "seen\nunseen\n").unwrap();
    let session = Session::new("hashline-session", editor(dir.path()));
    let cancel = CancellationToken::new();
    let invoke = |name: &str, input: Value| {
        let call = ToolCall {
            id: name.to_owned(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.to_owned(),
                arguments: input.to_string(),
            },
        };
        session.call_tool("turn", call, &cancel)
    };
    let (read, code) = invoke("read_hashlines", json!({"path":"test","limit":1}))
        .await
        .unwrap();
    assert!(code.is_none());
    let (snapshot, anchors) = parse(&read);
    let (denial, _) = invoke("write_file", json!({"path":"test","content":"overwrite"}))
        .await
        .unwrap();
    assert!(denial.contains("@std/read-before-write"), "{denial}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "seen\nunseen\n");
    let (result, code) = invoke(
        "edit_hashlines",
        json!({"path":"test","snapshot":snapshot,"edits":[{"start":anchors[0],"lines":["new"]}]}),
    )
    .await
    .unwrap();
    assert!(code.is_none(), "{result}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "new\nunseen\n");
}

#[test]
fn pages_fit_the_wire_budget_without_cutting_rows() {
    let mut text = "あ".repeat(10_912);
    text.push_str("\nsecond\n");
    let snapshot = lines::snapshot(Path::new("test"), &text);
    // A row that fits on its own must still leave room for the page header.
    assert!(lines::page(&text, &snapshot, 1, 1).is_err());
    let text = "あ\n".repeat(4000);
    let snapshot = lines::snapshot(Path::new("test"), &text);
    let first = lines::page(&text, &snapshot, 1, usize::MAX).unwrap();
    assert!(first.len() <= 32 * 1024 && first.ends_with("|あ\n"));
    let next = parse(&first).1.len() + 1;
    assert!(first.contains(&format!("next offset {next}]")));
    let second = lines::page(&text, &snapshot, next, 1).unwrap();
    assert!(parse(&second).1[0].starts_with(&format!("{next}#")));
}

#[test]
fn explicit_blank_line_at_unterminated_eof_is_distinct_from_deletion() {
    let text = "one\r\ntwo";
    let read = lines::page(text, "test", 1, 2).unwrap();
    let (snapshot, anchors) = parse(&read);
    for (op, expected) in [("replace", "one\r\n\r\n"), ("after", "one\r\ntwo\r\n\r\n")] {
        let edits = serde_json::from_value(json!([
            {"op":op,"start":anchors[1],"lines":[""]}
        ]))
        .unwrap();
        assert_eq!(lines::apply(text, snapshot, edits).unwrap(), expected);
    }
}

#[test]
fn mixed_endings_do_not_swallow_an_empty_row_at_any_splice() {
    for (text, op, lines, expected) in [
        ("a\rb\nc", "replace", vec![""], "a\r\r\nc"),
        ("a\rb\nc", "before", vec![""], "a\r\r\nb\nc"),
        ("a\rb\n\nc", "replace", vec![], "a\r\r\nc"),
        ("a\rb\n\nc", "replace", vec!["", ""], "a\r\r\n\n\nc"),
        ("a\nb\r\nc", "after", vec![""], "a\nb\r\n\r\nc"),
        ("a\rb\nc", "replace", vec!["魚"], "a\r魚\nc"),
    ] {
        let page = lines::page(text, "test", 1, 8).unwrap();
        let (snapshot, anchors) = parse(&page);
        let edits = serde_json::from_value(json!([
            {"start":anchors[1],"op":op,"lines":lines}
        ]))
        .unwrap();
        assert_eq!(lines::apply(text, snapshot, edits).unwrap(), expected);
    }
}

#[test]
fn lone_cr_rows_have_consistent_anchors_and_preserved_endings() {
    let text = "one\rtwo\rthree";
    let snapshot = lines::snapshot(Path::new("test"), text);
    let page = lines::page(text, &snapshot, 1, 3).unwrap();
    let (same, anchors) = parse(&page);
    assert_eq!(same, snapshot);
    assert_eq!(anchors.len(), 3);
    let edits = serde_json::from_value(json!([
        {"start":anchors[1],"lines":["改"]},
        {"op":"after","start":anchors[2],"lines":["尾"]}
    ]))
    .unwrap();
    assert_eq!(
        lines::apply(text, snapshot.as_str(), edits).unwrap(),
        "one\r改\rthree\r尾"
    );
}

#[tokio::test]
async fn paged_duplicates_and_unsorted_edits_keep_unicode_crlf_and_mode() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test");
    fs::write(&file, "先頭\r\n同じ\r\n同じ\r\na\r\nb\r\nc\r\n終").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
    }
    let agent = editor(dir.path());
    let read = call(
        &agent,
        "read_hashlines",
        json!({"path":"test","offset":2,"limit":5}),
    )
    .await
    .unwrap();
    assert!(read.contains("next offset 7"));
    let (snapshot, a) = parse(&read);
    assert!(a[0].starts_with("2#") && a[1].starts_with("3#"));
    let last = call(&agent, "read_hashlines", json!({"path":"test","offset":7}))
        .await
        .unwrap();
    let (same, b) = parse(&last);
    assert_eq!(snapshot, same);
    call(
        &agent,
        "edit_hashlines",
        json!({"path":"test","snapshot":snapshot,"edits":[
            {"start":b[0],"op":"after","lines":["🦀"]},
            {"start":a[2],"end":a[3],"lines":[]},
            {"start":a[1],"lines":["変更",""]},
            {"start":a[4],"op":"before","lines":["→"]}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "先頭\r\n同じ\r\n変更\r\n\r\n→\r\nc\r\n終\r\n🦀"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o751);
    }
}

#[tokio::test]
async fn deleting_final_unterminated_line_preserves_the_previous_ending() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test");
    fs::write(&file, "a\r\nb").unwrap();
    let agent = editor(dir.path());
    let read = call(&agent, "read_hashlines", json!({"path":"test"}))
        .await
        .unwrap();
    let (snapshot, anchors) = parse(&read);
    call(
        &agent,
        "edit_hashlines",
        json!({"path":"test","snapshot":snapshot,"edits":[
            {"start":anchors[1],"lines":[]}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"a\r\n");
}

#[tokio::test]
async fn invalid_batches_do_not_apply_a_valid_prefix_or_leak_source() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test");
    let original = "private fixture\nx\nx\nlast\n";
    fs::write(&file, original).unwrap();
    let agent = editor(dir.path());
    let read = call(&agent, "read_hashlines", json!({"path":"test","limit":3}))
        .await
        .unwrap();
    let (snapshot, a) = parse(&read);
    let batch = |edits: Value| json!({"path":"test","snapshot":snapshot,"edits":edits});
    for edits in [
        json!([{"start":a[0],"lines":[]},{"start":a[1],"lines":["x\0y"]}]),
        json!([{"start":a[0],"lines":["x\ry"]}]),
        json!([{"start":a[0],"lines":["x\ny"]}]),
        json!([{"start":a[1],"end":a[0],"lines":[]}]),
        json!([{"start":a[1],"op":"after","end":a[2],"lines":["x"]}]),
        json!([{"start":a[0],"op":"before","lines":[]}]),
        json!([{"start":a[1],"lines":["x"]}]),
        json!([{"start":format!("0{}", a[1]),"lines":["x"]}]),
        json!([{"start":a[0],"lines":[]},{"start":a[1],"end":"3#wrong","lines":["new"]}]),
        json!([{"start":a[0],"end":a[1],"lines":[]},{"start":a[1],"lines":["new"]}]),
        json!([{"op":"after","start":a[0],"lines":["a"]},{"op":"before","start":a[1],"lines":["b"]}]),
        json!([{"start":a[0],"lines":[]},{"start":"x","lines":[]}]),
    ] {
        let error = call(&agent, "edit_hashlines", batch(edits))
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("read_hashlines") && !message.contains("private fixture"));
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
    }
    // The target row is unchanged, but a different page is newer.
    let changed = original.replace("last", "updated");
    fs::write(&file, &changed).unwrap();
    let error = call(
        &agent,
        "edit_hashlines",
        batch(json!([{"start":a[1],"lines":[]}])),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("stale snapshot"));
    assert_eq!(fs::read_to_string(&file).unwrap(), changed);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn unreadable_snapshot_changes_refuse_edits_with_a_refresh_hint() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test");
    fs::write(&file, "text\n").unwrap();
    let agent = editor(dir.path());
    let read = call(&agent, "read_hashlines", json!({"path":"test"}))
        .await
        .unwrap();
    let (snapshot, a) = parse(&read);
    for bytes in [
        b"no\0text".to_vec(),
        vec![0xff],
        vec![b'x'; lines::MAX_BYTES + 1],
    ] {
        fs::write(&file, &bytes).unwrap();
        assert!(call(&agent, "read_hashlines", json!({"path":"test"}))
            .await
            .is_err());
        let error = call(
            &agent,
            "edit_hashlines",
            json!({
                "path":"test","snapshot":snapshot,"edits":[{"start":a[0],"lines":["x"]}]
            }),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("refresh with read_hashlines"));
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_retargeting_and_read_only_files_do_not_allow_replacement() {
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    let dir = tempfile::tempdir().unwrap();
    let alias = dir.path().join("alias");
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    fs::write(&first, "same").unwrap();
    fs::write(&second, "same").unwrap();
    symlink(&first, &alias).unwrap();
    let agent = editor(dir.path());
    let read = call(&agent, "read_hashlines", json!({"path":"alias"}))
        .await
        .unwrap();
    let (snapshot, anchors) = parse(&read);
    let batch = json!({
        "path":"alias","snapshot":snapshot,"edits":[{"start":anchors[0],"lines":["new"]}]
    });
    fs::remove_file(&alias).unwrap();
    symlink(&second, &alias).unwrap();
    let error = call(&agent, "edit_hashlines", batch.clone())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("stale snapshot"));
    assert_eq!(fs::read_to_string(&second).unwrap(), "same");

    fs::remove_file(&alias).unwrap();
    symlink(&first, &alias).unwrap();
    fs::set_permissions(&first, fs::Permissions::from_mode(0o444)).unwrap();
    let error = call(&agent, "edit_hashlines", batch.clone())
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("read-only"));
    assert_eq!(fs::read_to_string(&first).unwrap(), "same");
    fs::set_permissions(&first, fs::Permissions::from_mode(0o644)).unwrap();
    call(&agent, "edit_hashlines", batch).await.unwrap();
    assert!(alias.is_symlink());
    assert_eq!(fs::read_to_string(&first).unwrap(), "new");
}

#[cfg(unix)]
#[test]
fn parent_replaced_during_final_verification_aborts_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    let moved = dir.path().join("moved");
    let path = parent.join("test");
    fs::create_dir_all(&parent).unwrap();
    fs::write(&path, "original").unwrap();
    let policy = Policy::workspace_write([dir.path().to_owned()]);
    let (target, file) = policy.open_confined_read_target(&path).unwrap();
    let result = policy.confined_replace(&path, &target, &file, b"new", || {
        fs::rename(&parent, &moved)?;
        fs::create_dir_all(&parent)?;
        fs::write(&path, "other")?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "other");
    assert_eq!(fs::read_to_string(moved.join("test")).unwrap(), "original");
    assert_eq!(fs::read_dir(moved).unwrap().count(), 1);
}

#[tokio::test]
async fn same_snapshot_can_commit_only_once_and_cannot_override_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test");
    fs::write(&file, "a\nb\n").unwrap();
    let agent = editor(dir.path());
    let read = call(&agent, "read_hashlines", json!({"path":"test"}))
        .await
        .unwrap();
    let (snapshot, a) = parse(&read);
    let batch = |i: usize| json!({"path":"test","snapshot":snapshot,"edits":[{"start":a[i],"lines":["new"]}]});
    let reader = Arc::new(
        AgentState::new(LlmClient::new_null(), dir.path())
            .with_policy(Policy::read_only([dir.path().to_owned()])),
    );
    let error = call(&reader, "edit_hashlines", batch(0)).await.unwrap_err();
    assert!(error.to_string().contains("denied"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "a\nb\n");
    let (one, two) = tokio::join!(
        call(&agent, "edit_hashlines", batch(0)),
        call(&agent, "edit_hashlines", batch(1)),
    );
    assert_ne!(one.is_ok(), two.is_ok(), "{one:?}, {two:?}");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        if one.is_ok() { "new\nb\n" } else { "a\nnew\n" }
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[tokio::test]
async fn legacy_file_tools_join_the_checked_publication_gate() {
    use crate::pathutils::commit_gate::{Gate, Operation};
    use cap_std::{ambient_authority, fs::Dir};

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("test");
    fs::write(&path, "old\n").unwrap();
    let agent = editor(tmp.path());
    let seen = call(&agent, "read_hashlines", json!({"path":"test"}))
        .await
        .unwrap();
    let (snapshot, anchors) = parse(&seen);

    // Model another OMS publication in its short verify/commit section.
    // Hold it on its own thread (a Windows mutex has thread affinity).
    let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
    let (ready, started) = std::sync::mpsc::sync_channel(0);
    let (release, done) = std::sync::mpsc::channel();
    let owner = std::thread::spawn(move || {
        let _held = Gate::acquire(&dir, Operation::Checked).unwrap();
        ready.send(()).unwrap();
        let _ = done.recv();
    });
    started.recv().unwrap();
    for (tool, input) in [
        ("write_file", json!({"path":"test","content":"native\n"})),
        (
            "edit_file",
            json!({"file_path":"test","old_string":"old","new_string":"exact"}),
        ),
    ] {
        let outcome = call(&agent, tool, input).await;
        assert_eq!(fs::read(&path).unwrap(), b"old\n", "{tool}: {outcome:?}");
        assert!(
            !matches!(outcome, Ok(ref msg) if msg.contains("has been updated") || msg == "Updated file")
        );
    }
    release.send(()).unwrap();
    owner.join().unwrap();

    // The normal exact editor still works. Its publication invalidates the
    // hashline snapshot; rejecting the latter must not undo the exact edit.
    let result = call(
        &agent,
        "edit_file",
        json!({"file_path":"test","old_string":"old","new_string":"exact"}),
    )
    .await
    .unwrap();
    assert!(result.contains("has been updated"), "{result}");
    let err = call(
        &agent,
        "edit_hashlines",
        json!({"path":"test","snapshot":snapshot,
        "edits":[{"start":anchors[0],"lines":["hash"]}]}),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("refresh with read_hashlines"));
    assert_eq!(fs::read(&path).unwrap(), b"exact\n");
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[cfg(any(unix, windows))]
#[test]
fn staged_replacement_remains_private_until_accepted() {
    use cap_std::{ambient_authority, fs::Dir};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("file");
    fs::write(&path, "original").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
    let permissions = dir.metadata("file").unwrap().permissions();
    let result = crate::pathutils::stage_and_publish(
        &dir,
        Path::new("file"),
        b"update",
        Some(permissions),
        crate::pathutils::Publication::Checked(&fs::File::open(&path).unwrap()),
        || -> std::io::Result<()> {
            let entries = fs::read_dir(tmp.path())?.collect::<Result<Vec<_>, _>>()?;
            assert_eq!(entries.len(), 2);
            let temporary = entries
                .into_iter()
                .find(|e| e.file_name() != "file")
                .unwrap();
            #[cfg(unix)]
            assert_eq!(temporary.metadata()?.permissions().mode() & 0o077, 0);
            #[cfg(windows)]
            assert_eq!(
                fs::read(temporary.path()).unwrap_err().raw_os_error(),
                Some(32)
            );
            Err(std::io::Error::other("refused by check"))
        },
    );
    assert_eq!(result.unwrap_err().to_string(), "refused by check");
    assert_eq!(fs::read(&path).unwrap(), b"original");
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn directory_write_permission_alone_cannot_authorize_a_hashline_edit() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("test");
    fs::write(&file, "old\n").unwrap();
    // The current owner cannot write. A write bit for an unrelated class
    // still makes Permissions::readonly() false.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o402)).unwrap();
    if fs::OpenOptions::new().write(true).open(&file).is_ok() {
        // Privileged test users can legitimately open this file.
        return;
    }
    let agent = editor(tmp.path());
    let page = call(&agent, "read_hashlines", json!({"path":"test"}))
        .await
        .unwrap();
    let (snap, anchors) = parse(&page);
    assert!(call(
        &agent,
        "edit_hashlines",
        json!({"path":"test","snapshot":snap,
        "edits":[{"start":anchors[0],"lines":["new"]}]})
    )
    .await
    .is_err());
    assert_eq!(fs::read(&file).unwrap(), b"old\n");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o402
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn registered_hashline_writer_leaves_unpreserved_metadata_untouched() {
    use std::os::fd::AsRawFd as _;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("test");
    fs::write(&path, "old\n").unwrap();
    let held = fs::File::open(&path).unwrap();
    let value = b"fixture";
    // SAFETY: the fd is held, with valid static name and sized value buffers.
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                held.as_raw_fd(),
                c"user.oms_test".as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        },
        0
    );
    let agent = editor(tmp.path());
    let read = call(&agent, "read_hashlines", json!({"path":"test"}))
        .await
        .unwrap();
    let (snap, anchors) = parse(&read);
    let err = call(
        &agent,
        "edit_hashlines",
        json!({"path":"test","snapshot":snap,
        "edits":[{"start":anchors[0],"lines":["replacement"]}]}),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("cannot preserve"));
    assert_eq!(fs::read(&path).unwrap(), b"old\n");
    let mut stored = [0; 7];
    // SAFETY: read only the known attribute this fixture just set.
    assert_eq!(
        unsafe {
            libc::fgetxattr(
                held.as_raw_fd(),
                c"user.oms_test".as_ptr(),
                stored.as_mut_ptr().cast(),
                stored.len(),
            )
        },
        value.len() as isize
    );
    assert_eq!(&stored, value);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}
