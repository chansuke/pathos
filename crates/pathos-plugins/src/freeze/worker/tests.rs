use std::path::Path;

use pathos_core::{ContentHash, PluginFormat};
use pathos_measure::MAX_SECONDS;

use super::*;
use crate::find::{InstalledPlugin, System};
use crate::freeze::traces::{edits, hash, song};

fn rate(rate: u32) -> NonZeroU32 {
    NonZeroU32::new(rate).unwrap()
}

#[test]
fn the_usual_limits_are_those_that_the_adr_names() {
    let seconds = Duration::from_secs;
    let usual = FreezeLimits {
        block: 512,
        request: seconds(120),
        render_block: seconds(60),
        quiet: seconds(5),
        tail: seconds(30),
        total: seconds(600),
        latency: seconds(10),
    };
    assert_eq!(FreezeLimits::default(), usual);
    assert_eq!(usual.total, seconds(MAX_SECONDS), "so it can be measured");
    assert_eq!(SCAN_LIMIT, seconds(30));
}

#[test]
fn a_time_is_a_number_of_whole_frames() {
    for (time, expected) in [
        (Duration::ZERO, 0),
        (Duration::from_secs(600), 28_800_000),
        (Duration::from_nanos(20_833), 0),
        (Duration::from_nanos(20_834), 1),
        (Duration::MAX, u64::MAX),
    ] {
        assert_eq!(frames(time), expected, "{time:?}");
    }
}

#[test]
fn values_that_are_not_finite_and_too_many_values_are_refused() {
    let parameter = |id, value: f64| Parameter {
        id,
        value: value.to_bits(),
    };
    let stored = [parameter(1, -0.0), parameter(u32::MAX, f64::MAX)];
    let values = parameters(&stored).unwrap();
    let bits: Vec<_> = values.iter().map(|(id, it)| (*id, it.to_bits())).collect();
    let expected = stored.map(|parameter| (parameter.id, parameter.value));
    assert_eq!(bits, expected);
    assert!(parameters(&[]).unwrap().is_empty());
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let error = parameters(&[parameter(1, 0.5), parameter(7, bad)]).unwrap_err();
        let expected = format!("parameter 7 of the plugin cannot be {bad}");
        assert_eq!(error.to_string(), expected);
    }
    let mut many = vec![parameter(1, 0.5); 16_384];
    assert_eq!(parameters(&many).unwrap().len(), 16_384);
    many.push(parameter(1, 0.5));
    assert_eq!(
        parameters(&many).unwrap_err().to_string(),
        "the plugin has values for 16385 parameters, which are too many"
    );
}

/// Ten minutes at 96 kHz are converted, and at 192 kHz they are not.
#[test]
fn a_conversion_counts_the_samples_before_and_after_it() {
    let longest = 28_800_000;
    assert_eq!(conversion(longest, rate(48_000)), 0);
    assert_eq!(conversion(longest, rate(96_000)), 3 * 8 * 28_800_000);
    assert_eq!(conversion(longest, rate(192_000)), 5 * 8 * 28_800_000);
    assert_eq!(conversion(3, rate(44_100)), 8 * (3 + 3));
    assert_eq!(conversion(48_000, rate(44_100)), 8 * (48_000 + 44_100));
    assert!(conversion(u32::MAX, NonZeroU32::MAX) > MAX_CONVERSION);
    for (rate, fits) in [(96_000, true), (192_000, false)] {
        assert_eq!(
            conversion(longest, NonZeroU32::new(rate).unwrap()) <= MAX_CONVERSION,
            fits
        );
    }
}

/// The folder is not even read, so the error is that of the size.
#[test]
fn audio_that_is_too_large_is_not_converted() {
    let folder = AssetFolder::beside(Path::new("/nonexistent/song.pathos")).unwrap();
    let prepare = |frames, to| {
        let line = format!("freeze-track 0 {} {frames} 48000 2", hash("a"));
        let Some(Reference::Asset(asset)) = line.parse::<Edit>().unwrap().reference() else {
            panic!("no asset");
        };
        prepare(&folder, &asset, rate(to)).unwrap_err()
    };
    // 25,000,000 frames take 200 MB before and 800 MB after.
    let large = prepare(25_000_001, 192_000);
    assert!(matches!(large, FreezeError::TooLargeToPlay(_)), "{large:?}");
    let expected = "the sound is too long to be converted to 192000 Hz: choose a lower sample \
                    rate for the audio device";
    assert_eq!(large.to_string(), expected);
    for (frames, rate) in [(25_000_000, 192_000), (u32::MAX, 48_000)] {
        let missing = prepare(frames, rate);
        assert!(matches!(missing, FreezeError::Folder(_)), "{missing:?}");
    }
}

