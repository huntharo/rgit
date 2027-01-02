//! History queries borrow records from anchored, privately cached pages.
//! Consumers needing an exhaustive verdict keep the full snapshot path.
use super::pages::Pages;
use super::*;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

enum Storage {
    Snapshot(Arc<crate::fsx::Snapshot>),
    Bytes(Box<[u8]>),
    Paged(Pages),
}

impl Storage {
    fn snapshot(&self) -> Result<&[u8], Error> {
        match self {
            Self::Snapshot(bytes) => Ok(bytes),
            Self::Bytes(bytes) => Ok(bytes),
            Self::Paged(_) => Err(Error::Malformed("verification needs a complete graph")),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Snapshot(bytes) => bytes.len(),
            Self::Bytes(bytes) => bytes.len(),
            Self::Paged(pages) => pages.len,
        }
    }

    #[inline]
    fn get_borrowed(&self, range: Range<usize>) -> Result<Option<&[u8]>, Error> {
        match self {
            Self::Snapshot(bytes) => Ok(Some(
                bytes
                    .get(range)
                    .ok_or(Error::Malformed("commit-graph range"))?,
            )),
            Self::Bytes(bytes) => Ok(Some(
                bytes
                    .get(range)
                    .ok_or(Error::Malformed("commit-graph range"))?,
            )),
            Self::Paged(pages) => pages.get_promoted(range),
        }
    }

    #[inline]
    fn get(&self, range: Range<usize>) -> Result<Cow<'_, [u8]>, Error> {
        match self {
            Self::Snapshot(bytes) => bytes
                .get(range)
                .map(Cow::Borrowed)
                .ok_or(Error::Malformed("commit-graph range")),
            Self::Bytes(bytes) => bytes
                .get(range)
                .map(Cow::Borrowed)
                .ok_or(Error::Malformed("commit-graph range")),
            Self::Paged(pages) => pages.get(range),
        }
    }

    #[inline]
    fn read_small(&self, at: usize, buf: &mut [u8]) -> Result<(), Error> {
        let end = at
            .checked_add(buf.len())
            .ok_or(Error::Malformed("commit-graph range"))?;
        match self {
            Self::Snapshot(bytes) => {
                let slice = bytes
                    .get(at..end)
                    .ok_or(Error::Malformed("commit-graph range"))?;
                buf.copy_from_slice(slice);
                Ok(())
            }
            Self::Bytes(bytes) => {
                let slice = bytes
                    .get(at..end)
                    .ok_or(Error::Malformed("commit-graph range"))?;
                buf.copy_from_slice(slice);
                Ok(())
            }
            Self::Paged(pages) => {
                if let Some(slice) = pages.get_promoted(at..end)? {
                    buf.copy_from_slice(slice);
                    return Ok(());
                }
                // On demand-paged graphs (>= 512 KiB), avoid allocating 1 KiB
                // pages and 256 KiB groups for sparse row reads before chunk
                // promotion; issue one tiny stack `pread64` directly.
                if pages.len >= 512 * 1024 && pages.read_uncached(at, buf)? {
                    return Ok(());
                }
                buf.copy_from_slice(&pages.get(at..end)?);
                Ok(())
            }
        }
    }

    #[inline]
    fn read_fixed<const N: usize>(&self, at: usize) -> Result<[u8; N], Error> {
        let mut buf = [0u8; N];
        self.read_small(at, &mut buf)?;
        Ok(buf)
    }

    #[inline]
    fn word(&self, at: usize) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.read_fixed::<4>(at)?))
    }
}

use rgit_kernel::commit_graph::{
    checked_layer_end, clamp_level, direct_parent, index_high, select_offset,
};

/// An empty graph file is a truncated graph. Like any other damage it
/// selects the object walk; it is not an I/O failure.
fn snapshot(objects: &Anchor, path: &[u8]) -> Result<Option<crate::fsx::Snapshot>, Error> {
    match objects.snapshot(path) {
        Err(crate::Error::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
            Err(Error::Malformed("empty commit-graph file"))
        }
        other => Ok(other?),
    }
}

/// Run `work` on consecutive ranges of `rows`, on several threads when there
/// are many. Results are in row order.
fn in_order<R: Send, T: Send>(
    rows: &mut [R],
    work: impl Fn(usize, &mut [R]) -> Result<T, Error> + Sync,
) -> Vec<Result<T, Error>> {
    const ROWS: usize = 32 * 1024;
    const WORKERS: usize = 4;
    let size = rows.len().div_ceil(WORKERS).max(ROWS);
    if rows.len() <= size {
        return vec![work(0, rows)];
    }
    let work = &work;
    std::thread::scope(|scope| {
        let tasks: Vec<_> = rows
            .chunks_mut(size)
            .enumerate()
            .map(|(n, chunk)| scope.spawn(move || work(n * size, chunk)))
            .collect();
        tasks
            .into_iter()
            .map(|task| {
                task.join()
                    .unwrap_or(Err(Error::Malformed("commit-graph check failed")))
            })
            .collect()
    })
}

#[derive(Default)]
pub(crate) struct WalkGraph {
    layers: Vec<WalkLayer>,
    alternate: Option<Anchor>,
    uses_v2: bool,
    // Some consumers need infallible position callbacks (e.g. sorting).
    // Retain their first fault and discard the entire speculative result.
    fault: Mutex<Option<Error>>,
    damaged: AtomicBool,
    checked: Vec<OnceLock<Box<[AtomicU64; WORDS]>>>,
    rank_count: AtomicU64,
}

const CDAT_CACHE_SLOTS: usize = 2048;

/// Tiny direct-mapped cache of 16-byte `CDAT` suffixes `(parents + level +
/// time)` and 4-byte `GDA2` offsets used on large unpromoted paged graphs so
/// consecutive parent validation, admission, and bloom-decision reads of the
/// same commit issue one `pread64` instead of four.
struct CdatRowCache {
    entries: Box<[(u32, [u8; 16]); CDAT_CACHE_SLOTS]>,
    gda2: Box<[(u32, u32); CDAT_CACHE_SLOTS]>,
}

impl CdatRowCache {
    fn new() -> Self {
        Self {
            entries: Box::new([(u32::MAX, [0u8; 16]); CDAT_CACHE_SLOTS]),
            gda2: Box::new([(u32::MAX, 0); CDAT_CACHE_SLOTS]),
        }
    }

    #[inline]
    fn get(&self, row: u32) -> Option<[u8; 16]> {
        let (key, val) = self.entries[(row as usize) & (CDAT_CACHE_SLOTS - 1)];
        (key == row).then_some(val)
    }

    #[inline]
    fn put(&mut self, row: u32, val: [u8; 16]) {
        self.entries[(row as usize) & (CDAT_CACHE_SLOTS - 1)] = (row, val);
    }

    #[inline]
    fn get_gda2(&self, row: u32) -> Option<u32> {
        let (key, val) = self.gda2[(row as usize) & (CDAT_CACHE_SLOTS - 1)];
        (key == row).then_some(val)
    }

    #[inline]
    fn put_gda2(&mut self, row: u32, val: u32) {
        self.gda2[(row as usize) & (CDAT_CACHE_SLOTS - 1)] = (row, val);
    }
}

