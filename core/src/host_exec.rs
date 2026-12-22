//! User-configured host-execution exceptions for named executables (such as
//! `docker` and `gh`) in `workspace-write` mode.
//!
//! Security model:
//! - Opt-in via user configuration only (`~/.sakana/config.toml`,
//!   `[runtime.sandbox] excluded_commands = [...]`). Repository configuration
//!   must never enable exceptions.
//! - Resolved once against `PATH` at session/policy creation time. Relative
//!   `PATH` entries are ignored, and if the first executable hit on `PATH`
//!   lies inside any writable root (or is world-writable), resolution fails
//!   closed rather than falling through to another binary.
//! - Only a single, unambiguous simple command matching a resolved executable
//!   is eligible. Compound shell syntax, pipes, redirections, substitutions,
//!   globs, wrappers, relative paths, and leading environment-variable
//!   overrides all fail closed and remain sandboxed.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use path_clean::PathClean;

/// Prefix placed on the leading notice line of tool output when a shell tool
/// executes a command outside the sandbox via a user-configured host exception.
pub const HOST_EXEC_OUTPUT_PREFIX: &str = "[unsandboxed: host exception ";

/// Format the transcript and tool-view notice line for a host-executed command.
#[must_use]
pub fn format_host_exec_marker(name: &str, resolved: &Path) -> String {
    format!(
        "{HOST_EXEC_OUTPUT_PREFIX}`{name}` ({}) — sandbox and network restrictions bypassed]",
        resolved.display()
    )
}

/// A validated, PATH-pinned executable allowed to run outside the sandbox in
/// `workspace-write` mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostExecException {
    name: String,
    path: PathBuf,
}

impl HostExecException {
    /// Configured bare executable name (e.g. `"docker"`, `"gh"`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Canonical, non-writable executable path pinned at session start.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A parsed, unambiguous invocation matched against a [`HostExecException`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedHostCommand {
    /// Configured exception name.
    pub name: String,
    /// Pinned canonical executable path to spawn directly (without `bash -c`).
    pub path: PathBuf,
    /// Parsed argument list for the executable.
    pub args: Vec<String>,
}

/// Shells and process-launching wrappers that must never be opted out of the
/// sandbox: allowing one would turn any arbitrary command into host execution.
const DISALLOWED_COMMANDS: &[&str] = &[
    "ash",
    "bash",
    "builtin",
    "bwrap",
    "chroot",
    "cmd",
    "command",
    "csh",
    "dash",
    "doas",
    "env",
    "eval",
    "exec",
    "fish",
    "ionice",
    "ksh",
    "ltrace",
    "mksh",
    "nice",
    "nohup",
    "nsenter",
    "pkexec",
    "powershell",
    "pwsh",
    "script",
    "setsid",
    "sh",
    "stdbuf",
    "strace",
    "su",
    "sudo",
    "tcsh",
    "time",
    "timeout",
    "unshare",
    "watch",
    "wsl",
    "xargs",
    "zsh",
];

/// Return `true` if `name` is a shell or wrapper disallowed from host
/// exceptions.
#[must_use]
pub fn is_disallowed_command_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".com"))
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    DISALLOWED_COMMANDS.contains(&stem)
}

/// Validate a configured command name. Accepts only a bare executable name
/// without path separators, whitespace, control characters, or shell syntax.
#[must_use]
pub fn validate_command_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() || matches!(name, "." | "..") {
        return None;
    }
    if name.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(
                ch,
                '/' | '\\'
                    | ';'
                    | '&'
                    | '|'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '$'
                    | '`'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '~'
                    | '\''
                    | '"'
                    | '#'
                    | '='
            )
    }) {
        return None;
    }
    if is_disallowed_command_name(name) {
        return None;
    }
    Some(name.to_owned())
}

