//! Native failure-only evidence for the disposable copied /bin/cat test.
//! Compiled only in macOS tests, never in the diagnostic product launcher.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, Command};

pub(super) async fn denied_operations(pids: &[libc::pid_t], cat: &Path) -> String {
    if std::env::var_os("CI").is_none() {
        return "filtered denies: not collected outside CI".to_owned();
    }
    let markers = markers(pids);
    if markers.is_empty() {
        return "filtered denies: no owned fixture pid".to_owned();
    }
    let predicates: Vec<_> = markers
        .iter()
        .map(|(_, s)| format!("eventMessage CONTAINS \"{s}\""))
        .collect();
    let predicate = format!(
        "(process == \"kernel\" OR process == \"sandboxd\") AND ({})",
        predicates.join(" OR ")
    );
    // Request only the exact owned fixture processes. Do not enable private
    // logging or use sudo; a runner that cannot read these messages reports
    // evidence unavailable. Never print raw log output.
    let Ok(mut child) = Command::new("/usr/bin/log")
        .env_clear()
        .args([
            "show",
            "--last",
            "15s",
            "--style",
            "compact",
            "--predicate",
            &predicate,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return "filtered denies: log unavailable".to_owned();
    };
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        child
            .stdout
            .take()
            .unwrap()
            .take(16 * 1024)
            .read_to_end(&mut bytes)
            .await?;
        child.wait().await
    })
    .await;
    let completed = matches!(result, Ok(Ok(status)) if status.success());
    let cleaned = completed || stop_and_reap(&mut child).await;
    let rows = sanitized_denials(&String::from_utf8_lossy(&bytes), &markers, cat);
    let suffix = if completed {
        ""
    } else if cleaned {
        " (query incomplete/unavailable)"
    } else {
        " (query cleanup incomplete)"
    };
    if rows.is_empty() {
        format!("filtered denies: no matching operation{suffix}")
    } else {
        format!("filtered denies: {}{suffix}", rows.join("; "))
    }
}

// Timeout paths signal and explicitly wait for the owned child. A short
// deadline bounds diagnostics even if the host cannot promptly reap it.
async fn stop_and_reap(child: &mut Child) -> bool {
    let _ = child.start_kill();
    matches!(
        tokio::time::timeout(Duration::from_millis(150), child.wait()).await,
        Ok(Ok(_))
    )
}

// The same PID can name sandbox-exec before exec and the copied cat after
// exec. Preserve only this fixed distinction, never the raw event or PID.
type Marker = (&'static str, String);

fn markers(pids: &[libc::pid_t]) -> Vec<Marker> {
    pids.iter()
        .copied()
        .filter(|&pid| pid > 0)
        .take(2)
        .flat_map(|pid| {
            [
                ("fixture", format!("Sandbox: cat({pid}) deny(")),
                ("launcher", format!("Sandbox: sandbox-exec({pid}) deny(")),
            ]
        })
        .collect()
}

// Only finite labels may leave the failing test; even OS-looking strings in
// an allowed namespace may contain arbitrary caller-controlled suffixes.
fn operation_label(operation: &str) -> Option<&'static str> {
    const OPERATIONS: &[&str] = &[
        "file-read-data",
        "file-read-metadata",
        "file-read-xattr",
        "file-map-executable",
        "file-ioctl",
        "file-write-data",
        "file-write-create",
        "process-exec",
        "process-fork",
        "process-info-pidinfo",
        "process-info-listpids",
        "process-info-setcontrol",
        "signal",
        "mach-lookup",
        "mach-register",
        "mach-task-name",
        "mach-priv-task-port",
        "sysctl-read",
        "sysctl-write",
        "ipc-posix-shm-read-data",
        "ipc-posix-shm-write-data",
        "ipc-posix-shm-read-metadata",
        "iokit-open",
        "system-socket",
        "system-privilege",
        "network-outbound",
        "network-bind",
    ];
    OPERATIONS.iter().copied().find(|&name| name == operation)
}

