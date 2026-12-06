//! Which live runs the user allowed, what each was sent last, and when one
//! that ended starts again. [`Session`] starts nothing: it gives the window
//! [`Plan`]s to carry out, as `Jobs` does for a freeze, and the window passes
//! what each run says to [`Session::hear`]. The window also gives the time,
//! from its own clock, so the rules here read none.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{PluginFormat, Project};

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

/// Why a track's plugin cannot start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotLoaded {
    NotClap(PluginFormat),
    /// A run of the track has a host already.
    Running,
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
    /// The host ended or stopped answering. The run starts again if it was
    /// live.
    Ended(String),
    /// A step failed that would fail again if it were repeated: loading the
    /// plugin, its settings, its ports or its activation.
    Failed(String),
}

/// What became of the host of a track's last run.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Host {
    Loading,
    Live {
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
    /// The automatic starts since the user's, or since a run played long.
    retries: usize,
}

impl Track {
    /// Whether its run has a host.
    fn runs(&self) -> bool {
        matches!(self.host, Host::Loading | Host::Live { .. })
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
    /// The tracks that `Load all` starts: each with an unfrozen CLAP plugin
    /// that has no host.
    pub fn to_load_all(&self, project: &Project) -> Vec<u64> {
        let loads = |track: &u64| {
            let live = project.plugin(*track).is_some_and(|plugin| {
                plugin.format == PluginFormat::Clap && plugin.freeze.is_none()
            });
            live && !self.tracks.get(track).is_some_and(Track::runs)
        };
        (0..project.track_count()).filter(loads).collect()
    }

    /// Starts a run of `track`'s plugin from `file`, which the user allowed
    /// with a click, with the project's `voice`.
    pub fn load(&mut self, track: u64, voice: Voice, file: PathBuf) -> Result<Plan, NotLoaded> {
        if voice.format != PluginFormat::Clap {
            return Err(NotLoaded::NotClap(voice.format));
        }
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
            retries: 0,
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

    /// Takes what a run says at the time `now`.
    pub fn hear(&mut self, news: News, now: Duration) {
        let Some(allowed) = self.tracks.get_mut(&news.track) else {
            return;
        };
        allowed.host = match (news.what, allowed.host) {
            (What::Ready, Host::Loading) => Host::Live { since: now },
            (What::Ended(_), Host::Live { since }) => {
                if now.saturating_sub(since) >= LIVE_FOR_NEW_RETRIES {
                    allowed.retries = 0;
                }
                match RETRY_DELAYS.get(allowed.retries) {
                    Some(delay) => {
                        allowed.retries += 1;
                        Host::Waiting {
                            until: now.saturating_add(*delay),
                        }
                    }
                    None => Host::Failed,
                }
            }
            (What::Ended(_) | What::Failed(_), _) => Host::Failed,
            (What::Ready, host) => host,
        };
    }

    /// Starts each run whose wait has ended at `now`.
    pub fn poll(&mut self, now: Duration) -> Vec<Plan> {
        let mut plans = Vec::new();
        for (&track, allowed) in &mut self.tracks {
            if matches!(allowed.host, Host::Waiting { until } if until <= now) {
                self.runs += 1;
                allowed.run = self.runs;
                allowed.host = Host::Loading;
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
}
