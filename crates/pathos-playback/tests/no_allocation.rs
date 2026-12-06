//! The audio thread must not allocate or free (ADR 18). This binary counts
//! every allocation and free made while the engine fills a block.

#![cfg(not(loom))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pathos_core::{
    AssetRef, Command, ContentHash, Edit, History, PPQ, PluginFormat, PluginIdentifier, Project,
};
use pathos_playback::engine::{Engine, Snapshot, Transport};
use pathos_playback::handoff::handoff;
use pathos_playback::live::{Format, LiveEnds, LiveReport, LiveState};
use pathos_playback::output::{buffer_len, fill_device};
use pathos_playback::state::States;
use pathos_render::{Assets, Audio, AudioCache, AudioError, Samples, Score};

use fake::Fake;

mod fake;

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

/// Runs `f` and returns how many times it allocated or freed.
fn allocations(f: impl FnOnce()) -> usize {
    COUNT.with(|count| count.set(0));
    COUNTING.with(|counting| counting.set(true));
    f();
    COUNTING.with(|counting| counting.set(false));
    COUNT.with(Cell::get)
}

#[test]
fn filling_blocks_neither_allocates_nor_frees() {
    let mut history = History::default();
    history.edit(Edit::Apply(Command::AddTrack)).unwrap();
    history
        .edit(Edit::Apply(Command::AddClip {
            track: 0,
            start: 0,
            length: 4 * PPQ,
        }))
        .unwrap();
    for pitch in [60, 64, 67] {
        history
            .edit(Edit::Apply(Command::AddNote {
                id: 0,
                start: 0,
                length: 4 * PPQ,
                pitch,
                velocity: 90,
            }))
            .unwrap();
    }
    let rate = NonZeroU32::new(48_000).unwrap();
    let (publisher, player) = handoff();
    let transport = Arc::new(Transport::default());
    let mut engine = Engine::new(player, transport.clone());
    let mut states = States::default();
    let mut out_mono = vec![0.0; 10_000];
    let mut out_stereo = vec![0.0; 10_000 * 2];
    let mut out_quad = vec![0.0; 10_000 * 4];

    // Before any score is published, both stopped and playing.
    for playing in [false, true] {
        if playing {
            transport.play();
        } else {
            transport.stop();
        }
        let made = allocations(|| {
            engine.fill(&mut out_mono[..256], 0);
            engine.fill(&mut out_mono, 1);
            engine.fill(&mut out_stereo, 2);
            engine.fill(&mut out_quad, 4);
        });
        assert_eq!(made, 0, "no score published, playing={playing}");
    }

    // Stopped with a published score.
    let score = Score::new(history.present(), rate, &Assets::new()).unwrap();
    publisher.publish(Snapshot::new(score, &mut states));
    publisher.collect();
    transport.stop();
    let made = allocations(|| {
        engine.fill(&mut out_mono[..256], 0);
        engine.fill(&mut out_mono, 1);
        engine.fill(&mut out_stereo, 2);
        engine.fill(&mut out_quad, 4);
    });
    assert_eq!(made, 0, "stopped with score");

    transport.play();
    for edit in 0..4 {
        // The last score loops a beat, which the blocks below cross, and
        // clicks on the beats.
        let score = if edit < 3 {
            Score::new(history.present(), rate, &Assets::new()).unwrap()
        } else {
            Score::new(history.present(), rate, &Assets::new())
                .unwrap()
                .looped(0..PPQ)
                .with_metronome()
        };
        publisher.publish(Snapshot::new(score, &mut states));
        publisher.collect();
        transport.seek(edit * 1000);
        // Taking a new score, rendering in parts and retiring the old score,
        // across 0, 1, 2 and 4 channels.
        let made = allocations(|| {
            engine.fill(&mut out_mono[..256], 0);
            engine.fill(&mut out_mono, 1);
            engine.fill(&mut out_mono[..256], 1);
            engine.fill(&mut out_stereo, 2);
            engine.fill(&mut out_stereo[..256], 2);
            engine.fill(&mut out_quad, 4);
            engine.fill(&mut out_quad[..256], 4);
        });
        assert_eq!(made, 0, "edit {edit}");
    }

    // A loop shorter than a fade that a note of every pitch crosses: each
    // pass releases and starts 128 voices, so the store of the device is
    // full and drops released ones.
    history
        .edit(Edit::Apply(Command::AddClip {
            track: 0,
            start: 4 * PPQ,
            length: PPQ,
        }))
        .unwrap();
    for pitch in 0..128 {
        history
            .edit(Edit::Apply(Command::AddNote {
                id: 1,
                start: 0,
                length: PPQ,
                pitch,
                velocity: 90,
            }))
            .unwrap();
    }
    let score = Score::new(history.present(), rate, &Assets::new())
        .unwrap()
        .looped(4 * PPQ..4 * PPQ + 1);
    let looped = score.looped_frames().unwrap();
    assert!(looped.end - looped.start < 240, "shorter than a fade");
    publisher.publish(Snapshot::new(score, &mut states));
    publisher.collect();
    transport.seek(looped.start);
    let made = allocations(|| {
        engine.fill(&mut out_stereo, 2);
        engine.fill(&mut out_stereo[..256], 2);
        // A seek resets the full store.
        transport.seek(looped.start);
        engine.fill(&mut out_stereo[..256], 2);
    });
    assert_eq!(made, 0, "a full store of voices");

    // Device format conversion callback path (output::fill_device).
    for channels in [0, 1, 2, 4] {
        let mut scratch = vec![0.0; buffer_len(channels)];
        let len = 10_000 * channels.max(1);
        let mut f32_out = vec![0.0f32; len];
        let mut i16_out = vec![0i16; len];
        let mut i32_out = vec![0i32; len];
        let mut u16_out = vec![0u16; len];
        let made = allocations(|| {
            fill_device(&mut f32_out, &mut scratch, channels, |s, ch| {
                engine.fill(s, ch);
            });
            fill_device(&mut i16_out, &mut scratch, channels, |s, ch| {
                engine.fill(s, ch);
            });
            fill_device(&mut i32_out, &mut scratch, channels, |s, ch| {
                engine.fill(s, ch);
            });
            fill_device(&mut u16_out, &mut scratch, channels, |s, ch| {
                engine.fill(s, ch);
            });
        });
        assert_eq!(made, 0, "fill_device channels={channels}");
    }
}

