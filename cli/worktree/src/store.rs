//! Local objects only. No repository discovery, config, alternates, lazy fetch,
//! hooks, worktree filters, subprocesses, or external diff drivers.
use anyhow::{bail, ensure, Context, Result};
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use gix_hash::ObjectId;
use gix_object::Kind;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::{self, Read},
    path::Path,
};

use crate::{fs, Entry, FILES};
pub(crate) const HASH: gix_hash::Kind = gix_hash::Kind::Sha1;
const OBJ: usize = 2 * 1024 * 1024;
const PACKS: usize = 64 * 1024 * 1024;
const DELTA_CACHE_BYTES: usize = 4 * 1024 * 1024;
const DELTA_CACHE_ENTRIES: usize = 256;
type Pack = (
    gix_pack::index::File<Vec<u8>>,
    gix_pack::data::File<Vec<u8>>,
);

fn fanout_path(id: ObjectId) -> String {
    let hex = id.to_string();
    format!("{}/{}", &hex[..2], &hex[2..])
}

fn decode_loose(z: &[u8], limit: usize) -> Result<(Kind, Vec<u8>)> {
    let mut bytes = Vec::new();
    flate2::read::ZlibDecoder::new(z)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "Loose object exceeds its limit");
    let end = bytes
        .iter()
        .take(64)
        .position(|&c| c == 0)
        .context("object header")?;
    let (kind, size) = std::str::from_utf8(&bytes[..end])?
        .split_once(' ')
        .context("object header")?;
    let kind = Kind::from_bytes(kind.as_bytes())?;
    ensure!(size.parse::<usize>()? == bytes.len() - end - 1);
    Ok((kind, bytes.split_off(end + 1)))
}

fn verify_object(id: ObjectId, want: Kind, kind: Kind, data: &[u8]) -> Result<()> {
    ensure!(
        kind == want && gix_object::compute_hash(HASH, kind, data)? == id,
        "Object mismatch"
    );
    Ok(())
}

/// Read through an already-open, anchored objects directory. A private
/// committed import never discovers packs, alternates, or a missing object.
pub(crate) fn read_anchored_loose_object(
    objects: &Dir,
    id: ObjectId,
    want: Kind,
    body_limit: usize,
) -> Result<Vec<u8>> {
    let input_limit = body_limit.saturating_add(64 * 1024).min(OBJ);
    let output_limit = body_limit.saturating_add(64).min(OBJ);
    let bytes = fs::bytes(objects, Path::new(&fanout_path(id)), input_limit)?;
    let (kind, data) = decode_loose(&bytes, output_limit)?;
    ensure!(data.len() <= body_limit, "Object body exceeds its limit");
    verify_object(id, want, kind, &data)?;
    Ok(data)
}

struct DeltaEntry {
    kind: Kind,
    compressed_size: usize,
    data: Vec<u8>,
}

#[derive(Default)]
struct DeltaCache {
    entries: HashMap<(u32, u64), DeltaEntry>,
    order: VecDeque<(u32, u64)>,
    bytes: usize,
}

impl DeltaCache {
    fn put(&mut self, pack_id: u32, offset: u64, data: &[u8], kind: Kind, compressed_size: usize) {
        if data.len() > DELTA_CACHE_BYTES / 2 {
            return;
        }
        let key = (pack_id, offset);
        if let Some(prev) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(prev.data.len());
        }
        while (self.bytes + data.len() > DELTA_CACHE_BYTES
            || self.entries.len() >= DELTA_CACHE_ENTRIES)
            && !self.order.is_empty()
        {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(evicted) = self.entries.remove(&oldest) {
                    self.bytes = self.bytes.saturating_sub(evicted.data.len());
                }
            }
        }
        self.bytes += data.len();
        self.entries.insert(
            key,
            DeltaEntry {
                kind,
                compressed_size,
                data: data.to_vec(),
            },
        );
        self.order.push_back(key);
    }

    fn get(&self, pack_id: u32, offset: u64, out: &mut Vec<u8>) -> Option<(Kind, usize)> {
        let entry = self.entries.get(&(pack_id, offset))?;
        out.clear();
        out.extend_from_slice(&entry.data);
        Some((entry.kind, entry.compressed_size))
    }
}

struct PackCache<'a> {
    pack_id: u32,
    inner: &'a mut DeltaCache,
}

impl gix_pack::cache::DecodeEntry for PackCache<'_> {
    fn put(&mut self, _pack_id: u32, offset: u64, data: &[u8], kind: Kind, compressed_size: usize) {
        self.inner
            .put(self.pack_id, offset, data, kind, compressed_size);
    }

    fn get(&mut self, _pack_id: u32, offset: u64, out: &mut Vec<u8>) -> Option<(Kind, usize)> {
        self.inner.get(self.pack_id, offset, out)
    }
}

pub(crate) struct Store {
    pub dir: Dir,
    packs: Option<Vec<Pack>>,
    inflate: gix_zlib::Inflate,
    delta_cache: DeltaCache,
    trees: usize,
    allowance: usize,
    deadline: std::time::Instant,
}

