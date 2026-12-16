//! Loopback authorization and OpenID Connect identity checks.

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};
use reqwest::Url;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{account, http, lock, now, Registration, TokenResponse, RESOURCE, TOKEN_URL};
use crate::constants::login::LOGIN_TIMEOUT;
use crate::credentials;
use crate::login::{read_request, request_line};

const DYNAMIC: &str = "dynamic_agent_client";
const ISSUER: &str = "https://auth.openai.com";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

/// A single pending attempt. No active credentials change until validation succeeds.
pub struct BrowserLogin {
    listener: TcpListener,
    label: String,
    client_id: Option<String>,
    redirect: String,
    verifier: String,
    state: String,
    nonce: String,
    url: Url,
    id_token_hint: Option<String>,
}

fn random() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

impl BrowserLogin {
    /// Bind a fresh loopback port and reuse the host and account registration.
    pub async fn start() -> Result<Self> {
        let label = account()?;
        let (host, saved) = {
            let _lock = lock().await?;
            let host = if let Some(host) = credentials::get("system", "chatgpt-host") {
                host
            } else {
                let host = uuid::Uuid::new_v4().urn().to_string();
                credentials::set("system", "chatgpt-host", &host)?;
                host
            };
            (host, Registration::load(&label)?)
        };
        let client_id = saved.as_ref().map(|r| r.client_id.clone());
        let mut login = Self::bind(label, &host, client_id).await?;
        login.id_token_hint = saved.and_then(|r| r.tokens?.id_token);
        Ok(login)
    }

    async fn bind(label: String, host: &str, client_id: Option<String>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let redirect = format!("http://{}/auth/callback", listener.local_addr()?);
        let verifier = random();
        let state = random();
        let nonce = random();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = Url::parse("https://auth.openai.com/api/accounts/authorize")?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", client_id.as_deref().unwrap_or(DYNAMIC)),
            ("ext_agent_host_id", host),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", SCOPE),
            ("resource", RESOURCE),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ]);
        if client_id.is_none() {
            url.query_pairs_mut()
                .append_pair("agent_name_hint", "Oh My Sakana");
        }
        Ok(Self {
            listener,
            label,
            client_id,
            redirect,
            verifier,
            state,
            nonce,
            url,
            id_token_hint: None,
        })
    }

    /// The fallback link is safe to display without exposing the saved identity.
    pub fn manual_url(&self) -> &Url {
        &self.url
    }

    fn browser_url(&self) -> Url {
        let mut url = self.url.clone();
        if let Some(hint) = &self.id_token_hint {
            url.query_pairs_mut().append_pair("id_token_hint", hint);
        }
        url
    }

    /// Open the authorization page with the selected account hint, when available.
    pub fn open_browser(&self) {
        crate::login::open_browser(self.browser_url().as_str());
    }

    async fn callback(&self) -> Result<(String, String)> {
        loop {
            let (mut stream, _) = self.listener.accept().await?;
            let Ok(Some(request)) =
                timeout(Duration::from_secs(3), read_request(&mut stream)).await
            else {
                continue;
            };
            let callback = request_line(&request)
                .and_then(|(method, path)| (method == "GET").then_some(path))
                .and_then(|path| path.strip_prefix("/auth/callback?"))
                .and_then(|query| serde_urlencoded::from_str::<Callback>(query).ok())
                .filter(|cb| cb.state == self.state);
            let Some(callback) = callback else {
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nInvalid login callback.").await;
                continue;
            };
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nReturn to Oh My Sakana to check sign-in.").await;
            return callback.grant(self.client_id.as_deref());
        }
    }

    /// Wait for consent, verify the signed identity and persist the grant.
    pub async fn finish(self) -> Result<()> {
        let (code, client_id) = timeout(LOGIN_TIMEOUT, self.callback())
            .await
            .context("ChatGPT login timed out")??;
        let client = http()?;
        let response = client
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect),
                ("resource", RESOURCE),
            ])
            .send()
            .await?;
        ensure!(
            response.status().is_success(),
            "ChatGPT authorization failed ({}), start login again",
            response.status()
        );
        let grant: TokenResponse = response.json().await?;
        let keys: JwkSet = client
            .get("https://auth.openai.com/.well-known/jwks.json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let subject = verify(
            grant
                .id_token
                .as_deref()
                .context("missing OpenAI ID token")?,
            &keys,
            &client_id,
            &self.nonce,
        )?;
        let tokens = grant.tokens(None, now())?;

        // Another login may have finished while the browser was open.
        let _lock = lock().await?;
        if let Some(saved) = Registration::load(&self.label)? {
            ensure!(
                saved.client_id == client_id && saved.subject == subject,
                "different ChatGPT account, select another SAKANA_CHATGPT_ACCOUNT"
            );
        }
        Registration {
            client_id,
            subject,
            tokens: Some(tokens),
        }
        .save(&self.label)
    }
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    client_id: Option<String>,
    error: Option<String>,
}

