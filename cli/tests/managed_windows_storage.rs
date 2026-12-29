//! Standalone native NTFS checks. rustc --test is sufficient; no network,
//! public installation, provider key, signing, or release is involved.
#![cfg(windows)]
// This standalone test compiles only the exercised platform surface; the
// production crate independently checks the complete modules with warnings denied.
#[allow(dead_code)]
#[path = "../src/update/managed_windows_fs.rs"]
mod native;
use native as managed_windows_fs;
#[path = "../src/update/launch_generation.rs"]
mod launch_generation;
#[allow(dead_code)]
#[path = "../src/update/managed_windows_layout.rs"]
mod layout;
use native::PinnedDir;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static INDEX: AtomicU64 = AtomicU64::new(0);
        for _ in 0..128 {
            let p = std::env::temp_dir().join(format!(
                "oms-managed-native-{}-{}",
                std::process::id(),
                INDEX.fetch_add(1, Ordering::Relaxed)
            ));
            match PinnedDir::open(p.parent().unwrap())
                .unwrap()
                .create_private_dir(p.file_name().unwrap())
            {
                Ok(_) => return Self(p),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("native fixture: {e}"),
            }
        }
        panic!("too many occupied fixture directories");
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn fresh_publication_never_replaces_and_checks_the_staged_identity() {
    let fixture = Fixture::new();
    let top = PinnedDir::open(&fixture.0).unwrap();
    let stage = fixture.0.join("stage");
    let dest = fixture.0.join("install");
    drop(top.create_private_dir(OsStr::new("stage")).unwrap());
    fs::create_dir(&dest).unwrap();
    let stage_id = PinnedDir::open(&stage).unwrap().id().unwrap();
    let dest_id = PinnedDir::open(&dest).unwrap().id().unwrap();
    assert_ne!(stage_id, dest_id);
    let from = OsStr::new("stage");
    let to = OsStr::new("install");
    assert!(top.publish_fresh(from, stage_id, to).is_err());
    assert_eq!(PinnedDir::open(&dest).unwrap().id().unwrap(), dest_id);
    fs::remove_dir(&dest).unwrap();
    assert!(top.publish_fresh(from, dest_id, to).is_err());
    top.publish_fresh(from, stage_id, to).unwrap();
    assert_eq!(PinnedDir::open(&dest).unwrap().id().unwrap(), stage_id);
    assert!(!stage.exists());
}
#[test]
fn atomic_selector_keeps_old_content_and_identity_on_failure() {
    let fixture = Fixture::new();
    let top = PinnedDir::open(&fixture.0).unwrap();
    top.create_writer().unwrap();
    let w = top.writer().unwrap();
    let dst = fixture.0.join("active.json");
    w.commit(b"stable generation one", true).unwrap();
    let initial = top.read_selector().unwrap();
    assert!(w.commit(b"nightly refused", true).is_err());
    // An ordinary reader that does not share delete prevents replacement;
    // failure must leave both the old handle and the pathname usable.
    let mut reader = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&dst)
        .unwrap();
    assert!(w.commit(b"nightly refused", false).is_err());
    let mut old = Vec::new();
    reader.read_to_end(&mut old).unwrap();
    assert_eq!(old, b"stable generation one");
    assert_eq!(fs::read(&dst).unwrap(), old);
    assert_eq!(top.read_selector().unwrap(), initial);
    drop(reader);
    w.commit(b"nightly generation two", false).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"nightly generation two");
    assert_ne!(top.read_selector().unwrap().0, initial.0);
    assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 2);
}
#[test]
#[ignore = "run only as the bounded lock-owning fixture subprocess"]
fn child_holds_writer() {
    let root = std::env::var_os("OMS_NATIVE_FS_FIXTURE").expect("synthetic fixture");
    let p = Path::new(&root);
    let dir = PinnedDir::open(p).unwrap();
    let _lease = dir.writer().unwrap();
    fs::write(p.join("ready"), b"held").unwrap();
    std::thread::sleep(Duration::from_secs(30));
}
#[test]
fn exclusive_writer_released_on_owner_process_exit() {
    let fixture = Fixture::new();
    let d = PinnedDir::open(&fixture.0).unwrap();
    d.create_writer().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_holds_writer", "--ignored", "--nocapture"])
        .env("OMS_NATIVE_FS_FIXTURE", &fixture.0)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(15);
    while !fixture.0.join("ready").exists() {
        if let Some(s) = child.try_wait().unwrap() {
            panic!("fixture exited early: {s}");
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            panic!("lock fixture deadline");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let refused = d.writer().is_err();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(refused);
    let _new_owner = d.writer().unwrap();
}
#[test]
fn directory_junction_is_not_an_install_or_path_ancestor() {
    let fixture = Fixture::new();
    let normal = fixture.0.join("normal");
    fs::create_dir(&normal).unwrap();
    fs::create_dir(normal.join("child")).unwrap();
    let link = fixture.0.join("junction");
    // Working directory and both command arguments are controlled fixture
    // names. A Windows junction does not require developer-mode symlinks.
    let status = Command::new("cmd.exe")
        .current_dir(&fixture.0)
        .args(["/d", "/c", "mklink", "/J", "junction", "normal"])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(PinnedDir::open(&link).is_err());
    assert!(PinnedDir::open(&link.join("child")).is_err());
    fs::remove_dir(link).unwrap();
    assert!(normal.join("child").is_dir());
}
#[test]
#[ignore = "run only through the verified-launch fixture"]
fn validated_child_marker() {
    let exe = std::env::current_exe().unwrap();
    fs::write(
        exe.parent().unwrap().join("child-ran"),
        b"native fixture actually ran",
    )
    .unwrap();
}
#[test]
fn only_the_verified_ordinary_image_can_start() {
    let fixture = Fixture::new();
    let path = std::env::current_exe().unwrap();
    let dst = fixture.0.join("worker.exe");
    let parent = PinnedDir::open(&fixture.0).unwrap();
    io::copy(
        &mut File::open(&path).unwrap(),
        &mut parent.create_payload(OsStr::new("worker.exe")).unwrap(),
    )
    .unwrap();
    let d = PinnedDir::open(&fixture.0).unwrap();
    let args: Vec<OsString> = ["--exact", "validated_child_marker", "--ignored"]
        .into_iter()
        .map(Into::into)
        .collect();
    let image = OsStr::new("worker.exe");
    assert!(d
        .spawn_verified(image, &args, |_| Err(io::Error::other(
            "fixture verification refusal"
        )))
        .is_err());
    let ok = d
        .spawn_verified(image, &args, |f| {
            let mut expected = File::open(&path)?;
            let (mut a, mut b) = ([0; 8192], [0; 8192]);
            loop {
                let n = f.read(&mut a)?;
                if n == 0 {
                    if expected.read(&mut b[..1])? != 0 {
                        return Err(io::Error::other("short image"));
                    }
                    break;
                }
                expected.read_exact(&mut b[..n])?;
                if a[..n] != b[..n] {
                    return Err(io::Error::other("image mismatch"));
                }
            }
            Ok(())
        })
        .unwrap()
        .wait()
        .unwrap();
    assert!(ok.success());
    assert_eq!(
        fs::read(fixture.0.join("child-ran")).unwrap(),
        b"native fixture actually ran"
    );
    drop(d);
    drop(parent);
    fs::hard_link(&dst, fixture.0.join("alias.exe")).unwrap();
    let d = PinnedDir::open(&fixture.0).unwrap();
    assert!(d.spawn_verified(image, &args, |_| Ok(())).is_err());
}

#[test]
fn name_pinned_until_last_directory_handle_drops() {
    let fixture = Fixture::new();
    let original = fixture.0.join("dirname");
    let changed = fixture.0.join("renamed");
    fs::create_dir(&original).unwrap();
    let dir = PinnedDir::open(&original).unwrap();
    let original_id = dir.id().unwrap();
    // The directory is empty; no child handle can account for this refusal.
    let err = fs::rename(&original, &changed).unwrap_err();
    assert!(
        matches!(err.raw_os_error(), Some(32 | 5)),
        "unexpected rename error: {err}"
    );
    assert_eq!(
        PinnedDir::open(&original).unwrap().id().unwrap(),
        original_id
    );
    assert!(!changed.exists());
    drop(dir);
    fs::rename(&original, &changed).unwrap();
    assert_eq!(
        PinnedDir::open(&changed).unwrap().id().unwrap(),
        original_id
    );
}
#[test]
fn ordinary_inherited_directory_is_not_enrolled_or_repermissioned() {
    let fixture = Fixture::new();
    let child = fixture.0.join("ordinary-child");
    fs::create_dir(&child).unwrap();
    let ordinary = PinnedDir::open(&child).unwrap();
    let before = ordinary.id().unwrap();
    assert!(ordinary.create_writer().is_err());
    assert!(!child.join("writer").exists());
    assert_eq!(ordinary.id().unwrap(), before);
    fs::write(child.join("ordinary-marker"), b"untouched").unwrap();
}

#[test]
fn late_physical_overlap_removes_only_new_empty_config() {
    let fixture = Fixture::new();
    let parent = PinnedDir::open(&fixture.0).unwrap();
    let destination = fixture.0.join(layout::PUBLIC_DIR);
    let stage = parent.create_private_dir(OsStr::new("incoming")).unwrap();

    // Force this storage-level boundary to observe an actual directory
    // identity collision even on a volume without Unicode name aliases.
    // The public installer ordinarily refuses the exact spelling earlier.
    let err = layout::Layout::initialize(stage, &destination, b"bootstrap", &destination)
        .err()
        .expect("late overlap must be refused");
    assert!(err.to_string().contains("overlapping install"), "{err}");
    assert!(!destination.exists());

    let existing = parent
        .create_private_dir(OsStr::new(layout::PUBLIC_DIR))
        .unwrap();
    let predecessor = existing.id().unwrap();
    let note = destination.join("keep");
    fs::write(&note, b"keep").unwrap();
    drop(existing);
    let other = parent
        .create_private_dir(OsStr::new("incoming-existing"))
        .unwrap();
    let refused = layout::Layout::initialize(other, &destination, b"bootstrap", &destination);
    assert!(refused.is_err());
    assert_eq!(
        PinnedDir::open(&destination).unwrap().id().unwrap(),
        predecessor
    );
    assert_eq!(fs::read(note).unwrap(), b"keep");
}

#[test]
fn reopening_the_published_directory_finds_the_same_config_namespace() {
    let dir = Fixture::new();
    let cfg = Fixture::new();
    let p = PinnedDir::open(&dir.0).unwrap();
    let stage = p.create_private_dir(OsStr::new("incoming")).unwrap();
    let expected = stage.id().unwrap();
    let enrolled = layout::Layout::initialize(
        stage,
        &cfg.0,
        b"{\"test\":\"synthetic bootstrap\"}",
        &dir.0.join(layout::PUBLIC_DIR),
    )
    .unwrap();
    let private_state = enrolled.state.id().unwrap();
    enrolled
        .state
        .writer()
        .unwrap()
        .commit(b"{\"generation\":1,\"channel\":\"stable\"}", true)
        .unwrap();
    drop(enrolled);
    p.publish_fresh(
        OsStr::new("incoming"),
        expected,
        OsStr::new(layout::PUBLIC_DIR),
    )
    .unwrap();
    let root = dir.0.join(layout::PUBLIC_DIR);
    let reopened = layout::Layout::open(&root).unwrap();
    assert_eq!(
        PinnedDir::open(reopened.root.path()).unwrap().id().unwrap(),
        expected
    );
    assert_eq!(reopened.root.id().unwrap(), expected);
    assert_eq!(reopened.state.id().unwrap(), private_state);
    assert_eq!(
        reopened.bootstrap().unwrap(),
        b"{\"test\":\"synthetic bootstrap\"}"
    );
    assert_eq!(
        reopened.state.read_selector().unwrap().1,
        b"{\"generation\":1,\"channel\":\"stable\"}"
    );
    drop(reopened);
    assert_eq!(
        layout::Layout::open(&root).unwrap().state.id().unwrap(),
        private_state
    );
}
#[test]
fn reserved_role_remains_managed_even_when_records_are_missing() {
    let fixture = Fixture::new();
    let root = fixture.0.join(layout::PUBLIC_DIR);
    let exe = root.join("oms.exe");
    assert!(
        matches!(layout::role_path(&exe).unwrap(),Some(layout::RolePath::Coordinator(p)) if p==root)
    );
    assert!(layout::Layout::open(&root).is_err());
    let hash = "ab".repeat(32);
    let worker = root
        .join(layout::STORE)
        .join(format!("oms-worker-{hash}.exe"));
    assert!(
        matches!(layout::role_path(&worker).unwrap(),Some(layout::RolePath::Worker(p,h)) if p==root&&h==hash)
    );
    assert!(layout::role_path(&root.join(layout::STORE).join("bad.exe")).is_err());
    assert!(layout::role_path(&fixture.0.join("legacy").join("oms.exe"))
        .unwrap()
        .is_none());
}

#[test]
fn immutable_image_publication_and_cleanup_require_the_captured_object() {
    let fixture = Fixture::new();
    let dir = PinnedDir::open(&fixture.0).unwrap();
    let mut tmp = dir.create_payload(OsStr::new("stage.exe")).unwrap();
    use std::io::Write;
    tmp.write_all(b"synthetic payload").unwrap();
    tmp.sync_all().unwrap();
    let id = dir.handle_id(&tmp).unwrap();
    drop(tmp);
    let wrong = dir.id().unwrap();
    assert!(dir
        .publish_image(OsStr::new("stage.exe"), OsStr::new("content.exe"), wrong)
        .is_err());
    dir.publish_image(OsStr::new("stage.exe"), OsStr::new("content.exe"), id)
        .unwrap();
    assert_eq!(dir.image(OsStr::new("content.exe")).unwrap().0, id);
    let leftover = dir.create_payload(OsStr::new("unused.exe")).unwrap();
    let leftover_id = dir.handle_id(&leftover).unwrap();
    drop(leftover);
    assert!(dir
        .publish_image(
            OsStr::new("unused.exe"),
            OsStr::new("content.exe"),
            leftover_id
        )
        .is_err());
    assert!(dir.discard_file(OsStr::new("unused.exe"), id).is_err());
    dir.discard_file(OsStr::new("unused.exe"), leftover_id)
        .unwrap();
    assert_eq!(
        fs::read(fixture.0.join("content.exe")).unwrap(),
        b"synthetic payload"
    );
}
#[test]
fn normalized_running_image_name_preserves_reserved_role_without_state() {
    let fixture = Fixture::new();
    let p = PinnedDir::open(&fixture.0).unwrap();
    let root = p
        .create_private_dir(OsStr::new(layout::PUBLIC_DIR))
        .unwrap();
    {
        let mut f = root.create_payload(OsStr::new("oms.exe")).unwrap();
        io::copy(
            &mut File::open(std::env::current_exe().unwrap()).unwrap(),
            &mut f,
        )
        .unwrap();
    }
    let exe = fixture.0.join(layout::PUBLIC_DIR).join("oms.exe");
    assert!(matches!(
        layout::physical_role(&exe).unwrap(),
        Some(layout::RolePath::Coordinator(_))
    ));
    assert!(layout::Layout::open(exe.parent().unwrap()).is_err());
}

#[test]
#[ignore = "called by the independently spawned native restart fixture"]
fn child_reads_its_own_saved_namespace() {
    let root = PathBuf::from(std::env::var_os("OMS_NTFS_RESTART_ROOT").unwrap());
    let expected = std::env::var("OMS_NTFS_RESTART_EXPECT").unwrap();
    let app_home = PathBuf::from(std::env::var_os("SAKANA_HOME").unwrap());
    assert!(
        app_home.join(".oms-channels-v2").is_dir(),
        "isolated application profile was not prepopulated"
    );
    if expected == "original" {
        assert_eq!(
            layout::Layout::open(&root)
                .unwrap()
                .state
                .read_selector()
                .unwrap()
                .1,
            b"original enrolled channel"
        );
    } else {
        assert_eq!(expected, "refused");
        let err = layout::Layout::open(&root)
            .err()
            .expect("replacement bound storage unexpectedly opened");
        assert!(
            err.to_string().contains("channel-home directory changed"),
            "{err}"
        );
    }
    let marker = PathBuf::from(std::env::var_os("OMS_NTFS_RESTART_MARKER").unwrap());
    fs::write(marker, expected.as_bytes()).unwrap();
}
fn new_fixture_install(parent: &Path, cfg: &Path, message: &[u8]) -> PathBuf {
    let d = PinnedDir::open(parent).unwrap();
    let stage = d.create_private_dir(OsStr::new("incoming")).unwrap();
    let id = stage.id().unwrap();
    let x = layout::Layout::initialize(
        stage,
        cfg,
        b"test bootstrap; not a live release",
        &parent.join(layout::PUBLIC_DIR),
    )
    .unwrap();
    x.state.writer().unwrap().commit(message, true).unwrap();
    drop(x);
    d.publish_fresh(OsStr::new("incoming"), id, OsStr::new(layout::PUBLIC_DIR))
        .unwrap();
    parent.join(layout::PUBLIC_DIR)
}
#[test]
fn application_profile_does_not_override_install_binding_but_replaced_storage_is_refused() {
    let first = Fixture::new();
    let second = Fixture::new();
    let profiles = Fixture::new();
    let p = PinnedDir::open(&profiles.0).unwrap();
    let one = OsStr::new("profile-one");
    let two = OsStr::new("profile-two");
    let aside = OsStr::new("profile-aside");
    let a_id = p.create_private_dir(one).unwrap().id().unwrap();
    let b_id = p.create_private_dir(two).unwrap().id().unwrap();
    let a = new_fixture_install(
        &first.0,
        &profiles.0.join(one),
        b"original enrolled channel",
    );
    let b = new_fixture_install(
        &second.0,
        &profiles.0.join(two),
        b"different enrolled channel",
    );
    let launch = |expected: &str, app: &OsStr| {
        let marker = first.0.join(format!("restart-{expected}"));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "child_reads_its_own_saved_namespace",
                "--ignored",
                "--nocapture",
            ])
            .env("OMS_NTFS_RESTART_ROOT", &a)
            .env("OMS_NTFS_RESTART_EXPECT", expected)
            .env("SAKANA_HOME", profiles.0.join(app))
            .env("OMS_NTFS_RESTART_MARKER", &marker)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(25);
        loop {
            if let Some(s) = child.try_wait().unwrap() {
                assert!(s.success());
                break;
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                panic!("native restart deadline");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(fs::read(marker).unwrap(), expected.as_bytes());
    };
    // Different real application profile; the installation keeps its own selector.
    launch("original", two);
    // Physically replacing the originally bound directory is different from
    // changing the application profile. All directories are disposable fixtures.
    p.publish_fresh(one, a_id, aside).unwrap();
    p.publish_fresh(two, b_id, one).unwrap();
    launch("refused", one);
    p.publish_fresh(one, b_id, two).unwrap();
    p.publish_fresh(aside, a_id, one).unwrap();
    assert_eq!(
        layout::Layout::open(&a)
            .unwrap()
            .state
            .read_selector()
            .unwrap()
            .1,
        b"original enrolled channel"
    );
    assert_eq!(
        layout::Layout::open(&b)
            .unwrap()
            .state
            .read_selector()
            .unwrap()
            .1,
        b"different enrolled channel"
    );
}
#[test]
fn unpublished_state_cleanup_cannot_discard_existing_installation() {
    let first = Fixture::new();
    let cfg = Fixture::new();
    let b = new_fixture_install(&first.0, &cfg.0, b"keep");
    let d = PinnedDir::open(&first.0).unwrap();
    let staging = d.create_private_dir(OsStr::new("not-published")).unwrap();
    let temp = layout::Layout::initialize(
        staging,
        &cfg.0,
        b"separate bootstrap",
        &first.0.join("new-public"),
    )
    .unwrap();
    let state = temp.state.path().to_owned();
    temp.state
        .writer()
        .unwrap()
        .commit(b"discard", true)
        .unwrap();
    temp.into_unpublished().unwrap().discard().unwrap();
    assert!(!state.exists());
    let active = layout::Layout::open(&b).unwrap();
    assert_eq!(active.state.read_selector().unwrap().1, b"keep");
    assert!(active.into_unpublished().is_err());
    assert_eq!(
        layout::Layout::open(&b)
            .unwrap()
            .state
            .read_selector()
            .unwrap()
            .1,
        b"keep"
    );
    let empty = d.create_private_dir(OsStr::new("empty")).unwrap();
    let id = empty.id().unwrap();
    drop(empty);
    d.discard_empty_dir(OsStr::new("empty"), id).unwrap();
}

#[test]
fn archive_member_probe_is_pinned_checked_and_launches_only_the_canned_child() {
    let fixture = Fixture::new();
    let protected = PinnedDir::open(&fixture.0).unwrap();
    let nested = fixture.0.join("staging");
    fs::create_dir(&nested).unwrap();
    let d = PinnedDir::open(&nested).unwrap();
    assert!(d.beneath(&protected).unwrap());
    assert!(!protected.beneath(&d).unwrap());
    let exe = std::env::current_exe().unwrap();
    fs::copy(&exe, nested.join("oms.exe")).unwrap();
    let args: Vec<OsString> = ["--exact", "validated_child_marker", "--ignored"]
        .into_iter()
        .map(Into::into)
        .collect();
    let check = |file: &mut File| {
        let original = fs::read(&exe)?;
        let mut got = Vec::new();
        file.read_to_end(&mut got)?;
        if got == original {
            Ok(())
        } else {
            Err(io::Error::other("test worker mismatch"))
        }
    };
    let output = File::create(fixture.0.join("captured")).unwrap();
    assert!(d
        .spawn_archive_probe(OsStr::new("oms.exe"), &args, check, output)
        .unwrap()
        .wait()
        .unwrap()
        .success());
    assert_eq!(
        fs::read(nested.join("child-ran")).unwrap(),
        b"native fixture actually ran"
    );
}

#[test]
fn displaced_intact_windows_install_never_becomes_legacy() {
    let fixture = Fixture::new();
    let cfg = Fixture::new();
    let root = new_fixture_install(&fixture.0, &cfg.0, b"enrolled selector");
    let exe = root.join("oms.exe");
    let install = layout::Layout::open(&root).unwrap();
    let root_id = install.root.id().unwrap();
    let state = install.state.path().join("active.json");
    let selected = fs::read(&state).unwrap();
    let mut out = install.root.create_payload(OsStr::new("oms.exe")).unwrap();
    io::copy(
        &mut File::open(std::env::current_exe().unwrap()).unwrap(),
        &mut out,
    )
    .unwrap();
    out.sync_all().unwrap();
    drop(out);
    drop(install);
    let bytes = fs::read(&exe).unwrap();
    assert!(matches!(
        layout::physical_role(&exe).unwrap(),
        Some(layout::RolePath::Coordinator(_))
    ));
    let ordinary = fixture.0.join("standalone");
    fs::create_dir(&ordinary).unwrap();
    fs::copy(&exe, ordinary.join("oms.exe")).unwrap();
    assert!(layout::physical_role(&ordinary.join("oms.exe"))
        .unwrap()
        .is_none());
    let moved = fixture.0.join("other-install-name");
    fs::rename(&root, &moved).unwrap();
    let moved_exe = moved.join("oms.exe");
    let err = layout::physical_role(&moved_exe)
        .err()
        .expect("displaced managed installation accepted as legacy");
    assert!(err.to_string().contains("moved or renamed"), "{err}");
    assert_eq!(PinnedDir::open(&moved).unwrap().id().unwrap(), root_id);
    assert_eq!(fs::read(&moved_exe).unwrap(), bytes);
    assert_eq!(fs::read(&state).unwrap(), selected);
    fs::rename(&moved, &root).unwrap();
    assert!(matches!(
        layout::physical_role(&root.join("oms.exe")).unwrap(),
        Some(layout::RolePath::Coordinator(_))
    ));
    assert_eq!(
        layout::Layout::open(&root)
            .unwrap()
            .state
            .read_selector()
            .unwrap()
            .1,
        selected
    );
}
