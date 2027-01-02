//! Bounded, positional `O(log n)` access to Git multi-pack indexes (v1/v2)
//! for point and batch reads without loading the full MIDX file into RAM.
//! Full verification, maintenance, and bitmap loading retain the checksummed
//! `Midx` parser.
use std::{collections::BTreeSet, fs::File, sync::Arc};

use rgit_kernel::commit_graph::hash_version;

use crate::fsx::{Anchor, Snapshot};

use super::{
    super::pack::{
        FANOUT_SIZE, LARGE, MAX_POSITIONAL_INDEX_BYTES, PACK_HEADER, positional_object_count, wide,
        word,
    },
    Error, HashKind, Midx, Oid,
};

fn file_read_exact_at(file: &mut File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    super::super::pack::file_read_exact_at(file, buf, offset)?;
    super::super::odb::count_bytes(|perf| perf.point_index_bytes += buf.len());
    Ok(())
}

// Match PointIndex's bounded 64 KiB cold LRU, scaling adaptively up to
// 4 MiB (1024 pages) on sustained walks while keeping multi-hundred-MiB
// Chromium MIDX files strictly memory-bounded.
const PAGE_BYTES: usize = 4096;
const MAX_PAGES: usize = 16;
const ADAPTIVE_MAX_PAGES: usize = 1024;
const WORKER_ADAPTIVE_MAX_PAGES: usize = 512;
const CENTER_PROBE_BYTES: usize = 8192;
const PROMOTE_BENEFICIAL_CAP: usize = 96 * 1024 * 1024;

struct ResidentMidxTables {
    oidl: Snapshot,
    ooff: Snapshot,
    loff: Option<Snapshot>,
}

pub(crate) struct PointMidx {
    file: Option<File>,
    pack_dir: Anchor,
    name: Vec<u8>,
    checksum: Oid,
    expected_len: u64,
    hash: HashKind,
    names: Vec<Vec<u8>>,
    fanout: [usize; 257],
    oidl_start: u64,
    ooff_start: u64,
    loff: Option<(u64, usize)>,
    pages: Vec<(u64, Vec<u8>)>,
    page_index: std::collections::HashMap<u64, usize, super::super::odb::OdbKeyBuildHasher>,
    page_used: Vec<bool>,
    clock_hand: usize,
    page_cap: usize,
    probe_buf: Vec<u8>,
    probe_range: Option<(usize, usize)>,
    page_reads: usize,
    prefix_hint: Option<(usize, usize)>,
    promote_len: usize,
    resident: Option<Arc<ResidentMidxTables>>,
}

impl PointMidx {
    pub(in crate::store) fn open(
        dir: &Anchor,
        name: &[u8],
        hash: HashKind,
        pack_limit: usize,
        expected_checksum: Option<Oid>,
        budget: &mut u64,
    ) -> Result<Self, Error> {
        let (mut file, meta) = dir.open_read(name)?;
        if meta.len > (*budget).min(MAX_POSITIONAL_INDEX_BYTES) {
            return Err(Error::Limit("repository file size"));
        }
        *budget -= meta.len;

        let width = hash.byte_len();
        let body_len = meta
            .len
            .checked_sub(width as u64)
            .ok_or(Error::Malformed("multi-pack-index trailer"))?;
        if body_len < 12 {
            return Err(Error::Malformed("multi-pack-index header"));
        }
        // Cold-open in one 4 KiB read covering header, chunk table, PNAM, and OIDF
        // for typical MIDX files, cutting 4 sequential pread64s down to 1.
        let prefix_len = usize::try_from(body_len.min(4096)).unwrap_or(4096);
        let mut prefix = vec![0u8; prefix_len];
        file_read_exact_at(&mut file, &mut prefix, 0)?;
        let &[b'M', b'I', b'D', b'X', version, h, chunk_count, bases, ..] = &prefix[..12] else {
            return Err(Error::Malformed("multi-pack-index header"));
        };
        if !matches!(version, 1 | 2) || bases != 0 {
            return Err(Error::Unsupported(
                "multi-pack-index version or base indexes",
            ));
        }
        if h != hash_version(hash) {
            return Err(Error::Malformed("multi-pack-index hash type"));
        }
        let packs = word(&prefix[..12], 8)? as usize;
        if packs > pack_limit {
            return Err(Error::Limit("pack count"));
        }
        let chunk_count = usize::from(chunk_count);
        if chunk_count < 4 {
            return Err(Error::Malformed("multi-pack-index header"));
        }
        let table_bytes_len = (chunk_count + 1) * 12;
        let table_end = 12 + table_bytes_len as u64;
        if table_end > body_len {
            return Err(Error::Malformed("multi-pack-index chunk table"));
        }
        let table_owned;
        let table: &[u8] = if table_end <= prefix.len() as u64 {
            &prefix[12..table_end as usize]
        } else {
            let mut buf = vec![0u8; table_bytes_len];
            file_read_exact_at(&mut file, &mut buf, 12)?;
            table_owned = buf;
            &table_owned
        };

        let mut expected_off = table_end;
        let mut pnam = None;
        let mut oidf = None;
        let mut oidl = None;
        let mut ooff = None;
        let mut loff = None;
        let mut ridx = None;
        let mut btmp = None;
        let mut seen_ids = BTreeSet::new();
        for row in 0..chunk_count {
            let at = row * 12;
            let id = word(table, at)?;
            let start = wide(table, at + 4)?;
            let end = wide(table, at + 16)?;
            if id == 0
                || start != expected_off
                || end < start
                || end > body_len
                || !seen_ids.insert(id)
            {
                return Err(Error::Malformed("multi-pack-index chunk boundaries"));
            }
            match &table[at..at + 4] {
                b"PNAM" => pnam = Some((start, end)),
                b"OIDF" => oidf = Some((start, end)),
                b"OIDL" => oidl = Some((start, end)),
                b"OOFF" => ooff = Some((start, end)),
                b"LOFF" => loff = Some((start, end)),
                b"RIDX" => ridx = Some((start, end)),
                b"BTMP" => btmp = Some((start, end)),
                _ => {}
            }
            expected_off = end;
        }
        if expected_off != body_len || word(table, chunk_count * 12)? != 0 {
            return Err(Error::Malformed("multi-pack-index chunk terminator"));
        }
        let (Some(pnam), Some(oidf), Some(oidl), Some(ooff)) = (pnam, oidf, oidl, ooff) else {
            return Err(Error::Malformed("missing multi-pack-index chunk"));
        };
        let pnam_len = pnam.1 - pnam.0;
        if pnam_len > (packs as u64).saturating_mul(256).saturating_add(4) {
            return Err(Error::Malformed("multi-pack-index pack name"));
        }
        let pnam_owned;
        let pnam_bytes: &[u8] = if pnam.1 <= prefix.len() as u64 {
            &prefix[pnam.0 as usize..pnam.1 as usize]
        } else {
            let mut buf = vec![0u8; pnam_len as usize];
            file_read_exact_at(&mut file, &mut buf, pnam.0)?;
            pnam_owned = buf;
            &pnam_owned
        };
        let names = Midx::parse_names_checked(pnam_bytes, packs, version, hash)?;

        if oidf.1 - oidf.0 != FANOUT_SIZE as u64 {
            return Err(Error::Malformed("object index fanout"));
        }
        let mut fanout_raw = [0u8; FANOUT_SIZE];
        if oidf.1 <= prefix.len() as u64 {
            fanout_raw.copy_from_slice(&prefix[oidf.0 as usize..oidf.1 as usize]);
        } else {
            file_read_exact_at(&mut file, &mut fanout_raw, oidf.0)?;
        }
        let count = positional_object_count(&fanout_raw)?;
        let mut fanout = [0usize; 257];
        for i in 0..256 {
            fanout[i + 1] = word(&fanout_raw, i * 4)? as usize;
            if fanout[i + 1] < fanout[i] {
                return Err(Error::Malformed("object index fanout"));
            }
        }
        if Some(oidl.1 - oidl.0) != (count as u64).checked_mul(width as u64) {
            return Err(Error::Malformed("object index OID table"));
        }
        if Some(ooff.1 - ooff.0) != (count as u64).checked_mul(8) {
            return Err(Error::Malformed("multi-pack-index OOFF size"));
        }
        let loff = match loff {
            Some((start, end)) => {
                let len = end - start;
                if len % 8 != 0 || len / 8 > count as u64 {
                    return Err(Error::Malformed("multi-pack-index LOFF size"));
                }
                Some((start, (len / 8) as usize))
            }
            None => None,
        };
        if let Some((start, end)) = ridx
            && Some(end - start) != (count as u64).checked_mul(4)
        {
            return Err(Error::Malformed("MIDX reverse index length"));
        }
        if let Some((start, end)) = btmp
            && Some(end - start) != (packs as u64).checked_mul(8)
        {
            return Err(Error::Malformed("MIDX bitmap pack ranges"));
        }

        let mut trailer = [0u8; 32];
        file_read_exact_at(&mut file, &mut trailer[..width], body_len)?;
        let checksum = Oid::from_bytes(hash, &trailer[..width])?;
        if let Some(expected) = expected_checksum
            && checksum != expected
        {
            return Err(Error::Checksum("multi-pack-index chain"));
        }

        Ok(Self {
            file: Some(file),
            pack_dir: dir.clone(),
            name: name.to_vec(),
            checksum,
            expected_len: meta.len,
            hash,
            names,
            fanout,
            oidl_start: oidl.0,
            ooff_start: ooff.0,
            loff,
            pages: Vec::new(),
            page_index: std::collections::HashMap::with_hasher(
                super::super::odb::OdbKeyBuildHasher,
            ),
            page_used: Vec::new(),
            clock_hand: 0,
            page_cap: MAX_PAGES,
            probe_buf: Vec::new(),
            probe_range: None,
            page_reads: 0,
            prefix_hint: None,
            promote_len: 0,
            resident: None,
        })
    }

    pub(in crate::store) fn close_handle(&mut self) {
        self.file = None;
        self.pages.clear();
        self.page_index.clear();
        self.page_used.clear();
        self.clock_hand = 0;
        self.probe_buf = Vec::new();
        self.probe_range = None;
    }

    pub(in crate::store) fn is_handle_open(&self) -> bool {
        self.file.is_some()
    }

    pub(in crate::store) fn ensure_open(&mut self) -> Result<(), Error> {
        if self.file.is_some() {
            return Ok(());
        }
        let (mut file, meta) = self.pack_dir.open_read(&self.name)?;
        let width = self.hash.byte_len();
        if meta.len != self.expected_len {
            return Err(Error::Checksum("multi-pack-index chain"));
        }
        let mut trailer = [0u8; 32];
        file_read_exact_at(&mut file, &mut trailer[..width], meta.len - width as u64)?;
        if &trailer[..width] != self.checksum.as_bytes() {
            return Err(Error::Checksum("multi-pack-index chain"));
        }
        self.file = Some(file);
        Ok(())
    }

