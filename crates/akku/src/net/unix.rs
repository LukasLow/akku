//! Asynchronous Unix domain sockets (`UnixSocketAddr`, `AsyncUnixListener`,
//! `AsyncUnixStream` with halves, and Unix-only `AsyncUnixDatagram`).

use super::{
    handle,
    opts::invalid,
    reactor::{Direction, Waiters},
    sys::sock,
    MAX_IO_LEN,
};
use std::io;
use std::net::Shutdown;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, AsSocket, BorrowedSocket, RawSocket};
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use super::reactor::Registration;
use crate::io::{AsyncRead, AsyncWrite};

use std::fmt;
use std::future::poll_fn;
use std::io::Read;
#[cfg(windows)]
use std::net::TcpStream as UnixStream;
#[cfg(target_os = "android")]
use std::os::android::net::SocketAddrExt;
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
#[cfg(unix)]
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::ready;
#[cfg(windows)]
type UnixListener = UnixStream;

// Record the absolute path and identity once. Never follow a replacement symlink.
#[derive(Default)]
struct Cleanup {
    file: Option<(std::path::PathBuf, (u64, u64))>,
    enabled: AtomicBool,
}

fn identity(path: &Path) -> io::Result<(u64, u64)> {
    let m = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if !m.file_type().is_socket() {
            return Err(invalid());
        }
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 == 0 || m.file_type().is_symlink() {
            return Err(invalid());
        }
        sock::file_identity(path)
    }
}

impl Cleanup {
    fn resolve_path(addr: &UnixSocketAddr) -> Option<std::path::PathBuf> {
        addr.as_pathname().and_then(|p| std::path::absolute(p).ok())
    }

    fn bound(path: Option<std::path::PathBuf>) -> Self {
        let file = path.and_then(|p| identity(&p).ok().map(|id| (p, id)));
        Self {
            file,
            enabled: AtomicBool::new(true),
        }
    }

    fn set(&self, on: bool) -> io::Result<()> {
        if on && self.file.is_none() {
            return Err(invalid());
        }
        self.enabled.store(on, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if *self.enabled.get_mut() {
            if let Some((path, id)) = &self.file {
                if identity(path).ok() == Some(*id) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

#[cfg(unix)]
fn start_connect(addr: &UnixSocketAddr) -> io::Result<(UnixStream, bool)> {
    use std::os::unix::ffi::OsStrExt;
    let mut raw = [0u8; 110];
    let capacity = if cfg!(target_vendor = "apple") {
        104
    } else {
        108
    };
    let len = if let Some(path) = addr.as_pathname() {
        let bytes = path.as_os_str().as_bytes();
        if bytes.is_empty() || bytes.len() >= capacity || bytes.contains(&0) {
            return Err(invalid());
        }
        raw[2..2 + bytes.len()].copy_from_slice(bytes);
        3 + bytes.len()
    } else {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let name = addr.as_abstract_name().ok_or_else(invalid)?;
            raw[3..3 + name.len()].copy_from_slice(name);
            3 + name.len()
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        return Err(invalid());
    };
    raw[..2].copy_from_slice(&super::sys::family_header(1, len));
    let stream = UnixStream::from(sock::new(1, false)?);
    stream.set_nonblocking(true)?;
    let connected = sock::connect_socket(handle(&stream), &raw[..len])?;
    Ok((stream, connected))
}

#[cfg(windows)]
fn start_connect(addr: &UnixSocketAddr) -> io::Result<(UnixStream, bool)> {
    let (raw, len) = sock::sockaddr_un_from_path(addr.as_pathname().ok_or_else(invalid)?)?;
    let stream = UnixStream::from(sock::new_unix_stream_socket()?);
    stream.set_nonblocking(true)?;
    let connected = sock::connect_unix_nonblocking(&stream, &raw, len)?;
    Ok((stream, connected))
}

/// Address of a Unix domain socket: pathname, abstract (Linux/Android), or
/// unnamed.
///
/// Available on Unix (Linux, Android, macOS, iOS) and Windows 10 1803+.
#[derive(Clone)]
pub struct UnixSocketAddr {
    #[cfg(unix)]
    inner: std::os::unix::net::SocketAddr,
    #[cfg(windows)]
    inner: Option<PathBuf>,
}

impl UnixSocketAddr {
    /// Creates a pathname Unix socket address.
    ///
    /// Returns `ErrorKind::InvalidInput` for an empty path, a path containing
    /// any NUL byte, or a path of `sun_path` length or more (`107` usable bytes
    /// on Linux, Android, and Windows; `103` on macOS and iOS). On Windows the
    /// path must also be valid UTF-8, otherwise `ErrorKind::InvalidInput` is
    /// returned.
    ///
    /// Note that on iOS, app container paths are long and count toward the
    /// `103`-byte limit; prefer a short relative path or temporary directory
    /// subpath there.
    pub fn from_pathname<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let path = path.as_ref();
        let bytes = path.as_os_str().as_encoded_bytes();
        if bytes.is_empty() || bytes.contains(&0) {
            return Err(invalid());
        }
        #[cfg(unix)]
        let inner = std::os::unix::net::SocketAddr::from_pathname(path)?;
        #[cfg(windows)]
        let inner = {
            sock::sockaddr_un_from_path(path)?;
            Some(path.to_owned())
        };
        Ok(Self { inner })
    }

    /// Creates an abstract-namespace Unix socket address (Linux and Android
    /// only).
    ///
    /// Returns `ErrorKind::InvalidInput` if `name` exceeds `107` bytes.
    /// Embedded NUL bytes inside `name` are permitted.
    ///
    /// # Security
    ///
    /// Abstract names have no filesystem entry and are not protected by file
    /// permission bits: any process in the same network namespace may connect.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn from_abstract_name<N: AsRef<[u8]>>(name: N) -> io::Result<Self> {
        Ok(std::os::unix::net::SocketAddr::from_abstract_name(name)?.into())
    }

    /// Returns the filesystem path if this is a pathname address.
    pub fn as_pathname(&self) -> Option<&Path> {
        #[cfg(unix)]
        {
            self.inner.as_pathname()
        }
        #[cfg(windows)]
        {
            self.inner.as_deref()
        }
    }

    /// Returns the abstract namespace name if this is an abstract address
    /// (Linux and Android only).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn as_abstract_name(&self) -> Option<&[u8]> {
        self.inner.as_abstract_name()
    }

    /// Returns `true` if this address is unnamed (for example from `pair()`,
    /// `unbound()`, or an unbound connecting client).
    pub fn is_unnamed(&self) -> bool {
        #[cfg(unix)]
        {
            self.inner.is_unnamed()
        }
        #[cfg(windows)]
        {
            self.inner.is_none()
        }
    }
}

impl fmt::Debug for UnixSocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnixSocketAddr").finish_non_exhaustive()
    }
}

