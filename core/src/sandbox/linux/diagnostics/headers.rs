//! Bounded compiler header admission. Inspect only selected installed standard
//! library roots without following host links or crossing mounts. On launch
//! materialize individually verified immutable bytes into the empty sandbox;
//! no host include directory is mounted, even if it was fully audited.
use anyhow::{ensure, Context as _, Result};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

const MAX_ENTRIES: usize = 65_536;
#[cfg(test)]
const MAX_DEPTH: usize = 24;
const MAX_PATH: usize = 1024;
pub(super) const MAX_GRANTS: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    uid: u32,
    mode: u32,
    nlink: u64,
    size: u64,
    ctime: (i64, i64),
}
impl Stamp {
    fn of(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            uid: m.uid(),
            mode: m.mode(),
            nlink: m.nlink(),
            size: m.len(),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
}

fn owned(m: &Metadata, owner: u32) -> bool {
    m.uid() == owner && (m.file_type().is_symlink() || m.mode() & 0o022 == 0)
}

/// O_PATH does not open file data, block on a FIFO, or activate a device.
/// NO_XDEV detects even same-device bind mounts. A symlink may be inspected
/// as the final O_PATH|O_NOFOLLOW entry, never resolved by the host walk.
fn open_child(dir: &File, name: &OsStr) -> Result<Option<File>> {
    ensure!(
        Path::new(name).components().count() == 1
            && matches!(
                Path::new(name).components().next(),
                Some(Component::Normal(_))
            ),
        "invalid compiler directory entry"
    );
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64,
        mode: 0,
        // openat2(2): RESOLVE_BENEATH | NO_SYMLINKS | NO_MAGICLINKS | NO_XDEV.
        resolve: 0x08 | 0x04 | 0x02 | 0x01,
    };
    let name = CString::new(name.as_bytes())?;
    // SAFETY: valid dir fd, NUL-terminated single filename, kernel ABI.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.as_raw_fd(),
            name.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EXDEV | libc::ELOOP) => Ok(None),
            _ => Err(e).context("cannot inspect compiler resource without link or mount traversal"),
        };
    }
    // SAFETY: newly opened unique descriptor.
    Ok(Some(unsafe { File::from_raw_fd(fd as i32) }))
}

#[cfg(test)]
fn list(dir: &File) -> Result<std::fs::ReadDir> {
    // Open exactly the held directory, not a host pathname that may have been
    // replaced. procfs is used by the controller, not supplied to the peer.
    Ok(std::fs::read_dir(format!(
        "/proc/self/fd/{}",
        dir.as_raw_fd()
    ))?)
}

