//! Which live runs the user allowed, what each was sent last, and when one
//! that ended starts again. [`Session`] starts nothing: it gives the window
//! [`Plan`]s to carry out, as `Jobs` does for a freeze, and the window passes
//! what each run says to [`Session::hear`]. The window also gives the time,
//! from its own clock, so the rules here read none.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{Command, ContentHash, Parameter, PluginFormat, PluginIdentifier, Project};

use crate::gesture::{Change, Gesture, Gestures};
use crate::settled::Saves;
use crate::voice::{Sync, Voice, sync};

/// How long a plugin is quiet after a change before its state is captured.
pub const QUIET: Duration = Duration::from_secs(1);

/// How long a change waits for quiet, and a gesture stays open, at most
/// before the state is captured.
pub const LONGEST_WAIT: Duration = Duration::from_secs(10);

/// The waits after a change, once three checks in a row found the state
/// that the plugin had settled on, until one finds another.
pub const SLOWER_CHECKS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];

/// The waits before the automatic starts of a run that was live and then
/// ended. After the last one, the user starts it again.
pub const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];

/// How long a run plays before its track has every retry again.
pub const LIVE_FOR_NEW_RETRIES: Duration = Duration::from_secs(600);

/// What the window does for the session.
#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    /// Start a new host for `track` with the plugin in `file`, and give it
    /// `voice`, whose settings have `number`.
    Start {
        document: u64,
        track: u64,
        run: u64,
        number: u64,
        voice: Voice,
        file: PathBuf,
    },
    /// Bring the host of `run` from the voice it was last sent to `voice`.
    Voice {
        track: u64,
        run: u64,
        number: u64,
        voice: Voice,
        how: Sync,
    },
    /// End the host of `run`.
    Stop { track: u64, run: u64 },
    /// Save the state of the plugin of `run` and store it, unless `compare`
    /// is set and it is the state that the plugin settled on. Its answer
    /// has the number `ask`.
    Capture {
        track: u64,
        run: u64,
        ask: u64,
        compare: bool,
    },
}

/// A user's click on `Load` or `Load all` for a track's plugin, as the
/// document and the plugin were then. Only [`Session::click`] makes one, and
/// only the window has a session, so no agent can start a plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct Click {
    document: u64,
    track: u64,
    format: PluginFormat,
    identifier: PluginIdentifier,
}

impl Click {
    pub fn track(&self) -> u64 {
        self.track
    }
}

/// Why a track's plugin cannot start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotLoaded {
    NotClap(PluginFormat),
    /// A run of the track has a host already.
    Running,
    /// Another document was opened or the plugin changed since the click.
    Stale,
}

impl fmt::Display for NotLoaded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotClap(format) => write!(
                f,
                "only a CLAP plugin can play live, and this one is {format}"
            ),
            Self::Running => write!(
                f,
                "the plugin of this track is loaded already; unload it first"
            ),
            Self::Stale => write!(
                f,
                "the plugin or the project changed since the click; click Load again"
            ),
        }
    }
}

impl std::error::Error for NotLoaded {}

/// What a run says, with the document, the track and the run it is for.
#[derive(Clone, Debug, PartialEq)]
pub struct News {
    pub document: u64,
    pub track: u64,
    pub run: u64,
    pub what: What,
}

#[derive(Clone, Debug, PartialEq)]
pub enum What {
    /// The plugin plays the voice of its start.
    Ready,
    /// The plugin asked to restart, and its host does it.
    Restarting,
    Restarted,
    /// The host has used every voice up to the one of `number`.
    Done {
        number: u64,
    },
    /// The host ended or stopped answering. The run starts again if it was
    /// live.
    Ended(String),
    /// A step failed that would fail again if it were repeated: loading the
    /// plugin, its settings, its ports or its activation.
    Failed(String),
    /// Whether two saves of the plugin's state, once it was ready, gave the
    /// same bytes.
    Saves(Saves),
    /// Capture `ask` stored nothing, for this reason.
    NotCaptured {
        ask: u64,
        reason: String,
    },
}

