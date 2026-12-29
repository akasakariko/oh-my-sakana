//! The default staging policy belongs to the workspace that owns the records.
//! Never modify Git metadata or edit a project-maintained ignore file.
use cap_fs_ext::{DirExt as _, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;

use crate::constants::path::SAKANA_DIR;

// Root the patterns: a skill can ship its own sessions/ or history.jsonl.
const RULES: &[u8] =
    b"/.gitignore\n/sessions/\n/history.jsonl\n/relocation/\n/.oms-gitignore-*.tmp\n";

/// Install the default Git staging rules without replacing project rules.
pub fn protect_workspace_records(cwd: &Path) {
    if let Err(error) = install(cwd) {
        super::diagnostic(format_args!(
            "oms: could not install .sakana/.gitignore: {error}; check git status before committing"
        ));
    }
}

fn install(cwd: &Path) -> io::Result<()> {
    install_with(cwd, |file| file.write_all(RULES))
}

fn install_with(
    cwd: &Path,
    write: impl FnOnce(&mut cap_std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let dir =
        Dir::open_ambient_dir(cwd, cap_std::ambient_authority())?.open_dir_nofollow(SAKANA_DIR)?;
    if existing(&dir)? {
        return Ok(());
    }

    // Publish a complete inode without replacing a concurrent project file.
    // On filesystems without hard links we warn, never fall back to overwriting.
    let name = format!(".oms-gitignore-{:032x}.tmp", rand::random::<u128>());
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    let mut file = dir.open_with(&name, &options)?;
    let identity = file.metadata()?;
    let stage_unchanged = || -> io::Result<bool> {
        let named = dir.symlink_metadata(&name)?;
        Ok(named.is_file() && named.dev() == identity.dev() && named.ino() == identity.ino())
    };
    let result = (|| {
        write(&mut file)?;
        file.sync_all()?;
        if !stage_unchanged()? {
            return Err(io::Error::other("staging file changed"));
        }
        match dir.hard_link(&name, &dir, ".gitignore") {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && existing(&dir)? => Ok(()),
            result => result,
        }
    })();
    // Never remove an existing ignore file, an unknown sibling, or stale
    // files from a different operation. A crash can leave only rule text here.
    if stage_unchanged().unwrap_or(false) {
        let cleanup = dir.remove_file(&name);
        result.and(cleanup)
    } else {
        result
    }
}

fn existing(dir: &Dir) -> io::Result<bool> {
    match dir.symlink_metadata(".gitignore") {
        Ok(meta) if meta.is_file() => Ok(true), // Even an empty project file is authoritative.
        Ok(_) => Err(io::Error::other(".gitignore is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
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
        std::fs::create_dir_all(&records).unwrap();
        let path = records.join(".gitignore");
        std::fs::write(&path, b"# project-owned\r\n/local-data/").unwrap();
        install(temp.path()).unwrap();
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"# project-owned\r\n/local-data/"
        );
    }

    #[test]
    fn a_project_file_created_during_staging_wins() {
        let temp = tempfile::tempdir().unwrap();
        let records = temp.path().join(SAKANA_DIR);
        std::fs::create_dir_all(&records).unwrap();
        let final_path = records.join(".gitignore");
        install_with(temp.path(), |file| {
            file.write_all(RULES)?;
            std::fs::write(&final_path, b"# project wins\n")
        })
        .unwrap();
        assert_eq!(std::fs::read(final_path).unwrap(), b"# project wins\n");
        assert_eq!(std::fs::read_dir(records).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_short_write_can_retry_without_staging_session_records() {
        use std::process::Command;
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("project");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let records = work.join(SAKANA_DIR);
        std::fs::create_dir_all(&records).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", &home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "core.excludesFile=/dev/null"])
                .args(args)
                .current_dir(&work)
                .output()
                .unwrap();
            assert!(result.status.success(), "{:?}", result.stderr);
            result.stdout
        };
        git(&["init", "-q", "--template="]);
        std::fs::write(records.join("config.toml"), b"# shared\n").unwrap();
        let error = install_with(&work, |file| {
            file.write_all(b"/.gitignore\n")?;
            Err(io::Error::other("synthetic short write"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "synthetic short write");
        // Retry through the normal session open, not the injected writer.
        let transcript = super::super::Transcript::open(&work, "retry");
        assert!(transcript.sync());
        std::fs::write(records.join("history.jsonl"), b"\"fixture\"\n").unwrap();
        git(&["add", "-A"]);
        let index = String::from_utf8(git(&["ls-files"])).unwrap();
        assert_eq!(
            index, ".sakana/config.toml\n",
            "retry staged private records"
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
