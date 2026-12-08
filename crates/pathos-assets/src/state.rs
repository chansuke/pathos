//! The state of a plugin (ADR 41) and its name: the SHA-256 hash of its
//! encoding.
//!
//! The encoding is these bytes, one after another. A change to it needs
//! another domain prefix, so that an old id never names another state.
//!
//! | Bytes | Value |
//! |---|---|
//! | 0 to 15 | the domain prefix: `pathos-state-v1` in ASCII, then a zero byte |
//! | 16 to 23 | the number of bytes of the state, as a little-endian `u64` |
//! | from 24 | the bytes of the state |

use std::fmt;

use sha2::{Digest, Sha256};

use crate::id::write_hex;

const DOMAIN: &[u8; 16] = b"pathos-state-v1\0";

/// The most bytes of a state: 64 MiB, the largest body of a message that the
/// plugin host accepts.
pub const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;

/// The id of a state. It prints as 64 lowercase hexadecimal digits, so it is
/// safe as a file name.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StateId([u8; 32]);

impl StateId {
    /// The id of `state`.
    fn of(state: &[u8]) -> Self {
        let mut hash = Sha256::new();
        encode(state, |bytes| hash.update(bytes));
        Self(hash.finalize().into())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn to_bytes(self) -> [u8; 32] {
        self.0
    }
}

/// Passes the encoding of `state` to `out`, piece by piece.
fn encode(state: &[u8], mut out: impl FnMut(&[u8])) {
    out(DOMAIN);
    out(&(state.len() as u64).to_le_bytes());
    out(state);
}

impl fmt::Display for StateId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(&self.0, f)
    }
}

impl fmt::Debug for StateId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StateId({self})")
    }
}

/// The state of a plugin: bytes that only the plugin understands. It can be
/// empty, and it never changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginState {
    id: StateId,
    bytes: Vec<u8>,
}

impl PluginState {
    /// The state of these bytes, unless they are more than
    /// [`MAX_STATE_BYTES`].
    pub fn new(bytes: Vec<u8>) -> Result<Self, StateTooLarge> {
        if bytes.len() > MAX_STATE_BYTES {
            return Err(StateTooLarge);
        }
        Ok(Self {
            id: StateId::of(&bytes),
            bytes,
        })
    }

    pub fn id(&self) -> StateId {
        self.id
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// More bytes than a state may have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateTooLarge;

impl fmt::Display for StateTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a plugin state has at most 64 MiB")
    }
}

impl std::error::Error for StateTooLarge {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_encoding_has_the_documented_bytes() {
        let mut bytes = Vec::new();
        encode(&[7; 258], |piece| bytes.extend_from_slice(piece));
        let mut expected = b"pathos-state-v1\0".to_vec();
        expected.extend([2, 1, 0, 0, 0, 0, 0, 0]);
        expected.extend([7; 258]);
        assert_eq!(bytes, expected);
    }
}
