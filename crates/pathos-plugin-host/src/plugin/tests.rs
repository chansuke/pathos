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
use pathos_plugin_ipc::ring::{Before, Receiver, Sender, Sent, Taken};
use pathos_plugin_ipc::values::SLOTS;
use pathos_plugin_ipc::wait::{Deadline, Sleeper, pipe};
use pathos_test_plugin::ports::{
    INPUTS, MOST_CHANNELS, MOST_PORTS, NO_STATE, OUTPUTS, SURROUND, layout,
};
use pathos_test_plugin::{
    ACTIVE_FLUSHES, DEFAULT_GAIN, FAULT, FAULT_FAILED, FAULT_LATE, FLOOD, GAIN, GESTURE,
    GESTURE_CLEAN, GESTURE_FLOOD, GESTURE_GAIN, GESTURE_IGNORED, GESTURE_INVALID, GESTURE_MARK,
    GESTURE_NO_VALUE, GESTURE_NOT_RECORDED, GESTURE_RESCAN_TEXT, GESTURE_RESCAN_VALUES, ID, PORTS,
    PORTS_NOW, PROCESS_CALLS, sample,
};

use super::*;
use crate::audio::Values;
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
    /// What the plugin and the audio thread wake; the test serves the
    /// plugin itself.
    main: Sleeper,
    _alone: MutexGuard<'static, ()>,
}

fn activate(id: &str, mode: Mode) -> Test {
    let alone = alone();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let file = std::env::current_exe().unwrap().with_file_name(name);
    let (sleeper, waker) = pipe().unwrap();
    let for_plugin = waker.as_fd().try_clone_to_owned().unwrap().into();
    let (main, wakes_main) = pipe().unwrap();
    let mut plugin = Plugin::load(&file, id, Asked::new(wakes_main), for_plugin).unwrap();
    let (done, host_is_done) = pipe().unwrap();
    let (sends, receives) = mpsc::channel();
    thread::spawn(move || while done.sleep().is_ok_and(|open| open) && sends.send(()).is_ok() {});
    let (ring, file) = SharedRing::create().unwrap();
    let (values, receiver) = values::channel();
    let (outputs, taken) = output::channel();
    let exchange = Exchange {
        receiver: Receiver::new(SharedRing::map(&file).unwrap(), MAX),
        sleeper,
        done: host_is_done,
        keys: 0,
        time: 0,
        values: Values::new(receiver),
        outputs,
    };
    let activation = Activation {
        rate: RATE,
        max_frames: MAX as u32,
        mode,
    };
    allocations::start_again();
    plugin
        .activate(activation, exchange, (values, taken))
        .unwrap();
    Test {
        plugin: Some(plugin),
        sender: Sender::new(ring),
        waker,
        done: receives,
        main,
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
        self.done.recv_timeout(LIMIT).unwrap();
        let mut out = vec![[9.0; 2]; frames];
        (self.sender.take(&sent, &mut out), out)
    }

    /// Sends a whole block with `event` at its first frame, and does not
    /// wait for it.
    fn send(&mut self, event: Option<EventKind>) -> Sent {
        let event = event.map(|kind| Event { frame: 0, kind });
        let sent = self
            .sender
            .send(MAX, event.as_slice(), None, Before::default())
            .unwrap();
        self.waker.wake();
        sent
    }

    /// Sends a block that the plugin holds until a state is saved, and
    /// returns once the plugin processes it.
    fn hold(&mut self) -> Sent {
        let calls = self.value(PROCESS_CALLS);
        let sent = self.send(Some(EventKind::Parameter {
            id: FAULT,
            value: FAULT_LATE,
        }));
        let deadline = Deadline::after(LIMIT);
        while self.value(PROCESS_CALLS) == calls {
            assert!(!deadline.has_passed(), "the block was not processed");
            thread::yield_now();
        }
        sent
    }

    /// Sends `values` as one group, as the host's main loop does, and gives
    /// the answer of the audio thread. This thread is the plugin's main
    /// thread, so the audio thread wakes it.
    fn set(&mut self, values: &[(u32, f64)]) -> Result<(), Failure> {
        self.plugin().send_values(values)?;
        self.set_after_sending()
    }

    /// The answer to the group that was sent.
    fn set_after_sending(&mut self) -> Result<(), Failure> {
        let deadline = Deadline::after(LIMIT);
        loop {
            if let Some(answer) = self.plugin().answer() {
                return answer;
            }
            assert!(self.plugin().waits());
            assert!(!deadline.has_passed(), "the audio thread did not answer");
            // The audio thread wakes the main thread once it has answered.
            let limit = Some(Duration::from_millis(100));
            if files::poll(self.main.as_fd(), None, &[], limit)
                .unwrap()
                .woken
            {
                self.main.sleep().unwrap();
            }
        }
    }

    fn value(&mut self, id: u32) -> f64 {
        let parameters = self.plugin().parameters();
        parameters.iter().find(|it| it.id == id).unwrap().value
    }
}

