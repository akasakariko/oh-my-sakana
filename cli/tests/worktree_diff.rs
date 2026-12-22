use std::{fs, path::Path, process::Command};
#[cfg(not(unix))]
use tempfile::tempdir;

#[cfg(unix)]
fn tempdir() -> std::io::Result<tempfile::TempDir> {
    // The reader expects a physical workspace path; the system temporary
    // directory can live below a symlink (e.g. /var on macOS).
    tempfile::tempdir_in(tempfile::env::temp_dir().canonicalize()?)
}

fn git_output(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_DEFAULT_HASH", "sha1")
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
        .unwrap()
}

fn git(cwd: &Path, args: &[&str]) {
    let out = git_output(cwd, args);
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
fn staged_path_merge_matches_git_order_before_the_row_limit() {
    for count in [8, 180] {
        let temp = tempdir().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        for i in 0..count {
            if i % 4 != 0 {
                fs::write(root.join(format!("f{i:03}")), "before\n").unwrap();
            }
        }
        fs::write(root.join("z-tail"), "before\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "baseline"]);
        for i in 0..count {
            let path = root.join(format!("f{i:03}"));
            match i % 4 {
                0 | 2 => fs::write(path, "after\n").unwrap(),
                1 => fs::remove_file(path).unwrap(),
                _ => {}
            }
        }
        fs::write(root.join("a-first"), "new\n").unwrap();
        fs::remove_file(root.join("z-tail")).unwrap();
        git(root, &["add", "-A"]);
        let git_diff = git_output(root, &["diff", "--cached", "--no-renames", "--name-only"]);
        assert!(git_diff.status.success());
        let names = std::str::from_utf8(&git_diff.stdout).unwrap();
        let report = oms_worktree::read(root, &|_| true).unwrap();
        assert_eq!(report.partial, names.lines().count() > 128);
        let paths: Vec<_> = report
            .changes
            .iter()
            .map(|c| {
                c.label
                    .strip_prefix("staged  ")
                    .unwrap()
                    .split("  ")
                    .next()
                    .unwrap()
            })
            .collect();
        assert_eq!(paths, names.lines().take(128).collect::<Vec<_>>());
    }
}

#[test]
fn intent_to_add_keeps_working_additions_separate_from_staged_contents() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join("mixed"), "base\n").unwrap();
    fs::write(root.join("restored"), "previous\n").unwrap();
    git(root, &["add", "mixed", "restored"]);
    git(root, &["commit", "-qm", "baseline"]);
    fs::write(root.join("mixed"), "staged\n").unwrap();
    git(root, &["add", "mixed"]);
    fs::write(root.join("mixed"), "working\n").unwrap();
    git(root, &["rm", "--cached", "restored"]);
    for (name, content) in [
        ("empty", ""),
        ("draft", "line one\nline two\n"),
        ("missing", "temporary\n"),
        ("other", "untracked\n"),
        ("hidden", "excluded by the read policy\n"),
    ] {
        fs::write(root.join(name), content).unwrap();
    }
    git(
        root,
        &[
            "add", "-N", "empty", "draft", "missing", "restored", "hidden",
        ],
    );
    fs::remove_file(root.join("missing")).unwrap();
    let index = fs::read(root.join(".git/index")).unwrap();
    let report = oms_worktree::read(root, &|p| !p.ends_with("hidden")).unwrap();
    assert!(!report.partial);
    let labels: Vec<_> = report.changes.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "staged  mixed  +1 −1",
            "staged  restored  +0 −1  · deleted file",
            "unstaged  draft  +2 −0  · intent to add",
            "unstaged  empty  +0 −0  · intent to add",
            "unstaged  missing  · intent to add; no working file at path",
            "unstaged  mixed  +1 −1",
            "unstaged  restored  +1 −0  · intent to add",
            "untracked  other  +1 −0",
        ]
    );
    let draft = report
        .changes
        .iter()
        .find(|c| c.label.contains("  draft  "))
        .unwrap();
    assert!(draft.lines.iter().any(|line| line == "+line two"));
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert!(!root.join(".git/index.lock").exists());
}

