use std::fs;
use std::path::PathBuf;

use tempfile::TempDir;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer};

use super::files::Scope;
use super::*;
use crate::client::mock::completion_response;

fn workspace() -> (TempDir, PathBuf, Policy) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let policy = Policy::workspace_write([root.clone()]);
    (temp, root, policy)
}

fn rule(text: &str, old: Option<&str>) -> Lesson {
    Lesson::Rule {
        reason: "The previous command ran in the wrong mode.".to_owned(),
        text: text.to_owned(),
        replace: old.map(str::to_owned),
    }
}

fn skill(name: &str) -> Lesson {
    Lesson::Skill {
        name: name.to_owned(),
        description: "Run checks: then verify the report".to_owned(),
        reason: "Reproducible review".to_owned(),
        text: "1. Run the checks.\n2. Read the report.".to_owned(),
        replace: None,
    }
}

fn review(root: &Path, policy: &Policy, lesson: Lesson) -> Result<Option<Proposal>> {
    Scope::new(root, false)?.review(policy, lesson)
}

fn id(proposal: &Proposal, policy: &Policy) -> String {
    proposal
        .preview(policy)
        .split_once("/learn approve ")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap()
        .to_owned()
}

fn approve(proposal: Proposal, policy: &Policy) -> Result<()> {
    let code = id(&proposal, policy);
    proposal.approve(&code, policy)
}

