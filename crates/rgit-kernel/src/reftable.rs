//! Git's reftable byte format and pure stack operations.
//!
//! Block offsets are relative to the block, including the file header when
//! the block begins at file offset zero. Log block bytes are inflated by the
//! caller. See <https://git-scm.com/docs/reftable>.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt;

pub const MAX_BLOCK_SIZE: usize = 0xff_ffff;
const RESTART_INTERVAL: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Truncated,
    Magic,
    Version,
    Hash,
    Checksum,
    Overflow,
    UpdateRange,
    BlockLength,
    BlockType,
    Restart,
    Key,
    Order,
    Value,
    Position,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "truncated reftable data",
            Self::Magic => "invalid reftable signature",
            Self::Version => "unsupported reftable version",
            Self::Hash => "unsupported or mismatched reftable hash",
            Self::Checksum => "reftable footer checksum mismatch",
            Self::Overflow => "reftable integer overflow",
            Self::UpdateRange => "invalid or overlapping reftable update range",
            Self::BlockLength => "invalid reftable block length",
            Self::BlockType => "invalid reftable block type",
            Self::Restart => "invalid reftable block restart",
            Self::Key => "invalid reftable key",
            Self::Order => "reftable keys out of order",
            Self::Value => "invalid reftable value",
            Self::Position => "invalid reftable block position",
        })
    }
}

