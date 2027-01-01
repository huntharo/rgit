//! Git-style patch identification from byte-oriented unified and combined diffs.

use std::io::BufRead;

use bstr::ByteSlice;
use sha2::{Digest, Sha256};

use crate::{Error, ObjectId, store::HashKind};

const LIMIT: usize = 512 * 1024 * 1024;
const MAX_COMBINED_PARENTS: usize = 1024;
const READ_BUF_SIZE: usize = 128 * 1024;
const NORM_BUF_SIZE: usize = 16 * 1024;

/// Bitmask of the four ASCII bytes Git's `sane_ctype` treats as whitespace in
/// `patch-id` (`' '`, `'\t'`, `'\r'`, `'\n'`). Form feed (`0x0C`) and vertical
/// tab (`0x0B`) are intentionally NOT stripped, matching C Git.
const SPACE_MASK: u64 = (1u64 << b' ') | (1u64 << b'\t') | (1u64 << b'\r') | (1u64 << b'\n');

/// Branchless lookup table for non-whitespace bytes (`1` = keep, `0` = strip).
const KEEP: [u8; 256] = {
    let mut table = [1u8; 256];
    table[b' ' as usize] = 0;
    table[b'\t' as usize] = 0;
    table[b'\r' as usize] = 0;
    table[b'\n' as usize] = 0;
    table
};

#[inline(always)]
fn strip_branchless(src: &[u8], dst: &mut [u8]) -> usize {
    let mut k = 0usize;
    for &b in src {
        if k < dst.len() {
            dst[k] = b;
            k += usize::from(KEEP[b as usize]);
        }
    }
    k
}

#[inline(always)]
fn is_patch_space(byte: u8) -> bool {
    byte <= b' ' && (SPACE_MASK & (1u64 << byte)) != 0
}

