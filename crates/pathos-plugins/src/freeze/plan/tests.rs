use pathos_core::{Command, Document};
use pathos_plugin_ipc::block::are_valid;
use proptest::prelude::*;
use proptest::sample::select;

use super::*;
use crate::freeze::Played;
use crate::freeze::traces::{TRACKS, apply, command, edits, mixer, song};

/// Ten minutes.
const LONGEST: u64 = 600 * 48_000;

fn plan(project: &Project, track: u64) -> Plan {
    Plan::new(project, track, LONGEST).unwrap()
}

/// A track with a plugin and a clip of `length` ticks.
fn track(length: u64) -> Document {
    let mut document = Document::default();
    let clip = format!("add-clip 0 0 {length}");
    edits(&mut document, &["add-track", "set-plugin 0 clap a", &clip]);
    document
}

/// The blocks up to `end`, each with at most `most` frames.
fn blocks(plan: &Plan, end: u64, most: usize) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut start = 0;
    while start < end {
        let block = plan.block(start, end, most);
        assert_eq!(block.frames.start, start);
        assert!(block.frames.end > start, "an empty block at {start}");
        start = block.frames.end;
        blocks.push(block);
    }
    blocks
}

/// The frame, whether it is a note-on, the key and the velocity of each event.
fn heard(blocks: &[Block]) -> Vec<(u64, bool, u8, f64)> {
    let mut sounding = std::collections::BTreeMap::new();
    let mut used = std::collections::BTreeSet::new();
    let events = blocks.iter().flat_map(|block| {
        let start = block.frames.start;
        let events = block.events.iter();
        events.map(move |event| (start + u64::from(event.frame), event.kind))
    });
    let mut heard = Vec::new();
    for (frame, kind) in events {
        heard.push(match kind {
            EventKind::NoteOn {
                note,
                key,
                velocity,
            } => {
                assert!(used.insert(note), "a second note {note}");
                assert_eq!(sounding.insert(key, note), None, "the key sounds");
                (frame, true, key, velocity)
            }
            EventKind::NoteOff { note, key } => {
                assert_eq!(sounding.remove(&key), Some(note), "another note");
                (frame, false, key, 0.0)
            }
            EventKind::Parameter { .. } => panic!("a parameter"),
            EventKind::Song(_) => panic!("a song inside a block"),
        });
    }
    heard
}

/// What [`heard`] gives for the notes of a track, from their ticks.
fn expected(project: &Project, track: u64) -> Vec<(u64, bool, u8, f64)> {
    let map = project.tempo_map();
    let frame = |tick| u64::try_from(map.sample_of(48_000, tick)).unwrap();
    let mut events = Vec::new();
    for clip in project.clips().iter().filter(|clip| clip.track == track) {
        for note in project.notes(clip.id) {
            let on = frame(clip.start + note.start);
            let off = frame(clip.start + note.start + note.length);
            if on != off {
                events.push((on, true, note.pitch, f64::from(note.velocity) / 127.0));
                events.push((off, false, note.pitch, 0.0));
            }
        }
    }
    events.sort_by_key(|&(frame, on, key, _)| (frame, on, key));
    events
}

/// The song at `frame`, computed with floats.
fn expected_transport(project: &Project, frame: u64) -> Transport {
    let map = project.tempo_map();
    let mut seconds = 0.0;
    let mut last = project.tempo()[0];
    let mut before = last;
    let mut start = 0.0;
    for change in project.tempo() {
        let ticks = (change.tick - before.tick) as f64;
        seconds += ticks / 960.0 * before.us_per_quarter as f64 / 1e6;
        before = *change;
        if map.sample_of(48_000, change.tick) <= u128::from(frame) {
            (last, start) = (*change, seconds);
        }
    }
    let now = frame as f64 / 48_000.0;
    let quarter = last.us_per_quarter as f64 / 1e6;
    Transport {
        beats: last.tick as f64 / 960.0 + (now - start).max(0.0) / quarter,
        seconds: now,
        tempo: 60.0 / quarter,
        playing: true,
    }
}

