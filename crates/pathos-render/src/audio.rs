//! The stored audio that a render plays (ADR 40).

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::{Arc, Weak};

use pathos_core::{AssetRef, ContentHash};
use pathos_dsp::{Frame, ResampleError, resample};

/// The samples of a piece of audio. Mono plays on both channels.
#[derive(Clone, Debug, PartialEq)]
pub enum Samples {
    Mono(Vec<[f32; 1]>),
    Stereo(Vec<Frame>),
}

/// A piece of audio. Every sample must be finite.
#[derive(Clone, Debug, PartialEq)]
pub struct Audio {
    pub rate: NonZeroU32,
    pub samples: Samples,
}

/// The assets of a render by their hashes, each at its own rate. The audio
/// is shared, so a clone does not copy it.
pub type Assets = BTreeMap<ContentHash, Arc<Audio>>;

/// The audio of `asset` in `assets`.
pub fn find(assets: &Assets, asset: &AssetRef) -> Result<Arc<Audio>, AudioError> {
    assets.get(&asset.hash).cloned().ok_or(AudioError {
        hash: asset.hash,
        problem: AudioProblem::Missing,
    })
}

/// The audio of `asset` at `rate`, as a score plays it. A minute takes about
/// half a second, and audio that has the rate already is not copied. So a
/// thread that may wait can convert audio before a score needs it.
pub fn at_rate(
    asset: &AssetRef,
    audio: Arc<Audio>,
    rate: NonZeroU32,
) -> Result<Arc<Audio>, AudioError> {
    if audio.rate == rate {
        return Ok(audio);
    }
    let converted = audio.at(rate).map_err(|error| AudioError {
        hash: asset.hash,
        problem: AudioProblem::Conversion {
            from: audio.rate,
            to: rate,
            error,
        },
    })?;
    Ok(Arc::new(converted))
}

impl Audio {
    fn at(&self, rate: NonZeroU32) -> Result<Self, ResampleError> {
        let samples = match &self.samples {
            Samples::Mono(frames) => Samples::Mono(resample(frames, self.rate, rate)?),
            Samples::Stereo(frames) => Samples::Stereo(resample(frames, self.rate, rate)?),
        };
        Ok(Self { rate, samples })
    }

    /// Adds the frames from `start` on to `out` at `levels`, and nothing
    /// after the last one.
    pub(crate) fn add(&self, levels: Frame, start: u64, out: &mut [Frame]) {
        // A frame that does not fit is after the end.
        let start = usize::try_from(start).unwrap_or(usize::MAX);
        match &self.samples {
            Samples::Mono(frames) => {
                let frames = frames.get(start..).unwrap_or_default();
                add(levels, frames.iter().map(|&[sample]| [sample; 2]), out);
            }
            Samples::Stereo(frames) => {
                let frames = frames.get(start..).unwrap_or_default();
                add(levels, frames.iter().copied(), out);
            }
        }
    }
}

fn add(levels: Frame, frames: impl Iterator<Item = Frame>, out: &mut [Frame]) {
    for (out, frame) in out.iter_mut().zip(frames) {
        out[0] += levels[0] * frame[0];
        out[1] += levels[1] * frame[1];
    }
}

/// The audio that the living scores play, each piece at the rate of its
/// score, for the thread that builds them. Converting a minute of audio takes
/// about half a second, so a score takes the audio of another one that has
/// it. The cache keeps none alive: a piece is freed with the last score that
/// plays it.
#[derive(Debug, Default)]
pub struct AudioCache {
    audio: BTreeMap<(ContentHash, NonZeroU32), Weak<Audio>>,
}

impl AudioCache {
    /// Forgets the audio that no score plays any longer.
    pub(crate) fn clean(&mut self) {
        self.audio.retain(|_, audio| audio.strong_count() > 0);
    }

    /// The audio of `asset` at `rate`. Unless a score has it, it is what
    /// `load` gives, converted when its rate is another.
    pub(crate) fn get<E: From<AudioError>>(
        &mut self,
        asset: &AssetRef,
        rate: NonZeroU32,
        load: impl FnOnce(&AssetRef) -> Result<Arc<Audio>, E>,
    ) -> Result<Arc<Audio>, E> {
        let key = (asset.hash, rate);
        if let Some(audio) = self.audio.get(&key).and_then(Weak::upgrade) {
            return Ok(audio);
        }
        let audio = at_rate(asset, load(asset)?, rate)?;
        self.audio.insert(key, Arc::downgrade(&audio));
        Ok(audio)
    }
}

/// An asset that a render cannot play, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioError {
    pub hash: ContentHash,
    pub problem: AudioProblem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioProblem {
    /// The render was not given the asset.
    Missing,
    /// The asset cannot be converted to the rate of the render.
    Conversion {
        from: NonZeroU32,
        to: NonZeroU32,
        error: ResampleError,
    },
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "asset {}: {}", self.hash, self.problem)
    }
}

impl std::error::Error for AudioError {}

