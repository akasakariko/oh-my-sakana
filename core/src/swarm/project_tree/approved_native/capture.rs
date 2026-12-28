//! Capture only positively enrolled ELF images. Walk from an open directory
//! one no-follow component at a time. Pin and identify a regular inode with
//! O_PATH before opening it for data: never invoke a device, script, dynamic
//! loader, package manager, ldd, shell, checkout discovery or linker search.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

use anyhow::{ensure, Context as _, Result};

use super::{private_leaf, program_mount, GuestFile, Manifest};

const MAX_ELF_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ELF_TOTAL: u64 = 64 * 1024 * 1024;

fn uid() -> u32 {
    // SAFETY: geteuid takes no argument and does not access Rust memory.
    unsafe { libc::geteuid() }
}

fn readonly_mount(handle: &File) -> bool {
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the initialized fd stays open, and stat is writable. A failed
    // result never reads the uninitialized value.
    unsafe {
        libc::fstatvfs(handle.as_raw_fd(), stat.as_mut_ptr()) == 0
            && stat.assume_init().f_flag & libc::ST_RDONLY != 0
    }
}

fn trust(handle: &File, meta: &Metadata, private: bool) -> bool {
    meta.mode() & 0o022 == 0
        && (meta.uid() == 0 || (private && meta.uid() == uid()) || readonly_mount(handle))
}

struct Pinned {
    handle: File,
    meta: Metadata,
    private: bool,
}

fn pin(path: &str, executable: bool) -> Result<Pinned> {
    // Called only after the strict manifest check: normalized /usr ELF or
    // one private checkers/ leaf. No caller may pass a generic absolute path.
    let private = private_leaf(path).is_some();
    let mut dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open("/")?;
    let mut entry = path
        .strip_prefix('/')
        .context("nonabsolute verifier image")?
        .split('/')
        .peekable();
    while let Some(part) = entry.next() {
        ensure!(
            !part.is_empty() && part != "." && part != "..",
            "unsafe verifier image path"
        );
        let parent = dir.metadata()?;
        ensure!(
            trust(&dir, &parent, private),
            "verifier image parent is mutable by an untrusted owner"
        );
        let last = entry.peek().is_none();
        if last && private {
            ensure!(
                parent.uid() == uid() && parent.mode() & 0o077 == 0,
                "custom verifier enrollment must be a private user-owned 0700 directory"
            );
        }
        let name = CString::new(part)?;
        let flags = libc::O_PATH
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if last { 0 } else { libc::O_DIRECTORY };
        // SAFETY: both the parent fd and the nul-terminated name live for
        // the call. Ownership transfers exactly once for a successful fd.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        ensure!(
            fd >= 0,
            "missing or noncanonical verifier image; include actual regular ELF dependencies"
        );
        let next = unsafe { File::from_raw_fd(fd) };
        if last {
            let meta = next.metadata()?;
            ensure!(
                meta.is_file()
                    && meta.nlink() == 1
                    && meta.mode() & 0o6000 == 0
                    && (64..=MAX_ELF_BYTES).contains(&meta.len())
                    && trust(&next, &meta, private),
                "untrusted, linked, absent, privileged or oversized verifier image"
            );
            if private {
                ensure!(
                    meta.uid() == uid(),
                    "custom verifier must be enrolled by this user"
                );
            }
            ensure!(
                !executable || meta.mode() & 0o111 != 0,
                "registered program is not executable"
            );
            return Ok(Pinned {
                handle: next,
                meta,
                private,
            });
        }
        dir = next;
    }
    anyhow::bail!("missing verifier image leaf")
}

fn visit_images(
    spec: &Manifest,
    mut f: impl FnMut(&str, &str, &str, bool, Pinned) -> Result<()>,
) -> Result<()> {
    let program = program_mount(&spec.program.path).context("unsupported verifier path")?;
    let mut total: u64 = 0;
    for (source, mount, hash, required_exec) in std::iter::once((
        spec.program.path.as_str(),
        program.as_str(),
        spec.program.sha256.as_str(),
        true,
    ))
    .chain(spec.runtime.iter().map(|r| {
        (
            r.path.as_str(),
            r.mount.as_str(),
            r.sha256.as_str(),
            r.mount.starts_with("/check/") || r.mount.starts_with("/lib64/"),
        )
    })) {
        let opened = pin(source, required_exec)?;
        total = total
            .checked_add(opened.meta.len())
            .context("native ELF size overflow")?;
        ensure!(
            total <= MAX_ELF_TOTAL,
            "registered native ELF closure exceeds 64 MiB"
        );
        f(source, mount, hash, required_exec, opened)?;
    }
    Ok(())
}

