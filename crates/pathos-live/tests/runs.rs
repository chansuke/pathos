//! Generated sequences of clicks, edits, news of current and old runs, and
//! time, against what a session promises (ADR 41): a plugin starts only on
//! a click or as a retry of a run that was live, a run is never numbered
//! twice, a track has one host at most, old news changes nothing, and a run
//! gets the project's latest voice.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use pathos_core::{Parameter, PluginFormat, PluginIdentifier};
use pathos_live::session::{
    LIVE_FOR_NEW_RETRIES, News, NotLoaded, Plan, RETRY_DELAYS, Session, Status, What,
};
use pathos_live::voice::Voice;
use proptest::prelude::*;

const TRACKS: u64 = 3;

/// A few voices: one CLAP plugin with three settings, another CLAP plugin
/// and a VST3 one.
fn voice(index: u8) -> Voice {
    let (format, name, values): (_, _, &[(u32, f64)]) = match index {
        0 => (PluginFormat::Clap, "synth", &[]),
        1 => (PluginFormat::Clap, "synth", &[(1, 0.5)]),
        2 => (PluginFormat::Clap, "synth", &[(1, 0.25), (2, 1.0)]),
        3 => (PluginFormat::Clap, "piano", &[]),
        _ => (PluginFormat::Vst3, "synth", &[]),
    };
    Voice {
        format,
        identifier: PluginIdentifier::new(name).unwrap(),
        state: None,
        parameters: values
            .iter()
            .map(|&(id, value)| Parameter {
                id,
                value: value.to_bits(),
            })
            .collect(),
    }
}

fn same_plugin(a: &Voice, b: &Voice) -> bool {
    (a.format, a.identifier) == (b.format, b.identifier)
}

fn file(track: u64) -> PathBuf {
    PathBuf::from(format!("/plugins/{track}.clap"))
}

#[derive(Clone, Debug)]
enum Step {
    /// The user clicks `Load` while the track's plugin is that of the voice
    /// `clicked`, and the load follows when the project's voice is `now`,
    /// maybe after another document was opened.
    Load {
        track: u64,
        clicked: u8,
        now: u8,
        reopened: bool,
    },
    Unload(u64),
    Open,
    /// An edit: the voice of each track, or none.
    Sync([Option<u8>; TRACKS as usize]),
    /// News of the last run of a track, or of the one before it, or of the
    /// document before.
    Hear {
        track: u64,
        older_run: bool,
        older_document: bool,
        what: What,
    },
    /// Time passes, then the window polls.
    Wait(u64),
}

fn what() -> impl Strategy<Value = What> {
    prop_oneof![
        3 => Just(What::Ready),
        1 => Just(What::Restarting),
        1 => Just(What::Restarted),
        2 => (0u64..16).prop_map(|number| What::Done { number }),
        2 => Just(What::Ended("crashed".into())),
        1 => Just(What::Failed("activate".into())),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => (0..TRACKS, 0u8..5, 0u8..5, prop::bool::weighted(0.1)).prop_map(
            |(track, clicked, now, reopened)| Step::Load { track, clicked, now, reopened }
        ),
        1 => (0..TRACKS).prop_map(Step::Unload),
        1 => Just(Step::Open),
        2 => prop::array::uniform3(prop::option::weighted(0.9, 0u8..5)).prop_map(Step::Sync),
        8 => (0..TRACKS, prop::bool::weighted(0.2), prop::bool::weighted(0.1), what())
            .prop_map(|(track, older_run, older_document, what)| Step::Hear {
                track,
                older_run,
                older_document,
                what,
            }),
        3 => prop_oneof![0u64..3, 0u64..40, Just(600)].prop_map(Step::Wait),
    ]
}

/// What the test knows from the plans and the news alone.
#[derive(Default)]
struct Seen {
    now: Duration,
    document: u64,
    last_run: u64,
    last_number: u64,
    /// The run of each track that has a host.
    hosts: BTreeMap<u64, u64>,
    /// The last run started for each track.
    runs: BTreeMap<u64, u64>,
    /// The tracks that the user allowed to run.
    allowed: BTreeSet<u64>,
    /// The project's voice of each allowed track.
    voices: BTreeMap<u64, Voice>,
    /// When the last run of a track became live.
    live_since: BTreeMap<u64, Duration>,
    /// The automatic starts of a track since the user's or a long run.
    retries: BTreeMap<u64, usize>,
    /// The reasons that runs of a track ended since the user's start.
    errors: BTreeMap<u64, usize>,
    /// The settings number of the last voice that each track was given,
    /// and every number that a plan carried with a new voice.
    numbers: BTreeMap<u64, u64>,
    used: BTreeSet<u64>,
    /// The tracks whose voice changed while they had no host, so that their
    /// next run gets a voice that no plan has carried.
    changed: BTreeSet<u64>,
}

