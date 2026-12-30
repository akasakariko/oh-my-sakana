//! Test-only fixed-width decoding for an owned, unreaped Darwin fixture.
//! This is not a crash-report collector: never request a reason payload,
//! return a raw code/flag word, or read an associated path or description.

// XNU bsd/sys/proc_info.h: proc_exitreasonbasicinfo (packed).
// XNU bsd/sys/reason.h and dyld/include/mach-o/dyld_priv.h define the known
// namespace/code labels. Unknown and future fields remain an opaque bucket.
// https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/reason.h
// https://github.com/apple-oss-distributions/dyld/blob/main/include/mach-o/dyld_priv.h
pub(super) fn summary(bytes: &[u8; 24]) -> String {
    let namespace = u32::from_ne_bytes(bytes[..4].try_into().unwrap());
    let code = u64::from_ne_bytes(bytes[4..12].try_into().unwrap());
    let flags = u64::from_ne_bytes(bytes[12..20].try_into().unwrap());
    // The last four bytes describe payload length; deliberately ignore them.
    let class = match (namespace, code) {
        (0, _) => "none-or-invalid",
        (2, 6) => "signal-abort",
        (2, 9) => "signal-kill",
        (2, 11) => "signal-segv",
        (2, _) => "signal-other",
        (3, _) => "codesigning",
        (6, 1) => "dyld-library-missing",
        (6, 2) => "dyld-library-architecture",
        (6, 3) => "dyld-library-version",
        (6, 4) => "dyld-symbol-missing",
        (6, 5) => "dyld-signature",
        (6, 6) => "dyld-filesystem-sandbox",
        (6, 7) => "dyld-malformed-macho",
        (6, 9) => "dyld-other",
        (6, 10) => "dyld-dlsym-blocked",
        (6, _) => "dyld-unknown",
        (7, _) => "libxpc",
        (9, _) => "exec",
        (18, _) => "libsystem",
        (23, _) => "guard",
        (25, _) => "sandbox",
        (26, _) => "security",
        (30, _) => "port-space",
        (35, _) => "libignition",
        _ => "other",
    };
    format!(
        "{class}; userspace={}; abort={}; shared-region-fault={}",
        flags & 0x4 != 0,
        flags & 0x200 != 0,
        flags & 0x400 != 0
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(namespace: u32, code: u64, flags: u64, size: u32) -> [u8; 24] {
        let mut out = [0; 24];
        out[..4].copy_from_slice(&namespace.to_ne_bytes());
        out[4..12].copy_from_slice(&code.to_ne_bytes());
        out[12..20].copy_from_slice(&flags.to_ne_bytes());
        out[20..].copy_from_slice(&size.to_ne_bytes());
        out
    }

    #[test]
    fn diagnostic_exit_reason_only_fixed_namespace_code_and_flags() {
        assert_eq!(
            summary(&record(6, 6, 0x604, u32::MAX)),
            "dyld-filesystem-sandbox; userspace=true; abort=true; shared-region-fault=true"
        );
        // XNU OS_REASON_LIBIGNITION. A known namespace is sufficient; do
        // not expose unknown reason codes, raw flags or payload contents.
        assert_eq!(
            summary(&record(35, u64::MAX, 0x204, u32::MAX)),
            "libignition; userspace=true; abort=true; shared-region-fault=false"
        );
        assert_eq!(
            summary(&record(2, 6, 0, 0)),
            "signal-abort; userspace=false; abort=false; shared-region-fault=false"
        );
        assert_eq!(
            summary(&record(u32::MAX, u64::MAX, 1 << 63, 999)),
            "other; userspace=false; abort=false; shared-region-fault=false"
        );
        assert_eq!(
            summary(&record(6, 1, 0, 0)),
            summary(&record(6, 1, 0, u32::MAX))
        );
        assert_eq!(
            summary(&record(6, 888, 0, 0)),
            "dyld-unknown; userspace=false; abort=false; shared-region-fault=false"
        );
    }
}
