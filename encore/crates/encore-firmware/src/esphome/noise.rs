//! ESPHome Native API `Noise_NNpsk0_25519_ChaChaPoly_SHA256` responder, frame
//! codec, and owner-only (`0600`) PSK keystore.
//!
//! Built directly on the `chacha20poly1305`, `curve25519-dalek`, `hmac`, `sha2`,
//! `getrandom`, and `base64` crates already in `Cargo.lock` (zero new crates).
//! Matches `esphome/aioesphomeapi` (`_frame_helper/noise.py`) and ESPHome C++
//! (`api_frame_helper_noise.cpp`) byte-for-byte.

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use curve25519_dalek::montgomery::MontgomeryPoint;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

type HmacSha256 = Hmac<Sha256>;

/// Default on-device path for the raw 32-byte ESPHome Noise PSK (`0600`).
pub const DEFAULT_KEY_PATH: &str = "/lsync/encore/esphome_key";

/// Advertised protocol name (mDNS `api_encryption=` TXT record and Noise handshake).
pub const NOISE_PROTOCOL_NAME: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";

const NOISE_INDICATOR: u8 = 0x01;
const HANDSHAKE_STATUS_OK: u8 = 0x00;
const HANDSHAKE_STATUS_REJECT: u8 = 0x01;
const PROLOGUE_PREFIX: &[u8] = b"NoiseAPIInit";
const MAX_HANDSHAKE_SIZE: usize = 128;
const MAX_MESSAGE_SIZE: usize = 65_535;
const AEAD_TAG_LEN: usize = 16;
const MAX_DATA_PLAINTEXT: usize = MAX_MESSAGE_SIZE - AEAD_TAG_LEN;

/// Timeout for completing the Noise handshake after TCP accept.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

// ── PSK keystore (0600 owner-only) ──

/// Load a valid non-zero 32-byte PSK from `path`, tightening permissions to `0600` if needed.
pub fn load_psk(path: &Path) -> Option<[u8; 32]> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    if bytes.iter().all(|&b| b == 0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.permissions().mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    let mut psk = [0u8; 32];
    psk.copy_from_slice(&bytes);
    Some(psk)
}

/// Generate a fresh CSPRNG 32-byte PSK, persist it atomically with `0600` permissions,
/// and return `(raw_bytes, standard_base64)`.
pub fn generate_and_save_psk(path: &Path) -> Result<([u8; 32], String)> {
    let mut psk = [0u8; 32];
    getrandom::getrandom(&mut psk).map_err(|e| anyhow!("CSPRNG failure: {e}"))?;
    if psk.iter().all(|&b| b == 0) {
        bail!("CSPRNG produced all-zero key");
    }
    save_psk_bytes(path, &psk)?;
    Ok((psk, STANDARD.encode(psk)))
}

/// Decode a standard base64 32-byte PSK (ignoring ASCII whitespace), reject all-zero
/// keys, and persist atomically with `0600` permissions.
pub fn save_psk_base64(path: &Path, b64: &str) -> Result<[u8; 32]> {
    let cleaned: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let decoded = STANDARD
        .decode(&cleaned)
        .context("invalid base64 encryption key")?;
    let psk: [u8; 32] = decoded
        .try_into()
        .map_err(|_| anyhow!("encryption key must decode to exactly 32 bytes"))?;
    if psk.iter().all(|&b| b == 0) {
        bail!("all-zero encryption key is not allowed");
    }
    save_psk_bytes(path, &psk)?;
    Ok(psk)
}

fn save_psk_bytes(path: &Path, psk: &[u8; 32]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("create key directory")?;
    }
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write;
        let mut f = options.open(&tmp).context("open temp key file")?;
        f.write_all(psk).context("write key bytes")?;
        f.sync_all().context("fsync temp key file")?;
    }
    std::fs::rename(&tmp, path).context("rename temp key file into place")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::File::open(parent).and_then(|d| d.sync_all());
    }
    Ok(())
}