struct WalkLayer {
    raw: Storage,
    cdat_cache: Option<Mutex<CdatRowCache>>,
    lazy_bucket: bool,
    hash: HashKind,
    checksum: Oid,
    start: usize,
    end: usize,
    fanout: Box<[u32; 256]>,
    names: usize,
    data: usize,
    offsets: Option<usize>,
    wide: Range<usize>,
    extra: Range<usize>,
    octopus: std::collections::HashMap<usize, Vec<u32>>,
    /// Keys of the requested paths, when this layer can answer for them.
    probe: Option<PathProbe>,
    /// `BIDX` and `BDAT`, kept so a deferred check can replay them.
    bloom: (Option<Range<usize>>, Option<Range<usize>>),
}

/// Positive paths prepared for this layer's Bloom filters.
struct PathProbe {
    index: usize,
    filters: usize,
    limit: usize,
    hashes: u32,
    keys: Vec<PathKey>,
    common_directory: Option<(u32, u32)>,
}

fn common_directory(paths: &[&[u8]]) -> Option<(u32, u32)> {
    let [first, rest @ ..] = paths else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    let end = first.iter().position(|&b| b == b'/')?;
    let prefix = &first[..=end];
    rest.iter()
        .all(|path| path.starts_with(prefix))
        .then(|| bloom_hashes(&first[..end]))
}

struct PathKey {
    full: (u32, u32),
    directory: Option<(u32, u32)>,
}

impl PathKey {
    fn new(path: &[u8]) -> Self {
        // A changed path also marks each enclosing directory. One extra
        // probe on a positive result filters false hits without hashing
        // every prefix of an arbitrarily deep path.
        Self {
            full: bloom_hashes(path),
            directory: path
                .iter()
                .rposition(|&b| b == b'/')
                .map(|i| bloom_hashes(&path[..i])),
        }
    }
}

/// Ordinary commits need at most two words on the stack.
pub(crate) enum Parents<'a> {
    Pair([u32; 2], usize),
    Many(&'a [u32]),
    Octopus(Vec<u32>),
}

impl std::ops::Deref for Parents<'_> {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        match self {
            Self::Pair(pair, n) => &pair[..*n],
            Self::Many(slice) => slice,
            Self::Octopus(list) => list,
        }
    }
}

