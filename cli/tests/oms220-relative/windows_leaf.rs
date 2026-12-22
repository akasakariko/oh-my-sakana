//! Experimental Windows leaves. No main/installer wiring.
//! Caller must validate and pin a user-owned local NTFS install root and
//! a private, handle-bound staged release. Paths do not establish authority.
#![allow(dead_code)]

use std::ffi::c_void;
const FILE_RENAME_INFO: i32 = 3;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const ATTR_REPARSE_POINT: u32 = 0x0400;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 1;

#[derive(Clone, Copy)]
pub enum Gate {
    SharedLive,
    ExclusiveLive,
    ExistingWriter,
}
impl Gate {
    fn settings(self) -> (&'static str, u32, u32) {
        match self {
            Self::SharedLive => ("oms.exe.live", GENERIC_READ, FILE_SHARE_READ),
            Self::ExclusiveLive => ("oms.exe.live", GENERIC_READ | GENERIC_WRITE, 0),
            Self::ExistingWriter => ("oms.exe.lock", GENERIC_READ | GENERIC_WRITE, 0),
        }
    }
}

#[repr(C)]
struct RenamePacket {
    replace_if_exists: u32,
    parent: *mut c_void,
    name_length_bytes: u32,
    name: [u16; 8],
}
impl RenamePacket {
    fn one(parent: *mut c_void) -> Self {
        // FILE_RENAME_INFO (class 3), zero-padded replacement flag.
        // Exact relative basename UTF-16, count excludes trailing NUL.
        Self {
            replace_if_exists: 1,
            parent,
            name_length_bytes: 14,
            name: [111, 109, 115, 46, 101, 120, 101, 0],
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub mod amd64 {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::{AsRawHandle, BorrowedHandle};
    use std::path::Path;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            handle: *mut c_void,
            file_information_class: i32,
            file_information: *const c_void,
            buffer_length: u32,
        ) -> i32;
    }

    /// The caller must pin the already-validated directory/path against reparse
    /// or substitution. Enrollment creates persistent sidecars separately.
    /// Use only in managed state. Access denied is not evidence of contention.
    pub fn try_open_preexisting_gate(
        pinned_install_canonical_path: &Path,
        gate: Gate,
    ) -> io::Result<File> {
        let (name, access, sharing) = gate.settings();
        let file = OpenOptions::new()
            .access_mode(access)
            .share_mode(sharing)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(pinned_install_canonical_path.join(name))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.file_attributes() & ATTR_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid OMS gate",
            ));
        }
        Ok(file)
    }

    /// Native final operation after exclusive live + writer ownership and
    /// bound-stage/old-generation validation. No receipt writes or fallback.
    /// The caller supplies validated same-volume directory authority and the
    /// verified stage handle opened with DELETE. This fixed basename + root
    /// handle variant is UNTESTED on Windows (prior witness used absolute name).
    /// Re-observe both states before calling an API error an ordinary refusal.
    pub fn replace_bound_stage_once(
        parent: BorrowedHandle<'_>,
        stage: BorrowedHandle<'_>,
    ) -> io::Result<()> {
        let p = RenamePacket::one(parent.as_raw_handle());
        // SAFETY: borrowed handles and fixed C-compatible x64 buffer live
        // through the call; Windows validates file types/access/namespace.
        let success = unsafe {
            SetFileInformationByHandle(
                stage.as_raw_handle(),
                FILE_RENAME_INFO,
                std::ptr::from_ref(&p).cast::<c_void>(),
                std::mem::size_of::<RenamePacket>() as u32,
            )
        };
        if success != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn root_handle_packet_layout() {
        if std::mem::size_of::<*mut c_void>() != 8 {
            return;
        }
        let p = RenamePacket::one(std::ptr::without_provenance_mut(0x220));
        assert_eq!(std::mem::offset_of!(RenamePacket, parent), 8);
        assert_eq!(std::mem::offset_of!(RenamePacket, name_length_bytes), 16);
        assert_eq!(std::mem::offset_of!(RenamePacket, name), 20);
        assert_eq!(std::mem::size_of::<RenamePacket>(), 40);
        assert_eq!(p.replace_if_exists, 1);
        assert_eq!(p.parent.addr(), 0x220);
        assert_eq!(p.name_length_bytes, 14);
        assert_eq!(&p.name[..7], &"oms.exe".encode_utf16().collect::<Vec<_>>());
        assert_eq!(p.name[7], 0);
    }
    #[test]
    fn live_gate_sharing_and_existing_writer_name() {
        assert_eq!(
            Gate::SharedLive.settings(),
            ("oms.exe.live", GENERIC_READ, FILE_SHARE_READ)
        );
        assert_eq!(
            Gate::ExclusiveLive.settings(),
            ("oms.exe.live", GENERIC_READ | GENERIC_WRITE, 0)
        );
        assert_eq!(
            Gate::ExistingWriter.settings(),
            ("oms.exe.lock", GENERIC_READ | GENERIC_WRITE, 0)
        );
    }
}
