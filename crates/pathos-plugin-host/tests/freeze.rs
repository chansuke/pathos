//! Freezing tracks with the real host process and the test plugin (ADR 41).
//! The sound that they expect comes from the plugin's formula and the notes,
//! and never from another render.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

mod watched;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use pathos_assets::{AssetFolder, MAX_STATE_BYTES, PluginState};
use pathos_core::{AssetRef, Document, Edit, Project, Reference};
use pathos_folder::load_audio;
use pathos_plugin_ipc::block::Frame;
use pathos_plugins::Cancel;
use pathos_plugins::find::{Catalog, PluginSearch, System};
use pathos_plugins::freeze::{
    FreezeDone, FreezeEnd, FreezeError, FreezeLimits, FreezeProgress, FreezeRequest, Ready,
    StaleFreeze, freeze,
};
use pathos_plugins::jobs::{JobNews, Jobs, NotFrozen, Outcome};
use pathos_render::{Samples, at_rate};
use pathos_test_plugin::ports::{HANGS_ON_LOAD, MONO_MAIN, NO_STATE, REAL_TIME_ONLY};
use pathos_test_plugin::song::{WORDS, heard};
use pathos_test_plugin::{
    DEFAULT_GAIN, DRONE, DRONE_END, DRONE_START, FAULT, FAULT_CRASH, FAULT_FAILED, FAULT_FRAME,
    FAULT_HANG, FAULT_NOT_FINITE, FAULT_PORTS, GAIN, HANG, HANG_IN_ACTIVATION, HANG_IN_FLUSH, ID,
    LATENCY, MAX_LATENCY, SONG, STATE_CRASHES, STATE_HANGS, sample,
};
use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::{Config, TestRunner};

use crate::watched::Watched;

const RATE: u32 = 48_000;
const SECOND: u64 = RATE as u64;

/// A sample up to this level is quiet.
const QUIET: f32 = 1.0 / 1_048_576.0;

/// A project in a folder of its own, a folder with a copy of the test plugin,
/// and the hosts that freeze it. The folder is removed at the end of the test.
struct Studio {
    path: PathBuf,
    document: Document,
    catalog: Option<Arc<Catalog>>,
    limits: FreezeLimits,
    cancel: Cancel,
    watched: Watched,
}

impl Studio {
    /// With one track that has the plugin `id` and a clip of 100 beats. A hang
    /// of the plugin cancels the freeze.
    fn new(name: &str, id: &str, lines: &[&str]) -> Self {
        let cancel = Cancel::new().unwrap();
        let on_hang = cancel.clone();
        let studio = Self::with(name, id, lines, move || on_hang.cancel());
        Self { cancel, ..studio }
    }