fn be(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn index(value: u32) -> usize {
    let mut bytes = value.to_be_bytes();
    bytes[0] = index_high(bytes[0]);
    u32::from_be_bytes(bytes) as usize
}

impl WalkLayer {
    fn names(&self) -> Result<&[u8], Error> {
        Ok(&self.raw.snapshot()?[self.names..][..(self.end - self.start) * self.hash.byte_len()])
    }

    fn id(&self, row: usize) -> Result<Oid, Error> {
        let width = self.hash.byte_len();
        let at = self.names + row * width;
        let mut buf = [0u8; 32];
        let slice = &mut buf[..width];
        self.raw.read_small(at, slice)?;
        let id = Oid::from_bytes(self.hash, slice)?;
        let bucket = id.as_bytes()[0] as usize;
        if self.lazy_bucket
            && (row >= self.fanout[bucket] as usize
                || bucket > 0 && row < self.fanout[bucket - 1] as usize)
        {
            return Err(Error::Malformed("commit-graph OIDL bucket"));
        }
        Ok(id)
    }

    fn position(&self, id: Oid) -> Result<Option<u32>, Error> {
        if self.hash != id.kind() {
            return Ok(None);
        }
        let bucket = id.as_bytes()[0] as usize;
        let mut hi = self.fanout[bucket] as usize;
        let mut lo = if bucket == 0 {
            0
        } else {
            self.fanout[bucket - 1] as usize
        };
        if lo == hi {
            return Ok(None);
        }
        // The search interval already proves bucket membership. Compare
        // names in place and check the first byte instead of reconstructing
        // an OID and re-reading two fanout words at every binary-search step.
        let width = self.hash.byte_len();
        let target = id.as_bytes();
        // On a demand-paged large layer, interpolate the expected slot from
        // the next 4 bytes of the uniformly distributed hash and read one
        // small stack window (zero heap/group allocations or 256 KiB group
        // promotions). Falls back cleanly to exact binary search on skewed
        // buckets or already-cached ranges.
        if let Storage::Paged(pages) = &self.raw
            && hi - lo > 32
        {
            let frac = u64::from(u32::from_be_bytes([
                target[1], target[2], target[3], target[4],
            ]));
            let span = (hi - lo) as u64;
            let guess = lo + ((frac * span) >> 32).min(span - 1) as usize;
            const HALF_ROWS: usize = 128; // <= 256 * 32 = 8 KiB on stack
            let w_lo = guess.saturating_sub(HALF_ROWS).max(lo);
            let w_hi = (guess + HALF_ROWS).min(hi);
            let byte_start = self.names + w_lo * width;
            let byte_len = (w_hi - w_lo) * width;
            let mut stack = [0u8; HALF_ROWS * 2 * 32];
            let buf = &mut stack[..byte_len];
            if pages.read_uncached(byte_start, buf)? {
                let first = &buf[..width];
                let last = &buf[byte_len - width..byte_len];
                if first[0] as usize != bucket || last[0] as usize != bucket {
                    return Err(Error::Malformed("commit-graph OIDL bucket"));
                }
                if target < first {
                    hi = w_lo;
                } else if target > last {
                    lo = w_hi;
                } else {
                    let mut a = 0usize;
                    let mut b = w_hi - w_lo;
                    while a < b {
                        let m = a + (b - a) / 2;
                        let entry = &buf[m * width..(m + 1) * width];
                        if entry[0] as usize != bucket {
                            return Err(Error::Malformed("commit-graph OIDL bucket"));
                        }
                        match entry.cmp(target) {
                            std::cmp::Ordering::Less => a = m + 1,
                            std::cmp::Ordering::Greater => b = m,
                            std::cmp::Ordering::Equal => {
                                return Ok(Some((self.start + w_lo + m) as u32));
                            }
                        }
                    }
                    return Ok(None);
                }
            }
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let start = self.names + mid * width;
            let bytes = self.raw.get(start..start + width)?;
            if bytes[0] as usize != bucket {
                return Err(Error::Malformed("commit-graph OIDL bucket"));
            }
            match bytes.as_ref().cmp(target) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some((self.start + mid) as u32)),
            }
        }
        Ok(None)
    }

    fn overlaps(&self, other: &Self) -> Result<bool, Error> {
        Ok(match self.hash {
            HashKind::Sha1 => overlaps(
                self.names()?.as_chunks::<20>().0,
                other.names()?.as_chunks::<20>().0,
            ),
            HashKind::Sha256 => overlaps(
                self.names()?.as_chunks::<32>().0,
                other.names()?.as_chunks::<32>().0,
            ),
        })
    }

    fn verify_checksum(&self) -> Result<(), Error> {
        let body = &self.raw.snapshot()?[..self.raw.len() - self.hash.byte_len()];
        Graph::verify_checksum(self.hash, body, self.checksum)
    }

    fn record(&self, row: usize) -> usize {
        self.data + row * (self.hash.byte_len() + 16) + self.hash.byte_len()
    }

    #[inline]
    fn read_cdat_suffix(&self, row: usize) -> Result<[u8; 16], Error> {
        let at = self.record(row);
        if let Storage::Paged(pages) = &self.raw {
            if let Some(slice) = pages.get_promoted(at..at + 16)? {
                let mut rec = [0u8; 16];
                rec.copy_from_slice(slice);
                return Ok(rec);
            }
            if let Some(cache) = &self.cdat_cache {
                let key = row as u32;
                if let Ok(guard) = cache.lock()
                    && let Some(hit) = guard.get(key)
                {
                    return Ok(hit);
                }
                let rec = self.raw.read_fixed::<16>(at)?;
                if let Ok(mut guard) = cache.lock() {
                    guard.put(key, rec);
                }
                return Ok(rec);
            }
        }
        self.raw.read_fixed::<16>(at)
    }

    fn parents(&self, row: usize) -> Result<Parents<'_>, Error> {
        let pair = self.read_cdat_suffix(row)?;
        let a = be(&pair, 0);
        let b = be(&pair, 4);
        if a == NONE && b != NONE {
            return Err(Error::Malformed("commit-graph parent order"));
        }
        if a != NONE && (!direct_parent(pair[0]) || a as usize >= self.end)
            || b != NONE && b & EDGE == 0 && b as usize >= self.end
        {
            return Err(Error::Malformed("commit-graph parent position"));
        }
        if b & EDGE == 0 {
            return Ok(Parents::Pair(
                [a, b],
                usize::from(a != NONE) + usize::from(b != NONE),
            ));
        }
        if let Some(list) = self.octopus.get(&row) {
            return Ok(Parents::Many(list));
        }
        let mut pos = index(b);
        let mut list = vec![a];
        loop {
            if pos >= self.extra.len() / 4 {
                return Err(Error::Malformed("commit-graph EDGE position"));
            }
            let edge = self.raw.word(self.extra.start + 4 * pos)?;
            if index(edge) >= self.end {
                return Err(Error::Malformed("commit-graph parent position"));
            }
            list.push(edge & !EDGE);
            if edge & EDGE != 0 {
                break;
            }
            pos += 1;
        }
        if list.len() < 3 {
            return Err(Error::Malformed("short commit-graph EDGE list"));
        }
        crate::store::bump_graph_extra_edges(list.len() - 1);
        Ok(Parents::Octopus(list))
    }

    /// Compare the stored generation data of `range` with what the parents'
    /// values in `known` imply. True when saturated levels leave a tie.
    fn check_generations(
        &self,
        range: std::ops::Range<usize>,
        known: &[(u64, u64)],
    ) -> Result<bool, Error> {
        for i in range {
            let mut level = 0;
            let mut date = 0;
            for &parent in self.parents(i)?.iter() {
                let (parent_level, parent_date) = known[parent as usize];
                level = level.max(parent_level);
                date = date.max(parent_date);
            }
            let (stored_level, stored_date) = known[self.start + i];
            if stored_level != clamp_level(level + 1, MAX_LEVEL) {
                return Err(Error::GenerationMismatch("commit-graph generation number"));
            }
            if self.offsets.is_some() {
                if corrected_date(date, self.time(i)?).ok() != Some(stored_date) {
                    return Err(Error::GenerationMismatch(
                        "commit-graph corrected commit date",
                    ));
                }
            } else if level == MAX_LEVEL {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn level(&self, row: usize) -> Result<u64, Error> {
        let rec = self.read_cdat_suffix(row)?;
        Ok(u64::from(be(&rec, 8) >> 2))
    }

    fn time(&self, row: usize) -> Result<u64, Error> {
        let rec = self.read_cdat_suffix(row)?;
        Ok((u64::from(rec[11] & 3) << 32) | u64::from(be(&rec, 12)))
    }

    fn date(&self, row: usize) -> Result<u64, Error> {
        let Some(start) = self.offsets else {
            return self.level(row);
        };
        self.corrected(start, row, self.time(row)?)
    }

    fn corrected(&self, start: usize, row: usize, time: u64) -> Result<u64, Error> {
        let value = if let Storage::Paged(pages) = &self.raw
            && pages
                .get_promoted(start + 4 * row..start + 4 * row + 4)?
                .is_none()
            && let Some(cache) = &self.cdat_cache
        {
            let key = row as u32;
            if let Ok(guard) = cache.lock()
                && let Some(hit) = guard.get_gda2(key)
            {
                hit
            } else {
                let word = self.raw.word(start + 4 * row)?;
                if let Ok(mut guard) = cache.lock() {
                    guard.put_gda2(key, word);
                }
                word
            }
        } else {
            self.raw.word(start + 4 * row)?
        };
        let overflow = if value & EDGE != 0 {
            let pos = index(value);
            if pos >= self.wide.len() / 8 {
                return Err(Error::Malformed("commit-graph GDO2 position"));
            }
            let at = self.wide.start + 8 * pos;
            wide(&self.raw.read_fixed::<8>(at)?, 0)?
        } else {
            0
        };
        time.checked_add(select_offset(value.into(), overflow))
            .ok_or(Error::GenerationMismatch(
                "commit-graph corrected commit date",
            ))
    }

    #[inline]
    fn generations(&self, row: usize, v2: bool) -> Result<(u64, u64, u64), Error> {
        let rec = self.read_cdat_suffix(row)?;
        let upper = be(&rec, 8);
        let level = u64::from(upper >> 2);
        let time = (u64::from(upper & 3) << 32) | u64::from(be(&rec, 12));
        let date = match self.offsets {
            Some(start) if v2 => self.corrected(start, row, time)?,
            _ => 0,
        };
        Ok((level, date, time))
    }

    /// Decode parents, topological level, corrected commit date and timestamp
    /// from a single 16-byte CDAT read.
    #[inline]
    fn parents_and_generations(
        &self,
        row: usize,
        v2: bool,
    ) -> Result<(Parents<'_>, u64, u64, u64), Error> {
        let rec = self.read_cdat_suffix(row)?;
        let a = be(&rec, 0);
        let b = be(&rec, 4);
        let upper = be(&rec, 8);
        let level = u64::from(upper >> 2);
        let time = (u64::from(upper & 3) << 32) | u64::from(be(&rec, 12));
        if a == NONE && b != NONE {
            return Err(Error::Malformed("commit-graph parent order"));
        }
        if a != NONE && (!direct_parent(rec[0]) || a as usize >= self.end)
            || b != NONE && b & EDGE == 0 && b as usize >= self.end
        {
            return Err(Error::Malformed("commit-graph parent position"));
        }
        let parents = if b & EDGE == 0 {
            Parents::Pair([a, b], usize::from(a != NONE) + usize::from(b != NONE))
        } else if let Some(list) = self.octopus.get(&row) {
            Parents::Many(list)
        } else {
            let mut pos = index(b);
            let mut list = vec![a];
            loop {
                if pos >= self.extra.len() / 4 {
                    return Err(Error::Malformed("commit-graph EDGE position"));
                }
                let edge = self.raw.word(self.extra.start + 4 * pos)?;
                if index(edge) >= self.end {
                    return Err(Error::Malformed("commit-graph parent position"));
                }
                list.push(edge & !EDGE);
                if edge & EDGE != 0 {
                    break;
                }
                pos += 1;
            }
            if list.len() < 3 {
                return Err(Error::Malformed("short commit-graph EDGE list"));
            }
            crate::store::bump_graph_extra_edges(list.len() - 1);
            Parents::Octopus(list)
        };
        let date = match self.offsets {
            Some(start) if v2 => self.corrected(start, row, time)?,
            _ => 0,
        };
        Ok((parents, level, date, time))
    }

    fn unchanged(&self, row: usize, active: Option<&[usize]>) -> Result<bool, Error> {
        let Some(probe) = &self.probe else {
            return Ok(false);
        };
        let (begin, end) = if row == 0 {
            let end = if let Some(slice) = self.raw.get_borrowed(probe.index..probe.index + 4)? {
                be(slice, 0) as usize
            } else {
                self.raw.word(probe.index)? as usize
            };
            (0, end)
        } else {
            let at = probe.index + 4 * row - 4;
            if let Some(slice) = self.raw.get_borrowed(at..at + 8)? {
                (be(slice, 0) as usize, be(slice, 4) as usize)
            } else {
                let bytes = self.raw.read_fixed::<8>(at)?;
                (be(&bytes, 0) as usize, be(&bytes, 4) as usize)
            }
        };
        if begin > end || end > probe.limit - probe.filters {
            return Err(Error::Malformed("commit-graph BIDX offsets"));
        }
        // Bound the copy even for a valid but unusually large spanning filter.
        let flen = end - begin;
        if flen == 0 || flen > 1024 * 1024 {
            return Ok(false);
        }
        let mut stack = [0u8; 64];
        let owned;
        let filter: &[u8] = if let Some(slice) = self
            .raw
            .get_borrowed(probe.filters + begin..probe.filters + end)?
        {
            slice
        } else if flen <= stack.len() {
            let slice = &mut stack[..flen];
            self.raw.read_small(probe.filters + begin, slice)?;
            slice
        } else {
            owned = self.raw.get(probe.filters + begin..probe.filters + end)?;
            &owned
        };
        let misses = |key| {
            #[cfg(debug_assertions)]
            if active.is_some() {
                crate::store::count_work(|work| work.active_bloom_probes += 1);
            }
            bloom_misses(filter, probe.hashes, key)
        };
        // A miss for the shared directory excludes every subset in one
        // probe. A hit still needs the individual active path checks.
        if active.is_some_and(|indices| indices.len() > 1)
            && probe.common_directory.is_some_and(misses)
        {
            return Ok(true);
        }
        let absent = |key: &PathKey| misses(key.full) || key.directory.is_some_and(misses);
        Ok(match active {
            Some(indices) => indices
                .iter()
                .all(|&i| probe.keys.get(i).is_some_and(absent)),
            None => probe.keys.iter().all(absent),
        })
    }

    fn check_edges(&mut self, extra: Range<usize>) -> Result<(), Error> {
        let mut used = BitSet::with_bits(extra.len() / 4);
        let mut consumed = 0;
        for row in 0..self.end - self.start {
            if let Parents::Octopus(list) = self.parents(row)? {
                let first = index(self.raw.word(self.record(row) + 4)?);
                for pos in first..first + list.len() - 1 {
                    if !used.insert(pos as u32) {
                        return Err(Error::Malformed("commit-graph EDGE position"));
                    }
                    consumed += 1;
                }
                self.octopus.insert(row, list);
            }
        }
        if consumed != extra.len() / 4 {
            return Err(Error::Malformed("unused commit-graph EDGE entry"));
        }
        Ok(())
    }
}

impl WalkGraph {
    /// For a bounded, unfiltered log the lazy commit heap is cheaper than
    /// opening a graph and checking its coverage for a handful of rows.
    pub(crate) fn large_base(objects: &Anchor, hash: HashKind) -> Result<bool, Error> {
        const LARGE: u64 = 1024 * 1024;
        if let Some(meta) = objects.lstat(GRAPH)? {
            return Ok(meta.len >= LARGE);
        }
        let Some(chain) = read_optional(objects, CHAIN, 128 * MAX_LAYERS)? else {
            return Ok(false);
        };
        let Some(&first) = parse_chain(hash, &chain)?.first() else {
            return Ok(false);
        };
        Ok(objects
            .lstat(&layer_path(first))?
            .is_some_and(|m| m.len >= LARGE))
    }

    pub(crate) fn load(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        Self::load_for_paths(objects, hash, &[])
    }

    /// Prepare a small set of literal positive paths. A row is `unchanged` iff
    /// every requested path misses its non-empty Bloom filter.
    pub(crate) fn load_for_paths(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
    ) -> Result<Option<Self>, Error> {
        Self::load_layers(objects, hash, paths, false)
    }

    /// [`Self::load_deferred`] for a walk limited to literal paths.
    pub(crate) fn load_deferred_for_paths(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
    ) -> Result<Option<Self>, Error> {
        match Self::load_layers(objects, hash, paths, true) {
            // The eager order checks each trailer before it decodes. Load
            // again in that order so damage under a stale trailer stays a
            // checksum failure, which selects the object walk.
            Err(_) => Self::load_layers(objects, hash, paths, false),
            loaded => loaded,
        }
    }

    fn load_layers(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        deferred: bool,
    ) -> Result<Option<Self>, Error> {
        let mut graph = Self::default();
        if let Some(raw) = snapshot(objects, GRAPH)? {
            let raw = Arc::new(raw);
            if !deferred && raw.len() >= 1024 * 1024 {
                // A short ordered query cannot hide the checksum behind
                // the walk. Start it before the first linear pass and
                // overlap *all* structural checks on the same snapshot.
                return Graph::with_checksum(hash, &raw, None, |_, _| {
                    graph.append(Arc::clone(&raw), hash, None, paths, true)?;
                    graph.uses_v2 = graph.layers[0].offsets.is_some();
                    graph.verify_layer(0)?;
                    graph.validate_generations()?;
                    Ok(Some(graph))
                });
            }
            graph.append(raw, hash, None, paths, deferred)?;
        } else if !graph.append_chain(objects, hash, paths, deferred)? {
            return Ok(None);
        }
        graph.uses_v2 = graph.layers.iter().all(|l| l.offsets.is_some());
        if !deferred {
            graph.validate_generations()?;
        }
        Ok(Some(graph))
    }

    fn append_chain(
        &mut self,
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        deferred: bool,
    ) -> Result<bool, Error> {
        let Some(chain) = read_optional(objects, CHAIN, 128 * MAX_LAYERS)? else {
            return Ok(false);
        };
        for id in parse_chain(hash, &chain)? {
            let raw = snapshot(objects, &layer_path(id))?
                .ok_or(Error::Malformed("missing commit-graph chain layer"))?;
            self.append(Arc::new(raw), hash, Some(id), paths, deferred)?;
        }
        Ok(true)
    }

    /// Decode only what makes positions, parents and IDs safe to read:
    /// header, chunk table, base links, sorted fanout and edge bounds.
    /// The answer of a query over this graph may be used only after
    /// [`Self::verify_deferred`] accepts the same snapshot.
    #[cfg(test)]
    pub(crate) fn load_deferred(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        Self::load_deferred_for_paths(objects, hash, &[])
    }

    /// Exercise the verified consumer used by blame, including its
    /// speculative callback. Ordinary history uses `with_query` instead.
    #[cfg(test)]
    pub(super) fn with_verified_walk<T>(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        walk: impl FnOnce(&Self, &AtomicBool) -> T,
    ) -> Result<Option<T>, Error> {
        Self::load_deferred_for_paths(objects, hash, paths)?
            .map(|graph| graph.verified_beside(|damaged| walk(&graph, damaged)))
            .transpose()
    }

    /// The checks `load_deferred` postponed: trailer checksums, duplicate
    /// commits across layers, Bloom layout and generation data. Together
    /// with `load_deferred` they accept exactly the graphs `load` accepts.
    /// Large layers are hashed on helper threads while this thread checks
    /// structure. A checksum failure is reported before a structural one.
    pub(crate) fn verify_deferred(&self) -> Result<(), Error> {
        const PARALLEL: usize = 1024 * 1024;
        std::thread::scope(|scope| {
            let mut inline = Vec::new();
            let mut tasks = Vec::new();
            for layer in &self.layers {
                let task = (layer.raw.len() >= PARALLEL)
                    .then(|| {
                        std::thread::Builder::new()
                            .spawn_scoped(scope, || layer.verify_checksum())
                            .ok()
                    })
                    .flatten();
                match task {
                    Some(task) => tasks.push(task),
                    None => inline.push(layer),
                }
            }
            let mut sums = inline.into_iter().try_for_each(WalkLayer::verify_checksum);
            let structure = (0..self.layers.len())
                .try_for_each(|i| self.verify_layer(i))
                .and_then(|()| self.validate_generations());
            for task in tasks {
                let sum = task
                    .join()
                    .map_err(|_| Error::Malformed("graph checksum worker failed"))?;
                sums = sums.and(sum);
            }
            sums.and(structure)
        })
    }

    /// Run `walk` over a graph from [`Self::load_deferred`] and verify the
    /// graph: beside the walk when it is large, before it otherwise. Damage
    /// outranks whatever the walk returned. The flag is set when damage is
    /// found, so that a walk which damaged edges could lead in circles can
    /// stop.
    pub(crate) fn verified_beside<T>(
        &self,
        walk: impl FnOnce(&AtomicBool) -> T,
    ) -> Result<T, Error> {
        self.check_beside(|| self.verify_deferred(), walk)
    }

    fn check_beside<T>(
        &self,
        verify: impl Fn() -> Result<(), Error> + Sync,
        walk: impl FnOnce(&AtomicBool) -> T,
    ) -> Result<T, Error> {
        const CONCURRENT: usize = 4096;
        let damaged = AtomicBool::new(false);
        if self.len() < CONCURRENT {
            verify()?;
            return Ok(walk(&damaged));
        }
        std::thread::scope(|scope| {
            let task = std::thread::Builder::new().spawn_scoped(scope, || {
                let checked = verify();
                damaged.store(checked.is_err(), Ordering::Relaxed);
                checked
            });
            let Ok(task) = task else {
                verify()?;
                return Ok(walk(&damaged));
            };
            let result = walk(&damaged);
            task.join()
                .map_err(|_| Error::Malformed("commit-graph check failed"))??;
            Ok(result)
        })
    }

    fn verify_layer(&self, i: usize) -> Result<(), Error> {
        let layer = &self.layers[i];
        for previous in &self.layers[..i] {
            if previous.overlaps(layer)? {
                return Err(Error::Malformed("duplicate commit-graph commit"));
            }
        }
        let raw = layer.raw.snapshot()?;
        let (idx, bloom) = &layer.bloom;
        verify_bloom(
            idx.clone().map(|r| &raw[r]),
            bloom.clone().map(|r| &raw[r]),
            layer.end - layer.start,
        )
    }

    fn append(
        &mut self,
        raw: Arc<crate::fsx::Snapshot>,
        hash: HashKind,
        expected: Option<Oid>,
        paths: &[&[u8]],
        deferred: bool,
    ) -> Result<(), Error> {
        if !deferred {
            let (body, checksum) = Graph::split_checksum(hash, &raw, expected)?;
            Graph::verify_checksum(hash, body, checksum)?;
        }
        self.append_storage(
            Storage::Snapshot(raw),
            hash,
            expected,
            paths,
            deferred,
            true,
        )
    }

    fn append_storage(
        &mut self,
        raw: Storage,
        hash: HashKind,
        expected: Option<Oid>,
        paths: &[&[u8]],
        deferred: bool,
        eager: bool,
    ) -> Result<(), Error> {
        let width = hash.byte_len();
        let start = self.len();
        let body = raw
            .len()
            .checked_sub(width)
            .ok_or(Error::Malformed("truncated commit-graph"))?;
        let mut trailer = [0u8; 32];
        raw.read_small(body, &mut trailer[..width])?;
        let checksum = Oid::from_bytes(hash, &trailer[..width])?;
        if expected.is_some_and(|id| id != checksum) {
            return Err(Error::Checksum("commit-graph chain layer"));
        }
        // Read header + chunk directory + OIDF in a single stack read when
        // they fit in the initial 2 KiB prefix, avoiding 3-4 startup `pread64`s
        // and sparse Group/Page allocations at offset 0.
        let prefix_len = raw.len().min(2048);
        let mut prefix = [0u8; 2048];
        raw.read_small(0, &mut prefix[..prefix_len])?;
        let header = prefix
            .get(0..8)
            .ok_or(Error::Malformed("commit-graph header"))?;
        let [b'C', b'G', b'P', b'H', 1, version, chunks, bases] = *header else {
            return Err(Error::Malformed("commit-graph header"));
        };
        if version != hash_version(hash) || bases as usize != self.layers.len() {
            return Err(Error::Malformed("commit-graph base count or hash version"));
        }
        let table_end = 8 + 12 * (chunks as usize + 1);
        let chunks = if table_end <= prefix_len {
            parse_table(&prefix[..table_end], chunks.into(), body)?
        } else {
            let table = raw.get(0..table_end)?;
            parse_table(&table, chunks.into(), body)?
        };
        let get = |id: &[u8; 4]| {
            chunks
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, r)| r.clone())
        };
        match get(b"BASE") {
            Some(range) if bases != 0 && range.len() == width * bases as usize => {
                let matches = if range.end <= prefix_len {
                    prefix[range]
                        .iter()
                        .eq(self.layers.iter().flat_map(|l| l.checksum.as_bytes()))
                } else {
                    raw.get(range)?
                        .iter()
                        .eq(self.layers.iter().flat_map(|l| l.checksum.as_bytes()))
                };
                if !matches {
                    return Err(Error::Malformed("commit-graph base layers"));
                }
            }
            None if bases == 0 => {}
            _ => return Err(Error::Malformed("commit-graph base layers")),
        }
        let names = get(b"OIDL").ok_or(Error::Malformed("missing commit-graph OIDL"))?;
        let fan = get(b"OIDF").ok_or(Error::Malformed("missing commit-graph OIDF"))?;
        let count = names.len() / width;
        let end = checked_layer_end(start as u64, count as u64) as usize;
        if count != 0 && end == 0 {
            return Err(Error::Limit("commit-graph size"));
        }
        if !names.len().is_multiple_of(width) || fan.len() != 1024 {
            return Err(Error::Malformed("commit-graph fanout"));
        }
        let fan = fan.start;
        let mut fan_buf = [0u8; 1024];
        let buckets: &[u8] = if fan + 1024 <= prefix_len {
            &prefix[fan..fan + 1024]
        } else {
            raw.read_small(fan, &mut fan_buf)?;
            &fan_buf
        };
        let mut fanout_table = Box::new([0u32; 256]);
        let mut last = 0;
        for (i, at) in (0..1024).step_by(4).enumerate() {
            let word = be(buckets, at);
            let next = word as usize;
            if next < last || next > count {
                return Err(Error::Malformed("commit-graph fanout"));
            }
            fanout_table[i] = word;
            last = next;
        }
        if last != count {
            return Err(Error::Malformed("commit-graph fanout"));
        }
        if eager && *buckets != fanout(&raw.get(names.clone())?, width)? {
            return Err(Error::Malformed("commit-graph fanout"));
        }
        let data = get(b"CDAT").ok_or(Error::Malformed("missing commit-graph CDAT"))?;
        if count.checked_mul(width + 16) != Some(data.len()) {
            return Err(Error::Malformed("commit-graph CDAT size"));
        }
        let offsets = get(b"GDA2");
        let wide = get(b"GDO2");
        if offsets.as_ref().is_some_and(|r| r.len() != 4 * count)
            || wide
                .as_ref()
                .is_some_and(|r| offsets.is_none() || r.len() % 8 != 0)
        {
            return Err(Error::Malformed("commit-graph generation data size"));
        }
        let bloom_ranges = (get(b"BIDX"), get(b"BDAT"));
        let extra = get(b"EDGE").unwrap_or_default();
        if !extra.len().is_multiple_of(4) {
            return Err(Error::Malformed("commit-graph EDGE size"));
        }
        let probe = match &bloom_ranges {
            (None, None) => None,
            (Some(i), Some(b)) if i.len() == count * 4 && b.len() >= 12 => {
                let header = raw.read_fixed::<12>(b.start)?;
                let version = be(&header, 0);
                let hashes = be(&header, 4);
                let payload = b.len() - 12;
                if !matches!(version, 1 | 2)
                    || hashes == 0
                    || be(&header, 8) == 0
                    || (if count == 0 {
                        0
                    } else {
                        raw.word(i.end - 4)? as usize
                    }) != payload
                {
                    return Err(Error::Malformed("commit-graph Bloom settings"));
                }
                let answers = !paths.is_empty()
                    && hashes <= 32
                    && (version != 1 || paths.iter().all(|p| p.is_ascii()));
                answers.then(|| PathProbe {
                    index: i.start,
                    filters: b.start + 12,
                    limit: b.end,
                    hashes,
                    common_directory: common_directory(paths),
                    keys: paths.iter().map(|path| PathKey::new(path)).collect(),
                })
            }
            _ => return Err(Error::Malformed("commit-graph Bloom chunks")),
        };
        let cdat_cache = matches!(&raw, Storage::Paged(pages) if pages.len >= 512 * 1024)
            .then(|| Mutex::new(CdatRowCache::new()));
        let mut layer = WalkLayer {
            raw,
            cdat_cache,
            lazy_bucket: !eager,
            hash,
            checksum,
            start,
            end,
            fanout: fanout_table,
            names: names.start,
            data: data.start,
            offsets: offsets.map(|r| r.start),
            wide: wide.unwrap_or_default(),
            extra: extra.clone(),
            octopus: Default::default(),
            probe,
            bloom: bloom_ranges,
        };
        if eager {
            layer.check_edges(extra)?;
        }
        self.layers.push(layer);
        if eager && (!deferred || !paths.is_empty()) {
            self.verify_layer(self.layers.len() - 1)?;
        }
        Ok(())
    }

    // A strict recurrence proves acyclicity in file order. Mixed chains
    // lacking lower dates and v1 saturation ties need iterative evaluation.
    fn validate_generations(&self) -> Result<(), Error> {
        let mut missing_dates = false;
        // Levels and dates by position. Decoding a layer in file order first
        // keeps the scattered parent lookups below to one dense table.
        let mut rows: Vec<(u64, u64)> = vec![(0, 0); self.len()];
        for layer in &self.layers {
            if layer.offsets.is_none() {
                missing_dates = true;
            } else if missing_dates {
                return self.validate_iteratively();
            }
            in_order(&mut rows[layer.start..layer.end], |first, chunk| {
                for (row, slot) in (first..).zip(chunk) {
                    *slot = (layer.level(row)?, layer.date(row)?);
                }
                Ok(())
            })
            .into_iter()
            .collect::<Result<(), _>>()?;
            let known = &rows[..layer.end];
            // Each row depends only on stored values, so ranges are
            // independent. The first finding in file order decides.
            for tied in in_order(&mut vec![(); layer.end - layer.start], |first, chunk| {
                layer.check_generations(first..first + chunk.len(), known)
            }) {
                if tied? {
                    return self.validate_iteratively();
                }
            }
        }
        Ok(())
    }

    fn validate_iteratively(&self) -> Result<(), Error> {
        let mut base = Graph::default();
        for l in &self.layers {
            let decoded = base.decode_body(
                l.hash,
                &l.raw.snapshot()?[..l.raw.len() - l.hash.byte_len()],
                l.checksum,
            )?;
            base.layers.push(decoded.layer);
            base.levels.extend(decoded.levels);
            base.corrected.extend(decoded.corrected);
        }
        Ok(())
    }

    /// Bound read-ahead to the name, parent and generation arrays of
    /// ordinary-sized graphs. Bloom data and pack indexes stay demand read.
    pub(crate) fn prepare_wide_walk(&self) {
        #[cfg(target_os = "linux")]
        if (32_768..=2_000_000).contains(&self.len()) {
            for layer in &self.layers {
                if let Storage::Paged(pages) = &layer.raw {
                    let rows = layer.end - layer.start;
                    pages.advise(layer.data..layer.data + rows * (layer.hash.byte_len() + 16));
                    if let Some(at) = layer.offsets {
                        pages.advise(at..at + rows * 4);
                    }
                    pages.advise(layer.names..layer.names + rows * layer.hash.byte_len());
                }
            }
        }
    }

    /// Eagerly promote compact `CDAT` suffixes + `GDA2` for a single-layer
    /// non-path walk that already knows it will traverse thousands of commits
    /// (e.g. `describe --match` across a release span).
    pub(crate) fn promote_wide_non_path(&self) {
        if self.layers.len() == 1
            && let Some(layer) = self.layers.first()
            && layer.probe.is_none()
            && (32_768..=2_500_000).contains(&layer.end)
            && let Storage::Paged(pages) = &layer.raw
        {
            let cdat = (
                layer.data..layer.data + layer.end * (layer.hash.byte_len() + 16),
                layer.hash.byte_len(),
            );
            let mut chunks = Vec::with_capacity(1);
            if let Some(at) = layer.offsets {
                chunks.push((0, at..at + layer.end * 4));
            }
            let _ = pages.promote_hot(Some(cdat), &chunks);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.layers.last().map_or(0, |l| l.end)
    }
    pub(crate) fn position(&self, id: Oid) -> Option<u32> {
        self.layers
            .iter()
            .rev()
            .find_map(|l| self.capture(l.position(id), None))
    }
    fn local(&self, pos: u32) -> (&WalkLayer, usize) {
        // The oldest layer typically covers almost all positions.
        if let Some(first) = self.layers.first()
            && (pos as usize) < first.end
        {
            return (first, pos as usize);
        }
        let i = self.layers.partition_point(|l| l.end <= pos as usize);
        let l = &self.layers[i];
        (l, pos as usize - l.start)
    }
    pub(crate) fn sort_by_id(&self, positions: &mut [u32]) {
        if self.layers.len() == 1 {
            positions.sort_unstable();
        } else {
            // Each layer is already in OID order. Preserve these sorted
            // runs and compare full IDs only for ties in the first word.
            let mut keys: Vec<_> = positions
                .iter()
                .map(|&pos| (be(self.id(pos).as_bytes(), 0), pos))
                .collect();
            keys.sort_by(|&(a, i), &(b, j)| a.cmp(&b).then_with(|| self.id(i).cmp(&self.id(j))));
            for (out, (_, pos)) in positions.iter_mut().zip(keys) {
                *out = pos;
            }
        }
    }
    pub(crate) fn id(&self, pos: u32) -> Oid {
        let (l, i) = self.local(pos);
        let null = match l.hash {
            HashKind::Sha1 => Oid::Sha1([0; 20]),
            HashKind::Sha256 => Oid::Sha256([0; 32]),
        };
        self.capture(l.id(i), null)
    }
    pub(crate) fn unchanged(&self, pos: u32) -> bool {
        let (l, i) = self.local(pos);
        self.capture(l.unchanged(i, None), false)
    }

    /// Indices refer to the original path list, in any order. Only a
    /// negative result for every still-active path can skip parent one.
    pub(crate) fn unchanged_active(&self, pos: u32, active: &[usize]) -> bool {
        let (layer, row) = self.local(pos);
        self.capture(layer.unchanged(row, Some(active)), false)
    }
    /// The topological level field, used to detect saturation.
    pub(crate) fn level(&self, pos: u32) -> u64 {
        let (l, i) = self.local(pos);
        self.capture(l.level(i), 0)
    }
    /// Use corrected commit dates only if every layer supplies them.
    pub(crate) fn rank(&self, pos: u32) -> Result<u64, Error> {
        let (l, i) = self.local(pos);
        // A bad priority can hide an edge even when this row is never
        // popped. Check the recurrence before putting it on any frontier.
        if !self.validated(pos as usize) {
            return Ok(self.ranked_parents(pos).0);
        }
        if self.uses_v2 { l.date(i) } else { l.level(i) }
    }
    /// Return both the validated rank and committer timestamp from a single
    /// CDAT read, capturing any validation fault on the graph query so callers
    /// fall back to object walks cleanly.
    pub(crate) fn rank_and_time(&self, pos: u32) -> (u64, i64) {
        let (l, i) = self.local(pos);
        let row = if self.validated(pos as usize) {
            l.generations(i, self.uses_v2)
                .map(|(level, date, time)| (if self.uses_v2 { date } else { level }, time as i64))
        } else {
            l.parents_and_generations(i, self.uses_v2).and_then(
                |(parents, stored_level, stored_date, time)| {
                    let rank =
                        self.finish_validate_rank(l, i, &parents, stored_level, stored_date, time)?;
                    Ok((rank, time as i64))
                },
            )
        };
        self.capture(row, (0, 0))
    }

    /// A range count needs both the priority and the links on discovery.
    /// Keep the values already read for the recurrence, even if a negative
    /// frontier must be settled before we follow those links.
    pub(crate) fn ranked_parents(&self, pos: u32) -> (u64, Parents<'_>) {
        let (l, i) = self.local(pos);
        let row = if self.validated(pos as usize) {
            l.parents_and_generations(i, self.uses_v2)
                .map(|(parents, level, date, _)| (if self.uses_v2 { date } else { level }, parents))
        } else {
            l.parents_and_generations(i, self.uses_v2).and_then(
                |(parents, stored_level, stored_date, time)| {
                    let rank =
                        self.finish_validate_rank(l, i, &parents, stored_level, stored_date, time)?;
                    Ok((rank, parents))
                },
            )
        };
        self.capture(row, (0, Parents::Pair([0; 2], 0)))
    }
    pub(crate) fn time(&self, pos: u32) -> i64 {
        let (l, i) = self.local(pos);
        self.capture(l.time(i), 0) as i64
    }
    pub(crate) fn tree(&self, pos: u32) -> Result<Oid, Error> {
        let (l, i) = self.local(pos);
        let width = l.hash.byte_len();
        let start = l.record(i) - width;
        if let Storage::Paged(_) = &l.raw
            && let Some(cache) = &l.cdat_cache
        {
            let mut full = [0u8; 48];
            let slice = &mut full[..width + 16];
            l.raw.read_small(start, slice)?;
            let mut suffix = [0u8; 16];
            suffix.copy_from_slice(&slice[width..width + 16]);
            if let Ok(mut guard) = cache.lock() {
                guard.put(i as u32, suffix);
            }
            return Ok(Oid::from_bytes(l.hash, &slice[..width])?);
        }
        let mut buf = [0u8; 32];
        let slice = &mut buf[..width];
        l.raw.read_small(start, slice)?;
        Ok(Oid::from_bytes(l.hash, slice)?)
    }
    pub(crate) fn parents(&self, pos: u32) -> Parents<'_> {
        let (l, i) = self.local(pos);
        if !self.validated(pos as usize) {
            return self.ranked_parents(pos).1;
        }
        self.capture(l.parents(i), Parents::Pair([0; 2], 0))
    }
    pub(crate) fn uses_v2(&self) -> bool {
        self.uses_v2
    }
    pub(crate) fn unproven_generation(&self, pos: u32) -> Result<u64, Error> {
        self.rank(pos)
    }

    pub(crate) fn generation(&self, pos: u32) -> u64 {
        self.capture(self.rank(pos), 0)
    }
}

