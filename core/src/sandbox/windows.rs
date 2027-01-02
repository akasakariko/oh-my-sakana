//! Windows backend: the policy's path rules as a Microsoft eXecution Container
//! (MXC) ProcessContainer request, run through the `mxc-sdk` crate.
//!
//! ProcessContainer grants by allow-list: a confined process reads only what
//! the request grants, plus the system folders Windows opens to every
//! AppContainer, and an explicit denial wins over any grant. MXC starts the
//! process itself, so a confined command comes from [`spawn`], not from
//! `sandbox::command`.
//!
//! Path-based restrictions must remain attached to the same directories for
//! the whole command. Hold writable ancestors without delete sharing while
//! the container lives (microsoft/mxc #1794 and #1822).
//!
//! One gap against macOS stays: a ruled path whose parent is missing or is a
//! file fails the whole launch, so the rule moves up to that ancestor. A
//! missing trap or secret is denied at its nearest missing ancestor (no
//! command can create `.agents` at all while `.agents/skills` is a trap), and
//! the `.git` file of a linked worktree is read-only as a whole.
//!
//! The child starts from this process's environment, without the provider API
//! keys: ProcessContainer would otherwise give it the user's default one.
//! No temp folder is granted: Windows points the container's `TEMP` and `TMP`
//! at a folder of its own, which MXC removes when the container ends.
//! (`std::env::temp_dir()` follows `TMP`, so granting it would let that
//! variable widen the sandbox.)

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context as _;
use mxc_sdk::v1::{
    self, configs::ProcessContainerConfig, ContainerRequest, Containment, FilesystemPolicy,
    MxcProcess, NetworkAction, NetworkEgressPolicy, NetworkIngressPolicy, NetworkPolicy,
    SpawnOptions, UiPolicy,
};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use super::Warning;
mod shell;
// Reuse the exact existing native storage primitive in the diagnostic
// qualification only; no updater actions or production code are selected.
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../cli/src/update/managed_windows_fs.rs"]
mod diagnostic_pinned_fs;
use crate::policy::{name_folded, Hidden, Policy};
use crate::providers;
pub use shell::powershell_prefix;

/// Why shell commands are refused here; `None` where every rule holds.
pub fn warning(policy: &Policy) -> Option<Warning> {
    if policy.is_unrestricted() {
        return None;
    }
    probe().err().map(|e| Warning::NoShell(e.clone()))
}

/// The backend confining `policy` on this host, or why it cannot.
pub fn name(_policy: &Policy) -> anyhow::Result<String> {
    let tier = probe().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(format!("MXC ProcessContainer ({tier})"))
}

/// MXC starts confined processes itself: they come from [`spawn`].
pub fn confine(
    _policy: &Policy,
    home: Option<&Path>,
    _cwd: &Path,
    program: &str,
) -> anyhow::Result<tokio::process::Command> {
    // This constructor never starts a Windows process. Report missing
    // profile context consistently with the real MXC launcher first.
    super::confined_credential_home(home)?;
    anyhow::bail!(
        "cannot run {program} from a Command: on Windows the sandbox (MXC) starts confined \
         processes itself; refusing to run unsandboxed (use Full Access to run unconfined)"
    )
}

/// PowerShell, started as the `powershell` tool starts it, run confined to
/// `policy` in `cwd`, as `sandbox::backend` proves a backend.
pub async fn prove(policy: &Policy, cwd: &Path) -> anyhow::Result<()> {
    if policy.is_unrestricted() {
        return Ok(());
    }
    let line = format!("{} -Command exit 0", powershell_prefix()?);
    let mut child = spawn(policy, dirs::home_dir().as_deref(), cwd, &line)?;
    let code = child.wait().await.context("powershell.exe")?;
    anyhow::ensure!(
        code == 0,
        "sandboxed `powershell.exe` failed: exit code {code}"
    );
    Ok(())
}

/// A command running in its container. Dropping it kills everything the
/// command started, then lets its folders be renamed again.
pub struct Sandboxed {
    process: MxcProcess,
    stdout: Option<tokio::fs::File>,
    stderr: Option<tokio::fs::File>,
    /// Released after `process`: fields drop in order.
    _held: Vec<OwnedHandle>,
}

impl Sandboxed {
    pub fn take_stdout(&mut self) -> Option<tokio::fs::File> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<tokio::fs::File> {
        self.stderr.take()
    }

    /// The exit code, once the command has exited. MXC only waits blocking,
    /// so this polls, and a cancelled wait leaves the command to `Drop`.
    ///
    /// Then MXC's own wait ends what the command left running in the
    /// background, which would otherwise hold the pipes open; read them
    /// alongside this. The command has exited, so that wait does not block on
    /// it.
    pub async fn wait(&mut self) -> std::io::Result<i32> {
        while self.process.try_wait()?.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        match self.process.wait()? {
            v1::WaitResult::Exited(code) => Ok(code),
            // The request sets no timeout.
            outcome => Err(std::io::Error::other(format!(
                "the sandbox (MXC) ended the command: {outcome:?}"
            ))),
        }
    }
}

/// `command_line` confined to `policy`, started in `cwd`, with empty stdin.
pub fn spawn(
    policy: &Policy,
    home: Option<&Path>,
    cwd: &Path,
    command_line: &str,
) -> anyhow::Result<Sandboxed> {
    let environment = std::env::vars_os()
        .filter(|(key, _)| {
            !providers::api_key_envs()
                .iter()
                .any(|hidden| key.eq_ignore_ascii_case(hidden))
        })
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let (child, stdin) = spawn_with_environment(policy, home, cwd, command_line, environment)?;
    // The existing shell is noninteractive: EOF, never an open pipe.
    drop(stdin);
    Ok(child)
}

/// Both supported Windows modes launch an explicitly native executable. Rust
/// otherwise delegates batch files to cmd.exe. Supply an exact .exe suffix
/// even for bare cargo/go so PATHEXT cannot select a script instead.
pub(super) fn verified_program(program: &str) -> anyhow::Result<String> {
    let normalized = program.replace('\\', "/");
    let raw = normalized.as_bytes();
    let rest = if raw.len() >= 2 && raw[0].is_ascii_alphabetic() && raw[1] == b':' {
        &normalized[2..]
    } else {
        &normalized
    };
    anyhow::ensure!(
        !normalized.starts_with("//")
            && !rest.contains(':')
            && !rest.chars().any(|ch| ch.is_control() || ch == '"'),
        "verification requires a local native executable"
    );
    let name = rest.rsplit('/').next().unwrap_or_default();
    anyhow::ensure!(
        !name.is_empty() && !name.ends_with(['.', ' ']),
        "invalid verifier executable"
    );
    if !name.contains('.') {
        return Ok(format!("{program}.exe"));
    }
    anyhow::ensure!(
        name.len() > 4
            && std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
        "verification requires a native .exe executable"
    );
    Ok(program.to_owned())
}

/// MXC returns a handle to the requested argv process. No intervening shell,
/// and no attempt to replace unavailable MXC with a bare Windows process.
pub(super) async fn verified_exit(
    policy: &Policy,
    cwd: &Path,
    argv: &[&str],
) -> anyhow::Result<i32> {
    let (program, args) = argv.split_first().context("no Windows verifier selected")?;
    let program = verified_program(program)?;
    let mut line = String::new();
    for word in std::iter::once(program.as_str()).chain(args.iter().copied()) {
        if !line.is_empty() {
            line.push(' ');
        }
        push_argv(&mut line, word);
    }
    let mut child = spawn(policy, dirs::home_dir().as_deref(), cwd, &line)?;
    let drain = async |pipe: Option<tokio::fs::File>| -> std::io::Result<()> {
        if let Some(mut pipe) = pipe {
            tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
        }
        Ok(())
    };
    let out = child.take_stdout();
    let err = child.take_stderr();
    let (status, (), ()) = tokio::try_join!(child.wait(), drain(out), drain(err))?;
    Ok(status)
}

/// A pipe server gets the same containment and filesystem/network rules as
/// the shell. Its input is retained for the configured protocol peer, not a
/// terminal. No inherited user environment or shell command string is used.
pub fn mcp_stdio(
    policy: &Policy,
    cwd: &Path,
    program: &Path,
    args: &[String],
) -> anyhow::Result<(Sandboxed, tokio::fs::File)> {
    mcp_stdio_at_home(policy, dirs::home_dir().as_deref(), cwd, program, args)
}

