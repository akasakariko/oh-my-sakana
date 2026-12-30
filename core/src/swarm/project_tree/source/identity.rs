//! Handle metadata only. No opening, path lookup, publication or permission
//! decision. Unsupported identity evidence refuses the capture.

use std::fs::File;

use anyhow::{ensure, Result};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Identity {
    volume: u64,
    object: [u8; 16],
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Witness {
    pub(super) identity: Identity,
    pub(super) len: usize,
    pub(super) executable: bool,
    // Native full mode/attributes and change timestamps, except access time
    // (a read can update atime). No interpretation as admission authority.
    attributes: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
pub(super) fn inspect(file: &File) -> Result<Witness> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1 && metadata.ino() != 0,
        "source handle is not an identified single-link regular file"
    );
    let mut object = [0; 16];
    object[..8].copy_from_slice(&metadata.ino().to_be_bytes());
    Ok(Witness {
        identity: Identity {
            volume: metadata.dev(),
            object,
        },
        len: usize::try_from(metadata.len())?,
        executable: metadata.mode() & 0o100 != 0,
        attributes: metadata.mode(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}

#[cfg(windows)]
pub(super) fn inspect(file: &File) -> Result<Witness> {
    use std::{mem::size_of, os::windows::io::AsRawHandle as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, FileIdInfo, FileStandardInfo, GetFileInformationByHandleEx, GetFileType,
        FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_ID_INFO, FILE_STANDARD_INFO,
        FILE_TYPE_DISK,
    };
    let handle = file.as_raw_handle();
    // SAFETY: all queries use the live borrowed handle and exactly the
    // documented structure for that class; outputs are inspected only on
    // successful calls. They do not open or read any file data.
    ensure!(
        file.metadata()?.is_file() && unsafe { GetFileType(handle) } == FILE_TYPE_DISK,
        "source handle is not a regular disk file"
    );
    let mut id = FILE_ID_INFO::default();
    let mut standard = FILE_STANDARD_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    let inspected = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            std::ptr::from_mut(&mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                handle,
                FileStandardInfo,
                std::ptr::from_mut(&mut standard).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            ) != 0
            && GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                std::ptr::from_mut(&mut basic).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0
    };
    ensure!(inspected, "source handle identity or metadata unavailable");
    ensure!(
        id.FileId.Identifier != [0; 16]
            && standard.NumberOfLinks == 1
            && standard.Directory as u8 == 0
            && standard.DeletePending as u8 == 0
            && basic.FileAttributes
                & (FILE_ATTRIBUTE_DEVICE
                    | FILE_ATTRIBUTE_DIRECTORY
                    | FILE_ATTRIBUTE_OFFLINE
                    | FILE_ATTRIBUTE_REPARSE_POINT
                    | FILE_ATTRIBUTE_RECALL_ON_OPEN
                    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
                == 0,
        "source handle is not an identified single-link ordinary file"
    );
    Ok(Witness {
        identity: Identity {
            volume: id.VolumeSerialNumber,
            object: id.FileId.Identifier,
        },
        len: usize::try_from(standard.EndOfFile)?,
        // Match the existing project-tree mode projection on Windows; there
        // is no POSIX executable bit to project from the handle.
        executable: false,
        attributes: basic.FileAttributes,
        modified: (basic.LastWriteTime, 0),
        changed: (basic.ChangeTime, 0),
    })
}

#[cfg(not(any(unix, windows)))]
pub(super) fn inspect(_: &File) -> Result<Witness> {
    anyhow::bail!("source handle identity is unsupported on this platform")
}
