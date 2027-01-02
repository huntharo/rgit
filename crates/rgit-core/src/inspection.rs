use std::collections::{BTreeSet, HashMap};
use std::time::SystemTime;

use rgit_kernel::oid::{HashKind, Oid};
use rgit_kernel::{KernelError, index, resolve_undo, tree};
use sha2::{Digest, Sha256};

use crate::fsx::Anchor;
use crate::store::odb::{LooseShardBloomCache, ObjectDatabase, ReadSession};
use crate::{BStr, Error, ObjectId, ObjectKind, Repository};

/// A persisted index entry, including conflict stages and intentional opt-outs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub path: Vec<u8>,
    pub mode: u32,
    pub id: ObjectId,
    pub stage: u32,
    pub assume_unchanged: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
}

impl Repository {
    pub fn index_entries(&self) -> Result<Vec<IndexEntry>, Error> {
        let index = self.read_index_view(&self.git_dir_anchor()?)?;
        Ok(index.listing())
    }

    /// Check merge-index selection without invoking an external program.
    /// An empty selection means all paths. Stage zero needs no merge.
    pub fn merge_index_missing_path<'a>(
        &self,
        paths: &'a [Vec<u8>],
    ) -> Result<Option<&'a [u8]>, Error> {
        let entries = self.index_entries()?;
        let unsupported = Error::UnsupportedCapability("external merge programs");
        if paths.is_empty() && entries.iter().any(|entry| entry.stage != 0) {
            return Err(unsupported);
        }
        for path in paths {
            let Ok(index) = entries.binary_search_by(|entry| entry.path.cmp(path)) else {
                return Ok(Some(path));
            };
            if entries[index].stage != 0 {
                return Err(unsupported);
            }
        }
        Ok(None)
    }

    /// Flatten a tree, retaining gitlinks and symlinks without visiting worktrees.
    pub fn tree_entries(&self, revision: &BStr) -> Result<Vec<IndexEntry>, Error> {
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        crate::write::failpoint("inspect.before-tree-read")?;
        let id = self.inspection_revision(&git, &common, revision)?;
        self.tree_entries_at(&common, id)
    }

    pub(crate) fn head_entries(
        &self,
        git: &Anchor,
        common: &Anchor,
    ) -> Result<Vec<IndexEntry>, Error> {
        match self.inspection_ref(git, common, b"HEAD")? {
            Some(id) => self.tree_entries_at(common, id),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn tree_entries_at(
        &self,
        common: &Anchor,
        id: ObjectId,
    ) -> Result<Vec<IndexEntry>, Error> {
        self.tree_entries_filtered(common, id, true, |_| true)
    }

    pub(crate) fn tree_entries_within(
        &self,
        common: &Anchor,
        id: ObjectId,
        descend: impl FnMut(&[u8]) -> bool,
    ) -> Result<Vec<IndexEntry>, Error> {
        self.tree_entries_filtered(common, id, false, descend)
    }

    fn tree_entries_filtered(
        &self,
        common: &Anchor,
        id: ObjectId,
        allow_root_preflight: bool,
        mut descend: impl FnMut(&[u8]) -> bool,
    ) -> Result<Vec<IndexEntry>, Error> {
        let mut objects = InspectionObjects::new(self, common)?;
        objects.expect_long_walk();
        let kind = self.object_hash();
        let (root_id, root_data) = objects.peel_tree(id, kind)?;
        let mut guard = crate::bomb_guard::DagTracker::new(
            crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
            "tree traversal",
        );
        let mut pending = vec![(Vec::new(), root_data)];
        let mut entries = Vec::new();
        while let Some((directory, data)) = pending.pop() {
            for entry in decode_tree(&data, kind)? {
                guard.charge_entries(1)?;
                let mut path = directory.clone();
                path.extend_from_slice(entry.name);
                validate_path(&path)?;
                let id = entry.oid.into();
                if entry.mode == tree::TreeMode::Tree {
                    if !descend(&path) {
                        continue;
                    }
                    guard.on_tree_edge(root_id, id, kind, allow_root_preflight, &mut |oid| {
                        let (actual, bytes) = objects.read(oid)?;
                        if actual != ObjectKind::Tree {
                            return Err(Error::UnexpectedKind {
                                expected: ObjectKind::Tree,
                                actual,
                            });
                        }
                        Ok(bytes)
                    })?;
                    let (actual, data) = objects.read(id)?;
                    if actual != ObjectKind::Tree {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Tree,
                            actual,
                        });
                    }
                    path.push(b'/');
                    crate::bomb_guard::try_reserve_entries(&mut pending, 1, "tree traversal")?;
                    pending.push((path, data));
                    continue;
                }
                crate::bomb_guard::try_reserve_entries(&mut entries, 1, "tree traversal")?;
                entries.push(IndexEntry {
                    path,
                    id,
                    mode: tree_mode_bits(entry.mode),
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                });
            }
        }
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    pub(crate) fn decode_index(
        &self,
        data: &[u8],
        modified: SystemTime,
    ) -> Result<IndexState, Error> {
        let git = self.git_dir_anchor()?;
        let index = decode_index(data, self.object_hash(), modified, Some(&git))?;
        if index.entries.iter().any(|entry| entry.mode == 0o040000) {
            expand_sparse_index(index, &self.inner.local_object_database()?)
        } else {
            Ok(index)
        }
    }
}

pub(crate) fn find_tree_entry(
    objects: &mut InspectionObjects,
    mut tree: ObjectId,
    path: &[u8],
) -> Result<Option<(tree::TreeMode, ObjectId)>, Error> {
    let mut components = path.split(|&b| b == b'/').peekable();
    while let Some(name) = components.next() {
        let (actual, data) = objects.read(tree)?;
        if actual != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual,
            });
        }
        let Some(entry) = decode_tree(&data, tree.kind())?
            .into_iter()
            .find(|entry| entry.name == name)
        else {
            return Ok(None);
        };
        if components.peek().is_none() {
            return Ok(Some((entry.mode, entry.oid.into())));
        }
        if entry.mode != tree::TreeMode::Tree {
            return Ok(None);
        }
        tree = entry.oid.into();
    }
    Ok(None)
}

/// Entries, version and extension area of one index file, before a split
/// index is combined with its shared base.
pub(crate) struct RawIndex<'a> {
    pub entries: Vec<StoredEntry>,
    pub version: u8,
    pub extensions: &'a [u8],
}

pub(crate) fn decode_raw_index(data: &[u8], hash: HashKind) -> Result<RawIndex<'_>, Error> {
    crate::store::count_work(|work| work.checked_index_decodes += 1);
    let (body, stored) = index::split_checksum(data, hash)?;
    if stored.as_bytes().iter().any(|&byte| byte != 0) {
        index::verify_checksum(stored, hash_bytes(hash, body)?.oid())?;
    }
    let (entries, version, extensions) = match index::decode(data, hash) {
        Ok(decoded) => (
            decoded.entries.into_iter().map(StoredEntry::from).collect(),
            match decoded.version {
                index::Version::V2 => 2,
                index::Version::V3 => 3,
            },
            decoded.extensions,
        ),
        Err(KernelError::InvalidIndexHeader) if body.starts_with(b"DIRC\0\0\0\x04") => {
            let (entries, extensions) = decode_native_index(body, hash, 4)?;
            (entries, 4, extensions)
        }
        Err(
            KernelError::InvalidPath
            | KernelError::InvalidIndexEntry
            | KernelError::InvalidIndexOrder
            | KernelError::UnsupportedIndexExtension,
        ) if body.starts_with(b"DIRC\0\0\0") && matches!(body.get(7), Some(2 | 3)) => {
            let (entries, extensions) = decode_native_index(body, hash, body[7])?;
            (entries, body[7], extensions)
        }
        Err(error) => return Err(error.into()),
    };
    Ok(RawIndex {
        entries,
        version,
        extensions,
    })
}