impl WalkGraph {
    /// Ordinary history queries validate the directory now and each row as
    /// it is used. Full-snapshot consumers retain the exhaustive loader.
    pub(crate) fn has_alternate(&self) -> bool {
        self.alternate.is_some()
    }

    /// Small and medium commit-graphs (up to 24 MiB for path walks, e.g.
    /// `gitoxide` 1.5 MiB, `git` 5.8 MiB, `go` 5.4 MiB, `vscode` 16.4 MiB) are
    /// read in parallel stripes into a private heap buffer instead of thousands
    /// of tiny paged `pread64`s. General non-path queries (`merge-base`,
    /// `merge-tree`) and mega-graphs (`linux` ~110 MiB) stay demand-paged,
    /// promoting hot compact chunks once the walk crosses break-even.
    const SNAPSHOT_BUDGET: usize = 24 * 1024 * 1024;

    pub(crate) fn open_query(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
    ) -> Result<Option<Self>, Error> {
        let budget = if paths.is_empty() {
            0
        } else {
            Self::SNAPSHOT_BUDGET
        };
        Self::open_query_with_budget(objects, hash, paths, false, budget)
    }

    pub(crate) fn open_listing(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        wide: bool,
    ) -> Result<Option<Self>, Error> {
        let budget = if wide || paths.is_empty() {
            0
        } else {
            Self::SNAPSHOT_BUDGET
        };
        Self::open_query_with_budget(objects, hash, paths, wide, budget)
    }

