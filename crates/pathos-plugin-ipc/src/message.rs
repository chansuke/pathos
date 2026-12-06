//! The control messages. Each is a header of eight bytes (the version, the
//! kind and the length of the body, all little-endian) and a body. Neither
//! process trusts the other, so decoding checks every length before it uses
//! it, reserves no memory for a length that is only claimed, and refuses
//! bytes that are left over.

use std::ffi::OsString;
use std::fmt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// The version of the messages and of the shared memory. Change it with
/// either.
pub const VERSION: u16 = 10;
/// The largest body of a message. The state of a plugin is the largest one.
pub const MAX_BODY: usize = 64 << 20;
pub(crate) const HEADER: usize = 8;

/// The largest text or path in a message.
pub const MAX_TEXT: usize = 4096;
/// The largest number of plugins or parameters in a message.
pub const MAX_ITEMS: usize = 16384;

/// How the plugin is used, which also says how its blocks are timed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Blocks come in real time.
    Playback,
    /// Blocks come as fast as they are done. A plugin with CLAP's render
    /// extension is told so.
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activation {
    /// Frames per second.
    pub rate: u32,
    /// The largest number of frames of a block.
    pub max_frames: u32,
    pub mode: Mode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    /// Whether the plugin says that it is an instrument. Loading it does not
    /// depend on this.
    pub instrument: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Parameter {
    pub id: u32,
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub value: f64,
    /// Whether the plugin lets no host set it, as for a meter.
    pub read_only: bool,
}

/// What the app asks. The host answers each one with one [`Reply`].
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Lists the plugins in one file.
    List {
        file: PathBuf,
    },
    Load {
        file: PathBuf,
        id: String,
    },
    Activate(Activation),
    SaveState,
    LoadState(Vec<u8>),
    /// Sets the parameters with these identifiers, all or none: before the
    /// activation in one flush, and after it at the first frame of the next
    /// block, or in a flush while no block comes. The answer comes once the
    /// plugin has them.
    SetParameters(Vec<(u32, f64)>),
    Parameters,
    Latency,
    Shutdown,
    /// Opens the plugin's own window with this title, or shows it again.
    /// It is answered once the window is shown, or refused with the reason.
    OpenWindow(String),
    /// Closes the plugin's window, if it has one open.
    CloseWindow,
}

/// What the host sends: the answer to a request, or news at any time.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// The host is ready. It is the first message.
    Ready,
    Done,
    Plugins(Vec<PluginInfo>),
    State(Vec<u8>),
    Parameters(Vec<Parameter>),
    /// The latency in frames, which also answers an activation.
    Latency(u32),
    /// The request failed, but the host goes on.
    Failed(String),
    /// News: the host restarts the plugin, which it sends before it
    /// deactivates it. Blocks wait until [`Restarted`](Self::Restarted).
    Restarting,
    /// News: the plugin was activated again, with this latency in frames.
    Restarted(u32),
    /// News: the names, the texts, the ranges or the list of the parameters
    /// changed.
    ParametersChanged,
    /// News: the plugin changed something by itself.
    Changed(Change),
    /// News: the plugin's window was closed, by the user or by the plugin.
    WindowClosed,
}

/// What the plugin changed by itself, as the host's main thread found it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// The start of a gesture on a parameter that the host may set.
    Begin(u32),
    /// A value of such a parameter in its range, which may be recorded.
    Value { id: u32, value: f64 },
    /// The end of the gesture, with the value that the plugin's main thread
    /// then gave, which is in the range.
    End { id: u32, value: f64 },
    /// Anything else that may change what the plugin plays: a value that may
    /// not be recorded or is not valid, a parameter that it does not
    /// describe, a mark of its state, a rescan of its values, or an output
    /// that was lost. For a plugin without the state extension, every
    /// change is this, since no value of it may be kept in a project.
    Other,
}

/// Why bytes are not a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadMessage {
    Version(u16),
    TooLong,
    UnknownKind(u16),
    /// The body ends too early, has bytes left over, or holds a value that
    /// is out of its range.
    BadBody,
}

