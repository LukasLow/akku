use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::{BuildHasher as _, Hash as _, Hasher as _};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime};

use super::error::{Error, ErrorKind, Result};
use super::fs::Filesystem;
use super::types::{
    Attr, Caller, Cookie, DirCursor, DirPage, Entry, FsInfo, FsStat, Limits, Name, NodeId,
    NodeKind, ReadResult,
};

static EPOCH_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_id_epoch() -> u64 {
    let seq = EPOCH_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    seq.hash(&mut hasher);
    if let Ok(dur) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        dur.as_secs().hash(&mut hasher);
        dur.subsec_nanos().hash(&mut hasher);
    }
    hasher.finish() ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

fn next_node_id() -> Result<NodeId> {
    // Share the sequence across instances, including their roots. Never wrap.
    static NEXT: AtomicU64 = AtomicU64::new(3);
    let mut id = NEXT.load(Ordering::Relaxed);
    while let Some(next) = id.checked_add(1) {
        match NEXT.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return NodeId::new(id).ok_or_else(|| ErrorKind::NoSpace.into()),
            Err(current) => id = current,
        }
    }
    Err(Error::new(ErrorKind::NoSpace, "node id space exhausted"))
}

struct DirData {
    parent: NodeId,
    next_cookie: Option<u64>,
    by_name: HashMap<Arc<[u8]>, (NodeId, u64)>,
    by_cookie: BTreeMap<u64, (Arc<[u8]>, NodeId)>,
    child_dirs: u32,
}

enum NodePayload {
    File(Vec<u8>),
    Dir(DirData),
    Symlink(Vec<u8>),
}

struct Node {
    attr: Attr,
    payload: NodePayload,
}

struct MemFsInner {
    nodes: HashMap<NodeId, Node>,
    spare_bytes: usize,
    bytes_used: usize,
}

impl MemFsInner {
    // Preserve amortized append growth, but reclaim slack before spending
    // those bytes on another file. Logical accounting remains length-based.
    fn reclaim_spare(&mut self, available: usize, except: Option<NodeId>) {
        if self.spare_bytes <= available {
            return;
        }
        for (id, node) in &mut self.nodes {
            if Some(*id) != except {
                if let NodePayload::File(buf) = &mut node.payload {
                    self.spare_bytes -= buf.capacity() - buf.len();
                    buf.shrink_to_fit();
                }
            }
        }
    }

    fn resize_file(&mut self, id: NodeId, len: usize, available: usize) -> Result<()> {
        if len > isize::MAX as usize {
            return Err(Error::new(
                ErrorKind::NoSpace,
                "file exceeds allocation limit",
            ));
        }
        let Some(Node {
            payload: NodePayload::File(buf),
            ..
        }) = self.nodes.get(&id)
        else {
            return Err(ErrorKind::Stale.into());
        };
        let old_spare = buf.capacity() - buf.len();
        if len > buf.capacity() {
            self.reclaim_spare(available.saturating_add(old_spare), Some(id));
        }
        let Some(Node {
            payload: NodePayload::File(buf),
            ..
        }) = self.nodes.get_mut(&id)
        else {
            return Err(ErrorKind::Stale.into());
        };
        if len < buf.len() {
            buf.truncate(len);
            buf.shrink_to_fit();
        } else if len > buf.capacity() {
            let slack = available - (self.spare_bytes - old_spare);
            let cap = buf
                .capacity()
                .saturating_mul(2)
                .max(len)
                .min(len.saturating_add(slack))
                .min(isize::MAX as usize);
            buf.try_reserve_exact(cap - buf.len())
                .map_err(|_| Error::new(ErrorKind::NoSpace, "file allocation failed"))?;
        }
        buf.resize(len, 0);
        self.spare_bytes = self.spare_bytes - old_spare + (buf.capacity() - len);
        Ok(())
    }
}

