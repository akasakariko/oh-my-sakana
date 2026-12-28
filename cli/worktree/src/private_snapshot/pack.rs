//! One explicit, already-authorized V2 SHA-1 pack/index pair.
//! No discovery, delta resolution, repository config, or path reopens.

use anyhow::{ensure, Context, Result};
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use gix_hash::ObjectId;
use gix_object::Kind;
use std::io::Read;

use super::{full_object_id, HASH, MAX_TREE_BYTES};

const MAX_PACK_BYTES: usize = 4 * 1024 * 1024;
const MAX_INDEX_BYTES: usize = 256 * 1024;
const MAX_PACK_OBJECTS: u32 = 4096;
const CHUNK: usize = 32 * 1024;

/// Identity of the entire one pair an operator has explicitly authorized
/// the host to read. This native descriptor does not itself issue consent.
/// The host must independently own the isolated snapshot directory and get
/// approval for this exact pair, including its bytes, before constructing it.
pub struct HostApprovedPack {
    pack: ObjectId,
    index: ObjectId,
    pack_bytes: usize,
    index_bytes: usize,
}

impl HostApprovedPack {
    pub fn after_explicit_host_approval(
        pack_checksum: &str,
        index_checksum: &str,
        pack_bytes: usize,
        index_bytes: usize,
    ) -> Result<Self> {
        let hash_bytes = HASH.len_in_bytes();
        ensure!(
            (gix_pack::data::header::SIZE + hash_bytes..=MAX_PACK_BYTES).contains(&pack_bytes)
                && (2 * hash_bytes..=MAX_INDEX_BYTES).contains(&index_bytes),
            "Private pack/index size is out of scope"
        );
        Ok(Self {
            pack: full_object_id(pack_checksum)?,
            index: full_object_id(index_checksum)?,
            pack_bytes,
            index_bytes,
        })
    }
}

pub(super) struct PinnedPack {
    dir: Dir,
    approved: HostApprovedPack,
}

impl PinnedPack {
    pub(super) fn new(dir: Dir, approved: HostApprovedPack) -> Self {
        Self { dir, approved }
    }

    pub(super) fn open(&self, check_live: &dyn Fn() -> Result<()>) -> Result<PackReader> {
        let expected = &self.approved;
        let index_name = format!("pack-{}.idx", expected.pack);
        let pack_name = format!("pack-{}.pack", expected.pack);
        // The names are derived from the approved full digest, never from
        // directory entries, user paths, or a repository-provided config.
        let index_bytes = read_exact(&self.dir, &index_name, expected.index_bytes, check_live)?;
        verify_in_memory(&index_bytes, expected.index, check_live)?;
        let index = gix_pack::index::File::from_data(index_bytes, index_name.into(), HASH)?;
        ensure!(
            index.version() == gix_pack::index::Version::V2
                && (1..=MAX_PACK_OBJECTS).contains(&index.num_objects())
                && index.pack_checksum() == expected.pack,
            "Private pack index does not match its approved scope"
        );

        let pack_bytes = read_exact(&self.dir, &pack_name, expected.pack_bytes, check_live)?;
        verify_in_memory(&pack_bytes, expected.pack, check_live)?;
        let pack = gix_pack::data::File::from_data(pack_bytes, pack_name.into(), HASH)?
            .with_alloc_limit_bytes(Some(MAX_TREE_BYTES));
        ensure!(
            pack.version() == gix_pack::data::Version::V2
                && pack.num_objects() == index.num_objects()
                && pack.checksum() == expected.pack,
            "Private pack does not match its approved index"
        );
        check_live()?;
        Ok(PackReader {
            index,
            pack,
            inflate: gix_zlib::Inflate::default(),
        })
    }
}

fn read_exact(
    dir: &Dir,
    name: &str,
    expected: usize,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<Vec<u8>> {
    check_live()?;
    let entry = dir.symlink_metadata(name)?;
    ensure!(
        entry.is_file() && entry.len() == expected as u64,
        "Private pack member is not an exact-size regular file"
    );
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    let file = dir.open_with(name, &options)?;
    let exact = |meta: &cap_std::fs::Metadata| {
        meta.is_file() && meta.nlink() == 1 && meta.len() == expected as u64
    };
    ensure!(
        exact(&file.metadata()?),
        "Private pack member is shared or changed"
    );
    let mut bounded = file.take(expected as u64 + 1);
    let mut data = Vec::with_capacity(expected);
    let mut scratch = [0u8; CHUNK];
    loop {
        check_live()?;
        let n = bounded.read(&mut scratch)?;
        if n == 0 {
            break;
        }
        ensure!(n <= expected - data.len(), "Private pack size changed");
        data.extend_from_slice(&scratch[..n]);
    }
    ensure!(
        data.len() == expected && exact(&bounded.get_ref().metadata()?),
        "Private pack member is shared or changed"
    );
    check_live()?;
    Ok(data)
}

fn verify_in_memory(
    bytes: &[u8],
    expected: ObjectId,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let payload = bytes
        .len()
        .checked_sub(HASH.len_in_bytes())
        .context("Missing private pack checksum")?;
    ensure!(
        &bytes[payload..] == expected.as_slice(),
        "Private pack member checksum differs from approval"
    );
    // The crate's verify_checksum() can try to reopen its path. Only hash
    // the bounded, anchor-read bytes that this capture will actually use.
    let mut hasher = gix_hash::hasher(HASH);
    for chunk in bytes[..payload].chunks(CHUNK) {
        check_live()?;
        hasher.update(chunk);
    }
    ensure!(
        hasher.try_finalize()? == expected,
        "Private pack member checksum differs from captured bytes"
    );
    check_live()
}

pub(super) struct PackReader {
    index: gix_pack::index::File<Vec<u8>>,
    pack: gix_pack::data::File<Vec<u8>>,
    inflate: gix_zlib::Inflate,
}

impl PackReader {
    pub(super) fn object(&mut self, id: ObjectId, want: Kind, limit: usize) -> Result<Vec<u8>> {
        let i = self
            .index
            .lookup(id)
            .context("Approved object is unavailable in the named private pack")?;
        let offset = self.index.pack_offset_at_index(i);
        let pack_end = self.pack.pack_end() as u64;
        ensure!(
            (gix_pack::data::header::SIZE as u64..pack_end).contains(&offset),
            "Private pack object offset is out of bounds"
        );
        let entry = self.pack.entry(offset)?;
        ensure!(
            !entry.header.is_delta(),
            "Delta-packed private source is unsupported; use a host-normalized loose snapshot"
        );
        ensure!(
            entry.header.as_kind() == Some(want)
                && entry.decompressed_size <= limit as u64
                && entry.data_offset < pack_end,
            "Private pack object kind or size is out of scope"
        );
        let mut body = vec![0; entry.decompressed_size as usize];
        let consumed = self
            .pack
            .decompress_entry(&entry, &mut self.inflate, &mut body)?;
        ensure!(
            consumed != 0
                && entry
                    .data_offset
                    .checked_add(consumed as u64)
                    .is_some_and(|end| end <= pack_end)
                && gix_object::compute_hash(HASH, want, &body)? == id,
            "Private pack object differs from approved identity"
        );
        Ok(body)
    }
}
