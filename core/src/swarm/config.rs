//! Swarm configuration: cost presets, per-role provider/model routing,
//! credential isolation, cross-provider opt-in, and usage/cost accounting.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::client::LlmClient;
use crate::project_config::{
    global_config_path, load_runtime_section, save_runtime_section, ConfigError,
};
use crate::providers::{self, Provider};

/// Config section key under `[runtime.<key>]`.
const SWARM_CONFIG_SECTION: &str = "swarm";

/// Role played by an agent inside a swarm run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmRole {
    Coordinator,
    Worker,
    Reviewer,
    Verifier,
}

impl SwarmRole {
    pub const ALL: [Self; 4] = [
        Self::Coordinator,
        Self::Worker,
        Self::Reviewer,
        Self::Verifier,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Worker => "worker",
            Self::Reviewer => "reviewer",
            Self::Verifier => "verifier",
        }
    }
}

impl fmt::Display for SwarmRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SwarmRole {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "coordinator" | "planner" => Ok(Self::Coordinator),
            "worker" | "implementer" => Ok(Self::Worker),
            "reviewer" | "review" => Ok(Self::Reviewer),
            "verifier" | "verify" => Ok(Self::Verifier),
            other => anyhow::bail!(
                "unknown swarm role '{other}' (expected coordinator, worker, reviewer, or verifier)"
            ),
        }
    }
}

/// Named cost/depth presets for swarm limits.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SwarmPreset {
    Eco,
    #[default]
    Balanced,
    Deep,
}

impl SwarmPreset {
    pub const ALL: [Self; 3] = [Self::Eco, Self::Balanced, Self::Deep];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eco => "eco",
            Self::Balanced => "balanced",
            Self::Deep => "deep",
        }
    }

    pub const fn default_limits(self) -> PresetLimits {
        match self {
            Self::Eco => PresetLimits {
                max_agents: 2,
                max_rounds: 2,
                token_budget: 60_000,
            },
            Self::Balanced => PresetLimits {
                max_agents: 3,
                max_rounds: 3,
                token_budget: 150_000,
            },
            Self::Deep => PresetLimits {
                max_agents: 5,
                max_rounds: 5,
                token_budget: 350_000,
            },
        }
    }
}

impl fmt::Display for SwarmPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SwarmPreset {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "eco" => Ok(Self::Eco),
            "balanced" => Ok(Self::Balanced),
            "deep" => Ok(Self::Deep),
            other => {
                anyhow::bail!("unknown swarm preset '{other}' (expected eco, balanced, or deep)")
            }
        }
    }
}

/// Concurrency, repair round, and token budget limits for a preset or run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetLimits {
    pub max_agents: usize,
    pub max_rounds: u32,
    pub token_budget: u64,
}

impl PresetLimits {
    /// Validate positive limits before running.
    pub fn validate(self) -> anyhow::Result<Self> {
        anyhow::ensure!(self.max_agents >= 1, "swarm --agents must be at least 1");
        anyhow::ensure!(self.max_rounds >= 1, "swarm --rounds must be at least 1");
        anyhow::ensure!(
            self.token_budget >= 1,
            "swarm --budget must be at least 1 token"
        );
        Ok(self)
    }
}

/// Optional per-model pricing (USD per 1M tokens). Cost is shown only when
/// pricing is explicitly known for every model that consumed tokens.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_usd_per_million: f64,
    pub output_usd_per_million: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_usd_per_million: Option<f64>,
}

impl ModelPricing {
    #[must_use]
    pub fn estimate_usd(&self, input: u64, output: u64, cached_input: u64) -> f64 {
        let cached = cached_input.min(input);
        let uncached = input.saturating_sub(cached);
        let cached_rate = self
            .cached_input_usd_per_million
            .unwrap_or(self.input_usd_per_million);
        let input_cost = (cached as f64)
            .mul_add(cached_rate, uncached as f64 * self.input_usd_per_million)
            / 1_000_000.0;
        let output_cost = (output as f64 * self.output_usd_per_million) / 1_000_000.0;
        input_cost + output_cost
    }
}

