//! The plugins that are installed. Listing the plugins of a file runs its
//! code, so each file is listed in a host process of its own: one that
//! crashes or hangs does not stop the rest.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pathos_core::{PluginFormat, PluginIdentifier};
use pathos_plugin_ipc::app::{Host, HostError, HostProgram, Status};
use pathos_plugin_ipc::message::PluginInfo;
use pathos_plugin_ipc::wait::{Cancel, Deadline};

/// The most entries that a search looks at, so that a wrong folder, such as
/// the root, does not keep it busy for hours.
const MAX_ENTRIES: usize = 20_000;

/// The most plugin files that a search takes.
const MAX_FILES: usize = 4096;

/// How long a host may take from its start to its answer.
pub const SCAN_LIMIT: Duration = Duration::from_secs(30);

/// How long a host may take to end after it has listed a file.
const SHUT_DOWN: Duration = Duration::from_secs(5);

/// The system, which says where plugins are and what they look like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum System {
    /// A plugin is a file.
    Linux,
    /// A plugin is a folder, which is called a bundle, or a file.
    MacOs,
}

impl System {
    /// The system that this program was built for.
    pub const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Linux
    };
}

/// The folders of CLAP plugins. They are the folders of `clap_path`, the
/// value of `CLAP_PATH`, in their order, then that of the user, whose home is
/// `home`, and then that of the system. The CLAP headers name these folders
/// but give no order. This one lets a user replace a plugin of the system.
pub fn clap_folders(
    system: System,
    home: Option<&Path>,
    clap_path: Option<&OsStr>,
) -> Vec<PathBuf> {
    let (of_user, of_system) = match system {
        System::Linux => (".clap", "/usr/lib/clap"),
        System::MacOs => (
            "Library/Audio/Plug-Ins/CLAP",
            "/Library/Audio/Plug-Ins/CLAP",
        ),
    };
    let is_set = |path: &Path| !path.as_os_str().is_empty();
    let mut folders: Vec<_> = std::env::split_paths(clap_path.unwrap_or_default())
        .filter(|folder| is_set(folder))
        .collect();
    folders.extend(
        home.filter(|home| is_set(home))
            .map(|home| home.join(of_user)),
    );
    folders.push(of_system.into());
    folders
}

/// Where to look for plugins, and the program that lists them.
#[derive(Clone, Debug)]
pub struct PluginSearch {
    pub program: HostProgram,
    pub system: System,
    /// In the order in which they are searched. One that is not absolute is
    /// a problem, and one that does not exist is ignored.
    pub folders: Vec<PathBuf>,
}

/// A plugin of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledPlugin {
    pub format: PluginFormat,
    pub identifier: PluginIdentifier,
    pub name: String,
    pub file: PathBuf,
    /// Whether it says that it is an instrument. One that does not say so
    /// can still be frozen.
    pub instrument: bool,
}

/// Something that a scan could not use, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanProblem {
    pub place: PathBuf,
    pub reason: String,
}

impl fmt::Display for ScanProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.place.display(), self.reason)
    }
}

/// What a scan has found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    /// In the order of the search. Files can have the same plugin.
    pub plugins: Vec<InstalledPlugin>,
    pub problems: Vec<ScanProblem>,
}

impl Catalog {
    /// The plugin that a track uses, which is the first one with its format
    /// and identifier. The others are never used in its place, since they can
    /// sound different.
    pub fn find(
        &self,
        format: PluginFormat,
        identifier: &PluginIdentifier,
    ) -> Option<&InstalledPlugin> {
        self.copies(format, identifier).next()
    }

    /// The plugins with this format and identifier, each of another file.
    pub fn copies(
        &self,
        format: PluginFormat,
        identifier: &PluginIdentifier,
    ) -> impl Iterator<Item = &InstalledPlugin> {
        self.plugins
            .iter()
            .filter(move |plugin| plugin.format == format && plugin.identifier == *identifier)
    }

    /// The instruments that a track can use.
    pub fn instruments(&self) -> impl Iterator<Item = &InstalledPlugin> {
        self.plugins.iter().filter(|plugin| {
            let used = self.find(plugin.format, &plugin.identifier);
            plugin.instrument && used.is_some_and(|used| used.file == plugin.file)
        })
    }

    /// Adds the plugins of `file`. CLAP makes a plugin by its identifier, so
    /// only the first one with it can be made.
    fn add(&mut self, file: &Path, plugins: Vec<PluginInfo>) {
        let format = PluginFormat::Clap;
        for plugin in plugins {
            let Some(identifier) = PluginIdentifier::new(&plugin.id) else {
                self.problems.push(ScanProblem {
                    place: file.to_owned(),
                    reason: format!(
                        "the identifier {:?} is not one word of at most 128 ASCII characters",
                        plugin.id
                    ),
                });
                continue;
            };
            if !self
                .copies(format, &identifier)
                .any(|other| other.file == file)
            {
                self.plugins.push(InstalledPlugin {
                    format,
                    identifier,
                    name: plugin.name,
                    file: file.to_owned(),
                    instrument: plugin.instrument,
                });
            }
        }
    }
}