fn target_label(operation: &str, target: &str, cat: &Path) -> &'static str {
    if operation.starts_with("file-") {
        if cat.to_str() == Some(target) {
            return "<fixture executable>";
        }
        // Exact public runtime resources only. Never return the input string.
        return match target {
            "/" => "/",
            "/usr" => "/usr",
            "/System" => "/System",
            "/dev" => "/dev",
            "/dev/null" => "/dev/null",
            "/dev/zero" => "/dev/zero",
            "/dev/random" => "/dev/random",
            "/dev/urandom" => "/dev/urandom",
            "/dev/dtracehelper" => "/dev/dtracehelper",
            "/dev/autofs_nowait" => "/dev/autofs_nowait",
            "/AppleInternal" => "/AppleInternal",
            "/etc/localtime" => "/etc/localtime",
            "/private/etc/localtime" => "/private/etc/localtime",
            "/usr/lib" => "/usr/lib",
            "/usr/lib/dyld" => "/usr/lib/dyld",
            "/usr/lib/libSystem.B.dylib" => "/usr/lib/libSystem.B.dylib",
            "/usr/lib/system" => "/usr/lib/system",
            "/System/Library" => "/System/Library",
            "/System/Library/dyld" => "/System/Library/dyld",
            "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld" => {
                "<platform dyld cache directory>"
            }
            value if value.starts_with("/usr/lib/") => "<system library subtree>",
            value if value.starts_with("/System/Library/") => "<platform library subtree>",
            value if value.starts_with("/System/Volumes/Preboot/Cryptexes/OS/System/Library/") => {
                "<platform preboot library subtree>"
            }
            _ => "<other target>",
        };
    }
    match (operation, target) {
        ("mach-lookup", "com.apple.logd") => "com.apple.logd",
        ("mach-lookup", "com.apple.system.notification_center") => {
            "com.apple.system.notification_center"
        }
        ("mach-lookup", "com.apple.system.opendirectoryd.libinfo") => {
            "com.apple.system.opendirectoryd.libinfo"
        }
        ("mach-lookup", "com.apple.securityd") => "com.apple.securityd",
        ("mach-lookup", "com.apple.cfprefsd.daemon.system") => "com.apple.cfprefsd.daemon.system",
        ("mach-lookup", "com.apple.cfprefsd.daemon") => "com.apple.cfprefsd.daemon",
        ("sysctl-read", "kern.osrelease") => "kern.osrelease",
        ("sysctl-read", "kern.osversion") => "kern.osversion",
        ("sysctl-read", "hw.ncpu") => "hw.ncpu",
        ("sysctl-read", "hw.memsize") => "hw.memsize",
        (
            "ipc-posix-shm-read-data" | "ipc-posix-shm-read-metadata" | "ipc-posix-shm-write-data",
            "apple.shm.notification_center",
        ) => "apple.shm.notification_center",
        ("iokit-open", "RootDomainUserClient") => "RootDomainUserClient",
        _ => "<other target>",
    }
}

fn sanitized_denials(raw: &str, markers: &[Marker], cat: &Path) -> Vec<String> {
    let mut rows = Vec::new();
    for line in raw.lines() {
        let Some((process, rest)) = markers.iter().find_map(|(process, marker)| {
            line.split_once(marker).map(|(_, rest)| (*process, rest))
        }) else {
            continue;
        };
        let Some((code, tail)) = rest.split_once(") ") else {
            continue;
        };
        if code.is_empty() || code.len() > 4 || !code.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let (op, target) = tail.split_once(' ').unwrap_or((tail, ""));
        let Some(operation) = operation_label(op) else {
            continue;
        };
        let row = format!(
            "{process} {operation} {}",
            target_label(operation, target.trim(), cat)
        );
        if !rows.contains(&row) {
            rows.push(row);
        }
        if rows.len() == 12 {
            break;
        }
    }
    rows
}

