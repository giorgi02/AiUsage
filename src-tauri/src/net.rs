//! The HTTP agent every request of the widget goes through.
//!
//! ureq tries a host's addresses one after another, in the resolver's order (IPv6 first on
//! most systems), and gives each one half of the time that is left. On a network whose IPv6
//! is announced but doesn't work, a host with many AAAA records (registry.npmjs.org has 12)
//! uses up the whole timeout before the first IPv4 address is tried, and ureq keeps only the
//! first 16 addresses, so a host with 16 AAAA records would have no IPv4 address left at all.
//!
//! This module replaces those two steps with what browsers and curl do (Happy Eyeballs,
//! RFC 8305):
//!
//! - [`MixedResolver`] alternates the address families before the list is cut ([`interleave`]);
//! - [`RacingTcp`] starts a connection attempt every [`ATTEMPT_DELAY`] (at once when the one
//!   before failed) and keeps the first that connects ([`race`]).
//!
//! So a broken family costs one [`ATTEMPT_DELAY`], whichever family it is, and no family is
//! preferred by hand: the resolver's first address is still tried first.
//!
//! Everything else (TLS, a CONNECT proxy from the environment) is ureq's own chain. The
//! `ureq::unversioned` API used here isn't covered by semver: an ureq upgrade that changes it
//! fails to compile, it can't change behaviour silently.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{mpsc, Arc, Weak};
use std::time::{Duration, Instant};

use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ArrayVec, DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
    RustlsConnector, ShutdownHandle, Transport,
};
use ureq::Error;

/// Time for a whole request: resolving, connecting, TLS and the answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// How long one connection attempt is given before the next address is tried alongside it
/// (RFC 8305's recommended "Connection Attempt Delay").
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// A new agent. One per request on purpose: an agent kept around would hold idle connections
/// (and their buffers) open between refreshes that are minutes apart.
pub fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_TIMEOUT))
        .http_status_as_error(false)
        .build();
    // ureq's default chain with `RacingTcp` in place of its `TcpConnector`.
    let connector = ()
        .chain(ConnectProxyConnector::default())
        .chain(RacingTcp)
        .chain(RustlsConnector::default());
    ureq::Agent::with_parts(config, connector, MixedResolver)
}

/// Reorders `addrs` so the two address families alternate, starting with the family of the
/// first address (the system's preference). The order inside each family is kept.
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first_is_v4) = addrs.first().map(SocketAddr::is_ipv4) else {
        return addrs;
    };
    let total = addrs.len();
    let (mut preferred, mut other): (VecDeque<_>, VecDeque<_>) =
        addrs.into_iter().partition(|a| a.is_ipv4() == first_is_v4);
    let mut out = Vec::with_capacity(total);
    while !preferred.is_empty() || !other.is_empty() {
        out.extend(preferred.pop_front());
        out.extend(other.pop_front());
    }
    out
}

/// Connects to the first of `addrs` that answers. The attempts run side by side: the next one
/// starts `delay` after the one before it, or at once when nothing is in flight any more.
/// `budget` limits the whole race; running out of it is an `ErrorKind::TimedOut`. When every
/// address fails, the last failure is returned.
///
/// Each attempt is a short-lived thread blocked in `connect`. An attempt that loses ends on
/// its own (at the latest when `budget` is over) and its connection is dropped.
fn race<T: Send + 'static>(
    addrs: &[SocketAddr],
    budget: Option<Duration>,
    delay: Duration,
    connect: impl Fn(SocketAddr, Option<Duration>) -> io::Result<T> + Send + Sync + 'static,
) -> io::Result<T> {
    let start = Instant::now();
    let deadline = budget.map(|b| start + b);
    let left = |now: Instant| deadline.map(|d| d.saturating_duration_since(now));

    // The usual case off dual-stack hosts (and every localhost test): nothing to race.
    if let [only] = addrs {
        return connect(*only, left(start));
    }

    let connect = Arc::new(connect);
    let (tx, rx) = mpsc::channel::<io::Result<T>>();
    let mut pending = addrs.iter().copied();
    let mut upcoming = pending.next();
    let mut in_flight = 0usize;
    let mut next_start = start;
    let mut last_err = io::Error::new(io::ErrorKind::ConnectionRefused, "no address to connect to");

    loop {
        let now = Instant::now();
        if left(now).is_some_and(|l| l.is_zero()) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if let Some(addr) = upcoming.filter(|_| in_flight == 0 || now >= next_start) {
            upcoming = pending.next();
            next_start = now + delay;
            let (connect, tx, limit) = (connect.clone(), tx.clone(), left(now));
            let spawned = std::thread::Builder::new()
                .name("connect".into())
                .stack_size(64 * 1024)
                .spawn(move || {
                    // The receiver is gone when another attempt won: the stream just closes.
                    let _ = tx.send(connect(addr, limit));
                });
            match spawned {
                Ok(_) => in_flight += 1,
                Err(e) => last_err = e,
            }
            continue;
        }
        if in_flight == 0 {
            return Err(last_err);
        }
        // Wait for a result, but no longer than until the next attempt is due or time is up.
        let wake = match (upcoming.map(|_| next_start), deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let result = match wake {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(now)) {
                Ok(r) => r,
                Err(_) => continue,
            },
            // `tx` lives until this function returns, so `recv` can't fail.
            None => match rx.recv() {
                Ok(r) => r,
                Err(_) => return Err(last_err),
            },
        };
        match result {
            Ok(conn) => return Ok(conn),
            Err(e) => {
                in_flight -= 1;
                last_err = e;
            }
        }
    }
}