/// Why there is no catalog.
#[derive(Debug)]
pub enum ScanError {
    Cancelled,
    /// The host itself does not start, so no file can be listed.
    Host {
        program: PathBuf,
        error: HostError,
    },
    /// The folders have more than this many entries.
    TooManyEntries(usize),
    /// The folders have more than this many plugin files.
    TooManyFiles(usize),
    Io(io::Error),
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "the search for plugins was cancelled"),
            Self::Host { program, error } => write!(f, "{}: {error}", program.display()),
            Self::TooManyEntries(most) => write!(
                f,
                "the plugin folders have more than {most} files and folders: check CLAP_PATH"
            ),
            Self::TooManyFiles(most) => write!(
                f,
                "the plugin folders have more than {most} plugin files: check CLAP_PATH"
            ),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ScanError {}

/// Lists the plugins of each file in the folders, one after another. Each
/// host has `limit_for_each_file` from its start to its answer. A file that
/// cannot be listed is a problem in the catalog.
pub fn scan(
    search: &PluginSearch,
    limit_for_each_file: Duration,
    cancel: &Cancel,
) -> Result<Catalog, ScanError> {
    let (files, problems) = find_files(search, cancel)?;
    let mut catalog = Catalog {
        plugins: Vec::new(),
        problems,
    };
    for file in files {
        match list(&search.program, &file, limit_for_each_file, cancel)? {
            Ok(plugins) => catalog.add(&file, plugins),
            Err(error) => catalog.problems.push(ScanProblem {
                place: file,
                reason: error.to_string(),
            }),
        }
    }
    Ok(catalog)
}

/// Lists `file` in a new host, which has ended when this returns.
fn list(
    program: &HostProgram,
    file: &Path,
    limit: Duration,
    cancel: &Cancel,
) -> Result<Result<Vec<PluginInfo>, HostError>, ScanError> {
    let deadline = Deadline::after(limit);
    let started = Host::start_cancellable(program.clone(), cancel.clone(), deadline);
    let mut host = started.map_err(|error| match error {
        HostError::Ended(Status::Cancelled) => ScanError::Cancelled,
        error => ScanError::Host {
            program: program.path().to_owned(),
            error,
        },
    })?;
    let listed = host.list(file, deadline);
    if let Err(HostError::Ended(Status::Cancelled)) = listed {
        return Err(ScanError::Cancelled);
    }
    host.shut_down(Deadline::after(SHUT_DOWN));
    Ok(listed)
}

/// The plugin files in the folders, in the order of the folders and, in each,
/// of their paths. Links are followed, since a Nix profile consists of them.
/// Each folder and each file is taken once, at its first path, so a loop of
/// links ends.
fn find_files(
    search: &PluginSearch,
    cancel: &Cancel,
) -> Result<(Vec<PathBuf>, Vec<ScanProblem>), ScanError> {
    let mut files = Vec::new();
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    let mut entries = 0;
    for folder in &search.folders {
        if !folder.is_absolute() {
            problems.push(ScanProblem {
                place: folder.clone(),
                reason: "a plugin folder must be an absolute path".to_owned(),
            });
            continue;
        }
        // The next path is the last one.
        let mut paths = vec![folder.clone()];
        while let Some(path) = paths.pop() {
            if cancel.is_cancelled().map_err(ScanError::Io)? {
                return Err(ScanError::Cancelled);
            }
            let found = match look(search.system, &path) {
                Ok(Some(found)) => found,
                Ok(None) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound && path == *folder => {
                    continue;
                }
                Err(error) => {
                    problems.push(problem(path, &error));
                    continue;
                }
            };
            match found {
                Found::Plugin(target) if seen.insert(target.clone()) => {
                    if files.len() == MAX_FILES {
                        return Err(ScanError::TooManyFiles(MAX_FILES));
                    }
                    files.push(path);
                }
                Found::Folder(target) if seen.insert(target.clone()) => {
                    let mut inside = Vec::new();
                    match fs::read_dir(&path) {
                        Ok(read) => {
                            for entry in read {
                                entries += 1;
                                if entries > MAX_ENTRIES {
                                    return Err(ScanError::TooManyEntries(MAX_ENTRIES));
                                }
                                match entry {
                                    Ok(entry) => inside.push(entry.path()),
                                    Err(error) => problems.push(problem(path.clone(), &error)),
                                }
                            }
                        }
                        Err(error) => problems.push(problem(path, &error)),
                    }
                    inside.sort_unstable_by(|a, b| b.cmp(a));
                    paths.append(&mut inside);
                }
                Found::Plugin(_) | Found::Folder(_) => {}
            }
        }
    }
    Ok((files, problems))
}

fn problem(place: PathBuf, error: &io::Error) -> ScanProblem {
    ScanProblem {
        place,
        reason: error.to_string(),
    }
}

/// What a path leads to, without links.
enum Found {
    Plugin(PathBuf),
    Folder(PathBuf),
}

/// What is at `path`, if a search uses it.
fn look(system: System, path: &Path) -> io::Result<Option<Found>> {
    let target = path.canonicalize()?;
    let kind = target.metadata()?.file_type();
    let named = path.extension() == Some(&OsString::from("clap"));
    Ok(
        if named && (kind.is_file() || (kind.is_dir() && system == System::MacOs)) {
            Some(Found::Plugin(target))
        } else if kind.is_dir() {
            Some(Found::Folder(target))
        } else {
            None
        },
    )
}

#[cfg(test)]
mod tests;