impl PartialEq for UnixSocketAddr {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if self.as_abstract_name() != other.as_abstract_name() {
            return false;
        }
        self.as_pathname().map(Path::as_os_str) == other.as_pathname().map(Path::as_os_str)
    }
}

impl Eq for UnixSocketAddr {}

#[cfg(unix)]
impl From<std::os::unix::net::SocketAddr> for UnixSocketAddr {
    fn from(addr: std::os::unix::net::SocketAddr) -> Self {
        Self { inner: addr }
    }
}

#[cfg(unix)]
impl From<UnixSocketAddr> for std::os::unix::net::SocketAddr {
    fn from(addr: UnixSocketAddr) -> Self {
        addr.inner
    }
}

/// An async Unix domain stream listener on the current [`crate::task::Runtime`].
///
/// Available on Unix (Linux, Android, macOS, iOS) and Windows 10 1803+.
/// `accept` and `poll_accept` take `&self` with a shared waiter set, matching
/// [`super::AsyncTcpListener`].
///
/// # Unlink on drop
///
/// Listeners bound to a filesystem pathname via [`bind`](Self::bind) or
/// [`bind_addr`](Self::bind_addr) unlink their socket file on drop by default
/// (before closing the socket). Cleanup is best-effort: the path is resolved to
/// an absolute path before binding, its file identity is recorded immediately
/// after binding (`(dev, ino)` and socket type on Unix; reparse point and
/// volume serial number plus file index on Windows). Removal requires a match with
/// that identity. Because bind, identity capture, check, and removal are
/// separate filesystem operations, bind socket files inside a private, trusted
/// parent directory (which also governs access control, as socket files inherit
/// the process umask) and avoid changing the process working directory
/// concurrently with relative-path binds. `bind` never removes an existing file.
///
/// # Platform notes
///
/// - **Android:** SELinux may deny `bind` outside the app's private data
///   directory with `ErrorKind::PermissionDenied`; use the app's private
///   directory or an abstract address.
/// - **iOS:** sockets may become defunct when the app is suspended and return
///   errors on resume; recreate the listener on resume.
pub struct AsyncUnixListener {
    // Fields drop in declaration order. Unlink before closing the socket.
    cleanup: Cleanup,
    #[cfg(windows)]
    local: UnixSocketAddr,
    inner: Option<UnixListener>,
    reg: Registration,
}

impl AsyncUnixListener {
    fn io(&self) -> &UnixListener {
        self.inner.as_ref().expect("socket still owned")
    }