const LIMIT: Duration = Duration::from_secs(15);

/// A note's frames with `gain`, from its start.
fn with_gain(gain: f64) -> impl Iterator<Item = Frame> {
    (0..).map(move |age| {
        let left = sample(age, RATE, KEY, 1.0, gain);
        [left, left * -0.5]
    })
}

/// A group that is whole when a block waits is set at the first frame of the
/// block, not in a flush, and makes no allocation. The block is finished
/// before the group is answered.
#[test]
fn a_group_of_values_is_set_at_the_first_frame_of_the_next_block() {
    let mut test = activate(ID, Mode::Playback);
    let first = test.hold();
    let second = test.send(on());
    test.plugin()
        .send_values(&[(GAIN, 0.125), (GAIN, 0.25)])
        .unwrap();
    test.plugin().save_state().unwrap();
    test.set_after_sending().unwrap();
    let mut out = vec![[9.0; 2]; MAX];
    assert_eq!(test.sender.take(&first, &mut out), Taken::Sound);
    assert_eq!(test.sender.take(&second, &mut out), Taken::Sound);
    assert!(out.into_iter().eq(with_gain(0.25).take(MAX)));
    assert_eq!(allocations::count(), 0);
    assert_eq!(test.value(ACTIVE_FLUSHES), 0.0);
    assert_eq!(test.value(PROCESS_CALLS), 2.0);
    assert!(!test.plugin().waits());
}

/// While no block comes, a group is set in one flush. A group larger than
/// the queue is sent in parts, and the plugin gets it whole, also when it
/// restarts on the way. None makes an allocation.
#[test]
fn a_group_is_set_in_a_flush_while_no_block_comes() {
    let mut test = activate(ID, Mode::Playback);
    for (count, flushes) in [(0, 1.0), (1, 2.0), (SLOTS - 1, 3.0), (SLOTS, 4.0)] {
        let values: Vec<_> = (0..count).map(|it| (GAIN, it as f64 / 4096.0)).collect();
        test.set(&values).unwrap();
        assert_eq!(test.value(ACTIVE_FLUSHES), flushes, "{count}");
        if let Some(&(_, last)) = values.last() {
            assert_eq!(test.value(GAIN), last);
        }
    }
    let values: Vec<_> = (0..MAX_ITEMS)
        .map(|it| (GAIN, it as f64 / 16384.0))
        .collect();
    test.plugin().send_values(&values).unwrap();
    test.plugin().restart().unwrap();
    // The thread that ended freed what it had.
    allocations::start_again();
    assert_eq!(test.set_after_sending(), Ok(()));
    assert_eq!(test.value(ACTIVE_FLUSHES), 5.0);
    assert_eq!(test.value(GAIN), values[MAX_ITEMS - 1].1);
    assert_eq!(allocations::count(), 0);
    let (taken, out) = test.process(on(), MAX);
    assert_eq!(taken, Taken::Sound);
    assert!(
        out.into_iter()
            .eq(with_gain(values[MAX_ITEMS - 1].1).take(MAX))
    );
}

/// A group whose block fails is not answered as used, and the next group is
/// answered again.
#[test]
fn a_group_whose_block_fails_is_answered_as_failed() {
    let mut test = activate(ID, Mode::Playback);
    test.hold();
    let sent = test.send(None);
    test.plugin()
        .send_values(&[(GAIN, 0.25), (FAULT, FAULT_FAILED)])
        .unwrap();
    test.plugin().save_state().unwrap();
    let reason = "the plugin failed to process the block with the values, so it may have used \
                  only some of them";
    assert_eq!(test.set_after_sending(), Err(reason.to_owned()));
    let mut out = vec![[9.0; 2]; MAX];
    assert_eq!(test.sender.take(&sent, &mut out), Taken::Failed);
    assert_eq!(test.set(&[(GAIN, 0.75)]), Ok(()));
    assert_eq!(test.value(GAIN), 0.75);
}

