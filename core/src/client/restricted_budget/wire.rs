//! One bounded HTTP/1 exchange. Only fixed official HTTPS and a test-owned
//! numeric-loopback listener can reach the shared connection driver.
//! No generic endpoint configuration, proxy, retry, pool or delegated client.

use std::{future::Future, time::Duration};

use ::http::{header, HeaderMap, HeaderName, HeaderValue, Request, Response, Uri};
use http_body_util::BodyExt;
use hyper::{body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{sleep_until, timeout},
};

#[cfg(test)]
use tokio::net::TcpStream;

use super::*;

mod anthropic_socket;
mod enrolled_socket;
use enrolled_socket::{official_socket, OFFICIAL_HOST};

const FRAME_MAX: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;

#[derive(Clone, Copy)]
struct Deadlines {
    connect: Duration,
    headers: Duration,
    read: Duration,
    total: Duration,
}

const OFFICIAL: Deadlines = Deadlines {
    connect: Duration::from_secs(10),
    headers: Duration::from_secs(60),
    read: Duration::from_secs(15),
    total: Duration::from_secs(75),
};

#[cfg(test)]
const FIXTURE: Deadlines = Deadlines {
    connect: Duration::from_secs(3),
    headers: Duration::from_secs(5),
    read: Duration::from_secs(3),
    total: Duration::from_secs(12),
};

struct Exchange<'a> {
    host: &'a CountedHost,
    native: Option<&'a NativeRoleDispatch<'a>>,
    credential: WireCredential<'a>,
    cancel: &'a CancellationToken,
    host_header: &'static str,
    deadlines: Deadlines,
    #[cfg(all(test, target_os = "linux"))]
    fixture_pause: Option<&'a FixtureDispatchPause>,
}