/// User-editable per-role model preferences in `[runtime.swarm.roles]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleModelsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<String>,
}

impl RoleModelsConfig {
    pub fn get(&self, role: SwarmRole) -> Option<&str> {
        let value = match role {
            SwarmRole::Coordinator => self.coordinator.as_deref(),
            SwarmRole::Worker => self.worker.as_deref(),
            SwarmRole::Reviewer => self.reviewer.as_deref(),
            SwarmRole::Verifier => self.verifier.as_deref(),
        };
        value.map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn set(&mut self, role: SwarmRole, model: Option<String>) {
        let normalized = model.map(|m| m.trim().to_owned()).filter(|m| !m.is_empty());
        match role {
            SwarmRole::Coordinator => self.coordinator = normalized,
            SwarmRole::Worker => self.worker = normalized,
            SwarmRole::Reviewer => self.reviewer = normalized,
            SwarmRole::Verifier => self.verifier = normalized,
        }
    }
}

/// Persisted `[runtime.swarm]` configuration in `$SAKANA_HOME/config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SwarmUserConfig {
    #[serde(default)]
    pub default_preset: SwarmPreset,
    /// Require explicit opt-in before sharing project context with a provider
    /// other than the main session's provider.
    #[serde(default)]
    pub allow_cross_provider_context: bool,
    /// Specific provider IDs explicitly authorized to receive project context
    /// when different from the main session's provider.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allowed_providers: BTreeSet<String>,
    #[serde(default)]
    pub roles: RoleModelsConfig,
    /// Editable overrides for `eco`, `balanced`, and `deep` presets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub presets: BTreeMap<SwarmPreset, PresetLimits>,
    /// Known pricing entries keyed by `provider/model` or `model`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pricing: BTreeMap<String, ModelPricing>,
}

impl SwarmUserConfig {
    /// Load from `path`; missing file or section yields defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, SWARM_CONFIG_SECTION)?.unwrap_or_default())
    }

    /// Persist to `path`, leaving unrelated `[runtime.*]` sections untouched.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        save_runtime_section(path, SWARM_CONFIG_SECTION, self)
    }

    /// Load from `$SAKANA_HOME/config.toml`, falling back to defaults on error.
    #[must_use]
    pub fn load_global() -> Self {
        global_config_path().map_or_else(Self::default, |path| {
            Self::load(&path).unwrap_or_else(|error| {
                log::warn!("swarm config {}: {error}; using defaults", path.display());
                Self::default()
            })
        })
    }

    /// Resolve effective limits for `preset`, honoring user edits.
    #[must_use]
    pub fn limits_for(&self, preset: SwarmPreset) -> PresetLimits {
        self.presets
            .get(&preset)
            .copied()
            .unwrap_or_else(|| preset.default_limits())
    }

    /// Update an editable preset in memory.
    pub fn set_preset_limits(
        &mut self,
        preset: SwarmPreset,
        limits: PresetLimits,
    ) -> anyhow::Result<()> {
        limits.validate()?;
        self.presets.insert(preset, limits);
        Ok(())
    }

    /// Look up known pricing for a `(provider_id, model_slug)` pair.
    #[must_use]
    pub fn pricing_for(&self, provider_id: &str, model_slug: &str) -> Option<ModelPricing> {
        let qualified = format!("{provider_id}/{model_slug}");
        self.pricing
            .get(&qualified)
            .or_else(|| self.pricing.get(model_slug))
            .copied()
    }
}

/// Per-run explicit overrides passed via CLI flags or `/swarm` arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmRunOverrides {
    pub preset: Option<SwarmPreset>,
    pub max_agents: Option<usize>,
    pub max_rounds: Option<u32>,
    pub token_budget: Option<u64>,
    pub role_models: RoleModelsConfig,
    /// Explicit per-run consent for sharing project context across providers.
    pub allow_cross_provider_context: bool,
}

/// Resolved provider and model assignment for a single swarm role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleAssignment {
    pub role: SwarmRole,
    pub provider_id: String,
    pub model_slug: String,
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub inherited_from_session: bool,
    pub cross_provider: bool,
}

