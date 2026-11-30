//! The comparison with REAPER (ADR 7, ADR 33). Each scenario is rendered by
//! pathos and by REAPER, and must agree in the position and the mix layers.
//!
//! The tests run REAPER and are ignored by default. Run them in the dev shell
//! `.#reaper` with `cargo test -p pathos-reaper -- --ignored`. `PATHOS_REAPER`
//! is the command that runs REAPER, split at spaces; it defaults to `reaper`.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use pathos_assets::AssetFolder;
use pathos_core::{AssetRef, Command, Document, Edit, Event, Project};
use pathos_folder::load_assets;
use pathos_reaper::{IMPULSES, INSTRUMENT, Layer, RENDER_DIRECTORY, RENDER_NAME};
use pathos_render::Frame;
use proptest::prelude::*;

mod assets;

const RATES: [u32; 2] = [44_100, 48_000];

/// The largest difference of a sample in the mix layer: -80 dBFS.
const MIX_TOLERANCE: f32 = 1e-4;

/// The name of the pathos project beside the REAPER one, whose folder has the
/// assets.
const PROJECT: &str = "project.pathos";

/// Stores every asset of the scenarios beside a project in `directory`.
fn store_assets(directory: &Path) -> AssetFolder {
    let folder = AssetFolder::beside(&directory.join(PROJECT)).unwrap();
    for asset in assets::assets() {
        folder.store(&asset).unwrap();
    }
    folder
}

/// The assets that the frozen tracks of `project` play.
fn frozen(project: &Project) -> Vec<AssetRef> {
    (0..project.track_count())
        .filter_map(|track| project.plugin(track)?.freeze)
        .collect()
}

/// The path of the WAV file of `asset` from the REAPER project.
fn asset_file(asset: &AssetRef) -> String {
    format!("{PROJECT}.assets/{}.wav", asset.hash)
}

