//! Conformance and cancellation-safety testing kit for [`Filesystem`] backends.
//!
//! Run [`check`] and [`check_cancellation`] against any [`Filesystem`]
//! implementation to verify compliance with the [`akku::vfs`](super) contracts
//! (rules `K01`–`K22` and `KC1`–`KC2`).
//!
//! # Preconditions
//!
//! - The tree is not modified while the kit is running.
//! - `caller` is allowed to read every visited node.
//! - `limits` specify the server-side bounds the backend must respect.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Waker};

use super::error::{ErrorKind, Result};
use super::fs::Filesystem;
use super::types::{
    Access, Attr, Caller, Cookie, DirCursor, DirPage, Entry, FsInfo, FsStat, Limits, Name, NodeId,
    NodeKind, ReadResult,
};

/// A single contract violation detected by [`check`] or [`check_cancellation`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Stable rule identifier (e.g. `"K01"`, `"K17"`, `"KC2"`).
    pub rule: &'static str,
    /// Human-readable description of the violation.
    pub detail: String,
}

/// Summary report produced by [`check`] and [`check_cancellation`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    violations: Vec<Violation>,
    nodes: usize,
}

impl Report {
    /// Returns `true` if no violations were recorded.
    pub fn is_ok(&self) -> bool {
        self.violations.is_empty()
    }

    /// Returns the slice of recorded violations.
    pub fn violations(&self) -> &[Violation] {
        &self.violations
    }

    /// Returns the number of nodes visited during the walk.
    pub fn nodes(&self) -> usize {
        self.nodes
    }

    /// Panics with `"vfs::testing: <Display>"` if any violations were recorded.
    #[track_caller]
    pub fn assert_ok(&self) {
        if !self.is_ok() {
            panic!("vfs::testing: {self}");
        }
    }

    fn push(&mut self, rule: &'static str, detail: impl Into<String>) {
        self.violations.push(Violation {
            rule,
            detail: detail.into(),
        });
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} violation(s) in {} node(s)",
            self.violations.len(),
            self.nodes
        )?;
        for v in &self.violations {
            write!(f, "\n  [{}] {}", v.rule, v.detail)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryKey {
    name: Vec<u8>,
    id: NodeId,
    kind: NodeKind,
    cookie: Cookie,
}

impl EntryKey {
    fn from_entry(e: &Entry) -> Self {
        Self {
            name: e.name.clone(),
            id: e.id,
            kind: e.kind,
            cookie: e.cookie,
        }
    }
}

fn attr_core_eq(a: &Attr, b: &Attr) -> bool {
    a.id == b.id
        && a.generation == b.generation
        && a.kind == b.kind
        && a.size == b.size
        && a.change == b.change
}

fn probe_name(limits: &Limits) -> Option<Name<'static>> {
    Name::new(b"__vfs_probe", limits)
        .ok()
        .or_else(|| Name::new(b"a", limits).ok())
}

fn find_absent_name(
    seen_names: &HashSet<Vec<u8>>,
    limits: &Limits,
    info: &FsInfo,
) -> Option<Vec<u8>> {
    let max_len = limits.max_name_len.min(info.max_name_len as usize);
    if max_len == 0 {
        return None;
    }
    if max_len >= 16 {
        for i in 0u64..100_000 {
            let candidate = format!("__vfs_absent_{i}").into_bytes();
            if candidate.len() <= max_len
                && !seen_names.contains(&candidate)
                && Name::new(&candidate, limits).is_ok()
            {
                return Some(candidate);
            }
        }
    }
    for b in b'a'..=b'z' {
        let candidate = vec![b];
        if !seen_names.contains(&candidate) && Name::new(&candidate, limits).is_ok() {
            return Some(candidate);
        }
    }
    for i in 0u32..10_000 {
        let candidate = format!("x{i}").into_bytes();
        if candidate.len() <= max_len
            && !seen_names.contains(&candidate)
            && Name::new(&candidate, limits).is_ok()
        {
            return Some(candidate);
        }
    }
    None
}

async fn list_bounded<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    dir: NodeId,
    start: DirCursor,
    page_size: usize,
    with_attrs: bool,
    max_pages: usize,
) -> std::result::Result<(Vec<(Entry, u64)>, bool), (ErrorKind, String)> {
    let effective_cap = page_size.max(1);
    let mut cursor = start;
    let mut used_cursors: HashSet<Cookie> = HashSet::new();
    let mut out: Vec<(Entry, u64)> = Vec::new();
    let mut last_entry_had_eof = true;

    for _ in 0..max_pages {
        let page = fs
            .read_dir(caller, dir, cursor, page_size, with_attrs)
            .await
            .map_err(|e| (e.kind(), e.to_string()))?;

        if page.entries.len() > effective_cap {
            return Err((
                ErrorKind::Io,
                format!(
                    "page returned {} entries, exceeding cap {}",
                    page.entries.len(),
                    effective_cap
                ),
            ));
        }

        if !page.eof && page.entries.is_empty() {
            return Err((
                ErrorKind::Io,
                "non-eof read_dir page returned zero entries".to_string(),
            ));
        }

        let last_cookie = page.entries.last().map(|e| e.cookie);
        let verifier = page.verifier;
        if !page.entries.is_empty() {
            last_entry_had_eof = page.eof;
        }
        for e in page.entries {
            out.push((e, verifier));
        }

        if page.eof {
            return Ok((out, last_entry_had_eof));
        }

        let Some(next_cookie) = last_cookie else {
            return Err((
                ErrorKind::Io,
                "non-eof read_dir page had no last entry".to_string(),
            ));
        };
        if !used_cursors.insert(next_cookie) {
            return Err((
                ErrorKind::Io,
                format!("read_dir repeated cursor cookie {}", next_cookie.get()),
            ));
        }
        cursor = DirCursor::new(next_cookie, verifier);
    }

    Err((
        ErrorKind::Io,
        format!("read_dir did not reach eof within {max_pages} pages"),
    ))
}

