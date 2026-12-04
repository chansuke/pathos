//! An MCP server over standard input and output that relays each tool call to
//! the window as a request on its socket (ADR 35).

use std::io::{self, BufRead, Write};
use std::path::Path;

use serde_json::{Value, json};

use pathos_core::{Document, Project};
use pathos_measure::Assets;

use crate::protocol::{Anchor, Request, Response};

/// The versions of the protocol this server speaks, the latest last.
const VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];

const COMMANDS: &str = "Each command is a line of a pathos project file, words \
separated by spaces and numbers in decimal. Ticks count 960 to a quarter note; \
tracks count from 0; a clip's notes start relative to the clip. The commands \
are: add-track; add-clip TRACK START LENGTH (the clip gets next_clip_id); \
move-clip ID TRACK START; split-clip ID TICK (the right part gets \
next_clip_id); delete-clip ID; set-tempo TICK US_PER_QUARTER; remove-tempo \
TICK; add-note ID START LENGTH PITCH VELOCITY (pitch 0-127, velocity 1-127, \
ending within the clip, not overlapping a note of the same pitch); remove-note \
ID START PITCH; set-track-volume TRACK VOLUME (thousandths of a gain of 1, up \
to 2000); mute-track TRACK; unmute-track TRACK; solo-track TRACK; \
unsolo-track TRACK; set-track-pan TRACK PAN (0 left, 100 center, 200 right); \
set-master-volume VOLUME; set-plugin TRACK FORMAT IDENTIFIER (FORMAT is clap, \
vst3 or au and IDENTIFIER is 1 to 128 printable ASCII characters without \
spaces; it replaces the track's plugin and removes its state, parameters and \
freeze); remove-plugin TRACK; set-plugin-state TRACK HASH (removes the \
parameters set before it); set-plugin-parameter TRACK ID VALUE (ID is below \
2^32 and VALUE is the bits of a 64-bit float as a decimal number); \
freeze-track TRACK HASH FRAMES RATE CHANNELS (records audio that plays in \
place of the plugin, frame 0 of it at the start of the song; FRAMES and RATE \
are from 1 to 2^32 - 1 and CHANNELS is 1 or 2). A HASH is 64 lowercase hex \
digits and names audio or a plugin state in the folder beside the project \
file. A command with one is refused unless the project was saved, its folder \
has what the HASH names, and the numbers are right. A track with a plugin \
plays its audio while it is frozen and is silent otherwise; its notes do not \
sound in either case. A change to the tempo, or to a track's notes or plugin, \
removes the track's freeze. Clips on a track must not overlap and nothing may \
lie beyond tick 2^40.";

fn tools() -> Value {
    json!([
        {
            "name": "get_project",
            "description": "Read the project open in pathos: its tracks with \
                their plugins and freezes, master volume, tempo map, clips with their notes, the id the next clip \
                receives, and the number of edits so far.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "propose_commands",
            "description": format!(
                "Propose commands to the project open in pathos. The window shows \
                the summary and what the commands change, and the user applies \
                or dismisses them; nothing changes until then. The proposal is \
                refused if a command is rejected, and it goes stale if the \
                project changes before the user applies it. Returns the \
                proposal's id. {COMMANDS}"
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "What the commands do and why, for the user."
                    },
                    "commands": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "The commands, applied in order."
                    }
                },
                "required": ["summary", "commands"]
            }
        },
        {
            "name": "get_measurements",
            "description": "Render the project open in pathos at 48 kHz and \
                measure it for a review, per track and on the master: the \
                integrated loudness of ITU-R BS.1770 in LUFS, the true peak in \
                dBTP, the phase correlation of the two channels, the level of \
                each octave band in dBFS, and the loudness, true peak and \
                correlation of each bar (four beats). Each track is measured \
                alone, soloed and unmuted, at its volume and pan; the master as \
                it is heard. Levels are absent for silence. A frozen track is \
                measured with its frozen audio. A track whose plugin is not \
                frozen has no sound in the render: unfrozen is true for each \
                such track, whose measurements are those of silence and not \
                of its sound, and unfrozen_tracks lists those that would be \
                heard, which the measurements of the master lack. Say so in a \
                review. No audio is given, \
                so a review from these numbers cannot judge sound beyond them; \
                say so in findings that depend on it. Songs over ten minutes \
                are refused.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "report_finding",
            "description": format!(
                "Report a finding of a review of the project open in pathos, \
                anchored to a track, or to the master when track is left out, \
                and to a range of ticks. The window shows it with its range \
                marked; commands that would address it are optional and are \
                checked like those of propose_commands, and the user applies or \
                dismisses them. A finding without commands can only be \
                dismissed. Returns the id, which get_proposal accepts. {COMMANDS}"
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "The problem, what it was measured from, and the fix."
                    },
                    "track": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "The track, counted from 0; leave it out for the master."
                    },
                    "start": {"type": "integer", "minimum": 0, "description": "The first tick."},
                    "end": {"type": "integer", "minimum": 1, "description": "The tick after the last."},
                    "commands": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Commands that address the finding, applied in order."
                    }
                },
                "required": ["summary", "start", "end"]
            }
        },
        {
            "name": "get_proposal",
            "description": "Tell whether a proposal is pending, applied, \
                dismissed, or stale because the project changed first.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "integer", "minimum": 0}},
                "required": ["id"]
            },
            "annotations": {"readOnlyHint": true}
        }
    ])
}

