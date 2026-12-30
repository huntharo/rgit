//! Read-only structure query over the closure of the ref snapshot.
//!
//! Scan headers in physical order, then decode each delta family together.
//! Convert structured objects to links between compact ordinals, then
//! walk only the refs, in report order. Speculative results are private
//! until the index checksums, record CRCs and structured IDs all match.
//! Blob bodies are never needed, even as delta bases.
use crate::{
    Error, GraphLimits, ObjectId, Repository,
    graph::RepositoryStructure,
    inspection::{hash_bytes, next_tree_entry, object_link},
    log_show::Commit,
    store::{self, HashKind, ObjectKind, Oid, pack},
};
use rgit_kernel::{pack as codec, tree::TreeMode};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    fs::File,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use zlib_rs::{Inflate, InflateFlush, Status};

const BLOCK: usize = 32768;
const WINDOW: usize = 1024 * 1024;
const MAX_METADATA: usize = 4 * 1024 * 1024;
const MASK: u64 = (1 << 24) - 1;
const NONE: u32 = u32::MAX;
// Object ordinals are capped by MAX_PACK_OBJECTS (24 bits).
const DIRECTORY_EDGE: u32 = 1 << 31;

impl Repository {
    /// Use the packed census when the complete snapshot is available.
    /// Mixed stores and unsupported pack layouts retain the ordinary ODB
    /// walk, including its diagnostics for a missing or corrupt object.
    pub fn packed_structure_with_progress(
        &self,
        mut progress: impl FnMut(usize) -> std::io::Result<()>,
    ) -> Result<RepositoryStructure, Error> {
        let db = self.inner.object_database()?;
        if db.local_only()
            && !self.has_history_overrides(&self.common_anchor()?, GraphLimits::default())?
            && let Some(mut catalog) = Catalog::open(self, &db)
        {
            // A small live branch may share its pack with a large, unreachable
            // archive. Bound the ordinary walk before scanning the whole pack.
            if catalog.count > 4096 {
                let mut exceeded = false;
                let probe = self.repository_structure_with_progress(|n| {
                    if n > 128 {
                        exceeded = true;
                        return Err(std::io::Error::other("structure probe limit"));
                    }
                    Ok(())
                });
                if !exceeded {
                    let result = probe?;
                    progress(result.counts.iter().sum::<u64>() as usize)?;
                    return Ok(result);
                }
            }
            let refs = self.inner.query_refs(|_| true, true)?;
            let mut counts = [0; 4];
            let mut roots = Vec::new();
            for r in refs.into_iter().rev() {
                let group = if r.name.starts_with(b"refs/heads/") {
                    0
                } else if r.name.starts_with(b"refs/tags/") {
                    1
                } else if r.name.starts_with(b"refs/remotes/") {
                    2
                } else {
                    3
                };
                counts[group] += 1;
                roots.push(catalog.position(r.oid));
            }
            if !roots.is_empty()
                && let Some(roots) = roots.into_iter().collect::<Option<Vec<_>>>()
                && let Some(blocks) = catalog.scan_with_progress(&mut progress)?
            {
                return catalog.report(&blocks, roots, counts, &mut progress);
            }
        }
        self.repository_structure_with_progress(progress)
    }
}

// Use bounded fanout only for disjoint physical indexes. The ordinary
// reader chooses which copy to count when a pack overlaps another one.
#[derive(Default)]
struct Catalog {
    packs: Vec<Index>,
    count: usize,
    words: AtomicUsize,
    cancel: std::sync::Arc<AtomicBool>,
}

