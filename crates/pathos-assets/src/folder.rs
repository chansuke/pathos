//! The folder that holds the assets and the plugin states of a project.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{
    Asset, AssetId, AssetRef, Channels, ImportError, MAX_STATE_BYTES, PluginState, StateId, wav,
};

/// The assets and the plugin states of a project: each asset in a WAV file
/// named by its id, and each state, as it is, in a file named by its id with
/// the extension `state`. Nothing here removes one, since an undo may bring
/// back what uses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetFolder {
    path: PathBuf,
}

impl AssetFolder {
    /// The folder of the project file at `project`: `song.pathos.assets` for
    /// `song.pathos`, beside it. A path without a file name has none.
    pub fn beside(project: &Path) -> Option<Self> {
        let mut name = project.file_name()?.to_os_string();
        name.push(".assets");
        Some(Self {
            path: project.with_file_name(name),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file of the asset with this id, which is always in the folder.
    pub fn file(&self, id: AssetId) -> PathBuf {
        self.path.join(format!("{id}.wav"))
    }

    /// The file of the state with this id, which is always in the folder.
    pub fn state_file(&self, id: StateId) -> PathBuf {
        self.path.join(format!("{id}.state"))
    }

    /// Stores `asset`, and makes the folder if there is none. When this
    /// returns, the asset stays even if the machine stops.
    ///
    /// A right file of the asset is kept. A damaged one is replaced, since
    /// nothing can use it and `asset` has the samples that its name promises.
    /// A file that cannot be read is an error and is kept.
    ///
    /// The asset is written to a file of its own in the folder, which then
    /// takes the name of the asset. So that name never holds a part of an
    /// asset, also when this stops in the middle or two programs store the
    /// same asset at once. A file that was left in the middle is not used.
    pub fn store(&self, asset: &Asset) -> io::Result<()> {
        let stored = || match self.read(asset.id()) {
            Ok(_) => Ok(true),
            Err(AssetProblem::Unreadable(error)) => Err(error),
            Err(_) => Ok(false),
        };
        self.store_file(&self.file(asset.id()), stored, |out| wav::write(out, asset))
    }

    /// Stores `state` as [`store`](Self::store) stores an asset.
    pub fn store_state(&self, state: &PluginState) -> io::Result<()> {
        let stored = || match self.load_state(state.id()) {
            Ok(_) => Ok(true),
            Err(StateError {
                problem: StateProblem::Unreadable(error),
                ..
            }) => Err(error),
            Err(_) => Ok(false),
        };
        self.store_file(&self.state_file(state.id()), stored, |out| {
            out.write_all(state.bytes())
        })
    }

    /// Makes the folder, and the file at `path` in it with what `write`
    /// writes, unless `stored` finds that it is right.
    fn store_file(
        &self,
        path: &Path,
        stored: impl FnOnce() -> io::Result<bool>,
        write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
    ) -> io::Result<()> {
        match fs::create_dir(&self.path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        if !stored()? {
            self.write(path, write)?;
        }
        // The names are on the disk only after their folders are. Another
        // program can have written the file and not be there yet.
        sync_folder(&self.path)?;
        sync_folder(match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        })
    }

    fn write(
        &self,
        path: &Path,
        write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
    ) -> io::Result<()> {
        let (temporary, file) = self.temporary(path)?;
        let mut out = BufWriter::new(file);
        let written = write(&mut out)
            .and_then(|()| out.into_inner().map_err(io::IntoInnerError::into_error))
            .and_then(|file| file.sync_all())
            .and_then(|()| fs::rename(&temporary, path));
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
    }

    /// A new file in the folder, for this call alone, which is to become the
    /// file at `path`. A file with the same name can be left from a program
    /// that stopped.
    fn temporary(&self, path: &Path) -> io::Result<(PathBuf, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = path.file_stem().unwrap_or_default().display();
        loop {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!(".{id}.{}.{number}.tmp", std::process::id());
            let path = self.path.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                opened => return Ok((path, opened?)),
            }
        }
    }

    /// The state with this id, if its file has the bytes that the id names.
    pub fn load_state(&self, id: StateId) -> Result<PluginState, StateError> {
        let error = |problem| StateError { id, problem };
        let unreadable = |failed| error(StateProblem::Unreadable(failed));
        let file = File::open(self.state_file(id)).map_err(|failed| match failed.kind() {
            io::ErrorKind::NotFound => error(StateProblem::Missing),
            _ => unreadable(failed),
        })?;
        let mut bytes = Vec::new();
        // One byte more than a state may have tells that the file has too
        // many, and the rest is not read.
        file.take(MAX_STATE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(unreadable)?;
        let state = PluginState::new(bytes).map_err(|_| error(StateProblem::TooLarge))?;
        if state.id() != id {
            return Err(error(StateProblem::Changed));
        }
        Ok(state)
    }

    /// The asset that `reference` refers to, if its file has the samples and
    /// the numbers that the reference states.
    pub fn load(&self, reference: &AssetRef) -> Result<Asset, AssetError> {
        let error = |problem| AssetError {
            id: reference.id,
            problem,
        };
        let asset = self.read(reference.id).map_err(error)?;
        compare(reference, &asset.reference()).map_err(error)?;
        Ok(asset)
    }

    /// Checks every asset that `references` refer to, and gives the first
    /// problem with one. An asset that is used more than once is read once,
    /// and each of its references is compared with it. It holds one asset at
    /// a time, since a project can refer to more than fits in memory. Nothing
    /// on the disk changes.
    pub fn check<'a>(
        &self,
        references: impl IntoIterator<Item = &'a AssetRef>,
    ) -> Result<(), AssetError> {
        let mut checked: BTreeMap<AssetId, AssetRef> = BTreeMap::new();
        for reference in references {
            let id = reference.id;
            if let Some(stored) = checked.get(&id) {
                compare(reference, stored).map_err(|problem| AssetError { id, problem })?;
            } else {
                checked.insert(id, self.load(reference)?.reference());
            }
        }
        Ok(())
    }

    fn read(&self, id: AssetId) -> Result<Asset, AssetProblem> {
        let file = File::open(self.file(id)).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => AssetProblem::Missing,
            _ => AssetProblem::Unreadable(error),
        })?;
        let asset = wav::read(BufReader::new(file)).map_err(|error| match error {
            ImportError::Read(error) => AssetProblem::Unreadable(error),
            error => AssetProblem::Damaged(error),
        })?;
        if asset.id() != id {
            return Err(AssetProblem::Changed);
        }
        Ok(asset)
    }
}

