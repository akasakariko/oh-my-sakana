//! Immutable provider registry. A selection binds endpoint and credentials together.

mod api_login;
mod presets;
pub use api_login::{api_login_choices, WindowsKeyNotStored};
pub use presets::direct::{
    configure_login as configure_direct_login, login_route as direct_login_route,
};
pub(crate) use presets::{anthropic, direct, Preset};

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{LazyLock, OnceLock};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::client::LlmError;
use crate::constants::llm_api::{LIST_MODELS_TIMEOUT, QUERY_QUOTA_TIMEOUT};
use crate::constants::path::PROVIDERS_FILE;
use crate::model_catalog::{CatalogEntry, ModelMetadata};

const BUNDLED_FILE: &str = include_str!("../providers.json");

// Keep small or duplicate-heavy model listings on the allocation-free
// linear check. Larger lists seed a request-local set from accepted IDs.
const MODEL_LIST_LINEAR_DEDUP_LIMIT: usize = 128;

#[derive(Deserialize)]
struct ProvidersFile {
    providers: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(tag = "method", rename_all = "snake_case")]
enum Login {
    #[default]
    NotSupported,
    // Only explicit selection can authorize access to the ChatGPT vault.
    #[serde(skip)]
    ChatGpt,
    /// A legacy custom row that may not use an official provider key. Never
    /// deserialized, activated, or given an endpoint or credential slot.
    #[serde(skip)]
    DisabledCustom {
        env: String,
        builtin: String,
    },
    Sakana {
        console_url: String,
    },
}

/// Struct contains environment variable keys for overriding variables.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
struct EnvKeys {
    base_url: Option<String>,
    api_key: Option<String>,
    sakana_console_url: Option<String>,
}

/// Method for model listing
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(tag = "method", rename_all = "snake_case")]
enum ModelListOp {
    ModelsApi {
        #[serde(default)]
        extra_headers: Vec<(String, String)>,
    },
}

impl Default for ModelListOp {
    fn default() -> Self {
        Self::ModelsApi {
            extra_headers: Vec::default(),
        }
    }
}

/// Method for querying the user's quota.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(tag = "method", rename_all = "snake_case")]
enum QuotaMethod {
    #[default]
    Unknown,
    Sakana,
}

/// Pay-as-you-go balance, in micro-USD.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PaygUsage {
    pub available_amount_micro_usd: i64,
}

/// A usage share of a limit that resets at `reset_at`. The Sakana AI API sends
/// no reset for a period without usage yet.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TimedLimit {
    pub usage_percent: f64,
    #[serde(default)]
    pub reset_at: Option<jiff::Timestamp>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    Subscription,
    #[serde(rename = "subscription_then_payasyougo")]
    SubscriptionThenPayg,
    #[serde(rename = "payasyougo")]
    Payg,
    PostpaidInvoice,
    #[default]
    #[serde(other)]
    Unknown,
}

/// The user's quota as the provider reports it.
///
/// Every section is optional: a provider may report only some of them, and the
/// default (all `None`) means "no quota information".
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Quota {
    #[serde(default)]
    pub billing_mode: BillingMode,
    #[serde(default)]
    pub window_usage: Option<TimedLimit>,
    #[serde(default)]
    pub weekly_usage: Option<TimedLimit>,
    #[serde(default)]
    pub pay_as_you_go: Option<PaygUsage>,
}

impl Quota {
    /// Return a quota with no known usage or balance information.
    pub fn unknown() -> Self {
        Self {
            window_usage: None,
            weekly_usage: None,
            pay_as_you_go: None,
            billing_mode: BillingMode::Unknown,
        }
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self::unknown()
    }
}

/// One `providers.json` entry.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Provider {
    #[serde(skip)]
    pub(crate) preset: Option<Preset>,
    pub id: String,
    pub base_url: String,
    /// The efforts this provider's models accept.
    pub reasoning_efforts: Vec<String>,
    /// Local overrides for `/models` metadata, keyed by model id.
    #[serde(default)]
    model_override: BTreeMap<String, serde_json::Value>,
    /// Definition of overridable variables.
    #[serde(default)]
    env_keys: EnvKeys,
    /// Method for model listing
    #[serde(default)]
    model_list: ModelListOp,
    /// Provider-specific login method.
    #[serde(default)]
    login: Login,
    /// Method for querying the user's quota.
    #[serde(default)]
    quota: QuotaMethod,
}

/// The versioned native Messages namespace already used by the API driver.
pub fn native_session_key(key: &str) -> bool {
    key.starts_with("anthropic-messages/")
}

/// User-facing refusal shared by the startup and live selection guards.
pub const NATIVE_ROUTE_REFUSAL: &str =
    "This Anthropic conversation stays on its saved API configuration.";

impl Provider {
    /// Report migration guidance without reading a credential or making a request.
    pub fn check_api_route(&self) -> anyhow::Result<()> {
        if let Login::DisabledCustom { env, builtin } = &self.login {
            anyhow::bail!("Custom provider '{}' is disabled: {env} is reserved for the {builtin} built-in. Configure a distinct endpoint-specific API key environment variable for this gateway or use the official built-in; restart OMS after editing providers.json.", self.id);
        }
        Ok(())
    }

    fn disabled_custom(&self) -> bool {
        matches!(self.login, Login::DisabledCustom { .. })
    }

    fn chatgpt() -> Self {
        Self {
            id: "chatgpt".into(),
            preset: None,
            base_url: crate::chatgpt::RESOURCE.to_owned(),
            reasoning_efforts: Vec::new(),
            model_override: BTreeMap::new(),
            env_keys: EnvKeys::default(),
            model_list: ModelListOp::default(),
            login: Login::ChatGpt,
            quota: QuotaMethod::Unknown,
        }
    }