/// Resolves like ureq's `DefaultResolver`, but mixes the address families before cutting the
/// list to ureq's fixed size.
#[derive(Debug)]
struct MixedResolver;

impl Resolver for MixedResolver {
    fn resolve(&self, uri: &Uri, _config: &Config, timeout: NextTimeout) -> Result<ResolvedSocketAddrs, Error> {
        let target = uri
            .scheme()
            .zip(uri.authority())
            .and_then(|(scheme, authority)| DefaultResolver::host_and_port(scheme, authority))
            .ok_or(Error::HostNotFound)?;

        let found: Vec<SocketAddr> = if timeout.after.is_not_happening() {
            target.to_socket_addrs()?.collect()
        } else {
            // The system lookup can't be given a timeout, so it runs on a thread that is left
            // behind when it takes too long.
            let (tx, rx) = mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let _ = tx.send(target.to_socket_addrs().map(Iterator::collect));
            });
            match rx.recv_timeout(*timeout.after) {
                Ok(found) => found?,
                Err(_) => return Err(Error::Timeout(timeout.reason)),
            }
        };

        let mut out = self.empty();
        fill(&mut out, interleave(found));
        if out.is_empty() {
            return Err(Error::HostNotFound);
        }
        Ok(out)
    }
}

/// Copies as many of `addrs` as `out` can hold.
fn fill<const N: usize>(out: &mut ArrayVec<SocketAddr, N>, addrs: Vec<SocketAddr>) {
    for addr in addrs {
        if out.try_push(addr).is_err() {
            break;
        }
    }
}

/// Opens the TCP connection for ureq's connector chain by racing the resolved addresses.
#[derive(Debug)]
struct RacingTcp;

impl<In: Transport> Connector<In> for RacingTcp {
    type Out = Either<In, Tcp>;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, Error> {
        // A connector earlier in the chain (the CONNECT proxy) already has a connection.
        if chained.is_some() {
            return Ok(chained.map(Either::A));
        }
        let config = details.config;
        let no_delay = config.no_delay();
        let budget = details.timeout.not_zero().map(|d| *d);

        let stream = race(&details.addrs, budget, ATTEMPT_DELAY, move |addr, limit| {
            let stream = match limit {
                Some(limit) => TcpStream::connect_timeout(&addr, limit.max(Duration::from_millis(1)))?,
                None => TcpStream::connect(addr)?,
            };
            if no_delay {
                stream.set_nodelay(true)?;
            }
            Ok(stream)
        })
        .map_err(|e| io_error(e, details.timeout))?;

        let stream = Arc::new(stream);
        // Lets `Agent::shutdown` interrupt this connection, as ureq's own connector does.
        (details.register_shutdown)(Arc::downgrade(&stream) as Weak<dyn ShutdownHandle>)?;
        let buffers = LazyBuffers::new(config.input_buffer_size(), config.output_buffer_size());
        Ok(Some(Either::B(Tcp { stream, buffers })))
    }
}

/// A timeout of the socket (`WouldBlock` on Unix) becomes ureq's timeout error.
fn io_error(e: io::Error, timeout: NextTimeout) -> Error {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout(timeout.reason),
        _ => Error::Io(e),
    }
}

