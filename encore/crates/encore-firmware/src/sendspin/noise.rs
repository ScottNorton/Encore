//! Sendspin RC1 Noise `KKpsk2` handshake (client as responder) and encrypted transport.
//!
//! Pure-Rust implementation of `Noise_KKpsk2_25519_ChaChaPoly_SHA256` (Noise Protocol
//! Framework Rev 34) built directly on the `chacha20poly1305`, `curve25519-dalek`,
//! `hmac`, `sha2`, and `getrandom` crates already present in Encore's `Cargo.lock`
//! (zero new external dependencies), verified against the official Cacophony test vector.
//!
//! Implements Sendspin spec §7–§8:
//! - Persistent 32-byte Curve25519 identity key (`client_id` = 43-char base64url pubkey)
//! - Exact wire-byte prologue (`client/init` || `server/init`)
//! - Sentinel PSK fallback (`SHA-256("sendspin-sentinel-psk-v1")`)
//! - Noise transport encryptor/decryptor with spec §8.2 fragmentation & reassembly
//! - In-band re-handshake support (§7.8) using prior handshake hash as prologue

use super::protocol::{
    parse_incoming_json, ClientInit, IncomingMessage, NoiseHandshake, OutgoingMessage, PskCategory,
    BIN_TYPE_FRAGMENT, BIN_TYPE_JSON, CIPHER_SUITE_CHACHA, PROTOCOL_VERSION,
};
use anyhow::{anyhow, bail, Context, Result};
use axum::extract::ws::{Message as WsMessage, WebSocket};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use curve25519_dalek::montgomery::MontgomeryPoint;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tracing::{debug, info};

type HmacSha256 = Hmac<Sha256>;

const NOISE_PROTOCOL_NAME: &[u8] = b"Noise_KKpsk2_25519_ChaChaPoly_SHA256";
const PSK_ID_LABEL: &[u8] = b"sendspin-psk-id-v1";
const NOISE_MAX_MESSAGE: usize = 65535;
const AEAD_TAG: usize = 16;
/// Largest plaintext of one Noise transport message (type byte included).
const MAX_PLAINTEXT: usize = NOISE_MAX_MESSAGE - AEAD_TAG;

const FRAGMENT_LAST: u8 = 0x01;
const FRAGMENT_FIRST: u8 = 0x02;
const FRAGMENT_RESERVED: u8 = 0xFC;
/// Cap reassembled payloads to protect the Invoke's 248 MB RAM.
const MAX_REASSEMBLED: usize = 4 * 1024 * 1024;

/// Per-step handshake timeout (spec §7.7 recommends 30 seconds).
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// `SHA-256("sendspin-sentinel-psk-v1")` (spec §7.4).
pub const SENTINEL_PSK: [u8; 32] = [
    0x1b, 0x5e, 0x24, 0xdb, 0xc1, 0xae, 0xd9, 0x5f, 0xc2, 0xa5, 0xa3, 0x38, 0xa9, 0x0c, 0x05, 0xdf,
    0x44, 0xbd, 0x10, 0xf5, 0xec, 0x1f, 0x4c, 0xd6, 0x6c, 0xbf, 0x86, 0x27, 0x27, 0x67, 0xb9, 0xd3,
];

/// Derive `psk_id = base64url(SHA-256("sendspin-psk-id-v1" || psk))` (spec §7.4).
pub fn compute_psk_id(psk: &[u8; 32]) -> String {
    let digest = Sha256::new()
        .chain_update(PSK_ID_LABEL)
        .chain_update(psk)
        .finalize();
    URL_SAFE_NO_PAD.encode(digest)
}

// ---------------------------------------------------------------------------
// Minimal Noise_KKpsk2_25519_ChaChaPoly_SHA256 primitives (Noise Rev 34)
// ---------------------------------------------------------------------------

fn random_key32() -> Result<[u8; 32]> {
    let mut k = [0u8; 32];
    getrandom::getrandom(&mut k).map_err(|e| anyhow!("CSPRNG failure: {e}"))?;
    Ok(k)
}