/// The answer to capture `ask` of a run, taken while the plugin had the
/// settings `number`: the state that it stored, or none if it was the one
/// that the plugin had settled on.
#[derive(Clone, Debug, PartialEq)]
pub struct Captured {
    pub document: u64,
    pub track: u64,
    pub run: u64,
    pub ask: u64,
    pub number: u64,
    pub state: Option<ContentHash>,
}

/// Why the window offers `Keep settings` for what a plugin changed, instead
/// of keeping it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer {
    /// Keeping it would take away a redo.
    Redo,
    /// Two saves of the same settings differ, so a check cannot tell a
    /// change from an echo.
    Differ,
    /// The plugin could not save or store its state, for this reason.
    Failed(String),
}

/// Why the user cannot drag a value of a track's plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fixed {
    /// It does not play now, or loads new settings.
    NotLive,
    /// It cannot save its state, for this reason, and CLAP does not let a
    /// host restore a value of a plugin that cannot.
    CannotSave(String),
}

/// A value that the user drags, which the plugin plays and the project does
/// not have yet.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Preview {
    id: u32,
    /// The newest value.
    value: f64,
    /// The number of the last group that sent a value of the drag.
    sent: Option<u64>,
}

/// What a track's plugin changed that the project does not have yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unkept {
    /// It is captured once the plugin is quiet.
    Waiting,
    /// A capture of it goes on.
    Checking,
    /// Only `Keep settings` keeps it, for this reason.
    Offered(Offer),
}

/// What a run's plugin changed by itself, while its host had the settings
/// `number`: those of the last voice that it said it used.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Changed {
    pub document: u64,
    pub track: u64,
    pub run: u64,
    pub number: u64,
    pub change: Change,
}

/// What the window shows of a track's plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not allowed to run.
    Off,
    /// It starts, or loads a state and every value.
    Loading,
    Live,
    Restarting,
    /// It ended, and starts again at `at`.
    Retry {
        at: Duration,
    },
    /// It ended, and only the user starts it again.
    Failed,
}

/// What became of the host of a track's last run.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Host {
    Loading,
    Live {
        since: Duration,
    },
    Restarting {
        since: Duration,
    },
    /// It ended, and a new run starts at `until`.
    Waiting {
        until: Duration,
    },
    /// It ended, and only the user starts a new run.
    Failed,
}

/// A track whose plugin the user allowed to run.
#[derive(Clone, Debug, PartialEq)]
struct Track {
    /// The plugin's file, chosen when the user allowed it.
    file: PathBuf,
    run: u64,
    /// The number of the last voice it was given.
    number: u64,
    /// The number of the last voice that its host said it used.
    done: u64,
    voice: Voice,
    host: Host,
    /// The number of the last reload that the host has not used yet.
    reload: Option<u64>,
    /// The automatic starts since the user's, or since a run played long.
    retries: usize,
    /// Why its runs ended since the user's start, the first first.
    errors: Vec<String>,
    /// The gesture of its run's plugin that is open.
    gestures: Gestures,
    /// What its run's plugin changed by itself that the project does not
    /// have.
    kept: Kept,
    /// The value that the user drags.
    preview: Option<Preview>,
}

/// What a run's plugin changed by itself that the project does not have,
/// and its capture (`tla/PluginEdits.tla`).
#[derive(Clone, Debug, Default, PartialEq)]
struct Kept {
    /// Whether the saves of the plugin are comparable, once the run said.
    saves: Option<Saves>,
    /// When the first and the last change came that a capture waits for.
    pending: Option<(Duration, Duration)>,
    /// When the gesture that is open began.
    gesture: Option<Duration>,
    /// The number of the capture that is asked for, and whether the user
    /// asked for it with `Keep`.
    asked: Option<(u64, bool)>,
    /// Whether the next capture stores the state without a comparison,
    /// since the host may have settled on a state that the project lacks.
    force: bool,
    offer: Option<Offer>,
    /// The checks in a row that found the settled state.
    same: usize,
}

impl Kept {
    /// A change at `now` that one value cannot say: a capture waits for it,
    /// or only `Keep` can keep it.
    fn unsure(&mut self, now: Duration) {
        match &self.saves {
            Some(Saves::Comparable) => {
                let first = self.pending.map_or(now, |(first, _)| first);
                self.pending = Some((first, now));
            }
            Some(Saves::Failed(reason)) => self.offer = Some(Offer::Failed(reason.clone())),
            _ => self.offer = Some(Offer::Differ),
        }
    }

