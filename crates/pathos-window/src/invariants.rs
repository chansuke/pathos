//! Cross-layer safety and replay contracts for the actual window reducer.

use silon_core::TestHarness;

use super::*;

fn key(name: &str) -> WindowAction {
    WindowAction::KeyDown {
        key: name.into(),
        secondary: false,
        shift: false,
        typed: (name.len() == 1).then(|| name.into()),
    }
}

fn secondary_key(name: &str, shift: bool) -> WindowAction {
    WindowAction::KeyDown {
        key: name.into(),
        secondary: true,
        shift,
        typed: None,
    }
}

fn synced(sync: RuntimeSync) -> WindowAction {
    WindowAction::RuntimeSynced(Box::new(sync))
}

/// All 32 combinations of close intent, live wait, outcome and dirty
/// snapshot are checked against the independently executable Lean model.
#[test]
fn close_after_save_agrees_with_window_protocol() {
    let rows = include_str!("../../../spec/window-close.txt");
    assert_eq!(rows.lines().count(), 32);
    for row in rows.lines() {
        let bits: Vec<_> = row.split_ascii_whitespace().map(|bit| bit == "1").collect();
        assert_eq!(bits.len(), 7, "{row}");
        let mut harness = TestHarness::<PathosWindow>::new(WindowState {
            closing_after_save: bits[0],
            ..WindowState::default()
        });
        harness.send(synced(RuntimeSync {
            saving_live: bits[1],
            save_completed: bits[2],
            save_failed: bits[3],
            plugins: PluginsSnapshot {
                has_unsaved_live: bits[4],
                ..PluginsSnapshot::default()
            },
            ..RuntimeSync::default()
        }));
        assert_eq!(harness.state.closing_after_save, bits[5], "{row}");
        let expected = if bits[6] {
            vec![WindowEffect::CloseWindow]
        } else {
            vec![]
        };
        assert_eq!(harness.take_effects(), expected, "{row}");
    }
}

#[test]
fn a_close_requires_an_active_prompt_or_a_clean_idle_document() {
    let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
    harness.send(key("t"));
    harness.take_effects();
    for choice in [CloseChoice::Save, CloseChoice::Discard, CloseChoice::Cancel] {
        let before = harness.state.clone();
        harness.send(WindowAction::CloseChoice(choice));
        assert_eq!(harness.state, before);
        assert!(harness.take_effects().is_empty());
    }
    harness.send(WindowAction::CloseRequested);
    assert!(matches!(
        harness.take_effects().as_slice(),
        [WindowEffect::PromptClose { .. }]
    ));
    harness.send(WindowAction::CloseChoice(CloseChoice::Cancel));
    assert!(!harness.state.asking_to_close);
    assert!(harness.take_effects().is_empty());
    harness.send(WindowAction::CloseRequested);
    harness.take_effects();
    harness.send(WindowAction::CloseChoice(CloseChoice::Discard));
    assert_eq!(harness.take_effects(), vec![WindowEffect::DiscardAndClose]);
    assert!(!harness.state.asking_to_close);
    harness.send(WindowAction::CloseChoice(CloseChoice::Discard));
    assert!(harness.take_effects().is_empty());
}

#[test]
fn failed_save_does_not_leave_a_close_intent_for_the_next_save() {
    let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
    harness.send(key("t"));
    harness.take_effects();
    harness.send(WindowAction::CloseRequested);
    harness.take_effects();
    harness.send(WindowAction::CloseChoice(CloseChoice::Save));
    harness.take_effects();
    harness.send(WindowAction::CloseRequested);
    assert!(harness.take_effects().is_empty());
    harness.send(synced(RuntimeSync {
        save_failed: true,
        ..RuntimeSync::default()
    }));
    assert!(!harness.state.closing_after_save);
    assert!(harness.take_effects().is_empty());
    let saved = SavedState::new(PathBuf::from("song.pathos"), harness.state.editor.document());
    harness.send(synced(RuntimeSync {
        saved: Some(saved),
        save_completed: true,
        ..RuntimeSync::default()
    }));
    assert!(!harness.state.needs_close_confirmation());
    assert!(harness.take_effects().is_empty());
}

