//! Bounded installed-image audit, before spawning the fixed diagnostic
//! executable. Mach-O constants from XNU EXTERNAL_HEADERS/mach-o/loader.h.
//! Keep the build audit tools/diagnostics/darwin-sealed/macho_audit.py aligned.
use anyhow::{ensure, Result};
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

const SYSTEM: &[u8] = b"/usr/lib/libSystem.B.dylib";
const STATIC_APPLE: &[&[u8]] = &[
    SYSTEM,
    b"/usr/lib/libiconv.2.dylib",
    b"/usr/lib/libc++.1.dylib",
    b"/usr/lib/libc++abi.dylib",
    b"/usr/lib/libz.1.dylib",
];
const PASSIVE: &[u32] = &[
    0x2, 0xb, 0x1b, 0x2a, 0x80000022, 0x26, 0x29, 0x80000033, 0x80000034, 0x2e, 0x2b, 0x1e, 0x16,
];
const INIT_TYPES: &[u32] = &[0x9, 0xa, 0xd, 0x15, 0x16];
const INIT_NAMES: &[&[u8]] = &[
    b"__mod_init_func",
    b"__mod_term_func",
    b"__init_offsets",
    b"__thread_init",
    b"__interpose",
];
const LIMIT: usize = 1024 * 1024;

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}
fn cstring(cmd: &[u8], minimum: usize) -> Option<&[u8]> {
    if cmd.len() < minimum {
        return None;
    }
    let offset = usize::try_from(u32_at(cmd, 8)?).ok()?;
    if offset < minimum {
        return None;
    }
    let tail = cmd.get(offset..)?;
    let end = tail.iter().position(|&c| c == 0)?;
    (end > 0).then_some(&tail[..end])
}
fn sections_allowed(cmd: &[u8]) -> Option<()> {
    if cmd.len() < 72 {
        return None;
    }
    // Reject initially writable+executable segments. Hardened runtime is
    // verified live separately, before releasing the protocol.
    if u32_at(cmd, 60)? & 0x6 == 0x6 {
        return None;
    }
    let count = usize::try_from(u32_at(cmd, 64)?).ok()?;
    if count > 1024 || 72 + 80 * count != cmd.len() {
        return None;
    }
    for i in 0..count {
        let sec = 72 + 80 * i;
        let name = cmd.get(sec..sec + 16)?;
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        let name = &name[..end];
        let size = u64_at(cmd, sec + 40)?;
        let kind = u32_at(cmd, sec + 64)? & 0xff;
        if size != 0
            && (INIT_TYPES.contains(&kind)
                || INIT_NAMES.contains(&name)
                || name.starts_with(b"__objc_"))
        {
            return None;
        }
    }
    Some(())
}
fn commands(data: &[u8], file_size: u64, count: u32, static_peer: bool) -> Option<()> {
    let mut at = 32usize;
    let mut seen = BTreeSet::new();
    let mut deps = BTreeSet::new();
    for _ in 0..count {
        let kind = u32_at(data, at)?;
        let len = usize::try_from(u32_at(data, at.checked_add(4)?)?).ok()?;
        if len < 8 || !len.is_multiple_of(8) {
            return None;
        }
        let cmd = data.get(at..at.checked_add(len)?)?;
        at += len;
        match kind {
            0x19 => sections_allowed(cmd)?,
            0xc => {
                let dep = cstring(cmd, 24)?;
                if !(if static_peer {
                    STATIC_APPLE.contains(&dep)
                } else {
                    dep == SYSTEM
                }) || !deps.insert(dep)
                {
                    return None;
                }
            }
            0xe => {
                if !seen.insert(kind) || cstring(cmd, 12)? != b"/usr/lib/dyld" {
                    return None;
                }
            }
            0x80000028 => {
                let entry = u64_at(cmd, 8)?;
                if !seen.insert(kind) || len != 24 || entry == 0 || entry >= file_size {
                    return None;
                }
            }
            0x1d => {
                let offset = u64::from(u32_at(cmd, 8)?);
                let size = u64::from(u32_at(cmd, 12)?);
                if !seen.insert(kind)
                    || len != 16
                    || size == 0
                    || offset < data.len() as u64
                    || offset + size > file_size
                {
                    return None;
                }
            }
            0x32 => {
                let tools = usize::try_from(u32_at(cmd, 20)?).ok()?;
                if !seen.insert(kind)
                    || len < 24
                    || u32_at(cmd, 8)? != 1
                    || 24usize.checked_add(8usize.checked_mul(tools)?)? != len
                {
                    return None;
                }
            }
            // Reject every unrecognized loader command, not just known
            // RPATH/DYLD_ENV/LC_ROUTINES/thread/weak/re-export/lazy commands.
            other => {
                if !PASSIVE.contains(&other) {
                    return None;
                }
            }
        }
    }
    if at != data.len()
        || !deps.contains(SYSTEM)
        || ![0xe, 0x80000028, 0x1d, 0x32]
            .iter()
            .all(|kind| seen.contains(kind))
    {
        return None;
    }
    Some(())
}
fn audit_bytes(data: &[u8], file_size: u64, cpu: u32, static_peer: bool) -> Option<()> {
    if data.len() < 32
        || file_size < data.len() as u64
        || u32_at(data, 0)? != 0xfeedfacf
        || u32_at(data, 4)? != cpu
        || u32_at(data, 12)? != 2
        || u32_at(data, 24)? & 0x200000 == 0
        || u32_at(data, 24)? & 0x20000 != 0
    {
        return None;
    }
    let count = u32_at(data, 16)?;
    let length = usize::try_from(u32_at(data, 20)?).ok()?;
    if count == 0 || count > 256 || length == 0 || length > LIMIT || 32 + length != data.len() {
        return None;
    }
    commands(data, file_size, count, static_peer)
}