/// Resolve configured executable names against `path_env`, refusing any match
/// that resolves inside `writable_roots` or through an untrusted directory.
#[must_use]
pub fn resolve_exceptions(
    names: &[String],
    writable_roots: &[PathBuf],
    path_env: Option<&OsStr>,
) -> Vec<HostExecException> {
    let Some(path_env) = path_env else {
        return Vec::new();
    };
    let search_dirs: Vec<PathBuf> = std::env::split_paths(path_env)
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        .collect();
    if search_dirs.is_empty() {
        return Vec::new();
    }

    let blocked_roots = collect_blocked_roots(writable_roots);
    let mut seen = HashSet::new();
    let mut resolved = Vec::new();

    for raw in names {
        let Some(name) = validate_command_name(raw) else {
            continue;
        };
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(path) = resolve_one(&name, &search_dirs, &blocked_roots) {
            resolved.push(HostExecException { name, path });
        }
    }
    resolved
}

fn collect_blocked_roots(writable_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(writable_roots.len() * 2);
    for root in writable_roots {
        let cleaned = root.clean();
        roots.push(cleaned.clone());
        if let Ok(canon) = std::fs::canonicalize(&cleaned) {
            if canon != cleaned {
                roots.push(canon);
            }
        }
    }
    roots
}

fn within_any(path: &Path, roots: &[PathBuf]) -> bool {
    let cleaned = path.clean();
    roots.iter().any(|root| cleaned.starts_with(root))
}

fn resolve_one(name: &str, search_dirs: &[PathBuf], blocked_roots: &[PathBuf]) -> Option<PathBuf> {
    for dir in search_dirs {
        let Some(candidate) = find_in_dir(dir, name) else {
            continue;
        };
        // First executable hit on PATH wins: if it is shadowed by a writable
        // root, world-writable, or cannot be canonicalized, fail closed
        // instead of falling through to a later directory.
        let Ok(canonical) = std::fs::canonicalize(&candidate) else {
            return None;
        };
        if within_any(dir, blocked_roots)
            || within_any(&candidate, blocked_roots)
            || within_any(&canonical, blocked_roots)
        {
            return None;
        }
        if is_untrusted_permissions(dir, &canonical) {
            return None;
        }
        #[cfg(windows)]
        {
            let ext = canonical
                .extension()
                .and_then(OsStr::to_str)
                .map(str::to_ascii_lowercase);
            if !matches!(ext.as_deref(), Some("exe" | "com")) {
                return None;
            }
        }
        return Some(canonical);
    }
    None
}