fn dh_x25519(private: &[u8; 32], public: &[u8; 32]) -> Result<[u8; 32]> {
    let shared = MontgomeryPoint(*public).mul_clamped(*private).to_bytes();
    // Reject low-order / all-zero shared secrets (RFC 7748 §6.1).
    if shared.iter().all(|&b| b == 0) {
        bail!("Noise X25519 produced all-zero shared secret");
    }
    Ok(shared)
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    let out = mac.finalize().into_bytes();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

fn hkdf2(ck: &[u8; 32], ikm: &[u8]) -> ([u8; 32], [u8; 32]) {
    let temp = hmac_sha256(ck, &[ikm]);
    let o1 = hmac_sha256(&temp, &[&[0x01]]);
    let o2 = hmac_sha256(&temp, &[&o1, &[0x02]]);
    (o1, o2)
}

fn hkdf3(ck: &[u8; 32], ikm: &[u8]) -> ([u8; 32], [u8; 32], [u8; 32]) {
    let temp = hmac_sha256(ck, &[ikm]);
    let o1 = hmac_sha256(&temp, &[&[0x01]]);
    let o2 = hmac_sha256(&temp, &[&o1, &[0x02]]);
    let o3 = hmac_sha256(&temp, &[&o2, &[0x03]]);
    (o1, o2, o3)
}

fn noise_nonce(n: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..12].copy_from_slice(&n.to_le_bytes());
    nonce
}

/// Noise CipherState for ChaChaPoly (RFC 7539 / Noise §5.1).
#[derive(Clone)]
pub struct CipherState {
    key: Option<[u8; 32]>,
    nonce: u64,
}

impl CipherState {
    fn empty() -> Self {
        Self {
            key: None,
            nonce: 0,
        }
    }

    fn with_key(key: [u8; 32]) -> Self {
        Self {
            key: Some(key),
            nonce: 0,
        }
    }

    fn set_key(&mut self, key: [u8; 32]) {
        self.key = Some(key);
        self.nonce = 0;
    }

    pub fn encrypt_with_ad(&mut self, ad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
        let Some(k) = self.key else {
            return Ok(plaintext.to_vec());
        };
        if self.nonce == u64::MAX {
            bail!("Noise TX nonce exhausted");
        }
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&k));
        let n = noise_nonce(self.nonce);
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&n),
                Payload {
                    msg: plaintext,
                    aad: ad,
                },
            )
            .map_err(|_| anyhow!("Noise AEAD encrypt failed"))?;
        self.nonce += 1;
        Ok(ct)
    }

    pub fn decrypt_with_ad(&mut self, ad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>> {
        let Some(k) = self.key else {
            return Ok(ciphertext.to_vec());
        };
        if self.nonce == u64::MAX {
            bail!("Noise RX nonce exhausted");
        }
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&k));
        let n = noise_nonce(self.nonce);
        let pt = cipher
            .decrypt(
                Nonce::from_slice(&n),
                Payload {
                    msg: ciphertext,
                    aad: ad,
                },
            )
            .map_err(|_| anyhow!("Noise AEAD decrypt failed"))?;
        self.nonce += 1;
        Ok(pt)
    }
}

/// Noise SymmetricState (Noise Rev 34 §5.2).
struct SymmetricState {
    cipher: CipherState,
    ck: [u8; 32],
    h: [u8; 32],
}

impl SymmetricState {
    fn initialize(protocol_name: &[u8]) -> Self {
        let mut h = [0u8; 32];
        if protocol_name.len() <= 32 {
            h[..protocol_name.len()].copy_from_slice(protocol_name);
        } else {
            let digest = Sha256::digest(protocol_name);
            h.copy_from_slice(&digest);
        }
        Self {
            cipher: CipherState::empty(),
            ck: h,
            h,
        }
    }

    fn mix_hash(&mut self, data: &[u8]) {
        let digest = Sha256::new()
            .chain_update(self.h)
            .chain_update(data)
            .finalize();
        self.h.copy_from_slice(&digest);
    }

    fn mix_key(&mut self, ikm: &[u8]) {
        let (ck, temp_k) = hkdf2(&self.ck, ikm);
        self.ck = ck;
        self.cipher.set_key(temp_k);
    }

    fn mix_key_and_hash(&mut self, ikm: &[u8]) {
        let (ck, temp_h, temp_k) = hkdf3(&self.ck, ikm);
        self.ck = ck;
        self.mix_hash(&temp_h);
        self.cipher.set_key(temp_k);
    }

    fn encrypt_and_hash(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let ct = self.cipher.encrypt_with_ad(&self.h, plaintext)?;
        self.mix_hash(&ct);
        Ok(ct)
    }

    fn decrypt_and_hash(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let pt = self.cipher.decrypt_with_ad(&self.h, ciphertext)?;
        self.mix_hash(ciphertext);
        Ok(pt)
    }

    fn split(self) -> (CipherState, CipherState, [u8; 32]) {
        let (k1, k2) = hkdf2(&self.ck, &[]);
        (CipherState::with_key(k1), CipherState::with_key(k2), self.h)
    }
}

/// Persistent Curve25519 static keypair; its public key is the Sendspin `client_id`.
#[derive(Clone)]
pub struct Identity {
    private: [u8; 32],
    public: [u8; 32],
}

impl Identity {
    /// Generate a fresh random identity keypair (CSPRNG).
    pub fn generate() -> Result<Self> {
        Ok(Self::from_private(random_key32()?))
    }