fn read_link(fd: &File) -> Result<PathBuf> {
    let mut buf = [0u8; MAX_PATH + 1];
    // SAFETY: Linux readlinkat with empty name operates on the O_PATH symlink.
    let n = unsafe {
        libc::readlinkat(
            fd.as_raw_fd(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!((n as usize) < buf.len(), "oversize compiler symlink");
    Ok(PathBuf::from(OsString::from_vec(
        buf[..n as usize].to_vec(),
    )))
}

/// Accept links only within dedicated compiler roots. Leading ".." is usual
/// for installed headers; interior parent steps would be ambiguous if a
/// preceding component were itself a symlink. No host symlink is followed.
fn link_target(at: &Path, raw: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let mut result = if raw.is_absolute() {
        PathBuf::from("/")
    } else {
        at.parent()?.to_owned()
    };
    let mut normal = false;
    for c in raw.components() {
        match c {
            Component::RootDir if raw.is_absolute() => {}
            Component::CurDir if !normal => {}
            Component::ParentDir if !normal && result.parent().is_some() => {
                result.pop();
            }
            Component::Normal(s) => {
                normal = true;
                result.push(s);
            }
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => return None,
        }
    }
    (normal && roots.iter().any(|r| result.starts_with(r))).then_some(result)
}

// Include only the installed ISO C/POSIX public entry points, native C ABI
// internals, and the selected C++17 standard library. No general /usr/include
// walk, third-party development trees, host resource directories or packages
// supplied by projects.
static C_PUBLIC: FixedNames = FixedNames::new("aio.h alloca.h arpa/inet.h assert.h byteswap.h complex.h cpio.h ctype.h dirent.h dlfcn.h endian.h errno.h fcntl.h fenv.h features.h features-time64.h float.h fmtmsg.h fnmatch.h ftw.h glob.h grp.h iconv.h inttypes.h iso646.h langinfo.h libgen.h libintl.h limits.h locale.h malloc.h math.h memory.h monetary.h mqueue.h netdb.h nl_types.h paths.h poll.h pthread.h pwd.h regex.h rpc/netdb.h sched.h search.h semaphore.h setjmp.h signal.h spawn.h stdalign.h stdarg.h stdatomic.h stdbool.h stdc-predef.h stddef.h stdint.h stdio.h stdlib.h stdnoreturn.h string.h strings.h stropts.h syscall.h syslog.h tar.h termios.h tgmath.h threads.h time.h uchar.h ucontext.h ulimit.h unistd.h utime.h utmpx.h wchar.h wctype.h wordexp.h");
static UAPI_PUBLIC: FixedNames = FixedNames::new("errno.h futex.h ioctl.h limits.h mman.h param.h poll.h posix_types.h prctl.h socket.h stat.h stddef.h time.h time_types.h types.h");
static BUILTIN_PUBLIC: FixedNames = FixedNames::new("float.h inttypes.h iso646.h limits.h stdalign.h stdarg.h stdatomic.h stdbool.h stddef.h stdint.h stdnoreturn.h unwind.h");
const MAX_BYTES: u64 = 128 * 1024 * 1024;
const MAX_FILE: u64 = 8 * 1024 * 1024;
const MAX_HEADERS: usize = 3072;

#[derive(Default)]
pub(super) struct HeaderPlan {
    // Every actual entry is an anonymous, sealed content snapshot. A
    // metadata-only preflight creates no content fds and must not spawn.
    pub(super) copies: BTreeMap<PathBuf, File>,
    pub(super) links: BTreeMap<PathBuf, PathBuf>,
}

struct Scan<'a> {
    anchor: &'a Path,
    base: File,
    roots: Vec<PathBuf>,
    owner: u32,
    denied: Vec<PathBuf>,
    aliases: BTreeSet<(u64, u64)>,
    entries: usize,
    bytes: u64,
    files: BTreeMap<PathBuf, Stamp>,
    links: BTreeMap<PathBuf, PathBuf>,
    check: &'a dyn Fn() -> Result<()>,
    record: &'a dyn Fn(&Path) -> Result<()>,
}
impl Scan<'_> {
    fn tick(&mut self) -> Result<()> {
        (self.check)()?;
        self.entries += 1;
        ensure!(
            self.entries <= MAX_ENTRIES,
            "compiler header inventory limit"
        );
        Ok(())
    }
    fn disjoint(&self, path: &Path) -> bool {
        let path = crate::policy::name_folded(path);
        self.denied
            .iter()
            .all(|d| !path.starts_with(d) && !d.starts_with(&path))
    }
    fn safe(&self, path: &Path, m: &Metadata) -> bool {
        owned(m, self.owner)
            && !self.aliases.contains(&(m.dev(), m.ino()))
            && self.disjoint(path)
            && path.as_os_str().as_bytes().len() <= MAX_PATH
            && (m.is_dir() || ((m.file_type().is_symlink() || m.is_file()) && m.nlink() == 1))
    }
    fn open_path(&self, path: &Path) -> Result<Option<File>> {
        // The scan already owns the root descriptor; borrow it for the first
        // component instead of dup/close on every complete path walk.
        let mut held = None;
        let relative = path.strip_prefix(self.anchor)?;
        for c in relative.components() {
            let Component::Normal(name) = c else {
                return Ok(None);
            };
            let dir = held.as_ref().unwrap_or(&self.base);
            let m = dir.metadata()?;
            if !owned(&m, self.owner) || !m.is_dir() || self.aliases.contains(&(m.dev(), m.ino())) {
                return Ok(None);
            }
            let child = match open_child(dir, name) {
                Ok(child) => child,
                Err(e)
                    if e.downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
                {
                    return Ok(None)
                }
                Err(e) => return Err(e),
            };
            let Some(child) = child else {
                return Ok(None);
            };
            held = Some(child);
        }
        // The only caller needing an owned copy of the anchor itself still
        // receives one, exactly as before. Every path's checks are unchanged.
        Ok(Some(match held {
            Some(fd) => fd,
            None => self.base.try_clone()?,
        }))
    }
    // O_PATH/stat alone proves neither readability nor an ordinary read
    // handle. Reopen the *same held inode* without consuming header bytes.
    // An unreadable root-owned file is unavailable even during preflight.
    fn accept_file(&mut self, at: &Path, fd: File) -> Result<()> {
        self.tick()?;
        let m = fd.metadata()?;
        let header_name = header_filename(at);
        if !header_name || !self.safe(at, &m) || m.is_dir() {
            return Ok(());
        }
        if self.files.contains_key(at) || self.links.contains_key(at) {
            return Ok(());
        }
        if m.file_type().is_symlink() {
            let Some(target) = link_target(at, &read_link(&fd)?, &self.roots) else {
                return Ok(());
            };
            if !self.disjoint(&target) {
                return Ok(());
            }
            let stamp = Stamp::of(&m);
            self.record_identity(at, &fd, &stamp)?;
            self.links.insert(at.to_owned(), target);
        } else {
            ensure!(m.len() <= MAX_FILE, "oversize compiler header");
            self.bytes = self
                .bytes
                .checked_add(m.len())
                .context("compiler header byte limit")?;
            ensure!(self.bytes <= MAX_BYTES, "compiler header byte limit");
            let stamp = Stamp::of(&m);
            drop(readable(&fd, &stamp)?);
            self.record_identity(at, &fd, &stamp)?;
            self.files.insert(at.to_owned(), stamp);
        }
        ensure!(
            self.files.len() + self.links.len() <= MAX_HEADERS,
            "compiler header entry limit"
        );
        Ok(())
    }
    fn record_identity(&self, at: &Path, fd: &File, stamp: &Stamp) -> Result<()> {
        (self.check)()?;
        (self.record)(at)?;
        let current = self
            .open_path(at)?
            .context("installed compiler resource moved")?;
        ensure!(
            Stamp::of(&fd.metadata()?) == *stamp && Stamp::of(&current.metadata()?) == *stamp,
            "installed compiler resource changed during admission"
        );
        Ok(())
    }
    fn file(&mut self, at: &Path) -> Result<()> {
        (self.check)()?;
        if !self.disjoint(at) {
            return Ok(());
        }
        if let Some(fd) = self.open_path(at)? {
            self.accept_file(at, fd)?;
        }
        Ok(())
    }
    #[cfg(test)]
    fn tree(&mut self, at: &Path, recurse: bool) -> Result<()> {
        (self.check)()?;
        if !self.disjoint(at) {
            return Ok(());
        }
        let Some(fd) = self.open_path(at)? else {
            return Ok(());
        };
        self.walk(at, fd, recurse, 0)
    }
    #[cfg(test)]
    fn walk(&mut self, at: &Path, fd: File, recurse: bool, depth: usize) -> Result<()> {
        self.tick()?;
        ensure!(depth <= MAX_DEPTH, "compiler header directory depth limit");
        let m = fd.metadata()?;
        if !self.safe(at, &m) {
            return Ok(());
        }
        if !m.is_dir() {
            return self.accept_file(at, fd);
        }
        (self.record)(at)?;
        let stamp = Stamp::of(&m);
        for entry in list(&fd)? {
            (self.check)()?;
            let name = entry?.file_name();
            let child = at.join(&name);
            let Some(child_fd) = open_child(&fd, &name)? else {
                self.tick()?;
                continue;
            };
            let m = child_fd.metadata()?;
            if m.is_dir() {
                if recurse {
                    self.walk(&child, child_fd, true, depth + 1)?;
                }
            } else {
                self.accept_file(&child, child_fd)?;
            }
        }
        ensure!(
            Stamp::of(&fd.metadata()?) == stamp,
            "compiler header directory changed during inspection"
        );
        Ok(())
    }
    /// Only aliases ending at an admitted ordinary file survive. Rewrite the
    /// link to that exact synthetic file, never follow host link chains, and
    /// never synthesize a directory alias.
    fn valid_links(&self) -> Result<BTreeMap<PathBuf, PathBuf>> {
        let mut result = BTreeMap::new();
        for (at, next) in &self.links {
            (self.check)()?;
            let mut target = next;
            for _ in 0..16 {
                if self.files.contains_key(target) {
                    result.insert(at.clone(), target.clone());
                    break;
                }
                let Some(next) = self.links.get(target) else {
                    break;
                };
                target = next;
            }
        }
        Ok(result)
    }
    fn require(&self, markers: &[PathBuf]) -> Result<()> {
        for marker in markers {
            (self.check)()?;
            let stamp = self
                .files
                .get(marker)
                .context("required installed compiler header unavailable")?;
            ensure!(stamp.size > 0, "empty essential installed compiler header");
            let fd = self
                .open_path(marker)?
                .context("required installed compiler header changed")?;
            let m = fd.metadata()?;
            ensure!(
                m.is_file() && self.safe(marker, &m) && Stamp::of(&m) == *stamp,
                "required installed compiler header changed"
            );
            drop(readable(&fd, stamp)?);
        }
        Ok(())
    }
    fn finish(&self, markers: &[PathBuf], materialize: bool) -> Result<HeaderPlan> {
        self.require(markers)?;
        let links = self.valid_links()?;
        let mut arg_bytes = 0usize;
        for at in self.files.keys() {
            (self.check)()?;
            arg_bytes += at.as_os_str().as_bytes().len() + 120;
        }
        for (at, target) in &links {
            (self.check)()?;
            arg_bytes += at.as_os_str().as_bytes().len() + target.as_os_str().as_bytes().len() + 96;
        }
        // SAFETY: sysconf only reads the kernel's argument size limit.
        let arg_limit = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
        ensure!(
            arg_limit > 0
                && arg_bytes <= 768 * 1024
                && arg_bytes.saturating_add(64 * 1024) <= arg_limit as usize,
            "compiler header argument budget"
        );
        // Never increase a process limit or silently produce a smaller SDK.
        // Reserve room for the protocol, runtime and launcher before reading
        // any header data. An actual allocation failure also fails closed.
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: kernel writes the initialized limit structure.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut active = 0usize;
        // Count descriptor names only, not their targets or contents; leave
        // enough space for protocol, filtering and temporary snapshot fds.
        for fd in std::fs::read_dir("/proc/self/fd")? {
            (self.check)()?;
            fd?;
            active += 1;
            ensure!(active <= 32_768, "diagnostic descriptor inventory limit");
        }
        ensure!(
            limit.rlim_cur >= (self.files.len() + active + 16) as libc::rlim_t,
            "descriptor limit cannot support installed compiler headers"
        );
        // Preflight records the exact metadata manifest and required coverage,
        // without reading any header bytes or retaining thousands of FDs.
        if !materialize {
            return Ok(HeaderPlan::default());
        }
        let mut copies = BTreeMap::new();
        for (at, stamp) in &self.files {
            (self.check)()?;
            let fd = self
                .open_path(at)?
                .context("installed compiler header changed")?;
            let m = fd.metadata()?;
            ensure!(
                m.is_file() && self.safe(at, &m) && Stamp::of(&m) == *stamp,
                "installed compiler header changed"
            );
            copies.insert(at.clone(), snapshot(fd, stamp, self.check)?);
        }
        Ok(HeaderPlan { copies, links })
    }
    fn package(&self, name: &str) -> Result<BTreeSet<PathBuf>> {
        use std::io::Read as _;
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-')),
            "invalid built-in compiler package name"
        );
        let arch = package_arch()?;
        let db = Path::new("/var/lib/dpkg/info");
        let candidates = [
            db.join(format!("{name}:{arch}.list")),
            db.join(format!("{name}.list")),
        ];
        let mut chosen = None;
        for at in candidates {
            (self.check)()?;
            ensure!(self.disjoint(&at), "protected installed compiler inventory");
            if let Some(fd) = self.open_path(&at)? {
                let m = fd.metadata()?;
                ensure!(
                    self.safe(&at, &m) && m.is_file() && m.len() <= MAX_INVENTORY_BYTES,
                    "untrusted installed compiler inventory"
                );
                ensure!(chosen.is_none(), "ambiguous installed compiler inventory");
                chosen = Some((at, fd, Stamp::of(&m)));
            }
        }
        let (at, fd, stamp) =
            chosen.context("required installed compiler package inventory unavailable")?;
        let mut input = readable(&fd, &stamp)?;
        let mut names = Vec::with_capacity(stamp.size as usize);
        let mut buf = [0; 16 * 1024];
        loop {
            (self.check)()?;
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            ensure!(
                names.len().saturating_add(n) as u64 <= stamp.size,
                "installed compiler inventory changed"
            );
            names.extend_from_slice(&buf[..n]);
        }
        ensure!(
            names.len() as u64 == stamp.size
                && Stamp::of(&input.metadata()?) == stamp
                && Stamp::of(&fd.metadata()?) == stamp,
            "installed compiler inventory changed"
        );
        (self.record)(&at)?;
        ensure!(
            self.open_path(&at)?
                .is_some_and(|current| current.metadata().is_ok_and(|m| Stamp::of(&m) == stamp)),
            "installed compiler inventory changed"
        );
        // Only package path metadata, never header contents, is read at
        // preflight. The package database itself is never mounted.
        inventory_names(&names, self.check)
    }
    fn listed(
        &mut self,
        names: &BTreeSet<PathBuf>,
        selected: &dyn Fn(&Path) -> bool,
    ) -> Result<BTreeSet<PathBuf>> {
        let mut dirs = BTreeSet::new();
        for p in names {
            (self.check)()?;
            for ancestor in p.ancestors().skip(1) {
                // A known ancestor's own ancestors have already been visited.
                // The complete directory set is unchanged, including unnamed
                // intermediary directories in package inventories.
                if !dirs.insert(ancestor) {
                    break;
                }
            }
        }
        let mut required = BTreeSet::new();
        for path in names {
            (self.check)()?;
            if dirs.contains(path.as_path()) || !header_filename(path) || !selected(path) {
                continue;
            }
            // The inventory is evidence, not authority to follow a path.
            // The selector is a fixed, narrower profile. Require each
            // declared selected regular file or safe file alias, without
            // looking up any unselected inventory entry on the filesystem.
            self.file(path)?;
            ensure!(
                self.files.contains_key(path) || self.links.contains_key(path),
                "installed compiler header inventory is incomplete"
            );
            required.insert(path.clone());
        }
        ensure!(
            !required.is_empty(),
            "installed compiler header inventory has no admitted headers"
        );
        Ok(required)
    }
    fn complete_inventory(&self, expected: &BTreeSet<PathBuf>) -> Result<()> {
        let links = self.valid_links()?;
        for p in expected {
            (self.check)()?;
            ensure!(
                self.files.contains_key(p) || links.contains_key(p),
                "installed compiler header alias is not admitted"
            );
        }
        Ok(())
    }
}

