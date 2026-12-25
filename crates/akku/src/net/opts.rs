//! Pre-bind / pre-connect socket options (`SocketOpts` and `TcpKeepalive`).

use std::time::Duration;

/// Socket options applied when `akku` creates a socket, before `bind`/`connect`
/// (and before `listen`).
///
/// Every option is unset by default. Unset options keep the exact behaviour of
/// the plain constructor, so `bind_with(addr, &SocketOpts::new())` behaves like
/// `bind(addr)` (including `SO_REUSEADDR` on Unix TCP listeners, backlog `128`,
/// and the OS default for `IPV6_V6ONLY`).
///
/// # Validation
///
/// `bind_with` and `connect_with` validate every option before touching any
/// socket and return `ErrorKind::InvalidInput` for out-of-range values or for
/// options that do not apply to the protocol (`nodelay`, `keepalive`,
/// `zero_linger`, and `backlog` on UDP; `broadcast` on TCP; `backlog` on
/// `connect_with`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SocketOpts {
    pub(super) reuse_address: Option<bool>,
    #[cfg(unix)]
    pub(super) reuse_port: Option<bool>,
    pub(super) only_v6: Option<bool>,
    pub(super) nodelay: Option<bool>,
    pub(super) keepalive: Option<Option<TcpKeepalive>>,
    pub(super) zero_linger: Option<bool>,
    pub(super) recv_buffer_size: Option<usize>,
    pub(super) send_buffer_size: Option<usize>,
    pub(super) ttl: Option<u32>,
    pub(super) broadcast: Option<bool>,
    pub(super) backlog: Option<u32>,
}

impl SocketOpts {
    /// Creates a `SocketOpts` with every option unset.
    pub const fn new() -> Self {
        Self {
            reuse_address: None,
            #[cfg(unix)]
            reuse_port: None,
            only_v6: None,
            nodelay: None,
            keepalive: None,
            zero_linger: None,
            recv_buffer_size: None,
            send_buffer_size: None,
            ttl: None,
            broadcast: None,
            backlog: None,
        }
    }

    /// Configures `SO_REUSEADDR`.
    ///
    /// When unset, TCP listeners on Unix enable it (matching `std::net`), while
    /// all other sockets leave it off.
    ///
    /// On Windows TCP sockets, `SO_REUSEADDR` is never set (to prevent port
    /// hijacking): `true` is a no-op because Windows already permits rebinding
    /// over `TIME_WAIT`. On Windows UDP sockets, `true` sets `SO_REUSEADDR` for
    /// multicast port sharing.
    pub fn reuse_address(self, on: bool) -> Self {
        Self {
            reuse_address: Some(on),
            ..self
        }
    }

    /// Configures `SO_REUSEPORT` (Unix only).
    ///
    /// On Linux and Android this enables kernel load-balancing across listeners
    /// and UDP sockets bound to the same address; on Darwin it enables BSD port
    /// sharing. Absent on Windows at compile time.
    #[cfg(unix)]
    pub fn reuse_port(self, on: bool) -> Self {
        Self {
            reuse_port: Some(on),
            ..self
        }
    }

    /// Configures `IPV6_V6ONLY`.
    ///
    /// Applied only to IPv6 addresses and skipped for IPv4 addresses so
    /// multi-address resolution keeps working. When unset, the OS default is
    /// kept (dual-stack on Linux and Darwin, IPv6-only on Windows).
    pub fn only_v6(self, on: bool) -> Self {
        Self {
            only_v6: Some(on),
            ..self
        }
    }

    /// Configures `TCP_NODELAY` (TCP only).
    ///
    /// Rejected with `ErrorKind::InvalidInput` on UDP sockets.
    pub fn nodelay(self, on: bool) -> Self {
        Self {
            nodelay: Some(on),
            ..self
        }
    }

    /// Configures `SO_KEEPALIVE` and optional probe timers (TCP only).
    ///
    /// `None` disables keepalive; `Some(params)` enables it with the given
    /// [`TcpKeepalive`] parameters. Rejected with `ErrorKind::InvalidInput` on
    /// UDP sockets.
    pub fn keepalive(self, keepalive: Option<TcpKeepalive>) -> Self {
        Self {
            keepalive: Some(keepalive),
            ..self
        }
    }

