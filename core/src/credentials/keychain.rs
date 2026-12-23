//! OS credential store via `keyring`: macOS Keychain, Windows Credential
//! Manager, Linux Secret Service. One entry per blob, account
//! `cred:<namespace>/<key>`.

use anyhow::{Context, Result};

use super::KeyStore;

// Only the native store's explicit "no entry" is a confirmed absence.
pub(super) fn lookup(qualified: &str) -> Result<Option<String>> {
    match entry(qualified)?.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        // Backend diagnostics can contain entry metadata. Expose only the
        // availability failure to the caller; never print a credential.
        Err(_) => anyhow::bail!("credential store entry could not be read"),
    }
}

#[cfg(feature = "keychain")]
pub fn get(qualified: &str) -> Option<String> {
    lookup(qualified)
        .inspect_err(|_| log::warn!("keychain read failed for {qualified}"))
        .ok()
        .flatten()
}

// This obtains only the native entry descriptor, not its stored password.
#[cfg(windows)]
pub(super) fn provider_target(qualified: &str) -> Option<String> {
    Some(
        entry(qualified)
            .ok()?
            .get_credential()
            .downcast_ref::<keyring::windows::WinCredential>()?
            .target_name
            .clone(),
    )
}

pub fn set(qualified: &str, value: &str) -> Result<KeyStore> {
    entry(qualified)?
        .set_password(value)
        .context("write keychain entry")?;
    Ok(KeyStore::Keychain)
}

#[cfg(any(feature = "keychain", test))]
pub fn delete(qualified: &str) -> Result<bool> {
    match entry(qualified)?.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(e) => Err(e).context("delete keychain entry"),
    }
}

fn entry(qualified: &str) -> Result<keyring::Entry> {
    #[cfg(all(windows, not(feature = "keychain")))]
    let service = windows_profile_service()?;
    // Existing explicit keychain builds must keep their original service.
    #[cfg(not(all(windows, not(feature = "keychain"))))]
    let service = "sakanacode";
    keyring::Entry::new(service.as_ref(), &format!("cred:{qualified}"))
        .context("open keychain entry")
}

// Unlike a vault file, Credential Manager is shared across a user's profile
// directories. Scope the new default Windows backend to the default profile;
// neither a redirected HOME nor a test profile can adopt another one's keys.
// Canonicalize the existing profile root so ordinary path aliases stay stable.
#[cfg(all(windows, not(feature = "keychain")))]
fn windows_profile_service() -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::windows::ffi::OsStrExt as _;

    let home = std::env::home_dir().context("no default Windows profile")?;
    anyhow::ensure!(
        crate::project_config::global_config_dir() == Some(home.join(".sakana")),
        "Windows credential storage is limited to the default OMS profile"
    );
    let root = home.canonicalize().context("identify Windows profile")?;
    let mut digest = Sha256::new();
    for unit in root.as_os_str().encode_wide() {
        digest.update(unit.to_le_bytes());
    }
    Ok(format!("oh-my-sakana/api-v1/{:x}", digest.finalize()))
}