    /// Construct from a raw 32-byte private key, deriving the Curve25519 public key.
    pub fn from_private(private: [u8; 32]) -> Self {
        let public = MontgomeryPoint::mul_base_clamped(private).to_bytes();
        Self { private, public }
    }

    /// Load persisted 32-byte private key from `path`, or create and atomically save one
    /// with owner-only (`0600`) permissions on Unix.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if let Ok(bytes) = std::fs::read(path) {
            if bytes.len() == 32 {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = std::fs::metadata(path) {
                        if meta.permissions().mode() & 0o077 != 0 {
                            let _ = std::fs::set_permissions(
                                path,
                                std::fs::Permissions::from_mode(0o600),
                            );
                        }
                    }
                }
                let mut priv_key = [0u8; 32];
                priv_key.copy_from_slice(&bytes);
                return Ok(Self::from_private(priv_key));
            }
        }
        let id = Self::generate()?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(mut file) = options.open(&tmp) {
            use std::io::Write;
            if file.write_all(&id.private).is_ok() && file.sync_all().is_ok() {
                drop(file);
                let _ = std::fs::rename(&tmp, path);
            }
        }
        Ok(id)
    }

    /// 43-character unpadded base64url public key (`client_id`).
    pub fn client_id(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.public)
    }
}

#[derive(Deserialize)]
struct Message1Payload {
    psk_id: String,
    psk_category: PskCategory,
}

/// Completed Noise transport session.
pub struct NoiseSession {
    pub server_id: String,
    pub server_key: [u8; 32],
    pub psk_category: PskCategory,
    pub handshake_hash: Vec<u8>,
    pub encryptor: NoiseEncryptor,
    pub decryptor: NoiseDecryptor,
}

/// Encrypts outgoing Sendspin transport messages with spec §8.2 fragmentation.
pub struct NoiseEncryptor {
    cipher: CipherState,
}

impl NoiseEncryptor {
    pub fn seal(&mut self, msg_type: u8, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        fragment(msg_type, payload)
            .into_iter()
            .map(|plaintext| self.cipher.encrypt_with_ad(&[], &plaintext))
            .collect()
    }

    pub fn seal_json(&mut self, msg: &OutgoingMessage) -> Result<Vec<Vec<u8>>> {
        let json = serde_json::to_vec(msg)?;
        self.seal(BIN_TYPE_JSON, &json)
    }
}

fn fragment(msg_type: u8, payload: &[u8]) -> Vec<Vec<u8>> {
    if payload.len() < MAX_PLAINTEXT {
        let mut buf = Vec::with_capacity(1 + payload.len());
        buf.push(msg_type);
        buf.extend_from_slice(payload);
        return vec![buf];
    }

    let (first, mut rest) = payload.split_at(MAX_PLAINTEXT - 3);
    let mut first_buf = Vec::with_capacity(3 + first.len());
    first_buf.push(BIN_TYPE_FRAGMENT);
    first_buf.push(FRAGMENT_FIRST);
    first_buf.push(msg_type);
    first_buf.extend_from_slice(first);
    let mut fragments = vec![first_buf];

    while !rest.is_empty() {
        let take = rest.len().min(MAX_PLAINTEXT - 2);
        let (data, tail) = rest.split_at(take);
        let mut frag = Vec::with_capacity(2 + data.len());
        frag.push(BIN_TYPE_FRAGMENT);
        frag.push(0);
        frag.extend_from_slice(data);
        fragments.push(frag);
        rest = tail;
    }

    if let Some(last) = fragments.last_mut() {
        last[1] |= FRAGMENT_LAST;
    }
    fragments
}

/// Decrypts incoming Noise binary messages and reassembles spec §8.2 fragments.
pub struct NoiseDecryptor {
    cipher: CipherState,
    reassembly: Option<Vec<u8>>,
}

impl NoiseDecryptor {
    /// Decrypt one WebSocket binary frame. Returns `Ok(None)` while a fragmented message
    /// is still in flight; returns `Ok(Some(plaintext))` with `plaintext[0]` as the
    /// binary message type once complete.
    pub fn open(&mut self, ciphertext: &[u8]) -> Result<Option<Vec<u8>>> {
        let plaintext = self.cipher.decrypt_with_ad(&[], ciphertext)?;
        match plaintext.first() {
            None => bail!("Sendspin: empty decrypted binary message"),
            Some(&BIN_TYPE_FRAGMENT) => self.reassemble(&plaintext),
            Some(_) if self.reassembly.is_some() => {
                bail!("Sendspin: non-fragment message interleaved with fragmented message")
            }
            Some(_) => Ok(Some(plaintext)),
        }
    }

