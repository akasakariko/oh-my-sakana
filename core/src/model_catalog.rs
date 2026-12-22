//! The active provider's models: read from the `models.json` cache at first
//! use, then replaced by each successful `/models` fetch.
//!
//! Lookup is exact-id only: an id missing from the list falls back to
//! conservative defaults rather than inheriting a family's values.
//!
//! The auto-compaction limit leaves headroom below the window because the
//! compaction trigger only runs at turn boundaries — a tool-heavy turn grows
//! the context well past the point where the check last looked.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Once, RwLock, Weak};

use serde::{Deserialize, Serialize};

use crate::client::LlmError;
use crate::constants::agent::{AUTO_COMPACT_WINDOW_PERCENT, FALLBACK_AUTO_COMPACT_TOKEN_LIMIT};
use crate::constants::path::MODELS_CACHE_FILE;
use crate::providers;

struct Catalog {
    entries: Vec<CatalogEntry>,
    /// Only a successful discovery in this process confirms a negative.
    live: bool,
}

static MODELS: LazyLock<RwLock<BTreeMap<String, Catalog>>> = LazyLock::new(|| {
    let cache = cache_path().map_or_default(|path| CacheFile::read(&path));
    RwLock::new(
        cache
            .providers
            .into_iter()
            .map(|entry| {
                (
                    entry.id,
                    Catalog {
                        entries: entry.models,
                        live: false,
                    },
                )
            })
            .collect(),
    )
});

/// One model from `/models`, including local overrides, stored in `models.json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelMetadata {
    pub id: String,
    /// Context window the endpoint reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_representative: Option<bool>,
    /// Whether the model should appear first in the picker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_preferred: Option<bool>,
    /// If True, this model will not be registered in Sakana Code.
    #[serde(default)]
    pub disabled: bool,
}

/// Internal, backward-compatible cache extension. Keep the public
/// `ModelMetadata` (also constructed by library users) unchanged.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct CatalogEntry {
    #[serde(flatten)]
    pub(crate) model: ModelMetadata,
    /// Fresh native output bound. Never authorize a request from a disk catalog.
    #[serde(skip)]
    pub(crate) anthropic_output: Option<u32>,
    /// Optional human-readable catalog name, independent of the wire ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// Selectable levels advertised by this gateway for the exact model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_efforts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_effort: Option<String>,
}

impl From<ModelMetadata> for CatalogEntry {
    fn from(model: ModelMetadata) -> Self {
        Self {
            model,
            anthropic_output: None,
            name: None,
            reasoning_efforts: None,
            default_effort: None,
        }
    }
}