/// All resolved role assignments for a swarm run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAssignments {
    pub session_provider_id: String,
    pub session_model: String,
    pub roles: BTreeMap<SwarmRole, RoleAssignment>,
}

impl ResolvedAssignments {
    pub fn get(&self, role: SwarmRole) -> &RoleAssignment {
        self.roles
            .get(&role)
            .expect("all four swarm roles are always resolved")
    }

    /// Format a concise human-readable summary shown before starting.
    #[must_use]
    pub fn display_summary(&self) -> String {
        SwarmRole::ALL
            .iter()
            .map(|role| {
                let a = self.get(*role);
                format!("{role}={}/{}", a.provider_id, a.model_slug)
            })
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Reason a role cannot run without pausing (never silently fall back).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PauseReason {
    MissingCredentials {
        role: SwarmRole,
        provider_id: String,
        detail: String,
    },
    CrossProviderNotConfigured {
        role: SwarmRole,
        session_provider_id: String,
        target_provider_id: String,
        detail: String,
    },
    MissingProvider {
        role: SwarmRole,
        requested: String,
        detail: String,
    },
    QuotaExhausted {
        role: SwarmRole,
        provider_id: String,
        detail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<String>,
    },
}

impl fmt::Display for PauseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCredentials {
                role,
                provider_id,
                detail,
            } => write!(
                f,
                "paused: {role} requires credentials for provider '{provider_id}' ({detail}); refusing fallback"
            ),
            Self::CrossProviderNotConfigured {
                role,
                session_provider_id,
                target_provider_id,
                detail,
            } => write!(
                f,
                "paused: {role} targets provider '{target_provider_id}' (session uses '{session_provider_id}'); {detail}"
            ),
            Self::MissingProvider {
                role,
                requested,
                detail,
            } => write!(
                f,
                "paused: {role} model '{requested}' could not be resolved ({detail})"
            ),
            Self::QuotaExhausted {
                role,
                provider_id,
                detail,
                resets_at,
            } => {
                if let Some(at) = resets_at {
                    write!(
                        f,
                        "paused: quota exhausted for {role} on '{provider_id}' ({detail}; resets at {at}); refusing paid fallback"
                    )
                } else {
                    write!(
                        f,
                        "paused: quota exhausted for {role} on '{provider_id}' ({detail}); refusing paid fallback"
                    )
                }
            }
        }
    }
}

/// Resolve effective preset and limits; explicit user overrides always win.
pub fn resolve_limits(
    user_config: &SwarmUserConfig,
    overrides: &SwarmRunOverrides,
) -> anyhow::Result<(SwarmPreset, PresetLimits)> {
    let preset = overrides.preset.unwrap_or(user_config.default_preset);
    let base = user_config.limits_for(preset);
    let limits = PresetLimits {
        max_agents: overrides.max_agents.unwrap_or(base.max_agents),
        max_rounds: overrides.max_rounds.unwrap_or(base.max_rounds),
        token_budget: overrides.token_budget.unwrap_or(base.token_budget),
    }
    .validate()?;
    Ok((preset, limits))
}

/// Resolve provider and model per role against OMS's configured provider
/// profiles, without mutating the main session's active model or provider.
///
/// Returns `Err(PauseReason)` when a configured provider is missing or cross-
/// provider context sharing has not been explicitly authorized.
pub fn resolve_role_assignments(
    session_model: &str,
    session_effort: Option<&str>,
    user_config: &SwarmUserConfig,
    overrides: &SwarmRunOverrides,
) -> Result<ResolvedAssignments, PauseReason> {
    if let Err(err) = providers::check() {
        return Err(PauseReason::MissingProvider {
            role: SwarmRole::Coordinator,
            requested: session_model.to_owned(),
            detail: format!("{err:#}"),
        });
    }
    let available = providers::configured();
    resolve_role_assignments_with_providers(
        available,
        providers::active(),
        session_model,
        session_effort,
        user_config,
        overrides,
    )
}