async fn check_non_dir_errors<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    id: NodeId,
    limits: &Limits,
    report: &mut Report,
) {
    if let Some(p) = probe_name(limits) {
        match fs.lookup(caller, id, p).await {
            Err(e) if e.kind() == ErrorKind::NotADirectory => {}
            other => report.push(
                "K15",
                format!(
                    "lookup on non-directory {} expected NotADirectory, got {other:?}",
                    id.get()
                ),
            ),
        }
    }
    match fs.read_dir(caller, id, DirCursor::START, 1, false).await {
        Err(e) if e.kind() == ErrorKind::NotADirectory => {}
        other => report.push(
            "K15",
            format!(
                "read_dir on non-directory {} expected NotADirectory, got {other:?}",
                id.get()
            ),
        ),
    }
    match fs.parent(caller, id).await {
        Err(e) if e.kind() == ErrorKind::NotADirectory => {}
        other => report.push(
            "K15",
            format!(
                "parent on non-directory {} expected NotADirectory, got {other:?}",
                id.get()
            ),
        ),
    }
}

async fn check_non_symlink_read_link<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    id: NodeId,
    report: &mut Report,
) {
    match fs.read_link(caller, id).await {
        Err(e) if e.kind() == ErrorKind::InvalidInput => {}
        other => report.push(
            "K18",
            format!(
                "read_link on non-symlink {} expected InvalidInput, got {other:?}",
                id.get()
            ),
        ),
    }
}

async fn check_access_rule<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    id: NodeId,
    report: &mut Report,
) {
    let wants = [
        Access::empty(),
        Access::READ,
        Access::LOOKUP,
        Access::MODIFY,
        Access::EXTEND,
        Access::DELETE,
        Access::EXECUTE,
        Access::all(),
    ];
    for want in wants {
        match fs.access(caller, id, want).await {
            Ok(got) => {
                if !want.contains(got) {
                    report.push(
                        "K19",
                        format!(
                            "access({}, {:?}) returned {:?}, which is not a subset of want",
                            id.get(),
                            want,
                            got
                        ),
                    );
                }
                if want.is_empty() && !got.is_empty() {
                    report.push(
                        "K19",
                        format!("access({}, empty) returned non-empty {:?}", id.get(), got),
                    );
                }
            }
            Err(e) => {
                report.push(
                    "K19",
                    format!("access({}, {:?}) failed: {e}", id.get(), want),
                );
            }
        }
    }
}