impl Seen {
    fn start(&mut self, plan: &Plan, retry: bool) -> Result<u64, TestCaseError> {
        let Plan::Start {
            document,
            track,
            run,
            number,
            voice,
            file: started,
        } = plan
        else {
            return Err(TestCaseError::fail(format!("not a start: {plan:?}")));
        };
        prop_assert_eq!(*document, self.document);
        prop_assert!(*run > self.last_run, "run {} is not new", run);
        self.last_run = *run;
        prop_assert!(
            !self.hosts.contains_key(track),
            "a second host of {}",
            track
        );
        prop_assert!(
            self.allowed.contains(track),
            "{} starts without a click",
            track
        );
        prop_assert_eq!(Some(voice), self.voices.get(track));
        prop_assert_eq!(voice.format, PluginFormat::Clap);
        prop_assert_eq!(started, &file(*track));
        let given = self.numbers.get(track).copied();
        if !retry || self.changed.remove(track) {
            prop_assert!(
                !self.used.contains(number) && given.is_none_or(|given| *number > given),
                "a new voice of {} has the number {} again",
                track,
                number
            );
        } else {
            prop_assert_eq!(
                Some(*number),
                given,
                "a retry of {} with another number",
                track
            );
        }
        self.used.insert(*number);
        self.numbers.insert(*track, *number);
        self.last_number = self.last_number.max(*number);
        if retry {
            let retries = self.retries.entry(*track).or_default();
            *retries += 1;
        }
        self.hosts.insert(*track, *run);
        self.runs.insert(*track, *run);
        self.live_since.remove(track);
        Ok(*track)
    }

    fn stop(&mut self, plan: &Plan) -> Result<(), TestCaseError> {
        let Plan::Stop { track, run } = plan else {
            return Err(TestCaseError::fail(format!("not a stop: {plan:?}")));
        };
        prop_assert_eq!(self.hosts.remove(track), Some(*run));
        self.allowed.remove(track);
        Ok(())
    }
}

