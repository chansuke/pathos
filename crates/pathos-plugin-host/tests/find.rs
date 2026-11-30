//! Finding plugins with the real host process (ADR 41). Every search has
//! folders of its own, which hold only copies of the test plugin.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

mod watched;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pathos_core::{PluginFormat, PluginIdentifier};
use pathos_plugins::Cancel;
use pathos_plugins::find::{Catalog, PluginSearch, ScanError, System, scan};
use pathos_test_plugin::ports::{HANGS_ON_LOAD, LAYOUTS};
use pathos_test_plugin::{CRASH_FILE, HANG_FILE, ID, NAME};

use crate::watched::Watched;

/// Only a failure waits for all of it.
const LIMIT: Duration = Duration::from_secs(15);

/// A folder of its own for each test, which is removed at its end.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let name = format!("find-{name}-{}", std::process::id());
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// A copy of the test plugin. It is a file and not a link, since a search
    /// takes two links to one file as one plugin.
    fn plugin(&self, path: &str) -> PathBuf {
        let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
        let built = std::env::current_exe().unwrap().with_file_name(name);
        let copy = self.0.join(path);
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(built, &copy).unwrap();
        copy
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn search(watched: &Watched, folders: Vec<PathBuf>) -> PluginSearch {
    PluginSearch {
        program: watched.program(env!("CARGO_BIN_EXE_pathos-plugin-host")),
        system: System::CURRENT,
        folders,
    }
}

fn find(catalog: &Catalog, id: &str) -> Option<PathBuf> {
    let id = PluginIdentifier::new(id).unwrap();
    let found = catalog.find(PluginFormat::Clap, &id);
    found.map(|plugin| plugin.file.clone())
}

#[test]
fn every_plugin_of_every_file_is_found_and_the_first_file_is_used() {
    let scratch = Scratch::new("order");
    let watched = Watched::new("find-order", || {});
    let second = scratch.plugin("system/a.clap");
    let first = scratch.plugin("user/z.clap");
    let folders = ["user", "system"].map(|folder| scratch.0.join(folder));
    let search = search(&watched, folders.to_vec());
    let cancel = Cancel::new().unwrap();
    let catalog = scan(&search, LIMIT, &cancel).unwrap();
    assert_eq!(catalog.problems, []);

    let found: Vec<_> = catalog
        .plugins
        .iter()
        .map(|plugin| (plugin.file.clone(), plugin.identifier.to_string()))
        .collect();
    let expected = [&first, &second].into_iter().flat_map(|file| {
        LAYOUTS
            .iter()
            .map(|layout| (file.clone(), layout.id.to_owned()))
    });
    assert_eq!(found, expected.collect::<Vec<_>>());
    assert!(catalog.plugins.iter().all(|plugin| plugin.name == NAME));
    assert_eq!(find(&catalog, ID), Some(first.clone()));
    assert_eq!(find(&catalog, "missing"), None);

    let is_instrument = |features: &[&std::ffi::CStr]| features.contains(&c"instrument");
    let instruments = LAYOUTS
        .iter()
        .filter(|layout| layout.features.is_some_and(is_instrument))
        .map(|layout| (layout.id.to_owned(), first.clone()));
    let listed = catalog
        .instruments()
        .map(|plugin| (plugin.identifier.to_string(), plugin.file.clone()));
    assert!(listed.eq(instruments));

    // A new scan reads the files again, also one that was changed in place.
    fs::write(&first, "not a plugin any more").unwrap();
    let catalog = scan(&search, LIMIT, &cancel).unwrap();
    assert_eq!(find(&catalog, ID), Some(second));
    let places: Vec<_> = catalog.problems.iter().map(|it| &it.place).collect();
    assert_eq!(places, [&first]);
    let reason = &catalog.problems[0].reason;
    assert!(reason.contains("is not a CLAP plugin"), "{reason}");
    watched.check_that_all_ended();
}

#[test]
fn a_file_that_crashes_or_hangs_does_not_stop_the_scan() {
    let scratch = Scratch::new("faults");
    let watched = Watched::new("find-faults", || {});
    let crash = scratch.plugin(CRASH_FILE);
    let hang = scratch.plugin(HANG_FILE);
    let good = scratch.plugin("later.clap");
    let search = search(&watched, vec![scratch.0.clone()]);
    // The limit of the file that hangs is waited for.
    let limit = Duration::from_secs(5);
    let catalog = scan(&search, limit, &Cancel::new().unwrap()).unwrap();
    watched.check_that_all_ended();
    assert_eq!(find(&catalog, ID), Some(good));
    let [crashed, hung] = &catalog.problems[..] else {
        panic!("{:?}", catalog.problems);
    };
    assert_eq!((&crashed.place, &hung.place), (&crash, &hang));
    assert!(
        crashed
            .reason
            .starts_with("the plugin host ended: signal: 6"),
        "{crashed}"
    );
    assert_eq!(hung.reason, "the plugin host did not answer in time");
}

#[test]
fn a_cancel_ends_a_scan_while_a_file_hangs() {
    let scratch = Scratch::new("cancel");
    let cancel = Cancel::new().unwrap();
    let other = cancel.clone();
    let watched = Watched::new("find-cancel", move || other.cancel());
    scratch.plugin(HANG_FILE);
    scratch.plugin("later.clap");
    let search = search(&watched, vec![scratch.0.clone()]);
    let result = scan(&search, LIMIT, &cancel);
    assert!(matches!(result, Err(ScanError::Cancelled)), "{result:?}");
    watched.check_that_all_ended();
}

/// A host that cannot start would be the same problem with every file.
#[test]
fn a_host_that_ends_at_its_start_ends_the_scan() {
    let scratch = Scratch::new("start");
    scratch.plugin("a.clap");
    let search = PluginSearch {
        program: pathos_plugins::HostProgram::new("false"),
        system: System::CURRENT,
        folders: vec![scratch.0.clone()],
    };
    let error = scan(&search, LIMIT, &Cancel::new().unwrap()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "false: the plugin host ended: exit status: 1"
    );
}

/// A plugin that cannot even be made is listed, since listing makes none.
#[test]
fn a_bundle_of_macos_is_listed_as_one_plugin_file() {
    if System::CURRENT != System::MacOs {
        return;
    }
    let scratch = Scratch::new("bundle");
    let watched = Watched::new("find-bundle", || {});
    scratch.plugin("Test.clap/Contents/MacOS/Test");
    let bundle = scratch.0.join("Test.clap");
    let information = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Test</string>
<key>CFBundleIdentifier</key><string>pathos.test-plugin</string>
<key>CFBundlePackageType</key><string>BNDL</string>
</dict></plist>"#;
    fs::write(bundle.join("Contents/Info.plist"), information).unwrap();
    let search = search(&watched, vec![scratch.0.clone()]);
    let catalog = scan(&search, LIMIT, &Cancel::new().unwrap()).unwrap();
    assert_eq!(catalog.problems, []);
    assert_eq!(find(&catalog, HANGS_ON_LOAD), Some(bundle));
    watched.check_that_all_ended();
}
