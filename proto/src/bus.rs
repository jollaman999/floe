//! D-Bus for code that blocks: zbus has an async API only, and everything
//! here that talks to the bus does so from a thread that may wait.
//!
//! A connection's reading, its time limits and the services it offers run on
//! the zbus runtime of the thread that made it: by that thread while it is
//! inside [`block_on`], and by a helper thread otherwise. Connections made by
//! one thread would share that runtime, so a service on one that takes its
//! time would hold up the others, and the two threads would pass the runtime
//! back and forth at each call. [`Connection::open`] makes each connection on
//! a thread that ends right after: a connection then has a runtime of its
//! own, run by one helper thread for as long as it lives.
//!
//! None of this may be called from inside a service or a callback that zbus
//! runs: [`block_on`] panics there.

use std::future::poll_fn;
use std::io;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::thread;

use futures_core::Stream;
pub use zbus::block_on;
use zbus::connection::Builder;
use zbus::message::Type;
use zbus::names::{BusName, InterfaceName, MemberName};
use zbus::proxy::{CacheProperties, SignalStream};
use zbus::{AsyncDrop, DynamicType, Error, MatchRule, Message, MessageStream, ObjectPath, Result};

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";

/// Whether a call failed because no reply came within the connection's
/// `method_timeout`.
pub fn timed_out(e: &Error) -> bool {
    matches!(e, Error::InputOutput(e) if e.kind() == io::ErrorKind::TimedOut)
}

/// Whether a call failed because the connection to the bus ended: every
/// call over it does from then on.
pub fn ended(e: &Error) -> bool {
    matches!(e, Error::InputOutput(_)) && !timed_out(e)
}

/// Whether the service that was called answered with this error: that it has
/// no such object, say, or one of its own errors. Else nothing is known of
/// what was asked, as when the service is not there, did not start or does
/// not answer.
pub fn answered(e: &Error) -> bool {
    use zbus::fdo;
    match e {
        // The bus itself fails with none but the standard ones.
        Error::MethodError(..) => true,
        Error::FDO(e) => matches!(
            **e,
            fdo::Error::UnknownObject(_)
                | fdo::Error::UnknownInterface(_)
                | fdo::Error::UnknownProperty(_)
                | fdo::Error::UnknownMethod(_)
                | fdo::Error::AccessDenied(_)
                | fdo::Error::InvalidArgs(_)
        ),
        _ => false,
    }
}

/// A connection to a bus. A clone is the same connection, which goes once
/// the last one does, or when one is closed.
#[derive(Debug, Clone)]
pub struct Connection(zbus::Connection);

impl Connection {
    /// Connects to the session bus.
    pub fn session() -> Result<Self> {
        Self::open(Builder::session())
    }

    /// Connects to the system bus.
    pub fn system() -> Result<Self> {
        Self::open(Builder::system())
    }

    /// Connects as `builder` says, with a runtime of its own (see the module
    /// comment).
    pub fn open(builder: Builder<'_>) -> Result<Self> {
        thread::scope(|s| {
            thread::Builder::new()
                .name("bus-open".into())
                .spawn_scoped(s, || block_on(builder.build()))?
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("connecting panicked").into()))
        })
        .map(Self)
    }

    /// Calls a method and waits for its answer, for as long as the
    /// connection's time limit for calls allows, if it has one.
    pub fn call_method<'d, 'p, 'i, 'm, D, P, I, M, B>(
        &self,
        destination: Option<D>,
        path: P,
        interface: Option<I>,
        method: M,
        body: &B,
    ) -> Result<Message>
    where
        D: TryInto<BusName<'d>>,
        P: TryInto<ObjectPath<'p>>,
        I: TryInto<InterfaceName<'i>>,
        M: TryInto<MemberName<'m>>,
        D::Error: Into<Error>,
        P::Error: Into<Error>,
        I::Error: Into<Error>,
        M::Error: Into<Error>,
        B: serde::Serialize + DynamicType,
    {
        block_on(
            self.0
                .call_method(destination, path, interface, method, body),
        )
    }

    /// Closes the connection, for its clones too: what reads its messages
    /// comes to their end.
    pub fn close(self) -> Result<()> {
        block_on(self.0.close())
    }

    /// The connection for zbus's async API, with [`block_on`].
    pub fn inner(&self) -> &zbus::Connection {
        &self.0
    }
}

/// The next item of `stream`; `None` once it ended.
fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    block_on(poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)))
}

/// The messages of a connection as they come. It ends with the connection.
pub struct Messages(Option<MessageStream>);

impl Messages {
    /// The messages that match `rule` from now on, of which `queued` may
    /// wait to be read: a full queue holds up the connection's reading. The
    /// bus is told that they are wanted no more when this is dropped.
    pub fn matching(rule: MatchRule<'_>, conn: &Connection, queued: usize) -> Result<Self> {
        block_on(MessageStream::for_match_rule(
            rule,
            &conn.0,
            NonZeroUsize::new(queued),
        ))
        .map(|s| Self(Some(s)))
    }

