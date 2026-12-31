//! Table layout, index traversal validation, and the zlib boundary.

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::reftable::{
    Block, BlockBuilder, BlockKind, Entry, Error as FormatError, MAX_BLOCK_SIZE, Record, Sections,
    Table, block_header,
};
use zlib_rs::{Deflate, DeflateFlush, Inflate, InflateFlush, Status, compress_bound};

use super::Error;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Section {
    Ref,
    RefIndex,
    Object,
    ObjectIndex,
    Log,
    LogIndex,
}

impl Section {
    fn leaf(self) -> Self {
        match self {
            Self::RefIndex => Self::Ref,
            Self::ObjectIndex => Self::Object,
            Self::LogIndex => Self::Log,
            Self::Ref | Self::Object | Self::Log => self,
        }
    }

    fn at(
        kind: BlockKind,
        offset: u64,
        sections: Sections,
        previous: Self,
    ) -> Result<Self, FormatError> {
        use Section::*;
        let section = match kind {
            BlockKind::Ref => Ref,
            BlockKind::Object if sections.objects != 0 && offset >= sections.objects => Object,
            BlockKind::Log if offset >= sections.logs => Log,
            BlockKind::Index => match previous {
                Ref | RefIndex if sections.ref_index != 0 => RefIndex,
                Object | ObjectIndex if sections.object_index != 0 => ObjectIndex,
                Log | LogIndex if sections.log_index != 0 => LogIndex,
                Ref | RefIndex | Object | ObjectIndex | Log | LogIndex => {
                    return Err(FormatError::Position);
                }
            },
            BlockKind::Log | BlockKind::Object => return Err(FormatError::Position),
        };
        Ok(section)
    }
}

struct BlockInfo {
    section: Section,
    last_key: Vec<u8>,
}

pub(super) fn decode(bytes: &[u8]) -> Result<Table, Error> {
    decode_with(bytes, None)
}

pub(super) type LogKeys = BTreeMap<Vec<u8>, bool>;

/// Validate all sections without building an owned record for every
/// unrelated ref or log. Keep only keys needed to retire existing logs.
pub(super) fn validate(bytes: &[u8], names: &BTreeSet<&[u8]>) -> Result<LogKeys, Error> {
    let mut keys = LogKeys::new();
    decode_with(bytes, Some((names, &mut keys)))?;
    Ok(keys)
}