fn check(steps: Vec<Step>) -> Result<(), TestCaseError> {
    let mut session = Session::default();
    let mut seen = Seen::default();
    for step in steps {
        match step {
            Step::Load {
                track,
                clicked,
                now,
                reopened,
            } => {
                let click = session.click(track, &voice(clicked));
                if reopened {
                    for plan in session.open() {
                        seen.stop(&plan)?;
                    }
                    seen.allowed.clear();
                    seen.document += 1;
                }
                let expected = if voice(now).format != PluginFormat::Clap {
                    Err(NotLoaded::NotClap(voice(now).format))
                } else if reopened || !same_plugin(&voice(clicked), &voice(now)) {
                    Err(NotLoaded::Stale)
                } else if seen.hosts.contains_key(&track) {
                    Err(NotLoaded::Running)
                } else {
                    Ok(())
                };
                let loaded = session.load(click, voice(now), file(track));
                match loaded {
                    Ok(plan) => {
                        prop_assert_eq!(expected, Ok(()));
                        let Plan::Start { number, .. } = plan else {
                            unreachable!()
                        };
                        prop_assert!(number > seen.last_number);
                        seen.changed.remove(&track);
                        seen.allowed.insert(track);
                        seen.voices.insert(track, voice(now));
                        seen.start(&plan, false)?;
                        seen.retries.insert(track, 0);
                        seen.errors.insert(track, 0);
                        prop_assert!(session.errors(track).is_empty());
                    }
                    Err(error) => prop_assert_eq!(expected, Err(error)),
                }
            }
            Step::Unload(track) => {
                match session.unload(track) {
                    Some(plan) => seen.stop(&plan)?,
                    None => prop_assert!(!seen.hosts.contains_key(&track)),
                }
                seen.allowed.remove(&track);
            }
            Step::Open => {
                for plan in session.open() {
                    seen.stop(&plan)?;
                }
                prop_assert!(seen.hosts.is_empty());
                seen.allowed.clear();
                seen.document += 1;
            }
            Step::Sync(voices) => {
                let wants = |track: u64| voices[track as usize].map(voice);
                let mut sent = BTreeSet::new();
                for plan in session.sync(wants) {
                    match &plan {
                        Plan::Voice {
                            track,
                            run,
                            number,
                            voice,
                            ..
                        } => {
                            prop_assert_eq!(seen.hosts.get(track), Some(run));
                            prop_assert_eq!(Some(voice.clone()), wants(*track));
                            prop_assert!(*number > seen.last_number);
                            seen.last_number = *number;
                            seen.used.insert(*number);
                            seen.numbers.insert(*track, *number);
                            prop_assert!(sent.insert(*track), "two voices for {}", track);
                        }
                        Plan::Stop { track, .. } => {
                            let old = &seen.voices[track];
                            prop_assert!(!wants(*track).is_some_and(|new| same_plugin(old, &new)));
                            seen.stop(&plan)?;
                        }
                        Plan::Start { .. } | Plan::Capture { .. } => {
                            prop_assert!(false, "an edit starts {:?}", plan)
                        }
                    }
                }
                for track in 0..TRACKS {
                    let kept = seen.allowed.contains(&track)
                        && wants(track).is_some_and(|new| same_plugin(&seen.voices[&track], &new));
                    if kept {
                        let new = wants(track).unwrap();
                        let differs = seen.voices[&track] != new;
                        if seen.hosts.contains_key(&track) {
                            prop_assert_eq!(
                                sent.contains(&track),
                                differs,
                                "voice plan of {}",
                                track
                            );
                        } else if differs {
                            seen.changed.insert(track);
                        }
                        seen.voices.insert(track, new);
                    } else {
                        prop_assert!(!seen.hosts.contains_key(&track));
                        seen.allowed.remove(&track);
                    }
                }
            }
            Step::Hear {
                track,
                older_run,
                older_document,
                what,
            } => {
                let last = seen.runs.get(&track).copied().unwrap_or(0);
                let run = if older_run {
                    last.saturating_sub(1)
                } else {
                    last
                };
                let document = seen.document.wrapping_sub(u64::from(older_document));
                let current = !older_document && seen.hosts.get(&track) == Some(&run);
                let before = session.clone();
                let news = News {
                    document,
                    track,
                    run,
                    what: what.clone(),
                };
                prop_assert_eq!(session.hear(news, seen.now), current);
                if !current {
                    prop_assert!(session == before, "old news changed the session");
                    continue;
                }
                match what {
                    What::Ready => {
                        seen.live_since.entry(track).or_insert(seen.now);
                    }
                    What::Ended(_) | What::Failed(_) => {
                        seen.hosts.remove(&track);
                        *seen.errors.entry(track).or_default() += 1;
                        let live = seen.live_since.get(&track).copied();
                        let retries = seen.retries.entry(track).or_default();
                        if live.is_some_and(|since| seen.now - since >= LIVE_FOR_NEW_RETRIES) {
                            *retries = 0;
                        }
                        let expected = match (&what, live) {
                            (What::Ended(_), Some(_)) if *retries < RETRY_DELAYS.len() => {
                                Status::Retry {
                                    at: seen.now + RETRY_DELAYS[*retries],
                                }
                            }
                            _ => Status::Failed,
                        };
                        prop_assert_eq!(session.status(track), expected);
                        prop_assert_eq!(session.errors(track).len(), seen.errors[&track]);
                    }
                    _ => {}
                }
            }
            Step::Wait(seconds) => {
                seen.now += Duration::from_secs(seconds);
                let due: Vec<u64> = (0..TRACKS)
                    .filter(|&track| {
                        matches!(session.status(track), Status::Retry { at } if at <= seen.now)
                    })
                    .collect();
                let mut started = Vec::new();
                for plan in session.poll(seen.now) {
                    started.push(seen.start(&plan, true)?);
                }
                prop_assert_eq!(started, due);
                for track in 0..TRACKS {
                    prop_assert!(
                        seen.retries
                            .get(&track)
                            .is_none_or(|r| *r <= RETRY_DELAYS.len())
                    );
                }
            }
        }
        for track in 0..TRACKS {
            let status = session.status(track);
            let hosted = matches!(status, Status::Loading | Status::Live | Status::Restarting);
            prop_assert_eq!(hosted, seen.hosts.contains_key(&track), "{:?}", status);
            prop_assert_eq!(status == Status::Off, !seen.allowed.contains(&track));
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn a_session_keeps_its_promises(steps in prop::collection::vec(step(), 1..60)) {
        check(steps)?;
    }
}
