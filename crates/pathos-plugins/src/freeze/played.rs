//! What decides how a frozen track sounds, to tell whether a freeze that has
//! finished still belongs to its track.

use pathos_core::{
    Clip, ContentHash, Note, Parameter, PluginFormat, PluginIdentifier, Project, TempoChange,
};

/// Everything that decides what the plugin of a track plays: the value of the
/// model's `Project.played`, for a track with a plugin. The core removes a
/// freeze when this changes, so a freeze of one value belongs to no other.
/// A new input of plugins must be in the model first, and then here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Played {
    tempo: Vec<TempoChange>,
    /// Each note starts at a tick of the song. They are ordered by start and
    /// pitch, so the order does not depend on the clips.
    notes: Vec<Note>,
    format: PluginFormat,
    identifier: PluginIdentifier,
    state: Option<ContentHash>,
    /// The values that were set after the state, ordered by identifier.
    parameters: Vec<Parameter>,
}

impl Played {
    /// What `track` plays, if it has a plugin.
    pub fn of(project: &Project, track: u64) -> Option<Self> {
        let plugin = project.plugin(track)?;
        let in_song = |clip: &Clip, note: &Note| Note {
            start: clip.start + note.start,
            ..*note
        };
        let clips = project.clips().iter().filter(|clip| clip.track == track);
        let mut notes: Vec<_> = clips
            .flat_map(|clip| project.notes(clip.id).map(|note| in_song(clip, note)))
            .collect();
        notes.sort_unstable_by_key(|note| (note.start, note.pitch));
        Some(Self {
            tempo: project.tempo().to_vec(),
            notes,
            format: plugin.format,
            identifier: plugin.identifier,
            state: plugin.state,
            parameters: project.parameters(track).copied().collect(),
        })
    }

    pub fn format(&self) -> PluginFormat {
        self.format
    }

    pub fn identifier(&self) -> &PluginIdentifier {
        &self.identifier
    }

    pub fn state(&self) -> Option<ContentHash> {
        self.state
    }

    pub fn parameters(&self) -> &[Parameter] {
        &self.parameters
    }
}
