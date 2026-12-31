//! Copies of sockets that the programs started later do not inherit,
//! datagrams sent from a local address of the sender's choosing, the DSCP
//! mark of the sockets the input goes through, and what a TCP connection has
//! on its way.
//!
//! On Windows `try_clone` makes the copy from the socket's protocol info, and
//! that copy is inheritable although std makes the socket itself not so. A
//! window the tray opens while the server runs then holds the server's port
//! and its clients' connections after the server ends: the server started
//! again for an update could not take the port while the window stayed open.

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::time::Duration;

/// `try_clone`, with a copy that the programs started later do not inherit.
pub trait PrivateClone: Sized {
    fn try_clone_private(&self) -> io::Result<Self>;
}

macro_rules! private_clone {
    ($($t:ty),*) => {$(
        impl PrivateClone for $t {
            fn try_clone_private(&self) -> io::Result<Self> {
                let copy = self.try_clone()?;
                #[cfg(windows)]
                not_inherited(std::os::windows::io::AsRawSocket::as_raw_socket(&copy))?;
                Ok(copy)
            }
        }
    )*};
}

private_clone!(TcpListener, TcpStream, UdpSocket);

/// Sends `buf` to `to` from the local address `from`, on a socket bound to
/// the unspecified address. Such a socket otherwise goes out from the address
/// routing picks, which on a computer with more than one (a VPN, say) need
/// not be the one the peer sent to: a firewall in front of the peer that lets
/// datagrams in only as answers to its own drops those from anywhere else.
/// `from` is taken in the family of `to`, an IPv4 address mapped into IPv6 on
/// a dual-stack socket.
pub fn send_from(
    socket: &UdpSocket,
    buf: &[u8],
    from: IpAddr,
    to: SocketAddr,
) -> io::Result<usize> {
    let from = match (to, from) {
        (SocketAddr::V4(_), IpAddr::V4(ip)) => IpAddr::V4(ip),
        (SocketAddr::V4(_), IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
            Some(ip) => IpAddr::V4(ip),
            None => return Err(other_family(from, to)),
        },
        (SocketAddr::V6(_), IpAddr::V4(ip)) => IpAddr::V6(ip.to_ipv6_mapped()),
        (SocketAddr::V6(_), IpAddr::V6(ip)) => IpAddr::V6(ip),
    };
    send_from_os(socket, buf, from, to)
}

fn other_family(from: IpAddr, to: SocketAddr) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{from} cannot send to {to}"),
    )
}

fn v6(ip: IpAddr) -> Ipv6Addr {
    match ip {
        IpAddr::V4(ip) => ip.to_ipv6_mapped(),
        IpAddr::V6(ip) => ip,
    }
}

