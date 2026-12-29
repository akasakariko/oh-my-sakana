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

use glob::glob;
use sha2::{Digest, Sha256};

use super::OpenSessionError;
use crate::constants::agent::GLOBS_REPO_SPECIFIC_PROMPTS;
use crate::constants::path::TRUSTED_REPOS_FILE;
use crate::project_config::global_config_dir;

static USER_TRUSTED_REPOS: LazyLock<RwLock<BTreeSet<String>>> = LazyLock::new(|| {
    RwLock::new(trust_file_path().map_or_else(BTreeSet::new, |path| load_trusted(&path)))
});

/// Fail unless the repository-specific prompts under `cwd` are trusted.
///
/// A project without any prompt file needs no consent and always passes.
pub(super) fn ensure_trusted(
    cwd: &Path,
    session_id: &str,
) -> Result<Arc<[String]>, OpenSessionError> {
    ensure_trusted_with(cwd, session_id, is_signature_trusted)
}

fn ensure_trusted_with(
    cwd: &Path,
    session_id: &str,
    is_trusted: impl Fn(&str) -> bool,
) -> Result<Arc<[String]>, OpenSessionError> {
    approve_parents(
        cwd,
        session_id,
        crate::project_instructions::inherited(cwd),
        is_trusted,
    )
}

/// Preserve the implicit *cwd-only* contract of a fresh headless run. Capture
/// once: the same bytes checked here are the ones bound to the new session.
pub(super) fn headless_parents(
    cwd: &Path,
    session_id: &str,
) -> Result<Arc<[String]>, OpenSessionError> {
    let parents = crate::project_instructions::inherited(cwd);
    if parents.is_empty() {
        return Ok(Arc::default());
    }
    approve_parents(cwd, session_id, parents, is_signature_trusted)
}

fn approve_parents(
    cwd: &Path,
    session_id: &str,
    parents: Vec<(PathBuf, String)>,
    is_trusted: impl Fn(&str) -> bool,
) -> Result<Arc<[String]>, OpenSessionError> {
    let Some(signature) = signature_with_parents(cwd, &parents) else {
        return Ok(Arc::default());
    };
    if is_trusted(&signature) {
        return Ok(parents.into_iter().map(|(_, text)| text).collect());
    }
    Err(OpenSessionError::TrustRequired {
        session_id: session_id.to_owned(),
        signature,
    })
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

/// Compute the signature of `cwd`'s repository-specific prompts.
///
/// Returns `None` when the project has no prompt file. The signature is
/// `"{path}\t{hash}"`, where the hash covers the files' contents concatenated
/// in path order.
#[cfg(test)]
fn repo_signature(cwd: &Path) -> Option<String> {
    signature_with_parents(cwd, &crate::project_instructions::inherited(cwd))
}

fn signature_with_parents(cwd: &Path, parents: &[(PathBuf, String)]) -> Option<String> {
    // Canonicalize so `.`, `..`, and symlinks to the same project produce one
    // signature instead of asking the user again.
    let cwd = std::fs::canonicalize(cwd).ok()?;
    let paths = repo_prompt_paths(&cwd);
    let mut hasher = Sha256::new();
    let mut found = false;
    for path in paths {
        let bytes = if path == cwd.join(crate::project_instructions::NAME) {
            use std::io::Read as _;
            crate::project_instructions::open_rule(&path).and_then(|mut f| {
                let mut bytes = Vec::new();
                f.read_to_end(&mut bytes).ok().map(|_| bytes)
            })
        } else {
            std::fs::read(&path).ok()
        };
        match bytes {
            Some(bytes) => {
                hasher.update(bytes);
                found = true;
            }
            None => log::debug!("not a readable repository prompt: {}", path.display()),
        }
    }
    if !parents.is_empty() {
        // Preserve existing cwd-only approvals; inherited content has a
        // separate domain and explicit file boundaries (including location).
        let local = hasher.finalize();
        hasher = Sha256::new();
        hasher.update(b"oms/inherited-instructions/v1\0");
        hasher.update(local);
        for (path, body) in parents {
            let path = path.as_os_str().as_encoded_bytes();
            for field in [path, body.as_bytes()] {
                hasher.update((field.len() as u64).to_le_bytes());
                hasher.update(field);
            }
        }
        found = true;
    }
    found.then(|| format!("{}\t{:x}", cwd.display(), hasher.finalize()))
}

/// List the existing prompt files under `cwd` in path order.
fn repo_prompt_paths(cwd: &Path) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::new();
    // `glob` treats `*` as one path component by default and yields matches in
    // alphabetical order; the set also deduplicates overlapping patterns.
    for pattern in GLOBS_REPO_SPECIFIC_PROMPTS {
        // A project path may itself contain glob metacharacters; escape it so
        // only the pattern from the constants is interpreted.
        let pattern = format!(
            "{}/{}",
            glob::Pattern::escape(&cwd.to_string_lossy()),
            pattern
        );
        let Ok(matches) = glob(&pattern) else {
            continue;
        };
        for path in matches.flatten().filter(|path| path.is_file()) {
            paths.insert(path);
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
    fn signature_hashes_prompts_in_path_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agents/skills/beta")).unwrap();
        std::fs::write(dir.path().join(".agents/skills/beta/SKILL.md"), "beta").unwrap();
        std::fs::create_dir_all(dir.path().join(".agents/skills/alpha")).unwrap();
        std::fs::write(dir.path().join(".agents/skills/alpha/SKILL.md"), "alpha").unwrap();
        // Written last on purpose: the signature must not depend on creation or
        // directory read order.
        std::fs::write(dir.path().join("CLAUDE.md"), "claude").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "agents").unwrap();

        let signature = repo_signature(dir.path()).unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let expected = format!(
            "{}\t{:x}",
            canonical.display(),
            Sha256::digest(b"alphabetaagentsclaude")
        );
        assert_eq!(signature, expected);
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
        assert_eq!(accepted.as_ref(), ["inherited"]);
        std::fs::rename(root.join("AGENTS.md"), root.join("pkg/AGENTS.md")).unwrap();
        assert!(ensure_trusted_with(&leaf, "s", |candidate| candidate == sig).is_err());
        // Bare mode must refuse before loading global configuration.
        let error = crate::bare::verify_startup(&leaf).unwrap_err().to_string();
        assert!(error.contains("inherited AGENTS.md"), "{error}");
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
