//! RFC 7541 HPACK header compression (encoder + full decoder with static table,
//! dynamic table, and canonical RFC 7541 Appendix B Huffman decoding).

use std::collections::VecDeque;

use ureq::http::header::{HeaderMap, HeaderName, HeaderValue};

/// Maximum dynamic table size we advertise to the server (RFC 7541 default).
pub(super) const DEFAULT_HEADER_TABLE_SIZE: usize = 4096;
/// Hard cap on decoded response header bytes (name + value + 32-byte RFC overhead)
/// to defeat HPACK decompression bombs.
pub(super) const MAX_DECODED_HEADER_BYTES: usize = 64 * 1024;
/// Hard cap on decoded response header count.
pub(super) const MAX_DECODED_HEADERS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HpackError {
    UnexpectedEof,
    IntegerOverflow,
    InvalidIndex,
    InvalidTableSizeUpdate,
    InvalidHuffman,
    HeaderListTooLarge,
    InvalidHeaderName,
    InvalidHeaderValue,
    InvalidPseudoHeader,
}

/// RFC 7541 Appendix A static table (1-indexed; index 0 is unused/invalid).
const STATIC_TABLE: &[(&str, &str)] = &[
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// RFC 7541 Appendix B canonical Huffman codes: `(code, bit_len)` for bytes 0..=255.
/// EOS (symbol 256) is `(0x3fff_ffff, 30)` and is rejected if decoded.
const HUFFMAN_TABLE: [(u32, u8); 256] = [
    (0x1ff8, 13),
    (0x7fffd8, 23),
    (0xfffffe2, 28),
    (0xfffffe3, 28),
    (0xfffffe4, 28),
    (0xfffffe5, 28),
    (0xfffffe6, 28),
    (0xfffffe7, 28),
    (0xfffffe8, 28),
    (0xffffea, 24),
    (0x3ffffffc, 30),
    (0xfffffe9, 28),
    (0xfffffea, 28),
    (0x3ffffffd, 30),
    (0xfffffeb, 28),
    (0xfffffec, 28),
    (0xfffffed, 28),
    (0xfffffee, 28),
    (0xfffffef, 28),
    (0xffffff0, 28),
    (0xffffff1, 28),
    (0xffffff2, 28),
    (0x3ffffffe, 30),
    (0xffffff3, 28),
    (0xffffff4, 28),
    (0xffffff5, 28),
    (0xffffff6, 28),
    (0xffffff7, 28),
    (0xffffff8, 28),
    (0xffffff9, 28),
    (0xffffffa, 28),
    (0xffffffb, 28),
    (0x14, 6),
    (0x3f8, 10),
    (0x3f9, 10),
    (0xffa, 12),
    (0x1ff9, 13),
    (0x15, 6),
    (0xf8, 8),
    (0x7fa, 11),
    (0x3fa, 10),
    (0x3fb, 10),
    (0xf9, 8),
    (0x7fb, 11),
    (0xfa, 8),
    (0x16, 6),
    (0x17, 6),
    (0x18, 6),
    (0x0, 5),
    (0x1, 5),
    (0x2, 5),
    (0x19, 6),
    (0x1a, 6),
    (0x1b, 6),
    (0x1c, 6),
    (0x1d, 6),
    (0x1e, 6),
    (0x1f, 6),
    (0x5c, 7),
    (0xfb, 8),
    (0x7ffc, 15),
    (0x20, 6),
    (0xffb, 12),
    (0x3fc, 10),
    (0x1ffa, 13),
    (0x21, 6),
    (0x5d, 7),
    (0x5e, 7),
    (0x5f, 7),
    (0x60, 7),
    (0x61, 7),
    (0x62, 7),
    (0x63, 7),
    (0x64, 7),
    (0x65, 7),
    (0x66, 7),
    (0x67, 7),
    (0x68, 7),
    (0x69, 7),
    (0x6a, 7),
    (0x6b, 7),
    (0x6c, 7),
    (0x6d, 7),
    (0x6e, 7),
    (0x6f, 7),
    (0x70, 7),
    (0x71, 7),
    (0x72, 7),
    (0xfc, 8),
    (0x73, 7),
    (0xfd, 8),
    (0x1ffb, 13),
    (0x7fff0, 19),
    (0x1ffc, 13),
    (0x3ffc, 14),
    (0x22, 6),
    (0x7ffd, 15),
    (0x3, 5),
    (0x23, 6),
    (0x4, 5),
    (0x24, 6),
    (0x5, 5),
    (0x25, 6),
    (0x26, 6),
    (0x27, 6),
    (0x6, 5),
    (0x74, 7),
    (0x75, 7),
    (0x28, 6),
    (0x29, 6),
    (0x2a, 6),
    (0x7, 5),
    (0x2b, 6),
    (0x76, 7),
    (0x2c, 6),
    (0x8, 5),
    (0x9, 5),
    (0x2d, 6),
    (0x77, 7),
    (0x78, 7),
    (0x79, 7),
    (0x7a, 7),
    (0x7b, 7),
    (0x7ffe, 15),
    (0x7fc, 11),
    (0x3ffd, 14),
    (0x1ffd, 13),
    (0xffffffc, 28),
    (0xfffe6, 20),
    (0x3fffd2, 22),
    (0xfffe7, 20),
    (0xfffe8, 20),
    (0x3fffd3, 22),
    (0x3fffd4, 22),
    (0x3fffd5, 22),
    (0x7fffd9, 23),
    (0x3fffd6, 22),
    (0x7fffda, 23),
    (0x7fffdb, 23),
    (0x7fffdc, 23),
    (0x7fffdd, 23),
    (0x7fffde, 23),
    (0xffffeb, 24),
    (0x7fffdf, 23),
    (0xffffec, 24),
    (0xffffed, 24),
    (0x3fffd7, 22),
    (0x7fffe0, 23),
    (0xffffee, 24),
    (0x7fffe1, 23),
    (0x7fffe2, 23),
    (0x7fffe3, 23),
    (0x7fffe4, 23),
    (0x1fffdc, 21),
    (0x3fffd8, 22),
    (0x7fffe5, 23),
    (0x3fffd9, 22),
    (0x7fffe6, 23),
    (0x7fffe7, 23),
    (0xffffef, 24),
    (0x3fffda, 22),
    (0x1fffdd, 21),
    (0xfffe9, 20),
    (0x3fffdb, 22),
    (0x3fffdc, 22),
    (0x7fffe8, 23),
    (0x7fffe9, 23),
    (0x1fffde, 21),
    (0x7fffea, 23),
    (0x3fffdd, 22),
    (0x3fffde, 22),
    (0xfffff0, 24),
    (0x1fffdf, 21),
    (0x3fffdf, 22),
    (0x7fffeb, 23),
    (0x7fffec, 23),
    (0x1fffe0, 21),
    (0x1fffe1, 21),
    (0x3fffe0, 22),
    (0x1fffe2, 21),
    (0x7fffed, 23),
    (0x3fffe1, 22),
    (0x7fffee, 23),
    (0x7fffef, 23),
    (0xfffea, 20),
    (0x3fffe2, 22),
    (0x3fffe3, 22),
    (0x3fffe4, 22),
    (0x7ffff0, 23),
    (0x3fffe5, 22),
    (0x3fffe6, 22),
    (0x7ffff1, 23),
    (0x3ffffe0, 26),
    (0x3ffffe1, 26),
    (0xfffeb, 20),
    (0x7fff1, 19),
    (0x3fffe7, 22),
    (0x7ffff2, 23),
    (0x3fffe8, 22),
    (0x1ffffec, 25),
    (0x3ffffe2, 26),
    (0x3ffffe3, 26),
    (0x3ffffe4, 26),
    (0x7ffffde, 27),
    (0x7ffffdf, 27),
    (0x3ffffe5, 26),
    (0xfffff1, 24),
    (0x1ffffed, 25),
    (0x7fff2, 19),
    (0x1fffe3, 21),
    (0x3ffffe6, 26),
    (0x7ffffe0, 27),
    (0x7ffffe1, 27),
    (0x3ffffe7, 26),
    (0x7ffffe2, 27),
    (0xfffff2, 24),
    (0x1fffe4, 21),
    (0x1fffe5, 21),
    (0x3ffffe8, 26),
    (0x3ffffe9, 26),
    (0xffffffd, 28),
    (0x7ffffe3, 27),
    (0x7ffffe4, 27),
    (0x7ffffe5, 27),
    (0xfffec, 20),
    (0xfffff3, 24),
    (0xfffed, 20),
    (0x1fffe6, 21),
    (0x3fffe9, 22),
    (0x1fffe7, 21),
    (0x1fffe8, 21),
    (0x7ffff3, 23),
    (0x3fffea, 22),
    (0x3fffeb, 22),
    (0x1ffffee, 25),
    (0x1ffffef, 25),
    (0xfffff4, 24),
    (0xfffff5, 24),
    (0x3ffffea, 26),
    (0x7ffff4, 23),
    (0x3ffffeb, 26),
    (0x7ffffe6, 27),
    (0x3ffffec, 26),
    (0x3ffffed, 26),
    (0x7ffffe7, 27),
    (0x7ffffe8, 27),
    (0x7ffffe9, 27),
    (0x7ffffea, 27),
    (0x7ffffeb, 27),
    (0xffffffe, 28),
    (0x7ffffec, 27),
    (0x7ffffed, 27),
    (0x7ffffee, 27),
    (0x7ffffef, 27),
    (0x7fffff0, 27),
    (0x3ffffee, 26),
];

/// Binary trie node for canonical RFC 7541 Huffman decoding.
#[derive(Clone, Copy)]
struct TrieNode {
    child: [u16; 2],
    /// `0..=255` for a valid byte symbol, `u16::MAX` for an internal node.
    symbol: u16,
}

impl TrieNode {
    const EMPTY: Self = Self {
        child: [0, 0],
        symbol: u16::MAX,
    };
}

fn huffman_trie() -> &'static [TrieNode] {
    static TRIE: std::sync::OnceLock<Vec<TrieNode>> = std::sync::OnceLock::new();
    TRIE.get_or_init(|| {
        let mut nodes = vec![TrieNode::EMPTY];
        for (byte, &(code, bit_len)) in HUFFMAN_TABLE.iter().enumerate() {
            let mut cur = 0usize;
            for shift in (0..bit_len).rev() {
                let bit = ((code >> shift) & 1) as usize;
                let next = nodes[cur].child[bit] as usize;
                if next == 0 {
                    let idx = nodes.len();
                    nodes.push(TrieNode::EMPTY);
                    nodes[cur].child[bit] = idx as u16;
                    cur = idx;
                } else {
                    cur = next;
                }
            }
            nodes[cur].symbol = byte as u16;
        }
        nodes
    })
}