    #[cfg(unix)]
    pub(in crate::store) fn history_reader(&self) -> std::io::Result<Self> {
        let file = match &self.file {
            Some(f) => Some(f.try_clone()?),
            None => None,
        };
        let page_cap = if self.resident.is_none() && self.count() >= 65_536 {
            WORKER_ADAPTIVE_MAX_PAGES
        } else {
            MAX_PAGES
        };
        Ok(Self {
            file,
            pack_dir: self.pack_dir.clone(),
            name: self.name.clone(),
            checksum: self.checksum,
            expected_len: self.expected_len,
            hash: self.hash,
            names: self.names.clone(),
            fanout: self.fanout,
            oidl_start: self.oidl_start,
            ooff_start: self.ooff_start,
            loff: self.loff,
            pages: Vec::new(),
            page_index: std::collections::HashMap::with_hasher(
                super::super::odb::OdbKeyBuildHasher,
            ),
            page_used: Vec::new(),
            clock_hand: 0,
            page_cap,
            probe_buf: Vec::new(),
            probe_range: None,
            page_reads: 0,
            prefix_hint: None,
            promote_len: 0,
            resident: self.resident.clone(),
        })
    }

    pub(in crate::store) fn pack_names(&self) -> &[Vec<u8>] {
        &self.names
    }

    pub(in crate::store) fn count(&self) -> usize {
        self.fanout[256]
    }

    pub(in crate::store) fn allow_resident(&mut self, budget: &mut usize) {
        if self.count() >= 131_072 {
            self.page_cap = self.page_cap.max(ADAPTIVE_MAX_PAGES);
        }
        let Some(len) = self
            .count()
            .checked_mul(self.hash.byte_len() + 8)
            .and_then(|n| n.checked_add(self.loff.map_or(0, |(_, rows)| rows).checked_mul(8)?))
        else {
            return;
        };
        if len <= *budget {
            self.promote_len = len;
            *budget -= len;
        }
    }

    fn batch_covers_tables(&self, lookups: usize) -> bool {
        if self.promote_len <= 8 * 1024 * 1024 {
            lookups >= self.promote_len.div_ceil(PAGE_BYTES).max(128)
                && (lookups >= 2048 || self.promote_len <= 2 * 1024 * 1024)
        } else {
            lookups >= self.promote_len.div_ceil(8 * PAGE_BYTES).max(2048)
        }
    }

    pub(in crate::store) fn promote_if_beneficial(
        &mut self,
        expected_lookups: usize,
    ) -> Result<(), Error> {
        if self.resident.is_none()
            && self.promote_len != 0
            && self.promote_len <= PROMOTE_BENEFICIAL_CAP
            && self.batch_covers_tables(expected_lookups)
        {
            self.promote()?;
        }
        Ok(())
    }

    #[inline]
    fn promote_threshold(&self) -> usize {
        if self.promote_len <= 8 * 1024 * 1024 || self.promote_len > PROMOTE_BENEFICIAL_CAP {
            self.promote_len / PAGE_BYTES
        } else {
            2048
        }
    }

    fn promote(&mut self) -> Result<(), Error> {
        self.ensure_open()?;
        let count = self.count();
        let oidl_len = count * self.hash.byte_len();
        let ooff_len = count * 8;
        let file = self
            .file
            .as_mut()
            .ok_or(Error::Malformed("multi-pack-index file handle"))?;
        let oidl_start = self.oidl_start;
        let ooff_start = self.ooff_start;
        let oidl = crate::fsx::filled(oidl_len, |buf| file_read_exact_at(file, buf, oidl_start))?;
        let ooff = crate::fsx::filled(ooff_len, |buf| file_read_exact_at(file, buf, ooff_start))?;
        let loff = match self.loff {
            Some((start, rows)) if rows > 0 => Some(crate::fsx::filled(rows * 8, |buf| {
                file_read_exact_at(file, buf, start)
            })?),
            _ => None,
        };
        super::super::odb::count_bytes(|perf| perf.point_resident_bytes += self.promote_len);
        self.resident = Some(Arc::new(ResidentMidxTables { oidl, ooff, loff }));
        self.pages.clear();
        self.page_index.clear();
        self.page_used.clear();
        self.clock_hand = 0;
        self.probe_buf = Vec::new();
        self.probe_range = None;
        self.promote_len = 0;
        Ok(())
    }

    fn load_page(
        &mut self,
        table: u64,
        rows: usize,
        width: usize,
        row: usize,
    ) -> Result<usize, Error> {
        let per_page = PAGE_BYTES / width;
        let first = row - row % per_page;
        let at = table + first as u64 * width as u64;
        if let Some(&slot) = self.page_index.get(&at) {
            self.page_used[slot] = true;
            return Ok(slot);
        }
        let byte_len = (rows - first).min(per_page) * width;
        self.ensure_open()?;
        if self.pages.len() < self.page_cap {
            let mut data = vec![0u8; byte_len];
            let file = self
                .file
                .as_mut()
                .ok_or(Error::Malformed("multi-pack-index file handle"))?;
            file_read_exact_at(file, &mut data, at)?;
            self.page_reads += 1;
            let slot = self.pages.len();
            self.pages.push((at, data));
            self.page_used.push(true);
            self.page_index.insert(at, slot);
            return Ok(slot);
        }
        let cap = self.pages.len();
        let victim = loop {
            let idx = self.clock_hand % cap;
            self.clock_hand = (idx + 1) % cap;
            if self.page_used[idx] {
                self.page_used[idx] = false;
            } else {
                break idx;
            }
        };
        let old_key = self.pages[victim].0;
        self.page_index.remove(&old_key);
        self.pages[victim].0 = u64::MAX;
        self.page_used[victim] = false;
        let mut data = std::mem::take(&mut self.pages[victim].1);
        data.resize(byte_len, 0);
        let file = self
            .file
            .as_mut()
            .ok_or(Error::Malformed("multi-pack-index file handle"))?;
        if let Err(err) = file_read_exact_at(file, &mut data, at) {
            data.clear();
            self.pages[victim].1 = data;
            return Err(err.into());
        }
        self.pages[victim] = (at, data);
        self.page_used[victim] = true;
        self.page_index.insert(at, victim);
        self.page_reads += 1;
        Ok(victim)
    }

    fn record(
        &mut self,
        table: u64,
        rows: usize,
        width: usize,
        row: usize,
    ) -> Result<&[u8], Error> {
        if row >= rows {
            return Err(Error::Malformed("multi-pack-index row"));
        }
        if self.promote_len != 0 && self.page_reads >= self.promote_threshold() {
            self.promote()?;
        }
        if self.resident.is_some() {
            let resident = self
                .resident
                .as_ref()
                .ok_or(Error::Malformed("multi-pack-index row"))?;
            let slice = if table == self.oidl_start {
                resident.oidl.as_ref()
            } else if table == self.ooff_start {
                resident.ooff.as_ref()
            } else if self.loff.is_some_and(|(start, _)| table == start) {
                resident
                    .loff
                    .as_deref()
                    .ok_or(Error::Malformed("multi-pack-index large offset index"))?
            } else {
                return Err(Error::Malformed("multi-pack-index row"));
            };
            let offset = row * width;
            return slice
                .get(offset..offset + width)
                .ok_or(Error::Malformed("multi-pack-index row"));
        }
        let per_page = PAGE_BYTES / width;
        let first = row - row % per_page;
        let slot = self.load_page(table, rows, width, row)?;
        let start = (row - first) * width;
        Ok(&self.pages[slot].1[start..start + width])
    }

    fn id(&mut self, row: usize) -> Result<Oid, Error> {
        let hash = self.hash;
        let bytes = self.record(self.oidl_start, self.count(), hash.byte_len(), row)?;
        Ok(Oid::from_bytes(hash, bytes)?)
    }

