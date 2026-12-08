use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use pathos_core::{Command, Edit};

use super::*;
use crate::HostProgram;
use crate::find::{ScanProblem, System};
use crate::freeze::FreezeEnd;
use crate::freeze::traces::{edits, hash, song};

fn search(folders: Vec<PathBuf>) -> PluginSearch {
    PluginSearch {
        program: HostProgram::new("/nonexistent/pathos-plugin-host"),
        system: System::CURRENT,
        folders,
    }
}

fn jobs() -> Jobs {
    Jobs::new(Ok(search(Vec::new())))
}

fn folder() -> AssetFolder {
    AssetFolder::beside(Path::new("/music/song.pathos")).unwrap()
}

fn freeze_track(jobs: &mut Jobs, document: &Document, track: u64) -> Result<Job, NotStarted> {
    jobs.freeze(document, track, Some(folder()), None)
}

fn catalog(reason: &str) -> Catalog {
    let problem = ScanProblem {
        place: PathBuf::new(),
        reason: reason.to_owned(),
    };
    Catalog {
        plugins: Vec::new(),
        problems: vec![problem],
    }
}

/// The result of a freeze that has succeeded.
fn succeeds(job: &Job, document: &Document) -> JobNews {
    let JobKind::Freeze { track } = job.work.kind() else {
        panic!("a scan");
    };
    let command = Command::FreezeTrack {
        track,
        hash: hash("c"),
        frames: 5,
        rate: 48_000,
        channels: 2,
    };
    let request = FreezeRequest::new(document, track, Some(folder()), None).unwrap();
    let frozen = request.finished(hash("c"), command, None, FreezeEnd::Quiet);
    done(job, Ok(frozen))
}

fn done(job: &Job, result: Result<crate::freeze::FrozenTrack, FreezeError>) -> JobNews {
    let done = FreezeDone {
        catalog: Some(Arc::new(catalog("of the freeze"))),
        result,
    };
    JobNews {
        job: job.job,
        message: Message::Frozen(Box::new(done)),
    }
}

fn scanned(job: &Job, result: Result<Catalog, ScanError>) -> JobNews {
    JobNews {
        job: job.job,
        message: Message::Scanned(result),
    }
}

#[test]
fn a_freeze_that_fits_is_an_edit_and_ends_its_job() {
    let (mut jobs, document) = (jobs(), song());
    assert_eq!((jobs.running(), jobs.is_ending()), (None, false));
    assert_eq!(jobs.catalog(), None);
    let job = freeze_track(&mut jobs, &document, 1).unwrap();
    let kind = JobKind::Freeze { track: 1 };
    assert_eq!(jobs.running(), Some((kind, None)));
    let step = FreezeProgress::Rendering(7);
    let progress = JobNews {
        job: job.job,
        message: Message::Progress(step),
    };
    let heard = jobs.hear(progress, &document, Some(&folder()));
    assert!(matches!(heard, Outcome::Nothing), "{heard:?}");
    assert_eq!(jobs.running(), Some((kind, Some(step))));

    let Outcome::Frozen {
        track: 1,
        result: Ok(ready),
    } = jobs.hear(succeeds(&job, &document), &document, Some(&folder()))
    else {
        panic!("not frozen");
    };
    let Some(Edit::Apply(Command::FreezeTrack { track: 1, .. })) = ready.edit else {
        panic!("{:?}", ready.edit);
    };
    assert_eq!(jobs.running(), None);
    assert_eq!(jobs.catalog(), Some(&catalog("of the freeze")));
    // Its thread ends after that, which is no mistake.
    assert_eq!(jobs.ended(job.number()), None);
}

/// A stale or failed freeze gives its reason, and its catalog is kept.
#[test]
fn a_freeze_without_an_edit_gives_the_reason_and_the_catalog() {
    let mut document = song();
    for stale in [true, false] {
        let mut jobs = jobs();
        let job = freeze_track(&mut jobs, &document, 0).unwrap();
        let news = if stale {
            let news = succeeds(&job, &document);
            edits(&mut document, &["remove-note 0 0 60"]);
            news
        } else {
            done(&job, Err(FreezeError::Memory))
        };
        let Outcome::Frozen {
            track: 0,
            result: Err(error),
        } = jobs.hear(news, &document, Some(&folder()))
        else {
            panic!("no error");
        };
        let expected = if stale {
            StaleFreeze::TrackChanged.to_string()
        } else {
            FreezeError::Memory.to_string()
        };
        assert_eq!(error.to_string(), expected);
        assert_eq!(jobs.catalog(), Some(&catalog("of the freeze")));
        assert_eq!(jobs.running(), None);
    }
}

