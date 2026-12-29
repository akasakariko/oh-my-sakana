use super::*;

use cap_std::fs::Dir;
use oms_worktree::private_snapshot::{BlobId, CommitId, HostApprovedPack};
use sakanacode_core::{
    agent::{AgentState, UiKind},
    client::LlmClient,
    policy::Policy,
    project_config::MiddlewareActivation,
    session::store::SessionStore,
    swarm::SwarmRunOverrides,
};
use std::{
    cell::Cell,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

const BODY: &[u8] = b"fn ordinary_import() {}\r\n";
const NAME: &str = "only.rs";
const SIZE: (u16, u16) = (128, 28);

struct BareSource {
    owner: tempfile::TempDir,
    admin: PathBuf,
    commit: String,
    tree: String,
    blob: String,
}

struct FixturePack {
    id: String,
    index_id: String,
    data: PathBuf,
    index: PathBuf,
    data_bytes: usize,
    index_bytes: usize,
}

impl BareSource {
    fn new() -> Self {
        let owner = tempfile::tempdir().unwrap();
        let admin = owner.path().join("private.git");
        std::fs::create_dir(&admin).unwrap();
        let mut source = Self {
            owner,
            admin,
            commit: String::new(),
            tree: String::new(),
            blob: String::new(),
        };
        source.git(
            &[
                "init",
                "--bare",
                "--quiet",
                "--template=",
                "--object-format=sha1",
                ".",
            ],
            b"",
        );
        source.blob = source.git(&["hash-object", "-w", "--stdin"], BODY);
        let omitted = source.git(
            &["hash-object", "-w", "--stdin"],
            b"unselected ordinary text\n",
        );
        source.tree = source.git(
            &["mktree"],
            format!(
                "100644 blob {}\t{NAME}\n100644 blob {omitted}\tother.txt\n",
                source.blob
            )
            .as_bytes(),
        );
        source.commit = source.git(&["commit-tree", &source.tree], b"private bridge fixture\n");
        source
    }

    fn git(&self, args: &[&str], input: &[u8]) -> String {
        // Private fixture creation uses only named Git plumbing with sterile
        // configuration and no remote, hooks, repository under review or CLI input.
        let mut child = Command::new("git")
            .args(args)
            .current_dir(&self.admin)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/local/bin")
            .env("HOME", self.owner.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Synthetic Operator")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Synthetic Operator")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn pinned(&self) -> PrivateObjectSnapshot {
        self.pinned_at(&self.commit)
    }

    fn pinned_at(&self, commit: &str) -> PrivateObjectSnapshot {
        let admin = Dir::open_ambient_dir(&self.admin, cap_std::ambient_authority()).unwrap();
        PrivateObjectSnapshot::pin_host_owned_bare(admin, CommitId::parse(commit).unwrap()).unwrap()
    }

    fn loose_path(&self, oid: &str) -> PathBuf {
        self.admin.join("objects").join(&oid[..2]).join(&oid[2..])
    }

    fn non_delta_pack(&self) -> FixturePack {
        // Fixed Git plumbing packages only this synthetic parentless commit.
        // This test producer names one pair; OMS never enumerates a pack store.
        let id = self.git(
            &[
                "pack-objects",
                "--revs",
                "--index-version=2",
                "--window=0",
                "--no-reuse-delta",
                "--no-reuse-object",
                "objects/pack/pack",
            ],
            format!("{}\n", self.commit).as_bytes(),
        );
        assert!(id.len() == 40 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let data = self.admin.join(format!("objects/pack/pack-{id}.pack"));
        let index = self.admin.join(format!("objects/pack/pack-{id}.idx"));
        let raw_index = std::fs::read(&index).unwrap();
        let index_id = raw_index[raw_index.len() - 20..]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let data_bytes = std::fs::metadata(&data).unwrap().len() as usize;
        // No possible loose fallback for any of the three approved-path
        // objects; the unselected blob is not touched.
        for oid in [&self.commit, &self.tree, &self.blob] {
            std::fs::remove_file(self.loose_path(oid)).unwrap();
        }
        FixturePack {
            id,
            index_id,
            data,
            index,
            data_bytes,
            index_bytes: raw_index.len(),
        }
    }

    fn pinned_pack(&self, pack: &FixturePack) -> PrivateObjectSnapshot {
        let admin = Dir::open_ambient_dir(&self.admin, cap_std::ambient_authority()).unwrap();
        // Stand in for the separate operator decision from this host-owned
        // fixture; the source consent below still gates the actual handoff.
        let approved = HostApprovedPack::after_explicit_host_approval(
            &pack.id,
            &pack.index_id,
            pack.data_bytes,
            pack.index_bytes,
        )
        .unwrap();
        PrivateObjectSnapshot::pin_host_owned_pack(
            admin,
            CommitId::parse(&self.commit).unwrap(),
            approved,
        )
        .unwrap()
    }

    fn selected(&self) -> Vec<SelectedFile> {
        vec![SelectedFile::new(NAME, BlobId::parse(&self.blob).unwrap()).unwrap()]
    }
}

fn agent(cwd: &Path) -> AgentState {
    AgentState::new(LlmClient::new_null(), cwd)
        .with_policy(Policy::workspace_write([cwd.to_owned()]))
        .with_ui_kind(&UiKind::Cli)
        .with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            ..Default::default()
        })
        .with_session_store(Arc::new(SessionStore::in_memory()))
}

fn approved_scratch(host: &mut SwarmHostIntake, convo: &Conversation) -> (SwarmHandle, String) {
    let offer = host.prepare_scratch(convo).unwrap();
    let code = offer.code().to_owned();
    let handle = host
        .confirm_scratch(
            offer,
            &code,
            convo,
            "inert private transfer fixture".into(),
            SwarmRunOverrides::default(),
        )
        .unwrap();
    (handle, code)
}

fn confirmed(code: String) -> Decision {
    Decision::Confirmed {
        code,
        geometry: SIZE,
        expires: Instant::now() + Duration::from_secs(30),
    }
}

#[tokio::test]
async fn private_source_bridge_imports_only_approved_commit_into_held_destination() {
    assert_only_approved_commit_into_held_destination(false).await;
}

#[tokio::test]
async fn private_source_bridge_imports_only_approved_packed_commit_into_held_destination() {
    assert_only_approved_commit_into_held_destination(true).await;
}

async fn assert_only_approved_commit_into_held_destination(packed: bool) {
    let fixture = BareSource::new();
    let pack = packed.then(|| fixture.non_delta_pack());
    let pin = || match &pack {
        Some(pair) => fixture.pinned_pack(pair),
        None => fixture.pinned(),
    };
    let ordinary = tempfile::tempdir().unwrap();
    let sibling = tempfile::tempdir().unwrap();
    let local_file = ordinary.path().join(NAME);
    let sibling_file = sibling.path().join(NAME);
    std::fs::write(&local_file, b"unchanged ordinary session\n").unwrap();
    std::fs::write(&sibling_file, b"unchanged sibling\n").unwrap();
    let original_files = match &pack {
        Some(pair) => vec![pair.data.clone(), pair.index.clone()],
        None => vec![fixture.loose_path(&fixture.blob)],
    };
    let originals: Vec<_> = original_files
        .into_iter()
        .map(|path| {
            let contents = std::fs::read(&path).unwrap();
            (path, contents)
        })
        .collect();
    let mut convo = Conversation::spawn_unchecked(agent(ordinary.path()));
    let mut host = SwarmHostIntake::default();
    let (mut run, scratch_code) = approved_scratch(&mut host, &convo);
    let read_policy =
        Policy::read_only([fixture.owner.path().join("virtual-read-scope").join(NAME)]);
    let allow = |name: &str| {
        read_policy.check_read(&fixture.owner.path().join("virtual-read-scope").join(name))
    };
    let prepared =
        PendingPrivateSource::prepare(&mut host, &run, &convo, pin(), fixture.selected(), &allow)
            .unwrap();
    let expected_dest = prepared.offer.destination().to_owned();
    let code = prepared.offer.code().to_owned();
    assert_ne!(code, scratch_code, "separate operator consent");
    let rendered: String = swarm_consent::layout(&prepared.offer, SIZE, "")
        .unwrap()
        .into_iter()
        .map(|line| {
            line.spans
                .into_iter()
                .map(|span| span.content.into_owned())
                .collect::<String>()
                + "\n"
        })
        .collect();
    for expected in [
        &*fixture.commit,
        &*fixture.blob,
        NAME,
        &*expected_dest,
        "Current private revision: 0",
        "read-only import",
    ] {
        assert!(
            rendered.contains(expected),
            "{expected} absent from exact approval"
        );
    }
    assert!(!rendered.contains("other.txt"));
    assert!(swarm_consent::layout(&prepared.offer, (32, 10), "").is_none());
    let restored = super::super::terminal::test_restore_approval_screen(&mut Vec::new(), true);
    let receipt = prepared
        .finish(
            LiveSourceSession {
                host: &host,
                handle: &run,
                convo: &convo,
            },
            confirmed(code),
            restored,
            Some(SIZE),
            false,
        )
        .unwrap();
    assert_eq!(receipt.destination(), expected_dest);
    assert_eq!(receipt.commit(), fixture.commit);
    assert_eq!(receipt.revision(), 1);
    assert_eq!(
        receipt.file_count(),
        1,
        "only selected byte row is verified in SQL"
    );
    assert!(PendingPrivateSource::prepare(
        &mut host,
        &run,
        &convo,
        pin(),
        fixture.selected(),
        &allow
    )
    .is_err());
    assert_eq!(
        std::fs::read(&local_file).unwrap(),
        b"unchanged ordinary session\n"
    );
    assert_eq!(
        std::fs::read(&sibling_file).unwrap(),
        b"unchanged sibling\n"
    );
    for (path, contents) in originals {
        assert_eq!(std::fs::read(path).unwrap(), contents);
    }
    run.revoke(Duration::from_secs(2)).await.unwrap();
    convo.shutdown().await;
}

#[tokio::test]
async fn private_source_bridge_rejects_unchanged_code_on_invalid_handoff_and_other_owner() {
    let fixture = BareSource::new();
    let ordinary = tempfile::tempdir().unwrap();
    let mut convo = Conversation::spawn_unchecked(agent(ordinary.path()));
    let mut host = SwarmHostIntake::default();
    let (mut a, scratch_code) = approved_scratch(&mut host, &convo);
    let (mut b, _) = approved_scratch(&mut host, &convo);
    let visits = Cell::new(0);
    let allow = |name: &str| {
        visits.set(visits.get() + 1);
        name == NAME
    };
    for (use_other, returned, invalidated, use_scratch_code) in [
        (true, true, false, false),
        (false, false, false, false),
        (false, true, true, false),
        (false, true, false, true),
    ] {
        let prepared = PendingPrivateSource::prepare(
            &mut host,
            &a,
            &convo,
            fixture.pinned(),
            fixture.selected(),
            &allow,
        )
        .unwrap();
        let code = if use_scratch_code {
            scratch_code.clone()
        } else {
            prepared.offer.code().to_owned()
        };
        let restored = if returned {
            super::super::terminal::test_restore_approval_screen(&mut Vec::new(), false)
        } else {
            Err(io::ErrorKind::BrokenPipe.into())
        };
        let before = visits.get();
        assert!(prepared
            .finish(
                LiveSourceSession {
                    host: &host,
                    handle: if use_other { &b } else { &a },
                    convo: &convo
                },
                confirmed(code),
                restored,
                Some(SIZE),
                invalidated
            )
            .is_err());
        assert_eq!(
            visits.get(),
            before,
            "deny before private object admission or read"
        );
    }
    let prepared = PendingPrivateSource::prepare(
        &mut host,
        &a,
        &convo,
        fixture.pinned(),
        fixture.selected(),
        &allow,
    )
    .unwrap();
    let replacement = PendingPrivateSource::prepare(
        &mut host,
        &a,
        &convo,
        fixture.pinned(),
        fixture.selected(),
        &allow,
    )
    .unwrap();
    let stale_code = prepared.offer.code().to_owned();
    assert!(prepared
        .finish(
            LiveSourceSession {
                host: &host,
                handle: &a,
                convo: &convo
            },
            confirmed(stale_code),
            super::super::terminal::test_restore_approval_screen(&mut Vec::new(), false),
            Some(SIZE),
            false
        )
        .is_err());
    b.stop();
    a.stop();
    let code = replacement.offer.code().to_owned();
    assert!(replacement
        .finish(
            LiveSourceSession {
                host: &host,
                handle: &a,
                convo: &convo
            },
            confirmed(code),
            super::super::terminal::test_restore_approval_screen(&mut Vec::new(), false),
            Some(SIZE),
            false
        )
        .is_err());
    a.reap().await.unwrap();
    b.reap().await.unwrap();
    convo.shutdown().await;
}

#[tokio::test]
async fn private_source_bridge_policy_revocation_and_same_session_rebind_are_denied() {
    let fixture = BareSource::new();
    let ordinary = tempfile::tempdir().unwrap();
    let mut convo = Conversation::spawn_unchecked(agent(ordinary.path()));
    let id = convo.session_id().to_owned();
    let mut host = SwarmHostIntake::default();
    let (mut run, _) = approved_scratch(&mut host, &convo);
    let allowed = Cell::new(true);
    let allow = |name: &str| name == NAME && allowed.get();
    let offer = PendingPrivateSource::prepare(
        &mut host,
        &run,
        &convo,
        fixture.pinned(),
        fixture.selected(),
        &allow,
    )
    .unwrap();
    allowed.set(false);
    let code = offer.offer.code().to_owned();
    assert!(offer
        .finish(
            LiveSourceSession {
                host: &host,
                handle: &run,
                convo: &convo
            },
            confirmed(code),
            super::super::terminal::test_restore_approval_screen(&mut Vec::new(), false),
            Some(SIZE),
            false
        )
        .is_err());
    allowed.set(true);
    let offer = PendingPrivateSource::prepare(
        &mut host,
        &run,
        &convo,
        fixture.pinned(),
        fixture.selected(),
        &allow,
    )
    .unwrap();
    convo.rebind_agent(agent(ordinary.path())).await.unwrap();
    assert_eq!(convo.session_id(), id);
    let code = offer.offer.code().to_owned();
    assert!(offer
        .finish(
            LiveSourceSession {
                host: &host,
                handle: &run,
                convo: &convo
            },
            confirmed(code),
            super::super::terminal::test_restore_approval_screen(&mut Vec::new(), true),
            Some(SIZE),
            false
        )
        .is_err());
    run.revoke(Duration::from_secs(2)).await.unwrap();
    convo.shutdown().await;
}

#[tokio::test]
async fn private_source_bridge_core_rechecks_bytes_and_membership_before_any_import() {
    let fixture = BareSource::new();
    let ordinary = tempfile::tempdir().unwrap();
    let mut convo = Conversation::spawn_unchecked(agent(ordinary.path()));
    let mut host = SwarmHostIntake::default();
    let (mut run, _) = approved_scratch(&mut host, &convo);
    let allowed = |name: &str| name == NAME;
    let sibling_bytes = b"unselected ordinary text\n";
    let sibling_blob = fixture.git(&["hash-object", "--stdin"], sibling_bytes);
    assert_ne!(fixture.blob, sibling_blob);
    let tree = fixture.git(&["rev-parse", &format!("{}^{{tree}}", fixture.commit)], b"");
    let other_commit = fixture.git(
        &["commit-tree", &tree],
        b"another ordinary fixture commit\n",
    );
    assert_ne!(fixture.commit, other_commit);

    // Both byte buffers are real harmless blobs from the private fixture.
    // An exact ID/byte match alone still will not prove the sibling lives at
    // the approved *name*. Also require the actual committed path witness.
    for (approved_oid, body, captured_commit, omit_path_tree, diagnostic) in [
        (
            fixture.blob.as_str(),
            sibling_bytes.as_slice(),
            fixture.commit.as_str(),
            false,
            "bytes do not match",
        ),
        (
            sibling_blob.as_str(),
            sibling_bytes.as_slice(),
            fixture.commit.as_str(),
            false,
            "not this regular blob",
        ),
        (
            fixture.blob.as_str(),
            BODY,
            fixture.commit.as_str(),
            true,
            "exceeds object limits",
        ),
        (
            fixture.blob.as_str(),
            BODY,
            other_commit.as_str(),
            false,
            "commit body does not match",
        ),
    ] {
        let selection = PrivateSourceSelection::from_host_manifest(
            fixture.commit.clone(),
            vec![(NAME.to_owned(), approved_oid.to_owned())],
        )
        .unwrap();
        let offer = host
            .prepare_private_source_import(&run, &convo, selection)
            .unwrap();
        assert_eq!(
            offer.revision(),
            0,
            "previous refusal did not change the broker"
        );
        let code = offer.code().to_owned();
        let permit = host
            .confirm_private_source_import(
                &run,
                &convo,
                offer,
                &code,
                std::time::Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
        let snapshot = fixture.pinned_at(captured_commit);
        let consent = snapshot
            .approve_host_selection(snapshot.commit(), fixture.selected(), &allowed)
            .unwrap();
        let capture = snapshot.capture(consent, &allowed).unwrap();
        let failure = snapshot
            .handoff(capture, &allowed, |genuine| {
                let (commit_body, path_trees) = genuine.membership_objects();
                let mut path_trees: Vec<_> = path_trees.collect();
                if omit_path_tree {
                    path_trees.clear();
                }
                host.accept_verified_private_source(
                    &run,
                    &convo,
                    permit,
                    &fixture.commit,
                    &[(NAME, approved_oid, body)],
                    CommittedGitObjects {
                        commit_body,
                        path_trees: &path_trees,
                    },
                )
            })
            .unwrap();
        match failure {
            Err(error) => assert!(error.to_string().contains(diagnostic), "{error:#}"),
            Ok(_) => panic!("unproved source transferred"),
        }
    }

    let next = PendingPrivateSource::prepare(
        &mut host,
        &run,
        &convo,
        fixture.pinned(),
        fixture.selected(),
        &allowed,
    )
    .unwrap();
    assert_eq!(next.offer.revision(), 0, "all mismatches are atomic no-ops");
    let code = next.offer.code().to_owned();
    let accepted = next
        .finish(
            LiveSourceSession {
                host: &host,
                handle: &run,
                convo: &convo,
            },
            confirmed(code),
            super::super::terminal::test_restore_approval_screen(&mut Vec::new(), true),
            Some(SIZE),
            false,
        )
        .unwrap();
    assert_eq!((accepted.file_count(), accepted.revision()), (1, 1));
    run.revoke(Duration::from_secs(2)).await.unwrap();
    convo.shutdown().await;
}