fn decode_with(
    bytes: &[u8],
    mut scan: Option<(&BTreeSet<&[u8]>, &mut LogKeys)>,
) -> Result<Table, Error> {
    let mut previous_key = Vec::new();
    let (header, sections, end) = Sections::decode(bytes)?;
    let data = &bytes[..end];
    let header_size = header.version.header_size();
    let mut offset = 0;
    let mut table = Table {
        header,
        refs: Vec::new(),
        logs: Vec::new(),
    };
    if end == header_size {
        return Ok(table);
    }

    let mut blocks: BTreeMap<u64, BlockInfo> = BTreeMap::new();
    let mut indexed = BTreeSet::new();
    let mut last_section = Section::Ref;
    let mut first_object = None;
    let mut first_log = None;
    let mut inflater = LogInflater::default();
    let mut last_object_key = Vec::new();
    while offset < end {
        let prelude = if offset == 0 { header_size } else { 0 };
        let leader = offset + prelude;
        #[cfg(test)]
        super::BLOCK_READS.set(super::BLOCK_READS.get() + 1);
        let (kind, length) = block_header(data.get(leader..).ok_or(FormatError::Truncated)?)?;
        if length < prelude + 9 {
            return Err(FormatError::BlockLength.into());
        }
        let position = offset as u64;
        let section = Section::at(kind, position, sections, last_section)?;
        if section < last_section {
            return Err(FormatError::Position.into());
        }
        if section != last_section {
            previous_key.clear();
        }
        last_section = section;
        let (raw, next) = if kind == BlockKind::Log {
            first_log.get_or_insert(position);
            let (raw, consumed) =
                inflater.inflate(&data[offset..leader + 4], &data[leader + 4..], length)?;
            (raw, leader + 4 + consumed)
        } else {
            if matches!(kind, BlockKind::Ref | BlockKind::Object)
                && header.block_size != 0
                && length > header.block_size
            {
                return Err(FormatError::BlockLength.into());
            }
            let next = offset + length;
            let raw = data.get(offset..next).ok_or(FormatError::Truncated)?;
            (raw, next)
        };
        if let Some((names, keys)) = &mut scan
            && matches!(section, Section::Ref | Section::Log)
        {
            super::scan::validate_records(
                raw,
                header,
                prelude,
                section == Section::Log,
                &mut previous_key,
                names,
                keys,
            )?;
            blocks.insert(
                position,
                BlockInfo {
                    section,
                    last_key: previous_key.clone(),
                },
            );
        } else {
            let entries = Block::decode(raw, header, offset == 0)?.into_entries();
            let first = &entries.first().ok_or(FormatError::Truncated)?.key;
            let last_key = entries.last().ok_or(FormatError::Truncated)?.key.clone();
            match section {
                Section::Ref => append_ordered(&mut table.refs, entries)?,
                Section::Log => append_ordered(&mut table.logs, entries)?,
                Section::Object => {
                    first_object.get_or_insert(position);
                    let invalid = |entry: &Entry| {
                        let Record::Object(positions) = &entry.record else {
                            return true;
                        };
                        entry.key.len() != usize::from(sections.object_id_len)
                            || !positions.iter().all(|p| {
                                blocks
                                    .get(p)
                                    .is_some_and(|block| block.section == Section::Ref)
                            })
                    };
                    if last_object_key.as_slice() >= first.as_slice() || entries.iter().any(invalid)
                    {
                        return Err(FormatError::Position.into());
                    }
                    last_object_key.clone_from(&last_key);
                }
                index @ (Section::RefIndex | Section::ObjectIndex | Section::LogIndex) => {
                    let mut previous = None;
                    for Entry { key, record } in entries {
                        let Record::Index(child) = record else {
                            return Err(FormatError::BlockType.into());
                        };
                        if previous.is_some_and(|p| p >= child)
                            || !blocks.get(&child).is_some_and(|block| {
                                (block.section == index || block.section == index.leaf())
                                    && block.last_key == key
                            })
                            || !indexed.insert(child)
                        {
                            return Err(FormatError::Position.into());
                        }
                        previous = Some(child);
                    }
                }
            }
            blocks.insert(position, BlockInfo { section, last_key });
        }
        if data.get(next) == Some(&0) {
            if header.block_size == 0 || matches!(kind, BlockKind::Log) {
                return Err(FormatError::Position.into());
            }
            // Git also pads lower-level log index blocks relative to the
            // index block's own start, which can be unaligned in the file.
            let aligned = offset + length.div_ceil(header.block_size) * header.block_size;
            if aligned == next
                || !data
                    .get(next..aligned)
                    .is_some_and(|padding| padding.iter().all(|&b| b == 0))
            {
                return Err(FormatError::Position.into());
            }
            offset = aligned;
        } else {
            offset = next;
        }
    }
    if first_object.unwrap_or(0) != sections.objects || first_log.unwrap_or(0) != sections.logs {
        return Err(FormatError::Position.into());
    }
    for (leaf, index, root, required) in [
        (
            Section::Ref,
            Section::RefIndex,
            sections.ref_index,
            header.block_size == 0,
        ),
        (
            Section::Object,
            Section::ObjectIndex,
            sections.object_index,
            false,
        ),
        // Git can omit the index for a small number of log blocks.
        (Section::Log, Section::LogIndex, sections.log_index, false),
    ] {
        if root == 0 {
            if required
                && blocks
                    .values()
                    .filter(|block| block.section == leaf)
                    .count()
                    > 1
            {
                return Err(FormatError::Position.into());
            }
        } else {
            let mut roots = blocks
                .iter()
                .filter(|(pos, block)| block.section == index && !indexed.contains(*pos));
            let Some((&first_root, first)) = roots.next() else {
                return Err(FormatError::Position.into());
            };
            // Git may split the top index level across multiple blocks.
            // The footer points to its first block.
            let mut last_key = &first.last_key;
            if first_root != root
                || blocks
                    .iter()
                    .any(|(pos, block)| block.section == leaf && !indexed.contains(pos))
            {
                return Err(FormatError::Position.into());
            }
            for (_, block) in roots {
                if last_key >= &block.last_key {
                    return Err(FormatError::Order.into());
                }
                last_key = &block.last_key;
            }
        }
    }
    Ok(table)
}

fn append_ordered(target: &mut Vec<Entry>, mut entries: Vec<Entry>) -> Result<(), FormatError> {
    if target
        .last()
        .zip(entries.first())
        .is_some_and(|(last, first)| last.key >= first.key)
    {
        return Err(FormatError::Order);
    }
    target.append(&mut entries);
    Ok(())
}

#[derive(Default)]
pub(super) struct LogInflater {
    stream: Option<Inflate>,
    output: Vec<u8>,
}

impl LogInflater {
    pub(super) fn inflate(
        &mut self,
        prefix: &[u8],
        input: &[u8],
        length: usize,
    ) -> Result<(&[u8], usize), Error> {
        // One extra byte distinguishes an overlong stream and lets the
        // decoder consume the trailer when output is exactly full.
        let inflater = self.stream.get_or_insert_with(|| Inflate::new(true, 15));
        inflater.reset(true);
        self.output.resize(length + 1, 0);
        self.output[..prefix.len()].copy_from_slice(prefix);
        let status = inflater
            .decompress(
                input,
                &mut self.output[prefix.len()..],
                InflateFlush::Finish,
            )
            .map_err(|error| Error::Compression(std::io::Error::other(error.as_str()).into()))?;
        if status != Status::StreamEnd || inflater.total_out() as usize != length - prefix.len() {
            return Err(FormatError::BlockLength.into());
        }
        Ok((&self.output[..length], inflater.total_in() as usize))
    }
}