    /// Product token for a frontend's versioned User-Agent. OpenCode Go
    /// identifies the OMS harness, not its interactive or headless surface.
    pub fn user_agent_product<'a>(&self, frontend: &'a str) -> &'a str {
        if self.preset == Some(Preset::OpenCodeGo) {
            "oh-my-sakana"
        } else {
            frontend
        }
    }

    /// Preserve the legacy account-specific cache and preferences.
    pub fn cache_key(&self) -> Cow<'_, str> {
        if self.is_chatgpt() {
            Cow::Owned(format!(
                "chatgpt-{}",
                crate::chatgpt::account().unwrap_or_default()
            ))
        } else if self.anthropic_gateway() {
            Cow::Borrowed("builtin/anthropic-gateway")
        } else if let Some(preset) = self.preset {
            Cow::Borrowed(preset.cache_key())
        } else {
            Cow::Borrowed(&self.id)
        }
    }

    /// Binding used by the CLI to look up the currently configured destination.
    pub fn session_key(&self) -> String {
        let key = (!self.is_chatgpt()).then(|| self.api_key().unwrap_or_default());
        self.session_key_for(&self.resolved_base_url(), key.as_deref())
    }

    /// Bind saved conversations and opaque output to the actual transport.
    /// Never persist the endpoint URL or API key. The versioned API binding
    /// intentionally cannot match an old, endpoint-only binding, even without
    /// a key: we don't know if the older client sent a bearer credential.
    pub(crate) fn session_key_for(&self, url: &str, api_key: Option<&str>) -> String {
        use sha2::{Digest, Sha256};
        let namespace = self.cache_key();
        let endpoint = Sha256::digest(url.trim_end_matches('/').as_bytes());
        let Some(key) = api_key else {
            // ChatGPT already enforces the signed identity for a local account
            // label, so changing/refreshing OAuth tokens does not break resume.
            return format!("{namespace}@{endpoint:x}");
        };
        let mut h = Sha256::new();
        h.update(b"oh-my-sakana/responses-account/v1\0");
        h.update(namespace.as_bytes());
        h.update([0]);
        h.update(endpoint);
        h.update(key.as_bytes());
        let protocol = if self.is_anthropic() {
            "anthropic-messages/"
        } else {
            ""
        };
        format!("{protocol}{namespace}@api-v1:{:x}", h.finalize())
    }

    /// Built-in default independent of this provider's lifetime. Deployments
    /// and private model IDs belong to the operator, not the static preset.
    pub fn preset_default_model(&self) -> Option<&'static str> {
        if direct::profile(self).is_some_and(|d| d.uses_configured_models(self)) {
            return None;
        }
        self.preset.map(Preset::default_model)
    }

    /// Initial wire slug for this configured instance, including an operator's
    /// Azure deployment or private NIM model.
    pub fn configured_default_model(&self) -> Option<&str> {
        if direct::profile(self).is_some_and(|d| d.uses_configured_models(self)) {
            self.model_override.keys().next().map(String::as_str)
        } else {
            self.preset_default_model()
        }
    }

    /// Whether a caller's explicit effort must be validated instead of defaulted.
    pub fn requires_exact_explicit_effort(&self) -> bool {
        self.requires_live_model_catalog() || self.is_gemini_native()
    }

    /// This provider authorizes the model and its selectable efforts using the key's live catalog.
    pub fn requires_live_model_catalog(&self) -> bool {
        matches!(self.preset, Some(Preset::OpenRouter | Preset::Anthropic))
    }

    /// A live, account-scoped negative is authoritative, even if a disk picker entry remains.
    pub fn excludes_model(&self, model: &str) -> bool {
        self.requires_live_model_catalog()
            && crate::model_catalog::with_live_model(
                self,
                &self.api_key().unwrap_or_default(),
                model,
                |entry| entry.is_none(),
            )
            .unwrap_or(false)
    }

    /// A same-chat native switch needs a positive live, key-scoped entry,
    /// not merely the absence of a known denial or an old on-disk picker row.
    pub fn offers_live_native_model(&self, model: &str) -> bool {
        self.is_anthropic()
            && crate::model_catalog::with_live_model(
                self,
                &self.api_key().unwrap_or_default(),
                model,
                |row| row.is_some(),
            ) == Some(true)
    }

    /// A key-based subscription offered under the subscription login menu.
    pub fn is_key_subscription(&self) -> bool {
        matches!(self.preset, Some(Preset::MiniMax(p)) if p.is_plan())
    }

    /// Google Cloud Express mode uses its own pinned API-key route, not AI Studio or ADC.
    pub fn is_vertex_express(&self) -> bool {
        self.preset == Some(Preset::VertexExpress)
    }

    /// Only explicitly registered Google native profiles, never a same-named custom endpoint.
    pub(crate) fn is_gemini_native(&self) -> bool {
        self.preset == Some(Preset::Gemini) || self.is_vertex_express()
    }

    pub(crate) fn google_native_options(&self, model: &str, effort: Option<&str>) -> bool {
        self.is_gemini_native()
            && self
                .preset
                .and_then(Preset::offline_catalog)
                .is_some_and(|rows| rows.iter().any(|r| r.model.id == model))
            && effort.is_none_or(|value| self.efforts_for(model).iter().any(|s| s == value))
    }

    /// This profile uses the native Anthropic Messages protocol.
    pub fn is_anthropic(&self) -> bool {
        self.preset == Some(Preset::Anthropic)
    }

    pub(crate) fn anthropic_gateway(&self) -> bool {
        self.is_anthropic()
            && self.id == "anthropic-gateway"
            && self.env_keys.api_key.as_deref() == Some(anthropic::GATEWAY_KEY)
            && self.base_url != anthropic::OFFICIAL
    }

    /// A source-region selection in the Bedrock login menu.
    pub fn bedrock_region(&self) -> Option<&str> {
        if matches!(self.preset, Some(Preset::Bedrock(_))) {
            self.id.strip_prefix("bedrock-")
        } else {
            None
        }
    }

    pub(crate) fn bedrock_model_ids(&self) -> Vec<String> {
        presets::bedrock::catalog(self)
            .into_iter()
            .map(|e| e.model.id)
            .collect()
    }

    /// Dedicated API key required by this built-in; custom endpoints may be keyless.
    pub fn required_api_key_env(&self) -> Option<&'static str> {
        if self.anthropic_gateway() {
            Some(anthropic::GATEWAY_KEY)
        } else {
            self.preset.map(Preset::key_env)
        }
    }

    /// Qualified picker/persistence reference in multi-provider setups.
    pub fn reference(&self, slug: &str) -> String {
        if configured().len() > 1 || slug.contains('/') {
            format!("{}/{slug}", self.id)
        } else {
            slug.to_owned()
        }
    }

    /// Whether requests use the dedicated ChatGPT subscription transport.
    pub fn is_chatgpt(&self) -> bool {
        self.login == Login::ChatGpt
    }

    pub(crate) fn default_effort_for(&self, model_id: &str) -> Option<String> {
        if self.is_chatgpt() {
            crate::chatgpt::default_effort(model_id)
        } else if matches!(
            self.preset,
            Some(
                Preset::MiniMax(_)
                    | Preset::Moonshot
                    | Preset::MoonshotChina
                    | Preset::Glm
                    | Preset::GlmChina
            )
        ) {
            self.efforts_for(model_id).last().cloned()
        } else if self.is_gemini_native() {
            None
        } else if self.requires_live_model_catalog() {
            crate::model_catalog::read_provider_model(self, model_id, |entry| {
                entry.default_effort.clone()
            })
        } else if self.preset == Some(Preset::OpenCodeGo) {
            // Only a live singleton makes the choice unambiguous. A cached
            // singleton may no longer be the only level.
            if self.needs_effort_catalog(model_id, None) {
                return None;
            }
            match self.efforts_for(model_id).as_ref() {
                [only] => Some(only.clone()),
                _ => None,
            }
        } else {
            self.efforts_for(model_id).first().cloned()
        }
    }

    /// Missing capability data is not evidence against an explicit preference.
    pub fn needs_effort_catalog(&self, model_id: &str, level: Option<&str>) -> bool {
        if self.is_chatgpt() {
            return crate::chatgpt::reasoning_efforts(model_id).is_none();
        }
        matches!(
            self.preset,
            Some(Preset::OpenCodeGo | Preset::OpenRouter | Preset::Anthropic)
        ) && crate::model_catalog::effort_needs_discovery(self, model_id, level)
    }

    /// The efforts `model_id` accepts: its own list, else the provider's.
    pub fn efforts_for(&self, model_id: &str) -> Cow<'_, [String]> {
        if self.is_chatgpt() {
            return Cow::Owned(crate::chatgpt::reasoning_efforts(model_id).unwrap_or_default());
        }
        if let Some(efforts) = self.preset.and_then(|p| p.offline_efforts(model_id)) {
            return Cow::Owned(efforts);
        }
        if matches!(
            self.preset,
            Some(Preset::OpenCodeGo | Preset::OpenRouter | Preset::Anthropic)
        ) {
            return Cow::Owned(
                crate::model_catalog::read_provider_model(self, model_id, |entry| {
                    entry.reasoning_efforts.clone()
                })
                .unwrap_or_default(),
            );
        }
        self.model_override
            .get(model_id)
            .and_then(|d| d.get("reasoning_efforts"))
            .and_then(|value| value.as_array())
            .map(|arr| {
                Cow::Owned(
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect(),
                )
            })
            .unwrap_or(Cow::Borrowed(&self.reasoning_efforts))
    }

    /// Resolve this provider's URL, honoring the environment variable when set.
    pub fn resolved_base_url(&self) -> String {
        self.env_keys.base_url.as_ref().map_or_else(
            || self.base_url.clone(),
            |key| {
                std::env::var(key)
                    .ok()
                    .map(|url| url.trim().to_owned())
                    .filter(|url| !url.is_empty())
                    .unwrap_or_else(|| self.base_url.clone())
            },
        )
    }

    /// Fetch this provider's models, applying local metadata overrides.
    ///
    /// An empty key sends no Authorization header. An empty model list is allowed;
    /// the caller decides whether to fall back to its default choices.
    pub async fn list_models(&self, api_key: &str) -> Result<Vec<ModelMetadata>, LlmError> {
        Ok(self
            .catalog_entries(api_key)
            .await?
            .into_iter()
            .map(|entry| entry.model)
            .collect())
    }

    pub(crate) async fn catalog_entries(
        &self,
        api_key: &str,
    ) -> Result<Vec<CatalogEntry>, LlmError> {
        self.check_api_route()
            .map_err(|err| LlmError::Other(err.to_string()))?;
        if self.is_chatgpt() {
            return Ok(crate::chatgpt::list_models()
                .await?
                .into_iter()
                .map(|model| {
                    let name = crate::chatgpt::display_name(&model.id);
                    CatalogEntry {
                        name,
                        ..model.into()
                    }
                })
                .collect());
        }
        if self.is_anthropic() {
            return crate::model_catalog::discover_anthropic(self, api_key).await;
        }
        if matches!(self.preset, Some(Preset::Bedrock(_))) {
            return Ok(presets::bedrock::catalog(self));
        }
        if let Some(d) = direct::profile(self) {
            if self.login_endpoint().is_err() || d.slugs(self).is_empty() {
                return Err(LlmError::Other(format!(
                    "{} requires a configured endpoint and tool-capable model/deployment",
                    self.id
                )));
            }
            return Ok(d.catalog(self));
        }
        if let Some(entries) = self.preset.and_then(Preset::offline_catalog) {
            return Ok(entries);
        }
        match &self.model_list {
            ModelListOp::ModelsApi { extra_headers } => {
                self.list_models_by_models_api(api_key, extra_headers).await
            }
        }
    }

    fn new_request(&self, api_key: &str, rel_path: &str) -> reqwest::RequestBuilder {
        let url = format!(
            "{}/{}",
            self.resolved_base_url().trim_end_matches('/'),
            rel_path
        );
        let url = if rel_path == "models" {
            self.preset
                .and_then(Preset::models_url_override)
                .unwrap_or(&url)
        } else {
            &url
        };
        let mut request = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("default HTTP client")
            .get(url);
        let public_catalog =
            rel_path == "models" && self.preset.is_some_and(Preset::public_catalog);
        if !public_catalog && !api_key.trim().is_empty() {
            request = request.bearer_auth(api_key);
        }
        request
    }

    async fn list_models_by_models_api(
        &self,
        api_key: &str,
        extra_headers: &[(String, String)],
    ) -> Result<Vec<CatalogEntry>, LlmError> {
        #[derive(Deserialize, Debug)]
        struct ModelsResponse {
            data: Vec<serde_json::Value>,
        }

        let mut request = self
            .new_request(api_key, "models")
            .timeout(LIST_MODELS_TIMEOUT);
        for (name, value) in extra_headers {
            request = request.header(name, value);
        }

        let response = request
            .send()
            .await
            .map_err(|e| LlmError::Transport(format!("list models: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(LlmError::from_http_status(status.as_u16(), body, None));
        }
        let parsed: ModelsResponse = response
            .json()
            .await
            .map_err(|e| LlmError::Transport(format!("list models: bad response: {e}")))?;

        let mut models: Vec<CatalogEntry> = Vec::with_capacity(parsed.data.len());
        let mut seen = None::<HashSet<String>>;
        for mut value in parsed.data {
            if self.preset.is_some_and(|p| !p.normalize_model(&mut value)) {
                continue;
            }
            let updates = value
                .get("id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| self.model_override.get(id.trim()))
                .and_then(serde_json::Value::as_object);
            if let (Some(base), Some(updates)) = (value.as_object_mut(), updates) {
                for (key, replacement) in updates {
                    base.insert(key.clone(), replacement.clone());
                }
            }
            let entry = CatalogEntry::from_json_value(value)
                .map_err(|e| LlmError::Transport(format!("list models: bad response: {e}")))?;
            if entry.model.id.is_empty() || entry.model.disabled {
                continue;
            }
            let unique = if models.len() < MODEL_LIST_LINEAR_DEDUP_LIMIT {
                !models.iter().any(|m| m.model.id == entry.model.id)
            } else {
                // Seed only from accepted entries, not the response size.
                // Keep the first accepted entry and its full metadata.
                let ids =
                    seen.get_or_insert_with(|| models.iter().map(|m| m.model.id.clone()).collect());
                !ids.contains(&entry.model.id) && ids.insert(entry.model.id.clone())
            };
            if unique {
                models.push(entry);
            }
        }
        Ok(models)
    }

    async fn quota_by_sakana_api(&self, api_key: &str) -> Result<Quota, LlmError> {
        let request = self
            .new_request(api_key, "usage")
            .timeout(QUERY_QUOTA_TIMEOUT);
        let response = request
            .send()
            .await
            .map_err(|e| LlmError::Transport(format!("query quota: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(LlmError::from_http_status(status.as_u16(), body, None));
        }
        let quota: Quota = response
            .json()
            .await
            .map_err(|e| LlmError::Transport(format!("query quota: bad response: {e}")))?;
        Ok(quota)
    }

    /// Return the Sakana AI console URL when this provider uses Sakana AI login.
    ///
    /// This URL can be overridden by the environmental variable `SAKANA_CONSOLE_URL`.
    pub fn sakana_console_url(&self) -> Option<Cow<'_, str>> {
        if let Login::Sakana { console_url } = &self.login {
            self.env_keys.sakana_console_url.as_ref().map_or(
                Some(Cow::Borrowed(console_url.as_str())),
                |key| {
                    Some(
                        std::env::var(key)
                            .ok()
                            .map(|url| url.trim().to_owned())
                            .filter(|url| !url.is_empty())
                            .map_or(Cow::Borrowed(console_url.as_str()), Cow::Owned),
                    )
                },
            )
        } else {
            None
        }
    }

    /// Return API key from the environment variable, if configured.
    pub fn api_key_from_env(&self) -> Option<String> {
        if self.preset == Some(Preset::Gemini) {
            let canonical = Preset::Gemini.provider();
            if self != &canonical {
                return None;
            }
            return ["GOOGLE_API_KEY", "GEMINI_API_KEY"].iter().find_map(|k| {
                std::env::var(k)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            });
        }
        if direct::profile(self).is_some_and(|d| !d.env_bound(self)) {
            return None;
        }
        if self.anthropic_gateway()
            && std::env::var(anthropic::KEY_ENDPOINT).as_deref() != Ok(self.base_url.as_str())
        {
            return None;
        }
        if self.is_vertex_express()
            && (self.id != presets::vertex::ID || self.resolved_base_url() != presets::vertex::BASE)
        {
            return None;
        }
        // Never use an official key with a changed/pseudo-native destination.
        if self.is_anthropic()
            && !self.anthropic_gateway()
            && (self.id != "anthropic" || self.resolved_base_url() != anthropic::OFFICIAL)
        {
            return None;
        }
        self.env_keys
            .api_key
            .as_ref()
            .and_then(|k| std::env::var(k).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// Return the user's quota, as reported by this provider.
    ///
    /// Quota is informational: a provider without a quota API, and a query
    /// that fails, both report the default (unknown) quota instead of an error.
    pub async fn quota(&self, api_key: &str) -> Quota {
        match self.quota {
            QuotaMethod::Unknown => Quota::unknown(),
            QuotaMethod::Sakana => self.quota_by_sakana_api(api_key).await.unwrap_or_else(|_| {
                log::warn!("sakanacode: quota unavailable for {}", self.id);
                Quota::unknown()
            }),
        }
    }
}

/// Provider shipped with the library, before user configuration or URL overrides.
pub fn bundled() -> &'static Provider {
    static BUNDLED: LazyLock<Provider> = LazyLock::new(|| {
        parse_first_provider(BUNDLED_FILE).expect("bundled providers.json parses")
    });
    &BUNDLED
}

static STARTUP_PREFERENCE: OnceLock<String> = OnceLock::new();

/// Set a frontend's saved provider namespace once, before resolving providers.
pub fn set_startup_preference(namespace: String) {
    let _ = STARTUP_PREFERENCE.set(namespace);
}

/// Subscription namespace independent of the environment-selected account.
/// The slash distinguishes it from every user-configured provider ID.
pub const CHATGPT_PREFERENCE: &str = "builtin/chatgpt";

static REGISTRY: LazyLock<anyhow::Result<Vec<Provider>>> = LazyLock::new(|| {
    let implicit = || {
        let selected = std::env::var("SAKANA_PROVIDER").ok();
        vec![match selected.as_deref() {
            Some("chatgpt") => Provider::chatgpt(),
            id => id
                .and_then(Preset::named)
                .map_or_else(|| bundled().clone(), Preset::provider),
        }]
    };
    let mut providers = match file_path() {
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(text) => {
                parse_providers(&text).with_context(|| format!("can't use {}", path.display()))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => implicit(),
            Err(error) => return Err(error.into()),
        },
        None => implicit(),
    };
    let preferred = STARTUP_PREFERENCE.get().map(String::as_str);
    let force_chatgpt = std::env::var("SAKANA_PROVIDER").as_deref() == Ok("chatgpt");
    if (force_chatgpt
        || preferred == Some(CHATGPT_PREFERENCE)
        || api_login::enabled_at_login("chatgpt"))
        && !providers.iter().any(Provider::is_chatgpt)
    {
        let builtin = Provider::chatgpt();
        if providers.iter().any(|p| api_login::conflicts(p, &builtin)) {
            anyhow::ensure!(!force_chatgpt, "reserved ChatGPT provider ID");
        } else {
            providers.push(builtin);
        }
    }
    // A saved pick can come from /model on a one-run provider override,
    // independently of /login registration.
    for preset in Preset::ALL {
        let selected = preferred == Some(preset.cache_key());
        if !selected && !api_login::enabled_at_login(preset.id()) {
            continue;
        }
        let p = preset.provider();
        if !providers
            .iter()
            .any(|other| api_login::conflicts(other, &p))
            && (selected || p.api_key().is_some())
        {
            providers.push(p);
        }
    }
    Ok(providers)
});

/// Metadata-only profile selection for the dedicated counted headless route.
///
/// Never initialize REGISTRY or hydrate ordinary Direct routes: they may
/// read other accounts' local keys or saved endpoint/deployment metadata.
/// The only additional preset considered is the enrolled
/// OpenAI route when it was explicitly registered or selected in saved state.
pub(crate) fn counted_headless_provider(
    explicit_model: Option<&str>,
    saved_preference: Option<&str>,
    reserved_secondary_id: &str,
) -> anyhow::Result<(Provider, bool)> {
    let environment = std::env::var("SAKANA_PROVIDER").ok();
    let invalid = || {
        anyhow::anyhow!(
            "blocked: saved provider profiles are invalid or unreadable; no provider request"
        )
    };
    let implicit = || {
        // Preserve the ordinary implicit ID/default selection semantics
        // without lazily activating a Direct route or the global registry.
        if environment.as_deref() == Some("chatgpt") {
            return Ok(vec![Provider::chatgpt()]);
        }
        if let Some(preset) = environment.as_deref().and_then(Preset::named) {
            return Ok(vec![preset.profile_metadata()]);
        }
        parse_counted_profiles(BUNDLED_FILE)
            .map(|profiles| profiles.into_iter().take(1).collect())
            .map_err(|_| invalid())
    };
    let path = file_path().ok_or_else(invalid)?;
    let mut available = match crate::swarm::headless_metadata::read(&path).map_err(|_| invalid())? {
        Some(text) => parse_counted_profiles(&text).map_err(|_| invalid())?,
        None => implicit()?,
    };
    let official = Preset::OpenAi.profile_metadata();
    if (saved_preference == Some(official.cache_key().as_ref())
        || api_login::enabled_at_login("openai"))
        && !available.iter().any(|p| api_login::conflicts(p, &official))
    {
        available.push(official);
    }
    let by_id = |id: &str| available.iter().find(|p| p.id == id);
    if let Some(id) = environment.as_deref() {
        anyhow::ensure!(
            by_id(id).is_some(),
            "blocked: selected provider profile is unavailable; no provider request"
        );
    }
    let selected = if let Some((prefix, _)) = explicit_model.and_then(|model| model.split_once('/')) {
        by_id(prefix)
    } else if let Some(id) = environment.as_deref() {
        by_id(id)
    } else if let Some(preference) = saved_preference {
        available.iter().find(|p| if p.is_chatgpt() {
            preference == CHATGPT_PREFERENCE
        } else { p.cache_key() == preference })
    } else {
        let [only] = available.as_slice() else {
            anyhow::bail!("blocked: multiple provider profiles; explicitly select an existing profile; no provider request");
        };
        Some(only)
    }.context("blocked: selected provider profile is unavailable; explicitly select an existing profile; no provider request")?;
    anyhow::ensure!(
        crate::swarm::counted_project_profile_supported(selected),
        "blocked: current profile has no enrolled counted provider route; no provider request"
    );
    // Never reinterpret a user-defined or ordinary profile name as the
    // detached host's independently checked recipient. Use the same pure
    // snapshot, not a second credential lookup or registry activation.
    Ok((
        selected.clone(),
        available.iter().any(|p| p.id == reserved_secondary_id),
    ))
}

/// Resolve only the already registered official Anthropic recipient, with
/// metadata parsing but no registry activation, other account routes or keys.
#[cfg(target_os = "linux")]
pub(crate) fn counted_headless_anthropic_profile() -> anyhow::Result<Provider> {
    let denied = || {
        anyhow::anyhow!(
            "blocked: explicitly register the official Anthropic profile; no provider request"
        )
    };
    let path = file_path().ok_or_else(denied)?;
    let canonical = Preset::Anthropic.profile_metadata();
    let available = match crate::swarm::headless_metadata::read(&path).map_err(|_| denied())? {
        Some(text) => parse_counted_profiles(&text).map_err(|_| denied())?,
        None => Vec::new(),
    };
    if let Some(profile) = available.iter().find(|p| p.id == canonical.id) {
        anyhow::ensure!(profile == &canonical, "blocked: secondary Anthropic profile is not the official built-in; no provider request");
    } else {
        anyhow::ensure!(
            api_login::enabled_at_login("anthropic"),
            "blocked: explicitly register the official Anthropic profile; no provider request"
        );
    }
    anyhow::ensure!(std::env::var_os("ANTHROPIC_BASE_URL").is_none(), "blocked: Anthropic endpoint override unsupported for the counted Worker; no provider request");
    Ok(canonical)
}

// One immutable snapshot per possible preset activation (plus ChatGPT).
// Filling Azure's unbound configuration row consumes its activation slot just
// like appending the preset; references into earlier snapshots remain valid.
static SIGNED_IN_PROVIDERS: [OnceLock<Vec<Provider>>; Preset::ALL.len() + 1] =
    [const { OnceLock::new() }; Preset::ALL.len() + 1];

fn register_login(provider: &Provider) -> anyhow::Result<()> {
    let mut previous = REGISTRY.as_deref().unwrap_or_default();
    for slot in &SIGNED_IN_PROVIDERS {
        if previous.contains(provider) {
            return Ok(());
        }
        if let Some(next) = slot.get() {
            previous = next;
            continue;
        }
        let mut replace = None;
        for (index, p) in previous.iter().enumerate() {
            if api_login::conflicts(p, provider) {
                anyhow::ensure!(
                    direct::first_azure_binding(p, provider) && replace.is_none(),
                    "provider ID or key variable conflicts with configuration"
                );
                replace = Some(index);
            }
        }
        previous = slot.get_or_init(|| {
            let mut next = previous.to_vec();
            if let Some(index) = replace {
                next[index] = provider.clone();
            } else {
                next.push(provider.clone());
            }
            next
        });
    }
    anyhow::ensure!(previous.contains(provider), "provider registry full");
    Ok(())
}

/// Use the signed-in account's catalog; never activate a custom alias or change
/// the registry on a login, refresh or catalog failure.
pub async fn activate_chatgpt() -> anyhow::Result<Vec<String>> {
    check()?;
    let existing = configured().iter().find(|p| p.is_chatgpt());
    let builtin = Provider::chatgpt();
    let provider = existing.unwrap_or(&builtin);
    anyhow::ensure!(
        existing.is_some()
            || !configured()
                .iter()
                .any(|p| { p.id == provider.id || p.cache_key() == provider.cache_key() }),
        "reserved ChatGPT provider ID"
    );
    let ids = crate::model_catalog::refresh_provider(provider).await?;
    if existing.is_none() {
        register_login(&builtin)?;
    }
    Ok(ids)
}

/// Enabled providers in file order, then any added by interactive sign-in.
pub fn configured() -> &'static [Provider] {
    SIGNED_IN_PROVIDERS
        .iter()
        .rev()
        .find_map(OnceLock::get)
        .map_or_else(|| REGISTRY.as_deref().unwrap_or_default(), Vec::as_slice)
}

/// Keep the explicitly enabled subscription available for history resume
/// even after a subsequent selection makes a different provider the default.
pub fn remember_chatgpt_registration() -> anyhow::Result<()> {
    api_login::remember_activation("chatgpt")
}

/// Default for an unqualified model, not mutable process-wide session state.
pub fn active() -> &'static Provider {
    let selected = std::env::var("SAKANA_PROVIDER").ok();
    configured()
        .iter()
        .find(|p| Some(&p.id) == selected.as_ref())
        .or_else(preferred_provider)
        .or_else(|| configured().first())
        .unwrap_or_else(|| bundled())
}

fn preferred_provider() -> Option<&'static Provider> {
    let preferred = STARTUP_PREFERENCE.get()?.as_str();
    configured().iter().find(|p| {
        if p.is_chatgpt() {
            preferred == CHATGPT_PREFERENCE
        } else {
            p.cache_key() == preferred
        }
    })
}

/// Do not silently send a new conversation to the first endpoint after the
/// saved provider was removed or replaced by a different kind of provider.
pub fn check_startup_preference() -> anyhow::Result<()> {
    anyhow::ensure!(
        std::env::var_os("SAKANA_PROVIDER").is_some() || STARTUP_PREFERENCE.get().is_none() || preferred_provider().is_some(),
        "the saved provider is no longer configured; set SAKANA_PROVIDER or choose --model provider/model"
    );
    Ok(())
}

// Before native Anthropic was registered, OpenRouter already accepted
// `anthropic/<model>` as an exact wire ID. Only a selected pinned router or
// an explicitly declared literal on a selected custom profile proves that
// legacy destination. An unrelated singleton or stale disk catalog does not.
fn owns_native_looking_literal(
    p: &Provider,
    prefix: &str,
    reference: &str,
    selected: bool,
) -> bool {
    selected
        && (p.preset == Some(Preset::OpenRouter) && prefix == "anthropic"
            || p.preset.is_none() && !p.is_chatgpt() && p.model_override.contains_key(reference))
}

// These opt-in profiles use the same namespace as provider-qualified model
// references. Their absence is not consent to send to a different singleton.
fn scoped_profile_prefix(prefix: &str) -> bool {
    prefix == "bedrock"
        || matches!(
            Preset::named(prefix),
            Some(Preset::Gemini | Preset::VertexExpress | Preset::Bedrock(_) | Preset::Direct(_))
        )
}

fn owns_scoped_profile_literal(provider: &Provider, reference: &str) -> bool {
    (provider.preset.is_none()
        && !provider.is_chatgpt()
        && provider.model_override.contains_key(reference))
        || (provider.preset == Some(Preset::OpenRouter)
            && crate::model_catalog::with_live_model(
                provider,
                &provider.api_key().unwrap_or_default(),
                reference,
                |entry| entry.is_some(),
            ) == Some(true))
}

/// Split the provider prefix only once; the rest is the exact wire slug.
pub fn selection(reference: &str) -> anyhow::Result<(&'static Provider, &str)> {
    check()?;
    let reference = reference.trim();
    anyhow::ensure!(!reference.is_empty(), "empty model name");
    if let Some((prefix, slug)) = reference.split_once('/') {
        if let Some(provider) = configured().iter().find(|p| p.id == prefix) {
            provider.check_api_route()?;
            anyhow::ensure!(!slug.is_empty(), "missing model name after {prefix}/");
            return Ok((provider, slug));
        }
        // A configured ID (including a pre-existing custom "openrouter" alias)
        // is an explicit destination. Only an unmatched prefix could otherwise
        // fall through to an unrelated singleton as a literal wire slug.
        if matches!(prefix, "anthropic" | "anthropic-gateway") {
            let selected = active();
            let explicit_target = configured().len() == 1
                || std::env::var("SAKANA_PROVIDER").as_deref() == Ok(selected.id.as_str())
                || preferred_provider().is_some_and(|p| p == selected);
            anyhow::ensure!(!slug.is_empty() && owns_native_looking_literal(selected,prefix,reference,explicit_target),
                "No unambiguous Anthropic destination. Choose /model, enable Anthropic API, or qualify the full literal ID with the intended gateway's provider ID.");
            return Ok((selected, reference));
        }
        if scoped_profile_prefix(prefix) {
            let selected = active();
            let explicit = configured().len() == 1
                || std::env::var("SAKANA_PROVIDER").as_deref() == Ok(selected.id.as_str())
                || preferred_provider().is_some_and(|p| p == selected);
            anyhow::ensure!(
                !slug.is_empty() && explicit && owns_scoped_profile_literal(selected, reference),
                "Provider {prefix} is not enabled. Choose /login or qualify a literal model ID with the intended provider."
            );
            return Ok((selected, reference));
        }
        anyhow::ensure!(
            prefix != Preset::OpenRouter.id(),
            "OpenRouter is not enabled; choose /login → OpenRouter API or set SAKANA_PROVIDER=openrouter. For a literal gateway model ID, qualify it with that gateway's provider ID."
        );
        anyhow::ensure!(
            configured().len() == 1,
            "unknown provider {prefix}; use provider/model (including the full model slug)"
        );
    }
    let provider = active();
    provider.check_api_route()?;
    Ok((provider, reference))
}

/// Resolve an explicit interactive `/model` against the session on screen.
/// A restored conversation's provider is not the process startup default.
pub fn resolve_session_input<'a>(
    current: &str,
    reference: &'a str,
) -> anyhow::Result<(&'static Provider, &'a str)> {
    check()?;
    let text = reference.trim();
    let Some((prefix, remainder)) = text.split_once('/') else {
        return resolve_input(text);
    };
    if (!matches!(prefix, "anthropic" | "anthropic-gateway") && !scoped_profile_prefix(prefix))
        || configured().iter().any(|p| p.id == prefix)
    {
        // A registered provider prefix is an intentional switch.
        return resolve_input(text);
    }
    // Slash-bearing wire slugs are recorded with the provider's prefix. An
    // old bare model in a multi-provider UI cannot establish an account.
    let bound = current
        .split_once('/')
        .and_then(|(id, slug)| configured().iter().find(|p| p.id == id).map(|p| (p, slug)))
        .or_else(|| match configured() {
            [only] => Some((only, current)),
            _ => None,
        });
    if let Some((provider, prior)) = bound {
        if !remainder.is_empty()
            && (if scoped_profile_prefix(prefix) {
                owns_scoped_profile_literal(provider, text)
            } else {
                prior == text || owns_native_looking_literal(provider, prefix, text, true)
            })
        {
            return Ok((provider, text));
        }
    }
    anyhow::bail!("Cannot attribute this model to the current session. Choose /model or qualify the full wire ID with its provider.")
}