    /// The same, but a hang of the plugin runs `on_hang`.
    fn with(name: &str, id: &str, lines: &[&str], on_hang: impl Fn() + Send + 'static) -> Self {
        let cancel = Cancel::new().unwrap();
        let watched = Watched::new(&format!("freeze-{name}"), on_hang);
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("freeze-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("plugins")).unwrap();
        let library = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
        let built = std::env::current_exe().unwrap().with_file_name(library);
        fs::copy(built, path.join("plugins/test.clap")).unwrap();
        let mut studio = Self {
            path,
            document: Document::default(),
            catalog: None,
            limits: FreezeLimits::default(),
            cancel,
            watched,
        };
        let plugin = format!("set-plugin 0 clap {id}");
        studio.edit(&["add-track", &plugin, "add-clip 0 0 96000"]);
        studio.edit(lines);
        studio
    }

    fn edit(&mut self, lines: &[&str]) {
        for line in lines {
            let edit = line.parse().unwrap();
            let edited = self.document.edit(edit);
            edited.unwrap_or_else(|error| panic!("{line}: {error}"));
        }
    }

    fn set(&mut self, parameters: &[(u32, f64)]) {
        for (id, value) in parameters {
            let value = value.to_bits();
            self.edit(&[&format!("set-plugin-parameter 0 {id} {value}")]);
        }
    }

    /// Stores a state of the plugin and sets it.
    fn set_state(&mut self, bytes: Vec<u8>) -> PluginState {
        let state = PluginState::new(bytes).unwrap();
        self.folder().store_state(&state).unwrap();
        let command = pathos_folder::set_state(0, &state);
        self.document.edit(Edit::Apply(command)).unwrap();
        state
    }

    fn folder(&self) -> AssetFolder {
        AssetFolder::beside(&self.path.join("song.pathos")).unwrap()
    }

    fn project(&self) -> &Project {
        self.document.history().present()
    }

    fn plugins(&self) -> PathBuf {
        self.path.join("plugins")
    }

    fn try_freeze(&self, progress: impl FnMut(FreezeProgress)) -> FreezeDone {
        self.try_freeze_for(None, progress)
    }

    fn try_freeze_for(
        &self,
        playback_rate: Option<NonZeroU32>,
        progress: impl FnMut(FreezeProgress),
    ) -> FreezeDone {
        let folder = Some(self.folder());
        let request = FreezeRequest::new(&self.document, 0, folder, playback_rate).unwrap();
        let search = PluginSearch {
            program: self
                .watched
                .program(env!("CARGO_BIN_EXE_pathos-plugin-host")),
            system: System::CURRENT,
            folders: vec![self.plugins()],
        };
        let catalog = self.catalog.clone();
        let (limits, cancel) = (&self.limits, &self.cancel);
        freeze(request, &search, catalog, limits, cancel, progress)
    }

    /// Freezes the track and gives what the window would get.
    fn ready(&mut self, playback_rate: Option<NonZeroU32>) -> Ready {
        let done = self.try_freeze_for(playback_rate, |_| {});
        self.catalog = done.catalog;
        let folder = self.folder();
        let frozen = done.result.unwrap_or_else(|error| panic!("{error}"));
        frozen.ready(&self.document, Some(&folder)).unwrap()
    }

    /// The stored sound, and how the freeze ended.
    fn freeze(&mut self) -> (Vec<Frame>, FreezeEnd) {
        let ready = self.ready(None);
        let asset = asset(&ready);
        assert_eq!(
            (asset.hash, asset.rate, asset.channels),
            (ready.hash, RATE, 2)
        );
        let audio = load_audio(Some(&self.folder()), &asset).unwrap();
        match &audio.samples {
            Samples::Stereo(frames) => (frames.clone(), ready.end),
            Samples::Mono(_) => panic!("mono"),
        }
    }

    /// The error of a freeze that stores nothing.
    fn error(&self) -> FreezeError {
        let before = self.stored();
        let error = self.try_freeze(|_| {}).result.unwrap_err();
        assert_eq!(self.stored(), before, "{error}");
        error
    }

    /// The same, for the failure of the plugin in `step`.
    fn failure(&self, step: &str) -> String {
        let error = self.error().to_string();
        let file = self.plugins().join("test.clap");
        let start = format!(" in {}: {step}: ", file.display());
        let (plugin, failure) = error.split_once(&start).expect(&error);
        assert!(plugin.starts_with(ID), "{error}");
        failure.to_owned()
    }

    /// The names of the stored files.
    fn stored(&self) -> Vec<PathBuf> {
        let Ok(files) = fs::read_dir(self.folder().path()) else {
            return Vec::new();
        };
        let mut files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
        files.sort_unstable();
        files
    }

    /// Checks that no process is left, and removes the folder.
    fn close(self) {
        self.watched.check_that_all_ended();
        fs::remove_dir_all(&self.path).unwrap();
    }
}

fn asset(ready: &Ready) -> AssetRef {
    match ready.edit.and_then(|edit| edit.reference()) {
        Some(Reference::Asset(asset)) => asset,
        other => panic!("{other:?}"),
    }
}

/// A state that the test plugin loads.
fn state(gain: f64, latency: u32) -> Vec<u8> {
    let layout = 0u32.to_le_bytes();
    [&gain.to_le_bytes()[..], &latency.to_le_bytes(), &layout].concat()
}

fn frame(left: f32) -> Frame {
    [left, left * -0.5]
}

fn is_loud(frame: &Frame) -> bool {
    frame.iter().any(|sample| sample.abs() > QUIET)
}

/// What track 0 plays with this gain, up to the last frame that is not quiet.
/// The plugin adds the notes in the order in which they start, and at one
/// frame in the order of their keys.
fn expected(project: &Project, gain: f64) -> Vec<Frame> {
    let map = project.tempo_map();
    let frame_of = |tick| u64::try_from(map.sample_of(SECOND, tick)).unwrap();
    let mut notes: Vec<_> = project
        .clips()
        .iter()
        .filter(|clip| clip.track == 0)
        .flat_map(|clip| project.notes(clip.id).map(move |note| (clip.start, note)))
        .map(|(start, note)| {
            let start = start + note.start;
            let frames = frame_of(start)..frame_of(start + note.length);
            (frames, note.pitch, f64::from(note.velocity) / 127.0)
        })
        .collect();
    notes.sort_by_key(|(frames, key, _)| (frames.start, *key));
    let end = notes.iter().map(|(frames, ..)| frames.end).max();
    let mut sound: Vec<_> = (0..end.unwrap_or(0))
        .map(|at| {
            let mut left = 0.0;
            for (frames, key, velocity) in &notes {
                if frames.contains(&at) {
                    left += sample(at - frames.start, RATE, *key, *velocity, gain);
                }
            }
            frame(left)
        })
        .collect();
    let kept = sound.iter().rposition(is_loud).map_or(1, |last| last + 1);
    sound.resize(kept, [0.0; 2]);
    sound
}

/// Compares every frame, and does not print all of them.
fn check(sound: &[Frame], expected: &[Frame]) {
    let differs = sound.iter().zip(expected).position(|(a, b)| a != b);
    if let Some(at) = differs {
        panic!("frame {at} is {:?} and not {:?}", sound[at], expected[at]);
    }
    assert_eq!(sound.len(), expected.len());
}

/// A song of this test: what is set, the blocks and the notes.
#[derive(Clone, Debug)]
struct Song {
    block: usize,
    state: Option<(f64, u32)>,
    gain: Option<f64>,
    latency: Option<u32>,
    lines: Vec<String>,
}

fn a_song() -> impl Strategy<Value = Song> {
    let gain = || select(vec![0.0, 0.1, 0.25, 1.0]);
    let latency = || select(vec![0, 1, 511, 512, 700, MAX_LATENCY]);
    let tempo = (0..8u64, select(vec![20_000, 333_333, 500_000, 700_001]))
        .prop_map(|(step, tempo)| format!("set-tempo {} {tempo}", step * 333));
    let note =
        (0..12u64, 1..700u64, 55..60u8, 1..=127u8).prop_map(|(step, length, key, velocity)| {
            format!("add-note 0 {} {length} {key} {velocity}", step * 240)
        });
    (
        select(vec![1usize, 100, 512, 8192]),
        prop::option::of((gain(), latency())),
        prop::option::of(gain()),
        prop::option::of(latency()),
        prop::collection::vec(tempo, 0..4),
        prop::collection::vec(note, 0..12),
    )
        .prop_map(|(block, state, gain, latency, tempo, notes)| Song {
            block,
            state,
            gain,
            latency,
            lines: [tempo, notes].concat(),
        })
}

#[test]
fn every_frame_is_that_of_the_notes_and_the_mixer_changes_none() {
    let studio = std::cell::RefCell::new(Studio::new("every-frame", ID, &[]));
    let start = studio.borrow().document.clone();
    let run = |song: Song| {
        let mut studio = studio.borrow_mut();
        studio.document = start.clone();
        // Other tests have the usual end. Every song ends within 3 seconds, so
        // this one is enough to have all of its frames. Blocks of one frame
        // are slow, so they have a shorter one.
        let millis =
            |short, long| Duration::from_millis(if song.block == 1 { short } else { long });
        studio.limits = FreezeLimits {
            block: song.block,
            quiet: millis(20, 200),
            tail: millis(100, 1000),
            total: Duration::from_secs(4),
            ..FreezeLimits::default()
        };
        for line in &song.lines {
            // A note that overlaps another one is refused.
            let _ = studio.document.edit(line.parse().unwrap());
        }
        if let Some((gain, latency)) = song.state {
            studio.set_state(state(gain, latency));
        }
        if let Some(gain) = song.gain {
            studio.set(&[(GAIN, gain)]);
        }
        if let Some(latency) = song.latency {
            studio.set(&[(LATENCY, latency.into())]);
        }
        let gain = song.gain.or(song.state.map(|(gain, _)| gain));
        let expected = expected(studio.project(), gain.unwrap_or(DEFAULT_GAIN));
        let (sound, end) = studio.freeze();
        check(&sound, &expected);
        assert_eq!(end, FreezeEnd::Quiet);

        studio.edit(&[
            "add-track",
            "add-clip 1 0 9600000",
            "solo-track 1",
            "mute-track 0",
            "set-track-volume 0 7",
            "set-track-pan 0 9",
            "set-master-volume 0",
        ]);
        let (sound, _) = studio.freeze();
        check(&sound, &expected);
        Ok(())
    };
    // Each try to make a failure smaller starts two hosts.
    let config = Config {
        cases: 32,
        max_shrink_iters: 32,
        ..Config::default()
    };
    TestRunner::new(config).run(&a_song(), run).unwrap();
    studio.into_inner().close();
}

/// The exact blocks in which the plugin hears the song. Each one starts with
/// what the host said about it.
#[test]
fn the_plugin_hears_the_song_in_each_block() {
    let changes = ["set-tempo 480 400000", "set-tempo 960 1000000"];
    let mut studio = Studio::new("song", ID, &changes);
    studio.set(&[(SONG, 1.0)]);
    studio.limits.tail = Duration::from_secs(2);
    let (sound, end) = studio.freeze();
    // What it plays is never quiet.
    assert_eq!((sound.len(), end), (2 * 48_000, FreezeEnd::Cut));
    // A change is at frame 12,000 and one at 12,000 + 9,600.
    let mut starts = Vec::new();
    for (start, end) in [(0, 12_000), (12_000, 21_600), (21_600, 96_000)] {
        starts.extend((start..end).step_by(512));
    }
    let shortest = WORDS * size_of::<u64>();
    let ends = starts.iter().skip(1).copied().chain([96_000]);
    for (start, end) in starts.iter().copied().zip(ends) {
        if end - start < shortest {
            continue;
        }
        let (first, beat, quarter) = match start {
            0..12_000 => (0, 0.0, 0.5),
            12_000..21_600 => (12_000, 0.5, 0.4),
            _ => (21_600, 1.0, 1.0),
        };
        let seconds = start as f64 / 48_000.0;
        let beats = beat + (start - first) as f64 / 48_000.0 / quarter;
        let words = heard(sound[start..].iter().map(|[left, _]| *left));
        let position = |word: u64| word as f64 / 2f64.powi(31);
        assert_eq!(words[0], 1, "there is no song at {start}");
        assert!(
            (position(words[3]) - beats).abs() < 1e-8,
            "beats at {start}"
        );
        assert!(
            (position(words[4]) - seconds).abs() < 1e-8,
            "seconds at {start}"
        );
        assert_eq!(f64::from_bits(words[5]), 60.0 / quarter, "tempo at {start}");
    }
    studio.close();
}

#[test]
fn a_mono_plugin_plays_on_both_sides() {
    let mut studio = Studio::new("mono", MONO_MAIN, &["add-note 0 0 480 60 100"]);
    let left = expected(studio.project(), DEFAULT_GAIN);
    let both: Vec<_> = left.into_iter().map(|[left, _]| [left; 2]).collect();
    check(&studio.freeze().0, &both);
    studio.close();
}

#[test]
fn the_state_comes_first_and_no_state_is_not_an_empty_one() {
    let mut studio = Studio::new("state", ID, &["add-note 0 100 480 60 100"]);
    let check_gain = |studio: &mut Studio, gain| {
        let expected = expected(studio.project(), gain);
        check(&studio.freeze().0, &expected);
    };
    check_gain(&mut studio, DEFAULT_GAIN);
    studio.set(&[(GAIN, 0.75)]);
    check_gain(&mut studio, 0.75);
    studio.set_state(state(0.125, 64));
    check_gain(&mut studio, 0.125);
    studio.set(&[(GAIN, 0.25)]);
    check_gain(&mut studio, 0.25);

    // The largest state there is. The plugin ignores the bytes after its own.
    let mut largest = state(0.5, 0);
    largest.resize(MAX_STATE_BYTES, 7);
    studio.set_state(largest);
    check_gain(&mut studio, 0.5);

    let not_loaded = "the plugin could not load the state";
    let empty = studio.set_state(Vec::new());
    assert_eq!(studio.failure("cannot load its state"), not_loaded);
    let damaged = studio.folder().state_file(empty.id());
    fs::write(&damaged, "damaged").unwrap();
    let error = studio.error();
    assert!(matches!(error, FreezeError::Folder(_)), "{error:?}");
    studio.close();
}

/// Each value must fit, and those of a plugin without a state are refused and
/// not left out.
#[test]
fn values_that_the_plugin_cannot_get_fail_the_freeze() {
    for (name, id, values, expected) in [
        (
            "unknown",
            ID,
            &[(GAIN, 0.5), (999, 0.5)][..],
            "the plugin has no parameter 999",
        ),
        (
            "range",
            ID,
            &[(GAIN, 1.5)],
            "parameter 1 cannot be 1.5: it is from 0 to 1",
        ),
        (
            "no-state",
            NO_STATE,
            &[(GAIN, 0.25)],
            "the plugin cannot save its state, so CLAP does not let a host restore its parameters",
        ),
    ] {
        let mut studio = Studio::new(name, id, &["add-note 0 0 480 60 100"]);
        studio.set(values);
        assert_eq!(studio.failure("cannot set its parameters"), expected);
        // Without the values it plays as it is.
        studio.edit(&[&format!("set-plugin 0 clap {id}")]);
        let expected = expected_default(&studio);
        check(&studio.freeze().0, &expected);
        studio.close();
    }
}

fn expected_default(studio: &Studio) -> Vec<Frame> {
    expected(studio.project(), DEFAULT_GAIN)
}

/// The sound is as long as the limits say, at every edge of them.
#[test]
fn a_freeze_ends_when_the_plugin_is_quiet_or_at_a_limit() {
    let mut studio = Studio::new("ends", ID, &[]);
    let nothing = vec![[0.0; 2]];
    assert_eq!(studio.freeze(), (nothing.clone(), FreezeEnd::Quiet));

    // It plays without a note, with a latency, and not right from the start.
    // Frames of silence before the sound stay.
    studio.set(&[(LATENCY, 100.0), (DRONE_START, 3000.0), (DRONE_END, 5000.0)]);
    let mut drone = vec![[0.0; 2]; 3000];
    drone.resize(5000, frame(DRONE));
    let (sound, end) = studio.freeze();
    check(&sound, &drone);
    assert_eq!(end, FreezeEnd::Quiet);

    // It plays on after the note, up to 30 seconds, and is cut there.
    let mut longest = vec![frame(DRONE); 30 * SECOND as usize];
    studio.set(&[(DRONE_START, 0.0), (DRONE_END, f64::from(u32::MAX))]);
    let (sound, end) = studio.freeze();
    check(&sound, &longest);
    assert_eq!(end, FreezeEnd::Cut);
    // A clip and a note of another track change nothing.
    studio.edit(&[
        "add-track",
        "add-clip 1 0 960000",
        "add-note 1 900000 1 60 1",
    ]);
    assert_eq!(studio.freeze().0.len(), longest.len());
    studio.limits.tail = Duration::from_secs(3);
    longest.truncate(3 * SECOND as usize);
    check(&studio.freeze().0, &longest);

    // Sound that comes back after five quiet seconds is too late.
    let seconds = |frames: u64| f64::from(u32::try_from(frames).unwrap());
    studio.limits = FreezeLimits::default();
    for (start, kept) in [(5 * SECOND - 1, 5 * SECOND), (5 * SECOND, 1)] {
        studio.set(&[
            (DRONE_START, seconds(start)),
            (DRONE_END, seconds(start + 1)),
        ]);
        let (sound, end) = studio.freeze();
        assert_eq!((sound.len() as u64, end), (kept, FreezeEnd::Quiet));
    }
    studio.close();
}

/// A limit on the whole length cuts only the tail, never a note.
#[test]
fn the_last_note_can_end_at_the_longest_length() {
    // A beat is half a second.
    let mut studio = Studio::new("longest", ID, &["add-note 0 0 1920 60 127"]);
    studio.limits.total = Duration::from_secs(1);
    let (sound, end) = studio.freeze();
    check(&sound, &expected_default(&studio));
    assert_eq!((sound.len(), end), (48_000, FreezeEnd::Cut));
    studio.edit(&["remove-note 0 0 60", "add-note 0 0 1921 60 127"]);
    let error = studio.error();
    assert!(matches!(error, FreezeError::TooLong(_)), "{error:?}");
    studio.close();
}

/// The latency is known before the first block, in which the fault is.
#[test]
fn a_latency_over_the_limit_fails_before_the_first_block() {
    let mut studio = Studio::new("latency", ID, &["add-note 0 0 480 60 100"]);
    studio.limits.latency = Duration::from_millis(10);
    studio.set(&[(LATENCY, 480.0)]);
    check(&studio.freeze().0, &expected_default(&studio));
    studio.set(&[(LATENCY, 481.0), (FAULT, FAULT_CRASH)]);
    assert_eq!(
        studio.failure("cannot prepare it"),
        "its latency is 0.010 s, and at most 0.01 s are supported"
    );
    studio.close();
}

/// Also where nothing can be heard of it: in the frames that are dropped and
/// after the last sound.
#[test]
fn a_sample_that_is_not_finite_fails_the_freeze_wherever_it_is() {
    let mut studio = Studio::new("finite", ID, &["add-note 0 0 4800 60 100"]);
    studio.set(&[(LATENCY, 2000.0), (FAULT, FAULT_NOT_FINITE)]);
    for (at, block) in [(0, 0), (1000, 512), (60_000, 59_904), (200_000, 199_680)] {
        studio.set(&[(FAULT_FRAME, at.into())]);
        let step = format!("cannot render it from frame {block} on");
        assert_eq!(
            studio.failure(&step),
            "the plugin gave a sample that is not finite"
        );
    }
    studio.close();
}

/// Each of these fails while the plugin renders, after some of the sound.
#[test]
fn a_plugin_that_stops_in_the_middle_leaves_nothing() {
    let step = "cannot render it from frame 10240 on";
    for (name, values, expected) in [
        (
            "crash",
            &[(FAULT, FAULT_CRASH)][..],
            "the plugin host ended: signal: 6",
        ),
        (
            "failed",
            &[(FAULT, FAULT_FAILED)],
            "the plugin could not process a block",
        ),
    ] {
        let mut studio = Studio::new(name, ID, &["add-note 0 0 4800 60 100"]);
        studio.set(&[(FAULT_FRAME, 10_500.0)]);
        studio.set(values);
        let failure = studio.failure(step);
        assert!(failure.starts_with(expected), "{failure}");
        studio.close();
    }
}

#[test]
fn a_plugin_that_changes_its_ports_fails_the_freeze() {
    let mut studio = Studio::new("ports", ID, &["add-note 0 0 4800 60 100"]);
    // Before the first block, the host activates it again.
    studio.edit(&["set-plugin 0 clap pathos.test-plugin.becomes-inputs-later"]);
    check(&studio.freeze().0, &expected_default(&studio));
    studio.edit(&[&format!("set-plugin 0 clap {ID}")]);
    studio.set(&[(FAULT, FAULT_PORTS), (FAULT_FRAME, 10_500.0)]);
    let error = studio.error().to_string();
    assert!(error.contains(": cannot render it from frame "), "{error}");
    studio.edit(&[&format!("set-plugin 0 clap {REAL_TIME_ONLY}")]);
    assert_eq!(
        studio.failure("cannot prepare it"),
        "the plugin works only in real time, so it cannot be frozen"
    );
    studio.close();
}

#[test]
fn a_crash_while_the_state_is_loaded_is_reported() {
    let mut studio = Studio::new("state-crash", ID, &[]);
    studio.set_state(STATE_CRASHES.to_vec());
    let failure = studio.failure("cannot load its state");
    assert!(
        failure.starts_with("the plugin host ended: signal: 6"),
        "{failure}"
    );
    studio.close();
}

/// Wherever the plugin hangs, it first starts a process of its own. Then the
/// freeze is cancelled, and nothing of it is left.
#[test]
fn a_cancel_ends_the_freeze_wherever_the_plugin_hangs() {
    let hangs = |name: &str, id: &str, prepare: &dyn Fn(&mut Studio)| {
        let mut studio = Studio::new(&format!("hang-{name}"), id, &["add-note 0 0 4800 60 100"]);
        prepare(&mut studio);
        let error = studio.error();
        assert!(matches!(error, FreezeError::Cancelled), "{name}: {error:?}");
        studio.close();
    };
    hangs("load", HANGS_ON_LOAD, &|_| {});
    hangs("state", ID, &|studio| {
        studio.set_state(STATE_HANGS.to_vec());
    });
    hangs("flush", ID, &|studio| studio.set(&[(HANG, HANG_IN_FLUSH)]));
    hangs("activation", ID, &|studio| {
        studio.set(&[(HANG, HANG_IN_ACTIVATION)]);
    });
    hangs("first-block", ID, &|studio| {
        studio.set(&[(FAULT, FAULT_HANG)]);
    });
    hangs("later-block", ID, &|studio| {
        studio.set(&[(FAULT, FAULT_HANG), (FAULT_FRAME, 100_000.0)]);
    });
}

/// A plugin that hangs without a cancel is ended at the limit of its step,
/// which this test waits for.
#[test]
fn a_limit_ends_the_freeze_of_a_plugin_that_hangs() {
    for (name, parameter, step, expected) in [
        (
            "activation",
            (HANG, HANG_IN_ACTIVATION),
            "cannot prepare it",
            "the plugin host did not answer in time",
        ),
        (
            "block",
            (FAULT, FAULT_HANG),
            "cannot render it from frame 0 on",
            "the plugin did not finish in time",
        ),
    ] {
        let mut studio = Studio::new(&format!("limit-{name}"), ID, &[]);
        // Nothing cancels this freeze.
        studio.cancel = Cancel::new().unwrap();
        studio.set(&[parameter]);
        // The scan has a limit of its own.
        studio.catalog = studio.try_freeze_of_another_plugin();
        let limit = Duration::from_secs(3);
        (studio.limits.request, studio.limits.render_block) = (limit, limit);
        assert_eq!(studio.failure(step), expected, "{name}");
        studio.close();
    }
}

impl Studio {
    /// A catalog, from a freeze that fails once it has one.
    fn try_freeze_of_another_plugin(&self) -> Option<Arc<Catalog>> {
        let mut document = Document::default();
        for line in ["add-track", "set-plugin 0 clap missing"] {
            document.edit(line.parse().unwrap()).unwrap();
        }
        let request = FreezeRequest::new(&document, 0, Some(self.folder()), None).unwrap();
        let search = PluginSearch {
            program: self
                .watched
                .program(env!("CARGO_BIN_EXE_pathos-plugin-host")),
            system: System::CURRENT,
            folders: vec![self.plugins()],
        };
        let done = freeze(request, &search, None, &self.limits, &self.cancel, |_| {});
        assert!(matches!(done.result, Err(FreezeError::NotFound { .. })));
        done.catalog
    }
}

/// The plugin never hangs here, and while it renders, blocks are ready all
/// the time. Only a step on the disk that has started still ends.
#[test]
fn a_cancel_is_noticed_at_each_step_also_of_a_fast_plugin() {
    use FreezeProgress::{Checking, Loading, Rendering, Saving, Scanning};
    for (name, step, stored) in [
        ("scan", Scanning, 0),
        ("loading", Loading, 0),
        ("first-block", Rendering(0), 0),
        ("middle", Rendering(3), 0),
        ("saving", Saving, 0),
        ("checking", Checking, 1),
    ] {
        let studio = Studio::new(&format!("step-{name}"), ID, &["add-note 0 0 480 60 100"]);
        let mut steps = Vec::new();
        let done = studio.try_freeze(|now| {
            steps.push(now);
            if now == step {
                studio.cancel.cancel();
            }
        });
        let error = done.result.unwrap_err();
        assert!(matches!(error, FreezeError::Cancelled), "{name}: {error:?}");
        assert_eq!(steps.last(), Some(&step), "{name}: {steps:?}");
        assert_eq!(studio.stored().len(), stored, "{name}");
        studio.close();
    }
}

#[test]
fn the_progress_is_one_step_after_another_and_each_percent_once() {
    use FreezeProgress::{Checking, Loading, Rendering, Saving, Scanning};
    let mut studio = Studio::new("progress", ID, &["add-note 0 0 480 60 100"]);
    studio.limits.tail = Duration::from_secs(2);
    let mut steps = Vec::new();
    let done = studio.try_freeze(|step| steps.push(step));
    assert!(done.result.is_ok());
    let percent = (0..100).map(Rendering);
    let expected = [Scanning, Loading].into_iter().chain(percent);
    assert!(steps.iter().copied().eq(expected.chain([Saving, Checking])));

    // The catalog from before is enough, and a quiet plugin ends early.
    studio.limits = FreezeLimits::default();
    studio.catalog = done.catalog;
    let mut steps = Vec::new();
    let done = studio.try_freeze(|step| steps.push(step));
    assert!(done.result.is_ok());
    assert_eq!(steps[..2], [Loading, Rendering(0)]);
    assert!(steps.len() < 25, "{steps:?}");
    assert_eq!(steps[steps.len() - 2..], [Saving, Checking]);
    studio.close();
}

impl Studio {
    fn jobs(&self) -> Jobs {
        Jobs::new(Ok(PluginSearch {
            program: self
                .watched
                .program(env!("CARGO_BIN_EXE_pathos-plugin-host")),
            system: System::CURRENT,
            folders: vec![self.plugins()],
        }))
    }