// Preflight before roles or execution: only metadata of explicitly selected,
// bounded installed runtime images. No project, home scan, or executable read.
pub(super) fn check_metadata(spec: &Manifest) -> Result<()> {
    visit_images(spec, |_, _, _, _, _| Ok(()))
}

fn stamp(m: &Metadata) -> (u64, u64, u64, u64, u32, u32, i64, i64, i64, i64) {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.nlink(),
        m.mode(),
        m.uid(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

pub(super) fn snapshot(spec: &Manifest, retired: &dyn Fn() -> bool) -> Result<Vec<GuestFile>> {
    let mut files = Vec::with_capacity(spec.runtime.len() + 1);
    visit_images(spec, |_, mount, hash, _, opened| {
        ensure!(!retired(), "native capture retired");
        // Reopen precisely our already pinned regular inode, not a new lookup
        // of the requested host pathname. No /proc fd is present in the guest.
        let mut data = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(format!("/proc/self/fd/{}", opened.handle.as_raw_fd()))
            .context("cannot open the pinned regular verifier image")?;
        ensure!(
            stamp(&opened.meta) == stamp(&data.metadata()?),
            "native runtime image changed before capture"
        );
        let n = usize::try_from(opened.meta.len())?;
        let mut bytes = Vec::with_capacity(n);
        let mut buf = [0u8; 16 * 1024];
        loop {
            ensure!(!retired(), "native capture retired");
            let count = data.read(&mut buf)?;
            if count == 0 {
                break;
            }
            ensure!(
                bytes.len().saturating_add(count) <= n,
                "native runtime grew during capture"
            );
            bytes.extend_from_slice(&buf[..count]);
        }
        let after = data.metadata()?;
        ensure!(
            bytes.len() == n
                && stamp(&after) == stamp(&opened.meta)
                && trust(&data, &after, opened.private)
                && super::super::digest(&bytes) == hash,
            "native runtime image or SHA256 changed; no check executed"
        );
        files.push(GuestFile {
            path: mount.to_owned(),
            bytes,
            executable: after.mode() & 0o111 != 0,
        });
        Ok(())
    })?;
    ensure!(!retired(), "native capture expired");
    check_elf_closure(&files, spec, retired)?;
    Ok(files)
}

fn u16_at(b: &[u8], p: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(p..p.checked_add(2).context("ELF overflow")?)
            .context("truncated ELF header")?
            .try_into()?,
    ))
}
fn u32_at(b: &[u8], p: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        b.get(p..p.checked_add(4).context("ELF overflow")?)
            .context("truncated ELF header")?
            .try_into()?,
    ))
}
fn u64_at(b: &[u8], p: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        b.get(p..p.checked_add(8).context("ELF overflow")?)
            .context("truncated ELF header")?
            .try_into()?,
    ))
}
fn elf_span(bytes: &[u8], offset: u64, len: u64) -> Result<&[u8]> {
    let end = offset.checked_add(len).context("ELF segment overflow")?;
    bytes
        .get(usize::try_from(offset)?..usize::try_from(end)?)
        .context("invalid ELF file span")
}
fn cstring(bytes: &[u8], max: usize) -> Result<&str> {
    let end = bytes
        .iter()
        .take(max + 1)
        .position(|&b| b == 0)
        .context("unterminated or oversized ELF string")?;
    Ok(std::str::from_utf8(&bytes[..end])?)
}

