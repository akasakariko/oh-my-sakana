//! Trust gating for repository-specific prompts.
//!
//! A repository can carry instructions (`AGENTS.md` and skill files) that the
//! agent reads and follows. Because a cloned repository may contain arbitrary
//! instructions, opening a project with such files needs the user's consent
//! first.
//!
//! Consent is remembered as a *signature*: the project path and the SHA-256 of
//! the concatenated prompt contents. Editing a prompt changes the hash, so the
//! next session asks again.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use sha2::{Digest, Sha256};

mod diagnostic;
#[cfg(test)]
pub use diagnostic::verify_fixture_workspace;
pub use diagnostic::{bounded_diagnostic_probe, verify_workspace, Verification};

use super::OpenSessionError;
use crate::constants::agent::GLOBS_REPO_SPECIFIC_PROMPTS;
use crate::constants::path::TRUSTED_REPOS_FILE;
use crate::project_config::global_config_dir;
use crate::project_instructions::{RuleSnapshot, Workspace, NAME};

static USER_TRUSTED_REPOS: LazyLock<RwLock<BTreeSet<String>>> = LazyLock::new(|| {
    RwLock::new(trust_file_path().map_or_else(BTreeSet::new, |path| load_trusted(&path)))
});

/// Fail unless the repository-specific prompts under `cwd` are trusted.
///
/// A project without any prompt file needs no consent and always passes.
pub(super) fn ensure_trusted(
    cwd: &Path,
    session_id: &str,
) -> Result<Arc<RuleSnapshot>, OpenSessionError> {
    ensure_trusted_with(cwd, session_id, is_signature_trusted)
}

fn ensure_trusted_with(
    cwd: &Path,
    session_id: &str,
    is_trusted: impl Fn(&str) -> bool,
) -> Result<Arc<RuleSnapshot>, OpenSessionError> {
    checked_open(Workspace::open(cwd), session_id, is_trusted)
}

fn verification_error(id: &str, error: &io::Error) -> OpenSessionError {
    OpenSessionError::TranscriptUnavailable {
        session_id: id.to_owned(),
        reason: format!("cannot verify workspace instructions: {error}"),
    }
}

// Result seam also distinguishes a verification I/O failure from a verified
// workspace containing no rules, without relying on test-process privileges.
fn checked_open(
    opened: io::Result<Workspace>,
    session_id: &str,
    is_trusted: impl Fn(&str) -> bool,
) -> Result<Arc<RuleSnapshot>, OpenSessionError> {
    let origin = opened.map_err(|e| verification_error(session_id, &e))?;
    let parents = crate::project_instructions::checked_inherited(&origin.path)
        .map_err(|e| verification_error(session_id, &e))?;
    approve_parents(origin, session_id, parents, is_trusted)
}

/// Preserve the implicit *cwd-only* contract of a fresh headless run. Capture
/// once: the same bytes checked here are the ones bound to the new session.
pub(super) fn headless_rules(
    cwd: &Path,
    session_id: &str,
) -> Result<Arc<RuleSnapshot>, OpenSessionError> {
    headless_rules_with(cwd, session_id, is_signature_trusted)
}

fn headless_rules_with(
    cwd: &Path,
    session_id: &str,
    is_trusted: impl Fn(&str) -> bool,
) -> Result<Arc<RuleSnapshot>, OpenSessionError> {
    let origin = Workspace::open(cwd).map_err(|e| verification_error(session_id, &e))?;
    let parents = crate::project_instructions::checked_inherited(&origin.path)
        .map_err(|e| verification_error(session_id, &e))?;
    if parents.is_empty() {
        // Keep the historical cwd-only headless prompt contract. Retain its
        // physical directory for the optional (separate, bounded and lazy)
        // diagnostic admission, without scanning the repo prompt sources here.
        return Ok(Arc::new(RuleSnapshot::DeferredDynamicLeaf {
            origin: Arc::new(origin),
        }));
    }
    approve_parents(origin, session_id, parents, is_trusted)
}

