use std::fmt::{self, Write as _};
use std::num::NonZeroU64;
use std::ops::{BitAnd, BitOr, BitOrAssign};
use std::time::{Duration, SystemTime};

use super::error::{Error, ErrorKind, Result};

/// Resource and DoS bounds enforced by `vfs` helpers, backends, and servers.
///
/// All bounds are inclusive: a value equal to the limit is accepted.
///
/// - Size bounds ([`max_read_len`](Self::max_read_len),
///   [`max_dir_entries`](Self::max_dir_entries)) clamp excess requests (and `0`
///   behaves as `1`).
/// - Identity and list bounds ([`max_name_len`](Self::max_name_len),
///   [`max_path_len`](Self::max_path_len),
///   [`max_path_depth`](Self::max_path_depth),
///   [`max_symlink_len`](Self::max_symlink_len),
///   [`max_groups`](Self::max_groups)) reject excess inputs with an error.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum bytes returned by a single `read` call. Default: `1_048_576` (1 MiB).
    pub max_read_len: usize,
    /// Maximum entries returned by a single `read_dir` page. Default: `4_096`.
    pub max_dir_entries: usize,
    /// Maximum length in bytes of a single directory entry name. Default: `255`.
    pub max_name_len: usize,
    /// Maximum length in bytes of a path passed to [`resolve`](super::resolve). Default: `4_096`.
    pub max_path_len: usize,
    /// Maximum number of non-empty components walked by [`resolve`](super::resolve). Default: `256`.
    pub max_path_depth: usize,
    /// Maximum length in bytes of a symlink target. Default: `4_096`.
    pub max_symlink_len: usize,
    /// Maximum supplementary group ids carried by a [`Caller`]. Default: `16`.
    pub max_groups: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self::new()
    }
}

impl Limits {
    /// Returns the default limits.
    pub const fn new() -> Self {
        Self {
            max_read_len: 1_048_576,
            max_dir_entries: 4_096,
            max_name_len: 255,
            max_path_len: 4_096,
            max_path_depth: 256,
            max_symlink_len: 4_096,
            max_groups: 16,
        }
    }

    /// Sets [`max_read_len`](Self::max_read_len).
    pub const fn with_max_read_len(mut self, max: usize) -> Self {
        self.max_read_len = max;
        self
    }

    /// Sets [`max_dir_entries`](Self::max_dir_entries).
    pub const fn with_max_dir_entries(mut self, max: usize) -> Self {
        self.max_dir_entries = max;
        self
    }

    /// Sets [`max_name_len`](Self::max_name_len).
    pub const fn with_max_name_len(mut self, max: usize) -> Self {
        self.max_name_len = max;
        self
    }

    /// Sets [`max_path_len`](Self::max_path_len).
    pub const fn with_max_path_len(mut self, max: usize) -> Self {
        self.max_path_len = max;
        self
    }

    /// Sets [`max_path_depth`](Self::max_path_depth).
    pub const fn with_max_path_depth(mut self, max: usize) -> Self {
        self.max_path_depth = max;
        self
    }

    /// Sets [`max_symlink_len`](Self::max_symlink_len).
    pub const fn with_max_symlink_len(mut self, max: usize) -> Self {
        self.max_symlink_len = max;
        self
    }

    /// Sets [`max_groups`](Self::max_groups).
    pub const fn with_max_groups(mut self, max: usize) -> Self {
        self.max_groups = max;
        self
    }
}

/// Opaque, non-zero node identifier.
///
/// Within a single [`FsInfo::id_epoch`], a `NodeId` identifies one node for its
/// lifetime, and `(id, Attr::generation)` never names a different object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(NonZeroU64);

