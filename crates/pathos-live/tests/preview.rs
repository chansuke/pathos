//! A value that the user drags on the generic editor of a live plugin is
//! heard at once and kept as one edit when the button is let go; `Escape`
//! takes the plugin back to the project's voice (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{Command, ContentHash, Parameter, PluginFormat, PluginIdentifier};
use pathos_live::gesture::Change;
use pathos_live::session::{Changed, Fixed, News, Plan, QUIET, Session, Unkept, What};
use pathos_live::settled::Saves;
use pathos_live::voice::{Sync, Voice};

const TRACK: u64 = 0;
const GAIN: u32 = 1;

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

/// A session whose track 0 has started to play `values`, and its run.
fn loading(values: &[(u32, f64)]) -> (Session, u64) {
    let mut session = Session::default();
    let voice = voice(values);
    let click = session.click(TRACK, &voice);
    let plan = session.load(click, voice, PathBuf::from("/synth.clap"));
    let Ok(Plan::Start { run, number: 1, .. }) = plan else {
        panic!("not a start: {plan:?}");
    };
    (session, run)
}

/// The same once it plays them with saves of this kind.
fn live(values: &[(u32, f64)], saves: Saves) -> (Session, u64) {
    let (mut session, run) = loading(values);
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

/// The group of values that `plan` sends to `run`, with its number.
fn sent(plan: Option<Plan>, run: u64) -> (u64, Vec<(u32, f64)>) {
    match plan {
        Some(Plan::Voice {
            track: TRACK,
            run: to,
            number,
            how: Sync::Change(values),
            ..
        }) if to == run => (number, values),
        other => panic!("not a group of values for run {run}: {other:?}"),
    }
}

fn keeps(value: f64) -> Option<Command> {
    Some(Command::SetPluginParameter {
        track: TRACK,
        id: GAIN.into(),
        value: value.to_bits(),
    })
}

/// Lets go of a drag of the gain at `value`, while the project has `values`.
fn commit(session: &mut Session, value: f64, values: &[(u32, f64)]) -> Option<Command> {
    session.commit(TRACK, GAIN, value, Some(&voice(values)))
}

fn sync(session: &mut Session, values: &[(u32, f64)]) -> Vec<Plan> {
    session.sync(|_| Some(voice(values)))
}

/// Each value of a drag is sent at once, unless the plugin has not used the
/// one before: then only the newest goes once it has. Letting go keeps the
/// newest value as one edit, which the plugin has already.
#[test]
fn a_drag_is_heard_at_once_and_kept_as_one_edit() {
    let (mut session, run) = live(&[], Saves::Comparable);
    assert_eq!(session.editable(TRACK), Ok(()));
    assert_eq!(
        sent(session.preview(TRACK, GAIN, 0.25), run),
        (2, vec![(GAIN, 0.25)])
    );
    assert_eq!(session.preview(TRACK, GAIN, 0.5), None);
    assert_eq!(session.preview(TRACK, GAIN, 0.75), None);
    assert_eq!(
        session.catch_up(TRACK),
        None,
        "the plugin has not used 0.25"
    );
    assert!(hear(&mut session, run, What::Done { number: 2 }));
    assert_eq!(sent(session.catch_up(TRACK), run), (3, vec![(GAIN, 0.75)]));
    assert_eq!(session.catch_up(TRACK), None);
    // An edit of the project meanwhile does not take the value away.
    assert_eq!(sync(&mut session, &[]), []);

    assert_eq!(commit(&mut session, 0.75, &[]), keeps(0.75));
    assert_eq!(sync(&mut session, &[(GAIN, 0.75)]), []);
    assert!(hear(&mut session, run, What::Done { number: 3 }));
    assert_eq!(session.catch_up(TRACK), None);
}

/// The newest value that waited for the plugin goes with the sync after
/// the edit. A drag back to the project's value makes no edit, and a click
/// without a drag makes none either.
#[test]
fn a_value_that_waits_goes_with_the_edit() {
    let (mut session, run) = live(&[(GAIN, 0.5)], Saves::Comparable);
    assert_eq!(commit(&mut session, 0.5, &[(GAIN, 0.5)]), None);
    assert_eq!(session.preview(TRACK, GAIN, 0.5), None, "the plugin has it");
    sent(session.preview(TRACK, GAIN, 0.25), run);
    assert_eq!(session.preview(TRACK, GAIN, 0.125), None);
    assert_eq!(commit(&mut session, 0.125, &[]), keeps(0.125));
    let plans = sync(&mut session, &[(GAIN, 0.125)]);
    assert_eq!(sent(plans.into_iter().next(), run).1, [(GAIN, 0.125)]);

    sent(session.preview(TRACK, GAIN, 0.25), run);
    assert_eq!(session.preview(TRACK, GAIN, 0.125), None);
    assert_eq!(commit(&mut session, 0.125, &[(GAIN, 0.125)]), None);
    let plans = sync(&mut session, &[(GAIN, 0.125)]);
    assert_eq!(sent(plans.into_iter().next(), run).1, [(GAIN, 0.125)]);
}

/// The value where the button is let go is kept, also when the plugin
/// stopped taking the drag on the way, such as while it restarts, and the
/// sync after the edit sends it. A value that is not finite is not kept.
#[test]
fn letting_go_keeps_the_value_also_when_the_plugin_stopped_taking_it() {
    let (mut session, run) = live(&[], Saves::Comparable);
    sent(session.preview(TRACK, GAIN, 0.25), run);
    assert!(hear(&mut session, run, What::Restarting));
    assert_eq!(session.preview(TRACK, GAIN, 0.5), None);
    assert_eq!(commit(&mut session, 0.5, &[]), keeps(0.5));
    assert!(!session.cancel(TRACK), "the drag ended");
    assert!(hear(&mut session, run, What::Restarted));
    let plans = sync(&mut session, &[(GAIN, 0.5)]);
    assert_eq!(sent(plans.into_iter().next(), run).1, [(GAIN, 0.5)]);
    assert_eq!(commit(&mut session, f64::NAN, &[]), None);
    let other = session.commit(TRACK + 1, GAIN, 0.5, None);
    assert_eq!(other, None, "no plugin");
}

/// `Escape` takes the plugin back to the project's voice at the next sync:
/// by a value that the project has, or by a reload if it has none, since
/// the value before may have come from a state. It makes no edit.
#[test]
fn escape_takes_the_plugin_back_to_the_project() {
    let (mut session, run) = live(&[(GAIN, 0.5)], Saves::Comparable);
    sent(session.preview(TRACK, GAIN, 0.25), run);
    assert!(session.cancel(TRACK));
    assert!(!session.cancel(TRACK));
    let plans = sync(&mut session, &[(GAIN, 0.5)]);
    assert_eq!(sent(plans.into_iter().next(), run).1, [(GAIN, 0.5)]);

    let (mut session, run) = live(&[], Saves::Comparable);
    sent(session.preview(TRACK, GAIN, 0.25), run);
    assert!(session.cancel(TRACK));
    let plans = sync(&mut session, &[]);
    let reload = matches!(&plans[..], [Plan::Voice { how: Sync::Reload, voice, .. }]
        if voice.parameters.is_empty());
    assert!(reload, "{plans:?}");
}

/// Only a plugin that plays live and can save its state takes a drag: CLAP
/// does not let a host restore a value of one that cannot. A drag is of one
/// parameter, with a finite value.
#[test]
fn only_a_live_plugin_that_can_save_takes_a_drag() {
    let (mut session, run) = loading(&[]);
    assert_eq!(session.editable(TRACK), Err(Fixed::NotLive));
    assert_eq!(session.editable(TRACK + 1), Err(Fixed::NotLive));
    assert_eq!(session.preview(TRACK, GAIN, 0.25), None);
    assert!(hear(&mut session, run, What::Ready));
    assert_eq!(session.editable(TRACK), Err(Fixed::NotLive), "no saves yet");
    let no_state = "the plugin has no state".to_owned();
    assert!(hear(
        &mut session,
        run,
        What::Saves(Saves::Failed(no_state.clone()))
    ));
    assert_eq!(session.editable(TRACK), Err(Fixed::CannotSave(no_state)));
    assert_eq!(session.preview(TRACK, GAIN, 0.25), None);
    assert_eq!(commit(&mut session, 0.25, &[]), None, "it cannot save");

    let (mut session, run) = live(&[], Saves::Differ);
    assert_eq!(session.editable(TRACK), Ok(()));
    assert_eq!(session.preview(TRACK, GAIN, f64::NAN), None);
    assert_eq!(session.preview(TRACK, GAIN, f64::INFINITY), None);
    sent(session.preview(TRACK, GAIN, 0.25), run);
    assert!(hear(&mut session, run, What::Done { number: 2 }));
    assert_eq!(session.preview(TRACK + 1, GAIN, 0.5), None);
    assert_eq!(session.preview(TRACK, GAIN + 1, 0.5), None, "another one");
    assert!(hear(&mut session, run, What::Restarting));
    assert_eq!(session.editable(TRACK), Err(Fixed::NotLive));
    assert_eq!(session.preview(TRACK, GAIN, 0.5), None);
    assert!(hear(&mut session, run, What::Restarted));
    assert_eq!(
        sent(session.preview(TRACK, GAIN, 0.5), run).1,
        [(GAIN, 0.5)]
    );

    // A reload that the plugin has not used yet.
    let mut stored = voice(&[]);
    stored.state = Some(ContentHash::from_bytes([1; 32]));
    session.sync(|_| Some(stored.clone()));
    assert_eq!(session.editable(TRACK), Err(Fixed::NotLive));
    assert_eq!(session.commit(TRACK, GAIN, 0.5, Some(&stored)), keeps(0.5));
}

/// No capture is asked for while a drag is heard, since the plugin plays a
/// value that the project does not have; it is after the edit.
#[test]
fn nothing_is_captured_while_a_drag_is_heard() {
    let (mut session, run) = live(&[], Saves::Comparable);
    let changed = Changed {
        document: 0,
        track: TRACK,
        run,
        number: 1,
        change: Change::Other,
    };
    assert_eq!(session.changed(changed, Duration::ZERO), None);
    sent(session.preview(TRACK, GAIN, 0.25), run);
    assert_eq!(session.next_capture(), None);
    assert_eq!(session.poll(QUIET), []);
    assert_eq!(session.capture_all(), []);
    assert_eq!(session.keep(TRACK), None);
    assert_eq!(session.unkept(TRACK), Some(Unkept::Waiting));

    assert_eq!(commit(&mut session, 0.25, &[]), keeps(0.25));
    assert_eq!(sync(&mut session, &[(GAIN, 0.25)]), []);
    assert_eq!(session.next_capture(), Some(QUIET));
    let plans = session.poll(QUIET);
    assert!(matches!(plans[..], [Plan::Capture { .. }]), "{plans:?}");
}

/// An edit of the project during a drag reaches the plugin, which keeps the
/// dragged value, also through a reload.
#[test]
fn an_edit_during_a_drag_keeps_the_dragged_value() {
    let (mut session, run) = live(&[(2, 0.5)], Saves::Comparable);
    sent(session.preview(TRACK, GAIN, 0.25), run);
    let plans = sync(&mut session, &[(2, 0.75)]);
    assert_eq!(sent(plans.into_iter().next(), run).1, [(2, 0.75)]);
    let plans = sync(&mut session, &[]);
    let reload = matches!(&plans[..], [Plan::Voice { how: Sync::Reload, voice: sent, .. }]
        if *sent == voice(&[(GAIN, 0.25)]));
    assert!(reload, "{plans:?}");
}
