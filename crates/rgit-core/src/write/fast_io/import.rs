use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque, btree_map::Entry},
    fs::File,
    io::{BufRead, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
};

use rgit_kernel::{
    object::identity_forbidden_byte,
    oid::{HashKind, ObjectKind, Oid},
    refname::validate_refname,
    tree::{self, TreeEntry},
};

use crate::{
    Error, ObjectId, Repository,
    fsx::Anchor,
    inspection::{decode_tree, encode_tree, tree_mode, tree_mode_bits, validate_path},
    plumbing::split_once,
    store::{
        loose,
        odb::{Object, ObjectDatabase, ReadSession},
        pack::{
            transfer::{encode_index_from_sorted, full_object_header},
            write::HEADER,
        },
    },
    transport::{self, quarantine::Quarantine},
    write::{RefAction, RefEdit, RefExpectation, failpoint, hash_object, object::compress_with},
};

use super::{
    FastBuildHasher, MAX_DATA, MAX_LINE, MAX_OBJECTS, MAX_PATH, MAX_TREE_PATH_BYTES, Marks, OidKey,
    SignedTags, Tree, data, invalid, line, load_marks, mark, oid, path, write_marks,
};

const MAX_COMMANDS: usize = 10_000_000;
const MAX_REFS: usize = 16_384;
const MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const OBJECT_CACHE_BYTES: usize = 32 * 1024 * 1024;
const TREE_CACHE_LIMIT: usize = 8;

#[derive(Default)]
pub struct ImportOptions<'a> {
    pub force: bool,
    pub require_done: bool,
    pub import_marks: Option<&'a Path>,
    pub import_marks_if_exists: Option<&'a Path>,
    pub export_marks: Option<&'a Path>,
    /// How commit signatures in the stream are handled.
    pub signed_commits: SignedCommits,
    /// Import defaults to verbatim, unlike export which defaults to abort.
    pub signed_tags: Option<SignedTags>,
}

/// `fast-import --signed-commits=<mode>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SignedCommits {
    #[default]
    Verbatim,
    WarnVerbatim,
    Strip,
    WarnStrip,
    Abort,
}

#[derive(Debug, Default)]
pub struct ImportStats {
    pub objects: usize,
    pub refs: usize,
    pub quiet: bool,
    pub show_stats: bool,
    /// Warnings Git prints while importing, in stream order.
    pub warnings: Vec<Vec<u8>>,
}

/// Deterministic work counters recorded during `fast_import` for scaling audits.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FastImportWork {
    pub tree_encodes: usize,
    pub tree_expansions: usize,
    pub staged_objects: usize,
    pub pack_readbacks: usize,
}

std::thread_local! {
    static LAST_IMPORT_WORK: std::cell::Cell<FastImportWork> =
        const { std::cell::Cell::new(FastImportWork {
            tree_encodes: 0,
            tree_expansions: 0,
            staged_objects: 0,
            pack_readbacks: 0,
        }) };
}

#[doc(hidden)]
pub fn last_fast_import_work() -> FastImportWork {
    LAST_IMPORT_WORK.get()
}

impl Repository {
    pub fn fast_import(
        &self,
        mut input: impl BufRead,
        options: &ImportOptions<'_>,
    ) -> Result<ImportStats, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let hash = self.object_hash();
        let common = self.common_anchor()?;
        crate::write::object::check_object_store(&common)?;
        let objects = common.sub(b"objects")?;
        objects.sub(b"pack")?;
        if common.lstat(b"shallow")?.is_some()
            || !crate::replace::for_reads(&self.inner)?.is_empty()
        {
            return Err(Error::UnsupportedCapability(
                "fast-import with shallow history or replacement refs",
            ));
        }
        let db = self.inner.local_object_database()?;
        let loaded_marks = match (options.import_marks, options.import_marks_if_exists) {
            (Some(_), Some(_)) => return Err(invalid("conflicting import marks options")),
            (None, Some(path)) => match load_marks(Some(path), hash) {
                Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => Marks::new(),
                result => result?,
            },
            (path, None) => load_marks(path, hash)?,
        };
        let mut read = ReadSession::new(&db);
        read.expect_long_walk();
        for &id in loaded_marks.values() {
            if !read.contains_local(id)? {
                return Err(Error::MissingObject(id.into()));
            }
        }
        let mut marks: HashMap<u32, Oid, FastBuildHasher> =
            HashMap::with_capacity_and_hasher(loaded_marks.len(), FastBuildHasher);
        marks.extend(loaded_marks);

        let mut importer = Importer {
            repo: self,
            db: &db,
            read,
            objects: &objects,
            stage: None,
            staged: HashMap::with_hasher(FastBuildHasher),
            object_cache: HashMap::with_hasher(FastBuildHasher),
            object_cache_bytes: 0,
            commit_trees: HashMap::with_hasher(FastBuildHasher),
            tree_cache: VecDeque::with_capacity(TREE_CACHE_LIMIT),
            external_roots: Vec::new(),
            marks,
            refs: BTreeMap::new(),
            bytes: 0,
            commands: 0,
            stats: ImportStats::default(),
            signed_commits: options.signed_commits,
            signed_tags: options.signed_tags.unwrap_or(SignedTags::Verbatim),
            work: FastImportWork::default(),
        };
        let mut require_done = options.require_done;
        let mut pending = None;
        let mut started = false;
        loop {
            let command = match pending.take() {
                Some(command) => Some(command),
                None => next(&mut input, &mut importer.commands)?,
            };
            let Some(command) = command else {
                if require_done {
                    return Err(invalid("fast-import stream is missing done"));
                }
                break;
            };
            let (kind, field) = split_once(&command, b' ').unwrap_or((&command, b""));
            match kind {
                b"" if command.is_empty() => continue,
                b"blob" if field.is_empty() => {
                    importer.blob(&mut input)?;
                }
                b"commit" => pending = importer.commit(&mut input, field)?,
                b"tag" => importer.tag(&mut input, field)?,
                b"reset" => pending = importer.reset(&mut input, field)?,
                b"checkpoint" if field.is_empty() => importer.publish(options)?,
                b"done" if field.is_empty() => break,
                b"feature" if !started => match field {
                    b"done" => require_done = true,
                    b"date-format=raw" => {}
                    b"force" if options.force => {}
                    _ => return Err(Error::UnsupportedCapability("fast-import stream feature")),
                },
                b"option" if !started => match field {
                    b"git quiet" => importer.stats.quiet = true,
                    b"git stats" => importer.stats.show_stats = true,
                    field if !field.starts_with(b"git ") => {}
                    _ => return Err(Error::UnsupportedCapability("fast-import stream option")),
                },
                _ => return Err(invalid("unknown or misplaced fast-import command")),
            }
            started |= !matches!(kind, b"feature" | b"option");
        }
        importer.publish(options)?;
        LAST_IMPORT_WORK.set(importer.work);
        Ok(importer.stats)
    }
}

#[derive(Clone, Copy)]
struct StagedRecord {
    kind: ObjectKind,
    offset: u64,
    record_len: usize,
    crc: u32,
}

struct PackStage<'a> {
    quarantine: Quarantine<'a>,
    writer: BufWriter<File>,
    offset: u64,
    compressor: zlib_rs::Deflate,
    z_scratch: Vec<u8>,
    record_buf: Vec<u8>,
}

/// Incremental hierarchical directory tree with dirty-node tracking so linear
/// commits only re-encode modified directories instead of rebuilding all trees.
#[derive(Clone)]
struct DirNode {
    oid: Option<Oid>,
    entries: BTreeMap<Vec<u8>, DirEntry>,
    explicit_empty: bool,
}

#[derive(Clone)]
enum DirEntry {
    Leaf { mode: u32, oid: Oid },
    Dir(DirNode),
    LazyTree(Oid),
}

impl DirNode {
    fn empty() -> Self {
        Self {
            oid: None,
            entries: BTreeMap::new(),
            explicit_empty: false,
        }
    }

