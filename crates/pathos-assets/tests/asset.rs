//! Assets and their ids (ADR 40).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::num::NonZeroU32;

use pathos_assets::{
    Asset, AssetId, AssetRef, Channels, InvalidAsset, InvalidAssetId, MAX_STATE_BYTES, PluginState,
    StateId, StateTooLarge,
};
use proptest::prelude::*;

fn asset(rate: u32, channels: Channels, samples: &[f32]) -> Result<Asset, InvalidAsset> {
    Asset::new(NonZeroU32::new(rate).unwrap(), channels, samples.to_vec())
}

/// Known ids, which the projects on disk rely on, on every platform. They
/// never change: another encoding needs another domain prefix. The last asset
/// is long enough to be hashed in several pieces. `sha256sum` gives the same
/// values for the documented bytes.
#[test]
fn known_assets_have_known_ids() {
    let sweep: Vec<f32> = (0..50_000u16)
        .map(|index| f32::from(index) / 65_536.0)
        .collect();
    let ids = [
        asset(48_000, Channels::Mono, &[0.0]),
        asset(
            44_100,
            Channels::Stereo,
            &[1.0, -0.5, 0.25, f32::MIN_POSITIVE],
        ),
        asset(96_000, Channels::Stereo, &sweep),
    ]
    .map(|asset| asset.unwrap().id().to_string());
    assert_eq!(
        ids,
        [
            "d1b082058f345d922626e6b6e3da072e8ac4899a4277f4f93a80986ff345fc71",
            "e867efd326c05d39b25ef9c72338de83481c3baf62f3d371b6baf6aee91b3a08",
            "f95e6b7c5660aeaa73264bd8f91e531de63295a735bd8b775dab1f90c36c2e2a"
        ]
    );
}

#[test]
fn an_asset_holds_what_it_was_made_from() {
    let asset = asset(44_100, Channels::Stereo, &[1.0, -0.5, 0.25, 0.0]).unwrap();
    assert_eq!(asset.rate().get(), 44_100);
    assert_eq!(asset.channels(), Channels::Stereo);
    assert_eq!(asset.frames(), 2);
    assert_eq!(asset.samples(), [1.0, -0.5, 0.25, 0.0]);
    assert_eq!(
        asset.reference(),
        AssetRef {
            id: asset.id(),
            frames: 2,
            rate: asset.rate(),
            channels: Channels::Stereo,
        }
    );
}

/// A negative zero sounds the same as zero, so both are one asset.
#[test]
fn a_negative_zero_is_zero() {
    let negative = asset(48_000, Channels::Mono, &[-0.0, -1.0]).unwrap();
    let positive = asset(48_000, Channels::Mono, &[0.0, -1.0]).unwrap();
    assert_eq!(negative.samples()[0].to_bits(), 0);
    assert_eq!(negative.samples()[1], -1.0);
    assert_eq!(negative, positive);
    assert_eq!(negative.id(), positive.id());
}

#[test]
fn audio_that_cannot_be_an_asset_is_refused() {
    for (samples, channels, error, message) in [
        (
            vec![],
            Channels::Stereo,
            InvalidAsset::Empty,
            "the audio is empty",
        ),
        (
            vec![0.0; 3],
            Channels::Stereo,
            InvalidAsset::PartialFrame,
            "the last frame of the audio misses a channel",
        ),
        (
            vec![0.0, 0.0, 0.0, f32::NAN],
            Channels::Stereo,
            InvalidAsset::NotFinite { frame: 1 },
            "frame 1 has a sample that is infinite or not a number",
        ),
        (
            vec![0.0, f32::INFINITY, f32::NAN],
            Channels::Mono,
            InvalidAsset::NotFinite { frame: 1 },
            "frame 1 has a sample that is infinite or not a number",
        ),
    ] {
        assert_eq!(asset(48_000, channels, &samples), Err(error));
        assert_eq!(error.to_string(), message);
    }
    assert_eq!(
        InvalidAsset::TooLong.to_string(),
        "the audio is longer than the 4 GiB of a WAV file"
    );
}

/// A WAV file states the bytes in a second of audio as a `u32`.
#[test]
fn a_rate_too_high_for_wav_is_refused() {
    for (channels, samples, highest) in [
        (Channels::Mono, &[0.0][..], u32::MAX / 4),
        (Channels::Stereo, &[0.0, 0.0], u32::MAX / 8),
    ] {
        assert!(asset(1, channels, samples).is_ok());
        assert!(asset(highest, channels, samples).is_ok());
        let error = asset(highest + 1, channels, samples).unwrap_err();
        assert_eq!(error, InvalidAsset::RateTooHigh);
        assert_eq!(
            error.to_string(),
            "the sample rate is too high for a WAV file"
        );
    }
}

