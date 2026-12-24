//! What all encrypted connections with a [Noise](https://noiseprotocol.org/noise.html) handshake
//! have in common (Rev 34, `25519_ChaChaPoly_SHA256`). The handshakes themselves are up to those
//! who use this, and so are the official test vectors for them.

use anyhow::{anyhow, bail, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use curve25519_dalek::montgomery::MontgomeryPoint;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// What the encryption adds to a message.
pub const AEAD_TAG: usize = 16;
pub const NOISE_MAX_MESSAGE: usize = 65535;

pub fn random_key32() -> Result<[u8; 32]> {
    let mut k = [0u8; 32];
    getrandom::getrandom(&mut k).map_err(|e| anyhow!("CSPRNG failure: {e}"))?;
    Ok(k)
}

pub fn dh_x25519(private: &[u8; 32], public: &[u8; 32]) -> Result<[u8; 32]> {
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

/// Noise CipherState for ChaChaPoly (RFC 7539 / Noise §5.1). It can't be copied, because a copy would
/// use every nonce a second time.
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
pub struct SymmetricState {
    cipher: CipherState,
    ck: [u8; 32],
    h: [u8; 32],
}

impl SymmetricState {
    pub fn initialize(protocol_name: &[u8]) -> Self {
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

    pub fn mix_hash(&mut self, data: &[u8]) {
        let digest = Sha256::new()
            .chain_update(self.h)
            .chain_update(data)
            .finalize();
        self.h.copy_from_slice(&digest);
    }

    pub fn mix_key(&mut self, ikm: &[u8]) {
        let (ck, temp_k) = hkdf2(&self.ck, ikm);
        self.ck = ck;
        self.cipher.set_key(temp_k);
    }

    pub fn mix_key_and_hash(&mut self, ikm: &[u8]) {
        let (ck, temp_h, temp_k) = hkdf3(&self.ck, ikm);
        self.ck = ck;
        self.mix_hash(&temp_h);
        self.cipher.set_key(temp_k);
    }

    pub fn encrypt_and_hash(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let ct = self.cipher.encrypt_with_ad(&self.h, plaintext)?;
        self.mix_hash(&ct);
        Ok(ct)
    }

    pub fn decrypt_and_hash(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let pt = self.cipher.decrypt_with_ad(&self.h, ciphertext)?;
        self.mix_hash(ciphertext);
        Ok(pt)
    }

    pub fn split(self) -> (CipherState, CipherState, [u8; 32]) {
        let (k1, k2) = hkdf2(&self.ck, &[]);
        (CipherState::with_key(k1), CipherState::with_key(k2), self.h)
    }
}
