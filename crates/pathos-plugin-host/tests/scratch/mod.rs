//! Folders with copies of the test plugin, and searches of only these
//! folders.

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs;
use std::path::{Path, PathBuf};

use pathos_core::{PluginFormat, PluginIdentifier};
use pathos_plugins::find::{Catalog, PluginSearch, System};

use crate::watched::Watched;

/// A folder of its own for each test, which is removed at its end.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        let name = format!("find-{name}-{}", std::process::id());
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// A copy of the test plugin. It is a file and not a link, since a search
    /// takes two links to one file as one plugin.
    pub fn plugin(&self, path: &str) -> PathBuf {
        let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
        let built = std::env::current_exe().unwrap().with_file_name(name);
        let copy = self.0.join(path);
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(built, &copy).unwrap();
        copy
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn search(watched: &Watched, folders: Vec<PathBuf>) -> PluginSearch {
    PluginSearch {
        program: watched.program(env!("CARGO_BIN_EXE_pathos-plugin-host")),
        system: System::CURRENT,
        folders,
    }
}

pub fn find(catalog: &Catalog, id: &str) -> Option<PathBuf> {
    let id = PluginIdentifier::new(id).unwrap();
    let found = catalog.find(PluginFormat::Clap, &id);
    found.map(|plugin| plugin.file.clone())
}