// The public accounting API cannot observe allocation capacity or growth.
#[cfg(test)]
#[test]
fn g5_appends_grow_geometrically_and_share_the_budget() {
    let fs = MemFs::with_limits(Limits::new(), 3, 8192);
    let id = fs.create_file(fs.root(), b"a", b"").unwrap();
    let mut capacity = 0;
    let mut changes = 0;
    for offset in 0..4097 {
        fs.write_all(id, offset, b"x").unwrap();
        let inner = fs.read_inner();
        let NodePayload::File(data) = &inner.nodes[&id].payload else {
            unreachable!()
        };
        if capacity != data.capacity() {
            capacity = data.capacity();
            changes += 1;
        }
        assert_eq!(inner.spare_bytes, capacity - data.len());
        assert!(capacity < fs.max_bytes);
    }
    assert!(changes <= 14);
    fs.create_file(fs.root(), b"b", &[0; 4093]).unwrap();
    assert_eq!(fs.read_inner().spare_bytes, 0);
    assert_eq!(fs.bytes_used(), fs.max_bytes);
}

#[cfg(test)]
#[test]
fn g5_truncation_releases_capacity() {
    let fs = MemFs::with_limits(Limits::new(), 13, 65536);
    for i in 0..12 {
        let id = fs.create_file(fs.root(), &[b'a' + i], b"").unwrap();
        fs.set_len(id, 65000).unwrap();
        fs.set_len(id, i as u64 % 2).unwrap();
        let inner = fs.read_inner();
        let retained: usize = inner
            .nodes
            .values()
            .map(|n| match &n.payload {
                NodePayload::File(data) => data.capacity(),
                _ => 0,
            })
            .sum();
        assert!(retained <= inner.bytes_used);
    }
}

/// In-memory virtual filesystem backend protected by a [`std::sync::RwLock`].
///
/// Serves a read-only [`Filesystem`] view whose mutations go through the
/// inherent builder methods (`create_file`, `mkdir`, `symlink`, `write_all`,
/// `set_len`, `remove`, `set_perm`, `set_owner`, `set_times`). All async
/// methods complete on their first poll without blocking or holding locks across
/// `.await`.
///
/// Enforces node-count and byte-usage budgets (all-or-nothing on error), never
/// reuses node ids, and uses monotonic per-directory insertion-sequence cookies
/// with verifier `0`.
pub struct MemFs {
    limits: Limits,
    max_nodes: usize,
    max_bytes: usize,
    info: FsInfo,
    root: NodeId,
    inner: RwLock<MemFsInner>,
}

impl fmt::Debug for MemFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.read_inner();
        f.debug_struct("MemFs")
            .field("node_count", &inner.nodes.len())
            .field("bytes_used", &inner.bytes_used)
            .finish()
    }
}

impl Default for MemFs {
    fn default() -> Self {
        Self::new()
    }
}

impl MemFs {
    /// Default maximum number of nodes (including the root): `1_048_576`.
    pub const DEFAULT_MAX_NODES: usize = 1_048_576;

    /// Default maximum total accounted bytes: `268_435_456` (256 MiB).
    pub const DEFAULT_MAX_BYTES: usize = 268_435_456;

    /// Creates an empty `MemFs` with [`Limits::new()`],
    /// [`DEFAULT_MAX_NODES`](Self::DEFAULT_MAX_NODES), and
    /// [`DEFAULT_MAX_BYTES`](Self::DEFAULT_MAX_BYTES).
    pub fn new() -> Self {
        Self::with_limits(
            Limits::new(),
            Self::DEFAULT_MAX_NODES,
            Self::DEFAULT_MAX_BYTES,
        )
    }

    /// Creates an empty `MemFs` with custom `limits`, node cap `max_nodes`, and
    /// byte cap `max_bytes`.
    pub fn with_limits(limits: Limits, max_nodes: usize, max_bytes: usize) -> Self {
        let root = next_node_id().expect("process exhausted all MemFs node ids");
        let now = SystemTime::now();
        let mut root_attr = Attr::new(root, NodeKind::Dir);
        root_attr.atime = now;
        root_attr.mtime = now;
        root_attr.ctime = now;
        root_attr.change = 1;

        let root_node = Node {
            attr: root_attr,
            payload: NodePayload::Dir(DirData {
                parent: root,
                next_cookie: Some(Cookie::FIRST.get()),
                by_name: HashMap::new(),
                by_cookie: BTreeMap::new(),
                child_dirs: 0,
            }),
        };

        let mut nodes = HashMap::new();
        nodes.insert(root, root_node);

        let mut info = FsInfo::new(0, next_id_epoch());
        info.read_only = true;
        info.max_read = limits.max_read_len.max(1).min(u32::MAX as usize) as u32;
        info.max_name_len = limits.max_name_len.min(u32::MAX as usize) as u32;
        info.max_file_size = i64::MAX as u64;
        info.time_granularity = Duration::from_nanos(1);
        info.case_insensitive = false;
        info.case_preserving = true;
        info.symlinks = true;
        info.hard_links = false;

        Self {
            limits,
            max_nodes,
            max_bytes,
            info,
            root,
            inner: RwLock::new(MemFsInner {
                nodes,
                spare_bytes: 0,
                bytes_used: 0,
            }),
        }
    }