    /// Binds a new `AsyncUnixListener` to `path` and starts listening.
    ///
    /// Synchronous: no DNS resolution and no blocking wait. Unlink-on-drop is
    /// enabled by default for pathname sockets. Returns `Err(io::Error)` if
    /// called outside an active [`crate::task::Runtime`].
    pub fn bind<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        Self::bind_addr(&UnixSocketAddr::from_pathname(path)?)
    }

    /// Binds a new `AsyncUnixListener` to `addr` and starts listening.
    ///
    /// Unlink-on-drop is enabled by default for pathname addresses and disabled
    /// for abstract addresses.
    pub fn bind_addr(addr: &UnixSocketAddr) -> io::Result<Self> {
        let reg = Registration::new(crate::task::current_reactor()?, true, Waiters::Shared)?;
        let cleanup_path = Cleanup::resolve_path(addr);
        #[cfg(unix)]
        let listener = UnixListener::bind_addr(&addr.inner)?;
        #[cfg(windows)]
        let listener = {
            let (raw, len) = sock::sockaddr_un_from_path(addr.as_pathname().ok_or_else(invalid)?)?;
            let s = UnixListener::from(sock::new_unix_stream_socket()?);
            sock::bind_and_listen_unix(&s, &raw, len)?;
            s
        };
        let cleanup = Cleanup::bound(cleanup_path);
        #[cfg(unix)]
        sock::listen_socket(handle(&listener), 128)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            cleanup,
            inner: Some(listener),
            reg,
            #[cfg(windows)]
            local: addr.clone(),
        })
    }

    /// Accepts a new incoming Unix stream connection and its peer address.
    /// Cancel-safe.
    pub async fn accept(&self) -> io::Result<(AsyncUnixStream, UnixSocketAddr)> {
        poll_fn(|cx| self.poll_accept(cx)).await
    }

    /// Polls for an incoming Unix stream connection.
    pub fn poll_accept(
        &self,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<(AsyncUnixStream, UnixSocketAddr)>> {
        let accept = || {
            #[cfg(unix)]
            {
                self.io()
                    .accept()
                    .map(|(s, a)| (s, UnixSocketAddr::from(a)))
            }
            #[cfg(windows)]
            {
                sock::accept_unix(self.io()).map(|s| (s, UnixSocketAddr { inner: None }))
            }
        };
        // A previous accept may have been cancelled before the reactor delivered
        // the edge. Probe the queue once before relying on cached readiness.
        ready!(crate::task::poll_budget(cx));
        let (stream, peer) = match self.reg.try_io(Direction::Read, accept) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                ready!(self
                    .reg
                    .poll_io(cx, Direction::Read, handle(self.io()), accept))?
            }
            result => {
                crate::task::consume_budget();
                result?
            }
        };
        let stream = AsyncUnixStream::register(
            stream,
            self.reg.reactor().clone(),
            true,
            #[cfg(windows)]
            self.local.clone(),
            #[cfg(windows)]
            peer.clone(),
        )?;
        Poll::Ready(Ok((stream, peer)))
    }

    /// Wraps an existing [`std::os::unix::net::UnixListener`] and registers it
    /// with the current [`crate::task::Runtime`].
    ///
    /// Adopted sockets cannot enable unlink-on-drop. This modifies
    /// `listener` by switching it to non-blocking mode (and on Darwin setting
    /// `SO_NOSIGPIPE`).
    #[cfg(unix)]
    pub fn from_std(listener: std::os::unix::net::UnixListener) -> io::Result<Self> {
        let reg = Registration::new(crate::task::current_reactor()?, true, Waiters::Shared)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            cleanup: Cleanup::default(),
            inner: Some(listener),
            reg,
        })
    }

    /// Deregisters this listener from the reactor, disarms unlink-on-drop, and
    /// returns the underlying [`std::os::unix::net::UnixListener`].
    #[cfg(unix)]
    pub fn into_std(mut self) -> io::Result<std::os::unix::net::UnixListener> {
        self.cleanup.set(false)?;
        let socket = self.inner.take().expect("socket still owned");
        self.reg.deregister(handle(&socket))?;
        Ok(socket)
    }

    /// Returns the local address of this listener.
    pub fn local_addr(&self) -> io::Result<UnixSocketAddr> {
        #[cfg(unix)]
        {
            self.io().local_addr().map(Into::into)
        }
        #[cfg(windows)]
        {
            Ok(self.local.clone())
        }
    }

    /// Gets the value of the `SO_ERROR` option on this socket.
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        self.io().take_error()
    }

    /// Enables or disables automatic best-effort unlinking of the bound socket
    /// file on drop.
    ///
    /// Enabling requires a file identity recorded by akku at bind time.
    /// Adopted sockets and addresses without a file return `ErrorKind::InvalidInput`.
    /// Because bind, identity capture, check, and removal are separate
    /// filesystem operations, callers relying on cleanup must use a trusted
    /// parent directory.
    pub fn set_unlink_on_drop(&self, unlink: bool) -> io::Result<()> {
        self.cleanup.set(unlink)
    }
}

