use std::path::Path;
use std::sync::mpsc;

use pathos_core::{Parameter, PluginFormat, PluginIdentifier};

use super::*;
use crate::freeze::traces::hash;

const LIMIT: Duration = Duration::from_secs(15);

/// Track 3's run of plugin `a` in `file`, with no state or values.
fn start(file: &Path) -> LiveStart {
    LiveStart {
        document: 1,
        track: 3,
        run: 2,
        number: 1,
        voice: Voice {
            format: PluginFormat::Clap,
            identifier: PluginIdentifier::new("a").unwrap(),
            state: None,
            parameters: Vec::new(),
        },
        file: file.to_owned(),
        folder: AssetFolder::beside(Path::new("/nonexistent/song.pathos")),
        rate: NonZeroU32::new(48_000).unwrap(),
        block: 512,
    }
}

/// Runs `start` without a program that could start, and gives the name of
/// its thread and what it said, once the thread has ended.
fn fails(start: LiveStart) -> (String, String) {
    let (sender, news) = mpsc::channel();
    let say = move |news: LiveNews| {
        let name = thread::current().name().unwrap().to_owned();
        sender.send((name, news)).unwrap();
    };
    let program = HostProgram::new("/nonexistent/pathos-plugin-host");
    let _run = start.spawn(program, say).unwrap();
    let (name, said) = news.recv_timeout(LIMIT).unwrap();
    assert!(news.recv_timeout(LIMIT).is_err(), "the thread goes on");
    let LiveNews {
        document: 1,
        track: 3,
        run: 2,
        said: Said::Failed(reason),
    } = said
    else {
        panic!("not a failure of track 3's run 2 in document 1");
    };
    (name, reason)
}

/// Whatever fails without a plugin fails before a host starts, and a run
/// that fails says why and ends.
#[test]
fn a_run_that_cannot_start_says_why_and_ends() {
    let file = std::env::current_exe().unwrap();
    let (name, reason) = fails(start(&file));
    assert_eq!(name, "live 3");
    let expected = "/nonexistent/pathos-plugin-host: cannot start the plugin host: No such file";
    assert!(reason.starts_with(expected), "{reason}");

    let mut gone = start(Path::new("/nonexistent/a.clap"));
    gone.voice.state = Some(hash("a"));
    let missing = format!("plugin state {}: its file is missing", hash("a"));
    assert_eq!(fails(gone).1, missing);

    let mut nan = start(&file);
    let value = f64::NAN.to_bits();
    nan.voice.parameters = vec![Parameter { id: 7, value }];
    let expected = "parameter 7 of the plugin cannot be NaN";
    assert_eq!(fails(nan).1, expected);

    let gone = start(Path::new("/nonexistent/a.clap"));
    let expected = "a in /nonexistent/a.clap: cannot load it: its file is gone";
    assert_eq!(fails(gone).1, expected);
}
