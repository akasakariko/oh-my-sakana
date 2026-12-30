//! Compare effective file access metadata by handle. Never log an ACL, security
//! descriptor or label. Unsupported evidence is a refusal, not an empty ACL.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::inspect;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::diagnostic_mode_only;
#[cfg(target_os = "macos")]
pub use macos::inspect;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::inspect;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn inspect(_: &std::fs::File) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "cannot verify edit target access on this platform",
    ))
}

// A requested create mode (even 0600) is not evidence that the filesystem
// honored it. On Windows the checked stage instead holds a deny-read/write
// sharing handle from exclusive creation through cleanup or publication.
#[cfg(unix)]
pub fn require_private_stage(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if file.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "checked edit cannot keep its staged file private",
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn hashline_requires_actual_private_stage_mode() {
        let file = tempfile::tempfile().unwrap();
        for (mode, private) in [
            (0o600, true),
            (0o644, false),
            (0o620, false),
            (0o601, false),
            (0o600, true),
        ] {
            file.set_permissions(std::fs::Permissions::from_mode(mode))
                .unwrap();
            assert_eq!(require_private_stage(&file).is_ok(), private);
        }
    }
}