impl Catalog {
    fn open(repo: &Repository, db: &store::odb::ObjectDatabase) -> Option<Self> {
        use store::{midx, odb::PACK_INDEX_LIMIT};
        let hash = repo.object_hash();
        let mut catalog = Self::default();
        if let Some((file, raw)) = db.single_pack(pack::MAX_STREAM_PACK).ok()? {
            catalog.add(Index::open(file, raw, hash)?)?;
            return Some(catalog);
        }
        // A standalone MIDX gives the list of packs, but only the
        // individual v2 indexes carry record boundaries and CRCs.
        let objects = repo.common_anchor().ok()?.sub(b"objects").ok()?;
        let dir = objects.sub(b"pack").ok()?;
        let raw = midx::read(&dir, b"multi-pack-index", hash, PACK_INDEX_LIMIT).ok()??;
        let midx = midx::Midx::parse(hash, raw, 8).ok()?;
        if midx.pack_names().is_empty() {
            return None;
        }
        for (name, _) in objects.read_dir(b"").ok()? {
            if name.len() == 2
                && name.iter().all(u8::is_ascii_hexdigit)
                && !objects.read_dir(&name).ok()?.is_empty()
            {
                return None;
            }
        }
        let files = dir.read_dir(b"").ok()?;
        if files.iter().any(|(name, _)| {
            name.ends_with(b".promisor")
                || name.ends_with(b".mtimes")
                || name.ends_with(b".idx") && !midx.pack_names().contains(name)
        }) {
            return None;
        }
        for name in midx.pack_names() {
            let stem = name.strip_suffix(b".idx")?;
            let hex = stem.strip_prefix(b"pack-")?;
            if hex.len() != hash.byte_len() * 2 || !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            let raw = pack::read_index(&dir, name, hash, PACK_INDEX_LIMIT).ok()??;
            let pack_id = Oid::from_hex(hex).ok()?;
            let width = hash.byte_len();
            if pack_id.as_bytes()
                != raw.get(raw.len().checked_sub(2 * width)?..raw.len() - width)?
            {
                return None;
            }
            let (file, meta) = dir.open_read(&[stem, b".pack"].concat()).ok()?;
            if meta.len > pack::MAX_STREAM_PACK {
                return None;
            }
            catalog.add(Index::open(file, raw, hash)?)?;
        }
        (catalog.count == midx.object_count()).then_some(catalog)
    }

    fn add(&mut self, mut index: Index) -> Option<()> {
        index.start = self.count;
        self.count += index.order.len();
        if self.count > pack::MAX_PACK_OBJECTS {
            return None;
        }
        if !self.packs.is_empty() {
            for row in 0..index.order.len() {
                let id = Oid::from_bytes(index.hash, index.name(row)).ok()?;
                if self.position(id).is_some() {
                    return None;
                }
            }
        }
        self.packs.push(index);
        Some(())
    }

    fn position(&self, id: Oid) -> Option<u32> {
        self.packs
            .iter()
            .find_map(|pack| pack.position(id).map(|p| p + pack.start as u32))
    }

    fn locate(&self, pos: usize) -> (usize, &Index, usize) {
        let slot = self.packs.partition_point(|idx| idx.start <= pos) - 1;
        let pack = &self.packs[slot];
        (slot, pack, pos - pack.start)
    }

    fn scan_with_progress(
        &mut self,
        progress: &mut impl FnMut(usize) -> std::io::Result<()>,
    ) -> Result<Option<Vec<Vec<Block>>>, Error> {
        if self.count <= BLOCK {
            return Ok(self.scan());
        }
        progress(0)?;
        std::thread::scope(|s| {
            let (done, rx) = std::sync::mpsc::channel();
            let catalog = &mut *self;
            let cancel = std::sync::Arc::clone(&catalog.cancel);
            let worker = std::thread::Builder::new().spawn_scoped(s, move || {
                let result = catalog.scan();
                let _ = done.send(());
                result
            })?;
            while matches!(
                rx.recv_timeout(std::time::Duration::from_millis(250)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                if let Err(e) = progress(0) {
                    cancel.store(true, Ordering::Relaxed);
                    return Err(e.into());
                }
            }
            worker
                .join()
                .map_err(|_| Error::UnsupportedCapability("structure scan worker panicked"))
        })
    }

    fn scan(&mut self) -> Option<Vec<Vec<Block>>> {
        for pack in &mut self.packs {
            pack.families(&self.cancel)?;
        }
        self.packs.iter().map(|pack| pack.scan(self)).collect()
    }
}

// The v2 index is sorted by name. Store each physical offset together
// with its 24-bit row (MAX_PACK_OBJECTS), plus the inverse permutation.
struct Index {
    start: usize,
    file: File,
    hash: HashKind,
    raw: Vec<u8>,
    order: Vec<u64>,
    inverse: Vec<u32>,
    family: Vec<u32>,
    ordinal: Vec<u32>,
    buckets: Vec<u32>,
    shift: u32,
    end: u64,
}

fn word(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*data.get(at..)?.first_chunk()?))
}

