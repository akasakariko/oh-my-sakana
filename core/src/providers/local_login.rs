//! Ollama registration persists only an explicitly selected origin, never a key.
use super::{api_login, configured, register_login, Preset, Provider};
use anyhow::{ensure, Context, Result};

/// Construct a direct Ollama transport. This does not discover or contact a server.
pub fn local_ollama(host: &str) -> Result<Provider> {
    let mut provider = Preset::Ollama.provider();
    let host = host.trim();
    ensure!(!host.contains('\\'), "enter a server origin without a path");
    let url = reqwest::Url::parse(host)
        .ok()
        .context("enter an HTTP or HTTPS origin, without credentials or a path")?;
    ensure!(
        matches!(url.path(), "" | "/") && !host.chars().any(char::is_control),
        "enter the server origin without a path"
    );
    let hostname = url
        .host_str()
        .context("missing Ollama host")?
        .trim_end_matches('.');
    ensure!(
        hostname != "ollama.com" && !hostname.ends_with(".ollama.com"),
        "select a self-hosted Ollama server, not Ollama Cloud"
    );
    // Use the same userinfo, query, fragment and HTTP loopback policy as other
    // explicitly selected transports. Never echo an unvalidated URL.
    provider.base_url = host.to_owned();
    provider.login_endpoint()?;
    provider.base_url = format!("{}/v1", url.origin().ascii_serialization());
    Ok(provider)
}

/// Read the explicitly registered host, or use loopback on first setup.
/// Invalid saved data is an error, not permission to try a different server.
pub fn saved_ollama() -> Result<Provider> {
    let Some(path) = api_login::activation_path("ollama") else {
        return Ok(Preset::Ollama.provider());
    };
    match std::fs::read_to_string(path) {
        Ok(host) => local_ollama(&host),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Preset::Ollama.provider()),
        Err(error) => Err(error).context("read the registered Ollama host"),
    }
}

/// Register after explicit confirmation. Already-running clients keep their
/// original host; replacing it is effective on the next launch only.
pub fn register_ollama(provider: &Provider) -> Result<bool> {
    super::check()?;
    ensure!(provider.is_ollama(), "not the local Ollama provider");
    let origin = provider
        .base_url
        .strip_suffix("/v1")
        .context("invalid Ollama origin")?;
    ensure!(
        local_ollama(origin)? == *provider,
        "invalid Ollama transport"
    );
    let existing = configured().iter().find(|p| p.id == provider.id);
    ensure!(
        existing.is_none_or(Provider::is_ollama),
        "a custom provider already uses the ollama ID"
    );
    let path =
        api_login::activation_path("ollama").context("no OMS home to remember the Ollama host")?;
    crate::ioutils::write_atomic(&path, origin.as_bytes())
        .context("save the selected Ollama host")?;
    if existing.is_some_and(|p| p != provider) {
        return Ok(false);
    }
    register_login(provider)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_is_canonical_and_never_selects_cloud_or_credentials() {
        for bad in [
            "https://ollama.com",
            "https://api.ollama.com.",
            "http://remote.invalid",
            "https://user:secret@remote.invalid",
            "https://remote.invalid?key=secret",
            "https://remote.invalid#part",
            "https://remote.invalid/v1",
        ] {
            assert!(local_ollama(bad).is_err(), "{bad}");
        }
        let local = local_ollama("http://127.0.0.1:1234/").unwrap();
        assert_eq!(local.base_url, "http://127.0.0.1:1234/v1");
        assert!(local.api_key().is_none());
        assert!(local.required_api_key_env().is_none());
        let other = local_ollama("https://ollama.example").unwrap();
        assert_ne!(local.session_key(), other.session_key());
    }
}