/// Serves MCP messages from `input`, one JSON-RPC message per line, until it
/// ends. `call` sends a request to the window. `load` reads the assets that
/// the frozen tracks of a project play from beside its file, or tells why it
/// cannot.
pub fn serve(
    input: impl BufRead,
    mut output: impl Write,
    mut call: impl FnMut(&Request) -> io::Result<Response>,
    mut load: impl FnMut(&Path, &Project) -> Result<Assets, String>,
) -> io::Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = answer(&line, &mut call, &mut load) {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}

/// The reply to one message, or none for a notification or a reply.
fn answer(
    line: &str,
    call: &mut impl FnMut(&Request) -> io::Result<Response>,
    load: &mut impl FnMut(&Path, &Project) -> Result<Assets, String>,
) -> Option<Value> {
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(error) => return Some(failure(Value::Null, -32700, &error.to_string())),
    };
    let id = message.get("id").cloned()?;
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // A response to a request of ours; this server sends none.
        return None;
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|asked| VERSIONS.contains(asked))
                .unwrap_or(VERSIONS[VERSIONS.len() - 1]);
            success(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "pathos", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": "pathos is a DAW. Read the open project with \
                        get_project before proposing commands, and propose changes \
                        with propose_commands; the user applies them in the window. \
                        To review a mix, read get_measurements and report each \
                        problem with report_finding."
                }),
            )
        }
        "ping" => success(id, json!({})),
        "tools/list" => success(id, json!({"tools": tools()})),
        "tools/call" => match tool_request(&params) {
            Err(message) => failure(id, -32602, &message),
            Ok(Tool::Relay(request)) => success(id, tool_result(call(&request))),
            Ok(Tool::Measure) => success(id, measurements(call(&Request::File), load)),
        },
        _ => failure(id, -32601, &format!("no method {method}")),
    })
}

/// What a tool call does.
enum Tool {
    /// Sends the request to the window and gives its response.
    Relay(Request),
    /// Reads the project file from the window and measures it here, so that
    /// the window does not render (ADR 36).
    Measure,
}