#[cfg(unix)]
fn read_at(file: &File, at: u64, out: &mut [u8]) -> Option<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(out, at).ok()
}

#[cfg(windows)]
fn read_at(file: &File, mut at: u64, mut out: &mut [u8]) -> Option<()> {
    use std::os::windows::fs::FileExt;
    while !out.is_empty() {
        let n = file.seek_read(out, at).ok()?;
        if n == 0 {
            return None;
        }
        at += n as u64;
        out = &mut out[n..];
    }
    Some(())
}

#[cfg(not(any(unix, windows)))]
fn read_at(_: &File, _: u64, _: &mut [u8]) -> Option<()> {
    None
}

impl Index {
    fn open(file: File, raw: Vec<u8>, hash: HashKind) -> Option<Self> {
        let width = hash.byte_len();
        let count = word(&raw, 1028)? as usize;
        if count == 0 || count > pack::MAX_PACK_OBJECTS {
            return None;
        }
        let names_end = 1032 + count * width;
        let large = names_end + 8 * count;
        let trailer = raw.len().checked_sub(width * 2)?;
        if large > trailer {
            return None;
        }
        let end = file.metadata().ok()?.len().checked_sub(width as u64)?;
        let mut header = [0; 12];
        read_at(&file, 0, &mut header)?;
        let mut footer = [0; 32];
        read_at(&file, end, &mut footer[..width])?;
        if &header[..8] != b"PACK\0\0\0\x02"
            || word(&header, 8)? as usize != count
            || footer[..width] != raw[trailer..trailer + width]
        {
            return None;
        }
        let shift = 32 - count.next_power_of_two().trailing_zeros().max(8);
        let mut buckets = vec![0u32; (1usize << (32 - shift)) + 1];
        let mut order = Vec::with_capacity(count);
        for row in 0..count {
            let oid = 1032 + row * width;
            if row > 0 && raw[oid - width..oid] >= raw[oid..oid + width] {
                return None;
            }
            buckets[(word(&raw, oid)? >> shift) as usize + 1] += 1;
            let small = word(&raw, names_end + 4 * (count + row))?;
            let offset = if small >> 31 == 0 {
                u64::from(small)
            } else {
                let i = (small & 0x7fff_ffff) as usize;
                if i >= (trailer - large) / 8 {
                    return None;
                }
                u64::from_be_bytes(*raw[large + 8 * i..].first_chunk()?)
            };
            if offset < 12 || offset >= end {
                return None;
            }
            order.push((offset << 24) | row as u64);
        }
        for i in 1..buckets.len() {
            buckets[i] += buckets[i - 1];
        }
        for byte in 1..=256 {
            let bucket = byte * (buckets.len() - 1) / 256;
            if buckets[bucket] != word(&raw, 4 + 4 * byte)? {
                return None;
            }
        }
        order.sort_unstable();
        if order[0] >> 24 != 12 {
            return None;
        }
        let mut inverse = vec![0; count];
        for (pos, &packed) in order.iter().enumerate() {
            inverse[(packed & MASK) as usize] = pos as u32;
        }
        Some(Self {
            start: 0,
            file,
            hash,
            raw,
            order,
            inverse,
            family: Vec::new(),
            ordinal: Vec::new(),
            buckets,
            shift,
            end,
        })
    }

    fn name(&self, row: usize) -> &[u8] {
        let w = self.hash.byte_len();
        &self.raw[1032 + row * w..1032 + (row + 1) * w]
    }

