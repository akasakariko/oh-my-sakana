//! Workspace-local session archiving. A single no-replace rename changes
//! visibility; companions and the session index never move.
use crate::constants::path::{SAKANA_DIR, SESSIONS_SUBDIR};
use cap_fs_ext::DirExt as _;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::{ambient_authority, fs::Dir};
use std::{io, path::Path};

/// Which namespace currently owns the transcript in its unchanged workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Active,
    Archived,
}

fn names(id: &str) -> io::Result<(String, String)> {
    if id.is_empty()
        || id.len() > 128
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid session ID",
        ));
    }
    Ok((format!("{id}.jsonl"), format!(".archived-{id}.transcript")))
}
fn sessions(cwd: &Path) -> io::Result<Dir> {
    Dir::open_ambient_dir(cwd, ambient_authority())?
        .open_dir_nofollow(SAKANA_DIR)?
        .open_dir_nofollow(SESSIONS_SUBDIR)
}

/// Archived files are deliberately neither JSONL nor companions of another ID.
/// List names and types only; never open unselected transcript contents here.
pub fn archived_ids(cwd: &Path) -> io::Result<std::collections::HashSet<String>> {
    let dir = match sessions(cwd) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(std::collections::HashSet::new())
        }
        Err(e) => return Err(e),
    };
    let mut ids = std::collections::HashSet::new();
    for entry in dir.entries()? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(id) = filename
            .to_str()
            .and_then(|n| n.strip_prefix(".archived-"))
            .and_then(|n| n.strip_suffix(".transcript"))
        else {
            continue;
        };
        if names(id).is_ok() && entry.file_type()?.is_file() {
            ids.insert(id.to_owned());
        }
    }
    Ok(ids)
}

/// Closing our descriptor alone may leave the lock live in a child
/// that inherited it before exec. End the lease while we own the file.
pub(crate) struct ScopedLock(std::fs::File);

impl Drop for ScopedLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A resume fallback can create a missing writer. Hold the shared half of the
/// directory gate across that decision; archive takes the exclusive half just
/// around the rename. Existing consumers use the resolved workspace path as
/// before; the archive operation itself requires a physical session directory.
pub(crate) fn active_guard(cwd: &Path, id: &str) -> io::Result<Option<ScopedLock>> {
    let Ok((_, marker)) = names(id) else {
        return Ok(None);
    };
    let path = crate::transcript::sessions_dir(cwd);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let gate = {
        let dir = Dir::open_ambient_dir(&path, ambient_authority())?;
        let gate = dir.open(".")?.into_std();
        gate.lock_shared()?;
        Some(ScopedLock(gate))
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let gate = None;
    match std::fs::symlink_metadata(path.join(marker)) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "session is archived; use /restore",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(gate),
        Err(e) => Err(e),
    }
}

/// Inspect the committed state without reading transcript contents. Two names are a conflict.
pub fn location(cwd: &Path, id: &str) -> io::Result<Location> {
    let (active, archived) = names(id)?;
    let dir = sessions(cwd)?;
    fn present(dir: &Dir, name: &str) -> io::Result<bool> {
        match dir.symlink_metadata(name) {
            Ok(m) if m.is_file() => Ok(true),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular session file",
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    match (present(&dir, &active)?, present(&dir, &archived)?) {
        (true, false) => Ok(Location::Active),
        (false, true) => Ok(Location::Archived),
        (false, false) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "session transcript not found",
        )),
        (true, true) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "both archived and active entries exist; left untouched",
        )),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