/// Diagnostic controls run in their own new one-test worker, without the
/// sentinel writer, in a cleared environment. Capture only enum outcomes.
pub(super) async fn controls(cat: &Path, profile: &str) -> String {
    let Ok(exe) = std::env::current_exe() else {
        return "controls unavailable".to_owned();
    };
    let Ok(mut worker) = Command::new(exe)
        .env_clear()
        .env("OMS_FIXTURE_CAT", cat)
        .env("OMS_FIXTURE_PROFILE", profile)
        .process_group(0)
        .args([
            "--ignored",
            "--exact",
            "mcp::stdio::darwin_fixture_logs::stock_cat_controls_worker",
            "--nocapture",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return "controls unavailable".to_owned();
    };
    let worker_group = worker.id().and_then(|id| i32::try_from(id).ok());
    let mut bytes = Vec::new();
    let status = tokio::time::timeout(Duration::from_secs(6), async {
        worker
            .stdout
            .take()
            .unwrap()
            .take(4096)
            .read_to_end(&mut bytes)
            .await?;
        worker.wait().await
    })
    .await;
    let completed = matches!(status, Ok(Ok(status)) if status.success());
    let mut cleaned = true;
    if !matches!(status, Ok(Ok(_))) {
        if let Some(group) = worker_group.filter(|&group| group > 1) {
            // SAFETY: the unreaped worker created a new process group with
            // pgid equal to its own pid; only its inert control descendants
            // share it. Never signal the parent's process group.
            let killed = unsafe { libc::kill(-group, libc::SIGKILL) };
            cleaned =
                killed == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        } else {
            cleaned = false;
        }
        cleaned &= stop_and_reap(&mut worker).await;
    }
    let rows = control_labels(&String::from_utf8_lossy(&bytes));
    if completed && rows.len() == CONTROL_NAMES.len() {
        rows.join("; ")
    } else if !cleaned {
        "controls cleanup incomplete".to_owned()
    } else if rows.is_empty() {
        "controls incomplete/unavailable".to_owned()
    } else {
        format!("{}; remaining controls incomplete", rows.join("; "))
    }
}

const CONTROL_NAMES: &[&str] = &[
    "plain",
    "stock strict",
    "same-policy no-log",
    "root read signal",
    "negative read signal",
    "strict runtime cwd",
];

fn control_labels(raw: &str) -> Vec<String> {
    const OUTCOMES: &[&str] = &[
        "pass",
        "abort",
        "killed",
        "unavailable",
        "failed",
        "io-error",
        "timeout",
        "cleanup-incomplete",
    ];
    let mut rows = Vec::new();
    for name in CONTROL_NAMES {
        let prefix = format!("OMS_CAT_CONTROL {name} ");
        if let Some(outcome) = raw
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix))
            .find_map(|value| OUTCOMES.iter().copied().find(|&known| known == value))
        {
            rows.push(format!("{name} {outcome}"));
        }
    }
    rows
}

#[tokio::test]
#[ignore = "only spawned after the mandatory native fixture fails"]
async fn stock_cat_controls_worker() {
    use std::io::Read as _;
    use std::io::Write as _;

    // Only the unchanged, private copy of /bin/cat can run. No language
    // server, project input, or caller's configured executable is accepted.
    let Some(cat) = std::env::var_os("OMS_FIXTURE_CAT") else {
        return;
    };
    let cat = std::path::PathBuf::from(cat);
    assert!(cat.is_absolute() && cat.file_name() == Some(std::ffi::OsStr::new("cat")));
    assert!(cat.canonicalize().is_ok_and(|p| p == cat));
    let original = std::fs::File::open("/bin/cat").unwrap();
    let mut expected = Vec::new();
    original
        .take(2 * 1024 * 1024)
        .read_to_end(&mut expected)
        .unwrap();
    assert!(!expected.is_empty() && expected.len() < 2 * 1024 * 1024);
    let mut actual = Vec::new();
    std::fs::File::open(&cat)
        .unwrap()
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut actual)
        .unwrap();
    assert!(actual == expected, "not the synthetic system cat fixture");
    let strict = std::env::var("OMS_FIXTURE_PROFILE").unwrap();
    assert!(strict.starts_with("(version 1)\n(deny default)\n"));
    let no_log = strict.replacen("(deny default)", "(deny default (with no-log))", 1);
    let mut plain = Command::new(&cat);
    let mut stock = Command::new("/usr/bin/sandbox-exec");
    stock.args(["-p", &strict]).arg(&cat);
    let mut quiet = Command::new("/usr/bin/sandbox-exec");
    quiet.args(["-p", &no_log]).arg(&cat);
    // This is a deny-only discriminator for one hypothesized filesystem
    // operation. If the root rule naturally kills the inert fixture while
    // the identical negative control does not, an access was attempted;
    // that does not prove granting it would repair the production sandbox.
    // https://github.com/chromium/chromium/blob/main/docs/mac/sandbox_debugging.md
    let root_deny = signal_on_read(&strict, "/");
    let mut root = Command::new("/usr/bin/sandbox-exec");
    root.args(["-p", &root_deny]).arg(&cat);
    for (name, command) in [
        ("plain", &mut plain),
        ("stock strict", &mut stock),
        ("same-policy no-log", &mut quiet),
        ("root read signal", &mut root),
    ] {
        let result = controlled_cat(command, Path::new("/")).await;
        writeln!(
            std::io::stdout().lock(),
            "\nOMS_CAT_CONTROL {name} {result}"
        )
        .unwrap();
    }
    // An unused sibling of the exact private fixture, not a system path.
    // No untrusted quote, escape, or newline can enter the deny expression.
    let sibling = cat.parent().unwrap().join("oms-unused-negative-root-probe");
    let negative = sibling.to_str().filter(|path| {
        !path
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\\'))
            && sibling
                .symlink_metadata()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    });
    let result = if let Some(path) = negative {
        let deny = signal_on_read(&strict, path);
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.args(["-p", &deny]).arg(&cat);
        controlled_cat(&mut command, Path::new("/")).await
    } else {
        "unavailable"
    };
    writeln!(
        std::io::stdout().lock(),
        "\nOMS_CAT_CONTROL negative read signal {result}"
    )
    .unwrap();
    // Only cwd differs from stock strict. Do not add any grant, use arbitrary
    // cwd input, or change the mandatory production descriptor/LSP tests.
    let result = if let Some(cwd) = admitted_runtime_cwd(&strict) {
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.args(["-p", &strict]).arg(&cat);
        controlled_cat(&mut command, cwd).await
    } else {
        "unavailable"
    };
    writeln!(
        std::io::stdout().lock(),
        "\nOMS_CAT_CONTROL strict runtime cwd {result}"
    )
    .unwrap();
}

