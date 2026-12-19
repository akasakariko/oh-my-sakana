//! Credentials for interactive Responses providers. A key belongs to one
//! provider and one endpoint, never to a model slug or an environment variable.
use super::{configured, register_login, Preset, Provider};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

// Snapshot even a missing credential for this process. A login in *another*
// OMS process must not change the account of an already-open conversation
// when a mode change recreates its client. Only this process's explicit
// login updates the snapshot. This is also the memory-only fallback.
static SESSION_KEYS: LazyLock<Mutex<BTreeMap<String, Option<String>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// Each empty marker names only a pinned integration explicitly selected
// through /login, independent of where its credential came from.
fn activation_path(id: &str) -> Option<PathBuf> {
    Some(
        crate::project_config::global_config_dir()?
            .join("enabled-providers")
            .join(id),
    )
}

pub(super) fn enabled_at_login(id: &str) -> bool {
    activation_path(id).is_some_and(|path| path.is_file())
}

pub(super) fn remember_activation(id: &str) -> Result<()> {
    let path = activation_path(id).context("no OMS home to remember the selected provider")?;
    std::fs::create_dir_all(path.parent().context("no activation directory")?)?;
    // Do not truncate existing state. The credential is never written here.
    std::fs::File::options()
        .create(true)
        .append(true)
        .open(path)
        .context("remember selected provider for future sessions")?;
    Ok(())
}

pub(super) fn conflicts(a: &Provider, b: &Provider) -> bool {
    a.id == b.id
        || a.cache_key() == b.cache_key()
        || a.env_keys.api_key.is_some() && a.env_keys.api_key == b.env_keys.api_key
}

