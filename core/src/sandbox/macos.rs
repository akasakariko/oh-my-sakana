//! macOS backend: the policy's path rules as a Seatbelt (SBPL) profile, applied by
//! `sandbox-exec`.

use std::fmt::Write;
use std::path::Path;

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

/// Only the Darwin close-by-default launcher can consume this plan. It
/// cannot accidentally be spawned through the interactive MCP transport.
#[cfg(target_os = "macos")]
pub struct DiagnosticCommand {
    pub(crate) profile: String,
    pub(crate) program: std::path::PathBuf,
    pub(crate) cwd: std::path::PathBuf,
}

/// The interactive shell intentionally can read most system files and contact
/// credential helpers. Never use that profile for an automatically started LSP.
#[cfg(target_os = "macos")]
pub(super) fn diagnostic_command(
    root: &Path,
    program: &Path,
    secrets: &[std::path::PathBuf],
) -> anyhow::Result<DiagnosticCommand> {
    Ok(DiagnosticCommand {
        profile: diagnostic_profile(root, program, secrets)?,
        program: program.to_owned(),
        cwd: std::path::PathBuf::from("/"),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn diagnostic_profile(
    root: &Path,
    program: &Path,
    secrets: &[std::path::PathBuf],
) -> anyhow::Result<String> {
    use anyhow::{ensure, Context as _};
    let mut p = String::from("(version 1)\n(deny default)\n(allow sysctl-read)\n(allow process-info* (target self))\n(allow signal (target self))\n");
    let at = |path: &Path| -> anyhow::Result<String> {
        ensure!(
            path.is_absolute()
                && path
                    .to_str()
                    .is_some_and(|s| !s.chars().any(char::is_control)),
            "unsupported diagnostics path"
        );
        Ok(sbpl_string(path))
    };
    let _ = root; // The live project is never exposed to the server.
    let exe = at(program)?;
    let _ = writeln!(
        p,
        "(allow process-exec file-read* file-map-executable (literal {exe}))"
    );
    // Traverse only known ancestors. No unrestricted filesystem reads, shell
    // execution, file writes, pasteboard/keychain services, or network grants.
    {
        for dir in program.ancestors().skip(1) {
            let _ = writeln!(p, "(allow file-read-metadata (literal {}))", at(dir)?);
        }
    }
    for dir in [
        "/usr/lib/system",
        "/System/Library/dyld",
        "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld",
        "/System/Library/Frameworks/CoreFoundation.framework",
        "/System/Library/Frameworks/Foundation.framework",
    ] {
        let _ = writeln!(
            p,
            "(allow file-read* file-map-executable (subpath {}))",
            at(Path::new(dir))?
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
        let location = std::path::PathBuf::from("/usr/lib").join(name);
        let _ = writeln!(
            p,
            "(allow file-read* file-map-executable (literal {}))",
            at(&location)?
        );
    }
    let prefix = program
        .parent()
        .and_then(Path::parent)
        .context("unsupported toolchain layout")?;
    // Only these installed compiler libraries, never the toolchain prefix or
    // an entire directory containing a user's other projects.
    let lib = prefix.join("lib");
    for name in [
        "libclang-cpp.dylib",
        "libclang.dylib",
        "libLTO.dylib",
        "libLLVM.dylib",
        "liblldb.dylib",
        "libclang_rt.osx_dynamic.dylib",
    ] {
        let location = lib.join(name);
        if !super::trusted_compiler_resource(&location) {
            continue;
        }
        let _ = writeln!(
            p,
            "(allow file-read* file-map-executable (literal {}))",
            at(&location)?
        );
    }
    if let Ok(entries) = std::fs::read_dir(lib.join("clang")) {
        for version in entries.take(16).flatten() {
            if !version.file_name().to_str().is_some_and(|n| {
                !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit() || c == b'.')
            }) {
                continue;
            }
            let headers = version.path().join("include");
            if super::trusted_compiler_resource(&headers)
                && headers.canonicalize().is_ok_and(|s| s == headers)
            {
                let _ = writeln!(p, "(allow file-read* (subpath {}))", at(&headers)?);
            }
        }
    }
    for secret in secrets {
        let _ = writeln!(
            p,
            "(deny file-read* file-map-executable (subpath {}))",
            at(secret)?
        );
    }
    Ok(p)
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
        let p = diagnostic_profile(workspace, clangd, &[protected]).unwrap();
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
