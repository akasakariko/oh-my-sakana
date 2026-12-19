//! Discover locally installed Ollama models without touching accounts or inference.
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use futures::{stream, StreamExt, TryStreamExt};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

use crate::client::LlmError;
use crate::constants::llm_api::LIST_MODELS_TIMEOUT;
use crate::model_catalog::{CatalogEntry, ModelMetadata};

const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
const DETAIL_CONCURRENCY: usize = 6;

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .expect("Ollama metadata HTTP client")
});

#[derive(Deserialize)]
struct Tags {
    models: Vec<Tag>,
}

#[derive(Deserialize)]
struct Tag {
    #[serde(default)]
    name: String,
    #[serde(default)]
    model: String,
    #[serde(flatten)]
    remote: RemoteFields,
}

#[derive(Deserialize)]
struct Show {
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    thinking: Option<Thinking>,
    // An architectural maximum in model_info is not the daemon's configured
    // context. Ollama reports the latter separately when it can be determined.
    #[serde(default)]
    serving_context_length: Option<u64>,
    #[serde(flatten)]
    remote: RemoteFields,
}

#[derive(Deserialize)]
struct Thinking {
    #[serde(default)]
    values: Vec<Value>,
    #[serde(default)]
    default: Value,
}

#[derive(Deserialize)]
struct RemoteFields {
    #[serde(default)]
    remote_model: String,
    #[serde(default)]
    remote_host: String,
}

impl RemoteFields {
    const fn is_remote(&self) -> bool {
        !self.remote_model.is_empty() || !self.remote_host.is_empty()
    }
}

/// A catalog ID is not a URL, a digest, a source suffix or a path to normalize.
/// Keep namespace and quantization tags exactly as the selected daemon lists them.
fn local_id(id: &str) -> bool {
    let ends = id.to_ascii_lowercase();
    !ends.ends_with(":cloud")
        && !ends.ends_with("-cloud")
        && !ends.ends_with(":local")
        && id.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
        })
}

impl Tags {
    fn installed(&self) -> impl Iterator<Item = &str> {
        let mut seen = HashSet::new();
        self.models.iter().filter_map(move |tag| {
            let id = if tag.model.is_empty() {
                &tag.name
            } else {
                &tag.model
            };
            // Both are normally the same. Never reinterpret a legacy cloud
            // spelling as local just because the other field looks harmless.
            (!tag.remote.is_remote()
                && local_id(id)
                && (tag.name.is_empty() || local_id(&tag.name))
                && seen.insert(id))
            .then_some(id.as_str())
        })
    }
}

impl Show {
    fn entry(&self, model: &str) -> Option<CatalogEntry> {
        let has = |capability| self.capabilities.iter().any(|c| c == capability);
        if self.remote.is_remote() || !has("completion") || !has("tools") {
            return None;
        }
        let mut levels = Vec::<String>::new();
        let default_effort =
            self.thinking
                .as_ref()
                .filter(|_| has("thinking"))
                .and_then(|thinking| {
                    for value in &thinking.values {
                        if let Some(level) = value.as_str().filter(|level| {
                            !level.is_empty()
                                && level
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                        }) {
                            if !levels.iter().any(|l| l == level) {
                                levels.push(level.to_owned());
                            }
                        }
                    }
                    thinking
                        .default
                        .as_str()
                        .filter(|default| levels.iter().any(|level| level == default))
                        .map(str::to_owned)
                });
        Some(CatalogEntry {
            model: ModelMetadata {
                id: model.to_owned(),
                context_window: self.serving_context_length.filter(|&n| n > 0),
                is_representative: None,
                is_preferred: None,
                disabled: false,
            },
            reasoning_efforts: Some(levels),
            default_effort,
            name: None,
        })
    }
}

fn metadata_url(base: &str, path: &str) -> Result<String, LlmError> {
    let origin = base.strip_suffix("/v1").ok_or_else(|| {
        LlmError::Other("Expected a validated Ollama endpoint with a /v1 suffix.".into())
    })?;
    Ok(format!("{origin}/api/{path}"))
}

fn metadata_transport(error: reqwest::Error) -> LlmError {
    LlmError::Transport(format!(
        "Ollama metadata request failed. Check that the configured Ollama server is running: {}",
        error.without_url()
    ))
}

async fn response(request: RequestBuilder) -> Result<Response, LlmError> {
    request.send().await.map_err(metadata_transport)
}