impl NodeId {
    /// Creates a `NodeId` from a raw `u64`, returning `None` for `0`.
    pub const fn new(id: u64) -> Option<Self> {
        match NonZeroU64::new(id) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Wraps a [`NonZeroU64`] as a `NodeId`.
    pub const fn from_nonzero(id: NonZeroU64) -> Self {
        Self(id)
    }

    /// Returns the underlying non-zero `u64`.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl From<NonZeroU64> for NodeId {
    fn from(id: NonZeroU64) -> Self {
        Self(id)
    }
}

impl From<NodeId> for u64 {
    fn from(id: NodeId) -> Self {
        id.0.get()
    }
}

/// Kind of a virtual filesystem node.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKind {
    /// A regular byte file.
    File,
    /// A directory containing named child entries.
    Dir,
    /// A symbolic link storing opaque target bytes.
    Symlink,
}

/// Protocol-neutral node attributes.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    /// Unique non-zero node id within the backend's `id_epoch`.
    pub id: NodeId,
    /// Generation counter; `(id, generation)` never names a different object.
    pub generation: u64,
    /// Node type.
    pub kind: NodeKind,
    /// POSIX permission bits including setuid/setgid/sticky (`0o0000..=0o7777`).
    /// Consumers ignore bits above `0o7777`.
    pub perm: u32,
    /// Hard link count.
    pub nlink: u32,
    /// Owner user id.
    pub uid: u32,
    /// Owner group id.
    pub gid: u32,
    /// Size in bytes (file length, symlink target length, or backend-defined for directories).
    pub size: u64,
    /// Storage bytes used by this node.
    pub used: u64,
    /// Last access timestamp.
    pub atime: SystemTime,
    /// Last data modification timestamp.
    pub mtime: SystemTime,
    /// Last metadata or data change timestamp.
    pub ctime: SystemTime,
    /// Strictly increasing per-node change counter.
    pub change: u64,
}

impl Attr {
    /// Constructs attributes with documented defaults for `kind`.
    ///
    /// Defaults: `generation = 0`; `perm = 0o644` (`File`), `0o755` (`Dir`),
    /// `0o777` (`Symlink`); `nlink = 1` (`File`, `Symlink`), `2` (`Dir`);
    /// `uid = gid = 0`; `size = used = 0`; `atime = mtime = ctime = UNIX_EPOCH`;
    /// `change = 0`.
    pub fn new(id: NodeId, kind: NodeKind) -> Self {
        let (perm, nlink) = match kind {
            NodeKind::File => (0o644, 1),
            NodeKind::Dir => (0o755, 2),
            NodeKind::Symlink => (0o777, 1),
        };
        Self {
            id,
            generation: 0,
            kind,
            perm,
            nlink,
            uid: 0,
            gid: 0,
            size: 0,
            used: 0,
            atime: SystemTime::UNIX_EPOCH,
            mtime: SystemTime::UNIX_EPOCH,
            ctime: SystemTime::UNIX_EPOCH,
            change: 0,
        }
    }
}

/// Static per-filesystem capabilities and parameters.
///
/// Constant for the lifetime of a backend instance.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsInfo {
    /// Filesystem identifier.
    pub fsid: u64,
    /// Epoch identifying the validity domain of node ids and generations.
    pub id_epoch: u64,
    /// Whether the filesystem rejects mutations.
    pub read_only: bool,
    /// Preferred and maximum read size served by the backend.
    pub max_read: u32,
    /// Maximum entry name length in bytes accepted by the backend.
    pub max_name_len: u32,
    /// Maximum supported file size in bytes.
    pub max_file_size: u64,
    /// Timestamp granularity reported by the backend.
    pub time_granularity: Duration,
    /// Whether entry name lookups are case-insensitive.
    pub case_insensitive: bool,
    /// Whether entry names preserve original casing.
    pub case_preserving: bool,
    /// Whether the backend supports symbolic links.
    pub symlinks: bool,
    /// Whether the backend supports hard links.
    pub hard_links: bool,
}