/// The tool a call names, with its arguments.
fn tool_request(params: &Value) -> Result<Tool, String> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    let argument = |key: &str| {
        arguments
            .get(key)
            .ok_or_else(|| format!("{name} needs {key}"))
    };
    let summary = || {
        Ok::<_, String>(
            argument("summary")?
                .as_str()
                .ok_or("summary must be a string")?
                .to_string(),
        )
    };
    let commands = |value: &Value| {
        value
            .as_array()
            .and_then(|commands| {
                commands
                    .iter()
                    .map(|command| command.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or("commands must be a list of strings".to_string())
    };
    let tick = |key: &str| {
        argument(key)?
            .as_u64()
            .ok_or(format!("{key} must be a whole number"))
    };
    let request = match name {
        "get_project" => Request::Project,
        "get_measurements" => return Ok(Tool::Measure),
        "propose_commands" => Request::Propose {
            summary: summary()?,
            commands: commands(argument("commands")?)?,
            anchor: None,
        },
        "report_finding" => Request::Propose {
            summary: summary()?,
            commands: match arguments.get("commands") {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => commands(value)?,
            },
            anchor: Some(Anchor {
                track: match arguments.get("track") {
                    None | Some(Value::Null) => None,
                    Some(track) => Some(track.as_u64().ok_or("track must be a whole number")?),
                },
                start: tick("start")?,
                end: tick("end")?,
            }),
        },
        "get_proposal" => Request::Proposal {
            id: argument("id")?
                .as_u64()
                .ok_or("id must be a whole number")?,
        },
        _ => return Err(format!("no tool {name:?}")),
    };
    Ok(Tool::Relay(request))
}

/// The result of `get_measurements` from the window's response to a request
/// for its project file.
fn measurements(
    response: io::Result<Response>,
    load: &mut impl FnMut(&Path, &Project) -> Result<Assets, String>,
) -> Value {
    let (text, path) = match response {
        Ok(Response::File { text, path }) => (text, path),
        Ok(Response::Error { .. }) | Err(_) => return tool_result(response),
        Ok(_) => return tool_result(Ok(Response::error("the window did not send its file"))),
    };
    match measure(&text, path.as_deref().map(Path::new), load) {
        Ok(text) => json!({"content": [{"type": "text", "text": text}], "isError": false}),
        Err(text) => json!({"content": [{"type": "text", "text": text}], "isError": true}),
    }
}

/// Measures the project in `text`, whose file is at `path`.
fn measure(
    text: &str,
    path: Option<&Path>,
    load: &mut impl FnMut(&Path, &Project) -> Result<Assets, String>,
) -> Result<String, String> {
    let document =
        Document::load(text).map_err(|error| format!("the project file does not load: {error}"))?;
    let project = document.history().present();
    let frozen = (0..project.track_count())
        .filter_map(|track| project.plugin(track))
        .any(|plugin| plugin.freeze.is_some());
    let assets = match path {
        Some(path) if frozen => load(path, project)?,
        None if frozen => {
            return Err(
                "the audio of the frozen tracks cannot be found: the project was \
                        never saved, or its path is not UTF-8"
                    .into(),
            );
        }
        _ => Assets::new(),
    };
    let report = pathos_measure::measure(project, &assets).map_err(|error| error.to_string())?;
    // Compact, since a song has many bars and the agent reads it whole.
    Ok(serde_json::to_string(&report).unwrap_or_default())
}

/// The result of a tool call: the window's response as JSON text, an error
/// when the window refused the request or cannot be reached.
fn tool_result(response: io::Result<Response>) -> Value {
    let (text, error) = match response {
        Err(error) => (
            format!("pathos cannot be reached; is its window open? ({error})"),
            true,
        ),
        Ok(Response::Error { message }) => (message, true),
        Ok(response) => (
            serde_json::to_string_pretty(&response).unwrap_or_default(),
            false,
        ),
    };
    json!({"content": [{"type": "text", "text": text}], "isError": error})
}

fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn failure(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Status;

    /// The replies to `messages` from a server whose window answers with
    /// `respond`, and the requests it received.
    fn exchange(
        messages: &[Value],
        mut respond: impl FnMut(&Request) -> io::Result<Response>,
    ) -> (Vec<Value>, Vec<Request>) {
        let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
        let mut output = Vec::new();
        let mut requests = Vec::new();
        serve(
            input.as_bytes(),
            &mut output,
            |request| {
                requests.push(request.clone());
                respond(request)
            },
            |_, _| unreachable!(),
        )
        .unwrap();
        let replies = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (replies, requests)
    }

    #[test]
    fn it_initializes_and_lists_its_tools() {
        let (replies, requests) = exchange(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                       "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                                  "clientInfo": {"name": "test", "version": "0"}}}),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
                json!({"jsonrpc": "2.0", "id": "three", "method": "ping"}),
                json!({"jsonrpc": "2.0", "id": 4, "method": "initialize",
                       "params": {"protocolVersion": "1999-01-01"}}),
            ],
            |_| unreachable!(),
        );
        assert!(requests.is_empty());
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(replies[0]["result"]["capabilities"], json!({"tools": {}}));
        let names: Vec<&str> = replies[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "get_project",
                "propose_commands",
                "get_measurements",
                "report_finding",
                "get_proposal"
            ]
        );
        assert_eq!(
            replies[2],
            json!({"jsonrpc": "2.0", "id": "three", "result": {}})
        );
        assert_eq!(replies[3]["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn a_tool_call_is_a_request_to_the_window() {
        let (replies, requests) = exchange(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": {"name": "propose_commands",
                                  "arguments": {"summary": "a track",
                                                "commands": ["add-track"]}}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                       "params": {"name": "get_proposal", "arguments": {"id": 0}}}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                       "params": {"name": "get_proposal", "arguments": {"id": 7}}}),
            ],
            |request| {
                Ok(match request {
                    Request::Propose { .. } => Response::Proposed { id: 0 },
                    Request::Proposal { id: 0 } => Response::Proposal {
                        id: 0,
                        status: Status::Pending,
                    },
                    _ => Response::error("no proposal 7"),
                })
            },
        );
        assert_eq!(
            requests,
            [
                Request::Propose {
                    summary: "a track".into(),
                    commands: vec!["add-track".into()],
                    anchor: None,
                },
                Request::Proposal { id: 0 },
                Request::Proposal { id: 7 },
            ]
        );
        let text = |reply: &Value| {
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let proposed: Response = serde_json::from_str(&text(&replies[0])).unwrap();
        assert_eq!(proposed, Response::Proposed { id: 0 });
        assert_eq!(replies[0]["result"]["isError"], false);
        assert!(text(&replies[1]).contains("\"pending\""));
        assert_eq!(text(&replies[2]), "no proposal 7");
        assert_eq!(replies[2]["result"]["isError"], true);
    }

    #[test]
    fn measurements_are_taken_from_the_project_file_here() {
        let call = |name: &str| {
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": name, "arguments": {}}})
        };
        let (replies, requests) = exchange(&[call("get_measurements")], |_| {
            Ok(Response::File {
                text: "add-track\nadd-clip 0 0 3840\nadd-note 0 0 3840 69 100\n".into(),
                path: None,
            })
        });
        assert_eq!(requests, [Request::File]);
        assert_eq!(replies[0]["result"]["isError"], false);
        let report: pathos_measure::Report =
            serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(report.seconds, 2.0);
        assert_eq!(report.tracks.len(), 1);
        assert!(report.master.loudness.is_some());

        let text = |reply: &Value| {
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let (replies, _) = exchange(&[call("get_measurements")], |_| {
            Ok(Response::File {
                text: "delete-clip 0\n".into(),
                path: None,
            })
        });
        assert_eq!(
            text(&replies[0]),
            "the project file does not load: line 1: no such clip"
        );
        let (replies, _) = exchange(&[call("get_measurements")], |_| {
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert!(text(&replies[0]).starts_with("pathos cannot be reached"));
        assert_eq!(replies[0]["result"]["isError"], true);
    }

    #[test]
    fn a_finding_is_a_proposal_with_an_anchor() {
        let (replies, requests) = exchange(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": {"name": "report_finding",
                                  "arguments": {"summary": "clips", "track": 1,
                                                "start": 0, "end": 3840,
                                                "commands": ["set-track-volume 1 500"]}}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                       "params": {"name": "report_finding",
                                  "arguments": {"summary": "narrow", "start": 960, "end": 1920}}}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                       "params": {"name": "report_finding",
                                  "arguments": {"summary": "x", "start": -1, "end": 1}}}),
            ],
            |_| Ok(Response::Proposed { id: 0 }),
        );
        assert_eq!(
            requests,
            [
                Request::Propose {
                    summary: "clips".into(),
                    commands: vec!["set-track-volume 1 500".into()],
                    anchor: Some(Anchor {
                        track: Some(1),
                        start: 0,
                        end: 3840
                    }),
                },
                Request::Propose {
                    summary: "narrow".into(),
                    commands: vec![],
                    anchor: Some(Anchor {
                        track: None,
                        start: 960,
                        end: 1920
                    }),
                },
            ]
        );
        assert_eq!(
            replies[2]["error"]["message"],
            "start must be a whole number"
        );
    }

    #[test]
    fn bad_calls_are_errors_and_an_absent_window_is_a_failed_tool() {
        let (replies, requests) = exchange(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": {"name": "get_project"}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                       "params": {"name": "propose_commands",
                                  "arguments": {"summary": "x", "commands": [1]}}}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                       "params": {"name": "delete_everything"}}),
                json!({"jsonrpc": "2.0", "id": 4, "method": "resources/list"}),
            ],
            |_| Err(io::Error::from(io::ErrorKind::NotFound)),
        );
        assert_eq!(requests, [Request::Project]);
        assert_eq!(replies[0]["result"]["isError"], true);
        assert!(
            replies[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("pathos cannot be reached")
        );
        assert_eq!(replies[1]["error"]["code"], -32602);
        assert_eq!(
            replies[1]["error"]["message"],
            "commands must be a list of strings"
        );
        assert_eq!(replies[2]["error"]["code"], -32602);
        assert_eq!(replies[3]["error"]["code"], -32601);

        let mut output = Vec::new();
        serve(
            "not json\n".as_bytes(),
            &mut output,
            |_| unreachable!(),
            |_, _| unreachable!(),
        )
        .unwrap();
        let reply: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            (reply["id"].clone(), reply["error"]["code"].clone()),
            (Value::Null, json!(-32700))
        );
    }

    #[test]
    fn commands_description_lists_every_command_keyword() {
        use pathos_core::{Command, ContentHash, Edit, PluginFormat, PluginIdentifier};

        let hash = ContentHash::new(&"a".repeat(64)).unwrap();
        let samples: &[Command] = &[
            Command::AddTrack,
            Command::AddClip {
                track: 0,
                start: 0,
                length: 960,
            },
            Command::MoveClip {
                id: 0,
                track: 0,
                start: 0,
            },
            Command::SplitClip { id: 0, tick: 480 },
            Command::DeleteClip { id: 0 },
            Command::SetTempo {
                tick: 0,
                us_per_quarter: 500_000,
            },
            Command::RemoveTempo { tick: 960 },
            Command::AddNote {
                id: 0,
                start: 0,
                length: 480,
                pitch: 60,
                velocity: 100,
            },
            Command::RemoveNote {
                id: 0,
                start: 0,
                pitch: 60,
            },
            Command::SetTrackVolume {
                track: 0,
                volume: 1000,
            },
            Command::SetTrackMute {
                track: 0,
                muted: true,
            },
            Command::SetTrackMute {
                track: 0,
                muted: false,
            },
            Command::SetTrackSolo {
                track: 0,
                solo: true,
            },
            Command::SetTrackSolo {
                track: 0,
                solo: false,
            },
            Command::SetTrackPan { track: 0, pan: 100 },
            Command::SetMasterVolume { volume: 1000 },
            Command::SetPlugin {
                track: 0,
                format: PluginFormat::Clap,
                identifier: PluginIdentifier::new("synth").unwrap(),
            },
            Command::RemovePlugin { track: 0 },
            Command::SetPluginState {
                track: 0,
                state: hash,
            },
            Command::SetPluginParameter {
                track: 0,
                id: 0,
                value: 0,
            },
            Command::FreezeTrack {
                track: 0,
                hash,
                frames: 1,
                rate: 48_000,
                channels: 2,
            },
        ];
        let tokens: Vec<&str> = COMMANDS
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .filter(|word| !word.is_empty())
            .collect();
        for &command in samples {
            // Exhaustive match so adding a new Command variant fails to compile
            // until it is also added to `samples` and checked against `COMMANDS`.
            match command {
                Command::AddTrack
                | Command::AddClip { .. }
                | Command::MoveClip { .. }
                | Command::SplitClip { .. }
                | Command::DeleteClip { .. }
                | Command::SetTempo { .. }
                | Command::RemoveTempo { .. }
                | Command::AddNote { .. }
                | Command::RemoveNote { .. }
                | Command::SetTrackVolume { .. }
                | Command::SetTrackMute { muted: true, .. }
                | Command::SetTrackMute { muted: false, .. }
                | Command::SetTrackSolo { solo: true, .. }
                | Command::SetTrackSolo { solo: false, .. }
                | Command::SetTrackPan { .. }
                | Command::SetMasterVolume { .. }
                | Command::SetPlugin { .. }
                | Command::RemovePlugin { .. }
                | Command::SetPluginState { .. }
                | Command::SetPluginParameter { .. }
                | Command::FreezeTrack { .. } => {}
            }
            let text = Edit::Apply(command).to_string();
            let keyword = text.split_whitespace().next().unwrap();
            assert!(
                tokens.contains(&keyword),
                "COMMANDS description is missing {keyword:?}"
            );
        }
    }

    #[test]
    fn missing_and_invalid_tool_arguments_are_rejected() {
        let call = |id: u64, name: &str, arguments: Value| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            })
        };
        let cases = [
            (
                call(1, "propose_commands", json!({"commands": ["add-track"]})),
                "propose_commands needs summary",
            ),
            (
                call(
                    2,
                    "propose_commands",
                    json!({"summary": 123, "commands": ["add-track"]}),
                ),
                "summary must be a string",
            ),
            (
                call(3, "propose_commands", json!({"summary": "x"})),
                "propose_commands needs commands",
            ),
            (
                call(
                    4,
                    "propose_commands",
                    json!({"summary": "x", "commands": "add-track"}),
                ),
                "commands must be a list of strings",
            ),
            (
                call(5, "report_finding", json!({"start": 0, "end": 960})),
                "report_finding needs summary",
            ),
            (
                call(
                    6,
                    "report_finding",
                    json!({"summary": "x", "track": -1, "start": 0, "end": 960}),
                ),
                "track must be a whole number",
            ),
            (
                call(7, "report_finding", json!({"summary": "x", "end": 960})),
                "report_finding needs start",
            ),
            (
                call(8, "report_finding", json!({"summary": "x", "start": 0})),
                "report_finding needs end",
            ),
            (
                call(
                    9,
                    "report_finding",
                    json!({"summary": "x", "start": 0, "end": "960"}),
                ),
                "end must be a whole number",
            ),
            (
                call(
                    10,
                    "report_finding",
                    json!({"summary": "x", "start": 0, "end": 960, "commands": 42}),
                ),
                "commands must be a list of strings",
            ),
            (call(11, "get_proposal", json!({})), "get_proposal needs id"),
            (
                call(12, "get_proposal", json!({"id": "0"})),
                "id must be a whole number",
            ),
        ];
        let messages: Vec<Value> = cases.iter().map(|(msg, _)| msg.clone()).collect();
        let (replies, requests) = exchange(&messages, |_| unreachable!());
        assert!(requests.is_empty());
        assert_eq!(replies.len(), cases.len());
        for (reply, (_, expected)) in replies.iter().zip(&cases) {
            assert_eq!(reply["error"]["code"], -32602);
            assert_eq!(reply["error"]["message"], *expected);
        }
    }

    #[test]
    fn measurements_reports_window_errors_unexpected_responses_and_too_long() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "get_measurements", "arguments": {}}
        });
        let text = |reply: &Value| {
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let (replies, _) = exchange(std::slice::from_ref(&call), |_| Ok(Response::error("busy")));
        assert_eq!(replies[0]["result"]["isError"], true);
        assert_eq!(text(&replies[0]), "busy");

        let (replies, _) = exchange(std::slice::from_ref(&call), |_| {
            Ok(Response::Proposed { id: 0 })
        });
        assert_eq!(replies[0]["result"]["isError"], true);
        assert_eq!(text(&replies[0]), "the window did not send its file");

        // 120 BPM: 1_152_960 ticks is 600.5 seconds, exceeding the 600s limit.
        let (replies, _) = exchange(&[call], |_| {
            Ok(Response::File {
                text: "add-track\nadd-clip 0 0 1152960\n".into(),
                path: None,
            })
        });
        assert_eq!(replies[0]["result"]["isError"], true);
        assert!(text(&replies[0]).contains("more than the 600"));
    }

    #[test]
    fn empty_lines_notifications_and_responses_without_method_produce_no_output() {
        let input = "\n   \t  \n\
            {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\"}\n\
            {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\
            {\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}\n";
        let mut output = Vec::new();
        serve(
            input.as_bytes(),
            &mut output,
            |_| unreachable!(),
            |_, _| unreachable!(),
        )
        .unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies, [json!({"jsonrpc": "2.0", "id": 8, "result": {}})]);
    }

    /// The assets come from beside the path that the window sends with the
    /// project, and only for one with a frozen track. An error tells what is
    /// wrong.
    #[test]
    fn measurements_use_the_assets_beside_the_project() {
        use std::cell::RefCell;
        use std::num::NonZeroU32;
        use std::sync::Arc;

        use pathos_core::ContentHash;
        use pathos_render::{Audio, Samples};

        let hash = ContentHash::new(&"a".repeat(64)).unwrap();
        let unfrozen = "add-track\nadd-track\nset-plugin 0 clap a\nset-plugin 1 clap b\n";
        let frozen = format!("{unfrozen}freeze-track 1 {hash} 4800 48000 1\n");
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "get_measurements"}});
        let loads = RefCell::new(Vec::new());
        let measure = |text: &str, path: Option<&str>, loaded: Result<Assets, String>| {
            let mut output = Vec::new();
            let response = Response::File {
                text: text.into(),
                path: path.map(str::to_string),
            };
            serve(
                format!("{call}\n").as_bytes(),
                &mut output,
                |_| Ok(response.clone()),
                |path, project| {
                    let path = path.to_str().unwrap().to_string();
                    loads.borrow_mut().push((path, project.track_count()));
                    loaded.clone()
                },
            )
            .unwrap();
            let reply: Value = serde_json::from_slice(&output).unwrap();
            let text = &reply["result"]["content"][0]["text"];
            let text = text.as_str().unwrap().to_string();
            (reply["result"]["isError"] == true, text)
        };
        let sound = Audio {
            rate: NonZeroU32::new(48_000).unwrap(),
            samples: Samples::Mono(vec![[0.5]; 4800]),
        };
        let assets = Assets::from([(hash, Arc::new(sound))]);
        let (error, text) = measure(&frozen, Some("/songs/a.pathos"), Ok(assets));
        assert!(!error, "{text}");
        let report: pathos_measure::Report = serde_json::from_str(&text).unwrap();
        assert_eq!(report.seconds, 0.1);
        assert_eq!(report.unfrozen_tracks, [0]);
        let unfrozen_flags: Vec<_> = report.tracks.iter().map(|track| track.unfrozen).collect();
        assert_eq!(unfrozen_flags, [true, false]);
        assert!(report.master.true_peak.is_some());
        // An agent reads these names, which the description of the tool has.
        for name in ["\"unfrozen_tracks\":[0]", "\"unfrozen\":true"] {
            assert!(text.contains(name), "{name} in {text}");
        }
        assert_eq!(loads.take(), [("/songs/a.pathos".to_string(), 2)]);

        for path in [None, Some("/songs/a.pathos")] {
            let (error, text) = measure(unfrozen, path, Err("not read".into()));
            assert!(!error, "{text}");
            assert!(text.contains("\"unfrozen_tracks\":[0,1]"), "{text}");
        }
        assert_eq!(
            measure(&frozen, None, Err("not read".into())),
            (
                true,
                "the audio of the frozen tracks cannot be found: the project was never saved, \
                 or its path is not UTF-8"
                    .into()
            )
        );
        assert!(loads.take().is_empty());
        assert_eq!(
            measure(&frozen, Some("a"), Err("its file is missing".into())),
            (true, "its file is missing".into())
        );
        assert_eq!(
            measure(&frozen, Some("a"), Ok(Assets::new())),
            (true, format!("asset {hash}: the render does not have it"))
        );
    }

    /// The text that an agent reads about plugins says what the tools do.
    #[test]
    fn the_tools_explain_frozen_and_unfrozen_tracks() {
        let tools = tools();
        let description = |name: &str| {
            let tools = tools.as_array().unwrap();
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            tool["description"].as_str().unwrap().to_string()
        };
        let measurements = description("get_measurements");
        for name in ["unfrozen_tracks", "unfrozen is true"] {
            assert!(measurements.contains(name), "{name} in {measurements}");
        }
        for name in ["propose_commands", "report_finding"] {
            let text = description(name);
            assert!(text.contains("unless the project was saved"), "{text}");
        }
    }
}