    fn position(&self, id: Oid) -> Option<u32> {
        let key = id.as_bytes();
        let b = (word(key, 0)? >> self.shift) as usize;
        let start = self.buckets[b] as usize;
        let end = self.buckets[b + 1] as usize;
        let row = if end - start <= 8 {
            (start..end).find(|&i| self.name(i) == key)?
        } else {
            let mut lo = start;
            let mut hi = end;
            while lo < hi {
                let mid = (lo + hi) / 2;
                if self.name(mid) < key {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo == end || self.name(lo) != key {
                return None;
            }
            lo
        };
        Some(self.inverse[row])
    }

    fn offset(&self, pos: usize) -> u64 {
        self.order.get(pos).map_or(self.end, |v| v >> 24)
    }

    fn row(&self, pos: usize) -> usize {
        (self.order[pos] & MASK) as usize
    }

    // GitHub packs can interleave thousands of chains. Partition the
    // dependency forest in preorder so a worker keeps just its current
    // ancestry. The first pass reads headers in physical order.
    fn families(&mut self, cancel: &AtomicBool) -> Option<()> {
        let n = self.order.len();
        let mut parents = vec![NONE; n];
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8);
        let width = n.div_ceil(workers).max(BLOCK);
        std::thread::scope(|scope| {
            let mut tasks = Vec::new();
            for (number, group) in parents.chunks_mut(width).enumerate() {
                let index = &*self;
                tasks.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            let mut reader = Reader::new(index);
                            for (offset, slot) in group.iter_mut().enumerate() {
                                if offset % 1024 == 0 && cancel.load(Ordering::Relaxed) {
                                    return None;
                                }
                                let pos = number * width + offset;
                                *slot = reader.record(pos, true)?.parent.map_or(NONE, |p| p as u32);
                            }
                            Some(())
                        })
                        .ok()?,
                );
            }
            for task in tasks {
                task.join().ok()??;
            }
            Some(())
        })?;
        store::count_work(|w| w.pack_headers += n);
        let mut first = vec![NONE; n];
        let mut sibling = vec![NONE; n];
        let mut root = NONE;
        for (pos, &p) in parents.iter().enumerate().rev() {
            let head = if p == NONE {
                &mut root
            } else {
                &mut first[p as usize]
            };
            sibling[pos] = std::mem::replace(head, pos as u32);
        }
        self.ordinal.resize(n, 0);
        self.family.reserve_exact(n);
        let mut cursor = root;
        while cursor != NONE {
            let pos = cursor as usize;
            self.ordinal[pos] = self.family.len() as u32;
            self.family.push(cursor);
            if first[pos] != NONE {
                cursor = first[pos];
            } else {
                while cursor != NONE && sibling[cursor as usize] == NONE {
                    cursor = parents[cursor as usize];
                }
                if cursor != NONE {
                    cursor = sibling[cursor as usize];
                }
            }
        }
        (self.family.len() == n).then_some(())
    }

    fn scan(&self, catalog: &Catalog) -> Option<Vec<Block>> {
        let jobs = self.order.len().div_ceil(BLOCK);
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8)
            .min(jobs);
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let checksum = std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    let split = self.raw.len() - self.hash.byte_len();
                    let (body, expected) = self.raw.split_at(split);
                    Some(hash_bytes(self.hash, body).ok()?.as_bytes() == expected)
                })
                .ok()?;
            let mut tasks = Vec::new();
            for _ in 0..workers {
                tasks.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, || {
                            let mut reader = Reader::new(self);
                            let mut blocks = Vec::new();
                            loop {
                                if catalog.cancel.load(Ordering::Relaxed) {
                                    return None;
                                }
                                let job = next.fetch_add(1, Ordering::Relaxed);
                                if job >= jobs {
                                    break;
                                }
                                blocks.push((job, reader.block(job, catalog)?));
                            }
                            Some((blocks, reader.reads))
                        })
                        .ok()?,
                );
            }
            let mut all: Vec<Block> = (0..jobs).map(|_| Block::default()).collect();
            for task in tasks {
                let (blocks, reads) = task.join().ok()??;
                store::count_work(|w| w.pack_record_reads += reads);
                for (job, block) in blocks {
                    all[job] = block;
                }
            }
            checksum.join().ok()??.then_some(all)
        })
    }
}

