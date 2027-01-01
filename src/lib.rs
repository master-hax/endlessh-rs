use std::borrow::Cow;
use std::fmt::Display;
use std::time::{Duration, Instant};

use mio::{event, Poll, Token};
use std::collections::VecDeque;
use std::fmt::Formatter;
use std::io::{ErrorKind, Write};

/// like `println!`, but ignores errors instead of panicking when stdout is closed
#[doc(hidden)]
#[macro_export]
macro_rules! log_stdout {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// like `eprintln!`, but ignores errors instead of panicking when stderr is closed
#[doc(hidden)]
#[macro_export]
macro_rules! log_stderr {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod listener;
use listener::{is_retryable_accept_error, Listeners};
pub use listener::{AnyListener, HostDescription, MioListener, MioStream, MAX_LISTENERS};

#[cfg(feature = "metrics")]
pub mod metrics;

#[cfg(unix)]
pub mod signals;

const SSH_LINE_BUFFER_SIZE: usize = 256;
/// clients due within 1/n of the message delay are sent to in the same wakeup
const SSH_GROUPING_WINDOW_DIVISOR: u32 = 10;

struct LogTimestamp(jiff::Timestamp);

impl Display for LogTimestamp {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.3}", self.0)
    }
}

fn log_timestamp() -> LogTimestamp {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let duration = jiff::SignedDuration::new(
        since_epoch.as_secs() as i64,
        since_epoch.subsec_nanos() as i32,
    );
    LogTimestamp(jiff::Timestamp::from_duration(duration).unwrap_or(jiff::Timestamp::UNIX_EPOCH))
}

pub enum NewLine {
    LF,
    #[allow(dead_code)]
    CRLF,
}

impl NewLine {
    fn get_data(&self) -> &[u8] {
        match self {
            NewLine::LF => b"\n",
            NewLine::CRLF => b"\r\n",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verbosity {
    Quiet,
    Info,
}

impl From<u8> for Verbosity {
    fn from(count: u8) -> Self {
        match count {
            0 => Verbosity::Quiet,
            _ => Verbosity::Info,
        }
    }
}

#[derive(Debug)]
pub enum EndlesshFatalError {
    InvalidOptions(Cow<'static, str>),
    Io(std::io::Error),
}

impl Display for EndlesshFatalError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            EndlesshFatalError::InvalidOptions(msg) => write!(f, "{msg}"),
            EndlesshFatalError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EndlesshFatalError {}

impl From<std::io::Error> for EndlesshFatalError {
    fn from(e: std::io::Error) -> Self {
        EndlesshFatalError::Io(e)
    }
}

pub struct EndlesshOptions {
    pub max_clients: usize,
    pub banner_line_length: usize,
    pub message_delay: Duration,
    pub newline: NewLine,
}

impl Default for EndlesshOptions {
    fn default() -> Self {
        EndlesshOptions {
            max_clients: 4096,
            banner_line_length: 32,
            message_delay: Duration::from_secs(10),
            newline: NewLine::LF,
        }
    }
}

pub struct EndlesshStats {
    pub last_known_time: Instant,
    pub connections_opened: usize,
    pub connections_closed: usize,
    pub bytes_generated: usize,
    pub bytes_sent: usize,
    pub trapped_time: Duration,
}

impl Default for EndlesshStats {
    fn default() -> Self {
        Self {
            last_known_time: Instant::now(),
            trapped_time: Duration::ZERO,
            connections_opened: 0,
            connections_closed: 0,
            bytes_generated: 0,
            bytes_sent: 0,
        }
    }
}

pub struct PlainTextStats<'a> {
    pub uptime: Duration,
    pub ssh: &'a EndlesshStats,
    #[cfg(feature = "metrics")]
    pub metrics: metrics::MetricsStats,
}

impl Display for PlainTextStats<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            concat!(
                "endlessh_uptime_seconds: {}\n",
                "endlessh_ssh_trapped_time_seconds: {}\n",
                "endlessh_ssh_connections_opened: {}\n",
                "endlessh_ssh_connections_closed: {}\n",
                "endlessh_ssh_bytes_generated: {}\n",
                "endlessh_ssh_bytes_sent: {}\n",
            ),
            self.uptime.as_secs(),
            self.ssh.trapped_time.as_secs(),
            self.ssh.connections_opened,
            self.ssh.connections_closed,
            self.ssh.bytes_generated,
            self.ssh.bytes_sent,
        )?;
        #[cfg(feature = "metrics")]
        write!(
            f,
            concat!(
                "endlessh_metrics_connections_opened: {}\n",
                "endlessh_metrics_connections_closed: {}\n",
                "endlessh_metrics_requests_served: {}\n",
                "endlessh_metrics_bytes_received: {}\n",
                "endlessh_metrics_bytes_sent: {}\n",
            ),
            self.metrics.connections_opened,
            self.metrics.connections_closed,
            self.metrics.requests_served,
            self.metrics.bytes_received,
            self.metrics.bytes_sent,
        )?;
        Ok(())
    }
}

