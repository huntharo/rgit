use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::Write,
    path::Path,
    sync::Arc,
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    tree::{self, TreeMode},
};

use crate::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    inspection::{decode_tree, native_component_ok, tree_mode_bits},
    log_show::split_message,
    plumbing::split_once,
    store::odb::{Object, ObjectDatabase, ReadSession},
};

use super::{
    FastBuildHasher, MAX_OBJECTS, MAX_PATH, MAX_TREE_PATH_BYTES, Marks, OidKey,
    import::commit_tree, invalid, load_marks, oid, write_data, write_marks, write_path,
    write_u32_octal, write_u64_ascii,
};

const MAX_PENDING_OBJECT_CACHE_BYTES: usize = 16 * 1024 * 1024;
const STREAM_WRITE_CHUNK: usize = 64 * 1024;
const PARALLEL_BATCH_MIN: usize = 64;
const PARALLEL_BATCH_MAX: usize = 2048;
const PARALLEL_WORKER_BLOB_CAP: usize = 4 * 1024 * 1024;
const PARALLEL_SINGLE_BLOB_CAP: usize = 1024 * 1024;

#[inline]
fn write_chunked(output: &mut impl Write, data: &[u8]) -> Result<(), Error> {
    for chunk in data.chunks(STREAM_WRITE_CHUNK) {
        output.write_all(chunk)?;
    }
    Ok(())
}

const HEX_DECODE: [u8; 256] = {
    let mut t = [0xffu8; 256];
    let mut b = b'0';
    while b <= b'9' {
        t[b as usize] = b - b'0';
        b += 1;
    }
    let mut b = b'a';
    while b <= b'f' {
        t[b as usize] = 10 + (b - b'a');
        b += 1;
    }
    let mut b = b'A';
    while b <= b'F' {
        t[b as usize] = 10 + (b - b'A');
        b += 1;
    }
    t
};

#[inline]
fn fast_parse_oid(hash: HashKind, hex: &[u8]) -> Result<Oid, Error> {
    let n = hash.byte_len();
    if hex.len() != n * 2 {
        return Err(invalid("invalid commit object ID"));
    }
    let mut raw = [0u8; 32];
    for i in 0..n {
        let hi = HEX_DECODE[usize::from(hex[i * 2])];
        let lo = HEX_DECODE[usize::from(hex[i * 2 + 1])];
        if (hi | lo) & 0xf0 != 0 {
            return Err(invalid("invalid commit object ID"));
        }
        raw[i] = (hi << 4) | lo;
    }
    Ok(Oid::from_bytes(hash, &raw[..n])?)
}

/// Parse `tree` and all `parent` OIDs from a commit object in a single pass.
fn parse_commit_tree_and_parents(hash: HashKind, bytes: &[u8]) -> Result<(Oid, Vec<Oid>), Error> {
    let mut tree_oid = None;
    let mut parents = Vec::with_capacity(2);
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix(b"tree ") {
            if tree_oid.is_some() {
                return Err(invalid("duplicate commit tree header"));
            }
            tree_oid = Some(fast_parse_oid(hash, rest)?);
        } else if let Some(rest) = line.strip_prefix(b"parent ") {
            parents.push(fast_parse_oid(hash, rest)?);
        } else if line.starts_with(b"author ") || line.starts_with(b"committer ") {
            break;
        }
    }
    let tree_oid = tree_oid.ok_or_else(|| invalid("commit has no tree"))?;
    Ok((tree_oid, parents))
}

#[derive(Clone, Copy, Default)]
pub enum SignedTags {
    #[default]
    Abort,
    Verbatim,
    WarnVerbatim,
    Strip,
    WarnStrip,
}

#[derive(Clone, Copy, Default)]
pub enum Reencode {
    Yes,
    No,
    #[default]
    Abort,
}

#[derive(Default)]
pub struct ExportOptions<'a> {
    pub all: bool,
    pub branches: bool,
    pub tags: bool,
    pub remotes: bool,
    pub revisions: &'a [&'a BStr],
    pub signed_tags: SignedTags,
    pub reencode: Reencode,
    pub no_data: bool,
    pub anonymize: bool,
    pub import_marks: Option<&'a Path>,
    pub export_marks: Option<&'a Path>,
}