    /// Configures `SO_LINGER` with a zero timeout (TCP only).
    ///
    /// When enabled, closing the socket sends `RST` and discards unsent data.
    /// Non-zero linger timeouts are not offered because they would block the
    /// single-threaded runtime on `close`. Rejected with
    /// `ErrorKind::InvalidInput` on UDP sockets.
    pub fn zero_linger(self, on: bool) -> Self {
        Self {
            zero_linger: Some(on),
            ..self
        }
    }

    /// Configures `SO_RCVBUF` in bytes (`1..=i32::MAX`).
    ///
    /// Set on listeners before `listen` so accepted sockets inherit it and TCP
    /// window scaling takes effect. OS caps (such as Linux `rmem_max` or macOS
    /// `kern.ipc.maxsockbuf`) are passed through.
    pub fn recv_buffer_size(self, bytes: usize) -> Self {
        Self {
            recv_buffer_size: Some(bytes),
            ..self
        }
    }

    /// Configures `SO_SNDBUF` in bytes (`1..=i32::MAX`).
    ///
    /// Set on listeners before `listen` so accepted sockets inherit it. OS caps
    /// (such as Linux `wmem_max` or macOS `kern.ipc.maxsockbuf`) are passed
    /// through.
    pub fn send_buffer_size(self, bytes: usize) -> Self {
        Self {
            send_buffer_size: Some(bytes),
            ..self
        }
    }

    /// Configures `IP_TTL` / unicast hops (`1..=255`).
    pub fn ttl(self, ttl: u32) -> Self {
        Self {
            ttl: Some(ttl),
            ..self
        }
    }

    /// Configures `SO_BROADCAST` (UDP only).
    ///
    /// Rejected with `ErrorKind::InvalidInput` on TCP sockets.
    pub fn broadcast(self, on: bool) -> Self {
        Self {
            broadcast: Some(on),
            ..self
        }
    }

    /// Configures the `listen` backlog (TCP listeners only).
    ///
    /// Defaults to `128` when unset. Values above `i32::MAX` are clamped, and
    /// the OS may cap further (such as Linux `somaxconn` or Darwin
    /// `kern.ipc.somaxconn`). Rejected with `ErrorKind::InvalidInput` on UDP
    /// sockets and `connect_with`.
    pub fn backlog(self, backlog: u32) -> Self {
        Self {
            backlog: Some(backlog),
            ..self
        }
    }
}

/// TCP keepalive parameters for [`SocketOpts::keepalive`] and
/// [`super::AsyncTcpStream::set_keepalive`].
///
/// Unset fields keep the OS default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TcpKeepalive {
    pub(super) idle: Option<Duration>,
    pub(super) interval: Option<Duration>,
    pub(super) retries: Option<u32>,
}

impl TcpKeepalive {
    /// Creates a `TcpKeepalive` with every parameter unset (OS defaults).
    pub const fn new() -> Self {
        Self {
            idle: None,
            interval: None,
            retries: None,
        }
    }

    /// Idle time before the first keepalive probe (`TCP_KEEPIDLE`; Darwin
    /// `TCP_KEEPALIVE`; Windows `SIO_KEEPALIVE_VALS`).
    ///
    /// Valid range: `1 s..=32_767 s` (rounded up to whole seconds on Unix,
    /// milliseconds on Windows). Out-of-range values return
    /// `ErrorKind::InvalidInput`.
    pub fn idle(self, idle: Duration) -> Self {
        Self {
            idle: Some(idle),
            ..self
        }
    }

    /// Interval between keepalive probes (`TCP_KEEPINTVL`; Windows
    /// `SIO_KEEPALIVE_VALS`).
    ///
    /// Valid range: `1 s..=32_767 s`. Out-of-range values return
    /// `ErrorKind::InvalidInput`.
    pub fn interval(self, interval: Duration) -> Self {
        Self {
            interval: Some(interval),
            ..self
        }
    }

