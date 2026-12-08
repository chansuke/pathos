//! Live runs of the test plugin, each with the real host on a thread of its
//! own (ADR 41). The tests wait for news up to a deadline, and never for a
//! time.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

mod watched;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod window_server;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use pathos_assets::{AssetFolder, PluginState};
use pathos_core::{ContentHash, Parameter, PluginFormat, PluginIdentifier};
use pathos_live::settled::Saves;
use pathos_live::voice::Voice;
use pathos_plugin_ipc::app::{CHECK_EVERY, Playback};
use pathos_plugin_ipc::block::{Event, EventKind, Frame};
use pathos_plugin_ipc::message::Change;
use pathos_plugin_ipc::ring::{Played, Taken};
use pathos_plugin_ipc::wait::Deadline;
use pathos_plugins::live::{LiveNews, LiveRun, LiveStart, NO_FOLDER, Said};
use pathos_test_plugin::ports::NO_STATE;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use pathos_test_plugin::window::{WINDOW_CLOSES, WINDOW_FLOATING_ONLY, WINDOW_NONE};
use pathos_test_plugin::{
    FAULT, FAULT_CRASH, FAULT_HANG, GAIN, GESTURE, GESTURE_CLEAN, GESTURE_GAIN, GESTURE_MARK, HANG,
    HANG_IN_ACTIVATION, ID, LATENCY, PROCESS_CALLS, STATE_COUNTS, sample,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use pathos_test_plugin::{WINDOW, WINDOW_DESTROYS};

use crate::watched::Watched;

const RATE: u32 = 48_000;
const BLOCK: usize = 128;
const LIMIT: Duration = Duration::from_secs(15);

fn soon() -> Deadline {
    Deadline::after(LIMIT)
}

/// A folder with a copy of the test plugin and the states of a project, and
/// the hosts of its runs. The folder is removed at the end of the test.
struct Live {
    path: PathBuf,
    watched: Watched,
    runs: u64,
    /// Whether its hosts have a Wayland display, which only their plugin's
    /// window uses.
    wayland: bool,
}

impl Live {
    fn new(name: &str) -> Self {
        let watched = Watched::new(&format!("live-{name}"), || {});
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("live-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let library = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
        let built = std::env::current_exe().unwrap().with_file_name(library);
        fs::copy(built, path.join("test.clap")).unwrap();
        Self {
            path,
            watched,
            runs: 0,
            wayland: false,
        }
    }

    fn folder(&self) -> AssetFolder {
        AssetFolder::beside(&self.path.join("song.pathos")).unwrap()
    }

    /// Stores a state with this gain and latency, and gives its hash.
    fn state(&self, gain: f64, latency: u32) -> ContentHash {
        let mut bytes = gain.to_le_bytes().to_vec();
        bytes.extend(latency.to_le_bytes());
        bytes.extend(0_u32.to_le_bytes());
        let state = PluginState::new(bytes).unwrap();
        self.folder().store_state(&state).unwrap();
        ContentHash::from_bytes(state.id().to_bytes())
    }

    /// Starts a run of track 0 with `state` and then `values`, and gives
    /// what it says.
    fn start(
        &mut self,
        state: Option<ContentHash>,
        values: &[(u32, f64)],
    ) -> (LiveRun, Receiver<LiveNews>) {
        self.start_plugin(ID, state, values)
    }

    /// The same with the plugin `id` of the file, whose settings are number
    /// 1.
    fn start_plugin(
        &mut self,
        id: &str,
        state: Option<ContentHash>,
        values: &[(u32, f64)],
    ) -> (LiveRun, Receiver<LiveNews>) {
        self.runs += 1;
        let parameters = values.iter().map(|&(id, value)| Parameter {
            id,
            value: value.to_bits(),
        });
        let start = LiveStart {
            document: 1,
            track: 0,
            run: self.runs,
            number: 1,
            voice: Voice {
                format: PluginFormat::Clap,
                identifier: PluginIdentifier::new(id).unwrap(),
                state,
                parameters: parameters.collect(),
            },
            file: self.path.join("test.clap"),
            folder: Some(self.folder()),
            rate: NonZeroU32::new(RATE).unwrap(),
            block: BLOCK as u32,
        };
        let (sender, news) = mpsc::channel();
        let say = move |news| sender.send(news).unwrap();
        let program = self
            .watched
            .program(env!("CARGO_BIN_EXE_pathos-plugin-host"));
        // A floating Wayland window of the test plugin needs no display.
        let program = if self.wayland {
            program.env("WAYLAND_DISPLAY", "wayland-test")
        } else {
            program
        };
        (start.spawn(program, say).unwrap(), news)
    }

    /// Checks that no process is left, and removes the folder.
    fn close(self) {
        self.watched.check_that_all_ended();
        fs::remove_dir_all(&self.path).unwrap();
    }
}

/// The next thing that a run says, which is for its own run.
fn said(news: &Receiver<LiveNews>, run: u64) -> Said {
    let news = news.recv_timeout(LIMIT).expect("the run said nothing");
    assert_eq!((news.document, news.track, news.run), (1, 0, run));
    news.said
}

fn ready(news: &Receiver<LiveNews>, run: u64) -> (Playback, u32) {
    ready_with(news, run).0
}

/// The end of a run that is ready, and whether its plugin's saves compare,
/// which the run says next.
fn ready_with(news: &Receiver<LiveNews>, run: u64) -> ((Playback, u32), Saves) {
    let ready = match said(news, run) {
        Said::Ready { playback, latency } => (playback, latency),
        other => panic!("not ready: {}", describe(&other)),
    };
    match said(news, run) {
        Said::Saves(saves) => (ready, saves),
        other => panic!("not the saves: {}", describe(&other)),
    }
}

fn describe(said: &Said) -> String {
    match said {
        Said::Ready { latency, .. } => format!("ready with latency {latency}"),
        Said::Restarting => "restarting".to_owned(),
        Said::Restarted { latency } => format!("restarted with latency {latency}"),
        Said::Done { number } => format!("done with {number}"),
        Said::Changed { number, change } => format!("changed on {number}: {change:?}"),
        Said::Ended(reason) => format!("ended: {reason}"),
        Said::Failed(reason) => format!("failed: {reason}"),
        Said::Saves(saves) => format!("saves: {saves:?}"),
        Said::Captured { ask, number, state } => {
            format!("capture {ask} on {number}: {state:?}")
        }
        Said::NotCaptured { ask, reason } => format!("capture {ask} failed: {reason}"),
        Said::Parameters(listed) => format!("parameters: {listed:?}"),
        Said::Window(opened) => format!("window: {opened:?}"),
        Said::WindowClosed => "window closed".to_owned(),
    }
}

fn set(id: u32, value: f64) -> Event {
    let kind = EventKind::Parameter { id, value };
    Event { frame: 0, kind }
}

/// Plays `playback` with a note until `faulty` says something, and gives
/// that. Each block after the first must have sound.
fn play_until(playback: &mut Playback, faulty: &Receiver<LiveNews>, run: u64) -> Said {
    exchange(playback, &[note_on()]);
    let deadline = soon();
    loop {
        assert!(!deadline.has_passed(), "the faulty run said nothing");
        if let Ok(news) = faulty.try_recv() {
            assert_eq!((news.document, news.track, news.run), (1, 0, run));
            return news.said;
        }
        assert!(playback.wait_until_ready(soon()).unwrap(), "no sound");
        let (taken, out) = exchange(playback, &[]);
        assert_eq!(taken, Taken::Sound);
        assert_ne!(out, vec![[0.0; 2]; BLOCK]);
    }
}

/// A run whose plugin does `fault` in a block ends with `reason`, and another
/// run plays on meanwhile and afterwards.
fn only_the_faulty_run_ends(name: &str, fault: f64, reason: &str) {
    let mut live = Live::new(name);
    let (faulty_run, faulty) = live.start(None, &[]);
    let (mut faulty_playback, _) = ready(&faulty, 1);
    let (other_run, other) = live.start(None, &[]);
    let (mut playback, _) = ready(&other, 2);

    exchange(&mut faulty_playback, &[set(FAULT, fault)]);
    let last = play_until(&mut playback, &faulty, 1);
    let Said::Ended(why) = &last else {
        panic!("not ended: {}", describe(&last));
    };
    assert!(why.starts_with(reason), "{why}");
    ended(&faulty);
    drop(faulty_run);

    let mut out = [[9.0; 2]; BLOCK];
    let played = faulty_playback.exchange(&[], None, false, &mut out);
    assert_eq!((played, out), (Played::Ended, [[0.0; 2]; BLOCK]));
    assert!(playback.wait_until_ready(soon()).unwrap());
    assert_eq!(exchange(&mut playback, &[]).0, Taken::Sound);
    drop(other_run);
    ended(&other);
    drop((faulty_playback, playback));
    live.close();
}

/// Waits until the thread of a run has ended.
/// The run's thread has ended: it says nothing more and drops its end of
/// the news. A run that only stays quiet has not ended.
fn ended(news: &Receiver<LiveNews>) {
    match news.recv_timeout(LIMIT) {
        Err(mpsc::RecvTimeoutError::Disconnected) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the run did not end"),
        Ok(more) => panic!("the run says more: {}", describe(&more.said)),
    }
}

fn note_on() -> Event {
    let kind = EventKind::NoteOn {
        note: 1,
        key: 60,
        velocity: 1.0,
    };
    Event { frame: 0, kind }
}

/// Sends a block with `events`, and gives the result of the one before.
fn exchange(playback: &mut Playback, events: &[Event]) -> (Taken, Vec<Frame>) {
    let mut out = vec![[9.0; 2]; BLOCK];
    match playback.exchange(events, None, false, &mut out) {
        Played::Exchanged(exchanged) => {
            assert_eq!(exchanged.sent, Ok(()));
            (exchanged.taken, out)
        }
        Played::Ended => panic!("the host has ended"),
    }
}

/// The run loads the state and then sets the values, before the plugin is
/// activated: the latency comes from the state, and the gain from a value.
/// Dropping the run ends its host.
#[test]
fn a_run_plays_its_voice_and_ends_when_it_is_dropped() {
    let mut live = Live::new("voice");
    let state = live.state(0.25, 7);
    let (run, news) = live.start(Some(state), &[(GAIN, 0.75)]);
    let (mut playback, latency) = ready(&news, 1);
    assert_eq!(latency, 7);

    exchange(&mut playback, &[note_on()]);
    assert!(playback.wait_until_ready(soon()).unwrap());
    let (taken, out) = exchange(&mut playback, &[]);
    assert_eq!(taken, Taken::Sound);
    let expected = (0..BLOCK as u64).map(|frame| match frame.checked_sub(7) {
        Some(age) => {
            let left = sample(age, RATE, 60, 1.0, 0.75);
            [left, left * -0.5]
        }
        None => [0.0; 2],
    });
    assert_eq!(out, expected.collect::<Vec<_>>());

    drop(run);
    ended(&news);
    drop(playback);
    live.close();
}

#[test]
fn a_crash_ends_only_its_run() {
    only_the_faulty_run_ends("crash", FAULT_CRASH, "the plugin host ended: ");
}

/// A block that is not done for two seconds ends the run, although its
/// thread waits for no request.
#[test]
fn a_plugin_that_is_too_slow_ends_only_its_run() {
    let reason = "the plugin host did not answer in time";
    only_the_faulty_run_ends("slow", FAULT_HANG, reason);
}

/// Plays blocks until the run says something, and gives that and the output
/// of a block that was sent after it, unless the host ended.
fn play_until_said(playback: &mut Playback, news: &Receiver<LiveNews>) -> (Said, Vec<Frame>) {
    let deadline = soon();
    loop {
        assert!(!deadline.has_passed(), "the run said nothing");
        if let Ok(heard) = news.try_recv() {
            let mut out = Vec::new();
            for _ in 0..2 {
                if !playback.wait_until_ready(soon()).unwrap() {
                    break;
                }
                out = exchange(playback, &[]).1;
            }
            return (heard.said, out);
        }
        if !playback.wait_until_ready(soon()).unwrap() {
            // The host has ended, and the run says why.
            let heard = news.recv_timeout(LIMIT).expect("the run said nothing");
            return (heard.said, Vec::new());
        }
        exchange(playback, &[]);
    }
}

/// A new group of values reaches the plugin of a run while it plays, in the
/// order that they were sent, and the run says when it has each. Taking a
/// value back, as an undo does, is a new group too. A group that the plugin
/// cannot take ends the run.
#[test]
fn a_run_takes_new_values_while_it_plays() {
    let mut live = Live::new("values");
    let (run, news) = live.start(None, &[(GAIN, 0.75)]);
    let (mut playback, _) = ready(&news, 1);
    exchange(&mut playback, &[note_on()]);
    let gain = |out: &[Frame]| out.iter().map(|it| it[0]).fold(0.0, f32::max);
    run.set(2, vec![(GAIN, 0.25)]);
    run.set(3, vec![(GAIN, 0.125)]);
    let (said, _) = play_until_said(&mut playback, &news);
    assert!(
        matches!(said, Said::Done { number: 2 }),
        "{}",
        describe(&said)
    );
    let (said, quiet) = play_until_said(&mut playback, &news);
    assert!(
        matches!(said, Said::Done { number: 3 }),
        "{}",
        describe(&said)
    );
    run.set(4, vec![(GAIN, 0.75)]);
    let (said, loud) = play_until_said(&mut playback, &news);
    assert!(
        matches!(said, Said::Done { number: 4 }),
        "{}",
        describe(&said)
    );
    // The ramp of a note at full velocity peaks at its gain times 61/1024.
    assert_eq!(gain(&quiet), (0.125 * 61.0 / 1024.0) as f32);
    assert_eq!(gain(&loud), (0.75 * 61.0 / 1024.0) as f32);

    run.set(5, vec![(GAIN, 0.5), (999, 0.5)]);
    let (said, _) = play_until_said(&mut playback, &news);
    let Said::Ended(why) = &said else {
        panic!("not ended: {}", describe(&said));
    };
    assert_eq!(why, "the plugin has no parameter 999");
    ended(&news);
    drop((run, playback));
    live.close();
}

/// The value of parameter `id` in the list of `run`'s plugin, which the run
/// is asked for, and whether the plugin lets a host set it.
fn listed(live: &LiveRun, news: &Receiver<LiveNews>, run: u64, id: u32) -> (f64, bool) {
    live.parameters();
    let said = said(news, run);
    let Said::Parameters(Ok(parameters)) = &said else {
        panic!("not a list: {}", describe(&said));
    };
    let parameter = parameters.iter().find(|it| it.id == id).unwrap();
    (parameter.value, parameter.read_only)
}

/// A run lists the parameters of its plugin on its thread, with the values
/// that the plugin has then and whether a host may set each.
#[test]
fn a_run_lists_the_parameters_of_its_plugin() {
    let mut live = Live::new("list");
    let (run, news) = live.start(None, &[(GAIN, 0.75)]);
    let (playback, _) = ready(&news, 1);
    assert_eq!(listed(&run, &news, 1, GAIN), (0.75, false));
    assert!(listed(&run, &news, 1, PROCESS_CALLS).1, "it is read-only");
    run.set(2, vec![(GAIN, 0.25)]);
    done(&news, 1, 2);
    assert_eq!(listed(&run, &news, 1, GAIN), (0.25, false));
    drop(run);
    ended(&news);
    drop(playback);
    live.close();
}

/// A run opens its plugin's window and closes it as the window asks, and
/// says when the plugin closed it. A window that cannot open says why, and
/// the run goes on. The test plugin's floating Wayland window needs no
/// display, and its hosts have no X11 display. On macOS, a plugin without a
/// window is refused, and the window is Cocoa's; a host that finds no window
/// server fails the test in CI, and elsewhere says so and checks no more.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_run_opens_and_closes_its_plugins_window() {
    let mut live = Live::new("window");
    let (run, news) = live.start(None, &[]);
    let (playback, _) = ready(&news, 1);
    if cfg!(target_os = "macos") {
        run.set(1, vec![(WINDOW, f64::from(WINDOW_NONE))]);
        done(&news, 1, 1);
    }
    run.open_window("pathos test plugin - Track 1".to_owned());
    let refused = match said(&news, 1) {
        Said::Window(Err(reason)) => reason,
        other => panic!("not refused: {}", describe(&other)),
    };
    let why = if cfg!(target_os = "linux") {
        "no display is named"
    } else {
        "floating Cocoa"
    };
    assert!(refused.contains(why), "{refused}");
    drop(run);
    ended(&news);
    drop(playback);

    live.wayland = true;
    let closes = f64::from(WINDOW_FLOATING_ONLY | WINDOW_CLOSES);
    let (run, news) = live.start(None, &[]);
    let (playback, _) = ready(&news, 2);
    run.open_window("pathos test plugin - Track 1".to_owned());
    match said(&news, 2) {
        Said::Window(Ok(())) => {}
        Said::Window(Err(reason)) if reason.contains("no window server") => {
            drop(run);
            ended(&news);
            drop(playback);
            live.close();
            window_server::missing(&reason);
            return;
        }
        other => panic!("not opened: {}", describe(&other)),
    }
    run.close_window();
    assert!(matches!(said(&news, 2), Said::WindowClosed));
    run.set(2, vec![(WINDOW, closes)]);
    done(&news, 2, 2);
    run.open_window("pathos test plugin - Track 1".to_owned());
    assert!(matches!(said(&news, 2), Said::Window(Ok(()))));
    let closed = said(&news, 2);
    assert!(
        matches!(closed, Said::WindowClosed),
        "{}",
        describe(&closed)
    );
    assert_eq!(listed(&run, &news, 2, WINDOW_DESTROYS), (2.0, true));
    drop(run);
    ended(&news);
    drop(playback);
    live.close();
}

/// The plugin asks for a restart to change its latency, and the run says the
/// new one. A restart may be over before the run looks, so it need not say
/// that it restarts.
#[test]
fn a_restart_is_said_with_its_latency() {
    let mut live = Live::new("restart");
    let (run, news) = live.start(None, &[]);
    let (mut playback, _) = ready(&news, 1);
    exchange(&mut playback, &[set(LATENCY, 64.0)]);
    let last = match said(&news, 1) {
        Said::Restarting => said(&news, 1),
        other => other,
    };
    let restarted = matches!(last, Said::Restarted { latency: 64 });
    assert!(restarted, "{}", describe(&last));
    drop(run);
    ended(&news);

    // This restart never ends, so the run says that it restarts.
    let (run, news) = live.start(None, &[]);
    let (mut playback, _) = ready(&news, 2);
    let hangs = set(HANG, HANG_IN_ACTIVATION);
    exchange(&mut playback, &[hangs, set(LATENCY, 64.0)]);
    let last = said(&news, 2);
    assert!(matches!(last, Said::Restarting), "{}", describe(&last));
    // It says so once, although each look finds the restart. Nothing
    // signals that a look said nothing, so this waits for a few of them.
    let again = news.recv_timeout(CHECK_EVERY * 3);
    assert!(again.is_err(), "{}", describe(&again.unwrap().said));
    drop(run);
    ended(&news);
    drop(playback);
    live.close();
}

/// The next `count` changes that the run says, each with the settings that
/// the plugin had.
fn changes(news: &Receiver<LiveNews>, run: u64, count: usize) -> Vec<(u64, Change)> {
    let each = (0..count).map(|_| match said(news, run) {
        Said::Changed { number, change } => (number, change),
        other => panic!("not a change: {}", describe(&other)),
    });
    each.collect()
}

/// A gesture on the gain, as the run says it under the settings `number`.
fn clean(number: u64) -> Vec<(u64, Change)> {
    let gain = GESTURE_GAIN;
    let changes = [
        Change::Begin(GAIN),
        Change::Value {
            id: GAIN,
            value: gain,
        },
        Change::End {
            id: GAIN,
            value: gain,
        },
    ];
    changes.into_iter().map(|it| (number, it)).collect()
}

/// A run says each gesture of its plugin with the settings that the plugin
/// had: one before its first block, one in a block, and one before a group
/// of values, which is said before the group is done.
#[test]
fn a_run_says_each_change_with_the_settings_that_the_plugin_had() {
    let mut live = Live::new("gestures");
    let (run, news) = live.start(None, &[(GESTURE, GESTURE_CLEAN)]);
    let (mut playback, _) = ready(&news, 1);
    assert_eq!(changes(&news, 1, 3), clean(1));
    exchange(&mut playback, &[set(GESTURE, GESTURE_CLEAN)]);
    assert_eq!(changes(&news, 1, 3), clean(1));
    run.set(2, vec![(GESTURE, GESTURE_CLEAN)]);
    assert_eq!(changes(&news, 1, 3), clean(1));
    let done = said(&news, 1);
    assert!(
        matches!(done, Said::Done { number: 2 }),
        "{}",
        describe(&done)
    );
    assert!(playback.wait_until_ready(soon()).unwrap());
    exchange(&mut playback, &[set(GESTURE, GESTURE_CLEAN)]);
    assert_eq!(changes(&news, 1, 3), clean(2));
    drop(run);
    ended(&news);
    drop(playback);
    live.close();
}

/// No value of a plugin without the state extension may be kept, so each
/// change of its gesture is another change.
#[test]
fn a_gesture_of_a_plugin_without_state_is_said_as_other_changes() {
    let mut live = Live::new("no-state");
    let (run, news) = live.start_plugin(NO_STATE, None, &[]);
    let (mut playback, _) = ready(&news, 1);
    exchange(&mut playback, &[set(GESTURE, GESTURE_CLEAN)]);
    assert_eq!(changes(&news, 1, 3), [(1, Change::Other); 3]);
    drop(run);
    ended(&news);
    drop(playback);
    live.close();
}

/// What a capture of the run's plugin says: the state that it stored, or
/// none if the plugin had settled on it, with the settings that it had.
fn captured(news: &Receiver<LiveNews>, run: u64) -> (u64, u64, Option<ContentHash>) {
    match said(news, run) {
        Said::Captured { ask, number, state } => (ask, number, state),
        other => panic!("not a capture: {}", describe(&other)),
    }
}

fn done(news: &Receiver<LiveNews>, run: u64, number: u64) {
    let said = said(news, run);
    assert!(
        matches!(said, Said::Done { number: done } if done == number),
        "{}",
        describe(&said)
    );
}

/// A capture stores the plugin's state in the project's folder, unless it
/// may compare and the state is the one that the plugin settled on: at its
/// start, after a group of values, or at the last capture. A change that
/// the plugin reported before a group of values is still found after it. A
/// project without a folder stores nothing.
#[test]
fn a_run_captures_the_state_of_its_plugin() {
    let mut live = Live::new("capture");
    let (run, news) = live.start(None, &[]);
    let (end, saves) = ready_with(&news, 1);
    assert_eq!(saves, Saves::Comparable);
    let folder = Some(live.folder());

    run.capture(1, true, folder.clone());
    assert_eq!(captured(&news, 1), (1, 1, None));
    run.capture(2, false, folder.clone());
    let first = live.state(0.5, 0);
    assert_eq!(captured(&news, 1), (2, 1, Some(first)));

    run.set(2, vec![(GAIN, 0.25)]);
    done(&news, 1, 2);
    run.capture(3, true, folder.clone());
    assert_eq!(captured(&news, 1), (3, 2, None));

    // In a block, the plugin asks to mark its state on its main thread.
    let (mut playback, _) = end;
    exchange(&mut playback, &[set(GESTURE, GESTURE_MARK)]);
    assert_eq!(changes(&news, 1, 1), [(2, Change::Other)]);
    run.set(3, vec![(GAIN, 0.75)]);
    done(&news, 1, 3);
    run.capture(4, true, folder.clone());
    assert_eq!(captured(&news, 1), (4, 3, Some(live.state(0.75, 0))));
    run.capture(5, true, folder);
    assert_eq!(captured(&news, 1), (5, 3, None));

    run.capture(6, false, None);
    let failed = said(&news, 1);
    assert!(
        matches!(&failed, Said::NotCaptured { ask: 6, reason } if reason == NO_FOLDER),
        "{}",
        describe(&failed)
    );
    drop(run);
    ended(&news);
    drop(playback);
    live.close();
}

/// A plugin whose two saves differ has saves that do not compare, so each
/// capture is stored. One without the state extension cannot save.
#[test]
fn a_run_says_whether_its_plugins_saves_compare() {
    let mut live = Live::new("saves");
    let folder = Some(live.folder());
    let (run, news) = live.start(None, &[(STATE_COUNTS, 1.0)]);
    let (end, saves) = ready_with(&news, 1);
    assert_eq!(saves, Saves::Differ);
    run.capture(1, true, folder.clone());
    let (ask, number, state) = captured(&news, 1);
    assert_eq!((ask, number), (1, 1));
    assert!(state.is_some());
    drop(run);
    ended(&news);
    drop(end);

    let (run, news) = live.start_plugin(NO_STATE, None, &[]);
    let (end, saves) = ready_with(&news, 2);
    let no_state = "the plugin has no state".to_owned();
    assert_eq!(saves, Saves::Failed(no_state.clone()));
    run.capture(1, false, folder);
    let failed = said(&news, 2);
    assert!(
        matches!(&failed, Said::NotCaptured { ask: 1, reason } if *reason == no_state),
        "{}",
        describe(&failed)
    );
    drop(run);
    ended(&news);
    drop(end);
    live.close();
}