    fn open_query_with_budget(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        wide: bool,
        snapshot_budget: usize,
    ) -> Result<Option<Self>, Error> {
        // Search complete graph families in ODB order. Never combine
        // unrelated position spaces, or mask a damaged local graph by
        // silently choosing a different store. Maintenance stays local.
        if let Some(graph) = Self::query_in(objects, hash, paths, false, snapshot_budget)? {
            return Ok(Some(graph));
        }
        for alternate in crate::store::alternates::load(objects)? {
            if let Some(mut graph) = Self::query_in(&alternate, hash, paths, wide, snapshot_budget)?
            {
                graph.alternate = Some(alternate);
                return Ok(Some(graph));
            }
        }
        Ok(None)
    }

    /// ODB's bulk coverage check considers only the primary directory.
    /// An alternate graph can outlive its packs, too. Require physical
    /// coverage from its anchored store before accepting the result.
    pub(crate) fn covered(
        &self,
        db: &crate::store::odb::ObjectDatabase,
        positions: &[u32],
    ) -> Result<bool, Error> {
        if db.covers_graph_positions(self, positions)? {
            return Ok(true);
        }
        let Some(store) = &self.alternate else {
            return Ok(false);
        };
        let Some(layer) = self.layers.first() else {
            return Ok(false);
        };
        crate::store::alternates::covers(store, layer.hash, self, positions)
    }