pub(super) enum WireCredential<'a> {
    OpenAi(&'a SelectedApiCredential),
    Anthropic(&'a HeaderValue),
    #[cfg(test)]
    London(&'a LondonFixtureCredential),
    #[cfg(test)]
    None,
}

pub(super) async fn official_exchange(
    host: &CountedHost,
    bound: BoundRequest,
    lease: &NativeRoleDispatch<'_>,
    credential: &SelectedApiCredential,
    cancel: &CancellationToken,
) -> Result<(Arc<ExchangeKey>, response::Body), Error> {
    if !matches!(bound.key.attempt.model, CountedRoleModel::OpenAi(_))
        || !credential.matches(lease.account())
    {
        return Err(Error::NoConsent);
    }
    Exchange {
        host,
        native: Some(lease),
        credential: WireCredential::OpenAi(credential),
        cancel,
        host_header: OFFICIAL_HOST,
        deadlines: OFFICIAL,
        #[cfg(all(test, target_os = "linux"))]
        fixture_pause: None,
    }
    .run(bound, official_socket(credential))
    .await
}

pub(super) async fn anthropic_exchange(
    host: &CountedHost,
    bound: BoundRequest,
    lease: &NativeRoleDispatch<'_>,
    key: &HeaderValue,
    cancel: &CancellationToken,
) -> Result<(Arc<ExchangeKey>, response::Body), Error> {
    if bound.key.attempt.model != CountedRoleModel::AnthropicHaiku45
        || bound.key.lane != Lane::Generation
        || bound.key.attempt.role != SwarmRole::Worker
        || !key.is_sensitive()
        || !key
            .to_str()
            .is_ok_and(|s| lease.anthropic_credential_matches(s))
    {
        return Err(Error::NoConsent);
    }
    Exchange {
        host,
        native: Some(lease),
        credential: WireCredential::Anthropic(key),
        cancel,
        host_header: anthropic_haiku::HOST,
        deadlines: OFFICIAL,
        #[cfg(all(test, target_os = "linux"))]
        fixture_pause: None,
    }
    .run(bound, anthropic_socket::connect())
    .await
}

/// The native host independently authorizes model metadata discovery. These
/// functions receive no project content, role prompt, endpoint or model alias.
#[cfg(target_os = "linux")]
pub(super) async fn anthropic_metadata(
    key: HeaderValue,
    cancel: &CancellationToken,
    handoff: impl FnOnce(&mut dyn FnMut()) -> Result<(), &'static str> + Send,
) -> Result<(), Error> {
    metadata_exchange(
        key,
        anthropic_haiku::HOST,
        OFFICIAL,
        cancel,
        anthropic_socket::connect(),
        handoff,
    )
    .await
}

#[cfg(test)]
pub(super) async fn anthropic_metadata_fixture(
    key: HeaderValue,
    peer: &loopback::Peer,
    cancel: &CancellationToken,
    handoff: impl FnOnce(&mut dyn FnMut()) -> Result<(), &'static str> + Send,
) -> Result<(), Error> {
    let addr = *peer.server.address();
    if peer.recipient != loopback::Recipient::Anthropic
        || addr.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    {
        return Err(Error::NoConsent);
    }
    metadata_exchange(
        key,
        "localhost",
        FIXTURE,
        cancel,
        async {
            TcpStream::connect(addr)
                .await
                .map_err(|_| Error::TransportUnavailable)
        },
        handoff,
    )
    .await
}

async fn metadata_exchange<S, F>(
    key: HeaderValue,
    host: &'static str,
    deadlines: Deadlines,
    cancel: &CancellationToken,
    connect: F,
    handoff: impl FnOnce(&mut dyn FnMut()) -> Result<(), &'static str> + Send,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = Result<S, Error>>,
{
    cancellation(cancel)?;
    if !key.is_sensitive() {
        return Err(Error::NoConsent);
    }
    let request = Request::builder()
        .method(::http::Method::GET)
        .uri(anthropic_haiku::MODEL_PATH)
        .header(header::HOST, host)
        .header("x-api-key", key)
        .header("anthropic-version", anthropic_haiku::VERSION)
        .header(header::ACCEPT, "application/json")
        .body(reqwest::Body::from(Vec::new()))
        .map_err(|_| Error::InvalidRequest)?;
    let exact = async {
        let setup = async {
            let socket = connect.await?;
            http1::Builder::new()
                .max_headers(MAX_HEADERS)
                .max_buf_size(FRAME_MAX)
                .handshake(TokioIo::new(socket))
                .await
                .map_err(|_| Error::TransportUnavailable)
        };
        let (mut sender, connection) = timeout(deadlines.connect, setup)
            .await
            .map_err(|_| Error::TransportUnavailable)??;
        let exchange = async {
            cancellation(cancel)?;
            let pending = {
                // In locked Hyper, send_request synchronously enqueues then
                // returns its response future. Protect that precise boundary
                // with the native owner's independent metadata approval gate.
                let mut request = Some(request);
                let mut pending = None;
                handoff(&mut || {
                    if let Some(request) = request.take() {
                        pending = Some(sender.send_request(request));
                    }
                })
                .map_err(Error::NativeGate)?;
                pending.ok_or(Error::NoConsent)?
            };
            let response = timeout(deadlines.headers, pending)
                .await
                .map_err(|_| Error::TransportUnavailable)?
                .map_err(|_| Error::TransportUnavailable)?;
            read_reply(
                CountedRoleModel::AnthropicHaiku45,
                Lane::Generation,
                response,
                cancel,
                deadlines.read,
            )
            .await?
            .anthropic_metadata(cancel)
        };
        tokio::pin!(exchange);
        tokio::select! {biased;result=&mut exchange=>result,_=connection=>exchange.await}
    };
    tokio::select! {biased;_=cancel.cancelled()=>Err(Error::Cancelled),result=timeout(deadlines.total,exact)=>result.map_err(|_|Error::TransportUnavailable)?}
}

#[cfg(test)]
pub(super) async fn fixture_exchange(
    host: &CountedHost,
    bound: BoundRequest,
    lease: Option<&NativeRoleDispatch<'_>>,
    peer: &loopback::Peer,
    credential: WireCredential<'_>,
    cancel: &CancellationToken,
) -> Result<(Arc<ExchangeKey>, response::Body), Error> {
    let addr = *peer.server.address();
    if addr.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
        return Err(Error::UnsupportedScope);
    }
    let host_header = match (peer.recipient, bound.key.attempt.model, &credential, lease) {
        (
            loopback::Recipient::OpenAi,
            CountedRoleModel::OpenAi(_),
            WireCredential::OpenAi(key),
            Some(lease),
        ) if key.matches(lease.account()) => "localhost",
        (loopback::Recipient::OpenAi, CountedRoleModel::OpenAi(_), WireCredential::None, None) => {
            "localhost"
        }
        (
            loopback::Recipient::Anthropic,
            CountedRoleModel::AnthropicHaiku45,
            WireCredential::Anthropic(key),
            Some(lease),
        ) if bound.key.attempt.role == SwarmRole::Worker
            && bound.key.lane == Lane::Generation
            && key.is_sensitive()
            && key.to_str().is_ok_and(|s| {
                lease.anthropic_credential_matches(s) && anthropic_haiku::fixture_header(s).is_ok()
            }) =>
        {
            "localhost"
        }
        (
            loopback::Recipient::London,
            CountedRoleModel::BedrockLondonSonnet46,
            WireCredential::London(_),
            Some(_),
        ) if bound.key.attempt.role == SwarmRole::Worker => {
            bedrock_london::Route::InvokeModel.host()
        }
        _ => return Err(Error::NoConsent),
    };
    // Only a fixture-owned listener is reachable here; no URL or port
    // supplied by the worker or configuration reaches this interface.
    Exchange {
        host,
        native: lease,
        credential,
        cancel,
        host_header,
        deadlines: FIXTURE,
        #[cfg(target_os = "linux")]
        fixture_pause: peer.pause.as_deref(),
    }
    .run(bound, async {
        TcpStream::connect(addr)
            .await
            .map_err(|_| Error::TransportUnavailable)
    })
    .await
}

impl Exchange<'_> {
    async fn run<S, F>(
        &self,
        bound: BoundRequest,
        connect: F,
    ) -> Result<(Arc<ExchangeKey>, response::Body), Error>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: Future<Output = Result<S, Error>>,
    {
        let expires = match &self.host.scope {
            InvocationScope::Exact { expires, .. } => *expires,
            #[cfg(test)]
            InvocationScope::MemoryOnly => return Err(Error::NoConsent),
        };
        self.host.handoff(&bound.key, self.cancel, || ())?;
        let session_revoked = async {
            if let Some(native) = self.native {
                native.session_revocation().cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let project_revoked = async {
            if let Some(native) = self.native {
                native.project_revocation().cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(Error::Cancelled),
            _ = self.host.revoked.cancelled() => Err(Error::NoConsent),
            _ = session_revoked => Err(Error::NoConsent),
            _ = project_revoked => Err(Error::NoConsent),
            _ = sleep_until(expires) => Err(Error::NoConsent),
            completed = timeout(self.deadlines.total, self.connected(bound, connect)) =>
                completed.map_err(|_| Error::TransportUnavailable)?,
        }
    }

    fn credential_header(&self, model: CountedRoleModel) -> Result<Option<HeaderValue>, Error> {
        // No production enum variant can carry a London credential. A
        // different model/host pair is rejected before connecting.
        match &self.credential {
            WireCredential::OpenAi(credential)
                if matches!(model, CountedRoleModel::OpenAi(_))
                    && (self.host_header == OFFICIAL_HOST
                        || (cfg!(test) && self.host_header == "localhost")) =>
            {
                Ok(Some(credential.bearer.clone()))
            }
            #[cfg(test)]
            WireCredential::London(credential)
                if model == CountedRoleModel::BedrockLondonSonnet46
                    && self.host_header == bedrock_london::Route::InvokeModel.host() =>
            {
                Ok(Some(credential.0.clone()))
            }
            #[cfg(test)]
            WireCredential::None
                if matches!(model, CountedRoleModel::OpenAi(_))
                    && self.host_header == "localhost" =>
            {
                Ok(None)
            }
            WireCredential::Anthropic(key)
                if model == CountedRoleModel::AnthropicHaiku45
                    && key.is_sensitive()
                    && (self.host_header == anthropic_haiku::HOST
                        || (cfg!(test) && self.host_header == "localhost")) =>
            {
                Ok(Some((*key).clone()))
            }
            WireCredential::OpenAi(_) | WireCredential::Anthropic(_) => Err(Error::NoConsent),
            #[cfg(test)]
            WireCredential::London(_) | WireCredential::None => Err(Error::NoConsent),
        }
    }

    async fn connected<S, F>(
        &self,
        bound: BoundRequest,
        connect: F,
    ) -> Result<(Arc<ExchangeKey>, response::Body), Error>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: Future<Output = Result<S, Error>>,
    {
        let BoundRequest { request, key } = bound;
        let mut request: Request<reqwest::Body> =
            request.try_into().map_err(|_| Error::InvalidRequest)?;
        let path = request
            .uri()
            .path_and_query()
            .ok_or(Error::InvalidRequest)?
            .clone();
        *request.uri_mut() = Uri::builder()
            .path_and_query(path)
            .build()
            .map_err(|_| Error::InvalidRequest)?;
        *request.version_mut() = ::http::Version::HTTP_11;
        request
            .headers_mut()
            .insert(header::HOST, HeaderValue::from_static(self.host_header));
        if let Some(credential) = self.credential_header(key.attempt.model)? {
            if key.attempt.model == CountedRoleModel::AnthropicHaiku45 {
                request.headers_mut().insert("x-api-key", credential);
                request.headers_mut().insert(
                    "anthropic-version",
                    HeaderValue::from_static(anthropic_haiku::VERSION),
                );
            } else {
                request
                    .headers_mut()
                    .insert(header::AUTHORIZATION, credential);
            }
        }
        let setup = async {
            let socket = connect.await?;
            http1::Builder::new()
                .max_headers(MAX_HEADERS)
                .max_buf_size(FRAME_MAX)
                .handshake(TokioIo::new(socket))
                .await
                .map_err(|_| Error::TransportUnavailable)
        };
        let (mut sender, connection) = timeout(self.deadlines.connect, setup)
            .await
            .map_err(|_| Error::TransportUnavailable)??;

        let lane = key.lane;
        #[cfg(all(test, target_os = "linux"))]
        if let Some(pause) = self.fixture_pause {
            pause.at(FixturePausePoint::BeforeEnqueue(lane)).await;
        }
        let body = {
            let exchange = async {
                // Logical HTTP dispatch starts here. In locked Hyper 1.11.1
                // client/conn/http1.rs, SendRequest::send_request immediately
                // calls dispatch.send(req) BEFORE returning its async response
                // future. This is not a spawn or a preliminary auth check.
                // Enter native and budget gates at that synchronous enqueue;
                // no connection polling or physical I/O is performed under
                // them. Later revocation cannot recall an accepted enqueue.
                let pending = if let Some(lease) = self.native {
                    lease
                        .handoff(|| {
                            self.host.handoff(&key, self.cancel, || {
                                if lane == Lane::Generation {
                                    lease.record_generation_enqueue();
                                }
                                sender.send_request(request)
                            })
                        })
                        .map_err(Error::NativeGate)??
                } else {
                    self.host
                        .handoff(&key, self.cancel, || sender.send_request(request))?
                };
                let response = timeout(self.deadlines.headers, pending)
                    .await
                    .map_err(|_| Error::TransportUnavailable)?
                    .map_err(|_| Error::TransportUnavailable)?;
                read_reply(
                    key.attempt.model,
                    lane,
                    response,
                    self.cancel,
                    self.deadlines.read,
                )
                .await
            };
            tokio::pin!(exchange);
            // Exactly one connection and request. No detached connection
            // task, automatic retry, redirect, decompressor or alternate host.
            tokio::select! {
                biased;
                result = &mut exchange => result,
                _ = connection => exchange.await,
            }?
        };
        Ok((key, body))
    }
}

fn single(headers: &HeaderMap, name: HeaderName) -> Result<&str, Error> {
    let mut values = headers.get_all(name).iter();
    let value = values.next().ok_or(Error::InvalidResponse)?;
    if values.next().is_some() {
        return Err(Error::InvalidResponse);
    }
    value.to_str().map_err(|_| Error::InvalidResponse)
}

async fn read_reply(
    model: CountedRoleModel,
    lane: Lane,
    response: Response<Incoming>,
    cancel: &CancellationToken,
    read_timeout: Duration,
) -> Result<response::Body, Error> {
    let (head, mut incoming) = response.into_parts();
    if head.status.as_u16() != 200 {
        return Err(Error::UnexpectedHttpStatus(head.status.as_u16()));
    }
    if head.headers.contains_key(header::CONTENT_ENCODING)
        || head.headers.contains_key(header::TRAILER)
    {
        return Err(Error::InvalidResponse);
    }
    let media = single(&head.headers, header::CONTENT_TYPE)?;
    if model == CountedRoleModel::BedrockLondonSonnet46 {
        check_london_headers(&head.headers)?;
    }
    let mut body = response::Body::for_lane(model, lane, head.status.as_u16(), media)?;
    // An exactly framed content-length document or a single chunked
    // transfer. Never accept conflicting lengths, close-delimited data,
    // unsupported encodings or trailers.
    let size = if head.headers.contains_key(header::TRANSFER_ENCODING) {
        if head.headers.contains_key(header::CONTENT_LENGTH)
            || !single(&head.headers, header::TRANSFER_ENCODING)?.eq_ignore_ascii_case("chunked")
        {
            return Err(Error::InvalidResponse);
        }
        None
    } else {
        let raw = single(&head.headers, header::CONTENT_LENGTH)?;
        if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::InvalidResponse);
        }
        let size = raw.parse().map_err(|_| Error::ResponseTooLarge)?;
        body.check_declared_size(size)?;
        Some(size)
    };
    let mut read = 0usize;
    while let Some(frame) = timeout(read_timeout, incoming.frame())
        .await
        .map_err(|_| Error::TransportUnavailable)?
    {
        let bytes = frame
            .map_err(|_| Error::InvalidResponse)?
            .into_data()
            .map_err(|_| Error::InvalidResponse)?;
        if bytes.len() > FRAME_MAX {
            return Err(Error::ResponseTooLarge);
        }
        read = read
            .checked_add(bytes.len())
            .ok_or(Error::ResponseTooLarge)?;
        if size.is_some_and(|expected| read > expected) {
            return Err(Error::InvalidResponse);
        }
        body.push(&bytes, cancel)?;
    }
    if size.is_some_and(|expected| read != expected) {
        return Err(Error::InvalidResponse);
    }
    Ok(body)
}

/// This finite native route never requests a pay tier, accelerated inference,
/// trace or guardrail. Don't silently treat unexpected Bedrock-specific
/// response flags as ordinary settled work.
fn check_london_headers(headers: &HeaderMap) -> Result<(), Error> {
    for name in headers.keys() {
        let expected = match name.as_str() {
            "x-amzn-bedrock-performanceconfig-latency" => "standard",
            "x-amzn-bedrock-service-tier" => "default",
            name if name.starts_with("x-amzn-bedrock-") => return Err(Error::InvalidResponse),
            _ => continue,
        };
        if !single(headers, name.clone())?.eq_ignore_ascii_case(expected) {
            return Err(Error::InvalidResponse);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricted_budget_no_unapproved_london_charge_or_guardrail_header_is_silently_settled() {
        let mut headers = HeaderMap::new();
        assert_eq!(check_london_headers(&headers), Ok(()));
        let tier = "x-amzn-bedrock-service-tier";
        headers.insert(tier, HeaderValue::from_static("default"));
        headers.insert(
            "x-amzn-bedrock-performanceconfig-latency",
            HeaderValue::from_static("standard"),
        );
        assert_eq!(check_london_headers(&headers), Ok(()));
        headers.append(tier, HeaderValue::from_static("default"));
        assert_eq!(check_london_headers(&headers), Err(Error::InvalidResponse));
        headers.insert(tier, HeaderValue::from_static("priority"));
        assert_eq!(check_london_headers(&headers), Err(Error::InvalidResponse));
        headers.remove(tier);
        headers.insert("x-amzn-bedrock-trace", HeaderValue::from_static("true"));
        assert_eq!(check_london_headers(&headers), Err(Error::InvalidResponse));
    }
}
