//! One request over HTTP, for whoever has already decided where it goes.

use anyhow::{Context, Result};
use http_body_util::Empty;
use hyper::body::{Bytes, Incoming};
use hyper::header::{HOST, USER_AGENT};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

/// Who browsers trust.
pub fn browsers() -> RootCertStore {
    RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
}

/// Asks for `path` over a new connection. If it is to be encrypted, the other side has to prove to
/// one of `trusted` that it is `name`. No redirect is followed.
pub async fn ask(
    tcp: TcpStream,
    trusted: Option<RootCertStore>,
    name: &str,
    host: &str,
    path: &str,
) -> Result<Response<Incoming>> {
    let Some(trusted) = trusted else {
        return talk(tcp, host, path).await;
    };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("no encryption")?
        .with_root_certificates(trusted)
        .with_no_client_auth();
    let name = ServerName::try_from(name.to_string()).context("bad name")?;
    let tls = TlsConnector::from(Arc::new(config)).connect(name, tcp);
    talk(tls.await.context("no secure connection")?, host, path).await
}

async fn talk(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    host: &str,
    path: &str,
) -> Result<Response<Incoming>> {
    let (mut send, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .context("no conversation")?;
    // Ends by itself once the answer has been read or dropped.
    tokio::spawn(connection);
    let request = Request::get(path)
        .header(HOST, host)
        .header(USER_AGENT, concat!("Encore/", env!("CARGO_PKG_VERSION")))
        .body(Empty::<Bytes>::new())
        .context("bad request")?;
    send.send_request(request).await.context("no answer")
}
