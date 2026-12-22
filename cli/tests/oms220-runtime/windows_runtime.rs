//! Windows managed-runtime capability prototype. No dispatch registration,
//! startup/install/routing changes, or transaction visibility marker.
//! The executor stays within the documented cooperating local-NTFS model.
#![allow(dead_code)]

#[path = "windows_transaction.rs"]
pub mod transaction;
use transaction::Channel;

// Only for already-existing pinned directories outside the private namespace:
// explicit list/traverse/query rights and FILE_ADD_SUBDIRECTORY (0x4).
// In this context the latter permits unrelated sibling directory insertion,
// not DELETE/DELETE_CHILD/attribute, owner or DACL mutation of a known child.
// FILE_ADD_FILE, generic write, and unknown rights remain unsupported.
const ANCILLARY_ANCESTOR_RIGHTS: u32 =
    0x1 | 0x4 | 0x8 | 0x20 | 0x80 | 0x20000 | 0x100000 | 0x8000_0000 | 0x2000_0000;
const INHERIT_ONLY: u8 = 8;
const ALLOW: u8 = 0;
const DENY: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Scope {
    Ancestor,
    Private,
}

fn admitted_ace(ty: u8, flags: u8, mask: u32, trusted: bool, scope: Scope) -> bool {
    // Unknown ACE forms are conservatively unsupported. A deny never grants
    // authority. An inherit-only ACE does not apply here; check each child.
    if !matches!(ty, ALLOW | DENY) {
        return false;
    }
    if ty == DENY || flags & INHERIT_ONLY != 0 || trusted {
        return true;
    }
    match scope {
        Scope::Ancestor => mask & !ANCILLARY_ANCESTOR_RIGHTS == 0,
        Scope::Private => mask == 0,
    }
}

fn normal_component(c: &str) -> bool {
    if c.is_empty()
        || c.ends_with([' ', '.'])
        || c.bytes()
            .any(|b| !b.is_ascii_alphanumeric() && !b" _-.".contains(&b))
    {
        return false;
    }
    let stem = c
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !(matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].into_iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
        }))
}

fn drive_parts(p: &str) -> Option<(&str, Vec<&str>)> {
    if !p.is_ascii() || p.len() >= 230 {
        return None;
    }
    let b = p.as_bytes();
    if b.len() < 4 || !b[0].is_ascii_alphabetic() || &b[1..3] != b":\\" {
        return None;
    }
    let parts = p[3..].split('\\').collect::<Vec<_>>();
    parts
        .iter()
        .all(|c| normal_component(c))
        .then_some((&p[..3], parts))
}

fn volume_root_id(s: &str) -> Option<&str> {
    let id = s.strip_prefix(r"\\?\Volume{")?.strip_suffix("}\\")?;
    if id.len() != 36 {
        return None;
    }
    id.bytes()
        .enumerate()
        .all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
        .then_some(id)
}