/// Remove the stored PSK if present (used on factory reset).
pub fn delete_psk(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Non-secret 8-character lowercase hex fingerprint of `psk`.
pub fn psk_fingerprint(psk: &[u8; 32]) -> String {
    let digest = Sha256::new()
        .chain_update(b"encore-esphome-fp-v1")
        .chain_update(psk)
        .finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

/// Return `(has_key, fingerprint)` without exposing secret key bytes.
pub fn psk_status(path: &Path) -> (bool, String) {
    match load_psk(path) {
        Some(psk) => (true, psk_fingerprint(&psk)),
        None => (false, String::new()),
    }
}

// ── Noise Rev 34 primitives for `Noise_NNpsk0_25519_ChaChaPoly_SHA256` ──

fn random_key32() -> Result<[u8; 32]> {
    let mut k = [0u8; 32];
    getrandom::getrandom(&mut k).map_err(|e| anyhow!("CSPRNG failure: {e}"))?;
    Ok(k)
}

fn dh_x25519(private: &[u8; 32], public: &[u8; 32]) -> Result<[u8; 32]> {
    let shared = MontgomeryPoint(*public).mul_clamped(*private).to_bytes();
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

#[derive(Clone)]
struct CipherState {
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

    fn encrypt_with_ad(&mut self, ad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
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

    fn decrypt_with_ad(&mut self, ad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>> {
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
            h.copy_from_slice(&Sha256::digest(protocol_name));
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

    fn split(self) -> (CipherState, CipherState) {
        let (k1, k2) = hkdf2(&self.ck, &[]);
        (CipherState::with_key(k1), CipherState::with_key(k2))
    }
}

/// Core `Noise_NNpsk0_25519_ChaChaPoly_SHA256` responder step with injectable ephemeral key.
/// Returns `(msg2_without_status_byte, rx_cipher, tx_cipher)`.
fn responder_nnpsk0_raw(
    psk: &[u8; 32],
    prologue: &[u8],
    msg1: &[u8],
    local_ephemeral_priv: [u8; 32],
) -> Result<(Vec<u8>, CipherState, CipherState)> {
    if msg1.len() != 32 + AEAD_TAG_LEN {
        bail!("invalid Noise NNpsk0 message 1 length: {}", msg1.len());
    }

    let mut ss = SymmetricState::initialize(NOISE_PROTOCOL_NAME.as_bytes());
    ss.mix_hash(prologue);

    // Message 1 (-> psk, e):
    ss.mix_key_and_hash(psk);
    let mut re = [0u8; 32];
    re.copy_from_slice(&msg1[..32]);
    ss.mix_hash(&re);
    // Noise Rev 34 §9.2: in PSK mode, every `e` token calls MixKey(e.pub) after MixHash.
    ss.mix_key(&re);
    let _ = ss.decrypt_and_hash(&msg1[32..])?;

    // Message 2 (<- e, ee):
    let e_pub = MontgomeryPoint::mul_base_clamped(local_ephemeral_priv).to_bytes();
    ss.mix_hash(&e_pub);
    ss.mix_key(&e_pub);
    ss.mix_key(&dh_x25519(&local_ephemeral_priv, &re)?);
    let ct = ss.encrypt_and_hash(&[])?;

    let mut msg2 = Vec::with_capacity(32 + ct.len());
    msg2.extend_from_slice(&e_pub);
    msg2.extend_from_slice(&ct);

    // Split: c1 = initiator->responder (our RX), c2 = responder->initiator (our TX).
    let (rx, tx) = ss.split();
    Ok((msg2, rx, tx))
}

// ── Split encrypted transport reader / writer ──

/// Encrypted ESPHome API frame reader. Read in a dedicated task so `tokio::select!`
/// never cancels `read_exact` mid-frame.
pub struct NoiseReader<R> {
    reader: R,
    cipher: CipherState,
}

impl<R: AsyncRead + Unpin> NoiseReader<R> {
    pub async fn read_packet(&mut self) -> Result<Option<(u16, Vec<u8>)>> {
        let mut header = [0u8; 3];
        match self.reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e).context("read Noise frame header"),
        }
        if header[0] != NOISE_INDICATOR {
            bail!("bad Noise frame indicator: {:#04x}", header[0]);
        }
        let frame_len = u16::from_be_bytes([header[1], header[2]]) as usize;
        if frame_len > MAX_MESSAGE_SIZE || frame_len < AEAD_TAG_LEN + 4 {
            bail!("invalid Noise data frame length: {frame_len}");
        }
        let mut frame = vec![0u8; frame_len];
        self.reader
            .read_exact(&mut frame)
            .await
            .context("read Noise frame body")?;
        let plaintext = self.cipher.decrypt_with_ad(&[], &frame)?;
        if plaintext.len() < 4 {
            bail!("decrypted ESPHome packet too short: {}", plaintext.len());
        }
        let msg_type = u16::from_be_bytes([plaintext[0], plaintext[1]]);
        let payload_len = u16::from_be_bytes([plaintext[2], plaintext[3]]) as usize;
        if 4 + payload_len > plaintext.len() {
            bail!(
                "ESPHome packet payload_len {payload_len} exceeds decrypted size {}",
                plaintext.len() - 4
            );
        }
        Ok(Some((msg_type, plaintext[4..4 + payload_len].to_vec())))
    }
}

/// Encrypted ESPHome API frame writer.
pub struct NoiseWriter<W> {
    writer: W,
    cipher: CipherState,
}

impl<W: AsyncWrite + Unpin> NoiseWriter<W> {
    pub async fn write_packet(&mut self, msg_type: u16, payload: &[u8]) -> Result<()> {
        if 4 + payload.len() > MAX_DATA_PLAINTEXT {
            bail!("ESPHome outgoing packet too large: {} bytes", payload.len());
        }
        let mut plaintext = Vec::with_capacity(4 + payload.len());
        plaintext.extend_from_slice(&msg_type.to_be_bytes());
        plaintext.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        plaintext.extend_from_slice(payload);
        let ciphertext = self.cipher.encrypt_with_ad(&[], &plaintext)?;
        write_raw_frame(&mut self.writer, &ciphertext).await
    }
}

async fn write_raw_frame<W: AsyncWrite + Unpin>(writer: &mut W, body: &[u8]) -> Result<()> {
    let len = u16::try_from(body.len()).map_err(|_| anyhow!("Noise frame exceeds u16"))?;
    let mut header = [0u8; 3];
    header[0] = NOISE_INDICATOR;
    header[1..3].copy_from_slice(&len.to_be_bytes());
    writer
        .write_all(&header)
        .await
        .context("write Noise frame header")?;
    writer
        .write_all(body)
        .await
        .context("write Noise frame body")?;
    writer.flush().await.context("flush Noise frame")?;
    Ok(())
}

async fn send_reject<W: AsyncWrite + Unpin>(writer: &mut W, reason: &str) {
    let mut body = Vec::with_capacity(1 + reason.len());
    body.push(HANDSHAKE_STATUS_REJECT);
    body.extend_from_slice(reason.as_bytes());
    let _ = write_raw_frame(writer, &body).await;
}

async fn read_handshake_frame<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
) -> Result<Vec<u8>> {
    let mut header = [0u8; 3];
    reader
        .read_exact(&mut header)
        .await
        .context("read Noise handshake header")?;
    if header[0] != NOISE_INDICATOR {
        // Send a 0x01-prefixed reject so aioesphomeapi reports RequiresEncryptionAPIError
        // instead of a generic disconnect when a client connects in plaintext mode.
        send_reject(writer, "Bad indicator byte").await;
        bail!(
            "client did not use Noise encryption (indicator={:#04x})",
            header[0]
        );
    }
    let len = u16::from_be_bytes([header[1], header[2]]) as usize;
    if len > MAX_HANDSHAKE_SIZE {
        send_reject(writer, "Bad handshake packet len").await;
        bail!("handshake frame too large: {len}");
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        reader
            .read_exact(&mut body)
            .await
            .context("read Noise handshake body")?;
    }
    Ok(body)
}

/// Complete the server side of the ESPHome Noise `NNpsk0` handshake.
pub async fn accept_handshake<R, W>(
    mut reader: R,
    mut writer: W,
    psk: &[u8; 32],
    node_name: &str,
    mac_lower_no_sep: &str,
) -> Result<(NoiseReader<R>, NoiseWriter<W>)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        // 1. ClientHello
        let client_hello = read_handshake_frame(&mut reader, &mut writer).await?;
        let mut prologue = Vec::with_capacity(PROLOGUE_PREFIX.len() + 2 + client_hello.len());
        prologue.extend_from_slice(PROLOGUE_PREFIX);
        prologue.extend_from_slice(&(client_hello.len() as u16).to_be_bytes());
        prologue.extend_from_slice(&client_hello);

        // 2. ServerHello: [0x01, name, 0x00, mac_lower_no_sep, 0x00]
        let mut server_hello =
            Vec::with_capacity(1 + node_name.len() + 1 + mac_lower_no_sep.len() + 1);
        server_hello.push(NOISE_INDICATOR);
        server_hello.extend_from_slice(node_name.as_bytes());
        server_hello.push(0x00);
        server_hello.extend_from_slice(mac_lower_no_sep.as_bytes());
        server_hello.push(0x00);
        write_raw_frame(&mut writer, &server_hello).await?;

        // 3. Handshake message 1 (C -> S): [0x00, re(32), tag(16)]
        let msg1 = read_handshake_frame(&mut reader, &mut writer).await?;
        if msg1.is_empty() {
            send_reject(&mut writer, "Empty handshake message").await;
            bail!("empty Noise handshake message 1");
        }
        if msg1[0] != HANDSHAKE_STATUS_OK {
            send_reject(&mut writer, "Bad handshake error byte").await;
            bail!("bad Noise handshake status byte: {:#04x}", msg1[0]);
        }

        let e_priv = random_key32()?;
        let (msg2, rx_cipher, tx_cipher) =
            match responder_nnpsk0_raw(psk, &prologue, &msg1[1..], e_priv) {
                Ok(res) => res,
                Err(e) => {
                    // Exact string checked by aioesphomeapi to surface InvalidEncryptionKeyAPIError.
                    send_reject(&mut writer, "Handshake MAC failure").await;
                    return Err(e);
                }
            };

        // 4. Handshake message 2 (S -> C): [0x00, e_pub(32), ct(16)]
        let mut msg2_frame = Vec::with_capacity(1 + msg2.len());
        msg2_frame.push(HANDSHAKE_STATUS_OK);
        msg2_frame.extend_from_slice(&msg2);
        write_raw_frame(&mut writer, &msg2_frame).await?;

        Ok((
            NoiseReader {
                reader,
                cipher: rx_cipher,
            },
            NoiseWriter {
                writer,
                cipher: tx_cipher,
            },
        ))
    })
    .await
    .map_err(|_| anyhow!("ESPHome Noise handshake timed out"))?
}