impl fmt::Debug for AsyncUnixListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncUnixListener").finish_non_exhaustive()
    }
}

impl Drop for AsyncUnixListener {
    fn drop(&mut self) {
        if let Some(socket) = &self.inner {
            let _ = self.reg.deregister(handle(socket));
        }
    }
}

#[cfg(unix)]
impl AsFd for AsyncUnixListener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.io().as_fd()
    }
}

#[cfg(unix)]
impl AsRawFd for AsyncUnixListener {
    fn as_raw_fd(&self) -> RawFd {
        self.io().as_raw_fd()
    }
}

#[cfg(windows)]
impl AsSocket for AsyncUnixListener {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.io().as_socket()
    }
}

#[cfg(windows)]
impl AsRawSocket for AsyncUnixListener {
    fn as_raw_socket(&self) -> RawSocket {
        self.io().as_raw_socket()
    }
}

/// An async Unix domain byte stream on the current [`crate::task::Runtime`].
///
/// Available on Unix (Linux, Android, macOS, iOS) and Windows 10 1803+.
/// Implements [`AsyncRead`] and [`AsyncWrite`], so ergonomic async methods come
/// from [`crate::io::AsyncReadExt`] and [`crate::io::AsyncWriteExt`].
///
/// Writes never raise `SIGPIPE` on Unix (`MSG_NOSIGNAL` on Linux/Android,
/// `SO_NOSIGPIPE` on Darwin).
///
/// # Platform notes
///
/// - **Android:** SELinux may deny `connect` on filesystem paths outside the
///   app's private data directory with `ErrorKind::PermissionDenied`; use the
///   app's private directory or an abstract address.
/// - **iOS:** sockets become defunct when the app is suspended and return
///   errors on subsequent operations; reconnect on resume.
pub struct AsyncUnixStream {
    #[cfg(windows)]
    local: UnixSocketAddr,
    #[cfg(windows)]
    peer: UnixSocketAddr,
    inner: Option<UnixStream>,
    reg: Registration,
}