/// Change visibility of one idle session without moving or copying any companions.
pub fn set_location(cwd: &Path, id: &str, target: Location) -> io::Result<()> {
    commit(cwd, id, target, |_| {})
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boundary {
    BeforeRename,
    AfterRename,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn commit<F: Fn(Boundary)>(cwd: &Path, id: &str, target: Location, observe: F) -> io::Result<()> {
    use cap_std::fs::{MetadataExt as _, OpenOptions, OpenOptionsExt as _};
    use std::ffi::CString;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::MetadataExt as _;
    let (active, archived) = names(id)?;
    let dir = sessions(cwd)?;
    let sync_dir = dir.open(".")?.into_std();
    sync_dir.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "another session operation is in progress",
        ),
        std::fs::TryLockError::Error(e) => e,
    })?;
    let sync_dir = ScopedLock(sync_dir);
    let (old, new) = match target {
        Location::Archived => (active, archived),
        Location::Active => (archived, active),
    };
    let mut opt = OpenOptions::new();
    opt.read(true)
        .write(true)
        .follow(FollowSymlinks::No)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    let held = match dir.open_with(&old, &opt) {
        Ok(file) => file.into_std(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A previous, interrupted call may have already committed. Check
            // both names under the same directory lease before acknowledging it.
            return if location(cwd, id)? == target {
                sync_dir.0.sync_all()
            } else {
                Err(e)
            };
        }
        Err(e) => return Err(e),
    };
    let meta = held.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a private regular transcript",
        ));
    }
    // Same nonblocking exclusive OS writer lease used by Transcript::existing.
    held.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => {
            io::Error::new(io::ErrorKind::WouldBlock, "session is in use")
        }
        std::fs::TryLockError::Error(e) => e,
    })?;
    let _held = ScopedLock(held);
    let current = dir.symlink_metadata(&old)?;
    if !current.is_file() || current.ino() != meta.ino() || current.dev() != meta.dev() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session changed before archive selection completed",
        ));
    }
    let src = CString::new(old).expect("validated name");
    let dst = CString::new(new).expect("validated name");
    let fd = dir.as_raw_fd();
    observe(Boundary::BeforeRename);
    // SAFETY: the Dir holds fd for both relative names; the CStrings have
    // valid pointers for this call. No fallback to replacing rename exists.
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::renameat2(fd, src.as_ptr(), fd, dst.as_ptr(), libc::RENAME_NOREPLACE) };
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renameatx_np(fd, src.as_ptr(), fd, dst.as_ptr(), libc::RENAME_EXCL) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    observe(Boundary::AfterRename);
    // Sync after publication; on a later sync error callers must re-read
    // the current location instead of undoing a completed move.
    sync_dir.0.sync_all()?;
    Ok(())
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn set_location(_cwd: &Path, _id: &str, _target: Location) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no verified non-replacing session archive operation on this platform",
    ))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::transcript;
    use std::{fs, os::unix::fs::MetadataExt as _, process::Command};

    const ID: &str = "0000000001000-feedface";
    fn setup(root: &Path) {
        let dir = transcript::sessions_dir(root);
        fs::create_dir_all(dir.join(format!("{ID}.files"))).unwrap();
        fs::write(dir.join(format!("{ID}.jsonl")), b"original transcript").unwrap();
        fs::write(
            dir.join(format!("{ID}.files/data")),
            b"synthetic attachment",
        )
        .unwrap();
        fs::write(dir.join(format!("{ID}.events.jsonl")), b"synthetic events").unwrap();
    }
    fn check_active_and_conflicting_sessions_are_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        setup(root);
        let path = transcript::session_file_path(root, ID);
        let meta = fs::metadata(&path).unwrap();
        let owner = transcript::Transcript::try_open(root, ID).unwrap();
        assert_eq!(
            set_location(root, ID, Location::Archived)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(owner);
        set_location(root, ID, Location::Archived).unwrap();
        assert!(transcript::Transcript::try_open(root, ID).is_err());
        assert!(!path.exists());
        fs::write(&path, b"independent").unwrap();
        assert!(set_location(root, ID, Location::Active).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"independent");
        fs::remove_file(&path).unwrap();
        set_location(root, ID, Location::Active).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), meta.ino());
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            meta.modified().unwrap()
        );
        assert_eq!(fs::read(&path).unwrap(), b"original transcript");
    }

    // The fault injection is confined to the test process. The parent kills
    // no production process, and uses only a child-created synthetic project.
    #[test]
    #[allow(
        clippy::exit,
        reason = "the synthetic child must stop without destructor cleanup at the operation boundary"
    )]
    fn child_stops_at_a_commit_boundary() {
        let Some(root) = std::env::var_os("OMS_ARCHIVE_SYNTHETIC_CHILD") else {
            return;
        };
        assert_eq!(
            fs::read(Path::new(&root).join(".archive-test-sentinel")).unwrap(),
            b"OMS synthetic interruption fixture"
        );
        let phase = std::env::var("OMS_ARCHIVE_SYNTHETIC_PHASE").unwrap();
        let (target, edge) = match phase.as_str() {
            "archive-before" => (Location::Archived, Boundary::BeforeRename),
            "archive-after" => (Location::Archived, Boundary::AfterRename),
            "restore-before" => (Location::Active, Boundary::BeforeRename),
            "restore-after" => (Location::Active, Boundary::AfterRename),
            _ => panic!("invalid boundary"),
        };
        commit(Path::new(&root), ID, target, |here| {
            if here == edge {
                std::process::exit(86)
            }
        })
        .unwrap();
        panic!("did not stop at test boundary");
    }

    #[test]
    fn interrupted_operations_have_one_recoverable_copy() {
        for phase in [
            "archive-before",
            "archive-after",
            "restore-before",
            "restore-after",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            setup(root);
            fs::write(
                root.join(".archive-test-sentinel"),
                b"OMS synthetic interruption fixture",
            )
            .unwrap();
            let restore = phase.starts_with("restore");
            if restore {
                set_location(root, ID, Location::Archived).unwrap();
            }
            let before = if restore {
                Location::Archived
            } else {
                Location::Active
            };
            let goal = if restore {
                Location::Active
            } else {
                Location::Archived
            };
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "session_archive::tests::child_stops_at_a_commit_boundary",
                ])
                .env("OMS_ARCHIVE_SYNTHETIC_CHILD", root)
                .env("OMS_ARCHIVE_SYNTHETIC_PHASE", phase)
                .status()
                .unwrap();
            assert_eq!(
                status.code(),
                Some(86),
                "{phase}: interrupted at the requested stage"
            );
            assert_eq!(
                location(root, ID).unwrap(),
                if phase.ends_with("before") {
                    before
                } else {
                    goal
                }
            );
            for _ in 0..2 {
                set_location(root, ID, goal).unwrap();
                assert_eq!(location(root, ID).unwrap(), goal);
            }
            set_location(root, ID, Location::Active).unwrap();
            let dir = transcript::sessions_dir(root);
            assert_eq!(
                fs::read(dir.join(format!("{ID}.jsonl"))).unwrap(),
                b"original transcript"
            );
            assert_eq!(
                fs::read(dir.join(format!("{ID}.files/data"))).unwrap(),
                b"synthetic attachment"
            );
            assert_eq!(
                fs::read(dir.join(format!("{ID}.events.jsonl"))).unwrap(),
                b"synthetic events"
            );
            assert!(archived_ids(root).unwrap().is_empty());
        }
    }

    // A forked child owns duplicates of descriptors until exec closes the
    // close-on-exec copies. Hold that window open using an explicit handshake;
    // there is no scheduling guess or retry.
    fn while_inherited<F, V>(when_locked: F, verify: V)
    where
        F: FnOnce(&mut dyn FnMut()),
        V: FnOnce(),
    {
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt as _;
        let (mut parent, child) = UnixStream::pair().unwrap();
        // Either side can fail before sending its byte. Bound both directions,
        // including the raw socket calls in the pre-exec child.
        let deadline = Some(std::time::Duration::from_secs(15));
        for socket in [&parent, &child] {
            socket.set_read_timeout(deadline).unwrap();
            socket.set_write_timeout(deadline).unwrap();
        }
        let parent_fd = parent.as_raw_fd();
        std::thread::scope(|scope| {
            let (start, started) = std::sync::mpsc::sync_channel(0);
            let subprocess = scope.spawn(move || {
                if started.recv().is_err() {
                    return;
                }
                let fd = child.as_raw_fd();
                // Re-exec the guarded fixture with no case set: it is a no-op
                // on both native platforms, without relying on a utility path.
                let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
                cmd.args([
                    "--exact",
                    "session_archive::tests::fork_inheritance_child_fixture",
                ])
                .env_remove("OMS_ARCHIVE_SYNTHETIC_FORK_CASE");
                // SAFETY: parent_fd and fd are distinct ends of the socket
                // pair, both live at fork. The pre-exec child closes only its
                // own inherited copy of the unused parent end, so a parent
                // failure can produce EOF rather than waiting for the timeout.
                // The parent retains its File ownership. The callback uses
                // only async-signal-safe close/read/write and OS error codes.
                unsafe {
                    cmd.pre_exec(move || {
                        if libc::close(parent_fd) != 0 {
                            return Err(io::Error::from_raw_os_error(libc::EIO));
                        }
                        if libc::write(fd, b"R".as_ptr().cast(), 1) != 1 {
                            return Err(io::Error::from_raw_os_error(libc::EIO));
                        }
                        let mut byte = 0u8;
                        if libc::read(fd, (&mut byte as *mut u8).cast(), 1) != 1 || byte != b'X' {
                            return Err(io::Error::from_raw_os_error(libc::EIO));
                        }
                        Ok(())
                    });
                }
                assert!(cmd.status().unwrap().success());
            });
            let mut start = Some(start);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                when_locked(&mut || {
                    start.take().unwrap().send(()).unwrap();
                    let mut ready = [0];
                    parent.read_exact(&mut ready).unwrap();
                    assert_eq!(&ready, b"R");
                });
                verify();
            }));
            // A failing assertion must not leave the pre-exec child blocked.
            if start.is_none() {
                let _ = parent.write_all(b"X");
            }
            drop(parent);
            drop(start);
            subprocess.join().unwrap();
            if let Err(err) = result {
                std::panic::resume_unwind(err);
            }
        });
    }

    fn check_exclusive_archive_gate_after_rename() {
        use std::cell::RefCell;
        let p = tempfile::tempdir().unwrap();
        let root = p.path();
        setup(root);
        let path = transcript::session_file_path(root, ID);
        while_inherited(
            |inherit| {
                let inherit = RefCell::new(inherit);
                commit(root, ID, Location::Archived, |phase| {
                    if phase == Boundary::AfterRename {
                        // A real different open must still be refused while the gate is held.
                        let e = set_location(root, ID, Location::Active).unwrap_err();
                        assert_eq!(e.to_string(), "another session operation is in progress");
                        let archived = transcript::sessions_dir(root)
                            .join(format!(".archived-{ID}.transcript"));
                        let other = fs::OpenOptions::new().write(true).open(archived).unwrap();
                        assert!(matches!(
                            other.try_lock(),
                            Err(std::fs::TryLockError::WouldBlock)
                        ));
                        inherit.borrow_mut()();
                    }
                })
                .unwrap();
            },
            || {
                assert_eq!(location(root, ID).unwrap(), Location::Archived);
                set_location(root, ID, Location::Active)
                    .expect("completed archive must release gate and inode");
            },
        );
        assert_eq!(fs::read(path).unwrap(), b"original transcript");
    }

    fn check_shared_archive_gate_after_active_guard_drop() {
        let p = tempfile::tempdir().unwrap();
        let root = p.path();
        setup(root);
        while_inherited(
            |inherit| {
                let guard = active_guard(root, ID).unwrap().unwrap();
                let e = set_location(root, ID, Location::Archived).unwrap_err();
                assert_eq!(e.to_string(), "another session operation is in progress");
                inherit();
                drop(guard);
            },
            || {
                set_location(root, ID, Location::Archived)
                    .expect("completed guard must release directory lease");
            },
        );
    }

    #[test]
    #[allow(
        clippy::exit,
        reason = "the parent must distinguish executing the exact isolated child test from an empty successful test selection"
    )]
    fn fork_inheritance_child_fixture() {
        let Ok(case) = std::env::var("OMS_ARCHIVE_SYNTHETIC_FORK_CASE") else {
            return;
        };
        match case.as_str() {
            "exclusive" => check_exclusive_archive_gate_after_rename(),
            "shared" => check_shared_archive_gate_after_active_guard_drop(),
            "active-and-conflicting" => {
                check_active_and_conflicting_sessions_are_never_overwritten();
            }
            _ => panic!("unknown synthetic lease case"),
        }
        std::process::exit(86);
    }

    fn run_in_isolated_test_process(case: &str) {
        // Exec first. Only the selected child test owns the later archive
        // handles: holding its pre-exec child cannot inherit descriptors
        // from other tests in the parallel main runner.
        use std::io::Read as _;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::process::Stdio;
        const MAX_OUTPUT: u64 = 16_384;
        let (report, child_output) = UnixStream::pair().unwrap();
        // Larger than both 15-second inner handshake deadlines. Reap the
        // dedicated process on every outcome, including a stuck fixture.
        report
            .set_read_timeout(Some(std::time::Duration::from_secs(40)))
            .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session_archive::tests::fork_inheritance_child_fixture",
                "--test-threads=1",
            ])
            .env("OMS_ARCHIVE_SYNTHETIC_FORK_CASE", case)
            .stdout(Stdio::from(OwnedFd::from(child_output)))
            .spawn()
            .unwrap();
        let mut output = Vec::new();
        let result = report.take(MAX_OUTPUT).read_to_end(&mut output);
        let completed = matches!(result, Ok(n) if (n as u64) < MAX_OUTPUT);
        if !completed {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        assert!(
            completed && status.code() == Some(86),
            "{case}: isolated lease fixture: {result:?}, {status}\n{}",
            String::from_utf8_lossy(&output)
        );
    }

    #[test]
    fn no_stale_exclusive_archive_gate_after_rename() {
        run_in_isolated_test_process("exclusive");
    }

    #[test]
    fn no_stale_shared_archive_gate_after_active_guard_drop() {
        run_in_isolated_test_process("shared");
    }

    #[test]
    fn active_and_conflicting_sessions_are_never_overwritten() {
        // Unlike the short-lived archive leases, a live transcript writer
        // intentionally retains its OS lock until every copy of the file
        // descriptor is closed. No concurrent test forks in this instance.
        run_in_isolated_test_process("active-and-conflicting");
    }
}