pub(super) fn audit(path: &Path, static_peer: bool) -> Result<()> {
    let cpu = match std::env::consts::ARCH {
        "aarch64" => 0x0100000c,
        "x86_64" => 0x01000007,
        _ => anyhow::bail!("unsupported sealed executable architecture"),
    };
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = file.metadata()?;
    ensure!(
        before.is_file()
            && before.nlink() == 1
            && before.uid() == 0
            && before.mode() & 0o6022 == 0
            && before.len() <= 2 * 1024 * 1024 * 1024,
        "untrusted sealed executable image"
    );
    let mut header = [0u8; 32];
    file.read_exact(&mut header)?;
    let length = usize::try_from(u32_at(&header, 20).unwrap_or(u32::MAX))?;
    ensure!(length <= LIMIT, "sealed executable load command limit");
    let mut bytes = Vec::with_capacity(32 + length);
    bytes.extend_from_slice(&header);
    bytes.resize(32 + length, 0);
    file.read_exact(&mut bytes[32..])?;
    ensure!(
        audit_bytes(&bytes, before.len(), cpu, static_peer).is_some(),
        "sealed executable pre-main audit refused"
    );
    let after = file.metadata()?;
    ensure!(
        before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.len() == after.len()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec(),
        "sealed executable changed during audit"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn command(kind: u32, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        out[..4].copy_from_slice(&kind.to_le_bytes());
        out[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        out
    }
    fn with_string(kind: u32, offset: usize, s: &[u8]) -> Vec<u8> {
        let len = (offset + s.len() + 1).next_multiple_of(8);
        let mut cmd = command(kind, len);
        cmd[8..12].copy_from_slice(&(offset as u32).to_le_bytes());
        cmd[offset..offset + s.len()].copy_from_slice(s);
        cmd
    }
    fn image(extra: Option<Vec<u8>>, replacement: Option<&[u8]>) -> Vec<u8> {
        let mut build = command(0x32, 24);
        build[8..12].copy_from_slice(&1u32.to_le_bytes());
        let mut main = command(0x80000028, 24);
        main[8..16].copy_from_slice(&1024u64.to_le_bytes());
        let mut signing = command(0x1d, 16);
        signing[8..12].copy_from_slice(&2048u32.to_le_bytes());
        signing[12..16].copy_from_slice(&64u32.to_le_bytes());
        let mut commands = vec![
            with_string(0xe, 12, b"/usr/lib/dyld"),
            with_string(0xc, 24, replacement.unwrap_or(SYSTEM)),
            main,
            signing,
            build,
        ];
        if let Some(extra) = extra {
            commands.push(extra);
        }
        let mut out = vec![0; 32];
        out[0..4].copy_from_slice(&0xfeedfacfu32.to_le_bytes());
        out[4..8].copy_from_slice(&0x0100000cu32.to_le_bytes());
        out[12..16].copy_from_slice(&2u32.to_le_bytes());
        out[16..20].copy_from_slice(&(commands.len() as u32).to_le_bytes());
        out[20..24]
            .copy_from_slice(&(commands.iter().map(Vec::len).sum::<usize>() as u32).to_le_bytes());
        out[24..28].copy_from_slice(&0x200000u32.to_le_bytes());
        out.extend(commands.into_iter().flatten());
        out
    }
    #[test]
    fn mach_o_rejects_pre_main_imports_and_initializers() {
        let ok = |bytes: &[u8]| audit_bytes(bytes, 4096, 0x0100000c, true).is_some();
        assert!(ok(&image(None, None)));
        for kind in [
            0x4, 0x5, 0x11, 0x1a, 0x8000001c, 0x27, 0x80000018, 0x80000023, 0x9999,
        ] {
            assert!(!ok(&image(Some(command(kind, 8)), None)));
        }
        assert!(!ok(&image(None, Some(b"/opt/untrusted.dylib"))));
        for typ in [0x9u32, 0xa, 0xd, 0x15, 0x16] {
            let mut seg = command(0x19, 152);
            seg[64..68].copy_from_slice(&1u32.to_le_bytes());
            seg[112..120].copy_from_slice(&8u64.to_le_bytes());
            seg[136..140].copy_from_slice(&typ.to_le_bytes());
            assert!(!ok(&image(Some(seg), None)));
        }
        let mut seg = command(0x19, 152);
        seg[64..68].copy_from_slice(&1u32.to_le_bytes());
        seg[72..88].copy_from_slice(b"__objc_nlclslist");
        seg[112..120].copy_from_slice(&8u64.to_le_bytes());
        assert!(!ok(&image(Some(seg), None)));
        let mut stack = image(None, None);
        stack[24..28].copy_from_slice(&0x220000u32.to_le_bytes());
        assert!(!ok(&stack));
        let mut wx = command(0x19, 72);
        wx[60..64].copy_from_slice(&0x6u32.to_le_bytes());
        assert!(!ok(&image(Some(wx), None)));
    }
}
