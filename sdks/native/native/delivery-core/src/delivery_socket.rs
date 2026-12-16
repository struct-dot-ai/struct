//! Delivery's TCP sockets, each registered in the fork slots (`crate::fork`) for its whole life.
//!
//! A forked child abandons its parent's connection objects, but that leaves the child's copies of
//! their socket descriptors open. The `pthread_atfork` child handler closes the matching inherited
//! descriptors with `close(2)` alone, from the slots, in every forked child, including one that
//! does not re-arm. So every socket delivery opens is created and stored in a slot under the fork guard,
//! and its slot is cleared and the socket closed under the guard: a fork lands only outside those
//! steps, never between a socket's creation and its slot. `connect` runs outside the guard, as
//! TLS and every send do. This is `std`'s `TcpStream::connect_timeout` split at that point; the
//! sockets never set `SO_LINGER`, so a close never waits on the network.

use std::io;
use std::mem::ManuallyDrop;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::{Duration, Instant};

use crate::fork::SocketGuard;

/// A connected delivery socket, with the fork generation that opened it. Dropping it clears its
/// slot and closes it under the fork guard. One dropped in a later generation (a child freeing an
/// inherited connection) is not closed: its slot is an ancestor's, which the fork handler already
/// closed once, by the slot, and closing it here too could close a number since reused.
#[derive(Debug)]
pub struct DeliverySocket {
    stream: ManuallyDrop<TcpStream>,
    generation: u64,
}

impl std::ops::Deref for DeliverySocket {
    type Target = TcpStream;

    fn deref(&self) -> &TcpStream {
        &self.stream
    }
}

impl Drop for DeliverySocket {
    fn drop(&mut self) {
        let guard = SocketGuard::hold();
        if guard.release(self.stream.as_raw_fd(), self.generation) {
            // SAFETY: the stream is dropped once, here; nothing reads it after.
            unsafe { ManuallyDrop::drop(&mut self.stream) };
        }
        drop(guard);
    }
}

impl ureq::unversioned::transport::ShutdownHandle for DeliverySocket {
    fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Opens a TCP connection to `address`, within `timeout` if one is given, as
/// `TcpStream::connect_timeout` (or `connect`) does.
pub fn connect(address: &SocketAddr, timeout: Option<Duration>) -> io::Result<DeliverySocket> {
    if timeout.is_some_and(|timeout| timeout.is_zero()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot set a 0 duration timeout",
        ));
    }
    let socket = open(address)?;
    let (storage, length) = raw_address(address);
    let target = std::ptr::from_ref(&storage).cast::<libc::sockaddr>();
    let descriptor = socket.as_raw_fd();
    let Some(timeout) = timeout else {
        let mut interrupted = false;
        loop {
            // SAFETY: `target` points at `length` valid bytes of a socket address.
            if unsafe { libc::connect(descriptor, target, length) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => interrupted = true,
                // An interrupted connect goes on in the background; asking again says how it is.
                Some(libc::EISCONN) if interrupted => break,
                Some(libc::EALREADY | libc::EINPROGRESS) if interrupted => {
                    wait_connected(&socket, Duration::MAX)?;
                    break;
                }
                _ => return Err(error),
            }
        }
        crate::fork::identify_socket(descriptor, socket.generation);
        return Ok(socket);
    };
    socket.set_nonblocking(true)?;
    // SAFETY: as above.
    if unsafe { libc::connect(descriptor, target, length) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
        wait_connected(&socket, timeout)?;
    }
    socket.set_nonblocking(false)?;
    crate::fork::identify_socket(descriptor, socket.generation);
    Ok(socket)
}

/// Creates the socket and stores it in a slot, under the fork guard.
fn open(address: &SocketAddr) -> io::Result<DeliverySocket> {
    let family = match address {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    let generation = crate::fork::generation();
    let guard = SocketGuard::hold();
    let descriptor = new_socket(family)?;
    let registered = guard.register(descriptor);
    if !registered {
        // SAFETY: a descriptor just created here and owned by nothing else.
        unsafe { libc::close(descriptor) };
    }
    drop(guard);
    if !registered {
        // Made after the guard is released: allocating under it could meet an allocator's own
        // fork handler.
        return Err(io::Error::other("no free delivery socket slot"));
    }
    // SAFETY: a new socket this function owns; the stream takes sole ownership of it.
    let stream = unsafe { TcpStream::from_raw_fd(descriptor) };
    let socket = DeliverySocket {
        stream: ManuallyDrop::new(stream),
        generation,
    };
    no_sigpipe(&socket)?;
    Ok(socket)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn new_socket(family: libc::c_int) -> io::Result<libc::c_int> {
    // SAFETY: plain system call.
    let descriptor = unsafe { libc::socket(family, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(descriptor)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn new_socket(family: libc::c_int) -> io::Result<libc::c_int> {
    // SAFETY: plain system calls on a descriptor created here.
    unsafe {
        let descriptor = libc::socket(family, libc::SOCK_STREAM, 0);
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) != 0 {
            let error = io::Error::last_os_error();
            libc::close(descriptor);
            return Err(error);
        }
        Ok(descriptor)
    }
}

/// As `std` does on Apple platforms, where a send cannot ask not to raise `SIGPIPE`.
#[cfg(target_vendor = "apple")]
fn no_sigpipe(socket: &DeliverySocket) -> io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: `on` lives across the call and its size is passed.
    let status = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            std::ptr::from_ref(&on).cast(),
            libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).unwrap_or(4),
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_vendor = "apple"))]
fn no_sigpipe(_socket: &DeliverySocket) -> io::Result<()> {
    Ok(())
}

