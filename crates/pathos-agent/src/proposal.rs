//! The proposals agents make and the user applies or dismisses (ADR 35).

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::PathBuf;

use pathos_core::{Command, Document, Edit, EditError, History, MAX_TICK, Reference};

use crate::difference::difference;
use crate::protocol::{Anchor, ProjectState, Request, Response, Status};

/// The most commands one proposal may hold.
pub const MAX_COMMANDS: usize = 1000;

/// The assets and plugin states of the open project, which the window
/// reaches. This crate reads no files of the project.
pub trait Folder {
    /// The absolute path of the project file, if the project was saved.
    fn project(&self) -> Option<PathBuf>;

    /// Checks that the project may refer to `references`: that it was saved,
    /// and that its folder has each of them with the numbers that it states.
    /// Returns the first problem, for the agent and the user.
    fn check(&self, references: &[Reference]) -> Result<(), String>;
}

/// Commands that an agent proposes, checked against the project as it was
/// when they were proposed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    pub id: u64,
    pub summary: String,
    pub commands: Vec<Command>,
    /// What the commands change, as [`difference`] tells it.
    pub changes: Vec<String>,
    /// Where a finding of a review is (ADR 36); a proposal has none.
    pub anchor: Option<Anchor>,
    /// The edits of the document it was made against.
    base: Vec<Edit>,
}

/// Why a proposal was refused. Commands are counted from 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProposalError {
    Empty,
    /// The anchor of a finding names no track or no range.
    UnknownTrack(u64),
    EmptyRange,
    RangeBeyondLastTick,
    TooLong,
    /// Not a command of the trace format. Undo and redo are not commands.
    Unrecognized {
        index: usize,
        line: String,
    },
    Rejected {
        index: usize,
        line: String,
        error: EditError,
    },
    /// The project may not refer to what the commands do, as
    /// [`Folder::check`] tells.
    Reference(String),
}

impl fmt::Display for ProposalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProposalError::Empty => f.write_str("a proposal needs at least one command"),
            ProposalError::UnknownTrack(track) => {
                write!(f, "the anchor names track {track}, which does not exist")
            }
            ProposalError::EmptyRange => f.write_str("the anchor must end after it starts"),
            ProposalError::RangeBeyondLastTick => {
                write!(f, "the anchor must end by tick {MAX_TICK}")
            }
            ProposalError::TooLong => {
                write!(f, "a proposal may hold at most {MAX_COMMANDS} commands")
            }
            ProposalError::Unrecognized { index, line } => {
                write!(f, "command {index} ({line:?}) is not a command")
            }
            ProposalError::Rejected { index, line, error } => {
                write!(f, "command {index} ({line:?}) is rejected: {error}")
            }
            ProposalError::Reference(problem) => f.write_str(problem),
        }
    }
}

impl std::error::Error for ProposalError {}

/// Why the shown proposal was not applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyError {
    Rejected(EditError),
    /// The project may no longer refer to what the commands do, as
    /// [`Folder::check`] tells.
    Reference(String),
}

/// What `commands` refer to.
fn references(commands: &[Command]) -> Vec<Reference> {
    commands
        .iter()
        .filter_map(|&command| Edit::Apply(command).reference())
        .collect()
}

/// The pending proposals, oldest first, and what became of the others.
#[derive(Debug, Default)]
pub struct Proposals {
    next_id: u64,
    pending: VecDeque<Proposal>,
    decided: HashMap<u64, Status>,
}

