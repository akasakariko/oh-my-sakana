//! HTTP configuration module for WASI HTTP.
//!
//! Some security softwares install their certifications in the OS native store; however, the
//! default WASI implementation doesn't look into those newly installed certification. This module
//! provides custom configuration for the certification store.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use http::uri::{PathAndQuery, Scheme};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout, Instant, Sleep};
use wasmtime_wasi_http::io::TokioIo;
use wasmtime_wasi_http::{Error, RequestOptions, WasiBody, WasiHttpHooks};

// Wasmtime's defaults when the guest does not supply a timeout.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
type Connection = Box<dyn Future<Output = Result<(), Error>> + Send>;
type HookResult = Result<(http::Response<WasiBody>, Connection), Error>;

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
        request: http::Request<WasiBody>,
        options: Option<RequestOptions>,
        _response_done: Connection,
    ) -> Box<dyn Future<Output = HookResult> + Send> {
        Box::new(send(request, options))
    }
}

// In v48 the hook hands back a Body, rather than a timeout field for the
// WASI host to interpret. The timer belongs to this response and starts at
// headers, then restarts after each frame. A zero timeout is valid.
struct IdleTimeoutBody {
    inner: Incoming,
    idle: Duration,
    timer: Pin<Box<Sleep>>,
    finished: bool,
}

impl Body for IdleTimeoutBody {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        if self.finished {
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                let deadline = Instant::now() + self.idle;
                self.timer.as_mut().reset(deadline);
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(err))) => {
                self.finished = true;
                Poll::Ready(Some(Err(err.into())))
            }
            Poll::Ready(None) => {
                self.finished = true;
                Poll::Ready(None)
            }
            Poll::Pending if self.timer.as_mut().poll(cx).is_ready() => {
                self.finished = true;
                Poll::Ready(Some(Err(Error::ConnectionReadTimeout)))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.finished || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        if self.finished {
            SizeHint::with_exact(0)
        } else {
            self.inner.size_hint()
        }
    }
}

async fn handshake<S>(
    stream: S,
    limit: Duration,
) -> Result<
    (
        hyper::client::conn::http1::SendRequest<WasiBody>,
        Connection,
    ),
    Error,
>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, conn) = timeout(
        limit,
        hyper::client::conn::http1::handshake(TokioIo::new(stream)),
    )
    .await
    .map_err(|_| Error::ConnectionTimeout)??;
    // The task must drive I/O while we await the response headers. Its
    // abort-on-drop handle is transferred to the returned connection future.
    let worker = wasmtime_wasi::runtime::spawn(conn);
    Ok((
        sender,
        Box::new(async move { worker.await.map_err(Error::from) }),
    ))
}

async fn send(mut request: http::Request<WasiBody>, options: Option<RequestOptions>) -> HookResult {
    let limits = options.unwrap_or_default();
    let connect = limits.connect_timeout.unwrap_or(DEFAULT_TIMEOUT);
    let first = limits.first_byte_timeout.unwrap_or(DEFAULT_TIMEOUT);
    let idle = limits.between_bytes_timeout.unwrap_or(DEFAULT_TIMEOUT);

    let uri = request.uri();
    let authority = uri.authority().ok_or(Error::HttpRequestUriInvalid)?;
    let tls = uri.scheme() == Some(&Scheme::HTTPS);
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let destination = if authority.port().is_some() {
        authority.to_string()
    } else {
        format!("{authority}:{}", if tls { 443 } else { 80 })
    };
    let tcp = timeout(connect, TcpStream::connect(&destination))
        .await
        .map_err(|_| Error::ConnectionTimeout)?
        .map_err(Error::Connect)?;

    let (mut sender, connection) = if tls {
        let domain = ServerName::try_from(host)?.to_owned();
        let connector = tokio_rustls::TlsConnector::from(client_config());
        let stream = connector.connect(domain, tcp).await.map_err(Error::Tls)?;
        handshake(stream, connect).await?
    } else {
        handshake(tcp, connect).await?
    };

    if !request.headers().contains_key(http::header::HOST) {
        let host = http::HeaderValue::from_str(authority.as_str())
            .map_err(|_| Error::HttpRequestUriInvalid)?;
        request.headers_mut().insert(http::header::HOST, host);
    }
    *request.uri_mut() = http::Uri::builder()
        .path_and_query(
            request
                .uri()
                .path_and_query()
                .map_or("/", PathAndQuery::as_str),
        )
        .build()
        .map_err(|_| Error::HttpRequestUriInvalid)?;

    let response = timeout(first, sender.send_request(request))
        .await
        .map_err(|_| Error::ConnectionReadTimeout)??;
    Ok((
        response.map(|inner| {
            IdleTimeoutBody {
                inner,
                idle,
                timer: Box::pin(sleep(idle)),
                finished: false,
            }
            .boxed_unsync()
        }),
        connection,
    ))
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

    fn request(uri: &str) -> http::Request<WasiBody> {
        hyper::Request::get(format!("{uri}/hook"))
            .body(
                Empty::<Bytes>::new()
                    .map_err(|never: Infallible| match never {})
                    .boxed_unsync(),
            )
            .expect("valid test request")
    }

    fn config(first_byte_timeout: Duration) -> Option<RequestOptions> {
        Some(RequestOptions {
            connect_timeout: Some(Duration::from_secs(1)),
            first_byte_timeout: Some(first_byte_timeout),
            between_bytes_timeout: Some(Duration::from_secs(1)),
        })
    }

    #[tokio::test]
    async fn send_returns_mock_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let (response, _connection) = send(request(&server.uri()), config(Duration::from_secs(1)))
            .await
            .expect("request should succeed");
        let body = response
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

        let error = send(request(&server.uri()), config(Duration::from_millis(10)))
            .await
            .err()
            .expect("delayed response should time out");

        assert!(matches!(error, Error::ConnectionReadTimeout));
    }

    #[tokio::test]
    async fn response_body_times_out_after_a_successful_frame() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let (release, hold) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            stream
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nab")
                .await
                .unwrap();
            // Never produce a second frame, and do not close the socket until
            // the client has observed a *body* timeout, not an EOF.
            let _ = hold.await;
        });
        let options = RequestOptions {
            between_bytes_timeout: Some(Duration::from_millis(100)),
            first_byte_timeout: Some(Duration::from_secs(3)),
            connect_timeout: Some(Duration::from_secs(3)),
        };
        let (response, _connection) = send(request(&uri), Some(options)).await.unwrap();
        let mut body = response.into_body();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(first, "ab");
        let result = timeout(Duration::from_secs(3), body.frame())
            .await
            .expect("body timer must resolve before the test guard");
        assert!(matches!(result, Some(Err(Error::ConnectionReadTimeout))));
        assert!(body.frame().await.is_none());
        release.send(()).unwrap();
        server.await.unwrap();
    }
}