fn is_close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(1.0)
}

proptest! {
    /// The blocks cover every frame and have every event at its frame, and
    /// the mixer does not change them.
    #[test]
    fn blocks_have_every_frame_and_event_and_the_right_song(
        commands in prop::collection::vec(command(), 0..30),
        mixer in prop::collection::vec(mixer(), 0..8),
        most in select(vec![64, 100, 512, 8192]),
        track in 0..TRACKS,
        end in 1..150_000u64,
    ) {
        let project = apply(song().history().present(), &commands);
        let plan = plan(&project, track);
        prop_assert_eq!(&plan, &super::tests::plan(&apply(&project, &mixer), track));

        let blocks = blocks(&plan, end, most);
        prop_assert_eq!(blocks.last().unwrap().frames.end, end);
        let mut events = expected(&project, track);
        let last_off = events.last().map_or(0, |&(frame, ..)| frame);
        prop_assert_eq!(plan.last_off(), last_off);
        events.retain(|&(frame, ..)| frame < end);
        prop_assert_eq!(heard(&blocks), events);

        let map = project.tempo_map();
        let changes: Vec<_> = project.tempo().iter()
            .map(|change| map.sample_of(48_000, change.tick))
            .collect();
        let mut beats = 0.0;
        for block in &blocks {
            let frames = block.frames.end - block.frames.start;
            prop_assert!(frames <= most as u64);
            prop_assert!(block.events.len() <= 1024);
            prop_assert!(are_valid(&block.events, frames as u32));
            let inside = u128::from(block.frames.start) + 1..u128::from(block.frames.end);
            prop_assert!(!changes.iter().any(|frame| inside.contains(frame)), "{:?}", block);

            let song = block.transport;
            let expected = expected_transport(&project, block.frames.start);
            prop_assert!(song.is_valid());
            prop_assert!(is_close(song.beats, expected.beats), "{:?} {:?}", song, expected);
            prop_assert!(is_close(song.tempo, expected.tempo), "{:?} {:?}", song, expected);
            prop_assert_eq!(song.seconds, expected.seconds);
            prop_assert!(song.beats >= beats, "the song goes back at {:?}", block.frames);
            beats = song.beats;
        }
    }

    /// The stale check knows every input of the plan.
    #[test]
    fn tracks_that_play_the_same_have_the_same_plan(
        commands in prop::collection::vec(command(), 0..12),
        more in prop::collection::vec(command(), 1..4),
    ) {
        let before = apply(song().history().present(), &commands);
        let after = apply(&before, &more);
        for track in 0..TRACKS {
            let played = Played::of(&before, track);
            if played.is_some() && played == Played::of(&after, track) {
                prop_assert_eq!(plan(&before, track), plan(&after, track));
            }
        }
    }
}

#[test]
fn a_note_stops_before_it_starts_again_at_the_same_frame() {
    let mut document = track(960);
    // A tick is 26.04 frames, so tick 1 is at frame 26 and tick 3 at 78.
    let notes = [
        "add-note 0 0 1 60 127",
        "add-note 0 1 2 60 1",
        "set-tempo 0 520833",
    ];
    edits(&mut document, &notes);
    let blocks = blocks(&plan(document.history().present(), 0), 100, 100);
    let quietest = 1.0 / 127.0;
    let events = [
        (0, true, 60, 1.0),
        (26, false, 60, 0.0),
        (26, true, 60, quietest),
        (78, false, 60, 0.0),
    ];
    assert_eq!(heard(&blocks), events);
}