pub struct EndlesshServer<Listener: MioListener> {
    listeners: Listeners<Listener>,
    line_buffer: [u8; SSH_LINE_BUFFER_SIZE],
    connections: VecDeque<EndlesshConnection<Listener::Stream>>,
    stats: EndlesshStats,
    options: EndlesshOptions,
    verbosity: Verbosity,
}

struct EndlesshConnection<Stream: MioStream> {
    stream: Stream,
    connected_time: Instant,
    last_send_time: Option<Instant>,
    bytes_sent: usize,
}

impl<Listener: MioListener> EndlesshServer<Listener> {
    /// Creates an [`EndlesshServer`] that accepts ssh connections on all `listeners`.
    ///
    /// Listeners are registered with consecutive tokens, starting at `first_listener_token`.
    pub fn new(
        options: EndlesshOptions,
        listeners: impl IntoIterator<Item = Listener>,
        first_listener_token: Token,
        poll: &Poll,
        verbosity: Verbosity,
    ) -> Result<Self, EndlesshFatalError> {
        let newline_len = options.newline.get_data().len();
        if options.banner_line_length + newline_len > SSH_LINE_BUFFER_SIZE {
            return Err(EndlesshFatalError::InvalidOptions(Cow::Owned(format!(
                "banner_line_length must be at most {}",
                SSH_LINE_BUFFER_SIZE - newline_len
            ))));
        }
        let mut line_buffer = [0_u8; SSH_LINE_BUFFER_SIZE];
        line_buffer[options.banner_line_length..options.banner_line_length + newline_len]
            .copy_from_slice(options.newline.get_data());
        let connections = VecDeque::with_capacity(options.max_clients);

        Ok(EndlesshServer {
            listeners: Listeners::register(listeners, first_listener_token, poll)?,
            line_buffer,
            connections,
            stats: EndlesshStats::default(),
            options,
            verbosity,
        })
    }

    /// Returns `true` if the event was handled, otherwise `false`.
    pub fn try_handle_event(&mut self, event: &event::Event, now: &Instant) -> bool {
        assert!(*now >= self.stats.last_known_time, "time went backwards!");
        self.stats.last_known_time = *now;
        if let Some(state) = self.listeners.get_mut(event.token()) {
            state.accept_available = true;
            self.accept_new_connections(now);
            true
        } else {
            false
        }
    }