    fn estimate(
        bytes: &[u8],
        lo: usize,
        hi: usize,
        hint: Option<(usize, usize)>,
    ) -> (usize, usize) {
        let fraction = u64::from(u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]));
        let rank = lo + (((hi - lo) as u64 * fraction) >> 32) as usize;
        let adjusted = match hint {
            Some((last, row)) if last >= lo && last <= rank && rank - last < (hi - lo) / 4 => {
                row + (rank - last)
            }
            _ => rank,
        };
        (rank, adjusted)
    }

    fn lower_bound(&mut self, id: Oid) -> Result<usize, Error> {
        Ok(self.lower_bound_exact(id)?.0)
    }

    fn lower_bound_exact(&mut self, id: Oid) -> Result<(usize, Option<bool>), Error> {
        let first = id.as_bytes()[0] as usize;
        let (mut lo, mut hi) = (self.fanout[first], self.fanout[first + 1]);
        let bucket_end = hi;
        if let Some(resident) = &self.resident {
            let width = self.hash.byte_len();
            let bytes = id.as_bytes();
            let table: &[u8] = resident.oidl.as_ref();
            if hi - lo >= 64 {
                let est = Self::estimate(bytes, lo, hi, None).0.clamp(lo, hi - 1);
                match table[est * width..][..width].cmp(bytes) {
                    std::cmp::Ordering::Equal => return Ok((est, Some(true))),
                    std::cmp::Ordering::Less => {
                        lo = est + 1;
                        let mut step = 16usize;
                        while lo < hi {
                            let probe = (lo + step - 1).min(hi - 1);
                            if &table[probe * width..][..width] < bytes {
                                lo = probe + 1;
                                step = step.saturating_mul(2);
                            } else {
                                hi = probe + 1;
                                break;
                            }
                        }
                    }
                    std::cmp::Ordering::Greater => {
                        hi = est;
                        let mut step = 16usize;
                        while lo < hi {
                            let probe = hi.saturating_sub(step).max(lo);
                            if &table[probe * width..][..width] >= bytes {
                                hi = probe;
                                step = step.saturating_mul(2);
                            } else {
                                lo = probe + 1;
                                break;
                            }
                        }
                    }
                }
            }
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if &table[mid * width..][..width] < bytes {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let matched = lo < bucket_end && &table[lo * width..][..width] == bytes;
            return Ok((lo, Some(matched)));
        }
        if lo < hi {
            let bytes = id.as_bytes();
            let (_, estimate) = Self::estimate(bytes, lo, hi, self.prefix_hint);
            let estimate = estimate.clamp(lo, hi - 1);
            let width = self.hash.byte_len();
            let rows = PAGE_BYTES / width;
            let page = estimate - estimate % rows;
            let page_at = self.oidl_start + page as u64 * width as u64;
            if hi - lo >= 1024 && !self.page_index.contains_key(&page_at) {
                if let Some((p_start, p_end)) = self.probe_range
                    && p_start >= lo
                    && p_end <= hi
                    && p_end > p_start
                {
                    let p_len = (p_end - p_start) * width;
                    if self.probe_buf.len() >= p_len {
                        let first_k = &self.probe_buf[..width];
                        let last_k = &self.probe_buf[p_len - width..p_len];
                        if bytes >= first_k && bytes <= last_k {
                            let (mut l, mut r) = (p_start, p_end);
                            while l < r {
                                let mid = l + (r - l) / 2;
                                if &self.probe_buf[(mid - p_start) * width..][..width] < bytes {
                                    l = mid + 1;
                                } else {
                                    r = mid;
                                }
                            }
                            let matched = l < p_end
                                && &self.probe_buf[(l - p_start) * width..][..width] == bytes;
                            return Ok((l, Some(matched)));
                        }
                    }
                }
                if self.promote_len != 0 && self.page_reads >= self.promote_threshold() {
                    self.promote()?;
                    if let Some(resident) = &self.resident {
                        while lo < hi {
                            let mid = lo + (hi - lo) / 2;
                            if &resident.oidl[mid * width..][..width] < bytes {
                                lo = mid + 1;
                            } else {
                                hi = mid;
                            }
                        }
                        let matched =
                            lo < bucket_end && &resident.oidl[lo * width..][..width] == bytes;
                        return Ok((lo, Some(matched)));
                    }
                }
                self.ensure_open()?;
                let probe_rows = (CENTER_PROBE_BYTES / width).max(1);
                let win_rows = probe_rows.min(hi - lo);
                let w_start = estimate
                    .saturating_sub(win_rows / 2)
                    .clamp(lo, hi - win_rows);
                let byte_len = win_rows * width;
                if self.probe_buf.len() < byte_len {
                    self.probe_buf.resize(byte_len, 0);
                }
                let oidl_start = self.oidl_start;
                let file = self
                    .file
                    .as_mut()
                    .ok_or(Error::Malformed("multi-pack-index file handle"))?;
                self.probe_range = None;
                file_read_exact_at(
                    file,
                    &mut self.probe_buf[..byte_len],
                    oidl_start + w_start as u64 * width as u64,
                )?;
                self.page_reads += 1;
                let w_end = w_start + win_rows;
                self.probe_range = Some((w_start, w_end));
                let first_k = &self.probe_buf[..width];
                let last_k = &self.probe_buf[(win_rows - 1) * width..byte_len];
                if bytes <= first_k {
                    if bytes == first_k {
                        return Ok((w_start, Some(true)));
                    }
                    hi = w_start;
                } else if bytes > last_k {
                    lo = w_end;
                } else {
                    let (mut l, mut r) = (w_start + 1, w_end);
                    while l < r {
                        let mid = l + (r - l) / 2;
                        if &self.probe_buf[(mid - w_start) * width..][..width] < bytes {
                            l = mid + 1;
                        } else {
                            r = mid;
                        }
                    }
                    let matched =
                        l < w_end && &self.probe_buf[(l - w_start) * width..][..width] == bytes;
                    return Ok((l, Some(matched)));
                }
                let mut step = probe_rows;
                let mut went_left = hi == w_start;
                let mut went_right = lo == w_end;
                while lo < hi {
                    let win_rows = probe_rows.min(hi - lo);
                    let target = if went_left && went_right {
                        (lo + (hi - lo) / 2).saturating_sub(win_rows / 2)
                    } else if went_left {
                        hi.saturating_sub(step)
                    } else {
                        (lo + step).saturating_sub(win_rows)
                    };
                    let ws = target.clamp(lo, hi - win_rows);
                    let bl = win_rows * width;
                    let file = self
                        .file
                        .as_mut()
                        .ok_or(Error::Malformed("multi-pack-index file handle"))?;
                    self.probe_range = None;
                    file_read_exact_at(
                        file,
                        &mut self.probe_buf[..bl],
                        oidl_start + ws as u64 * width as u64,
                    )?;
                    self.page_reads += 1;
                    let we = ws + win_rows;
                    self.probe_range = Some((ws, we));
                    let fk = &self.probe_buf[..width];
                    let lk = &self.probe_buf[(win_rows - 1) * width..bl];
                    if bytes <= fk {
                        if bytes == fk {
                            return Ok((ws, Some(true)));
                        }
                        hi = ws;
                        went_left = true;
                        step = step.saturating_mul(2);
                    } else if bytes > lk {
                        lo = we;
                        went_right = true;
                        step = step.saturating_mul(2);
                    } else {
                        let (mut l, mut r) = (ws + 1, we);
                        while l < r {
                            let mid = l + (r - l) / 2;
                            if &self.probe_buf[(mid - ws) * width..][..width] < bytes {
                                l = mid + 1;
                            } else {
                                r = mid;
                            }
                        }
                        let matched =
                            l < we && &self.probe_buf[(l - ws) * width..][..width] == bytes;
                        return Ok((l, Some(matched)));
                    }
                }
                return Ok((lo, Some(false)));
            }
            let start = page.max(lo);
            let end = (page + rows).min(hi);
            if self.promote_len != 0 && self.page_reads >= self.promote_threshold() {
                self.promote()?;
            }
            let slot = if self.resident.is_none() {
                self.load_page(self.oidl_start, self.count(), width, start)?
            } else {
                0
            };
            let data = match &self.resident {
                None => self.pages[slot].1.as_slice(),
                Some(resident) => &resident.oidl[page * width..],
            };
            let at = |row: usize| {
                let offset = (row - page) * width;
                &data[offset..offset + width]
            };
            if at(start) >= bytes {
                hi = start;
                let mut step = rows;
                while lo < hi {
                    let probe_end = hi;
                    let probe_start = hi.saturating_sub(step).max(lo);
                    let probe_page = probe_start - probe_start % rows;
                    let p_start = probe_page.max(lo);
                    let p_end = (probe_page + rows).min(probe_end);
                    if self.promote_len != 0 && self.page_reads >= self.promote_threshold() {
                        self.promote()?;
                    }
                    let slot = if self.resident.is_none() {
                        self.load_page(self.oidl_start, self.count(), width, p_start)?
                    } else {
                        0
                    };
                    let data = match &self.resident {
                        None => self.pages[slot].1.as_slice(),
                        Some(resident) => &resident.oidl[probe_page * width..],
                    };
                    let at_p = |row: usize| {
                        let offset = (row - probe_page) * width;
                        &data[offset..offset + width]
                    };
                    if at_p(p_start) >= bytes {
                        hi = p_start;
                        step = step.saturating_mul(2);
                    } else if at_p(p_end - 1) < bytes {
                        lo = p_end;
                        break;
                    } else {
                        let (mut l, mut r) = (p_start + 1, p_end - 1);
                        while l < r {
                            let mid = l + (r - l) / 2;
                            if at_p(mid) < bytes {
                                l = mid + 1;
                            } else {
                                r = mid;
                            }
                        }
                        return Ok((l, Some(l < p_end && at_p(l) == bytes)));
                    }
                }
            } else if at(end - 1) < bytes {
                lo = end;
                let mut step = rows;
                while lo < hi {
                    let probe_row = (lo + step - 1).min(hi - 1);
                    let probe_page = probe_row - probe_row % rows;
                    let p_start = probe_page.max(lo);
                    let p_end = (probe_page + rows).min(hi);
                    if self.promote_len != 0 && self.page_reads >= self.promote_threshold() {
                        self.promote()?;
                    }
                    let slot = if self.resident.is_none() {
                        self.load_page(self.oidl_start, self.count(), width, p_start)?
                    } else {
                        0
                    };
                    let data = match &self.resident {
                        None => self.pages[slot].1.as_slice(),
                        Some(resident) => &resident.oidl[probe_page * width..],
                    };
                    let at_p = |row: usize| {
                        let offset = (row - probe_page) * width;
                        &data[offset..offset + width]
                    };
                    if at_p(p_end - 1) < bytes {
                        lo = p_end;
                        step = step.saturating_mul(2);
                    } else if at_p(p_start) >= bytes {
                        hi = p_start;
                        break;
                    } else {
                        let (mut l, mut r) = (p_start + 1, p_end - 1);
                        while l < r {
                            let mid = l + (r - l) / 2;
                            if at_p(mid) < bytes {
                                l = mid + 1;
                            } else {
                                r = mid;
                            }
                        }
                        return Ok((l, Some(l < p_end && at_p(l) == bytes)));
                    }
                }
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
                return Ok((lo, Some(lo < end && at(lo) == bytes)));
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
        Ok((lo, None))
    }

    fn location(&mut self, row: usize) -> Result<(usize, u64), Error> {
        let rec = self.record(self.ooff_start, self.count(), 8, row)?;
        let slot = word(rec, 0)? as usize;
        let value = word(rec, 4)?;
        if slot >= self.names.len() {
            return Err(Error::Malformed("multi-pack-index object location"));
        }
        let offset = if let Some((loff_start, loff_rows)) = self.loff
            && value & LARGE != 0
        {
            let pos = (value & !LARGE) as usize;
            if pos >= loff_rows {
                return Err(Error::Malformed("multi-pack-index large offset index"));
            }
            wide(self.record(loff_start, loff_rows, 8, pos)?, 0)?
        } else {
            u64::from(value)
        };
        if offset < PACK_HEADER {
            return Err(Error::Malformed("multi-pack-index object location"));
        }
        Ok((slot, offset))
    }

    pub(in crate::store) fn contains(&mut self, id: Oid) -> Result<bool, Error> {
        let (row, exact) = self.lower_bound_exact(id)?;
        match exact {
            Some(found) => Ok(found),
            None => Ok(row < self.count() && self.id(row)? == id),
        }
    }

    pub(in crate::store) fn find(&mut self, id: Oid) -> Result<Option<(usize, u64)>, Error> {
        let (row, exact) = self.lower_bound_exact(id)?;
        let found = match exact {
            Some(matched) => matched,
            None => row < self.count() && self.id(row)? == id,
        };
        if !found {
            return Ok(None);
        }
        self.location(row).map(Some)
    }

    pub(in crate::store) fn prefix(
        &mut self,
        id: Oid,
        digits: usize,
        mut visit: impl FnMut(Oid) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let whole = digits / 2;
        let prefix = id.as_bytes();
        let first = self.lower_bound(id)?;
        let bucket = usize::from(prefix[0]);
        let (lo, hi) = (self.fanout[bucket], self.fanout[bucket + 1]);
        self.prefix_hint = Some((Self::estimate(prefix, lo, hi, None).0, first));
        for row in first..self.count() {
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

    /// Look up a sorted slice of OIDs in one batch using centered interpolation
    /// windows over `OIDL` and adaptive exact/windowed reads of `OOFF`/`LOFF`.
    pub(in crate::store) fn find_sorted(
        &mut self,
        sorted_ids: &[Oid],
    ) -> Result<Vec<Option<(usize, u64)>>, Error> {
        if sorted_ids.is_empty() {
            return Ok(Vec::new());
        }
        let count = self.count();
        let width = self.hash.byte_len();
        let pack_count = self.names.len();
        if self.resident.is_none()
            && self.promote_len != 0
            && self.promote_len <= 32 * 1024 * 1024
            && self.batch_covers_tables(sorted_ids.len())
        {
            self.promote()?;
        }
        if let Some(resident) = &self.resident {
            let mut out = Vec::with_capacity(sorted_ids.len());
            let mut prev_bucket = usize::MAX;
            let mut prev_row = 0usize;
            for &id in sorted_ids {
                let bytes = id.as_bytes();
                let bucket = usize::from(bytes[0]);
                let (mut lo, mut hi) = (self.fanout[bucket], self.fanout[bucket + 1]);
                if bucket == prev_bucket {
                    lo = lo.max(prev_row);
                } else {
                    prev_bucket = bucket;
                }
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if &resident.oidl[mid * width..][..width] < bytes {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo < self.fanout[bucket + 1] && &resident.oidl[lo * width..][..width] == bytes {
                    prev_row = lo;
                    let slot = word(&resident.ooff, lo * 8)? as usize;
                    let val = word(&resident.ooff, lo * 8 + 4)?;
                    if slot >= pack_count {
                        return Err(Error::Malformed("multi-pack-index object location"));
                    }
                    let offset = if self.loff.is_some() && val & LARGE != 0 {
                        let pos = (val & !LARGE) as usize;
                        let loff = resident
                            .loff
                            .as_deref()
                            .ok_or(Error::Malformed("multi-pack-index large offset index"))?;
                        if pos >= loff.len() / 8 {
                            return Err(Error::Malformed("multi-pack-index large offset index"));
                        }
                        wide(loff, pos * 8)?
                    } else {
                        u64::from(val)
                    };
                    if offset < PACK_HEADER {
                        return Err(Error::Malformed("multi-pack-index object location"));
                    }
                    out.push(Some((slot, offset)));
                } else {
                    prev_row = lo;
                    out.push(None);
                }
            }
            return Ok(out);
        }
        if sorted_ids.len() < 32 {
            return sorted_ids.iter().map(|&id| self.find(id)).collect();
        }
        self.ensure_open()?;
        let fanout = self.fanout;
        let oidl_start = self.oidl_start;
        let ooff_start = self.ooff_start;
        let loff = self.loff;
        #[cfg(unix)]
        if sorted_ids.len() >= 1024 && count >= 524_288 {
            let workers = std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(8))
                .min(sorted_ids.len() / 256);
            if workers >= 2 {
                let chunk = sorted_ids.len().div_ceil(workers);
                let base_file = self
                    .file
                    .as_ref()
                    .ok_or(Error::Malformed("multi-pack-index file handle"))?;
                return std::thread::scope(|scope| {
                    let mut tasks = Vec::with_capacity(workers);
                    for slice in sorted_ids.chunks(chunk) {
                        let mut file = base_file.try_clone()?;
                        tasks.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                            let hits = Self::find_sorted_slice(
                                &mut file, &fanout, count, width, pack_count, oidl_start,
                                ooff_start, loff, slice,
                            )?;
                            Ok::<_, Error>((hits, super::super::odb::odb_perf_counters()))
                        })?);
                    }
                    let mut out = Vec::with_capacity(sorted_ids.len());
                    for task in tasks {
                        let (part, counters) = task
                            .join()
                            .map_err(|_| Error::Malformed("MIDX batch worker failed"))??;
                        super::super::odb::add_scan_perf(&counters);
                        out.extend(part);
                    }
                    Ok(out)
                });
            }
        }
        let file = self
            .file
            .as_mut()
            .ok_or(Error::Malformed("multi-pack-index file handle"))?;
        Self::find_sorted_slice(
            file, &fanout, count, width, pack_count, oidl_start, ooff_start, loff, sorted_ids,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn find_sorted_slice(
        file: &mut File,
        fanout: &[usize; 257],
        count: usize,
        width: usize,
        pack_count: usize,
        oidl_start: u64,
        ooff_start: u64,
        loff: Option<(u64, usize)>,
        sorted_ids: &[Oid],
    ) -> Result<Vec<Option<(usize, u64)>>, Error> {
        let oid_window_bytes = if count < 1_500_000 { 2048 } else { 4096 };
        const TABLE_WINDOW_BYTES: usize = 16 * 1024;
        let oid_rows_cap = (oid_window_bytes / width).max(1);
        let mut oid_buf = vec![0u8; oid_rows_cap * width];
        let mut oid_start = 0usize;
        let mut oid_len = 0usize;

        let mut hits: Vec<(usize, usize)> = Vec::with_capacity(sorted_ids.len());
        let mut prev_row = 0usize;
        let mut prev_bucket = usize::MAX;
        let mut hint = None;
        for (idx, &id) in sorted_ids.iter().enumerate() {
            let bytes = id.as_bytes();
            let bucket = bytes[0] as usize;
            let (mut lo, mut hi) = (fanout[bucket], fanout[bucket + 1]);
            let (rank, estimate) = Self::estimate(bytes, lo, hi, hint);
            if bucket == prev_bucket {
                lo = lo.max(prev_row);
            } else {
                prev_bucket = bucket;
            }
            if lo >= hi {
                continue;
            }
            let found_row = if oid_len > 0 {
                let w_end = oid_start + oid_len;
                let s = lo.max(oid_start);
                let e = hi.min(w_end);
                if s < e {
                    let first_k = &oid_buf[(s - oid_start) * width..][..width];
                    let last_k = &oid_buf[(e - 1 - oid_start) * width..][..width];
                    if first_k <= bytes && bytes <= last_k {
                        let (mut l, mut r) = (s, e);
                        while l < r {
                            let mid = l + (r - l) / 2;
                            if &oid_buf[(mid - oid_start) * width..][..width] < bytes {
                                l = mid + 1;
                            } else {
                                r = mid;
                            }
                        }
                        if l < e && &oid_buf[(l - oid_start) * width..][..width] == bytes {
                            Some(Some(l))
                        } else {
                            Some(None)
                        }
                    } else if bytes < first_k {
                        hi = s;
                        None
                    } else {
                        lo = e;
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if lo >= hi {
                continue;
            }
            let matched = match found_row {
                Some(m) => m,
                None => {
                    let est = estimate.clamp(lo, hi - 1);
                    let load_window = |file: &mut File,
                                       oid_buf: &mut [u8],
                                       oid_start: &mut usize,
                                       oid_len: &mut usize,
                                       center_lo: usize,
                                       cur_lo: usize,
                                       cur_hi: usize|
                     -> Result<(usize, usize), Error> {
                        let win_rows = oid_rows_cap.min(cur_hi - cur_lo);
                        let start = center_lo.clamp(cur_lo, cur_hi - win_rows);
                        let byte_len = win_rows * width;
                        file_read_exact_at(
                            file,
                            &mut oid_buf[..byte_len],
                            oidl_start + start as u64 * width as u64,
                        )?;
                        *oid_start = start;
                        *oid_len = win_rows;
                        Ok((start, start + win_rows))
                    };
                    let mut res = None;
                    let (mut w_start, mut w_end) = load_window(
                        file,
                        &mut oid_buf,
                        &mut oid_start,
                        &mut oid_len,
                        est.saturating_sub(oid_rows_cap / 2),
                        lo,
                        hi,
                    )?;
                    let mut step = oid_rows_cap;
                    let mut went_left = false;
                    let mut went_right = false;
                    loop {
                        let first_k = &oid_buf[..width];
                        let last_k = &oid_buf[(w_end - w_start - 1) * width..][..width];
                        if bytes < first_k {
                            hi = w_start;
                            if lo >= hi {
                                break;
                            }
                            went_left = true;
                            let target = if went_right {
                                (lo + (hi - lo) / 2).saturating_sub(oid_rows_cap / 2)
                            } else {
                                hi.saturating_sub(step)
                            };
                            (w_start, w_end) = load_window(
                                file,
                                &mut oid_buf,
                                &mut oid_start,
                                &mut oid_len,
                                target,
                                lo,
                                hi,
                            )?;
                            step = step.saturating_mul(2);
                        } else if bytes > last_k {
                            lo = w_end;
                            if lo >= hi {
                                break;
                            }
                            went_right = true;
                            let target = if went_left {
                                (lo + (hi - lo) / 2).saturating_sub(oid_rows_cap / 2)
                            } else {
                                (lo + step).saturating_sub(oid_rows_cap)
                            };
                            (w_start, w_end) = load_window(
                                file,
                                &mut oid_buf,
                                &mut oid_start,
                                &mut oid_len,
                                target,
                                lo,
                                hi,
                            )?;
                            step = step.saturating_mul(2);
                        } else {
                            let (mut l, mut r) = (w_start, w_end);
                            while l < r {
                                let mid = l + (r - l) / 2;
                                if &oid_buf[(mid - w_start) * width..][..width] < bytes {
                                    l = mid + 1;
                                } else {
                                    r = mid;
                                }
                            }
                            if l < w_end && &oid_buf[(l - w_start) * width..][..width] == bytes {
                                res = Some(l);
                            }
                            break;
                        }
                    }
                    res
                }
            };
            if let Some(row) = matched {
                prev_row = row;
                hint = Some((rank, row));
                hits.push((idx, row));
            }
        }

        let mut out = vec![None; sorted_ids.len()];
        if hits.is_empty() {
            return Ok(out);
        }

        let dense_ooff = hits.len().saturating_mul(256) >= count;
        const OOFF_ROWS: usize = TABLE_WINDOW_BYTES / 8;
        let loff_rows = loff.map_or(0, |(_, rows)| rows);
        let mut table_buf = if dense_ooff || hits.len().saturating_mul(512) >= loff_rows.max(1) {
            vec![0u8; TABLE_WINDOW_BYTES]
        } else {
            Vec::new()
        };
        let mut slots = Vec::with_capacity(hits.len());
        let mut raw_offsets = Vec::with_capacity(hits.len());
        let mut large_needed: Vec<(usize, usize)> = Vec::new();
        if dense_ooff {
            let mut w_start = 0usize;
            let mut w_len = 0usize;
            for (hit_i, &(_, row)) in hits.iter().enumerate() {
                if w_len == 0 || row < w_start || row >= w_start + w_len {
                    w_start = row - row % OOFF_ROWS;
                    w_len = (count - w_start).min(OOFF_ROWS);
                    file_read_exact_at(
                        file,
                        &mut table_buf[..w_len * 8],
                        ooff_start + w_start as u64 * 8,
                    )?;
                }
                let off_in_buf = (row - w_start) * 8;
                let slot = word(&table_buf, off_in_buf)? as usize;
                let val = word(&table_buf, off_in_buf + 4)?;
                if slot >= pack_count {
                    return Err(Error::Malformed("multi-pack-index object location"));
                }
                slots.push(slot);
                if loff.is_some() && val & LARGE != 0 {
                    let pos = (val & !LARGE) as usize;
                    if pos >= loff_rows {
                        return Err(Error::Malformed("multi-pack-index large offset index"));
                    }
                    raw_offsets.push(0);
                    large_needed.push((pos, hit_i));
                } else {
                    raw_offsets.push(u64::from(val));
                }
            }
        } else {
            let mut b8 = [0u8; 8];
            for (hit_i, &(_, row)) in hits.iter().enumerate() {
                file_read_exact_at(file, &mut b8, ooff_start + row as u64 * 8)?;
                let slot = word(&b8, 0)? as usize;
                let val = word(&b8, 4)?;
                if slot >= pack_count {
                    return Err(Error::Malformed("multi-pack-index object location"));
                }
                slots.push(slot);
                if loff.is_some() && val & LARGE != 0 {
                    let pos = (val & !LARGE) as usize;
                    if pos >= loff_rows {
                        return Err(Error::Malformed("multi-pack-index large offset index"));
                    }
                    raw_offsets.push(0);
                    large_needed.push((pos, hit_i));
                } else {
                    raw_offsets.push(u64::from(val));
                }
            }
        }

        if !large_needed.is_empty()
            && let Some((loff_start, loff_rows)) = loff
        {
            const U64_ROWS: usize = TABLE_WINDOW_BYTES / 8;
            large_needed.sort_unstable_by_key(|&(pos, _)| pos);
            let dense_u64 = large_needed.len().saturating_mul(512) >= loff_rows.max(1);
            if dense_u64 {
                if table_buf.len() < TABLE_WINDOW_BYTES {
                    table_buf.resize(TABLE_WINDOW_BYTES, 0);
                }
                let mut w_start = 0usize;
                let mut w_len = 0usize;
                for (pos, hit_i) in large_needed {
                    if w_len == 0 || pos < w_start || pos >= w_start + w_len {
                        w_start = pos - pos % U64_ROWS;
                        w_len = (loff_rows - w_start).min(U64_ROWS);
                        file_read_exact_at(
                            file,
                            &mut table_buf[..w_len * 8],
                            loff_start + w_start as u64 * 8,
                        )?;
                    }
                    raw_offsets[hit_i] = wide(&table_buf, (pos - w_start) * 8)?;
                }
            } else {
                let mut b8 = [0u8; 8];
                for (pos, hit_i) in large_needed {
                    file_read_exact_at(file, &mut b8, loff_start + pos as u64 * 8)?;
                    raw_offsets[hit_i] = u64::from_be_bytes(b8);
                }
            }
        }

        for ((&(idx, _), slot), offset) in hits.iter().zip(slots).zip(raw_offsets) {
            if offset < PACK_HEADER {
                return Err(Error::Malformed("multi-pack-index object location"));
            }
            out[idx] = Some((slot, offset));
        }
        Ok(out)
    }

    /// Mark graph positions present in this MIDX as `u32::MAX`.
    /// Returns `Some(touched_slots)` when small sparse lookups tracked exact
    /// touched pack slots, `Some(empty)` when no pending position matched, or
    /// `None` when a windowed or streaming OIDL scan matched at least one
    /// position (requiring trailer checks on all packs in this layer).
    pub(in crate::store) fn mark_present(
        &mut self,
        pending: &mut [u32],
        id_at: impl Fn(u32) -> Oid + Sync,
    ) -> Result<Option<BTreeSet<usize>>, Error> {
        let width = self.hash.byte_len();
        let count = self.count();
        let small_sparse = (count / (4 * (PAGE_BYTES / width))).clamp(64, 2048);
        if pending.len() <= small_sparse {
            let mut touched = BTreeSet::new();
            for pos in pending {
                if let Some((slot, _)) = self.find(id_at(*pos))? {
                    touched.insert(slot);
                    *pos = u32::MAX;
                }
            }
            return Ok(Some(touched));
        }
        self.ensure_open()?;
        let oidl_start = self.oidl_start;
        // Scale the sparse/dense cutoff with actual OIDL table bytes:
        // when projected windowed probes (<= 2 * 4 KiB per query) read less
        // than half of the OIDL table, use interpolation+bisection windows so
        // 16k+ sparse queries never stream gigabytes of a 500M-row MIDX.
        let oid_window_bytes = if count < 1_500_000 { 2048 } else { 4096 };
        let oidl_bytes = (count as u64).saturating_mul(width as u64);
        let projected_window_bytes = (pending.len() as u64)
            .saturating_mul(oid_window_bytes as u64)
            .saturating_mul(2);
        if projected_window_bytes < oidl_bytes / 2 {
            let fanout = self.fanout;
            #[cfg(unix)]
            if pending.len() >= 1024 && count >= 524_288 {
                let workers = std::thread::available_parallelism()
                    .map_or(1, |n| n.get().min(8))
                    .min(pending.len() / 256);
                if workers >= 2 {
                    let chunk = pending.len().div_ceil(workers);
                    let base_file = self
                        .file
                        .as_ref()
                        .ok_or(Error::Malformed("multi-pack-index file handle"))?;
                    let matched = std::thread::scope(|scope| {
                        let mut tasks = Vec::with_capacity(workers);
                        let id_at = &id_at;
                        for slice in pending.chunks_mut(chunk) {
                            let mut file = base_file.try_clone()?;
                            tasks.push(std::thread::Builder::new().spawn_scoped(
                                scope,
                                move || {
                                    let hit = Self::mark_present_windowed_slice(
                                        &mut file,
                                        &fanout,
                                        oidl_start,
                                        width,
                                        oid_window_bytes,
                                        slice,
                                        id_at,
                                    )?;
                                    Ok::<_, Error>((hit, super::super::odb::odb_perf_counters()))
                                },
                            )?);
                        }
                        let mut any = false;
                        for task in tasks {
                            let (hit, counters) = task
                                .join()
                                .map_err(|_| Error::Malformed("MIDX coverage worker failed"))??;
                            super::super::odb::add_scan_perf(&counters);
                            any |= hit;
                        }
                        Ok::<bool, Error>(any)
                    })?;
                    return Ok((!matched).then(BTreeSet::new));
                }
            }
            let file = self
                .file
                .as_mut()
                .ok_or(Error::Malformed("multi-pack-index file handle"))?;
            let matched = Self::mark_present_windowed_slice(
                file,
                &fanout,
                oidl_start,
                width,
                oid_window_bytes,
                pending,
                &id_at,
            )?;
            return Ok((!matched).then(BTreeSet::new));
        }
        #[cfg(unix)]
        if pending.len() >= 4096 && count >= 65_536 {
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(6));
            let base_file = self
                .file
                .as_ref()
                .ok_or(Error::Malformed("multi-pack-index file handle"))?;
            let matched = std::thread::scope(|scope| {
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
                    let mut file = base_file.try_clone()?;
                    tasks.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        let hit = Self::mark_rows(&mut file, oidl_start, rows, width, ids, id_at)?;
                        Ok::<_, Error>((hit, super::super::odb::odb_perf_counters()))
                    })?);
                }
                let mut any = false;
                for task in tasks {
                    let (hit, counters) = task
                        .join()
                        .map_err(|_| Error::Malformed("MIDX coverage worker failed"))??;
                    super::super::odb::add_scan_perf(&counters);
                    any |= hit;
                }
                Ok::<bool, Error>(any)
            })?;
            return Ok((!matched).then(BTreeSet::new));
        }
        let file = self
            .file
            .as_mut()
            .ok_or(Error::Malformed("multi-pack-index file handle"))?;
        let matched = Self::mark_rows(file, oidl_start, 0..count, width, pending, &id_at)?;
        Ok((!matched).then(BTreeSet::new))
    }

    fn mark_present_windowed_slice(
        file: &mut File,
        fanout: &[usize; 257],
        oidl_start: u64,
        width: usize,
        oid_window_bytes: usize,
        pending: &mut [u32],
        id_at: &impl Fn(u32) -> Oid,
    ) -> Result<bool, Error> {
        let oid_rows_cap = (oid_window_bytes / width).max(1);
        let mut oid_buf = vec![0u8; oid_rows_cap * width];
        let mut oid_start = 0usize;
        let mut oid_len = 0usize;
        let mut prev_row = 0usize;
        let mut prev_bucket = usize::MAX;
        let mut hint = None;
        let mut matched_any = false;

        for pos in pending.iter_mut() {
            let id = id_at(*pos);
            let bytes = id.as_bytes();
            let bucket = bytes[0] as usize;
            let (mut lo, mut hi) = (fanout[bucket], fanout[bucket + 1]);
            let (rank, estimate) = Self::estimate(bytes, lo, hi, hint);
            if bucket == prev_bucket {
                lo = lo.max(prev_row);
            } else {
                prev_bucket = bucket;
            }
            if lo >= hi {
                continue;
            }
            let found_row = if oid_len > 0 {
                let w_end = oid_start + oid_len;
                let s = lo.max(oid_start);
                let e = hi.min(w_end);
                if s < e {
                    let first_k = &oid_buf[(s - oid_start) * width..][..width];
                    let last_k = &oid_buf[(e - 1 - oid_start) * width..][..width];
                    if first_k <= bytes && bytes <= last_k {
                        let (mut l, mut r) = (s, e);
                        while l < r {
                            let mid = l + (r - l) / 2;
                            if &oid_buf[(mid - oid_start) * width..][..width] < bytes {
                                l = mid + 1;
                            } else {
                                r = mid;
                            }
                        }
                        if l < e && &oid_buf[(l - oid_start) * width..][..width] == bytes {
                            Some(Some(l))
                        } else {
                            Some(None)
                        }
                    } else if bytes < first_k {
                        hi = s;
                        None
                    } else {
                        lo = e;
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if lo >= hi {
                continue;
            }
            let matched = match found_row {
                Some(m) => m,
                None => {
                    let est = estimate.clamp(lo, hi - 1);
                    let load_window = |file: &mut File,
                                       oid_buf: &mut [u8],
                                       oid_start: &mut usize,
                                       oid_len: &mut usize,
                                       center_lo: usize,
                                       cur_lo: usize,
                                       cur_hi: usize|
                     -> Result<(usize, usize), Error> {
                        let win_rows = oid_rows_cap.min(cur_hi - cur_lo);
                        let start = center_lo.clamp(cur_lo, cur_hi - win_rows);
                        let byte_len = win_rows * width;
                        file_read_exact_at(
                            file,
                            &mut oid_buf[..byte_len],
                            oidl_start + start as u64 * width as u64,
                        )?;
                        *oid_start = start;
                        *oid_len = win_rows;
                        Ok((start, start + win_rows))
                    };
                    let mut res = None;
                    let (mut w_start, mut w_end) = load_window(
                        file,
                        &mut oid_buf,
                        &mut oid_start,
                        &mut oid_len,
                        est.saturating_sub(oid_rows_cap / 2),
                        lo,
                        hi,
                    )?;
                    let mut step = oid_rows_cap;
                    let mut went_left = false;
                    let mut went_right = false;
                    loop {
                        let first_k = &oid_buf[..width];
                        let last_k = &oid_buf[(w_end - w_start - 1) * width..][..width];
                        if bytes < first_k {
                            hi = w_start;
                            if lo >= hi {
                                break;
                            }
                            went_left = true;
                            let target = if went_right {
                                (lo + (hi - lo) / 2).saturating_sub(oid_rows_cap / 2)
                            } else {
                                hi.saturating_sub(step)
                            };
                            (w_start, w_end) = load_window(
                                file,
                                &mut oid_buf,
                                &mut oid_start,
                                &mut oid_len,
                                target,
                                lo,
                                hi,
                            )?;
                            step = step.saturating_mul(2);
                        } else if bytes > last_k {
                            lo = w_end;
                            if lo >= hi {
                                break;
                            }
                            went_right = true;
                            let target = if went_left {
                                (lo + (hi - lo) / 2).saturating_sub(oid_rows_cap / 2)
                            } else {
                                (lo + step).saturating_sub(oid_rows_cap)
                            };
                            (w_start, w_end) = load_window(
                                file,
                                &mut oid_buf,
                                &mut oid_start,
                                &mut oid_len,
                                target,
                                lo,
                                hi,
                            )?;
                            step = step.saturating_mul(2);
                        } else {
                            let (mut l, mut r) = (w_start, w_end);
                            while l < r {
                                let mid = l + (r - l) / 2;
                                if &oid_buf[(mid - w_start) * width..][..width] < bytes {
                                    l = mid + 1;
                                } else {
                                    r = mid;
                                }
                            }
                            if l < w_end && &oid_buf[(l - w_start) * width..][..width] == bytes {
                                res = Some(l);
                            }
                            break;
                        }
                    }
                    res
                }
            };
            if let Some(row) = matched {
                prev_row = row;
                hint = Some((rank, row));
                *pos = u32::MAX;
                matched_any = true;
            }
        }
        Ok(matched_any)
    }

    fn mark_rows(
        file: &mut File,
        oidl_start: u64,
        rows: std::ops::Range<usize>,
        width: usize,
        pending: &mut [u32],
        id_at: &impl Fn(u32) -> Oid,
    ) -> Result<bool, Error> {
        const ROWS: usize = 32_768;
        let mut block = vec![0; width * ROWS.min(rows.len())];
        let mut matched = false;
        if rows.len() <= ROWS && rows.len() <= pending.len() / 8 {
            file_read_exact_at(
                file,
                &mut block,
                oidl_start + rows.start as u64 * width as u64,
            )?;
            let mut rest = pending;
            for name in block.chunks_exact(width) {
                let i = rest.partition_point(|&pos| id_at(pos).as_bytes() < name);
                rest = &mut rest[i..];
                while let Some(first) = rest.first_mut()
                    && id_at(*first).as_bytes() == name
                {
                    *first = u32::MAX;
                    matched = true;
                    rest = &mut rest[1..];
                }
                if rest.is_empty() {
                    break;
                }
            }
            return Ok(matched);
        }
        let mut positions = pending.iter_mut().peekable();
        let end = rows.end;
        for row in rows.step_by(ROWS) {
            let n = (end - row).min(ROWS);
            let bytes = &mut block[..n * width];
            file_read_exact_at(file, bytes, oidl_start + row as u64 * width as u64)?;
            let mut first = 0;
            while let Some(pos) = positions.peek_mut() {
                let id = id_at(**pos);
                if id.as_bytes() > &bytes[bytes.len() - width..] {
                    break;
                }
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
                    matched = true;
                }
                positions.next();
            }
            if positions.peek().is_none() {
                break;
            }
        }
        Ok(matched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    /// Build a sparse synthetic MIDX file with `count` objects (even >16.77M!)
    /// where only a small set of known rows at arbitrary positions are populated.
    fn write_sparse_midx(
        path: &std::path::Path,
        hash: HashKind,
        pack_names: &[&[u8]],
        count: usize,
        known_rows: &[(usize, Oid, u32, u64)],
        with_loff: bool,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let width = hash.byte_len();
        let mut pnam = Vec::new();
        for name in pack_names {
            pnam.extend_from_slice(name);
            pnam.push(0);
        }
        pnam.resize(pnam.len().next_multiple_of(4), 0);

        let chunk_count: u8 = if with_loff { 5 } else { 4 };
        let table_end = 12 + (usize::from(chunk_count) + 1) * 12;
        let pnam_start = table_end as u64;
        let oidf_start = pnam_start + pnam.len() as u64;
        let oidl_start = oidf_start + FANOUT_SIZE as u64;
        let ooff_start = oidl_start + count as u64 * width as u64;
        let loff_count = if with_loff {
            known_rows
                .iter()
                .filter(|(_, _, _, off)| *off >= u64::from(LARGE))
                .count()
        } else {
            0
        };
        let loff_start = ooff_start + count as u64 * 8;
        let body_end = if with_loff {
            loff_start + loff_count as u64 * 8
        } else {
            ooff_start + count as u64 * 8
        };
        let total_len = body_end + width as u64;

        let mut file = File::create(path)?;
        file.set_len(total_len)?;
        file.write_all(&[
            b'M',
            b'I',
            b'D',
            b'X',
            1,
            hash_version(hash),
            chunk_count,
            0,
        ])?;
        file.write_all(&(pack_names.len() as u32).to_be_bytes())?;
        let mut write_entry = |id: &[u8; 4], off: u64| -> std::io::Result<()> {
            file.write_all(id)?;
            file.write_all(&off.to_be_bytes())
        };
        write_entry(b"PNAM", pnam_start)?;
        write_entry(b"OIDF", oidf_start)?;
        write_entry(b"OIDL", oidl_start)?;
        write_entry(b"OOFF", ooff_start)?;
        if with_loff {
            write_entry(b"LOFF", loff_start)?;
        }
        write_entry(&[0, 0, 0, 0], body_end)?;
        file.write_all(&pnam)?;

        // Distribute `count` evenly across the 256 fanout buckets.
        let mut fanout = [0u8; FANOUT_SIZE];
        for i in 0..256 {
            let end = (((i + 1) as u64 * count as u64) / 256) as u32;
            fanout[i * 4..i * 4 + 4].copy_from_slice(&end.to_be_bytes());
        }
        file.write_all(&fanout)?;

        let mut loff_idx = 0u32;
        for &(row, oid, slot, offset) in known_rows {
            file.seek(SeekFrom::Start(oidl_start + row as u64 * width as u64))?;
            file.write_all(oid.as_bytes())?;
            file.seek(SeekFrom::Start(ooff_start + row as u64 * 8))?;
            file.write_all(&slot.to_be_bytes())?;
            if with_loff && offset >= u64::from(LARGE) {
                file.write_all(&(LARGE | loff_idx).to_be_bytes())?;
                file.seek(SeekFrom::Start(loff_start + u64::from(loff_idx) * 8))?;
                file.write_all(&offset.to_be_bytes())?;
                loff_idx += 1;
            } else {
                file.write_all(&(offset as u32).to_be_bytes())?;
            }
        }
        Ok(total_len)
    }

    #[test]
    fn sparse_over_16m_midx_opens_and_resolves_large_offsets_with_bounded_memory()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let width = hash.byte_len();
            let p0 = format!("pack-{}.idx", "00".repeat(width));
            let p1 = format!("pack-{}.idx", "11".repeat(width));
            // 20,000,000 objects (> MAX_PACK_OBJECTS = 16,777,216!).
            let count = 20_000_000usize;
            // Place a known OID in bucket 0x80 at the exact start of the bucket.
            let row = (0x80u64 * count as u64 / 256) as usize;
            let mut raw_oid = [0u8; 32];
            raw_oid[0] = 0x80;
            raw_oid[width - 1] = 0x01;
            let target = Oid::from_bytes(hash, &raw_oid[..width]).map_err(Error::from)?;
            let large_offset = (1u64 << 33) + 4096;
            let path = dir.path().join("multi-pack-index");
            let total_len = write_sparse_midx(
                &path,
                hash,
                &[p0.as_bytes(), p1.as_bytes()],
                count,
                &[(row, target, 1, large_offset)],
                true,
            )?;
            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let mut budget = MAX_POSITIONAL_INDEX_BYTES;
            let mut midx = PointMidx::open(
                &anchor,
                b"multi-pack-index",
                hash,
                crate::store::odb::PACK_LIMIT,
                None,
                &mut budget,
            )?;
            assert_eq!(midx.count(), count);
            assert_eq!(budget, MAX_POSITIONAL_INDEX_BYTES - total_len);
            assert_eq!(midx.page_reads, 0);
            // Lookup reads O(log n) bounded pages, never the full >560 MiB file.
            assert_eq!(midx.location(row)?, (1, large_offset));
            assert_eq!(midx.id(row)?, target);
            assert!(midx.pages.len() <= MAX_PAGES);
            assert!(midx.page_reads <= 4);

            // Full in-memory midx::read still rejects > MAX_PACK_OBJECTS.
            assert!(
                crate::store::midx::read(
                    &anchor,
                    b"multi-pack-index",
                    hash,
                    crate::store::odb::PACK_INDEX_LIMIT,
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn point_midx_matches_full_midx_across_v1_v2_and_large_offsets()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for version in [1u8, 2u8] {
                let dir = tempfile::tempdir()?;
                let width = hash.byte_len();
                let mut inventory = std::collections::BTreeMap::new();
                let mut all_oids = Vec::new();
                for pack_i in 0..8u8 {
                    let mut hex = [b'0'; 64];
                    let tag = format!("{pack_i:02x}");
                    hex[..2].copy_from_slice(tag.as_bytes());
                    let name = format!("pack-{}.idx", std::str::from_utf8(&hex[..width * 2])?)
                        .into_bytes();
                    let mut rows = std::collections::BTreeMap::new();
                    for j in 0..128u32 {
                        let body = [pack_i, (j >> 8) as u8, j as u8];
                        let oid = crate::store::loose::object_id(
                            hash,
                            crate::store::ObjectKind::Blob,
                            &body,
                        )?;
                        let offset = if j % 5 == 0 {
                            (1u64 << 32) + u64::from(pack_i) * 1000 + u64::from(j) * 16 + 12
                        } else {
                            12 + u64::from(j) * 32
                        };
                        rows.insert(oid, offset);
                        all_oids.push(oid);
                    }
                    inventory.insert(name, rows);
                }
                let raw = if version == 1 {
                    crate::store::midx::encode(hash, &inventory)?
                } else {
                    crate::store::midx::encode_v2(hash, &inventory)?
                };
                std::fs::write(dir.path().join("multi-pack-index"), &raw)?;
                let full = Midx::parse(hash, raw, crate::store::odb::PACK_LIMIT)?;
                let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
                let mut budget = MAX_POSITIONAL_INDEX_BYTES;
                let mut point = PointMidx::open(
                    &anchor,
                    b"multi-pack-index",
                    hash,
                    crate::store::odb::PACK_LIMIT,
                    None,
                    &mut budget,
                )?;
                assert_eq!(point.count(), full.object_count());
                assert_eq!(point.pack_names(), full.pack_names());

                all_oids.sort_unstable();
                let batch = point.find_sorted(&all_oids)?;
                for (&oid, batch_hit) in all_oids.iter().zip(batch) {
                    let expected = full.find(oid)?;
                    assert_eq!(point.find(oid)?, expected);
                    assert_eq!(batch_hit, expected);
                    assert!(point.contains(oid)?);
                }
                // Misses match too.
                let absent = crate::store::loose::object_id(
                    hash,
                    crate::store::ObjectKind::Blob,
                    b"absent",
                )?;
                assert_eq!(point.find(absent)?, None);
                assert!(!point.contains(absent)?);

                // Prefix lookups match full MIDX.
                let sample = all_oids[42];
                let mut hex = sample.to_hex().map_err(Error::from)?;
                hex[7..].fill(b'0');
                let lower = Oid::from_hex(&hex).map_err(Error::from)?;
                let mut point_pref = Vec::new();
                point.prefix(lower, 7, |id| {
                    point_pref.push(id);
                    Ok(())
                })?;
                let full_pref: Vec<Oid> = full
                    .with_prefix(hash, &lower.as_bytes()[..4], 7)
                    .collect::<Result<_, _>>()?;
                assert_eq!(point_pref, full_pref);

                // Sparse mark_present (<= 64 queries) tracks exact touched pack slots.
                let mut sparse_oids = all_oids[..32].to_vec();
                sparse_oids.push(absent);
                sparse_oids.sort_unstable();
                let mut sparse_pending: Vec<u32> = (0..sparse_oids.len() as u32).collect();
                let touched =
                    point.mark_present(&mut sparse_pending, |pos| sparse_oids[pos as usize])?;
                let touched = touched.ok_or("expected sparse mark_present touched slots")?;
                assert!(!touched.is_empty());
                for (i, &pos) in sparse_pending.iter().enumerate() {
                    if sparse_oids[i] == absent {
                        assert_eq!(pos, i as u32);
                    } else {
                        assert_eq!(pos, u32::MAX);
                    }
                }

                // Dense mark_present (> 64 queries) streams the OIDL table and marks every hit.
                let mut dense_oids = all_oids[..96].to_vec();
                dense_oids.push(absent);
                dense_oids.sort_unstable();
                let mut dense_pending: Vec<u32> = (0..dense_oids.len() as u32).collect();
                let dense_touched =
                    point.mark_present(&mut dense_pending, |pos| dense_oids[pos as usize])?;
                assert!(dense_touched.is_none());
                for (i, &pos) in dense_pending.iter().enumerate() {
                    if dense_oids[i] == absent {
                        assert_eq!(pos, i as u32);
                    } else {
                        assert_eq!(pos, u32::MAX);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn point_midx_n_2n_4n_scaling_is_o_log_n_and_bounded_memory()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut bytes_per_scale = Vec::new();
        let mut pages_per_scale = Vec::new();
        for &count in &[1_000_000usize, 2_000_000, 4_000_000, 20_000_000] {
            let dir = tempfile::tempdir()?;
            let hash = HashKind::Sha1;
            let width = hash.byte_len();
            let p0 = format!("pack-{}.idx", "aa".repeat(width));
            let p1 = format!("pack-{}.idx", "bb".repeat(width));
            // Populate 8 sorted rows at the end of bucket 0x55 so the entire
            // sparse bucket (leading zero-filled rows followed by 0x55.. rows)
            // is monotonically sorted for interpolation + binary search.
            let bucket_end = ((0x56u64 * count as u64) / 256) as usize;
            let mut entries = Vec::new();
            for k in 0..8usize {
                let mut raw = [0u8; 20];
                raw[0] = 0x55;
                raw[1] = 0xff;
                raw[2] = 0xff;
                raw[19] = (k + 1) as u8;
                let oid = Oid::from_bytes(hash, &raw).map_err(Error::from)?;
                let off = if k % 2 == 0 {
                    (1u64 << 33) + (k as u64 + 1) * 4096
                } else {
                    12 + (k as u64 + 1) * 64
                };
                entries.push((bucket_end - 8 + k, oid, (k % 2) as u32, off));
            }
            let path = dir.path().join("multi-pack-index");
            let total_len = write_sparse_midx(
                &path,
                hash,
                &[p0.as_bytes(), p1.as_bytes()],
                count,
                &entries,
                true,
            )?;
            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let mut budget = MAX_POSITIONAL_INDEX_BYTES;
            let mut midx = PointMidx::open(
                &anchor,
                b"multi-pack-index",
                hash,
                crate::store::odb::PACK_LIMIT,
                None,
                &mut budget,
            )?;
            assert_eq!(budget, MAX_POSITIONAL_INDEX_BYTES - total_len);
            // Request promotion under a 32 MiB cap: 20M objects (560 MiB) must NOT promote.
            let mut promote_budget = 32 * 1024 * 1024;
            midx.allow_resident(&mut promote_budget);
            crate::store::odb::reset_odb_perf_counters();
            let before_pages = midx.page_reads;
            let target = entries[3].1;
            let found = midx.find(target)?;
            assert_eq!(found, Some((entries[3].2 as usize, entries[3].3)));
            let perf = crate::store::odb::odb_perf_counters();
            let pages = midx.page_reads - before_pages;
            assert!(midx.pages.len() <= MAX_PAGES);
            assert!(
                pages <= 12,
                "count={count}: expected O(log n) <= 12 pages, got {pages}"
            );
            assert!(
                perf.point_index_bytes <= 12 * PAGE_BYTES,
                "count={count}: read {} bytes",
                perf.point_index_bytes
            );
            if count >= 4_000_000 {
                assert_eq!(perf.point_resident_bytes, 0);
            }
            bytes_per_scale.push(perf.point_index_bytes);
            pages_per_scale.push(pages);
        }
        // Moving from 1M -> 4M -> 20M (20x objects!) stays strictly O(log n),
        // never scaling linearly with object count.
        assert!(
            pages_per_scale[3] <= pages_per_scale[0] + 6,
            "pages grew super-logarithmically: {pages_per_scale:?}"
        );
        assert!(
            bytes_per_scale[3] <= bytes_per_scale[0].saturating_mul(2).max(32 * 1024),
            "bytes grew super-logarithmically: {bytes_per_scale:?}"
        );
        Ok(())
    }

    #[test]
    fn point_midx_fail_closed_corruption_and_bounds() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
        let hash = HashKind::Sha1;
        let width = hash.byte_len();
        let p0 = format!("pack-{}.idx", "11".repeat(width));
        let mut raw_oid = [0u8; 20];
        raw_oid[0] = 0x10;
        raw_oid[19] = 0x05;
        let oid = Oid::from_bytes(hash, &raw_oid).map_err(Error::from)?;
        let mut inv = std::collections::BTreeMap::new();
        inv.insert(
            p0.as_bytes().to_vec(),
            std::collections::BTreeMap::from([(oid, 64u64)]),
        );
        let valid = crate::store::midx::encode(hash, &inv)?;

        let open_raw = |name: &str, bytes: &[u8], expected: Option<Oid>, limit: usize| {
            std::fs::write(dir.path().join(name), bytes).ok();
            let mut budget = MAX_POSITIONAL_INDEX_BYTES;
            PointMidx::open(&anchor, name.as_bytes(), hash, limit, expected, &mut budget)
        };

        // 1. Bad magic.
        let mut bad = valid.clone();
        bad[0] = b'X';
        assert!(matches!(
            open_raw("bad-magic", &bad, None, 16),
            Err(Error::Malformed("multi-pack-index header"))
        ));

        // 2. Unsupported version.
        let mut bad = valid.clone();
        bad[4] = 3;
        assert!(matches!(
            open_raw("bad-ver", &bad, None, 16),
            Err(Error::Unsupported(
                "multi-pack-index version or base indexes"
            ))
        ));

        // 3. Wrong hash version byte.
        let mut bad = valid.clone();
        bad[5] = 2;
        assert!(matches!(
            open_raw("bad-hash", &bad, None, 16),
            Err(Error::Malformed("multi-pack-index hash type"))
        ));

        // 4. Pack limit exceeded.
        assert!(matches!(
            open_raw("pack-limit", &valid, None, 0),
            Err(Error::Limit("pack count"))
        ));

        // 5. Chain expected checksum mismatch.
        let wrong_checksum = Oid::from_bytes(hash, &[0xfe; 20]).map_err(Error::from)?;
        assert!(matches!(
            open_raw("bad-chain", &valid, Some(wrong_checksum), 16),
            Err(Error::Checksum("multi-pack-index chain"))
        ));

        // 6. Object count > MAX_POSITIONAL_PACK_OBJECTS rejected before table read.
        let over_cap = (crate::store::pack::MAX_POSITIONAL_PACK_OBJECTS + 1) as u32;
        let path_over = dir.path().join("over-cap");
        write_sparse_midx(
            &path_over,
            hash,
            &[p0.as_bytes()],
            over_cap as usize,
            &[],
            false,
        )?;
        let mut budget = MAX_POSITIONAL_INDEX_BYTES;
        assert!(matches!(
            PointMidx::open(&anchor, b"over-cap", hash, 16, None, &mut budget),
            Err(Error::Limit("object index count"))
        ));

        // 7. Out-of-bounds pack slot in OOFF fails closed on lookup.
        let path_slot = dir.path().join("bad-slot");
        write_sparse_midx(
            &path_slot,
            hash,
            &[p0.as_bytes()],
            16,
            &[(0, oid, 99, 64)],
            false,
        )?;
        let mut budget = MAX_POSITIONAL_INDEX_BYTES;
        let mut midx_slot = PointMidx::open(&anchor, b"bad-slot", hash, 16, None, &mut budget)?;
        assert!(matches!(
            midx_slot.location(0),
            Err(Error::Malformed("multi-pack-index object location"))
        ));

        // 8. High bit set in OOFF WITHOUT LOFF chunk represents a valid 32-bit
        //    offset in [2 GiB, 4 GiB), NOT a large-offset lookup error.
        let high_32 = 0x8000_0040u64;
        let path_hi32 = dir.path().join("hi32-no-loff");
        write_sparse_midx(
            &path_hi32,
            hash,
            &[p0.as_bytes()],
            16,
            &[(0, oid, 0, high_32)],
            false,
        )?;
        let mut budget = MAX_POSITIONAL_INDEX_BYTES;
        let mut midx_hi32 = PointMidx::open(&anchor, b"hi32-no-loff", hash, 16, None, &mut budget)?;
        assert_eq!(midx_hi32.location(0)?, (0, high_32));

        // 9. Budget enforcement rejects files larger than remaining budget.
        let mut tiny_budget = 16u64;
        assert!(matches!(
            PointMidx::open(&anchor, b"hi32-no-loff", hash, 16, None, &mut tiny_budget),
            Err(Error::Limit("repository file size"))
        ));
        Ok(())
    }

    #[test]
    fn point_midx_skewed_batch_bisects_after_overshoot_n_2n_4n()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut bytes_at_scale = Vec::new();
        for &bucket_rows in &[16_384usize, 32_768, 65_536] {
            let dir = tempfile::tempdir()?;
            let hash = HashKind::Sha1;
            let width = hash.byte_len();
            let p0 = format!("pack-{}.idx", "33".repeat(width));
            // Skewed bucket 0x33: all `bucket_rows` rows live in bucket 0x33,
            // and the populated tail rows sit at the very top while 99% of
            // rows are small (0x33, 0x00, ...), forcing interpolation estimates
            // to overshoot and reverse direction.
            let mut entries = Vec::new();
            for r in 0..8usize {
                let mut raw = [0u8; 20];
                raw[0] = 0x33;
                raw[1] = 0xff;
                raw[2] = 0xff;
                raw[19] = (r + 1) as u8;
                entries.push((
                    bucket_rows - 8 + r,
                    Oid::from_bytes(hash, &raw).map_err(Error::from)?,
                    0u32,
                    64u64,
                ));
            }
            // Write a custom fanout where bucket 0x33 owns all `bucket_rows`.
            let path = dir.path().join("multi-pack-index");
            let mut file = File::create(&path)?;
            let mut pnam = p0.as_bytes().to_vec();
            pnam.push(0);
            while pnam.len() % 4 != 0 {
                pnam.push(0);
            }
            let table_end = 12u64 + 5 * 12;
            let pnam_start = table_end;
            let oidf_start = pnam_start + pnam.len() as u64;
            let oidl_start = oidf_start + FANOUT_SIZE as u64;
            let ooff_start = oidl_start + bucket_rows as u64 * width as u64;
            let body_len = ooff_start + bucket_rows as u64 * 8;
            let total_len = body_len + width as u64;

            let mut head = Vec::new();
            head.extend_from_slice(b"MIDX");
            head.extend_from_slice(&[1, 1, 4, 0]);
            head.extend_from_slice(&1u32.to_be_bytes());
            for (tag, off) in [
                (b"PNAM", pnam_start),
                (b"OIDF", oidf_start),
                (b"OIDL", oidl_start),
                (b"OOFF", ooff_start),
                (b"\0\0\0\0", body_len),
            ] {
                head.extend_from_slice(tag);
                head.extend_from_slice(&off.to_be_bytes());
            }
            file.write_all(&head)?;
            file.write_all(&pnam)?;
            for b in 0..256usize {
                let cum = if b < 0x33 { 0u32 } else { bucket_rows as u32 };
                file.write_all(&cum.to_be_bytes())?;
            }
            file.set_len(total_len)?;
            for &(row, oid, slot, off) in &entries {
                file.seek(SeekFrom::Start(oidl_start + row as u64 * width as u64))?;
                file.write_all(oid.as_bytes())?;
                file.seek(SeekFrom::Start(ooff_start + row as u64 * 8))?;
                file.write_all(&slot.to_be_bytes())?;
                file.write_all(&(off as u32).to_be_bytes())?;
            }
            drop(file);

            // Build 48 sorted skewed miss queries across bucket 0x33 with high
            // byte[1..3] values so interpolation lands near the end and overshoots.
            let mut queries = Vec::with_capacity(48);
            for q in 0..48u16 {
                let mut raw = [0u8; 20];
                raw[0] = 0x33;
                raw[1] = 0x20 + (q as u8) * 2;
                raw[2] = 0x80;
                raw[19] = 0xee;
                queries.push(Oid::from_bytes(hash, &raw).map_err(Error::from)?);
            }
            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let mut budget = MAX_POSITIONAL_INDEX_BYTES;
            let mut midx = PointMidx::open(
                &anchor,
                b"multi-pack-index",
                hash,
                crate::store::odb::PACK_LIMIT,
                None,
                &mut budget,
            )?;
            crate::store::odb::reset_odb_perf_counters();
            let hits = midx.find_sorted(&queries)?;
            assert!(hits.iter().all(Option::is_none));
            let bytes = crate::store::odb::odb_perf_counters().point_index_bytes;
            assert!(bytes > 0);
            bytes_at_scale.push(bytes);
        }
        // Moving 4x in skewed bucket size (16k -> 65k) must scale logarithmically,
        // NOT 4x linearly!
        assert!(
            bytes_at_scale[2] <= bytes_at_scale[0].saturating_mul(2),
            "skewed batch bytes grew super-logarithmically: {bytes_at_scale:?}"
        );
        Ok(())
    }

    #[test]
    fn point_midx_sparse_coverage_above_16384_scales_with_table_size()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let hash = HashKind::Sha256;
        let width = hash.byte_len();
        let p0 = format!("pack-{}.idx", "aa".repeat(width));
        let count = 20_000_000usize; // 640 MiB OIDL table!
        let path = dir.path().join("multi-pack-index");
        write_sparse_midx(&path, hash, &[p0.as_bytes()], count, &[], false)?;
        let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
        let mut budget = MAX_POSITIONAL_INDEX_BYTES;
        let mut midx = PointMidx::open(
            &anchor,
            b"multi-pack-index",
            hash,
            crate::store::odb::PACK_LIMIT,
            None,
            &mut budget,
        )?;
        // 17,000 pending positions (> old 16,384 cap): must take windowed probes
        // (and propagate parallel worker byte counters!), reading far less than
        // the 640 MiB OIDL table.
        let mut queries = Vec::with_capacity(17_000);
        for i in 0..17_000u32 {
            let mut raw = [0u8; 32];
            raw[0] = (i % 256) as u8;
            raw[1] = ((i / 256) as u8).saturating_add(1);
            raw[31] = 0x77;
            queries.push(Oid::from_bytes(hash, &raw).map_err(Error::from)?);
        }
        queries.sort_unstable();
        let mut pending: Vec<u32> = (0..queries.len() as u32).collect();
        crate::store::odb::reset_odb_perf_counters();
        let res = midx.mark_present(&mut pending, |pos| queries[pos as usize])?;
        assert!(res.is_some()); // 0 matches -> empty touched set
        let bytes = crate::store::odb::odb_perf_counters().point_index_bytes;
        assert!(
            bytes > 0,
            "parallel coverage reads must be reported in ODB counters"
        );
        assert!(
            bytes < 160 * 1024 * 1024,
            "sparse >16k coverage streamed too many bytes: {bytes} (OIDL = 640 MiB)"
        );
        Ok(())
    }

    #[test]
    fn point_midx_empty_loff_rejected_before_and_after_promotion()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let hash = HashKind::Sha1;
        let width = hash.byte_len();
        let p0 = format!("pack-{}.idx", "44".repeat(width));
        let mut raw_oid = [0u8; 20];
        raw_oid[0] = 0x10;
        raw_oid[19] = 0x01;
        let oid = Oid::from_bytes(hash, &raw_oid).map_err(Error::from)?;

        // Build a valid MIDX with an explicit 0-byte LOFF chunk and a row whose
        // OOFF has the LARGE bit set (index 0 into a 0-row LOFF -> malformed).
        let path = dir.path().join("multi-pack-index");
        let mut pnam = p0.as_bytes().to_vec();
        pnam.push(0);
        while pnam.len() % 4 != 0 {
            pnam.push(0);
        }
        let table_end = 12u64 + 6 * 12;
        let pnam_start = table_end;
        let oidf_start = pnam_start + pnam.len() as u64;
        let oidl_start = oidf_start + FANOUT_SIZE as u64;
        let ooff_start = oidl_start + width as u64;
        let loff_start = ooff_start + 8;
        let body_len = loff_start; // 0-byte LOFF chunk!
        let mut raw = Vec::new();
        raw.extend_from_slice(b"MIDX");
        raw.extend_from_slice(&[1, 1, 5, 0]);
        raw.extend_from_slice(&1u32.to_be_bytes());
        for (tag, off) in [
            (b"PNAM", pnam_start),
            (b"OIDF", oidf_start),
            (b"OIDL", oidl_start),
            (b"OOFF", ooff_start),
            (b"LOFF", loff_start),
            (b"\0\0\0\0", body_len),
        ] {
            raw.extend_from_slice(tag);
            raw.extend_from_slice(&off.to_be_bytes());
        }
        raw.extend_from_slice(&pnam);
        for b in 0..256usize {
            let cum = if b < 0x10 { 0u32 } else { 1u32 };
            raw.extend_from_slice(&cum.to_be_bytes());
        }
        raw.extend_from_slice(oid.as_bytes());
        raw.extend_from_slice(&0u32.to_be_bytes());
        raw.extend_from_slice(&LARGE.to_be_bytes());
        raw.resize(raw.len() + width, 0);
        std::fs::write(&path, &raw)?;

        let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
        let mut budget = MAX_POSITIONAL_INDEX_BYTES;
        let mut midx = PointMidx::open(&anchor, b"multi-pack-index", hash, 16, None, &mut budget)?;
        assert!(matches!(
            midx.find(oid),
            Err(Error::Malformed("multi-pack-index large offset index"))
        ));
        assert!(matches!(
            midx.find_sorted(&[oid]),
            Err(Error::Malformed("multi-pack-index large offset index"))
        ));
        // Promote and verify the resident path STILL rejects the empty LOFF ref!
        let mut pbudget = 1024 * 1024;
        midx.allow_resident(&mut pbudget);
        midx.promote()?;
        assert!(midx.resident.is_some());
        assert!(matches!(
            midx.find_sorted(&[oid]),
            Err(Error::Malformed("multi-pack-index large offset index"))
        ));

        // Verify close_handle + ensure_open identity check on reopen.
        midx.close_handle();
        assert!(!midx.is_handle_open());
        midx.ensure_open()?;
        assert!(midx.is_handle_open());
        midx.close_handle();
        let mut tampered = std::fs::read(&path)?;
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        std::fs::write(&path, &tampered)?;
        assert!(matches!(
            midx.ensure_open(),
            Err(Error::Checksum("multi-pack-index chain"))
        ));
        Ok(())
    }

    #[test]
    fn point_midx_large_bucket_centered_probe_scaling_and_repeat_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let hash = HashKind::Sha1;
        let width = hash.byte_len();
        let p0 = format!("pack-{}.idx", "55".repeat(width));
        let mut pnam = p0.as_bytes().to_vec();
        pnam.push(0);
        while pnam.len() % 4 != 0 {
            pnam.push(0);
        }
        let mut hit_reads = Vec::new();
        let mut miss_reads = Vec::new();
        for &n in &[1536usize, 3072, 6144] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("multi-pack-index");
            let table_end = 12u64 + 5 * 12;
            let pnam_start = table_end;
            let oidf_start = pnam_start + pnam.len() as u64;
            let oidl_start = oidf_start + FANOUT_SIZE as u64;
            let ooff_start = oidl_start + (n * width) as u64;
            let body_len = ooff_start + (n * 8) as u64;
            let mut raw = Vec::with_capacity(body_len as usize + width);
            raw.extend_from_slice(b"MIDX");
            raw.extend_from_slice(&[1, 1, 4, 0]);
            raw.extend_from_slice(&1u32.to_be_bytes());
            for (tag, off) in [
                (b"PNAM", pnam_start),
                (b"OIDF", oidf_start),
                (b"OIDL", oidl_start),
                (b"OOFF", ooff_start),
                (b"\0\0\0\0", body_len),
            ] {
                raw.extend_from_slice(tag);
                raw.extend_from_slice(&off.to_be_bytes());
            }
            raw.extend_from_slice(&pnam);
            for _ in 0..256 {
                raw.extend_from_slice(&(n as u32).to_be_bytes());
            }
            let mut oids = Vec::with_capacity(n);
            for i in 0..n {
                let mut oid_raw = [0u8; 20];
                oid_raw[0] = 0x00;
                let frac = ((i as u64) * (u32::MAX as u64)) / (n as u64);
                oid_raw[1..5].copy_from_slice(&(frac as u32).to_be_bytes());
                oid_raw[19] = 0x02;
                let oid = Oid::from_bytes(hash, &oid_raw).map_err(Error::from)?;
                raw.extend_from_slice(oid.as_bytes());
                oids.push(oid);
            }
            for i in 0..n {
                raw.extend_from_slice(&0u32.to_be_bytes());
                raw.extend_from_slice(&((128 + i * 16) as u32).to_be_bytes());
            }
            raw.resize(raw.len() + width, 0);
            std::fs::write(&path, &raw)?;

            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let mut budget = MAX_POSITIONAL_INDEX_BYTES;
            let mut midx =
                PointMidx::open(&anchor, b"multi-pack-index", hash, 16, None, &mut budget)?;
            let target = oids[n / 2];
            assert!(midx.contains(target)?);
            let after_first_hit = midx.page_reads;
            assert!(
                after_first_hit <= 2,
                "n={n}: PointMidx centered probe hit should take <=2 reads, got {after_first_hit}"
            );
            for _ in 0..16 {
                assert!(midx.contains(target)?);
            }
            assert_eq!(
                midx.page_reads, after_first_hit,
                "n={n}: repeated PointMidx centered-probe lookup must not re-read from disk"
            );
            hit_reads.push(after_first_hit);

            let mut miss_raw = oids[n / 3].as_bytes().to_vec();
            miss_raw[19] = 0x03;
            let miss_oid = Oid::from_bytes(hash, &miss_raw).map_err(Error::from)?;
            let before_miss = midx.page_reads;
            assert!(!midx.contains(miss_oid)?);
            let delta = midx.page_reads - before_miss;
            assert!(
                delta <= 3,
                "n={n}: PointMidx centered probe miss should take <=3 reads, got {delta}"
            );
            miss_reads.push(delta);
        }
        assert!(
            hit_reads[2] <= hit_reads[0] + 2 && miss_reads[2] <= miss_reads[0] + 2,
            "PointMidx large-bucket centered probes scaled super-logarithmically: hits={hit_reads:?} misses={miss_reads:?}"
        );
        Ok(())
    }
}