#[test]
fn new_edits_after_the_saved_revision_prevent_close() {
    let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
    harness.send(key("t"));
    harness.take_effects();
    let saved = SavedState::new(PathBuf::from("song.pathos"), harness.state.editor.document());
    harness.send(WindowAction::CloseRequested);
    harness.take_effects();
    harness.send(WindowAction::CloseChoice(CloseChoice::Save));
    harness.take_effects();
    harness.send(synced(RuntimeSync {
        applied_edits: vec!["add-track".into()],
        saved: Some(saved),
        save_completed: true,
        ..RuntimeSync::default()
    }));
    assert_eq!(harness.state.editor.history().present().track_count(), 2);
    assert!(harness.state.needs_close_confirmation());
    assert!(!harness.state.closing_after_save);
    assert!(harness.take_effects().is_empty());
}

#[test]
fn an_open_dialog_answer_cannot_replace_a_newly_dirty_document() {
    let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
    harness.send(WindowAction::Open);
    assert_eq!(harness.take_effects(), vec![WindowEffect::PromptOpenPath]);
    harness.send(key("t"));
    harness.take_effects();
    let path = PathBuf::from("another.pathos");
    harness.send(WindowAction::OpenPathChosen(Some(path)));
    assert!(harness.take_effects().is_empty());
    assert_eq!(harness.state.editor.history().present().track_count(), 1);
    assert!(harness.state.needs_close_confirmation());
    harness.send(WindowAction::OpenCliPath(PathBuf::from("another.pathos")));
    assert!(harness.take_effects().is_empty());
}

#[test]
fn only_the_current_save_wait_can_emit_timer_effects() {
    let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
    let waiting = || {
        synced(RuntimeSync {
            saving_live: true,
            ..RuntimeSync::default()
        })
    };
    harness.send(waiting());
    let first = harness.state.saving_live.unwrap();
    harness.send(waiting());
    assert_eq!(harness.state.saving_live, Some(first));
    harness.send(synced(RuntimeSync::default()));
    for action in [
        WindowAction::SaveWaitTickFor { generation: first },
        WindowAction::SaveWaitTimeoutFor { generation: first },
    ] {
        let before = harness.state.clone();
        harness.send(action);
        assert_eq!(harness.state, before);
        assert!(harness.take_effects().is_empty());
    }
    harness.send(waiting());
    let second = harness.state.saving_live.unwrap();
    assert_ne!(first, second);
    assert!(
        harness
            .subscriptions()
            .contains(&WindowSubscription::SaveWait { generation: second })
    );
    assert!(
        !harness
            .subscriptions()
            .contains(&WindowSubscription::SaveWait { generation: first })
    );
    // Old logs can still be read, but uncorrelated timers must not have effects.
    for action in [WindowAction::SaveWaitTick, WindowAction::SaveWaitTimeout] {
        let recorded = serde_json::to_string(&action).unwrap();
        harness.send(serde_json::from_str(&recorded).unwrap());
        assert!(harness.take_effects().is_empty());
    }
    harness.send(WindowAction::CloseRequested);
    assert!(harness.take_effects().is_empty());
    harness.send(secondary_key("s", false));
    assert!(harness.take_effects().is_empty());
    harness.send(WindowAction::SaveWaitTickFor { generation: first });
    harness.send(WindowAction::SaveWaitTimeoutFor { generation: first });
    assert!(harness.take_effects().is_empty());
    harness.send(WindowAction::SaveWaitTickFor { generation: second });
    assert_eq!(harness.take_effects(), vec![WindowEffect::CheckSaveWait]);
    harness.send(WindowAction::SaveWaitTimeoutFor { generation: second });
    assert_eq!(harness.take_effects(), vec![WindowEffect::FinishSave]);
}