    /// The signals of the service `name` from the object at `path` and those
    /// under it, from now on, `queued` as for [`Messages::matching`]. Only
    /// those its owner of now sends: any program on the bus can send one that
    /// looks the same, also straight to this connection, past the bus's own
    /// filter. A service that is not there gives none. Fails when the bus does
    /// not answer in time ([`timed_out`]).
    pub fn signals_of(
        conn: &Connection,
        name: &'static str,
        path: &'static str,
        queued: usize,
    ) -> Result<Self> {
        // Asked of the bus, which answers though the service hangs, and starts
        // one that is not running when it can.
        let ask = |r: Result<Message>| match r {
            Err(e) if timed_out(&e) => Err(e),
            r => Ok(r.ok()),
        };
        ask(conn.call_method(
            Some(BUS),
            BUS_PATH,
            Some(BUS),
            "StartServiceByName",
            &(name, 0u32),
        ))?;
        let owner = ask(conn.call_method(Some(BUS), BUS_PATH, Some(BUS), "GetNameOwner", &name))?;
        let from = owner
            .and_then(|m| m.body().deserialize::<String>().ok())
            .unwrap_or_else(|| name.to_owned());
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(from.as_str())
            .path_namespace(path)
            .build()?;
        Self::matching(rule, conn, queued)
    }

    /// Every message that comes to `conn` from now on.
    pub fn all(conn: &Connection) -> Self {
        Self(Some(MessageStream::from(&conn.0)))
    }
}

impl Iterator for Messages {
    type Item = Result<Message>;

    fn next(&mut self) -> Option<Self::Item> {
        next(self.0.as_mut()?)
    }
}

impl Drop for Messages {
    fn drop(&mut self) {
        if let Some(s) = self.0.take() {
            block_on(s.async_drop());
        }
    }
}