impl Repository {
    pub fn fast_export(
        &self,
        options: &ExportOptions<'_>,
        output: impl Write,
        mut warnings: impl Write,
    ) -> Result<(), Error> {
        let mut output = std::io::BufWriter::with_capacity(STREAM_WRITE_CHUNK, output);
        let common = self.common_anchor()?;
        if !self
            .history_boundaries(&common, GraphLimits::default())?
            .is_empty()
        {
            return Err(Error::UnsupportedCapability(
                "fast-export of shallow history",
            ));
        }
        let hash = self.object_hash();
        let db = self.inner.local_object_database()?;
        let references = self.inner.reference_names_and_ids()?;
        let mut tips = BTreeMap::new();
        tips.extend(
            references
                .iter()
                .filter(|reference| {
                    options.all
                        || (options.branches && reference.name.starts_with(b"refs/heads/"))
                        || (options.tags && reference.name.starts_with(b"refs/tags/"))
                        || (options.remotes && reference.name.starts_with(b"refs/remotes/"))
                })
                .map(|r| (r.name.clone(), r.oid)),
        );
        let mut excluded = Vec::new();
        for revision in options.revisions {
            let raw: &[u8] = revision.as_ref();
            let raw = if let Some(raw) = raw.strip_prefix(b"^") {
                excluded.push(self.commit_id(BStr::new(raw))?.oid());
                continue;
            } else if let Some(at) = raw.windows(2).position(|window| window == b"..") {
                let (left, right) = (&raw[..at], &raw[at + 2..]);
                if right.starts_with(b".") {
                    return Err(Error::UnsupportedCapability(
                        "fast-export symmetric revision ranges",
                    ));
                }
                let left = if left.is_empty() { b"HEAD" } else { left };
                excluded.push(self.commit_id(BStr::new(left))?.oid());
                if right.is_empty() { b"HEAD" } else { right }
            } else {
                raw
            };
            let id = self.resolve(BStr::new(raw))?.oid();
            let head = self.inner.head_reference()?;
            let name = [
                b"".as_slice(),
                b"refs/heads/",
                b"refs/tags/",
                b"refs/remotes/",
                b"refs/",
            ]
            .into_iter()
            .find_map(|prefix| {
                let full = [prefix, raw].concat();
                references
                    .iter()
                    .find(|r| r.name == full && r.oid == id)
                    .map(|r| r.name.clone())
            })
            .or_else(|| (raw == b"HEAD").then_some(head.0).flatten())
            .unwrap_or_else(|| b"refs/heads/fast-export".to_vec());
            if let Some(prior) = tips.insert(name, id)
                && prior != id
            {
                return Err(invalid(
                    "fast-export revisions select conflicting unnamed tips",
                ));
            }
        }
        let marks = load_marks(options.import_marks, hash)?;
        let mut imported: HashMap<OidKey, u32, FastBuildHasher> =
            HashMap::with_capacity_and_hasher(marks.len(), FastBuildHasher);
        for (&key, &value) in &marks {
            imported.insert(OidKey(value), key);
        }
        let last_mark = marks.last_key_value().map_or(0, |(&value, _)| value);
        let mut read = ReadSession::new(&db);
        read.expect_long_walk();
        if options.all || options.branches || options.tags || options.remotes || excluded.is_empty()
        {
            let _ = read.prepare_bulk_transfer_budgeted(32 * 1024 * 1024, 65_536);
        }
        let mut exporter = Exporter {
            hash,
            read,
            marks,
            imported,
            last_mark,
            emitted: HashMap::with_hasher(FastBuildHasher),
            commit_trees: HashMap::with_hasher(FastBuildHasher),
            snapshots: Snapshots::default(),
            omitted: HashSet::with_hasher(FastBuildHasher),
            tags: HashMap::with_hasher(FastBuildHasher),
            stream_started: false,
            single_tip: if tips.len() == 1 {
                tips.values().next().copied()
            } else {
                None
            },
            options,
            anonymous: options.anonymize.then(Default::default),
            workers: None,
            recent_trees: [None, None],
            work: 0,
        };
        if !excluded.is_empty() {
            // Only excluded parents of selected commits (and excluded tips)
            // can be encountered by history(). Do not materialize the tail.
            let mut starts = BTreeSet::new();
            for &id in tips.values() {
                let (target, object) = exporter.read.peel(id, None)?;
                if object.kind == ObjectKind::Commit {
                    starts.insert(target);
                }
            }
            if !starts.is_empty() {
                let specs: Vec<_> = starts
                    .iter()
                    .copied()
                    .map(|id| ObjectId::from(id).to_string())
                    .chain(
                        excluded
                            .into_iter()
                            .map(|id| format!("^{}", ObjectId::from(id))),
                    )
                    .collect();
                let listing = self.rev_list(
                    &specs
                        .iter()
                        .map(|s| BStr::new(s.as_bytes()))
                        .collect::<Vec<_>>(),
                    &crate::rev_list::RevListOptions {
                        boundary: true,
                        ..Default::default()
                    },
                    GraphLimits::default(),
                )?;
                for row in listing.commits {
                    starts.remove(&row.id.oid());
                }
                exporter.omitted.extend(starts.into_iter().map(OidKey));
                exporter
                    .omitted
                    .extend(listing.boundary.into_iter().map(|id| OidKey(id.oid())));
            }
        }

        if let Some(stream_ref) = tips
            .keys()
            .find(|name| name.starts_with(b"refs/heads/"))
            .or_else(|| tips.keys().next())
        {
            let alias;
            let stream_ref = if let Some(anonymous) = &mut exporter.anonymous {
                alias = anonymous.reference(stream_ref)?;
                &alias
            } else {
                stream_ref
            };
            for &id in tips.values() {
                exporter.history(id, stream_ref, &mut output, &mut warnings)?;
            }
        }
        for (name, id) in &tips {
            if exporter.omitted.contains(&OidKey(*id)) {
                continue;
            }
            if let Some(tag) = exporter.tags.get(&OidKey(*id)) {
                if tag != name {
                    return Err(Error::UnsupportedCapability(
                        "fast-export alternate ref for an annotated tag",
                    ));
                }
                continue;
            }
            if exporter.imported.contains_key(&OidKey(*id))
                && exporter.read.read_arc(*id)?.kind == ObjectKind::Tag
            {
                continue;
            }
            // A commit command already sets the stream ref. Multi-tip
            // exports share it and still need their final resets.
            if exporter.single_tip == Some(*id)
                && exporter.emitted.contains_key(&OidKey(*id))
                && (exporter.commit_trees.contains_key(&OidKey(*id))
                    || exporter.read.read_arc(*id)?.kind == ObjectKind::Commit)
            {
                continue;
            }
            output.write_all(b"reset ")?;
            if let Some(anonymous) = &mut exporter.anonymous {
                output.write_all(&anonymous.reference(name)?)?;
            } else {
                output.write_all(name)?;
            }
            output.write_all(b"\nfrom ")?;
            exporter.write_spelling(*id, &mut output)?;
            output.write_all(b"\n\n")?;
        }
        output.flush()?;
        write_marks(options.export_marks, &exporter.marks)
    }
}

struct Exporter<'a> {
    hash: HashKind,
    read: ReadSession<&'a ObjectDatabase>,
    options: &'a ExportOptions<'a>,
    marks: Marks,
    imported: HashMap<OidKey, u32, FastBuildHasher>,
    emitted: HashMap<OidKey, u32, FastBuildHasher>,
    commit_trees: HashMap<OidKey, Oid, FastBuildHasher>,
    snapshots: Snapshots,
    last_mark: u32,
    omitted: HashSet<OidKey, FastBuildHasher>,
    tags: HashMap<OidKey, Vec<u8>, FastBuildHasher>,
    single_tip: Option<Oid>,
    stream_started: bool,
    anonymous: Option<super::anonymize::Anonymizer>,
    workers: Option<Vec<ReadSession<ObjectDatabase>>>,
    recent_trees: [Option<(Oid, Arc<Object>)>; 2],
    work: usize,
}