fn header_filename(at: &Path) -> bool {
    at.file_name().and_then(OsStr::to_str).is_some_and(|name| {
        !name.starts_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'.'))
            && at.extension().is_none_or(|e| {
                matches!(e.to_str(), Some("h" | "hh" | "hpp" | "tcc" | "inc" | "inl"))
            })
    })
}

fn readable(fd: &File, expected: &Stamp) -> Result<File> {
    ensure!(
        expected.mode & 0o444 != 0,
        "unreadable installed compiler resource"
    );
    let file = File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))
        .context("unreadable installed compiler resource")?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && Stamp::of(&m) == *expected && Stamp::of(&fd.metadata()?) == *expected,
        "installed compiler resource changed during readability check"
    );
    Ok(file)
}

/// A regular held inode is reopened read-only through its own descriptor,
/// then copied into an immutable anonymous file. A later package replacement,
/// chmod, added name, or write can neither expand nor modify the peer's view.
fn snapshot(fd: File, expected: &Stamp, check: &dyn Fn() -> Result<()>) -> Result<File> {
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    ensure!(expected.size <= MAX_FILE, "oversize compiler header");
    let mut input = readable(&fd, expected)?;
    // SAFETY: static NUL-terminated name, unique returned fd.
    let raw = unsafe {
        libc::memfd_create(
            c"oms-compiler-header".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut output = unsafe { File::from_raw_fd(raw) };
    let mut bytes = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        check()?;
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        ensure!(
            bytes <= expected.size,
            "compiler header changed during capture"
        );
        output.write_all(&buf[..n])?;
    }
    ensure!(
        bytes == expected.size
            && Stamp::of(&input.metadata()?) == *expected
            && Stamp::of(&fd.metadata()?) == *expected,
        "compiler header changed during capture"
    );
    let seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    // SAFETY: output owns a sealable memfd, no writable mappings exist.
    if unsafe { libc::fcntl(output.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    output.seek(SeekFrom::Start(0))?;
    Ok(output)
}

fn native() -> Option<(&'static str, &'static str)> {
    match std::env::consts::ARCH {
        "x86_64" => Some(("x86_64-linux-gnu", "/usr/lib/linux/uapi/x86/asm")),
        "aarch64" => Some(("aarch64-linux-gnu", "/usr/lib/linux/uapi/arm64/asm")),
        _ => None,
    }
}

// On Linux the supported compiler installation is a known, native
// Debian/Ubuntu glibc + (for C++) GNU libstdc++ + versioned clangd package
// layout. The root-controlled dpkg inventories establish the fixed set of
// *expected* implementation headers, including ones that went missing.
// Walking a live include directory cannot establish that negative fact.
const MAX_INVENTORY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_INVENTORY_ITEMS: usize = 32_768;
static TR1_INTERNAL: FixedNames = FixedNames::new("gamma.tcc bessel_function.tcc beta_function.tcc ell_integral.tcc exp_integral.tcc hypergeometric.tcc legendre_function.tcc modified_bessel_func.tcc poly_hermite.tcc poly_laguerre.tcc riemann_zeta.tcc special_function_util.h");

fn package_arch() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        _ => anyhow::bail!("unsupported native compiler package layout"),
    }
}
fn inventory_names(data: &[u8], check: &dyn Fn() -> Result<()>) -> Result<BTreeSet<PathBuf>> {
    ensure!(
        data.len() as u64 <= MAX_INVENTORY_BYTES,
        "compiler inventory byte limit"
    );
    let text = std::str::from_utf8(data).context("invalid compiler inventory encoding")?;
    let mut result = BTreeSet::new();
    for line in text.lines() {
        check()?;
        if line == "/." || line == "/" {
            continue;
        }
        let path = Path::new(line);
        ensure!(
            line.len() <= 4096
                && path.is_absolute()
                && !line.chars().any(char::is_control)
                && path
                    .components()
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
                && path.components().count() <= 64
                && line == path.components().collect::<PathBuf>().to_string_lossy(),
            "invalid compiler inventory pathname"
        );
        ensure!(
            result.len() < MAX_INVENTORY_ITEMS && result.insert(path.to_owned()),
            "duplicate or oversize compiler inventory"
        );
    }
    ensure!(!result.is_empty(), "empty installed compiler inventory");
    Ok(result)
}

/// Only index the four literal name lists compiled into OMS. No filesystem
/// path observed from a package, metadata, handle, or previous admission is
/// cached here. Keep `Path` equality (including its component semantics).
struct FixedNames {
    declaration: &'static str,
    index: OnceLock<HashSet<&'static Path>>,
}

impl FixedNames {
    const fn new(declaration: &'static str) -> Self {
        Self {
            declaration,
            index: OnceLock::new(),
        }
    }

    fn contains(&self, name: &Path) -> bool {
        self.index
            .get_or_init(|| self.declaration.split_whitespace().map(Path::new).collect())
            .contains(name)
    }
}

fn below(root: &Path, path: &Path, dirs: &[&str]) -> bool {
    // All selectors list single directory components. Match the component
    // without allocating a joined candidate prefix for each inventory path.
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut parts = relative.components();
    matches!(parts.next(), Some(Component::Normal(name)) if
        dirs.iter().any(|d| name == OsStr::new(d)))
        && parts.next().is_some()
}
fn c_selected(path: &Path, include: &Path, triplet: &str) -> bool {
    let Ok(relative) = path.strip_prefix(include) else {
        return false;
    };
    C_PUBLIC.contains(relative)
        || below(
            include,
            path,
            &["bits", "sys", "gnu", "arpa", "netinet", "net"],
        )
        || below(&include.join(triplet), path, &["bits", "sys", "gnu"])
}
fn uapi_selected(path: &Path, include: &Path, triplet: &str, native_uapi: &Path) -> bool {
    path.strip_prefix(native_uapi)
        .is_ok_and(|r| !r.as_os_str().is_empty())
        || path
            .strip_prefix(include.join("linux"))
            .is_ok_and(|r| UAPI_PUBLIC.contains(r))
        || below(include, path, &["asm", "asm-generic"])
        || below(&include.join(triplet), path, &["asm"])
}
fn cpp_selected(path: &Path, cpp: &[PathBuf]) -> bool {
    cpp.iter().any(|root| {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        if relative.components().count() == 1 {
            return true;
        }
        below(root, path, &["bits", "backward", "debug", "pstl"])
            || path
                .strip_prefix(root.join("ext"))
                .is_ok_and(|r| r.components().count() == 1)
            || path
                .strip_prefix(root.join("tr1"))
                .is_ok_and(|r| TR1_INTERNAL.contains(r))
    })
}
fn builtin_selected(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|r| {
        r.components().count() == 1
            && (BUILTIN_PUBLIC.contains(r)
                || r.to_str()
                    .is_some_and(|n| n.starts_with("__stddef_") || n.starts_with("__stdarg_")))
    })
}
fn numeric_version(n: &str) -> bool {
    !n.is_empty() && n.len() <= 2 && n.bytes().all(|b| b.is_ascii_digit())
}
fn builtin_root(
    program: &Path,
    names: &BTreeSet<PathBuf>,
    major: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<PathBuf> {
    let prefix = program
        .parent()
        .and_then(Path::parent)
        .context("invalid installed clang layout")?;
    let root = prefix.join("lib/clang");
    let mut candidates = BTreeSet::new();
    let mut checked_versions = BTreeSet::new();
    for p in names {
        check()?;
        let Ok(relative) = p.strip_prefix(&root) else {
            continue;
        };
        let Some(Component::Normal(version)) = relative.components().next() else {
            continue;
        };
        let Some(version) = version.to_str() else {
            continue;
        };
        if version.split('.').next() != Some(major)
            || version.len() > 32
            || !version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            continue;
        }
        if !checked_versions.insert(version) {
            continue;
        }
        let dir = root.join(version).join("include");
        if names.contains(&dir.join("stddef.h")) && names.contains(&dir.join("stdarg.h")) {
            candidates.insert(dir);
        }
    }
    ensure!(
        candidates.len() == 1,
        "unmatched installed clang builtin inventory"
    );
    Ok(candidates.into_iter().next().unwrap())
}
fn clang_major(program: &Path) -> Result<&str> {
    let prefix = program
        .parent()
        .and_then(Path::parent)
        .context("invalid installed clang layout")?;
    ensure!(
        prefix.parent() == Some(Path::new("/usr/lib")) && program == prefix.join("bin/clangd"),
        "unsupported installed clang package layout"
    );
    prefix
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|n| n.strip_prefix("llvm-"))
        .filter(|n| numeric_version(n))
        .context("unsupported installed clang package version")
}

