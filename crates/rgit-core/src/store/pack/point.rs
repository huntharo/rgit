//! Bounded, positional access to v2 indexes for point reads. Inventory,
//! maintenance and verification use the full, checksummed Index parser.
use super::{
    Anchor, Entry, Error, FANOUT_SIZE, File, HashKind, LARGE, Oid, PACK_HEADER, wide, word,
};

fn file_read_exact_at(file: &mut File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    super::file_read_exact_at(file, buf, offset)?;
    super::super::odb::count_bytes(|perf| perf.point_index_bytes += buf.len());
    Ok(())
}

// The initial LRU holds at most 64 KiB per index. Long walks on unpromoted
// large indexes adaptively expand up to 4 MiB (1024 pages) with O(1) lookup,
// keeping 500+ MiB Chromium indexes strictly memory-bounded. Pages align
// within a table so an OID or offset never straddles a page boundary.
const PAGE_BYTES: usize = 4096;
const MAX_PAGES: usize = 16;
const ADAPTIVE_MAX_PAGES: usize = 1024;
const WORKER_ADAPTIVE_MAX_PAGES: usize = 512;
const CENTER_PROBE_BYTES: usize = 8192;
const PROMOTE_BENEFICIAL_CAP: usize = 96 * 1024 * 1024;
const START: usize = 8 + FANOUT_SIZE;

pub(in crate::store) struct PointIndex {
    file: File,
    fanout: [usize; 257],
    pub(in crate::store) pack_hash: Oid,
    large_rows: usize,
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
    resident: Option<std::sync::Arc<crate::fsx::Snapshot>>,
    // Loaded only by on-disk size queries. An empty snapshot means absent.
    reverse: Option<std::sync::Arc<Vec<u8>>>,
}

impl PointIndex {
    pub(in crate::store) fn open(
        dir: &Anchor,
        name: &[u8],
        hash: HashKind,
        budget: &mut u64,
    ) -> Result<Self, Error> {
        let (mut file, meta) = dir.open_read(name)?;
        if meta.len > (*budget).min(super::MAX_POSITIONAL_INDEX_BYTES) {
            return Err(Error::Limit("repository file size"));
        }
        *budget -= meta.len;
        let mut header = [0; START];
        file_read_exact_at(&mut file, &mut header, 0)?;
        let (_, large_rows) = super::positional_index_layout(&header, hash, meta.len)?;
        let mut fanout = [0; 257];
        for i in 0..256 {
            fanout[i + 1] = word(&header, 8 + i * 4)? as usize;
            if fanout[i + 1] < fanout[i] {
                return Err(Error::Malformed("object index fanout"));
            }
        }
        let width = hash.byte_len();
        let mut trailer = [0; 32];
        file_read_exact_at(
            &mut file,
            &mut trailer[..width],
            meta.len - (2 * width) as u64,
        )?;
        let pack_hash = Oid::from_bytes(hash, &trailer[..width])?;
        if super::super::midx::idx_oid(name, hash).ok() != Some(pack_hash) {
            return Err(Error::Checksum("pack index name"));
        }
        Ok(Self {
            file,
            fanout,
            pack_hash,
            large_rows,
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
            reverse: None,
        })
    }

    // History workers share the exact validated file and any promoted
    // tables. Only the primary session may spend the promotion budget.
    #[cfg(unix)]
    pub(in crate::store) fn history_reader(&self) -> std::io::Result<Self> {
        let page_cap = if self.resident.is_none() && self.count() >= 65_536 {
            WORKER_ADAPTIVE_MAX_PAGES
        } else {
            MAX_PAGES
        };
        Ok(Self {
            file: self.file.try_clone()?,
            fanout: self.fanout,
            pack_hash: self.pack_hash,
            large_rows: self.large_rows,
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
        if self.count() >= 131_072 {
            self.page_cap = self.page_cap.max(ADAPTIVE_MAX_PAGES);
        }
        let Some(len) = self
            .count()
            .checked_mul(self.pack_hash.kind().byte_len() + 8)
            .and_then(|n| n.checked_add(self.large_rows.checked_mul(8)?))
        else {
            return;
        };
        if len <= *budget {
            self.promote_len = len;
            *budget -= len;
        }
    }

    // Sorted or parallel lookups touch OID + CRC + offset pages (~3-4 pread64s
    // per lookup). Promoting once into a shared Arc<Snapshot> wins once the
    // expected random syscalls exceed one sequential read, while keeping cold
    // listings and Chromium-scale (> 96 MiB) indexes strictly unpromoted.
    fn batch_covers_tables(&self, lookups: usize) -> bool {
        if self.promote_len <= 8 * 1024 * 1024 {
            lookups >= self.promote_len.div_ceil(PAGE_BYTES).max(128)
                && (lookups >= 2048 || self.promote_len <= 2 * 1024 * 1024)
        } else {
            lookups >= self.promote_len.div_ceil(8 * PAGE_BYTES).max(2048)
        }
    }

    /// Promote a medium-to-large index (<= 96 MiB) once before forking
    /// parallel worker readers so every lane shares the same immutable
    /// `Arc<Snapshot>` without repeating random `.idx` `pread64` syscalls or
    /// duplicating table memory. Mega-indexes (> 96 MiB, e.g. Chromium's
    /// 591 MiB `.idx`) stay strictly bounded on the adaptive page cache.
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
            // Medium-large `.idx` (8..=96 MiB, e.g. perl5 18 MiB, vscode 76 MiB):
            // once scattered probes hit ~2048 physical reads (~8-16 MiB of syscalls),
            // promote once into a shared resident snapshot to eliminate tens of
            // thousands of `pread64`s while keeping short walks & mega-indexes bounded.
            2048
        }
    }