/// Pure resolver parameterized by provider list for deterministic testing.
pub fn resolve_role_assignments_with_providers(
    available: &[Provider],
    default_provider: &Provider,
    session_model: &str,
    session_effort: Option<&str>,
    user_config: &SwarmUserConfig,
    overrides: &SwarmRunOverrides,
) -> Result<ResolvedAssignments, PauseReason> {
    let (session_provider, session_slug) =
        resolve_model_in_list(available, default_provider, session_model).map_err(|detail| {
            PauseReason::MissingProvider {
                role: SwarmRole::Coordinator,
                requested: session_model.to_owned(),
                detail,
            }
        })?;

    let mut roles = BTreeMap::new();
    for role in SwarmRole::ALL {
        let explicit = overrides
            .role_models
            .get(role)
            .or_else(|| user_config.roles.get(role));
        let (provider, slug, inherited) = if let Some(requested) = explicit {
            let (p, s) = resolve_model_in_list(available, session_provider, requested).map_err(
                |detail| PauseReason::MissingProvider {
                    role,
                    requested: requested.to_owned(),
                    detail,
                },
            )?;
            (p, s, false)
        } else {
            (session_provider, session_slug.clone(), true)
        };

        let cross_provider = provider.id != session_provider.id;
        if cross_provider {
            let allowed = overrides.allow_cross_provider_context
                || user_config.allow_cross_provider_context
                || user_config.allowed_providers.contains(&provider.id);
            if !allowed {
                return Err(PauseReason::CrossProviderNotConfigured {
                    role,
                    session_provider_id: session_provider.id.clone(),
                    target_provider_id: provider.id.clone(),
                    detail: format!(
                        "explicitly enable [runtime.swarm] allow_cross_provider_context = true, add '{}' to allowed_providers, or pass --allow-cross-provider",
                        provider.id
                    ),
                });
            }
        }

        let reference = if available.len() > 1 || slug.contains('/') {
            format!("{}/{slug}", provider.id)
        } else {
            slug.clone()
        };
        let effort = if inherited {
            session_effort.map(str::to_owned)
        } else {
            None
        };

        roles.insert(
            role,
            RoleAssignment {
                role,
                provider_id: provider.id.clone(),
                model_slug: slug,
                reference,
                effort,
                inherited_from_session: inherited,
                cross_provider,
            },
        );
    }

    Ok(ResolvedAssignments {
        session_provider_id: session_provider.id.clone(),
        session_model: session_model.to_owned(),
        roles,
    })
}

fn resolve_model_in_list<'a>(
    available: &'a [Provider],
    default_provider: &'a Provider,
    reference: &str,
) -> Result<(&'a Provider, String), String> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err("empty model reference".to_owned());
    }
    if let Some((prefix, slug)) = trimmed.split_once('/') {
        if let Some(provider) = available.iter().find(|p| p.id == prefix) {
            if slug.trim().is_empty() {
                return Err(format!("missing model name after '{prefix}/'"));
            }
            return Ok((provider, slug.trim().to_owned()));
        }
        // Even in single-provider setups, never silently route a built-in
        // provider prefix (such as openrouter/ or chatgpt/) to an unrelated
        // default provider.
        let is_known_builtin_prefix =
            prefix == "chatgpt" || providers::Preset::named(prefix).is_some();
        if available.len() > 1 || is_known_builtin_prefix {
            return Err(format!(
                "provider '{prefix}' is not configured in OMS profiles"
            ));
        }
    }
    Ok((default_provider, trimmed.to_owned()))
}

/// Build an isolated `LlmClient` for a single role using ONLY that provider's
/// own credentials.
///
/// Never copies credentials across providers and never falls back to another
/// provider if credentials are missing.
pub fn build_isolated_role_client(
    assignment: &RoleAssignment,
    frontend: &str,
    version: &str,
    web_search: bool,
) -> Result<LlmClient, PauseReason> {
    let provider = providers::configured()
        .iter()
        .find(|p| p.id == assignment.provider_id)
        .ok_or_else(|| PauseReason::MissingProvider {
            role: assignment.role,
            requested: assignment.reference.clone(),
            detail: format!("provider '{}' is not configured", assignment.provider_id),
        })?;
    build_isolated_role_client_for_provider(provider, assignment, frontend, version, web_search)
}

