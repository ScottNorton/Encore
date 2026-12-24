//! Fetches Soloist from Spotify.
//!
//! Encore may not pass Soloist on, so every speaker gets it from Spotify itself, over an
//! encrypted connection to an address that is fixed here. It is unpacked while it arrives and
//! never stored: neither the archive nor the program touches the flash.

use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_LENGTH, ETAG, HOST, LOCATION, USER_AGENT};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use std::io::{self, Read};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

const ADDRESS: &str = "https://soloist-builds.spotifycdn.com/soloist_release_arm32.tar.gz";
/// Today's archive has 13 MB.
const MOST: u64 = 64 << 20;
const MOST_REDIRECTS: usize = 3;
const CONNECT: Duration = Duration::from_secs(20);
/// Without any data for this long, the connection is as good as gone.
const STALLED: Duration = Duration::from_secs(30);
/// Pieces waiting to be unpacked, so that a slow chip holds up the download and not the memory.
const WAITING: usize = 8;

#[derive(Debug)]
pub struct Failed(pub String);

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn failed(what: &str, e: impl std::fmt::Display) -> Failed {
    Failed(format!("{what}: {e}"))
}

/// An open download. The data comes with [`Download::pump`].
pub struct Download {
    body: Incoming,
    length: Option<u64>,
    /// Spotify's name for this version of the file. The same name means the same file.
    pub tag: Option<String>,
}

/// Asks Spotify for the current version.
pub async fn open() -> Result<Download, Failed> {
    follow(get).await
}

/// Starts at Spotify's address and goes where it is sent, within limits.
async fn follow(
    get: impl AsyncFn(&str, &str) -> Result<Response<Incoming>, Failed>,
) -> Result<Download, Failed> {
    let mut address = ADDRESS.to_string();
    for _ in 0..=MOST_REDIRECTS {
        let (host, path) = place(&address).ok_or_else(|| Failed("sent somewhere else".into()))?;
        let answer = get(host, path).await?;
        let status = answer.status();
        let header = |name| {
            let value = answer.headers().get(name)?;
            Some(value.to_str().ok()?.to_string())
        };
        if status.is_redirection() {
            address = header(LOCATION).ok_or_else(|| Failed("sent nowhere".into()))?;
            continue;
        }
        if status != hyper::StatusCode::OK {
            return Err(Failed(format!("Spotify answered {status}")));
        }
        let length = header(CONTENT_LENGTH).and_then(|n| n.parse().ok());
        if length.is_some_and(|n| n > MOST) {
            return Err(Failed("far larger than expected".into()));
        }
        return Ok(Download {
            tag: header(ETAG),
            body: answer.into_body(),
            length,
        });
    }
    Err(Failed("sent from one address to the next".into()))
}

/// Host and path of an address, if it is one of Spotify's and encrypted.
fn place(address: &str) -> Option<(&str, &str)> {
    let rest = address.strip_prefix("https://")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    let ours = ["spotifycdn.com", "spotify.com"].iter().any(|domain| {
        let before = host.strip_suffix(domain);
        before.is_some_and(|b| b.is_empty() || b.ends_with('.'))
    });
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
    (ours && host.chars().all(plain) && path.bytes().all(|b| b.is_ascii_graphic()))
        .then_some((host, path))
}

async fn get(host: &str, path: &str) -> Result<Response<Incoming>, Failed> {
    let work = async {
        let tcp = TcpStream::connect((host, 443)).await;
        let browsers = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        ask(tcp, browsers, host, path).await
    };
    let late = |_| Failed("no answer in time".into());
    timeout(CONNECT, work).await.map_err(late)?
}

/// Asks for `path` over a new connection to `host`, which has to prove who it is.
async fn ask(
    tcp: io::Result<TcpStream>,
    trusted: RootCertStore,
    host: &str,
    path: &str,
) -> Result<Response<Incoming>, Failed> {
    let tcp = tcp.map_err(|e| failed("no connection", e))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| failed("no encryption", e))?
        .with_root_certificates(trusted)
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_string()).map_err(|e| failed("bad name", e))?;
    let tls = TlsConnector::from(Arc::new(config)).connect(name, tcp);
    let tls = tls.await.map_err(|e| failed("no secure connection", e))?;
    let (mut send, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(|e| failed("no conversation", e))?;
    // Ends by itself once the answer has been read or dropped.
    tokio::spawn(connection);
    let request = Request::get(path)
        .header(HOST, host)
        .header(USER_AGENT, concat!("Encore/", env!("CARGO_PKG_VERSION")))
        .body(Empty::<Bytes>::new())
        .map_err(|e| failed("bad request", e))?;
    let answer = send.send_request(request).await;
    answer.map_err(|e| failed("no answer", e))
}

