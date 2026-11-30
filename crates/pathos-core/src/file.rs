//! Project files (ADR 19): the accepted edits of a history, one per line in the
//! model's trace format (`spec/Pathos/Trace.lean`).

use std::fmt;
use std::str::FromStr;

use crate::history::{Edit, History};
use crate::plugin::{AssetRef, ContentHash, PluginFormat, PluginIdentifier, Reference};
use crate::project::{Command, EditError};

impl fmt::Display for Edit {
    /// The edit as the model's trace format writes it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Edit::Undo => f.write_str("undo"),
            Edit::Redo => f.write_str("redo"),
            Edit::Apply(command) => match command {
                Command::AddTrack => f.write_str("add-track"),
                Command::AddClip {
                    track,
                    start,
                    length,
                } => write!(f, "add-clip {track} {start} {length}"),
                Command::MoveClip { id, track, start } => {
                    write!(f, "move-clip {id} {track} {start}")
                }
                Command::SplitClip { id, tick } => write!(f, "split-clip {id} {tick}"),
                Command::DeleteClip { id } => write!(f, "delete-clip {id}"),
                Command::SetTempo {
                    tick,
                    us_per_quarter,
                } => write!(f, "set-tempo {tick} {us_per_quarter}"),
                Command::RemoveTempo { tick } => write!(f, "remove-tempo {tick}"),
                Command::AddNote {
                    id,
                    start,
                    length,
                    pitch,
                    velocity,
                } => write!(f, "add-note {id} {start} {length} {pitch} {velocity}"),
                Command::RemoveNote { id, start, pitch } => {
                    write!(f, "remove-note {id} {start} {pitch}")
                }
                Command::SetTrackVolume { track, volume } => {
                    write!(f, "set-track-volume {track} {volume}")
                }
                Command::SetTrackMute { track, muted: true } => write!(f, "mute-track {track}"),
                Command::SetTrackMute {
                    track,
                    muted: false,
                } => write!(f, "unmute-track {track}"),
                Command::SetTrackSolo { track, solo: true } => write!(f, "solo-track {track}"),
                Command::SetTrackSolo { track, solo: false } => {
                    write!(f, "unsolo-track {track}")
                }
                Command::SetTrackPan { track, pan } => write!(f, "set-track-pan {track} {pan}"),
                Command::SetMasterVolume { volume } => write!(f, "set-master-volume {volume}"),
                Command::SetPlugin {
                    track,
                    format,
                    identifier,
                } => write!(f, "set-plugin {track} {format} {identifier}"),
                Command::RemovePlugin { track } => write!(f, "remove-plugin {track}"),
                Command::SetPluginState { track, state } => {
                    write!(f, "set-plugin-state {track} {state}")
                }
                Command::SetPluginParameter { track, id, value } => {
                    write!(f, "set-plugin-parameter {track} {id} {value}")
                }
                Command::FreezeTrack {
                    track,
                    hash,
                    frames,
                    rate,
                    channels,
                } => write!(f, "freeze-track {track} {hash} {frames} {rate} {channels}"),
            },
        }
    }
}

/// A line that is not an edit in the trace format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnrecognizedEdit;

impl fmt::Display for UnrecognizedEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not an edit")
    }
}

impl std::error::Error for UnrecognizedEdit {}

/// A number as the model reads one: decimal digits only, and below 2^64.
fn number(word: &str) -> Option<u64> {
    let digits = word.bytes().all(|byte| byte.is_ascii_digit());
    digits.then(|| word.parse().ok()).flatten()
}

/// The command on plugins that `words` name. A word that is not a token is
/// not recognized; a number out of the range of its rule is, and
/// `Project::apply` rejects the command.
fn plugin_command(words: &[&str]) -> Option<Command> {
    Some(match *words {
        ["set-plugin", track, format, identifier] => Command::SetPlugin {
            track: number(track)?,
            format: PluginFormat::new(format)?,
            identifier: PluginIdentifier::new(identifier)?,
        },
        ["remove-plugin", track] => Command::RemovePlugin {
            track: number(track)?,
        },
        ["set-plugin-state", track, state] => Command::SetPluginState {
            track: number(track)?,
            state: ContentHash::new(state)?,
        },
        ["set-plugin-parameter", track, id, value] => Command::SetPluginParameter {
            track: number(track)?,
            id: number(id)?,
            value: number(value)?,
        },
        ["freeze-track", track, hash, frames, rate, channels] => Command::FreezeTrack {
            track: number(track)?,
            hash: ContentHash::new(hash)?,
            frames: number(frames)?,
            rate: number(rate)?,
            channels: number(channels)?,
        },
        _ => return None,
    })
}