impl Callback {
    fn grant(self, expected: Option<&str>) -> Result<(String, String)> {
        ensure!(
            self.error.is_none(),
            "ChatGPT authorization denied or cancelled"
        );
        let code = self
            .code
            .filter(|s| !s.is_empty())
            .context("missing authorization code")?;
        let issued = self
            .client_id
            .as_deref()
            .or(expected)
            .context("missing issued client ID")?;
        ensure!(
            !issued.is_empty() && issued != DYNAMIC && expected.is_none_or(|id| id == issued),
            "invalid or mismatched ChatGPT client ID"
        );
        Ok((code, issued.to_owned()))
    }
}

fn verify(id_token: &str, keys: &JwkSet, client_id: &str, nonce: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Claims {
        sub: String,
        nonce: String,
    }
    let header = decode_header(id_token)?;
    let key = header
        .kid
        .as_deref()
        .and_then(|kid| keys.find(kid))
        .context("unknown OpenAI signing key")?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
    validation.set_issuer(&[ISSUER]);
    validation.set_audience(&[client_id]);
    validation.leeway = 0;
    let claims = decode::<Claims>(id_token, &DecodingKey::from_jwk(key)?, &validation)?.claims;
    ensure!(
        claims.nonce == nonce && !claims.sub.is_empty(),
        "invalid OpenAI identity or nonce"
    );
    Ok(claims.sub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn loopback_binds_the_grant_to_this_attempt_and_issued_client() {
        let login = BrowserLogin::bind("default".into(), "host", None)
            .await
            .unwrap();
        let params: HashMap<_, _> = login.url.query_pairs().collect();
        assert_eq!(params["client_id"], DYNAMIC);
        assert_eq!(params["agent_name_hint"], "Oh My Sakana");
        assert_eq!(params["ext_agent_host_id"], "host");
        assert_eq!(params["resource"], RESOURCE);
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(
            params["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(login.verifier.as_bytes()))
        );
        assert!(!params.contains_key("code_verifier"));
        assert!(login.redirect.starts_with("http://127.0.0.1:"));
        let browser = async {
            let client = http().unwrap();
            for (state, status) in [("wrong", 400), (login.state.as_str(), 200)] {
                let response = client
                    .get(&login.redirect)
                    .query(&[("state", state), ("code", "a+b"), ("client_id", "issued")])
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), status);
            }
        };
        let (grant, ()) = tokio::join!(login.callback(), browser);
        assert_eq!(grant.unwrap(), ("a+b".into(), "issued".into()));
        let mut returning = BrowserLogin::bind("default".into(), "host", Some("issued".into()))
            .await
            .unwrap();
        returning.id_token_hint = Some("verified".into());
        assert!(!returning.manual_url().as_str().contains("verified"));
        let browser_url = returning.browser_url();
        let params: HashMap<_, _> = browser_url.query_pairs().collect();
        assert_eq!(params["id_token_hint"], "verified");
        assert_eq!(params["client_id"], "issued");
        assert!(!params.contains_key("agent_name_hint"));
        assert_ne!(login.nonce, returning.nonce);
        assert_ne!(login.state, returning.state);
    }

    #[test]
    fn callback_never_exchanges_denied_incomplete_or_swapped_grants() {
        let grant = |query: &str, expected| {
            serde_urlencoded::from_str::<Callback>(query)
                .unwrap()
                .grant(expected)
        };
        assert!(grant("state=s&code=c", None).is_err());
        assert!(grant("state=s&code=c&client_id=dynamic_agent_client", None).is_err());
        assert!(grant("state=s&code=c&client_id=other", Some("issued")).is_err());
        assert!(grant("state=s&code=c&error=access_denied", Some("issued")).is_err());
        assert_eq!(grant("state=s&code=c", Some("issued")).unwrap().1, "issued");
    }
}
