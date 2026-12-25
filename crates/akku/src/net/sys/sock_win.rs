//! Winsock socket creation, options, and AF_UNIX streams.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::net::TcpStream;
use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket};
use std::path::Path;

#[cfg(test)]
use super::wsapoll::WsaPollFd;
use super::wsapoll::{
    HANDLE_FLAG_INHERIT, INVALID_SOCKET, SOCKET_ERROR, SOCK_STREAM, WSAEINPROGRESS, WSAEINTR,
    WSAEINVAL, WSAEPROTOTYPE, WSAEWOULDBLOCK, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED,
};

/// `AF_UNIX` address family (`winsock2.h` / `afunix.h`).
pub(crate) const AF_UNIX: i32 = 1;

/// Windows `SOCKADDR_UN` (`afunix.h`, `UNIX_PATH_MAX = 108`).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct SockAddrUn {
    pub(crate) sun_family: u16,
    pub(crate) sun_path: [u8; 108],
}

const _: () = {
    assert!(core::mem::size_of::<SockAddrUn>() == 110);
    assert!(core::mem::align_of::<SockAddrUn>() == 2);
    assert!(core::mem::offset_of!(SockAddrUn, sun_family) == 0);
    assert!(core::mem::offset_of!(SockAddrUn, sun_path) == 2);
};

// SAFETY: signatures match `winsock2.h` as declared by std's `windows_sys.rs`
// and `windows-sys` (`SOCKET` = `usize`, `int` = `i32`, `DWORD`/`GROUP` =
// `u32`; the protocol-info pointer is always null). Callers uphold pointer and
// socket preconditions at every call site.
#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSASocketW(
        af: i32,
        ty: i32,
        protocol: i32,
        protocol_info: *const c_void,
        group: u32,
        flags: u32,
    ) -> usize;
    fn bind(s: usize, name: *const c_void, namelen: i32) -> i32;
    fn listen(s: usize, backlog: i32) -> i32;
    fn accept(s: usize, addr: *mut c_void, addrlen: *mut i32) -> usize;
    fn connect(s: usize, name: *const c_void, namelen: i32) -> i32;
    #[cfg(test)]
    fn WSAPoll(fdarray: *mut WsaPollFd, fds: u32, timeout: i32) -> i32;
    fn WSAGetLastError() -> i32;
}

// SAFETY: matches `BOOL SetHandleInformation(HANDLE, DWORD, DWORD)` from
// `kernel32` (`BOOL` is `i32`, `HANDLE` a pointer, `DWORD` `u32`). Callers pass
// an open socket handle.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
}

// BY_HANDLE_FILE_INFORMATION (fileapi.h). FILETIME is two DWORDs with DWORD alignment.
#[repr(C)]
#[derive(Default)]
struct FileInformation {
    attributes: u32,
    creation: [u32; 2],
    access: [u32; 2],
    write: [u32; 2],
    volume_serial: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

// SAFETY: kernel32 takes a HANDLE and a writable BY_HANDLE_FILE_INFORMATION
// pointer and returns a Win32 BOOL. The caller keeps both live through the call.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandle(handle: *mut c_void, info: *mut FileInformation) -> i32;
}

pub(crate) fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    // OpenOptions wraps CreateFileW and File calls CloseHandle on every exit.
    // Query the reparse point itself without requesting data access.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = FileInformation::default();
    // SAFETY: file owns the live handle and info is an exclusive, correctly
    // aligned output buffer of the exact Win32 layout. Every field is a DWORD.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let index = (u64::from(info.index_high) << 32) | u64::from(info.index_low);
    Ok((u64::from(info.volume_serial), index))
}

fn last_wsa_error() -> i32 {
    // SAFETY: `WSAGetLastError` has no preconditions; it reads the calling
    // thread's last Winsock error code.
    unsafe { WSAGetLastError() }
}

pub(crate) fn sockaddr_un_from_path(path: &Path) -> io::Result<(SockAddrUn, i32)> {
    let s = path
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 Unix socket path"))?;
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() >= 108 || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Unix socket path",
        ));
    }
    let mut addr = SockAddrUn {
        sun_family: AF_UNIX as u16,
        sun_path: [0u8; 108],
    };
    addr.sun_path[..bytes.len()].copy_from_slice(bytes);
    let len = (2 + bytes.len() + 1) as i32;
    Ok((addr, len))
}

