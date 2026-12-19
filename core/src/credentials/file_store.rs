//! `~/.sakana/credentials.json`, owner-only (0600) and on the sandbox
//! secret floor ([`crate::policy`]'s `SECRET_SUBPATHS`).
//!
//! A single JSON map of qualified name -> blob, replaced atomically on
//! every write. A malformed file reads as empty (same posture as
//! `appstate.json`: never brick startup over a torn file) — the next write
//! replaces it wholesale.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::KeyStore;
use crate::constants::path::CREDENTIALS_FILE;

/// Envelope version; bump on layout changes.
const FILE_VERSION: u64 = 1;

#[derive(serde::Deserialize)]
struct Vault {
    #[allow(dead_code)]
    version: u64,
    credentials: BTreeMap<String, String>,
}

pub fn get(qualified: &str) -> Option<String> {
    get_at(&vault_path()?, qualified)
}

pub fn set(qualified: &str, value: &str) -> Result<KeyStore> {
    let path = vault_path().context("no home directory for credentials file")?;
    set_at(&path, qualified, value)?;
    Ok(KeyStore::File(path))
}

pub fn delete(qualified: &str) -> Result<bool> {
    let path = vault_path().context("no home directory for credentials file")?;
    delete_at(&path, qualified)
}

fn vault_path() -> Option<PathBuf> {
    Some(crate::project_config::global_config_dir()?.join(CREDENTIALS_FILE))
}

fn get_at(path: &Path, qualified: &str) -> Option<String> {
    read(path).remove(qualified)
}

fn set_at(path: &Path, qualified: &str, value: &str) -> Result<()> {
    let _guard = lock_vault(path)?;
    let mut map = read(path);
    map.insert(qualified.to_owned(), value.to_owned());
    write(path, &map)
}

fn delete_at(path: &Path, qualified: &str) -> Result<bool> {
    let _guard = lock_vault(path)?;
    let mut map = read(path);
    if map.remove(qualified).is_none() {
        return Ok(false);
    }
    write(path, &map)?;
    Ok(true)
}

// Registration and API keys share a single map. Serialize the entire
// read/modify/replace, including across different OMS processes.
fn lock_vault(path: &Path) -> Result<std::fs::File> {
    let dir = path
        .parent()
        .context("credentials file has no parent dir")?;
    std::fs::create_dir_all(dir).context("create credentials directory")?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path.with_extension("lock"))
        .context("open credentials lock")?;
    file.lock().context("lock credentials")?;
    Ok(file)
}

fn read(path: &Path) -> BTreeMap<String, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<Vault>(&text).map_or_default(|v| v.credentials)
}

/// Atomic replace: a 0600 temp file in the same directory, then rename
/// over the target, so a crash never leaves a torn vault on disk.
fn write(path: &Path, map: &BTreeMap<String, String>) -> Result<()> {
    let body = serde_json::json!({ "version": FILE_VERSION, "credentials": map }).to_string();
    let tmp = path.with_extension("pending");
    // This specific sibling is on the sandbox secret floor. Under the vault lock
    // unlink its staging entry, never reopen it with its old mode.
    if let Err(err) = std::fs::remove_file(&tmp) {
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(err).context("remove stale credentials staging file");
        }
    }
    crate::ioutils::write_atomic_private(path, &tmp, body.as_bytes())
        .context("replace credentials file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique per-test vault path under the OS temp dir (no env mutation —
    /// other tests read `SAKANA_HOME`-derived paths concurrently).
    fn temp_vault() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("sakanacode-vault-test-{}-{n}", std::process::id()))
            .join("credentials.json")
    }

    #[test]
    fn file_store_roundtrip_and_namespace_isolation() {
        let path = temp_vault();
        set_at(&path, "system/api_key", "k-sys").unwrap();
        set_at(&path, "gws/oauth", r#"{"refresh":"r1"}"#).unwrap();

        assert_eq!(get_at(&path, "system/api_key").as_deref(), Some("k-sys"));
        assert_eq!(
            get_at(&path, "gws/oauth").as_deref(),
            Some(r#"{"refresh":"r1"}"#)
        );
        assert_eq!(get_at(&path, "gws/api_key"), None);

        // Overwrite replaces, delete removes only its own entry.
        set_at(&path, "gws/oauth", "v2").unwrap();
        assert_eq!(get_at(&path, "gws/oauth").as_deref(), Some("v2"));
        assert!(delete_at(&path, "gws/oauth").unwrap());
        assert!(!delete_at(&path, "gws/oauth").unwrap());
        assert_eq!(get_at(&path, "system/api_key").as_deref(), Some("k-sys"));
    }

    #[test]
    fn malformed_file_reads_empty_and_recovers_on_write() {
        let path = temp_vault();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json {").unwrap();

        assert_eq!(get_at(&path, "system/api_key"), None);
        assert!(!delete_at(&path, "system/api_key").unwrap());

        set_at(&path, "system/api_key", "k").unwrap();
        assert_eq!(get_at(&path, "system/api_key").as_deref(), Some("k"));
    }

    #[test]
    fn unrelated_concurrent_updates_survive() {
        let path = temp_vault();
        std::thread::scope(|scope| {
            for key in ["first", "second", "third", "fourth"] {
                let path = &path;
                scope.spawn(move || set_at(path, key, "fixture").unwrap());
            }
        });
        assert_eq!(read(&path).len(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn vault_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_vault();
        set_at(&path, "system/api_key", "k").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    /// A vault file as shipped releases wrote it (envelope v1): the system
    /// API key, a ChatGPT registration blob, and a provider slot. Reading
    /// after an upgrade must find every login, and the first write of the
    /// new build must preserve the entries it did not touch.
    #[test]
    fn legacy_vault_keeps_every_login_across_a_write() {
        let path = temp_vault();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"version":1,"credentials":{"system/api_key":"k-sys","system/chatgpt-account-default":"{\"client_id\":\"issued\",\"subject\":\"user-1\",\"tokens\":null}","provider-slot":"k-provider"}}"#,
        )
        .unwrap();

        assert_eq!(get_at(&path, "system/api_key").as_deref(), Some("k-sys"));
        assert_eq!(
            get_at(&path, "provider-slot").as_deref(),
            Some("k-provider")
        );
        assert!(get_at(&path, "system/chatgpt-account-default")
            .is_some_and(|blob| blob.contains("user-1")));

        set_at(&path, "system/api_key", "k-rotated").unwrap();
        assert_eq!(
            get_at(&path, "system/api_key").as_deref(),
            Some("k-rotated")
        );
        assert_eq!(
            get_at(&path, "provider-slot").as_deref(),
            Some("k-provider")
        );
        assert!(get_at(&path, "system/chatgpt-account-default")
            .is_some_and(|blob| blob.contains("user-1")));
    }
}