impl AsyncUnixStream {
    fn register(
        stream: UnixStream,
        reactor: Arc<super::Reactor>,
        connected: bool,
        #[cfg(windows)] local: UnixSocketAddr,
        #[cfg(windows)] peer: UnixSocketAddr,
    ) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        sock::protect(handle(&stream))?;
        Ok(Self {
            inner: Some(stream),
            reg: Registration::new(reactor, connected, Waiters::Single)?,
            #[cfg(windows)]
            local,
            #[cfg(windows)]
            peer,
        })
    }

    fn poll_read_ref(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let len = buf.len().min(MAX_IO_LEN);
        let buf = &mut buf[..len];
        self.reg
            .poll_io(cx, Direction::Read, handle(self.io()), || {
                self.io().read(buf)
            })
    }

    fn write_socket(&self, buf: &[u8]) -> io::Result<usize> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            sock::send_no_signal(handle(self.io()), buf)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            std::io::Write::write(&mut self.io(), buf)
        }
    }

    fn poll_write_ref(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let buf = &buf[..buf.len().min(MAX_IO_LEN)];
        self.reg
            .poll_io(cx, Direction::Write, handle(self.io()), || {
                self.write_socket(buf)
            })
    }

    fn try_read_ref(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(MAX_IO_LEN);
        let buf = &mut buf[..len];
        self.reg.try_io(Direction::Read, || self.io().read(buf))
    }

    fn try_write_ref(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let buf = &buf[..buf.len().min(MAX_IO_LEN)];
        self.reg.try_io(Direction::Write, || self.write_socket(buf))
    }

    fn shutdown_write(&self) -> Poll<io::Result<()>> {
        Poll::Ready(self.io().shutdown(Shutdown::Write))
    }

    fn io(&self) -> &UnixStream {
        self.inner.as_ref().expect("socket still owned")
    }

    /// Connects asynchronously to the Unix stream listener at `path` without
    /// blocking the runtime thread.
    ///
    /// Cancel-safe: dropping the future closes any in-progress socket cleanly.
    ///
    /// # Errors
    ///
    /// Returns `ErrorKind::WouldBlock` on Linux (`EAGAIN`) when the listener's
    /// backlog is full; Darwin reports `ErrorKind::ConnectionRefused` for the
    /// same condition.
    pub async fn connect<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        Self::connect_addr(&super::budget_error(UnixSocketAddr::from_pathname(path)).await?).await
    }

    /// Connects asynchronously to the Unix stream listener at `addr` without
    /// blocking the runtime thread.
    ///
    /// Cancel-safe.
    ///
    /// # Errors
    ///
    /// Returns `ErrorKind::WouldBlock` on Linux (`EAGAIN`) when the listener's
    /// backlog is full; Darwin reports `ErrorKind::ConnectionRefused` for the
    /// same condition.
    pub async fn connect_addr(addr: &UnixSocketAddr) -> io::Result<Self> {
        super::coop_step().await;
        let reactor = crate::task::current_reactor()?;
        let (stream, connected) = start_connect(addr)?;
        let s = Self::register(
            stream,
            reactor,
            connected,
            #[cfg(windows)]
            UnixSocketAddr { inner: None },
            #[cfg(windows)]
            addr.clone(),
        )?;
        if !connected {
            poll_fn(|cx| s.reg.poll_ready(cx, Direction::Write, handle(s.io()))).await?;
            if let Some(e) = s.take_error()? {
                return Err(e);
            }
        }
        Ok(s)
    }

    /// Creates an unnamed connected pair of `AsyncUnixStream`s (Unix only).
    #[cfg(unix)]
    pub fn pair() -> io::Result<(Self, Self)> {
        let (a, b) = UnixStream::pair()?;
        Ok((Self::from_std(a)?, Self::from_std(b)?))
    }

    /// Wraps an existing [`std::os::unix::net::UnixStream`] and registers it
    /// with the current [`crate::task::Runtime`] (Unix only).
    ///
    /// This modifies `stream` by switching it to non-blocking mode and, on
    /// Darwin, setting `SO_NOSIGPIPE`.
    #[cfg(unix)]
    pub fn from_std(stream: std::os::unix::net::UnixStream) -> io::Result<Self> {
        Self::register(stream, crate::task::current_reactor()?, true)
    }

    /// Deregisters this stream from the reactor and returns the underlying
    /// [`std::os::unix::net::UnixStream`] (still non-blocking; Unix only).
    #[cfg(unix)]
    pub fn into_std(mut self) -> io::Result<std::os::unix::net::UnixStream> {
        let socket = self.inner.take().expect("socket still owned");
        self.reg.deregister(handle(&socket))?;
        Ok(socket)
    }

    /// Polls for reading bytes into `buf`.
    pub fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.poll_read_ref(cx, buf)
    }

    /// Polls for writing bytes from `buf`.
    pub fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.poll_write_ref(cx, buf)
    }

    /// Polls for shutting down the write half (`Shutdown::Write`).
    pub fn poll_shutdown(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.shutdown_write()
    }

    /// Attempts a non-blocking read without awaiting readiness.
    pub fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.try_read_ref(buf)
    }

    /// Attempts a non-blocking write without awaiting readiness.
    pub fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        self.try_write_ref(buf)
    }

    /// Shuts down the read, write, or both halves of this stream immediately.
    ///
    /// Named `shutdown_how` so it does not shadow 0-argument
    /// [`crate::io::AsyncWriteExt::shutdown`].
    pub fn shutdown_how(&self, how: Shutdown) -> io::Result<()> {
        self.io().shutdown(how)
    }

    /// Splits this stream into borrowed read and write halves without
    /// allocation.
    pub fn split(&mut self) -> (AsyncUnixReadHalf<'_>, AsyncUnixWriteHalf<'_>) {
        (
            AsyncUnixReadHalf { stream: self },
            AsyncUnixWriteHalf { stream: self },
        )
    }

    /// Splits this stream into owned read and write halves movable into
    /// separate tasks.
    pub fn into_split(self) -> (AsyncUnixOwnedReadHalf, AsyncUnixOwnedWriteHalf) {
        let stream = Arc::new(self);
        (
            AsyncUnixOwnedReadHalf {
                stream: stream.clone(),
            },
            AsyncUnixOwnedWriteHalf { stream },
        )
    }

    /// Returns the local address of this stream.
    pub fn local_addr(&self) -> io::Result<UnixSocketAddr> {
        #[cfg(unix)]
        {
            self.io().local_addr().map(Into::into)
        }
        #[cfg(windows)]
        {
            Ok(self.local.clone())
        }
    }

    /// Returns the remote peer address of this stream.
    pub fn peer_addr(&self) -> io::Result<UnixSocketAddr> {
        #[cfg(unix)]
        {
            self.io().peer_addr().map(Into::into)
        }
        #[cfg(windows)]
        {
            Ok(self.peer.clone())
        }
    }

    /// Gets the value of the `SO_ERROR` option on this socket.
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        self.io().take_error()
    }
}

impl AsyncRead for AsyncUnixStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        AsyncUnixStream::poll_read(&mut self, cx, buf)
    }
}

impl AsyncWrite for AsyncUnixStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncUnixStream::poll_write(&mut self, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncUnixStream::poll_shutdown(&mut self, cx)
    }
}

impl fmt::Debug for AsyncUnixStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncUnixStream").finish_non_exhaustive()
    }
}

impl Drop for AsyncUnixStream {
    fn drop(&mut self) {
        if let Some(socket) = &self.inner {
            let _ = self.reg.deregister(handle(socket));
        }
    }
}