    fn clear(&mut self) {
        self.oid = None;
        self.entries.clear();
        self.explicit_empty = false;
    }

    fn count_budget(&self, prefix_len: usize, leaves: &mut usize, path_bytes: &mut usize) -> bool {
        for (name, entry) in &self.entries {
            let full_len = if prefix_len == 0 {
                name.len()
            } else {
                prefix_len + 1 + name.len()
            };
            if full_len > MAX_PATH {
                return false;
            }
            match entry {
                DirEntry::Leaf { .. } => {
                    *leaves += 1;
                    *path_bytes = path_bytes.saturating_add(full_len + 1);
                    if *leaves > MAX_OBJECTS || *path_bytes > MAX_TREE_PATH_BYTES {
                        return false;
                    }
                }
                DirEntry::Dir(sub) => {
                    if sub.entries.is_empty() && sub.explicit_empty {
                        *leaves += 1;
                        *path_bytes = path_bytes.saturating_add(full_len + 1);
                        if *leaves > MAX_OBJECTS || *path_bytes > MAX_TREE_PATH_BYTES {
                            return false;
                        }
                    } else if !sub.count_budget(full_len, leaves, path_bytes) {
                        return false;
                    }
                }
                DirEntry::LazyTree(_) => {}
            }
        }
        true
    }
}

struct Importer<'a> {
    signed_tags: SignedTags,
    signed_commits: SignedCommits,
    repo: &'a Repository,
    db: &'a ObjectDatabase,
    read: ReadSession<&'a ObjectDatabase>,
    objects: &'a Anchor,
    stage: Option<PackStage<'a>>,
    staged: HashMap<OidKey, StagedRecord, FastBuildHasher>,
    object_cache: HashMap<OidKey, (ObjectKind, Vec<u8>), FastBuildHasher>,
    object_cache_bytes: usize,
    commit_trees: HashMap<OidKey, Oid, FastBuildHasher>,
    tree_cache: VecDeque<(Oid, DirNode)>,
    external_roots: Vec<(Oid, Option<ObjectKind>)>,
    marks: HashMap<u32, Oid, FastBuildHasher>,
    refs: BTreeMap<Vec<u8>, RefState>,
    bytes: u64,
    commands: usize,
    stats: ImportStats,
    work: FastImportWork,
}

struct RefState {
    before: Option<Oid>,
    current: Option<Oid>,
}

