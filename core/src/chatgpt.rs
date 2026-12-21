//! Sign in with ChatGPT for open-source clients. Only the fixed OpenAI endpoints
//! below may receive credentials. The CLI never handles a bearer token.

mod login;
mod models;

pub use models::display_name;
pub(crate) use models::{default_effort, list_models, reasoning_efforts};

use std::fs::File;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};

use crate::credentials;

pub use login::BrowserLogin;

pub(crate) const RESOURCE: &str = "https://api.openai.com/v1";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const LOGIN_REQUIRED: &str = "sign in with `oms login chatgpt`";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const REFRESH_LIFETIME: i64 = 30 * 24 * 60 * 60;

/// Local label for the selected ChatGPT account or workspace.
pub fn account() -> Result<String> {
    let label = std::env::var("SAKANA_CHATGPT_ACCOUNT").unwrap_or_else(|_| "default".into());
    ensure!(
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "SAKANA_CHATGPT_ACCOUNT must contain only letters, digits, '-' or '_'"
    );
    Ok(label)
}

fn http() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?)
}

// Re-read under an OS lock. A refresh token can only be used once, including
// when discovery, inference, and another CLI process race to renew it.
async fn lock() -> Result<File> {
    let file = tokio::task::spawn_blocking(|| -> Result<File> {
        let dir = crate::project_config::global_config_dir().context("no Sakana home directory")?;
        std::fs::create_dir_all(&dir)?;
        Ok(File::options()
            .create(true)
            .read(true) // Windows cannot lock an append-only handle.
            .append(true)
            .open(dir.join("chatgpt.lock"))?)
    })
    .await??;
    // Dropping a pending login must also stop waiting for the lock. A blocking
    // file.lock() would keep a worker alive until the other process releases it.
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Registration {
    client_id: String,
    subject: String,
    tokens: Option<Tokens>,
}

impl Registration {
    fn load(label: &str) -> Result<Option<Self>> {
        credentials::get("system", &format!("chatgpt-account-{label}"))
            .map(|blob| serde_json::from_str(&blob).context("invalid ChatGPT registration"))
            .transpose()
    }

    fn save(&self, label: &str) -> Result<()> {
        credentials::set(
            "system",
            &format!("chatgpt-account-{label}"),
            &serde_json::to_string(self)?,
        )?;
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    id_token: Option<String>,
    expires_at: i64,
    refresh_expires_at: i64,
    scope: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    id_token: Option<String>,
    token_type: String,
    expires_in: i64,
    scope: Option<String>,
}

impl TokenResponse {
    fn tokens(self, previous: Option<&Tokens>, now: i64) -> Result<Tokens> {
        let scope = self
            .scope
            .or_else(|| previous.map(|tokens| tokens.scope.clone()))
            .unwrap_or_default();
        ensure!(
            scope.split_ascii_whitespace().any(|s| s == PLAN_SCOPE),
            "ChatGPT plan usage was not granted. Enable it in ChatGPT and {LOGIN_REQUIRED}"
        );
        ensure!(
            self.token_type.eq_ignore_ascii_case("bearer")
                && self.expires_in > 0
                && !self.access_token.is_empty()
                && !self.refresh_token.is_empty(),
            "invalid OpenAI token response"
        );
        Ok(Tokens {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            // Only the ID token verified during browser sign-in is a login hint.
            id_token: previous.map_or(self.id_token, |t| t.id_token.clone()),
            expires_at: now
                .checked_add(self.expires_in)
                .context("invalid token lifetime")?,
            refresh_expires_at: now + REFRESH_LIFETIME,
            scope,
        })
    }
}

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Check the selected registration without refreshing or exposing its tokens.
pub fn check() -> Result<()> {
    let tokens = Registration::load(&account()?)?
        .and_then(|r| r.tokens)
        .context(LOGIN_REQUIRED)?;
    ensure!(
        tokens.refresh_expires_at > now(),
        "ChatGPT session expired, {LOGIN_REQUIRED}"
    );
    Ok(())
}

async fn rejected(response: Response) -> bool {
    let error = response
        .json::<serde_json::Value>()
        .await
        .unwrap_or_default();
    let code = error["error"]
        .as_str()
        .or_else(|| error["error"]["code"].as_str());
    matches!(
        code,
        Some(
            "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
        )
    )
}

pub(crate) async fn authorize(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::RequestBuilder, crate::client::LlmError> {
    // Preserve inference's existing non-retryable authorization errors.
    authorize_request(request)
        .await
        .map_err(|err| crate::client::LlmError::Other(err.to_string()))
}

async fn authorize_request(request: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder> {
    Ok(request.bearer_auth(access_token().await?))
}

/// Mark an interrupted token exchange without classifying rejection, a bad
/// response, or persistence failures as transport errors. Only discovery
/// consumes this marker; inference must not start retrying token exchanges.
#[derive(Debug)]
struct RefreshTransport(reqwest::Error);

impl std::fmt::Display for RefreshTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for RefreshTransport {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn refresh_send_error(error: reqwest::Error) -> anyhow::Error {
    use std::error::Error as _;
    use std::io::{Error as IoError, ErrorKind};

    let interrupted = error.is_request()
        && (error.is_timeout()
            || std::iter::successors(error.source(), |&source| source.source())
                .filter_map(|source| source.downcast_ref::<IoError>())
                .any(|cause| {
                    matches!(
                        cause.kind(),
                        ErrorKind::BrokenPipe
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::ConnectionRefused
                            | ErrorKind::ConnectionReset
                            | ErrorKind::HostUnreachable
                            | ErrorKind::NetworkDown
                            | ErrorKind::NetworkUnreachable
                            | ErrorKind::NotConnected
                    )
                }));
    if interrupted {
        RefreshTransport(error).into()
    } else {
        error.into()
    }
}

async fn access_token() -> Result<String> {
    let label = account()?;
    let guard = lock().await?;
    let mut registration = Registration::load(&label)?.context(LOGIN_REQUIRED)?;
    let tokens = registration.tokens.take().context(LOGIN_REQUIRED)?;
    let now = now();
    if tokens.expires_at > now + 60 {
        return Ok(tokens.access_token);
    }
    if tokens.refresh_expires_at <= now {
        registration.save(&label)?;
        bail!("ChatGPT session expired, {LOGIN_REQUIRED}");
    }
    finish_refresh(guard, async move {
        let request = http()?.post(TOKEN_URL);
        registration.tokens = refresh(request, &registration.client_id, &tokens, now).await?;
        registration.save(&label)?;
        Ok(registration.tokens.context(LOGIN_REQUIRED)?.access_token)
    })
    .await
}

// A refresh can consume the single-use token before its response arrives.
// Cancelling the caller may stop waiting, but the exchange must keep the
// lock until the replacement is saved. Lock acquisition stays cancellable.
async fn finish_refresh<F>(guard: File, exchange: F) -> Result<String>
where
    F: std::future::Future<Output = Result<String>> + Send + 'static,
{
    // Normal runtime shutdown joins blocking work but drops async tasks.
    // Drive this bounded exchange on its own I/O driver so quitting the
    // caller cannot tear down the connection before the save.
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(exchange);
        // A blocking DNS lookup can outlive the HTTP timeout. Once the
        // exchange and save have finished it must not hold up the caller.
        runtime.shutdown_background();
        result
    })
    .await?
}

// None is a confirmed invalidation. A transient error must leave the vault alone.
async fn refresh(
    request: reqwest::RequestBuilder,
    client_id: &str,
    tokens: &Tokens,
    now: i64,
) -> Result<Option<Tokens>> {
    let response = request
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", &tokens.refresh_token),
            ("resource", RESOURCE),
        ])
        .send()
        .await
        .map_err(refresh_send_error)?;
    let status = response.status();
    if !status.is_success() {
        if status.is_client_error() && rejected(response).await {
            return Ok(None);
        }
        bail!("ChatGPT token refresh failed ({status})");
    }
    let replacement = response
        .json::<TokenResponse>()
        .await?
        .tokens(Some(tokens), now)?;
    Ok(Some(replacement))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn cancelling_the_waiter_keeps_the_refresh_locked_until_saved() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let guard = file.reopen().unwrap();
        guard.lock().unwrap();
        let (respond, response) = tokio::sync::oneshot::channel();
        let (save, saved) = tokio::sync::oneshot::channel();
        let (started, consumed) = tokio::sync::oneshot::channel();
        runtime.block_on(async {
            let waiter = finish_refresh(guard, async move {
                started.send(()).unwrap();
                save.send(response.await?).unwrap();
                Ok(String::new())
            });
            tokio::pin!(waiter);
            assert!(futures::poll!(&mut waiter).is_pending());
            consumed.await.unwrap();
        });
        assert!(matches!(
            file.as_file().try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        respond.send("replacement").unwrap();
        // The caller has cancelled and the CLI exits without polling again.
        drop(runtime);
        assert_eq!(saved.blocking_recv().unwrap(), "replacement");
        file.as_file().try_lock().unwrap();
    }

    #[tokio::test]
    async fn refresh_timeout_does_not_wait_for_a_blocking_resolver() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let guard = file.reopen().unwrap();
        guard.lock().unwrap();
        let (release, blocked) = tokio::sync::oneshot::channel::<()>();
        let exchange = finish_refresh(guard, async move {
            let (started, resolving) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = blocked.blocking_recv();
            });
            resolving.await?;
            bail!("request timed out")
        });
        let result = tokio::time::timeout(Duration::from_secs(3), exchange).await;
        drop(release);
        assert_eq!(
            result.unwrap().unwrap_err().to_string(),
            "request timed out"
        );
        file.as_file().try_lock().unwrap();
    }

    #[tokio::test]
    async fn refresh_distinguishes_send_timeout_from_invalid_response() {
        let server = MockServer::start().await;
        let old = Tokens {
            access_token: "previous".into(),
            refresh_token: "previous-refresh".into(),
            id_token: None,
            expires_at: 0,
            refresh_expires_at: 1000,
            scope: PLAN_SCOPE.into(),
        };
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(1)))
            .mount(&server)
            .await;
        let client = http().unwrap();
        let request = client
            .post(server.uri())
            .timeout(Duration::from_millis(100));
        assert!(matches!(
            refresh(request, "fixture", &old, 100).await,
            Err(error) if error.is::<RefreshTransport>()
        ));
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not JSON"))
            .mount(&server)
            .await;
        assert!(matches!(
            refresh(client.post(server.uri()), "fixture", &old, 100).await,
            Err(error) if !error.is::<RefreshTransport>()
        ));
    }

    #[tokio::test]
    async fn refresh_rotates_the_pair_and_distinguishes_revocation_from_outages() {
        let server = MockServer::start().await;
        let grant = serde_json::json!({
            "token_type": "Bearer", "access_token": "new", "refresh_token": "replacement", "expires_in": 3600
        });
        let missing_scope: TokenResponse = serde_json::from_value(grant.clone()).unwrap();
        assert!(missing_scope.tokens(None, 0).is_err());
        let old = Tokens {
            access_token: "expired".into(),
            refresh_token: "previous".into(),
            id_token: Some("verified".into()),
            expires_at: 0,
            refresh_expires_at: 1000,
            scope: PLAN_SCOPE.into(),
        };
        let client = http().unwrap();
        for status in [200, 400, 401, 403, 503] {
            let body = if status == 200 {
                grant.clone()
            } else if status == 400 {
                serde_json::json!({"error":"invalid_grant"})
            } else {
                serde_json::json!({"error":"rejected"})
            };
            Mock::given(method("POST"))
                .and(body_string_contains("grant_type=refresh_token"))
                .and(body_string_contains("client_id=issued"))
                .and(body_string_contains("refresh_token=previous"))
                .and(body_string_contains(
                    "resource=https%3A%2F%2Fapi.openai.com%2Fv1",
                ))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let result = refresh(client.post(server.uri()), "issued", &old, 100).await;
            match status {
                200 => {
                    let new = result.unwrap().unwrap();
                    assert_eq!(new.access_token, "new");
                    assert_eq!(new.refresh_token, "replacement");
                    assert_eq!(new.id_token, old.id_token);
                    assert_eq!(new.expires_at, 3700);
                    assert_eq!(new.refresh_expires_at, 100 + REFRESH_LIFETIME);
                    assert_eq!(new.scope, PLAN_SCOPE);
                }
                400 => assert!(result.unwrap().is_none()),
                _ => assert!(matches!(result, Err(error) if !error.is::<RefreshTransport>())),
            }
            server.reset().await;
        }
    }
    /// A registration blob stored by an older release must still load
    /// after an upgrade — losing it would silently log the user out.
    /// Unknown fields are tolerated so a downgrade/upgrade round trip
    /// does not brick the login either.
    #[test]
    fn legacy_registration_blob_still_loads() {
        let blob = r#"{"client_id":"issued","subject":"user-1","tokens":{"access_token":"a","refresh_token":"r","id_token":"i","expires_at":2000000000,"refresh_expires_at":2002592000,"scope":"chatgpt.tokens.use.direct"},"future_field":true}"#;
        let registration: Registration = serde_json::from_str(blob).unwrap();
        assert_eq!(registration.client_id, "issued");
        assert_eq!(registration.subject, "user-1");
        let tokens = registration.tokens.unwrap();
        assert_eq!(tokens.refresh_token, "r");
        assert_eq!(tokens.expires_at, 2_000_000_000);

        let signed_out: Registration =
            serde_json::from_str(r#"{"client_id":"issued","subject":"user-1","tokens":null}"#)
                .unwrap();
        assert!(signed_out.tokens.is_none());
    }
}