    fn reassemble(&mut self, fragment: &[u8]) -> Result<Option<Vec<u8>>> {
        let flags = *fragment
            .get(1)
            .ok_or_else(|| anyhow!("Sendspin: fragment missing flags byte"))?;
        if flags & FRAGMENT_RESERVED != 0 {
            bail!("Sendspin: fragment has reserved flag bits set ({flags:#04x})");
        }
        if flags & FRAGMENT_FIRST != 0 {
            let orig_type = *fragment
                .get(2)
                .ok_or_else(|| anyhow!("Sendspin: first fragment missing orig_type"))?;
            if orig_type == BIN_TYPE_FRAGMENT || self.reassembly.is_some() {
                bail!("Sendspin: malformed first fragment sequence");
            }
            let mut buf = Vec::with_capacity(1 + fragment.len() - 3);
            buf.push(orig_type);
            buf.extend_from_slice(&fragment[3..]);
            self.reassembly = Some(buf);
        } else {
            let buf = self
                .reassembly
                .as_mut()
                .ok_or_else(|| anyhow!("Sendspin: continuation fragment with none in flight"))?;
            let add_len = fragment.len() - 2;
            if buf.len() + add_len > MAX_REASSEMBLED {
                bail!("Sendspin: fragmented message exceeds limit");
            }
            buf.extend_from_slice(&fragment[2..]);
        }

        if flags & FRAGMENT_LAST != 0 {
            Ok(self.reassembly.take())
        } else {
            Ok(None)
        }
    }
}

/// Helper: receive the next non-control WebSocket message within `HANDSHAKE_TIMEOUT`.
async fn next_ws_frame(socket: &mut WebSocket) -> Result<WsMessage> {
    loop {
        let next = tokio::time::timeout(HANDSHAKE_TIMEOUT, socket.recv())
            .await
            .map_err(|_| anyhow!("Sendspin: handshake timed out"))?;
        match next {
            Some(Ok(WsMessage::Ping(data))) => {
                let _ = socket.send(WsMessage::Pong(data)).await;
            }
            Some(Ok(WsMessage::Pong(_))) => continue,
            Some(Ok(WsMessage::Close(_))) | None => {
                bail!("Sendspin: peer closed connection during handshake")
            }
            Some(Ok(msg)) => return Ok(msg),
            Some(Err(e)) => bail!("Sendspin: WebSocket error during handshake: {e}"),
        }
    }
}

/// Perform the Sendspin RC1 initial cleartext + Noise `KKpsk2` handshake over an Axum WebSocket.
pub async fn perform_handshake(
    socket: &mut WebSocket,
    identity: &Identity,
) -> Result<NoiseSession> {
    // 1. Client -> Server: client/init (cleartext WebSocket text)
    let client_init = serde_json::to_string(&OutgoingMessage::ClientInit(ClientInit {
        client_id: identity.client_id(),
        version: PROTOCOL_VERSION,
        suite: CIPHER_SUITE_CHACHA.to_string(),
    }))?;
    debug!("Sendspin: sending client/init");
    socket
        .send(WsMessage::Text(client_init.clone().into()))
        .await
        .context("send client/init")?;

    // 2. Server -> Client: server/init (cleartext WebSocket text)
    let server_init_raw = match next_ws_frame(socket).await? {
        WsMessage::Text(t) => t.to_string(),
        other => bail!("Sendspin: expected text server/init, got {other:?}"),
    };
    let server_id = match parse_incoming_json(server_init_raw.as_bytes())? {
        IncomingMessage::ServerInit(init) if init.version == PROTOCOL_VERSION => init.server_id,
        IncomingMessage::ServerError(err) => {
            bail!("Sendspin: server rejected client/init: {}", err.reason);
        }
        other => bail!("Sendspin: unexpected message instead of server/init: {other:?}"),
    };

    let server_key_vec = URL_SAFE_NO_PAD
        .decode(&server_id)
        .context("decode server_id base64url")?;
    let server_key: [u8; 32] = server_key_vec
        .try_into()
        .map_err(|_| anyhow!("Sendspin: server_id is not a 32-byte Curve25519 key"))?;

    // Exact raw wire bytes of client/init || server/init form the Noise prologue (§7.6).
    let mut prologue = Vec::with_capacity(client_init.len() + server_init_raw.len());
    prologue.extend_from_slice(client_init.as_bytes());
    prologue.extend_from_slice(server_init_raw.as_bytes());

    // 3. Server -> Client: noise/handshake (message 1, cleartext WebSocket text)
    let msg1_raw = match next_ws_frame(socket).await? {
        WsMessage::Text(t) => t.to_string(),
        other => bail!("Sendspin: expected text noise/handshake msg1, got {other:?}"),
    };
    let msg1_bytes = match parse_incoming_json(msg1_raw.as_bytes())? {
        IncomingMessage::NoiseHandshake(h) => URL_SAFE_NO_PAD
            .decode(&h.data)
            .context("decode noise message 1 base64url")?,
        other => bail!("Sendspin: expected noise/handshake msg1, got {other:?}"),
    };

    let (msg2_bytes, session) = complete_responder_handshake(
        identity,
        &server_id,
        server_key,
        &prologue,
        &msg1_bytes,
        true,
    )?;

    // 4. Client -> Server: noise/handshake (message 2, cleartext WebSocket text)
    let msg2_json = serde_json::to_string(&OutgoingMessage::NoiseHandshake(NoiseHandshake {
        data: URL_SAFE_NO_PAD.encode(&msg2_bytes),
    }))?;
    socket
        .send(WsMessage::Text(msg2_json.into()))
        .await
        .context("send noise/handshake msg2")?;

    Ok(session)
}