#[inline(always)]
fn patch_space(byte: &u8) -> bool {
    is_patch_space(*byte)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Mode {
    Stable,
    Unstable,
    Verbatim,
}

pub struct PatchId {
    pub patch: ObjectId,
    pub commit: ObjectId,
}

/// Read git diff, diff-tree, combined merge diff (`--cc`/`--combined`) or
/// format-patch records from an input stream.
pub fn read(
    mut input: impl BufRead,
    hash: HashKind,
    mode: Mode,
    mut visit: impl FnMut(PatchId) -> std::io::Result<()>,
) -> Result<(), Error> {
    let mut commit = ObjectId::null(hash);
    let mut state = Patch::new(hash, mode);
    let mut buf = vec![0u8; READ_BUF_SIZE];
    let mut start = 0usize;
    let mut end = 0usize;
    let mut scan_from = 0usize;
    let mut overflow = Vec::new();

    loop {
        if start == end {
            start = 0;
            scan_from = 0;
            end = input.read(&mut buf)?;
            if end == 0 {
                break;
            }
        }

        while start < end {
            // Single-pass fused unified-hunk scanner: scans and strips
            // whitespace directly into `norm_buf` without an intermediate
            // newline pre-scan or per-word copies. Only invoke when starting
            // at a fresh line (`scan_from == 0`) so short chunk refills never
            // re-scan an incomplete long hunk line from byte 0.
            if overflow.is_empty()
                && scan_from == 0
                && !state.stopped
                && state.mode != Mode::Verbatim
            {
                let consumed = state.consume_unified_hunk(&buf[start..end])?;
                if consumed > 0 {
                    start += consumed;
                    if start == end {
                        break;
                    }
                    continue;
                }
            }

            let unscanned = &buf[start + scan_from..end];
            if let Some(rel_nl) = unscanned.find_byte(b'\n') {
                let line_end = start + scan_from + rel_nl + 1;
                scan_from = 0;
                if overflow.is_empty() {
                    let line = &buf[start..line_end];
                    start = line_end;
                    process_line(&mut state, &mut commit, line, hash, &mut visit)?;
                } else {
                    if overflow.len().saturating_add(line_end - start) > LIMIT {
                        return Err(limit());
                    }
                    overflow.extend_from_slice(&buf[start..line_end]);
                    start = line_end;
                    process_line(&mut state, &mut commit, &overflow, hash, &mut visit)?;
                    overflow.clear();
                }
            } else {
                // Incomplete line at the tail of `buf`.
                let tail_len = end - start;
                if overflow.is_empty() && tail_len < READ_BUF_SIZE / 2 {
                    if start > 0 {
                        buf.copy_within(start..end, 0);
                        start = 0;
                        end = tail_len;
                    }
                    scan_from = tail_len;
                    let n = input.read(&mut buf[end..])?;
                    if n == 0 {
                        // EOF without trailing newline.
                        let line = &buf[..end];
                        start = end;
                        scan_from = 0;
                        process_line(&mut state, &mut commit, line, hash, &mut visit)?;
                        break;
                    }
                    end += n;
                } else {
                    if overflow.len().saturating_add(tail_len) > LIMIT {
                        return Err(limit());
                    }
                    overflow.extend_from_slice(&buf[start..end]);
                    start = end;
                    scan_from = 0;
                }
            }
        }
    }

    if !overflow.is_empty() {
        process_line(&mut state, &mut commit, &overflow, hash, &mut visit)?;
    }

    if let Some(patch) = state.finish()? {
        visit(PatchId { patch, commit })?;
    }
    Ok(())
}

#[inline]
fn process_line(
    state: &mut Patch,
    commit: &mut ObjectId,
    line: &[u8],
    hash: HashKind,
    visit: &mut impl FnMut(PatchId) -> std::io::Result<()>,
) -> Result<(), Error> {
    if !state.in_hunk()
        && let Some(next) = object_marker(line, hash)
    {
        if let Some(patch) = state.finish()? {
            visit(PatchId {
                patch,
                commit: *commit,
            })?;
        }
        *commit = next;
        state.reset();
    } else {
        state.line(line)?;
    }
    Ok(())
}

fn limit() -> Error {
    Error::GraphLimit {
        resource: "patch ID bytes",
        limit: LIMIT,
    }
}

#[inline]
fn object_marker(line: &[u8], hash: HashKind) -> Option<ObjectId> {
    let first = *line.first()?;
    let rest = match first {
        b'c' => line.strip_prefix(b"commit ").unwrap_or(line),
        b'F' => line.strip_prefix(b"From ").unwrap_or(line),
        b'd' => line.strip_prefix(b"diff-tree ").unwrap_or(line),
        b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' => line,
        _ => return None,
    };
    let width = hash.byte_len() * 2;
    if rest.len() < width {
        return None;
    }
    if rest.get(width).is_some_and(|b| !patch_space(b)) {
        return None;
    }
    ObjectId::from_hex(&rest[..width]).ok()
}

/// Fast, allocation-free FIPS 180-4 SHA-1 hasher with a 16-word circular
/// message schedule kept in registers. Patch-id is a content fingerprint
/// (summed mod 2^160 across files in stable mode), not an object-store
/// collision-detection boundary.
struct Sha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha1 {
    const INIT: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];

    fn new() -> Self {
        Self {
            state: Self::INIT,
            buf: [0; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn reset(&mut self) {
        self.state = Self::INIT;
        self.buf_len = 0;
        self.total_bytes = 0;
    }

    #[inline]
    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for block in chunks {
            self.compress(block);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finish_and_reset(&mut self) -> [u8; 20] {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        self.reset();
        out
    }

    #[inline(always)]
    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 16];
        for (word, chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*chunk);
        }

        let [mut a, mut b, mut c, mut d, mut e] = self.state;

        macro_rules! expand {
            ($i:literal) => {{
                const S: usize = $i & 15;
                w[S] = (w[(S + 13) & 15] ^ w[(S + 8) & 15] ^ w[(S + 2) & 15] ^ w[S]).rotate_left(1);
                w[S]
            }};
        }

        macro_rules! r0 {
            ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $w:expr) => {
                $e = $e
                    .wrapping_add($a.rotate_left(5))
                    .wrapping_add((($c ^ $d) & $b) ^ $d)
                    .wrapping_add(0x5a82_7999)
                    .wrapping_add($w);
                $b = $b.rotate_left(30);
            };
        }
        macro_rules! r1 {
            ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $w:expr) => {
                $e = $e
                    .wrapping_add($a.rotate_left(5))
                    .wrapping_add($b ^ $c ^ $d)
                    .wrapping_add(0x6ed9_eba1)
                    .wrapping_add($w);
                $b = $b.rotate_left(30);
            };
        }
        macro_rules! r2 {
            ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $w:expr) => {
                $e = $e
                    .wrapping_add($a.rotate_left(5))
                    .wrapping_add((($b | $c) & $d) | ($b & $c))
                    .wrapping_add(0x8f1b_bcdc)
                    .wrapping_add($w);
                $b = $b.rotate_left(30);
            };
        }
        macro_rules! r3 {
            ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $w:expr) => {
                $e = $e
                    .wrapping_add($a.rotate_left(5))
                    .wrapping_add($b ^ $c ^ $d)
                    .wrapping_add(0xca62_c1d6)
                    .wrapping_add($w);
                $b = $b.rotate_left(30);
            };
        }

        macro_rules! step5 {
            ($r:ident, $i0:literal, $i1:literal, $i2:literal, $i3:literal, $i4:literal) => {
                $r!(a, b, c, d, e, expand!($i0));
                $r!(e, a, b, c, d, expand!($i1));
                $r!(d, e, a, b, c, expand!($i2));
                $r!(c, d, e, a, b, expand!($i3));
                $r!(b, c, d, e, a, expand!($i4));
            };
        }

        // Rounds 0..16 (direct from block)
        r0!(a, b, c, d, e, w[0]);
        r0!(e, a, b, c, d, w[1]);
        r0!(d, e, a, b, c, w[2]);
        r0!(c, d, e, a, b, w[3]);
        r0!(b, c, d, e, a, w[4]);
        r0!(a, b, c, d, e, w[5]);
        r0!(e, a, b, c, d, w[6]);
        r0!(d, e, a, b, c, w[7]);
        r0!(c, d, e, a, b, w[8]);
        r0!(b, c, d, e, a, w[9]);
        r0!(a, b, c, d, e, w[10]);
        r0!(e, a, b, c, d, w[11]);
        r0!(d, e, a, b, c, w[12]);
        r0!(c, d, e, a, b, w[13]);
        r0!(b, c, d, e, a, w[14]);
        r0!(a, b, c, d, e, w[15]);
        // Rounds 16..20
        r0!(e, a, b, c, d, expand!(16));
        r0!(d, e, a, b, c, expand!(17));
        r0!(c, d, e, a, b, expand!(18));
        r0!(b, c, d, e, a, expand!(19));
        // Rounds 20..40 (compile-time constant indices so LLVM promotes w[0..16] to registers)
        step5!(r1, 20, 21, 22, 23, 24);
        step5!(r1, 25, 26, 27, 28, 29);
        step5!(r1, 30, 31, 32, 33, 34);
        step5!(r1, 35, 36, 37, 38, 39);
        // Rounds 40..60
        step5!(r2, 40, 41, 42, 43, 44);
        step5!(r2, 45, 46, 47, 48, 49);
        step5!(r2, 50, 51, 52, 53, 54);
        step5!(r2, 55, 56, 57, 58, 59);
        // Rounds 60..80
        step5!(r3, 60, 61, 62, 63, 64);
        step5!(r3, 65, 66, 67, 68, 69);
        step5!(r3, 70, 71, 72, 73, 74);
        step5!(r3, 75, 76, 77, 78, 79);

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }
}