impl Store {
    pub fn new(dir: Dir) -> Self {
        Self {
            dir,
            packs: None,
            inflate: gix_zlib::Inflate::default(),
            delta_cache: DeltaCache::default(),
            trees: 0,
            allowance: 64 * 1024 * 1024,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(8),
        }
    }
    fn ensure_packs(&mut self) -> Result<()> {
        if self.packs.is_none() {
            // Record the attempt even on error: never reread a large pack per path.
            self.packs = Some(vec![]);
            let dir = self
                .dir
                .open_dir_nofollow("objects")?
                .open_dir_nofollow("pack")?;
            let mut packs = Vec::new();
            let mut budget = PACKS;
            for (i, entry) in dir.entries()?.enumerate() {
                ensure!(i < 128, "Too many pack files");
                let name = entry?.file_name();
                let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".idx")) else {
                    continue;
                };
                if !stem
                    .strip_prefix("pack-")
                    .is_some_and(|id| id.len() == 40 && id.bytes().all(|c| c.is_ascii_hexdigit()))
                {
                    continue;
                }
                let idx = Path::new(&name);
                let dat = idx.with_extension("pack");
                let a = fs::bytes(&dir, idx, budget.min(4 * 1024 * 1024))?;
                budget -= a.len();
                let b = fs::bytes(&dir, &dat, budget)?;
                budget -= b.len();
                packs.push((
                    gix_pack::index::File::from_data(a, idx.into(), HASH)?,
                    gix_pack::data::File::from_data(b, dat, HASH)?
                        .with_alloc_limit_bytes(Some(OBJ)),
                ));
            }
            self.packs = Some(packs);
        }
        Ok(())
    }

    pub fn object(&mut self, id: ObjectId, want: Kind) -> Result<Vec<u8>> {
        ensure!(
            std::time::Instant::now() < self.deadline && self.allowance > 0,
            "Object budget exhausted"
        );
        let path = format!("objects/{}", fanout_path(id));
        let (kind, data) = match fs::bytes(&self.dir, Path::new(&path), OBJ) {
            Ok(z) => decode_loose(&z, OBJ)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.ensure_packs()?;
                let mut found = None;
                let packs = self.packs.as_deref().unwrap_or_default();
                for (pack_idx, (idx, pack)) in packs.iter().enumerate() {
                    if let Some(i) = idx.lookup(id) {
                        let entry = pack.entry(idx.pack_offset_at_index(i))?;
                        let mut out = Vec::new();
                        let mut cache = PackCache {
                            pack_id: pack_idx as u32,
                            inner: &mut self.delta_cache,
                        };
                        let result = pack.decode_entry(
                            entry,
                            &mut out,
                            &mut self.inflate,
                            &|id, _| {
                                idx.lookup(id)
                                    .map(|j| {
                                        pack.entry(idx.pack_offset_at_index(j)).map(
                                            gix_pack::data::decode::entry::ResolvedBase::InPack,
                                        )
                                    })
                                    .transpose()
                            },
                            &mut cache,
                        )?;
                        found = Some((result.kind, out));
                        break;
                    }
                }
                found.context("Object unavailable in local bounded store")?
            }
            Err(e) => return Err(e.into()),
        };
        self.checked_object(id, want, kind, data)
    }

    fn checked_object(
        &mut self,
        id: ObjectId,
        want: Kind,
        kind: Kind,
        data: Vec<u8>,
    ) -> Result<Vec<u8>> {
        self.allowance = self
            .allowance
            .checked_sub(data.len())
            .context("Object budget exhausted")?;
        verify_object(id, want, kind, &data)?;
        Ok(data)
    }

    fn head(&self) -> Result<Option<ObjectId>> {
        let raw = fs::bytes(&self.dir, Path::new("HEAD"), 4096)?;
        let head = std::str::from_utf8(&raw)?;
        let head = head
            .strip_suffix("\r\n")
            .or_else(|| head.strip_suffix('\n'))
            .unwrap_or(head);
        if let Some(name) = head.strip_prefix("ref: ") {
            ensure!(name.starts_with("refs/heads/") && fs::valid(Path::new(name)));
            match fs::bytes(&self.dir, Path::new(name), 128) {
                Ok(b) => {
                    return Ok(Some(ObjectId::from_hex(
                        std::str::from_utf8(&b)?.trim_end().as_bytes(),
                    )?))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            match fs::bytes(&self.dir, Path::new("packed-refs"), 1024 * 1024) {
                Ok(b) => {
                    for line in std::str::from_utf8(&b)?.lines() {
                        if let Some((id, r)) = line.split_once(' ') {
                            if name == r {
                                return Ok(Some(ObjectId::from_hex(id.as_bytes())?));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            return Ok(None);
        }
        Ok(Some(ObjectId::from_hex(head.as_bytes())?))
    }
    pub fn head_files(&mut self) -> Result<BTreeMap<String, Entry>> {
        let mut files = BTreeMap::new();
        if let Some(head) = self.head()? {
            let commit = self.object(head, Kind::Commit)?;
            let tree = gix_object::CommitRef::from_bytes(&commit, HASH)?.tree();
            self.tree(tree, "", 0, &mut files)?;
        }
        Ok(files)
    }
    fn tree(
        &mut self,
        id: ObjectId,
        base: &str,
        depth: usize,
        files: &mut BTreeMap<String, Entry>,
    ) -> Result<()> {
        ensure!(depth < 48 && self.trees < FILES);
        self.trees += 1;
        let data = self.object(id, Kind::Tree)?;
        for entry in gix_object::TreeRefIter::from_bytes(&data, HASH) {
            let entry = entry?;
            ensure!(files.len() < FILES);
            let n = std::str::from_utf8(entry.filename)?;
            if n.contains('/') || n.eq_ignore_ascii_case(".git") || !fs::valid(Path::new(n)) {
                bail!("Unsupported tree path")
            }
            let p = format!("{base}{n}");
            let mode = u32::from(entry.mode.value());
            if mode == 0o040000 {
                self.tree(entry.oid.to_owned(), &format!("{p}/"), depth + 1, files)?;
            } else {
                files.insert(
                    p,
                    Entry {
                        mode,
                        id: entry.oid.to_owned(),
                    },
                );
            }
        }
        Ok(())
    }
}
