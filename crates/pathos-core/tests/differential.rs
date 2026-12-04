//! Differential tests against the Lean model in `spec/`.
//!
//! Each generated trace is applied to this crate and sent to the model's
//! executable. Every reply must be equal, including errors. Build the model
//! first with `lake -d spec build`, or point `PATHOS_MODEL` at the executable.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command as Process, Output, Stdio};

use pathos_core::{
    CENTER_PAN, Command, ContentHash, Document, Edit, EditError, Event, History, LoadError,
    MAX_PAN, MAX_PITCH, MAX_TICK, MAX_US_PER_QUARTER, MAX_VELOCITY, MAX_VOLUME, PluginFormat,
    PluginIdentifier, Project, UNITY_VOLUME, UnrecognizedEdit,
};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;

#[derive(Clone, Copy, Debug)]
enum Request {
    Edit(Edit),
    Micros(u64),
    Schedule(u64),
}

impl Request {
    /// The request in the model's trace format (`spec/Pathos/Trace.lean`).
    fn encode(&self) -> String {
        match *self {
            Request::Micros(tick) => format!("micros {tick}"),
            Request::Schedule(rate) => format!("schedule {rate}"),
            Request::Edit(edit) => edit.to_string(),
        }
    }
}

/// Declares `ERRORS` and `error_name` from one list, so that the exhaustive
/// match in `error_name` also keeps `ERRORS` complete.
macro_rules! errors {
    ($($variant:ident => $name:literal,)*) => {
        /// Every error, so that the generators are required to reach each one.
        const ERRORS: &[EditError] = &[$(EditError::$variant),*];

        fn error_name(error: EditError) -> &'static str {
            match error {
                $(EditError::$variant => $name,)*
            }
        }
    };
}

errors! {
    EmptyClip => "empty-clip",
    UnknownTrack => "unknown-track",
    UnknownClip => "unknown-clip",
    OutOfRange => "out-of-range",
    Overlap => "overlap",
    SplitOutsideClip => "split-outside-clip",
    InvalidTempo => "invalid-tempo",
    InitialTempo => "initial-tempo",
    NoTempoChange => "no-tempo-change",
    EmptyNote => "empty-note",
    InvalidNote => "invalid-note",
    NoteOutsideClip => "note-outside-clip",
    NoteOverlap => "note-overlap",
    UnknownNote => "unknown-note",
    InvalidVolume => "invalid-volume",
    InvalidPan => "invalid-pan",
    NoPlugin => "no-plugin",
    InvalidParameter => "invalid-parameter",
    InvalidAsset => "invalid-asset",
    NothingToUndo => "nothing-to-undo",
    NothingToRedo => "nothing-to-redo",
}

/// Each error explains itself to the user with a non-empty, distinct message,
/// which the model does not specify.
#[test]
fn every_error_has_a_message() {
    let mut seen = BTreeSet::new();
    for &error in ERRORS {
        let message = error.to_string();
        assert!(!message.trim().is_empty(), "{error:?}");
        assert!(
            seen.insert(message.clone()),
            "duplicate error message for {error:?}: {message:?}"
        );
    }
}

/// Declares `REQUEST_KINDS` and `Request::kind` from one list, so that the
/// exhaustive match in `Request::kind` also keeps `REQUEST_KINDS` complete.
macro_rules! request_kinds {
    ($($pattern:pat => $kind:literal,)*) => {
        /// Every kind of request, so that the generators are required to
        /// reach each one.
        const REQUEST_KINDS: &[&str] = &[$($kind),*];

        impl Request {
            /// The first word of the request in the model's trace format.
            fn kind(&self) -> &'static str {
                match self {
                    $($pattern => $kind,)*
                }
            }
        }
    };
}

request_kinds! {
    Request::Edit(Edit::Apply(Command::AddTrack)) => "add-track",
    Request::Edit(Edit::Apply(Command::AddClip { .. })) => "add-clip",
    Request::Edit(Edit::Apply(Command::MoveClip { .. })) => "move-clip",
    Request::Edit(Edit::Apply(Command::SplitClip { .. })) => "split-clip",
    Request::Edit(Edit::Apply(Command::DeleteClip { .. })) => "delete-clip",
    Request::Edit(Edit::Apply(Command::SetTempo { .. })) => "set-tempo",
    Request::Edit(Edit::Apply(Command::RemoveTempo { .. })) => "remove-tempo",
    Request::Edit(Edit::Apply(Command::AddNote { .. })) => "add-note",
    Request::Edit(Edit::Apply(Command::RemoveNote { .. })) => "remove-note",
    Request::Edit(Edit::Apply(Command::SetTrackVolume { .. })) => "set-track-volume",
    Request::Edit(Edit::Apply(Command::SetTrackMute { muted: true, .. })) => "mute-track",
    Request::Edit(Edit::Apply(Command::SetTrackMute { muted: false, .. })) => "unmute-track",
    Request::Edit(Edit::Apply(Command::SetTrackSolo { solo: true, .. })) => "solo-track",
    Request::Edit(Edit::Apply(Command::SetTrackSolo { solo: false, .. })) => "unsolo-track",
    Request::Edit(Edit::Apply(Command::SetTrackPan { .. })) => "set-track-pan",
    Request::Edit(Edit::Apply(Command::SetMasterVolume { .. })) => "set-master-volume",
    Request::Edit(Edit::Apply(Command::SetPlugin { .. })) => "set-plugin",
    Request::Edit(Edit::Apply(Command::RemovePlugin { .. })) => "remove-plugin",
    Request::Edit(Edit::Apply(Command::SetPluginState { .. })) => "set-plugin-state",
    Request::Edit(Edit::Apply(Command::SetPluginParameter { .. })) => "set-plugin-parameter",
    Request::Edit(Edit::Apply(Command::FreezeTrack { .. })) => "freeze-track",
    Request::Edit(Edit::Undo) => "undo",
    Request::Edit(Edit::Redo) => "redo",
    Request::Micros(_) => "micros",
    Request::Schedule(_) => "schedule",
}

/// The plugin of a track with its parameters, then its freeze.
fn render_plugin(project: &Project, track: u64) -> String {
    let Some(plugin) = project.plugin(track) else {
        return String::new();
    };
    let state = plugin
        .state
        .map_or("-".to_owned(), |state| state.to_string());
    let parameters: Vec<String> = project
        .parameters(track)
        .map(|parameter| format!("{}={}", parameter.id, parameter.value))
        .collect();
    let freeze = plugin.freeze.map_or(String::new(), |asset| {
        format!(
            "[{}/{}/{}/{}]",
            asset.hash, asset.frames, asset.rate, asset.channels
        )
    });
    format!(
        "({} {} {state} {}){freeze}",
        plugin.format,
        plugin.identifier,
        parameters.join(",")
    )
}

fn render(history: &History) -> String {
    let project = history.present();
    let tracks: Vec<String> = (0..project.track_count())
        .map(|index| {
            let track = project.track(index).unwrap();
            let muted = if track.muted { "m" } else { "" };
            let solo = if track.solo { "s" } else { "" };
            let plugin = render_plugin(project, index);
            format!("{}:{}{muted}{solo}{plugin}", track.volume, track.pan)
        })
        .collect();
    let tempo: Vec<String> = project
        .tempo()
        .iter()
        .map(|change| format!("{}:{}", change.tick, change.us_per_quarter))
        .collect();
    let clips: Vec<String> = project
        .clips()
        .iter()
        .map(|clip| {
            let notes: Vec<String> = project
                .notes(clip.id)
                .map(|note| {
                    format!(
                        "{}/{}/{}/{}",
                        note.start, note.length, note.pitch, note.velocity
                    )
                })
                .collect();
            format!(
                "{}:{}:{}:{}[{}]",
                clip.id,
                clip.track,
                clip.start,
                clip.length,
                notes.join(";")
            )
        })
        .collect();
    format!(
        "tracks={} master={} next={} tempo={} clips={} undo={} redo={}",
        tracks.join(","),
        project.master_volume(),
        history.next_clip_id(),
        tempo.join(","),
        clips.join(","),
        history.undo_depth(),
        history.redo_depth(),
    )
}

fn render_event(event: &Event) -> String {
    match *event {
        Event::Off {
            sample,
            track,
            pitch,
        } => format!("off:{sample}:{track}:{pitch}"),
        Event::On {
            sample,
            track,
            pitch,
            velocity,
        } => format!("on:{sample}:{track}:{pitch}:{velocity}"),
    }
}

