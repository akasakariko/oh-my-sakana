//! Swarm configuration: cost presets, per-role provider/model routing,
//! credential isolation, cross-provider opt-in, and usage/cost accounting.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Read as _};
use std::path::Path;
use std::str::FromStr;

use anyhow::Context;
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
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
                token_budget: 100_000,
            },
            Self::Deep => PresetLimits {
                max_agents: 5,
                max_rounds: 5,
                token_budget: 128_000,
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
            "swarm --budget must be at least 1 token; for counted OpenAI project runs use --budget 16..128000 (inclusive)"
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

pub(super) fn known_usd(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then_some(value)
}

impl ModelPricing {
    pub(super) fn valid_rates(&self) -> bool {
        known_usd(self.input_usd_per_million).is_some()
            && known_usd(self.output_usd_per_million).is_some()
            && self
                .cached_input_usd_per_million
                .is_none_or(|v| known_usd(v).is_some())
    }

    /// A configured estimate, never authoritative billing. Missing or invalid
    /// rates and unrepresentable results are unknown, not zero or infinity.
    #[must_use]
    pub fn estimate_usd(&self, input: u64, output: u64, cached_input: u64) -> Option<f64> {
        if !self.valid_rates() {
            return None;
        }
        let cached = cached_input.min(input);
        let uncached = input - cached;
        let cached_rate = self
            .cached_input_usd_per_million
            .unwrap_or(self.input_usd_per_million);
        let million = 1_000_000.0;
        let input_cost = (cached as f64 / million).mul_add(
            cached_rate,
            (uncached as f64 / million) * self.input_usd_per_million,
        );
        known_usd((output as f64 / million).mul_add(self.output_usd_per_million, input_cost))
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
    /// Legacy broad setting retained for config round-tripping. It does not
    /// authorize context sharing; use the per-destination `allowed_providers`.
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

    /// Save only one role in the existing TOML document, preserving unknown
    /// keys and refusing a malformed/incompatible section. A reset on a
    /// missing file is a no-op. This does not migrate the rest of the config.
    pub fn update_role(
        path: &Path,
        role: SwarmRole,
        model: Option<&str>,
    ) -> Result<(), ConfigError> {
        let model = model.map(str::trim).filter(|value| !value.is_empty());
        update_swarm_file(path, |original| {
            edit_role_config(original, role, model).map(|updated| ((), updated))
        })
    }

    /// Persist the default-preset key without rewriting roles or preset entries.
    pub fn select_default_preset(path: &Path, preset: SwarmPreset) -> Result<(), ConfigError> {
        update_swarm_file(path, |original| {
            edit_swarm_document(original, |swarm, _| {
                let key = "default_preset";
                let changed =
                    swarm.get(key).and_then(toml_edit::Item::as_str) != Some(preset.as_str());
                if changed {
                    replace_swarm_value(swarm, key, toml_edit::Value::from(preset.as_str()));
                }
                Ok(((), changed))
            })
        })
    }

    /// Persist only explicitly edited fields of an existing preset. The first
    /// edit materializes its three required fields using effective defaults.
    pub fn update_preset_limits(
        path: &Path,
        preset: SwarmPreset,
        max_agents: Option<usize>,
        max_rounds: Option<u32>,
        token_budget: Option<u64>,
    ) -> Result<PresetLimits, ConfigError> {
        update_swarm_file(path, |original| {
            edit_swarm_document(original, |swarm, config| {
                let current = config.limits_for(preset);
                let updated = PresetLimits {
                    max_agents: max_agents.unwrap_or(current.max_agents),
                    max_rounds: max_rounds.unwrap_or(current.max_rounds),
                    token_budget: token_budget.unwrap_or(current.token_budget),
                }
                .validate()
                .map_err(|error| ConfigError::Parse(error.to_string()))?;
                if max_agents.is_none() && max_rounds.is_none() && token_budget.is_none() {
                    return Ok((updated, false));
                }
                let presets = role_config_table(swarm, "presets", "[runtime.swarm.presets]")?;
                let limits = role_config_table(presets, preset.as_str(), "selected swarm preset")?;
                let initialize = !config.presets.contains_key(&preset);
                let mut changed = false;
                let too_large = |_| {
                    ConfigError::Parse("swarm preset value exceeds TOML integer limits".to_owned())
                };
                for (key, value, selected) in [
                    (
                        "max_agents",
                        i64::try_from(updated.max_agents).map_err(too_large)?,
                        max_agents.is_some(),
                    ),
                    (
                        "max_rounds",
                        i64::from(updated.max_rounds),
                        max_rounds.is_some(),
                    ),
                    (
                        "token_budget",
                        i64::try_from(updated.token_budget).map_err(too_large)?,
                        token_budget.is_some(),
                    ),
                ] {
                    if (initialize || selected)
                        && limits.get(key).and_then(toml_edit::Item::as_integer) != Some(value)
                    {
                        replace_swarm_value(limits, key, toml_edit::Value::from(value));
                        changed = true;
                    }
                }
                Ok((updated, changed))
            })
        })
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

fn update_swarm_file<R>(
    path: &Path,
    edit: impl FnOnce(&str) -> Result<(R, Option<String>), ConfigError>,
) -> Result<R, ConfigError> {
    let leaf = path
        .file_name()
        .map(Path::new)
        .ok_or_else(|| ConfigError::Io("config path has no file name".to_owned()))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let open = || Dir::open_ambient_dir(parent, cap_std::ambient_authority());
    let dir = match open() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        result => Some(result.map_err(role_config_io)?),
    };
    let original = match &dir {
        Some(dir) => read_role_config(dir, leaf, RoleConfigAccess::Read)?,
        None => None,
    };
    let (result, updated) = edit(original.as_deref().unwrap_or_default())?;
    if let Some(updated) = updated {
        let dir = if let Some(dir) = dir {
            dir
        } else {
            std::fs::create_dir_all(parent).map_err(role_config_io)?;
            open().map_err(role_config_io)?
        };
        commit_role_config(&dir, leaf, original.as_deref(), &updated)?;
    }
    Ok(result)
}

fn role_config_io(error: io::Error) -> ConfigError {
    ConfigError::Io(error.to_string())
}

#[derive(Clone, Copy)]
enum RoleConfigAccess {
    Read,
    ValidateWrite,
}

fn read_role_config(
    dir: &Dir,
    leaf: &Path,
    access: RoleConfigAccess,
) -> Result<Option<String>, ConfigError> {
    let validate_write = matches!(access, RoleConfigAccess::ValidateWrite);
    let check = |meta: cap_std::fs::Metadata| {
        if !meta.is_file() {
            return Err(ConfigError::Io(
                "config must be a regular file, not a link or device".to_owned(),
            ));
        }
        // Opening with write access is also necessary: a permission bit
        // alone does not prove the current process may write this file.
        // Refuse an explicitly read-only target even in a privileged process.
        if validate_write && meta.permissions().readonly() {
            return Err(ConfigError::Io(
                "config file is read-only; no changes saved".to_owned(),
            ));
        }
        Ok(())
    };
    match dir.symlink_metadata(leaf) {
        Ok(meta) => check(meta)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(role_config_io(error)),
    }
    let mut options = OpenOptions::new();
    // No create or truncate. The authority check opens the existing leaf
    // with write access but only reads, then closes before staged replacement.
    options
        .read(true)
        .write(validate_write)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    let mut file = dir.open_with(leaf, &options).map_err(role_config_io)?;
    check(file.metadata().map_err(role_config_io)?)?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(role_config_io)?;
    Ok(Some(text))
}

fn edit_role_config(
    original: &str,
    role: SwarmRole,
    model: Option<&str>,
) -> Result<Option<String>, ConfigError> {
    edit_swarm_document(original, |swarm, _| {
        let roles = role_config_table(swarm, "roles", "[runtime.swarm.roles]")?;
        let key = role.as_str();
        if roles.get(key).and_then(toml_edit::Item::as_str) == model {
            return Ok(((), false));
        }
        if let Some(model) = model {
            replace_swarm_value(roles, key, toml_edit::Value::from(model));
        } else {
            roles.remove(key);
        }
        Ok(((), true))
    })
    .map(|((), updated)| updated)
}

fn edit_swarm_document<R>(
    original: &str,
    edit: impl FnOnce(&mut dyn toml_edit::TableLike, &SwarmUserConfig) -> Result<(R, bool), ConfigError>,
) -> Result<(R, Option<String>), ConfigError> {
    const UTF8_BOM: &str = "\u{feff}";
    let (encoding_prefix, document) = match original.strip_prefix(UTF8_BOM) {
        Some(rest) if rest.starts_with(UTF8_BOM) => {
            return Err(ConfigError::Parse(
                "duplicate UTF-8 BOM in config; no changes saved".to_owned(),
            ));
        }
        Some(rest) => (UTF8_BOM, rest),
        None => ("", original),
    };
    // Validate known data with the same typed section decoder as the readers.
    // Do not include raw parser diagnostics, which could quote private values.
    let config = crate::project_config::runtime_section_from_toml::<SwarmUserConfig>(
        document,
        SWARM_CONFIG_SECTION,
    )?
    .unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = document
        .parse()
        .map_err(|_| ConfigError::Parse("invalid TOML; no changes saved".to_owned()))?;
    let runtime = role_config_table(doc.as_table_mut(), "runtime", "[runtime]")?;
    let swarm = role_config_table(runtime, SWARM_CONFIG_SECTION, "[runtime.swarm]")?;
    let (result, changed) = edit(swarm, &config)?;
    let updated = if changed {
        // The formatter omits a UTF-8 signature. Preserve the one present in
        // the original document, independently of newline normalization.
        let body = role_config_line_endings(document, doc.to_string())?;
        Some(format!("{encoding_prefix}{body}"))
    } else {
        None
    };
    Ok((result, updated))
}

fn replace_swarm_value(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    mut value: toml_edit::Value,
) {
    if let Some(slot) = table.get_mut(key) {
        if let Some(old) = slot.as_value() {
            *value.decor_mut() = old.decor().clone();
        }
        *slot = toml_edit::Item::Value(value);
    } else {
        table.insert(key, toml_edit::Item::Value(value));
    }
}

fn role_config_line_endings(original: &str, mut updated: String) -> Result<String, ConfigError> {
    let lf = original.bytes().filter(|&byte| byte == b'\n').count();
    let crlf = original.match_indices("\r\n").count();
    if crlf != 0 {
        if crlf != lf {
            return Err(ConfigError::Parse(
                "mixed line endings in config; no changes saved".to_owned(),
            ));
        }
        // The TOML printer may emit a mix of original decoration and generated
        // LF. Normalize only when the original convention was uniformly CRLF.
        updated = updated.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    if !original.is_empty() && !original.ends_with('\n') {
        if updated.ends_with("\r\n") {
            updated.truncate(updated.len() - 2);
        } else if updated.ends_with('\n') {
            updated.pop();
        }
    }
    Ok(updated)
}

fn role_config_table<'a>(
    parent: &'a mut dyn toml_edit::TableLike,
    key: &str,
    section: &str,
) -> Result<&'a mut dyn toml_edit::TableLike, ConfigError> {
    if !parent.contains_key(key) {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        parent.insert(key, toml_edit::Item::Table(table));
    }
    parent
        .get_mut(key)
        .and_then(toml_edit::Item::as_table_like_mut)
        .ok_or_else(|| ConfigError::Parse(format!("{section} must be a table; no changes saved")))
}

fn commit_role_config(
    dir: &Dir,
    leaf: &Path,
    original: Option<&str>,
    updated: &str,
) -> Result<(), ConfigError> {
    // Recheck observed bytes and existing file-write authority before staging.
    // A writable directory alone is not authority to replace a protected file.
    // Legacy writers do not share a global config lock; this is not a CAS.
    if read_role_config(dir, leaf, RoleConfigAccess::ValidateWrite)?.as_deref() != original {
        return Err(ConfigError::Io(
            "config changed while editing; retry the swarm config command".to_owned(),
        ));
    }
    crate::pathutils::write_atomic_in_dir(dir, leaf, updated.as_bytes()).map_err(role_config_io)
}

/// Per-run explicit overrides passed via CLI flags or `/swarm` arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmRunOverrides {
    pub preset: Option<SwarmPreset>,
    pub max_agents: Option<usize>,
    pub max_rounds: Option<u32>,
    pub token_budget: Option<u64>,
    pub role_models: RoleModelsConfig,
    /// Legacy per-run intent flag. Never grants access to project context;
    /// the destination must be authorized in local `allowed_providers`.
    pub allow_cross_provider_context: bool,
}

/// Describes what an assignment can actually run. Model-backed is the
/// legacy default on the wire, so its existing JSON shape is unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleExecutionKind {
    #[default]
    Model,
    LocalChecks,
    Unresolved,
}

