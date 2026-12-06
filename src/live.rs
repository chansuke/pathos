//! The plugins that play live in the window (ADR 41). [`Live`] keeps the
//! session of `pathos-live`, which decides, and carries out its plans: it
//! makes the starts that the window spawns, ends the runs that stop, and
//! gives playback the audio thread's end of each run that is ready. A run
//! starts only after the user's click on `Load` or `Load all`, or again
//! after one that the user allowed has ended.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pathos_assets::AssetFolder;
use pathos_live::session::{Click, News, NotLoaded, Plan, Session, Status, What};
use pathos_live::voice::Voice;
use pathos_playback::live::{Format, LiveEnds, LiveReport, LiveState};
use pathos_plugins::live::{LiveNews, LiveRun, LiveStart, Said};

/// The last run of a track's plugin.
struct Run {
    document: u64,
    run: u64,
    file: PathBuf,
    format: Format,
    report: Arc<LiveReport>,
    /// Its thread, until it has ended. Dropping it ends the host.
    thread: Option<LiveRun>,
}

/// A click that waits for its turn, and the blocks that its run gets.
struct Queued {
    click: Click,
    format: Format,
}

/// The live plugins of the window's document.
#[derive(Default)]
pub struct Live {
    session: Session,
    runs: BTreeMap<u64, Run>,
    ends: LiveEnds,
    /// The clicks whose runs start one after another, so that the plugins
    /// do not all load at once.
    queue: VecDeque<Queued>,
    /// The runs to start, which the window takes.
    starts: Vec<LiveStart>,
    /// Why the last click on a track started nothing.
    refused: BTreeMap<u64, String>,
    /// The time of the window when it last looked.
    now: Duration,
}

impl fmt::Debug for Live {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Live")
            .field("session", &self.session)
            .field("runs", &self.runs.keys().collect::<Vec<_>>())
            .field("refused", &self.refused)
            .finish_non_exhaustive()
    }
}

impl Live {
    /// The user's click on `Load` for `track`, whose plugin is that of
    /// `voice`.
    pub fn click(&self, track: u64, voice: &Voice) -> Click {
        self.session.click(track, voice)
    }

    /// Puts `clicks` after those that wait. Their runs get blocks of
    /// `format`.
    /// A click on a track whose plugin runs, or whose click waits, starts no
    /// other copy.
    pub fn queue(&mut self, clicks: Vec<Click>, format: Format) {
        for click in clicks {
            let track = click.track();
            let runs = matches!(
                self.status(track),
                Status::Loading | Status::Live | Status::Restarting
            );
            if runs || self.is_queued(track) {
                self.refused.insert(track, NotLoaded::Running.to_string());
                continue;
            }
            self.refused.remove(&track);
            self.queue.push_back(Queued { click, format });
        }
    }

    /// Forgets the clicks that wait, such as when the search that they wait
    /// for has failed.
    pub fn clear_queue(&mut self) {
        self.queue.clear();
    }

    /// Whether a click on `track` waits for its turn.
    pub fn is_queued(&self, track: u64) -> bool {
        self.queue
            .iter()
            .any(|queued| queued.click.track() == track)
    }

    /// Starts the run of the next click that waits, once no plugin loads.
    /// `resolve` gives the voice of the click's track now and the file of
    /// its plugin, or why it has none. A click that starts nothing gives
    /// its turn to the next.
    pub fn advance(
        &mut self,
        mut resolve: impl FnMut(&Click) -> Result<(Voice, PathBuf), String>,
        folder: Option<&AssetFolder>,
    ) {
        while !self.is_loading() {
            let Some(Queued { click, format }) = self.queue.pop_front() else {
                return;
            };
            let track = click.track();
            let loaded = resolve(&click).and_then(|(voice, file)| {
                let plan = self.session.load(click, voice, file);
                plan.map_err(|error| error.to_string())
            });
            match loaded {
                Ok(plan) => self.carry_out(plan, folder, Some(format)),
                Err(reason) => {
                    self.refused.insert(track, reason);
                }
            }
        }
    }

