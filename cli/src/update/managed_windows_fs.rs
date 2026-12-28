//! Native building blocks for the separately enrolled Windows updater.
//! These primitives alone do not authorize an installation: enrollment must
//! establish a private, current-user-owned tree and authenticate both roles.
#[path = "managed_windows_security.rs"]
mod security;
use std::ffi::{c_void, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::{offset_of, size_of};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

type Handle = *mut c_void;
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
#[repr(C)]
pub(super) struct IoStatus {
    status: usize,
    info: usize,
}
#[repr(C)]
pub(super) struct NtString {
    length: u16,
    capacity: u16,
    data: *const u16,
}
#[repr(C)]
pub(super) struct Object {
    length: u32,
    root: Handle,
    name: *const NtString,
    flags: u32,
    security: *mut c_void,
    qos: *mut c_void,
}
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtDeleteFile(object: *const Object) -> i32;
    fn NtSetInformationFile(
        file: Handle,
        io: *mut IoStatus,
        info: *const c_void,
        len: u32,
        cls: i32,
    ) -> i32;
    fn NtCreateFile(
        file: *mut Handle,
        access: u32,
        object: *const Object,
        io: *mut IoStatus,
        allocation: *const i64,
        attrs: u32,
        share: u32,
        disp: u32,
        options: u32,
        ea: *const c_void,
        easize: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}
fn nt(status: i32) -> io::Result<()> {
    if status >= 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ))
    }
}
fn create_private_directory(
    parent: &File,
    name: &OsStr,
    sd: *mut c_void,
    disposable: bool,
) -> io::Result<File> {
    use std::os::windows::io::FromRawHandle;
    component(name)?;
    let w: Vec<u16> = name.encode_wide().collect();
    let bytes = u16::try_from(w.len() * 2).map_err(|_| invalid("oversize NT filename"))?;
    let n = NtString {
        length: bytes,
        capacity: bytes,
        data: w.as_ptr(),
    };
    let object = Object {
        length: size_of::<Object>() as u32,
        root: parent.as_raw_handle(),
        name: &n,
        flags: 0x40,
        security: sd,
        qos: std::ptr::null_mut(),
    };
    let mut io = IoStatus { status: 0, info: 0 };
    let mut raw = std::ptr::null_mut();
    // FILE_CREATE returns the newly created object itself; there is no
    // create/reopen interval. OPEN_REPARSE_POINT applies to the single leaf.
    nt(unsafe {
        NtCreateFile(
            &mut raw,
            READ | 0x00100000 | if disposable { DELETE } else { 0 },
            &object,
            &mut io,
            std::ptr::null(),
            0,
            SHARE_READ,
            2,
            1 | 0x20 | NO_FOLLOW,
            std::ptr::null(),
            0,
        )
    })?;
    Ok(unsafe { File::from_raw_handle(raw) })
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFinalPathNameByHandleW(file: Handle, path: *mut u16, size: u32, flags: u32) -> u32;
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

fn valid_guid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}
impl Id {
    pub(crate) fn key(self) -> String {
        use std::fmt::Write;
        let mut s = format!("{:016x}-", self.volume);
        for v in self.object {
            write!(&mut s, "{v:02x}").expect("String write");
        }
        s
    }
}
/// All directories from a local NTFS volume root through the named directory
/// are opened in order without following a reparse point. Keep every handle
/// until completion; do not re-resolve the path after dropping the pins.
pub(crate) struct PinnedDir {
    path: PathBuf,
    pins: Vec<File>,
    disposable_state: bool,
}
impl PinnedDir {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let mut iter = path.components();
        let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) =
            (iter.next(), iter.next())
        else {
            return Err(invalid("expected absolute local drive path"));
        };
        let initial = match prefix.kind() {
            Prefix::Disk(c) | Prefix::VerbatimDisk(c) if c.is_ascii_alphabetic() => {
                format!("\\\\?\\{}:\\", char::from(c))
            }
            Prefix::Verbatim(v)
                if v.to_str()
                    .and_then(|s| s.strip_prefix("Volume{"))
                    .and_then(|s| s.strip_suffix('}'))
                    .is_some_and(valid_guid) =>
            {
                format!("\\\\?\\{}\\", v.to_str().unwrap())
            }
            _ => {
                return Err(invalid(
                    "only local drive or volume GUID paths are supported",
                ))
            }
        };
        let wide: Vec<_> = initial.encode_utf16().chain(Some(0)).collect();
        if unsafe { GetDriveTypeW(wide.as_ptr()) } != LOCAL_DISK {
            return Err(invalid("not a fixed local volume"));
        }
        let mut path = PathBuf::from(initial);
        let pin = |p: &Path| checked(options(READ, SHARE_READ).open(p)?, true);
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
        // Resolve the root once to an immutable local volume namespace. Reject a
        // substituted drive or directory projection, rather than traversing a
        // user-mutable drive mapping for our subsequent absolute opens.
        let mut v = [0u16; 128];
        let n = unsafe {
            GetFinalPathNameByHandleW(root.as_raw_handle(), v.as_mut_ptr(), v.len() as u32, 1)
        } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        let name = v
            .get(..n)
            .and_then(|w| String::from_utf16(w).ok())
            .ok_or_else(|| invalid("invalid NTFS volume name"))?;
        let guid = name
            .strip_prefix("\\\\?\\Volume{")
            .and_then(|s| s.strip_suffix("}\\"))
            .ok_or_else(|| invalid("managed volume cannot be a directory projection"))?;
        if !valid_guid(guid) {
            return Err(invalid("unexpected volume GUID"));
        }
        path = PathBuf::from(OsString::from_wide(&v[..n]));
        let mut pins = vec![root];
        for c in iter {
            let Component::Normal(n) = c else {
                return Err(invalid("non-normal managed path"));
            };
            component(n)?;
            path.push(n);
            pins.push(pin(&path)?);
        }
        Ok(Self {
            path,
            pins,
            disposable_state: false,
        })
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
    pub(crate) fn handle_id(&self, f: &File) -> io::Result<Id> {
        object_id(f)
    }
    pub(crate) fn regular(&self, n: &OsStr) -> io::Result<File> {
        checked(options(READ, SHARE_READ).open(self.child(n)?)?, false)
    }
    pub(crate) fn require_enrollment_parent(&self) -> io::Result<()> {
        security::trusted_parent(self.dir())
    }
    pub(crate) fn require_private(&self) -> io::Result<()> {
        security::validate(self.dir(), true)
    }
    pub(crate) fn beneath(&self, parent: &Self) -> io::Result<bool> {
        let id = parent.id()?;
        for ancestor in self.pins.iter().take(self.pins.len().saturating_sub(1)) {
            if object_id(ancestor)? == id {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub(crate) fn overlaps(&self, other: &Self) -> io::Result<bool> {
        let own = self.id()?;
        let theirs = other.id()?;
        for f in &self.pins {
            if object_id(f)? == theirs {
                return Ok(true);
            }
        }
        for f in &other.pins {
            if object_id(f)? == own {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub(crate) fn private_child(&self, name: &OsStr) -> io::Result<Self> {
        let path = self.child(name)?;
        let f = checked(options(READ, SHARE_READ).open(&path)?, true)?;
        security::validate(&f, true)?;
        let mut pins = self
            .pins
            .iter()
            .map(File::try_clone)
            .collect::<io::Result<Vec<_>>>()?;
        pins.push(f);
        Ok(Self {
            path,
            pins,
            disposable_state: false,
        })
    }
    pub(crate) fn record(&self, name: &OsStr) -> io::Result<Vec<u8>> {
        let (_, f) = self.image(name)?;
        let mut bytes = Vec::new();
        f.take(8193).read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > 8192 {
            return Err(invalid("invalid managed record length"));
        }
        Ok(bytes)
    }
    pub(crate) fn image(&self, name: &OsStr) -> io::Result<(Id, File)> {
        self.require_private()?;
        let f = checked(options(READ, SHARE_READ).open(self.child(name)?)?, false)?;
        security::validate(&f, false)?;
        Ok((object_id(&f)?, f))
    }
    pub(crate) fn record_new(&self, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() || bytes.len() > 8192 {
            return Err(invalid("invalid managed record length"));
        }
        let mut f = self.create_payload(name)?;
        f.write_all(bytes)?;
        f.sync_all()
    }
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    /// No deletion-by-name for failed staging: identify the file first and
    /// mark that exact open object delete-pending. A mismatch stays untouched.
    pub(crate) fn discard_file(&self, name: &OsStr, id: Id) -> io::Result<()> {
        self.require_private()?;
        let file = checked(
            options(READ | DELETE, SHARE_READ).open(self.child(name)?)?,
            false,
        )?;
        if object_id(&file)? != id {
            return Err(invalid("staged file changed"));
        }
        security::validate(&file, false)?;
        let yes: u8 = 1;
        check(unsafe {
            SetFileInformationByHandle(file.as_raw_handle(), 4, (&yes as *const u8).cast(), 1)
        })
    }
    /// Called only on the separately created, still-unpublished namespace.
    /// No extra process handle slots are needed after an initialization error.
    pub(crate) fn discard_unpublished_state(&self) -> io::Result<()> {
        if !self.disposable_state {
            return Err(invalid("existing state cannot be discarded"));
        }
        for leaf in ["active.json", "writer"] {
            let w: Vec<_> = leaf.encode_utf16().collect();
            let n = NtString {
                length: (w.len() * 2) as u16,
                capacity: (w.len() * 2) as u16,
                data: w.as_ptr(),
            };
            let o = Object {
                length: size_of::<Object>() as u32,
                root: self.dir().as_raw_handle(),
                name: &n,
                flags: 0x40 | 0x1000,
                security: std::ptr::null_mut(),
                qos: std::ptr::null_mut(),
            };
            match nt(unsafe { NtDeleteFile(&o) }) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        let yes: u8 = 1;
        check(unsafe {
            SetFileInformationByHandle(self.dir().as_raw_handle(), 4, (&yes as *const u8).cast(), 1)
        })
    }
    pub(crate) fn discard_empty_dir(&self, name: &OsStr, id: Id) -> io::Result<()> {
        let d = checked(
            options(READ | DELETE, SHARE_READ).open(self.child(name)?)?,
            true,
        )?;
        security::validate(&d, true)?;
        if object_id(&d)? != id {
            return Err(invalid("unpublished directory changed"));
        }
        let yes: u8 = 1;
        check(unsafe {
            SetFileInformationByHandle(d.as_raw_handle(), 4, (&yes as *const u8).cast(), 1)
        })
    }
    pub(crate) fn publish_image(&self, from: &OsStr, to: &OsStr, expected: Id) -> io::Result<()> {
        self.require_private()?;
        let file = checked(
            options(READ | DELETE, SHARE_READ).open(self.child(from)?)?,
            false,
        )?;
        if object_id(&file)? != expected {
            return Err(invalid("staged image changed"));
        }
        security::validate(&file, false)?;
        self.rename_handle(&file, to, false)
    }
    pub(crate) fn create_private_dir(&self, name: &OsStr) -> io::Result<Self> {
        self.create_private_impl(name, false)
    }
    pub(crate) fn create_private_state(&self, name: &OsStr) -> io::Result<Self> {
        self.create_private_impl(name, true)
    }
    fn create_private_impl(&self, name: &OsStr, disposable: bool) -> io::Result<Self> {
        let path = self.child(name)?;
        let file = checked(security::create_dir(self.dir(), name, disposable)?, true)?;
        security::validate(&file, true)?;
        let mut pins = self
            .pins
            .iter()
            .map(File::try_clone)
            .collect::<io::Result<Vec<_>>>()?;
        pins.push(file);
        Ok(Self {
            path,
            pins,
            disposable_state: disposable,
        })
    }
    pub(crate) fn create_payload(&self, name: &OsStr) -> io::Result<File> {
        security::validate(self.dir(), true)?;
        security::create_file(&self.child(name)?, READ | WRITE)
    }
    pub(crate) fn read_selector(&self) -> io::Result<(Id, Vec<u8>)> {
        security::validate(self.dir(), true)?;
        let f = checked(
            options(READ, SHARE_READ).open(self.child(OsStr::new("active.json"))?)?,
            false,
        )?;
        security::validate(&f, false)?;
        let id = object_id(&f)?;
        let mut bytes = Vec::new();
        f.take(8193).read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > 8192 {
            return Err(invalid("invalid managed selector length"));
        }
        Ok((id, bytes))
    }
    pub(crate) fn create_writer(&self) -> io::Result<()> {
        self.create_payload(OsStr::new("writer"))?.sync_all()
    }
    /// No PID file, stale-lock reclamation or unlink. Windows releases the
    /// non-inheritable handle when its owner exits, including process kill.
    pub(crate) fn writer(&self) -> io::Result<Writer<'_>> {
        let f = checked(
            options(READ, 0).open(self.child(OsStr::new("writer"))?)?,
            false,
        )?;
        security::validate(self.dir(), true)?;
        security::validate(&f, false)?;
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
        self.require_enrollment_parent()?;
        // Concurrent handles on the staged directory are intentionally refused.
        let f = checked(
            options(READ | DELETE, SHARE_READ).open(self.child(stage)?)?,
            true,
        )?;
        security::validate(&f, true)?;
        if object_id(&f)? != stage_id {
            return Err(invalid("staging directory changed"));
        }
        self.rename_handle(&f, dest, false)
    }
    fn rename_handle(&self, file: &File, name: &OsStr, replace: bool) -> io::Result<()> {
        component(name)?;
        let wide: Vec<_> = name.encode_wide().collect();
        let offset = offset_of!(Rename, name);
        let needed = size_of::<Rename>() + wide.len() * 2;
        // Vec<usize> provides pointer alignment for FILE_RENAME_INFO and zero
        // initialization incl. the name terminator. Both handles stay live.
        let mut buf = vec![0usize; needed.div_ceil(size_of::<usize>())];
        let ptr = buf.as_mut_ptr().cast::<Rename>();
        // SAFETY: all header fields and trailing name lie in aligned buf.
        unsafe {
            (*ptr).flags = u32::from(replace);
            // For a same-directory rename, a simple target name and a null
            // RootDirectory use the source's own parent. Passing that directory
            // handle makes NT open the parent again for writes (error 32).
            (*ptr).root = std::ptr::null_mut();
            (*ptr).bytes = (wide.len() * 2) as u32;
            std::ptr::copy_nonoverlapping(
                wide.as_ptr(),
                buf.as_mut_ptr().cast::<u8>().add(offset).cast(),
                wide.len(),
            );
            // Native FileRenameInformation (10) accepts a same-parent leaf;
            // Win32 SetFileInformationByHandle resolves an absolute destination a second time.
            let mut io = IoStatus { status: 0, info: 0 };
            nt(NtSetInformationFile(
                file.as_raw_handle(),
                &mut io,
                ptr.cast(),
                needed as u32,
                10,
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
        self.spawn_with_stdio(
            image,
            args,
            verify,
            Stdio::inherit(),
            Stdio::inherit(),
            Stdio::inherit(),
        )
    }
    pub(crate) fn spawn_with_stdio(
        &self,
        image: &OsStr,
        args: &[OsString],
        verify: impl FnOnce(&mut File) -> io::Result<()>,
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
    ) -> io::Result<Child> {
        self.spawn_checked(image, args, verify, (stdin, stdout, stderr), false)
    }
    /// Scratch directories created by the archive reader may inherit a DACL
    /// instead of protecting it. The coordinator first requires this directory
    /// to be below its private root and supplies its exact official digest.
    pub(crate) fn spawn_archive_probe(
        &self,
        image: &OsStr,
        args: &[OsString],
        verify: impl FnOnce(&mut File) -> io::Result<()>,
        capture: File,
    ) -> io::Result<Child> {
        self.spawn_checked(
            image,
            args,
            verify,
            (Stdio::null(), capture.into(), Stdio::null()),
            true,
        )
    }
    fn spawn_checked(
        &self,
        image: &OsStr,
        args: &[OsString],
        verify: impl FnOnce(&mut File) -> io::Result<()>,
        stdio: (Stdio, Stdio, Stdio),
        archive: bool,
    ) -> io::Result<Child> {
        let (stdin, stdout, stderr) = stdio;
        let path = self.child(image)?;
        if path
            .extension()
            .is_none_or(|x| !x.eq_ignore_ascii_case("exe"))
        {
            return Err(invalid("expected .exe worker"));
        }
        let mut f = checked(options(READ, SHARE_READ).open(&path)?, false)?;
        if archive {
            security::trusted_parent(self.dir())?;
            security::trusted_parent(&f)?;
        } else {
            security::validate(self.dir(), true)?;
            security::validate(&f, false)?;
        }
        verify(&mut f)?;
        Command::new(path)
            .args(args)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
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
            let current = checked(
                options(READ, SHARE_READ).open(self.dir.child(dest)?)?,
                false,
            )?;
            security::validate(&current, false)?;
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut candidate = None;
        for _ in 0..32 {
            let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = self.dir.child(OsStr::new(&format!(
                ".oms-selector-{}-{nonce}.tmp",
                std::process::id()
            )))?;
            match security::create_file(&path, WRITE | DELETE) {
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
