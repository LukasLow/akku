use std::borrow::Cow;
use std::fmt;
use std::io;

/// Convenience result alias for [`akku::vfs`](crate::vfs) operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Error returned by virtual filesystem operations.
///
/// Carries a neutral [`ErrorKind`] that protocol servers map to wire status
/// codes, an optional human-readable message, and an optional underlying source
/// error accessible via [`std::error::Error::source`].
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    message: Cow<'static, str>,
    source: Option<Box<dyn std::error::Error + Send + Sync + 'static>>,
}

impl Error {
    /// Builds an error with the given `kind` and `message`.
    ///
    /// `message` may be empty. Passing a `&'static str` avoids heap allocation.
    pub fn new(kind: ErrorKind, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            kind,
            message: message.into(),
            source: None,
        }
    }

    /// Attaches an underlying source error, returned by
    /// [`std::error::Error::source`].
    pub fn with_source(
        mut self,
        source: impl Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
    ) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Returns the error category that protocol servers map to wire status codes.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Returns the human-readable message, which may be empty.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self {
            kind,
            message: Cow::Borrowed(""),
            source: None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            f.write_str(self.kind.as_str())
        } else {
            write!(f, "{}: {}", self.kind.as_str(), self.message)
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|s| s as &(dyn std::error::Error + 'static))
    }
}

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        let kind = match err.kind {
            ErrorKind::NotFound => io::ErrorKind::NotFound,
            ErrorKind::NotPermitted | ErrorKind::PermissionDenied => {
                io::ErrorKind::PermissionDenied
            }
            ErrorKind::AlreadyExists => io::ErrorKind::AlreadyExists,
            ErrorKind::NotADirectory => io::ErrorKind::NotADirectory,
            ErrorKind::IsADirectory => io::ErrorKind::IsADirectory,
            ErrorKind::DirectoryNotEmpty => io::ErrorKind::DirectoryNotEmpty,
            ErrorKind::InvalidInput
            | ErrorKind::InvalidName
            | ErrorKind::NameTooLong
            | ErrorKind::BadCookie => io::ErrorKind::InvalidInput,
            ErrorKind::ReadOnly => io::ErrorKind::ReadOnlyFilesystem,
            ErrorKind::NoSpace => io::ErrorKind::StorageFull,
            ErrorKind::QuotaExceeded => io::ErrorKind::QuotaExceeded,
            ErrorKind::FileTooLarge => io::ErrorKind::FileTooLarge,
            ErrorKind::CrossesDevices => io::ErrorKind::CrossesDevices,
            ErrorKind::TooManyLinks => io::ErrorKind::TooManyLinks,
            ErrorKind::Stale => io::ErrorKind::StaleNetworkFileHandle,
            ErrorKind::Unsupported => io::ErrorKind::Unsupported,
            ErrorKind::TryAgain => io::ErrorKind::ResourceBusy,
            ErrorKind::Io => io::ErrorKind::Other,
        };
        io::Error::new(kind, err)
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        if err.get_ref().is_some_and(|e| e.is::<Error>()) {
            if let Some(inner) = err.into_inner() {
                return match inner.downcast::<Error>() {
                    Ok(vfs_err) => *vfs_err,
                    Err(other) => Error::new(ErrorKind::Io, "").with_source(other),
                };
            }
            return Error::from(ErrorKind::Io);
        }

        let kind = match err.kind() {
            io::ErrorKind::NotFound => ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
            io::ErrorKind::AlreadyExists => ErrorKind::AlreadyExists,
            io::ErrorKind::NotADirectory => ErrorKind::NotADirectory,
            io::ErrorKind::IsADirectory => ErrorKind::IsADirectory,
            io::ErrorKind::DirectoryNotEmpty => ErrorKind::DirectoryNotEmpty,
            io::ErrorKind::InvalidInput => ErrorKind::InvalidInput,
            io::ErrorKind::ReadOnlyFilesystem => ErrorKind::ReadOnly,
            io::ErrorKind::StorageFull => ErrorKind::NoSpace,
            io::ErrorKind::QuotaExceeded => ErrorKind::QuotaExceeded,
            io::ErrorKind::FileTooLarge => ErrorKind::FileTooLarge,
            io::ErrorKind::CrossesDevices => ErrorKind::CrossesDevices,
            io::ErrorKind::TooManyLinks => ErrorKind::TooManyLinks,
            io::ErrorKind::StaleNetworkFileHandle => ErrorKind::Stale,
            io::ErrorKind::Unsupported => ErrorKind::Unsupported,
            io::ErrorKind::ResourceBusy
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted => ErrorKind::TryAgain,
            _ => ErrorKind::Io,
        };

        Error::new(kind, "").with_source(err)
    }
}

/// Neutral error categories for virtual filesystem operations.
///
/// This enum is `#[non_exhaustive]`: protocol servers should map any unknown
/// future variant to their generic I/O error.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The requested entry name does not exist in an existing directory.
    NotFound,
    /// The caller is not permitted to perform an owner-only operation.
    NotPermitted,
    /// Access was denied by permission or policy checks.
    PermissionDenied,
    /// An entry with the given name already exists in the directory.
    AlreadyExists,
    /// A directory operation was attempted on a non-directory node.
    NotADirectory,
    /// A file operation was attempted on a directory node.
    IsADirectory,
    /// A directory could not be removed because it still contains entries.
    DirectoryNotEmpty,
    /// An argument or operation is invalid for the target node or request.
    InvalidInput,
    /// An entry name is empty, `.`, `..`, or contains `/` or NUL.
    InvalidName,
    /// An entry name, path, or symlink target exceeds the configured limit.
    NameTooLong,
    /// A mutation was attempted on a read-only filesystem.
    ReadOnly,
    /// The backend's storage or node budget is exhausted.
    NoSpace,
    /// A user or account quota was exceeded.
    QuotaExceeded,
    /// A file size or write offset exceeds the maximum supported file size.
    FileTooLarge,
    /// An operation attempted to link or rename across filesystems.
    CrossesDevices,
    /// The link count limit for a node was reached.
    TooManyLinks,
    /// The node id is unknown, removed, or from a different `id_epoch`.
    Stale,
    /// A directory listing cookie is invalid for the supplied verifier.
    BadCookie,
    /// The operation is not supported by this backend.
    Unsupported,
    /// The operation is temporarily unavailable and the caller should retry.
    TryAgain,
    /// A generic I/O error.
    Io,
}

impl ErrorKind {
    /// Returns a lower-case static description of this error kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not found",
            Self::NotPermitted => "operation not permitted",
            Self::PermissionDenied => "permission denied",
            Self::AlreadyExists => "already exists",
            Self::NotADirectory => "not a directory",
            Self::IsADirectory => "is a directory",
            Self::DirectoryNotEmpty => "directory not empty",
            Self::InvalidInput => "invalid input",
            Self::InvalidName => "invalid name",
            Self::NameTooLong => "name too long",
            Self::ReadOnly => "read-only filesystem",
            Self::NoSpace => "no space left",
            Self::QuotaExceeded => "quota exceeded",
            Self::FileTooLarge => "file too large",
            Self::CrossesDevices => "cross-device link",
            Self::TooManyLinks => "too many links",
            Self::Stale => "stale node id",
            Self::BadCookie => "bad directory cookie",
            Self::Unsupported => "operation not supported",
            Self::TryAgain => "temporarily unavailable",
            Self::Io => "i/o error",
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