impl Exporter<'_> {
    #[inline]
    fn known(&self, id: Oid) -> bool {
        self.emitted.contains_key(&OidKey(id)) || self.imported.contains_key(&OidKey(id))
    }

    fn new_mark(&mut self, id: Oid, persist: bool) -> Result<u32, Error> {
        if self.imported.len() + self.emitted.len() >= MAX_OBJECTS {
            return Err(invalid("fast-export mark count limit"));
        }
        self.last_mark = self
            .last_mark
            .checked_add(1)
            .ok_or_else(|| invalid("fast-export mark number overflow"))?;
        if persist && self.options.export_marks.is_some() {
            self.marks.insert(self.last_mark, id);
        }
        self.emitted.insert(OidKey(id), self.last_mark);
        Ok(self.last_mark)
    }

    fn write_spelling(&mut self, id: Oid, output: &mut impl Write) -> Result<(), Error> {
        if let Some(&mark) = self
            .emitted
            .get(&OidKey(id))
            .or_else(|| self.imported.get(&OidKey(id)))
        {
            output.write_all(b":")?;
            write_u64_ascii(output, u64::from(mark))?;
            return Ok(());
        }
        if self.options.no_data {
            return self.write_object_name(id, output);
        }
        Err(invalid("missing fast-export object mark"))
    }

    fn write_object_name(&mut self, id: Oid, output: &mut impl Write) -> Result<(), Error> {
        if let Some(anonymous) = &mut self.anonymous {
            let name = anonymous.object(id)?;
            output.write_all(name.as_bytes())?;
        } else {
            let hex = id.to_hex()?;
            output.write_all(&hex)?;
        }
        Ok(())
    }

    fn charge(&mut self, work: usize) -> Result<(), Error> {
        self.work = self.work.saturating_add(work);
        // Count decoded rows, not payload bytes. A range may have hundreds
        // of independent roots. The mark, path and cache caps are separate.
        if self.work > 128_000_000 {
            return Err(invalid("fast-export history work limit"));
        }
        Ok(())
    }

    fn file_blob(&mut self, mode: u32, id: Oid, output: &mut impl Write) -> Result<(), Error> {
        if mode == 0o160000 || self.options.no_data || self.known(id) {
            return Ok(());
        }
        if self.anonymous.is_some() {
            let data = self.read.read_arc(id)?;
            if data.kind != ObjectKind::Blob {
                return Err(invalid("fast-export tree points to a non-blob object"));
            }
            return self.blob(id, &data.data, output);
        }
        // Fast single-lookup path: hits ReadSession's delta base cache and avoids
        // double pack lookups + double delta chain inflation. Falls back to
        // streaming `checkout_blob` only for gigantic (>256 MiB) blobs.
        match self.read.read_arc(id) {
            Ok(object) => {
                if object.kind != ObjectKind::Blob {
                    return Err(invalid("fast-export tree points to a non-blob object"));
                }
                let mark = self.new_mark(id, false)?;
                output.write_all(b"blob\nmark :")?;
                write_u64_ascii(output, u64::from(mark))?;
                output.write_all(b"\ndata ")?;
                write_u64_ascii(output, object.data.len() as u64)?;
                output.write_all(b"\n")?;
                write_chunked(output, &object.data)?;
                output.write_all(b"\n")?;
                Ok(())
            }
            Err(crate::store::Error::Limit("object size")) => {
                let (kind, len) = self.read.read_header(id)?;
                if kind != ObjectKind::Blob {
                    return Err(invalid("fast-export tree points to a non-blob object"));
                }
                let mark = self.new_mark(id, false)?;
                output.write_all(b"blob\nmark :")?;
                write_u64_ascii(output, u64::from(mark))?;
                output.write_all(b"\ndata ")?;
                write_u64_ascii(output, len)?;
                output.write_all(b"\n")?;
                self.read.checkout_blob(id, output)?;
                output.write_all(b"\n")?;
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    fn emit_predecoded_blob(
        &mut self,
        mode: u32,
        id: Oid,
        pre: Option<Arc<Object>>,
        output: &mut impl Write,
    ) -> Result<(), Error> {
        if mode == 0o160000 || self.options.no_data || self.known(id) {
            return Ok(());
        }
        if let Some(object) = pre {
            if object.kind != ObjectKind::Blob {
                return Err(invalid("fast-export tree points to a non-blob object"));
            }
            let mark = self.new_mark(id, false)?;
            output.write_all(b"blob\nmark :")?;
            write_u64_ascii(output, u64::from(mark))?;
            output.write_all(b"\ndata ")?;
            write_u64_ascii(output, object.data.len() as u64)?;
            output.write_all(b"\n")?;
            write_chunked(output, &object.data)?;
            output.write_all(b"\n")?;
            return Ok(());
        }
        self.file_blob(mode, id, output)
    }

    fn history(
        &mut self,
        root: Oid,
        reference: &[u8],
        output: &mut impl Write,
        warnings: &mut impl Write,
    ) -> Result<(), Error> {
        type PendingCommit = (Arc<Object>, Oid, Vec<Oid>);
        let mut visiting: HashSet<OidKey, FastBuildHasher> = HashSet::with_hasher(FastBuildHasher);
        let mut batch_seen: HashSet<OidKey, FastBuildHasher> =
            HashSet::with_hasher(FastBuildHasher);
        let mut ready_batch: Vec<(Oid, Arc<Object>, Oid, Vec<Oid>)> = Vec::new();
        let mut pending: Vec<(Oid, bool, Option<PendingCommit>)> = vec![(root, false, None)];
        let mut cached_bytes = 0usize;
        while let Some((id, emit, cached_obj)) = pending.pop() {
            if let Some((obj, _, _)) = &cached_obj {
                cached_bytes = cached_bytes.saturating_sub(obj.data.len());
            }
            if self.known(id)
                || batch_seen.contains(&OidKey(id))
                || self.omitted.contains(&OidKey(id))
            {
                continue;
            }
            if emit && let Some((obj, tree_oid, parents)) = cached_obj {
                if obj.kind == ObjectKind::Commit {
                    visiting.remove(&OidKey(id));
                    if self.anonymous.is_none() {
                        batch_seen.insert(OidKey(id));
                        ready_batch.push((id, obj, tree_oid, parents));
                        if ready_batch.len() >= PARALLEL_BATCH_MAX {
                            batch_seen.clear();
                            self.emit_commit_batch(
                                std::mem::take(&mut ready_batch),
                                reference,
                                output,
                            )?;
                        }
                    } else {
                        self.charge(1)?;
                        self.commit(
                            id,
                            &obj.data,
                            Some((tree_oid, parents)),
                            None,
                            reference,
                            output,
                        )?;
                    }
                    continue;
                }
                if !ready_batch.is_empty() {
                    batch_seen.clear();
                    self.emit_commit_batch(std::mem::take(&mut ready_batch), reference, output)?;
                }
                self.charge(1)?;
                visiting.remove(&OidKey(id));
                match obj.kind {
                    ObjectKind::Tag => self.tag(id, &obj.data, output, warnings)?,
                    _ => return Err(invalid("unexpected fast-export traversal state")),
                }
                continue;
            }
            if emit && !ready_batch.is_empty() {
                batch_seen.clear();
                self.emit_commit_batch(std::mem::take(&mut ready_batch), reference, output)?;
            }
            self.charge(1)?;
            let object = self.read.read_arc(id)?;
            if emit {
                visiting.remove(&OidKey(id));
                match object.kind {
                    ObjectKind::Commit => {
                        let (tree_oid, parents) =
                            parse_commit_tree_and_parents(self.hash, &object.data)?;
                        self.commit(
                            id,
                            &object.data,
                            Some((tree_oid, parents)),
                            None,
                            reference,
                            output,
                        )?;
                    }
                    ObjectKind::Tag => self.tag(id, &object.data, output, warnings)?,
                    ObjectKind::Tree | ObjectKind::Blob => {
                        return Err(invalid("unexpected fast-export traversal state"));
                    }
                }
                continue;
            }
            match object.kind {
                ObjectKind::Commit => {
                    if !visiting.insert(OidKey(id)) {
                        return Err(Error::GraphCycle);
                    }
                    let (tree_oid, parents) =
                        parse_commit_tree_and_parents(self.hash, &object.data)?;
                    self.charge(parents.len())?;
                    let keep = if cached_bytes.saturating_add(object.data.len())
                        <= MAX_PENDING_OBJECT_CACHE_BYTES
                    {
                        cached_bytes += object.data.len();
                        Some((Arc::clone(&object), tree_oid, parents.clone()))
                    } else {
                        None
                    };
                    pending.push((id, true, keep));
                    pending.extend(
                        parents
                            .into_iter()
                            .rev()
                            .map(|parent| (parent, false, None)),
                    );
                }
                ObjectKind::Tag => {
                    if !visiting.insert(OidKey(id)) {
                        return Err(Error::GraphCycle);
                    }
                    let target = tag_target(self.hash, &object.data)?;
                    let keep = if cached_bytes.saturating_add(object.data.len())
                        <= MAX_PENDING_OBJECT_CACHE_BYTES
                    {
                        cached_bytes += object.data.len();
                        Some((Arc::clone(&object), target, Vec::new()))
                    } else {
                        None
                    };
                    pending.push((id, true, keep));
                    pending.push((target, false, None));
                }
                ObjectKind::Blob => {
                    if !ready_batch.is_empty() {
                        batch_seen.clear();
                        self.emit_commit_batch(
                            std::mem::take(&mut ready_batch),
                            reference,
                            output,
                        )?;
                    }
                    self.blob(id, &object.data, output)?;
                }
                ObjectKind::Tree => {
                    return Err(Error::UnsupportedCapability(
                        "fast-export of tree refs or tree tags",
                    ));
                }
            }
        }
        if !ready_batch.is_empty() {
            batch_seen.clear();
            self.emit_commit_batch(ready_batch, reference, output)?;
        }
        Ok(())
    }

    fn emit_commit_batch(
        &mut self,
        batch: Vec<(Oid, Arc<Object>, Oid, Vec<Oid>)>,
        reference: &[u8],
        output: &mut impl Write,
    ) -> Result<(), Error> {
        let n_workers = if batch.len() >= PARALLEL_BATCH_MIN && self.anonymous.is_none() {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(8))
                .min(batch.len() / 32)
        } else {
            1
        };
        if n_workers <= 1 {
            for (id, obj, tree_oid, parents) in batch {
                if self.known(id) || self.omitted.contains(&OidKey(id)) {
                    continue;
                }
                self.charge(1)?;
                self.commit(
                    id,
                    &obj.data,
                    Some((tree_oid, parents)),
                    None,
                    reference,
                    output,
                )?;
            }
            return Ok(());
        }

        // Precompute each commit's `(base_tree, current_tree, base_emitted, full_snapshot, skip)`
        // in exact sequential commit order before fanning out tree diffs & blob reads.
        struct Job {
            base: Option<Oid>,
            current: Oid,
            base_emitted: bool,
            full_snapshot: bool,
            skip_delta: bool,
        }
        let mut planned_trees: HashMap<OidKey, Oid, FastBuildHasher> =
            HashMap::with_capacity_and_hasher(batch.len(), FastBuildHasher);
        let mut planned_emitted: HashSet<OidKey, FastBuildHasher> =
            HashSet::with_capacity_and_hasher(batch.len(), FastBuildHasher);
        let mut jobs: Vec<Job> = Vec::with_capacity(batch.len());

        for (id, _, tree_oid, parents) in &batch {
            let dup = self.known(*id)
                || self.omitted.contains(&OidKey(*id))
                || planned_emitted.contains(&OidKey(*id));
            if dup {
                jobs.push(Job {
                    base: None,
                    current: *tree_oid,
                    base_emitted: false,
                    full_snapshot: false,
                    skip_delta: true,
                });
                continue;
            }
            planned_trees.insert(OidKey(*id), *tree_oid);
            let first = parents
                .iter()
                .copied()
                .find(|p| !self.omitted.contains(&OidKey(*p)));
            let base = match first {
                Some(p_oid) => {
                    if let Some(&t) = planned_trees
                        .get(&OidKey(p_oid))
                        .or_else(|| self.commit_trees.get(&OidKey(p_oid)))
                    {
                        Some(t)
                    } else {
                        let parent_obj = self.read.read_arc(p_oid)?;
                        let t = commit_tree(self.hash, &parent_obj.data)?;
                        self.commit_trees.insert(OidKey(p_oid), t);
                        Some(t)
                    }
                }
                None => None,
            };
            let base_emitted = first.is_some_and(|p| {
                self.emitted.contains_key(&OidKey(p)) || planned_emitted.contains(&OidKey(p))
            });
            let full = first != parents.first().copied();
            let snapshot = first.is_none() || full;
            planned_emitted.insert(OidKey(*id));
            jobs.push(Job {
                base,
                current: *tree_oid,
                base_emitted,
                full_snapshot: full && !snapshot,
                skip_delta: snapshot && first.is_none(),
            });
        }

        if self.workers.is_none() {
            let workers =
                self.read
                    .repack_workers(n_workers, 16 * 1024 * 1024, 32 * 1024 * 1024)?;
            self.workers = Some(workers);
        }
        let workers = match self.workers.as_mut() {
            Some(w) if !w.is_empty() => w,
            _ => {
                for (id, obj, tree_oid, parents) in batch {
                    if self.known(id) || self.omitted.contains(&OidKey(id)) {
                        continue;
                    }
                    self.charge(1)?;
                    self.commit(
                        id,
                        &obj.data,
                        Some((tree_oid, parents)),
                        None,
                        reference,
                        output,
                    )?;
                }
                return Ok(());
            }
        };

        let active = workers.len().min(n_workers);
        let chunk_len = jobs.len().div_ceil(active);
        let hash = self.hash;
        let read_blobs = !self.options.no_data;
        let jobs_ref = &jobs;

        let slice_results: Vec<Result<Vec<PredecodedDelta>, Error>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(active);
            for (w_idx, w_read) in workers.iter_mut().take(active).enumerate() {
                let start = w_idx * chunk_len;
                let end = (start + chunk_len).min(jobs_ref.len());
                if start >= end {
                    continue;
                }
                let slice = &jobs_ref[start..end];
                handles.push(scope.spawn(move || {
                    let mut recent_trees: [Option<(Oid, Arc<Object>)>; 2] = [None, None];
                    let mut seen_blobs: HashSet<OidKey, FastBuildHasher> =
                        HashSet::with_hasher(FastBuildHasher);
                    let mut blob_bytes = 0usize;
                    let mut out = Vec::with_capacity(slice.len());
                    for job in slice {
                        if job.skip_delta {
                            out.push(PredecodedDelta {
                                delta: TreeDelta::default(),
                                blobs: Vec::new(),
                                work: 0,
                            });
                            continue;
                        }
                        let (mut delta, work) = tree_delta_with_session(
                            w_read,
                            hash,
                            job.base,
                            job.current,
                            job.base_emitted,
                            job.full_snapshot,
                            &mut recent_trees,
                        )?;
                        if delta.changed.len() > 1 {
                            delta.changed.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
                        }
                        let mut blobs = Vec::new();
                        if read_blobs && !delta.changed.is_empty() {
                            blobs.reserve(delta.changed.len());
                            for (_, (mode, blob_id)) in &delta.changed {
                                if *mode == 0o160000
                                    || blob_bytes >= PARALLEL_WORKER_BLOB_CAP
                                    || !seen_blobs.insert(OidKey(*blob_id))
                                {
                                    blobs.push(None);
                                    continue;
                                }
                                match w_read.read_arc(*blob_id) {
                                    Ok(obj) => {
                                        if obj.kind != ObjectKind::Blob {
                                            return Err(invalid(
                                                "fast-export tree points to a non-blob object",
                                            ));
                                        }
                                        if obj.data.len() <= PARALLEL_SINGLE_BLOB_CAP {
                                            blob_bytes = blob_bytes.saturating_add(obj.data.len());
                                            blobs.push(Some(obj));
                                        } else {
                                            blobs.push(None);
                                        }
                                    }
                                    Err(crate::store::Error::Limit("object size")) => {
                                        blobs.push(None);
                                    }
                                    Err(err) => return Err(err.into()),
                                }
                            }
                        }
                        out.push(PredecodedDelta { delta, blobs, work });
                    }
                    Ok(out)
                }));
            }
            let mut results = Vec::with_capacity(handles.len());
            for handle in handles {
                match handle.join() {
                    Ok(res) => results.push(res),
                    Err(_) => results.push(Err(invalid("fast-export worker panicked"))),
                }
            }
            results
        });

        let mut pre_iter = Vec::with_capacity(batch.len());
        for res in slice_results {
            pre_iter.extend(res?);
        }

        for ((id, obj, tree_oid, parents), pre) in batch.into_iter().zip(pre_iter) {
            if self.known(id) || self.omitted.contains(&OidKey(id)) {
                continue;
            }
            self.charge(1)?;
            self.charge(pre.work)?;
            self.commit(
                id,
                &obj.data,
                Some((tree_oid, parents)),
                Some(pre),
                reference,
                output,
            )?;
        }
        Ok(())
    }

    fn blob(&mut self, id: Oid, data: &[u8], output: &mut impl Write) -> Result<(), Error> {
        if !self.options.no_data {
            let mark = self.new_mark(id, false)?;
            output.write_all(b"blob\nmark :")?;
            write_u64_ascii(output, u64::from(mark))?;
            output.write_all(b"\n")?;
            if let Some(anonymous) = &mut self.anonymous {
                write_data(output, &anonymous.blob())?;
            } else {
                write_data(output, data)?;
            }
            output.write_all(b"\n")?;
        }
        Ok(())
    }

    fn identity(
        &mut self,
        output: &mut impl Write,
        prefix: &[u8],
        value: &[u8],
    ) -> Result<(), Error> {
        if let Some(anonymous) = &mut self.anonymous {
            write_field(output, prefix, &anonymous.identity(value)?)
        } else {
            write_field(output, prefix, value)
        }
    }

    fn message(&mut self, output: &mut impl Write, message: &[u8]) -> Result<(), Error> {
        if let Some(anonymous) = &mut self.anonymous {
            write_data(output, &anonymous.message(self.hash, message)?)
        } else {
            write_data(output, message)
        }
    }

    fn path(&mut self, output: &mut impl Write, name: &[u8]) -> Result<(), Error> {
        if let Some(anonymous) = &mut self.anonymous {
            write_path(output, &anonymous.path(name)?, true)
        } else {
            write_path(output, name, false)
        }
    }

    /// Directories are visited iteratively. Save complete, small runs of
    /// commands by (tree, prefix) so a second independent branch can reuse
    /// both their validated names and their already assigned blob marks.
    fn snapshot(&mut self, root: Oid, blobs: bool, out: &mut impl Write) -> Result<(), Error> {
        enum Task {
            Entry(Vec<u8>, u32, Oid),
            End((Oid, Vec<u8>), usize, usize, usize),
        }
        let mut stack = vec![Task::Entry(Vec::new(), 0o040000, root)];
        let mut buffer = Vec::new();
        let mut written = 0;
        let mut leaves = 0;
        let mut paths = 0;
        while let Some(task) = stack.pop() {
            if buffer.len() >= STREAM_WRITE_CHUNK {
                write_chunked(out, &buffer)?;
                written += buffer.len();
                buffer.clear();
            }
            let (path, mode, id) = match task {
                Task::Entry(path, mode, id) => (path, mode, id),
                Task::End(key, start, files, bytes) => {
                    if start >= written {
                        let commands = &buffer[start - written..];
                        self.snapshots
                            .insert(key, commands, leaves - files, paths - bytes);
                    }
                    continue;
                }
            };
            if mode != 0o040000 {
                if blobs {
                    self.file_blob(mode, id, out)?;
                } else {
                    self.modification(&mut buffer, &path, mode, id)?;
                }
                continue;
            }
            let key = (id, path);
            if let Some(cached) = self.snapshots.entries.get(&key) {
                leaves += cached.leaves;
                paths += cached.paths;
                if !blobs {
                    buffer.extend_from_slice(&cached.commands);
                }
            } else {
                let object = self.read.read_arc(id)?;
                if object.kind != ObjectKind::Tree {
                    return Err(invalid(
                        "fast-export tree points to an object of another kind",
                    ));
                }
                let rows = decode_tree(&object.data, self.hash)?;
                self.charge(1 + rows.len())?;
                if rows.is_empty() && !key.1.is_empty() {
                    return Err(Error::UnsupportedCapability(
                        "fast-export of nested empty trees",
                    ));
                }
                if !blobs && !key.1.is_empty() {
                    stack.push(Task::End(
                        key.clone(),
                        written + buffer.len(),
                        leaves,
                        paths,
                    ));
                }
                let mut children = Vec::with_capacity(rows.len());
                for row in rows {
                    let mut name = Vec::with_capacity(key.1.len() + row.name.len() + 1);
                    name.extend_from_slice(&key.1);
                    name.extend_from_slice(row.name);
                    if name.len() > MAX_PATH {
                        return Err(invalid("fast-export tree path budget"));
                    }
                    if !native_component_ok(row.name) {
                        return Err(Error::InvalidPath(name));
                    }
                    paths += name.len() + 1;
                    if paths > MAX_TREE_PATH_BYTES {
                        return Err(invalid("fast-export tree path budget"));
                    }
                    let mode = tree_mode_bits(row.mode);
                    if mode == 0o040000 {
                        name.push(b'/');
                    } else {
                        leaves += 1;
                    }
                    children.push((name, mode, row.oid));
                }
                if !blobs {
                    children.sort_unstable_by(|a, b| command_order(&a.0, &b.0));
                }
                stack.extend(
                    children
                        .into_iter()
                        .rev()
                        .map(|(name, mode, id)| Task::Entry(name, mode, id)),
                );
            }
            if paths > MAX_TREE_PATH_BYTES || leaves > MAX_OBJECTS {
                return Err(invalid("fast-export tree path budget"));
            }
        }
        write_chunked(out, &buffer)?;
        Ok(())
    }

    fn modification(
        &mut self,
        output: &mut impl Write,
        name: &[u8],
        mode: u32,
        object: Oid,
    ) -> Result<(), Error> {
        output.write_all(b"M ")?;
        write_u32_octal(output, mode)?;
        output.write_all(b" ")?;
        if mode == 0o160000 {
            self.write_object_name(object, output)?;
        } else {
            self.write_spelling(object, output)?;
        }
        output.write_all(b" ")?;
        self.path(output, name)
    }

    fn tree_delta(
        &mut self,
        base: Option<Oid>,
        current: Oid,
        base_emitted: bool,
        full_snapshot: bool,
    ) -> Result<TreeDelta, Error> {
        let (delta, work) = tree_delta_with_session(
            &mut self.read,
            self.hash,
            base,
            current,
            base_emitted,
            full_snapshot,
            &mut self.recent_trees,
        )?;
        self.charge(work)?;
        Ok(delta)
    }

    fn commit(
        &mut self,
        id: Oid,
        bytes: &[u8],
        pre_parsed: Option<(Oid, Vec<Oid>)>,
        pre_delta: Option<PredecodedDelta>,
        reference: &[u8],
        output: &mut impl Write,
    ) -> Result<(), Error> {
        let (headers, message) = split_message(bytes)?;
        let mut author = None;
        let mut committer = None;
        let mut encoding = None;
        let (object_tree, parents) = match pre_parsed {
            Some(pair) => pair,
            None => parse_commit_tree_and_parents(self.hash, bytes)?,
        };
        self.commit_trees.insert(OidKey(id), object_tree);
        for header in headers
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let (key, value) = split_once(header, b' ')
                .ok_or_else(|| invalid("invalid fast-export commit header"))?;
            match key {
                b"author" => author = Some(value),
                b"committer" => committer = Some(value),
                b"encoding" => encoding = Some(value),
                // Fast-export strips commit signatures, mergetags and
                // other extension headers, including their space-prefixed
                // continuations. Signed-tag policy applies to tag objects.
                _ => {}
            }
        }
        let first = parents
            .iter()
            .copied()
            .find(|parent| !self.omitted.contains(&OidKey(*parent)));
        // Git emits every path when the original first parent was cut.
        // A surviving merge parent still supplies "from", so also compute
        // deletions against that tree, pruning directories equal by ID.
        let full = first != parents.first().copied();
        let snapshot = (first.is_none() || full) && self.anonymous.is_none();
        let (mut delta, pre_blobs) = match pre_delta {
            Some(pre) => (pre.delta, pre.blobs),
            None => {
                let base = match first {
                    Some(p_oid) => {
                        if let Some(&tree_oid) = self.commit_trees.get(&OidKey(p_oid)) {
                            Some(tree_oid)
                        } else {
                            let parent_obj = self.read.read_arc(p_oid)?;
                            let tree_oid = commit_tree(self.hash, &parent_obj.data)?;
                            self.commit_trees.insert(OidKey(p_oid), tree_oid);
                            Some(tree_oid)
                        }
                    }
                    None => None,
                };
                let base_emitted = first.is_some_and(|id| self.emitted.contains_key(&OidKey(id)));
                let mut delta = if snapshot && first.is_none() {
                    TreeDelta::default()
                } else {
                    self.tree_delta(base, object_tree, base_emitted, full && !snapshot)?
                };
                if delta.changed.len() > 1 {
                    delta.changed.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
                }
                (delta, Vec::new())
            }
        };
        if snapshot {
            delta.changed.clear();
            self.snapshot(object_tree, true, output)?;
        }
        if !pre_blobs.is_empty() {
            for ((_, (mode, object)), pre_obj) in delta.changed.iter().zip(pre_blobs) {
                self.emit_predecoded_blob(*mode, *object, pre_obj, output)?;
            }
        } else {
            for (_, (mode, object)) in &delta.changed {
                self.file_blob(*mode, *object, output)?;
            }
        }
        // No original encoding header or payload survives anonymization.
        let encoding = encoding.filter(|_| self.anonymous.is_none());
        let (encoding, reencoded) = match (encoding, self.options.reencode) {
            (None, _) => (None, None),
            (Some(encoding), Reencode::No) => (Some(encoding), None),
            (Some(encoding), Reencode::Abort) => {
                return Err(Error::Other(
                    format!(
                        "encountered commit-specific encoding {} in commit {}; use --reencode=[yes|no] to handle it",
                        String::from_utf8_lossy(encoding),
                        ObjectId::from(id)
                    )
                    .into(),
                ));
            }
            (Some(encoding), Reencode::Yes) if encoding.eq_ignore_ascii_case(b"UTF-8") => {
                std::str::from_utf8(message)
                    .map_err(|_| invalid("invalid UTF-8 commit message"))?;
                (None, None)
            }
            (Some(encoding), Reencode::Yes)
                if encoding.eq_ignore_ascii_case(b"ISO-8859-1")
                    || encoding.eq_ignore_ascii_case(b"latin1") =>
            {
                let utf8: String = message.iter().map(|&byte| char::from(byte)).collect();
                (None, Some(utf8.into_bytes()))
            }
            (Some(_), Reencode::Yes) => {
                return Err(Error::UnsupportedCapability("fast-export commit encoding"));
            }
        };
        let message = reencoded.as_deref().unwrap_or(message);

        // Without a from directive fast-import inherits the current branch tip.
        if first.is_none()
            && (parents.is_empty() || self.single_tip.is_none() || self.stream_started)
        {
            output.write_all(b"reset ")?;
            output.write_all(reference)?;
            output.write_all(b"\n")?;
        }
        self.stream_started = true;
        let mark = self.new_mark(id, true)?;
        output.write_all(b"commit ")?;
        output.write_all(reference)?;
        output.write_all(b"\nmark :")?;
        write_u64_ascii(output, u64::from(mark))?;
        output.write_all(b"\n")?;
        if let Some(author) = author {
            self.identity(output, b"author ", author)?;
        }
        self.identity(
            output,
            b"committer ",
            committer.ok_or_else(|| invalid("commit has no committer"))?,
        )?;
        if let Some(encoding) = encoding {
            write_field(output, b"encoding ", encoding)?;
        }
        self.message(output, message)?;
        // A range can omit the first parent of a merge. The first
        // remaining parent starts the commit, even in that case.
        let mut directive = b"from ".as_slice();
        for parent in parents {
            if !self.omitted.contains(&OidKey(parent)) {
                output.write_all(directive)?;
                self.write_spelling(parent, output)?;
                output.write_all(b"\n")?;
                directive = b"merge ".as_slice();
            }
        }
        if delta.removed.len() > 1 {
            delta.removed.sort_unstable();
        }
        for name in delta.removed {
            output.write_all(b"D ")?;
            self.path(output, &name)?;
        }
        if snapshot {
            self.snapshot(object_tree, false, output)?;
        }
        // Blob marks follow ordinary byte order. Git emits file commands
        // with a longer path before its exact prefix (abc, ab, a). Keep
        // deletions first so replacing a file with a directory round-trips.
        if delta.changed.len() > 1 {
            delta
                .changed
                .sort_unstable_by(|(a, _), (b, _)| command_order(a, b));
        }
        for (name, (mode, object)) in delta.changed {
            self.modification(output, &name, mode, object)?;
        }
        output.write_all(b"\n")?;
        Ok(())
    }

    fn tag(
        &mut self,
        id: Oid,
        bytes: &[u8],
        output: &mut impl Write,
        warnings: &mut impl Write,
    ) -> Result<(), Error> {
        let target = tag_target(self.hash, bytes)?;
        if self.omitted.contains(&OidKey(target)) {
            return Err(Error::UnsupportedCapability(
                "fast-export tag whose target is excluded",
            ));
        }
        let (headers, mut message) = split_message(bytes)?;
        let mut name = None;
        let mut tagger = None;
        for header in headers
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            if let Some(value) = header.strip_prefix(b"tag ") {
                name = Some(value);
            } else if let Some(value) = header.strip_prefix(b"tagger ") {
                tagger = Some(value);
            }
        }
        let name = name.ok_or_else(|| invalid("tag has no name"))?;
        let full_ref = [b"refs/tags/", name].concat();
        rgit_kernel::refname::validate_refname(&full_ref)?;
        let alias;
        let name = if let Some(anonymous) = &mut self.anonymous {
            alias = anonymous.reference(&full_ref)?;
            &alias[b"refs/tags/".len()..]
        } else {
            name
        };
        self.tags.insert(OidKey(id), full_ref);
        if let Some(offset) = super::signature_start(message) {
            match self.options.signed_tags {
                SignedTags::Abort => {
                    return Err(Error::Other(
                        format!(
                            "encountered signed tag {}; use --signed-tags=<mode> to handle it",
                            ObjectId::from(id)
                        )
                        .into(),
                    ));
                }
                SignedTags::Strip | SignedTags::WarnStrip => {
                    if matches!(self.options.signed_tags, SignedTags::WarnStrip) {
                        writeln!(
                            warnings,
                            "warning: stripping signature from tag {}",
                            ObjectId::from(id)
                        )?;
                    }
                    message = &message[..offset];
                }
                SignedTags::WarnVerbatim => {
                    writeln!(
                        warnings,
                        "warning: exporting signed tag {}",
                        ObjectId::from(id)
                    )?;
                }
                SignedTags::Verbatim => {}
            }
        }
        write_field(output, b"tag ", name)?;
        // A sole outer tag needs no mark. Retain marks for nested tags,
        // shared tips and incremental streams that can refer back to them.
        if self.single_tip != Some(id) || self.options.export_marks.is_some() {
            let mark = self.new_mark(id, true)?;
            output.write_all(b"mark :")?;
            write_u64_ascii(output, u64::from(mark))?;
            output.write_all(b"\n")?;
        }
        output.write_all(b"from ")?;
        self.write_spelling(target, output)?;
        output.write_all(b"\n")?;
        if let Some(tagger) = tagger {
            self.identity(output, b"tagger ", tagger)?;
        }
        self.message(output, message)?;
        output.write_all(b"\n")?;
        Ok(())
    }
}