#[test]
fn oversized_intent_to_add_is_not_a_clean_file_or_a_staged_addition() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join("large"), vec![b'x'; 300 * 1024]).unwrap();
    git(root, &["add", "-N", "large"]);
    let report = oms_worktree::read(root, &|_| true).unwrap();
    assert!(report.partial);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(
        report.changes[0].label,
        "unreviewed  large  · intent to add; working file unavailable"
    );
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
        .any(|c| c.label == "unstaged  item  +0 −1  · deleted file"
            && c.lines.iter().any(|line| line == "-old file")));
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
        ".sakana/skipped-release-nightly",
        "custom/skipped-release-nightly",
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
        ".sakana/skipped-release-nightly",
        "custom/skipped-release-nightly",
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

#[test]
fn empty_file_deletions_and_staged_modes_keep_their_status() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    for name in ["staged-empty", "unstaged-empty"] {
        fs::write(root.join(name), []).unwrap();
    }
    for name in ["mode-only", "mode-and-text"] {
        fs::write(root.join(name), "old text\n").unwrap();
    }
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "mode and presence fixture"]);
    fs::remove_file(root.join("staged-empty")).unwrap();
    git(root, &["add", "-u", "--", "staged-empty"]);
    fs::remove_file(root.join("unstaged-empty")).unwrap();
    fs::write(root.join("mode-and-text"), "new text\n").unwrap();
    #[cfg(unix)]
    for name in ["mode-only", "mode-and-text"] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(
        root,
        &["add", "--chmod=+x", "--", "mode-only", "mode-and-text"],
    );

    let report = oms_worktree::read(root, &|_| true).unwrap();
    for (area, file) in [("staged", "staged-empty"), ("unstaged", "unstaged-empty")] {
        let expected = format!("{area}  {file}  +0 −0  · deleted file");
        let row = report
            .changes
            .iter()
            .find(|row| row.label == expected)
            .unwrap();
        assert_eq!(row.lines, ["deleted file"]);
    }
    let mode_only = report
        .changes
        .iter()
        .find(|row| row.label == "staged  mode-only  · mode 100644 → 100755")
        .unwrap();
    assert_eq!(mode_only.lines, ["mode 100644 → 100755"]);
    let with_hunks = report
        .changes
        .iter()
        .find(|row| row.label == "staged  mode-and-text  +1 −1  · mode 100644 → 100755")
        .unwrap();
    assert_eq!(with_hunks.lines[0], "mode 100644 → 100755");
    assert!(with_hunks.lines.iter().any(|line| line == "-old text"));
    assert!(with_hunks.lines.iter().any(|line| line == "+new text"));
}

#[test]
fn oversized_tracked_file_is_unreviewed_not_assumed_clean() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let path = root.join("large.bin");
    let mut bytes = vec![0; 300 * 1024];
    fs::write(&path, &bytes).unwrap();
    git(root, &["add", "large.bin"]);
    git(root, &["commit", "-qm", "ordinary large binary"]);
    bytes[1] = 9;
    fs::write(path, bytes).unwrap();
    let report = oms_worktree::read(root, &|_| true).unwrap();
    assert!(report.partial);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(
        report.changes[0].label,
        "unreviewed  large.bin  · working file unavailable; change not determined",
    );
}

#[test]
fn bounded_preview_never_leaves_an_empty_navigable_hunk() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let original = (0..30).map(|i| format!("line {i}\n")).collect::<String>();
    fs::write(root.join("notes"), &original).unwrap();
    git(root, &["add", "notes"]);
    git(root, &["commit", "-qm", "truncation fixture"]);
    fs::write(
        root.join("notes"),
        original
            .replace("line 0\n", &"first hunk\n".repeat(185))
            .replace("line 29\n", "second hunk\n"),
    )
    .unwrap();
    let report = oms_worktree::read(root, &|_| true).unwrap();
    let lines = &report.changes[0].lines;
    assert!(lines.len() <= 192);
    assert_eq!(lines.last().unwrap(), "[preview truncated]");
    assert_eq!(
        lines.iter().filter(|line| line.starts_with("@@")).count(),
        1
    );
    assert!(lines
        .windows(2)
        .all(|pair| !pair[0].starts_with("@@") || pair[1] != "[preview truncated]"));
}

