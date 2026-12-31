//! Only a known, normally launched first-party executable may receive a document.
//! No project command, dynamically selected library or path can choose that executable.
use super::DiagnosticProfile;
use std::path::Path;

pub(super) fn sealed_program(profile: DiagnosticProfile) -> Option<&'static Path> {
    let name = match profile {
        DiagnosticProfile::Rust => "/opt/oms/diagnostics/rust-analyzer/2026-12-21/oms-sealed-peer",
        DiagnosticProfile::Ty => "/opt/oms/diagnostics/ty/1.5.0/oms-sealed-peer",
        DiagnosticProfile::TypeScript => "/opt/oms/diagnostics/typescript/7.1.2/oms-sealed-peer",
        DiagnosticProfile::Go => "/opt/oms/diagnostics/oms-go-diagnostics/1/oms-sealed-peer",
        DiagnosticProfile::Java => "/opt/oms/diagnostics/java/1/oms-sealed-peer",
        DiagnosticProfile::Roslyn => "/opt/oms/diagnostics/csharp/1/oms-sealed-peer",
        DiagnosticProfile::Kotlin => "/opt/oms/diagnostics/kotlin/1/oms-sealed-peer",
        DiagnosticProfile::Swift => "/opt/oms/diagnostics/swift/1/oms-sealed-peer",
        DiagnosticProfile::Mago => "/opt/oms/diagnostics/mago/1.74.0/oms-sealed-peer",
        DiagnosticProfile::Prism => "/opt/oms/diagnostics/ruby-prism/1.4.0/oms-sealed-peer",
        DiagnosticProfile::Shuck => "/opt/oms/diagnostics/shuck/0.2.13/oms-sealed-peer",
        DiagnosticProfile::C | DiagnosticProfile::Cpp | DiagnosticProfile::Capability => {
            return None
        }
        #[cfg(test)]
        DiagnosticProfile::InertFixture => return None,
    };
    Some(Path::new(name))
}

#[cfg(target_os = "macos")]
pub(super) fn trusted_program(path: &Path, metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    // Arms a normal read-only fd to the actual fixed file. No following a
    // mutable alias, no executing an upstream program, never read workspace.
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o555
    {
        return false;
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let Ok(now) = file.metadata() else {
        return false;
    };
    now.dev() == metadata.dev()
        && now.ino() == metadata.ino()
        && now.ctime() == metadata.ctime()
        && now.ctime_nsec() == metadata.ctime_nsec()
        && now.mode() == metadata.mode()
        && now.len() == metadata.len()
        && now.len() <= 512 * 1024 * 1024
        && crate::pathutils::diagnostic_mode_only(&file).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_pinned_normal_program_can_serve_each_embedded_language() {
        let expected = [
            (DiagnosticProfile::Rust, "rust-analyzer/2026-12-21"),
            (DiagnosticProfile::Ty, "ty/1.5.0"),
            (DiagnosticProfile::TypeScript, "typescript/7.1.2"),
            (DiagnosticProfile::Go, "oms-go-diagnostics/1"),
            (DiagnosticProfile::Java, "java/1"),
            (DiagnosticProfile::Roslyn, "csharp/1"),
            (DiagnosticProfile::Kotlin, "kotlin/1"),
            (DiagnosticProfile::Swift, "swift/1"),
            (DiagnosticProfile::Mago, "mago/1.74.0"),
            (DiagnosticProfile::Prism, "ruby-prism/1.4.0"),
            (DiagnosticProfile::Shuck, "shuck/0.2.13"),
        ];
        for (kind, directory) in expected {
            assert_eq!(
                kind.sealed_program().unwrap(),
                Path::new("/opt/oms/diagnostics")
                    .join(directory)
                    .join("oms-sealed-peer")
            );
        }
        for kind in [
            DiagnosticProfile::C,
            DiagnosticProfile::Cpp,
            DiagnosticProfile::Capability,
            DiagnosticProfile::InertFixture,
        ] {
            assert!(kind.sealed_program().is_none());
        }
    }
}
