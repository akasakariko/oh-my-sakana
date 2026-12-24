//! Test-built first-adoption preparation only. The receipt namespace parent
//! must have been selected by the caller's config planner, the install key
//! must already exist, and the supplied expected artifact identity must come
//! from independent release verification. This function supplies none of that
//! provenance. Nothing here publishes/refers to a new active OMS version.

use super::*;
use crate::update::member_identity::MemberIdentity;
use std::io::Seek;

/// Absence must be specifically authorized, never inferred from a lost file.
enum Start<'a> {
    InitialAbsence,
    Legacy(&'a Snapshot),
    Held(&'a Snapshot, &'a crate::update::LocatedUpdate),
}

struct Artifact<'a> {
    version: &'a Version,
    channel: Channel,
    member: MemberIdentity,
}

/// A preparation report, not permission for a later writer to commit.
#[derive(Debug)]
struct Prepared {
    generation: String,
    next: FileId,
}

#[path = "unix_first_commit.rs"]
mod commit;

fn check_request(req: &Request<'_>, artifact: &Artifact<'_>) -> Result<()> {
    ensure!(
        req.version == artifact.version
            && req.channel == artifact.channel
            && req.channel.accepts(req.version)
            && req.version.build.is_empty()
            && req.version.to_string().len() <= 256,
        "unsupported or different requested release"
    );
    Ok(())
}

// Acquire on the same pinned open-file-description. HeldLock explicitly
// unlocks at transaction end even if a fork temporarily retains a duplicate.
fn lock_incumbent(original: &Observed) -> Result<HeldLock> {
    let file = original.handle.try_clone()?;
    file.try_lock().context("old OMS is locked")?;
    Ok(HeldLock(file))
}

fn require_incumbent(
    snapshot: &Snapshot,
    target: &crate::update::LocatedUpdate,
    now: &Observed,
) -> Result<()> {
    ensure!(
        target.managed.is_none()
            && snapshot.configured.is_none()
            && Observed::same(snapshot.observed.as_ref(), Some(now))
            && owned_std(&now.handle.metadata()?),
        "incumbent changed"
    );
    snapshot.require_legacy_guard(Some(&target.file))
}

pub(in crate::update) fn adopt_held(
    install: &Dir,
    parent: &Dir,
    incumbent: HeldIncumbent<'_>,
    stage: &Dir,
    version: &Version,
    member: &crate::update::member_identity::MemberIdentity,
    validate_namespace: impl Fn() -> Result<()>,
) -> Result<Published> {
    let HeldIncumbent { snapshot, target } = incumbent;
    let req = Request {
        version,
        channel: Channel::Stable,
        fresh_stage: stage,
    };
    let artifact = Artifact {
        version,
        channel: Channel::Stable,
        member: member.clone(),
    };
    validate_namespace()?;
    prepare(
        install,
        parent,
        Start::Held(snapshot, target),
        &req,
        &artifact,
    )?;
    commit::commit_held(
        install,
        parent,
        &req,
        &artifact,
        Some((snapshot, target)),
        validate_namespace,
        |_| Ok(()),
    )
}

