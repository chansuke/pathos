//! The path of the song through a loop (ADR 22, ADR 41). The hearing head
//! and the head that sends the notes of a live plugin early both follow it.

use std::ops::Range;

/// The frame of the song `frames` frames after `position`. At the end of
/// `looped` the song goes on from its start, as playback does, but only if
/// it gets there: from the end of the loop on, it runs on. An empty loop
/// does not loop.
pub fn advance(position: u64, looped: Option<&Range<u64>>, frames: u64) -> u64 {
    match looped {
        Some(looped) if !looped.is_empty() && position < looped.end => {
            let ahead = u128::from(position) + u128::from(frames);
            // Before the end, so it fits. Past it, the rest of the length
            // fits too.
            match ahead.checked_sub(u128::from(looped.end)) {
                None => ahead as u64,
                Some(past_end) => {
                    let length = u128::from(looped.end - looped.start);
                    looped.start + (past_end % length) as u64
                }
            }
        }
        _ => position.saturating_add(frames),
    }
}

/// Whether the song takes the same frames through `old` as through `new` in
/// the `frames` frames after `position`, so that blocks sent early through
/// `old` stay right through `new`. Unless the loops are equal, that is when
/// neither of them jumps in that time.
pub fn same_path(
    old: Option<&Range<u64>>,
    new: Option<&Range<u64>>,
    position: u64,
    frames: u64,
) -> bool {
    old == new || !(jumps(old, position, frames) || jumps(new, position, frames))
}

/// Whether the song goes back to the start of `looped` in the `frames`
/// frames after `position`.
fn jumps(looped: Option<&Range<u64>>, position: u64, frames: u64) -> bool {
    looped.is_some_and(|looped| {
        let ahead = u128::from(position) + u128::from(frames);
        !looped.is_empty() && position < looped.end && ahead >= u128::from(looped.end)
    })
}