/// Decode an index image. A split index is combined with the verified
/// `sharedindex.<oid>` read through `shared` (the index's Git directory);
/// without that anchor, or when the base is missing or corrupt, the read
/// fails closed.
pub(crate) fn decode_index(
    data: &[u8],
    hash: HashKind,
    modified: SystemTime,
    shared: Option<&Anchor>,
) -> Result<IndexState, Error> {
    let raw = decode_raw_index(data, hash)?;
    let mut entries = raw.entries;
    for (signature, body) in crate::index_ext::extensions(raw.extensions)? {
        if &signature != b"link" {
            continue;
        }
        let link = crate::index_ext::Link::decode(body, hash)?;
        let base = if link.has_base() {
            let git = shared.ok_or(Error::UnsupportedCapability(
                "split index outside its Git directory",
            ))?;
            let bytes = crate::index_ext::policy::read_shared(git, link.base)?;
            crate::index_ext::policy::shared_entries(&bytes, hash)?
        } else {
            Vec::new()
        };
        entries = crate::index_ext::merge(entries, &link, base)?;
        index::validate_order(
            &entries
                .iter()
                .map(StoredEntry::kernel_entry)
                .collect::<Vec<_>>(),
        )?;
    }
    validate_index_paths(entries.iter())?;
    let resolve_undo = ResolveUndo::decode(raw.extensions, hash, &entries)?;
    // The cache-tree is an optional cache: like the slab reader, treat a
    // malformed `TREE` extension as absent rather than failing the read.
    let cache_tree = cache_tree_ids(raw.extensions, hash).unwrap_or_default();
    Ok(IndexState {
        entries,
        hash,
        version: raw.version,
        modified,
        fsmonitor: crate::fsmonitor::index_token(raw.extensions),
        resolve_undo,
        cache_tree,
    })
}

/// Tree IDs of the valid nodes in a cache-tree (`TREE`) extension that are
/// reached through valid ancestors, in preorder.
///
/// Each node is `<path>\0<entry count> <subtree count>\n` followed by the
/// tree ID unless the entry count is `-1` (an invalidated node). Its subtree
/// nodes follow it.
fn cache_tree_ids(extensions: &[u8], hash: HashKind) -> Result<Vec<ObjectId>, Error> {
    let mut ids = Vec::new();
    let mut rest = extensions;
    while !rest.is_empty() {
        let signature = read_array::<4>(&mut rest)?;
        let size = u32::from_be_bytes(read_array(&mut rest)?) as usize;
        let mut data = take(&mut rest, size)?;
        if &signature != b"TREE" {
            continue;
        }
        let malformed = || store_corrupt("malformed cache-tree extension");
        // Remaining children and validity of each open ancestor.
        let mut open: Vec<(u32, bool)> = Vec::new();
        while !data.is_empty() {
            let nul = data.iter().position(|&b| b == 0).ok_or_else(malformed)?;
            data = &data[nul + 1..];
            let newline = data
                .iter()
                .position(|&b| b == b'\n')
                .ok_or_else(malformed)?;
            let header = std::str::from_utf8(&data[..newline]).map_err(|_| malformed())?;
            data = &data[newline + 1..];
            let (entries, subtrees) = header.split_once(' ').ok_or_else(malformed)?;
            let entries: i64 = entries.parse().map_err(|_| malformed())?;
            let subtrees: u32 = subtrees.parse().map_err(|_| malformed())?;
            if entries < -1 {
                return Err(malformed());
            }
            let parent_valid = match open.last_mut() {
                Some((remaining, valid)) => {
                    *remaining = remaining.checked_sub(1).ok_or_else(malformed)?;
                    *valid
                }
                None => true,
            };
            let valid = parent_valid && entries >= 0;
            if entries >= 0 {
                let id = take(&mut data, hash.byte_len())?;
                if valid {
                    ids.push(ObjectId::from(rgit_kernel::oid::Oid::from_bytes(hash, id)?));
                }
            }
            if subtrees > 0 {
                open.push((subtrees, valid));
            }
            while open.last().is_some_and(|&(remaining, _)| remaining == 0) {
                open.pop();
            }
        }
        if !open.is_empty() {
            return Err(malformed());
        }
    }
    Ok(ids)
}

/// Resolve-undo (`REUC`) records and the conflict stages present when the
/// index was read. Writers that edit the index in place record every
/// conflict stage they removed; writers that rebuild it from trees drop it.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResolveUndo {
    pub records: Vec<resolve_undo::Record>,
    conflicts: Vec<resolve_undo::Record>,
}

impl ResolveUndo {
    pub(crate) fn is_empty(&self) -> bool {
        self.records.is_empty() && self.conflicts.is_empty()
    }

    pub(crate) fn decode(
        extensions: &[u8],
        hash: HashKind,
        entries: &[StoredEntry],
    ) -> Result<Self, Error> {
        let mut records = Vec::new();
        let mut rest = extensions;
        while !rest.is_empty() {
            let signature = read_array::<4>(&mut rest)?;
            let size = u32::from_be_bytes(read_array(&mut rest)?) as usize;
            let data = take(&mut rest, size)?;
            if signature == resolve_undo::SIGNATURE {
                for record in resolve_undo::decode(data, hash)? {
                    validate_path(&record.path)?;
                    resolve_undo::upsert(&mut records, record);
                }
            }
        }
        let mut conflicts: Vec<resolve_undo::Record> = Vec::new();
        for entry in entries.iter().filter(|entry| matches!(entry.stage, 1..=3)) {
            let slot = Some((entry.mode, entry.id.oid()));
            match conflicts.last_mut() {
                Some(record) if record.path == entry.path => {
                    record.stages[usize::from(entry.stage - 1)] = slot;
                }
                _ => {
                    let mut stages = [None; 3];
                    stages[usize::from(entry.stage - 1)] = slot;
                    conflicts.push(resolve_undo::Record {
                        path: entry.path.clone(),
                        stages,
                    });
                }
            }
        }
        Ok(Self { records, conflicts })
    }

    /// Remove the record for `path` so its stages can be restored.
    pub(crate) fn take(&mut self, path: &[u8]) -> Option<resolve_undo::Record> {
        resolve_undo::take_record(&mut self.records, path)
    }

    /// The records to publish with `next`: every conflict stage read from
    /// the old index and absent from `next` replaces that record slot.
    pub(crate) fn after<'a>(
        &self,
        next: impl IntoIterator<Item = (&'a [u8], u8)>,
    ) -> Vec<resolve_undo::Record> {
        let mut records = self.records.clone();
        if self.conflicts.is_empty() {
            return records;
        }
        let present: BTreeSet<(&[u8], u8)> = next.into_iter().collect();
        for conflict in &self.conflicts {
            let mut removed = [None; 3];
            for (stage, slot) in conflict.stages.iter().enumerate() {
                if slot.is_some() && !present.contains(&(conflict.path.as_slice(), stage as u8 + 1))
                {
                    removed[stage] = *slot;
                }
            }
            if removed.iter().all(Option::is_none) {
                continue;
            }
            let mut record = resolve_undo::take_record(&mut records, &conflict.path).unwrap_or(
                resolve_undo::Record {
                    path: conflict.path.clone(),
                    stages: [None; 3],
                },
            );
            for (slot, value) in record.stages.iter_mut().zip(removed) {
                if value.is_some() {
                    *slot = value;
                }
            }
            resolve_undo::upsert(&mut records, record);
        }
        records
    }

    /// The records to publish with kernel entries `next`.
    pub(crate) fn after_entries(&self, next: &[index::Entry<'_>]) -> Vec<resolve_undo::Record> {
        self.after(next.iter().map(|entry| (entry.path, entry.stage)))
    }
}

/// Frame records as a complete `REUC` extension, or nothing when empty.
pub(crate) fn resolve_undo_extension(
    records: &[resolve_undo::Record],
    hash: HashKind,
) -> Result<Vec<u8>, Error> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let payload = resolve_undo::encode(records, hash)?;
    let size = u32::try_from(payload.len()).map_err(|_| KernelError::Overflow)?;
    let mut bytes = resolve_undo::SIGNATURE.to_vec();
    bytes.extend_from_slice(&size.to_be_bytes());
    bytes.extend_from_slice(&payload);
    Ok(bytes)
}

/// The local index snapshot retains entries and the optional monitor token.
pub(crate) struct IndexState {
    pub entries: Vec<StoredEntry>,
    pub hash: HashKind,
    pub version: u8,
    pub modified: SystemTime,
    pub fsmonitor: Option<crate::fsmonitor::Token>,
    pub resolve_undo: ResolveUndo,
    /// Valid cache-tree node IDs from the `TREE` extension.
    pub cache_tree: Vec<ObjectId>,
}

