//! Who starts a live run, what it is sent, and when it starts again, with the
//! time given by the test (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{Command, ContentHash, Parameter, PluginFormat, PluginIdentifier, Project};
use pathos_live::session::{News, NotLoaded, Plan, Session, What};
use pathos_live::voice::{Sync, Voice};

fn voice(format: PluginFormat, values: &[(u32, f64)]) -> Voice {
    Voice {
        format,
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

fn clap() -> Voice {
    voice(PluginFormat::Clap, &[])
}

fn file() -> PathBuf {
    PathBuf::from("/plugins/synth.clap")
}

fn seconds(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// The run of a plan that starts one.
fn started(plan: &Plan) -> u64 {
    match plan {
        Plan::Start { run, .. } => *run,
        other => panic!("not a start: {other:?}"),
    }
}

fn news(document: u64, track: u64, run: u64, what: What) -> News {
    News {
        document,
        track,
        run,
        what,
    }
}

#[test]
fn a_load_starts_a_new_run_with_the_voice_and_the_file() {
    let mut session = Session::default();
    let plan = session.load(2, clap(), file()).unwrap();
    assert_eq!(
        plan,
        Plan::Start {
            document: 0,
            track: 2,
            run: 1,
            number: 1,
            voice: clap(),
            file: file(),
        }
    );
    let other = session.load(3, clap(), file()).unwrap();
    assert_eq!(started(&other), 2);
}

#[test]
fn a_load_needs_a_clap_plugin_and_no_copy_that_runs() {
    let mut session = Session::default();
    for format in [PluginFormat::Vst3, PluginFormat::Au] {
        assert!(matches!(
            session.load(0, voice(format, &[]), file()),
            Err(NotLoaded::NotClap(f)) if f == format
        ));
    }
    let run = started(&session.load(0, clap(), file()).unwrap());
    assert!(matches!(
        session.load(0, clap(), file()),
        Err(NotLoaded::Running)
    ));
    session.hear(news(0, 0, run, What::Ready), seconds(0));
    assert!(matches!(
        session.load(0, clap(), file()),
        Err(NotLoaded::Running)
    ));
    session.hear(news(0, 0, run, What::Failed("ports".into())), seconds(1));
    assert_eq!(started(&session.load(0, clap(), file()).unwrap()), run + 1);
}

#[test]
fn every_refusal_says_why() {
    assert_eq!(
        NotLoaded::NotClap(PluginFormat::Vst3).to_string(),
        "only a CLAP plugin can play live, and this one is vst3"
    );
    assert_eq!(
        NotLoaded::Running.to_string(),
        "the plugin of this track is loaded already; unload it first"
    );
}

#[test]
fn an_unload_stops_the_run_and_ends_the_consent() {
    let mut session = Session::default();
    assert_eq!(session.unload(0), None);
    let run = started(&session.load(0, clap(), file()).unwrap());
    assert_eq!(session.unload(0), Some(Plan::Stop { track: 0, run }));
    assert_eq!(session.unload(0), None);
    assert_eq!(
        session.sync(|_| Some(voice(PluginFormat::Clap, &[(1, 0.5)]))),
        []
    );
    assert_eq!(session.poll(seconds(1000)), []);
}

#[test]
fn another_document_stops_every_run_and_starts_from_no_consent() {
    let mut session = Session::default();
    let first = started(&session.load(0, clap(), file()).unwrap());
    let second = started(&session.load(4, clap(), file()).unwrap());
    session.hear(
        news(0, 4, second, What::Failed("activate".into())),
        seconds(0),
    );
    assert_eq!(
        session.open(),
        [Plan::Stop {
            track: 0,
            run: first
        }]
    );
    assert_eq!(session.sync(|_| None), []);
    match session.load(0, clap(), file()).unwrap() {
        Plan::Start { document, run, .. } => assert_eq!((document, run), (1, second + 1)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_run_is_sent_each_new_voice_with_a_new_number() {
    let mut session = Session::default();
    let run = started(&session.load(1, clap(), file()).unwrap());
    assert_eq!(session.sync(|_| Some(clap())), []);
    let louder = voice(PluginFormat::Clap, &[(3, 0.5)]);
    assert_eq!(
        session.sync(|track| (track == 1).then(|| louder.clone())),
        [Plan::Voice {
            track: 1,
            run,
            number: 2,
            voice: louder.clone(),
            how: Sync::Change(vec![(3, 0.5)]),
        }]
    );
    assert_eq!(
        session.sync(|_| Some(clap())),
        [Plan::Voice {
            track: 1,
            run,
            number: 3,
            voice: clap(),
            how: Sync::Reload,
        }]
    );
}

#[test]
fn another_plugin_stops_the_run_and_a_redo_does_not_start_it() {
    let mut session = Session::default();
    let run = started(&session.load(1, clap(), file()).unwrap());
    assert_eq!(session.sync(|_| None), [Plan::Stop { track: 1, run }]);
    assert_eq!(session.sync(|_| Some(clap())), []);
    let mut session = Session::default();
    let run = started(&session.load(1, clap(), file()).unwrap());
    let other = Voice {
        identifier: PluginIdentifier::new("piano").unwrap(),
        ..clap()
    };
    assert_eq!(
        session.sync(|_| Some(other.clone())),
        [Plan::Stop { track: 1, run }]
    );
    assert_eq!(session.sync(|_| Some(clap())), []);
    assert_eq!(started(&session.load(1, clap(), file()).unwrap()), run + 1);
}

/// A session with a run of track 0 that is live from `at`, and its run.
fn live_at(at: Duration) -> (Session, u64) {
    let mut session = Session::default();
    let run = started(&session.load(0, clap(), file()).unwrap());
    session.hear(news(0, 0, run, What::Ready), at);
    (session, run)
}

#[test]
fn a_run_that_was_live_starts_again_after_1_5_and_30_seconds_then_waits_for_the_user() {
    let (mut session, mut run) = live_at(seconds(0));
    let mut now = seconds(10);
    for delay in [1, 5, 30] {
        session.hear(news(0, 0, run, What::Ended("crashed".into())), now);
        assert_eq!(session.next_retry(), Some(now + seconds(delay)));
        assert_eq!(
            session.poll(now + seconds(delay) - Duration::from_nanos(1)),
            []
        );
        now += seconds(delay);
        let plans = session.poll(now);
        assert_eq!(plans.len(), 1, "{plans:?}");
        let again = started(&plans[0]);
        assert!(again > run);
        assert_eq!(session.poll(now), []);
        run = again;
        session.hear(news(0, 0, run, What::Ready), now);
        now += seconds(60);
    }
    session.hear(news(0, 0, run, What::Ended("crashed".into())), now);
    assert_eq!(session.next_retry(), None);
    assert_eq!(session.poll(now + seconds(3600)), []);
    assert_eq!(started(&session.load(0, clap(), file()).unwrap()), run + 1);
}

#[test]
fn a_retry_starts_with_the_latest_voice_and_its_number() {
    let (mut session, run) = live_at(seconds(0));
    session.hear(news(0, 0, run, What::Ended("hung".into())), seconds(1));
    let louder = voice(PluginFormat::Clap, &[(3, 0.5)]);
    assert_eq!(session.sync(|_| Some(louder.clone())), []);
    assert_eq!(
        session.poll(seconds(2)),
        [Plan::Start {
            document: 0,
            track: 0,
            run: run + 1,
            number: 2,
            voice: louder,
            file: file(),
        }]
    );
}

#[test]
fn a_run_that_never_played_is_not_started_again() {
    let mut session = Session::default();
    let run = started(&session.load(0, clap(), file()).unwrap());
    session.hear(news(0, 0, run, What::Ended("crashed".into())), seconds(1));
    assert_eq!(session.next_retry(), None);
    assert_eq!(session.poll(seconds(100)), []);
    let (mut session, run) = live_at(seconds(0));
    session.hear(
        news(0, 0, run, What::Failed("parameters".into())),
        seconds(1),
    );
    assert_eq!(session.next_retry(), None);
    assert_eq!(session.poll(seconds(100)), []);
}

#[test]
fn ten_minutes_of_play_give_the_retries_back() {
    let (mut session, mut run) = live_at(seconds(0));
    let mut now = seconds(0);
    for (live, delay) in [(599, 1), (599, 5), (600, 1), (600, 1), (0, 5)] {
        now += seconds(live);
        session.hear(news(0, 0, run, What::Ended("crashed".into())), now);
        assert_eq!(session.next_retry(), Some(now + seconds(delay)), "{live} s");
        now += seconds(delay);
        run = started(&session.poll(now)[0]);
        session.hear(news(0, 0, run, What::Ready), now);
    }
}

#[test]
fn the_next_retry_is_the_earliest() {
    let mut session = Session::default();
    for track in [0, 1] {
        let run = started(&session.load(track, clap(), file()).unwrap());
        session.hear(news(0, track, run, What::Ready), seconds(0));
    }
    session.hear(news(0, 1, 2, What::Ended("crashed".into())), seconds(3));
    session.hear(news(0, 0, 1, What::Ended("crashed".into())), seconds(4));
    assert_eq!(session.next_retry(), Some(seconds(4)));
    assert_eq!(session.poll(seconds(4)).len(), 1);
    assert_eq!(session.next_retry(), Some(seconds(5)));
}

fn apply(commands: impl IntoIterator<Item = Command>) -> Project {
    commands
        .into_iter()
        .fold((Project::default(), 0), |(project, next), command| {
            project.apply(next, command).unwrap()
        })
        .0
}

#[test]
fn load_all_starts_each_unfrozen_clap_plugin_that_runs_not_yet() {
    let synth = PluginIdentifier::new("synth").unwrap();
    let set = |track, format| Command::SetPlugin {
        track,
        format,
        identifier: synth,
    };
    let project = apply([
        Command::AddTrack,
        Command::AddTrack,
        Command::AddTrack,
        Command::AddTrack,
        Command::AddTrack,
        Command::AddTrack,
        set(0, PluginFormat::Clap),
        set(1, PluginFormat::Vst3),
        set(3, PluginFormat::Clap),
        Command::FreezeTrack {
            track: 3,
            hash: ContentHash::from_bytes([1; 32]),
            frames: 10,
            rate: 48_000,
            channels: 2,
        },
        set(4, PluginFormat::Clap),
        set(5, PluginFormat::Clap),
    ]);
    let mut session = Session::default();
    assert_eq!(session.to_load_all(&project), [0, 4, 5]);
    let run = started(&session.load(4, clap(), file()).unwrap());
    assert_eq!(session.to_load_all(&project), [0, 5]);
    session.hear(news(0, 4, run, What::Failed("load".into())), seconds(0));
    assert_eq!(session.to_load_all(&project), [0, 4, 5]);
}