fn command_order(a: &[u8], b: &[u8]) -> Ordering {
    let common = a.len().min(b.len());
    a[..common]
        .cmp(&b[..common])
        .then_with(|| b.len().cmp(&a.len()))
}

#[derive(Default)]
struct Snapshots {
    entries: BTreeMap<(Oid, Vec<u8>), Fragment>,
    bytes: usize,
}

struct Fragment {
    commands: Box<[u8]>,
    leaves: usize,
    paths: usize,
}

impl Snapshots {
    fn insert(&mut self, key: (Oid, Vec<u8>), commands: &[u8], leaves: usize, paths: usize) {
        let cost = key.1.len() + commands.len();
        if self.entries.len() >= 32_768 || self.bytes + cost > 32 * 1024 * 1024 {
            self.entries.clear();
            self.bytes = 0;
        }
        self.bytes += cost;
        self.entries.insert(
            key,
            Fragment {
                commands: commands.into(),
                leaves,
                paths,
            },
        );
    }
}

#[derive(Default)]
struct TreeDelta {
    removed: Vec<Vec<u8>>,
    changed: Vec<(Vec<u8>, (u32, Oid))>,
}

struct PredecodedDelta {
    delta: TreeDelta,
    blobs: Vec<Option<Arc<Object>>>,
    work: usize,
}