/// The control buffer of one message: room for an `in6_pktinfo` and its
/// header, aligned for either.
type Control = [u64; 8];

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn send_from_os(socket: &UdpSocket, buf: &[u8], from: IpAddr, to: SocketAddr) -> io::Result<usize> {
    use std::mem::zeroed;
    use std::os::fd::AsRawFd;

    /// Puts `data` as the only control message of `msg`.
    ///
    /// SAFETY: `msg.msg_control` points to a zeroed [`Control`] that
    /// `msg.msg_controllen` gives the size of.
    unsafe fn put<T: Copy>(msg: &mut libc::msghdr, level: i32, kind: i32, data: T) {
        let len = size_of::<T>() as u32;
        unsafe {
            let cm = libc::CMSG_FIRSTHDR(msg);
            (*cm).cmsg_level = level;
            (*cm).cmsg_type = kind;
            (*cm).cmsg_len = libc::CMSG_LEN(len) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(cm).cast::<T>(), data);
            msg.msg_controllen = libc::CMSG_SPACE(len) as _;
        }
    }

    let mut iov = libc::iovec {
        iov_base: buf.as_ptr().cast_mut().cast(),
        iov_len: buf.len(),
    };
    let mut control: Control = [0; 8];
    // SAFETY: C structs, for which all zeros is a valid value.
    let mut name: libc::sockaddr_storage = unsafe { zeroed() };
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_name = (&raw mut name).cast();
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of::<Control>() as _;
    match (to, from) {
        (SocketAddr::V4(to), IpAddr::V4(from)) => {
            // SAFETY: as above, and a sockaddr_storage holds a sockaddr_in.
            let mut sin: libc::sockaddr_in = unsafe { zeroed() };
            #[cfg(target_os = "macos")]
            {
                sin.sin_len = size_of::<libc::sockaddr_in>() as u8;
            }
            sin.sin_family = libc::AF_INET as _;
            sin.sin_port = to.port().to_be();
            sin.sin_addr.s_addr = u32::from_ne_bytes(to.ip().octets());
            unsafe { std::ptr::write((&raw mut name).cast(), sin) };
            msg.msg_namelen = size_of::<libc::sockaddr_in>() as _;
            let mut info: libc::in_pktinfo = unsafe { zeroed() };
            info.ipi_spec_dst.s_addr = u32::from_ne_bytes(from.octets());
            // SAFETY: the control buffer is set up as `put` needs.
            unsafe { put(&mut msg, libc::IPPROTO_IP, libc::IP_PKTINFO, info) };
        }
        (to, from) => {
            let SocketAddr::V6(to) = to else {
                return Err(other_family(from, to));
            };
            // SAFETY: as above, and a sockaddr_storage holds a sockaddr_in6.
            let mut sin6: libc::sockaddr_in6 = unsafe { zeroed() };
            #[cfg(target_os = "macos")]
            {
                sin6.sin6_len = size_of::<libc::sockaddr_in6>() as u8;
            }
            sin6.sin6_family = libc::AF_INET6 as _;
            sin6.sin6_port = to.port().to_be();
            sin6.sin6_flowinfo = to.flowinfo();
            sin6.sin6_addr.s6_addr = to.ip().octets();
            sin6.sin6_scope_id = to.scope_id();
            unsafe { std::ptr::write((&raw mut name).cast(), sin6) };
            msg.msg_namelen = size_of::<libc::sockaddr_in6>() as _;
            let mut info: libc::in6_pktinfo = unsafe { zeroed() };
            info.ipi6_addr.s6_addr = v6(from).octets();
            // SAFETY: the control buffer is set up as `put` needs.
            unsafe { put(&mut msg, libc::IPPROTO_IPV6, libc::IPV6_PKTINFO, info) };
        }
    }
    // SAFETY: every pointer in `msg` is to a local that outlives the call.
    let n = unsafe { libc::sendmsg(socket.as_raw_fd(), &msg, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

#[cfg(windows)]
fn send_from_os(socket: &UdpSocket, buf: &[u8], from: IpAddr, to: SocketAddr) -> io::Result<usize> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, CMSGHDR, IN_ADDR, IN_ADDR_0, IN_PKTINFO, IN6_ADDR, IN6_ADDR_0,
        IN6_PKTINFO, IP_PKTINFO, IPPROTO_IP, IPPROTO_IPV6, IPV6_PKTINFO, SOCKADDR, SOCKADDR_IN,
        SOCKADDR_IN6, SOCKADDR_IN6_0, SOCKADDR_STORAGE, WSABUF, WSAGetLastError, WSAMSG,
        WSASendMsg,
    };

    /// `n` rounded up as WSA_CMSG_SPACE and WSA_CMSGDATA_ALIGN do.
    const fn align(n: usize) -> usize {
        let a = align_of::<usize>();
        (n + a - 1) & !(a - 1)
    }

    /// Puts `data` as the only control message in `control`; returns the
    /// length of the buffer it takes.
    fn put<T: Copy>(control: &mut Control, level: i32, kind: i32, data: T) -> u32 {
        let at = align(size_of::<CMSGHDR>());
        let header = CMSGHDR {
            cmsg_len: at + size_of::<T>(),
            cmsg_level: level,
            cmsg_type: kind,
        };
        assert!(at + align(size_of::<T>()) <= size_of::<Control>());
        let base = control.as_mut_ptr().cast::<u8>();
        // SAFETY: both writes stay inside `control`, checked above.
        unsafe {
            std::ptr::write_unaligned(base.cast::<CMSGHDR>(), header);
            std::ptr::write_unaligned(base.add(at).cast::<T>(), data);
        }
        (at + align(size_of::<T>())) as u32
    }

    let mut control: Control = [0; 8];
    // SAFETY: C structs, for which all zeros is a valid value.
    let mut name: SOCKADDR_STORAGE = unsafe { std::mem::zeroed() };
    let (namelen, controllen) = match (to, from) {
        (SocketAddr::V4(to), IpAddr::V4(from)) => {
            let sin = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_port: to.port().to_be(),
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(to.ip().octets()),
                    },
                },
                sin_zero: [0; 8],
            };
            // SAFETY: a SOCKADDR_STORAGE holds a SOCKADDR_IN.
            unsafe { std::ptr::write((&raw mut name).cast(), sin) };
            let info = IN_PKTINFO {
                ipi_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(from.octets()),
                    },
                },
                ipi_ifindex: 0,
            };
            (
                size_of::<SOCKADDR_IN>(),
                put(&mut control, IPPROTO_IP, IP_PKTINFO, info),
            )
        }
        (to, from) => {
            let SocketAddr::V6(to) = to else {
                return Err(other_family(from, to));
            };
            let sin6 = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_port: to.port().to_be(),
                sin6_flowinfo: to.flowinfo(),
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: to.ip().octets(),
                    },
                },
                Anonymous: SOCKADDR_IN6_0 {
                    sin6_scope_id: to.scope_id(),
                },
            };
            // SAFETY: a SOCKADDR_STORAGE holds a SOCKADDR_IN6.
            unsafe { std::ptr::write((&raw mut name).cast(), sin6) };
            let info = IN6_PKTINFO {
                ipi6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: v6(from).octets(),
                    },
                },
                ipi6_ifindex: 0,
            };
            (
                size_of::<SOCKADDR_IN6>(),
                put(&mut control, IPPROTO_IPV6, IPV6_PKTINFO, info),
            )
        }
    };
    let mut data = WSABUF {
        len: buf.len() as u32,
        buf: buf.as_ptr().cast_mut(),
    };
    let msg = WSAMSG {
        name: (&raw mut name).cast::<SOCKADDR>(),
        namelen: namelen as i32,
        lpBuffers: &raw mut data,
        dwBufferCount: 1,
        Control: WSABUF {
            len: controllen,
            buf: control.as_mut_ptr().cast(),
        },
        dwFlags: 0,
    };
    let mut sent = 0u32;
    // SAFETY: every pointer in `msg` is to a local that outlives the call,
    // which is not overlapped.
    let r = unsafe {
        WSASendMsg(
            socket.as_raw_socket() as usize,
            &msg,
            0,
            &mut sent,
            std::ptr::null_mut(),
            None,
        )
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(sent as usize)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn send_from_os(_: &UdpSocket, _: &[u8], _: IpAddr, _: SocketAddr) -> io::Result<usize> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The traffic class byte of DSCP 46, Expedited Forwarding: the code point
/// for small packets that must not wait, which routers that honour it send
/// ahead of bulk traffic and Wi-Fi (WMM) puts in a higher access category.
pub const TOS_EXPEDITED: u8 = 46 << 2;

/// A socket whose packets [`set_expedited`] marks.
pub trait Marked {
    /// Whether it is an IPv6 socket.
    fn is_v6(&self) -> io::Result<bool>;
    #[cfg(unix)]
    fn raw(&self) -> std::os::fd::RawFd;
    #[cfg(windows)]
    fn raw(&self) -> std::os::windows::io::RawSocket;
}

macro_rules! marked {
    ($($t:ty),*) => {$(
        impl Marked for $t {
            fn is_v6(&self) -> io::Result<bool> {
                Ok(self.local_addr()?.is_ipv6())
            }
            #[cfg(unix)]
            fn raw(&self) -> std::os::fd::RawFd {
                std::os::fd::AsRawFd::as_raw_fd(self)
            }
            #[cfg(windows)]
            fn raw(&self) -> std::os::windows::io::RawSocket {
                std::os::windows::io::AsRawSocket::as_raw_socket(self)
            }
        }
    )*};
}

marked!(TcpStream, UdpSocket);

/// Marks the packets `socket` sends with [`TOS_EXPEDITED`]. An IPv6
/// socket gets the IPv6 traffic class and, for the IPv4 peers it reaches
/// as mapped addresses, the IPv4 TOS too where the system takes it there.
///
/// Windows takes IP_TOS but is documented to leave it off what it sends; a
/// policy-based QoS rule for the program marks the datagrams instead. qWAVE
/// marks only per destination, and not with EF without administrator rights.
pub fn set_expedited(socket: &impl Marked) -> io::Result<()> {
    if socket.is_v6()? {
        set_tos_os(socket, Level::V6, TOS_EXPEDITED)?;
        let _ = set_tos_os(socket, Level::V4, TOS_EXPEDITED);
        Ok(())
    } else {
        set_tos_os(socket, Level::V4, TOS_EXPEDITED)
    }
}

/// [`set_expedited`], with a failure logged once for the process: an
/// unmarked socket still carries the input.
pub fn expedite(socket: &impl Marked) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if let Err(e) = set_expedited(socket)
        && !LOGGED.swap(true, Ordering::Relaxed)
    {
        crate::logln!("floe: input socket: DSCP 46 not set: {e}");
    }
}

