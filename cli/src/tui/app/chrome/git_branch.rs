//! Best-effort branch label for the first frame. Incomplete or unusual metadata
//! means no label, not a subprocess or a guess based on an enclosing repository.
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};

const MAX_BYTES: u64 = 8 * 1024;
const MAX_ANCESTORS: usize = 128;

pub(super) fn git_branch(cwd: &Path) -> Option<String> {
    branch_at(cwd, std::env::var_os("GIT_DIR").as_deref())
}

fn branch_at(cwd: &Path, override_dir: Option<&OsStr>) -> Option<String> {
    if let Some(path) = override_dir.filter(|p| !p.is_empty()) {
        return read_head(&metadata_dir(&cwd.join(path))?);
    }
    let cwd = cwd.canonicalize().ok()?;
    for ancestor in cwd.ancestors().take(MAX_ANCESTORS) {
        let root = Dir::open_ambient_dir(ancestor, cap_std::ambient_authority()).ok()?;
        let meta = match root.symlink_metadata(".git") {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other.ok()?,
        };
        let git = if meta.is_dir() {
            root.open_dir_nofollow(".git").ok()?
        } else if meta.is_file() {
            let pointer = small_file(&root, ".git")?;
            let path = one_line(&pointer)?.strip_prefix("gitdir: ")?.trim();
            if path.is_empty() {
                return None;
            }
            let path = ancestor.join(path);
            let git = metadata_dir(&path)?;
            // Separate gitdirs (including submodules) have their own object and
            // ref directories. A linked worktree instead points back here.
            if !(git.open_dir_nofollow("objects").is_ok() && git.open_dir_nofollow("refs").is_ok())
            {
                let path = path.canonicalize().ok()?;
                if path.parent()?.file_name()? != "worktrees" {
                    return None;
                }
                let backlink = small_file(&git, "gitdir")?;
                if path.join(one_line(&backlink)?).canonicalize().ok()? != ancestor.join(".git") {
                    return None;
                }
            }
            git
        } else {
            return None;
        };
        return read_head(&git);
    }
    None
}

fn metadata_dir(path: &Path) -> Option<Dir> {
    // Open the final metadata directory without following a symlink; all later
    // file reads are relative to this directory handle.
    Dir::open_ambient_dir(path.parent()?, cap_std::ambient_authority())
        .ok()?
        .open_dir_nofollow(path.file_name()?)
        .ok()
}

fn read_head(dir: &Dir) -> Option<String> {
    let text = small_file(dir, "HEAD")?;
    let head = one_line(&text)?;
    if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
        // Only display local refnames. A partial write or malformed HEAD is
        // not a branch, and should not be printed as one.
        let valid = !branch.ends_with('.')
            && !branch.contains("..")
            && !branch.contains("@{")
            && !branch.contains([' ', '~', '^', ':', '?', '*', '[', '\\'])
            && branch
                .split('/')
                .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"));
        return valid.then(|| branch.to_owned());
    }
    (matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| "HEAD".to_owned())
}

fn one_line(text: &str) -> Option<&str> {
    let mut lines = text.lines();
    let first = lines.next()?;
    (!first.is_empty() && !first.chars().any(char::is_control) && lines.next().is_none())
        .then_some(first)
}

fn small_file(dir: &Dir, name: &str) -> Option<String> {
    let meta = dir.symlink_metadata(name).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    let file = dir.open_with(name, &options).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() > MAX_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    ((text.len() as u64) <= MAX_BYTES).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn regular_nested_explicit_and_detached_heads() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir(repo.join(".git")).unwrap();
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/tui\n").unwrap();
        assert_eq!(branch_at(&repo, None).as_deref(), Some("feat/tui"));
        assert_eq!(branch_at(&sub, None).as_deref(), Some("feat/tui"));
        assert_eq!(
            branch_at(&sub, Some(OsStr::new("../.git"))).as_deref(),
            Some("feat/tui")
        );
        fs::write(repo.join(".git/HEAD"), format!("{}\n", "0".repeat(40))).unwrap();
        assert_eq!(branch_at(&repo, None).as_deref(), Some("HEAD"));
    }

    #[test]
    fn worktree_pointer_accepts_absolute_and_relative_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap();
        let wt = repo.join("wt");
        let admin = repo.join(".git/worktrees/wt");
        fs::create_dir(&wt).unwrap();
        fs::create_dir_all(&admin).unwrap();
        fs::write(admin.join("HEAD"), "ref: refs/heads/perf/tui\n").unwrap();
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        assert_eq!(branch_at(&wt, None).as_deref(), Some("perf/tui"));
        fs::write(wt.join(".git"), "gitdir: ../.git/worktrees/wt\r\n").unwrap();
        assert_eq!(branch_at(&wt, None).as_deref(), Some("perf/tui"));
    }

    #[test]
    fn separate_gitdir_requires_recognizable_repository_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let git = tmp.path().join("admin");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&git).unwrap();
        fs::write(repo.join(".git"), "gitdir: ../admin\n").unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(branch_at(&repo, None), None);
        fs::create_dir(git.join("objects")).unwrap();
        fs::create_dir(git.join("refs")).unwrap();
        assert_eq!(branch_at(&repo, None).as_deref(), Some("main"));
    }

    #[test]
    fn ambiguous_nested_metadata_never_uses_parent_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("nested");
        fs::create_dir(tmp.path().join(".git")).unwrap();
        fs::write(tmp.path().join(".git/HEAD"), "ref: refs/heads/parent\n").unwrap();
        fs::create_dir(&nested).unwrap();
        assert_eq!(branch_at(&nested, None).as_deref(), Some("parent"));
        for pointer in ["incomplete".to_owned(), "x".repeat(MAX_BYTES as usize + 1)] {
            fs::write(nested.join(".git"), pointer).unwrap();
            assert_eq!(branch_at(&nested, None), None);
        }
        let child = nested.join("child");
        fs::create_dir_all(child.join(".git")).unwrap();
        let head = child.join(".git/HEAD");
        for text in [
            "".to_owned(),
            "not a detached commit".to_owned(),
            "ref: refs/heads/partial..ref".to_owned(),
            format!("ref: refs/heads/{}", "a".repeat(MAX_BYTES as usize)),
        ] {
            fs::write(&head, text).unwrap();
            assert_eq!(branch_at(&child, None), None);
        }
    }
}