/// Edits add, change and remove tracks while 128 notes of each sound. The
/// engine checks each of these notes against the new snapshot.
#[test]
fn an_edit_during_playback_neither_allocates_nor_frees() {
    let rate = NonZeroU32::new(48_000).unwrap();
    let (publisher, player) = handoff();
    let transport = Arc::new(Transport::default());
    let mut engine = Engine::new(player, transport.clone());
    let mut states = States::default();
    let mut history = History::default();
    let mut out = vec![0.0; 2 * 1000];
    transport.play();
    // Plays a new snapshot and returns whether its last block sounds.
    let mut play = |history: &History, what: &str| {
        let score = Score::new(history.present(), rate, &Assets::new()).unwrap();
        publisher.publish(Snapshot::new(score, &mut states));
        let made = allocations(|| {
            for _ in 0..3 {
                engine.fill(&mut out[..2 * 256], 2);
            }
            engine.fill(&mut out, 2);
        });
        assert_eq!(made, 0, "{what}");
        publisher.collect();
        out.iter().any(|&sample| sample != 0.0)
    };

    let add_note = |id, start, pitch| {
        Edit::Apply(Command::AddNote {
            id,
            start,
            length: 8 * PPQ,
            pitch,
            velocity: 90,
        })
    };
    // A track with its clip and its notes.
    let edits = 2 + 128;
    for track in 0..3 {
        history.edit(Edit::Apply(Command::AddTrack)).unwrap();
        history
            .edit(Edit::Apply(Command::AddClip {
                track,
                start: 0,
                length: 16 * PPQ,
            }))
            .unwrap();
        // At 120 BPM and 48 kHz a tick is 25 frames, so the notes of each
        // track start in the first block that plays it.
        let start = transport.position().div_ceil(25);
        for pitch in 0..128 {
            history.edit(add_note(track, start, pitch)).unwrap();
        }
        assert!(play(&history, "a new track"));
    }

    // Half of the notes of the second track go, so they are released, and the
    // other half stays.
    let start = history.present().notes(1).next().unwrap().start;
    for pitch in (0..128).step_by(2) {
        let remove = Command::RemoveNote {
            id: 1,
            start,
            pitch,
        };
        history.edit(Edit::Apply(remove)).unwrap();
    }
    assert!(play(&history, "removed notes"));
    for _ in 0..64 + edits {
        history.edit(Edit::Undo).unwrap();
    }
    assert!(play(&history, "a removed track"));
    for _ in 0..edits {
        history.edit(Edit::Redo).unwrap();
    }
    assert!(play(&history, "a track that came back"));

    // The first change is past the end of every note, and the second moves
    // their ends, so all are released.
    let tempo = Command::SetTempo {
        tick: 10_000,
        us_per_quarter: 400_000,
    };
    history.edit(Edit::Apply(tempo)).unwrap();
    assert!(play(&history, "a tempo past the notes"));
    let tempo = Command::SetTempo {
        tick: 1000,
        us_per_quarter: 400_000,
    };
    history.edit(Edit::Apply(tempo)).unwrap();
    assert!(!play(&history, "another tempo"));
}

