//! Who starts a live run, what it is sent, and when it starts again, with the
//! time given by the test (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{Command, ContentHash, Parameter, PluginFormat, PluginIdentifier, Project};
use pathos_live::session::{Click, News, NotLoaded, Plan, Session, Status, What};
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

/// A click on `Load` for `track`, and the load right after it.
fn load(session: &mut Session, track: u64, voice: Voice, file: PathBuf) -> Result<Plan, NotLoaded> {
    let click = session.click(track, &voice);
    session.load(click, voice, file)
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
    let plan = load(&mut session, 2, clap(), file()).unwrap();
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
    let other = load(&mut session, 3, clap(), file()).unwrap();
    assert_eq!(started(&other), 2);
}

#[test]
fn a_load_needs_a_clap_plugin_and_no_copy_that_runs() {
    let mut session = Session::default();
    for format in [PluginFormat::Vst3, PluginFormat::Au] {
        assert!(matches!(
            load(&mut session,0, voice(format, &[]), file()),
            Err(NotLoaded::NotClap(f)) if f == format
        ));
    }
    let run = started(&load(&mut session, 0, clap(), file()).unwrap());
    assert!(matches!(
        load(&mut session, 0, clap(), file()),
        Err(NotLoaded::Running)
    ));
    session.hear(news(0, 0, run, What::Ready), seconds(0));
    assert!(matches!(
        load(&mut session, 0, clap(), file()),
        Err(NotLoaded::Running)
    ));
    session.hear(news(0, 0, run, What::Failed("ports".into())), seconds(1));
    assert_eq!(
        started(&load(&mut session, 0, clap(), file()).unwrap()),
        run + 1
    );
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
    let run = started(&load(&mut session, 0, clap(), file()).unwrap());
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
    let first = started(&load(&mut session, 0, clap(), file()).unwrap());
    let second = started(&load(&mut session, 4, clap(), file()).unwrap());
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
    match load(&mut session, 0, clap(), file()).unwrap() {
        Plan::Start { document, run, .. } => assert_eq!((document, run), (1, second + 1)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_run_is_sent_each_new_voice_with_a_new_number() {
    let mut session = Session::default();
    let run = started(&load(&mut session, 1, clap(), file()).unwrap());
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
    let run = started(&load(&mut session, 1, clap(), file()).unwrap());
    assert_eq!(session.sync(|_| None), [Plan::Stop { track: 1, run }]);
    assert_eq!(session.sync(|_| Some(clap())), []);
    let mut session = Session::default();
    let run = started(&load(&mut session, 1, clap(), file()).unwrap());
    let other = Voice {
        identifier: PluginIdentifier::new("piano").unwrap(),
        ..clap()
    };
    assert_eq!(
        session.sync(|_| Some(other.clone())),
        [Plan::Stop { track: 1, run }]
    );
    assert_eq!(session.sync(|_| Some(clap())), []);
    assert_eq!(
        started(&load(&mut session, 1, clap(), file()).unwrap()),
        run + 1
    );
}

/// A session with a run of track 0 that is live from `at`, and its run.
fn live_at(at: Duration) -> (Session, u64) {
    let mut session = Session::default();
    let run = started(&load(&mut session, 0, clap(), file()).unwrap());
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
    assert_eq!(
        started(&load(&mut session, 0, clap(), file()).unwrap()),
        run + 1
    );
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
    let run = started(&load(&mut session, 0, clap(), file()).unwrap());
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
        let run = started(&load(&mut session, track, clap(), file()).unwrap());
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
    let tracks = |clicks: Vec<Click>| clicks.iter().map(Click::track).collect::<Vec<_>>();
    let mut session = Session::default();
    assert_eq!(tracks(session.to_load_all(&project)), [0, 4, 5]);
    let mut clicks = session.to_load_all(&project);
    let run = started(&session.load(clicks.remove(1), clap(), file()).unwrap());
    assert_eq!(tracks(session.to_load_all(&project)), [0, 5]);
    session.hear(news(0, 4, run, What::Failed("load".into())), seconds(0));
    assert_eq!(tracks(session.to_load_all(&project)), [0, 4, 5]);
    session.open();
    assert_eq!(
        session.load(clicks.remove(0), clap(), file()),
        Err(NotLoaded::Stale)
    );
}

#[test]
fn a_click_starts_nothing_after_another_document_or_plugin() {
    let mut session = Session::default();
    let click = session.click(0, &clap());
    let piano = Voice {
        identifier: PluginIdentifier::new("piano").unwrap(),
        ..clap()
    };
    assert_eq!(
        session.load(click.clone(), piano, file()),
        Err(NotLoaded::Stale)
    );
    let vst3 = voice(PluginFormat::Vst3, &[]);
    assert_eq!(
        session.load(session.click(0, &vst3), clap(), file()),
        Err(NotLoaded::Stale)
    );
    let louder = voice(PluginFormat::Clap, &[(1, 0.5)]);
    let mut other = session.clone();
    assert_eq!(
        started(&other.load(click.clone(), louder, file()).unwrap()),
        1
    );
    session.open();
    assert_eq!(session.load(click, clap(), file()), Err(NotLoaded::Stale));
    assert_eq!(session.status(0), Status::Off);
    assert_eq!(
        NotLoaded::Stale.to_string(),
        "the plugin or the project changed since the click; click Load again"
    );
}

#[test]
fn news_of_an_old_document_run_or_host_changes_nothing() {
    let (mut session, run) = live_at(seconds(0));
    session.hear(news(0, 0, run, What::Ended("crashed".into())), seconds(10));
    let waiting = session.clone();
    for stale in [
        news(0, 0, run, What::Ended("ended again".into())),
        news(0, 0, run, What::Failed("late".into())),
        news(0, 0, run + 1, What::Ready),
        news(0, 1, run, What::Ready),
    ] {
        assert!(!session.hear(stale.clone(), seconds(11)), "{stale:?}");
        assert_eq!(session, waiting, "{stale:?}");
    }
    let next = started(&session.poll(seconds(11))[0]);
    let loading = session.clone();
    for stale in [
        news(0, 0, run, What::Ready),
        news(0, 0, run, What::Ended("old".into())),
        news(1, 0, next, What::Ready),
    ] {
        assert!(!session.hear(stale.clone(), seconds(12)), "{stale:?}");
        assert_eq!(session, loading, "{stale:?}");
    }
    assert!(session.hear(news(0, 0, next, What::Ready), seconds(12)));
    assert_eq!(session.status(0), Status::Live);
    let live = session.clone();
    session.open();
    assert!(!session.hear(news(0, 0, next, What::Ended("x".into())), seconds(13)));
    assert!(
        !live
            .clone()
            .hear(news(1, 0, next, What::Ended("x".into())), seconds(13))
    );
}

#[test]
fn the_status_follows_the_run() {
    let mut session = Session::default();
    assert_eq!(session.status(0), Status::Off);
    let run = started(&load(&mut session, 0, clap(), file()).unwrap());
    assert_eq!(session.status(0), Status::Loading);
    session.hear(news(0, 0, run, What::Restarting), seconds(0));
    assert_eq!(session.status(0), Status::Loading);
    session.hear(news(0, 0, run, What::Ready), seconds(0));
    assert_eq!(session.status(0), Status::Live);
    session.hear(news(0, 0, run, What::Restarted), seconds(1));
    assert_eq!(session.status(0), Status::Live);
    session.hear(news(0, 0, run, What::Restarting), seconds(1));
    assert_eq!(session.status(0), Status::Restarting);
    session.hear(news(0, 0, run, What::Ready), seconds(1));
    assert_eq!(session.status(0), Status::Restarting);
    session.hear(news(0, 0, run, What::Restarted), seconds(2));
    assert_eq!(session.status(0), Status::Live);
    session.hear(news(0, 0, run, What::Restarting), seconds(3));
    session.hear(news(0, 0, run, What::Ended("crashed".into())), seconds(4));
    assert_eq!(session.status(0), Status::Retry { at: seconds(5) });
    let run = started(&session.poll(seconds(5))[0]);
    assert_eq!(session.status(0), Status::Loading);
    session.hear(news(0, 0, run, What::Failed("activate".into())), seconds(6));
    assert_eq!(session.status(0), Status::Failed);
    session.unload(0);
    assert_eq!(session.status(0), Status::Off);
}

#[test]
fn a_reload_shows_loading_until_the_host_has_used_it() {
    let (mut session, run) = live_at(seconds(0));
    let louder = voice(PluginFormat::Clap, &[(1, 0.5)]);
    let softer = voice(PluginFormat::Clap, &[(1, 0.25)]);
    session.sync(|_| Some(louder.clone()));
    assert_eq!(session.status(0), Status::Live, "a change is no reload");
    let plans = session.sync(|_| Some(clap()));
    let Plan::Voice { number, .. } = plans[0] else {
        panic!("{plans:?}")
    };
    assert_eq!(session.status(0), Status::Loading);
    session.sync(|_| Some(softer.clone()));
    for (done, status) in [
        (number - 1, Status::Loading),
        (number, Status::Live),
        (number + 1, Status::Live),
    ] {
        let mut session = session.clone();
        session.hear(news(0, 0, run, What::Done { number: done }), seconds(1));
        assert_eq!(session.status(0), status, "done {done}");
    }
    session.sync(|_| Some(louder.clone()));
    let reloading = session.clone();
    session.hear(news(0, 0, run, What::Ended("crashed".into())), seconds(2));
    let next = started(&session.poll(seconds(3))[0]);
    session.hear(news(0, 0, next, What::Ready), seconds(3));
    assert_eq!(
        session.status(0),
        Status::Live,
        "a new host starts with the voice"
    );
    let mut session = reloading;
    session.hear(
        news(0, 0, run, What::Done { number: number + 2 }),
        seconds(1),
    );
    assert_eq!(session.status(0), Status::Live);
}

#[test]
fn the_errors_stay_until_the_user_starts_the_plugin_again() {
    let (mut session, run) = live_at(seconds(0));
    assert_eq!(session.errors(0), [] as [String; 0]);
    session.hear(news(0, 0, run, What::Ended("crashed".into())), seconds(1));
    let next = started(&session.poll(seconds(2))[0]);
    session.hear(news(0, 0, next, What::Ready), seconds(2));
    assert_eq!(session.errors(0), ["crashed"]);
    session.hear(news(0, 0, next, What::Failed("hung".into())), seconds(3));
    assert_eq!(session.errors(0), ["crashed", "hung"]);
    assert_eq!(session.errors(1), [] as [String; 0]);
    started(&load(&mut session, 0, clap(), file()).unwrap());
    assert_eq!(session.errors(0), [] as [String; 0]);
}