/// A plain TCP connection as ureq's `Transport`. ureq has one, but doesn't export it.
struct Tcp {
    stream: Arc<TcpStream>,
    buffers: LazyBuffers,
}

impl std::fmt::Debug for Tcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tcp").field("addr", &self.stream.peer_addr().ok()).finish()
    }
}

impl Transport for Tcp {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let timeout = timeout.for_write();
        if (*timeout.after).is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        self.stream.set_write_timeout(timeout.not_zero().map(|d| *d))?;
        let output = &self.buffers.output()[..amount];
        (&*self.stream).write_all(output).map_err(|e| io_error(e, timeout))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let timeout = timeout.for_read();
        if (*timeout.after).is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        let limit = timeout.not_zero().map(|d| *d);
        let started = Instant::now();
        let amount = loop {
            // Recomputed on every pass: a read interrupted by a signal must not start the
            // timeout over.
            let left = limit.map(|l| l.saturating_sub(started.elapsed()));
            if left.is_some_and(|l| l.is_zero()) {
                return Err(Error::Timeout(timeout.reason));
            }
            self.stream.set_read_timeout(left)?;
            match (&*self.stream).read(self.buffers.input_append_buf()) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_error(e, timeout)),
                Ok(n) => break n,
            }
        };
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    /// Open means: nothing to read (no stray bytes, not closed by the server).
    fn is_open(&mut self) -> bool {
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let idle = matches!((&*self.stream).read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock);
        idle && self.stream.set_nonblocking(false).is_ok()
    }
}

impl Drop for Tcp {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const DELAY: Duration = Duration::from_millis(100);