    /// When the change that waits is to be captured: after a quiet second,
    /// at most ten seconds after the first change, and later once checks
    /// keep finding the settled state. Not while a gesture is open or a
    /// capture goes on.
    fn due(&self) -> Option<Duration> {
        if self.gesture.is_some() || self.asked.is_some() {
            return None;
        }
        let (first, last) = self.pending?;
        Some(match self.same.checked_sub(3) {
            None => (last + QUIET).min(first + LONGEST_WAIT),
            Some(slower) => first + SLOWER_CHECKS[slower.min(SLOWER_CHECKS.len() - 1)],
        })
    }

    /// When the window has to look again: for a capture, or a gesture
    /// that has been open too long.
    fn wake(&self) -> Option<Duration> {
        let gesture = self.gesture.map(|at| at + LONGEST_WAIT);
        self.due().into_iter().chain(gesture).min()
    }
}

impl Track {
    /// Whether its run has a host.
    fn runs(&self) -> bool {
        matches!(
            self.host,
            Host::Loading | Host::Live { .. } | Host::Restarting { .. }
        )
    }

    /// Whether its plugin plays the voice that was sent last.
    fn plays(&self) -> bool {
        matches!(self.host, Host::Live { .. }) && self.reload.is_none()
    }

    /// Whether it plays a voice that the project can have, so that it can
    /// be captured: not while the user drags a value.
    fn live(&self) -> bool {
        self.plays() && self.preview.is_none()
    }

    /// Asks for capture number `ask` of its run's plugin, which stores the
    /// state without a comparison if the user asked with `Keep`.
    fn ask(&mut self, track: u64, ask: u64, keep: bool) -> Plan {
        let kept = &mut self.kept;
        let compare = !keep && !kept.force;
        kept.asked = Some((ask, keep));
        kept.pending = None;
        kept.force = false;
        if keep {
            kept.offer = None;
        }
        Plan::Capture {
            track,
            run: self.run,
            ask,
            compare,
        }
    }

    fn start(&self, document: u64, track: u64) -> Plan {
        Plan::Start {
            document,
            track,
            run: self.run,
            number: self.number,
            voice: self.voice.clone(),
            file: self.file.clone(),
        }
    }

    fn stop(&self, track: u64) -> Option<Plan> {
        self.runs().then_some(Plan::Stop {
            track,
            run: self.run,
        })
    }

    /// Sets parameter `id` to `value` in the voice of the run, as the edit
    /// that this returns sets it in the project, so that it is not sent to
    /// the plugin, which has it. There is no edit if the voice has it.
    fn keep(&mut self, track: u64, id: u32, value: f64) -> Option<Command> {
        let value = value.to_bits();
        self.voice
            .set(id, value)
            .then(|| Command::SetPluginParameter {
                track,
                id: id.into(),
                value,
            })
    }

    /// The host after its run ended at `now`: a wait for the next run if it
    /// was live and has retries left.
    fn ended(&mut self, now: Duration) -> Host {
        let (Host::Live { since } | Host::Restarting { since }) = self.host else {
            return Host::Failed;
        };
        if now.saturating_sub(since) >= LIVE_FOR_NEW_RETRIES {
            self.retries = 0;
        }
        match RETRY_DELAYS.get(self.retries) {
            Some(delay) => {
                self.retries += 1;
                Host::Waiting {
                    until: now.saturating_add(*delay),
                }
            }
            None => Host::Failed,
        }
    }
}

/// The live runs of one window. A run and a document number are never used
/// twice, so news of an old one cannot be taken for a new one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    document: u64,
    /// The last run, settings and capture numbers given.
    runs: u64,
    numbers: u64,
    asks: u64,
    tracks: BTreeMap<u64, Track>,
}

impl Session {
    /// The user's click on `Load` for `track`, whose plugin is that of
    /// `voice`.
    pub fn click(&self, track: u64, voice: &Voice) -> Click {
        Click {
            document: self.document,
            track,
            format: voice.format,
            identifier: voice.identifier,
        }
    }

