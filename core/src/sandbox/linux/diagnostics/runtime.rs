//! Only literal ELF DT_NEEDED names and PT_INTERP, never an executable probe,
//! loader cache, environment, SONAME path, or a supplied RUNPATH.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context as _, Result};
use object::elf::*;
use object::read::elf::{Dyn, FileHeader, ProgramHeader};
use object::read::{ReadCache, ReadRef as _};
use object::LittleEndian;

use super::bwrap;

const MAX_IMAGES: usize = 128;
const MAX_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_NAME: usize = 128;
const LIB_DIRS: &[&str] = &[
    #[cfg(target_arch = "x86_64")]
    "/lib/x86_64-linux-gnu",
    #[cfg(target_arch = "x86_64")]
    "/usr/lib/x86_64-linux-gnu",
    #[cfg(target_arch = "aarch64")]
    "/lib/aarch64-linux-gnu",
    #[cfg(target_arch = "aarch64")]
    "/usr/lib/aarch64-linux-gnu",
    "/lib64",
    "/usr/lib64",
    "/lib",
    "/usr/lib",
];

fn lib_name(s: &str) -> bool {
    s.len() <= MAX_NAME
        && (s.starts_with("lib") || s.starts_with("ld-"))
        && s.split_once(".so")
            .is_some_and(|(_, suffix)| suffix.is_empty() || suffix.starts_with('.'))
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

pub(super) fn library_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(lib_name)
}

// Read a bounded number of small ranges of the pinned inode, not the whole
// (potentially huge) file. No section headers, symbols, mapping or execution.
fn requests(fd: &File) -> Result<(Option<PathBuf>, Vec<String>)> {
    let read = ReadCache::new(File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?);
    let header = FileHeader64::<LittleEndian>::parse(&read)?;
    let e = header.endian()?;
    ensure!(
        (cfg!(target_arch = "x86_64") && header.e_machine(e) == EM_X86_64
            || cfg!(target_arch = "aarch64") && header.e_machine(e) == EM_AARCH64)
            && matches!(header.e_type(e), ET_EXEC | ET_DYN)
            && (1..=128).contains(&header.e_phnum(e)),
        "unsupported runtime ELF"
    );
    let ph = header.program_headers(e, &read)?;
    ensure!(!ph.is_empty(), "missing program headers");
    let (mut interpreter, mut dynamic) = (None, None);
    for p in ph {
        match p.p_type(e) {
            PT_INTERP => {
                ensure!(
                    interpreter.is_none() && p.p_filesz(e) <= 256,
                    "invalid interpreter"
                );
                let name =
                    std::str::from_utf8(p.interpreter(e, &read)?.context("missing interpreter")?)?;
                let path = PathBuf::from(name);
                ensure!(
                    path.is_absolute()
                        && path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("ld-linux") || n.starts_with("ld-musl")),
                    "untrusted interpreter"
                );
                interpreter = Some(path);
            }
            PT_DYNAMIC => {
                ensure!(
                    dynamic.is_none() && p.p_filesz(e) <= 65536,
                    "invalid dynamic table"
                );
                dynamic = p.dynamic(e, &read)?;
            }
            _ => {}
        }
    }
    let Some(dynamic) = dynamic else {
        ensure!(interpreter.is_none(), "missing dynamic table");
        return Ok((None, Vec::new()));
    };
    let end = dynamic
        .iter()
        .position(|d| d.tag(e) == DT_NULL)
        .context("unterminated dynamic table")?;
    let tags = &dynamic[..end];
    let get = |tag| tags.iter().find(|d| d.tag(e) == tag).map(|d| d.val(e));
    let needed: Vec<_> = tags
        .iter()
        .filter(|d| d.tag(e) == DT_NEEDED)
        .map(|d| d.val(e))
        .take(MAX_IMAGES + 1)
        .collect();
    ensure!(needed.len() <= MAX_IMAGES, "too many runtime requests");
    if needed.is_empty() {
        return Ok((interpreter, Vec::new()));
    }
    let address = get(DT_STRTAB).context("missing runtime string table")?;
    let size = get(DT_STRSZ).context("missing runtime string table size")?;
    let base = ph
        .iter()
        .filter(|p| p.p_type(e) == PT_LOAD)
        .find_map(|p| {
            let delta = address.checked_sub(p.p_vaddr(e))?;
            if delta.checked_add(size)? > p.p_filesz(e) {
                return None;
            }
            p.p_offset(e).checked_add(delta)
        })
        .context("invalid runtime string table")?;
    let mut names = Vec::new();
    for offset in needed {
        let left = size
            .checked_sub(offset)
            .context("invalid runtime string offset")?;
        let start = base
            .checked_add(offset)
            .context("invalid runtime string offset")?;
        let bytes = read
            .read_bytes_at(start, left.min(MAX_NAME as u64 + 1))
            .ok()
            .context("invalid runtime string")?;
        let end = bytes
            .iter()
            .position(|&b| b == 0)
            .context("unterminated runtime name")?;
        let name = std::str::from_utf8(&bytes[..end])?;
        ensure!(lib_name(name), "nonliteral runtime name");
        names.push(name.to_owned());
    }
    Ok((interpreter, names))
}