impl fmt::Display for BadMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version(version) => {
                write!(f, "a message has version {version}, not {VERSION}")
            }
            Self::TooLong => write!(f, "a message is too long"),
            Self::UnknownKind(kind) => write!(f, "a message has the unknown kind {kind}"),
            Self::BadBody => write!(f, "the body of a message is not valid"),
        }
    }
}

impl std::error::Error for BadMessage {}

/// A message that one side sends and the other decodes.
pub trait Message: Sized {
    /// The kind, and the body after `body`.
    fn encode(&self, body: &mut Body) -> Result<u16, BadMessage>;
    fn decode(kind: u16, body: &mut Reader<'_>) -> Result<Self, BadMessage>;

    /// The bytes of the whole message.
    fn to_bytes(&self) -> Result<Vec<u8>, BadMessage> {
        let mut body = Body(vec![0; HEADER]);
        let kind = self.encode(&mut body)?;
        let mut bytes = body.0;
        let length = bytes.len() - HEADER;
        if length > MAX_BODY {
            return Err(BadMessage::TooLong);
        }
        bytes[..2].copy_from_slice(&VERSION.to_le_bytes());
        bytes[2..4].copy_from_slice(&kind.to_le_bytes());
        bytes[4..HEADER].copy_from_slice(&(length as u32).to_le_bytes());
        Ok(bytes)
    }

    /// The message at the start of `bytes` and its length, or `None` if it
    /// has not arrived in full. The header is checked as soon as it is there,
    /// so that a bad one is not waited for.
    fn from_bytes(bytes: &[u8]) -> Result<Option<(Self, usize)>, BadMessage> {
        let Some((&[v0, v1, k0, k1, l0, l1, l2, l3], rest)) = bytes.split_first_chunk() else {
            return Ok(None);
        };
        let version = u16::from_le_bytes([v0, v1]);
        if version != VERSION {
            return Err(BadMessage::Version(version));
        }
        let length = u32::from_le_bytes([l0, l1, l2, l3]) as usize;
        if length > MAX_BODY {
            return Err(BadMessage::TooLong);
        }
        let Some(body) = rest.get(..length) else {
            return Ok(None);
        };
        let mut body = Reader(body);
        let message = Self::decode(u16::from_le_bytes([k0, k1]), &mut body)?;
        if !body.0.is_empty() {
            return Err(BadMessage::BadBody);
        }
        Ok(Some((message, HEADER + length)))
    }
}

/// The message that is being written.
pub struct Body(Vec<u8>);

impl Body {
    fn u32(&mut self, value: u32) {
        self.0.extend(value.to_le_bytes());
    }

    fn bool(&mut self, value: bool) {
        self.0.push(value.into());
    }

    fn f64(&mut self, value: f64) {
        self.0.extend(value.to_le_bytes());
    }

    fn text(&mut self, text: &[u8]) -> Result<(), BadMessage> {
        if text.len() > MAX_TEXT {
            return Err(BadMessage::TooLong);
        }
        self.u32(text.len() as u32);
        self.0.extend(text);
        Ok(())
    }

    fn path(&mut self, path: &Path) -> Result<(), BadMessage> {
        self.text(path.as_os_str().as_bytes())
    }

