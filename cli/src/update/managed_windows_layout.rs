//! Windows-only per-install namespace. The caller authenticates the Stable
//! coordinator and workers; this layer binds their receipts to NTFS objects.
use super::managed_windows_fs::{Id, PinnedDir};
use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};
pub(super) const PUBLIC_DIR: &str = "oms-managed-v2";
pub(super) const STORE: &str = ".oms-generations-v2";
const CONFIG: &str = ".oms-channels-v2";
const BIND: &str = "config-id";
pub(super) enum RolePath {
    Coordinator(PathBuf),
    Worker(PathBuf, String),
}
fn is(n: Option<&OsStr>, s: &str) -> bool {
    n.is_some_and(|n| n.eq_ignore_ascii_case(s))
}
fn bad(s: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}
/// Classify from the reserved directory and public name even if all state
/// is absent. A subsequent missing/malformed namespace is an error, not legacy.
pub(super) fn role_path(exe: &Path) -> io::Result<Option<RolePath>> {
    let Some(parent) = exe.parent() else {
        return Ok(None);
    };
    if is(parent.file_name(), PUBLIC_DIR) {
        if !is(exe.file_name(), "oms.exe") {
            return Err(bad("unknown image in reserved OMS install path"));
        }
        return Ok(Some(RolePath::Coordinator(parent.to_owned())));
    }
    if !is(parent.file_name(), STORE) {
        return Ok(None);
    }
    let root = parent
        .parent()
        .ok_or_else(|| bad("managed worker without install root"))?;
    if !is(root.file_name(), PUBLIC_DIR) {
        return Err(bad("managed worker outside reserved install path"));
    }
    let hash = exe
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|n| n.strip_prefix("oms-worker-"))
        .and_then(|n| n.strip_suffix(".exe"))
        .filter(|h| {
            h.len() == 64
                && h.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
        .ok_or_else(|| bad("invalid managed worker filename"))?;
    Ok(Some(RolePath::Worker(root.to_owned(), hash.to_owned())))
}
/// Win32 may report the original (including 8.3) spelling of an image. Always
/// classify the normalized physical filename; never fall back to unmanaged
/// because an existing managed directory had a different on-disk spelling.
pub(super) fn physical_role(image: &Path) -> io::Result<Option<RolePath>> {
    let raw = role_path(image);
    let physical = std::fs::canonicalize(image)?;
    let role = role_path(&physical)?;
    if role.is_none() {
        if raw?.is_some() {
            return Err(bad(
                "reserved OMS entry points outside the managed installation",
            ));
        }
        // A complete managed directory may have been moved or renamed while
        // stopped. A surviving reserved namespace is still managed state:
        // refuse the displaced coordinator rather than enabling legacy update.
        for candidate in [image, physical.as_path()] {
            if !is(candidate.file_name(), "oms.exe") {
                continue;
            }
            if let Some(parent) = candidate.parent() {
                match std::fs::symlink_metadata(parent.join(STORE)) {
                    Ok(_) => return Err(bad("managed OMS directory was moved or renamed")),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
            }
        }
        return Ok(None);
    }
    let a = PinnedDir::open(image.parent().ok_or_else(|| bad("image has no parent"))?)?;
    let b = PinnedDir::open(
        physical
            .parent()
            .ok_or_else(|| bad("resolved image has no parent"))?,
    )?;
    let af = a.regular(image.file_name().ok_or_else(|| bad("image has no name"))?)?;
    let bf = b.regular(
        physical
            .file_name()
            .ok_or_else(|| bad("resolved image has no name"))?,
    )?;
    if a.id()? != b.id()? || a.handle_id(&af)? != b.handle_id(&bf)? {
        return Err(bad("managed executable physical identity changed"));
    }
    Ok(role)
}
pub(super) struct Layout {
    pub(super) root: PinnedDir,
    pub(super) gens: PinnedDir,
    pub(super) state: PinnedDir,
    fresh: bool,
    home_record: Vec<u8>,
}
impl Layout {
    fn home(path: &Path) -> io::Result<(PinnedDir, bool)> {
        match PinnedDir::open(path) {
            Ok(d) => Ok((d, false)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let d =
                    PinnedDir::open(path.parent().ok_or_else(|| bad("missing config parent"))?)?;
                let leaf = path.file_name().ok_or_else(|| bad("missing config name"))?;
                match d.create_private_dir(leaf) {
                    Ok(x) => Ok((x, true)),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        PinnedDir::open(path).map(|x| (x, false))
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }
    fn bind_home(home: &PinnedDir) -> io::Result<Vec<u8>> {
        use std::os::windows::ffi::OsStrExt;
        let mut record = format!("OMS-CHANNEL-HOME/2 {}\n", home.id()?.key()).into_bytes();
        for w in home.path().as_os_str().encode_wide() {
            record.extend_from_slice(&w.to_le_bytes());
        }
        if record.len() > 8192 {
            return Err(bad("OMS channel-home locator is too long"));
        }
        Ok(record)
    }
    fn bound_home(gens: &PinnedDir) -> io::Result<(PinnedDir, Vec<u8>)> {
        use std::os::windows::ffi::OsStringExt;
        let record = gens.record(OsStr::new("config-home"))?;
        let newline = record
            .iter()
            .position(|&c| c == b'\n')
            .ok_or_else(|| bad("invalid managed config-home locator"))?;
        let key = std::str::from_utf8(&record[..newline])
            .ok()
            .and_then(|h| h.strip_prefix("OMS-CHANNEL-HOME/2 "))
            .ok_or_else(|| bad("invalid managed home record header"))?;
        if key.len() != 49
            || !key.bytes().enumerate().all(|(i, b)| {
                if i == 16 {
                    b == b'-'
                } else {
                    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
                }
            })
        {
            return Err(bad("invalid managed home identity"));
        }
        let raw = &record[newline + 1..];
        if raw.is_empty() || raw.len() % 2 != 0 {
            return Err(bad("invalid managed UTF-16 config-home locator"));
        }
        let words: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|w| u16::from_le_bytes(*w))
            .collect();
        if words.contains(&0) {
            return Err(bad("NUL in managed config-home locator"));
        }
        let prefix: Vec<u16> = r"\\?\Volume{".encode_utf16().collect();
        if !words.starts_with(&prefix) {
            return Err(bad("managed home must be a canonical local volume path"));
        }
        let path = PathBuf::from(std::ffi::OsString::from_wide(&words));
        // PinnedDir restricts the input to a fixed local NTFS volume, checks
        // every component, and yields a canonical volume-GUID spelling.
        let home = PinnedDir::open(&path)?;
        if Self::bind_home(&home)? != record {
            return Err(bad("original OMS channel-home directory changed"));
        }
        Ok((home, record))
    }
    fn common(home: &PinnedDir, create: bool) -> io::Result<PinnedDir> {
        match home.private_child(OsStr::new(CONFIG)) {
            Ok(v) => Ok(v),
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match home.create_private_dir(OsStr::new(CONFIG)) {
                    Ok(v) => Ok(v),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        home.private_child(OsStr::new(CONFIG))
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }
    fn key(root: Id, gens: Id) -> String {
        format!("{}-{}", root.key(), gens.key())
    }
    pub(super) fn initialize(
        root: PinnedDir,
        config: &Path,
        bootstrap: &[u8],
        destination: &Path,
    ) -> io::Result<Self> {
        root.require_private()?;
        let (home, created) = Self::home(config)?;
        // Test the actual final directory, not a synthetic sibling that may
        // have different NTFS case-sensitivity or short-name semantics.
        match PinnedDir::open(destination) {
            Ok(dir) if dir.id()? == home.id()? => {
                if created {
                    let id = home.id()?;
                    drop(dir);
                    drop(home);
                    let parent = PinnedDir::open(
                        config
                            .parent()
                            .ok_or_else(|| bad("missing config parent"))?,
                    )?;
                    let leaf = config
                        .file_name()
                        .ok_or_else(|| bad("missing config name"))?;
                    // Native identity-preserving empty-directory removal;
                    // never remove an existing or externally populated tree.
                    parent.discard_empty_dir(leaf, id)?;
                }
                return Err(bad("overlapping install and user config"));
            }
            Ok(_) => return Err(bad("managed destination appeared during enrollment")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        if root.overlaps(&home)? {
            return Err(bad("overlapping install and user config"));
        }
        let home_record = Self::bind_home(&home)?;
        let gens = root.create_private_dir(OsStr::new(STORE))?;
        let base = Self::common(&home, true)?;
        let ns = Self::key(root.id()?, gens.id()?);
        // Never reuse an extant enrollment or choose a stale namespace.
        let state = base.create_private_state(OsStr::new(&ns))?;
        let result = (|| -> io::Result<()> {
            let binding = format!("{}\n", state.id()?.key());
            gens.record_new(OsStr::new(BIND), binding.as_bytes())?;
            gens.record_new(OsStr::new("config-home"), &home_record)?;
            gens.record_new(OsStr::new("coordinator.json"), bootstrap)?;
            state.create_writer()?;
            Ok(())
        })();
        if let Err(e) = result {
            if let Err(clean) = state.discard_unpublished_state() {
                eprintln!("oms: unpublished namespace cleanup: {clean}");
            }
            return Err(e);
        }
        Ok(Self {
            root,
            gens,
            state,
            fresh: true,
            home_record,
        })
    }
    pub(super) fn open(root: &Path) -> io::Result<Self> {
        if !is(root.file_name(), PUBLIC_DIR) {
            return Err(bad("expected reserved OMS install root"));
        }
        let root = PinnedDir::open(root)?;
        root.require_private()?;
        let gens = root.private_child(OsStr::new(STORE))?;
        let (home, home_record) = Self::bound_home(&gens)?;
        if root.overlaps(&home)? {
            return Err(bad("overlapping install and user config"));
        }
        let base = Self::common(&home, false)?;
        let state = base.private_child(OsStr::new(&Self::key(root.id()?, gens.id()?)))?;
        let s = Self {
            root,
            gens,
            state,
            fresh: false,
            home_record,
        };
        s.check_config()?;
        Ok(s)
    }
    pub(super) fn into_unpublished(self) -> io::Result<Unpublished> {
        if !self.fresh {
            return Err(bad("active OMS installation is not disposable"));
        }
        Ok(Unpublished(self.state))
    }
    pub(super) fn check_config(&self) -> io::Result<()> {
        self.root.require_private()?;
        self.gens.require_private()?;
        self.state.require_private()?;
        let expected = format!("{}\n", self.state.id()?.key());
        if self.gens.record(OsStr::new(BIND))? != expected.as_bytes()
            || self.gens.record(OsStr::new("config-home"))? != self.home_record
        {
            return Err(bad("managed OMS user config identity changed"));
        }
        Ok(())
    }
    pub(super) fn bootstrap(&self) -> io::Result<Vec<u8>> {
        self.gens.record(OsStr::new("coordinator.json"))
    }
}

pub(super) struct Unpublished(PinnedDir);
impl Unpublished {
    pub(super) fn discard(self) -> io::Result<()> {
        self.0.discard_unpublished_state()
    }
}