// An exact, already-granted platform directory on the sealed system volume.
// Refuse unknown layouts, symlink redirections and mutable installations.
// This selector belongs only to the copied-cat failure worker.
fn admitted_runtime_cwd(profile: &str) -> Option<&'static Path> {
    let dir = Path::new("/System/Library/Frameworks/CoreFoundation.framework");
    const GRANT: &str = r#"(allow file-read* file-map-executable (subpath "/System/Library/Frameworks/CoreFoundation.framework"))"#;
    (profile.lines().any(|line| line == GRANT)
        && dir.is_dir()
        && dir.canonicalize().is_ok_and(|actual| actual == dir)
        && crate::sandbox::trusted_compiler_resource(dir))
    .then_some(dir)
}

fn signal_on_read(strict: &str, literal: &str) -> String {
    format!("{strict}\n(deny file-read-data (literal \"{literal}\") (with send-signal SIGKILL))\n")
}

async fn controlled_cat(command: &mut Command, cwd: &Path) -> &'static str {
    use std::os::unix::process::ExitStatusExt as _;
    let Ok(mut child) = command
        .env_clear()
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return "io-error";
    };
    let result = tokio::time::timeout(Duration::from_millis(800), async {
        let mut input = child.stdin.take().unwrap();
        let sent = input.write_all(b"A").await.is_ok();
        drop(input);
        let mut output = Vec::new();
        let read = child
            .stdout
            .take()
            .unwrap()
            .take(2)
            .read_to_end(&mut output)
            .await
            .is_ok();
        let status = child.wait().await?;
        // Even a fast-aborting child can close stdin before the write.
        // Keep its exit signal rather than replacing it with generic I/O.
        Ok::<_, std::io::Error>((sent && read && output == b"A", status))
    })
    .await;
    match result {
        Ok(Ok((true, status))) if status.success() => "pass",
        Ok(Ok((_, status))) if status.signal() == Some(libc::SIGABRT) => "abort",
        Ok(Ok((_, status))) if status.signal() == Some(libc::SIGKILL) => "killed",
        Ok(Ok(_)) => "failed",
        Ok(Err(_)) => {
            if stop_and_reap(&mut child).await {
                "io-error"
            } else {
                "cleanup-incomplete"
            }
        }
        Err(_) => {
            if stop_and_reap(&mut child).await {
                "timeout"
            } else {
                "cleanup-incomplete"
            }
        }
    }
}