impl core::error::Error for Error {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hash {
    Sha1,
    Sha256,
}

impl Hash {
    pub const fn width(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Version {
    V1,
    V2,
}

impl Version {
    pub const fn header_size(self) -> usize {
        match self {
            Self::V1 => 24,
            Self::V2 => 28,
        }
    }

    pub const fn footer_size(self) -> usize {
        self.header_size() + 44
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub version: Version,
    pub hash: Hash,
    pub block_size: usize,
    pub min: u64,
    pub max: u64,
}

impl Header {
    pub const fn unaligned(hash: Hash, min: u64, max: u64) -> Self {
        let version = match hash {
            Hash::Sha1 => Version::V1,
            Hash::Sha256 => Version::V2,
        };
        Self {
            version,
            hash,
            block_size: 0,
            min,
            max,
        }
    }

    fn validate(self) -> Result<(), Error> {
        if self.min > self.max {
            return Err(Error::UpdateRange);
        }
        if self.version == Version::V1 && self.hash != Hash::Sha1 {
            return Err(Error::Hash);
        }
        if self.block_size > MAX_BLOCK_SIZE
            || (self.block_size != 0 && self.block_size < self.version.header_size() + 4)
        {
            return Err(Error::BlockLength);
        }
        Ok(())
    }

    pub fn encode(self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let mut bytes = b"REFT".to_vec();
        bytes.push(match self.version {
            Version::V1 => 1,
            Version::V2 => 2,
        });
        put_u24(self.block_size, &mut bytes)?;
        bytes.extend_from_slice(&self.min.to_be_bytes());
        bytes.extend_from_slice(&self.max.to_be_bytes());
        if self.version == Version::V2 {
            bytes.extend_from_slice(match self.hash {
                Hash::Sha1 => b"sha1",
                Hash::Sha256 => b"s256",
            });
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut input = Input(bytes);
        if input.take(4)? != b"REFT" {
            return Err(Error::Magic);
        }
        let version = match input.byte()? {
            1 => Version::V1,
            2 => Version::V2,
            _ => return Err(Error::Version),
        };
        let block_size = read_u24(input.array()?);
        let min = u64::from_be_bytes(input.array()?);
        let max = u64::from_be_bytes(input.array()?);
        let hash = match version {
            Version::V1 => Hash::Sha1,
            Version::V2 => match input.take(4)? {
                b"sha1" => Hash::Sha1,
                b"s256" => Hash::Sha256,
                _ => return Err(Error::Hash),
            },
        };
        let header = Self {
            version,
            hash,
            block_size,
            min,
            max,
        };
        header.validate()?;
        Ok(header)
    }

    fn check_update(self, update: u64) -> Result<(), Error> {
        if (self.min..=self.max).contains(&update) {
            Ok(())
        } else {
            Err(Error::UpdateRange)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Sections {
    pub ref_index: u64,
    pub objects: u64,
    pub object_id_len: u8,
    pub object_index: u64,
    pub logs: u64,
    pub log_index: u64,
}

impl Sections {
    pub fn encode(self, header: Header) -> Result<Vec<u8>, Error> {
        self.check_objects(header.hash)?;
        let mut bytes = header.encode()?;
        for value in [
            self.ref_index,
            (self.objects << 5) | u64::from(self.object_id_len),
            self.object_index,
            self.logs,
            self.log_index,
        ] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_be_bytes());
        Ok(bytes)
    }

    /// Read and cross-check the repeated header and footer. Returns the
    /// exclusive end of the data section.
    pub fn decode(file: &[u8]) -> Result<(Header, Self, usize), Error> {
        let header = Header::decode(file)?;
        let size = header.version.header_size();
        let end = file
            .len()
            .checked_sub(header.version.footer_size())
            .ok_or(Error::Truncated)?;
        if end < size {
            return Err(Error::Truncated);
        }
        let (body, footer) = file.split_at(end);
        let (fields, crc) = footer.split_at(footer.len() - 4);
        if crc32(fields).to_be_bytes() != crc {
            return Err(Error::Checksum);
        }
        if fields[..size] != body[..size] {
            return Err(Error::Value);
        }
        let mut input = Input(&fields[size..]);
        let ref_index = u64::from_be_bytes(input.array()?);
        let objects = u64::from_be_bytes(input.array()?);
        let sections = Self {
            ref_index,
            objects: objects >> 5,
            object_id_len: (objects & 31) as u8,
            object_index: u64::from_be_bytes(input.array()?),
            logs: u64::from_be_bytes(input.array()?),
            log_index: u64::from_be_bytes(input.array()?),
        };
        sections.check_objects(header.hash)?;
        let mut previous = 0;
        for position in [
            sections.ref_index,
            sections.objects,
            sections.object_index,
            sections.logs,
            sections.log_index,
        ] {
            if position != 0 {
                let offset = usize::try_from(position).map_err(|_| Error::Position)?;
                if position <= previous || offset < size || offset >= end {
                    return Err(Error::Position);
                }
                previous = position;
            }
        }
        Ok((header, sections, end))
    }

    fn check_objects(self, hash: Hash) -> Result<(), Error> {
        // C Git populates `object_id_len` (2..=min(31, hash_len)) in the footer
        // whenever a table emits a ref index, even when no object blocks are
        // written (for example, tombstone-only or symbolic-only ref tables).
        let max_id_len = 31.min(hash.width());
        let valid_id_len = (2..=max_id_len).contains(&usize::from(self.object_id_len));
        if self.objects > u64::MAX >> 5
            || if self.objects == 0 {
                self.object_index != 0 || (self.object_id_len != 0 && !valid_id_len)
            } else {
                !valid_id_len
            }
        {
            return Err(Error::Position);
        }
        Ok(())
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// The high bit indicates that another digit follows.
pub const fn varint_continues(byte: u8) -> bool {
    byte >= 128
}

/// The high bit is outside the base-128 digit.
pub const fn varint_digit(byte: u8) -> u8 {
    byte & 0x7f
}

/// A key suffix length shares its low byte with the three-bit value tag.
fn value_tag(low: u8) -> u8 {
    low & 7
}

pub fn put_varint(mut value: u64, output: &mut Vec<u8>) {
    let mut bytes = [0; 10];
    let mut i = bytes.len() - 1;
    bytes[i] = (value & 127) as u8;
    while value >= 128 {
        value = (value >> 7) - 1;
        i -= 1;
        bytes[i] = ((value & 127) as u8) | 128;
    }
    output.extend_from_slice(&bytes[i..]);
}

/// Accumulate a continuation digit, apply the bias and make room for
/// the next digit. Zero signals a non-digit or an overflowing result.
fn checked_continuation(digit: u64, value: u64) -> u64 {
    const MAX_UNBIASED: u64 = (u64::MAX >> 7) - 1;
    if digit <= 127 && value <= MAX_UNBIASED - digit {
        (digit + value + 1) * 128
    } else {
        0
    }
}

pub fn read_varint(bytes: &[u8]) -> Result<(u64, usize), Error> {
    let mut value = 0u64;
    for (i, &byte) in bytes.iter().enumerate() {
        let digit = u64::from(varint_digit(byte));
        if !varint_continues(byte) {
            // Each continuation leaves the low seven bits clear.
            return Ok((value | digit, i + 1));
        }
        value = checked_continuation(digit, value);
        if value == 0 {
            return Err(Error::Overflow);
        }
    }
    Err(Error::Truncated)
}

pub fn read_u24(bytes: [u8; 3]) -> usize {
    u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]) as usize
}

fn u24(value: usize) -> Result<[u8; 3], Error> {
    if value > MAX_BLOCK_SIZE {
        return Err(Error::Overflow);
    }
    let [_, a, b, c] = (value as u32).to_be_bytes();
    Ok([a, b, c])
}

fn put_u24(value: usize, output: &mut Vec<u8>) -> Result<(), Error> {
    output.extend_from_slice(&u24(value)?);
    Ok(())
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let (used, rest) = self.0.split_at_checked(n).ok_or(Error::Truncated)?;
        self.0 = rest;
        Ok(used)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.take(N)?.try_into().map_err(|_| Error::Truncated)
    }

    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.array::<1>()?[0])
    }

    fn varint(&mut self) -> Result<u64, Error> {
        let (value, size) = read_varint(self.0)?;
        self.take(size)?;
        Ok(value)
    }

    fn size(&mut self) -> Result<usize, Error> {
        usize::try_from(self.varint()?).map_err(|_| Error::Overflow)
    }

    fn string(&mut self) -> Result<Vec<u8>, Error> {
        let n = self.size()?;
        Ok(self.take(n)?.to_vec())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockKind {
    Ref,
    Log,
    Object,
    Index,
}

impl BlockKind {
    pub fn decode(byte: u8) -> Result<Self, Error> {
        match byte {
            b'r' => Ok(Self::Ref),
            b'g' => Ok(Self::Log),
            b'o' => Ok(Self::Object),
            b'i' => Ok(Self::Index),
            _ => Err(Error::BlockType),
        }
    }

    fn byte(self) -> u8 {
        match self {
            Self::Ref => b'r',
            Self::Log => b'g',
            Self::Object => b'o',
            Self::Index => b'i',
        }
    }
}

pub fn block_header(bytes: &[u8]) -> Result<(BlockKind, usize), Error> {
    let mut input = Input(bytes);
    Ok((BlockKind::decode(input.byte()?)?, read_u24(input.array()?)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RefValue {
    Deletion,
    Direct(Vec<u8>),
    Peeled(Vec<u8>, Vec<u8>),
    Symbolic(Vec<u8>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogUpdate {
    pub old: Vec<u8>,
    pub new: Vec<u8>,
    pub name: Vec<u8>,
    pub email: Vec<u8>,
    pub seconds: u64,
    /// The signed timezone written by C Git, e.g. `-800` for `-0800`.
    /// This stores the on-disk field verbatim, including when compacting.
    pub offset_hhmm: i16,
    pub message: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Record {
    Ref { update: u64, value: RefValue },
    Log(Option<LogUpdate>),
    Object(Vec<u64>),
    Index(u64),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub key: Vec<u8>,
    pub record: Record,
}

pub fn log_key(name: &[u8], update: u64) -> Result<Vec<u8>, Error> {
    check_name(name)?;
    let mut key = name.to_vec();
    key.push(0);
    key.extend_from_slice(&(!update).to_be_bytes());
    Ok(key)
}

pub fn split_log_key(key: &[u8]) -> Result<(&[u8], u64), Error> {
    let offset = key.len().checked_sub(9).ok_or(Error::Key)?;
    let (name, tail) = key.split_at(offset);
    let mut input = Input(tail);
    if input.byte()? != 0 {
        return Err(Error::Key);
    }
    check_name(name)?;
    Ok((name, !u64::from_be_bytes(input.array()?)))
}

fn check_name(name: &[u8]) -> Result<(), Error> {
    if name.is_empty() || name.contains(&0) {
        return Err(Error::Key);
    }
    Ok(())
}

fn check_key(key: &[u8], kind: BlockKind, header: Header) -> Result<(), Error> {
    match kind {
        BlockKind::Ref => check_name(key),
        BlockKind::Log => {
            // Reflog deletion and rewriting use the key of an older record.
            // The table interval orders publications, while the key orders
            // entries within a reflog.
            if split_log_key(key)?.1 > header.max {
                return Err(Error::UpdateRange);
            }
            Ok(())
        }
        BlockKind::Object if !(2..=31.min(header.hash.width())).contains(&key.len()) => {
            Err(Error::Key)
        }
        BlockKind::Index if key.is_empty() => Err(Error::Key),
        BlockKind::Object | BlockKind::Index => Ok(()),
    }
}

fn decode_record(
    input: &mut Input<'_>,
    kind: BlockKind,
    header: Header,
    tag: u8,
) -> Result<Record, Error> {
    let width = header.hash.width();
    Ok(match kind {
        BlockKind::Ref => {
            let update = header
                .min
                .checked_add(input.varint()?)
                .ok_or(Error::UpdateRange)?;
            header.check_update(update)?;
            let value = match tag {
                0 => RefValue::Deletion,
                1 => RefValue::Direct(input.take(width)?.to_vec()),
                2 => RefValue::Peeled(input.take(width)?.to_vec(), input.take(width)?.to_vec()),
                3 => {
                    let name = input.string()?;
                    check_name(&name)?;
                    RefValue::Symbolic(name)
                }
                _ => return Err(Error::Value),
            };
            Record::Ref { update, value }
        }
        BlockKind::Log => Record::Log(match tag {
            0 => None,
            1 => Some(LogUpdate {
                old: input.take(width)?.to_vec(),
                new: input.take(width)?.to_vec(),
                name: input.string()?,
                email: input.string()?,
                seconds: input.varint()?,
                offset_hhmm: i16::from_be_bytes(input.array()?),
                message: input.string()?,
            }),
            _ => return Err(Error::Value),
        }),
        BlockKind::Object => {
            let count = if tag == 0 {
                input.size()?
            } else {
                usize::from(tag)
            };
            if count > input.0.len() {
                return Err(Error::Truncated);
            }
            let mut positions = Vec::with_capacity(count);
            let mut position = 0u64;
            for i in 0..count {
                let delta = input.varint()?;
                if i != 0 && delta == 0 {
                    return Err(Error::Position);
                }
                position = position.checked_add(delta).ok_or(Error::Position)?;
                positions.push(position);
            }
            Record::Object(positions)
        }
        BlockKind::Index if tag == 0 => Record::Index(input.varint()?),
        BlockKind::Index => return Err(Error::Value),
    })
}

fn put_string(bytes: &[u8], output: &mut Vec<u8>) {
    put_varint(bytes.len() as u64, output);
    output.extend_from_slice(bytes);
}

fn put_oid(oid: &[u8], hash: Hash, output: &mut Vec<u8>) -> Result<(), Error> {
    if oid.len() != hash.width() {
        return Err(Error::Value);
    }
    output.extend_from_slice(oid);
    Ok(())
}

fn encode_record(
    record: &Record,
    kind: BlockKind,
    header: Header,
    output: &mut Vec<u8>,
) -> Result<u8, Error> {
    Ok(match (kind, record) {
        (BlockKind::Ref, Record::Ref { update, value }) => {
            header.check_update(*update)?;
            put_varint(update - header.min, output);
            match value {
                RefValue::Deletion => 0,
                RefValue::Direct(oid) => {
                    put_oid(oid, header.hash, output)?;
                    1
                }
                RefValue::Peeled(oid, peeled) => {
                    put_oid(oid, header.hash, output)?;
                    put_oid(peeled, header.hash, output)?;
                    2
                }
                RefValue::Symbolic(name) => {
                    check_name(name)?;
                    put_string(name, output);
                    3
                }
            }
        }
        (BlockKind::Log, Record::Log(None)) => 0,
        (BlockKind::Log, Record::Log(Some(log))) => {
            put_oid(&log.old, header.hash, output)?;
            put_oid(&log.new, header.hash, output)?;
            put_string(&log.name, output);
            put_string(&log.email, output);
            put_varint(log.seconds, output);
            output.extend_from_slice(&log.offset_hhmm.to_be_bytes());
            put_string(&log.message, output);
            1
        }
        (BlockKind::Object, Record::Object(positions)) => {
            let count = positions.len();
            let tag = if count <= 7 { count as u8 } else { 0 };
            if tag == 0 {
                put_varint(count as u64, output);
            }
            let mut previous = 0;
            for (i, &position) in positions.iter().enumerate() {
                let delta = position.checked_sub(previous).ok_or(Error::Position)?;
                if i != 0 && delta == 0 {
                    return Err(Error::Position);
                }
                put_varint(delta, output);
                previous = position;
            }
            tag
        }
        (BlockKind::Index, Record::Index(position)) => {
            put_varint(*position, output);
            0
        }
        _ => return Err(Error::BlockType),
    })
}

/// A raw block encoder with byte-based capacity and periodic restart keys.
pub struct BlockBuilder {
    kind: BlockKind,
    header: Header,
    prelude: usize,
    bytes: Vec<u8>,
    restarts: Vec<usize>,
    previous: Vec<u8>,
    count: usize,
    limit: usize,
}

impl BlockBuilder {
    pub fn new(kind: BlockKind, header: Header, first: bool, limit: usize) -> Self {
        let prelude = if first {
            header.version.header_size()
        } else {
            0
        };
        Self {
            kind,
            header,
            prelude,
            bytes: alloc::vec![0; prelude + 4],
            restarts: Vec::new(),
            previous: Vec::new(),
            count: 0,
            limit: limit.min(MAX_BLOCK_SIZE),
        }
    }

    /// Returns false when a valid record would exceed the block's capacity.
    pub fn push(&mut self, entry: &Entry) -> Result<bool, Error> {
        check_key(&entry.key, self.kind, self.header)?;
        if self.count != 0 && self.previous >= entry.key {
            return Err(Error::Order);
        }
        let restart = self.count.is_multiple_of(RESTART_INTERVAL);
        let prefix = if restart {
            0
        } else {
            self.previous
                .iter()
                .zip(&entry.key)
                .take_while(|(a, b)| a == b)
                .count()
        };
        let mut value = Vec::new();
        let tag = encode_record(&entry.record, self.kind, self.header, &mut value)?;
        let suffix = &entry.key[prefix..];
        let suffix_len = (suffix.len() as u64)
            .checked_mul(8)
            .ok_or(Error::Overflow)?;
        let mut lengths = Vec::new();
        put_varint(prefix as u64, &mut lengths);
        put_varint(suffix_len | u64::from(tag), &mut lengths);
        let restarts = self.restarts.len() + usize::from(restart);
        let remaining = self
            .limit
            .saturating_sub(self.bytes.len() + restarts * 3 + 2);
        if restarts > usize::from(u16::MAX)
            || lengths
                .len()
                .saturating_add(suffix.len())
                .saturating_add(value.len())
                > remaining
        {
            return Ok(false);
        }
        if restart {
            self.restarts.push(self.bytes.len());
        }
        self.bytes.extend_from_slice(&lengths);
        self.bytes.extend_from_slice(suffix);
        self.bytes.extend_from_slice(&value);
        self.previous.clone_from(&entry.key);
        self.count += 1;
        Ok(true)
    }

    /// Includes a zero-filled file-header prelude for the first block.
    pub fn finish(mut self) -> Result<Vec<u8>, Error> {
        if self.restarts.is_empty() {
            return Err(Error::Restart);
        }
        for offset in &self.restarts {
            put_u24(*offset, &mut self.bytes)?;
        }
        self.bytes
            .extend_from_slice(&(self.restarts.len() as u16).to_be_bytes());
        let length = u24(self.bytes.len())?;
        self.bytes[self.prelude] = self.kind.byte();
        self.bytes[self.prelude + 1..self.prelude + 4].copy_from_slice(&length);
        Ok(self.bytes)
    }
}

#[derive(Debug)]
pub struct Block {
    entries: Vec<Entry>,
    restarts: Vec<usize>,
}

/// A nonempty restart table ends in a two-byte count. Each offset
/// occupies three bytes. Leave at least one record byte after the block
/// header, returning zero if the table cannot fit.
fn checked_restart_bytes(available: u64, count: u64) -> u64 {
    if count > 0 && count <= 65_535 {
        let trailer = count * 3 + 2;
        if trailer < available { trailer } else { 0 }
    } else {
        0
    }
}

impl Block {
    pub fn decode(bytes: &[u8], header: Header, first: bool) -> Result<Self, Error> {
        let prelude = if first {
            header.version.header_size()
        } else {
            0
        };
        let (kind, len) = block_header(bytes.get(prelude..).ok_or(Error::Truncated)?)?;
        if len != bytes.len() || len < prelude + 9 {
            return Err(Error::BlockLength);
        }
        let count = usize::from(u16::from_be_bytes([bytes[len - 2], bytes[len - 1]]));
        let start = prelude + 4;
        let trailer = checked_restart_bytes((len - start) as u64, count as u64);
        if trailer == 0 {
            return Err(Error::Restart);
        }
        let end = len - trailer as usize;
        let mut offsets = bytes[end..len - 2]
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&b| read_u24(b))
            .peekable();
        if offsets.peek() != Some(&start) {
            return Err(Error::Restart);
        }
        let mut input = Input(&bytes[start..end]);
        let mut entries: Vec<Entry> = Vec::new();
        let mut restarts = Vec::with_capacity(count);
        while !input.0.is_empty() {
            let offset = end - input.0.len();
            let prefix = input.size()?;
            if let Some(&restart) = offsets.peek() {
                if restart < offset || (restart == offset && prefix != 0) {
                    return Err(Error::Restart);
                }
                if restart == offset {
                    restarts.push(entries.len());
                    offsets.next();
                }
            }
            let suffix = input.varint()?;
            let tag = value_tag(suffix as u8);
            let length = usize::try_from(suffix >> 3).map_err(|_| Error::Overflow)?;
            let previous = entries.last().map_or(&[][..], |entry| entry.key.as_slice());
            let suffix = input.take(length)?;
            let mut key = previous.get(..prefix).ok_or(Error::Key)?.to_vec();
            if prefix.saturating_add(length) > MAX_BLOCK_SIZE {
                return Err(Error::Key);
            }
            key.extend_from_slice(suffix);
            if !entries.is_empty() && previous >= key.as_slice() {
                return Err(Error::Order);
            }
            check_key(&key, kind, header)?;
            let record = decode_record(&mut input, kind, header, tag)?;
            entries.push(Entry { key, record });
        }
        if offsets.next().is_some() {
            return Err(Error::Restart);
        }
        Ok(Self { entries, restarts })
    }

    pub fn into_entries(self) -> Vec<Entry> {
        self.entries
    }

    /// Binary-search the restart keys, then scan the corresponding run.
    pub fn lower_bound(&self, key: &[u8]) -> Option<&Entry> {
        let run = self.restarts.partition_point(|&start| {
            #[cfg(test)]
            crate::scaling::REF_PROBES.with(|work| work.set(work.get() + 1));
            self.entries[start].key.as_slice() <= key
        });
        let start = self.restarts[run.saturating_sub(1)];
        let end = self
            .restarts
            .get(run)
            .map_or(self.entries.len(), |&i| i + 1);
        self.entries[start..end].iter().find(|entry| {
            #[cfg(test)]
            crate::scaling::REF_PROBES.with(|work| work.set(work.get() + 1));
            entry.key.as_slice() >= key
        })
    }

    pub fn find(&self, key: &[u8]) -> Option<&Entry> {
        self.lower_bound(key).filter(|entry| entry.key == key)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Table {
    pub header: Header,
    pub refs: Vec<Entry>,
    pub logs: Vec<Entry>,
}

/// Check the oldest-to-newest range ordering used for publication and merge.
pub fn validate_stack(headers: impl IntoIterator<Item = Header>) -> Result<(), Error> {
    let mut prior: Option<Header> = None;
    for header in headers {
        header.validate()?;
        if let Some(older) = prior {
            if older.hash != header.hash {
                return Err(Error::Hash);
            }
            if older.max >= header.min {
                return Err(Error::UpdateRange);
            }
        }
        prior = Some(header);
    }
    Ok(())
}

/// Retain the newest record per key, including tombstones. Older records
/// keep their original update indices when carried into the compacted table.
pub fn merge(tables: &[&Table]) -> Result<Option<Table>, Error> {
    validate_stack(tables.iter().map(|table| table.header))?;
    let (Some(first), Some(last)) = (tables.first(), tables.last()) else {
        return Ok(None);
    };
    let mut refs = BTreeMap::new();
    let mut logs = BTreeMap::new();
    for table in tables {
        for entries in [&table.refs, &table.logs] {
            if entries.windows(2).any(|pair| pair[0].key >= pair[1].key) {
                return Err(Error::Order);
            }
        }
        for entry in &table.refs {
            let Record::Ref { update, .. } = &entry.record else {
                return Err(Error::BlockType);
            };
            table.header.check_update(*update)?;
            refs.insert(entry.key.as_slice(), entry);
        }
        for entry in &table.logs {
            if !matches!(entry.record, Record::Log(_)) {
                return Err(Error::BlockType);
            }
            check_key(&entry.key, BlockKind::Log, table.header)?;
            logs.insert(entry.key.as_slice(), entry);
        }
    }
    Ok(Some(Table {
        header: Header::unaligned(first.header.hash, first.header.min, last.header.max),
        refs: refs.into_values().cloned().collect(),
        logs: logs.into_values().cloned().collect(),
    }))
}

/// Select the newest contiguous suffix whose merge restores a growth factor
/// of at least two between neighboring table sizes. Sizes are oldest first.
pub fn geometric_suffix(sizes: &[u64]) -> Option<usize> {
    let (newest, older) = sizes.split_last()?;
    let mut combined = *newest;
    let mut start = older.len();
    while start > 0 && sizes[start - 1] < combined.saturating_mul(2) {
        start -= 1;
        combined = combined.saturating_add(sizes[start]);
    }
    (start < older.len()).then_some(start)
}

#[test]
fn suffix_tags_and_continuations_partition_the_byte() {
    for byte in 0..=255 {
        assert_eq!(value_tag(byte), byte % 8);
        assert_eq!(varint_continues(byte), byte / 128 == 1);
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;

    #[test]
    fn restart_sizes_match_wide_arithmetic() {
        for count in (0..=65_536u64).chain([u64::MAX / 3, u64::MAX]) {
            let bytes = 3 * u128::from(count) + 2;
            let edge = u64::try_from(bytes).unwrap_or(u64::MAX);
            for available in [0, edge - 1, edge, edge.saturating_add(1), u64::MAX] {
                let expected = if count != 0
                    && u16::try_from(count).is_ok()
                    && bytes < u128::from(available)
                {
                    bytes
                } else {
                    0
                };
                assert_eq!(
                    u128::from(checked_restart_bytes(available, count)),
                    expected
                );
            }
        }
    }

    #[test]
    fn restart_trailer_cannot_consume_records() {
        for hash in [Hash::Sha1, Hash::Sha256] {
            let header = Header::unaligned(hash, 1, 1);
            for first in [false, true] {
                let prelude = if first {
                    header.version.header_size()
                } else {
                    0
                };
                for count in [0u16, 1, 2, u16::MAX] {
                    let len = prelude + 4 + 8;
                    let mut bytes = alloc::vec![0; len];
                    bytes[prelude..prelude + 4].copy_from_slice(&[b'r', 0, 0, len as u8]);
                    bytes[len - 2..].copy_from_slice(&count.to_be_bytes());
                    if count == 1 {
                        // Three record bytes remain, but the first restart misses the start.
                        bytes[len - 3] = (prelude + 5) as u8;
                    }
                    assert!(matches!(
                        Block::decode(&bytes, header, first),
                        Err(Error::Restart)
                    ));
                }
            }
        }
    }

    #[test]
    fn restart_tables_round_trip_across_intervals() -> Result<(), Error> {
        for first in [false, true] {
            let header = Header::unaligned(Hash::Sha256, 1, 1);
            for count in [1, 15, 16, 17, 32, 33] {
                let mut writer = BlockBuilder::new(BlockKind::Ref, header, first, 4096);
                let entries: Vec<_> = (0..count)
                    .map(|i| Entry {
                        key: alloc::format!("refs/heads/r{i:02}").into_bytes(),
                        record: Record::Ref {
                            update: 1,
                            value: RefValue::Deletion,
                        },
                    })
                    .collect();
                for entry in &entries {
                    assert!(writer.push(entry)?);
                }
                let bytes = writer.finish()?;
                let block = Block::decode(&bytes, header, first)?;
                assert_eq!(block.restarts, (0..count).step_by(16).collect::<Vec<_>>());
                assert_eq!(block.into_entries(), entries);
            }
        }
        Ok(())
    }
}

#[test]
fn continuations_match_wide_arithmetic() {
    for digit in (0..=255u64).chain([u64::MAX]) {
        let last = (u64::MAX / 128 - 1).saturating_sub(digit);
        for value in [0, 128, last.saturating_sub(1), last, last + 1, u64::MAX] {
            let next = (u128::from(value) + u128::from(digit) + 1) * 128;
            let expected = if digit < 128 {
                u64::try_from(next).unwrap_or(0)
            } else {
                0
            };
            assert_eq!(
                checked_continuation(digit, value),
                expected,
                "{digit} + {value}"
            );
        }
    }
}

#[test]
fn varints_round_trip_at_biased_carries() {
    let mut start = 0u64;
    let mut width = 1;
    loop {
        for n in [start.saturating_sub(1), start, start + 1] {
            let mut bytes = Vec::new();
            put_varint(n, &mut bytes);
            if n == start {
                assert_eq!(bytes.len(), width);
            }
            for i in 0..bytes.len() {
                assert_eq!(read_varint(&bytes[..i]), Err(Error::Truncated));
            }
            let consumed = bytes.len();
            bytes.push(0xff);
            assert_eq!(read_varint(&bytes), Ok((n, consumed)));
        }
        let Some(next) = (start + 1).checked_mul(128) else {
            break;
        };
        start = next;
        width += 1;
    }
}

#[test]
fn overflowing_continuation_precedes_truncation() {
    // The last two prefixes differ by one. A following digit still
    // fits in the first case, even when all seven payload bits are set.
    for prefix in [u64::MAX / 128 - 1, u64::MAX / 128] {
        let mut bytes = Vec::new();
        put_varint(prefix, &mut bytes);
        let last = bytes.len() - 1;
        bytes[last] |= 128;
        let fits = prefix == u64::MAX / 128 - 1;
        assert_eq!(
            read_varint(&bytes),
            Err(if fits {
                Error::Truncated
            } else {
                Error::Overflow
            })
        );
        bytes.push(127);
        assert_eq!(
            read_varint(&bytes),
            if fits {
                Ok((u64::MAX, bytes.len()))
            } else {
                Err(Error::Overflow)
            }
        );
    }
}

#[test]
fn scaling_restart_searches() -> Result<(), Error> {
    use crate::scaling::REF_PROBES;
    let work = |n| -> Result<[usize; 2], Error> {
        let header = Header::unaligned(Hash::Sha1, 1, 1);
        let mut writer = BlockBuilder::new(BlockKind::Ref, header, false, 65535);
        let mut keys = Vec::new();
        for i in 0..n {
            let key = alloc::format!("refs/heads/r{i:04}/tip").into_bytes();
            assert!(writer.push(&Entry {
                key: key.clone(),
                record: Record::Ref {
                    update: 1,
                    value: RefValue::Deletion
                }
            })?);
            keys.push(key);
        }
        let block = Block::decode(&writer.finish()?, header, false)?;
        REF_PROBES.set(0);
        for key in &keys {
            assert!(block.find(key).is_some());
        }
        let points = REF_PROBES.replace(0);
        for key in &keys {
            let prefix = &key[..key.len() - 3];
            assert_eq!(block.lower_bound(prefix).map(|entry| &entry.key), Some(key));
        }
        Ok([points, REF_PROBES.get()])
    };
    let small = work(100)?;
    let large = work(1000)?;
    crate::scaling::std::eprintln!("reftable point and prefix probes {small:?} -> {large:?}");
    for i in 0..2 {
        assert!(
            small[i] > 0 && large[i] > 0 && large[i] <= small[i] * 16,
            "{small:?} -> {large:?}"
        );
    }
    Ok(())
}