fn approve_parents(
    origin: Workspace,
    session_id: &str,
    parents: Vec<(PathBuf, String)>,
    is_trusted: impl Fn(&str) -> bool,
) -> Result<Arc<RuleSnapshot>, OpenSessionError> {
    // The pre-existing skill glob interface accepts Unicode paths only.
    // Do not substitute a lossy sibling or widen that interface: a native
    // cwd with other prompt roots must fail closed before reading them.
    if origin.path.to_str().is_none()
        && GLOBS_REPO_SPECIFIC_PROMPTS.iter().copied().filter(|p| *p != NAME).any(|p| {
            let root = p.split('*').next().unwrap_or(p).trim_end_matches('/');
            !matches!(std::fs::symlink_metadata(origin.path.join(root)), Err(e) if e.kind() == io::ErrorKind::NotFound)
        })
    {
        return Err(OpenSessionError::TranscriptUnavailable {
            session_id: session_id.to_owned(),
            reason: "cannot verify other prompt sources in this non-UTF-8 workspace".to_owned(),
        });
    }
    let (signature, local) = signature_with_parents(&origin.path, &parents)
        .map_err(|e| verification_error(session_id, &e))?;
    if (signature.is_none() && !parents.is_empty())
        || !Workspace::open(&origin.path).is_ok_and(|now| origin.same(&now))
    {
        return Err(OpenSessionError::TranscriptUnavailable {
            session_id: session_id.to_owned(),
            reason: "cannot verify workspace instruction scope".to_owned(),
        });
    }
    if let Some(signature) = signature {
        if !is_trusted(&signature) {
            return Err(OpenSessionError::TrustRequired {
                session_id: session_id.to_owned(),
                signature,
            });
        }
    }
    Ok(Arc::new(RuleSnapshot::Approved {
        origin: Arc::new(origin),
        parents: parents.into_iter().map(|(_, text)| text).collect(),
        local,
    }))
}

/// Mark a repository prompt signature as trusted by the user.
///
/// Pass the signature carried by [`OpenSessionError::TrustRequired`] after the
/// user has reviewed the project's prompts. It is persisted under
/// [`global_config_dir`] and reused by later sessions.
///
/// # Errors
/// If the user-level configuration directory is unavailable or the file cannot
/// be written.
pub fn trust_signature(signature: &str) -> io::Result<()> {
    let path = trust_file_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no user-level configuration directory (set $SAKANA_HOME)",
        )
    })?;
    let mut trusted = USER_TRUSTED_REPOS
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if trusted.contains(signature) {
        return Ok(());
    }
    // Persist before publishing the change so a failed write leaves the
    // in-memory view equal to the file.
    let mut updated = trusted.clone();
    updated.insert(signature.to_owned());
    save_trusted(&path, &updated)?;
    *trusted = updated;
    drop(trusted);
    Ok(())
}

fn is_signature_trusted(signature: &str) -> bool {
    USER_TRUSTED_REPOS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(signature)
}

/// No signature is needed for a verified workspace without prompts.
#[cfg(test)]
fn repo_signature(cwd: &Path) -> Option<String> {
    let cwd = cwd.canonicalize().unwrap();
    signature_with_parents(&cwd, &crate::project_instructions::inherited(&cwd))
        .unwrap()
        .0
}

// The selected local file has its own tagged, length-delimited commitment.
// Keep at most the loader's limit while signing even a larger rejected file.
struct SelectedLeaf {
    size: u64,
    digest: [u8; 32],
    text: Option<String>,
}

impl SelectedLeaf {
    fn read(mut file: impl io::Read, aggregate: &mut Sha256) -> io::Result<Self> {
        let mut size = 0u64;
        let mut digest = Sha256::new();
        let mut content = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let n = match file.read(&mut buffer) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if n == 0 {
                break;
            }
            let bytes = &buffer[..n];
            size += n as u64;
            aggregate.update(bytes);
            digest.update(bytes);
            if size <= crate::project_instructions::LIMIT as u64 {
                content.extend_from_slice(bytes);
            }
        }
        let text = (size <= crate::project_instructions::LIMIT as u64)
            .then(|| String::from_utf8(content).ok())
            .flatten()
            .filter(|s| !s.trim().is_empty());
        Ok(Self {
            size,
            digest: digest.finalize().into(),
            text,
        })
    }
}

