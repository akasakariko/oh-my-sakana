//! Real, independent bare-Git fixtures only. No user checkout, external
//! configuration, network, model, or execution of imported source.
#![cfg(unix)]

use cap_std::fs::Dir;
use oms_worktree::private_snapshot::{
    BlobId, CommitId, HostApprovedPack, PrivateObjectSnapshot, SelectedFile,
};
use sakanacode_core::policy::{Policy, ReadMode, WriteMode};
use std::{
    cell::Cell,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

struct BareRepo {
    home: tempfile::TempDir,
    root: std::path::PathBuf,
}

impl BareRepo {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("private.git");
        std::fs::create_dir(&root).unwrap();
        let repo = Self { home, root };
        repo.git(
            &[
                "init",
                "--quiet",
                "--bare",
                "--template=",
                "--object-format=sha1",
                ".",
            ],
            b"",
        );
        repo
    }

    fn git(&self, args: &[&str], input: &[u8]) -> String {
        // Only the fixture producer executes Git, with fixed plumbing and
        // no ambient settings. The reader never invokes any process.
        let mut child = Command::new("git")
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/local/bin")
            .env("HOME", self.home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Private Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Private Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("standard Git for building the isolated fixture");
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn blob(&self, content: &[u8]) -> String {
        self.git(&["hash-object", "-w", "--stdin"], content)
    }

    fn tree(&self, entries: &[(&str, &str, &str, &str)]) -> String {
        let input: String = entries
            .iter()
            .map(|(mode, kind, oid, name)| format!("{mode} {kind} {oid}\t{name}\n"))
            .collect();
        self.git(&["mktree"], input.as_bytes())
    }

    fn commit(&self, tree: &str) -> String {
        self.git(&["commit-tree", tree], b"ordinary private fixture\n")
    }

    fn pin(&self, pin: &str) -> anyhow::Result<PrivateObjectSnapshot> {
        let dir = Dir::open_ambient_dir(&self.root, cap_std::ambient_authority())?;
        PrivateObjectSnapshot::pin_host_owned_bare(dir, CommitId::parse(pin)?)
    }

    fn pack(&self, objects: &[(&str, &str)], window: usize) -> FixturePack {
        let entries: String = objects
            .iter()
            .map(|(oid, name)| format!("{oid} {name}\n"))
            .collect();
        let window = format!("--window={window}");
        let id = self.git(
            &[
                "pack-objects",
                "--index-version=2",
                "--no-reuse-delta",
                "--no-reuse-object",
                &window,
                "--depth=10",
                "objects/pack/pack",
            ],
            entries.as_bytes(),
        );
        assert_eq!(id.len(), 40);
        let data = format!("objects/pack/pack-{id}.pack");
        let index = format!("objects/pack/pack-{id}.idx");
        let idx = std::fs::read(self.root.join(&index)).unwrap();
        let index_id = idx[idx.len() - 20..]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        FixturePack {
            id,
            index_id,
            index,
            index_bytes: idx.len(),
            data_bytes: std::fs::metadata(self.root.join(data)).unwrap().len() as usize,
        }
    }

    fn pin_pack(
        &self,
        commit: CommitId,
        approval: HostApprovedPack,
    ) -> anyhow::Result<PrivateObjectSnapshot> {
        let dir = Dir::open_ambient_dir(&self.root, cap_std::ambient_authority())?;
        PrivateObjectSnapshot::pin_host_owned_pack(dir, commit, approval)
    }

    fn remove_loose(&self, oid: &str) {
        std::fs::remove_file(self.root.join("objects").join(&oid[..2]).join(&oid[2..])).unwrap();
    }
}

struct FixturePack {
    id: String,
    index_id: String,
    index: String,
    index_bytes: usize,
    data_bytes: usize,
}

impl FixturePack {
    fn approval(&self) -> HostApprovedPack {
        HostApprovedPack::after_explicit_host_approval(
            &self.id,
            &self.index_id,
            self.data_bytes,
            self.index_bytes,
        )
        .unwrap()
    }
}

fn selected(name: &str, oid: &str) -> SelectedFile {
    SelectedFile::new(name, BlobId::parse(oid).unwrap()).unwrap()
}

fn readable(root: &Path, name: &str, policy: &Policy) -> bool {
    policy.check_read(&root.join(name))
}

#[test]
fn private_source_snapshot_reads_exact_approved_commit_not_ref_or_repository_config() {
    let repo = BareRepo::new();
    let expected = b"fn private_example() {}\n";
    let first_file = repo.blob(expected);
    let doc = repo.blob("private note: 日本語\n".as_bytes());
    let ignored = repo.blob(b"unselected ordinary data\n");
    let code_tree = repo.tree(&[("100644", "blob", &first_file, "example.rs")]);
    let root = repo.tree(&[
        ("100644", "blob", &doc, "note.md"),
        ("100644", "blob", &ignored, "unselected.txt"),
        ("040000", "tree", &code_tree, "src"),
    ]);
    let original = repo.commit(&root);
    let new_file = repo.blob(b"fn later_example() {}\n");
    let latest_tree = repo.tree(&[("100644", "blob", &new_file, "example.rs")]);
    let latest = repo.commit(&repo.tree(&[("040000", "tree", &latest_tree, "src")]));
    repo.git(&["update-ref", "refs/heads/private-fixture", &latest], b"");
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/private-fixture"], b"");
    // A real configuration parse would no longer succeed. The source gate
    // consumes only anchored Git object bytes and the declared full IDs.
    std::fs::write(repo.root.join("config"), b"[unclosed fixture header\n").unwrap();

    let pinned = CommitId::parse(&original).unwrap();
    let snapshot = repo.pin(&original).unwrap();
    let policy = Policy::new(
        ReadMode::Workspace,
        WriteMode::Denied,
        [repo.root.join("src"), repo.root.join("note.md")],
    );
    let scope = |name: &str| readable(&repo.root, name, &policy);
    assert!(!scope("unselected.txt"));
    let approved = snapshot
        .approve_host_selection(
            pinned,
            vec![
                selected("src/example.rs", &first_file),
                selected("note.md", &doc),
            ],
            &scope,
        )
        .unwrap();
    let captured = snapshot.capture(approved, &scope).unwrap();
    snapshot
        .handoff(captured, &scope, |source| {
            assert_eq!(source.commit(), pinned);
            let files: Vec<_> = source.files().collect();
            assert_eq!(
                files,
                vec![
                    (
                        "src/example.rs",
                        BlobId::parse(&first_file).unwrap(),
                        expected.as_slice()
                    ),
                    (
                        "note.md",
                        BlobId::parse(&doc).unwrap(),
                        "private note: 日本語\n".as_bytes()
                    ),
                ],
            );
        })
        .unwrap();
    assert_eq!(
        std::fs::read(repo.root.join("HEAD")).unwrap(),
        b"ref: refs/heads/private-fixture\n"
    );
}

#[test]
fn private_source_snapshot_rechecks_scope_anchor_epoch_and_revocation() {
    let repo = BareRepo::new();
    let blob = repo.blob(b"ordinary synthetic text");
    let commit = repo.commit(&repo.tree(&[("100644", "blob", &blob, "memo.txt")]));
    let version = CommitId::parse(&commit).unwrap();
    let first = repo.pin(&commit).unwrap();
    let second = repo.pin(&commit).unwrap();
    let allowed = Policy::new(
        ReadMode::Workspace,
        WriteMode::Denied,
        [repo.root.join("memo.txt")],
    );
    let denied = Policy::strict();
    let allow = |name: &str| readable(&repo.root, name, &allowed);
    let deny = |name: &str| readable(&repo.root, name, &denied);
    let approve = || {
        first
            .approve_host_selection(version, vec![selected("memo.txt", &blob)], &allow)
            .unwrap()
    };

    assert!(second.capture(approve(), &allow).is_err());
    assert!(first
        .approve_host_selection(version, vec![selected("memo.txt", &blob)], &deny)
        .is_err());
    assert!(first.capture(approve(), &deny).is_err());

    let awaiting = first.capture(approve(), &allow).unwrap();
    assert!(first
        .handoff(awaiting, &deny, |_| panic!(
            "changed policy must not deliver bytes"
        ))
        .is_err());

    let awaiting = first.capture(approve(), &allow).unwrap();
    let replacement = approve();
    assert!(first
        .handoff(awaiting, &allow, |_| panic!(
            "superseded consent must not deliver"
        ))
        .is_err());
    let awaiting = first.capture(replacement, &allow).unwrap();
    first.revoke().unwrap();
    assert!(first
        .handoff(awaiting, &allow, |_| panic!(
            "retired source must not deliver"
        ))
        .is_err());
    assert!(first
        .approve_host_selection(version, vec![selected("memo.txt", &blob)], &allow)
        .is_err());
}

#[test]
fn private_source_snapshot_denies_versions_nonregular_binary_and_overlimit_blobs() {
    let repo = BareRepo::new();
    let chosen = repo.blob(b"chosen source");
    let alternate = repo.blob(b"other source");
    let link = repo.blob(b"chosen.txt");
    let binary = repo.blob(&[0xff, 0xff]);
    let too_big = repo.blob(&vec![b'a'; 16 * 1024 + 1]);
    let commit_id = repo.commit(&repo.tree(&[
        ("100644", "blob", &chosen, "chosen.txt"),
        ("100644", "blob", &alternate, "other.txt"),
        ("100755", "blob", &chosen, "executable.rs"),
        ("120000", "blob", &link, "link.txt"),
        ("100644", "blob", &binary, "binary.txt"),
        ("100644", "blob", &too_big, "big.txt"),
    ]));
    let commit = CommitId::parse(&commit_id).unwrap();
    let snapshot = repo.pin(&commit_id).unwrap();
    let policy = Policy::read_only([repo.root.clone()]);
    let allow = |name: &str| readable(&repo.root, name, &policy);
    for (name, oid) in [
        ("chosen.txt", alternate.as_str()),
        ("executable.rs", chosen.as_str()),
        ("link.txt", link.as_str()),
        ("binary.txt", binary.as_str()),
        ("big.txt", too_big.as_str()),
    ] {
        let approval = snapshot
            .approve_host_selection(commit, vec![selected(name, oid)], &allow)
            .unwrap();
        assert!(snapshot.capture(approval, &allow).is_err(), "{name}");
    }
    let approval = snapshot
        .approve_host_selection(
            commit,
            vec![
                selected("chosen.txt", &chosen),
                selected("big.txt", &too_big),
            ],
            &allow,
        )
        .unwrap();
    assert!(
        snapshot.capture(approval, &allow).is_err(),
        "no partial capsule"
    );
    assert!(snapshot
        .approve_host_selection(
            CommitId::parse(&chosen).unwrap(),
            vec![selected("chosen.txt", &chosen)],
            &allow,
        )
        .is_err());
    assert!(snapshot
        .approve_host_selection(
            commit,
            (0..5)
                .map(|idx| selected(&format!("too-many-{idx}.txt"), &chosen))
                .collect(),
            &allow,
        )
        .is_err());
}

#[test]
fn private_source_snapshot_refuses_nonlocal_layout_and_mid_read_revocation() {
    let repo = BareRepo::new();
    let blob = repo.blob(b"ordinary handoff data");
    let oid = repo.commit(&repo.tree(&[("100644", "blob", &blob, "source.txt")]));
    let version = CommitId::parse(&oid).unwrap();
    for marker in ["commondir", "objects/info/alternates"] {
        let path = repo.root.join(marker);
        std::fs::write(&path, b"unopened fixture path\n").unwrap();
        assert!(repo.pin(&oid).is_err(), "{marker}");
        std::fs::remove_file(path).unwrap();
    }
    let snapshot = repo.pin(&oid).unwrap();
    for name in [".hidden.txt", "a.sh", "a\\b.txt", "a//b.txt", "a/../b.txt"] {
        assert!(
            SelectedFile::new(name, BlobId::parse(&blob).unwrap()).is_err(),
            "{name}"
        );
    }
    let policy = Policy::read_only([repo.root.clone()]);
    let allow = |name: &str| readable(&repo.root, name, &policy);
    let approved = snapshot
        .approve_host_selection(version, vec![selected("source.txt", &blob)], &allow)
        .unwrap();
    let visits = Cell::new(0);
    assert!(
        snapshot
            .capture(approved, &|name| {
                let next = visits.get() + 1;
                visits.set(next);
                if next == 2 {
                    snapshot.revoke().unwrap();
                }
                allow(name)
            })
            .is_err(),
        "revoke before the next bounded read"
    );
    assert_eq!(visits.get(), 2);
}

#[test]
fn private_source_snapshot_reads_only_one_approved_non_delta_pair() {
    let repo = BareRepo::new();
    let bytes = "Only a synthetic note 日本語\n".as_bytes();
    let blob = repo.blob(bytes);
    let inner = repo.tree(&[("100644", "blob", &blob, "memo.md")]);
    let tree = repo.tree(&[("040000", "tree", &inner, "notes")]);
    let commit = repo.commit(&tree);
    let pair = repo.pack(
        &[
            (&commit, ""),
            (&tree, ""),
            (&inner, ""),
            (&blob, "notes/memo.md"),
        ],
        0,
    );

    // A second real ordinary pair and its loose objects do not become
    // available through the first approved pair.
    let other_blob = repo.blob(b"unselected ordinary fixture from another pair");
    let other_tree = repo.tree(&[("100644", "blob", &other_blob, "other.txt")]);
    let other_commit = repo.commit(&other_tree);
    let other_pair = repo.pack(
        &[
            (&other_commit, ""),
            (&other_tree, ""),
            (&other_blob, "other.txt"),
        ],
        0,
    );
    for oid in [&commit, &tree, &inner, &blob] {
        repo.remove_loose(oid);
    }
    // No use of config/refs while capturing; all Git commands are done.
    std::fs::write(repo.root.join("config"), b"[unclosed fixture header\n").unwrap();
    let pin = CommitId::parse(&commit).unwrap();
    let packed = repo.pin_pack(pin, pair.approval()).unwrap();
    let allow = |name: &str| name == "notes/memo.md";
    let approve = || {
        packed
            .approve_host_selection(pin, vec![selected("notes/memo.md", &blob)], &allow)
            .unwrap()
    };
    let captured = packed.capture(approve(), &allow).unwrap();
    packed
        .handoff(captured, &allow, |source| {
            assert_eq!(source.commit(), pin);
            assert_eq!(
                source.files().collect::<Vec<_>>(),
                vec![("notes/memo.md", BlobId::parse(&blob).unwrap(), bytes)]
            );
        })
        .unwrap();

    let loose = repo.pin(&commit).unwrap();
    let grant = loose
        .approve_host_selection(pin, vec![selected("notes/memo.md", &blob)], &allow)
        .unwrap();
    assert!(loose.capture(grant, &allow).is_err());

    let other = CommitId::parse(&other_commit).unwrap();
    let scoped = repo.pin_pack(other, pair.approval()).unwrap();
    let other_allowed = |name: &str| name == "other.txt";
    let grant = scoped
        .approve_host_selection(
            other,
            vec![selected("other.txt", &other_blob)],
            &other_allowed,
        )
        .unwrap();
    assert!(scoped.capture(grant, &other_allowed).is_err());

    let wrong_index = HostApprovedPack::after_explicit_host_approval(
        &pair.id,
        &other_pair.index_id,
        pair.data_bytes,
        pair.index_bytes,
    )
    .unwrap();
    let mismatched = repo.pin_pack(pin, wrong_index).unwrap();
    let grant = mismatched
        .approve_host_selection(pin, vec![selected("notes/memo.md", &blob)], &allow)
        .unwrap();
    let error = mismatched.capture(grant, &allow).err().unwrap();
    assert!(error.to_string().contains("checksum differs from approval"));

    let waiting = packed.capture(approve(), &allow).unwrap();
    packed.revoke().unwrap();
    assert!(packed
        .handoff(waiting, &allow, |_| panic!(
            "revoked pair must not hand off text"
        ))
        .is_err());
}

#[test]
fn private_source_snapshot_refuses_an_ordinary_delta_packed_blob() {
    let repo = BareRepo::new();
    // Two very similar ordinary text versions produce one real Git delta.
    let source: String = (0..180)
        .map(|i| {
            format!(
                "ordinary fixture line {i:04}: demo value {:08x}\n",
                i * 2591
            )
        })
        .collect();
    let updated = source.replace("line 0032", "line 0032 edited");
    let first = repo.blob(source.as_bytes());
    let second = repo.blob(updated.as_bytes());
    let tree = repo.tree(&[
        ("100644", "blob", &first, "original.txt"),
        ("100644", "blob", &second, "edited.txt"),
    ]);
    let commit = repo.commit(&tree);
    let pair = repo.pack(
        &[
            (&commit, ""),
            (&tree, ""),
            (&first, "memo.txt"),
            (&second, "memo.txt"),
        ],
        10,
    );
    // Verify we actually built the intended ordinary delta representation,
    // rather than asserting a rejection against an arbitrary variant.
    let listing = repo.git(&["verify-pack", "-v", &pair.index], b"");
    let delta = listing
        .lines()
        .find_map(|line| {
            let f: Vec<_> = line.split_whitespace().collect();
            (f.len() == 7 && f[1] == "blob" && (f[0] == first || f[0] == second)).then(|| f[0])
        })
        .expect("fixture Git pack must contain a genuine delta blob");
    let file = if delta == first {
        "original.txt"
    } else {
        "edited.txt"
    };
    let pin = CommitId::parse(&commit).unwrap();
    let packed = repo.pin_pack(pin, pair.approval()).unwrap();
    let allow = |name: &str| name == file;
    let grant = packed
        .approve_host_selection(pin, vec![selected(file, delta)], &allow)
        .unwrap();
    // The same blob is available loose, but the named-pack route must not
    // bypass its unsupported representation by using a different source.
    let error = packed.capture(grant, &allow).err().unwrap();
    assert!(error
        .to_string()
        .contains("Delta-packed private source is unsupported"));
}
