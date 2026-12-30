use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.dir.path().join(name), bytes).unwrap();
    }

    // This is not a native consent or root issuer. It only supplies synthetic
    // ordinary file handles whose contents and creation are known to the test.
    fn hold(&self, name: &str) -> AdmittedFile {
        let handle = File::open(self.dir.path().join(name)).unwrap();
        let admitted = inspect(&handle).unwrap();
        AdmittedFile {
            name: name.to_owned(),
            handle,
            admitted,
            attempts: Arc::new(AtomicUsize::new(0)),
        }
    }
}

fn selection(names: &[&str]) -> ProjectSelection {
    ProjectSelection::new(names.iter().map(|name| (*name).to_owned()).collect()).unwrap()
}

fn admitted(selection: ProjectSelection, files: Vec<AdmittedFile>) -> AdmittedSources {
    AdmittedSources {
        owner: ProjectGate::new(),
        selection,
        files,
        expires: Instant::now() + Duration::from_secs(60),
        between_passes: None,
    }
}

fn attempts(input: &AdmittedSources) -> Vec<Arc<AtomicUsize>> {
    input
        .files
        .iter()
        .map(|file| Arc::clone(&file.attempts))
        .collect()
}

fn untouched(counters: &[Arc<AtomicUsize>]) {
    assert!(counters
        .iter()
        .all(|counter| counter.load(Ordering::Relaxed) == 0));
}

#[test]
fn source_exact_direct_manifest_and_modes() {
    let f = Fixture::new();
    let first = "雪\r\nno final newline";
    let second = "raw => raw\r\n";
    f.write("a.json", first.as_bytes());
    f.write("b.js", second.as_bytes());
    f.write("empty.txt", b"");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let p = f.dir.path().join("b.js");
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let input = admitted(
        selection(&["a.json", "b.js", "empty.txt"]),
        vec![f.hold("b.js"), f.hold("empty.txt"), f.hold("a.json")],
    );
    let owner = Arc::clone(&input.owner);
    let counts = attempts(&input);
    let capture = input.capture(&CancellationToken::new()).unwrap();
    assert!(Arc::ptr_eq(capture.owner(), &owner));
    let entries: Vec<_> = capture.entries().collect();
    assert_eq!(
        entries,
        [
            ("a.json", first, false),
            ("b.js", second, cfg!(unix)),
            ("empty.txt", "", false)
        ]
    );
    // Nonempty files read once + EOF on each pass; empty performs EOF only.
    assert_eq!(counts[0].load(Ordering::Relaxed), 4);
    assert_eq!(counts[1].load(Ordering::Relaxed), 2);
    assert_eq!(counts[2].load(Ordering::Relaxed), 4);
}

#[test]
fn source_denied_manifest_never_reads_any_handle() {
    let f = Fixture::new();
    f.write("a.json", b"{}");
    f.write("b.json", b"[]");
    let native = ProjectSelection::new(vec!["a.json".into()])
        .unwrap()
        .with_builtin_json_checks(vec!["a.json".into()])
        .unwrap();
    for scope in [
        selection(&["other.json"]),
        selection(&["A.json"]),
        selection(&["nested/a.json"]),
        ProjectSelection::with_manifest(vec![], vec!["a.json".into()], vec![], vec![]).unwrap(),
        ProjectSelection::with_manifest(
            vec!["a.json".into()],
            vec![],
            vec!["a.json".into()],
            vec![],
        )
        .unwrap(),
        ProjectSelection::with_manifest(
            vec!["a.json".into()],
            vec![],
            vec![],
            vec!["a.json".into()],
        )
        .unwrap(),
        native,
    ] {
        let input = admitted(scope, vec![f.hold("a.json")]);
        let counts = attempts(&input);
        assert!(input.capture(&CancellationToken::new()).is_err());
        untouched(&counts);
    }
    let input = admitted(
        selection(&["a.json", "b.json"]),
        vec![f.hold("a.json"), f.hold("a.json")],
    );
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    untouched(&counts);
}

