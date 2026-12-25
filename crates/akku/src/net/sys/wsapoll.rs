//! Windows `WSAPoll` + loopback TCP wakeup socketpair readiness backend.

#![allow(unsafe_code)]

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::io::{AsRawSocket, BorrowedSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use super::{Interest, ReadyEvent};

pub(crate) const POLLERR: i16 = 0x0001;
pub(crate) const POLLHUP: i16 = 0x0002;
pub(crate) const POLLNVAL: i16 = 0x0004;
pub(crate) const POLLWRNORM: i16 = 0x0010;
pub(crate) const POLLRDNORM: i16 = 0x0100;
pub(crate) const POLLRDBAND: i16 = 0x0200;

pub(crate) const SOCK_STREAM: i32 = 1;
pub(crate) const INVALID_SOCKET: usize = usize::MAX;
pub(crate) const SOCKET_ERROR: i32 = -1;
pub(crate) const WSAEWOULDBLOCK: i32 = 10035;
pub(crate) const WSAEINPROGRESS: i32 = 10036;
pub(crate) const WSAEINTR: i32 = 10004;
pub(crate) const WSAEINVAL: i32 = 10022;
pub(crate) const WSAEPROTOTYPE: i32 = 10041;
/// `WSASocketW` flags (`winsock2.h`); std uses the same pair.
pub(crate) const WSA_FLAG_OVERLAPPED: u32 = 0x01;
pub(crate) const WSA_FLAG_NO_HANDLE_INHERIT: u32 = 0x80;
/// `SetHandleInformation` mask/flag (`handleapi.h`).
pub(crate) const HANDLE_FLAG_INHERIT: u32 = 0x01;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WsaPollFd {
    pub(crate) fd: usize,
    pub(crate) events: i16,
    pub(crate) revents: i16,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<WsaPollFd>() == 16);
    assert!(core::mem::align_of::<WsaPollFd>() == 8);
    assert!(core::mem::offset_of!(WsaPollFd, fd) == 0);
    assert!(core::mem::offset_of!(WsaPollFd, events) == 8);
    assert!(core::mem::offset_of!(WsaPollFd, revents) == 10);
};

// 32-bit Windows (x86): SOCKET is 4 bytes + 2+2 = 8 bytes.
#[cfg(target_pointer_width = "32")]
const _: () = {
    assert!(core::mem::size_of::<WsaPollFd>() == 8);
    assert!(core::mem::align_of::<WsaPollFd>() == 4);
    assert!(core::mem::offset_of!(WsaPollFd, fd) == 0);
    assert!(core::mem::offset_of!(WsaPollFd, events) == 4);
    assert!(core::mem::offset_of!(WsaPollFd, revents) == 6);
};

// SAFETY: every declaration matches the platform C ABI signature (argument and
// return widths per DESIGN.md §Dependencies); callers uphold each function's
// pointer and descriptor preconditions at the call site.
#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSAPoll(fdarray: *mut WsaPollFd, fds: u32, timeout: i32) -> i32;
    fn WSAGetLastError() -> i32;
}

const ARM_READ: u8 = 0b01;
const ARM_WRITE: u8 = 0b10;

/// A registered socket and the directions it currently waits for.
struct Entry {
    socket: usize,
    armed: u8,
}

#[derive(Default)]
struct Table {
    entries: HashMap<u64, Entry>,
}

/// Scratch arrays rebuilt on every wait (slot `0` is the wake socket).
#[derive(Default)]
struct Scratch {
    fds: Vec<WsaPollFd>,
    tokens: Vec<u64>,
}

pub(crate) struct Poller {
    wake_reader: TcpStream,
    wake_writer: TcpStream,
    /// Coalesces `unpark` calls until the wake socket is drained in `wait`.
    notified: AtomicBool,
    /// Set while a `wait` may block, so cross-thread `arm` calls interrupt it.
    polling: AtomicBool,
    max_events: usize,
    table: Mutex<Table>,
    scratch: Mutex<Scratch>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns 8 unpredictable bytes without an RNG dependency.
fn nonce() -> [u8; 8] {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(std::process::id().into());
    hasher.finish().to_ne_bytes()
}

/// Builds a connected loopback TCP pair (curl `socketpair.c` approach): the
/// accepted peer must be our own connecting socket, proven by its address and
/// an 8-byte nonce, so another local process cannot hijack the listener.
fn wake_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let addr = listener.local_addr()?;
    let mut writer = TcpStream::connect(addr)?;
    let expected_peer = writer.local_addr()?;
    let token = nonce();
    writer.write_all(&token)?;
    for _ in 0..8 {
        let (mut reader, peer) = listener.accept()?;
        if peer != expected_peer {
            continue; // Somebody else connected first; drop them.
        }
        let mut got = [0u8; 8];
        reader.read_exact(&mut got)?;
        if got != token {
            break;
        }
        reader.set_nonblocking(true)?;
        writer.set_nonblocking(true)?;
        writer.set_nodelay(true)?;
        return Ok((reader, writer));
    }
    Err(io::Error::other(
        "could not establish the reactor wakeup socket pair",
    ))
}

