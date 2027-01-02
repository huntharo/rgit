//! The file handle pins the published layer across lock-and-rename. Read into
//! immutable private pages so in-place truncation can only produce an I/O
//! error, never a fault through a mapped Rust slice.
use super::*;
use std::borrow::Cow;
use std::fs::File;
use std::sync::{Mutex, OnceLock};

// OIDs scatter adjacent commits across the file. Small reads keep a
// short page of history cheap. Once a group is hot, amortize the remaining
// system calls with one contiguous read. Each page keeps its first bytes.
const PAGE: usize = 1024;
const GROUP: usize = 256;
type Page = OnceLock<Box<[u8]>>;
struct Group {
    pages: Box<[Page]>,
    misses: Mutex<usize>,
    // A hot group copies its 256 KiB window into one private heap buffer,
    // avoiding per-group mmap/MAP_POPULATE/munmap TLB overhead on wide walks.
    dense: OnceLock<Box<[u8]>>,
}

pub(super) struct Pages {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
    pub(super) len: usize,
    groups: Vec<OnceLock<Group>>,
    contiguous: Option<Box<Listing>>,
    cdat_suffix: OnceLock<CdatSuffix>,
    chunks: [OnceLock<ChunkBuf>; 3],
}

struct ChunkBuf {
    range: Range<usize>,
    bytes: Box<[u8]>,
}

/// Compact 16-byte-per-commit projection of `CDAT` (parents + level + time),
/// omitting the 20/32-byte tree OIDs that DAG walks rarely touch. Halves RAM
/// footprint and minor page faults compared to copying full `CDAT`.
struct CdatSuffix {
    range: Range<usize>,
    hash: usize,
    bytes: Box<[u8]>,
}

impl CdatSuffix {
    #[inline]
    fn get(&self, range: Range<usize>) -> Option<&[u8]> {
        if range.start < self.range.start || range.end > self.range.end {
            return None;
        }
        let offset = range.start - self.range.start;
        let (row, field) = match self.hash {
            20 => {
                let row = offset / 36;
                let col = offset - row * 36;
                (row, col.checked_sub(20)?)
            }
            32 => {
                let row = offset / 48;
                let col = offset - row * 48;
                (row, col.checked_sub(32)?)
            }
            hash => {
                let stride = hash + 16;
                let row = offset / stride;
                let col = offset - row * stride;
                (row, col.checked_sub(hash)?)
            }
        };
        if range.len() > 16 - field {
            return None;
        }
        let start = row * 16 + field;
        self.bytes.get(start..start + range.len())
    }
}

// A long listing needs names, parent pairs and dates at scattered
// positions. Leave tree IDs (the largest unused field) on the file.
struct Listing {
    bytes: Vec<u8>,
    records: Range<usize>,
    hash: usize,
    omitted: usize,
}

impl Listing {
    #[inline]
    fn get(&self, range: Range<usize>) -> Option<&[u8]> {
        if range.end <= self.records.start {
            return self.bytes.get(range);
        }
        if range.start >= self.records.end {
            return self
                .bytes
                .get(range.start - self.omitted..range.end - self.omitted);
        }
        let offset = range.start.checked_sub(self.records.start)?;
        let stride = self.hash + 16;
        let field = (offset % stride).checked_sub(self.hash)?;
        if range.len() > 16 - field {
            return None;
        }
        let start = self.records.start + offset / stride * 16 + field;
        self.bytes.get(start..start + range.len())
    }
}