/// Edits add, change and remove frozen tracks. The engine takes and retires
/// the snapshots that share their audio, and the audio is freed only when the
/// UI thread collects the last snapshot that plays it.
#[test]
fn frozen_tracks_that_come_and_go_neither_allocate_nor_free() {
    let rate = NonZeroU32::new(48_000).unwrap();
    let (publisher, player) = handoff();
    let transport = Arc::new(Transport::default());
    let mut engine = Engine::new(player, transport.clone());
    let mut states = States::default();
    let mut cache = AudioCache::default();
    let mut history = History::default();
    let edit = |history: &mut History, edit| history.edit(edit).unwrap();
    let mut out = vec![0.0; 2 * 1000];
    let mut loaded = Vec::new();
    transport.play();
    // Plays a new snapshot and returns whether its last block sounds. The
    // snapshot that it replaces is retired and not collected.
    let mut play = |history: &History, loaded: &mut Vec<_>, what: &str| {
        let load = |asset: &AssetRef| {
            let samples = match asset.channels {
                1 => Samples::Mono(vec![[0.5]; asset.frames as usize]),
                _ => Samples::Stereo(vec![[0.5; 2]; asset.frames as usize]),
            };
            let audio = Arc::new(Audio { rate, samples });
            loaded.push(Arc::downgrade(&audio));
            Ok::<_, AudioError>(audio)
        };
        let score = Score::cached(history.present(), rate, &mut cache, load).unwrap();
        publisher.collect();
        publisher.publish(Snapshot::new(score, &mut states));
        let made = allocations(|| {
            engine.fill(&mut out[..2 * 256], 2);
            // A jump to each side of the end of the mono audio.
            transport.seek(99_000);
            for _ in 0..3 {
                engine.fill(&mut out, 2);
            }
            transport.seek(0);
            engine.fill(&mut out, 1);
            engine.fill(&mut out[..2 * 256], 2);
        });
        assert_eq!(made, 0, "{what}");
        out.iter().any(|&sample| sample != 0.0)
    };
    let freeze = |track, digit: u8, frames, channels| {
        Edit::Apply(Command::FreezeTrack {
            track,
            hash: ContentHash::from_bytes([digit; 32]),
            frames,
            rate: 48_000,
            channels,
        })
    };
    for track in 0..2 {
        edit(&mut history, Edit::Apply(Command::AddTrack));
        edit(
            &mut history,
            Edit::Apply(Command::SetPlugin {
                track,
                format: PluginFormat::Au,
                identifier: PluginIdentifier::new("synth").unwrap(),
            }),
        );
    }
    assert!(!play(&history, &mut loaded, "unfrozen tracks"));
    edit(&mut history, freeze(0, 1, 100_000, 1));
    assert!(play(&history, &mut loaded, "a mono freeze"));
    edit(&mut history, freeze(1, 2, 200_000, 2));
    assert!(play(&history, &mut loaded, "a stereo freeze"));
    for (command, sounds) in [
        (
            Command::SetTrackVolume {
                track: 0,
                volume: 20,
            },
            true,
        ),
        (
            Command::SetTrackSolo {
                track: 1,
                solo: true,
            },
            true,
        ),
        (
            Command::SetTrackMute {
                track: 1,
                muted: true,
            },
            false,
        ),
    ] {
        edit(&mut history, Edit::Apply(command));
        assert_eq!(play(&history, &mut loaded, "gains"), sounds, "{command:?}");
    }
    assert_eq!(loaded.len(), 2);

    // The tracks lose their freeze, the first by an edit and the second by
    // undo.
    edit(
        &mut history,
        Edit::Apply(Command::RemovePlugin { track: 0 }),
    );
    play(&history, &mut loaded, "a removed plugin");
    assert!(loaded[0].upgrade().is_some(), "the retired snapshot has it");
    for _ in 0..5 {
        edit(&mut history, Edit::Undo);
    }
    assert!(play(&history, &mut loaded, "an undone freeze"));
    assert!(loaded[1].upgrade().is_some(), "the retired snapshot has it");
    publisher.collect();
    assert!(loaded[1].upgrade().is_none());
}

