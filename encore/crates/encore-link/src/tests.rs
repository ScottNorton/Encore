//! Against a small speaker that serves TLS the way the firmware does.

use super::*;
use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{from_fn, Next};
use axum::routing::{get, post};
use axum::Router;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use std::sync::Mutex;
use time::{Duration as Days, OffsetDateTime};
use tokio::net::TcpListener;
use tokio_rustls::rustls::crypto::ring::{default_provider, sign::any_supported_type};
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

/// A speaker's own CA. All of them have the same name, as on real speakers.
struct Ca {
    key: KeyPair,
    pem: String,
}

struct ServerCert {
    der: Vec<u8>,
    key: Vec<u8>,
}

fn key() -> KeyPair {
    KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap()
}

fn params(name: &str, from: i64, to: i64) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, name);
    params.not_before = OffsetDateTime::now_utc() + Days::days(from);
    params.not_after = OffsetDateTime::now_utc() + Days::days(to);
    params
}

impl Ca {
    fn new() -> Self {
        let key = key();
        let mut params = params("Encore Speaker CA", -1, 3650);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let pem = params.self_signed(&key).unwrap().pem();
        Self { key, pem }
    }

    /// As the firmware does it, with a name that has nothing to do with the test's address.
    fn sign(&self, from: i64, to: i64) -> ServerCert {
        let issuer = Issuer::from_ca_cert_pem(&self.pem, &self.key).unwrap();
        let key = key();
        let mut params = params("encore.local", from, to);
        params.is_ca = IsCa::ExplicitNoCa;
        ServerCert {
            der: params.signed_by(&key, &issuer).unwrap().der().to_vec(),
            key: key.serialize_der(),
        }
    }

    fn fingerprint(&self) -> String {
        let der = rustls_pemfile::certs(&mut self.pem.as_bytes()).next();
        Identity::new(der.unwrap().unwrap()).fingerprint()
    }
}

#[derive(Debug)]
struct Always(Arc<CertifiedKey>);

impl ResolvesServerCert for Always {
    fn resolve(&self, _: ClientHello) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

struct Served {
    acceptor: TlsAcceptor,
    ca_pem: String,
}

/// Notes when the request it belongs to has been given up.
struct Gone(Arc<Mutex<Vec<(String, usize)>>>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.0.lock().unwrap().push(("gone".into(), 0));
    }
}

/// Something that answers at one address, and can be swapped for something else there.
#[derive(Clone)]
struct Speaker {
    address: Address,
    served: Arc<Mutex<Served>>,
    /// Every path asked for, and the length of what came with it.
    seen: Arc<Mutex<Vec<(String, usize)>>>,
}

impl Speaker {
    async fn start(ca: &Ca) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = Address::parse(&listener.local_addr().unwrap().to_string()).unwrap();
        let speaker = Self {
            address,
            served: Arc::new(Mutex::new(served(ca.sign(-1, 825), &ca.pem))),
            seen: Arc::default(),
        };
        let tls = TlsListener(listener, speaker.served.clone());
        let app = speaker.app();
        tokio::spawn(async move { axum::serve(tls, app).await });
        speaker
    }

    fn app(&self) -> Router {
        let served = self.served.clone();
        let seen = self.seen.clone();
        let bodies = self.seen.clone();
        let left = self.seen.clone();
        let echo = |upgrade: WebSocketUpgrade| async {
            upgrade.on_upgrade(|mut socket| async move {
                while let Some(Ok(message)) = socket.recv().await {
                    if message.to_text().is_ok_and(|text| text == "play dead") {
                        std::future::pending::<()>().await;
                    }
                    if socket.send(message).await.is_err() {
                        return;
                    }
                }
            })
        };
        let receive = move |body: Bytes| async move {
            bodies.lock().unwrap().push(("whole".into(), body.len()));
            "got it"
        };
        Router::new()
            .route(
                "/ca.crt",
                get(move || async move { served.lock().unwrap().ca_pem.clone() }),
            )
            .route("/ws", get(echo))
            .route("/api/setup", get(|| async { "{}" }))
            .route(
                "/cover",
                get(|| async { [&b"\xFF\xD8\xFF"[..], b"picture"].concat() }),
            )
            .route("/api/config", post(|body: String| async { body }))
            .route("/api/update", post(receive))
            .route(
                "/api/slow",
                get(move || async move {
                    let _gone = Gone(left);
                    std::future::pending::<()>().await;
                }),
            )
            .route(
                "/api/deaf",
                post(|_: axum::body::Body| std::future::pending::<()>()),
            )
            .route(
                "/api/picky",
                post(|_: Bytes| async { (StatusCode::BAD_REQUEST, "not firmware") }),
            )
            .route(
                "/api/full",
                post(|| async { (StatusCode::PAYLOAD_TOO_LARGE, "too big") }),
            )
            .layer(from_fn(move |request: Request, next: Next| {
                let path = request.uri().path().to_string();
                seen.lock().unwrap().push((path, 0));
                next.run(request)
            }))
    }

    fn becomes(&self, cert: ServerCert, ca_pem: &str) {
        *self.served.lock().unwrap() = served(cert, ca_pem);
        self.seen.lock().unwrap().clear();
    }

    /// What was asked of it, apart from who it is.
    fn was_asked(&self) -> Vec<(String, usize)> {
        let mut seen = self.seen.lock().unwrap().clone();
        seen.retain(|(path, _)| path != "/ca.crt");
        seen
    }
}