#[derive(Clone)]
pub(crate) struct StoredEntry {
    pub path: Vec<u8>,
    pub id: ObjectId,
    pub mode: u32,
    pub stage: u8,
    pub assume_valid: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
    pub stat: Stat,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Time {
    pub secs: u32,
    pub nsecs: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Stat {
    pub ctime: Time,
    pub mtime: Time,
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

impl From<index::Entry<'_>> for StoredEntry {
    fn from(entry: index::Entry<'_>) -> Self {
        let [cs, cn, ms, mn, dev, ino, mode, uid, gid, size] = entry.stat;
        Self {
            path: entry.path.to_vec(),
            id: entry.oid.into(),
            mode,
            stage: entry.stage,
            assume_valid: entry.assume_valid,
            skip_worktree: entry.skip_worktree,
            intent_to_add: entry.intent_to_add,
            stat: Stat {
                ctime: Time {
                    secs: cs,
                    nsecs: cn,
                },
                mtime: Time {
                    secs: ms,
                    nsecs: mn,
                },
                dev,
                ino,
                uid,
                gid,
                size,
            },
        }
    }
}

impl StoredEntry {
    pub(crate) fn kernel_entry(&self) -> index::Entry<'_> {
        let stat = self.stat;
        index::Entry {
            stat: [
                stat.ctime.secs,
                stat.ctime.nsecs,
                stat.mtime.secs,
                stat.mtime.nsecs,
                stat.dev,
                stat.ino,
                self.mode,
                stat.uid,
                stat.gid,
                stat.size,
            ],
            oid: self.id.oid(),
            path: &self.path,
            stage: self.stage,
            assume_valid: self.assume_valid,
            skip_worktree: self.skip_worktree,
            intent_to_add: self.intent_to_add,
        }
    }
}

const NAME_LEN: u16 = 0x0fff;
const EXTENDED: u16 = 0x4000;
const ASSUME_VALID: u16 = 0x8000;
const SKIP_WORKTREE: u16 = 0x4000;
const INTENT_TO_ADD: u16 = 0x2000;

fn take<'a>(input: &mut &'a [u8], length: usize) -> Result<&'a [u8], KernelError> {
    let (bytes, tail) = input
        .split_at_checked(length)
        .ok_or(KernelError::Truncated)?;
    *input = tail;
    Ok(bytes)
}

fn read_array<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], KernelError> {
    take(input, N)?
        .try_into()
        .map_err(|_| KernelError::Truncated)
}

/// The kernel owns portable v2/v3 entries. Read the native-byte and
/// prefix-compressed variants here, and identify split/sparse markers even
/// when Git's sparse-directory entries fail portable validation.
fn decode_native_index(
    mut body: &[u8],
    hash: HashKind,
    version: u8,
) -> Result<(Vec<StoredEntry>, &[u8]), Error> {
    take(&mut body, 8)?;
    let count = u32::from_be_bytes(read_array(&mut body)?) as usize;
    if count > body.len() / (40 + hash.byte_len() + 3) {
        return Err(KernelError::Truncated.into());
    }
    let mut entries: Vec<StoredEntry> = Vec::new();
    for _ in 0..count {
        let before = body.len();
        let mut stat = [0; 10];
        for word in &mut stat {
            *word = u32::from_be_bytes(read_array(&mut body)?);
        }
        let oid = Oid::from_bytes(hash, take(&mut body, hash.byte_len())?)?;
        let flags = u16::from_be_bytes(read_array(&mut body)?);
        let extra = if flags & EXTENDED != 0 {
            let extra = u16::from_be_bytes(read_array(&mut body)?);
            if version == 2 || extra & !(SKIP_WORKTREE | INTENT_TO_ADD) != 0 {
                return Err(KernelError::InvalidIndexEntry.into());
            }
            extra
        } else {
            0
        };
        let mut path = if version == 4 {
            let remove = read_index_varint(&mut body)?;
            let previous = entries
                .last()
                .map_or(&[][..], |entry| entry.path.as_slice());
            let keep = previous
                .len()
                .checked_sub(remove)
                .ok_or(KernelError::InvalidIndexEntry)?;
            previous[..keep].to_vec()
        } else {
            Vec::new()
        };
        let short = flags & NAME_LEN;
        let suffix_len = if version != 4 && short != NAME_LEN {
            usize::from(short)
        } else {
            body.iter()
                .position(|&byte| byte == 0)
                .ok_or(KernelError::Truncated)?
        };
        path.extend_from_slice(take(&mut body, suffix_len)?);
        if usize::from(flags & NAME_LEN) != path.len().min(usize::from(NAME_LEN)) {
            return Err(KernelError::InvalidIndexEntry.into());
        }
        let padding = if version == 4 {
            1
        } else {
            8 - (before - body.len()) % 8
        };
        if take(&mut body, padding)?.iter().any(|&byte| byte != 0) {
            return Err(KernelError::InvalidIndexEntry.into());
        }
        let mut entry = StoredEntry::from(index::Entry {
            stat,
            oid,
            path: &[],
            stage: ((flags >> 12) & 3) as u8,
            assume_valid: flags & ASSUME_VALID != 0,
            skip_worktree: extra & SKIP_WORKTREE != 0,
            intent_to_add: extra & INTENT_TO_ADD != 0,
        });
        entry.path = path;
        entries.push(entry);
    }
    let extensions = body;
    let mut sparse = false;
    let mut split = false;
    while !body.is_empty() {
        let signature = read_array::<4>(&mut body)?;
        let size = u32::from_be_bytes(read_array(&mut body)?) as usize;
        take(&mut body, size)?;
        match &signature {
            b"link" if !split => split = true,
            b"link" => return Err(KernelError::InvalidIndexEntry.into()),
            b"sdir" if size == 0 && !sparse => sparse = true,
            b"sdir" => return Err(KernelError::InvalidIndexEntry.into()),
            _ if signature[0].is_ascii_uppercase() => {}
            _ => return Err(KernelError::UnsupportedIndexExtension.into()),
        }
    }
    if !sparse && entries.iter().any(|entry| entry.mode == 0o040000) {
        return Err(KernelError::InvalidIndexEntry.into());
    }
    if split {
        // Replacements of a split index carry empty names; the combined
        // entries are ordered and validated after merging the shared base.
        return Ok((entries, extensions));
    }
    index::validate_order(
        &entries
            .iter()
            .map(StoredEntry::kernel_entry)
            .collect::<Vec<_>>(),
    )?;
    Ok((entries, extensions))
}

fn read_index_varint(input: &mut &[u8]) -> Result<usize, KernelError> {
    let [mut byte] = read_array(input)?;
    let mut value = usize::from(byte & 127);
    while byte & 128 != 0 {
        [byte] = read_array(input)?;
        value = value
            .checked_add(1)
            .and_then(|v| v.checked_mul(128))
            .and_then(|v| v.checked_add(usize::from(byte & 127)))
            .ok_or(KernelError::Overflow)?;
    }
    Ok(value)
}

fn write_index_varint(mut value: usize, bytes: &mut Vec<u8>) {
    let mut encoded = [0; usize::BITS.div_ceil(7) as usize];
    let mut position = encoded.len() - 1;
    encoded[position] = (value & 127) as u8;
    while value >= 128 {
        value = (value >> 7) - 1;
        position -= 1;
        encoded[position] = (value & 127) as u8 | 128;
    }
    bytes.extend_from_slice(&encoded[position..]);
}

