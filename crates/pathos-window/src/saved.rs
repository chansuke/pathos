//! Pure metadata for where the open document is stored on disk (ADR 19),
//! without performing filesystem IO.

use std::path::{Path, PathBuf};

use pathos_core::Document;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The extension the save prompt suggests.
pub const EXTENSION: &str = "pathos";

/// Where the open document is stored, and how many edits it had when it was
/// last saved or opened. Edits only grow, so another count means unsaved
/// changes, even after undo.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SavedState {
    pub path: Option<PathBuf>,
    /// Whether the file was opened or saved, so that it has a folder.
    pub exists: bool,
    pub edits: usize,
}

impl SavedState {
    /// `document` as it is in the file at `path`.
    pub fn new(path: PathBuf, document: &Document) -> Self {
        Self {
            exists: true,
            ..Self::planned(path, document)
        }
    }

    /// `document` as a new one, whose first save makes the file at `path`.
    pub fn planned(path: PathBuf, document: &Document) -> Self {
        Self {
            path: Some(path),
            exists: false,
            edits: document.edits().len(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn modified(&self, document: &Document) -> bool {
        document.edits().len() != self.edits
    }

    /// The file name shown in the top bar and close prompt.
    pub fn document_name(&self) -> String {
        self.path()
            .and_then(Path::file_name)
            .map_or("untitled".into(), |name| {
                name.to_string_lossy().into_owned()
            })
    }

    /// The window title: the file name, marked when there are unsaved changes.
    pub fn title(&self, document: &Document) -> String {
        let name = self.document_name();
        let mark = if self.modified(document) { " *" } else { "" };
        format!("{name}{mark} · pathos")
    }
}

#[cfg(test)]
mod tests {
    use pathos_core::{Command, Edit};

    use super::*;

    #[test]
    fn title_and_modified_follow_saved_edits() {
        let mut doc = Document::default();
        let saved = SavedState::default();
        assert!(!saved.modified(&doc));
        assert_eq!(saved.document_name(), "untitled");
        assert_eq!(saved.title(&doc), "untitled · pathos");

        doc.edit(Edit::Apply(Command::AddTrack)).unwrap();
        assert!(saved.modified(&doc));
        assert_eq!(saved.title(&doc), "untitled * · pathos");

        let saved = SavedState::new(PathBuf::from("/tmp/song.pathos"), &doc);
        assert!(!saved.modified(&doc));
        assert_eq!(saved.document_name(), "song.pathos");
        assert_eq!(saved.title(&doc), "song.pathos · pathos");
        assert!(saved.exists);

        let planned = SavedState::planned(PathBuf::from("/tmp/new.pathos"), &doc);
        assert!(!planned.exists);
        assert!(!planned.modified(&doc));
    }
}