fn prepare(
    install: &Dir,
    namespace_parent: &Dir,
    start: Start<'_>,
    req: &Request<'_>,
    artifact: &Artifact<'_>,
) -> Result<Prepared> {
    validate_parent(install)?;
    validate_private(namespace_parent)?;
    validate_private(req.fresh_stage)?;
    check_request(req, artifact)?;
    let old = Observed::open(install)?;
    let _incumbent_lock = match (&start, &old) {
        (Start::InitialAbsence, None) => None,
        (Start::Legacy(s), Some(o)) => {
            ensure!(
                s.configured.is_none()
                    && Observed::same(s.observed.as_ref(), old.as_ref())
                    && owned_std(&o.handle.metadata()?),
                "old observation changed"
            );
            // Existing updater/installer compatibility lock before install lock.
            Some(lock_incumbent(o)?)
        }
        (Start::Held(s, target), Some(o)) => {
            require_incumbent(s, target, o)?;
            None
        }
        _ => anyhow::bail!("original presence changed"),
    };
    let state = private_child(install, STATE, false)?.context("missing existing state")?;
    let _writer = pin_existing_writer(&state)?;
    ensure!(
        Observed::same(old.as_ref(), Observed::open(install)?.as_ref()),
        "old OMS changed"
    );
    // In particular no A/B, reserved intent, or ambiguous old-format leaves.
    for item in state.entries()? {
        let name = item?.file_name();
        ensure!(
            matches!(name.to_str(), Some(LOCK | INSTALL_KEY)),
            "preparation already exists or is unconfirmed"
        );
    }
    let key = read_install_key(install, &state, false)?.context("missing install identity")?;
    let receipts =
        private_child(namespace_parent, &key, false)?.context("missing config namespace")?;
    ensure!(
        receipts.entries()?.next().is_none(),
        "config namespace is not unused"
    );
    let dirs = [
        install,
        &state,
        namespace_parent,
        &receipts,
        req.fresh_stage,
    ];
    let mut identities = Vec::new();
    for dir in dirs {
        let identity = FileId::of(&dir.dir_metadata()?);
        ensure!(
            !identities.contains(&identity),
            "overlapping install/config/stage"
        );
        identities.push(identity);
    }
    let mut fresh = open_file(req.fresh_stage, BIN)?;
    let meta = fresh.metadata()?;
    let (len, sha256) = artifact.member.parts();
    ensure!(
        image(&meta)
            && meta.nlink() == 1
            && meta.dev() == install.dir_metadata()?.dev()
            && meta.len() == len,
        "invalid fresh stage"
    );
    artifact.member.verify(&mut fresh)?;
    fresh.rewind()?;
    let generation = generation()?;

    // No-clobber: EEXIST means refuse, unlike a create-or-open directory.
    // From here a handled failure can leave private residue; never attempt
    // speculative reclamation. The ordinary observer refuses that state.
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    state.create_dir_with(FIRST_V2, &builder)?;
    let intent = private_child(&state, FIRST_V2, false)?.context("lost new preparation")?;
    let predecessor = if let Some(old) = &old {
        install.hard_link(BIN, &intent, "previous")?;
        let previous = open_file(&intent, "previous")?.metadata()?;
        ensure!(
            FileId::of(&previous) == old.id && previous.nlink() >= 2,
            "predecessor changed"
        );
        format!(
            "previous:{}:{}:{}:{}",
            id(&previous),
            previous.len(),
            previous.mtime(),
            previous.mtime_nsec()
        )
    } else {
        "absent".to_owned()
    };
    let mut opts = OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .follow(FollowSymlinks::No)
        .mode(0o755);
    let mut next = intent.open_with("next", &opts)?;
    let n = io::copy(&mut (&mut fresh).take(len), &mut next)?;
    let mut tail = [0u8; 1];
    ensure!(
        n == len && fresh.read(&mut tail)? == 0,
        "fresh image length changed"
    );
    next.sync_all()?;
    let pinned_next = open_file(&intent, "next")?;
    let nm = pinned_next.metadata()?;
    ensure!(
        nm.nlink() == 1
            && FileId::of(&nm) == FileId::of(&next.metadata()?)
            && FileId::of(&nm) != FileId::of(&meta),
        "next identity changed"
    );
    fresh.rewind()?;
    let digest = exact_digest(fresh, pinned_next)?;
    let expected = sha256
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    ensure!(
        digest == expected,
        "retained image differs from verified bytes"
    );
    ensure!(
        Observed::same(old.as_ref(), Observed::open(install)?.as_ref()),
        "old OMS changed"
    );
    let record = encode_descriptor(
        &generation,
        &key,
        &receipts,
        req,
        &nm,
        &digest,
        &predecessor,
    )?;
    let mut opts = OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .follow(FollowSymlinks::No)
        .mode(0o600);
    let mut file = intent.open_with("descriptor", &opts)?;
    file.write_all(record.as_bytes())?;
    file.sync_all()?;
    let readback = open_file(&intent, "descriptor")?;
    let rm = readback.metadata()?;
    ensure!(
        private_file(&rm) && FileId::of(&rm) == FileId::of(&file.metadata()?),
        "descriptor changed"
    );
    let mut actual = Vec::new();
    readback
        .take(MAX_DESCRIPTOR as u64 + 1)
        .read_to_end(&mut actual)?;
    ensure!(actual == record.as_bytes(), "incomplete preparation");
    Ok(Prepared {
        generation,
        next: FileId::of(&nm),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt};
    use std::path::{Path, PathBuf};

    const BYTES: &[u8] = b"ordinary verified candidate fixture, not executable code";

    fn test_dir(p: &Path) -> Result<Dir> {
        fs::DirBuilder::new().mode(0o700).create(p)?;
        Ok(Dir::open_ambient_dir(p, ambient_authority())?)
    }

    struct Fixture {
        root: tempfile::TempDir,
        install: Dir,
        config: Dir,
        fresh: Dir,
        version: Version,
        channel: Channel,
        key: String,
        snapshot: Snapshot,
    }

    impl Fixture {
        fn new(original: bool) -> Result<Self> {
            let root = tempfile::tempdir()?;
            let install = test_dir(&root.path().join("install"))?;
            if original {
                install.write(BIN, b"old public bytes")?;
            }
            let snapshot = read(&install, |_, _| Ok(None), None)?;
            let key = ensure_install_key(&install)?;
            let config = test_dir(&root.path().join("config"))?;
            test_dir(&root.path().join("config").join(&key))?;
            let fresh = test_dir(&root.path().join("fresh"))?;
            fresh.write(BIN, BYTES)?;
            fs::set_permissions(
                root.path().join("fresh/oms"),
                fs::Permissions::from_mode(0o755),
            )?;
            Ok(Self {
                root,
                install,
                config,
                fresh,
                version: Version::new(2, 4, 0),
                channel: Channel::Stable,
                key,
                snapshot,
            })
        }

        fn request(&self) -> Request<'_> {
            Request {
                version: &self.version,
                channel: self.channel,
                fresh_stage: &self.fresh,
            }
        }
        fn artifact(&self) -> Artifact<'_> {
            Artifact {
                version: &self.version,
                channel: self.channel,
                member: MemberIdentity::fixture(BYTES.len() as u64, Sha256::digest(BYTES).into()),
            }
        }
        fn run(&self, start: Start<'_>, artifact: &Artifact<'_>) -> Result<Prepared> {
            prepare(
                &self.install,
                &self.config,
                start,
                &self.request(),
                artifact,
            )
        }
        fn state(&self) -> PathBuf {
            self.root.path().join("install").join(STATE)
        }
        fn intent(&self) -> PathBuf {
            self.state().join(FIRST_V2)
        }
        fn receipts(&self) -> PathBuf {
            self.root.path().join("config").join(&self.key)
        }
        fn inspect(&self) -> Admission {
            inspect(&self.install, &self.request(), |key| {
                private_child(&self.config, key, false)
            })
        }
    }

    #[test]
    fn preparation_roundtrips_for_both_originals_without_publication() -> Result<()> {
        for original in [true, false] {
            let f = Fixture::new(original)?;
            let start = || {
                if original {
                    Start::Legacy(&f.snapshot)
                } else {
                    Start::InitialAbsence
                }
            };
            let proof = f.run(start(), &f.artifact())?;
            let next = f.intent().join("next");
            let previous = f.intent().join("previous");
            let record = fs::read(f.intent().join("descriptor"))?;
            assert!(valid_generation(OsStr::new(&proof.generation)));
            assert_eq!(
                FileId::of(
                    &private_child(&f.install.open_dir_nofollow(STATE)?, FIRST_V2, false)?
                        .unwrap()
                        .symlink_metadata("next")?
                ),
                proof.next
            );
            assert_eq!(fs::read(&next)?, BYTES);
            assert_eq!(f.inspect(), Admission::RetryPrepared);
            let err = read(&f.install, |_, _| Ok(None), None).err().unwrap();
            assert_eq!(err.to_string(), "unconfirmed OMS first-adoption intent");
            assert_eq!(previous.exists(), original);
            if original {
                assert_eq!(f.install.read(BIN)?, b"old public bytes");
                assert_eq!(
                    Observed::open(&f.install)?.unwrap().id,
                    f.snapshot.observed.as_ref().unwrap().id
                );
                let pm = fs::metadata(previous)?;
                assert_eq!(
                    FileId(pm.dev(), pm.ino()),
                    f.snapshot.observed.as_ref().unwrap().id
                );
            } else {
                assert!(Observed::open(&f.install)?.is_none());
            }
            assert!(!f.state().join("a").exists() && !f.state().join("b").exists());
            assert_eq!(fs::read_dir(f.receipts())?.count(), 0);
            assert_eq!(f.fresh.read(BIN)?, BYTES);
            assert_eq!(f.fresh.symlink_metadata(BIN)?.nlink(), 1);
            assert!(f.run(start(), &f.artifact()).is_err()); // never reinitialize or replace next
            assert_eq!(fs::read(f.intent().join("descriptor"))?, record);
            assert_eq!(fs::read(next)?, BYTES);
        }
        Ok(())
    }

    #[test]
    fn mismatched_artifact_or_origin_never_creates_an_intent() -> Result<()> {
        let f = Fixture::new(true)?;
        assert!(f.run(Start::InitialAbsence, &f.artifact()).is_err());
        let mut wrong = f.artifact();
        wrong.member = MemberIdentity::fixture(BYTES.len() as u64, [0; 32]);
        assert!(f.run(Start::Legacy(&f.snapshot), &wrong).is_err());
        let other_version = Version::new(2, 4, 1);
        wrong = f.artifact();
        wrong.version = &other_version;
        assert!(f.run(Start::Legacy(&f.snapshot), &wrong).is_err());
        assert!(!f.intent().exists());
        let other = f.root.path().join("other");
        fs::write(&other, b"old public bytes")?;
        fs::rename(&other, f.root.path().join("install/oms"))?;
        assert!(f.run(Start::Legacy(&f.snapshot), &f.artifact()).is_err());
        assert!(!f.intent().exists());
        assert_eq!(f.install.read(BIN)?, b"old public bytes");
        assert_eq!(fs::read_dir(f.receipts())?.count(), 0);
        Ok(())
    }

    #[test]
    fn only_canonical_requested_nightly_prepares_and_missing_lock_is_not_created() -> Result<()> {
        let mut f = Fixture::new(false)?;
        f.channel = Channel::Nightly;
        f.version = "2.4.1-nightly.20260230.1".parse()?;
        assert!(f.run(Start::InitialAbsence, &f.artifact()).is_err());
        assert!(!f.intent().exists());
        f.version = "2.4.1-nightly.20261222.1".parse()?;
        let saved = f.root.path().join("saved writer");
        fs::rename(f.state().join(LOCK), &saved)?;
        assert!(f.run(Start::InitialAbsence, &f.artifact()).is_err());
        assert!(!f.state().join(LOCK).exists() && !f.intent().exists());
        fs::rename(saved, f.state().join(LOCK))?;
        f.run(Start::InitialAbsence, &f.artifact())?;
        assert_eq!(f.inspect(), Admission::RetryPrepared);
        assert!(Observed::open(&f.install)?.is_none());
        assert_eq!(fs::read_dir(f.receipts())?.count(), 0);
        Ok(())
    }

    #[test]
    fn occupied_receipt_slot_or_partial_intent_is_preserved() -> Result<()> {
        for occupied in ["old receipt", "old slot", "partial intent", "unknown state"] {
            let f = Fixture::new(true)?;
            let evidence = match occupied {
                "old receipt" => f.receipts().join("a"),
                "old slot" => {
                    test_dir(&f.state().join("a"))?;
                    f.state().join("a").join("prior")
                }
                "partial intent" => {
                    test_dir(&f.intent())?;
                    f.intent().join("next")
                }
                _ => f.state().join("foreign"),
            };
            fs::write(&evidence, b"retain this evidence")?;
            assert!(f.run(Start::Legacy(&f.snapshot), &f.artifact()).is_err());
            assert_eq!(fs::read(evidence)?, b"retain this evidence");
            assert_eq!(f.install.read(BIN)?, b"old public bytes");
            assert_eq!(f.fresh.read(BIN)?, BYTES);
            assert_eq!(f.intent().exists(), occupied == "partial intent");
            assert!(!f.intent().join("descriptor").exists());
        }
        Ok(())
    }

    impl Fixture {
        fn publish(&self, stop: Option<commit::Point>) -> Result<Published> {
            commit::commit(
                &self.install,
                &self.config,
                &self.request(),
                &self.artifact(),
                |point| {
                    ensure!(stop != Some(point), "controlled stop at {point:?}");
                    Ok(())
                },
            )
        }

        fn ordinary_channel(&self) -> Result<Option<Channel>> {
            let s = read(
                &self.install,
                |state, active| {
                    let key = read_install_key(&self.install, state, active)?
                        .context("missing install key")?;
                    private_child(&self.config, &key, false)
                },
                Some(&self.version),
            )?;
            Ok(s.configured_channel())
        }

        fn check_original(&self, original: bool) -> Result<()> {
            let now = Observed::open(&self.install)?;
            assert!(Observed::same(
                self.snapshot.observed.as_ref(),
                now.as_ref()
            ));
            if original {
                assert_eq!(self.install.read(BIN)?, b"old public bytes");
            } else {
                assert!(now.is_none());
            }
            Ok(())
        }
    }

    #[test]
    fn incumbent_lock_ends_even_if_a_duplicate_outlives_the_transaction() -> Result<()> {
        let f = Fixture::new(true)?;
        let original = Observed::open(&f.install)?.unwrap();
        let guard = lock_incumbent(&original)?;
        // Like fork, try_clone retains this open-file-description; a second
        // open of the pathname below uses an independent description.
        let inherited = original.handle.try_clone()?;
        drop(original);
        let contender = Observed::open(&f.install)?.unwrap();
        assert!(matches!(
            contender.handle.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        let _next = lock_incumbent(&contender)?;
        drop(inherited);
        Ok(())
    }

    #[test]
    fn independent_live_incumbent_blocks_preparation_and_publication() -> Result<()> {
        let f = Fixture::new(true)?;
        let original = Observed::open(&f.install)?.unwrap();
        let hold = || lock_incumbent(&original);
        let guard = hold()?;
        assert_eq!(
            f.run(Start::Legacy(&f.snapshot), &f.artifact())
                .unwrap_err()
                .to_string(),
            "old OMS is locked"
        );
        assert!(!f.intent().exists());
        drop(guard);
        f.run(Start::Legacy(&f.snapshot), &f.artifact())?;
        let guard = hold()?;
        assert_eq!(
            f.publish(None).unwrap_err().to_string(),
            "old OMS is locked"
        );
        f.check_original(true)?;
        assert!(!f.state().join("a").exists());
        assert_eq!(fs::read_dir(f.receipts())?.count(), 0);
        drop(guard);
        assert_eq!(f.publish(None)?, Published::Replaced);
        Ok(())
    }

    #[test]
    fn first_publication_resumes_exact_anchor_and_bound_receipt_then_selects_nightly() -> Result<()>
    {
        let originals: &[bool] = if cfg!(any(
            all(
                target_os = "linux",
                any(target_env = "gnu", target_env = "musl")
            ),
            target_os = "macos"
        )) {
            &[true, false]
        } else {
            &[true]
        };
        for &original in originals {
            let mut f = Fixture::new(original)?;
            f.version = "2.4.1-nightly.20261222.1".parse()?;
            f.channel = Channel::Nightly;
            let start = if original {
                Start::Legacy(&f.snapshot)
            } else {
                Start::InitialAbsence
            };
            let prepared = f.run(start, &f.artifact())?;
            let descriptor = fs::read(f.intent().join("descriptor"))?;
            assert_eq!(
                f.publish(Some(commit::Point::Anchor))
                    .unwrap_err()
                    .to_string(),
                "controlled stop at Anchor"
            );
            f.check_original(original)?;
            assert!(f.ordinary_channel().is_err());
            assert_eq!(f.inspect(), Admission::Unconfirmed); // shared reader does not authorize partial completion
            assert_eq!(
                fs::read(f.state().join("a").join(&prepared.generation))?,
                BYTES
            );
            assert_eq!(fs::read_dir(f.receipts())?.count(), 0);
            assert_eq!(
                f.publish(Some(commit::Point::Receipt))
                    .unwrap_err()
                    .to_string(),
                "controlled stop at Receipt"
            );
            f.check_original(original)?;
            assert!(f.ordinary_channel().is_err());
            assert_eq!(f.inspect(), Admission::RetryPrepared);
            let exact = format!("{}\n{}\nnightly\n", prepared.generation, f.version);
            assert_eq!(fs::read(f.receipts().join("a"))?, exact.as_bytes());
            let before = fs::metadata(f.receipts().join("a"))?;
            assert_eq!(f.publish(None)?, Published::Replaced);
            assert_eq!(f.install.read(BIN)?, BYTES);
            assert_eq!(Observed::open(&f.install)?.unwrap().id, prepared.next);
            assert_eq!(f.ordinary_channel()?, Some(Channel::Nightly));
            assert_eq!(f.inspect(), Admission::AlreadyCommitted);
            assert_eq!(f.publish(None)?, Published::Unchanged);
            assert!(!f.intent().join("next").exists());
            assert_eq!(fs::read(f.intent().join("descriptor"))?, descriptor);
            assert_eq!(fs::read(f.receipts().join("a"))?, exact.as_bytes());
            assert_eq!(fs::metadata(f.receipts().join("a"))?.ino(), before.ino());
            assert_eq!(f.fresh.read(BIN)?, BYTES);
            assert_eq!(f.fresh.symlink_metadata(BIN)?.nlink(), 1);
        }
        Ok(())
    }

    #[cfg(any(
        all(target_os = "linux", any(target_env = "gnu", target_env = "musl")),
        target_os = "macos"
    ))]
    #[test]
    fn absent_commit_refuses_target_created_after_final_validation() -> Result<()> {
        for kind in ["file", "dangling symlink", "directory"] {
            let f = Fixture::new(false)?;
            let prep = f.run(Start::InitialAbsence, &f.artifact())?;
            let target = f.root.path().join("install/oms");
            let before = fs::read(f.intent().join("descriptor"))?;
            let mut inserted = None;
            let result = commit::commit(
                &f.install,
                &f.config,
                &f.request(),
                &f.artifact(),
                |point| {
                    if point == commit::Point::BeforeAbsentPublish {
                        match kind {
                            "file" => fs::write(&target, b"other installer")?,
                            "dangling symlink" => {
                                std::os::unix::fs::symlink("not-present", &target)?;
                            }
                            "directory" => fs::create_dir(&target)?,
                            _ => unreachable!(),
                        }
                        let m = fs::symlink_metadata(&target)?;
                        inserted = Some((m.dev(), m.ino()));
                    }
                    Ok(())
                },
            );
            assert!(result.is_err(), "{kind}: absent commit clobbered a target");
            let m = fs::symlink_metadata(&target)?;
            assert_eq!(inserted, Some((m.dev(), m.ino())), "{kind}");
            match kind {
                "file" => assert_eq!(fs::read(&target)?, b"other installer"),
                "dangling symlink" => assert_eq!(fs::read_link(&target)?, Path::new("not-present")),
                "directory" => assert!(m.is_dir()),
                _ => unreachable!(),
            }
            assert_eq!(fs::read(f.intent().join("descriptor"))?, before);
            assert_eq!(fs::read(f.intent().join("next"))?, BYTES);
            assert_eq!(fs::read(f.state().join("a").join(prep.generation))?, BYTES);
            assert_eq!(f.inspect(), Admission::Unconfirmed);
            assert!(f.ordinary_channel().is_err());
            assert!(f.publish(None).is_err());
        }
        Ok(())
    }

    #[cfg(not(any(
        all(target_os = "linux", any(target_env = "gnu", target_env = "musl")),
        target_os = "macos"
    )))]
    #[test]
    fn unsupported_absent_publish_refuses_without_consuming_source() -> Result<()> {
        let f = Fixture::new(false)?;
        let prep = f.run(Start::InitialAbsence, &f.artifact())?;
        let before = fs::read(f.intent().join("descriptor"))?;
        for _ in 0..2 {
            assert_eq!(
                f.publish(None).unwrap_err().to_string(),
                "exclusive first publication unsupported"
            );
            assert!(Observed::open(&f.install)?.is_none());
            assert!(f.ordinary_channel().is_err());
            assert_eq!(f.inspect(), Admission::RetryPrepared);
            assert_eq!(fs::read(f.intent().join("descriptor"))?, before);
            assert_eq!(fs::read(f.intent().join("next"))?, BYTES);
            assert_eq!(fs::read(f.state().join("a").join(&prep.generation))?, BYTES);
        }
        Ok(())
    }

    #[cfg(any(
        all(target_os = "linux", any(target_env = "gnu", target_env = "musl")),
        target_os = "macos"
    ))]
    #[test]
    fn consumed_first_source_cannot_repair_lost_public_or_missing_active_receipt() -> Result<()> {
        let f = Fixture::new(false)?;
        let prepared = f.run(Start::InitialAbsence, &f.artifact())?;
        assert_eq!(f.publish(None)?, Published::Replaced);
        let receipt = f.receipts().join("a");
        let saved = f.root.path().join("saved receipt");
        fs::rename(&receipt, &saved)?;
        assert!(f.publish(None).is_err());
        assert!(!receipt.exists() && !f.intent().join("next").exists());
        assert_eq!(f.install.read(BIN)?, BYTES);
        fs::rename(&saved, &receipt)?;
        let data = fs::read(&receipt)?;
        fs::rename(
            f.root.path().join("install/oms"),
            f.root.path().join("saved public"),
        )?;
        assert!(f.publish(None).is_err());
        assert!(!f.intent().join("next").exists() && Observed::open(&f.install)?.is_none());
        assert_eq!(fs::read(receipt)?, data);
        assert_eq!(
            fs::read(f.state().join("a").join(prepared.generation))?,
            BYTES
        );
        Ok(())
    }

    #[test]
    fn foreign_or_incomplete_first_artifacts_are_never_reclaimed() -> Result<()> {
        for kind in [
            "empty a",
            "equal bytes wrong inode",
            "receipt only",
            "short receipt",
            "extra config",
            "anchored unknown state",
        ] {
            let f = Fixture::new(true)?;
            let prep = f.run(Start::Legacy(&f.snapshot), &f.artifact())?;
            let a = f.state().join("a");
            let receipt = f.receipts().join("a");
            let target = match kind {
                "empty a" => {
                    test_dir(&a)?;
                    a.clone()
                }
                "equal bytes wrong inode" => {
                    test_dir(&a)?;
                    let foreign = a.join(&prep.generation);
                    fs::write(&foreign, BYTES)?;
                    foreign
                }
                "receipt only" => {
                    fs::write(&receipt, b"unbound")?;
                    receipt.clone()
                }
                "short receipt" => {
                    assert!(f.publish(Some(commit::Point::Anchor)).is_err());
                    fs::write(&receipt, b"partial")?;
                    receipt.clone()
                }
                "extra config" => {
                    let e = f.receipts().join("foreign");
                    fs::write(&e, b"unrelated")?;
                    e
                }
                _ => {
                    assert!(f.publish(Some(commit::Point::Anchor)).is_err());
                    let e = f.state().join("other");
                    fs::write(&e, b"retain")?;
                    e
                }
            };
            let old = if target.is_dir() {
                None
            } else {
                Some(fs::read(&target)?)
            };
            let anchor_was = a.exists();
            let receipt_was = receipt.exists();
            assert!(f.publish(None).is_err(), "{kind}");
            f.check_original(true)?;
            assert_eq!(a.exists(), anchor_was);
            assert_eq!(receipt.exists(), receipt_was);
            if let Some(bytes) = old {
                assert_eq!(fs::read(target)?, bytes);
            } else {
                assert_eq!(fs::read_dir(target)?.count(), 0);
            }
            assert_eq!(fs::read(f.intent().join("next"))?, BYTES);
        }
        Ok(())
    }

    #[test]
    fn commit_rechecks_request_namespace_stage_and_predecessor_before_creating_a() -> Result<()> {
        let f = Fixture::new(true)?;
        f.run(Start::Legacy(&f.snapshot), &f.artifact())?;
        let descriptor = fs::read(f.intent().join("descriptor"))?;
        let wrong_root = test_dir(&f.root.path().join("different config"))?;
        test_dir(&f.root.path().join("different config").join(&f.key))?;
        let run = |ns: &Dir, r: &Request<'_>, a: &Artifact<'_>| {
            commit::commit(&f.install, ns, r, a, |_| Ok(()))
        };
        assert!(run(&wrong_root, &f.request(), &f.artifact()).is_err());
        let mut artifact = f.artifact();
        artifact.member = MemberIdentity::fixture(BYTES.len() as u64, [0; 32]);
        assert!(run(&f.config, &f.request(), &artifact).is_err());
        let other = Version::new(2, 4, 1);
        let mut req = f.request();
        req.version = &other;
        artifact = f.artifact();
        artifact.version = &other;
        assert!(run(&f.config, &req, &artifact).is_err());
        f.fresh.write(BIN, b"different verified stage")?;
        assert!(f.publish(None).is_err());
        f.fresh.write(BIN, BYTES)?;
        f.check_original(true)?;
        let replacement = f.root.path().join("other original");
        fs::write(&replacement, b"old public bytes")?;
        fs::rename(replacement, f.root.path().join("install/oms"))?;
        assert!(f.publish(None).is_err());
        assert_ne!(
            Observed::open(&f.install)?.unwrap().id,
            f.snapshot.observed.as_ref().unwrap().id
        );
        assert_eq!(f.install.read(BIN)?, b"old public bytes");
        assert!(!f.state().join("a").exists());
        assert_eq!(fs::read_dir(f.receipts())?.count(), 0);
        assert_eq!(fs::read(f.intent().join("descriptor"))?, descriptor);
        assert_eq!(fs::read(f.intent().join("next"))?, BYTES);
        Ok(())
    }
}