impl Poller {
    pub(crate) fn new(max_events: usize) -> io::Result<Self> {
        // Creating std sockets first also runs std's one-time `WSAStartup`,
        // which every raw Winsock call below relies on.
        let (wake_reader, wake_writer) = wake_pair()?;
        Ok(Self {
            wake_reader,
            wake_writer,
            notified: AtomicBool::new(false),
            polling: AtomicBool::new(false),
            max_events: max_events.max(1),
            table: Mutex::new(Table::default()),
            scratch: Mutex::new(Scratch::default()),
        })
    }

    pub(crate) fn register(&self, sock: BorrowedSocket<'_>, token: u64) -> io::Result<()> {
        let socket = usize::try_from(sock.as_raw_socket())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        lock(&self.table)
            .entries
            .insert(token, Entry { socket, armed: 0 });
        Ok(())
    }

    pub(crate) fn deregister(&self, _sock: BorrowedSocket<'_>, token: u64) -> io::Result<()> {
        lock(&self.table).entries.remove(&token);
        Ok(())
    }

    /// Adds `interest` to the socket's armed set. `WSAPoll` is
    /// level-triggered, so only directions a task waits for are polled, and
    /// each is disarmed again once delivered (no idle `POLLWRNORM` spin).
    pub(crate) fn arm(&self, token: u64, interest: Interest) {
        let bits = if interest.readable { ARM_READ } else { 0 }
            | if interest.writable { ARM_WRITE } else { 0 };
        let changed = match lock(&self.table).entries.get_mut(&token) {
            Some(entry) if entry.armed & bits != bits => {
                entry.armed |= bits;
                true
            }
            _ => false,
        };
        // A wait already in progress polls a stale set; interrupt it.
        if changed && self.polling.load(Ordering::SeqCst) {
            self.unpark();
        }
    }

    pub(crate) fn wait(
        &self,
        events: &mut Vec<ReadyEvent>,
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        let mut scratch = lock(&self.scratch);
        let Scratch { fds, tokens } = &mut *scratch;
        fds.clear();
        tokens.clear();
        fds.push(WsaPollFd {
            fd: usize::try_from(self.wake_reader.as_raw_socket()).unwrap_or(INVALID_SOCKET),
            events: POLLRDNORM,
            revents: 0,
        });
        tokens.push(0);

        self.polling.store(true, Ordering::SeqCst);
        {
            let table = lock(&self.table);
            for (&token, entry) in &table.entries {
                if entry.armed == 0 {
                    continue;
                }
                let mut mask = 0;
                if entry.armed & ARM_READ != 0 {
                    mask |= POLLRDNORM;
                }
                if entry.armed & ARM_WRITE != 0 {
                    mask |= POLLWRNORM;
                }
                fds.push(WsaPollFd {
                    fd: entry.socket,
                    events: mask,
                    revents: 0,
                });
                tokens.push(token);
            }
        }

        let count = u32::try_from(fds.len()).unwrap_or(u32::MAX);
        // SAFETY: `fds` is an initialized, exclusively borrowed slice of
        // `count >= 1` `WsaPollFd`s (slot 0 is always the wake socket, so
        // `WSAPoll` never sees an empty array); Winsock writes only the
        // `revents` fields inside it.
        let ret = unsafe { WSAPoll(fds.as_mut_ptr(), count, super::timeout_ms(timeout)) };
        self.polling.store(false, Ordering::SeqCst);
        if ret == SOCKET_ERROR {
            // SAFETY: `WSAGetLastError` has no preconditions; it reads the
            // calling thread's last Winsock error.
            let code = unsafe { WSAGetLastError() };
            return if code == WSAEINTR {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(code))
            };
        }

        if fds[0].revents != 0 {
            let mut sink = [0u8; 64];
            loop {
                match (&self.wake_reader).read(&mut sink) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            self.notified.store(false, Ordering::SeqCst);
        }

        let mut table = lock(&self.table);
        let mut delivered = 0;
        for (fd, &token) in fds.iter().zip(tokens.iter()).skip(1) {
            let revents = fd.revents;
            if revents == 0 {
                continue;
            }
            if delivered == self.max_events {
                break; // The rest stay armed and are reported next turn.
            }
            delivered += 1;
            let readable = revents & (POLLRDNORM | POLLRDBAND) != 0;
            let writable = revents & POLLWRNORM != 0;
            let hangup = revents & POLLHUP != 0;
            let error = revents & (POLLERR | POLLNVAL) != 0;
            // `POLLHUP`/`POLLERR`/`POLLNVAL` are reported regardless of the
            // requested events, so they disarm (and wake) both directions.
            let mut disarm = 0;
            if readable || hangup || error {
                disarm |= ARM_READ;
            }
            if writable || hangup || error {
                disarm |= ARM_WRITE;
            }
            if let Some(entry) = table.entries.get_mut(&token) {
                entry.armed &= !disarm;
            }
            events.push(ReadyEvent {
                token,
                readable,
                writable,
                read_closed: hangup,
                write_closed: hangup,
                error,
            });
        }
        Ok(())
    }

    pub(crate) fn unpark(&self) {
        if self.notified.swap(true, Ordering::SeqCst) {
            return;
        }
        // `WouldBlock` means unread wake bytes are pending: already readable.
        if let Err(e) = (&self.wake_writer).write(&[1]) {
            if e.kind() != io::ErrorKind::WouldBlock {
                self.notified.store(false, Ordering::SeqCst);
            }
        }
    }
}
