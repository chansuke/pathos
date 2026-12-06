//! The state that a live run's plugin settled on, which a capture compares
//! with (ADR 41, `tla/PluginEdits.tla`). The run's thread keeps it: it saves
//! the plugin's state twice at the start, again after each group of values,
//! and at each capture, and asks this whether the bytes are new.

/// Whether a capture can tell an echo from a change by comparing bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saves {
    /// Two saves of the same settings gave the same bytes.
    Comparable,
    /// They did not, so only `Keep` makes an edit.
    Differ,
    /// The plugin could not save its state, for this reason.
    Failed(String),
}

/// The bytes of the plugin's state after its last load or capture, if its
/// saves are comparable, and whether it reported a change since.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    bytes: Option<Vec<u8>>,
    dirty: bool,
}

impl Settled {
    /// The state of a plugin that has loaded the voice of its run, from two
    /// saves of it.
    pub fn new<E: ToString>(
        first: Result<Vec<u8>, E>,
        second: Result<Vec<u8>, E>,
    ) -> (Self, Saves) {
        match (first, second) {
            (Ok(first), Ok(second)) if first == second => {
                let settled = Self {
                    bytes: Some(first),
                    dirty: false,
                };
                (settled, Saves::Comparable)
            }
            (Ok(_), Ok(_)) => (Self::default(), Saves::Differ),
            (Err(error), _) | (_, Err(error)) => {
                (Self::default(), Saves::Failed(error.to_string()))
            }
        }
    }

    /// The plugin reported a change.
    pub fn changed(&mut self) {
        self.dirty = true;
    }

    /// The plugin has a new group of values. Unless it had changed before,
    /// which a capture must still find, its state after them is settled;
    /// `save` gives it. A save that fails leaves no settled state.
    pub fn loaded<E>(&mut self, save: impl FnOnce() -> Result<Vec<u8>, E>) {
        if self.bytes.is_some() && !self.dirty {
            self.bytes = save().ok();
        }
    }

    /// The bytes of a capture, if they are to be stored: unless the capture
    /// may `compare` and they are the settled ones. Either way they are
    /// settled now.
    pub fn capture(&mut self, bytes: Vec<u8>, compare: bool) -> Option<Vec<u8>> {
        self.dirty = false;
        let Some(settled) = &mut self.bytes else {
            return Some(bytes);
        };
        if compare && *settled == bytes {
            return None;
        }
        settled.clone_from(&bytes);
        Some(bytes)
    }
}