async fn check_file_reads<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    id: NodeId,
    size: u64,
    limits: &Limits,
    oversized_buf: &mut [u8],
    report: &mut Report,
) {
    let mut small_buf = [0u8; 16];

    // offset == size -> (0, true)
    match fs.read(caller, id, size, &mut small_buf).await {
        Ok(res) if res.len == 0 && res.eof => {}
        other => report.push(
            "K17",
            format!(
                "read({}, offset=size={size}) expected (0, true), got {other:?}",
                id.get()
            ),
        ),
    }

    // offset == u64::MAX -> (0, true)
    match fs.read(caller, id, u64::MAX, &mut small_buf).await {
        Ok(res) if res.len == 0 && res.eof => {}
        other => report.push(
            "K17",
            format!(
                "read({}, offset=u64::MAX) expected (0, true), got {other:?}",
                id.get()
            ),
        ),
    }

    // offset == u64::MAX - 3 with 16-byte buffer -> (0, true)
    if size <= u64::MAX - 3 {
        match fs.read(caller, id, u64::MAX - 3, &mut small_buf).await {
            Ok(res) if res.len == 0 && res.eof => {}
            other => report.push(
                "K17",
                format!(
                    "read({}, offset=u64::MAX-3) expected (0, true), got {other:?}",
                    id.get()
                ),
            ),
        }
    }

    // empty buffer at offset 0 -> (0, size == 0)
    match fs.read(caller, id, 0, &mut []).await {
        Ok(res) if res.len == 0 && res.eof == (size == 0) => {}
        other => report.push(
            "K17",
            format!(
                "read({}, offset=0, empty buf) expected (0, {}), got {other:?}",
                id.get(),
                size == 0
            ),
        ),
    }

    // empty buffer at offset == size -> (0, true)
    match fs.read(caller, id, size, &mut []).await {
        Ok(res) if res.len == 0 && res.eof => {}
        other => report.push(
            "K17",
            format!(
                "read({}, offset=size, empty buf) expected (0, true), got {other:?}",
                id.get()
            ),
        ),
    }

    // Buffer larger than info().max_read never yields len > buf.len().
    if !oversized_buf.is_empty() {
        match fs.read(caller, id, 0, oversized_buf).await {
            Ok(res) => {
                if res.len > oversized_buf.len() {
                    report.push(
                        "K17",
                        format!(
                            "read({}, oversized buf {}) returned len={}",
                            id.get(),
                            oversized_buf.len(),
                            res.len
                        ),
                    );
                } else if !res.eof && res.len == 0 {
                    report.push(
                        "K17",
                        format!(
                            "read({}, oversized buf) returned len=0 with eof=false",
                            id.get()
                        ),
                    );
                } else {
                    let expected_eof = (res.len as u64) >= size;
                    if res.eof != expected_eof {
                        report.push(
                            "K17",
                            format!(
                                "read({}, oversized buf) eof={} expected {}",
                                id.get(),
                                res.eof,
                                expected_eof
                            ),
                        );
                    }
                }
            }
            Err(e) => report.push(
                "K17",
                format!("read({}, oversized buf) failed: {e}", id.get()),
            ),
        }
    }

    // Cap full-file read verification at 64 KiB so a huge reported size
    // (e.g. `u64::MAX` with `max_read_len = usize::MAX`) cannot trigger
    // unbounded 1-byte reads; larger files use the bounded probe branch below.
    const MAX_FULL_READ_BYTES: u64 = 65_536;
    let max_full = (limits.max_read_len.max(1) as u64).min(MAX_FULL_READ_BYTES);
    if size <= max_full {
        let target_len = size as usize;
        let chunk_len = target_len.clamp(1, limits.max_read_len.clamp(1, 65_536));
        let mut buf = vec![0u8; chunk_len];
        // Only the first chunk is needed for the repeated-read comparison.
        let mut prefix = Vec::with_capacity(chunk_len);
        let mut offset: u64 = 0;
        let max_iters = target_len.saturating_add(4);
        let mut ok_full = true;

        for _ in 0..max_iters {
            match fs.read(caller, id, offset, &mut buf).await {
                Ok(res) => {
                    if res.len > buf.len() {
                        report.push(
                            "K17",
                            format!(
                                "read({}, offset={offset}) returned len={} > buf.len()={}",
                                id.get(),
                                res.len,
                                buf.len()
                            ),
                        );
                        ok_full = false;
                        break;
                    }
                    if !res.eof && res.len == 0 {
                        report.push(
                            "K17",
                            format!(
                                "read({}, offset={offset}) returned len=0 with eof=false",
                                id.get()
                            ),
                        );
                        ok_full = false;
                        break;
                    }
                    let next_offset = offset.saturating_add(res.len as u64);
                    let expected_eof = next_offset >= size;
                    if res.eof != expected_eof {
                        report.push(
                            "K17",
                            format!(
                                "read({}, offset={offset}, len={}) eof={} expected {}",
                                id.get(),
                                res.len,
                                res.eof,
                                expected_eof
                            ),
                        );
                        ok_full = false;
                        break;
                    }
                    let keep = res.len.min(chunk_len - prefix.len());
                    prefix.extend_from_slice(&buf[..keep]);
                    offset = next_offset;
                    if res.eof {
                        break;
                    }
                }
                Err(e) => {
                    report.push(
                        "K17",
                        format!("read({}, offset={offset}) failed: {e}", id.get()),
                    );
                    ok_full = false;
                    break;
                }
            }
        }

        if ok_full {
            if offset != size {
                report.push(
                    "K17",
                    format!(
                        "full read of file {} returned {} bytes, expected size {}",
                        id.get(),
                        offset,
                        size
                    ),
                );
            } else if size > 0 {
                // Verify repeated read of the first chunk matches.
                let probe_len = target_len.min(buf.len());
                let mut second = vec![0u8; probe_len];
                match fs.read(caller, id, 0, &mut second).await {
                    Ok(res) if res.len <= second.len() => {
                        if res.len > prefix.len() || second[..res.len] != prefix[..res.len] {
                            report.push(
                                "K17",
                                format!(
                                    "repeated read of file {} returned differing bytes",
                                    id.get()
                                ),
                            );
                        }
                    }
                    Ok(res) => report.push(
                        "K17",
                        format!(
                            "repeated read of file {} returned len={} > buf.len()={}",
                            id.get(),
                            res.len,
                            second.len()
                        ),
                    ),
                    Err(e) => report.push(
                        "K17",
                        format!("repeated read of file {} failed: {e}", id.get()),
                    ),
                }
            }
        }
    } else {
        // Large file: probe offsets 0 and size - 1 (size and u64::MAX checked above).
        let mut b1 = [0u8; 16];
        let mut b2 = [0u8; 16];
        match fs.read(caller, id, 0, &mut b1).await {
            Ok(r1) if r1.len <= b1.len() => {
                if !r1.eof && r1.len == 0 {
                    report.push(
                        "K17",
                        format!("large file {} read(0) made no progress", id.get()),
                    );
                } else {
                    match fs.read(caller, id, 0, &mut b2).await {
                        Ok(r2) if r2.len <= b2.len() => {
                            let common = r1.len.min(r2.len);
                            if b1[..common] != b2[..common] {
                                report.push(
                                    "K17",
                                    format!("large file {} repeated read(0) differed", id.get()),
                                );
                            }
                        }
                        other => report.push(
                            "K17",
                            format!(
                                "large file {} repeated read(0) invalid: {other:?}",
                                id.get()
                            ),
                        ),
                    }
                }
            }
            other => report.push(
                "K17",
                format!("large file {} read(0) invalid: {other:?}", id.get()),
            ),
        }

        let last_off = size - 1;
        match fs.read(caller, id, last_off, &mut b1).await {
            Ok(r1) if r1.len == 1 && r1.eof => match fs.read(caller, id, last_off, &mut b2).await {
                Ok(r2) if r2.len == 1 && r2.eof && b1[0] == b2[0] => {}
                other => report.push(
                    "K17",
                    format!(
                        "large file {} repeated read(size-1) mismatch: {other:?}",
                        id.get()
                    ),
                ),
            },
            other => report.push(
                "K17",
                format!(
                    "large file {} read(size-1) expected (1, true), got {other:?}",
                    id.get()
                ),
            ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn check_directory<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    dir: NodeId,
    expected_parent: Option<NodeId>,
    root: NodeId,
    info: &FsInfo,
    limits: &Limits,
    max_nodes: usize,
    all_known_ids: &mut HashSet<NodeId>,
    seen: &mut HashSet<NodeId>,
    queue: &mut VecDeque<(NodeId, Option<NodeId>)>,
    with_attrs_cache: &mut HashMap<NodeId, Attr>,
    report: &mut Report,
) {
    // K16: read on directory -> IsADirectory
    match fs.read(caller, dir, 0, &mut [0u8; 16]).await {
        Err(e) if e.kind() == ErrorKind::IsADirectory => {}
        other => report.push(
            "K16",
            format!(
                "read on directory {} expected IsADirectory, got {other:?}",
                dir.get()
            ),
        ),
    }

    // K18: read_link on directory -> InvalidInput
    check_non_symlink_read_link(fs, caller, dir, report).await;

    // K13: child directory parent check
    if dir != root {
        if let Some(parent_id) = expected_parent {
            match fs.parent(caller, dir).await {
                Ok(p) if p.id == parent_id => {}
                Ok(p) => report.push(
                    "K13",
                    format!(
                        "parent({}) returned id {}, expected {}",
                        dir.get(),
                        p.id.get(),
                        parent_id.get()
                    ),
                ),
                Err(e) => report.push("K13", format!("parent({}) failed: {e}", dir.get())),
            }
        }
    }

    let big_page = limits.max_dir_entries.max(1);
    let max_pages = directory_page_budget(max_nodes);

    // Primary listing: with_attrs = false, max_entries = big_page.
    let mut cursor = DirCursor::START;
    let mut used_cursors: HashSet<Cookie> = HashSet::new();
    let mut seen_names: HashSet<Vec<u8>> = HashSet::new();
    let mut seen_cookies: HashSet<Cookie> = HashSet::new();
    let mut big_entries: Vec<(EntryKey, u64)> = Vec::new();
    let mut listing_ok = true;
    let mut pages_read: usize = 0;

    loop {
        if pages_read >= max_pages {
            // A bounded prefix cannot establish an EOF or suffix violation.
            // Keep its children for BFS and skip checks needing a full listing.
            listing_ok = false;
            break;
        }
        pages_read += 1;

        let page = match fs.read_dir(caller, dir, cursor, big_page, false).await {
            Ok(p) => p,
            Err(e) => {
                report.push("K06", format!("read_dir({}) failed: {e}", dir.get()));
                listing_ok = false;
                break;
            }
        };

        if page.entries.len() > big_page {
            report.push(
                "K06",
                format!(
                    "read_dir({}) returned {} entries > max_entries {}",
                    dir.get(),
                    page.entries.len(),
                    big_page
                ),
            );
        }

        if !page.eof && page.entries.is_empty() {
            report.push(
                "K06",
                format!("read_dir({}) returned empty page with eof=false", dir.get()),
            );
            listing_ok = false;
            break;
        }

        let mut cookie_loop = false;
        for entry in &page.entries {
            // K07: valid Name and unique within dir
            if let Err(e) = Name::new(&entry.name, limits) {
                report.push(
                    "K07",
                    format!(
                        "read_dir({}) entry name {:?} failed Name::new: {e}",
                        dir.get(),
                        entry.name
                    ),
                );
            }
            if !seen_names.insert(entry.name.clone()) {
                report.push(
                    "K07",
                    format!(
                        "read_dir({}) returned duplicate entry name {:?}",
                        dir.get(),
                        entry.name
                    ),
                );
            }

            // K08: unique cookies and never 0, 1, or 2
            if entry.cookie.is_start() {
                report.push(
                    "K08",
                    format!(
                        "read_dir({}) emitted reserved cookie {}",
                        dir.get(),
                        entry.cookie.get()
                    ),
                );
            }
            if !seen_cookies.insert(entry.cookie) {
                report.push(
                    "K08",
                    format!(
                        "read_dir({}) emitted duplicate cookie {}",
                        dir.get(),
                        entry.cookie.get()
                    ),
                );
                cookie_loop = true;
            }

            // K11: with_attrs = false -> attr must be None
            if entry.attr.is_some() {
                report.push(
                    "K11",
                    format!(
                        "read_dir({}, with_attrs=false) returned Some(attr) for {:?}",
                        dir.get(),
                        entry.name
                    ),
                );
            }

            all_known_ids.insert(entry.id);
            big_entries.push((EntryKey::from_entry(entry), page.verifier));
        }

        if page.eof || cookie_loop {
            break;
        }

        let Some(last) = page.entries.last() else {
            break;
        };
        if !used_cursors.insert(last.cookie) {
            report.push(
                "K08",
                format!(
                    "read_dir({}) cursor cookie {} repeated across pages",
                    dir.get(),
                    last.cookie.get()
                ),
            );
            listing_ok = false;
            break;
        }
        cursor = DirCursor::new(last.cookie, page.verifier);
    }

    let expected_keys: Vec<EntryKey> = big_entries.iter().map(|(k, _)| k.clone()).collect();

    // K09: page size 1 matches big_page, eof set on last entry page, and suffix resume matches.
    if listing_ok {
        let one_max_pages = big_entries.len().saturating_add(4);
        match list_bounded(fs, caller, dir, DirCursor::START, 1, false, one_max_pages).await {
            Ok((one_entries, last_had_eof)) => {
                let one_keys: Vec<EntryKey> = one_entries
                    .iter()
                    .map(|(e, _)| EntryKey::from_entry(e))
                    .collect();
                if one_keys != expected_keys {
                    report.push(
                        "K09",
                        format!(
                            "read_dir({}) page size 1 returned {} entries, differs from big-page listing ({})",
                            dir.get(),
                            one_keys.len(),
                            expected_keys.len()
                        ),
                    );
                }
                if !one_keys.is_empty() && !last_had_eof {
                    report.push(
                        "K09",
                        format!(
                            "read_dir({}) did not set eof=true on the page containing the last entry",
                            dir.get()
                        ),
                    );
                }
            }
            Err((_, detail)) => {
                report.push(
                    "K09",
                    format!("read_dir({}) page size 1 failed: {detail}", dir.get()),
                );
            }
        }

        // Resume from emitted cookies (all for <= 64 entries, bounded sample for huge dirs).
        let len = big_entries.len();
        let mut indices: Vec<usize> = Vec::new();
        if len <= 64 {
            indices.extend(0..len);
        } else {
            indices.extend(0..8);
            let mid = len / 2;
            indices.extend(mid.saturating_sub(2)..(mid + 2).min(len));
            indices.extend(len.saturating_sub(8)..len);
            indices.sort_unstable();
            indices.dedup();
        }

        // A valid backend may clamp continuation or `with_attrs` pages to 1 entry
        // per page even when the initial listing returned all entries on one page.
        let suffix_page_cap = big_entries.len().max(pages_read).saturating_add(4);
        for idx in indices {
            let (ref key, verifier) = big_entries[idx];
            let resume_cursor = DirCursor::new(key.cookie, verifier);
            match list_bounded(
                fs,
                caller,
                dir,
                resume_cursor,
                big_page,
                false,
                suffix_page_cap,
            )
            .await
            {
                Ok((suffix, _)) => {
                    let suffix_keys: Vec<EntryKey> = suffix
                        .iter()
                        .map(|(e, _)| EntryKey::from_entry(e))
                        .collect();
                    if suffix_keys != expected_keys[idx + 1..] {
                        report.push(
                            "K09",
                            format!(
                                "read_dir({}) resume from cookie {} returned wrong suffix (got {}, expected {})",
                                dir.get(),
                                key.cookie.get(),
                                suffix_keys.len(),
                                expected_keys.len() - (idx + 1)
                            ),
                        );
                        break;
                    }
                }
                Err((_, detail)) => {
                    report.push(
                        "K09",
                        format!(
                            "read_dir({}) resume from cookie {} failed: {detail}",
                            dir.get(),
                            key.cookie.get()
                        ),
                    );
                    break;
                }
            }
        }

        // K10: START with random verifier, DOT, and DOT_DOT all list from the first entry.
        let start_cursors = [
            DirCursor::new(Cookie::START, 0xDEAD_BEEF_CAFE_BABE),
            DirCursor::new(Cookie::DOT, 0),
            DirCursor::new(Cookie::DOT_DOT, 0x1234_5678_9ABC_DEF0),
        ];
        for sc in start_cursors {
            match list_bounded(fs, caller, dir, sc, big_page, false, suffix_page_cap).await {
                Ok((entries, _)) => {
                    let keys: Vec<EntryKey> = entries
                        .iter()
                        .map(|(e, _)| EntryKey::from_entry(e))
                        .collect();
                    if keys != expected_keys {
                        report.push(
                            "K10",
                            format!(
                                "read_dir({}) with start cursor ({}, {}) differed from START listing",
                                dir.get(),
                                sc.cookie.get(),
                                sc.verifier
                            ),
                        );
                    }
                }
                Err((_, detail)) => {
                    report.push(
                        "K10",
                        format!(
                            "read_dir({}) with start cursor ({}, {}) failed: {detail}",
                            dir.get(),
                            sc.cookie.get(),
                            sc.verifier
                        ),
                    );
                }
            }
        }

        // K11: with_attrs = true -> Some(attr) must match entry id/kind and getattr.
        match list_bounded(
            fs,
            caller,
            dir,
            DirCursor::START,
            big_page,
            true,
            suffix_page_cap,
        )
        .await
        {
            Ok((attr_entries, _)) => {
                for (i, (entry, _)) in attr_entries.into_iter().enumerate() {
                    if let Some(attr) = entry.attr {
                        if attr.id != entry.id || attr.kind != entry.kind {
                            report.push(
                                "K11",
                                format!(
                                    "read_dir({}, with_attrs=true) attr mismatch for {:?}",
                                    dir.get(),
                                    entry.name
                                ),
                            );
                        } else if i < 64 {
                            match fs.getattr(caller, entry.id).await {
                                Ok(g) => {
                                    if attr.id != g.id
                                        || attr.kind != g.kind
                                        || attr.size != g.size
                                        || attr.generation != g.generation
                                    {
                                        report.push(
                                            "K11",
                                            format!(
                                                "read_dir({}, with_attrs=true) attr disagrees with getattr for {}",
                                                dir.get(),
                                                entry.id.get()
                                            ),
                                        );
                                    }
                                }
                                Err(e) => report.push(
                                    "K11",
                                    format!(
                                        "getattr({}) during K11 check failed: {e}",
                                        entry.id.get()
                                    ),
                                ),
                            }
                        } else if with_attrs_cache.len() < max_nodes {
                            with_attrs_cache.insert(entry.id, attr);
                        }
                    }
                }
            }
            Err((_, detail)) => {
                report.push(
                    "K11",
                    format!("read_dir({}, with_attrs=true) failed: {detail}", dir.get()),
                );
            }
        }
    }

    // K12: lookup(dir, entry.name) returns entry.id and entry.kind.
    for (entry, _) in &big_entries {
        if let Ok(valid_name) = Name::new(&entry.name, limits) {
            match fs.lookup(caller, dir, valid_name).await {
                Ok(attr) => {
                    if attr.id != entry.id || attr.kind != entry.kind {
                        report.push(
                            "K12",
                            format!(
                                "lookup({}, {:?}) returned ({}, {:?}), expected ({}, {:?})",
                                dir.get(),
                                entry.name,
                                attr.id.get(),
                                attr.kind,
                                entry.id.get(),
                                entry.kind
                            ),
                        );
                    }
                }
                Err(e) => {
                    report.push(
                        "K12",
                        format!("lookup({}, {:?}) failed: {e}", dir.get(), entry.name),
                    );
                }
            }
        }
    }

    // K14: lookup of absent name -> NotFound.
    if let Some(absent) = listing_ok
        .then(|| find_absent_name(&seen_names, limits, info))
        .flatten()
    {
        if let Ok(absent_name) = Name::new(&absent, limits) {
            match fs.lookup(caller, dir, absent_name).await {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                other => report.push(
                    "K14",
                    format!(
                        "lookup({}, absent {:?}) expected NotFound, got {other:?}",
                        dir.get(),
                        absent
                    ),
                ),
            }
        }
    }

    // Enqueue children for BFS walk (bounded by max_nodes, K22).
    for (entry, _) in &big_entries {
        if seen.len() >= max_nodes {
            break;
        }
        if seen.insert(entry.id) {
            let parent_hint = if entry.kind == NodeKind::Dir {
                Some(dir)
            } else {
                None
            };
            queue.push_back((entry.id, parent_hint));
        }
    }
}

async fn check_stale_probe<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    limits: &Limits,
    all_known_ids: &HashSet<NodeId>,
    report: &mut Report,
) {
    let mut candidate = u64::MAX;
    let stale_id = loop {
        if let Some(id) = NodeId::new(candidate) {
            if !all_known_ids.contains(&id) {
                break id;
            }
        }
        if candidate <= 1 {
            return;
        }
        candidate -= 1;
    };

    let check_is_stale = |report: &mut Report, op: &str, res_kind: Option<ErrorKind>| {
        if res_kind != Some(ErrorKind::Stale) {
            report.push(
                "K21",
                format!("{op}({}) expected Stale, got {res_kind:?}", stale_id.get()),
            );
        }
    };

    check_is_stale(
        report,
        "getattr",
        fs.getattr(caller, stale_id).await.err().map(|e| e.kind()),
    );
    if let Some(p) = probe_name(limits) {
        check_is_stale(
            report,
            "lookup",
            fs.lookup(caller, stale_id, p).await.err().map(|e| e.kind()),
        );
    }
    check_is_stale(
        report,
        "parent",
        fs.parent(caller, stale_id).await.err().map(|e| e.kind()),
    );
    check_is_stale(
        report,
        "access",
        fs.access(caller, stale_id, Access::READ)
            .await
            .err()
            .map(|e| e.kind()),
    );
    let mut buf = [0u8; 8];
    check_is_stale(
        report,
        "read",
        fs.read(caller, stale_id, 0, &mut buf)
            .await
            .err()
            .map(|e| e.kind()),
    );
    check_is_stale(
        report,
        "read_dir",
        fs.read_dir(caller, stale_id, DirCursor::START, 1, false)
            .await
            .err()
            .map(|e| e.kind()),
    );
    check_is_stale(
        report,
        "read_link",
        fs.read_link(caller, stale_id).await.err().map(|e| e.kind()),
    );
    check_is_stale(
        report,
        "statfs",
        fs.statfs(caller, stale_id).await.err().map(|e| e.kind()),
    );
}

// A directory can have many more pages than the requested BFS sample.
fn directory_page_budget(max_nodes: usize) -> usize {
    max_nodes.saturating_mul(2).max(16_384)
}

/// Walks the filesystem breadth-first from `fs.root()` (visiting at most
/// `max_nodes` nodes) and verifies every [`Filesystem`] contract (`K01`–`K22`).
///
/// The checker never panics on a misbehaving backend, bounds all loops, and
/// records unexpected errors as [`Violation`] entries in the returned [`Report`].
/// After `max(16_384, 2 * max_nodes)` directory pages it checks only the
/// observed prefix and skips comparisons requiring a complete listing.
pub async fn check<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    limits: &Limits,
    max_nodes: usize,
) -> Report {
    let mut report = Report::default();

    // K01: info() and root() stability and positive limits.
    let info1 = fs.info();
    let info2 = fs.info();
    if info1 != info2 {
        report.push("K01", "info() returned different values on repeated calls");
    }
    if info1.max_read < 1 {
        report.push("K01", "info().max_read must be >= 1");
    }
    if info1.max_name_len < 1 {
        report.push("K01", "info().max_name_len must be >= 1");
    }
    let root = fs.root();
    if fs.root() != root {
        report.push("K01", "root() returned different values on repeated calls");
    }

    // K02: getattr(root) succeeds, kind == Dir, id == root.
    match fs.getattr(caller, root).await {
        Ok(attr) => {
            if attr.kind != NodeKind::Dir {
                report.push(
                    "K02",
                    format!("getattr(root) kind was {:?}, expected Dir", attr.kind),
                );
            }
            if attr.id != root {
                report.push(
                    "K02",
                    format!(
                        "getattr(root).id was {}, expected {}",
                        attr.id.get(),
                        root.get()
                    ),
                );
            }
        }
        Err(e) => report.push("K02", format!("getattr(root) failed: {e}")),
    }

    // K03: parent(root) returns root's id.
    match fs.parent(caller, root).await {
        Ok(attr) => {
            if attr.id != root {
                report.push(
                    "K03",
                    format!(
                        "parent(root).id was {}, expected {}",
                        attr.id.get(),
                        root.get()
                    ),
                );
            }
        }
        Err(e) => report.push("K03", format!("parent(root) failed: {e}")),
    }

    // K20: statfs(root) succeeds.
    if let Err(e) = fs.statfs(caller, root).await {
        report.push("K20", format!("statfs(root) failed: {e}"));
    }

    // Prepare one shared oversized buffer for K17 (capped to avoid OOM on bogus info().max_read).
    let oversized_len = (info1.max_read as usize)
        .min(limits.max_read_len.max(1))
        .min(2 * 1024 * 1024)
        .saturating_add(64);
    let mut oversized_buf: Vec<u8> = Vec::new();

    let mut all_known_ids: HashSet<NodeId> = HashSet::new();
    all_known_ids.insert(root);

    let mut seen: HashSet<NodeId> = HashSet::new();
    let mut queue: VecDeque<(NodeId, Option<NodeId>)> = VecDeque::new();
    let mut with_attrs_cache: HashMap<NodeId, Attr> = HashMap::new();

    if max_nodes > 0 {
        seen.insert(root);
        queue.push_back((root, Some(root)));
    }

    while let Some((id, expected_parent)) = queue.pop_front() {
        if report.nodes >= max_nodes {
            break;
        }
        report.nodes += 1;

        // K04: getattr stability and id match.
        let a1 = match fs.getattr(caller, id).await {
            Ok(a) => a,
            Err(e) => {
                report.push("K04", format!("getattr({}) failed: {e}", id.get()));
                check_access_rule(fs, caller, id, &mut report).await;
                continue;
            }
        };
        let a2 = match fs.getattr(caller, id).await {
            Ok(a) => a,
            Err(e) => {
                report.push("K04", format!("second getattr({}) failed: {e}", id.get()));
                a1.clone()
            }
        };
        if a1.id != id || a2.id != id {
            report.push(
                "K04",
                format!(
                    "getattr({}) returned mismatched id ({}, {})",
                    id.get(),
                    a1.id.get(),
                    a2.id.get()
                ),
            );
        }
        if !attr_core_eq(&a1, &a2) {
            report.push(
                "K04",
                format!("two getattr({}) calls disagreed on core fields", id.get()),
            );
        }

        // Cross-check deferred K11 cached attr if present.
        if let Some(cached) = with_attrs_cache.remove(&id) {
            if cached.id != a1.id
                || cached.kind != a1.kind
                || cached.size != a1.size
                || cached.generation != a1.generation
            {
                report.push(
                    "K11",
                    format!(
                        "read_dir(with_attrs=true) attr disagrees with getattr for {}",
                        id.get()
                    ),
                );
            }
        }

        // K05: perm <= 0o7777.
        if a1.perm > 0o7777 {
            report.push(
                "K05",
                format!("node {} has perm {:#o} > 0o7777", id.get(), a1.perm),
            );
        }

        // K19: access subset checks.
        check_access_rule(fs, caller, id, &mut report).await;

        match a1.kind {
            NodeKind::Dir => {
                check_directory(
                    fs,
                    caller,
                    id,
                    expected_parent,
                    root,
                    &info1,
                    limits,
                    max_nodes,
                    &mut all_known_ids,
                    &mut seen,
                    &mut queue,
                    &mut with_attrs_cache,
                    &mut report,
                )
                .await;
            }
            NodeKind::File => {
                check_non_dir_errors(fs, caller, id, limits, &mut report).await;
                check_non_symlink_read_link(fs, caller, id, &mut report).await;
                if oversized_buf.is_empty() {
                    oversized_buf.resize(oversized_len, 0);
                }
                check_file_reads(
                    fs,
                    caller,
                    id,
                    a1.size,
                    limits,
                    &mut oversized_buf,
                    &mut report,
                )
                .await;
            }
            NodeKind::Symlink => {
                check_non_dir_errors(fs, caller, id, limits, &mut report).await;

                // K18: symlink read_link checks and read -> InvalidInput.
                match fs.read_link(caller, id).await {
                    Ok(target) => {
                        if target.is_empty() {
                            report.push(
                                "K18",
                                format!("read_link({}) returned empty target", id.get()),
                            );
                        }
                        if target.contains(&0) {
                            report.push(
                                "K18",
                                format!("read_link({}) target contains NUL", id.get()),
                            );
                        }
                        if target.len() > limits.max_symlink_len {
                            report.push(
                                "K18",
                                format!(
                                    "read_link({}) target len {} exceeds max_symlink_len {}",
                                    id.get(),
                                    target.len(),
                                    limits.max_symlink_len
                                ),
                            );
                        }
                    }
                    Err(e) => report.push("K18", format!("read_link({}) failed: {e}", id.get())),
                }
                match fs.read(caller, id, 0, &mut [0u8; 16]).await {
                    Err(e) if e.kind() == ErrorKind::InvalidInput => {}
                    other => report.push(
                        "K18",
                        format!(
                            "read on symlink {} expected InvalidInput, got {other:?}",
                            id.get()
                        ),
                    ),
                }
            }
        }
    }

    // K21: Stale probe.
    check_stale_probe(fs, caller, limits, &all_known_ids, &mut report).await;

    report
}

fn poll_once_and_drop<F: Future>(fut: F) {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    let _ = fut.as_mut().poll(&mut cx);
}

#[derive(Debug, PartialEq, Eq)]
enum AttrSnap {
    Ok {
        id: NodeId,
        generation: u64,
        kind: NodeKind,
        size: u64,
        change: u64,
    },
    Err(ErrorKind),
}

impl AttrSnap {
    fn from_res(res: Result<Attr>) -> Self {
        match res {
            Ok(a) => Self::Ok {
                id: a.id,
                generation: a.generation,
                kind: a.kind,
                size: a.size,
                change: a.change,
            },
            Err(e) => Self::Err(e.kind()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReadSnap {
    Ok { res: ReadResult, bytes: Vec<u8> },
    Err(ErrorKind),
}

async fn run_read_snap<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    id: NodeId,
    buf_len: usize,
) -> ReadSnap {
    let mut buf = vec![0u8; buf_len];
    match fs.read(caller, id, 0, &mut buf).await {
        Ok(res) => {
            let take = res.len.min(buf.len());
            ReadSnap::Ok {
                res,
                bytes: buf[..take].to_vec(),
            }
        }
        Err(e) => ReadSnap::Err(e.kind()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DirSnap {
    Ok {
        entries: Vec<EntryKey>,
        eof: bool,
        verifier: u64,
    },
    Err(ErrorKind),
}

impl DirSnap {
    fn from_res(res: Result<DirPage>) -> Self {
        match res {
            Ok(p) => Self::Ok {
                entries: p.entries.iter().map(EntryKey::from_entry).collect(),
                eof: p.eof,
                verifier: p.verifier,
            },
            Err(e) => Self::Err(e.kind()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LinkSnap {
    Ok(Vec<u8>),
    Err(ErrorKind),
}

impl LinkSnap {
    fn from_res(res: Result<Vec<u8>>) -> Self {
        match res {
            Ok(v) => Self::Ok(v),
            Err(e) => Self::Err(e.kind()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AccessSnap {
    Ok(Access),
    Err(ErrorKind),
}

impl AccessSnap {
    fn from_res(res: Result<Access>) -> Self {
        match res {
            Ok(a) => Self::Ok(a),
            Err(e) => Self::Err(e.kind()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StatfsSnap {
    Ok(FsStat),
    Err(ErrorKind),
}

impl StatfsSnap {
    fn from_res(res: Result<FsStat>) -> Self {
        match res {
            Ok(s) => Self::Ok(s),
            Err(e) => Self::Err(e.kind()),
        }
    }
}

/// Verifies cancellation safety (`KC1`–`KC2`) across every operation on up to
/// `max_nodes` visited nodes, then runs [`check`].
///
/// For each operation, drops the future unpolled and polls it once with
/// [`std::task::Waker::noop`] before dropping it, confirming that running the
/// operation to completion afterwards matches the baseline result.
pub async fn check_cancellation<F: Filesystem + ?Sized>(
    fs: &F,
    caller: &Caller,
    limits: &Limits,
    max_nodes: usize,
) -> Report {
    let mut report = Report::default();

    // Collect up to max_nodes nodes breadth-first.
    let root = fs.root();
    let mut seen: HashSet<NodeId> = HashSet::new();
    let mut queue: VecDeque<NodeId> = VecDeque::new();
    let mut nodes: Vec<(NodeId, Option<Vec<u8>>)> = Vec::new();
    let page_cap = limits.max_dir_entries.max(1);

    if max_nodes > 0 {
        seen.insert(root);
        queue.push_back(root);
    }

    while let Some(id) = queue.pop_front() {
        if nodes.len() >= max_nodes {
            break;
        }
        let mut first_child_name: Option<Vec<u8>> = None;
        if let Ok(attr) = fs.getattr(caller, id).await {
            if attr.kind == NodeKind::Dir {
                let mut cursor = DirCursor::START;
                let mut cursors = HashSet::new();
                for _ in 0..directory_page_budget(max_nodes) {
                    let page = match fs.read_dir(caller, id, cursor, page_cap, false).await {
                        Ok(page) => page,
                        Err(_) => break, // The subsequent check reports K06.
                    };
                    for e in &page.entries {
                        if first_child_name.is_none() && Name::new(&e.name, limits).is_ok() {
                            first_child_name = Some(e.name.clone());
                        }
                        if seen.len() < max_nodes && seen.insert(e.id) {
                            queue.push_back(e.id);
                        }
                        if seen.len() == max_nodes {
                            break;
                        }
                    }
                    let Some(last) = page.entries.last() else {
                        break;
                    };
                    if page.eof || seen.len() == max_nodes || !cursors.insert(last.cookie) {
                        break;
                    }
                    cursor = DirCursor::new(last.cookie, page.verifier);
                }
            }
        }
        nodes.push((id, first_child_name));
    }

    let fallback_probe = probe_name(limits).map(|n| n.as_bytes().to_vec());
    let read_len = 64usize.min(limits.max_read_len.max(1));

    struct NodeBaseline {
        id: NodeId,
        lookup_bytes: Option<Vec<u8>>,
        getattr: AttrSnap,
        lookup: Option<AttrSnap>,
        parent: AttrSnap,
        read: ReadSnap,
        read_dir: DirSnap,
        access: AccessSnap,
        read_link: LinkSnap,
        statfs: StatfsSnap,
    }

    // Record clean baselines for all visited nodes before any future is dropped.
    report.nodes = nodes.len();
    let mut baselines: Vec<NodeBaseline> = Vec::with_capacity(nodes.len());
    for (id, child_name) in nodes {
        let lookup_bytes = child_name.or_else(|| fallback_probe.clone());
        let lookup = if let Some(ref bytes) = lookup_bytes {
            if let Ok(lname) = Name::new(bytes, limits) {
                Some(AttrSnap::from_res(fs.lookup(caller, id, lname).await))
            } else {
                None
            }
        } else {
            None
        };
        baselines.push(NodeBaseline {
            id,
            lookup_bytes,
            getattr: AttrSnap::from_res(fs.getattr(caller, id).await),
            lookup,
            parent: AttrSnap::from_res(fs.parent(caller, id).await),
            read: run_read_snap(fs, caller, id, read_len).await,
            read_dir: DirSnap::from_res(
                fs.read_dir(caller, id, DirCursor::START, page_cap, false)
                    .await,
            ),
            access: AccessSnap::from_res(fs.access(caller, id, Access::all()).await),
            read_link: LinkSnap::from_res(fs.read_link(caller, id).await),
            statfs: StatfsSnap::from_res(fs.statfs(caller, id).await),
        });
    }

    // KC1: drop every operation's future unpolled, then verify against clean baselines.
    for b in &baselines {
        let id = b.id;
        drop(fs.getattr(caller, id));
        if let Some(ref bytes) = b.lookup_bytes {
            if let Ok(lname) = Name::new(bytes, limits) {
                drop(fs.lookup(caller, id, lname));
            }
        }
        drop(fs.parent(caller, id));
        {
            let mut tmp = vec![0u8; read_len];
            drop(fs.read(caller, id, 0, &mut tmp));
        }
        drop(fs.read_dir(caller, id, DirCursor::START, page_cap, false));
        drop(fs.access(caller, id, Access::all()));
        drop(fs.read_link(caller, id));
        drop(fs.statfs(caller, id));
    }

    for b in &baselines {
        let id = b.id;
        if AttrSnap::from_res(fs.getattr(caller, id).await) != b.getattr {
            report.push(
                "KC1",
                format!("getattr({}) changed after unpolled drop", id.get()),
            );
        }
        if let (Some(ref bytes), Some(ref expected)) = (&b.lookup_bytes, &b.lookup) {
            if let Ok(lname) = Name::new(bytes, limits) {
                if AttrSnap::from_res(fs.lookup(caller, id, lname).await) != *expected {
                    report.push(
                        "KC1",
                        format!("lookup({}) changed after unpolled drop", id.get()),
                    );
                }
            }
        }
        if AttrSnap::from_res(fs.parent(caller, id).await) != b.parent {
            report.push(
                "KC1",
                format!("parent({}) changed after unpolled drop", id.get()),
            );
        }
        if run_read_snap(fs, caller, id, read_len).await != b.read {
            report.push(
                "KC1",
                format!("read({}) changed after unpolled drop", id.get()),
            );
        }
        if DirSnap::from_res(
            fs.read_dir(caller, id, DirCursor::START, page_cap, false)
                .await,
        ) != b.read_dir
        {
            report.push(
                "KC1",
                format!("read_dir({}) changed after unpolled drop", id.get()),
            );
        }
        if AccessSnap::from_res(fs.access(caller, id, Access::all()).await) != b.access {
            report.push(
                "KC1",
                format!("access({}) changed after unpolled drop", id.get()),
            );
        }
        if LinkSnap::from_res(fs.read_link(caller, id).await) != b.read_link {
            report.push(
                "KC1",
                format!("read_link({}) changed after unpolled drop", id.get()),
            );
        }
        if StatfsSnap::from_res(fs.statfs(caller, id).await) != b.statfs {
            report.push(
                "KC1",
                format!("statfs({}) changed after unpolled drop", id.get()),
            );
        }
    }

    // KC2: poll every operation's future once with Waker::noop() and drop, then verify.
    for b in &baselines {
        let id = b.id;
        poll_once_and_drop(fs.getattr(caller, id));
        if let Some(ref bytes) = b.lookup_bytes {
            if let Ok(lname) = Name::new(bytes, limits) {
                poll_once_and_drop(fs.lookup(caller, id, lname));
            }
        }
        poll_once_and_drop(fs.parent(caller, id));
        {
            let mut tmp = vec![0u8; read_len];
            poll_once_and_drop(fs.read(caller, id, 0, &mut tmp));
        }
        poll_once_and_drop(fs.read_dir(caller, id, DirCursor::START, page_cap, false));
        poll_once_and_drop(fs.access(caller, id, Access::all()));
        poll_once_and_drop(fs.read_link(caller, id));
        poll_once_and_drop(fs.statfs(caller, id));
    }

    for b in &baselines {
        let id = b.id;
        if AttrSnap::from_res(fs.getattr(caller, id).await) != b.getattr {
            report.push(
                "KC2",
                format!("getattr({}) changed after poll-once drop", id.get()),
            );
        }
        if let (Some(ref bytes), Some(ref expected)) = (&b.lookup_bytes, &b.lookup) {
            if let Ok(lname) = Name::new(bytes, limits) {
                if AttrSnap::from_res(fs.lookup(caller, id, lname).await) != *expected {
                    report.push(
                        "KC2",
                        format!("lookup({}) changed after poll-once drop", id.get()),
                    );
                }
            }
        }
        if AttrSnap::from_res(fs.parent(caller, id).await) != b.parent {
            report.push(
                "KC2",
                format!("parent({}) changed after poll-once drop", id.get()),
            );
        }
        if run_read_snap(fs, caller, id, read_len).await != b.read {
            report.push(
                "KC2",
                format!("read({}) changed after poll-once drop", id.get()),
            );
        }
        if DirSnap::from_res(
            fs.read_dir(caller, id, DirCursor::START, page_cap, false)
                .await,
        ) != b.read_dir
        {
            report.push(
                "KC2",
                format!("read_dir({}) changed after poll-once drop", id.get()),
            );
        }
        if AccessSnap::from_res(fs.access(caller, id, Access::all()).await) != b.access {
            report.push(
                "KC2",
                format!("access({}) changed after poll-once drop", id.get()),
            );
        }
        if LinkSnap::from_res(fs.read_link(caller, id).await) != b.read_link {
            report.push(
                "KC2",
                format!("read_link({}) changed after poll-once drop", id.get()),
            );
        }
        if StatfsSnap::from_res(fs.statfs(caller, id).await) != b.statfs {
            report.push(
                "KC2",
                format!("statfs({}) changed after poll-once drop", id.get()),
            );
        }
    }

    let check_report = check(fs, caller, limits, max_nodes).await;
    report.violations.extend(check_report.violations);
    report
}
