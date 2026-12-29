//! Compare access to the two opened files, not permissions looked up by name.
//! A replacement won't inherit the old file's explicit DACL or integrity label.

use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::{fs::MetadataExt as _, io::AsRawHandle as _};
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE};
use windows_sys::Win32::Security::{
    GetKernelObjectSecurity, ATTRIBUTE_SECURITY_INFORMATION, DACL_SECURITY_INFORMATION,
    GROUP_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    SCOPE_SECURITY_INFORMATION, SECURITY_DESCRIPTOR_RELATIVE, SE_DACL_PRESENT, SE_SELF_RELATIVE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileStreamInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW, FILE_ATTRIBUTE_EA,
    FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
};
use windows_sys::Win32::System::SystemServices::{FILE_NAMED_STREAMS, FILE_PERSISTENT_ACLS};

// Keep descriptor bytes opaque. In particular, no Debug impl/logs expose SIDs.
#[derive(Eq, PartialEq)]
pub struct Access {
    length: u32,
    descriptor: Vec<usize>,
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "file has Windows access metadata that checked editing cannot preserve",
    )
}

pub fn inspect(file: &File) -> io::Result<Access> {
    let handle = file.as_raw_handle();
    let attributes = file.metadata()?.file_attributes();
    // Even equal ACLs don't imply equal EFS keys or reparse/EA policies.
    if attributes
        & (FILE_ATTRIBUTE_ENCRYPTED
            | FILE_ATTRIBUTE_REPARSE_POINT
            | FILE_ATTRIBUTE_EA
            | FILE_ATTRIBUTE_READONLY)
        != 0
    {
        return Err(unsupported());
    }
    let mut flags = 0;
    // SAFETY: the handle stays open; only the flags output is requested.
    if unsafe {
        GetVolumeInformationByHandleW(
            handle,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut flags,
            ptr::null_mut(),
            0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if flags & FILE_PERSISTENT_ACLS == 0 {
        return Err(unsupported());
    }
    if flags & FILE_NAMED_STREAMS != 0 {
        only_unnamed_stream(handle)?;
    }

    // LABEL, ATTRIBUTE and SCOPE select the access-affecting file SACL entries
    // available with READ_CONTROL. Ordinary audit entries require a separate
    // security privilege: this is an access check, not an audit-policy backup.
    const INFO: u32 = OWNER_SECURITY_INFORMATION
        | GROUP_SECURITY_INFORMATION
        | DACL_SECURITY_INFORMATION
        | LABEL_SECURITY_INFORMATION
        | ATTRIBUTE_SECURITY_INFORMATION
        | SCOPE_SECURITY_INFORMATION;
    let mut length = 0;
    // SAFETY: a null buffer with zero bytes is the documented sizing call.
    let probe = unsafe { GetKernelObjectSecurity(handle, INFO, ptr::null_mut(), 0, &mut length) };
    if probe != 0 {
        return Err(unsupported());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
        return Err(error);
    }
    let n = length as usize;
    // The two ACLs have 16-bit lengths. Refuse anomalous sizes rather than
    // allocating unbounded memory based on a filesystem response.
    if !(size_of::<SECURITY_DESCRIPTOR_RELATIVE>()..=256 * 1024).contains(&n) {
        return Err(unsupported());
    }
    let mut descriptor = vec![0usize; n.div_ceil(size_of::<usize>())];
    let mut actual = 0;
    // SAFETY: GetKernelObjectSecurity writes a self-relative descriptor into
    // at most length bytes in this pointer-aligned allocation.
    if unsafe {
        GetKernelObjectSecurity(
            handle,
            INFO,
            descriptor.as_mut_ptr().cast(),
            length,
            &mut actual,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if length != actual {
        return Err(unsupported());
    }
    // SAFETY: the successful OS result is at least a header long; its offset
    // fields are integers, not dereferenced pointers.
    let header = unsafe { &*descriptor.as_ptr().cast::<SECURITY_DESCRIPTOR_RELATIVE>() };
    if header.Control & SE_SELF_RELATIVE == 0
        || header.Control & SE_DACL_PRESENT == 0
        || [header.Owner, header.Group, header.Dacl].contains(&0)
    {
        return Err(unsupported());
    }
    // Compare the entire returned representation including flags, ACE ordering
    // and explicit/inherited distinctions; a harmless difference may refuse.
    Ok(Access { length, descriptor })
}

fn only_unnamed_stream(handle: HANDLE) -> io::Result<()> {
    // FILE_STREAM_INFO with fixed room for only the default name. Refuse extra
    // streams (which can carry a zone label) without reading their contents.
    #[repr(C)]
    #[derive(Default)]
    struct OneStream {
        next: u32,
        name_bytes: u32,
        size: i64,
        allocated: i64,
        name: [u16; 8],
    }
    let mut stream = OneStream::default();
    // SAFETY: correctly aligned C layout, writable for the specified size.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStreamInfo,
            ptr::from_mut(&mut stream).cast(),
            size_of::<OneStream>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if stream.next != 0
        || !(stream.name_bytes == 0
            || stream.name_bytes == 14
                && stream.name[..7]
                    .iter()
                    .copied()
                    .eq("::$DATA".encode_utf16()))
    {
        return Err(unsupported());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;

    #[test]
    fn hashline_compares_explicit_acl_with_fresh_sibling() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("original.txt");
        let original = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        let staged = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_DELETE)
            .open(dir.path().join("stage.txt"))?;
        let initial = inspect(&staged)?;
        assert!(inspect(&original)? == initial);

        // Convert only this disposable file's inherited permissions to explicit
        // ones; do not add trustees or change anyone's current access rights.
        let icacls =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\icacls.exe");
        let result = Command::new(icacls)
            .arg(&path)
            .arg("/inheritance:d")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        assert!(result.success(), "failed to prepare explicit-ACL fixture");
        assert!(inspect(&original)? != initial);
        assert!(inspect(&staged)? == initial);
        Ok(())
    }

    #[test]
    fn hashline_refuses_named_stream_without_reading_it() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("document.txt");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        inspect(&file)?;
        std::fs::write(dir.path().join("document.txt:oms_fixture"), b"fixture")?;
        assert!(inspect(&file).is_err());
        Ok(())
    }
}