impl CatalogEntry {
    /// One `/models` item. Metadata stays untyped so a malformed value only
    /// drops that field instead of failing the entire listing.
    pub(crate) fn from_json_value(value: serde_json::Value) -> serde_json::Result<Self> {
        #[derive(Deserialize)]
        struct Item {
            id: String,
            #[serde(default)]
            name: serde_json::Value,
            #[serde(default)]
            display_name: serde_json::Value,
            #[serde(default)]
            reasoning_efforts: serde_json::Value,
            #[serde(default)]
            default_effort: serde_json::Value,
            #[serde(default)]
            context_window: serde_json::Value,
            #[serde(default)]
            is_representative: serde_json::Value,
            #[serde(default)]
            is_preferred: serde_json::Value,
            #[serde(default)]
            disabled: serde_json::Value,
        }

        let item: Item = serde_json::from_value(value)?;
        let reasoning_efforts = item.reasoning_efforts.as_array().map(|levels| {
            let mut reasoning_efforts = Vec::new();
            for level in levels {
                if let Some(level) = level.as_str().map(str::trim).filter(|s| {
                    !s.is_empty()
                        && s.chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                }) {
                    if !reasoning_efforts.iter().any(|s| s == level) {
                        reasoning_efforts.push(level.to_owned());
                    }
                }
            }
            reasoning_efforts
        });
        Ok(Self {
            anthropic_output: None,
            model: ModelMetadata {
                id: item.id.trim().to_owned(),
                context_window: item.context_window.as_u64().filter(|&w| w > 0),
                is_representative: item.is_representative.as_bool(),
                is_preferred: item.is_preferred.as_bool(),
                disabled: item.disabled.as_bool().unwrap_or_default(),
            },
            name: [item.name, item.display_name]
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .find(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .map(str::to_owned),
            default_effort: item
                .default_effort
                .as_str()
                .filter(|default| {
                    reasoning_efforts
                        .as_ref()
                        .is_some_and(|levels| levels.iter().any(|level| level == default))
                })
                .map(str::to_owned),
            reasoning_efforts,
        })
    }
}

/// Compute the auto-compaction limit as a share of the context window.
///
/// Use `u128` so even `u64::MAX` cannot overflow during multiplication.
const fn limit_for_window(context_window: u64) -> u64 {
    (context_window as u128 * AUTO_COMPACT_WINDOW_PERCENT as u128 / 100) as u64
}

/// Fetch the active provider's models, then store and cache them. Returns the
/// ids in listing order.
pub async fn refresh(api_key: &str) -> Result<Vec<String>, LlmError> {
    store_fetch(providers::active(), api_key).await
}

/// Discover using only this provider's credentials.
pub async fn refresh_provider(provider: &providers::Provider) -> Result<Vec<String>, LlmError> {
    store_fetch(provider, &provider.api_key().unwrap_or_default()).await
}

// Only native Messages catalogs gate inference by this explicit revocation
// policy. One async gate per (account, endpoint), never across providers.
// Weak entries avoid retaining every credential ever rotated in this process.
type NativeGate = tokio::sync::Mutex<()>;
static NATIVE_DISCOVERY: Mutex<BTreeMap<String, Weak<NativeGate>>> = Mutex::new(BTreeMap::new());

fn native_gate(scope: &str) -> Arc<NativeGate> {
    let mut gates = NATIVE_DISCOVERY.lock().unwrap();
    gates.retain(|_, guard| guard.strong_count() != 0);
    if let Some(gate) = gates.get(scope).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(NativeGate::new(()));
    gates.insert(scope.to_owned(), Arc::downgrade(&gate));
    gate
}

/// Mark old rows display-only before the request. A denial, timeout or
/// cancellation can never leave the last successful lookup as an admission.
/// Serializing the full refresh through publication prevents a slow older
/// success from overwriting a newer rejection for the same account.
pub(crate) async fn discover_anthropic(
    provider: &providers::Provider,
    key: &str,
) -> Result<Vec<CatalogEntry>, LlmError> {
    let scope = catalog_key(provider, Some(key));
    let gate = native_gate(&scope);
    let _refresh = gate.lock().await;
    if let Some(previous) = MODELS.write().unwrap().get_mut(scope.as_ref()) {
        previous.live = false;
    }
    let rows = providers::anthropic::list(provider, key).await?;
    update_provider(scope, rows.clone());
    Ok(rows)
}

pub(crate) async fn store_fetch(
    provider: &providers::Provider,
    key: &str,
) -> Result<Vec<String>, LlmError> {
    let fetched = provider.catalog_entries(key).await?;
    if provider.is_chatgpt() && fetched.is_empty() {
        return Err(LlmError::Other(
            "no models available for this ChatGPT account".into(),
        ));
    }
    let ids = fetched.iter().map(|m| m.model.id.clone()).collect();
    // Native rows are published under their serialized refresh guard, not
    // here after the guard has been released.
    if !provider.is_anthropic() {
        update_provider(catalog_key(provider, Some(key)), fetched);
    }
    Ok(ids)
}

#[cfg(test)]
pub(crate) fn update(fetched: Vec<ModelMetadata>) {
    update_provider(
        catalog_key(providers::active(), None),
        fetched.into_iter().map(Into::into).collect(),
    );
}

// OpenRouter's /models/user can expose private models and reflects key-specific
// guardrails. Keep both disk picker data and live validation account-scoped.
fn catalog_key<'a>(
    provider: &'a providers::Provider,
    key: Option<&str>,
) -> std::borrow::Cow<'a, str> {
    if provider.requires_live_model_catalog() || providers::direct::profile(provider).is_some() {
        std::borrow::Cow::Owned(key.map_or_else(
            || provider.session_key(),
            |k| provider.session_key_for(&provider.resolved_base_url(), Some(k)),
        ))
    } else {
        provider.cache_key()
    }
}

