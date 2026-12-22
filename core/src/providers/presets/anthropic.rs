//! The native Models API is account and endpoint scoped. Disk entries are
//! display hints, not permission to send a prompt.
use std::collections::BTreeSet;

use anyhow::{ensure, Context};
use reqwest::header::HeaderValue;
use serde_json::Value;

use crate::client::LlmError;
use crate::constants::llm_api::LIST_MODELS_TIMEOUT;
use crate::model_catalog::CatalogEntry;
use crate::providers::{Preset, Provider};

pub const OFFICIAL: &str = "https://api.anthropic.com/v1";
pub const GATEWAY_KEY: &str = "OMS_ANTHROPIC_GATEWAY_API_KEY";
pub const KEY_ENDPOINT: &str = "OMS_ANTHROPIC_GATEWAY_KEY_ENDPOINT";
pub const VERSION: &str = "2023-06-01";
const MAX_OUTPUT: u32 = 8192;

pub fn gateway(entry: &Value) -> anyhow::Result<Provider> {
    ensure!(
        entry.as_object().is_some_and(|o| o.len() == 2),
        "anthropic-gateway requires only builtin and base_url"
    );
    let raw = entry["base_url"]
        .as_str()
        .context("missing Anthropic gateway base_url")?;
    // Require one canonical spelling so a user can bind a key to the exact path.
    let url = reqwest::Url::parse(raw)
        .ok()
        .context("invalid Anthropic gateway base_url")?;
    ensure!(url.scheme() == "https" && url.host_str().is_some()
        && url.username().is_empty() && url.password().is_none()
        && url.query().is_none() && url.fragment().is_none()
        && raw == url.as_str().trim_end_matches('/') && raw != OFFICIAL,
        "supply a canonical, non-official HTTPS gateway base URL without user info, trailing slash, query or fragment");
    let mut p = Preset::Anthropic.provider();
    p.id = "anthropic-gateway".into();
    p.base_url = raw.into();
    p.env_keys.api_key = Some(GATEWAY_KEY.into());
    Ok(p)
}

fn invalid() -> LlmError {
    LlmError::Other("Invalid or oversized Anthropic model catalog".into())
}

fn record(v: &Value, gateway: bool) -> Option<CatalogEntry> {
    let id = v["id"].as_str()?;
    // Anthropic documents client function tools on its current Claude lines.
    // A compatible gateway can restrict tools independently; its own model
    // row must positively authorize client tools. Never interpret server-tool
    // flags, a Claude-looking name, or a truthy string as that promise.
    let client_tools = v.pointer("/capabilities/tools/supported");
    let tools_unavailable = if gateway {
        client_tools.and_then(Value::as_bool) != Some(true)
    } else {
        client_tools.is_some_and(|v| v.as_bool() != Some(true))
    };
    if v["type"] != "model"
        || tools_unavailable
        || !matches!(
            v["line"].as_str()?,
            "opus" | "sonnet" | "haiku" | "fable" | "mythos"
        )
        || !matches!(v["lifecycle"].as_str()?, "active" | "deprecated")
        || id.is_empty()
        || id.len() > 256
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return None;
    }
    let window = v["max_input_tokens"].as_u64().filter(|n| *n > 0)?;
    let output = u32::try_from(v["max_tokens"].as_u64()?.min(u64::from(MAX_OUTPUT)))
        .ok()
        .filter(|n| *n > 0)?;
    let thinking = &v["capabilities"]["thinking"];
    let supported = thinking["supported"].as_bool()?;
    let mut modes = Vec::new();
    if supported {
        for (name, usable) in [
            ("adaptive", true),
            ("enabled", output > 1024),
            ("disabled", true),
        ] {
            if usable && thinking["types"][name]["supported"] == true {
                modes.push(name);
            }
        }
    }
    let mut entry = CatalogEntry::from_json_value(serde_json::json!({
        "id":id, "display_name":v["display_name"], "context_window":window, "reasoning_efforts":modes,
        // Preserve the server default unless the user explicitly selects a mode.
    })).ok()?;
    entry.anthropic_output = Some(output);
    Some(entry)
}

