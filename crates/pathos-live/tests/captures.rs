//! What a live plugin changes that one value cannot say is captured as its
//! state, once it has been quiet, and becomes one edit, unless that would
//! take a redo away; then, and for a plugin whose saves cannot be compared,
//! the window offers `Keep settings` (ADR 41, `tla/PluginEdits.tla`).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{Command, ContentHash, Parameter, PluginFormat, PluginIdentifier};
use pathos_live::gesture::Change;
use pathos_live::session::{
    Captured, Changed, LONGEST_WAIT, News, Offer, Plan, QUIET, Session, Unkept, What,
};
use pathos_live::settled::Saves;
use pathos_live::voice::Voice;

const TRACK: u64 = 0;

fn voice(values: &[(u32, f64)]) -> Voice {
    Voice {
        format: PluginFormat::Clap,
        identifier: PluginIdentifier::new("synth").unwrap(),
        state: None,
        parameters: values
            .iter()
            .map(|&(id, value)| Parameter {
                id,
                value: value.to_bits(),
            })
            .collect(),
    }
}

fn seconds(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds)
}

fn state(byte: u8) -> ContentHash {
    ContentHash::from_bytes([byte; 32])
}

/// A session whose track 0 plays `values` live with saves of this kind, and
/// its run.
fn live(values: &[(u32, f64)], saves: Saves) -> (Session, u64) {
    let mut session = Session::default();
    let voice = voice(values);
    let click = session.click(TRACK, &voice);
    let plan = session.load(click, voice, PathBuf::from("/synth.clap"));
    let Ok(Plan::Start { run, number: 1, .. }) = plan else {
        panic!("not a start: {plan:?}");
    };
    assert!(hear(&mut session, run, What::Ready));
    assert!(hear(&mut session, run, What::Saves(saves)));
    (session, run)
}

fn hear(session: &mut Session, run: u64, what: What) -> bool {
    let news = News {
        document: 0,
        track: TRACK,
        run,
        what,
    };
    session.hear(news, Duration::ZERO)
}

fn change(
    session: &mut Session,
    run: u64,
    number: u64,
    change: Change,
    at: f64,
) -> Option<Command> {
    let changed = Changed {
        document: 0,
        track: TRACK,
        run,
        number,
        change,
    };
    session.changed(changed, seconds(at))
}

/// The plugin changed something that one value cannot say, at `at`.
fn other(session: &mut Session, run: u64, at: f64) {
    assert_eq!(change(session, run, 1, Change::Other, at), None);
}

/// The capture that `plans` ask for: its number and whether it compares.
fn asked(plans: &[Plan], run: u64) -> (u64, bool) {
    match plans {
        [
            Plan::Capture {
                track: TRACK,
                run: asked,
                ask,
                compare,
            },
        ] if *asked == run => (*ask, *compare),
        _ => panic!("not one capture of run {run}: {plans:?}"),
    }
}

/// The answer to capture `ask` of `run`, taken while the plugin had the
/// settings `number`: the state that it stored, or none if it had the
/// settled one.
fn answer(run: u64, ask: u64, number: u64, state: Option<ContentHash>) -> Captured {
    Captured {
        document: 0,
        track: TRACK,
        run,
        ask,
        number,
        state,
    }
}

fn keeps(state: ContentHash) -> Option<Command> {
    Some(Command::SetPluginState {
        track: TRACK,
        state,
    })
}

/// A change is captured once the plugin has been quiet for a second, and
/// a new state becomes one edit, which is not sent back to the plugin.
#[test]
fn a_change_is_captured_after_a_quiet_second() {
    let (mut session, run) = live(&[(3, 0.5)], Saves::Comparable);
    other(&mut session, run, 0.0);
    assert_eq!(session.unkept(TRACK), Some(Unkept::Waiting));
    assert_eq!(session.next_capture(), Some(QUIET));
    assert_eq!(session.poll(seconds(0.999)), []);
    let (ask, compare) = asked(&session.poll(QUIET), run);
    assert!(compare);
    assert_eq!(session.unkept(TRACK), Some(Unkept::Checking));
    assert_eq!(session.next_capture(), None);
    assert_eq!(session.poll(seconds(5.0)), [], "one capture at a time");

    let edit = session.captured(answer(run, ask, 1, Some(state(1))), false, QUIET);
    assert_eq!(edit, keeps(state(1)));
    assert_eq!(session.unkept(TRACK), None);
    assert!(!session.modified(TRACK));
    let kept = Voice {
        state: Some(state(1)),
        ..voice(&[])
    };
    assert_eq!(session.sync(|_| Some(kept.clone())), []);
}

