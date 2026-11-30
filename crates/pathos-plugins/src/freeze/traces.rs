//! Projects and random commands for the tests of what a track plays.

use pathos_core::{Command, ContentHash, Document, Edit, PluginFormat, PluginIdentifier, Project};
use proptest::prelude::*;
use proptest::sample::select;

/// The tracks of [`song`].
pub const TRACKS: u64 = 3;

/// Three tracks with a plugin. Each has a clip at tick 0 and one at tick
/// 3840, with notes on two keys.
pub fn song() -> Document {
    let mut song = Document::default();
    let mut edit = |line: String| song.edit(line.parse::<Edit>().unwrap()).unwrap();
    for track in 0..TRACKS {
        edit("add-track".to_owned());
        edit(format!("set-plugin {track} clap a"));
        for clip in [2 * track, 2 * track + 1] {
            edit(format!("add-clip {track} {} 1920", (clip % 2) * 3840));
            edit(format!("add-note {clip} 0 480 60 100"));
            edit(format!("add-note {clip} 960 480 61 100"));
        }
    }
    song
}

pub fn edits(document: &mut Document, lines: &[&str]) {
    for line in lines {
        let edit = line.parse::<Edit>().unwrap();
        document.edit(edit).unwrap_or_else(|error| {
            panic!("{line}: {error}");
        });
    }
}

pub fn hash(digit: &str) -> ContentHash {
    ContentHash::new(&digit.repeat(64)).unwrap()
}

/// `project` after the commands that it accepts. New clips get the next free
/// identifiers.
pub fn apply(project: &Project, commands: &[Command]) -> Project {
    let clips = project.clips().iter().map(|clip| clip.id + 1);
    let start = (project.clone(), clips.max().unwrap_or(0));
    let applied = commands.iter().fold(start, |(project, next), command| {
        let applied = project.apply(next, *command);
        applied.unwrap_or((project, next))
    });
    applied.0
}

/// `project` with a freeze of every track that has a plugin.
pub fn frozen(project: &Project) -> Project {
    let freezes = (0..project.track_count()).map(|track| Command::FreezeTrack {
        track,
        hash: hash("f"),
        frames: 1,
        rate: 48_000,
        channels: 2,
    });
    apply(project, &freezes.collect::<Vec<_>>())
}

/// A command whose numbers often fit [`song`], so that many are accepted and
/// many change nothing.
pub fn command() -> impl Strategy<Value = Command> {
    let track = || 0..TRACKS;
    let clip = || 0..8u64;
    let tick = || (0..24u64).prop_map(|step| step * 240);
    let tempo_tick = || select(vec![0, 1, 2, 480, 481, 960, 3840, 100_000]);
    let tempo = select(vec![1, 20_000, 333_333, 500_000, 2_000_000]);
    let hashes = || select(vec![hash("a"), hash("b")]);
    let pitch = || 60..63u64;
    let values = [0f64, -0f64, 0.5, f64::NAN].map(f64::to_bits).to_vec();
    let of_clips = prop_oneof![
        1 => Just(Command::AddTrack),
        3 => (track(), tick(), 1..9u64).prop_map(|(track, start, length)| Command::AddClip {
            track,
            start,
            length: length * 240,
        }),
        4 => (clip(), track(), tick())
            .prop_map(|(id, track, start)| Command::MoveClip { id, track, start }),
        4 => (clip(), tick()).prop_map(|(id, tick)| Command::SplitClip { id, tick }),
        1 => clip().prop_map(|id| Command::DeleteClip { id }),
        4 => (clip(), tick(), 1..3u64, pitch(), 100..102u64).prop_map(
            |(id, start, length, pitch, velocity)| Command::AddNote {
                id,
                start,
                length: length * 240,
                pitch,
                velocity,
            }
        ),
        3 => (clip(), tick(), pitch())
            .prop_map(|(id, start, pitch)| Command::RemoveNote { id, start, pitch }),
        3 => (tempo_tick(), tempo).prop_map(|(tick, us_per_quarter)| Command::SetTempo {
            tick,
            us_per_quarter,
        }),
        2 => tempo_tick().prop_map(|tick| Command::RemoveTempo { tick }),
    ];
    let of_plugins = prop_oneof![
        2 => (track(), select(vec![PluginFormat::Clap, PluginFormat::Vst3]), select(vec!["a", "b"]))
            .prop_map(|(track, format, identifier)| Command::SetPlugin {
                track,
                format,
                identifier: PluginIdentifier::new(identifier).unwrap(),
            }),
        1 => track().prop_map(|track| Command::RemovePlugin { track }),
        3 => (track(), hashes())
            .prop_map(|(track, state)| Command::SetPluginState { track, state }),
        4 => (track(), 0..2u64, select(values))
            .prop_map(|(track, id, value)| Command::SetPluginParameter { track, id, value }),
        1 => (track(), hashes()).prop_map(|(track, hash)| Command::FreezeTrack {
            track,
            hash,
            frames: 1,
            rate: 48_000,
            channels: 2,
        }),
    ];
    prop_oneof![5 => of_clips, 3 => of_plugins, 2 => mixer()]
}

/// A command that changes only the mixer.
pub fn mixer() -> impl Strategy<Value = Command> {
    let track = || 0..TRACKS;
    prop_oneof![
        (track(), 0..=2000u64)
            .prop_map(|(track, volume)| Command::SetTrackVolume { track, volume }),
        (track(), any::<bool>()).prop_map(|(track, muted)| Command::SetTrackMute { track, muted }),
        (track(), any::<bool>()).prop_map(|(track, solo)| Command::SetTrackSolo { track, solo }),
        (track(), 0..=200u64).prop_map(|(track, pan)| Command::SetTrackPan { track, pan }),
        (0..=2000u64).prop_map(|volume| Command::SetMasterVolume { volume }),
    ]
}