fn find_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if is_executable_file(&direct) {
        return Some(direct);
    }
    #[cfg(windows)]
    {
        if Path::new(name).extension().is_none() {
            let pathext =
                std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
            for raw_ext in pathext.split(';').filter(|e| !e.is_empty()) {
                let ext = if raw_ext.starts_with('.') {
                    raw_ext.to_owned()
                } else {
                    format!(".{raw_ext}")
                };
                let with_ext = dir.join(format!("{name}{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(unix)]
fn is_untrusted_permissions(dir: &Path, canonical_file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let file_world_writable =
        std::fs::metadata(canonical_file).map_or(true, |m| m.permissions().mode() & 0o002 != 0);
    if file_world_writable {
        return true;
    }
    let dir_untrusted =
        |d: &Path| std::fs::metadata(d).map_or(true, |m| m.permissions().mode() & 0o002 != 0);
    dir_untrusted(dir) || canonical_file.parent().is_some_and(dir_untrusted)
}

#[cfg(not(unix))]
fn is_untrusted_permissions(_dir: &Path, _canonical_file: &Path) -> bool {
    false
}

/// Match `command` against `exceptions`.
///
/// Returns `Some` only when `command` is a single, unambiguous invocation of
/// one of `exceptions` with no shell control operators, pipes, redirections,
/// substitutions, globs, or leading environment-variable overrides.
#[must_use]
pub fn match_command(
    command: &str,
    exceptions: &[HostExecException],
) -> Option<MatchedHostCommand> {
    if exceptions.is_empty() {
        return None;
    }
    let tokens = tokenize_simple_command(command)?;
    let (program, rest) = tokens.split_first()?;
    let exception = match_exception(program, exceptions)?;

    Some(MatchedHostCommand {
        name: exception.name.clone(),
        path: exception.path.clone(),
        args: rest.to_vec(),
    })
}

fn match_exception<'a>(
    program: &str,
    exceptions: &'a [HostExecException],
) -> Option<&'a HostExecException> {
    if program.is_empty() {
        return None;
    }
    if !program.contains('/') && !program.contains('\\') {
        #[cfg(windows)]
        {
            let lower = program.to_ascii_lowercase();
            let stem = lower
                .strip_suffix(".exe")
                .or_else(|| lower.strip_suffix(".com"))
                .unwrap_or(&lower);
            return exceptions.iter().find(|ex| {
                ex.name.eq_ignore_ascii_case(program) || ex.name.eq_ignore_ascii_case(stem)
            });
        }
        #[cfg(not(windows))]
        return exceptions.iter().find(|ex| ex.name == program);
    }
    let candidate = Path::new(program);
    if !candidate.is_absolute() {
        return None;
    }
    let canonical = std::fs::canonicalize(candidate).ok()?;
    exceptions.iter().find(|ex| ex.path == canonical)
}

/// Conservatively tokenize a single simple POSIX command line. Returns `None`
/// on any shell operator, substitution, redirection, glob, comment, newline,
/// or unclosed quote.
fn tokenize_simple_command(command: &str) -> Option<Vec<String>> {
    if command.contains('\0') || command.contains('\n') || command.contains('\r') {
        return None;
    }
    let mut tokens = Vec::new();
    let mut chars = command.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch == ' ' || ch == '\t' {
            chars.next();
            continue;
        }
        if ch == '#' {
            return None;
        }
        let mut text = String::new();

        while let Some(&ch) = chars.peek() {
            match ch {
                ' ' | '\t' => break,
                '\'' => {
                    chars.next();
                    let mut closed = false;
                    for next in chars.by_ref() {
                        if next == '\'' {
                            closed = true;
                            break;
                        }
                        text.push(next);
                    }
                    if !closed {
                        return None;
                    }
                }
                '"' => {
                    chars.next();
                    let mut closed = false;
                    while let Some(next) = chars.next() {
                        match next {
                            '"' => {
                                closed = true;
                                break;
                            }
                            '$' | '`' | '!' => return None,
                            '\\' if cfg!(not(windows)) => {
                                let escaped = chars.next()?;
                                match escaped {
                                    '"' | '\\' => text.push(escaped),
                                    _ => return None,
                                }
                            }
                            other => text.push(other),
                        }
                    }
                    if !closed {
                        return None;
                    }
                }
                '\\' if cfg!(not(windows)) => {
                    chars.next();
                    let escaped = chars.next()?;
                    text.push(escaped);
                }
                ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}' | '$' | '`' | '*' | '?'
                | '[' | ']' | '~' | '!' => return None,
                other => {
                    chars.next();
                    text.push(other);
                }
            }
        }
        tokens.push(text);
    }

    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn resolve_pins_trusted_executable_and_rejects_writable_or_shadowed_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let trusted_bin = root.join("trusted");
        let workspace = root.join("workspace");
        let ws_bin = workspace.join("bin");

        let trusted_gh = trusted_bin.join("gh");
        let trusted_docker = trusted_bin.join("docker");
        let planted_docker = ws_bin.join("docker");
        make_executable(&trusted_gh);
        make_executable(&trusted_docker);
        make_executable(&planted_docker);

        // `workspace/bin` precedes `trusted` on PATH: `docker` is shadowed by
        // a writable root and must fail closed instead of falling through.
        let path_env = std::env::join_paths([&ws_bin, &trusted_bin]).unwrap();
        let resolved = resolve_exceptions(
            &["docker".to_owned(), "gh".to_owned()],
            std::slice::from_ref(&workspace),
            Some(path_env.as_os_str()),
        );
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name(), "gh");
        assert_eq!(resolved[0].path(), trusted_gh);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_symlink_pointing_into_writable_root_and_relative_path_entries() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let trusted_bin = root.join("trusted");
        let workspace = root.join("workspace");
        let planted = workspace.join("real-gh");
        make_executable(&planted);
        std::fs::create_dir_all(&trusted_bin).unwrap();
        symlink(&planted, trusted_bin.join("gh")).unwrap();

        let path_env = std::env::join_paths([Path::new("."), &trusted_bin]).unwrap();
        let resolved =
            resolve_exceptions(&["gh".to_owned()], &[workspace], Some(path_env.as_os_str()));
        assert!(
            resolved.is_empty(),
            "symlink into workspace must be rejected"
        );
    }

    #[test]
    fn validate_rejects_wrappers_paths_and_metacharacters() {
        for bad in [
            "",
            "   ",
            "..",
            "/usr/bin/docker",
            "./docker",
            "sudo",
            "env",
            "xargs",
            "bash",
            "sh",
            "powershell.exe",
            "docker ps",
            "docker;id",
        ] {
            assert_eq!(validate_command_name(bad), None, "should reject {bad:?}");
        }
        assert_eq!(
            validate_command_name("  docker "),
            Some("docker".to_owned())
        );
        assert_eq!(validate_command_name("gh"), Some("gh".to_owned()));
    }

    #[cfg(unix)]
    #[test]
    fn match_command_accepts_simple_invocations_and_rejects_compound_or_unsafe_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join("bin");
        let docker = bin.join("docker");
        let gh = bin.join("gh");
        make_executable(&docker);
        make_executable(&gh);

        let path_env = std::env::join_paths([&bin]).unwrap();
        let exceptions = resolve_exceptions(
            &["docker".to_owned(), "gh".to_owned()],
            &[root.join("ws")],
            Some(path_env.as_os_str()),
        );
        assert_eq!(exceptions.len(), 2);

        let m = match_command(r#"docker ps --format "{{.Names}}""#, &exceptions)
            .expect("simple docker command");
        assert_eq!(m.name, "docker");
        assert_eq!(m.path, docker);
        assert_eq!(m.args, vec!["ps", "--format", "{{.Names}}"]);

        let m = match_command(
            "gh pr create --title 'fix: bug' --body \"hello world\"",
            &exceptions,
        )
        .expect("simple gh command with quotes");
        assert_eq!(m.name, "gh");
        assert_eq!(
            m.args,
            vec![
                "pr",
                "create",
                "--title",
                "fix: bug",
                "--body",
                "hello world"
            ]
        );

        // Absolute path matching pinned binary is allowed.
        let abs_cmd = format!("{} ps", docker.display());
        assert!(match_command(&abs_cmd, &exceptions).is_some());

        // Compound, piped, redirected, substituted, globbed, wrapped, relative,
        // multiline, and dangerous env override invocations must all fail closed.
        for rejected in [
            "docker ps && rm -rf ~/x",
            "docker ps || true",
            "docker ps; id",
            "docker ps | cat",
            "docker ps > /tmp/out",
            "docker ps < /etc/passwd",
            "docker ps $(id)",
            "docker ps \"$(id)\"",
            "docker ps `id`",
            "docker ps $HOME",
            "docker ps \"$HOME\"",
            "docker ps *",
            "docker ps ~/foo",
            "docker ps\nid",
            "docker ps # comment",
            "sudo docker ps",
            "env docker ps",
            "bash -c 'docker ps'",
            "./docker ps",
            "LD_PRELOAD=/tmp/evil.so docker ps",
            "DYLD_INSERT_LIBRARIES=/tmp/evil.dylib docker ps",
            "PATH=/tmp docker ps",
            "DOCKER_CONFIG=/tmp/evil docker ps",
            "GH_CONFIG_DIR=/tmp/evil gh status",
            "HOME=/tmp/evil docker ps",
            "DOCKER_CLI_HINTS=false docker ps",
            "docker 'unclosed",
            "docker \"unclosed",
            "FOO=bar",
            "",
        ] {
            assert_eq!(
                match_command(rejected, &exceptions),
                None,
                "must fail closed on: {rejected:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_world_writable_directory_even_with_sticky_bit() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sticky_bin = root.join("sticky");
        let tool = sticky_bin.join("gh");
        make_executable(&tool);
        std::fs::set_permissions(&sticky_bin, std::fs::Permissions::from_mode(0o1777)).unwrap();

        let path_env = std::env::join_paths([&sticky_bin]).unwrap();
        let resolved = resolve_exceptions(
            &["gh".to_owned()],
            &[root.join("ws")],
            Some(path_env.as_os_str()),
        );
        assert!(
            resolved.is_empty(),
            "sticky-bit world-writable dir on PATH must be rejected"
        );
    }
}