// Links are ordinals, never retained tree names or blob data. A commit's
// first two words are its timestamp, followed by its tree and parents.
#[derive(Default)]
struct Block {
    nodes: Vec<Node>,
    links: Vec<u32>,
    edges: Vec<u32>,
}
struct Node {
    // High two bits are the report column, followed by the inflated size.
    kind_size: u32,
    start: u32,
}

struct Base {
    pos: usize,
    kind: usize,
    size: usize,
    data: Vec<u8>,
    depth: usize,
    instructions: usize,
    entries: Vec<(u32, u32)>,
    retained: usize,
}

struct Reader<'a> {
    index: &'a Index,
    window: Vec<u8>,
    at: u64,
    stream: Inflate,
    stack: Vec<Base>,
    scratch: Vec<u8>,
    reads: usize,
}

impl<'a> Reader<'a> {
    fn new(index: &'a Index) -> Self {
        Self {
            index,
            window: Vec::new(),
            at: 0,
            stream: Inflate::new(true, 15),
            stack: Vec::new(),
            scratch: Vec::new(),
            reads: 0,
        }
    }

    fn block(&mut self, job: usize, catalog: &Catalog) -> Option<Block> {
        let begin = job * BLOCK;
        let end = (begin + BLOCK).min(self.index.order.len());
        let mut block = Block {
            nodes: Vec::with_capacity(end - begin),
            links: Vec::new(),
            edges: Vec::new(),
        };
        self.stack.clear();
        for &physical in &self.index.family[begin..end] {
            let pos = physical as usize;
            let mut obj = self.decode(pos)?;
            let links = &mut block.links;
            let start = u32::try_from(links.len()).ok()?;
            match obj.kind {
                0 => {
                    let c = Commit::parse(&obj.data, self.index.hash).ok()?;
                    let time = c.committer.seconds as u64;
                    links.extend([
                        time as u32,
                        (time >> 32) as u32,
                        catalog.position(c.tree.oid())?,
                    ]);
                    for p in c.parents {
                        links.push(catalog.position(p.oid())?);
                    }
                }
                1 => self.tree(&mut obj, links, &mut block.edges, catalog)?,
                2 => {}
                _ => links.push(
                    catalog.position(
                        object_link(&obj.data, b"object ", self.index.hash)
                            .ok()?
                            .oid(),
                    )?,
                ),
            }
            if links.len() > 16 * 1024 * 1024 {
                return None;
            }
            block.nodes.push(Node {
                kind_size: ((obj.kind as u32) << 30) | obj.size as u32,
                start,
            });
            self.push(obj)?;
        }
        // Bound retained adjacency independently of the number of objects.
        block.links.shrink_to_fit();
        block.edges.shrink_to_fit();
        let words = block.links.capacity() + block.edges.capacity();
        if catalog.words.fetch_add(words, Ordering::Relaxed) + words > 320 * 1024 * 1024 {
            return None;
        }
        Some(block)
    }

    fn push(&mut self, mut obj: Base) -> Option<()> {
        let parent = self.stack.last().map_or(0, |base| base.retained);
        obj.retained = parent + obj.data.capacity() + obj.entries.capacity() * 8;
        if obj.retained > 32 * 1024 * 1024 {
            return None;
        }
        self.stack.push(obj);
        Some(())
    }