    fn read_inner(&self) -> RwLockReadGuard<'_, MemFsInner> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_inner(&self) -> RwLockWriteGuard<'_, MemFsInner> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the [`Limits`] configured on this instance.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    fn insert_child(
        &self,
        dir: NodeId,
        name: &[u8],
        kind: NodeKind,
        payload_bytes: &[u8],
    ) -> Result<NodeId> {
        let mut inner = self.write_inner();

        // 1. Unknown dir -> Stale; 2. Wrong kind -> NotADirectory.
        let dir_node = inner
            .nodes
            .get(&dir)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown directory id"))?;
        let dir_data = match &dir_node.payload {
            NodePayload::Dir(d) => d,
            NodePayload::File(_) | NodePayload::Symlink(_) => {
                return Err(Error::new(
                    ErrorKind::NotADirectory,
                    "parent is not a directory",
                ));
            }
        };

        // 3. Validate name.
        let valid_name = Name::new(name, &self.limits)?;

        // 4. Duplicate name -> AlreadyExists.
        if dir_data.by_name.contains_key(valid_name.as_bytes()) {
            return Err(Error::new(ErrorKind::AlreadyExists, "entry already exists"));
        }

        // 5. Kind-specific payload checks.
        match kind {
            NodeKind::File => {
                if (payload_bytes.len() as u64) > i64::MAX as u64 {
                    return Err(Error::new(
                        ErrorKind::FileTooLarge,
                        "file exceeds max_file_size",
                    ));
                }
            }
            NodeKind::Symlink => {
                if payload_bytes.is_empty() {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "symlink target must not be empty",
                    ));
                }
                if payload_bytes.len() > self.limits.max_symlink_len {
                    return Err(Error::new(
                        ErrorKind::NameTooLong,
                        "symlink target exceeds max_symlink_len",
                    ));
                }
                if payload_bytes.contains(&0) {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "symlink target must not contain NUL",
                    ));
                }
            }
            NodeKind::Dir => {}
        }

        // 6. Node id, cookie, node count, and byte budget checks.
        let cookie = dir_data
            .next_cookie
            .ok_or_else(|| Error::new(ErrorKind::NoSpace, "directory cookie space exhausted"))?;

        if inner.nodes.len() >= self.max_nodes {
            return Err(Error::new(ErrorKind::NoSpace, "max_nodes budget exceeded"));
        }
        let add_bytes = valid_name
            .as_bytes()
            .len()
            .checked_add(payload_bytes.len())
            .ok_or_else(|| Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"))?;
        let new_bytes_used = inner
            .bytes_used
            .checked_add(add_bytes)
            .ok_or_else(|| Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"))?;
        if new_bytes_used > self.max_bytes {
            return Err(Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"));
        }

        // All validation passed; allocate and commit atomically.
        let new_id = next_node_id()?;
        inner.reclaim_spare(self.max_bytes - new_bytes_used, None);
        let now = SystemTime::now();
        let mut attr = Attr::new(new_id, kind);
        attr.atime = now;
        attr.mtime = now;
        attr.ctime = now;
        attr.change = 1;

        let payload = match kind {
            NodeKind::File => {
                let len = payload_bytes.len() as u64;
                attr.size = len;
                attr.used = len;
                NodePayload::File(payload_bytes.to_vec())
            }
            NodeKind::Dir => NodePayload::Dir(DirData {
                parent: dir,
                next_cookie: Some(Cookie::FIRST.get()),
                by_name: HashMap::new(),
                by_cookie: BTreeMap::new(),
                child_dirs: 0,
            }),
            NodeKind::Symlink => {
                let len = payload_bytes.len() as u64;
                attr.size = len;
                attr.used = len;
                NodePayload::Symlink(payload_bytes.to_vec())
            }
        };

        let name_arc: Arc<[u8]> = Arc::from(valid_name.as_bytes());
        inner.nodes.insert(new_id, Node { attr, payload });
        inner.bytes_used = new_bytes_used;

        if let Some(parent_node) = inner.nodes.get_mut(&dir) {
            if let NodePayload::Dir(parent_dir) = &mut parent_node.payload {
                parent_dir
                    .by_name
                    .insert(Arc::clone(&name_arc), (new_id, cookie));
                parent_dir.by_cookie.insert(cookie, (name_arc, new_id));
                parent_dir.next_cookie = cookie.checked_add(1);
                if kind == NodeKind::Dir {
                    parent_dir.child_dirs = parent_dir.child_dirs.saturating_add(1);
                }
                let entry_count = parent_dir.by_name.len() as u64;
                parent_node.attr.size = entry_count;
                parent_node.attr.used = entry_count;
                parent_node.attr.nlink = 2u32.saturating_add(parent_dir.child_dirs);
                parent_node.attr.change = parent_node.attr.change.wrapping_add(1);
                parent_node.attr.mtime = now;
                parent_node.attr.ctime = now;
            }
        }

        Ok(new_id)
    }

    /// Creates a regular file named `name` inside directory `dir` with initial
    /// contents `data`, returning its new [`NodeId`].
    pub fn create_file(&self, dir: NodeId, name: &[u8], data: &[u8]) -> Result<NodeId> {
        self.insert_child(dir, name, NodeKind::File, data)
    }

    /// Creates a subdirectory named `name` inside directory `dir`, returning
    /// its new [`NodeId`].
    pub fn mkdir(&self, dir: NodeId, name: &[u8]) -> Result<NodeId> {
        self.insert_child(dir, name, NodeKind::Dir, &[])
    }

    /// Creates a symbolic link named `name` inside directory `dir` pointing to
    /// `target`, returning its new [`NodeId`].
    pub fn symlink(&self, dir: NodeId, name: &[u8], target: &[u8]) -> Result<NodeId> {
        self.insert_child(dir, name, NodeKind::Symlink, target)
    }

    /// Writes `data` into regular file `id` starting at `offset`, zero-filling
    /// any gap past the current end.
    ///
    /// All-or-nothing: on error, file contents and budgets are unchanged.
    pub fn write_all(&self, id: NodeId, offset: u64, data: &[u8]) -> Result<()> {
        let mut inner = self.write_inner();

        let old_len = {
            let node = inner
                .nodes
                .get(&id)
                .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown node id"))?;
            match &node.payload {
                NodePayload::File(buf) => buf.len(),
                NodePayload::Dir(_) => {
                    return Err(Error::new(
                        ErrorKind::IsADirectory,
                        "cannot write to a directory",
                    ));
                }
                NodePayload::Symlink(_) => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "cannot write to a symlink",
                    ));
                }
            }
        };

        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| Error::new(ErrorKind::FileTooLarge, "write offset + len overflow"))?;
        if end > i64::MAX as u64 {
            return Err(Error::new(
                ErrorKind::FileTooLarge,
                "write exceeds max_file_size",
            ));
        }

        let new_len_u64 = if data.is_empty() {
            old_len as u64
        } else {
            end.max(old_len as u64)
        };

        let delta_u64 = new_len_u64.saturating_sub(old_len as u64);
        let new_bytes_u64 = (inner.bytes_used as u64)
            .checked_add(delta_u64)
            .ok_or_else(|| Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"))?;
        if new_bytes_u64 > self.max_bytes as u64 {
            return Err(Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"));
        }

        let new_len = usize::try_from(new_len_u64)
            .map_err(|_| Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"))?;
        let new_bytes_used = usize::try_from(new_bytes_u64)
            .map_err(|_| Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"))?;
        if new_len > old_len {
            inner.resize_file(id, new_len, self.max_bytes - new_bytes_used)?;
        }

        let now = SystemTime::now();
        if let Some(node) = inner.nodes.get_mut(&id) {
            if let NodePayload::File(buf) = &mut node.payload {
                if !data.is_empty() {
                    let start = offset as usize;
                    buf[start..start + data.len()].copy_from_slice(data);
                }
                let final_len = buf.len() as u64;
                node.attr.size = final_len;
                node.attr.used = final_len;
                node.attr.change = node.attr.change.wrapping_add(1);
                node.attr.mtime = now;
                node.attr.ctime = now;
            }
        }
        inner.bytes_used = new_bytes_used;
        Ok(())
    }

    /// Resizes regular file `id` to `len` bytes, truncating or zero-extending.
    ///
    /// All-or-nothing: on error, file contents and budgets are unchanged.
    pub fn set_len(&self, id: NodeId, len: u64) -> Result<()> {
        let mut inner = self.write_inner();

        let old_len = {
            let node = inner
                .nodes
                .get(&id)
                .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown node id"))?;
            match &node.payload {
                NodePayload::File(buf) => buf.len(),
                NodePayload::Dir(_) => {
                    return Err(Error::new(
                        ErrorKind::IsADirectory,
                        "cannot resize a directory",
                    ));
                }
                NodePayload::Symlink(_) => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "cannot resize a symlink",
                    ));
                }
            }
        };

        if len > i64::MAX as u64 {
            return Err(Error::new(
                ErrorKind::FileTooLarge,
                "len exceeds max_file_size",
            ));
        }

        let new_bytes_used = if len > old_len as u64 {
            let delta = len - old_len as u64;
            let total = (inner.bytes_used as u64)
                .checked_add(delta)
                .ok_or_else(|| Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"))?;
            if total > self.max_bytes as u64 {
                return Err(Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"));
            }
            usize::try_from(total)
                .map_err(|_| Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"))?
        } else {
            let target = len as usize;
            inner.bytes_used.saturating_sub(old_len - target)
        };

        let target_len = usize::try_from(len)
            .map_err(|_| Error::new(ErrorKind::NoSpace, "max_bytes budget exceeded"))?;
        inner.resize_file(id, target_len, self.max_bytes - new_bytes_used)?;

        let now = SystemTime::now();
        if let Some(node) = inner.nodes.get_mut(&id) {
            if let NodePayload::File(_) = &node.payload {
                node.attr.size = len;
                node.attr.used = len;
                node.attr.change = node.attr.change.wrapping_add(1);
                node.attr.mtime = now;
                node.attr.ctime = now;
            }
        }
        inner.bytes_used = new_bytes_used;
        Ok(())
    }

    /// Removes a file, symlink, or empty directory named `name` from `dir`.
    ///
    /// The removed node id becomes permanently [`ErrorKind::Stale`](super::ErrorKind::Stale)
    /// and its node slot and accounted bytes return to the budget.
    pub fn remove(&self, dir: NodeId, name: &[u8]) -> Result<()> {
        let mut inner = self.write_inner();

        let (child_id, cookie) = {
            let dir_node = inner
                .nodes
                .get(&dir)
                .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown directory id"))?;
            let dir_data = match &dir_node.payload {
                NodePayload::Dir(d) => d,
                NodePayload::File(_) | NodePayload::Symlink(_) => {
                    return Err(Error::new(
                        ErrorKind::NotADirectory,
                        "parent is not a directory",
                    ));
                }
            };

            let valid_name = Name::new(name, &self.limits)?;
            dir_data
                .by_name
                .get(valid_name.as_bytes())
                .copied()
                .ok_or_else(|| Error::new(ErrorKind::NotFound, "entry not found"))?
        };

        let (child_is_dir, payload_bytes) = {
            let child = inner
                .nodes
                .get(&child_id)
                .ok_or_else(|| Error::new(ErrorKind::Stale, "missing child node"))?;
            match &child.payload {
                NodePayload::Dir(d) => {
                    if !d.by_name.is_empty() {
                        return Err(Error::new(
                            ErrorKind::DirectoryNotEmpty,
                            "directory is not empty",
                        ));
                    }
                    (true, 0usize)
                }
                NodePayload::File(data) => (false, data.len()),
                NodePayload::Symlink(target) => (false, target.len()),
            }
        };

        let now = SystemTime::now();
        if let Some(Node {
            payload: NodePayload::File(buf),
            ..
        }) = inner.nodes.remove(&child_id)
        {
            inner.spare_bytes -= buf.capacity() - buf.len();
        }
        let freed = name.len().saturating_add(payload_bytes);
        inner.bytes_used = inner.bytes_used.saturating_sub(freed);

        if let Some(dir_node) = inner.nodes.get_mut(&dir) {
            if let NodePayload::Dir(dir_data) = &mut dir_node.payload {
                dir_data.by_name.remove(name);
                dir_data.by_cookie.remove(&cookie);
                if child_is_dir {
                    dir_data.child_dirs = dir_data.child_dirs.saturating_sub(1);
                }
                let entry_count = dir_data.by_name.len() as u64;
                dir_node.attr.size = entry_count;
                dir_node.attr.used = entry_count;
                dir_node.attr.nlink = 2u32.saturating_add(dir_data.child_dirs);
                dir_node.attr.change = dir_node.attr.change.wrapping_add(1);
                dir_node.attr.mtime = now;
                dir_node.attr.ctime = now;
            }
        }

        Ok(())
    }

    /// Sets POSIX permission bits (`0o0000..=0o7777`) on `id`.
    pub fn set_perm(&self, id: NodeId, perm: u32) -> Result<()> {
        let mut inner = self.write_inner();
        let node = inner
            .nodes
            .get_mut(&id)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown node id"))?;
        if perm > 0o7777 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "permission bits exceed 0o7777",
            ));
        }
        node.attr.perm = perm;
        node.attr.change = node.attr.change.wrapping_add(1);
        node.attr.ctime = SystemTime::now();
        Ok(())
    }

    /// Sets the owner `uid` and `gid` on `id`.
    pub fn set_owner(&self, id: NodeId, uid: u32, gid: u32) -> Result<()> {
        let mut inner = self.write_inner();
        let node = inner
            .nodes
            .get_mut(&id)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown node id"))?;
        node.attr.uid = uid;
        node.attr.gid = gid;
        node.attr.change = node.attr.change.wrapping_add(1);
        node.attr.ctime = SystemTime::now();
        Ok(())
    }

    /// Sets the `atime` and `mtime` timestamps on `id`.
    pub fn set_times(&self, id: NodeId, atime: SystemTime, mtime: SystemTime) -> Result<()> {
        let mut inner = self.write_inner();
        let node = inner
            .nodes
            .get_mut(&id)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown node id"))?;
        node.attr.atime = atime;
        node.attr.mtime = mtime;
        node.attr.change = node.attr.change.wrapping_add(1);
        node.attr.ctime = SystemTime::now();
        Ok(())
    }

    /// Returns the total number of live nodes, including the root directory.
    pub fn node_count(&self) -> usize {
        self.read_inner().nodes.len()
    }

    /// Returns the total accounted bytes across entry names, file data, and
    /// symlink targets.
    pub fn bytes_used(&self) -> usize {
        self.read_inner().bytes_used
    }
}

