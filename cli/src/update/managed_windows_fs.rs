//! Native building blocks for the separately enrolled Windows updater.
//! These primitives alone do not authorize an installation: enrollment must
//! establish a private, current-user-owned tree and authenticate both roles.
use std::ffi::{c_void, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::mem::{offset_of, size_of};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};

type Handle = *mut c_void;
const READ_ATTR: u32 = 0x80;
const DELETE: u32 = 0x10000;
const READ: u32 = 0x80000000;
const WRITE: u32 = 0x40000000;
const SHARE_READ: u32 = 1;
const NO_FOLLOW: u32 = 0x00200000;
const DIRECTORY: u32 = 0x02000000;
const REPARSE: u32 = 0x400;
const LOCAL_DISK: u32 = 3;

#[repr(C)]
#[derive(Default, Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct Id {
    volume: u64,
    object: [u8; 16],
}
#[repr(C)]
#[derive(Default)]
struct Standard {
    allocation: i64,
    eof: i64,
    links: u32,
    deleting: u8,
    directory: u8,
}
#[repr(C)]
struct Rename {
    flags: u32,
    root: Handle,
    bytes: u32,
    name: [u16; 1],
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumeInformationByHandleW(
        h: Handle,
        volume: *mut u16,
        volume_len: u32,
        serial: *mut u32,
        max: *mut u32,
        flags: *mut u32,
        fs: *mut u16,
        fs_len: u32,
    ) -> i32;
    fn GetFileInformationByHandleEx(h: Handle, class: i32, out: *mut c_void, n: u32) -> i32;
    fn SetFileInformationByHandle(h: Handle, class: i32, info: *const c_void, n: u32) -> i32;
}
fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}
fn check(rc: i32) -> io::Result<()> {
    if rc == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn object_id(f: &File) -> io::Result<Id> {
    let mut id = Id::default();
    // SAFETY: class FileIdInfo (18) writes a FILE_ID_INFO into a live buffer.
    check(unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle(),
            18,
            (&mut id as *mut Id).cast(),
            size_of::<Id>() as u32,
        )
    })?;
    Ok(id)
}
fn standard(f: &File) -> io::Result<Standard> {
    let mut data = Standard::default();
    // SAFETY: FileStandardInfo (1) and a writable FILE_STANDARD_INFO.
    check(unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle(),
            1,
            (&mut data as *mut Standard).cast(),
            size_of::<Standard>() as u32,
        )
    })?;
    Ok(data)
}
fn options(access: u32, share: u32) -> OpenOptions {
    let mut o = OpenOptions::new();
    o.read(access & READ != 0)
        .write(access & WRITE != 0)
        .access_mode(access)
        .share_mode(share)
        .custom_flags(NO_FOLLOW | DIRECTORY);
    o
}
fn checked(f: File, directory: bool) -> io::Result<File> {
    let m = f.metadata()?;
    let s = standard(&f)?;
    if m.file_attributes() & REPARSE != 0
        || s.deleting != 0
        || m.is_dir() != directory
        || (!directory && (!m.is_file() || s.links != 1))
    {
        return Err(invalid("expected an ordinary managed filesystem object"));
    }
    Ok(f)
}
fn component(s: &OsStr) -> io::Result<()> {
    // Reject ADS, DOS aliases, and names normalized differently by Win32 APIs.
    let w: Vec<_> = s.encode_wide().collect();
    if w.is_empty()
        || w.len() > 255
        || w.iter()
            .any(|&c| c < 32 || [34, 42, 47, 58, 60, 62, 63, 92, 124].contains(&c))
        || matches!(w.last(), Some(32 | 46))
    {
        return Err(invalid("invalid managed path component"));
    }
    let name = s.to_string_lossy();
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|x| {
            matches!(
                x,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }) {
        return Err(invalid("DOS device is not an OMS path component"));
    }
    Ok(())
}

