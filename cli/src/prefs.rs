//! The persisted `/model` pick, in `$SAKANA_HOME/state.json`.
//!
//! Not in `config.toml`: that file is hand-authored, and rewriting it on every
//! pick would destroy its comments and formatting.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const STATE_FILE_NAME: &str = "state.json";

/// The persisted CLI state.
#[derive(Debug, Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Provider/account namespace for new picks. Older state had a bare model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Absent means the model's default level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

fn state_file_path(provider: &sakanacode_core::providers::Provider) -> Option<PathBuf> {
    // The config path helper owns the `$SAKANA_HOME` resolution.
    let config = sakanacode_core::project_config::global_config_path()?;
    if provider.is_chatgpt() {
        return Some(
            config
                .parent()?
                .join(format!("state-{}.json", provider.cache_key())),
        );
    }
    Some(config.parent()?.join(STATE_FILE_NAME))
}

/// The saved defaults; a missing or malformed file reads as empty rather than
/// failing startup.
pub fn load() -> ModelPrefs {
    load_for(sakanacode_core::providers::active())
}

pub fn load_for(provider: &sakanacode_core::providers::Provider) -> ModelPrefs {
    let mut prefs = state_file_path(provider)
        .map(|path| load_from(&path))
        .unwrap_or_default();
    if let Some(key) = &prefs.provider {
        let Some(p) = sakanacode_core::providers::configured()
            .iter()
            .find(|p| p.cache_key().as_ref() == key)
        else {
            return ModelPrefs::default();
        };
        prefs.model = prefs.model.map(|slug| p.reference(&slug));
    } else {
        // Old state always stored a raw slug under the default provider.
        prefs.model = prefs.model.map(|slug| provider.reference(&slug));
    }
    prefs
}

/// Persist a `/model` pick as the default for future runs.
pub fn save(model: &str, effort: Option<&str>) -> Result<()> {
    let path = state_file_path(sakanacode_core::providers::active())
        .context("no home directory for the state file")?;
    save_to(&path, model, effort)
}

fn load_from(path: &Path) -> ModelPrefs {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Atomic write (temp file + rename): a crash mid-write must not leave an
/// unparseable state file.
fn save_to(path: &Path, model: &str, effort: Option<&str>) -> Result<()> {
    let (p, slug) = sakanacode_core::providers::selection(model)?;
    let prefs = ModelPrefs {
        provider: Some(p.cache_key().into_owned()),
        model: Some(slug.to_owned()),
        reasoning_effort: effort.map(str::to_owned),
    };
    let json = serde_json::to_string_pretty(&prefs).context("serialize model default")?;
    let parent = path.parent().context("state file has no parent dir")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create state dir {}", parent.display()))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename into {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Path-parametrized internals only — no env mutation, so these run
    //! safely in parallel.

    use super::*;

    fn temp_state() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("sakanacode-prefs-test-{nanos}-{seq}/state.json"))
    }

    #[test]
    fn round_trips_model_and_effort() {
        let path = temp_state();
        save_to(&path, "fugu-ultra", Some("xhigh")).expect("save");
        let prefs = load_from(&path);
        assert_eq!(prefs.model.as_deref(), Some("fugu-ultra"));
        assert_eq!(prefs.reasoning_effort.as_deref(), Some("xhigh"));

        // Re-saving with no effort drops the key entirely.
        save_to(&path, "fugu", None).expect("re-save");
        let prefs = load_from(&path);
        assert_eq!(prefs.model.as_deref(), Some("fugu"));
        assert_eq!(prefs.reasoning_effort, None);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("reasoningEffort"), "absent key stays absent");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn missing_or_malformed_state_reads_as_empty() {
        let path = temp_state();
        assert_eq!(load_from(&path), ModelPrefs::default(), "missing file");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not valid json ]").unwrap();
        assert_eq!(load_from(&path), ModelPrefs::default(), "malformed file");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Saving a pick must never rewrite the hand-authored config.toml.
    #[test]
    fn saving_never_touches_the_config_file() {
        let path = temp_state();
        let config = path.parent().unwrap().join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let hand_edited = "# my middleware setup\n[runtime.middleware]\nenabled = false\n";
        std::fs::write(&config, hand_edited).unwrap();

        save_to(&path, "fugu", Some("xhigh")).expect("save");

        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            hand_edited,
            "config.toml must stay byte-identical, comments included"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
