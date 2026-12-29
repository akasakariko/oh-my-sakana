//! Local metadata-only selection for the enrolled headless counted route.
//! No ordinary registry activation, model discovery or cross-account key lookup.
use crate::providers::Provider;
use anyhow::{ensure, Context, Result};

pub struct NativeHeadlessProfile {
    pub(super) provider: Provider,
    pub(super) london_id_already_used: bool,
    model: String,
    effort: Option<String>,
}

impl NativeHeadlessProfile {
    pub fn resolve(explicit_model: Option<&str>, explicit_effort: Option<&str>) -> Result<Self> {
        let saved = super::headless_metadata::saved_selection()?;
        let saved_provider = saved.provider.as_deref();
        let saved_model = saved.model.as_deref();
        let saved_effort = saved.reasoning_effort.as_deref();
        let explicit = explicit_model
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let (provider, london_id_already_used) = crate::providers::counted_headless_provider(
            explicit,
            saved_provider.filter(|_| saved.active),
            super::london_role::PROFILE,
        )?;
        let saved_same_profile = saved_provider.is_none_or(|key| provider.cache_key() == key);
        ensure!(explicit.is_some() || saved_same_profile,
            "blocked: saved model belongs to a different provider profile; explicitly choose the enrolled OpenAI model; no provider request");
        let model = explicit
            .or_else(|| saved_model.filter(|_| saved_same_profile))
            .or_else(|| provider.configured_default_model())
            .context(
                "blocked: explicitly select an existing enrolled OpenAI model; no provider request",
            )?;
        let slug = match model.split_once('/') {
            Some((prefix, slug)) if prefix == provider.id => slug,
            Some(_) => anyhow::bail!(
                "blocked: model belongs to a different provider profile; no provider request"
            ),
            None => model,
        };
        ensure!(
            !slug.trim().is_empty()
                && slug.len() <= 256
                && !slug.contains('/')
                && !slug.chars().any(char::is_control),
            "blocked: invalid exact selected model; no provider request"
        );
        let model = slug.to_owned();
        let effort = explicit_effort
            .or_else(|| saved_effort.filter(|_| saved_same_profile))
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .map(str::to_owned);
        Ok(Self {
            provider,
            london_id_already_used,
            model,
            effort,
        })
    }

    pub(super) fn model_ref(&self) -> String {
        format!("{}/{}", self.provider.id, self.model)
    }
    pub(super) fn validate_enrolled_model(&self) -> Result<()> {
        use crate::client::restricted_budget::CountedOpenAiModel;
        ensure!(
            !CountedOpenAiModel::retired(&self.model),
            CountedOpenAiModel::RETIRED_MESSAGE
        );
        ensure!(CountedOpenAiModel::from_slug(&self.model).is_some() && self.effort.is_none(),
            "blocked: native headless requires the enrolled exact model and default effort; no provider request");
        Ok(())
    }
    pub(super) fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    /// The single selected profile is the only one queried for a key.
    ///
    /// The returned client has no ordinary engine on the dedicated host actor;
    /// exact per-role approvals still own all count and generation sends.
    #[cfg(target_os = "linux")]
    pub fn client(&self, frontend: &str, version: &str) -> Result<crate::client::LlmClient> {
        self.validate_enrolled_model()?;
        ensure!(
            super::counted_project_profile_supported(&self.provider),
            "blocked: selected headless profile changed"
        );
        let key = self.provider.native_headless_api_key()?.filter(|key| !key.trim().is_empty())
            .context("blocked: set OPENAI_API_KEY or select an existing eligible counted credential; no provider request")?;
        let product = self.provider.user_agent_product(frontend);
        let client = crate::client::LlmClient::Http(
            crate::client::HttpClient::new(
                self.provider.resolved_base_url(),
                key,
                self.model.clone(),
            )
            .with_provider(&self.provider),
        )
        .with_client_name(&format!("{product}/{version}"))
        .with_reasoning_effort(self.effort.as_deref().unwrap_or_default())
        .with_web_search(false)
        .with_retry();
        ensure!(client.counted_swarm_session().is_some(), "blocked: selected credential does not bind the enrolled counted route; no provider request");
        Ok(client)
    }
}
