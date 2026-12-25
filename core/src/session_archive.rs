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
mod windows_disposition_prerequisite {
    // Independent synthetic primitive proof only. The production archive
    // operation remains Unsupported; this is not recursive session cleanup.
    use super::*;
    use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
    use cap_std::fs::{
        File as CapFile, MetadataExt as WindowsMetadataExt, OpenOptions, OpenOptionsExt as _,
    };
    use std::os::windows::io::AsRawHandle as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use std::{fs, mem, ptr};
    use windows_sys::Wdk::Storage::FileSystem::{
        FileDispositionInformation, FileModeInformation, NtQueryInformationFile,
        NtSetInformationFile, FILE_DISPOSITION_INFORMATION, FILE_MODE_INFORMATION,
    };
    use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, GENERIC_READ, NTSTATUS};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, GetVolumeInformationByHandleW, DELETE,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_NAME_OPENED, FILE_SHARE_READ, FILE_SHARE_WRITE,
        VOLUME_NAME_GUID,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    const ID: &str = "0000000001000-feedface";
    const LEAF: &str = "0000000001000-feedface.jsonl";
    const EVENTS: &str = "0000000001000-feedface.events.jsonl";
    const ATTACHMENT: &str = "0000000001000-feedface.files";
    const GATE: &str = ".disposition-fixture.lock";
    const CHILD: &str = "OMS_ARCHIVE_DISPOSITION_SYNTHETIC_CHILD";

    fn require_local_ntfs(dir: &Dir) -> io::Result<()> {
        let mut filesystem = [0u16; 32];
        // SAFETY: held handle, bounded UTF-16 output; unused pointers null.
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
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let end = filesystem.iter().position(|c| *c == 0).unwrap();
        if &filesystem[..end] != "NTFS".encode_utf16().collect::<Vec<_>>().as_slice() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let mut path = vec![0u16; 32768];
        // SAFETY: held handle and live bounded output. The returned name is
        // classification evidence only, never used for accessing a file.
        let count = unsafe {
            GetFinalPathNameByHandleW(
                dir.as_raw_handle(),
                path.as_mut_ptr(),
                path.len().try_into().unwrap(),
                FILE_NAME_OPENED | VOLUME_NAME_GUID,
            )
        } as usize;
        if count == 0 {
            return Err(io::Error::last_os_error());
        }
        if count >= path.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let name = String::from_utf16(&path[..count]).map_err(|_| io::ErrorKind::InvalidData)?;
        let Some((guid, _)) = name
            .strip_prefix(r"\\?\Volume{")
            .and_then(|rest| rest.split_once(r"}\"))
        else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if guid.len() != 36
            || !guid.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        eprintln!(
            "Disposition fixture host {}/{} local GUID NTFS",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        Ok(())
    }

    fn stamp(m: &cap_std::fs::Metadata) -> io::Result<(u64, u64, cap_std::time::SystemTime)> {
        if !m.is_file()
            || m.nlink() != 1
            || WindowsMetadataExt::file_attributes(m) & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((m.dev(), m.ino(), m.modified()?))
    }

    fn named_stamp(dir: &Dir, leaf: &str) -> io::Result<(u64, u64, cap_std::time::SystemTime)> {
        stamp(&dir.symlink_metadata(leaf)?)
    }

    fn open_exact(dir: &Dir, leaf: &str) -> io::Result<CapFile> {
        assert_eq!(leaf, LEAF);
        let before = named_stamp(dir, leaf)?;
        if before.0 != dir.dir_metadata()?.dev() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut opt = OpenOptions::new();
        opt.read(true)
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .follow(FollowSymlinks::No);
        let source = dir.open_with(leaf, &opt)?;
        if stamp(&source.metadata()?)? != before || named_stamp(dir, leaf)? != before {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(source)
    }

    fn require_completed(status: NTSTATUS) -> bool {
        // This code runs only in a bounded, isolated synthetic child.
        // Unexpected pending may still reference its buffers: never unwind.
        if status == 0x103 {
            std::process::abort();
        }
        eprintln!(
            "Disposition fixture native NTSTATUS: 0x{:08x}",
            status as u32
        );
        status == 0
    }

    fn delete_exact(source: CapFile) {
        let mut iosb = IO_STATUS_BLOCK::default();
        let mut mode = FILE_MODE_INFORMATION::default();
        // SAFETY: exact typed output and live source. Pending is fatal to
        // this isolated child, before stack buffers can be reclaimed.
        let status = unsafe {
            NtQueryInformationFile(
                source.as_raw_handle(),
                &mut iosb,
                ptr::addr_of_mut!(mode).cast(),
                mem::size_of_val(&mode).try_into().unwrap(),
                FileModeInformation,
            )
        };
        assert!(require_completed(status));
        assert_eq!(iosb.Information, mem::size_of_val(&mode));
        assert_eq!(mode.Mode & (0x10 | 0x20), 0x20);
        let mut iosb = IO_STATUS_BLOCK::default();
        let disposition = FILE_DISPOSITION_INFORMATION { DeleteFile: true };
        assert_eq!(mem::size_of_val(&disposition), 1);
        // SAFETY: the caller owns the validated exact source with DELETE;
        // typed buffer remains live until completion. No target pathname.
        let status = unsafe {
            NtSetInformationFile(
                source.as_raw_handle(),
                &mut iosb,
                ptr::addr_of!(disposition).cast(),
                mem::size_of_val(&disposition).try_into().unwrap(),
                FileDispositionInformation,
            )
        };
        assert!(require_completed(status));
        // The documented only legal next operation on this handle is close.
        drop(source);
    }

    #[test]
    #[ignore = "run only by the bounded exact synthetic parent"]
    #[allow(clippy::exit, reason = "exact isolated child completion witness")]
    fn exact_disposition_child() {
        assert_eq!(std::env::var(CHILD).as_deref(), Ok("1"));
        // No external root argument is accepted. The child creates all its
        // own fixture contents. The ambient setup is not a production proof.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = crate::transcript::sessions_dir(root);
        fs::create_dir_all(path.join(ATTACHMENT)).unwrap();
        fs::write(path.join(LEAF), b"synthetic transcript").unwrap();
        fs::write(path.join(EVENTS), b"synthetic events").unwrap();
        fs::write(path.join(ATTACHMENT).join("data"), b"synthetic attachment").unwrap();
        fs::write(path.join("independent"), b"independent").unwrap();
        fs::File::create_new(path.join(GATE)).unwrap();
        let dir = sessions(root).unwrap();
        require_local_ntfs(&dir).unwrap();
        let original = named_stamp(&dir, LEAF).unwrap();
        let independent = named_stamp(&dir, "independent").unwrap();

        // Existing real Windows writer sharing is tested, not a fabricated
        // error. The synthetic gate is exclusive before the deletion probe.
        let writer = crate::transcript::Transcript::try_open(root, ID).unwrap();
        let mut gate_opt = OpenOptions::new();
        gate_opt
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .follow(FollowSymlinks::No);
        let gate = dir.open_with(GATE, &gate_opt).unwrap();
        assert_eq!(
            stamp(&gate.metadata().unwrap()).unwrap(),
            named_stamp(&dir, GATE).unwrap()
        );
        let gate = gate.into_std();
        gate.try_lock().unwrap();
        let lease = ScopedLock(gate);
        let err = open_exact(&dir, LEAF).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(ERROR_SHARING_VIOLATION as i32));
        assert_eq!(named_stamp(&dir, LEAF).unwrap(), original);
        assert_eq!(fs::read(path.join(EVENTS)).unwrap(), b"synthetic events");
        assert_eq!(
            fs::read(path.join(ATTACHMENT).join("data")).unwrap(),
            b"synthetic attachment"
        );
        eprintln!("Disposition fixture writer refusal before companion changes");
        drop(writer);

        // Hard-link aliases are not private files. Refusal must leave both
        // names and their bytes untouched.
        fs::hard_link(path.join(LEAF), path.join("alias")).unwrap();
        assert_eq!(
            open_exact(&dir, LEAF).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            fs::read(path.join("alias")).unwrap(),
            b"synthetic transcript"
        );
        fs::remove_file(path.join("alias")).unwrap(); // fixture setup/control only
        assert_eq!(named_stamp(&dir, LEAF).unwrap(), original);

        // Test the reparse refusal with the very same name. This is a
        // synthetic fixture transformation, not a proposed production move.
        fs::rename(path.join(LEAF), path.join("saved")).unwrap();
        std::os::windows::fs::symlink_file(path.join("independent"), path.join(LEAF)).unwrap();
        assert!(dir.symlink_metadata(LEAF).unwrap().is_symlink());
        assert_eq!(
            open_exact(&dir, LEAF).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(named_stamp(&dir, "independent").unwrap(), independent);
        fs::remove_file(path.join(LEAF)).unwrap(); // remove fixture link, not target
        fs::rename(path.join("saved"), path.join(LEAF)).unwrap();
        assert_eq!(named_stamp(&dir, LEAF).unwrap(), original);
        eprintln!("Disposition fixture alias/reparse refusal");

        let source = open_exact(&dir, LEAF).unwrap();
        assert_eq!(stamp(&source.metadata().unwrap()).unwrap(), original);
        delete_exact(source);
        assert_eq!(
            dir.symlink_metadata(LEAF).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(named_stamp(&dir, "independent").unwrap(), independent);
        assert_eq!(fs::read(path.join("independent")).unwrap(), b"independent");
        assert_eq!(fs::read(path.join(EVENTS)).unwrap(), b"synthetic events");
        assert_eq!(
            fs::read(path.join(ATTACHMENT).join("data")).unwrap(),
            b"synthetic attachment"
        );
        assert_eq!(
            set_location(root, ID, Location::Archived)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        eprintln!(
            "Disposition fixture exact deletion; all companions and unrelated file preserved"
        );
        drop(lease);
        drop(dir);
        temp.close().unwrap();
        std::process::exit(86);
    }

    #[test]
    fn native_exact_disposition_isolated() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session_archive::windows_disposition_prerequisite::exact_disposition_child",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert_eq!(status.code(), Some(86), "exact child completion");
                    eprintln!("Windows disposition prerequisite child: exact exit 86");
                    break;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                outcome => {
                    // Only this child is owned by the fixture. Never block
                    // indefinitely in wait after a failed termination request.
                    let kill = child.kill();
                    let cleanup_deadline = Instant::now() + Duration::from_secs(10);
                    loop {
                        match child.try_wait() {
                            Ok(None) if Instant::now() < cleanup_deadline => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            cleanup => panic!(
                                "synthetic disposition child failed or timed out: {outcome:?}; kill {kill:?}; final reap observation {cleanup:?}"
                            ),
                        }
                    }
                }
            }
        }
    }
}