/// Each change waits for its own quiet second, but a change waits at most
/// ten seconds, even if the plugin never stops changing.
#[test]
fn a_change_waits_for_quiet_up_to_ten_seconds() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    other(&mut session, run, 0.5);
    assert_eq!(session.next_capture(), Some(seconds(1.5)));
    assert_eq!(session.poll(seconds(1.4)), []);
    let mut at = 0.5;
    while at < 9.5 {
        at += 0.5;
        other(&mut session, run, at);
        assert_eq!(session.poll(seconds(at)), [], "{at}");
    }
    assert_eq!(session.next_capture(), Some(LONGEST_WAIT));
    asked(&session.poll(LONGEST_WAIT), run);
}

/// A gesture that does not end is captured as a state after ten seconds,
/// and its end then makes no value edit.
#[test]
fn a_gesture_that_stays_open_is_captured_as_a_state() {
    let (mut session, run) = live(&[], Saves::Comparable);
    assert_eq!(change(&mut session, run, 1, Change::Begin(3), 0.0), None);
    let value = Change::Value { id: 3, value: 0.25 };
    assert_eq!(change(&mut session, run, 1, value, 5.0), None);
    assert_eq!(session.unkept(TRACK), None);
    assert_eq!(session.next_capture(), Some(LONGEST_WAIT));
    assert_eq!(session.poll(seconds(9.9)), []);
    assert_eq!(session.poll(LONGEST_WAIT), []);
    assert_eq!(session.unkept(TRACK), Some(Unkept::Waiting));
    let (ask, _) = asked(&session.poll(LONGEST_WAIT + QUIET), run);
    let end = Change::End { id: 3, value: 0.25 };
    assert_eq!(change(&mut session, run, 1, end, 11.5), None);
    let edit = session.captured(answer(run, ask, 1, Some(state(2))), false, seconds(12.0));
    assert_eq!(edit, keeps(state(2)));
    assert_eq!(
        session.unkept(TRACK),
        Some(Unkept::Waiting),
        "the end came later"
    );
}

/// No capture is asked for while a gesture is open; a clean gesture is a
/// value edit, and does not wait for a capture.
#[test]
fn an_open_gesture_holds_the_capture() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    assert_eq!(change(&mut session, run, 1, Change::Begin(3), 0.5), None);
    assert_eq!(session.poll(seconds(2.0)), []);
    let end = Change::End { id: 3, value: 0.5 };
    let value = Some(Command::SetPluginParameter {
        track: TRACK,
        id: 3,
        value: 0.5_f64.to_bits(),
    });
    assert_eq!(change(&mut session, run, 1, end, 2.0), value);
    asked(&session.poll(seconds(2.0)), run);
}

/// A change that the host reports while a capture waits may not be in the
/// state, so another capture follows it (`LaterChangeWins`).
#[test]
fn a_change_during_a_capture_is_captured_again() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    let (ask, _) = asked(&session.poll(QUIET), run);
    other(&mut session, run, 1.5);
    let edit = session.captured(answer(run, ask, 1, Some(state(1))), false, seconds(1.6));
    assert_eq!(edit, keeps(state(1)));
    assert_eq!(session.unkept(TRACK), Some(Unkept::Waiting));
    let (next, compare) = asked(&session.poll(seconds(2.5)), run);
    assert!(next > ask && compare);
    assert_eq!(
        session.captured(answer(run, next, 1, None), false, seconds(3.0)),
        None
    );
    assert_eq!(session.unkept(TRACK), None);
}

/// A capture that the user did not ask for never takes a redo away. The
/// window offers `Keep settings`, which keeps it even then
/// (`EchoNeverClearsRedo`).
#[test]
fn only_keep_takes_a_redo_away() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    let (ask, _) = asked(&session.poll(QUIET), run);
    assert_eq!(
        session.captured(answer(run, ask, 1, Some(state(1))), true, QUIET),
        None
    );
    assert_eq!(session.unkept(TRACK), Some(Unkept::Offered(Offer::Redo)));
    assert_eq!(session.poll(seconds(30.0)), [], "only the user asks again");

    let plans: Vec<_> = session.keep(TRACK).into_iter().collect();
    let (keep, compare) = asked(&plans, run);
    assert!(!compare, "Keep stores the state even if it is settled");
    assert_eq!(session.keep(TRACK), None, "one capture at a time");
    let edit = session.captured(answer(run, keep, 1, Some(state(1))), true, seconds(31.0));
    assert_eq!(edit, keeps(state(1)));
    assert_eq!(session.unkept(TRACK), None);
    assert_eq!(session.keep(TRACK), None, "nothing to keep");
}

