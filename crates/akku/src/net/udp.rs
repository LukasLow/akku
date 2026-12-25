//! Asynchronous UDP socket (`AsyncUdpSocket`).

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, AsSocket, BorrowedSocket, RawSocket};
use std::task::{Context, Poll};

use super::reactor::Registration;
use super::{
    handle, opts,
    reactor::{Direction, Waiters},
    sys::{self, sock},
    SocketOpts,
};
use std::future::poll_fn;

/// An async UDP socket on the current [`crate::task::Runtime`].
///
/// All I/O methods take `&self`: datagram operations are atomic, so one socket
/// may be shared (`Arc<AsyncUdpSocket>`) across any number of sending and
/// receiving tasks. Both directions use shared waiter sets.
///
/// Dropping an `AsyncUdpSocket` deregisters it from the OS reactor before
/// closing the underlying socket.
///
/// # Datagram semantics
///
/// - Each `send`/`send_to` sends the entire buffer as one datagram or returns
///   an error (for example `EMSGSIZE` when larger than the OS or protocol
///   limit); datagrams are never silently truncated on send.
/// - `send(&[])` sends an empty datagram. With a non-empty receive buffer,
///   a zero-byte receive indicates an empty datagram, never EOF.
/// - For a non-empty datagram, `recv(&mut [])` returns `Ok(0)` on macOS and
///   iOS and leaves the datagram queued. Linux and Android return `Ok(0)`
///   and consume it. Windows reports `WSAEMSGSIZE` and discards it.
/// - On Unix, receiving into a non-empty buffer smaller than the datagram fills the
///   buffer, returns `Ok(buf.len())`, and discards the rest. On Windows, the
///   buffer is filled, `Err` with raw OS error `10040` (`WSAEMSGSIZE`) is
///   returned, and the rest is discarded. Use a 65,536-byte buffer to avoid
///   truncation.
/// - On Windows, `SIO_UDP_CONNRESET` and `SIO_UDP_NETRESET` are disabled on
///   every `AsyncUdpSocket`, so an ICMP port-unreachable from an earlier
///   `send_to` never causes a subsequent `recv_from` to fail with
///   `ConnectionReset`. Consequently, ICMP refused reporting on connected UDP
///   sockets is best-effort (reported on Unix, ignored on Windows).
pub struct AsyncUdpSocket {
    inner: Option<std::net::UdpSocket>,
    reg: Registration,
}

impl AsyncUdpSocket {
    fn io(&self) -> &std::net::UdpSocket {
        self.inner.as_ref().expect("socket still owned")
    }

    /// Creates a new `AsyncUdpSocket` bound to `addr`.
    ///
    /// Tries each resolved address in order until one succeeds, returning the
    /// last error if all fail. Returns `Err(io::Error)` if called outside an
    /// active [`crate::task::Runtime`].
    ///
    /// # Blocking
    ///
    /// A host name in `addr` is resolved with the blocking system resolver
    /// (`getaddrinfo`) on the runtime thread. Pass a [`SocketAddr`] (or an IP
    /// literal) to avoid blocking.
    pub async fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<Self> {
        Self::bind_with(addr, &SocketOpts::new()).await
    }

    /// Creates a new `AsyncUdpSocket` bound to `addr`, applying `opts` before
    /// `bind`.
    ///
    /// Validates `opts` before creating any socket and returns
    /// `ErrorKind::InvalidInput` for out-of-range values or TCP-only options.
    /// Calling `bind_with(addr, &SocketOpts::new())` behaves identically to
    /// [`bind`](Self::bind).
    ///
    /// # Blocking
    ///
    /// A host name in `addr` is resolved with the blocking system resolver
    /// (`getaddrinfo`) on the runtime thread.
    pub async fn bind_with<A: ToSocketAddrs>(addr: A, opts: &SocketOpts) -> io::Result<Self> {
        super::coop_step().await;
        opts.validate(opts::Kind::Udp)?;
        crate::task::current_reactor()?;
        Self::from_std(super::each_addr(addr, |a| sys::bind_udp(a, opts))?)
    }

