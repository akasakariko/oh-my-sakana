//! One fixed Anthropic TCP/TLS attempt. No endpoint or trust-root parameter,
//! env proxy, redirect, retries or connection pool.
use super::{anthropic_haiku, Error};
use std::sync::Arc;
use tokio::net::TcpStream;

pub(super) async fn connect() -> Result<tokio_rustls::client::TlsStream<TcpStream>, Error> {
    const HOST: &str = anthropic_haiku::HOST;
    let addr = tokio::net::lookup_host((HOST, 443))
        .await
        .map_err(|_| Error::TransportUnavailable)?
        .next()
        .ok_or(Error::TransportUnavailable)?;
    let socket = TcpStream::connect(addr)
        .await
        .map_err(|_| Error::TransportUnavailable)?;
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| Error::TransportUnavailable)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = rustls::pki_types::ServerName::try_from(HOST).map_err(|_| Error::InvalidRequest)?;
    tokio_rustls::TlsConnector::from(Arc::new(tls))
        .connect(name, socket)
        .await
        .map_err(|_| Error::TransportUnavailable)
}
