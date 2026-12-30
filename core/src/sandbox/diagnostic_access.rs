//! Effective access checks for the diagnostics-only installed-resource plan.
//! No user content is loaded and a successful mode stat is not an access test.
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

pub fn effective_executable(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(p) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: p is a valid NUL-terminated absolute pathname for this call.
    path.is_absolute()
        && unsafe { libc::faccessat(libc::AT_FDCWD, p.as_ptr(), libc::X_OK, libc::AT_EACCESS) } == 0
}
fn same(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.mode() == b.mode()
        && a.uid() == b.uid()
        && a.gid() == b.gid()
        && a.nlink() == b.nlink()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}
#[cfg(target_os = "linux")]
pub(super) fn readable_held(file: &File) -> io::Result<File> {
    use std::os::fd::AsRawFd as _;
    // The sole tolerated final link is the kernel mapping for this owned
    // O_PATH descriptor; never supplied by a project, environment or caller.
    let path = std::path::PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    readable_resource(&path, &file.metadata()?, true)
}
fn readable_resource(path: &Path, expected: &Metadata, held: bool) -> io::Result<File> {
    let flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags | if held { 0 } else { libc::O_NOFOLLOW })
        .open(path)?;
    let actual = file.metadata()?;
    if !actual.is_file() || !same(expected, &actual) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "installed reference changed",
        ));
    }
    Ok(file)
}
#[cfg(target_os = "macos")]
pub(super) fn mac_controlled(path: &Path, m: &Metadata) -> bool {
    if m.is_file() {
        return readable_resource(path, m, false)
            .is_ok_and(|f| crate::pathutils::diagnostic_mode_only(&f).is_ok());
    }
    if !m.is_dir() {
        return false;
    }
    // O_EVTONLY binds the directory for metadata. No enumeration or read
    // of root directory data is authorized in the parent or the peer.
    let Ok(dir) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_DIRECTORY)
        .open(path)
    else {
        return false;
    };
    dir.metadata().is_ok_and(|now| same(m, &now))
        && crate::pathutils::diagnostic_mode_only(&dir).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_requires_positive_mode_only_evidence_on_the_held_resource() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("harmless-reference");
        std::fs::write(&file, b"public test only").unwrap();
        assert!(mac_controlled(&file, &file.metadata().unwrap()));
        // Even a read-only harmless additional ACE is outside this bounded
        // trust contract. The metadata belongs only to the temporary fixture.
        assert!(std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow read"])
            .arg(&file)
            .status()
            .unwrap()
            .success());
        assert!(!mac_controlled(&file, &file.metadata().unwrap()));
    }
    #[test]
    fn installed_access_checks_use_current_permissions_and_exact_identity() {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("sample");
        std::fs::write(&path, b"public test only").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!effective_executable(&path));
        let before = path.metadata().unwrap();
        assert!(readable_resource(&path, &before, false).is_ok());
        let replacement = work.path().join("replacement");
        std::fs::write(&replacement, b"public second").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(readable_resource(&path, &before, false).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o0)).unwrap();
        // The formal jobs and ordinary developer accounts run unprivileged.
        // SAFETY: geteuid reads this process's effective identity only.
        if unsafe { libc::geteuid() } != 0 {
            assert!(readable_resource(&path, &path.metadata().unwrap(), false).is_err());
        }
    }
}
