//! Read only bounded, local routing metadata. Ordinary interactive startup
//! retains its forgiving defaults; a counted launch may default only on absence.
use super::SwarmUserConfig;
use anyhow::{ensure, Context, Result};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, Metadata, OpenOptions};
use serde::{Deserialize, Serialize};
use std::io::{self, Read as _};
use std::path::Path;

const LIMIT: u64 = 4 * 1024 * 1024;
const STATE_ERROR: &str =
    "blocked: saved account/model preference is invalid or unreadable; no provider request";
const CONFIG_ERROR: &str =
    "blocked: saved swarm configuration is invalid or unreadable; no provider request";

/// The existing CLI model/account selection, shared by normal and counted entry.
#[derive(Debug, Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedModelSelection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Provider/account namespace for new picks. Older state had a bare model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Older files described a model namespace, not a durable provider choice.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub active: bool,
    /// Absent means the model's default level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

fn regular(meta: &Metadata) -> bool {
    #[cfg(unix)]
    if cap_std::fs::MetadataExt::nlink(meta) != 1 {
        return false;
    }
    meta.is_file() && meta.len() <= LIMIT
}

/// Only used on fixed OMS metadata file names. Distinguish no leaf from a
/// broken link, a directory/device, or failure reading an existing file.
pub fn read(path: &Path) -> io::Result<Option<String>> {
    let leaf = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let dir = match Dir::open_ambient_dir(parent, cap_std::ambient_authority()) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A dangling profile directory is not an absent profile.
            return match std::fs::symlink_metadata(parent) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                _ => Err(e),
            };
        }
        Err(e) => return Err(e),
    };
    match dir.symlink_metadata(leaf) {
        Ok(meta) if regular(&meta) => {}
        Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    let f = dir.open_with(leaf, &options)?;
    if !regular(&f.metadata()?) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut source = f.take(LIMIT + 1);
    let mut text = String::new();
    source.read_to_string(&mut text)?;
    if source.limit() == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(text))
}

pub(super) fn saved_selection() -> Result<SavedModelSelection> {
    let path = crate::project_config::global_config_dir()
        .context(STATE_ERROR)?
        .join("state.json");
    selection_at(&path)
}

fn selection_at(path: &Path) -> Result<SavedModelSelection> {
    let Some(text) = read(path).map_err(|_| anyhow::anyhow!(STATE_ERROR))? else {
        return Ok(SavedModelSelection::default());
    };
    // The ordinary UI can ignore unknown preferences for forward compatibility.
    // A counted launch cannot guess whether a misspelled key would have
    // changed the account, model, or effort. Check only names without
    // retaining the values; the typed decoder below also rejects duplicates.
    let fields: std::collections::BTreeMap<String, serde::de::IgnoredAny> =
        serde_json::from_str(&text).map_err(|_| anyhow::anyhow!(STATE_ERROR))?;
    ensure!(
        fields.keys().all(|name| matches!(
            name.as_str(),
            "model" | "provider" | "active" | "reasoningEffort"
        )),
        STATE_ERROR
    );
    let selection: SavedModelSelection =
        serde_json::from_str(&text).map_err(|_| anyhow::anyhow!(STATE_ERROR))?;
    ensure!(
        !selection.active
            || selection
                .provider
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty()),
        STATE_ERROR
    );
    Ok(selection)
}

pub(super) fn swarm_config() -> Result<SwarmUserConfig> {
    let path = crate::project_config::global_config_path().context(CONFIG_ERROR)?;
    config_at(&path)
}

fn config_at(path: &Path) -> Result<SwarmUserConfig> {
    let invalid = || anyhow::anyhow!(CONFIG_ERROR);
    let Some(text) = read(path).map_err(|_| invalid())? else {
        return Ok(SwarmUserConfig::default());
    };
    let mut doc: toml::Table = toml::from_str(&text).map_err(|_| invalid())?;
    let Some(runtime) = doc.remove("runtime") else {
        return Ok(SwarmUserConfig::default());
    };
    let toml::Value::Table(mut runtime) = runtime else {
        return Err(invalid());
    };
    let Some(section) = runtime.remove("swarm") else {
        return Ok(SwarmUserConfig::default());
    };
    check_config_shape(&section)?;
    let config: SwarmUserConfig = section.try_into().map_err(|_| invalid())?;
    for limits in config.presets.values() {
        limits.validate().map_err(|_| invalid())?;
    }
    ensure!(
        config
            .pricing
            .values()
            .all(super::ModelPricing::valid_rates),
        CONFIG_ERROR
    );
    Ok(config)
}

