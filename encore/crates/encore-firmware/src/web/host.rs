//! Which host names the web server answers to.
//!
//! The API has no login: being on the home network is the trust boundary. Browsers
//! tell pages apart by host name, so the server only answers to names that can't
//! belong to somebody else. It checks the `Host` header itself, whether or not the
//! request has an `Origin`.

use super::log_limit::LogLimit;
use axum::extract::{ConnectInfo, Request};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

/// The dashboard's address on the speaker's own setup Wi-Fi.
pub const AP_DASHBOARD: &str = "http://192.168.43.1/";

/// Endings that home routers and mDNS use. None of them can be registered by an
/// outsider: they are reserved, not delegated, or (fritz.box) the router maker's own.
const HOME_SUFFIXES: [&str; 6] = [
    ".local",
    ".lan",
    ".home",
    ".home.arpa",
    ".internal",
    ".fritz.box",
];

const REFUSAL: &str = "This speaker doesn't answer to the name you used.\n\
Open the dashboard by the speaker's IP address instead, for example https://192.168.1.50.\n\
Your router's list of devices shows the address. On the speaker's own setup Wi-Fi it is \
http://192.168.43.1.\n";

static REFUSED: LogLimit = LogLimit::new();

/// The names this speaker answers to.
#[derive(Clone)]
pub struct HostNames {
    /// The device name from the config, for owners who use a domain of their own.
    configured: Arc<str>,
}

impl HostNames {
    pub fn new(device_name: &str) -> Self {
        let name = device_name.trim().to_ascii_lowercase();
        Self {
            configured: without_trailing_dot(&name).into(),
        }
    }

    /// Can this `Host` value (`name`, `name:port`, `[v6]` or `[v6]:port`) belong to
    /// the speaker?
    fn accepts(&self, host: &str) -> bool {
        let Some(name) = name_without_port(host) else {
            return false;
        };
        if let Some(v6) = name.strip_prefix('[') {
            return v6
                .strip_suffix(']')
                .is_some_and(|a| a.parse::<Ipv6Addr>().is_ok());
        }
        let name = without_trailing_dot(name).to_ascii_lowercase();
        if !is_host_name(&name) {
            return false;
        }
        name.parse::<Ipv4Addr>().is_ok()
            // `localhost`, and short names, which only the local network resolves.
            || !name.contains('.')
            || name == "tauri.localhost"
            || HOME_SUFFIXES.iter().any(|s| name.ends_with(s))
            || name == *self.configured
    }

    /// Checks every name the request carries. A request without one is refused:
    /// browsers and tools always send it.
    fn accepts_request(&self, uri: &Uri, headers: &HeaderMap) -> bool {
        let in_uri = uri.authority().map(|a| Some(a.as_str()));
        let in_headers = headers
            .get_all(header::HOST)
            .iter()
            .map(|v| v.to_str().ok());
        let mut names = in_uri.into_iter().chain(in_headers).peekable();
        names.peek().is_some() && names.all(|n| n.is_some_and(|n| self.accepts(n)))
    }
}

/// Split off the port. `None` if what follows the name isn't one.
fn name_without_port(host: &str) -> Option<&str> {
    let end_of_name = if host.starts_with('[') {
        host.find(']')? + 1
    } else {
        host.find(':').unwrap_or(host.len())
    };
    let (name, rest) = host.split_at(end_of_name);
    match rest.strip_prefix(':') {
        Some(port) if port.bytes().all(|b| b.is_ascii_digit()) => Some(name),
        None if rest.is_empty() => Some(name),
        _ => None,
    }
}

fn without_trailing_dot(name: &str) -> &str {
    name.strip_suffix('.').unwrap_or(name)
}

/// Non-empty labels of letters, digits, hyphens and underscores.
fn is_host_name(name: &str) -> bool {
    name.split('.').all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Outermost layer of both servers: requests for a foreign name never reach a route.
///
/// On the setup Wi-Fi every name leads to the speaker, so that phones find the setup
/// page. Their probes arrive with foreign names and are sent on to the dashboard's
/// address, as is anything else that opens a page there.
pub async fn host_gate(names: HostNames, req: Request, next: Next) -> Response {
    if names.accepts_request(req.uri(), req.headers()) {
        return next.run(req).await;
    }
    let from_ap = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|peer| on_setup_wifi(peer.0.ip()));
    if from_ap && opens_a_page(req.method(), req.uri().path()) {
        return Redirect::temporary(AP_DASHBOARD).into_response();
    }
    REFUSED.warn(&format!(
        "Web: refused a request for the host name {:?}",
        req.headers().get(header::HOST)
    ));
    (StatusCode::FORBIDDEN, REFUSAL).into_response()
}

/// Is this peer a client of the speaker's own access point?
pub fn on_setup_wifi(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.octets()[..3] == [192, 168, 43])
}

