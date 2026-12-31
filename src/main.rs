/* endlessh-rs
 *
 * an implementation of endlessh in rust
 */

use std::borrow::Cow;
use std::io::ErrorKind::{AddrInUse, Interrupted};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::PathBuf;

use clap::Parser;
use mio::net::TcpListener;
use mio::{Events, Poll, Token};
use socket2::{Domain, Socket, Type};
use std::time::{Duration, Instant};

use endlessh::{
    log_stderr, AnyListener, EndlesshFatalError, EndlesshOptions, EndlesshServer, NewLine,
    Verbosity,
};

#[cfg(any(feature = "metrics", unix))]
use endlessh::EndlesshStats;

#[cfg(unix)]
use {
    mio::net::UnixListener,
    std::fs::{remove_file, symlink_metadata},
    std::os::unix::fs::FileTypeExt,
};

#[cfg(unix)]
use endlessh::{signals::SignalHandler, PlainTextStats};

#[cfg(feature = "metrics")]
use endlessh::metrics::{MetricServer, OpenMetricsStats};

const PROGRAM_NAME: &str = env!("CARGO_BIN_NAME");

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum ListenerAddress {
    Ip(SocketAddr),
    Ip4(SocketAddrV4),
    Ip6(SocketAddrV6),
    Unix(PathBuf),
    Disabled,
}

impl std::str::FromStr for ListenerAddress {
    type Err = String;
    fn from_str(v: &str) -> Result<ListenerAddress, String> {
        let bad_address = |e| format!("bad ip address - {}", e);
        if v == "disabled" {
            Ok(ListenerAddress::Disabled)
        } else if let Some(addr) = v.strip_prefix("ip:") {
            addr.parse().map(ListenerAddress::Ip).map_err(bad_address)
        } else if let Some(addr) = v.strip_prefix("ip4:") {
            addr.parse().map(ListenerAddress::Ip4).map_err(bad_address)
        } else if let Some(addr) = v.strip_prefix("ip6:") {
            addr.parse().map(ListenerAddress::Ip6).map_err(bad_address)
        } else if let Some(path) = v.strip_prefix("unix:") {
            Ok(ListenerAddress::Unix(PathBuf::from(path)))
        } else {
            Err(
                "listener must be of the form \"disabled|ip:<socketaddr>|ip4:<socketaddr>|ip6:<socketaddr>|unix:<socketpath>\""
                    .to_string(),
            )
        }
    }
}

impl std::fmt::Display for ListenerAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        match self {
            ListenerAddress::Ip(i) => {
                write!(f, "ip:{}", i)
            }
            ListenerAddress::Ip4(i) => {
                write!(f, "ip4:{}", i)
            }
            ListenerAddress::Ip6(i) => {
                write!(f, "ip6:{}", i)
            }
            ListenerAddress::Unix(p) => {
                write!(f, "unix:{}", p.display())
            }
            ListenerAddress::Disabled => {
                write!(f, "disabled")
            }
        }?;
        Ok(())
    }
}

fn bind_error(purpose: &str, e: std::io::Error) -> EndlesshFatalError {
    std::io::Error::new(e.kind(), format!("failed to bind {purpose} socket: {e}")).into()
}

fn bind_tcp(address: SocketAddr, dual_stack: bool) -> std::io::Result<AnyListener> {
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
    if address.is_ipv6() {
        // always set this, because the default differs between systems: ipv6 sockets
        // usually accept ipv4 clients too on linux, but not on windows
        socket.set_only_v6(!dual_stack)?;
    }
    // on windows this would let other programs take over the port
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(128)?;
    Ok(TcpListener::from_std(socket.into()).into())
}

impl ListenerAddress {
    fn bind(&self, purpose: &str) -> Result<Option<AnyListener>, EndlesshFatalError> {
        let listener = match self {
            ListenerAddress::Disabled => return Ok(None),
            ListenerAddress::Ip(ip) => {
                // NOTE: `0.0.0.0` is replaced with `[::]` here, because only an ipv6 socket can
                // accept both ipv4 and ipv6 clients. `0.0.0.0` is only used if that fails
                let address = if ip.ip() == Ipv4Addr::UNSPECIFIED {
                    SocketAddr::from((Ipv6Addr::UNSPECIFIED, ip.port()))
                } else {
                    *ip
                };
                match bind_tcp(address, true) {
                    Err(e) if address != *ip && e.kind() != AddrInUse => {
                        log_stderr!("failed to listen on ipv6, using ipv4 only: {}", e);
                        bind_tcp(*ip, false)
                    }
                    result => result,
                }
                .map_err(|e| bind_error(purpose, e))?
            }
            ListenerAddress::Ip4(ip) => {
                bind_tcp((*ip).into(), false).map_err(|e| bind_error(purpose, e))?
            }
            ListenerAddress::Ip6(ip) => {
                bind_tcp((*ip).into(), false).map_err(|e| bind_error(purpose, e))?
            }
            #[cfg(unix)]
            ListenerAddress::Unix(path) => {
                if symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
                    let _ = remove_file(path);
                }
                AnyListener::from(UnixListener::bind(path).map_err(|e| bind_error(purpose, e))?)
            }
            #[cfg(not(unix))]
            ListenerAddress::Unix(_) => {
                return Err(EndlesshFatalError::InvalidOptions(Cow::Borrowed(
                    "unix sockets are not supported on this platform",
                )))
            }
        };
        log_stderr!(
            "{} listening for {} connections on {}",
            PROGRAM_NAME,
            purpose,
            self
        );
        Ok(Some(listener))
    }
}