enum PatchHasher {
    Sha1(Sha1),
    Sha256(Sha256),
}

impl PatchHasher {
    fn new(kind: HashKind) -> Self {
        match kind {
            HashKind::Sha1 => Self::Sha1(Sha1::new()),
            HashKind::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Sha1(h) => h.reset(),
            Self::Sha256(h) => Digest::reset(h),
        }
    }

    #[inline]
    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(h) => h.update(bytes),
            Self::Sha256(h) => h.update(bytes),
        }
    }

    fn finish_and_reset(&mut self, out: &mut [u8; 32]) -> usize {
        match self {
            Self::Sha1(h) => {
                let d = h.finish_and_reset();
                out[..20].copy_from_slice(&d);
                20
            }
            Self::Sha256(h) => {
                let d = h.finalize_reset();
                out.copy_from_slice(&d);
                32
            }
        }
    }
}

enum HunkState {
    None,
    Unified(usize, usize),
    Combined { old: Vec<usize>, new: usize },
}

impl HunkState {
    #[inline(always)]
    fn active(&self) -> bool {
        match self {
            Self::None => false,
            Self::Unified(0, 0) => false,
            Self::Unified(_, _) => true,
            Self::Combined { old, new } => *new != 0 || old.iter().any(|&count| count != 0),
        }
    }
}