impl RoleExecutionKind {
    pub(crate) const fn is_model(&self) -> bool {
        matches!(self, Self::Model)
    }
}

/// Resolved provider and model assignment for a single swarm role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleAssignment {
    pub role: SwarmRole,
    #[serde(default, skip_serializing_if = "RoleExecutionKind::is_model")]
    pub execution_kind: RoleExecutionKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model_slug: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub inherited_from_session: bool,
    pub cross_provider: bool,
}

impl RoleAssignment {
    #[must_use]
    pub fn local_checks() -> Self {
        Self::without_model(SwarmRole::Verifier, RoleExecutionKind::LocalChecks)
    }

    pub(crate) fn unresolved(role: SwarmRole) -> Self {
        Self::without_model(role, RoleExecutionKind::Unresolved)
    }

    fn without_model(role: SwarmRole, execution_kind: RoleExecutionKind) -> Self {
        Self {
            role,
            execution_kind,
            provider_id: String::new(),
            model_slug: String::new(),
            reference: String::new(),
            effort: None,
            inherited_from_session: false,
            cross_provider: false,
        }
    }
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
                let assignment = self.get(*role);
                match assignment.execution_kind {
                    RoleExecutionKind::LocalChecks => format!("{role}=local checks (no model)"),
                    RoleExecutionKind::Unresolved => format!("{role}=unresolved"),
                    RoleExecutionKind::Model => format!(
                        "{role}={}/{}",
                        assignment.provider_id, assignment.model_slug,
                    ),
                }
            })
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Reason a role cannot run without pausing (never silently fall back).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PauseReason {
    VerifierModelUnavailable,
    /// Official counted carrier denied access or rate/quota. The HTTP
    /// status does not prove a monetary balance, reset time or entitlement.
    ProviderRefused {
        role: SwarmRole,
        provider_id: String,
        http_status: u16,
    },
    ProviderBudgetUnenrolled {
        role: SwarmRole,
        provider_id: String,
    },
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
            Self::ProviderRefused { role, provider_id, http_status } => {
                let cause = if *http_status == 429 { "rate or quota limit" } else { "account/model access refused" };
                write!(f, "paused: {role} on '{provider_id}': {cause} (HTTP {http_status}); no automatic retry or fallback")
            }
            Self::VerifierModelUnavailable => f.write_str(
                "paused: verifier runs local checks only; verifier model overrides are not supported",
            ),
            Self::ProviderBudgetUnenrolled { role, provider_id } => write!(
                f,
                "paused: {role} on '{provider_id}' requires separate host billing/disclosure enrollment; refusing an unmetered client"
            ),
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
    let ids: Vec<&str> = available
        .iter()
        .map(|provider| provider.id.as_str())
        .collect();
    resolve_roles_by_id(
        &ids,
        &default_provider.id,
        session_model,
        session_effort,
        user_config,
        overrides,
    )
}

