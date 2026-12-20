//! Explicit MCP bearer variable family. Capture before multithreaded
//! startup, not at discovery, so ordinary child processes never inherit the
//! captured credentials. The SDK receives only the one token for a fixed TLS
//! endpoint. No Debug, Serialize, status, or logging path for the map.
use std::collections::BTreeMap;
use std::sync::OnceLock;

static BEARERS: OnceLock<BTreeMap<String, String>> = OnceLock::new();

/// Move MCP-specific bearer tokens from the environment into process memory.
/// Hosts that do not supply this entry point have no environment credentials.
///
/// # Safety
/// On Unix this must be called on the only thread in the process, before
/// starting the async runtime or any library that spawns worker threads.
pub unsafe fn capture_bearers_before_threads(profile_enabled: bool) {
    BEARERS.get_or_init(|| {
        let mut values = BTreeMap::new();
        for (key, value) in std::env::vars_os() {
            let Some(name) = key.to_str() else {
                continue;
            };
            if !name.starts_with("OMS_MCP_") || !name.ends_with("_TOKEN") {
                continue;
            }
            std::env::remove_var(&key);
            if !profile_enabled {
                continue;
            }
            if name.len() > 96
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                continue;
            }
            if let Ok(token) = value.into_string() {
                if !token.is_empty()
                    && token.len() <= 8192
                    && token.bytes().all(|b| b.is_ascii_graphic())
                {
                    values.insert(name.to_owned(), token);
                }
            }
        }
        values
    });
}

pub(super) fn bearer_value(name: &str) -> Option<&'static str> {
    if crate::providers::api_key_envs()
        .iter()
        .any(|k| k.eq_ignore_ascii_case(name))
    {
        return None;
    }
    BEARERS.get()?.get(name).map(String::as_str)
}
