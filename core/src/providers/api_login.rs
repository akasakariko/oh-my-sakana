//! Credentials for interactive Responses providers. A key belongs to one
//! provider and one endpoint, never to a model slug or an environment variable.
use super::{configured, register_login, Preset, Provider};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

/// Durable Windows storage failed. A frontend may offer this exact destination
/// for this process only, leaving any previously saved login untouched.
#[derive(Debug)]
pub struct WindowsKeyNotStored(String);

impl std::fmt::Display for WindowsKeyNotStored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Windows Credential Manager could not safely save this key")
    }
}

impl std::error::Error for WindowsKeyNotStored {}

impl WindowsKeyNotStored {
    /// Called only after the user explicitly chooses temporary custody.
    pub fn use_for_this_process(&self, provider: &Provider, key: &str) -> Result<()> {
        ensure!(
            provider.login_slot().as_ref() == Some(&self.0),
            "provider destination changed"
        );
        provider.finish_login(Some(key), false)
    }
}

// Snapshot even a missing credential for this process. A login in *another*
// OMS process must not change the account of an already-open conversation
// when a mode change recreates its client. Only this process's explicit
// login updates the snapshot. This is also the memory-only fallback.
static SESSION_KEYS: LazyLock<Mutex<BTreeMap<String, Option<String>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// A missing map entry means "not known": a transient store error must leave
// it vacant. A pinned None is distinct: another process must not sign in an
// already-open, confirmed-signed-out session.
fn pin_key<'a, R>(
    keys: &'a mut BTreeMap<String, Option<String>>,
    slot: &str,
    read: R,
) -> Result<&'a Option<String>>
where
    R: FnOnce() -> Result<Option<String>>,
{
    use std::collections::btree_map::Entry;
    Ok(match keys.entry(slot.to_owned()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(read()?),
    })
}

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
        pin_key(&mut keys, &slot, || {
            if persist_keys() {
                crate::credentials::provider_key(&slot)
            } else {
                Ok(None)
            }
        })
        .ok()?
        .clone()
    }

    /// Dedicated enrolled headless lookup. Never activate or populate the
    /// ordinary registry, or parse its other credential values into a map.
    #[cfg(target_os = "linux")]
    pub(crate) fn native_headless_api_key(&self) -> Result<Option<String>> {
        ensure!(
            crate::swarm::counted_project_profile_supported(self),
            "blocked: unsupported native headless credential destination"
        );
        if let Some(key) = self.api_key_from_env() {
            return Ok(Some(key));
        }
        if !persist_keys() {
            return Ok(None);
        }
        let slot = self
            .login_slot()
            .context("blocked: selected credential slot unavailable")?;
        crate::credentials::headless_provider_key(&slot)
    }

    /// Only the exact existing, separately approved official Anthropic
    /// recipient may read its own key. Do not hydrate the ordinary registry.
    #[cfg(target_os = "linux")]
    pub(crate) fn native_anthropic_worker_key(&self) -> Result<Option<(String, &'static str)>> {
        let current = super::counted_headless_anthropic_profile()?;
        ensure!(
            &current == self,
            "blocked: selected Anthropic recipient changed"
        );
        if let Some(key) = self.api_key_from_env() {
            return Ok(Some((key, "ANTHROPIC_API_KEY from the current process")));
        }
        if !persist_keys() {
            return Ok(None);
        }
        let slot = self
            .login_slot()
            .context("blocked: selected Anthropic credential slot unavailable")?;
        crate::credentials::headless_provider_key(&slot)
            .map(|key| key.map(|key| (key, "existing saved official endpoint credential slot")))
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
        if cfg!(windows) && persist_keys() {
            "Windows Credential Manager"
        } else if cfg!(feature = "keychain") {
            "OS keychain"
        } else if persist_keys() {
            "owner-only credentials file (0600)"
        } else {
            "memory only, until OMS exits"
        }
    }

    /// Exact non-secret Windows Credential Manager target for this selected
    /// destination. Never enumerate other entries or retrieve a password here.
    pub fn windows_credential_target(&self) -> Option<String> {
        #[cfg(windows)]
        if persist_keys() {
            return crate::credentials::windows_provider_target(&self.login_slot()?);
        }
        None
    }

    /// Register a user-selected provider, with a masked key or its existing
    /// environment credential. Does not select a model or transmit anything.
    ///
    /// # Errors
    /// If the destination is unsafe, conflicting, or the credential store fails.
    pub fn finish_api_login(&self, key: Option<&str>) -> Result<()> {
        self.finish_login(key, true)
    }

    fn finish_login(&self, key: Option<&str>, try_persist: bool) -> Result<()> {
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
        // Check an existing marker without creating or truncating it. A marker
        // that cannot be reopened must not silently rotate an already-saved key.
        let marker = self
            .preset
            .filter(|_| pending_route.is_none() && !self.anthropic_gateway());
        if let Some(preset) = marker {
            let path = activation_path(preset.id())
                .context("no OMS home to remember the selected provider")?;
            match std::fs::File::options().append(true).open(path) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).context("remember selected provider for future sessions")
                }
            }
        }
        let activate = || -> Result<()> {
            if let Some((path, bytes)) = pending_route {
                crate::ioutils::write_atomic(&path, &bytes)
                    .context("remember selected provider route")?;
            } else if let Some(preset) = marker {
                // Preflight is not a promise: the marker may have been removed.
                remember_activation(preset.id())?;
            }
            register_login(self)
        };
        if let Some(key) = key {
            ensure!(
                self.api_key_from_env().is_none(),
                "configured environment key takes precedence"
            );
            ensure!(
                !key.is_empty() && key.len() <= 8192 && key.bytes().all(|b| b.is_ascii_graphic()),
                "expected a single API key without whitespace"
            );
            let durable = try_persist && persist_keys();
            let mut keys = SESSION_KEYS
                .lock()
                .map_err(|_| anyhow::anyhow!("credential store unavailable"))?;
            // Pin the old account in this process until activation succeeds.
            // A persisted write cannot be safely undone across simultaneous OMS sessions.
            if durable {
                // Refuse to rotate an unreadable, unpinned account. Cancellation
                // leaves it unknown so a later successful read can recover it.
                let saved = pin_key(&mut keys, &slot, || crate::credentials::provider_key(&slot))
                    .and_then(|_| crate::credentials::set_provider_key(&slot, key));
                #[cfg(all(windows, not(feature = "keychain")))]
                let saved = saved.with_context(|| WindowsKeyNotStored(slot.clone()));
                saved?;
                activate().context(
                    "API key saved, but provider setup did not finish. Fix the setup error, then restart OMS and select the saved key",
                )?;
            } else {
                activate()?;
            }
            // In particular, failed/cancelled temporary use never pins None.
            keys.insert(slot, Some(key.to_owned()));
            drop(keys);
        } else {
            ensure!(
                self.api_key().is_some(),
                "no existing credential for this provider"
            );
            activate()?;
        }
        Ok(())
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

