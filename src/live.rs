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
use pathos_core::{Command, Project};
use pathos_live::gesture::Change;
use pathos_live::session::{
    Captured, Changed, Click, Fixed, News, NotLoaded, Offer, Plan, Session, Status, Unkept, What,
};
use pathos_live::voice::{Sync, Voice};
use pathos_playback::live::{Format, LiveEnds, LiveReport, LiveState};
use pathos_plugins::live::{Change as HostChange, LiveNews, LiveRun, LiveStart, Parameter, Said};

/// How long a track says `LATE` after a block of its plugin was late.
pub const LATE_SHOWN: Duration = Duration::from_secs(2);

/// Why a capture is not kept when the project was saved elsewhere while it
/// ran.
const MOVED: &str = "the project was saved elsewhere meanwhile; save it to keep these settings";

/// The last run of a track's plugin.
struct Run {
    document: u64,
    run: u64,
    file: PathBuf,
    format: Format,
    report: Arc<LiveReport>,
    /// Its thread, until it has ended. Dropping it ends the host.
    thread: Option<LiveRun>,
    /// The late blocks when they were last counted, and when they last
    /// grew.
    late: u64,
    late_at: Option<Duration>,
    /// The parameters of its plugin as it last listed them, or why it could
    /// not, whether a list was asked for and not answered, and whether the
    /// run said something since the last list was asked for.
    listed: Option<Result<Vec<Parameter>, String>>,
    listing: bool,
    stale: bool,
    window: Window,
}

/// The plugin's own window, as its run last said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Window {
    #[default]
    Closed,
    /// The run was asked to open it and has not answered.
    Opening,
    Open,
    /// It could not open, for this reason.
    Failed(String),
}

