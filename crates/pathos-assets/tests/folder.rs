//! The folder that holds the assets of a project (ADR 40).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::num::NonZeroU32;
use std::ops::Deref;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Barrier, mpsc};
use std::thread;
use std::time::Duration;

use pathos_assets::{
    Asset, AssetFolder, AssetProblem, AssetRef, Channels, ImportError, MAX_STATE_BYTES,
    PluginState, StateProblem,
};
use proptest::prelude::*;

/// The assets of a project in a directory of its own, removed when it is
/// dropped.
struct Project {
    directory: PathBuf,
    folder: AssetFolder,
}

impl Project {
    fn new(name: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("pathos-assets-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        let folder = AssetFolder::beside(&directory.join("song.pathos")).unwrap();
        Project { directory, folder }
    }

    /// Each file in the folder with its bytes.
    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(self.folder.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                (name, fs::read(entry.path()).unwrap())
            })
            .collect()
    }
}

impl Deref for Project {
    type Target = AssetFolder;

    fn deref(&self) -> &AssetFolder {
        &self.folder
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn rate(rate: u32) -> NonZeroU32 {
    NonZeroU32::new(rate).unwrap()
}

fn sound() -> Asset {
    let samples = vec![0.5, -0.5, 1.5, f32::MIN_POSITIVE];
    Asset::new(rate(44_100), Channels::Stereo, samples).unwrap()
}

fn other_sound() -> Asset {
    let samples = (0..30_000u16).map(|index| f32::from(index) / 32_768.0);
    Asset::new(rate(48_000), Channels::Mono, samples.collect()).unwrap()
}

#[test]
fn the_folder_is_beside_the_project() {
    for (project, expected) in [
        ("songs/song.pathos", "songs/song.pathos.assets"),
        ("/song.pathos", "/song.pathos.assets"),
        ("song", "song.assets"),
    ] {
        let folder = AssetFolder::beside(Path::new(project)).unwrap();
        assert_eq!(folder.path(), Path::new(expected));
        let id = sound().id();
        let file = folder.file(id);
        assert_eq!(file.parent(), Some(Path::new(expected)));
        assert_eq!(
            file.file_name().unwrap().to_str(),
            Some(&*format!("{id}.wav"))
        );
    }
    for project in ["", "/", ".."] {
        assert_eq!(AssetFolder::beside(Path::new(project)), None);
    }
}

fn any_asset() -> impl Strategy<Value = Asset> {
    use prop::num::f32::{NEGATIVE, NORMAL, POSITIVE, SUBNORMAL, ZERO};
    let sample = POSITIVE | NEGATIVE | NORMAL | SUBNORMAL | ZERO;
    (
        1u32..=u32::MAX / 8,
        any::<bool>(),
        prop::collection::vec([sample, sample], 1..300),
    )
        .prop_map(|(at, stereo, frames)| {
            let channels = if stereo {
                Channels::Stereo
            } else {
                Channels::Mono
            };
            Asset::new(rate(at), channels, frames.concat()).unwrap()
        })
}

proptest! {
    // Each case writes to the disk and waits for it.
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Any asset comes back from the folder bit for bit, and another library
    /// reads the same samples from its file.
    #[test]
    fn a_stored_asset_loads_as_it_was(asset in any_asset()) {
        let project = Project::new("round-trip");
        project.store(&asset).unwrap();
        let loaded = project.load(&asset.reference()).unwrap();
        prop_assert_eq!(&loaded, &asset);
        prop_assert_eq!(loaded.id(), asset.id());

        let mut reader = hound::WavReader::open(project.file(asset.id())).unwrap();
        let spec = reader.spec();
        prop_assert_eq!(spec.channels, asset.channels().count());
        prop_assert_eq!(spec.sample_rate, asset.rate().get());
        prop_assert_eq!(spec.bits_per_sample, 32);
        prop_assert_eq!(spec.sample_format, hound::SampleFormat::Float);
        let bits = |sample: &f32| sample.to_bits();
        let read: Vec<f32> = reader.samples().map(|sample| sample.unwrap()).collect();
        prop_assert_eq!(
            read.iter().map(bits).collect::<Vec<_>>(),
            asset.samples().iter().map(bits).collect::<Vec<_>>()
        );
    }
}

/// The bytes of a stored file: a float WAV file with the channels of the
/// asset, whose total length counts what comes after it.
#[test]
fn a_stored_file_has_the_float_wav_layout() {
    for (channels, count, frames) in [(Channels::Mono, 1u16, 2u32), (Channels::Stereo, 2, 1)] {
        let project = Project::new(&format!("layout-{count}"));
        let asset = Asset::new(rate(48_000), channels, vec![0.5, -1.0]).unwrap();
        project.store(&asset).unwrap();
        let frame = 4 * count;
        let mut expected = b"RIFF".to_vec();
        expected.extend(58u32.to_le_bytes());
        expected.extend(b"WAVEfmt ");
        expected.extend(18u32.to_le_bytes());
        expected.extend(3u16.to_le_bytes());
        expected.extend(count.to_le_bytes());
        expected.extend(48_000u32.to_le_bytes());
        expected.extend((48_000 * u32::from(frame)).to_le_bytes());
        expected.extend(frame.to_le_bytes());
        expected.extend(32u16.to_le_bytes());
        expected.extend(0u16.to_le_bytes());
        expected.extend(b"fact");
        expected.extend(4u32.to_le_bytes());
        expected.extend(frames.to_le_bytes());
        expected.extend(b"data");
        expected.extend(8u32.to_le_bytes());
        expected.extend(0.5f32.to_le_bytes());
        expected.extend((-1.0f32).to_le_bytes());
        assert_eq!(expected.len(), 58 + 8);
        assert_eq!(
            project.files(),
            BTreeMap::from([(format!("{}.wav", asset.id()), expected)])
        );
    }
}

/// A second store keeps the file, also one that another program wrote in
/// another way, as long as it holds the asset.
#[test]
fn storing_again_keeps_the_file() {
    let project = Project::new("again");
    let asset = sound();
    project.store(&asset).unwrap();
    let file = project.file(asset.id());
    let mut bytes = fs::read(&file).unwrap();
    bytes.extend(b"note\x02\x00\x00\x00hi");
    fs::write(&file, &bytes).unwrap();
    project.store(&asset).unwrap();
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(project.files().len(), 1);
    assert_eq!(project.load(&asset.reference()).unwrap(), asset);
}

/// A damaged file is replaced when its asset is stored, whatever the damage.
/// The file of another asset is kept.
#[test]
fn storing_repairs_a_damaged_file() {
    let project = Project::new("repair");
    project.store(&other_sound()).unwrap();
    project.store(&sound()).unwrap();
    let files = project.files();
    let file = project.file(sound().id());
    let whole = fs::read(&file).unwrap();
    let mut changed = whole.clone();
    *changed.last_mut().unwrap() ^= 1;
    let another = fs::read(project.file(other_sound().id())).unwrap();
    for damaged in [
        &b""[..],
        b"text",
        &whole[..whole.len() - 1],
        &changed,
        &another,
    ] {
        fs::write(&file, damaged).unwrap();
        project.load(&sound().reference()).unwrap_err();
        let mut old = fs::File::open(&file).unwrap();
        project.store(&sound()).unwrap();
        assert_eq!(project.files(), files);
        // A file that was open before still has the old bytes, so the new
        // ones were not written over them.
        let mut bytes = Vec::new();
        old.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, damaged);
    }
}

/// A file that cannot be read may be whole, so storing does not replace it.
#[test]
fn storing_keeps_a_file_that_cannot_be_read() {
    let project = Project::new("unreadable");
    let file = project.file(sound().id());
    fs::create_dir_all(file.join("kept")).unwrap();
    let stored = project.store(&sound()).unwrap_err();
    let loaded = project.load(&sound().reference()).unwrap_err();
    assert!(file.join("kept").is_dir());
    assert!(matches!(
        &loaded.problem,
        AssetProblem::Unreadable(error) if error.kind() == stored.kind()
    ));
    assert_eq!(
        loaded.to_string(),
        format!("asset {}: its file cannot be read: {stored}", sound().id())
    );
    assert_eq!(fs::read_dir(project.path()).unwrap().count(), 1);
}

/// Without the folder of the project itself, nothing is made.
#[test]
fn storing_beside_a_missing_folder_is_an_error() {
    let project = Project::new("no-folder");
    let missing = project.directory.join("missing");
    let folder = AssetFolder::beside(&missing.join("song.pathos")).unwrap();
    assert!(folder.store(&sound()).is_err());
    assert!(!missing.exists());
}

/// Stores the sound while `path` has the permissions `mode`, and gives them
/// all back after it. A store that does not end fails the test.
fn store_with(project: &Project, path: &Path, mode: u32) -> io::Result<()> {
    let set = |mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let folder = project.folder.clone();
    let (sender, receiver) = mpsc::channel();
    set(mode);
    thread::spawn(move || sender.send(folder.store(&sound())));
    let stored = receiver.recv_timeout(Duration::from_secs(5));
    set(0o700);
    stored.expect("the store ends")
}

/// A folder that cannot be made is an error that says why.
#[test]
fn storing_where_no_folder_can_be_made_is_an_error() {
    let project = Project::new("no-new-folder");
    let error = store_with(&project, &project.directory, 0o500).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(!project.path().exists());
}

/// A folder that nothing can be written to is an error, and the store does
/// not try again and again.
#[test]
fn storing_in_a_folder_without_write_access_is_an_error() {
    let project = Project::new("no-write");
    fs::create_dir(project.path()).unwrap();
    let error = store_with(&project, project.path(), 0o500).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(project.files().is_empty());
}

/// When a folder cannot be opened to put its names on the disk, storing is an
/// error, for the folder of the assets and for the one that holds it. The
/// asset is whole. This does not cover a machine that stops.
#[test]
fn storing_reports_names_that_are_not_on_the_disk() {
    for outer in [false, true] {
        let project = Project::new(&format!("no-sync-{outer}"));
        fs::create_dir(project.path()).unwrap();
        let path = if outer {
            &*project.directory
        } else {
            project.path()
        };
        let error = store_with(&project, path, 0o300).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(project.load(&sound().reference()).unwrap(), sound());
    }
}

/// A project without a folder in its path is in the working directory.
#[test]
fn a_project_in_the_working_directory_stores_its_assets_there() {
    let name = format!("pathos-assets-{}.pathos", std::process::id());
    let folder = AssetFolder::beside(Path::new(&name)).unwrap();
    // Dropping this removes the folder.
    let project = Project {
        directory: folder.path().to_path_buf(),
        folder,
    };
    assert_eq!(project.path().parent(), Some(Path::new("")));
    project.store(&sound()).unwrap();
    assert_eq!(project.load(&sound().reference()).unwrap(), sound());
}

/// What a program that stopped while it wrote leaves behind is not used, and
/// neither is it removed, since the program could still run. Its process
/// number can come back, so the names that this process would use are taken.
#[test]
fn what_a_stopped_write_left_is_not_used() {
    let project = Project::new("stopped");
    let asset = sound();
    fs::create_dir(project.path()).unwrap();
    let left: BTreeSet<String> = (0..1000)
        .map(|number| format!(".{}.{}.{number}.tmp", asset.id(), std::process::id()))
        .collect();
    for name in &left {
        fs::write(project.path().join(name), b"RIFF").unwrap();
    }
    let error = project.load(&asset.reference()).unwrap_err();
    assert!(matches!(error.problem, AssetProblem::Missing));
    project.store(&asset).unwrap();
    assert_eq!(project.load(&asset.reference()).unwrap(), asset);
    let mut files = project.files();
    assert!(files.remove(&format!("{}.wav", asset.id())).is_some());
    assert!(files.values().all(|bytes| bytes == b"RIFF"));
    assert_eq!(files.into_keys().collect::<BTreeSet<_>>(), left);
}

/// Many threads store and load the same two assets at once. Once a store has
/// returned, every load finds a whole asset, and nothing else is left.
#[test]
fn assets_are_stored_and_loaded_at_once() {
    let project = Project::new("at-once");
    let start = Barrier::new(8);
    thread::scope(|scope| {
        for thread in 0..8 {
            let (project, start) = (&project, &start);
            scope.spawn(move || {
                let asset = if thread % 2 == 0 {
                    sound()
                } else {
                    other_sound()
                };
                start.wait();
                for _ in 0..5 {
                    project.store(&asset).unwrap();
                    assert_eq!(project.load(&asset.reference()).unwrap(), asset);
                }
            });
        }
    });
    let expected = [sound(), other_sound()].map(|asset| format!("{}.wav", asset.id()));
    assert_eq!(
        project.files().into_keys().collect::<BTreeSet<_>>(),
        BTreeSet::from(expected)
    );
}

/// Right references pass, also two to one asset, and change nothing.
#[test]
fn check_accepts_right_references() {
    let project = Project::new("check");
    project.check([]).unwrap();
    assert!(!project.path().exists());
    for asset in [sound(), other_sound()] {
        project.store(&asset).unwrap();
    }
    let references = [sound(), other_sound(), sound()].map(|asset| asset.reference());
    let files = project.files();
    project.check(&references).unwrap();
    assert_eq!(project.files(), files);
}

/// Each problem with an asset names it and says what is wrong. The asset
/// before it is right, and nothing on the disk changes.
#[test]
fn check_names_the_asset_and_the_problem() {
    let project = Project::new("problems");
    let (good, bad) = (other_sound(), sound());
    let problem = |reference: AssetRef| {
        let files = project.files();
        let error = project.check(&[good.reference(), reference]).unwrap_err();
        assert_eq!(project.files(), files);
        assert_eq!(error.id, bad.id());
        assert_eq!(
            error.to_string(),
            format!("asset {}: {}", bad.id(), error.problem)
        );
        assert_eq!(
            project.load(&reference).unwrap_err().to_string(),
            error.to_string()
        );
        error.problem
    };
    project.store(&good).unwrap();
    let missing = problem(bad.reference());
    assert!(matches!(missing, AssetProblem::Missing));
    assert_eq!(missing.to_string(), "its file is missing");

    project.store(&bad).unwrap();
    for (reference, message) in [
        (
            AssetRef {
                frames: 3,
                ..bad.reference()
            },
            "it has 2 frames and not 3",
        ),
        (
            AssetRef {
                frames: 1 << 40,
                ..bad.reference()
            },
            "it has 2 frames and not 1099511627776",
        ),
        (
            AssetRef {
                rate: rate(48_000),
                ..bad.reference()
            },
            "its sample rate is 44100 Hz and not 48000 Hz",
        ),
        (
            AssetRef {
                channels: Channels::Mono,
                ..bad.reference()
            },
            "its number of channels is 2 and not 1",
        ),
    ] {
        assert_eq!(problem(reference).to_string(), message);
    }

    let file = project.file(bad.id());
    let whole = fs::read(&file).unwrap();
    // A changed bit of any sample and of the rate.
    for at in [24].into_iter().chain(58..whole.len()) {
        let mut changed = whole.clone();
        changed[at] ^= 1;
        fs::write(&file, changed).unwrap();
        let changed = problem(bad.reference());
        assert!(matches!(changed, AssetProblem::Changed), "byte {at}");
        assert_eq!(changed.to_string(), "its file holds other audio");
    }
    for damaged in [&b"text"[..], &whole[..whole.len() - 1]] {
        fs::write(&file, damaged).unwrap();
        let problem = problem(bad.reference());
        let AssetProblem::Damaged(error) = &problem else {
            panic!("{problem}");
        };
        assert!(matches!(
            error,
            ImportError::CutOff | ImportError::Unsupported(_)
        ));
        assert_eq!(problem.to_string(), format!("its file is damaged: {error}"));
    }
}

/// A wrong number is found also when another reference to the same asset is
/// right.
#[test]
fn check_compares_every_reference() {
    let project = Project::new("every");
    project.store(&sound()).unwrap();
    let wrong = AssetRef {
        frames: 9,
        ..sound().reference()
    };
    let error = project.check(&[sound().reference(), wrong]).unwrap_err();
    assert!(matches!(
        error.problem,
        AssetProblem::Frames {
            stated: 9,
            stored: 2
        }
    ));
    assert_eq!(error.id, sound().id());
}

fn state(bytes: &[u8]) -> PluginState {
    PluginState::new(bytes.to_vec()).unwrap()
}

/// A state is in a file of its own with its bytes, beside the assets, and
/// comes back as it was. Storing it again keeps the file.
#[test]
fn a_stored_state_loads_as_it_was() {
    let project = Project::new("states");
    let mut largest = vec![3; MAX_STATE_BYTES];
    largest[MAX_STATE_BYTES - 1] = 4;
    for bytes in [&b""[..], b"state", &largest] {
        let state = state(bytes);
        project.store_state(&state).unwrap();
        assert_eq!(project.load_state(state.id()).unwrap(), state);
        let file = project.state_file(state.id());
        assert_eq!(file, project.path().join(format!("{}.state", state.id())));
        assert!(fs::read(&file).unwrap() == bytes);
        let written = fs::metadata(&file).unwrap().ino();
        project.store_state(&state).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().ino(), written);
    }
    assert_eq!(project.files().len(), 3);
}