pub(crate) fn new_unix_stream_socket() -> io::Result<OwnedSocket> {
    new(AF_UNIX, false)
}

pub(crate) fn bind_and_listen_unix(
    stream: &TcpStream,
    addr: &SockAddrUn,
    namelen: i32,
) -> io::Result<()> {
    if !(2..=std::mem::size_of::<SockAddrUn>() as i32).contains(&namelen) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let sock = usize::try_from(stream.as_raw_socket())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `sock` is an open socket owned by `stream`; `addr` is an
    // initialized `SockAddrUn` and `namelen <= size_of::<SockAddrUn>()`.
    let rc = unsafe { bind(sock, (addr as *const SockAddrUn).cast::<c_void>(), namelen) };
    if rc == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(last_wsa_error()));
    }
    // SAFETY: `sock` is an open, bound socket owned by `stream`.
    let rc = unsafe { listen(sock, 128) };
    if rc == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(last_wsa_error()));
    }
    Ok(())
}

pub(crate) fn accept_unix(listener: &TcpStream) -> io::Result<TcpStream> {
    let sock = usize::try_from(listener.as_raw_socket())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut peer = SockAddrUn {
        sun_family: 0,
        sun_path: [0u8; 108],
    };
    let mut peer_len = core::mem::size_of::<SockAddrUn>() as i32;
    // SAFETY: `sock` is an open listening socket owned by `listener`; `peer`
    // is a valid, writable `SockAddrUn` and `peer_len` holds its byte size.
    let raw = unsafe {
        accept(
            sock,
            (&mut peer as *mut SockAddrUn).cast::<c_void>(),
            &mut peer_len,
        )
    };
    if raw == INVALID_SOCKET {
        return Err(io::Error::from_raw_os_error(last_wsa_error()));
    }
    // SAFETY: `raw` is a newly accepted socket (`!= INVALID_SOCKET`) that
    // nothing else owns; `OwnedSocket` takes sole ownership.
    let owned = unsafe { OwnedSocket::from_raw_socket(raw as RawSocket) };
    clear_inherit(&owned)?;
    Ok(TcpStream::from(owned))
}

pub(crate) fn connect_unix_nonblocking(
    stream: &TcpStream,
    addr: &SockAddrUn,
    namelen: i32,
) -> io::Result<bool> {
    if !(2..=std::mem::size_of::<SockAddrUn>() as i32).contains(&namelen) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let sock = usize::try_from(stream.as_raw_socket())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `sock` is an open socket owned by `stream`; `addr` is an
    // initialized `SockAddrUn` and `namelen <= size_of::<SockAddrUn>()`.
    let rc = unsafe { connect(sock, (addr as *const SockAddrUn).cast::<c_void>(), namelen) };
    if rc == 0 {
        return Ok(true);
    }
    let code = last_wsa_error();
    match code {
        WSAEWOULDBLOCK | WSAEINPROGRESS | WSAEINTR => Ok(false),
        _ => Err(io::Error::from_raw_os_error(code)),
    }
}

#[cfg(test)]
fn wsa_poll_fds(fds: &mut [WsaPollFd], timeout_ms: i32) -> io::Result<usize> {
    let count = u32::try_from(fds.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many poll descriptors"))?;
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WSAPoll requires at least one descriptor",
        ));
    }
    // SAFETY: `fds` is an exclusively borrowed, initialized slice of `count >= 1`
    // `WsaPollFd` structs; `WSAPoll` writes only their `revents` fields.
    let rc = unsafe { WSAPoll(fds.as_mut_ptr(), count, timeout_ms) };
    if rc == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(last_wsa_error()));
    }
    Ok(rc as usize)
}

pub(crate) const INET6: i32 = 23;
pub(crate) const SOL: i32 = 65535;
pub(crate) const REUSEADDR: i32 = 4;

pub(crate) const KEEPALIVE: i32 = 8;
pub(crate) const RCVBUF: i32 = 4098;
pub(crate) const SNDBUF: i32 = 4097;
pub(crate) const V6ONLY: i32 = 27;
pub(crate) const HOPS: i32 = 4;