/// The replies of this crate to a trace, starting from an empty project.
fn core_replies(trace: &[Request]) -> Vec<String> {
    let mut history = History::default();
    trace
        .iter()
        .map(|request| match *request {
            Request::Micros(tick) => format!("micros {}", history.present().tick_to_micros(tick)),
            Request::Schedule(rate) => {
                let events: Vec<String> = history
                    .present()
                    .schedule(rate)
                    .iter()
                    .map(render_event)
                    .collect();
                format!("schedule {}", events.join(","))
            }
            Request::Edit(edit) => match history.edit(edit) {
                Ok(()) => format!("ok {}", render(&history)),
                Err(error) => format!("err {}", error_name(error)),
            },
        })
        .collect()
}

#[expect(
    clippy::disallowed_methods,
    reason = "a test reads where the model is from the environment"
)]
fn model_path() -> PathBuf {
    match std::env::var_os("PATHOS_MODEL") {
        Some(path) => path.into(),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/.lake/build/bin/pathos-model"),
    }
}

/// The replies of the Lean model to a trace.
fn model_replies(trace: &[Request]) -> Vec<String> {
    let input: String = trace
        .iter()
        .map(|request| request.encode() + "\n")
        .collect();
    model_replies_to(&input)
}

/// Runs the Lean model on lines in its trace format and returns its raw output.
fn run_model(input: &str) -> Output {
    let path = model_path();
    let mut model = Process::new(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| {
            panic!(
                "cannot run the model at {}: {error}; build it with `lake -d spec build`",
                path.display()
            )
        });
    model
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    model.wait_with_output().unwrap()
}

