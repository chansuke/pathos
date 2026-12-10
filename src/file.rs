//! Project files on disk (ADR 19), each with the folder of its assets and
//! plugin states beside it (ADR 40, ADR 41).

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use pathos_agent::Folder;
use pathos_assets::AssetFolder;
use pathos_core::{Document, Edit, LoadError, ProjectFile, Reference};
use pathos_folder::FolderError;
use pathos_window::saved::SavedState;

#[derive(Debug)]
pub enum OpenError {
    Read(io::Error),
    Load(LoadError),
    /// The folder lacks something that the file refers to, or has it wrong.
    Folder(FolderError),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Read(error) => error.fmt(f),
            OpenError::Load(error) => error.fmt(f),
            OpenError::Folder(error) => error.fmt(f),
        }
    }
}

/// Opens the project file at `path`. Every line is parsed first. Then
/// everything that an edit refers to is checked in the folder beside the
/// file, also for an edit that was undone. Only then is the first edit
/// applied.
pub fn open(path: &Path) -> Result<Document, OpenError> {
    let text = fs::read_to_string(path).map_err(OpenError::Read)?;
    let file = ProjectFile::parse(&text).map_err(OpenError::Load)?;
    let folder = AssetFolder::beside(path);
    pathos_folder::check(folder.as_ref(), &references(file.edits())).map_err(OpenError::Folder)?;
    file.replay().map_err(OpenError::Load)
}

fn references(edits: &[Edit]) -> Vec<Reference> {
    edits.iter().filter_map(Edit::reference).collect()
}

#[derive(Debug)]
pub enum SaveError {
    /// What the project refers to cannot be copied beside the new file.
    Folder(FolderError),
    Write(io::Error),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::Folder(error) => error.fmt(f),
            SaveError::Write(error) => error.fmt(f),
        }
    }
}