impl FromStr for Edit {
    type Err = UnrecognizedEdit;

    /// Parses an edit as the model does: words separated by spaces, numbers
    /// in decimal digits only.
    fn from_str(line: &str) -> Result<Self, Self::Err> {
        let words: Vec<&str> = line.split(' ').filter(|word| !word.is_empty()).collect();
        if let Some(command) = plugin_command(&words) {
            return Ok(Edit::Apply(command));
        }
        let (name, arguments) = words.split_first().ok_or(UnrecognizedEdit)?;
        let numbers: Vec<u64> = arguments
            .iter()
            .map(|word| number(word))
            .collect::<Option<_>>()
            .ok_or(UnrecognizedEdit)?;
        let command = match (*name, numbers.as_slice()) {
            ("undo", []) => return Ok(Edit::Undo),
            ("redo", []) => return Ok(Edit::Redo),
            ("add-track", []) => Command::AddTrack,
            ("add-clip", &[track, start, length]) => Command::AddClip {
                track,
                start,
                length,
            },
            ("move-clip", &[id, track, start]) => Command::MoveClip { id, track, start },
            ("split-clip", &[id, tick]) => Command::SplitClip { id, tick },
            ("delete-clip", &[id]) => Command::DeleteClip { id },
            ("set-tempo", &[tick, us_per_quarter]) => Command::SetTempo {
                tick,
                us_per_quarter,
            },
            ("remove-tempo", &[tick]) => Command::RemoveTempo { tick },
            ("add-note", &[id, start, length, pitch, velocity]) => Command::AddNote {
                id,
                start,
                length,
                pitch,
                velocity,
            },
            ("remove-note", &[id, start, pitch]) => Command::RemoveNote { id, start, pitch },
            ("set-track-volume", &[track, volume]) => Command::SetTrackVolume { track, volume },
            ("mute-track", &[track]) => Command::SetTrackMute { track, muted: true },
            ("unmute-track", &[track]) => Command::SetTrackMute {
                track,
                muted: false,
            },
            ("solo-track", &[track]) => Command::SetTrackSolo { track, solo: true },
            ("unsolo-track", &[track]) => Command::SetTrackSolo { track, solo: false },
            ("set-track-pan", &[track, pan]) => Command::SetTrackPan { track, pan },
            ("set-master-volume", &[volume]) => Command::SetMasterVolume { volume },
            _ => return Err(UnrecognizedEdit),
        };
        Ok(Edit::Apply(command))
    }
}

impl Edit {
    /// What the edit refers to beside the project file, if anything. A freeze
    /// with a number out of range refers to nothing, since it is never
    /// accepted.
    pub fn reference(&self) -> Option<Reference> {
        match *self {
            Edit::Apply(Command::FreezeTrack {
                hash,
                frames,
                rate,
                channels,
                ..
            }) => AssetRef::new(hash, frames, rate, channels).map(Reference::Asset),
            Edit::Apply(Command::SetPluginState { state, .. }) => Some(Reference::State(state)),
            Edit::Apply(_) | Edit::Undo | Edit::Redo => None,
        }
    }
}

/// A history with the accepted edits that built it, which is what a project
/// file stores. Every edit goes through [`Document::edit`], so replaying the
/// edits always gives the history back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Document {
    history: History,
    edits: Vec<Edit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// The line, counted from 1, is not an edit.
    Unrecognized { line: usize },
    /// The edit on the line, counted from 1, was rejected.
    Rejected { line: usize, error: EditError },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Unrecognized { line } => write!(f, "line {line}: not an edit"),
            LoadError::Rejected { line, error } => write!(f, "line {line}: {error}"),
        }
    }
}

impl std::error::Error for LoadError {}

impl Document {
    pub fn history(&self) -> &History {
        &self.history
    }

    /// The accepted edits, oldest first. They only ever grow, so their number
    /// tells whether a document changed since it was saved.
    pub fn edits(&self) -> &[Edit] {
        &self.edits
    }