    /// The user's click on `Load all`: one for each track with an unfrozen
    /// CLAP plugin that has no host.
    pub fn to_load_all(&self, project: &Project) -> Vec<Click> {
        let mut clicks = Vec::new();
        for track in 0..project.track_count() {
            let Some(plugin) = project.plugin(track) else {
                continue;
            };
            let live = plugin.format == PluginFormat::Clap && plugin.freeze.is_none();
            if live && !self.tracks.get(&track).is_some_and(Track::runs) {
                clicks.push(Click {
                    document: self.document,
                    track,
                    format: plugin.format,
                    identifier: plugin.identifier,
                });
            }
        }
        clicks
    }

    /// Starts a run of the plugin of the track of `click` from `file`, with
    /// the project's `voice` now, if the document and the plugin are still
    /// those of the click: a search for the file can come between.
    pub fn load(&mut self, click: Click, voice: Voice, file: PathBuf) -> Result<Plan, NotLoaded> {
        if voice.format != PluginFormat::Clap {
            return Err(NotLoaded::NotClap(voice.format));
        }
        let same = (click.format, click.identifier) == (voice.format, voice.identifier);
        if click.document != self.document || !same {
            return Err(NotLoaded::Stale);
        }
        let track = click.track;
        if self.tracks.get(&track).is_some_and(Track::runs) {
            return Err(NotLoaded::Running);
        }
        self.runs += 1;
        self.numbers += 1;
        let allowed = Track {
            file,
            run: self.runs,
            number: self.numbers,
            done: self.numbers,
            voice,
            host: Host::Loading,
            reload: None,
            retries: 0,
            errors: Vec::new(),
            gestures: Gestures::default(),
            kept: Kept::default(),
            preview: None,
        };
        let plan = allowed.start(self.document, track);
        self.tracks.insert(track, allowed);
        Ok(plan)
    }

    /// Ends `track`'s run and what the user allowed for it.
    pub fn unload(&mut self, track: u64) -> Option<Plan> {
        self.tracks.remove(&track)?.stop(track)
    }

    /// Ends every run for another document, whose runs the user has not
    /// allowed yet.
    pub fn open(&mut self) -> Vec<Plan> {
        self.document += 1;
        let tracks = std::mem::take(&mut self.tracks);
        tracks
            .iter()
            .filter_map(|(&track, allowed)| allowed.stop(track))
            .collect()
    }

    /// Brings each run to the voice of its track after an edit, an undo or a
    /// redo. `voice_of` gives the voice that the project has for a track.
    /// A run of another plugin or none ends, and only the user starts it
    /// again. A track without a host keeps the voice for its next run. The
    /// plugin keeps a value that the user drags.
    pub fn sync(&mut self, mut voice_of: impl FnMut(u64) -> Option<Voice>) -> Vec<Plan> {
        let mut plans = Vec::new();
        let numbers = &mut self.numbers;
        self.tracks.retain(|&track, allowed| {
            let mut wants = voice_of(track);
            let dragged = allowed.preview.and_then(|preview| {
                let has = &allowed.voice.parameters;
                has.iter().find(|it| it.id == preview.id)
            });
            if let (Some(wants), Some(dragged)) = (&mut wants, dragged) {
                wants.set(dragged.id, dragged.value);
            }
            match (sync(&allowed.voice, wants.as_ref()), wants) {
                (Sync::Nothing, _) => true,
                (how @ (Sync::Change(_) | Sync::Reload), Some(voice)) => {
                    *numbers += 1;
                    allowed.number = *numbers;
                    allowed.voice = voice;
                    if allowed.runs() {
                        if how == Sync::Reload {
                            allowed.reload = Some(allowed.number);
                        }
                        plans.push(Plan::Voice {
                            track,
                            run: allowed.run,
                            number: allowed.number,
                            voice: allowed.voice.clone(),
                            how,
                        });
                    }
                    true
                }
                _ => {
                    plans.extend(allowed.stop(track));
                    false
                }
            }
        });
        plans
    }