#[test]
fn undo_and_redo_append_to_the_saved_trace_and_replay_without_io() {
    let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
    harness.send(key("t"));
    let saved = SavedState::new(PathBuf::from("song.pathos"), harness.state.editor.document());
    harness.send(synced(RuntimeSync {
        saved: Some(saved),
        ..RuntimeSync::default()
    }));
    assert!(!harness.state.needs_close_confirmation());
    harness.take_effects();
    let base = harness.state.clone();
    let actions = [secondary_key("z", false), secondary_key("z", true)];
    harness.send(actions[0].clone());
    assert_eq!(harness.state.editor.history().present().track_count(), 0);
    assert_eq!(
        harness.take_effects(),
        vec![WindowEffect::ProjectEdited {
            edit: "undo".into(),
        }]
    );
    assert!(harness.state.needs_close_confirmation());
    harness.send(actions[1].clone());
    assert_eq!(
        harness.state.editor.history().present(),
        base.editor.history().present()
    );
    assert_eq!(
        harness.take_effects(),
        vec![WindowEffect::ProjectEdited {
            edit: "redo".into(),
        }]
    );
    // The on-disk format is the edit log, not only the current project.
    assert!(harness.state.needs_close_confirmation());
    assert_eq!(
        harness.state.editor.document().save(),
        "add-track\nundo\nredo\n"
    );

    let json = serde_json::to_string(&actions).unwrap();
    let recorded: Vec<WindowAction> = serde_json::from_str(&json).unwrap();
    let base_json = serde_json::to_string(&base).unwrap();
    let restored: WindowState = serde_json::from_str(&base_json).unwrap();
    let mut replay = TestHarness::<PathosWindow>::new(restored);
    for action in recorded {
        replay.send(action);
    }
    assert_eq!(replay.state, harness.state);
    assert_eq!(replay.subscriptions(), harness.subscriptions());
    // Emitted effects are data; replay never calls the runner.
    assert_eq!(
        replay.take_effects(),
        vec![
            WindowEffect::ProjectEdited {
                edit: "undo".into(),
            },
            WindowEffect::ProjectEdited {
                edit: "redo".into(),
            },
        ]
    );
    harness.send(secondary_key("z", true));
    assert!(harness.take_effects().is_empty());
    assert_eq!(
        harness.state.editor.document().save(),
        "add-track\nundo\nredo\n"
    );
}

/// Coalescing promises equality of the resulting state, not of previews
/// that the real runner already played. Exercise a real drag, not just an
/// idle mouse pointer.
#[test]
fn coalescing_a_drag_keeps_state_and_replayed_subscriptions() {
    let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
    harness.send(key("t"));
    let rect = layout::volume_rect(0);
    let (x, y) = (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
    harness.send(WindowAction::MouseDown { x, y, clicks: 1 });
    harness.take_effects();
    let mut compact = harness.state.clone();
    let first = WindowAction::MouseMove { x, y: y - 12.0 };
    let last = WindowAction::MouseMove { x, y: y - 24.0 };
    assert_eq!(
        PathosWindow::coalesce_key(&first),
        PathosWindow::coalesce_key(&last)
    );
    assert!(PathosWindow::coalesce_key(&last).is_some());
    harness.send(first).send(last.clone());
    assert_eq!(harness.take_effects().len(), 2);
    let effects = PathosWindow::update(&mut compact, last).into_effects();
    assert_eq!(effects.len(), 1);
    assert_eq!(compact, harness.state);
    assert_eq!(
        PathosWindow::subscriptions(&compact),
        harness.subscriptions()
    );
}

#[test]
fn opening_and_saving_are_blocked_during_each_close_phase() {
    let path = PathBuf::from("song.pathos");
    let mut clean = TestHarness::<PathosWindow>::new(WindowState::default());
    clean.send(WindowAction::OpenPathChosen(Some(path.clone())));
    assert_eq!(
        clean.take_effects(),
        vec![WindowEffect::OpenPath(path.clone())]
    );
    clean.send(WindowAction::OpenCliPath(path.clone()));
    assert_eq!(
        clean.take_effects(),
        vec![WindowEffect::OpenCliPath(path.clone())]
    );
    for (asking_to_close, closing_after_save, saving_live) in [
        (true, false, None),
        (false, true, None),
        (false, false, Some(1)),
    ] {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState {
            asking_to_close,
            closing_after_save,
            saving_live,
            ..WindowState::default()
        });
        for action in [
            WindowAction::Open,
            WindowAction::OpenPathChosen(Some(path.clone())),
            WindowAction::OpenCliPath(path.clone()),
            WindowAction::Save { choose: true },
            WindowAction::CloseRequested,
        ] {
            harness.send(action);
            assert!(harness.take_effects().is_empty());
        }
    }
}