#[tokio::test]
async fn control_timeout_stops_and_reaps_inert_child() {
    // The fixed platform sleep process provides a bounded no-output
    // controller; it is never run by the production diagnostic launcher.
    let mut command = Command::new("/bin/sleep");
    command.arg("3");
    assert_eq!(
        controlled_cat(&mut command, Path::new("/")).await,
        "timeout"
    );
}

#[test]
fn fixture_denials_only_expose_owned_pid_operations_and_fixed_platform_labels() {
    let raw = "kernel: (Sandbox) Sandbox: cat(42) deny(1) file-read-data /usr/lib/dyld
\
sandboxd: Sandbox: sandbox-exec(43) deny(1) mach-lookup com.apple.securityd
\
kernel: Sandbox: sandbox-exec(42) deny(1) file-read-data /
\
kernel: Sandbox: cat(42) deny(1) file-read-data /
\
kernel: Sandbox: cat(420) deny(1) file-read-data /usr/lib/unrelated
\
kernel: Sandbox: cat(42) deny(1) file-read-data /Users/private/token
\
kernel: Sandbox: cat(42) deny(1) file-read-data /System/Library/../private/token
\
kernel: Sandbox: cat(42) deny(1) file-read-data /usr/lib/private-token
\
kernel: Sandbox: cat(42) deny(1) file-read-data /System/Volumes/Preboot/Cryptexes/OS/System/Library/private-token
\
kernel: Sandbox: cat(42) deny(1) mach-lookup com.apple.private-token
\
kernel: Sandbox: cat(42) deny(1) sysctl-read kern.private-token
\
kernel: Sandbox: cat(42) deny(1) file-read-data /usr/lib/dyld
\
kernel: Sandbox: cat(42) deny(1) irrelevant-private-token
\
kernel: Sandbox: cat(42) deny(1) file-read-metadata /private/temp/cat
\
kernel: Sandbox: cat(43) deny(x) invalid-unique
";
    let output = sanitized_denials(raw, &markers(&[42, 43]), Path::new("/private/temp/cat"));
    assert_eq!(
        output,
        [
            "fixture file-read-data /usr/lib/dyld",
            "launcher mach-lookup com.apple.securityd",
            "launcher file-read-data /",
            "fixture file-read-data /",
            "fixture file-read-data <other target>",
            "fixture file-read-data <platform library subtree>",
            "fixture file-read-data <system library subtree>",
            "fixture file-read-data <platform preboot library subtree>",
            "fixture mach-lookup <other target>",
            "fixture sysctl-read <other target>",
            "fixture file-read-metadata <fixture executable>"
        ]
    );
    assert!(!output.join(" ").contains("private-token"));
}

#[test]
fn controls_accept_only_fixed_outcome_labels() {
    let raw = "OMS_CAT_CONTROL plain pass
OMS_CAT_CONTROL stock strict private-token
OMS_CAT_CONTROL stock strict abort
OMS_CAT_CONTROL same-policy no-log failed exit=42 signal=6
OMS_CAT_CONTROL arbitrary pass
OMS_CAT_CONTROL same-policy no-log timeout
OMS_CAT_CONTROL root read signal killed
OMS_CAT_CONTROL negative read signal private-token
OMS_CAT_CONTROL negative read signal abort
OMS_CAT_CONTROL strict runtime cwd private-token
OMS_CAT_CONTROL strict runtime cwd abort
OMS_CAT_CONTROL plain pass
";
    assert_eq!(
        control_labels(raw),
        [
            "plain pass",
            "stock strict abort",
            "same-policy no-log timeout",
            "root read signal killed",
            "negative read signal abort",
            "strict runtime cwd abort"
        ]
    );
}

#[test]
fn runtime_cwd_control_requires_an_existing_exact_grant() {
    assert!(admitted_runtime_cwd("(version 1)\n(deny default)\n").is_none());
    assert!(admitted_runtime_cwd(r#"(allow file-read* (subpath "/"))"#).is_none());
}

#[test]
fn root_signal_control_never_adds_an_allow() {
    let base = "(version 1)\n(deny default)\n";
    assert_eq!(
        signal_on_read(base, "/"),
        "(version 1)\n(deny default)\n\n(deny file-read-data (literal \"/\") (with send-signal SIGKILL))\n"
    );
}