struct Patch {
    hash: HashKind,
    mode: Mode,
    seen: bool,
    combined: bool,
    file: PatchHasher,
    norm_buf: Box<[u8; NORM_BUF_SIZE]>,
    norm_len: usize,
    total: [u8; 32],
    hunk: HunkState,
    index: Vec<u8>,
    header: bool,
    binary: bool,
    stopped: bool,
    bytes: usize,
}

impl Patch {
    fn new(hash: HashKind, mode: Mode) -> Self {
        Self {
            hash,
            mode,
            seen: false,
            combined: false,
            file: PatchHasher::new(hash),
            norm_buf: Box::new([0u8; NORM_BUF_SIZE]),
            norm_len: 0,
            total: [0; 32],
            hunk: HunkState::None,
            index: Vec::new(),
            header: false,
            binary: false,
            stopped: false,
            bytes: 0,
        }
    }

    fn reset(&mut self) {
        self.seen = false;
        self.combined = false;
        self.file.reset();
        self.norm_len = 0;
        self.total = [0; 32];
        self.hunk = HunkState::None;
        self.index.clear();
        self.header = false;
        self.binary = false;
        self.stopped = false;
        self.bytes = 0;
    }

    #[inline(always)]
    fn in_hunk(&self) -> bool {
        self.hunk.active()
    }

    #[inline(always)]
    fn charge_bytes(&mut self, len: usize) -> Result<(), Error> {
        self.bytes = self.bytes.saturating_add(len);
        if self.bytes > LIMIT {
            return Err(limit());
        }
        Ok(())
    }