/// Resolve human input before converting it into an unambiguous internal
/// reference. Older configurations sent the entire model string on the wire.
pub fn resolve_input(reference: &str) -> anyhow::Result<(&'static Provider, &str)> {
    let (provider, slug) = selection(reference)?;
    let text = reference.trim();
    if slug != text {
        if slug.starts_with("openrouter/") && provider.id != Preset::OpenRouter.id() {
            // Preserve the pre-existing OpenRouter qualification behavior.
            return Ok((provider, slug));
        }
        let nested_native = slug.split_once('/').is_some_and(|(id, _)| {
            provider.id != id
                && (matches!(id, "anthropic" | "anthropic-gateway") || scoped_profile_prefix(id))
        });
        let catalog = crate::model_catalog::model_ids_for(provider);
        let known =
            |id: &str| catalog.iter().any(|s| s == id) || provider.model_override.contains_key(id);
        // As in Pi: an exact suffix wins, then an exact literal ID. Without
        // catalog evidence preserve the single-provider legacy interpretation.
        // A repeated provider prefix explicitly qualifies that literal slug.
        if !known(slug)
            && (known(text)
                || !nested_native
                    && configured().len() == 1
                    && provider.preset.is_none()
                    && !provider.is_chatgpt()
                    && catalog.is_empty()
                    && !slug.starts_with(&format!("{}/", provider.id)))
        {
            return Ok((provider, text));
        }
    }
    Ok((provider, slug))
}

