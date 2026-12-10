//! Pure keystroke routing for the window, in priority order.

use crate::editor::Key;

/// What a keystroke in the window does, in priority order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    ApplyProposal,
    DismissProposal,
    Save {
        choose: bool,
    },
    Open,
    PlayOrStop,
    Rewind,
    ToggleLoop,
    ToggleMetronome,
    /// Takes back the value that the user drags on a plugin's parameter.
    CancelSlide,
    ClosePanel,
    /// Adds a character to the filter of the plugin panel.
    Filter(char),
    /// Removes the last character of the filter.
    ShortenFilter,
    Editor(Key),
}

/// Maps a keystroke to its window action.
///
/// Priority order:
/// 1. Proposal actions (`Enter` / `Escape` when a proposal is shown and no
///    secondary modifier is held).
/// 2. File actions (`Ctrl/Cmd+S`, `Ctrl/Cmd+Shift+S`, `Ctrl/Cmd+O`).
/// 3. Transport actions (`Space`, `Home`).
/// 4. Loop and metronome toggles (`L`, `K` without secondary modifier).
/// 5. Editor keys (`Ctrl/Cmd+Z`, `Ctrl/Cmd+Shift+Z`, `Ctrl/Cmd+Y`, `T`, `S`,
///    `Delete`, `Backspace`).
pub fn route_key(key: &str, secondary: bool, shift: bool, has_proposal: bool) -> Option<KeyAction> {
    if !secondary && has_proposal {
        match key {
            "enter" => return Some(KeyAction::ApplyProposal),
            "escape" => return Some(KeyAction::DismissProposal),
            _ => {}
        }
    }
    if secondary {
        match key {
            "s" => return Some(KeyAction::Save { choose: shift }),
            "o" => return Some(KeyAction::Open),
            _ => {}
        }
    }
    match key {
        "space" => return Some(KeyAction::PlayOrStop),
        "home" => return Some(KeyAction::Rewind),
        _ => {}
    }
    if !secondary {
        match key {
            "l" => return Some(KeyAction::ToggleLoop),
            "k" => return Some(KeyAction::ToggleMetronome),
            _ => {}
        }
    }
    editor_key(key, secondary, shift).map(KeyAction::Editor)
}

fn editor_key(key: &str, secondary: bool, shift: bool) -> Option<Key> {
    match key {
        "z" if secondary && shift => Some(Key::Redo),
        "z" if secondary => Some(Key::Undo),
        "y" if secondary => Some(Key::Redo),
        _ if secondary => None,
        "t" => Some(Key::AddTrack),
        "s" => Some(Key::SplitClip),
        "delete" | "backspace" => Some(Key::DeleteClip),
        _ => None,
    }
}

/// What a keystroke without a secondary modifier does while the plugin panel
/// is open: it types in the filter. `typed` is the text of the key.
pub fn panel_key(key: &str, typed: Option<&str>) -> Option<KeyAction> {
    match key {
        "escape" => return Some(KeyAction::ClosePanel),
        "backspace" => return Some(KeyAction::ShortenFilter),
        _ => {}
    }
    let mut characters = typed?.chars();
    match (characters.next(), characters.next()) {
        (Some(one), None) if !one.is_control() => Some(KeyAction::Filter(one)),
        _ => None,
    }
}