use super::Handle;
use crate::net::TcpKeepalive;
use std::time::Duration;
#[link(name = "ws2_32")]
// SAFETY: socket handles and socklen_t match the platform socket ABI.
unsafe extern "system" {
    fn setsockopt(fd: usize, level: i32, key: i32, value: *const c_void, len: i32) -> i32;
    fn getsockopt(fd: usize, level: i32, key: i32, value: *mut c_void, len: *mut i32) -> i32;
    fn WSAIoctl(
        s: usize,
        code: u32,
        input: *const c_void,
        size: u32,
        output: *mut c_void,
        capacity: u32,
        written: *mut u32,
        overlapped: *mut c_void,
        callback: *mut c_void,
    ) -> i32;
}

fn check(rc: i32) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::from_raw_os_error(last_wsa_error()))
    } else {
        Ok(())
    }
}

pub(crate) fn bind_socket(h: Handle<'_>, addr: &[u8]) -> io::Result<()> {
    // SAFETY: h is live and the kernel reads at most the supplied slice length.
    check(unsafe {
        bind(
            h.as_raw_socket() as usize,
            addr.as_ptr().cast(),
            addr.len() as _,
        )
    })
}

pub(crate) fn listen_socket(h: Handle<'_>, backlog: i32) -> io::Result<()> {
    // SAFETY: the handle stays open through this scalar-only call.
    check(unsafe { listen(h.as_raw_socket() as usize, backlog) })
}