/// Validate each implicit source on its held descriptor before reading data.
fn installed_image(
    root: &Path,
    secrets: &[PathBuf],
    dirs: &[PathBuf],
    path: &Path,
) -> Result<Option<File>> {
    let parent = path.parent().context("untrusted runtime request")?;
    ensure!(
        dirs.iter().any(|d| parent == d)
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(lib_name),
        "untrusted runtime request"
    );
    let canonical = match parent.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        dirs.contains(&canonical)
            && canonical.is_dir()
            && super::super::super::trusted_compiler_resource(&canonical),
        "untrusted installed runtime"
    );
    let Some((fd, actual)) = bwrap::opened(path)? else {
        return Ok(None);
    };
    let m = fd.metadata()?;
    ensure!(
        actual.parent().is_some_and(|p| dirs.iter().any(|d| p == d))
            // The requested spelling is the mount destination, while
            // `actual` is the held source inode. Both must be disjoint.
            && super::super::super::diagnostic_resource_allowed(root, path, secrets)
            && super::super::super::diagnostic_resource_allowed(root, &actual, secrets)
            && m.is_file()
            && m.nlink() == 1
            && m.uid() == 0
            && m.mode() & 0o022 == 0
            && super::super::super::trusted_compiler_resource(&actual),
        "untrusted installed runtime"
    );
    Ok(Some(fd))
}