#[cfg(unix)]
impl AsFd for AsyncUnixStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.io().as_fd()
    }
}

#[cfg(unix)]
impl AsRawFd for AsyncUnixStream {
    fn as_raw_fd(&self) -> RawFd {
        self.io().as_raw_fd()
    }
}

#[cfg(windows)]
impl AsSocket for AsyncUnixStream {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.io().as_socket()
    }
}

#[cfg(windows)]
impl AsRawSocket for AsyncUnixStream {
    fn as_raw_socket(&self) -> RawSocket {
        self.io().as_raw_socket()
    }
}

/// Borrowed read half of an [`AsyncUnixStream`] (zero allocation).
pub struct AsyncUnixReadHalf<'a> {
    stream: &'a AsyncUnixStream,
}

impl AsyncUnixReadHalf<'_> {
    /// Polls for reading bytes into `buf`.
    pub fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.stream.poll_read_ref(cx, buf)
    }

    /// Attempts a non-blocking read without awaiting readiness.
    pub fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.try_read_ref(buf)
    }

    /// Returns the local address of the underlying stream.
    pub fn local_addr(&self) -> io::Result<UnixSocketAddr> {
        self.stream.local_addr()
    }

    /// Returns the remote peer address of the underlying stream.
    pub fn peer_addr(&self) -> io::Result<UnixSocketAddr> {
        self.stream.peer_addr()
    }
}

impl AsyncRead for AsyncUnixReadHalf<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        AsyncUnixReadHalf::poll_read(&mut self, cx, buf)
    }
}

impl fmt::Debug for AsyncUnixReadHalf<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncUnixReadHalf").finish_non_exhaustive()
    }
}

/// Borrowed write half of an [`AsyncUnixStream`] (zero allocation).
pub struct AsyncUnixWriteHalf<'a> {
    stream: &'a AsyncUnixStream,
}

impl AsyncUnixWriteHalf<'_> {
    /// Polls for writing bytes from `buf`.
    pub fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.stream.poll_write_ref(cx, buf)
    }

    /// Polls for shutting down the write half (`Shutdown::Write`).
    pub fn poll_shutdown(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream.shutdown_write()
    }

    /// Attempts a non-blocking write without awaiting readiness.
    pub fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        self.stream.try_write_ref(buf)
    }

    /// Returns the local address of the underlying stream.
    pub fn local_addr(&self) -> io::Result<UnixSocketAddr> {
        self.stream.local_addr()
    }

    /// Returns the remote peer address of the underlying stream.
    pub fn peer_addr(&self) -> io::Result<UnixSocketAddr> {
        self.stream.peer_addr()
    }
}

impl AsyncWrite for AsyncUnixWriteHalf<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncUnixWriteHalf::poll_write(&mut self, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncUnixWriteHalf::poll_shutdown(&mut self, cx)
    }
}

impl fmt::Debug for AsyncUnixWriteHalf<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncUnixWriteHalf").finish_non_exhaustive()
    }
}

/// Owned read half of an [`AsyncUnixStream`], movable into a separate spawned
/// task.
pub struct AsyncUnixOwnedReadHalf {
    stream: Arc<AsyncUnixStream>,
}

impl AsyncUnixOwnedReadHalf {
    /// Polls for reading bytes into `buf`.
    pub fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.stream.poll_read_ref(cx, buf)
    }

    /// Attempts a non-blocking read without awaiting readiness.
    pub fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.try_read_ref(buf)
    }

    /// Returns the local address of the underlying stream.
    pub fn local_addr(&self) -> io::Result<UnixSocketAddr> {
        self.stream.local_addr()
    }

    /// Returns the remote peer address of the underlying stream.
    pub fn peer_addr(&self) -> io::Result<UnixSocketAddr> {
        self.stream.peer_addr()
    }
}

impl AsyncRead for AsyncUnixOwnedReadHalf {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        AsyncUnixOwnedReadHalf::poll_read(&mut self, cx, buf)
    }
}

impl fmt::Debug for AsyncUnixOwnedReadHalf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncUnixOwnedReadHalf")
            .finish_non_exhaustive()
    }
}

/// Owned write half of an [`AsyncUnixStream`], movable into a separate spawned
/// task.
///
/// Dropping an `AsyncUnixOwnedWriteHalf` calls `shutdown(Shutdown::Write)`
/// (ignoring errors) so the peer observes EOF promptly.
pub struct AsyncUnixOwnedWriteHalf {
    stream: Arc<AsyncUnixStream>,
}