    /// Unanswered probes before the connection drops (`TCP_KEEPCNT`).
    ///
    /// Valid range: `1..=127`. Out-of-range values return
    /// `ErrorKind::InvalidInput`.
    pub fn retries(self, retries: u32) -> Self {
        Self {
            retries: Some(retries),
            ..self
        }
    }
}
use super::sys::{sock, Handle};
use std::io;

pub(super) fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

pub(super) fn buffer(bytes: usize) -> io::Result<i32> {
    i32::try_from(bytes)
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(invalid)
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Listener,
    Stream,
    Udp,
}

impl TcpKeepalive {
    pub(super) fn validate(self) -> io::Result<()> {
        for t in [self.idle, self.interval].into_iter().flatten() {
            if !(Duration::from_secs(1)..=Duration::from_secs(32767)).contains(&t) {
                return Err(invalid());
            }
        }
        if self.retries.is_some_and(|n| !(1..=127).contains(&n)) {
            return Err(invalid());
        }
        Ok(())
    }
}

impl SocketOpts {
    pub(super) fn validate(&self, kind: Kind) -> io::Result<()> {
        if (kind != Kind::Listener && self.backlog.is_some())
            || (kind != Kind::Udp && self.broadcast.is_some())
            || (kind == Kind::Udp
                && (self.nodelay.is_some()
                    || self.keepalive.is_some()
                    || self.zero_linger.is_some()))
            || self.ttl.is_some_and(|v| !(1..=255).contains(&v))
        {
            return Err(invalid());
        }
        for bytes in [self.recv_buffer_size, self.send_buffer_size]
            .into_iter()
            .flatten()
        {
            buffer(bytes)?;
        }
        if let Some(k) = self.keepalive.flatten() {
            k.validate()?;
        }
        Ok(())
    }

    pub(super) fn apply(
        &self,
        h: Handle<'_>,
        kind: Kind,
        v6: bool,
        set_ipv4_ttl: impl FnOnce(u32) -> io::Result<()>,
    ) -> io::Result<()> {
        use sock::*;
        if v6 && kind != Kind::Listener {
            if let Some(v) = self.only_v6 {
                // UdpSocket and TcpStream have no std IPV6_V6ONLY setter.
                set(h, 41, V6ONLY, v.into())?;
            }
        }
        #[cfg(unix)]
        if let Some(v) = self.reuse_port {
            set(h, SOL, REUSEPORT, v.into())?;
        }
        if (cfg!(unix) || kind == Kind::Udp)
            && self
                .reuse_address
                .unwrap_or(cfg!(unix) && kind == Kind::Listener)
        {
            set(h, SOL, REUSEADDR, 1)?;
        }
        if let Some(v) = self.recv_buffer_size {
            set(h, SOL, RCVBUF, buffer(v)?)?;
        }
        if let Some(v) = self.send_buffer_size {
            set(h, SOL, SNDBUF, buffer(v)?)?;
        }
        if let Some(v) = self.ttl {
            ttl(h, v6, v, set_ipv4_ttl)?;
        }
        Ok(())
    }

    pub(super) fn stream(&self, stream: &std::net::TcpStream) -> io::Result<()> {
        let h = super::handle(stream);
        sock::protect(h)?;
        if let Some(v) = self.nodelay {
            stream.set_nodelay(v)?;
        }
        if let Some(v) = self.keepalive {
            sock::set_keepalive(h, v)?;
        }
        if let Some(v) = self.zero_linger {
            sock::set_zero_linger(h, v)?;
        }
        Ok(())
    }
}

pub(super) fn ttl(
    h: Handle<'_>,
    v6: bool,
    v: u32,
    set_ipv4: impl FnOnce(u32) -> io::Result<()>,
) -> io::Result<()> {
    if !(1..=255).contains(&v) {
        return Err(invalid());
    }
    if v6 {
        sock::set(h, 41, sock::HOPS, v as i32)
    } else {
        set_ipv4(v)
    }
}

pub(super) fn get_ttl(
    h: Handle<'_>,
    v6: bool,
    get_ipv4: impl FnOnce() -> io::Result<u32>,
) -> io::Result<u32> {
    if v6 {
        sock::get(h, 41, sock::HOPS).map(|v| v as u32)
    } else {
        get_ipv4()
    }
}