/// Unknown names in an owned table can be a user's intended restriction.
/// Other [runtime.*] sections are neither validated nor interpreted here.
fn check_config_shape(section: &toml::Value) -> Result<()> {
    fn named<'a>(value: &'a toml::Value, keys: &[&str]) -> Result<&'a toml::Table> {
        let table = value.as_table().context(CONFIG_ERROR)?;
        ensure!(
            table.keys().all(|k| keys.contains(&k.as_str())),
            CONFIG_ERROR
        );
        Ok(table)
    }
    let swarm = named(
        section,
        &[
            "default_preset",
            "allow_cross_provider_context",
            "allowed_providers",
            "roles",
            "presets",
            "pricing",
        ],
    )?;
    if let Some(roles) = swarm.get("roles") {
        named(roles, &["coordinator", "worker", "reviewer", "verifier"])?;
    }
    for (key, fields) in [
        ("presets", ["max_agents", "max_rounds", "token_budget"]),
        (
            "pricing",
            [
                "input_usd_per_million",
                "output_usd_per_million",
                "cached_input_usd_per_million",
            ],
        ),
    ] {
        if let Some(value) = swarm.get(key) {
            let rows = value.as_table().context(CONFIG_ERROR)?;
            for row in rows.values() {
                named(row, &fields)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn counted_metadata_defaults_only_on_absent_section_or_file() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = temp.path().join("config.toml");
        let state = temp.path().join("state.json");
        assert_eq!(config_at(&cfg).unwrap(), SwarmUserConfig::default());
        assert_eq!(
            selection_at(&state).unwrap(),
            SavedModelSelection::default()
        );
        fs::write(&cfg, "[runtime.other]\nx = 42").unwrap();
        assert_eq!(config_at(&cfg).unwrap(), SwarmUserConfig::default());
        fs::write(&cfg, "[runtime.swarm.roles]\nworker = 'openai/test'").unwrap();
        assert_eq!(
            config_at(&cfg).unwrap().roles.worker.as_deref(),
            Some("openai/test")
        );
        fs::write(
            &state,
            r#"{"provider":"other","model":"test","active":true}"#,
        )
        .unwrap();
        assert_eq!(
            selection_at(&state).unwrap().provider.as_deref(),
            Some("other")
        );
        fs::write(&state, "{}").unwrap();
        assert_eq!(
            selection_at(&state).unwrap(),
            SavedModelSelection::default()
        );
        fs::write(&state, r#"{"model":"test"}"#).unwrap();
        assert!(!selection_at(&state).unwrap().active); // Legacy saved model, not an active account.
    }

    #[test]
    fn counted_metadata_errors_are_opaque_and_never_choose_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = temp.path().join("config.toml");
        let state = temp.path().join("state.json");
        for text in [
            "runtime = 'private-marker'",
            "[runtime]\nswarm = 4",
            "[runtime.swarm.roles]\nworker = ['private-marker']",
            "[runtime.swarm]\ndefault_preset = 'private-marker'",
            "[runtime.swarm.presets.eco]\nmax_agents=1\nmax_rounds=1\ntoken_budget=0",
            "[runtime.swarm]\nroles=[]",
            "[runtime.swarm.presets]\neco=[1,1,100]",
            "[runtime.swarm]\nmax_token_budget=100\nworker=42",
            "[runtime.swarm.roles]\nwroker='private-marker'",
            "[runtime.swarm.presets.eco]\nmax_agents=1\nmax_rounds=1\ntoken_budget=100\nmax_token_budget=1",
            "[runtime.swarm.pricing.test]\ninput_usd_per_million=1\noutput_usd_per_million=2\nunknown_rate=0",
            "[runtime.swarm.pricing.test]\ninput_usd_per_million=-1\noutput_usd_per_million=2",
            "[runtime.swarm.pricing.test]\ninput_usd_per_million=1\noutput_usd_per_million=nan",
            "[runtime.swarm.pricing.test]\ninput_usd_per_million=1\noutput_usd_per_million=2\ncached_input_usd_per_million=inf",
            "bad TOML private-marker",
        ] {
            fs::write(&cfg, text).unwrap();
            assert_eq!(config_at(&cfg).unwrap_err().to_string(), CONFIG_ERROR);
        }
        for text in [
            r#"{"provider":"private-marker","active":"yes"}"#,
            "[]",
            "null",
            r#"{"active":true}"#,
            r#"{"provider":"one","provider":"two"}"#,
            r#"{"provider":"builtin/openai","active":true,"model":"test","reasoning_effort":"high"}"#,
            "broken private-marker",
        ] {
            fs::write(&state, text).unwrap();
            assert_eq!(selection_at(&state).unwrap_err().to_string(), STATE_ERROR);
        }
        // The persisted DTO is still lenient for ordinary UI/older clients.
        let ordinary: SavedModelSelection =
            serde_json::from_str(r#"{"model":"test","future_ui_field":true}"#).unwrap();
        assert_eq!(ordinary.model.as_deref(), Some("test"));
        let oversized = temp.path().join("oversized.json");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        assert_eq!(
            selection_at(&oversized).unwrap_err().to_string(),
            STATE_ERROR
        );
        assert_eq!(
            selection_at(temp.path()).unwrap_err().to_string(),
            STATE_ERROR
        );
        #[cfg(unix)]
        {
            let link = temp.path().join("dangling");
            std::os::unix::fs::symlink(temp.path().join("absent"), &link).unwrap();
            assert!(selection_at(&link).is_err());
            assert!(selection_at(&link.join("state.json")).is_err());
            let hard_link = temp.path().join("also-state.json");
            fs::hard_link(&state, &hard_link).unwrap();
            assert!(read(&hard_link).is_err());
        }
    }
}
