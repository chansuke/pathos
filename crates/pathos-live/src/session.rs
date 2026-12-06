//! Which live runs the user allowed, what each was sent last, and when one
//! that ended starts again. [`Session`] starts nothing: it gives the window
//! [`Plan`]s to carry out, as `Jobs` does for a freeze, and the window passes
//! what each run says to [`Session::hear`]. The window also gives the time,
//! from its own clock, so the rules here read none.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{Command, Parameter, PluginFormat, PluginIdentifier, Project};

use crate::gesture::{Change, Gesture, Gestures};
use crate::voice::{Sync, Voice, sync};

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
    /// Whether the plugin of its run changed something by itself that the
    /// project does not have.
    modified: bool,
}

impl Track {
    /// Whether its run has a host.
    fn runs(&self) -> bool {
        matches!(
            self.host,
            Host::Loading | Host::Live { .. } | Host::Restarting { .. }
        )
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
        let parameters = &mut self.voice.parameters;
        match parameters.binary_search_by_key(&id, |parameter| parameter.id) {
            Ok(at) if parameters[at].value == value => return None,
            Ok(at) => parameters[at].value = value,
            Err(at) => parameters.insert(at, Parameter { id, value }),
        }
        let id = id.into();
        Some(Command::SetPluginParameter { track, id, value })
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
    /// The last run and settings numbers given.
    runs: u64,
    numbers: u64,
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
            voice,
            host: Host::Loading,
            reload: None,
            retries: 0,
            errors: Vec::new(),
            gestures: Gestures::default(),
            modified: false,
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
    /// again. A track without a host keeps the voice for its next run.
    pub fn sync(&mut self, mut voice_of: impl FnMut(u64) -> Option<Voice>) -> Vec<Plan> {
        let mut plans = Vec::new();
        let numbers = &mut self.numbers;
        self.tracks.retain(|&track, allowed| {
            let wants = voice_of(track);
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
                // A reload replaced what the plugin had changed.
                if allowed.reload.is_some_and(|reload| number >= reload) {
                    allowed.reload = None;
                    allowed.modified = false;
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
    /// Any other change of a current run marks its track as modified, as
    /// does a gesture that ends on older settings, since the plugin may
    /// have lost a newer value. News of an old run changes nothing.
    pub fn changed(&mut self, changed: Changed) -> Option<Command> {
        let Changed {
            document,
            track,
            run,
            number,
            change,
        } = changed;
        let allowed = self.current(document, track, run)?;
        match allowed.gestures.take(number, change) {
            Gesture::Open => None,
            Gesture::Ended { id, value } if number == allowed.number => {
                allowed.keep(track, id, value)
            }
            Gesture::Ended { .. } | Gesture::Unclear => {
                allowed.modified = true;
                None
            }
        }
    }

    /// Whether the plugin of `track`'s run changed something by itself that
    /// the project does not have.
    pub fn modified(&self, track: u64) -> bool {
        self.tracks
            .get(&track)
            .is_some_and(|allowed| allowed.modified)
    }

    /// Starts each run whose wait has ended at `now`.
    pub fn poll(&mut self, now: Duration) -> Vec<Plan> {
        let mut plans = Vec::new();
        for (&track, allowed) in &mut self.tracks {
            if matches!(allowed.host, Host::Waiting { until } if until <= now) {
                self.runs += 1;
                allowed.run = self.runs;
                allowed.host = Host::Loading;
                allowed.reload = None;
                allowed.gestures = Gestures::default();
                allowed.modified = false;
                plans.push(allowed.start(self.document, track));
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