fn bind_all(
    addresses: &[ListenerAddress],
    purpose: &str,
) -> Result<Vec<AnyListener>, EndlesshFatalError> {
    if addresses.len() > 1 && addresses.contains(&ListenerAddress::Disabled) {
        return Err(EndlesshFatalError::InvalidOptions(Cow::Borrowed(
            "\"disabled\" cannot be combined with other listen addresses",
        )));
    }
    let mut listeners = Vec::with_capacity(addresses.len());
    for address in addresses {
        listeners.extend(address.bind(purpose)?);
    }
    Ok(listeners)
}

#[derive(Parser, Clone, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    #[arg(
        long,
        default_value = "ip:0.0.0.0:2222",
        help = "ssh listen address, repeatable: disabled, ip[4|6]:<addr>:<port>, or unix:<path>"
    )]
    ssh_listen_address: Vec<ListenerAddress>,
    #[arg(
        long,
        default_value_t = 32,
        help = "length, in bytes, of each randomly generated banner line sent to ssh clients"
    )]
    ssh_banner_line_length: usize,
    #[arg(
        long,
        default_value_t = 4096,
        help = "maximum number of ssh clients to trap at once"
    )]
    ssh_max_clients: usize,
    #[arg(
        long,
        default_value_t = 10_000,
        help = "approximate delay, in milliseconds, between banner lines sent to each ssh client"
    )]
    ssh_message_delay_ms: u64,
    #[cfg(feature = "metrics")]
    #[arg(
        long,
        default_value = "disabled",
        help = "prometheus metrics listen address, repeatable: disabled, ip[4|6]:<addr>:<port>, or unix:<path>"
    )]
    metrics_listen_address: Vec<ListenerAddress>,
    #[cfg(feature = "metrics")]
    #[arg(
        long,
        default_value_t = 3,
        help = "maximum number of concurrent metrics http clients to serve at once"
    )]
    metrics_max_clients: usize,
    #[arg(
        short,
        long,
        action = clap::ArgAction::Count,
        help = "log each connection"
    )]
    verbose: u8,
}

#[cfg(unix)]
fn raise_file_descriptor_limit() {
    if let Err(e) = rlimit::increase_nofile_limit(u64::MAX) {
        log_stderr!("failed to raise file descriptor limit: {}", e);
    }
}

fn event_loop(
    mut poll: Poll,
    mut events: Events,
    mut endlessh_server: Option<EndlesshServer<AnyListener>>,
    #[cfg(feature = "metrics")] mut metric_server: Option<MetricServer<AnyListener>>,
    #[cfg(unix)] mut signal_handler: SignalHandler,
    #[cfg(any(feature = "metrics", unix))] start_time: Instant,
) {
    // reported as ssh stats when the ssh listener is disabled
    #[cfg(any(feature = "metrics", unix))]
    let disabled_ssh_stats = EndlesshStats::default();

    let mut timeout = None;
    loop {
        if let Err(err) = poll.poll(&mut events, timeout) {
            if err.kind() != Interrupted {
                log_stderr!("failed to poll: {}", err);
            }
            continue;
        }
        let loop_time = Instant::now();
        for event in events.iter() {
            match event.token() {
                _ if endlessh_server
                    .as_mut()
                    .is_some_and(|s| s.try_handle_event(event, &loop_time)) => {}
                #[cfg(feature = "metrics")]
                _ if metric_server.as_mut().is_some_and(|m| {
                    let openmetrics_stats = OpenMetricsStats {
                        uptime: loop_time.duration_since(start_time),
                        ssh: endlessh_server
                            .as_mut()
                            .map(|s| s.stats())
                            .unwrap_or(&disabled_ssh_stats),
                        metrics: m.stats(),
                    };
                    m.try_handle_event(event, &mut poll, &openmetrics_stats, &loop_time)
                }) => {}
                #[cfg(unix)]
                _ if {
                    let plaintext_stats = PlainTextStats {
                        uptime: loop_time.duration_since(start_time),
                        ssh: endlessh_server
                            .as_mut()
                            .map(|s| s.stats())
                            .unwrap_or(&disabled_ssh_stats),
                        #[cfg(feature = "metrics")]
                        metrics: metric_server
                            .as_mut()
                            .map(|m| m.stats())
                            .unwrap_or_default(),
                    };
                    signal_handler.try_handle_event(event, &plaintext_stats)
                } =>
                {
                    if signal_handler.should_terminate() {
                        return;
                    }
                }
                rando_token => {
                    panic!("unexpected token {}", rando_token.0);
                }
            }
        }
        timeout = endlessh_server
            .as_mut()
            .and_then(|s| s.handle_wakeup(&loop_time));
        #[cfg(feature = "metrics")]
        {
            let metrics_timeout = metric_server
                .as_mut()
                .and_then(|m| m.handle_wakeup(&mut poll, &loop_time));
            // earliest timeout, ignoring `None`s
            timeout = [timeout, metrics_timeout].into_iter().flatten().min();
        }
    }
}