pub(crate) fn encode_native_index(
    entries: &[index::Entry<'_>],
    version: u8,
    hash: HashKind,
) -> Result<Vec<u8>, Error> {
    encode_native_index_with_sparse(entries, version, hash, false, &[])
}

/// Encode entries followed by `extra` (complete, framed optional extensions),
/// the sparse marker, and for version 4 the offset table and end marker.
pub(crate) fn encode_native_index_with_sparse(
    entries: &[index::Entry<'_>],
    version: u8,
    hash: HashKind,
    sparse: bool,
    extra: &[u8],
) -> Result<Vec<u8>, Error> {
    index::validate_order(entries)?;
    let mut bytes = b"DIRC".to_vec();
    bytes.extend_from_slice(&u32::from(version).to_be_bytes());
    let count = u32::try_from(entries.len()).map_err(|_| KernelError::Overflow)?;
    bytes.extend_from_slice(&count.to_be_bytes());
    let mut previous: &[u8] = b"";
    for entry in entries {
        index_entry_path(entry)?;
        let extended = entry.skip_worktree || entry.intent_to_add;
        if (entry.stat[6] == 0o040000 && !sparse)
            || (version == 2 && extended)
            || entry.oid.kind() != hash
        {
            return Err(KernelError::InvalidIndexEntry.into());
        }
        let start = bytes.len();
        for word in entry.stat {
            bytes.extend_from_slice(&word.to_be_bytes());
        }
        bytes.extend_from_slice(entry.oid.as_bytes());
        let mut flags =
            entry.path.len().min(usize::from(NAME_LEN)) as u16 | u16::from(entry.stage) << 12;
        if entry.assume_valid {
            flags |= ASSUME_VALID;
        }
        if extended {
            flags |= EXTENDED;
        }
        bytes.extend_from_slice(&flags.to_be_bytes());
        if extended {
            let extra = (u16::from(entry.skip_worktree) * SKIP_WORKTREE)
                | (u16::from(entry.intent_to_add) * INTENT_TO_ADD);
            bytes.extend_from_slice(&extra.to_be_bytes());
        }
        if version == 4 {
            let common = previous
                .iter()
                .zip(entry.path)
                .take_while(|(a, b)| a == b)
                .count();
            write_index_varint(previous.len() - common, &mut bytes);
            bytes.extend_from_slice(&entry.path[common..]);
            bytes.push(0);
            previous = entry.path;
        } else {
            bytes.extend_from_slice(entry.path);
            bytes.resize(bytes.len() + 8 - (bytes.len() - start) % 8, 0);
        }
    }
    let entries_end = u32::try_from(bytes.len()).map_err(|_| KernelError::Overflow)?;
    let mut headers: Vec<&[u8]> = Vec::new();
    let mut rest = extra;
    while !rest.is_empty() {
        let header = take(&mut rest, 8)?;
        let size = u32::from_be_bytes(read_array(&mut &header[4..])?) as usize;
        take(&mut rest, size)?;
        headers.push(header);
    }
    bytes.extend_from_slice(extra);
    let sparse_header = b"sdir\0\0\0\0";
    if sparse {
        bytes.extend_from_slice(sparse_header);
    }
    if version == 4 && count != 0 {
        let extension_header = b"IEOT\0\0\0\x0c";
        bytes.extend_from_slice(extension_header);
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&12u32.to_be_bytes());
        bytes.extend_from_slice(&count.to_be_bytes());
        if sparse {
            headers.push(sparse_header);
        }
        headers.push(extension_header);
        append_eoie(&mut bytes, entries_end, hash_chunks(hash, &headers)?);
    }
    Ok(bytes)
}

/// EOIE is always last and hashes only the preceding extension headers.
pub(crate) fn append_eoie(bytes: &mut Vec<u8>, entries_end: u32, digest: ObjectId) {
    bytes.extend_from_slice(b"EOIE");
    bytes.extend_from_slice(&((4 + digest.as_bytes().len()) as u32).to_be_bytes());
    bytes.extend_from_slice(&entries_end.to_be_bytes());
    bytes.extend_from_slice(digest.as_bytes());
}

/// Object names are uniformly distributed already. Mixing them again only
/// slows the lookups that a long walk repeats for every commit.
#[derive(Clone, Copy, Default)]
pub(crate) struct IdHasher(u64);

impl std::hash::Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        if let Some(word) = bytes.first_chunk::<8>() {
            self.0 ^= u64::from_ne_bytes(*word);
        } else {
            for &byte in bytes {
                self.0 = self.0.rotate_left(8) ^ u64::from(byte);
            }
        }
    }

    // The kind and the length are the same for every key of a map.
    fn write_isize(&mut self, _: isize) {}
    fn write_usize(&mut self, _: usize) {}

    fn finish(&self) -> u64 {
        self.0
    }
}

pub(crate) type IdMap<V> =
    std::collections::HashMap<ObjectId, V, std::hash::BuildHasherDefault<IdHasher>>;

pub(crate) struct InspectionObjects {
    objects: Anchor,
    packed: ReadSession<ObjectDatabase>,
    /// Loose fan-out directories (by first ID byte) absent from the first
    /// listing of `objects`, so most packed reads skip a loose lookup.
    absent_fanouts: Option<[bool; 256]>,
    /// Per-shard negative-lookup Bloom filters populated lazily on first
    /// loose miss in an existing shard.
    loose_blooms: Option<LooseShardBloomCache>,
}

impl InspectionObjects {
    pub(crate) fn new(repo: &Repository, common: &Anchor) -> Result<Self, Error> {
        // Inspection probes scattered trees and commits. General ODB sessions
        // retain wide windows for repeated reads of large objects.
        let mut packed = ReadSession::new(repo.inner.object_database()?);
        packed.inspection = true;
        Ok(Self {
            objects: common.sub(b"objects")?,
            packed,
            absent_fanouts: None,
            loose_blooms: None,
        })
    }

    pub(crate) fn peel_tags(
        &mut self,
        id: ObjectId,
    ) -> Result<(crate::store::Oid, crate::store::odb::Object), Error> {
        Ok(self.packed.peel(id.oid(), None)?)
    }

    pub(crate) fn commit_ids(
        &mut self,
        repo: &Repository,
        revisions: &[&crate::BStr],
    ) -> Result<Vec<ObjectId>, Error> {
        repo.commit_ids_with(revisions, &mut self.packed)
    }

    pub(crate) fn head_commit(&mut self, repo: &Repository) -> Result<ObjectId, Error> {
        let refs = repo.inner.head_view()?;
        Ok(repo
            .resolve_commit_with_refs(crate::BStr::new(b"HEAD"), &refs, &mut self.packed)?
            .into())
    }

    #[cfg(unix)]
    pub(crate) fn history_reader(&self) -> Option<Self> {
        Some(Self {
            objects: self.objects.clone(),
            packed: self.packed.history_reader()?,
            absent_fanouts: self.absent_fanouts,
            loose_blooms: None,
        })
    }

    pub(crate) fn expect_long_walk(&mut self) {
        self.packed.expect_long_walk();
    }

    #[cfg(unix)]
    pub(crate) fn set_delta_cache_limit(&mut self, max_bytes: usize) {
        self.packed.set_delta_cache_limit(max_bytes);
    }

    #[cfg(unix)]
    pub(crate) fn prepare_parallel_reads(&mut self, expected_lookups: usize) {
        self.packed.prepare_parallel_reads(expected_lookups);
    }

    /// Resolve a revision through the same object reader that will walk
    /// its tree. Index stages and revision:path use the full path resolver.
    pub(crate) fn resolve_revision(
        &mut self,
        repo: &Repository,
        revision: &crate::BStr,
    ) -> Result<ObjectId, Error> {
        let bytes: &[u8] = revision.as_ref();
        if bytes.contains(&b':') {
            return repo.resolve(revision);
        }
        Ok(repo.inner.resolve_with(bytes, &mut self.packed)?.into())
    }

    /// Whether `id`'s fan-out directory was absent when first listed. An
    /// unreadable listing marks nothing absent.
    fn fanout_absent(&mut self, id: &ObjectId) -> bool {
        let objects = &self.objects;
        let absent = self.absent_fanouts.get_or_insert_with(|| {
            let mut absent = [true; 256];
            match objects.read_dir_types(b"") {
                Ok(listing) => {
                    for (name, _) in listing {
                        if let [high, low] = name[..]
                            && let (Some(high), Some(low)) = (hex_value(high), hex_value(low))
                        {
                            absent[usize::from(high << 4 | low)] = false;
                        }
                    }
                }
                Err(_) => absent = [false; 256],
            }
            absent
        });
        id.as_bytes()
            .first()
            .is_some_and(|&byte| absent[usize::from(byte)])
    }

    pub(crate) fn prefetch(
        &mut self,
        ids: impl IntoIterator<Item = ObjectId>,
    ) -> Result<(), Error> {
        if !self.packed.database().has_promisor() {
            return Ok(());
        }
        let ids = ids
            .into_iter()
            .filter(|id| !id.is_empty_tree())
            .map(|id| self.packed.replacement_oid(id.oid()))
            .collect::<Result<Vec<_>, _>>()?;
        self.packed.prefetch(ids)?;
        self.absent_fanouts = None;
        self.loose_blooms = None;
        Ok(())
    }