    /// Takes what a run says at the time `now`. News of a document, a run
    /// or a host that has ended changes nothing; this says whether it was
    /// current.
    pub fn hear(&mut self, news: News, now: Duration) -> bool {
        let Some(allowed) = self.current(news.document, news.track, news.run) else {
            return false;
        };
        allowed.host = match (news.what, allowed.host) {
            (What::Ready, Host::Loading) => Host::Live { since: now },
            (What::Restarting, Host::Live { since }) => Host::Restarting { since },
            (What::Restarted, Host::Restarting { since }) => Host::Live { since },
            (What::Done { number }, host) => {
                allowed.done = number;
                // A reload replaced what the plugin had changed.
                if allowed.reload.is_some_and(|reload| number >= reload) {
                    allowed.reload = None;
                    let saves = allowed.kept.saves.take();
                    allowed.kept = Kept {
                        saves,
                        ..Kept::default()
                    };
                }
                host
            }
            (What::Saves(saves), host) => {
                allowed.kept.saves = Some(saves);
                host
            }
            (What::NotCaptured { ask, reason }, host) => {
                let kept = &mut allowed.kept;
                if kept.asked.is_some_and(|(asked, _)| asked == ask) {
                    kept.asked = None;
                    kept.offer = Some(Offer::Failed(reason));
                    kept.force = true;
                }
                host
            }
            (What::Ended(reason), _) => {
                allowed.errors.push(reason);
                allowed.ended(now)
            }
            (What::Failed(reason), _) => {
                allowed.errors.push(reason);
                Host::Failed
            }
            (_, host) => host,
        };
        true
    }

    /// The track of `run` of `document`, if its host still runs.
    fn current(&mut self, document: u64, track: u64, run: u64) -> Option<&mut Track> {
        let ours = document == self.document;
        let current = |allowed: &&mut Track| ours && run == allowed.run && allowed.runs();
        self.tracks.get_mut(&track).filter(current)
    }

    /// Takes a change that a run's plugin made by itself, and gives the edit
    /// that keeps it in the project: that of a clean gesture of one value,
    /// made while the host had the latest settings that were sent to it.
    /// Its voice has the value from then on, so the value is not sent back.
    /// Any other change of a current run at `now`, and a gesture that ends
    /// on older settings, since the plugin may have lost a newer value, is
    /// captured once the plugin is quiet, or offered to keep. News of an old
    /// run changes nothing.
    pub fn changed(&mut self, changed: Changed, now: Duration) -> Option<Command> {
        let Changed {
            document,
            track,
            run,
            number,
            change,
        } = changed;
        let allowed = self.current(document, track, run)?;
        let gesture = allowed.gestures.take(number, change);
        let kept = &mut allowed.kept;
        if gesture == Gesture::Open {
            kept.gesture.get_or_insert(now);
            return None;
        }
        kept.gesture = None;
        match gesture {
            Gesture::Ended { id, value } if number == allowed.number => {
                allowed.keep(track, id, value)
            }
            _ => {
                kept.unsure(now);
                None
            }
        }
    }

    /// Whether the plugin of `track`'s run changed something by itself that
    /// the project does not have.
    pub fn modified(&self, track: u64) -> bool {
        self.unkept(track).is_some()
    }

    /// What the plugin of `track`'s run changed that the project does not
    /// have, if anything.
    pub fn unkept(&self, track: u64) -> Option<Unkept> {
        let kept = &self.tracks.get(&track)?.kept;
        if let Some(offer) = &kept.offer {
            Some(Unkept::Offered(offer.clone()))
        } else if kept.asked.is_some() {
            Some(Unkept::Checking)
        } else {
            kept.pending.map(|_| Unkept::Waiting)
        }
    }

