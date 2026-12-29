//! Host-side discovery for the built-in instruction loader. Never give a
//! component a preopened ancestor directory, nor follow a .git pointer.
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub const NAME: &str = "AGENTS.md";
// The component cannot return more than this, including the base prompt.
pub const LIMIT: usize = 256 * 1024;

/// Keep the physical cwd alive for the lifetime of an approval. A path
/// alone cannot distinguish a new directory installed at the same name.
#[derive(Debug)]
pub struct Workspace {
    pub path: PathBuf,
    dir: cap_std::fs::Dir,
}

impl Workspace {
    pub fn open(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let (dir, _) = crate::pathutils::open_parent_nofollow(&path, Path::new(NAME), false)?;
        Ok(Self { path, dir })
    }

    pub fn same(&self, other: &Self) -> bool {
        use cap_fs_ext::MetadataExt as _;
        self.path == other.path
            && self
                .dir
                .dir_metadata()
                .ok()
                .zip(other.dir.dir_metadata().ok())
                .is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
    }
}

/// Checked sessions keep exactly the text at the approval boundary. Only the
/// existing unchecked, cwd-only contract rereads its leaf between turns.
#[derive(Debug, Default)]
pub enum RuleSnapshot {
    #[default]
    DynamicLeaf,
    Empty,
    Approved {
        origin: std::sync::Arc<Workspace>,
        parents: Vec<String>,
        local: Option<String>,
    },
}

impl RuleSnapshot {
    pub fn input(&self, cwd: &Workspace) -> serde_json::Value {
        match self {
            Self::DynamicLeaf => {
                let local = open_in(&cwd.dir).and_then(read_content).ok().flatten();
                serde_json::json!({"parents": [], "local": local})
            }
            Self::Approved {
                origin,
                parents,
                local,
            } if cwd.same(origin) => {
                serde_json::json!({"parents": parents, "local": local})
            }
            Self::Empty | Self::Approved { .. } => serde_json::Value::Null,
        }
    }
}

/// A missing/non-Git workspace inherits nothing. A nested checkout or a
/// worktree's .git file ends the walk at the nearest boundary. An unexpected
/// marker is also a boundary, not permission to keep searching above it.
pub fn ancestor_paths(cwd: &Path) -> io::Result<Vec<PathBuf>> {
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

pub fn open_rule(path: &Path) -> io::Result<Option<cap_std::fs::File>> {
    let parent = path
        .parent()
        .filter(|_| path.file_name().is_some_and(|name| name == NAME))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid instruction filename")
        })?;
    let (dir, _) = crate::pathutils::open_parent_nofollow(parent, Path::new(NAME), false)?;
    open_in(&dir)
}

fn open_in(dir: &cap_std::fs::Dir) -> io::Result<Option<cap_std::fs::File>> {
    use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
    match dir.symlink_metadata(NAME) {
        Ok(m) if !m.is_file() => return Ok(None),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    let file = dir.open_with(NAME, &options)?;
    let meta = file.metadata()?;
    Ok((meta.is_file() && meta.nlink() == 1).then_some(file))
}

fn read_content(file: Option<cap_std::fs::File>) -> io::Result<Option<String>> {
    let Some(file) = file else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes)
        .ok()
        .filter(|s| !s.trim().is_empty()))
}

pub fn checked_inherited(cwd: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    // Allocate at most the guest's total budget. Prefer nearer files if a
    // hierarchy is unusually large; preserve file boundaries and order.
    let mut remain = LIMIT;
    let mut files = Vec::new();
    for path in ancestor_paths(cwd)?.into_iter().rev() {
        if let Some(text) = read_content(open_rule(&path)?)?.filter(|t| t.len() <= remain) {
            remain -= text.len();
            files.push((path, text));
        }
    }
    files.reverse();
    Ok(files)
}

#[cfg(test)]
pub fn contents(path: &Path) -> Option<String> {
    read_content(open_rule(path).unwrap()).unwrap()
}

#[cfg(test)]
pub fn inherited(cwd: &Path) -> Vec<(PathBuf, String)> {
    checked_inherited(cwd).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approved_input_is_bound_to_one_physical_workspace() {
        use std::sync::Arc;
        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join("one");
        let other = tmp.path().join("two");
        fs::create_dir_all(&original).unwrap();
        fs::create_dir_all(&other).unwrap();
        let origin = Arc::new(Workspace::open(&original).unwrap());
        let approved = RuleSnapshot::Approved {
            origin,
            parents: vec!["parent fixture".to_owned()],
            local: None,
        };
        assert_eq!(
            approved.input(&Workspace::open(&original).unwrap())["parents"][0],
            "parent fixture"
        );
        assert!(approved.input(&Workspace::open(&other).unwrap()).is_null());
        #[cfg(unix)]
        {
            fs::rename(&original, tmp.path().join("retained")).unwrap();
            fs::create_dir_all(&original).unwrap();
            assert!(approved
                .input(&Workspace::open(&original).unwrap())
                .is_null());
        }
    }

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