    pub(crate) fn peel_commit(
        &mut self,
        mut id: ObjectId,
        kind: HashKind,
    ) -> Result<(ObjectId, Vec<u8>), Error> {
        for _ in 0..64 {
            let (actual, data) = self.read(id)?;
            match actual {
                ObjectKind::Commit => return Ok((id, data)),
                ObjectKind::Tag => id = object_link(&data, b"object ", kind)?,
                actual => {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual,
                    });
                }
            }
        }
        Err(Error::PeelLimit)
    }

    pub(crate) fn peel_tree(
        &mut self,
        mut id: ObjectId,
        kind: HashKind,
    ) -> Result<(ObjectId, Vec<u8>), Error> {
        for _ in 0..64 {
            let (actual, data) = self.read(id)?;
            match actual {
                ObjectKind::Tree => return Ok((id, data)),
                ObjectKind::Commit => id = object_link(&data, b"tree ", kind)?,
                ObjectKind::Tag => id = object_link(&data, b"object ", kind)?,
                actual => {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual,
                    });
                }
            }
        }
        Err(Error::PeelLimit)
    }

    /// Whether the object is stored locally, without a promisor fetch.
    pub(crate) fn contains_local(&mut self, id: ObjectId) -> Result<bool, Error> {
        if id.is_empty_tree() {
            return Ok(true);
        }
        Ok(self.packed.contains_local(id.oid())?)
    }

    pub(crate) fn positional_record(&mut self, id: ObjectId) -> Result<bool, Error> {
        Ok(self.packed.positional_record(id.oid())?)
    }

    /// Storage bytes of the object named `id` (no replacement), or `None`.
    pub(crate) fn disk_size(&mut self, id: ObjectId) -> Result<Option<u64>, Error> {
        Ok(self.packed.disk_size(id.oid())?)
    }

    /// Peel a commit or tag to the ID of its tree without reading the tree.
    pub(crate) fn tree_id(&mut self, mut id: ObjectId, kind: HashKind) -> Result<ObjectId, Error> {
        for _ in 0..64 {
            let (actual, data) = self.read(id)?;
            match actual {
                ObjectKind::Tree => return Ok(id),
                ObjectKind::Commit => return object_link(&data, b"tree ", kind),
                ObjectKind::Tag => id = object_link(&data, b"object ", kind)?,
                actual => {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual,
                    });
                }
            }
        }
        Err(Error::PeelLimit)
    }

    /// Whether a replacement object stands in for `id` in this read session.
    pub(crate) fn is_replaced(&mut self, id: ObjectId) -> Result<bool, Error> {
        Ok(self.packed.replacement_oid(id.oid())? != id.oid())
    }

    pub(crate) fn has_replacements(&self) -> bool {
        self.packed.database().has_replacements()
    }

    /// Batch unconditional metadata requests for ref and tree listings.
    pub(crate) fn batch_headers(
        &mut self,
        ids: &[ObjectId],
        headers: &mut IdMap<(ObjectKind, u64)>,
    ) -> Result<(), Error> {
        if ids.len() < 32 || !self.packed.database().parallel_headers() {
            for &id in ids {
                headers.insert(id, self.header(id)?);
            }
            return Ok(());
        }
        // Share one catalog across the whole listing. The batch resolver
        // groups by pack and offset before splitting work among readers.
        for (&id, header) in ids.iter().zip(self.batch_headers_optional(ids)?) {
            headers.insert(id, header.ok_or(Error::MissingObject(id))?);
        }
        Ok(())
    }

    pub(crate) fn header(&mut self, id: ObjectId) -> Result<(ObjectKind, u64), Error> {
        if id.is_empty_tree() {
            return Ok((ObjectKind::Tree, 0));
        }
        let (kind, size) = self.packed.read_header(id.oid())?;
        Ok((kind.into(), size))
    }

    /// Resolve headers for a batch of exact `ObjectId`s, returning `None` for
    /// missing objects while preserving exact request order.
    pub(crate) fn batch_headers_optional(
        &mut self,
        ids: &[ObjectId],
    ) -> Result<Vec<Option<(ObjectKind, u64)>>, Error> {
        let mut out = vec![None; ids.len()];
        let mut query_oids = Vec::with_capacity(ids.len());
        let mut query_indices = Vec::with_capacity(ids.len());
        for (i, &id) in ids.iter().enumerate() {
            if id.is_empty_tree() {
                out[i] = Some((ObjectKind::Tree, 0));
            } else {
                query_oids.push(id.oid());
                query_indices.push(i);
            }
        }
        if !query_oids.is_empty() {
            let resolved = self.packed.read_headers_batch(&query_oids)?;
            for (idx, hdr) in query_indices.into_iter().zip(resolved) {
                if let Some((kind, size)) = hdr {
                    out[idx] = Some((kind.into(), size));
                }
            }
        }
        Ok(out)
    }

    /// Pre-locate packed objects in sorted/parallel `.idx` order and stream
    /// each object one at a time in original request order to `visit`.
    pub(crate) fn batch_read_exact<E: From<Error>>(
        &mut self,
        ids: &[ObjectId],
        mut visit: impl FnMut(usize, ObjectId, Option<(ObjectKind, Vec<u8>)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let raw_oids: Vec<crate::store::Oid> = ids.iter().map(|id| id.oid()).collect();
        let located = self
            .packed
            .batch_locate_packed_for_read(&raw_oids)
            .map_err(Error::from)?;
        for (i, (&id, loc)) in ids.iter().zip(located).enumerate() {
            if id.is_empty_tree() {
                visit(i, id, Some((ObjectKind::Tree, Vec::new())))?;
                continue;
            }
            if let Some((slot, entry)) = loc {
                match self.packed.read_located_packed(id.oid(), slot, entry) {
                    Ok(obj) => {
                        let kind: ObjectKind = obj.kind.into();
                        if kind == ObjectKind::Tree {
                            crate::status::record_tree_read();
                        }
                        visit(i, id, Some((kind, obj.data)))?;
                    }
                    Err(crate::store::Error::MissingObject(_)) => visit(i, id, None)?,
                    Err(err) => return Err(Error::from(err).into()),
                }
            } else {
                match self.read(id) {
                    Ok(obj) => visit(i, id, Some(obj))?,
                    Err(Error::MissingObject(_)) => visit(i, id, None)?,
                    Err(err) => return Err(err.into()),
                }
            }
        }
        Ok(())
    }

    /// A size hint for overlapping a substantial loose read with the other
    /// side of a diff. The worker still opens and verifies the object normally.
    pub(crate) fn large_loose(&mut self, id: ObjectId) -> Option<Anchor> {
        if self.fanout_absent(&id)
            || self
                .loose_blooms
                .as_ref()
                .is_some_and(|b| !b.may_contain(id.oid()))
            || self.is_replaced(id).ok()?
        {
            return None;
        }
        let path = crate::write::object::loose_rel(&id).ok()?;
        let meta = self.objects.lstat(&path).ok()??;
        (meta.len >= 512 * 1024).then(|| self.objects.clone())
    }

    pub(crate) fn read(&mut self, id: ObjectId) -> Result<(ObjectKind, Vec<u8>), Error> {
        let result = self.read_object(id)?;
        if result.0 == ObjectKind::Tree {
            crate::status::record_tree_read();
        }
        Ok(result)
    }

    /// Visit each of `ids` once, all of which must name commits, until
    /// `visit` answers `false`. Those packed together are read together.
    pub(crate) fn visit_commits(
        &mut self,
        ids: &[crate::store::Oid],
        mut visit: impl FnMut(crate::store::Oid, &[u8]) -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let mut wanted: std::collections::BTreeSet<_> = ids.iter().copied().collect();
        // A packed run can also encounter a requested commit after the
        // initial lookup. Exclude every possible loose or replaced object
        // from the entire run and use ordinary lookup for those IDs.
        let mut individual = Vec::new();
        for &id in &wanted {
            if self.has_replacements() || self.may_have_loose(id.into()) {
                individual.push(id);
            }
        }
        for id in &individual {
            wanted.remove(id);
        }
        let mut failed = None;
        let together =
            self.packed
                .read_packed_commits(&mut wanted, ids.iter().copied(), |id, data| {
                    match visit(id, data) {
                        Ok(more) => Ok(more),
                        Err(error) => {
                            failed = Some(error);
                            Ok(false)
                        }
                    }
                })?;
        if let Some(error) = failed {
            return Err(error);
        }
        if !together {
            return Ok(false);
        }
        wanted.extend(individual);
        for &id in ids {
            if wanted.remove(&id) {
                let (kind, data) = self.read(id.into())?;
                if kind != ObjectKind::Commit || !visit(id, &data)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn may_have_loose(&mut self, id: ObjectId) -> bool {
        !self.fanout_absent(&id)
            && self
                .loose_blooms
                .as_ref()
                .is_none_or(|blooms| blooms.may_contain(id.oid()))
    }

    fn read_object(&mut self, id: ObjectId) -> Result<(ObjectKind, Vec<u8>), Error> {
        if id.is_empty_tree() {
            return Ok((ObjectKind::Tree, Vec::new()));
        }
        let id = ObjectId::from(self.packed.replacement_oid(id.oid())?);
        let check_loose = self.may_have_loose(id);
        if check_loose {
            crate::store::odb::bump_loose_probe();
            if let Some(loose) = crate::write::read_inspection_loose(&self.objects, &id)? {
                crate::store::bump_inspection_object_read(loose.0.kernel());
                return Ok(loose);
            }
            self.loose_blooms
                .get_or_insert_with(LooseShardBloomCache::new)
                .populate_on_miss(&self.objects, id.oid());
        }
        crate::write::failpoint("inspect.before-pack-read")?;
        match self.packed.read_packed(id.oid()) {
            Ok(object) => {
                crate::store::bump_inspection_object_read(object.kind);
                Ok((object.kind.into(), object.data))
            }
            // The listing or shard Bloom may predate a concurrent loose write:
            // look again before reporting the packed failure.
            Err(error) if !check_loose => {
                crate::store::odb::bump_loose_probe();
                match crate::write::read_inspection_loose(&self.objects, &id)? {
                    Some(loose) => {
                        if let Some(absent) = &mut self.absent_fanouts
                            && let Some(&first) = id.as_bytes().first()
                        {
                            absent[usize::from(first)] = false;
                        }
                        if let Some(blooms) = &mut self.loose_blooms {
                            blooms.record_present(id.oid());
                        }
                        crate::store::bump_inspection_object_read(loose.0.kernel());
                        Ok(loose)
                    }
                    None => Err(error.into()),
                }
            }
            Err(error) => Err(error.into()),
        }
    }
}

/// A file and its child can coexist in different conflict stages only.
pub(crate) fn validate_index_paths<'a>(
    entries: impl Iterator<Item = &'a StoredEntry>,
) -> Result<(), Error> {
    let mut rows = Vec::with_capacity(entries.size_hint().0);
    for entry in entries {
        let kernel_entry = entry.kernel_entry();
        rows.push((index_entry_path(&kernel_entry)?, entry.stage));
    }
    if rows.windows(2).all(|pair| pair[0] < pair[1]) {
        validate_sorted_index_paths(&rows)
    } else {
        validate_unsorted_index_paths(&rows)
    }
}

fn validate_unsorted_index_paths(rows: &[(&[u8], u8)]) -> Result<(), Error> {
    let mut paths = HashMap::<&[u8], u8>::with_capacity(rows.len());
    for &(path, stage) in rows {
        let stages = paths.entry(path).or_default();
        let stage = 1 << stage;
        if *stages & stage != 0 || (*stages != 0 && (*stages | stage) & 1 != 0) {
            return Err(KernelError::InvalidIndexOrder.into());
        }
        *stages |= stage;
    }
    for (path, stages) in &paths {
        for (offset, byte) in path.iter().enumerate() {
            if *byte == b'/'
                && let Some(parent) = paths.get(&path[..offset])
                && (stages & parent != 0 || (stages | parent) & 1 != 0)
            {
                return Err(store_corrupt(
                    "Index contains a file/directory conflict in one stage",
                ));
            }
        }
    }
    Ok(())
}

/// `validate_index_paths` for rows strictly ascending by (path, stage), in
/// linear time. Rows sharing a path are adjacent, and every byte prefix of a
/// path forms a contiguous run before it, so a stack of the prefix chain holds
/// every parent directory present in the index.
fn validate_sorted_index_paths(rows: &[(&[u8], u8)]) -> Result<(), Error> {
    validate_sorted_rows(rows.iter().copied())
}

/// The streaming form of `validate_sorted_index_paths`: `rows` must be
/// strictly ascending by (path, stage). Holds only the current prefix chain.
pub(crate) fn validate_sorted_rows<'a>(
    rows: impl IntoIterator<Item = (&'a [u8], u8)>,
) -> Result<(), Error> {
    fn close<'a>(
        chain: &mut Vec<(&'a [u8], u8)>,
        (path, stages): (&'a [u8], u8),
    ) -> Result<(), Error> {
        while chain
            .last()
            .is_some_and(|(prefix, _)| !path.starts_with(prefix))
        {
            chain.pop();
        }
        for &(parent, parent_stages) in chain.iter() {
            if path.get(parent.len()) == Some(&b'/')
                && (stages & parent_stages != 0 || (stages | parent_stages) & 1 != 0)
            {
                return Err(store_corrupt(
                    "Index contains a file/directory conflict in one stage",
                ));
            }
        }
        chain.push((path, stages));
        Ok(())
    }
    // Every group is checked for stage reuse before any file/directory
    // conflict is reported, as the general validation does.
    let mut chain: Vec<(&[u8], u8)> = Vec::new();
    let mut deferred: Option<Error> = None;
    let mut current: Option<(&[u8], u8)> = None;
    for (path, stage) in rows {
        let stage = 1 << stage;
        match &mut current {
            Some((last, stages)) if *last == path => {
                // Ascending stages cannot repeat; stage zero must stand alone.
                if (*stages | stage) & 1 != 0 {
                    return Err(KernelError::InvalidIndexOrder.into());
                }
                *stages |= stage;
            }
            _ => {
                if let Some(group) = current.replace((path, stage))
                    && deferred.is_none()
                    && let Err(error) = close(&mut chain, group)
                {
                    deferred = Some(error);
                }
            }
        }
    }
    if let Some(group) = current
        && deferred.is_none()
    {
        close(&mut chain, group)?;
    }
    deferred.map_or(Ok(()), Err)
}

fn index_entry_path<'a>(entry: &index::Entry<'a>) -> Result<&'a [u8], Error> {
    let path = match entry.stat[6] {
        0o100644 | 0o100755 | 0o120000 | 0o160000 => entry.path,
        0o040000
            if entry.stage == 0
                && entry.skip_worktree
                && !entry.intent_to_add
                && !entry.assume_valid =>
        {
            entry
                .path
                .strip_suffix(b"/")
                .ok_or(KernelError::InvalidIndexEntry)?
        }
        _ => return Err(KernelError::InvalidIndexEntry.into()),
    };
    validate_path(path)?;
    Ok(path)
}

pub(crate) fn expand_sparse_index(
    mut index: IndexState,
    db: &ObjectDatabase,
) -> Result<IndexState, Error> {
    const MAX_EXPANDED_ENTRIES: usize = 1_000_000;
    const MAX_EXPANDED_PATH_BYTES: usize = 128 * 1024 * 1024;

    let mut objects = ReadSession::new(db);
    let mut expanded = Vec::new();
    let mut path_bytes: usize = 0;
    for entry in std::mem::take(&mut index.entries) {
        if entry.mode != 0o040000 {
            expanded.push(entry);
            continue;
        }
        let mut pending = vec![(entry.path, entry.id.oid())];
        while let Some((directory, id)) = pending.pop() {
            let object = objects.read(id)?;
            if object.kind != rgit_kernel::oid::ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual: object.kind.into(),
                });
            }
            for row in decode_tree(&object.data, index.hash)? {
                let name_len = directory.len().saturating_add(row.name.len());
                path_bytes = path_bytes.saturating_add(name_len);
                if name_len > 4096
                    || path_bytes > MAX_EXPANDED_PATH_BYTES
                    || expanded.len() >= MAX_EXPANDED_ENTRIES
                {
                    return Err(crate::store::Error::Limit("expanded sparse index").into());
                }
                let path = [directory.as_slice(), row.name].concat();
                if row.mode == tree::TreeMode::Tree {
                    pending.push(([path.as_slice(), b"/"].concat(), row.oid));
                } else {
                    expanded.push(StoredEntry {
                        path,
                        id: row.oid.into(),
                        mode: tree_mode_bits(row.mode),
                        stage: 0,
                        assume_valid: false,
                        skip_worktree: true,
                        intent_to_add: false,
                        stat: Stat::default(),
                    });
                }
            }
        }
    }
    expanded.sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
    validate_index_paths(expanded.iter())?;
    index.entries = expanded;
    // Entry positions describe the stored sparse rows.
    if let Some(token) = index.fsmonitor.as_mut() {
        token.forget_entry_flags();
    }
    Ok(index)
}