    // A run identifies up to 255 consecutive children in this block's
    // edge pool. Reuse complete entries from both ends of the base; no
    // name hashing or lookup is needed for copied entries.
    fn tree(
        &self,
        obj: &mut Base,
        links: &mut Vec<u32>,
        edges: &mut Vec<u32>,
        catalog: &Catalog,
    ) -> Option<()> {
        let mut offset = 0;
        // Reused prefix and suffix entries must also be ordered across
        // both splice boundaries, including non-adjacent file/dir aliases.
        crate::inspection::decode_tree(&obj.data, self.index.hash).ok()?;
        let mut end = obj.size;
        let mut tail = &[][..];
        if let Some(base) = self.stack.last().filter(|b| !b.entries.is_empty()) {
            let mut prefix = 0;
            for (a, b) in obj
                .data
                .as_chunks::<64>()
                .0
                .iter()
                .zip(base.data.as_chunks::<64>().0)
            {
                if a != b {
                    break;
                }
                prefix += 64;
            }
            let n = base
                .entries
                .partition_point(|&(stop, _)| stop as usize <= prefix);
            obj.entries.extend_from_slice(&base.entries[..n]);
            offset = obj.entries.last().map_or(0, |e| e.0 as usize);
            let mut suffix = 0;
            for (a, b) in obj.data[offset..]
                .rchunks_exact(64)
                .zip(base.data[offset..].rchunks_exact(64))
            {
                if a != b {
                    break;
                }
                suffix += 64;
            }
            if suffix != 0 {
                let i = base
                    .entries
                    .partition_point(|&(stop, _)| (stop as usize) < base.size - suffix);
                let skip = base.size - base.entries[i].0 as usize;
                tail = &base.entries[i + 1..];
                end = obj.size - skip;
            }
        }
        let mut data = &obj.data[offset..end];
        while !data.is_empty() {
            let entry = next_tree_entry(&mut data, self.index.hash).ok()?;
            let id = if entry.mode == TreeMode::Gitlink {
                NONE
            } else {
                catalog.position(entry.oid)?
                    | if entry.mode == TreeMode::Tree {
                        DIRECTORY_EDGE
                    } else {
                        0
                    }
            };
            if edges.len() > MASK as usize {
                return None;
            }
            obj.entries
                .push(((end - data.len()) as u32, edges.len() as u32));
            edges.push(id);
        }
        if let Some(&(last, _)) = tail.last() {
            obj.entries.extend(
                tail.iter()
                    .map(|&(stop, id)| (obj.size as u32 - (last - stop), id)),
            );
        }
        let mut entries = obj.entries.iter().peekable();
        while let Some(&(_, start)) = entries.next() {
            let mut len = 1;
            while len < 255 && entries.next_if(|e| e.1 == start + len).is_some() {
                len += 1;
            }
            links.push((len << 24) | start);
        }
        Some(())
    }

    fn decode(&mut self, pos: usize) -> Option<Base> {
        let mut chain = Vec::new();
        let mut current = pos;
        loop {
            let record = self.record(current, false)?;
            if let Some(parent) = record.parent
                && self.stack.is_empty()
            {
                // A work block can start in the middle of a family.
                // Reconstruct its path once, bounded by the delta limit.
                if chain.len() >= 512 {
                    return None;
                }
                chain.push(current);
                current = parent;
                continue;
            }
            let obj = self.expand(current, record)?;
            let Some(child) = chain.pop() else {
                return Some(obj);
            };
            self.push(obj)?;
            current = child;
        }
    }

