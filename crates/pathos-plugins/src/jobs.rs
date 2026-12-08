//! The one scan or freeze that runs, each on a thread of its own. The window
//! keeps [`Jobs`], starts each [`Job`] that they give, and passes what it
//! says to [`Jobs::hear`]. Nothing here waits but the thread of a job.

use std::fmt;
use std::io;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::thread;

use pathos_assets::AssetFolder;
use pathos_core::Document;
use pathos_plugin_ipc::wait::Cancel;

use crate::find::{Catalog, PluginSearch, SCAN_LIMIT, ScanError, scan};
use crate::freeze::{
    FreezeDone, FreezeError, FreezeLimits, FreezeProgress, FreezeRequest, Ready, StaleFreeze,
    freeze,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Scan,
    Freeze { track: u64 },
}

/// Why a job cannot start.
#[derive(Debug)]
pub enum NotStarted {
    /// Another one runs.
    Busy,
    /// One that was cancelled still ends a step.
    Ending,
    /// The program that loads plugins cannot be looked for.
    Search(String),
    Freeze(FreezeError),
    Io(io::Error),
}

impl fmt::Display for NotStarted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => write!(f, "another search or freeze runs; cancel it first"),
            Self::Ending => write!(f, "the cancelled search or freeze still ends; try again"),
            Self::Search(reason) => f.write_str(reason),
            Self::Freeze(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for NotStarted {}

/// Why a freeze has no result for the document.
#[derive(Debug)]
pub enum NotFrozen {
    Failed(FreezeError),
    Stale(StaleFreeze),
}

impl fmt::Display for NotFrozen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(error) => error.fmt(f),
            Self::Stale(stale) => stale.fmt(f),
        }
    }
}

impl std::error::Error for NotFrozen {}

/// What a job says, with the number of the job. The last one is its result.
#[derive(Debug)]
pub struct JobNews {
    job: u64,
    message: Message,
}

#[derive(Debug)]
enum Message {
    Progress(FreezeProgress),
    Scanned(Result<Catalog, ScanError>),
    Frozen(Box<FreezeDone>),
}

/// What the window does after [`Jobs::hear`].
#[derive(Debug)]
pub enum Outcome {
    /// The job goes on, or it was cancelled and nobody waits for its result.
    Nothing,
    Scanned(Result<(), ScanError>),
    Frozen {
        track: u64,
        result: Result<Ready, NotFrozen>,
    },
}

/// The job whose thread has not ended. It is cancelled when it is dropped, so
/// no host outlives the window.
#[derive(Debug)]
struct Running {
    job: u64,
    kind: JobKind,
    progress: Option<FreezeProgress>,
    cancel: Cancel,
    /// Nobody waits for its result.
    cancelled: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The running job, and the catalog of this session.
#[derive(Debug)]
pub struct Jobs {
    search: Result<PluginSearch, String>,
    catalog: Option<Arc<Catalog>>,
    running: Option<Running>,
    /// The number of the last job.
    last: u64,
}

/// Jobs that cannot start, since nothing says where to search.
impl Default for Jobs {
    fn default() -> Self {
        Self::new(Err("there is no place to search for plugins".to_owned()))
    }
}

impl Jobs {
    /// Jobs that search as `search` says, or cannot start for its reason.
    /// This starts none.
    pub fn new(search: Result<PluginSearch, String>) -> Self {
        Self {
            search,
            catalog: None,
            running: None,
            last: 0,
        }
    }

    /// Jobs as [`new`](Self::new) gives them, whose session has found
    /// `catalog` already.
    pub fn with_catalog(search: Result<PluginSearch, String>, catalog: Catalog) -> Self {
        Self {
            catalog: Some(Arc::new(catalog)),
            ..Self::new(search)
        }
    }

    /// What the last scan of this session has found.
    pub fn catalog(&self) -> Option<&Catalog> {
        self.catalog.as_deref()
    }

    /// The job whose result is waited for, and how far its freeze is.
    pub fn running(&self) -> Option<(JobKind, Option<FreezeProgress>)> {
        let running = self.running.as_ref().filter(|running| !running.cancelled);
        running.map(|running| (running.kind, running.progress))
    }

    /// Whether a job that was cancelled still ends its last step.
    pub fn is_ending(&self) -> bool {
        self.running.as_ref().is_some_and(|it| it.cancelled)
    }

    /// Makes a job that lists the installed plugins. Start it.
    pub fn scan(&mut self) -> Result<Job, NotStarted> {
        self.begin(|| Ok(Work::Scan))
    }

    /// Makes a job that freezes `track` of `document` as it is now; see
    /// [`FreezeRequest::new`]. Start it.
    pub fn freeze(
        &mut self,
        document: &Document,
        track: u64,
        folder: Option<AssetFolder>,
        playback_rate: Option<NonZeroU32>,
    ) -> Result<Job, NotStarted> {
        self.begin(|| {
            let request = FreezeRequest::new(document, track, folder, playback_rate)?;
            Ok(Work::Freeze(Box::new(request)))
        })
    }