    fn promote(&mut self) -> Result<(), Error> {
        let file = &mut self.file;
        let tables = crate::fsx::filled(self.promote_len, |tables| {
            file_read_exact_at(file, tables, START as u64)
        })?;
        super::super::odb::count_bytes(|perf| perf.point_resident_bytes += self.promote_len);
        self.resident = Some(std::sync::Arc::new(tables));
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
        if self.pages.len() < self.page_cap {
            let mut data = vec![0u8; byte_len];
            file_read_exact_at(&mut self.file, &mut data, at)?;
            self.page_reads += 1;
            let slot = self.pages.len();
            self.pages.push((at, data));
            self.page_used.push(true);
            self.page_index.insert(at, slot);
            return Ok(slot);
        }
        // O(1) amortized CLOCK eviction without shifting `self.pages`.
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
        if let Err(err) = file_read_exact_at(&mut self.file, &mut data, at) {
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
            return Err(Error::Malformed("pack index row"));
        }
        if self.promote_len != 0 && self.page_reads >= self.promote_threshold() {
            self.promote()?;
        }
        if self.resident.is_some() {
            let offset = usize::try_from(
                table
                    .checked_sub(START as u64)
                    .and_then(|n| n.checked_add((row as u64).checked_mul(width as u64)?))
                    .ok_or(Error::Malformed("pack index row"))?,
            )
            .map_err(|_| Error::Malformed("pack index row"))?;
            return self
                .resident
                .as_deref()
                .and_then(|tables| tables.get(offset..offset + width))
                .ok_or(Error::Malformed("pack index row"));
        }
        let per_page = PAGE_BYTES / width;
        let first = row - row % per_page;
        let slot = self.load_page(table, rows, width, row)?;
        let start = (row - first) * width;
        Ok(&self.pages[slot].1[start..start + width])
    }

    fn id(&mut self, row: usize) -> Result<Oid, Error> {
        let hash = self.pack_hash.kind();
        let bytes = self.record(START as u64, self.count(), hash.byte_len(), row)?;
        Ok(Oid::from_bytes(hash, bytes)?)
    }

    fn lower_bound(&mut self, id: Oid) -> Result<usize, Error> {
        Ok(self.lower_bound_exact(id)?.0)
    }