fn read_tree_cached<D: std::borrow::Borrow<ObjectDatabase>>(
    read: &mut ReadSession<D>,
    id: Oid,
    recent: &mut [Option<(Oid, Arc<Object>)>; 2],
) -> Result<Arc<Object>, Error> {
    if let Some((oid, obj)) = &recent[0]
        && *oid == id
    {
        return Ok(Arc::clone(obj));
    }
    if let Some((oid, obj)) = &recent[1]
        && *oid == id
    {
        let out = Arc::clone(obj);
        recent.swap(0, 1);
        return Ok(out);
    }
    let obj = read.read_arc(id)?;
    if obj.kind != ObjectKind::Tree {
        return Err(invalid(
            "fast-export tree points to an object of another kind",
        ));
    }
    recent[1] = recent[0].take();
    recent[0] = Some((id, Arc::clone(&obj)));
    Ok(obj)
}

fn tree_delta_with_session<D: std::borrow::Borrow<ObjectDatabase>>(
    read: &mut ReadSession<D>,
    hash: HashKind,
    base: Option<Oid>,
    current: Oid,
    base_emitted: bool,
    full_snapshot: bool,
    recent_trees: &mut [Option<(Oid, Arc<Object>)>; 2],
) -> Result<(TreeDelta, usize), Error> {
    let mut delta = TreeDelta::default();
    let mut pending = vec![(Vec::new(), [base, Some(current)])];
    let mut path_bytes = [0usize; 2];
    let mut leaves = [0usize; 2];
    let mut work = 0usize;
    while let Some((dir, trees)) = pending.pop() {
        // An emitted parent has already checked the paths and tree kinds
        // inherited unchanged by the child. Imported marks alone do not
        // establish that those trees were checked by this exporter.
        if !full_snapshot && base_emitted && trees[0] == trees[1] {
            continue;
        }
        let obj0 = match trees[0] {
            Some(id) => Some(read_tree_cached(read, id, recent_trees)?),
            None => None,
        };
        let obj1 = match trees[1] {
            Some(id) => Some(read_tree_cached(read, id, recent_trees)?),
            None => None,
        };
        let rows0 = match &obj0 {
            Some(o) => {
                let rows = decode_tree(&o.data, hash)?;
                work = work.saturating_add(1 + rows.len());
                if rows.is_empty() && !dir.is_empty() {
                    return Err(Error::UnsupportedCapability(
                        "fast-export of nested empty trees",
                    ));
                }
                rows
            }
            None => Vec::new(),
        };
        let rows1 = match &obj1 {
            Some(o) => {
                let rows = decode_tree(&o.data, hash)?;
                work = work.saturating_add(1 + rows.len());
                if rows.is_empty() && !dir.is_empty() {
                    return Err(Error::UnsupportedCapability(
                        "fast-export of nested empty trees",
                    ));
                }
                rows
            }
            None => Vec::new(),
        };

        // Zero-allocation two-pointer merge over two Git-sorted trees.
        let mut i = 0usize;
        let mut j = 0usize;
        let mut charge_side = |side: usize, row: &tree::TreeEntry<'_>| -> Result<(), Error> {
            let len = dir.len() + row.name.len();
            let is_dir = row.mode == TreeMode::Tree;
            path_bytes[side] = path_bytes[side].saturating_add(len + 1);
            leaves[side] += usize::from(!is_dir);
            if len > MAX_PATH
                || path_bytes[side] > MAX_TREE_PATH_BYTES
                || leaves[side] > MAX_OBJECTS
            {
                return Err(invalid("fast-export tree path budget"));
            }
            Ok(())
        };
        let mut sub_pushes: Vec<(Vec<u8>, [Option<Oid>; 2])> = Vec::new();
        while i < rows0.len() || j < rows1.len() {
            let ord = match (rows0.get(i), rows1.get(j)) {
                (Some(a), Some(b)) => tree::compare(a, b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => break,
            };
            match ord {
                Ordering::Equal => {
                    let a = &rows0[i];
                    let b = &rows1[j];
                    i += 1;
                    j += 1;
                    charge_side(0, a)?;
                    charge_side(1, b)?;
                    let is_dir = a.mode == TreeMode::Tree;
                    if !full_snapshot && base_emitted && a.mode == b.mode && a.oid == b.oid {
                        continue;
                    }
                    let mut path = Vec::with_capacity(dir.len() + a.name.len() + 1);
                    path.extend_from_slice(&dir);
                    path.extend_from_slice(a.name);
                    if !native_component_ok(a.name) {
                        return Err(Error::InvalidPath(path));
                    }
                    if is_dir {
                        path.push(b'/');
                        sub_pushes.push((path, [Some(a.oid), Some(b.oid)]));
                    } else if a.mode != b.mode || a.oid != b.oid || full_snapshot {
                        delta.changed.push((path, (tree_mode_bits(b.mode), b.oid)));
                    }
                }
                Ordering::Less => {
                    let a = &rows0[i];
                    i += 1;
                    charge_side(0, a)?;
                    let mut path = Vec::with_capacity(dir.len() + a.name.len() + 1);
                    path.extend_from_slice(&dir);
                    path.extend_from_slice(a.name);
                    if !native_component_ok(a.name) {
                        return Err(Error::InvalidPath(path));
                    }
                    if a.mode == TreeMode::Tree {
                        path.push(b'/');
                        sub_pushes.push((path, [Some(a.oid), None]));
                    } else {
                        delta.removed.push(path);
                    }
                }
                Ordering::Greater => {
                    let b = &rows1[j];
                    j += 1;
                    charge_side(1, b)?;
                    let mut path = Vec::with_capacity(dir.len() + b.name.len() + 1);
                    path.extend_from_slice(&dir);
                    path.extend_from_slice(b.name);
                    if !native_component_ok(b.name) {
                        return Err(Error::InvalidPath(path));
                    }
                    if b.mode == TreeMode::Tree {
                        path.push(b'/');
                        sub_pushes.push((path, [None, Some(b.oid)]));
                    } else {
                        delta.changed.push((path, (tree_mode_bits(b.mode), b.oid)));
                    }
                }
            }
        }
        for item in sub_pushes.into_iter().rev() {
            pending.push(item);
        }
    }
    Ok((delta, work))
}