    fn is_loading(&self) -> bool {
        let loading = |track: &u64| self.session.status(*track) == Status::Loading;
        self.runs.keys().any(loading)
    }

    /// Ends the run of `track` and what the user allowed for it.
    pub fn unload(&mut self, track: u64) {
        self.queue.retain(|queued| queued.click.track() != track);
        self.refused.remove(&track);
        self.session.unload(track);
        self.stop(track);
        self.runs.remove(&track);
    }

    /// Ends every run, for another document.
    pub fn open(&mut self) {
        self.session.open();
        self.runs.clear();
        self.ends = LiveEnds::default();
        self.queue.clear();
        self.starts.clear();
        self.refused.clear();
    }

    /// Brings each run to the voice of its track after an edit. Until a
    /// host can take a new voice, a run whose voice changed starts again
    /// with it, from the file of the run.
    pub fn sync(
        &mut self,
        voice_of: impl FnMut(u64) -> Option<Voice>,
        folder: Option<&AssetFolder>,
    ) {
        for plan in self.session.sync(voice_of) {
            let Plan::Voice { track, voice, .. } = plan else {
                self.carry_out(plan, folder, None);
                continue;
            };
            let Some(run) = self.runs.get(&track) else {
                continue;
            };
            let (file, format) = (run.file.clone(), run.format);
            self.session.unload(track);
            self.stop(track);
            let click = self.session.click(track, &voice);
            if let Ok(plan) = self.session.load(click, voice, file) {
                self.carry_out(plan, folder, Some(format));
            }
        }
    }

    /// Forgets the live states of the tracks after the first `count`.
    pub fn keep(&mut self, count: usize) {
        self.ends.keep(count);
    }

    /// Starts each run whose wait has ended at `now`.
    pub fn poll(&mut self, now: Duration, folder: Option<&AssetFolder>) {
        self.now = now;
        for plan in self.session.poll(now) {
            self.carry_out(plan, folder, None);
        }
    }

    /// When a run that ended starts again.
    pub fn next_retry(&self) -> Option<Duration> {
        self.session.next_retry()
    }

    /// The runs to start, which the window spawns and then passes to
    /// [`spawned`](Self::spawned).
    pub fn take_starts(&mut self) -> Vec<LiveStart> {
        std::mem::take(&mut self.starts)
    }

    /// Takes the thread of `track`'s `run`, or why it did not start.
    pub fn spawned(&mut self, track: u64, run: u64, thread: io::Result<LiveRun>, now: Duration) {
        match thread {
            Ok(thread) => {
                if let Some(current) = self.runs.get_mut(&track).filter(|it| it.run == run) {
                    current.thread = Some(thread);
                }
            }
            Err(error) => {
                let current = self.runs.get(&track).filter(|it| it.run == run);
                if let Some(document) = current.map(|it| it.document) {
                    let what = What::Failed(error.to_string());
                    self.heard(document, track, run, what, now);
                }
            }
        }
    }

    /// Takes what a run says at `now`. Returns whether playback changes.
    pub fn hear(&mut self, news: LiveNews, now: Duration) -> bool {
        let LiveNews {
            document,
            track,
            run,
            said,
        } = news;
        match said {
            Said::Ready { playback, latency } => {
                let end = |format, report| LiveState::new(Box::new(playback), format, report);
                self.ready(document, track, run, latency, now, end)
            }
            Said::Restarting => self.heard(document, track, run, What::Restarting, now),
            Said::Restarted { latency } => {
                let current = self.heard(document, track, run, What::Restarted, now);
                if current {
                    self.ends.set_latency(track as usize, run, latency);
                }
                current
            }
            Said::Ended(reason) => self.heard(document, track, run, What::Ended(reason), now),
            Said::Failed(reason) => self.heard(document, track, run, What::Failed(reason), now),
        }
    }