pub(crate) fn connect_socket(h: Handle<'_>, addr: &[u8]) -> io::Result<bool> {
    // SAFETY: h is borrowed, and the OS copies the address within this call.
    let rc = unsafe {
        connect(
            h.as_raw_socket() as usize,
            addr.as_ptr().cast(),
            addr.len() as _,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let e = io::Error::from_raw_os_error(last_wsa_error());
    match e.raw_os_error() {
        Some(WSAEWOULDBLOCK | WSAEINPROGRESS | WSAEINTR) => Ok(false),
        _ => Err(e),
    }
}

fn set_words(h: Handle<'_>, level: i32, key: i32, words: &[i32]) -> io::Result<()> {
    // SAFETY: the initialized integer array covers the exact byte count passed.
    check(unsafe {
        setsockopt(
            h.as_raw_socket() as usize,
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

pub(crate) fn get(h: Handle<'_>, level: i32, key: i32) -> io::Result<i32> {
    let mut value = 0i32;
    let mut len = std::mem::size_of_val(&value) as i32;
    // SAFETY: len describes writable, exclusively borrowed storage. All bit patterns are valid.
    check(unsafe {
        getsockopt(
            h.as_raw_socket() as usize,
            level,
            key,
            std::ptr::addr_of_mut!(value).cast(),
            &mut len,
        )
    })?;
    match len {
        4 => Ok(value),
        // Providers can return a short SO_KEEPALIVE flag. The buffer starts
        // zeroed, so unwritten bytes cannot turn a false flag into true.
        1 | 2 if level == SOL && key == KEEPALIVE => Ok(i32::from(value != 0)),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub(crate) fn linger(h: Handle<'_>) -> io::Result<Option<Duration>> {
    let v = get(h, SOL, 0x80)? as u32;
    let (on, seconds) = (v & 65535, v >> 16);
    Ok((on != 0).then(|| Duration::from_secs(seconds as u64)))
}

pub(crate) fn set_zero_linger(h: Handle<'_>, on: bool) -> io::Result<()> {
    set(h, SOL, 0x80, on.into())
}

/// Calls `WSASocketW` for a socket with `flags`, adopting the result.
fn wsa_socket(family: i32, udp: bool, flags: u32) -> Result<OwnedSocket, i32> {
    // SAFETY: plain integer arguments plus a null protocol-info pointer,
    // which `WSASocketW` documents as "use the first matching provider";
    // Winsock is initialized because a runtime (and thus the std wake socket
    // pair) exists.
    let raw = unsafe {
        WSASocketW(
            family,
            if udp { 2 } else { SOCK_STREAM },
            if family == AF_UNIX {
                0
            } else if udp {
                17
            } else {
                6
            },
            std::ptr::null(),
            0,
            flags,
        )
    };
    if raw == INVALID_SOCKET {
        // SAFETY: `WSAGetLastError` has no preconditions.
        return Err(unsafe { WSAGetLastError() });
    }
    // SAFETY: `raw` is a fresh, valid socket (checked `!= INVALID_SOCKET`)
    // that nothing else owns; `OwnedSocket` takes sole ownership and closes
    // it on every later error path.
    Ok(unsafe { OwnedSocket::from_raw_socket(raw as RawSocket) })
}

/// Creates a socket that child processes do not inherit, exactly as std
/// does (`library/std/src/sys/net/connection/socket/windows.rs`, `Socket::new`):
/// `WSA_FLAG_NO_HANDLE_INHERIT` first, and on systems that reject the flag
/// (`WSAEINVAL` / `WSAEPROTOTYPE`) a socket without it whose handle
/// inheritance is cleared with `SetHandleInformation`.
pub(crate) fn new(family: i32, udp: bool) -> io::Result<OwnedSocket> {
    match wsa_socket(
        family,
        udp,
        WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
    ) {
        Ok(socket) => Ok(socket),
        Err(code) if code == WSAEINVAL || code == WSAEPROTOTYPE => {
            let socket = wsa_socket(family, udp, WSA_FLAG_OVERLAPPED)
                .map_err(io::Error::from_raw_os_error)?;
            clear_inherit(&socket)?;
            Ok(socket)
        }
        Err(code) => Err(io::Error::from_raw_os_error(code)),
    }
}

/// Clears `HANDLE_FLAG_INHERIT` on `socket` (std's `set_no_inherit`).
fn clear_inherit(socket: &OwnedSocket) -> io::Result<()> {
    // SAFETY: `socket` is open and borrowed for the duration of the call; a
    // Winsock `SOCKET` is a kernel handle that `SetHandleInformation` accepts
    // (std does the same in `OwnedSocket::set_no_inherit`).
    let ok = unsafe {
        SetHandleInformation(
            socket.as_raw_socket() as usize as *mut c_void,
            HANDLE_FLAG_INHERIT,
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn protect(_: Handle<'_>) -> io::Result<()> {
    Ok(())
}

fn ioctl(h: Handle<'_>, code: u32, data: &[u32]) -> io::Result<()> {
    let mut written = 0;
    // SAFETY: the initialized input covers the given byte size and written is
    // exclusive. With no overlapped pointer or callback the call is synchronous.
    check(unsafe {
        WSAIoctl(
            h.as_raw_socket() as usize,
            code,
            data.as_ptr().cast(),
            std::mem::size_of_val(data) as u32,
            std::ptr::null_mut(),
            0,
            &mut written,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    })
}

pub(crate) fn udp_init(h: Handle<'_>) -> io::Result<()> {
    ioctl(h, 0x9800000c, &[0])?;
    ioctl(h, 0x9800000f, &[0])
}

pub(crate) fn set_keepalive(h: Handle<'_>, ka: Option<TcpKeepalive>) -> io::Result<()> {
    if let Some(k) = ka {
        k.validate()?;
    }
    set(h, SOL, KEEPALIVE, ka.is_some().into())?;
    if let Some(k) = ka {
        if k.idle.is_some() || k.interval.is_some() {
            let millis = |t: Duration| t.as_nanos().div_ceil(1_000_000) as u32;
            ioctl(
                h,
                0x98000004,
                &[
                    1,
                    millis(k.idle.unwrap_or(Duration::from_secs(7200))),
                    millis(k.interval.unwrap_or(Duration::from_secs(1))),
                ],
            )?;
        }
        if let Some(n) = k.retries {
            set(h, 6, 16, n as i32)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::PathBuf;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::net::sys::wsapoll::{POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, POLLWRNORM};

    struct RemoveOnDrop(PathBuf);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temp_sock_path(tag: &str) -> RemoveOnDrop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("akku-{tag}-{}-{}.sock", std::process::id(), nanos));
        let _ = std::fs::remove_file(&path);
        RemoveOnDrop(path)
    }

    /// G3 step 1 stop-condition probe (DESIGN.md §P2.8 / decision Q2):
    /// proves that `WSAPoll` reports readiness on Windows `AF_UNIX` stream
    /// sockets:
    /// 1. `POLLRDNORM` on the listener when a client connects;
    /// 2. `POLLWRNORM` on the client after a non-blocking `connect`;
    /// 3. `POLLRDNORM` on a stream after the peer writes data;
    /// 4. `POLLHUP` / `POLLRDNORM` + `Ok(0)` EOF after the peer closes.
    #[test]
    fn w0_probe_wsapoll_af_unix() {
        // Initialize Winsock safely via std before any raw `ws2_32` calls.
        let _winsock = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("init winsock");

        let guard = temp_sock_path("w0-probe");
        let (addr, namelen) = sockaddr_un_from_path(&guard.0).expect("build SOCKADDR_UN");

        let listener = TcpStream::from(new_unix_stream_socket().expect("create AF_UNIX listener"));
        let oversized = std::mem::size_of::<SockAddrUn>() as i32 + 1;
        assert_eq!(
            bind_and_listen_unix(&listener, &addr, oversized)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            connect_unix_nonblocking(&listener, &addr, oversized)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        bind_and_listen_unix(&listener, &addr, namelen).expect("bind + listen AF_UNIX");
        listener
            .set_nonblocking(true)
            .expect("listener set_nonblocking");

        let listener_sock = listener.as_raw_socket() as usize;

        // Idle listener must not report readable before any client connects.
        let mut idle = [WsaPollFd {
            fd: listener_sock,
            events: POLLRDNORM,
            revents: 0,
        }];
        assert_eq!(
            wsa_poll_fds(&mut idle, 0).expect("idle listener WSAPoll"),
            0,
            "idle AF_UNIX listener reported unexpected revents: {:#x}",
            idle[0].revents
        );

        let mut client = TcpStream::from(new_unix_stream_socket().expect("create AF_UNIX client"));
        client
            .set_nonblocking(true)
            .expect("client set_nonblocking");
        let _connected_now = connect_unix_nonblocking(&client, &addr, namelen)
            .expect("non-blocking AF_UNIX connect");
        let client_sock = client.as_raw_socket() as usize;

        // Probe 1 & 2: wait for POLLRDNORM on the listener and POLLWRNORM on
        // the client (polling both handles either connect-completion order).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut listener_ready = false;
        let mut client_writable = false;
        let mut server: Option<TcpStream> = None;

        while !(listener_ready && client_writable) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for AF_UNIX WSAPoll readiness \
                 (listener_ready={listener_ready}, client_writable={client_writable})"
            );
            let mut pfds = Vec::with_capacity(2);
            if !listener_ready {
                pfds.push(WsaPollFd {
                    fd: listener_sock,
                    events: POLLRDNORM,
                    revents: 0,
                });
            }
            if !client_writable {
                pfds.push(WsaPollFd {
                    fd: client_sock,
                    events: POLLWRNORM,
                    revents: 0,
                });
            }
            let n = wsa_poll_fds(&mut pfds, 200).expect("WSAPoll listener/client");
            if n == 0 {
                continue;
            }
            for pfd in &pfds {
                if pfd.fd == listener_sock && pfd.revents != 0 {
                    assert_eq!(
                        pfd.revents & (POLLERR | POLLNVAL),
                        0,
                        "listener WSAPoll error revents: {:#x}",
                        pfd.revents
                    );
                    assert_ne!(
                        pfd.revents & POLLRDNORM,
                        0,
                        "listener expected POLLRDNORM, got {:#x}",
                        pfd.revents
                    );
                    listener_ready = true;
                    let accepted = accept_unix(&listener).expect("accept AF_UNIX");
                    accepted
                        .set_nonblocking(true)
                        .expect("accepted set_nonblocking");
                    server = Some(accepted);
                } else if pfd.fd == client_sock && pfd.revents != 0 {
                    assert_eq!(
                        pfd.revents & (POLLERR | POLLHUP | POLLNVAL),
                        0,
                        "client WSAPoll error/hangup revents: {:#x}",
                        pfd.revents
                    );
                    assert_ne!(
                        pfd.revents & POLLWRNORM,
                        0,
                        "client expected POLLWRNORM, got {:#x}",
                        pfd.revents
                    );
                    assert!(
                        client.take_error().expect("client take_error").is_none(),
                        "client connect reported SO_ERROR"
                    );
                    client_writable = true;
                }
            }
        }

        let mut server = server.expect("server accepted");
        let server_sock = server.as_raw_socket() as usize;

        // Idle server stream must not report readable yet.
        let mut server_idle = [WsaPollFd {
            fd: server_sock,
            events: POLLRDNORM,
            revents: 0,
        }];
        assert_eq!(
            wsa_poll_fds(&mut server_idle, 0).expect("idle server WSAPoll"),
            0,
            "idle AF_UNIX stream reported unexpected revents: {:#x}",
            server_idle[0].revents
        );

        // Probe 3: stream readable after peer writes.
        client
            .write_all(b"probe-afunix-ping")
            .expect("client write_all");
        let mut server_rd = [WsaPollFd {
            fd: server_sock,
            events: POLLRDNORM,
            revents: 0,
        }];
        let n = wsa_poll_fds(&mut server_rd, 5_000).expect("WSAPoll server readable");
        assert_eq!(n, 1, "expected server readable event");
        assert_eq!(
            server_rd[0].revents & (POLLERR | POLLNVAL),
            0,
            "server read error revents: {:#x}",
            server_rd[0].revents
        );
        assert_ne!(
            server_rd[0].revents & POLLRDNORM,
            0,
            "expected POLLRDNORM on server after client write, got {:#x}",
            server_rd[0].revents
        );
        let mut buf = [0u8; 32];
        let got = server.read(&mut buf).expect("server read");
        assert_eq!(&buf[..got], b"probe-afunix-ping");

        // Reverse direction check as well.
        server
            .write_all(b"probe-afunix-pong")
            .expect("server write_all");
        let mut client_rd = [WsaPollFd {
            fd: client_sock,
            events: POLLRDNORM,
            revents: 0,
        }];
        let n = wsa_poll_fds(&mut client_rd, 5_000).expect("WSAPoll client readable");
        assert_eq!(n, 1, "expected client readable event");
        assert_ne!(
            client_rd[0].revents & POLLRDNORM,
            0,
            "expected POLLRDNORM on client after server write, got {:#x}",
            client_rd[0].revents
        );
        let got = client.read(&mut buf).expect("client read");
        assert_eq!(&buf[..got], b"probe-afunix-pong");

        // Probe 4: hangup / readable-EOF after peer closes.
        drop(client);
        let mut server_eof = [WsaPollFd {
            fd: server_sock,
            events: POLLRDNORM,
            revents: 0,
        }];
        let n = wsa_poll_fds(&mut server_eof, 5_000).expect("WSAPoll server EOF");
        assert_eq!(n, 1, "expected server hangup/EOF event after peer close");
        assert_eq!(
            server_eof[0].revents & POLLNVAL,
            0,
            "server EOF reported POLLNVAL: {:#x}",
            server_eof[0].revents
        );
        assert_ne!(
            server_eof[0].revents & (POLLHUP | POLLRDNORM),
            0,
            "expected POLLHUP or POLLRDNORM after peer close, got {:#x}",
            server_eof[0].revents
        );
        let eof = server.read(&mut buf).expect("server read EOF");
        assert_eq!(eof, 0, "expected clean EOF after peer close");
    }

    // SAFETY: matches `BOOL GetHandleInformation(HANDLE, LPDWORD)` from
    // `kernel32` (`BOOL` is `i32`, `LPDWORD` a `*mut u32`); callers pass an
    // open socket handle and a valid writable `u32`.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetHandleInformation(handle: *mut c_void, flags: *mut u32) -> i32;
    }

    fn inherit_flag(socket: &impl AsRawSocket) -> u32 {
        let mut flags = 0u32;
        // SAFETY: `socket` is open for the duration of the call, and `flags`
        // is a valid writable `u32` on this stack frame.
        let ok = unsafe {
            GetHandleInformation(socket.as_raw_socket() as usize as *mut c_void, &mut flags)
        };
        assert_ne!(
            ok,
            0,
            "GetHandleInformation failed: {}",
            io::Error::last_os_error()
        );
        flags & HANDLE_FLAG_INHERIT
    }

    /// Test 21 (Windows side): every Phase 2 socket handle must be
    /// non-inheritable (`HANDLE_FLAG_INHERIT == 0`).
    #[test]
    fn p2_21_windows_phase2_sockets_are_not_inheritable() {
        use crate::net::{
            AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket, AsyncUnixListener, AsyncUnixStream,
            SocketOpts,
        };
        use crate::task::Runtime;

        let rt = Runtime::new().expect("create runtime");
        rt.block_on(async {
            let tcp_listener = AsyncTcpListener::bind_with("127.0.0.1:0", &SocketOpts::new())
                .await
                .expect("tcp bind_with");
            assert_eq!(inherit_flag(&tcp_listener), 0);

            let tcp_addr = tcp_listener.local_addr().expect("tcp local_addr");
            let tcp_client = AsyncTcpStream::connect_with(tcp_addr, &SocketOpts::new())
                .await
                .expect("tcp connect_with");
            assert_eq!(inherit_flag(&tcp_client), 0);

            let udp = AsyncUdpSocket::bind_with("127.0.0.1:0", &SocketOpts::new())
                .await
                .expect("udp bind_with");
            assert_eq!(inherit_flag(&udp), 0);

            let guard = temp_sock_path("p2-21-win");
            let unix_listener = AsyncUnixListener::bind(&guard.0).expect("unix bind");
            assert_eq!(inherit_flag(&unix_listener), 0);
            let path = guard.0.clone();
            let connect = crate::task::spawn(async move { AsyncUnixStream::connect(&path).await });
            let (unix_accepted, _) = unix_listener.accept().await.expect("unix accept");
            let unix_client = connect.await.unwrap().expect("unix connect");
            assert_eq!(inherit_flag(&unix_accepted), 0);
            assert_eq!(inherit_flag(&unix_client), 0);
        });
    }
}

#[cfg(test)]
mod inheritance_tests {
    //! Windows-only checks of handle inheritance, which the public API cannot
    //! observe without spawning child processes.

    use super::*;
    use std::net::{Ipv4Addr, TcpListener};

    // SAFETY: matches `BOOL GetHandleInformation(HANDLE, LPDWORD)` from
    // `kernel32` (`BOOL` is `i32`, `LPDWORD` a `*mut u32`), as declared by
    // `windows-sys`; the test passes an open handle and a valid out pointer.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetHandleInformation(handle: *mut c_void, flags: *mut u32) -> i32;
    }

    fn inherit_flag(socket: &impl AsRawSocket) -> u32 {
        let mut flags = 0u32;
        // SAFETY: `socket` is open for the duration of the call, and `flags`
        // is a valid, writable `u32` on this stack frame.
        let ok = unsafe {
            GetHandleInformation(socket.as_raw_socket() as usize as *mut c_void, &mut flags)
        };
        assert_ne!(
            ok,
            0,
            "GetHandleInformation failed: {}",
            io::Error::last_os_error()
        );
        flags & HANDLE_FLAG_INHERIT
    }

    /// A std listener: initializes Winsock and gives `connect` a target.
    fn listener() -> TcpListener {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    #[test]
    fn connect_socket_is_not_inheritable() {
        let listener = listener();
        let (stream, _) =
            super::super::connect_nonblocking(listener.local_addr().unwrap(), &Default::default())
                .unwrap();
        assert_eq!(inherit_flag(&stream), 0);
    }

    #[test]
    fn fallback_clears_inheritance_of_a_plain_socket() {
        let _winsock = listener();
        // Without `WSA_FLAG_NO_HANDLE_INHERIT` a socket is inheritable, which
        // is what this check would catch in `connect_nonblocking`.
        let socket = wsa_socket(2, false, WSA_FLAG_OVERLAPPED).unwrap();
        assert_eq!(inherit_flag(&socket), HANDLE_FLAG_INHERIT);
        clear_inherit(&socket).unwrap();
        assert_eq!(inherit_flag(&socket), 0);
    }
}