    fn query_in(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        wide: bool,
        snapshot_budget: usize,
    ) -> Result<Option<Self>, Error> {
        let mut graph = Self::default();
        let open_layer = |path: &[u8], budget: usize| -> Result<Option<Storage>, Error> {
            let Some(pages) = Pages::open(objects, path)? else {
                return Ok(None);
            };
            if pages.len > 0 && pages.len <= budget {
                return Ok(Some(Storage::Bytes(pages.into_bytes()?)));
            }
            Ok(Some(Storage::Paged(pages)))
        };
        if let Some(raw) = open_layer(GRAPH, snapshot_budget)? {
            graph.append_storage(raw, hash, None, paths, true, false)?;
            if wide
                && let Some(layer) = graph.layers.first_mut()
                && let Storage::Paged(pages) = &mut layer.raw
            {
                let end = layer.data + layer.end * (hash.byte_len() + 16);
                pages.wide(layer.data..end, hash.byte_len())?;
            }
        } else {
            let Some(chain) = read_optional(objects, CHAIN, 128 * MAX_LAYERS)? else {
                return Ok(None);
            };
            let mut remaining = snapshot_budget;
            for id in parse_chain(hash, &chain)? {
                let raw = open_layer(&layer_path(id), remaining)?
                    .ok_or(Error::Malformed("missing commit-graph chain layer"))?;
                if matches!(raw, Storage::Bytes(_)) {
                    remaining = remaining.saturating_sub(raw.len());
                }
                graph.append_storage(raw, hash, Some(id), paths, true, false)?;
            }
        }
        graph.uses_v2 = graph.layers.iter().all(|l| l.offsets.is_some());
        graph.checked = (0..graph.len().div_ceil(BITS))
            .map(|_| OnceLock::new())
            .collect();
        Ok(Some(graph))
    }