/// All directories from a local NTFS volume root through the named directory
/// are opened in order without following a reparse point. Keep every handle
/// until completion; do not re-resolve the path after dropping the pins.
pub(crate) struct PinnedDir {
    path: PathBuf,
    pins: Vec<File>,
}
impl PinnedDir {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let mut iter = path.components();
        let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) =
            (iter.next(), iter.next())
        else {
            return Err(invalid("expected absolute local drive path"));
        };
        let letter = match prefix.kind() {
            Prefix::Disk(c) | Prefix::VerbatimDisk(c) if c.is_ascii_alphabetic() => c,
            _ => return Err(invalid("only local drive paths are supported")),
        };
        let dos = format!("{}:\\", char::from(letter));
        let wide: Vec<_> = dos.encode_utf16().chain(Some(0)).collect();
        // SAFETY: wide contains a terminated drive root.
        if unsafe { GetDriveTypeW(wide.as_ptr()) } != LOCAL_DISK {
            return Err(invalid("not a fixed local volume"));
        }
        let mut path = PathBuf::from(format!("\\\\?\\{dos}"));
        let pin = |p: &Path| checked(options(READ_ATTR, SHARE_READ).open(p)?, true);
        let root = pin(&path)?;
        let mut fs = [0u16; 16];
        // SAFETY: unrequested values are null; the filesystem buffer lives for the call.
        check(unsafe {
            GetVolumeInformationByHandleW(
                root.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        })?;
        if fs[..5] != [78, 84, 70, 83, 0] {
            return Err(invalid("managed install requires NTFS"));
        }
        let mut pins = vec![root];
        for c in iter {
            let Component::Normal(n) = c else {
                return Err(invalid("non-normal managed path"));
            };
            component(n)?;
            path.push(n);
            pins.push(pin(&path)?);
        }
        Ok(Self { path, pins })
    }
    fn dir(&self) -> &File {
        self.pins.last().expect("at least the volume root")
    }
    pub(crate) fn id(&self) -> io::Result<Id> {
        object_id(self.dir())
    }
    fn child(&self, n: &OsStr) -> io::Result<PathBuf> {
        component(n)?;
        Ok(self.path.join(n))
    }
    pub(crate) fn create_writer(&self) -> io::Result<()> {
        options(WRITE, 0)
            .create_new(true)
            .open(self.child(OsStr::new("writer"))?)?
            .sync_all()
    }
    /// No PID file, stale-lock reclamation or unlink. Windows releases the
    /// non-inheritable handle when its owner exits, including process kill.
    pub(crate) fn writer(&self) -> io::Result<Writer<'_>> {
        let f = checked(
            options(READ, 0).open(self.child(OsStr::new("writer"))?)?,
            false,
        )?;
        Ok(Writer {
            dir: self,
            _lease: f,
        })
    }
    /// stage_id is the identity captured while preparing the private new tree.
    /// It is a *directory*, not an executable rename/replacement in a legacy bin.
    pub(crate) fn publish_fresh(
        &self,
        stage: &OsStr,
        stage_id: Id,
        dest: &OsStr,
    ) -> io::Result<()> {
        // Concurrent handles on the staged directory are intentionally refused.
        let f = checked(
            options(READ_ATTR | DELETE, SHARE_READ).open(self.child(stage)?)?,
            true,
        )?;
        if object_id(&f)? != stage_id {
            return Err(invalid("staging directory changed"));
        }
        self.rename_handle(&f, dest, false)
    }
    fn rename_handle(&self, file: &File, name: &OsStr, replace: bool) -> io::Result<()> {
        component(name)?;
        let wide: Vec<_> = name.encode_wide().collect();
        let offset = offset_of!(Rename, name);
        let needed = size_of::<Rename>().max(offset + (wide.len() + 1) * 2);
        // Vec<usize> provides pointer alignment for FILE_RENAME_INFO and zero
        // initialization incl. the name terminator. Both handles stay live.
        let mut buf = vec![0usize; needed.div_ceil(size_of::<usize>())];
        let ptr = buf.as_mut_ptr().cast::<Rename>();
        // SAFETY: all header fields and trailing name lie in aligned buf.
        unsafe {
            (*ptr).flags = u32::from(replace);
            (*ptr).root = self.dir().as_raw_handle();
            (*ptr).bytes = (wide.len() * 2) as u32;
            std::ptr::copy_nonoverlapping(
                wide.as_ptr(),
                buf.as_mut_ptr().cast::<u8>().add(offset).cast(),
                wide.len(),
            );
            check(SetFileInformationByHandle(
                file.as_raw_handle(),
                3,
                ptr.cast(),
                needed as u32,
            ))
        }
    }
    /// Caller supplies the official member verifier; verification reads the
    /// same single-link file that remains pinned through native process spawn.
    pub(crate) fn spawn_verified(
        &self,
        image: &OsStr,
        args: &[OsString],
        verify: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<Child> {
        let path = self.child(image)?;
        if path
            .extension()
            .is_none_or(|x| !x.eq_ignore_ascii_case("exe"))
        {
            return Err(invalid("expected .exe worker"));
        }
        let mut f = checked(options(READ, SHARE_READ).open(&path)?, false)?;
        verify(&mut f)?;
        Command::new(path).args(args).spawn()
    }
}
pub(crate) struct Writer<'a> {
    dir: &'a PinnedDir,
    _lease: File,
}
impl Writer<'_> {
    /// Store only coordinator-validated serialized state. During replacement
    /// use a single same-directory NTFS rename; never delete the active state
    /// or temporarily move it out of place. Initial publication cannot clobber.
    pub(crate) fn commit(&self, bytes: &[u8], first: bool) -> io::Result<()> {
        if bytes.is_empty() || bytes.len() > 8192 {
            return Err(invalid("invalid selector size"));
        }
        let dest = OsStr::new("active.json");
        if !first {
            checked(
                options(READ, SHARE_READ).open(self.dir.child(dest)?)?,
                false,
            )?;
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut candidate = None;
        for _ in 0..32 {
            let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = self.dir.child(OsStr::new(&format!(
                ".oms-selector-{}-{nonce}.tmp",
                std::process::id()
            )))?;
            match options(WRITE | DELETE, 0).create_new(true).open(&path) {
                Ok(f) => {
                    candidate = Some(f);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let mut f = candidate.ok_or_else(|| {
            io::Error::new(io::ErrorKind::AlreadyExists, "selector staging occupied")
        })?;
        let result = (|| {
            f.write_all(bytes)?;
            f.sync_all()?;
            self.dir.rename_handle(&f, dest, !first)
        })();
        if result.is_err() {
            // Mark *our handle* delete-pending; never delete a path that could
            // now identify something else. Cleanup failure leaves an inert temp.
            let yes: u8 = 1;
            // SAFETY: FileDispositionInfo (4) reads one BOOLEAN.
            unsafe {
                SetFileInformationByHandle(f.as_raw_handle(), 4, (&yes as *const u8).cast(), 1);
            }
        }
        result
    }
}