/// Only an explicit binding may read this catalog; never copy an ambient
/// OpenAI/Anthropic key. Use the same credential for catalog and inference.
pub async fn list(p: &Provider, key: &str) -> Result<Vec<CatalogEntry>, LlmError> {
    let base = p.login_endpoint().map_err(|_| invalid())?;
    if !p.is_anthropic()
        || (!p.anthropic_gateway() && base != OFFICIAL)
        || !base.starts_with("https://")
        || key.is_empty()
        || p.api_key().as_deref() != Some(key)
    {
        return Err(LlmError::Other(
            "Anthropic requires a key bound to this exact endpoint".into(),
        ));
    }
    let mut secret = HeaderValue::from_str(key).map_err(|_| invalid())?;
    secret.set_sensitive(true);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| invalid())?;
    let mut rows = Vec::new();
    let mut ids = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut cursor: Option<String> = None;
    // Fail on truncation rather than silently treating omitted models as retired.
    for _ in 0..16 {
        let mut req = client
            .get(format!("{base}/models"))
            .header("x-api-key", secret.clone())
            .header("anthropic-version", VERSION)
            .query(&[("limit", "100")])
            .timeout(LIST_MODELS_TIMEOUT);
        if let Some(c) = &cursor {
            req = req.query(&[("after_id", c)]);
        }
        let mut resp = req
            .send()
            .await
            .map_err(|_| LlmError::Transport("Anthropic model lookup failed".into()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(LlmError::from_http_status(
                status.as_u16(),
                "Anthropic model lookup refused".into(),
                None,
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|_| invalid())? {
            if chunk.len() > 1024 * 1024 - bytes.len() {
                return Err(invalid());
            }
            bytes.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let data = body["data"]
            .as_array()
            .filter(|d| d.len() <= 100)
            .ok_or_else(invalid)?;
        for row in data.iter().filter_map(|v| record(v, p.anthropic_gateway())) {
            if row.model.id.contains(key) || row.name.as_deref().is_some_and(|n| n.contains(key)) {
                return Err(invalid());
            }
            if !ids.insert(row.model.id.clone()) {
                return Err(invalid());
            }
            rows.push(row);
        }
        if !body["has_more"].as_bool().ok_or_else(invalid)? {
            return Ok(rows);
        }
        let last = body["last_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256 && !s.contains(key))
            .ok_or_else(invalid)?;
        if data.last().and_then(|v| v["id"].as_str()) != Some(last) || !seen.insert(last.to_owned())
        {
            return Err(invalid());
        }
        cursor = Some(last.to_owned());
    }
    Err(invalid())
}

pub async fn options(
    p: &Provider,
    key: &str,
    model: &str,
    mode: Option<&str>,
) -> Result<(u32, Option<String>), LlmError> {
    let lookup = || {
        crate::model_catalog::with_live_model(p, key, model, |entry| {
            let row = entry.ok_or_else(|| LlmError::Other("Anthropic model not listed for this key with known coding capabilities; choose /model".into()))?;
            if mode.is_some_and(|s| {
                !row.reasoning_efforts
                    .as_ref()
                    .is_some_and(|modes| modes.iter().any(|m| m == s))
            }) {
                return Err(LlmError::Other(
                    "Anthropic model does not advertise the selected thinking mode".into(),
                ));
            }
            Ok((
                row.anthropic_output.ok_or_else(invalid)?,
                mode.map(str::to_owned),
            ))
        })
    };
    if let Some(v) = lookup() {
        return v;
    }
    crate::model_catalog::store_fetch(p, key).await?;
    lookup().ok_or_else(invalid)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn gateway_is_canonical_and_never_uses_official_ambient_settings() {
        let configured =
            |base: &str| gateway(&json!({"builtin":"anthropic-gateway","base_url":base}));
        let gateway = configured("https://example.invalid/tenant/v1").unwrap();
        assert!(gateway.anthropic_gateway());
        assert_eq!(gateway.required_api_key_env(), Some(GATEWAY_KEY));
        assert_eq!(gateway.cache_key(), "builtin/anthropic-gateway");
        for bad in [
            OFFICIAL,
            "http://example.invalid/v1",
            "https://example.invalid/v1/",
            "https://example.invalid/v1?secret=omitted",
            "https://example.invalid/v1#fragment",
            "https://user@example.invalid/v1",
            "https://example.invalid/other/../v1",
        ] {
            assert!(configured(bad).is_err());
        }
    }
    #[test]
    fn capabilities_require_exact_live_fields_and_respect_output_limit() {
        let row = json!({"type":"model","id":"verbatim-model","line":"sonnet","lifecycle":"active",
            "max_input_tokens":14000,"max_tokens":1024,"capabilities":{"thinking":{"supported":true,
            "types":{"adaptive":{"supported":true},"enabled":{"supported":true},"disabled":{"supported":false}}}}});
        assert!(record(&row, true).is_none());
        for unsupported in [Value::Null, json!(false), json!("true"), json!(1)] {
            let mut gateway = row.clone();
            gateway["capabilities"]["tools"] = json!({"supported":unsupported});
            assert!(record(&gateway, true).is_none());
        }
        let mut enabled = row.clone();
        enabled["capabilities"]["tools"] = json!({"supported":true});
        assert!(record(&enabled, true).is_some());
        let entry = record(&row, false).unwrap();
        assert_eq!(entry.anthropic_output, Some(1024));
        assert_eq!(entry.reasoning_efforts.unwrap(), ["adaptive"]);
        for (key, bad) in [
            ("line", json!("embedding")),
            ("lifecycle", json!("retired")),
            ("max_tokens", json!(0)),
            ("id", json!("new/path")),
            ("capabilities", Value::Null),
        ] {
            let mut r = row.clone();
            r[key] = bad;
            assert!(record(&r, false).is_none(), "{key}");
        }
        let mut plain = row;
        plain["capabilities"]["thinking"] = json!({"supported":false});
        assert!(record(&plain, false)
            .unwrap()
            .reasoning_efforts
            .unwrap()
            .is_empty());
    }
}