/// An answer that was not asked for, or comes again, makes no edit
/// (`OneEditForEachResult`). An answer of older settings than the latest
/// sent makes none either; the next capture stores the state without a
/// comparison, since the host has settled on it (`NoStaleCapture`).
#[test]
fn an_old_or_repeated_answer_makes_no_edit() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    let (ask, _) = asked(&session.poll(QUIET), run);
    let before = session.clone();
    for wrong in [
        answer(run, ask + 1, 1, Some(state(1))),
        answer(run, ask - 1, 1, Some(state(1))),
    ] {
        assert_eq!(session.captured(wrong, false, QUIET), None);
        assert_eq!(session, before);
    }
    let first = answer(run, ask, 1, Some(state(1)));
    assert_eq!(
        session.captured(first.clone(), false, QUIET),
        keeps(state(1))
    );
    assert_eq!(session.captured(first, false, QUIET), None);

    other(&mut session, run, 2.0);
    let (ask, _) = asked(&session.poll(seconds(3.0)), run);
    let edited = Voice {
        state: Some(state(1)),
        ..voice(&[(3, 0.5)])
    };
    let plans = session.sync(|_| Some(edited.clone()));
    assert!(
        matches!(plans[..], [Plan::Voice { number: 2, .. }]),
        "{plans:?}"
    );
    let old = answer(run, ask, 1, Some(state(2)));
    assert_eq!(session.captured(old, false, seconds(3.5)), None);
    assert_eq!(session.unkept(TRACK), Some(Unkept::Waiting));
    let (_, compare) = asked(&session.poll(seconds(4.5)), run);
    assert!(!compare);
}

/// A state that the project has already, with no values after it, makes
/// no edit.
#[test]
fn the_state_of_the_project_makes_no_edit() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    let (ask, _) = asked(&session.poll(QUIET), run);
    assert_eq!(
        session.captured(answer(run, ask, 1, Some(state(1))), false, QUIET),
        keeps(state(1))
    );
    other(&mut session, run, 2.0);
    let (ask, _) = asked(&session.poll(seconds(3.0)), run);
    assert_eq!(
        session.captured(answer(run, ask, 1, Some(state(1))), false, seconds(3.0)),
        None
    );
    assert_eq!(session.unkept(TRACK), None);
}

/// After three checks in a row that found the settled state, such as for a
/// plugin that marks its state in every block, the checks wait longer,
/// until one finds a new state.
#[test]
fn checks_that_find_the_settled_state_slow_down() {
    let (mut session, run) = live(&[], Saves::Comparable);
    let mut at = 0.0;
    for wait in [1.0, 1.0, 1.0, 2.0, 4.0, 8.0, 16.0, 30.0, 30.0] {
        other(&mut session, run, at);
        assert_eq!(session.next_capture(), Some(seconds(at + wait)), "{at}");
        let (ask, _) = asked(&session.poll(seconds(at + wait)), run);
        at += wait;
        assert_eq!(
            session.captured(answer(run, ask, 1, None), false, seconds(at)),
            None
        );
    }
    other(&mut session, run, at);
    let (ask, _) = asked(&session.poll(seconds(at + 30.0)), run);
    at += 30.0;
    assert_eq!(
        session.captured(answer(run, ask, 1, Some(state(1))), false, seconds(at)),
        keeps(state(1))
    );
    other(&mut session, run, at);
    assert_eq!(session.next_capture(), Some(seconds(at + 1.0)));
}

/// A plugin whose saves differ, or fail, needs `Keep`: no check is asked
/// for, and the window says why.
#[test]
fn saves_that_differ_or_fail_need_keep() {
    for (saves, offer) in [
        (Saves::Differ, Offer::Differ),
        (
            Saves::Failed("no state".into()),
            Offer::Failed("no state".into()),
        ),
    ] {
        let (mut session, run) = live(&[], saves);
        other(&mut session, run, 0.0);
        assert_eq!(session.unkept(TRACK), Some(Unkept::Offered(offer)));
        assert_eq!(session.next_capture(), None);
        assert_eq!(session.poll(seconds(60.0)), []);
        assert_eq!(session.capture_all(), []);
        let plans: Vec<_> = session.keep(TRACK).into_iter().collect();
        let (ask, compare) = asked(&plans, run);
        assert!(!compare);
        let edit = session.captured(answer(run, ask, 1, Some(state(3))), true, seconds(61.0));
        assert_eq!(edit, keeps(state(3)));
    }
}

/// A capture that failed leaves the change, says why, and offers `Keep`.
/// A save of the project asks again, without a comparison, since the host
/// may have settled on the state that it could not store.
#[test]
fn a_failed_capture_offers_keep() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    let (ask, _) = asked(&session.poll(QUIET), run);
    let reason = "Save the project to keep these settings".to_owned();
    let wrong = What::NotCaptured {
        ask: ask + 1,
        reason: reason.clone(),
    };
    assert!(hear(&mut session, run, wrong));
    assert_eq!(session.unkept(TRACK), Some(Unkept::Checking));
    let failed = What::NotCaptured {
        ask,
        reason: reason.clone(),
    };
    assert!(hear(&mut session, run, failed));
    assert_eq!(
        session.unkept(TRACK),
        Some(Unkept::Offered(Offer::Failed(reason)))
    );
    assert_eq!(session.poll(seconds(60.0)), []);
    let (_, compare) = asked(&session.capture_all(), run);
    assert!(!compare);
    assert_eq!(session.capture_all(), [], "one capture at a time");
}

