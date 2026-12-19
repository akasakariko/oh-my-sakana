//! HTTP configuration module for WASI HTTP.
//!
//! Some security softwares install their certifications in the OS native store; however, the
//! default WASI implementation doesn't look into those newly installed certification. This module
//! provides custom configuration for the certification store.

use std::sync::{Arc, OnceLock};

use http::uri::PathAndQuery;
use http_body_util::BodyExt;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio::time::timeout;
use wasmtime_wasi_http::io::TokioIo;
use wasmtime_wasi_http::p2::bindings::http::types::{DnsErrorPayload, ErrorCode};
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;
use wasmtime_wasi_http::p2::types::{
    HostFutureIncomingResponse, IncomingResponse, OutgoingRequestConfig,
};
use wasmtime_wasi_http::p2::{hyper_request_error, HttpResult, WasiHttpHooks};

/// `wasi:http` hook type.
#[derive(Default)]
pub struct NativeCertHooks;

fn client_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    Arc::clone(CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();

        // native certs
        let loaded = rustls_native_certs::load_native_certs();
        for cert in loaded.certs {
            let _ = roots.add(cert);
        }

        // plus, webpki Mozilla roots.
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }))
}

impl WasiHttpHooks for NativeCertHooks {
    fn send_request(
        &mut self,
        request: hyper::Request<HyperOutgoingBody>,
        config: OutgoingRequestConfig,
    ) -> HttpResult<HostFutureIncomingResponse> {
        let handle = wasmtime_wasi::runtime::spawn(async move { Ok(send(request, config).await) });
        Ok(HostFutureIncomingResponse::pending(handle))
    }
}

/// error utility function for custom `send` function.
///
/// The original private implementation is:
/// <https://github.com/bytecodealliance/wasmtime/blob/823d1b8f251494a06288194d0df746191f535ff7/crates/wasi-http/src/p2/error.rs#L137-L144>
fn dns_error<S>(rcode: S, info_code: u16) -> ErrorCode
where
    S: Into<String>,
{
    ErrorCode::DnsError(DnsErrorPayload {
        rcode: Some(rcode.into()),
        info_code: Some(info_code),
    })
}

/// Custom `send` function with a custom client config.
///
/// This implementation is based on:
/// <https://github.com/bytecodealliance/wasmtime/blob/823d1b8f251494a06288194d0df746191f535ff7/crates/wasi-http/src/p2/mod.rs#L570-L712>
async fn send(
    mut request: hyper::Request<HyperOutgoingBody>,
    OutgoingRequestConfig {
        use_tls,
        connect_timeout,
        first_byte_timeout,
        between_bytes_timeout,
    }: OutgoingRequestConfig,
) -> Result<IncomingResponse, ErrorCode> {
    if !request.headers().contains_key(hyper::header::HOST) {
        if let Some(authority) = request.uri().authority() {
            if let Ok(v) = hyper::header::HeaderValue::from_str(authority.as_str()) {
                request.headers_mut().insert(hyper::header::HOST, v);
            }
        }
    }

    let authority = match request.uri().authority() {
        Some(a) if a.port().is_some() => a.to_string(),
        Some(a) => format!("{a}:{}", if use_tls { 443 } else { 80 }),
        None => return Err(ErrorCode::HttpRequestUriInvalid),
    };

    let tcp = timeout(connect_timeout, TcpStream::connect(&authority))
        .await
        .map_err(|_| ErrorCode::ConnectionTimeout)?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrNotAvailable {
                dns_error("address not available", 0)
            } else {
                if e.to_string()
                    .starts_with("failed to lookup address information")
                {
                    dns_error("address not available", 0)
                } else {
                    ErrorCode::ConnectionRefused
                }
            }
        })?;

    let (mut sender, worker) = if use_tls {
        let connector = tokio_rustls::TlsConnector::from(client_config());
        let host = authority.split(':').next().unwrap_or(&authority);
        let domain = ServerName::try_from(host)
            .map_err(|e| {
                log::warn!("dns lookup error: {e:?}");
                dns_error("invalid dns name", 0)
            })?
            .to_owned();
        let stream = connector
            .connect(domain, tcp)
            .await
            .map_err(|_| ErrorCode::TlsProtocolError)?;
        let stream = TokioIo::new(stream);
        let (sender, conn) = timeout(
            connect_timeout,
            hyper::client::conn::http1::handshake(stream),
        )
        .await
        .map_err(|_| ErrorCode::ConnectionTimeout)?
        .map_err(hyper_request_error)?;
        let worker = wasmtime_wasi::runtime::spawn(async move {
            if let Err(e) = conn.await {
                log::warn!("dropping error {e}");
            }
        });
        (sender, worker)
    } else {
        let stream = TokioIo::new(tcp);
        let (sender, conn) = timeout(
            connect_timeout,
            hyper::client::conn::http1::handshake(stream),
        )
        .await
        .map_err(|_| ErrorCode::ConnectionTimeout)?
        .map_err(hyper_request_error)?;
        let worker = wasmtime_wasi::runtime::spawn(async move {
            if let Err(e) = conn.await {
                log::warn!("dropping error {e}");
            }
        });
        (sender, worker)
    };

    *request.uri_mut() = http::Uri::builder()
        .path_and_query(
            request
                .uri()
                .path_and_query()
                .map_or("/", PathAndQuery::as_str),
        )
        .build()
        .expect("valid request");

    let resp = timeout(first_byte_timeout, sender.send_request(request))
        .await
        .map_err(|_| ErrorCode::ConnectionReadTimeout)?
        .map_err(hyper_request_error)?
        .map(|body| body.map_err(hyper_request_error).boxed_unsync());

    Ok(IncomingResponse {
        resp,
        worker: Some(worker),
        between_bytes_timeout,
    })
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::time::Duration;

    use http_body_util::{BodyExt, Empty};
    use hyper::body::Bytes;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn request(server: &MockServer) -> hyper::Request<HyperOutgoingBody> {
        hyper::Request::get(format!("{}/hook", server.uri()))
            .body(
                Empty::<Bytes>::new()
                    .map_err(|never: Infallible| match never {})
                    .boxed_unsync(),
            )
            .expect("valid test request")
    }

    fn config(first_byte_timeout: Duration) -> OutgoingRequestConfig {
        OutgoingRequestConfig {
            use_tls: false,
            connect_timeout: Duration::from_secs(1),
            first_byte_timeout,
            between_bytes_timeout: Duration::from_secs(1),
        }
    }

    #[tokio::test]
    async fn send_returns_mock_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let response = send(request(&server), config(Duration::from_secs(1)))
            .await
            .expect("request should succeed");
        let body = response
            .resp
            .into_body()
            .collect()
            .await
            .expect("response body should be readable")
            .to_bytes();

        assert_eq!(body, "ok");
    }

    #[tokio::test]
    async fn send_reports_first_byte_timeout() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(100)))
            .mount(&server)
            .await;

        let error = send(request(&server), config(Duration::from_millis(10)))
            .await
            .expect_err("delayed response should time out");

        assert!(matches!(error, ErrorCode::ConnectionReadTimeout));
    }
}