    fn items<T>(
        &mut self,
        items: &[T],
        mut item: impl FnMut(&mut Self, &T) -> Result<(), BadMessage>,
    ) -> Result<(), BadMessage> {
        if items.len() > MAX_ITEMS {
            return Err(BadMessage::TooLong);
        }
        self.u32(items.len() as u32);
        items.iter().try_for_each(|value| item(self, value))
    }
}

/// The part of a body that has not been read.
pub struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], BadMessage> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(BadMessage::BadBody)?;
        self.0 = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], BadMessage> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(BadMessage::BadBody)?;
        self.0 = rest;
        Ok(*taken)
    }

    fn u32(&mut self) -> Result<u32, BadMessage> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn bool(&mut self) -> Result<bool, BadMessage> {
        match self.array()? {
            [0] => Ok(false),
            [1] => Ok(true),
            _ => Err(BadMessage::BadBody),
        }
    }

    fn f64(&mut self) -> Result<f64, BadMessage> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0).to_vec()
    }

    /// A length or a count, which is at most `max`.
    fn count(&mut self, max: usize) -> Result<usize, BadMessage> {
        let count = self.u32()? as usize;
        if count <= max {
            Ok(count)
        } else {
            Err(BadMessage::BadBody)
        }
    }

    fn bytes(&mut self) -> Result<&'a [u8], BadMessage> {
        let length = self.count(MAX_TEXT)?;
        self.take(length)
    }

    fn text(&mut self) -> Result<String, BadMessage> {
        let text = str::from_utf8(self.bytes()?).map_err(|_| BadMessage::BadBody)?;
        Ok(text.to_owned())
    }

    fn path(&mut self) -> Result<PathBuf, BadMessage> {
        Ok(OsString::from_vec(self.bytes()?.to_vec()).into())
    }

    fn items<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T, BadMessage>,
    ) -> Result<Vec<T>, BadMessage> {
        let mut items = Vec::new();
        for _ in 0..self.count(MAX_ITEMS)? {
            items.push(item(self)?);
        }
        Ok(items)
    }
}

impl Message for Request {
    fn encode(&self, body: &mut Body) -> Result<u16, BadMessage> {
        Ok(match self {
            Self::List { file } => {
                body.path(file)?;
                1
            }
            Self::Load { file, id } => {
                body.path(file)?;
                body.text(id.as_bytes())?;
                2
            }
            Self::Activate(activation) => {
                body.u32(activation.rate);
                body.u32(activation.max_frames);
                body.u32(match activation.mode {
                    Mode::Playback => 0,
                    Mode::Offline => 1,
                });
                3
            }
            Self::SaveState => 4,
            Self::LoadState(state) => {
                body.0.extend(state);
                5
            }
            Self::Parameters => 6,
            Self::Latency => 7,
            Self::Shutdown => 8,
            Self::SetParameters(parameters) => {
                body.items(parameters, |body, (id, value)| {
                    body.u32(*id);
                    body.f64(*value);
                    Ok(())
                })?;
                9
            }
            Self::OpenWindow(title) => {
                body.text(title.as_bytes())?;
                10
            }
            Self::CloseWindow => 11,
        })
    }

    fn decode(kind: u16, body: &mut Reader<'_>) -> Result<Self, BadMessage> {
        Ok(match kind {
            1 => Self::List { file: body.path()? },
            2 => Self::Load {
                file: body.path()?,
                id: body.text()?,
            },
            3 => Self::Activate(Activation {
                rate: body.u32()?,
                max_frames: body.u32()?,
                mode: match body.u32()? {
                    0 => Mode::Playback,
                    1 => Mode::Offline,
                    _ => return Err(BadMessage::BadBody),
                },
            }),
            4 => Self::SaveState,
            5 => Self::LoadState(body.rest()),
            6 => Self::Parameters,
            7 => Self::Latency,
            8 => Self::Shutdown,
            9 => Self::SetParameters(body.items(|body| Ok((body.u32()?, body.f64()?)))?),
            10 => Self::OpenWindow(body.text()?),
            11 => Self::CloseWindow,
            _ => return Err(BadMessage::UnknownKind(kind)),
        })
    }
}