#[cfg(all(test, windows))]
mod windows_archive_primitives {
    // Private synthetic prerequisite only. Nothing here enables Windows
    // archive/restore, changes production sharing, or promises power-loss
    // durability. The names and roots below are restricted to the fixture.
    use super::*;
    use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
    use cap_std::fs::{File as CapFile, OpenOptions, OpenOptionsExt as _};
    use std::os::windows::io::AsRawHandle as _;
    use std::process::Command;
    use std::time::{Duration, Instant};
    use std::{ffi::c_void, fs, mem, ptr};
    use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, GENERIC_READ, HANDLE, NTSTATUS};
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeInformationByHandleW, DELETE, FILE_RENAME_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    const ID: &str = "0000000001000-feedface";
    const LOCK: &str = ".archive-fixture.lock";
    const SENTINEL: &str = ".archive-windows-fixture";
    const SENTINEL_BYTES: &[u8] = b"OMS synthetic Windows archive primitive fixture";
    const TRANSCRIPT: &[u8] = b"original transcript";
    const EVENTS: &[u8] = b"synthetic events";
    const ATTACHMENT: &[u8] = b"synthetic attachment";
    const ROOT_ENV: &str = "OMS_ARCHIVE_WINDOWS_SYNTHETIC_ROOT";
    const CASE_ENV: &str = "OMS_ARCHIVE_WINDOWS_SYNTHETIC_CASE";

    fn fixture() -> tempfile::TempDir {
        let temp = tempfile::Builder::new()
            .prefix("oms-archive-windows-fixture-")
            .tempdir()
            .unwrap();
        let root = temp.path();
        fs::write(root.join(SENTINEL), SENTINEL_BYTES).unwrap();
        let path = crate::transcript::sessions_dir(root);
        fs::create_dir_all(path.join(format!("{ID}.files"))).unwrap();
        fs::write(path.join(format!("{ID}.jsonl")), TRANSCRIPT).unwrap();
        fs::write(path.join(format!("{ID}.events.jsonl")), EVENTS).unwrap();
        fs::write(path.join(format!("{ID}.files/data")), ATTACHMENT).unwrap();
        fs::File::create_new(path.join(LOCK)).unwrap();
        temp
    }

    fn check_ntfs(dir: &Dir) {
        let mut filesystem = [0u16; 32];
        // SAFETY: a live directory handle and a fixed writable UTF-16
        // output buffer. Unused optional output pointers are null.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                dir.as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                filesystem.as_mut_ptr(),
                filesystem.len().try_into().unwrap(),
            )
        };
        assert_ne!(ok, 0, "filesystem identity: {}", io::Error::last_os_error());
        let end = filesystem.iter().position(|c| *c == 0).unwrap();
        let filesystem = String::from_utf16(&filesystem[..end]).unwrap();
        assert_eq!(filesystem, "NTFS");
        eprintln!(
            "Archive fixture host {}/{} filesystem: {filesystem}",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    }

    fn open_for_rename(dir: &Dir, name: &str) -> io::Result<CapFile> {
        let (active, archived) = names(ID).unwrap();
        assert!(name == active || name == archived);
        let mut options = OpenOptions::new();
        options
            .read(true)
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .follow(FollowSymlinks::No);
        let file = dir.open_with(name, &options)?;
        let metadata = file.metadata()?;
        assert!(metadata.is_file() && metadata.nlink() == 1);
        Ok(file)
    }

    // User-mode native ABI, private synthetic fixture only.
    #[repr(C)]
    union NativeIoStatus {
        status: NTSTATUS,
        pointer: *mut c_void,
    }

    #[repr(C)]
    struct NativeIoStatusBlock {
        status: NativeIoStatus,
        information: usize,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationFile(
            file: HANDLE,
            iosb: *mut NativeIoStatusBlock,
            info: *mut c_void,
            length: u32,
            class: i32,
        ) -> NTSTATUS;
        fn NtSetInformationFile(
            file: HANDLE,
            iosb: *mut NativeIoStatusBlock,
            info: *mut c_void,
            length: u32,
            class: i32,
        ) -> NTSTATUS;
        fn RtlNtStatusToDosError(status: NTSTATUS) -> u32;
    }

    fn empty_iosb() -> NativeIoStatusBlock {
        NativeIoStatusBlock {
            status: NativeIoStatus {
                pointer: ptr::null_mut(),
            },
            information: 0,
        }
    }

    fn completed_native_status(status: NTSTATUS) -> io::Result<()> {
        // A pending operation can still retain caller buffers. Abort this
        // isolated test process instead of unwinding or releasing them.
        if status == 0x103 {
            std::process::abort();
        }
        if status != 0 {
            eprintln!("Native archive NTSTATUS: 0x{:08x}", status as u32);
            // SAFETY: a scalar NTSTATUS argument, no pointer or I/O lifetime.
            let code = unsafe { RtlNtStatusToDosError(status) };
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        Ok(())
    }

    fn require_synchronous(source: &CapFile) -> io::Result<()> {
        const FILE_MODE_INFORMATION: i32 = 16;
        let mut iosb = empty_iosb();
        let mut mode = 0u32;
        // SAFETY: FILE_MODE_INFORMATION is one ULONG, with a live output
        // status block. Pending is fatal before buffers can be released.
        let status = unsafe {
            NtQueryInformationFile(
                source.as_raw_handle(),
                &mut iosb,
                ptr::addr_of_mut!(mode).cast(),
                mem::size_of::<u32>().try_into().unwrap(),
                FILE_MODE_INFORMATION,
            )
        };
        completed_native_status(status)?;
        assert_eq!(iosb.information, mem::size_of::<u32>());
        assert!(matches!(mode & (0x10 | 0x20), 0x10 | 0x20));
        eprintln!("Native archive source file mode: 0x{mode:08x}");
        Ok(())
    }

    fn rename_noreplace(dir: &Dir, source: &CapFile, target: &str) -> io::Result<()> {
        const FILE_RENAME_INFORMATION: i32 = 10;
        let (active, archived) = names(ID).unwrap();
        let old = if target == active {
            &archived
        } else {
            assert_eq!(target, archived);
            &active
        };
        assert_eq!(file_stamp(&source.metadata()?), transcript_stamp(dir, old));
        require_synchronous(source)?;
        let name = target.encode_utf16().collect::<Vec<_>>();
        // Native FILE_RENAME_INFORMATION class 10 uses the same fixed
        // members as FILE_RENAME_INFO. NULL RootDirectory plus a simple
        // leaf means rename within the actual source's parent directory.
        let offset = mem::offset_of!(FILE_RENAME_INFO, FileName);
        let bytes = name.len() * mem::size_of::<u16>();
        let fixed = mem::size_of::<FILE_RENAME_INFO>();
        let buffer_bytes = fixed + bytes + mem::size_of::<u16>();
        assert!(offset + bytes + mem::size_of::<u16>() <= buffer_bytes);
        assert!(mem::align_of::<u64>() >= mem::align_of::<FILE_RENAME_INFO>());
        let mut storage = vec![0u64; buffer_bytes.div_ceil(mem::size_of::<u64>())];
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        let mut iosb = empty_iosb();
        // SAFETY: both live handles and the exact source identity were
        // checked. The aligned zeroed buffer covers the structure and
        // name, with no overwrite flag, stream, separator, or ambient path.
        // Source mode is synchronous; unexpected pending aborts the fixture.
        let status = unsafe {
            ptr::addr_of_mut!((*info).RootDirectory).write(ptr::null_mut());
            ptr::addr_of_mut!((*info).FileNameLength).write(bytes.try_into().unwrap());
            ptr::copy_nonoverlapping(
                name.as_ptr(),
                storage.as_mut_ptr().cast::<u8>().add(offset).cast::<u16>(),
                name.len(),
            );
            NtSetInformationFile(
                source.as_raw_handle(),
                &mut iosb,
                info.cast(),
                buffer_bytes.try_into().unwrap(),
                FILE_RENAME_INFORMATION,
            )
        };
        completed_native_status(status)
    }

    fn file_stamp(m: &cap_std::fs::Metadata) -> (u64, u64, cap_std::time::SystemTime) {
        assert!(m.is_file() && m.nlink() == 1);
        (m.dev(), m.ino(), m.modified().unwrap())
    }

    fn transcript_stamp(dir: &Dir, name: &str) -> (u64, u64, cap_std::time::SystemTime) {
        file_stamp(&dir.symlink_metadata(name).unwrap())
    }

    #[test]
    fn native_windows_relative_rename_preserves_identity_and_never_replaces() {
        let temp = fixture();
        let root = temp.path();
        let dir = sessions(root).unwrap();
        check_ntfs(&dir);
        let (active, archived) = names(ID).unwrap();
        let original = transcript_stamp(&dir, &active);
        let path = crate::transcript::sessions_dir(root);

        // The real public archive path is still explicitly unsupported.
        assert_eq!(
            set_location(root, ID, Location::Archived)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );

        fs::write(path.join(&archived), b"independent destination").unwrap();
        let conflict = transcript_stamp(&dir, &archived);
        let held = open_for_rename(&dir, &active).unwrap();
        assert_eq!(file_stamp(&held.metadata().unwrap()), original);
        let error = rename_noreplace(&dir, &held, &archived).unwrap_err();
        eprintln!("native no-replace collision: {error}");
        drop(held);
        assert_eq!(fs::read(path.join(&active)).unwrap(), TRANSCRIPT);
        assert_eq!(
            fs::read(path.join(&archived)).unwrap(),
            b"independent destination"
        );
        assert_eq!(transcript_stamp(&dir, &active), original);
        assert_eq!(transcript_stamp(&dir, &archived), conflict);
        // Remove only the intentionally created conflicting fixture leaf.
        // The exact same API/target must now work, so a permanently invalid
        // request cannot pass merely by failing on the collision.
        fs::remove_file(path.join(&archived)).unwrap();
        let held = open_for_rename(&dir, &active).unwrap();
        assert_eq!(file_stamp(&held.metadata().unwrap()), original);
        rename_noreplace(&dir, &held, &archived).unwrap();
        drop(held);
        assert_eq!(location(root, ID).unwrap(), Location::Archived);
        assert_eq!(fs::read(path.join(&archived)).unwrap(), TRANSCRIPT);
        assert_eq!(transcript_stamp(&dir, &archived), original);

        let held = open_for_rename(&dir, &archived).unwrap();
        assert_eq!(file_stamp(&held.metadata().unwrap()), original);
        rename_noreplace(&dir, &held, &active).unwrap();
        drop(held);
        assert_eq!(location(root, ID).unwrap(), Location::Active);
        assert_eq!(fs::read(path.join(&active)).unwrap(), TRANSCRIPT);
        assert_eq!(transcript_stamp(&dir, &active), original);
        assert_eq!(
            fs::read(path.join(format!("{ID}.events.jsonl"))).unwrap(),
            EVENTS
        );
        assert_eq!(
            fs::read(path.join(format!("{ID}.files/data"))).unwrap(),
            ATTACHMENT
        );
    }

    fn gate_file(dir: &Dir) -> fs::File {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .follow(FollowSymlinks::No);
        let file = dir.open_with(LOCK, &options).unwrap();
        let metadata = file.metadata().unwrap();
        assert!(metadata.is_file() && metadata.nlink() == 1);
        file.into_std()
    }

    fn delete_capable_gate(dir: &Dir) -> io::Result<CapFile> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .follow(FollowSymlinks::No);
        dir.open_with(LOCK, &options)
    }

    // A distinct exact child exercises Windows locks and sharing through
    // independently opened handles. It cannot count as success by returning
    // from an unmatched test filter or by merely opening the test harness.
    #[test]
    #[ignore = "only the bounded synthetic parent launches this child"]
    #[allow(
        clippy::exit,
        reason = "the parent requires the exact fixture exit marker"
    )]
    fn native_windows_archive_child() {
        let root = std::path::PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        assert!(root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("oms-archive-windows-fixture-")));
        assert_eq!(fs::read(root.join(SENTINEL)).unwrap(), SENTINEL_BYTES);
        let dir = sessions(&root).unwrap();
        check_ntfs(&dir);
        match std::env::var(CASE_ENV).unwrap().as_str() {
            "shared-held" => {
                let own = gate_file(&dir);
                own.try_lock_shared().unwrap();
                own.unlock().unwrap();
                assert!(matches!(own.try_lock(), Err(fs::TryLockError::WouldBlock)));
            }
            "exclusive-held" => {
                let own = gate_file(&dir);
                assert!(matches!(
                    own.try_lock_shared(),
                    Err(fs::TryLockError::WouldBlock)
                ));
                assert!(matches!(own.try_lock(), Err(fs::TryLockError::WouldBlock)));
            }
            "released" => {
                let own = gate_file(&dir);
                own.try_lock().unwrap();
                own.unlock().unwrap();
            }
            "writer-held" => {
                let (active, _) = names(ID).unwrap();
                let error = open_for_rename(&dir, &active).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION as i32));
            }
            "archive-held" => {
                assert!(matches!(
                    crate::transcript::Transcript::try_open(&root, ID),
                    Err(fs::TryLockError::WouldBlock)
                ));
            }
            "writer-released" => {
                drop(crate::transcript::Transcript::try_open(&root, ID).unwrap());
            }
            phase @ ("archive-before" | "archive-after" | "restore-before" | "restore-after") => {
                let gate = gate_file(&dir);
                gate.try_lock().unwrap();
                let (active, archived) = names(ID).unwrap();
                let (before, source, target) = if phase.starts_with("archive") {
                    (Location::Active, active, archived)
                } else {
                    (Location::Archived, archived, active)
                };
                assert_eq!(location(&root, ID).unwrap(), before);
                let held = open_for_rename(&dir, &source).unwrap();
                if phase.ends_with("after") {
                    rename_noreplace(&dir, &held, &target).unwrap();
                }
                // Abrupt synthetic interruption at a real primitive boundary,
                // before either handle is dropped or its gate unlocked.
                let _ = std::hint::black_box((&gate, &held));
                std::process::exit(86);
            }
            _ => panic!("unknown fixture case"),
        }
        std::process::exit(86);
    }

    fn run_child(root: &Path, case: &str) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session_archive::windows_archive_primitives::native_windows_archive_child",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(ROOT_ENV, root)
            .env(CASE_ENV, case)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert_eq!(status.code(), Some(86), "{case}: exact child {status}");
                    eprintln!("Windows archive primitive child {case}: exact exit 86");
                    return;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                outcome => {
                    // Only the child owned by this fixture may be stopped;
                    // no name/PID scanning or external process is involved.
                    let kill = child.kill();
                    let cleanup_deadline = Instant::now() + Duration::from_secs(10);
                    loop {
                        match child.try_wait() {
                            Ok(None) if Instant::now() < cleanup_deadline => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            cleanup => panic!(
                                "{case}: child did not finish cleanly: {outcome:?}; kill {kill:?}; \
                                 final reap observation {cleanup:?}"
                            ),
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn native_windows_regular_gate_and_writer_sharing_are_cross_process() {
        let temp = fixture();
        let root = temp.path();
        let dir = sessions(root).unwrap();
        check_ntfs(&dir);
        let gate = gate_file(&dir);
        gate.try_lock_shared().unwrap();
        run_child(root, "shared-held");
        gate.unlock().unwrap();
        gate.try_lock().unwrap();
        run_child(root, "exclusive-held");
        gate.unlock().unwrap();
        run_child(root, "released");
        // A held gate must prevent another DELETE-capable open, even after
        // releasing its byte lock; after close the same open must succeed.
        assert_eq!(
            delete_capable_gate(&dir).unwrap_err().raw_os_error(),
            Some(ERROR_SHARING_VIOLATION as i32)
        );
        drop(gate);
        drop(delete_capable_gate(&dir).unwrap());

        let owner = crate::transcript::Transcript::try_open(root, ID).unwrap();
        run_child(root, "writer-held");
        drop(owner);
        let (active, _) = names(ID).unwrap();
        let held = open_for_rename(&dir, &active).unwrap();
        run_child(root, "archive-held");
        drop(held);
        run_child(root, "writer-released");
        assert_eq!(location(root, ID).unwrap(), Location::Active);
        assert_eq!(
            fs::read(crate::transcript::session_file_path(root, ID)).unwrap(),
            TRANSCRIPT
        );
    }

    #[test]
    fn native_windows_primitive_interruption_has_one_namespace_entry() {
        for phase in [
            "archive-before",
            "archive-after",
            "restore-before",
            "restore-after",
        ] {
            let temp = fixture();
            let root = temp.path();
            let dir = sessions(root).unwrap();
            check_ntfs(&dir);
            let (active, archived) = names(ID).unwrap();
            let original = transcript_stamp(&dir, &active);
            let restore = phase.starts_with("restore");
            if restore {
                let held = open_for_rename(&dir, &active).unwrap();
                rename_noreplace(&dir, &held, &archived).unwrap();
            }
            run_child(root, phase);
            let is_archived = if restore {
                phase.ends_with("before")
            } else {
                phase.ends_with("after")
            };
            let expected = if is_archived {
                Location::Archived
            } else {
                Location::Active
            };
            assert_eq!(location(root, ID).unwrap(), expected);
            // Process exit, not a timing retry, must release the gate.
            // This deliberately says nothing about power-loss persistence.
            let gate = gate_file(&dir);
            gate.try_lock().unwrap();
            gate.unlock().unwrap();
            if is_archived {
                let held = open_for_rename(&dir, &archived).unwrap();
                rename_noreplace(&dir, &held, &active).unwrap();
            }
            let path = crate::transcript::sessions_dir(root);
            assert_eq!(location(root, ID).unwrap(), Location::Active);
            assert_eq!(transcript_stamp(&dir, &active), original);
            assert_eq!(fs::read(path.join(&active)).unwrap(), TRANSCRIPT);
            assert_eq!(
                fs::read(path.join(format!("{ID}.events.jsonl"))).unwrap(),
                EVENTS
            );
            assert_eq!(
                fs::read(path.join(format!("{ID}.files/data"))).unwrap(),
                ATTACHMENT
            );
        }
    }
}
