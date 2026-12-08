//! The assets that the scenarios freeze tracks to. They are made here, always
//! the same, so that no audio is kept in the repository. The scenarios name
//! their ids.

use std::num::NonZeroU32;

use pathos_assets::{Asset, Channels};

/// Noise at half of full scale, in mono and stereo at each rate of the
/// comparison. It starts and ends at full level, which a fade would change,
/// and no two samples in a row are alike, which a shift would show. It does
/// not last a whole number of seconds.
pub fn assets() -> Vec<Asset> {
    let mut assets = Vec::new();
    for rate in crate::RATES {
        let rate = NonZeroU32::new(rate).expect("a rate is not 0");
        for (channels, frames) in [(Channels::Mono, 60_001), (Channels::Stereo, 75_007)] {
            let count = frames * usize::from(channels.count());
            let mut value = 0x2545_f491u32;
            let next = || {
                // A xorshift generator.
                value ^= value << 13;
                value ^= value >> 17;
                value ^= value << 5;
                (value >> 8) as f32 / 16_777_216.0 - 0.5
            };
            let samples = std::iter::repeat_with(next).take(count).collect();
            assets.push(Asset::new(rate, channels, samples).expect("the noise is an asset"));
        }
    }
    assets
}