impl FsInfo {
    /// Creates static filesystem information with default read-only parameters.
    ///
    /// Defaults: `read_only = true`, `max_read = 1_048_576` (1 MiB),
    /// `max_name_len = 255`, `max_file_size = i64::MAX as u64`,
    /// `time_granularity = Duration::from_nanos(1)`, `case_insensitive = false`,
    /// `case_preserving = true`, `symlinks = true`, `hard_links = false`.
    pub const fn new(fsid: u64, id_epoch: u64) -> Self {
        Self {
            fsid,
            id_epoch,
            read_only: true,
            max_read: 1_048_576,
            max_name_len: 255,
            max_file_size: i64::MAX as u64,
            time_granularity: Duration::from_nanos(1),
            case_insensitive: false,
            case_preserving: true,
            symlinks: true,
            hard_links: false,
        }
    }
}

/// Space and file-count statistics for a filesystem.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FsStat {
    /// Total storage capacity in bytes.
    pub total_bytes: u64,
    /// Free storage space in bytes.
    pub free_bytes: u64,
    /// Storage space in bytes available to unprivileged callers.
    pub avail_bytes: u64,
    /// Total file/node slots.
    pub total_files: u64,
    /// Free file/node slots.
    pub free_files: u64,
    /// File/node slots available to unprivileged callers.
    pub avail_files: u64,
}

impl FsStat {
    /// Returns all-zero statistics indicating that space information is unavailable.
    pub const fn unknown() -> Self {
        Self {
            total_bytes: 0,
            free_bytes: 0,
            avail_bytes: 0,
            total_files: 0,
            free_files: 0,
            avail_files: 0,
        }
    }
}

/// A validated borrowed directory-entry name.
///
/// Guaranteed to be `1..=limits.max_name_len` bytes, not `.` or `..`, and free
/// of `/` and NUL (`0x00`). Other arbitrary bytes (including non-UTF-8 bytes,
/// backslashes, spaces, and control characters) are permitted.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Name<'a>(&'a [u8]);

impl<'a> Name<'a> {
    /// Validates `bytes` as a single directory entry name under `limits`.
    ///
    /// Checks are performed in this order:
    /// 1. Empty slice -> [`ErrorKind::InvalidName`](super::ErrorKind::InvalidName)
    /// 2. `bytes.len() > limits.max_name_len` -> [`ErrorKind::NameTooLong`](super::ErrorKind::NameTooLong)
    /// 3. `b"."` or `b".."` -> [`ErrorKind::InvalidName`](super::ErrorKind::InvalidName)
    /// 4. Contains `b'/'` or `0` -> [`ErrorKind::InvalidName`](super::ErrorKind::InvalidName)
    pub fn new(bytes: &'a [u8], limits: &Limits) -> Result<Self> {
        if bytes.is_empty() {
            return Err(Error::new(ErrorKind::InvalidName, "empty name"));
        }
        if bytes.len() > limits.max_name_len {
            return Err(Error::new(
                ErrorKind::NameTooLong,
                "name exceeds max_name_len",
            ));
        }
        if bytes == b"." || bytes == b".." {
            return Err(Error::new(
                ErrorKind::InvalidName,
                "name must not be '.' or '..'",
            ));
        }
        if bytes.iter().any(|&b| b == b'/' || b == 0) {
            return Err(Error::new(
                ErrorKind::InvalidName,
                "name must not contain '/' or NUL",
            ));
        }
        Ok(Self(bytes))
    }

    /// Returns the raw validated byte slice.
    pub const fn as_bytes(self) -> &'a [u8] {
        self.0
    }

    /// Returns the name as `&str` if it is valid UTF-8, or `None` otherwise.
    pub fn to_str(self) -> Option<&'a str> {
        std::str::from_utf8(self.0).ok()
    }
}

impl fmt::Debug for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Name(\"")?;
        for &b in self.0 {
            for escaped in std::ascii::escape_default(b) {
                f.write_char(escaped as char)?;
            }
        }
        f.write_str("\")")
    }
}

impl AsRef<[u8]> for Name<'_> {
    fn as_ref(&self) -> &[u8] {
        self.0
    }
}

/// Per-call caller identity carrying Unix-style `uid`, `gid`, and supplementary
/// groups.
///
/// Intentionally does not implement `Default` so callers never default silently
/// to root (`uid = 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
}