impl Proposals {
    /// Answers an agent's request about `document`, whose folder is `folder`.
    pub fn handle(
        &mut self,
        document: &Document,
        folder: &impl Folder,
        request: Request,
    ) -> Response {
        self.refresh(document);
        match request {
            Request::Project => Response::Project(ProjectState::of(document)),
            Request::File => Response::File {
                text: document.save(),
                path: folder
                    .project()
                    .and_then(|path| Some(path.to_str()?.to_string())),
            },
            Request::Propose {
                summary,
                commands,
                anchor,
            } => match self.submit(document, folder, summary, &commands, anchor) {
                Ok(id) => Response::Proposed { id },
                Err(error) => Response::error(error),
            },
            Request::Proposal { id } => match self.status(id) {
                Some(status) => Response::Proposal { id, status },
                None => Response::error(format!("no proposal {id}")),
            },
        }
    }

    /// Checks `lines` against `document` and keeps them as a proposal if
    /// every command is accepted in turn and `folder` has what they refer to.
    pub fn propose(
        &mut self,
        document: &Document,
        folder: &impl Folder,
        summary: String,
        lines: &[String],
    ) -> Result<u64, ProposalError> {
        self.submit(document, folder, summary, lines, None)
    }

    /// Checks a finding of a review against `document`: its anchor, and its
    /// commands as for a proposal, of which it may have none (ADR 36).
    pub fn report(
        &mut self,
        document: &Document,
        folder: &impl Folder,
        summary: String,
        lines: &[String],
        anchor: Anchor,
    ) -> Result<u64, ProposalError> {
        self.submit(document, folder, summary, lines, Some(anchor))
    }

    fn submit(
        &mut self,
        document: &Document,
        folder: &impl Folder,
        summary: String,
        lines: &[String],
        anchor: Option<Anchor>,
    ) -> Result<u64, ProposalError> {
        if let Some(anchor) = anchor {
            let project = document.history().present();
            if let Some(track) = anchor.track.filter(|&track| track >= project.track_count()) {
                return Err(ProposalError::UnknownTrack(track));
            }
            if anchor.end <= anchor.start {
                return Err(ProposalError::EmptyRange);
            }
            if anchor.end > MAX_TICK {
                return Err(ProposalError::RangeBeyondLastTick);
            }
        } else if lines.is_empty() {
            return Err(ProposalError::Empty);
        }
        if lines.len() > MAX_COMMANDS {
            return Err(ProposalError::TooLong);
        }
        let mut history: History = document.history().clone();
        let mut commands = Vec::with_capacity(lines.len());
        for (index, line) in lines.iter().enumerate() {
            let unrecognized = || ProposalError::Unrecognized {
                index: index + 1,
                line: line.clone(),
            };
            let Ok(Edit::Apply(command)) = line.trim_ascii().parse::<Edit>() else {
                return Err(unrecognized());
            };
            history
                .edit(Edit::Apply(command))
                .map_err(|error| ProposalError::Rejected {
                    index: index + 1,
                    line: line.clone(),
                    error,
                })?;
            commands.push(command);
        }
        folder
            .check(&references(&commands))
            .map_err(ProposalError::Reference)?;
        let id = self.next_id;
        self.next_id += 1;
        self.pending.push_back(Proposal {
            id,
            summary,
            commands,
            changes: difference(document.history().present(), history.present()),
            anchor,
            base: document.edits().to_vec(),
        });
        Ok(id)
    }

    /// Marks every pending proposal stale, for example when another project
    /// replaces the open document.
    pub fn invalidate(&mut self) {
        while let Some(proposal) = self.pending.pop_front() {
            self.decided.insert(proposal.id, Status::Stale);
        }
    }

    pub fn status(&self, id: u64) -> Option<Status> {
        if self.pending.iter().any(|proposal| proposal.id == id) {
            Some(Status::Pending)
        } else {
            self.decided.get(&id).copied()
        }
    }

    /// The proposal the window shows, the oldest pending one, after the
    /// proposals made against an earlier project have become stale.
    pub fn shown(&mut self, document: &Document) -> Option<&Proposal> {
        self.refresh(document);
        self.pending.front()
    }

    /// How many proposals are pending.
    pub fn pending(&mut self, document: &Document) -> usize {
        self.refresh(document);
        self.pending.len()
    }

