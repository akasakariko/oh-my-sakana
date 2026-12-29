//! Pinned, no-follow Unix ownership checks for a user-managed installation.
use anyhow::{ensure, Result};
use cap_fs_ext::DirExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, MetadataExt},
};
use std::path::{Component, Path};
pub(super) fn checked_install_dir(path: &Path) -> Result<()> {
    let mut parts = path.components();
    ensure!(
        parts.next() == Some(Component::RootDir),
        "OMS directory is not absolute"
    );
    let mut dir = Dir::open_ambient_dir("/", ambient_authority())?;
    for component in parts {
        let Component::Normal(name) = component else {
            anyhow::bail!("unexpected OMS path component");
        };
        let child = dir.open_dir_nofollow(name)?;
        let m = child.dir_metadata()?;
        // SAFETY: geteuid has no arguments and accesses no Rust memory.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            (m.uid() == uid || m.uid() == 0)
                && (m.mode() & 0o022 == 0 || m.uid() == 0 && m.mode() & 0o1000 != 0),
            "OMS directory has an untrusted owner or writable ancestor"
        );
        dir = child;
    }
    Ok(())
}