/// Puts the names in a folder on the disk.
fn sync_folder(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Checks the numbers of `reference` against those of the asset with its id.
fn compare(reference: &AssetRef, stored: &AssetRef) -> Result<(), AssetProblem> {
    if reference.frames != stored.frames {
        return Err(AssetProblem::Frames {
            stated: reference.frames,
            stored: stored.frames,
        });
    }
    if reference.rate != stored.rate {
        return Err(AssetProblem::Rate {
            stated: reference.rate,
            stored: stored.rate,
        });
    }
    if reference.channels != stored.channels {
        return Err(AssetProblem::Channels {
            stated: reference.channels,
            stored: stored.channels,
        });
    }
    Ok(())
}

/// An asset that cannot be used, and why.
#[derive(Debug)]
pub struct AssetError {
    pub id: AssetId,
    pub problem: AssetProblem,
}

#[derive(Debug)]
pub enum AssetProblem {
    /// The folder has no file of the asset.
    Missing,
    /// The file of the asset cannot be read.
    Unreadable(io::Error),
    /// The file is not a whole WAV file.
    Damaged(ImportError),
    /// The file holds other audio: its samples, rate or layout were changed.
    Changed,
    /// The reference states another number of frames than the asset has.
    Frames { stated: u64, stored: u64 },
    /// The reference states another sample rate than the asset has.
    Rate {
        stated: NonZeroU32,
        stored: NonZeroU32,
    },
    /// The reference states another number of channels than the asset has.
    Channels { stated: Channels, stored: Channels },
}

impl fmt::Display for AssetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "asset {}: {}", self.id, self.problem)
    }
}

impl std::error::Error for AssetError {}

impl fmt::Display for AssetProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("its file is missing"),
            Self::Unreadable(error) => write!(f, "its file cannot be read: {error}"),
            Self::Damaged(error) => write!(f, "its file is damaged: {error}"),
            Self::Changed => f.write_str("its file holds other audio"),
            Self::Frames { stated, stored } => {
                write!(f, "it has {stored} frames and not {stated}")
            }
            Self::Rate { stated, stored } => {
                write!(f, "its sample rate is {stored} Hz and not {stated} Hz")
            }
            Self::Channels { stated, stored } => write!(
                f,
                "its number of channels is {} and not {}",
                stored.count(),
                stated.count()
            ),
        }
    }
}

impl std::error::Error for AssetProblem {}

/// A plugin state that cannot be used, and why.
#[derive(Debug)]
pub struct StateError {
    pub id: StateId,
    pub problem: StateProblem,
}

#[derive(Debug)]
pub enum StateProblem {
    /// The folder has no file of the state.
    Missing,
    /// The file of the state cannot be read.
    Unreadable(io::Error),
    /// The file has more bytes than a state may have.
    TooLarge,
    /// The file has other bytes than the state.
    Changed,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "plugin state {}: {}", self.id, self.problem)
    }
}

impl std::error::Error for StateError {}

impl fmt::Display for StateProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("its file is missing"),
            Self::Unreadable(error) => write!(f, "its file cannot be read: {error}"),
            Self::TooLarge => f.write_str("its file has more than 64 MiB"),
            Self::Changed => f.write_str("its file holds another state"),
        }
    }
}

impl std::error::Error for StateProblem {}

#[cfg(test)]
mod tests {
    use super::*;

    /// When the file cannot get its name, the one it was written to is
    /// removed, and what has the name is kept.
    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let name = format!("pathos-failed-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        let folder = AssetFolder { path };
        let rate = NonZeroU32::new(48_000).unwrap();
        let asset = Asset::new(rate, Channels::Mono, vec![0.5]).unwrap();
        let file = folder.file(asset.id());
        fs::create_dir(&file).unwrap();
        let written = folder.write(&file, |out| wav::write(out, &asset));
        let left: Vec<_> = fs::read_dir(folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        fs::remove_dir_all(folder.path()).unwrap();
        assert!(written.is_err());
        assert_eq!(left, [folder.file(asset.id())]);
    }
}