    /// Applies the shown proposal to `document`. A finding without commands
    /// has nothing to apply and stays until it is dismissed. If any command is
    /// rejected, `document` is left unchanged and the proposal becomes stale.
    /// If `folder` no longer has what the commands refer to, both stay as they
    /// are, so the proposal can be applied once it is there again.
    pub fn apply(
        &mut self,
        document: &mut Document,
        folder: &impl Folder,
    ) -> Result<(), ApplyError> {
        self.refresh(document);
        let Some(shown) = self.pending.front() else {
            return Ok(());
        };
        if shown.commands.is_empty() {
            return Ok(());
        }
        folder
            .check(&references(&shown.commands))
            .map_err(ApplyError::Reference)?;
        let Some(proposal) = self.pending.pop_front() else {
            return Ok(());
        };
        let mut trial = document.clone();
        if let Err(error) = proposal
            .commands
            .iter()
            .try_for_each(|&command| trial.edit(Edit::Apply(command)))
        {
            self.decided.insert(proposal.id, Status::Stale);
            return Err(ApplyError::Rejected(error));
        }
        *document = trial;
        self.decided.insert(proposal.id, Status::Applied);
        Ok(())
    }

    pub fn dismiss(&mut self, document: &Document) {
        self.refresh(document);
        if let Some(proposal) = self.pending.pop_front() {
            self.decided.insert(proposal.id, Status::Dismissed);
        }
    }