    /// Wraps an existing [`std::net::UdpSocket`] and registers it with the
    /// current [`crate::task::Runtime`].
    ///
    /// This modifies `socket`: it switches it to non-blocking mode and, on
    /// Windows, turns off `SIO_UDP_CONNRESET` and `SIO_UDP_NETRESET`. Both
    /// changes remain in effect after [`into_std`](Self::into_std).
    ///
    /// Returns `Err(io::Error)` if called outside an active runtime.
    pub fn from_std(socket: std::net::UdpSocket) -> io::Result<Self> {
        let reg = Registration::new(crate::task::current_reactor()?, true, Waiters::Shared)?;
        socket.set_nonblocking(true)?;
        #[cfg(windows)]
        sock::udp_init(handle(&socket))?;
        Ok(Self {
            inner: Some(socket),
            reg,
        })
    }

    /// Deregisters this socket from the reactor and returns the underlying
    /// [`std::net::UdpSocket`].
    ///
    /// The socket stays in non-blocking mode (and on Windows keeps
    /// `SIO_UDP_CONNRESET`/`SIO_UDP_NETRESET` disabled).
    pub fn into_std(mut self) -> io::Result<std::net::UdpSocket> {
        let socket = self.inner.take().expect("socket still owned");
        self.reg.deregister(handle(&socket))?;
        Ok(socket)
    }

    /// Sets the default remote peer for [`send`](Self::send) and filters
    /// incoming datagrams received by [`recv`](Self::recv) to that peer.
    ///
    /// # Blocking
    ///
    /// A host name in `addr` is resolved with the blocking system resolver
    /// (`getaddrinfo`) on the runtime thread.
    pub async fn connect<A: ToSocketAddrs>(&self, addr: A) -> io::Result<()> {
        super::coop_step().await;
        self.io().connect(addr)
    }