/// The title of the window of `track`'s plugin, which has `name`.
pub fn window_title(name: &str, track: u64) -> String {
    format!("{name} - Track {}", track + 1)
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
    /// The edits that keep what the plugins changed, which the window takes.
    edits: Vec<Command>,
    /// The folder of each capture that was asked for and not answered.
    asked: BTreeMap<u64, Option<PathBuf>>,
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

    /// The user's click on `Load all`: one for each track of `project` with
    /// an unfrozen CLAP plugin that is not loaded and whose click does not
    /// wait.
    pub fn to_load_all(&self, project: &Project) -> Vec<Click> {
        let mut clicks = self.session.to_load_all(project);
        clicks.retain(|click| !self.is_queued(click.track()));
        clicks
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
        self.edits.clear();
        self.asked.clear();
    }

    /// Brings each run to the voice of its track after an edit. A run whose
    /// thread runs gets a change of values only. Until a host can load a
    /// state, a run that needs more, or has no thread yet, starts again with
    /// the new voice, from the file of the run.
    pub fn sync(
        &mut self,
        voice_of: impl FnMut(u64) -> Option<Voice>,
        folder: Option<&AssetFolder>,
    ) {
        for plan in self.session.sync(voice_of) {
            self.carry_out(plan, folder, None);
        }
    }

    /// Whether the user can drag a value of `track`'s plugin, or why not.
    pub fn editable(&self, track: u64) -> Result<(), Fixed> {
        self.session.editable(track)
    }

    /// Sends `value` of parameter `id`, which the user drags, to `track`'s
    /// plugin, unless its value before has not reached it: then the newest
    /// one goes once it has.
    pub fn preview(&mut self, track: u64, id: u32, value: f64, folder: Option<&AssetFolder>) {
        if let Some(plan) = self.session.preview(track, id, value) {
            self.carry_out(plan, folder, None);
        }
    }

    /// The edit that keeps `value` of parameter `id`, where the user let go
    /// of a drag on `track`, unless `project`, the project's voice of the
    /// track, has it. The sync after it sends the value to the plugin if it
    /// lacks it.
    pub fn commit(
        &mut self,
        track: u64,
        (id, value): (u32, f64),
        project: Option<&Voice>,
    ) -> Option<Command> {
        self.session.commit(track, id, value, project)
    }

    /// Ends the drag on `track`, so that the next sync takes its plugin back
    /// to the project's voice.
    pub fn cancel(&mut self, track: u64) {
        self.session.cancel(track);
    }

    /// The parameters of `track`'s plugin as it last listed them, or why it
    /// could not.
    pub fn parameters(&self, track: u64) -> Option<&Result<Vec<Parameter>, String>> {
        self.runs.get(&track)?.listed.as_ref()
    }

    /// Asks `track`'s plugin for its parameters, if it plays and has said
    /// something since it last listed them, and no list is asked for.
    pub fn list(&mut self, track: u64) {
        let live = self.status(track) == Status::Live;
        let Some(run) = self.runs.get_mut(&track).filter(|_| live) else {
            return;
        };
        let Some(thread) = &run.thread else {
            return;
        };
        if run.listing || (run.listed.is_some() && !run.stale) {
            return;
        }
        thread.parameters();
        run.listing = true;
        run.stale = false;
    }

    /// The window of `track`'s plugin, as its run last said.
    pub fn window(&self, track: u64) -> Window {
        let run = self.runs.get(&track);
        run.map_or(Window::Closed, |run| run.window.clone())
    }

    /// Asks `track`'s plugin to open its own window with `title`, if it
    /// plays and the window is not open or opening.
    pub fn open_window(&mut self, track: u64, title: String) {
        let live = self.status(track) == Status::Live;
        let Some(run) = self.runs.get_mut(&track).filter(|_| live) else {
            return;
        };
        let Some(thread) = &run.thread else {
            return;
        };
        if matches!(run.window, Window::Opening | Window::Open) {
            return;
        }
        thread.open_window(title);
        run.window = Window::Opening;
    }

    /// Closes the window of `track`'s plugin, if it is open or opening.
    pub fn close_window(&mut self, track: u64) {
        let Some(run) = self.runs.get_mut(&track) else {
            return;
        };
        if let Some(thread) = &run.thread
            && matches!(run.window, Window::Opening | Window::Open)
        {
            thread.close_window();
        }
        run.window = Window::Closed;
    }

    /// Forgets the live states of the tracks after the first `count`.
    pub fn keep(&mut self, count: usize) {
        self.ends.keep(count);
    }

    /// Starts each run whose wait has ended at `now`, and asks for each
    /// capture that is due, into `folder`.
    pub fn poll(&mut self, now: Duration, folder: Option<&AssetFolder>) {
        self.now = now;
        for plan in self.session.poll(now) {
            self.carry_out(plan, folder, None);
        }
    }

    /// When a run that ended starts again, or a capture is due.
    pub fn next_poll(&self) -> Option<Duration> {
        let retry = self.session.next_retry();
        retry.into_iter().chain(self.session.next_capture()).min()
    }

    /// The user's click on `Keep settings` for `track`: a capture into
    /// `folder` that the project keeps, also if it takes a redo away.
    /// Returns whether one was asked for.
    pub fn keep_settings(&mut self, track: u64, folder: Option<&AssetFolder>) -> bool {
        let plan = self.session.keep(track);
        let asked = plan.is_some();
        if let Some(plan) = plan {
            self.carry_out(plan, folder, None);
        }
        asked
    }

    /// Asks at once for a capture into `folder` of each change that waits
    /// or could not be stored, as a save of the project does. Returns
    /// whether one was asked for.
    pub fn capture_all(&mut self, folder: Option<&AssetFolder>) -> bool {
        let plans = self.session.capture_all();
        let asked = !plans.is_empty();
        for plan in plans {
            self.carry_out(plan, folder, None);
        }
        asked
    }

    /// Whether a capture of `track`'s plugin goes on.
    pub fn is_capturing(&self, track: u64) -> bool {
        self.session.unkept(track) == Some(Unkept::Checking)
    }

    /// Whether a capture of any plugin goes on.
    pub fn capturing(&self) -> bool {
        self.runs.keys().any(|&track| self.is_capturing(track))
    }

    /// Whether `track`'s plugin changed something that the project does not
    /// have.
    pub fn modified(&self, track: u64) -> bool {
        self.session.modified(track)
    }

    /// What `track`'s plugin changed that the project does not have, if
    /// anything.
    pub fn unkept(&self, track: u64) -> Option<Unkept> {
        self.session.unkept(track)
    }

    /// The tracks whose plugins changed something that the project does
    /// not have.
    pub fn modified_tracks(&self) -> Vec<u64> {
        let tracks = self.runs.keys().copied();
        tracks.filter(|&track| self.modified(track)).collect()
    }

    /// Starts `track`'s run again with `voice`, from the file of the run, so
    /// that what its plugin changed is gone.
    pub fn restart(&mut self, track: u64, voice: Voice, folder: Option<&AssetFolder>) {
        let Some(run) = self.runs.get(&track) else {
            return;
        };
        let (file, format) = (run.file.clone(), run.format);
        self.session.unload(track);
        self.stop(track);
        let click = self.session.click(track, &voice);
        if let Ok(plan) = self.session.load(click, voice, file) {
            self.carry_out(plan, folder, Some(format));
        }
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

    /// Takes what a run says at `now`, while the project has a `redo` or
    /// not and its states are in `folder`. Returns whether playback
    /// changes.
    pub fn hear(
        &mut self,
        news: LiveNews,
        now: Duration,
        redo: bool,
        folder: Option<&AssetFolder>,
    ) -> bool {
        let LiveNews {
            document,
            track,
            run,
            said,
        } = news;
        let current = self.runs.get_mut(&track);
        let current = current.filter(|it| (it.document, it.run) == (document, run));
        if let Some(current) = current {
            match said {
                Said::Parameters(listed) => {
                    current.listed = Some(listed);
                    current.listing = false;
                    return false;
                }
                Said::Window(opened) => {
                    current.window = match opened {
                        Ok(()) => Window::Open,
                        Err(reason) => Window::Failed(reason),
                    };
                    return false;
                }
                Said::WindowClosed => {
                    current.window = Window::Closed;
                    return false;
                }
                // What may have changed a value: not the start of a gesture
                // or a value inside it, which its end follows.
                Said::Done { .. }
                | Said::Restarted { .. }
                | Said::Captured { .. }
                | Said::Changed {
                    change: HostChange::End { .. } | HostChange::Other,
                    ..
                } => current.stale = true,
                _ => {}
            }
        }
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
            Said::Done { number } => {
                let current = self.heard(document, track, run, What::Done { number }, now);
                // The newest value of a drag, which waited for this one.
                if current && let Some(plan) = self.session.catch_up(track) {
                    self.carry_out(plan, folder, None);
                }
                current
            }
            Said::Changed { number, change } => {
                let changed = Changed {
                    document,
                    track,
                    run,
                    number,
                    change: from_host(change),
                };
                self.edits.extend(self.session.changed(changed, now));
                false
            }
            Said::Ended(reason) => self.heard(document, track, run, What::Ended(reason), now),
            Said::Failed(reason) => self.heard(document, track, run, What::Failed(reason), now),
            Said::Saves(saves) => {
                self.heard(document, track, run, What::Saves(saves), now);
                false
            }
            Said::Captured { ask, number, state } => {
                // A state stored in the folder of another path, after a Save
                // As, is not in the project's folder.
                let asked = self.asked.remove(&ask);
                let here = folder.map(|folder| folder.path().to_owned());
                if state.is_some() && asked.is_some_and(|asked| asked != here) {
                    let reason = MOVED.to_owned();
                    let what = What::NotCaptured { ask, reason };
                    self.heard(document, track, run, what, now);
                    return false;
                }
                let captured = Captured {
                    document,
                    track,
                    run,
                    ask,
                    number,
                    state,
                };
                self.edits
                    .extend(self.session.captured(captured, redo, now));
                false
            }
            Said::NotCaptured { ask, reason } => {
                self.asked.remove(&ask);
                let what = What::NotCaptured { ask, reason };
                self.heard(document, track, run, what, now);
                false
            }
            // A list or a window of an old run.
            Said::Parameters(_) | Said::Window(_) | Said::WindowClosed => false,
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

    /// The edits that keep a clean gesture of a plugin, in order. The window
    /// applies each at once, before any other edit, and then syncs the runs.
    pub fn take_edits(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.edits)
    }

    /// The live states for the next snapshot.
    pub fn ends(&mut self) -> &mut LiveEnds {
        &mut self.ends
    }

    pub fn status(&self, track: u64) -> Status {
        self.session.status(track)
    }

    /// Counts the late blocks of each run at the window's time `now`.
    pub fn watch(&mut self, now: Duration) {
        self.now = now;
        for run in self.runs.values_mut() {
            let late = run.report.late();
            if late > run.late {
                run.late = late;
                run.late_at = Some(now);
            }
        }
    }

    /// What the header of `track` says of its plugin while the user allows
    /// it to run. A frozen track plays its frozen audio, so it says nothing
    /// here while its plugin is live.
    pub fn label(&self, track: u64, frozen: bool) -> Option<&'static str> {
        match self.status(track) {
            Status::Off => None,
            Status::Failed => Some("FAILED"),
            Status::Loading => Some("LOADING"),
            Status::Restarting => Some("RESTARTING"),
            Status::Retry { .. } => Some("ENDED"),
            Status::Live if frozen => None,
            Status::Live if self.was_late(track) => Some("LATE"),
            Status::Live => Some(match self.session.unkept(track) {
                None => "LIVE",
                Some(Unkept::Checking) => "CHECKING",
                Some(Unkept::Waiting | Unkept::Offered(_)) => "MODIFIED",
            }),
        }
    }

    /// Whether a block of `track`'s plugin was late in the last
    /// [`LATE_SHOWN`].
    fn was_late(&self, track: u64) -> bool {
        let at = self.runs.get(&track).and_then(|run| run.late_at);
        at.is_some_and(|at| self.now.saturating_sub(at) < LATE_SHOWN)
    }

    /// Whether a track says `LATE`.
    pub fn shows_late(&self) -> bool {
        self.runs.keys().any(|&track| self.was_late(track))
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
                let names = ["late", "failed", "not sent"];
                let counted = counts
                    .into_iter()
                    .zip(names)
                    .filter(|(count, _)| *count > 0);
                let counted: Vec<_> = counted
                    .map(|(count, name)| format!("{name} {count}"))
                    .collect();
                let mut said = "Live".to_owned();
                if let Some(unkept) = self.session.unkept(track) {
                    said += " - ";
                    said += &unkept_text(&unkept);
                }
                if !counted.is_empty() {
                    said += &format!(" - blocks {}", counted.join(", "));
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
                number,
                voice,
                file,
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
                        late: 0,
                        late_at: None,
                        listed: None,
                        listing: false,
                        stale: false,
                        window: Window::Closed,
                    },
                );
                self.starts.push(LiveStart {
                    document,
                    track,
                    run,
                    number,
                    voice,
                    file,
                    folder: folder.cloned(),
                    rate: format.rate,
                    block: format.block as u32,
                });
            }
            Plan::Stop { track, .. } => self.stop(track),
            Plan::Capture {
                track,
                run,
                ask,
                compare,
            } => {
                let current = self.runs.get(&track).filter(|it| it.run == run);
                if let Some(thread) = current.and_then(|it| it.thread.as_ref()) {
                    thread.capture(ask, compare, folder.cloned());
                    let path = folder.map(|folder| folder.path().to_owned());
                    self.asked.insert(ask, path);
                }
            }
            // A run whose thread runs gets a change of values only. Until a
            // host can load a state, a run that needs more, or has no thread
            // yet, starts again with the new voice.
            Plan::Voice {
                track,
                number,
                voice,
                how,
                ..
            } => {
                let Some(run) = self.runs.get(&track) else {
                    return;
                };
                if let (Sync::Change(values), Some(thread)) = (how, &run.thread) {
                    thread.set(number, values);
                    return;
                }
                self.restart(track, voice, folder);
            }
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