/// Routing metadata only. The detached headless host can list its finite
/// registered secondary recipient without creating a general-purpose
/// Provider, looking up another account or activating an ordinary client.
pub(super) fn resolve_roles_by_id(
    available: &[&str],
    default_provider: &str,
    session_model: &str,
    session_effort: Option<&str>,
    user_config: &SwarmUserConfig,
    overrides: &SwarmRunOverrides,
) -> Result<ResolvedAssignments, PauseReason> {
    let (session_provider, session_slug) =
        resolve_model_in_list(available, default_provider, session_model, false).map_err(
            |detail| PauseReason::MissingProvider {
                role: SwarmRole::Coordinator,
                requested: session_model.to_owned(),
                detail,
            },
        )?;

    let mut roles = BTreeMap::new();
    for role in SwarmRole::ALL {
        let explicit = overrides
            .role_models
            .get(role)
            .or_else(|| user_config.roles.get(role));
        if role == SwarmRole::Verifier {
            if explicit.is_some() {
                return Err(PauseReason::VerifierModelUnavailable);
            }
            roles.insert(role, RoleAssignment::local_checks());
            continue;
        }
        let (provider, slug, inherited) = if let Some(requested) = explicit {
            let (p, s) = resolve_model_in_list(available, session_provider, requested, true)
                .map_err(|detail| PauseReason::MissingProvider {
                    role,
                    requested: requested.to_owned(),
                    detail,
                })?;
            (p, s, false)
        } else {
            (session_provider, session_slug.clone(), true)
        };

        let cross_provider = provider != session_provider;
        if cross_provider && !user_config.allowed_providers.contains(provider) {
            return Err(PauseReason::CrossProviderNotConfigured {
                    role,
                    session_provider_id: session_provider.to_owned(),
                    target_provider_id: provider.to_owned(),
                    detail: format!(
                        "add '{}' to [runtime.swarm] allowed_providers in OMS local config; --allow-cross-provider and the legacy broad setting do not grant access",
                        provider
                    ),
                });
        }

        let reference = if available.len() > 1 || slug.contains('/') {
            format!("{provider}/{slug}")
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
                execution_kind: RoleExecutionKind::Model,
                provider_id: provider.to_owned(),
                model_slug: slug,
                reference,
                effort,
                inherited_from_session: inherited,
                cross_provider,
            },
        );
    }

    Ok(ResolvedAssignments {
        session_provider_id: session_provider.to_owned(),
        session_model: session_model.to_owned(),
        roles,
    })
}

fn resolve_model_in_list<'a>(
    available: &[&'a str],
    default_provider: &'a str,
    reference: &str,
    explicit_role: bool,
) -> Result<(&'a str, String), String> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err("empty model reference".to_owned());
    }
    if let Some((prefix, slug)) = trimmed.split_once('/') {
        if let Some(provider) = available.iter().copied().find(|id| *id == prefix) {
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
        // Explicit role overrides use a qualified provider prefix when
        // they contain a slash. Do not silently reinterpret an unknown
        // provider as a model slug. A provider-native slash-containing
        // model can always be addressed as provider/full/model/slug.
        if explicit_role || available.len() > 1 || is_known_builtin_prefix {
            return Err(format!(
                "provider '{prefix}' is not configured in OMS profiles"
            ));
        }
    }
    Ok((default_provider, trimmed.to_owned()))
}

/// Legacy public entry point, intentionally unavailable for swarm roles.
///
/// Ordinary OMS clients have no per-attempt budget permit and may retry.
/// The dedicated counted transport must own resolution, approval, and sends;
/// do not read settings/credentials or construct an ordinary client here.
pub fn build_isolated_role_client(
    assignment: &RoleAssignment,
    _frontend: &str,
    _version: &str,
    _web_search: bool,
) -> Result<LlmClient, PauseReason> {
    if assignment.role == SwarmRole::Verifier {
        return Err(PauseReason::VerifierModelUnavailable);
    }
    Err(PauseReason::ProviderBudgetUnenrolled {
        role: assignment.role,
        provider_id: assignment.provider_id.clone(),
    })
}

/// Token and optional known-cost usage for one role or worker.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoleUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Confirmed cache hits only. Do not interpret as complete when the counter below is non-zero.
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub incomplete_cache_pricing_calls: u32,
    pub requests: u32,
    #[serde(default)]
    pub unconfirmed_submitted: u32,
    #[serde(default)]
    pub unconfirmed_reserved: u32,
    #[serde(default)]
    pub held_unconfirmed_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

impl RoleUsage {
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn add_unconfirmed(&mut self, charge: crate::swarm::ProviderUnconfirmedUsage) {
        if charge.generation_submitted {
            self.unconfirmed_submitted = self.unconfirmed_submitted.saturating_add(1);
        } else {
            self.unconfirmed_reserved = self.unconfirmed_reserved.saturating_add(1);
        }
        self.held_unconfirmed_tokens = self
            .held_unconfirmed_tokens
            .saturating_add(charge.reserved_tokens);
        // Conservative held tokens are not confirmed spending or pricing.
        self.estimated_cost_usd = None;
    }

    pub(crate) fn add_call(&mut self, call: super::CallUsage, pricing: Option<ModelPricing>) {
        if call.cache_pricing_incomplete {
            self.incomplete_cache_pricing_calls =
                self.incomplete_cache_pricing_calls.saturating_add(1);
        }
        self.add_sample(
            call.input_tokens,
            call.output_tokens,
            call.cached_input_tokens,
            pricing.filter(|_| !call.cache_pricing_incomplete),
        );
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
        if self.held_unconfirmed_tokens > 0 {
            self.estimated_cost_usd = None;
            return;
        }
        let sample = pricing.and_then(|rate| rate.estimate_usd(input, output, cached_input));
        self.estimated_cost_usd = match (self.estimated_cost_usd, sample) {
            (Some(prev), Some(cost)) => known_usd(prev).and_then(|prior| known_usd(prior + cost)),
            (None, Some(cost)) if self.requests == 1 => Some(cost),
            // A later known rate must not retroactively price an unknown call.
            _ => None,
        };
    }
}