/// The replies of the Lean model to lines in its trace format.
fn model_replies_to(input: &str) -> Vec<String> {
    let output = run_model(input);
    assert!(
        output.status.success(),
        "the model rejected the trace: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The grid most ticks and lengths fall on, so that clips often touch, share
/// a start or end exactly where a tempo changes.
const GRID: u64 = 240;

/// Mostly small ticks so that clips and tempo changes meet, with the limits
/// of the supported range mixed in.
fn tick() -> impl Strategy<Value = u64> {
    prop_oneof![
        8 => (0u64..16).prop_map(|step| step * GRID),
        4 => 0u64..4000,
        1 => (0u64..4).prop_map(|step| MAX_TICK - step * GRID),
        1 => prop_oneof![Just(MAX_TICK - 1), Just(MAX_TICK + 1), Just(u64::MAX)],
    ]
}

fn length() -> impl Strategy<Value = u64> {
    prop_oneof![
        8 => (1u64..8).prop_map(|step| step * GRID),
        4 => 1u64..2000,
        1 => Just(0),
        1 => prop_oneof![Just(MAX_TICK), Just(u64::MAX)],
    ]
}

fn us_per_quarter() -> impl Strategy<Value = u64> {
    prop_oneof![
        12 => 1u64..2_000_000,
        1 => prop_oneof![
            Just(0),
            Just(MAX_US_PER_QUARTER),
            Just(MAX_US_PER_QUARTER + 1),
            Just(u64::MAX),
        ],
    ]
}

/// A start within a clip, mostly on the grid so that notes meet, end where a
/// clip ends or start where a split falls.
fn note_start() -> impl Strategy<Value = u64> {
    prop_oneof![
        8 => (0u64..3).prop_map(|step| step * GRID),
        2 => 0u64..2000,
        1 => Just(u64::MAX),
    ]
}

fn note_length() -> impl Strategy<Value = u64> {
    prop_oneof![
        8 => (1u64..3).prop_map(|step| step * GRID),
        2 => 1u64..1000,
        2 => prop_oneof![Just(0), Just(u64::MAX)],
    ]
}

/// Mostly a few pitches, so that notes of one pitch overlap and a removal
/// names an existing note.
fn pitch() -> impl Strategy<Value = u64> {
    let max = u64::from(MAX_PITCH);
    prop_oneof![
        12 => 60u64..62,
        1 => 0..=max,
        2 => prop_oneof![Just(max), Just(max + 1), Just(256), Just(u64::MAX)],
    ]
}

fn velocity() -> impl Strategy<Value = u64> {
    let max = u64::from(MAX_VELOCITY);
    prop_oneof![
        12 => 1..=max,
        2 => prop_oneof![Just(0), Just(max), Just(max + 1), Just(256), Just(u64::MAX)],
    ]
}

/// Mostly volumes in range, with the limits of the range.
fn volume() -> impl Strategy<Value = u64> {
    let max = u64::from(MAX_VOLUME);
    prop_oneof![
        6 => 0..=max,
        1 => prop_oneof![Just(0), Just(u64::from(UNITY_VOLUME)), Just(max)],
        3 => prop_oneof![
            Just(max + 1),
            Just(u64::from(u16::MAX) + 1),
            Just(u64::MAX),
        ],
    ]
}

/// Mostly pans in range, with the limits of the range.
fn pan() -> impl Strategy<Value = u64> {
    let max = u64::from(MAX_PAN);
    prop_oneof![
        6 => 0..=max,
        1 => prop_oneof![Just(0), Just(u64::from(CENTER_PAN)), Just(max)],
        3 => prop_oneof![
            Just(max + 1),
            Just(u64::from(u8::MAX) + 1),
            Just(u64::MAX),
        ],
    ]
}

fn command() -> impl Strategy<Value = Command> {
    let track = 0u64..3;
    // Few clips exist in a trace, so small ids mostly name one, and the rest
    // are unknown.
    let id = 0u64..4;
    // Notes need a clip, and the first clips of a trace are the most likely to
    // exist.
    let note_clip = 0u64..2;
    prop_oneof![
        5 => Just(Command::AddTrack),
        6 => (track.clone(), tick(), length())
            .prop_map(|(track, start, length)| Command::AddClip { track, start, length }),
        4 => (id.clone(), track.clone(), tick())
            .prop_map(|(id, track, start)| Command::MoveClip { id, track, start }),
        5 => (id.clone(), tick()).prop_map(|(id, tick)| Command::SplitClip { id, tick }),
        2 => id.prop_map(|id| Command::DeleteClip { id }),
        4 => (tick(), us_per_quarter())
            .prop_map(|(tick, us_per_quarter)| Command::SetTempo { tick, us_per_quarter }),
        5 => tick().prop_map(|tick| Command::RemoveTempo { tick }),
        3 => (note_clip.clone(), note_start(), note_length(), pitch(), velocity()).prop_map(
            |(id, start, length, pitch, velocity)| Command::AddNote {
                id,
                start,
                length,
                pitch,
                velocity,
            }
        ),
        2 => (note_clip, note_start(), pitch())
            .prop_map(|(id, start, pitch)| Command::RemoveNote { id, start, pitch }),
        3 => (track.clone(), volume())
            .prop_map(|(track, volume)| Command::SetTrackVolume { track, volume }),
        2 => (track.clone(), any::<bool>())
            .prop_map(|(track, muted)| Command::SetTrackMute { track, muted }),
        2 => (track.clone(), any::<bool>())
            .prop_map(|(track, solo)| Command::SetTrackSolo { track, solo }),
        3 => (track, pan()).prop_map(|(track, pan)| Command::SetTrackPan { track, pan }),
        2 => volume().prop_map(|volume| Command::SetMasterVolume { volume }),
    ]
}

fn format() -> impl Strategy<Value = PluginFormat> {
    prop_oneof![
        Just(PluginFormat::Clap),
        Just(PluginFormat::Vst3),
        Just(PluginFormat::Au)
    ]
}

/// A few identifiers, with the shortest and the longest.
fn identifier() -> impl Strategy<Value = PluginIdentifier> {
    prop_oneof![
        Just("!".to_owned()),
        Just("org.example:synth/2,(a)".to_owned()),
        Just("~".repeat(128)),
    ]
    .prop_map(|text| PluginIdentifier::new(&text).unwrap())
}

/// Mostly a few hashes, so that a command often sets the one already there.
fn hash() -> impl Strategy<Value = ContentHash> {
    prop_oneof![
        3 => prop_oneof![
            Just("0".repeat(64)),
            Just(format!("{}1", "0".repeat(63))),
            Just("f".repeat(64)),
        ],
        1 => "[0-9a-f]{64}",
    ]
    .prop_map(|text| ContentHash::new(&text).unwrap())
}

/// A few ids, so that parameters meet, with the limits of the range.
fn parameter_id() -> impl Strategy<Value = u64> {
    let max = u64::from(u32::MAX);
    prop_oneof![
        8 => 0u64..4,
        1 => Just(max),
        2 => prop_oneof![Just(max + 1), Just(max + 2), Just(u64::MAX)],
    ]
}

/// A few values, so that a command often sets the one already there, with
/// the bits of a NaN and the highest number.
fn parameter_value() -> impl Strategy<Value = u64> {
    prop_oneof![
        6 => 0u64..2,
        1 => Just(0.5f64.to_bits()),
        1 => Just(f64::NAN.to_bits()),
        1 => Just(u64::MAX),
    ]
}

/// The frames or the rate of an asset, mostly in range, with the limits.
fn asset_number() -> impl Strategy<Value = u64> {
    let max = u64::from(u32::MAX);
    prop_oneof![
        8 => 1u64..100_000,
        2 => prop_oneof![Just(1), Just(max)],
        1 => prop_oneof![Just(0), Just(max + 1), Just(max + 2), Just(u64::MAX)],
    ]
}

fn channels() -> impl Strategy<Value = u64> {
    prop_oneof![
        8 => 1u64..3,
        1 => prop_oneof![Just(0), Just(3), Just(256 + 1), Just(u64::MAX)],
    ]
}

fn plugin_command() -> impl Strategy<Value = Command> {
    let track = 0u64..4;
    prop_oneof![
        3 => (track.clone(), format(), identifier()).prop_map(|(track, format, identifier)| {
            Command::SetPlugin { track, format, identifier }
        }),
        3 => track.clone().prop_map(|track| Command::RemovePlugin { track }),
        2 => (track.clone(), hash())
            .prop_map(|(track, state)| Command::SetPluginState { track, state }),
        3 => (track.clone(), parameter_id(), parameter_value())
            .prop_map(|(track, id, value)| Command::SetPluginParameter { track, id, value }),
        3 => (track, hash(), asset_number(), asset_number(), channels()).prop_map(
            |(track, hash, frames, rate, channels)| Command::FreezeTrack {
                track,
                hash,
                frames,
                rate,
                channels,
            }
        ),
    ]
}

/// A command that prepares an edit, and the edit, which is applied once the
/// tracks are frozen. Some edits repeat the command, which changes nothing.
fn prepared_edit() -> impl Strategy<Value = (Option<Command>, Command)> {
    let track = 0u64..3;
    let id = 0u64..3;
    let grid_tick = (0u64..16).prop_map(|step| step * GRID);
    let note = (0u64..3, 1u64..4, 60u64..64)
        .prop_map(|(start, length, pitch)| (start * (GRID / 2), length * (GRID / 2), pitch));
    let add_note = |id, (start, length, pitch): (u64, u64, u64)| Command::AddNote {
        id,
        start,
        length,
        pitch,
        velocity: 100,
    };
    // A clip is edited with a new note and without one.
    let maybe_note = prop::option::of(note.clone());
    prop_oneof![
        8 => command().prop_map(|edit| (None, edit)).boxed(),
        4 => plugin_command().prop_map(|edit| (None, edit)).boxed(),
        2 => (grid_tick.clone(), 1u64..3, 1u64..3).prop_map(|(tick, before, after)| {
            let set = |us_per_quarter| Command::SetTempo { tick, us_per_quarter };
            (Some(set(before)), set(after))
        }),
        1 => grid_tick.clone().prop_map(|tick| {
            (Some(Command::SetTempo { tick, us_per_quarter: 1 }), Command::RemoveTempo { tick })
        }),
        4 => (id.clone(), maybe_note.clone(), track.clone(), grid_tick.clone()).prop_map(
            move |(id, note, track, start)| {
                (note.map(|note| add_note(id, note)), Command::MoveClip { id, track, start })
            }
        ),
        2 => (id.clone(), maybe_note.clone(), (1u64..6).prop_map(|step| step * GRID)).prop_map(move |(id, note, tick)| {
            (note.map(|note| add_note(id, note)), Command::SplitClip { id, tick })
        }),
        1 => (id.clone(), maybe_note.clone())
            .prop_map(move |(id, note)| (note.map(|note| add_note(id, note)), Command::DeleteClip { id })),
        2 => (id, note).prop_map(move |(id, note)| {
            let (start, _, pitch) = note;
            (Some(add_note(id, note)), Command::RemoveNote { id, start, pitch })
        }),
        2 => (track.clone(), hash(), hash(), any::<bool>()).prop_map(
            |(track, before, after, same)| {
                let set = |state| Command::SetPluginState { track, state };
                (Some(set(before)), set(if same { before } else { after }))
            }
        ),
        2 => (track, 0u64..3, 0u64..2, 0u64..2).prop_map(|(track, id, before, after)| {
            let set = |value| Command::SetPluginParameter { track, id, value };
            (Some(set(before)), set(after))
        }),
    ]
}

/// Plugins on the tracks, all frozen, then an edit that keeps or removes a
/// freeze, and perhaps its undo and redo. Commands on their own rarely meet a
/// track that is frozen.
fn frozen_then_edit() -> impl Strategy<Value = Vec<Request>> {
    let (plugins, undo) = (any::<bool>(), any::<bool>());
    (
        format(),
        identifier(),
        hash(),
        prepared_edit().boxed(),
        plugins,
        undo,
    )
        .prop_map(
            |(format, identifier, hash, (prepare, edit), plugins, undo)| {
                let apply = |command| Request::Edit(Edit::Apply(command));
                let mut requests = Vec::new();
                if plugins {
                    requests.extend((0..3).map(|track| {
                        apply(Command::SetPlugin {
                            track,
                            format,
                            identifier,
                        })
                    }));
                }
                requests.extend(prepare.map(apply));
                requests.extend((0..3).map(|track| {
                    apply(Command::FreezeTrack {
                        track,
                        hash,
                        frames: 1,
                        rate: 48_000,
                        channels: 2,
                    })
                }));
                requests.push(apply(edit));
                if undo {
                    requests.extend([Request::Edit(Edit::Undo), Request::Edit(Edit::Redo)]);
                }
                requests
            },
        )
}

/// A note followed by a request about the same note: its removal, or a note of
/// the same pitch starting during it. A state-free generator rarely names an
/// existing note, so this reaches those rules whenever the first note is added.
fn note_pair() -> impl Strategy<Value = Vec<Request>> {
    (
        0u64..2,
        note_start(),
        note_length(),
        pitch(),
        velocity(),
        0u64..GRID,
    )
        .prop_flat_map(|(id, start, length, pitch, velocity, offset)| {
            let add = |start, length| {
                Request::Edit(Edit::Apply(Command::AddNote {
                    id,
                    start,
                    length,
                    pitch,
                    velocity,
                }))
            };
            let first = add(start, length);
            let remove = Request::Edit(Edit::Apply(Command::RemoveNote { id, start, pitch }));
            let overlapping = add(start.saturating_add(offset), GRID);
            prop_oneof![Just(vec![first, remove]), Just(vec![first, overlapping])]
        })
}

/// Common rates, and low ones at which notes share a sample or fall within
/// one, with the limits of the range.
fn sample_rate() -> impl Strategy<Value = u64> {
    prop_oneof![
        4 => prop_oneof![Just(44_100), Just(48_000), Just(96_000)],
        4 => 1u64..2000,
        1 => prop_oneof![Just(0), Just(u64::MAX)],
    ]
}

/// A few notes added across clips (and tracks), then the schedule. Most
/// schedules of a trace are otherwise empty, which leaves multi-clip and
/// multi-track ordering barely tested.
fn notes_then_schedule() -> impl Strategy<Value = Vec<Request>> {
    let note = (0u64..4, note_start(), note_length(), pitch(), velocity());
    // A track to mute, or to solo when the flag is set.
    let silence = prop::option::of((0u64..3, any::<bool>()));
    (prop::collection::vec(note, 1..6), silence, sample_rate()).prop_map(
        |(notes, silence, rate)| {
            let mut requests: Vec<Request> = notes
                .into_iter()
                .map(|(id, start, length, pitch, velocity)| {
                    Request::Edit(Edit::Apply(Command::AddNote {
                        id,
                        start,
                        length,
                        pitch,
                        velocity,
                    }))
                })
                .collect();
            // A muted track leaves its notes out of the schedule (ADR 20), and
            // a soloed one those of the other tracks (ADR 21).
            if let Some((track, solo)) = silence {
                let command = if solo {
                    Command::SetTrackSolo { track, solo }
                } else {
                    Command::SetTrackMute { track, muted: true }
                };
                requests.push(Request::Edit(Edit::Apply(command)));
            }
            requests.push(Request::Schedule(rate));
            requests
        },
    )
}

/// Notes added to an existing clip followed by splitting it. Splitting a clip
/// with notes is left out of the Kani harnesses (ADR 16), so this chunk keeps
/// both note redistribution and shortening of crossing notes heavily exercised.
fn notes_then_split() -> impl Strategy<Value = Vec<Request>> {
    let note = (
        (0u64..3).prop_map(|step| step * (GRID / 2)),
        (2u64..6).prop_map(|step| step * (GRID / 2)),
        60u64..64,
        1u64..=u64::from(MAX_VELOCITY),
    );
    let split_tick = (1u64..32).prop_map(|step| step * (GRID / 2));
    (0u64..2, prop::collection::vec(note, 2..5), split_tick).prop_map(|(id, notes, tick)| {
        let mut requests: Vec<Request> = notes
            .into_iter()
            .map(|(start, length, pitch, velocity)| {
                Request::Edit(Edit::Apply(Command::AddNote {
                    id,
                    start,
                    length,
                    pitch,
                    velocity,
                }))
            })
            .collect();
        requests.push(Request::Edit(Edit::Apply(Command::SplitClip { id, tick })));
        requests
    })
}

/// Move-clip attempts targeting overlap, out-of-range, and unknown-track rules
/// on existing clips.
fn move_clip_scenario() -> impl Strategy<Value = Vec<Request>> {
    let grid_tick = (0u64..16).prop_map(|step| step * GRID);
    let grid_len = (1u64..6).prop_map(|step| step * GRID);
    let out_of_range = prop_oneof![
        Just(MAX_TICK - 1),
        Just(MAX_TICK),
        Just(MAX_TICK + 1),
        Just(u64::MAX),
    ];
    let unknown_track = prop_oneof![3u64..6, Just(100), Just(u64::MAX)];
    prop_oneof![
        // Place another clip at (track, start), then move clip `id` onto it.
        (0u64..3, 0u64..3, grid_tick.clone(), grid_len).prop_map(|(id, track, start, length)| {
            vec![
                Request::Edit(Edit::Apply(Command::AddClip {
                    track,
                    start,
                    length,
                })),
                Request::Edit(Edit::Apply(Command::MoveClip { id, track, start })),
            ]
        }),
        // Move an existing clip past MAX_TICK.
        (0u64..3, 0u64..3, out_of_range).prop_map(|(id, track, start)| {
            vec![Request::Edit(Edit::Apply(Command::MoveClip {
                id,
                track,
                start,
            }))]
        }),
        // Move an existing clip to a non-existent track.
        (0u64..3, unknown_track, grid_tick).prop_map(|(id, track, start)| {
            vec![Request::Edit(Edit::Apply(Command::MoveClip {
                id,
                track,
                start,
            }))]
        }),
    ]
}

/// A tempo change at a non-zero tick followed by its removal, so `remove-tempo`
/// frequently names an existing change.
fn tempo_pair() -> impl Strategy<Value = Vec<Request>> {
    ((1u64..16).prop_map(|step| step * GRID), 1u64..2_000_000).prop_map(|(tick, us_per_quarter)| {
        vec![
            Request::Edit(Edit::Apply(Command::SetTempo {
                tick,
                us_per_quarter,
            })),
            Request::Micros(tick),
            Request::Edit(Edit::Apply(Command::RemoveTempo { tick })),
        ]
    })
}

fn request() -> impl Strategy<Value = Request> {
    prop_oneof![
        12 => command().prop_map(|command| Request::Edit(Edit::Apply(command))),
        2 => Just(Request::Edit(Edit::Undo)),
        1 => Just(Request::Edit(Edit::Redo)),
        2 => tick().prop_map(Request::Micros),
        1 => sample_rate().prop_map(Request::Schedule),
    ]
}

/// The number of traces to try: `PROPTEST_CASES`, or enough by default to
/// reach the rarer boundaries, such as a split exactly at a clip's start.
#[expect(
    clippy::disallowed_methods,
    reason = "a test reads the number of cases from the environment, as proptest does"
)]
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(2000)
}

