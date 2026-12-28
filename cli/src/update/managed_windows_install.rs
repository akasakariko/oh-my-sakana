//! Windows backend for the shared managed receipt. No CLI admission lives
//! here; only the verified bootstrap/coordinator may call initialize/activate.
use super::{
    managed_receipt::{BootstrapReceipt, Receipt},
    managed_windows_fs::PinnedDir,
    managed_windows_layout::{physical_role, Layout, RolePath, PUBLIC_DIR},
    selected_release::{OfficialMemberProof, OfficialSourceObservation},
    Channel,
};
use anyhow::{bail, ensure, Context, Result};
use semver::Version;
use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

pub(super) struct Install {
    pub(super) root: PathBuf,
    layout: Layout,
}
impl Install {
    fn global_config() -> Result<PathBuf> {
        sakanacode_core::project_config::global_config_dir().context("no OMS user config directory")
    }
    pub(super) fn initialize(
        root: PinnedDir,
        version: Version,
        official: OfficialSourceObservation,
    ) -> Result<Self> {
        official.validate(&version, "stable")?;
        let bootstrap = serde_json::to_vec(&BootstrapReceipt { version, official })?;
        let root_path = root.path().to_owned();
        let layout = Layout::initialize(root, &Self::global_config()?, &bootstrap)?;
        let s = Self {
            root: root_path,
            layout,
        };
        if let Err(e) = s.revalidate() {
            if let Ok(ns) = s.into_unpublished() {
                if let Err(clean) = ns.discard() {
                    eprintln!("oms: unpublished namespace cleanup: {clean}");
                }
            }
            return Err(e);
        }
        Ok(s)
    }
    pub(super) fn open(root: &Path) -> Result<Self> {
        let layout = Layout::open(root)?;
        let s = Self {
            root: root.to_owned(),
            layout,
        };
        s.revalidate()?;
        Ok(s)
    }
    fn bootstrap(&self) -> Result<BootstrapReceipt> {
        let b: BootstrapReceipt = serde_json::from_slice(&self.layout.bootstrap()?)?;
        b.official.validate(&b.version, "stable")?;
        Ok(b)
    }
    fn revalidate(&self) -> Result<()> {
        self.layout.check_config()?;
        let b = self.bootstrap()?;
        let (_, mut f) = self.layout.root.image(OsStr::new("oms.exe"))?;
        b.official.verify_member(f.metadata()?.len(), &mut f)?;
        Ok(())
    }
    pub(super) fn read(&self) -> Result<Receipt> {
        let (_, bytes) = self.layout.state.read_selector()?;
        let r: Receipt = serde_json::from_slice(&bytes)?;
        r.check()?;
        Ok(r)
    }
    fn verify_image(&self, r: &Receipt) -> Result<()> {
        r.check()?;
        let (_, mut f) = self.layout.gens.image(OsStr::new(&r.file()))?;
        r.official.verify_member(f.metadata()?.len(), &mut f)?;
        Ok(())
    }
    pub(super) fn validate_active(&self, prior: &Receipt) -> Result<()> {
        self.revalidate()?;
        ensure!(
            self.read()? == *prior,
            "managed active generation changed; retry"
        );
        self.verify_image(prior)
    }
    pub(super) fn confirm_current(&self, exe: &Path) -> Result<Receipt> {
        let r = self.read()?;
        let Some(RolePath::Worker(root, digest)) = physical_role(exe)? else {
            bail!("not a managed worker");
        };
        ensure!(digest == r.member, "inactive managed worker; restart OMS");
        let expected = self.layout.gens.image(OsStr::new(&r.file()))?.0;
        let here = PinnedDir::open(exe.parent().context("missing worker parent")?)?;
        ensure!(
            here.id()? == self.layout.gens.id()?
                && PinnedDir::open(&root)?.id()? == self.layout.root.id()?,
            "managed worker namespace changed"
        );
        ensure!(
            here.image(exe.file_name().context("missing worker name")?)?
                .0
                == expected,
            "worker identity changed"
        );
        self.validate_active(&r)?;
        Ok(r)
    }
    fn stage_name() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        format!(
            ".oms-image-{}-{}.exe",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }
    pub(super) fn activate(
        &self,
        prior: Option<&Receipt>,
        staged: &Path,
        channel: Channel,
        proof: &OfficialMemberProof<'_>,
    ) -> Result<Receipt> {
        self.revalidate()?;
        let writer = self.layout.state.writer()?;
        if let Some(prior) = prior {
            self.validate_active(prior)?;
        } else {
            match self.layout.state.read_selector() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                _ => bail!("refusing to enroll occupied OMS state"),
            }
        }
        let generation = prior
            .map_or(0, |r| r.generation)
            .checked_add(1)
            .context("generation exhausted")?;
        let r = Receipt::from_proof(generation, channel, proof)?;
        // A source handle from the official staging callback is still verified
        // during *our* copy. Do not publish a filename from the producer.
        let src_dir = PinnedDir::open(staged.parent().context("missing stage parent")?)?;
        ensure!(
            src_dir.beneath(&self.layout.root)?,
            "official staging outside the protected OMS install"
        );
        let source_name = staged.file_name().context("missing stage name")?;
        let finish = |candidate: &Receipt| -> Result<()> {
            self.verify_image(candidate)?;
            self.revalidate()?;
            if let Some(prior) = prior {
                self.validate_active(prior)?;
            }
            let mut bytes = serde_json::to_vec(candidate)?;
            bytes.push(b'\n');
            writer.commit(&bytes, prior.is_none())?;
            Ok(())
        };
        // A still-running worker of the same digest may remain mapped after
        // A -> B. Reuse only verified bytes; don't ask NTFS to rename over
        // that immutable name. The selected official member must still smoke.
        match self.layout.gens.image(OsStr::new(&r.file())) {
            Ok((_, mut existing)) => {
                r.official
                    .verify_member(existing.metadata()?.len(), &mut existing)?;
                drop(existing);
                probe_observed(&src_dir, source_name, &r.version, &r.official, true)?;
                finish(&r)?;
                return Ok(r);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let mut source = src_dir.regular(source_name)?;
        let mut tmp = None;
        for _ in 0..32 {
            let n = Self::stage_name();
            match self.layout.gens.create_payload(OsStr::new(&n)) {
                Ok(f) => {
                    tmp = Some((n, f));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let (name, mut output) = tmp.context("managed staging occupied")?;
        let id = self.layout.gens.handle_id(&output)?;
        let result = (|| -> Result<Receipt> {
            let (len, member) = super::member_identity::MemberIdentity::copy_member(
                &mut source,
                &mut output,
                proof.member().parts().0,
            )?;
            ensure!(
                len == proof.member().parts().0 && member.parts() == proof.member().parts(),
                "staged OMS changed"
            );
            output.sync_all()?;
            drop(output);
            probe_observed(&src_dir, source_name, &r.version, &r.official, true)?;
            let dst = r.file();
            match self
                .layout
                .gens
                .publish_image(OsStr::new(&name), OsStr::new(&dst), id)
            {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
            finish(&r)?;
            Ok(r)
        })();
        // If already published there is nothing under the temporary name. An
        // orphan immutable image after a later failure is not an activation.
        let _ = self.layout.gens.discard_file(OsStr::new(&name), id);
        result
    }
    pub(super) fn into_unpublished(self) -> io::Result<super::managed_windows_layout::Unpublished> {
        self.layout.into_unpublished()
    }
    pub(super) fn launch_active(&self, args: &[OsString]) -> Result<ExitStatus> {
        let r = self.read()?;
        self.validate_active(&r)?;
        let mut child = self
            .layout
            .gens
            .spawn_verified(OsStr::new(&r.file()), args, |f| {
                r.official
                    .verify_member(f.metadata()?.len(), f)
                    .map_err(io::Error::other)
            })?;
        Ok(child.wait()?)
    }
    pub(super) fn launch_coordinator(&self, args: &[OsString]) -> Result<ExitStatus> {
        self.revalidate()?;
        let b = self.bootstrap()?;
        let mut child = self
            .layout
            .root
            .spawn_verified(OsStr::new("oms.exe"), args, |f| {
                b.official
                    .verify_member(f.metadata()?.len(), f)
                    .map_err(io::Error::other)
            })?;
        Ok(child.wait()?)
    }
    pub(super) fn confirm_silently(&self, args: &[OsString]) -> Result<ExitStatus> {
        self.revalidate()?;
        let b = self.bootstrap()?;
        let mut child = self.layout.root.spawn_with_stdio(
            OsStr::new("oms.exe"),
            args,
            |f| {
                b.official
                    .verify_member(f.metadata()?.len(), f)
                    .map_err(io::Error::other)
            },
            Stdio::null(),
            Stdio::null(),
            Stdio::null(),
        )?;
        Ok(child.wait()?)
    }
    pub(super) fn is_coordinator_destination(target: &Path) -> bool {
        target
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(PUBLIC_DIR))
    }
}
pub(super) fn probe_observed(
    dir: &PinnedDir,
    name: &OsStr,
    version: &Version,
    official: &OfficialSourceObservation,
    archive: bool,
) -> Result<()> {
    for (args, expected) in [
        (
            vec![
                OsString::from("--oms-managed-probe-v2"),
                OsString::from(version.to_string()),
            ],
            format!("OMS-MANAGED/2 {version}\n"),
        ),
        (
            vec![OsString::from("--version")],
            format!("oms {version}\n"),
        ),
    ] {
        let mut capture = tempfile::tempfile()?;
        let verify = |f: &mut std::fs::File| {
            official
                .verify_member(f.metadata()?.len(), f)
                .map_err(io::Error::other)
        };
        let mut child = if archive {
            dir.spawn_archive_probe(name, &args, verify, capture.try_clone()?)
                .context("checking and launching private extracted Windows member")?
        } else {
            dir.spawn_with_stdio(
                name,
                &args,
                verify,
                Stdio::null(),
                capture.try_clone()?.into(),
                Stdio::null(),
            )?
        };
        let end = Instant::now() + super::SMOKE_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                bail!("managed candidate probe timed out");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        capture.rewind()?;
        let mut bytes = Vec::new();
        capture.take(512).read_to_end(&mut bytes)?;
        ensure!(
            status.success() && bytes == expected.as_bytes(),
            "selected release failed managed or public version probe; installation unchanged"
        );
    }
    Ok(())
}
