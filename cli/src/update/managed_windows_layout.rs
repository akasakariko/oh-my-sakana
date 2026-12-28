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
}
impl Layout {
    fn home(path: &Path, create: bool) -> io::Result<PinnedDir> {
        match PinnedDir::open(path) {
            Ok(d) => Ok(d),
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                let d =
                    PinnedDir::open(path.parent().ok_or_else(|| bad("missing config parent"))?)?;
                let leaf = path.file_name().ok_or_else(|| bad("missing config name"))?;
                match d.create_private_dir(leaf) {
                    Ok(x) => Ok(x),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => PinnedDir::open(path),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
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
    pub(super) fn initialize(root: PinnedDir, config: &Path, bootstrap: &[u8]) -> io::Result<Self> {
        root.require_private()?;
        let home = Self::home(config, true)?;
        if root.overlaps(&home)? {
            return Err(bad("overlapping install and user config"));
        }
        let gens = root.create_private_dir(OsStr::new(STORE))?;
        let base = Self::common(&home, true)?;
        let ns = Self::key(root.id()?, gens.id()?);
        // Never reuse an extant enrollment or choose a stale namespace.
        let state = base.create_private_state(OsStr::new(&ns))?;
        let result = (|| -> io::Result<()> {
            let binding = format!("{}\n", state.id()?.key());
            gens.record_new(OsStr::new(BIND), binding.as_bytes())?;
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
        })
    }
    pub(super) fn open(root: &Path, config: &Path) -> io::Result<Self> {
        if !is(root.file_name(), PUBLIC_DIR) {
            return Err(bad("expected reserved OMS install root"));
        }
        let root = PinnedDir::open(root)?;
        root.require_private()?;
        let gens = root.private_child(OsStr::new(STORE))?;
        let home = Self::home(config, false)?;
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
        if self.gens.record(OsStr::new(BIND))? != expected.as_bytes() {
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