/// Three tracks and three clips on them, whose ids are known at the start of a
/// trace, then edits of frozen tracks.
fn frozen_opening() -> impl Strategy<Value = Vec<Request>> {
    let edits = prop::collection::vec(frozen_then_edit().boxed(), 1..8);
    edits.prop_map(|edits| {
        let apply = |command| Request::Edit(Edit::Apply(command));
        let tracks = (0..3).map(|_| apply(Command::AddTrack));
        let clips = (0..3).map(|track| {
            apply(Command::AddClip {
                track,
                start: 0,
                length: 4 * GRID,
            })
        });
        tracks.chain(clips).chain(edits.concat()).collect()
    })
}

/// Half of the traces open with frozen tracks; the others start empty.
///
/// The chunks on plugins are boxed, since their values do not fit the stack of
/// a test together with the others.
fn trace() -> impl Strategy<Value = Vec<Request>> {
    let chunk = prop_oneof![
        14 => request().prop_map(|request| vec![request]),
        2 => note_pair(),
        1 => notes_then_schedule(),
        3 => notes_then_split(),
        2 => move_clip_scenario(),
        1 => tempo_pair(),
        3 => plugin_command().prop_map(|command| vec![Request::Edit(Edit::Apply(command))])
            .boxed(),
        4 => frozen_then_edit().boxed(),
    ];
    let opening = prop::option::of(frozen_opening().boxed());
    (opening, prop::collection::vec(chunk, 1..90)).prop_map(|(opening, chunks)| {
        let mut requests = opening.unwrap_or_default();
        requests.extend(chunks.concat());
        requests
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    #[test]
    fn core_agrees_with_model(trace in trace()) {
        prop_assert_eq!(core_replies(&trace), model_replies(&trace));
    }

    /// The project file of the edits the core accepts loads into the same
    /// history in the core, and the model accepts every line of it and ends in
    /// the same state (ADR 19).
    #[test]
    fn a_saved_document_loads_the_same_in_the_core_and_the_model(trace in trace()) {
        let mut document = Document::default();
        for request in &trace {
            if let Request::Edit(edit) = *request {
                let _ = document.edit(edit);
            }
        }
        let file = document.save();
        prop_assert_eq!(&Document::load(&file).unwrap(), &document);
        let replies = model_replies_to(&file);
        prop_assert_eq!(replies.len(), file.lines().count());
        prop_assert!(replies.iter().all(|reply| reply.starts_with("ok ")), "{:?}", replies);
        if let Some(last) = replies.last() {
            prop_assert_eq!(last, &format!("ok {}", render(document.history())));
        }
    }
}

/// Traces that sit exactly on the boundary of a rule, where an off-by-one in
/// this crate would otherwise depend on the generators to be noticed.
#[test]
fn core_agrees_with_model_on_boundaries() {
    use Command::*;
    let apply = |command| Request::Edit(Edit::Apply(command));
    let add_clip = |start, length| {
        apply(AddClip {
            track: 0,
            start,
            length,
        })
    };
    let split = |id, tick| apply(SplitClip { id, tick });
    let set_tempo = |tick, us_per_quarter| {
        apply(SetTempo {
            tick,
            us_per_quarter,
        })
    };
    let traces = [
        // The master volume may reach the maximum but not exceed it, also
        // beyond u16, and is undone like any edit.
        vec![
            apply(SetMasterVolume {
                volume: u64::from(MAX_VOLUME),
            }),
            apply(SetMasterVolume {
                volume: u64::from(MAX_VOLUME) + 1,
            }),
            apply(SetMasterVolume {
                volume: u64::from(u16::MAX) + 1 + 500,
            }),
            apply(SetMasterVolume { volume: 0 }),
            Request::Edit(Edit::Undo),
        ],
        // A volume may reach the maximum but not exceed it, also beyond u16;
        // setting a track back to a new track's volume and mute matches one
        // never changed; a muted track's notes leave the schedule.
        vec![
            apply(SetTrackVolume {
                track: 0,
                volume: 500,
            }),
            apply(AddTrack),
            apply(SetTrackVolume {
                track: 0,
                volume: u64::from(MAX_VOLUME),
            }),
            apply(SetTrackVolume {
                track: 0,
                volume: u64::from(MAX_VOLUME) + 1,
            }),
            apply(SetTrackVolume {
                track: 0,
                volume: u64::from(u16::MAX) + 1 + 500,
            }),
            apply(SetTrackVolume {
                track: 0,
                volume: u64::from(UNITY_VOLUME),
            }),
            apply(SetTrackMute {
                track: 1,
                muted: true,
            }),
            add_clip(0, 960),
            apply(AddNote {
                id: 0,
                start: 0,
                length: 240,
                pitch: 60,
                velocity: 100,
            }),
            apply(SetTrackMute {
                track: 0,
                muted: true,
            }),
            Request::Schedule(48_000),
            apply(SetTrackMute {
                track: 0,
                muted: false,
            }),
            Request::Schedule(48_000),
            Request::Edit(Edit::Undo),
            Request::Schedule(48_000),
        ],
        // A pan may reach the maximum but not exceed it, also beyond u8. A
        // solo silences the other tracks, a muted solo is silent, and the
        // schedule returns when the last solo ends.
        vec![
            apply(AddTrack),
            apply(AddTrack),
            apply(SetTrackPan {
                track: 0,
                pan: u64::from(MAX_PAN),
            }),
            apply(SetTrackPan {
                track: 0,
                pan: u64::from(MAX_PAN) + 1,
            }),
            apply(SetTrackPan {
                track: 0,
                pan: u64::from(u8::MAX) + 1 + 100,
            }),
            apply(SetTrackPan { track: 2, pan: 0 }),
            add_clip(0, 960),
            apply(AddClip {
                track: 1,
                start: 0,
                length: 960,
            }),
            apply(AddNote {
                id: 0,
                start: 0,
                length: 240,
                pitch: 60,
                velocity: 100,
            }),
            apply(AddNote {
                id: 1,
                start: 0,
                length: 240,
                pitch: 64,
                velocity: 100,
            }),
            apply(SetTrackSolo {
                track: 1,
                solo: true,
            }),
            Request::Schedule(48_000),
            apply(SetTrackMute {
                track: 1,
                muted: true,
            }),
            Request::Schedule(48_000),
            apply(SetTrackSolo {
                track: 1,
                solo: false,
            }),
            Request::Schedule(48_000),
        ],
        // Clips that touch do not overlap; sharing one tick does.
        vec![
            apply(AddTrack),
            add_clip(240, 240),
            add_clip(480, 240),
            add_clip(0, 240),
            add_clip(239, 2),
            add_clip(719, 1),
        ],
        // A split point must be strictly inside the clip.
        vec![
            apply(AddTrack),
            add_clip(240, 240),
            split(0, 240),
            split(0, 480),
            split(0, 241),
            split(1, 479),
        ],
        // A clip may end at the last tick but not beyond it.
        vec![
            apply(AddTrack),
            add_clip(MAX_TICK - 240, 240),
            add_clip(MAX_TICK - 239, 240),
            add_clip(u64::MAX, 1),
            apply(MoveClip {
                id: 0,
                track: 0,
                start: MAX_TICK - 239,
            }),
            apply(MoveClip {
                id: 0,
                track: 0,
                start: MAX_TICK - 240,
            }),
        ],
        // The limits of tempo values and positions.
        vec![
            set_tempo(0, MAX_US_PER_QUARTER),
            set_tempo(0, MAX_US_PER_QUARTER + 1),
            set_tempo(0, 0),
            set_tempo(MAX_TICK, 1),
            set_tempo(MAX_TICK + 1, 1),
            apply(RemoveTempo { tick: 0 }),
            apply(RemoveTempo { tick: MAX_TICK }),
            apply(RemoveTempo { tick: MAX_TICK }),
        ],
        // Time across tempo changes, at and around each change.
        vec![
            set_tempo(960, 250_000),
            set_tempo(1920, 1),
            Request::Micros(0),
            Request::Micros(959),
            Request::Micros(960),
            Request::Micros(961),
            Request::Micros(1920),
            Request::Micros(1921),
            Request::Micros(2879),
            Request::Micros(2880),
            Request::Micros(u64::MAX),
        ],
        // A tick rounds to the nearest sample, a half up (ADR 32): at 44.1 kHz
        // and 120 BPM ticks 15, 16 and 17 lie 0.53, 0.5 and 0.47 past a
        // sample.
        vec![
            apply(AddTrack),
            add_clip(0, 960),
            apply(AddNote {
                id: 0,
                start: 15,
                length: 1,
                pitch: 60,
                velocity: 100,
            }),
            apply(AddNote {
                id: 0,
                start: 17,
                length: 1,
                pitch: 62,
                velocity: 100,
            }),
            Request::Schedule(44_100),
        ],
        // Ids are not reused, and an accepted command clears redo.
        vec![
            apply(AddTrack),
            add_clip(0, 240),
            add_clip(240, 240),
            apply(DeleteClip { id: 1 }),
            add_clip(240, 240),
            Request::Edit(Edit::Undo),
            Request::Edit(Edit::Undo),
            Request::Edit(Edit::Redo),
            apply(AddTrack),
            Request::Edit(Edit::Redo),
        ],
        // Undo does not reissue an id (ADR 10).
        vec![
            apply(AddTrack),
            add_clip(0, 240),
            Request::Edit(Edit::Undo),
            add_clip(480, 240),
            split(1, 600),
            Request::Edit(Edit::Undo),
            Request::Edit(Edit::Redo),
            split(1, 540),
        ],
        // Which error is reported when several apply.
        vec![
            add_clip(0, 0),
            add_clip(u64::MAX, 1),
            apply(AddTrack),
            add_clip(u64::MAX, 0),
            apply(MoveClip {
                id: 0,
                track: 1,
                start: u64::MAX,
            }),
            Request::Edit(Edit::Undo),
            Request::Edit(Edit::Undo),
            Request::Edit(Edit::Redo),
            Request::Edit(Edit::Redo),
        ],
    ];
    let add_note = |start, length, pitch, velocity| {
        apply(AddNote {
            id: 0,
            start,
            length,
            pitch,
            velocity,
        })
    };
    let remove_note = |id, start, pitch| apply(RemoveNote { id, start, pitch });
    let max_pitch = u64::from(MAX_PITCH);
    let max_velocity = u64::from(MAX_VELOCITY);
    let note_traces = [
        // A note may end at the end of its clip but not beyond it, and notes
        // of one pitch may touch but not share a tick.
        vec![
            apply(AddTrack),
            add_clip(0, 480),
            add_note(240, 240, 60, 100),
            add_note(241, 240, 61, 100),
            add_note(0, 240, 60, 100),
            add_note(239, 2, 60, 100),
            add_note(239, 2, 62, 100),
            add_note(0, u64::MAX, 63, 100),
            add_note(u64::MAX, 1, 63, 100),
        ],
        // The limits of pitch and velocity.
        vec![
            apply(AddTrack),
            add_clip(0, 480),
            add_note(0, 1, max_pitch, max_velocity),
            add_note(0, 1, max_pitch + 1, 1),
            add_note(0, 1, 0, 1),
            add_note(1, 1, 0, 0),
            add_note(1, 1, 0, max_velocity + 1),
            add_note(1, 1, 256 + 60, 1),
            add_note(1, 1, 60, 256 + 1),
        ],
        // A split gives each note to the clip it starts in, and shortens a
        // note that crosses it (ADR 14).
        vec![
            apply(AddTrack),
            add_clip(240, 960),
            add_note(0, 240, 60, 100),
            add_note(240, 240, 61, 100),
            add_note(241, 480, 62, 100),
            add_note(480, 1, 63, 100),
            split(0, 480),
            split(0, 241),
            split(1, 721),
            remove_note(1, 0, 61),
            remove_note(3, 0, 62),
            remove_note(1, 240, 63),
        ],
        // Moving a clip keeps its notes, and undo restores a removed one.
        vec![
            apply(AddTrack),
            add_clip(0, 480),
            add_note(0, 240, 60, 100),
            apply(MoveClip {
                id: 0,
                track: 0,
                start: 960,
            }),
            remove_note(0, 0, 61),
            remove_note(0, 1, 60),
            remove_note(0, 0, 60),
            Request::Edit(Edit::Undo),
            apply(DeleteClip { id: 0 }),
            Request::Edit(Edit::Undo),
        ],
        // Which note error is reported when several apply.
        vec![
            add_note(0, 0, u64::MAX, 0),
            apply(AddTrack),
            add_clip(0, 240),
            add_note(u64::MAX, 0, u64::MAX, 0),
            add_note(u64::MAX, 1, u64::MAX, 0),
            add_note(u64::MAX, 1, 60, 100),
            add_note(0, 240, 60, 100),
            add_note(0, 240, 60, 100),
            remove_note(1, 0, 60),
        ],
    ];
    let add_note_to = |id, start, length, pitch| {
        apply(AddNote {
            id,
            start,
            length,
            pitch,
            velocity: 100,
        })
    };
    let schedule_traces = [
        // A note-off comes before a note-on at the same sample, a note within
        // one sample has no events, and no rate is too low or too high.
        vec![
            apply(AddTrack),
            add_clip(0, 960),
            add_note(0, 480, 60, 100),
            add_note(480, 480, 60, 90),
            add_note(0, 1, 62, 1),
            Request::Schedule(48_000),
            Request::Schedule(1),
            Request::Schedule(2),
            Request::Schedule(1920),
            Request::Schedule(0),
            Request::Schedule(u64::MAX),
        ],
        // Events at one sample are ordered by track, then pitch, and a tempo
        // change during a note moves only its note-off.
        vec![
            apply(AddTrack),
            apply(AddTrack),
            apply(AddClip {
                track: 1,
                start: 0,
                length: 960,
            }),
            add_clip(0, 960),
            add_note_to(0, 0, 960, 64),
            add_note_to(0, 0, 960, 60),
            add_note_to(1, 0, 480, 67),
            Request::Schedule(48_000),
            set_tempo(480, 1_000_000),
            Request::Schedule(48_000),
        ],
        // The last tick at the highest rate.
        vec![
            apply(AddTrack),
            add_clip(MAX_TICK - 960, 960),
            add_note(0, 960, 60, 100),
            set_tempo(0, MAX_US_PER_QUARTER),
            Request::Schedule(u64::MAX),
        ],
    ];
    let zeros = "0".repeat(64);
    let ones = "1".repeat(64);
    let longest = "~".repeat(128);
    let freeze = |track| format!("freeze-track {track} {zeros} 1 1 1");
    // Two tracks with plugins and two clips, the first with a note that lasts
    // from 240 to 480, all frozen.
    let frozen = |edits: &[&str]| {
        let mut lines: Vec<String> = [
            "add-track",
            "add-track",
            "set-plugin 0 clap a",
            "set-plugin 1 vst3 b",
            "add-clip 0 0 960",
            "add-clip 1 0 960",
            "add-note 0 240 240 60 100",
        ]
        .map(str::to_owned)
        .into();
        for edit in edits {
            lines.extend([freeze(0), freeze(1), (*edit).to_owned()]);
        }
        lines.extend(["undo".to_owned(), "redo".to_owned()]);
        lines
    };
    let set_state = format!("set-plugin-state 0 {ones}");
    let plugin_traces: Vec<Vec<String>> = vec![
        // The limits of the numbers, and which error is reported when several
        // apply. Every format and the longest identifier.
        [
            format!("freeze-track 0 {zeros} 0 0 0"),
            "set-plugin-parameter 0 4294967296 0".into(),
            "add-track".into(),
            format!("freeze-track 0 {zeros} 0 0 0"),
            "set-plugin-parameter 0 4294967296 0".into(),
            "set-plugin-state 0 ".to_owned() + &zeros,
            "remove-plugin 0".into(),
            format!("set-plugin 0 au {longest}"),
            "set-plugin 1 clap a".into(),
            "set-plugin-parameter 0 4294967296 0".into(),
            "set-plugin-parameter 0 4294967295 18446744073709551615".into(),
            "set-plugin-parameter 0 0 0".into(),
            "set-plugin-parameter 0 1 2".into(),
            format!("freeze-track 0 {zeros} 0 1 1"),
            format!("freeze-track 0 {zeros} 1 0 1"),
            format!("freeze-track 0 {zeros} 1 1 0"),
            format!("freeze-track 0 {zeros} 1 1 3"),
            format!("freeze-track 0 {zeros} 1 1 257"),
            format!("freeze-track 0 {zeros} 4294967296 1 1"),
            format!("freeze-track 0 {zeros} 1 4294967296 1"),
            format!("freeze-track 0 {ones} 4294967295 4294967295 2"),
            set_state.clone(),
            "set-plugin 0 vst3 a".into(),
            "remove-plugin 0".into(),
            "undo".into(),
        ]
        .into(),
        // Mixing, an empty clip and a value set to what it was keep a freeze.
        frozen(&[
            "set-track-volume 0 0",
            "set-track-pan 0 0",
            "mute-track 0",
            "solo-track 1",
            "set-master-volume 0",
            "add-clip 0 1920 960",
            "move-clip 2 1 1920",
            "split-clip 2 2400",
            "delete-clip 2",
            "set-tempo 0 500000",
            "move-clip 0 0 0",
        ]),
        // A split keeps a freeze when a note ends or starts at it, and removes
        // it when it cuts the note.
        frozen(&["split-clip 0 480", "split-clip 0 240"]),
        frozen(&["split-clip 0 479"]),
        frozen(&["split-clip 0 241"]),
        // A clip with notes that moves changes both tracks, or its own.
        frozen(&["move-clip 0 1 960", "move-clip 0 1 961"]),
        frozen(&["delete-clip 1", "delete-clip 0"]),
        frozen(&["add-note 1 0 1 60 1", "remove-note 1 0 60"]),
        // A tempo edit that changes the list changes every track, even when
        // the tempo stays the same.
        frozen(&[
            "set-tempo 960 500000",
            "set-tempo 960 1",
            "remove-tempo 960",
        ]),
        // A parameter or a state changes the track unless it was the same. A
        // state also empties the parameters.
        frozen(&[
            "set-plugin-parameter 0 1 5",
            "set-plugin-parameter 0 1 5",
            "set-plugin-parameter 0 1 6",
            &set_state,
            &set_state,
            "set-plugin-parameter 0 1 6",
            &set_state,
        ]),
        // Setting a plugin removes the freeze, even when it is the same one.
        frozen(&["set-plugin 0 clap a", "remove-plugin 1"]),
    ];
    for lines in plugin_traces {
        let trace: Vec<Request> = lines
            .iter()
            .map(|line| Request::Edit(line.parse().unwrap()))
            .collect();
        assert_eq!(core_replies(&trace), model_replies(&trace), "{lines:?}");
    }
    for trace in traces.into_iter().chain(note_traces).chain(schedule_traces) {
        assert_eq!(core_replies(&trace), model_replies(&trace), "{trace:?}");
    }
}

/// The number of traces sampled to measure how often the generators reach each
/// rule, fixed so that the measurement does not depend on `PROPTEST_CASES`.
const COVERAGE_TRACES: u32 = 2000;

/// Every error, and success for every kind of request, must appear at least
/// this often in the sampled traces, or the differential tests barely check
/// that rule.
const MIN_HITS: u32 = 100;

/// Every `(request_kind, error)` pair that `Project::apply` or `History::edit`
/// can return. Each must reach [`MIN_HITS`] on its own, rather than sharing a
/// total across commands.
const REACHABLE_ERRORS: &[(&str, EditError)] = &[
    ("add-clip", EditError::EmptyClip),
    ("add-clip", EditError::UnknownTrack),
    ("add-clip", EditError::OutOfRange),
    ("add-clip", EditError::Overlap),
    ("move-clip", EditError::UnknownClip),
    ("move-clip", EditError::UnknownTrack),
    ("move-clip", EditError::OutOfRange),
    ("move-clip", EditError::Overlap),
    ("split-clip", EditError::UnknownClip),
    ("split-clip", EditError::SplitOutsideClip),
    ("delete-clip", EditError::UnknownClip),
    ("set-tempo", EditError::InvalidTempo),
    ("set-tempo", EditError::OutOfRange),
    ("remove-tempo", EditError::InitialTempo),
    ("remove-tempo", EditError::NoTempoChange),
    ("add-note", EditError::UnknownClip),
    ("add-note", EditError::EmptyNote),
    ("add-note", EditError::InvalidNote),
    ("add-note", EditError::NoteOutsideClip),
    ("add-note", EditError::NoteOverlap),
    ("remove-note", EditError::UnknownClip),
    ("remove-note", EditError::UnknownNote),
    ("set-track-volume", EditError::UnknownTrack),
    ("set-track-volume", EditError::InvalidVolume),
    ("mute-track", EditError::UnknownTrack),
    ("unmute-track", EditError::UnknownTrack),
    ("solo-track", EditError::UnknownTrack),
    ("unsolo-track", EditError::UnknownTrack),
    ("set-track-pan", EditError::UnknownTrack),
    ("set-track-pan", EditError::InvalidPan),
    ("set-master-volume", EditError::InvalidVolume),
    ("set-plugin", EditError::UnknownTrack),
    ("remove-plugin", EditError::UnknownTrack),
    ("remove-plugin", EditError::NoPlugin),
    ("set-plugin-state", EditError::UnknownTrack),
    ("set-plugin-state", EditError::NoPlugin),
    ("set-plugin-parameter", EditError::UnknownTrack),
    ("set-plugin-parameter", EditError::NoPlugin),
    ("set-plugin-parameter", EditError::InvalidParameter),
    ("freeze-track", EditError::UnknownTrack),
    ("freeze-track", EditError::NoPlugin),
    ("freeze-track", EditError::InvalidAsset),
    ("undo", EditError::NothingToUndo),
    ("redo", EditError::NothingToRedo),
];

/// Every kind of edit that can leave the freeze of a track it concerns. Each
/// must reach [`MIN_HITS`].
const KEEPS_FREEZE: &[&str] = &[
    "add-clip",
    "move-clip",
    "split-clip",
    "delete-clip",
    "set-tempo",
    "set-track-volume",
    "mute-track",
    "unmute-track",
    "solo-track",
    "unsolo-track",
    "set-track-pan",
    "set-master-volume",
    "set-plugin-state",
    "set-plugin-parameter",
    "freeze-track",
];

/// Every kind of edit that can remove the freeze of a track. Each must reach
/// [`MIN_HITS`]. An undo or a redo does so by restoring a project.
const REMOVES_FREEZE: &[&str] = &[
    "move-clip",
    "split-clip",
    "delete-clip",
    "set-tempo",
    "remove-tempo",
    "add-note",
    "remove-note",
    "set-plugin",
    "remove-plugin",
    "set-plugin-state",
    "set-plugin-parameter",
    "undo",
    "redo",
];

/// The frozen tracks that `edit` concerns, whose freeze it keeps or removes.
fn frozen_tracks(project: &Project, edit: Edit) -> Vec<u64> {
    let track_of = |id| {
        let clip = project.clips().iter().find(|clip| clip.id == id);
        clip.map(|clip| clip.track)
    };
    let all = || (0..project.track_count()).collect();
    let mut tracks: Vec<u64> = match edit {
        Edit::Undo | Edit::Redo => all(),
        Edit::Apply(command) => match command {
            Command::AddTrack => Vec::new(),
            Command::SetTempo { .. }
            | Command::RemoveTempo { .. }
            | Command::SetMasterVolume { .. } => all(),
            Command::MoveClip { id, track, .. } => {
                track_of(id).into_iter().chain([track]).collect()
            }
            Command::SplitClip { id, .. }
            | Command::DeleteClip { id }
            | Command::AddNote { id, .. }
            | Command::RemoveNote { id, .. } => track_of(id).into_iter().collect(),
            Command::AddClip { track, .. }
            | Command::SetTrackVolume { track, .. }
            | Command::SetTrackMute { track, .. }
            | Command::SetTrackSolo { track, .. }
            | Command::SetTrackPan { track, .. }
            | Command::SetPlugin { track, .. }
            | Command::RemovePlugin { track }
            | Command::SetPluginState { track, .. }
            | Command::SetPluginParameter { track, .. }
            | Command::FreezeTrack { track, .. } => vec![track],
        },
    };
    tracks.sort_unstable();
    tracks.dedup();
    tracks.retain(|&track| is_frozen(project, track));
    tracks
}

fn is_frozen(project: &Project, track: u64) -> bool {
    let plugin = project.plugin(track);
    plugin.is_some_and(|plugin| plugin.freeze.is_some())
}

/// How often the generated traces reach each rule. The traces come from a
/// fixed seed, so the counts change only when the generators or the rules do.
/// Run with `--nocapture` to print the counts as a Markdown table.
#[test]
fn generators_reach_every_rule() {
    let mut runner = TestRunner::deterministic();
    let mut hits: BTreeMap<(String, String), u32> = BTreeMap::new();
    let mut split_clip_with_notes: u32 = 0;
    let mut split_clip_crossing_note: u32 = 0;
    let mut keeps_freeze: BTreeMap<&str, u32> = BTreeMap::new();
    let mut removes_freeze: BTreeMap<&str, u32> = BTreeMap::new();
    let mut move_removes_two: u32 = 0;
    for _ in 0..COVERAGE_TRACES {
        let trace = trace().new_tree(&mut runner).unwrap().current();
        let mut history = History::default();
        for request in &trace {
            let outcome = match *request {
                Request::Micros(_) | Request::Schedule(_) => "ok",
                Request::Edit(edit) => {
                    let split_note_info = match edit {
                        Edit::Apply(Command::SplitClip { id, tick }) => {
                            let project = history.present();
                            project
                                .clips()
                                .iter()
                                .find(|clip| clip.id == id)
                                .map(|clip| {
                                    let has_notes = project.notes(id).next().is_some();
                                    let crosses = tick > clip.start
                                        && tick < clip.stop()
                                        && project.notes(id).any(|note| {
                                            let offset = tick - clip.start;
                                            note.start < offset && note.stop() > offset
                                        });
                                    (has_notes, crosses)
                                })
                        }
                        _ => None,
                    };
                    let frozen = frozen_tracks(history.present(), edit);
                    match history.edit(edit) {
                        Ok(()) => {
                            let removed = frozen
                                .iter()
                                .filter(|&&track| !is_frozen(history.present(), track))
                                .count();
                            if removed > 0 {
                                *removes_freeze.entry(request.kind()).or_default() += 1;
                            } else if !frozen.is_empty() {
                                *keeps_freeze.entry(request.kind()).or_default() += 1;
                            }
                            if removed == 2 && request.kind() == "move-clip" {
                                move_removes_two += 1;
                            }
                            if let Some((has_notes, crosses)) = split_note_info {
                                if has_notes {
                                    split_clip_with_notes += 1;
                                }
                                if crosses {
                                    split_clip_crossing_note += 1;
                                }
                            }
                            "ok"
                        }
                        Err(error) => error_name(error),
                    }
                }
            };
            *hits
                .entry((request.kind().into(), outcome.into()))
                .or_default() += 1;
        }
    }

    println!("| request | outcome | hits |");
    println!("| --- | --- | ---: |");
    for ((kind, outcome), count) in &hits {
        println!("| {kind} | {outcome} | {count} |");
    }
    println!("| split-clip | ok (with notes) | {split_clip_with_notes} |");
    println!("| split-clip | ok (crossing note) | {split_clip_crossing_note} |");
    for (kind, count) in &keeps_freeze {
        println!("| {kind} | ok (keeps a freeze) | {count} |");
    }
    for (kind, count) in &removes_freeze {
        println!("| {kind} | ok (removes a freeze) | {count} |");
    }
    println!("| move-clip | ok (removes two freezes) | {move_removes_two} |");

    let expected_errors: BTreeSet<(&str, &str)> = REACHABLE_ERRORS
        .iter()
        .map(|&(kind, error)| (kind, error_name(error)))
        .collect();
    for &error in ERRORS {
        let name = error_name(error);
        assert!(
            expected_errors.iter().any(|&(_, err)| err == name),
            "REACHABLE_ERRORS is missing error {name}"
        );
    }
    for (kind, outcome) in hits.keys() {
        if outcome != "ok" {
            assert!(
                expected_errors.contains(&(kind.as_str(), outcome.as_str())),
                "observed error pair ({kind}, {outcome}) missing from REACHABLE_ERRORS"
            );
        }
    }

    let lookup = |kind: &str, outcome: &str| -> u32 {
        hits.get(&(kind.to_owned(), outcome.to_owned()))
            .copied()
            .unwrap_or(0)
    };
    let errors = REACHABLE_ERRORS.iter().map(|&(kind, error)| {
        let name = error_name(error);
        (format!("{kind} {name}"), lookup(kind, name))
    });
    let successes = REQUEST_KINDS
        .iter()
        .map(|&kind| (format!("{kind} ok"), lookup(kind, "ok")));
    let special = [
        (
            "split-clip ok (with notes)".to_owned(),
            split_clip_with_notes,
        ),
        (
            "split-clip ok (crossing note)".to_owned(),
            split_clip_crossing_note,
        ),
        (
            "move-clip ok (removes two freezes)".to_owned(),
            move_removes_two,
        ),
    ];
    let freezes = [
        (KEEPS_FREEZE, &keeps_freeze, "keeps"),
        (REMOVES_FREEZE, &removes_freeze, "removes"),
    ];
    let freezes = freezes.iter().flat_map(|&(kinds, hits, does)| {
        kinds.iter().map(move |&kind| {
            let count = hits.get(kind).copied().unwrap_or_default();
            (format!("{kind} ok ({does} a freeze)"), count)
        })
    });
    let rare: Vec<_> = errors
        .chain(successes)
        .chain(special)
        .chain(freezes)
        .filter(|(_, count)| *count < MIN_HITS)
        .collect();
    assert!(
        rare.is_empty(),
        "rules reached fewer than {MIN_HITS} times in {COVERAGE_TRACES} traces: {rare:?}"
    );
}

/// Rust `Edit::from_str` / `Document::load` and Lean `Request.parse` agree on
/// edge and malformed inputs, and diverge only where the project file format
/// intentionally narrows the trace format (query lines and `u64` range).
#[test]
fn parser_agrees_with_model_on_edge_inputs() {
    // 1. Valid lines with extra/leading/trailing ASCII whitespace, CRLF, and
    //    leading zeros are accepted identically by `Document::load` and the model.
    let valid_files = [
        "  add-track  \n",
        "\tadd-track\t\r\n  add-clip   00   000   0240  \r\n",
        "add-track\nadd-clip 0 0 960\n  add-note  0   0  240  060  100 \nundo\nredo\n",
        "add-track\n\t set-plugin  00   clap  a:b,c \r\nset-plugin-parameter 0 007 0000000000000000000000018446744073709551615\n",
    ];
    for file in valid_files {
        let document = Document::load(file).unwrap();
        let replies = model_replies_to(file);
        assert_eq!(replies.len(), file.lines().count(), "{file:?}");
        assert!(
            replies.iter().all(|reply| reply.starts_with("ok ")),
            "{file:?}: {replies:?}"
        );
        assert_eq!(
            replies.last().unwrap(),
            &format!("ok {}", render(document.history())),
            "{file:?}"
        );
    }

    // 2. Malformed lines rejected by `Edit::from_str`, `Document::load`, and
    //    Lean `Request.parse` alike.
    let invalid_lines = [
        "",
        "   ",
        "\t",
        "\r",
        "add-clip\t0 1 2",
        "add-clip 0\t1 2",
        "add-track\t1",
        "add-clip 0 +1 2",
        "add-clip 0 -1 2",
        "add-clip 0 ０ 240",
        "add-clip 0 1",
        "add-clip 0 1 2 3",
        "add-track 1",
        "undo 1",
        "redo 0",
        "set-tempo 0",
        "add-note 0 0 1 60",
        "Add-track",
        "UNDO",
        "unknown",
        "# comment",
        "// comment",
    ];
    let hash = "a".repeat(64);
    // What is wrong with a token or a number of a command on plugins. Lean
    // reads these numbers as strictly as Rust does.
    let mut plugin_lines: Vec<String> = [
        "set-plugin 0 clap",
        "set-plugin 0 CLAP a",
        "set-plugin 0 lv2 a",
        "set-plugin 0 clap a b",
        "set-plugin 0 clap a\tb",
        "set-plugin 0 clap a\u{b}",
        "set-plugin 0 clap \u{c}a",
        "set-plugin 0 clap a\u{c}",
        "set-plugin 0 clap a\u{7f}",
        "set-plugin 0 clap \0",
        "set-plugin 0 clap é",
        "set-plugin 0 clap a\u{a0}b",
        "set-plugin 1_0 clap a",
        "set-plugin +1 clap a",
        "set-plugin 18446744073709551616 clap a",
        "remove-plugin",
        "remove-plugin 18446744073709551616",
        "set-plugin-state 0",
        "set-plugin-parameter 0 1",
        "set-plugin-parameter 0 1_0 2",
        "set-plugin-parameter 0 18446744073709551616 2",
        "set-plugin-parameter 0 1 18446744073709551616",
        "set-plugin-parameter 0 1 1.5",
        "set-plugin-parameter 0 1 -1",
        "set-plugin-parameter 0 ０ 1",
    ]
    .map(str::to_owned)
    .into();
    plugin_lines.push(format!("set-plugin 0 clap {}", "a".repeat(129)));
    plugin_lines.push(format!("set-plugin 0 clap {}", "é".repeat(64)));
    for wrong in [
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "g".repeat(64),
        "é".repeat(32),
        format!("+{}", "a".repeat(63)),
        format!("{} {}", "a".repeat(32), "a".repeat(32)),
    ] {
        plugin_lines.push(format!("set-plugin-state 0 {wrong}"));
        plugin_lines.push(format!("freeze-track 0 {wrong} 1 1 1"));
    }
    for numbers in [
        "1 1",
        "1 1 1 1",
        "18446744073709551616 1 1",
        "1 18446744073709551616 1",
        "1 1 18446744073709551616",
        "1 1_0 1",
    ] {
        plugin_lines.push(format!("freeze-track 0 {hash} {numbers}"));
    }
    let plugin_lines = plugin_lines.iter().map(String::as_str);
    // Neither trims a form feed or a vertical tab.
    let untrimmed = ["add-track\u{c}", "\u{c}add-track", "add-track\u{b}"];
    for line in invalid_lines
        .into_iter()
        .chain(plugin_lines)
        .chain(untrimmed)
    {
        assert_eq!(line.parse::<Edit>(), Err(UnrecognizedEdit), "{line:?}");
        let file = format!("{line}\n");
        assert_eq!(
            Document::load(&file),
            Err(LoadError::Unrecognized { line: 1 }),
            "{line:?}"
        );
        let output = run_model(&file);
        assert!(
            !output.status.success(),
            "model unexpectedly accepted {line:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    // Trailing tab is trimmed by both `Document::load` and `Main.lean`, while
    // `Edit::from_str` alone only splits on spaces.
    assert_eq!("add-track\t".parse::<Edit>(), Err(UnrecognizedEdit));
    let tab_doc = Document::load("add-track\t\n").unwrap();
    let tab_replies = model_replies_to("add-track\t\n");
    assert_eq!(
        tab_replies,
        vec![format!("ok {}", render(tab_doc.history()))]
    );

    // 3. Query requests (`micros` / `schedule`) are part of the trace format
    //    but are not project edits.
    for (line, expected_reply) in [("micros 0", "micros 0"), ("schedule 48000", "schedule ")] {
        assert_eq!(line.parse::<Edit>(), Err(UnrecognizedEdit), "{line:?}");
        let file = format!("{line}\n");
        assert_eq!(
            Document::load(&file),
            Err(LoadError::Unrecognized { line: 1 }),
            "{line:?}"
        );
        assert_eq!(model_replies_to(&file), vec![expected_reply], "{line:?}");
    }

    // 4. Inputs Lean's `String.toNat?` accepts that Rust's strict ASCII-digit
    //    `u64` parser rejects: numbers beyond `u64::MAX` (`18446744073709551616`)
    //    and underscore digit separators (`1_000`).
    for (line, expected_err) in [
        ("add-clip 0 0 18446744073709551616", "err unknown-track"),
        (
            "set-master-volume 18446744073709551616",
            "err invalid-volume",
        ),
        ("set-tempo 18446744073709551616 500000", "err out-of-range"),
        ("add-clip 0 1_000 240", "err unknown-track"),
    ] {
        assert_eq!(line.parse::<Edit>(), Err(UnrecognizedEdit), "{line:?}");
        let file = format!("{line}\n");
        assert_eq!(
            Document::load(&file),
            Err(LoadError::Unrecognized { line: 1 }),
            "{line:?}"
        );
        assert_eq!(model_replies_to(&file), vec![expected_err], "{line:?}");
    }

    // 5. Syntactically valid edits that fail semantically agree on the error.
    for (line, expected) in [
        ("undo", EditError::NothingToUndo),
        ("redo", EditError::NothingToRedo),
        ("delete-clip 0", EditError::UnknownClip),
        ("add-clip 0 0 0", EditError::EmptyClip),
        ("set-master-volume 2001", EditError::InvalidVolume),
    ] {
        assert!(line.parse::<Edit>().is_ok(), "{line:?}");
        let file = format!("{line}\n");
        assert_eq!(
            Document::load(&file),
            Err(LoadError::Rejected {
                line: 1,
                error: expected
            }),
            "{line:?}"
        );
        assert_eq!(
            model_replies_to(&file),
            vec![format!("err {}", error_name(expected))],
            "{line:?}"
        );
    }
}
