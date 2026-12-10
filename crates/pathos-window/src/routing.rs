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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_key_respects_priority_and_modifiers() {
        // Proposal keys only fire when a proposal is shown and secondary is off.
        assert_eq!(route_key("enter", false, false, false), None);
        assert_eq!(route_key("escape", false, false, false), None);
        let apply = Some(KeyAction::ApplyProposal);
        assert_eq!(route_key("enter", false, false, true), apply);
        let dismiss = Some(KeyAction::DismissProposal);
        assert_eq!(route_key("escape", false, false, true), dismiss);
        assert_eq!(route_key("enter", true, false, true), None);
        assert_eq!(route_key("escape", true, false, true), None);

        // File shortcuts take priority over plain editor keys when secondary is held.
        let save = |choose| Some(KeyAction::Save { choose });
        assert_eq!(route_key("s", true, false, true), save(false));
        assert_eq!(route_key("s", true, true, true), save(true));
        assert_eq!(route_key("o", true, false, true), Some(KeyAction::Open));
        assert_eq!(route_key("o", false, false, false), None);

        // Transport keys, with or without a modifier.
        let play = Some(KeyAction::PlayOrStop);
        assert_eq!(route_key("space", false, false, true), play);
        assert_eq!(route_key("space", true, false, false), play);
        assert_eq!(
            route_key("home", false, false, false),
            Some(KeyAction::Rewind)
        );

        // Loop and metronome toggles require no secondary modifier.
        let looping = Some(KeyAction::ToggleLoop);
        assert_eq!(route_key("l", false, false, false), looping);
        assert_eq!(route_key("l", true, false, false), None);
        let metronome = Some(KeyAction::ToggleMetronome);
        assert_eq!(route_key("k", false, false, false), metronome);
        assert_eq!(route_key("k", true, false, false), None);

        // Editor keys.
        let editor = |key| Some(KeyAction::Editor(key));
        assert_eq!(route_key("z", true, false, false), editor(Key::Undo));
        assert_eq!(route_key("z", true, true, false), editor(Key::Redo));
        assert_eq!(route_key("y", true, false, false), editor(Key::Redo));
        assert_eq!(route_key("y", true, true, false), editor(Key::Redo));
        assert_eq!(route_key("z", false, false, false), None);
        assert_eq!(route_key("z", false, true, false), None);
        assert_eq!(route_key("y", false, false, false), None);
        assert_eq!(route_key("t", false, false, false), editor(Key::AddTrack));
        assert_eq!(route_key("t", false, true, false), editor(Key::AddTrack));
        assert_eq!(route_key("t", true, false, false), None);
        assert_eq!(route_key("s", false, false, false), editor(Key::SplitClip));
        let delete = editor(Key::DeleteClip);
        assert_eq!(route_key("delete", false, false, false), delete);
        assert_eq!(route_key("backspace", false, false, false), delete);
        assert_eq!(route_key("delete", true, false, false), None);
        assert_eq!(route_key("x", false, false, false), None);
    }

    /// In the panel, a key types the one character it gives, and nothing
    /// that is not printable.
    #[test]
    fn panel_keys_type_one_printable_character() {
        for (key, typed, expected) in [
            ("t", Some("t"), Some(KeyAction::Filter('t'))),
            ("t", Some("T"), Some(KeyAction::Filter('T'))),
            ("space", Some(" "), Some(KeyAction::Filter(' '))),
            ("backspace", None, Some(KeyAction::ShortenFilter)),
            ("escape", None, Some(KeyAction::ClosePanel)),
            ("delete", None, None),
            ("enter", Some("\n"), None),
            ("tab", Some("\t"), None),
            ("x", Some("xy"), None),
            ("x", Some(""), None),
        ] {
            assert_eq!(panel_key(key, typed), expected, "{key}");
        }
    }
}
