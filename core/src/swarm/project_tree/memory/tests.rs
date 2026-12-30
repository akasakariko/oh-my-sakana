use super::*;

fn selection(paths: &[&str]) -> ProjectSelection {
    ProjectSelection::new(paths.iter().map(|p| (*p).to_owned()).collect()).unwrap()
}

fn fixture() -> MemoryTree {
    MemoryTree::new(
        &selection(&["src/a.js", "b.json"]),
        &[
            ("src/a.js", "raw => raw\r\n", true),
            ("b.json", "{}", false),
        ],
    )
    .unwrap()
}

#[test]
fn exact_manifest_before_retaining_bytes() {
    let scope = selection(&["A.json", "b.js"]);
    assert!(MemoryTree::new(&scope, &[("a.json", "{}", false), ("b.js", "", false)]).is_err());
    assert!(MemoryTree::new(&scope, &[("A.json", "{}", false), ("A.json", "a", false)]).is_err());
    assert!(MemoryTree::new(&scope, &[("A.json", "{}", false)]).is_err());
    assert!(MemoryTree::new(&scope, &[("A.json", "{}", false), ("b.js", "\0", false)]).is_err());
    for scope in [
        ProjectSelection::with_manifest(vec![], vec!["a".into()], vec![], vec![]),
        ProjectSelection::with_manifest(vec!["a".into()], vec![], vec!["a".into()], vec![]),
        ProjectSelection::with_manifest(vec!["a".into()], vec![], vec![], vec!["a".into()]),
    ] {
        assert!(MemoryTree::new(&scope.unwrap(), &[("a", "", false)]).is_err());
    }
}

#[test]
fn immutable_baseline_current_digest_and_exact_file_mode() {
    let mut tree = fixture();
    let first = tree.snapshot().unwrap();
    tree.replace(&first, "src/a.js", "雪\r\nEOF", &CancellationToken::new())
        .unwrap();
    let second = tree.snapshot().unwrap();
    assert_eq!(
        tree.texts(&second, "src/a.js").unwrap(),
        ("raw => raw\r\n", "雪\r\nEOF")
    );
    assert_eq!(
        first.data.files["src/a.js"].bytes.as_deref(),
        Some("raw => raw\r\n")
    );
    assert_eq!(first.data.number, 0);
    assert_eq!(second.data.number, 1);
    assert_eq!(second.data.files["src/a.js"].number, 1);
    assert!(second.data.files["src/a.js"].executable);
    assert_eq!(tree.texts(&second, "b.json").unwrap(), ("{}", "{}"));
    assert_eq!(second.data.files["b.json"].number, 0);
    assert_eq!(
        second.data.digest,
        crate::swarm::project_tree::tree_digest(&second.data.files)
    );
    assert_ne!(first.data.digest, second.data.digest);
    tree.replace(&second, "b.json", "{}", &CancellationToken::new())
        .unwrap();
    assert!(Arc::ptr_eq(&second.data, &tree.snapshot().unwrap().data));
    drop(tree);
}

#[test]
fn foreign_stale_cancelled_and_revoked_do_not_publish() {
    let mut tree = fixture();
    let foreign = fixture();
    let external = foreign.snapshot().unwrap();
    let before = tree.snapshot().unwrap();
    let cancel = CancellationToken::new();
    assert_eq!(external.data.digest, before.data.digest);
    assert!(tree.replace(&external, "b.json", "1", &cancel).is_err());
    assert!(tree.texts(&external, "b.json").is_err());
    assert!(tree.replace(&before, "new.json", "1", &cancel).is_err());
    assert!(tree.replace(&before, "b.json", "\0", &cancel).is_err());
    tree.replace(&before, "b.json", "1", &cancel).unwrap();
    assert!(tree.replace(&before, "b.json", "2", &cancel).is_err());
    assert!(tree.texts(&before, "b.json").is_err());
    let current = tree.snapshot().unwrap();
    cancel.cancel();
    assert!(tree.replace(&current, "b.json", "2", &cancel).is_err());
    assert_eq!(tree.texts(&current, "b.json").unwrap(), ("{}", "1"));
    tree.owner.revoke();
    assert!(tree
        .replace(&current, "b.json", "2", &CancellationToken::new())
        .is_err());
    assert!(tree.snapshot().is_err());
    assert!(tree.texts(&current, "b.json").is_err());
    drop(tree);
    drop(foreign);
    assert!(external.owner.live().is_err());
}

#[test]
fn retained_revisions_are_bounded_and_capacity_is_reclaimed() {
    let mut tree = fixture();
    let cancel = CancellationToken::new();
    let mut held = Vec::new();
    for n in 1..RESIDENT_REVISIONS {
        let snapshot = tree.snapshot().unwrap();
        tree.replace(&snapshot, "b.json", &n.to_string(), &cancel)
            .unwrap();
        held.push(snapshot);
    }
    let current = tree.snapshot().unwrap();
    assert_eq!(tree.slots.available_permits(), 0);
    assert!(tree.replace(&current, "b.json", "extra", &cancel).is_err());
    assert!(Arc::ptr_eq(&tree.current, &current.data));
    drop(held);
    tree.replace(&current, "b.json", "extra", &cancel).unwrap();
    assert_eq!(
        tree.texts(&tree.snapshot().unwrap(), "b.json").unwrap(),
        ("{}", "extra")
    );
}

#[test]
fn byte_and_revision_boundaries_are_atomic() {
    let full = "x".repeat(crate::swarm::project_tree::MAX_FILE_BYTES);
    let over = format!("{full}x");
    let n = MAX_TREE_BYTES / full.len();
    let paths: Vec<_> = (0..=n).map(|i| format!("f{i}")).collect();
    let paths_ref: Vec<_> = paths.iter().map(String::as_str).collect();
    let scope = selection(&paths_ref);
    let mut inputs: Vec<_> = paths_ref
        .iter()
        .map(|p| (*p, full.as_str(), false))
        .collect();
    assert!(MemoryTree::new(&scope, &inputs).is_err());
    inputs[n].1 = "";
    let mut tree = MemoryTree::new(&scope, &inputs).unwrap();
    let at_limit = tree.snapshot().unwrap();
    let cancel = CancellationToken::new();
    assert!(tree.replace(&at_limit, &paths[n], "x", &cancel).is_err());
    assert!(tree.replace(&at_limit, &paths[0], &over, &cancel).is_err());
    assert!(Arc::ptr_eq(&at_limit.data, &tree.current));
    drop(tree);

    let mut tree = fixture();
    for n in 1..=MAX_REVISIONS {
        let snapshot = tree.snapshot().unwrap();
        tree.replace(&snapshot, "b.json", &n.to_string(), &cancel)
            .unwrap();
    }
    let last = tree.snapshot().unwrap();
    assert_eq!(last.data.number, MAX_REVISIONS);
    assert!(tree.replace(&last, "b.json", "exhausted", &cancel).is_err());
    assert!(Arc::ptr_eq(&last.data, &tree.current));
    drop(tree);
}
