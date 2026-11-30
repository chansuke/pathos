//! The control channel: messages over a socket that the host inherits. It is
//! not the standard output, because plugins print there.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;

use rustix::event::PollFlags;

use crate::message::{BadMessage, Message};
use crate::wait::{Cancel, Deadline, set_nonblocking, wait};

/// How many bytes are read at once.
const CHUNK: usize = 1 << 16;

/// Why a message was not sent or received. After any of these but
/// [`NotSent`](Self::NotSent), the channel is of no use.
#[derive(Debug)]
pub enum ChannelError {
    /// The message is over a limit, so none of it was sent.
    NotSent(BadMessage),
    /// The other side sent bytes that are not a message.
    Bad(BadMessage),
    /// The other side closed the channel, which it also does when it exits.
    Closed,
    TimedOut,
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for ChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSent(error) | Self::Bad(error) => error.fmt(f),
            Self::Closed => write!(f, "the other process closed the channel"),
            Self::TimedOut => write!(f, "the other process did not answer in time"),
            Self::Cancelled => write!(f, "the wait for the other process was cancelled"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ChannelError {}

impl From<io::Error> for ChannelError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => Self::Closed,
            _ => Self::Io(error),
        }
    }
}

/// One end of the channel. A Rust program ignores `SIGPIPE`, so writing to a
/// closed channel is an error and does not end the process.
#[derive(Debug)]
pub struct Channel {
    socket: UnixStream,
    cancel: Option<Cancel>,
    /// What has arrived and is not a whole message.
    received: Vec<u8>,
}

impl Channel {
    pub fn new(socket: UnixStream) -> io::Result<Self> {
        Self::cancellable(socket, None)
    }

    /// The same, but once `cancel` is cancelled, nothing is sent or received
    /// any more, even if it needs no wait.
    pub(crate) fn cancellable(socket: UnixStream, cancel: Option<Cancel>) -> io::Result<Self> {
        set_nonblocking(&socket)?;
        Ok(Self {
            socket,
            cancel,
            received: Vec::new(),
        })
    }

    pub fn send(&mut self, message: &impl Message, deadline: Deadline) -> Result<(), ChannelError> {
        let bytes = message.to_bytes().map_err(ChannelError::NotSent)?;
        let mut left = &bytes[..];
        while !left.is_empty() {
            self.check_cancel()?;
            match self.socket.write(left) {
                Ok(count) => left = &left[count..],
                Err(error) => self.wait_after(error, PollFlags::OUT, deadline)?,
            }
        }
        Ok(())
    }

    /// The next message. With a deadline that has passed, it returns a
    /// message only if one has arrived.
    pub fn receive<M: Message>(&mut self, deadline: Deadline) -> Result<M, ChannelError> {
        loop {
            // This comes first, also after each read, so that no message is
            // returned that was sent after the cancel.
            self.check_cancel()?;
            if let Some((message, used)) =
                M::from_bytes(&self.received).map_err(ChannelError::Bad)?
            {
                self.received.drain(..used);
                return Ok(message);
            }
            let mut chunk = [0; CHUNK];
            match self.socket.read(&mut chunk) {
                Ok(0) => return Err(ChannelError::Closed),
                Ok(count) => self.received.extend(&chunk[..count]),
                Err(error) => self.wait_after(error, PollFlags::IN, deadline)?,
            }
        }
    }

    fn check_cancel(&self) -> Result<(), ChannelError> {
        match &self.cancel {
            Some(cancel) if cancel.is_cancelled()? => Err(ChannelError::Cancelled),
            _ => Ok(()),
        }
    }

    /// Waits until the socket is ready again, if that is what `error` says.
    fn wait_after(
        &self,
        error: io::Error,
        flags: PollFlags,
        deadline: Deadline,
    ) -> Result<(), ChannelError> {
        match error.kind() {
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => {
                let socket = (self.socket.as_fd(), flags);
                let ready = if let Some(cancel) = &self.cancel {
                    // A cancel can be read, also in a wait to write.
                    match wait([(cancel.as_fd(), PollFlags::IN), socket], deadline)? {
                        Some(0) => return Err(ChannelError::Cancelled),
                        ready => ready,
                    }
                } else {
                    wait([socket], deadline)?
                };
                ready.map(|_| ()).ok_or(ChannelError::TimedOut)
            }
            _ => Err(error.into()),
        }
    }
}

impl TryFrom<OwnedFd> for Channel {
    type Error = io::Error;

    fn try_from(socket: OwnedFd) -> io::Result<Self> {
        Self::new(socket.into())
    }
}

impl AsFd for Channel {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::message::{MAX_TEXT, Reply, Request};

    fn soon() -> Deadline {
        Deadline::after(Duration::from_millis(20))
    }

    fn late() -> Deadline {
        Deadline::after(Duration::from_secs(30))
    }

    /// A channel and the plain socket at its other end.
    fn pair() -> (Channel, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        (Channel::new(ours).unwrap(), theirs)
    }

