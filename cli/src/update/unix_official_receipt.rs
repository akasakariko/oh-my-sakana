//! An optional, versioned publisher-source companion to the legacy channel
//! receipt. It is *not* an attestation of a managed startup role, a signed
//! manifest, or a proof the remote release cannot change. Only the existing
//! official-stage writer creates one. The same generation and executable
//! rename activate both receipts; a pending/inactive companion grants nothing.
//!
//! Preserve the legacy three-line receipt so an older official image can still
//! interpret it. A legacy writer can leave an inactive/stale companion behind.
//! Missing or stale provenance is explicitly unproved, never a role grant.
//! Like the surrounding transaction, this is a cooperative owner-controlled
//! protocol; it does not resist arbitrary rewriting by that same owner.

use super::*;
use crate::update::selected_release::{OfficialMemberProof, OfficialSourceObservation};
use std::io::{Seek, SeekFrom};

const RECORDS: [&str; 2] = ["a.official-v1", "b.official-v1"];
const PENDING_RECORDS: [&str; 2] = ["a.official-v1.pending", "b.official-v1.pending"];
const MAX_RECORD: u64 = 4096;

#[derive(Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OfficialReceipt {
    schema: u8,
    generation: String,
    slot: String,
    root: [u64; 2],
    member: [u64; 2],
    source: OfficialSourceObservation,
}

impl OfficialReceipt {
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn check_initial_replica(&self, size: u64, member: &mut File) -> Result<()> {
        member.seek(SeekFrom::Start(0))?;
        self.source.verify_member(size, member)
    }

    pub(super) fn prepare(
        install: &Dir,
        index: usize,
        generation: &str,
        metadata: &Metadata,
        proof: &OfficialMemberProof<'_>,
        candidate: &Version,
        channel: Channel,
    ) -> Result<Self> {
        // The caller has already checked the selected channel/version and
        // the actual staged member against this same borrowed official proof.
        let root = install.dir_metadata()?;
        let source = proof.observation();
        source.validate(candidate, channel.text())?;
        ensure!(
            valid_generation(OsStr::new(generation)),
            "invalid official observation generation"
        );
        Ok(Self {
            schema: 1,
            generation: generation.to_owned(),
            slot: SLOTS[index].to_owned(),
            root: [root.dev(), root.ino()],
            member: [metadata.dev(), metadata.ino()],
            source,
        })
    }
}

pub(super) fn reclaim_inactive(receipts: &Dir, index: usize) -> Result<()> {
    remove_receipt(receipts, RECORDS[index])?;
    remove_receipt(receipts, PENDING_RECORDS[index])
}

pub(super) fn write(receipts: &Dir, index: usize, record: &OfficialReceipt) -> Result<()> {
    let desired = serde_json::to_vec(record)?;
    ensure!(
        desired.len() as u64 <= MAX_RECORD,
        "oversized prepared official OMS observation"
    );
    let mut opts = OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .follow(FollowSymlinks::No)
        .mode(0o600);
    let mut pending = receipts.open_with(PENDING_RECORDS[index], &opts)?;
    pending.write_all(&desired)?;
    pending.sync_all()?;
    let proof = open_file(receipts, PENDING_RECORDS[index])?;
    let meta = proof.metadata()?;
    ensure!(
        writable_private_file(&meta) && FileId::of(&meta) == FileId::of(&pending.metadata()?),
        "invalid prepared official OMS observation"
    );
    let mut actual = Vec::new();
    proof.take(MAX_RECORD + 1).read_to_end(&mut actual)?;
    ensure!(
        actual == desired,
        "prepared official OMS observation changed"
    );
    receipts.rename(PENDING_RECORDS[index], receipts, RECORDS[index])?;
    Ok(())
}

/// Called only under the actual shared/exclusive installation lock, after the
/// base receipt has matched the generation of the observed executable.
pub(super) fn read(
    install: &Dir,
    receipts: Option<&Dir>,
    active: Option<usize>,
    selected: Option<&SelectedReceipt>,
    observed: Option<&Observed>,
) -> Result<Option<OfficialReceipt>> {
    let Some(((dir, index), selected)) = receipts.zip(active).zip(selected) else {
        return Ok(None);
    };
    let file = match open_file(dir, RECORDS[index]) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        private_file(&file.metadata()?),
        "invalid official OMS observation permissions"
    );
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_RECORD,
        "oversized official OMS observation"
    );
    let record: OfficialReceipt =
        serde_json::from_slice(&bytes).context("invalid official OMS observation")?;
    ensure!(
        record.schema == 1
            && valid_generation(OsStr::new(&record.generation))
            && record.slot == SLOTS[index],
        "invalid official OMS observation identity"
    );
    if record.generation != selected.generation {
        // A legacy writer can reuse the slot without knowing our companion
        // format. Do not bind old source metadata to the new image/receipt.
        return Ok(None);
    }
    let current = observed.context("missing observed OMS executable")?;
    let root = install.dir_metadata()?;
    ensure!(
        record.root == [root.dev(), root.ino()] && record.member == [current.id.0, current.id.1],
        "official OMS observation differs from physical installation"
    );
    record
        .source
        .validate(&selected.version, selected.channel.text())?;
    let mut pinned = current.handle.try_clone()?;
    pinned.seek(SeekFrom::Start(0))?;
    record.source.verify_member(current.size, &mut pinned)?;
    // Detect a changed leaf or size/stamp during the bounded hash; ordinary
    // same-owner writes outside the cooperative lock are still not a supported
    // protection model.
    ensure!(
        Observed::same(Some(current), Observed::open(install)?.as_ref()),
        "OMS changed during official source observation; retry"
    );
    Ok(Some(record))
}