fn served(cert: ServerCert, ca_pem: &str) -> Served {
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(cert.key));
    let key = any_supported_type(&key).unwrap();
    let cert = Arc::new(CertifiedKey::new(vec![cert.der.into()], key));
    let config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Always(cert)));
    Served {
        acceptor: TlsAcceptor::from(Arc::new(config)),
        ca_pem: ca_pem.to_string(),
    }
}

struct TlsListener(TcpListener, Arc<Mutex<Served>>);

impl axum::serve::Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<TcpStream>;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (tcp, address) = self.0.accept().await.unwrap();
            let acceptor = self.1.lock().unwrap().acceptor.clone();
            if let Ok(tls) = acceptor.accept(tcp).await {
                return (tls, address);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// An app with an empty memory in a folder of its own.
struct App {
    link: Link,
    file: PathBuf,
}

impl App {
    fn new(name: &str) -> Self {
        let folder = format!("encore-link-{}-{name}", std::process::id());
        let file = std::env::temp_dir().join(folder).join("speakers.json");
        Self {
            link: Link::new(file.clone()),
            file,
        }
    }

    async fn opens(&self, speaker: &Speaker, new: Newcomers) -> Result<(), LinkError> {
        let mut socket = self.link.open(&speaker.address, new).await?;
        socket.outgoing.send("hello".into()).await.unwrap();
        assert_eq!(socket.incoming.recv().await.as_deref(), Some("hello"));
        Ok(())
    }

    async fn asks(&self, speaker: &Speaker) -> Result<Answer, LinkError> {
        let asked = (self.link).request(
            &speaker.address,
            Method::GET,
            "/api/setup",
            None,
            ANSWER_TIMEOUT,
        );
        asked.await
    }

    async fn accepts(&self, speaker: &Speaker, ca: &Ca) -> Result<(), LinkError> {
        let fingerprint = ca.fingerprint();
        self.link.accept(&speaker.address, &fingerprint).await
    }
}

impl Drop for App {
    fn drop(&mut self) {
        std::fs::remove_dir_all(self.file.parent().unwrap()).ok();
    }
}

#[tokio::test]
async fn remembers_the_first_certificate() {
    let app = App::new("first");
    let ca = Ca::new();
    let speaker = Speaker::start(&ca).await;

    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();
    app.opens(&speaker, Newcomers::Refuse).await.unwrap();
    assert_eq!(app.asks(&speaker).await.unwrap().body, "{}");

    // Also after a restart of the app.
    let again = Link::new(app.file.clone());
    again
        .open(&speaker.address, Newcomers::Refuse)
        .await
        .unwrap();
}

#[tokio::test]
async fn refuses_an_unknown_speaker_the_owner_did_not_choose() {
    let app = App::new("unknown");
    let ca = Ca::new();
    let speaker = Speaker::start(&ca).await;
    let new = Err(LinkError::NewSpeaker {
        fingerprint: ca.fingerprint(),
    });

    assert_eq!(app.opens(&speaker, Newcomers::Refuse).await, new);
    assert!(app.asks(&speaker).await.is_err());
    assert_eq!(speaker.was_asked(), []);
    assert!(!app.file.exists());
}

#[tokio::test]
async fn refuses_a_changed_certificate() {
    let app = App::new("changed");
    let (ca, other) = (Ca::new(), Ca::new());
    let speaker = Speaker::start(&ca).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    speaker.becomes(other.sign(-1, 825), &other.pem);
    let changed = LinkError::Changed {
        expected: ca.fingerprint(),
        found: other.fingerprint(),
        known: false,
    };
    // Choosing the address again is not enough to accept it.
    for new in [Newcomers::WelcomeTheFirst, Newcomers::Refuse] {
        assert_eq!(app.opens(&speaker, new).await, Err(changed.clone()));
    }
    assert_eq!(app.asks(&speaker).await, Err(changed.clone()));
    let upload = app.link.upload(&speaker.address, "/api/update", 4).await;
    assert_eq!(upload.err(), Some(changed));
    assert_eq!(speaker.was_asked(), [], "it got something to read");
}

#[tokio::test]
async fn a_stranger_can_not_borrow_the_right_ca() {
    let app = App::new("borrowed-ca");
    let (ca, other) = (Ca::new(), Ca::new());
    let speaker = Speaker::start(&ca).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    speaker.becomes(other.sign(-1, 825), &ca.pem);
    let refused = app.opens(&speaker, Newcomers::WelcomeTheFirst).await;
    assert_eq!(refused, Err(LinkError::NotASpeaker));
    let accepted = app.accepts(&speaker, &ca).await;
    assert_eq!(accepted, Err(LinkError::NotASpeaker));
    assert_eq!(speaker.was_asked(), []);
}

#[tokio::test]
async fn a_copied_certificate_is_worth_nothing_without_its_key() {
    let app = App::new("copied");
    let (ca, other) = (Ca::new(), Ca::new());
    let speaker = Speaker::start(&ca).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    let mut copied = ca.sign(-1, 825);
    copied.key = other.sign(-1, 825).key;
    speaker.becomes(copied, &ca.pem);
    assert!(app
        .opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .is_err());
    assert!(app.asks(&speaker).await.is_err());
    assert_eq!(speaker.was_asked(), []);
}

#[tokio::test]
async fn the_owner_can_accept_the_new_certificate() {
    let app = App::new("accept");
    let (ca, other, third) = (Ca::new(), Ca::new(), Ca::new());
    let speaker = Speaker::start(&ca).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    // What answers now is not what the owner was shown.
    speaker.becomes(third.sign(-1, 825), &third.pem);
    let accepted = app.accepts(&speaker, &other).await;
    assert!(matches!(accepted, Err(LinkError::Changed { .. })));
    assert!(app.opens(&speaker, Newcomers::Refuse).await.is_err());

    speaker.becomes(other.sign(-1, 825), &other.pem);
    app.accepts(&speaker, &other).await.unwrap();
    app.opens(&speaker, Newcomers::Refuse).await.unwrap();

    // The old one is not welcome any more.
    speaker.becomes(ca.sign(-1, 825), &ca.pem);
    let refused = app.opens(&speaker, Newcomers::Refuse).await;
    assert!(matches!(
        refused,
        Err(LinkError::Changed { known: false, .. })
    ));
}

#[tokio::test]
async fn a_renewed_server_certificate_is_the_same_speaker() {
    let app = App::new("renewed");
    let ca = Ca::new();
    let speaker = Speaker::start(&ca).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    speaker.becomes(ca.sign(-1, 100), &ca.pem);
    app.opens(&speaker, Newcomers::Refuse).await.unwrap();
}

#[tokio::test]
async fn only_the_first_speaker_needs_no_confirmation() {
    let app = App::new("second");
    let (ca, other) = (Ca::new(), Ca::new());
    let kitchen = Speaker::start(&ca).await;
    app.opens(&kitchen, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    // It may be new, or somebody who wants to be taken for the first.
    let bedroom = Speaker::start(&other).await;
    let refused = app.opens(&bedroom, Newcomers::WelcomeTheFirst).await;
    let new = LinkError::NewSpeaker {
        fingerprint: other.fingerprint(),
    };
    assert_eq!(refused, Err(new));
    assert_eq!(bedroom.was_asked(), []);

    app.accepts(&bedroom, &other).await.unwrap();
    app.opens(&bedroom, Newcomers::Refuse).await.unwrap();
    app.opens(&kitchen, Newcomers::Refuse).await.unwrap();
}

#[tokio::test]
async fn recognises_a_speaker_at_a_new_address() {
    let app = App::new("moved");
    let (ca, other) = (Ca::new(), Ca::new());
    let kitchen = Speaker::start(&ca).await;
    app.opens(&kitchen, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    let moved = Speaker::start(&ca).await;
    app.opens(&moved, Newcomers::Refuse).await.unwrap();

    // At an address that belongs to another speaker, even a known one has to be confirmed.
    // Otherwise any speaker the owner ever tried could pose as any other.
    let bedroom = Speaker::start(&other).await;
    app.accepts(&bedroom, &other).await.unwrap();
    bedroom.becomes(ca.sign(-1, 825), &ca.pem);
    let refused = app.opens(&bedroom, Newcomers::WelcomeTheFirst).await;
    assert!(matches!(
        refused,
        Err(LinkError::Changed { known: true, .. })
    ));
    app.accepts(&bedroom, &ca).await.unwrap();
    app.opens(&bedroom, Newcomers::Refuse).await.unwrap();
}

#[tokio::test]
async fn wrong_dates_are_refused_and_named() {
    let app = App::new("dates");
    let (ca, other) = (Ca::new(), Ca::new());
    let speaker = Speaker::start(&ca).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    for (from, to) in [(-10, -1), (1, 10)] {
        speaker.becomes(ca.sign(from, to), &ca.pem);
        let refused = app.opens(&speaker, Newcomers::WelcomeTheFirst).await;
        assert_eq!(refused, Err(LinkError::Dates));
    }
    let fresh = App::new("dates-first");
    let refused = fresh.opens(&speaker, Newcomers::WelcomeTheFirst).await;
    assert_eq!(refused, Err(LinkError::Dates));
    assert!(!fresh.file.exists());

    // One that is never valid can't pass for a speaker with wrong dates.
    speaker.becomes(other.sign(10, -10), &ca.pem);
    let refused = app.opens(&speaker, Newcomers::WelcomeTheFirst).await;
    assert_eq!(refused, Err(LinkError::NotASpeaker));

    // Somebody else's outdated certificate is not a matter of dates.
    speaker.becomes(other.sign(-10, -1), &other.pem);
    let refused = app.opens(&speaker, Newcomers::WelcomeTheFirst).await;
    assert!(matches!(refused, Err(LinkError::Changed { .. })));
}

/// The firmware falls back to one when it can't use its own CA, and it may be the same on
/// other speakers.
#[tokio::test]
async fn a_certificate_without_a_ca_is_never_remembered() {
    let app = App::new("alone");
    let ca = Ca::new();
    let speaker = Speaker::start(&ca).await;
    let key = key();
    let alone = params("encore.local", -1, 825).self_signed(&key).unwrap();
    let alone = ServerCert {
        der: alone.der().to_vec(),
        key: key.serialize_der(),
    };
    speaker.becomes(alone, &ca.pem);
    let refused = app.opens(&speaker, Newcomers::WelcomeTheFirst).await;
    assert_eq!(refused, Err(LinkError::NotASpeaker));
    assert!(!app.file.exists());
}

#[tokio::test]
async fn notices_a_speaker_that_went_silent() {
    let app = App::new("silent");
    let speaker = Speaker::start(&Ca::new()).await;
    let opened = app.link.open(&speaker.address, Newcomers::WelcomeTheFirst);
    let mut socket = opened.await.unwrap();
    socket.outgoing.send("play dead".into()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    // From here on the clock jumps ahead whenever nothing happens.
    tokio::time::pause();
    let hour = Duration::from_secs(3600);
    let end = tokio::time::timeout(hour, socket.incoming.recv()).await;
    assert_eq!(end, Ok(None));
}

#[tokio::test]
async fn a_damaged_memory_does_not_make_everybody_new() {
    let app = App::new("damaged");
    let speaker = Speaker::start(&Ca::new()).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    std::fs::write(&app.file, "{").unwrap();
    let refused = app.opens(&speaker, Newcomers::WelcomeTheFirst).await;
    assert!(matches!(refused, Err(LinkError::Memory { .. })));
    assert_eq!(std::fs::read(&app.file).unwrap(), b"{");
}

#[tokio::test]
async fn never_speaks_without_encryption() {
    use tokio::io::AsyncReadExt;
    let app = App::new("plain");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let first_byte = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        tcp.read_u8().await.unwrap()
    });
    let address = Address::parse(&address).unwrap();
    let opened = app.link.open(&address, Newcomers::WelcomeTheFirst).await;
    assert!(matches!(opened, Err(LinkError::Unreachable { .. })));
    assert_eq!(first_byte.await.unwrap(), 0x16, "not a TLS handshake");
}

#[tokio::test]
async fn requests_carry_their_json() {
    let app = App::new("json");
    let speaker = Speaker::start(&Ca::new()).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();
    let json = r#"{"a":1}"#.to_string();
    let sent = (app.link).request(
        &speaker.address,
        Method::POST,
        "/api/config",
        Some(json.clone()),
        ANSWER_TIMEOUT,
    );
    assert_eq!(
        sent.await,
        Ok(Answer {
            status: 200,
            body: json
        })
    );
}

#[tokio::test]
async fn uploads_arrive_whole_or_not_at_all() {
    let app = App::new("upload");
    let speaker = Speaker::start(&Ca::new()).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();
    let start = |path, size| app.link.upload(&speaker.address, path, size);
    let whole = |size| ("whole".to_string(), size);

    let mut upload = start("/api/update", 300_000).await.unwrap();
    for _ in 0..3 {
        assert!(upload.send(vec![7; 100_000]).await);
    }
    assert_eq!(upload.finish().await.unwrap().body, "got it");
    assert!(speaker.was_asked().contains(&whole(300_000)));

    speaker.seen.lock().unwrap().clear();
    let mut upload = start("/api/update", 300_000).await.unwrap();
    assert!(upload.send(vec![7; 100_000]).await);
    assert!(upload.finish().await.is_err());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(speaker.was_asked().iter().all(|(path, _)| path != "whole"));
}

#[tokio::test]
async fn an_upload_the_speaker_refuses_ends() {
    let app = App::new("refused-upload");
    let speaker = Speaker::start(&Ca::new()).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();

    let upload = app.link.upload(&speaker.address, "/api/picky", 1000);
    let mut upload = upload.await.unwrap();
    upload.send(vec![7; 1000]).await;
    let answer = upload.finish().await.unwrap();
    assert_eq!((answer.status, answer.body.as_str()), (400, "not firmware"));

    // One that hangs up in the middle. Whether its answer still gets through is up to TCP.
    let upload = app.link.upload(&speaker.address, "/api/full", 50_000_000);
    let mut upload = upload.await.unwrap();
    while upload.send(vec![7; 100_000]).await {}
    assert!(!upload.finish().await.is_ok_and(|answer| answer.ok()));
}

#[tokio::test]
async fn pictures_come_over_the_checked_connection() {
    let app = App::new("picture");
    let (ca, other) = (Ca::new(), Ca::new());
    let speaker = Speaker::start(&ca).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();
    let get = |path| app.link.picture(&speaker.address, path);

    let picture = get("/cover").await.unwrap();
    assert_eq!(picture, "data:image/jpeg;base64,/9j/cGljdHVyZQ==");
    assert!(get("/api/setup").await.is_err(), "that is no picture");

    speaker.becomes(other.sign(-1, 825), &other.pem);
    assert!(matches!(
        get("/cover").await,
        Err(LinkError::Changed { .. })
    ));
    assert_eq!(speaker.was_asked(), []);
}

#[tokio::test]
async fn a_request_that_takes_too_long_is_called_off() {
    let app = App::new("slow");
    let speaker = Speaker::start(&Ca::new()).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();
    let limit = Duration::from_millis(500);
    let asked = (app.link).request(&speaker.address, Method::GET, "/api/slow", None, limit);
    assert!(matches!(asked.await, Err(LinkError::Unreachable { .. })));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let gone = ("gone".to_string(), 0);
    assert!(speaker.was_asked().contains(&gone), "it still goes on");
}

#[tokio::test]
async fn an_upload_to_a_speaker_that_went_silent_ends() {
    let app = App::new("deaf");
    let speaker = Speaker::start(&Ca::new()).await;
    app.opens(&speaker, Newcomers::WelcomeTheFirst)
        .await
        .unwrap();
    let upload = app.link.upload(&speaker.address, "/api/deaf", 1 << 40);
    let mut upload = upload.await.unwrap();

    // The clock jumps ahead as soon as nothing moves any more.
    tokio::time::pause();
    let begin = tokio::time::Instant::now();
    while upload.send(vec![7; 1_000_000]).await {}
    assert!(upload.finish().await.is_err());
    assert!(begin.elapsed() < Duration::from_secs(5 * 60));
}