    fn v4(n: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, n], 443))
    }
    fn v6(n: u16) -> SocketAddr {
        SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, n], 443))
    }

    /// What an address does in a scripted race.
    #[derive(Clone, Copy)]
    enum Peer {
        /// Connects after this many ms.
        Up(u64),
        /// Refuses after this many ms.
        Refuses(u64),
        /// Never answers: the attempt lasts as long as it is allowed to.
        Silent,
    }

    /// Races `peers` (address, behaviour); returns the result, the time it took and the
    /// addresses that were tried, in order.
    fn run(peers: &[(SocketAddr, Peer)], budget: Option<Duration>) -> (io::Result<SocketAddr>, Duration, Vec<SocketAddr>) {
        let addrs: Vec<SocketAddr> = peers.iter().map(|p| p.0).collect();
        let peers = peers.to_vec();
        let tried = Arc::new(Mutex::new(Vec::new()));
        let log = tried.clone();
        let start = Instant::now();
        let result = race(&addrs, budget, DELAY, move |addr, limit| {
            log.lock().unwrap().push(addr);
            let ms = Duration::from_millis;
            match peers.iter().find(|p| p.0 == addr).unwrap().1 {
                Peer::Up(t) => {
                    std::thread::sleep(ms(t));
                    Ok(addr)
                }
                Peer::Refuses(t) => {
                    std::thread::sleep(ms(t));
                    Err(io::ErrorKind::ConnectionRefused.into())
                }
                Peer::Silent => {
                    std::thread::sleep(limit.unwrap_or(ms(3000)));
                    Err(io::ErrorKind::TimedOut.into())
                }
            }
        });
        let took = start.elapsed();
        let tried = tried.lock().unwrap().clone();
        (result, took, tried)
    }

    #[test]
    fn interleave_alternates_families_from_the_first_one() {
        // The registry.npmjs.org shape: every AAAA record first.
        let mixed = interleave(vec![v6(1), v6(2), v6(3), v4(1), v4(2)]);
        assert_eq!(mixed, [v6(1), v4(1), v6(2), v4(2), v6(3)]);
        // A system that prefers IPv4 keeps IPv4 first.
        assert_eq!(interleave(vec![v4(1), v4(2), v6(1)]), [v4(1), v6(1), v4(2)]);
        assert_eq!(interleave(vec![v4(1), v4(2)]), [v4(1), v4(2)]);
        assert_eq!(interleave(vec![]), []);
    }

    #[test]
    fn resolved_list_keeps_both_families_when_one_alone_would_fill_it() {
        // 16 AAAA records then the A records: cut as-is, no IPv4 address would be left.
        let found: Vec<SocketAddr> = (0..16).map(v6).chain((0..4).map(v4)).collect();
        let mut out = MixedResolver.empty();
        fill(&mut out, interleave(found));
        assert_eq!(out.len(), 16);
        assert_eq!(out[..4], [v6(0), v4(0), v6(1), v4(1)]);
        assert_eq!(out.iter().filter(|a| a.is_ipv4()).count(), 4);
    }

    #[test]
    fn a_silent_first_address_costs_one_delay() {
        // IPv6 announced but dead: the reason this module exists.
        let (result, took, tried) =
            run(&[(v6(1), Peer::Silent), (v4(1), Peer::Up(10)), (v6(2), Peer::Silent)], Some(Duration::from_secs(20)));
        assert_eq!(result.unwrap(), v4(1));
        assert_eq!(tried, [v6(1), v4(1)]);
        assert!(took >= DELAY && took < DELAY * 4, "took {took:?}");
    }

    #[test]
    fn a_working_first_address_is_the_only_one_tried() {
        let (result, took, tried) = run(&[(v6(1), Peer::Up(10)), (v4(1), Peer::Up(0))], Some(Duration::from_secs(20)));
        assert_eq!(result.unwrap(), v6(1));
        assert_eq!(tried, [v6(1)]);
        assert!(took < DELAY, "took {took:?}");
    }

    #[test]
    fn a_refusal_moves_on_without_waiting_for_the_delay() {
        let (result, took, tried) =
            run(&[(v6(1), Peer::Refuses(0)), (v4(1), Peer::Refuses(0)), (v6(2), Peer::Up(0))], Some(Duration::from_secs(20)));
        assert_eq!(result.unwrap(), v6(2));
        assert_eq!(tried, [v6(1), v4(1), v6(2)]);
        assert!(took < DELAY, "took {took:?}");
    }

    #[test]
    fn a_slow_first_address_still_wins_when_it_answers_first() {
        // Slower than the delay, but faster than the second address.
        let (result, _, tried) = run(&[(v6(1), Peer::Up(150)), (v4(1), Peer::Up(400))], Some(Duration::from_secs(20)));
        assert_eq!(result.unwrap(), v6(1));
        assert_eq!(tried, [v6(1), v4(1)]);
    }

    #[test]
    fn every_address_failing_returns_the_last_failure() {
        let (result, took, tried) = run(&[(v6(1), Peer::Refuses(0)), (v4(1), Peer::Refuses(20))], Some(Duration::from_secs(20)));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
        assert_eq!(tried.len(), 2);
        assert!(took < Duration::from_secs(2), "took {took:?}");
    }

    #[test]
    fn nothing_answering_ends_at_the_budget() {
        let budget = Duration::from_millis(400);
        let (result, took, tried) = run(&[(v6(1), Peer::Silent), (v4(1), Peer::Silent), (v6(2), Peer::Silent)], Some(budget));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(tried, [v6(1), v4(1), v6(2)]);
        assert!(took >= budget && took < budget * 3, "took {took:?}");
    }

    #[test]
    fn a_single_address_gets_the_whole_budget_on_the_calling_thread() {
        let caller = std::thread::current().id();
        let got = race(&[v4(1)], Some(Duration::from_secs(5)), DELAY, move |addr, limit| {
            assert_eq!(std::thread::current().id(), caller);
            assert!(limit.unwrap() > Duration::from_secs(4));
            Ok(addr)
        });
        assert_eq!(got.unwrap(), v4(1));
    }

    #[test]
    fn no_budget_waits_for_an_answer() {
        let (result, _, _) = run(&[(v6(1), Peer::Refuses(50)), (v4(1), Peer::Up(250))], None);
        assert_eq!(result.unwrap(), v4(1));
    }

    /// Both real pieces together against real sockets: "localhost" resolves to ::1 and
    /// 127.0.0.1, the server listens on IPv4 only, and the request must still arrive.
    #[test]
    fn request_reaches_a_server_that_listens_on_one_family_only() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let mut seen = Vec::new();
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = conn.read(&mut buf).unwrap();
                assert!(n > 0, "request ended early");
                seen.extend_from_slice(&buf[..n]);
            }
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
        });
        let start = Instant::now();
        let mut resp = agent().get(&format!("http://localhost:{port}/x")).call().unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(resp.body_mut().read_to_string().unwrap(), "ok");
        assert!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
        server.join().unwrap();
    }
}
