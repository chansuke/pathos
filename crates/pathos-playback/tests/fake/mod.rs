//! A plugin host in memory, for the tests of live playback: the app's end
//! of a real ring, and a host that does each block as soon as it is sent,
//! so that its result is due at the next call. Its plugin sounds where it
//! is in the song and which keys sound, some frames late.

#![allow(dead_code, reason = "each test binary uses a part of it")]
#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::ring::{Before, Link, Played, Player, Receiver, Ring};

/// A block as the host got it.
#[derive(Clone, Debug, PartialEq)]
pub struct Got {
    pub frames: usize,
    pub before: Before,
    pub transport: Option<Transport>,
    pub events: Vec<Event>,
}

pub type Log = Arc<Mutex<Vec<Got>>>;

/// The modes of a fake.
pub const ANSWERS: usize = 0;
pub const SILENT: usize = 1;
pub const ENDED: usize = 2;

/// The link to a host in memory.
pub struct Fake {
    player: Player<Arc<Ring>>,
    host: Receiver<Arc<Ring>>,
    plugin: Plugin,
    log: Option<Log>,
    mode: Option<Arc<AtomicUsize>>,
}

impl Fake {
    /// A host of blocks of up to `block` frames at `rate`, whose plugin
    /// sounds as many frames late as `latency` says when it is reset. It
    /// logs each block to `log`.
    pub fn new(rate: u32, block: usize, latency: Arc<AtomicUsize>, log: Option<Log>) -> Self {
        let ring: Arc<Ring> = Arc::from(Ring::on_heap());
        let delay = vec![[0.0; 2]; latency.load(Ordering::Relaxed)];
        Self {
            player: Player::new(ring.clone()),
            host: Receiver::new(ring, block),
            plugin: Plugin {
                rate: f64::from(rate),
                latency,
                delay,
                at: 0,
                playing: false,
                frame: 0,
                keys: [None; 128],
                left: vec![0.0; block],
                right: vec![0.0; block],
            },
            log,
            mode: None,
        }
    }

    /// The fake follows `mode` from now on: it answers each block in time
    /// with [`ANSWERS`], answers none with [`SILENT`], or says that the host
    /// ended with [`ENDED`].
    pub fn with_mode(self, mode: Arc<AtomicUsize>) -> Self {
        Self {
            mode: Some(mode),
            ..self
        }
    }
}

/// What the plugin sounds on a frame of its input: one more than the frame
/// of the song while it plays, and the sum of one more than each key that
/// sounds.
pub fn sound(frame: Option<u64>, keys: impl Iterator<Item = u8>) -> Frame {
    let keys = keys.fold(0.0, |sum, key| sum + f32::from(key) + 1.0);
    [frame.map_or(0.0, |frame| (frame + 1) as f32), keys]
}

struct Plugin {
    rate: f64,
    latency: Arc<AtomicUsize>,
    /// The last frames of its sound, from `at` on, which it gives later.
    delay: Vec<Frame>,
    at: usize,
    playing: bool,
    /// The frame of the song.
    frame: u64,
    /// The identifier of the note on each key, if one sounds.
    keys: [Option<u32>; 128],
    left: Vec<f32>,
    right: Vec<f32>,
}

impl Plugin {
    fn song(&mut self, song: Transport) {
        self.playing = song.playing;
        self.frame = (song.seconds * self.rate).round() as u64;
    }

    fn event(&mut self, event: EventKind) {
        match event {
            EventKind::NoteOn { note, key, .. } => self.keys[usize::from(key)] = Some(note),
            EventKind::NoteOff { note, key } => {
                if self.keys[usize::from(key)] == Some(note) {
                    self.keys[usize::from(key)] = None;
                }
            }
            EventKind::Song(song) => self.song(song),
            EventKind::Parameter { .. } => {}
        }
    }

    fn process(
        &mut self,
        frames: usize,
        before: Before,
        transport: Option<Transport>,
        events: &[Event],
    ) {
        if before.reset {
            self.delay.clear();
            self.delay
                .resize(self.latency.load(Ordering::Relaxed), [0.0; 2]);
            self.at = 0;
            self.playing = false;
        }
        if before.reset || before.stop_notes {
            self.keys = [None; 128];
        }
        if let Some(song) = transport {
            self.song(song);
        }
        let mut events = events.iter().peekable();
        for index in 0..frames {
            while let Some(event) = events.next_if(|event| event.frame as usize == index) {
                self.event(event.kind);
            }
            let keys = (0..128u8).filter(|&key| self.keys[usize::from(key)].is_some());
            let mut sound = sound(self.playing.then_some(self.frame), keys);
            if self.playing {
                self.frame += 1;
            }
            if let Some(late) = self.delay.get_mut(self.at) {
                std::mem::swap(late, &mut sound);
                self.at = (self.at + 1) % self.delay.len();
            }
            [self.left[index], self.right[index]] = sound;
        }
    }
}

impl Link for Fake {
    fn exchange(
        &mut self,
        events: &[Event],
        song: Option<Transport>,
        seek: bool,
        out: &mut [Frame],
    ) -> Played {
        let mode = self
            .mode
            .as_ref()
            .map_or(ANSWERS, |mode| mode.load(Ordering::Relaxed));
        if mode == ENDED {
            out.fill([0.0; 2]);
            return Played::Ended;
        }
        let exchanged = self.player.exchange(events, song, seek, out);
        if mode == ANSWERS
            && let Ok(Some(block)) = self.host.receive()
        {
            let (frames, before, transport) = (block.frames(), block.before(), block.transport());
            if let Some(log) = &self.log {
                log.lock().unwrap().push(Got {
                    frames,
                    before,
                    transport,
                    events: block.events().to_vec(),
                });
            }
            self.plugin
                .process(frames, before, transport, block.events());
            let plugin = &self.plugin;
            block.finish(Some([&plugin.left[..frames], &plugin.right[..frames]]));
        }
        Played::Exchanged(exchanged)
    }
}

/// A link that gives each result in turn, with `value` in every sample of
/// the `n`th, and logs whether each call was a seek and how many events it
/// had.
pub struct Scripted {
    pub results: Vec<Played>,
    pub calls: Arc<Mutex<Vec<(bool, usize)>>>,
}

impl Link for Scripted {
    fn exchange(
        &mut self,
        events: &[Event],
        _song: Option<Transport>,
        seek: bool,
        out: &mut [Frame],
    ) -> Played {
        let mut calls = self.calls.lock().unwrap();
        calls.push((seek, events.len()));
        out.fill([calls.len() as f32; 2]);
        self.results
            .get(calls.len() - 1)
            .copied()
            .unwrap_or(Played::Ended)
    }
}
