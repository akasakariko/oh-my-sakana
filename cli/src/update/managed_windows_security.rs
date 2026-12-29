//! Windows-only admission for a newly enrolled (never legacy) private directory.
//! No path-based ACL reads: query the security descriptor of the pinned handle.
use super::{check, invalid, File, Handle};
use std::{
    ffi::c_void,
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
};

const TOKEN_QUERY: u32 = 8;
const SID_USER: u32 = 1;
const NO_TOKEN: i32 = 1008;
const BUFFER_SMALL: i32 = 122;
const OWNER_DACL: u32 = 5;
const FILE_ALL_ACCESS: u32 = 0x001f01ff;
#[repr(C)]
struct Attributes {
    size: u32,
    sd: *mut c_void,
    inherit: i32,
}
#[repr(C)]
struct AclSize {
    count: u32,
    used: u32,
    free: u32,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentThread() -> Handle;
    fn LocalFree(p: *mut c_void) -> *mut c_void;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        sharing: u32,
        attrs: *const Attributes,
        how: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
}
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn OpenThreadToken(thread: Handle, access: u32, as_self: i32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        info: *mut c_void,
        len: u32,
        used: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *const c_void, s: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        s: *const u16,
        revision: u32,
        sd: *mut *mut c_void,
        sz: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        h: Handle,
        type_: i32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        acl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        sd: *mut *mut c_void,
    ) -> u32;
    fn GetSecurityDescriptorControl(
        sd: *const c_void,
        control: *mut u16,
        revision: *mut u32,
    ) -> i32;
    fn GetAclInformation(acl: *const c_void, info: *mut c_void, len: u32, class: i32) -> i32;
    fn GetAce(acl: *const c_void, i: u32, ace: *mut *mut c_void) -> i32;
    fn IsValidAcl(acl: *const c_void) -> i32;
    fn IsValidSid(sid: *const c_void) -> i32;
    fn EqualSid(a: *const c_void, b: *const c_void) -> i32;
    fn IsWellKnownSid(sid: *const c_void, kind: i32) -> i32;
    fn GetLengthSid(sid: *const c_void) -> u32;
}
struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
struct TokenSid(Vec<usize>);
impl TokenSid {
    fn current() -> io::Result<Self> {
        // This CLI authenticates the process owner, not a server impersonating
        // a caller. Refuse rather than silently choose the process identity.
        let mut thread = ptr::null_mut();
        if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut thread) } != 0 {
            drop(unsafe { OwnedHandle::from_raw_handle(thread) });
            return Err(invalid("impersonating Windows updater thread"));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(NO_TOKEN) {
            return Err(err);
        }
        let mut raw = ptr::null_mut();
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) })?;
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut used = 0;
        let rc = unsafe {
            GetTokenInformation(
                handle.as_raw_handle(),
                SID_USER,
                ptr::null_mut(),
                0,
                &mut used,
            )
        };
        let err = io::Error::last_os_error();
        if rc != 0
            || err.raw_os_error() != Some(BUFFER_SMALL)
            || used < size_of::<usize>() as u32
            || used > 65536
        {
            return Err(invalid("could not size Windows token user"));
        }
        let mut buf = vec![0usize; (used as usize).div_ceil(size_of::<usize>())];
        let n = used;
        check(unsafe {
            GetTokenInformation(
                handle.as_raw_handle(),
                SID_USER,
                buf.as_mut_ptr().cast(),
                n,
                &mut used,
            )
        })?;
        let t = Self(buf);
        if t.sid().is_null() || unsafe { IsValidSid(t.sid()) } == 0 {
            return Err(invalid("invalid token owner SID"));
        }
        Ok(t)
    }
    fn sid(&self) -> *const c_void {
        self.0[0] as *const c_void
    }
    fn string(&self) -> io::Result<String> {
        let mut s = ptr::null_mut();
        check(unsafe { ConvertSidToStringSidW(self.sid(), &mut s) })?;
        let _owned = Local(s.cast());
        // A successful API call returns a LocalAlloc'd, NUL-terminated SID.
        let mut n = 0;
        while n < 256 && unsafe { *s.add(n) } != 0 {
            n += 1;
        }
        if n == 256 {
            return Err(invalid("oversized Windows SID string"));
        }
        String::from_utf16(unsafe { std::slice::from_raw_parts(s, n) })
            .map_err(|_| invalid("invalid SID string"))
    }
}
fn with_attributes<T>(
    directory: bool,
    create: impl FnOnce(&Attributes) -> io::Result<T>,
) -> io::Result<T> {
    let owner = TokenSid::current()?.string()?;
    let flags = if directory { "OICI" } else { "" };
    let spec = format!("O:{owner}D:P(A;{flags};FA;;;{owner})(A;{flags};FA;;;SY)");
    let wide: Vec<_> = spec.encode_utf16().chain(Some(0)).collect();
    let mut sd = ptr::null_mut();
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            1,
            &mut sd,
            ptr::null_mut(),
        )
    })?;
    let _owned = Local(sd);
    let attr = Attributes {
        size: size_of::<Attributes>() as u32,
        sd,
        inherit: 0,
    };
    create(&attr)
}
pub(super) fn create_dir(
    parent: &File,
    name: &std::ffi::OsStr,
    disposable: bool,
) -> io::Result<File> {
    with_attributes(true, |attr| {
        super::create_private_directory(parent, name, attr.sd, disposable)
    })
}
pub(super) fn create_file(path: &Path, access: u32) -> io::Result<File> {
    // CREATE_NEW only. Explicit owner also on an elevated process whose
    // default owner may otherwise be the Administrators group.
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    with_attributes(false, |attr| {
        let name = wide.as_ptr();
        let h = unsafe {
            CreateFileW(
                name,
                access,
                0,
                attr,
                1,
                super::NO_FOLLOW | 0x80,
                ptr::null_mut(),
            )
        };
        if h as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(h) })
    })
}
pub(super) fn validate(file: &File, directory: bool) -> io::Result<()> {
    admission(file, directory, false)
}
pub(super) fn trusted_parent(file: &File) -> io::Result<()> {
    admission(file, true, true)
}
fn admission(file: &File, directory: bool, parent: bool) -> io::Result<()> {
    let caller = TokenSid::current()?;
    let (mut owner, mut acl, mut sd) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    let rc = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            1,
            OWNER_DACL,
            &mut owner,
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let _owned = Local(sd);
    if owner.is_null()
        || acl.is_null()
        || (unsafe { EqualSid(owner, caller.sid()) } == 0
            && !(parent
                && (unsafe { IsWellKnownSid(owner, 22) } != 0
                    || unsafe { IsWellKnownSid(owner, 26) } != 0)))
        || unsafe { IsValidAcl(acl) } == 0
    {
        return Err(invalid("managed object has an unexpected owner or DACL"));
    }
    let (mut control, mut revision) = (0, 0);
    check(unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) })?;
    if directory && !parent && control & 0x1000 == 0 {
        return Err(invalid("managed directory inherits its DACL"));
    }
    let mut info = AclSize {
        count: 0,
        used: 0,
        free: 0,
    };
    check(unsafe {
        GetAclInformation(
            acl,
            (&mut info as *mut AclSize).cast(),
            size_of::<AclSize>() as u32,
            2,
        )
    })?;
    if info.count == 0 || info.count > 32 {
        return Err(invalid("unexpected private managed ACL"));
    }
    let mut owner_rights = false;
    for i in 0..info.count {
        let mut raw = ptr::null_mut();
        check(unsafe { GetAce(acl, i, &mut raw) })?;
        let p = raw.cast::<u8>();
        // ACCESS_ALLOWED_ACE header (4 bytes), mask (4), SID (8+4*N).
        // IsValidAcl checked the ACE extents. Reject unfamiliar ACEs.
        let length = unsafe { ptr::read_unaligned(p.add(2).cast::<u16>()) } as usize;
        if parent && unsafe { *p } == 1 {
            continue;
        } // a deny ACE never grants mutation
        if length < 16 || unsafe { *p } != 0 {
            return Err(invalid("unexpected managed ACE type"));
        }
        let flags = unsafe { *p.add(1) };
        let mask = unsafe { ptr::read_unaligned(p.add(4).cast::<u32>()) };
        let sid = unsafe { p.add(8).cast::<c_void>() };
        let count = unsafe { *p.add(9) } as usize;
        if 16 + 4 * count > length
            || unsafe { IsValidSid(sid) } == 0
            || unsafe { GetLengthSid(sid) } as usize > length - 8
        {
            return Err(invalid("invalid managed ACE SID"));
        }
        let ours = unsafe { EqualSid(caller.sid(), sid) } != 0;
        if parent {
            // Only effective allow ACEs matter for modifying this directory.
            // Fresh children use a separately supplied protected DACL.
            const MUTATE: u32 = 0x500d0156; // GENERIC_ALL/WRITE, WRITE_OWNER/DAC, DELETE, WRITE_ATTRIBUTES, DELETE_CHILD, WRITE_EA, ADD_SUBDIR/FILE
            if flags & 8 == 0
                && mask & MUTATE != 0
                && !ours
                && unsafe { IsWellKnownSid(sid, 22) } == 0
                && unsafe { IsWellKnownSid(sid, 26) } == 0
            {
                return Err(invalid("shared writable OMS installation parent"));
            }
            continue;
        }
        if !ours && unsafe { IsWellKnownSid(sid, 22) } == 0 {
            return Err(invalid("unexpected principal on managed object"));
        }
        if ours
            && flags & 8 == 0
            && mask & FILE_ALL_ACCESS == FILE_ALL_ACCESS
            && (!directory || (flags & 3 == 3 && flags & 4 == 0))
        {
            owner_rights = true;
        }
    }
    if !parent && !owner_rights {
        return Err(invalid("managed owner has no full inheritable access"));
    }
    Ok(())
}
