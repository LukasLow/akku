//! Socket creation, nonblocking connect and socket options for Unix.
#![allow(unsafe_code)]
use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_vendor = "apple")]
mod abi {
    pub(crate) const INET6: i32 = 30;
    pub(crate) const SOL: i32 = 65535;
    pub(crate) const REUSEADDR: i32 = 4;
    pub(crate) const REUSEPORT: i32 = 512;
    pub(crate) const KEEPALIVE: i32 = 8;
    pub(crate) const RCVBUF: i32 = 4098;
    pub(crate) const SNDBUF: i32 = 4097;
    pub(crate) const V6ONLY: i32 = 27;
    pub(crate) const HOPS: i32 = 4;
    pub(crate) const LINGER: i32 = 0x1080; // SO_LINGER_SEC
    pub(crate) const IDLE: i32 = 16;
    pub(crate) const INTERVAL: i32 = 257;
    pub(crate) const COUNT: i32 = 258;
    pub(crate) const IN_PROGRESS: i32 = 36;
}

#[cfg(not(target_vendor = "apple"))]
mod abi {
    pub(crate) const INET6: i32 = 10;
    pub(crate) const SOL: i32 = 1;
    pub(crate) const REUSEADDR: i32 = 2;
    pub(crate) const REUSEPORT: i32 = 15;
    pub(crate) const KEEPALIVE: i32 = 9;
    pub(crate) const RCVBUF: i32 = 8;
    pub(crate) const SNDBUF: i32 = 7;
    pub(crate) const V6ONLY: i32 = 26;
    pub(crate) const HOPS: i32 = 16;
    pub(crate) const LINGER: i32 = 13;
    pub(crate) const IDLE: i32 = 4;
    pub(crate) const INTERVAL: i32 = 5;
    pub(crate) const COUNT: i32 = 6;
    pub(crate) const IN_PROGRESS: i32 = 115;
}
pub(crate) use abi::*;

use super::Handle;
use crate::net::TcpKeepalive;
use std::time::Duration;

// SAFETY: socket handles and socklen_t match the platform socket ABI.
unsafe extern "C" {
    fn setsockopt(fd: i32, level: i32, key: i32, value: *const c_void, len: u32) -> i32;
    fn getsockopt(fd: i32, level: i32, key: i32, value: *mut c_void, len: *mut u32) -> i32;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn send(fd: i32, buf: *const c_void, len: usize, flags: i32) -> isize;
    fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
    fn bind(fd: i32, addr: *const c_void, len: u32) -> i32;
    fn connect(fd: i32, addr: *const c_void, len: u32) -> i32;
    fn listen(fd: i32, backlog: i32) -> i32;
    #[cfg(target_vendor = "apple")]
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

fn check(rc: i32) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn bind_socket(h: Handle<'_>, addr: &[u8]) -> io::Result<()> {
    // SAFETY: h is live and the kernel reads at most the supplied slice length.
    check(unsafe { bind(h.as_raw_fd(), addr.as_ptr().cast(), addr.len() as _) })
}

pub(crate) fn listen_socket(h: Handle<'_>, backlog: i32) -> io::Result<()> {
    // SAFETY: the handle stays open through this scalar-only call.
    check(unsafe { listen(h.as_raw_fd(), backlog) })
}

pub(crate) fn connect_socket(h: Handle<'_>, addr: &[u8]) -> io::Result<bool> {
    // SAFETY: h is borrowed, and the OS copies the address within this call.
    let rc = unsafe { connect(h.as_raw_fd(), addr.as_ptr().cast(), addr.len() as _) };
    if rc == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(4 | IN_PROGRESS) => Ok(false),
        _ => Err(e),
    }
}

fn set_words(h: Handle<'_>, level: i32, key: i32, words: &[i32]) -> io::Result<()> {
    // SAFETY: the initialized integer array covers the exact byte count passed.
    check(unsafe {
        setsockopt(
            h.as_raw_fd(),
            level,
            key,
            words.as_ptr().cast(),
            std::mem::size_of_val(words) as _,
        )
    })
}

pub(crate) fn set(h: Handle<'_>, level: i32, key: i32, v: i32) -> io::Result<()> {
    set_words(h, level, key, &[v])
}

fn get_words<const N: usize>(h: Handle<'_>, level: i32, key: i32) -> io::Result<[i32; N]> {
    let mut value = [0i32; N];
    let mut len = std::mem::size_of_val(&value) as u32;
    // SAFETY: len describes writable, exclusively borrowed storage. All bit patterns are valid.
    check(unsafe {
        getsockopt(
            h.as_raw_fd(),
            level,
            key,
            value.as_mut_ptr().cast(),
            &mut len,
        )
    })?;
    if len as usize != std::mem::size_of_val(&value) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

pub(crate) fn get(h: Handle<'_>, level: i32, key: i32) -> io::Result<i32> {
    Ok(get_words::<1>(h, level, key)?[0])
}

pub(crate) fn linger(h: Handle<'_>) -> io::Result<Option<Duration>> {
    let [on, seconds] = get_words(h, SOL, LINGER)?;
    Ok((on != 0).then(|| Duration::from_secs(seconds as u64)))
}

pub(crate) fn set_zero_linger(h: Handle<'_>, on: bool) -> io::Result<()> {
    set_words(h, SOL, LINGER, &[on.into(), 0])
}

pub(crate) fn new(domain: i32, udp: bool) -> io::Result<OwnedFd> {
    let ty = if udp { 2 } else { 1 };
    #[cfg(not(target_vendor = "apple"))]
    // SOCK_CLOEXEC | SOCK_NONBLOCK
    let ty = ty | 0x80000 | 0x800;
    // SAFETY: socket takes scalar arguments and returns a fresh descriptor on success.
    let raw = unsafe { socket(domain, ty, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: raw is the unique descriptor just returned by socket.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    #[cfg(target_vendor = "apple")]
    // SAFETY: raw is still owned by fd. F_SETFD takes an int flag (FD_CLOEXEC).
    check(unsafe { fcntl(raw, 2, 1i32) })?;
    Ok(fd)
}

pub(crate) fn protect(_h: Handle<'_>) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    set(_h, SOL, 0x1022, 1)?; // SO_NOSIGPIPE
    Ok(())
}

pub(crate) fn set_keepalive(h: Handle<'_>, ka: Option<TcpKeepalive>) -> io::Result<()> {
    if let Some(k) = ka {
        k.validate()?;
    }
    set(h, SOL, KEEPALIVE, ka.is_some().into())?;
    if let Some(k) = ka {
        for (key, t) in [(IDLE, k.idle), (INTERVAL, k.interval)] {
            if let Some(t) = t {
                set(h, 6, key, t.as_nanos().div_ceil(1_000_000_000) as i32)?;
            }
        }
        if let Some(n) = k.retries {
            set(h, 6, COUNT, n as i32)?;
        }
    }
    Ok(())
}

// Rust 1.85 UnixStream::write uses write(2) without suppressing SIGPIPE.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn send_no_signal(h: Handle<'_>, buf: &[u8]) -> io::Result<usize> {
    const MSG_NOSIGNAL: i32 = 0x4000;
    // SAFETY: the descriptor is borrowed for this call and send reads at most
    // buf.len() initialized bytes without retaining the slice pointer.
    let n = unsafe { send(h.as_raw_fd(), buf.as_ptr().cast(), buf.len(), MSG_NOSIGNAL) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}
