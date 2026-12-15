//! Bounded, positional access to v2 indexes for point reads. Inventory,
//! maintenance and verification use the full, checksummed Index parser.
use super::{
    Anchor, Entry, Error, FANOUT_SIZE, File, HashKind, LARGE, Oid, PACK_HEADER, file_read_exact_at,
    wide, word,
};

const START: usize = 8 + FANOUT_SIZE;

pub(in crate::store) struct PointIndex {
    file: File,
    fanout: [usize; 257],
    pub(in crate::store) pack_hash: Oid,
    large: usize,
    first_row: usize,
    page: Vec<u8>,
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
        if &header[..8] != b"\xfftOc\0\0\0\x02" {
            return Err(Error::Unsupported("pack index format other than v2"));
        }
        let mut fanout = [0; 257];
        for i in 0..256 {
            fanout[i + 1] = word(&header, 8 + i * 4)? as usize;
            if fanout[i + 1] < fanout[i] {
                return Err(Error::Malformed("object index fanout"));
            }
        }
        let width = hash.byte_len();
        let count = fanout[256];
        let min = START as u64 + (width + 8) as u64 * count as u64 + (2 * width) as u64;
        let large = meta
            .len
            .checked_sub(min)
            .ok_or(Error::Malformed("short pack index"))? as usize;
        if !large.is_multiple_of(8) || large / 8 > count {
            return Err(Error::Malformed("pack index large offsets"));
        }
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
            large,
            first_row: 0,
            page: Vec::new(),
        })
    }

    pub(in crate::store) fn count(&self) -> usize {
        self.fanout[256]
    }

    fn id(&mut self, row: usize) -> Result<Oid, Error> {
        let hash = self.pack_hash.kind();
        let width = hash.byte_len();
        if let Some(relative) = row.checked_sub(self.first_row)
            && relative < self.page.len() / width
        {
            return Ok(Oid::from_bytes(
                hash,
                &self.page[relative * width..][..width],
            )?);
        }
        let mut bytes = [0; 32];
        file_read_exact_at(
            &mut self.file,
            &mut bytes[..width],
            (START + row * width) as u64,
        )?;
        Ok(Oid::from_bytes(hash, &bytes[..width])?)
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
            let rows = 4096 / width;
            let start = estimate.saturating_sub(rows / 2).max(lo);
            let end = (start + rows).min(hi);
            self.page.resize((end - start) * width, 0);
            file_read_exact_at(
                &mut self.file,
                &mut self.page,
                (START + start * width) as u64,
            )?;
            self.first_row = start;
            if &self.page[..width] >= bytes {
                hi = start;
            } else if &self.page[self.page.len() - width..] < bytes {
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
                let mut end = n;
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
        let mut buf = [0; 8];
        file_read_exact_at(&mut self.file, &mut buf[..4], (start + row * 4) as u64)?;
        let value = word(&buf, 0)?;
        let offset = if value & LARGE == 0 {
            u64::from(value)
        } else {
            let pos = (value & !LARGE) as usize;
            if pos >= self.large / 8 {
                return Err(Error::Malformed("pack index large offset index"));
            }
            let at = start + self.count() * 4 + pos * 8;
            file_read_exact_at(&mut self.file, &mut buf, at as u64)?;
            wide(&buf, 0)?
        };
        if offset < PACK_HEADER {
            return Err(Error::Malformed("pack index offset"));
        }
        let crc = START + self.count() * id.kind().byte_len() + row * 4;
        file_read_exact_at(&mut self.file, &mut buf[..4], crc as u64)?;
        let mut entry = Entry::from_offset(offset, Some(id));
        entry.stream_crc = Some(word(&buf, 0)?);
        Ok(Some(entry))
    }
}