impl AsyncUnixOwnedWriteHalf {
    /// Polls for writing bytes from `buf`.
    pub fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.stream.poll_write_ref(cx, buf)
    }

    /// Polls for shutting down the write half (`Shutdown::Write`).
    pub fn poll_shutdown(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream.shutdown_write()
    }

    /// Attempts a non-blocking write without awaiting readiness.
    pub fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        self.stream.try_write_ref(buf)
    }

    /// Returns the local address of the underlying stream.
    pub fn local_addr(&self) -> io::Result<UnixSocketAddr> {
        self.stream.local_addr()
    }

    /// Returns the remote peer address of the underlying stream.
    pub fn peer_addr(&self) -> io::Result<UnixSocketAddr> {
        self.stream.peer_addr()
    }
}

impl AsyncWrite for AsyncUnixOwnedWriteHalf {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncUnixOwnedWriteHalf::poll_write(&mut self, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncUnixOwnedWriteHalf::poll_shutdown(&mut self, cx)
    }
}

impl fmt::Debug for AsyncUnixOwnedWriteHalf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncUnixOwnedWriteHalf")
            .finish_non_exhaustive()
    }
}

impl Drop for AsyncUnixOwnedWriteHalf {
    fn drop(&mut self) {
        let _ = self.stream.shutdown_how(Shutdown::Write);
    }
}

/// An async Unix domain datagram socket on the current [`crate::task::Runtime`]
/// (Unix only).
///
/// All I/O methods take `&self` with shared waiter sets. Pathname sockets
/// created by [`bind`](Self::bind) or [`bind_addr`](Self::bind_addr) unlink
/// their file on drop by default (before closing, best-effort `(dev, ino)`
/// identity check; bind inside a trusted parent directory because bind,
/// identity capture, check, and removal are separate filesystem operations).
///
/// # Backpressure
///
/// When the receiver's kernel queue is full, Darwin returns `ENOBUFS`
/// immediately (passed through as an `Err`), whereas Linux returns `EAGAIN`
/// (`WouldBlock`). An unconnected sender cannot rely on a writable edge
/// when the destination drains. Retry `send_to` later in that case.
#[cfg(unix)]
pub struct AsyncUnixDatagram {
    // Fields drop in declaration order. Unlink before closing the socket.
    cleanup: Cleanup,
    inner: Option<std::os::unix::net::UnixDatagram>,
    reg: Registration,
}

#[cfg(unix)]
impl AsyncUnixDatagram {
    fn io(&self) -> &UnixDatagram {
        self.inner.as_ref().expect("socket still owned")
    }

