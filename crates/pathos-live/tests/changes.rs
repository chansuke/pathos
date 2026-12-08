//! What becomes of a change that a live plugin made by itself (ADR 41): a
//! clean gesture of the settings that the project has is one edit, which is
//! not sent back to the plugin, and any other change of a current run marks
//! its track as modified.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{Command, Parameter, PluginFormat, PluginIdentifier};
use pathos_live::gesture::Change;
use pathos_live::session::{Changed, News, Plan, Session, Status, What};
use pathos_live::voice::{Sync, Voice};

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

/// A session in which track 0's plugin plays `values` live, and its run.
fn live(values: &[(u32, f64)]) -> (Session, u64) {
    let mut session = Session::default();
    let voice = voice(values);
    let click = session.click(0, &voice);
    let plan = session.load(click, voice, PathBuf::from("/synth.clap"));
    let Ok(Plan::Start { run, number: 1, .. }) = plan else {
        panic!("not a start: {plan:?}");
    };
    hear(&mut session, run, What::Ready);
    (session, run)
}

fn hear(session: &mut Session, run: u64, what: What) -> bool {
    let news = News {
        document: 0,
        track: 0,
        run,
        what,
    };
    session.hear(news, Duration::ZERO)
}

/// What track 0's `run` makes of a gesture to `value` on parameter 3, under
/// the settings `number`: the edit of its end, if any.
fn gesture(session: &mut Session, run: u64, number: u64, value: f64) -> Option<Command> {
    let changes = [
        Change::Begin(3),
        Change::Value { id: 3, value },
        Change::End { id: 3, value },
    ];
    let mut edits: Vec<_> = changes
        .into_iter()
        .map(|change| changed(session, run, number, change))
        .collect();
    assert_eq!(edits[..2], [None, None], "an edit before the end");
    edits.pop().unwrap()
}

fn changed(session: &mut Session, run: u64, number: u64, change: Change) -> Option<Command> {
    let changed = Changed {
        document: 0,
        track: 0,
        run,
        number,
        change,
    };
    session.changed(changed, Duration::ZERO)
}

fn set(value: f64) -> Option<Command> {
    Some(Command::SetPluginParameter {
        track: 0,
        id: 3,
        value: value.to_bits(),
    })
}

#[test]
fn a_clean_gesture_is_one_edit_that_is_not_sent_back() {
    let (mut session, run) = live(&[]);
    assert_eq!(gesture(&mut session, run, 1, 0.5), set(0.5));
    assert!(!session.modified(0));
    assert_eq!(session.sync(|_| Some(voice(&[(3, 0.5)]))), []);
    assert_eq!(gesture(&mut session, run, 1, -0.0), set(-0.0));
    assert_eq!(session.sync(|_| Some(voice(&[(3, -0.0)]))), []);
    assert_eq!(session.status(0), Status::Live);
}

#[test]
fn a_gesture_to_the_value_of_the_project_makes_no_edit() {
    let (mut session, run) = live(&[(1, 0.75), (3, 0.5)]);
    assert_eq!(gesture(&mut session, run, 1, 0.5), None);
    assert!(!session.modified(0));
    assert_eq!(gesture(&mut session, run, 1, 0.25), set(0.25));
    let now = voice(&[(1, 0.75), (3, 0.25)]);
    assert_eq!(session.sync(|_| Some(now.clone())), []);
}

/// A gesture of settings that the plugin had before the last ones that were
/// sent to it, or any other change, makes no edit but marks the track.
#[test]
fn an_old_or_unclear_change_marks_the_track_as_modified() {
    let (mut session, run) = live(&[]);
    let plans = session.sync(|_| Some(voice(&[(1, 0.5)])));
    assert!(
        matches!(plans[..], [Plan::Voice { number: 2, .. }]),
        "{plans:?}"
    );
    assert_eq!(gesture(&mut session, run, 1, 0.25), None);
    assert!(session.modified(0));
    assert!(hear(&mut session, run, What::Done { number: 2 }));
    assert_eq!(gesture(&mut session, run, 2, 0.25), set(0.25));
    assert!(session.modified(0), "only a new run or a reload forgets it");

    let (mut session, run) = live(&[]);
    assert_eq!(changed(&mut session, run, 1, Change::Other), None);
    assert!(session.modified(0));
    assert_eq!(session.status(0), Status::Live);
}

/// A change of an old run, or of a track that runs nothing, is not heard.
#[test]
fn a_change_of_an_old_run_is_not_heard() {
    let (mut session, run) = live(&[]);
    assert_eq!(gesture(&mut session, run + 1, 1, 0.5), None);
    assert_eq!(changed(&mut session, run - 1, 1, Change::Other), None);
    let other_track = Changed {
        document: 0,
        track: 1,
        run,
        number: 1,
        change: Change::Other,
    };
    let other_track = session.changed(other_track, Duration::ZERO);
    assert_eq!(other_track, None);
    let old_document = Changed {
        document: 1,
        track: 0,
        run,
        number: 1,
        change: Change::Other,
    };
    let old_document = session.changed(old_document, Duration::ZERO);
    assert_eq!(old_document, None);
    assert!(!session.modified(0));
    assert!(!session.modified(1));
}

/// A new run, and a reload that the host has used, start from the project's
/// settings again.
#[test]
fn a_new_run_or_a_reload_forgets_the_changes() {
    let (mut session, run) = live(&[(3, 0.5)]);
    changed(&mut session, run, 1, Change::Other);
    let plans = session.sync(|_| Some(voice(&[])));
    let reload = Plan::Voice {
        track: 0,
        run,
        number: 2,
        voice: voice(&[]),
        how: Sync::Reload,
    };
    assert_eq!(plans, [reload]);
    assert!(hear(&mut session, run, What::Done { number: 1 }));
    assert!(session.modified(0), "the reload is not used yet");
    assert!(hear(&mut session, run, What::Done { number: 2 }));
    assert!(!session.modified(0));

    changed(&mut session, run, 2, Change::Other);
    assert!(hear(&mut session, run, What::Ended("crashed".into())));
    let plans = session.poll(Duration::from_secs(1));
    let [Plan::Start { run: next, .. }] = plans[..] else {
        panic!("no retry: {plans:?}");
    };
    assert!(!session.modified(0));
    hear(&mut session, next, What::Ready);
    assert_eq!(gesture(&mut session, next, 2, 0.5), set(0.5));
}
