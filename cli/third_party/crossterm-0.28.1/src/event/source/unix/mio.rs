use std::{collections::VecDeque, io, time::Duration};

use mio::{unix::SourceFd, Events, Interest, Poll, Token};
use rustix::{
    event::{poll, PollFd, PollFlags},
    fd::BorrowedFd,
};
use signal_hook_mio::v1_0::Signals;

#[cfg(feature = "event-stream")]
use crate::event::sys::Waker;
use crate::event::{
    source::EventSource, sys::unix::parse::parse_event, timeout::PollTimeout, Event, InternalEvent,
};
use crate::terminal::sys::file_descriptor::{tty_fd, FileDesc};

// Tokens to identify file descriptor
const TTY_TOKEN: Token = Token(0);
const SIGNAL_TOKEN: Token = Token(1);
#[cfg(feature = "event-stream")]
const WAKE_TOKEN: Token = Token(2);

// I (@zrzka) wasn't able to read more than 1_022 bytes when testing
// reading on macOS/Linux -> we don't need bigger buffer and 1k of bytes
// is enough.
const TTY_BUFFER_SIZE: usize = 1_024;
// Bounded work, not a wait: a zero-time poll can assemble a complete
// buffered multi-chunk event without spinning on an incomplete one.
const ZERO_POLL_READS: usize = 4;

struct TtyEnd {
    kind: io::ErrorKind,
    errno: Option<i32>,
}
impl TtyEnd {
    fn new(error: io::Error) -> Self {
        Self {
            kind: error.kind(),
            errno: error.raw_os_error(),
        }
    }
    fn error(&self) -> io::Error {
        self.errno.map_or_else(
            || io::Error::new(self.kind, "terminal input closed"),
            io::Error::from_raw_os_error,
        )
    }
}

pub(crate) struct UnixInternalEventSource {
    poll: Poll,
    events: Events,
    ready: VecDeque<Token>,
    tty_pending: bool,
    tty_hup: bool,
    tty_end: Option<TtyEnd>,
    parser: Parser,
    tty_buffer: [u8; TTY_BUFFER_SIZE],
    tty_fd: FileDesc<'static>,
    signals: Signals,
    #[cfg(feature = "event-stream")]
    waker: Waker,
}

impl UnixInternalEventSource {
    pub fn new() -> io::Result<Self> {
        UnixInternalEventSource::from_file_descriptor(tty_fd()?)
    }

    pub(crate) fn from_file_descriptor(input_fd: FileDesc<'static>) -> io::Result<Self> {
        let poll = Poll::new()?;
        let registry = poll.registry();

        let tty_raw_fd = input_fd.raw_fd();
        let mut tty_ev = SourceFd(&tty_raw_fd);
        registry.register(&mut tty_ev, TTY_TOKEN, Interest::READABLE)?;

        let mut signals = Signals::new([signal_hook::consts::SIGWINCH])?;
        registry.register(&mut signals, SIGNAL_TOKEN, Interest::READABLE)?;

        #[cfg(feature = "event-stream")]
        let waker = Waker::new(registry, WAKE_TOKEN)?;

        Ok(UnixInternalEventSource {
            poll,
            events: Events::with_capacity(3),
            ready: VecDeque::with_capacity(3),
            tty_pending: false,
            tty_hup: false,
            tty_end: None,
            parser: Parser::default(),
            tty_buffer: [0u8; TTY_BUFFER_SIZE],
            tty_fd: input_fd,
            signals,
            #[cfg(feature = "event-stream")]
            waker,
        })
    }

    fn tty_flags(&self) -> io::Result<PollFlags> {
        // Input may be borrowed, blocking stdin. A deferred edge or previous
        // chunk alone does not justify another blocking read. Crossterm owns
        // reads while this source is active; concurrent users of fd0 are not
        // coordinated by this check.
        // SAFETY: self.tty_fd holds this fd through the call.
        let fd = unsafe { BorrowedFd::borrow_raw(self.tty_fd.raw_fd()) };
        let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
        poll(&mut fds, 0)?;
        Ok(fds[0].revents())
    }

    fn finish_tty(&mut self, error: io::Error) {
        self.tty_pending = false;
        self.tty_end = Some(TtyEnd::new(error));
    }
}

impl EventSource for UnixInternalEventSource {
    fn clean_input_boundary(&self) -> bool {
        self.ready.is_empty() && !self.tty_pending && !self.tty_hup && self.tty_end.is_none() && self.parser.buffer.is_empty()
            && self.parser.internal_events.is_empty()
            && super::terminal_input_empty(self.tty_fd.raw_fd())
    }


