//! Windows enrollment publishes *only* a brand-new reserved directory. Initial
//! bootstrap and requested worker independently pass authenticated release
//! staging and the advertised role protocol. No release or legacy mutation.
use super::{
    managed_receipt::Receipt,
    managed_transfer::staged,
    managed_windows_fs::{Id, PinnedDir},
    managed_windows_install::{probe_observed, Install},
    managed_windows_layout::{Unpublished, PUBLIC_DIR, STORE},
    selected_release::OfficialMetadataClient,
    Channel,
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

fn private_stage(parent: &PinnedDir) -> Result<(String, PinnedDir, Id)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..32 {
        let name = format!(
            ".oms-enroll-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        match parent.create_private_dir(OsStr::new(&name)) {
            Ok(dir) => {
                let id = dir.id()?;
                return Ok((name, dir, id));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("no available private OMS staging directory")
}
fn discard_file(dir: &PinnedDir, leaf: &str) -> io::Result<()> {
    let n = OsStr::new(leaf);
    let id = match dir.image(n) {
        Ok((id, file)) => {
            drop(file);
            id
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    dir.discard_file(n, id)
}
fn discard_stage(parent: &PinnedDir, leaf: &str, expected: Id, worker: Option<&str>) -> Result<()> {
    // Never recursively wipe an arbitrary tree or follow a link. In an
    // exceptional failure an unknown extra entry is left for diagnosis.
    let n = OsStr::new(leaf);
    let root = parent.private_child(n)?;
    ensure!(
        root.id()? == expected,
        "unpublished OMS staging identity changed"
    );
    match root.private_child(OsStr::new(STORE)) {
        Ok(gens) => {
            let id = gens.id()?;
            if let Some(w) = worker {
                discard_file(&gens, w)?;
            }
            discard_file(&gens, "coordinator.json")?;
            discard_file(&gens, "config-id")?;
            discard_file(&gens, "config-home")?;
            drop(gens);
            root.discard_empty_dir(OsStr::new(STORE), id)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    discard_file(&root, "oms.exe")?;
    drop(root);
    parent.discard_empty_dir(n, expected)?;
    Ok(())
}
// The reserved public directory is not the temporary enrollment directory.
// Resolve its actual configuration independently before creating either one.
fn checked_config(parent: &PinnedDir) -> Result<PathBuf> {
    let raw = sakanacode_core::project_config::global_config_dir()
        .context("no OMS user config directory")?;
    let supplied = std::path::absolute(raw)?;
    match PinnedDir::open(&supplied) {
        Ok(home) => {
            ensure!(
                parent.id()? != home.id()? && !parent.beneath(&home)?,
                "overlapping install and user config"
            );
            Ok(home.path().to_owned())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let leaf = supplied.file_name().context("missing config name")?;
            let home_parent =
                PinnedDir::open(supplied.parent().context("missing config parent")?)?;
            if parent.id()? == home_parent.id()? {
                ensure!(
                    leaf.to_str().is_some_and(str::is_ascii)
                        && !leaf.eq_ignore_ascii_case(PUBLIC_DIR),
                    "overlapping or ambiguous install and user config"
                );
            }
            Ok(home_parent.path().join(leaf))
        }
        Err(e) => Err(e.into()),
    }
}
pub(super) async fn fresh(channel: Channel, dest: &Path) -> Result<()> {
    let target = std::path::absolute(dest)?;
    ensure!(
        Install::is_coordinator_destination(&target),
        "Windows managed install requires a new {PUBLIC_DIR} directory"
    );
    let parent = PinnedDir::open(target.parent().context("missing Windows install parent")?)?;
    parent
        .require_enrollment_parent()
        .context("checking Windows managed destination parent")?;
    let destination = parent.path().join(PUBLIC_DIR); // exact native leaf, not caller-supplied path text
    match fs::symlink_metadata(&destination) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
        Ok(_) => bail!("refusing to replace an existing OMS install directory"),
    }
    let config = checked_config(&parent)?;
    let (name, root, id) = private_stage(&parent)?;
    let stagepath = root.path().to_owned();
    let mut namespace: Option<Unpublished> = None;
    let mut possible_worker = None;
    let result = async {
        let api = OfficialMetadataClient::production()?;
        let stable = api.resolve_for(Channel::Stable).await?;
        let (version, obs) = staged(&stagepath, &api, stable, |src, proof| {
            let exe = std::env::current_exe()?;
            let here = PinnedDir::open(exe.parent().context("missing bootstrap directory")?)?;
            proof.member().verify(
                &mut here.regular(exe.file_name().context("missing bootstrap filename")?)?,
            )?;
            let source =
                PinnedDir::open(src.parent().context("missing official stage directory")?)?;
            let mut file = source.regular(src.file_name().context("missing archive member")?)?;
            let public = OsStr::new("oms.exe");
            let mut out = root.create_payload(public)?;
            let (len, identity) = super::member_identity::MemberIdentity::copy_member(
                &mut file,
                &mut out,
                proof.member().parts().0,
            )?;
            ensure!(
                len == proof.member().parts().0 && identity.parts() == proof.member().parts(),
                "Stable coordinator member changed"
            );
            out.sync_all()?;
            drop(out);
            let obs = proof.observation();
            probe_observed(&root, public, proof.version(), &obs, false)?;
            Ok((proof.version().clone(), obs))
        })
        .await?;
        let selected = api.resolve_for(channel).await?;
        staged(&stagepath, &api, selected, |src, proof| {
            let candidate = Receipt::from_proof(1, channel, proof)?;
            possible_worker = Some(candidate.file());
            let install = Install::initialize(root, &config, version, obs)?;
            let activated = install.activate(None, src, channel, proof);
            // Drop the staging root/generation handles before exclusive NTFS
            // publication, retaining only the new, disjoint config namespace.
            namespace = Some(install.into_unpublished()?);
            activated.map(|_| ())
        })
        .await?;
        parent.publish_fresh(OsStr::new(&name), id, OsStr::new(PUBLIC_DIR))?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(e) = result {
        if let Some(ns) = namespace {
            if let Err(clean) = ns.discard() {
                eprintln!("oms: unpublished user config cleanup: {clean}");
            }
        }
        if let Err(clean) = discard_stage(&parent, &name, id, possible_worker.as_deref()) {
            eprintln!("oms: unpublished staging cleanup: {clean}");
        }
        return Err(e);
    }
    // Release the special fresh-namespace cleanup handle before announcing
    // readiness, so ordinary independent opens never inherit its share mode.
    drop(namespace);
    // A subsequent console/output failure must not turn a committed install
    // into a reported transaction failure.
    let _ = writeln!(io::stdout().lock(), "OMS-MANAGED-INSTALL/2 {channel}");
    Ok(())
}