    /// Takes the answer to a capture at `now`, and gives the edit that keeps
    /// its state: if it is the answer that the track waits for, of the
    /// settings that were sent last, and another state than the project's.
    /// The window syncs the runs after each edit, so the voice of the run is
    /// the project's. A capture that the user did not ask for with `Keep`
    /// makes no edit that takes a `redo` away; the window offers `Keep`
    /// instead. An answer of older settings is captured again, without a
    /// comparison.
    pub fn captured(&mut self, captured: Captured, redo: bool, now: Duration) -> Option<Command> {
        let Captured {
            document,
            track,
            run,
            ask,
            number,
            state,
        } = captured;
        let allowed = self.current(document, track, run)?;
        let kept = &mut allowed.kept;
        let (_, keep) = kept.asked.filter(|&(asked, _)| asked == ask)?;
        kept.asked = None;
        let Some(state) = state else {
            kept.same += 1;
            return None;
        };
        kept.same = 0;
        let voice = &mut allowed.voice;
        if voice.state == Some(state) && voice.parameters.is_empty() {
            return None;
        }
        if number != allowed.number {
            kept.unsure(now);
            kept.force = true;
            return None;
        }
        if redo && !keep {
            kept.offer = Some(Offer::Redo);
            return None;
        }
        voice.state = Some(state);
        voice.parameters.clear();
        Some(Command::SetPluginState { track, state })
    }

    /// The user's click on `Keep settings` for `track`: a capture that
    /// stores the state, if its plugin changed something that the project
    /// does not have, and no capture goes on.
    pub fn keep(&mut self, track: u64) -> Option<Plan> {
        let allowed = self.tracks.get_mut(&track).filter(|it| it.live())?;
        let kept = &allowed.kept;
        if kept.asked.is_some() || (kept.pending.is_none() && kept.offer.is_none()) {
            return None;
        }
        self.asks += 1;
        Some(allowed.ask(track, self.asks, true))
    }

    /// The captures that a save of the project asks for at once: of each
    /// change that waits, and of each that could not be stored, which
    /// includes one before the project had a folder.
    pub fn capture_all(&mut self) -> Vec<Plan> {
        let mut plans = Vec::new();
        for (&track, allowed) in &mut self.tracks {
            let kept = &allowed.kept;
            let failed = matches!(kept.offer, Some(Offer::Failed(_)));
            let comparable = kept.saves == Some(Saves::Comparable);
            if allowed.live()
                && kept.asked.is_none()
                && comparable
                && (kept.pending.is_some() || failed)
            {
                self.asks += 1;
                plans.push(allowed.ask(track, self.asks, false));
            }
        }
        plans
    }

    /// Whether the user can drag a value of `track`'s plugin: it plays, has
    /// said whether its saves compare, and can save its state.
    pub fn editable(&self, track: u64) -> Result<(), Fixed> {
        let allowed = self.tracks.get(&track).filter(|it| it.plays());
        match allowed.and_then(|it| it.kept.saves.as_ref()) {
            None => Err(Fixed::NotLive),
            Some(Saves::Failed(reason)) => Err(Fixed::CannotSave(reason.clone())),
            Some(_) => Ok(()),
        }
    }

    /// The user drags parameter `id` of `track`'s plugin to `value`, which
    /// the plugin plays at once, and the project gets only at
    /// [`commit`](Self::commit). Gives the group that sends it, unless the
    /// plugin has not used the one before: then the newest value goes at
    /// [`catch_up`](Self::catch_up), once it has. A drag is of one parameter
    /// of a plugin that is [`editable`](Self::editable), to a finite value.
    pub fn preview(&mut self, track: u64, id: u32, value: f64) -> Option<Plan> {
        if self.editable(track).is_err() || !value.is_finite() {
            return None;
        }
        let allowed = self.tracks.get_mut(&track)?;
        let sent = None;
        let preview = allowed.preview.get_or_insert(Preview { id, value, sent });
        if preview.id != id {
            return None;
        }
        preview.value = value;
        self.catch_up(track)
    }

    /// The group that sends the newest value that the user drags on
    /// `track`, once its plugin has used the one before, if the plugin does
    /// not have it.
    pub fn catch_up(&mut self, track: u64) -> Option<Plan> {
        let allowed = self.tracks.get_mut(&track).filter(|it| it.plays())?;
        let preview = allowed.preview.as_mut()?;
        let (id, value) = (preview.id, preview.value);
        let done = allowed.done;
        if preview.sent.is_some_and(|sent| sent > done) || !allowed.voice.set(id, value.to_bits()) {
            return None;
        }
        self.numbers += 1;
        allowed.number = self.numbers;
        preview.sent = Some(self.numbers);
        Some(Plan::Voice {
            track,
            run: allowed.run,
            number: self.numbers,
            voice: allowed.voice.clone(),
            how: Sync::Change(vec![(id, value)]),
        })
    }