pub(super) fn install(
    root: &Path,
    program: &Path,
    executable: File,
    secrets: &[PathBuf],
    bundled: BTreeMap<PathBuf, File>,
    grants: &mut BTreeMap<PathBuf, File>,
    audit: &crate::sandbox::PlanAudit<'_>,
) -> Result<()> {
    let mut dirs: Vec<_> = LIB_DIRS.iter().map(PathBuf::from).collect();
    // Distribution clangd may be in /usr/lib/llvm-N/bin. Its exact versioned
    // sibling library directory is an installed system location, not RUNPATH.
    if let Some(prefix) = program.parent().and_then(Path::parent) {
        if prefix.parent() == Some(Path::new("/usr/lib"))
            && prefix
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("llvm-"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            dirs.push(prefix.join("lib"));
        }
    }
    let mut declared = BTreeSet::new();
    for path in bundled.keys() {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid packaged library")?;
        ensure!(
            lib_name(name) && declared.insert(name.to_owned()),
            "ambiguous packaged library"
        );
    }
    let mut pending: Vec<_> = bundled.into_iter().collect();
    ensure!(pending.len() < MAX_IMAGES, "too many packaged libraries");
    pending.push((program.to_owned(), executable));
    let mut names = BTreeSet::new();
    let mut image_bytes = 0u64;
    while let Some((at, fd)) = pending.pop() {
        audit.check()?;
        if grants.contains_key(&at) {
            continue;
        }
        let m = fd.metadata()?;
        ensure!(m.is_file() && m.nlink() == 1, "invalid runtime image");
        image_bytes = image_bytes
            .checked_add(m.len())
            .context("runtime image sizes")?;
        ensure!(
            grants.len() < MAX_IMAGES && image_bytes <= MAX_BYTES,
            "runtime image limit"
        );
        let (interp, needed) = requests(&fd)?;
        // A held inode cannot be replaced by a path swap. Detect ordinary
        // in-place installation changes while reading its runtime metadata.
        let after = fd.metadata()?;
        ensure!(
            m.len() == after.len()
                && m.ctime() == after.ctime()
                && m.ctime_nsec() == after.ctime_nsec()
                && after.nlink() == 1,
            "runtime image changed during inspection"
        );
        grants.insert(at, fd);
        if let Some(path) = interp {
            if !grants.contains_key(&path) && !pending.iter().any(|(p, _)| *p == path) {
                ensure!(
                    grants.len() + pending.len() < MAX_IMAGES,
                    "too many runtime images"
                );
                let loader = installed_image(root, secrets, &dirs, &path)?
                    .context("missing installed interpreter")?;
                pending.push((path, loader));
            }
        }
        for name in needed {
            if declared.contains(&name) || !names.insert(name.clone()) {
                continue;
            }
            let mut found = false;
            for path in dirs.iter().map(|d| d.join(&name)) {
                audit.check()?;
                if grants.contains_key(&path) || pending.iter().any(|(p, _)| *p == path) {
                    found = true;
                    break;
                }
                if let Some(fd) = installed_image(root, secrets, &dirs, &path)? {
                    ensure!(
                        grants.len() + pending.len() < MAX_IMAGES,
                        "too many runtime images"
                    );
                    pending.push((path, fd));
                    found = true;
                    break;
                }
            }
            ensure!(found, "missing installed runtime");
        }
    }
    Ok(())
}

#[cfg(all(
    test,
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests {
    use super::*;

    #[test]
    fn installed_elf_requests_only_literal_shared_libraries() {
        let cat = Path::new("/bin/cat").canonicalize().unwrap();
        let (fd, _) = bwrap::opened(&cat).unwrap().unwrap();
        let (interpreter, dependencies) = requests(&fd).unwrap();
        assert!(interpreter.is_some());
        assert!(dependencies.iter().any(|n| n == "libc.so.6"));
        let awk = Path::new("/usr/bin/awk").canonicalize().unwrap();
        let (fd, _) = bwrap::opened(&awk).unwrap().unwrap();
        let (_, dependencies) = requests(&fd).unwrap();
        assert!(dependencies.iter().any(|n| n == "libc.so.6"));
        assert!(dependencies.iter().any(|n| n == "libm.so.6"));
        let root = tempfile::tempdir().unwrap();
        let fake = root.path().join("libm.so.6");
        std::fs::write(&fake, "fixture, not a library").unwrap();
        let plan = super::super::files(root.path(), &awk, &[]);
        if std::env::var_os("CI").is_none()
            && !super::super::super::super::trusted_compiler_resource(Path::new("/usr/lib"))
        {
            assert_eq!(plan.unwrap_err().to_string(), "untrusted installed runtime");
        } else {
            let plan = plan.unwrap();
            assert!(!plan.contains_key(&fake));
            for name in ["libm.so.6", "libc.so.6"] {
                let held = plan
                    .iter()
                    .find(|(p, _)| p.file_name().is_some_and(|n| n == name))
                    .unwrap()
                    .1;
                assert_eq!(held.metadata().unwrap().uid(), 0);
            }
        }
        for invalid in [
            "../libc.so.6",
            "/lib/libc.so.6",
            "libc",
            "libc.so/other",
            "$ORIGIN/libm.so.6",
        ] {
            assert!(!lib_name(invalid), "{invalid}");
        }
    }
}