    /// Starts a freeze as the window does.
    fn start(&self, jobs: &mut Jobs) -> mpsc::Receiver<JobNews> {
        let job = jobs.freeze(&self.document, 0, Some(self.folder()), None);
        let (sender, news) = mpsc::channel();
        let say = move |it| {
            let _ = sender.send(it);
        };
        job.unwrap().start(say).unwrap();
        news
    }

    /// Takes everything that the job says, and gives what comes of its end.
    fn hear(&self, jobs: &mut Jobs, news: &mpsc::Receiver<JobNews>) -> Vec<Outcome> {
        let folder = self.folder();
        let outcomes = news
            .iter()
            .map(|it| jobs.hear(it, &self.document, Some(&folder)));
        outcomes
            .filter(|outcome| !matches!(outcome, Outcome::Nothing))
            .collect()
    }
}

/// The edits of a user while the plugin renders do not stop it. The result is
/// stored, and whether it fits is found at the end.
#[test]
fn a_job_gives_an_edit_only_if_the_track_still_plays_the_same() {
    let mut studio = Studio::new("jobs", ID, &["add-note 0 0 480 60 100"]);
    let mut jobs = studio.jobs();
    let news = studio.start(&mut jobs);
    studio.edit(&["remove-note 0 0 60", "add-note 0 0 480 60 99"]);
    let outcomes = studio.hear(&mut jobs, &news);
    let [
        Outcome::Frozen {
            track: 0,
            result: Err(NotFrozen::Stale(stale)),
        },
    ] = &outcomes[..]
    else {
        panic!("{outcomes:?}");
    };
    assert_eq!(*stale, StaleFreeze::TrackChanged);
    assert_eq!(
        studio.stored().len(),
        1,
        "it is stored, but nothing names it"
    );

    let news = studio.start(&mut jobs);
    studio.edit(&[
        "remove-note 0 0 60",
        "add-note 0 0 480 60 99",
        "mute-track 0",
    ]);
    let outcomes = studio.hear(&mut jobs, &news);
    let [
        Outcome::Frozen {
            track: 0,
            result: Ok(ready),
        },
    ] = &outcomes[..]
    else {
        panic!("{outcomes:?}");
    };
    studio.document.edit(ready.edit.unwrap()).unwrap();
    let freeze = studio.project().plugin(0).unwrap().freeze.unwrap();
    let audio = load_audio(Some(&studio.folder()), &freeze).unwrap();
    let Samples::Stereo(sound) = &audio.samples else {
        panic!("mono");
    };
    check(sound, &expected_default(&studio));
    assert_eq!(jobs.running(), None);
    studio.close();
}

/// The window drops its jobs when it closes. A hang of the plugin does not
/// keep its processes, and nothing but the drop cancels here.
#[test]
fn no_process_outlives_the_jobs_of_the_window() {
    let (hung, hangs) = mpsc::channel();
    let mut studio = Studio::with("jobs-drop", ID, &[], move || {
        let _ = hung.send(());
    });
    studio.set(&[(HANG, HANG_IN_ACTIVATION)]);
    let mut jobs = studio.jobs();
    let news = studio.start(&mut jobs);
    hangs.recv_timeout(Duration::from_secs(15)).unwrap();
    drop(jobs);
    studio.watched.check_that_all_ended();
    let said = news.iter().count();
    assert!(said > 0, "the thread has ended with a result");
    fs::remove_dir_all(&studio.path).unwrap();
}

/// A plugin that crashes is not replaced by another copy of it. A file that
/// is gone is searched for again.
#[test]
fn the_first_copy_is_used_until_its_file_is_gone() {
    let mut studio = Studio::new("copies", ID, &["add-note 0 0 480 60 100"]);
    let first = studio.plugins().join("test.clap");
    let second = studio.plugins().join("zzz.clap");
    fs::copy(&first, &second).unwrap();
    studio.freeze();
    assert_eq!(studio.catalog.as_ref().unwrap().problems, []);
    fs::write(&first, "not a plugin any more").unwrap();
    let failure = studio.failure("cannot load it");
    assert!(failure.contains("is not a CLAP plugin"), "{failure}");
    fs::remove_file(&first).unwrap();
    let before = studio.catalog.clone();
    check(&studio.freeze().0, &expected_default(&studio));
    let found = studio.catalog.as_ref().unwrap();
    assert_ne!(Some(found), before.as_ref());
    assert!(found.plugins.iter().all(|plugin| plugin.file == second));
    studio.close();
}

/// The stored asset is read again and checked before there is a result, so
/// damage between the two is found.
#[test]
fn an_asset_that_is_damaged_after_it_was_stored_gives_no_result() {
    let mut studio = Studio::new("damaged", ID, &["add-note 0 0 480 60 100"]);
    let done = studio.try_freeze(|step| {
        if step == FreezeProgress::Checking {
            let [stored] = &studio.stored()[..] else {
                panic!("one asset is stored");
            };
            let mut bytes = fs::read(stored).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            fs::write(stored, bytes).unwrap();
        }
    });
    let error = done.result.unwrap_err();
    assert!(matches!(error, FreezeError::Folder(_)), "{error:?}");

    // The next freeze stores it again.
    check(&studio.freeze().0, &expected_default(&studio));
    studio.close();
}

#[test]
fn a_folder_that_cannot_be_written_gives_no_result() {
    let mut studio = Studio::new("folder", ID, &["add-note 0 0 480 60 100"]);
    let folder = studio.folder();
    fs::write(folder.path(), "a file in its place").unwrap();
    let error = studio.error().to_string();
    let expected = format!("cannot store the sound in {}: ", folder.path().display());
    assert!(error.starts_with(&expected), "{error}");
    fs::remove_file(folder.path()).unwrap();
    check(&studio.freeze().0, &expected_default(&studio));
    studio.close();
}

/// The audio for playback is exactly what a score makes of the stored one.
#[test]
fn the_audio_for_playback_has_the_rate_of_the_request() {
    let mut studio = Studio::new("playback", ID, &["add-note 0 0 480 60 100"]);
    // Each conversion is slow without optimization, so the sound is short,
    // also if a mistake makes it longer.
    studio.limits.quiet = Duration::from_millis(20);
    studio.limits.tail = Duration::from_millis(100);
    let mut hashes = Vec::new();
    for rate in [44_100, 48_000, 96_000].map(NonZeroU32::new) {
        let ready = studio.ready(rate);
        let asset = asset(&ready);
        let stored = load_audio(Some(&studio.folder()), &asset).unwrap();
        let expected = at_rate(&asset, stored, rate.unwrap()).unwrap();
        assert_eq!(ready.playback, Some(expected));
        hashes.push(ready.hash);
    }
    let ready = studio.ready(None);
    assert!(ready.playback.is_none());
    hashes.push(ready.hash);
    hashes.dedup();
    assert_eq!(hashes.len(), 1, "what is stored depends on the rate");

    let far = NonZeroU32::new(1000);
    let error = studio.try_freeze_for(far, |_| {}).result.unwrap_err();
    assert!(matches!(error, FreezeError::Audio(_)), "{error:?}");
    studio.close();
}