    /// The user let go of the drag of parameter `id` on `track` at `value`:
    /// the edit that keeps it as one step of undo, unless `project`, the
    /// project's voice of the track, has it. It is kept also if the plugin
    /// stopped taking the drag on the way, such as while it restarted, but
    /// not for a plugin that cannot save its state. The window applies it,
    /// and the sync after it sends the value if the plugin does not have it.
    pub fn commit(
        &mut self,
        track: u64,
        id: u32,
        value: f64,
        project: Option<&Voice>,
    ) -> Option<Command> {
        let cannot = matches!(self.editable(track), Err(Fixed::CannotSave(_)));
        self.tracks.get_mut(&track)?.preview = None;
        if cannot || !value.is_finite() {
            return None;
        }
        let value = value.to_bits();
        let has = |voice: &Voice| voice.parameters.contains(&Parameter { id, value });
        let id = id.into();
        (!project.is_some_and(has)).then_some(Command::SetPluginParameter { track, id, value })
    }

    /// The user ended the drag on `track` with `Escape`: the next sync
    /// brings its plugin back to the project's voice. Returns whether a drag
    /// was open.
    pub fn cancel(&mut self, track: u64) -> bool {
        let allowed = self.tracks.get_mut(&track);
        allowed.and_then(|it| it.preview.take()).is_some()
    }

    /// When a change is to be captured next, for the window to call
    /// [`poll`](Self::poll) then.
    pub fn next_capture(&self) -> Option<Duration> {
        let live = self.tracks.values().filter(|it| it.live());
        live.filter_map(|it| it.kept.wake()).min()
    }

    /// Starts each run whose wait has ended at `now`, and asks for each
    /// capture that is due. A gesture that has been open too long is a
    /// change that a capture waits for.
    pub fn poll(&mut self, now: Duration) -> Vec<Plan> {
        let mut plans = Vec::new();
        for (&track, allowed) in &mut self.tracks {
            if matches!(allowed.host, Host::Waiting { until } if until <= now) {
                self.runs += 1;
                allowed.run = self.runs;
                allowed.done = allowed.number;
                allowed.host = Host::Loading;
                allowed.reload = None;
                allowed.gestures = Gestures::default();
                allowed.kept = Kept::default();
                plans.push(allowed.start(self.document, track));
                continue;
            }
            if !allowed.live() {
                continue;
            }
            let kept = &mut allowed.kept;
            if kept.gesture.is_some_and(|at| at + LONGEST_WAIT <= now) {
                allowed.gestures = Gestures::default();
                kept.gesture = None;
                kept.unsure(now);
            }
            if kept.due().is_some_and(|due| due <= now) {
                self.asks += 1;
                plans.push(allowed.ask(track, self.asks, false));
            }
        }
        plans
    }

    /// When the next run starts again, for the window to call
    /// [`poll`](Self::poll) then.
    pub fn next_retry(&self) -> Option<Duration> {
        let until = |allowed: &Track| match allowed.host {
            Host::Waiting { until } => Some(until),
            _ => None,
        };
        self.tracks.values().filter_map(until).min()
    }

    pub fn status(&self, track: u64) -> Status {
        let Some(allowed) = self.tracks.get(&track) else {
            return Status::Off;
        };
        match allowed.host {
            Host::Live { .. } if allowed.reload.is_some() => Status::Loading,
            Host::Loading => Status::Loading,
            Host::Live { .. } => Status::Live,
            Host::Restarting { .. } => Status::Restarting,
            Host::Waiting { until } => Status::Retry { at: until },
            Host::Failed => Status::Failed,
        }
    }

    /// Why the runs of `track` ended since the user started it, the first
    /// first.
    pub fn errors(&self, track: u64) -> &[String] {
        self.tracks
            .get(&track)
            .map_or(&[], |allowed| allowed.errors.as_slice())
    }
}
