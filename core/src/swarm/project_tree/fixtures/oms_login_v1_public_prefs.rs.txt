//! The persisted `/model` pick, in `$SAKANA_HOME/state.json`.
//!
//! Not in `config.toml`: that file is hand-authored, and rewriting it on every
//! pick would destroy its comments and formatting.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sakanacode_core::providers;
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
    /// Older files described a model namespace, not a durable provider choice.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub active: bool,
    /// Absent means the model's default level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

fn state_path() -> Option<PathBuf> {
    Some(sakanacode_core::project_config::global_config_dir()?.join(STATE_FILE_NAME))
}

fn state_file_path(provider: &providers::Provider) -> Option<PathBuf> {
    let path = state_path()?;
    Some(if provider.is_chatgpt() {
        path.with_file_name(format!("state-{}.json", provider.cache_key()))
    } else {
        path
    })
}

/// This lookup must not initialize the registry: the named built-in may
/// itself need to be restored before we can resolve a model reference.
pub fn initialize_provider() {
    let saved = state_path().map(|p| load_from(&p)).unwrap_or_default();
    if let Some(namespace) = saved.provider.filter(|_| saved.active) {
        providers::set_startup_preference(namespace);
    }
}

/// Login makes the subscription the default, not the run's flags or account
/// label. The latter's explicit model/effort, if any, stays account-scoped.
pub fn select_chatgpt() -> Result<()> {
    providers::remember_chatgpt_registration()?;
    write_state(
        &state_path().context("no OMS home")?,
        &ModelPrefs {
            provider: Some(providers::CHATGPT_PREFERENCE.to_owned()),
            active: true,
            ..Default::default()
        },
    )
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
    let (provider, _) = providers::selection(model)?;
    let path = state_file_path(provider).context("no home directory for the state file")?;
    save_to(&path, model, effort)?;
    if provider.is_chatgpt() {
        select_chatgpt()?;
    }
    Ok(())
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
        active: !p.is_chatgpt(),
        model: Some(slug.to_owned()),
        reasoning_effort: effort.map(str::to_owned),
    };
    write_state(path, &prefs)
}

fn write_state(path: &Path, prefs: &ModelPrefs) -> Result<()> {
    let json = serde_json::to_vec_pretty(prefs).context("serialize model default")?;
    let parent = path.parent().context("state file has no parent dir")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create state dir {}", parent.display()))?;
    // A reserved staging name keeps in-flight state out of local /diff.
    // Keep its shape in sync with oms_worktree's runtime artifact filter.
    let mut tmp = tempfile::Builder::new()
        .prefix(".oms-prefs-")
        .rand_bytes(16)
        .suffix(".tmp")
        .tempfile_in(parent)?;
    tmp.write_all(&json)?;
    tmp.persist(path)
        .with_context(|| format!("replace {}", path.display()))?;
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
