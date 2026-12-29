//! Opt-in, pinned integrations for coding coding providers.
//! Keep routing quirks here: no CLI switch should guess a provider from a model name.

pub mod anthropic;
pub(super) mod bedrock;
pub mod direct;
pub(super) mod gemini;
use direct::Direct;
mod glm;
mod minimax;
mod moonshot;
mod openrouter;
mod vercel;
pub(super) mod vertex;

use minimax::Profile;

use serde_json::Value;

use super::{EnvKeys, Login, ModelListOp, Provider, QuotaMethod};
use crate::client::LlmError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Preset {
    Gemini,
    Bedrock(bedrock::Region),
    Direct(Direct),
    Anthropic,
    OpenAi,
    MiniMax(Profile),
    Moonshot,
    MoonshotChina,
    Glm,
    GlmChina,
    DeepSeek,
    OpenCodeGo,
    CommandCodeGoat,
    VercelTokenPass,
    OpenRouter,
    VertexExpress,
}

impl Preset {
    pub(super) const ALL: [Self; 24] = [
        Self::OpenAi,
        Self::DeepSeek,
        Self::OpenCodeGo,
        Self::VercelTokenPass,
        Self::CommandCodeGoat,
        Self::MiniMax(Profile::International),
        Self::MiniMax(Profile::China),
        Self::MiniMax(Profile::InternationalPlan),
        Self::MiniMax(Profile::ChinaPlan),
        Self::Moonshot,
        Self::MoonshotChina,
        Self::Glm,
        Self::GlmChina,
        Self::OpenRouter,
        Self::Anthropic,
        Self::Gemini,
        Self::VertexExpress,
        Self::Bedrock(bedrock::Region::Virginia),
        Self::Bedrock(bedrock::Region::Oregon),
        Self::Direct(Direct::Xai),
        Self::Direct(Direct::Mistral),
        Self::Direct(Direct::Groq),
        Self::Direct(Direct::Nvidia),
        Self::Direct(Direct::Azure),
    ];

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| preset.id() == name)
    }

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::VertexExpress => vertex::ID,
            Self::Bedrock(region) => region.id(),
            Self::Direct(d) => d.id(),
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::MiniMax(profile) => profile.id(),
            Self::Moonshot => "moonshot",
            Self::MoonshotChina => "moonshot-cn",
            Self::Glm => "glm",
            Self::GlmChina => "glm-cn",
            Self::DeepSeek => "deepseek",
            Self::OpenCodeGo => "opencode-go",
            Self::CommandCodeGoat => "commandcode-goat",
            Self::OpenRouter => "openrouter",
            Self::VercelTokenPass => "vercel-token-pass",
        }
    }

    /// Slash cannot occur in a configured provider ID; an old custom endpoint
    /// cannot populate the pinned service's model cache or saved selection.
    pub(super) const fn cache_key(self) -> &'static str {
        match self {
            Self::Gemini => "builtin/gemini",
            Self::VertexExpress => "builtin/vertex-express",
            Self::Bedrock(region) => region.cache_key(),
            Self::Direct(d) => d.namespace(),
            Self::Anthropic => "builtin/anthropic",
            Self::OpenAi => "builtin/openai",
            Self::MiniMax(profile) => profile.namespace(),
            Self::Moonshot => "builtin/moonshot",
            Self::MoonshotChina => "builtin/moonshot-cn",
            Self::Glm => "builtin/glm",
            Self::GlmChina => "builtin/glm-cn",
            Self::DeepSeek => "builtin/deepseek",
            Self::OpenCodeGo => "builtin/opencode-go",
            Self::CommandCodeGoat => "builtin/commandcode-goat",
            Self::OpenRouter => "builtin/openrouter",
            Self::VercelTokenPass => "builtin/vercel-token-pass",
        }
    }

    pub(super) fn public_catalog(self) -> bool {
        matches!(self, Self::CommandCodeGoat | Self::VercelTokenPass)
    }

    pub(super) const fn key_env(self) -> &'static str {
        match self {
            Self::Gemini => "GEMINI_API_KEY",
            Self::VertexExpress => vertex::KEY_ENV,
            Self::Bedrock(region) => region.key_env(),
            Self::Direct(d) => d.key(),
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
            Self::MiniMax(profile) => profile.key_env(),
            Self::Moonshot => "MOONSHOT_API_KEY",
            Self::MoonshotChina => "MOONSHOT_CN_API_KEY",
            Self::Glm => "ZAI_API_KEY",
            Self::GlmChina => "ZHIPU_API_KEY",
            Self::DeepSeek => "DEEPSEEK_API_KEY",
            Self::OpenCodeGo => "OPENCODE_API_KEY",
            Self::CommandCodeGoat => "CMD_API_KEY",
            Self::OpenRouter => "OPENROUTER_API_KEY",
            Self::VercelTokenPass => "AI_GATEWAY_API_KEY",
        }
    }

    const fn base_url(self) -> &'static str {
        match self {
            Self::Gemini => gemini::OFFICIAL,
            Self::VertexExpress => vertex::BASE,
            Self::Bedrock(region) => region.base_url(),
            Self::Direct(d) => d.base(),
            Self::Anthropic => anthropic::OFFICIAL,
            Self::OpenAi => "https://api.openai.com/v1",
            Self::MiniMax(profile) => profile.base_url(),
            Self::Moonshot => "https://api.moonshot.ai/v1",
            Self::MoonshotChina => "https://api.moonshot.cn/v1",
            Self::Glm => "https://api.z.ai/api/paas/v4",
            Self::GlmChina => "https://open.bigmodel.cn/api/paas/v4",
            Self::DeepSeek => "https://api.deepseek.com",
            Self::OpenCodeGo => "https://opencode.ai/inference/go/openai/v1",
            Self::CommandCodeGoat => "https://api.commandcode.ai/provider/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::VercelTokenPass => "https://ai-gateway.vercel.sh/v1",
        }
    }

    pub(super) const fn default_model(self) -> &'static str {
        match self {
            Self::Gemini => gemini::MODELS[0],
            Self::VertexExpress => vertex::MODEL,
            Self::Bedrock(_) => bedrock::MODELS[0],
            Self::Direct(d) => match d.models() {
                [first, ..] => first,
                [] => "",
            },
            Self::Anthropic => "claude-sonnet-5-5",
            Self::OpenAi => "gpt-5",
            Self::MiniMax(_) => minimax::MODELS[0],
            Self::Moonshot | Self::MoonshotChina => moonshot::MODELS[0],
            Self::Glm | Self::GlmChina => glm::MODELS[0],
            Self::DeepSeek => "deepseek-flash",
            Self::OpenCodeGo => "kimi-k3",
            Self::CommandCodeGoat => "deepseek/deepseek-v4-flash",
            Self::OpenRouter => "openai/gpt-4o-mini",
            Self::VercelTokenPass => "zai/glm-5.3",
        }
    }

    /// Pinned provider identity and defaults only. In particular, a Direct
    /// account's cache namespace and reserved key variable do not depend on
    /// its saved endpoint/deployments. Counted metadata selection must never
    /// open those unrelated account route files.
    pub(super) fn profile_metadata(self) -> Provider {
        Provider {
            id: self.id().into(),
            base_url: self.base_url().into(),
            preset: Some(self),
            // Omit effort rather than guessing one for a gateway's mixed catalog.
            reasoning_efforts: match self {
                Self::Direct(_) => Vec::new(),
                Self::DeepSeek => vec!["high".into(), "low".into(), "max".into(), "none".into()],
                Self::MiniMax(_)
                | Self::Moonshot
                | Self::MoonshotChina
                | Self::Glm
                | Self::GlmChina
                | Self::Gemini
                | Self::VertexExpress
                | Self::Bedrock(_)
                | Self::Anthropic
                | Self::OpenAi
                | Self::OpenCodeGo
                | Self::CommandCodeGoat
                | Self::OpenRouter
                | Self::VercelTokenPass => Vec::new(),
            },
            model_override: Default::default(),
            env_keys: EnvKeys {
                api_key: Some(self.key_env().into()),
                ..Default::default()
            },
            model_list: ModelListOp::default(),
            login: Login::NotSupported,
            quota: QuotaMethod::Unknown,
        }
    }

    pub(crate) fn provider(self) -> Provider {
        let mut provider = self.profile_metadata();
        if let Self::Direct(d) = self {
            d.configure(&mut provider);
        }
        provider
    }

    pub(super) fn offline_catalog(self) -> Option<Vec<crate::model_catalog::CatalogEntry>> {
        match self {
            Self::VertexExpress => Some(vertex::catalog()),
            Self::Direct(_) => None,
            Self::MiniMax(_) => Some(minimax::catalog()),
            Self::Moonshot | Self::MoonshotChina => Some(moonshot::catalog()),
            Self::Glm | Self::GlmChina => Some(glm::catalog()),
            Self::Gemini => Some(gemini::catalog()),
            Self::Bedrock(_)
            | Self::Anthropic
            | Self::OpenAi
            | Self::DeepSeek
            | Self::OpenCodeGo
            | Self::CommandCodeGoat
            | Self::OpenRouter
            | Self::VercelTokenPass => None,
        }
    }

    pub(super) fn offline_efforts(self, model: &str) -> Option<Vec<String>> {
        let (models, efforts): (&[&str], &[&str]) = match self {
            Self::VertexExpress => (&[vertex::MODEL], &vertex::EFFORTS),
            Self::Bedrock(_) => return Some(Vec::new()),
            Self::Direct(_) => return Some(Vec::new()),
            Self::MiniMax(_) => (&minimax::MODELS, &minimax::EFFORTS),
            Self::Moonshot | Self::MoonshotChina => (&moonshot::MODELS, &moonshot::EFFORTS),
            Self::Glm | Self::GlmChina => (&glm::MODELS, &glm::EFFORTS),
            Self::Gemini => {
                return Some(
                    gemini::efforts(model)
                        .iter()
                        .map(|v| (*v).to_owned())
                        .collect(),
                )
            }
            Self::Anthropic
            | Self::OpenAi
            | Self::DeepSeek
            | Self::OpenCodeGo
            | Self::CommandCodeGoat
            | Self::OpenRouter
            | Self::VercelTokenPass => return None,
        };
        Some(if models.contains(&model) {
            efforts.iter().map(|s| (*s).to_owned()).collect()
        } else {
            Vec::new()
        })
    }

    pub(super) const fn models_url_override(self) -> Option<&'static str> {
        match self {
            Self::Direct(_) => None,
            Self::OpenRouter => Some("https://openrouter.ai/api/v1/models/user"),
            Self::OpenCodeGo => Some("https://opencode.ai/inference/go/v1/models"),
            Self::MiniMax(_)
            | Self::Moonshot
            | Self::MoonshotChina
            | Self::Glm
            | Self::GlmChina
            | Self::Gemini
            | Self::VertexExpress
            | Self::Bedrock(_)
            | Self::Anthropic
            | Self::OpenAi
            | Self::DeepSeek
            | Self::CommandCodeGoat
            | Self::VercelTokenPass => None,
        }
    }

    /// Translate live provider catalog records into the common /models shape.
    pub(super) fn normalize_model(self, item: &mut Value) -> bool {
        let window = match self {
            Self::Direct(_)
            | Self::Bedrock(_)
            | Self::VertexExpress
            | Self::Gemini
            | Self::Anthropic => return false, // Native catalogs do not use the Responses schema.
            Self::OpenAi | Self::DeepSeek => return true,
            Self::MiniMax(_)
            | Self::Moonshot
            | Self::MoonshotChina
            | Self::Glm
            | Self::GlmChina => return false, // uses its offline catalog
            Self::OpenRouter => return openrouter::normalize(item),
            Self::VercelTokenPass => return item["id"].as_str().is_some_and(vercel::featured),
            Self::OpenCodeGo => {
                if item["type"] != "chat"
                    || item
                        .pointer("/capabilities/tools/supported")
                        .and_then(Value::as_bool)
                        != Some(true)
                {
                    return false;
                }
                // The Go catalog is authoritative for its gateway, not the
                // native vendor's model name or reasoning/toggle support alone.
                let reasoning = &item["capabilities"]["reasoning"];
                let efforts = match reasoning["supported"].as_bool() {
                    Some(false) => Some(Vec::new()),
                    Some(true) if reasoning["effort"].is_null() => Some(Vec::new()),
                    Some(true) => reasoning["effort"].as_array().cloned(),
                    None => None, // Partial record: not proof of an unsupported level.
                };
                item["reasoning_efforts"] = efforts.map_or(Value::Null, Value::Array);
                item.pointer("/limit/context").and_then(Value::as_u64)
            }
            Self::CommandCodeGoat => {
                if !item["supported_endpoints"].as_array().is_some_and(|paths| {
                    paths.iter().any(|path| path.as_str() == Some("/responses"))
                }) {
                    return false;
                }
                item["context_length"].as_u64()
            }
        };
        if let Some(window) = window {
            item["context_window"] = window.into();
        }
        true
    }

    /// An already-running turn can make another POST before the UI may safely
    /// rebind it. Check the pinned preset's own cache, not the default provider.
    pub(crate) fn request_effort<'a>(
        self,
        model: &str,
        requested: &'a str,
    ) -> Option<std::borrow::Cow<'a, str>> {
        use std::borrow::Cow;
        if matches!(self, Self::Bedrock(_) | Self::Direct(_)) {
            return None;
        }
        if matches!(self, Self::MiniMax(_)) && !minimax::EFFORTS.contains(&requested) {
            return None;
        }
        if self.is_glm() && !glm::EFFORTS.contains(&requested) {
            return None;
        }
        if self.is_moonshot() && !moonshot::EFFORTS.contains(&requested) {
            return None;
        }
        if self == Self::OpenCodeGo {
            let provider = self.provider();
            if provider.needs_effort_catalog(model, Some(requested)) {
                return None;
            }
            let offered = provider.efforts_for(model);
            if !offered.iter().any(|level| level == requested) {
                return match offered.as_ref() {
                    [only] => Some(Cow::Owned(only.clone())),
                    _ => None,
                };
            }
        }
        Some(Cow::Borrowed(requested))
    }

    pub(crate) fn prepare_input(self, input: &mut Vec<Value>) {
        if matches!(self, Self::MiniMax(_)) {
            minimax::prepare_input(input);
        } else if self.is_moonshot() {
            moonshot::prepare_input(input);
        }
    }

    pub(crate) const fn chat_completions(self) -> bool {
        matches!(self, Self::Direct(_) | Self::Glm | Self::GlmChina)
    }

    pub(crate) const fn is_glm(self) -> bool {
        matches!(self, Self::Glm | Self::GlmChina)
    }

    pub(crate) const fn is_moonshot(self) -> bool {
        matches!(self, Self::Moonshot | Self::MoonshotChina)
    }

    pub(super) fn validate_login_key(self, key: &str) -> Result<(), LlmError> {
        match self {
            Self::VertexExpress => Ok(()),
            Self::Direct(_) => Ok(()),
            Self::MiniMax(profile) => profile.validate_key(key),
            Self::Moonshot | Self::MoonshotChina => moonshot::validate_key(key),
            Self::Glm
            | Self::GlmChina
            | Self::Gemini
            | Self::Bedrock(_)
            | Self::Anthropic
            | Self::OpenAi
            | Self::DeepSeek
            | Self::OpenCodeGo
            | Self::CommandCodeGoat
            | Self::OpenRouter
            | Self::VercelTokenPass => Ok(()),
        }
    }

    pub(crate) const fn supports_tool_choice_none(self) -> bool {
        !matches!(
            self,
            Self::Bedrock(_)
                | Self::Direct(_)
                | Self::MiniMax(_)
                | Self::Moonshot
                | Self::MoonshotChina
                | Self::Glm
                | Self::GlmChina
                | Self::OpenRouter
        )
    }

    /// Only Ergo advertises the 8,192-token minimum; other configured AWS
    /// models use their own service defaults rather than an assumed limit.
    pub(crate) fn requires_ergo_output_budget(self, model: &str) -> bool {
        matches!(self, Self::Bedrock(_)) && bedrock::MODELS.contains(&model)
    }

    pub(crate) fn supports_web_search(self, model: &str) -> bool {
        // Go/GOAT proxy many upstreams. A Responses endpoint alone is not evidence
        // of support for a server-executed tool; local function tools remain available.
        self == Self::DeepSeek && model == "deepseek-v4-pro"
    }

    pub(crate) const fn session_header(self) -> Option<&'static str> {
        match self {
            Self::Direct(_) => None,
            Self::OpenCodeGo => Some("x-opencode-session"),
            Self::MiniMax(_)
            | Self::Moonshot
            | Self::MoonshotChina
            | Self::Glm
            | Self::GlmChina
            | Self::Gemini
            | Self::VertexExpress
            | Self::Bedrock(_)
            | Self::Anthropic
            | Self::OpenAi
            | Self::DeepSeek
            | Self::CommandCodeGoat
            | Self::OpenRouter
            | Self::VercelTokenPass => None,
        }
    }

    pub(crate) fn usage_limit(
        self,
        status: u16,
        body: &str,
        retry_after: Option<std::time::Duration>,
    ) -> Option<LlmError> {
        if self == Self::VercelTokenPass {
            vercel::usage_limit(status, body, retry_after)
        } else {
            None
        }
    }

    pub(crate) async fn validate_model(
        self,
        model: &str,
        key: &str,
        effort: Option<&str>,
    ) -> Result<(), LlmError> {
        if matches!(self, Self::VertexExpress | Self::Gemini) {
            return Err(LlmError::Other(
                "Google native profiles require the GenerateContent transport".into(),
            ));
        }
        if self == Self::Anthropic {
            return Err(LlmError::Other(
                "Anthropic requires the native Messages transport".into(),
            ));
        }
        if self == Self::OpenRouter {
            return openrouter::validate_model(&self.provider(), model, key, effort).await;
        }
        if self.is_glm() {
            return if glm::MODELS.contains(&model) {
                Ok(())
            } else {
                Err(LlmError::Other(format!("GLM model {model} is not in the supported function-tool catalog; choose a model from /model.")))
            };
        }
        if self.is_moonshot() {
            moonshot::validate_key(key)?;
            return if moonshot::MODELS.contains(&model) {
                Ok(())
            } else {
                Err(LlmError::Other(format!("Moonshot model {model} is not in the supported Responses function-tool catalog; choose a model from /model.")))
            };
        }
        if let Self::MiniMax(profile) = self {
            profile.validate_key(key)?;
            return if minimax::MODELS.contains(&model) {
                Ok(())
            } else {
                Err(LlmError::Other(format!("MiniMax model {model} is not in the supported function-tool catalog; choose a model from /model.")))
            };
        }
        if self == Self::VercelTokenPass {
            return if vercel::featured(model) {
                Ok(())
            } else {
                Err(LlmError::Other("Not a featured Vercel Token Pass model; choose a full Gateway model ID from /model.".into()))
            };
        }
        if self != Self::CommandCodeGoat {
            return Ok(());
        }
        let provider = self.provider();
        if crate::model_catalog::model_ids_for(&provider)
            .iter()
            .any(|id| id == model)
        {
            return Ok(());
        }
        // Cold cache, or a newly released slug. Never send a prompt to an
        // endpoint unless the provider advertises that this model can use it.
        let models = crate::model_catalog::store_fetch(&provider, key).await?;
        if models.iter().any(|id| id == model) {
            Ok(())
        } else {
            Err(LlmError::Other(format!("Command Code model {model} does not advertise /v1/responses; choose a Responses model from /model")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn opt_in_pins_authenticated_endpoints() {
        for (preset, url, catalog_url, key) in [
            (
                Preset::OpenRouter,
                "https://openrouter.ai/api/v1",
                "https://openrouter.ai/api/v1/models/user",
                "OPENROUTER_API_KEY",
            ),
            (
                Preset::Glm,
                "https://api.z.ai/api/paas/v4",
                "https://api.z.ai/api/paas/v4/models",
                "ZAI_API_KEY",
            ),
            (
                Preset::GlmChina,
                "https://open.bigmodel.cn/api/paas/v4",
                "https://open.bigmodel.cn/api/paas/v4/models",
                "ZHIPU_API_KEY",
            ),
            (
                Preset::Moonshot,
                "https://api.moonshot.ai/v1",
                "https://api.moonshot.ai/v1/models",
                "MOONSHOT_API_KEY",
            ),
            (
                Preset::MoonshotChina,
                "https://api.moonshot.cn/v1",
                "https://api.moonshot.cn/v1/models",
                "MOONSHOT_CN_API_KEY",
            ),
            (
                Preset::OpenAi,
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/models",
                "OPENAI_API_KEY",
            ),
            (
                Preset::DeepSeek,
                "https://api.deepseek.com",
                "https://api.deepseek.com/models",
                "DEEPSEEK_API_KEY",
            ),
            (
                Preset::OpenCodeGo,
                "https://opencode.ai/inference/go/openai/v1",
                "https://opencode.ai/inference/go/v1/models",
                "OPENCODE_API_KEY",
            ),
            (
                Preset::VercelTokenPass,
                "https://ai-gateway.vercel.sh/v1",
                "https://ai-gateway.vercel.sh/v1/models",
                "AI_GATEWAY_API_KEY",
            ),
            (
                Preset::CommandCodeGoat,
                "https://api.commandcode.ai/provider/v1",
                "https://api.commandcode.ai/provider/v1/models",
                "CMD_API_KEY",
            ),
        ] {
            let id = preset.id();
            let config = json!({"providers":[{"builtin":id}]});
            let p = super::super::parse_first_provider(&config.to_string()).unwrap();
            assert_eq!(p.preset, Some(preset));
            assert_eq!(p.resolved_base_url(), url);
            assert_eq!(p.required_api_key_env(), Some(key));
            let request = p.new_request("fixture", "models").build().unwrap();
            assert_eq!(request.url().as_str(), catalog_url);
            if preset.public_catalog() {
                assert!(!request.headers().contains_key("Authorization"));
            } else {
                assert_eq!(request.headers()["Authorization"], "Bearer fixture");
            }
            assert!(p.cache_key().contains('/'));
            let custom = json!({"providers":[{"id":id,"base_url":"http://local.invalid","reasoning_efforts":[]}]});
            assert_ne!(
                p.cache_key(),
                super::super::parse_first_provider(&custom.to_string())
                    .unwrap()
                    .cache_key()
            );
            assert!(super::super::api_key_envs().iter().any(|k| k == key));
            let override_url =
                json!({"providers":[{"builtin":id,"base_url":"https://other.invalid"}]});
            assert!(super::super::parse_first_provider(&override_url.to_string()).is_err());
        }
    }

    #[test]
    fn go_efforts_follow_the_exact_catalog_record_not_native_deepseek() {
        let parse = |reasoning: Value| {
            let mut item = json!({
                "id": "deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash 1214", "type": "chat",
                "capabilities": { "tools": {"supported": true}, "reasoning": reasoning }
            });
            assert!(Preset::OpenCodeGo.normalize_model(&mut item));
            crate::model_catalog::CatalogEntry::from_json_value(item).unwrap()
        };
        let entry = parse(json!({"supported": true, "effort": ["low", "high", "max"]}));
        assert_eq!(
            entry.reasoning_efforts.as_ref().unwrap(),
            &["low", "high", "max"]
        );
        assert_eq!(entry.name.as_deref(), Some("DeepSeek V4.1 Flash 1214"));
        // A cache restart preserves the capabilities and display name.
        let cached = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            serde_json::from_value::<crate::model_catalog::CatalogEntry>(cached).unwrap(),
            entry
        );
        let legacy: crate::model_catalog::CatalogEntry =
            serde_json::from_value(json!({"id": "old"})).unwrap();
        assert!(legacy.reasoning_efforts.is_none() && legacy.name.is_none());
        for unsupported in [
            json!({"supported": true}),
            json!({"supported": true, "toggle": true}),
            json!({"supported": false, "effort": ["high"]}),
        ] {
            assert!(parse(unsupported).reasoning_efforts == Some(Vec::new()));
        }
        for partial in [Value::Null, json!({"supported": true, "effort": "high"})] {
            assert!(parse(partial).reasoning_efforts.is_none());
        }
        assert_eq!(
            parse(json!({"supported":true,"effort":["max", null, "", "max"]}))
                .reasoning_efforts
                .unwrap(),
            ["max"]
        );
    }

    #[test]
    fn normalize_only_models_usable_via_responses() {
        let go = Preset::OpenCodeGo;
        let mut chat = json!({"id":"kimi-k3","type":"chat","limit":{"context":42000},"capabilities":{"tools":{"supported":true}}});
        assert!(go.normalize_model(&mut chat));
        assert_eq!(chat["context_window"], 42000);
        assert!(!go.normalize_model(&mut json!({"id":"embed","type":"embedding"})));
        assert!(!go.normalize_model(
            &mut json!({"type":"chat", "capabilities":{"tools":{"supported":false}}})
        ));
        assert!(!go.normalize_model(&mut json!({"type":"chat"})));
        let goat = Preset::CommandCodeGoat;
        let mut model = json!({"id":"provider/slug","supported_endpoints":["/chat/completions","/responses"],"context_length":17000});
        assert!(goat.normalize_model(&mut model));
        assert_eq!(model["context_window"], 17000);
        for mut other in [
            json!({"supported_endpoints":["/messages"]}),
            json!({"supported_endpoints":[]}),
            json!({}),
        ] {
            assert!(!goat.normalize_model(&mut other));
        }
        assert!(Preset::DeepSeek.supports_web_search("deepseek-v4-pro"));
        assert!(!Preset::DeepSeek.supports_web_search("deepseek-flash"));
        assert!(!go.supports_web_search("kimi-k3"));
        assert!(!goat.supports_web_search("deepseek/deepseek-v4-pro"));
    }
}
