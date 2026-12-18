use std::{fs, path::Path, process::Command};
use tempfile::tempdir;

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .args([
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "user.name=Fixture",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn local_fixture_compares_both_sides_of_index_and_untracked_without_writes() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join(".gitignore"), "ignored\n").unwrap();
    let original = (0..24).map(|i| format!("line {i}\n")).collect::<String>();
    fs::write(root.join("notes.txt"), &original).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    let staged = original
        .replace("line 0\n", "start\n")
        .replace("line 23\n", "end\n");
    fs::write(root.join("notes.txt"), &staged).unwrap();
    git(root, &["add", "notes.txt"]);
    fs::write(root.join("notes.txt"), format!("{staged}one more\n")).unwrap();
    fs::write(root.join("binary.dat"), [0, 1, 2]).unwrap();
    fs::write(root.join("ignored"), "skip").unwrap();
    fs::write(root.join("draft.txt"), "new\n").unwrap();
    for packed in [false, true] {
        if packed {
            git(root, &["repack", "-adq"]);
            git(root, &["prune-packed"]);
            git(root, &["pack-refs", "--all"]);
        }
        let index = fs::read(root.join(".git/index")).unwrap();
        let report = oms_worktree::read(root, &|_| true).unwrap();
        let staged = report
            .changes
            .iter()
            .find(|c| c.label.starts_with("staged"))
            .unwrap();
        assert_eq!(staged.label, "staged  notes.txt  +2 −2");
        assert_eq!(
            staged.lines.iter().filter(|l| l.starts_with("@@")).count(),
            2
        );
        assert!(report
            .changes
            .iter()
            .any(|c| c.label == "unstaged  notes.txt  +1 −0"));
        assert!(report
            .changes
            .iter()
            .any(|c| c.label == "untracked  draft.txt  +1 −0"));
        assert!(report
            .changes
            .iter()
            .any(|c| c.label.contains("binary: 0 → 3 bytes")));
        assert_eq!(report.changes.len(), 4);
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        assert!(!root.join(".git/index.lock").exists());
    }
}

#[test]
fn non_git_and_subdirectory_do_not_discover_parent_repositories() {
    let temp = tempdir().unwrap();
    assert!(oms_worktree::read(temp.path(), &|_| true).is_err());
    git(temp.path(), &["init", "-q"]);
    let child = temp.path().join("subdir");
    fs::create_dir(&child).unwrap();
    assert!(oms_worktree::read(&child, &|_| true).is_err());
}

#[test]
fn unborn_ignored_denied_and_large_files() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join("added"), "one\n").unwrap();
    git(root, &["add", "added"]);
    for p in ["private", "ignored"] {
        fs::write(root.join(p), "note").unwrap()
    }
    fs::write(root.join(".git/info/exclude"), "ignored\n").unwrap();
    fs::write(root.join("large"), vec![0; 300 * 1024]).unwrap();
    let report = oms_worktree::read(root, &|p| !p.ends_with("private")).unwrap();
    assert!(report
        .changes
        .iter()
        .any(|c| c.label == "staged  added  +1 −0"));
    assert!(report
        .changes
        .iter()
        .any(|c| c.label == "untracked  large  · bounded preview unavailable"));
    assert_eq!(report.changes.len(), 2);
}

#[cfg(unix)]
#[test]
fn links_are_listed_not_read_and_control_characters_are_not_rendered() {
    let repo = tempdir().unwrap();
    let outside = tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    fs::write(outside.path().join("note"), "outside sample").unwrap();
    std::os::unix::fs::symlink(outside.path().join("note"), repo.path().join("link")).unwrap();
    fs::write(repo.path().join("utf8"), "example\x1b[31m\n").unwrap();
    let report = oms_worktree::read(repo.path(), &|_| true).unwrap();
    assert!(report
        .changes
        .iter()
        .any(|c| c.label == "untracked  link  · symlink (not followed)"));
    assert!(report
        .changes
        .iter()
        .flat_map(|c| &c.lines)
        .all(|s| !s.contains("outside sample") && !s.contains('\x1b')));
}