pub(super) fn huffman_decode(src: &[u8], limit: usize) -> Result<Vec<u8>, HpackError> {
    let trie = huffman_trie();
    let mut out = Vec::with_capacity(src.len().min(limit));
    let mut node = 0usize;
    // Track how many trailing bits are pending in the current incomplete symbol,
    // and whether every pending bit since the last completed symbol was `1`
    // (RFC 7541 §5.2: padding must be <= 7 bits of the MSB of EOS, i.e. all 1s).
    let mut pending_bits = 0u8;
    let mut pending_all_ones = true;

    for &byte in src {
        for shift in (0..8).rev() {
            let bit = ((byte >> shift) & 1) as usize;
            let next = trie[node].child[bit] as usize;
            if next == 0 {
                // Only valid path without a trie child is an all-1s prefix of EOS
                // (length >= 1..=7 at the very end of the string); reaching a dead
                // branch with any non-1 bit or >7 bits means EOS or invalid code.
                if !pending_all_ones || bit == 0 || pending_bits >= 7 {
                    return Err(HpackError::InvalidHuffman);
                }
                pending_bits += 1;
                // Stay in an EOS-only tail: any further bits must remain 1 and <= 7 total.
                // Check if any remaining bit in the input exists by continuing: if a 0 bit
                // or an 8th bit arrives, we return InvalidHuffman above.
                continue;
            }
            if pending_bits > 0 && node == 0 {
                // Impossible unless we already fell off the trie into EOS tail.
                return Err(HpackError::InvalidHuffman);
            }
            pending_bits = pending_bits.saturating_add(1);
            pending_all_ones &= bit == 1;
            node = next;
            let sym = trie[node].symbol;
            if sym != u16::MAX {
                if out.len() >= limit {
                    return Err(HpackError::HeaderListTooLarge);
                }
                out.push(sym as u8);
                node = 0;
                pending_bits = 0;
                pending_all_ones = true;
            }
        }
    }

    if pending_bits > 7 || !pending_all_ones {
        return Err(HpackError::InvalidHuffman);
    }
    Ok(out)
}

