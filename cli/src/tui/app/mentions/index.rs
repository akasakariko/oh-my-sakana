//! Name-only walk, anchored at the workspace. The only file opened is a
//! regular .gitignore in a directory we are already allowed to list.
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use sakanacode_core::policy::Policy;

const VISITS: usize = 4096;
const MAX_DEPTH: usize = 32;
const MAX_IGNORE: u64 = 64 * 1024;

#[derive(Default)]
pub(super) struct Index {
    paths: Vec<String>,
    pub partial: bool,
}

struct Walk<'a, F> {
    root: &'a Path,
    check_read: F,
    scope: &'a Path,
    visits: usize,
    rules: Vec<Gitignore>,
    out: Index,
}

fn rules(dir: &Dir, base: &Path) -> Option<Option<Gitignore>> {
    let file = ".gitignore";
    match dir.symlink_metadata(file) {
        Ok(m) if m.is_file() && m.len() <= MAX_IGNORE => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(None),
        _ => return None, // unknown exclusions: don't list the subtree
    }
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK | libc::O_NOCTTY);
    let f = dir.open_with(file, &opts).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    f.take(MAX_IGNORE + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX_IGNORE {
        return None;
    }
    let mut builder = GitignoreBuilder::new(base);
    for line in text.lines() {
        builder.add_line(None, line).ok()?;
    }
    Some(Some(builder.build().ok()?))
}

fn visible(name: &str) -> bool {
    !name.starts_with('.')
        && !name.chars().any(char::is_control)
        && !matches!(name, "node_modules" | "target")
}

impl<F: Fn(&Path) -> bool> Walk<'_, F> {
    fn allowed(&self, path: &Path, dir: bool) -> bool {
        !self
            .rules
            .iter()
            .rev()
            .map(|r| r.matched(path, dir))
            .find(|m| !m.is_none())
            .is_some_and(|m| m.is_ignore())
            && (self.check_read)(path)
    }

    fn visit(&mut self, dir: &Dir, base: &Path, depth: usize) {
        let abs = self.root.join(base);
        if !(self.check_read)(&abs.join(".gitignore")) {
            return;
        }
        let Some(layer) = rules(dir, &abs) else {
            self.out.partial = true;
            return;
        };
        let pushed = layer.is_some();
        self.rules.extend(layer);
        // Walk directly to an explicitly typed directory instead of spending
        // the entry budget on its siblings. Still inherit every ignore layer.
        if let Some(next) = self
            .scope
            .strip_prefix(base)
            .ok()
            .and_then(|p| p.iter().next())
        {
            let path = base.join(next);
            if depth < MAX_DEPTH
                && next.to_str().is_some_and(visible)
                && self.allowed(&self.root.join(&path), true)
            {
                if let Ok(child) = dir.open_dir_nofollow(next) {
                    self.visit(&child, &path, depth + 1);
                }
            }
        } else if let Ok(entries) = dir.entries() {
            for entry in entries {
                if self.visits == VISITS {
                    self.out.partial = true;
                    break;
                }
                self.visits += 1;
                let Ok(entry) = entry else {
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str().filter(|name| visible(name)) else {
                    continue;
                };
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if !kind.is_file() && !kind.is_dir() {
                    continue;
                }
                let path = base.join(name);
                if !self.allowed(&self.root.join(&path), kind.is_dir()) {
                    continue;
                }
                let Some(label) = path.to_str().filter(|s| s.len() < 1024) else {
                    self.out.partial = true;
                    continue;
                };
                let mut label = label.replace(std::path::MAIN_SEPARATOR, "/");
                if kind.is_dir() {
                    label.push('/');
                }
                self.out.paths.push(label);
                if kind.is_dir() {
                    if depth == MAX_DEPTH {
                        self.out.partial = true;
                    } else if let Ok(child) = dir.open_dir_nofollow(name) {
                        self.visit(&child, &path, depth + 1);
                    }
                }
            }
        }
        if pushed {
            self.rules.pop();
        }
    }
}