impl Importer<'_> {
    fn hash(&self) -> HashKind {
        self.repo.object_hash()
    }

    fn stage(&mut self, kind: ObjectKind, bytes: &[u8]) -> Result<Oid, Error> {
        if bytes.len() > MAX_DATA {
            return Err(invalid("fast-import object size limit"));
        }
        let id = hash_object(self.hash(), kind.into(), bytes)?.oid();
        if self.staged.contains_key(&OidKey(id)) {
            return Ok(id);
        }
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        if self.staged.len() >= MAX_OBJECTS || self.bytes > MAX_BYTES {
            return Err(invalid("fast-import quarantine size limit"));
        }
        let stage = match &mut self.stage {
            Some(stage) => stage,
            entry @ None => {
                let quarantine = Quarantine::new(self.objects).map_err(transport_error)?;
                let file = quarantine.create_pack().map_err(transport_error)?;
                let mut writer = BufWriter::with_capacity(256 * 1024, file);
                writer.write_all(HEADER)?;
                writer.write_all(&0u32.to_be_bytes())?;
                entry.insert(PackStage {
                    quarantine,
                    writer,
                    offset: 12,
                    compressor: zlib_rs::Deflate::new(1, true, 15),
                    z_scratch: vec![0u8; 64 * 1024],
                    record_buf: Vec::with_capacity(4096),
                })
            }
        };
        stage.record_buf.clear();
        full_object_header(&mut stage.record_buf, kind, bytes.len());
        stage.compressor.reset();
        compress_with(
            &mut stage.record_buf,
            b"",
            bytes,
            &mut stage.compressor,
            &mut stage.z_scratch,
        )?;
        let record_len = stage.record_buf.len();
        let next_offset = stage
            .offset
            .checked_add(record_len as u64)
            .filter(|&end| end <= MAX_BYTES)
            .ok_or_else(|| invalid("fast-import quarantine size limit"))?;
        let crc = crc32fast::hash(&stage.record_buf);
        stage.writer.write_all(&stage.record_buf)?;
        let record_offset = stage.offset;
        stage.offset = next_offset;

        self.staged.insert(
            OidKey(id),
            StagedRecord {
                kind,
                offset: record_offset,
                record_len,
                crc,
            },
        );
        self.work.staged_objects += 1;

        if matches!(kind, ObjectKind::Commit | ObjectKind::Tree | ObjectKind::Tag)
            && bytes.len() <= OBJECT_CACHE_BYTES / 4
        {
            if self.object_cache_bytes.saturating_add(bytes.len()) > OBJECT_CACHE_BYTES {
                self.object_cache.clear();
                self.object_cache_bytes = 0;
            }
            self.object_cache_bytes += bytes.len();
            self.object_cache.insert(OidKey(id), (kind, bytes.to_vec()));
        }
        Ok(id)
    }

    fn staged_kind(&self, id: Oid) -> Option<ObjectKind> {
        self.staged.get(&OidKey(id)).map(|rec| rec.kind)
    }

    fn object(&mut self, id: Oid) -> Result<Object, Error> {
        if let Some((kind, data)) = self.object_cache.get(&OidKey(id)) {
            return Ok(Object {
                kind: *kind,
                data: data.clone(),
            });
        }
        if let Some(&rec) = self.staged.get(&OidKey(id)) {
            let stage = self
                .stage
                .as_mut()
                .ok_or_else(|| invalid("fast-import quarantined object missing"))?;
            stage.writer.flush()?;
            self.work.pack_readbacks += 1;
            let obj = read_staged_pack_record(&stage.quarantine, id, rec)?;
            return Ok(obj);
        }
        let obj = self.read.read(id)?;
        if obj.kind != ObjectKind::Blob {
            self.external_roots.push((id, Some(obj.kind)));
        }
        Ok(obj)
    }

    fn require(&mut self, id: Oid, kind: ObjectKind) -> Result<Object, Error> {
        let object = self.object(id)?;
        if object.kind != kind {
            return Err(Error::UnexpectedKind {
                expected: kind.into(),
                actual: object.kind.into(),
            });
        }
        Ok(object)
    }

    fn require_kind(&mut self, id: Oid, expected: ObjectKind) -> Result<(), Error> {
        if let Some(actual) = self.staged_kind(id) {
            if actual != expected {
                return Err(Error::UnexpectedKind {
                    expected: expected.into(),
                    actual: actual.into(),
                });
            }
            return Ok(());
        }
        let object = self.require(id, expected)?;
        let _ = object;
        Ok(())
    }

    fn record_mark(&mut self, key: Option<u32>, id: Oid) -> Result<(), Error> {
        if let Some(key) = key {
            if self.marks.len() == MAX_OBJECTS && !self.marks.contains_key(&key) {
                return Err(invalid("fast-import mark count limit"));
            }
            self.marks.insert(key, id);
        }
        Ok(())
    }

    /// A `from` operand. As in Git, the null object ID starts the branch
    /// over without a parent, or deletes it when nothing is committed.
    fn start_point(&mut self, raw: &[u8]) -> Result<Option<Oid>, Error> {
        if raw.len() == 2 * self.hash().byte_len() && raw.iter().all(|&byte| byte == b'0') {
            return Ok(None);
        }
        self.reference(raw).map(Some)
    }

    fn reference(&mut self, raw: &[u8]) -> Result<Oid, Error> {
        if raw.starts_with(b":") {
            return self
                .marks
                .get(&mark(raw)?)
                .copied()
                .ok_or_else(|| invalid("undefined fast-import mark"));
        }
        if let Ok(id) = oid(self.hash(), raw) {
            return Ok(id);
        }
        if let Some(state) = self.refs.get(raw) {
            return state
                .current
                .ok_or_else(|| invalid("unset fast-import ref"));
        }
        let refname = raw.strip_suffix(b"^0").unwrap_or(raw);
        if refname != raw {
            return self.repo.resolve(crate::BStr::new(raw)).map(ObjectId::oid);
        }
        self.repo.resolve(crate::BStr::new(raw)).map(ObjectId::oid)
    }

    fn ref_state(&mut self, name: &[u8]) -> Result<&mut RefState, Error> {
        if !name.starts_with(b"refs/") || name.len() > 1024 {
            return Err(Error::InvalidRefName(name.to_vec()));
        }
        validate_refname(name)?;
        let full = self.refs.len() >= MAX_REFS;
        match self.refs.entry(name.to_vec()) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                if full {
                    return Err(invalid("fast-import reference count limit"));
                }
                let before = self.repo.inner.exact_ref_id(name)?;
                // Fast-import's new branch state starts empty. Importers can
                // explicitly start from the stored branch with <ref>^0.
                Ok(entry.insert(RefState {
                    before,
                    current: None,
                }))
            }
        }
    }

    fn blob(&mut self, input: &mut impl BufRead) -> Result<(), Error> {
        let header = self.headers(input, false, false)?;
        let id = self.stage(ObjectKind::Blob, &header.data)?;
        self.record_mark(header.mark, id)
    }

    fn reset(&mut self, input: &mut impl BufRead, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.ref_state(name)?;
        let mut command = next(input, &mut self.commands)?;
        let target = match command
            .as_deref()
            .and_then(|line| line.strip_prefix(b"from "))
        {
            Some(target) => {
                let id = self.start_point(target)?;
                if let Some(id) = id
                    && self.staged_kind(id).is_none()
                {
                    self.object(id)?;
                }
                command = next(input, &mut self.commands)?;
                id
            }
            None => None,
        };
        self.ref_state(name)?.current = target;
        Ok(command)
    }

    fn tag(&mut self, input: &mut impl BufRead, name: &[u8]) -> Result<(), Error> {
        let reference = [b"refs/tags/".as_slice(), name].concat();
        self.ref_state(&reference)?;
        let mut field = required(input, &mut self.commands)?;
        let key = if let Some(raw) = field.strip_prefix(b"mark ") {
            let key = mark(raw)?;
            field = required(input, &mut self.commands)?;
            Some(key)
        } else {
            None
        };
        let target = self.reference(
            field
                .strip_prefix(b"from ")
                .ok_or_else(|| invalid("tag requires from"))?,
        )?;
        let kind = match self.staged_kind(target) {
            Some(kind) => kind,
            None => self.object(target)?.kind,
        };
        let header = self.headers(input, false, true)?;
        let mut bytes = Vec::with_capacity(128 + header.data.len());
        writeln!(
            bytes,
            "object {}\ntype {}",
            ObjectId::from(target),
            crate::ObjectKind::from(kind).as_str()
        )?;
        field_bytes(&mut bytes, b"tag ", name)?;
        if let Some(tagger) = header.committer {
            field_bytes(&mut bytes, b"tagger ", &tagger)?;
        }
        bytes.push(b'\n');
        let mut message = header.data.as_slice();
        if let Some(offset) = super::signature_start(message) {
            let warning = match self.signed_tags {
                SignedTags::Abort => {
                    return Err(invalid(
                        "encountered signed tag; use --signed-tags=<mode> to handle it",
                    ));
                }
                SignedTags::WarnStrip => Some(b"stripping a tag signature".as_slice()),
                SignedTags::WarnVerbatim => Some(b"importing a tag signature verbatim".as_slice()),
                SignedTags::Strip | SignedTags::Verbatim => None,
            };
            if let Some(prefix) = warning {
                self.stats
                    .warnings
                    .push([prefix, b" for tag '", name, b"'"].concat());
            }
            if matches!(self.signed_tags, SignedTags::Strip | SignedTags::WarnStrip) {
                message = &message[..offset];
            }
        }
        bytes.extend_from_slice(message);
        let id = self.stage(ObjectKind::Tag, &bytes)?;
        self.record_mark(key, id)?;
        self.ref_state(&reference)?.current = Some(id);
        Ok(())
    }

    fn take_or_clone_cached_tree(&mut self, tree_oid: Oid, prefer_take: bool) -> Option<DirNode> {
        let pos = self
            .tree_cache
            .iter()
            .position(|(oid, _)| *oid == tree_oid)?;
        if prefer_take && pos == self.tree_cache.len() - 1 {
            self.tree_cache.pop_back().map(|(_, node)| node)
        } else {
            Some(self.tree_cache[pos].1.clone())
        }
    }

    fn remember_tree(&mut self, tree_oid: Oid, node: DirNode) {
        if let Some(pos) = self.tree_cache.iter().position(|(oid, _)| *oid == tree_oid) {
            self.tree_cache.remove(pos);
        } else if self.tree_cache.len() >= TREE_CACHE_LIMIT {
            self.tree_cache.pop_front();
        }
        self.tree_cache.push_back((tree_oid, node));
    }

    fn decode_dir_node(&mut self, tree_oid: Oid, dir_prefix: &[u8]) -> Result<DirNode, Error> {
        self.work.tree_expansions += 1;
        let object = self.require(tree_oid, ObjectKind::Tree)?;
        let rows = decode_tree(&object.data, self.hash())?;
        let mut entries = BTreeMap::new();
        for row in rows {
            let full = join_path(dir_prefix, row.name);
            if full.len() > MAX_PATH {
                return Err(invalid("fast-import tree path budget"));
            }
            validate_path(&full)?;
            let mode = tree_mode_bits(row.mode);
            if mode == 0o040000 {
                entries.insert(row.name.to_vec(), DirEntry::LazyTree(row.oid));
            } else {
                entries.insert(
                    row.name.to_vec(),
                    DirEntry::Leaf {
                        mode,
                        oid: row.oid,
                    },
                );
            }
        }
        Ok(DirNode {
            oid: Some(tree_oid),
            entries,
            explicit_empty: false,
        })
    }

    fn flush_dir_node(&mut self, node: &mut DirNode) -> Result<Oid, Error> {
        if let Some(oid) = node.oid {
            return Ok(oid);
        }
        let mut children: Vec<(rgit_kernel::tree::TreeMode, Vec<u8>, Oid)> =
            Vec::with_capacity(node.entries.len());
        for (name, entry) in &mut node.entries {
            match entry {
                DirEntry::Leaf { mode, oid } => {
                    children.push((tree_mode(*mode)?, name.clone(), *oid));
                }
                DirEntry::LazyTree(oid) => {
                    children.push((tree_mode(0o040000)?, name.clone(), *oid));
                }
                DirEntry::Dir(sub) => {
                    let sub_oid = self.flush_dir_node(sub)?;
                    children.push((tree_mode(0o040000)?, name.clone(), sub_oid));
                }
            }
        }
        let mut tree_entries: Vec<TreeEntry<'_>> = children
            .iter()
            .map(|(mode, name, oid)| TreeEntry {
                mode: *mode,
                name: name.as_slice(),
                oid: *oid,
            })
            .collect();
        tree_entries.sort_unstable_by(tree::compare);
        let encoded = encode_tree(&tree_entries, self.hash())?;
        self.work.tree_encodes += 1;
        let oid = self.stage(ObjectKind::Tree, &encoded)?;
        node.oid = Some(oid);
        Ok(oid)
    }

    fn dir_set_entry(
        &mut self,
        node: &mut DirNode,
        components: &[&[u8]],
        prefix: &[u8],
        new_entry: DirEntry,
    ) -> Result<(), Error> {
        node.oid = None;
        node.explicit_empty = false;
        let Some((&first, rest)) = components.split_first() else {
            return Ok(());
        };
        if rest.is_empty() {
            node.entries.insert(first.to_vec(), new_entry);
            return Ok(());
        }
        let next_prefix = join_path(prefix, first);
        let need_expand = match node.entries.get(first) {
            Some(DirEntry::LazyTree(sub_oid)) => Some(*sub_oid),
            _ => None,
        };
        if let Some(sub_oid) = need_expand {
            let expanded = self.decode_dir_node(sub_oid, &next_prefix)?;
            node.entries
                .insert(first.to_vec(), DirEntry::Dir(expanded));
        } else if !matches!(node.entries.get(first), Some(DirEntry::Dir(_))) {
            // Replaces any existing file leaf at an ancestor component (like remove_ancestors).
            node.entries
                .insert(first.to_vec(), DirEntry::Dir(DirNode::empty()));
        }
        if let Some(DirEntry::Dir(child)) = node.entries.get_mut(first) {
            self.dir_set_entry(child, rest, &next_prefix, new_entry)?;
        }
        Ok(())
    }

    fn dir_remove_entry(
        &mut self,
        node: &mut DirNode,
        components: &[&[u8]],
        prefix: &[u8],
    ) -> Result<bool, Error> {
        let Some((&first, rest)) = components.split_first() else {
            return Ok(false);
        };
        if rest.is_empty() {
            if node.entries.remove(first).is_some() {
                node.oid = None;
                return Ok(true);
            }
            return Ok(false);
        }
        let next_prefix = join_path(prefix, first);
        let need_expand = match node.entries.get(first) {
            Some(DirEntry::LazyTree(sub_oid)) => Some(*sub_oid),
            Some(DirEntry::Dir(_)) => None,
            _ => return Ok(false),
        };
        if let Some(sub_oid) = need_expand {
            let expanded = self.decode_dir_node(sub_oid, &next_prefix)?;
            node.entries
                .insert(first.to_vec(), DirEntry::Dir(expanded));
        }
        let (removed, prune_child) = match node.entries.get_mut(first) {
            Some(DirEntry::Dir(child)) => {
                let r = self.dir_remove_entry(child, rest, &next_prefix)?;
                (r, child.entries.is_empty() && !child.explicit_empty)
            }
            _ => (false, false),
        };
        if removed {
            node.oid = None;
            if prune_child {
                node.entries.remove(first);
            }
        }
        Ok(removed)
    }

    fn dir_get_entry(
        &mut self,
        node: &mut DirNode,
        components: &[&[u8]],
        prefix: &[u8],
    ) -> Result<Option<DirEntry>, Error> {
        let Some((&first, rest)) = components.split_first() else {
            return Ok(None);
        };
        if rest.is_empty() {
            return Ok(node.entries.get(first).cloned());
        }
        let next_prefix = join_path(prefix, first);
        let need_expand = match node.entries.get(first) {
            Some(DirEntry::LazyTree(sub_oid)) => Some(*sub_oid),
            Some(DirEntry::Dir(_)) => None,
            _ => return Ok(None),
        };
        if let Some(sub_oid) = need_expand {
            let expanded = self.decode_dir_node(sub_oid, &next_prefix)?;
            node.entries
                .insert(first.to_vec(), DirEntry::Dir(expanded));
        }
        match node.entries.get_mut(first) {
            Some(DirEntry::Dir(child)) => self.dir_get_entry(child, rest, &next_prefix),
            _ => Ok(None),
        }
    }

    fn flatten_dir_node(
        &mut self,
        node: &DirNode,
        prefix: &[u8],
        out: &mut Tree,
        path_bytes: &mut usize,
    ) -> Result<(), Error> {
        for (name, entry) in &node.entries {
            let full = join_path(prefix, name);
            match entry {
                DirEntry::Leaf { mode, oid } => {
                    insert(out, full, (*mode, *oid), path_bytes)?;
                }
                DirEntry::LazyTree(sub_oid) => {
                    self.expand(*sub_oid, full, out, path_bytes)?;
                }
                DirEntry::Dir(sub) => {
                    if sub.entries.is_empty() && sub.explicit_empty {
                        let empty_oid =
                            self.stage(ObjectKind::Tree, &encode_tree(&[], self.hash())?)?;
                        insert(out, full, (0o040000, empty_oid), path_bytes)?;
                    } else {
                        self.flatten_dir_node(sub, &full, out, path_bytes)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn commit(&mut self, input: &mut impl BufRead, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let previous = self.ref_state(name)?.current;
        let header = self.headers(input, true, false)?;
        let committer = header
            .committer
            .as_deref()
            .ok_or_else(|| invalid("commit requires committer"))?;
        let author = header.author.as_deref().unwrap_or(committer);
        let mut command = next(input, &mut self.commands)?;
        let from = match command
            .as_deref()
            .and_then(|line| line.strip_prefix(b"from "))
        {
            Some(target) => {
                let id = self.start_point(target)?;
                command = next(input, &mut self.commands)?;
                id
            }
            None => previous,
        };
        let mut parents: Vec<_> = from.into_iter().collect();
        while let Some(merge) = command
            .as_deref()
            .and_then(|line| line.strip_prefix(b"merge "))
        {
            if parents.len() == 1024 {
                return Err(invalid("fast-import commit parent count limit"));
            }
            let id = self.reference(merge)?;
            if !parents.contains(&id) {
                parents.push(id);
            }
            command = next(input, &mut self.commands)?;
        }
        let parent_tree_oid = match from {
            Some(id) => {
                self.require_kind(id, ObjectKind::Commit)?;
                if let Some(&tree_id) = self.commit_trees.get(&OidKey(id)) {
                    Some(tree_id)
                } else {
                    let parent = self.require(id, ObjectKind::Commit)?;
                    let tree_id = commit_tree(self.hash(), &parent.data)?;
                    self.commit_trees.insert(OidKey(id), tree_id);
                    Some(tree_id)
                }
            }
            None => None,
        };
        for &id in parents.iter().skip(usize::from(from.is_some())) {
            self.require_kind(id, ObjectKind::Commit)?;
        }

        let prefer_take = from.is_some() && from == previous;
        let mut dir_tree = if command.as_deref() == Some(b"deleteall") {
            DirNode::empty()
        } else if let Some(tree_id) = parent_tree_oid {
            if let Some(cached) = self.take_or_clone_cached_tree(tree_id, prefer_take) {
                cached
            } else if self.staged_kind(tree_id) == Some(ObjectKind::Tree) {
                self.decode_dir_node(tree_id, b"")?
            } else {
                // External ODB tree: expand and validate all paths once.
                let mut flat = Tree::new();
                let mut path_bytes = 0;
                self.expand(tree_id, Vec::new(), &mut flat, &mut path_bytes)?;
                let mut root = DirNode::empty();
                for (p, (mode, id)) in flat {
                    let comps: Vec<&[u8]> = p.split(|&b| b == b'/').collect();
                    let entry = if mode == 0o040000 {
                        DirEntry::Dir(DirNode {
                            oid: Some(id),
                            entries: BTreeMap::new(),
                            explicit_empty: true,
                        })
                    } else {
                        DirEntry::Leaf { mode, oid: id }
                    };
                    self.dir_set_entry(&mut root, &comps, b"", entry)?;
                }
                root.oid = Some(tree_id);
                root
            }
        } else {
            DirNode::empty()
        };

        let mut flat_notes: Option<(Tree, usize)> = None;
        let mut mutated = false;
        while let Some(field) = command.as_deref() {
            if field == b"" {
                command = None;
                break;
            }
            if field == b"deleteall" {
                if let Some((flat, path_bytes)) = &mut flat_notes {
                    flat.clear();
                    *path_bytes = 0;
                    flat_notes = None;
                }
                dir_tree.clear();
                mutated = true;
            } else if let Some(spec) = field.strip_prefix(b"N ") {
                let (flat, path_bytes) = match &mut flat_notes {
                    Some(state) => state,
                    slot @ None => {
                        let mut flat = Tree::new();
                        let mut pb = 0;
                        self.flatten_dir_node(&dir_tree, b"", &mut flat, &mut pb)?;
                        slot.insert((flat, pb))
                    }
                };
                self.note(input, flat, spec, path_bytes)?;
                mutated = true;
            } else if let Some(pathname) = field.strip_prefix(b"D ") {
                let (target, _) = path(pathname, true)?;
                if let Some((flat, _)) = &mut flat_notes {
                    remove(flat, &target);
                } else {
                    let comps: Vec<&[u8]> = target.split(|&b| b == b'/').collect();
                    self.dir_remove_entry(&mut dir_tree, &comps, b"")?;
                }
                mutated = true;
            } else if let Some(spec) = field.strip_prefix(b"M ") {
                if let Some((flat, path_bytes)) = &mut flat_notes {
                    self.modify(input, flat, spec, path_bytes)?;
                } else {
                    self.modify_dir(input, &mut dir_tree, spec)?;
                }
                mutated = true;
            } else if let Some(spec) = field
                .strip_prefix(b"R ")
                .or_else(|| field.strip_prefix(b"C "))
            {
                let (source, rest) = path(spec, false)?;
                let rest = rest
                    .strip_prefix(b" ")
                    .ok_or_else(|| invalid("missing copy or rename destination"))?;
                let (destination, _) = path(rest, true)?;
                let is_rename = field.starts_with(b"R ");
                if let Some((flat, path_bytes)) = &mut flat_notes {
                    copy(flat, &source, &destination, is_rename, path_bytes)?;
                } else {
                    self.copy_dir(&mut dir_tree, &source, &destination, is_rename)?;
                }
                mutated = true;
            } else {
                break;
            }
            command = next(input, &mut self.commands)?;
        }

        let root_oid = if let Some((mut flat, _)) = flat_notes {
            balance_notes(&mut flat, self.hash())?;
            let tree_entries: Vec<_> = flat
                .iter()
                .map(|(path, &(mode, id))| (path.as_slice(), mode, id.into()))
                .collect();
            let plan = Repository::plan_trees(self.hash(), &tree_entries)?;
            for (_, bytes) in plan.objects {
                self.work.tree_encodes += 1;
                self.stage(ObjectKind::Tree, &bytes)?;
            }
            plan.root.oid()
        } else {
            if mutated {
                let mut leaves = 0;
                let mut path_bytes = 0;
                if !dir_tree.count_budget(0, &mut leaves, &mut path_bytes) {
                    return Err(invalid("fast-import tree path budget"));
                }
            }
            let oid = self.flush_dir_node(&mut dir_tree)?;
            self.remember_tree(oid, dir_tree);
            oid
        };

        let mut bytes = Vec::with_capacity(256 + header.data.len());
        writeln!(bytes, "tree {}", ObjectId::from(root_oid))?;
        for parent in parents {
            writeln!(bytes, "parent {}", ObjectId::from(parent))?;
        }
        field_bytes(&mut bytes, b"author ", author)?;
        field_bytes(&mut bytes, b"committer ", committer)?;
        if let Some(encoding) = header.encoding {
            field_bytes(&mut bytes, b"encoding ", &encoding)?;
        }
        // Kept signatures go SHA-1 first, each payload line continued with
        // a space, as Git's importer lays them out.
        for (name, payload) in header.signatures.values() {
            bytes.extend_from_slice(name);
            bytes.push(b' ');
            for &byte in payload {
                bytes.push(byte);
                if byte == b'\n' {
                    bytes.push(b' ');
                }
            }
            bytes.push(b'\n');
        }
        bytes.push(b'\n');
        bytes.extend_from_slice(&header.data);
        let id = self.stage(ObjectKind::Commit, &bytes)?;
        self.commit_trees.insert(OidKey(id), root_oid);
        self.record_mark(header.mark, id)?;
        self.ref_state(name)?.current = Some(id);
        Ok(command)
    }

    fn inline_blob(&mut self, input: &mut impl BufRead) -> Result<Oid, Error> {
        let header = required(input, &mut self.commands)?;
        let payload = header
            .strip_prefix(b"data ")
            .ok_or_else(|| invalid("inline blob requires data"))?;
        self.stage(ObjectKind::Blob, &data(input, payload)?)
    }

    fn note(
        &mut self,
        input: &mut impl BufRead,
        tree: &mut Tree,
        spec: &[u8],
        path_bytes: &mut usize,
    ) -> Result<(), Error> {
        let (dataref, target) =
            split_once(spec, b' ').ok_or_else(|| invalid("missing fast-import note target"))?;
        let target = self.reference(target)?;
        self.require_kind(target, ObjectKind::Commit)?;
        // The parent may already be fanned out. Look up each possible split
        // directly so a batch of N commands never rescans the whole tree.
        let key = target.to_hex()?;
        let mut path = key.clone();
        for level in 0..self.hash().byte_len() {
            tree.remove(&path);
            if level + 1 == self.hash().byte_len() {
                break;
            }
            path.insert(3 * level + 2, b'/');
            let prefix = &path[..3 * (level + 1)];
            if tree
                .range(prefix.to_vec()..)
                .next()
                .is_none_or(|(p, _)| !p.starts_with(prefix))
            {
                break;
            }
        }
        if dataref.len() == key.len() && dataref.iter().all(|&b| b == b'0') {
            return Ok(());
        }
        let blob = if dataref == b"inline" {
            self.inline_blob(input)?
        } else if dataref.starts_with(b":") {
            self.reference(dataref)?
        } else {
            oid(self.hash(), dataref)?
        };
        self.require_kind(blob, ObjectKind::Blob)?;
        insert(tree, key, (0o100644, blob), path_bytes)
    }

    fn modify_dir(
        &mut self,
        input: &mut impl BufRead,
        dir_tree: &mut DirNode,
        spec: &[u8],
    ) -> Result<(), Error> {
        let (mode, rest) =
            split_once(spec, b' ').ok_or_else(|| invalid("missing fast-import modify mode"))?;
        let (reference, name) = split_once(rest, b' ')
            .ok_or_else(|| invalid("missing fast-import modify reference"))?;
        let (mode, kind) = match mode {
            b"644" | b"100644" => (0o100644, Some(ObjectKind::Blob)),
            b"755" | b"100755" => (0o100755, Some(ObjectKind::Blob)),
            b"120000" => (0o120000, Some(ObjectKind::Blob)),
            b"160000" => (0o160000, None),
            b"040000" | b"40000" => (0o040000, Some(ObjectKind::Tree)),
            _ => return Err(invalid("invalid fast-import modify mode")),
        };
        let name = if mode == 0o040000 && matches!(name, b"\"\"" | b"") {
            Vec::new()
        } else {
            path(name, true)?.0
        };
        let id = if reference == b"inline" && kind == Some(ObjectKind::Blob) {
            self.inline_blob(input)?
        } else {
            self.reference(reference)?
        };
        if kind == Some(ObjectKind::Tree) {
            // Validate subtree contents and paths (same semantics as expand()).
            let mut flat = Tree::new();
            let mut path_bytes = 0;
            self.expand(id, name.clone(), &mut flat, &mut path_bytes)?;
            if name.is_empty() {
                dir_tree.clear();
            } else {
                let comps: Vec<&[u8]> = name.split(|&b| b == b'/').collect();
                self.dir_remove_entry(dir_tree, &comps, b"")?;
            }
            for (p, (m, oid)) in flat {
                let comps: Vec<&[u8]> = p.split(|&b| b == b'/').collect();
                let entry = if m == 0o040000 {
                    DirEntry::Dir(DirNode {
                        oid: Some(oid),
                        entries: BTreeMap::new(),
                        explicit_empty: true,
                    })
                } else {
                    DirEntry::Leaf { mode: m, oid }
                };
                self.dir_set_entry(dir_tree, &comps, b"", entry)?;
            }
            return Ok(());
        }
        if let Some(kind) = kind {
            self.require_kind(id, kind)?;
        }
        let comps: Vec<&[u8]> = name.split(|&b| b == b'/').collect();
        self.dir_set_entry(dir_tree, &comps, b"", DirEntry::Leaf { mode, oid: id })
    }

    fn copy_dir(
        &mut self,
        dir_tree: &mut DirNode,
        source: &[u8],
        destination: &[u8],
        rename: bool,
    ) -> Result<(), Error> {
        let src_comps: Vec<&[u8]> = source.split(|&b| b == b'/').collect();
        let entry = self
            .dir_get_entry(dir_tree, &src_comps, b"")?
            .ok_or_else(|| invalid("missing fast-import copy or rename source"))?;
        // Validate path lengths when moving/copying a directory subtree.
        let validated_entry = match entry {
            DirEntry::Leaf { .. } => entry,
            DirEntry::LazyTree(sub_oid) => {
                let mut flat = Tree::new();
                let mut path_bytes = 0;
                self.expand(sub_oid, destination.to_vec(), &mut flat, &mut path_bytes)?;
                DirEntry::LazyTree(sub_oid)
            }
            DirEntry::Dir(sub) => {
                let mut flat = Tree::new();
                let mut path_bytes = 0;
                self.flatten_dir_node(&sub, destination, &mut flat, &mut path_bytes)?;
                DirEntry::Dir(sub)
            }
        };
        if rename {
            self.dir_remove_entry(dir_tree, &src_comps, b"")?;
        }
        let dst_comps: Vec<&[u8]> = destination.split(|&b| b == b'/').collect();
        self.dir_remove_entry(dir_tree, &dst_comps, b"")?;
        self.dir_set_entry(dir_tree, &dst_comps, b"", validated_entry)
    }

    fn modify(
        &mut self,
        input: &mut impl BufRead,
        tree: &mut Tree,
        spec: &[u8],
        path_bytes: &mut usize,
    ) -> Result<(), Error> {
        let (mode, rest) =
            split_once(spec, b' ').ok_or_else(|| invalid("missing fast-import modify mode"))?;
        let (reference, name) = split_once(rest, b' ')
            .ok_or_else(|| invalid("missing fast-import modify reference"))?;
        let (mode, kind) = match mode {
            b"644" | b"100644" => (0o100644, Some(ObjectKind::Blob)),
            b"755" | b"100755" => (0o100755, Some(ObjectKind::Blob)),
            b"120000" => (0o120000, Some(ObjectKind::Blob)),
            b"160000" => (0o160000, None),
            b"040000" | b"40000" => (0o040000, Some(ObjectKind::Tree)),
            _ => return Err(invalid("invalid fast-import modify mode")),
        };
        let name = if mode == 0o040000 && matches!(name, b"\"\"" | b"") {
            Vec::new()
        } else {
            path(name, true)?.0
        };
        let id = if reference == b"inline" && kind == Some(ObjectKind::Blob) {
            self.inline_blob(input)?
        } else {
            self.reference(reference)?
        };
        if name.is_empty() {
            tree.clear();
        } else {
            remove(tree, &name);
            remove_ancestors(tree, &name);
        }
        if kind == Some(ObjectKind::Tree) {
            return self.expand(id, name, tree, path_bytes);
        }
        if let Some(kind) = kind {
            self.require_kind(id, kind)?;
        }
        insert(tree, name, (mode, id), path_bytes)
    }

    fn expand(
        &mut self,
        id: Oid,
        path: Vec<u8>,
        tree: &mut Tree,
        path_bytes: &mut usize,
    ) -> Result<(), Error> {
        let mut pending = vec![(path, id)];
        while let Some((dir, id)) = pending.pop() {
            self.work.tree_expansions += 1;
            let object = self.require(id, ObjectKind::Tree)?;
            let rows = decode_tree(&object.data, self.hash())?;
            if rows.is_empty() && !dir.is_empty() {
                insert(tree, dir, (0o040000, id), path_bytes)?;
                continue;
            }
            for row in rows {
                let name = join_path(&dir, row.name);
                charge(&name, path_bytes)?;
                validate_path(&name)?;
                let mode = tree_mode_bits(row.mode);
                if mode == 0o040000 {
                    pending.push((name, row.oid));
                } else {
                    insert(tree, name, (mode, row.oid), path_bytes)?;
                }
            }
        }
        Ok(())
    }

    fn headers(
        &mut self,
        input: &mut impl BufRead,
        commit: bool,
        tag: bool,
    ) -> Result<Header, Error> {
        let mut header = Header::default();
        loop {
            let bytes = required(input, &mut self.commands)?;
            let (field, value) =
                split_once(&bytes, b' ').ok_or_else(|| invalid("invalid fast-import header"))?;
            if value.contains(&0) {
                return Err(invalid("NUL in fast-import header"));
            }
            match field {
                b"mark" if !tag && header.mark.is_none() => header.mark = Some(mark(value)?),
                b"original-oid" if !header.original => {
                    header.original = true;
                }
                b"author" if commit && header.author.is_none() => {
                    signature(value)?;
                    header.author = Some(value.to_vec());
                }
                b"committer" | b"tagger"
                    if (commit && field == b"committer" || tag && field == b"tagger")
                        && header.committer.is_none() =>
                {
                    signature(value)?;
                    header.committer = Some(value.to_vec());
                }
                b"gpgsig" if commit && header.encoding.is_none() => {
                    self.signature(input, value, &mut header)?;
                }
                b"encoding" if commit && header.encoding.is_none() && !value.is_empty() => {
                    header.encoding = Some(value.to_vec());
                }
                b"data" => {
                    header.data = data(input, value)?;
                    return Ok(header);
                }
                _ => return Err(invalid("unknown or repeated fast-import header")),
            }
        }
    }

    /// `gpgsig <hash-algo> <signature-format>` followed by its `data`,
    /// handled as `--signed-commits` directs before it is validated.
    fn signature(
        &mut self,
        input: &mut impl BufRead,
        value: &[u8],
        header: &mut Header,
    ) -> Result<(), Error> {
        let warning = match self.signed_commits {
            SignedCommits::Abort => {
                return Err(invalid(
                    "encountered signed commit; use --signed-commits=<mode> to handle it",
                ));
            }
            SignedCommits::Verbatim | SignedCommits::Strip => None,
            SignedCommits::WarnVerbatim => Some("importing a commit signature verbatim"),
            SignedCommits::WarnStrip => Some("stripping a commit signature"),
        };
        self.stats
            .warnings
            .extend(warning.map(|msg| msg.as_bytes().to_vec()));
        if matches!(
            self.signed_commits,
            SignedCommits::Strip | SignedCommits::WarnStrip
        ) {
            let line = required(input, &mut self.commands)?;
            let size = line
                .strip_prefix(b"data ")
                .ok_or_else(|| invalid("expected 'data n' after gpgsig"))?;
            data(input, size)?;
            return Ok(());
        }
        let (algorithm, _format) = split_once(value, b' ')
            .filter(|(_, format)| !format.is_empty() && !format.contains(&b' '))
            .ok_or_else(|| {
                invalid("expected gpgsig format: 'gpgsig <hash-algo> <signature-format>'")
            })?;
        let (rank, name) = match algorithm {
            b"sha1" => (0, b"gpgsig".as_slice()),
            b"sha256" => (1, b"gpgsig-sha256".as_slice()),
            _ => return Err(invalid("unknown git hash algorithm in gpgsig")),
        };
        let line = required(input, &mut self.commands)?;
        let size = line
            .strip_prefix(b"data ")
            .ok_or_else(|| invalid("expected 'data n' after gpgsig"))?;
        let payload = data(input, size)?;
        match header.signatures.entry(rank) {
            Entry::Occupied(_) => {
                self.stats.warnings.push(
                    if rank == 0 {
                        "multiple SHA-1 signatures found, ignoring additional signature"
                    } else {
                        "multiple SHA-256 signatures found, ignoring additional signature"
                    }
                    .as_bytes()
                    .to_vec(),
                );
            }
            Entry::Vacant(slot) => {
                slot.insert((name.to_vec(), payload));
            }
        }
        Ok(())
    }

    fn confirm_fast_forward(&mut self, old: Oid, new: Oid) -> Result<bool, Error> {
        let mut pending = vec![new];
        let mut seen = BTreeSet::new();
        let mut remaining = MAX_COMMANDS;
        while let Some(id) = pending.pop() {
            if id == old {
                return Ok(true);
            }
            if seen.insert(id) {
                let commit = self.require(id, ObjectKind::Commit)?;
                let parents = crate::graph::commit_parents(&commit.data, self.hash())?;
                remaining = remaining
                    .checked_sub(parents.len())
                    .filter(|_| seen.len() <= MAX_OBJECTS)
                    .ok_or_else(|| invalid("fast-import ancestry limit"))?;
                pending.extend(parents.into_iter().map(ObjectId::oid));
            }
        }
        Ok(false)
    }

    fn validate_graph(&mut self, edits: &[RefEdit]) -> Result<(), Error> {
        // Every staged object in this batch was constructed and type-checked by
        // this importer (commits checked parents & root tree; trees checked all
        // blob/subtree entries; tags checked target; blobs have zero outgoing
        // links). Only external ODB objects referenced by staged objects or
        // ref edits require transitive connectivity verification.
        let mut pending: Vec<(Oid, Option<ObjectKind>)> = std::mem::take(&mut self.external_roots);
        for edit in edits {
            if let RefAction::Set(id) = edit.action {
                let oid = id.oid();
                if !self.staged.contains_key(&OidKey(oid)) {
                    pending.push((oid, None));
                }
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        let mut visited: HashMap<OidKey, ObjectKind, FastBuildHasher> =
            HashMap::with_hasher(FastBuildHasher);
        let mut edges = pending.len();
        while let Some((id, expected)) = pending.pop() {
            let kind = if let Some(&kind) = visited.get(&OidKey(id)) {
                kind
            } else if let Some(kind) = self.staged_kind(id) {
                visited.insert(OidKey(id), kind);
                kind
            } else {
                let object = self.read.read(id)?;
                let links =
                    transport::object_links(self.hash(), &object).map_err(transport_error)?;
                edges = edges.saturating_add(links.len());
                if visited.len() >= MAX_OBJECTS || edges > MAX_COMMANDS {
                    return Err(invalid("fast-import object connectivity limit"));
                }
                pending.extend(links.into_iter().map(|(id, kind)| (id, Some(kind))));
                visited.insert(OidKey(id), object.kind);
                object.kind
            };
            if let Some(expected) = expected
                && expected != kind
            {
                return Err(Error::UnexpectedKind {
                    expected: expected.into(),
                    actual: kind.into(),
                });
            }
        }
        Ok(())
    }

    fn publish(&mut self, options: &ImportOptions<'_>) -> Result<(), Error> {
        let mut edits = Vec::new();
        for (name, state) in &self.refs {
            if state.current == state.before {
                continue;
            }
            edits.push(RefEdit {
                name: name.clone(),
                action: state
                    .current
                    .map_or(RefAction::Delete, |id| RefAction::Set(id.into())),
                expected: state.before.map_or(RefExpectation::MustNotExist, |id| {
                    RefExpectation::MustEqual(id.into())
                }),
            });
        }
        for edit in &edits {
            if let RefAction::Set(new) = edit.action {
                if edit.name.starts_with(b"refs/heads/") || edit.name.starts_with(b"refs/notes/") {
                    self.require_kind(new.oid(), ObjectKind::Commit)?;
                    if !options.force
                        && let RefExpectation::MustEqual(old) = edit.expected
                        && !self.confirm_fast_forward(old.oid(), new.oid())?
                    {
                        return Err(invalid("fast-import branch update is not a fast-forward"));
                    }
                } else {
                    if self.staged_kind(new.oid()).is_none() {
                        self.object(new.oid())?;
                    }
                    if !options.force && matches!(edit.expected, RefExpectation::MustEqual(_)) {
                        return Err(invalid(
                            "fast-import would replace an existing non-branch ref",
                        ));
                    }
                }
            }
        }
        self.validate_graph(&edits)?;
        let hash = self.hash();
        let pack = if let Some(stage) = self.stage.take() {
            let mut file = stage.writer.into_inner().map_err(|err| err.into_error())?;
            let count = u32::try_from(self.staged.len())
                .map_err(|_| invalid("fast-import object count limit"))?;
            file.seek(SeekFrom::Start(8))?;
            file.write_all(&count.to_be_bytes())?;
            file.seek(SeekFrom::Start(stage.offset))?;
            file.flush()?;
            let id = loose::checksum(
                hash,
                stage
                    .quarantine
                    .open_pack()
                    .map_err(transport_error)?
                    .take(stage.offset),
            )?;
            file.write_all(id.as_bytes())?;
            crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
            drop(file);
            let mut entries: Vec<(Oid, u64, u32)> = self
                .staged
                .iter()
                .map(|(&OidKey(oid), rec)| (oid, rec.offset, rec.crc))
                .collect();
            entries.sort_unstable_by_key(|&(oid, _, _)| oid);
            stage
                .quarantine
                .stage_index(&encode_index_from_sorted(id, &entries, None)?)
                .map_err(transport_error)?;
            Some((stage.quarantine, id))
        } else {
            None
        };

        failpoint("fast-import.before-publication")?;
        self.repo
            .publish_transport_refs(&edits, false, || {
                if let Some((quarantine, id)) = pack {
                    quarantine.install(id)?;
                }
                failpoint("fast-import.objects-published")?;
                Ok(())
            })
            .map_err(transport_error)?;
        failpoint("fast-import.refs-published")?;
        self.stats.objects += self.staged.len();
        self.stats.refs += edits.len();
        self.staged.clear();
        self.object_cache.clear();
        self.object_cache_bytes = 0;
        self.external_roots.clear();
        self.read = ReadSession::new(self.db);
        self.read.expect_long_walk();
        for state in self.refs.values_mut() {
            state.before = state.current;
        }
        if options.export_marks.is_some() {
            let sorted: Marks = self.marks.iter().map(|(&k, &v)| (k, v)).collect();
            write_marks(options.export_marks, &sorted)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Header {
    mark: Option<u32>,
    original: bool,
    author: Option<Vec<u8>>,
    committer: Option<Vec<u8>>,
    encoding: Option<Vec<u8>>,
    /// Commit signatures by hash rank (SHA-1 first): header name and payload.
    signatures: BTreeMap<u8, (Vec<u8>, Vec<u8>)>,
    data: Vec<u8>,
}

fn read_staged_pack_record(
    quarantine: &Quarantine<'_>,
    id: Oid,
    rec: StagedRecord,
) -> Result<Object, Error> {
    let mut file = quarantine.open_pack().map_err(transport_error)?;
    file.seek(SeekFrom::Start(rec.offset))?;
    let mut raw = vec![0u8; rec.record_len];
    file.read_exact(&mut raw)?;
    if crc32fast::hash(&raw) != rec.crc {
        return Err(invalid("fast-import quarantined object changed"));
    }
    let first = *raw
        .first()
        .ok_or_else(|| invalid("fast-import quarantined object changed"))?;
    let kind_code = (first >> 4) & 7;
    let expected_code = match rec.kind {
        ObjectKind::Commit => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
        ObjectKind::Tag => 4,
    };
    if kind_code != expected_code {
        return Err(invalid("fast-import quarantined object changed"));
    }
    let mut size = usize::from(first & 0x0f);
    let mut shift = 4usize;
    let mut pos = 1usize;
    let mut cont = first & 0x80 != 0;
    while cont {
        let b = *raw
            .get(pos)
            .ok_or_else(|| invalid("fast-import quarantined object changed"))?;
        pos += 1;
        if shift >= usize::BITS as usize {
            return Err(invalid("fast-import quarantined object changed"));
        }
        size |= usize::from(b & 0x7f) << shift;
        shift += 7;
        cont = b & 0x80 != 0;
    }
    if size > MAX_DATA {
        return Err(invalid("fast-import quarantined object changed"));
    }
    let compressed = raw
        .get(pos..)
        .ok_or_else(|| invalid("fast-import quarantined object changed"))?;
    let mut data = vec![0u8; size];
    let mut inflate = zlib_rs::Inflate::new(true, 15);
    let mut in_off = 0usize;
    let mut out_off = 0usize;
    loop {
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(
                &compressed[in_off..],
                &mut data[out_off..],
                zlib_rs::InflateFlush::Finish,
            )
            .map_err(|_| invalid("fast-import quarantined object changed"))?;
        in_off += (inflate.total_in() - before_in) as usize;
        out_off += (inflate.total_out() - before_out) as usize;
        match status {
            zlib_rs::Status::StreamEnd => break,
            zlib_rs::Status::Ok | zlib_rs::Status::BufError if out_off < size && in_off < compressed.len() => {}
            _ => return Err(invalid("fast-import quarantined object changed")),
        }
    }
    if out_off != size
        || in_off != compressed.len()
        || hash_object(id.kind(), rec.kind.into(), &data)?.oid() != id
    {
        return Err(invalid("fast-import quarantined object changed"));
    }
    Ok(Object {
        data,
        kind: rec.kind,
    })
}

fn transport_error(error: transport::Error) -> Error {
    match error {
        transport::Error::Repository(error) => *error,
        error => Error::Other(Box::new(error)),
    }
}

pub(super) fn commit_tree(hash: HashKind, data: &[u8]) -> Result<Oid, Error> {
    let header = data
        .split(|&byte| byte == b'\n')
        .next()
        .and_then(|line| line.strip_prefix(b"tree "))
        .ok_or_else(|| invalid("commit has no tree"))?;
    oid(hash, header)
}

fn next(input: &mut impl BufRead, commands: &mut usize) -> Result<Option<Vec<u8>>, Error> {
    loop {
        *commands += 1;
        if *commands > MAX_COMMANDS {
            return Err(invalid("fast-import command count limit"));
        }
        let command = line(input, MAX_LINE)?;
        if !command
            .as_deref()
            .is_some_and(|line| line.starts_with(b"#"))
        {
            return Ok(command);
        }
    }
}

fn required(input: &mut impl BufRead, commands: &mut usize) -> Result<Vec<u8>, Error> {
    next(input, commands)?.ok_or_else(|| invalid("unexpected end of fast-import stream"))
}

pub(super) fn signature(value: &[u8]) -> Result<(), Error> {
    let end = value
        .iter()
        .rposition(|&byte| byte == b'>')
        .ok_or_else(|| invalid("missing fast-import email terminator"))?;
    let start = value[..end]
        .iter()
        .position(|&byte| byte == b'<')
        .ok_or_else(|| invalid("missing fast-import email opener"))?;
    let bad_identity = |part: &[u8]| {
        part.iter()
            .any(|&byte| identity_forbidden_byte(byte) || byte == b'\r')
    };
    let date = value[end + 1..]
        .strip_prefix(b" ")
        .and_then(|date| std::str::from_utf8(date).ok())
        .and_then(|date| date.split_once(' '));
    let valid_date = date.is_some_and(|(seconds, zone)| {
        seconds.parse::<u64>().is_ok()
            && zone.len() == 5
            && matches!(zone.as_bytes()[0], b'+' | b'-')
            && zone.as_bytes()[1..].iter().all(u8::is_ascii_digit)
    });
    if bad_identity(&value[..start]) || bad_identity(&value[start + 1..end]) || !valid_date {
        return Err(invalid("invalid fast-import author, committer, or tagger"));
    }
    Ok(())
}

fn field_bytes(out: &mut impl Write, field: &[u8], bytes: &[u8]) -> Result<(), Error> {
    out.write_all(field)?;
    out.write_all(bytes)?;
    out.write_all(b"\n")?;
    Ok(())
}

fn join_path(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        name.to_vec()
    } else {
        [dir, b"/", name].concat()
    }
}

// Git adds a two-hex-digit directory level for each factor of 256.
// Count notes only, preserving unrelated files in the same tree.
fn balance_notes(tree: &mut Tree, hash: HashKind) -> Result<(), Error> {
    let is_note = |path: &[u8]| {
        let mut tail = path;
        let mut digits = 0;
        while tail.len() > 3 && tail[2] == b'/' && tail[..2].iter().all(u8::is_ascii_hexdigit) {
            digits += 2;
            tail = &tail[3..];
        }
        digits + tail.len() == 2 * hash.byte_len() && tail.iter().all(u8::is_ascii_hexdigit)
    };
    let count = tree.keys().filter(|path| is_note(path)).count();
    let levels = count.checked_ilog(256).unwrap_or(0) as usize;
    let mut bytes = 0;
    for (mut path, entry) in std::mem::take(tree) {
        if is_note(&path) {
            path.retain(|&byte| byte != b'/');
            for level in 0..levels {
                path.insert(3 * level + 2, b'/');
            }
        }
        charge(&path, &mut bytes)?;
        if tree.insert(path, entry).is_some() {
            return Err(invalid("duplicate fast-import note target"));
        }
    }
    Ok(())
}

fn charge(name: &[u8], budget: &mut usize) -> Result<(), Error> {
    *budget = budget.saturating_add(name.len() + 1);
    if name.len() > MAX_PATH || *budget > MAX_TREE_PATH_BYTES {
        return Err(invalid("fast-import tree path budget"));
    }
    Ok(())
}

fn insert(
    tree: &mut Tree,
    name: Vec<u8>,
    leaf: (u32, Oid),
    budget: &mut usize,
) -> Result<(), Error> {
    charge(&name, budget)?;
    if tree.len() >= MAX_OBJECTS {
        return Err(invalid("fast-import tree entry limit"));
    }
    tree.insert(name, leaf);
    Ok(())
}

fn below(name: &[u8]) -> Vec<u8> {
    [name, b"/"].concat()
}

fn remove(tree: &mut Tree, name: &[u8]) {
    tree.remove(name);
    let prefix = below(name);
    while let Some((path, _)) = tree.range(prefix.clone()..).next() {
        if !path.starts_with(&prefix) {
            break;
        }
        let path = path.clone();
        tree.remove(&path);
    }
}

fn remove_ancestors(tree: &mut Tree, name: &[u8]) {
    for (offset, &byte) in name.iter().enumerate() {
        if byte == b'/' {
            tree.remove(&name[..offset]);
        }
    }
}

fn copy(
    tree: &mut Tree,
    source: &[u8],
    destination: &[u8],
    rename: bool,
    budget: &mut usize,
) -> Result<(), Error> {
    let mut copied = Vec::new();
    if let Some(&leaf) = tree.get(source) {
        copied.push((destination.to_vec(), leaf));
    } else {
        let prefix = below(source);
        for (name, &leaf) in tree
            .range(prefix.clone()..)
            .take_while(|(path, _)| path.starts_with(&prefix))
        {
            let target = [destination, &name[source.len()..]].concat();
            charge(&target, budget)?;
            copied.push((target, leaf));
        }
    }
    if copied.is_empty() {
        return Err(invalid("missing fast-import copy or rename source"));
    }
    if rename {
        remove(tree, source);
    }
    remove(tree, destination);
    remove_ancestors(tree, destination);
    for (name, leaf) in copied {
        insert(tree, name, leaf, budget)?;
    }
    Ok(())
}