fn bind_selected_leaf(record: &mut Sha256, local: Option<&SelectedLeaf>) {
    if let Some(leaf) = local {
        record.update([1]);
        record.update(leaf.size.to_le_bytes());
        record.update(leaf.digest);
    } else {
        record.update([0]);
    }
}

fn signature_with_parents(
    cwd: &Path,
    parents: &[(PathBuf, String)],
) -> io::Result<(Option<String>, Option<String>)> {
    // The caller supplies the retained workspace's canonical path.
    let paths = repo_prompt_paths(cwd);
    let mut hasher = Sha256::new();
    let mut found = false;
    let mut selected_leaf = None;
    let local_path = cwd.join(NAME);
    for path in paths {
        if path == local_path {
            if let Some(file) = crate::project_instructions::open_rule(&path)? {
                selected_leaf = Some(SelectedLeaf::read(file, &mut hasher)?);
                found = true;
            }
        } else {
            hasher.update(std::fs::read(&path)?);
            found = true;
        }
    }
    Ok(signature_from_parts(
        cwd,
        parents,
        hasher,
        found,
        selected_leaf,
    ))
}

fn signature_from_parts(
    cwd: &Path,
    parents: &[(PathBuf, String)],
    mut hasher: Sha256,
    mut found: bool,
    selected_leaf: Option<SelectedLeaf>,
) -> (Option<String>, Option<String>) {
    if !parents.is_empty() || selected_leaf.is_some() || cwd.to_str().is_none() {
        // Do not reuse an old unframed approval to inject a selected local rule.
        // Legacy cwd-only signatures remain usable when no AGENTS text participates.
        let aggregate = hasher.finalize();
        hasher = Sha256::new();
        hasher.update(b"oms/project-instructions/v2\0");
        hasher.update(aggregate);
        let location = cwd.as_os_str().as_encoded_bytes();
        hasher.update((location.len() as u64).to_le_bytes());
        hasher.update(location);
        bind_selected_leaf(&mut hasher, selected_leaf.as_ref());
        for (path, body) in parents {
            let path = path.as_os_str().as_encoded_bytes();
            for field in [path, body.as_bytes()] {
                hasher.update((field.len() as u64).to_le_bytes());
                hasher.update(field);
            }
        }
        found |= !parents.is_empty();
    }
    let local = selected_leaf.and_then(|leaf| leaf.text);
    (
        found.then(|| format!("{}\t{:x}", cwd.display(), hasher.finalize())),
        local,
    )
}

/// List the existing prompt files under `cwd` in path order.
fn repo_prompt_paths(cwd: &Path) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::from([cwd.join(NAME)]);
    let Some(unicode) = cwd.to_str() else {
        return paths;
    };
    // Preserve the other loaders' existing glob behavior. The literal local
    // path is included exactly once, even when no Unicode glob can name it.
    for pattern in GLOBS_REPO_SPECIFIC_PROMPTS
        .iter()
        .copied()
        .filter(|p| *p != NAME)
    {
        let pattern = format!("{}/{}", glob::Pattern::escape(unicode), pattern);
        if let Ok(matches) = glob::glob(&pattern) {
            paths.extend(matches.flatten().filter(|path| path.is_file()));
        }
    }
    paths
}

fn trust_file_path() -> Option<PathBuf> {
    Some(global_config_dir()?.join(TRUSTED_REPOS_FILE))
}