fn namespace_key(guid: &str, file_id: &[u8; 24]) -> String {
    let mut out = format!("win64-{}-", guid.to_ascii_lowercase());
    for byte in file_id {
        use std::fmt::Write;
        write!(out, "{byte:02x}").unwrap();
    }
    out
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Enrollment {
    AlreadyCurrentNoWrite,
    DistinctNightly,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum EnrollmentError {
    WrongChannels,
    SameStampChannelMismatch,
    EmptyOrMismatchedStamp,
}

/// Phase zero, before paths, allocator or download. Stamps and their actual
/// channel have already been validated by existing release/build metadata.
pub fn first_enrollment(
    legacy_stamp: &str,
    legacy_validated: Channel,
    candidate_stamp: &str,
    candidate_validated: Channel,
    desired: Channel,
) -> Result<Enrollment, EnrollmentError> {
    if legacy_stamp.is_empty() || candidate_stamp.is_empty() {
        return Err(EnrollmentError::EmptyOrMismatchedStamp);
    }
    if legacy_stamp == candidate_stamp {
        return if legacy_validated == candidate_validated
            && candidate_validated == desired
            && desired == Channel::Stable
        {
            Ok(Enrollment::AlreadyCurrentNoWrite)
        } else {
            Err(EnrollmentError::SameStampChannelMismatch)
        };
    }
    if legacy_validated == Channel::Stable
        && candidate_validated == Channel::Nightly
        && desired == Channel::Nightly
    {
        Ok(Enrollment::DistinctNightly)
    } else {
        Err(EnrollmentError::WrongChannels)
    }
}

/// Classifies the recorded first-enrollment transition only after physical
/// identity checks. Active cannot be inferred from namespace existence.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum FirstObserved {
    LegacyStillActive,
    CandidateActive,
    RefuseUnknown,
}

pub fn observed_first<'a, I: Eq>(live: &'a I, legacy: &'a I, prepared: &'a I) -> FirstObserved {
    if legacy == prepared {
        FirstObserved::RefuseUnknown
    } else if live == legacy {
        FirstObserved::LegacyStillActive
    } else if live == prepared {
        FirstObserved::CandidateActive
    } else {
        FirstObserved::RefuseUnknown
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub mod amd64 {
    use super::*;
    use std::{
        ffi::c_void,
        fs::{File, OpenOptions},
        io::{self, Read, Seek, SeekFrom, Write},
        os::windows::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::{Path, PathBuf},
    };
    use transaction::amd64::{self as leaf, Exclusive, ObjectId, Refusal, SharedLive};

    type Ptr = *mut c_void;
    const ATTR_ONLY: u32 = 0x80;
    const READ_CONTROL: u32 = 0x20000;
    const SHARE_WITHOUT_DELETE: u32 = 3;
    const BACKUP: u32 = 0x0200_0000;
    const NO_REPARSE: u32 = 0x0020_0000;
    const REPARSE_ATTR: u32 = 0x400;
    const LOCAL_FIXED: u32 = 3;
    const ADMINISTRATORS: &str = "S-1-5-32-544";
    const SYSTEM: &str = "S-1-5-18";

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Ptr;
        fn GetCurrentThread() -> Ptr;
        fn IsWow64Process2(
            process: Ptr,
            process_machine: *mut u16,
            native_machine: *mut u16,
        ) -> i32;
        fn LocalFree(address: Ptr) -> Ptr;
        fn GetDriveTypeW(path: *const u16) -> u32;
        fn GetVolumeNameForVolumeMountPointW(mount: *const u16, name: *mut u16, units: u32) -> i32;
        fn GetVolumeInformationByHandleW(
            handle: Ptr,
            name: *mut u16,
            name_units: u32,
            serial: *mut u32,
            max_component: *mut u32,
            flags: *mut u32,
            fs_name: *mut u16,
            fs_units: u32,
        ) -> i32;
        fn GetFinalPathNameByHandleW(handle: Ptr, path: *mut u16, length: u32, flags: u32) -> u32;
        fn GetFileInformationByHandleEx(
            handle: Ptr,
            class: i32,
            data: *mut c_void,
            size: u32,
        ) -> i32;
        fn SetFileInformationByHandle(
            handle: Ptr,
            class: i32,
            data: *const c_void,
            size: u32,
        ) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: Ptr, access: u32, token: *mut Ptr) -> i32;
        fn OpenThreadToken(thread: Ptr, access: u32, open_as_self: i32, token: *mut Ptr) -> i32;
        fn GetTokenInformation(
            token: Ptr,
            information_class: i32,
            information: Ptr,
            bytes: u32,
            returned: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: Ptr, string: *mut *mut u16) -> i32;
        fn GetSecurityInfo(
            handle: Ptr,
            ty: i32,
            information: u32,
            owner: *mut Ptr,
            group: *mut Ptr,
            dacl: *mut Ptr,
            sacl: *mut Ptr,
            descriptor: *mut Ptr,
        ) -> u32;
        fn IsValidAcl(acl: Ptr) -> i32;
        fn GetAclInformation(acl: Ptr, buffer: Ptr, bytes: u32, information_class: i32) -> i32;
        fn GetAce(acl: Ptr, index: u32, ace: *mut Ptr) -> i32;
    }

    fn invalid(why: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, why)
    }
    fn last() -> io::Error {
        io::Error::last_os_error()
    }
    fn wchar(s: &Path) -> Vec<u16> {
        s.as_os_str().encode_wide().chain([0]).collect()
    }
    fn string(buf: &[u16]) -> io::Result<String> {
        let n = buf
            .iter()
            .position(|x| *x == 0)
            .ok_or_else(|| invalid("unterminated Win32 string"))?;
        String::from_utf16(&buf[..n]).map_err(io::Error::other)
    }

    struct Local(Ptr);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: allocation from a documented LocalFree-owned API.
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn sid_string(sid: Ptr) -> io::Result<String> {
        if sid.is_null() {
            return Err(invalid("missing owner or trustee SID"));
        }
        let mut out = std::ptr::null_mut();
        // SAFETY: validated SID from a live descriptor/token; output pointer writable.
        if unsafe { ConvertSidToStringSidW(sid, &mut out) } == 0 {
            return Err(last());
        }
        let _memory = Local(out.cast());
        if out.is_null() {
            return Err(invalid("missing converted SID"));
        }
        // Windows SID has at most 15 subauthorities; read its terminated
        // API allocation one UTF-16 unit at a time rather than guessing size.
        for n in 0..=192 {
            // SAFETY: stop at documented string NUL, bounded by max SID text length.
            if unsafe { *out.add(n) } == 0 {
                return String::from_utf16(unsafe { std::slice::from_raw_parts(out, n) })
                    .map_err(io::Error::other);
            }
        }
        Err(invalid("invalid SID string length"))
    }

    fn caller_sid() -> io::Result<String> {
        let mut process_machine = 0;
        let mut native_machine = 0;
        // SAFETY: current pseudo-handle and live output storage.
        if unsafe {
            IsWow64Process2(
                GetCurrentProcess(),
                &mut process_machine,
                &mut native_machine,
            )
        } == 0
        {
            return Err(last());
        }
        if (process_machine, native_machine) != (0, 0x8664) {
            return Err(invalid("native AMD64 required"));
        }
        let mut impersonated = std::ptr::null_mut();
        // SAFETY: token query only. Thread impersonation would make the
        // handle and filesystem access identity differ from the process SID.
        if unsafe { OpenThreadToken(GetCurrentThread(), 8, 1, &mut impersonated) } != 0 {
            drop(unsafe { OwnedHandle::from_raw_handle(impersonated) });
            return Err(invalid(
                "managed scope cannot run under thread impersonation",
            ));
        }
        let thread_error = last();
        if thread_error.raw_os_error() != Some(1008) {
            return Err(thread_error);
        }
        let mut raw = std::ptr::null_mut();
        // SAFETY: token query only, no privilege changes.
        if unsafe { OpenProcessToken(GetCurrentProcess(), 8, &mut raw) } == 0 {
            return Err(last());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut aligned = [0usize; 128];
        let mut size = 0;
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                1,
                aligned.as_mut_ptr().cast(),
                std::mem::size_of_val(&aligned) as u32,
                &mut size,
            )
        } == 0
        {
            return Err(last());
        }
        if size < 16 {
            return Err(invalid("short TOKEN_USER"));
        }
        // TOKEN_USER begins with SID_AND_ATTRIBUTES, first member the PSID.
        sid_string(unsafe { aligned.as_ptr().cast::<Ptr>().read() })
    }

    fn trusted(sid: &str, caller: &str) -> bool {
        sid == caller || sid == SYSTEM || sid == ADMINISTRATORS
    }

    fn verify_security(file: &File, scope: Scope, caller: &str) -> io::Result<()> {
        let mut owner = std::ptr::null_mut();
        let mut acl = std::ptr::null_mut();
        let mut sd = std::ptr::null_mut();
        // SAFETY: handle has READ_CONTROL, descriptor pointers live through check.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                1,
                5,
                &mut owner,
                std::ptr::null_mut(),
                &mut acl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        let _sd = Local(sd);
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let owner = sid_string(owner)?;
        if !trusted(&owner, caller) || (scope == Scope::Private && owner != caller) {
            return Err(invalid("untrusted Windows owner"));
        }
        if acl.is_null() || unsafe { IsValidAcl(acl) } == 0 {
            return Err(invalid("null or invalid DACL"));
        }
        let mut info = [0u32; 3];
        if unsafe { GetAclInformation(acl, info.as_mut_ptr().cast(), 12, 2) } == 0 {
            return Err(last());
        }
        for n in 0..info[0] {
            let mut ace = std::ptr::null_mut();
            if unsafe { GetAce(acl, n, &mut ace) } == 0 {
                return Err(last());
            }
            let ace = ace.cast::<u8>();
            // SAFETY: GetAce from valid reported ACL yields ACE_HEADER.
            let (ty, flags, size) = unsafe {
                (
                    *ace,
                    *ace.add(1),
                    ace.add(2).cast::<u16>().read_unaligned() as usize,
                )
            };
            if !matches!(ty, ALLOW | DENY) || size < 16 {
                return Err(invalid("unsupported Windows ACE"));
            }
            if ty == DENY || flags & INHERIT_ONLY != 0 {
                continue;
            }
            // ACCESS_ALLOWED_ACE mask + variable SID, validated within AceSize.
            let (mask, cnt) = unsafe {
                (
                    ace.add(4).cast::<u32>().read_unaligned(),
                    *ace.add(9) as usize,
                )
            };
            if cnt > 15 || size < 16 + 4 * cnt {
                return Err(invalid("invalid Windows ACE SID"));
            }
            let sid = sid_string(unsafe { ace.add(8) as Ptr })?;
            if !admitted_ace(ty, flags, mask, trusted(&sid, caller), scope) {
                return Err(invalid("DACL admits an untrusted trustee in owned scope"));
            }
        }
        Ok(())
    }

    fn local_guid(drive: &Path) -> io::Result<String> {
        let input = wchar(drive);
        // SAFETY: null-terminated drive with trailing slash.
        if unsafe { GetDriveTypeW(input.as_ptr()) } != LOCAL_FIXED {
            return Err(invalid("install/config must use a fixed local volume"));
        }
        let mut buf = [0u16; 64];
        if unsafe {
            GetVolumeNameForVolumeMountPointW(input.as_ptr(), buf.as_mut_ptr(), buf.len() as u32)
        } == 0
        {
            return Err(last());
        }
        let volume = string(&buf)?;
        volume_root_id(&volume).ok_or_else(|| invalid("invalid local volume GUID name"))?;
        Ok(volume)
    }

    fn actual_handle_name(file: &File, mode: u32) -> io::Result<String> {
        let mut out = [0u16; 512];
        // SAFETY: valid File handle, live and bounded UTF-16 buffer.
        let used = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                out.as_mut_ptr(),
                out.len() as u32,
                mode,
            )
        } as usize;
        if used == 0 {
            return Err(last());
        }
        if used >= out.len() {
            return Err(invalid("managed name exceeds scope"));
        }
        String::from_utf16(&out[..used]).map_err(io::Error::other)
    }

    fn file_id(file: &File) -> io::Result<[u8; 24]> {
        let mut out = [0u64; 3]; // FILE_ID_INFO alignment, serial plus opaque 128-bit file ID
        if unsafe {
            GetFileInformationByHandleEx(file.as_raw_handle(), 18, out.as_mut_ptr().cast(), 24)
        } == 0
        {
            return Err(last());
        }
        let mut result = [0u8; 24];
        for (i, n) in out.into_iter().enumerate() {
            result[i * 8..i * 8 + 8].copy_from_slice(&n.to_ne_bytes());
        }
        Ok(result)
    }

    struct OwnedDir {
        path: PathBuf,
        directory: File,
        parents: Vec<File>,
        owner: String,
        guid: String,
        id: [u8; 24],
    }

    fn pin_dir(path: &Path, scope: Scope, owner: &str, volume: &str) -> io::Result<File> {
        let f = OpenOptions::new()
            .access_mode(ATTR_ONLY | READ_CONTROL)
            .share_mode(SHARE_WITHOUT_DELETE)
            .custom_flags(BACKUP | NO_REPARSE)
            .open(path)?;
        let meta = f.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & REPARSE_ATTR != 0 {
            return Err(invalid("redirected or non-directory scope component"));
        }
        let dos = actual_handle_name(&f, 0)?;
        let expected = path.to_str().ok_or_else(|| invalid("non-DOS component"))?;
        if !dos
            .strip_prefix(r"\\?\")
            .is_some_and(|p| p.eq_ignore_ascii_case(expected))
        {
            return Err(invalid("opened scope component does not match DOS name"));
        }
        let guid = actual_handle_name(&f, 1)?;
        if !guid
            .get(..volume.len())
            .is_some_and(|name| name.eq_ignore_ascii_case(volume))
        {
            return Err(invalid("scope component changed volumes"));
        }
        verify_security(&f, scope, owner)?;
        Ok(f)
    }

    impl OwnedDir {
        fn open(path: &Path, owner: &str) -> io::Result<Self> {
            let text = path
                .to_str()
                .ok_or_else(|| invalid("invalid installation/config path"))?;
            let (drive, parts) =
                drive_parts(text).ok_or_else(|| invalid("unsupported absolute DOS path"))?;
            let mut current = PathBuf::from(drive);
            let volume = local_guid(&current)?;
            let mut parents = vec![pin_dir(&current, Scope::Ancestor, owner, &volume)?];
            let (leaf, ancestors) = parts.split_last().unwrap();
            for name in ancestors {
                current.push(name);
                parents.push(pin_dir(&current, Scope::Ancestor, owner, &volume)?);
            }
            current.push(leaf);
            let directory = pin_dir(&current, Scope::Private, owner, &volume)?;
            let mut fs_name = [0u16; 32];
            if unsafe {
                GetVolumeInformationByHandleW(
                    directory.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    fs_name.as_mut_ptr(),
                    fs_name.len() as u32,
                )
            } == 0
            {
                return Err(last());
            }
            if string(&fs_name)? != "NTFS" {
                return Err(invalid("managed Windows scope requires NTFS"));
            }
            let id = file_id(&directory)?;
            let guid = volume_root_id(&volume).unwrap().to_owned();
            Ok(Self {
                path: current,
                directory,
                parents,
                owner: owner.to_owned(),
                guid,
                id,
            })
        }

        fn child_existing(&self, name: &str) -> io::Result<Self> {
            if !normal_component(name) {
                return Err(invalid("invalid managed child name"));
            }
            // Rewalk using new independent handles while prior chain remains held.
            Self::open(&self.path.join(name), &self.owner)
        }

        fn revalidate(&self) -> io::Result<()> {
            // Reacquire existing components by the same checked spelling while
            // the original no-share-delete handles still pin the known path.
            let observed = Self::open(&self.path, &self.owner)?;
            if observed.guid != self.guid
                || observed.id != self.id
                || observed.parents.len() != self.parents.len()
            {
                return Err(invalid("owned directory path binding changed"));
            }
            for (current, pinned) in observed.parents.iter().zip(&self.parents) {
                if file_id(current)? != file_id(pinned)? {
                    return Err(invalid("owned directory ancestry changed"));
                }
            }
            Ok(())
        }

        fn fresh_receipt(&self, basename: &str, bytes: &[u8]) -> io::Result<File> {
            self.fresh_receipt_with(basename, bytes, |file, record| file.write_all(record))
        }

        fn fresh_receipt_with(
            &self,
            basename: &str,
            bytes: &[u8],
            write_record: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
        ) -> io::Result<File> {
            if !normal_component(basename) {
                return Err(invalid("invalid pending receipt name"));
            }
            self.revalidate()?;
            // Default inherited DACL; inspect before writing. CREATE_NEW
            // proves exactly which handle may be removed on normal failure.
            // Requested DELETE is not a privilege change or delete fallback.
            let path = self.path.join(basename);
            let mut f = OpenOptions::new()
                .access_mode(0xC000_0000 | READ_CONTROL | 0x10000)
                .share_mode(SHARE_WITHOUT_DELETE)
                .custom_flags(NO_REPARSE)
                .create_new(true)
                .write(true)
                .open(&path)?;
            let prepared: io::Result<()> = (|| {
                verify_regular_private(&f, &self.owner)?;
                write_record(&mut f, bytes)?;
                f.sync_all()?;
                f.seek(SeekFrom::Start(0))?;
                let mut read = Vec::new();
                (&f).take((transaction::RECEIPT_LIMIT + 1) as u64)
                    .read_to_end(&mut read)?;
                if read != bytes {
                    return Err(invalid("pending receipt failed read-back"));
                }
                Ok(())
            })();
            if let Err(error) = prepared {
                let dispose = discard_new_receipt(&f);
                drop(f);
                if let Err(cleanup) = dispose {
                    return Err(inactive_recovery(error, cleanup));
                }
                match std::fs::symlink_metadata(&path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(error),
                    Err(e) => return Err(inactive_recovery(error, e)),
                    Ok(_) => {
                        return Err(inactive_recovery(
                            error,
                            invalid("pending name still occupied after handle cleanup"),
                        ));
                    }
                }
            }
            Ok(f)
        }
    }

    fn discard_new_receipt(file: &File) -> io::Result<()> {
        // Win32 FILE_DISPOSITION_INFO uses a one-byte BOOLEAN. Class 4 marks
        // only the exactly opened CREATE_NEW handle for deletion on closure.
        // No POSIX flag, attribute change, or removal by path.
        let delete_file: u8 = 1;
        // SAFETY: live handle opened with DELETE; matching documented buffer.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                4,
                std::ptr::from_ref(&delete_file).cast(),
                1,
            )
        } == 0
        {
            return Err(last());
        }
        Ok(())
    }

    fn inactive_recovery(original: io::Error, cleanup: io::Error) -> io::Error {
        io::Error::other(format!(
            "inactive receipt preparation failed ({original}); cleanup could not be verified ({cleanup}).              No channel was activated. Reconcile before retry, or use a new verified generation."
        ))
    }

    fn verify_regular_private(f: &File, owner: &str) -> io::Result<()> {
        let meta = f.metadata()?;
        if !meta.is_file() || meta.file_attributes() & REPARSE_ATTR != 0 {
            return Err(invalid("managed regular file or receipt redirected"));
        }
        verify_security(f, Scope::Private, owner)
    }

    /// Acquire only existing config and installation directories for now:
    /// absence/refusal is not permission to create or choose a fallback target.
    pub struct OwnedInstall {
        install: OwnedDir,
        config_home: OwnedDir,
        namespace_root: OwnedDir,
        config: OwnedDir,
        key: String,
    }

    impl OwnedInstall {
        /// Pure namespace discovery in an already-owned install scope.
        /// Does not create config, gates, or preparation state.
        pub fn inspect_install_key(install_root: &Path) -> io::Result<String> {
            let owner = caller_sid()?;
            let install = OwnedDir::open(install_root, &owner)?;
            Ok(namespace_key(&install.guid, &install.id))
        }

        pub fn acquire(install_root: &Path, configured_home: &Path) -> io::Result<Self> {
            let who = caller_sid()?;
            let install = OwnedDir::open(install_root, &who)?;
            let cfg = OwnedDir::open(configured_home, &who)?;
            if install.id == cfg.id && install.guid.eq_ignore_ascii_case(&cfg.guid) {
                return Err(invalid("install and configs are not independent scopes"));
            }
            let key = namespace_key(&install.guid, &install.id);
            let namespace_root = cfg.child_existing(transaction::CONFIG_NAMESPACE)?;
            let config = namespace_root.child_existing(&key)?;
            Ok(Self {
                install,
                config_home: cfg,
                namespace_root,
                config,
                key,
            })
        }

        pub fn install_key(&self) -> &str {
            &self.key
        }

        pub fn read_gate(&self) -> Result<SharedLive<'_>, Refusal> {
            self.check_existing_gates()?;
            let guard = SharedLive::for_pinned_root(&self.install.directory)?;
            self.revalidate_scopes()
                .map_err(|e| Refusal::Preflight("read owned scopes under live gate", e))?;
            Ok(guard)
        }

        fn revalidate_scopes(&self) -> io::Result<()> {
            // The configured HOME and namespace are private authority roots,
            // not just externally pinned ancestors of the installation key.
            self.install.revalidate()?;
            self.config_home.revalidate()?;
            self.namespace_root.revalidate()?;
            self.config.revalidate()?;
            Ok(())
        }

        fn check_existing_gates(&self) -> Result<(), Refusal> {
            self.revalidate_scopes()
                .map_err(|e| Refusal::Preflight("check owned scopes before gate", e))?;
            // Inspect both existing sidecar objects in pinned scope before
            // leaf acquires the actual share-mode writer/live handle(s).
            for name in ["oms.exe.lock", "oms.exe.live"] {
                let f = OpenOptions::new()
                    .access_mode(ATTR_ONLY | READ_CONTROL)
                    .share_mode(7)
                    .custom_flags(NO_REPARSE)
                    .open(self.install.path.join(name))
                    .map_err(|e| Refusal::Preflight("inspect existing managed gate", e))?;
                verify_regular_private(&f, &self.install.owner)
                    .map_err(|e| Refusal::Preflight("verify managed gate ownership", e))?;
            }
            Ok(())
        }

        pub fn write_gate(&self) -> Result<PreparedWriter<'_>, Refusal> {
            self.check_existing_gates()?;
            let gate = Exclusive::for_pinned_root(&self.install.directory)?;
            self.revalidate_scopes()
                .map_err(|e| Refusal::Preflight("write owned scopes under exclusive gate", e))?;
            Ok(PreparedWriter {
                scope: self,
                _gate: gate,
            })
        }
    }

    /// Writer retains install + config capability and the real writer/live
    /// sidecar share mode while generating inactive receipt content. There
    /// is deliberately no publish operation in this first-enrollment bridge.
    pub struct PreparedWriter<'a> {
        scope: &'a OwnedInstall,
        _gate: Exclusive<'a>,
    }
    pub struct PendingReceipt {
        _pin: File,
    }

    impl PreparedWriter<'_> {
        /// stage/anchor must already be package-validated and scoped by a
        /// trusted installer broker; no external flags currently construct it.
        /// Caller supplies reviewed prior/stage stamps. Exact same tag does not
        /// write (caller should also use phase zero before any actual staging).
        pub fn prepare_first_nightly(
            &self,
            legacy_stamp: &str,
            legacy_validated_channel: Channel,
            candidate_stamp: &str,
            candidate_validated_channel: Channel,
            old_id: ObjectId,
            stage: &File,
            retained_stage_anchor: &File,
            generation: &str,
        ) -> io::Result<PendingReceipt> {
            if first_enrollment(
                legacy_stamp,
                legacy_validated_channel,
                candidate_stamp,
                candidate_validated_channel,
                Channel::Nightly,
            )
            .map_err(|_| invalid("unsupported first enrollment"))?
                != Enrollment::DistinctNightly
            {
                return Err(invalid("no writable first enrollment was approved"));
            }
            self.scope.revalidate_scopes()?;
            let installed = OpenOptions::new()
                .access_mode(ATTR_ONLY | READ_CONTROL)
                .share_mode(7)
                .custom_flags(NO_REPARSE)
                .open(self.scope.install.path.join("oms.exe"))?;
            verify_regular_private(&installed, &self.scope.install.owner)?;
            verify_regular_private(stage, &self.scope.install.owner)?;
            verify_regular_private(retained_stage_anchor, &self.scope.install.owner)?;
            let stage_native = leaf::object_id(stage)?;
            let pin_id = file_id(stage)?;
            if leaf::object_id(&installed)? != old_id
                || stage_native == old_id
                || leaf::object_id(retained_stage_anchor)? != stage_native
                || pin_id[..8] != self.scope.install.id[..8]
            {
                return Err(invalid("old or staged enrollment identity changed"));
            }
            let bytes = transaction::encode_prepared_receipt(
                generation,
                candidate_stamp,
                Channel::Nightly,
                candidate_validated_channel,
            )
            .map_err(|_| invalid("invalid prepared OMS receipt"))?;
            // Never a reserved a/b active receipt or an enrollment marker.
            // Later broker must arm under the frozen two-anchor protocol;
            // no config reader observes this file as active.
            let pending_name = format!("first-{generation}.pending");
            let file = self.scope.config.fresh_receipt(&pending_name, &bytes)?;
            Ok(PendingReceipt { _pin: file })
        }
    }
    #[cfg(test)]
    mod native_receipt_tests {
        use super::*;
        use std::{
            fs,
            time::{SystemTime, UNIX_EPOCH},
        };

        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                if let Err(error) = fs::remove_dir_all(&self.0) {
                    eprintln!("synthetic receipt fixture cleanup failed: {error}");
                    if !std::thread::panicking() {
                        panic!("synthetic fixture was not removed");
                    }
                }
            }
        }

        #[test]
        fn partial_new_receipt_discard_by_handle_then_same_name_retry() -> io::Result<()> {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("oms220-disposition-{}-{now}", std::process::id()));
            fs::create_dir(&root)?;
            let scratch = Scratch(root);
            let owned = OwnedDir::open(&scratch.0, &caller_sid()?)?;
            let old = scratch.0.join("oms.exe");
            let channel = scratch.0.join("a");
            let pending = "first-0123456789abcdef0123456789abcdef.pending";
            fs::write(&old, b"old synthetic working Stable")?;
            fs::write(
                &channel,
                b"0123456789abcdef0123456789abcdef\n0.2.30\nstable\n",
            )?;
            let old_bytes = fs::read(&old)?;
            let old_id = file_id(&File::open(&old)?)?;
            let old_channel = fs::read(&channel)?;
            let bytes = transaction::encode_prepared_receipt(
                "0123456789abcdef0123456789abcdef",
                "0.2.31-nightly.20261223.1",
                Channel::Nightly,
                Channel::Nightly,
            )
            .unwrap();

            let refused = owned
                .fresh_receipt_with(pending, &bytes, |f, blob| {
                    f.write_all(&blob[..7])?;
                    Err(io::Error::other("synthetic partial write failure"))
                })
                .unwrap_err();
            assert_eq!(refused.to_string(), "synthetic partial write failure");
            assert_eq!(
                fs::symlink_metadata(scratch.0.join(pending))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound,
                "failed handle cleanup left a pending file"
            );
            assert_eq!(file_id(&File::open(&old)?)?, old_id);
            assert_eq!(fs::read(&old)?, old_bytes);
            assert_eq!(fs::read(&channel)?, old_channel);
            let retry = owned.fresh_receipt(pending, &bytes)?;
            assert_eq!(fs::read(scratch.0.join(pending))?, bytes);
            drop(retry);
            let collision = owned
                .fresh_receipt_with(
                    pending,
                    b"must never replace pre-existing pending",
                    |_, _| panic!("CREATE_NEW should fail before invoking writer"),
                )
                .unwrap_err();
            assert_eq!(collision.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(scratch.0.join(pending))?, bytes);
            assert_eq!(file_id(&File::open(&old)?)?, old_id);
            assert_eq!(fs::read(&old)?, old_bytes);
            assert_eq!(fs::read(&channel)?, old_channel);
            println!(
                "PASS exact new handle cleanup removed synthetic partial receipt, safely retried same name, and protected existing pending/old Stable"
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_trust_and_path_ambiguity() {
        for s in [
            r"\\server\share",
            r"\\?\C:\Users\temp",
            r"C:temp",
            r"C:\foo\..\bar",
            r"C:\NUL.txt",
            r"C:\foo:bar",
            r"C:\foo\bar.",
            r"C:\foo\\bar",
        ] {
            assert!(drive_parts(s).is_none(), "{s}");
        }
        assert_eq!(
            drive_parts(r"C:\Users\owner\OMS").unwrap().1,
            ["Users", "owner", "OMS"]
        );
        assert!(volume_root_id(r"\\?\Volume{aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa}\").is_some());
    }

    #[test]
    fn external_ancestor_can_allow_sibling_directory_creation_not_existing_path_mutation() {
        assert!(admitted_ace(ALLOW, 0, 0x20, false, Scope::Ancestor));
        assert!(!admitted_ace(ALLOW, 0, 0x20, false, Scope::Private));
        assert!(admitted_ace(ALLOW, 0, 0x4, false, Scope::Ancestor));
        assert!(!admitted_ace(ALLOW, 0, 0x4, false, Scope::Private));
        assert!(!admitted_ace(ALLOW, 0, 0x2, false, Scope::Ancestor));
        for mask in [0x40, 0x10, 0x100, 0x10000, 0x40000, 0x80000, 0x4000_0000] {
            assert!(!admitted_ace(ALLOW, 0, mask, false, Scope::Ancestor));
        }
        assert!(admitted_ace(
            ALLOW,
            INHERIT_ONLY,
            0x10000,
            false,
            Scope::Ancestor
        ));
        assert!(!admitted_ace(5, INHERIT_ONLY, 0, true, Scope::Ancestor));
    }

    #[test]
    fn per_install_key_uses_mounted_volume_and_physical_directory_identity() {
        let a = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let b = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaab";
        assert_ne!(namespace_key(a, &[1; 24]), namespace_key(b, &[1; 24]));
        assert_ne!(namespace_key(a, &[1; 24]), namespace_key(a, &[2; 24]));
        assert_eq!(
            namespace_key(a, &[1; 24]),
            namespace_key(&a.to_ascii_uppercase(), &[1; 24])
        );
    }

    #[test]
    fn enrollment_roles_only_follow_installed_physical_identity() {
        assert_eq!(
            first_enrollment(
                "0.2.30",
                Channel::Stable,
                "0.2.30",
                Channel::Stable,
                Channel::Stable
            ),
            Ok(Enrollment::AlreadyCurrentNoWrite)
        );
        assert_eq!(
            first_enrollment(
                "0.2.30",
                Channel::Stable,
                "0.2.30",
                Channel::Nightly,
                Channel::Nightly
            ),
            Err(EnrollmentError::SameStampChannelMismatch)
        );
        assert_eq!(
            first_enrollment(
                "0.2.30",
                Channel::Stable,
                "0.2.31-nightly.20261223.1",
                Channel::Nightly,
                Channel::Nightly
            ),
            Ok(Enrollment::DistinctNightly)
        );
        assert_eq!(observed_first(&1, &1, &2), FirstObserved::LegacyStillActive);
        assert_eq!(observed_first(&2, &1, &2), FirstObserved::CandidateActive);
        assert_eq!(observed_first(&3, &1, &2), FirstObserved::RefuseUnknown);
        assert_eq!(observed_first(&1, &1, &1), FirstObserved::RefuseUnknown);
    }
}
