//! The app's audio thread must not allocate or free while it exchanges blocks
//! with a host (ADR 18, ADR 41). This binary counts every allocation and free
//! that its thread makes in the exchange. A track without a host has no
//! `Playback`, so the app makes no call for it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::Path;
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostProgram, Playback, Played};
use pathos_plugin_ipc::block::{Event, EventKind};
use pathos_plugin_ipc::ring::{MAX_EVENTS, NotSent, SLOTS, Taken};
use pathos_plugin_ipc::wait::Deadline;
use pathos_test_plugin::{FAULT, FAULT_HANG, ID};

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

fn count() {
    // `try_with` because the allocator also runs while thread locals are
    // being torn down.
    let _ = COUNTING.try_with(|counting| {
        if counting.get() {
            COUNT.with(|count| count.set(count.get() + 1));
        }
    });
}

// SAFETY: it forwards every call to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        count();
        // SAFETY: `pointer` came from this allocator, which is `System`'s.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        // SAFETY: `pointer` came from this allocator, which is `System`'s.
        unsafe { System.realloc(pointer, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const BLOCK: usize = 256;

fn soon() -> Deadline {
    Deadline::after(Duration::from_secs(60))
}

/// Exchanges a block and checks that this made no allocation or free.
fn exchange(playback: &mut Playback, events: &[Event], seek: bool) -> Played {
    let mut out = [[0.0; 2]; BLOCK];
    COUNT.with(|count| count.set(0));
    COUNTING.with(|counting| counting.set(true));
    let played = playback.exchange(events, seek, &mut out);
    COUNTING.with(|counting| counting.set(false));
    assert_eq!(COUNT.with(Cell::get), 0, "{played:?}");
    played
}

#[test]
fn exchanging_blocks_neither_allocates_nor_frees() {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host")).env("HOME", home);
    let mut host = Host::start(program, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin = std::env::current_exe().unwrap().with_file_name(name);
    host.load(&plugin, ID, soon()).unwrap();
    let (mut playback, _) = host.playback(48_000, BLOCK as u32, soon()).unwrap();

    let note = Event {
        frame: 0,
        kind: EventKind::NoteOn {
            note: 1,
            key: 60,
            velocity: 1.0,
        },
    };
    let notes = vec![note; MAX_EVENTS];
    let too_many = vec![note; MAX_EVENTS + 1];
    let mut heard = false;
    for (events, seek) in [
        (&notes[..], false),
        (&[], false),
        (&[], true),
        (&too_many, false),
    ] {
        let Played::Exchanged(exchanged) = exchange(&mut playback, events, seek) else {
            panic!("the host has ended");
        };
        heard |= exchanged.taken == Taken::Sound;
        // The next exchange takes the result of a block that was sent.
        if exchanged.sent.is_ok() {
            assert!(playback.wait_until_ready(soon()).unwrap(), "not done");
        }
    }
    assert!(heard, "a result was taken");

    // The host hangs, so results are late and then the ring is full.
    let hang = Event {
        frame: 0,
        kind: EventKind::Parameter {
            id: FAULT,
            value: FAULT_HANG,
        },
    };
    exchange(&mut playback, &[hang], false);
    let mut full = false;
    for _ in 0..2 * SLOTS {
        if let Played::Exchanged(exchanged) = exchange(&mut playback, &[note], false) {
            full |= exchanged.sent == Err(NotSent::Full);
        }
    }
    assert!(full, "the ring was full");

    host.stop();
    assert_eq!(exchange(&mut playback, &[note], true), Played::Ended);
}
