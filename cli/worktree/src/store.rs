//! Local objects only. No repository discovery, config, alternates, lazy fetch,
//! hooks, worktree filters, subprocesses, or external diff drivers.
use anyhow::{bail, ensure, Context, Result};
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use gix_hash::ObjectId;
use gix_object::Kind;
use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::Path,
};

use crate::{fs, Entry, FILES};
pub(crate) const HASH: gix_hash::Kind = gix_hash::Kind::Sha1;
const OBJ: usize = 2 * 1024 * 1024;
const PACKS: usize = 64 * 1024 * 1024;
type Pack = (
    gix_pack::index::File<Vec<u8>>,
    gix_pack::data::File<Vec<u8>>,
);
pub(crate) struct Store {
    pub dir: Dir,
    packs: Option<Vec<Pack>>,
    trees: usize,
    allowance: usize,
    deadline: std::time::Instant,
}

impl Store {
    pub fn new(dir: Dir) -> Self {
        Self {
            dir,
            packs: None,
            trees: 0,
            allowance: 64 * 1024 * 1024,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(8),
        }
    }
    fn packs(&mut self) -> Result<&[Pack]> {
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
        Ok(self.packs.as_deref().unwrap_or_default())
    }

    pub fn object(&mut self, id: ObjectId, want: Kind) -> Result<Vec<u8>> {
        ensure!(
            std::time::Instant::now() < self.deadline && self.allowance > 0,
            "Object budget exhausted"
        );
        let hex = id.to_string();
        let path = format!("objects/{}/{}", &hex[..2], &hex[2..]);
        let (kind, data) = match fs::bytes(&self.dir, Path::new(&path), OBJ) {
            Ok(z) => {
                let mut buf = Vec::new();
                flate2::read::ZlibDecoder::new(&z[..])
                    .take(OBJ as u64 + 1)
                    .read_to_end(&mut buf)?;
                ensure!(buf.len() <= OBJ);
                let end = buf
                    .iter()
                    .take(64)
                    .position(|&c| c == 0)
                    .context("object header")?;
                let (kind, size) = std::str::from_utf8(&buf[..end])?
                    .split_once(' ')
                    .context("object header")?;
                let k = Kind::from_bytes(kind.as_bytes())?;
                ensure!(size.parse::<usize>()? == buf.len() - end - 1);
                (k, buf.split_off(end + 1))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut found = None;
                for (idx, pack) in self.packs()? {
                    if let Some(i) = idx.lookup(id) {
                        let entry = pack.entry(idx.pack_offset_at_index(i))?;
                        let mut out = Vec::new();
                        let result = pack.decode_entry(
                            entry,
                            &mut out,
                            &mut gix_zlib::Inflate::default(),
                            &|id, _| {
                                idx.lookup(id)
                                    .map(|j| {
                                        pack.entry(idx.pack_offset_at_index(j)).map(
                                            gix_pack::data::decode::entry::ResolvedBase::InPack,
                                        )
                                    })
                                    .transpose()
                            },
                            &mut gix_pack::cache::Never,
                        )?;
                        found = Some((result.kind, out));
                        break;
                    }
                }
                found.context("Object unavailable in local bounded store")?
            }
            Err(e) => return Err(e.into()),
        };
        self.allowance = self
            .allowance
            .checked_sub(data.len())
            .context("Object budget exhausted")?;
        ensure!(
            kind == want && gix_object::compute_hash(HASH, kind, &data)? == id,
            "Object mismatch"
        );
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
