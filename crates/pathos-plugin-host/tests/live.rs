//! Live runs of the test plugin, each with the real host on a thread of its
//! own (ADR 41). The tests wait for news up to a deadline, and never for a
//! time.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

mod watched;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use pathos_assets::{AssetFolder, PluginState};
use pathos_core::{ContentHash, Parameter, PluginFormat, PluginIdentifier};
use pathos_live::voice::Voice;
use pathos_plugin_ipc::app::Playback;
use pathos_plugin_ipc::block::{Event, EventKind, Frame};
use pathos_plugin_ipc::ring::{Played, Taken};
use pathos_plugin_ipc::wait::Deadline;
use pathos_plugins::live::{LiveNews, LiveRun, LiveStart, Said};
use pathos_test_plugin::{GAIN, ID, sample};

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
        self.runs += 1;
        let parameters = values.iter().map(|&(id, value)| Parameter {
            id,
            value: value.to_bits(),
        });
        let start = LiveStart {
            document: 1,
            track: 0,
            run: self.runs,
            voice: Voice {
                format: PluginFormat::Clap,
                identifier: PluginIdentifier::new(ID).unwrap(),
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
    match said(news, run) {
        Said::Ready { playback, latency } => (playback, latency),
        Said::Failed(reason) => panic!("{reason}"),
    }
}

/// Waits until the thread of a run has ended.
fn ended(news: &Receiver<LiveNews>) {
    assert!(news.recv_timeout(LIMIT).is_err(), "the run says more");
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