impl Message for Reply {
    fn encode(&self, body: &mut Body) -> Result<u16, BadMessage> {
        Ok(match self {
            Self::Ready => 101,
            Self::Done => 102,
            Self::Plugins(plugins) => {
                body.items(plugins, |body, plugin| {
                    body.text(plugin.id.as_bytes())?;
                    body.text(plugin.name.as_bytes())?;
                    body.bool(plugin.instrument);
                    Ok(())
                })?;
                103
            }
            Self::State(state) => {
                body.0.extend(state);
                104
            }
            Self::Parameters(parameters) => {
                body.items(parameters, |body, parameter| {
                    body.u32(parameter.id);
                    body.text(parameter.name.as_bytes())?;
                    body.f64(parameter.min);
                    body.f64(parameter.max);
                    body.f64(parameter.default);
                    body.f64(parameter.value);
                    body.bool(parameter.read_only);
                    Ok(())
                })?;
                105
            }
            Self::Latency(frames) => {
                body.u32(*frames);
                106
            }
            Self::Failed(reason) => {
                body.text(reason.as_bytes())?;
                107
            }
            Self::Restarted(frames) => {
                body.u32(*frames);
                108
            }
            Self::ParametersChanged => 109,
            Self::Changed(change) => {
                match *change {
                    Change::Begin(id) => {
                        body.u32(0);
                        body.u32(id);
                    }
                    Change::Value { id, value } => {
                        body.u32(1);
                        body.u32(id);
                        body.f64(value);
                    }
                    Change::End { id, value } => {
                        body.u32(2);
                        body.u32(id);
                        body.f64(value);
                    }
                    Change::Other => body.u32(3),
                }
                110
            }
            Self::Restarting => 111,
            Self::WindowClosed => 112,
        })
    }