    pub(crate) fn with_query<T>(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        walk: impl FnOnce(&Self, &AtomicBool) -> T,
    ) -> Result<Option<T>, Error> {
        let Some(graph) = Self::open_query(objects, hash, paths)? else {
            return Ok(None);
        };
        Ok(Some(graph.run_query(|damaged| walk(&graph, damaged))?))
    }

    pub(crate) fn run_query<T>(&self, walk: impl FnOnce(&AtomicBool) -> T) -> Result<T, Error> {
        let answer = walk(&self.damaged);
        self.check_query()?;
        Ok(answer)
    }

    fn capture<T>(&self, value: Result<T, Error>, fallback: T) -> T {
        match value {
            Ok(result) => result,
            Err(error) => {
                if let Ok(mut slot) = self.fault.lock() {
                    slot.get_or_insert(error);
                }
                self.damaged.store(true, Ordering::Relaxed);
                fallback
            }
        }
    }

    /// A failed read outranks any result or error produced using that row.
    pub(crate) fn check_query(&self) -> Result<(), Error> {
        if self.damaged.load(Ordering::Relaxed) {
            return Err(self
                .fault
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .unwrap_or(Error::Malformed("commit-graph reader")));
        }
        Ok(())
    }

    fn validated(&self, pos: usize) -> bool {
        self.checked.is_empty()
            || self.checked[pos / BITS].get().is_some_and(|block| {
                block[pos / 64 % WORDS].load(Ordering::Relaxed) & (1 << (pos % 64)) != 0
            })
    }