/// Each problem with a state names it and says what is wrong. Storing the
/// state repairs its file, except one that cannot be read.
#[test]
fn a_problem_with_a_state_names_it() {
    let project = Project::new("state-problems");
    let state = state(b"state");
    let problem = || {
        let error = project.load_state(state.id()).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("plugin state {}: {}", state.id(), error.problem)
        );
        error.problem
    };
    let missing = problem();
    assert!(matches!(missing, StateProblem::Missing));
    assert_eq!(missing.to_string(), "its file is missing");

    project.store_state(&state).unwrap();
    let file = project.state_file(state.id());
    for changed in [&b"statf"[..], b"stat", b"state\0", b""] {
        fs::write(&file, changed).unwrap();
        let changed = problem();
        assert!(matches!(changed, StateProblem::Changed));
        assert_eq!(changed.to_string(), "its file holds another state");
        project.store_state(&state).unwrap();
        assert_eq!(project.load_state(state.id()).unwrap(), state);
    }

    // A file without blocks on the disk, so nothing that large is written.
    for bytes in [MAX_STATE_BYTES as u64 + 1, 1 << 40] {
        fs::File::create(&file).unwrap().set_len(bytes).unwrap();
        let large = problem();
        assert!(matches!(large, StateProblem::TooLarge));
        assert_eq!(large.to_string(), "its file has more than 64 MiB");
    }
    project.store_state(&state).unwrap();
    assert_eq!(project.files().len(), 1);
    assert_eq!(project.load_state(state.id()).unwrap(), state);

    fs::remove_file(&file).unwrap();
    fs::create_dir_all(file.join("kept")).unwrap();
    let stored = project.store_state(&state).unwrap_err();
    let unreadable = problem();
    assert!(matches!(unreadable, StateProblem::Unreadable(_)));
    assert_eq!(
        unreadable.to_string(),
        format!("its file cannot be read: {stored}")
    );
    assert!(file.join("kept").is_dir());
}

/// A state whose file cannot be opened is not taken for a missing one.
#[test]
fn a_state_without_read_access_is_unreadable() {
    let project = Project::new("state-access");
    let state = state(b"state");
    project.store_state(&state).unwrap();
    let file = project.state_file(state.id());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let error = project.load_state(state.id()).unwrap_err();
    assert!(matches!(error.problem, StateProblem::Unreadable(_)));
    assert_eq!(
        project.store_state(&state).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

/// An asset and a state with the same bytes do not share a name or a file.
#[test]
fn an_asset_and_a_state_have_files_of_their_own() {
    let project = Project::new("both");
    project.store(&sound()).unwrap();
    let wav = fs::read(project.file(sound().id())).unwrap();
    let state = state(&wav);
    assert_ne!(state.id().to_bytes(), sound().id().to_bytes());
    project.store_state(&state).unwrap();
    assert_eq!(
        project.files(),
        BTreeMap::from([
            (format!("{}.wav", sound().id()), wav.clone()),
            (format!("{}.state", state.id()), wav),
        ])
    );
}