/// A directory of its own for each render, removed when the render is read.
fn scratch_directory() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let directory = std::env::temp_dir().join(format!(
        "pathos-reaper-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(directory.join("resources/Effects")).unwrap();
    directory
}

/// Held while REAPER runs. Two REAPERs rendering at once sometimes left a WAV
/// file cut short, and the license allows one computer at a time (ADR 34).
static REAPER: Mutex<()> = Mutex::new(());

/// The first `frames` frames of `project` at `rate`, rendered by REAPER.
#[expect(
    clippy::disallowed_methods,
    reason = "a test reads the command that runs REAPER from the environment"
)]
fn render_with_reaper(project: &Project, rate: u32, frames: u64, layer: Layer) -> Vec<Frame> {
    let directory = scratch_directory();
    // REAPER keeps its settings and finds the instruments in this resource
    // directory, so a render does not touch the user's own.
    let resources = directory.join("resources");
    for name in [INSTRUMENT, IMPULSES] {
        std::fs::write(
            resources.join("Effects").join(name),
            pathos_reaper::instrument(name),
        )
        .unwrap();
    }
    if !frozen(project).is_empty() {
        store_assets(&directory);
    }
    let rpp = directory.join("project.rpp");
    let rate = NonZeroU32::new(rate).unwrap();
    let converted = pathos_reaper::convert(project, rate, frames, layer, asset_file);
    std::fs::write(&rpp, converted).unwrap();

    let command = std::env::var("PATHOS_REAPER").unwrap_or_else(|_| "reaper".into());
    let mut words = command.split_whitespace();
    // A test that failed while holding the lock leaves nothing to clean up.
    let running = REAPER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let output = Process::new(words.next().expect("a command for REAPER"))
        .args(words)
        .arg("-cfgfile")
        .arg(resources.join("reaper.ini"))
        .args(["-newinst", "-nosplash", "-ignoreerrors", "-renderproject"])
        .arg(&rpp)
        .current_dir(&directory)
        .output()
        .unwrap_or_else(|error| panic!("cannot run {command:?}: {error}"));
    drop(running);
    assert!(
        output.status.success(),
        "REAPER failed with {}:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let wav = directory
        .join(RENDER_DIRECTORY)
        .join(format!("{RENDER_NAME}.wav"));
    let frames = read_wav(&wav).unwrap_or_else(|| {
        panic!(
            "REAPER rendered no {}:\n{}",
            wav.display(),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    std::fs::remove_dir_all(&directory).unwrap();
    frames
}

fn read_wav(path: &Path) -> Option<Vec<Frame>> {
    let mut reader = hound::WavReader::open(path).ok()?;
    let samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
    Some(samples.as_chunks::<2>().0.to_vec())
}

/// The frames of a project, rendered by pathos.
fn render_with_pathos(project: &Project, rate: u32, frames: u64) -> Vec<Frame> {
    let directory = scratch_directory();
    if !frozen(project).is_empty() {
        store_assets(&directory);
    }
    let assets = load_assets(&directory.join(PROJECT), project).unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
    let rate = NonZeroU32::new(rate).unwrap();
    pathos_render::render(project, rate, frames as usize, &assets)
        .unwrap()
        .frames
}

/// Whole seconds that hold every event of the project and every frame of its
/// frozen audio at `rate`, plus one.
fn frames(project: &Project, rate: u32) -> u64 {
    let audio = frozen(project)
        .iter()
        .map(|asset| u64::from(asset.frames) * u64::from(rate) / u64::from(asset.rate))
        .max()
        .unwrap_or(0);
    let last = project
        .schedule(rate.into())
        .last()
        .map_or(0, |event| match *event {
            Event::On { sample, .. } | Event::Off { sample, .. } => sample,
        });
    (audio.max(last as u64) / u64::from(rate) + 1) * u64::from(rate)
}

/// The note-ons on the left channel and the note-offs on the right of each
/// frame, from the project's schedule. A track with a plugin plays none.
fn expected_impulses(project: &Project, rate: u32, frames: u64) -> Vec<Frame> {
    let mut out = vec![[0.0; 2]; frames as usize];
    for event in project.schedule(rate.into()) {
        let (sample, track, channel) = match event {
            Event::On { sample, track, .. } => (sample, track, 0),
            Event::Off { sample, track, .. } => (sample, track, 1),
        };
        if project.plugin(track).is_some() {
            continue;
        }
        out[sample as usize][channel] += 1.0;
    }
    out
}

/// The rates at which `project` is compared: each one, unless it has frozen
/// audio at another rate. REAPER converts that with a resampler of its own,
/// whose samples differ from those of pathos.
fn rates(project: &Project) -> Vec<u32> {
    let frozen = frozen(project);
    RATES
        .into_iter()
        .filter(|&rate| frozen.iter().all(|asset| asset.rate == rate))
        .collect()
}

/// Both layers agree for `project` at every one of its [`rates`].
fn compare(name: &str, project: &Project) {
    let rates = rates(project);
    assert!(!rates.is_empty(), "{name} is compared at no rate");
    for rate in rates {
        let frames = frames(project, rate);

        let expected = expected_impulses(project, rate, frames);
        let actual = render_with_reaper(project, rate, frames, Layer::Position);
        assert_eq!(actual.len(), expected.len(), "{name} at {rate} Hz: frames");
        let misplaced: Vec<_> = (0..expected.len())
            .filter(|&frame| actual[frame] != expected[frame])
            .take(10)
            .map(|frame| (frame, expected[frame], actual[frame]))
            .collect();
        assert!(
            misplaced.is_empty(),
            "{name} at {rate} Hz: events (frame, [ons, offs] expected, actual): {misplaced:?}"
        );

        let expected = render_with_pathos(project, rate, frames);
        let actual = render_with_reaper(project, rate, frames, Layer::Mix);
        assert_eq!(actual.len(), expected.len(), "{name} at {rate} Hz: frames");
        let (frame, difference) = (0..expected.len())
            .map(|frame| {
                let [l, r] = expected[frame];
                let [al, ar] = actual[frame];
                (frame, (l - al).abs().max((r - ar).abs()))
            })
            .fold(
                (0, 0.0),
                |worst, next| if next.1 > worst.1 { next } else { worst },
            );
        assert!(
            difference <= MIX_TOLERANCE,
            "{name} at {rate} Hz: the mix differs by {difference} at frame {frame}: \
             {:?} expected, {:?} rendered",
            expected[frame],
            actual[frame]
        );
    }
}

/// The stored scenarios with their names.
fn scenarios() -> Vec<(String, Document)> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("scenarios");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "pathos")
        })
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "scenarios in {}", directory.display());
    paths
        .iter()
        .map(|path| {
            let file = std::fs::read_to_string(path).unwrap();
            let document =
                Document::load(&file).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let name = path.file_stem().unwrap().to_string_lossy();
            (name.into_owned(), document)
        })
        .collect()
}

