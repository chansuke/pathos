//! What a plugin that plays live changes by itself, and which of its changes
//! is one clean value that the project can keep as a parameter (ADR 41).

/// What the plugin changed by itself, as its host found it, in order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// The start of a gesture on a parameter that the host may set.
    Begin(u32),
    /// A value of such a parameter in its range, which may be recorded.
    Value { id: u32, value: f64 },
    /// The end of the gesture, with the value that the plugin then had.
    End { id: u32, value: f64 },
    /// Anything else that may change what the plugin plays, such as a value
    /// that may not be recorded, a mark of its state, a rescan of its values
    /// or a change that was lost.
    Other,
}

/// What a change makes of the gestures so far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    /// A gesture goes on.
    Open,
    /// A clean gesture ended: it set only parameter `id`, to `value`, while
    /// the host had one voice.
    Ended { id: u32, value: f64 },
    /// The plugin changed something that one value cannot say. No gesture
    /// is open after it.
    Unclear,
}

/// The gesture that is open, if any.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Gestures(Option<Open>);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Open {
    id: u32,
    /// The settings that the host had at its start.
    number: u64,
    /// The last value that it set.
    value: Option<f64>,
}

impl Gestures {
    /// Takes the next change, which came while the host had the settings
    /// `number`. A gesture is clean if it begins while none is open, then
    /// has only values of its own parameter, and ends, all with the same
    /// settings. Its value is the last one that it set, or the one at its
    /// end if it set none.
    pub fn take(&mut self, number: u64, change: Change) -> Gesture {
        let same = |open: &Open, id| open.id == id && open.number == number;
        match (self.0.take(), change) {
            (None, Change::Begin(id)) => {
                self.0 = Some(Open {
                    id,
                    number,
                    value: None,
                });
                Gesture::Open
            }
            (Some(open), Change::Value { id, value }) if same(&open, id) => {
                self.0 = Some(Open {
                    value: Some(value),
                    ..open
                });
                Gesture::Open
            }
            (Some(open), Change::End { id, value }) if same(&open, id) => Gesture::Ended {
                id,
                value: open.value.unwrap_or(value),
            },
            _ => Gesture::Unclear,
        }
    }
}