    /// `track`'s `run` plays, with `latency`, through the state that `end`
    /// makes, if it is current. Returns whether it was.
    pub fn ready(
        &mut self,
        document: u64,
        track: u64,
        run: u64,
        latency: u32,
        now: Duration,
        end: impl FnOnce(Format, Arc<LiveReport>) -> LiveState,
    ) -> bool {
        let news = News {
            document,
            track,
            run,
            what: What::Ready,
        };
        if !self.session.hear(news, now) {
            return false;
        }
        let Some(current) = self.runs.get(&track).filter(|it| it.run == run) else {
            return false;
        };
        let state = end(current.format, current.report.clone());
        self.ends.put(track as usize, run, latency, state);
        true
    }

    /// Takes what `track`'s `run` says other than that it is ready. Returns
    /// whether it was current.
    pub fn heard(
        &mut self,
        document: u64,
        track: u64,
        run: u64,
        what: What,
        now: Duration,
    ) -> bool {
        let ended = matches!(what, What::Ended(_) | What::Failed(_));
        let news = News {
            document,
            track,
            run,
            what,
        };
        if !self.session.hear(news, now) {
            return false;
        }
        if ended {
            self.ends.remove(track as usize);
            if let Some(current) = self.runs.get_mut(&track) {
                current.thread = None;
            }
        }
        true
    }

    /// The live states for the next snapshot.
    pub fn ends(&mut self) -> &mut LiveEnds {
        &mut self.ends
    }

    pub fn status(&self, track: u64) -> Status {
        self.session.status(track)
    }

    /// Why the last click on `track` started nothing, and why its runs
    /// ended since, the first first.
    pub fn errors(&self, track: u64) -> Vec<String> {
        let refused = self.refused.get(&track).cloned();
        let ended = self.session.errors(track).iter().cloned();
        refused.into_iter().chain(ended).collect()
    }

    /// What the panel says of `track`'s plugin.
    pub fn describe(&self, track: u64) -> String {
        if self.is_queued(track) {
            return "Waits to load".to_owned();
        }
        match self.status(track) {
            Status::Off => "Not loaded".to_owned(),
            Status::Loading => "Loading".to_owned(),
            Status::Restarting => "Restarting".to_owned(),
            Status::Failed => "Failed".to_owned(),
            Status::Retry { at } => {
                let wait = at.saturating_sub(self.now).as_secs_f64().ceil();
                format!("Plugin ended - starts again in {wait} s")
            }
            Status::Live => {
                let report = self.runs.get(&track).map(|run| &run.report);
                let counts = report.map_or([0; 3], |it| [it.late(), it.failed(), it.unsent()]);
                let names = ["late blocks", "failed blocks", "blocks not sent"];
                let mut said = "Live".to_owned();
                for (count, name) in counts.into_iter().zip(names) {
                    if count > 0 {
                        said += &format!(" - {count} {name}");
                    }
                }
                said
            }
        }
    }

    /// Starts or stops what `plan` says. A start gets the blocks of
    /// `format`, or those of the run before.
    fn carry_out(&mut self, plan: Plan, folder: Option<&AssetFolder>, format: Option<Format>) {
        match plan {
            Plan::Start {
                document,
                track,
                run,
                voice,
                file,
                ..
            } => {
                let before = self.runs.get(&track).map(|run| run.format);
                let Some(format) = format.or(before) else {
                    return;
                };
                self.stop(track);
                self.runs.insert(
                    track,
                    Run {
                        document,
                        run,
                        file: file.clone(),
                        format,
                        report: Arc::default(),
                        thread: None,
                    },
                );
                self.starts.push(LiveStart {
                    document,
                    track,
                    run,
                    voice,
                    file,
                    folder: folder.cloned(),
                    rate: format.rate,
                    block: format.block as u32,
                });
            }
            Plan::Stop { track, .. } => self.stop(track),
            // A new voice is a new run: see `sync`.
            Plan::Voice { .. } => {}
        }
    }

