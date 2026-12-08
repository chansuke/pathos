use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

/// A folder of its own for each test, removed when it is dropped. Its path
/// has no links, as the temporary folder of macOS does.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let name = format!("pathos-find-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Scratch(path.canonicalize().unwrap())
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    fn folder(&self, path: &str) -> PathBuf {
        fs::create_dir_all(self.path(path)).unwrap();
        self.path(path)
    }

    fn file(&self, path: &str) -> PathBuf {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A search that cannot start a host.
fn search(system: System, folders: Vec<PathBuf>) -> PluginSearch {
    PluginSearch {
        program: HostProgram::new("/nonexistent/pathos-plugin-host"),
        system,
        folders,
    }
}

fn files(system: System, folders: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<ScanProblem>) {
    find_files(&search(system, folders), &Cancel::new().unwrap()).unwrap()
}

#[test]
fn the_folders_are_those_of_clap_path_the_user_and_the_system() {
    let folders = |system, home: Option<&str>, clap_path: Option<&str>| {
        clap_folders(system, home.map(Path::new), clap_path.map(OsStr::new))
            .into_iter()
            .map(|folder| folder.into_os_string().into_string().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        folders(System::Linux, Some("/home/a"), None),
        ["/home/a/.clap", "/usr/lib/clap"]
    );
    assert_eq!(
        folders(System::MacOs, Some("/Users/a"), None),
        [
            "/Users/a/Library/Audio/Plug-Ins/CLAP",
            "/Library/Audio/Plug-Ins/CLAP"
        ]
    );
    assert_eq!(
        folders(System::Linux, Some("/home/a"), Some("/z:/a:relative")),
        ["/z", "/a", "relative", "/home/a/.clap", "/usr/lib/clap"]
    );
    for empty in [None, Some("")] {
        assert_eq!(folders(System::Linux, empty, empty), ["/usr/lib/clap"]);
    }
    assert_eq!(
        folders(System::MacOs, None, Some(":/z::")),
        ["/z", "/Library/Audio/Plug-Ins/CLAP"]
    );
}

#[test]
fn files_are_in_the_order_of_the_folders_and_then_of_their_paths() {
    let scratch = Scratch::new("order");
    let expected = [
        scratch.file("second/b.clap"),
        scratch.file("first/a/deep/z.clap"),
        scratch.file("first/b.clap"),
        scratch.file("first/c/a.clap"),
    ];
    scratch.file("first/a/plugin.so");
    scratch.file("first/clap");
    scratch.file("first/b.CLAP.txt");
    let folders = vec![
        scratch.path("second"),
        scratch.path("missing"),
        scratch.path("first"),
    ];
    for system in [System::Linux, System::MacOs] {
        assert_eq!(files(system, folders.clone()), (expected.to_vec(), vec![]));
    }
}

#[test]
fn links_are_followed_and_everything_is_taken_once_at_its_first_path() {
    let scratch = Scratch::new("links");
    let folder = scratch.folder("folder");
    let target = scratch.file("elsewhere/inside/a.clap");
    symlink(scratch.path("elsewhere"), folder.join("b")).unwrap();
    symlink(&target, folder.join("c.clap")).unwrap();
    symlink(&folder, folder.join("d")).unwrap();
    symlink(&folder, scratch.path("elsewhere/loop")).unwrap();
    let folders = vec![
        folder.clone(),
        scratch.path("elsewhere"),
        folder.join("d/b"),
    ];
    let expected = vec![folder.join("b/inside/a.clap")];
    assert_eq!(files(System::CURRENT, folders), (expected, vec![]));
}

/// On macOS, a folder that ends in `.clap` is one plugin, and what is inside
/// is its own. On Linux it is a folder as any other.
#[test]
fn a_bundle_is_a_plugin_only_on_macos() {
    let scratch = Scratch::new("bundle");
    let inside = scratch.file("a.clap/Contents/MacOS/b.clap");
    let folders = vec![scratch.0.clone()];
    let bundle = scratch.path("a.clap");
    assert_eq!(files(System::MacOs, folders.clone()).0, [bundle]);
    assert_eq!(files(System::Linux, folders).0, [inside]);
}

#[test]
fn what_cannot_be_searched_is_a_problem_and_the_rest_is_found() {
    let scratch = Scratch::new("problems");
    let folder = scratch.folder("folder");
    let dangling = folder.join("a.clap");
    symlink(scratch.path("gone"), &dangling).unwrap();
    let locked = scratch.folder("folder/b");
    let good = scratch.file("folder/c.clap");
    let mkfifo = std::process::Command::new("mkfifo")
        .arg(folder.join("d.clap"))
        .status();
    assert!(mkfifo.unwrap().success());
    let mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o000);
    let can_read = fs::read_dir(&locked).is_ok();
    let relative = PathBuf::from("relative");
    let (found, problems) = files(System::CURRENT, vec![relative.clone(), folder]);
    mode(0o700);
    assert_eq!(found, [good]);
    let places: Vec<_> = problems.iter().map(|problem| &problem.place).collect();
    // The administrator can read every folder.
    let expected = [&relative, &dangling, &locked];
    assert_eq!(places, expected[..if can_read { 2 } else { 3 }]);
    assert_eq!(
        problems[0].to_string(),
        "relative: a plugin folder must be an absolute path"
    );
    assert!(problems[1].reason.contains("No such file"), "{problems:?}");
}

#[test]
fn a_search_stops_after_too_many_entries_or_files() {
    let scratch = Scratch::new("limits");
    let cancel = Cancel::new().unwrap();
    let count = |folder: &str| {
        let search = search(System::CURRENT, vec![scratch.path(folder)]);
        find_files(&search, &cancel).map(|(files, _)| files.len())
    };
    for index in 0..4096 {
        scratch.file(&format!("files/{index}.clap"));
    }
    assert_eq!(count("files").unwrap(), 4096);
    scratch.file("files/last.clap");
    let error = count("files").unwrap_err();
    assert_eq!(
        error.to_string(),
        "the plugin folders have more than 4096 plugin files: check CLAP_PATH"
    );

    // The entries of every folder count together.
    scratch.folder("entries/folder");
    for index in 0..19_998 {
        scratch.file(&format!("entries/folder/{index}"));
    }
    scratch.file("entries/one");
    assert_eq!(count("entries").unwrap(), 0);
    scratch.file("entries/another");
    let error = count("entries").unwrap_err();
    assert_eq!(
        error.to_string(),
        "the plugin folders have more than 20000 files and folders: check CLAP_PATH"
    );
}

#[test]
fn a_search_that_is_cancelled_gives_no_files() {
    let scratch = Scratch::new("cancel");
    scratch.file("a.clap");
    let cancel = Cancel::new().unwrap();
    cancel.cancel();
    let search = search(System::CURRENT, vec![scratch.0.clone()]);
    let result = scan(&search, Duration::from_secs(1), &cancel);
    assert!(matches!(result, Err(ScanError::Cancelled)), "{result:?}");
}

/// The error is not repeated for each file, and names the program.
#[test]
fn a_host_that_does_not_start_ends_the_scan() {
    let scratch = Scratch::new("host");
    scratch.file("a.clap");
    let search = search(System::CURRENT, vec![scratch.0.clone()]);
    let cancel = Cancel::new().unwrap();
    let error = scan(&search, Duration::from_secs(1), &cancel).unwrap_err();
    let expected = "/nonexistent/pathos-plugin-host: cannot start the plugin host: ";
    assert!(error.to_string().starts_with(expected), "{error}");
}

fn info(id: &str, name: &str, instrument: bool) -> PluginInfo {
    PluginInfo {
        id: id.to_owned(),
        name: name.to_owned(),
        instrument,
    }
}

#[test]
fn the_first_plugin_with_an_identifier_is_used() {
    let mut catalog = Catalog::default();
    let (one, two) = (Path::new("/1.clap"), Path::new("/2.clap"));
    catalog.add(
        one,
        vec![
            info("a", "first", true),
            info("a", "never made", true),
            info("b", "an effect", false),
        ],
    );
    catalog.add(
        two,
        vec![
            info("b", "an instrument", true),
            info("a", "another copy", true),
            info("c", "only here", true),
        ],
    );
    let id = |text| PluginIdentifier::new(text).unwrap();
    let names = |plugins: Vec<&InstalledPlugin>| {
        let names = plugins.into_iter().map(|plugin| plugin.name.clone());
        names.collect::<Vec<_>>()
    };
    let clap = PluginFormat::Clap;
    let copies = |text| names(catalog.copies(clap, &id(text)).collect());
    assert_eq!(copies("a"), ["first", "another copy"]);
    assert_eq!(copies("b"), ["an effect", "an instrument"]);
    assert_eq!(catalog.find(clap, &id("a")).unwrap().file, one);
    assert_eq!(catalog.find(clap, &id("c")).unwrap().file, two);
    assert_eq!(catalog.find(clap, &id("d")), None);
    assert_eq!(catalog.find(PluginFormat::Vst3, &id("a")), None);
    // The instrument with the identifier b cannot be chosen, since its
    // identifier means the effect.
    assert_eq!(
        names(catalog.instruments().collect()),
        ["first", "only here"]
    );
    assert_eq!(catalog.problems, []);
}

#[test]
fn an_identifier_that_a_project_cannot_hold_is_a_problem() {
    let mut catalog = Catalog::default();
    let (longest, too_long) = ("a".repeat(128), "a".repeat(129));
    for id in [&longest, "two words", &too_long] {
        catalog.add(Path::new("/1.clap"), vec![info(id, "name", true)]);
    }
    assert_eq!(catalog.plugins.len(), 1);
    assert_eq!(catalog.plugins[0].identifier.to_string(), longest);
    let problems: Vec<_> = catalog.problems.iter().map(ToString::to_string).collect();
    assert_eq!(
        problems,
        ["two words", &too_long].map(|id| format!(
            "/1.clap: the identifier {id:?} is not one word of at most 128 ASCII characters"
        ))
    );
}