#[test]
fn head_keeps_unicode_branch_name_suffix() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    git(root, &["branch", "-m", "ordinary"]);
    fs::write(root.join("note"), "ordinary branch\n").unwrap();
    git(root, &["add", "note"]);
    git(root, &["commit", "-qm", "first fixture branch"]);
    let wide_space_name = "ordinary\u{00a0}";
    git(root, &["checkout", "-qb", wide_space_name]);
    fs::write(root.join("note"), "other branch\n").unwrap();
    git(root, &["commit", "-qam", "second fixture branch"]);
    for packed in [false, true] {
        if packed {
            git(root, &["pack-refs", "--all"]);
        }
        for branch in ["ordinary", wide_space_name] {
            git(root, &["checkout", "-q", branch]);
            let report = oms_worktree::read(root, &|_| true).unwrap();
            assert!(report.changes.is_empty() && !report.partial, "{branch:?}");
        }
    }
}

#[test]
fn reserved_runtime_names_do_not_hide_ordinary_neighbor_files() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let home = root.join("custom");
    fs::create_dir(&home).unwrap();
    for name in [
        "state-chatgpt-fixture_1.json",
        ".oms-0123456789abcdef.tmp",
        ".oms-prefs-ABCDEF0123456789.tmp",
        "state-chatgpt-guide.md",
        ".oms-note.tmp",
    ] {
        fs::write(home.join(name), "ordinary synthetic fixture\n").unwrap();
    }
    let report = oms_worktree::read_with_home(root, Some(&home), &|_| true).unwrap();
    let labels: Vec<_> = report
        .changes
        .iter()
        .map(|row| row.label.as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "untracked  custom/.oms-note.tmp  +1 −0",
            "untracked  custom/state-chatgpt-guide.md  +1 −0",
        ]
    );
}

#[test]
fn channel_receipts_and_install_backups_are_reserved_anywhere_but_similar_names_are_visible() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let receipt = "workspace/config/.oms-release-channels-v1/fixture-id/a";
    let backup = "workspace/bin/.OMS-UPDATES-V1/a/fixture-backup";
    let token = "workspace/bin/.oms-updates-v1/install-id";
    let neighbor_receipts = "workspace/config/.oms-release-channels-v1-notes/ordinary.txt";
    let neighbor_backups = "workspace/bin/.oms-updates-v10/ordinary.txt";
    let tracked = [receipt, backup, neighbor_receipts, neighbor_backups];
    for name in tracked {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "baseline fixture\n").unwrap();
    }
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "synthetic runtime exclusions"]);
    fs::write(root.join(receipt), "staged receipt fixture\n").unwrap();
    git(root, &["add", receipt]);
    fs::write(root.join(receipt), "unstaged receipt fixture\n").unwrap();
    fs::write(root.join(backup), "unstaged backup fixture\n").unwrap();
    fs::create_dir_all(root.join(token).parent().unwrap()).unwrap();
    fs::write(root.join(token), "untracked token fixture\n").unwrap();
    fs::write(root.join(neighbor_receipts), "ordinary project fixture\n").unwrap();
    fs::write(root.join(neighbor_backups), "different project fixture\n").unwrap();
    let untracked = "workspace/bin/.oms-updates-v1.txt";
    fs::write(root.join(untracked), "ordinary neighbor\n").unwrap();

    // Also ensures reserved files never reach the permission/publication
    // callback, which precedes content preview generation.
    let previous_index = fs::read(root.join(".git/index")).unwrap();
    let report = oms_worktree::read(root, &|path| {
        let relative = path.strip_prefix(root).unwrap();
        assert!(!relative.components().any(|part| {
            part.as_os_str().eq_ignore_ascii_case(".oms-updates-v1")
                || part.as_os_str().eq_ignore_ascii_case(".oms-release-channels-v1")
        }), "offered a reserved channel runtime path");
        true
    })
    .unwrap();
    let labels: Vec<_> = report.changes.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels.len(), 3);
    for path in [neighbor_receipts, neighbor_backups, untracked] {
        assert!(labels.iter().any(|line| line.contains(path)), "{labels:?}");
    }
    assert!(!report.partial);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), previous_index);
}

#[test]
fn case_distinct_sibling_is_not_the_custom_home() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let home = root.join("custom");
    fs::create_dir(&home).unwrap();
    let sibling = root.join("Custom");
    match fs::create_dir(&sibling) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return,
        Err(e) => panic!("cannot create fixture directory: {e}"),
    }
    fs::write(home.join("state.json"), "synthetic default\n").unwrap();
    fs::write(sibling.join("state.json"), "ordinary project file\n").unwrap();
    let report = oms_worktree::read_with_home(root, Some(&home), &|_| true).unwrap();
    assert_eq!(report.changes.len(), 1);
    assert_eq!(
        report.changes[0].label,
        "untracked  Custom/state.json  +1 −0"
    );
}