/// Pinned providers first; preserve configured endpoints and their exact identity.
/// A custom entry colliding with a preset is never passed off as that preset.
pub fn api_login_choices() -> Vec<Provider> {
    let mut choices = Vec::new();
    for p in Preset::ALL.map(Preset::provider) {
        if !configured()
            .iter()
            .any(|other| other != &p && conflicts(other, &p))
        {
            choices.push(p);
        }
    }
    for p in configured() {
        if !p.is_chatgpt() && !choices.contains(p) {
            choices.push(p.clone());
        }
    }
    choices
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "keep interactive credential handling together"
)]
impl Provider {
    /// Shown verbatim only after validation. Don't echo URLs containing secrets.
    pub fn login_endpoint(&self) -> Result<String> {
        let endpoint = self.resolved_base_url();
        let url = reqwest::Url::parse(&endpoint)
            .ok()
            .context("invalid provider URL")?;
        ensure!(
            !endpoint.chars().any(char::is_control)
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "login requires a provider URL without user information, query or fragment"
        );
        let loopback = url.host_str().is_some_and(|h| {
            h == "localhost"
                || h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        ensure!(
            url.scheme() == "https" || url.scheme() == "http" && loopback,
            "use HTTPS or a loopback endpoint for API-key login"
        );
        Ok(endpoint.trim_end_matches('/').to_owned())
    }

    fn login_slot(&self) -> Option<String> {
        if self.is_chatgpt() {
            return None;
        }
        let mut digest = Sha256::new();
        digest.update(self.cache_key().as_bytes());
        digest.update([0]);
        digest.update(self.login_endpoint().ok()?);
        Some(format!("responses-{:x}", digest.finalize()))
    }

    pub(super) fn stored_login_key(&self) -> Option<String> {
        let slot = self.login_slot()?;
        let mut keys = SESSION_KEYS.lock().ok()?;
        keys.entry(slot.clone())
            .or_insert_with(|| {
                persist_keys()
                    .then(|| crate::credentials::provider_key(&slot))
                    .flatten()
            })
            .clone()
    }

    /// Explicit environment configuration always takes precedence.
    pub fn api_key(&self) -> Option<String> {
        self.api_key_from_env().or_else(|| self.stored_login_key())
    }

    /// Safe description of custody, before the user enters a secret.
    pub fn login_storage_label() -> &'static str {
        if cfg!(feature = "keychain") {
            "OS keychain"
        } else if persist_keys() {
            "owner-only credentials file (0600)"
        } else {
            "memory only, until OMS exits"
        }
    }

    /// Open the official Sakana console and verify the callback key before
    /// replacing any saved credential. Dropping this future closes the listener.
    ///
    /// # Errors
    /// If the browser, callback, catalog check or credential store fails.
    pub async fn sign_in_with_sakana(&self) -> Result<()> {
        ensure!(
            self == &Preset::SakanaAi.provider(),
            "expected the Sakana AI preset"
        );
        let console = self
            .sakana_console_url()
            .context("missing Sakana console URL")?;
        let login = crate::login::BrowserLogin::start(&console).await?;
        open::that_detached(&login.url)?;
        let key = login.finish().await?.api_key;
        validate_key(&key)?;
        // A failed provider response may include the submitted credential.
        crate::model_catalog::store_fetch(self, &key)
            .await
            .map_err(|_| anyhow::anyhow!("Sakana AI could not verify the key"))?;
        self.finish_api_login(Some(&key))
    }

    /// Register a user-selected provider, with a masked key or its existing
    /// environment credential. Does not select a model or transmit anything.
    ///
    /// # Errors
    /// If the destination is unsafe, conflicting, or the credential store fails.
    pub fn finish_api_login(&self, key: Option<&str>) -> Result<()> {
        super::check()?;
        ensure!(
            api_login_choices().contains(self),
            "provider not available for login"
        );
        let slot = self
            .login_slot()
            .context("unsupported API-key destination")?;
        if let Some(key) = key {
            ensure!(
                self.api_key_from_env().is_none(),
                "configured environment key takes precedence"
            );
            validate_key(key)?;
        } else {
            ensure!(
                self.api_key().is_some(),
                "no existing credential for this provider"
            );
        }
        // A failed activation must leave both the saved and live key intact.
        if let Some(preset) = self.preset {
            remember_activation(preset.id())?;
        }
        if let Some(key) = key {
            let mut keys = SESSION_KEYS
                .lock()
                .map_err(|_| anyhow::anyhow!("credential store unavailable"))?;
            if persist_keys() {
                crate::credentials::set_provider_key(&slot, key)?;
            }
            keys.insert(slot, Some(key.to_owned()));
        }
        register_login(self)
    }
}

fn validate_key(key: &str) -> Result<()> {
    ensure!(
        !key.is_empty() && key.len() <= 8192 && key.bytes().all(|b| b.is_ascii_graphic()),
        "expected a single API key without whitespace"
    );
    Ok(())
}

// The file fallback is safe only on Unix and in the sandbox's protected
// default credential location. An overridden SAKANA_HOME may be a workspace.
fn persist_keys() -> bool {
    cfg!(feature = "keychain")
        || cfg!(unix)
            && std::env::home_dir().is_some_and(|home| {
                crate::project_config::global_config_dir() == Some(home.join(".sakana"))
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_follow_transport_not_display_name() {
        let pinned = Preset::DeepSeek.provider();
        let mut other = super::super::bundled().clone();
        other.id.clone_from(&pinned.id);
        other.env_keys = Default::default();
        other.base_url.clone_from(&pinned.base_url);
        assert!(!pinned.login_slot().unwrap().contains('/')); // deliberately outside module namespaces
        assert_ne!(other.login_slot(), pinned.login_slot());
        let before = other.login_slot().unwrap();
        other.base_url.push_str("/second");
        assert_ne!(other.login_slot().unwrap(), before);
        for url in [
            "http://remote.invalid",
            "https://name:password@example.com",
            "https://example.com?token=value",
        ] {
            other.base_url = url.into();
            assert!(other.login_slot().is_none());
        }
    }
}