/// Core Noise `KKpsk2_25519_ChaChaPoly_SHA256` responder step with injectable ephemeral
/// key & payload (used by both production handshake and deterministic Cacophony vector tests).
fn responder_kkpsk2_raw(
    local_static: &Identity,
    remote_static_pub: [u8; 32],
    prologue: &[u8],
    msg1: &[u8],
    local_ephemeral_priv: [u8; 32],
    select_psk: impl FnOnce(&[u8]) -> Result<([u8; 32], PskCategory)>,
    msg2_payload: &[u8],
) -> Result<(Vec<u8>, PskCategory, [u8; 32], CipherState, CipherState)> {
    if msg1.len() < 32 + AEAD_TAG || msg1.len() > NOISE_MAX_MESSAGE {
        bail!("Noise message 1 invalid length: {}", msg1.len());
    }

    let mut ss = SymmetricState::initialize(NOISE_PROTOCOL_NAME);
    ss.mix_hash(prologue);
    // KK pre-message: -> s, <- s
    ss.mix_hash(&remote_static_pub);
    ss.mix_hash(&local_static.public);

    // Message 1 (-> e, es, ss):
    let mut re = [0u8; 32];
    re.copy_from_slice(&msg1[..32]);
    ss.mix_hash(&re);
    // Noise Rev 34 §9.2: in a PSK handshake, every `e` token calls MixKey(e.pub) after MixHash.
    ss.mix_key(&re);
    ss.mix_key(&dh_x25519(&local_static.private, &re)?);
    ss.mix_key(&dh_x25519(&local_static.private, &remote_static_pub)?);
    let msg1_plain = ss.decrypt_and_hash(&msg1[32..])?;

    let (psk, psk_category) = select_psk(&msg1_plain)?;

    // Message 2 (<- e, ee, se, psk):
    let e_pub = MontgomeryPoint::mul_base_clamped(local_ephemeral_priv).to_bytes();
    ss.mix_hash(&e_pub);
    ss.mix_key(&e_pub);
    ss.mix_key(&dh_x25519(&local_ephemeral_priv, &re)?);
    ss.mix_key(&dh_x25519(&local_ephemeral_priv, &remote_static_pub)?);
    ss.mix_key_and_hash(&psk);
    let ct2 = ss.encrypt_and_hash(msg2_payload)?;

    let mut msg2 = Vec::with_capacity(32 + ct2.len());
    msg2.extend_from_slice(&e_pub);
    msg2.extend_from_slice(&ct2);

    // Split: c1 = initiator->responder (our RX), c2 = responder->initiator (our TX).
    let (rx_cipher, tx_cipher, h) = ss.split();
    Ok((msg2, psk_category, h, tx_cipher, rx_cipher))
}

/// Run the cryptographic half of the Noise `KKpsk2` responder handshake.
///
/// Used both for the initial handshake (`allow_sentinel_fallback = true`) and for
/// in-band re-handshakes (`allow_sentinel_fallback = false`, spec §7.5 & §7.8).
pub fn complete_responder_handshake(
    identity: &Identity,
    server_id: &str,
    server_key: [u8; 32],
    prologue: &[u8],
    msg1_bytes: &[u8],
    allow_sentinel_fallback: bool,
) -> Result<(Vec<u8>, NoiseSession)> {
    let e_priv = random_key32()?;
    let (msg2_bytes, psk_category, handshake_hash, tx_cipher, rx_cipher) = responder_kkpsk2_raw(
        identity,
        server_key,
        prologue,
        msg1_bytes,
        e_priv,
        |msg1_plain| {
            let payload: Message1Payload =
                serde_json::from_slice(msg1_plain).context("malformed Noise message 1 payload")?;
            let sentinel_id = compute_psk_id(&SENTINEL_PSK);
            if payload.psk_category == PskCategory::Sentinel && payload.psk_id == sentinel_id {
                Ok((SENTINEL_PSK, PskCategory::Sentinel))
            } else if allow_sentinel_fallback {
                info!(
                    "Sendspin: no stored {:?} PSK matching server's psk_id; falling back to Sentinel PSK",
                    payload.psk_category
                );
                Ok((SENTINEL_PSK, PskCategory::Sentinel))
            } else {
                bail!(
                    "Sendspin: re-handshake referenced unknown {:?} PSK",
                    payload.psk_category
                );
            }
        },
        b"{}",
    )?;

    Ok((
        msg2_bytes,
        NoiseSession {
            server_id: server_id.to_string(),
            server_key,
            psk_category,
            handshake_hash: handshake_hash.to_vec(),
            encryptor: NoiseEncryptor { cipher: tx_cipher },
            decryptor: NoiseDecryptor {
                cipher: rx_cipher,
                reassembly: None,
            },
        },
    ))
}