pub(crate) fn entries(index: &IndexState) -> Vec<IndexEntry> {
    index
        .entries
        .iter()
        .map(|entry| IndexEntry {
            path: entry.path.clone(),
            mode: entry.mode,
            id: entry.id,
            stage: entry.stage.into(),
            assume_unchanged: entry.assume_valid,
            skip_worktree: entry.skip_worktree,
            intent_to_add: entry.intent_to_add,
        })
        .collect()
}

pub(crate) fn store_corrupt(message: &'static str) -> Error {
    Error::Other(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message,
    )))
}

pub(crate) fn object_link(data: &[u8], prefix: &[u8], hash: HashKind) -> Result<ObjectId, Error> {
    object_link_line(
        data.split(|&b| b == b'\n').next().unwrap_or_default(),
        prefix,
        hash,
    )
}

pub(crate) fn object_link_line(
    line: &[u8],
    prefix: &[u8],
    hash: HashKind,
) -> Result<ObjectId, Error> {
    let hex = line
        .strip_prefix(prefix)
        .ok_or_else(|| store_corrupt("Malformed object header"))?;
    let id = ObjectId::from_hex(hex)?;
    if id.kind() != hash {
        return Err(KernelError::InvalidOid.into());
    }
    Ok(id)
}

/// Validate repository path structure without applying native filename rules.
pub(crate) fn validate_git_path(path: &[u8]) -> Result<(), Error> {
    if rgit_kernel::path::validate_path(path).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    if path.split(|&byte| byte == b'/').all(valid_unix_component) {
        return Ok(());
    }
    Err(Error::InvalidPath(path.to_vec()))
}

