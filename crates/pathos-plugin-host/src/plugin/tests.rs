//! The plugin and its audio thread in the process of the test, which can
//! count what the thread allocates and choose when the main thread serves the
//! plugin. `tests/ports.rs` uses the real process.

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::os::fd::AsFd;
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::memory::SharedRing;
use pathos_plugin_ipc::ring::{Before, Receiver, Sender, Taken};
use pathos_plugin_ipc::wait::pipe;
use pathos_test_plugin::ports::{INPUTS, MOST_CHANNELS, MOST_PORTS, OUTPUTS, SURROUND, layout};
use pathos_test_plugin::{DEFAULT_GAIN, ID, PORTS, PORTS_NOW, sample};

use super::*;
use crate::callbacks::allocations;

const RATE: u32 = 48_000;
const KEY: u8 = 60;
const MAX: usize = 256;

/// Held by each test with an audio thread, since the count of the
/// allocations is that of all of them.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A test that failed may have left its audio thread running, which the
/// count would see, so the tests after it fail at once.
fn alone() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME
        .lock()
        .expect("an earlier test with an audio thread failed")
}

/// The app's end and the plugin.
struct Test {
    // It is dropped first, while the audio thread can still be woken.
    plugin: Option<Plugin>,
    sender: Sender<SharedRing>,
    waker: Waker,
    done: mpsc::Receiver<()>,
    _alone: MutexGuard<'static, ()>,
}

fn activate(id: &str, mode: Mode) -> Test {
    let alone = alone();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let file = std::env::current_exe().unwrap().with_file_name(name);
    let (sleeper, waker) = pipe().unwrap();
    let for_plugin = waker.as_fd().try_clone_to_owned().unwrap().into();
    let mut plugin = Plugin::load(&file, id, Asked::new(), for_plugin).unwrap();
    let (done, host_is_done) = pipe().unwrap();
    let (sends, receives) = mpsc::channel();
    thread::spawn(move || while done.sleep().is_ok_and(|open| open) && sends.send(()).is_ok() {});
    let (ring, file) = SharedRing::create().unwrap();
    let exchange = Exchange {
        receiver: Receiver::new(SharedRing::map(&file).unwrap(), MAX),
        sleeper,
        done: host_is_done,
        keys: 0,
        time: 0,
    };
    let activation = Activation {
        rate: RATE,
        max_frames: MAX as u32,
        mode,
    };
    allocations::start_again();
    plugin.activate(activation, exchange).unwrap();
    Test {
        plugin: Some(plugin),
        sender: Sender::new(ring),
        waker,
        done: receives,
        _alone: alone,
    }
}

impl Drop for Test {
    /// Stopping the audio thread of a test that failed can wait for ever,
    /// since what failed can be the wake-up that stops it. So that the test
    /// ends, its plugin is left behind.
    fn drop(&mut self) {
        if thread::panicking() {
            std::mem::forget(self.plugin.take());
        }
    }
}

impl Test {
    fn plugin(&mut self) -> &mut Plugin {
        self.plugin
            .as_mut()
            .expect("the plugin is dropped only with the test")
    }

    /// What the plugin's main thread tells the app, in order.
    fn serve(&mut self) -> Result<Vec<Reply>, Failure> {
        let mut news = Vec::new();
        self.plugin().serve(&mut |reply| news.push(reply))?;
        Ok(news)
    }

    /// Sends one block, and returns its result once it is done.
    fn process(&mut self, event: Option<EventKind>, frames: usize) -> (Taken, Vec<Frame>) {
        self.process_in_song(event, None, frames)
    }

    fn process_in_song(
        &mut self,
        event: Option<EventKind>,
        transport: Option<Transport>,
        frames: usize,
    ) -> (Taken, Vec<Frame>) {
        let event = event.map(|kind| Event { frame: 0, kind });
        self.process_events(event.as_slice(), transport, frames)
    }

    fn process_events(
        &mut self,
        events: &[Event],
        transport: Option<Transport>,
        frames: usize,
    ) -> (Taken, Vec<Frame>) {
        let sent = self
            .sender
            .send(frames, events, transport, Before::default())
            .unwrap();
        self.waker.wake();
        self.done.recv_timeout(Duration::from_secs(15)).unwrap();
        let mut out = vec![[9.0; 2]; frames];
        (self.sender.take(&sent, &mut out), out)
    }
}