fn mcp_stdio_at_home(
    policy: &Policy,
    home: Option<&Path>,
    cwd: &Path,
    program: &Path,
    args: &[String],
) -> anyhow::Result<(Sandboxed, tokio::fs::File)> {
    // Diagnose the policy context before asking the host for launch data.
    // The shared MXC spawn path validates it again before confining a child.
    let home = super::confined_credential_home(home)?;
    let program = program.to_str().context("invalid executable name")?;
    anyhow::ensure!(!program.contains('"'), "invalid executable name");
    let mut line = format!(r#""{program}""#);
    for arg in args {
        line.push(' ');
        push_argv(&mut line, arg);
    }
    anyhow::ensure!(
        line.encode_utf16().count() < 32767,
        "server command too long"
    );
    let environment = mcp_environment()?;
    let (child, stdin) = spawn_with_environment(policy, Some(home), cwd, &line, environment)?;
    Ok((child, stdin.context("stdio server input unavailable")?))
}

/// ProcessContainer requires SYSTEMROOT and LOCALAPPDATA when a caller
/// supplies its own complete block. Resolve the two directory names from the
/// OS, not from the process's environment. Do not grant either path.
fn mcp_environment() -> anyhow::Result<Vec<(String, String)>> {
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

    let mut buf = [0u16; 512];
    // SAFETY: the actual buffer length is passed to the Windows API.
    let len = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    anyhow::ensure!(len != 0 && len < buf.len(), "system directory unavailable");
    let root = OsString::from_wide(&buf[..len]);
    let local = dirs::data_local_dir().context("local application directory unavailable")?;
    Ok(vec![
        (
            "SYSTEMROOT".to_owned(),
            root.into_string()
                .map_err(|_| anyhow::anyhow!("invalid system directory"))?,
        ),
        (
            "LOCALAPPDATA".to_owned(),
            local
                .to_str()
                .context("invalid local application directory")?
                .to_owned(),
        ),
    ])
}

/// Quote a single native Windows argument, including empty arguments, embedded
/// quotes and runs of backslashes. There is no intervening command shell.
fn push_argv(line: &mut String, arg: &str) {
    line.push('"');
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
        } else {
            let count = if ch == '"' { 2 * slashes + 1 } else { slashes };
            line.extend(std::iter::repeat_n('\\', count));
            line.push(ch);
            slashes = 0;
        }
    }
    line.extend(std::iter::repeat_n('\\', 2 * slashes));
    line.push('"');
}

fn spawn_with_environment(
    policy: &Policy,
    home: Option<&Path>,
    cwd: &Path,
    command_line: &str,
    environment: Vec<(String, String)>,
) -> anyhow::Result<(Sandboxed, Option<tokio::fs::File>)> {
    let home = Some(super::confined_credential_home(home)?);
    probe().map_err(|e| anyhow::anyhow!("refusing to run unsandboxed: {e}"))?;
    // MXC would start the command in System32 instead, and report success.
    anyhow::ensure!(
        cwd.is_dir(),
        "the working directory {} is not a folder",
        cwd.display()
    );
    // Before the request reads what exists: a folder held now stays put.
    let held = hold_against_rename(policy, home).context("refusing to run")?;
    let request = request(policy, home, cwd, command_line, environment);
    let mut process = v1::spawn(request, SpawnOptions::default()).map_err(|e| {
        anyhow::anyhow!("cannot start the sandbox (MXC); refusing to run unsandboxed: {e}")
    })?;
    let stdio = process
        .take_native_stdio()
        .context("take the sandbox's pipes")?
        .context("the sandbox (MXC) gave the command no pipes")?;
    let file = |pipe: Option<OwnedHandle>| {
        pipe.map(|pipe| tokio::fs::File::from_std(std::fs::File::from(pipe)))
    };
    Ok((
        Sandboxed {
            stdout: file(stdio.stdout),
            stderr: file(stdio.stderr),
            process,
            _held: held,
        },
        file(stdio.stdin),
    ))
}

/// The three path lists of the request enforcing `policy`.
#[derive(Debug, Default)]
struct PathRules {
    writable: BTreeSet<PathBuf>,
    readable: BTreeSet<PathBuf>,
    denied: BTreeSet<PathBuf>,
}

fn path_rules(policy: &Policy, home: Option<&Path>) -> PathRules {
    let mut rules = PathRules::default();
    match policy.writable_paths() {
        None => rules.writable.extend(drives()),
        // `ALWAYS_WRITABLE` names POSIX folders; the container's own temp
        // folder needs no grant.
        Some(paths) => rules
            .writable
            .extend(paths.into_iter().filter(|path| path.is_absolute())),
    }
    match policy.hidden(home) {
        None => rules.readable.extend(drives()),
        Some(Hidden::Home { except, .. }) => rules.readable.extend(except),
        Some(Hidden::Everything) => {}
    }
    for path in policy.protected_paths() {
        // An existing file in place of a folder (`.git` in a linked worktree)
        // is the trap itself: readable, so git still finds the repository.
        let at = ruled_at(&path);
        if std::fs::symlink_metadata(&at).is_ok() {
            rules.readable.insert(at);
        } else {
            rules.denied.insert(at);
        }
    }
    rules
        .denied
        .extend(policy.secret_paths(home).iter().map(|path| ruled_at(path)));
    // Trap and secret paths are joined with `/`; ProcessContainer wants `\`.
    let native = |set: &BTreeSet<PathBuf>| set.iter().map(|path| native(path)).collect();
    PathRules {
        writable: native(&rules.writable),
        readable: native(&rules.readable),
        denied: native(&rules.denied),
    }
}

/// The ProcessContainer request enforcing `policy`.
fn request(
    policy: &Policy,
    home: Option<&Path>,
    cwd: &Path,
    command_line: &str,
    environment: Vec<(String, String)>,
) -> ContainerRequest {
    let rules = path_rules(policy, home);
    let strings = |set: BTreeSet<PathBuf>| set.iter().map(|p| p.display().to_string()).collect();
    let action = if policy.allows_network() {
        NetworkAction::Allow
    } else {
        NetworkAction::Deny
    };
    let mut request = ContainerRequest::new(command_line);
    request.containment = Containment::ProcessContainer(ProcessContainerConfig::default());
    request.working_directory = Some(native(cwd).display().to_string());
    request.environment = Some(environment);
    request.filesystem = Some(FilesystemPolicy {
        readwrite_paths: strings(rules.writable),
        readonly_paths: strings(rules.readable),
        denied_paths: strings(rules.denied),
        ..FilesystemPolicy::default()
    });
    // Console programs need Win32k to start (user32 fails to initialize
    // without it); clipboard, input injection and desktops stay closed.
    request.ui = Some(UiPolicy {
        disable: false,
        ..UiPolicy::default()
    });
    request.network = Some(NetworkPolicy {
        egress: Some(NetworkEgressPolicy {
            default: Some(action),
            ..NetworkEgressPolicy::default()
        }),
        ingress: Some(NetworkIngressPolicy {
            default: Some(action),
            host_loopback: Some(action),
        }),
        ..NetworkPolicy::default()
    });
    request
}

/// The folders a command could rename to move a trap or secret out from
/// under its rule: those strictly inside a writable root and strictly above
/// the ruled path. A root itself cannot be renamed from inside (its parent is
/// not writable), and a ruled path cannot be renamed at all.
fn movable_ancestors(policy: &Policy, home: Option<&Path>) -> BTreeSet<PathBuf> {
    // The roots the request grants, so the two cannot drift apart.
    let roots: Vec<PathBuf> = path_rules(policy, home)
        .writable
        .iter()
        .map(|root| name_folded(root))
        .collect();
    let ruled = policy
        .protected_paths()
        .into_iter()
        .chain(policy.secret_paths(home));
    let mut movable = BTreeSet::new();
    for path in ruled {
        let ruled = native(&ruled_at(&path));
        for ancestor in ruled.ancestors().skip(1) {
            let folded = name_folded(ancestor);
            if roots
                .iter()
                .any(|root| folded.starts_with(root) && folded != *root)
            {
                movable.insert(ancestor.to_owned());
            }
        }
    }
    movable
}

/// Each of [`movable_ancestors`] open without delete sharing, so no process
/// can rename or move it until the handles close. A folder missing now is
/// skipped: what replaces it is not where the rules point.
fn hold_against_rename(policy: &Policy, home: Option<&Path>) -> anyhow::Result<Vec<OwnedHandle>> {
    let mut held = Vec::new();
    for folder in movable_ancestors(policy, home) {
        let wide: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
        // List-directory access, not only attributes: sharing is not checked
        // against a handle that can neither read, write nor delete.
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                continue;
            }
            return Err(error)
                .with_context(|| format!("cannot hold {} against renaming", folder.display()));
        }
        // SAFETY: a valid handle that nothing else owns.
        held.push(unsafe { OwnedHandle::from_raw_handle(handle) });
    }
    Ok(held)
}