    fn record(&mut self, pos: usize, header_only: bool) -> Option<Record> {
        let i = self.index;
        let at = i.offset(pos);
        let end = i.offset(pos + 1);
        let len = usize::try_from(end - at).ok()?;
        if len > 32 * 1024 * 1024 {
            return None;
        }

        let buf = if self.at <= at && end - self.at <= self.window.len() as u64 {
            &self.window[(at - self.at) as usize..][..len]
        } else if header_only {
            self.at = at;
            self.window
                .resize((i.end - at).min(WINDOW.max(len) as u64) as usize, 0);
            read_at(&i.file, at, &mut self.window)?;
            &self.window[..len]
        } else {
            self.scratch.resize(len, 0);
            read_at(&i.file, at, &mut self.scratch)?;
            &self.scratch
        };
        if !header_only {
            self.reads += 1;
            let crc = word(
                &i.raw,
                1032 + i.hash.byte_len() * i.order.len() + 4 * i.row(pos),
            )?;
            if crc32fast::hash(buf) != crc {
                return None;
            }
        }
        let mut bytes = buf.iter().copied();
        let mut byte = bytes.next()?;
        let kind = codec::entry_type(byte);
        let mut size = u64::from(codec::size_nibble(byte));
        let mut shift = 4;
        while codec::varint_continues(byte) {
            byte = bytes.next()?;
            size = codec::append_size_digit(size, byte, shift).ok()?;
            shift += 7;
        }
        let size = usize::try_from(size).ok()?;
        let parent = match kind {
            1..=4 => None,
            6 => {
                byte = bytes.next()?;
                let mut distance = u64::from(codec::varint_digit(byte));
                while codec::varint_continues(byte) {
                    byte = bytes.next()?;
                    distance = codec::append_offset_digit(distance, byte).ok()?;
                }
                let target = codec::delta_base(at, distance).ok()?;
                let row = if pos > 0 && i.offset(pos - 1) == target {
                    pos - 1
                } else {
                    i.order[..pos]
                        .binary_search_by_key(&target, |x| x >> 24)
                        .ok()?
                };
                Some(row)
            }
            7 => {
                let id = Oid::from_bytes(
                    i.hash,
                    buf.get(len - bytes.len()..)?.get(..i.hash.byte_len())?,
                )
                .ok()?;
                bytes.nth(i.hash.byte_len() - 1)?;
                let parent = i.position(id)? as usize;
                if parent >= pos {
                    return None;
                }
                Some(parent)
            }
            _ => return None,
        };
        let payload = &buf[len - bytes.len()..];
        if !header_only {
            while self
                .stack
                .last()
                .is_some_and(|base| Some(base.pos) != parent)
            {
                self.stack.pop();
            }
        }
        let data = if header_only || parent.is_some() && self.stack.is_empty() {
            Vec::new()
        } else if kind == 3 {
            if size > 256 * 1024 * 1024 {
                return None;
            }
            Vec::new()
        } else {
            // The two lengths at the head of a blob delta are sufficient.
            // Leave the instructions and the blob data compressed.
            let blob = self.stack.last().is_some_and(|base| base.kind == 2);
            if size > 64 * 1024 * 1024 || !blob && size > MAX_METADATA {
                return None;
            }
            let mut out = vec![0; if blob { 24 } else { size + 1 }];
            self.stream.reset(true);
            let status = self
                .stream
                .decompress(payload, &mut out, InflateFlush::NoFlush)
                .ok()?;
            if !blob
                && (status != Status::StreamEnd
                    || self.stream.total_in() != payload.len() as u64
                    || self.stream.total_out() != size as u64)
            {
                return None;
            }
            out.truncate(self.stream.total_out() as usize);
            out
        };
        Some(Record {
            kind,
            size,
            parent,
            data,
        })
    }

    fn expand(&self, pos: usize, record: Record) -> Option<Base> {
        let Record {
            kind,
            size,
            parent,
            data,
        } = record;
        let obj = if let Some(p) = parent {
            let base = self.stack.last().filter(|b| b.pos == p)?;
            let (source, target, _) = codec::delta::decode_delta_header(&data).ok()?;
            if source != base.size
                || base.depth >= 512
                || base.instructions + size > 64 * 1024 * 1024
            {
                return None;
            }
            let data = if base.kind == 2 {
                if target > 256 * 1024 * 1024 {
                    return None;
                }
                Vec::new()
            } else {
                codec::delta::apply_delta_bounded(&base.data, &data, MAX_METADATA).ok()?
            };
            Base {
                pos,
                kind: base.kind,
                size: target,
                data,
                depth: base.depth + 1,
                instructions: base.instructions + size,
                entries: Vec::new(),
                retained: 0,
            }
        } else {
            Base {
                pos,
                kind: (kind - 1) as usize,
                size,
                data,
                depth: 0,
                instructions: 0,
                entries: Vec::new(),
                retained: 0,
            }
        };
        if obj.kind != 2 {
            let kind = [
                ObjectKind::Commit,
                ObjectKind::Tree,
                ObjectKind::Blob,
                ObjectKind::Tag,
            ][obj.kind];
            if crate::write::hash_object(self.index.hash, kind.into(), &obj.data)
                .ok()?
                .as_bytes()
                != self.index.name(self.index.row(pos))
            {
                return None;
            }
        }
        Some(obj)
    }
}
struct Record {
    kind: u8,
    size: usize,
    parent: Option<usize>,
    data: Vec<u8>,
}