async fn decode<T: DeserializeOwned>(mut response: Response) -> Result<T, LlmError> {
    let status = response.status();
    if !status.is_success() {
        return Err(LlmError::from_http_status(
            status.as_u16(),
            "Ollama metadata unavailable; use a current Ollama server with local model support."
                .into(),
            None,
        ));
    }
    let oversized = || LlmError::Other("Ollama model metadata exceeded the size limit.".into());
    if response
        .content_length()
        .is_some_and(|len| len > MAX_METADATA_BYTES as u64)
    {
        return Err(oversized());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(metadata_transport)? {
        if chunk.len() > MAX_METADATA_BYTES - body.len() {
            return Err(oversized());
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|e| LlmError::Other(format!("Invalid Ollama model metadata: {e}")))
}

async fn tags(base: &str) -> Result<Tags, LlmError> {
    decode(response(HTTP.get(metadata_url(base, "tags")?)).await?).await
}

// Detach names from the tags response before creating concurrent futures.
// A borrowed iterator cannot satisfy the Send bound of the CLI's spawned tasks.
async fn installed_ids(base: &str) -> Result<Vec<String>, LlmError> {
    Ok(tags(base).await?.installed().map(str::to_owned).collect())
}

async fn model_entry(
    request: RequestBuilder,
    model: String,
) -> Result<Option<CatalogEntry>, LlmError> {
    // :local also protects against a tag being replaced by a remote alias
    // after /api/tags. Never retry with an unqualified Ollama model name.
    let response = response(request.json(&json!({"model": format!("{model}:local")}))).await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    Ok(decode::<Show>(response).await?.entry(&model))
}

pub(in crate::providers) async fn catalog(base: &str) -> Result<Vec<CatalogEntry>, LlmError> {
    tokio::time::timeout(LIST_MODELS_TIMEOUT, async {
        let ids = installed_ids(base).await?;
        let show_url = metadata_url(base, "show")?;
        stream::iter(
            ids.into_iter()
                .map(move |id| model_entry(HTTP.post(&show_url), id)),
        )
        .buffered(DETAIL_CONCURRENCY)
        .try_filter_map(|entry| async move { Ok(entry) })
        .try_collect()
        .await
    })
    .await
    .map_err(|_| LlmError::Other("Timed out checking locally installed Ollama models.".into()))?
}

pub(in crate::providers) async fn validate_model(
    base: &str,
    model: &str,
    effort: Option<&str>,
) -> Result<(), LlmError> {
    let installed = if local_id(model) {
        tags(base).await?.installed().any(|id| id == model)
    } else {
        false
    };
    if !installed {
        return Err(LlmError::Other(
            "Select an exact model ID installed locally on this Ollama server; cloud models are not supported."
                .into(),
        ));
    }
    let entry = model_entry(HTTP.post(metadata_url(base, "show")?), model.to_owned())
        .await?
        .ok_or_else(|| {
            LlmError::Other(format!(
                "Ollama model {model} does not advertise local text completion and function tools. Choose a tool-capable model from /model and use a current Ollama server."
            ))
        })?;
    if let Some(level) = effort {
        if !entry
            .reasoning_efforts
            .is_some_and(|levels| levels.iter().any(|l| l == level))
        {
            return Err(LlmError::Other(format!(
                "Ollama model {model} does not advertise reasoning effort {level}; omit the effort or choose a supported level."
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_models_preserve_exact_ids_and_never_admit_cloud_aliases() {
        let tags: Tags = serde_json::from_value(json!({"models": [
            {"model": "registry.example:5000/owner/Model:Q4", "name": "registry.example:5000/owner/Model:Q4"},
            {"name": "older:latest"},
            {"model": "older:latest"},
            {"model": "owner/model:67b-CLOUD"},
            {"model": "owner/model:67b:cloud"},
            {"model": "owner/model:cloud:local"},
            {"model": "owner/model@cloud"},
            {"model": "owner/model", "name": "alias:cloud"},
            {"model": "alias", "remote_host": "https://example.invalid"},
            {"name": "remote-alias", "remote_model": "model"},
            {"model": "owner//model"},
            {"model": "model\nname"}
        ]})).unwrap();
        assert_eq!(
            tags.installed().collect::<Vec<_>>(),
            ["registry.example:5000/owner/Model:Q4", "older:latest"]
        );
    }

    #[test]
    fn uses_only_reported_tool_thinking_and_serving_capabilities() {
        let base = json!({
            "capabilities": ["completion", "tools", "thinking"],
            "thinking": {"values": [true, false, "low", "high", "low", "bad name"], "default": "high"},
            "model_info": {"model.context_length": 131072}
        });
        let decode = |value| {
            serde_json::from_value::<Show>(value)
                .unwrap()
                .entry("owner/local")
        };
        let entry = decode(base.clone()).unwrap();
        assert_eq!(entry.model.context_window, None);
        assert_eq!(entry.reasoning_efforts.unwrap(), ["low", "high"]);
        assert_eq!(entry.default_effort.as_deref(), Some("high"));

        let mut bool_only = base.clone();
        bool_only["thinking"] = json!({"values":[false, true], "default": true});
        bool_only["serving_context_length"] = 4096.into();
        let entry = decode(bool_only).unwrap();
        assert_eq!(entry.reasoning_efforts.unwrap(), Vec::<String>::new());
        assert_eq!(entry.default_effort, None);
        assert_eq!(entry.model.context_window, Some(4096));

        for capabilities in [json!(["completion", "vision"]), json!(["tools"]), json!([])] {
            let mut item = base.clone();
            item["capabilities"] = capabilities;
            assert!(decode(item).is_none());
        }
        for field in ["remote_model", "remote_host"] {
            let mut remote = base.clone();
            remote[field] = "remote".into();
            assert!(decode(remote).is_none());
        }
    }

    #[test]
    fn catalog_and_validation_futures_can_run_on_the_cli_executor() {
        fn require_send<F: std::future::Future + Send>(_: F) {}

        let base = "http://127.0.0.1:11434/v1".to_owned();
        require_send(async { catalog(&base).await });
        require_send(async { validate_model(&base, "owner/local", None).await });
    }

    #[test]
    fn native_metadata_paths_keep_the_same_endpoint() {
        assert_eq!(
            metadata_url("http://127.0.0.1:11434/v1", "show").unwrap(),
            "http://127.0.0.1:11434/api/show"
        );
        assert!(metadata_url("http://127.0.0.1:11434/", "tags").is_err());
        assert!(serde_json::from_value::<Tags>(json!({})).is_err());
        assert!(serde_json::from_value::<Tags>(json!({"models": []})).is_ok());
    }
}