/// Which header's traffic class an option sets.
#[derive(Clone, Copy)]
enum Level {
    /// IP_TOS.
    V4,
    /// IPV6_TCLASS.
    V6,
}

#[cfg(unix)]
fn set_tos_os(socket: &impl Marked, level: Level, tos: u8) -> io::Result<()> {
    let (level, name) = match level {
        Level::V4 => (libc::IPPROTO_IP, libc::IP_TOS),
        Level::V6 => (libc::IPPROTO_IPV6, libc::IPV6_TCLASS),
    };
    let v = libc::c_int::from(tos);
    // SAFETY: `v` is an int that outlives the call, as both options take.
    let r = unsafe {
        libc::setsockopt(
            socket.raw(),
            level,
            name,
            (&raw const v).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn set_tos_os(socket: &impl Marked, level: Level, tos: u8) -> io::Result<()> {
    use windows_sys::Win32::Networking::WinSock::{
        IP_TOS, IPPROTO_IP, IPPROTO_IPV6, IPV6_TCLASS, WSAGetLastError, setsockopt,
    };
    let (level, name) = match level {
        Level::V4 => (IPPROTO_IP, IP_TOS),
        Level::V6 => (IPPROTO_IPV6, IPV6_TCLASS),
    };
    let v = i32::from(tos);
    // SAFETY: `v` is a DWORD-sized value that outlives the call.
    let r = unsafe {
        setsockopt(
            socket.raw() as usize,
            level,
            name,
            (&raw const v).cast(),
            size_of::<i32>() as i32,
        )
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn set_tos_os(_: &impl Marked, _: Level, _: u8) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Waits until `control` or `datagrams` has something to read, or its peer
/// closed it, at most `wait`; which of them has.
#[cfg(unix)]
pub(crate) fn wait_either(
    control: &TcpStream,
    datagrams: &UdpSocket,
    wait: Option<Duration>,
) -> io::Result<(bool, bool)> {
    use std::os::fd::AsRawFd;
    let mut fds = [control.as_raw_fd(), datagrams.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: two entries, alive for the call.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, poll_ms(wait)) };
    if n < 0 {
        let e = io::Error::last_os_error();
        return match e.kind() {
            io::ErrorKind::Interrupted => Ok((false, false)),
            _ => Err(e),
        };
    }
    Ok((fds[0].revents != 0, fds[1].revents != 0))
}

/// Waits until `control` or `datagrams` has something to read, or its peer
/// closed it, at most `wait`; which of them has.
#[cfg(windows)]
pub(crate) fn wait_either(
    control: &TcpStream,
    datagrams: &UdpSocket,
    wait: Option<Duration>,
) -> io::Result<(bool, bool)> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        POLLRDNORM, WSAGetLastError, WSAPOLLFD, WSAPoll,
    };
    let mut fds = [control.as_raw_socket(), datagrams.as_raw_socket()].map(|s| WSAPOLLFD {
        fd: s as usize,
        events: POLLRDNORM,
        revents: 0,
    });
    // SAFETY: two entries, alive for the call.
    let n = unsafe { WSAPoll(fds.as_mut_ptr(), 2, poll_ms(wait)) };
    if n < 0 {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok((fds[0].revents != 0, fds[1].revents != 0))
}

/// Whether `socket` has something to read, after at most `wait`: a datagram,
/// or an error, which the next read tells. The read is not to do the waiting
/// on Windows: half of the datagrams sent just as the receive timeout of a
/// `recv_from` ran out were lost, given neither to it nor to a later read.
#[cfg(windows)]
pub fn readable_within(socket: &UdpSocket, wait: Duration) -> bool {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, WSAPOLLFD, WSAPoll};
    let mut fd = WSAPOLLFD {
        fd: socket.as_raw_socket() as usize,
        events: POLLRDNORM,
        revents: 0,
    };
    // SAFETY: one entry, alive for the call. Should it fail, the read waits
    // for its timeout.
    unsafe { WSAPoll(&mut fd, 1, poll_ms(Some(wait))) != 0 }
}

/// How long a connection rests before the system asks the peer's whether it
/// is still there ([`keep_alive`]).
const ALIVE_AFTER: Duration = Duration::from_secs(10);
/// How long after that it asks again without an answer. The connection ends
/// after three (Linux, macOS) or ten (Windows, which has it so).
const ALIVE_EVERY: Duration = Duration::from_secs(if cfg!(windows) { 2 } else { 5 });

/// Has the system look whether the peer still has the connection of `socket`
/// while nothing goes over it. A peer that dropped it, or a firewall on the
/// way that forgot it, is not heard of otherwise; it also keeps the firewall
/// from forgetting. No thread wakes up for it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn keep_alive(socket: &TcpStream) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    const AFTER: libc::c_int = libc::TCP_KEEPIDLE;
    #[cfg(target_os = "macos")]
    const AFTER: libc::c_int = libc::TCP_KEEPALIVE;
    for (level, name, value) in [
        (libc::IPPROTO_TCP, AFTER, ALIVE_AFTER.as_secs()),
        (
            libc::IPPROTO_TCP,
            libc::TCP_KEEPINTVL,
            ALIVE_EVERY.as_secs(),
        ),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3),
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
    ] {
        let value = value as libc::c_int;
        // SAFETY: the value lives through the call, and its size is given.
        let r = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                name,
                (&raw const value).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn keep_alive(socket: &TcpStream) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        SIO_KEEPALIVE_VALS, WSAGetLastError, WSAIoctl, tcp_keepalive,
    };
    let values = tcp_keepalive {
        onoff: 1,
        keepalivetime: ALIVE_AFTER.as_millis() as u32,
        keepaliveinterval: ALIVE_EVERY.as_millis() as u32,
    };
    let mut len = 0u32;
    // SAFETY: the buffer is of the size given and outlives the call, which is
    // not overlapped and gives nothing back.
    let r = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as usize,
            SIO_KEEPALIVE_VALS,
            (&raw const values).cast(),
            size_of::<tcp_keepalive>() as u32,
            std::ptr::null_mut(),
            0,
            &mut len,
            std::ptr::null_mut(),
            None,
        )
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn keep_alive(_: &TcpStream) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// `wait` for a poll, which counts whole milliseconds: not less, and for
/// ever without one.
fn poll_ms(wait: Option<Duration>) -> i32 {
    wait.map_or(-1, |w| {
        i32::try_from(w.as_micros().div_ceil(1000)).unwrap_or(i32::MAX)
    })
}