/// Aggregate usage across all roles and the entire swarm run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub by_role: BTreeMap<SwarmRole, RoleUsage>,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_input_tokens: u64,
    #[serde(default)]
    pub incomplete_cache_pricing_calls: u32,
    pub total_tokens: u64,
    #[serde(default)]
    pub unconfirmed_submitted: u32,
    #[serde(default)]
    pub unconfirmed_reserved: u32,
    #[serde(default)]
    pub held_unconfirmed_tokens: u64,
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
        self.record_call(
            role,
            super::CallUsage {
                input_tokens: input,
                output_tokens: output,
                cached_input_tokens: cached_input,
                cache_pricing_incomplete: false,
            },
            pricing,
        );
    }

    pub(crate) fn record_call(
        &mut self,
        role: SwarmRole,
        call: super::CallUsage,
        pricing: Option<ModelPricing>,
    ) {
        let super::CallUsage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: cached_input,
            cache_pricing_incomplete,
        } = call;
        if cache_pricing_incomplete {
            self.incomplete_cache_pricing_calls =
                self.incomplete_cache_pricing_calls.saturating_add(1);
        }
        self.by_role
            .entry(role)
            .or_default()
            .add_call(call, pricing);
        self.total_input_tokens = self.total_input_tokens.saturating_add(input);
        self.total_output_tokens = self.total_output_tokens.saturating_add(output);
        self.total_cached_input_tokens =
            self.total_cached_input_tokens.saturating_add(cached_input);
        self.total_tokens = self
            .total_input_tokens
            .saturating_add(self.total_output_tokens);
        self.recompute_total_cost();
    }

    pub fn record_unconfirmed(
        &mut self,
        role: SwarmRole,
        charge: crate::swarm::ProviderUnconfirmedUsage,
    ) {
        self.by_role
            .entry(role)
            .or_default()
            .add_unconfirmed(charge);
        if charge.generation_submitted {
            self.unconfirmed_submitted = self.unconfirmed_submitted.saturating_add(1);
        } else {
            self.unconfirmed_reserved = self.unconfirmed_reserved.saturating_add(1);
        }
        self.held_unconfirmed_tokens = self
            .held_unconfirmed_tokens
            .saturating_add(charge.reserved_tokens);
        self.estimated_cost_usd = None;
    }

    fn recompute_total_cost(&mut self) {
        if self.held_unconfirmed_tokens > 0 {
            self.estimated_cost_usd = None;
            return;
        }
        let mut any_usage = false;
        let mut total = 0.0f64;
        for usage in self.by_role.values() {
            if usage.total_tokens() == 0 && usage.requests == 0 {
                continue;
            }
            any_usage = true;
            let Some(cost) = usage.estimated_cost_usd.and_then(known_usd) else {
                self.estimated_cost_usd = None;
                return;
            };
            total += cost;
        }
        self.estimated_cost_usd = any_usage.then_some(total).and_then(known_usd);
    }
}

/// Parse `/swarm ...` invocation arguments into a structured command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwarmSlashAction {
    Run {
        prompt: String,
        overrides: SwarmRunOverrides,
    },
    ProjectRun {
        prompt: String,
        overrides: SwarmRunOverrides,
        selection: super::ProjectSelection,
    },
    Status,
    Board,
    Stop,
    ExportProjectPatch,
    Approve,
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
    if trimmed == "export" {
        return Ok(SwarmSlashAction::ExportProjectPatch);
    }
    if trimmed == "approve" {
        return Ok(SwarmSlashAction::Approve);
    }
    if let Some((command @ ("preset" | "presets" | "role" | "roles"), args)) =
        take_leading_word(raw)
    {
        let is_role = matches!(command, "role" | "roles");
        let Some((first, after)) = take_leading_word(args) else {
            return Ok(if is_role {
                SwarmSlashAction::RoleShow
            } else {
                SwarmSlashAction::PresetShow
            });
        };
        // An unrecognized first word can be prose ("role user's login ...").
        // Read quoted selectors, but never tokenize the rest of a free-form task.
        let (name, args) = if args.starts_with(['\'', '"']) {
            take_control_value(args, command)?
        } else {
            if first.contains(['\'', '"']) {
                // A misplaced delimiter on a known keyword is a control error,
                // not a reason to send the entire command as a task.
                let bare = first.replace(['\'', '"'], "");
                let known = if is_role {
                    bare.parse::<SwarmRole>().is_ok()
                } else {
                    bare.parse::<SwarmPreset>().is_ok()
                };
                anyhow::ensure!(!known, "quote the entire /swarm control argument");
            }
            (first, after)
        };
        if is_role {
            if let Ok(role) = name.parse() {
                if let Some(action) = parse_role_subcommand(role, args)? {
                    return Ok(action);
                }
            }
        } else if let Ok(preset) = name.parse() {
            return parse_preset_subcommand(preset, args);
        }
    }
    parse_run_input(raw)
}

fn parse_preset_subcommand(
    preset: SwarmPreset,
    mut args: &str,
) -> anyhow::Result<SwarmSlashAction> {
    if args.is_empty() {
        return Ok(SwarmSlashAction::PresetSelect { preset });
    }
    let mut max_agents = None;
    let mut max_rounds = None;
    let mut token_budget = None;
    while let Some((flag, after)) = take_leading_word(args) {
        let (value, next) = take_control_value(after, "/swarm preset option")?;
        match flag {
            "--agents" => max_agents = Some(value.parse().context("invalid --agents")?),
            "--rounds" => max_rounds = Some(value.parse().context("invalid --rounds")?),
            "--budget" => token_budget = Some(value.parse().context("invalid --budget")?),
            _ => anyhow::bail!(
                "unknown /swarm preset option; expected --agents, --rounds or --budget"
            ),
        }
        args = next;
    }
    Ok(SwarmSlashAction::PresetEdit {
        preset,
        max_agents,
        max_rounds,
        token_budget,
    })
}

fn parse_role_subcommand(role: SwarmRole, args: &str) -> anyhow::Result<Option<SwarmSlashAction>> {
    let Some((word, after)) = take_leading_word(args) else {
        return Ok(Some(SwarmSlashAction::RoleSet { role, model: None }));
    };
    let quoted_operand = word.contains('"') || word.starts_with('\'') || word.ends_with('\'');
    if !after.is_empty() && !quoted_operand {
        // "role worker handles the user's request" has always been a task.
        return Ok(None);
    }
    let (model, rest) = take_control_value(args, "/swarm role")?;
    anyhow::ensure!(
        rest.is_empty(),
        "expected one model or reset after /swarm role; use -- before a literal task"
    );
    let value = match model {
        "reset" | "default" | "inherit" => None,
        spec => Some(spec.to_owned()),
    };
    Ok(Some(SwarmSlashAction::RoleSet { role, model: value }))
}