    /// Single-pass fused scanner for active unified hunks in non-verbatim modes.
    /// Processes as many complete lines as fit in `chunk`, stripping ASCII
    /// whitespace (` `, `\t`, `\r`, `\n`) directly into `self.norm_buf` in one
    /// pass without a separate newline pre-scan or per-word copies.
    /// Returns the number of input bytes consumed.
    #[inline]
    fn consume_unified_hunk(&mut self, chunk: &[u8]) -> Result<usize, Error> {
        let HunkState::Unified(mut old, mut new) = self.hunk else {
            return Ok(0);
        };
        if old == 0 && new == 0 {
            return Ok(0);
        }

        let mut pos = 0usize;
        let len = chunk.len();
        let mut n = self.norm_len;
        let mut charged = self.bytes;
        let norm = &mut *self.norm_buf;
        let file = &mut self.file;

        while pos < len && (old != 0 || new != 0) {
            let lead = chunk[pos];
            let (next_old, next_new) = match lead {
                b' ' => {
                    let Some(o) = old.checked_sub(1) else {
                        self.hunk = HunkState::Unified(old, new);
                        self.norm_len = n;
                        self.bytes = charged;
                        return Err(Error::UnsupportedCapability(
                            "invalid old patch ID hunk size",
                        ));
                    };
                    let Some(nw) = new.checked_sub(1) else {
                        self.hunk = HunkState::Unified(old, new);
                        self.norm_len = n;
                        self.bytes = charged;
                        return Err(Error::UnsupportedCapability(
                            "invalid new patch ID hunk size",
                        ));
                    };
                    (o, nw)
                }
                b'-' => {
                    let Some(o) = old.checked_sub(1) else {
                        self.hunk = HunkState::Unified(old, new);
                        self.norm_len = n;
                        self.bytes = charged;
                        return Err(Error::UnsupportedCapability(
                            "invalid old patch ID hunk size",
                        ));
                    };
                    (o, new)
                }
                b'+' => {
                    let Some(nw) = new.checked_sub(1) else {
                        self.hunk = HunkState::Unified(old, new);
                        self.norm_len = n;
                        self.bytes = charged;
                        return Err(Error::UnsupportedCapability(
                            "invalid new patch ID hunk size",
                        ));
                    };
                    (old, nw)
                }
                // Let the line-oriented slow path handle `\ No newline at end of file`
                // and error diagnostics.
                _ => break,
            };

            let Some(nl) = chunk[pos..].find_byte(b'\n') else {
                break;
            };
            let line_len = nl + 1;
            charged = charged.saturating_add(line_len);
            if charged > LIMIT {
                self.hunk = HunkState::Unified(old, new);
                self.norm_len = n;
                self.bytes = charged;
                return Err(limit());
            }

            let line = &chunk[pos..pos + nl];
            if nl <= NORM_BUF_SIZE {
                if n + nl > NORM_BUF_SIZE {
                    file.update(&norm[..n]);
                    n = 0;
                }
                n += strip_branchless(line, &mut norm[n..n + nl]);
            } else {
                for piece in line.chunks(NORM_BUF_SIZE) {
                    if n + piece.len() > NORM_BUF_SIZE {
                        file.update(&norm[..n]);
                        n = 0;
                    }
                    n += strip_branchless(piece, &mut norm[n..n + piece.len()]);
                }
            }

            old = next_old;
            new = next_new;
            pos += line_len;
        }

        self.hunk = HunkState::Unified(old, new);
        self.norm_len = n;
        self.bytes = charged;
        Ok(pos)
    }

    #[inline]
    fn line(&mut self, line: &[u8]) -> Result<(), Error> {
        if self.stopped {
            return Ok(());
        }
        if let HunkState::Unified(old, new) = &mut self.hunk
            && (*old != 0 || *new != 0)
        {
            match line.first() {
                Some(b' ') => {
                    *old = old.checked_sub(1).ok_or(Error::UnsupportedCapability(
                        "invalid old patch ID hunk size",
                    ))?;
                    *new = new.checked_sub(1).ok_or(Error::UnsupportedCapability(
                        "invalid new patch ID hunk size",
                    ))?;
                }
                Some(b'-') => {
                    *old = old.checked_sub(1).ok_or(Error::UnsupportedCapability(
                        "invalid old patch ID hunk size",
                    ))?;
                }
                Some(b'+') => {
                    *new = new.checked_sub(1).ok_or(Error::UnsupportedCapability(
                        "invalid new patch ID hunk size",
                    ))?;
                }
                Some(b'\\') if line.starts_with(b"\\ No newline at end of file") => {
                    if self.mode != Mode::Verbatim {
                        return Ok(());
                    }
                }
                _ => {
                    return Err(Error::UnsupportedCapability("invalid patch ID hunk line"));
                }
            }
            self.charge_bytes(line.len())?;
            self.update(line, 0);
            return Ok(());
        }
        self.line_slow(line)
    }