pub(crate) fn with_live_model<T>(
    provider: &providers::Provider,
    key: &str,
    model: &str,
    f: impl FnOnce(Option<&CatalogEntry>) -> T,
) -> Option<T> {
    MODELS
        .read()
        .unwrap()
        .get(catalog_key(provider, Some(key)).as_ref())
        .filter(|catalog| catalog.live)
        .map(|catalog| f(catalog.entries.iter().find(|entry| entry.model.id == model)))
}

fn update_provider(key: std::borrow::Cow<'_, str>, fetched: Vec<CatalogEntry>) {
    let mut models = MODELS.write().unwrap();
    if let Some(path) = cache_path() {
        save(&path, &key, &fetched);
    }
    models.insert(
        key.into_owned(),
        Catalog {
            entries: fetched,
            live: true,
        },
    );
}

pub fn model_ids() -> Vec<String> {
    model_ids_for(providers::active())
}

pub fn model_ids_for(provider: &providers::Provider) -> Vec<String> {
    // The resource/operator catalog is authoritative even before a UI refresh.
    if let Some(d) = providers::direct::profile(provider) {
        return d.slugs(provider).into_iter().map(str::to_owned).collect();
    }
    MODELS
        .read()
        .unwrap()
        .get(catalog_key(provider, None).as_ref())
        .into_iter()
        .flat_map(|c| &c.entries)
        .map(|m| m.model.id.clone())
        .collect()
}

/// Picker choices in provider declaration order, including cached catalogs.
pub fn choices() -> Vec<String> {
    providers::configured()
        .iter()
        .filter(|p| p.check_api_route().is_ok())
        .flat_map(|p| model_ids_for(p).into_iter().map(|id| p.reference(&id)))
        .collect()
}

/// The display name, when supplied by the model's own catalog.
pub fn display_name(reference: &str) -> Option<String> {
    let (provider, id) = providers::selection(reference).ok()?;
    if provider.is_chatgpt() {
        if let Some(name) = crate::chatgpt::display_name(id) {
            return Some(name);
        }
    }
    read_provider_model(provider, id, |entry| entry.name.clone())
}

pub fn reasoning_efforts(reference: &str) -> Vec<String> {
    providers::selection(reference).map_or_default(|(p, id)| p.efforts_for(id).into_owned())
}

/// The provider's default, when known. Go does not declare a default among
/// multiple levels, so omit the field until a user chooses one.
pub fn default_reasoning_effort(model_id: &str) -> Option<String> {
    let (provider, slug) = providers::selection(model_id).ok()?;
    provider.default_effort_for(slug)
}

/// Whether a picker should list `model_id`: anything its provider doesn't mark
/// `false`, since only Sakana AI reports the flag.
pub fn is_representative(model_id: &str) -> bool {
    read_model(model_id, |model| model.is_representative).unwrap_or(true)
}

/// Exact-id lookup. `None` for models not in the catalog; callers use the
/// `FALLBACK_*` constants.
pub fn lookup(model_id: &str) -> Option<ModelMetadata> {
    read_model(model_id, |model| Some(model.clone()))
}

/// Get the model's reported context window, or zero when it is unknown.
pub fn context_window(model_id: Option<&str>) -> u64 {
    model_id
        .and_then(|id| read_model(id, |model| model.context_window.filter(|&w| w > 0)))
        .unwrap_or(0)
}

/// Whether `model_id` should appear first in the picker; absent means false.
pub fn is_preferred(model_id: &str) -> bool {
    read_model(model_id, |model| model.is_preferred).unwrap_or(false)
}

/// `model_id`'s entry, read under the lock; only what `f` returns escapes.
fn read_model<T>(model_id: &str, f: impl FnOnce(&ModelMetadata) -> Option<T>) -> Option<T> {
    let (provider, slug) = providers::selection(model_id).ok()?;
    read_provider_model(provider, slug, |entry| f(&entry.model))
}

pub(crate) fn read_provider_model<T>(
    provider: &providers::Provider,
    slug: &str,
    f: impl FnOnce(&CatalogEntry) -> Option<T>,
) -> Option<T> {
    MODELS
        .read()
        .unwrap()
        .get(catalog_key(provider, None).as_ref())?
        .entries
        .iter()
        .find(|m| m.model.id == slug)
        .and_then(f)
}

