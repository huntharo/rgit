//! Bounded, positional access to v2 indexes for point reads. Inventory,
//! maintenance and verification use the full, checksummed Index parser.
use super::{
    Anchor, Entry, Error, FANOUT_SIZE, File, HashKind, LARGE, Oid, PACK_HEADER, file_read_exact_at,
    wide, word,
};

// The initial LRU holds at most 64 KiB per index. Pages align within a
// table so an OID or offset never straddles a page boundary.
const PAGE_BYTES: usize = 4096;
const MAX_PAGES: usize = 16;
const START: usize = 8 + FANOUT_SIZE;

pub(in crate::store) struct PointIndex {
    file: File,
    fanout: [usize; 257],
    pub(in crate::store) pack_hash: Oid,
    large_rows: usize,
    pages: Vec<(usize, Vec<u8>)>,
    page_reads: usize,
    promote_len: usize,
    resident: Option<std::sync::Arc<crate::fsx::Snapshot>>,
    // Loaded only by on-disk size queries. An empty snapshot means absent.
    reverse: Option<std::sync::Arc<Vec<u8>>>,
}

impl PointIndex {
    pub(in crate::store) fn open(
        dir: &Anchor,
        name: &[u8],
        hash: HashKind,
        budget: &mut usize,
    ) -> Result<Self, Error> {
        let (mut file, meta) = dir.open_read(name)?;
        if meta.len > (*budget).min(super::super::odb::PACK_INDEX_LIMIT) as u64 {
            return Err(Error::Limit("repository file size"));
        }
        let len = meta.len as usize;
        *budget -= len;
        let mut header = [0; START];
        file_read_exact_at(&mut file, &mut header, 0)?;
        let (_, large_rows) = super::index_layout(&header, hash, meta.len)?;
        let mut fanout = [0; 257];
        for i in 0..256 {
            fanout[i + 1] = word(&header, 8 + i * 4)? as usize;
            if fanout[i + 1] < fanout[i] {
                return Err(Error::Malformed("object index fanout"));
            }
        }
        let width = hash.byte_len();
        let mut trailer = [0; 32];
        file_read_exact_at(&mut file, &mut trailer[..width], (len - 2 * width) as u64)?;
        let pack_hash = Oid::from_bytes(hash, &trailer[..width])?;
        if name
            .strip_prefix(b"pack-")
            .and_then(|n| n.strip_suffix(b".idx"))
            != Some(&pack_hash.to_hex()?[..])
        {
            return Err(Error::Checksum("pack index name"));
        }
        Ok(Self {
            file,
            fanout,
            pack_hash,
            large_rows,
            pages: Vec::new(),
            page_reads: 0,
            promote_len: 0,
            resident: None,
            reverse: None,
        })
    }