fn decode_int(src: &[u8], pos: &mut usize, prefix_bits: u8) -> Result<usize, HpackError> {
    let first = *src.get(*pos).ok_or(HpackError::UnexpectedEof)?;
    *pos += 1;
    let mask = ((1u16 << prefix_bits) - 1) as u8;
    let mut value = u64::from(first & mask);
    if value < u64::from(mask) {
        return usize::try_from(value).map_err(|_| HpackError::IntegerOverflow);
    }
    let mut shift = 0u32;
    loop {
        let byte = *src.get(*pos).ok_or(HpackError::UnexpectedEof)?;
        *pos += 1;
        if shift >= 63 {
            return Err(HpackError::IntegerOverflow);
        }
        let add = u64::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or(HpackError::IntegerOverflow)?;
        value = value.checked_add(add).ok_or(HpackError::IntegerOverflow)?;
        if byte & 0x80 == 0 {
            return usize::try_from(value).map_err(|_| HpackError::IntegerOverflow);
        }
        shift += 7;
    }
}

fn encode_int(out: &mut Vec<u8>, prefix_byte: u8, prefix_bits: u8, mut value: usize) {
    let max_prefix = (1usize << prefix_bits) - 1;
    if value < max_prefix {
        out.push(prefix_byte | (value as u8));
        return;
    }
    out.push(prefix_byte | (max_prefix as u8));
    value -= max_prefix;
    while value >= 128 {
        out.push(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn decode_string(src: &[u8], pos: &mut usize, limit: usize) -> Result<Vec<u8>, HpackError> {
    let first = *src.get(*pos).ok_or(HpackError::UnexpectedEof)?;
    let huffman = (first & 0x80) != 0;
    let len = decode_int(src, pos, 7)?;
    let end = pos.checked_add(len).ok_or(HpackError::UnexpectedEof)?;
    let bytes = src.get(*pos..end).ok_or(HpackError::UnexpectedEof)?;
    *pos = end;
    if huffman {
        huffman_decode(bytes, limit)
    } else {
        if bytes.len() > limit {
            return Err(HpackError::HeaderListTooLarge);
        }
        Ok(bytes.to_vec())
    }
}

/// Encode an RFC 7541 §6.3 Dynamic Table Size Update instruction (`001xxxxx`).
pub(super) fn encode_table_size_update(out: &mut Vec<u8>, new_size: usize) {
    encode_int(out, 0x20, 5, new_size);
}

fn encode_string(out: &mut Vec<u8>, bytes: &[u8]) {
    encode_int(out, 0x00, 7, bytes.len());
    out.extend_from_slice(bytes);
}

fn static_lookup(name: &[u8], value: &[u8]) -> (Option<usize>, Option<usize>) {
    let mut name_match = None;
    for (i, &(k, v)) in STATIC_TABLE.iter().enumerate() {
        if k.as_bytes() == name {
            let idx = i + 1;
            if v.as_bytes() == value {
                return (Some(idx), Some(idx));
            }
            if name_match.is_none() {
                name_match = Some(idx);
            }
        }
    }
    (None, name_match)
}

/// Encode an HTTP/2 request header block without using an outbound dynamic table.
/// Sensitive headers (`authorization` and `is_sensitive()`) use RFC 7541 §6.2.3
/// Never-Indexed encoding.
pub(super) fn encode_request_headers(
    method: &str,
    scheme: &str,
    authority: &str,
    path: &str,
    headers: &HeaderMap,
    content_length: Option<usize>,
    user_agent: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);

    let encode_pair = |out: &mut Vec<u8>, name: &[u8], value: &[u8], sensitive: bool| {
        if !sensitive {
            let (exact, name_idx) = static_lookup(name, value);
            if let Some(idx) = exact {
                encode_int(out, 0x80, 7, idx);
                return;
            }
            if let Some(idx) = name_idx {
                encode_int(out, 0x00, 4, idx);
                encode_string(out, value);
                return;
            }
            out.push(0x00);
            encode_string(out, name);
            encode_string(out, value);
        } else {
            let (_, name_idx) = static_lookup(name, value);
            if let Some(idx) = name_idx {
                encode_int(out, 0x10, 4, idx);
            } else {
                out.push(0x10);
                encode_string(out, name);
            }
            encode_string(out, value);
        }
    };

    encode_pair(&mut out, b":method", method.as_bytes(), false);
    encode_pair(&mut out, b":scheme", scheme.as_bytes(), false);
    encode_pair(&mut out, b":authority", authority.as_bytes(), false);
    encode_pair(&mut out, b":path", path.as_bytes(), false);

    if !headers.contains_key("user-agent") {
        encode_pair(&mut out, b"user-agent", user_agent.as_bytes(), false);
    }
    if let Some(len) = content_length {
        let len_str = len.to_string();
        encode_pair(&mut out, b"content-length", len_str.as_bytes(), false);
    }

    for (name, value) in headers {
        let name_str = name.as_str();
        // RFC 9113 §8.2.2 forbids HTTP/1.1 connection-specific headers in HTTP/2.
        if matches!(
            name_str,
            "host"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "transfer-encoding"
                | "upgrade"
        ) {
            continue;
        }
        let sensitive = value.is_sensitive()
            || matches!(name_str, "authorization" | "proxy-authorization" | "cookie");
        encode_pair(&mut out, name_str.as_bytes(), value.as_bytes(), sensitive);
    }

    out
}

pub(super) type HeaderPair = (Vec<u8>, Vec<u8>);

pub(super) struct Decoder {
    table: VecDeque<HeaderPair>,
    current_size: usize,
    max_size: usize,
    hard_max_size: usize,
    #[cfg(test)]
    pub(super) stats: DecoderStats,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DecoderStats {
    pub(super) table_inserts: usize,
    pub(super) table_evictions: usize,
    pub(super) lookups: usize,
    pub(super) peak_table_bytes: usize,
}

impl Decoder {
    pub(super) fn new(hard_max_size: usize) -> Self {
        Self {
            table: VecDeque::new(),
            current_size: 0,
            max_size: hard_max_size,
            hard_max_size,
            #[cfg(test)]
            stats: DecoderStats::default(),
        }
    }

    fn entry_size(name: &[u8], value: &[u8]) -> usize {
        name.len().saturating_add(value.len()).saturating_add(32)
    }

    fn evict_to(&mut self, limit: usize) {
        while self.current_size > limit {
            let Some((k, v)) = self.table.pop_back() else {
                self.current_size = 0;
                break;
            };
            self.current_size = self.current_size.saturating_sub(Self::entry_size(&k, &v));
            #[cfg(test)]
            {
                self.stats.table_evictions += 1;
            }
        }
    }

    fn insert(&mut self, name: Vec<u8>, value: Vec<u8>) {
        let size = Self::entry_size(&name, &value);
        if size > self.max_size {
            #[cfg(test)]
            {
                self.stats.table_evictions += self.table.len();
            }
            self.table.clear();
            self.current_size = 0;
            return;
        }
        self.evict_to(self.max_size - size);
        self.current_size += size;
        self.table.push_front((name, value));
        #[cfg(test)]
        {
            self.stats.table_inserts += 1;
            self.stats.peak_table_bytes = self.stats.peak_table_bytes.max(self.current_size);
        }
    }

    fn get(&mut self, index: usize) -> Result<(&[u8], &[u8]), HpackError> {
        #[cfg(test)]
        {
            self.stats.lookups += 1;
        }
        if index == 0 {
            return Err(HpackError::InvalidIndex);
        }
        if index <= STATIC_TABLE.len() {
            let (k, v) = STATIC_TABLE[index - 1];
            return Ok((k.as_bytes(), v.as_bytes()));
        }
        let dyn_idx = index - STATIC_TABLE.len() - 1;
        let (k, v) = self.table.get(dyn_idx).ok_or(HpackError::InvalidIndex)?;
        Ok((k.as_slice(), v.as_slice()))
    }

    /// Decode a complete header block (assembled across `HEADERS` + `CONTINUATION`s).
    pub(super) fn decode_block(&mut self, src: &[u8]) -> Result<Vec<HeaderPair>, HpackError> {
        let mut pos = 0usize;
        let mut headers = Vec::new();
        let mut total_bytes = 0usize;
        let mut allow_size_update = true;

        while pos < src.len() {
            let first = src[pos];
            if (first & 0x80) != 0 {
                // Indexed Header Field (RFC 7541 §6.1)
                allow_size_update = false;
                let idx = decode_int(src, &mut pos, 7)?;
                let (k, v) = self.get(idx)?;
                let pair_bytes = Self::entry_size(k, v);
                total_bytes = total_bytes.saturating_add(pair_bytes);
                if total_bytes > MAX_DECODED_HEADER_BYTES || headers.len() >= MAX_DECODED_HEADERS {
                    return Err(HpackError::HeaderListTooLarge);
                }
                headers.push((k.to_vec(), v.to_vec()));
            } else if (first & 0xc0) == 0x40 {
                // Literal Header Field with Incremental Indexing (RFC 7541 §6.2.1)
                allow_size_update = false;
                let idx = decode_int(src, &mut pos, 6)?;
                let rem = MAX_DECODED_HEADER_BYTES.saturating_sub(total_bytes);
                let name = if idx == 0 {
                    decode_string(src, &mut pos, rem)?
                } else {
                    self.get(idx)?.0.to_vec()
                };
                let value = decode_string(src, &mut pos, rem)?;
                let pair_bytes = Self::entry_size(&name, &value);
                total_bytes = total_bytes.saturating_add(pair_bytes);
                if total_bytes > MAX_DECODED_HEADER_BYTES || headers.len() >= MAX_DECODED_HEADERS {
                    return Err(HpackError::HeaderListTooLarge);
                }
                self.insert(name.clone(), value.clone());
                headers.push((name, value));
            } else if (first & 0xe0) == 0x20 {
                // Dynamic Table Size Update (RFC 7541 §6.3)
                if !allow_size_update {
                    return Err(HpackError::InvalidTableSizeUpdate);
                }
                let new_size = decode_int(src, &mut pos, 5)?;
                if new_size > self.hard_max_size {
                    return Err(HpackError::InvalidTableSizeUpdate);
                }
                self.max_size = new_size;
                self.evict_to(new_size);
            } else {
                // Literal Header Field without Indexing (0000) or Never Indexed (0001)
                allow_size_update = false;
                let idx = decode_int(src, &mut pos, 4)?;
                let rem = MAX_DECODED_HEADER_BYTES.saturating_sub(total_bytes);
                let name = if idx == 0 {
                    decode_string(src, &mut pos, rem)?
                } else {
                    self.get(idx)?.0.to_vec()
                };
                let value = decode_string(src, &mut pos, rem)?;
                let pair_bytes = Self::entry_size(&name, &value);
                total_bytes = total_bytes.saturating_add(pair_bytes);
                if total_bytes > MAX_DECODED_HEADER_BYTES || headers.len() >= MAX_DECODED_HEADERS {
                    return Err(HpackError::HeaderListTooLarge);
                }
                headers.push((name, value));
            }
        }
        Ok(headers)
    }
}

/// Validate decoded response headers per RFC 9113 §8.1–§8.3.
pub(super) fn validate_response_headers(
    raw: Vec<HeaderPair>,
    trailers: bool,
) -> Result<(Option<u16>, HeaderMap), HpackError> {
    let mut status: Option<u16> = None;
    let mut seen_regular = false;
    let mut map = HeaderMap::new();

    for (name_bytes, val_bytes) in raw {
        if name_bytes.is_empty() {
            return Err(HpackError::InvalidHeaderName);
        }
        if name_bytes[0] == b':' {
            if trailers || seen_regular || name_bytes != b":status" || status.is_some() {
                return Err(HpackError::InvalidPseudoHeader);
            }
            if val_bytes.len() != 3 || !val_bytes.iter().all(u8::is_ascii_digit) {
                return Err(HpackError::InvalidPseudoHeader);
            }
            let code = std::str::from_utf8(&val_bytes)
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or(HpackError::InvalidPseudoHeader)?;
            if !(100..=599).contains(&code) || code == 101 {
                return Err(HpackError::InvalidPseudoHeader);
            }
            status = Some(code);
            continue;
        }
        seen_regular = true;
        // RFC 9113 §8.2.1: uppercase characters in field names are malformed.
        if name_bytes.iter().any(u8::is_ascii_uppercase) {
            return Err(HpackError::InvalidHeaderName);
        }
        let name =
            HeaderName::from_bytes(&name_bytes).map_err(|_| HpackError::InvalidHeaderName)?;
        // RFC 9113 §8.2.2: connection-specific headers are malformed in HTTP/2.
        if matches!(
            name.as_str(),
            "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade"
        ) {
            return Err(HpackError::InvalidHeaderName);
        }
        // RFC 9113 §8.2.1: NUL, CR, LF, and leading/trailing SP/HTAB are malformed.
        if val_bytes.iter().any(|&b| matches!(b, 0 | b'\r' | b'\n'))
            || val_bytes
                .first()
                .is_some_and(|&b| matches!(b, b' ' | b'\t'))
            || val_bytes.last().is_some_and(|&b| matches!(b, b' ' | b'\t'))
        {
            return Err(HpackError::InvalidHeaderValue);
        }
        let value =
            HeaderValue::from_bytes(&val_bytes).map_err(|_| HpackError::InvalidHeaderValue)?;
        map.append(name, value);
    }

    if !trailers && status.is_none() {
        return Err(HpackError::InvalidPseudoHeader);
    }
    Ok((status, map))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..clean.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap_or(0))
            .collect()
    }

    #[test]
    fn huffman_table_satisfies_kraft_and_rfc7541_vectors() {
        // Verify exact Kraft equality including the 30-bit EOS symbol:
        // sum_{i=0..255} 2^(30 - len_i) + 1 == 2^30.
        let mut kraft: u64 = 1; // EOS (30 bits)
        for &(code, len) in &HUFFMAN_TABLE {
            assert!((5..=30).contains(&len));
            assert!(u64::from(code) < (1u64 << len));
            kraft += 1u64 << (30 - len);
        }
        assert_eq!(kraft, 1u64 << 30);

        // RFC 7541 Appendix C.4 / C.6 Huffman vectors.
        assert_eq!(
            huffman_decode(&hex("f1e3 c2e5 f23a 6ba0 ab90 f4ff"), 1024),
            Ok(b"www.example.com".to_vec())
        );
        assert_eq!(
            huffman_decode(&hex("a8eb 1064 9cbf"), 1024),
            Ok(b"no-cache".to_vec())
        );
        assert_eq!(
            huffman_decode(&hex("25a8 49e9 5ba9 7d7f"), 1024),
            Ok(b"custom-key".to_vec())
        );
        assert_eq!(
            huffman_decode(&hex("25a8 49e9 5bb8 e8b4 bf"), 1024),
            Ok(b"custom-value".to_vec())
        );
        assert_eq!(huffman_decode(&hex("6402"), 1024), Ok(b"302".to_vec()));
        assert_eq!(
            huffman_decode(&hex("aec3 771a 4b"), 1024),
            Ok(b"private".to_vec())
        );
        assert_eq!(
            huffman_decode(
                &hex("d07a be94 1054 d444 a820 0595 040b 8166 e082 a62d 1bff"),
                1024
            ),
            Ok(b"Mon, 21 Oct 2013 20:13:21 GMT".to_vec())
        );
        assert_eq!(
            huffman_decode(&hex("9d29 ad17 1863 c78f 0b97 c8e9 ae82 ae43 d3"), 1024),
            Ok(b"https://www.example.com".to_vec())
        );

        // Strict padding & EOS rejection (RFC 7541 §5.2).
        assert_eq!(
            huffman_decode(&hex("ff"), 1024),
            Err(HpackError::InvalidHuffman)
        );
        assert_eq!(
            huffman_decode(&hex("ffff ffff"), 1024),
            Err(HpackError::InvalidHuffman)
        );
        // Zero bit in padding: "0" is 00000 (5 bits); valid pad is 111 -> 0x07; 0x06 has 0 bit in pad.
        assert_eq!(huffman_decode(&[0x07], 1024), Ok(b"0".to_vec()));
        assert_eq!(
            huffman_decode(&[0x06], 1024),
            Err(HpackError::InvalidHuffman)
        );
    }

    #[test]
    fn rfc7541_appendix_c6_dynamic_table_huffman_responses() {
        let mut dec = Decoder::new(256);
        let r1 = dec.decode_block(&hex(
            "4882 6402 5885 aec3 771a 4b61 96d0 7abe 9410 54d4 44a8 2005 9504 0b81 66e0 82a6 2d1b ff6e 919d 29ad 1718 63c7 8f0b 97c8 e9ae 82ae 43d3",
        ));
        assert_eq!(
            r1,
            Ok(vec![
                (b":status".to_vec(), b"302".to_vec()),
                (b"cache-control".to_vec(), b"private".to_vec()),
                (b"date".to_vec(), b"Mon, 21 Oct 2013 20:13:21 GMT".to_vec()),
                (b"location".to_vec(), b"https://www.example.com".to_vec()),
            ])
        );
        let r2 = dec.decode_block(&hex("4883 640e ffc1 c0bf"));
        assert_eq!(
            r2,
            Ok(vec![
                (b":status".to_vec(), b"307".to_vec()),
                (b"cache-control".to_vec(), b"private".to_vec()),
                (b"date".to_vec(), b"Mon, 21 Oct 2013 20:13:21 GMT".to_vec()),
                (b"location".to_vec(), b"https://www.example.com".to_vec()),
            ])
        );
        let r3 = dec.decode_block(&hex(
            "88c1 6196 d07a be94 1054 d444 a820 0595 040b 8166 e084 a62d 1bff c05a 839b d9ab 77ad 94e7 821d d7f2 e6c7 b335 dfdf cd5b 3960 d5af 2708 7f36 72c1 ab27 0fb5 291f 9587 3160 65c0 03ed 4ee5 b106 3d50 07",
        ));
        assert_eq!(
            r3,
            Ok(vec![
                (b":status".to_vec(), b"200".to_vec()),
                (b"cache-control".to_vec(), b"private".to_vec()),
                (b"date".to_vec(), b"Mon, 21 Oct 2013 20:13:22 GMT".to_vec()),
                (b"location".to_vec(), b"https://www.example.com".to_vec()),
                (b"content-encoding".to_vec(), b"gzip".to_vec()),
                (
                    b"set-cookie".to_vec(),
                    b"foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1".to_vec(),
                ),
            ])
        );
    }

    #[test]
    fn encoder_marks_sensitive_headers_never_indexed() {
        let mut headers = HeaderMap::new();
        let mut auth = HeaderValue::from_static("Bearer secret-token");
        auth.set_sensitive(true);
        headers.insert("authorization", auth);
        headers.insert("cookie", HeaderValue::from_static("session=abc"));
        let mut extra = HeaderValue::from_static("val");
        extra.set_sensitive(true);
        headers.insert("x-custom", extra);
        headers.insert("git-protocol", HeaderValue::from_static("version=2"));

        let encoded = encode_request_headers(
            "POST",
            "https",
            "github.com",
            "/org/repo/git-upload-pack",
            &headers,
            Some(42),
            "rgit/0.1.0",
        );

        // Parse every HPACK field at its exact wire boundary and record its prefix class.
        let mut pos = 0usize;
        let mut representations: Vec<(Vec<u8>, u8)> = Vec::new();
        while pos < encoded.len() {
            let first = encoded[pos];
            if (first & 0x80) != 0 {
                let idx = decode_int(&encoded, &mut pos, 7).unwrap_or(0);
                let name = STATIC_TABLE[idx - 1].0.as_bytes().to_vec();
                representations.push((name, 0x80));
            } else {
                let class = first & 0xf0;
                let idx = decode_int(&encoded, &mut pos, 4).unwrap_or(0);
                let name = if idx == 0 {
                    decode_string(&encoded, &mut pos, 4096).unwrap_or_default()
                } else {
                    STATIC_TABLE[idx - 1].0.as_bytes().to_vec()
                };
                let _val = decode_string(&encoded, &mut pos, 4096).unwrap_or_default();
                representations.push((name, class));
            }
        }
        for protected in [b"authorization".as_slice(), b"cookie", b"x-custom"] {
            let found = representations
                .iter()
                .find(|(name, _)| name.as_slice() == protected);
            assert_eq!(
                found.map(|(_, class)| *class),
                Some(0x10),
                "expected never-indexed (0x10) for {:?}",
                String::from_utf8_lossy(protected)
            );
        }
        let non_sensitive = representations
            .iter()
            .find(|(name, _)| name.as_slice() == b"git-protocol");
        assert_eq!(non_sensitive.map(|(_, class)| *class), Some(0x00));

        let mut dec = Decoder::new(DEFAULT_HEADER_TABLE_SIZE);
        let decoded = dec.decode_block(&encoded);
        assert!(decoded.is_ok());
        assert!(dec.table.is_empty());
    }

    #[test]
    fn response_headers_reject_surrounding_whitespace() {
        for bad_val in [
            b" 200".as_slice(),
            b"ok ",
            b" ok",
            b"\tok",
            b"ok\t",
            b" ",
            b"\t",
        ] {
            let raw = vec![
                (b":status".to_vec(), b"200".to_vec()),
                (b"x-test".to_vec(), bad_val.to_vec()),
            ];
            assert_eq!(
                validate_response_headers(raw, false),
                Err(HpackError::InvalidHeaderValue),
                "val={bad_val:?}"
            );
        }
    }
}