fn take_leading_word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    Some(
        s.find(char::is_whitespace)
            .map_or((s, ""), |end| (&s[..end], s[end..].trim_start())),
    )
}

/// Control operands can be bare or enclosed in one matching pair of quotes.
/// No shell escapes or expansion. Keep JSON and the task on their own grammars.
fn take_control_value<'a>(s: &'a str, flag: &str) -> anyhow::Result<(&'a str, &'a str)> {
    let s = s.trim_start();
    if let Some(quote @ ('\'' | '"')) = s.chars().next() {
        let (value, rest) = s[1..]
            .split_once(quote)
            .context("unterminated quote in /swarm control argument")?;
        anyhow::ensure!(
            !value.trim().is_empty() && (rest.is_empty() || rest.starts_with(char::is_whitespace)),
            "expected a nonempty, fully quoted /swarm control argument"
        );
        Ok((value, rest.trim_start()))
    } else {
        let (value, rest) =
            take_leading_word(s).with_context(|| format!("missing value for {flag}"))?;
        anyhow::ensure!(
            !value.contains(['\'', '"']),
            "quote the entire /swarm control argument"
        );
        Ok((value, rest))
    }
}

/// A misplaced native option followed by a manifest must not become an
/// ordinary model prompt. Other task text (including mentioning the flag
/// without supplying a manifest) remains verbatim.
pub(super) fn check_native_prompt(prompt: &str) -> anyhow::Result<()> {
    let mut cursor = prompt;
    while let Some((word, after)) = take_leading_word(cursor) {
        let args = if word == "--check-native" {
            Some(after)
        } else {
            cursor.trim_start().strip_prefix("--check-native=")
        };
        if let Some(args) = args {
            anyhow::ensure!(
                !has_native_manifest(args)?,
                "put --check-native FILE JSON_SPEC before the task; private manifests cannot be model prompts"
            );
        }
        cursor = after;
    }
    Ok(())
}

fn has_native_manifest(args: &str) -> anyhow::Result<bool> {
    let starts_manifest = |text: &str| {
        text.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '\'' | '"'))
            .starts_with('{')
    };
    let args = args.trim_start();
    if starts_manifest(args) {
        return Ok(true); // Private JSON even if the FILE operand was omitted.
    }
    let Some((word, after)) = take_leading_word(args) else {
        return Ok(false); // Mention of the option with no operands.
    };
    // Apply the real control operand grammar when there is quote syntax in
    // the FILE slot. A bare, word-internal apostrophe may simply be prose,
    // but not an excuse to pass an ambiguous braced payload to a model.
    let has_double_quote_syntax = word.contains('"');
    let has_single_quote_syntax = word.starts_with('\'');
    let ambiguous_apostrophe = word.contains('\'') && args.contains('{');
    let rest = if has_double_quote_syntax || has_single_quote_syntax || ambiguous_apostrophe {
        take_control_value(args, "--check-native")?.1
    } else {
        after
    };
    // Reject an ambiguous extra quoted slot or missing boundary before
    // braced data, not just a correctly delimited JSON operand.
    Ok(starts_manifest(rest)
        || word.contains('{')
        || (rest.starts_with(['\'', '"']) && rest.contains('{')))
}

#[derive(Default)]
struct ProjectManifestFlags {
    files: Vec<String>,
    new_files: Vec<String>,
    executable_changes: Vec<String>,
    deletions: Vec<String>,
    checks: Vec<super::BuiltinProjectCheck>,
}
impl ProjectManifestFlags {
    fn consume<'a>(&mut self, token: &str, after: &'a str) -> anyhow::Result<Option<&'a str>> {
        if matches!(
            token,
            "--check-json" | "--check-js" | "--check-oms-login" | "--check-native"
        ) {
            anyhow::ensure!(self.checks.len() < 32, "too many built-in checks");
            let (recipe, next) = match token {
                "--check-oms-login" => (super::BuiltinProjectCheck::oms_login(), after),
                other => {
                    let (path, rest) = take_control_value(after, other)?;
                    if other == "--check-json" {
                        (super::BuiltinProjectCheck::json(path.to_owned())?, rest)
                    } else if other == "--check-native" {
                        super::BuiltinProjectCheck::approved_native_prefix(path.to_owned(), rest)?
                    } else {
                        super::BuiltinProjectCheck::javascript_prefix(path.to_owned(), rest)?
                    }
                }
            };
            self.checks.push(recipe);
            return Ok(Some(next));
        }
        let values = match token {
            "--project-file" => &mut self.files,
            "--project-new" => &mut self.new_files,
            "--project-allow-executable" => &mut self.executable_changes,
            "--project-allow-delete" => &mut self.deletions,
            _ => return Ok(None),
        };
        let (value, next) = take_control_value(after, token)?;
        values.push(value.to_owned());
        Ok(Some(next))
    }
    fn finish(self) -> anyhow::Result<Option<super::ProjectSelection>> {
        if self.files.is_empty()
            && self.new_files.is_empty()
            && self.executable_changes.is_empty()
            && self.deletions.is_empty()
            && self.checks.is_empty()
        {
            Ok(None)
        } else {
            super::ProjectSelection::with_manifest(
                self.files,
                self.new_files,
                self.executable_changes,
                self.deletions,
            )
            .and_then(|selection| selection.with_builtin_checks(self.checks))
            .map(Some)
        }
    }
}

fn parse_run_input(input: &str) -> anyhow::Result<SwarmSlashAction> {
    let mut overrides = SwarmRunOverrides::default();
    let mut project = ProjectManifestFlags::default();
    let mut rest = input.trim_start();
    while let Some((token, after)) = take_leading_word(rest) {
        if let Some(next) = project.consume(token, after)? {
            rest = next;
            continue;
        }
        match token {
            "--preset" => {
                let (value, next) = take_control_value(after, token)?;
                overrides.preset = Some(value.parse().map_err(|_| {
                    anyhow::anyhow!("invalid --preset; expected eco, balanced or deep")
                })?);
                rest = next;
            }
            "--agents" => {
                let (value, next) = take_control_value(after, token)?;
                overrides.max_agents = Some(value.parse().context("invalid --agents")?);
                rest = next;
            }
            "--rounds" => {
                let (value, next) = take_control_value(after, token)?;
                overrides.max_rounds = Some(value.parse().context("invalid --rounds")?);
                rest = next;
            }
            "--budget" => {
                let (value, next) = take_control_value(after, token)?;
                overrides.token_budget = Some(value.parse().context("invalid --budget")?);
                rest = next;
            }
            "--coordinator-model" => {
                let (value, next) = take_control_value(after, token)?;
                overrides
                    .role_models
                    .set(SwarmRole::Coordinator, Some(value.to_owned()));
                rest = next;
            }
            "--worker-model" => {
                let (value, next) = take_control_value(after, token)?;
                overrides
                    .role_models
                    .set(SwarmRole::Worker, Some(value.to_owned()));
                rest = next;
            }
            "--reviewer-model" => {
                let (value, next) = take_control_value(after, token)?;
                overrides
                    .role_models
                    .set(SwarmRole::Reviewer, Some(value.to_owned()));
                rest = next;
            }
            "--verifier-model" => {
                let (value, next) = take_control_value(after, token)?;
                overrides
                    .role_models
                    .set(SwarmRole::Verifier, Some(value.to_owned()));
                rest = next;
            }
            "--allow-cross-provider" => {
                overrides.allow_cross_provider_context = true;
                rest = after;
            }
            "--" => {
                rest = after;
                break;
            }
            other if other.starts_with("--") => {
                anyhow::bail!("unknown /swarm flag; use -- before a literal task");
            }
            _ => {
                // Prompt text starts here; preserve the remainder verbatim so
                // apostrophes, quotes, and embedded flags stay intact.
                break;
            }
        }
    }
    let prompt = rest.to_owned();
    check_native_prompt(&prompt)?;
    anyhow::ensure!(
        !prompt.is_empty(),
        "usage: /swarm [--preset eco|balanced|deep] [--agents N] [--rounds N] [--budget N] <task>"
    );
    match project.finish()? {
        None => Ok(SwarmSlashAction::Run { prompt, overrides }),
        Some(selection) => Ok(SwarmSlashAction::ProjectRun {
            prompt,
            overrides,
            selection,
        }),
    }
}