pub(crate) fn build_isolated_role_client_for_provider(
    provider: &Provider,
    assignment: &RoleAssignment,
    frontend: &str,
    version: &str,
    web_search: bool,
) -> Result<LlmClient, PauseReason> {
    let http = if provider.is_chatgpt() {
        crate::chatgpt::check().map_err(|error| PauseReason::MissingCredentials {
            role: assignment.role,
            provider_id: provider.id.clone(),
            detail: format!("{error:#}"),
        })?;
        crate::client::HttpClient::chatgpt(&assignment.model_slug)
    } else {
        let base_url = provider.resolved_base_url();
        let key = provider.api_key().unwrap_or_default();
        let is_bundled_default_url =
            base_url.trim_end_matches('/') == providers::bundled().base_url.trim_end_matches('/');
        let is_overridden_bundled =
            provider.id == providers::bundled().id && !is_bundled_default_url;
        if let Some(env_name) = provider.required_api_key_env() {
            if key.is_empty() {
                return Err(PauseReason::MissingCredentials {
                    role: assignment.role,
                    provider_id: provider.id.clone(),
                    detail: format!("set {env_name} or sign in with /login"),
                });
            }
        } else if !is_overridden_bundled && key.is_empty() {
            if let Some(env_name) = provider.declared_api_key_env() {
                return Err(PauseReason::MissingCredentials {
                    role: assignment.role,
                    provider_id: provider.id.clone(),
                    detail: format!("set {env_name} for provider '{}'", provider.id),
                });
            }
            if is_bundled_default_url {
                return Err(PauseReason::MissingCredentials {
                    role: assignment.role,
                    provider_id: provider.id.clone(),
                    detail: "set SAKANA_API_KEY or configure a provider endpoint".to_owned(),
                });
            }
        }
        crate::client::HttpClient::new(base_url, key, &assignment.model_slug)
    };

    let product = provider.user_agent_product(frontend);
    let client = LlmClient::Http(http.with_provider(provider))
        .with_client_name(&format!("{product}/{version}"))
        .with_reasoning_effort(assignment.effort.as_deref().unwrap_or_default())
        .with_web_search(web_search)
        .with_retry();
    Ok(client)
}

/// Token and optional known-cost usage for one role or worker.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoleUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub requests: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

impl RoleUsage {
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn add_sample(
        &mut self,
        input: u64,
        output: u64,
        cached_input: u64,
        pricing: Option<ModelPricing>,
    ) {
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.output_tokens = self.output_tokens.saturating_add(output);
        self.cached_input_tokens = self.cached_input_tokens.saturating_add(cached_input);
        self.requests = self.requests.saturating_add(1);
        match (self.estimated_cost_usd, pricing) {
            (Some(prev), Some(rate)) => {
                self.estimated_cost_usd =
                    Some(prev + rate.estimate_usd(input, output, cached_input));
            }
            (None, Some(rate)) if self.requests == 1 => {
                self.estimated_cost_usd = Some(rate.estimate_usd(input, output, cached_input));
            }
            (_, None) => {
                // Once any call has unknown pricing, total cost is unknown.
                self.estimated_cost_usd = None;
            }
            (None, Some(_)) => {}
        }
    }
}

/// Aggregate usage across all roles and the entire swarm run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub by_role: BTreeMap<SwarmRole, RoleUsage>,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_input_tokens: u64,
    pub total_tokens: u64,
    /// `Some(usd)` only when pricing is known for every role that consumed tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

