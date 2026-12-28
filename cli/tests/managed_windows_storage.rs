//! Standalone native NTFS checks. rustc --test is sufficient; no network,
//! public installation, provider key, signing, or release is involved.
#![cfg(windows)]
#[path = "../src/update/managed_windows_fs.rs"]
mod native;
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
            match fs::create_dir(&p) {
                Ok(()) => return Self(p),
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
    fs::create_dir(&stage).unwrap();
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
    drop(reader);
    w.commit(b"nightly generation two", false).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"nightly generation two");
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
fn validated_child_marker() {}
#[test]
fn only_the_verified_ordinary_image_can_start() {
    let fixture = Fixture::new();
    let path = std::env::current_exe().unwrap();
    let dst = fixture.0.join("worker.exe");
    fs::copy(&path, &dst).unwrap();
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
    fs::hard_link(&dst, fixture.0.join("alias.exe")).unwrap();
    assert!(d.spawn_verified(image, &args, |_| Ok(())).is_err());
}