#[cfg(test)]
mod provider_key_policy_tests {
    #[test]
    fn verifier_model_intent_pauses_before_client_preflight() {
        use super::{
            parse_swarm_slash_args, resolve_role_assignments_with_providers, PauseReason,
            SwarmRole, SwarmRunOverrides, SwarmSlashAction, SwarmUserConfig,
        };
        let fixture = serde_json::from_value(serde_json::json!({
            "id": "fixture", "base_url": "http://127.0.0.1:1", "reasoning_efforts": [],
        }))
        .unwrap();
        let run = |cfg: &SwarmUserConfig, options: &SwarmRunOverrides| {
            resolve_role_assignments_with_providers(
                std::slice::from_ref(&fixture),
                &fixture,
                "main",
                Some("medium"),
                cfg,
                options,
            )
        };
        let mut config = SwarmUserConfig::default();
        let default = SwarmRunOverrides::default();
        let resolved = run(&config, &default).unwrap();
        assert!(resolved
            .display_summary()
            .contains("verifier=local checks (no model)"));
        assert_eq!(resolved.session_model, "main");

        let SwarmSlashAction::Run { overrides, .. } =
            parse_swarm_slash_args("--verifier-model other-provider/pick fixture task").unwrap()
        else {
            panic!("expected run intent");
        };
        assert_eq!(
            run(&config, &overrides),
            Err(PauseReason::VerifierModelUnavailable)
        );
        config
            .roles
            .set(SwarmRole::Verifier, Some("fixture/pick".to_owned()));
        assert_eq!(
            run(&config, &default),
            Err(PauseReason::VerifierModelUnavailable)
        );
    }
}

#[cfg(test)]
mod role_update_tests {
    use super::*;

    #[test]
    fn role_update_preserves_unknown_fields_and_existing_presets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"
# keep my comments and whitespace
foreign_key   =   "keep"  # untouched
[runtime.future] # future section
generated = [1, 2]
[runtime.swarm]
default_preset = "eco"
future_switch = true
[runtime.swarm.roles]
worker  =  "fixture/old"  # keep worker note
verifier = "fixture/legacy" # remove only this key
next_role = { enabled = true }
[runtime.swarm.presets.eco]
max_agents = 2
max_rounds = 3
token_budget = 1000
future_cap = 4
"#;
        std::fs::write(&path, original).unwrap();
        SwarmUserConfig::update_role(&path, SwarmRole::Verifier, None).unwrap();
        SwarmUserConfig::update_role(&path, SwarmRole::Worker, Some(" fixture/new ")).unwrap();

