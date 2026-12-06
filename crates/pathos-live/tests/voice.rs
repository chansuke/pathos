//! What a live run is sent when its track's voice changes, for generated
//! voices and every kind of change of their settings (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::collections::{BTreeMap, BTreeSet};

use pathos_core::{Command, ContentHash, Parameter, PluginFormat, PluginIdentifier, Project};
use pathos_live::voice::{Sync, Voice, sync};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;

fn hash(seed: u8) -> ContentHash {
    ContentHash::from_bytes([seed; 32])
}

fn value(step: u8) -> u64 {
    (f64::from(step) / 2.0).to_bits()
}

fn voice_with(
    format: PluginFormat,
    name: &str,
    state: Option<u8>,
    values: &BTreeMap<u32, u8>,
) -> Voice {
    Voice {
        format,
        identifier: PluginIdentifier::new(name).unwrap(),
        state: state.map(hash),
        parameters: values
            .iter()
            .map(|(&id, &step)| Parameter {
                id,
                value: value(step),
            })
            .collect(),
    }
}

/// Few plugins, states, ids and values, so that two voices often share them.
fn voice() -> impl Strategy<Value = Voice> {
    (
        prop_oneof![Just(PluginFormat::Clap), Just(PluginFormat::Vst3)],
        prop::sample::select(vec!["synth", "piano"]),
        prop::option::of(0u8..2),
        prop::collection::btree_map(0u32..4, 0u8..3, 0..4),
    )
        .prop_map(|(format, name, state, values)| voice_with(format, name, state, &values))
}

/// The values of `voice` by id.
fn values(voice: &Voice) -> BTreeMap<u32, u64> {
    voice.parameters.iter().map(|p| (p.id, p.value)).collect()
}

/// `has` after the edits of a user: some values set, added or removed, and
/// sometimes another state.
fn edited(has: Voice) -> impl Strategy<Value = Voice> {
    (
        prop::option::weighted(0.2, prop::option::of(0u8..2)),
        prop::collection::vec((0u32..4, prop::option::of(0u8..3)), 0..4),
    )
        .prop_map(move |(state, edits)| {
            let mut values = values(&has);
            for (id, step) in edits {
                match step {
                    Some(step) => values.insert(id, value(step)),
                    None => values.remove(&id),
                };
            }
            Voice {
                state: state.map_or(has.state, |state| state.map(hash)),
                parameters: values
                    .into_iter()
                    .map(|(id, value)| Parameter { id, value })
                    .collect(),
                ..has.clone()
            }
        })
}

/// A voice that a run has, and the voice of its track after a change: none,
/// another one, the same, or the same after edits.
fn change() -> impl Strategy<Value = (Voice, Option<Voice>)> {
    voice().prop_flat_map(|has| {
        let wants = prop_oneof![
            1 => Just(None),
            2 => voice().prop_map(Some),
            1 => Just(Some(has.clone())),
            6 => edited(has.clone()).prop_map(Some),
        ];
        (Just(has), wants)
    })
}

proptest! {
    #[test]
    fn a_run_is_sent_exactly_what_its_track_plays_now((has, wants) in change()) {
        let same_plugin = wants
            .as_ref()
            .is_some_and(|w| (w.format, w.identifier) == (has.format, has.identifier));
        let how = sync(&has, wants.as_ref());
        prop_assert_eq!(how == Sync::Stop, !same_plugin, "{:?}", how);
        let Some(wants) = wants.filter(|_| same_plugin) else {
            return Ok(());
        };
        let (old, new) = (values(&has), values(&wants));
        let kept = old.keys().all(|id| new.contains_key(id));
        match how {
            Sync::Nothing => prop_assert_eq!(&has, &wants),
            Sync::Change(sent) => {
                prop_assert!(has.state == wants.state && kept);
                prop_assert!(!sent.is_empty());
                let ids: Vec<_> = sent.iter().map(|(id, _)| *id).collect();
                prop_assert!(ids.is_sorted_by(|a, b| a < b), "{:?}", ids);
                let mut after = old;
                after.extend(sent.iter().map(|&(id, value)| (id, value.to_bits())));
                prop_assert_eq!(after, new, "the values sent do not give the voice");
            }
            Sync::Reload => {
                prop_assert_ne!(&has, &wants);
                prop_assert!(
                    has.state != wants.state || !kept,
                    "a reload where setting values was enough"
                );
            }
            Sync::Stop => unreachable!("the plugin is the same"),
        }
    }
}

#[test]
fn the_generator_reaches_every_kind_of_change() {
    let mut runner = TestRunner::deterministic();
    let strategy = change();
    let mut reached = BTreeSet::new();
    for _ in 0..2000 {
        let (has, wants) = strategy.new_tree(&mut runner).unwrap().current();
        let kind = match sync(&has, wants.as_ref()) {
            Sync::Nothing => "nothing",
            Sync::Change(_) => "change",
            Sync::Reload if has.state != wants.as_ref().unwrap().state => "reload a state",
            Sync::Reload => "reload without a value",
            Sync::Stop if wants.is_none() => "stop without a plugin",
            Sync::Stop => "stop for another plugin",
        };
        reached.insert(kind);
    }
    assert_eq!(reached.len(), 6, "{reached:?}");
}

#[test]
fn a_change_sends_the_values_as_floats() {
    let has = voice_with(
        PluginFormat::Clap,
        "synth",
        Some(0),
        &BTreeMap::from([(1, 0)]),
    );
    let wants = voice_with(
        PluginFormat::Clap,
        "synth",
        Some(0),
        &BTreeMap::from([(1, 1), (3, 2)]),
    );
    assert_eq!(
        sync(&has, Some(&wants)),
        Sync::Change(vec![(1, 0.5), (3, 1.0)])
    );
}

fn apply(commands: impl IntoIterator<Item = Command>) -> Project {
    commands
        .into_iter()
        .fold((Project::default(), 0), |(project, next), command| {
            project.apply(next, command).unwrap()
        })
        .0
}

#[test]
fn a_voice_is_the_plugin_its_state_and_the_values_set_after_it() {
    let synth = PluginIdentifier::new("synth").unwrap();
    let project = apply([
        Command::AddTrack,
        Command::AddTrack,
        Command::SetPlugin {
            track: 1,
            format: PluginFormat::Clap,
            identifier: synth,
        },
        Command::SetPluginParameter {
            track: 1,
            id: 9,
            value: value(1),
        },
        Command::SetPluginState {
            track: 1,
            state: hash(4),
        },
        Command::SetPluginParameter {
            track: 1,
            id: 7,
            value: value(2),
        },
        Command::SetPluginParameter {
            track: 1,
            id: 2,
            value: value(1),
        },
    ]);
    assert_eq!(Voice::of(&project, 0), None);
    assert_eq!(Voice::of(&project, 2), None);
    assert_eq!(
        Voice::of(&project, 1),
        Some(voice_with(
            PluginFormat::Clap,
            "synth",
            Some(4),
            &BTreeMap::from([(2, 1), (7, 2)]),
        ))
    );
}