    pub fn handle_wakeup(&mut self, now: &Instant) -> Option<Duration> {
        assert!(*now >= self.stats.last_known_time, "time went backwards!");
        self.stats.last_known_time = *now;
        let mut generated_line = false;
        // visit at most one connection per queued slot, so re-queued/new connections can't loop forever
        let mut remaining = self.connections.len();
        while remaining > 0 {
            remaining -= 1;
            let Some(connection) = self.connections.pop_front() else {
                break;
            };
            let send_or_wait: Option<Duration> = match connection.last_send_time {
                None => {
                    // connection has never received a line - send immediately
                    None
                }
                Some(last_send) => {
                    // connection has received a line before - send if the message window has elapsed.
                    // if already sending, include clients due soon to group them into fewer wakeups
                    let grouping_window = if generated_line {
                        self.options.message_delay / SSH_GROUPING_WINDOW_DIVISOR
                    } else {
                        Duration::ZERO
                    };
                    (last_send + self.options.message_delay)
                        .checked_duration_since(*now)
                        .filter(|wait| *wait > grouping_window)
                }
            };

            match send_or_wait {
                None => {
                    if !generated_line {
                        Self::rand_line(&mut self.line_buffer[..self.options.banner_line_length]);
                        self.stats.bytes_generated += self.options.banner_line_length;
                        generated_line = true;
                    }
                    match self.send_line(connection, now) {
                        Some(c) => self.connections.push_back(c),
                        None => {
                            // drop the connection
                            self.stats.connections_closed += 1;
                            self.accept_new_connections(now);
                        }
                    }
                }
                Some(need_to_wait) => {
                    self.connections.push_front(connection);
                    return Some(need_to_wait);
                }
            }
        }
        // the front connection is always due first
        self.connections.front().map(|c| match c.last_send_time {
            None => Duration::ZERO,
            Some(last_send) => {
                (last_send + self.options.message_delay).saturating_duration_since(*now)
            }
        })
    }

    pub fn stats(&mut self) -> &EndlesshStats {
        &self.stats
    }

    fn accept_new_connections(&mut self, now: &Instant) {
        // round robin so a busy listener can't starve the others
        let mut accept_misses = 0;
        while accept_misses < self.listeners.len()
            && self.connections.len() < self.options.max_clients
        {
            let state = self.listeners.next_to_accept_mut();
            if state.accept_available {
                match state.listener.accept_stream() {
                    Ok(stream) => {
                        stream.shrink_receive_buffer();
                        if self.verbosity >= Verbosity::Info {
                            log_stdout!(
                                "{} ACCEPT host={}{}{} n={}/{}",
                                log_timestamp(),
                                stream.host_description(),
                                stream
                                    .port()
                                    .map(|port| format!(" port={port}"))
                                    .unwrap_or_default(),
                                stream
                                    .raw_fd()
                                    .map(|fd| format!(" fd={fd}"))
                                    .unwrap_or_default(),
                                self.connections.len() + 1,
                                self.options.max_clients
                            );
                        }
                        // push to the front so this connection is visited next, not stuck
                        // behind already-queued connections that aren't due for a while
                        self.connections.push_front(EndlesshConnection {
                            stream,
                            connected_time: *now,
                            last_send_time: None,
                            bytes_sent: 0,
                        });
                        self.stats.connections_opened += 1;
                        accept_misses = 0;
                        self.listeners.advance();
                        continue;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        state.accept_available = false;
                    }
                    Err(e) if is_retryable_accept_error(&e) => continue,
                    Err(e) => {
                        log_stderr!("failed to accept ssh connection: {}", e);
                    }
                };
            }
            accept_misses += 1;
            self.listeners.advance();
        }
    }

    // the SSH client will try to parse lines starting with "SSH-", ending the banner
    // the "alphanumeric" distribution never generates '-' so should not be a problem
    // see https://datatracker.ietf.org/doc/html/rfc4253#section-4.2 for more
    fn rand_line(buffer: &mut [u8]) {
        for element in buffer.iter_mut() {
            *element = fastrand::alphanumeric() as u8;
        }
    }

    fn send_line(
        &mut self,
        mut connection: EndlesshConnection<Listener::Stream>,
        now: &Instant,
    ) -> Option<EndlesshConnection<Listener::Stream>> {
        self.stats.trapped_time += now.duration_since(
            connection
                .last_send_time
                .unwrap_or(connection.connected_time),
        );
        match connection.stream.write(
            &self.line_buffer
                [..self.options.banner_line_length + self.options.newline.get_data().len()],
        ) {
            Ok(0) => {
                // connection closed, goodbye 👋
                self.log_close(&connection, now);
                None
            }
            Ok(n) => {
                // send (at least partially) succeeded
                self.stats.bytes_sent += n;
                connection.bytes_sent += n;
                connection.last_send_time = Some(*now);
                Some(connection)
            }
            Err(ref err) if err.kind() == ErrorKind::WouldBlock => {
                // avoid busy-loop when all connections are blocked
                connection.last_send_time = Some(*now);
                Some(connection)
            }
            Err(_e) => {
                // 🤷 goodbye 👋
                self.log_close(&connection, now);
                None
            }
        }
    }

