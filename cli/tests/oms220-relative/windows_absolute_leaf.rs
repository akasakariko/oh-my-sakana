//! Scratch-only supported-API candidate for cooperating writers on an
//! externally verified, pinned, user-owned local NTFS namespace.
#![allow(dead_code)]

const CAPACITY: usize = 260;

fn ordinary_parent(handle_path: &str) -> Option<&str> {
    let p = handle_path.strip_prefix(r"\\?\")?;
    let b = p.as_bytes();
    if b.len() < 4 || !b[0].is_ascii_alphabetic() || &b[1..3] != b":\\" {
        return None;
    }
    for component in p[3..].split('\\') {
        if component.is_empty()
            || component.ends_with([' ', '.'])
            || component
                .chars()
                .any(|c| !c.is_ascii_alphanumeric() && !matches!(c, ' ' | '-' | '_' | '.'))
        {
            return None;
        }
        let stem = component.split('.').next()?.trim_end().to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ["COM", "LPT"].into_iter().any(|prefix| {
                stem.strip_prefix(prefix)
                    .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
            })
        {
            return None;
        }
    }
    (p.encode_utf16().count() + "\\oms.exe".len() < CAPACITY).then_some(p)
}

#[repr(C)]
struct RenamePacket {
    replace_if_exists: u32,
    null_root: usize,
    name_length_bytes: u32,
    name: [u16; CAPACITY],
}

impl RenamePacket {
    fn absolute_child(parent: &str) -> Self {
        let mut packet = Self {
            replace_if_exists: 1,
            null_root: 0,
            name_length_bytes: 0,
            name: [0; CAPACITY],
        };
        let path = format!("{parent}\\oms.exe");
        for (i, unit) in path.encode_utf16().enumerate() {
            packet.name[i] = unit;
            packet.name_length_bytes += 2;
        }
        packet
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub mod amd64 {
    use super::*;
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    const SHARE_READ_WRITE: u32 = 3;
    const SHARE_ALL: u32 = 7;
    const ATTR_REPARSE_POINT: u32 = 0x400;
    const OPEN_REPARSE: u32 = 0x0020_0000;
    const DIRECTORY_OPEN: u32 = 0x0200_0000;
    const ATTR_ONLY: u32 = 0x80;
    const READ_WRITE: u32 = 0xC000_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            handle: *mut c_void,
            path: *mut u16,
            units: u32,
            flags: u32,
        ) -> u32;
        fn GetFileInformationByHandleEx(
            handle: *mut c_void,
            class: i32,
            output: *mut c_void,
            bytes: u32,
        ) -> i32;
        fn SetFileInformationByHandle(
            handle: *mut c_void,
            class: i32,
            input: *const c_void,
            bytes: u32,
        ) -> i32;
    }

    #[derive(Debug)]
    pub enum Refusal {
        Preflight(&'static str, io::Error),
        Changed(&'static str),
        Native(io::Error),
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct ObjectId {
        volume: u64,
        file_id: [u8; 16],
    }

    pub fn object_id(file: &File) -> io::Result<ObjectId> {
        let mut id = ObjectId {
            volume: 0,
            file_id: [0; 16],
        };
        // SAFETY: borrowed handle and writable fixed FILE_ID_INFO.
        let rc = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                18,
                std::ptr::from_mut(&mut id).cast::<c_void>(),
                24,
            )
        };
        if rc != 0 {
            Ok(id)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn verified_kind(file: &File, directory: bool) -> io::Result<()> {
        let meta = file.metadata()?;
        if meta.file_attributes() & ATTR_REPARSE_POINT != 0
            || (directory && !meta.is_dir())
            || (!directory && !meta.is_file())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "object kind or reparse point",
            ));
        }
        Ok(())
    }

    fn canonical_path(parent: &File) -> io::Result<String> {
        let mut buf = [0u16; CAPACITY + 8];
        // SAFETY: borrowed root and writable bounded UTF-16 buffer.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                parent.as_raw_handle(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                0,
            )
        } as usize; // normalized, DOS volume
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n >= buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "path exceeds supported bound",
            ));
        }
        let p = String::from_utf16(&buf[..n]).map_err(io::Error::other)?;
        ordinary_parent(&p).map(str::to_owned).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "not a supported canonical DOS install path",
            )
        })
    }

    fn gate(parent: &Path, basename: &str) -> io::Result<File> {
        let file = OpenOptions::new()
            .access_mode(READ_WRITE)
            .share_mode(0)
            .custom_flags(OPEN_REPARSE)
            .open(parent.join(basename))?;
        verified_kind(&file, false)?;
        Ok(file)
    }

    pub struct Exclusive<'a> {
        parent: &'a File,
        parent_id: ObjectId,
        canonical_parent: String,
        _writer: File,
        _live: File,
    }

    impl<'a> Exclusive<'a> {
        /// Caller vouches that root was selected by ownership/local NTFS/
        /// parent chain checks, with no path rebinding or noncooperating writers.
        /// Do not call on arbitrary config paths. This fixture-side acquisition
        /// opens existing sidecars only; real worker would receive its writer.
        pub fn for_pinned_root(parent: &'a File) -> Result<Self, Refusal> {
            verified_kind(parent, true).map_err(|e| Refusal::Preflight("pinned root kind", e))?;
            let parent_id =
                object_id(parent).map_err(|e| Refusal::Preflight("pinned root id", e))?;
            let canonical_parent =
                canonical_path(parent).map_err(|e| Refusal::Preflight("handle-derived root", e))?;
            let dir = Path::new(&canonical_parent);
            let writer = gate(dir, "oms.exe.lock")
                .map_err(|e| Refusal::Preflight("existing writer gate", e))?;
            let live = gate(dir, "oms.exe.live")
                .map_err(|e| Refusal::Preflight("existing exclusive live gate", e))?;
            Ok(Self {
                parent,
                parent_id,
                canonical_parent,
                _writer: writer,
                _live: live,
            })
        }

        /// Re-observes root, staged handle, and fixed live leaf; invokes the
        /// documented normal FileRenameInfo class 3 once, with null root.
        /// Receipt authority and config/binary result verification stay above
        /// this leaf. All permitted namespace mutators must share the gates.
        pub fn replace_once(
            &self,
            stage: &File,
            expected_old: ObjectId,
            expected_stage: ObjectId,
        ) -> Result<(), Refusal> {
            let id = object_id(self.parent)
                .map_err(|e| Refusal::Preflight("root identity refresh", e))?;
            let current_path = canonical_path(self.parent)
                .map_err(|e| Refusal::Preflight("root path refresh", e))?;
            if id != self.parent_id || current_path != self.canonical_parent {
                return Err(Refusal::Changed("pinned root changed"));
            }
            let reopened = OpenOptions::new()
                .access_mode(ATTR_ONLY)
                .share_mode(SHARE_READ_WRITE)
                .custom_flags(DIRECTORY_OPEN | OPEN_REPARSE)
                .open(&current_path)
                .map_err(|e| Refusal::Preflight("reopen effective absolute parent", e))?;
            verified_kind(&reopened, true)
                .map_err(|e| Refusal::Preflight("reopened root kind", e))?;
            if object_id(&reopened).map_err(|e| Refusal::Preflight("reopened root id", e))? != id {
                return Err(Refusal::Changed(
                    "absolute parent no longer names pinned root",
                ));
            }
            verified_kind(stage, false)
                .map_err(|e| Refusal::Preflight("verified stage kind", e))?;
            if expected_old == expected_stage
                || expected_stage.volume != id.volume
                || expected_old.volume != id.volume
                || object_id(stage).map_err(|e| Refusal::Preflight("stage handle id", e))?
                    != expected_stage
            {
                return Err(Refusal::Changed(
                    "stage identity or same-volume expectation changed",
                ));
            }
            let leaf = PathBuf::from(&current_path).join("oms.exe");
            let old = OpenOptions::new()
                .access_mode(ATTR_ONLY)
                .share_mode(SHARE_ALL)
                .custom_flags(OPEN_REPARSE)
                .open(&leaf)
                .map_err(|e| Refusal::Preflight("current absolute target open", e))?;
            verified_kind(&old, false)
                .map_err(|e| Refusal::Preflight("current absolute target kind", e))?;
            if object_id(&old).map_err(|e| Refusal::Preflight("current absolute target id", e))?
                != expected_old
            {
                return Err(Refusal::Changed(
                    "current target differs from active receipt",
                ));
            }
            // Existing receipt anchors must keep the old/prepare objects live.
            // Do not hold a target open that may block class-3 replacement.
            drop(old);
            let packet = RenamePacket::absolute_child(&current_path);
            // SAFETY: staged handle and fixed, live C-compatible x64 packet.
            // An explicit absolute DOS filename is used; RootDirectory is NULL.
            let rc = unsafe {
                SetFileInformationByHandle(
                    stage.as_raw_handle(),
                    3,
                    std::ptr::from_ref(&packet).cast::<c_void>(),
                    std::mem::size_of::<RenamePacket>() as u32,
                )
            };
            let result = if rc != 0 {
                Ok(())
            } else {
                Err(Refusal::Native(io::Error::last_os_error()))
            };
            drop(reopened); // held through actual rename, not just query
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_drive_normalization_rejects_non_direct_and_aliased_forms() {
        assert_eq!(
            ordinary_parent(r"\\?\C:\Users\runner admin\OMS"),
            Some(r"C:\Users\runner admin\OMS")
        );
        for p in [
            r"C:\Users\me",
            r"\\?\UNC\server\share",
            r"\\?\Volume{x}\OMS",
            r"\\?\C:\foo\..\OMS",
            r"\\?\C:\foo.\OMS",
            r"\\?\C:\foo\NUL.txt",
            r"\\?\C:\foo:stream",
            r"\\?\C:\foo\\OMS",
            r"\\?\C:\foo/OMS",
            r"\\?\C:\",
            r"\\?\C:\foo\ ",
        ] {
            assert_eq!(ordinary_parent(p), None, "{p}");
        }
    }
    #[test]
    fn exact_fixed_leaf_packet_includes_nul_count_excludes_it() {
        let p = RenamePacket::absolute_child(r"C:\fixture\owned");
        let s: Vec<u16> = r"C:\fixture\owned\oms.exe".encode_utf16().collect();
        assert_eq!(p.name_length_bytes as usize, s.len() * 2);
        assert_eq!(p.null_root, 0);
        assert_eq!(&p.name[..s.len()], s);
        assert_eq!(p.name[s.len()], 0);
        assert_eq!(std::mem::offset_of!(RenamePacket, name), 20);
    }
}