/// Send an encrypted JSON message over an Axum WebSocket.
pub async fn send_encrypted_json(
    socket: &mut WebSocket,
    encryptor: &mut NoiseEncryptor,
    msg: &OutgoingMessage,
) -> Result<()> {
    for frame in encryptor.seal_json(msg)? {
        socket
            .send(WsMessage::Binary(frame.into()))
            .await
            .context("send encrypted Sendspin frame")?;
    }
    Ok(())
}

/// Server-side Noise `KKpsk2` initiator helper for unit & loopback integration tests.
#[cfg(test)]
pub struct TestInitiator {
    ss: SymmetricState,
    local_static: Identity,
    local_ephemeral_priv: [u8; 32],
    remote_static_pub: [u8; 32],
    psk: [u8; 32],
}

#[cfg(test)]
impl TestInitiator {
    pub fn new(
        local_static: Identity,
        local_ephemeral_priv: [u8; 32],
        remote_static_pub: [u8; 32],
        prologue: &[u8],
        psk: [u8; 32],
    ) -> Self {
        let mut ss = SymmetricState::initialize(NOISE_PROTOCOL_NAME);
        ss.mix_hash(prologue);
        ss.mix_hash(&local_static.public);
        ss.mix_hash(&remote_static_pub);
        Self {
            ss,
            local_static,
            local_ephemeral_priv,
            remote_static_pub,
            psk,
        }
    }