impl Caller {
    /// Creates a caller with the given `uid` and `gid` and no supplementary groups.
    pub const fn new(uid: u32, gid: u32) -> Self {
        Self {
            uid,
            gid,
            groups: Vec::new(),
        }
    }

    /// Replaces this caller's supplementary groups, enforcing `limits.max_groups`.
    ///
    /// Returns [`ErrorKind::InvalidInput`](super::ErrorKind::InvalidInput) if
    /// `groups.len() > limits.max_groups`.
    pub fn with_groups(mut self, groups: &[u32], limits: &Limits) -> Result<Self> {
        if groups.len() > limits.max_groups {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "supplementary groups exceed max_groups",
            ));
        }
        self.groups = groups.to_vec();
        Ok(self)
    }

    /// Returns the caller's user id.
    pub const fn uid(&self) -> u32 {
        self.uid
    }

    /// Returns the caller's primary group id.
    pub const fn gid(&self) -> u32 {
        self.gid
    }

    /// Returns the caller's supplementary group ids.
    pub fn groups(&self) -> &[u32] {
        &self.groups
    }
}

/// Bit mask of access rights checked by [`Filesystem::access`](super::Filesystem::access).
///
/// Bit values match RFC 1813 `ACCESS3_*`:
/// `READ = 0x01`, `LOOKUP = 0x02`, `MODIFY = 0x04`, `EXTEND = 0x08`,
/// `DELETE = 0x10`, `EXECUTE = 0x20`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Access(u32);

impl Access {
    const ALL_BITS: u32 = 0x3f;
    const WRITE_BITS: u32 = Self::MODIFY.0 | Self::EXTEND.0 | Self::DELETE.0;

    /// Read file data or list a directory (`0x01`).
    pub const READ: Self = Self(0x01);
    /// Look up names in a directory (`0x02`).
    pub const LOOKUP: Self = Self(0x02);
    /// Modify file data or existing directory entries (`0x04`).
    pub const MODIFY: Self = Self(0x04);
    /// Extend a file or add directory entries (`0x08`).
    pub const EXTEND: Self = Self(0x08);
    /// Delete entries from a directory (`0x10`).
    pub const DELETE: Self = Self(0x10);
    /// Execute a regular file (`0x20`).
    pub const EXECUTE: Self = Self(0x20);

    /// Returns an empty access mask with no bits set.
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Returns a mask with all defined access bits set (`0x3f`).
    pub const fn all() -> Self {
        Self(Self::ALL_BITS)
    }

    /// Returns the raw underlying bit mask.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Constructs an `Access` mask from raw bits, dropping any unknown bits.
    pub const fn from_bits_truncate(bits: u32) -> Self {
        Self(bits & Self::ALL_BITS)
    }

    /// Returns `true` if all bits in `other` are present in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if no bits are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the bitwise union of `self` and `other`.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the bitwise intersection of `self` and `other`.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Evaluates POSIX mode bits on `attr` for `caller`.
    ///
    /// When `read_only` is `true`, [`MODIFY`](Self::MODIFY),
    /// [`EXTEND`](Self::EXTEND), and [`DELETE`](Self::DELETE) are cleared.
    pub fn from_mode(caller: &Caller, attr: &Attr, read_only: bool) -> Self {
        let perm = attr.perm & 0o7777;
        let is_dir = attr.kind == NodeKind::Dir;

        let (r, w, x) = if caller.uid() == 0 {
            (true, true, is_dir || (perm & 0o111) != 0)
        } else {
            let bits = if caller.uid() == attr.uid {
                (perm >> 6) & 7
            } else if caller.gid() == attr.gid || caller.groups().contains(&attr.gid) {
                (perm >> 3) & 7
            } else {
                perm & 7
            };
            ((bits & 4) != 0, (bits & 2) != 0, (bits & 1) != 0)
        };

        let mut granted = Self::empty();
        if r {
            granted |= Self::READ;
        }
        if w {
            granted |= Self::MODIFY | Self::EXTEND;
            if is_dir {
                granted |= Self::DELETE;
            }
        }
        if x {
            granted |= if is_dir { Self::LOOKUP } else { Self::EXECUTE };
        }
        if read_only {
            granted = Self(granted.0 & !Self::WRITE_BITS);
        }
        granted
    }
}