impl Pages {
    pub(super) fn open(objects: &Anchor, path: &[u8]) -> Result<Option<Self>, Error> {
        let (file, meta) = match objects.open_read(path) {
            Ok(pair) => pair,
            Err(crate::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        if meta.len > MAX_FILE as u64 || meta.len > 1 << 38 {
            return Err(Error::Limit("commit-graph size"));
        }
        let len = meta.len as usize;
        let groups = (0..len.div_ceil(PAGE * GROUP))
            .map(|_| OnceLock::new())
            .collect();
        Ok(Some(Self {
            #[cfg(unix)]
            file,
            #[cfg(not(unix))]
            file: Mutex::new(file),
            len,
            groups,
            contiguous: None,
            cdat_suffix: OnceLock::new(),
            chunks: [const { OnceLock::new() }; 3],
        }))
    }

    /// Read the already-opened pinned descriptor once into a private immutable
    /// buffer, avoiding repeated positional page syscalls and `MAP_POPULATE`
    /// overhead on small and medium graphs. For medium graphs (>= 4 MiB), fill
    /// stripes in parallel across CPU cores so page-faulting and copies scale.
    pub(super) fn into_bytes(self) -> Result<Box<[u8]>, Error> {
        let mut bytes = vec![0u8; self.len].into_boxed_slice();
        #[cfg(unix)]
        {
            const STRIPE: usize = 2 * 1024 * 1024;
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
            if self.len >= 4 * 1024 * 1024 && workers >= 2 {
                let stripe_len = self.len.div_ceil(workers).max(STRIPE);
                let file = &self.file;
                let io = crate::fsx::current_io_scope();
                let parallel = std::thread::scope(|scope| -> std::io::Result<bool> {
                    let mut chunks = bytes.chunks_mut(stripe_len);
                    let Some(first) = chunks.next() else {
                        return Ok(true);
                    };
                    let mut handles = Vec::new();
                    let mut offset = first.len();
                    let mut all_spawned = true;
                    for chunk in chunks {
                        let off = offset;
                        offset += chunk.len();
                        let io = io.clone();
                        if let Ok(h) = std::thread::Builder::new().spawn_scoped(scope, move || {
                            let _guard = crate::fsx::enter_io_scope(io);
                            std::os::unix::fs::FileExt::read_exact_at(file, chunk, off as u64)
                        }) {
                            handles.push(h);
                        } else {
                            all_spawned = false;
                            break;
                        }
                    }
                    if all_spawned {
                        std::os::unix::fs::FileExt::read_exact_at(file, first, 0)?;
                    }
                    for h in handles {
                        h.join().map_err(|_| {
                            std::io::Error::other("commit-graph snapshot worker failed")
                        })??;
                    }
                    Ok(all_spawned)
                })?;
                if parallel {
                    return Ok(bytes);
                }
            }
        }
        self.read(&mut bytes, 0)?;
        Ok(bytes)
    }

    // Only called after validating CDAT shape. Preserve the first bytes
    // observed from the header, fanout and trailer during that validation.
    pub(super) fn wide(&mut self, records: Range<usize>, hash: usize) -> Result<(), Error> {
        if self.len > 96 * 1024 * 1024 || records.is_empty() {
            return Ok(());
        }
        let stride = hash + 16;
        let rows = records.len() / stride;
        let omitted = rows * hash;
        let mut bytes = vec![0; self.len - omitted];
        let (prefix, rest) = bytes.split_at_mut(records.start);
        let (fields, suffix) = rest.split_at_mut(rows * 16);
        let pages = &*self;
        let read = |dst: &mut [u8], offset: usize| -> Result<(), Error> {
            pages.read(dst, offset)?;
            let end = offset + dst.len();
            for (n, slot) in pages
                .groups
                .iter()
                .enumerate()
                .take(end.div_ceil(PAGE * GROUP))
                .skip(offset / (PAGE * GROUP))
            {
                let Some(group) = slot.get() else {
                    continue;
                };
                for (i, page) in group.pages.iter().enumerate() {
                    let Some(original) = page.get() else { continue };
                    let start = (n * GROUP + i) * PAGE;
                    let a = offset.max(start);
                    let b = end.min(start + original.len());
                    if a < b {
                        dst[a - offset..b - offset]
                            .copy_from_slice(&original[a - start..b - start]);
                    }
                }
            }
            Ok(())
        };
        let extract = |dst: &mut [u8], mut offset: usize| -> Result<(), Error> {
            const BATCH: usize = 4096;
            let mut scratch = vec![0; stride * BATCH];
            for chunk in dst.chunks_mut(16 * BATCH) {
                let input = &mut scratch[..chunk.len() / 16 * stride];
                read(input, offset)?;
                for (row, dest) in input
                    .chunks_exact(stride)
                    .zip(chunk.as_chunks_mut::<16>().0)
                {
                    dest.copy_from_slice(&row[hash..]);
                }
                offset += input.len();
            }
            Ok(())
        };
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        let readers = workers.div_ceil(2);
        let width = rows.div_ceil(readers).max(32768);
        std::thread::scope(|scope| -> Result<(), Error> {
            let mut tasks = Vec::new();
            for (i, chunk) in fields.chunks_mut(width * 16).enumerate() {
                let offset = records.start + i * width * stride;
                if workers == 1 || rows <= width {
                    extract(chunk, offset)?;
                } else {
                    let io = crate::fsx::current_io_scope();
                    tasks.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        extract(chunk, offset)
                    })?);
                }
            }
            let size = prefix.len().div_ceil(readers).max(4 * 1024 * 1024);
            let mut chunks = prefix.chunks_mut(size);
            let first = chunks.next();
            for (i, chunk) in chunks.enumerate() {
                let io = crate::fsx::current_io_scope();
                tasks.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    read(chunk, (i + 1) * size)
                })?);
            }
            if let Some(first) = first {
                read(first, 0)?;
            }
            read(suffix, records.end)?;
            for task in tasks {
                task.join()
                    .map_err(|_| Error::Malformed("commit-graph reader"))??;
            }
            Ok(())
        })?;
        self.contiguous = Some(Box::new(Listing {
            bytes,
            records,
            hash,
            omitted,
        }));
        Ok(())
    }

    /// A large rank walk jumps between unrelated hash buckets. Hint
    /// consecutive blocks on the same held file before those reads. No
    /// hint supplies bytes or changes how reads report physical errors.
    #[cfg(target_os = "linux")]
    pub(super) fn advise(&self, range: Range<usize>) {
        use rustix::fs::{Advice, fadvise};
        const BLOCK: usize = PAGE * GROUP;
        for offset in range.clone().step_by(BLOCK) {
            let len = std::num::NonZeroU64::new(BLOCK.min(range.end - offset) as u64);
            if fadvise(&self.file, offset as u64, len, Advice::WillNeed).is_err() {
                break;
            }
        }
    }

    /// Once a wide walk has scattered across the parent array, amortize
    /// the remaining copies on separate cursors. Never open a new group
    /// on speculation or replace an already observed sparse page.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn promote_active(&self, range: Range<usize>) -> Result<(), Error> {
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        if self.contiguous.is_some() || workers < 2 || range.is_empty() {
            return Ok(());
        }
        let first = range.start / (PAGE * GROUP);
        let last = range.end.div_ceil(PAGE * GROUP);
        let width = (last - first).div_ceil(workers);
        let copy = |start: usize, groups: &[OnceLock<Group>]| -> Result<(), Error> {
            for (offset, group) in groups.iter().enumerate() {
                let Some(group) = group.get() else { continue };
                if group.dense.get().is_some() {
                    continue;
                }
                let misses = *group
                    .misses
                    .lock()
                    .map_err(|_| Error::Malformed("commit-graph reader"))?;
                if misses >= GROUP / 64
                    && let Some(local) = group
                        .pages
                        .iter()
                        .take(
                            self.len
                                .div_ceil(PAGE)
                                .saturating_sub((start + offset) * GROUP),
                        )
                        .position(|page| page.get().is_none())
                {
                    self.miss(group, (start + offset) * GROUP + local, 0)?;
                }
            }
            Ok(())
        };
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut chunks = self.groups[first..last].chunks(width);
            let Some(head) = chunks.next() else {
                return Ok(());
            };
            for (index, chunk) in chunks.enumerate() {
                let start = first + (index + 1) * width;
                let io = crate::fsx::current_io_scope();
                if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    copy(start, chunk)
                }) {
                    handles.push(handle);
                }
            }
            copy(first, head)?;
            for handle in handles {
                handle
                    .join()
                    .map_err(|_| Error::Malformed("commit-graph reader"))??;
            }
            Ok(())
        })
    }

    #[inline]
    fn page(&self, index: usize, record_len: usize) -> Result<&[u8], Error> {
        let group = self.groups[index / GROUP].get_or_init(|| Group {
            pages: (0..GROUP).map(|_| Page::new()).collect(),
            misses: Mutex::new(0),
            dense: OnceLock::new(),
        });
        let local = index % GROUP;
        if let Some(bytes) = group.dense.get() {
            return Ok(&bytes[local * PAGE..]);
        }
        if let Some(bytes) = group.pages[local].get() {
            return Ok(bytes);
        }
        self.miss(group, index, record_len)
    }

    /// The range was valid at open. A short read here is a physical
    /// failure, distinct from an invalid range in the graph directory.
    fn read(&self, bytes: &mut [u8], offset: usize) -> std::io::Result<()> {
        // Unix positional reads never move the shared file cursor. Pack
        // coverage workers can read disjoint fanout buckets concurrently.
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_exact_at(&self.file, bytes, offset as u64)
        }
        #[cfg(not(unix))]
        {
            let mut file = self
                .file
                .lock()
                .map_err(|_| std::io::Error::other("commit-graph reader"))?;
            crate::store::pack::file_read_exact_at(&mut file, bytes, offset as u64)
        }
    }

    #[cold]
    fn miss<'a>(
        &self,
        group: &'a Group,
        index: usize,
        record_len: usize,
    ) -> Result<&'a [u8], Error> {
        let local = index % GROUP;
        // Pack coverage can probe names on several threads. Recheck under
        // the read lock so a late sparse fill cannot race group promotion.
        let mut misses = group
            .misses
            .lock()
            .map_err(|_| Error::Malformed("commit-graph reader"))?;
        if let Some(bytes) = group.dense.get() {
            return Ok(&bytes[local * PAGE..]);
        }
        if let Some(bytes) = group.pages[local].get() {
            return Ok(bytes);
        }
        *misses += 1;
        // Keep the first 16 scattered CDAT reads within 16 KiB. Path logs
        // touch many such groups before the wide walk promotes them.
        let threshold = match record_len {
            0 => 0, // Explicit wide-walk promotion.
            4 | 8 | 16 => GROUP / 16,
            _ => GROUP / 8,
        };
        // In a sub-group file the fanout, names, dates and CDAT
        // all contribute to the same miss counter, even for a handful
        // of commits. Avoid copying those sparse pages a second time.
        if *misses > threshold && (record_len == 0 || self.len >= GROUP * PAGE) {
            crate::rev_list::GRAPH_PROMOTIONS.with(|n| n.set(n.get() + 1));
            let offset = (index - local) * PAGE;
            let size = (GROUP * PAGE).min(self.len - offset);
            let mut bytes = vec![0u8; size].into_boxed_slice();
            self.read(&mut bytes, offset)?;
            // Preserve every byte observed before promotion, even if a
            // writer edited the file in place. Future lookups can now
            // borrow across page boundaries without a second indirection.
            for (dest, page) in bytes.chunks_mut(PAGE).zip(group.pages.iter()) {
                if let Some(original) = page.get() {
                    dest.copy_from_slice(original);
                }
            }
            Ok(&group.dense.get_or_init(|| bytes)[local * PAGE..])
        } else {
            let offset = index * PAGE;
            let mut bytes = vec![0; PAGE.min(self.len - offset)].into_boxed_slice();
            self.read(&mut bytes, offset)?;
            Ok(group.pages[local].get_or_init(|| bytes))
        }
    }

    /// Overlay any sparse or dense bytes already observed in `self.groups`
    /// onto `dst` (which covers `range`), preserving first-read stability
    /// even if a writer modifies the file in place.
    fn overlay_observed(&self, range: &Range<usize>, dst: &mut [u8]) -> Result<(), Error> {
        let first_group = range.start / (PAGE * GROUP);
        let last_group = range.end.div_ceil(PAGE * GROUP);
        for (n, group_slot) in self.groups[first_group..last_group].iter().enumerate() {
            let Some(group) = group_slot.get() else {
                continue;
            };
            let _lock = group
                .misses
                .lock()
                .map_err(|_| Error::Malformed("commit-graph reader"))?;
            let g_start = (first_group + n) * GROUP * PAGE;
            if let Some(dense) = group.dense.get() {
                let a = range.start.max(g_start);
                let b = range.end.min(g_start + dense.len());
                if a < b {
                    dst[a - range.start..b - range.start]
                        .copy_from_slice(&dense[a - g_start..b - g_start]);
                }
            } else {
                for (i, page) in group.pages.iter().enumerate() {
                    let Some(original) = page.get() else {
                        continue;
                    };
                    let p_start = g_start + i * PAGE;
                    let a = range.start.max(p_start);
                    let b = range.end.min(p_start + original.len());
                    if a < b {
                        dst[a - range.start..b - range.start]
                            .copy_from_slice(&original[a - p_start..b - p_start]);
                    }
                }
            }
        }
        Ok(())
    }

    /// Overlay any already-observed bytes in `self.groups` onto a compact
    /// 16-byte-per-row `CDAT` suffix buffer.
    fn overlay_cdat_suffix(
        &self,
        range: &Range<usize>,
        hash: usize,
        dst: &mut [u8],
    ) -> Result<(), Error> {
        let stride = hash + 16;
        let copy_span = |dst: &mut [u8], span_start: usize, src: &[u8]| {
            let a = range.start.max(span_start);
            let b = range.end.min(span_start + src.len());
            if a >= b {
                return;
            }
            let first_row = (a - range.start) / stride;
            let last_row = (b - 1 - range.start) / stride;
            for row in first_row..=last_row {
                let suf_start = range.start + row * stride + hash;
                let suf_end = suf_start + 16;
                let x = a.max(suf_start);
                let y = b.min(suf_end);
                if x < y {
                    let dst_off = row * 16 + (x - suf_start);
                    let src_off = x - span_start;
                    dst[dst_off..dst_off + (y - x)]
                        .copy_from_slice(&src[src_off..src_off + (y - x)]);
                }
            }
        };
        let first_group = range.start / (PAGE * GROUP);
        let last_group = range.end.div_ceil(PAGE * GROUP);
        for (n, group_slot) in self.groups[first_group..last_group].iter().enumerate() {
            let Some(group) = group_slot.get() else {
                continue;
            };
            let _lock = group
                .misses
                .lock()
                .map_err(|_| Error::Malformed("commit-graph reader"))?;
            let g_start = (first_group + n) * GROUP * PAGE;
            if let Some(dense) = group.dense.get() {
                copy_span(dst, g_start, dense);
            } else {
                for (i, page) in group.pages.iter().enumerate() {
                    if let Some(original) = page.get() {
                        copy_span(dst, g_start + i * PAGE, original);
                    }
                }
            }
        }
        Ok(())
    }

    /// Promote hot commit-graph chunks (`CDAT` 16-byte suffixes, `GDA2`,
    /// `BIDX`, `BDAT`) in parallel into private heap buffers (avoiding
    /// single-threaded `MAP_POPULATE`), preserving every previously observed
    /// sparse/dense byte.
    pub(super) fn promote_hot(
        &self,
        cdat: Option<(Range<usize>, usize)>,
        chunks: &[(usize, Range<usize>)],
    ) -> Result<(), Error> {
        const MAX_PROMOTE_BYTES: usize = 160 * 1024 * 1024;
        if self.contiguous.is_some() {
            return Ok(());
        }
        let cdat_job = cdat.filter(|(range, hash)| {
            !range.is_empty()
                && range.end <= self.len
                && range.len().is_multiple_of(*hash + 16)
                && self.cdat_suffix.get().is_none()
        });
        let mut chunk_jobs: Vec<(usize, Range<usize>)> = Vec::with_capacity(chunks.len());
        let mut total = cdat_job
            .as_ref()
            .map_or(0, |(r, h)| r.len() / (*h + 16) * 16);
        for (slot, range) in chunks {
            if *slot >= self.chunks.len()
                || range.is_empty()
                || range.end > self.len
                || self.chunks[*slot].get().is_some()
            {
                continue;
            }
            total = total.saturating_add(range.len());
            if total > MAX_PROMOTE_BYTES {
                break;
            }
            chunk_jobs.push((*slot, range.clone()));
        }
        if cdat_job.is_none() && chunk_jobs.is_empty() {
            return Ok(());
        }

        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        // Pre-allocate destination buffers via `calloc` (lazy CoW zero pages,
        // no single-threaded MAP_POPULATE), then fault+fill every stripe in
        // parallel across at most `workers` OS threads using a shared atomic
        // work index so cores never oversubscribe.
        let mut cdat_buf = cdat_job
            .as_ref()
            .map(|(r, h)| vec![0u8; r.len() / (*h + 16) * 16].into_boxed_slice());
        let mut chunk_bufs: Vec<(usize, Range<usize>, Box<[u8]>)> = chunk_jobs
            .into_iter()
            .map(|(slot, range)| {
                let buf = vec![0u8; range.len()].into_boxed_slice();
                (slot, range, buf)
            })
            .collect();

        enum Stripe<'a> {
            Raw {
                offset: usize,
                dst: &'a mut [u8],
            },
            Cdat {
                offset: usize,
                hash: usize,
                dst: &'a mut [u8],
            },
        }

        let mut stripes: Vec<Stripe<'_>> = Vec::new();
        const RAW_STRIPE: usize = 2 * 1024 * 1024;
        for (_, range, buf) in &mut chunk_bufs {
            for (idx, part) in buf.chunks_mut(RAW_STRIPE).enumerate() {
                stripes.push(Stripe::Raw {
                    offset: range.start + idx * RAW_STRIPE,
                    dst: part,
                });
            }
        }
        if let (Some((range, hash)), Some(dst)) = (&cdat_job, &mut cdat_buf) {
            let stride = *hash + 16;
            const CDAT_ROWS_PER_STRIPE: usize = 65_536;
            for (idx, part) in dst.chunks_mut(CDAT_ROWS_PER_STRIPE * 16).enumerate() {
                stripes.push(Stripe::Cdat {
                    offset: range.start + idx * CDAT_ROWS_PER_STRIPE * stride,
                    hash: *hash,
                    dst: part,
                });
            }
        }

        let run_stripe = |stripe: Stripe<'_>, scratch: &mut Vec<u8>| -> Result<(), Error> {
            match stripe {
                Stripe::Raw { offset, dst } => {
                    self.read(dst, offset)?;
                }
                Stripe::Cdat {
                    mut offset,
                    hash,
                    dst,
                } => {
                    const BATCH: usize = 4096;
                    let stride = hash + 16;
                    let need = stride * BATCH;
                    if scratch.len() < need {
                        scratch.resize(need, 0);
                    }
                    for out in dst.chunks_mut(16 * BATCH) {
                        let rows = out.len() / 16;
                        let input = &mut scratch[..rows * stride];
                        self.read(input, offset)?;
                        for (row, dest) in
                            input.chunks_exact(stride).zip(out.as_chunks_mut::<16>().0)
                        {
                            dest.copy_from_slice(&row[hash..]);
                        }
                        offset += input.len();
                    }
                }
            }
            Ok(())
        };

        let threads = if total < 2 * 1024 * 1024 {
            1
        } else {
            workers.min(stripes.len())
        };
        if threads <= 1 {
            let mut scratch = Vec::new();
            for stripe in stripes {
                run_stripe(stripe, &mut scratch)?;
            }
        } else {
            let queue = Mutex::new(stripes);
            let run_worker = || -> Result<(), Error> {
                let mut scratch = Vec::new();
                loop {
                    let next = {
                        let mut guard = queue
                            .lock()
                            .map_err(|_| Error::Malformed("commit-graph reader"))?;
                        guard.pop()
                    };
                    let Some(stripe) = next else {
                        return Ok(());
                    };
                    run_stripe(stripe, &mut scratch)?;
                }
            };
            std::thread::scope(|scope| -> Result<(), Error> {
                let mut handles = Vec::with_capacity(threads - 1);
                for _ in 1..threads {
                    let io = crate::fsx::current_io_scope();
                    if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        run_worker()
                    }) {
                        handles.push(handle);
                    }
                }
                let main_res = run_worker();
                let mut first_err = main_res.err();
                for handle in handles {
                    let res = handle
                        .join()
                        .map_err(|_| Error::Malformed("commit-graph reader"))?;
                    if first_err.is_none() {
                        first_err = res.err();
                    }
                }
                if let Some(err) = first_err {
                    return Err(err);
                }
                Ok(())
            })?;
        }

        if let (Some((range, hash)), Some(mut bytes)) = (cdat_job, cdat_buf) {
            self.overlay_cdat_suffix(&range, hash, &mut bytes)?;
            let _ = self.cdat_suffix.set(CdatSuffix { range, hash, bytes });
        }
        for (slot, range, mut bytes) in chunk_bufs {
            self.overlay_observed(&range, &mut bytes)?;
            let _ = self.chunks[slot].set(ChunkBuf { range, bytes });
        }
        Ok(())
    }

    /// Read `buf.len()` bytes at `offset` directly from the pinned file without
    /// populating sparse page/group caches, provided no contiguous/chunk/group
    /// cache already covers any part of the range (preserving first-read
    /// stability against concurrent in-place edits). Returns `Ok(false)` when
    /// the caller should fall back to `get()`.
    pub(super) fn read_uncached(&self, offset: usize, buf: &mut [u8]) -> Result<bool, Error> {
        let end = offset
            .checked_add(buf.len())
            .ok_or(Error::Malformed("commit-graph range"))?;
        if end > self.len {
            return Err(Error::Malformed("commit-graph range"));
        }
        if self.contiguous.is_some() {
            return Ok(false);
        }
        let first_group = offset / (PAGE * GROUP);
        let last_group = end.div_ceil(PAGE * GROUP);
        if self.groups[first_group..last_group]
            .iter()
            .any(|slot| slot.get().is_some())
        {
            return Ok(false);
        }
        self.read(buf, offset)?;
        Ok(true)
    }

    /// Return a borrowed slice when `range` is already covered by a promoted
    /// whole-listing, CDAT-suffix, or chunk buffer (zero `Group` lookup or
    /// syscall).
    #[inline]
    pub(super) fn get_promoted(&self, range: Range<usize>) -> Result<Option<&[u8]>, Error> {
        if range.end > self.len || range.start > range.end {
            return Err(Error::Malformed("commit-graph range"));
        }
        if let Some(data) = &self.contiguous
            && let Some(bytes) = data.get(range.clone())
        {
            return Ok(Some(bytes));
        }
        if let Some(cdat) = self.cdat_suffix.get()
            && let Some(bytes) = cdat.get(range.clone())
        {
            return Ok(Some(bytes));
        }
        for slot in &self.chunks {
            if let Some(chunk) = slot.get()
                && range.start >= chunk.range.start
                && range.end <= chunk.range.end
            {
                return Ok(Some(
                    &chunk.bytes[range.start - chunk.range.start..range.end - chunk.range.start],
                ));
            }
        }
        Ok(None)
    }

    #[inline]
    pub(super) fn get(&self, range: Range<usize>) -> Result<Cow<'_, [u8]>, Error> {
        if let Some(bytes) = self.get_promoted(range.clone())? {
            return Ok(Cow::Borrowed(bytes));
        }
        if range.is_empty() {
            return Ok(Cow::Borrowed(&[]));
        }
        let first = &self.page(range.start / PAGE, range.len())?[range.start % PAGE..];
        if range.len() <= first.len() {
            return Ok(Cow::Borrowed(&first[..range.len()]));
        }
        // Only records crossing an uncached boundary require a copy.
        let mut out = Vec::with_capacity(range.len());
        out.extend_from_slice(first);
        while out.len() < range.len() {
            let bytes = self.page((range.start + out.len()) / PAGE, range.len())?;
            out.extend_from_slice(&bytes[..bytes.len().min(range.len() - out.len())]);
        }
        Ok(Cow::Owned(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Outcome = Result<(), Box<dyn std::error::Error>>;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|n| (n % 251) as u8).collect()
    }

    fn open(dir: &tempfile::TempDir, data: &[u8]) -> Result<Pages, Box<dyn std::error::Error>> {
        let objects = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
        std::fs::write(dir.path().join("graph"), data)?;
        Ok(Pages::open(&objects, b"graph")?.ok_or("missing file")?)
    }

    #[test]
    fn wide_listing_keeps_row_suffixes_and_reads_trees_on_demand() -> Outcome {
        for hash in [20, 32] {
            let root = tempfile::tempdir()?;
            let records = 1234..1234 + 65537 * (hash + 16);
            let data = pattern(records.end + 123);
            let mut pages = open(&root, &data)?;
            let _ = pages.get(0..8)?;
            pages.wide(records.clone(), hash)?;
            let wide = pages.contiguous.as_ref().ok_or("expected wide listing")?;
            assert_eq!(wide.bytes.len(), data.len() - 65537 * hash);
            assert_eq!(
                pages.get(0..records.start)?.as_ref(),
                &data[..records.start]
            );
            assert_eq!(
                pages.get(records.end..data.len())?.as_ref(),
                &data[records.end..]
            );
            for at in records.step_by(hash + 16) {
                let field = at + hash;
                assert_eq!(
                    pages.get(field..field + 16)?.as_ref(),
                    &data[field..field + 16]
                );
                assert!(wide.get(at..field).is_none());
            }
            assert_eq!(
                pages.get(1234..1234 + hash)?.as_ref(),
                &data[1234..1234 + hash]
            );
        }
        Ok(())
    }

    /// Pages read one at a time, and groups copied whole.
    fn materialized(pages: &Pages) -> (usize, usize) {
        let groups = pages.groups.iter().filter_map(OnceLock::get);
        groups.fold((0, 0), |(sparse, dense), group| {
            (
                sparse
                    + group
                        .pages
                        .iter()
                        .filter(|page| page.get().is_some())
                        .count(),
                dense + usize::from(group.dense.get().is_some()),
            )
        })
    }

    #[test]
    fn short_cdat_walk_does_not_promote_the_group() -> Outcome {
        let dir = tempfile::tempdir()?;
        let data = pattern(PAGE * GROUP);
        let pages = open(&dir, &data)?;
        for row in 0..16 {
            let at = row * 2048;
            pages.get(at..at + 16)?;
        }
        assert_eq!(materialized(&pages), (16, 0));
        let bytes: usize = pages
            .groups
            .iter()
            .filter_map(OnceLock::get)
            .flat_map(|group| group.pages.iter())
            .filter_map(OnceLock::get)
            .map(|page| page.len())
            .sum();
        assert!(bytes <= 16 * 1024, "retained {bytes} sparse bytes");
        Ok(())
    }

    #[test]
    fn small_windows_stay_sparse_and_hot_groups_preserve_their_bytes() -> Outcome {
        for groups in [2, 4, 8] {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("graph");
            let data = pattern(PAGE * GROUP * groups + 7);
            let pages = open(&dir, &data)?;
            assert!(pages.groups.iter().all(|g| g.get().is_none()));
            let range = PAGE - 13..PAGE + 13;
            assert_eq!(*pages.get(range.clone())?, data[range]);
            let first = pages.groups[0].get().ok_or("missing group")?;
            assert_eq!(*first.misses.lock().map_err(|_| "misses")?, 2);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&file)
                .and_then(|mut f| std::io::Write::write_all(&mut f, &[0xff; PAGE]))?;
            for i in 0..GROUP {
                let range = i * PAGE..i * PAGE + 16;
                assert_eq!(*pages.get(range.clone())?, data[range]);
            }
            assert!(first.dense.get().is_some());
            let span = pages.get(PAGE - 13..PAGE + 13)?;
            assert!(matches!(span, Cow::Borrowed(_)));
            assert_eq!(*span, data[PAGE - 13..PAGE + 13]);
            assert!(pages.groups[1..].iter().all(|g| g.get().is_none()));
            assert_eq!(
                *pages.get(data.len() - 12..data.len())?,
                data[data.len() - 12..]
            );
            assert!(pages.get(data.len() - 1..data.len() + 1).is_err());
            let objects = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let fresh = Pages::open(&objects, b"graph")?.ok_or("missing graph")?;
            std::fs::File::create(&file)?.set_len(PAGE as u64)?;
            assert!(
                matches!(fresh.get(PAGE..PAGE+4), Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::UnexpectedEof)
            );
        }
        Ok(())
    }

    /// Whichever reader copies a group, and whenever it does, every range
    /// keeps the bytes of its first read while a writer edits the file in
    /// place.
    #[test]
    fn concurrent_readers_never_change_observed_bytes() -> Outcome {
        const READERS: u64 = 4;
        let dir = tempfile::tempdir()?;
        let data = pattern(PAGE * GROUP * 6 + 333);
        let pages = open(&dir, &data)?;
        let file = dir.path().join("graph");
        let (pages, data) = (&pages, &data);
        let seen = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..READERS)
                .map(|reader| {
                    scope.spawn(move || {
                        let mut seed = 0x9e37_79b9_7f4a_7c15 ^ (reader + 1);
                        let mut seen = Vec::new();
                        for _ in 0..6000 {
                            seed ^= seed << 13;
                            seed ^= seed >> 7;
                            seed ^= seed << 17;
                            let start = seed as usize % (data.len() - 64);
                            let range = start..start + 1 + (seed >> 40) as usize % 63;
                            let Ok(bytes) = pages.get(range.clone()) else {
                                return Err("read failed");
                            };
                            seen.push((range, bytes.into_owned()));
                        }
                        Ok(seen)
                    })
                })
                .collect();
            // Edit while the readers are still filling pages and groups.
            let edit = std::fs::OpenOptions::new()
                .write(true)
                .open(&file)
                .and_then(|mut f| std::io::Write::write_all(&mut f, &vec![0xee; data.len()]));
            let seen: Result<Vec<_>, _> = readers
                .into_iter()
                .map(|reader| reader.join().unwrap_or(Err("reader panicked")))
                .collect();
            edit.map_err(|_| "edit failed").and(seen)
        })?;
        assert!(materialized(pages).1 > 0, "no group was copied whole");
        for (range, first) in seen.into_iter().flatten() {
            // Each byte is the original or the edit, and a second read of
            // the range returns exactly what the first one returned.
            assert!(
                first
                    .iter()
                    .zip(&data[range.clone()])
                    .all(|(&got, &old)| got == old || got == 0xee),
                "{range:?}"
            );
            assert_eq!(*pages.get(range.clone())?, first, "{range:?}");
        }
        Ok(())
    }

    /// A cut file fails the reads that need the missing bytes, including
    /// the whole-group copy, and keeps serving what was read before the cut.
    #[test]
    fn truncation_fails_page_and_group_reads_but_keeps_read_pages() -> Outcome {
        let dir = tempfile::tempdir()?;
        let data = pattern(PAGE * GROUP * 2);
        let pages = open(&dir, &data)?;
        assert_eq!(*pages.get(5..41)?, data[5..41]);
        let kept = PAGE * GROUP / 2 + 100;
        std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join("graph"))?
            .set_len(kept as u64)?;
        let eof = |read: Result<Cow<'_, [u8]>, Error>| matches!(read, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof);
        for at in [kept - 2, kept, PAGE * (GROUP - 1), PAGE * GROUP + 9] {
            assert!(eof(pages.get(at..at + 4)), "at={at}");
        }
        // The bytes left in the cut page are refused with it.
        assert!(eof(pages.get(kept - 50..kept - 10)));
        let mut refused = 0;
        for i in 1..GROUP / 2 {
            let range = i * PAGE + 5..i * PAGE + 41;
            match pages.get(range.clone()) {
                Ok(bytes) => assert_eq!(*bytes, data[range]),
                // Past the threshold the group is read whole, and is short.
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => refused += 1,
                Err(e) => return Err(e.into()),
            }
        }
        assert!(refused > 0, "the whole-group read was never tried");
        assert_eq!(materialized(&pages).1, 0);
        assert_eq!(*pages.get(5..41)?, data[5..41]);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn concurrent_promotion_skips_a_fully_read_partial_group() -> Outcome {
        let dir = tempfile::tempdir()?;
        let data = pattern(PAGE * (GROUP + 4) + 17);
        let pages = open(&dir, &data)?;
        for i in 0..5 {
            let at = (GROUP + i) * PAGE;
            pages.get(at..at + 1)?;
            pages.get(i * PAGE..i * PAGE + 1)?;
        }
        std::thread::scope(|s| {
            let worker = s.spawn(|| pages.promote_active(0..data.len()));
            pages.promote_active(0..data.len())?;
            worker
                .join()
                .map_err(|_| Error::Malformed("promotion panic"))?
        })?;
        assert_eq!(
            *pages.get(data.len() - 17..data.len())?,
            data[data.len() - 17..]
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wide_walk_promotes_only_active_groups() -> Outcome {
        for groups in [8, 16, 32] {
            let dir = tempfile::tempdir()?;
            let data = pattern(PAGE * GROUP * groups);
            let pages = open(&dir, &data)?;
            for index in [0, groups - 1] {
                for row in 0..GROUP / 64 {
                    let at = (index * GROUP + row) * PAGE;
                    assert_eq!(*pages.get(at..at + 8)?, data[at..at + 8]);
                }
            }
            pages.get(PAGE * GROUP..PAGE * GROUP + 8)?;
            pages.promote_active(0..data.len())?;
            let (sparse, dense) = materialized(&pages);
            assert_eq!(sparse, 2 * (GROUP / 64) + 1);
            if std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2) {
                assert_eq!(dense, 2);
            }
            assert!(
                pages.groups[1]
                    .get()
                    .is_some_and(|g| g.dense.get().is_none())
            );
            assert!(
                pages.groups[2..groups - 1]
                    .iter()
                    .all(|g| g.get().is_none())
            );
        }
        Ok(())
    }

    /// Reads follow the rows a walk touches, not the size of the file. An
    /// exhaustive pass copies each group once and keeps no more than the
    /// file plus the pages read before each copy.
    #[test]
    fn materialized_pages_follow_touched_rows_not_file_size() -> Outcome {
        const ROWS: usize = GROUP / 16;
        let mut sparse_counts = Vec::new();
        for groups in [8, 16, 32] {
            let dir = tempfile::tempdir()?;
            let data = pattern(PAGE * GROUP * groups);
            let pages = open(&dir, &data)?;
            // The same rows whatever the size of the file.
            for row in 0..ROWS * 8 {
                let at = (row * 7919 * PAGE) % (PAGE * GROUP * 8) + 17;
                assert_eq!(*pages.get(at..at + 36)?, data[at..at + 36]);
            }
            let (sparse, dense) = materialized(&pages);
            assert_eq!(dense, 0, "{groups} groups");
            assert!(sparse <= ROWS * 8, "{groups} groups read {sparse} pages");
            sparse_counts.push(sparse);
            for at in (0..data.len() - 36).step_by(PAGE / 2) {
                assert_eq!(*pages.get(at..at + 36)?, data[at..at + 36]);
            }
            let (sparse, dense) = materialized(&pages);
            assert_eq!(dense, groups);
            assert!(
                sparse <= groups * (GROUP / 8 + 1),
                "{groups} groups kept {sparse} pages"
            );
        }
        assert!(sparse_counts.windows(2).all(|pair| pair[0] == pair[1]));
        Ok(())
    }
}