    fn decode(kind: u16, body: &mut Reader<'_>) -> Result<Self, BadMessage> {
        Ok(match kind {
            101 => Self::Ready,
            102 => Self::Done,
            103 => Self::Plugins(body.items(|body| {
                Ok(PluginInfo {
                    id: body.text()?,
                    name: body.text()?,
                    instrument: body.bool()?,
                })
            })?),
            104 => Self::State(body.rest()),
            105 => Self::Parameters(body.items(|body| {
                Ok(Parameter {
                    id: body.u32()?,
                    name: body.text()?,
                    min: body.f64()?,
                    max: body.f64()?,
                    default: body.f64()?,
                    value: body.f64()?,
                    read_only: body.bool()?,
                })
            })?),
            106 => Self::Latency(body.u32()?),
            107 => Self::Failed(body.text()?),
            108 => Self::Restarted(body.u32()?),
            109 => Self::ParametersChanged,
            110 => Self::Changed(match body.u32()? {
                0 => Change::Begin(body.u32()?),
                1 => Change::Value {
                    id: body.u32()?,
                    value: body.f64()?,
                },
                2 => Change::End {
                    id: body.u32()?,
                    value: body.f64()?,
                },
                3 => Change::Other,
                _ => return Err(BadMessage::BadBody),
            }),
            111 => Self::Restarting,
            112 => Self::WindowClosed,
            _ => return Err(BadMessage::UnknownKind(kind)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use proptest::prelude::*;

    use super::*;

    /// Checks that the message is decoded again from its bytes, also with
    /// other bytes after it, and that every part of it is only waited for.
    fn round_trip<M: Message + PartialEq + Debug>(message: &M) {
        let mut bytes = message.to_bytes().unwrap();
        for end in 0..bytes.len() {
            assert_eq!(M::from_bytes(&bytes[..end]), Ok(None), "{end}");
        }
        let length = bytes.len();
        bytes.push(1);
        let (decoded, used) = M::from_bytes(&bytes).unwrap().unwrap();
        assert_eq!((&decoded, used), (message, length));
    }

    fn bytes(version: u16, kind: u16, length: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = version.to_le_bytes().to_vec();
        bytes.extend(kind.to_le_bytes());
        bytes.extend(length.to_le_bytes());
        bytes.extend(body);
        bytes
    }

    #[test]
    fn every_request_is_decoded_again() {
        let file = PathBuf::from(OsString::from_vec(b"/a/\xff.clap".to_vec()));
        let activate = |mode| {
            Request::Activate(Activation {
                rate: 48_000,
                max_frames: 256,
                mode,
            })
        };
        for request in [
            Request::List { file: file.clone() },
            Request::Load {
                file,
                id: "a.b".to_owned(),
            },
            activate(Mode::Playback),
            activate(Mode::Offline),
            Request::SaveState,
            Request::LoadState(vec![1, 2, 3]),
            Request::SetParameters(vec![(1, 0.5), (u32::MAX, f64::NEG_INFINITY)]),
            Request::Parameters,
            Request::Latency,
            Request::Shutdown,
            Request::OpenWindow("Surge XT - Track 2".to_owned()),
            Request::OpenWindow(String::new()),
            Request::CloseWindow,
        ] {
            round_trip(&request);
        }
    }

    #[test]
    fn a_title_of_a_window_is_text_within_its_limit() {
        let title = |length| Request::OpenWindow("a".repeat(length)).to_bytes();
        assert!(title(MAX_TEXT).is_ok());
        assert_eq!(title(MAX_TEXT + 1), Err(BadMessage::TooLong));
        for body in [&[1, 0, 0, 0, 0xff][..], &[2, 0, 0, 0, b'a']] {
            let bytes = bytes(VERSION, 10, body.len() as u32, body);
            assert_eq!(Request::from_bytes(&bytes), Err(BadMessage::BadBody));
        }
        let closed = bytes(VERSION, 112, 1, &[0]);
        assert_eq!(Reply::from_bytes(&closed), Err(BadMessage::BadBody));
    }

    #[test]
    fn every_reply_is_decoded_again() {
        let plugin = PluginInfo {
            id: "a.b".to_owned(),
            name: "é".to_owned(),
            instrument: true,
        };
        let effect = PluginInfo {
            instrument: false,
            ..plugin.clone()
        };
        let parameter = Parameter {
            id: 7,
            name: "gain".to_owned(),
            min: -1.0,
            max: 2.0,
            default: 0.5,
            value: 0.25,
            read_only: false,
        };
        let meter = Parameter {
            read_only: true,
            ..parameter.clone()
        };
        for reply in [
            Reply::Ready,
            Reply::Done,
            Reply::Plugins(vec![plugin, effect]),
            Reply::State(Vec::new()),
            Reply::Parameters(vec![parameter, meter]),
            Reply::Latency(64),
            Reply::Failed("no".to_owned()),
            Reply::Restarting,
            Reply::Restarted(32),
            Reply::ParametersChanged,
            Reply::Changed(Change::Begin(u32::MAX)),
            Reply::Changed(Change::Value { id: 3, value: -0.5 }),
            Reply::Changed(Change::End {
                id: 0,
                value: f64::MAX,
            }),
            Reply::Changed(Change::Other),
            Reply::WindowClosed,
        ] {
            round_trip(&reply);
        }
    }

    #[test]
    fn a_bad_header_is_refused_before_its_body_arrives() {
        let decode = |bytes: Vec<u8>| Request::from_bytes(&bytes).unwrap_err();
        let other = VERSION + 1;
        assert_eq!(decode(bytes(other, 4, 9, &[])), BadMessage::Version(other));
        let long = MAX_BODY as u32 + 1;
        assert_eq!(decode(bytes(VERSION, 5, long, &[])), BadMessage::TooLong);
        let longest = bytes(VERSION, 5, MAX_BODY as u32, &[]);
        assert_eq!(Request::from_bytes(&longest), Ok(None));
        let unknown = decode(bytes(VERSION, 99, 0, &[]));
        assert_eq!(unknown, BadMessage::UnknownKind(99));
    }

    /// The body of a list of one parameter without a name, whose last byte
    /// says whether it is read-only.
    fn read_only(flag: u8) -> Vec<u8> {
        let mut body = [1, 7, 0].map(u32::to_le_bytes).concat();
        for value in [0.0, 1.0, 0.5, 0.25] {
            body.extend(f64::to_le_bytes(value));
        }
        body.push(flag);
        body
    }

    #[test]
    fn a_parameter_says_whether_it_is_read_only() {
        for (flag, read_only) in [(0, false), (1, true)] {
            let body = self::read_only(flag);
            let bytes = bytes(VERSION, 105, body.len() as u32, &body);
            let Ok(Some((Reply::Parameters(parameters), _))) = Reply::from_bytes(&bytes) else {
                panic!("not a list of parameters");
            };
            assert_eq!(parameters[0].read_only, read_only);
            assert_eq!((parameters[0].id, parameters[0].value), (7, 0.25));
        }
    }

    #[test]
    fn a_bad_body_is_refused() {
        let too_long = (MAX_TEXT as u32 + 1).to_le_bytes();
        let too_many = (MAX_ITEMS as u32 + 1).to_le_bytes();
        for (kind, body) in [
            (104 + 2, &[1, 2, 3][..]),
            (102, &[0]),
            (103, &too_many),
            (103, &[1, 0, 0, 0]),
            (103, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
            (105, &read_only(2)[..]),
            (105, &read_only(0)[..44]),
            (107, &too_long),
            (107, &[2, 0, 0, 0, b'a']),
            (107, &[1, 0, 0, 0, 0xff]),
            (110, &[4, 0, 0, 0]),
            (110, &[0, 0, 0, 0]),
            (110, &[3, 0, 0, 0, 0]),
            (110, &[2, 0, 0, 0, 1, 0, 0, 0]),
        ] {
            let bytes = bytes(VERSION, kind, body.len() as u32, body);
            assert_eq!(Reply::from_bytes(&bytes), Err(BadMessage::BadBody));
        }
        let mode = [1, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0];
        let activate = bytes(VERSION, 3, 12, &mode);
        assert_eq!(Request::from_bytes(&activate), Err(BadMessage::BadBody));
        for body in [&too_many[..], &[1, 0, 0, 0, 7, 0, 0, 0, 0]] {
            let parameters = bytes(VERSION, 9, body.len() as u32, body);
            assert_eq!(Request::from_bytes(&parameters), Err(BadMessage::BadBody));
        }
    }

    #[test]
    fn a_message_over_a_limit_is_not_sent() {
        let text = |length| Reply::Failed("a".repeat(length)).to_bytes();
        assert!(text(MAX_TEXT).is_ok());
        assert_eq!(text(MAX_TEXT + 1), Err(BadMessage::TooLong));
        let state = |length| Request::LoadState(vec![0; length]).to_bytes();
        assert!(state(MAX_BODY).is_ok());
        assert_eq!(state(MAX_BODY + 1), Err(BadMessage::TooLong));
        let info = PluginInfo {
            id: String::new(),
            name: String::new(),
            instrument: true,
        };
        let plugins = |count| Reply::Plugins(vec![info.clone(); count]).to_bytes();
        assert!(plugins(MAX_ITEMS).is_ok());
        assert_eq!(plugins(MAX_ITEMS + 1), Err(BadMessage::TooLong));
        let parameters = |count| Request::SetParameters(vec![(1, 0.5); count]).to_bytes();
        assert!(parameters(MAX_ITEMS).is_ok());
        assert_eq!(parameters(MAX_ITEMS + 1), Err(BadMessage::TooLong));
    }

    proptest! {
        #[test]
        fn any_bytes_are_decoded_without_a_panic(
            kind in prop_oneof![0..14u16, 100..114u16, any::<u16>()],
            body in prop::collection::vec(any::<u8>(), 0..200),
            raw in prop::collection::vec(any::<u8>(), 0..200),
        ) {
            let framed = bytes(VERSION, kind, body.len() as u32, &body);
            for bytes in [framed, raw] {
                if let Ok(Some((request, used))) = Request::from_bytes(&bytes) {
                    prop_assert_eq!(&request.to_bytes().unwrap()[..], &bytes[..used]);
                }
                if let Ok(Some((reply, used))) = Reply::from_bytes(&bytes) {
                    prop_assert_eq!(&reply.to_bytes().unwrap()[..], &bytes[..used]);
                }
            }
        }
    }
}