    /// Creates a new `AsyncUnixDatagram` bound to `path`.
    ///
    /// Unlink-on-drop is enabled by default. Returns `Err(io::Error)` if called
    /// outside an active [`crate::task::Runtime`].
    pub fn bind<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        Self::bind_addr(&UnixSocketAddr::from_pathname(path)?)
    }

    /// Creates a new `AsyncUnixDatagram` bound to `addr`.
    ///
    /// Unlink-on-drop is enabled by default for pathname addresses.
    pub fn bind_addr(addr: &UnixSocketAddr) -> io::Result<Self> {
        let reg = Registration::new(crate::task::current_reactor()?, true, Waiters::Shared)?;
        let cleanup_path = Cleanup::resolve_path(addr);
        let socket = UnixDatagram::bind_addr(&addr.inner)?;
        let cleanup = Cleanup::bound(cleanup_path);
        socket.set_nonblocking(true)?;
        sock::protect(handle(&socket))?;
        Ok(Self {
            cleanup,
            reg,
            inner: Some(socket),
        })
    }

    /// Creates an unbound `AsyncUnixDatagram`.
    pub fn unbound() -> io::Result<Self> {
        Self::from_std(UnixDatagram::unbound()?)
    }

    /// Creates an unnamed connected pair of `AsyncUnixDatagram` sockets.
    pub fn pair() -> io::Result<(Self, Self)> {
        let (a, b) = UnixDatagram::pair()?;
        Ok((Self::from_std(a)?, Self::from_std(b)?))
    }

    /// Connects this datagram socket to `path` as its default peer.
    ///
    /// Synchronous: a Unix datagram connect never blocks and needs no DNS.
    pub fn connect<P: AsRef<Path>>(&self, path: P) -> io::Result<()> {
        self.connect_addr(&UnixSocketAddr::from_pathname(path)?)
    }

    /// Connects this datagram socket to `addr` as its default peer.
    pub fn connect_addr(&self, addr: &UnixSocketAddr) -> io::Result<()> {
        self.io().connect_addr(&addr.inner)
    }

    /// Wraps an existing [`std::os::unix::net::UnixDatagram`] and registers it
    /// with the current [`crate::task::Runtime`].
    ///
    /// Adopted sockets cannot enable unlink-on-drop. This modifies
    /// `socket` by switching it to non-blocking mode and, on Darwin, setting
    /// `SO_NOSIGPIPE`.
    pub fn from_std(socket: std::os::unix::net::UnixDatagram) -> io::Result<Self> {
        let reg = Registration::new(crate::task::current_reactor()?, true, Waiters::Shared)?;
        socket.set_nonblocking(true)?;
        sock::protect(handle(&socket))?;
        Ok(Self {
            cleanup: Cleanup::default(),
            inner: Some(socket),
            reg,
        })
    }

    /// Deregisters this socket from the reactor, disarms unlink-on-drop, and
    /// returns the underlying [`std::os::unix::net::UnixDatagram`].
    pub fn into_std(mut self) -> io::Result<std::os::unix::net::UnixDatagram> {
        self.cleanup.set(false)?;
        let socket = self.inner.take().expect("socket still owned");
        self.reg.deregister(handle(&socket))?;
        Ok(socket)
    }

    /// Sends a single datagram to the connected peer. Cancel-safe.
    pub async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_send(cx, buf)).await
    }

    /// Receives a single datagram from the connected peer. Cancel-safe.
    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_recv(cx, buf)).await
    }

    /// Sends a single datagram to `path`. Cancel-safe.
    pub async fn send_to<P: AsRef<Path>>(&self, buf: &[u8], path: P) -> io::Result<usize> {
        self.send_to_addr(
            buf,
            &super::budget_error(UnixSocketAddr::from_pathname(path)).await?,
        )
        .await
    }

    /// Sends a single datagram to `addr`. Cancel-safe.
    pub async fn send_to_addr(&self, buf: &[u8], addr: &UnixSocketAddr) -> io::Result<usize> {
        poll_fn(|cx| self.poll_send_to_addr(cx, buf, addr)).await
    }

    /// Receives a single datagram and returns the byte count and sender
    /// address. Cancel-safe.
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, UnixSocketAddr)> {
        poll_fn(|cx| self.poll_recv_from(cx, buf)).await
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

    /// Polls for sending a datagram to `addr`.
    pub fn poll_send_to_addr(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        addr: &UnixSocketAddr,
    ) -> Poll<io::Result<usize>> {
        std::task::ready!(crate::task::poll_budget(cx));
        crate::task::consume_budget();
        Poll::Ready(self.try_send_to_addr(buf, addr))
    }

    /// Polls for receiving a datagram and its sender address.
    pub fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, UnixSocketAddr)>> {
        self.reg
            .poll_io(cx, Direction::Read, handle(self.io()), || {
                self.io().recv_from(buf).map(|(n, a)| (n, a.into()))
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

    /// Attempts a non-blocking send to `addr` without awaiting.
    pub fn try_send_to_addr(&self, buf: &[u8], addr: &UnixSocketAddr) -> io::Result<usize> {
        self.reg.try_io(Direction::Write, || {
            self.io().send_to_addr(buf, &addr.inner)
        })
    }

    /// Attempts a non-blocking receive with sender address without awaiting.
    pub fn try_recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, UnixSocketAddr)> {
        self.reg.try_io(Direction::Read, || {
            self.io().recv_from(buf).map(|(n, a)| (n, a.into()))
        })
    }

    /// Returns the local address of this datagram socket.
    pub fn local_addr(&self) -> io::Result<UnixSocketAddr> {
        self.io().local_addr().map(Into::into)
    }

    /// Returns the remote peer address of this datagram socket.
    pub fn peer_addr(&self) -> io::Result<UnixSocketAddr> {
        self.io().peer_addr().map(Into::into)
    }

    /// Gets the value of the `SO_ERROR` option on this socket.
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        self.io().take_error()
    }

    /// Shuts down the read, write, or both halves of this socket immediately.
    pub fn shutdown_how(&self, how: Shutdown) -> io::Result<()> {
        self.io().shutdown(how)
    }

    /// Enables or disables automatic best-effort unlinking of the bound socket
    /// file on drop.
    ///
    /// Enabling requires a file identity recorded by akku at bind time.
    /// Adopted sockets and addresses without a file return `ErrorKind::InvalidInput`.
    /// Because bind, identity capture, check, and removal are separate
    /// filesystem operations, callers relying on cleanup must use a trusted
    /// parent directory.
    pub fn set_unlink_on_drop(&self, unlink: bool) -> io::Result<()> {
        self.cleanup.set(unlink)
    }
}

#[cfg(unix)]
impl fmt::Debug for AsyncUnixDatagram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncUnixDatagram").finish_non_exhaustive()
    }
}

#[cfg(unix)]
impl Drop for AsyncUnixDatagram {
    fn drop(&mut self) {
        if let Some(socket) = &self.inner {
            let _ = self.reg.deregister(handle(socket));
        }
    }
}

#[cfg(unix)]
impl AsFd for AsyncUnixDatagram {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.io().as_fd()
    }
}

#[cfg(unix)]
impl AsRawFd for AsyncUnixDatagram {
    fn as_raw_fd(&self) -> RawFd {
        self.io().as_raw_fd()
    }
}
