//! The bytes of a plugin's state, as the plugin writes them. The limit holds
//! while it writes, so a plugin cannot make the host keep more than the
//! largest body of a message.

use std::fmt;
use std::io;

use crate::message::MAX_BODY;

/// The memory is reserved in steps of this many bytes, up to the limit.
const CHUNK: usize = 1 << 20;

/// Why a plugin's state was not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateFailure {
    /// The plugin wrote more bytes than the limit.
    TooLarge,
    /// The memory for the bytes could not be reserved.
    OutOfMemory,
}

impl fmt::Display for StateFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "the state of the plugin is too large"),
            Self::OutOfMemory => {
                write!(f, "there is not enough memory for the state of the plugin")
            }
        }
    }
}

impl From<StateFailure> for io::Error {
    fn from(failure: StateFailure) -> Self {
        let kind = match failure {
            StateFailure::TooLarge => io::ErrorKind::FileTooLarge,
            StateFailure::OutOfMemory => io::ErrorKind::OutOfMemory,
        };
        Self::new(kind, failure.to_string())
    }
}

/// Keeps at most [`MAX_BODY`] bytes. A write that would pass the limit fails,
/// and so does every write after a failure. The failure stays, so a plugin
/// that ignores it and says that it saved its state cannot leave a part of
/// it that looks whole.
#[derive(Debug)]
pub struct LimitedState {
    bytes: Vec<u8>,
    limit: usize,
    failure: Option<StateFailure>,
}

impl Default for LimitedState {
    fn default() -> Self {
        Self::with_limit(MAX_BODY)
    }
}

impl LimitedState {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_limit(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            failure: None,
        }
    }

    /// The bytes that were written, unless a write failed.
    pub fn finish(self) -> Result<Vec<u8>, StateFailure> {
        match self.failure {
            Some(failure) => Err(failure),
            None => Ok(self.bytes),
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), StateFailure> {
        let length = self.bytes.len().checked_add(bytes.len());
        let length = length
            .filter(|length| *length <= self.limit)
            .ok_or(StateFailure::TooLarge)?;
        if length > self.bytes.capacity() {
            let capacity = length.next_multiple_of(CHUNK).min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|_| StateFailure::OutOfMemory)?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
}

impl io::Write for LimitedState {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(failure) = self.failure {
            return Err(failure.into());
        }
        match self.append(bytes) {
            Ok(()) => Ok(bytes.len()),
            Err(failure) => {
                self.failure = Some(failure);
                Err(failure.into())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn the_limit_is_the_largest_body_of_a_message() {
        assert_eq!(MAX_BODY, 67_108_864);
        let mut state = LimitedState::new();
        assert_eq!(state.write(&vec![7; MAX_BODY]).unwrap(), MAX_BODY);
        let mut over = LimitedState::new();
        over.write_all(&vec![7; MAX_BODY - 1]).unwrap();
        assert_eq!(
            over.write(&[1, 2]).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert_eq!(over.finish(), Err(StateFailure::TooLarge));
        let bytes = state.finish().unwrap();
        assert_eq!(bytes.len(), MAX_BODY);
        assert!(bytes.iter().all(|byte| *byte == 7));
    }

    #[test]
    fn an_empty_state_is_kept() {
        assert_eq!(LimitedState::new().finish(), Ok(Vec::new()));
        let mut state = LimitedState::with_limit(0);
        assert_eq!(state.write(&[]).unwrap(), 0);
        assert_eq!(state.finish(), Ok(Vec::new()));
    }

    #[test]
    fn a_failure_stays_after_writes_that_would_fit() {
        let mut state = LimitedState::with_limit(4);
        state.write_all(&[1, 2, 3]).unwrap();
        assert!(state.write(&[4, 5]).is_err());
        for bytes in [&[][..], &[4]] {
            assert!(state.write(bytes).is_err(), "{bytes:?}");
        }
        assert_eq!(state.finish(), Err(StateFailure::TooLarge));
    }

    #[test]
    fn a_failure_says_why() {
        for (failure, kind) in [
            (StateFailure::TooLarge, io::ErrorKind::FileTooLarge),
            (StateFailure::OutOfMemory, io::ErrorKind::OutOfMemory),
        ] {
            let error = io::Error::from(failure);
            assert_eq!(error.kind(), kind);
            assert_eq!(error.to_string(), failure.to_string());
        }
        assert_ne!(
            StateFailure::TooLarge.to_string(),
            StateFailure::OutOfMemory.to_string()
        );
    }

    #[test]
    fn a_large_state_reserves_memory_in_steps() {
        let mut state = LimitedState::with_limit(3 * CHUNK);
        state.write_all(&[0]).unwrap();
        assert_eq!(state.bytes.capacity(), CHUNK);
        state.write_all(&vec![0; CHUNK]).unwrap();
        assert_eq!(state.bytes.capacity(), 2 * CHUNK);
        state.write_all(&vec![0; CHUNK - 1]).unwrap();
        assert_eq!(state.bytes.capacity(), 2 * CHUNK);
        state.write_all(&[0]).unwrap();
        assert_eq!(state.bytes.capacity(), 3 * CHUNK);
        assert!(state.flush().is_ok());
    }

    proptest! {
        /// The state is every byte that was written, if all of them fit.
        /// Otherwise the first write that passes the limit fails, and so
        /// does every write after it.
        #[test]
        fn a_state_is_whole_or_fails(
            limit in 0..64usize,
            parts in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..20), 0..10),
        ) {
            let mut state = LimitedState::with_limit(limit);
            let mut written = Vec::new();
            let mut failed = false;
            for part in &parts {
                let fits = !failed && written.len() + part.len() <= limit;
                match state.write(part) {
                    Ok(count) => {
                        prop_assert!(fits);
                        prop_assert_eq!(count, part.len());
                        written.extend_from_slice(part);
                    }
                    Err(_) => {
                        prop_assert!(!fits);
                        failed = true;
                    }
                }
                prop_assert!(state.bytes.capacity() <= limit.max(written.len()));
            }
            let finished = state.finish();
            if failed {
                prop_assert_eq!(finished, Err(StateFailure::TooLarge));
            } else {
                prop_assert_eq!(finished, Ok(written));
            }
        }
    }
}
