//! Host-side discovery for the built-in instruction loader. Never give a
//! component a preopened ancestor directory, nor follow a .git pointer.
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(crate) const NAME: &str = "AGENTS.md";
// The component cannot return more than this, including the base prompt.
const LIMIT: usize = 256 * 1024;

/// A missing/non-Git workspace inherits nothing. A nested checkout or a
/// worktree's .git file ends the walk at the nearest boundary. An unexpected
/// marker is also a boundary, not permission to keep searching above it.
pub(crate) fn ancestor_paths(cwd: &Path) -> io::Result<Vec<PathBuf>> {
    let cwd = cwd.canonicalize()?;
    let mut dirs = Vec::new();
    for dir in cwd.ancestors() {
        if dir != cwd {
            dirs.push(dir.join(NAME));
        }
        match fs::symlink_metadata(dir.join(".git")) {
            Ok(m) if m.is_dir() || m.is_file() => {
                dirs.reverse();
                return Ok(dirs);
            }
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Vec::new())
}

pub(crate) fn open_rule(path: &Path) -> Option<cap_std::fs::File> {
    // No links in the directory chain or at the leaf, including if swapped
    // between discovery and open. The final handle must be a regular file.
    use cap_fs_ext::MetadataExt as _;
    let file = cap_std::fs::File::from_std(crate::pathutils::open_nofollow(path).ok()?);
    (file.metadata().ok()?.nlink() == 1).then_some(file)
}

pub(crate) fn contents(path: &Path) -> Option<String> {
    let file = open_rule(path)?;
    let mut text = String::new();
    file.take((LIMIT + 1) as u64)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= LIMIT && !text.trim().is_empty()).then_some(text)
}

pub(crate) fn inherited(cwd: &Path) -> Vec<(PathBuf, String)> {
    // Allocate at most the guest's total budget. Prefer nearer files if a
    // hierarchy is unusually large; preserve file boundaries and order.
    let mut remain = LIMIT;
    let mut files = Vec::new();
    for path in ancestor_paths(cwd).unwrap_or_default().into_iter().rev() {
        if let Some(text) = contents(&path).filter(|t| t.len() <= remain) {
            remain -= text.len();
            files.push((path, text));
        }
    }
    files.reverse();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_checkout_and_worktree_do_not_inherit_outer_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().canonicalize().unwrap();
        let inner = outer.join("inner");
        let app = inner.join("pkg/app");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(outer.join(".git")).unwrap();
        fs::write(outer.join(NAME), "outer").unwrap();
        fs::write(inner.join(NAME), "inner").unwrap();
        // A linked worktree's .git is a file, not an instruction root to
        // resolve or follow. Its contents are intentionally not consulted.
        fs::write(inner.join(".git"), "gitdir: ../../../elsewhere").unwrap();
        assert_eq!(inherited(&app), [(inner.join(NAME), String::from("inner"))]);
        fs::remove_file(inner.join(".git")).unwrap();
        fs::create_dir_all(inner.join(".git")).unwrap();
        assert_eq!(inherited(&app), [(inner.join(NAME), String::from("inner"))]);
        assert!(inherited(&inner).is_empty());
    }

    #[test]
    fn actual_linked_worktree_stops_at_its_own_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let primary = base.join("primary");
        let linked = base.join("linked");
        fs::create_dir_all(&primary).unwrap();
        // No user config, hooks, network, credentials, repository remote or
        // external object store. This is a disposable, empty local repository.
        let git = |args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            cmd.env_clear();
            for key in ["PATH", "SystemRoot", "WINDIR", "LD_LIBRARY_PATH"] {
                if let Some(v) = std::env::var_os(key) {
                    cmd.env(key, v);
                }
            }
            let run = cmd
                .env("HOME", &base)
                .env("USERPROFILE", &base)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", base.join("no-config"))
                .env("GIT_TEMPLATE_DIR", base.join("no-template"))
                .args([
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "commit.gpgSign=false",
                ])
                .args(args)
                .current_dir(&primary)
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{}",
                String::from_utf8_lossy(&run.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "empty fixture"]);
        git(&["worktree", "add", "-q", "--detach", "../linked"]);
        assert!(linked.join(".git").is_file());
        fs::write(primary.join(NAME), "primary-only").unwrap();
        fs::write(linked.join(NAME), "linked-only").unwrap();
        let leaf = linked.join("pkg");
        fs::create_dir_all(&leaf).unwrap();
        assert_eq!(
            inherited(&leaf),
            [(linked.join(NAME), String::from("linked-only"))]
        );
    }

    #[test]
    fn non_git_and_missing_files_do_not_inherit() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(tmp.path().join(NAME), "not a repo").unwrap();
        assert!(inherited(&app).is_empty());
        assert!(contents(&app.join(NAME)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn instruction_links_and_nonregular_files_are_not_loaded() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap().join("repo");
        let app = repo.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        let synthetic = tmp.path().join("fixture.txt");
        fs::write(&synthetic, "outside marker").unwrap();
        symlink(&synthetic, repo.join(NAME)).unwrap();
        assert!(inherited(&app).is_empty());
        fs::remove_file(repo.join(NAME)).unwrap();
        fs::hard_link(&synthetic, repo.join(NAME)).unwrap();
        assert!(inherited(&app).is_empty());
        fs::create_dir_all(app.join(NAME)).unwrap();
        assert!(contents(&app.join(NAME)).is_none());
    }
}