    pub fn write_message1(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        let e_pub = MontgomeryPoint::mul_base_clamped(self.local_ephemeral_priv).to_bytes();
        self.ss.mix_hash(&e_pub);
        self.ss.mix_key(&e_pub);
        self.ss.mix_key(&dh_x25519(
            &self.local_ephemeral_priv,
            &self.remote_static_pub,
        )?);
        self.ss.mix_key(&dh_x25519(
            &self.local_static.private,
            &self.remote_static_pub,
        )?);
        let ct = self.ss.encrypt_and_hash(payload)?;
        let mut out = Vec::with_capacity(32 + ct.len());
        out.extend_from_slice(&e_pub);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn read_message2(
        mut self,
        msg2: &[u8],
    ) -> Result<(Vec<u8>, [u8; 32], NoiseEncryptor, NoiseDecryptor)> {
        let mut re = [0u8; 32];
        re.copy_from_slice(&msg2[..32]);
        self.ss.mix_hash(&re);
        self.ss.mix_key(&re);
        self.ss
            .mix_key(&dh_x25519(&self.local_ephemeral_priv, &re)?);
        self.ss
            .mix_key(&dh_x25519(&self.local_static.private, &re)?);
        self.ss.mix_key_and_hash(&self.psk);
        let pt = self.ss.decrypt_and_hash(&msg2[32..])?;
        let (tx_cipher, rx_cipher, h) = self.ss.split();
        Ok((
            pt,
            h,
            NoiseEncryptor { cipher: tx_cipher },
            NoiseDecryptor {
                cipher: rx_cipher,
                reassembly: None,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn decode_hex32(s: &str) -> [u8; 32] {
        decode_hex(s).try_into().unwrap()
    }

    /// Official Cacophony test vector for `Noise_KKpsk2_25519_ChaChaPoly_SHA256`
    /// (verified bit-for-bit across handshake msg1, msg2, handshake_hash, and 4 transport messages).
    #[test]
    fn matches_official_cacophony_kkpsk2_test_vector() {
        let prologue = decode_hex("4a6f686e2047616c74");
        let psk = decode_hex32("54686973206973206d7920417573747269616e20706572737065637469766521");
        let init_static = Identity::from_private(decode_hex32(
            "e61ef9919cde45dd5f82166404bd08e38bceb5dfdfded0a34c8df7ed542214d1",
        ));
        let init_eph =
            decode_hex32("893e28b9dc6ca8d611ab664754b8ceb7bac5117349a4439a6b0569da977c464a");
        let resp_static = Identity::from_private(decode_hex32(
            "4a3acbfdb163dec651dfa3194dece676d437029c62a408b4c5ea9114246e4893",
        ));
        let resp_eph =
            decode_hex32("bbdb4cdbd309f1a1f2e1456967fe288cadd6f712d65dc7b7793d5e63da6b375b");

        assert_eq!(
            init_static.public,
            decode_hex32("6bc3822a2aa7f4e6981d6538692b3cdf3e6df9eea6ed269eb41d93c22757b75a")
        );
        assert_eq!(
            resp_static.public,
            decode_hex32("31e0303fd6418d2f8c0e78b91f22e8caed0fbe48656dcf4767e4834f701b8f62")
        );

        let expected_h =
            decode_hex32("7f3c5fdcdd3767e2835473a2683971490339f5bbeee82c3690bc606e14db70ed");
        let p0 = decode_hex("4c756477696720766f6e204d69736573");
        let c0 = decode_hex(
            "ca35def5ae56cec33dc2036731ab14896bc4c75dbb07a61f879f8e3afa4c7944\
             babf6443250c604872e33233c3b9a29df5c6d334ae2d53f1bd7f0b265a716b37",
        );
        let p1 = decode_hex("4d757272617920526f746862617264");
        let c1 = decode_hex(
            "95ebc60d2b1fa672c1f46a8aa265ef51bfe38e7ccb39ec5be34069f144808843\
             66a1f5f0d79fe93ae476bd1897a7a8ae92764898aa5d49e07b5849f35865ba",
        );

        // Initiator writes msg1
        let mut init = TestInitiator::new(
            init_static.clone(),
            init_eph,
            resp_static.public,
            &prologue,
            psk,
        );
        let msg1 = init.write_message1(&p0).unwrap();
        assert_eq!(msg1, c0, "Noise msg1 must match Cacophony vector");

        // Responder reads msg1 and writes msg2
        let (msg2, _cat, resp_h, mut resp_tx, mut resp_rx) = responder_kkpsk2_raw(
            &resp_static,
            init_static.public,
            &prologue,
            &msg1,
            resp_eph,
            |plain| {
                assert_eq!(plain, p0.as_slice());
                Ok((psk, PskCategory::Sentinel))
            },
            &p1,
        )
        .unwrap();
        assert_eq!(msg2, c1, "Noise msg2 must match Cacophony vector");
        assert_eq!(resp_h, expected_h, "handshake hash must match vector");

        // Initiator reads msg2
        let (pt1, init_h, mut init_tx, mut init_rx) = init.read_message2(&msg2).unwrap();
        assert_eq!(pt1, p1);
        assert_eq!(init_h, expected_h);

        // Transport messages 3..6 (alternating initiator->responder and responder->initiator)
        let p2 = decode_hex("462e20412e20486179656b");
        let c2 = decode_hex("2eb2686b8814a7c0178fe18bfeeafe3e07312d69486d45e6572546");
        let ct2 = init_tx.cipher.encrypt_with_ad(&[], &p2).unwrap();
        assert_eq!(ct2, c2);
        assert_eq!(resp_rx.decrypt_with_ad(&[], &ct2).unwrap(), p2);

        let p3 = decode_hex("4361726c204d656e676572");
        let c3 = decode_hex("eea5791a890cd573a5c2e2345a8f98b0d1f0727acd24584fcddde5");
        let ct3 = resp_tx.encrypt_with_ad(&[], &p3).unwrap();
        assert_eq!(ct3, c3);
        assert_eq!(init_rx.cipher.decrypt_with_ad(&[], &ct3).unwrap(), p3);

        let p4 = decode_hex("4a65616e2d426170746973746520536179");
        let c4 = decode_hex("ab2e1a411abaaa3df9cb497dffe4cfb70af6c71f0815b3c33b35e22329dee72f3e");
        let ct4 = init_tx.cipher.encrypt_with_ad(&[], &p4).unwrap();
        assert_eq!(ct4, c4);
        assert_eq!(resp_rx.decrypt_with_ad(&[], &ct4).unwrap(), p4);

        let p5 = decode_hex("457567656e2042f6686d20766f6e2042617765726b");
        let c5 = decode_hex(
            "ed22a0392c6afbfd6a6adea92b1faf13c4df24072f7060a20b1500609621c6957ac86d82f9",
        );
        let ct5 = resp_tx.encrypt_with_ad(&[], &p5).unwrap();
        assert_eq!(ct5, c5);
        assert_eq!(init_rx.cipher.decrypt_with_ad(&[], &ct5).unwrap(), p5);
    }

    fn test_pair() -> (NoiseEncryptor, NoiseDecryptor) {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let prologue = b"prologue-bytes";
        let mut init = TestInitiator::new(
            server_id.clone(),
            random_key32().unwrap(),
            client_id.public,
            prologue,
            SENTINEL_PSK,
        );
        let msg1_payload = serde_json::json!({
            "psk_id": compute_psk_id(&SENTINEL_PSK),
            "psk_category": "sn",
        })
        .to_string();
        let msg1 = init.write_message1(msg1_payload.as_bytes()).unwrap();
        let (msg2, client_session) = complete_responder_handshake(
            &client_id,
            &server_id.client_id(),
            server_id.public,
            prologue,
            &msg1,
            true,
        )
        .unwrap();
        let (pt2, _, server_enc, _) = init.read_message2(&msg2).unwrap();
        assert_eq!(pt2, b"{}");
        (server_enc, client_session.decryptor)
    }

    #[test]
    fn sentinel_constants_match_spec() {
        assert_eq!(
            Sha256::digest(b"sendspin-sentinel-psk-v1").as_slice(),
            SENTINEL_PSK
        );
        assert_eq!(
            compute_psk_id(&SENTINEL_PSK),
            "GFsV9tLaSQm9HcFWpKsgYQOr7wFTvNUtkmFwuVz3zoo"
        );
    }

    #[test]
    fn identity_persists_and_reloads() {
        let dir =
            std::env::temp_dir().join(format!("encore-sendspin-id-test-{}", std::process::id()));
        let path = dir.join("sendspin_key");
        let _ = std::fs::remove_dir_all(&dir);

        let first = Identity::load_or_create(&path).unwrap();
        let second = Identity::load_or_create(&path).unwrap();
        assert_eq!(first.client_id(), second.client_id());
        assert_eq!(first.client_id().len(), 43);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fragmented_messages_round_trip() {
        let (mut enc, mut dec) = test_pair();
        let payload: Vec<u8> = (0..150_000u32).map(|i| (i & 0xFF) as u8).collect();
        let frames = enc.seal(4, &payload).unwrap();
        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|f| f.len() <= NOISE_MAX_MESSAGE));

        assert!(dec.open(&frames[0]).unwrap().is_none());
        assert!(dec.open(&frames[1]).unwrap().is_none());
        let out = dec.open(&frames[2]).unwrap().unwrap();
        assert_eq!(out[0], 4);
        assert_eq!(&out[1..], payload.as_slice());
    }

    #[test]
    fn replay_and_interleaved_fragments_are_rejected() {
        let (mut enc, mut dec) = test_pair();
        let frames = enc.seal(BIN_TYPE_JSON, b"{}").unwrap();
        assert!(dec.open(&frames[0]).unwrap().is_some());
        assert!(dec.open(&frames[0]).is_err());

        let (mut enc2, mut dec2) = test_pair();
        let frags = enc2.seal(4, &vec![0u8; MAX_PLAINTEXT * 2]).unwrap();
        let single = enc2.seal(4, b"hello").unwrap();
        assert!(dec2.open(&frags[0]).unwrap().is_none());
        assert!(dec2.open(&single[0]).is_err());
    }

    #[test]
    fn sentinel_fallback_works_on_initial_and_fails_on_rehandshake() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let prologue = b"p";

        let mut init = TestInitiator::new(
            server_id.clone(),
            random_key32().unwrap(),
            client_id.public,
            prologue,
            SENTINEL_PSK,
        );
        let unknown_psk = [0xAAu8; 32];
        let msg1_payload = serde_json::json!({
            "psk_id": compute_psk_id(&unknown_psk),
            "psk_category": "lt",
        })
        .to_string();
        let msg1 = init.write_message1(msg1_payload.as_bytes()).unwrap();

        let (_, sess) = complete_responder_handshake(
            &client_id,
            &server_id.client_id(),
            server_id.public,
            prologue,
            &msg1,
            true,
        )
        .unwrap();
        assert_eq!(sess.psk_category, PskCategory::Sentinel);

        assert!(complete_responder_handshake(
            &client_id,
            &server_id.client_id(),
            server_id.public,
            prologue,
            &msg1,
            false,
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn load_or_create_uses_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("encore_sendspin_noise_perm_{unique}"));
        let key_path = dir.join("sendspin_key");

        let created = Identity::load_or_create(&key_path).unwrap();
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "private key is group or world accessible");

        // Widen permissions and confirm load tightens them back to 0600.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let loaded = Identity::load_or_create(&key_path).unwrap();
        assert_eq!(loaded.public, created.public);
        let mode_after = std::fs::metadata(&key_path).unwrap().permissions().mode();
        assert_eq!(
            mode_after & 0o077,
            0,
            "existing key permissions were not tightened"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