// Actual image validation, never a linker search. Allow normal distro
// SONAME aliases only when the pinned image *itself* declares that name.
fn check_elf_closure(
    files: &[GuestFile],
    spec: &Manifest,
    retired: &dyn Fn() -> bool,
) -> Result<()> {
    let mut names = BTreeSet::new();
    for image in &spec.runtime {
        if let Some(name) = super::library_mount_leaf(&image.mount) {
            ensure!(
                names.insert(name),
                "ambiguous duplicate ELF library name in approved loader roots"
            );
        }
    }
    let mut aliases = BTreeMap::new();
    for image in &spec.runtime {
        let host = image
            .path
            .rsplit('/')
            .next()
            .context("missing host image name")?;
        let guest = image
            .mount
            .rsplit('/')
            .next()
            .context("missing guest image name")?;
        if host != guest {
            aliases.insert(image.mount.as_str(), guest);
        }
    }
    for file in files {
        ensure!(!retired(), "native ELF validation retired");
        let b = &file.bytes;
        ensure!(b.get(..7)==Some(b"\x7fELF\x02\x01\x01") && matches!(u16_at(b,16)?,2 | 3)
            && u16_at(b,18)? == 62 && u16_at(b,54)? == 56, "only regular x86-64 ELF programs/images are supported; scripts and unknown ABIs are not executed");
        let ph = u64_at(b, 32)?;
        let count = usize::from(u16_at(b, 56)?);
        ensure!(
            (1..=128).contains(&count),
            "unsupported ELF program header count"
        );
        let phs = elf_span(b, ph, (count * 56) as u64)?;
        let mut dynseg = None;
        let mut loads = Vec::new();
        for h in phs.as_chunks::<56>().0 {
            let (kind, offset, vaddr, size) =
                (u32_at(h, 0)?, u64_at(h, 8)?, u64_at(h, 16)?, u64_at(h, 32)?);
            match kind {
                1 => loads.push((offset, vaddr, size)),
                2 => {
                    ensure!(
                        dynseg.is_none() && size <= 64 * 1024 && size % 16 == 0,
                        "unsupported ELF dynamic table"
                    );
                    dynseg = Some(elf_span(b, offset, size)?);
                }
                3 => {
                    ensure!(size <= 256, "unsupported ELF interpreter");
                    let interp = cstring(elf_span(b, offset, size)?, 255)?;
                    ensure!(
                        files.iter().any(|f| f.path == interp && f.executable),
                        "ELF interpreter missing from explicitly registered executable closure"
                    );
                }
                _ => (),
            }
        }
        let alias = aliases.get(file.path.as_str()).copied();
        let Some(entries) = dynseg else {
            ensure!(
                alias.is_none(),
                "static image cannot provide an ELF SONAME alias"
            );
            continue;
        };
        check_dynamic_dependencies(b, entries, &loads, alias, &names, retired)?;
    }
    ensure!(!retired(), "native ELF closure verification retired");
    Ok(())
}

