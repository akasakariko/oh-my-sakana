//! Filesystem rules: the policy's paths as a Landlock ruleset.

use std::io;
use std::path::{Path, PathBuf};

use ::landlock::{
    path_beneath_rules, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr, RulesetStatus, ABI,
};
use anyhow::Context as _;

use crate::policy::{Hidden, Policy};

/// The rights enforced: best effort above [`REQUIRED_ABI`]. Not newer, because
/// V9 adds `ResolveUnix`, which would block the Unix sockets (ssh-agent,
/// D-Bus) the network filter deliberately leaves open.
const ABI_VERSION: ABI = ABI::V5;

/// The floor (Linux 6.2): below V3, Landlock cannot block truncation, so
/// read-only files could still be emptied.
const REQUIRED_ABI: ABI = ABI::V3;

/// The ruleset enforcing `policy`, ready for [`restrict_self`] in the child.
pub fn ruleset_with_secrets(
    policy: &Policy,
    home: Option<&Path>,
    secrets: &[PathBuf],
) -> anyhow::Result<RulesetCreated> {
    check().context("refusing to run unsandboxed (use Full Access to run unconfined)")?;
    let (read, write) = grants(policy, home, secrets);
    Ok(Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(ABI_VERSION))?
        .create()?
        // Listing and exec everywhere, so `ls ~` and binaries keep working
        // where file contents are hidden; secret file names stay visible.
        .add_rules(path_beneath_rules(
            ["/"],
            AccessFs::Execute | AccessFs::ReadDir,
        ))?
        .add_rules(path_beneath_rules(read, AccessFs::from_read(ABI_VERSION)))?
        // Write rights only: a writable root never reopens a secret's contents.
        .add_rules(path_beneath_rules(write, AccessFs::from_write(ABI_VERSION)))?)
}

/// Install `ruleset` on the calling thread. Runs in the forked child.
pub fn restrict_self(ruleset: RulesetCreated) -> io::Result<()> {
    let status = ruleset.restrict_self().map_err(io::Error::other)?;
    if status.ruleset == RulesetStatus::NotEnforced {
        // Refuse to exec rather than run unconfined.
        return Err(io::Error::other("landlock ruleset was not enforced"));
    }
    Ok(())
}

/// The kernel release, when it enforces [`REQUIRED_ABI`]. Fails closed below
/// it: the best-effort ruleset would otherwise drop the missing rights
/// silently. The release names the remedy (upgrade, or enable Landlock).
pub fn check() -> anyhow::Result<String> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").map_or_else(
        |_| "unknown".to_owned(),
        |release| release.trim().to_owned(),
    );
    let enforced = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(REQUIRED_ABI))
        .and_then(Ruleset::create)
        .is_ok();
    anyhow::ensure!(
        enforced,
        "this kernel ({release}) lacks Landlock ABI v3 (Linux 6.2+ with Landlock enabled)"
    );
    Ok(release)
}

/// The `(read, write)` hierarchies for `policy`. Missing paths are skipped by
/// `path_beneath_rules`.
fn grants(
    policy: &Policy,
    home: Option<&Path>,
    secrets: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let root = [PathBuf::from("/")];
    let read = match policy.hidden(home) {
        None => excluding(&root, secrets),
        Some(Hidden::Everything) => Vec::new(),
        Some(Hidden::Home { home: dir, except }) => {
            let mut hidden = secrets.to_vec();
            hidden.push(dir);
            let mut read = excluding(&root, &hidden);
            read.extend(excluding(&except, secrets));
            read
        }
    };
    // Exclude secrets from workspace write grants too so opening `$HOME` as a
    // workspace cannot overwrite or truncate `~/.ssh`, `~/.codex`, etc.
    let write = policy
        .writable_paths()
        .map_or_else(|| root.to_vec(), |paths| excluding(&paths, secrets));
    (read, write)
}

/// `roots` minus `excluded`. A grant covers a whole hierarchy and cannot be
/// subtracted from, so a root holding an excluded path is replaced by its
/// children, recursively, until only the excluded paths go ungranted.
///
/// Paths are compared canonical, since rules bind to the real file. Symlinks
/// get no grant: access through one is checked at its target. A directory
/// that cannot be listed yields no grants, failing closed.
fn excluding(roots: &[PathBuf], excluded: &[PathBuf]) -> Vec<PathBuf> {
    let excluded: Vec<PathBuf> = excluded
        .iter()
        .filter_map(|path| path.canonicalize().ok())
        .collect();
    let mut out = Vec::new();
    for root in roots.iter().filter_map(|root| root.canonicalize().ok()) {
        if !excluded.iter().any(|path| root.starts_with(path)) {
            push_around(&root, &excluded, &mut out);
        }
    }
    out
}

fn push_around(dir: &Path, excluded: &[PathBuf], out: &mut Vec<PathBuf>) {
    if !excluded.iter().any(|path| path.starts_with(dir)) {
        out.push(dir.to_owned());
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_symlink = entry.file_type().is_ok_and(|t| t.is_symlink());
        if !is_symlink && !excluded.contains(&path) {
            push_around(&path, excluded, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("a/secret")).unwrap();
        std::fs::write(root.join("a/keep"), "").unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        (dir, root)
    }

    #[test]
    fn excluding_grants_the_siblings_at_every_level() {
        let (_dir, root) = tree();
        let mut got = excluding(std::slice::from_ref(&root), &[root.join("a/secret")]);
        got.sort();
        assert_eq!(got, [root.join("a/keep"), root.join("b")]);
    }

    #[test]
    fn a_symlink_into_an_excluded_path_gets_no_grant() {
        let (_dir, root) = tree();
        let alias = root.join("a/alias");
        std::os::unix::fs::symlink(root.join("a/secret"), &alias).unwrap();
        let mut got = excluding(std::slice::from_ref(&root), &[root.join("a/secret")]);
        got.sort();
        assert_eq!(got, [root.join("a/keep"), root.join("b")]);
        // A root that resolves into the secret is dropped too.
        assert!(excluding(&[alias], &[root.join("a/secret")]).is_empty());
    }

    #[test]
    fn nothing_to_exclude_grants_the_root_whole() {
        let (_dir, root) = tree();
        assert_eq!(
            excluding(std::slice::from_ref(&root), &[root.join("missing")]),
            [root]
        );
    }

    #[test]
    fn a_root_inside_an_excluded_path_is_dropped() {
        let (_dir, root) = tree();
        assert!(excluding(&[root.join("a/secret")], &[root.join("a")]).is_empty());
    }

    #[test]
    fn grants_exclude_secrets_from_both_read_and_write_when_home_is_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let codex = home.join(".codex");
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(codex.join("auth.json"), "secret").unwrap();
        std::fs::write(ssh.join("id_ed25519"), "key").unwrap();
        let ok = home.join("notes.txt");
        std::fs::write(&ok, "hi").unwrap();

        let policy = Policy::workspace_write([home.clone()]);
        let secrets = policy.secret_paths(Some(&home));
        let (read, write) = grants(&policy, Some(&home), &secrets);

        assert!(
            !write
                .iter()
                .any(|p| codex.starts_with(p) || ssh.starts_with(p)),
            "write grants must exclude .codex and .ssh: {write:?}"
        );
        assert!(
            write.iter().any(|p| ok.starts_with(p)),
            "non-secret home file should remain writable: {write:?}"
        );
        assert!(
            !read
                .iter()
                .any(|p| codex.starts_with(p) || ssh.starts_with(p)),
            "read grants must exclude .codex and .ssh"
        );
    }
}