    /// Ends the thread of `track` and takes its plugin out of playback.
    fn stop(&mut self, track: u64) {
        if let Some(run) = self.runs.get_mut(&track) {
            run.thread = None;
        }
        self.starts.retain(|start| start.track != track);
        self.ends.remove(track as usize);
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use pathos_core::{Document, Edit, PluginFormat, Project};
    use pathos_plugin_ipc::block::{Event, Frame, Transport};
    use pathos_plugin_ipc::ring::{Link, Played};

    use super::*;

    const FORMAT: Format = Format {
        rate: NonZeroU32::new(48_000).unwrap(),
        block: 512,
    };

    const NOW: Duration = Duration::from_secs(1);

    /// A link to a host that has ended.
    struct Gone;

    impl Link for Gone {
        fn exchange(
            &mut self,
            _: &[Event],
            _: Option<Transport>,
            _: bool,
            _: &mut [Frame],
        ) -> Played {
            Played::Ended
        }
    }

    fn end(format: Format, report: Arc<LiveReport>) -> LiveState {
        LiveState::new(Box::new(Gone), format, report)
    }

    fn project(lines: &[&str]) -> Project {
        let mut document = Document::default();
        for line in lines {
            document.edit(line.parse::<Edit>().unwrap()).unwrap();
        }
        document.history().present().clone()
    }

    const TWO: [&str; 4] = [
        "add-track",
        "set-plugin 0 clap synth",
        "add-track",
        "set-plugin 1 clap bass",
    ];

    fn file(track: u64) -> PathBuf {
        PathBuf::from(format!("/plugins/{track}.clap"))
    }

    /// Finds the plugin of each track in a file named by the track.
    fn found(project: &Project) -> impl FnMut(&Click) -> Result<(Voice, PathBuf), String> {
        move |click| {
            let voice = Voice::of(project, click.track()).ok_or("no plugin")?;
            Ok((voice, file(click.track())))
        }
    }

    /// Clicks `Load` for `track` of `project`.
    fn load(live: &mut Live, project: &Project, track: u64) {
        let voice = Voice::of(project, track).unwrap();
        live.queue(vec![live.click(track, &voice)], FORMAT);
        live.advance(found(project), None);
    }

    /// The tracks, the runs and the files of the starts that wait.
    fn starts(live: &mut Live) -> Vec<(u64, u64, PathBuf)> {
        let starts = live.take_starts().into_iter();
        starts.map(|it| (it.track, it.run, it.file)).collect()
    }

    fn played(live: &mut Live, tracks: usize) -> Vec<bool> {
        let ends = live.ends().of(tracks).into_iter();
        ends.map(|end| end.is_some()).collect()
    }

    /// One click starts one run, with the blocks of the device. It plays
    /// once it is ready, and a click while it loads starts no other copy.
    /// Unload ends it, and what its run says then changes nothing.
    #[test]
    fn a_click_starts_one_run_and_unload_ends_it() {
        let project = project(&TWO);
        let mut live = Live::default();
        assert_eq!(live.status(0), Status::Off);
        load(&mut live, &project, 0);
        let started = live.take_starts();
        assert_eq!(started.len(), 1);
        let start = &started[0];
        assert_eq!((start.document, start.track, start.run), (0, 0, 1));
        assert_eq!(
            (start.file.clone(), start.rate, start.block),
            (file(0), FORMAT.rate, 512)
        );
        assert_eq!(start.voice, Voice::of(&project, 0).unwrap());
        assert_eq!(live.status(0), Status::Loading);
        assert_eq!(played(&mut live, 2), [false, false]);

        load(&mut live, &project, 0);
        assert_eq!(starts(&mut live), []);
        let running = "the plugin of this track is loaded already; unload it first";
        assert_eq!(live.errors(0), [running]);

        assert!(live.ready(0, 0, 1, 0, NOW, end));
        assert_eq!(live.status(0), Status::Live);
        assert_eq!(played(&mut live, 2), [true, false]);

        live.unload(0);
        assert_eq!(live.status(0), Status::Off);
        assert_eq!(live.errors(0), Vec::<String>::new());
        assert_eq!(played(&mut live, 2), [false, false]);
        assert!(!live.heard(0, 0, 1, What::Ended("gone".into()), NOW));
        let called = |_, _| panic!("an old run gives no state");
        assert!(!live.ready(0, 0, 1, 0, NOW, called));
        assert_eq!(starts(&mut live), []);
    }

    /// Another document ends every run, and what they say is old. A start
    /// that the window has not taken yet is not taken.
    #[test]
    fn another_document_ends_every_run() {
        let project = project(&TWO);
        let mut live = Live::default();
        load(&mut live, &project, 0);
        assert_eq!(starts(&mut live).len(), 1);
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        load(&mut live, &project, 1);
        live.open();
        assert_eq!(starts(&mut live), []);
        assert_eq!([live.status(0), live.status(1)], [Status::Off; 2]);
        assert_eq!(played(&mut live, 2), [false, false]);
        let called = |_, _| panic!("an old document gives no state");
        assert!(!live.ready(0, 1, 2, 0, NOW, called));
        assert!(!live.heard(0, 0, 1, What::Restarting, NOW));

        // The same track of the new document starts only with a new click.
        load(&mut live, &project, 0);
        let start = live.take_starts().remove(0);
        assert_eq!((start.document, start.run), (1, 3));
    }

    /// A thread that does not start fails its run with the reason, and a
    /// thread that starts is ended with the run.
    #[test]
    fn a_run_whose_thread_does_not_start_fails() {
        let project = project(&TWO);
        let mut live = Live::default();
        load(&mut live, &project, 0);
        assert_eq!(starts(&mut live).len(), 1);
        live.spawned(0, 1, Err(io::Error::other("no threads")), NOW);
        assert_eq!(live.status(0), Status::Failed);
        assert_eq!(live.errors(0), ["no threads"]);
        // The user can try again.
        load(&mut live, &project, 0);
        assert_eq!(starts(&mut live), [(0, 2, file(0))]);
        // An old run's thread is not kept.
        live.spawned(0, 1, Err(io::Error::other("old")), NOW);
        assert_eq!(live.status(0), Status::Loading);
    }

    /// A run whose voice changes starts again with it, from its file and
    /// with its blocks, until a host takes a new voice. One that loses its
    /// plugin ends, and a track that was not loaded starts nothing.
    #[test]
    fn a_new_voice_starts_the_run_again() {
        let before = project(&TWO);
        let mut live = Live::default();
        load(&mut live, &before, 0);
        assert_eq!(starts(&mut live).len(), 1);
        assert!(live.ready(0, 0, 1, 0, NOW, end));

        let after =
            project(&[&TWO[..], &["set-plugin-parameter 0 3 4607182418800017408"]].concat());
        let voice = |track| Voice::of(&after, track);
        live.sync(voice, None);
        let restarted = live.take_starts();
        assert_eq!(restarted.len(), 1);
        assert_eq!((restarted[0].track, restarted[0].run), (0, 2));
        assert_eq!(restarted[0].voice, voice(0).unwrap());
        assert_eq!(restarted[0].file, file(0));
        assert_eq!(live.status(0), Status::Loading);
        assert_eq!(played(&mut live, 2), [false, false]);
        live.sync(voice, None);
        assert_eq!(starts(&mut live), []);

        let removed = project(&[&TWO[..], &["remove-plugin 0"]].concat());
        live.sync(|track| Voice::of(&removed, track), None);
        assert_eq!(starts(&mut live), []);
        assert_eq!(live.status(0), Status::Off);
        assert_eq!(PluginFormat::Clap, voice(1).unwrap().format);
    }
}
