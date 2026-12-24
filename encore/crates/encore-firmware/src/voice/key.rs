//! The key that Home Assistant and the speaker share, if the protocol can encrypt.
//!
//! [`super::access`] makes and keeps it.

use anyhow::Result;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::sync::Arc;

/// Without `Debug` that would show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Key(Arc<[u8; 32]>);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key")
    }
}

impl Key {
    pub fn random() -> Result<Key> {
        Ok(Key(Arc::new(crate::noise::random_key32()?)))
    }

    /// Home Assistant's library takes a key of zeros for "no key yet", so that isn't one.
    pub fn from_file(bytes: &[u8]) -> Option<Key> {
        let bytes: [u8; 32] = bytes.try_into().ok()?;
        (bytes != [0; 32]).then(|| Key(Arc::new(bytes)))
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The way people enter it in Home Assistant.
    pub fn text(&self) -> String {
        STANDARD.encode(self.bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_easy_to_enter_and_hard_to_show_by_accident() {
        let key = Key::random().unwrap();
        assert_eq!(STANDARD.decode(key.text()).unwrap(), key.bytes());
        assert_eq!(format!("{key:?}"), "Key");
    }

    #[test]
    fn a_broken_file_is_no_key() {
        for bytes in [vec![], vec![1; 31], vec![1; 33], vec![0; 32]] {
            assert!(Key::from_file(&bytes).is_none());
        }
    }
}