/// The API-key variables of every provider in the user's file and the bundled
/// one, so what the shell tools hide does not depend on the active provider.
pub(crate) fn api_key_envs() -> &'static [String] {
    static NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
        let user = file_path().and_then(|path| std::fs::read_to_string(path).ok());
        [Some(BUNDLED_FILE), user.as_deref()]
            .into_iter()
            .flatten()
            .flat_map(api_key_envs_in)
            .chain(Preset::ALL.into_iter().map(|p| p.key_env().to_owned()))
            .chain([
                anthropic::GATEWAY_KEY.to_owned(),
                "GOOGLE_API_KEY".to_owned(),
                "AWS_BEARER_TOKEN_BEDROCK".to_owned(),
            ])
            .collect()
    });
    &NAMES
}

/// The API-key variables named in `text`; none when it does not parse.
fn api_key_envs_in(text: &str) -> Vec<String> {
    serde_json::from_str::<ProvidersFile>(text)
        .map_or_else(|_| Vec::new(), |file| file.providers)
        .into_iter()
        .filter_map(|provider| provider["env_keys"]["api_key"].as_str().map(str::to_owned))
        .collect()
}

/// Errors if `~/.sakana/providers.json` exists but can't be used. Clients stop
/// on this at startup: falling back to the bundled provider would send the
/// user's key to the wrong endpoint.
pub fn check() -> anyhow::Result<()> {
    REGISTRY
        .as_ref()
        .map_err(|err| anyhow::anyhow!("{err:#}"))?;
    if let Ok(name) = std::env::var("SAKANA_PROVIDER") {
        // An explicit provider/model may override this known default. Check
        // whether the selected route itself is enabled only after resolving it.
        anyhow::ensure!(
            configured().iter().any(|p| p.id == name),
            "unknown provider {name}"
        );
    }
    Ok(())
}

