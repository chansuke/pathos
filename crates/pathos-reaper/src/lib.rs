//! The comparison of pathos with REAPER (ADR 7, ADR 33): a project converted
//! into a REAPER project, whose tracks play a JSFX copy of the built-in
//! instrument (ADR 15) or the audio that they are frozen to (ADR 41).

use std::fmt;
use std::num::NonZeroU32;

use pathos_core::{AssetRef, CENTER_PAN, Clip, PPQ, Project, Tick, UNITY_VOLUME};
use pathos_render::FREQUENCIES;

/// The file name of the instrument that sounds like pathos's.
pub const INSTRUMENT: &str = "pathos-instrument.jsfx";

/// The file name of the instrument that outputs an impulse at each note-on and
/// note-off.
pub const IMPULSES: &str = "pathos-impulses.jsfx";

/// The directory, next to the project file, and the name of the rendered WAV
/// file, without its extension.
pub const RENDER_DIRECTORY: &str = "render";
pub const RENDER_NAME: &str = "render";

/// What the tracks of a converted project play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// The sound of the project, as pathos renders it.
    Mix,
    /// An impulse of 1 on the left channel at each note-on and on the right at
    /// each note-off, with every gain at unity. A track with a plugin has no
    /// instrument that plays its notes, so it has none of them.
    Position,
}

/// The source of the instrument file `name`, one of [`INSTRUMENT`] and
/// [`IMPULSES`], with pathos's frequency table.
pub fn instrument(name: &str) -> String {
    let impulses = u8::from(name == IMPULSES);
    let mut table = String::new();
    for (pitch, frequency) in FREQUENCIES.iter().enumerate() {
        // Every f32 is exact as an f64, and Debug prints an f64 so that it
        // reads back to the same value.
        push_line(
            &mut table,
            format_args!("freq[{pitch}] = {:?};", f64::from(*frequency)),
        );
    }
    include_str!("instrument.jsfx")
        .replace("IMPULSES", &impulses.to_string())
        .replace("//FREQUENCIES\n", &table)
}

/// The exact time of `tick` in microseconds times [`PPQ`].
fn time(project: &Project, tick: Tick) -> u128 {
    let tempo = project.tempo();
    let mut time = 0;
    let mut current = tempo[0];
    for &change in &tempo[1..] {
        if change.tick > tick {
            break;
        }
        time += u128::from(change.tick - current.tick) * u128::from(current.us_per_quarter);
        current = change;
    }
    time + u128::from(tick - current.tick) * u128::from(current.us_per_quarter)
}

/// The seconds from tick `from` to tick `to`, rounded once.
fn seconds(project: &Project, from: Tick, to: Tick) -> f64 {
    (time(project, to) - time(project, from)) as f64 / (PPQ as f64 * 1e6)
}

fn bpm(us_per_quarter: u64) -> f64 {
    60e6 / us_per_quarter as f64
}

/// A REAPER project of `project` that renders its first `frames` frames at
/// `rate` into [`RENDER_DIRECTORY`]/[`RENDER_NAME`]`.wav`, next to the project
/// file, as 32-bit floats. `file` gives the path of the WAV file of an asset,
/// relative to the project file or absolute.
///
/// REAPER converts an asset at another rate than `rate` with its own
/// resampler, which gives other samples than pathos (ADR 33).
pub fn convert(
    project: &Project,
    rate: NonZeroU32,
    frames: u64,
    layer: Layer,
    file: impl Fn(&AssetRef) -> String,
) -> String {
    let rate = rate.get();
    let length = frames as f64 / f64::from(rate);
    let mut out = String::new();
    // Rust writes a float in the fewest decimal digits that read back to it,
    // without an exponent.
    push_line(&mut out, format_args!("<REAPER_PROJECT 0.1 \"7.86\" 0"));
    push_line(&mut out, format_args!("  SAMPLERATE {rate} 1 0"));
    push_line(
        &mut out,
        format_args!("  TEMPO {} 4 4", bpm(project.tempo()[0].us_per_quarter)),
    );
    // A pan of 0 dB at the center: a linear balance, as pathos pans (ADR 21).
    push_line(&mut out, format_args!("  PANLAW 1"));
    push_line(
        &mut out,
        format_args!("  RENDER_FILE \"{RENDER_DIRECTORY}\""),
    );
    push_line(&mut out, format_args!("  RENDER_PATTERN \"{RENDER_NAME}\""));
    push_line(&mut out, format_args!("  RENDER_FMT 0 2 {rate}"));
    // A time range from 0 to `length`, with no tail.
    push_line(&mut out, format_args!("  RENDER_RANGE 0 0 {length} 0 0"));
    push_line(&mut out, format_args!("  RENDER_DITHER 0"));
    push_line(&mut out, format_args!("  RENDER_NORMALIZE 0 0 0"));
    push_line(&mut out, format_args!("  RENDER_STEMS 0"));
    // WAV of 32-bit floats.
    push_line(
        &mut out,
        format_args!("  <RENDER_CFG\n    ZXZhdyAAAQ==\n  >"),
    );
    let master = match layer {
        Layer::Mix => f64::from(project.master_volume()) / f64::from(UNITY_VOLUME),
        Layer::Position => 1.0,
    };
    push_line(&mut out, format_args!("  MASTER_VOLUME {master} 0 -1 -1 1"));
    push_line(
        &mut out,
        format_args!("  <TEMPOENVEX\n    ACT 1 -1\n    DEFSHAPE 1 -1 -1"),
    );
    for change in project.tempo() {
        let time = seconds(project, 0, change.tick);
        let bpm = bpm(change.us_per_quarter);
        // Shape 1 holds the tempo until the next point.
        push_line(&mut out, format_args!("    PT {time} {bpm} 1"));
    }
    push_line(&mut out, format_args!("  >"));
    let instrument = match layer {
        Layer::Mix => INSTRUMENT,
        Layer::Position => IMPULSES,
    };
    for index in 0..project.track_count() {
        let track = project.track(index).unwrap_or_default();
        let (volume, pan) = match layer {
            Layer::Mix => (
                f64::from(track.volume) / f64::from(UNITY_VOLUME),
                (f64::from(track.pan) - f64::from(CENTER_PAN)) / f64::from(CENTER_PAN),
            ),
            Layer::Position => (1.0, 0.0),
        };
        push_line(&mut out, format_args!("  <TRACK"));
        push_line(&mut out, format_args!("    VOLPAN {volume} {pan} -1 -1 1"));
        push_line(
            &mut out,
            format_args!(
                "    MUTESOLO {} {} 0",
                u8::from(track.muted),
                u8::from(track.solo)
            ),
        );
        // REAPER plays a muted track that is soloed, which pathos does not
        // (ADR 21), so such a track keeps its solo but loses what it plays.
        let silent = track.muted && track.solo;
        if let Some(plugin) = project.plugin(index) {
            if let (Some(asset), Layer::Mix, false) = (&plugin.freeze, layer, silent) {
                audio_item(&mut out, asset, &file(asset));
            }
            push_line(&mut out, format_args!("  >"));
            continue;
        }
        push_line(
            &mut out,
            format_args!("    <FXCHAIN\n      <JS {instrument} \"\"\n      >\n    >"),
        );
        let clips: Vec<_> = project
            .clips()
            .iter()
            .filter(|clip| clip.track == index && !silent)
            .collect();
        if let Some(end) = clips.iter().map(|clip| clip.stop()).max() {
            item(&mut out, project, &clips, end);
        }
        push_line(&mut out, format_args!("  >"));
    }
    push_line(&mut out, format_args!(">"));
    out
}