/// The most events of a track at a frame: every key stops and starts again.
/// A block ends before the frame whose events do not all fit.
#[test]
fn a_block_has_at_most_1024_events_and_none_is_lost() {
    let mut document = track(960);
    // One tick is one frame.
    edits(&mut document, &["set-tempo 0 20000"]);
    for tick in 0..9 {
        for key in 0..128 {
            let note = format!("add-note 0 {tick} 1 {key} 100");
            edits(&mut document, &[&note]);
        }
    }
    let project = document.history().present();
    let blocks = blocks(&plan(project, 0), 512, 512);
    let counts: Vec<_> = blocks
        .iter()
        .map(|block| (block.frames.clone(), block.events.len()))
        .collect();
    assert_eq!(
        counts,
        [(0..4, 128 + 3 * 256), (4..8, 1024), (8..512, 256 + 128)]
    );
    assert_eq!(heard(&blocks), expected(project, 0));
}

/// Two changes round to one frame, and the later one counts. The exact time
/// of the third is after its frame, where the song is just at the change.
#[test]
fn the_song_never_goes_back_at_changes_of_the_tempo() {
    let mut document = track(960);
    let changes = [
        "set-tempo 0 1000000",
        "set-tempo 1 1",
        "set-tempo 2 500000",
        "set-tempo 3 600000",
    ];
    edits(&mut document, &changes);
    let blocks = blocks(&plan(document.history().present(), 0), 300, 100);
    let songs: Vec<_> = blocks
        .iter()
        .map(|block| (block.frames.clone(), block.transport.tempo))
        .collect();
    assert_eq!(
        songs,
        [
            (0..50, 60.0),
            (50..75, 120.0),
            (75..175, 100.0),
            (175..275, 100.0),
            (275..300, 100.0)
        ]
    );
    let beats: Vec<_> = blocks.iter().map(|block| block.transport.beats).collect();
    assert_eq!(beats[0], 0.0);
    // Tick 2 is at 50.00005 frames and tick 3 at 75.00005.
    assert_eq!((beats[1], beats[2]), (2.0 / 960.0, 3.0 / 960.0));
    assert!(beats.is_sorted(), "{beats:?}");
}

#[test]
fn the_last_note_can_end_at_the_limit_but_not_after_it() {
    let mut document = track(4800);
    edits(
        &mut document,
        &["set-tempo 0 20000", "add-note 0 0 4800 60 100"],
    );
    let project = document.history().present();
    assert_eq!(Plan::new(project, 0, 4800).unwrap().last_off(), 4800);
    assert_eq!(Plan::new(project, 0, 4799), Err(PlanError::TooLong));

    // A note of another track, and one without a frame, do not count.
    let lines = ["add-track", "add-clip 1 9600 1", "add-note 1 0 1 60 100"];
    edits(&mut document, &lines);
    let plan = Plan::new(document.history().present(), 0, 4800).unwrap();
    assert_eq!(plan.last_off(), 4800);
    let far = [
        "set-tempo 9000000000 1",
        "add-clip 0 9000000000 1",
        "add-note 2 0 1 60 100",
    ];
    edits(&mut document, &far);
    let plan = Plan::new(document.history().present(), 0, 4800).unwrap();
    assert_eq!(plan.last_off(), 4800);
}

#[test]
fn a_track_that_is_not_there_has_no_plan() {
    let document = track(960);
    let plan = Plan::new(document.history().present(), 1, 100);
    assert_eq!(plan, Err(PlanError::Edit(EditError::UnknownTrack)));
}

#[test]
fn a_note_has_one_of_the_identifiers_of_clap() {
    assert_eq!(note_identifier(0), Some(0));
    assert_eq!(note_identifier(7), Some(7));
    let last = i32::MAX as usize;
    assert_eq!(note_identifier(last), Some(i32::MAX as u32));
    assert_eq!(note_identifier(last + 1), None);
}

/// Renders until the end, where frame `n` is loud if `is_loud(n)`.
fn run(mut end: End, block: u64, is_loud: impl Fn(u64) -> bool) -> (u64, u64, FreezeEnd) {
    let mut done = 0;
    while done < end.frames() {
        let next = end.frames().min(done + block);
        let sound: Vec<Frame> = (done..next)
            .map(|frame| {
                if is_loud(frame) {
                    [0.0, -0.5]
                } else {
                    [0.0; 2]
                }
            })
            .collect();
        end.hear(done, &sound);
        done = next;
    }
    let (kept, how) = end.result();
    (done, kept, how)
}

