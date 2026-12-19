use anyhow::Context;
pub(super) use oms_worktree::{Change, Report};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};
pub(super) fn read(root: &Path) -> Result<Report, String> {
    let read_workspace = || -> anyhow::Result<Report> {
        // `-C ../repo` becomes absolute at startup but still contains `..`.
        // Re-anchor just the trusted CLI root, without following symlinks.
        let root = oms_worktree::normalize_workspace_root(root)?;
        let policy = sakanacode_core::policy::Policy::read_only([root.clone()]);
        let homes = sakanacode_core::project_config::global_config_dir()
            .map(|home| private_home_paths(&root, &home))
            .transpose()
            .context("Cannot safely locate the OMS home for exclusion")?
            .unwrap_or_default();
        let homes: Vec<_> = homes.iter().map(PathBuf::as_path).collect();
        let check_read = policy.read_checker();
        oms_worktree::read_with_homes(&root, &homes, &|p| p.starts_with(&root) && check_read(p))
    };
    read_workspace().map_err(|e| {
        let message = e
            .to_string()
            .chars()
            .take(180)
            .map(|c| if c.is_control() { '�' } else { c })
            .collect::<String>();
        format!("Working tree diff unavailable: {message}")
    })
}

/// Keep both the configured spelling and the filesystem location. Even an
/// absent directory can have a historical entry, so dropping an exclusion just
/// because canonicalize returned NotFound would make it unreliable.
fn private_home_paths(root: &Path, home: &Path) -> io::Result<Vec<PathBuf>> {
    let home = if home.as_os_str().is_empty() {
        Path::new(".")
    } else {
        home
    };
    let home = std::path::absolute(home)?;
    let mut configured = PathBuf::new();
    for part in home.components() {
        match part {
            Component::ParentDir => {
                configured.pop();
            }
            Component::CurDir => {}
            _ => configured.push(part.as_os_str()),
        }
    }
    let resolved = resolve_home(&home)?;
    let canonical_root = root.canonicalize()?;
    let mut paths = Vec::new();
    for (path, base) in [
        (&configured, root),
        (&configured, canonical_root.as_path()),
        (&resolved, canonical_root.as_path()),
    ] {
        if let Ok(tail) = path.strip_prefix(base) {
            let at = root.join(tail);
            if !paths.contains(&at) {
                paths.push(at);
            }
        }
    }
    Ok(paths)
}

fn resolve_home(home: &Path) -> io::Result<PathBuf> {
    let mut at = home;
    let mut missing = Vec::new();
    loop {
        match at.canonicalize() {
            Ok(mut parent) => {
                parent.extend(missing.into_iter().rev());
                return Ok(parent);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Don't mistake an unresolved link for an absent ordinary
                // directory. If its destination is unknown, fail closed.
                match fs::symlink_metadata(at) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    _ => return Err(e),
                }
                if let (Some(name), Some(parent)) = (at.file_name(), at.parent()) {
                    missing.push(name);
                    at = parent;
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_ordinary_home_keeps_an_exclusion_path() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let missing = root.join("settings").join("state-dir");
        assert_eq!(private_home_paths(&root, &missing).unwrap(), [missing]);
    }
}