fn file_path() -> Option<PathBuf> {
    Some(crate::project_config::global_config_dir()?.join(PROVIDERS_FILE))
}

#[cfg(test)]
fn check_at(path: &Path) -> anyhow::Result<()> {
    if path.exists() {
        first_provider(path).with_context(|| {
            format!(
                "can't use {} (fix or delete it, then restart)",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// The first entry of the file at `path`.
#[cfg(test)]
fn first_provider(path: &Path) -> anyhow::Result<Provider> {
    parse_first_provider(&std::fs::read_to_string(path)?)
}

fn parse_first_provider(text: &str) -> anyhow::Result<Provider> {
    parse_providers(text)?
        .into_iter()
        .next()
        .context("it lists no providers")
}

// Existing custom installations can legitimately contain a now-reserved
// vendor key name. Preserve the id and its position, never its old destination
// or credential. Other declared profiles may still be selected explicitly.
fn reserved_custom_key(key: &str) -> Option<(&'static str, &'static str)> {
    if key.eq_ignore_ascii_case("GOOGLE_API_KEY") {
        return Some(("GOOGLE_API_KEY", "gemini"));
    }
    Preset::ALL
        .into_iter()
        .find(|p| {
            matches!(
                p,
                Preset::Direct(_) | Preset::Bedrock(_) | Preset::VertexExpress | Preset::Gemini
            ) && key.eq_ignore_ascii_case(p.key_env())
        })
        .map(|p| (p.key_env(), p.id()))
}

fn quarantine_custom(mut provider: Provider) -> Provider {
    let Some((env, builtin)) = provider
        .env_keys
        .api_key
        .as_deref()
        .and_then(reserved_custom_key)
    else {
        return provider;
    };
    if provider.preset.is_none() && !provider.is_chatgpt() {
        provider.base_url.clear();
        provider.env_keys = EnvKeys::default();
        provider.model_override.clear();
        provider.reasoning_efforts.clear();
        provider.model_list = ModelListOp::default();
        provider.quota = QuotaMethod::Unknown;
        provider.login = Login::DisabledCustom {
            env: env.into(),
            builtin: builtin.into(),
        };
    }
    provider
}

/// Counted account identity must stay unambiguous before an ordinary JSON
/// Value could discard an earlier duplicate name. Leave general/interactive
/// parsing and unrelated profile extensions alone. These projections inspect
/// only field names; the regular parser below still checks their actual types.
fn parse_counted_profiles(text: &str) -> anyhow::Result<Vec<Provider>> {
    use serde::de::IgnoredAny;

    #[derive(Default, Deserialize)]
    struct KeyBinding {
        #[serde(default, rename = "api_key")]
        _api_key: IgnoredAny,
        #[serde(default, rename = "base_url")]
        _base_url: IgnoredAny,
        #[serde(default, rename = "sakana_console_url")]
        _console_url: IgnoredAny,
    }
    #[derive(Deserialize)]
    struct Identity {
        #[serde(default, rename = "id")]
        _id: IgnoredAny,
        #[serde(default, rename = "builtin")]
        _builtin: IgnoredAny,
        #[serde(default, rename = "base_url")]
        _base_url: IgnoredAny,
        #[serde(default, rename = "region")]
        _region: IgnoredAny,
        #[serde(default, rename = "env_keys")]
        _env_keys: KeyBinding,
    }
    #[derive(Deserialize)]
    struct Identities {
        #[serde(rename = "providers")]
        _profiles: Vec<Identity>,
    }
    anyhow::ensure!(
        text.trim_start().starts_with('{'),
        "expected named provider document"
    );
    // Struct field visitors reject duplicate known names on the original bytes.
    serde_json::from_str::<Identities>(text)?;
    let entries = serde_json::from_str::<ProvidersFile>(text)?.providers;
    anyhow::ensure!(
        entries.iter().all(|entry| entry.is_object()
            && entry
                .get("env_keys")
                .is_none_or(serde_json::Value::is_object)),
        "expected named provider metadata"
    );
    parse_provider_entries(entries, Preset::profile_metadata)
}

fn parse_providers(text: &str) -> anyhow::Result<Vec<Provider>> {
    parse_provider_entries(
        serde_json::from_str::<ProvidersFile>(text)?.providers,
        Preset::provider,
    )
}

// Both callers enforce the same identities, reserved key variables and
// collision checks. Only ordinary registry hydration supplies a constructor
// that loads Direct routing metadata. The explicitly configured Bedrock and
// Anthropic gateway branches below use pinned non-Direct presets.
fn parse_provider_entries(
    entries: Vec<serde_json::Value>,
    make_preset: fn(Preset) -> Provider,
) -> anyhow::Result<Vec<Provider>> {
    anyhow::ensure!(!entries.is_empty(), "it lists no providers");
    let mut providers = Vec::<Provider>::with_capacity(entries.len());
    for entry in entries {
        let provider: Provider = if entry["builtin"] == "bedrock" {
            presets::bedrock::configured(&entry)?
        } else if entry["builtin"] == "anthropic-gateway" {
            anthropic::gateway(&entry)?
        } else if let Some(builtin) = entry.get("builtin") {
            let name = builtin.as_str().context("builtin must name a provider")?;
            anyhow::ensure!(
                entry.as_object().is_some_and(|o| o.len() == 1),
                "built-in providers do not accept endpoint or credential overrides"
            );
            if name == "chatgpt" {
                Provider::chatgpt()
            } else {
                make_preset(
                    Preset::named(name)
                        .with_context(|| format!("unknown built-in provider {name}"))?,
                )
            }
        } else {
            quarantine_custom(serde_json::from_value(entry)?)
        };
        anyhow::ensure!(
            !provider.id.trim().is_empty()
                && !provider.id.contains('/')
                && provider.id.trim() == provider.id
                && !provider.id.chars().any(char::is_control),
            "provider id must be nonempty and cannot contain '/' or control characters"
        );
        anyhow::ensure!(
            !providers
                .iter()
                .any(|p| p.id == provider.id || p.cache_key() == provider.cache_key()),
            "duplicate provider or cache id: {}",
            provider.id
        );
        if let Some(key) = &provider.env_keys.api_key {
            anyhow::ensure!(
                (!key.eq_ignore_ascii_case("ANTHROPIC_API_KEY") && !key.eq_ignore_ascii_case(anthropic::GATEWAY_KEY)) || provider.is_anthropic(),
                "Anthropic credential variables are reserved for their explicitly bound native profiles"
            );
            anyhow::ensure!(
                !providers
                    .iter()
                    .any(|p| p.env_keys.api_key.as_ref() == Some(key)),
                "each provider requires a distinct api_key environment variable"
            );
        }
        providers.push(provider);
    }
    if providers.iter().all(Provider::disabled_custom) {
        providers[0].check_api_route()?;
    }
    Ok(providers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn counted_profile_identity_rejects_duplicate_binding_fields_without_changing_ordinary_parsing()
    {
        let inputs = [
            r#"{"providers":[{"builtin":"other","builtin":"openai"}]}"#,
            r#"{"providers":[{"builtin":"openai"},{"id":"first","id":"second","base_url":"https://inert.invalid","reasoning_efforts":[]}]}"#,
            r#"{"providers":[{"builtin":"openai"},{"id":"other","base_url":"https://inert.invalid","reasoning_efforts":[],"env_keys":{"api_key":"INERT_A","api_key":"INERT_B"}}]}"#,
        ];
        for text in inputs {
            assert!(parse_counted_profiles(text).is_err());
            assert!(parse_providers(text).is_ok());
        }
        assert!(parse_counted_profiles(
            r#"{"neutralExtension":true,"providers":[{"builtin":"openai"}]}"#
        )
        .is_ok());
    }

    #[test]
    fn counted_direct_profiles_keep_id_cache_and_reserved_key_identity_without_route_hydration() {
        let entries = parse_counted_profiles(r#"{"providers":[{"builtin":"openai"},{"builtin":"azure-openai"},{"builtin":"nvidia-nim"}]}"#).unwrap();
        assert_eq!(entries.len(), 3);
        for (profile, preset) in entries.iter().zip([
            Preset::OpenAi,
            Preset::Direct(direct::Direct::Azure),
            Preset::Direct(direct::Direct::Nvidia),
        ]) {
            assert_eq!(profile.id, preset.id());
            assert_eq!(profile.cache_key(), preset.cache_key());
            assert_eq!(profile.env_keys.api_key.as_deref(), Some(preset.key_env()));
            assert!(profile.model_override.is_empty());
        }
        assert!(entries[1].base_url.is_empty()); // unhydrated Azure identity
        assert_eq!(entries[2].base_url, "https://integrate.api.nvidia.com/v1");

        for invalid in [
            r#"{"providers":[{"builtin":"openai"},{"builtin":"azure-openai"},{"builtin":"azure-openai"}]}"#,
            r#"{"providers":[{"builtin":"openai"},{"builtin":"nvidia-nim"},{"id":"nvidia-nim","base_url":"https://inert.invalid","reasoning_efforts":[]}]}"#,
            r#"{"providers":[{"builtin":"openai"},{"builtin":"azure-openai","base_url":"https://inert.invalid"}]}"#,
            r#"{"providers":[{"builtin":"openai"},{"id":"other","base_url":"https://inert.invalid","reasoning_efforts":[],"env_keys":{"api_key":"OPENAI_API_KEY"}}]}"#,
        ] {
            assert!(parse_counted_profiles(invalid).is_err());
        }
        let ordinary_binding = parse_counted_profiles(r#"{"providers":[{"builtin":"openai"},{"builtin":"azure-openai"},{"id":"legacy","base_url":"https://inert.invalid","reasoning_efforts":[],"env_keys":{"api_key":"AZURE_OPENAI_API_KEY"}},{"id":"bedrock-eu-west-2","base_url":"https://inert.invalid","reasoning_efforts":[]}]}"#).unwrap();
        assert!(ordinary_binding[2].disabled_custom());
        assert_eq!(ordinary_binding[3].id, "bedrock-eu-west-2");
    }

    fn provider_for(server: &MockServer) -> Provider {
        let mut provider = parse_first_provider(BUNDLED_FILE).unwrap();
        provider.base_url = server.uri();
        provider
    }

    fn write(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        let path = dir.path().join(PROVIDERS_FILE);
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn anthropic_namespace_requires_current_native_or_proven_legacy_destination() {
        let literal = "anthropic/claude-example";
        let router = Preset::OpenRouter.provider();
        assert!(owns_native_looking_literal(
            &router,
            "anthropic",
            literal,
            true
        ));
        assert!(!owns_native_looking_literal(
            &router,
            "anthropic",
            literal,
            false
        ));
        let mut gateway = bundled().clone();
        assert!(!owns_native_looking_literal(
            &gateway,
            "anthropic",
            literal,
            true
        ));
        gateway
            .model_override
            .insert(literal.into(), serde_json::json!({}));
        assert!(owns_native_looking_literal(
            &gateway,
            "anthropic",
            literal,
            true
        ));
        assert!(!owns_native_looking_literal(
            &gateway,
            "anthropic",
            "anthropic/other",
            true
        ));
        assert!(!owns_native_looking_literal(
            &gateway,
            "anthropic",
            literal,
            false
        ));
    }

    #[test]
    fn registry_preserves_provider_identity_and_pins_subscription_transport() {
        let entries = serde_json::json!({"providers": [
            {"id":"work", "base_url":"https://one.invalid", "reasoning_efforts":["low"]},
            {"builtin":"chatgpt"},
            {"id":"local", "base_url":"http://localhost", "reasoning_efforts":[]}
        ]});
        let providers = parse_providers(&entries.to_string()).unwrap();
        assert_eq!(
            providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["work", "chatgpt", "local"]
        );
        assert!(providers[1].is_chatgpt());
        assert_eq!(providers[1].resolved_base_url(), crate::chatgpt::RESOURCE);
        assert!(providers[1].api_key_from_env().is_none());
        let mut duplicate = entries.clone();
        duplicate["providers"][2]["id"] = "work".into();
        assert!(parse_providers(&duplicate.to_string()).is_err());
        let mut overridden = entries;
        overridden["providers"][1]["base_url"] = "https://other.invalid".into();
        assert!(parse_providers(&overridden.to_string()).is_err());
    }

    #[test]
    fn api_key_envs_cover_every_listed_provider() {
        let listed = r#"{"providers": [
            {"id": "a", "base_url": "https://a.invalid", "reasoning_efforts": [],
             "env_keys": {"api_key": "A_API_KEY"}},
            {"id": "b", "base_url": "https://b.invalid", "reasoning_efforts": [],
             "env_keys": {"api_key": "B_API_KEY"}},
            {"id": "c", "base_url": "https://c.invalid", "reasoning_efforts": []}
        ]}"#;
        assert_eq!(api_key_envs_in(listed), ["A_API_KEY", "B_API_KEY"]);
        assert_eq!(api_key_envs_in(BUNDLED_FILE), ["SAKANA_API_KEY"]);
        assert!(api_key_envs_in("{ not json").is_empty());
    }

    #[test]
    fn first_entry_wins_and_bad_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(first_provider(&dir.path().join("missing.json")).is_err());
        assert!(first_provider(&write(&dir, "{ not json")).is_err());
        assert!(first_provider(&write(&dir, r#"{"providers": []}"#)).is_err());
        let no_efforts =
            r#"{"providers": [{"id": "openai", "base_url": "https://api.openai.com/v1"}]}"#;
        assert!(first_provider(&write(&dir, no_efforts)).is_err());

        let path = write(
            &dir,
            r#"{"providers": [
                {"id": "openai", "base_url": "https://api.openai.com/v1", "reasoning_efforts": []},
                {"id": "sakana", "base_url": "https://api.sakana.ai/v1", "reasoning_efforts": ["high"]}
            ]}"#,
        );
        let provider = first_provider(&path).unwrap();
        assert_eq!(provider.id, "openai");
        assert_eq!(provider.base_url, "https://api.openai.com/v1");
        assert!(provider.reasoning_efforts.is_empty());
    }

    #[test]
    fn check_allows_a_missing_file_and_names_a_bad_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check_at(&dir.path().join("missing.json")).is_ok());

        let path = write(&dir, "{ not json");
        let message = format!("{:#}", check_at(&path).unwrap_err());
        assert!(message.contains(&path.display().to_string()), "{message}");
    }

    #[test]
    fn a_models_own_efforts_win_over_the_providers() {
        let provider = parse_first_provider(
            r#"{"providers": [{
                "id": "openai",
                "base_url": "https://api.openai.com/v1",
                "reasoning_efforts": ["low", "high"],
                "model_override": {"gpt-5": {"reasoning_efforts": ["minimal"]}}
            }]}"#,
        )
        .unwrap();
        assert_eq!(provider.efforts_for("gpt-5").into_owned(), vec!["minimal"]);
        assert_eq!(
            provider.efforts_for("gpt-4o").into_owned(),
            vec!["low", "high"]
        );
    }

    #[test]
    fn login_method_controls_sakana_console_url() {
        let without_login = parse_first_provider(
            r#"{"providers": [{
                "id": "openai",
                "base_url": "https://api.openai.com/v1",
                "reasoning_efforts": []
            }]}"#,
        )
        .unwrap();
        assert_eq!(without_login.sakana_console_url(), None);

        let with_sakana_login = parse_first_provider(
            r#"{"providers": [{
                "id": "sakana",
                "base_url": "https://api.sakana.ai/v1",
                "reasoning_efforts": ["high"],
                "login": {
                    "method": "sakana",
                    "console_url": "https://console.example.test"
                }
            }]}"#,
        )
        .unwrap();
        assert_eq!(
            with_sakana_login.sakana_console_url().as_deref(),
            Some("https://console.example.test")
        );
    }

    #[tokio::test]
    async fn lists_deduped_ids_in_order_with_bearer_auth() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "testfugu"},
                    {"id": " testfugu-ultra "},
                    {"id": "testfugu"},
                    {"id": ""},
                ]
            })))
            .mount(&server)
            .await;

        let models = provider_for(&server)
            .list_models("key")
            .await
            .expect("list");
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["testfugu", "testfugu-ultra"],
            "trimmed, deduped, ordered"
        );
    }

    #[tokio::test]
    async fn model_catalog_keeps_first_accepted_metadata_across_dedup_threshold() {
        use serde_json::json;

        for count in [
            16,
            MODEL_LIST_LINEAR_DEDUP_LIMIT - 1,
            MODEL_LIST_LINEAR_DEDUP_LIMIT,
            MODEL_LIST_LINEAR_DEDUP_LIMIT + 1,
            1024,
        ] {
            let server = MockServer::start().await;
            let mut provider = provider_for(&server);
            // The fixture must always stay on its loopback server.
            provider.env_keys.base_url = None;
            provider.model_override.insert(
                "mapped-duplicate".into(),
                json!({"id": " model-0000 ", "context_window": 999_999}),
            );
            provider.model_override.insert(
                "new-alias".into(),
                json!({
                    "id": " renamed-model ",
                    "context_window": 777,
                    "name": "Renamed",
                    "reasoning_efforts": ["low", "high"],
                    "default_effort": "high",
                }),
            );
            provider
                .model_override
                .insert("disabled-by-override".into(), json!({"disabled": true}));

            let mut data = vec![json!({"id": ""}), json!({"id": "  "})];
            for i in 0..count {
                let id = format!("model-{i:04}");
                // A disabled first occurrence must not claim the ID.
                if i % 17 == 0 {
                    data.push(json!({"id": id, "disabled": true}));
                }
                data.push(json!({
                    "id": format!(" {id} "),
                    "context_window": 1000 + i,
                }));
                if i % 7 == 0 {
                    data.push(json!({"id": id, "context_window": 999_999}));
                }
            }
            // These cross the lazy set boundary in the larger fixtures.
            data.extend([
                json!({"id": " mapped-duplicate "}),
                json!({"id": "disabled-by-override"}),
                json!({"id": "new-alias"}),
                json!({"id": " renamed-model ", "context_window": 999_999}),
                json!({"id": "model-0000", "disabled": true}),
            ]);
            Mock::given(method("GET"))
                .and(path("/models"))
                .and(header("authorization", "Bearer key"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": data})))
                .expect(1)
                .mount(&server)
                .await;

            let entries = provider.catalog_entries("key").await.expect("catalog");
            assert_eq!(entries.len(), count + 1, "fixture size: {count}");
            for (i, entry) in entries[..count].iter().enumerate() {
                assert_eq!(entry.model.id, format!("model-{i:04}"));
                assert_eq!(entry.model.context_window, Some(1000 + i as u64));
                assert!(!entry.model.disabled);
            }
            let renamed = &entries[count];
            assert_eq!(renamed.model.id, "renamed-model");
            assert_eq!(renamed.model.context_window, Some(777));
            assert_eq!(renamed.name.as_deref(), Some("Renamed"));
            assert_eq!(
                renamed.reasoning_efforts.as_deref(),
                Some(&["low".to_owned(), "high".to_owned()][..])
            );
            assert_eq!(renamed.default_effort.as_deref(), Some("high"));
        }
    }

    #[tokio::test]
    async fn reads_metadata_and_drops_malformed_values() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("X-Sakana-Include-Model-Metadata", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "listed", "context_window": 400_000, "is_representative": true},
                    {"id": "missing"},
                    {"id": "zero", "context_window": 0},
                    {"id": "text", "context_window": "1000000", "is_representative": "yes"},
                    {"id": "float", "context_window": 1.5},
                ]
            })))
            .mount(&server)
            .await;

        let models = provider_for(&server)
            .list_models("key")
            .await
            .expect("list");
        assert_eq!(models[0].context_window, Some(400_000));
        assert_eq!(models[0].is_representative, Some(true));
        assert_eq!(models.len(), 5, "every model stays listed");
        for model in &models[1..] {
            assert_eq!(model.context_window, None, "{}", model.id);
            assert_eq!(model.is_representative, None, "{}", model.id);
        }
    }

    #[tokio::test]
    async fn applies_provider_override_without_dropping_other_models() {
        let mut provider = parse_first_provider(
            r#"{"providers": [{
            "id": "sakana", "base_url": "https://example.invalid/v1", "reasoning_efforts": [],
            "model_override": {"preferred": {"is_preferred": true}}
        }]}"#,
        )
        .unwrap();
        let server = MockServer::start().await;
        provider.base_url = server.uri();
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": " preferred ", "is_representative": false},
                    {"id": "other-model", "is_preferred": false},
                ]
            })))
            .mount(&server)
            .await;

        let models = provider.list_models("").await.expect("list");
        assert_eq!(models[0].id, "preferred");
        assert_eq!(models[0].is_representative, Some(false));
        assert_eq!(models[0].is_preferred, Some(true));
        assert_eq!(models[1].is_preferred, Some(false));
    }

    #[tokio::test]
    async fn error_status_surfaces_as_http_error_and_empty_data_is_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let err = provider_for(&server).list_models("").await.unwrap_err();
        assert!(matches!(err, LlmError::Http { status: 500, .. }));

        // The caller, rather than the provider, decides what an empty offering means.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&server)
            .await;
        assert_eq!(
            provider_for(&server).list_models("").await.expect("ok"),
            Vec::<ModelMetadata>::new()
        );
    }

    #[tokio::test]
    async fn an_item_with_a_bad_id_fails_the_listing() {
        for prefix in [0, MODEL_LIST_LINEAR_DEDUP_LIMIT + 1] {
            let server = MockServer::start().await;
            let mut data: Vec<_> = (0..prefix)
                .map(|i| serde_json::json!({"id": format!("model-{i}")}))
                .collect();
            // Validation still fails the entire listing, even after the set
            // has been created and a substantial prefix has been accepted.
            data.push(serde_json::json!({"id": 1}));
            Mock::given(method("GET"))
                .and(path("/models"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": data})),
                )
                .mount(&server)
                .await;

            let mut provider = provider_for(&server);
            provider.env_keys.base_url = None;
            let err = provider.list_models("").await.unwrap_err();
            assert!(matches!(&err, LlmError::Transport(m) if m.contains("bad response")));
        }
    }

    #[test]
    fn a_usage_response_parses_with_the_ignored_fields_dropped() {
        let quota: Quota = serde_json::from_str(
            r#"{
                "billing_mode": "subscription",
                "plan": null,
                "window_seconds": 18000,
                "window_usage": {
                    "usage_percent": 10.164691041666666,
                    "reset_at": "2026-11-20T10:43:32Z"
                },
                "weekly_usage": {
                    "usage_percent": 13.250057826086955,
                    "reset_at": "2026-11-23T00:00:00Z"
                },
                "pay_as_you_go": {"available_amount_micro_usd": 0}
            }"#,
        )
        .unwrap();

        let window = quota.window_usage.expect("window usage");
        assert_eq!(window.usage_percent, 10.164691041666666);
        assert_eq!(window.reset_at, "2026-11-20T10:43:32Z".parse().ok());
        let weekly = quota.weekly_usage.expect("weekly usage");
        assert_eq!(weekly.reset_at, "2026-11-23T00:00:00Z".parse().ok());
        assert_eq!(
            quota
                .pay_as_you_go
                .map(|payg| payg.available_amount_micro_usd),
            Some(0)
        );
    }

    #[test]
    fn a_signed_prepaid_balance_preserves_subscription_usage() {
        let quota: Quota = serde_json::from_value(serde_json::json!({
            "billing_mode": "subscription",
            "window_usage": {"usage_percent": 25.0},
            "weekly_usage": {"usage_percent": 10.0},
            "pay_as_you_go": {"available_amount_micro_usd": -10000}
        }))
        .unwrap();

        assert_eq!(quota.billing_mode, BillingMode::Subscription);
        assert_eq!(quota.window_usage.unwrap().usage_percent, 25.0);
        assert_eq!(quota.weekly_usage.unwrap().usage_percent, 10.0);
        assert_eq!(
            i128::from(quota.pay_as_you_go.unwrap().available_amount_micro_usd),
            -10_000
        );
    }

    #[test]
    fn a_limit_without_a_reset_parses() {
        let quota: Quota = serde_json::from_str(
            r#"{
                "billing_mode": "subscription",
                "window_usage": {"usage_percent": 0.0, "reset_at": null},
                "weekly_usage": {"usage_percent": 100.0, "reset_at": "2026-11-30T00:00:00Z"}
            }"#,
        )
        .unwrap();

        let window = quota.window_usage.expect("window usage");
        assert_eq!((window.usage_percent, window.reset_at), (0.0, None));
        let weekly = quota.weekly_usage.expect("weekly usage");
        assert_eq!(weekly.reset_at, "2026-11-30T00:00:00Z".parse().ok());
    }

    #[test]
    fn absent_sections_read_as_unknown() {
        let quota: Quota =
            serde_json::from_str(r#"{"window_usage": null, "weekly_usage": null}"#).unwrap();
        assert_eq!(quota, Quota::default());
    }

    #[tokio::test]
    async fn quota_comes_from_the_usage_endpoint_of_the_bundled_provider() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .and(header("authorization", "Bearer key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "billing_mode": "subscription",
                "window_usage": {
                    "usage_percent": 10.5,
                    "reset_at": "2026-11-20T10:43:32Z"
                }
            })))
            .mount(&server)
            .await;

        let quota = provider_for(&server).quota("key").await;
        assert_eq!(
            quota.window_usage.expect("window usage").usage_percent,
            10.5
        );
        assert_eq!(quota.weekly_usage, None);
    }

    #[tokio::test]
    async fn a_provider_without_a_quota_api_answers_without_a_request() {
        let provider = parse_first_provider(
            r#"{"providers": [{
                "id": "openai", "base_url": "https://example.invalid/v1", "reasoning_efforts": []
            }]}"#,
        )
        .unwrap();
        assert_eq!(provider.quota("key").await, Quota::default());

        // A failed query is likewise reported as unknown, not as an error.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        assert_eq!(provider_for(&server).quota("key").await, Quota::default());
    }
    /// A `providers.json` written against the minimal documented shape
    /// (only the fields that existed when the file format shipped) must
    /// keep loading after upgrades add optional fields around it.
    #[test]
    fn legacy_minimal_providers_file_still_loads() {
        let providers = parse_providers(
            r#"{"providers": [
                {"id": "work", "base_url": "https://work.invalid/v1", "reasoning_efforts": ["low", "high"]},
                {"id": "local", "base_url": "http://127.0.0.1:8080/v1", "reasoning_efforts": []}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["work", "local"]
        );
        assert_eq!(providers[0].reasoning_efforts, ["low", "high"]);
        assert!(!providers[0].is_chatgpt());
    }
}