#[test]
#[ignore = "runs REAPER; see the module documentation"]
fn scenarios_agree_with_reaper() {
    for (name, document) in scenarios() {
        compare(&name, document.history().present());
    }
}

/// Without REAPER: the generated assets are those that the scenarios name,
/// each scenario is compared at some rate, and at each rate a frozen mono and
/// a frozen stereo track are heard with a volume and a pan of their own, one
/// is muted, one is heard through its solo, and one is both muted and soloed.
/// A track whose plugin is not frozen has notes that would be heard.
#[test]
fn the_scenarios_cover_frozen_tracks() {
    let directory = scratch_directory();
    let folder = store_assets(&directory);
    for rate in RATES {
        let mut found = std::collections::BTreeSet::new();
        for (name, document) in scenarios() {
            let references: Vec<_> = document
                .edits()
                .iter()
                .filter_map(Edit::reference)
                .collect();
            pathos_folder::check(Some(&folder), &references)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let project = document.history().present();
            assert!(!rates(project).is_empty(), "{name} is compared at no rate");
            if !rates(project).contains(&rate) {
                continue;
            }
            let notes = |track| {
                let mut clips = project.clips().iter().filter(|clip| clip.track == track);
                clips.any(|clip| project.notes(clip.id).next().is_some())
            };
            for track in pathos_render::unfrozen_tracks(project) {
                if notes(track) {
                    found.insert("unfrozen");
                }
            }
            for index in 0..project.track_count() {
                let Some(asset) = project.plugin(index).and_then(|plugin| plugin.freeze) else {
                    continue;
                };
                let track = project.track(index).unwrap();
                if project.heard(index) {
                    assert!(track.volume != 1000 && track.volume > 0, "{name}");
                    assert!(track.pan % 100 != 0, "{name}");
                    found.insert(if asset.channels == 1 {
                        "mono"
                    } else {
                        "stereo"
                    });
                }
                found.insert(match (track.muted, track.solo) {
                    (false, false) => "neither",
                    (true, false) => "muted",
                    (false, true) => "soloed",
                    (true, true) => "muted and soloed",
                });
            }
        }
        assert_eq!(
            found.into_iter().collect::<Vec<_>>(),
            [
                "mono",
                "muted",
                "muted and soloed",
                "neither",
                "soloed",
                "stereo",
                "unfrozen"
            ],
            "at {rate} Hz"
        );
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// An action in a generated editing sequence. The targeted removals select an
/// existing note or tempo change from the current project so accepted removals
/// occur often even in small case counts.
#[derive(Clone, Copy, Debug)]
enum Action {
    Edit(Edit),
    RemoveExistingNote(usize),
    RemoveExistingTempo(usize),
}

/// A command for a project of up to three tracks and a few seconds. Some are
/// rejected, such as a note outside its clip, and leave the project as it is.
/// Tempo spans 30 to 960 BPM (within REAPER's 1..=960 BPM range, while keeping
/// generated renders short), and pitch covers the full MIDI range `0..128`.
fn command() -> impl Strategy<Value = Command> {
    let track = 0..3u64;
    let id = 0..6u64;
    let tick = 0..7_680u64;
    let tempo = prop_oneof![
        // Fast: 240..=960 BPM.
        1 => 62_500..250_000u64,
        // Medium: 60..=240 BPM.
        1 => 250_000..1_000_000u64,
        // Slow: 30..=60 BPM.
        1 => 1_000_000..=2_000_000u64,
    ];
    prop_oneof![
        1 => Just(Command::AddTrack),
        2 => (track.clone(), tick.clone(), 1..3_840u64)
            .prop_map(|(track, start, length)| Command::AddClip { track, start, length }),
        8 => (id.clone(), 0..3_840u64, 1..960u64, 0..128u64, 1..128u64).prop_map(
            |(id, start, length, pitch, velocity)| Command::AddNote {
                id,
                start,
                length,
                pitch,
                velocity,
            }
        ),
        1 => (id.clone(), 0..3_840u64, 0..128u64)
            .prop_map(|(id, start, pitch)| Command::RemoveNote { id, start, pitch }),
        1 => (id.clone(), track.clone(), tick.clone())
            .prop_map(|(id, track, start)| Command::MoveClip { id, track, start }),
        1 => (id.clone(), tick.clone()).prop_map(|(id, tick)| Command::SplitClip { id, tick }),
        1 => id.prop_map(|id| Command::DeleteClip { id }),
        2 => (tick.clone(), tempo).prop_map(|(tick, us_per_quarter)| {
            Command::SetTempo {
                tick,
                us_per_quarter,
            }
        }),
        1 => tick.prop_map(|tick| Command::RemoveTempo { tick }),
        1 => (track.clone(), 0..=2_000u64)
            .prop_map(|(track, volume)| Command::SetTrackVolume { track, volume }),
        1 => (track.clone(), 0..=200u64).prop_map(|(track, pan)| Command::SetTrackPan { track, pan }),
        1 => (track.clone(), any::<bool>())
            .prop_map(|(track, muted)| Command::SetTrackMute { track, muted }),
        1 => (track, any::<bool>()).prop_map(|(track, solo)| Command::SetTrackSolo { track, solo }),
        1 => (0..=2_000u64).prop_map(|volume| Command::SetMasterVolume { volume }),
    ]
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        20 => command().prop_map(|command| Action::Edit(Edit::Apply(command))),
        2 => any::<usize>().prop_map(Action::RemoveExistingNote),
        2 => any::<usize>().prop_map(Action::RemoveExistingTempo),
        2 => Just(Action::Edit(Edit::Undo)),
        2 => Just(Action::Edit(Edit::Redo)),
    ]
}

/// A project built from generated edits, starting with a track and a clip.
fn generated_project() -> impl Strategy<Value = Document> {
    prop::collection::vec(action(), 1..40).prop_map(|actions| {
        let mut document = Document::default();
        let start = [
            Command::AddTrack,
            Command::AddClip {
                track: 0,
                start: 0,
                length: 3_840,
            },
        ];
        for command in start {
            let _ = document.edit(Edit::Apply(command));
        }
        for step in actions {
            match step {
                Action::Edit(edit) => {
                    let _ = document.edit(edit);
                }
                Action::RemoveExistingNote(pick) => {
                    let project = document.history().present();
                    let notes: Vec<(u64, u64, u64)> = project
                        .clips()
                        .iter()
                        .flat_map(|clip| {
                            project
                                .notes(clip.id)
                                .map(move |note| (clip.id, note.start, u64::from(note.pitch)))
                        })
                        .collect();
                    if !notes.is_empty() {
                        let (id, start, pitch) = notes[pick % notes.len()];
                        let _ =
                            document.edit(Edit::Apply(Command::RemoveNote { id, start, pitch }));
                    }
                }
                Action::RemoveExistingTempo(pick) => {
                    let ticks: Vec<u64> = document
                        .history()
                        .present()
                        .tempo()
                        .iter()
                        .filter(|change| change.tick > 0)
                        .map(|change| change.tick)
                        .collect();
                    if !ticks.is_empty() {
                        let tick = ticks[pick % ticks.len()];
                        let _ = document.edit(Edit::Apply(Command::RemoveTempo { tick }));
                    }
                }
            }
        }
        document
    })
}

/// The REAPER comparison generator exercises clip/note/tempo removals, undo,
/// redo, the full MIDI pitch range and tempos outside 60..240 BPM, and every
/// generated project converts cleanly without running REAPER.
#[test]
fn generated_projects_cover_edits_pitches_and_tempos() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let strategy = generated_project();

    let mut saw_delete_clip = false;
    let mut saw_remove_note = false;
    let mut saw_remove_tempo = false;
    let mut saw_undo = false;
    let mut saw_redo = false;
    let mut saw_low_pitch = false;
    let mut saw_high_pitch = false;
    let mut saw_fast_tempo = false;
    let mut saw_slow_tempo = false;

    for _ in 0..120 {
        let document = strategy
            .new_tree(&mut runner)
            .expect("generate document")
            .current();
        for edit in document.edits() {
            match *edit {
                Edit::Undo => saw_undo = true,
                Edit::Redo => saw_redo = true,
                Edit::Apply(Command::DeleteClip { .. }) => saw_delete_clip = true,
                Edit::Apply(Command::RemoveNote { .. }) => saw_remove_note = true,
                Edit::Apply(Command::RemoveTempo { .. }) => saw_remove_tempo = true,
                Edit::Apply(Command::AddNote { pitch, .. }) => {
                    if pitch < 36 {
                        saw_low_pitch = true;
                    }
                    if pitch >= 96 {
                        saw_high_pitch = true;
                    }
                }
                Edit::Apply(Command::SetTempo { us_per_quarter, .. }) => {
                    if us_per_quarter < 250_000 {
                        saw_fast_tempo = true;
                    }
                    if us_per_quarter >= 1_000_000 {
                        saw_slow_tempo = true;
                    }
                }
                Edit::Apply(_) => {}
            }
        }

        let project = document.history().present();
        let rate = NonZeroU32::new(RATES[0]).expect("non-zero rate");
        let length = frames(project, rate.get());
        for layer in [Layer::Position, Layer::Mix] {
            let rpp = pathos_reaper::convert(project, rate, length, layer, asset_file);
            assert!(rpp.starts_with("<REAPER_PROJECT "));
            assert!(rpp.trim_end().ends_with('>'));
        }
    }

    assert!(saw_delete_clip, "generator produced DeleteClip");
    assert!(saw_remove_note, "generator produced RemoveNote");
    assert!(saw_remove_tempo, "generator produced RemoveTempo");
    assert!(saw_undo, "generator produced Undo");
    assert!(saw_redo, "generator produced Redo");
    assert!(saw_low_pitch, "generator produced MIDI pitch < 36");
    assert!(saw_high_pitch, "generator produced MIDI pitch >= 96");
    assert!(saw_fast_tempo, "generator produced tempo > 240 BPM");
    assert!(saw_slow_tempo, "generator produced tempo <= 60 BPM");
}

/// Each case runs REAPER four times, so the default number of cases is small;
/// `PROPTEST_CASES` sets it.
#[expect(
    clippy::disallowed_methods,
    reason = "a test reads the number of cases from the environment, as proptest does"
)]
fn config() -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(8);
    ProptestConfig::with_cases(cases)
}

proptest! {
    #![proptest_config(config())]

    #[test]
    #[ignore = "runs REAPER; see the module documentation"]
    fn generated_projects_agree_with_reaper(document in generated_project()) {
        eprintln!("project:\n{}", document.save());
        compare("generated", document.history().present());
    }
}
