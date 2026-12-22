//! Direct API-key services using the OpenAI Chat Completions wire format.
//! The allowlist is deliberately restricted to documented local function tools.
//! Azure deployment IDs and IDs on private NIM servers belong to the operator.
use crate::model_catalog::{CatalogEntry, ModelMetadata};
use crate::providers::{Preset, Provider};
use anyhow::{ensure, Context};

type ServiceInfo = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum Direct {
    Xai,
    Mistral,
    Groq,
    Nvidia,
    Azure,
}

impl Direct {
    const fn info(self) -> ServiceInfo {
        match self {
            Self::Xai => (
                "xai",
                "builtin/xai",
                "XAI_API_KEY",
                "https://api.grok.com/v1",
                &["grok-4.7"],
            ),
            Self::Mistral => (
                "mistral",
                "builtin/mistral",
                "MISTRAL_API_KEY",
                "https://api.mistral.ai/openai/v1",
                &["mistral-small-latest", "mistral-large-latest"],
            ),
            Self::Groq => (
                "groq",
                "builtin/groq",
                "GROQ_API_KEY",
                "https://api.groq.com/openai/v1",
                &["openai/gpt-oss-120b", "openai/gpt-oss-20b"],
            ),
            Self::Nvidia => (
                "nvidia-nim",
                "builtin/nvidia-nim",
                "NVIDIA_API_KEY",
                "https://integrate.api.nvidia.com/v1",
                &["mistralai/mistral-large-4-1t-a52b"],
            ),
            Self::Azure => (
                "azure-openai",
                "builtin/azure-openai",
                "AZURE_OPENAI_API_KEY",
                "",
                &[],
            ),
        }
    }
    pub(super) const fn id(self) -> &'static str {
        self.info().0
    }
    pub(super) const fn namespace(self) -> &'static str {
        self.info().1
    }
    pub(super) const fn key(self) -> &'static str {
        self.info().2
    }
    pub(super) const fn base(self) -> &'static str {
        self.info().3
    }
    pub(super) const fn models(self) -> &'static [&'static str] {
        self.info().4
    }

    fn settings(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Azure => Some(("AZURE_OPENAI_ENDPOINT", "AZURE_OPENAI_DEPLOYMENT")),
            Self::Nvidia => Some(("NVIDIA_NIM_BASE_URL", "NVIDIA_NIM_MODELS")),
            Self::Mistral | Self::Groq | Self::Xai => None,
        }
    }

    fn route_file(self) -> Option<std::path::PathBuf> {
        Some(
            crate::project_config::global_config_dir()?
                .join("provider-routes")
                .join(format!("{}.json", self.id())),
        )
    }

    fn select(self, p: &mut Provider, raw: &str, models: &str) -> anyhow::Result<()> {
        let base=self.endpoint(raw).context("Specify a canonical HTTPS inference endpoint; for Azure, use the resource's .openai.azure.com or .services.ai.azure.com endpoint")?;
        let ids: Vec<_> = models.split(',').map(str::trim).collect();
        ensure!(
            ids.len() <= 64
                && ids.iter().all(|id| valid_id(id, self == Self::Nvidia))
                && (self != Self::Nvidia
                    || base != self.base()
                    || ids.iter().all(|id| self.models().contains(id))),
            "Specify one or more valid, comma-separated tool-capable deployment/model IDs"
        );
        p.model_override = ids
            .into_iter()
            .map(|id| (id.into(), serde_json::Value::Null))
            .collect();
        p.base_url = base;
        Ok(())
    }

    pub(super) fn configure(self, p: &mut Provider) {
        let Some((endpoint_var, models_var)) = self.settings() else {
            return;
        };
        let base = std::env::var(endpoint_var).ok();
        let models = std::env::var(models_var).ok();
        if base.is_some() || models.is_some() {
            let base = base.as_deref().unwrap_or_else(|| self.base());
            let ids = models.unwrap_or_else(|| {
                if base.trim_end_matches('/') == self.base() {
                    self.models().join(",")
                } else {
                    String::new()
                }
            });
            if self.select(p, base, &ids).is_err() {
                p.base_url.clear();
                p.model_override.clear();
            }
            return;
        }
        if let Some(path) = self.route_file() {
            match std::fs::read(path) {
                Ok(bytes) => {
                    let ok = serde_json::from_slice::<(String, String)>(&bytes)
                        .ok()
                        .is_some_and(|(base, ids)| self.select(p, &base, &ids).is_ok());
                    if !ok {
                        p.base_url.clear();
                        p.model_override.clear();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    p.base_url.clear();
                    p.model_override.clear();
                }
            }
        }
    }

    pub(crate) fn endpoint(self, raw: &str) -> Option<String> {
        let url = reqwest::Url::parse(raw).ok()?;
        let raw = raw.trim_end_matches('/');
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.as_str().trim_end_matches('/') != raw
        {
            return None;
        }
        if self == Self::Azure {
            let host = url.host_str()?;
            if ![".openai.azure.com", ".services.ai.azure.com"]
                .iter()
                .any(|suffix| {
                    host.strip_suffix(suffix)
                        .is_some_and(|name| !name.is_empty() && !name.contains('.'))
                })
                || url.port().is_some()
            {
                return None;
            }
            match url.path().trim_end_matches('/') {
                "" => Some(format!("{raw}/openai/v1")),
                "/openai/v1" => Some(raw.into()),
                _ => None,
            }
        } else if self == Self::Nvidia || raw == self.base() {
            Some(raw.into())
        } else {
            None
        }
    }

    pub(crate) fn env_bound(self, p: &Provider) -> bool {
        if p.id != self.id() || p.env_keys.api_key.as_deref() != Some(self.key()) {
            return false;
        }
        let base = &p.base_url;
        if self.endpoint(base).as_ref() != Some(base) {
            return false;
        }
        if self == Self::Azure {
            return std::env::var("OMS_AZURE_KEY_ENDPOINT")
                .ok()
                .and_then(|s| self.endpoint(&s))
                .as_ref()
                == Some(base);
        }
        if self == Self::Nvidia
            && (base != self.base() || std::env::var_os("OMS_NVIDIA_KEY_ENDPOINT").is_some())
        {
            return std::env::var("OMS_NVIDIA_KEY_ENDPOINT")
                .ok()
                .and_then(|s| self.endpoint(&s))
                .as_ref()
                == Some(base);
        }
        base == self.base()
    }

    pub(crate) fn uses_configured_models(self, p: &Provider) -> bool {
        self == Self::Azure
            || self == Self::Nvidia && (p.base_url != self.base() || !p.model_override.is_empty())
    }

    pub(crate) fn slugs(self, p: &Provider) -> Vec<&str> {
        if self.uses_configured_models(p) {
            p.model_override.keys().map(String::as_str).collect()
        } else {
            self.models().to_vec()
        }
    }

    pub(crate) fn catalog(self, p: &Provider) -> Vec<CatalogEntry> {
        self.slugs(p)
            .into_iter()
            .enumerate()
            .map(|(i, id)| {
                ModelMetadata {
                    id: id.to_owned(),
                    context_window: None,
                    is_representative: None,
                    is_preferred: Some(i == 0),
                    disabled: false,
                }
                .into()
            })
            .collect()
    }
}