#[test]
fn normal_merge_conflicts_are_distinct_from_unaffected_worktree_changes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-qb", "original"]);
    for name in ["both", "removed", "denied", "staged", "unstaged"] {
        fs::write(root.join(name), "base\n").unwrap();
    }
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    git(root, &["checkout", "-qb", "incoming"]);
    for name in ["both", "denied", "added"] {
        fs::write(root.join(name), "incoming\n").unwrap();
    }
    fs::remove_file(root.join("removed")).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "incoming"]);
    git(root, &["checkout", "-q", "original"]);
    for name in ["both", "removed", "denied", "added"] {
        fs::write(root.join(name), "local\n").unwrap();
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "local"]);
    assert_eq!(
        git_output(root, &["merge", "--no-edit", "incoming"])
            .status
            .code(),
        Some(1)
    );
    for name in ["staged", "unstaged", "untracked"] {
        fs::write(root.join(name), "changed\n").unwrap();
    }
    git(root, &["add", "staged"]);

    let index = fs::read(root.join(".git/index")).unwrap();
    let contents = fs::read(root.join("both")).unwrap();
    let report = oms_worktree::read(root, &|p| !p.ends_with("denied")).unwrap();
    let labels: Vec<_> = report
        .changes
        .iter()
        .map(|change| change.label.as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "conflicted  added  · index stages: ours, theirs",
            "conflicted  both  · index stages: base, ours, theirs",
            "conflicted  removed  · index stages: base, ours",
            "staged  staged  +1 −1",
            "unstaged  unstaged  +1 −1",
            "untracked  untracked  +1 −0",
        ]
    );
    assert!(!report.partial);
    assert_eq!(
        report.changes[1].lines,
        ["index stages: base, ours, theirs"]
    );
    assert_eq!(fs::read(root.join("both")).unwrap(), contents);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert!(!root.join(".git/index.lock").exists());

    // A later scan after the user resolves a path should show a normal diff.
    fs::write(root.join("both"), "resolved\n").unwrap();
    git(root, &["add", "both"]);
    let report = oms_worktree::read(root, &|p| !p.ends_with("denied")).unwrap();
    assert!(report
        .changes
        .iter()
        .any(|c| c.label == "staged  both  +1 −1"));
    assert!(!report
        .changes
        .iter()
        .any(|c| c.label.starts_with("conflicted  both ")));
}

#[test]
fn directory_replacing_an_unresolved_file_has_a_partial_untracked_view() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let part = root.join("part");
    git(root, &["init", "-qb", "original"]);
    fs::write(&part, "base\n").unwrap();
    git(root, &["add", "part"]);
    git(root, &["commit", "-qm", "base"]);
    git(root, &["checkout", "-qb", "incoming"]);
    fs::write(&part, "incoming\n").unwrap();
    git(root, &["commit", "-qam", "incoming"]);
    git(root, &["checkout", "-q", "original"]);
    fs::write(&part, "local\n").unwrap();
    git(root, &["commit", "-qam", "local"]);
    assert_eq!(
        git_output(root, &["merge", "--no-edit", "incoming"])
            .status
            .code(),
        Some(1)
    );
    fs::remove_file(&part).unwrap();
    fs::create_dir(&part).unwrap();
    let note = part.join("human-note.txt");
    fs::write(&note, "note in the replacement directory\n").unwrap();
    fs::write(root.join("outside"), "reviewable\n").unwrap();
    let status = git_output(root, &["status", "--porcelain", "--untracked-files=all"]);
    assert!(status.status.success());
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(status.lines().any(|line| line == "UU part"));
    assert!(status.lines().any(|line| line == "?? part/human-note.txt"));

    let index = fs::read(root.join(".git/index")).unwrap();
    let report = oms_worktree::read(root, &|path| {
        assert!(!path.starts_with(&part) || path == part, "entered conflict");
        true
    })
    .unwrap();
    assert!(report.partial);
    assert!(report.notice.starts_with("Partial view"));
    let labels: Vec<_> = report
        .changes
        .iter()
        .map(|change| change.label.as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "conflicted  part  · index stages: base, ours, theirs",
            "untracked  outside  +1 −0",
        ]
    );
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(
        fs::read_to_string(&note).unwrap(),
        "note in the replacement directory\n"
    );
    assert!(!root.join(".git/index.lock").exists());
}