fn opens_a_page(method: &Method, path: &str) -> bool {
    (method == Method::GET || method == Method::HEAD)
        && path != "/ws"
        && path != "/api"
        && !path.starts_with("/api/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn accepts(host: &str) -> bool {
        HostNames::new("Encore").accepts(host)
    }

    #[test]
    fn accepts_names_that_can_belong_to_the_speaker() {
        for host in [
            "192.168.1.50",
            "192.168.1.50:443",
            "192.168.43.1",
            "10.55.55.1:80",
            "127.0.0.1:8443",
            "[::1]",
            "[fe80::1]:443",
            "[FD00::A]",
            "localhost",
            "localhost:8765",
            "tauri.localhost",
            "encore",
            "living-room:443",
            "my_speaker",
            "encore.local",
            "encore.local:443",
            "ENCORE.Local",
            "encore.local.",
            "encore.local.:443",
            "encore.lan",
            "encore.home",
            "encore.home.arpa",
            "encore.internal",
            "encore.fritz.box",
            "encore.upstairs.LAN",
        ] {
            assert!(accepts(host), "{host} should be accepted");
        }
    }

    #[test]
    fn refuses_names_that_can_belong_to_someone_else() {
        for host in [
            "evil.example",
            "evil.example:443",
            "EVIL.example.",
            "encore.local.evil.example",
            "192.168.1.50.evil.example",
            "encore.evil.example",
            "evillan.example",
            "notfritz.box",
            "evil.box",
            "evil.localhost.example",
            "home.arpa.example",
            "xn--bcher-kva.example",
        ] {
            assert!(!accepts(host), "{host} should be refused");
        }
    }

    #[test]
    fn refuses_malformed_names() {
        for host in [
            "",
            ".",
            ":443",
            ".local",
            "encore..local",
            "encore.local..",
            "encore.local:80:80",
            "encore.local:evil",
            "evil.example/.local",
            "evil.example#.local",
            "user@encore.local",
            "evil.example .local",
            "[]",
            "[::1",
            "[::1]evil.example",
            "[evil.example]",
            "[192.168.1.50]",
            "::1",
        ] {
            assert!(!accepts(host), "{host:?} should be refused");
        }
    }

    #[test]
    fn accepts_the_configured_name_only_as_a_whole() {
        let names = HostNames::new(" Speaker.Example.com. ");
        assert!(names.accepts("speaker.example.com"));
        assert!(names.accepts("SPEAKER.example.com.:443"));
        assert!(!names.accepts("example.com"));
        assert!(!names.accepts("other.example.com"));
        assert!(!names.accepts("speaker.example.com.evil.example"));
        assert!(!HostNames::new("").accepts(""));
        assert!(!HostNames::new("Encore").accepts("encore.example.com"));
    }

    #[test]
    fn every_name_in_a_request_must_be_accepted() {
        let names = HostNames::new("Encore");
        let check = |uri: &str, hosts: &[&str]| {
            let mut headers = HeaderMap::new();
            for host in hosts {
                headers.append(header::HOST, host.parse().unwrap());
            }
            names.accepts_request(&uri.parse().unwrap(), &headers)
        };
        assert!(check("/", &["encore.local"]));
        assert!(check("http://encore.local/", &[]));
        assert!(!check("/", &[]));
        assert!(!check("/", &["encore.local", "evil.example"]));
        assert!(!check("http://evil.example/", &["encore.local"]));
        assert!(!check("http://encore.local/", &["evil.example"]));
    }

    /// Send one request through the gate over a real connection, as if from `peer`.
    async fn answer(peer: [u8; 4], request: &str, host: &str, extra: &str) -> String {
        let names = HostNames::new("Encore");
        let app = Router::new()
            .route(
                "/api/system",
                get(|| async { "reached" }).post(|| async { "reached" }),
            )
            .route("/ws", get(|| async { "reached" }))
            .fallback(|| async { "reached" })
            .layer(axum::middleware::from_fn(move |req, next| {
                host_gate(names.clone(), req, next)
            }))
            .layer(axum::Extension(ConnectInfo(SocketAddr::from((peer, 5000)))));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let request =
            format!("{request} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        server.abort();
        answer
    }

    const HOME: [u8; 4] = [192, 168, 1, 20];
    const SETUP_WIFI: [u8; 4] = [192, 168, 43, 100];

    #[tokio::test]
    async fn own_names_reach_the_routes_without_an_origin() {
        for host in ["192.168.1.50", "encore.local", "localhost:8443"] {
            for request in ["GET /api/system", "POST /api/system", "GET /ws", "GET /"] {
                let answer = answer(HOME, request, host, "").await;
                assert!(answer.ends_with("reached"), "{request} {host}: {answer}");
            }
        }
    }

    #[tokio::test]
    async fn foreign_names_are_refused_with_or_without_an_origin() {
        for origin in ["", "Origin: http://evil.example\r\n"] {
            for request in ["GET /api/system", "POST /api/system", "GET /ws", "GET /"] {
                let answer = answer(HOME, request, "evil.example", origin).await;
                assert!(answer.starts_with("HTTP/1.1 403"), "{request}: {answer}");
                assert!(answer.contains("IP address"), "{request}: {answer}");
                assert!(!answer.contains("reached"), "{request}: {answer}");
            }
        }
    }

    #[tokio::test]
    async fn setup_wifi_sends_foreign_pages_to_the_dashboard() {
        for (path, host) in [
            ("/generate_204", "connectivitycheck.gstatic.com"),
            ("/hotspot-detect.html", "captive.apple.com"),
            ("/connecttest.txt", "www.msftconnecttest.com"),
            ("/", "example.com"),
        ] {
            let answer = answer(SETUP_WIFI, &format!("GET {path}"), host, "").await;
            assert!(answer.starts_with("HTTP/1.1 307"), "{path}: {answer}");
            assert!(answer.contains(AP_DASHBOARD), "{path}: {answer}");
        }
    }

    #[tokio::test]
    async fn setup_wifi_does_not_open_the_api_to_foreign_names() {
        for request in ["GET /api/system", "POST /api/system", "GET /ws", "POST /"] {
            let answer = answer(SETUP_WIFI, request, "evil.example", "").await;
            assert!(answer.starts_with("HTTP/1.1 403"), "{request}: {answer}");
        }
    }
}
