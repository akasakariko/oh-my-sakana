//! Read-only, test-built precursor to a first-adoption writer. No result is a
//! retained authorization to write. A writer must repeat admission under its
//! exclusive transaction lock. A request must already have passed normal
//! release verification; a pathname, tag or descriptor cannot establish it.

use super::*;
use sha2::{Digest, Sha256};

const MAX_DESCRIPTOR: usize = 1024;

#[derive(Debug, Eq, PartialEq)]
enum Admission {
    Unconfirmed,
    RetryPrepared,
    AlreadyCommitted,
}

struct Request<'a> {
    version: &'a Version,
    channel: Channel,
    fresh_stage: &'a Dir,
}

// The resolver supplies the pinned receipt directory for this install key in
// the actual user's config namespace, not a path read from the descriptor.
fn inspect(
    install: &Dir,
    request: &Request<'_>,
    resolve: impl FnOnce(&str) -> Result<Option<Dir>>,
) -> Admission {
    checked(install, request, resolve).unwrap_or(Admission::Unconfirmed)
}

fn missing(dir: &Dir, name: &str) -> Result<bool> {
    match dir.symlink_metadata(name) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

fn image(meta: &Metadata) -> bool {
    owned(meta)
        && meta.mode() & 0o7111 == 0o0111
        && (1..=super::super::MAX_BINARY).contains(&meta.len())
}

// Compare every byte (including any final tail); the digest separately binds
// those bytes to what the descriptor recorded at preparation.
fn exact_digest(mut fresh: cap_std::fs::File, mut selected: cap_std::fs::File) -> Result<String> {
    let left = fresh.metadata()?;
    let right = selected.metadata()?;
    ensure!(
        image(&left) && image(&right) && left.len() == right.len(),
        "image mismatch"
    );
    let (mut a, mut b) = ([0u8; 8192], [0u8; 8192]);
    let mut remaining = left.len();
    let mut hash = Sha256::new();
    while remaining > 0 {
        let n = remaining.min(a.len() as u64) as usize;
        fresh.read_exact(&mut a[..n])?;
        selected.read_exact(&mut b[..n])?;
        ensure!(a[..n] == b[..n], "candidate bytes differ");
        hash.update(&a[..n]);
        remaining -= n as u64;
    }
    ensure!(
        fresh.read(&mut a[..1])? == 0 && selected.read(&mut b[..1])? == 0,
        "unexpected tail"
    );
    Ok(format!("{:x}", hash.finalize()))
}

fn id(meta: &Metadata) -> String {
    format!("{}:{}", meta.dev(), meta.ino())
}

fn encode_descriptor(
    generation: &str,
    key: &str,
    receipts: &Dir,
    request: &Request<'_>,
    next: &Metadata,
    digest: &str,
    predecessor: &str,
) -> Result<String> {
    let record = format!(
        "OMS-FIRST 2\n{generation}\n{key}\n{}\n{}\n{}\n{}:{}\n{digest}\n{predecessor}\n",
        id(&receipts.dir_metadata()?),
        request.version,
        request.channel.text(),
        id(next),
        next.len(),
    );
    ensure!(record.len() <= MAX_DESCRIPTOR, "descriptor too long");
    Ok(record)
}

#[path = "unix_first_prepare.rs"]
mod preparation;
pub(in crate::update) use preparation::adopt_held;

fn checked(
    install: &Dir,
    request: &Request<'_>,
    resolve: impl FnOnce(&str) -> Result<Option<Dir>>,
) -> Result<Admission> {
    validate_parent(install)?;
    validate_private(request.fresh_stage)?;
    ensure!(
        request.channel.accepts(request.version) && request.version.to_string().len() <= 256,
        "invalid requested release"
    );
    let state = private_child(install, STATE, false)?.context("missing install state")?;
    let _lock = lock(&state, false)?.context("missing writer lock")?;
    match evidence(install, &state, request, None, resolve)? {
        Evidence::Active => Ok(Admission::AlreadyCommitted),
        Evidence::Pending(p) => {
            let slots = slots(&state)?;
            p.layout(&slots, false)?;
            Ok(Admission::RetryPrepared)
        }
    }
}

enum Evidence {
    Active,
    Pending(Pending),
}

struct Pending {
    intent: Dir,
    receipts: Dir,
    generation: String,
    next: FileId,
    receipt: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Layout {
    Empty,
    Anchored,
    Bound,
}

impl Pending {
    // A directory alone has no generation proof. Do not claim it even if
    // empty. An exact anchor alone may be completed only by the locked writer.
    fn layout(&self, slots: &[Option<Slot>; 2], allow_anchor_only: bool) -> Result<Layout> {
        ensure!(slots[1].is_none(), "foreign second slot");
        for entry in self.receipts.entries()? {
            ensure!(
                entry?.file_name() == OsStr::new("a"),
                "unknown receipt entry"
            );
        }
        let nm = self.intent.symlink_metadata("next")?;
        ensure!(
            FileId::of(&nm) == self.next && nm.nlink() == if slots[0].is_some() { 2 } else { 1 },
            "unexpected retained candidate links"
        );
        let has_receipt = !missing(&self.receipts, "a")?;
        let Some(first) = &slots[0] else {
            ensure!(!has_receipt, "unbound receipt");
            return Ok(Layout::Empty);
        };
        let a = first.anchor.as_ref().context("unconfirmed empty slot")?;
        ensure!(
            a.inode == self.next && a.name == OsStr::new(&self.generation),
            "wrong first anchor"
        );
        if !has_receipt {
            ensure!(allow_anchor_only, "missing first receipt");
            return Ok(Layout::Anchored);
        }
        let f = open_file(&self.receipts, "a")?;
        ensure!(
            writable_private_file(&f.metadata()?),
            "invalid first receipt"
        );
        let mut actual = Vec::new();
        f.take(MAX_RECEIPT + 1).read_to_end(&mut actual)?;
        ensure!(actual == self.receipt.as_bytes(), "different first receipt");
        Ok(Layout::Bound)
    }
}

// Call only with this installation's transaction lock held. No mutation.
fn evidence(
    install: &Dir,
    state: &Dir,
    request: &Request<'_>,
    expected: Option<(u64, &str)>,
    resolve: impl FnOnce(&str) -> Result<Option<Dir>>,
) -> Result<Evidence> {
    let current = Observed::open(install)?;
    let slots = slots(state)?;
    let active = active_slot(&slots, current.as_ref())?;
    let key = read_install_key(install, state, active.is_some())?.context("missing install key")?;
    let receipts = resolve(&key)?.context("missing config namespace")?;
    validate_private(&receipts)?;
    let fresh = open_file(request.fresh_stage, BIN)?;
    let fresh_meta = fresh.metadata()?;
    ensure!(
        fresh_meta.nlink() == 1
            && image(&fresh_meta)
            && fresh_meta.dev() == install.dir_metadata()?.dev(),
        "expected independent fresh stage"
    );
    let fresh_dir = FileId::of(&request.fresh_stage.dir_metadata()?);
    ensure!(
        fresh_dir != FileId::of(&install.dir_metadata()?)
            && fresh_dir != FileId::of(&receipts.dir_metadata()?),
        "overlapping stage"
    );

    let compare = |selected| -> Result<String> {
        let digest = exact_digest(fresh, selected)?;
        if let Some((length, sha256)) = expected {
            ensure!(
                fresh_meta.len() == length && digest == sha256,
                "verified artifact mismatch"
            );
        }
        Ok(digest)
    };

    // A bound active receipt, not a pending descriptor, selects the channel.
    if active.is_some() {
        ensure!(
            selected(Some(&receipts), &slots, active, Some(request.version))?
                == Some(request.channel),
            "not the requested active release"
        );
        let public = open_file(install, BIN)?;
        ensure!(
            FileId::of(&public.metadata()?) != FileId::of(&fresh_meta),
            "stage is installed image"
        );
        compare(public)?;
        return Ok(Evidence::Active);
    }

    for item in state.entries()? {
        ensure!(
            matches!(
                item?.file_name().to_str(),
                Some(LOCK | INSTALL_KEY | FIRST_V2 | "a")
            ),
            "unknown first-adoption state"
        );
    }
    let intent = private_child(state, FIRST_V2, false)?.context("no prepared intent")?;
    for entry in intent.entries()? {
        let name = entry?.file_name();
        ensure!(
            matches!(name.to_str(), Some("descriptor" | "next" | "previous")),
            "unknown intent member"
        );
    }
    let descriptor = open_file(&intent, "descriptor")?;
    let dm = descriptor.metadata()?;
    ensure!(
        private_file(&dm) && dm.len() <= MAX_DESCRIPTOR as u64,
        "invalid descriptor"
    );
    let mut text = String::new();
    descriptor
        .take(MAX_DESCRIPTOR as u64 + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= MAX_DESCRIPTOR, "descriptor too long");
    let generation = text
        .lines()
        .nth(1)
        .filter(|g| valid_generation(OsStr::new(g)))
        .context("missing generation")?;

    // A future commit consumes this unique source entry. Never synthesize it
    // from an A anchor, even if public oms is now absent.
    let next = open_file(&intent, "next")?;
    let next_meta = next.metadata()?;
    ensure!(
        next_meta.dev() == fresh_meta.dev() && FileId::of(&next_meta) != FileId::of(&fresh_meta),
        "invalid retained candidate"
    );
    let digest = compare(next)?;
    let predecessor = match current {
        Some(current) => {
            let original = open_file(&intent, "previous")?.metadata()?;
            ensure!(
                owned(&original)
                    && original.nlink() >= 2
                    && FileId::of(&original) == current.id
                    && current.id != FileId::of(&next_meta),
                "predecessor mismatch"
            );
            format!(
                "previous:{}:{}:{}:{}",
                id(&original),
                original.len(),
                original.mtime(),
                original.mtime_nsec()
            )
        }
        None => {
            ensure!(missing(&intent, "previous")?, "unexpected predecessor");
            "absent".to_owned()
        }
    };
    let expected = encode_descriptor(
        generation,
        &key,
        &receipts,
        request,
        &next_meta,
        &digest,
        &predecessor,
    )?;
    ensure!(text == expected, "request/descriptor mismatch");
    Ok(Evidence::Pending(Pending {
        intent,
        receipts,
        generation: generation.to_owned(),
        next: FileId::of(&next_meta),
        receipt: format!(
            "{generation}\n{}\n{}\n",
            request.version,
            request.channel.text()
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt};
    use std::path::Path;

    const GEN: &str = "00112233445566778899aabbccddeeff";

    fn dir(p: &Path) -> Result<Dir> {
        fs::DirBuilder::new().mode(0o700).create(p)?;
        Ok(Dir::open_ambient_dir(p, ambient_authority())?)
    }

    fn regular(p: &Path, bytes: &[u8], mode: u32) -> Result<()> {
        fs::write(p, bytes)?;
        fs::set_permissions(p, fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    struct Example {
        root: tempfile::TempDir,
        install: Dir,
        config: Dir,
        fresh: Dir,
        key: String,
        version: Version,
    }

    impl Example {
        fn new(original: bool) -> Result<Self> {
            let root = tempfile::tempdir()?;
            let p = root.path();
            let install = dir(&p.join("bin"))?;
            let state_path = p.join("bin").join(STATE);
            if original {
                regular(&p.join("bin/oms"), b"old stable image", 0o755)?;
            }
            let key = ensure_install_key(&install)?;
            let config = dir(&p.join("config"))?;
            let receipt_path = p.join("config").join(&key);
            let _receipts = dir(&receipt_path)?;
            let _intent = dir(&state_path.join(FIRST_V2))?;
            let intent_path = state_path.join(FIRST_V2);
            let fresh = dir(&p.join("fresh"))?;
            let bytes = vec![0x5a; 16_391]; // include a short final chunk
            regular(&p.join("fresh/oms"), &bytes, 0o755)?;
            regular(&intent_path.join("next"), &bytes, 0o755)?;
            let prev = if original {
                fs::hard_link(p.join("bin/oms"), intent_path.join("previous"))?;
                let m = fs::metadata(p.join("bin/oms"))?;
                format!(
                    "previous:{}:{}:{}:{}:{}",
                    m.dev(),
                    m.ino(),
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec()
                )
            } else {
                "absent".into()
            };
            let ns = fs::metadata(&receipt_path)?;
            let next = fs::metadata(intent_path.join("next"))?;
            let digest = Sha256::digest(&bytes);
            let version = Version::new(1, 3, 0);
            let descriptor =
                format!(
                "OMS-FIRST 2\n{GEN}\n{key}\n{}:{}\n1.3.0\nstable\n{}:{}:{}\n{digest:x}\n{prev}\n",
                ns.dev(), ns.ino(), next.dev(), next.ino(), next.len(),
            );
            regular(
                &intent_path.join("descriptor"),
                descriptor.as_bytes(),
                0o600,
            )?;
            Ok(Self {
                root,
                install,
                config,
                fresh,
                key,
                version,
            })
        }

        fn observe(&self) -> Admission {
            inspect(
                &self.install,
                &Request {
                    version: &self.version,
                    channel: Channel::Stable,
                    fresh_stage: &self.fresh,
                },
                |key| private_child(&self.config, key, false),
            )
        }

        fn path(&self, member: &str) -> std::path::PathBuf {
            self.root
                .path()
                .join("bin")
                .join(STATE)
                .join(FIRST_V2)
                .join(member)
        }

        fn receipt(&self) -> std::path::PathBuf {
            self.root.path().join("config").join(&self.key).join("a")
        }

        fn bind_a(&self) -> Result<()> {
            let slot = self.root.path().join("bin").join(STATE).join("a");
            dir(&slot)?;
            fs::hard_link(self.path("next"), slot.join(GEN))?;
            regular(
                &self.receipt(),
                format!("{GEN}\n1.3.0\nstable\n").as_bytes(),
                0o600,
            )
        }
    }

    #[test]
    fn confirmed_predecessor_and_initial_absence_both_admit_without_writes() -> Result<()> {
        for original in [true, false] {
            let e = Example::new(original)?;
            let descriptor = fs::read(e.path("descriptor"))?;
            for phase in 0..2 {
                if phase == 1 {
                    e.bind_a()?;
                }
                assert_eq!(e.observe(), Admission::RetryPrepared);
                assert_eq!(fs::read(e.path("descriptor"))?, descriptor);
                assert!(e.path("next").exists());
                assert_eq!(e.receipt().exists(), phase == 1);
                assert_eq!(e.root.path().join("bin/oms").exists(), original);
                if original {
                    assert_eq!(e.install.read(BIN)?, b"old stable image");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn committed_wins_but_a_consumed_source_is_never_recreated() -> Result<()> {
        let e = Example::new(false)?;
        e.bind_a()?;
        let public = e.root.path().join("bin/oms");
        let good = fs::read(e.path("descriptor"))?;
        fs::rename(e.path("next"), &public)?; // model the single commit with inert data
        fs::write(e.path("descriptor"), b"old unrelated descriptor")?;
        assert_eq!(e.observe(), Admission::AlreadyCommitted);
        fs::remove_file(e.receipt())?;
        assert_eq!(e.observe(), Admission::Unconfirmed);
        regular(
            &e.receipt(),
            format!("{GEN}\n1.3.0\nstable\n").as_bytes(),
            0o600,
        )?;
        fs::write(e.path("descriptor"), good)?;
        let saved = e.root.path().join("moved public");
        fs::rename(public, saved)?;
        assert_eq!(e.observe(), Admission::Unconfirmed);
        assert!(!e.path("next").exists());
        Ok(())
    }

    #[test]
    fn same_tag_is_not_byte_or_predecessor_identity() -> Result<()> {
        let e = Example::new(true)?;
        let staged = e.root.path().join("fresh/oms");
        let old = fs::read(&staged)?;
        let mut different = old.clone();
        *different.last_mut().unwrap() ^= 1;
        fs::write(&staged, &different)?;
        assert_eq!(e.observe(), Admission::Unconfirmed);
        // Even equal images on both sides must match the prepared digest.
        fs::write(e.path("next"), &different)?;
        assert_eq!(e.observe(), Admission::Unconfirmed);
        fs::write(&staged, &old)?;
        fs::write(e.path("next"), &old)?;
        let alt = e.root.path().join("other original");
        regular(&alt, b"old stable image", 0o755)?;
        fs::rename(alt, e.root.path().join("bin/oms"))?;
        assert_eq!(e.observe(), Admission::Unconfirmed);
        Ok(())
    }

    #[test]
    fn different_namespace_or_request_cannot_reuse_intent() -> Result<()> {
        let e = Example::new(false)?;
        let other = dir(&e.root.path().join("other namespace"))?;
        let mut req = Request {
            version: &e.version,
            channel: Channel::Stable,
            fresh_stage: &e.fresh,
        };
        assert_eq!(
            inspect(&e.install, &req, |_| Ok(Some(other.try_clone()?))),
            Admission::Unconfirmed
        );
        let nightly: Version = "1.3.0-nightly.20261222.1".parse()?;
        req.version = &nightly;
        req.channel = Channel::Nightly;
        assert_eq!(
            inspect(&e.install, &req, |key| private_child(&e.config, key, false)),
            Admission::Unconfirmed
        );
        Ok(())
    }

    #[test]
    fn unknown_metadata_and_incomplete_a_refuse_without_repair() -> Result<()> {
        let e = Example::new(true)?;
        let field = e.path("descriptor");
        let good = fs::read(&field)?;
        for invalid in [b"OMS-FIRST 99\n".to_vec(), vec![b'x'; MAX_DESCRIPTOR + 1]] {
            fs::write(&field, &invalid)?;
            assert_eq!(e.observe(), Admission::Unconfirmed);
            assert_eq!(fs::read(&field)?, invalid);
        }
        fs::write(&field, good)?;
        regular(&e.path("unrecognized"), b"leave", 0o600)?;
        assert_eq!(e.observe(), Admission::Unconfirmed);
        assert_eq!(fs::read(e.path("unrecognized"))?, b"leave");
        fs::remove_file(e.path("unrecognized"))?;
        e.bind_a()?;
        fs::remove_file(e.receipt())?;
        assert_eq!(e.observe(), Admission::Unconfirmed);
        assert!(!e.receipt().exists());
        Ok(())
    }
}