/// The document and the folder are the same, as after the same project was
/// opened again. The result still belongs to nobody.
#[test]
fn a_result_after_a_cancel_changes_nothing_but_the_catalog() {
    let (mut jobs, document) = (jobs(), song());
    let job = freeze_track(&mut jobs, &document, 0).unwrap();
    let kind = JobKind::Freeze { track: 0 };
    assert!(!job.cancel.is_cancelled().unwrap());
    assert_eq!(jobs.cancel(), Some(kind));
    assert!(job.cancel.is_cancelled().unwrap());
    assert_eq!(jobs.cancel(), None, "it was cancelled before");
    assert_eq!((jobs.running(), jobs.is_ending()), (None, true));

    // Its thread still writes, so no other one starts.
    let ending = jobs.scan().unwrap_err();
    assert!(matches!(ending, NotStarted::Ending), "{ending:?}");
    let heard = jobs.hear(succeeds(&job, &document), &document, Some(&folder()));
    assert!(matches!(heard, Outcome::Nothing), "{heard:?}");
    assert_eq!((jobs.running(), jobs.is_ending()), (None, false));
    assert_eq!(jobs.catalog(), Some(&catalog("of the freeze")));
    assert!(jobs.scan().is_ok());
    assert!(jobs.cancel().is_some());
}

/// What an old job says does not change a newer one, whatever it says.
#[test]
fn an_old_job_changes_nothing() {
    let (mut jobs, document) = (jobs(), song());
    let old = freeze_track(&mut jobs, &document, 0).unwrap();
    assert_eq!(jobs.ended(old.number()), Some(JobKind::Freeze { track: 0 }));
    assert!(old.cancel.is_cancelled().unwrap(), "it was dropped");
    let new = freeze_track(&mut jobs, &document, 1).unwrap();
    assert_ne!(old.number(), new.number());
    let progress = JobNews {
        job: old.job,
        message: Message::Progress(FreezeProgress::Saving),
    };
    let news = [
        progress,
        succeeds(&old, &document),
        done(&old, Err(FreezeError::Memory)),
        scanned(&old, Ok(catalog("old"))),
    ];
    for news in news {
        let heard = jobs.hear(news, &document, Some(&folder()));
        assert!(matches!(heard, Outcome::Nothing), "{heard:?}");
    }
    assert_eq!(jobs.ended(old.number()), None);
    let kind = JobKind::Freeze { track: 1 };
    assert_eq!(jobs.running(), Some((kind, None)));
    assert_eq!(jobs.catalog(), None);
    assert!(!new.cancel.is_cancelled().unwrap());
    drop(jobs);
    assert!(new.cancel.is_cancelled().unwrap(), "the window is gone");
}

#[test]
fn a_scan_gives_a_catalog_or_an_error_that_keeps_the_last_one() {
    let (mut jobs, document) = (jobs(), song());
    let job = jobs.scan().unwrap();
    assert_eq!(jobs.running(), Some((JobKind::Scan, None)));
    let heard = jobs.hear(scanned(&job, Ok(catalog("first"))), &document, None);
    assert!(matches!(heard, Outcome::Scanned(Ok(()))), "{heard:?}");
    assert_eq!(jobs.catalog(), Some(&catalog("first")));

    let job = jobs.scan().unwrap();
    assert_eq!(job.catalog.as_deref(), Some(&catalog("first")));
    let failed = scanned(&job, Err(ScanError::TooManyFiles(1)));
    let heard = jobs.hear(failed, &document, None);
    assert!(matches!(heard, Outcome::Scanned(Err(_))), "{heard:?}");
    assert_eq!(jobs.catalog(), Some(&catalog("first")));
    assert_eq!(jobs.running(), None);

    let job = jobs.scan().unwrap();
    jobs.cancel();
    let heard = jobs.hear(scanned(&job, Ok(catalog("second"))), &document, None);
    assert!(matches!(heard, Outcome::Nothing), "{heard:?}");
    assert_eq!(jobs.catalog(), Some(&catalog("second")));
    assert!(!jobs.is_ending());
}

/// Jobs made with a catalog have it, and their first job starts with it.
#[test]
fn jobs_with_a_catalog_start_with_it() {
    let mut jobs = Jobs::with_catalog(Ok(search(Vec::new())), catalog("given"));
    assert_eq!(jobs.catalog(), Some(&catalog("given")));
    assert_eq!(jobs.running(), None);
    let job = jobs.scan().unwrap();
    assert_eq!(job.number(), 1);
    assert_eq!(job.catalog.as_deref(), Some(&catalog("given")));
}

