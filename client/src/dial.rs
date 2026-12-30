//! Where the server is, and getting to it: an address, or a name, which is
//! looked up again each time the client connects, so that a server that came
//! to another address is found there.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// Longest wait for the server to take the connection, at one address.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The same at an address of a name that has more left to try.
const NEXT_AFTER: Duration = Duration::from_secs(2);
/// Longest all addresses of a name are tried in one go.
const ALL_TIMEOUT: Duration = Duration::from_secs(8);
/// Longest one try waits for a name to be looked up. The system may take
/// longer: the next try then goes on waiting for the same answer.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a quit request is looked for meanwhile.
const QUIT_POLL: Duration = Duration::from_millis(100);

/// Where the server is; TCP control and UDP motion use the same port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Server {
    At(SocketAddr),
    Named { host: String, port: u16 },
}

impl From<SocketAddr> for Server {
    fn from(addr: SocketAddr) -> Server {
        Server::At(addr)
    }
}

impl fmt::Display for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Server::At(addr) => addr.fmt(f),
            // An IPv6 address with the name of its interface.
            Server::Named { host, port } if host.contains(':') => write!(f, "[{host}]:{port}"),
            Server::Named { host, port } => write!(f, "{host}:{port}"),
        }
    }
}

impl Server {
    /// Reads `HOST` or `HOST:PORT`; an error when it cannot be one. A name is
    /// not looked up: whether it is known now says nothing of later.
    pub fn parse(s: &str) -> Result<Server, String> {
        if let Ok(ip) = s.parse::<IpAddr>() {
            return Ok(SocketAddr::new(ip, proto::DEFAULT_PORT).into());
        }
        let (host, port) = match s.rsplit_once(':') {
            // Else the colons are those of an IPv6 address without a port.
            Some((h, p)) if !h.contains(':') || h.ends_with(']') => match p.parse::<u16>() {
                Ok(port) if port != 0 => (h, port),
                _ => return Err(format!("the port {p:?} is not a number from 1 to 65535")),
            },
            _ => (s, proto::DEFAULT_PORT),
        };
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(SocketAddr::new(ip, port).into());
        }
        // Numbers alone are an address too, as the system reads it.
        if !host.is_empty() && host.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return (host, port)
                .to_socket_addrs()
                .map_err(|e| e.to_string())?
                .next()
                .map(Server::At)
                .ok_or_else(|| "no address".to_string());
        }
        let scoped = |h: &str| {
            h.split_once('%')
                .is_some_and(|(ip, zone)| ip.parse::<Ipv6Addr>().is_ok() && !zone.is_empty())
        };
        let labels = host.strip_suffix('.').unwrap_or(host);
        let named = labels.len() <= 253
            && labels
                .split('.')
                .all(|l| !l.is_empty() && l.chars().count() <= 63)
            && !host.contains(|c: char| c.is_whitespace() || c.is_control() || ":[]/%".contains(c));
        if !named && !scoped(host) {
            return Err("neither an address nor a host name".into());
        }
        Ok(Server::Named {
            host: host.to_string(),
            port,
        })
    }
}

type Found = io::Result<Vec<SocketAddr>>;

/// Connects to the server, try after try.
#[derive(Default)]
pub(crate) struct Dialer {
    /// The answer of a name still being looked up.
    asked: Option<Receiver<Found>>,
    /// Why the name was not known last, while it is not: said again while
    /// the next answer takes its time.
    unknown: Option<String>,
    /// The address that took the last connection, and whether the server
    /// answered there: then it goes first at the next try, else last.
    last: Option<(SocketAddr, bool)>,
}

impl Dialer {
    /// Connects to `server`; returns the address it was reached at too. The
    /// addresses of a name are tried one after the other. Gives up early
    /// once `quit` says so.
    pub(crate) fn connect(
        &mut self,
        server: &Server,
        quit: &dyn Fn() -> bool,
    ) -> io::Result<(TcpStream, SocketAddr)> {
        let (host, port) = match server {
            Server::At(addr) => {
                return Ok((TcpStream::connect_timeout(addr, CONNECT_TIMEOUT)?, *addr));
            }
            Server::Named { host, port } => (host, *port),
        };
        let mut addrs = self
            .look_up(host, port, quit)
            .map_err(|e| io::Error::other(format!("looking up {host}: {e}")))?;
        addrs.sort_by_key(|a| match self.last {
            Some((last, answered)) if last == *a => 2 * u8::from(!answered),
            _ => 1,
        });
        let until = Instant::now() + ALL_TIMEOUT;
        let mut failed: Vec<(SocketAddr, io::Error)> = Vec::new();
        for (i, addr) in addrs.iter().enumerate() {
            if quit() {
                break;
            }
            let wait = patience(
                addrs.len() - i,
                until.saturating_duration_since(Instant::now()),
            );
            match TcpStream::connect_timeout(addr, wait) {
                Ok(stream) => {
                    self.last = Some((*addr, false));
                    return Ok((stream, *addr));
                }
                Err(e) => failed.push((*addr, e)),
            }
        }
        Err(why_none(&failed))
    }