    fn lower_bound_exact(&mut self, id: Oid) -> Result<(usize, Option<bool>), Error> {
        let first = id.as_bytes()[0] as usize;
        let (mut lo, mut hi) = (self.fanout[first], self.fanout[first + 1]);
        let bucket_end = hi;
        // After promotion, compare borrowed names in place without
        // re-entering the page cache or constructing intermediate OIDs.
        if let Some(resident) = &self.resident {
            let width = self.pack_hash.kind().byte_len();
            let bytes = id.as_bytes();
            let table: &[u8] = resident.as_ref();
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
        // Hashes are usually close to uniformly distributed within the
        // first-byte bucket. Prefetch a small interval at the estimated
        // rank. Bounds, not the estimate, determine the actual answer.
        if lo < hi {
            let bytes = id.as_bytes();
            let (_, estimate) = Self::estimate(bytes, lo, hi, self.prefix_hint);
            let estimate = estimate.clamp(lo, hi - 1);
            let width = self.pack_hash.kind().byte_len();
            let rows = PAGE_BYTES / width;
            let page = estimate - estimate % rows;
            let page_at = START as u64 + page as u64 * width as u64;
            // On large fanout buckets (>= 1024 rows, i.e. >= ~262k objects)
            // when the aligned page is not already cached, read a centered
            // 8 KiB probe window around `estimate` into a reusable scratch
            // buffer so hash variance around the estimate hits on the first
            // `pread64` >99% of the time without blowing the page cache.
            if hi - lo >= 1024 && !self.page_index.contains_key(&page_at) {
                // Reuse the last centered probe window in RAM for repeated or
                // nearby lookups without issuing a fresh `pread64` syscall.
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
                            if &resident[mid * width..][..width] < bytes {
                                lo = mid + 1;
                            } else {
                                hi = mid;
                            }
                        }
                        let matched = lo < bucket_end && &resident[lo * width..][..width] == bytes;
                        return Ok((lo, Some(matched)));
                    }
                }
                let probe_rows = (CENTER_PROBE_BYTES / width).max(1);
                let win_rows = probe_rows.min(hi - lo);
                let w_start = estimate
                    .saturating_sub(win_rows / 2)
                    .clamp(lo, hi - win_rows);
                let byte_len = win_rows * width;
                if self.probe_buf.len() < byte_len {
                    self.probe_buf.resize(byte_len, 0);
                }
                self.probe_range = None;
                file_read_exact_at(
                    &mut self.file,
                    &mut self.probe_buf[..byte_len],
                    START as u64 + w_start as u64 * width as u64,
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
                // Gallop with centered windows on the narrowed side before
                // falling back to exact bisection.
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
                    self.probe_range = None;
                    file_read_exact_at(
                        &mut self.file,
                        &mut self.probe_buf[..bl],
                        START as u64 + ws as u64 * width as u64,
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
            // The entire estimated interval is in one page. Compare
            // native hash bytes there without re-probing the page cache
            // or constructing an OID at each binary search step.
            if self.promote_len != 0 && self.page_reads >= self.promote_threshold() {
                self.promote()?;
            }
            let slot = if self.resident.is_none() {
                self.load_page(START as u64, self.count(), width, start)?
            } else {
                0
            };
            let data = match &self.resident {
                None => self.pages[slot].1.as_slice(),
                Some(resident) => &resident[page * width..],
            };
            let at = |row: usize| {
                let offset = (row - page) * width;
                &data[offset..offset + width]
            };
            if at(start) >= bytes {
                hi = start;
                // Random hash variance around the interpolation estimate is
                // typically 1-2 pages. Gallop downward by pages before falling
                // back to wide binary search across half the fanout bucket.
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
                        self.load_page(START as u64, self.count(), width, p_start)?
                    } else {
                        0
                    };
                    let data = match &self.resident {
                        None => self.pages[slot].1.as_slice(),
                        Some(resident) => &resident[probe_page * width..],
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
                        self.load_page(START as u64, self.count(), width, p_start)?
                    } else {
                        0
                    };
                    let data = match &self.resident {
                        None => self.pages[slot].1.as_slice(),
                        Some(resident) => &resident[probe_page * width..],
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

    // For ascending names the rank error between two neighbors is much
    // smaller than the error across an entire fanout bucket. A previous
    // hit shifts the next guess only. Search bounds always come from disk.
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
        let small_sparse = (count / (4 * (PAGE_BYTES / width))).clamp(64, 2048);
        if pending.len() <= small_sparse {
            for pos in pending {
                if self.contains(id_at(*pos))? {
                    *pos = u32::MAX;
                }
            }
            return Ok(());
        }
        // When `pending` is still sparse relative to the full OID table (e.g.
        // 2,500–25,000 commits against a 245 MiB Linux `.idx`), centered
        // interpolation window probes read O(pending * 4 KiB) instead of
        // streaming hundreds of MiB of unrelated OIDs.
        let oid_window_bytes = if count < 1_500_000 { 2048 } else { 4096 };
        if pending.len().saturating_mul(oid_window_bytes) < count.saturating_mul(width) / 2 {
            let fanout = self.fanout;
            #[cfg(unix)]
            if pending.len() >= 1024 && count >= 524_288 {
                let workers = std::thread::available_parallelism()
                    .map_or(1, |n| n.get().min(8))
                    .min(pending.len() / 256);
                if workers >= 2 {
                    let chunk = pending.len().div_ceil(workers);
                    return std::thread::scope(|scope| {
                        let mut tasks = Vec::with_capacity(workers);
                        let id_at = &id_at;
                        for slice in pending.chunks_mut(chunk) {
                            let mut file = self.file.try_clone()?;
                            tasks.push(std::thread::Builder::new().spawn_scoped(
                                scope,
                                move || {
                                    Self::mark_present_windowed_slice(
                                        &mut file,
                                        &fanout,
                                        count,
                                        width,
                                        oid_window_bytes,
                                        slice,
                                        id_at,
                                    )?;
                                    Ok::<_, Error>(super::super::odb::odb_perf_counters())
                                },
                            )?);
                        }
                        for task in tasks {
                            let counters = task
                                .join()
                                .map_err(|_| Error::Malformed("pack coverage worker failed"))??;
                            super::super::odb::add_scan_perf(&counters);
                        }
                        Ok(())
                    });
                }
            }
            return Self::mark_present_windowed_slice(
                &mut self.file,
                &fanout,
                count,
                width,
                oid_window_bytes,
                pending,
                &id_at,
            );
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

    fn mark_present_windowed_slice(
        file: &mut File,
        fanout: &[usize; 257],
        _count: usize,
        width: usize,
        oid_window_bytes: usize,
        pending: &mut [u32],
        id_at: &impl Fn(u32) -> Oid,
    ) -> Result<(), Error> {
        let oid_rows_cap = (oid_window_bytes / width).max(1);
        let mut oid_buf = vec![0u8; oid_rows_cap * width];
        let mut oid_start = 0usize;
        let mut oid_len = 0usize;
        let mut prev_row = 0usize;
        let mut prev_bucket = usize::MAX;
        let mut hint = None;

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
                            START as u64 + start as u64 * width as u64,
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
            }
        }
        Ok(())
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
            file_read_exact_at(
                file,
                &mut block,
                START as u64 + rows.start as u64 * width as u64,
            )?;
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
            file_read_exact_at(file, bytes, START as u64 + row as u64 * width as u64)?;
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
        let (row, exact) = self.lower_bound_exact(id)?;
        match exact {
            Some(found) => Ok(found),
            None => Ok(row < self.count() && self.id(row)? == id),
        }
    }

    pub(in crate::store) fn find(&mut self, id: Oid) -> Result<Option<Entry>, Error> {
        self.find_entry(id, true)
    }

    // Metadata reads never consume the record CRC. On a large index that
    // column costs an additional random page per request.
    pub(in crate::store) fn find_entry(
        &mut self,
        id: Oid,
        with_crc: bool,
    ) -> Result<Option<Entry>, Error> {
        let (row, exact) = self.lower_bound_exact(id)?;
        let found = match exact {
            Some(matched) => matched,
            None => row < self.count() && self.id(row)? == id,
        };
        if !found {
            return Ok(None);
        }
        let offset = self.offset(row)?;
        let crc = START as u64 + self.count() as u64 * id.kind().byte_len() as u64;
        let mut entry = Entry::from_offset(offset, Some(id));
        if with_crc {
            super::super::odb::bump_point_crc_read();
            entry.stream_crc = Some(word(self.record(crc, self.count(), 4, row)?, 0)?);
        }
        Ok(Some(entry))
    }

    /// Look up a sorted slice of OIDs in one batch. Uses centered
    /// interpolation windows for OIDs and adaptive exact/windowed reads for
    /// CRC/offset/large-offset tables, parallelized across workers on Unix.
    pub(in crate::store) fn find_sorted(
        &mut self,
        sorted_ids: &[Oid],
        need_crc: bool,
    ) -> Result<Vec<Option<Entry>>, Error> {
        if sorted_ids.is_empty() {
            return Ok(Vec::new());
        }
        let count = self.count();
        let width = self.pack_hash.kind().byte_len();
        // For medium indexes (<= 32 MiB) under a large batch that would
        // already trigger promotion, read the contiguous tables once in a
        // single sequential syscall and run zero-syscall in-memory lookup.
        if self.resident.is_none()
            && self.promote_len != 0
            && self.promote_len <= 32 * 1024 * 1024
            && self.batch_covers_tables(sorted_ids.len())
        {
            self.promote()?;
        }
        if let Some(resident) = &self.resident {
            let crc_base = count * width;
            let off_base = crc_base + count * 4;
            let large_base = off_base + count * 4;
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
                    if &resident[mid * width..][..width] < bytes {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo < self.fanout[bucket + 1] && &resident[lo * width..][..width] == bytes {
                    prev_row = lo;
                    let raw_off = word(resident, off_base + lo * 4)?;
                    let offset = if raw_off & LARGE == 0 {
                        u64::from(raw_off)
                    } else {
                        let li = (raw_off & !LARGE) as usize;
                        if li >= self.large_rows {
                            return Err(Error::Malformed("pack index large offset index"));
                        }
                        wide(resident, large_base + li * 8)?
                    };
                    if offset < PACK_HEADER {
                        return Err(Error::Malformed("pack index offset"));
                    }
                    let mut entry = Entry::from_offset(offset, Some(id));
                    if need_crc {
                        super::super::odb::bump_point_crc_read();
                        entry.stream_crc = Some(word(resident, crc_base + lo * 4)?);
                    }
                    out.push(Some(entry));
                } else {
                    prev_row = lo;
                    out.push(None);
                }
            }
            return Ok(out);
        }
        if sorted_ids.len() < 32 {
            return sorted_ids
                .iter()
                .map(|&id| self.find_entry(id, need_crc))
                .collect();
        }
        let fanout = self.fanout;
        let large_rows = self.large_rows;
        // Only spawn worker threads on large indexes (>= 524k objects, ~14+ MiB)
        // where hiding random pread64 latency outweighs thread creation overhead.
        #[cfg(unix)]
        if sorted_ids.len() >= 1024 && count >= 524_288 {
            let workers = std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(8))
                .min(sorted_ids.len() / 256);
            if workers >= 2 {
                let chunk = sorted_ids.len().div_ceil(workers);
                return std::thread::scope(|scope| {
                    let mut tasks = Vec::with_capacity(workers);
                    for slice in sorted_ids.chunks(chunk) {
                        let mut file = self.file.try_clone()?;
                        tasks.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                            let hits = Self::find_sorted_slice(
                                &mut file, &fanout, count, width, large_rows, slice, need_crc,
                            )?;
                            Ok::<_, Error>((hits, super::super::odb::odb_perf_counters()))
                        })?);
                    }
                    let mut out = Vec::with_capacity(sorted_ids.len());
                    for task in tasks {
                        let (part, counters) = task
                            .join()
                            .map_err(|_| Error::Malformed("pack index batch worker failed"))??;
                        super::super::odb::add_scan_perf(&counters);
                        out.extend(part);
                    }
                    Ok(out)
                });
            }
        }
        Self::find_sorted_slice(
            &mut self.file,
            &fanout,
            count,
            width,
            large_rows,
            sorted_ids,
            need_crc,
        )
    }

    #[cfg(unix)]
    pub(in crate::store) fn is_resident(&self) -> bool {
        self.resident.is_some()
    }

    #[cfg(unix)]
    pub(in crate::store) fn clone_for_batch(
        &self,
    ) -> Result<(File, [usize; 257], usize, usize, usize), Error> {
        Ok((
            self.file.try_clone()?,
            self.fanout,
            self.count(),
            self.pack_hash.kind().byte_len(),
            self.large_rows,
        ))
    }

    pub(in crate::store) fn find_sorted_slice(
        file: &mut File,
        fanout: &[usize; 257],
        count: usize,
        width: usize,
        large_rows: usize,
        sorted_ids: &[Oid],
        need_crc: bool,
    ) -> Result<Vec<Option<Entry>>, Error> {
        // A thousand refs in a medium index usually land within 50 rows
        // of the estimate. Retain wider probes for very large buckets.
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
            // Fast path: check if the already-loaded OID window covers `id`.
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
                    // Interpolation estimate centered in the first window.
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
                            START as u64 + start as u64 * width as u64,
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

        // Adaptive clustered CRC/offset/large-offset reads: coalesce nearby
        // sorted rows within one 16 KiB span into a single exact-span pread,
        // while keeping isolated rows as exact 4/8-byte preads (zero read
        // amplification on sparse lookups and huge coalescing on clustered
        // pack-offset regions such as commit windows in 6+ GiB packs).
        const U32_ROWS: usize = TABLE_WINDOW_BYTES / 4;
        const U64_ROWS: usize = TABLE_WINDOW_BYTES / 8;
        // Only merge adjacent hits when the gap between consecutive rows is at
        // most 256 bytes so sparse lookups never suffer read amplification.
        const U32_MAX_GAP: usize = 64;
        const U64_MAX_GAP: usize = 32;
        let mut table_buf: Vec<u8> = Vec::new();
        fn read_u32_clustered<F: FnMut(usize, u32) -> Result<(), Error>>(
            file: &mut File,
            base: u64,
            hits: &[(usize, usize)],
            table_buf: &mut Vec<u8>,
            mut emit: F,
        ) -> Result<(), Error> {
            let mut i = 0;
            let mut b4 = [0u8; 4];
            while i < hits.len() {
                let first_row = hits[i].1;
                let mut end = i + 1;
                while end < hits.len()
                    && hits[end].1.saturating_sub(hits[end - 1].1) <= U32_MAX_GAP
                    && hits[end].1.saturating_sub(first_row) < U32_ROWS
                {
                    end += 1;
                }
                if end - i == 1 {
                    file_read_exact_at(file, &mut b4, base + first_row as u64 * 4)?;
                    emit(i, u32::from_be_bytes(b4))?;
                } else {
                    let last_row = hits[end - 1].1;
                    let span_bytes = (last_row - first_row + 1) * 4;
                    if table_buf.len() < span_bytes {
                        table_buf.resize(span_bytes, 0);
                    }
                    file_read_exact_at(
                        file,
                        &mut table_buf[..span_bytes],
                        base + first_row as u64 * 4,
                    )?;
                    for (hit_i, &(_, row)) in hits[i..end].iter().enumerate() {
                        emit(i + hit_i, word(table_buf, (row - first_row) * 4)?)?;
                    }
                }
                i = end;
            }
            Ok(())
        }

        let crc_base = START as u64 + count as u64 * width as u64;
        let mut crcs = if need_crc {
            let mut v = Vec::with_capacity(hits.len());
            read_u32_clustered(file, crc_base, &hits, &mut table_buf, |_, val| {
                v.push(Some(val));
                Ok(())
            })?;
            v
        } else {
            vec![None; hits.len()]
        };

        let off_base = crc_base + count as u64 * 4;
        let mut raw_offsets = Vec::with_capacity(hits.len());
        let mut large_needed: Vec<(usize, usize)> = Vec::new();
        read_u32_clustered(file, off_base, &hits, &mut table_buf, |hit_i, val| {
            if val & LARGE == 0 {
                raw_offsets.push(u64::from(val));
            } else {
                let pos = (val & !LARGE) as usize;
                if pos >= large_rows {
                    return Err(Error::Malformed("pack index large offset index"));
                }
                raw_offsets.push(0);
                large_needed.push((pos, hit_i));
            }
            Ok(())
        })?;

        if !large_needed.is_empty() {
            large_needed.sort_unstable_by_key(|&(pos, _)| pos);
            let large_base = off_base + count as u64 * 4;
            let mut i = 0;
            let mut b8 = [0u8; 8];
            while i < large_needed.len() {
                let first_pos = large_needed[i].0;
                let mut end = i + 1;
                while end < large_needed.len()
                    && large_needed[end].0.saturating_sub(large_needed[end - 1].0) <= U64_MAX_GAP
                    && large_needed[end].0.saturating_sub(first_pos) < U64_ROWS
                {
                    end += 1;
                }
                if end - i == 1 {
                    let (pos, hit_i) = large_needed[i];
                    file_read_exact_at(file, &mut b8, large_base + pos as u64 * 8)?;
                    raw_offsets[hit_i] = u64::from_be_bytes(b8);
                } else {
                    let last_pos = large_needed[end - 1].0;
                    let span_bytes = (last_pos - first_pos + 1) * 8;
                    if table_buf.len() < span_bytes {
                        table_buf.resize(span_bytes, 0);
                    }
                    file_read_exact_at(
                        file,
                        &mut table_buf[..span_bytes],
                        large_base + first_pos as u64 * 8,
                    )?;
                    for &(pos, hit_i) in &large_needed[i..end] {
                        raw_offsets[hit_i] = wide(&table_buf, (pos - first_pos) * 8)?;
                    }
                }
                i = end;
            }
        }

        for ((&(idx, _), offset), crc) in hits.iter().zip(raw_offsets).zip(crcs.drain(..)) {
            if offset < PACK_HEADER {
                return Err(Error::Malformed("pack index offset"));
            }
            let mut entry = Entry::from_offset(offset, Some(sorted_ids[idx]));
            entry.stream_crc = crc;
            out[idx] = Some(entry);
        }
        Ok(out)
    }

    fn offset(&mut self, row: usize) -> Result<u64, Error> {
        let start =
            START as u64 + self.count() as u64 * (self.pack_hash.kind().byte_len() as u64 + 4);
        let value = word(self.record(start, self.count(), 4, row)?, 0)?;
        let offset = if value & LARGE == 0 {
            u64::from(value)
        } else {
            let pos = (value & !LARGE) as usize;
            if pos >= self.large_rows {
                return Err(Error::Malformed("pack index large offset index"));
            }
            let at = start + self.count() as u64 * 4;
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
        if count > super::MAX_PACK_OBJECTS {
            return Ok(None);
        }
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
            let mut budget = size as u64;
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
            let mut budget = 4 * 1024 * 1024u64;
            let mut index = PointIndex::open(&anchor, name.as_bytes(), hash, &mut budget)?;
            // A second pack can contribute IDs past the last cached row
            // of this bucket. A narrowed empty interval is a miss.
            let mut other = oid(255)?.as_bytes().to_vec();
            other[width - 1] = 1;
            let mut batch = vec![oid(17)?; 32];
            batch.push(Oid::from_bytes(hash, &other).map_err(crate::Error::from)?);
            let found = index.find_sorted(&batch, true)?;
            assert!(found[0].is_some() && found[32].is_none());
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
            let mut budget = 4 * 1024 * 1024u64;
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

    #[test]
    fn sparse_over_16m_pack_index_opens_counts_and_looks_up_with_bounded_memory()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Seek, SeekFrom, Write};

        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let width = hash.byte_len();
            let name = format!("pack-{}.idx", "00".repeat(width));
            // 20,000,000 objects (> MAX_PACK_OBJECTS = 16,777,216) + 1 large offset row.
            let count = 20_000_000u64;
            let large_rows = 1u64;
            let oids_start = START as u64;
            let crcs_start = oids_start + count * width as u64;
            let offsets_start = crcs_start + count * 4;
            let large_start = offsets_start + count * 4;
            let total_size = large_start + large_rows * 8 + 2 * width as u64;

            let mut file = File::create(dir.path().join(&name))?;
            file.write_all(b"\xfftOc\0\0\0\x02")?;
            // Uniform fanout across 256 buckets.
            for b in 0..256u64 {
                let cum = ((b + 1) * count / 256) as u32;
                file.write_all(&cum.to_be_bytes())?;
            }
            file.set_len(total_size)?;

            // Populate a known OID at the end of bucket 0x80 so the sparse bucket
            // (zeros followed by 0x80ff..) is monotonically sorted.
            let row = ((0x81u64 * count / 256) - 1) as usize;
            let mut raw_oid = [0u8; 32];
            raw_oid[0] = 0x80;
            raw_oid[1] = 0xff;
            raw_oid[2] = 0xff;
            raw_oid[width - 1] = 0x07;
            let oid = Oid::from_bytes(hash, &raw_oid[..width]).map_err(Error::from)?;
            let expected_crc = 0x1234_5678u32;
            let expected_offset = (1u64 << 33) + 8192;

            file.seek(SeekFrom::Start(oids_start + row as u64 * width as u64))?;
            file.write_all(oid.as_bytes())?;
            file.seek(SeekFrom::Start(crcs_start + row as u64 * 4))?;
            file.write_all(&expected_crc.to_be_bytes())?;
            file.seek(SeekFrom::Start(offsets_start + row as u64 * 4))?;
            file.write_all(&LARGE.to_be_bytes())?; // large index 0
            file.seek(SeekFrom::Start(large_start))?;
            file.write_all(&expected_offset.to_be_bytes())?;
            file.sync_data()?;
            drop(file);

            // Header-only and streaming object counts work without loading tables.
            assert_eq!(
                crate::store::pack::idx_object_count(&anchor, name.as_bytes(), hash)?,
                count as usize
            );
            let mut loose = std::collections::HashSet::new();
            let (in_pack, _, _) =
                crate::store::pack::count_index(&anchor, name.as_bytes(), hash, &mut loose)?;
            assert_eq!(in_pack, count as usize);

            // PointIndex opens and resolves the >16.77M row with bounded pages.
            let mut budget = crate::store::pack::MAX_POSITIONAL_INDEX_BYTES;
            let mut point = PointIndex::open(&anchor, name.as_bytes(), hash, &mut budget)?;
            assert_eq!(point.count(), count as usize);
            assert_eq!(
                budget,
                crate::store::pack::MAX_POSITIONAL_INDEX_BYTES - total_size
            );
            assert_eq!(point.page_reads, 0);
            let entry = point.find(oid)?.ok_or("missing >16.77M entry")?;
            assert_eq!(entry.offset, expected_offset);
            assert_eq!(entry.stream_crc, Some(expected_crc));
            assert!(point.contains(oid)?);
            assert!(point.pages.len() <= MAX_PAGES);
            assert!(point.page_reads <= 12);
            // Reverse index lookup declines > MAX_PACK_OBJECTS safely without OOM.
            assert_eq!(
                point.record_end(&anchor, expected_offset, expected_offset + 100)?,
                None
            );

            // Full in-memory read_index STILL rejects > MAX_PACK_OBJECTS.
            assert!(
                crate::store::pack::read_index(
                    &anchor,
                    name.as_bytes(),
                    hash,
                    crate::store::odb::PACK_INDEX_LIMIT,
                )
                .is_err()
            );

            // Positional cap (> MAX_POSITIONAL_PACK_OBJECTS) fails closed.
            let over_name = format!("pack-{}.idx", "ff".repeat(width));
            let over_count = (crate::store::pack::MAX_POSITIONAL_PACK_OBJECTS + 1) as u64;
            let over_size = START as u64 + over_count * (width as u64 + 8) + 2 * width as u64;
            let mut over_file = File::create(dir.path().join(&over_name))?;
            over_file.write_all(b"\xfftOc\0\0\0\x02")?;
            over_file.write_all(&[0; FANOUT_SIZE - 4])?;
            over_file.write_all(&(over_count as u32).to_be_bytes())?;
            over_file.set_len(over_size)?;
            let mut over_budget = crate::store::pack::MAX_POSITIONAL_INDEX_BYTES;
            assert!(matches!(
                PointIndex::open(&anchor, over_name.as_bytes(), hash, &mut over_budget),
                Err(Error::Limit("object index count"))
            ));
        }
        Ok(())
    }

    #[test]
    fn point_index_n_2n_4n_scaling_is_o_log_n() -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Seek, SeekFrom, Write};

        let mut pages = Vec::new();
        for &count in &[1_000_000u64, 2_000_000, 4_000_000, 20_000_000] {
            let dir = tempfile::tempdir()?;
            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let hash = HashKind::Sha1;
            let width = hash.byte_len();
            let name = format!("pack-{}.idx", "00".repeat(width));
            let oids_start = START as u64;
            let crcs_start = oids_start + count * width as u64;
            let offsets_start = crcs_start + count * 4;
            let total_size = offsets_start + count * 4 + 2 * width as u64;

            let mut file = File::create(dir.path().join(&name))?;
            file.write_all(b"\xfftOc\0\0\0\x02")?;
            for b in 0..256u64 {
                file.write_all(&(((b + 1) * count / 256) as u32).to_be_bytes())?;
            }
            file.set_len(total_size)?;
            let row = ((0x43u64 * count / 256) - 1) as usize;
            let mut raw = [0u8; 20];
            raw[0] = 0x42;
            raw[1] = 0xff;
            raw[2] = 0xff;
            raw[19] = 0x09;
            let oid = Oid::from_bytes(hash, &raw).map_err(Error::from)?;
            file.seek(SeekFrom::Start(oids_start + row as u64 * width as u64))?;
            file.write_all(oid.as_bytes())?;
            file.seek(SeekFrom::Start(crcs_start + row as u64 * 4))?;
            file.write_all(&0xdead_beefu32.to_be_bytes())?;
            file.seek(SeekFrom::Start(offsets_start + row as u64 * 4))?;
            file.write_all(&128u32.to_be_bytes())?;
            drop(file);

            let mut budget = crate::store::pack::MAX_POSITIONAL_INDEX_BYTES;
            let mut point = PointIndex::open(&anchor, name.as_bytes(), hash, &mut budget)?;
            let hit = point.find(oid)?.ok_or("missing row")?;
            assert_eq!(hit.offset, 128);
            assert!(point.page_reads <= 12);
            pages.push(point.page_reads);
        }
        assert!(
            pages[3] <= pages[0] + 6,
            "PointIndex pages grew super-logarithmically: {pages:?}"
        );
        Ok(())
    }

    #[test]
    fn point_index_large_bucket_centered_probe_scaling_and_repeat_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;

        let hash = HashKind::Sha1;
        let width = hash.byte_len();
        let mut hit_reads = Vec::new();
        let mut miss_reads = Vec::new();
        for &n in &[1536usize, 3072, 6144] {
            let dir = tempfile::tempdir()?;
            let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let name = format!("pack-{}.idx", "11".repeat(width));
            let mut file = File::create(dir.path().join(&name))?;
            file.write_all(b"\xfftOc\0\0\0\x02")?;
            // Put all `n` sorted OIDs in first-byte bucket 0x00 (`n >= 1024`).
            for _ in 0..256 {
                file.write_all(&(n as u32).to_be_bytes())?;
            }
            let mut oids = Vec::with_capacity(n);
            for i in 0..n {
                let mut raw = [0u8; 20];
                raw[0] = 0x00;
                // Uniformly spread across [0..u32::MAX] in bytes 1..5.
                let frac = ((i as u64) * (u32::MAX as u64)) / (n as u64);
                raw[1..5].copy_from_slice(&(frac as u32).to_be_bytes());
                raw[19] = 0x02;
                let oid = Oid::from_bytes(hash, &raw).map_err(Error::from)?;
                file.write_all(oid.as_bytes())?;
                oids.push(oid);
            }
            for i in 0..n {
                file.write_all(&(i as u32).to_be_bytes())?;
            }
            for i in 0..n {
                file.write_all(&((128 + i * 16) as u32).to_be_bytes())?;
            }
            file.write_all(&[0x11u8; 20])?;
            file.write_all(&[0x22u8; 20])?;
            drop(file);

            let mut budget = crate::store::pack::MAX_POSITIONAL_INDEX_BYTES;
            let mut point = PointIndex::open(&anchor, name.as_bytes(), hash, &mut budget)?;
            let target = oids[n / 2];
            assert!(point.contains(target)?);
            let after_first_hit = point.page_reads;
            assert!(
                after_first_hit <= 2,
                "n={n}: centered probe hit should take <=2 reads, got {after_first_hit}"
            );
            // Repeating the exact same lookup must reuse the cached centered probe (0 reads).
            for _ in 0..16 {
                assert!(point.contains(target)?);
            }
            assert_eq!(
                point.page_reads, after_first_hit,
                "n={n}: repeated centered-probe lookup must not re-read from disk"
            );
            hit_reads.push(after_first_hit);

            // Miss between two adjacent OIDs inside the same large bucket.
            let mut miss_raw = oids[n / 3].as_bytes().to_vec();
            miss_raw[19] = 0x03;
            let miss_oid = Oid::from_bytes(hash, &miss_raw).map_err(Error::from)?;
            let before_miss = point.page_reads;
            assert!(!point.contains(miss_oid)?);
            let delta = point.page_reads - before_miss;
            assert!(
                delta <= 3,
                "n={n}: centered probe miss should take <=3 reads, got {delta}"
            );
            miss_reads.push(delta);
        }
        assert!(
            hit_reads[2] <= hit_reads[0] + 2 && miss_reads[2] <= miss_reads[0] + 2,
            "large-bucket centered probes scaled super-logarithmically: hits={hit_reads:?} misses={miss_reads:?}"
        );
        Ok(())
    }
}
