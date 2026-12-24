//! The app's connection to a speaker.
//!
//! A speaker only talks to the home network over TLS, with a certificate it made itself. A
//! webview refuses that certificate and has no way to remember it that works on every
//! platform, so the app makes the connections itself and the dashboard asks the app.
//!
//! The app remembers a speaker's certificate when the owner first connects to it, as SSH
//! does, and from then on accepts nobody else at that address. Every connection goes through
//! [`Link::connect`], and none of them can be unencrypted.

mod address;
mod http;
mod identity;
mod memory;
mod socket;
#[cfg(test)]
mod tests;

pub use address::Address;
pub use http::Upload;
pub use socket::Socket;

use encore_common::app_link::{Answer, LinkError};
use hyper::Method;
use identity::{is_about_dates, Accept, Identity};
use memory::Memory;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::{ServerName, UnixTime};
use tokio_rustls::rustls::Error as TlsError;
use tokio_rustls::TlsConnector;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longer than a Wi-Fi scan takes.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

type Stream = TlsStream<TcpStream>;

/// May the app remember a speaker it has never seen?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Newcomers {
    /// The owner has just chosen this address. That is enough for the very first speaker. After
    /// that the owner may have expected one the app knows, so it has to be confirmed with
    /// [`Link::accept`].
    WelcomeTheFirst,
    /// The app is connecting on its own account.
    Refuse,
}

pub struct Link {
    memory: Memory,
}

impl Link {
    /// `file` is where the app remembers its speakers.
    pub fn new(file: PathBuf) -> Self {
        Self {
            memory: Memory::new(file),
        }
    }

    /// Opens the live connection.
    pub async fn open(&self, address: &Address, new: Newcomers) -> Result<Socket, LinkError> {
        let stream = self.connect(address, new).await?;
        within(CONNECT_TIMEOUT, Socket::open(stream, address)).await
    }

    /// Sends one request to a speaker the app knows. After `limit` the connection is cut, so
    /// that a request nobody waits for any more doesn't arrive late.
    pub async fn request(
        &self,
        address: &Address,
        method: Method,
        path: &str,
        json: Option<String>,
        limit: Duration,
    ) -> Result<Answer, LinkError> {
        let work = async {
            let stream = self.connect(address, Newcomers::Refuse).await?;
            http::request(stream, address, method, path, json).await
        };
        within(limit, work).await
    }

    /// Gets a picture from a speaker the app knows, as a `data:` address.
    pub async fn picture(&self, address: &Address, path: &str) -> Result<String, LinkError> {
        let stream = self.connect(address, Newcomers::Refuse).await?;
        within(ANSWER_TIMEOUT, http::picture(stream, address, path)).await
    }

    /// Starts sending a file of `size` bytes to a speaker the app knows.
    pub async fn upload(
        &self,
        address: &Address,
        path: &str,
        size: u64,
    ) -> Result<Upload, LinkError> {
        let stream = self.connect(address, Newcomers::Refuse).await?;
        Upload::start(stream, address, path, size).await
    }

    /// The owner accepts the speaker with this fingerprint at this address, whether another one
    /// was expected there or none. If yet another one answers by now, that one is not accepted.
    pub async fn accept(&self, address: &Address, fingerprint: &str) -> Result<(), LinkError> {
        let found = identify(address).await?;
        if found.fingerprint() != fingerprint {
            return Err(LinkError::Changed {
                expected: fingerprint.to_string(),
                found: found.fingerprint(),
                known: self.memory.knows(&found)?,
            });
        }
        self.memory.replace(address, &found)
    }

    /// Connects to the speaker expected at this address, and to nobody else.
    async fn connect(&self, address: &Address, new: Newcomers) -> Result<Stream, LinkError> {
        if let Some(expected) = self.memory.expected_at(address)? {
            return match handshake(address, Accept::Only(expected.clone())).await {
                Ok(stream) => Ok(stream),
                Err(Refused::Link(e)) => Err(e),
                Err(Refused::Stranger) => {
                    let found = identify(address).await?;
                    Err(LinkError::Changed {
                        expected: expected.fingerprint(),
                        found: found.fingerprint(),
                        known: self.memory.knows(&found)?,
                    })
                }
            };
        }

        let found = identify(address).await?;
        let welcome = self.memory.knows(&found)?
            || (new == Newcomers::WelcomeTheFirst && self.memory.is_empty()?);
        if !welcome {
            return Err(LinkError::NewSpeaker {
                fingerprint: found.fingerprint(),
            });
        }
        // The connection used to identify the speaker accepted anybody, so it is not used
        // for anything else.
        let stream = handshake(address, Accept::Only(found.clone()))
            .await
            .map_err(|refused| match refused {
                Refused::Link(e) => e,
                Refused::Stranger => unreachable("the certificate changed between two connections"),
            })?;
        self.memory.add(address, &found)?;
        Ok(stream)
    }
}

/// Finds out which speaker answers at an address.
async fn identify(address: &Address) -> Result<Identity, LinkError> {
    let stream = match handshake(address, Accept::AnyoneToIdentify).await {
        Ok(stream) => stream,
        Err(Refused::Link(e)) => return Err(e),
        Err(Refused::Stranger) => return Err(unreachable("the certificate can't be used")),
    };
    let presented = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .ok_or_else(|| unreachable("no certificate"))?
        .clone()
        .into_owned();

    let asked = http::request(stream, address, Method::GET, "/ca.crt", None);
    let answer = within(CONNECT_TIMEOUT, asked).await?;
    let ca = rustls_pemfile::certs(&mut answer.body.as_bytes()).next();
    let ca = Identity::new(ca.and_then(Result::ok).ok_or(LinkError::NotASpeaker)?);
    match ca.vouches_for(&presented, UnixTime::now()) {
        Ok(()) => Ok(ca),
        // Still an answer to who it is. The connection that follows is the one to refuse it.
        Err(e) if is_about_dates(&e) => Ok(ca),
        // In trouble, a speaker falls back to a certificate from its firmware image, which
        // others may have too, or to one that lasts until it restarts. Neither is worth
        // remembering.
        Err(_) => Err(LinkError::NotASpeaker),
    }
}

enum Refused {
    /// Something else answers than the speaker that was asked for.
    Stranger,
    Link(LinkError),
}

async fn handshake(address: &Address, accept: Accept) -> Result<Stream, Refused> {
    let link = |e: &dyn ToString| Refused::Link(unreachable(&e.to_string()));
    let config = identity::tls_config(accept).map_err(|e| link(&e))?;
    let name = ServerName::try_from(address.host().to_string()).map_err(|e| link(&e))?;

    let target = (address.host(), address.port());
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(target))
        .await
        .map_err(|_| link(&"no answer"))?
        .map_err(|e| link(&e))?;
    tcp.set_nodelay(true).ok();

    let connector = TlsConnector::from(Arc::new(config));
    tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, tcp))
        .await
        .map_err(|_| link(&"no answer"))?
        .map_err(|e| {
            let tls = e.get_ref().and_then(|e| e.downcast_ref::<TlsError>());
            match tls {
                Some(tls) if is_about_dates(tls) => Refused::Link(LinkError::Dates),
                Some(TlsError::InvalidCertificate(_)) => Refused::Stranger,
                _ => link(&e),
            }
        })
}

fn unreachable(detail: &str) -> LinkError {
    LinkError::Unreachable {
        detail: detail.to_string(),
    }
}

async fn within<T>(
    limit: Duration,
    work: impl Future<Output = Result<T, LinkError>>,
) -> Result<T, LinkError> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| Err(unreachable("no answer")))
}