proptest! {
    /// Frame by frame: stop when both the last note-off and the last loud
    /// frame are `quiet` frames old, or at a limit. The blocks do not matter.
    #[test]
    fn a_freeze_ends_after_the_first_quiet_time_or_at_a_limit(
        (last_off, longest) in (0..40u64).prop_flat_map(|off| (Just(off), off..80)),
        quiet in 1..12u64,
        tail in 0..30u64,
        loud in prop::collection::btree_set(0..80u64, 0..12),
        block in 1..20u64,
    ) {
        let most = longest.min(last_off + tail);
        let is_loud = |frame| loud.contains(&frame);
        let mut since = 0;
        let mut kept = 0;
        let mut now = 0;
        let expected = loop {
            if now >= last_off && since >= quiet {
                break (now, kept.max(1), FreezeEnd::Quiet);
            }
            if now == most {
                break (now, most, FreezeEnd::Cut);
            }
            since = if is_loud(now) || now < last_off { 0 } else { since + 1 };
            if is_loud(now) {
                kept = now + 1;
            }
            now += 1;
        };
        let end = End::new(last_off, quiet, tail, longest);
        prop_assert_eq!(end.most(), most);
        prop_assert_eq!(run(end, block, is_loud), expected);
    }
}

/// Seconds at 48 kHz, as a freeze has them.
fn usual(last_off: u64) -> End {
    End::new(last_off, 240_000, 1_440_000, 28_800_000)
}

#[test]
fn the_usual_limits_end_a_freeze() {
    let silent = |_| false;
    assert_eq!(run(usual(0), 512, silent), (240_000, 1, FreezeEnd::Quiet));
    let always = run(usual(100), 512, |_| true);
    assert_eq!(always, (1_440_100, 1_440_100, FreezeEnd::Cut));
    // There is no time left to find out that it is quiet.
    let last = run(usual(28_800_000), 48_000, silent);
    assert_eq!(last, (28_800_000, 28_800_000, FreezeEnd::Cut));

    // A sound that comes back one frame too late is not heard, which is the
    // price of not waiting for it.
    let back = |at| move |frame| frame == 100 || frame == at;
    let heard = run(usual(0), 512, back(240_100));
    assert_eq!(heard, (480_101, 240_101, FreezeEnd::Quiet));
    let missed = run(usual(0), 512, back(240_101));
    assert_eq!(missed, (240_101, 101, FreezeEnd::Quiet));
}

#[test]
fn a_frame_is_loud_if_either_side_is_above_the_level() {
    let level = 2f32.powi(-20);
    let above = level.next_up();
    for (sound, loud_end) in [
        ([[level, -level]; 3], 1),
        ([[0.0; 2], [above, 0.0], [0.0; 2]], 12),
        ([[0.0; 2], [0.0, -above], [0.0; 2]], 12),
    ] {
        let mut end = End::new(0, 5, 100, 100);
        end.hear(10, &sound);
        assert_eq!(end.result(), (loud_end, FreezeEnd::Quiet), "{sound:?}");
        assert_eq!(end.frames(), if loud_end == 1 { 5 } else { 17 });
    }
}

/// A command that only changes the mixer changes nothing here.
#[test]
fn a_muted_track_next_to_one_with_a_solo_has_its_notes() {
    let mut document = song();
    let expected = expected(document.history().present(), 1);
    assert!(!expected.is_empty());
    edits(&mut document, &["mute-track 1", "solo-track 2"]);
    let project = document.history().present();
    assert!(
        project
            .schedule(48_000)
            .iter()
            .all(|event| !matches!(event, pathos_core::Event::On { track: 1, .. }))
    );
    let blocks = blocks(&plan(project, 1), 200_000, 512);
    assert_eq!(heard(&blocks), expected);
    let muted = Command::SetTrackMute {
        track: 1,
        muted: false,
    };
    assert_eq!(plan(&apply(project, &[muted]), 1), plan(project, 1));
}