#[test]
fn tracked_file_replaced_by_directory_shows_removal_and_local_children() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join("item"), "old file\n").unwrap();
    git(root, &["add", "item"]);
    git(root, &["commit", "-qm", "file"]);
    fs::remove_file(root.join("item")).unwrap();
    fs::create_dir(root.join("item")).unwrap();
    fs::write(root.join("item/child"), "new child\n").unwrap();
    let report = oms_worktree::read(root, &|_| true).unwrap();
    assert!(report
        .changes
        .iter()
        .any(|c| c.label == "unstaged  item  +0 −1"));
    assert!(report
        .changes
        .iter()
        .any(|c| c.label == "untracked  item/child  +1 −0"));
    assert!(!report.notice.contains("Partial"));
}

#[cfg(unix)]
#[test]
fn omitted_nonportable_filename_is_not_reported_as_a_complete_clean_scan() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join("draft:copy"), "ordinary note\n").unwrap();
    let report = oms_worktree::read(root, &|_| true).unwrap();
    assert!(report.changes.is_empty());
    assert!(report.notice.contains("Partial"));
}

#[test]
fn private_runtime_state_is_never_a_diff_but_project_config_is_reviewable() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    fs::create_dir_all(root.join(".sakana/sessions")).unwrap();
    fs::create_dir_all(root.join("custom/traces")).unwrap();
    for name in [
        ".sakana/sessions/note",
        ".sakana/credentials.json",
        "custom/traces/note",
        ".sakana/config.toml",
        "custom/config.toml",
        "customized/unused",
    ] {
        let p = root.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "baseline\n").unwrap();
    }
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "artificial fixture"]);
    let private = [
        ".sakana/sessions/note",
        ".sakana/credentials.json",
        "custom/traces/note",
    ];
    for p in private {
        fs::write(root.join(p), "staged sample\n").unwrap();
    }
    git(root, &["add", "."]);
    for p in private {
        fs::write(root.join(p), "working sample\n").unwrap();
    }
    fs::write(root.join(".sakana/history.jsonl"), "untracked sample").unwrap();
    fs::write(root.join("custom/sessions.db-wal"), "untracked sample").unwrap();
    for p in [
        ".sakana/config.toml",
        "custom/config.toml",
        "customized/unused",
    ] {
        fs::write(root.join(p), "updated\n").unwrap();
    }
    let report = oms_worktree::read_with_home(root, Some(&root.join("custom")), &|_| true).unwrap();
    assert_eq!(report.changes.len(), 3);
    for p in [
        ".sakana/config.toml",
        "custom/config.toml",
        "customized/unused",
    ] {
        assert!(report
            .changes
            .iter()
            .any(|c| c.label == format!("unstaged  {p}  +1 −1")));
    }
}

#[test]
fn nested_project_runtime_is_excluded_without_hiding_project_files() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let staged = "child/.sakana/sessions/staged-note";
    let unstaged = "child/.sakana/history.jsonl";
    let untracked = "child/deeper/.sakana/sessions/untracked-note";
    let config = "child/.sakana/config.toml";
    let similar = "child/.sakana-example/sessions/ordinary-note";
    for name in [staged, unstaged, untracked, config, similar] {
        let p = root.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        if [unstaged, config].contains(&name) {
            fs::write(p, "fixture baseline\n").unwrap();
        }
    }
    git(root, &["add", unstaged, config]);
    git(root, &["commit", "-qm", "nested project fixture"]);
    for name in [staged, unstaged, untracked, config, similar] {
        fs::write(root.join(name), "new fixture note\n").unwrap();
    }
    git(root, &["add", staged]);

    let report = oms_worktree::read(root, &|_| true).unwrap();
    let labels: Vec<_> = report.changes.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "unstaged  child/.sakana/config.toml  +1 −1",
            "untracked  child/.sakana-example/sessions/ordinary-note  +1 −0",
        ]
    );
    assert!(!report.notice.contains("Partial"));
}