/// A disk cache can confirm a previously listed choice but cannot rule out a
/// newly enabled level. An exact live model record can, even with zero levels.
/// No record for the model is not a statement about its effort.
pub(crate) fn effort_needs_discovery(
    provider: &providers::Provider,
    id: &str,
    level: Option<&str>,
) -> bool {
    MODELS
        .read()
        .unwrap()
        .get(catalog_key(provider, None).as_ref())
        .is_none_or(|catalog| catalog.unverified(id, level))
}

impl Catalog {
    fn unverified(&self, id: &str, level: Option<&str>) -> bool {
        let levels = self
            .entries
            .iter()
            .find(|e| e.model.id == id)
            .and_then(|e| e.reasoning_efforts.as_ref());
        levels.is_none_or(|levels| {
            !self.live && level.is_none_or(|wanted| !levels.iter().any(|l| l == wanted))
        })
    }
}

/// The default auto-compaction limit for a model: a share of its window, or the
/// conservative fallback when that's unknown.
fn default_auto_compact_limit(model_id: &str) -> u64 {
    read_model(model_id, |model| model.context_window.filter(|&w| w > 0))
        .map_or(FALLBACK_AUTO_COMPACT_TOKEN_LIMIT, limit_for_window)
}

/// The auto-compaction limit for a model, honoring an optional user override.
///
/// The override can lower the trigger but not raise it past the model's
/// default limit (warned when clamped): the compaction check runs at the turn
/// boundary against the *previous* request's size, so the headroom above the
/// default is what absorbs a turn's growth — a trigger at the window itself
/// would overflow instead of compacting. A `None` model id (a client with no
/// model notion) resolves to the conservative fallback.
pub fn auto_compact_limit(model_id: Option<&str>, user_override: Option<u64>) -> u64 {
    static CLAMP_WARNING: Once = Once::new();

    let ceiling = model_id.map_or(
        FALLBACK_AUTO_COMPACT_TOKEN_LIMIT,
        default_auto_compact_limit,
    );
    match user_override {
        Some(n) if n > ceiling => {
            CLAMP_WARNING.call_once(|| {
                log::warn!(
                    "sakanacode: auto-compact limit {n} exceeds the {} limit; clamped to {ceiling}",
                    model_id.map_or_else(|| "default".to_owned(), |m| format!("model {m}")),
                );
            });
            ceiling
        }
        Some(n) => n,
        None => ceiling,
    }
}

fn cache_path() -> Option<PathBuf> {
    Some(crate::project_config::global_config_dir()?.join(MODELS_CACHE_FILE))
}

/// Store `fetched` as `provider`'s list in the cache at `path`, keeping the
/// other providers' lists.
fn save(path: &Path, provider: &str, fetched: &[CatalogEntry]) {
    let mut file = CacheFile::read(path);
    file.take(provider);
    file.providers.push(CachedProvider {
        id: provider.to_owned(),
        models: fetched.to_vec(),
    });
    if let Err(e) = file.write(path) {
        log::warn!("sakanacode: can't write {}: {e}", path.display());
    }
}

/// The `models.json` layout, mirroring `providers.json`.
#[derive(Default, Deserialize, Serialize)]
struct CacheFile {
    providers: Vec<CachedProvider>,
}

#[derive(Deserialize, Serialize)]
struct CachedProvider {
    id: String,
    models: Vec<CatalogEntry>,
}