fn check_dynamic_dependencies(
    b: &[u8],
    entries: &[u8],
    loads: &[(u64, u64, u64)],
    alias: Option<&str>,
    names: &BTreeSet<&str>,
    retired: &dyn Fn() -> bool,
) -> Result<()> {
    let (mut strtab, mut strsize, mut soname) = (None, None, None);
    let mut needs = Vec::new();
    for entry in entries.as_chunks::<16>().0 {
        let (tag, val) = (u64_at(entry, 0)?, u64_at(entry, 8)?);
        match tag {
            0 => break,
            1 => {
                ensure!(
                    needs.len() < super::MAX_RUNTIME_IMAGES,
                    "ELF requires more than the approved dependency limit"
                );
                needs.push(val);
            }
            5 => ensure!(strtab.replace(val).is_none(), "duplicate ELF string table"),
            10 => ensure!(
                strsize.replace(val).is_none(),
                "duplicate ELF string length"
            ),
            // We intentionally don't implement host loader search, caches,
            // guest RPATH rewriting, or an override for NODEFLIB.
            15 | 29 => anyhow::bail!("custom ELF RPATH/RUNPATH is not enrolled"),
            0x6fff_fffb => ensure!(
                val & 0x800 == 0,
                "ELF disables the enrolled default library roots"
            ),
            14 => ensure!(soname.replace(val).is_none(), "duplicate ELF SONAME"),
            _ => (),
        }
    }
    if needs.is_empty() && alias.is_none() {
        return Ok(());
    }
    let address = strtab.context("ELF dependency string table is absent")?;
    let size = strsize.context("ELF dependency string length is absent")?;
    let offset = loads
        .iter()
        .find_map(|&(offset, base, length)| {
            let delta = address.checked_sub(base)?;
            (delta.checked_add(size)? <= length).then_some(())?;
            offset.checked_add(delta)
        })
        .context("ELF dependency table outside a file-backed segment")?;
    let table = elf_span(b, offset, size)?;
    let name_at = |idx: u64| -> Result<&str> {
        cstring(
            table
                .get(usize::try_from(idx)?..)
                .context("bad ELF dependency string")?,
            120,
        )
    };
    if let Some(want) = alias {
        ensure!(
            name_at(soname.context("missing declared ELF SONAME for alias")?)? == want,
            "guest library alias differs from the enrolled ELF SONAME"
        );
    }
    for idx in needs {
        ensure!(!retired(), "native dependency verification retired");
        let name = name_at(idx)?;
        ensure!(
            super::leaf(name) && names.contains(name),
            "native runtime dependency missing from explicitly registered ELF images"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::project_tree::approved_native::{Program, RuntimeImage};

    // Minimal, non-runnable ELF metadata. Tests the pinned file's own dynamic
    // string table rather than trusting a version-like host/guest name.
    fn metadata_with_string(tag: u64, soname: &str) -> Vec<u8> {
        let base = 0x400000u64;
        let table = 240usize;
        let size = soname.len() + 2;
        let len = table + size;
        let mut b = vec![0u8; len];
        b[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        b[16..18].copy_from_slice(&3u16.to_le_bytes());
        b[18..20].copy_from_slice(&62u16.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&2u16.to_le_bytes());
        b[64..68].copy_from_slice(&1u32.to_le_bytes());
        b[80..88].copy_from_slice(&base.to_le_bytes());
        b[96..104].copy_from_slice(&(len as u64).to_le_bytes());
        b[120..124].copy_from_slice(&2u32.to_le_bytes());
        b[128..136].copy_from_slice(&176u64.to_le_bytes());
        b[152..160].copy_from_slice(&64u64.to_le_bytes());
        for (i, (tag, value)) in [(5u64, base + table as u64), (10, size as u64), (tag, 1)]
            .iter()
            .enumerate()
        {
            let p = 176 + i * 16;
            b[p..p + 8].copy_from_slice(&tag.to_le_bytes());
            b[p + 8..p + 16].copy_from_slice(&value.to_le_bytes());
        }
        b[table + 1..len - 1].copy_from_slice(soname.as_bytes());
        b
    }

    #[test]
    fn only_the_pinned_real_images_own_soname_can_back_a_version_alias() {
        let mount = "/lib/x86_64-linux-gnu/libordinary.so.2".to_owned();
        let spec = Manifest {
            program: Program {
                path: "/usr/bin/mawk".into(),
                sha256: String::new(),
            },
            argv: vec![],
            cwd: "/work".into(),
            inputs: vec![],
            cases: vec![],
            timeout_ms: 100,
            runtime: vec![RuntimeImage {
                path: "/usr/lib/x86_64-linux-gnu/libordinary.so.2.4".into(),
                mount: mount.clone(),
                sha256: String::new(),
            }],
        };
        for (soname, allowed) in [("libordinary.so.2", true), ("libordinary.so.1", false)] {
            let file = GuestFile {
                path: mount.clone(),
                bytes: metadata_with_string(14, soname),
                executable: false,
            };
            assert_eq!(
                check_elf_closure(&[file], &spec, &|| false).is_ok(),
                allowed
            );
        }
    }

    #[test]
    fn a_private_executable_basename_never_satisfies_a_loader_dependency() {
        let name = "libordinary.so.2";
        let path = format!("/check/{name}");
        let spec = Manifest {
            program: Program {
                path: "/usr/bin/mawk".into(),
                sha256: String::new(),
            },
            argv: vec![],
            cwd: "/work".into(),
            inputs: vec![],
            cases: vec![],
            timeout_ms: 100,
            runtime: vec![RuntimeImage {
                path: format!("/home/user/.local/lib/oms/approved-checkers/{name}"),
                mount: path.clone(),
                sha256: String::new(),
            }],
        };
        let checker = GuestFile {
            path: "/check/rules".into(),
            bytes: metadata_with_string(1, name),
            executable: true,
        };
        let helper = GuestFile {
            path,
            bytes: metadata_with_string(14, name),
            executable: true,
        };
        let err = check_elf_closure(&[checker, helper], &spec, &|| false).unwrap_err();
        assert!(err.to_string().contains("dependency missing"));
    }
}