impl Filesystem for MemFs {
    fn info(&self) -> FsInfo {
        self.info.clone()
    }

    fn root(&self) -> NodeId {
        self.root
    }

    async fn getattr(&self, _caller: &Caller, id: NodeId) -> Result<Attr> {
        let inner = self.read_inner();
        inner
            .nodes
            .get(&id)
            .map(|n| n.attr.clone())
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown node id"))
    }

    async fn lookup(&self, _caller: &Caller, dir: NodeId, name: Name<'_>) -> Result<Attr> {
        let inner = self.read_inner();
        let dir_node = inner
            .nodes
            .get(&dir)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown directory id"))?;
        let dir_data = match &dir_node.payload {
            NodePayload::Dir(d) => d,
            NodePayload::File(_) | NodePayload::Symlink(_) => {
                return Err(Error::new(
                    ErrorKind::NotADirectory,
                    "lookup target is not a directory",
                ));
            }
        };

        if name.as_bytes().len() > self.limits.max_name_len {
            return Err(Error::new(
                ErrorKind::NameTooLong,
                "name exceeds backend max_name_len",
            ));
        }

        let &(child_id, _) = dir_data
            .by_name
            .get(name.as_bytes())
            .ok_or_else(|| Error::new(ErrorKind::NotFound, "entry not found"))?;
        inner
            .nodes
            .get(&child_id)
            .map(|n| n.attr.clone())
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown child node"))
    }