impl BitOr for Access {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl BitAnd for Access {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        self.intersection(rhs)
    }
}

impl BitOrAssign for Access {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Opaque directory listing position.
///
/// `0` is [`START`](Self::START); `1` ([`DOT`](Self::DOT)) and `2`
/// ([`DOT_DOT`](Self::DOT_DOT)) are reserved for server-synthesized `.` and
/// `..` entries. Backends emit only cookies `>=` [`FIRST`](Self::FIRST) (`3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Cookie(u64);

impl Cookie {
    /// Start of a directory listing (`0`).
    pub const START: Self = Self(0);
    /// Reserved cookie for server-synthesized `.` (`1`).
    pub const DOT: Self = Self(1);
    /// Reserved cookie for server-synthesized `..` (`2`).
    pub const DOT_DOT: Self = Self(2);
    /// Smallest cookie a backend may emit (`3`).
    pub const FIRST: Self = Self(3);

    /// Wraps a raw `u64` as a `Cookie`.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw `u64` cookie value.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns `true` for `0`, `1`, and `2`, which all mean "from the first entry".
    pub const fn is_start(self) -> bool {
        self.0 <= 2
    }
}

/// Cursor indicating where to resume a directory listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DirCursor {
    /// Position after which entries should be returned.
    pub cookie: Cookie,
    /// Directory verifier returned by an earlier [`DirPage`], or `0` at start.
    pub verifier: u64,
}

impl DirCursor {
    /// Cursor at the beginning of a directory (`Cookie::START`, verifier `0`).
    pub const START: Self = Self {
        cookie: Cookie::START,
        verifier: 0,
    };

    /// Creates a cursor from a `cookie` and `verifier`.
    pub const fn new(cookie: Cookie, verifier: u64) -> Self {
        Self { cookie, verifier }
    }
}

/// A single directory entry returned by [`Filesystem::read_dir`](super::Filesystem::read_dir).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Validated entry name bytes, unique within the directory.
    pub name: Vec<u8>,
    /// Node id of the child.
    pub id: NodeId,
    /// Node kind of the child.
    pub kind: NodeKind,
    /// Opaque cookie for resuming the listing after this entry (`>= Cookie::FIRST`).
    pub cookie: Cookie,
    /// Optional attributes, present only when requested with `with_attrs = true`.
    pub attr: Option<Attr>,
}

impl Entry {
    /// Creates an entry with `attr = None`.
    pub fn new(name: Name<'_>, id: NodeId, kind: NodeKind, cookie: Cookie) -> Self {
        Self {
            name: name.as_bytes().to_vec(),
            id,
            kind,
            cookie,
            attr: None,
        }
    }

    /// Attaches node attributes to this entry.
    pub fn with_attr(mut self, attr: Attr) -> Self {
        self.attr = Some(attr);
        self
    }
}

/// One page of a cookie-paged directory listing.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirPage {
    /// Entries returned in this page.
    pub entries: Vec<Entry>,
    /// `true` if no further entries follow the last returned entry.
    pub eof: bool,
    /// Directory verifier to pass on subsequent pages, or `0` if cookies remain valid.
    pub verifier: u64,
}

impl DirPage {
    /// Creates a directory page from its entries, end-of-directory flag, and verifier.
    pub fn new(entries: Vec<Entry>, eof: bool, verifier: u64) -> Self {
        Self {
            entries,
            eof,
            verifier,
        }
    }
}

/// Outcome of a [`Filesystem::read`](super::Filesystem::read) call.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadResult {
    /// Number of bytes written to the prefix of the caller's buffer.
    pub len: usize,
    /// `true` if the read reached or passed the end of the file.
    pub eof: bool,
}

impl ReadResult {
    /// Creates a `ReadResult` with the byte count `len` and `eof` flag.
    pub const fn new(len: usize, eof: bool) -> Self {
        Self { len, eof }
    }
}