    fn refresh(&mut self, document: &Document) {
        let edits = document.edits();
        let decided = &mut self.decided;
        self.pending.retain(|proposal| {
            let current = proposal.base.as_slice() == edits;
            if !current {
                decided.insert(proposal.id, Status::Stale);
            }
            current
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::{Cell, RefCell};

    use pathos_core::ContentHash;

    use super::*;

    /// A folder that has everything.
    pub(crate) struct Right;

    impl Folder for Right {
        fn project(&self) -> Option<PathBuf> {
            None
        }

        fn check(&self, _: &[Reference]) -> Result<(), String> {
            Ok(())
        }
    }

    fn lines(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    fn document(edits: &[&str]) -> Document {
        let mut document = Document::default();
        for edit in edits {
            document.edit(edit.parse().unwrap()).unwrap();
        }
        document
    }

    #[test]
    fn a_proposal_changes_nothing_until_it_is_applied() {
        let mut document = document(&["add-track"]);
        let mut proposals = Proposals::default();
        let id = proposals
            .propose(
                &document,
                &Right,
                "a clip with a note".into(),
                &lines(&["add-clip 0 0 3840", "add-note 0 0 960 60 100"]),
            )
            .unwrap();
        assert_eq!(document.edits().len(), 1);
        assert_eq!(proposals.status(id), Some(Status::Pending));
        let shown = proposals.shown(&document).unwrap();
        assert_eq!(shown.summary, "a clip with a note");
        assert_eq!(
            shown.changes,
            ["add clip 0 on Track 1, bar 1 beat 1, 4 beats, with 1 note"]
        );

        proposals.apply(&mut document, &Right).unwrap();
        assert_eq!(
            document.save(),
            "add-track\nadd-clip 0 0 3840\nadd-note 0 0 960 60 100\n"
        );
        assert_eq!(proposals.status(id), Some(Status::Applied));
        assert_eq!(proposals.shown(&document), None);
        // Undo takes the commands back one by one.
        document.edit(Edit::Undo).unwrap();
        assert_eq!(document.history().present().clips().len(), 1);
    }

    #[test]
    fn a_proposal_may_set_and_freeze_a_plugin() {
        let mut document = document(&["add-track"]);
        let mut proposals = Proposals::default();
        let freeze = format!("freeze-track 0 {} 1 48000 2", "a".repeat(64));
        let commands = ["set-plugin 0 clap synth", freeze.as_str()];
        let refused = proposals
            .propose(&document, &Right, String::new(), &lines(&[&freeze]))
            .unwrap_err();
        assert!(matches!(
            refused,
            ProposalError::Rejected {
                index: 1,
                error: EditError::NoPlugin,
                ..
            }
        ));
        proposals
            .propose(&document, &Right, "a synth".into(), &lines(&commands))
            .unwrap();
        assert_eq!(
            proposals.shown(&document).unwrap().changes,
            [
                "add plugin clap synth to Track 1",
                "freeze Track 1 to aaaaaaaa, 1 frames at 48000 Hz, stereo",
            ]
        );
        proposals.apply(&mut document, &Right).unwrap();
        assert_eq!(
            document.save(),
            format!("add-track\n{}\n{freeze}\n", commands[0])
        );
    }

    #[test]
    fn a_proposal_is_refused_at_its_first_rejected_command() {
        let document = document(&["add-track"]);
        let mut proposals = Proposals::default();
        let refuse = |proposals: &mut Proposals, commands: &[&str]| {
            proposals
                .propose(&document, &Right, String::new(), &lines(commands))
                .unwrap_err()
        };
        assert_eq!(refuse(&mut proposals, &[]), ProposalError::Empty);
        assert_eq!(
            refuse(&mut proposals, &["add-clip 0 0 960", "add-clip 0 480 960"]),
            ProposalError::Rejected {
                index: 2,
                line: "add-clip 0 480 960".into(),
                error: EditError::Overlap
            }
        );
        assert_eq!(
            refuse(&mut proposals, &["add-track", "undo"]),
            ProposalError::Unrecognized {
                index: 2,
                line: "undo".into()
            }
        );
        assert_eq!(
            refuse(&mut proposals, &["add-track"; MAX_COMMANDS + 1]),
            ProposalError::TooLong
        );
        assert_eq!(
            refuse(&mut proposals, &["delete-clip 0"]).to_string(),
            "command 1 (\"delete-clip 0\") is rejected: no such clip"
        );
        assert_eq!(proposals.shown(&document), None);
    }

    #[test]
    fn a_proposal_goes_stale_when_the_project_changes_first() {
        let mut document = document(&[]);
        let mut proposals = Proposals::default();
        let first = proposals
            .propose(&document, &Right, "one".into(), &lines(&["add-track"]))
            .unwrap();
        let second = proposals
            .propose(&document, &Right, "two".into(), &lines(&["add-track"]))
            .unwrap();
        assert_eq!(proposals.pending(&document), 2);
        proposals.apply(&mut document, &Right).unwrap();
        // Applying the first changed the project the second was made against.
        assert_eq!(proposals.status(first), Some(Status::Applied));
        assert_eq!(proposals.pending(&document), 0);
        assert_eq!(proposals.status(second), Some(Status::Stale));

        let third = proposals
            .propose(&document, &Right, "three".into(), &lines(&["add-track"]))
            .unwrap();
        document.edit(Edit::Undo).unwrap();
        // An undo changes the project too, and nothing stale is applied.
        proposals.apply(&mut document, &Right).unwrap();
        assert_eq!(proposals.status(third), Some(Status::Stale));
        assert_eq!(document.history().present().track_count(), 0);
    }

    #[test]
    fn a_finding_is_anchored_and_may_have_no_commands() {
        let mut document = document(&["add-track", "add-clip 0 0 3840"]);
        let mut proposals = Proposals::default();
        let anchor = |track, start, end| Anchor { track, start, end };
        let id = proposals
            .report(
                &document,
                &Right,
                "too loud".into(),
                &[],
                anchor(Some(0), 0, 3840),
            )
            .unwrap();
        let shown = proposals.shown(&document).unwrap();
        assert_eq!(shown.anchor, Some(anchor(Some(0), 0, 3840)));
        assert!(shown.changes.is_empty());
        // Nothing to apply: it stays until it is dismissed.
        proposals.apply(&mut document, &Right).unwrap();
        assert_eq!(proposals.status(id), Some(Status::Pending));
        assert_eq!(document.edits().len(), 2);
        proposals.dismiss(&document);
        assert_eq!(proposals.status(id), Some(Status::Dismissed));

        let fix = proposals
            .report(
                &document,
                &Right,
                "turn it down".into(),
                &lines(&["set-track-volume 0 500"]),
                anchor(None, 0, 3840),
            )
            .unwrap();
        proposals.apply(&mut document, &Right).unwrap();
        assert_eq!(proposals.status(fix), Some(Status::Applied));
        assert_eq!(document.history().present().track(0).unwrap().volume, 500);

        let mut refuse = |anchor| {
            proposals
                .report(&document, &Right, String::new(), &[], anchor)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            refuse(anchor(Some(1), 0, 960)),
            "the anchor names track 1, which does not exist"
        );
        assert_eq!(
            refuse(anchor(None, 960, 960)),
            "the anchor must end after it starts"
        );
        assert_eq!(
            refuse(anchor(None, 0, MAX_TICK + 1)),
            format!("the anchor must end by tick {MAX_TICK}")
        );
        // A range may end on the last tick itself.
        let last = anchor(None, MAX_TICK - 960, MAX_TICK);
        let id = proposals
            .report(&document, &Right, String::new(), &[], last)
            .unwrap();
        assert_eq!(proposals.status(id), Some(Status::Pending));
    }

    #[test]
    fn the_file_request_gives_the_edits_of_the_project() {
        let document = document(&["add-track", "add-clip 0 0 960", "undo"]);
        assert_eq!(
            Proposals::default().handle(&document, &Right, Request::File),
            Response::File {
                text: "add-track\nadd-clip 0 0 960\nundo\n".into(),
                path: None,
            }
        );
    }

    #[test]
    fn a_dismissed_proposal_is_not_applied() {
        let mut document = document(&[]);
        let mut proposals = Proposals::default();
        let id = proposals
            .propose(&document, &Right, String::new(), &lines(&["add-track"]))
            .unwrap();
        proposals.dismiss(&document);
        proposals.apply(&mut document, &Right).unwrap();
        assert_eq!(proposals.status(id), Some(Status::Dismissed));
        assert_eq!(document.edits().len(), 0);
    }

    #[test]
    fn requests_are_answered_from_the_document() {
        let document = document(&["add-track"]);
        let mut proposals = Proposals::default();
        let Response::Project(state) = proposals.handle(&document, &Right, Request::Project) else {
            panic!("not a project");
        };
        assert_eq!(state.tracks.len(), 1);
        assert_eq!(
            proposals.handle(
                &document,
                &Right,
                Request::Propose {
                    summary: String::new(),
                    commands: lines(&["add-track"]),
                    anchor: None,
                }
            ),
            Response::Proposed { id: 0 }
        );
        assert_eq!(
            proposals.handle(&document, &Right, Request::Proposal { id: 0 }),
            Response::Proposal {
                id: 0,
                status: Status::Pending
            }
        );
        assert_eq!(
            proposals.handle(&document, &Right, Request::Proposal { id: 1 }),
            Response::error("no proposal 1")
        );
        assert_eq!(
            proposals.handle(
                &document,
                &Right,
                Request::Propose {
                    summary: String::new(),
                    commands: lines(&["redo"]),
                    anchor: None,
                }
            ),
            Response::error("command 1 (\"redo\") is not a command")
        );
    }

    #[test]
    fn max_commands_is_accepted_and_error_messages_are_formatted() {
        let document = document(&[]);
        let mut proposals = Proposals::default();
        let id = proposals
            .propose(
                &document,
                &Right,
                "at the limit".into(),
                &lines(&["add-track"; MAX_COMMANDS]),
            )
            .unwrap();
        assert_eq!(proposals.status(id), Some(Status::Pending));
        assert_eq!(
            proposals.shown(&document).unwrap().commands.len(),
            MAX_COMMANDS
        );
        assert_eq!(
            ProposalError::Empty.to_string(),
            "a proposal needs at least one command"
        );
        assert_eq!(
            ProposalError::TooLong.to_string(),
            format!("a proposal may hold at most {MAX_COMMANDS} commands")
        );
    }

    #[test]
    fn handle_accepts_anchored_propose_requests() {
        let document = document(&["add-track"]);
        let mut proposals = Proposals::default();
        let anchor = Anchor {
            track: Some(0),
            start: 0,
            end: 3840,
        };
        assert_eq!(
            proposals.handle(
                &document,
                &Right,
                Request::Propose {
                    summary: "quiet track".into(),
                    commands: Vec::new(),
                    anchor: Some(anchor),
                }
            ),
            Response::Proposed { id: 0 }
        );
        let shown = proposals.shown(&document).unwrap();
        assert_eq!(shown.id, 0);
        assert_eq!(shown.anchor, Some(anchor));
        assert!(shown.commands.is_empty());
    }

    #[test]
    fn a_different_document_with_the_same_edit_count_marks_proposals_stale() {
        let doc_a = document(&["add-track"]);
        let mut doc_b = document(&["set-master-volume 500"]);
        assert_eq!(doc_a.edits().len(), doc_b.edits().len());

        let mut proposals = Proposals::default();
        let id = proposals
            .propose(
                &doc_a,
                &Right,
                "add a clip".into(),
                &lines(&["add-clip 0 0 3840"]),
            )
            .unwrap();
        assert_eq!(proposals.shown(&doc_b), None);
        assert_eq!(proposals.status(id), Some(Status::Stale));

        // Even applying directly against doc_b without calling shown first
        // leaves doc_b untouched and marks the proposal stale.
        let mut proposals = Proposals::default();
        let id = proposals
            .propose(
                &doc_a,
                &Right,
                "add track then clip".into(),
                &lines(&["add-track", "add-clip 1 0 3840"]),
            )
            .unwrap();
        proposals.apply(&mut doc_b, &Right).unwrap();
        assert_eq!(proposals.status(id), Some(Status::Stale));
        assert_eq!(doc_b.save(), "set-master-volume 500\n");
    }

    #[test]
    fn invalidate_marks_every_pending_proposal_stale_even_for_an_identical_document() {
        let doc = document(&["add-track"]);
        let mut proposals = Proposals::default();
        let first = proposals
            .propose(&doc, &Right, "one".into(), &lines(&["add-track"]))
            .unwrap();
        let second = proposals
            .propose(&doc, &Right, "two".into(), &lines(&["add-track"]))
            .unwrap();
        proposals.invalidate();
        assert_eq!(proposals.shown(&doc), None);
        assert_eq!(proposals.pending(&doc), 0);
        assert_eq!(proposals.status(first), Some(Status::Stale));
        assert_eq!(proposals.status(second), Some(Status::Stale));
    }

    #[test]
    fn a_failed_apply_leaves_the_document_unchanged_and_is_not_marked_applied() {
        let mut doc = document(&["add-track"]);
        let before = doc.clone();
        let mut proposals = Proposals::default();
        let id = proposals
            .propose(&doc, &Right, "partial".into(), &lines(&["add-track"]))
            .unwrap();
        // Inject a failing second command to exercise the atomic rollback path
        // in apply() directly.
        proposals.pending[0]
            .commands
            .push(Command::DeleteClip { id: 99 });

        let error = proposals.apply(&mut doc, &Right).unwrap_err();
        assert_eq!(error, ApplyError::Rejected(EditError::UnknownClip));
        assert_eq!(doc, before);
        assert_eq!(proposals.status(id), Some(Status::Stale));
        assert_ne!(proposals.status(id), Some(Status::Applied));
        assert_eq!(proposals.pending(&doc), 0);
    }

    /// A folder that records what it was asked for, and has it or not.
    #[derive(Default)]
    struct Asked {
        wrong: Cell<bool>,
        references: RefCell<Vec<Vec<Reference>>>,
    }

    impl Folder for Asked {
        fn project(&self) -> Option<PathBuf> {
            Some(PathBuf::from("/songs/song.pathos"))
        }

        fn check(&self, references: &[Reference]) -> Result<(), String> {
            self.references.borrow_mut().push(references.to_vec());
            if self.wrong.get() {
                return Err("asset: its file is missing".into());
            }
            Ok(())
        }
    }

    /// What the commands of a proposal or a finding refer to is checked when
    /// it arrives, once they are all accepted, and again when it is applied.
    /// What is missing only then leaves the proposal as it is.
    #[test]
    fn what_a_proposal_refers_to_is_checked_twice() {
        let before = document(&["add-track", "set-plugin 0 clap synth"]);
        let hash = |digit: &str| digit.repeat(64);
        let state = format!("set-plugin-state 0 {}", hash("b"));
        let freeze = format!("freeze-track 0 {} 10 48000 2", hash("a"));
        let commands = lines(&["mute-track 0", &state, &freeze]);
        let expected: Vec<Reference> = commands[1..]
            .iter()
            .map(|line| line.parse::<Edit>().unwrap().reference().unwrap())
            .collect();
        assert_eq!(
            expected[0],
            Reference::State(ContentHash::new(&hash("b")).unwrap())
        );
        let anchor = Anchor {
            track: None,
            start: 0,
            end: 1,
        };
        for anchor in [None, Some(anchor)] {
            let mut document = before.clone();
            let mut proposals = Proposals::default();
            let folder = Asked::default();
            let propose = |proposals: &mut Proposals, commands: &[String]| {
                let request = Request::Propose {
                    summary: String::new(),
                    commands: commands.to_vec(),
                    anchor,
                };
                proposals.handle(&before, &folder, request)
            };
            folder.wrong.set(true);
            let missing = "asset: its file is missing";
            assert_eq!(propose(&mut proposals, &commands), Response::error(missing));
            assert_eq!(proposals.shown(&document), None);
            assert_eq!(folder.references.take(), std::slice::from_ref(&expected));
            // A rejected command is reported without asking the folder.
            let rejected = [&commands[..], &lines(&["delete-clip 9"])].concat();
            let Response::Error { message } = propose(&mut proposals, &rejected) else {
                panic!("not refused");
            };
            assert!(message.ends_with("no such clip"), "{message}");
            assert_eq!(folder.references.take(), Vec::<Vec<Reference>>::new());

            folder.wrong.set(false);
            assert_eq!(
                propose(&mut proposals, &commands),
                Response::Proposed { id: 0 }
            );
            assert_eq!(folder.references.take(), std::slice::from_ref(&expected));

            folder.wrong.set(true);
            assert_eq!(
                proposals.apply(&mut document, &folder),
                Err(ApplyError::Reference(missing.into()))
            );
            assert_eq!(folder.references.take(), std::slice::from_ref(&expected));
            assert_eq!(document, before);
            assert_eq!(proposals.status(0), Some(Status::Pending));
            assert_eq!(proposals.shown(&document).unwrap().id, 0);

            folder.wrong.set(false);
            proposals.apply(&mut document, &folder).unwrap();
            assert_eq!(proposals.status(0), Some(Status::Applied));
            assert_eq!(document.edits().len(), 5);
        }
    }

    /// The file comes with its path, which tells where its assets are.
    #[test]
    fn the_file_request_gives_the_path_of_the_project() {
        let response =
            Proposals::default().handle(&document(&[]), &Asked::default(), Request::File);
        assert_eq!(
            response,
            Response::File {
                text: String::new(),
                path: Some("/songs/song.pathos".into()),
            }
        );
    }
}
