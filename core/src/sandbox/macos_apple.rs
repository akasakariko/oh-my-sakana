//! Prove the exact installed Apple libclang signer before confinement launch.
//! The hardened loader's library validation alone also allows same-Team code;
//! this backend specifically admits CLT/Xcode's Apple-signed compiler.
//! The normal OMS host performs a local supported Security code check on a
//! held, root-controlled file. No code is loaded here. An explicit Security
//! policy forbids network access; no raw signing/path/error is emitted.
use anyhow::{ensure, Result};
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::ptr;

type Ref = *const c_void;

// Apple SecStaticCode.h and CSCommon.h. Omitting AllowNetworkAccess alone
// does not guarantee that a non-platform caller operates offline.
const CHECK_ALL_ARCHITECTURES: u32 = 1 << 0;
const STRICT_VALIDATE: u32 = 1 << 4;
const RESTRICT_SYMLINKS: u32 = 1 << 7;
const SINGLE_THREADED: u32 = 1 << 12;
const NO_NETWORK_ACCESS: u32 = 1 << 29;
const LOCAL_STRICT: u32 = CHECK_ALL_ARCHITECTURES
    | STRICT_VALIDATE
    | RESTRICT_SYMLINKS
    | SINGLE_THREADED
    | NO_NETWORK_ACCESS;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: Ref,
        bytes: *const u8,
        len: isize,
        directory: u8,
    ) -> Ref;
    fn CFStringCreateWithCString(allocator: Ref, text: *const libc::c_char, encoding: u32) -> Ref;
    fn CFRelease(object: Ref);
}
#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecStaticCodeCreateWithPath(path: Ref, flags: u32, result: *mut Ref) -> i32;
    fn SecRequirementCreateWithString(text: Ref, flags: u32, result: *mut Ref) -> i32;
    fn SecStaticCodeCheckValidity(code: Ref, flags: u32, requirement: Ref) -> i32;
}

struct OwnedRef(Ref);
impl OwnedRef {
    fn new(raw: Ref) -> Result<Self> {
        ensure!(!raw.is_null(), "Apple compiler signature check unavailable");
        Ok(Self(raw))
    }
}
impl Drop for OwnedRef {
    fn drop(&mut self) {
        // SAFETY: each successful Create returned exactly one owned CF ref.
        unsafe { CFRelease(self.0) }
    }
}

fn same(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.mode() == b.mode()
        && a.uid() == b.uid()
        && a.nlink() == b.nlink()
        && a.len() == b.len()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

pub(super) fn verify_apple(path: &Path) -> Result<()> {
    let held = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = held.metadata()?;
    ensure!(
        before.is_file()
            && before.uid() == 0
            && before.nlink() == 1
            && before.mode() & 0o6022 == 0
            && same(&before, &path.symlink_metadata()?),
        "untrusted Apple compiler image"
    );
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: fixed C string, URL from live path bytes, all create/get
    // out parameters valid. Apple requirement language distinguishes
    // "anchor apple" (Apple-signed) from "anchor apple generic".
    unsafe {
        let url = OwnedRef::new(CFURLCreateFromFileSystemRepresentation(
            ptr::null(),
            bytes.as_ptr(),
            isize::try_from(bytes.len())?,
            0,
        ))?;
        let text = OwnedRef::new(CFStringCreateWithCString(
            ptr::null(),
            c"anchor apple".as_ptr(),
            0x0800_0100,
        ))?;
        let mut code = ptr::null();
        ensure!(
            SecStaticCodeCreateWithPath(url.0, 0, &mut code) == 0,
            "Apple compiler signature unavailable"
        );
        let code = OwnedRef::new(code)?;
        let mut requirement = ptr::null();
        ensure!(
            SecRequirementCreateWithString(text.0, 0, &mut requirement) == 0,
            "Apple compiler signature unavailable"
        );
        let requirement = OwnedRef::new(requirement)?;
        // Explicitly local signer provenance, not an online revocation check.
        ensure!(
            SecStaticCodeCheckValidity(code.0, LOCAL_STRICT, requirement.0) == 0,
            "installed compiler is not verified Apple-signed code"
        );
    }
    ensure!(
        same(&before, &held.metadata()?) && same(&before, &path.symlink_metadata()?),
        "Apple compiler identity changed during signature check"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::LOCAL_STRICT;
    use std::io::Write as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    #[test]
    #[ignore = "native Apple signature policy SDK contract"]
    fn offline_signature_flags_match_installed_apple_sdk() {
        // Prove the exact flags actually passed to Security against the
        // *installed* independent Apple declarations. Only compile the fixed
        // static assertions; never execute a generated binary or invoke a
        // project-supplied command. Ordinary unprivileged CI only.
        let (bin, sdks) = [
            ("/Library/Developer/CommandLineTools/usr/bin", "/Library/Developer/CommandLineTools/SDKs"),
            ("/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin",
             "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs"),
        ].into_iter().map(|(bin, sdks)| (Path::new(bin), Path::new(sdks)))
         .find(|(bin, sdks)| bin.join("clang").is_file() && sdks.join("MacOSX.sdk").is_dir())
         .expect("fixed Apple C compiler and SDK unavailable");
        let clang = bin.join("clang").canonicalize().unwrap();
        let sdk = sdks.join("MacOSX.sdk").canonicalize().unwrap();
        assert_eq!(clang.parent(), Some(bin));
        assert_eq!(sdk.parent(), Some(sdks));
        assert!(crate::sandbox::trusted_compiler_resource(&clang));
        assert!(crate::sandbox::trusted_compiler_resource(&sdk));
        let mut child = Command::new(clang)
            .args([
                "--no-default-config",
                "-arch",
                if cfg!(target_arch = "aarch64") {
                    "arm64"
                } else {
                    "x86_64"
                },
                "-isysroot",
            ])
            .arg(sdk)
            .args(["-std=c11", "-fno-modules", "-fsyntax-only", "-x", "c"])
            .arg(format!("-DOMS_LOCAL_STRICT={LOCAL_STRICT}U"))
            .arg("-")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("fixed Apple compiler did not start");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                br#"
#include <Security/CSCommon.h>
#include <Security/SecStaticCode.h>
_Static_assert(OMS_LOCAL_STRICT == (kSecCSCheckAllArchitectures | kSecCSStrictValidate |
    kSecCSRestrictSymlinks | kSecCSSingleThreaded | kSecCSNoNetworkAccess), "flag drift");
_Static_assert((OMS_LOCAL_STRICT & kSecCSNoNetworkAccess) != 0, "network not explicitly forbidden");
_Static_assert((OMS_LOCAL_STRICT & kSecCSAllowNetworkAccess) == 0, "network access enabled");
"#,
            )
            .unwrap();
        assert!(
            child.wait().unwrap().success(),
            "local Apple signature flags diverged from installed SDK"
        );
    }
}
