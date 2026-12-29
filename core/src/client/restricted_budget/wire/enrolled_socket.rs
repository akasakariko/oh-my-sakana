//! Fixed transport for the enrolled official OpenAI recipient. No alternate endpoint.
use std::sync::Arc;

use tokio::net::TcpStream;

use super::{Error, SelectedApiCredential};

pub(super) const OFFICIAL_HOST: &str = "api.openai.com";

pub(super) async fn official_socket(
    _: &SelectedApiCredential,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, Error> {
    // Only this literal DNS name and port can be dialed. One TCP attempt,
    // no fallback hosts, URL overrides, ambient proxy or custom trust roots.
    let addr = tokio::net::lookup_host((OFFICIAL_HOST, 443))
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
    let name = rustls::pki_types::ServerName::try_from(OFFICIAL_HOST)
        .map_err(|_| Error::InvalidRequest)?;
    tokio_rustls::TlsConnector::from(Arc::new(tls))
        .connect(name, socket)
        .await
        .map_err(|_| Error::TransportUnavailable)
}
