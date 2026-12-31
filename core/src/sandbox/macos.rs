//! macOS backend: the policy's path rules as a Seatbelt (SBPL) profile, applied by
//! `sandbox-exec`.

use std::fmt::Write;
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{collections::BTreeSet, path::PathBuf};

use tokio::process::Command;

use crate::policy::{Hidden, Policy};

/// `program` under `sandbox-exec`, confined to `policy`. The profile holds
/// wherever the command starts, so `_cwd` is unused.
pub fn confine(
    policy: &Policy,
    home: Option<&Path>,
    _cwd: &Path,
    program: &str,
) -> anyhow::Result<Command> {
    let home = super::confined_credential_home(home)?;
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p").arg(profile(policy, Some(home))).arg(program);
    Ok(cmd)
}

#[cfg(target_os = "macos")]
#[path = "macos_sealed.rs"]
mod sealed;
#[cfg(target_os = "macos")]
pub use sealed::SealedLaunch;

#[cfg(target_os = "macos")]
pub(super) fn audit_sealed_image(path: &Path, embedded: bool) -> anyhow::Result<()> {
    sealed::audit_sealed_image(path, embedded)
}

/// Only the Darwin close-by-default launcher can consume this plan. It
/// cannot accidentally be spawned through the interactive MCP transport.
#[cfg(target_os = "macos")]
pub struct DiagnosticCommand {
    pub(crate) profile: String,
    pub(crate) program: std::path::PathBuf,
    pub(crate) cwd: std::path::PathBuf,
    pub(crate) sdk: Option<PathBuf>,
    pub(crate) env: &'static [(&'static str, &'static str)],
    pub(crate) sealed: Option<SealedLaunch>,
}

/// The interactive shell intentionally can read most system files and contact
/// credential helpers. Never use that profile for an automatically started LSP.
#[cfg(target_os = "macos")]
pub(super) fn diagnostic_command(
    root: &Path,
    program: &Path,
    secrets: &[std::path::PathBuf],
    assets: super::DiagnosticAssets<'_>,
    audit: &super::PlanAudit<'_>,
) -> anyhow::Result<DiagnosticCommand> {
    // Only the pre-existing inert descriptor fixture retains sandbox-exec;
    // real adapters must use the fixed trusted post-loader seal.
    #[cfg(test)]
    if assets.profile == super::DiagnosticProfile::InertFixture {
        let sdk = installed_sdk(root, program, secrets, audit)?;
        audit.record(Path::new("/usr/bin/sandbox-exec"))?;
        return Ok(DiagnosticCommand {
            profile: diagnostic_profile_for(root, program, secrets, sdk.as_deref(), assets, audit)?,
            program: program.to_owned(),
            cwd: PathBuf::from("/"),
            env: assets.env,
            sdk,
            sealed: None,
        });
    }
    sealed::command(root, program, secrets, assets, audit)
}