fn valid_id(id: &str, slash: bool) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b) || slash && b == b'/')
}

pub fn profile(p: &Provider) -> Option<Direct> {
    if let Some(Preset::Direct(d)) = p.preset {
        Some(d)
    } else {
        None
    }
}

/// The only replaceable registry row is the empty *built-in* Azure slot.
pub fn first_azure_binding(current: &Provider, chosen: &Provider) -> bool {
    profile(current) == Some(Direct::Azure)
        && profile(chosen) == Some(Direct::Azure)
        && current.id == chosen.id
        && current.base_url.is_empty()
        && current.model_override.is_empty()
        && !chosen.base_url.is_empty()
        && !chosen.model_override.is_empty()
}

/// Prepare an interactive selection without saving anything. A cancelled
/// key prompt must not replace the user’s previous route.
pub fn configure_login(p: &Provider, base: &str, models: &str) -> anyhow::Result<Provider> {
    let d = profile(p).context("not a configurable direct provider")?;
    let (e, m) = d.settings().context("fixed provider endpoint")?;
    ensure!(
        std::env::var_os(e).is_none() && std::env::var_os(m).is_none(),
        "Change the configured environment settings before signing in"
    );
    let mut chosen = p.clone();
    d.select(&mut chosen, base, models)?;
    ensure!(
        !crate::providers::configured()
            .iter()
            .any(|other| super::super::api_login::conflicts(other, &chosen)
                && *other != chosen
                && !first_azure_binding(other, &chosen)),
        "A different route is already active. Restart with the new provider endpoint and models"
    );
    Ok(chosen)
}