#[test]
fn unmerged_ignore_rules_withhold_only_the_affected_untracked_subtree() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("sub")).unwrap();
    let rules = root.join("sub/.gitignore");
    git(root, &["init", "-qb", "original"]);
    fs::write(&rules, "base.tmp\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    git(root, &["checkout", "-qb", "incoming"]);
    fs::write(&rules, "incoming.tmp\n").unwrap();
    git(root, &["commit", "-qam", "incoming"]);
    git(root, &["checkout", "-q", "original"]);
    fs::write(&rules, "local.tmp\n").unwrap();
    git(root, &["commit", "-qam", "local"]);
    assert_eq!(
        git_output(root, &["merge", "--no-edit", "incoming"])
            .status
            .code(),
        Some(1)
    );
    fs::write(root.join("sub/draft"), "in conflicted subtree\n").unwrap();
    fs::write(root.join("outside"), "reviewable\n").unwrap();

    let report = oms_worktree::read(root, &|_| true).unwrap();
    assert!(report.partial);
    let labels: Vec<_> = report
        .changes
        .iter()
        .map(|change| change.label.as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "conflicted  sub/.gitignore  · index stages: base, ours, theirs",
            "untracked  outside  +1 −0",
        ]
    );
}

#[test]
fn policy_is_consulted_for_clean_tracked_and_untracked_paths() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let tracked = root.join("tracked.txt");
    let untracked = root.join("untracked.txt");
    fs::write(&tracked, "tracked fixture\n").unwrap();
    git(root, &["add", "tracked.txt"]);
    git(root, &["commit", "-qm", "ordinary tracked file"]);
    fs::write(&untracked, "untracked fixture\n").unwrap();
    let saw_tracked = std::cell::Cell::new(false);
    let saw_untracked = std::cell::Cell::new(false);
    let report = oms_worktree::read(root, &|path| {
        if path == tracked {
            saw_tracked.set(true);
            false
        } else if path == untracked {
            saw_untracked.set(true);
            false
        } else {
            true
        }
    })
    .unwrap();
    assert!(saw_tracked.get() && saw_untracked.get());
    assert!(report.changes.is_empty() && !report.partial);
}

#[test]
fn git_clean_crlf_checkout_is_a_raw_worktree_change() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join(".gitattributes"), "*.txt text eol=crlf\n").unwrap();
    fs::write(root.join("sample.txt"), b"one\r\ntwo\r\n").unwrap();
    fs::write(root.join("control"), b"unchanged\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "normalized text"]);

    let status = git_output(root, &["status", "--porcelain"]);
    assert!(status.status.success() && status.stdout.is_empty());
    let indexed = git_output(root, &["show", ":sample.txt"]);
    assert!(indexed.status.success());
    assert_eq!(indexed.stdout, b"one\ntwo\n");
    assert_eq!(
        fs::read(root.join("sample.txt")).unwrap(),
        b"one\r\ntwo\r\n"
    );
    // Avoid a racy-index fallback masking a stat-only comparison.
    fs::OpenOptions::new()
        .write(true)
        .open(root.join(".git/index"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        .unwrap();

    let report = oms_worktree::read(root, &|_| true).unwrap();
    assert!(!report.partial);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].label, "unstaged  sample.txt  +2 −2");
}

#[test]
fn tracked_parent_is_resolved_again_after_directory_replacement() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("repo");
    let nested = root.join("outer").join("nested");
    fs::create_dir_all(&nested).unwrap();
    git(&root, &["init", "-q"]);
    fs::write(nested.join("a.txt"), b"unchanged\n").unwrap();
    fs::write(nested.join("b.txt"), b"before\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "base"]);

    let incoming = temp.path().join("updated");
    fs::create_dir(&incoming).unwrap();
    fs::write(incoming.join("a.txt"), b"unchanged\n").unwrap();
    fs::write(incoming.join("b.txt"), b"after\n").unwrap();

    // Synchronize an ordinary directory replacement between the two reads,
    // without sleeps or racing the scanner on another thread.
    let replaced = std::cell::Cell::new(false);
    let report = oms_worktree::read(&root, &|path| {
        if path == nested.join("b.txt") && !replaced.replace(true) {
            fs::rename(&nested, temp.path().join("old")).unwrap();
            fs::rename(&incoming, &nested).unwrap();
        }
        true
    })
    .unwrap();
    assert!(replaced.get() && !report.partial);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(
        report.changes[0].label,
        "unstaged  outer/nested/b.txt  +1 −1"
    );
}