/// The engine plays live plugins that load, play, loop, seek, pass to a new
/// snapshot, stop, change their latency, are muted, are late, cannot take a
/// block that has too many events, and end. Taking a snapshot, filling a
/// block and stopping do not allocate or free, also on the first block
/// after a new snapshot.
#[test]
fn live_plugins_neither_allocate_nor_free() {
    let rate = NonZeroU32::new(48_000).unwrap();
    let block = 512;
    let identifier = PluginIdentifier::new("synth").unwrap();
    let mut history = History::default();
    for track in 0..3 {
        apply(&mut history, Command::AddTrack);
        apply(
            &mut history,
            Command::AddClip {
                track,
                start: 0,
                length: 8 * PPQ,
            },
        );
    }
    for track in 1..3 {
        apply(
            &mut history,
            Command::SetPlugin {
                track,
                format: PluginFormat::Clap,
                identifier,
            },
        );
    }
    // At 48 kHz a tick is 25 frames. Track 1 has four notes of each key in the
    // first block that it sends, and two tempo changes there make one event
    // more than the list can hold.
    for pitch in 0..128 {
        for note in 0..4 {
            let start = 2 * note;
            apply(&mut history, add_note(1, start, pitch, 1));
        }
        apply(&mut history, add_note(0, 0, pitch, 4 * PPQ));
        apply(&mut history, add_note(2, 0, pitch, 4 * PPQ));
    }
    for (tick, us_per_quarter) in [(5, 400_000), (7, 300_000)] {
        let tempo = Command::SetTempo {
            tick,
            us_per_quarter,
        };
        apply(&mut history, tempo);
    }

    let (publisher, player) = handoff();
    let transport = Arc::new(Transport::default());
    let mut engine = Engine::new(player, transport.clone());
    let mut states = States::default();
    let mut ends = LiveEnds::default();
    let modes: [Arc<AtomicUsize>; 2] = Default::default();
    let reports: [Arc<LiveReport>; 2] = Default::default();
    for (track, latency) in [(1, 0), (2, 700)] {
        let latency_of_plugin = Arc::new(AtomicUsize::new(latency));
        let mode = modes[track - 1].clone();
        let link = Fake::new(rate.get(), block, latency_of_plugin, None).with_mode(mode);
        let report = reports[track - 1].clone();
        let state = LiveState::new(Box::new(link), Format { rate, block }, report);
        ends.put(track, 1, latency as u32, state);
    }
    let mut out = vec![0.0; 2 * 3000];
    let mut publish = |project: &Project, ends: &mut LiveEnds, looped| {
        let mut score = Score::new(project, rate, &Assets::new()).unwrap();
        if let Some(looped) = looped {
            score = score.looped(looped);
        }
        publisher.publish(Snapshot::with_live(score, &mut states, ends));
        publisher.collect();
    };
    let mut fill = |engine: &mut Engine, what: &str| {
        let made = allocations(|| {
            for length in [100, 2048, 1, 3000] {
                engine.fill(&mut out[..2 * length], 2);
            }
        });
        assert_eq!(made, 0, "{what}");
    };

    publish(history.present(), &mut ends, None);
    fill(&mut engine, "stopped");
    transport.play();
    fill(&mut engine, "the first blocks and the hold");
    fill(&mut engine, "too many events, then playing");
    publish(history.present(), &mut ends, Some(PPQ..PPQ + 40));
    fill(&mut engine, "a loop of a few blocks");
    transport.seek(10);
    fill(&mut engine, "a seek into the loop");
    apply(
        &mut history,
        Command::RemoveNote {
            id: 2,
            start: 0,
            pitch: 60,
        },
    );
    publish(history.present(), &mut ends, Some(PPQ..PPQ + 1));
    fill(&mut engine, "an edit and a loop of a tick");
    ends.set_latency(2, 1, 701);
    let mute = Command::SetTrackMute {
        track: 1,
        muted: true,
    };
    apply(&mut history, mute);
    publish(history.present(), &mut ends, None);
    fill(&mut engine, "a new latency and a muted plugin");
    modes[1].store(fake::SILENT, Ordering::Relaxed);
    fill(&mut engine, "a late plugin");
    modes[1].store(fake::ENDED, Ordering::Relaxed);
    fill(&mut engine, "a host that ended");
    transport.stop();
    fill(&mut engine, "stopped again");
    let counts = reports
        .each_ref()
        .map(|report| (report.unsent(), report.late() > 0, report.has_ended()));
    // A host that does not answer fills the ring, so its blocks are not sent.
    assert_eq!(counts, [(1, false, false), (6, true, true)]);
}

fn apply(history: &mut History, command: Command) {
    let applied = history.edit(Edit::Apply(command));
    applied.expect("the model takes the command");
}

fn add_note(clip: u64, start: u64, pitch: u64, length: u64) -> Command {
    Command::AddNote {
        id: clip,
        start,
        length,
        pitch,
        velocity: 90,
    }
}
