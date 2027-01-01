use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

use httparse::Request;
use mio::Poll;
use mio::{
    Interest, {event, Token},
};

use httparse::Status;

use crate::listener::{is_retryable_accept_error, Listeners, MioListener, MioStream};
use crate::{EndlesshFatalError, EndlesshStats};

const METRIC_HTTP_REQUEST_MAX_SIZE: usize = 8192;
const METRIC_HTTP_MAX_HEADERS: usize = 32;
const METRIC_CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

const HTTP_404_RESPONSE: &str = "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n";
const HTTP_405_RESPONSE: &str = "HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n";
const HTTP_431_RESPONSE: &str =
    "HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n";

type HttpRequestBuffer = [u8; METRIC_HTTP_REQUEST_MAX_SIZE];

enum MetricRequestStatus {
    ReadingRequest(usize), // current read position
    WritingResponse(Cow<'static, [u8]>, usize),
}

struct HttpClient<Stream: MioStream> {
    stream: Stream,
    connected_time: Instant,
    connection_status: MetricRequestStatus,
}

#[derive(Clone, Copy, Default)]
pub struct MetricsStats {
    pub connections_opened: usize,
    pub connections_closed: usize,
    pub requests_served: usize,
    pub bytes_received: usize,
    pub bytes_sent: usize,
}

pub struct OpenMetricsStats<'a> {
    pub uptime: Duration,
    pub ssh: &'a EndlesshStats,
    pub metrics: MetricsStats,
}

impl std::fmt::Display for OpenMetricsStats<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            concat!(
                "# TYPE endlessh_uptime_seconds gauge\n",
                "# HELP endlessh_uptime_seconds Process uptime.\n",
                "endlessh_uptime_seconds {}\n",
                "# TYPE endlessh_ssh_trapped_time_seconds counter\n",
                "# HELP endlessh_ssh_trapped_time_seconds Time spent by all trapped clients, best-effort, may be an overestimate.\n",
                "endlessh_ssh_trapped_time_seconds_total {}\n",
                "# TYPE endlessh_ssh_connections_opened counter\n",
                "# HELP endlessh_ssh_connections_opened SSH connections opened.\n",
                "endlessh_ssh_connections_opened_total {}\n",
                "# TYPE endlessh_ssh_connections_closed counter\n",
                "# HELP endlessh_ssh_connections_closed SSH connections closed.\n",
                "endlessh_ssh_connections_closed_total {}\n",
                "# TYPE endlessh_ssh_bytes_generated counter\n",
                "# HELP endlessh_ssh_bytes_generated Random banner bytes generated, each may be sent to multiple clients.\n",
                "endlessh_ssh_bytes_generated_total {}\n",
                "# TYPE endlessh_ssh_bytes_sent counter\n",
                "# HELP endlessh_ssh_bytes_sent Bytes sent to SSH clients.\n",
                "endlessh_ssh_bytes_sent_total {}\n",
                "# TYPE endlessh_metrics_connections_opened counter\n",
                "# HELP endlessh_metrics_connections_opened Metrics connections opened.\n",
                "endlessh_metrics_connections_opened_total {}\n",
                "# TYPE endlessh_metrics_connections_closed counter\n",
                "# HELP endlessh_metrics_connections_closed Metrics connections closed.\n",
                "endlessh_metrics_connections_closed_total {}\n",
                "# TYPE endlessh_metrics_requests_served counter\n",
                "# HELP endlessh_metrics_requests_served Metrics requests served.\n",
                "endlessh_metrics_requests_served_total {}\n",
                "# TYPE endlessh_metrics_bytes_received counter\n",
                "# HELP endlessh_metrics_bytes_received Bytes received from metrics clients.\n",
                "endlessh_metrics_bytes_received_total {}\n",
                "# TYPE endlessh_metrics_bytes_sent counter\n",
                "# HELP endlessh_metrics_bytes_sent Bytes sent to metrics clients.\n",
                "endlessh_metrics_bytes_sent_total {}\n",
            ),
            self.uptime.as_secs(),
            self.ssh.trapped_time.as_secs(),
            self.ssh.connections_opened,
            self.ssh.connections_closed,
            self.ssh.bytes_generated,
            self.ssh.bytes_sent,
            self.metrics.connections_opened,
            self.metrics.connections_closed,
            self.metrics.requests_served,
            self.metrics.bytes_received,
            self.metrics.bytes_sent,
        )
    }
}