    /// Applies `edit` to the history and records it if it is accepted.
    pub fn edit(&mut self, edit: Edit) -> Result<(), EditError> {
        self.history.edit(edit)?;
        self.edits.push(edit);
        Ok(())
    }

    /// The project file: each accepted edit on a line of its own.
    pub fn save(&self) -> String {
        self.edits.iter().map(|edit| format!("{edit}\n")).collect()
    }

    /// Replays a project file on an empty history. Fails on the first line
    /// that is not an accepted edit. It does not check what the file refers
    /// to; [`ProjectFile`] does it in two steps, with the check in between.
    pub fn load(file: &str) -> Result<Self, LoadError> {
        ProjectFile::parse(file)?.replay()
    }
}

/// The edits of a project file, each of which parsed, before any is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectFile {
    edits: Vec<Edit>,
}

impl ProjectFile {
    /// Parses every line. When one is not an edit, the error is that of the
    /// first line that is not an accepted edit, which can be an earlier one.
    /// A line is trimmed as the model trims it, which leaves a form feed,
    /// unlike `trim_ascii`.
    pub fn parse(file: &str) -> Result<Self, LoadError> {
        let mut edits = Vec::new();
        for (index, line) in file.lines().enumerate() {
            match line.trim_matches([' ', '\t', '\r', '\n']).parse() {
                Ok(edit) => edits.push(edit),
                Err(UnrecognizedEdit) => {
                    ProjectFile { edits }.replay()?;
                    return Err(LoadError::Unrecognized { line: index + 1 });
                }
            }
        }
        Ok(ProjectFile { edits })
    }

    /// The edits in order. Each counts for what the file
    /// [refers to](Edit::reference), also one that was undone, since a redo
    /// or a later undo can bring it back.
    pub fn edits(&self) -> &[Edit] {
        &self.edits
    }