/// One MIDI item from the start to `end` with the notes of `clips`. REAPER
/// puts an item's start at a whole sample and its notes from there, so an item
/// that started between samples could move its notes by a sample; from the
/// start, each note lies at its own nearest sample (ADR 32).
fn item(out: &mut String, project: &Project, clips: &[&Clip], end: Tick) {
    push_line(out, format_args!("    <ITEM"));
    push_line(out, format_args!("      POSITION 0"));
    push_line(
        out,
        format_args!("      LENGTH {}", seconds(project, 0, end)),
    );
    push_line(out, format_args!("      <SOURCE MIDI"));
    push_line(out, format_args!("        HASDATA 1 {PPQ} QN"));
    // A note-off sorts before a note-on on the same tick.
    let mut events: Vec<(Tick, bool, u8, u8)> = Vec::new();
    for clip in clips {
        for note in project.notes(clip.id) {
            let start = clip.start + note.start;
            events.push((start, true, note.pitch, note.velocity));
            events.push((start + note.length, false, note.pitch, 0));
        }
    }
    events.sort_unstable();
    let mut at = 0;
    for (tick, on, pitch, velocity) in events {
        let status = if on { 0x90 } else { 0x80 };
        let delta = tick - at;
        push_line(
            out,
            format_args!("        E {delta} {status:02x} {pitch:02x} {velocity:02x}"),
        );
        at = tick;
    }
    // All notes off at the end of the item, as REAPER ends a MIDI item.
    push_line(out, format_args!("        E {} b0 7b 00", end - at));
    push_line(out, format_args!("      >\n    >"));
}

/// One item that plays all of `file`, the audio of `asset`, from the start of
/// the project, once and as it is: at its own gain and speed, without fades.
fn audio_item(out: &mut String, asset: &AssetRef, file: &str) {
    let length = f64::from(asset.frames) / f64::from(asset.rate);
    push_line(out, format_args!("    <ITEM"));
    push_line(out, format_args!("      POSITION 0"));
    push_line(out, format_args!("      LENGTH {length}"));
    push_line(out, format_args!("      LOOP 0"));
    push_line(out, format_args!("      FADEIN 1 0 0 1 0 0 0"));
    push_line(out, format_args!("      FADEOUT 1 0 0 1 0 0 0"));
    push_line(out, format_args!("      VOLPAN 1 0 1 -1"));
    push_line(out, format_args!("      SOFFS 0"));
    push_line(out, format_args!("      PLAYRATE 1 1 0 -1 0 0.0025"));
    push_line(out, format_args!("      CHANMODE 0"));
    push_line(
        out,
        format_args!("      <SOURCE WAVE\n        FILE \"{file}\"\n      >"),
    );
    push_line(out, format_args!("    >"));
}

/// Appends `text` and a newline to `out`. Formatting into a `String` cannot
/// fail, so this returns nothing to unwrap.
fn push_line(out: &mut String, text: fmt::Arguments<'_>) {
    out.push_str(&text.to_string());
    out.push('\n');
}