/// A save of the project asks at once for each change that waits, but not
/// for one that only `Keep` can keep.
#[test]
fn a_save_asks_for_each_change_that_waits() {
    let (mut session, run) = live(&[], Saves::Comparable);
    assert_eq!(session.capture_all(), []);
    other(&mut session, run, 0.0);
    let (ask, compare) = asked(&session.capture_all(), run);
    assert!(compare);
    assert_eq!(
        session.captured(answer(run, ask, 1, Some(state(1))), true, QUIET),
        None
    );
    assert_eq!(session.capture_all(), [], "it would take a redo away");
}

/// Answers of another run or document make no edit
/// (`NoEditForAnotherDocument`).
#[test]
fn answers_of_another_run_make_no_edit() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    let (ask, _) = asked(&session.poll(QUIET), run);
    let mut other_run = answer(run + 1, ask, 1, Some(state(1)));
    assert_eq!(session.captured(other_run.clone(), false, QUIET), None);
    other_run.run = run;
    other_run.document = 1;
    assert_eq!(session.captured(other_run, false, QUIET), None);
    assert_eq!(session.unkept(TRACK), Some(Unkept::Checking));
    let lost = What::NotCaptured {
        ask,
        reason: "lost".into(),
    };
    assert!(!hear(&mut session, run + 1, lost));
    assert_eq!(session.unkept(TRACK), Some(Unkept::Checking));
}

/// A run that starts again forgets what its plugin changed, and what the
/// window offered: its new plugin plays the project's voice.
#[test]
fn a_new_run_forgets_what_was_not_kept() {
    let (mut session, run) = live(&[], Saves::Differ);
    other(&mut session, run, 0.0);
    assert!(session.modified(TRACK));
    assert!(hear(&mut session, run, What::Ended("crashed".into())));
    let plans = session.poll(seconds(5.0));
    assert!(matches!(plans[..], [Plan::Start { .. }]), "{plans:?}");
    assert!(!session.modified(TRACK));
    assert_eq!(session.keep(TRACK), None);
}

/// No capture is asked for while the plugin restarts, or while a reload of
/// a new voice waits: it may not have the settings sent last.
#[test]
fn no_capture_while_the_plugin_restarts_or_reloads() {
    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    assert!(hear(&mut session, run, What::Restarting));
    assert_eq!(session.next_capture(), None);
    assert_eq!(session.poll(seconds(5.0)), []);
    assert_eq!(session.keep(TRACK), None);
    assert_eq!(session.capture_all(), []);
    assert!(hear(&mut session, run, What::Restarted));
    asked(&session.poll(seconds(5.0)), run);

    let (mut session, run) = live(&[], Saves::Comparable);
    other(&mut session, run, 0.0);
    let reloaded = Voice {
        state: Some(state(1)),
        ..voice(&[])
    };
    let plans = session.sync(|_| Some(reloaded.clone()));
    assert!(
        matches!(plans[..], [Plan::Voice { number: 2, .. }]),
        "{plans:?}"
    );
    assert_eq!(session.poll(seconds(5.0)), []);
    assert_eq!(session.keep(TRACK), None);
    // The reload replaced the change, and the saves still compare.
    assert!(hear(&mut session, run, What::Done { number: 2 }));
    assert_eq!(session.unkept(TRACK), None);
    assert_eq!(change(&mut session, run, 2, Change::Other, 6.0), None);
    assert_eq!(session.unkept(TRACK), Some(Unkept::Waiting));
}

/// Every capture has a new number, also one of `Keep` and one of a save,
/// so an answer cannot be taken for another.
#[test]
fn each_capture_has_a_new_number() {
    let (mut session, run) = live(&[], Saves::Comparable);
    let mut asks = Vec::new();
    for at in [0.0, 10.0, 20.0] {
        other(&mut session, run, at);
        let plans = match at as u32 {
            0 => session.poll(seconds(at + 1.0)),
            10 => session.keep(TRACK).into_iter().collect(),
            _ => session.capture_all(),
        };
        let (ask, _) = asked(&plans, run);
        asks.push(ask);
        let answer = answer(run, ask, 1, None);
        assert_eq!(session.captured(answer, false, seconds(at + 1.0)), None);
    }
    assert_eq!(asks, [1, 2, 3]);
}