    /// Applies the edits to an empty history. Fails on the first that is
    /// rejected.
    pub fn replay(self) -> Result<Document, LoadError> {
        let mut document = Document::default();
        for (index, edit) in self.edits.into_iter().enumerate() {
            document.edit(edit).map_err(|error| LoadError::Rejected {
                line: index + 1,
                error,
            })?;
        }
        Ok(document)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_file_is_an_empty_document() {
        assert_eq!(Document::load(""), Ok(Document::default()));
        assert_eq!(Document::default().save(), "");
    }

    #[test]
    fn a_saved_document_loads_with_its_counter_and_undo_history() {
        let mut document = Document::default();
        for edit in [
            Edit::Apply(Command::AddTrack),
            Edit::Apply(Command::AddClip {
                track: 0,
                start: 0,
                length: 240,
            }),
            Edit::Undo,
        ] {
            document.edit(edit).unwrap();
        }
        let file = document.save();
        assert_eq!(file, "add-track\nadd-clip 0 0 240\nundo\n");
        let mut loaded = Document::load(&file).unwrap();
        assert_eq!(loaded, document);
        loaded.edit(Edit::Redo).unwrap();
        assert_eq!(loaded.history().present().clips()[0].id, 0);
    }

    #[test]
    fn a_saved_document_keeps_plugins_and_their_freeze() {
        let hash = format!("{}e", "0".repeat(63));
        let file = format!(
            "add-track\n\
             set-plugin 0 vst3 org.example:synth/2\n\
             set-plugin-state 0 {hash}\n\
             set-plugin-parameter 0 4294967295 18446744073709551615\n\
             set-plugin-parameter 0 7 0\n\
             freeze-track 0 {hash} 4294967295 48000 2\n\
             remove-plugin 0\n\
             undo\n"
        );
        let document = Document::load(&file).unwrap();
        assert_eq!(document.save(), file);
        let project = document.history().present();
        let plugin = project.plugin(0).unwrap();
        assert_eq!(plugin.identifier.to_string(), "org.example:synth/2");
        assert_eq!(plugin.format, PluginFormat::Vst3);
        assert_eq!(plugin.state, ContentHash::new(&hash));
        let asset = plugin.freeze.unwrap();
        assert_eq!(asset.hash.to_string(), hash);
        assert_eq!(
            (asset.frames, asset.rate, asset.channels),
            (u32::MAX, 48_000, 2)
        );
        let parameters: Vec<(u32, u64)> = project
            .parameters(0)
            .map(|parameter| (parameter.id, parameter.value))
            .collect();
        assert_eq!(parameters, [(7, 0), (u32::MAX, u64::MAX)]);
    }

    #[test]
    fn a_rejected_edit_is_not_recorded() {
        let mut document = Document::default();
        assert_eq!(document.edit(Edit::Undo), Err(EditError::NothingToUndo));
        document.edit(Edit::Apply(Command::AddTrack)).unwrap();
        assert_eq!(document.edit(Edit::Redo), Err(EditError::NothingToRedo));
        assert_eq!(document.edits(), [Edit::Apply(Command::AddTrack)]);
        assert_eq!(document.save(), "add-track\n");
    }

    #[test]
    fn loading_fails_on_the_first_bad_line() {
        assert_eq!(
            Document::load("add-track\nadd-track 1\n"),
            Err(LoadError::Unrecognized { line: 2 })
        );
        assert_eq!(
            Document::load("add-track\n\nadd-track\n"),
            Err(LoadError::Unrecognized { line: 2 })
        );
        assert_eq!(
            Document::load("add-track\ndelete-clip 0\n"),
            Err(LoadError::Rejected {
                line: 2,
                error: EditError::UnknownClip
            })
        );
    }

    /// The first bad line is reported, whichever way it is bad, though every
    /// line is parsed before one is applied.
    #[test]
    fn parsing_reports_a_rejected_line_before_one_that_is_not_an_edit() {
        let rejected = LoadError::Rejected {
            line: 2,
            error: EditError::UnknownClip,
        };
        let both = "add-track\ndelete-clip 0\nplay\n";
        assert_eq!(ProjectFile::parse(both), Err(rejected));
        assert_eq!(Document::load(both), Err(rejected));
        assert_eq!(
            ProjectFile::parse("add-track\nplay\ndelete-clip 0\n"),
            Err(LoadError::Unrecognized { line: 2 })
        );
        // Without a line that is not an edit, only replaying rejects one.
        let file = ProjectFile::parse("add-track\ndelete-clip 0\n").unwrap();
        assert_eq!(file.edits().len(), 2);
        assert_eq!(file.replay(), Err(rejected));
    }

    #[test]
    fn every_edit_counts_for_what_a_file_refers_to() {
        let hash = |digit: &str| ContentHash::new(&digit.repeat(64)).unwrap();
        let (a, b, c) = (hash("a"), hash("b"), hash("c"));
        let file = ProjectFile::parse(&format!(
            "add-track\n\
             set-plugin 0 clap synth\n\
             set-plugin-state 0 {a}\n\
             freeze-track 0 {b} 10 48000 2\n\
             undo\n\
             freeze-track 0 {b} 11 44100 1\n\
             freeze-track 0 {c} 0 48000 2\n\
             freeze-track 0 {c} 10 48000 3\n"
        ))
        .unwrap();
        let references: Vec<Reference> = file.edits().iter().filter_map(Edit::reference).collect();
        let asset = |frames, rate, channels| {
            Reference::Asset(AssetRef {
                hash: b,
                frames,
                rate,
                channels,
            })
        };
        assert_eq!(
            references,
            [
                Reference::State(a),
                asset(10, 48_000, 2),
                asset(11, 44_100, 1)
            ]
        );
    }

    #[test]
    fn a_load_error_names_its_line() {
        assert_eq!(
            LoadError::Unrecognized { line: 2 }.to_string(),
            "line 2: not an edit"
        );
        assert_eq!(
            LoadError::Rejected {
                line: 3,
                error: EditError::UnknownClip
            }
            .to_string(),
            "line 3: no such clip"
        );
        assert_eq!(UnrecognizedEdit.to_string(), "not an edit");
    }

    #[test]
    fn lines_parse_as_the_model_parses_them() {
        assert_eq!(
            "  add-clip 0  480 240\r".trim_ascii().parse(),
            Ok(Edit::Apply(Command::AddClip {
                track: 0,
                start: 480,
                length: 240
            }))
        );
        for line in [
            "",
            "   ",
            "\t",
            "add-clip 0 +1 2",
            "add-clip 0 -1 2",
            "add-clip 0 1",
            "add-clip\t0 1 2",
            "add-track\t",
            "Add-track",
            "undo 1",
            "micros 0",
            "schedule 48000",
            "add-clip 0 0 18446744073709551616",
        ] {
            assert_eq!(line.parse::<Edit>(), Err(UnrecognizedEdit), "{line:?}");
        }
    }
}