#[test]
fn only_one_and_two_channels_are_channels() {
    assert_eq!(Channels::new(1), Some(Channels::Mono));
    assert_eq!(Channels::new(2), Some(Channels::Stereo));
    for count in [0, 3, u16::MAX] {
        assert_eq!(Channels::new(count), None);
    }
    assert_eq!(
        [Channels::Mono, Channels::Stereo].map(Channels::count),
        [1, 2]
    );
}

proptest! {
    /// The text of an id is the text it parses from.
    #[test]
    fn an_id_prints_as_it_parses(text in "[0-9a-f]{64}") {
        let id: AssetId = text.parse().unwrap();
        prop_assert_eq!(id.to_string(), text.clone());
        prop_assert_eq!(format!("{id:?}"), format!("AssetId({text})"));
    }

    /// One character that is not a lowercase digit, anywhere, is refused.
    #[test]
    fn an_id_has_only_lowercase_digits(
        text in "[0-9a-f]{64}",
        at in 0usize..64,
        other in "[^0-9a-f]",
    ) {
        let text = format!("{}{other}{}", &text[..at], &text[at + 1..]);
        prop_assert_eq!(text.parse::<AssetId>(), Err(InvalidAssetId));
    }

    #[test]
    fn other_text_is_not_an_id(text in "[0-9a-f]{0,63}|[0-9a-f]{65,130}|.*") {
        prop_assert_eq!(text.parse::<AssetId>(), Err(InvalidAssetId));
    }
}

/// Text that would leave the folder, or that a lax parser would take.
#[test]
fn a_path_is_not_an_id() {
    let digits = "0123456789abcdef".repeat(4);
    let upper = digits.to_uppercase();
    let last = &digits[1..];
    for text in [
        "",
        "..",
        "../../../../../../../../../../../../../../../../../../etc/passwd",
        &"/".repeat(64),
        &"\0".repeat(64),
        &"é".repeat(32),
        &upper,
        &format!("{digits}\n"),
        &format!(" {digits}"),
        &format!("0x{}", &digits[2..]),
        &format!("+{last}"),
        &format!("`{last}"),
        &format!("g{last}"),
        &format!("/{last}"),
        &format!(":{last}"),
    ] {
        assert_eq!(text.parse::<AssetId>(), Err(InvalidAssetId), "{text:?}");
    }
    assert_eq!(
        InvalidAssetId.to_string(),
        "not 64 lowercase hexadecimal digits"
    );
}

/// Known ids of states, which the projects on disk rely on as they do on
/// those of assets. `sha256sum` gives the same values for the documented
/// bytes.
#[test]
fn known_states_have_known_ids() {
    let long: Vec<u8> = (0..=255).cycle().take(100_000).collect();
    let ids = [vec![], b"state".to_vec(), long]
        .map(|bytes| PluginState::new(bytes).unwrap().id().to_string());
    assert_eq!(
        ids,
        [
            "5ec3a4808e1c2c5afe981c58c8b0c6c5879570a7ee91d68124a72c5ff79590ae",
            "c47133af8ebe75c6151352a4d223ef95516fc1fd9e0d928e6d67d647cacd14a9",
            "8e7a5196228bb36c54ca82701aa1967a061b84875f99bbeb0080d77ef240ee0b"
        ]
    );
}

#[test]
fn a_state_holds_its_bytes_up_to_a_limit() {
    let state = PluginState::new(b"state".to_vec()).unwrap();
    assert_eq!(state.bytes(), b"state");
    assert_eq!(MAX_STATE_BYTES, 67_108_864);
    let mut bytes = vec![0; MAX_STATE_BYTES];
    let largest = PluginState::new(bytes.clone()).unwrap();
    assert_eq!(largest.bytes().len(), MAX_STATE_BYTES);
    bytes.push(0);
    assert_eq!(PluginState::new(bytes), Err(StateTooLarge));
    assert_eq!(
        StateTooLarge.to_string(),
        "a plugin state has at most 64 MiB"
    );
}

/// The ids of assets and of states are their 32 bytes, in the order in which
/// they print. The domain prefixes keep them apart.
#[test]
fn an_id_is_its_bytes() {
    let bytes = std::array::from_fn(|index| 7 * index as u8);
    let asset = AssetId::from_bytes(bytes);
    let state = StateId::from_bytes(bytes);
    assert_eq!((asset.to_bytes(), state.to_bytes()), (bytes, bytes));
    let text: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!((asset.to_string(), state.to_string()), (text.clone(), text));
    assert_eq!(format!("{state:?}"), format!("StateId({state})"));
}