#[test]
fn only_one_job_runs_and_each_reason_is_given() {
    let (mut jobs, document) = (jobs(), song());
    let unsaved = jobs.freeze(&document, 0, None, None).unwrap_err();
    assert_eq!(unsaved.to_string(), FreezeError::Unsaved.to_string());
    assert_eq!(jobs.running(), None);

    let _job = jobs.scan().unwrap();
    for busy in [
        jobs.scan().unwrap_err(),
        freeze_track(&mut jobs, &document, 0).unwrap_err(),
    ] {
        assert!(matches!(busy, NotStarted::Busy), "{busy:?}");
        assert!(busy.to_string().contains("another search or freeze runs"));
    }
    jobs.cancel();
    let ending = jobs.scan().unwrap_err().to_string();
    assert!(ending.contains("still ends"), "{ending}");
    let error = NotStarted::Io(io::Error::other("no more files"));
    assert_eq!(error.to_string(), "no more files");

    let mut jobs = Jobs::new(Err("no program".to_owned()));
    for error in [
        jobs.scan().unwrap_err(),
        freeze_track(&mut jobs, &document, 0).unwrap_err(),
    ] {
        assert_eq!(error.to_string(), "no program");
    }
    assert_eq!(jobs.running(), None);
    let nowhere = Jobs::default().scan().unwrap_err().to_string();
    assert_eq!(nowhere, "there is no place to search for plugins");
}

const LIMIT: Duration = Duration::from_secs(15);

/// Starts `job` and gives what it says. It is all there once the thread has
/// dropped its end of the channel.
fn start(job: Job) -> mpsc::Receiver<JobNews> {
    let (sender, news) = mpsc::channel();
    let say = move |news| sender.send(news).unwrap();
    job.start(say).unwrap();
    news
}

/// The folders are not those of the user, and no host can start.
#[test]
fn a_job_runs_on_a_thread_of_its_own_and_gives_its_result_last() {
    let document = song();
    let folders = vec![PathBuf::from("/nonexistent/plugins")];
    let mut jobs = Jobs::new(Ok(search(folders)));
    let news = start(jobs.scan().unwrap());
    let last = news.recv_timeout(LIMIT).unwrap();
    let heard = jobs.hear(last, &document, None);
    assert!(matches!(heard, Outcome::Scanned(Ok(()))), "{heard:?}");
    let closed = news.recv_timeout(LIMIT);
    assert!(closed.is_err(), "{closed:?}");
    assert_eq!(jobs.catalog(), Some(&Catalog::default()));

    // The catalog from before does not have the plugin, so there is a scan.
    let news = start(freeze_track(&mut jobs, &document, 2).unwrap());
    let scanning = news.recv_timeout(LIMIT).unwrap();
    jobs.hear(scanning, &document, Some(&folder()));
    let kind = JobKind::Freeze { track: 2 };
    assert_eq!(jobs.running(), Some((kind, Some(FreezeProgress::Scanning))));
    let last = news.recv_timeout(LIMIT).unwrap();
    let Outcome::Frozen {
        track: 2,
        result: Err(error),
    } = jobs.hear(last, &document, Some(&folder()))
    else {
        panic!("no error");
    };
    assert!(error.to_string().contains("was not found"), "{error}");
}

/// A panic drops the end of the channel without a result.
#[test]
fn a_thread_that_panics_ends_its_job() {
    let document = song();
    let mut jobs = jobs();
    let job = freeze_track(&mut jobs, &document, 0).unwrap();
    let number = job.number();
    let (sender, news) = mpsc::channel::<String>();
    let say = move |_| {
        let name = std::thread::current().name().map(str::to_owned);
        sender.send(name.unwrap()).unwrap();
        panic!("this test panics here");
    };
    job.start(say).unwrap();
    assert_eq!(news.recv_timeout(LIMIT).as_deref(), Ok("plugins"));
    assert!(news.recv_timeout(LIMIT).is_err());
    assert_eq!(jobs.ended(number), Some(JobKind::Freeze { track: 0 }));
    assert_eq!(jobs.running(), None);

    // A cancelled job that ends without a result is no mistake.
    let job = jobs.scan().unwrap();
    jobs.cancel();
    assert_eq!(jobs.ended(job.number()), None);
    assert!(!jobs.is_ending());
}
