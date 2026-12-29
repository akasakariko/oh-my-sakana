//! Bind checked publication to open files and directories on the actual volume.
use std::{io, path::Path};

use cap_std::fs::{Dir, File, Metadata};

fn changed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "checked file identity changed")
}

#[cfg(not(windows))]
fn same(a: &Metadata, b: &Metadata) -> bool {
    use cap_fs_ext::MetadataExt as _;
    a.ino() != 0 && (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Return the no-follow entry metadata only if it denotes the held regular file.
pub fn file_entry(dir: &Dir, name: &Path, held: &File) -> io::Result<Metadata> {
    #[cfg(not(windows))]
    let (named, matches) = {
        let named = dir.symlink_metadata(name)?;
        let matches = same(&held.metadata()?, &named);
        (named, matches)
    };
    #[cfg(windows)]
    let (named, matches) = {
        use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
        use cap_std::fs::MetadataExt as _;
        use cap_std::fs::{OpenOptions, OpenOptionsExt as _};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        // Attribute-only access does not request data-read or data-write sharing
        // from a held checked stage. No descent through a final reparse point.
        let mut options = OpenOptions::new();
        options
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .follow(FollowSymlinks::No);
        let opened = dir.open_with(name, &options)?;
        let named = opened.metadata()?;
        let matches = named.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && windows::id(held)? == windows::id(&opened)?;
        (named, matches)
    };
    if !named.is_file() || !matches {
        return Err(changed());
    }
    Ok(named)
}

pub fn same_directory(a: &Dir, b: &Dir) -> io::Result<bool> {
    #[cfg(not(windows))]
    {
        Ok(same(&a.dir_metadata()?, &b.dir_metadata()?))
    }
    #[cfg(windows)]
    {
        Ok(windows::id(a)? == windows::id(b)?)
    }
}

#[cfg(windows)]
mod windows {
    use std::{io, mem::size_of, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };

    // ReFS does not guarantee uniqueness of the legacy 64-bit file index.
    // Retain all 128 bits, together with the volume serial, or refuse an edit.
    #[derive(Eq, PartialEq)]
    pub(super) struct Id(u64, [u8; 16]);

    fn from_info(info: FILE_ID_INFO) -> io::Result<Id> {
        if info.FileId.Identifier == [0; 16] {
            return Err(super::changed());
        }
        Ok(Id(info.VolumeSerialNumber, info.FileId.Identifier))
    }

    pub(super) fn id(handle: &impl AsRawHandle) -> io::Result<Id> {
        let mut info = FILE_ID_INFO::default();
        // SAFETY: handle stays open; FileIdInfo writes the full declared
        // structure on success. No buffer contents are used on error.
        if unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileIdInfo,
                std::ptr::from_mut(&mut info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        from_info(info)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::Storage::FileSystem::FILE_ID_128;

        #[test]
        fn hashline_windows_identity_retains_volume_and_high_object_bits() {
            fn identity(volume: u64, low: u8, high: u8) -> io::Result<Id> {
                let mut bytes = [0; 16];
                bytes[0] = low;
                bytes[15] = high;
                from_info(FILE_ID_INFO {
                    VolumeSerialNumber: volume,
                    FileId: FILE_ID_128 { Identifier: bytes },
                })
            }
            assert!(identity(5, 1, 0).unwrap() != identity(5, 1, 2).unwrap());
            assert!(identity(5, 1, 2).unwrap() != identity(6, 1, 2).unwrap());
            assert!(identity(5, 0, 0).is_err());
        }
    }
}