    fn finish_validate_rank(
        &self,
        layer: &WalkLayer,
        row: usize,
        parents: &[u32],
        stored_level: u64,
        stored_date: u64,
        time: u64,
    ) -> Result<u64, Error> {
        let pos = layer.start + row;
        let (mut level, mut date) = (0, 0);
        for &parent in parents.iter() {
            let (p, i) = self.local(parent);
            let (parent_level, parent_date, _) = p.generations(i, self.uses_v2)?;
            level = level.max(parent_level);
            date = date.max(parent_date);
        }
        if stored_level != clamp_level(level + 1, MAX_LEVEL) {
            return Err(Error::GenerationMismatch("commit-graph generation number"));
        }
        if self.uses_v2 && corrected_date(date, time).ok() != Some(stored_date) {
            return Err(Error::GenerationMismatch(
                "commit-graph corrected commit date",
            ));
        }
        // Sparse walks stay on direct uncached stack `pread64`s (zero page/group
        // allocations, zero `munmap` TLB shootdowns). Once a walk validates
        // enough commits to amortize parallel loading:
        // - Non-path DAG walks (`merge-base`, `merge-tree`, `topo-order`,
        //   `describe`, `left-right`) promote compact 16B `CDAT` suffixes +
        //   `GDA2` at 1,024 commits (<= 250k) or 2,048 commits (> 250k), so
        //   short merge-base/merge-tree queries never pay a multi-MiB copy.
        // - Bloom path/pickaxe walks promote compact `CDAT` 16B suffixes +
        //   `GDA2` + `BIDX` at break-even (~128..1,024 commits) and promote
        //   `BDAT` at break-even (~512..2,048 commits) proportional to `BDAT`
        //   size so short walks on wide graphs (`vscode` 1,400 commits) never
        //   copy untouched multi-MiB `BDAT` while deep walks (`git`, `go`,
        //   `linux`) eliminate thousands of tiny `pread64`s.
        if self.layers.len() == 1
            && (8_192..=2_500_000).contains(&layer.end)
            && let Storage::Paged(pages) = &layer.raw
        {
            let seen = self.rank_count.fetch_add(1, Ordering::Relaxed);
            if layer.probe.is_none() {
                // For medium graphs whose GDA2 chunk is tiny (<= 512 KiB, e.g.
                // `git` 339 KiB, `go` 292 KiB, `gitoxide` 115 KiB), one serial
                // `pread64` at 32 commits eliminates half of all commit-graph
                // syscalls in `merge-base`/`merge-tree` with zero threads.
                let gda2_len = layer.end.saturating_mul(4);
                if seen == 32
                    && gda2_len <= 512 * 1024
                    && let Some(at) = layer.offsets
                {
                    pages.promote_hot(None, &[(0, at..at + gda2_len)])?;
                }
                let promote_at = if layer.end <= 250_000 { 1_024 } else { 2_048 };
                if seen == promote_at {
                    let cdat = (
                        layer.data..layer.data + layer.end * (layer.hash.byte_len() + 16),
                        layer.hash.byte_len(),
                    );
                    let mut chunks = Vec::with_capacity(1);
                    if let Some(at) = layer.offsets {
                        chunks.push((0, at..at + layer.end * 4));
                    }
                    pages.promote_hot(Some(cdat), &chunks)?;
                }
            } else {
                let meta_bytes = layer
                    .end
                    .saturating_mul(16 + 4 * usize::from(layer.offsets.is_some()))
                    .saturating_add(layer.bloom.0.as_ref().map_or(0, Range::len));
                let meta_at = ((meta_bytes / 12_288) as u64).clamp(128, 1_024);
                let bdat_bytes = layer.bloom.1.as_ref().map_or(0, Range::len);
                let bdat_at = ((bdat_bytes / 4_096) as u64).clamp(512, 2_048);
                if seen == meta_at {
                    let cdat = (
                        layer.data..layer.data + layer.end * (layer.hash.byte_len() + 16),
                        layer.hash.byte_len(),
                    );
                    let mut chunks = Vec::with_capacity(3);
                    if let Some(at) = layer.offsets {
                        chunks.push((0, at..at + layer.end * 4));
                    }
                    if let Some(bidx) = &layer.bloom.0 {
                        chunks.push((1, bidx.clone()));
                    }
                    if seen == bdat_at
                        && let Some(bdat) = &layer.bloom.1
                    {
                        chunks.push((2, bdat.clone()));
                    }
                    pages.promote_hot(Some(cdat), &chunks)?;
                } else if seen == bdat_at
                    && let Some(bdat) = &layer.bloom.1
                {
                    pages.promote_hot(None, &[(2, bdat.clone())])?;
                }
            }
        }
        self.checked[pos / BITS].get_or_init(|| Box::new([const { AtomicU64::new(0) }; WORDS]))
            [pos / 64 % WORDS]
            .fetch_or(1 << (pos % 64), Ordering::Relaxed);
        Ok(if self.uses_v2 {
            stored_date
        } else {
            stored_level
        })
    }
}