// Validate the lexical relationship of the uniquely admitted inventory root
// to the registered distribution executable. Actual flag serialization is
// shared by the C and C++ adapter recipes, not chosen by the peer.
fn validate_resource_dir(program: &Path, dir: &Path) -> Result<()> {
    let major = clang_major(program)?;
    let prefix = program
        .parent()
        .and_then(Path::parent)
        .context("invalid installed clang layout")?;
    let base = prefix.join("lib/clang");
    let version = dir
        .file_name()
        .and_then(OsStr::to_str)
        .context("invalid clang resource version")?;
    ensure!(
        dir == base.join(version)
            && version.split('.').next() == Some(major)
            && version.len() <= 32
            && version.bytes().all(|b| b.is_ascii_digit() || b == b'.'),
        "unmatched installed clang resource directory"
    );
    Ok(())
}

struct ClangSelection {
    resource: PathBuf,
    markers: Vec<PathBuf>,
    expected: BTreeSet<PathBuf>,
}

fn collect_clang(scan: &mut Scan<'_>, program: &Path) -> Result<ClangSelection> {
    let major = clang_major(program)?;
    // Validate the held, readable executable and its native distribution
    // package pairing. An arbitrary root-owned executable at a lookalike
    // location is not enough to select compiler resource authority.
    let fd = scan
        .open_path(program)?
        .context("installed clang executable unavailable")?;
    let m = fd.metadata()?;
    ensure!(
        scan.safe(program, &m) && m.is_file() && m.mode() & 0o111 != 0 && m.mode() & 0o6000 == 0,
        "untrusted installed clang executable"
    );
    let stamp = Stamp::of(&m);
    drop(readable(&fd, &stamp)?);
    scan.record_identity(program, &fd, &stamp)?;
    let executable_inventory = scan.package(&format!("clangd-{major}"))?;
    ensure!(
        executable_inventory.contains(program),
        "unmatched installed clang executable package"
    );
    let names = scan.package(&format!("libclang-common-{major}-dev"))?;
    let builtin = builtin_root(program, &names, major, scan.check)?;
    let resource = builtin
        .parent()
        .context("invalid clang builtin resource layout")?
        .to_owned();
    validate_resource_dir(program, &resource)?;
    scan.roots.push(builtin.clone());
    let expected = scan.listed(&names, &|p| builtin_selected(p, &builtin))?;
    let markers = vec![builtin.join("stddef.h"), builtin.join("stdarg.h")];
    ensure!(
        markers.iter().all(|p| expected.contains(p)),
        "installed clang inventory lacks required builtins"
    );
    scan.complete_inventory(&expected)?;
    scan.require(&markers)?;
    Ok(ClangSelection {
        resource,
        markers,
        expected,
    })
}