    /// The server answered at the address [`Dialer::connect`] last returned.
    pub(crate) fn answered(&mut self) {
        if let Some((_, answered)) = &mut self.last {
            *answered = true;
        }
    }

    /// The addresses of `host`, looked up on a thread of its own: the system
    /// may take half a minute while the network is down.
    fn look_up(&mut self, host: &str, port: u16, quit: &dyn Fn() -> bool) -> Found {
        let asked = match self.asked.take() {
            Some(asked) => asked,
            None => {
                let (tx, rx) = mpsc::channel();
                let host = host.to_string();
                thread::Builder::new()
                    .name("look up".into())
                    .spawn(move || tx.send(addresses(&host, port)))?;
                rx
            }
        };
        let until = Instant::now() + LOOKUP_TIMEOUT;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match asked.recv_timeout(left.min(QUIT_POLL)) {
                Ok(Ok(addrs)) if addrs.is_empty() => return Err(io::Error::other("no address")),
                Ok(found) => {
                    self.unknown = found.as_ref().err().map(|e| e.to_string());
                    return found;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("stopped"));
                }
                Err(RecvTimeoutError::Timeout) if left.is_zero() || quit() => {
                    self.asked = Some(asked);
                    let why = self.unknown.as_deref().unwrap_or("no answer yet");
                    return Err(io::Error::other(why));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

fn addresses(host: &str, port: u16) -> Found {
    #[cfg(test)]
    if let Some(found) = tests::named(host, port) {
        return found;
    }
    Ok((host, port).to_socket_addrs()?.collect())
}

/// How long to wait at the next of `more` addresses, with `left` for all.
fn patience(more: usize, left: Duration) -> Duration {
    let wait = if more > 1 {
        NEXT_AFTER.min(left / more as u32)
    } else {
        CONNECT_TIMEOUT.min(left)
    };
    // Zero is not taken for a wait.
    wait.max(Duration::from_millis(100))
}

/// Why no address of a name took the connection: every one with its error,
/// of the kind of the last one the network has a way to (a computer without
/// IPv6 has none to such an address, which says nothing of the server).
fn why_none(failed: &[(SocketAddr, io::Error)]) -> io::Error {
    let no_way = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::NetworkDown
                | io::ErrorKind::AddrNotAvailable
        )
    };
    let kind = failed
        .iter()
        .rfind(|(_, e)| !no_way(e))
        .or(failed.last())
        .map_or(io::ErrorKind::Interrupted, |(_, e)| e.kind());
    let each: Vec<String> = failed.iter().map(|(a, e)| format!("{a}: {e}")).collect();
    io::Error::new(kind, each.join("; "))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Mutex;

    /// What the names of the tests stand for: `None` for one not known.
    static NAMES: Mutex<Vec<(String, Option<Vec<IpAddr>>)>> = Mutex::new(Vec::new());

    /// Has `host`, a name one test alone uses, stand for `ips` from now on.
    pub(crate) fn name(host: &str, ips: Option<&[&str]>) {
        let ips = ips.map(|ips| ips.iter().map(|ip| ip.parse().unwrap()).collect());
        let mut names = NAMES.lock().unwrap();
        names.retain(|(h, _)| h != host);
        names.push((host.into(), ips));
    }

    pub(super) fn named(host: &str, port: u16) -> Option<Found> {
        if host == "slow.test" {
            thread::sleep(Duration::from_millis(1500));
        }
        let names = NAMES.lock().unwrap();
        let (_, ips) = names.iter().find(|(h, _)| h == host)?;
        Some(match ips {
            Some(ips) => Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()),
            None => Err(io::Error::other("not known")),
        })
    }

    fn to(host: &str, port: u16) -> Server {
        Server::Named {
            host: host.into(),
            port,
        }
    }