    // History workers share the exact validated file and any promoted
    // tables. Only the primary session may spend the promotion budget.
    #[cfg(unix)]
    pub(in crate::store) fn history_reader(&self) -> std::io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            fanout: self.fanout,
            pack_hash: self.pack_hash,
            large_rows: self.large_rows,
            pages: Vec::new(),
            page_reads: 0,
            promote_len: 0,
            resident: self.resident.clone(),
            reverse: self.reverse.clone(),
        })
    }

    pub(in crate::store) fn count(&self) -> usize {
        self.fanout[256]
    }

    /// A long walk can revisit every index page many times in random order.
    /// Reserve from a catalog-wide allowance, but pay for the contiguous
    /// tables only after the small LRU has read as many pages as they hold.
    /// Reading one page costs about what copying one page of the tables
    /// does, so a walk never pays much more than twice its cheapest choice.
    pub(in crate::store) fn allow_resident(&mut self, budget: &mut usize) {
        let len = self.count() * (self.pack_hash.kind().byte_len() + 8) + self.large_rows * 8;
        if len <= *budget {
            self.promote_len = len;
            *budget -= len;
        }
    }

    fn record(
        &mut self,
        table: usize,
        rows: usize,
        width: usize,
        row: usize,
    ) -> Result<&[u8], Error> {
        if row >= rows {
            return Err(Error::Malformed("pack index row"));
        }
        if self.promote_len != 0 && self.page_reads >= (self.promote_len / PAGE_BYTES).max(128) {
            let file = &mut self.file;
            let tables = crate::fsx::filled(self.promote_len, |tables| {
                file_read_exact_at(file, tables, START as u64)
            })?;
            self.resident = Some(std::sync::Arc::new(tables));
            self.pages.clear();
            self.promote_len = 0;
        }
        if self.resident.is_some() {
            let offset = table - START + row * width;
            return self
                .resident
                .as_deref()
                .and_then(|tables| tables.get(offset..offset + width))
                .ok_or(Error::Malformed("pack index row"));
        }
        let per_page = PAGE_BYTES / width;
        let first = row - row % per_page;
        let at = table + first * width;
        if let Some(pos) = self.pages.iter().position(|(key, _)| *key == at) {
            self.pages[..=pos].rotate_right(1);
        } else {
            let mut data = if self.pages.len() == MAX_PAGES {
                self.pages.pop().map(|(_, data)| data).unwrap_or_default()
            } else {
                Vec::new()
            };
            data.resize((rows - first).min(per_page) * width, 0);
            file_read_exact_at(&mut self.file, &mut data, at as u64)?;
            self.page_reads += 1;
            self.pages.insert(0, (at, data));
        }
        let start = (row - first) * width;
        Ok(&self.pages[0].1[start..start + width])
    }

    fn id(&mut self, row: usize) -> Result<Oid, Error> {
        let hash = self.pack_hash.kind();
        let bytes = self.record(START, self.count(), hash.byte_len(), row)?;
        Ok(Oid::from_bytes(hash, bytes)?)
    }

    fn lower_bound(&mut self, id: Oid) -> Result<usize, Error> {
        let first = id.as_bytes()[0] as usize;
        let (mut lo, mut hi) = (self.fanout[first], self.fanout[first + 1]);
        // After promotion, compare borrowed names in place without
        // re-entering the page cache or constructing intermediate OIDs.
        if let Some(resident) = &self.resident {
            let width = self.pack_hash.kind().byte_len();
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if &resident[mid * width..][..width] < id.as_bytes() {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            return Ok(lo);
        }
        // Hashes are usually close to uniformly distributed within the
        // first-byte bucket. Prefetch a small interval at the estimated
        // rank. Bounds, not the estimate, determine the actual answer.
        if lo < hi {
            let bytes = id.as_bytes();
            let fraction = u64::from(u16::from_be_bytes([bytes[1], bytes[2]]));
            let estimate = lo + (((hi - lo) as u64 * fraction) >> 16) as usize;
            let width = self.pack_hash.kind().byte_len();
            let rows = PAGE_BYTES / width;
            let page = estimate - estimate % rows;
            let start = page.max(lo);
            let end = (page + rows).min(hi);
            // The entire estimated interval is in one page. Compare
            // native hash bytes there without re-probing the page cache
            // or constructing an OID at each binary search step.
            self.record(START, self.count(), width, start)?;
            // This very read can promote the index and clear the LRU.
            let data = match &self.resident {
                None => self.pages[0].1.as_slice(),
                Some(resident) => &resident[page * width..],
            };
            let at = |row: usize| {
                let offset = (row - page) * width;
                &data[offset..offset + width]
            };
            if at(start) >= bytes {
                hi = start;
            } else if at(end - 1) < bytes {
                lo = end;
            } else {
                lo = start + 1;
                hi = end - 1;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if at(mid) < bytes {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                return Ok(lo);
            }
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.id(mid)?.as_bytes() < id.as_bytes() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    pub(in crate::store) fn prefix(
        &mut self,
        id: Oid,
        digits: usize,
        mut visit: impl FnMut(Oid) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let whole = digits / 2;
        let prefix = id.as_bytes();
        for row in self.lower_bound(id)?..self.count() {
            let found = self.id(row)?;
            let bytes = found.as_bytes();
            if !bytes.starts_with(&prefix[..whole])
                || (digits % 2 == 1 && bytes[whole] & 0xf0 != prefix[whole])
            {
                break;
            }
            visit(found)?;
        }
        Ok(())
    }

    pub(in crate::store) fn mark_present(
        &mut self,
        pending: &mut [u32],
        id_at: impl Fn(u32) -> Oid + Sync,
    ) -> Result<(), Error> {
        let width = self.pack_hash.kind().byte_len();
        let count = self.count();
        // A small date-ordered page may settle hundreds of extra parent
        // rows. Avoid streaming a multi-hundred-MiB name table to check
        // them. Allow four pages per lookup for interpolation misses, and
        // cap random reads even for very large or skewed fanout buckets.
        let sparse = (count / (4 * (PAGE_BYTES / width))).clamp(64, 2048);
        if pending.len() <= sparse {
            for pos in pending {
                if self.contains(id_at(*pos))? {
                    *pos = u32::MAX;
                }
            }
            return Ok(());
        }
        // Disjoint fanout ranges share the held index via positional reads.
        // Each requested ID belongs to one range. No worker scans a second
        // worker's rows, even with uneven bucket sizes.
        #[cfg(unix)]
        if pending.len() >= 4096 && count >= 65_536 {
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(6));
            return std::thread::scope(|scope| {
                let mut tasks = Vec::new();
                let mut rest = pending;
                let id_at = &id_at;
                for i in 0..workers {
                    let end = (i + 1) * 256 / workers;
                    let split =
                        rest.partition_point(|&pos| usize::from(id_at(pos).as_bytes()[0]) < end);
                    let (ids, tail) = rest.split_at_mut(split);
                    rest = tail;
                    let rows = self.fanout[i * 256 / workers]..self.fanout[end];
                    if ids.is_empty() || rows.is_empty() {
                        continue;
                    }
                    let mut file = self.file.try_clone()?;
                    tasks.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        Self::mark_rows(&mut file, rows, width, ids, id_at)
                    })?);
                }
                for task in tasks {
                    task.join()
                        .map_err(|_| Error::Malformed("pack coverage worker failed"))??;
                }
                Ok(())
            });
        }
        Self::mark_rows(&mut self.file, 0..count, width, pending, &id_at)
    }

    fn mark_rows(
        file: &mut File,
        rows: std::ops::Range<usize>,
        width: usize,
        pending: &mut [u32],
        id_at: &impl Fn(u32) -> Oid,
    ) -> Result<(), Error> {
        const ROWS: usize = 32_768;
        let mut block = vec![0; width * ROWS.min(rows.len())];
        // Small incremental packs can be dwarfed by the pending graph.
        // Search the sorted graph suffix for each pack name in that case.
        // Advance past every hit so the sentinel never enters a later search.
        if rows.len() <= ROWS && rows.len() <= pending.len() / 8 {
            file_read_exact_at(file, &mut block, (START + rows.start * width) as u64)?;
            let mut rest = pending;
            for name in block.chunks_exact(width) {
                let i = rest.partition_point(|&pos| id_at(pos).as_bytes() < name);
                rest = &mut rest[i..];
                // Distinct positions can request the same object. Consume
                // the entire equal run before moving to the next pack name.
                while let Some(first) = rest.first_mut()
                    && id_at(*first).as_bytes() == name
                {
                    *first = u32::MAX;
                    rest = &mut rest[1..];
                }
                if rest.is_empty() {
                    break;
                }
            }
            return Ok(());
        }
        let mut positions = pending.iter_mut().peekable();
        let end = rows.end;
        for row in rows.step_by(ROWS) {
            let n = (end - row).min(ROWS);
            let bytes = &mut block[..n * width];
            file_read_exact_at(file, bytes, (START + row * width) as u64)?;
            let mut first = 0;
            while let Some(pos) = positions.peek_mut() {
                let id = id_at(**pos);
                if id.as_bytes() > &bytes[bytes.len() - width..] {
                    break;
                }
                // Consecutive graph IDs are often only a few rows apart.
                // Bracket the next one from the previous lower bound before
                // binary searching, without assuming uniform distribution.
                // Almost all probes differ in the first word. Even for
                // colliding prefixes the full name orders the search.
                let key = word(id.as_bytes(), 0)?;
                let before = |i: usize| -> Result<bool, Error> {
                    let at = i * width;
                    let prefix = word(bytes, at)?;
                    Ok(prefix < key || (prefix == key && &bytes[at..][..width] < id.as_bytes()))
                };
                let mut step = 1;
                let mut end = (first + step).min(n);
                while end < n && before(end - 1)? {
                    first = end;
                    step *= 2;
                    end = (first + step).min(n);
                }
                while first < end {
                    let mid = (first + end) / 2;
                    if before(mid)? {
                        first = mid + 1;
                    } else {
                        end = mid;
                    }
                }
                if first < n && &bytes[first * width..][..width] == id.as_bytes() {
                    **pos = u32::MAX;
                }
                positions.next();
            }
            if positions.peek().is_none() {
                break;
            }
        }
        Ok(())
    }

    /// Whether the index lists `id`. This needs only the name table, where
    /// [`Self::find`] also reads a page of the offset and checksum tables.
    pub(in crate::store) fn contains(&mut self, id: Oid) -> Result<bool, Error> {
        let row = self.lower_bound(id)?;
        Ok(row < self.count() && self.id(row)? == id)
    }

    pub(in crate::store) fn find(&mut self, id: Oid) -> Result<Option<Entry>, Error> {
        let row = self.lower_bound(id)?;
        if row == self.count() || self.id(row)? != id {
            return Ok(None);
        }
        let offset = self.offset(row)?;
        let crc = START + self.count() * id.kind().byte_len();
        let mut entry = Entry::from_offset(offset, Some(id));
        entry.stream_crc = Some(word(self.record(crc, self.count(), 4, row)?, 0)?);
        Ok(Some(entry))
    }

    fn offset(&mut self, row: usize) -> Result<u64, Error> {
        let start = START + self.count() * (self.pack_hash.kind().byte_len() + 4);
        let value = word(self.record(start, self.count(), 4, row)?, 0)?;
        let offset = if value & LARGE == 0 {
            u64::from(value)
        } else {
            let pos = (value & !LARGE) as usize;
            if pos >= self.large_rows {
                return Err(Error::Malformed("pack index large offset index"));
            }
            let at = start + self.count() * 4;
            wide(self.record(at, self.large_rows, 8, pos)?, 0)?
        };
        if offset < PACK_HEADER {
            return Err(Error::Malformed("pack index offset"));
        }
        Ok(offset)
    }

    /// A checksummed .rev maps physical ordinals to forward index rows.
    /// Validate the selected interval against the pack CRC at the caller.
    pub(in crate::store) fn record_end(
        &mut self,
        dir: &Anchor,
        offset: u64,
        pack_end: u64,
    ) -> Result<Option<u64>, Error> {
        let hash = self.pack_hash.kind();
        let count = self.count();
        if self.reverse.is_none() {
            let name = [b"pack-", self.pack_hash.to_hex()?.as_slice(), b".rev"].concat();
            let end = 12 + count * 4;
            let raw = super::super::read_optional(dir, &name, end + 2 * hash.byte_len())?;
            if let Some(bytes) = &raw {
                let data = super::verify_index(hash, bytes)?;
                super::reverse_rows(data, self.pack_hash, count)?;
            }
            self.reverse = Some(std::sync::Arc::new(raw.unwrap_or_default()));
        }
        let Some(reverse) = self.reverse.clone().filter(|data| !data.is_empty()) else {
            return Ok(None);
        };
        let mut at = |order| self.offset(word(&reverse, 12 + order * 4)? as usize);
        let (mut lo, mut hi) = (0, count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match at(mid)?.cmp(&offset) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let end = if mid + 1 == count {
                        pack_end
                    } else {
                        at(mid + 1)?
                    };
                    return Ok(Some(end));
                }
            }
        }
        Err(Error::Malformed("pack reverse index"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_pack_coverage_does_not_probe_every_graph_position()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        // A small incremental pack and a much larger graph. All names
        // share a four-byte prefix, so a prefix test alone is insufficient.
        for width in [20, 32] {
            let oid = |pos: u32| {
                let mut bytes = [0; 32];
                bytes[width - 4..width].copy_from_slice(&pos.to_be_bytes());
                if width == 20 {
                    Oid::Sha1(bytes[..20].try_into().unwrap_or_default())
                } else {
                    Oid::Sha256(bytes)
                }
            };
            let mut file = tempfile::tempfile()?;
            file.write_all(&[0; START])?;
            let present = [0, 1, 9, 2048, 4095, 65535];
            for pos in present {
                file.write_all(oid(pos).as_bytes())?;
            }
            for size in [1024u32, 2048, 4096] {
                let probes = std::cell::Cell::new(0);
                let mut pending: Vec<_> = (0..size).collect();
                PointIndex::mark_rows(&mut file, 0..present.len(), width, &mut pending, &|pos| {
                    probes.set(probes.get() + 1);
                    oid(pos)
                })?;
                for (i, &pos) in pending.iter().enumerate() {
                    let i = i as u32;
                    assert_eq!(pos, if present.contains(&i) { u32::MAX } else { i });
                }
                assert!(probes.get() <= present.len() * (size.ilog2() as usize + 2));
            }
            // Repeated hits and misses interleave, including a final hit
            // that exhausts the pending suffix before the pack ends.
            let mut pending: Vec<_> = (0..100).collect();
            PointIndex::mark_rows(&mut file, 0..present.len(), width, &mut pending, &|pos| {
                oid(pos / 10)
            })?;
            for (i, &pos) in pending.iter().enumerate() {
                let i = i as u32;
                assert_eq!(
                    pos,
                    if present.contains(&(i / 10)) {
                        u32::MAX
                    } else {
                        i
                    }
                );
            }
        }
        Ok(())
    }

    #[test]
    fn sparse_large_index_checks_lengths_before_reading_tables()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;

        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let width = hash.byte_len();
            let name = format!("pack-{}.idx", "00".repeat(width));
            let count = 2_500_000u32;
            let size = START + count as usize * (width + 8) + 2 * width;
            let mut file = File::create(dir.path().join(&name))?;
            file.write_all(b"\xfftOc\0\0\0\x02")?;
            file.write_all(&[0; FANOUT_SIZE - 4])?;
            file.write_all(&count.to_be_bytes())?;
            file.set_len(size as u64)?;
            let mut budget = size;
            // Only check the layout. The sparse body is not an authenticated
            // object table and must never be used for a full inventory.
            let index = PointIndex::open(&anchor, name.as_bytes(), hash, &mut budget)?;
            assert_eq!(index.count(), count as usize);
            assert_eq!(index.page_reads, 0);
            assert_eq!(budget, 0);
            drop(index);
            file.set_len(size as u64 - 1)?;
            assert!(matches!(
                crate::store::pack::read_index(&anchor, name.as_bytes(), hash, size),
                Err(Error::Malformed("pack index length"))
            ));
            assert!(crate::store::midx::read(&anchor, name.as_bytes(), hash, size).is_err());
            assert!(crate::store::bitmap::read(&anchor, name.as_bytes()).is_err());
        }
        Ok(())
    }

    #[test]
    fn repeated_point_queries_reuse_oid_crc_and_large_offset_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let width = hash.byte_len();
            let name = format!("pack-{}.idx", "00".repeat(width));
            // 256 rows per fanout bucket, every offset in the 64-bit table.
            let mut bytes = b"\xfftOc\0\0\0\x02".to_vec();
            for bucket in 1..=256u32 {
                bytes.extend_from_slice(&(bucket * 256).to_be_bytes());
            }
            let oid = |row: u32| {
                let mut data = [0u8; 32];
                data[..2].copy_from_slice(&(row as u16).to_be_bytes());
                Oid::from_bytes(hash, &data[..width]).map_err(Error::from)
            };
            for row in 0..65536 {
                bytes.extend_from_slice(oid(row)?.as_bytes());
            }
            for row in 0..65536u32 {
                bytes.extend_from_slice(&row.to_be_bytes());
            }
            for row in 0..65536 {
                bytes.extend_from_slice(&(LARGE | row).to_be_bytes());
            }
            for row in 0..65536u64 {
                bytes.extend_from_slice(&((1u64 << 33) + row).to_be_bytes());
            }
            let table_bytes = bytes.len() - START;
            bytes.resize(bytes.len() + 2 * width, 0);
            std::fs::write(dir.path().join(&name), bytes)?;
            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let mut budget = 4 * 1024 * 1024;
            let mut index = PointIndex::open(&anchor, name.as_bytes(), hash, &mut budget)?;
            for rounds in [10, 100] {
                for _ in 0..rounds {
                    for row in [17, 2105, 65535] {
                        let entry = index.find(oid(row)?)?.ok_or("missing row")?;
                        assert_eq!(entry.stream_crc, Some(row));
                        assert_eq!(entry.offset, (1u64 << 33) + u64::from(row));
                    }
                }
                assert_eq!(index.page_reads, 12);
            }
            // A membership test never touches the offset or CRC tables.
            let mut budget = 4 * 1024 * 1024;
            let mut names = PointIndex::open(&anchor, name.as_bytes(), hash, &mut budget)?;
            for row in [17, 2105, 65535] {
                assert!(names.contains(oid(row)?)?);
            }
            assert_eq!(names.page_reads, 3);
            let mut absent = oid(17)?.as_bytes().to_vec();
            absent[width - 1] = 1;
            assert!(!names.contains(Oid::from_bytes(hash, &absent).map_err(crate::Error::from)?)?);
            assert_eq!(names.page_reads, 3);
            for row in (0..65536).step_by(769) {
                assert!(index.find(oid(row)?)?.is_some());
            }
            // Crossing 64 probes must not switch a sparse query to a full
            // index scan. Every requested name lives in a different page.
            let probes = (0..70)
                .map(|i| oid(i * 900))
                .collect::<Result<Vec<_>, _>>()?;
            let mut sparse: Vec<_> = (0..70).collect();
            let before = names.page_reads;
            names.mark_present(&mut sparse, |pos| probes[pos as usize])?;
            assert!(sparse.iter().all(|&pos| pos == u32::MAX));
            // The first page is cached. A lower bound at a page edge
            // may additionally inspect its predecessor in this bucket.
            let reads = names.page_reads - before;
            assert!(
                (69..=2 * probes.len()).contains(&reads),
                "{hash:?}: {reads}"
            );
            let mut pending: Vec<u32> = (0..65536).step_by(17).collect();
            let ids = pending
                .iter()
                .copied()
                .map(oid)
                .collect::<Result<Vec<_>, _>>()?;
            index.mark_present(&mut pending, |pos| ids[pos as usize / 17])?;
            assert!(pending.iter().all(|&pos| pos == u32::MAX));
            assert_eq!(index.pages.len(), MAX_PAGES);
            assert!(index.page_reads > MAX_PAGES);

            // A wide, shuffled traversal pays for the tables once, but
            // ordinary point readers keep their original page limit.
            let mut budget = 4 * 1024 * 1024;
            index.allow_resident(&mut budget);
            assert_eq!(budget, 4 * 1024 * 1024 - table_bytes);
            // The tables stay on disk until the walk has read as many pages
            // as they hold: a short walk never pays for the whole index.
            let table_pages = table_bytes / PAGE_BYTES;
            for n in 0.. {
                // One lookup reads at most a few name pages and one page
                // of each other table.
                if index.page_reads + 8 >= table_pages {
                    break;
                }
                let row = (n * 7919) % 65536;
                let entry = index.find(oid(row)?)?.ok_or("missing early row")?;
                assert_eq!(entry.stream_crc, Some(row));
                assert!(index.resident.is_none(), "{hash:?}: {}", index.page_reads);
            }
            for passes in [1, 2, 4] {
                for n in 0..passes * 1024 {
                    let row = (n * 7919) % 65536;
                    let entry = index.find(oid(row)?)?.ok_or("missing random row")?;
                    assert_eq!(entry.stream_crc, Some(row));
                    assert_eq!(entry.offset, (1u64 << 33) + u64::from(row));
                }
                let resident = index.resident.as_ref().ok_or("tables stayed on disk")?;
                assert_eq!(budget + resident.len(), 4 * 1024 * 1024);
                assert_eq!(index.page_reads, table_pages);
                assert!(index.pages.is_empty());
            }

            #[cfg(unix)]
            for _ in 0..4 {
                let mut reader = index.history_reader()?;
                assert!(matches!(
                    (&reader.resident, &index.resident),
                    (Some(a), Some(b)) if std::sync::Arc::ptr_eq(a, b)
                ));
                for row in (0..65536).step_by(131) {
                    assert_eq!(
                        reader.find(oid(row)?)?.ok_or("worker miss")?.stream_crc,
                        Some(row)
                    );
                }
                assert_eq!(reader.page_reads, 0);
            }
            // Cover every fanout boundary with a mix of hits and misses.
            let mut positions = (0..8192).collect::<Vec<u32>>();
            let queries = positions
                .iter()
                .map(|&n| {
                    let mut data = [0u8; 32];
                    data[..2].copy_from_slice(&((n * 8) as u16).to_be_bytes());
                    data[2] = (n % 2) as u8;
                    Oid::from_bytes(hash, &data[..width]).map_err(Error::from)
                })
                .collect::<Result<Vec<_>, _>>()?;
            index.mark_present(&mut positions, |pos| queries[pos as usize])?;
            for (n, &pos) in positions.iter().enumerate() {
                assert_eq!(pos, if n % 2 == 0 { u32::MAX } else { n as u32 });
            }
        }
        Ok(())
    }
}