/// Writes `document` to a temporary file next to `path` and renames it over
/// `path`, so that a failed save leaves the old file as it was.
pub fn save(path: &Path, document: &Document) -> io::Result<()> {
    let temporary = temporary_path(path);
    let written = fs::File::create(&temporary).and_then(|mut file| {
        file.write_all(document.save().as_bytes())?;
        file.sync_all()
    });
    match written.and_then(|()| fs::rename(&temporary, path)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

/// Where the open document is stored, and how many edits it had when it was
/// last saved or opened. Edits only grow, so another count means unsaved
/// changes, even after undo.
#[derive(Debug, Default)]
pub struct Saved {
    path: Option<PathBuf>,
    /// Whether the file was opened or saved, so that it has a folder.
    exists: bool,
    edits: usize,
}

impl Saved {
    /// `document` as it is in the file at `path`.
    pub fn new(path: PathBuf, document: &Document) -> Self {
        Saved {
            exists: true,
            ..Saved::planned(path, document)
        }
    }

    /// `document` as a new one, whose first save makes the file at `path`.
    pub fn planned(path: PathBuf, document: &Document) -> Self {
        Saved {
            path: Some(path),
            exists: false,
            edits: document.edits().len(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Pure serializable metadata synced into [`pathos_window::WindowState`].
    pub fn state(&self) -> SavedState {
        SavedState {
            path: self.path.clone(),
            exists: self.exists,
            edits: self.edits,
        }
    }

    /// The folder of the project, which a project that was never saved does
    /// not have.
    pub fn folder(&self) -> Option<AssetFolder> {
        self.path()
            .filter(|_| self.exists)
            .and_then(AssetFolder::beside)
    }

    pub fn modified(&self, document: &Document) -> bool {
        document.edits().len() != self.edits
    }

    /// Saves `document` to `path`, which becomes its file.
    ///
    /// For another file than the one it has, it first copies everything that
    /// an edit refers to into the folder beside `path` and checks it there.
    /// Only then does it write the file. A failed save leaves the old file,
    /// its folder and any file at `path` as they were, and the document
    /// stays where it is. What was copied before the failure stays.
    pub fn save(&mut self, path: PathBuf, document: &Document) -> Result<(), SaveError> {
        let stays = self.path().is_some_and(|open| same_file(open, &path));
        if !stays && let Some(to) = AssetFolder::beside(&path) {
            let from = self.folder();
            pathos_folder::copy(from.as_ref(), &to, &references(document.edits()))
                .map_err(SaveError::Folder)?;
        }
        save(&path, document).map_err(SaveError::Write)?;
        *self = Saved::new(path, document);
        Ok(())
    }

    /// The window title: the file name, marked when there are unsaved changes.
    #[cfg(test)]
    pub fn title(&self, document: &Document) -> String {
        self.state().title(document)
    }

    /// Where the file prompts start: the folder of the document's file, or
    /// the working directory.
    pub fn directory(&self) -> PathBuf {
        self.path()
            .and_then(Path::parent)
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default()
    }
}

impl Folder for Saved {
    /// The path is absolute, since `pathos-mcp` runs in another directory.
    fn project(&self) -> Option<PathBuf> {
        let path = self.path().filter(|_| self.exists)?;
        std::path::absolute(path).ok()
    }

    fn check(&self, references: &[Reference]) -> Result<(), String> {
        pathos_folder::check(self.folder().as_ref(), references).map_err(|error| error.to_string())
    }
}

/// Whether two paths name one project file, such as a relative and an
/// absolute one. A link to a project file is another file, since saving
/// replaces it, and its folder is another one.
fn same_file(a: &Path, b: &Path) -> bool {
    let place = |path: &Path| {
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder,
            _ => Path::new("."),
        };
        Some((fs::canonicalize(folder).ok()?, path.file_name()?.to_owned()))
    };
    a == b || place(a).is_some_and(|a| place(b) == Some(a))
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(OsString::from).unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::num::NonZeroU32;

    use pathos_assets::{Asset, Channels, PluginState};
    use pathos_core::Command;
    use pathos_folder::{freeze, set_state};
    use proptest::prelude::*;

    use super::*;

    /// A directory of its own for each test, removed when it is dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let directory =
                std::env::temp_dir().join(format!("pathos-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&directory);
            fs::create_dir_all(&directory).unwrap();
            Scratch(directory)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn document() -> Document {
        let mut document = Document::default();
        document.edit(Edit::Apply(Command::AddTrack)).unwrap();
        document
    }

    #[test]
    fn a_saved_file_opens_as_the_same_document_and_leaves_nothing_else() {
        let scratch = Scratch::new("round-trip");
        let path = scratch.0.join("song.pathos");
        save(&path, &document()).unwrap();
        assert_eq!(open(&path).unwrap(), document());
        let names: Vec<_> = fs::read_dir(&scratch.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["song.pathos"]);
    }

    #[test]
    fn saving_replaces_the_old_file() {
        let scratch = Scratch::new("replace");
        let path = scratch.0.join("song.pathos");
        fs::write(&path, "add-track\nadd-track\n").unwrap();
        save(&path, &document()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "add-track\n");
    }

    #[test]
    fn a_failed_save_leaves_no_temporary_file() {
        let scratch = Scratch::new("failed");
        let path = scratch.0.join("song.pathos");
        fs::create_dir(&path).unwrap();
        assert!(save(&path, &document()).is_err());
        assert!(!temporary_path(&path).exists());
    }

    #[test]
    fn edits_since_the_last_save_mark_the_document_modified() {
        let scratch = Scratch::new("modified");
        let path = scratch.0.join("song.pathos");
        let mut document = Document::default();
        let mut saved = Saved::planned(path.clone(), &document);
        assert!(!saved.modified(&document));
        assert_eq!(saved.title(&document), "song.pathos · pathos");
        document.edit(Edit::Apply(Command::AddTrack)).unwrap();
        assert!(saved.modified(&document));
        assert_eq!(saved.title(&document), "song.pathos * · pathos");
        saved.save(path.clone(), &document).unwrap();
        assert!(!saved.modified(&document));
        document.edit(Edit::Undo).unwrap();
        assert!(saved.modified(&document), "undo after a save is a change");
    }

    #[test]
    fn saving_under_a_new_name_moves_the_document_there() {
        let scratch = Scratch::new("save-as");
        let mut saved = Saved::default();
        assert_eq!(saved.title(&document()), "untitled * · pathos");
        assert_eq!(saved.directory(), std::env::current_dir().unwrap());
        let path = scratch.0.join("song.pathos");
        saved.save(path.clone(), &document()).unwrap();
        assert_eq!(saved.path(), Some(path.as_path()));
        assert_eq!(saved.directory(), scratch.0);
        assert_eq!(open(&path).unwrap(), document());
    }

    #[test]
    fn a_failed_save_keeps_the_document_unsaved() {
        let scratch = Scratch::new("save-fails");
        let mut saved = Saved::default();
        let directory = scratch.0.join("song.pathos");
        fs::create_dir(&directory).unwrap();
        assert!(saved.save(directory, &document()).is_err());
        assert_eq!(saved.path(), None);
        assert!(saved.modified(&document()));
    }

    #[test]
    fn opening_reports_why_a_file_cannot_be_read_or_loaded() {
        let scratch = Scratch::new("open");
        let missing = scratch.0.join("missing.pathos");
        assert!(matches!(open(&missing), Err(OpenError::Read(_))));
        let broken = scratch.0.join("broken.pathos");
        fs::write(&broken, "add-track\nplay\n").unwrap();
        let error = open(&broken).unwrap_err();
        assert_eq!(error.to_string(), "line 2: not an edit");
    }

    #[test]
    fn a_bare_relative_filename_falls_back_to_the_working_directory() {
        let bare = Saved::new(PathBuf::from("song.pathos"), &Document::default());
        assert_eq!(bare.directory(), std::env::current_dir().unwrap());

        let nested = Saved::new(PathBuf::from("projects/song.pathos"), &Document::default());
        assert_eq!(nested.directory(), PathBuf::from("projects"));
    }

    /// One of a few short assets.
    fn asset(index: u8) -> Asset {
        let rate = NonZeroU32::new(8_000 + u32::from(index)).unwrap();
        let channels = Channels::new(u16::from(index % 2) + 1).unwrap();
        Asset::new(rate, channels, vec![f32::from(index) / 8.0; 4]).unwrap()
    }

    fn state(index: u8) -> PluginState {
        PluginState::new(vec![index; usize::from(index)]).unwrap()
    }

    /// Each file below a directory with its bytes.
    fn tree(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(tree(&path));
            } else {
                files.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
        files
    }

    /// What a generated step does to one of two tracks.
    #[derive(Clone, Debug)]
    enum Step {
        Line(String),
        Freeze(u64, u8),
        State(u64, u8),
    }

    fn step() -> impl Strategy<Value = Step> {
        let track = 0u64..2;
        prop_oneof![
            2 => track.clone().prop_map(|track| Step::Line(format!("set-plugin {track} au a"))),
            1 => track.clone().prop_map(|track| Step::Line(format!("remove-plugin {track}"))),
            1 => track.clone().prop_map(|track| Step::Line(format!("mute-track {track}"))),
            1 => (500_000..600_000u32).prop_map(|us| Step::Line(format!("set-tempo 0 {us}"))),
            4 => (track.clone(), 0u8..6).prop_map(|(track, index)| Step::Freeze(track, index)),
            4 => (track, 0u8..6).prop_map(|(track, index)| Step::State(track, index)),
            3 => Just(Step::Line("undo".into())),
            2 => Just(Step::Line("redo".into())),
        ]
    }

    /// Applies the steps that are accepted to the document of `saved`, whose
    /// folder then has everything that the document refers to and no more.
    fn edited(saved: &Saved, steps: Vec<Step>) -> Document {
        let folder = saved.folder().unwrap();
        let mut document = Document::default();
        let start = ["add-track", "add-track"].map(|line| Step::Line(line.into()));
        for step in start.into_iter().chain(steps) {
            match step {
                Step::Line(line) => {
                    let _ = document.edit(line.parse().unwrap());
                }
                Step::Freeze(track, index) => {
                    let asset = asset(index);
                    if document.edit(Edit::Apply(freeze(track, &asset))).is_ok() {
                        folder.store(&asset).unwrap();
                    }
                }
                Step::State(track, index) => {
                    let state = state(index);
                    if document.edit(Edit::Apply(set_state(track, &state))).is_ok() {
                        folder.store_state(&state).unwrap();
                    }
                }
            }
        }
        document
    }

    /// A document in the file `name`, with an undone freeze, a freeze that
    /// replaced another, an undone state and a state.
    fn saved_with_references(scratch: &Scratch, name: &str) -> (Saved, Document) {
        let mut saved = Saved::default();
        let path = scratch.0.join(name);
        saved.save(path.clone(), &Document::default()).unwrap();
        let line = |line: &str| Step::Line(line.into());
        let document = edited(
            &saved,
            vec![
                line("set-plugin 0 clap a"),
                line("set-plugin 1 vst3 b"),
                Step::State(0, 1),
                line("undo"),
                Step::State(0, 2),
                Step::Freeze(0, 1),
                Step::Freeze(0, 2),
                Step::Freeze(1, 3),
                line("undo"),
            ],
        );
        saved.save(path, &document).unwrap();
        (saved, document)
    }

    proptest! {
        // Each case writes to the disk and waits for it.
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// A project with assets and states loads as it was, with its undo
        /// history, from its file and from a copy under another name. The
        /// copy does not need the first folder. It has what any edit names,
        /// also one that was undone.
        #[test]
        fn a_project_with_assets_and_states_saves_and_loads(
            steps in prop::collection::vec(step(), 0..40),
        ) {
            let scratch = Scratch::new("references");
            let first = scratch.0.join("first").join("song.pathos");
            fs::create_dir(first.parent().unwrap()).unwrap();
            let mut saved = Saved::default();
            saved.save(first.clone(), &Document::default()).unwrap();
            let mut document = edited(&saved, steps);
            saved.save(first.clone(), &document).unwrap();
            prop_assert_eq!(&open(&first).unwrap(), &document);

            let second = scratch.0.join("copy.pathos");
            let before = tree(first.parent().unwrap());
            saved.save(second.clone(), &document).unwrap();
            prop_assert_eq!(&tree(first.parent().unwrap()), &before);
            fs::rename(first.parent().unwrap(), scratch.0.join("gone")).unwrap();
            let mut opened = open(&second).unwrap();
            prop_assert_eq!(&opened, &document);
            let named: BTreeSet<_> = references(document.edits())
                .into_iter()
                .map(|reference| match reference {
                    Reference::Asset(asset) => format!("{}.wav", asset.hash),
                    Reference::State(state) => format!("{state}.state"),
                })
                .collect();
            let folder = saved.folder().unwrap();
            prop_assert_eq!(folder.path().exists(), !named.is_empty());
            if folder.path().exists() {
                let copied: BTreeSet<_> = tree(folder.path())
                    .into_keys()
                    .map(|path| path.file_name().unwrap().to_str().unwrap().to_string())
                    .collect();
                prop_assert_eq!(copied, named);
            }
            // The undo history goes on as before.
            while document.edit(Edit::Undo).is_ok() {
                opened.edit(Edit::Undo).unwrap();
                prop_assert_eq!(opened.history(), document.history());
            }
            prop_assert!(opened.edit(Edit::Undo).is_err());
        }
    }

    /// A line that is not an edit comes before a missing asset, and so does a
    /// line before it that is rejected. A missing asset comes before a
    /// rejected line of a file whose lines all parse.
    #[test]
    fn the_lines_parse_before_the_folder_is_checked() {
        let scratch = Scratch::new("order");
        let path = scratch.0.join("song.pathos");
        let freeze = Edit::Apply(freeze(0, &asset(0)));
        let missing = format!("asset {}: its file is missing", asset(0).id());
        for (file, expected) in [
            (format!("{freeze}\nplay\n"), "line 1: no such track"),
            (
                format!("add-track\nset-plugin 0 au a\n{freeze}\nplay\n"),
                "line 4: not an edit",
            ),
            (format!("{freeze}\n"), missing.as_str()),
            (
                format!("add-track\nset-plugin 0 au a\n{freeze}\nundo\nundo\nundo\nundo\n"),
                missing.as_str(),
            ),
        ] {
            fs::write(&path, &file).unwrap();
            assert_eq!(open(&path).unwrap_err().to_string(), expected, "{file}");
        }
    }

    /// Saving to the same file copies nothing and needs nothing from the
    /// folder, however its path is written.
    #[test]
    fn saving_to_the_same_file_copies_nothing() {
        let scratch = Scratch::new("same");
        let (mut saved, mut document) = saved_with_references(&scratch, "song.pathos");
        let folder = saved.folder().unwrap();
        fs::remove_file(folder.file(asset(1).id())).unwrap();
        let before = tree(folder.path());
        document.edit(Edit::Apply(Command::AddTrack)).unwrap();
        let path = scratch.0.join("song.pathos");
        let other = scratch.0.join("..").join(scratch.0.file_name().unwrap());
        for path in [path.clone(), other.join("song.pathos")] {
            saved.save(path.clone(), &document).unwrap();
            assert_eq!(saved.path(), Some(path.as_path()));
            assert!(!saved.modified(&document));
            assert_eq!(tree(folder.path()), before);
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), document.save());
        assert!(!same_file(&path, &scratch.0.join("other.pathos")));
        assert!(!same_file(Path::new("a/song"), Path::new("b/song")));
        assert!(same_file(Path::new("song"), Path::new("./song")));
    }

    /// Whatever stops a save under a new name, the old file, its folder and
    /// the file at the new path stay, and so does the document.
    #[test]
    fn a_failed_save_under_a_new_name_changes_neither_project() {
        let damage = |file: PathBuf, bytes: &[u8]| fs::write(file, bytes).unwrap();
        for case in 0..6 {
            let scratch = Scratch::new(&format!("save-as-fails-{case}"));
            let (mut saved, mut document) = saved_with_references(&scratch, "song.pathos");
            let from = saved.folder().unwrap();
            let new = scratch.0.join("new.pathos");
            let to = AssetFolder::beside(&new).unwrap();
            fs::write(&new, "add-track\n").unwrap();
            document.edit(Edit::Apply(Command::AddTrack)).unwrap();
            // The project does not use the assets 1 and 3 and the state 1 at
            // present, but an undo or a redo can bring each of them back.
            let expected = match case {
                0 => {
                    fs::remove_file(from.file(asset(1).id())).unwrap();
                    format!("asset {}: its file is missing", asset(1).id())
                }
                1 => {
                    damage(from.file(asset(3).id()), b"RIFF");
                    format!("asset {}: its file is damaged", asset(3).id())
                }
                2 => {
                    fs::remove_file(from.state_file(state(1).id())).unwrap();
                    format!("plugin state {}: its file is missing", state(1).id())
                }
                // In the middle of the copy, at an asset and at a state.
                3 => {
                    fs::create_dir_all(to.file(asset(2).id())).unwrap();
                    format!("asset {}: it cannot be copied", asset(2).id())
                }
                4 => {
                    fs::create_dir_all(to.state_file(state(2).id())).unwrap();
                    format!("plugin state {}: it cannot be copied", state(2).id())
                }
                // After the copy, when the file cannot be replaced.
                _ => {
                    fs::create_dir(temporary_path(&new)).unwrap();
                    String::new()
                }
            };
            let old_path = saved.path().unwrap().to_path_buf();
            let before = tree(&scratch.0);
            let error = saved.save(new.clone(), &document).unwrap_err();
            assert_eq!(matches!(error, SaveError::Write(_)), case == 5);
            assert!(error.to_string().starts_with(&expected), "{error}");
            assert_eq!(saved.path(), Some(old_path.as_path()));
            assert_eq!(saved.folder(), Some(from.clone()));
            assert!(saved.modified(&document));
            let after = tree(&scratch.0);
            for (path, bytes) in &before {
                assert_eq!(after.get(path), Some(bytes), "{}", path.display());
            }
            // Only whole copies may have been added.
            for (path, bytes) in after {
                if !before.contains_key(&path) {
                    assert!(case > 2, "{}", path.display());
                    let name = path.file_name().unwrap();
                    assert_eq!(path.parent(), Some(to.path()));
                    assert_eq!(fs::read(from.path().join(name)).unwrap(), bytes);
                }
            }
        }
    }

    /// A save under the name of another project replaces its file, and its
    /// folder keeps what it had, with one damaged file repaired.
    #[test]
    fn a_save_over_another_project_keeps_its_assets() {
        let scratch = Scratch::new("save-over");
        let (mut saved, document) = saved_with_references(&scratch, "song.pathos");
        let (new, _) = saved_with_references(&scratch, "new.pathos");
        let to = new.folder().unwrap();
        to.store(&asset(5)).unwrap();
        to.store_state(&state(5)).unwrap();
        let expected = tree(to.path());
        fs::write(to.file(asset(2).id()), b"").unwrap();
        fs::write(to.state_file(state(2).id()), b"other").unwrap();
        fs::remove_file(to.file(asset(3).id())).unwrap();
        let path = scratch.0.join("new.pathos");
        fs::write(&path, "add-track\nadd-track\nadd-track\n").unwrap();
        saved.save(path.clone(), &document).unwrap();
        assert_eq!(saved.folder(), Some(to.clone()));
        assert_eq!(tree(to.path()), expected);
        assert_eq!(open(&path).unwrap(), document);
        assert_eq!(open(&scratch.0.join("song.pathos")).unwrap(), document);
    }

    /// A new document has no folder before its first save, also when the
    /// file that this will make is named already. A save of a document
    /// without references does not make the directory.
    #[test]
    fn only_a_project_that_is_on_the_disk_has_a_folder() {
        let scratch = Scratch::new("has-folder");
        let path = scratch.0.join("song.pathos");
        let document = Document::default();
        assert_eq!(Saved::default().folder(), None);
        let mut saved = Saved::planned(path.clone(), &document);
        assert_eq!(saved.path(), Some(path.as_path()));
        assert_eq!(saved.folder(), None);
        saved.save(path.clone(), &document).unwrap();
        assert_eq!(saved.folder(), AssetFolder::beside(&path));
        assert_eq!(Saved::new(path.clone(), &document).folder(), saved.folder());
        assert!(!saved.folder().unwrap().path().exists());
    }

    /// `pathos-mcp` gets an absolute path, also for a file that was opened
    /// with a relative one.
    #[test]
    fn an_agent_gets_the_absolute_path_of_a_project_on_the_disk() {
        let document = Document::default();
        let relative = PathBuf::from("song.pathos");
        assert_eq!(Saved::default().project(), None);
        assert_eq!(Saved::planned(relative.clone(), &document).project(), None);
        assert_eq!(
            Saved::new(relative, &document).project(),
            Some(std::env::current_dir().unwrap().join("song.pathos"))
        );
    }
}