fn run(args: &Args) -> Result<(), EndlesshFatalError> {
    #[cfg(any(feature = "metrics", unix))]
    let start_time = Instant::now();
    #[cfg(unix)]
    raise_file_descriptor_limit();
    let poll = Poll::new()?;
    let events = Events::with_capacity(128);

    // tokens: ssh listeners, signals, metrics listeners, metrics clients
    let first_ssh_listener_token = Token(0);
    #[cfg(unix)]
    let signal_token = Token(args.ssh_listen_address.len());
    #[cfg(feature = "metrics")]
    let first_metrics_listener_token = Token(args.ssh_listen_address.len() + 1);
    #[cfg(feature = "metrics")]
    let metric_client_token_start =
        first_metrics_listener_token.0 + args.metrics_listen_address.len();

    #[cfg(unix)]
    let signal_handler = SignalHandler::new(&poll, signal_token, PROGRAM_NAME)?;

    let ssh_options = EndlesshOptions {
        banner_line_length: args.ssh_banner_line_length,
        max_clients: args.ssh_max_clients,
        message_delay: Duration::from_millis(args.ssh_message_delay_ms),
        newline: NewLine::LF,
    };

    let ssh_listeners = bind_all(&args.ssh_listen_address, "ssh")?;
    let endlessh_server = if ssh_listeners.is_empty() {
        None
    } else {
        Some(EndlesshServer::new(
            ssh_options,
            ssh_listeners,
            first_ssh_listener_token,
            &poll,
            Verbosity::from(args.verbose),
        )?)
    };

    #[cfg(feature = "metrics")]
    let metrics_listeners = bind_all(&args.metrics_listen_address, "metrics")?;
    #[cfg(feature = "metrics")]
    let metric_server = if metrics_listeners.is_empty() {
        None
    } else {
        Some(MetricServer::new(
            &poll,
            metrics_listeners,
            first_metrics_listener_token,
            metric_client_token_start..metric_client_token_start + args.metrics_max_clients,
        )?)
    };

    #[cfg(feature = "metrics")]
    if endlessh_server.is_none() && metric_server.is_none() {
        return Err(EndlesshFatalError::InvalidOptions(Cow::Borrowed(
            "at least one of the ssh or metrics listener must be enabled",
        )));
    }
    #[cfg(not(feature = "metrics"))]
    if endlessh_server.is_none() {
        return Err(EndlesshFatalError::InvalidOptions(Cow::Borrowed(
            "ssh listener cannot be disabled",
        )));
    }

    event_loop(
        poll,
        events,
        endlessh_server,
        #[cfg(feature = "metrics")]
        metric_server,
        #[cfg(unix)]
        signal_handler,
        #[cfg(any(feature = "metrics", unix))]
        start_time,
    );
    Ok(())
}

fn main() {
    let args = &Args::parse();
    if let Err(e) = run(args) {
        log_stderr!("{}: {}", PROGRAM_NAME, e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_listen_address_is_repeatable() {
        for (args, expected) in [
            (&["endlessh-rs"][..], &["ip:0.0.0.0:2222"][..]),
            (
                &[
                    "endlessh-rs",
                    "--ssh-listen-address",
                    "ip4:0.0.0.0:22",
                    "--ssh-listen-address",
                    "ip6:[::]:22",
                ],
                &["ip4:0.0.0.0:22", "ip6:[::]:22"],
            ),
        ] {
            let args = Args::try_parse_from(args).unwrap();
            let addresses: Vec<_> = args
                .ssh_listen_address
                .iter()
                .map(|a| a.to_string())
                .collect();
            assert_eq!(addresses, expected);
        }
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn metrics_listen_address_is_repeatable() {
        let args = Args::try_parse_from(["endlessh-rs"]).unwrap();
        assert_eq!(args.metrics_listen_address, [ListenerAddress::Disabled]);

        let args = Args::try_parse_from([
            "endlessh-rs",
            "--metrics-listen-address=ip:127.0.0.1:9100",
            "--metrics-listen-address=unix:/tmp/metrics",
        ])
        .unwrap();
        assert_eq!(args.metrics_listen_address.len(), 2);
    }

    #[test]
    fn listener_addresses_are_parsed_strictly() {
        for valid in [
            "disabled",
            "ip:0.0.0.0:22",
            "ip:[::]:22",
            "ip4:0.0.0.0:22",
            "ip6:[::]:22",
        ] {
            let address = valid.parse::<ListenerAddress>().unwrap();
            assert_eq!(address.to_string(), valid);
        }
        for invalid in ["ip4:[::]:22", "ip6:192.0.2.1:22", "ip:22", "0.0.0.0:22"] {
            assert!(invalid.parse::<ListenerAddress>().is_err(), "{invalid}");
        }
    }
}