#[test]
fn tracked_parent_lookup_retries_a_missing_directory_for_the_next_file() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("repo");
    let nested = root.join("outer").join("nested");
    fs::create_dir_all(&nested).unwrap();
    git(&root, &["init", "-q"]);
    fs::write(nested.join("a.txt"), b"first\n").unwrap();
    fs::write(nested.join("b.txt"), b"second\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "base"]);

    let external = temp.path().join("relocated");
    fs::rename(&nested, &external).unwrap();
    let restored = std::cell::Cell::new(false);
    let report = oms_worktree::read(&root, &|path| {
        if path == nested.join("b.txt") && !restored.replace(true) {
            fs::rename(&external, &nested).unwrap();
        }
        true
    })
    .unwrap();
    assert!(restored.get() && !report.partial);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(
        report.changes[0].label,
        "unstaged  outer/nested/a.txt  +0 −1  · deleted file"
    );
}

#[cfg(unix)]
#[test]
fn raw_worktree_detects_same_length_and_mode_edits() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    fs::create_dir_all(root.join("nested/dir")).unwrap();
    let kept = root.join("nested/dir/kept.txt");
    let same_len = root.join("nested/dir/same_len.txt");
    let mode_only = root.join("nested/dir/mode_only.sh");
    fs::write(&kept, "unchanged\n").unwrap();
    fs::write(&same_len, "aaaa\n").unwrap();
    fs::write(&mode_only, "#!/bin/sh\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);

    // Racy same-second, same-length edit right after writing the index.
    fs::write(&same_len, "bbbb\n").unwrap();
    let report = oms_worktree::read(root, &|_| true).unwrap();
    assert_eq!(report.changes.len(), 1);
    assert_eq!(
        report.changes[0].label,
        "unstaged  nested/dir/same_len.txt  +1 −1"
    );

    // After staging the contents, a mode-only change and a clean sibling
    // remain distinguishable.
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "second"]);

    let clean = oms_worktree::read(root, &|_| true).unwrap();
    assert!(clean.changes.is_empty() && !clean.partial);

    fs::set_permissions(&mode_only, fs::Permissions::from_mode(0o755)).unwrap();
    let chmod_report = oms_worktree::read(root, &|_| true).unwrap();
    assert_eq!(chmod_report.changes.len(), 1);
    assert_eq!(
        chmod_report.changes[0].label,
        "unstaged  nested/dir/mode_only.sh  · mode 100644 → 100755"
    );
}

#[test]
fn tracked_read_scratch_handles_short_empty_and_unavailable_neighbors() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("nested").join("data");
    fs::create_dir_all(&dir).unwrap();
    git(root, &["init", "-q"]);
    fs::write(dir.join("a-large"), vec![b'x'; 100_000]).unwrap();
    fs::write(dir.join("b-short"), "before\n").unwrap();
    fs::write(dir.join("c-empty"), "").unwrap();
    fs::write(dir.join("d-unavailable"), "original\n").unwrap();
    fs::write(dir.join("e-after"), "last\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "ordinary varied file sizes"]);

    fs::write(dir.join("b-short"), "b\n").unwrap();
    fs::write(dir.join("d-unavailable"), vec![b'x'; 256 * 1024 + 1]).unwrap();
    fs::write(dir.join("e-after"), "").unwrap();
    let report = oms_worktree::read(root, &|_| true).unwrap();
    assert!(report.partial);
    let labels: Vec<_> = report.changes.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, [
        "unreviewed  nested/data/d-unavailable  · working file unavailable; change not determined",
        "unstaged  nested/data/b-short  +1 −1",
        "unstaged  nested/data/e-after  +0 −1",
    ]);
    assert!(report.changes[1].lines.iter().any(|line| line == "+b"));
    assert!(report.changes[2].lines.iter().any(|line| line == "-last"));
}