fn generate_http_response(metrics: &impl ToString) -> String {
    let mut body = metrics.to_string();
    body.push_str("# EOF\n");
    format!(
        concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: application/openmetrics-text; version=1.0.0; charset=utf-8\r\n",
            "Connection: close\r\n",
            "Content-Length: {}\r\n\r\n{}",
        ),
        body.len(),
        body
    )
}

pub struct MetricServer<Listener: MioListener> {
    listeners: Listeners<Listener>,
    client_token_start: usize,
    available_connections: VecDeque<Token>,
    current_connections: HashMap<Token, HttpClient<Listener::Stream>>,
    // preallocated, indexed by (token - client_token_start) - avoids a per-connection allocation
    request_buffers: Vec<HttpRequestBuffer>,
    stats: MetricsStats,
}

impl<Listener: MioListener> MetricServer<Listener> {
    /// Creates a [`MetricServer`] that serves metrics requests on all `listeners`.
    ///
    /// Listeners are registered with consecutive tokens, starting at `first_listener_token`.
    pub fn new(
        poll: &Poll,
        listeners: impl IntoIterator<Item = Listener>,
        first_listener_token: Token,
        client_token_range: std::ops::Range<usize>,
    ) -> Result<Self, EndlesshFatalError> {
        let client_token_start = client_token_range.start;
        let available_connections: VecDeque<Token> =
            client_token_range.into_iter().map(Token).collect();
        let num_available = available_connections.len();
        Ok(MetricServer {
            listeners: Listeners::register(listeners, first_listener_token, poll)?,
            client_token_start,
            available_connections,
            current_connections: HashMap::with_capacity(num_available),
            request_buffers: vec![[0_u8; METRIC_HTTP_REQUEST_MAX_SIZE]; num_available],
            stats: MetricsStats::default(),
        })
    }

    pub fn stats(&self) -> MetricsStats {
        self.stats
    }

    pub fn try_handle_event(
        &mut self,
        event: &event::Event,
        poll: &mut Poll,
        response: &impl ToString,
        now: &Instant,
    ) -> bool {
        if let Some(state) = self.listeners.get_mut(event.token()) {
            state.accept_available = true;
            self.try_accept_new_connections(poll, now);
            true
        } else if let Some((client_token, client)) =
            self.current_connections.remove_entry(&event.token())
        {
            if let Some(client) = self.handle_client(poll, &client_token, client, response) {
                assert!(self
                    .current_connections
                    .insert(client_token, client)
                    .is_none());
            } else {
                self.available_connections.push_back(client_token);
                self.stats.connections_closed += 1;
            }
            // in case the number of clients dropped from the max
            self.try_accept_new_connections(poll, now);
            true
        } else {
            false
        }
    }

    pub fn handle_wakeup(&mut self, poll: &mut Poll, now: &Instant) -> Option<Duration> {
        let elapsed = |client: &HttpClient<_>| now.duration_since(client.connected_time);
        let mut any_closed = false;
        for (token, client) in self
            .current_connections
            .extract_if(|_, client| elapsed(client) >= METRIC_CLIENT_TIMEOUT)
        {
            Self::close(poll, client);
            self.available_connections.push_back(token);
            self.stats.connections_closed += 1;
            any_closed = true;
        }
        if any_closed {
            // otherwise waiting clients are stuck until the next metrics event
            self.try_accept_new_connections(poll, now);
        }
        self.current_connections
            .values()
            .map(|client| METRIC_CLIENT_TIMEOUT.saturating_sub(elapsed(client)))
            .min()
    }

    fn try_accept_new_connections(&mut self, poll: &mut Poll, now: &Instant) {
        // round robin so a busy listener can't starve the others
        let mut accept_misses = 0;
        while accept_misses < self.listeners.len() && !self.available_connections.is_empty() {
            let state = self.listeners.next_to_accept_mut();
            if state.accept_available {
                // due to https://github.com/rust-lang/rust/issues/53667

                match state.listener.accept_stream() {
                    Ok(mut stream) => {
                        let token = self
                            .available_connections
                            .pop_front()
                            .expect("available connections is empty");

                        if let Err(e) =
                            poll.registry()
                                .register(&mut stream, token, Interest::READABLE)
                        {
                            log_stderr!("failed to register metrics client: {}", e);
                            self.available_connections.push_back(token);
                            continue;
                        }
                        let new_client = HttpClient {
                            stream,
                            connected_time: *now,
                            connection_status: MetricRequestStatus::ReadingRequest(0),
                        };

                        self.current_connections.insert(token, new_client);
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
                        // don't crash on a transient accept() failure - move on without
                        // clearing accept_available in case readiness is edge-triggered
                        log_stderr!("failed to accept metrics connection: {}", e);
                    }
                }
            }
            accept_misses += 1;
            self.listeners.advance();
        }
    }

