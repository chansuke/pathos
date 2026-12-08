//! The settings of a track's plugin, and what a live run of it needs when
//! they change.

use pathos_core::{ContentHash, Parameter, PluginFormat, PluginIdentifier, Project};

/// What the project says that a track's plugin plays, apart from the notes
/// and the song: the plugin and its settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Voice {
    pub format: PluginFormat,
    pub identifier: PluginIdentifier,
    pub state: Option<ContentHash>,
    /// The values set after the state, ordered by id, one for each id.
    pub parameters: Vec<Parameter>,
}

impl Voice {
    /// The voice of `track`'s plugin, if it has one.
    pub fn of(project: &Project, track: u64) -> Option<Self> {
        let plugin = project.plugin(track)?;
        Some(Voice {
            format: plugin.format,
            identifier: plugin.identifier,
            state: plugin.state,
            parameters: project.parameters(track).copied().collect(),
        })
    }

    /// Sets parameter `id` to the bits `value`, as the project would.
    /// Returns whether the voice changed.
    pub(crate) fn set(&mut self, id: u32, value: u64) -> bool {
        let parameters = &mut self.parameters;
        match parameters.binary_search_by_key(&id, |parameter| parameter.id) {
            Ok(at) if parameters[at].value == value => return false,
            Ok(at) => parameters[at].value = value,
            Err(at) => parameters.insert(at, Parameter { id, value }),
        }
        true
    }
}

/// What a run that plays one voice needs to play another.
#[derive(Clone, Debug, PartialEq)]
pub enum Sync {
    Nothing,
    /// Set these values, ordered by id. The state stays, and so do the
    /// values that are not named.
    Change(Vec<(u32, f64)>),
    /// Load the state again, or the one the plugin had at its start if there
    /// is none, then every value.
    Reload,
    /// The track has another plugin or none, so the run ends.
    Stop,
}

/// What a run that plays `has` needs to play `wants`, the project's voice of
/// its track. A value cannot be taken back by setting the others, so a
/// change that removes one reloads the whole voice.
pub fn sync(has: &Voice, wants: Option<&Voice>) -> Sync {
    let Some(wants) =
        wants.filter(|wants| (wants.format, wants.identifier) == (has.format, has.identifier))
    else {
        return Sync::Stop;
    };
    if wants == has {
        return Sync::Nothing;
    }
    let kept = |old: &Parameter| wants.parameters.iter().any(|new| new.id == old.id);
    if wants.state != has.state || !has.parameters.iter().all(kept) {
        return Sync::Reload;
    }
    let changed = wants
        .parameters
        .iter()
        .filter(|new| !has.parameters.contains(new))
        .map(|new| (new.id, f64::from_bits(new.value)));
    Sync::Change(changed.collect())
}