fn installed_scan<'a>(
    root: &Path,
    secrets: &[PathBuf],
    check: &'a dyn Fn() -> Result<()>,
    record: &'a dyn Fn(&Path) -> Result<()>,
) -> Result<Scan<'a>> {
    (check)()?;
    let protected = std::iter::once(root).chain(secrets.iter().map(PathBuf::as_path));
    let denied = protected.clone().map(crate::policy::name_folded).collect();
    let aliases = protected
        .filter_map(|p| p.metadata().ok().map(|m| (m.dev(), m.ino())))
        .collect();
    let Some((base, actual)) = super::bwrap::opened(Path::new("/"))? else {
        anyhow::bail!("missing installed filesystem");
    };
    ensure!(
        actual == Path::new("/") && owned(&base.metadata()?, 0),
        "untrusted installed header root"
    );
    Ok(Scan {
        anchor: Path::new("/"),
        base,
        roots: vec![PathBuf::from("/usr/include")],
        owner: 0,
        denied,
        aliases,
        entries: 0,
        bytes: 0,
        files: BTreeMap::new(),
        links: BTreeMap::new(),
        check,
        record,
    })
}

/// Select without opening any header data, using the same held inventory and
/// metadata admission as the actual header snapshots. The recipe carries
/// this exact root; the sandbox independently verifies that the selected
/// resource directory still matches when building the plan.
pub(super) fn installed_resource_dir(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    check: &dyn Fn() -> Result<()>,
    record: &dyn Fn(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let mut scan = installed_scan(root, secrets, check, record)?;
    Ok(collect_clang(&mut scan, program)?.resource)
}

fn collect_packages(
    scan: &mut Scan<'_>,
    program: &Path,
    cpp: Option<&[PathBuf]>,
    resource: &Path,
) -> Result<Vec<PathBuf>> {
    let include = Path::new("/usr/include");
    let builtin = collect_clang(scan, program)?;
    ensure!(
        builtin.resource == resource,
        "clang resource directory changed since recipe admission"
    );
    let mut expected = builtin.expected;
    let mut markers = builtin.markers;
    let (triplet, native_uapi) = native().context("unsupported compiler package architecture")?;
    let native_uapi = Path::new(native_uapi);
    scan.roots.push(native_uapi.to_owned());
    let c = scan.package("libc6-dev")?;
    expected.extend(scan.listed(&c, &|p| c_selected(p, include, triplet))?);
    let abi = include.join(triplet).join("bits");
    markers.extend([
        include.join("stdio.h"),
        include.join("stdlib.h"),
        abi.join("libc-header-start.h"),
        abi.join("types.h"),
    ]);
    let linux = scan.package("linux-libc-dev")?;
    expected.extend(scan.listed(&linux, &|p| uapi_selected(p, include, triplet, native_uapi))?);
    if let Some(cpp) = cpp {
        let first = cpp.first().context("installed C++ package unavailable")?;
        let version = first
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|v| numeric_version(v))
            .context("unsupported installed C++ package layout")?;
        ensure!(
            (cpp.len() == 2 && cpp[1] == include.join(triplet).join("c++").join(version)
                || cpp.len() == 1)
                && *first == include.join("c++").join(version),
            "unmatched installed C++ package layout"
        );
        let names = scan.package(&format!("libstdc++-{version}-dev"))?;
        expected.extend(scan.listed(&names, &|p| cpp_selected(p, cpp))?);
        markers.extend([
            first.join("vector"),
            first.join("bits/stl_vector.h"),
            cpp.last().unwrap().join("bits/c++config.h"),
        ]);
    }
    // Required shape recognizes the installed profile; the inventory proves
    // complete selected dependency coverage, not just these few entry points.
    ensure!(
        markers.iter().all(|p| expected.contains(p)),
        "installed compiler inventory lacks required standard headers"
    );
    scan.complete_inventory(&expected)?;
    Ok(markers)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn install(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    cpp: Option<&[PathBuf]>,
    resource: Option<&Path>,
    required: bool,
    materialize: bool,
    check: &dyn Fn() -> Result<()>,
    record: &dyn Fn(&Path) -> Result<()>,
) -> Result<HeaderPlan> {
    if !required {
        // Test-only inert descriptor fixture: it supplies no compiler SDK.
        return Ok(HeaderPlan::default());
    }
    let resource = resource.context("clang recipe missing verified resource directory")?;
    let mut scan = installed_scan(root, secrets, check, record)?;
    let markers = collect_packages(&mut scan, program, cpp, resource)?;
    scan.finish(&markers, materialize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    fn scanner<'a>(
        base: &'a Path,
        roots: Vec<PathBuf>,
        check: &'a dyn Fn() -> Result<()>,
        record: &'a dyn Fn(&Path) -> Result<()>,
    ) -> Scan<'a> {
        Scan {
            anchor: base,
            base: File::open(base).unwrap(),
            roots,
            owner: base.metadata().unwrap().uid(),
            denied: vec![],
            aliases: BTreeSet::new(),
            entries: 0,
            bytes: 0,
            files: BTreeMap::new(),
            links: BTreeMap::new(),
            check,
            record,
        }
    }
    #[test]
    fn inventory_optimizations_preserve_directory_membership_and_exact_prefixes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let first = root.join("include/left/deep/a.h");
        let second = root.join("include/left/deep/b.h");
        let third = root.join("include/right/other/c.h");
        for p in [&first, &second, &third] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"fixture").unwrap();
        }
        // Inventories are allowed to omit intermediate directory names, so
        // the declared grandparent must still be excluded from header files.
        let names = [
            root.join("include"),
            root.join("include/left"),
            root.join("include/right"),
            first.clone(),
            second.clone(),
            third.clone(),
        ]
        .into_iter()
        .collect::<BTreeSet<_>>();
        let observed = RefCell::new(Vec::new());
        let record = |p: &Path| {
            observed.borrow_mut().push(p.to_owned());
            Ok(())
        };
        let mut scan = scanner(root, vec![root.join("include")], &|| Ok(()), &record);
        let selected = scan.listed(&names, &|_| true).unwrap();
        let expected = [first, second, third].into_iter().collect::<BTreeSet<_>>();
        assert_eq!(selected, expected);
        assert_eq!(
            scan.files.keys().cloned().collect::<BTreeSet<_>>(),
            expected
        );
        assert_eq!(
            observed.borrow().iter().cloned().collect::<BTreeSet<_>>(),
            expected
        );
        let dir = scan.open_path(root).unwrap().unwrap();
        assert_eq!(
            Stamp::of(&dir.metadata().unwrap()),
            Stamp::of(&scan.base.metadata().unwrap())
        );

        let include = Path::new("/usr/include");
        for path in [
            "/usr/include/bits",
            "/usr/include/bits/a.h",
            "/usr/include/bits/nested/a.h",
            "/usr/include/bits-extra/a.h",
            "/usr/include/sys/a.h",
            "/usr/include/sys-extra",
            "/usr/include-other/bits/a.h",
            "/usr/include",
            "/usr/include/./bits/a.h",
            "/usr/include/bits/../other",
        ] {
            let path = Path::new(path);
            let old = ["bits", "sys"].iter().any(|d| {
                path.strip_prefix(include.join(d))
                    .is_ok_and(|r| !r.as_os_str().is_empty())
            });
            assert_eq!(below(include, path, &["bits", "sys"]), old, "{path:?}");
        }
    }

    #[test]
    fn fixed_name_indices_preserve_exact_path_membership() {
        for list in [&C_PUBLIC, &UAPI_PUBLIC, &BUILTIN_PUBLIC, &TR1_INTERNAL] {
            let declared: Vec<_> = list.declaration.split_whitespace().map(Path::new).collect();
            for name in list.declaration.split_whitespace().chain([
                "",
                "unlisted.h",
                "StDiO.h",
                "rpc",
                "rpc/netdb.h.old",
                "rpc//netdb.h",
                "rpc/./netdb.h",
                "rpc/../netdb.h",
                "不存在.h",
            ]) {
                for candidate in [
                    PathBuf::from(name),
                    Path::new(".").join(name),
                    Path::new("/").join(name),
                    Path::new("third-party").join(name),
                    Path::new(name).join("child.h"),
                ] {
                    assert_eq!(
                        list.contains(&candidate),
                        declared.contains(&candidate.as_path()),
                        "{candidate:?}"
                    );
                }
            }
        }
        assert!(C_PUBLIC.contains(Path::new("rpc/netdb.h")));
        assert!(!C_PUBLIC.contains(Path::new("third-party/rpc/netdb.h")));
        assert!(!UAPI_PUBLIC.contains(Path::new("netdb.h")));
    }

    #[test]
    fn builtin_inventory_dedup_does_not_hide_ambiguous_or_missing_versions() {
        let program = Path::new("/usr/lib/llvm-21/bin/clangd");
        let base = Path::new("/usr/lib/llvm-21/lib/clang");
        let root = base.join("21/include");
        let other = base.join("21.1/include");
        let mut names = BTreeSet::from([
            root.join("stddef.h"),
            root.join("stdarg.h"),
            root.join("extra.h"),
            other.join("unrelated.h"),
        ]);
        assert_eq!(
            builtin_root(program, &names, "21", &|| Ok(())).unwrap(),
            root
        );
        names.extend([other.join("stddef.h"), other.join("stdarg.h")]);
        assert!(builtin_root(program, &names, "21", &|| Ok(())).is_err());
        names.remove(&other.join("stdarg.h"));
        names.remove(&root.join("stddef.h"));
        assert!(builtin_root(program, &names, "21", &|| Ok(())).is_err());
        assert!(builtin_root(program, &names, "21", &|| anyhow::bail!("cancelled")).is_err());
    }

    #[test]
    fn immutable_individual_headers_exclude_untrusted_data_and_new_names() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let include = base.join("include");
        let trusted = include.join("bits");
        let writable = include.join("unsafe");
        std::fs::create_dir_all(&trusted).unwrap();
        std::fs::create_dir_all(&writable).unwrap();
        let header = trusted.join("fixture.h");
        std::fs::write(&header, b"old bytes").unwrap();
        let vector = include.join("vector");
        std::fs::write(&vector, b"vector bytes").unwrap();
        std::fs::write(writable.join("unseen.h"), b"not admitted").unwrap();
        std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o777)).unwrap();
        let other = base.join("private-fixture");
        std::fs::write(&other, b"outside fixture").unwrap();
        std::fs::hard_link(&other, include.join("hard.h")).unwrap();
        symlink("../private-fixture", include.join("outside.h")).unwrap();
        symlink("bits/fixture.h", include.join("alias.h")).unwrap();
        let fifo = CString::new(include.join("fifo.h").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let observed = RefCell::new(Vec::<PathBuf>::new());
        let record = |p: &Path| {
            observed.borrow_mut().push(p.to_owned());
            Ok(())
        };
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &record);
        scan.tree(&include, true).unwrap();
        assert_eq!(
            scan.files.keys().cloned().collect::<Vec<_>>(),
            vec![header.clone(), vector.clone()]
        );
        assert!(!observed.borrow().iter().any(|p| p.starts_with(&writable)));
        let preflight = scan
            .finish(&[header.clone(), vector.clone()], false)
            .unwrap();
        assert!(preflight.copies.is_empty());
        let mut plan = scan.finish(&[header.clone(), vector], true).unwrap();
        assert_eq!(plan.copies.len(), 2);
        assert_eq!(
            plan.links,
            BTreeMap::from([(include.join("alias.h"), header.clone())])
        );
        // Subsequent privileged-style package changes cannot change the
        // anonymous snapshot or introduce a new name in the already-built view.
        std::fs::write(&header, b"changed contents").unwrap();
        std::fs::write(include.join("new.h"), b"new file").unwrap();
        assert!(!plan.copies.contains_key(&include.join("new.h")));
        let mut captured = plan.copies.remove(&header).unwrap();
        assert!(captured.write_all(b"x").is_err());
        captured.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        captured.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"old bytes");
    }

    #[test]
    fn required_markers_need_exact_ordinary_admitted_nonempty_files() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let include = base.join("include");
        std::fs::create_dir_all(&include).unwrap();
        let stdio = include.join("stdio.h");
        let stdlib = include.join("stdlib.h");
        let vector = include.join("vector");
        for path in [&stdio, &stdlib, &vector] {
            std::fs::write(path, b"header").unwrap();
        }
        let markers = vec![stdio.clone(), stdlib.clone(), vector.clone()];
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
        scan.tree(&include, true).unwrap();
        assert!(scan.finish(&markers, false).is_ok());
        // Lost or changed markers make readiness fail, even where all other
        // headers remain and a synthetic alias would have been possible.
        std::fs::remove_file(&vector).unwrap();
        symlink("stdlib.h", &vector).unwrap();
        assert!(scan.finish(&markers, false).is_err());
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
        scan.tree(&include, true).unwrap();
        assert!(scan.valid_links().unwrap().contains_key(&vector));
        assert!(scan.require(&markers).is_err());
        std::fs::remove_file(&vector).unwrap();
        std::fs::write(&vector, b"").unwrap();
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
        scan.tree(&include, true).unwrap();
        assert!(scan.require(&markers).is_err());
        std::fs::write(&vector, b"header").unwrap();
        std::fs::set_permissions(&stdio, std::fs::Permissions::from_mode(0o666)).unwrap();
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
        scan.tree(&include, true).unwrap();
        assert!(scan.require(&markers).is_err());
        std::fs::set_permissions(&stdio, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
        scan.denied.push(crate::policy::name_folded(&stdlib));
        scan.tree(&include, true).unwrap();
        assert!(scan.require(&markers).is_err());
    }

    #[test]
    fn no_mount_crossing_or_stamp_replacement_can_satisfy_readiness() {
        let base = Path::new("/");
        let dir = File::open(base).unwrap();
        assert!(open_child(&dir, OsStr::new("proc")).unwrap().is_none());
        let mut scan = scanner(base, vec![PathBuf::from("/proc")], &|| Ok(()), &|_| Ok(()));
        // Observe no data under procfs; the openat2 mount crossing is refused.
        let absent = PathBuf::from("/proc/cpuinfo");
        scan.file(&absent).unwrap();
        assert!(scan.require(&[absent]).is_err());
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let marker = base.join("stdio.h");
        std::fs::write(&marker, b"old").unwrap();
        let mut scan = scanner(base, vec![base.to_owned()], &|| Ok(()), &|_| Ok(()));
        scan.file(&marker).unwrap();
        std::fs::rename(&marker, base.join("old.h")).unwrap();
        std::fs::write(&marker, b"new").unwrap();
        assert!(scan.finish(&[marker], true).is_err());
    }

    #[test]
    fn safe_aliases_only_end_at_admitted_files_and_cancel_aborts() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let header = base.join("header.h");
        std::fs::write(&header, b"ordinary").unwrap();
        symlink("header.h", base.join("good.h")).unwrap();
        symlink("missing.h", base.join("missing_alias.h")).unwrap();
        symlink("cycle_b.h", base.join("cycle_a.h")).unwrap();
        symlink("cycle_a.h", base.join("cycle_b.h")).unwrap();
        let mut scan = scanner(base, vec![base.to_owned()], &|| Ok(()), &|_| Ok(()));
        scan.tree(base, true).unwrap();
        assert_eq!(
            scan.valid_links().unwrap(),
            BTreeMap::from([(base.join("good.h"), header)])
        );
        assert!(link_target(
            &base.join("a.h"),
            Path::new("some/../header.h"),
            &scan.roots
        )
        .is_none());
        let check = || -> Result<()> { anyhow::bail!("cancelled") };
        let mut scan = scanner(base, vec![base.to_owned()], &check, &|_| Ok(()));
        assert!(scan.tree(base, true).is_err());
        assert!(scan.files.is_empty());
    }
    #[test]
    fn declared_implementation_dependencies_are_not_optional() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let include = base.join("include");
        let abi = include.join("bits");
        let cpp = include.join("cpp");
        let cpp_bits = cpp.join("bits");
        std::fs::create_dir_all(&abi).unwrap();
        std::fs::create_dir_all(&cpp_bits).unwrap();
        let required = [
            include.join("stdio.h"),
            include.join("stdlib.h"),
            abi.join("libc-header-start.h"),
            abi.join("types.h"),
            cpp.join("vector"),
            cpp_bits.join("stl_vector.h"),
            cpp_bits.join("allocator.h"),
        ];
        for p in &required {
            std::fs::write(p, b"fixture header").unwrap();
        }
        let mut names = BTreeSet::from([abi.clone(), cpp, cpp_bits.clone()]);
        names.extend(required.iter().cloned());
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
        let expected = scan.listed(&names, &|p| p.starts_with(&include)).unwrap();
        assert_eq!(expected, required.iter().cloned().collect());
        assert!(scan.complete_inventory(&expected).is_ok());
        assert!(scan.finish(&[], false).is_ok());
        // Keep the public entry points intact. Missing arbitrary declared
        // implementation headers are fatal, not only the fixed markers.
        for failed in [&required[2], &required[5], &required[6]] {
            std::fs::remove_file(failed).unwrap();
            let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
            assert!(scan.listed(&names, &|p| p.starts_with(&include)).is_err());
            std::fs::write(failed, b"fixture header").unwrap();
        }
        std::fs::set_permissions(&abi, std::fs::Permissions::from_mode(0o777)).unwrap();
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
        assert!(scan.listed(&names, &|p| p.starts_with(&include)).is_err());
        std::fs::set_permissions(&abi, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut scan = scanner(base, vec![include.clone()], &|| Ok(()), &|_| Ok(()));
        scan.denied.push(crate::policy::name_folded(&cpp_bits));
        assert!(scan.listed(&names, &|p| p.starts_with(&include)).is_err());
        // Even an ordinary file on a separate mounted filesystem cannot
        // fulfill an installed header's inventory entry.
        let mut scan = scanner(
            Path::new("/"),
            vec![PathBuf::from("/proc")],
            &|| Ok(()),
            &|_| Ok(()),
        );
        assert!(scan
            .listed(&BTreeSet::from([PathBuf::from("/proc/cpuinfo")]), &|_| true)
            .is_err());
    }

    #[test]
    fn preflight_requires_a_real_readable_descriptor_without_reading_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let header = base.join("header.h");
        std::fs::write(&header, b"fixture header").unwrap();
        let non_root = unsafe { libc::geteuid() } != 0;
        // An owner without read permission cannot get the group-class read
        // permission even when its group matches. This models an actual
        // EACCES with some read bits present (not merely a mode-zero test).
        let mode = if non_root { 0o040 } else { 0o000 };
        std::fs::set_permissions(&header, std::fs::Permissions::from_mode(mode)).unwrap();
        let mut scan = scanner(base, vec![base.to_owned()], &|| Ok(()), &|_| Ok(()));
        let fd = scan.open_path(&header).unwrap().unwrap();
        let m = fd.metadata().unwrap();
        assert!(m.is_file() && scan.safe(&header, &m));
        // The actual test runner (normally non-root) can still take O_PATH,
        // but cannot obtain an O_RDONLY handle. Root is conservatively
        // rejected by the no-read-bit check as well.
        if non_root {
            assert_ne!(m.mode() & 0o444, 0);
            assert!(File::open(format!("/proc/self/fd/{}", fd.as_raw_fd())).is_err());
        }
        assert!(readable(&fd, &Stamp::of(&m)).is_err());
        assert!(scan
            .listed(&BTreeSet::from([header.clone()]), &|_| true)
            .is_err());
        std::fs::set_permissions(&header, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut scan = scanner(base, vec![base.to_owned()], &|| Ok(()), &|_| Ok(()));
        let expected = scan.listed(&BTreeSet::from([header]), &|_| true).unwrap();
        assert!(scan.complete_inventory(&expected).is_ok());
        assert!(scan.finish(&[], false).unwrap().copies.is_empty());
    }

    #[test]
    fn inventory_is_bounded_path_metadata_not_a_filesystem_walk() {
        let good = b"/.\n/usr\n/usr/include\n/usr/include/stdio.h\n/usr/include/rpc/netdb.h\n/usr/include/unrelated/private.h\n/etc/other-fixture\n";
        let paths = inventory_names(good, &|| Ok(())).unwrap();
        assert!(paths.contains(Path::new("/etc/other-fixture")));
        let include = Path::new("/usr/include");
        let selected: Vec<_> = paths
            .iter()
            .filter(|p| c_selected(p, include, "x86_64-linux-gnu"))
            .cloned()
            .collect();
        assert_eq!(
            selected,
            vec![include.join("rpc/netdb.h"), include.join("stdio.h")]
        );
        assert!(uapi_selected(
            Path::new("/usr/include/linux/time_types.h"),
            include,
            "x86_64-linux-gnu",
            Path::new("/usr/lib/linux/uapi/x86/asm")
        ));
        for bad in [
            b"/usr/include/../secret\n".as_slice(),
            b"/usr//include/header.h\n",
            b"relative.h\n",
            b"/usr/include/stdio.h\n/usr/include/stdio.h\n",
            b"/usr/include/a\0.h\n",
        ] {
            assert!(inventory_names(bad, &|| Ok(())).is_err());
        }
        let too_large = vec![b'x'; MAX_INVENTORY_BYTES as usize + 1];
        assert!(inventory_names(&too_large, &|| Ok(())).is_err());
        assert!(inventory_names(good, &|| anyhow::bail!("cancelled")).is_err());
    }
    #[test]
    fn one_exact_paired_builtin_root_and_absolute_clang_directory() {
        let program = Path::new("/usr/lib/llvm-19/bin/clangd");
        let builtin = Path::new("/usr/lib/llvm-19/lib/clang/19/include");
        let resource = builtin.parent().unwrap();
        let mut names = BTreeSet::from([builtin.join("stddef.h"), builtin.join("stdarg.h")]);
        assert_eq!(
            builtin_root(program, &names, "19", &|| Ok(())).unwrap(),
            builtin
        );
        assert!(validate_resource_dir(program, resource).is_ok());
        assert!(validate_resource_dir(program, builtin).is_err());
        assert!(
            validate_resource_dir(program, Path::new("/usr/lib/llvm-20/lib/clang/20")).is_err()
        );
        assert!(validate_resource_dir(program, Path::new("lib/clang/19")).is_err());
        assert!(validate_resource_dir(Path::new("/usr/bin/clangd"), resource).is_err());
        let other = builtin.with_file_name("other");
        let alternative = Path::new("/usr/lib/llvm-19/lib/clang/19.1.7/include");
        names.extend([alternative.join("stddef.h"), alternative.join("stdarg.h")]);
        assert!(builtin_root(program, &names, "19", &|| Ok(())).is_err());
        names.remove(&builtin.join("stdarg.h"));
        assert_eq!(
            builtin_root(program, &names, "19", &|| Ok(())).unwrap(),
            alternative
        );
        names.remove(&alternative.join("stddef.h"));
        assert!(builtin_root(program, &names, "19", &|| Ok(())).is_err());
        assert!(validate_resource_dir(program, &other).is_err());
    }
    #[test]
    fn clang_program_and_builtin_inventory_are_a_verified_pair() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let program = Path::new("/usr/lib/llvm-19/bin/clangd");
        let builtin = Path::new("/usr/lib/llvm-19/lib/clang/19/include");
        let actual_program = base.join(program.strip_prefix("/").unwrap());
        let actual_builtin = base.join(builtin.strip_prefix("/").unwrap());
        let db = base.join("var/lib/dpkg/info");
        std::fs::create_dir_all(actual_program.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&actual_builtin).unwrap();
        std::fs::create_dir_all(&db).unwrap();
        // This metadata fixture is never executed; the real archive clangd
        // regression exercises the separate ELF/runtime launch path.
        std::fs::write(&actual_program, b"fixture executable").unwrap();
        std::fs::set_permissions(&actual_program, std::fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["stddef.h", "stdarg.h", "__stddef_size_t.h"] {
            std::fs::write(actual_builtin.join(name), b"fixture header").unwrap();
        }
        let clang_list = db.join(format!("clangd-19:{}.list", package_arch().unwrap()));
        let builtin_list = db.join(format!(
            "libclang-common-19-dev:{}.list",
            package_arch().unwrap()
        ));
        let executable_names = format!("/.\n{}\n", program.display());
        std::fs::write(&clang_list, &executable_names).unwrap();
        std::fs::write(
            &builtin_list,
            format!(
                "/.\n{}/stddef.h\n{}/stdarg.h\n{}/__stddef_size_t.h\n",
                builtin.display(),
                builtin.display(),
                builtin.display()
            ),
        )
        .unwrap();
        let fixture = || Scan {
            anchor: Path::new("/"),
            base: File::open(base).unwrap(),
            roots: vec![],
            owner: base.metadata().unwrap().uid(),
            denied: vec![],
            aliases: BTreeSet::new(),
            entries: 0,
            bytes: 0,
            files: BTreeMap::new(),
            links: BTreeMap::new(),
            check: &|| Ok(()),
            record: &|_| Ok(()),
        };
        let good = collect_clang(&mut fixture(), program).unwrap();
        assert_eq!(good.resource, builtin.parent().unwrap());
        assert_eq!(good.expected.len(), 3);
        std::fs::write(&clang_list, b"/.\n/usr/bin/unrelated\n").unwrap();
        assert!(collect_clang(&mut fixture(), program).is_err());
        std::fs::write(&clang_list, executable_names).unwrap();
        std::fs::remove_file(actual_builtin.join("__stddef_size_t.h")).unwrap();
        assert!(collect_clang(&mut fixture(), program).is_err());
        std::fs::write(actual_builtin.join("__stddef_size_t.h"), b"fixture header").unwrap();
        std::fs::set_permissions(&actual_program, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(collect_clang(&mut fixture(), program).is_err());
    }
}
