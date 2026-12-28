//! Fresh enrollment never replaces a legacy installation. The installer
//! selects a new dedicated pathname, but cannot supply trusted binary bytes,
//! a tag, an asset/digest, a release server, or a persisted channel receipt.
use super::{
    managed_entry,
    managed_transfer::staged,
    managed_v2::{Install, COORDINATOR},
    selected_release::OfficialMetadataClient,
    Channel,
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

pub(super) fn no_replace(dir: &File, src: &Path, dest: &Path) -> Result<()> {
    let src = CString::new(src.file_name().context("missing stage name")?.as_bytes())?;
    let dest = CString::new(
        dest.file_name()
            .context("missing destination name")?
            .as_bytes(),
    )?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let fd = dir.as_raw_fd();
        // SAFETY: both byte strings are NUL-terminated single components;
        // the shared directory descriptor remains live for the system call.
        #[cfg(target_os = "linux")]
        let rc =
            unsafe { libc::renameat2(fd, src.as_ptr(), fd, dest.as_ptr(), libc::RENAME_NOREPLACE) };
        #[cfg(target_os = "macos")]
        let rc =
            unsafe { libc::renameatx_np(fd, src.as_ptr(), fd, dest.as_ptr(), libc::RENAME_EXCL) };
        if rc != 0 {
            return Err(io::Error::last_os_error())
                .context("exclusive OMS installation publication");
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (dir, src, dest);
        bail!("exclusive enrollment is unavailable on this OS")
    }
}
fn current_image() -> Result<File> {
    #[cfg(target_os = "linux")]
    {
        Ok(File::open("/proc/self/exe")?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(File::open(std::env::current_exe()?)?)
    }
}
// Check the future published pathname, not the random staging basename.
// Resolve existing directories by identity, including aliases of ancestors.
// For a missing config directory, its parent must already exist. An ambiguous
// Unicode sibling name cannot safely be classified on every Unix filesystem.
fn checked_config(parent: &Path, leaf: &std::ffi::OsStr) -> Result<PathBuf> {
    let supplied =
        sakanacode_core::project_config::global_config_dir().context("no OMS config directory")?;
    let supplied = std::path::absolute(supplied)?;
    match fs::symlink_metadata(&supplied) {
        Ok(_) => {
            let home = fs::canonicalize(supplied)?;
            super::managed_dir::checked_install_dir(&home)?;
            let hm = fs::metadata(&home)?;
            for a in parent.ancestors() {
                let m = fs::metadata(a)?;
                ensure!(
                    (m.dev(), m.ino()) != (hm.dev(), hm.ino()),
                    "overlapping install and configuration"
                );
            }
            Ok(home)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let config_leaf = supplied.file_name().context("missing OMS config name")?;
            let config_parent =
                fs::canonicalize(supplied.parent().context("missing OMS config parent")?)?;
            super::managed_dir::checked_install_dir(&config_parent)?;
            let a = fs::metadata(parent)?;
            let b = fs::metadata(&config_parent)?;
            if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
                ensure!(
                    config_leaf.as_bytes().is_ascii() && leaf.as_bytes().is_ascii(),
                    "cannot compare Unicode install and config sibling names; choose disjoint parents"
                );
                ensure!(
                    !config_leaf.eq_ignore_ascii_case(leaf),
                    "overlapping install and configuration"
                );
            }
            Ok(config_parent.join(config_leaf))
        }
        Err(e) => Err(e.into()),
    }
}
pub(super) async fn fresh(requested: Channel, destination: &Path) -> Result<()> {
    let absolute = std::path::absolute(destination)?;
    let leaf = absolute
        .file_name()
        .context("fresh installation needs a new directory name")?;
    let parent = fs::canonicalize(absolute.parent().context("no install parent")?)?;
    super::managed_dir::checked_install_dir(&parent)?;
    let destination = parent.join(leaf);
    match fs::symlink_metadata(&destination) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
        Ok(_) => {
            bail!("managed enrollment requires a new directory; existing installs are unchanged")
        }
    }
    let config = checked_config(&parent, leaf)?;
    let pinned_parent = File::open(&parent)?;
    let tmp = tempfile::Builder::new()
        .prefix(".oms-enroll-")
        .tempdir_in(&parent)?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let api = OfficialMetadataClient::production()?;
    let stable = api.resolve_for(Channel::Stable).await?;
    let coordinator = staged(tmp.path(), &api, stable, |source, proof| {
        proof.member().verify(&mut current_image()?)?;
        managed_entry::probe(source, proof.version())?;
        let out = tmp.path().join(COORDINATOR);
        let mut coordinator = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o500)
            .open(&out)?;
        let mut src = File::open(source)?;
        let (len, copy) = super::member_identity::MemberIdentity::copy_member(
            &mut src,
            &mut coordinator,
            proof.member().parts().0,
        )?;
        ensure!(
            len == proof.member().parts().0 && copy.parts() == proof.member().parts(),
            "bootstrap payload changed"
        );
        coordinator.sync_all()?;
        std::os::unix::fs::symlink(COORDINATOR, tmp.path().join("oms"))?;
        Ok((proof.version().clone(), proof.observation()))
    })
    .await?;
    let install = Install::initialize(tmp.path(), &config, coordinator.0, coordinator.1)?;
    let result = async {
        let selected = api.resolve_for(requested).await?;
        staged(tmp.path(), &api, selected, |src, proof| {
            install.activate(None, src, proof).map(|_| ())
        })
        .await?;
        File::open(tmp.path())?.sync_all()?;
        no_replace(&pinned_parent, tmp.path(), &destination)
    }
    .await;
    if let Err(e) = result {
        install.remove_own_unpublished_config();
        return Err(e);
    }
    // The staging basename no longer exists. Never recursively remove the
    // destination. An output failure cannot turn a committed install red.
    let _ = tmp.keep();
    if let Err(e) = pinned_parent.sync_all() {
        eprintln!("oms: installed, but directory sync failed: {e}");
    }
    let _ = writeln!(io::stdout().lock(), "OMS-MANAGED-INSTALL/2 {requested}");
    Ok(())
}