pub(crate) fn validate_path(path: &[u8]) -> Result<(), Error> {
    validate_git_path(path)?;
    // Windows device names and pathname characters are a platform
    // capability check beyond the kernel's portable .git-alias policy.
    #[cfg(windows)]
    if !path.split(|&byte| byte == b'/').all(windows_component_ok) {
        return Err(Error::InvalidPath(path.to_vec()));
    }
    Ok(())
}

/// Whether one path component passes `validate_path`. That check applies
/// its rules per component, so a path is valid exactly when every component
/// separated by `/` passes this.
pub(crate) fn native_component_ok(component: &[u8]) -> bool {
    let valid = rgit_kernel::path::validate_component(component).is_ok();
    #[cfg(unix)]
    let valid = valid || valid_unix_component(component);
    #[cfg(windows)]
    let valid = valid && windows_component_ok(component);
    valid
}

#[cfg(windows)]
fn windows_component_ok(component: &[u8]) -> bool {
    let stem = component
        .split(|&byte| byte == b'.')
        .next()
        .unwrap_or_default()
        .trim_ascii_end();
    let device = [
        b"CON".as_slice(),
        b"PRN",
        b"AUX",
        b"NUL",
        b"CONIN$",
        b"CONOUT$",
    ]
    .iter()
    .any(|name| stem.eq_ignore_ascii_case(name))
        || stem.get(..3).is_some_and(|prefix| {
            prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT")
        }) && matches!(
            &stem[3..],
            [b'1'..=b'9'] | b"\xc2\xb9" | b"\xc2\xb2" | b"\xc2\xb3"
        );
    !device
        && !component
            .iter()
            .any(|&byte| byte < 32 || b"<>\"|?*".contains(&byte))
}

/// Backslash, colon and trailing dots/spaces are literal bytes for descriptor
/// operations on Unix. Recheck a portable spelling so this exception does not
/// admit Git-directory aliases, traversal, NUL, or empty components.
#[cfg(unix)]
fn valid_unix_component(component: &[u8]) -> bool {
    if rgit_kernel::path::validate_component(component).is_ok() {
        return true;
    }
    let end = component
        .iter()
        .rposition(|&byte| !matches!(byte, b'.' | b' '));
    let stem = &component[..end.map_or(0, |position| position + 1)];
    if stem.is_empty() {
        // A name consisting solely of dots/spaces is literal on Unix, except
        // for the two special directory entries.
        return !matches!(component, b"" | b"." | b"..");
    }
    let portable: Vec<_> = stem
        .iter()
        .map(|&byte| {
            if matches!(byte, b'\\' | b':') {
                b'_'
            } else {
                byte
            }
        })
        .collect();
    rgit_kernel::path::validate_component(&portable).is_ok()
}

#[cfg(unix)]
#[test]
fn historic_modes_in_unix_only_tree_names() -> Result<(), Error> {
    for kind in [HashKind::Sha1, HashKind::Sha256] {
        let mut bytes = b"100664 a:b\0".to_vec();
        bytes.extend_from_slice(&[1; 32][..kind.byte_len()]);
        let entries = decode_tree(&bytes, kind)?;
        assert_eq!(entries[0].mode, tree::TreeMode::File);
        assert_eq!(entries[0].name, b"a:b");
        let mut audit = tree::ModeAudit::default();
        assert_eq!(
            decode_tree_entries(&bytes, kind, Some(&mut audit))?,
            entries
        );
        assert!(audit.legacy_664 && !audit.bad_mode && !audit.zero_padded);
        bytes.insert(0, b'0');
        assert_eq!(decode_tree(&bytes, kind)?[0].mode, tree::TreeMode::File);
        decode_tree_entries(&bytes, kind, Some(&mut audit))?;
        assert!(audit.zero_padded);
    }
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static DECODED_TREE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Historic writers included leading zeroes and extra permission bits.
/// Interpret only the file type and owner execute bit. Keep this separate
/// from ModeAudit, which also follows edges through unsupported file types.
pub(crate) fn read_tree_mode(raw: &[u8]) -> Result<tree::TreeMode, KernelError> {
    if let Ok(mode) = tree::TreeMode::parse(raw) {
        return Ok(mode);
    }
    let mut mode = 0u32;
    for &digit in raw {
        if !matches!(digit, b'0'..=b'7') || mode > 0o17777 {
            return Err(KernelError::InvalidTreeMode);
        }
        mode = mode * 8 + u32::from(digit - b'0');
    }
    match mode & 0o170000 {
        0o040000 => Ok(tree::TreeMode::Tree),
        0o100000 if mode & 0o100 != 0 => Ok(tree::TreeMode::Executable),
        0o100000 => Ok(tree::TreeMode::File),
        0o120000 => Ok(tree::TreeMode::Symlink),
        0o160000 => Ok(tree::TreeMode::Gitlink),
        _ => Err(KernelError::InvalidTreeMode),
    }
}

fn native_tree_entry<'a>(
    rest: &mut &'a [u8],
    kind: HashKind,
    audit: Option<&mut tree::ModeAudit>,
) -> Result<tree::TreeEntry<'a>, Error> {
    let space = rest
        .iter()
        .position(|&byte| byte == b' ')
        .ok_or(KernelError::InvalidTreeMode)?;
    let raw = take(rest, space)?;
    let mode = match audit {
        Some(checks) => checks.inspect(raw)?,
        None => read_tree_mode(raw)?,
    };
    take(rest, 1)?;
    let nul = rest
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(KernelError::Truncated)?;
    let name = take(rest, nul)?;
    #[cfg(unix)]
    if !valid_unix_component(name) {
        return Err(Error::InvalidPath(name.to_vec()));
    }
    #[cfg(not(unix))]
    rgit_kernel::path::validate_component(name)?;
    take(rest, 1)?;
    let oid = Oid::from_bytes(kind, take(rest, kind.byte_len())?)?;
    Ok(tree::TreeEntry { mode, name, oid })
}

pub(crate) fn next_tree_entry<'a>(
    rest: &mut &'a [u8],
    kind: HashKind,
) -> Result<tree::TreeEntry<'a>, Error> {
    next_tree_entry_with_audit(rest, kind, None)
}

fn next_tree_entry_with_audit<'a>(
    rest: &mut &'a [u8],
    kind: HashKind,
    mut audit: Option<&mut tree::ModeAudit>,
) -> Result<tree::TreeEntry<'a>, Error> {
    let result = match &mut audit {
        Some(checks) => checks.parse_entry(rest, kind),
        None => tree::parse_entry(rest, kind),
    };
    match result {
        Ok((entry, tail)) => {
            *rest = tail;
            Ok(entry)
        }
        #[cfg(unix)]
        Err(KernelError::InvalidPath) => native_tree_entry(rest, kind, audit),
        Err(KernelError::InvalidTreeMode) if audit.is_none() => native_tree_entry(rest, kind, None),
        Err(err) => Err(err.into()),
    }
}

/// Use the same name and order checks for fsck and native Unix names.
pub(crate) fn decode_tree_entries<'a>(
    mut rest: &'a [u8],
    kind: HashKind,
    mut audit: Option<&mut tree::ModeAudit>,
) -> Result<Vec<tree::TreeEntry<'a>>, Error> {
    let mut entries = Vec::new();
    while !rest.is_empty() {
        let entry = next_tree_entry_with_audit(&mut rest, kind, audit.as_deref_mut())?;
        entries
            .try_reserve(1)
            .map_err(|_| KernelError::Allocation)?;
        entries.push(entry);
    }
    tree::validate_order(&entries)?;
    Ok(entries)
}

pub(crate) fn decode_tree(data: &[u8], kind: HashKind) -> Result<Vec<tree::TreeEntry<'_>>, Error> {
    let entries = match tree::decode(data, kind) {
        Ok(entries) => entries,
        #[cfg(unix)]
        Err(KernelError::InvalidPath) => decode_tree_entries(data, kind, None)?,
        Err(KernelError::InvalidTreeMode) => decode_tree_entries(data, kind, None)?,
        Err(error) => return Err(error.into()),
    };
    #[cfg(test)]
    DECODED_TREE_ROWS.set(DECODED_TREE_ROWS.get() + entries.len());
    Ok(entries)
}