    /// Sends a single datagram to the connected peer. Cancel-safe.
    pub async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_send(cx, buf)).await
    }

    /// Receives a single datagram from the connected peer. Cancel-safe.
    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_recv(cx, buf)).await
    }

    /// Sends a single datagram to the first address resolved from `target`.
    ///
    /// `target` is resolved once before polling for writability (never per
    /// retry). Cancel-safe.
    ///
    /// # Blocking
    ///
    /// Passing a host name runs a blocking `getaddrinfo` on the runtime thread
    /// for every datagram. Resolve once and pass a [`SocketAddr`] instead.
    pub async fn send_to<A: ToSocketAddrs>(&self, buf: &[u8], target: A) -> io::Result<usize> {
        let target = super::budget_error(
            target
                .to_socket_addrs()
                .and_then(|mut addrs| addrs.next().ok_or_else(opts::invalid)),
        )
        .await?;
        poll_fn(|cx| self.poll_send_to(cx, buf, target)).await
    }

    /// Receives a single datagram and returns the byte count and sender
    /// address. Cancel-safe.
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        poll_fn(|cx| self.poll_recv_from(cx, buf)).await
    }

    /// Receives a single datagram from the connected peer without removing it
    /// from the receive queue. Cancel-safe.
    pub async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_peek(cx, buf)).await
    }

    /// Receives a single datagram and its sender address without removing it
    /// from the receive queue. Cancel-safe.
    pub async fn peek_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        poll_fn(|cx| self.poll_peek_from(cx, buf)).await
    }

    /// Polls for sending a datagram to the connected peer.
    pub fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.reg
            .poll_io(cx, Direction::Write, handle(self.io()), || {
                self.io().send(buf)
            })
    }

    /// Polls for receiving a datagram from the connected peer.
    pub fn poll_recv(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.reg
            .poll_io(cx, Direction::Read, handle(self.io()), || {
                self.io().recv(buf)
            })
    }

    /// Polls for sending a datagram to `target`.
    pub fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        target: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        self.reg
            .poll_io(cx, Direction::Write, handle(self.io()), || {
                self.io().send_to(buf, target)
            })
    }

    /// Polls for receiving a datagram and its sender address.
    pub fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        self.reg
            .poll_io(cx, Direction::Read, handle(self.io()), || {
                self.io().recv_from(buf)
            })
    }

    /// Polls for peeking a datagram from the connected peer without consuming
    /// it.
    pub fn poll_peek(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.reg
            .poll_io(cx, Direction::Read, handle(self.io()), || {
                self.io().peek(buf)
            })
    }

    /// Polls for peeking a datagram and its sender address without consuming
    /// it.
    pub fn poll_peek_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        self.reg
            .poll_io(cx, Direction::Read, handle(self.io()), || {
                self.io().peek_from(buf)
            })
    }

    /// Attempts a non-blocking send to the connected peer without awaiting.
    pub fn try_send(&self, buf: &[u8]) -> io::Result<usize> {
        self.reg.try_io(Direction::Write, || self.io().send(buf))
    }

    /// Attempts a non-blocking receive from the connected peer without
    /// awaiting.
    pub fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.reg.try_io(Direction::Read, || self.io().recv(buf))
    }

    /// Attempts a non-blocking send to `target` without awaiting.
    pub fn try_send_to(&self, buf: &[u8], target: SocketAddr) -> io::Result<usize> {
        self.reg
            .try_io(Direction::Write, || self.io().send_to(buf, target))
    }

    /// Attempts a non-blocking receive with sender address without awaiting.
    pub fn try_recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.reg
            .try_io(Direction::Read, || self.io().recv_from(buf))
    }

    /// Attempts a non-blocking peek from the connected peer without awaiting.
    pub fn try_peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.reg.try_io(Direction::Read, || self.io().peek(buf))
    }

    /// Attempts a non-blocking peek with sender address without awaiting.
    pub fn try_peek_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.reg
            .try_io(Direction::Read, || self.io().peek_from(buf))
    }

    /// Returns the local socket address of this UDP socket.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io().local_addr()
    }

    /// Returns the remote address to which this socket is connected.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.io().peer_addr()
    }

    /// Gets the value of the `SO_ERROR` option on this socket.
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        self.io().take_error()
    }

    /// Gets the value of the IPv4 TTL or IPv6 unicast hop limit for this socket.
    pub fn ttl(&self) -> io::Result<u32> {
        opts::get_ttl(handle(self.io()), self.local_addr()?.is_ipv6(), || {
            self.io().ttl()
        })
    }

    /// Sets the value of the IPv4 TTL or IPv6 unicast hop limit for this socket.
    pub fn set_ttl(&self, ttl: u32) -> io::Result<()> {
        opts::ttl(handle(self.io()), self.local_addr()?.is_ipv6(), ttl, |v| {
            self.io().set_ttl(v)
        })
    }

    /// Gets the value of the `SO_BROADCAST` option for this socket.
    pub fn broadcast(&self) -> io::Result<bool> {
        self.io().broadcast()
    }

    /// Sets the value of the `SO_BROADCAST` option for this socket.
    pub fn set_broadcast(&self, on: bool) -> io::Result<()> {
        self.io().set_broadcast(on)
    }

    /// Gets the value of the `IP_MULTICAST_LOOP` option for this socket.
    pub fn multicast_loop_v4(&self) -> io::Result<bool> {
        self.io().multicast_loop_v4()
    }

    /// Sets the value of the `IP_MULTICAST_LOOP` option for this socket.
    pub fn set_multicast_loop_v4(&self, on: bool) -> io::Result<()> {
        self.io().set_multicast_loop_v4(on)
    }

    /// Gets the value of the `IP_MULTICAST_TTL` option for this socket.
    pub fn multicast_ttl_v4(&self) -> io::Result<u32> {
        self.io().multicast_ttl_v4()
    }

    /// Sets the value of the `IP_MULTICAST_TTL` option for this socket.
    pub fn set_multicast_ttl_v4(&self, ttl: u32) -> io::Result<()> {
        self.io().set_multicast_ttl_v4(ttl)
    }

    /// Gets the value of the `IPV6_MULTICAST_LOOP` option for this socket.
    pub fn multicast_loop_v6(&self) -> io::Result<bool> {
        self.io().multicast_loop_v6()
    }

    /// Sets the value of the `IPV6_MULTICAST_LOOP` option for this socket.
    pub fn set_multicast_loop_v6(&self, on: bool) -> io::Result<()> {
        self.io().set_multicast_loop_v6(on)
    }

    /// Joins an IPv4 multicast group (`IP_ADD_MEMBERSHIP`).
    pub fn join_multicast_v4(&self, multiaddr: &Ipv4Addr, interface: &Ipv4Addr) -> io::Result<()> {
        self.io().join_multicast_v4(multiaddr, interface)
    }

    /// Joins an IPv6 multicast group (`IPV6_JOIN_GROUP`).
    pub fn join_multicast_v6(&self, multiaddr: &Ipv6Addr, interface: u32) -> io::Result<()> {
        self.io().join_multicast_v6(multiaddr, interface)
    }

    /// Leaves an IPv4 multicast group (`IP_DROP_MEMBERSHIP`).
    pub fn leave_multicast_v4(&self, multiaddr: &Ipv4Addr, interface: &Ipv4Addr) -> io::Result<()> {
        self.io().leave_multicast_v4(multiaddr, interface)
    }

    /// Leaves an IPv6 multicast group (`IPV6_LEAVE_GROUP`).
    pub fn leave_multicast_v6(&self, multiaddr: &Ipv6Addr, interface: u32) -> io::Result<()> {
        self.io().leave_multicast_v6(multiaddr, interface)
    }

    /// Gets the value of the `SO_RCVBUF` option in bytes.
    pub fn recv_buffer_size(&self) -> io::Result<usize> {
        sock::get(handle(self.io()), sock::SOL, sock::RCVBUF).map(|n| n as usize)
    }

    /// Sets the value of the `SO_RCVBUF` option in bytes (`1..=i32::MAX`).
    pub fn set_recv_buffer_size(&self, bytes: usize) -> io::Result<()> {
        sock::set(
            handle(self.io()),
            sock::SOL,
            sock::RCVBUF,
            opts::buffer(bytes)?,
        )
    }

    /// Gets the value of the `SO_SNDBUF` option in bytes.
    pub fn send_buffer_size(&self) -> io::Result<usize> {
        sock::get(handle(self.io()), sock::SOL, sock::SNDBUF).map(|n| n as usize)
    }

    /// Sets the value of the `SO_SNDBUF` option in bytes (`1..=i32::MAX`).
    pub fn set_send_buffer_size(&self, bytes: usize) -> io::Result<()> {
        sock::set(
            handle(self.io()),
            sock::SOL,
            sock::SNDBUF,
            opts::buffer(bytes)?,
        )
    }
}

impl fmt::Debug for AsyncUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncUdpSocket").finish_non_exhaustive()
    }
}

impl Drop for AsyncUdpSocket {
    fn drop(&mut self) {
        if let Some(socket) = &self.inner {
            let _ = self.reg.deregister(handle(socket));
        }
    }
}

#[cfg(unix)]
impl AsFd for AsyncUdpSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.io().as_fd()
    }
}

#[cfg(unix)]
impl AsRawFd for AsyncUdpSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.io().as_raw_fd()
    }
}

#[cfg(windows)]
impl AsSocket for AsyncUdpSocket {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.io().as_socket()
    }
}

#[cfg(windows)]
impl AsRawSocket for AsyncUdpSocket {
    fn as_raw_socket(&self) -> RawSocket {
        self.io().as_raw_socket()
    }
}