/// What a TCP connection has on its way to the peer ([`backlog`]).
#[derive(Clone, Copy, Debug)]
pub struct Backlog {
    /// Bytes the peer did not acknowledge yet. On Windows without those
    /// still in the socket's buffer.
    pub bytes: u64,
    /// The shortest round trip seen, which waited in no queue. On macOS,
    /// which does not tell it, the one now, smoothed.
    pub min_rtt: Duration,
    /// The round trip now, smoothed: longer than the shortest by the queues
    /// on the way.
    pub rtt: Duration,
}

/// What `socket` has on its way, as the system counts it. An error once either
/// side shut it down.
#[cfg(target_os = "linux")]
pub fn backlog(socket: &TcpStream) -> io::Result<Backlog> {
    // `struct tcp_info` as far as `tcpi_bytes_retrans`, in words: libc's ends
    // before it. Before Linux 4.19 it ends after `tcpi_min_rtt`, or a little
    // later.
    let mut info = [0u32; 54];
    let whole = tcp_option(socket, libc::TCP_INFO, &mut info).is_ok();
    if !whole {
        let mut short = [0u32; 38];
        tcp_option(socket, libc::TCP_INFO, &mut short)?;
        info[..short.len()].copy_from_slice(&short);
    }
    established(info[0].to_ne_bytes()[0] == 1)?;
    let [mss, unacked, rtt, notsent, min_rtt] = [4, 6, 17, 36, 37].map(|i| info[i]);
    let on_the_way = if whole {
        let [acked, sent, again] = [30, 50, 52].map(|i| {
            let (a, b) = (info[i].to_ne_bytes(), info[i + 1].to_ne_bytes());
            u64::from_ne_bytes([a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]])
        });
        sent.saturating_sub(again).saturating_sub(acked)
    } else {
        // More than there are when they went in small pieces.
        u64::from(unacked) * u64::from(mss)
    };
    Ok(Backlog {
        bytes: on_the_way + u64::from(notsent),
        min_rtt: Duration::from_micros(min_rtt.into()),
        rtt: Duration::from_micros(rtt.into()),
    })
}