impl UsageSummary {
    pub fn record(
        &mut self,
        role: SwarmRole,
        input: u64,
        output: u64,
        cached_input: u64,
        pricing: Option<ModelPricing>,
    ) {
        self.by_role
            .entry(role)
            .or_default()
            .add_sample(input, output, cached_input, pricing);
        self.total_input_tokens = self.total_input_tokens.saturating_add(input);
        self.total_output_tokens = self.total_output_tokens.saturating_add(output);
        self.total_cached_input_tokens =
            self.total_cached_input_tokens.saturating_add(cached_input);
        self.total_tokens = self
            .total_input_tokens
            .saturating_add(self.total_output_tokens);
        self.recompute_total_cost();
    }

    fn recompute_total_cost(&mut self) {
        let mut any_usage = false;
        let mut total = 0.0f64;
        for usage in self.by_role.values() {
            if usage.total_tokens() == 0 && usage.requests == 0 {
                continue;
            }
            any_usage = true;
            let Some(cost) = usage.estimated_cost_usd else {
                self.estimated_cost_usd = None;
                return;
            };
            total += cost;
        }
        self.estimated_cost_usd = any_usage.then_some(total);
    }
}

/// Parse `/swarm ...` invocation arguments into a structured command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwarmSlashAction {
    Run {
        prompt: String,
        overrides: SwarmRunOverrides,
    },
    Status,
    Board,
    Stop,
    PresetShow,
    PresetSelect {
        preset: SwarmPreset,
    },
    PresetEdit {
        preset: SwarmPreset,
        max_agents: Option<usize>,
        max_rounds: Option<u32>,
        token_budget: Option<u64>,
    },
    RoleShow,
    RoleSet {
        role: SwarmRole,
        model: Option<String>,
    },
}

/// Parse `/swarm <args>` text from the TUI composer.
pub fn parse_swarm_slash_args(raw: &str) -> anyhow::Result<SwarmSlashAction> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "status" {
        return Ok(SwarmSlashAction::Status);
    }
    if trimmed == "board" {
        return Ok(SwarmSlashAction::Board);
    }
    if trimmed == "stop" {
        return Ok(SwarmSlashAction::Stop);
    }
    let tokens = shell_split(trimmed)?;
    let Some(first) = tokens.first().map(String::as_str) else {
        return Ok(SwarmSlashAction::Status);
    };
    match first {
        "status" if tokens.len() == 1 => Ok(SwarmSlashAction::Status),
        "board" if tokens.len() == 1 => Ok(SwarmSlashAction::Board),
        "stop" if tokens.len() == 1 => Ok(SwarmSlashAction::Stop),
        "preset" | "presets" if is_preset_subcommand(&tokens[1..]) => {
            parse_preset_subcommand(&tokens[1..])
        }
        "role" | "roles" if is_role_subcommand(&tokens[1..]) => parse_role_subcommand(&tokens[1..]),
        _ => parse_run_tokens(&tokens),
    }
}

fn is_preset_subcommand(args: &[String]) -> bool {
    match args {
        [] => true,
        [first, ..] => first.parse::<SwarmPreset>().is_ok(),
    }
}

fn is_role_subcommand(args: &[String]) -> bool {
    match args {
        [] => true,
        [first] | [first, _] => first.parse::<SwarmRole>().is_ok(),
        _ => false,
    }
}

fn parse_preset_subcommand(args: &[String]) -> anyhow::Result<SwarmSlashAction> {
    let Some(preset_token) = args.first() else {
        return Ok(SwarmSlashAction::PresetShow);
    };
    let preset: SwarmPreset = preset_token.parse()?;
    if args.len() == 1 {
        return Ok(SwarmSlashAction::PresetSelect { preset });
    }
    let mut max_agents = None;
    let mut max_rounds = None;
    let mut token_budget = None;
    let mut idx = 1;
    while idx < args.len() {
        let flag = args[idx].as_str();
        let next = args
            .get(idx + 1)
            .with_context(|| format!("missing value for {flag}"))?;
        match flag {
            "--agents" => max_agents = Some(next.parse().context("invalid --agents")?),
            "--rounds" => max_rounds = Some(next.parse().context("invalid --rounds")?),
            "--budget" => token_budget = Some(next.parse().context("invalid --budget")?),
            other => anyhow::bail!("unknown option '{other}' for /swarm preset"),
        }
        idx += 2;
    }
    Ok(SwarmSlashAction::PresetEdit {
        preset,
        max_agents,
        max_rounds,
        token_budget,
    })
}

