//! macOS backend: the policy's path rules as a Seatbelt (SBPL) profile, applied by
//! `sandbox-exec`.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::constants::policy::{
    SECRET_APP_SUPPORT_DIRS, SECRET_HOME_TOP_PREFIXES, SECRET_SCAN_SKIP_SUBPATHS,
};
use crate::pathutils::resolve_symlinks;
use crate::policy::{Hidden, Policy};

/// `program` under `sandbox-exec`, confined to `policy`. The profile holds
/// wherever the command starts, so `_cwd` is unused.
pub fn confine(
    policy: &Policy,
    home: Option<&Path>,
    _cwd: &Path,
    program: &str,
) -> anyhow::Result<Command> {
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p").arg(profile(policy, home)).arg(program);
    Ok(cmd)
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
    let secrets = policy.secret_paths(home);
    for path in policy.unlink_denied_paths_with_secrets(home, &secrets) {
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
    for path in &secrets {
        let _ = writeln!(p, "(deny file-read* (subpath {}))", sbpl_string(path));
    }
    let deny_write = policy.writable_paths().is_some_and(|w| !w.is_empty());
    if deny_write {
        for path in &secrets {
            let _ = writeln!(p, "(deny file-write* (subpath {}))", sbpl_string(path));
        }
    }
    if policy.confines_secrets() {
        if let Some(dir) = home {
            emit_home_secret_pattern_denies(&mut p, dir, policy.workspaces(), deny_write);
        }
    }
    p
}

/// Emit case-insensitive POSIX ERE Seatbelt rules denying reads (and writes,
/// when confined) to credential-shaped paths under `home` that are not
/// enumerated literally in `SECRET_SUBPATHS`.
fn emit_home_secret_pattern_denies(
    p: &mut String,
    home: &Path,
    workspaces: &[PathBuf],
    deny_write: bool,
) {
    let resolved_home = resolve_symlinks(home);
    let mut home_variants = vec![home.to_path_buf()];
    if let Some(ref resolved) = resolved_home {
        if !path_eq_ascii_ci(resolved, home) {
            home_variants.push(resolved.clone());
        }
    }
    // Also cover APFS firmlinked `/System/Volumes/Data/Users/...` <-> `/Users/...`
    // spellings in both directions.
    let firmlink_variants: Vec<PathBuf> = home_variants
        .iter()
        .filter_map(|v| firmlink_counterpart(v))
        .collect();
    for fv in firmlink_variants {
        if !home_variants.iter().any(|h| path_eq_ascii_ci(h, &fv)) {
            home_variants.push(fv);
        }
    }

    let ops = if deny_write {
        "file-read* file-write*"
    } else {
        "file-read*"
    };

    let mac_app_support_dirs: Vec<String> = SECRET_APP_SUPPORT_DIRS
        .iter()
        .filter(|d| d.starts_with("Library/"))
        .map(|d| format!("{}/", sbpl_ci_escape(d)))
        .collect();
    let app_support_alt = mac_app_support_dirs.join("|");
    let leaf_rules = sbpl_secret_leaf_rules();

    for variant in &home_variants {
        let home_re = sbpl_ci_escape(&variant.to_string_lossy());
        let home_re = home_re.trim_end_matches('/');

        // Top-level `$HOME/.claude*` siblings (e.g. `.claude.json.backup`).
        for prefix in SECRET_HOME_TOP_PREFIXES {
            let prefix_re = sbpl_ci_escape(prefix);
            let _ = writeln!(p, r#"(deny {ops} (regex #"^{home_re}/{prefix_re}"))"#);
        }

        // Scope 1: `$HOME` top-level, `$HOME/.<dotdir>/...`, and
        // `$HOME/Library/Application Support/...` (always denied, even when
        // `$HOME` itself is opened as a workspace).
        let home_config_scope = if app_support_alt.is_empty() {
            format!(r"^{home_re}/(\.[^/]+/(.*/)?)?")
        } else {
            format!(r"^{home_re}/((\.[^/]+/|{app_support_alt})(.*/)?)?")
        };

        // Scope 2: non-config subdirectories under `$HOME` (e.g. `~/keys/...`),
        // exempting any non-home workspace roots inside `variant` (comparing
        // case-insensitively for APFS, skipping workspaces that resolve to
        // `$HOME` itself, and mirroring firmlink counterparts).
        let is_home_alias = |cand: &Path| home_variants.iter().any(|hv| path_eq_ascii_ci(cand, hv));
        let mut non_home_workspaces: Vec<PathBuf> = Vec::new();
        for ws in workspaces {
            let resolved = resolve_symlinks(ws).unwrap_or_else(|| ws.clone());
            if is_home_alias(ws) || is_home_alias(&resolved) {
                continue;
            }
            let candidates = [
                Some(ws.clone()),
                Some(resolved.clone()),
                firmlink_counterpart(ws),
                firmlink_counterpart(&resolved),
            ];
            for cand in candidates.into_iter().flatten() {
                if path_starts_with_ascii_ci(&cand, variant)
                    && !non_home_workspaces
                        .iter()
                        .any(|e| path_eq_ascii_ci(e, &cand))
                {
                    non_home_workspaces.push(cand);
                }
            }
        }
        let home_other_scope = format!(r"^{home_re}/.+/");

        let emit_scoped = |p: &mut String,
                           regex: &str,
                           extra_exclude: Option<&str>,
                           exempt_workspaces: &[PathBuf]| {
            let _ = writeln!(p, "(deny {ops} (require-all");
            let _ = writeln!(p, "  (regex #\"{regex}\")");
            for skip in SECRET_SCAN_SKIP_SUBPATHS {
                let _ = writeln!(
                    p,
                    "  (require-not (subpath {}))",
                    sbpl_string(&variant.join(skip))
                );
            }
            for ws in exempt_workspaces {
                let _ = writeln!(p, "  (require-not (subpath {}))", sbpl_string(ws));
            }
            if let Some(ex) = extra_exclude {
                let _ = writeln!(p, "  (require-not (regex #\"{ex}\"))");
            }
            p.push_str("))\n");
        };

        for (leaf_re, extra_exclude) in &leaf_rules {
            emit_scoped(
                p,
                &format!("{home_config_scope}{leaf_re}"),
                extra_exclude.as_deref(),
                &[],
            );
            emit_scoped(
                p,
                &format!("{home_other_scope}{leaf_re}"),
                extra_exclude.as_deref(),
                &non_home_workspaces,
            );
        }
    }
}

/// Build the four `(positive_leaf_regex, optional_negative_regex)` pairs for
/// Seatbelt credential filename matching.
fn sbpl_secret_leaf_rules() -> [(String, Option<String>); 4] {
    let data_ext = sbpl_ci_alternation(&[
        "json",
        "yaml",
        "yml",
        "toml",
        "ini",
        "cfg",
        "conf",
        "txt",
        "dat",
        "bin",
        "db",
        "sqlite",
        "sqlite3",
        "env",
        "secret",
        "store",
        "bak",
        "old",
        "xml",
        "properties",
        "key",
        "pem",
        "p12",
        "pfx",
    ]);
    let key_ext = sbpl_ci_alternation(&["pem", "key", "p12", "pfx"]);
    let ssh_key_ext = sbpl_ci_alternation(&[
        "ppk", "priv", "sk", "bak", "old", "pem", "key", "p12", "pfx",
    ]);
    let auth_ext = sbpl_ci_alternation(&["json", "yaml", "yml", "toml"]);
    let dot_store = sbpl_ci_alternation(&["credentials", "token", "oauth"]);
    let auth_lit = sbpl_ci_escape("auth");
    let creds_lit = sbpl_ci_escape("credentials");
    let tok_oauth = sbpl_ci_alternation(&["token", "oauth"]);
    let tokenizer_lit = sbpl_ci_escape("tokenizer");
    let env_lit = sbpl_ci_escape("env");
    let rc_lit = sbpl_ci_escape("rc");
    let id_lit = sbpl_ci_escape("id_");
    let env_tpl = sbpl_ci_alternation(&["example", "sample", "template", "dist"]);
    let env_tpl_tail = sbpl_ci_alternation(&["example", "sample", "template", "dist"]);

    [
        (
            format!(r"([^/]+\.{key_ext}|\.{dot_store}[^/]*|\.?{auth_lit}\.{auth_ext})$"),
            None,
        ),
        (
            format!(
                r"({creds_lit}([-_][^/.]*)?|{creds_lit}([-_.][^/]*)?\.{data_ext}|{tok_oauth}[^/]*\.{data_ext}|{tok_oauth}[^/.]*)$"
            ),
            Some(format!(r"/{tokenizer_lit}[^/]*$")),
        ),
        (
            format!(r"\.{env_lit}({rc_lit}|\.[^/]+)?$"),
            Some(format!(r"(/\.{env_lit}\.{env_tpl}|\.{env_tpl_tail})$")),
        ),
        (format!(r"{id_lit}([^/.]+|[^/]+\.{ssh_key_ext})$"), None),
    ]
}

fn ascii_lower_path(path: &Path) -> String {
    path.to_string_lossy().to_ascii_lowercase()
}

fn path_eq_ascii_ci(a: &Path, b: &Path) -> bool {
    ascii_lower_path(a) == ascii_lower_path(b)
}

fn path_starts_with_ascii_ci(path: &Path, prefix: &Path) -> bool {
    let p_str = ascii_lower_path(path);
    let pre_str = ascii_lower_path(prefix);
    let pre_trimmed = pre_str.trim_end_matches('/');
    p_str == pre_trimmed
        || p_str
            .strip_prefix(pre_trimmed)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Map `/Users/...` <-> `/System/Volumes/Data/Users/...` (case-insensitively on
/// the prefix) for APFS firmlink parity.
fn firmlink_counterpart(path: &Path) -> Option<PathBuf> {
    let raw = path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("/system/volumes/data/users/") {
        let tail = &raw[raw.len() - rest.len()..];
        return Some(PathBuf::from(format!("/Users/{tail}")));
    }
    if lower == "/system/volumes/data/users" {
        return Some(PathBuf::from("/Users"));
    }
    if let Some(rest) = lower.strip_prefix("/users/") {
        let tail = &raw[raw.len() - rest.len()..];
        return Some(PathBuf::from(format!("/System/Volumes/Data/Users/{tail}")));
    }
    (lower == "/users").then(|| PathBuf::from("/System/Volumes/Data/Users"))
}

/// Escape a literal string into a case-insensitive POSIX ERE fragment for
/// SBPL `#"..."` regexes (ASCII letters become `[aA]`).
fn sbpl_ci_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        match c {
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' => {
                out.push('\\');
                out.push(c);
            }
            '"' => {
                out.push('\\');
                out.push('"');
            }
            c if c.is_ascii_alphabetic() => {
                out.push('[');
                out.push(c.to_ascii_lowercase());
                out.push(c.to_ascii_uppercase());
                out.push(']');
            }
            _ => out.push(c),
        }
    }
    out
}

/// Build a case-insensitive POSIX ERE alternation `(lit1|lit2|...)`.
fn sbpl_ci_alternation(items: &[&str]) -> String {
    let parts: Vec<String> = items.iter().map(|s| sbpl_ci_escape(s)).collect();
    format!("({})", parts.join("|"))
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

    #[test]
    fn confine_runs_the_program_under_sandbox_exec() {
        let cmd = confine(&ws(), None, Path::new("/"), "bash").unwrap();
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

    #[test]
    fn secret_floor_covers_new_stores_patterns_and_writes() {
        let profile = profile_of(&ws());
        for sub in [
            ".ssh",
            ".codex",
            ".dsh",
            ".claude",
            ".claude.json",
            ".config/opencode",
            "Library/Application Support/Claude",
        ] {
            assert!(
                profile.contains(&format!(r#"(deny file-read* (subpath "/home/u/{sub}"))"#)),
                "missing read deny for {sub}"
            );
            assert!(
                profile.contains(&format!(r#"(deny file-write* (subpath "/home/u/{sub}"))"#)),
                "missing write deny for {sub}"
            );
        }
        assert!(profile.contains(r#"(require-not (subpath "/home/u/.cargo/registry"))"#));
    }

    #[test]
    fn secret_pattern_regexes_match_ci_variants_and_spare_workspace_fixtures() {
        let home = PathBuf::from("/Users/a.b+c");
        let ws = home.join("projects/app");
        let p = profile(&Policy::workspace_write([ws]), Some(&home));

        // Parse emitted `(deny file-read* file-write* (require-all ...))` and
        // bare `(deny file-read* file-write* (regex #"..."))` blocks and
        // evaluate them with `regex::Regex` (which accepts POSIX ERE subset).
        let is_denied_by_pattern = |candidate: &str| -> bool {
            let mut denied = false;
            let mut lines = p.lines();
            while let Some(line) = lines.next() {
                if let Some(rest) = line.strip_prefix("(deny file-read* file-write* (regex #\"") {
                    if let Some(pat) = rest.strip_suffix("\"))") {
                        if regex::Regex::new(pat).unwrap().is_match(candidate) {
                            denied = true;
                        }
                    }
                    continue;
                }
                if line == "(deny file-read* file-write* (require-all" {
                    let mut pos_re: Option<regex::Regex> = None;
                    let mut neg_re: Vec<regex::Regex> = Vec::new();
                    let mut neg_sub: Vec<String> = Vec::new();
                    for inner in lines.by_ref() {
                        let t = inner.trim();
                        if t == "))" {
                            break;
                        }
                        if let Some(r) = t
                            .strip_prefix("(regex #\"")
                            .and_then(|s| s.strip_suffix("\")"))
                        {
                            pos_re = Some(regex::Regex::new(r).unwrap());
                        } else if let Some(r) = t
                            .strip_prefix("(require-not (regex #\"")
                            .and_then(|s| s.strip_suffix("\"))"))
                        {
                            neg_re.push(regex::Regex::new(r).unwrap());
                        } else if let Some(s) = t
                            .strip_prefix("(require-not (subpath \"")
                            .and_then(|s| s.strip_suffix("\"))"))
                        {
                            neg_sub.push(s.to_owned());
                        }
                    }
                    if let Some(re) = pos_re {
                        let matched = re.is_match(candidate)
                            && !neg_re.iter().any(|n| n.is_match(candidate))
                            && !neg_sub
                                .iter()
                                .any(|s| candidate == s || candidate.starts_with(&format!("{s}/")));
                        if matched {
                            denied = true;
                        }
                    }
                }
            }
            denied
        };

        // Must be denied (including case-insensitive APFS variants and multi-dot tokens).
        for secret in [
            "/Users/a.b+c/.CLAUDE.JSON",
            "/Users/a.b+c/.Custom/.ENV",
            "/Users/a.b+c/.Custom/.envrc",
            "/Users/a.b+c/.Custom/AUTH.JSON",
            "/Users/a.b+c/.Custom/auth.yaml",
            "/Users/a.b+c/.Custom/Token.V2.JSON",
            "/Users/a.b+c/.Custom/oauth.prod.yaml",
            "/Users/a.b+c/.Custom/credentials-prod.json",
            "/Users/a.b+c/.Custom/ID_RSA",
            "/Users/a.b+c/.Custom/Client.PEM",
            "/Users/a.b+c/library/application support/SomeApp/auth.json",
            "/Users/a.b+c/keys/id_ed25519",
            "/Users/a.b+c/.env",
            "/System/Volumes/Data/Users/a.b+c/.claude-code/sessions/data.json",
            "/System/Volumes/Data/Users/a.b+c/.custom/auth.json",
        ] {
            assert!(is_denied_by_pattern(secret), "expected denied: {secret}");
        }

        // Must NOT be denied (workspace fixtures, templates, public keys, tokenizers, caches).
        for allowed in [
            "/Users/a.b+c/projects/app/tests/fixture.pem",
            "/System/Volumes/Data/Users/a.b+c/projects/app/tests/fixture.pem",
            "/Users/a.b+c/projects/app/.env",
            "/Users/a.b+c/.custom/.env.prod.dist",
            "/Users/a.b+c/projects/app/src/tokenizer.rs",
            "/Users/a.b+c/.custom/tokenizer.json",
            "/Users/a.b+c/.custom/.env.example",
            "/Users/a.b+c/.custom/id_ed25519.pub",
            "/Users/a.b+c/.custom/id_map.json",
            "/Users/a.b+c/.custom/credentials-prod.rs",
            "/Users/a.b+c/.custom/credentials_helper.py",
            "/Users/a.b+c/.custom/credentials_test.go",
            "/Users/a.b+c/.custom/credentials_store.rs",
            "/Users/a.b+c/.cargo/registry/src/crate/cert.pem",
            "/Users/a.b+c/.sakana/skills/demo/SKILL.md",
            // Different user path that only matches unescaped `.` / `+`
            "/Users/axb/.env",
        ] {
            assert!(
                !is_denied_by_pattern(allowed),
                "unexpectedly denied: {allowed}"
            );
        }
    }

    #[test]
    fn case_mismatched_home_and_project_workspaces_follow_apfs_folding() {
        let home = PathBuf::from("/Users/a.b+c");

        fn secret_section(prof: &str) -> &str {
            prof.split_once("(deny file-read* file-write*")
                .map_or("", |(_, tail)| tail)
        }

        // Case-mismatched `$HOME` workspace on APFS must NOT exempt ~/keys/id_ed25519.
        let lower_home_ws = PathBuf::from("/users/a.b+c");
        let p_home_ci = profile(&Policy::workspace_write([lower_home_ws]), Some(&home));
        assert!(
            !secret_section(&p_home_ci).contains(r#"(require-not (subpath "/users/a.b+c"))"#),
            "case-mismatched home workspace must not be exempted in secret-pattern SBPL"
        );

        // Case-mismatched non-home workspace SHOULD still be exempted in secret-pattern SBPL.
        let lower_proj_ws = PathBuf::from("/users/a.b+c/projects/app");
        let p_proj_ci = profile(&Policy::workspace_write([lower_proj_ws]), Some(&home));
        assert!(
            secret_section(&p_proj_ci)
                .contains(r#"(require-not (subpath "/users/a.b+c/projects/app"))"#),
            "case-mismatched project workspace should be exempted in secret-pattern SBPL"
        );
    }
}
