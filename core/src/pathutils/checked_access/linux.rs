use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;

#[derive(PartialEq, Eq)]
pub struct Access {
    uid: u32,
    gid: u32,
    selinux: Option<Vec<u8>>,
}

const MAX_XATTR: usize = 65_536;

// Recognized Linux local filesystems that implement POSIX ownership/mode and
// enumerate their access ACLs with flistxattr. An empty xattr list on an
// arbitrary network, synthetic, or stacked filesystem is not such evidence.
// Type numbers are the public UAPI linux/magic.h constants.
fn supports_posix_access(magic: u32) -> bool {
    const EXT: u32 = 0xef53; // ext2/3/4 share this magic
    const XFS: u32 = 0x5846_5342;
    const BTRFS: u32 = 0x9123_683e;
    const F2FS: u32 = 0xf2f5_2010;
    const TMPFS: u32 = 0x0102_1994;
    matches!(magic, EXT | XFS | BTRFS | F2FS | TMPFS)
}

pub fn inspect(file: &File) -> io::Result<Access> {
    let stat = file.metadata()?;
    let fd = file.as_raw_fd();
    let mut volume = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fd is borrowed and the output storage is valid for statfs.
    if unsafe { libc::fstatfs(fd, volume.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatfs succeeded. Compare the normalized 32-bit magic.
    if !supports_posix_access(unsafe { volume.assume_init() }.f_type as u32) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "checked edit cannot verify access on this filesystem; use an ordinary editor",
        ));
    }
    // SAFETY: the caller keeps this fd open and the supplied slice is writable.
    // A zero-sized query only obtains the size; recheck the filled buffer and
    // never accept a partial or grown record.
    let names = bounded(|buffer, size| unsafe { libc::flistxattr(fd, buffer.cast(), size) })?;
    let mut selinux = None;
    for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        if name != b"security.selinux" {
            // In particular POSIX / NFS ACLs, filesystem-specific access
            // metadata and file capabilities must not disappear on replacement.
            // Do not read arbitrary attributes just to return a refusal.
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file has extended metadata that checked editing cannot preserve",
            ));
        }
        // SAFETY: fd and buffer have the same lifetime as above; the attribute
        // name is a NUL-terminated static string. Do not log its value.
        selinux = Some(bounded(|buffer, size| unsafe {
            libc::fgetxattr(fd, c"security.selinux".as_ptr(), buffer.cast(), size)
        })?);
    }
    Ok(Access {
        uid: stat.uid(),
        gid: stat.gid(),
        selinux,
    })
}

fn bounded<F>(read: F) -> io::Result<Vec<u8>>
where
    F: Fn(*mut u8, usize) -> isize,
{
    let count = read(std::ptr::null_mut(), 0);
    let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
    if count > MAX_XATTR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file metadata is too large",
        ));
    }
    let mut buffer = vec![0; count];
    let filled = read(buffer.as_mut_ptr(), count);
    let filled = usize::try_from(filled).map_err(|_| io::Error::last_os_error())?;
    if filled != count {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file metadata changed during edit",
        ));
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashline_requires_recognized_local_posix_filesystem() {
        for magic in [0xef53, 0x5846_5342, 0x9123_683e, 0xf2f5_2010, 0x0102_1994] {
            assert!(supports_posix_access(magic));
        }
        // CIFS, SMB2, NFS, FUSE, VFAT, exFAT, overlayfs and unknown:
        for magic in [
            0xff53_4d42,
            0xfe53_4d42,
            0x6969,
            0x6573_5546,
            0x4d44,
            0x2011_bab0,
            0x794c_7630,
            0,
        ] {
            assert!(!supports_posix_access(magic));
        }
    }

    #[test]
    fn hashline_refuses_unpreserved_metadata_without_reading_its_value() {
        let f = tempfile::tempfile().unwrap();
        assert!(inspect(&f).is_ok());
        let value = b"example";
        // SAFETY: the file is held, pointers are valid for the supplied lengths.
        let set = unsafe {
            libc::fsetxattr(
                f.as_raw_fd(),
                c"user.oms_fixture".as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
        assert_eq!(
            inspect(&f).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