pub(super) fn encode(table: &Table) -> Result<Vec<u8>, Error> {
    encode_with_limit(table, None)
}

pub(super) fn encode_with_limit(
    table: &Table,
    block_size: Option<usize>,
) -> Result<Vec<u8>, Error> {
    let mut writer = Writer {
        block_size,
        table,
        bytes: table.header.encode()?,
    };
    let refs = writer.blocks(BlockKind::Ref, &table.refs)?;
    let ref_index = writer.index(refs)?;
    let logs = if table.logs.is_empty() || table.refs.is_empty() {
        0
    } else {
        writer.bytes.len() as u64
    };
    let log_blocks = writer.blocks(BlockKind::Log, &table.logs)?;
    let log_index = writer.index(log_blocks)?;
    let sections = Sections {
        ref_index,
        logs,
        log_index,
        ..Sections::default()
    };
    writer
        .bytes
        .extend_from_slice(&sections.encode(table.header)?);
    Ok(writer.bytes)
}

struct Writer<'a> {
    block_size: Option<usize>,
    table: &'a Table,
    bytes: Vec<u8>,
}

impl Writer<'_> {
    fn blocks(&mut self, kind: BlockKind, mut entries: &[Entry]) -> Result<Vec<Entry>, Error> {
        let mut index = Vec::new();
        let mut compressor = None;
        let mut output = Vec::new();
        let header = self.table.header;
        while !entries.is_empty() {
            let first = self.bytes.len() == header.version.header_size();
            let prelude = if first {
                header.version.header_size()
            } else {
                0
            };
            let mut block = BlockBuilder::new(kind, header, first, self.block_size.unwrap_or(4096));
            let mut count = 0;
            for entry in entries {
                if !block.push(entry)? {
                    break;
                }
                count += 1;
            }
            if count == 0 {
                if self.block_size.is_some() {
                    return Err(Error::EntryTooLarge);
                }
                block = BlockBuilder::new(kind, header, first, MAX_BLOCK_SIZE);
                if !block.push(&entries[0])? {
                    return Err(FormatError::BlockLength.into());
                }
                count = 1;
            }
            let offset = if first { 0 } else { self.bytes.len() as u64 };
            let raw = block.finish()?;
            if kind == BlockKind::Log {
                self.bytes.extend_from_slice(&raw[prelude..prelude + 4]);
                let input = &raw[prelude + 4..];
                let stream = compressor.get_or_insert_with(|| Deflate::new(6, true, 15));
                stream.reset();
                output.resize(compress_bound(input.len()), 0);
                let status = stream
                    .compress(input, &mut output, DeflateFlush::Finish)
                    .map_err(|error| {
                        Error::Compression(std::io::Error::other(error.as_str()).into())
                    })?;
                if status != Status::StreamEnd {
                    return Err(Error::Compression(
                        std::io::Error::other(format!("{status:?}")).into(),
                    ));
                }
                self.bytes
                    .extend_from_slice(&output[..stream.total_out() as usize]);
            } else {
                self.bytes.extend_from_slice(&raw[prelude..]);
            }
            index.push(Entry {
                key: entries[count - 1].key.clone(),
                record: Record::Index(offset),
            });
            entries = &entries[count..];
        }
        Ok(index)
    }

    fn index(&mut self, mut index: Vec<Entry>) -> Result<u64, Error> {
        while index.len() > 1 {
            let next = self.blocks(BlockKind::Index, &index)?;
            if next.len() >= index.len() {
                // Very large keys may fit only one per 4 KiB block. Try a
                // single root with the format's full index-block capacity.
                let previous_level = match next.first().map(|entry| &entry.record) {
                    Some(Record::Index(pos)) => *pos as usize,
                    _ => return Err(FormatError::Position.into()),
                };
                self.bytes.truncate(previous_level);
                let mut root =
                    BlockBuilder::new(BlockKind::Index, self.table.header, false, MAX_BLOCK_SIZE);
                for entry in &index {
                    if !root.push(entry)? {
                        return Err(FormatError::BlockLength.into());
                    }
                }
                self.bytes.extend_from_slice(&root.finish()?);
                return Ok(previous_level as u64);
            }
            if let [
                Entry {
                    record: Record::Index(root),
                    ..
                },
            ] = next.as_slice()
            {
                return Ok(*root);
            }
            index = next;
        }
        Ok(0)
    }
}