    async fn parent(&self, _caller: &Caller, dir: NodeId) -> Result<Attr> {
        let inner = self.read_inner();
        let dir_node = inner
            .nodes
            .get(&dir)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown directory id"))?;
        let parent_id = match &dir_node.payload {
            NodePayload::Dir(d) => d.parent,
            NodePayload::File(_) | NodePayload::Symlink(_) => {
                return Err(Error::new(
                    ErrorKind::NotADirectory,
                    "parent target is not a directory",
                ));
            }
        };
        inner
            .nodes
            .get(&parent_id)
            .map(|n| n.attr.clone())
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown parent directory"))
    }

    async fn read(
        &self,
        _caller: &Caller,
        id: NodeId,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<ReadResult> {
        let inner = self.read_inner();
        let node = inner
            .nodes
            .get(&id)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown node id"))?;
        let data = match &node.payload {
            NodePayload::File(d) => d,
            NodePayload::Dir(_) => {
                return Err(Error::new(ErrorKind::IsADirectory, "cannot read directory"));
            }
            NodePayload::Symlink(_) => {
                return Err(Error::new(ErrorKind::InvalidInput, "cannot read symlink"));
            }
        };

        let size = data.len() as u64;
        if offset >= size {
            return Ok(ReadResult::new(0, true));
        }
        if buf.is_empty() {
            return Ok(ReadResult::new(0, false));
        }

        let start = offset as usize;
        let max_read = self.limits.max_read_len.max(1);
        let avail = data.len() - start;
        let to_read = buf.len().min(max_read).min(avail);
        buf[..to_read].copy_from_slice(&data[start..start + to_read]);
        let eof = start + to_read >= data.len();
        Ok(ReadResult::new(to_read, eof))
    }

    async fn read_dir(
        &self,
        _caller: &Caller,
        dir: NodeId,
        cursor: DirCursor,
        max_entries: usize,
        with_attrs: bool,
    ) -> Result<DirPage> {
        let inner = self.read_inner();
        let dir_node = inner
            .nodes
            .get(&dir)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown directory id"))?;
        let dir_data = match &dir_node.payload {
            NodePayload::Dir(d) => d,
            NodePayload::File(_) | NodePayload::Symlink(_) => {
                return Err(Error::new(
                    ErrorKind::NotADirectory,
                    "read_dir target is not a directory",
                ));
            }
        };

        let page_limit = max_entries.max(1).min(self.limits.max_dir_entries.max(1));
        let mut iter = if cursor.cookie.is_start() {
            dir_data.by_cookie.range(..)
        } else {
            dir_data
                .by_cookie
                .range((Bound::Excluded(cursor.cookie.get()), Bound::Unbounded))
        };

        let mut entries = Vec::with_capacity(page_limit.min(dir_data.by_cookie.len()));
        for (&cookie, (name_arc, child_id)) in iter.by_ref().take(page_limit) {
            if let Some(child) = inner.nodes.get(child_id) {
                entries.push(Entry {
                    name: name_arc.to_vec(),
                    id: *child_id,
                    kind: child.attr.kind,
                    cookie: Cookie::new(cookie),
                    attr: if with_attrs {
                        Some(child.attr.clone())
                    } else {
                        None
                    },
                });
            }
        }
        let eof = iter.next().is_none();
        Ok(DirPage::new(entries, eof, 0))
    }

    async fn read_link(&self, _caller: &Caller, id: NodeId) -> Result<Vec<u8>> {
        let inner = self.read_inner();
        let node = inner
            .nodes
            .get(&id)
            .ok_or_else(|| Error::new(ErrorKind::Stale, "unknown node id"))?;
        match &node.payload {
            NodePayload::Symlink(target) => Ok(target.clone()),
            NodePayload::File(_) | NodePayload::Dir(_) => {
                Err(Error::new(ErrorKind::InvalidInput, "node is not a symlink"))
            }
        }
    }

    async fn statfs(&self, _caller: &Caller, id: NodeId) -> Result<FsStat> {
        let inner = self.read_inner();
        if !inner.nodes.contains_key(&id) {
            return Err(Error::new(ErrorKind::Stale, "unknown node id"));
        }
        let free_bytes = self.max_bytes.saturating_sub(inner.bytes_used) as u64;
        let free_files = self.max_nodes.saturating_sub(inner.nodes.len()) as u64;
        Ok(FsStat {
            total_bytes: self.max_bytes as u64,
            free_bytes,
            avail_bytes: free_bytes,
            total_files: self.max_nodes as u64,
            free_files,
            avail_files: free_files,
        })
    }
}
