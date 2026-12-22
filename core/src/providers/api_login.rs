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
    activation_path(id).is_some_and(|path| path.is_file()) || super::direct::has_saved_route(id)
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
        if !p.is_chatgpt() && !p.disabled_custom() && !choices.contains(p) {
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
        self.check_api_route()?;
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
        if self.disabled_custom() {
            return None;
        }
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

    /// Register a user-selected provider, with a masked key or its existing
    /// environment credential. Does not select a model or transmit anything.
    ///
    /// # Errors
    /// If the destination is unsafe, conflicting, or the credential store fails.
    pub fn finish_api_login(&self, key: Option<&str>) -> Result<()> {
        super::check()?;
        let choices = api_login_choices();
        let pending_route = if choices.contains(self) {
            None
        } else {
            Some(
                super::direct::pending_route(self, &choices)
                    .context("provider not available for login")?,
            )
        };
        if let Some(preset) = self.preset {
            let existing = key.is_none().then(|| self.api_key()).flatten();
            preset.validate_login_key(
                key.or(existing.as_deref())
                    .context("missing provider credential")?,
            )?;
        }
        let slot = self
            .login_slot()
            .context("unsupported API-key destination")?;
        let _route_lock = pending_route
            .as_ref()
            .map(|(path, bytes)| lock_new_route(path, bytes))
            .transpose()
            .context("remember selected provider route")?;
        if let Some(key) = key {
            ensure!(
                self.api_key_from_env().is_none(),
                "configured environment key takes precedence"
            );
            ensure!(
                !key.is_empty() && key.len() <= 8192 && key.bytes().all(|b| b.is_ascii_graphic()),
                "expected a single API key without whitespace"
            );
            if persist_keys() {
                crate::credentials::set_provider_key(&slot, key)?;
            }
            SESSION_KEYS
                .lock()
                .map_err(|_| anyhow::anyhow!("credential store unavailable"))?
                .insert(slot, Some(key.to_owned()));
        } else {
            ensure!(
                self.api_key().is_some(),
                "no existing credential for this provider"
            );
        }
        if let Some((path, bytes)) = pending_route {
            crate::ioutils::write_atomic(&path, &bytes)
                .context("remember selected provider route")?;
        } else if let Some(preset) = self.preset.filter(|_| !self.anthropic_gateway()) {
            remember_activation(preset.id())?;
        }
        register_login(self)
    }
}

// A second OMS may have opened the same initially empty Azure wizard. Check
// the persisted binding before accepting the key, and keep that decision and
// the route commit in the same cross-process critical section.
fn lock_new_route(path: &std::path::Path, expected: &[u8]) -> Result<std::fs::File> {
    std::fs::create_dir_all(path.parent().context("provider route has no parent")?)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path.with_extension("lock"))?;
    file.lock()?;
    match std::fs::read(path) {
        Ok(saved) => ensure!(
            saved == expected,
            "A different provider route is already saved"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(file)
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
    fn anthropic_key_slots_isolate_official_and_each_gateway_path() {
        let official = Preset::Anthropic.provider();
        let configured = |base| {
            super::super::anthropic::gateway(
                &serde_json::json!({"builtin":"anthropic-gateway","base_url":base}),
            )
            .unwrap()
        };
        let a = configured("https://gateway.invalid/tenant-a/v1");
        let b = configured("https://gateway.invalid/tenant-b/v1");
        let c = configured("https://gateway.invalid:8443/tenant-a/v1");
        let slots: std::collections::BTreeSet<_> = [official, a, b, c]
            .map(|p| p.login_slot().unwrap())
            .into_iter()
            .collect();
        assert_eq!(slots.len(), 4);
    }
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
