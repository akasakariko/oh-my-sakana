//! Open from an anchored directory, never through a symlink or special file.
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, Metadata, OpenOptions};
use std::{
    ffi::{OsStr, OsString},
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

fn subdir(dir: &Dir, p: &Path) -> io::Result<Dir> {
    let mut dir = dir.try_clone()?;
    for c in p.components() {
        let Component::Normal(n) = c else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        dir = dir.open_dir_nofollow(n)?;
    }
    Ok(dir)
}

pub(crate) fn directory_id(dir: &Dir, path: &Path) -> Option<(u64, u64)> {
    use cap_fs_ext::MetadataExt;
    let metadata = subdir(dir, path).ok()?.dir_metadata().ok()?;
    Some((metadata.dev(), metadata.ino()))
}

pub(crate) struct LocalFile {
    pub bytes: Vec<u8>,
    /// Git's regular-file mode derived from the opened file, if supported.
    pub mode: Option<u32>,
}

pub(crate) struct DirCache<'a> {
    root: &'a Dir,
    stack: Vec<(OsString, Dir)>,
    failed: Option<(Vec<OsString>, io::ErrorKind)>,
}

impl<'a> DirCache<'a> {
    pub(crate) fn new(root: &'a Dir) -> Self {
        Self {
            root,
            stack: Vec::new(),
            failed: None,
        }
    }

    pub(crate) fn parent(&mut self, rel_parent: &Path) -> io::Result<&Dir> {
        let mut parts: Vec<&OsStr> = Vec::new();
        for c in rel_parent.components() {
            let Component::Normal(name) = c else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            parts.push(name);
        }
        if let Some((prefix, kind)) = &self.failed {
            if parts.len() >= prefix.len()
                && prefix
                    .iter()
                    .zip(parts.iter())
                    .all(|(a, b)| a.as_os_str() == *b)
            {
                return Err(io::Error::from(*kind));
            }
        }
        let common = self
            .stack
            .iter()
            .zip(parts.iter())
            .take_while(|((a, _), b)| a.as_os_str() == **b)
            .count();
        self.stack.truncate(common);
        for &name in &parts[common..] {
            let base = self.stack.last().map_or(self.root, |(_, d)| d);
            match base.open_dir_nofollow(name) {
                Ok(child) => self.stack.push((name.to_os_string(), child)),
                Err(err) => {
                    let mut prefix: Vec<OsString> =
                        self.stack.iter().map(|(n, _)| n.clone()).collect();
                    prefix.push(name.to_os_string());
                    let kind = err.kind();
                    self.failed = Some((prefix, kind));
                    return Err(err);
                }
            }
        }
        Ok(self.stack.last().map_or(self.root, |(_, d)| d))
    }
}

#[cfg(unix)]
pub(crate) fn index_mtime(git_dir: &Dir) -> Option<(i64, u32)> {
    use cap_std::fs::MetadataExt;
    let meta = git_dir.symlink_metadata("index").ok()?;
    let nsec = u32::try_from(meta.mtime_nsec()).ok()?;
    Some((meta.mtime(), nsec))
}

#[cfg(not(unix))]
pub(crate) fn index_mtime(_git_dir: &Dir) -> Option<(i64, u32)> {
    None
}

#[cfg(unix)]
pub(crate) fn stat_matches_index(
    meta: &Metadata,
    stat: &gix_index::entry::Stat,
    expected_mode: u32,
    index_mtime: Option<(i64, u32)>,
    limit: usize,
) -> bool {
    use cap_std::fs::{MetadataExt, PermissionsExt};
    if !meta.is_file() || meta.len() > limit as u64 || stat.mtime.secs == 0 {
        return false;
    }
    let Some((idx_sec, idx_nsec)) = index_mtime else {
        return false;
    };
    let mtime_sec = i64::from(stat.mtime.secs);
    if idx_sec < mtime_sec {
        return false;
    }
    if idx_sec == mtime_sec
        && (stat.mtime.nsecs == 0 || idx_nsec == 0 || idx_nsec <= stat.mtime.nsecs)
    {
        return false;
    }
    let mode = if meta.permissions().mode() & 0o100 != 0 {
        0o100755
    } else {
        0o100644
    };
    if mode != expected_mode {
        return false;
    }
    meta.len() == u64::from(stat.size)
        && meta.mtime() == mtime_sec
        && (stat.mtime.nsecs == 0 || meta.mtime_nsec() == i64::from(stat.mtime.nsecs))
        && meta.ctime() == i64::from(stat.ctime.secs)
        && (stat.ctime.nsecs == 0 || meta.ctime_nsec() == i64::from(stat.ctime.nsecs))
        && (meta.dev() as u32) == stat.dev
        && (meta.ino() as u32) == stat.ino
        && meta.uid() == stat.uid
        && meta.gid() == stat.gid
}

#[cfg(not(unix))]
pub(crate) fn stat_matches_index(
    _meta: &Metadata,
    _stat: &gix_index::entry::Stat,
    _expected_mode: u32,
    _index_mtime: Option<(i64, u32)>,
    _limit: usize,
) -> bool {
    false
}

pub(crate) fn bytes(dir: &Dir, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    Ok(read_file(dir, path, limit)?.bytes)
}

pub(crate) fn read_file(dir: &Dir, path: &Path, limit: usize) -> io::Result<LocalFile> {
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let dir = subdir(dir, path.parent().unwrap_or_else(|| Path::new("")))?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    read_file_in_dir(&dir, name, limit)
}

pub(crate) fn read_file_in_dir(dir: &Dir, name: &OsStr, limit: usize) -> io::Result<LocalFile> {
    let meta = dir.symlink_metadata(name)?;
    read_file_with_meta(dir, name, &meta, limit)
}

pub(crate) fn read_file_with_meta(
    dir: &Dir,
    name: &OsStr,
    meta: &Metadata,
    limit: usize,
) -> io::Result<LocalFile> {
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
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(limit as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(LocalFile { bytes: buf, mode })
}