fn tag_target(hash: HashKind, bytes: &[u8]) -> Result<Oid, Error> {
    let line = bytes
        .split(|&byte| byte == b'\n')
        .next()
        .and_then(|line| line.strip_prefix(b"object "))
        .ok_or_else(|| invalid("tag without target object"))?;
    oid(hash, line)
}

fn write_field(output: &mut impl Write, prefix: &[u8], value: &[u8]) -> Result<(), Error> {
    output.write_all(prefix)?;
    output.write_all(value)?;
    output.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::{CommitRequest, InitOptions, Signature};

    #[test]
    fn fast_export_work_scales_with_history_and_shared_dense_subtree() -> Result<(), Error> {
        let mut work = Vec::new();
        for n in [8, 16, 32] {
            let root = tempfile::tempdir()?;
            let repo = crate::write::init(root.path(), &InitOptions::default())?;
            let blob = repo.write_blob(b"shared\n")?;
            let mut rows = String::new();
            for i in 0..n {
                rows.push_str(&format!("100644 blob {blob}\tfile-{i:02}\n"));
            }
            let shared = repo.mktree(rows.as_bytes(), false, false)?;
            let signature = Signature {
                name: b"Oracle".to_vec(),
                email: b"oracle@example.invalid".to_vec(),
                seconds: 1_700_000_000,
                offset_minutes: 0,
            };
            let request = CommitRequest {
                message: b"advance\n".to_vec(),
                author: signature.clone(),
                committer: signature,
                allow_empty: false,
            };
            let mut commits = Vec::new();
            for i in 0..n {
                let blob = repo.write_blob(format!("{i}\n").as_bytes())?;
                let rows = format!("040000 tree {shared}\tdense\n100644 blob {blob}\thot\n");
                let tree = repo.mktree(rows.as_bytes(), false, false)?;
                let parents = commits.last().copied().into_iter().collect::<Vec<_>>();
                commits.push(repo.commit_tree(tree, &parents, &request)?);
            }
            let db = repo.inner.local_object_database()?;
            let options = ExportOptions::default();
            let mut read = ReadSession::new(&db);
            read.expect_long_walk();
            let mut exporter = Exporter {
                hash: repo.object_hash(),
                read,
                options: &options,
                anonymous: None,
                marks: Marks::new(),
                imported: HashMap::with_hasher(FastBuildHasher),
                emitted: HashMap::with_hasher(FastBuildHasher),
                commit_trees: HashMap::with_hasher(FastBuildHasher),
                snapshots: Snapshots::default(),
                last_mark: 0,
                omitted: HashSet::with_hasher(FastBuildHasher),
                tags: HashMap::with_hasher(FastBuildHasher),
                single_tip: None,
                stream_started: false,
                workers: None,
                recent_trees: [None, None],
                work: 0,
            };
            let mut stream = Vec::new();
            exporter.history(
                commits
                    .last()
                    .ok_or_else(|| invalid("missing test commit"))?
                    .oid(),
                b"refs/heads/main",
                &mut stream,
                &mut std::io::sink(),
            )?;
            assert!(exporter.marks.is_empty());
            assert_eq!(exporter.emitted.len(), 2 * n + 1);
            assert!(exporter.snapshots.bytes < 128 * n);
            let clone = tempfile::tempdir()?;
            let clone = crate::write::init(clone.path(), &InitOptions::default())?;
            clone.fast_import(stream.as_slice(), &Default::default())?;
            assert_eq!(
                clone.inner.exact_ref_id(b"refs/heads/main")?,
                commits.last().map(|id| id.oid())
            );
            work.push(exporter.work);
        }
        eprintln!("fast-export work at n, 2n and 4n: {work:?}");
        for pair in work.windows(2) {
            assert!(pair[1] * 2 <= pair[0] * 5, "{work:?}");
        }
        Ok(())
    }
}