impl fmt::Display for AudioProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("the render does not have it"),
            Self::Conversion { from, to, error } => write!(
                f,
                "it cannot be converted from {from} Hz to {to} Hz: {error}"
            ),
        }
    }
}

impl std::error::Error for AudioProblem {}

#[cfg(test)]
mod tests {
    use pathos_core::{Edit, Reference};

    use super::*;

    const LOW: NonZeroU32 = NonZeroU32::new(24_000).unwrap();
    const HIGH: NonZeroU32 = NonZeroU32::new(48_000).unwrap();

    fn asset(digit: char) -> AssetRef {
        let hash = digit.to_string().repeat(64);
        let edit: Edit = format!("freeze-track 0 {hash} 2 24000 1").parse().unwrap();
        match edit.reference() {
            Some(Reference::Asset(asset)) => asset,
            other => panic!("{other:?}"),
        }
    }

    fn audio(sample: f32) -> Arc<Audio> {
        Arc::new(Audio {
            rate: LOW,
            samples: Samples::Mono(vec![[sample]; 2]),
        })
    }

    /// The audio of an asset at a rate is loaded once while it is in use,
    /// and one at the same rate is not copied.
    #[test]
    fn audio_in_use_is_loaded_and_converted_once() {
        let mut cache = AudioCache::default();
        let mut loads = 0;
        let mut get = |asset: &AssetRef, rate| {
            cache.get(asset, rate, |_| {
                loads += 1;
                Ok::<_, AudioError>(audio(0.5))
            })
        };
        let low = get(&asset('a'), LOW).unwrap();
        assert_eq!(low, audio(0.5));
        assert!(Arc::ptr_eq(&low, &get(&asset('a'), LOW).unwrap()));
        let high = get(&asset('a'), HIGH).unwrap();
        assert_eq!(*high, audio(0.5).at(HIGH).unwrap());
        assert!(Arc::ptr_eq(&high, &get(&asset('a'), HIGH).unwrap()));
        let other = get(&asset('b'), LOW).unwrap();
        assert!(!Arc::ptr_eq(&low, &other));
        assert_eq!(loads, 3);
    }

    /// A score takes audio that was converted for its rate as it is.
    #[test]
    fn audio_that_was_converted_before_is_what_a_score_plays() {
        let mut cache = AudioCache::default();
        let asset = asset('a');
        let before = audio(0.5);
        let same = at_rate(&asset, before.clone(), LOW).unwrap();
        assert!(Arc::ptr_eq(&same, &before));
        let converted = at_rate(&asset, before.clone(), HIGH).unwrap();
        let load = |audio: &Arc<Audio>| Ok::<_, AudioError>(audio.clone());
        let played = cache.get(&asset, HIGH, |_| load(&converted)).unwrap();
        assert!(Arc::ptr_eq(&played, &converted));
        let played = AudioCache::default().get(&asset, HIGH, |_| load(&before));
        assert_eq!(played.unwrap(), converted);
    }

    /// The cache frees what nothing else uses, forgets it when it is
    /// cleaned, and loads it again.
    #[test]
    fn audio_that_is_not_in_use_is_freed_and_forgotten() {
        let mut cache = AudioCache::default();
        let load = |_: &AssetRef| Ok::<_, AudioError>(audio(0.5));
        let kept = cache.get(&asset('a'), HIGH, load).unwrap();
        let dropped = cache.get(&asset('b'), HIGH, load).unwrap();
        let weak = Arc::downgrade(&dropped);
        cache.clean();
        assert_eq!(cache.audio.len(), 2);
        drop(dropped);
        assert!(weak.upgrade().is_none());
        cache.clean();
        assert_eq!(
            cache.audio.keys().collect::<Vec<_>>(),
            [&(asset('a').hash, HIGH)]
        );
        let again = cache.get(&asset('b'), HIGH, load).unwrap();
        assert_eq!(again, kept);
        assert_eq!(cache.audio.len(), 2);
    }

    #[test]
    fn an_error_names_the_asset_and_the_problem_and_is_not_kept() {
        let mut cache = AudioCache::default();
        let asset = asset('a');
        let missing = find(&Assets::new(), &asset).unwrap_err();
        assert_eq!(
            missing.to_string(),
            format!("asset {}: the render does not have it", asset.hash)
        );
        assert_eq!(cache.get(&asset, LOW, |_| Err(missing)), Err(missing));
        let far = NonZeroU32::new(33 * 24_000).unwrap();
        let error = cache
            .get(&asset, far, |_| Ok::<_, AudioError>(audio(0.5)))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "asset {}: it cannot be converted from 24000 Hz to 792000 Hz: one sample rate is \
                 more than 32 times the other",
                asset.hash
            )
        );
        assert!(cache.audio.is_empty());
        let assets = Assets::from([(asset.hash, audio(0.5))]);
        assert_eq!(
            cache.get(&asset, LOW, |asset| find(&assets, asset)),
            Ok(audio(0.5))
        );
    }
}