    /// deregisters `client` and drops it, logging (rather than panicking) if deregistration fails.
    fn close(
        poll: &mut Poll,
        mut client: HttpClient<Listener::Stream>,
    ) -> Option<HttpClient<Listener::Stream>> {
        if let Err(e) = poll.registry().deregister(&mut client.stream) {
            log_stderr!("failed to deregister metrics client: {}", e);
        }
        None
    }

    /// reregisters `client` for writing and queues `response`, closing it instead on failure.
    fn respond(
        poll: &mut Poll,
        token: &Token,
        mut client: HttpClient<Listener::Stream>,
        response: Cow<'static, [u8]>,
    ) -> Option<HttpClient<Listener::Stream>> {
        if let Err(e) = poll
            .registry()
            .reregister(&mut client.stream, *token, Interest::WRITABLE)
        {
            log_stderr!("failed to reregister metrics client: {}", e);
            return Self::close(poll, client);
        }
        client.connection_status = MetricRequestStatus::WritingResponse(response, 0);
        Some(client)
    }

    fn handle_client(
        &mut self,
        poll: &mut Poll,
        token: &Token,
        mut client: HttpClient<Listener::Stream>,
        http_response_body: &impl ToString,
    ) -> Option<HttpClient<Listener::Stream>> {
        match &mut client.connection_status {
            MetricRequestStatus::ReadingRequest(current_position) => {
                let request_buffer = &mut self.request_buffers[token.0 - self.client_token_start];
                loop {
                    // bounded read - can't overflow `request_buffer`, unlike `std::io::copy`
                    match client.stream.read(&mut request_buffer[*current_position..]) {
                        Ok(0) => return Self::close(poll, client),
                        Ok(n) => {
                            *current_position += n;
                            self.stats.bytes_received += n;
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return Some(client),
                        Err(_e) => return Self::close(poll, client),
                    };
                    let request_too_big = *current_position >= request_buffer.len();
                    let mut headers = [httparse::EMPTY_HEADER; METRIC_HTTP_MAX_HEADERS];
                    let mut request_parser = Request::new(&mut headers);
                    let response: Cow<'static, [u8]> =
                        match request_parser.parse(&request_buffer[..*current_position]) {
                            // request too big for our buffer, or has too many header fields
                            Ok(Status::Partial) if request_too_big => {
                                Cow::Borrowed(HTTP_431_RESPONSE.as_bytes())
                            }
                            Err(httparse::Error::TooManyHeaders) => {
                                Cow::Borrowed(HTTP_431_RESPONSE.as_bytes())
                            }
                            Ok(Status::Partial) => continue,
                            Err(_e) => return Self::close(poll, client),
                            // http request has completed
                            Ok(Status::Complete(_)) => {
                                match request_parser.path.and_then(|p| p.split('?').next()) {
                                    Some("/metrics") => match request_parser.method {
                                        Some("GET") => Cow::Owned(
                                            generate_http_response(http_response_body).into_bytes(),
                                        ),
                                        _ => Cow::Borrowed(HTTP_405_RESPONSE.as_bytes()),
                                    },
                                    _ => Cow::Borrowed(HTTP_404_RESPONSE.as_bytes()),
                                }
                            }
                        };
                    self.stats.requests_served += 1;
                    return Self::respond(poll, token, client, response);
                }
            }
            MetricRequestStatus::WritingResponse(response, written) => {
                while *written < response.len() {
                    match client.stream.write(&response[*written..]) {
                        Ok(0) => return Self::close(poll, client),
                        Ok(n) => {
                            *written += n;
                            self.stats.bytes_sent += n;
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return Some(client),
                        Err(_e) => return Self::close(poll, client),
                    }
                }
                if let Err(e) = poll.registry().deregister(&mut client.stream) {
                    log_stderr!("failed to deregister metrics client: {}", e);
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listener::HostDescription;
    use crate::tests::{InfiniteAcceptListener, OneShotListener, TestStream};
    use mio::Registry;
    use openmetrics_parser::openmetrics::parse_openmetrics;
    use openmetrics_parser::OpenMetricsValue;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::io::{self, Write};
    use std::rc::Rc;

    #[test]
    fn would_block_mid_write_does_not_lose_response_bytes() {
        #[derive(Clone)]
        struct MockStream {
            written: Rc<RefCell<Vec<u8>>>,
            write_call: Rc<Cell<usize>>,
            partial_n: usize,
        }

        impl Read for MockStream {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Ok(0)
            }
        }

        impl Write for MockStream {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let call = self.write_call.get() + 1;
                self.write_call.set(call);
                match call {
                    // first write: socket only accepts part of the buffer
                    1 => {
                        let n = self.partial_n.min(buf.len());
                        self.written.borrow_mut().extend_from_slice(&buf[..n]);
                        Ok(n)
                    }
                    // second write: socket send buffer is now full
                    2 => Err(io::Error::from(ErrorKind::WouldBlock)),
                    // once polled again, the socket can accept the rest
                    _ => {
                        self.written.borrow_mut().extend_from_slice(buf);
                        Ok(buf.len())
                    }
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl event::Source for MockStream {
            fn register(&mut self, _r: &Registry, _t: Token, _i: Interest) -> io::Result<()> {
                Ok(())
            }
            fn reregister(&mut self, _r: &Registry, _t: Token, _i: Interest) -> io::Result<()> {
                Ok(())
            }
            fn deregister(&mut self, _r: &Registry) -> io::Result<()> {
                Ok(())
            }
        }

        impl MioStream for MockStream {
            fn host_description(&self) -> HostDescription {
                HostDescription::Unknown
            }
        }

        struct MockListener;

        impl event::Source for MockListener {
            fn register(&mut self, _r: &Registry, _t: Token, _i: Interest) -> io::Result<()> {
                Ok(())
            }
            fn reregister(&mut self, _r: &Registry, _t: Token, _i: Interest) -> io::Result<()> {
                Ok(())
            }
            fn deregister(&mut self, _r: &Registry) -> io::Result<()> {
                Ok(())
            }
        }

        impl MioListener for MockListener {
            type Stream = MockStream;
            fn accept_stream(&self) -> io::Result<MockStream> {
                unreachable!("test never accepts a connection")
            }
        }

        let mut poll = Poll::new().unwrap();
        let mut server = MetricServer::new(&poll, [MockListener], Token(0), 1..2).unwrap();

        let body = "hello world, this is the full metrics response body".to_string();
        let written = Rc::new(RefCell::new(Vec::new()));
        let stream = MockStream {
            written: written.clone(),
            write_call: Rc::new(Cell::new(0)),
            partial_n: 5,
        };
        let client = HttpClient {
            stream,
            connected_time: Instant::now(),
            connection_status: MetricRequestStatus::WritingResponse(
                Cow::Owned(body.clone().into_bytes()),
                0,
            ),
        };
        let token = Token(2);

        let client = server
            .handle_client(&mut poll, &token, client, &"unused")
            .expect("connection should remain open to retry after WouldBlock");

        let client = server.handle_client(&mut poll, &token, client, &"unused");
        assert!(
            client.is_none(),
            "connection should close once the full response is sent"
        );

        assert_eq!(
            written.borrow().as_slice(),
            body.as_bytes(),
            "response body must not be truncated by a WouldBlock that occurs mid-write"
        );
    }

    #[test]
    fn client_that_leaves_mid_request_is_closed() {
        let mut poll = Poll::new().unwrap();
        let mut server =
            MetricServer::new(&poll, [OneShotListener::default()], Token(0), 1..2).unwrap();
        let client = HttpClient {
            stream: TestStream::SentThenClosed(b"GET /met"),
            connected_time: Instant::now(),
            connection_status: MetricRequestStatus::ReadingRequest(0),
        };

        // the data and the disconnect arrive as a single event, so there won't be another one
        let client = server.handle_client(&mut poll, &Token(1), client, &"unused");
        assert!(client.is_none());
    }

    #[test]
    fn query_string_is_ignored() {
        let mut poll = Poll::new().unwrap();
        let mut server =
            MetricServer::new(&poll, [OneShotListener::default()], Token(0), 1..2).unwrap();
        for (request, status) in [
            (&b"GET /metrics HTTP/1.1\r\n\r\n"[..], "200"),
            (b"GET /metrics?x=1 HTTP/1.1\r\n\r\n", "200"),
            (b"GET /metricsfoo HTTP/1.1\r\n\r\n", "404"),
        ] {
            let client = HttpClient {
                stream: TestStream::SentThenClosed(request),
                connected_time: Instant::now(),
                connection_status: MetricRequestStatus::ReadingRequest(0),
            };
            let client = server
                .handle_client(&mut poll, &Token(1), client, &"unused")
                .unwrap();
            let MetricRequestStatus::WritingResponse(response, _) = client.connection_status else {
                panic!("no response");
            };
            let response = String::from_utf8_lossy(&response);
            let request = String::from_utf8_lossy(request);
            assert_eq!(response.split(' ').nth(1), Some(status), "{request}");
        }
    }

    #[test]
    fn timed_out_client_is_replaced_by_waiting_one() {
        let mut poll = Poll::new().unwrap();
        let listener = OneShotListener {
            stream: RefCell::new(Some(TestStream::Blocked)),
            ..Default::default()
        };
        let mut server = MetricServer::new(&poll, [listener], Token(0), 1..2).unwrap();
        let start = Instant::now();
        server.listeners.get_mut(Token(0)).unwrap().accept_available = true;
        server.try_accept_new_connections(&mut poll, &start);
        server
            .listeners
            .get_mut(Token(0))
            .unwrap()
            .listener
            .stream
            .replace(Some(TestStream::Blocked));

        let almost = METRIC_CLIENT_TIMEOUT - Duration::from_millis(1);
        assert_eq!(
            server.handle_wakeup(&mut poll, &(start + almost)),
            Some(Duration::from_millis(1))
        );
        assert_eq!(server.stats.connections_opened, 1);
        assert_eq!(server.stats.connections_closed, 0);

        assert_eq!(
            server.handle_wakeup(&mut poll, &(start + METRIC_CLIENT_TIMEOUT)),
            Some(METRIC_CLIENT_TIMEOUT)
        );
        assert_eq!(server.stats.connections_opened, 2);
        assert_eq!(server.stats.connections_closed, 1);

        assert_eq!(
            server.handle_wakeup(&mut poll, &(start + METRIC_CLIENT_TIMEOUT * 2)),
            None
        );
        assert_eq!(server.stats.connections_closed, 2);
    }

    #[test]
    fn waiting_clients_of_any_listener_get_freed_slots() {
        let mut poll = Poll::new().unwrap();
        let listeners = [(); 2].map(|_| OneShotListener {
            stream: Some(TestStream::Blocked).into(),
            ..Default::default()
        });
        let mut server = MetricServer::new(&poll, listeners, Token(0), 2..3).unwrap();
        for state in server.listeners.iter_mut() {
            state.accept_available = true;
        }

        // the limit is shared, so the second listener's client has to wait
        let start = Instant::now();
        server.try_accept_new_connections(&mut poll, &start);
        assert_eq!(server.stats.connections_opened, 1);

        server.handle_wakeup(&mut poll, &(start + METRIC_CLIENT_TIMEOUT));
        assert_eq!(server.stats.connections_closed, 1);
        assert_eq!(server.stats.connections_opened, 2);
    }

    #[test]
    fn busy_listeners_take_turns_filling_freed_slots() {
        let mut poll = Poll::new().unwrap();
        let listeners = [(); 3].map(|_| InfiniteAcceptListener::default());
        let mut server = MetricServer::new(&poll, listeners, Token(0), 3..4).unwrap();
        // leave the last one idle
        for state in server.listeners.iter_mut().take(2) {
            state.accept_available = true;
        }

        let mut now = Instant::now();
        server.try_accept_new_connections(&mut poll, &now);
        for _ in 0..5 {
            // replaces the only client
            now += METRIC_CLIENT_TIMEOUT;
            server.handle_wakeup(&mut poll, &now);
        }
        let accepted: Vec<_> = server
            .listeners
            .iter_mut()
            .map(|state| state.listener.accepted.get())
            .collect();
        assert_eq!(accepted, [3, 3, 0]);
    }

    #[test]
    fn only_timed_out_clients_are_closed() {
        let mut poll = Poll::new().unwrap();
        let listener = OneShotListener {
            stream: RefCell::new(None),
            ..Default::default()
        };
        let mut server = MetricServer::new(&poll, [listener], Token(0), 1..5).unwrap();
        let start = Instant::now();
        for seconds in [0, 0, 4, 7] {
            server
                .listeners
                .get_mut(Token(0))
                .unwrap()
                .listener
                .stream
                .replace(Some(TestStream::Blocked));
            server.listeners.get_mut(Token(0)).unwrap().accept_available = true;
            server.try_accept_new_connections(&mut poll, &(start + Duration::from_secs(seconds)));
        }
        assert_eq!(server.stats.connections_opened, 4);

        assert_eq!(
            server.handle_wakeup(&mut poll, &(start + METRIC_CLIENT_TIMEOUT)),
            Some(Duration::from_secs(4))
        );
        assert_eq!(server.stats.connections_closed, 2);
        let mut remaining: Vec<_> = server
            .current_connections
            .values()
            .map(|client| (client.connected_time - start).as_secs())
            .collect();
        remaining.sort();
        assert_eq!(remaining, [4, 7]);
    }

    #[test]
    fn failed_accept_does_not_strand_waiting_clients() {
        for error in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::Interrupted,
        ] {
            let mut poll = Poll::new().unwrap();
            let listener = OneShotListener {
                error: Some(error).into(),
                stream: Some(TestStream::Blocked).into(),
            };
            let mut server = MetricServer::new(&poll, [listener], Token(0), 1..2).unwrap();
            server.listeners.get_mut(Token(0)).unwrap().accept_available = true;
            server.try_accept_new_connections(&mut poll, &Instant::now());
            assert_eq!(server.stats.connections_opened, 1, "after {error:?}");
        }
    }

    #[test]
    fn metrics_response_is_valid_openmetrics() {
        let ssh = EndlesshStats {
            trapped_time: Duration::from_secs(2),
            connections_opened: 3,
            connections_closed: 4,
            bytes_generated: 5,
            bytes_sent: 6,
            ..Default::default()
        };
        let response = generate_http_response(&OpenMetricsStats {
            uptime: Duration::from_secs(1),
            ssh: &ssh,
            metrics: MetricsStats {
                connections_opened: 7,
                connections_closed: 8,
                requests_served: 9,
                bytes_received: 10,
                bytes_sent: 11,
            },
        });
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("Content-Type: application/openmetrics-text; version=1.0.0;"));

        let exposition = parse_openmetrics(body)
            .unwrap_or_else(|e| panic!("invalid openmetrics: {e}\nresponse body:\n{body}"));
        assert!(body.ends_with("\n# EOF\n"), "metrics must end with # EOF");

        let actual: BTreeMap<&str, (&str, f64)> = exposition
            .families
            .values()
            .map(|family| {
                let samples: Vec<_> = family.iter_samples().collect();
                assert_eq!(samples.len(), 1, "samples in {}", family.family_name);
                assert!(
                    !family.help.is_empty(),
                    "no help for {}",
                    family.family_name
                );
                let value = match &samples[0].value {
                    OpenMetricsValue::Counter(c) => ("counter", c.value.as_f64()),
                    OpenMetricsValue::Gauge(n) => ("gauge", n.as_f64()),
                    _ => panic!("{} must be a counter or gauge", family.family_name),
                };
                (family.family_name.as_str(), value)
            })
            .collect();
        let expected = BTreeMap::from([
            ("endlessh_uptime_seconds", ("gauge", 1.0)),
            ("endlessh_ssh_trapped_time_seconds", ("counter", 2.0)),
            ("endlessh_ssh_connections_opened", ("counter", 3.0)),
            ("endlessh_ssh_connections_closed", ("counter", 4.0)),
            ("endlessh_ssh_bytes_generated", ("counter", 5.0)),
            ("endlessh_ssh_bytes_sent", ("counter", 6.0)),
            ("endlessh_metrics_connections_opened", ("counter", 7.0)),
            ("endlessh_metrics_connections_closed", ("counter", 8.0)),
            ("endlessh_metrics_requests_served", ("counter", 9.0)),
            ("endlessh_metrics_bytes_received", ("counter", 10.0)),
            ("endlessh_metrics_bytes_sent", ("counter", 11.0)),
        ]);
        assert_eq!(actual, expected);
    }
}
