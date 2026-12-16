//! Bounded, positional access to v2 indexes for point reads. Inventory,
//! maintenance and verification use the full, checksummed Index parser.
use super::{
    Anchor, Entry, Error, FANOUT_SIZE, File, HashKind, LARGE, Oid, PACK_HEADER, file_read_exact_at,
    wide, word,
};

// At most 64 KiB per open point index. Pages are aligned within a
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
    #[cfg(test)]
    page_reads: usize,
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
            #[cfg(test)]
            page_reads: 0,
        })
    }

    pub(in crate::store) fn count(&self) -> usize {
        self.fanout[256]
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
            #[cfg(test)]
            {
                self.page_reads += 1;
            }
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
            if self.id(start)?.as_bytes() >= bytes {
                hi = start;
            } else if self.id(end - 1)?.as_bytes() < bytes {
                lo = end;
            } else {
                lo = start;
                hi = end;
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
        id_at: impl Fn(u32) -> Oid,
    ) -> Result<(), Error> {
        if pending.len() <= 64 {
            for pos in pending {
                let id = id_at(*pos);
                let row = self.lower_bound(id)?;
                if row < self.count() && self.id(row)? == id {
                    *pos = u32::MAX;
                }
            }
            return Ok(());
        }
        let width = self.pack_hash.kind().byte_len();
        use std::io::{Read, Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(START as u64))?;
        const ROWS: usize = 32_768;
        let mut block = vec![0; width * ROWS];
        let mut positions = pending.iter_mut().peekable();
        for row in (0..self.count()).step_by(ROWS) {
            let n = (self.count() - row).min(ROWS);
            let bytes = &mut block[..n * width];
            self.file.read_exact(bytes)?;
            let mut first = 0;
            while let Some(pos) = positions.peek_mut() {
                let id = id_at(**pos);
                if id.as_bytes() > &bytes[bytes.len() - width..] {
                    break;
                }
                // Consecutive graph IDs are often only a few rows apart.
                // Bracket the next one from the previous lower bound before
                // binary searching, without assuming uniform distribution.
                let mut step = 1;
                let mut end = (first + step).min(n);
                while end < n && &bytes[(end - 1) * width..][..width] < id.as_bytes() {
                    first = end;
                    step *= 2;
                    end = (first + step).min(n);
                }
                while first < end {
                    let mid = (first + end) / 2;
                    if &bytes[mid * width..][..width] < id.as_bytes() {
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

    pub(in crate::store) fn find(&mut self, id: Oid) -> Result<Option<Entry>, Error> {
        let row = self.lower_bound(id)?;
        if row == self.count() || self.id(row)? != id {
            return Ok(None);
        }
        let start = START + self.count() * (id.kind().byte_len() + 4);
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
        let crc = START + self.count() * id.kind().byte_len();
        let mut entry = Entry::from_offset(offset, Some(id));
        entry.stream_crc = Some(word(self.record(crc, self.count(), 4, row)?, 0)?);
        Ok(Some(entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            for row in (0..65536).step_by(769) {
                assert!(index.find(oid(row)?)?.is_some());
            }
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
        }
        Ok(())
    }
}
