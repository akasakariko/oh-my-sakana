//! The default staging policy belongs to the workspace that owns the records.
//! Never modify Git metadata or edit a project-maintained ignore file.
use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;

use crate::constants::path::SAKANA_DIR;

// Root the patterns: a skill can ship its own sessions/ or history.jsonl.
const RULES: &[u8] = b"/.gitignore\n/sessions/\n/history.jsonl\n/relocation/\n";

pub(crate) fn protect_workspace_records(cwd: &Path) {
    if let Err(error) = install(cwd) {
        super::diagnostic(format_args!(
            "oms: could not install .sakana/.gitignore: {error}; check git status before committing"
        ));
    }
}

fn install(cwd: &Path) -> io::Result<()> {
    let dir =
        Dir::open_ambient_dir(cwd, cap_std::ambient_authority())?.open_dir_nofollow(SAKANA_DIR)?;
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    match dir.open_with(".gitignore", &options) {
        Ok(mut file) => file.write_all(RULES),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if dir.symlink_metadata(".gitignore")?.is_file() {
                Ok(()) // The project's file, even if empty, is authoritative.
            } else {
                Err(io::Error::other(".gitignore is not a regular file"))
            }
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_local_rules_are_never_rewritten() {
        let temp = tempfile::tempdir().unwrap();
        let records = temp.path().join(SAKANA_DIR);
        std::fs::create_dir(&records).unwrap();
        let path = records.join(".gitignore");
        std::fs::write(&path, b"# project-owned\r\n/local-data/").unwrap();
        install(temp.path()).unwrap();
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"# project-owned\r\n/local-data/"
        );
    }

    // An existing writable sessions/ still works if its parent became read-only.
    #[cfg(unix)]
    #[test]
    fn read_only_parent_does_not_block_a_writable_session() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let records = temp.path().join(SAKANA_DIR);
        std::fs::create_dir_all(records.join("sessions")).unwrap();
        let original = records.metadata().unwrap().permissions();
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = install(temp.path());
        let transcript = super::super::Transcript::open(temp.path(), "fixture");
        std::fs::set_permissions(&records, original).unwrap();
        // A privileged test process can still write in a mode-0555 directory.
        if let Err(error) = result {
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(!records.join(".gitignore").exists());
        }
        assert!(transcript.sync());
    }

    #[test]
    fn an_unwritable_ignore_target_does_not_disable_transcripts() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".sakana/.gitignore")).unwrap();
        assert!(install(temp.path()).is_err());
        let transcript = super::super::Transcript::open(temp.path(), "fixture");
        assert!(transcript.path().is_file());
        assert!(transcript.sync());
    }
}
