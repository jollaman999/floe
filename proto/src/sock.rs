//! Copies of sockets that the programs started later do not inherit.
//!
//! On Windows `try_clone` makes the copy from the socket's protocol info, and
//! that copy is inheritable although std makes the socket itself not so. A
//! window the tray opens while the server runs then holds the server's port
//! and its clients' connections after the server ends: the server started
//! again for an update could not take the port while the window stayed open.

use std::io;
use std::net::{TcpListener, TcpStream, UdpSocket};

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

#[cfg(windows)]
fn not_inherited(socket: u64) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
    // SAFETY: a socket is a kernel handle; this only clears its inherit flag.
    if unsafe { SetHandleInformation(socket as HANDLE, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