#[cfg(test)]
pub(super) async fn client_handshake_for_test<R, W>(
    mut reader: R,
    mut writer: W,
    psk: &[u8; 32],
    e_priv: [u8; 32],
) -> Result<(NoiseReader<R>, NoiseWriter<W>, Vec<u8>)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    writer
        .write_all(&[NOISE_INDICATOR, 0x00, 0x00])
        .await
        .context("write test ClientHello")?;
    writer.flush().await?;

    let mut sh_hdr = [0u8; 3];
    reader.read_exact(&mut sh_hdr).await?;
    if sh_hdr[0] != NOISE_INDICATOR {
        bail!("unexpected ServerHello indicator");
    }
    let sh_len = u16::from_be_bytes([sh_hdr[1], sh_hdr[2]]) as usize;
    let mut sh_body = vec![0u8; sh_len];
    reader.read_exact(&mut sh_body).await?;

    let (init, msg1) = tests::TestInitiator::new(psk, b"NoiseAPIInit\x00\x00", e_priv);
    let mut m1 = Vec::with_capacity(1 + msg1.len());
    m1.push(HANDSHAKE_STATUS_OK);
    m1.extend_from_slice(&msg1);
    write_raw_frame(&mut writer, &m1).await?;

    let mut m2_hdr = [0u8; 3];
    reader.read_exact(&mut m2_hdr).await?;
    if m2_hdr[0] != NOISE_INDICATOR {
        bail!("unexpected msg2 indicator");
    }
    let m2_len = u16::from_be_bytes([m2_hdr[1], m2_hdr[2]]) as usize;
    let mut m2_body = vec![0u8; m2_len];
    reader.read_exact(&mut m2_body).await?;
    if m2_body.first().copied() != Some(HANDSHAKE_STATUS_OK) {
        bail!("server rejected test handshake");
    }
    let (init_tx, init_rx) = init.finish(&m2_body[1..])?;
    Ok((
        NoiseReader {
            reader,
            cipher: init_rx,
        },
        NoiseWriter {
            writer,
            cipher: init_tx,
        },
        sh_body,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    pub(super) struct TestInitiator {
        ss: SymmetricState,
        e_priv: [u8; 32],
    }

    impl TestInitiator {
        pub(super) fn new(psk: &[u8; 32], prologue: &[u8], e_priv: [u8; 32]) -> (Self, Vec<u8>) {
            let mut ss = SymmetricState::initialize(NOISE_PROTOCOL_NAME.as_bytes());
            ss.mix_hash(prologue);
            ss.mix_key_and_hash(psk);
            let e_pub = MontgomeryPoint::mul_base_clamped(e_priv).to_bytes();
            ss.mix_hash(&e_pub);
            ss.mix_key(&e_pub);
            let tag = ss.encrypt_and_hash(&[]).unwrap();
            let mut msg1 = Vec::with_capacity(32 + tag.len());
            msg1.extend_from_slice(&e_pub);
            msg1.extend_from_slice(&tag);
            (Self { ss, e_priv }, msg1)
        }

        pub(super) fn finish(mut self, msg2: &[u8]) -> Result<(CipherState, CipherState)> {
            let mut re = [0u8; 32];
            re.copy_from_slice(&msg2[..32]);
            self.ss.mix_hash(&re);
            self.ss.mix_key(&re);
            self.ss.mix_key(&dh_x25519(&self.e_priv, &re)?);
            let _ = self.ss.decrypt_and_hash(&msg2[32..])?;
            Ok(self.ss.split())
        }
    }

    #[test]
    fn nnpsk0_raw_handshake_and_transport_match() {
        let psk = [0x42u8; 32];
        let prologue = b"NoiseAPIInit\x00\x00";
        let init_e = [0x11u8; 32];
        let resp_e = [0x22u8; 32];

        let (init, msg1) = TestInitiator::new(&psk, prologue, init_e);
        let (msg2, mut resp_rx, mut resp_tx) =
            responder_nnpsk0_raw(&psk, prologue, &msg1, resp_e).unwrap();
        let (mut init_tx, mut init_rx) = init.finish(&msg2).unwrap();

        let ct = init_tx.encrypt_with_ad(&[], b"hello server").unwrap();
        assert_eq!(resp_rx.decrypt_with_ad(&[], &ct).unwrap(), b"hello server");
        let ct2 = resp_tx.encrypt_with_ad(&[], b"hello client").unwrap();
        assert_eq!(init_rx.decrypt_with_ad(&[], &ct2).unwrap(), b"hello client");

        // Wrong PSK must fail authentication.
        let wrong_psk = [0x99u8; 32];
        assert!(responder_nnpsk0_raw(&wrong_psk, prologue, &msg1, resp_e).is_err());
    }

    #[test]
    fn psk_keystore_permissions_validation_and_fingerprint() {
        let dir = std::env::temp_dir().join("encore_test_esphome_key");
        std::fs::remove_dir_all(&dir).ok();
        let path = dir.join("esphome_key");

        let (psk, b64) = generate_and_save_psk(&path).unwrap();
        assert_eq!(load_psk(&path), Some(psk));
        let (has, fp) = psk_status(&path);
        assert!(has);
        assert_eq!(fp.len(), 8);
        assert_eq!(fp, psk_fingerprint(&psk));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Custom paste ignores whitespace and rejects invalid length / all-zero.
        let spaced = format!("  {b64}\n");
        assert_eq!(save_psk_base64(&path, &spaced).unwrap(), psk);
        assert!(save_psk_base64(&path, "AAAA").is_err());
        assert!(save_psk_base64(&path, &STANDARD.encode([0u8; 32])).is_err());

        delete_psk(&path);
        assert_eq!(psk_status(&path), (false, String::new()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn tcp_handshake_round_trip_wrong_psk_and_plaintext_reject() {
        let psk = [0x5Au8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // 1. Valid handshake + encrypted packet exchange
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, w) = stream.into_split();
            let (mut nr, mut nw) = accept_handshake(r, w, &psk, "invoke", "aabbccddeeff")
                .await
                .unwrap();
            let (t, p) = nr.read_packet().await.unwrap().unwrap();
            assert_eq!((t, p.as_slice()), (7, &[][..]));
            nw.write_packet(8, &[]).await.unwrap();
            listener
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let (mut cr, mut cw) = client.into_split();
        cw.write_all(&[0x01, 0x00, 0x00]).await.unwrap();
        let mut sh_hdr = [0u8; 3];
        cr.read_exact(&mut sh_hdr).await.unwrap();
        assert_eq!(sh_hdr[0], 0x01);
        let mut sh_body = vec![0u8; u16::from_be_bytes([sh_hdr[1], sh_hdr[2]]) as usize];
        cr.read_exact(&mut sh_body).await.unwrap();
        assert_eq!(sh_body, b"\x01invoke\0aabbccddeeff\0");

        let (init, msg1) = TestInitiator::new(&psk, b"NoiseAPIInit\x00\x00", [0x33u8; 32]);
        let mut m1 = vec![0x00];
        m1.extend_from_slice(&msg1);
        write_raw_frame(&mut cw, &m1).await.unwrap();

        let mut m2_hdr = [0u8; 3];
        cr.read_exact(&mut m2_hdr).await.unwrap();
        let mut m2_body = vec![0u8; u16::from_be_bytes([m2_hdr[1], m2_hdr[2]]) as usize];
        cr.read_exact(&mut m2_body).await.unwrap();
        assert_eq!(m2_body[0], 0x00);
        let (init_tx, init_rx) = init.finish(&m2_body[1..]).unwrap();
        let mut nw = NoiseWriter {
            writer: cw,
            cipher: init_tx,
        };
        let mut nr = NoiseReader {
            reader: cr,
            cipher: init_rx,
        };
        nw.write_packet(7, &[]).await.unwrap();
        assert_eq!(nr.read_packet().await.unwrap(), Some((8, vec![])));
        let listener = server.await.unwrap();

        // 2. Wrong PSK returns "Handshake MAC failure"
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, w) = stream.into_split();
            assert!(accept_handshake(r, w, &psk, "invoke", "aabbccddeeff")
                .await
                .is_err());
            listener
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&[0x01, 0x00, 0x00]).await.unwrap();
        let mut sh_hdr = [0u8; 3];
        client.read_exact(&mut sh_hdr).await.unwrap();
        let mut sh_body = vec![0u8; u16::from_be_bytes([sh_hdr[1], sh_hdr[2]]) as usize];
        client.read_exact(&mut sh_body).await.unwrap();
        let (_init, bad_m1) =
            TestInitiator::new(&[0x77u8; 32], b"NoiseAPIInit\x00\x00", [0x44u8; 32]);
        let mut m1 = vec![0x00];
        m1.extend_from_slice(&bad_m1);
        write_raw_frame(&mut client, &m1).await.unwrap();
        let mut err_hdr = [0u8; 3];
        client.read_exact(&mut err_hdr).await.unwrap();
        assert_eq!(err_hdr[0], 0x01);
        let mut err_body = vec![0u8; u16::from_be_bytes([err_hdr[1], err_hdr[2]]) as usize];
        client.read_exact(&mut err_body).await.unwrap();
        assert_eq!(err_body[0], 0x01);
        assert_eq!(&err_body[1..], b"Handshake MAC failure");
        let listener = server.await.unwrap();

        // 3. Plaintext 0x00 preamble returns 0x01-prefixed reject
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, w) = stream.into_split();
            assert!(accept_handshake(r, w, &psk, "invoke", "aabbccddeeff")
                .await
                .is_err());
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&[0x00, 0x00, 0x01]).await.unwrap();
        let mut rej_hdr = [0u8; 3];
        client.read_exact(&mut rej_hdr).await.unwrap();
        assert_eq!(rej_hdr[0], 0x01);
        let mut rej_body = vec![0u8; u16::from_be_bytes([rej_hdr[1], rej_hdr[2]]) as usize];
        client.read_exact(&mut rej_body).await.unwrap();
        assert_eq!(rej_body[0], 0x01);
        assert_eq!(&rej_body[1..], b"Bad indicator byte");
        server.await.unwrap();
    }
}