#[test]
fn samples_are_kept_up_to_a_frame() {
    let mut samples = Samples::new(4).unwrap();
    let before = samples.0.as_ptr();
    assert_eq!(samples.frames(), 0);
    samples.add(&[[1.0, 2.0], [3.0, 4.0]]);
    samples.add(&[[5.0, 6.0], [7.0, 8.0]]);
    assert_eq!(samples.frames(), 4);
    assert_eq!(samples.0.as_ptr(), before, "they were copied");
    assert_eq!(samples.first(3), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    let too_many = Samples::new(u64::MAX).map(|_| ()).unwrap_err();
    assert_eq!(
        too_many.to_string(),
        "there is not enough memory for the sound"
    );
}

/// Freezes track 0 without a program that could start.
fn without_a_host(
    document: &pathos_core::Document,
    catalog: Option<Arc<Catalog>>,
    folders: Vec<PathBuf>,
) -> (FreezeDone, Vec<FreezeProgress>) {
    let folder = AssetFolder::beside(Path::new("/nonexistent/song.pathos"));
    let request = FreezeRequest::new(document, 0, folder, None).unwrap();
    let search = PluginSearch {
        program: HostProgram::new("/nonexistent/pathos-plugin-host"),
        system: System::CURRENT,
        folders,
    };
    let cancel = Cancel::new().unwrap();
    let mut steps = Vec::new();
    let limits = FreezeLimits::default();
    let done = freeze(request, &search, catalog, &limits, &cancel, |step| {
        steps.push(step);
    });
    (done, steps)
}

/// Nothing of these needs a plugin, so none runs and no folder is searched.
#[test]
fn what_a_project_alone_makes_impossible_starts_nothing() {
    let nan = format!("set-plugin-parameter 0 7 {}", f64::NAN.to_bits());
    let missing: ContentHash = hash("a");
    let state = format!("set-plugin-state 0 {missing}");
    for (line, expected) in [
        (
            nan.as_str(),
            "parameter 7 of the plugin cannot be NaN".to_owned(),
        ),
        (
            &state,
            format!("plugin state {missing}: its file is missing"),
        ),
        (
            "move-clip 1 0 5000000",
            "its last note ends after 600 s, the longest freeze".to_owned(),
        ),
    ] {
        let mut document = song();
        edits(&mut document, &[line]);
        let (done, steps) = without_a_host(&document, None, Vec::new());
        assert_eq!(done.result.unwrap_err().to_string(), expected);
        assert_eq!((done.catalog, steps), (None, vec![]));
    }
}

/// The catalog has been searched, so the error names where and what failed.
#[test]
fn a_plugin_that_is_not_found_is_named_with_the_folders_and_problems() {
    let folders = || ["/nonexistent/a", "/nonexistent/b"].map(PathBuf::from);
    let (done, steps) = without_a_host(&song(), None, folders().to_vec());
    assert_eq!(
        done.result.unwrap_err().to_string(),
        "clap plugin a was not found in /nonexistent/a, /nonexistent/b"
    );
    assert_eq!(*done.catalog.unwrap(), Catalog::default());
    assert_eq!(steps, [FreezeProgress::Scanning]);

    let relative = |count| vec![PathBuf::from("relative"); count];
    let problem = "relative: a plugin folder must be an absolute path";
    for (count, expected) in [
        (1, format!("relative ({problem})")),
        (
            3,
            format!("relative, relative, relative ({problem}, and 2 more problems)"),
        ),
    ] {
        let (done, _) = without_a_host(&song(), None, relative(count));
        let error = done.result.unwrap_err().to_string();
        assert_eq!(error, format!("clap plugin a was not found in {expected}"));
    }
}

/// A known file is used without a search. A host that does not start is named
/// with the reason. The file of the plugin does not have to be a plugin, as
/// it is not loaded.
#[test]
fn a_known_plugin_needs_no_scan_and_a_missing_host_is_named() {
    let file = std::env::current_exe().unwrap();
    let known = |identifier: &str, file: &Path| {
        let plugin = InstalledPlugin {
            format: PluginFormat::Clap,
            identifier: PluginIdentifier::new(identifier).unwrap(),
            name: String::new(),
            file: file.to_owned(),
            instrument: false,
        };
        Some(Arc::new(Catalog {
            plugins: vec![plugin],
            problems: Vec::new(),
        }))
    };
    let catalog = known("a", &file);
    let (done, steps) = without_a_host(&song(), catalog.clone(), Vec::new());
    assert_eq!(
        (&done.catalog, steps),
        (&catalog, vec![FreezeProgress::Loading])
    );
    let error = done.result.unwrap_err().to_string();
    let expected = "/nonexistent/pathos-plugin-host: cannot start the plugin host: No such file";
    assert!(error.starts_with(expected), "{error}");

    // One that is not known or whose file is gone is searched for.
    let gone = Path::new("/nonexistent/a.clap");
    for catalog in [known("b", &file), known("a", gone)] {
        let (done, steps) = without_a_host(&song(), catalog, Vec::new());
        let error = done.result.unwrap_err();
        assert!(matches!(error, FreezeError::NotFound { .. }), "{error:?}");
        assert_eq!(*done.catalog.unwrap(), Catalog::default());
        assert_eq!(steps, [FreezeProgress::Scanning]);
    }
}

/// The file that was chosen for a voice is not looked for again: if it is
/// gone, no host starts.
#[test]
fn a_voice_whose_file_is_gone_starts_no_host() {
    let voice = Voice {
        file: PathBuf::from("/nonexistent/a.clap"),
        identifier: PluginIdentifier::new("a").unwrap(),
        state: None,
        parameters: Vec::new(),
    };
    let program = HostProgram::new("/nonexistent/pathos-plugin-host");
    let cancel = Cancel::new().unwrap();
    let prepared = voice.prepare(&program, &cancel, Duration::from_secs(1));
    assert_eq!(
        prepared.err().unwrap().to_string(),
        "a in /nonexistent/a.clap: cannot load it: its file is gone"
    );
}