    fn line_slow(&mut self, line: &[u8]) -> Result<(), Error> {
        if !self.in_hunk() && line.starts_with(b"diff ") {
            let is_combined =
                line.starts_with(b"diff --cc ") || line.starts_with(b"diff --combined ");
            let follows_binary = self.binary;
            if self.seen && !self.header && !self.binary && self.mode != Mode::Unstable {
                self.flush();
            }
            self.seen = true;
            self.combined = is_combined;
            self.header = true;
            self.binary = false;
            self.hunk = HunkState::None;
            self.index.clear();
            // Git's input format treats the first diff header after binary
            // payload as the delimiter that ends that payload.
            if follows_binary {
                return Ok(());
            }
        } else if !self.seen || self.binary {
            return Ok(());
        } else if line.starts_with(b"\\ No newline at end of file") {
            if self.mode != Mode::Verbatim {
                return Ok(());
            }
        } else if let Some(index) = line.strip_prefix(b"index ").filter(|_| self.header) {
            self.index.clear();
            let token = index.split(patch_space).next().unwrap_or_default();
            self.index
                .extend(token.iter().copied().filter(|&b| b != b'.' && b != b','));
            return Ok(());
        } else if line.starts_with(b"GIT binary patch")
            || self.header && line.starts_with(b"Binary files ")
        {
            if self.index.is_empty() {
                return Err(Error::UnsupportedCapability(
                    "binary patch without an index header",
                ));
            }
            self.drain_normalized();
            self.file.update(&self.index);
            self.index.clear();
            if self.mode != Mode::Unstable {
                self.flush();
            }
            self.binary = true;
            self.header = false;
            return Ok(());
        } else if self.combined && !self.in_hunk() && line.starts_with(b"@@@") {
            let (old, new) = combined_hunk_counts(line)
                .ok_or(Error::UnsupportedCapability("invalid patch ID hunk header"))?;
            self.hunk = HunkState::Combined { old, new };
            self.header = false;
            return Ok(());
        } else if !self.combined && !self.in_hunk() && line.starts_with(b"@@ -") {
            let (old, new) = hunk_counts(line)
                .ok_or(Error::UnsupportedCapability("invalid patch ID hunk header"))?;
            self.hunk = HunkState::Unified(old, new);
            self.header = false;
            return Ok(());
        } else if let HunkState::Combined { old, new } = &mut self.hunk
            && (*new != 0 || old.iter().any(|&count| count != 0))
        {
            let parents = old.len();
            let prefix = line
                .get(..parents)
                .ok_or(Error::UnsupportedCapability("invalid patch ID hunk line"))?;
            if !prefix.iter().all(|&b| matches!(b, b' ' | b'-' | b'+')) {
                return Err(Error::UnsupportedCapability("invalid patch ID hunk line"));
            }
            let has_minus = prefix.contains(&b'-');
            let has_plus = prefix.contains(&b'+');
            if has_minus && has_plus {
                return Err(Error::UnsupportedCapability("invalid patch ID hunk line"));
            }
            if has_minus {
                for (slot, &col) in old.iter_mut().zip(prefix) {
                    if col == b'-' {
                        *slot = slot.checked_sub(1).ok_or(Error::UnsupportedCapability(
                            "invalid old patch ID hunk size",
                        ))?;
                    }
                }
            } else {
                *new = new.checked_sub(1).ok_or(Error::UnsupportedCapability(
                    "invalid new patch ID hunk size",
                ))?;
                for (slot, &col) in old.iter_mut().zip(prefix) {
                    if col == b' ' {
                        *slot = slot.checked_sub(1).ok_or(Error::UnsupportedCapability(
                            "invalid old patch ID hunk size",
                        ))?;
                    }
                }
            }
            self.charge_bytes(line.len())?;
            // Preserve the column positions in a combined diff.
            self.update(line, parents);
            return Ok(());
        } else if !self.header
            || !line.first().is_some_and(u8::is_ascii_alphabetic)
                && !line.starts_with(b"--- ")
                && !line.starts_with(b"+++ ")
        {
            self.stopped = true;
            return Ok(());
        }
        self.charge_bytes(line.len())?;
        self.update(line, 0);
        Ok(())
    }

    #[inline]
    fn drain_normalized(&mut self) {
        if self.norm_len > 0 {
            self.file.update(&self.norm_buf[..self.norm_len]);
            self.norm_len = 0;
        }
    }

    #[inline]
    fn update(&mut self, line: &[u8], prefix: usize) {
        if self.mode == Mode::Verbatim {
            self.file.update(line);
            return;
        }
        if prefix > 0 {
            if self.norm_len + prefix > NORM_BUF_SIZE {
                self.drain_normalized();
            }
            if prefix > NORM_BUF_SIZE {
                self.file.update(&line[..prefix]);
            } else {
                self.norm_buf[self.norm_len..self.norm_len + prefix]
                    .copy_from_slice(&line[..prefix]);
                self.norm_len += prefix;
            }
        }
        let body = &line[prefix..];
        let mut n = self.norm_len;
        let norm = &mut *self.norm_buf;
        let file = &mut self.file;
        for piece in body.chunks(NORM_BUF_SIZE) {
            if n + piece.len() > NORM_BUF_SIZE {
                file.update(&norm[..n]);
                n = 0;
            }
            n += strip_branchless(piece, &mut norm[n..n + piece.len()]);
        }
        self.norm_len = n;
    }

