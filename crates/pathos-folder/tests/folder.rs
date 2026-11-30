//! What a project refers to, in the folder beside it (ADR 40, ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroU32;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use pathos_assets::{Asset, AssetFolder, AssetProblem, Channels, PluginState, StateProblem};
use pathos_core::{AssetRef, Command, ContentHash, Document, Edit, Reference};
use pathos_folder::{
    FolderError, check, copy, freeze, load_assets, load_audio, load_state, set_state,
};
use pathos_render::{Assets, Audio, AudioError, AudioProblem, Samples};

/// A directory of its own for each test, removed when it is dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("pathos-folder-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        Scratch(directory)
    }

    fn folder(&self, project: &str) -> AssetFolder {
        AssetFolder::beside(&self.0.join(project)).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Each file of a folder with its bytes, or none without the folder.
fn files(folder: &AssetFolder) -> BTreeMap<PathBuf, Vec<u8>> {
    let Ok(entries) = fs::read_dir(folder.path()) else {
        return BTreeMap::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .map(|path| {
            (
                PathBuf::from(path.file_name().unwrap()),
                fs::read(&path).unwrap(),
            )
        })
        .collect()
}

fn rate(rate: u32) -> NonZeroU32 {
    NonZeroU32::new(rate).unwrap()
}

fn stereo() -> Asset {
    Asset::new(rate(44_100), Channels::Stereo, vec![0.5, -0.5, 1.5, 0.25]).unwrap()
}

fn mono() -> Asset {
    Asset::new(rate(48_000), Channels::Mono, vec![0.5, -0.5, 1.5]).unwrap()
}

fn state(bytes: &[u8]) -> PluginState {
    PluginState::new(bytes.to_vec()).unwrap()
}

fn reference(command: Command) -> Reference {
    Edit::Apply(command).reference().unwrap()
}

fn state_hash(state: &PluginState) -> ContentHash {
    match reference(set_state(0, state)) {
        Reference::State(hash) => hash,
        other => panic!("{other:?}"),
    }
}

fn asset_ref(asset: &Asset) -> AssetRef {
    match reference(freeze(0, asset)) {
        Reference::Asset(asset) => asset,
        other => panic!("{other:?}"),
    }
}

/// The two assets and two states that the tests refer to, some of them twice.
fn references() -> Vec<Reference> {
    vec![
        reference(set_state(1, &state(b"one"))),
        reference(freeze(0, &stereo())),
        reference(freeze(1, &mono())),
        reference(freeze(2, &stereo())),
        reference(set_state(0, &state(b"two"))),
        reference(set_state(2, &state(b"one"))),
    ]
}

/// A folder with all that [`references`] refers to.
fn store_all(folder: &AssetFolder) {
    for asset in [stereo(), mono()] {
        folder.store(&asset).unwrap();
    }
    for bytes in [b"one", b"two"] {
        folder.store_state(&state(bytes)).unwrap();
    }
}

/// `reference` to `asset` with other numbers.
fn stating(asset: &Asset, frames: u64, rate: u64, channels: u64) -> Reference {
    let Command::FreezeTrack { track, hash, .. } = freeze(0, asset) else {
        panic!("not a freeze");
    };
    reference(Command::FreezeTrack {
        track,
        hash,
        frames,
        rate,
        channels,
    })
}

/// A command names an asset by the id of its file and states its numbers,
/// and a state by the id of its file.
#[test]
fn a_command_names_the_file_and_states_the_numbers() {
    assert_eq!(
        Edit::Apply(freeze(3, &stereo())).to_string(),
        format!("freeze-track 3 {} 2 44100 2", stereo().id())
    );
    assert_eq!(
        Edit::Apply(freeze(0, &mono())).to_string(),
        format!("freeze-track 0 {} 3 48000 1", mono().id())
    );
    assert_eq!(
        Edit::Apply(set_state(2, &state(b"one"))).to_string(),
        format!("set-plugin-state 2 {}", state(b"one").id())
    );
}

#[test]
fn right_references_pass_and_none_need_no_folder() {
    let scratch = Scratch::new("right");
    let folder = scratch.folder("song");
    check(None, &[]).unwrap();
    check(Some(&folder), &[]).unwrap();
    copy(None, &folder, &[]).unwrap();
    copy(Some(&scratch.folder("other")), &folder, &[]).unwrap();
    assert!(!folder.path().exists());
    store_all(&folder);
    let before = files(&folder);
    check(Some(&folder), &references()).unwrap();
    assert_eq!(files(&folder), before);
}

#[test]
fn a_project_that_was_never_saved_can_refer_to_nothing() {
    let scratch = Scratch::new("unsaved");
    let to = scratch.folder("song");
    let one = [reference(set_state(0, &state(b"one")))];
    for error in [
        check(None, &one).unwrap_err(),
        check(None, &references()).unwrap_err(),
        copy(None, &to, &one).unwrap_err(),
        load_audio(None, &asset_ref(&mono())).unwrap_err(),
    ] {
        assert!(matches!(error, FolderError::Unsaved));
        assert_eq!(
            error.to_string(),
            "save the project first: its assets and plugin states are kept beside its file"
        );
    }
    assert!(!to.path().exists());
}

/// Every problem names the asset or the state. Neither checking nor copying
/// changes anything, and no folder is made for the copy.
#[test]
fn a_problem_names_what_is_wrong_and_nothing_changes() {
    let scratch = Scratch::new("problems");
    let (from, to) = (scratch.folder("from"), scratch.folder("to"));
    store_all(&from);
    let problem = |references: &[Reference]| {
        let before = files(&from);
        let error = check(Some(&from), references).unwrap_err();
        let copied = copy(Some(&from), &to, references).unwrap_err();
        assert_eq!(copied.to_string(), error.to_string());
        assert_eq!(files(&from), before);
        assert!(!to.path().exists());
        error
    };
    let with = |extra: Reference| [references(), vec![extra]].concat();

    // Each wrong number, also where the other references to the same asset
    // state the right one, and whichever of them comes first.
    for (wrong, message) in [
        (
            stating(&stereo(), 3, 44_100, 2),
            "it has 2 frames and not 3",
        ),
        (
            stating(&stereo(), 2, 48_000, 2),
            "its sample rate is 44100 Hz and not 48000 Hz",
        ),
        (
            stating(&stereo(), 2, 44_100, 1),
            "its number of channels is 2 and not 1",
        ),
    ] {
        let message = format!("asset {}: {message}", stereo().id());
        let reversed: Vec<_> = with(wrong).into_iter().rev().collect();
        for references in [vec![wrong], with(wrong), reversed] {
            assert_eq!(problem(&references).to_string(), message);
        }
    }

    let absent = state(b"three");
    let error = problem(&with(reference(set_state(0, &absent))));
    assert!(matches!(
        &error,
        FolderError::State(error)
            if error.id == absent.id() && matches!(error.problem, StateProblem::Missing)
    ));
    assert_eq!(
        error.to_string(),
        format!("plugin state {}: its file is missing", absent.id())
    );

    let file = from.state_file(state(b"two").id());
    fs::write(&file, b"tw0").unwrap();
    assert_eq!(
        problem(&references()).to_string(),
        format!(
            "plugin state {}: its file holds another state",
            state(b"two").id()
        )
    );
    from.store_state(&state(b"two")).unwrap();

    let file = from.file(mono().id());
    let mut bytes = fs::read(&file).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&file, &bytes).unwrap();
    let error = problem(&references());
    assert!(matches!(
        &error,
        FolderError::Asset(error)
            if error.id == mono().id() && matches!(error.problem, AssetProblem::Changed)
    ));
    fs::remove_file(&file).unwrap();
    assert_eq!(
        problem(&references()).to_string(),
        format!("asset {}: its file is missing", mono().id())
    );
}

/// A copy has everything, keeps what the other folder has, also a right file
/// as it is, and repairs a damaged one.
#[test]
fn a_copy_adds_what_is_missing_and_repairs_what_is_damaged() {
    let scratch = Scratch::new("copy");
    let (from, to) = (scratch.folder("from"), scratch.folder("to"));
    store_all(&from);
    let all = files(&from);
    assert_eq!(all.len(), 4);
    copy(Some(&from), &to, &references()).unwrap();
    assert_eq!(files(&to), all);

    let kept = scratch.folder("kept");
    let others = Asset::new(rate(8_000), Channels::Mono, vec![0.125]).unwrap();
    kept.store(&others).unwrap();
    kept.store_state(&state(b"other")).unwrap();
    kept.store(&stereo()).unwrap();
    kept.store_state(&state(b"one")).unwrap();
    let right = [
        kept.file(stereo().id()),
        kept.state_file(state(b"one").id()),
    ];
    let inodes = || {
        right
            .each_ref()
            .map(|path| fs::metadata(path).unwrap().ino())
    };
    let before = inodes();
    fs::write(kept.file(mono().id()), b"RIFF").unwrap();
    fs::write(kept.state_file(state(b"two").id()), b"").unwrap();
    let mut expected = all.clone();
    for (path, bytes) in files(&kept) {
        expected.entry(path).or_insert(bytes);
    }
    assert_eq!(expected.len(), 6);
    copy(Some(&from), &kept, &references()).unwrap();
    assert_eq!(files(&kept), expected);
    assert_eq!(inodes(), before);
    assert_eq!(files(&from), all);

    // A folder copied to itself stays as it is.
    copy(Some(&from), &from, &references()).unwrap();
    assert_eq!(files(&from), all);
}

/// A copy that stops half-way leaves whole files only, and can be repeated.
/// A file that cannot be read is kept.
#[test]
fn a_copy_that_fails_half_way_leaves_no_part_of_a_file() {
    let scratch = Scratch::new("half");
    let from = scratch.folder("from");
    store_all(&from);
    let all = files(&from);
    let blocks = [
        ("asset", mono().id().to_string(), "wav"),
        ("plugin state", state(b"two").id().to_string(), "state"),
    ];
    for (index, (kind, id, extension)) in blocks.into_iter().enumerate() {
        let to = scratch.folder(&format!("to-{index}"));
        // Something in the way of one file, which is not a file.
        let name = format!("{id}.{extension}");
        let block = to.path().join(&name);
        fs::create_dir_all(&block).unwrap();
        let error = copy(Some(&from), &to, &references()).unwrap_err();
        assert!(matches!(error, FolderError::Copy { .. }));
        let start = format!("{kind} {id}: it cannot be copied: ");
        assert!(error.to_string().starts_with(&start), "{error}");
        assert!(block.is_dir());
        fs::remove_dir(&block).unwrap();
        let left = files(&to);
        assert!(!left.contains_key(Path::new(&name)));
        assert!(
            left.iter()
                .all(|(path, bytes)| all.get(path) == Some(bytes))
        );
        copy(Some(&from), &to, &references()).unwrap();
        assert_eq!(files(&to), all);
    }

    // Nothing can be written.
    let to = scratch.folder("full");
    fs::create_dir(to.path()).unwrap();
    fs::set_permissions(to.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let error = copy(Some(&from), &to, &references()).unwrap_err();
    fs::set_permissions(to.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(error, FolderError::Copy { .. }));
    assert!(files(&to).is_empty());
}

/// The audio of an asset has its rate, its channels and its samples, and is
/// checked like everything else.
#[test]
fn a_plugin_state_is_checked_and_loaded_even_if_it_is_empty() {
    let scratch = Scratch::new("state");
    let folder = scratch.folder("song.pathos");
    let unsaved = load_state(None, state_hash(&state(b"one")));
    assert!(matches!(unsaved, Err(FolderError::Unsaved)), "{unsaved:?}");
    for bytes in [&b"one"[..], b""] {
        let state = state(bytes);
        let load = || load_state(Some(&folder), state_hash(&state));
        let problem = |result| match result {
            Err(FolderError::State(error)) => error.problem,
            other => panic!("{other:?}"),
        };
        assert!(matches!(problem(load()), StateProblem::Missing));
        folder.store_state(&state).unwrap();
        assert_eq!(load().unwrap(), state);
        fs::write(folder.state_file(state.id()), b"other").unwrap();
        assert!(matches!(problem(load()), StateProblem::Changed));
    }
}

#[test]
fn the_audio_of_an_asset_is_checked_and_loaded() {
    let scratch = Scratch::new("audio");
    let folder = scratch.folder("song");
    store_all(&folder);
    let load = |asset: &Asset| load_audio(Some(&folder), &asset_ref(asset));
    assert_eq!(
        *load(&stereo()).unwrap(),
        Audio {
            rate: rate(44_100),
            samples: Samples::Stereo(vec![[0.5, -0.5], [1.5, 0.25]]),
        }
    );
    assert_eq!(
        *load(&mono()).unwrap(),
        Audio {
            rate: rate(48_000),
            samples: Samples::Mono(vec![[0.5], [-0.5], [1.5]]),
        }
    );
    let Reference::Asset(wrong) = stating(&mono(), 4, 48_000, 1) else {
        panic!("not an asset");
    };
    assert_eq!(
        load_audio(Some(&folder), &wrong).unwrap_err().to_string(),
        format!("asset {}: it has 3 frames and not 4", mono().id())
    );
}

/// The assets of a render are those of the frozen tracks, also of a muted
/// one, and not those that only earlier edits name.
#[test]
fn the_assets_of_a_render_are_those_of_its_frozen_tracks() {
    let scratch = Scratch::new("render");
    let folder = scratch.folder("song");
    let mut document = Document::default();
    let project = document.history().present();
    let path = scratch.0.join("song");
    assert_eq!(load_assets(&path, project).unwrap(), Assets::new());
    let lines = ["add-track"; 3].map(String::from).into_iter();
    let plugins = (0..3).map(|track| format!("set-plugin {track} clap synth"));
    let mut edits: Vec<Edit> = lines
        .chain(plugins)
        .map(|line| line.parse().unwrap())
        .collect();
    edits.extend([
        Edit::Apply(freeze(0, &stereo())),
        Edit::Apply(freeze(1, &mono())),
        Edit::Undo,
        Edit::Apply(freeze(2, &stereo())),
        "mute-track 2".parse().unwrap(),
    ]);
    for edit in edits {
        document.edit(edit).unwrap();
    }
    let project = document.history().present();
    folder.store(&stereo()).unwrap();
    let assets = load_assets(&path, project).unwrap();
    let stereo = asset_ref(&stereo());
    let audio = load_audio(Some(&folder), &stereo).unwrap();
    assert_eq!(assets, Assets::from([(stereo.hash, audio)]));
    assert!(matches!(
        load_assets(&scratch.0.join("other"), project),
        Err(FolderError::Asset(_))
    ));
}

#[test]
fn an_error_of_the_render_is_shown_as_it_is() {
    let error = AudioError {
        hash: asset_ref(&mono()).hash,
        problem: AudioProblem::Missing,
    };
    assert_eq!(FolderError::from(error).to_string(), error.to_string());
}