    #[test]
    fn a_message_larger_than_the_socket_holds_arrives_whole() {
        let (mut app, host) = pair();
        let state = Request::LoadState((0..3_000_000).map(|byte: u32| byte as u8).collect());
        let expected = state.clone();
        let receives = thread::spawn(move || {
            let mut host = Channel::new(host).unwrap();
            let first: Request = host.receive(late()).unwrap();
            let second: Request = host.receive(late()).unwrap();
            (first, second)
        });
        app.send(&state, late()).unwrap();
        app.send(&Request::Latency, late()).unwrap();
        assert_eq!(receives.join().unwrap(), (expected, Request::Latency));
    }

    #[test]
    fn a_message_that_arrives_in_parts_is_received_once_it_is_whole() {
        let (mut app, mut host) = pair();
        let bytes = Reply::Latency(64).to_bytes().unwrap();
        let (first, second) = bytes.split_at(5);
        host.write_all(first).unwrap();
        let early = app.receive::<Reply>(soon());
        assert!(matches!(early, Err(ChannelError::TimedOut)), "{early:?}");
        host.write_all(second).unwrap();
        host.write_all(&Reply::Done.to_bytes().unwrap()).unwrap();
        let passed = Deadline::after(Duration::ZERO);
        assert_eq!(
            app.receive::<Reply>(passed).unwrap(),
            Reply::Latency(64),
            "what has arrived needs no wait"
        );
        assert_eq!(app.receive::<Reply>(passed).unwrap(), Reply::Done);
    }

    #[test]
    fn sending_to_a_process_that_does_not_read_ends_at_the_deadline() {
        let (mut app, _host) = pair();
        let sent = app.send(&Request::LoadState(vec![0; 8 << 20]), soon());
        assert!(matches!(sent, Err(ChannelError::TimedOut)), "{sent:?}");
    }

    fn cancellable_pair() -> (Channel, UnixStream, Cancel) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let cancel = Cancel::new().unwrap();
        let channel = Channel::cancellable(ours, Some(cancel.clone())).unwrap();
        (channel, theirs, cancel)
    }

    #[test]
    fn a_cancel_stops_what_needs_no_wait() {
        let (mut app, mut host, cancel) = cancellable_pair();
        host.write_all(&Reply::Done.to_bytes().unwrap()).unwrap();
        host.write_all(&Reply::Done.to_bytes().unwrap()).unwrap();
        assert_eq!(app.receive::<Reply>(late()).unwrap(), Reply::Done);
        app.send(&Request::Latency, late()).unwrap();
        cancel.cancel();
        // The second message has been read from the socket.
        let received = app.receive::<Reply>(late());
        assert!(matches!(received, Err(ChannelError::Cancelled)));
        let sent = app.send(&Request::Latency, late());
        assert!(matches!(sent, Err(ChannelError::Cancelled)), "{sent:?}");
    }

    /// The wait itself ends, so a cancel that comes during one is found.
    #[test]
    fn a_cancel_wakes_a_wait_to_read_and_a_wait_to_write() {
        let (mut app, _host, cancel) = cancellable_pair();
        let full = app.send(&Request::LoadState(vec![0; 8 << 20]), soon());
        assert!(matches!(full, Err(ChannelError::TimedOut)), "{full:?}");
        cancel.cancel();
        for flags in [PollFlags::IN, PollFlags::OUT] {
            let would_block = io::ErrorKind::WouldBlock.into();
            let waited = app.wait_after(would_block, flags, late());
            assert!(
                matches!(waited, Err(ChannelError::Cancelled)),
                "{flags:?}: {waited:?}"
            );
        }
    }

    #[test]
    fn a_closed_channel_and_bad_bytes_are_errors() {
        let (mut app, host) = pair();
        drop(host);
        let received = app.receive::<Reply>(late());
        assert!(
            matches!(received, Err(ChannelError::Closed)),
            "{received:?}"
        );
        let sent = app.send(&Request::Latency, late());
        assert!(matches!(sent, Err(ChannelError::Closed)), "{sent:?}");

        let (mut app, mut host) = pair();
        host.write_all(b"a plugin prints").unwrap();
        let received = app.receive::<Reply>(late());
        assert!(
            matches!(received, Err(ChannelError::Bad(_))),
            "{received:?}"
        );
    }

    #[test]
    fn a_message_over_a_limit_leaves_the_channel_usable() {
        let (mut app, host) = pair();
        let mut host = Channel::new(host).unwrap();
        let long = app.send(&Reply::Failed("a".repeat(MAX_TEXT + 1)), late());
        assert!(matches!(long, Err(ChannelError::NotSent(_))), "{long:?}");
        app.send(&Reply::Done, late()).unwrap();
        assert_eq!(host.receive::<Reply>(late()).unwrap(), Reply::Done);
    }

    #[test]
    fn every_error_says_what_happened() {
        let texts = [
            (ChannelError::NotSent(BadMessage::TooLong), "too long"),
            (ChannelError::Bad(BadMessage::BadBody), "not valid"),
            (ChannelError::Bad(BadMessage::Version(9)), "version 9"),
            (ChannelError::Bad(BadMessage::UnknownKind(99)), "kind 99"),
            (ChannelError::Closed, "closed"),
            (ChannelError::TimedOut, "in time"),
            (ChannelError::Cancelled, "cancelled"),
            (ChannelError::Io(io::Error::other("no disk")), "no disk"),
        ];
        for (error, part) in texts {
            assert!(error.to_string().contains(part), "{error}");
        }
    }
}