#[cfg(target_os = "macos")]
pub fn backlog(socket: &TcpStream) -> io::Result<Backlog> {
    // `struct tcp_connection_info` as far as `tcpi_srtt`, in words: libc's
    // has a word for each of its flags of one bit, and so is longer than
    // what the system tells.
    let mut info = [0u32; 12];
    tcp_option(socket, libc::TCP_CONNECTION_INFO, &mut info)?;
    // TCPS_ESTABLISHED
    established(info[0].to_ne_bytes()[0] == 4)?;
    let [sbbytes, srtt] = [8, 11].map(|i| info[i]);
    Ok(Backlog {
        bytes: sbbytes.into(),
        min_rtt: Duration::from_millis(srtt.into()),
        rtt: Duration::from_millis(srtt.into()),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn established(is: bool) -> io::Result<()> {
    is.then_some(())
        .ok_or_else(|| io::ErrorKind::NotConnected.into())
}

/// Reads the TCP option `name` of `socket` into `value`, whole.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn tcp_option<T: Copy>(socket: &TcpStream, name: libc::c_int, value: &mut T) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut len = size_of::<T>() as libc::socklen_t;
    // SAFETY: the system writes at most `len` bytes, the size of `value`,
    // which holds integers only.
    let r = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            name,
            (&raw mut *value).cast(),
            &mut len,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) < size_of::<T>() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

#[cfg(windows)]
pub fn backlog(socket: &TcpStream) -> io::Result<Backlog> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        SIO_TCP_INFO, TCP_INFO_v0, TCPSTATE_ESTABLISHED, WSAGetLastError, WSAIoctl,
    };
    let version = 0u32;
    let mut info = TCP_INFO_v0::default();
    let mut len = 0u32;
    // SAFETY: the buffers are of the sizes given and outlive the call, which
    // is not overlapped.
    let r = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as usize,
            SIO_TCP_INFO,
            (&raw const version).cast(),
            size_of::<u32>() as u32,
            (&raw mut info).cast(),
            size_of::<TCP_INFO_v0>() as u32,
            &mut len,
            std::ptr::null_mut(),
            None,
        )
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    established(info.State == TCPSTATE_ESTABLISHED)?;
    Ok(Backlog {
        bytes: info.BytesInFlight.into(),
        min_rtt: Duration::from_micros(info.MinRttUs.into()),
        rtt: Duration::from_micros(info.RttUs.into()),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn backlog(_: &TcpStream) -> io::Result<Backlog> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Calls off what is pending on the socket handle `socket` (Windows): a read
/// blocked in it ends with an error, as a shutdown from another handle of the
/// socket does not end it there. The handle must stay open until the thread
/// reading from it is done, or the call may reach a handle opened since.
#[cfg(windows)]
pub fn cancel_reads(socket: std::os::windows::io::RawSocket) {
    use windows_sys::Win32::System::IO::CancelIoEx;
    // SAFETY: no OVERLAPPED is named, so all of the handle's I/O goes; the
    // caller keeps the handle open as said above.
    unsafe { CancelIoEx(socket as _, std::ptr::null()) };
}

#[cfg(windows)]
fn not_inherited(socket: u64) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
    // SAFETY: a socket is a kernel handle; this only clears its inherit flag.
    if unsafe { SetHandleInformation(socket as HANDLE, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether a datagram waits on `socket`; not when the OS does not say.
pub fn has_waiting(socket: &UdpSocket) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut waiting: libc::c_int = 0;
        // SAFETY: an open socket and a pointer to a live c_int.
        let r = unsafe { libc::ioctl(socket.as_raw_fd(), libc::FIONREAD, &mut waiting) };
        r == 0 && waiting > 0
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{FIONREAD, ioctlsocket};
        let mut waiting = 0u32;
        // SAFETY: as above, to a live u32.
        let r = unsafe { ioctlsocket(socket.as_raw_socket() as _, FIONREAD, &mut waiting) };
        r == 0 && waiting > 0
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = socket;
        false
    }
}

/// How many bytes of the motion wait on its socket while the program that
/// takes them is held up. What an OS gives a socket (64 KB on Windows, 208 KB
/// on Linux, 0.75 MB on macOS) is full after 7 to 100 ms of a stroke of a
/// mouse that moves 8000 times a second, with up to 1.2 KB in each datagram;
/// the newest are dropped then.
const MOTION_BUFFER: i32 = 4 << 20;

/// Has `socket` hold [`MOTION_BUFFER`] of what comes, or as much as the OS
/// lets it (Linux up to `net.core.rmem_max`, twice what it gives one by
/// itself). Left as it is when that fails: more is lost while held up then.
pub fn hold_motion(socket: &UdpSocket) {
    #[cfg(unix)]
    // SAFETY: the value lives through the call, and its size is given.
    unsafe {
        use std::os::fd::AsRawFd;
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&MOTION_BUFFER as *const i32).cast(),
            size_of::<i32>() as _,
        );
    }
    #[cfg(windows)]
    // SAFETY: as above.
    unsafe {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{SO_RCVBUF, SOL_SOCKET, setsockopt};
        setsockopt(
            socket.as_raw_socket() as _,
            SOL_SOCKET,
            SO_RCVBUF,
            (&MOTION_BUFFER as *const i32).cast(),
            size_of::<i32>() as i32,
        );
    }
    #[cfg(not(any(unix, windows)))]
    let _ = socket;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_wait_ends_with_a_datagram_and_with_an_error_and_takes_neither() {
        use std::time::Instant;
        let long = Duration::from_secs(10);
        let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let (rx, tx) = (bind(), bind());
        rx.set_read_timeout(Some(long)).unwrap();
        let at = Instant::now();
        assert!(!readable_within(&rx, Duration::from_millis(200)));
        // It may end up to a tick (15.6 ms) or two early.
        assert!(at.elapsed() >= Duration::from_millis(150));
        tx.send_to(b"motion", rx.local_addr().unwrap()).unwrap();
        for _ in 0..2 {
            assert!(readable_within(&rx, long));
        }
        assert_eq!(rx.recv(&mut [0; 8]).unwrap(), 6);
        assert!(!readable_within(&rx, Duration::ZERO));
        // Nobody is there any more. Left unread, that would end every wait
        // at once.
        let gone = tx.local_addr().unwrap();
        drop(tx);
        rx.send_to(b"keepalive", gone).unwrap();
        assert!(readable_within(&rx, long));
        let e = rx.recv(&mut [0; 8]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        assert!(!readable_within(&rx, Duration::ZERO));
    }

    #[test]
    fn a_private_copy_is_the_same_socket() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let lc = l.try_clone_private().unwrap();
        assert_eq!(l.local_addr().unwrap(), lc.local_addr().unwrap());
        let u = UdpSocket::bind("127.0.0.1:0").unwrap();
        let uc = u.try_clone_private().unwrap();
        assert_eq!(u.local_addr().unwrap(), uc.local_addr().unwrap());
        let s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let sc = s.try_clone_private().unwrap();
        assert_eq!(s.peer_addr().unwrap(), sc.peer_addr().unwrap());
    }

    #[test]
    fn a_connection_can_be_asked_whether_it_is_still_there() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        keep_alive(&s).unwrap();
        #[cfg(target_os = "linux")]
        for (name, want) in [
            (libc::TCP_KEEPIDLE, 10),
            (libc::TCP_KEEPINTVL, 5),
            (libc::TCP_KEEPCNT, 3),
        ] {
            let mut got: libc::c_int = 0;
            tcp_option(&s, name, &mut got).unwrap();
            assert_eq!(got, want);
        }
    }

    /// The address a datagram `send` sends to a new socket on `at` comes from.
    #[cfg(target_os = "linux")]
    fn source_of(at: &str, send: impl FnOnce(SocketAddr)) -> SocketAddr {
        let rx = UdpSocket::bind(at).unwrap();
        rx.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        send(rx.local_addr().unwrap());
        let mut buf = [0u8; 8];
        let (n, from) = rx.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"motion");
        from
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_datagram_goes_from_the_address_given() {
        let tx = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = tx.local_addr().unwrap().port();
        let plain = source_of("127.0.0.1:0", |to| {
            tx.send_to(b"motion", to).unwrap();
        });
        assert_eq!(plain, SocketAddr::from(([127, 0, 0, 1], port)));
        let pinned = source_of("127.0.0.1:0", |to| {
            send_from(&tx, b"motion", [127, 0, 0, 2].into(), to).unwrap();
        });
        assert_eq!(pinned, SocketAddr::from(([127, 0, 0, 2], port)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dual_stack_socket_goes_from_the_ipv4_address_given() {
        let Ok(tx) = UdpSocket::bind("[::]:0") else {
            return;
        };
        let port = tx.local_addr().unwrap().port();
        let pinned = source_of("127.0.0.1:0", |to| {
            let to = SocketAddr::new(
                match to.ip() {
                    IpAddr::V4(ip) => ip.to_ipv6_mapped().into(),
                    ip => ip,
                },
                to.port(),
            );
            send_from(&tx, b"motion", [127, 0, 0, 2].into(), to).unwrap();
        });
        assert_eq!(pinned, SocketAddr::from(([127, 0, 0, 2], port)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_ipv6_datagram_goes_from_the_address_given() {
        let Ok(tx) = UdpSocket::bind("[::]:0") else {
            return;
        };
        if UdpSocket::bind("[::1]:0").is_err() {
            return;
        }
        let port = tx.local_addr().unwrap().port();
        let pinned = source_of("[::1]:0", |to| {
            send_from(&tx, b"motion", Ipv6Addr::LOCALHOST.into(), to).unwrap();
        });
        assert_eq!(pinned, SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port));
    }

    /// An address for documentation that no interface here has: a container
    /// network may use one of them. Found by sending from it: binding to one
    /// that is not here works where `net.ipv4.ip_nonlocal_bind` is set.
    #[cfg(target_os = "linux")]
    pub(crate) fn address_not_here() -> IpAddr {
        let tx = UdpSocket::bind("0.0.0.0:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = rx.local_addr().unwrap();
        [[192, 0, 2, 1], [198, 51, 100, 1], [203, 0, 113, 1]]
            .map(IpAddr::from)
            .into_iter()
            .find(|ip| send_from(&tx, b"motion", *ip, to).is_err())
            .expect("sending from an address that is not here fails")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sending_from_an_address_not_here_fails() {
        let tx = UdpSocket::bind("0.0.0.0:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = rx.local_addr().unwrap();
        address_not_here();
        let v6 = "2001:db8::1".parse::<IpAddr>().unwrap();
        assert_eq!(
            send_from(&tx, b"motion", v6, to).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    /// The int option `name` at `level` on `socket`.
    #[cfg(target_os = "linux")]
    fn int_option(socket: &UdpSocket, level: i32, name: i32) -> i32 {
        use std::os::fd::AsRawFd;
        let mut v: libc::c_int = -1;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        let r = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                level,
                name,
                (&raw mut v).cast(),
                &mut len,
            )
        };
        assert_eq!(r, 0, "{}", io::Error::last_os_error());
        v
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_expedited_socket_is_marked_ef() {
        assert_eq!(TOS_EXPEDITED, 0xb8);
        let u = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_eq!(int_option(&u, libc::IPPROTO_IP, libc::IP_TOS), 0);
        set_expedited(&u).unwrap();
        assert_eq!(int_option(&u, libc::IPPROTO_IP, libc::IP_TOS), 0xb8);
        let copy = u.try_clone_private().unwrap();
        assert_eq!(int_option(&copy, libc::IPPROTO_IP, libc::IP_TOS), 0xb8);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_expedited_ipv6_socket_is_marked_ef_for_both_families() {
        let Ok(u) = UdpSocket::bind("[::]:0") else {
            return;
        };
        set_expedited(&u).unwrap();
        assert_eq!(int_option(&u, libc::IPPROTO_IPV6, libc::IPV6_TCLASS), 0xb8);
        assert_eq!(int_option(&u, libc::IPPROTO_IP, libc::IP_TOS), 0xb8);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_expedited_connection_is_marked_ef() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        set_expedited(&s).unwrap();
        let mut tos: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: an open socket, and an int with its size.
        let r = unsafe {
            libc::getsockopt(
                s.raw(),
                libc::IPPROTO_IP,
                libc::IP_TOS,
                (&raw mut tos).cast(),
                &raw mut len,
            )
        };
        assert_eq!((r, tos), (0, 0xb8));
    }

    /// `send_from` sets only the source address, so the socket's TOS still
    /// goes out with the datagram.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_datagram_from_an_expedited_socket_arrives_marked_ef() {
        use std::os::fd::AsRawFd;
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let on: libc::c_int = 1;
        let r = unsafe {
            libc::setsockopt(
                rx.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_RECVTOS,
                (&raw const on).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(r, 0);
        let tx = UdpSocket::bind("0.0.0.0:0").unwrap();
        set_expedited(&tx).unwrap();
        send_from(
            &tx,
            b"motion",
            [127, 0, 0, 1].into(),
            rx.local_addr().unwrap(),
        )
        .unwrap();

        let mut buf = [0u8; 8];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let mut control: Control = [0; 8];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of::<Control>() as _;
        let n = unsafe { libc::recvmsg(rx.as_raw_fd(), &mut msg, 0) };
        assert_eq!(n, 6, "{}", io::Error::last_os_error());
        let cm = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        assert!(!cm.is_null());
        let (level, kind, tos) =
            unsafe { ((*cm).cmsg_level, (*cm).cmsg_type, *libc::CMSG_DATA(cm)) };
        assert_eq!((level, kind, tos), (libc::IPPROTO_IP, libc::IP_TOS, 0xb8));
    }

    #[test]
    fn a_datagram_waits_until_it_is_read() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(!has_waiting(&rx));
        tx.send_to(b"here", rx.local_addr().unwrap()).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while !has_waiting(&rx) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(has_waiting(&rx));
        rx.recv(&mut [0; 8]).unwrap();
        assert!(!has_waiting(&rx));
    }

    /// 0.25 s of a stroke at 8000 Hz while nothing takes it.
    #[test]
    fn a_motion_socket_holds_what_comes_while_its_reader_is_held_up() {
        const SENT: usize = 2000;
        let kept = |socket: UdpSocket| {
            let to = socket.local_addr().unwrap();
            let from = UdpSocket::bind("127.0.0.1:0").unwrap();
            for _ in 0..SENT {
                // macOS says so when the reader's buffer is full.
                let _ = from.send_to(&[0; crate::motion::MOTION_PACKET_MAX], to);
            }
            socket
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut buf = [0; crate::motion::MOTION_PACKET_MAX];
            std::iter::repeat_with(|| socket.recv_from(&mut buf))
                .take_while(Result::is_ok)
                .count()
        };
        let plain = kept(UdpSocket::bind("127.0.0.1:0").unwrap());
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        hold_motion(&socket);
        let held = kept(socket);
        println!("{plain} kept without it, {held} with");
        #[cfg(target_os = "linux")]
        let most = std::fs::read_to_string("/proc/sys/net/core/rmem_max")
            .ok()
            .and_then(|m| m.trim().parse::<i32>().ok())
            .unwrap_or(0);
        #[cfg(not(target_os = "linux"))]
        let most = MOTION_BUFFER;
        if most >= MOTION_BUFFER {
            assert_eq!(held, SENT);
        } else {
            assert!(held > plain, "{held} kept, {plain} without");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn the_backlog_is_what_the_peer_did_not_take_yet() {
        use std::io::{Read, Write};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tx = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut rx, _) = l.accept().unwrap();
        assert_eq!(backlog(&tx).unwrap().bytes, 0);
        // Written until neither the peer's buffer nor this one takes more.
        tx.set_nonblocking(true).unwrap();
        let piece = [0u8; 64 * 1024];
        let mut wrote = 0u64;
        while let Ok(n) = tx.write(&piece) {
            wrote += n as u64;
        }
        let b = backlog(&tx).unwrap();
        // Windows leaves out what is still in the socket's buffer.
        #[cfg(not(windows))]
        assert!(b.bytes > 0, "{b:?} of {wrote}");
        // Counted in whole segments, some of which are not full.
        assert!(b.bytes < wrote * 2, "{b:?} of {wrote}");
        assert!(b.min_rtt < Duration::from_secs(1), "{b:?}");
        rx.read_exact(&mut vec![0; wrote as usize]).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while backlog(&tx).unwrap().bytes > 0 {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        tx.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(backlog(&tx).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_private_copy_is_not_inherited() {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};
        let inherited = |s: u64| {
            let mut flags = 0u32;
            assert_ne!(unsafe { GetHandleInformation(s as HANDLE, &mut flags) }, 0);
            flags & HANDLE_FLAG_INHERIT != 0
        };
        let u = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(!inherited(u.try_clone_private().unwrap().as_raw_socket()));
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(!inherited(l.try_clone_private().unwrap().as_raw_socket()));
    }
}