fn on() -> Option<EventKind> {
    Some(EventKind::NoteOn {
        note: 1,
        key: KEY,
        velocity: 1.0,
    })
}

fn change(parameter: u32, id: &str) -> Option<EventKind> {
    Some(EventKind::Parameter {
        id: parameter,
        value: layout(id) as f64,
    })
}

fn expected(age: u64) -> Frame {
    let left = sample(age, RATE, KEY, 1.0, DEFAULT_GAIN);
    [left, left * -0.5]
}

#[test]
fn the_audio_thread_neither_allocates_nor_frees_with_many_ports() {
    for id in [ID, MOST_PORTS, MOST_CHANNELS] {
        let mut test = activate(id, Mode::Playback);
        let song = Transport {
            beats: 1.5,
            seconds: 0.75,
            tempo: 120.0,
            playing: true,
        };
        for (frames, song) in [(1, None), (MAX, None), (17, Some(song)), (MAX, Some(song))] {
            let (taken, out) = test.process_in_song(on(), song, frames);
            assert_eq!(taken, Taken::Sound, "{id}");
            assert_ne!(out, vec![[0.0; 2]; frames], "{id}");
        }
        // A song at every frame, so a call for each, with a note in each.
        let mut events = Vec::new();
        for frame in 0..MAX as u32 {
            let note = EventKind::NoteOn {
                note: frame,
                key: KEY,
                velocity: 1.0,
            };
            events.push(Event {
                frame,
                kind: EventKind::Song(song),
            });
            events.push(Event { frame, kind: note });
        }
        let (taken, out) = test.process_events(&events, None, MAX);
        assert_eq!(taken, Taken::Sound, "{id}");
        assert_ne!(out, vec![[0.0; 2]; MAX], "{id}");
        // The thread waits for the next block and runs no other code.
        assert_eq!(allocations::count(), 0, "{id}");
    }
    // The count does see what an audio thread does.
    let _alone = alone();
    allocations::start_again();
    thread::spawn(|| {
        crate::callbacks::become_audio_thread();
        drop(std::hint::black_box(Box::new(1)));
    })
    .join()
    .unwrap();
    assert!(allocations::count() >= 2);
}

/// Some plugins ask for the restart too.
#[test]
fn no_block_is_processed_between_a_change_of_the_ports_and_the_restart() {
    for asks_too in [false, true] {
        let mut test = activate(OUTPUTS, Mode::Playback);
        let (taken, _) = test.process(change(PORTS_NOW, INPUTS), MAX);
        assert_eq!(taken, Taken::Sound);
        test.plugin().call_back();
        test.plugin()
            .asked
            .restart
            .store(asks_too, Ordering::Release);
        for _ in 0..3 {
            assert_eq!(test.process(on(), MAX).0, Taken::Failed);
        }
        assert_eq!(
            test.serve(),
            Ok(vec![Reply::Restarting, Reply::Restarted(0)])
        );
        let (taken, out) = test.process(on(), MAX);
        assert_eq!(taken, Taken::Sound);
        for (age, out) in (0..).zip(out) {
            assert_eq!(out, expected(age));
        }
        assert_eq!(test.serve(), Ok(Vec::new()), "one restart is enough");
    }
}

#[test]
fn a_change_of_the_ports_in_a_freeze_is_a_failure_with_the_reason() {
    let mut test = activate(OUTPUTS, Mode::Offline);
    test.process(change(PORTS_NOW, INPUTS), MAX);
    let reason = "the plugin changed its audio ports while it rendered offline";
    assert_eq!(test.serve(), Err(reason.to_owned()));
    assert_eq!(test.process(on(), MAX).0, Taken::Failed);
}

#[test]
fn ports_that_are_not_supported_after_a_restart_are_a_failure_with_the_reason() {
    let mut test = activate(OUTPUTS, Mode::Playback);
    test.process(change(PORTS, SURROUND), MAX);
    let reason = "only mono and stereo are supported, and the main output of this plugin has \
                  6 channels";
    assert_eq!(test.serve(), Err(reason.to_owned()));
    assert!(!test.plugin().is_active());
}