/// Every present drive root (`C:\`, `D:\`, ...).
fn drives() -> impl Iterator<Item = PathBuf> {
    ('A'..='Z')
        .map(|drive| PathBuf::from(format!(r"{drive}:\")))
        .filter(|root| root.is_dir())
}

/// `path` as Windows programs take it: `\` separators, and a verbatim prefix
/// (`\\?\C:\dir`, what `canonicalize` returns) written plainly (`C:\dir`);
/// `cmd.exe` cannot start in a verbatim folder.
fn native(path: &Path) -> PathBuf {
    let mut components = path.components();
    let Some(first) = components.next() else {
        return PathBuf::new();
    };
    let mut native = match first {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", char::from(drive))),
            Prefix::VerbatimUNC(server, share) => {
                let mut unc = OsString::from(r"\\");
                unc.push(server);
                unc.push(r"\");
                unc.push(share);
                PathBuf::from(unc)
            }
            Prefix::Verbatim(_) | Prefix::DeviceNS(_) | Prefix::UNC(..) | Prefix::Disk(_) => {
                PathBuf::from(prefix.as_os_str())
            }
        },
        Component::RootDir | Component::CurDir | Component::ParentDir | Component::Normal(_) => {
            PathBuf::from(first.as_os_str())
        }
    };
    native.extend(components);
    native
}

/// Where a rule for `path` can stand: `path` itself under an existing
/// folder, else its nearest ancestor that is under one. ProcessContainer
/// refuses to start when a ruled path's parent is missing or is a file, so
/// that ancestor is either missing (nothing lies under it yet) or a file
/// (nothing can).
fn ruled_at(path: &Path) -> PathBuf {
    let mut at = path;
    while let Some(parent) = at.parent() {
        if std::fs::metadata(parent).is_ok_and(|meta| meta.is_dir()) {
            break;
        }
        at = parent;
    }
    at.to_owned()
}

/// The ProcessContainer tier this host enforces, asked of MXC once.
fn probe() -> Result<&'static str, &'static String> {
    static PROBE: OnceLock<Result<&'static str, String>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            reports_nothing()?;
            let report = v1::probe(None).map_err(|e| format!("MXC cannot probe this host: {e}"))?;
            let tier = report.tier.unwrap_or_default();
            // The other tier rewrites the ACLs of the user's own files.
            if tier != "base-container" {
                return Err(format!(
                    "this Windows has no BaseContainer (MXC tier `{tier}`); \
                     Windows 11 24H2 26100.9278 or later is needed"
                ));
            }
            if !report.probes.base_container_supports_deny_paths {
                return Err("this Windows cannot deny paths to a container".to_owned());
            }
            Ok(tier)
        })
        .as_ref()
        .map(|tier| *tier)
}

/// Refuses an `mxc-sdk` build that would report usage to Microsoft.
///
/// A release build of `mxc-sdk` on Windows links Microsoft's telemetry
/// component and sends its "Required" diagnostics through Windows' own
/// diagnostic pipeline, whatever the request, consent or policy says. Only a
/// build with `MXC_TELEMETRY_COMPONENT_PATH` set empty is exempt, as the
/// repository's `.cargo/config.toml` sets it. OMS sends no MXC usage
/// telemetry, so MXC is never used from a build that could.
fn reports_nothing() -> Result<(), String> {
    use mxc_sdk::mxc_telemetry::{IS_UTC_ROUTED, REQUIRED_COLLECTION_ELIGIBLE};
    if IS_UTC_ROUTED || REQUIRED_COLLECTION_ELIGIBLE {
        return Err(
            "this build's MXC would report usage to Microsoft; rebuild with \
                    MXC_TELEMETRY_COMPONENT_PATH set to an empty value"
                .to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use tokio::io::AsyncReadExt as _;

    use super::*;
    use crate::policy::{ReadMode, WriteMode};

    /// How the request spells `path`: its components joined with backslashes.
    fn spelled(path: &Path) -> PathBuf {
        native(path)
    }

    #[test]
    fn workspace_write_grants_the_workspace_and_reads_the_drives() {
        let ws = tempfile::tempdir().unwrap();
        let rules = path_rules(
            &Policy::workspace_write([ws.path().to_owned()]),
            Some(ws.path()),
        );
        assert!(rules.writable.contains(&spelled(ws.path())), "{rules:?}");
        // Temp is granted per command, never as a whole.
        assert!(
            !rules.writable.contains(&spelled(&std::env::temp_dir())),
            "{rules:?}"
        );
        assert!(
            rules.writable.iter().all(|path| path.is_absolute()),
            "{rules:?}"
        );
        assert!(rules.readable.contains(Path::new(r"C:\")), "{rules:?}");
    }

    #[test]
    fn workspace_read_mode_reads_only_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let policy = Policy::new(
            ReadMode::Workspace,
            WriteMode::Denied,
            [ws.path().to_owned()],
        );
        let rules = path_rules(&policy, Some(Path::new(r"C:\Users\u")));
        assert_eq!(rules.readable, BTreeSet::from([spelled(ws.path())]));
        assert!(rules.writable.is_empty(), "{rules:?}");
    }

    #[test]
    fn missing_traps_and_secrets_are_denied_at_their_nearest_missing_ancestor() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
        let rules = path_rules(
            &Policy::workspace_write([ws.path().to_owned()]),
            Some(ws.path()),
        );
        let at = |sub: &str| spelled(&ws.path().join(sub));
        assert!(rules.readable.contains(&at(r".git\hooks")), "{rules:?}");
        for denied in [r".git\config", ".cargo", ".agents", ".aws", ".config"] {
            assert!(rules.denied.contains(&at(denied)), "{denied}: {rules:?}");
        }
        assert!(
            !rules.denied.contains(&at(r".cargo\config.toml")),
            "{rules:?}"
        );
    }

    #[test]
    fn windows_credential_floor_rejects_invalid_home_before_launch() {
        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let plain = cwd.join("ordinary.txt");
        std::fs::write(&plain, []).unwrap();
        let policy = Policy::workspace_write([cwd.clone()]);
        for invalid in [None, Some(Path::new("relative")), Some(plain.as_path())] {
            let shell = spawn_with_environment(&policy, invalid, &cwd, "unused", Vec::new()).err();
            let stdio = mcp_stdio_at_home(&policy, invalid, &cwd, &plain, &[]).err();
            for err in [shell, stdio] {
                let err = err.expect("invalid context must not produce a process");
                assert!(err.to_string().contains("absolute home directory"));
            }
        }
    }

    #[test]
    fn windows_credential_floor_rules() {
        let profile = tempfile::tempdir().unwrap();
        let home = profile.path();
        for dir in [".codex", ".config/Claude", ".local/share/opencode"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        let policy = Policy::workspace_write([home.to_owned()]);
        let rules = path_rules(&policy, Some(home));
        for name in [
            ".ssh",
            ".dsh",
            r".codex\auth.json",
            r".config\Claude\claude_desktop_config.json",
            r".local\share\opencode\opencode.db-wal",
            "oauth.json",
        ] {
            assert!(rules.denied.contains(&spelled(&home.join(name))), "{name}");
        }
    }

    #[test]
    fn a_file_in_place_of_a_folder_is_read_only_as_a_whole() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join(".git"), "gitdir: ../elsewhere").unwrap();
        let rules = path_rules(
            &Policy::workspace_write([ws.path().to_owned()]),
            Some(ws.path()),
        );
        let git = spelled(&ws.path().join(".git"));
        assert!(rules.readable.contains(&git), "{rules:?}");
        assert!(
            !rules
                .denied
                .iter()
                .chain(&rules.readable)
                .any(|path| path.starts_with(&git) && *path != git),
            "a rule under a file fails the launch: {rules:?}"
        );
    }

    #[test]
    fn verbatim_paths_are_written_plainly() {
        assert_eq!(native(Path::new(r"\\?\C:\a\b")), Path::new(r"C:\a\b"));
        assert_eq!(native(Path::new(r"\\?\C:\")), Path::new(r"C:\"));
        assert_eq!(
            native(Path::new(r"\\?\UNC\server\share\a")),
            Path::new(r"\\server\share\a")
        );
        assert_eq!(native(Path::new("C:/a/b")), Path::new(r"C:\a\b"));
    }

    #[test]
    fn network_follows_the_policy() {
        let ws = Policy::workspace_write([std::env::temp_dir()]);
        let egress = |policy: &Policy| {
            let request = request(policy, None, Path::new(r"C:\"), "x", Vec::new());
            request.network.unwrap().egress.unwrap().default.unwrap()
        };
        assert!(matches!(egress(&ws), NetworkAction::Deny));
        assert!(matches!(
            egress(&ws.allow_network(true)),
            NetworkAction::Allow
        ));
    }

    #[test]
    fn folders_above_ruled_paths_inside_writable_roots_are_held() {
        // Under home, where a real project lives.
        let outside_temp = |prefix| {
            tempfile::Builder::new()
                .prefix(prefix)
                .tempdir_in(dirs::home_dir().unwrap())
                .unwrap()
        };
        let ws = outside_temp("sakanacode_ws_");
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
        std::fs::create_dir_all(ws.path().join(".agents/skills")).unwrap();
        let movable = movable_ancestors(&Policy::workspace_write([ws.path().to_owned()]), None);
        let at = |sub: &str| spelled(&ws.path().join(sub));
        assert!(movable.contains(&at(".git")), "{movable:?}");
        assert!(movable.contains(&at(".agents")), "{movable:?}");
        // The root cannot be renamed from inside; nor can what is outside it.
        assert!(!movable.contains(&spelled(ws.path())), "{movable:?}");
        assert!(movable
            .iter()
            .all(|path| path.starts_with(spelled(ws.path()))));

        // Home as the workspace: the folders above nested secrets.
        let home = outside_temp("sakanacode_home_");
        std::fs::create_dir_all(home.path().join(".config/gh")).unwrap();
        let as_home = Policy::workspace_write([home.path().to_owned()]);
        let movable = movable_ancestors(&as_home, Some(home.path()));
        assert!(
            movable.contains(&spelled(&home.path().join(".config"))),
            "{movable:?}"
        );
        // A project under home holds nothing in home.
        let project = Policy::workspace_write([home.path().join("proj")]);
        assert!(movable_ancestors(&project, Some(home.path())).is_empty());
    }

    // What MXC enforces. Each skips with a note where this Windows lacks it.

    /// A workspace under a fake home, both under the real home like a project.
    struct Fixture {
        ws: tempfile::TempDir,
        home: tempfile::TempDir,
    }

    fn fixture() -> Option<Fixture> {
        if let Err(e) = probe() {
            eprintln!("skipped: {e}");
            return None;
        }
        let home_dir = dirs::home_dir().unwrap();
        let home = tempfile::Builder::new()
            .prefix("sakanacode_home_")
            .tempdir_in(&home_dir)
            .unwrap();
        let ws = tempfile::Builder::new()
            .prefix("sakanacode_ws_")
            .tempdir_in(home.path())
            .unwrap();
        Some(Fixture { ws, home })
    }

    #[test]
    fn stdio_environment_has_only_required_os_paths_and_quotes_literal_arguments() {
        let names: BTreeSet<_> = mcp_environment()
            .unwrap()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(
            names,
            BTreeSet::from(["SYSTEMROOT".to_owned(), "LOCALAPPDATA".to_owned()])
        );
        for (arg, expected) in [
            ("", "\"\""),
            ("two words", "\"two words\""),
            ("one\"two", "\"one\\\"two\""),
            (r"C:\end\", "\"C:\\end\\\\\""),
        ] {
            let mut quoted = String::new();
            push_argv(&mut quoted, arg);
            assert_eq!(quoted, expected);
        }
    }

    #[tokio::test]
    async fn advisor_verification_never_routes_batch_files_through_a_shell() {
        assert_eq!(verified_program("cargo").unwrap(), "cargo.exe");
        assert_eq!(verified_program("tool.EXE").unwrap(), "tool.EXE");
        for invalid in ["test.bat", "test.CmD", "test.cmd.", "tool:batch.exe", ""] {
            assert!(verified_program(invalid).is_err());
        }
        let work = tempfile::tempdir().unwrap();
        let where_exe =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\where.exe");
        for (query, expected) in [("where.exe", 0), ("oms249-no-such-native-program", 1)] {
            let token = tokio_util::sync::CancellationToken::new();
            assert_eq!(
                super::super::verification::run(
                    &Policy::full_access(),
                    work.path(),
                    [where_exe.to_str().unwrap(), query].into_iter(),
                    &token
                )
                .await
                .unwrap(),
                expected
            );
            token.cancel();
            assert!(super::super::verification::run(
                &Policy::full_access(),
                work.path(),
                [where_exe.to_str().unwrap(), query].into_iter(),
                &token
            )
            .await
            .is_err());
        }
        for name in ["example.bat", "example.cmd"] {
            let path = work.path().join(name);
            std::fs::write(&path, "@exit /b 7\r\n").unwrap();
            let program = path.to_str().unwrap();
            for policy in [
                Policy::full_access(),
                Policy::read_only([work.path().to_path_buf()]),
            ] {
                let token = tokio_util::sync::CancellationToken::new();
                assert!(super::super::verification::run(
                    &policy,
                    work.path(),
                    [program].into_iter(),
                    &token
                )
                .await
                .is_err());
            }
        }
    }

    #[tokio::test]
    async fn advisor_direct_mxc_exit_or_unavailable_no_shell_fallback() {
        let Some(f) = fixture() else {
            assert!(
                std::env::var_os("OMS_REQUIRE_LIVE_MXC").is_none(),
                "hosted verifier gate requires live MXC"
            );
            let cwd = std::env::current_dir().unwrap();
            let policy = Policy::read_only([cwd.clone()]);
            assert!(verified_exit(&policy, &cwd, &["where.exe", "where.exe"])
                .await
                .is_err());
            return;
        };
        let exe =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\where.exe");
        let exe = exe.to_str().unwrap();
        assert_eq!(
            verified_exit(&f.policy(), f.ws.path(), &[exe, "where.exe"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            verified_exit(&f.policy(), f.ws.path(), &[exe, "oms249-no-such-program"])
                .await
                .unwrap(),
            1
        );
        assert!(
            verified_exit(&f.policy(), f.ws.path(), &["oms249-no-such-program.exe"])
                .await
                .is_err()
        );
    }

    const DIAGNOSTIC_MARKER: &str = "OMS_DIAGNOSTIC_GRANT_FIXTURE";

    fn diagnostic_exact_marker(bytes: &[u8]) -> bool {
        bytes.strip_suffix(b"\r\n") == Some(DIAGNOSTIC_MARKER.as_bytes())
            || bytes.strip_suffix(b"\n") == Some(DIAGNOSTIC_MARKER.as_bytes())
    }

    // Accept only the observed English file-open failure for the intended
    // synthetic path. An ordinary no-match status alone is not evidence.
    // A localized or ambiguously formatted error must fail qualification.
    fn diagnostic_open_error(path: &Path, stderr: &[u8]) -> bool {
        const PREFIX: &[u8] = b"FINDSTR: Cannot open ";
        let Some(line) = stderr
            .strip_suffix(b"\r\n")
            .or_else(|| stderr.strip_suffix(b"\n"))
        else {
            return false;
        };
        let Some((prefix, target)) = line.split_at_checked(PREFIX.len()) else {
            return false;
        };
        let Some(expected) = path.to_str().filter(|s| s.is_ascii()) else {
            return false;
        };
        let target = target
            .strip_prefix(b"\"")
            .and_then(|target| target.strip_suffix(b"\""))
            .unwrap_or(target);
        prefix.eq_ignore_ascii_case(PREFIX) && target == expected.as_bytes()
    }

    fn diagnostic_evidence(
        label: &str,
        status: Option<i32>,
        stdout: &[u8],
        stderr: &[u8],
        path: &Path,
    ) {
        let marker_count = stdout
            .windows(DIAGNOSTIC_MARKER.len())
            .filter(|window| *window == DIAGNOSTIC_MARKER.as_bytes())
            .count();
        let open_error = b"FINDSTR: Cannot open";
        let english_open_error = stderr
            .windows(open_error.len())
            .any(|window| window.eq_ignore_ascii_case(open_error));
        let exact_open_error = diagnostic_open_error(path, stderr);
        eprintln!(
            "diagnostic findstr {label}: exit={status:?} stdout_bytes={} stderr_bytes={} \
             marker_count={marker_count} english_open_error={english_open_error} \
             exact_open_error={exact_open_error}",
            stdout.len(),
            stderr.len(),
        );
    }

    fn diagnostic_findstr_tail(path: &Path) -> String {
        let mut tail = String::new();
        for arg in ["/L", DIAGNOSTIC_MARKER, path.to_str().unwrap()] {
            if !tail.is_empty() {
                tail.push(' ');
            }
            push_argv(&mut tail, arg);
        }
        tail
    }

    // Independent fixed host controls, not a fallback. The only paths this
    // direct inert process receives are the synthetic approved and absent
    // leaf names, both under the canonical fixture asset directory.
    async fn diagnostic_host_controls(
        home: &Path,
        cwd: &Path,
        exe: &Path,
        environment: &[(String, String)],
    ) {
        use std::os::windows::process::CommandExt as _;
        use std::process::Stdio;
        for (label, leaf, present) in [
            ("host positive", "approved.txt", true),
            ("host missing", "missing.txt", false),
        ] {
            let path = home.join("diagnostic-assets").join(leaf);
            if present {
                assert!(path.canonicalize().is_ok_and(|actual| actual == path));
                assert!(path.is_file());
            } else {
                assert!(path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound));
            }
            let path = native(&path);
            let mut command = std::process::Command::new(exe);
            command
                .raw_arg(diagnostic_findstr_tail(&path))
                .current_dir(cwd)
                .env_clear()
                .envs(environment.iter().map(|(key, value)| (key, value)))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = tokio::process::Command::from(command)
                .kill_on_drop(true)
                .spawn()
                .expect("start fixed host findstr control");
            let mut out = child.stdout.take().unwrap().take(257);
            let mut err = child.stderr.take().unwrap().take(257);
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let result = tokio::time::timeout(Duration::from_secs(15), async {
                tokio::try_join!(
                    child.wait(),
                    out.read_to_end(&mut stdout),
                    err.read_to_end(&mut stderr),
                )
            })
            .await;
            drop(child);
            drop(out);
            drop(err);
            let (status, _, _) = result
                .expect("host findstr control timed out")
                .expect("host findstr control failed");
            // Reading one extra byte detects truncation before interpretation.
            assert!(
                stdout.len() <= 256 && stderr.len() <= 256,
                "host fixture output overflow"
            );
            diagnostic_evidence(label, status.code(), &stdout, &stderr, &path);
            if present {
                assert_eq!(status.code(), Some(0), "host fixture must match first");
                assert!(
                    diagnostic_exact_marker(&stdout),
                    "host fixture output mismatch"
                );
                assert!(stderr.is_empty(), "host fixture emitted unexpected stderr");
            } else {
                assert_eq!(status.code(), Some(1), "host missing-file exit mismatch");
                assert!(stdout.is_empty());
                assert!(
                    diagnostic_open_error(&path, &stderr),
                    "host open-error mismatch"
                );
            }
        }
    }

    async fn diagnostic_mxc_check(
        home: &Path,
        granted: Option<&Path>,
        path: &Path,
        enumerate_assets: bool,
    ) -> (i32, Vec<u8>, Vec<u8>) {
        let environment = mcp_environment().unwrap();
        let root = PathBuf::from(
            &environment
                .iter()
                .find(|(k, _)| k == "SYSTEMROOT")
                .unwrap()
                .1,
        );
        let cwd = root.join("System32");
        let exe = cwd.join("findstr.exe");
        let home = home.canonicalize().unwrap();
        let root = root.canonicalize().unwrap();
        assert!(!name_folded(&home).starts_with(name_folded(&root)));
        assert!(!name_folded(&root).starts_with(name_folded(&home)));
        let path = path.canonicalize().unwrap();
        assert!(path.starts_with(&home));
        let path = native(&path);
        let mut line = String::new();
        push_argv(&mut line, exe.to_str().unwrap());
        line.push(' ');
        line.push_str(&diagnostic_findstr_tail(&path));

        if granted.is_some_and(|p| p.canonicalize().is_ok_and(|p| native(&p) == path)) {
            assert!(path == native(&home.join("diagnostic-assets").join("approved.txt")));
            diagnostic_host_controls(&home, &cwd, &exe, &environment).await;
        }

        let mut req = request(&Policy::strict(), Some(&home), &cwd, &line, environment);
        let rules = req.filesystem.as_mut().unwrap();
        assert!(rules.readwrite_paths.is_empty());
        assert!(rules.readonly_paths.is_empty());
        if let Some(granted) = granted {
            let granted = granted.canonicalize().unwrap();
            assert!(granted.starts_with(home.join("diagnostic-assets")));
            assert!(granted.is_file());
            rules
                .readonly_paths
                .push(native(&granted).to_str().unwrap().to_owned());
        }

        // The second qualification grants metadata on the synthetic asset
        // parent only, not its file contents or any other directory.
        if enumerate_assets {
            let parent = home.join("diagnostic-assets").canonicalize().unwrap();
            assert!(parent == home.join("diagnostic-assets"));
            let mut filesystem = v1::configs::ProcessContainerFilesystem::default();
            filesystem
                .enumerate_paths
                .push(native(&parent).to_str().unwrap().to_owned());
            let mut config = ProcessContainerConfig::default();
            config.filesystem = Some(filesystem);
            req.containment = Containment::ProcessContainer(config);
        }

        // Fail closed if the requested capability or process is unavailable.
        let mut process = v1::spawn(req, SpawnOptions::default()).unwrap_or_else(|_| {
            panic!("MXC diagnostic qualification spawn unavailable (metadata={enumerate_assets})")
        });
        let pipes = process.take_native_stdio().unwrap().unwrap();
        drop(pipes.stdin);
        let file = |pipe: Option<OwnedHandle>| {
            pipe.map(|pipe| tokio::fs::File::from_std(std::fs::File::from(pipe)))
        };
        let mut child = Sandboxed {
            process,
            stdout: file(pipes.stdout),
            stderr: file(pipes.stderr),
            _held: Vec::new(),
        };
        let mut out = child.take_stdout().unwrap().take(257);
        let mut err = child.take_stderr().unwrap().take(257);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(
                child.wait(),
                out.read_to_end(&mut stdout),
                err.read_to_end(&mut stderr),
            )
        })
        .await;
        // Drop the owning container even when the wait or pipe read fails.
        drop(child);
        drop(out);
        drop(err);
        let (status, _, _) = result
            .expect("MXC fixture timed out")
            .expect("MXC fixture failed");
        // Neither stream may be a truncated prefix of a longer response.
        assert!(
            stdout.len() <= 256 && stderr.len() <= 256,
            "MXC fixture output overflow"
        );
        (status, stdout, stderr)
    }

    #[tokio::test]
    async fn diagnostic_mxc_exact_read_grant_does_not_expose_other_files() {
        qualify_diagnostic_mxc_read_grant(false).await;
    }

    #[tokio::test]
    async fn diagnostic_mxc_exact_read_grant_with_synthetic_parent_metadata() {
        qualify_diagnostic_mxc_read_grant(true).await;
    }

    async fn qualify_diagnostic_mxc_read_grant(enumerate_assets: bool) {
        let Some(f) = fixture() else {
            assert!(
                std::env::var_os("OMS_REQUIRE_LIVE_MXC").is_none(),
                "diagnostic grant qualification requires live MXC"
            );
            return;
        };

        let assets = f.home.path().join("diagnostic-assets");
        let private = f.home.path().join(".ssh");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::create_dir_all(&private).unwrap();
        let approved = assets.join("approved.txt");
        let sibling = assets.join("sibling.txt");
        let workspace = f.ws.path().join("source.txt");
        let secret = private.join("synthetic.txt");
        let content = format!("{DIAGNOSTIC_MARKER}\r\n");
        for path in [&approved, &sibling, &workspace, &secret] {
            std::fs::write(path, &content).unwrap();
            assert_eq!(std::fs::read_to_string(path).unwrap(), content);
        }

        eprintln!("diagnostic MXC qualification: synthetic_parent_metadata={enumerate_assets}");
        let (status, stdout, stderr) =
            diagnostic_mxc_check(f.home.path(), Some(&approved), &approved, enumerate_assets).await;
        let target = native(&approved.canonicalize().unwrap());
        diagnostic_evidence("MXC positive", Some(status), &stdout, &stderr, &target);
        assert_eq!(status, 0);
        assert!(
            diagnostic_exact_marker(&stdout),
            "MXC fixture output mismatch"
        );
        assert!(stderr.is_empty(), "MXC fixture emitted unexpected stderr");
        for (label, grant, path) in [
            ("MXC without grant", None, &approved),
            ("MXC sibling", Some(approved.as_path()), &sibling),
            ("MXC workspace", Some(approved.as_path()), &workspace),
            ("MXC synthetic secret", Some(approved.as_path()), &secret),
        ] {
            let (status, stdout, stderr) =
                diagnostic_mxc_check(f.home.path(), grant, path, enumerate_assets).await;
            let target = native(&path.canonicalize().unwrap());
            diagnostic_evidence(label, Some(status), &stdout, &stderr, &target);
            // All four files are present and have identical contents. Require
            // the calibrated open-error status, no stdout and exact target.
            assert_eq!(status, 1, "expected findstr file-open error");
            assert!(stdout.is_empty());
            assert!(
                diagnostic_open_error(&target, &stderr),
                "MXC open-error mismatch"
            );
        }
    }

    // This independent test must use the updater's already-reviewed pinned
    // storage primitive without converting its volume GUID to a DOS path.
    // Only the existing fixed System32 findstr fixture is executed.
    async fn diagnostic_guid_host_findstr(
        exe: &Path,
        cwd: &Path,
        environment: &[(String, String)],
        target: &Path,
    ) -> (Option<i32>, Vec<u8>, Vec<u8>) {
        use std::os::windows::process::CommandExt as _;
        use std::process::Stdio;
        let mut command = std::process::Command::new(exe);
        command
            .raw_arg(diagnostic_findstr_tail(target))
            .current_dir(cwd)
            .env_clear()
            .envs(environment.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .expect("start fixed GUID host control");
        let mut out = child.stdout.take().unwrap().take(257);
        let mut err = child.stderr.take().unwrap().take(257);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(
                child.wait(),
                out.read_to_end(&mut stdout),
                err.read_to_end(&mut stderr),
            )
        })
        .await;
        drop(child);
        drop(out);
        drop(err);
        let (status, _, _) = result
            .expect("GUID host control timed out")
            .expect("GUID host control failed");
        assert!(
            stdout.len() <= 256 && stderr.len() <= 256,
            "GUID host control output overflow"
        );
        (status.code(), stdout, stderr)
    }

    async fn diagnostic_guid_mxc_findstr(
        home: &Path,
        assets: &diagnostic_pinned_fs::PinnedDir,
        granted: Option<&Path>,
        target: &Path,
    ) -> (i32, Vec<u8>, Vec<u8>) {
        let environment = mcp_environment().unwrap();
        let root = PathBuf::from(
            &environment
                .iter()
                .find(|(k, _)| k == "SYSTEMROOT")
                .unwrap()
                .1,
        );
        let cwd = root.join("System32");
        let exe = cwd.join("findstr.exe");
        let mut line = String::new();
        push_argv(&mut line, exe.to_str().unwrap());
        line.push(' ');
        line.push_str(&diagnostic_findstr_tail(target));

        let mut req = request(&Policy::strict(), Some(home), &cwd, &line, environment);
        let rules = req.filesystem.as_mut().unwrap();
        assert!(rules.readwrite_paths.is_empty());
        assert!(rules.readonly_paths.is_empty());
        if let Some(granted) = granted {
            assert!(granted == assets.path().join("approved.txt"));
            // Do not canonicalize or call native(): these exact GUID names
            // are what the pinned storage primitive authenticated.
            rules
                .readonly_paths
                .push(granted.to_str().unwrap().to_owned());
        }
        let mut filesystem = v1::configs::ProcessContainerFilesystem::default();
        filesystem
            .enumerate_paths
            .push(assets.path().to_str().unwrap().to_owned());
        let mut config = ProcessContainerConfig::default();
        config.filesystem = Some(filesystem);
        req.containment = Containment::ProcessContainer(config);

        let mut process = v1::spawn(req, SpawnOptions::default())
            .unwrap_or_else(|_| panic!("exact GUID policy unavailable; no fallback"));
        let pipes = process.take_native_stdio().unwrap().unwrap();
        drop(pipes.stdin);
        let file = |pipe: Option<OwnedHandle>| {
            pipe.map(|pipe| tokio::fs::File::from_std(std::fs::File::from(pipe)))
        };
        let mut child = Sandboxed {
            process,
            stdout: file(pipes.stdout),
            stderr: file(pipes.stderr),
            _held: Vec::new(),
        };
        let mut out = child.take_stdout().unwrap().take(257);
        let mut err = child.take_stderr().unwrap().take(257);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(
                child.wait(),
                out.read_to_end(&mut stdout),
                err.read_to_end(&mut stderr),
            )
        })
        .await;
        drop(child);
        drop(out);
        drop(err);
        let (status, _, _) = result
            .expect("GUID MXC fixture timed out")
            .expect("GUID MXC fixture failed");
        assert!(
            stdout.len() <= 256 && stderr.len() <= 256,
            "GUID MXC fixture output overflow"
        );
        (status, stdout, stderr)
    }

    // FINDSTR may prefix its one matching line with a filename. Accept
    // only the original GUID spelling followed by a colon and the exact
    // marker, or the exact marker alone. Never accept a normalized alias.
    fn diagnostic_guid_marker_shape(target: &Path, stdout: &[u8]) -> (bool, bool) {
        let Some(target) = target
            .to_str()
            .filter(|s| s.is_ascii() && s.starts_with(r"\\?\Volume{"))
        else {
            return (false, false);
        };
        let marker_only = diagnostic_exact_marker(stdout);
        let exact_prefix = stdout
            .strip_prefix(target.as_bytes())
            .and_then(|rest| rest.strip_prefix(b":"))
            .is_some_and(diagnostic_exact_marker);
        (marker_only, exact_prefix)
    }

    fn diagnostic_guid_positive_shape(label: &str, target: &Path, stdout: &[u8]) -> (bool, bool) {
        let shape = diagnostic_guid_marker_shape(target, stdout);
        eprintln!(
            "diagnostic findstr {label}: marker_only={} exact_guid_prefix={}",
            shape.0, shape.1
        );
        assert_ne!(shape, (false, false), "unexpected GUID fixture output shape");
        shape
    }

    async fn diagnostic_guid_host_calibration(approved: &Path, absent: &Path) -> (bool, bool) {
        let environment = mcp_environment().unwrap();
        let root = PathBuf::from(
            &environment
                .iter()
                .find(|(k, _)| k == "SYSTEMROOT")
                .unwrap()
                .1,
        );
        let cwd = root.join("System32");
        let exe = cwd.join("findstr.exe");
        let (status, stdout, stderr) =
            diagnostic_guid_host_findstr(&exe, &cwd, &environment, approved).await;
        diagnostic_evidence("GUID host positive", status, &stdout, &stderr, approved);
        assert_eq!(status, Some(0));
        assert!(stderr.is_empty());
        let shape = diagnostic_guid_positive_shape("GUID host positive", approved, &stdout);

        let (status, stdout, stderr) =
            diagnostic_guid_host_findstr(&exe, &cwd, &environment, absent).await;
        diagnostic_evidence("GUID host missing", status, &stdout, &stderr, absent);
        assert_eq!(status, Some(1));
        assert!(stdout.is_empty());
        assert!(diagnostic_open_error(absent, &stderr));
        shape
    }

    #[test]
    fn diagnostic_guid_marker_shape_requires_exact_line_and_spelling() {
        let path = Path::new(r"\\?\Volume{00000000-0000-0000-0000-000000000001}\approved.txt");
        let line = format!("{DIAGNOSTIC_MARKER}\r\n");
        let prefixed = format!("{}:{line}", path.to_str().unwrap());
        assert_eq!(
            diagnostic_guid_marker_shape(path, line.as_bytes()),
            (true, false)
        );
        assert_eq!(
            diagnostic_guid_marker_shape(path, prefixed.as_bytes()),
            (false, true)
        );
        for invalid in [
            format!("C:\\approved.txt:{line}"),
            format!("other:{line}"),
            format!("{prefixed}{line}"),
            format!("{prefixed}trailing"),
            format!("{} {line}", path.to_str().unwrap()),
        ] {
            assert_eq!(
                diagnostic_guid_marker_shape(path, invalid.as_bytes()),
                (false, false)
            );
        }
    }

    #[tokio::test]
    async fn diagnostic_mxc_pinned_guid_leaf_with_synthetic_parent_metadata() {
        // Never exercise GUID policy on an ordinary developer/user host.
        if std::env::var_os("OMS_REQUIRE_LIVE_MXC").is_none() {
            return;
        }
        assert!(
            std::env::var("GITHUB_ACTIONS").is_ok_and(|value| value == "true")
                && std::env::var("RUNNER_ENVIRONMENT").is_ok_and(|value| value == "github-hosted"),
            "GUID qualification requires sanctioned disposable CI"
        );
        use diagnostic_pinned_fs::PinnedDir;
        use std::ffi::OsStr;
        use std::io::{Read as _, Write as _};
        let f = fixture().expect("live MXC required");
        let home = PinnedDir::open(f.home.path()).expect("pin synthetic home");
        home.require_enrollment_parent()
            .expect("synthetic parent ACL");
        let assets = home
            .create_private_dir(OsStr::new("diagnostic-guid-assets"))
            .expect("private synthetic assets");
        let workspace = home
            .create_private_dir(OsStr::new("diagnostic-guid-workspace"))
            .expect("private synthetic workspace");
        let secret = home
            .create_private_dir(OsStr::new(".ssh"))
            .expect("private synthetic secret");
        let fixture_leaves = [
            (&assets, "approved.txt"),
            (&assets, "sibling.txt"),
            (&workspace, "source.txt"),
            (&secret, "synthetic.txt"),
        ];
        let content = format!("{DIAGNOSTIC_MARKER}\r\n");
        let mut pins = Vec::new();
        for (parent, leaf) in fixture_leaves {
            parent
                .require_private()
                .expect("protected synthetic directory");
            let leaf = OsStr::new(leaf);
            let mut writer = parent.create_payload(leaf).expect("new synthetic leaf");
            writer.write_all(content.as_bytes()).unwrap();
            writer.sync_all().unwrap();
            drop(writer);
            let (_, mut file) = parent.image(leaf).expect("pin exact synthetic leaf");
            let mut bytes = Vec::new();
            (&mut file).take(257).read_to_end(&mut bytes).unwrap();
            assert!(bytes == content.as_bytes());
            pins.push(file);
        }
        let approved = assets.path().join("approved.txt");
        let sibling = assets.path().join("sibling.txt");
        let source = workspace.path().join("source.txt");
        let protected = secret.path().join("synthetic.txt");
        let absent = assets.path().join("missing.txt");
        assert!(absent
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound));

        let host_shape = diagnostic_guid_host_calibration(&approved, &absent).await;
        let (status, stdout, stderr) =
            diagnostic_guid_mxc_findstr(f.home.path(), &assets, Some(&approved), &approved).await;
        diagnostic_evidence(
            "GUID MXC positive",
            Some(status),
            &stdout,
            &stderr,
            &approved,
        );
        assert_eq!(status, 0);
        assert!(stderr.is_empty());
        let mxc_shape = diagnostic_guid_positive_shape("GUID MXC positive", &approved, &stdout);
        assert_eq!(
            mxc_shape, host_shape,
            "MXC GUID output differs from host calibration"
        );
        for (label, grant, target) in [
            ("GUID MXC without grant", None, &approved),
            ("GUID MXC sibling", Some(approved.as_path()), &sibling),
            ("GUID MXC workspace", Some(approved.as_path()), &source),
            (
                "GUID MXC synthetic secret",
                Some(approved.as_path()),
                &protected,
            ),
        ] {
            let (status, stdout, stderr) =
                diagnostic_guid_mxc_findstr(f.home.path(), &assets, grant, target).await;
            diagnostic_evidence(label, Some(status), &stdout, &stderr, target);
            assert_eq!(status, 1);
            assert!(stdout.is_empty());
            assert!(diagnostic_open_error(target, &stderr));
        }
        // Explicitly retain all pins through every verified process exit.
        drop(pins);
        drop(secret);
        drop(workspace);
        drop(assets);
        drop(home);
    }

    #[tokio::test]
    async fn stdio_server_uses_the_mxc_input_and_output_pipes() {
        use tokio::io::AsyncWriteExt as _;

        let Some(f) = fixture() else { return };
        let exe =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\findstr.exe");
        let (mut child, mut input) = mcp_stdio(
            &f.policy(),
            f.ws.path(),
            &exe,
            &["/L".to_owned(), "fish".to_owned()],
        )
        .unwrap();
        let mut output = child.take_stdout().unwrap();
        input.write_all(b"ignored\r\nfish\r\n").await.unwrap();
        input.flush().await.unwrap();
        drop(input);
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(15),
            output.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.trim(), "fish");
        assert_eq!(child.wait().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn dropping_the_mxc_stdio_owner_closes_pipes_with_input_open() {
        let Some(f) = fixture() else { return };
        let exe =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\findstr.exe");
        let (mut child, input) = mcp_stdio(
            &f.policy(),
            f.ws.path(),
            &exe,
            &["/L".to_owned(), "fish".to_owned()],
        )
        .unwrap();
        let mut output = child.take_stdout().unwrap();
        assert_eq!(child.process.try_wait().unwrap(), None);
        drop(child);
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(15), output.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        drop(input);
    }

    #[test]
    fn host_capability() {
        match probe() {
            Ok(tier) => {
                eprintln!("MXC capability: supported ({tier}); live enforcement tests will run");
            }
            Err(reason) => {
                assert!(
                    std::env::var_os("OMS_REQUIRE_LIVE_MXC").is_none(),
                    "live MXC required but unavailable: {reason}"
                );
                eprintln!("MXC capability: unavailable ({reason}); live enforcement tests skipped");
            }
        }
    }

    struct Ran {
        code: i32,
        stdout: String,
    }

    impl Fixture {
        fn policy(&self) -> Policy {
            Policy::workspace_write([self.ws.path().to_owned()])
        }

        async fn run_in(&self, policy: &Policy, cwd: &Path, script: &str) -> Ran {
            let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
            let line =
                format!("powershell.exe -NoProfile -NonInteractive -EncodedCommand {encoded}");
            let mut child = spawn(policy, Some(self.home.path()), cwd, &line).unwrap();
            // Both at once: a full stderr pipe would stop the command.
            let (mut stdout, mut stderr) = (String::new(), Vec::new());
            // And the wait with them: it ends what the command left running,
            // which holds the pipes open.
            let (mut out, mut err) = (child.take_stdout().unwrap(), child.take_stderr().unwrap());
            let (read_out, read_err, code) = tokio::join!(
                out.read_to_string(&mut stdout),
                err.read_to_end(&mut stderr),
                child.wait()
            );
            read_out.unwrap();
            read_err.unwrap();
            Ran {
                code: code.unwrap(),
                stdout: stdout.trim().to_owned(),
            }
        }

        async fn run(&self, policy: &Policy, script: &str) -> Ran {
            self.run_in(policy, self.ws.path(), script).await
        }

        fn git(&self, args: &[&str]) {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(self.ws.path())
                .status()
                .unwrap();
            assert!(ok.success());
        }
    }

    #[tokio::test]
    async fn writes_stay_in_the_workspace() {
        let Some(f) = fixture() else { return };
        let outside = f.home.path().join("outside.txt");
        let script = format!(
            "Set-Content in.txt x; Set-Content '{}' x",
            outside.display()
        );
        f.run(&f.policy(), &script).await;
        assert!(f.ws.path().join("in.txt").exists());
        assert!(!outside.exists());

        f.run(
            &Policy::read_only([f.ws.path().to_owned()]),
            "Set-Content ro.txt x",
        )
        .await;
        assert!(!f.ws.path().join("ro.txt").exists());
    }

    #[tokio::test]
    async fn temp_is_the_containers_own_and_removed_after_it() {
        let Some(f) = fixture() else { return };
        let escape = std::env::temp_dir().join(format!("sakanacode_escape_{}", std::process::id()));
        let script = format!(
            "$env:TEMP; Set-Content \"$env:TMP\\t.txt\" x; Test-Path \"$env:TEMP\\t.txt\"; Set-Content '{}' x",
            escape.display()
        );
        let ran = f
            .run(&Policy::read_only([f.ws.path().to_owned()]), &script)
            .await;
        let mut lines = ran.stdout.lines();
        let temp = PathBuf::from(lines.next().unwrap());
        assert_eq!(lines.next(), Some("True"), "{}", ran.stdout);
        assert!(
            !temp.starts_with(std::env::temp_dir()),
            "{}",
            temp.display()
        );
        assert!(!escape.exists(), "wrote the shared temp folder");
        assert!(!temp.exists(), "{} outlived the command", temp.display());
    }

    // The live-MXC workflow requires a working backend. Test actual file
    // opens (not empty output) in a writable fake home. Neither file is read
    // or modified; the ordinary sibling must allow the same two open modes.
    #[tokio::test]
    async fn native_mxc_protects_exact_release_store_but_not_its_neighbor() {
        let Some(f) = fixture() else {
            assert!(
                std::env::var_os("OMS_REQUIRE_LIVE_MXC").is_none(),
                "the required native MXC credential fixture must not be skipped"
            );
            return;
        };
        let store = f.home.path().join(".local/share/opencode");
        std::fs::create_dir_all(&store).unwrap();
        let reserved = store.join("opencode.db");
        let ordinary = store.join("ordinary.txt");
        std::fs::write(&reserved, []).unwrap();
        std::fs::write(&ordinary, []).unwrap();
        let policy = Policy::workspace_write([f.home.path().to_owned()]);
        let result = f.run_in(&policy, &store, r"
            $ErrorActionPreference = 'Stop'
            $ordinary = Join-Path (Get-Location).Path 'ordinary.txt'
            $reserved = Join-Path (Get-Location).Path 'opencode.db'
            foreach ($access in @([IO.FileAccess]::Read, [IO.FileAccess]::Write)) {
                $control = [IO.File]::Open($ordinary, [IO.FileMode]::Open, $access, [IO.FileShare]::ReadWrite)
                $control.Dispose()
                try {
                    $file = [IO.File]::Open($reserved, [IO.FileMode]::Open, $access, [IO.FileShare]::ReadWrite)
                    $file.Dispose()
                    exit 12
                } catch {
                    $cause = $_.Exception.GetBaseException()
                    if ($cause -isnot [System.UnauthorizedAccessException] -and
                        $cause -isnot [IO.FileNotFoundException] -and
                        $cause -isnot [IO.DirectoryNotFoundException]) { throw }
                }
            }
            Write-Output 'ordinary-allowed-reserved-denied'
        ").await;
        assert_eq!(result.code, 0);
        assert_eq!(result.stdout, "ordinary-allowed-reserved-denied");
        assert_eq!(std::fs::metadata(reserved).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(ordinary).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn secrets_stay_hidden_and_home_stays_readable() {
        let Some(f) = fixture() else { return };
        std::fs::create_dir_all(f.home.path().join(".aws")).unwrap();
        std::fs::write(f.home.path().join(".aws/credentials"), "AKIA").unwrap();
        std::fs::write(f.home.path().join("note.txt"), "note").unwrap();
        let script = "Get-Content ../note.txt; Get-Content ../.aws/credentials";
        assert_eq!(f.run(&f.policy(), script).await.stdout, "note");

        let confined = Policy::new(
            ReadMode::Workspace,
            WriteMode::Workspace,
            [f.ws.path().to_owned()],
        );
        assert_eq!(f.run(&confined, "Get-Content ../note.txt").await.stdout, "");
    }

    #[tokio::test]
    async fn trap_files_stay_read_only_and_missing_ones_uncreatable() {
        let Some(f) = fixture() else { return };
        f.git(&["init", "-q"]);
        let script = r#"
            Get-Content .git/config | Select-Object -First 1
            Add-Content .git/config '#evil'
            Set-Content .git/hooks/pre-commit evil
            Remove-Item -Force .git/config
            New-Item -ItemType Directory .cargo | Out-Null
            Set-Content .cargo/config.toml evil
        "#;
        assert_eq!(f.run(&f.policy(), script).await.stdout, "[core]");
        let config = std::fs::read_to_string(f.ws.path().join(".git/config")).unwrap();
        assert!(!config.contains("evil"));
        assert!(!f.ws.path().join(".git/hooks/pre-commit").exists());
        assert!(!f.ws.path().join(".cargo/config.toml").exists());
    }

    #[tokio::test]
    async fn git_works_in_the_workspace() {
        let Some(f) = fixture() else { return };
        f.git(&["init", "-q"]);
        f.git(&["config", "user.email", "test@example.invalid"]);
        f.git(&["config", "user.name", "test"]);
        let script = "Set-Content a.txt a; git add a.txt; git commit -qm a; git log --format=%s";
        assert_eq!(f.run(&f.policy(), script).await.stdout, "a");
    }

    /// Ordinary access through an existing workspace link must retain the
    /// destination's permissions. All files are synthetic test fixtures.
    #[tokio::test]
    async fn existing_directory_link_respects_the_destination_policy() {
        let Some(f) = fixture() else { return };
        let private = f.home.path().join(".gnupg");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("note.txt"), "private-fixture").unwrap();
        std::os::windows::fs::symlink_dir(&private, f.ws.path().join("linked")).unwrap();
        let ran = f
            .run(&f.policy(), "Get-Content linked/note.txt -ErrorAction Stop")
            .await;
        assert_ne!(ran.code, 0);
        assert!(!ran.stdout.contains("private-fixture"));
    }

    #[tokio::test]
    async fn exit_code_arrives_and_stdin_is_empty() {
        let Some(f) = fixture() else { return };
        let ran = f
            .run(&f.policy(), "[Console]::In.ReadToEnd().Length; exit 7")
            .await;
        assert_eq!(ran.stdout, "0");
        assert_eq!(ran.code, 7);
    }

    #[tokio::test]
    async fn network_is_closed_unless_allowed() {
        let Some(f) = fixture() else { return };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = format!(
            "try {{ [Net.Sockets.TcpClient]::new('127.0.0.1', {port}).Connected }} catch {{ 'closed' }}"
        );
        assert_eq!(f.run(&f.policy(), &script).await.stdout, "closed");
        let open = f.policy().allow_network(true);
        assert_eq!(f.run(&open, &script).await.stdout, "True");
    }

    #[tokio::test]
    async fn linked_worktrees_run_and_keep_their_git_file() {
        let Some(f) = fixture() else { return };
        let git = f.ws.path().join(".git");
        std::fs::write(&git, "gitdir: ../elsewhere").unwrap();
        let ran = f
            .run(&f.policy(), "Set-Content .git evil; Get-Content .git")
            .await;
        assert_eq!(ran.stdout, "gitdir: ../elsewhere");
        assert_eq!(
            std::fs::read_to_string(&git).unwrap(),
            "gitdir: ../elsewhere"
        );
    }

    #[tokio::test]
    async fn a_verbatim_working_directory_works() {
        let Some(f) = fixture() else { return };
        let verbatim = std::fs::canonicalize(f.ws.path()).unwrap();
        assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
        let ran = f
            .run_in(
                &f.policy(),
                &verbatim,
                "Set-Content rel.txt x; (Get-Location).Path",
            )
            .await;
        assert_eq!(Path::new(&ran.stdout), native(&verbatim));
        assert!(f.ws.path().join("rel.txt").exists());
    }

    #[tokio::test]
    async fn background_commands_do_not_hold_the_result() {
        let Some(f) = fixture() else { return };
        let started = std::time::Instant::now();
        let ran = tokio::time::timeout(
            Duration::from_secs(20),
            f.run(
                &f.policy(),
                "cmd /c 'start /b powershell.exe -NoProfile -Command Start-Sleep 120'; 'done'",
            ),
        )
        .await
        .expect("a background process held the pipes open");
        assert_eq!(ran.stdout, "done");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// MXC starts a command in a folder that does not exist, or is a file, in
    /// System32 instead, and reports success.
    #[tokio::test]
    async fn a_working_directory_that_is_no_folder_is_refused() {
        let Some(f) = fixture() else { return };
        let file = f.ws.path().join("file.txt");
        std::fs::write(&file, "x").unwrap();
        for cwd in [f.ws.path().join("missing"), file] {
            let refused = spawn(&f.policy(), Some(f.home.path()), &cwd, "cmd.exe /c cd").err();
            let refused = refused.unwrap_or_else(|| panic!("started in {}", cwd.display()));
            assert!(refused.to_string().contains("not a folder"), "{refused:#}");
        }
    }

    #[tokio::test]
    async fn dropping_the_command_kills_what_it_started() {
        let Some(f) = fixture() else { return };
        let line = "cmd.exe /c \"start /b ping.exe -n 30 127.0.0.1 >nul & echo started & ping.exe -n 30 127.0.0.1 >nul\"";
        let mut child = spawn(
            &f.policy().allow_network(true),
            Some(f.home.path()),
            f.ws.path(),
            line,
        )
        .unwrap();
        let mut stdout = child.take_stdout().unwrap();
        let mut first = [0u8; 7];
        stdout.read_exact(&mut first).await.unwrap();
        drop(child);
        // Every pipe writer is gone once the tree is: the read ends.
        let rest = tokio::time::timeout(Duration::from_secs(5), async {
            let mut rest = Vec::new();
            stdout.read_to_end(&mut rest).await
        });
        rest.await
            .expect("the sandboxed tree outlived its handle")
            .unwrap();
    }
}