/// Waits for a non-blocking connect to finish, as `std` does: poll for writability until
/// `timeout`, then read the socket's error.
fn wait_connected(socket: &DeliverySocket, timeout: Duration) -> io::Result<()> {
    let started = Instant::now();
    loop {
        let left = timeout.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "connection timed out",
            ));
        }
        let millis = libc::c_int::try_from(left.as_millis().max(1)).unwrap_or(libc::c_int::MAX);
        let mut poll = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one valid `pollfd`.
        match unsafe { libc::poll(&mut poll, 1, millis) } {
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            0 => {}
            _ => {
                if let Some(error) = socket.take_error()? {
                    return Err(error);
                }
                if poll.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    return Err(io::Error::other("no error set after POLLHUP"));
                }
                return Ok(());
            }
        }
    }
}

/// `address` as the C socket address `connect(2)` takes, and its length.
fn raw_address(address: &SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: an all-zero `sockaddr_storage` is valid.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let length = match address {
        SocketAddr::V4(address) => {
            // SAFETY: an all-zero `sockaddr_in` is valid.
            let mut raw: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            raw.sin_family = libc::sa_family_t::try_from(libc::AF_INET).unwrap_or_default();
            raw.sin_port = address.port().to_be();
            raw.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(address.ip().octets()),
            };
            #[cfg(target_vendor = "apple")]
            {
                raw.sin_len = u8::try_from(std::mem::size_of::<libc::sockaddr_in>()).unwrap_or(16);
            }
            // SAFETY: `sockaddr_storage` is large enough and aligned for any socket address.
            unsafe {
                std::ptr::write(
                    std::ptr::from_mut(&mut storage).cast::<libc::sockaddr_in>(),
                    raw,
                );
            }
            std::mem::size_of::<libc::sockaddr_in>()
        }
        SocketAddr::V6(address) => {
            // SAFETY: an all-zero `sockaddr_in6` is valid.
            let mut raw: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            raw.sin6_family = libc::sa_family_t::try_from(libc::AF_INET6).unwrap_or_default();
            raw.sin6_port = address.port().to_be();
            raw.sin6_flowinfo = address.flowinfo();
            raw.sin6_addr = libc::in6_addr {
                s6_addr: address.ip().octets(),
            };
            raw.sin6_scope_id = address.scope_id();
            #[cfg(target_vendor = "apple")]
            {
                raw.sin6_len =
                    u8::try_from(std::mem::size_of::<libc::sockaddr_in6>()).unwrap_or(28);
            }
            // SAFETY: as above.
            unsafe {
                std::ptr::write(
                    std::ptr::from_mut(&mut storage).cast::<libc::sockaddr_in6>(),
                    raw,
                );
            }
            std::mem::size_of::<libc::sockaddr_in6>()
        }
    };
    (
        storage,
        libc::socklen_t::try_from(length).unwrap_or(libc::socklen_t::MAX),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    // Other tests open delivery sockets at the same time, and a closed number is reused at once,
    // so a socket is found by its descriptor and fingerprint together.
    fn slotted(descriptor: i32, fingerprint: u64) -> bool {
        crate::fork::registered().contains(&(descriptor, fingerprint))
    }

    #[test]
    fn a_connection_holds_a_slot_with_its_fingerprint_until_it_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        for timeout in [None, Some(Duration::from_secs(5))] {
            let socket = connect(&address, timeout).expect("connect");
            let descriptor = socket.as_raw_fd();
            let fingerprint = crate::fork::fingerprint(descriptor).expect("connected");
            assert!(slotted(descriptor, fingerprint));
            let (_accepted, peer) = listener.accept().expect("accept");
            assert_eq!(peer, socket.local_addr().expect("local"));
            drop(socket);
            assert!(!slotted(descriptor, fingerprint));
        }
    }

    #[test]
    fn a_refused_connection_is_refused_as_std_refuses_it() {
        let address = {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("address")
        };
        let error = connect(&address, Some(Duration::from_secs(5))).expect_err("refused");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn a_zero_timeout_is_refused_as_std_refuses_it() {
        let address: SocketAddr = "127.0.0.1:9".parse().expect("address");
        let error = connect(&address, Some(Duration::ZERO)).expect_err("zero");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