/// A group with one value that cannot be set is refused whole on the main
/// thread, and the audio thread gets nothing.
#[test]
fn an_active_plugin_gets_no_value_of_a_group_that_is_refused() {
    let mut test = activate(ID, Mode::Playback);
    let refused = test.plugin().send_values(&[(GAIN, 0.25), (999, 0.5)]);
    assert_eq!(refused, Err("the plugin has no parameter 999".to_owned()));
    assert!(!test.plugin().waits());
    assert_eq!(test.value(GAIN), DEFAULT_GAIN);
    assert_eq!(test.value(ACTIVE_FLUSHES), 0.0);
}

/// A block in which the plugin reports `gesture`, one of the `GESTURE_`
/// values, and what the main thread then tells the app.
fn report(test: &mut Test, gesture: f64) -> Vec<Reply> {
    let event = EventKind::Parameter {
        id: GESTURE,
        value: gesture,
    };
    assert_eq!(test.process(Some(event), MAX).0, Taken::Sound);
    test.serve().unwrap()
}

fn changed(changes: &[Change]) -> Vec<Reply> {
    changes.iter().copied().map(Reply::Changed).collect()
}

/// The start of a gesture on the gain, its value and its end.
fn clean() -> Vec<Reply> {
    changed(&[
        Change::Begin(GAIN),
        Change::Value {
            id: GAIN,
            value: GESTURE_GAIN,
        },
        Change::End {
            id: GAIN,
            value: GESTURE_GAIN,
        },
    ])
}

/// The audio thread copies a gesture in a block without allocating, and the
/// main thread tells it with the value that it reads at the end. A gesture
/// without a value gets that value too.
#[test]
fn a_gesture_in_a_block_is_told_in_order() {
    let mut test = activate(ID, Mode::Playback);
    assert_eq!(report(&mut test, GESTURE_CLEAN), clean());
    assert_eq!(allocations::count(), 0);
    let end = Change::End {
        id: GAIN,
        value: GESTURE_GAIN,
    };
    let without_value = changed(&[Change::Begin(GAIN), end]);
    assert_eq!(report(&mut test, GESTURE_NO_VALUE), without_value);
}

/// A plugin that gets no block reports in a flush, which is told before the
/// answer to the values of the flush.
#[test]
fn an_idle_plugin_tells_its_gesture_from_a_flush() {
    let mut test = activate(ID, Mode::Playback);
    test.set(&[(GESTURE, GESTURE_CLEAN)]).unwrap();
    assert_eq!(test.value(ACTIVE_FLUSHES), 1.0);
    assert_eq!(test.serve().unwrap(), clean());
    assert_eq!(allocations::count(), 0);
}

/// A value that may not be recorded or is not valid is another change. A
/// meter's value and a value for one key are not told at all.
#[test]
fn only_values_that_a_project_may_keep_are_told_as_values() {
    let mut test = activate(ID, Mode::Playback);
    assert_eq!(
        report(&mut test, GESTURE_NOT_RECORDED),
        changed(&[Change::Other])
    );
    assert_eq!(report(&mut test, GESTURE_IGNORED), []);
    let invalid = changed(&[Change::Other; 3]);
    assert_eq!(report(&mut test, GESTURE_INVALID), invalid);
    assert_eq!(allocations::count(), 0);
}

/// More outputs than fit are lost without an allocation, and the loss is
/// told although each was a meter's. The next gesture is told whole.
#[test]
fn a_flood_of_outputs_is_told_as_a_change_and_the_next_gesture_works() {
    const { assert!(FLOOD > SLOTS) };
    let mut test = activate(ID, Mode::Playback);
    assert_eq!(report(&mut test, GESTURE_FLOOD), changed(&[Change::Other]));
    assert_eq!(allocations::count(), 0);
    assert_eq!(report(&mut test, GESTURE_CLEAN), clean());
}

/// A mark of the state and a rescan of the values are changes; a rescan of
/// the texts changes only the parameters' list.
#[test]
fn a_mark_and_a_rescan_of_values_are_changes() {
    let mut test = activate(ID, Mode::Playback);
    assert_eq!(report(&mut test, GESTURE_MARK), changed(&[Change::Other]));
    let values = [Reply::ParametersChanged, Reply::Changed(Change::Other)];
    assert_eq!(report(&mut test, GESTURE_RESCAN_VALUES), values);
    assert_eq!(
        report(&mut test, GESTURE_RESCAN_TEXT),
        [Reply::ParametersChanged]
    );
}

/// A project may keep no value of a plugin without the state extension, so
/// each of its changes is told as another change.
#[test]
fn every_change_of_a_plugin_without_state_is_another_change() {
    let mut test = activate(NO_STATE, Mode::Playback);
    assert_eq!(
        report(&mut test, GESTURE_CLEAN),
        changed(&[Change::Other; 3])
    );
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
