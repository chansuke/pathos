//! The path of the song through a loop, against a model that takes one
//! frame at a time (ADR 22, ADR 41).

#![cfg(not(loom))]

use std::ops::Range;

use pathos_playback::path::{advance, same_path};
use proptest::prelude::*;

/// The frame after `position`, as the engine plays it.
fn step(position: u64, looped: Option<&Range<u64>>) -> u64 {
    match looped {
        Some(looped) if !looped.is_empty() && position < looped.end => {
            if position + 1 == looped.end {
                looped.start
            } else {
                position + 1
            }
        }
        _ => position.saturating_add(1),
    }
}

/// The frame `frames` frames after `position`, one frame at a time.
fn slow(position: u64, looped: Option<&Range<u64>>, frames: u64) -> u64 {
    (0..frames).fold(position, |position, _| step(position, looped))
}

/// Small numbers, or numbers just below `u64::MAX`.
fn near(base: u64) -> impl Strategy<Value = (u64, Option<Range<u64>>)> {
    let looped = prop_oneof![
        Just(None),
        (0..24u64, 0..24u64).prop_map(move |(start, end)| Some(base + start..base + end)),
    ];
    (0..24u64, looped).prop_map(move |(position, looped)| (base + position, looped))
}

fn anywhere() -> impl Strategy<Value = (u64, Option<Range<u64>>)> {
    prop_oneof![Just(0), Just(u64::MAX - 24)].prop_flat_map(near)
}

proptest! {
    /// Each frame of the path is the one that playback reaches frame by
    /// frame, also for a loop of one frame, a position after the loop, an
    /// empty loop and frames at the end of the numbers.
    #[test]
    fn the_song_advances_as_one_frame_at_a_time(
        (position, looped) in anywhere(),
        frames in 0..80u64,
    ) {
        let looped = looped.as_ref();
        prop_assert_eq!(advance(position, looped, frames), slow(position, looped, frames));
    }

    /// Two steps make one of their sum, however far they go.
    #[test]
    fn steps_add_up(
        (position, looped) in anywhere(),
        first in any::<u64>(),
        second in any::<u64>(),
    ) {
        let looped = looped.as_ref();
        let second = second.min(u64::MAX - first);
        let after = advance(advance(position, looped, first), looped, second);
        prop_assert_eq!(after, advance(position, looped, first + second));
    }
}

/// Every loop in `base..base + 7`, and none.
fn loops(base: u64) -> Vec<Option<Range<u64>>> {
    let mut loops = vec![None, Some(base + 3..base + 3)];
    for start in 0..7 {
        loops.extend((start + 1..7).map(|end| Some(base + start..base + end)));
    }
    loops
}

/// `same_path` says that two paths are the same exactly when they reach the
/// same frames, for every pair of loops, position and window. Some differ
/// only after the window, or not at all.
#[test]
fn the_same_path_has_the_same_frames() {
    for base in [0, u64::MAX - 9] {
        let loops = loops(base);
        let mut different_loops = 0;
        for old in &loops {
            for new in &loops {
                for position in base..base + 9 {
                    for frames in 0..9 {
                        let (old, new) = (old.as_ref(), new.as_ref());
                        let same = (0..=frames).all(|frames| {
                            advance(position, old, frames) == advance(position, new, frames)
                        });
                        let said = same_path(old, new, position, frames);
                        assert_eq!(said, same, "{old:?} {new:?} {position} {frames}");
                        different_loops += usize::from(said && old != new);
                    }
                }
            }
        }
        assert!(different_loops > 1000, "{different_loops}");
    }
}
