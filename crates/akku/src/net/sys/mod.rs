//! Platform readiness multiplexer backends for `akku::net`.
//!
//! Each Tier-1 backend lives in its own allowlisted submodule and is gated to
//! its target OS and ABI-verified architectures (`_dev/DESIGN.md`
//! §Dependencies). Every backend exposes the same crate-internal surface:
//!
//! - `Poller::{new, register, deregister, arm, wait, unpark}`, all `&self`;
//! - `connect_nonblocking(addr, opts) -> (std::net::TcpStream, connected_now)`.
//!
//! Other native targets get the safe [`fallback`] below: the runtime still
//! parks on a `Condvar`, and socket registration returns
//! `io::ErrorKind::Unsupported`.

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
    )
))]
mod epoll;
#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
    )
))]
pub(crate) use epoll::reset_sigpipe_to_default;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
    )
))]
pub(crate) use epoll::Poller;

#[cfg(all(
    any(target_os = "macos", target_os = "ios"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod kqueue;
#[cfg(all(
    test,
    any(target_os = "macos", target_os = "ios"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub(crate) use kqueue::reset_sigpipe_to_default;
#[cfg(all(
    any(target_os = "macos", target_os = "ios"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub(crate) use kqueue::Poller;

#[cfg(all(
    target_os = "windows",
    any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86")
))]
pub(super) mod sock_win;
#[cfg(all(
    target_os = "windows",
    any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86")
))]
mod wsapoll;
#[cfg(all(
    target_os = "windows",
    any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86")
))]
pub(crate) use wsapoll::Poller;

#[cfg(not(any(
    all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64",
        )
    ),
    all(
        any(target_os = "macos", target_os = "ios"),
        any(target_arch = "aarch64", target_arch = "x86_64")
    ),
    all(
        target_os = "windows",
        any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86")
    ),
)))]
mod fallback;
#[cfg(all(
    test,
    unix,
    not(any(
        all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "x86",
                target_arch = "arm",
                target_arch = "riscv64",
            )
        ),
        all(
            any(target_os = "macos", target_os = "ios"),
            any(target_arch = "aarch64", target_arch = "x86_64")
        ),
    ))
))]
pub(crate) use fallback::reset_sigpipe_to_default;
#[cfg(not(any(
    all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64",
        )
    ),
    all(
        any(target_os = "macos", target_os = "ios"),
        any(target_arch = "aarch64", target_arch = "x86_64")
    ),
    all(
        target_os = "windows",
        any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86")
    ),
)))]
pub(crate) use fallback::Poller;

/// Borrowed OS socket handle passed to `register` / `deregister`.
#[cfg(unix)]
pub(crate) type Handle<'a> = std::os::fd::BorrowedFd<'a>;
/// Borrowed OS socket handle passed to `register` / `deregister`.
#[cfg(windows)]
pub(crate) type Handle<'a> = std::os::windows::io::BorrowedSocket<'a>;

/// Readiness interest direction for reactor arming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interest {
    pub(crate) readable: bool,
    pub(crate) writable: bool,
}

/// Readiness event reported by an OS poller turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadyEvent {
    pub(crate) token: u64,
    pub(crate) readable: bool,
    pub(crate) writable: bool,
    pub(crate) read_closed: bool,
    pub(crate) write_closed: bool,
    pub(crate) error: bool,
}

/// Converts a `Duration` timeout to whole milliseconds, rounding up so a short
/// non-zero timeout never becomes a busy `0`, and capping at `i32::MAX`.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", target_os = "windows")),
    allow(dead_code)
)]
pub(crate) fn timeout_ms(timeout: Option<std::time::Duration>) -> i32 {
    match timeout {
        None => -1,
        Some(d) => {
            let ms = d.as_nanos().div_ceil(1_000_000);
            i32::try_from(ms).unwrap_or(i32::MAX)
        }
    }
}

#[cfg(unix)]
#[path = "sock_unix.rs"]
pub(super) mod sock;
#[cfg(windows)]
pub(super) use sock_win as sock;

use super::{handle, opts::Kind, SocketOpts};
use std::{
    io,
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
};

// sockaddr_in and sockaddr_in6 have identical field offsets on all Tier 1
// targets. Darwin puts the length before the one-byte family.
#[repr(align(4))]
struct Address([u8; 28]);
impl Address {
    fn encode(&mut self, addr: SocketAddr) -> &[u8] {
        let bytes = &mut self.0;
        let (family, len) = if addr.is_ipv6() {
            (sock::INET6, 28)
        } else {
            (2, 16)
        };
        bytes[..2].copy_from_slice(&family_header(family, len));
        bytes[2..4].copy_from_slice(&addr.port().to_be_bytes());
        match addr {
            SocketAddr::V4(a) => bytes[4..8].copy_from_slice(&a.ip().octets()),
            SocketAddr::V6(a) => {
                bytes[4..8].copy_from_slice(&a.flowinfo().to_be_bytes());
                bytes[8..24].copy_from_slice(&a.ip().octets());
                bytes[24..28].copy_from_slice(&a.scope_id().to_ne_bytes());
            }
        }
        &bytes[..len]
    }
}

pub(super) fn family_header(family: i32, len: usize) -> [u8; 2] {
    if cfg!(target_vendor = "apple") {
        [len as u8, family as u8]
    } else {
        (family as u16).to_ne_bytes()
    }
}

pub(super) fn bind_tcp(addr: SocketAddr, opts: &SocketOpts) -> io::Result<TcpListener> {
    let socket = TcpListener::from(sock::new(
        if addr.is_ipv6() { sock::INET6 } else { 2 },
        false,
    )?);
    let h = handle(&socket);
    if let Some(on) = opts.only_v6.filter(|_| addr.is_ipv6()) {
        // Deprecated because std normally returns a bound listener. This one
        // was built from a fresh socket and bind_socket is still ahead.
        #[allow(deprecated)]
        socket.set_only_v6(on)?;
    }
    opts.apply(h, Kind::Listener, addr.is_ipv6(), |v| socket.set_ttl(v))?;
    sock::bind_socket(h, Address([0; 28]).encode(addr))?;
    sock::listen_socket(h, opts.backlog.unwrap_or(128).min(i32::MAX as u32) as i32)?;
    Ok(socket)
}

pub(super) fn bind_udp(addr: SocketAddr, opts: &SocketOpts) -> io::Result<UdpSocket> {
    let socket = UdpSocket::from(sock::new(
        if addr.is_ipv6() { sock::INET6 } else { 2 },
        true,
    )?);
    let h = handle(&socket);
    opts.apply(h, Kind::Udp, addr.is_ipv6(), |v| socket.set_ttl(v))?;
    if let Some(on) = opts.broadcast {
        socket.set_broadcast(on)?;
    }
    sock::bind_socket(h, Address([0; 28]).encode(addr))?;
    Ok(socket)
}

pub(super) fn connect_nonblocking(
    addr: SocketAddr,
    opts: &SocketOpts,
) -> io::Result<(TcpStream, bool)> {
    let stream = TcpStream::from(sock::new(
        if addr.is_ipv6() { sock::INET6 } else { 2 },
        false,
    )?);
    stream.set_nonblocking(true)?;
    let h = handle(&stream);
    opts.apply(h, Kind::Stream, addr.is_ipv6(), |v| stream.set_ttl(v))?;
    opts.stream(&stream)?;
    let connected = sock::connect_socket(h, Address([0; 28]).encode(addr))?;
    Ok((stream, connected))
}
