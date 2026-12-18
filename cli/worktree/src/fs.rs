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
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let anchor: PathBuf = path
        .components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect();
    let mut dir = Dir::open_ambient_dir(anchor, cap_std::ambient_authority())?;
    for c in path.components() {
        if let Component::Normal(name) = c {
            dir = dir.open_dir_nofollow(name)?;
        }
    }
    Ok(dir)
}

pub(crate) fn parent(dir: &Dir, p: &Path) -> io::Result<Dir> {
    let mut dir = dir.try_clone()?;
    for c in p.parent().into_iter().flat_map(Path::components) {
        let Component::Normal(n) = c else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        dir = dir.open_dir_nofollow(n)?;
    }
    Ok(dir)
}

pub(crate) fn bytes(dir: &Dir, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let dir = parent(dir, path)?;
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
    if !f.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut buf = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(buf)
}