/// Recognize the Apple-installed layout relative to the explicitly selected
/// clangd, not the active Xcode selection, PATH or caller's SDKROOT.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sdk_directory(program: &Path) -> Option<PathBuf> {
    if !program.ends_with("usr/bin/clangd") || !program.is_absolute() {
        return None;
    }
    let installation = program.parent()?.parent()?.parent()?;
    if installation.file_name()?.to_str()? == "CommandLineTools" {
        return Some(installation.join("SDKs"));
    }
    if installation.file_name()?.to_str()? != "XcodeDefault.xctoolchain" {
        return None;
    }
    let developer = installation.parent()?.parent()?;
    if !developer.ends_with("Contents/Developer")
        || installation.parent()?.file_name()?.to_str()? != "Toolchains"
    {
        return None;
    }
    let app = developer.parent()?.parent()?;
    let name = app.file_name()?.to_str()?;
    let suffix = name.strip_prefix("Xcode")?.strip_suffix(".app")?;
    if !suffix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return None;
    }
    Some(developer.join("Platforms/MacOSX.platform/Developer/SDKs"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn macos_sdk_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("MacOSX")?.strip_suffix(".sdk"))
        .is_some_and(|version| {
            version.is_empty()
                || version
                    .split('.')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// The added subpath is read-only and installed. Verify the actual directory
/// tree as well as its ancestors, so an untrusted writable descendant cannot
/// supply a file. Symlink entries do not grant their targets: the Seatbelt
/// profile names only the canonical include subtree.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sdk_headers_trusted(include: &Path, audit: &super::PlanAudit<'_>) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    if audit.record(include).is_err()
        || !include.canonicalize().is_ok_and(|p| p == include)
        || !include.is_dir()
        || !super::trusted_compiler_resource(include)
    {
        return false;
    }
    let mut stack = vec![(include.to_owned(), 0)];
    let mut count = 0;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 32 {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return false;
        };
        for item in entries {
            count += 1;
            if count > 32_768 {
                return false;
            }
            let Ok(item) = item else { return false };
            let path = item.path();
            if audit.record(&path).is_err() {
                return false;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                return false;
            };
            if meta.uid() != 0 {
                return false;
            }
            if meta.file_type().is_symlink() {
                // Never traverse through a directory alias. Canonical target
                // permissions still govern any link resolving outside this
                // subtree, and in-tree targets are checked in this walk.
                continue;
            }
            if meta.mode() & 0o022 != 0 {
                return false;
            }
            #[cfg(target_os = "macos")]
            if !crate::sandbox::diagnostic_access::mac_controlled(&path, &meta) {
                return false;
            }
            if meta.is_dir() {
                stack.push((path, depth + 1));
            } else if !meta.is_file() || meta.nlink() != 1 {
                return false;
            }
        }
    }
    true
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn installed_sdk(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    audit: &super::PlanAudit<'_>,
) -> anyhow::Result<Option<PathBuf>> {
    use anyhow::{ensure, Context as _};
    let Some(base) = sdk_directory(program) else {
        return Ok(None);
    };
    ensure!(
        super::trusted_compiler_resource(program)
            && base.canonicalize().is_ok_and(|p| p == base)
            && super::trusted_compiler_resource(&base),
        "untrusted installed Apple toolchain"
    );
    // The normal SDK alias may be a symlink to a versioned directory, but
    // resolve it once and require the actual object under this very SDKs dir.
    let sdk = base
        .join("MacOSX.sdk")
        .canonicalize()
        .context("installed MacOSX SDK unavailable")?;
    ensure!(
        sdk.parent() == Some(base.as_path())
            && macos_sdk_name(&sdk)
            && sdk.is_dir()
            && super::trusted_compiler_resource(&sdk),
        "untrusted installed MacOSX SDK"
    );
    let include = sdk.join("usr/include");
    let settings = sdk.join("SDKSettings.json");
    ensure!(
        [&include, &settings]
            .into_iter()
            .all(|p| super::diagnostic_resource_allowed(root, p, secrets)),
        "installed MacOSX SDK intersects a reserved location"
    );
    ensure!(
        sdk_headers_trusted(&include, audit),
        "untrusted installed SDK headers"
    );
    // Read only the named SDK descriptor Clang uses for platform inference.
    use std::os::unix::fs::MetadataExt as _;
    ensure!(
        settings.canonicalize().is_ok_and(|p| p == settings)
            && super::trusted_compiler_resource(&settings)
            && settings
                .metadata()
                .is_ok_and(|m| m.is_file() && m.nlink() == 1),
        "untrusted installed SDK settings"
    );
    audit.record(&base.join("MacOSX.sdk"))?;
    audit.record(&settings)?;
    Ok(Some(sdk))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn diagnostic_path(path: &Path) -> anyhow::Result<String> {
    anyhow::ensure!(
        path.is_absolute()
            && path
                .to_str()
                .is_some_and(|s| !s.chars().any(char::is_control)),
        "unsupported diagnostics path"
    );
    Ok(sbpl_string(path))
}

/// Check both the fixed SBPL spelling and the resolved object where it
/// exists. Some dyld paths are virtual/absent on particular OS versions.
/// For missing leaves use the existing fail-closed resolver, so a dangling
/// symlink to an as-yet-missing project file still cannot be granted.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn diagnostic_read_allowed(root: &Path, path: &Path, secrets: &[PathBuf]) -> bool {
    super::diagnostic_resource_allowed(root, path, secrets)
        && path
            .canonicalize()
            .ok()
            .or_else(|| crate::pathutils::resolve_symlinks(path))
            .is_some_and(|actual| super::diagnostic_resource_allowed(root, &actual, secrets))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn diagnostic_profile(
    root: &Path,
    program: &Path,
    secrets: &[std::path::PathBuf],
    sdk: Option<&Path>,
) -> anyhow::Result<String> {
    diagnostic_profile_for(
        root,
        program,
        secrets,
        sdk,
        super::DiagnosticAssets::CLANG,
        &super::PlanAudit::NOOP,
    )
}
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn diagnostic_profile_for(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    sdk: Option<&Path>,
    assets: super::DiagnosticAssets<'_>,
    audit: &super::PlanAudit<'_>,
) -> anyhow::Result<String> {
    use anyhow::Context as _;
    let mut p = String::from("(version 1)\n(deny default)\n(allow sysctl-read)\n(allow process-info* (target self))\n(allow signal (target self))\n");
    anyhow::ensure!(
        diagnostic_read_allowed(root, program, secrets),
        "diagnostic server intersects the workspace or a reserved location"
    );
    let exe = diagnostic_path(program)?;
    let _ = writeln!(
        p,
        "(allow process-exec file-read* file-map-executable (literal {exe}))"
    );
    // Traverse only known ancestors. No unrestricted filesystem reads, shell
    // execution, file writes, pasteboard/keychain services, or network grants.
    let mut metadata: BTreeSet<PathBuf> = program.ancestors().skip(1).map(Path::to_owned).collect();
    diagnostic_system_runtime(root, secrets, &mut p, &mut metadata)?;
    diagnostic_adapter_grants(root, secrets, assets, audit, &mut p, &mut metadata)?;
    if assets.profile.clang() {
        let prefix = program
            .parent()
            .and_then(Path::parent)
            .context("unsupported toolchain layout")?;
        // Only these installed compiler libraries, never the toolchain prefix or
        // an entire directory containing a user's other projects.
        let lib = prefix.join("lib");
        diagnostic_toolchain_images(root, &lib, secrets, audit, &mut p, &mut metadata)?;
        if let Ok(entries) = std::fs::read_dir(lib.join("clang")) {
            for version in entries.take(16).flatten() {
                if !version.file_name().to_str().is_some_and(|n| {
                    !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit() || c == b'.')
                }) {
                    continue;
                }
                let headers = version.path().join("include");
                if sdk_headers_trusted(&headers, audit)
                    && diagnostic_read_allowed(root, &headers, secrets)
                {
                    metadata.extend(headers.ancestors().map(Path::to_owned));
                    let _ = writeln!(
                        p,
                        "(allow file-read* (subpath {}))",
                        diagnostic_path(&headers)?
                    );
                }
            }
        }
        if let Some(sdk) = sdk {
            diagnostic_sdk_grants(root, sdk, secrets, &mut p, &mut metadata)?;
            // Only the two known, already verified Apple installation layouts may
            // have libc++ outside their SDK. No whole include/toolchain grant.
            if assets.profile == super::DiagnosticProfile::Cpp
                && !sdk.join("usr/include/c++/v1/vector").is_file()
            {
                let libcxx = prefix.join("include/c++/v1");
                anyhow::ensure!(
                    sdk_directory(program).is_some()
                        && diagnostic_read_allowed(root, &libcxx, secrets)
                        && sdk_headers_trusted(&libcxx, audit),
                    "untrusted installed C++ headers"
                );
                metadata.extend(libcxx.ancestors().map(Path::to_owned));
                let _ = writeln!(
                    p,
                    "(allow file-read* (subpath {}))",
                    diagnostic_path(&libcxx)?
                );
            }
        }
    }
    // Dyld and Clang stat known ancestor directories while resolving
    // already-granted resources. Metadata only, never directory contents.
    for dir in metadata {
        let _ = writeln!(
            p,
            "(allow file-read-metadata (literal {}))",
            diagnostic_path(&dir)?
        );
    }
    for secret in secrets {
        let _ = writeln!(
            p,
            "(deny file-read* file-map-executable (subpath {}))",
            diagnostic_path(secret)?
        );
    }
    Ok(p)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn diagnostic_toolchain_images(
    root: &Path,
    lib: &Path,
    secrets: &[PathBuf],
    audit: &super::PlanAudit<'_>,
    p: &mut String,
    metadata: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    for name in [
        "libclang-cpp.dylib",
        "libclang.dylib",
        "libLTO.dylib",
        "libLLVM.dylib",
        "liblldb.dylib",
        "libclang_rt.osx_dynamic.dylib",
    ] {
        let location = lib.join(name);
        if !super::trusted_compiler_resource(&location)
            || !diagnostic_read_allowed(root, &location, secrets)
        {
            continue;
        }
        let actual = location.canonicalize()?;
        let Ok(m) = actual.symlink_metadata() else {
            continue;
        };
        if !m.is_file() || m.nlink() != 1 || m.uid() != 0 || m.mode() & 0o022 != 0 {
            continue;
        }
        audit.record(&location)?;
        audit.record(&actual)?;
        metadata.extend(location.ancestors().skip(1).map(Path::to_owned));
        let _ = writeln!(
            p,
            "(allow file-read* file-map-executable (literal {}))",
            diagnostic_path(&location)?
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn diagnostic_adapter_grants(
    root: &Path,
    secrets: &[PathBuf],
    assets: super::DiagnosticAssets<'_>,
    audit: &super::PlanAudit<'_>,
    p: &mut String,
    metadata: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::os::unix::fs::MetadataExt as _;
    let mut bytes = 0u64;
    for &entry in assets.files {
        audit.check()?;
        let path = Path::new(entry);
        audit.record(path)?;
        let m = path.symlink_metadata()?;
        anyhow::ensure!(
            m.is_file()
                && m.nlink() == 1
                && m.uid() == 0
                && m.mode() & 0o022 == 0
                && path.canonicalize()? == path
                && super::trusted_compiler_resource(path)
                && diagnostic_read_allowed(root, path, secrets),
            "untrusted adapter resource"
        );
        anyhow::ensure!(
            assets.profile.empty() != Some(entry) || m.len() == 0,
            "detached crate anchor must be empty"
        );
        bytes = bytes
            .checked_add(m.len())
            .context("adapter resource sizes")?;
        anyhow::ensure!(bytes <= 1024 * 1024 * 1024, "adapter resource size limit");
        metadata.extend(path.ancestors().skip(1).map(Path::to_owned));
        let map = if entry.ends_with(".dylib") || (assets.profile==super::DiagnosticProfile::Swift && entry=="/opt/oms/diagnostics/swift/1/usr/lib/sourcekitdInProc.framework/Versions/A/sourcekitdInProc") {
            " file-map-executable"
        } else {
            ""
        };
        let _ = writeln!(
            p,
            "(allow file-read*{map} (literal {}))",
            diagnostic_path(path)?
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn diagnostic_sdk_grants(
    root: &Path,
    sdk: &Path,
    secrets: &[PathBuf],
    p: &mut String,
    metadata: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<()> {
    let include = sdk.join("usr/include");
    let settings = sdk.join("SDKSettings.json");
    anyhow::ensure!(
        diagnostic_read_allowed(root, &include, secrets)
            && diagnostic_read_allowed(root, &settings, secrets),
        "installed MacOSX SDK intersects the workspace or a reserved location"
    );
    metadata.extend(include.ancestors().map(Path::to_owned));
    let _ = writeln!(
        p,
        "(allow file-read* (subpath {}))",
        diagnostic_path(&include)?
    );
    let _ = writeln!(
        p,
        "(allow file-read* (literal {}))",
        diagnostic_path(&settings)?
    );
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn diagnostic_system_runtime(
    root: &Path,
    secrets: &[PathBuf],
    p: &mut String,
    metadata: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<()> {
    for dir in [
        "/usr/lib/system",
        "/System/Library/dyld",
        "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld",
        "/System/Library/Frameworks/CoreFoundation.framework",
        "/System/Library/Frameworks/Foundation.framework",
    ] {
        let dir = Path::new(dir);
        anyhow::ensure!(
            super::diagnostic_resource_allowed(root, dir, secrets),
            "installed macOS runtime intersects the workspace or a reserved location"
        );
        if !diagnostic_read_allowed(root, dir, secrets) {
            continue; // An unresolved alternate runtime path gets no data grant.
        }
        metadata.extend(dir.ancestors().map(Path::to_owned));
        let _ = writeln!(
            p,
            "(allow file-read* file-map-executable (subpath {}))",
            diagnostic_path(dir)?
        );
    }
    for name in [
        "dyld",
        "libSystem.B.dylib",
        "libc++.1.dylib",
        "libc++abi.dylib",
        "libz.1.dylib",
        "libobjc.A.dylib",
        "libxml2.2.dylib",
    ] {
        let location = PathBuf::from("/usr/lib").join(name);
        anyhow::ensure!(
            super::diagnostic_resource_allowed(root, &location, secrets),
            "installed macOS runtime intersects the workspace or a reserved location"
        );
        if !diagnostic_read_allowed(root, &location, secrets) {
            continue;
        }
        metadata.extend(location.ancestors().skip(1).map(Path::to_owned));
        let _ = writeln!(
            p,
            "(allow file-read* file-map-executable (literal {}))",
            diagnostic_path(&location)?
        );
    }
    Ok(())
}

/// The Seatbelt profile enforcing `policy`.
///
/// It is allow-by-default (a bare `(deny default)` aborts processes at
/// startup: dyld/libsystem need too much), with the policy's restrictions carved
/// out as denies. The secret floor is emitted last, so no earlier exception
/// can reopen it.
fn profile(policy: &Policy, home: Option<&Path>) -> String {
    let mut p = String::from("(version 1)\n(allow default)\n(deny lsopen)\n");
    if !policy.allows_network() {
        p.push_str("(deny network*)\n");
    }
    deny_session_services(&mut p);

    if let Some(writable) = policy.writable_paths() {
        p.push_str("(deny file-write* (require-all (subpath \"/\")\n");
        for path in &writable {
            let _ = writeln!(p, "  (require-not (subpath {}))", sbpl_string(path));
        }
        p.push_str("))\n");
    }
    for path in policy.protected_paths() {
        let _ = writeln!(p, "(deny file-write* (subpath {}))", sbpl_string(&path));
    }
    // A trap file only protects the repository while `.git` is the directory
    // the trap names. Renaming it away is an unlink of the entry itself, which
    // `file-write*` above does not cover.
    for path in policy.unlink_denied_paths(home) {
        let _ = writeln!(
            p,
            "(deny file-write-unlink (literal {}))",
            sbpl_string(&path)
        );
    }

    match policy.hidden(home) {
        Some(Hidden::Everything) => p.push_str("(deny file-read-data)\n"),
        Some(Hidden::Home { home: dir, except }) => {
            let _ = writeln!(
                p,
                "(deny file-read-data (require-all (subpath {})",
                sbpl_string(&dir)
            );
            for path in &except {
                let _ = writeln!(p, "  (require-not (subpath {}))", sbpl_string(path));
            }
            p.push_str("))\n");
        }
        None => {}
    }
    for path in policy.secret_paths(home) {
        let at = sbpl_string(&path);
        let _ = writeln!(p, "(deny file-read* (subpath {at}))");
        let _ = writeln!(p, "(deny file-write* (subpath {at}))");
    }
    p
}

/// Deny the session channels a shell command has no business reaching.
///
/// Two kinds of access escape the workspace model: the pasteboard, which holds
/// whatever the user last copied, and signals to processes outside this
/// sandbox, which let a command stop (or probe) the app that spawned it.
///
/// The signal deny comes first and the allows come after: SBPL applies the
/// last matching rule, so descendants of this sandbox — job control, `timeout`,
/// build tools — keep signalling each other. Keychain (`securityd`) and
/// preference (`cfprefsd`) access stay reachable on purpose: credential
/// helpers for `git`/`docker` need the former, and denying the latter breaks
/// most CFPreferences-based tools without hiding the preference files, which
/// the read policy already governs.
fn deny_session_services(p: &mut String) {
    p.push_str("(deny signal (target others))\n");
    p.push_str("(allow signal (target self))\n");
    p.push_str("(allow signal (target same-sandbox))\n");
    p.push_str("(deny mach-lookup\n");
    p.push_str("  (global-name-prefix \"com.apple.pasteboard\")\n");
    p.push_str("  (global-name \"com.apple.pboard\")\n");
    p.push_str("  (global-name \"com.apple.coreservices.uasharedpasteboardmanager.xpc\"))\n");
}

/// Quote a path as an SBPL string literal, escaping `\` and `"`.
fn sbpl_string(path: &Path) -> String {
    let escaped = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::policy::{ReadMode, WriteMode};

    fn profile_of(policy: &Policy) -> String {
        profile(policy, Some(Path::new("/home/u")))
    }

    fn ws() -> Policy {
        Policy::workspace_write([PathBuf::from("/work/space")])
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn automatic_diagnostics_profile_uses_positive_file_grants_and_no_host_ipc() {
        let workspace = Path::new("/project/c");
        let clangd = Path::new("/tool/clang/bin/clangd");
        let protected = std::path::PathBuf::from("/private/reserved");
        let p = diagnostic_profile(workspace, clangd, &[protected], None).unwrap();
        assert!(p.contains("(deny default)") && !p.contains("/project/c"));
        assert!(
            !p.contains("(allow default)")
                && !p.contains("(allow mach-lookup")
                && !p.contains("(allow network")
        );
        assert!(!p.contains("(subpath \"/\")") && !p.contains("(subpath \"/tool\")"));
        assert!(
            p.ends_with("(deny file-read* file-map-executable (subpath \"/private/reserved\"))\n")
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn macos_diagnostic_data_grants_reject_a_workspace_in_implicit_resources() {
        let program = Path::new("/opt/toolchain/usr/bin/clangd");
        for root in [
            "/usr/lib/system/project",
            "/usr/lib/system",
            "/usr/lib",
            "/System/Library/Dyld/project",
            "/System/Library/Frameworks/CoreFoundation.framework/project",
        ] {
            assert!(
                diagnostic_profile(Path::new(root), program, &[], None).is_err(),
                "{root}"
            );
        }
        let sdk = Path::new("/opt/CommandLineTools/SDKs/MacOSX.sdk");
        assert!(
            diagnostic_profile(&sdk.join("usr/include/project"), program, &[], Some(sdk)).is_err()
        );
        assert!(diagnostic_profile(&sdk.join("usr"), program, &[], Some(sdk)).is_err());
        assert!(
            diagnostic_profile(Path::new("/selected/project"), program, &[], Some(sdk)).is_ok()
        );
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("selected");
        std::fs::create_dir_all(&root).unwrap();
        let alias = base.join("missing-header-alias");
        std::os::unix::fs::symlink(root.join("not-created.h"), &alias).unwrap();
        assert!(!diagnostic_read_allowed(&root, &alias, &[]));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn diagnostic_sdk_layout_is_relative_to_the_pinned_apple_binary() {
        let clt = Path::new("/Library/Developer/CommandLineTools");
        assert_eq!(
            sdk_directory(&clt.join("usr/bin/clangd")),
            Some(clt.join("SDKs"))
        );
        let developer = Path::new("/Applications/Xcode_26.6.app/Contents/Developer");
        assert_eq!(
            sdk_directory(&developer.join("Toolchains/XcodeDefault.xctoolchain/usr/bin/clangd")),
            Some(developer.join("Platforms/MacOSX.platform/Developer/SDKs"))
        );
        for p in [
            "/usr/bin/clangd", "/opt/llvm/bin/clangd", "/opt/CommandLineTools/bin/clangd",
            "/Applications/Anything.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clangd",
            "/Applications/Xcode.app/Contents/Developer/Toolchains/Other.xctoolchain/usr/bin/clangd",
        ] {
            assert!(sdk_directory(Path::new(p)).is_none(), "{p}");
        }
        for name in ["MacOSX.sdk", "MacOSX26.sdk", "MacOSX26.6.sdk"] {
            assert!(macos_sdk_name(Path::new(name)));
        }
        for name in [
            "iPhoneOS.sdk",
            "MacOSX..sdk",
            "MacOSX26beta.sdk",
            "MacOSX26..6.sdk",
        ] {
            assert!(!macos_sdk_name(Path::new(name)));
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fabricated = root.join("CommandLineTools/usr/bin/clangd");
        assert!(installed_sdk(&root, &fabricated, &[], &super::super::PlanAudit::NOOP).is_err());
        assert!(installed_sdk(
            &root,
            Path::new("/opt/llvm/bin/clangd"),
            &[],
            &super::super::PlanAudit::NOOP
        )
        .unwrap()
        .is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn diagnostic_sdk_profile_never_grants_the_sdk_or_toolchain_tree() {
        let developer = Path::new("/Applications/Xcode.app/Contents/Developer");
        let sdk = developer.join("Platforms/MacOSX.platform/Developer/SDKs/MacOSX26.6.sdk");
        let program = developer.join("Toolchains/XcodeDefault.xctoolchain/usr/bin/clangd");
        let root = Path::new("/selected/project");
        let secret = PathBuf::from("/private/protected");
        let p =
            diagnostic_profile(root, &program, std::slice::from_ref(&secret), Some(&sdk)).unwrap();
        let include = sbpl_string(&sdk.join("usr/include"));
        let settings = sbpl_string(&sdk.join("SDKSettings.json"));
        assert!(p.contains(&format!("(allow file-read* (subpath {include}))")));
        assert!(p.contains(&format!("(allow file-read* (literal {settings}))")));
        for path in [&sdk, developer, Path::new("/Applications")] {
            let at = sbpl_string(path);
            assert!(p.contains(&format!("(allow file-read-metadata (literal {at}))")));
            assert!(!p.contains(&format!("(allow file-read* (subpath {at}))")));
            assert!(!p.contains(&format!(
                "(allow file-read* file-map-executable (subpath {at}))"
            )));
        }
        assert!(
            !p.contains("xcrun")
                && !p.contains("(allow network")
                && !p.contains("(allow file-write")
                && !p.contains("(allow mach-lookup")
        );
        assert!(!p.contains("/selected/project"));
        assert!(p.ends_with(&format!(
            "(deny file-read* file-map-executable (subpath {}))\n",
            sbpl_string(&secret)
        )));
    }

    #[test]
    fn confine_runs_the_program_under_sandbox_exec() {
        let fake = tempfile::tempdir().unwrap();
        let cmd = confine(&ws(), Some(fake.path()), fake.path(), "bash").unwrap();
        let cmd = cmd.as_std();
        assert_eq!(cmd.get_program(), "/usr/bin/sandbox-exec");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args[0], "-p");
        assert_eq!(args[2], "bash");
    }

    #[test]
    fn network_denied_unless_opted_in() {
        assert!(profile_of(&ws()).contains("(deny network*)"));
        assert!(!profile_of(&ws().allow_network(true)).contains("(deny network*)"));
    }

    #[test]
    fn clipboard_and_outside_signals_are_denied() {
        let profile = profile_of(&ws());
        assert!(profile.contains("(deny signal (target others))"));
        assert!(profile.contains("(global-name-prefix \"com.apple.pasteboard\")"));
        assert!(
            profile.find("(deny signal").unwrap() < profile.find("(allow signal").unwrap(),
            "the allows must follow the deny so children keep their signals: {profile}"
        );
        assert!(profile.contains("(allow signal (target same-sandbox))"));
    }

    #[test]
    fn credential_and_preference_services_stay_reachable() {
        // Denying these would break osxkeychain credential helpers and most
        // CFPreferences-based tools; #953 deliberately leaves them alone.
        let profile = profile_of(&ws());
        assert!(!profile.contains("securityd") && !profile.contains("SecurityServer"));
        assert!(!profile.contains("cfprefsd"));
    }

    #[test]
    fn secret_floor_is_emitted_last() {
        for write_mode in [WriteMode::Denied, WriteMode::Workspace] {
            let profile = profile_of(&Policy::new(
                ReadMode::Workspace,
                write_mode.clone(),
                [PathBuf::from("/work/space")],
            ));
            let floor = profile.find(".aws").unwrap();
            let exempt = profile.find("file-read-data").unwrap();
            assert!(
                floor > exempt,
                "floor must be emitted last ({write_mode:?})"
            );
        }
    }

    #[test]
    fn macos_credential_floor_rules() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let policy = Policy::workspace_write([home.clone()]);
        let profile = profile(&policy, Some(&home));
        for name in [
            ".ssh",
            ".codex/auth.json",
            ".dsh",
            ".config/Claude/claude_desktop_config.json",
            ".local/share/opencode/opencode.db-wal",
            "oauth.json",
            "Library/Application Support/Claude/claude_desktop_config.json",
        ] {
            let at = sbpl_string(&home.join(name));
            assert!(profile.contains(&format!("(deny file-read* (subpath {at}))")));
            assert!(profile.contains(&format!("(deny file-write* (subpath {at}))")));
        }
    }

    #[test]
    fn read_only_never_names_the_root() {
        // WorkspaceWrite names the root once as a write exception plus once per
        // trap file; ReadOnly never names it at all.
        let root = PathBuf::from("/work/space");
        let rw = Policy::workspace_write([root.clone()]);
        let ro = Policy::read_only([root]);
        assert_eq!(
            profile_of(&rw).matches("/work/space").count(),
            1 + rw.protected_paths().len()
        );
        assert_eq!(profile_of(&ro).matches("/work/space").count(), 0);
    }

    #[test]
    fn git_directory_cannot_be_renamed_away() {
        let temp_dir = tempfile::tempdir().unwrap();
        let ws_path = std::fs::canonicalize(temp_dir.path()).unwrap();
        let ws = Policy::workspace_write([ws_path.clone()]);

        std::fs::create_dir_all(temp_dir.path().join(".git")).unwrap();

        let profile = profile_of(&ws);
        let expected = format!(
            r#"(deny file-write-unlink (literal "{}/.git"))"#,
            ws_path.to_str().unwrap()
        );
        assert!(
            profile.contains(&expected),
            "the .git entry must not be removable: {profile}\nexpected_pattern={expected}"
        );
        // ReadOnly already forbids every write; Full promises no protection.
        assert!(!profile_of(&Policy::read_only([ws_path])).contains("unlink"));
        assert!(!profile_of(&Policy::full_access()).contains("unlink"));
    }

    #[test]
    fn sbpl_string_escapes_for_scheme_not_shell() {
        // SBPL strings are Scheme-style double-quoted literals: only `\` and `"`
        // need escaping. Shell quoting (e.g. shlex, which single-quotes) would
        // be wrong here: the profile is not parsed by a shell.
        assert_eq!(sbpl_string(Path::new("/work/space")), r#""/work/space""#);
        assert_eq!(sbpl_string(Path::new(r#"/a/"b"/c"#)), r#""/a/\"b\"/c""#);
        assert_eq!(sbpl_string(Path::new(r"/weird/a\b")), r#""/weird/a\\b""#);
    }
}