    #[test]
    fn an_address_is_read_and_a_name_kept() {
        let at = |s: &str| Server::At(s.parse().unwrap());
        for (s, want) in [
            ("192.0.2.101", at("192.0.2.101:24900")),
            ("192.0.2.101:7", at("192.0.2.101:7")),
            ("::1", at("[::1]:24900")),
            ("fe80::1", at("[fe80::1]:24900")),
            ("[::1]", at("[::1]:24900")),
            ("[::1]:7", at("[::1]:7")),
            ("no-such-host.invalid", to("no-such-host.invalid", 24900)),
            ("my_pc:7", to("my_pc", 7)),
            ("nas.example.com.", to("nas.example.com.", 24900)),
            ("\u{c9d1}-pc", to("\u{c9d1}-pc", 24900)),
            ("fe80::1%eth0", to("fe80::1%eth0", 24900)),
            ("[fe80::1%eth0]:7", to("fe80::1%eth0", 7)),
        ] {
            assert_eq!(Server::parse(s), Ok(want), "{s:?}");
        }
        for bad in [
            "",
            ":7",
            "host:",
            "host:x",
            "host:0",
            "host:65536",
            "host:1:2",
            "192.0.2.101:65536",
            "[::1]:0",
            "[::1",
            "a b",
            "a..b",
            ".host",
            "http://host",
        ] {
            assert!(Server::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(to("fe80::1%eth0", 7).to_string(), "[fe80::1%eth0]:7");
        assert_eq!(to("desk.lan", 7).to_string(), "desk.lan:7");
    }

    #[test]
    fn the_next_address_of_a_name_is_tried_and_the_one_that_answered_goes_first() {
        let v4 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = v4.local_addr().unwrap().port();
        // Nothing listens at the first, whether there is IPv6 or not.
        name("two.test", Some(&["::1", "127.0.0.1"]));
        let mut d = Dialer::default();
        let (_, at) = d.connect(&to("two.test", port), &|| false).unwrap();
        assert_eq!(at, v4.local_addr().unwrap());
        // Another listens at the first now.
        let Ok(v6) = TcpListener::bind(("::1", port)) else {
            return;
        };
        let v6 = v6.local_addr().unwrap();
        // The last one took the connection and was not the server.
        let (_, at) = d.connect(&to("two.test", port), &|| false).unwrap();
        assert_eq!(at, v6);
        d.answered();
        name("two.test", Some(&["127.0.0.1", "::1"]));
        let (_, at) = d.connect(&to("two.test", port), &|| false).unwrap();
        assert_eq!(at, v6);
    }

    #[test]
    fn an_address_without_an_answer_holds_the_others_up_for_a_bounded_time() {
        assert_eq!(patience(1, ALL_TIMEOUT), CONNECT_TIMEOUT);
        for n in 1..=40 {
            let mut left = ALL_TIMEOUT;
            for more in (1..=n).rev() {
                let wait = patience(more, left);
                assert!(!wait.is_zero());
                left = left.saturating_sub(wait);
            }
        }
        assert_eq!(patience(2, ALL_TIMEOUT), NEXT_AFTER);
        assert_eq!(patience(1, ALL_TIMEOUT - NEXT_AFTER), CONNECT_TIMEOUT);
    }

    #[test]
    fn a_slow_look_up_ends_at_once_for_a_quit_and_its_answer_is_kept() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        name("slow.test", Some(&["127.0.0.1"]));
        let to = to("slow.test", l.local_addr().unwrap().port());
        let mut d = Dialer::default();
        let started = Instant::now();
        let e = d.connect(&to, &|| true).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1), "{e}");
        assert_eq!(e.to_string(), "looking up slow.test: no answer yet");
        assert!(d.asked.is_some());
        assert!(d.connect(&to, &|| false).is_ok());
        assert!(d.asked.is_none());
        // Once it is not known, that is what is said while it is asked again.
        name("slow.test", None);
        for quit in [false, true] {
            let e = d.connect(&to, &|| quit).unwrap_err();
            assert_eq!(e.to_string(), "looking up slow.test: not known");
        }
        assert!(d.asked.is_some());
    }

    #[test]
    fn a_name_that_cannot_be_reached_says_every_address_and_the_kind_that_tells_most() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let e = why_none(&[
            (a("192.0.2.1:7"), io::ErrorKind::ConnectionRefused.into()),
            (a("[::1]:7"), io::ErrorKind::NetworkUnreachable.into()),
        ]);
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
        let said = e.to_string();
        assert!(
            said.contains("192.0.2.1:7: ") && said.contains("[::1]:7: "),
            "{said}"
        );
    }
}