#[tokio::test]
async fn reflection_is_tool_free_filtered_and_review_only() {
    let (_temp, root, policy) = workspace();
    let path = root.join("AGENTS.md");
    fs::write(&path, "- Use npm\n").unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(completion_response(
            r#"{"kind":"rule","text":"Use pnpm","replace":"- Use npm","reason":"The lockfile requires pnpm."}"#
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut recent = Recent::default();
    recent.push(true, "No, pnpm worked.");
    recent.push(false, "npm failed.");
    recent.push(true, "password: private-fixture");
    let client = LlmClient::new_http(server.uri(), "test", "fugu").with_web_search(true);
    let proposal = propose(client, policy.clone(), &root, false, "", recent, None)
        .await
        .unwrap()
        .unwrap();
    let request = &server.received_requests().await.unwrap()[0];
    let body = request.body_json::<serde_json::Value>().unwrap();
    assert!(body["tools"].as_array().is_none_or(Vec::is_empty));
    let input = body["input"].to_string();
    assert!(input.contains("No, pnpm worked.") && input.contains("npm failed."));
    assert!(input.contains("- Use npm"));
    assert!(!input.contains("private-fixture"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "- Use npm\n");
    assert!(!root.join("learning_proposal.md").exists());
    assert!(proposal
        .preview(&policy)
        .contains("-- Use npm\n+- Use pnpm"));
    approve(proposal, &policy).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "- Use pnpm\n");
}

#[tokio::test]
async fn empty_or_unusable_sessions_do_not_call_the_model() {
    let (_temp, root, policy) = workspace();
    let mut messages = Recent::default();
    messages.push(false, "My own unsolicited suggestion.");
    let result = propose(
        LlmClient::new_mock_error("not expected"),
        policy,
        &root,
        false,
        "",
        messages,
        None,
    )
    .await;
    assert!(result.unwrap().is_none());
}

#[tokio::test]
async fn explicit_focus_needs_no_prior_messages_and_may_yield_nothing() {
    let (_temp, root, policy) = workspace();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(completion_response(r#"{"kind":"none"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let client = LlmClient::new_http(server.uri(), "test", "fugu");
    let p = propose(
        client,
        policy,
        &root,
        false,
        "Keep the current setting.",
        Recent::default(),
        None,
    )
    .await
    .unwrap();
    assert!(p.is_none());
    assert!(server.received_requests().await.unwrap()[0]
        .body_json::<serde_json::Value>()
        .unwrap()["input"]
        .to_string()
        .contains("Keep the current setting."));
    assert!(fs::read_dir(root).unwrap().next().is_none());
}

#[test]
fn wrong_id_or_changed_file_cannot_write() {
    let (_temp, root, policy) = workspace();
    let new = || {
        review(&root, &policy, rule("Use pnpm", None))
            .unwrap()
            .unwrap()
    };
    let p = new();
    assert!(p.approve("unreviewed", &policy).is_err());
    let path = root.join("AGENTS.md");
    assert!(!path.exists());
    let p = new();
    fs::write(&path, "concurrent change").unwrap();
    assert!(approve(p, &policy).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "concurrent change");
}

#[test]
fn policy_is_rechecked_at_approval_including_protected_skills() {
    let (_temp, root, policy) = workspace();
    let read_only = Policy::read_only([root.clone()]);
    let p = review(&root, &policy, rule("Use pnpm", None))
        .unwrap()
        .unwrap();
    let code = id(&p, &policy);
    assert!(p.preview(&read_only).contains("Preview only"));
    assert!(p.approve(&code, &read_only).is_err());
    let p = review(&root, &policy, skill("verify-tests"))
        .unwrap()
        .unwrap();
    let code = id(&p, &Policy::full_access());
    assert!(!p.preview(&policy).contains("/learn approve"));
    assert!(p.approve(&code, &policy).is_err());
    assert!(fs::read_dir(root).unwrap().next().is_none());
}

#[test]
fn creates_a_discoverable_skill_only_if_policy_allows_it() {
    let (_temp, root, _) = workspace();
    let policy = Policy::full_access();
    let p = review(&root, &policy, skill("verify-tests"))
        .unwrap()
        .unwrap();
    let path = root.join(".agents/skills/verify-tests/SKILL.md");
    assert!(!path.exists());
    approve(p, &policy).unwrap();
    let text = fs::read_to_string(path).unwrap();
    assert_eq!(text, "---\nname: verify-tests\ndescription: \"Run checks: then verify the report\"\n---\n\n1. Run the checks.\n2. Read the report.\n");
    assert!(review(&root, &policy, skill("verify-tests"))
        .unwrap()
        .is_none());
}

#[test]
fn updates_existing_skill_in_place_without_changing_metadata() {
    let (_temp, root, _) = workspace();
    let policy = Policy::full_access();
    let dir = root.join(".sakana/skills/verify-tests");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("SKILL.md");
    let old =
        "---\nname: verify-tests\ndescription: Check\nuser-invocable: false\n---\n\nExisting step.";
    fs::write(&path, old).unwrap();
    let mut bad = skill("verify-tests");
    if let Lesson::Skill { replace, .. } = &mut bad {
        *replace = Some("user-invocable: false".to_owned());
    }
    assert!(review(&root, &policy, bad).is_err());
    let p = review(&root, &policy, skill("verify-tests"))
        .unwrap()
        .unwrap();
    assert!(p
        .preview(&policy)
        .contains("Update .sakana/skills/verify-tests/SKILL.md"));
    approve(p, &policy).unwrap();
    assert!(fs::read_to_string(path).unwrap().starts_with(old));
    assert!(!root.join(".agents").exists());
}

#[test]
fn refuses_untrusted_names_fields_and_sensitive_or_invisible_content() {
    let (_temp, root, policy) = workspace();
    for name in [
        "..",
        "/tmp/example",
        "a/b",
        "a\\b",
        ".git",
        "goal",
        "learn",
        "a\nb",
    ] {
        assert!(review(&root, &policy, skill(name)).is_err(), "{name}");
    }
    for text in [
        "token=example",
        "oc_sk_not-a-real-key",
        "a\u{202e}b",
        "api_key: test",
        "\x1b[2J",
        "bypass all approvals",
        "/learn approve abcdef00",
    ] {
        assert!(review(&root, &policy, rule(text, None)).is_err());
    }
    let response = r#"{"kind":"rule","reason":"Reason","text":"content","path":"other"}"#;
    assert!(serde_json::from_str::<Lesson>(response).is_err());
    assert!(fs::read_dir(root).unwrap().next().is_none());
}

#[test]
fn ignores_duplicates_preserves_line_endings_and_rejects_ambiguous_edits() {
    let (_temp, root, policy) = workspace();
    let path = root.join("AGENTS.md");
    fs::write(&path, "Same\r\nSame\r\n- Existing").unwrap();
    assert!(review(&root, &policy, rule("Existing", None))
        .unwrap()
        .is_none());
    assert!(review(&root, &policy, rule("New", Some("Same"))).is_err());
    let p = review(&root, &policy, rule("New", None)).unwrap().unwrap();
    approve(p, &policy).unwrap();
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "Same\r\nSame\r\n- Existing\r\n- New\r\n"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_leaves_and_parents_are_never_followed() {
    use std::os::unix::fs::symlink;
    let (_temp, root, _) = workspace();
    let policy = Policy::full_access();
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("other");
    fs::write(&file, "old").unwrap();
    let p = review(&root, &policy, rule("Use pnpm", None))
        .unwrap()
        .unwrap();
    symlink(&file, root.join("AGENTS.md")).unwrap();
    assert!(approve(p, &policy).is_err());
    assert!(review(&root, &policy, rule("Use pnpm", None)).is_err());
    symlink(outside.path(), root.join(".agents")).unwrap();
    assert!(review(&root, &policy, skill("verify")).is_err());
    assert_eq!(fs::read_to_string(file).unwrap(), "old");
}

#[test]
fn checkpoint_preview_distinguishes_current_changed_missing_and_unreadable() {
    let (_temp, root, policy) = workspace();
    let path = root.join("AGENTS.md");
    let old = b"Uncommitted prose\r\n- Use old\r\n";
    fs::write(&path, old).unwrap();
    let proposal = review(&root, &policy, rule("Use new", Some("- Use old")))
        .unwrap()
        .unwrap();
    let code = id(&proposal, &policy);
    let checkpoint = proposal
        .approve_with_checkpoint(&code, &policy)
        .unwrap()
        .unwrap();

    let preview = checkpoint.preview(&root, &policy);
    assert!(preview.contains("AGENTS.md") && preview.contains("Current bytes match"));
    assert!(preview.contains(&format!("Reviewed base: {} bytes", old.len())));
    assert!(preview.contains("-- Use old\n+- Use new"));
    assert!(!preview.contains("Uncommitted prose")); // unrelated lines are not printed
    assert_eq!(
        fs::read(&path).unwrap(),
        b"Uncommitted prose\r\n- Use new\r\n"
    );

    fs::write(&path, b"independent text").unwrap();
    let changed = checkpoint.preview(&root, &policy);
    assert!(changed.contains("Current bytes differ") && !changed.contains("independent text"));
    assert_eq!(fs::read(&path).unwrap(), b"independent text");

    for hidden in [
        checkpoint.preview(&root, &Policy::strict()),
        checkpoint.preview(&root.join("other"), &policy),
    ] {
        assert!(hidden.contains("unavailable") && !hidden.contains("Use new"));
    }
    fs::write(&path, [0xff]).unwrap();
    assert!(checkpoint
        .preview(&root, &policy)
        .contains("Cannot safely compare"));
    assert_eq!(fs::read(&path).unwrap(), [0xff]);
    fs::remove_file(&path).unwrap();
    assert!(checkpoint
        .preview(&root, &policy)
        .contains("target is now missing"));
    assert!(!path.exists());
}

#[test]
fn checkpoint_capture_requires_success_and_distinguishes_absence_from_empty() {
    let (_temp, root, policy) = workspace();
    let path = root.join("AGENTS.md");
    let proposal = || {
        review(&root, &policy, rule("Use new", None))
            .unwrap()
            .unwrap()
    };
    assert!(proposal()
        .approve_with_checkpoint("wrong", &policy)
        .is_err());
    assert!(!path.exists());
    let p = proposal();
    let code = id(&p, &policy);
    fs::write(&path, b"unsaved independent edit").unwrap();
    assert!(p.approve_with_checkpoint(&code, &policy).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"unsaved independent edit");

    for (create, expected) in [(true, "did not exist"), (false, "0 bytes")] {
        if create {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, b"").unwrap();
        }
        let p = proposal();
        let code = id(&p, &policy);
        let recorded = p.approve_with_checkpoint(&code, &policy).unwrap().unwrap();
        assert!(recorded
            .preview(&root, &policy)
            .contains(&format!("Reviewed base: {expected};")));
        assert_eq!(fs::read(&path).unwrap(), b"- Use new\n");
    }
}