/// The arriving data as a plain reader, for the thread that unpacks it.
pub struct Pieces {
    from: mpsc::Receiver<Result<Bytes, Failed>>,
    now: Bytes,
}

impl Read for Pieces {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.now.is_empty() {
            match self.from.blocking_recv() {
                Some(Ok(piece)) => self.now = piece,
                Some(Err(e)) => return Err(io::Error::other(e.0)),
                None => return Ok(0),
            }
        }
        let n = self.now.len().min(buf.len());
        buf[..n].copy_from_slice(&self.now.split_to(n));
        Ok(n)
    }
}

/// Connects the download to the thread that unpacks it.
pub fn pipe() -> (mpsc::Sender<Result<Bytes, Failed>>, Pieces) {
    let (to, from) = mpsc::channel(WAITING);
    let now = Bytes::new();
    (to, Pieces { from, now })
}

impl Download {
    /// Passes everything on to `to` and reports the percentage done. Ends early if nobody wants
    /// the rest, which is how the other side says that something is wrong with it.
    pub async fn pump(
        mut self,
        to: mpsc::Sender<Result<Bytes, Failed>>,
        mut progress: impl FnMut(u8),
    ) {
        let (mut done, mut shown) = (0u64, 0);
        loop {
            let piece = match timeout(STALLED, self.body.frame()).await {
                Err(_) => Err(Failed("the download stalled".into())),
                Ok(None) if self.length.is_some_and(|n| n != done) => {
                    Err(Failed("the download broke off".into()))
                }
                Ok(None) => return,
                Ok(Some(Err(e))) => Err(failed("the download broke off", e)),
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => Ok(data),
                    Err(_) => continue,
                },
            };
            let piece = piece.and_then(|data| {
                done += data.len() as u64;
                if done > MOST {
                    return Err(Failed("far larger than expected".into()));
                }
                Ok(data)
            });
            let over = piece.is_err();
            if to.send(piece).await.is_err() || over {
                return;
            }
            let percent = (done * 100 / self.length.unwrap_or(MOST).max(1)).min(100) as u8;
            if percent != shown {
                shown = percent;
                progress(percent);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_spotifys_own_addresses_are_followed() {
        let good = "https://soloist-builds.spotifycdn.com/soloist_release_arm32.tar.gz";
        assert_eq!(ADDRESS, good);
        assert_eq!(
            place(good),
            Some((
                "soloist-builds.spotifycdn.com",
                "/soloist_release_arm32.tar.gz"
            ))
        );
        assert!(place("https://spotify.com/x?y=1").is_some());
        for bad in [
            "http://soloist-builds.spotifycdn.com/x",
            "https://evilspotify.com/x",
            "https://spotify.com.evil.org/x",
            "https://spotify.com",
            "https://user@spotify.com/x",
            "https://evil.org:443@x.spotify.com/x",
            "https://spotify.com:8443/x",
            "https://spotify.com/x\r\nHost: evil",
            "//spotify.com/x",
            "/x",
            "",
        ] {
            assert_eq!(place(bad), None, "{bad}");
        }
    }

    #[test]
    fn pieces_become_a_plain_stream() {
        let (to, mut from) = pipe();
        for piece in ["one ", "", "two ", "three"] {
            to.try_send(Ok(Bytes::from_static(piece.as_bytes())))
                .unwrap();
        }
        drop(to);
        let mut text = String::new();
        from.read_to_string(&mut text).unwrap();
        assert_eq!(text, "one two three");

        let (to, mut from) = pipe();
        to.try_send(Ok(Bytes::from_static(b"one"))).unwrap();
        to.try_send(Err(Failed("the download broke off".into())))
            .unwrap();
        let mut data = Vec::new();
        let e = from.read_to_end(&mut data).unwrap_err();
        assert_eq!(e.to_string(), "the download broke off");
    }

    /// A server on this computer that claims to be Spotify's, with one answer for each path. It
    /// hangs up after answering.
    async fn pretend(
        answers: &'static [(&'static str, &'static str)],
    ) -> (std::net::SocketAddr, RootCertStore) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let names = ["soloist-builds.spotifycdn.com", "other.spotifycdn.com"];
        let identity = rcgen::generate_simple_self_signed(names.map(String::from)).unwrap();
        let mut trusted = RootCertStore::empty();
        trusted.add(identity.cert.der().clone()).unwrap();
        let key = identity.signing_key.serialize_der().try_into().unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], key)
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = server.accept().await.unwrap();
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    continue; // a client that doesn't trust this one
                };
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(tls.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                let path = request.split(' ').nth(1).unwrap();
                let (_, answer) = answers.iter().find(|(p, _)| *p == path).unwrap();
                tls.write_all(answer.as_bytes()).await.unwrap();
                let _ = tls.shutdown().await;
            }
        });
        (at, trusted)
    }

    /// Everything that arrives, or what went wrong, and the percentages on the way.
    async fn download(
        answers: &'static [(&'static str, &'static str)],
    ) -> Result<(String, Option<String>, Vec<u8>), String> {
        let (at, trusted) = pretend(answers).await;
        let get = async |host: &str, path: &str| {
            ask(TcpStream::connect(at).await, trusted.clone(), host, path).await
        };
        let download = follow(get).await.map_err(|e| e.0)?;
        let (tag, mut shown) = (download.tag.clone(), Vec::new());
        let (to, mut pieces) = pipe();
        let reader = tokio::task::spawn_blocking(move || {
            let mut text = String::new();
            pieces.read_to_string(&mut text).map(|_| text)
        });
        download.pump(to, |percent| shown.push(percent)).await;
        let text = reader.await.unwrap().map_err(|e| e.to_string())?;
        Ok((text, tag, shown))
    }

    const FILE: &str = "/soloist_release_arm32.tar.gz";

    #[tokio::test]
    async fn a_download_arrives_in_full_by_way_of_a_redirect() {
        let answers = &[
            (
                FILE,
                "HTTP/1.1 302 Found\r\nLocation: https://other.spotifycdn.com/new?x=1\r\n\
                 Content-Length: 0\r\n\r\n",
            ),
            (
                "/new?x=1",
                "HTTP/1.1 200 OK\r\nETag: \"v7\"\r\nContent-Length: 12\r\n\r\nall there is",
            ),
        ];
        let (text, tag, shown) = download(answers).await.unwrap();
        assert_eq!(text, "all there is");
        assert_eq!(tag.as_deref(), Some("\"v7\""));
        assert_eq!(shown.last(), Some(&100));
    }

    #[tokio::test]
    async fn a_bad_download_says_why() {
        for (answer, why) in [
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nhalf of it",
                "the download broke off",
            ),
            (
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                "Spotify answered 404",
            ),
            (
                "HTTP/1.1 302 Found\r\nLocation: https://evil.example/x\r\nContent-Length: 0\r\n\r\n",
                "sent somewhere else",
            ),
            (
                "HTTP/1.1 302 Found\r\nLocation: \
                 https://soloist-builds.spotifycdn.com/soloist_release_arm32.tar.gz\r\n\
                 Content-Length: 0\r\n\r\n",
                "sent from one address to the next",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n",
                "far larger than expected",
            ),
            ("nonsense\r\n\r\n", "no answer"),
        ] {
            let answers = Box::leak(Box::new([(FILE, answer)]));
            let error = download(answers).await.unwrap_err();
            assert!(error.contains(why), "{error:?} instead of {why:?}");
        }
    }

    #[tokio::test]
    async fn a_server_that_cannot_prove_who_it_is_gets_nothing() {
        let (at, trusted) = pretend(&[(FILE, "HTTP/1.1 200 OK\r\n\r\n")]).await;
        let connect = || TcpStream::connect(at);
        let host = "soloist-builds.spotifycdn.com";
        let browsers = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let error = ask(connect().await, browsers, host, FILE)
            .await
            .unwrap_err();
        assert!(error.0.starts_with("no secure connection"), "{error}");
        let other = ask(connect().await, trusted, "www.spotify.com", FILE).await;
        let error = other.unwrap_err();
        assert!(error.0.starts_with("no secure connection"), "{error}");
    }
}