pub(crate) fn encode_tree(
    entries: &[tree::TreeEntry<'_>],
    hash: HashKind,
) -> Result<Vec<u8>, Error> {
    match tree::encode(entries, hash) {
        Ok(bytes) => Ok(bytes),
        #[cfg(unix)]
        Err(KernelError::InvalidPath) => {
            use std::io::Write;
            let mut bytes = Vec::new();
            let mut names = BTreeSet::new();
            for (i, entry) in entries.iter().enumerate() {
                if !valid_unix_component(entry.name) {
                    return Err(Error::InvalidPath(entry.name.to_vec()));
                }
                if entry.oid.kind() != hash || entry.oid.as_bytes().iter().all(|&b| b == 0) {
                    return Err(KernelError::InvalidOid.into());
                }
                if !names.insert(entry.name)
                    || (i > 0 && tree::compare(&entries[i - 1], entry).is_ge())
                {
                    return Err(KernelError::InvalidTreeOrder.into());
                }
                write!(bytes, "{:o} ", tree_mode_bits(entry.mode))?;
                bytes.extend_from_slice(entry.name);
                bytes.push(0);
                bytes.extend_from_slice(entry.oid.as_bytes());
            }
            Ok(bytes)
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn tree_mode(mode: u32) -> Result<tree::TreeMode, Error> {
    match mode {
        0o040000 => Ok(tree::TreeMode::Tree),
        0o100644 => Ok(tree::TreeMode::File),
        0o100755 => Ok(tree::TreeMode::Executable),
        0o120000 => Ok(tree::TreeMode::Symlink),
        0o160000 => Ok(tree::TreeMode::Gitlink),
        _ => Err(KernelError::InvalidTreeMode.into()),
    }
}

pub(crate) fn hash_bytes(hash: HashKind, data: &[u8]) -> Result<ObjectId, Error> {
    hash_chunks(hash, &[data])
}

pub(crate) fn hash_chunks(hash: HashKind, chunks: &[&[u8]]) -> Result<ObjectId, Error> {
    match hash {
        HashKind::Sha1 => {
            let mut hasher = sha1dc::Hasher::new();
            for chunk in chunks {
                hasher.update(chunk);
            }
            let digest = hasher
                .finalize()
                .map_err(|_| crate::store::Error::Collision)?;
            Ok(ObjectId::Sha1(*digest.as_bytes()))
        }
        HashKind::Sha256 => {
            let mut hasher = Sha256::new();
            for chunk in chunks {
                hasher.update(chunk);
            }
            Ok(ObjectId::Sha256(hasher.finalize().into()))
        }
    }
}

pub(crate) fn tree_mode_bits(mode: tree::TreeMode) -> u32 {
    match mode {
        tree::TreeMode::Tree => 0o040000,
        tree::TreeMode::File => 0o100644,
        tree::TreeMode::Executable => 0o100755,
        tree::TreeMode::Symlink => 0o120000,
        tree::TreeMode::Gitlink => 0o160000,
    }
}

#[cfg(test)]
mod native_index_tests {
    use super::*;

    #[test]
    fn v4_checks_prefix_removal_and_extension_envelopes() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let oid = hash_bytes(hash, b"entry")?.oid();
            let mut stat = [0; 10];
            stat[6] = 0o100644;
            let name = format!("{}/é file.txt", "a".repeat(140));
            let entries = [1, 2, 3].map(|stage| index::Entry {
                stat,
                oid,
                path: name.as_bytes(),
                stage,
                assume_valid: false,
                skip_worktree: false,
                intent_to_add: false,
            });
            let body = encode_native_index(&entries, 4, hash)?;
            let decode = |mut data: Vec<u8>| {
                let checksum = hash_bytes(hash, &data)?;
                data.extend_from_slice(checksum.as_slice());
                decode_index(&data, hash, SystemTime::UNIX_EPOCH, None)
            };
            let decoded = decode(body.clone())?;
            assert_eq!(decoded.entries.len(), 3);
            for (entry, stage) in decoded.entries.iter().zip(1..=3) {
                assert_eq!(entry.path, name.as_bytes());
                assert_eq!(entry.stage, stage);
            }
            let mut bad_prefix = body.clone();
            bad_prefix[12 + 40 + hash.byte_len() + 2] = 1;
            assert!(decode(bad_prefix).is_err());

            let eoie = body.len() - (12 + hash.byte_len());
            let ieot = eoie - 20;
            assert_eq!(&body[ieot..ieot + 4], b"IEOT");
            assert_eq!(&body[eoie..eoie + 4], b"EOIE");
            for offset in [ieot, eoie] {
                let mut bad_len = body.clone();
                bad_len[offset + 4..offset + 8].copy_from_slice(&u32::MAX.to_be_bytes());
                assert!(decode(bad_len).is_err(), "{hash:?} extension at {offset}");
            }
        }
        Ok(())
    }

    #[test]
    fn resolve_undo_extension_survives_every_index_version() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let oid = hash_bytes(hash, b"entry")?.oid();
            let mut stat = [0; 10];
            stat[6] = 0o100644;
            let entries = [index::Entry {
                stat,
                oid,
                path: b"resolved",
                stage: 0,
                assume_valid: false,
                skip_worktree: false,
                intent_to_add: false,
            }];
            let records = vec![resolve_undo::Record {
                path: b"resolved".to_vec(),
                stages: [None, Some((0o100644, oid)), Some((0o100755, oid))],
            }];
            let extra = resolve_undo_extension(&records, hash)?;
            for version in [2, 3, 4] {
                let mut data =
                    encode_native_index_with_sparse(&entries, version, hash, false, &extra)?;
                if version == 4 {
                    // The end-of-index marker hashes the REUC and IEOT headers.
                    let eoie = data.len() - (12 + hash.byte_len());
                    let reuc = data
                        .windows(4)
                        .position(|window| window == b"REUC")
                        .ok_or(KernelError::Truncated)?;
                    let ieot = eoie - 20;
                    let expected =
                        hash_chunks(hash, &[&data[reuc..reuc + 8], &data[ieot..ieot + 8]])?;
                    assert_eq!(&data[eoie + 12..], expected.as_slice());
                }
                data.extend_from_slice(hash_bytes(hash, &data)?.as_slice());
                let decoded = decode_index(&data, hash, SystemTime::UNIX_EPOCH, None)?;
                assert_eq!(decoded.resolve_undo.records, records, "v{version}");
                // An in-place edit keeps the record; the conflict snapshot is empty.
                let kept = decoded.resolve_undo.after_entries(&entries);
                assert_eq!(kept, records);
            }
            // Removing conflict stages records exactly the removed slots.
            let conflict: Vec<_> = [1u8, 3]
                .map(|stage| index::Entry {
                    stage,
                    ..entries[0]
                })
                .into_iter()
                .collect();
            let mut data = encode_native_index(&conflict, 2, hash)?;
            data.extend_from_slice(hash_bytes(hash, &data)?.as_slice());
            let decoded = decode_index(&data, hash, SystemTime::UNIX_EPOCH, None)?;
            let after = decoded.resolve_undo.after_entries(&entries);
            assert_eq!(
                after,
                vec![resolve_undo::Record {
                    path: b"resolved".to_vec(),
                    stages: [Some((0o100644, oid)), None, Some((0o100644, oid))],
                }]
            );
            let mut malformed = encode_native_index_with_sparse(
                &entries,
                2,
                hash,
                false,
                b"REUC\0\0\0\x04x\x000\0",
            )?;
            malformed.extend_from_slice(hash_bytes(hash, &malformed)?.as_slice());
            assert!(decode_index(&malformed, hash, SystemTime::UNIX_EPOCH, None).is_err());
        }
        Ok(())
    }
}

fn hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod index_path_tests {
    use super::*;

    fn verdict(result: Result<(), Error>) -> String {
        match result {
            Ok(()) => "ok".into(),
            Err(error) => format!("{error:?}"),
        }
    }

    /// The linear sorted check agrees with the general one on every
    /// (path, stage) set drawn from a tiny alphabet that forms prefix,
    /// sibling and file/directory overlaps.
    #[test]
    fn sorted_fast_path_matches_general_validation() {
        let names: Vec<&[u8]> = vec![
            b"a", b"a-b", b"a/b", b"a/b/c", b"a/c", b"a.d", b"ab", b"b", b"b/a",
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut disagreements = Vec::new();
        for _ in 0..20_000 {
            let mut rows: Vec<(&[u8], u8)> = Vec::new();
            for &name in &names {
                let stages = next() % 16;
                for stage in 0..4 {
                    if stages & (1 << stage) != 0 && next() % 3 == 0 {
                        rows.push((name, stage));
                    }
                }
            }
            rows.sort_unstable();
            let fast = verdict(validate_sorted_index_paths(&rows));
            let general = verdict(validate_unsorted_index_paths(&rows));
            if fast != general {
                disagreements.push((rows.clone(), fast, general));
            }
        }
        assert!(disagreements.is_empty(), "{:?}", &disagreements[..1]);
    }
}