// Outside explicit keychain builds, only the default OMS profile is durable.
// Windows uses Credential Manager, never a plaintext Windows file; Unix keeps
// its protected owner-only file. A custom SAKANA_HOME remains isolated.
fn persist_keys() -> bool {
    cfg!(feature = "keychain")
        || cfg!(any(unix, windows))
            && std::env::home_dir().is_some_and(|home| {
                crate::project_config::global_config_dir() == Some(home.join(".sakana"))
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    // Separate processes are essential: the process credential snapshot would
    // otherwise let every check pass even on the original memory-only build.
    #[cfg(all(windows, not(feature = "keychain")))]
    #[test]
    fn windows_restores_api_keys_in_fresh_processes() {
        const STEP: &str = "OMS_TEST_WINDOWS_LOGIN_STEP";
        if let Ok(step) = std::env::var(STEP) {
            verify_windows_step(&step);
            return;
        }
        // Only the temporary profile's isolated OS store is used by both
        // production OMS and fixture subprocesses.
        let profile = tempfile::tempdir().unwrap();
        let scope = uuid::Uuid::new_v4().to_string();
        std::fs::write(profile.path().join("fixture-228"), &scope).unwrap();
        let run = |step| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "providers::api_login::tests::windows_restores_api_keys_in_fresh_processes",
                ])
                .env_clear()
                .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
                .env("USERPROFILE", profile.path())
                .env("SAKANA_HOME", profile.path().join(".sakana"))
                .env("OMS_TEST_PROFILE_ID", &scope)
                .env(STEP, step)
                .output()
                .unwrap();
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed")
        };
        let binary = std::env::var_os("OMS_TEST_WINDOWS_CLI");
        assert!(
            binary.is_some() || std::env::var_os("CI").is_none(),
            "Windows CI must set OMS_TEST_WINDOWS_CLI to the OMS binary"
        );
        let stored = ["save", "saved", "transient-read", "saved"]
            .into_iter()
            .all(run);
        let cli = stored
            && binary.is_none_or(|binary| {
                let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../cli/tests/windows_provider_chats.py");
                std::process::Command::new("python")
                    .arg("-B")
                    .arg(script)
                    .arg(binary)
                    .arg(profile.path())
                    .status()
                    .is_ok_and(|s| s.success())
            });
        let verified = cli
            && [
                "rotate",
                "rotated",
                "blocked-marker",
                "rotated",
                "long",
                "after-long",
            ]
            .into_iter()
            .all(run);
        // Attempt cleanup even if any preceding child reported a failure.
        let removed = run("forget");
        assert!(
            verified && removed && run("missing"),
            "native credential continuity failed"
        );
    }

    #[cfg(all(windows, not(feature = "keychain")))]
    fn verify_windows_step(step: &str) {
        let fixtures = [
            (Preset::OpenCodeGo, "fixture-go"),
            (Preset::OpenAi, "fixture-openai"),
        ];
        let home = crate::project_config::global_config_dir().unwrap();
        let profile = std::env::home_dir().unwrap();
        assert_eq!(profile.join(".sakana"), home);
        assert_eq!(
            std::fs::read_to_string(profile.join("fixture-228")).unwrap(),
            std::env::var("OMS_TEST_PROFILE_ID").unwrap()
        );
        assert_eq!(
            Provider::login_storage_label(),
            "Windows Credential Manager"
        );
        if step == "transient-read" {
            recover_unavailable_windows_key();
            return;
        }
        for (preset, key) in fixtures {
            let p = preset.provider();
            match step {
                "save" => p.finish_api_login(Some(key)).unwrap(),
                "saved" | "rotated" => {
                    let p = configured().iter().find(|p| p.id == preset.id()).unwrap();
                    let expected = if step == "rotated" && preset == Preset::OpenAi {
                        "replacement-fixture"
                    } else {
                        key
                    };
                    assert!(p.api_key().as_deref() == Some(expected));
                    // The read-only target shown in /login must identify
                    // precisely this synthetic credential, not another slot.
                    let target = p.windows_credential_target().unwrap();
                    let entry =
                        keyring::Entry::new_with_target(&target, "oms-fixture", "probe").unwrap();
                    assert!(entry.get_password().is_ok_and(|value| value == expected));
                }
                "blocked-marker" if preset == Preset::OpenAi => {
                    let marker = activation_path(preset.id()).unwrap();
                    let original = std::fs::metadata(&marker).unwrap().permissions();
                    let mut readonly = original.clone();
                    readonly.set_readonly(true);
                    std::fs::set_permissions(&marker, readonly).unwrap();
                    let result = p.finish_api_login(Some("must-not-replace"));
                    std::fs::set_permissions(&marker, original).unwrap();
                    let error = result.unwrap_err();
                    assert!(error.to_string().contains("remember selected provider"));
                    assert!(error.downcast_ref::<WindowsKeyNotStored>().is_none());
                    assert!(p.api_key().as_deref() == Some("replacement-fixture"));
                }
                "blocked-marker" => {}
                "long" if preset == Preset::OpenCodeGo => {
                    exercise_temporary_key(&p);
                }
                "long" => {}
                "after-long" => {
                    let expected = if preset == Preset::OpenCodeGo {
                        "z".repeat(1280)
                    } else {
                        "replacement-fixture".to_owned()
                    };
                    assert!(p.api_key().as_deref() == Some(expected.as_str()));
                }
                "rotate" => {
                    if preset == Preset::OpenAi {
                        p.finish_api_login(Some("replacement-fixture")).unwrap();
                    }
                }
                "forget" => {
                    // Keep cleaning both slots after an incomplete save.
                    crate::credentials::delete_test_provider_key(&p.login_slot().unwrap()).unwrap();
                }
                "missing" => assert!(p.api_key().is_none()),
                _ => panic!("unknown fixture step"),
            }
        }
        assert!(!home.join("credentials.json").exists(), "no file fallback");
    }

    #[cfg(all(windows, not(feature = "keychain")))]
    fn recover_unavailable_windows_key() {
        // This exact test runs in its own process against a synthetic profile.
        // Only replace its in-process test adapter; never move a home or vault.
        struct Unreadable;
        impl keyring::credential::CredentialBuilderApi for Unreadable {
            fn build(
                &self,
                _: Option<&str>,
                _: &str,
                _: &str,
            ) -> keyring::Result<Box<keyring::Credential>> {
                Ok(Box::new(Self))
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        impl keyring::credential::CredentialApi for Unreadable {
            fn get_secret(&self) -> keyring::Result<Vec<u8>> {
                Err(keyring::Error::NoStorageAccess(
                    std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
                ))
            }

            fn set_secret(&self, _: &[u8]) -> keyring::Result<()> {
                panic!("must not replace an unknown account")
            }

            fn delete_credential(&self) -> keyring::Result<()> {
                panic!("must not delete the saved fixture")
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        keyring::set_default_credential_builder(Box::new(Unreadable));
        let p = Preset::OpenAi.provider();
        assert!(p.api_key().is_none());
        let err = p.finish_api_login(Some("must-not-rotate")).unwrap_err();
        assert!(err.downcast_ref::<WindowsKeyNotStored>().is_some());
        // Simulate recovery, then actually retrieve the previously seeded key
        // from native Credential Manager and resume the same process's login.
        keyring::set_default_credential_builder(keyring::windows::default_credential_builder());
        assert!(p.api_key().as_deref() == Some("fixture-openai"));
        p.finish_api_login(None).unwrap();
        assert!(p.api_key().as_deref() == Some("fixture-openai"));
    }

    #[cfg(all(windows, not(feature = "keychain")))]
    fn exercise_temporary_key(provider: &Provider) {
        let mut current = "z".repeat(1280);
        provider.finish_api_login(Some(&current)).unwrap();
        for length in [1281, 8192] {
            let temporary = "x".repeat(length);
            let error = provider.finish_api_login(Some(&temporary)).unwrap_err();
            let retry = error.downcast_ref::<WindowsKeyNotStored>().unwrap();
            // Cancelling at the prompt keeps the current account. A temporary
            // selection changes RAM only; the next independent process must
            // still observe the original 1,280-character saved credential.
            assert!(provider.api_key().as_ref() == Some(&current));
            retry.use_for_this_process(provider, &temporary).unwrap();
            assert!(provider.api_key().as_ref() == Some(&temporary));
            current = temporary;
        }
        assert!(provider
            .finish_api_login(Some(&"x".repeat(8193)))
            .unwrap_err()
            .downcast_ref::<WindowsKeyNotStored>()
            .is_none());
    }

    #[test]
    fn temporary_read_failure_is_not_a_missing_or_changed_account() {
        let mut keys = BTreeMap::new();
        let failed = || anyhow::bail!("fixture vault unavailable");
        assert!(pin_key(&mut keys, "provider-a", failed).is_err());
        assert!(!keys.contains_key("provider-a"));
        assert_eq!(
            pin_key(&mut keys, "provider-a", || Ok(Some("original".into())))
                .unwrap()
                .as_deref(),
            Some("original")
        );
        // Once identified, an account is not refreshed from another process.
        assert_eq!(
            pin_key(&mut keys, "provider-a", failed).unwrap().as_deref(),
            Some("original")
        );
        assert!(pin_key(&mut keys, "provider-b", || Ok(None))
            .unwrap()
            .is_none());
        assert!(
            pin_key(&mut keys, "provider-b", || Ok(Some("other".into())))
                .unwrap()
                .is_none()
        );
    }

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