#[test]
fn source_reject_substituted_duplicate_and_multilink_handles_before_read() {
    let f = Fixture::new();
    f.write("a.json", b"{}");
    f.write("b.json", b"{}");
    let mut substituted = f.hold("b.json");
    substituted.handle = f.hold("a.json").handle;
    let input = admitted(
        selection(&["a.json", "b.json"]),
        vec![f.hold("a.json"), substituted],
    );
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    untouched(&counts);

    // Two different selected labels must never admit the same held file.
    let mut duplicate = f.hold("a.json");
    duplicate.name = "b.json".into();
    let input = admitted(
        selection(&["a.json", "b.json"]),
        vec![f.hold("a.json"), duplicate],
    );
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    untouched(&counts);

    // Add an inert hardlink after the held ordinary witness was recorded.
    let held = f.hold("b.json");
    std::fs::hard_link(f.dir.path().join("b.json"), f.dir.path().join("alias.json")).unwrap();
    let input = admitted(
        selection(&["a.json", "b.json"]),
        vec![f.hold("a.json"), held],
    );
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    untouched(&counts);
}

#[test]
fn source_reject_directory_and_changed_mode_before_read() {
    let f = Fixture::new();
    f.write("a.json", b"{}");
    f.write("b.json", b"{}");
    let mut bad = f.hold("b.json");
    #[cfg(unix)]
    let directory = File::open(f.dir.path()).unwrap();
    #[cfg(windows)]
    let directory = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(f.dir.path())
            .unwrap()
    };
    bad.handle = directory;
    let input = admitted(
        selection(&["a.json", "b.json"]),
        vec![f.hold("a.json"), bad],
    );
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    untouched(&counts);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let before = f.hold("b.json");
        std::fs::set_permissions(
            f.dir.path().join("b.json"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let input = admitted(
            selection(&["a.json", "b.json"]),
            vec![f.hold("a.json"), before],
        );
        let counts = attempts(&input);
        assert!(input.capture(&CancellationToken::new()).is_err());
        untouched(&counts);
    }
}

#[test]
fn source_per_file_total_and_invalid_text_bounds() {
    let f = Fixture::new();
    f.write("small.json", b"{}");
    f.write("big.json", &vec![b'x'; MAX_FILE_BYTES + 1]);
    let input = admitted(
        selection(&["small.json", "big.json"]),
        vec![f.hold("small.json"), f.hold("big.json")],
    );
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    untouched(&counts);

    let count = MAX_TREE_BYTES / MAX_FILE_BYTES + 1;
    let names: Vec<_> = (0..count).map(|n| format!("file{n}.txt")).collect();
    let full = vec![b'x'; MAX_FILE_BYTES];
    for name in &names {
        f.write(name, &full);
    }
    let input = admitted(
        ProjectSelection::new(names.clone()).unwrap(),
        names.iter().map(|name| f.hold(name)).collect(),
    );
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    untouched(&counts);
    // The exact aggregate ceiling is valid.
    let bounded = &names[..count - 1];
    let input = admitted(
        ProjectSelection::new(bounded.to_vec()).unwrap(),
        bounded.iter().map(|name| f.hold(name)).collect(),
    );
    let result = input.capture(&CancellationToken::new()).unwrap();
    assert_eq!(
        result
            .entries()
            .map(|(_, text, _)| text.len())
            .sum::<usize>(),
        MAX_TREE_BYTES
    );
    for bad in [b"\xff".as_slice(), b"\0".as_slice()] {
        f.write("bad.txt", bad);
        let input = admitted(selection(&["bad.txt"]), vec![f.hold("bad.txt")]);
        assert!(input.capture(&CancellationToken::new()).is_err());
    }
}