/// One interface of an object of a service. No property is cached.
#[derive(Debug, Clone)]
pub struct Proxy(zbus::Proxy<'static>);

impl Proxy {
    pub fn new(
        conn: &Connection,
        destination: &'static str,
        path: &'static str,
        interface: &'static str,
    ) -> Result<Self> {
        block_on(
            zbus::proxy::Builder::new(&conn.0)
                .destination(destination)
                .path(path)
                .interface(interface)
                .cache_properties(CacheProperties::No)
                .build(),
        )
        .map(Self)
    }

    pub fn get_property<T>(&self, name: &str) -> Result<T>
    where
        T: serde::de::DeserializeOwned + zbus::Type,
    {
        block_on(self.0.get_property(name))
    }

    pub fn call<B, R>(&self, method: &str, body: &B) -> Result<R>
    where
        B: serde::Serialize + DynamicType,
        R: for<'d> zbus::wire::DynamicDeserialize<'d>,
    {
        block_on(self.0.call(method, body))
    }

    /// The signals named `name` from now on.
    pub fn receive_signal(&self, name: &'static str) -> Result<Signals> {
        block_on(self.0.receive_signal(name)).map(|s| Signals(Some(s)))
    }

    /// Every signal of the interface from now on.
    pub fn receive_all_signals(&self) -> Result<Signals> {
        block_on(self.0.receive_all_signals()).map(|s| Signals(Some(s)))
    }
}

/// The signals of a [`Proxy`] as they come. They end with the connection.
pub struct Signals(Option<SignalStream<'static>>);

impl Iterator for Signals {
    type Item = Message;

    fn next(&mut self) -> Option<Self::Item> {
        next(self.0.as_mut()?)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        if let Some(s) = self.0.take() {
            block_on(s.async_drop());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    const NAME: &str = "org.floe.Test";
    const PATH: &str = "/org/floe/Test";

    /// A bus of the test's own.
    struct Bus {
        daemon: Child,
        address: String,
    }

    impl Bus {
        /// `None` where there is no `dbus-daemon`.
        fn start() -> Option<Bus> {
            let mut daemon = match Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
            {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("no dbus-daemon here ({e}): not looked at");
                    return None;
                }
            };
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            let address = address.trim().to_owned();
            Some(Bus { daemon, address })
        }

        fn connect(&self) -> Connection {
            Connection::open(Builder::address(self.address.as_str())).unwrap()
        }

        /// A service that answers `Echo`, fails `Standard`, `Bare` and
        /// `Own`, and never answers anything else.
        fn serve(&self) -> Connection {
            let conn = self.connect();
            block_on(conn.inner().request_name(NAME)).unwrap();
            let calls = Messages::all(&conn);
            let served = conn.clone();
            thread::spawn(move || {
                for m in calls.flatten() {
                    let h = m.header();
                    if h.message_type() != Type::MethodCall {
                        continue;
                    }
                    let c = served.inner();
                    let _ = match h.member().unwrap().as_str() {
                        "Echo" => {
                            let n: u32 = m.body().deserialize().unwrap();
                            block_on(c.reply(&h, &n))
                        }
                        "Standard" => block_on(c.reply_error(
                            &h,
                            "org.freedesktop.DBus.Error.Failed",
                            &"Invalid state",
                        )),
                        "Bare" => {
                            block_on(c.reply_error(&h, "org.freedesktop.DBus.Error.Failed", &()))
                        }
                        "Own" => block_on(c.reply_error(&h, "org.floe.Error.Busy", &"busy")),
                        _ => Ok(()),
                    };
                }
            });
            conn
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    fn call(conn: &Connection, to: &str, method: &str) -> Result<Message> {
        conn.call_method(Some(to), PATH, Some(NAME), method, &7u32)
    }

    #[test]
    fn a_failed_call_says_the_name_and_the_text_of_the_error() {
        let Some(bus) = Bus::start() else { return };
        let _service = bus.serve();
        let conn = bus.connect();
        let echo = call(&conn, NAME, "Echo").unwrap();
        assert_eq!(echo.body().deserialize::<u32>().unwrap(), 7);
        let says = |to, method| call(&conn, to, method).unwrap_err().to_string();
        assert_eq!(
            says(NAME, "Standard"),
            "org.freedesktop.DBus.Error.Failed: Invalid state"
        );
        assert_eq!(says(NAME, "Own"), "org.floe.Error.Busy: busy");
        let bare = says(NAME, "Bare");
        assert!(
            bare.starts_with("org.freedesktop.DBus.Error.Failed"),
            "{bare}"
        );
        // What `prio` takes for a service that is not there.
        let gone = says("org.floe.Gone", "Echo");
        assert!(
            gone.starts_with("org.freedesktop.DBus.Error.ServiceUnknown: "),
            "{gone}"
        );
    }

    #[test]
    fn a_call_that_is_not_answered_fails_as_timed_out() {
        let Some(bus) = Bus::start() else { return };
        let _service = bus.serve();
        let limit = Duration::from_millis(300);
        let conn =
            Connection::open(Builder::address(bus.address.as_str()).method_timeout(limit)).unwrap();
        let started = Instant::now();
        let e = call(&conn, NAME, "Silent").unwrap_err();
        let took = started.elapsed();
        assert!(
            matches!(&e, Error::InputOutput(e) if e.kind() == io::ErrorKind::TimedOut),
            "{e:?}"
        );
        assert!(took >= limit && took < limit * 10, "{took:?}");
        // The connection goes on.
        assert!(call(&conn, NAME, "Echo").is_ok());
    }

    #[test]
    fn signals_of_a_service_are_not_taken_from_another_program() {
        let Some(bus) = Bus::start() else { return };
        let service = bus.serve();
        let conn = bus.connect();
        let other = bus.connect();
        let signals = Messages::signals_of(&conn, NAME, PATH, 4).unwrap();
        let me = conn.inner().unique_name().unwrap().to_string();
        let send = |from: &Connection, to: Option<&str>, n: u32| {
            block_on(from.inner().emit_signal(to, PATH, NAME, "Tick", &n)).unwrap();
        };
        // To everyone, and straight to this connection.
        send(&other, None, 1);
        send(&other, Some(&me), 2);
        send(&service, None, 3);
        send(&service, Some(&me), 4);
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for m in signals.flatten() {
                let _ = tx.send(m.body().deserialize::<u32>().unwrap());
            }
        });
        let wait = Duration::from_secs(5);
        assert_eq!(rx.recv_timeout(wait), Ok(3));
        assert_eq!(rx.recv_timeout(wait), Ok(4));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        conn.close().unwrap();
    }

    #[test]
    fn signals_come_in_order_past_a_full_queue_and_end_with_the_connection() {
        const SIGNALS: u32 = 500;
        let Some(bus) = Bus::start() else { return };
        let service = bus.serve();
        let conn = bus.connect();
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path_namespace(PATH)
            .build()
            .unwrap();
        let signals = Messages::matching(rule, &conn, 4).unwrap();
        for n in 0..SIGNALS {
            block_on(
                service
                    .inner()
                    .emit_signal(None::<&str>, PATH, NAME, "Tick", &n),
            )
            .unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            for m in signals {
                let Ok(m) = m else { break };
                tx.send(m.body().deserialize::<u32>().unwrap()).unwrap();
            }
        });
        let wait = Duration::from_secs(5);
        for n in 0..SIGNALS {
            assert_eq!(rx.recv_timeout(wait), Ok(n));
        }
        conn.clone().close().unwrap();
        assert_eq!(
            rx.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        reader.join().unwrap();
        assert!(call(&conn, NAME, "Echo").is_err());
    }

    #[test]
    fn the_messages_end_when_the_bus_goes() {
        let Some(bus) = Bus::start() else { return };
        let conn = bus.connect();
        let messages = Messages::all(&conn);
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for m in messages {
                if m.is_err() {
                    break;
                }
            }
            let _ = tx.send(());
        });
        drop(bus);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(()));
    }
}