    fn try_read(&mut self, timeout: Option<Duration>) -> io::Result<Option<InternalEvent>> {
        if let Some(event) = self.parser.next() {
            return Ok(Some(event));
        }

        let zero_poll = timeout == Some(Duration::ZERO);
        let mut reads = 0;
        let timeout = PollTimeout::new(timeout);
        loop {
            if self.ready.is_empty() {
                // Check for fresh signal/wake tokens before resuming a hot
                // tty. More unread bytes need not cause another edge.
                let wait = if self.tty_pending || self.tty_end.is_some() {
                    Some(Duration::ZERO)
                } else {
                    timeout.leftover()
                };
                match self.poll.poll(&mut self.events, wait) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        if timeout.elapsed() {
                            return Ok(None);
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                    Ok(()) => (),
                }
                for event in &self.events {
                    if event.token() == TTY_TOKEN {
                        if self.tty_end.is_some() {
                            continue;
                        }
                        self.tty_hup |= event.is_read_closed();
                    }
                    self.ready.push_back(event.token());
                }
                if self.tty_pending && !self.ready.contains(&TTY_TOKEN) {
                    self.ready.push_back(TTY_TOKEN);
                }
                if self.ready.is_empty() {
                    return self
                        .tty_end
                        .as_ref()
                        .map_or(Ok(None), |error| Err(error.error()));
                }
            }
            while let Some(token) = self.ready.pop_front() {
                match token {
                    TTY_TOKEN if self.tty_end.is_some() => (),
                    TTY_TOKEN => {
                        self.tty_pending = false;
                        let flags = match self.tty_flags() {
                            Ok(flags) => flags,
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                                self.ready.push_front(TTY_TOKEN);
                                if timeout.elapsed() {
                                    return Ok(None);
                                }
                                continue;
                            }
                            Err(e) => return Err(e),
                        };
                        self.tty_hup |= flags.contains(PollFlags::HUP);
                        if flags.contains(PollFlags::NVAL) {
                            self.finish_tty(rustix::io::Errno::BADF.into());
                            continue;
                        }
                        if !flags.contains(PollFlags::IN) {
                            if self.tty_hup {
                                self.finish_tty(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "terminal input closed",
                                ));
                            } else if flags.contains(PollFlags::ERR) {
                                return Err(rustix::io::Errno::IO.into());
                            }
                            continue;
                        }
                        reads += 1;
                        match self.tty_fd.read(&mut self.tty_buffer) {
                            Ok(0) => {
                                // A canonical VEOF may produce a zero-length
                                // read on a live tty. Only HUP ends the source.
                                if self.tty_hup {
                                    self.finish_tty(io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "terminal input closed",
                                    ));
                                } else {
                                    self.tty_pending = true;
                                }
                            }
                            Ok(count) => {
                                self.tty_pending = true;
                                self.parser
                                    .advance(&self.tty_buffer[..count], count == TTY_BUFFER_SIZE);
                                if let Some(event) = self.parser.next() {
                                    return Ok(Some(event));
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                                self.tty_pending = true
                            }
                            Err(e) if self.tty_hup => self.finish_tty(e),
                            Err(e) => return Err(e),
                        }
                    }
                    SIGNAL_TOKEN => {
                        if self.signals.pending().next() == Some(signal_hook::consts::SIGWINCH) {
                            // TODO Should we remove tput?
                            //
                            // This can take a really long time, because terminal::size can
                            // launch new process (tput) and then it parses its output. It's
                            // not a really long time from the absolute time point of view, but
                            // it's a really long time from the mio, async-std/tokio executor, ...
                            // point of view.
                            let new_size = crate::terminal::size()?;
                            return Ok(Some(InternalEvent::Event(Event::Resize(
                                new_size.0, new_size.1,
                            ))));
                        }
                    }
                    #[cfg(feature = "event-stream")]
                    WAKE_TOKEN => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "Poll operation was woken up by `Waker::wake`",
                        ));
                    }
                    _ => unreachable!("Synchronize Evented handle registration & token handling"),
                }
            }

            // Processing above can take some time, check if timeout expired
            if let Some(error) = &self.tty_end {
                return Err(error.error());
            }
            if timeout.elapsed() && !(zero_poll && self.tty_pending && reads < ZERO_POLL_READS) {
                return Ok(None);
            }
        }
    }

    #[cfg(feature = "event-stream")]
    fn is_permanently_closed(&self) -> bool {
        self.tty_end.is_some()
    }

    #[cfg(feature = "event-stream")]
    fn waker(&self) -> Waker {
        self.waker.clone()
    }
}

//
// Following `Parser` structure exists for two reasons:
//
//  * mimic anes Parser interface
//  * move the advancing, parsing, ... stuff out of the `try_read` method
//
#[derive(Debug)]
struct Parser {
    buffer: Vec<u8>,
    internal_events: VecDeque<InternalEvent>,
}

impl Default for Parser {
    fn default() -> Self {
        Parser {
            // This buffer is used for -> 1 <- ANSI escape sequence. Are we
            // aware of any ANSI escape sequence that is bigger? Can we make
            // it smaller?
            //
            // Probably not worth spending more time on this as "there's a plan"
            // to use the anes crate parser.
            buffer: Vec::with_capacity(256),
            // TTY_BUFFER_SIZE is 1_024 bytes. How many ANSI escape sequences can
            // fit? What is an average sequence length? Let's guess here
            // and say that the average ANSI escape sequence length is 8 bytes. Thus
            // the buffer size should be 1024/8=128 to avoid additional allocations
            // when processing large amounts of data.
            //
            // There's no need to make it bigger, because when you look at the `try_read`
            // method implementation, all events are consumed before the next TTY_BUFFER
            // is processed -> events pushed.
            internal_events: VecDeque::with_capacity(128),
        }
    }
}

impl Parser {
    fn advance(&mut self, buffer: &[u8], more: bool) {
        for (idx, byte) in buffer.iter().enumerate() {
            let more = idx + 1 < buffer.len() || more;

            self.buffer.push(*byte);

            match parse_event(&self.buffer, more) {
                Ok(Some(ie)) => {
                    self.internal_events.push_back(ie);
                    self.buffer.clear();
                }
                Ok(None) => {
                    // Event can't be parsed, because we don't have enough bytes for
                    // the current sequence. Keep the buffer and process next bytes.
                }
                Err(_) => {
                    // Event can't be parsed (not enough parameters, parameter is not a number, ...).
                    // Clear the buffer and continue with another sequence.
                    self.buffer.clear();
                }
            }
        }
    }
}

impl Iterator for Parser {
    type Item = InternalEvent;

    fn next(&mut self) -> Option<Self::Item> {
        self.internal_events.pop_front()
    }
}