fn parse_role_subcommand(args: &[String]) -> anyhow::Result<SwarmSlashAction> {
    let Some(role_token) = args.first() else {
        return Ok(SwarmSlashAction::RoleShow);
    };
    let role: SwarmRole = role_token.parse()?;
    let model = args.get(1).map(String::as_str);
    let value = match model {
        None | Some("reset" | "default" | "inherit") => None,
        Some(spec) => Some(spec.to_owned()),
    };
    Ok(SwarmSlashAction::RoleSet { role, model: value })
}

fn parse_run_tokens(tokens: &[String]) -> anyhow::Result<SwarmSlashAction> {
    let mut overrides = SwarmRunOverrides::default();
    let mut prompt_parts = Vec::new();
    let mut idx = 0;
    while idx < tokens.len() {
        let token = tokens[idx].as_str();
        // Once prompt text begins, preserve all remaining tokens (including `--flags`) verbatim.
        if !prompt_parts.is_empty() {
            prompt_parts.push(token.to_owned());
            idx += 1;
            continue;
        }
        match token {
            "--preset" => {
                let value = tokens.get(idx + 1).context("missing value for --preset")?;
                overrides.preset = Some(value.parse()?);
                idx += 2;
            }
            "--agents" => {
                let value = tokens.get(idx + 1).context("missing value for --agents")?;
                overrides.max_agents = Some(value.parse().context("invalid --agents")?);
                idx += 2;
            }
            "--rounds" => {
                let value = tokens.get(idx + 1).context("missing value for --rounds")?;
                overrides.max_rounds = Some(value.parse().context("invalid --rounds")?);
                idx += 2;
            }
            "--budget" => {
                let value = tokens.get(idx + 1).context("missing value for --budget")?;
                overrides.token_budget = Some(value.parse().context("invalid --budget")?);
                idx += 2;
            }
            "--coordinator-model" => {
                let value = tokens
                    .get(idx + 1)
                    .context("missing value for --coordinator-model")?;
                overrides
                    .role_models
                    .set(SwarmRole::Coordinator, Some(value.clone()));
                idx += 2;
            }
            "--worker-model" => {
                let value = tokens
                    .get(idx + 1)
                    .context("missing value for --worker-model")?;
                overrides
                    .role_models
                    .set(SwarmRole::Worker, Some(value.clone()));
                idx += 2;
            }
            "--reviewer-model" => {
                let value = tokens
                    .get(idx + 1)
                    .context("missing value for --reviewer-model")?;
                overrides
                    .role_models
                    .set(SwarmRole::Reviewer, Some(value.clone()));
                idx += 2;
            }
            "--verifier-model" => {
                let value = tokens
                    .get(idx + 1)
                    .context("missing value for --verifier-model")?;
                overrides
                    .role_models
                    .set(SwarmRole::Verifier, Some(value.clone()));
                idx += 2;
            }
            "--allow-cross-provider" => {
                overrides.allow_cross_provider_context = true;
                idx += 1;
            }
            "--" => {
                prompt_parts.extend(tokens[idx + 1..].iter().cloned());
                break;
            }
            other if other.starts_with("--") => {
                anyhow::bail!("unknown /swarm flag '{other}'");
            }
            text => {
                prompt_parts.push(text.to_owned());
                idx += 1;
            }
        }
    }
    let prompt = prompt_parts.join(" ").trim().to_owned();
    anyhow::ensure!(
        !prompt.is_empty(),
        "usage: /swarm [--preset eco|balanced|deep] [--agents N] [--rounds N] [--budget N] <task>"
    );
    Ok(SwarmSlashAction::Run { prompt, overrides })
}

fn shell_split(input: &str) -> anyhow::Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) if ch == '\\' => {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    anyhow::ensure!(quote.is_none(), "unterminated quote in /swarm command");
    if !current.is_empty() {
        tokens.push(current);
    }
    Ok(tokens)
}