/// A saved route is itself the successful activation record; don't require a
/// second file write after the route commit point.
pub fn has_saved_route(id: &str) -> bool {
    [Direct::Azure, Direct::Nvidia]
        .iter()
        .find(|d| d.id() == id)
        .and_then(|d| d.route_file())
        .is_some_and(|path| path.is_file())
}

pub fn pending_route(
    p: &Provider,
    available: &[Provider],
) -> Option<(std::path::PathBuf, Vec<u8>)> {
    let d = profile(p)?;
    let original = available.iter().find(|source| profile(source) == Some(d))?;
    let ids = d.slugs(p).join(",");
    let candidate = configure_login(original, &p.base_url, &ids).ok()?;
    if &candidate != p {
        return None;
    }
    Some((
        d.route_file()?,
        serde_json::to_vec(&(&p.base_url, ids)).ok()?,
    ))
}

pub fn login_route(p: &Provider) -> Option<(String, String)> {
    let d = profile(p)?;
    let (e, m) = d.settings()?;
    if std::env::var_os(e).is_some()
        || std::env::var_os(m).is_some()
        || crate::providers::configured().contains(p) && !p.base_url.is_empty()
    {
        return None;
    }
    Some((p.base_url.clone(), d.slugs(p).join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xai_pins_only_the_current_public_inference_endpoint() {
        let d = Direct::Xai;
        assert_eq!(d.base(), "https://api.grok.com/v1");
        assert_eq!(d.endpoint(d.base()).as_deref(), Some(d.base()));
        assert!(d.endpoint("https://api.x.ai/v1").is_none());
    }

    #[test]
    fn groq_defaults_are_developer_tier_function_models() {
        // Groq retired both Llama 3 defaults for non-enterprise keys in August 2026.
        assert_eq!(
            Direct::Groq.models(),
            ["openai/gpt-oss-120b", "openai/gpt-oss-20b"]
        );
    }

    #[test]
    fn azure_normalizes_only_supported_https_resources() {
        let d = Direct::Azure;
        for host in ["team.openai.azure.com", "team.services.ai.azure.com"] {
            let origin = format!("https://{host}");
            let canonical = format!("{origin}/openai/v1");
            for spelling in [
                &origin,
                &format!("{origin}/"),
                &canonical,
                &format!("{canonical}/"),
            ] {
                assert_eq!(d.endpoint(spelling).as_deref(), Some(canonical.as_str()));
            }
        }
        for unsupported in [
            "https://example.com",
            "https://team.openai.azure.com/another",
            "http://team.openai.azure.com",
            "https://team.openai.azure.com:8070",
            "https://team.openai.azure.com?token=x",
            "https://user@team.openai.azure.com",
        ] {
            assert!(d.endpoint(unsupported).is_none());
        }
    }

    #[test]
    fn configurable_catalog_needs_explicit_valid_model_names() {
        let d = Direct::Nvidia;
        let mut p = Preset::Direct(d).provider();
        assert!(d
            .select(
                &mut p,
                "https://inference.example/v1",
                "team/model-a,team/model-b"
            )
            .is_ok());
        assert_eq!(d.slugs(&p), ["team/model-a", "team/model-b"]);
        for invalid in ["", "team/", "a//b", "../name", "ok,", "name?token=x"] {
            assert!(d
                .select(&mut p, "https://inference.example/v1", invalid)
                .is_err());
        }
        assert!(d.select(&mut p, d.base(), "private/unknown").is_err());
    }
}