    fn begin(
        &mut self,
        work: impl FnOnce() -> Result<Work, FreezeError>,
    ) -> Result<Job, NotStarted> {
        match &self.running {
            Some(running) if running.cancelled => return Err(NotStarted::Ending),
            Some(_) => return Err(NotStarted::Busy),
            None => {}
        }
        let work = work().map_err(NotStarted::Freeze)?;
        let search = self.search.clone().map_err(NotStarted::Search)?;
        let cancel = Cancel::new().map_err(NotStarted::Io)?;
        self.last += 1;
        self.running = Some(Running {
            job: self.last,
            kind: work.kind(),
            progress: None,
            cancel: cancel.clone(),
            cancelled: false,
        });
        Ok(Job {
            job: self.last,
            work,
            search,
            catalog: self.catalog.clone(),
            cancel,
        })
    }

    /// Cancels the running job. Its result is ignored, also if it has one
    /// already. Call this too when another document is opened. No other job
    /// can start until the thread of this one ends. Returns what it did,
    /// unless it was cancelled before.
    pub fn cancel(&mut self) -> Option<JobKind> {
        let running = self.running.as_mut().filter(|it| !it.cancelled)?;
        running.cancelled = true;
        running.cancel.cancel();
        Some(running.kind)
    }

    /// Takes what a job says. `document` and `folder` are those of the
    /// window now, which is the window's document since the job began, or
    /// else [`cancel`](Self::cancel) was called. What an old job says changes
    /// nothing. A new catalog is kept even if the freeze failed, since it
    /// does not belong to a document.
    pub fn hear(
        &mut self,
        news: JobNews,
        document: &Document,
        folder: Option<&AssetFolder>,
    ) -> Outcome {
        let Some(running) = self.running.as_mut().filter(|it| it.job == news.job) else {
            return Outcome::Nothing;
        };
        let cancelled = running.cancelled;
        let track = match running.kind {
            JobKind::Scan => None,
            JobKind::Freeze { track } => Some(track),
        };
        let (catalog, outcome) = match (news.message, track) {
            (Message::Progress(progress), _) => {
                running.progress = Some(progress);
                return Outcome::Nothing;
            }
            (Message::Scanned(Ok(catalog)), _) => {
                (Some(Arc::new(catalog)), Outcome::Scanned(Ok(())))
            }
            (Message::Scanned(Err(error)), _) => (None, Outcome::Scanned(Err(error))),
            (Message::Frozen(done), Some(track)) => {
                let frozen = done.result.map_err(NotFrozen::Failed);
                let result = frozen.and_then(|frozen| {
                    let ready = frozen.ready(document, folder);
                    ready.map_err(NotFrozen::Stale)
                });
                (done.catalog, Outcome::Frozen { track, result })
            }
            (Message::Frozen(done), None) => (done.catalog, Outcome::Nothing),
        };
        self.running = None;
        if let Some(catalog) = catalog {
            self.catalog = Some(catalog);
        }
        if cancelled { Outcome::Nothing } else { outcome }
    }

    /// Says that the thread of `job` has ended or could not start. If that
    /// job has given no result and was not cancelled, it stopped by a
    /// mistake, and this returns what it did.
    pub fn ended(&mut self, job: u64) -> Option<JobKind> {
        let running = self.running.take_if(|running| running.job == job)?;
        (!running.cancelled).then_some(running.kind)
    }
}

#[derive(Debug)]
enum Work {
    Scan,
    Freeze(Box<FreezeRequest>),
}

impl Work {
    fn kind(&self) -> JobKind {
        match self {
            Self::Scan => JobKind::Scan,
            Self::Freeze(request) => JobKind::Freeze {
                track: request.track(),
            },
        }
    }
}

/// A job that has not started. It owns everything that it needs.
#[derive(Debug)]
pub struct Job {
    job: u64,
    work: Work,
    search: PluginSearch,
    catalog: Option<Arc<Catalog>>,
    cancel: Cancel,
}

impl Job {
    /// Its number, for [`Jobs::ended`].
    pub fn number(&self) -> u64 {
        self.job
    }

    /// Runs it on a new thread, which calls `say` and drops it at its end,
    /// also if it panics. Call [`Jobs::ended`] then, or after an error here.
    pub fn start(self, say: impl Fn(JobNews) + Send + 'static) -> io::Result<()> {
        let thread = thread::Builder::new().name("plugins".to_owned());
        thread.spawn(move || self.run(say)).map(drop)
    }

    fn run(self, say: impl Fn(JobNews)) {
        let Self {
            job,
            work,
            search,
            catalog,
            cancel,
        } = self;
        let say = |message| say(JobNews { job, message });
        let result = match work {
            Work::Scan => Message::Scanned(scan(&search, SCAN_LIMIT, &cancel)),
            Work::Freeze(request) => {
                let limits = FreezeLimits::default();
                let progress = |step| say(Message::Progress(step));
                let done = freeze(*request, &search, catalog, &limits, &cancel, progress);
                Message::Frozen(Box::new(done))
            }
        };
        say(result);
    }
}

#[cfg(test)]
mod tests;