        let mut expected: toml::Table = toml::from_str(original).unwrap();
        let runtime = expected.get_mut("runtime").unwrap().as_table_mut().unwrap();
        let swarm = runtime.get_mut("swarm").unwrap().as_table_mut().unwrap();
        let roles = swarm.get_mut("roles").unwrap().as_table_mut().unwrap();
        roles.remove("verifier").unwrap();
        roles.insert(
            "worker".to_owned(),
            toml::Value::String("fixture/new".to_owned()),
        );
        let actual = std::fs::read_to_string(&path).unwrap();
        let expected_text = original
            .replace(
                "worker  =  \"fixture/old\"  # keep worker note",
                "worker  =  \"fixture/new\"  # keep worker note",
            )
            .replace("verifier = \"fixture/legacy\" # remove only this key\n", "");
        assert_eq!(actual, expected_text);
        assert_eq!(toml::from_str::<toml::Table>(&actual).unwrap(), expected);
        let before = std::fs::read(&path).unwrap();
        SwarmUserConfig::update_role(&path, SwarmRole::Verifier, None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn role_update_preserves_inline_and_dotted_config_shapes() {
        for original in [
            "runtime = { swarm = { roles = { worker = 'old', future = true } } }\n",
            "runtime.swarm.roles.worker = 'old'\nruntime.swarm.roles.future = true\n",
            "runtime = { swarm = { future = true } }\n",
        ] {
            let edited = edit_role_config(original, SwarmRole::Worker, Some("new"))
                .unwrap()
                .unwrap();
            let cfg = crate::project_config::runtime_section_from_toml::<SwarmUserConfig>(
                &edited, "swarm",
            )
            .unwrap()
            .unwrap();
            assert_eq!(cfg.roles.get(SwarmRole::Worker), Some("new"));
            assert!(edited.contains("future = true"), "{edited}");
        }
    }

    #[test]
    fn role_update_preserves_uniform_line_endings_and_refuses_ambiguous_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for original in [
            "# leave layout alone\r\n[runtime.swarm.roles]\r\nworker = 'old' # keep",
            "# leave layout alone\r\n[runtime.swarm.roles]\r\nworker = 'old' # keep\r\n",
            "# leave layout alone\n[runtime.swarm.roles]\nworker = 'old' # keep",
        ] {
            std::fs::write(&path, original).unwrap();
            SwarmUserConfig::update_role(&path, SwarmRole::Worker, Some("new")).unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                original.replace("'old'", "\"new\"")
            );
        }
        let mixed = "[runtime.swarm.roles]\r\nworker = 'old'\n# footer\r\n";
        std::fs::write(&path, mixed).unwrap();
        assert!(matches!(
            SwarmUserConfig::update_role(&path, SwarmRole::Worker, Some("new")),
            Err(ConfigError::Parse(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), mixed);
    }

    #[test]
    fn role_update_refuses_incompatible_or_malformed_config_without_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for bad in [
            "runtime = true",
            "[runtime]
swarm = []",
            r#"[runtime.swarm]
default_preset = "future""#,
            "[runtime.swarm.presets.future]
max_agents = 1
max_rounds = 2
token_budget = 3",
            "[runtime.swarm.roles]
worker = 4",
            "[runtime.swarm.roles",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(matches!(
                SwarmUserConfig::update_role(&path, SwarmRole::Reviewer, Some("fixture/next")),
                Err(ConfigError::Parse(_))
            ));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn role_update_handles_missing_file_and_aborted_commit_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        SwarmUserConfig::update_role(&path, SwarmRole::Verifier, None).unwrap();
        assert!(!path.parent().unwrap().exists());
        SwarmUserConfig::update_role(&path, SwarmRole::Worker, Some("fixture/model")).unwrap();
        assert_eq!(
            SwarmUserConfig::load(&path)
                .unwrap()
                .roles
                .get(SwarmRole::Worker),
            Some("fixture/model")
        );
        let cap =
            Dir::open_ambient_dir(path.parent().unwrap(), cap_std::ambient_authority()).unwrap();
        let file = Path::new("config.toml");
        let original = read_role_config(&cap, file, RoleConfigAccess::Read)
            .unwrap()
            .unwrap();
        let updated = edit_role_config(&original, SwarmRole::Worker, None)
            .unwrap()
            .unwrap();
        let mut newer = original.clone();
        newer.push_str("\n[runtime.future]\nkeep = true\n");
        std::fs::write(&path, &newer).unwrap();
        assert!(commit_role_config(&cap, file, Some(&original), &updated).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn role_update_refuses_link_and_keeps_existing_private_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.toml");
        let alias = dir.path().join("config.toml");
        std::fs::write(
            &original,
            r#"[runtime.swarm.roles]
worker = "fixture/old"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&original, &alias).unwrap();
        assert!(SwarmUserConfig::update_role(&alias, SwarmRole::Worker, None).is_err());
        assert!(std::fs::symlink_metadata(&alias).unwrap().is_symlink());
        assert_eq!(
            SwarmUserConfig::load(&original)
                .unwrap()
                .roles
                .get(SwarmRole::Worker),
            Some("fixture/old")
        );
        SwarmUserConfig::update_role(&original, SwarmRole::Worker, None).unwrap();
        assert_eq!(
            std::fs::metadata(&original).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn role_update_refuses_readonly_existing_config_without_staging() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[runtime.swarm.roles]\nworker = \"fixture/old\"\n";
        std::fs::write(&path, original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

        let error = SwarmUserConfig::update_role(&path, SwarmRole::Worker, Some("fixture/new"))
            .expect_err("a read-only config must not be replaced");
        assert!(matches!(error, ConfigError::Io(message) if message.contains("read-only")));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[cfg(test)]
mod preset_update_tests {
    use super::*;

    #[test]
    fn targeted_select_and_preset_edit_preserve_all_other_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let before = r#"# keep 文案
[runtime.swarm]
default_preset = 'eco' # keep label
new_option = true
[runtime.swarm.roles]
worker = 'fixture/worker' # unrelated role
[runtime.swarm.presets.eco]
max_agents  =  2 # keep agents
max_rounds  =  3 # keep rounds
token_budget = 1_200 # retain underscore
next_check = 'keep'
[runtime.swarm.presets.deep]
max_agents = 5
max_rounds = 5
token_budget = 5000"#
            .replace('\n', "\r\n");
        std::fs::write(&path, &before).unwrap();
        let updated =
            SwarmUserConfig::update_preset_limits(&path, SwarmPreset::Eco, None, Some(7), None)
                .unwrap();
        assert_eq!(
            updated,
            PresetLimits {
                max_agents: 2,
                max_rounds: 7,
                token_budget: 1_200
            }
        );
        SwarmUserConfig::select_default_preset(&path, SwarmPreset::Deep).unwrap();
        let expected = before
            .replace("default_preset = 'eco'", "default_preset = \"deep\"")
            .replace(
                "max_rounds  =  3 # keep rounds",
                "max_rounds  =  7 # keep rounds",
            );
        let actual = std::fs::read_to_string(&path).unwrap();
        assert_eq!(actual, expected);
        SwarmUserConfig::select_default_preset(&path, SwarmPreset::Deep).unwrap();
        SwarmUserConfig::update_preset_limits(&path, SwarmPreset::Eco, None, Some(7), None)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), actual);
    }

    #[test]
    fn targeted_config_preserves_utf8_signature_and_noop_preserves_file_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let body = r#"# Keep café
[runtime.swarm]
default_preset = 'eco' # user choice
[runtime.swarm.roles]
worker = 'fixture/worker' # keep role
[runtime.swarm.presets.eco]
max_agents = 2
max_rounds = 3 # keep round note
token_budget = 5_000"#
            .replace('\n', "\r\n");
        for prefix in ["\u{feff}", ""] {
            let original = format!("{prefix}{body}");
            std::fs::write(&path, &original).unwrap();
            SwarmUserConfig::update_role(&path, SwarmRole::Worker, Some("fixture/other")).unwrap();
            SwarmUserConfig::select_default_preset(&path, SwarmPreset::Deep).unwrap();
            SwarmUserConfig::update_preset_limits(&path, SwarmPreset::Eco, None, Some(4), None)
                .unwrap();
            let expected = original
                .replace("worker = 'fixture/worker'", "worker = \"fixture/other\"")
                .replace("default_preset = 'eco'", "default_preset = \"deep\"")
                .replace("max_rounds = 3", "max_rounds = 4");
            assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
            let loaded = SwarmUserConfig::load(&path).unwrap();
            assert_eq!(loaded.default_preset, SwarmPreset::Deep);
            assert_eq!(loaded.roles.get(SwarmRole::Worker), Some("fixture/other"));
            assert_eq!(loaded.limits_for(SwarmPreset::Eco).max_rounds, 4);

            #[cfg(unix)]
            let identity = {
                use std::os::unix::fs::MetadataExt;
                let meta = std::fs::metadata(&path).unwrap();
                (meta.dev(), meta.ino())
            };
            SwarmUserConfig::update_role(&path, SwarmRole::Worker, Some("fixture/other")).unwrap();
            SwarmUserConfig::select_default_preset(&path, SwarmPreset::Deep).unwrap();
            SwarmUserConfig::update_preset_limits(&path, SwarmPreset::Eco, None, Some(4), None)
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let meta = std::fs::metadata(&path).unwrap();
                assert_eq!((meta.dev(), meta.ino()), identity);
            }
        }

        for invalid in [
            "\u{feff}\u{feff}[runtime.swarm]\ndefault_preset = 'eco'\n",
            "\u{feff}[runtime.swarm]\r\ndefault_preset = 'eco'\n",
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(matches!(
                SwarmUserConfig::select_default_preset(&path, SwarmPreset::Deep),
                Err(ConfigError::Parse(_))
            ));
            assert_eq!(std::fs::read(&path).unwrap(), invalid.as_bytes());
        }
    }

    #[test]
    fn factory_budgets_fit_but_reading_old_or_explicit_limits_never_clamps_or_migrates() {
        let empty = SwarmUserConfig::default();
        assert_eq!(empty.default_preset, SwarmPreset::Balanced);
        assert_eq!(
            SwarmPreset::ALL.map(|preset| empty.limits_for(preset).token_budget),
            [60_000, 100_000, 128_000]
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[runtime.swarm.presets.balanced]\nmax_agents=3\nmax_rounds=3\ntoken_budget=150000 # mine\n";
        std::fs::write(&path, original).unwrap();
        let saved = SwarmUserConfig::load(&path).unwrap();
        for (option, expected) in [(None, 150_000), (Some(350_000), 350_000), (Some(16), 16)] {
            let command = SwarmRunOverrides {
                token_budget: option,
                ..SwarmRunOverrides::default()
            };
            let (preset, limits) = resolve_limits(&saved, &command).unwrap();
            assert_eq!(preset, SwarmPreset::Balanced);
            assert_eq!(limits.token_budget, expected);
        }
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    }

    #[test]
    fn first_partial_preset_edit_only_adds_target_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        assert!(SwarmUserConfig::update_preset_limits(
            &path,
            SwarmPreset::Deep,
            None,
            Some(0),
            None
        )
        .is_err());
        assert!(!path.parent().unwrap().exists());
        SwarmUserConfig::select_default_preset(&path, SwarmPreset::Eco).unwrap();
        let updated =
            SwarmUserConfig::update_preset_limits(&path, SwarmPreset::Deep, None, Some(8), None)
                .unwrap();
        assert_eq!(
            updated,
            PresetLimits {
                max_agents: 5,
                max_rounds: 8,
                token_budget: 128_000
            }
        );
        let config = SwarmUserConfig::load(&path).unwrap();
        assert_eq!(config.default_preset, SwarmPreset::Eco);
        assert_eq!(config.presets.len(), 1);
        assert_eq!(config.limits_for(SwarmPreset::Deep), updated);
        let bytes = std::fs::read(&path).unwrap();
        assert!(SwarmUserConfig::update_preset_limits(
            &path,
            SwarmPreset::Deep,
            None,
            None,
            Some(u64::MAX)
        )
        .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn preset_edits_refuse_invalid_encoding_layout_types_and_stale_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for invalid in [
            &b"[runtime.swarm]\ndefault_preset = \"future\""[..],
            &b"[runtime.swarm.presets.eco]\nmax_agents = true"[..],
            &b"[runtime.swarm]\r\n# mixed\n"[..],
            &b"# invalid utf-8 \xff"[..],
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(SwarmUserConfig::select_default_preset(&path, SwarmPreset::Eco).is_err());
            assert!(SwarmUserConfig::update_preset_limits(
                &path,
                SwarmPreset::Eco,
                None,
                Some(2),
                None
            )
            .is_err());
            assert_eq!(std::fs::read(&path).unwrap(), invalid);
        }

        let old = "[runtime.swarm]\ndefault_preset = 'eco'\n";
        let newer = "[runtime.swarm]\ndefault_preset = 'eco'\nnew_setting = true\n";
        std::fs::write(&path, old).unwrap();
        let failed = update_swarm_file(&path, |current| {
            assert_eq!(current, old);
            // Simulate a user edit to this disposable file after the initial
            // read. The shared pre-commit comparison must refuse our draft.
            std::fs::write(&path, newer).unwrap();
            edit_swarm_document(current, |swarm, _| {
                replace_swarm_value(swarm, "default_preset", toml_edit::Value::from("deep"));
                Ok(((), true))
            })
        });
        assert!(
            matches!(failed, Err(ConfigError::Io(message)) if message.contains("changed while editing"))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn preset_selection_and_edit_both_refuse_readonly_without_staging() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "\u{feff}[runtime.swarm]\ndefault_preset = 'eco'\n".as_bytes();
        std::fs::write(&path, original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(
            matches!(SwarmUserConfig::select_default_preset(&path, SwarmPreset::Deep),
            Err(ConfigError::Io(message)) if message.contains("read-only"))
        );
        assert!(
            matches!(SwarmUserConfig::update_preset_limits(&path, SwarmPreset::Eco, Some(3), None, None),
            Err(ConfigError::Io(message)) if message.contains("read-only"))
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[cfg(test)]
mod checked_pricing_tests {
    use super::{ModelPricing, RoleUsage, SwarmRole, UsageSummary};

    fn flat(rate: f64) -> ModelPricing {
        ModelPricing {
            input_usd_per_million: rate,
            output_usd_per_million: rate,
            cached_input_usd_per_million: None,
        }
    }

    #[test]
    fn known_cost_is_not_a_total_when_another_consuming_role_is_unpriced() {
        let mut summary = UsageSummary::default();
        summary.record(SwarmRole::Worker, 1_000_000, 0, 0, Some(flat(2.0)));
        // The production orchestrator already ignores all-zero token receipts
        // before looking up prices. A known zero-dollar sample is neutral too.
        summary.record(SwarmRole::Worker, 0, 0, 0, Some(flat(2.0)));
        assert_eq!(summary.estimated_cost_usd, Some(2.0));
        summary.record(SwarmRole::Reviewer, 1, 0, 0, None);
        assert_eq!(summary.estimated_cost_usd, None);
        assert_eq!(
            summary.by_role[&SwarmRole::Worker].estimated_cost_usd,
            Some(2.0)
        );
        summary.record(SwarmRole::Reviewer, 1, 0, 0, Some(flat(0.0)));
        assert_eq!(
            summary.by_role[&SwarmRole::Reviewer].estimated_cost_usd,
            None
        );
        assert_eq!(summary.total_tokens, 1_000_002);

        let mut unsettled = UsageSummary::default();
        unsettled.record_unconfirmed(
            SwarmRole::Worker,
            crate::swarm::ProviderUnconfirmedUsage {
                reserved_tokens: 64,
                generation_submitted: true,
            },
        );
        unsettled.record(SwarmRole::Worker, 1, 0, 0, Some(flat(0.0)));
        assert_eq!(unsettled.estimated_cost_usd, None);
        assert_eq!(
            unsettled.by_role[&SwarmRole::Worker].estimated_cost_usd,
            None
        );
    }

    #[test]
    fn nonfinite_negative_or_overflowing_costs_are_unknown_without_losing_usage() {
        let free = flat(0.0);
        assert_eq!(free.estimate_usd(5, 7, 2), Some(0.0)); // Explicitly configured free.
        for rate in [-1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(flat(rate).estimate_usd(5, 0, 0), None);
            assert_eq!(
                ModelPricing {
                    cached_input_usd_per_million: Some(rate),
                    ..free
                }
                .estimate_usd(1, 0, 0),
                None
            );
            let mut role = RoleUsage::default();
            role.add_sample(5, 7, 2, Some(flat(rate)));
            role.add_sample(1, 0, 0, Some(free));
            assert_eq!(
                (role.total_tokens(), role.requests, role.estimated_cost_usd),
                (13, 2, None)
            );
        }
        let huge = flat(f64::MAX);
        assert_eq!(huge.estimate_usd(2_000_000, 0, 0), None);
        let mut summary = UsageSummary::default();
        for role in [SwarmRole::Worker, SwarmRole::Reviewer] {
            summary.record(role, 1_000_000, 0, 0, Some(huge));
        }
        assert_eq!(summary.total_tokens, 2_000_000);
        assert_eq!(summary.estimated_cost_usd, None);
    }
}