#[test]
fn source_interpass_mutation_prevents_any_capture() {
    let f = Fixture::new();
    f.write("a.json", b"{}");
    f.write("b.json", b"[]");
    let mut input = admitted(
        selection(&["a.json", "b.json"]),
        vec![f.hold("a.json"), f.hold("b.json")],
    );
    let counts = attempts(&input);
    let path = f.dir.path().join("b.json");
    input.between_passes = Some(Box::new(move || std::fs::write(path, b"{}").unwrap()));
    assert!(input.capture(&CancellationToken::new()).is_err());
    assert!(counts
        .iter()
        .all(|counter| counter.load(Ordering::Relaxed) >= 2));
    assert_eq!(std::fs::read(f.dir.path().join("a.json")).unwrap(), b"{}");
    assert_eq!(std::fs::read(f.dir.path().join("b.json")).unwrap(), b"{}");
}

#[test]
fn source_same_length_mismatch_fails_real_second_read() {
    let f = Fixture::new();
    f.write("a.json", b"{}");
    let mut file = f.hold("a.json");
    let owner = ProjectGate::new();
    let cancel = CancellationToken::new();
    let life = Lifetime {
        owner: &owner,
        cancel: &cancel,
        expires: Instant::now() + Duration::from_secs(60),
    };
    assert!(file.compare_text("[]", &life).is_err());
    assert!(file.attempts.load(Ordering::Relaxed) > 0);
    assert!(inspect(&file.handle).unwrap() == file.admitted);
}

#[test]
fn source_cancellation_expiry_or_owner_retirement_no_publication() {
    let f = Fixture::new();
    f.write("a.json", b"{}");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let input = admitted(selection(&["a.json"]), vec![f.hold("a.json")]);
    let counts = attempts(&input);
    assert!(input.capture(&cancel).is_err());
    untouched(&counts);

    let mut input = admitted(selection(&["a.json"]), vec![f.hold("a.json")]);
    input.expires = Instant::now();
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    untouched(&counts);

    let mut input = admitted(selection(&["a.json"]), vec![f.hold("a.json")]);
    let owner = Arc::clone(&input.owner);
    input.between_passes = Some(Box::new(move || owner.revoke()));
    let counts = attempts(&input);
    assert!(input.capture(&CancellationToken::new()).is_err());
    assert_eq!(counts[0].load(Ordering::Relaxed), 2);

    let cancel = CancellationToken::new();
    let mut input = admitted(selection(&["a.json"]), vec![f.hold("a.json")]);
    let operation = cancel.clone();
    input.between_passes = Some(Box::new(move || operation.cancel()));
    let counts = attempts(&input);
    assert!(input.capture(&cancel).is_err());
    assert_eq!(counts[0].load(Ordering::Relaxed), 2);
}

#[test]
fn source_no_writeback_or_unselected_reads() {
    let f = Fixture::new();
    f.write("chosen.json", b"{ \"dirty\": true }\r\n");
    f.write("unselected.txt", b"synthetic other file");
    let other = f.hold("unselected.txt");
    let count = Arc::clone(&other.attempts);
    let expected_other = other.admitted;
    let input = admitted(selection(&["chosen.json"]), vec![f.hold("chosen.json")]);
    let expected = input.files[0].admitted;
    let output = input.capture(&CancellationToken::new()).unwrap();
    assert_eq!(
        output.entries().collect::<Vec<_>>(),
        [("chosen.json", "{ \"dirty\": true }\r\n", false)]
    );
    assert_eq!(count.load(Ordering::Relaxed), 0);
    assert!(inspect(&other.handle).unwrap() == expected_other);
    let held = f.hold("chosen.json");
    assert!(held.admitted == expected);
    assert_eq!(
        std::fs::read(f.dir.path().join("chosen.json")).unwrap(),
        b"{ \"dirty\": true }\r\n"
    );
    assert_eq!(
        std::fs::read(f.dir.path().join("unselected.txt")).unwrap(),
        b"synthetic other file"
    );
}