    fn flush(&mut self) {
        self.drain_normalized();
        let mut digest = [0u8; 32];
        let len = self.file.finish_and_reset(&mut digest);
        let mut carry = 0_u16;
        for (total, &byte) in self.total[..len].iter_mut().zip(&digest[..len]) {
            carry += u16::from(*total) + u16::from(byte);
            *total = carry as u8;
            carry >>= 8;
        }
    }

    fn finish(&mut self) -> Result<Option<ObjectId>, Error> {
        if !self.seen {
            return Ok(None);
        }
        if self.in_hunk() {
            return Err(Error::UnsupportedCapability("truncated patch ID hunk"));
        }
        self.flush();
        Ok(Some(match self.hash {
            HashKind::Sha1 => {
                let mut bytes = [0; 20];
                bytes.copy_from_slice(&self.total[..20]);
                ObjectId::Sha1(bytes)
            }
            HashKind::Sha256 => ObjectId::Sha256(self.total),
        }))
    }
}

#[inline]
fn parse_ascii_usize(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0usize;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(usize::from(b - b'0'))?;
    }
    Some(value)
}

#[inline]
fn parse_range_count(field: &[u8], sign: u8) -> Option<usize> {
    let interval = field.strip_prefix(&[sign])?;
    if let Some(comma) = interval.find_byte(b',') {
        parse_ascii_usize(&interval[..comma])?;
        parse_ascii_usize(&interval[comma + 1..])
    } else {
        parse_ascii_usize(interval)?;
        Some(1)
    }
}

#[inline]
fn hunk_counts(line: &[u8]) -> Option<(usize, usize)> {
    let rest = line.strip_prefix(b"@@ ")?;
    let sp1 = rest.find_byte(b' ')?;
    let old_field = &rest[..sp1];
    let after1 = &rest[sp1 + 1..];
    let sp2 = after1.find_byte(b' ').unwrap_or(after1.len());
    let new_field = &after1[..sp2];
    Some((
        parse_range_count(old_field, b'-')?,
        parse_range_count(new_field, b'+')?,
    ))
}

fn combined_hunk_counts(line: &[u8]) -> Option<(Vec<usize>, usize)> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut fields = line.split(|&b| b == b' ');
    let open = fields.next()?;
    let at_count = open.len();
    if !(3..=MAX_COMBINED_PARENTS + 1).contains(&at_count) || !open.iter().all(|&b| b == b'@') {
        return None;
    }
    let parents = at_count - 1;
    let mut old = Vec::with_capacity(parents);
    for _ in 0..parents {
        old.push(parse_range_count(fields.next()?, b'-')?);
    }
    let new = parse_range_count(fields.next()?, b'+')?;
    let close = fields.next()?;
    if close.len() != at_count || !close.iter().all(|&b| b == b'@') {
        return None;
    }
    Some((old, new))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn fips_180_4_sha1_vectors() {
        let mut h = Sha1::new();
        assert_eq!(
            hex(&h.finish_and_reset()),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        h.update(b"abc");
        assert_eq!(
            hex(&h.finish_and_reset()),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        h.update(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            hex(&h.finish_and_reset()),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        let chunk = [b'a'; 1000];
        for _ in 0..1000 {
            h.update(&chunk);
        }
        assert_eq!(
            hex(&h.finish_and_reset()),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
    }

    #[test]
    fn patch_space_preserves_form_feed_and_vertical_tab() {
        for byte in 0u8..=255 {
            let expected = matches!(byte, b' ' | b'\t' | b'\r' | b'\n');
            assert_eq!(is_patch_space(byte), expected, "byte=0x{byte:02x}");
        }
    }
}