/// What the panel says of a change in the plugin that the project does not
/// have yet.
fn unkept_text(unkept: &Unkept) -> String {
    match unkept {
        Unkept::Waiting => "changed in the plugin, kept once it is quiet".to_owned(),
        Unkept::Checking => "keeping the changes in the plugin".to_owned(),
        Unkept::Offered(Offer::Redo) => {
            "changed in the plugin; Keep settings keeps it, but takes away the redo".to_owned()
        }
        Unkept::Offered(Offer::Differ) => {
            "changed in the plugin; its saves differ, so only Keep settings keeps it".to_owned()
        }
        Unkept::Offered(Offer::Failed(reason)) => {
            format!("changed in the plugin, not kept: {reason}")
        }
    }
}

/// A change that a host reported, in the form of the rules.
fn from_host(change: HostChange) -> Change {
    match change {
        HostChange::Begin(id) => Change::Begin(id),
        HostChange::Value { id, value } => Change::Value { id, value },
        HostChange::End { id, value } => Change::End { id, value },
        HostChange::Other => Change::Other,
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::path::Path;

    use pathos_core::{Document, Edit, PluginFormat};
    use pathos_live::settled::Saves;
    use pathos_plugin_ipc::app::HostProgram;
    use pathos_plugin_ipc::block::{Event, Frame, Transport};
    use pathos_plugin_ipc::ring::{Exchanged, Taken};
    use pathos_plugin_ipc::ring::{Link, Played};
    use pathos_render::{Assets, Score};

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

    /// A run without a thread yet, whose voice changes, starts again with
    /// it, from its file and with its blocks. One that loses its plugin
    /// ends, and a track that was not loaded starts nothing.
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

    /// A capture asks the run's thread for the plugin's state in the
    /// project's folder. A state that it stored there makes no edit once the
    /// project is saved elsewhere, since the new folder lacks it; the
    /// window offers to keep it again.
    #[test]
    fn a_capture_into_a_folder_that_the_project_left_makes_no_edit() {
        let mut live = Live::default();
        load(&mut live, &project(&TWO), 0);
        let start = live.take_starts().remove(0);
        let program = HostProgram::new("/nonexistent/pathos-plugin-host");
        let thread = start.spawn(program, |_| {});
        live.spawned(0, 1, thread, NOW);
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        let say = |said| LiveNews {
            document: 0,
            track: 0,
            run: 1,
            said,
        };
        assert!(!live.hear(say(Said::Saves(Saves::Comparable)), NOW, false, None));
        let other = Said::Changed {
            number: 1,
            change: HostChange::Other,
        };
        assert!(!live.hear(say(other), NOW, false, None));
        let first = AssetFolder::beside(Path::new("/songs/first.pathos"));
        let second = AssetFolder::beside(Path::new("/songs/second.pathos"));
        assert!(live.capture_all(first.as_ref()));
        assert!(live.capturing());
        assert_eq!(live.label(0, false), Some("CHECKING"));
        let state = pathos_core::ContentHash::from_bytes([1; 32]);
        let captured = Said::Captured {
            ask: 1,
            number: 1,
            state: Some(state),
        };
        assert!(!live.hear(say(captured), NOW, false, second.as_ref()));
        assert_eq!(live.take_edits(), []);
        let moved = Unkept::Offered(Offer::Failed(MOVED.to_owned()));
        assert_eq!(live.unkept(0), Some(moved));
        assert!(!live.capturing());
    }

    /// The run of a thread gets a change of values and plays on, also when
    /// an undo takes a value back to one that the voice had. An undo of the
    /// first value of a parameter reloads the whole voice, so the run starts
    /// again with it.
    #[test]
    fn a_change_of_values_goes_to_the_running_plugin() {
        let mut live = Live::default();
        load(&mut live, &project(&TWO), 0);
        let start = live.take_starts().remove(0);
        let program = HostProgram::new("/nonexistent/pathos-plugin-host");
        let thread = start.spawn(program, |_| {});
        live.spawned(0, 1, thread, NOW);
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        // A snapshot keeps the state of the run while it plays.
        let _snapshot = live.ends().of(2);

        let set = |value: f64| format!("set-plugin-parameter 0 3 {}", value.to_bits());
        let with = |values: &[f64]| {
            let lines = values.iter().map(|value| set(*value));
            let lines: Vec<_> = TWO
                .iter()
                .map(|line| line.to_string())
                .chain(lines)
                .collect();
            project(&lines.iter().map(String::as_str).collect::<Vec<_>>())
        };
        for values in [&[1.0][..], &[1.0, 0.5], &[1.0]] {
            live.sync(|track| Voice::of(&with(values), track), None);
            assert_eq!(starts(&mut live), [], "{values:?}");
            assert_eq!(live.status(0), Status::Live);
            assert_eq!(played(&mut live, 2), [true, false]);
        }
        let done = LiveNews {
            document: 0,
            track: 0,
            run: 1,
            said: Said::Done { number: 4 },
        };
        assert!(live.hear(done, NOW, false, None));
        assert_eq!(live.status(0), Status::Live);

        live.sync(|track| Voice::of(&with(&[]), track), None);
        assert_eq!(starts(&mut live), [(0, 2, file(0))]);
        assert_eq!(live.status(0), Status::Loading);
    }

    /// `Open window` asks the run of a live plugin once, and the panel then
    /// follows what the run says: open, closed, or why it cannot open. An
    /// old run's window changes nothing.
    #[test]
    fn a_window_is_asked_of_a_live_run_and_follows_what_it_says() {
        let mut live = Live::default();
        load(&mut live, &project(&TWO), 0);
        let title = window_title("synth", 0);
        assert_eq!(title, "synth - Track 1");
        live.open_window(0, title.clone());
        assert_eq!(live.window(0), Window::Closed, "it does not play yet");
        let start = live.take_starts().remove(0);
        let program = HostProgram::new("/nonexistent/pathos-plugin-host");
        live.spawned(0, 1, start.spawn(program, |_| {}), NOW);
        assert!(live.ready(0, 0, 1, 0, NOW, end));

        live.open_window(0, title.clone());
        assert_eq!(live.window(0), Window::Opening);
        let say = |said| LiveNews {
            document: 0,
            track: 0,
            run: 1,
            said,
        };
        assert!(!live.hear(say(Said::Window(Ok(()))), NOW, false, None));
        assert_eq!(live.window(0), Window::Open);
        assert!(!live.hear(say(Said::WindowClosed), NOW, false, None));
        assert_eq!(live.window(0), Window::Closed);

        live.open_window(0, title.clone());
        let no = "the plugin has no window of its own".to_owned();
        assert!(!live.hear(say(Said::Window(Err(no.clone()))), NOW, false, None));
        assert_eq!(live.window(0), Window::Failed(no.clone()));
        let old = LiveNews {
            run: 0,
            ..say(Said::Window(Ok(())))
        };
        assert!(!live.hear(old, NOW, false, None));
        assert_eq!(live.window(0), Window::Failed(no));

        live.open_window(0, title);
        assert_eq!(live.window(0), Window::Opening, "it can be tried again");
        live.close_window(0);
        assert_eq!(live.window(0), Window::Closed);
        live.unload(0);
        assert_eq!(live.window(0), Window::Closed);
    }

    /// `Load all` starts each unfrozen CLAP plugin that is not loaded and
    /// does not wait, one after another. One that does not start, or fails,
    /// gives its turn to the next.
    #[test]
    fn load_all_starts_the_plugins_one_after_another() {
        let project = project(&[
            "add-track",
            "set-plugin 0 clap synth",
            "add-track",
            "set-plugin 1 au synth",
            "add-track",
            "add-track",
            "set-plugin 3 clap bass",
            "add-track",
            "set-plugin 4 clap keys",
            "add-track",
            "set-plugin 5 clap drums",
        ]);
        let mut live = Live::default();
        load(&mut live, &project, 0);
        assert_eq!(starts(&mut live).len(), 1);
        let clicks = live.to_load_all(&project);
        assert_eq!(
            clicks.iter().map(Click::track).collect::<Vec<_>>(),
            [3, 4, 5]
        );
        live.queue(clicks, FORMAT);
        assert!([3, 4, 5].iter().all(|&track| live.is_queued(track)));
        assert_eq!(live.describe(3), "Waits to load");
        assert_eq!(live.to_load_all(&project), []);

        let mut resolve = |click: &Click| match click.track() {
            4 => Err("its file is gone".to_owned()),
            _ => found(&project)(click),
        };
        live.advance(&mut resolve, None);
        assert_eq!(starts(&mut live), [], "the first one still loads");
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        live.advance(&mut resolve, None);
        assert_eq!(starts(&mut live), [(3, 2, file(3))]);
        live.advance(&mut resolve, None);
        assert_eq!(starts(&mut live), []);
        assert!(live.heard(0, 3, 2, What::Failed("no ports".into()), NOW));
        live.advance(&mut resolve, None);
        assert_eq!(starts(&mut live), [(5, 3, file(5))]);
        assert_eq!(live.errors(3), ["no ports"]);
        assert_eq!(live.errors(4), ["its file is gone"]);
        assert!(!live.is_queued(5));
        assert_eq!(live.status(4), Status::Off);
    }

    impl Live {
        /// Whether a list of `track`'s parameters was asked of its run and
        /// not answered.
        pub(crate) fn asks_list(&self, track: u64) -> bool {
            self.runs.get(&track).is_some_and(|run| run.listing)
        }
    }

    /// Track 0's run with a thread, which plays.
    fn live_with_thread() -> Live {
        let mut live = Live::default();
        load(&mut live, &project(&TWO), 0);
        let start = live.take_starts().remove(0);
        let program = HostProgram::new("/nonexistent/pathos-plugin-host");
        live.spawned(0, 1, start.spawn(program, |_| {}), NOW);
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        live
    }

    /// A list is asked of a plugin that plays, once, and again only after
    /// its run has said something that may have changed a value since the
    /// list was asked for.
    #[test]
    fn a_list_is_asked_again_only_after_the_run_said_something() {
        let mut live = Live::default();
        load(&mut live, &project(&TWO), 0);
        let start = live.take_starts().remove(0);
        let program = HostProgram::new("/nonexistent/pathos-plugin-host");
        live.spawned(0, 1, start.spawn(program, |_| {}), NOW);
        live.list(0);
        assert!(!live.asks_list(0), "it does not play yet");
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        live.list(0);
        assert!(live.asks_list(0));

        let say = |said| LiveNews {
            document: 0,
            track: 0,
            run: 1,
            said,
        };
        let other = || Said::Changed {
            number: 1,
            change: HostChange::Other,
        };
        let listed = || Said::Parameters(Ok(Vec::new()));
        // A change while the list is asked for, which it may not have.
        assert!(!live.hear(say(other()), NOW, false, None));
        live.list(0);
        assert!(!live.hear(say(listed()), NOW, false, None));
        assert!(!live.asks_list(0));
        live.list(0);
        assert!(
            live.asks_list(0),
            "the change came after the list was asked"
        );
        assert!(!live.hear(say(listed()), NOW, false, None));
        live.list(0);
        assert!(!live.asks_list(0), "nothing was said since");

        assert!(live.hear(say(Said::Done { number: 1 }), NOW, false, None));
        live.list(0);
        assert!(live.asks_list(0));
    }

    /// A drag on a plugin whose run has no thread yet starts the run again
    /// with the dragged value.
    #[test]
    fn a_drag_on_a_run_without_a_thread_starts_it_again_with_the_value() {
        let mut live = Live::default();
        load(&mut live, &project(&TWO), 0);
        assert_eq!(starts(&mut live).len(), 1);
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        assert!(live.heard(0, 0, 1, What::Saves(Saves::Comparable), NOW));
        live.preview(0, 3, 0.5, None);
        let restarted = live.take_starts();
        assert_eq!(restarted.len(), 1);
        let value = pathos_core::Parameter {
            id: 3,
            value: 0.5_f64.to_bits(),
        };
        assert_eq!((restarted[0].track, restarted[0].run), (0, 2));
        assert_eq!(restarted[0].voice.parameters, [value]);
    }

    /// Unload forgets the click and the start of its own track only.
    #[test]
    fn unload_forgets_only_what_waits_for_its_track() {
        let project = project(&TWO);
        let mut live = Live::default();
        load(&mut live, &project, 0);
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        load(&mut live, &project, 1);
        live.unload(0);
        assert_eq!(starts(&mut live), [(1, 2, file(1))]);

        let mut live = Live::default();
        load(&mut live, &project, 0);
        let voice = Voice::of(&project, 1).unwrap();
        live.queue(vec![live.click(1, &voice)], FORMAT);
        assert!(live.is_queued(1), "the first one still loads");
        live.unload(0);
        assert!(live.is_queued(1));
        live.unload(1);
        assert!(!live.is_queued(1));
    }

    /// Playback forgets the live states of the tracks that are gone.
    #[test]
    fn the_states_of_removed_tracks_are_forgotten() {
        let project = project(&TWO);
        let mut live = Live::default();
        load(&mut live, &project, 0);
        assert!(live.ready(0, 0, 1, 0, NOW, end));
        load(&mut live, &project, 1);
        assert!(live.ready(0, 1, 2, 0, NOW, end));
        live.keep(1);
        assert_eq!(played(&mut live, 2), [true, false]);
    }

    /// The debug form names the tracks with a run and why a click started
    /// nothing.
    #[test]
    fn the_debug_form_names_the_runs_and_the_refusals() {
        let mut live = live_with_thread();
        load(&mut live, &project(&TWO), 0);
        let text = format!("{live:?}");
        assert!(text.starts_with("Live { session: "), "{text}");
        let refused = NotLoaded::Running.to_string();
        let tail = format!("runs: [0], refused: {{0: {refused:?}}}, .. }}");
        assert!(text.ends_with(&tail), "{text}");
    }

    /// A link whose host never has a block ready in time.
    struct Late;

    impl Link for Late {
        fn exchange(
            &mut self,
            _: &[Event],
            _: Option<Transport>,
            _: bool,
            _: &mut [Frame],
        ) -> Played {
            let taken = Taken::Late;
            Played::Exchanged(Exchanged {
                taken,
                sent: Ok(()),
            })
        }
    }

    /// The header says how the plugin runs, `LATE` for a while after a late
    /// block, and nothing of a live plugin on a frozen track. The panel has
    /// the counts and when the plugin starts again.
    #[test]
    fn the_header_and_the_panel_say_how_the_plugin_runs() {
        let project = project(&TWO);
        let mut live = Live::default();
        assert_eq!(live.label(0, false), None);
        assert_eq!(live.describe(0), "Not loaded");
        load(&mut live, &project, 0);
        assert_eq!(starts(&mut live).len(), 1);
        assert_eq!(live.label(0, false), Some("LOADING"));
        assert_eq!(live.describe(0), "Loading");
        let mut report = None;
        let kept = |format, it: Arc<LiveReport>| {
            report = Some(it.clone());
            end(format, it)
        };
        assert!(live.ready(0, 0, 1, 0, NOW, kept));
        assert_eq!(live.label(0, false), Some("LIVE"));
        assert_eq!(live.label(0, true), None);
        assert_eq!(live.describe(0), "Live");
        let other = LiveNews {
            document: 0,
            track: 0,
            run: 1,
            said: Said::Changed {
                number: 1,
                change: HostChange::Other,
            },
        };
        let saves = LiveNews {
            document: 0,
            track: 0,
            run: 1,
            said: Said::Saves(Saves::Comparable),
        };
        assert!(!live.hear(saves, NOW, false, None));
        assert!(!live.hear(other, NOW, false, None));
        assert_eq!(live.take_edits(), []);
        assert_eq!(live.label(0, false), Some("MODIFIED"));
        assert_eq!(live.label(0, true), None);
        let modified = "Live - changed in the plugin, kept once it is quiet";
        assert_eq!(live.describe(0), modified);

        // The audio thread finds a block late.
        let mut state = LiveState::new(Box::new(Late), FORMAT, report.unwrap());
        let score = Score::new(&project, FORMAT.rate, &Assets::new()).unwrap();
        let mut out = [[0.0; 2]; 512];
        state.pull(score.live(0).unwrap(), &score, 0, 0, 0, &mut out);
        assert_eq!(live.label(0, false), Some("MODIFIED"), "it was not counted");
        assert!(!live.shows_late());
        live.watch(NOW);
        assert_eq!(live.label(0, false), Some("LATE"));
        assert!(live.shows_late());
        assert_eq!(live.label(0, true), None);
        let late = format!("{modified} - blocks late 1");
        assert_eq!(live.describe(0), late);
        live.watch(NOW + LATE_SHOWN - Duration::from_millis(1));
        assert_eq!(live.label(0, false), Some("LATE"));
        live.watch(NOW + LATE_SHOWN);
        assert_eq!(live.label(0, false), Some("MODIFIED"));
        assert!(!live.shows_late());
        assert_eq!(live.describe(0), late);

        let later = NOW + Duration::from_secs(10);
        let quiet = NOW + pathos_live::session::QUIET;
        assert_eq!(live.next_poll(), Some(quiet), "the change is captured then");
        assert!(live.heard(0, 0, 1, What::Restarting, later));
        assert_eq!(live.label(0, false), Some("RESTARTING"));
        assert!(live.heard(0, 0, 1, What::Ended("it crashed".into()), later));
        assert_eq!(live.label(0, true), Some("ENDED"));
        let Status::Retry { at } = live.status(0) else {
            panic!("it does not start again");
        };
        assert!(at > later);
        assert_eq!(live.next_poll(), Some(at));
        live.watch(later + Duration::from_millis(100));
        assert_eq!(live.describe(0), "Plugin ended - starts again in 1 s");
        live.poll(later + Duration::from_secs(1), None);
        assert_eq!(starts(&mut live), [(0, 2, file(0))]);
        assert!(live.heard(0, 0, 2, What::Failed("cannot load".into()), later));
        assert_eq!(live.label(0, true), Some("FAILED"));
        assert_eq!(live.describe(0), "Failed");
        assert_eq!(live.errors(0), ["it crashed", "cannot load"]);
    }
}