impl Index {
    fn links<'a>(&self, blocks: &'a [Block], pos: usize) -> (usize, u64, &'a [u32]) {
        let pos = self.ordinal[pos] as usize;
        let block = &blocks[pos / BLOCK];
        let row = pos % BLOCK;
        let node = &block.nodes[row];
        let end = block
            .nodes
            .get(row + 1)
            .map_or(block.links.len(), |n| n.start as usize);
        (
            (node.kind_size >> 30) as usize,
            u64::from(node.kind_size & 0x3fff_ffff),
            &block.links[node.start as usize..end],
        )
    }
}

impl Catalog {
    fn report(
        &self,
        blocks: &[Vec<Block>],
        mut pending: Vec<u32>,
        references: [u64; 4],
        progress: &mut impl FnMut(usize) -> std::io::Result<()>,
    ) -> Result<RepositoryStructure, Error> {
        let empty = (0, ObjectId::null(self.packs[0].hash));
        let mut stats = RepositoryStructure {
            references,
            counts: [0; 4],
            inflated: [0; 4],
            disk: [0; 4],
            largest: [empty; 4],
            parents: empty,
            entries: empty,
        };
        let mut seen = vec![false; self.count];
        let mut blobs = Vec::new();
        // Keep the first maximum in walk order, including ties. A
        // commit is measured when popped, a tree when first discovered.
        let mut commits = BinaryHeap::new();
        let mut count = 0;
        let maximum = |slot: &mut (u64, ObjectId), value: u64, pos: usize| -> Result<(), Error> {
            if slot.1.is_null() || value > slot.0 {
                let (_, index, local) = self.locate(pos);
                *slot = (
                    value,
                    Oid::from_bytes(index.hash, index.name(index.row(local)))?.into(),
                );
            }
            Ok(())
        };
        loop {
            while let Some(p) = pending.pop() {
                let pos = p as usize;
                if std::mem::replace(&mut seen[pos], true) {
                    continue;
                }
                count += 1;
                progress(count)?;
                let (slot, index, local) = self.locate(pos);
                let (kind, size, links) = index.links(&blocks[slot], local);
                stats.counts[kind] += 1;
                stats.inflated[kind] += size;
                if kind != 1 || size != 0 {
                    stats.disk[kind] += index.offset(local + 1) - index.offset(local);
                }
                if kind == 0 {
                    let time = u64::from(links[0]) | (u64::from(links[1]) << 32);
                    commits.push((time as i64, Reverse(count), pos));
                } else {
                    maximum(&mut stats.largest[kind], size, pos)?;
                    if kind == 1 {
                        let edges = &blocks[slot][index.ordinal[local] as usize / BLOCK].edges;
                        let mut entries = 0;
                        for &run in links.iter().rev() {
                            let start = (run & MASK as u32) as usize;
                            let len = (run >> 24) as usize;
                            entries += len;
                            for &edge in edges[start..start + len].iter().rev() {
                                if edge == NONE {
                                    continue;
                                }
                                let id = edge & !DIRECTORY_EDGE;
                                if seen[id as usize] {
                                    continue;
                                }
                                if edge & DIRECTORY_EDGE != 0 {
                                    pending.push(id);
                                } else {
                                    blobs.push(id);
                                }
                            }
                        }
                        // Pop direct blobs before descending. This also
                        // preserves the first maximum across delta runs.
                        pending.append(&mut blobs);
                        maximum(&mut stats.entries, entries as u64, pos)?;
                    } else {
                        pending.extend_from_slice(links);
                    }
                }
            }
            let Some((_, _, pos)) = commits.pop() else {
                break;
            };
            let (slot, index, local) = self.locate(pos);
            let (_, size, links) = index.links(&blocks[slot], local);
            maximum(&mut stats.largest[0], size, pos)?;
            maximum(&mut stats.parents, (links.len() - 3) as u64, pos)?;
            pending.extend(links[2..].iter().rev().copied());
        }
        Ok(stats)
    }
}