fn root_dir(root: &Path) -> io::Result<Dir> {
    let anchor: PathBuf = root
        .components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect();
    let mut dir = Dir::open_ambient_dir(anchor, cap_std::ambient_authority())?;
    for c in root
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
    {
        dir = dir.open_dir_nofollow(c)?;
    }
    Ok(dir)
}

impl Index {
    pub fn load(cwd: &Path, scope: &str) -> Self {
        let Ok(root) = cwd.canonicalize() else {
            return Self::default();
        };
        let policy = Policy::read_only([root.clone()]);
        let check_read = policy.read_checker();
        if !check_read(&root) {
            return Self::default();
        }
        let Ok(dir) = root_dir(&root) else {
            return Self::default();
        };
        let scope = Path::new(scope);
        if !scope
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return Self::default();
        }
        let mut walk = Walk {
            root: &root,
            check_read,
            scope,
            visits: 0,
            rules: Vec::new(),
            out: Self::default(),
        };
        walk.visit(&dir, Path::new(""), 0);
        walk.out
    }

    pub fn matches(&self, query: &str, recent: &[String]) -> Vec<String> {
        let query = query.to_lowercase();
        let mut matches: Vec<_> = self
            .paths
            .iter()
            .filter_map(|path| {
                let lower = path.to_lowercase();
                let name = lower
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(&lower);
                let rank = if name == query {
                    0
                } else if name.starts_with(&query) {
                    1
                } else if lower.contains(&query) {
                    2
                } else {
                    let mut haystack = lower.chars();
                    if !query.chars().all(|needle| haystack.any(|c| c == needle)) {
                        return None;
                    }
                    3
                };
                Some((
                    recent.iter().position(|p| p == path).unwrap_or(usize::MAX),
                    rank,
                    path.len(),
                    path,
                ))
            })
            .collect();
        matches.sort_unstable();
        matches
            .into_iter()
            .take(8)
            .map(|(_, _, _, p)| p.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn nested_ignore_negation_scoped_walk_fuzzy_and_recent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for dir in ["src/ignored", "src/文 字", "build", ".git", "empty"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join(".gitignore"), "build/\n*.bak\n").unwrap();
        fs::write(root.join("src/.gitignore"), "ignored/\n!keep.bak\n").unwrap();
        for path in [
            "src/hidden.bak",
            "src/keep.bak",
            "src/auth.rs",
            "src/文 字/author.rs",
            "build/auth.rs",
            "src/ignored/auth.rs",
            ".git/auth.rs",
        ] {
            fs::write(root.join(path), "").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(temp.path().parent().unwrap(), root.join("external")).unwrap();
        let index = Index::load(root, "");
        assert!(index.paths.iter().any(|p| p == "empty/"));
        assert!(index.paths.iter().any(|p| p == "src/keep.bak"));
        assert!(!index.paths.iter().any(|p| p.contains("ignored")
            || p.contains("hidden")
            || p.starts_with("external")
            || p.starts_with("build")
            || p.starts_with(".git")));
        assert_eq!(
            index.matches("sr/ath", &[]),
            ["src/auth.rs", "src/文 字/author.rs"]
        );
        assert_eq!(
            index.matches("auth", &["src/文 字/author.rs".into()])[0],
            "src/文 字/author.rs"
        );
        assert_eq!(
            Index::load(root, "src/文 字").paths,
            ["src/文 字/author.rs"]
        );
        assert!(Index::load(root, "build").paths.is_empty());
        assert!(Index::load(root, "../").paths.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn linked_ignore_file_does_not_get_opened() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("rules"), "").unwrap();
        std::os::unix::fs::symlink(outside.path().join("rules"), root.path().join(".gitignore"))
            .unwrap();
        std::fs::write(root.path().join("note"), "").unwrap();
        assert!(Index::load(root.path(), "").paths.is_empty());
    }
}
