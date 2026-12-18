//! Atomic replacement of trusted application-state files. Workspace writes use
//! the separate, permission-preserving, directory-confined path in `pathutils`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;

/// Replace ordinary application state using an exclusive, unique sibling.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path names no file",
        ));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let nonce: u64 = rand::random();
    let temporary = path.with_file_name(format!(".oms-{nonce:016x}.tmp"));
    stage_and_replace(path, &temporary, contents, OpenOptions::new())
}

/// Use the caller's policy-protected staging sibling, created owner-only on
/// Unix. The caller holds the vault lock and removes any stale staging entry.
#[cfg(any(not(feature = "keychain"), test))]
pub fn write_atomic_private(path: &Path, staging: &Path, contents: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut options = OpenOptions::new();
        options.mode(0o600);
        options
    };
    #[cfg(not(unix))]
    let options = OpenOptions::new();
    stage_and_replace(path, staging, contents, options)
}

fn stage_and_replace(
    path: &Path,
    staging: &Path,
    contents: &[u8],
    mut options: OpenOptions,
) -> io::Result<()> {
    // Cleanup owns this entry only after exclusive creation succeeds.
    let mut file = options.write(true).create_new(true).open(staging)?;
    let result = (|| {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(staging, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(staging);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_whole_file_in_new_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/state");
        write_atomic(&path, b"first").unwrap();
        let old = dir.path().join("old");
        fs::hard_link(&path, &old).unwrap();
        write_atomic(&path, b"next").unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"first");
        assert_eq!(fs::read(&path).unwrap(), b"next");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn failed_rename_cleans_only_its_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("occupied");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("kept"), b"kept").unwrap();
        assert!(write_atomic(&path, b"unused").is_err());
        assert_eq!(fs::read(path.join("kept")).unwrap(), b"kept");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn exclusive_creation_leaves_existing_entries_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let staging = dir.path().join("staging");
        fs::write(&path, b"old").unwrap();
        fs::write(&staging, b"unrelated").unwrap();
        assert!(write_atomic_private(&path, &staging, b"new").is_err());
        assert_eq!(fs::read(&staging).unwrap(), b"unrelated");
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn private_replacement_does_not_inherit_a_wider_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let staging = dir.path().join("staging");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_atomic_private(&path, &staging, b"new").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(!staging.exists());
    }
}
