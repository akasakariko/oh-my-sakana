//! Open from an anchored directory, never through a symlink or special file.
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use std::{
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

pub(crate) fn valid(p: &Path) -> bool {
    let Some(s) = p.to_str() else { return false };
    !s.is_empty()
        && s.len() < 4096
        && !s.contains([':', '\\'])
        && !s.chars().any(char::is_control)
        && s.split('/').all(|v| {
            let stem = v.split('.').next().unwrap_or("").to_ascii_uppercase();
            !matches!(v, "" | "." | "..")
                && !v.ends_with(['.', ' '])
                && !matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                && !["COM", "LPT"].iter().any(|prefix| {
                    stem.strip_prefix(prefix).is_some_and(|tail| {
                        tail.len() == 1 && tail.as_bytes()[0].is_ascii_digit()
                            || matches!(tail, "¹" | "²" | "³")
                    })
                })
        })
        && p.components().all(|c| matches!(c, Component::Normal(_)))
}

pub(crate) fn root(path: &Path) -> io::Result<Dir> {
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    workspace_dir(path).map(|(_, dir)| dir)
}

/// Resolve the caller-selected directory without making a lexical `link/..`
/// equivalent to the link's parent or following any directory symlink.
pub(crate) fn workspace_dir(path: &Path) -> io::Result<(PathBuf, Dir)> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut normalized: PathBuf = path
        .components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect();
    let mut dir = Dir::open_ambient_dir(&normalized, cap_std::ambient_authority())?;
    let mut parents = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(name) => {
                let child = dir.open_dir_nofollow(name)?;
                parents.push(dir);
                dir = child;
                normalized.push(name);
            }
            Component::ParentDir => {
                if let Some(parent) = parents.pop() {
                    dir = parent;
                    normalized.pop();
                }
            }
            _ => {}
        }
    }
    Ok((normalized, dir))
}

/// Resolve each component for this operation. None means the caller can borrow
/// its existing anchor (empty path), not a missing directory.
fn subdir(root: &Dir, path: &Path) -> io::Result<Option<Dir>> {
    // Ask the kernel to walk the whole relative parent now, not to reuse a
    // descriptor looked up for a prior file. NO_SYMLINKS covers every component.
    #[cfg(target_os = "linux")]
    if path.components().nth(1).is_some()
        && path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        use rustix::fs::{openat2, Mode, OFlags, ResolveFlags};
        if let Some(fd) = try_linux_parent(|| {
            openat2(
                root,
                path,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            )
        })? {
            return Ok(Some(Dir::from_std_file(fd.into())));
        }
    }
    let mut opened = None;
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        opened = Some(opened.as_ref().unwrap_or(root).open_dir_nofollow(name)?);
    }
    Ok(opened)
}

#[cfg(target_os = "linux")]
fn try_linux_parent<T>(
    mut open: impl FnMut() -> rustix::io::Result<T>,
) -> rustix::io::Result<Option<T>> {
    use rustix::io::Errno;

    let mut result = open();
    // Older kernels, some seccomp profiles and path-length limits can
    // require the portable component-sized walk.
    if matches!(result, Err(Errno::NOSYS | Errno::PERM | Errno::NAMETOOLONG)) {
        return Ok(None);
    }
    // The kernel couldn't establish scoped resolution. Retry only the same
    // call, then preserve the error rather than treating it as a missing path
    // or choosing the portable walk after an uncertain result.
    for _ in 0..3 {
        if !matches!(result, Err(Errno::AGAIN)) {
            break;
        }
        result = open();
    }
    result.map(Some)
}

pub(crate) fn directory_id(dir: &Dir, path: &Path) -> Option<(u64, u64)> {
    use cap_fs_ext::MetadataExt;
    let opened = subdir(dir, path).ok()?;
    let metadata = opened.as_ref().unwrap_or(dir).dir_metadata().ok()?;
    Some((metadata.dev(), metadata.ino()))
}

pub(crate) struct LocalFile<'a> {
    pub bytes: &'a [u8],
    /// Git's regular-file mode derived from the opened file, if supported.
    pub mode: Option<u32>,
}

pub(crate) fn bytes(dir: &Dir, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    read_file_into(dir, path, limit, &mut bytes)?;
    Ok(bytes)
}

pub(crate) fn read_file_into<'a>(
    dir: &Dir,
    path: &Path,
    limit: usize,
    buf: &'a mut Vec<u8>,
) -> io::Result<LocalFile<'a>> {
    buf.clear();
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let opened = subdir(dir, path.parent().unwrap_or_else(|| Path::new("")))?;
    let dir = opened.as_ref().unwrap_or(dir);
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let meta = dir.symlink_metadata(name)?;
    if meta.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK | libc::O_NOCTTY);
    let f = dir.open_with(name, &opts)?;
    let meta = f.metadata()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    let mode = {
        use cap_std::fs::PermissionsExt;
        Some(if meta.permissions().mode() & 0o100 != 0 {
            0o100755
        } else {
            0o100644
        })
    };
    #[cfg(not(unix))]
    let mode = None;
    buf.reserve(meta.len() as usize);
    f.take(limit as u64 + 1).read_to_end(buf)?;
    if buf.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(LocalFile { bytes: buf, mode })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::try_linux_parent;
    use rustix::io::Errno;

    #[test]
    fn linux_parent_retries_transient_failure() {
        let mut outcomes = [Err(Errno::AGAIN), Ok(42)].into_iter();
        assert_eq!(try_linux_parent(|| outcomes.next().unwrap()), Ok(Some(42)));
        assert!(outcomes.next().is_none());
    }

    #[test]
    fn linux_parent_bounds_persistent_uncertainty() {
        let mut calls = 0;
        let result = try_linux_parent(|| {
            calls += 1;
            Err::<(), _>(Errno::AGAIN)
        });
        assert_eq!(result, Err(Errno::AGAIN));
        assert_eq!(calls, 4);
    }

    #[test]
    fn linux_parent_preserves_error_classification() {
        for error in [Errno::NOSYS, Errno::PERM, Errno::NAMETOOLONG] {
            let mut outcomes = [Err::<(), _>(error)].into_iter();
            assert_eq!(try_linux_parent(|| outcomes.next().unwrap()), Ok(None));

            let mut outcomes = [Err::<(), _>(Errno::AGAIN), Err(error)].into_iter();
            assert_eq!(try_linux_parent(|| outcomes.next().unwrap()), Err(error));
        }
        for error in [Errno::LOOP, Errno::NOENT] {
            let mut outcomes = [Err::<(), _>(error)].into_iter();
            assert_eq!(try_linux_parent(|| outcomes.next().unwrap()), Err(error));
        }
    }
}
