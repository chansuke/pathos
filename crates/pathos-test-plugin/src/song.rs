//! What a plugin hears about the song from the host.

use clack_plugin::events::event_types::TransportEvent;

/// The number of words that [`words`] gives.
pub const WORDS: usize = 15;

/// Every field of the transport, as the host gave it, in this order: 1 if
/// there is one, the time, the flags, the beats, the seconds, the tempo and
/// its change in each frame, the start and the end of the loop in beats and
/// then in seconds, the start of the bar, its number, and the time signature.
/// All are 0 if there is none.
pub fn words(transport: Option<&TransportEvent>) -> [u64; WORDS] {
    let Some(song) = transport else {
        return [0; WORDS];
    };
    let position = |fixed: clack_plugin::utils::BeatTime| fixed.to_bits() as u64;
    [
        1,
        song.header.time().into(),
        song.flags.bits().into(),
        position(song.song_pos_beats),
        position(song.song_pos_seconds),
        song.tempo.to_bits(),
        song.tempo_inc.to_bits(),
        position(song.loop_start_beats),
        position(song.loop_end_beats),
        position(song.loop_start_seconds),
        position(song.loop_end_seconds),
        position(song.bar_start),
        i64::from(song.bar_number) as u64,
        song.time_signature_numerator.into(),
        song.time_signature_denominator.into(),
    ]
}

/// The samples that stand for the bytes of the words. Each is exact.
pub(crate) fn samples(words: [u64; WORDS]) -> impl Iterator<Item = f32> {
    words.into_iter().flat_map(u64::to_le_bytes).map(f32::from)
}

/// The words that the samples stand for.
pub fn heard(mut samples: impl Iterator<Item = f32>) -> [u64; WORDS] {
    let mut byte = || samples.next().map_or(0, |sample| sample as u8);
    std::array::from_fn(|_| u64::from_le_bytes(std::array::from_fn(|_| byte())))
}