    fn log_close(&self, connection: &EndlesshConnection<Listener::Stream>, now: &Instant) {
        if self.verbosity >= Verbosity::Info {
            log_stdout!(
                "{} CLOSE host={}{}{} time={:.3} bytes={}",
                log_timestamp(),
                connection.stream.host_description(),
                connection
                    .stream
                    .port()
                    .map(|port| format!(" port={port}"))
                    .unwrap_or_default(),
                connection
                    .stream
                    .raw_fd()
                    .map(|fd| format!(" fd={fd}"))
                    .unwrap_or_default(),
                now.duration_since(connection.connected_time).as_secs_f64(),
                connection.bytes_sent
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mio::{Interest, Registry};

    #[derive(Clone)]
    struct BlockedStream {
        write_attempts: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl std::io::Read for BlockedStream {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    impl Write for BlockedStream {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            self.write_attempts.set(self.write_attempts.get() + 1);
            Err(std::io::Error::from(ErrorKind::WouldBlock))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl event::Source for BlockedStream {
        fn register(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn reregister(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn deregister(&mut self, _r: &Registry) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl MioStream for BlockedStream {
        fn host_description(&self) -> HostDescription {
            HostDescription::Unknown
        }
    }

    struct NoAcceptListener;

    impl event::Source for NoAcceptListener {
        fn register(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn reregister(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn deregister(&mut self, _r: &Registry) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl MioListener for NoAcceptListener {
        type Stream = BlockedStream;
        fn accept_stream(&self) -> std::io::Result<BlockedStream> {
            Err(std::io::Error::from(ErrorKind::WouldBlock))
        }
    }

    // once a connection's write returns WouldBlock, it must not be retried again until
    // message_delay elapses - retrying on every wakeup while blocked is the busy loop
    #[test]
    fn blocked_write_is_not_retried_before_message_delay() {
        let poll = Poll::new().unwrap();
        let message_delay = Duration::from_secs(10);
        let mut server = EndlesshServer::new(
            EndlesshOptions {
                message_delay,
                ..Default::default()
            },
            [NoAcceptListener],
            Token(0),
            &poll,
            Verbosity::Quiet,
        )
        .unwrap();

        let write_attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let now = Instant::now();
        for _ in 0..5 {
            server.connections.push_back(EndlesshConnection {
                stream: BlockedStream {
                    write_attempts: write_attempts.clone(),
                },
                connected_time: now,
                last_send_time: None,
                bytes_sent: 0,
            });
        }

        // first wakeup attempts to send to every connection, all of which block
        server.handle_wakeup(&now);
        assert_eq!(write_attempts.get(), 5);

        // a wakeup before message_delay has elapsed must not retry any blocked write
        server.handle_wakeup(&(now + message_delay - Duration::from_millis(1)));
        assert_eq!(write_attempts.get(), 5);

        // once message_delay has elapsed, the blocked connections are retried
        server.handle_wakeup(&(now + message_delay + Duration::from_millis(1)));
        assert_eq!(write_attempts.get(), 10);
    }

    pub(crate) struct HardErrorStream;

    impl std::io::Read for HardErrorStream {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    impl Write for HardErrorStream {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("connection reset"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl event::Source for HardErrorStream {
        fn register(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn reregister(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn deregister(&mut self, _r: &Registry) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl MioStream for HardErrorStream {
        fn host_description(&self) -> HostDescription {
            HostDescription::Unknown
        }
    }

    // a listener with an endless accept backlog, so a dropped connection is always
    // immediately replaced with a fresh, ready-to-send one
    #[derive(Default)]
    pub(crate) struct InfiniteAcceptListener {
        pub(crate) accepted: std::cell::Cell<usize>,
    }

    impl event::Source for InfiniteAcceptListener {
        fn register(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn reregister(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn deregister(&mut self, _r: &Registry) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl MioListener for InfiniteAcceptListener {
        type Stream = HardErrorStream;
        fn accept_stream(&self) -> std::io::Result<HardErrorStream> {
            self.accepted.set(self.accepted.get() + 1);
            Ok(HardErrorStream)
        }
    }

    // a connection that keeps getting dropped and replaced must not be revisited
    // within the same wakeup - only connections queued at the start may be visited
    #[test]
    fn dropped_connections_replaced_mid_wakeup_are_not_revisited() {
        let poll = Poll::new().unwrap();
        let max_clients = 50;
        let mut server = EndlesshServer::new(
            EndlesshOptions {
                max_clients,
                ..Default::default()
            },
            [InfiniteAcceptListener::default()],
            Token(0),
            &poll,
            Verbosity::Quiet,
        )
        .unwrap();
        server.listeners.get_mut(Token(0)).unwrap().accept_available = true;

        let now = Instant::now();
        for _ in 0..5 {
            server.connections.push_back(EndlesshConnection {
                stream: HardErrorStream,
                connected_time: now,
                last_send_time: None,
                bytes_sent: 0,
            });
        }

        server.handle_wakeup(&now);

        // only the 5 connections queued at the start of the wakeup were visited and
        // dropped, even though each drop was immediately backfilled from the backlog
        assert_eq!(server.stats.connections_closed, 5);
        assert_eq!(server.connections.len(), max_clients);
    }

    // a stream that is either already closed (write returns Ok(0)) or records how
    // many times it has been written to - used so the originally-queued connection
    // and its fresh replacement can share one EndlesshServer's Stream type
    pub(crate) enum TestStream {
        Closed,
        Blocked,
        Recording(std::rc::Rc<std::cell::Cell<usize>>),
        // sent some data, then disconnected
        #[cfg(feature = "metrics")]
        SentThenClosed(&'static [u8]),
    }

    impl std::io::Read for TestStream {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            match self {
                #[cfg(feature = "metrics")]
                TestStream::SentThenClosed(data) => data.read(_buf),
                _ => Ok(0),
            }
        }
    }

    impl Write for TestStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            match self {
                TestStream::Closed => Ok(0),
                #[cfg(feature = "metrics")]
                TestStream::SentThenClosed(_) => Ok(0),
                TestStream::Blocked => Err(std::io::Error::from(ErrorKind::WouldBlock)),
                TestStream::Recording(write_count) => {
                    write_count.set(write_count.get() + 1);
                    Ok(buf.len())
                }
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl event::Source for TestStream {
        fn register(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn reregister(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn deregister(&mut self, _r: &Registry) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl MioStream for TestStream {
        fn host_description(&self) -> HostDescription {
            HostDescription::Unknown
        }
    }

    // a listener that hands out exactly one fresh connection, then blocks
    // if `error` is set, the first accept fails with it instead
    #[derive(Default)]
    pub(crate) struct OneShotListener {
        pub(crate) error: std::cell::Cell<Option<ErrorKind>>,
        pub(crate) stream: std::cell::RefCell<Option<TestStream>>,
    }

    impl event::Source for OneShotListener {
        fn register(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn reregister(&mut self, _r: &Registry, _t: Token, _i: Interest) -> std::io::Result<()> {
            Ok(())
        }
        fn deregister(&mut self, _r: &Registry) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl MioListener for OneShotListener {
        type Stream = TestStream;
        fn accept_stream(&self) -> std::io::Result<TestStream> {
            if let Some(error) = self.error.take() {
                return Err(std::io::Error::from(error));
            }
            self.stream
                .borrow_mut()
                .take()
                .ok_or_else(|| std::io::Error::from(ErrorKind::WouldBlock))
        }
    }

    // when a connection closes and is immediately backfilled from the listener during
    // the same wakeup, the fresh replacement must not have to wait a full message_delay
    // for its first banner line - it was never sent to, unlike the connections that
    // triggered the original busy-loop fix
    #[test]
    fn backfilled_connection_is_sent_without_waiting_full_message_delay() {
        let poll = Poll::new().unwrap();
        let message_delay = Duration::from_secs(10);
        let write_count = std::rc::Rc::new(std::cell::Cell::new(0));
        let listener = OneShotListener {
            stream: std::cell::RefCell::new(Some(TestStream::Recording(write_count.clone()))),
            ..Default::default()
        };
        let mut server = EndlesshServer::new(
            EndlesshOptions {
                message_delay,
                ..Default::default()
            },
            [listener],
            Token(0),
            &poll,
            Verbosity::Quiet,
        )
        .unwrap();
        server.listeners.get_mut(Token(0)).unwrap().accept_available = true;

        let now = Instant::now();
        server.connections.push_back(EndlesshConnection {
            stream: TestStream::Closed,
            connected_time: now,
            last_send_time: None,
            bytes_sent: 0,
        });

        // the only queued connection closes immediately and is backfilled by a fresh
        // connection from the listener
        let next_wakeup = server.handle_wakeup(&now);
        assert_eq!(server.connections.len(), 1);
        assert_eq!(write_count.get(), 0);
        assert!(
            next_wakeup.is_some_and(|d| d < message_delay),
            "backfilled connection must be revisited well before message_delay, got {:?}",
            next_wakeup
        );

        // the next scheduled wakeup must deliver the backfilled connection's first
        // banner line, rather than waiting out the full message_delay
        server.handle_wakeup(&(now + next_wakeup.unwrap()));
        assert_eq!(write_count.get(), 1);
    }

    #[test]
    fn wakes_up_when_the_next_client_is_due() {
        let poll = Poll::new().unwrap();
        let mut server = EndlesshServer::new(
            EndlesshOptions {
                message_delay: Duration::from_secs(10),
                ..Default::default()
            },
            [OneShotListener::default()],
            Token(0),
            &poll,
            Verbosity::Quiet,
        )
        .unwrap();

        // clients connect at 0s, 3s and 6s, so they are due at 10s, 13s and 16s
        let start = Instant::now();
        let mut next_wakeup = None;
        for connected in [0, 3, 6] {
            let now = start + Duration::from_secs(connected);
            server.listeners.get_mut(Token(0)).unwrap().accept_available = true;
            *server
                .listeners
                .get_mut(Token(0))
                .unwrap()
                .listener
                .stream
                .borrow_mut() = Some(TestStream::Recording(Default::default()));
            server.accept_new_connections(&now);
            next_wakeup = server.handle_wakeup(&now);
        }
        assert_eq!(next_wakeup, Some(Duration::from_secs(4)));

        let next_wakeup = server.handle_wakeup(&(start + Duration::from_secs(11)));
        assert_eq!(next_wakeup, Some(Duration::from_secs(2)));
    }

    #[test]
    fn clients_due_soon_are_sent_to_in_the_same_wakeup() {
        let poll = Poll::new().unwrap();
        let mut server = EndlesshServer::new(
            EndlesshOptions {
                message_delay: Duration::from_secs(10),
                ..Default::default()
            },
            [OneShotListener::default()],
            Token(0),
            &poll,
            Verbosity::Quiet,
        )
        .unwrap();

        // due at 10s, 11s and 12s
        let start = Instant::now();
        let write_counts = [0, 1, 2].map(|last_send| {
            let write_count = std::rc::Rc::new(std::cell::Cell::new(0));
            server.connections.push_back(EndlesshConnection {
                stream: TestStream::Recording(write_count.clone()),
                connected_time: start,
                last_send_time: Some(start + Duration::from_secs(last_send)),
                bytes_sent: 0,
            });
            write_count
        });

        // nobody is due yet, so nobody is sent to early
        let next_wakeup = server.handle_wakeup(&(start + Duration::from_secs(9)));
        assert_eq!(write_counts.each_ref().map(|count| count.get()), [0, 0, 0]);
        assert_eq!(next_wakeup, Some(Duration::from_secs(1)));

        let next_wakeup = server.handle_wakeup(&(start + Duration::from_secs(10)));
        assert_eq!(write_counts.map(|count| count.get()), [1, 1, 0]);
        assert_eq!(next_wakeup, Some(Duration::from_secs(2)));
    }

    #[test]
    fn backfilled_connection_does_not_delay_clients_that_are_due() {
        let poll = Poll::new().unwrap();
        let listener = OneShotListener {
            stream: Some(TestStream::Recording(Default::default())).into(),
            ..Default::default()
        };
        let mut server = EndlesshServer::new(
            EndlesshOptions::default(),
            [listener],
            Token(0),
            &poll,
            Verbosity::Quiet,
        )
        .unwrap();
        server.listeners.get_mut(Token(0)).unwrap().accept_available = true;

        let start = Instant::now();
        for stream in [
            TestStream::Closed,
            TestStream::Recording(Default::default()),
            TestStream::Recording(Default::default()),
        ] {
            server.connections.push_back(EndlesshConnection {
                stream,
                connected_time: start,
                last_send_time: Some(start),
                bytes_sent: 0,
            });
        }

        // the replacement for the closed connection uses up the last client's visit
        let now = start + server.options.message_delay + Duration::from_secs(1);
        assert_eq!(server.handle_wakeup(&now), Some(Duration::ZERO));
    }

    #[test]
    fn failed_accept_does_not_strand_waiting_clients() {
        for error in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::Interrupted,
        ] {
            let poll = Poll::new().unwrap();
            let listener = OneShotListener {
                error: Some(error).into(),
                stream: Some(TestStream::Blocked).into(),
            };
            let mut server = EndlesshServer::new(
                EndlesshOptions::default(),
                [listener],
                Token(0),
                &poll,
                Verbosity::Quiet,
            )
            .unwrap();
            server.listeners.get_mut(Token(0)).unwrap().accept_available = true;
            server.accept_new_connections(&Instant::now());
            assert_eq!(server.stats.connections_opened, 1, "after {error:?}");
        }
    }

    #[test]
    fn waiting_clients_of_any_listener_get_freed_slots() {
        let poll = Poll::new().unwrap();
        let listeners = [(); 2].map(|_| OneShotListener {
            stream: Some(TestStream::Blocked).into(),
            ..Default::default()
        });
        let mut server = EndlesshServer::new(
            EndlesshOptions {
                max_clients: 1,
                ..Default::default()
            },
            listeners,
            Token(0),
            &poll,
            Verbosity::Quiet,
        )
        .unwrap();
        for state in server.listeners.iter_mut() {
            state.accept_available = true;
        }

        // the limit is shared, so the second listener's client has to wait
        let now = Instant::now();
        server.accept_new_connections(&now);
        assert_eq!(server.stats.connections_opened, 1);

        server.connections[0].stream = TestStream::Closed;
        server.handle_wakeup(&now);
        assert_eq!(server.stats.connections_closed, 1);
        assert_eq!(server.stats.connections_opened, 2);
    }

    // two busy listeners and an idle one
    fn server_with_busy_listeners(
        max_clients: usize,
        poll: &Poll,
    ) -> EndlesshServer<InfiniteAcceptListener> {
        let mut server = EndlesshServer::new(
            EndlesshOptions {
                max_clients,
                ..Default::default()
            },
            [(); 3].map(|_| InfiniteAcceptListener::default()),
            Token(0),
            poll,
            Verbosity::Quiet,
        )
        .unwrap();
        for state in server.listeners.iter_mut().take(2) {
            state.accept_available = true;
        }
        server
    }

    fn accepted_per_listener(server: &mut EndlesshServer<InfiniteAcceptListener>) -> Vec<usize> {
        server
            .listeners
            .iter_mut()
            .map(|state| state.listener.accepted.get())
            .collect()
    }

    #[test]
    fn busy_listeners_take_turns_filling_freed_slots() {
        let poll = Poll::new().unwrap();
        let mut server = server_with_busy_listeners(1, &poll);

        let now = Instant::now();
        server.accept_new_connections(&now);
        for _ in 0..5 {
            // must not use up a turn when full
            server.accept_new_connections(&now);
            // replaces the only client
            server.handle_wakeup(&now);
        }
        assert_eq!(accepted_per_listener(&mut server), [3, 3, 0]);
    }

    #[test]
    fn busy_listeners_share_many_free_slots() {
        let poll = Poll::new().unwrap();
        let mut server = server_with_busy_listeners(6, &poll);

        server.accept_new_connections(&Instant::now());
        assert_eq!(accepted_per_listener(&mut server), [3, 3, 0]);
    }

    #[test]
    fn too_many_listeners_are_rejected() {
        let poll = Poll::new().unwrap();
        for (count, accepted) in [(MAX_LISTENERS, true), (MAX_LISTENERS + 1, false)] {
            let server = EndlesshServer::new(
                EndlesshOptions::default(),
                (0..count).map(|_| OneShotListener::default()),
                Token(0),
                &poll,
                Verbosity::Quiet,
            );
            assert_eq!(server.is_ok(), accepted, "{count} listeners");
        }
    }

    #[test]
    fn trapped_time_matches_connected_time() {
        let poll = Poll::new().unwrap();
        let listener = OneShotListener {
            stream: std::cell::RefCell::new(None),
            ..Default::default()
        };
        let mut server = EndlesshServer::new(
            EndlesshOptions::default(),
            [listener],
            Token(0),
            &poll,
            Verbosity::Quiet,
        )
        .unwrap();

        let start = Instant::now();
        let mut connection = EndlesshConnection {
            stream: TestStream::Recording(Default::default()),
            connected_time: start,
            last_send_time: None,
            bytes_sent: 0,
        };
        connection = server
            .send_line(connection, &(start + Duration::from_secs(1)))
            .unwrap();
        assert_eq!(server.stats.trapped_time, Duration::from_secs(1));

        connection.stream = TestStream::Blocked;
        connection = server
            .send_line(connection, &(start + Duration::from_secs(11)))
            .unwrap();
        assert_eq!(server.stats.trapped_time, Duration::from_secs(11));

        connection.stream = TestStream::Closed;
        assert!(server
            .send_line(connection, &(start + Duration::from_secs(21)))
            .is_none());
        assert_eq!(server.stats.trapped_time, Duration::from_secs(21));
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn cli_stats_are_plain_text() {
        let ssh = EndlesshStats {
            trapped_time: Duration::from_secs(2),
            connections_opened: 3,
            connections_closed: 4,
            bytes_generated: 5,
            bytes_sent: 6,
            ..Default::default()
        };
        let plaintext_stats = PlainTextStats {
            uptime: Duration::from_secs(1),
            ssh: &ssh,
            metrics: metrics::MetricsStats {
                connections_opened: 7,
                connections_closed: 8,
                requests_served: 9,
                bytes_received: 10,
                bytes_sent: 11,
            },
        };
        assert_eq!(
            plaintext_stats.to_string(),
            concat!(
                "endlessh_uptime_seconds: 1\n",
                "endlessh_ssh_trapped_time_seconds: 2\n",
                "endlessh_ssh_connections_opened: 3\n",
                "endlessh_ssh_connections_closed: 4\n",
                "endlessh_ssh_bytes_generated: 5\n",
                "endlessh_ssh_bytes_sent: 6\n",
                "endlessh_metrics_connections_opened: 7\n",
                "endlessh_metrics_connections_closed: 8\n",
                "endlessh_metrics_requests_served: 9\n",
                "endlessh_metrics_bytes_received: 10\n",
                "endlessh_metrics_bytes_sent: 11\n",
            )
        );
    }
}
