//! A project with a track that the real host process freezes with the test
//! plugin.

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pathos_assets::{AssetFolder, PluginState};
use pathos_core::{AssetRef, Document, Edit, Reference};
use pathos_folder::load_audio;
use pathos_plugin_ipc::block::Frame;
use pathos_plugins::Cancel;
use pathos_plugins::find::{Catalog, PluginSearch, System};
use pathos_plugins::freeze::{
    FreezeDone, FreezeEnd, FreezeError, FreezeLimits, FreezeProgress, FreezeRequest, Ready, freeze,
};
use pathos_render::Samples;
use pathos_test_plugin::ID;

use crate::watched::Watched;

pub const RATE: u32 = 48_000;

/// A project in a folder of its own, a folder with a copy of the test plugin,
/// and the hosts that freeze it. The folder is removed at the end of the test.
pub struct Studio {
    pub path: PathBuf,
    pub document: Document,
    pub catalog: Option<Arc<Catalog>>,
    pub limits: FreezeLimits,
    pub cancel: Cancel,
    pub watched: Watched,
}

impl Studio {
    /// With one track that has the plugin `id` and a clip of 100 beats. A hang
    /// of the plugin cancels the freeze.
    pub fn new(name: &str, id: &str, lines: &[&str]) -> Self {
        let cancel = Cancel::new().unwrap();
        let on_hang = cancel.clone();
        let studio = Self::with(name, id, lines, move || on_hang.cancel());
        Self { cancel, ..studio }
    }

    /// The same, but a hang of the plugin runs `on_hang`.
    pub fn with(name: &str, id: &str, lines: &[&str], on_hang: impl Fn() + Send + 'static) -> Self {
        let cancel = Cancel::new().unwrap();
        let watched = Watched::new(&format!("freeze-{name}"), on_hang);
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("freeze-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("plugins")).unwrap();
        let library = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
        let built = std::env::current_exe().unwrap().with_file_name(library);
        fs::copy(built, path.join("plugins/test.clap")).unwrap();
        let mut studio = Self {
            path,
            document: Document::default(),
            catalog: None,
            // A block of the test plugin takes milliseconds. A shorter limit
            // than the default ends a freeze that waits for a block that never
            // comes, such as one of a plugin that was not activated, in time.
            limits: FreezeLimits {
                render_block: Duration::from_secs(15),
                ..FreezeLimits::default()
            },
            cancel,
            watched,
        };
        let plugin = format!("set-plugin 0 clap {id}");
        studio.edit(&["add-track", &plugin, "add-clip 0 0 96000"]);
        studio.edit(lines);
        studio
    }

    pub fn edit(&mut self, lines: &[&str]) {
        for line in lines {
            let edit = line.parse().unwrap();
            let edited = self.document.edit(edit);
            edited.unwrap_or_else(|error| panic!("{line}: {error}"));
        }
    }

    pub fn set(&mut self, parameters: &[(u32, f64)]) {
        for (id, value) in parameters {
            let value = value.to_bits();
            self.edit(&[&format!("set-plugin-parameter 0 {id} {value}")]);
        }
    }

    /// Stores a state of the plugin and sets it.
    pub fn set_state(&mut self, bytes: Vec<u8>) -> PluginState {
        let state = PluginState::new(bytes).unwrap();
        self.folder().store_state(&state).unwrap();
        let command = pathos_folder::set_state(0, &state);
        self.document.edit(Edit::Apply(command)).unwrap();
        state
    }

    pub fn folder(&self) -> AssetFolder {
        AssetFolder::beside(&self.path.join("song.pathos")).unwrap()
    }

    pub fn plugins(&self) -> PathBuf {
        self.path.join("plugins")
    }

    pub fn try_freeze(&self, progress: impl FnMut(FreezeProgress)) -> FreezeDone {
        self.try_freeze_for(None, progress)
    }

    pub fn try_freeze_for(
        &self,
        playback_rate: Option<NonZeroU32>,
        progress: impl FnMut(FreezeProgress),
    ) -> FreezeDone {
        let folder = Some(self.folder());
        let request = FreezeRequest::new(&self.document, 0, folder, playback_rate).unwrap();
        let search = PluginSearch {
            program: self
                .watched
                .program(env!("CARGO_BIN_EXE_pathos-plugin-host")),
            system: System::CURRENT,
            folders: vec![self.plugins()],
        };
        let catalog = self.catalog.clone();
        let (limits, cancel) = (&self.limits, &self.cancel);
        freeze(request, &search, catalog, limits, cancel, progress)
    }

    /// Freezes the track and gives what the window would get.
    pub fn ready(&mut self, playback_rate: Option<NonZeroU32>) -> Ready {
        let done = self.try_freeze_for(playback_rate, |_| {});
        self.catalog = done.catalog;
        let folder = self.folder();
        let frozen = done.result.unwrap_or_else(|error| panic!("{error}"));
        frozen.ready(&self.document, Some(&folder)).unwrap()
    }

    /// The stored sound, and how the freeze ended.
    pub fn freeze(&mut self) -> (Vec<Frame>, FreezeEnd) {
        let ready = self.ready(None);
        let asset = asset(&ready);
        assert_eq!(
            (asset.hash, asset.rate, asset.channels),
            (ready.hash, RATE, 2)
        );
        let audio = load_audio(Some(&self.folder()), &asset).unwrap();
        match &audio.samples {
            Samples::Stereo(frames) => (frames.clone(), ready.end),
            Samples::Mono(_) => panic!("mono"),
        }
    }

    /// The error of a freeze that stores nothing.
    pub fn error(&self) -> FreezeError {
        let before = self.stored();
        let error = self.try_freeze(|_| {}).result.unwrap_err();
        assert_eq!(self.stored(), before, "{error}");
        error
    }

    /// The same, for the failure of the plugin in `step`.
    pub fn failure(&self, step: &str) -> String {
        let error = self.error().to_string();
        let file = self.plugins().join("test.clap");
        let start = format!(" in {}: {step}: ", file.display());
        let (plugin, failure) = error.split_once(&start).expect(&error);
        assert!(plugin.starts_with(ID), "{error}");
        failure.to_owned()
    }

    /// The names of the stored files.
    pub fn stored(&self) -> Vec<PathBuf> {
        let Ok(files) = fs::read_dir(self.folder().path()) else {
            return Vec::new();
        };
        let mut files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
        files.sort_unstable();
        files
    }

    /// Checks that no process is left, and removes the folder.
    pub fn close(self) {
        self.watched.check_that_all_ended();
        fs::remove_dir_all(&self.path).unwrap();
    }
}

pub fn asset(ready: &Ready) -> AssetRef {
    match ready.edit.and_then(|edit| edit.reference()) {
        Some(Reference::Asset(asset)) => asset,
        other => panic!("{other:?}"),
    }
}