fn load_trusted(path: &Path) -> BTreeSet<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Vec<String>>(&text).map_or_else(
            |error| {
                log::warn!(
                    "sakanacode: can't parse {}: {error}; trusting no repositories",
                    path.display()
                );
                BTreeSet::new()
            },
            BTreeSet::from_iter,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => {
            log::warn!(
                "sakanacode: can't read {}: {error}; trusting no repositories",
                path.display()
            );
            BTreeSet::new()
        }
    }
}

fn save_trusted(path: &Path, trusted: &BTreeSet<String>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_vec_pretty(trusted).map_err(io::Error::other)?;
    std::fs::write(path, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_prompt_contract_does_not_imply_unchecked_compiler_trust() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        let rules = headless_rules_with(&cwd, "fixture", |_| panic!("eager verification")).unwrap();
        assert!(rules.diagnostic_workspace().unwrap().1);
        std::fs::write(cwd.join(NAME), "user fixture instruction").unwrap();
        let unchecked =
            headless_rules_with(&cwd, "fixture", |_| panic!("eager verification")).unwrap();
        assert!(unchecked.diagnostic_workspace().unwrap().1);
        assert_eq!(
            unchecked.input(&Workspace::open(&cwd).unwrap())["local"],
            "user fixture instruction"
        );
        std::fs::write(cwd.join(NAME), "changed leaf").unwrap();
        assert_eq!(
            unchecked.input(&Workspace::open(&cwd).unwrap())["local"],
            "changed leaf"
        );
    }

    #[test]
    fn non_agents_only_signature_keeps_legacy_path_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agents/skills/beta")).unwrap();
        std::fs::write(dir.path().join(".agents/skills/beta/SKILL.md"), "beta").unwrap();
        std::fs::create_dir_all(dir.path().join(".agents/skills/alpha")).unwrap();
        std::fs::write(dir.path().join(".agents/skills/alpha/SKILL.md"), "alpha").unwrap();
        // Written last on purpose: the signature must not depend on creation or
        // directory read order.
        std::fs::write(dir.path().join("CLAUDE.md"), "claude").unwrap();

        let signature = repo_signature(dir.path()).unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let expected = format!(
            "{}\t{:x}",
            canonical.display(),
            Sha256::digest(b"alphabetaclaude")
        );
        assert_eq!(signature, expected);
    }

    #[test]
    fn selected_leaf_has_a_distinct_presence_and_contents_field() {
        let field = |local: Option<&[u8]>| {
            let mut signature = Sha256::new();
            signature.update(b"constant synthetic record prefix");
            let leaf = local.map(|bytes| SelectedLeaf::read(bytes, &mut Sha256::new()).unwrap());
            bind_selected_leaf(&mut signature, leaf.as_ref());
            signature.finalize()
        };
        assert_ne!(field(None), field(Some(b"")));
        assert_ne!(field(Some(b"local one")), field(Some(b"local two")));
        assert_ne!(field(Some(b"short")), field(Some(b"shorter")));
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join(NAME);
        std::fs::write(&local, "fixture one").unwrap();
        let first = repo_signature(dir.path()).unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let legacy = format!(
            "{}\t{:x}",
            canonical.display(),
            Sha256::digest(b"fixture one")
        );
        assert_ne!(first, legacy);
        assert!(matches!(
            ensure_trusted_with(&canonical, "s", |s| s == legacy),
            Err(OpenSessionError::TrustRequired { .. })
        ));
        std::fs::write(local, "fixture two").unwrap();
        assert!(matches!(
            ensure_trusted_with(&canonical, "s", |s| s == first),
            Err(OpenSessionError::TrustRequired { .. })
        ));
    }

    #[test]
    fn checked_open_rejects_verification_failure_before_consulting_consent() {
        let failure = Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "synthetic open failure",
        ));
        let result = checked_open(failure, "checked", |_| panic!("unexpected consent check"));
        assert!(
            matches!(result, Err(OpenSessionError::TranscriptUnavailable { session_id, reason })
            if session_id == "checked" && reason.contains("synthetic open failure"))
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(ensure_trusted_with(dir.path(), "checked", |_| false).is_ok());
        assert!(ensure_trusted_with(&dir.path().join("absent"), "checked", |_| false).is_err());
    }

    #[test]
    fn editing_a_prompt_changes_the_signature() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = dir.path().join("AGENTS.md");
        std::fs::write(&prompt, "first").unwrap();
        let first = repo_signature(dir.path()).unwrap();

        std::fs::write(&prompt, "second").unwrap();
        let second = repo_signature(dir.path()).unwrap();

        assert_ne!(first, second);
    }

    #[test]
    fn a_project_without_prompts_needs_no_trust() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(repo_signature(dir.path()), None);
        assert!(ensure_trusted_with(dir.path(), "s1", |_| false).is_ok());
    }

    #[test]
    fn an_untrusted_prompt_reports_its_signature() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "do as I say").unwrap();
        let signature = repo_signature(dir.path()).unwrap();

        let error = ensure_trusted_with(dir.path(), "s1", |_| false).unwrap_err();
        assert!(matches!(
            error,
            OpenSessionError::TrustRequired {
                session_id,
                signature: reported,
            } if session_id == "s1" && reported == signature
        ));

        assert!(
            ensure_trusted_with(dir.path(), "s1", |candidate| { candidate == signature }).is_ok()
        );
    }

    #[test]
    fn position_and_contents_of_inherited_files_require_approval() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let leaf = root.join("pkg/app");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        assert!(ensure_trusted_with(&leaf, "s", |_| false).is_ok());
        std::fs::write(root.join("AGENTS.md"), "inherited").unwrap();
        let sig = repo_signature(&leaf).unwrap();
        let accepted = ensure_trusted_with(&leaf, "s", |candidate| candidate == sig).unwrap();
        assert!(
            matches!(accepted.as_ref(), RuleSnapshot::Approved { parents, local: None, .. } if parents == &["inherited"])
        );
        std::fs::rename(root.join("AGENTS.md"), root.join("pkg/AGENTS.md")).unwrap();
        assert!(ensure_trusted_with(&leaf, "s", |candidate| candidate == sig).is_err());
        // Bare mode must refuse before loading global configuration.
        let error = crate::bare::verify_startup(&leaf).unwrap_err().to_string();
        assert!(error.contains("inherited AGENTS.md"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn checked_snapshot_uses_the_native_directory_and_approved_leaf_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp
            .path()
            .join(std::ffi::OsStr::from_bytes(b"project-\xff"));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join(NAME), "fixture original").unwrap();
        let signature = repo_signature(&cwd).unwrap();
        let snapshot = ensure_trusted_with(&cwd, "test", |s| s == signature).unwrap();
        assert!(
            matches!(snapshot.as_ref(), RuleSnapshot::Approved { local: Some(t), .. } if t == "fixture original")
        );
        std::fs::write(cwd.join(NAME), "fixture revision").unwrap();
        assert!(ensure_trusted_with(&cwd, "test", |s| s == signature).is_err());
        assert_eq!(
            snapshot.input(&Workspace::open(&cwd).unwrap())["local"],
            "fixture original"
        );
        // An unrelated source the old Unicode glob cannot verify does not
        // grant permission to read another file or widen skill discovery.
        std::fs::create_dir_all(cwd.join(".agents/skills")).unwrap();
        assert!(matches!(
            ensure_trusted_with(&cwd, "test", |_| true),
            Err(OpenSessionError::TranscriptUnavailable { .. })
        ));
    }

    #[test]
    fn trust_file_round_trips_and_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_repos.json");
        assert!(load_trusted(&path).is_empty());

        let trusted = BTreeSet::from(["/project\tdeadbeef".to_owned()]);
        save_trusted(&path, &trusted).unwrap();
        assert_eq!(load_trusted(&path), trusted);
    }

    #[test]
    fn a_malformed_trust_file_trusts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_repos.json");
        std::fs::write(&path, "not json").unwrap();

        assert!(load_trusted(&path).is_empty());
    }
}