impl CacheFile {
    /// The file at `path`; empty when missing, and logged when malformed.
    fn read(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!("sakanacode: ignoring {}: {e}", path.display());
            Self::default()
        })
    }

    /// Remove and return `provider`'s models.
    fn take(&mut self, provider: &str) -> Vec<CatalogEntry> {
        match self.providers.iter().position(|p| p.id == provider) {
            Some(index) => self.providers.remove(index).models,
            None => Vec::new(),
        }
    }

    /// Atomic replace, so a crash or a second app never leaves a torn file.
    fn write(&self, path: &Path) -> std::io::Result<()> {
        crate::ioutils::write_atomic(path, &serde_json::to_vec_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::constants::agent::FALLBACK_CONTEXT_WINDOW;

    fn model(id: &str) -> CatalogEntry {
        ModelMetadata {
            id: id.to_owned(),
            context_window: Some(1_000_000),
            is_representative: None,
            is_preferred: None,
            disabled: false,
        }
        .into()
    }

    #[test]
    fn cached_absence_and_live_unsupported_are_distinct() {
        let mut entry = model("flash");
        entry.reasoning_efforts = Some(vec!["high".to_owned()]);
        let mut catalog = Catalog {
            entries: vec![entry],
            live: false,
        };
        assert!(!catalog.unverified("flash", Some("high")));
        assert!(catalog.unverified("flash", None)); // a cached singleton need not be the only level
        assert!(catalog.unverified("flash", Some("max")));
        catalog.live = true;
        assert!(!catalog.unverified("flash", Some("max")));
        assert!(catalog.unverified("unlisted", Some("max")));
        catalog.entries[0].reasoning_efforts = Some(Vec::new());
        assert!(!catalog.unverified("flash", None));
        assert!(!catalog.unverified("flash", Some("max")));
    }

    #[test]
    fn limit_is_the_exact_share_of_the_window() {
        assert_eq!(limit_for_window(100), 85);
        assert_eq!(limit_for_window(1_000_000), 850_000);
        assert_eq!(limit_for_window(u64::MAX), 15_679_732_462_653_118_872);
    }

    #[test]
    fn save_replaces_the_providers_list_and_keeps_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MODELS_CACHE_FILE);
        save(&path, "openai", &[model("gpt")]);
        save(&path, "sakana", &[model("fugu"), model("retired")]);
        save(&path, "sakana", &[model("fugu"), model("new")]);

        let mut file = CacheFile::read(&path);
        assert_eq!(file.take("sakana"), [model("fugu"), model("new")]);
        assert_eq!(file.take("openai"), [model("gpt")]);
    }

    /// Deleting the file, or the whole config dir, while the app runs only
    /// means the next fetch recreates them.
    #[test]
    fn save_recreates_a_deleted_cache_and_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sakana").join(MODELS_CACHE_FILE);
        save(&path, "sakana", &[model("fugu")]);

        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        save(&path, "sakana", &[model("fugu")]);
        assert_eq!(CacheFile::read(&path).take("sakana"), [model("fugu")]);
    }

    #[test]
    fn missing_or_malformed_cache_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MODELS_CACHE_FILE);
        assert!(CacheFile::read(&path).providers.is_empty());
        std::fs::write(&path, "{ not json").unwrap();
        assert!(CacheFile::read(&path).providers.is_empty());
    }

    #[test]
    fn unknown_ids_fall_back_conservatively() {
        assert!(lookup("no-such-model").is_none(), "no prefix inheritance");
        assert_eq!(
            default_auto_compact_limit("no-such-model"),
            FALLBACK_AUTO_COMPACT_TOKEN_LIMIT
        );
    }

    /// Override precedence and clamping of the auto-compaction limit.
    #[test]
    fn auto_compact_limit_resolution() {
        // No override: the catalog default (or the fallback).
        assert_eq!(
            auto_compact_limit(None, None),
            FALLBACK_AUTO_COMPACT_TOKEN_LIMIT
        );

        // An override can lower the trigger, but not raise it past the
        // catalog default.
        assert_eq!(auto_compact_limit(Some("fugu"), Some(100_000)), 100_000);
        assert_eq!(
            auto_compact_limit(Some("fugu-ultra"), Some(1_000_000)),
            FALLBACK_AUTO_COMPACT_TOKEN_LIMIT
        );
        assert_eq!(
            auto_compact_limit(Some("no-such-model"), Some(500_000)),
            FALLBACK_AUTO_COMPACT_TOKEN_LIMIT
        );
        // However large the override, the resolved limit keeps headroom below
        // every cataloged window.
        for m in [
            Some("fugu"),
            Some("fugu-ultra"),
            Some("fugu-ultra-v1.1"),
            Some("fugu-max"),
            Some("fugu-ultra-v2.0"),
            None,
        ] {
            let window = m
                .and_then(lookup)
                .and_then(|meta| meta.context_window)
                .unwrap_or(FALLBACK_CONTEXT_WINDOW);
            assert!(
                auto_compact_limit(m, Some(u64::MAX)) < window,
                "{m:?}: resolved limit must stay below the window"
            );
        }
    }
}
