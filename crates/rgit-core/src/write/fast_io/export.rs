use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
};

use rgit_kernel::oid::{HashKind, ObjectKind, Oid};

use crate::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    inspection::{decode_tree, tree_mode_bits, validate_path},
    log_show::split_message,
    plumbing::split_once,
    store::odb::{ObjectDatabase, ReadSession},
};

use super::{
    MAX_OBJECTS, MAX_PATH, MAX_TREE_PATH_BYTES, Marks, Tree, import::commit_tree, invalid,
    load_marks, oid, write_data, write_marks, write_path,
};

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
        let mut output = std::io::BufWriter::with_capacity(128 * 1024, output);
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
        let imported = marks.iter().map(|(&key, &value)| (value, key)).collect();
        let last_mark = marks.last_key_value().map_or(0, |(&value, _)| value);
        let mut exporter = Exporter {
            hash,
            read: ReadSession::new(&db),
            marks,
            imported,
            last_mark,
            emitted: BTreeMap::new(),
            snapshots: Snapshots::default(),
            omitted: BTreeSet::new(),
            tags: BTreeMap::new(),
            stream_started: false,
            single_tip: if tips.len() == 1 {
                tips.values().next().copied()
            } else {
                None
            },
            options,
            anonymous: options.anonymize.then(Default::default),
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
                exporter.omitted = starts;
                exporter
                    .omitted
                    .extend(listing.boundary.into_iter().map(ObjectId::oid));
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
            if exporter.omitted.contains(id) {
                continue;
            }
            if let Some(tag) = exporter.tags.get(id) {
                if tag != name {
                    return Err(Error::UnsupportedCapability(
                        "fast-export alternate ref for an annotated tag",
                    ));
                }
                continue;
            }
            if exporter.imported.contains_key(id)
                && exporter.read.read(*id)?.kind == ObjectKind::Tag
            {
                continue;
            }
            // A commit command already sets the stream ref. Multi-tip
            // exports share it and still need their final resets.
            if exporter.single_tip == Some(*id)
                && exporter.emitted.contains_key(id)
                && exporter.read.read(*id)?.kind == ObjectKind::Commit
            {
                continue;
            }
            let reference = exporter.spelling(*id)?;
            output.write_all(b"reset ")?;
            if let Some(anonymous) = &mut exporter.anonymous {
                output.write_all(&anonymous.reference(name)?)?;
            } else {
                output.write_all(name)?;
            }
            writeln!(output, "\nfrom {reference}\n")?;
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
    imported: BTreeMap<Oid, u32>,
    emitted: BTreeMap<Oid, u32>,
    snapshots: Snapshots,
    last_mark: u32,
    omitted: BTreeSet<Oid>,
    tags: BTreeMap<Oid, Vec<u8>>,
    single_tip: Option<Oid>,
    stream_started: bool,
    anonymous: Option<super::anonymize::Anonymizer>,
    work: usize,
}

impl Exporter<'_> {
    fn known(&self, id: Oid) -> bool {
        self.emitted.contains_key(&id) || self.imported.contains_key(&id)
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
        self.emitted.insert(id, self.last_mark);
        Ok(self.last_mark)
    }

    fn spelling(&mut self, id: Oid) -> Result<String, Error> {
        if let Some(mark) = self.emitted.get(&id).or_else(|| self.imported.get(&id)) {
            return Ok(format!(":{mark}"));
        }
        if self.options.no_data {
            return self.object_name(id);
        }
        Err(invalid("missing fast-export object mark"))
    }

    fn object_name(&mut self, id: Oid) -> Result<String, Error> {
        if let Some(anonymous) = &mut self.anonymous {
            anonymous.object(id)
        } else {
            Ok(ObjectId::from(id).to_string())
        }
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
            let data = self.read.read(id)?;
            if data.kind != ObjectKind::Blob {
                return Err(invalid("fast-export tree points to a non-blob object"));
            }
            return self.blob(id, &data.data, output);
        }
        let (kind, len) = self.read.read_header(id)?;
        if kind != ObjectKind::Blob {
            return Err(invalid("fast-export tree points to a non-blob object"));
        }
        let mark = self.new_mark(id, false)?;
        writeln!(output, "blob\nmark :{mark}\ndata {len}")?;
        self.read.checkout_blob(id, output)?;
        output.write_all(b"\n")?;
        Ok(())
    }

    fn history(
        &mut self,
        root: Oid,
        reference: &[u8],
        output: &mut impl Write,
        warnings: &mut impl Write,
    ) -> Result<(), Error> {
        let mut visiting = BTreeSet::new();
        let mut pending = vec![(root, false)];
        while let Some((id, emit)) = pending.pop() {
            if self.known(id) || self.omitted.contains(&id) {
                continue;
            }
            self.charge(1)?;
            let object = self.read.read(id)?;
            if emit {
                visiting.remove(&id);
                match object.kind {
                    ObjectKind::Commit => {
                        self.commit(id, &object.data, reference, output)?;
                    }
                    ObjectKind::Tag => self.tag(id, &object.data, output, warnings)?,
                    ObjectKind::Tree | ObjectKind::Blob => {
                        return Err(invalid("unexpected fast-export traversal state"));
                    }
                }
                continue;
            }
            match object.kind {
                ObjectKind::Commit | ObjectKind::Tag => {
                    if !visiting.insert(id) {
                        return Err(Error::GraphCycle);
                    }
                    pending.push((id, true));
                    if object.kind == ObjectKind::Commit {
                        let parents = crate::graph::commit_parents(&object.data, self.hash)?;
                        self.charge(parents.len())?;
                        pending.extend(
                            parents
                                .into_iter()
                                .rev()
                                .map(|parent| (parent.oid(), false)),
                        );
                    } else {
                        pending.push((tag_target(self.hash, &object.data)?, false));
                    }
                }
                ObjectKind::Blob => {
                    self.blob(id, &object.data, output)?;
                }
                ObjectKind::Tree => {
                    return Err(Error::UnsupportedCapability(
                        "fast-export of tree refs or tree tags",
                    ));
                }
            }
        }
        Ok(())
    }

    fn blob(&mut self, id: Oid, data: &[u8], output: &mut impl Write) -> Result<(), Error> {
        if !self.options.no_data {
            let mark = self.new_mark(id, false)?;
            writeln!(output, "blob\nmark :{mark}")?;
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
            if buffer.len() >= 256 * 1024 {
                out.write_all(&buffer)?;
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
                let object = self.read.read(id)?;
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
                    let mut name = [key.1.as_slice(), row.name].concat();
                    if name.len() > MAX_PATH {
                        return Err(invalid("fast-export tree path budget"));
                    }
                    validate_path(&name)?;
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
        out.write_all(&buffer)?;
        Ok(())
    }

    fn modification(
        &mut self,
        output: &mut impl Write,
        name: &[u8],
        mode: u32,
        object: Oid,
    ) -> Result<(), Error> {
        let reference = if mode == 0o160000 {
            self.object_name(object)?
        } else {
            self.spelling(object)?
        };
        write!(output, "M {mode:o} {reference} ")?;
        self.path(output, name)
    }

    fn tree_delta(
        &mut self,
        base: Option<Oid>,
        current: Oid,
        base_emitted: bool,
        full_snapshot: bool,
    ) -> Result<TreeDelta, Error> {
        let mut delta = TreeDelta::default();
        let mut pending = vec![(Vec::new(), [base, Some(current)])];
        let mut path_bytes = [0usize; 2];
        let mut leaves = [0usize; 2];
        while let Some((dir, trees)) = pending.pop() {
            // An emitted parent has already checked the paths and tree kinds
            // inherited unchanged by the child. Imported marks alone do not
            // establish that those trees were checked by this exporter.
            if !full_snapshot && base_emitted && trees[0] == trees[1] {
                continue;
            }
            let mut entries = BTreeMap::new();
            for (side, id) in trees.into_iter().enumerate() {
                let Some(id) = id else { continue };
                let object = self.read.read(id)?;
                if object.kind != ObjectKind::Tree {
                    return Err(invalid(
                        "fast-export tree points to an object of another kind",
                    ));
                }
                let rows = decode_tree(&object.data, self.hash)?;
                self.charge(1 + rows.len())?;
                if rows.is_empty() && !dir.is_empty() {
                    return Err(Error::UnsupportedCapability(
                        "fast-export of nested empty trees",
                    ));
                }
                for row in rows {
                    let len = dir.len() + row.name.len();
                    let mode = tree_mode_bits(row.mode);
                    path_bytes[side] = path_bytes[side].saturating_add(len + 1);
                    leaves[side] += usize::from(mode != 0o040000);
                    if len > MAX_PATH
                        || path_bytes[side] > MAX_TREE_PATH_BYTES
                        || leaves[side] > MAX_OBJECTS
                    {
                        return Err(invalid("fast-export tree path budget"));
                    }
                    entries.entry(row.name.to_vec()).or_insert([None; 2])[side] =
                        Some((mode, row.oid));
                }
            }
            for (name, entries) in entries {
                let mut path = [dir.as_slice(), &name].concat();
                validate_path(&path)?;
                let [before, after] =
                    entries.map(|entry| entry.filter(|&(mode, _)| mode != 0o040000));
                if before != after || full_snapshot && after.is_some() {
                    if let Some(after) = after {
                        delta.changed.insert(path.clone(), after);
                    } else {
                        delta.removed.insert(path.clone());
                    }
                }
                let subtrees = entries
                    .map(|entry| entry.and_then(|(mode, id)| (mode == 0o040000).then_some(id)));
                if subtrees.iter().any(Option::is_some) {
                    path.push(b'/');
                    pending.push((path, subtrees));
                }
            }
        }
        Ok(delta)
    }

    fn commit(
        &mut self,
        id: Oid,
        bytes: &[u8],
        reference: &[u8],
        output: &mut impl Write,
    ) -> Result<(), Error> {
        let (headers, message) = split_message(bytes)?;
        let mut author = None;
        let mut committer = None;
        let mut encoding = None;
        let object_tree = commit_tree(self.hash, bytes)?;
        let parents = crate::graph::commit_parents(bytes, self.hash)?;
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
            .find(|parent| !self.omitted.contains(&parent.oid()));
        let base = first
            .map(|parent| {
                let parent = self.read.read(parent.oid())?;
                commit_tree(self.hash, &parent.data)
            })
            .transpose()?;
        let base_emitted = first.is_some_and(|id| self.emitted.contains_key(&id.oid()));
        // Git emits every path when the original first parent was cut.
        // A surviving merge parent still supplies "from", so also compute
        // deletions against that tree, pruning directories equal by ID.
        let full = first.as_ref() != parents.first();
        let snapshot = (first.is_none() || full) && self.anonymous.is_none();
        let mut delta = if snapshot && first.is_none() {
            TreeDelta::default()
        } else {
            self.tree_delta(base, object_tree, base_emitted, full && !snapshot)?
        };
        if snapshot {
            delta.changed.clear();
            self.snapshot(object_tree, true, output)?;
        }
        for &(mode, object) in delta.changed.values() {
            self.file_blob(mode, object, output)?;
        }
        // No original encoding header or payload survives anonymization.
        let encoding = encoding.filter(|_| self.anonymous.is_none());
        let (encoding, reencoded) = match (encoding, self.options.reencode) {
            (None, _) => (None, None),
            (Some(encoding), Reencode::No) => (Some(encoding), None),
            (Some(encoding), Reencode::Abort) => {
                return Err(Error::Other(format!(
                    "encountered commit-specific encoding {} in commit {}; use --reencode=[yes|no] to handle it",
                    String::from_utf8_lossy(encoding), ObjectId::from(id)
                ).into()));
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
        writeln!(output, "\nmark :{mark}")?;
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
        let mut directive = "from";
        for parent in parents {
            if !self.omitted.contains(&parent.oid()) {
                writeln!(output, "{directive} {}", self.spelling(parent.oid())?)?;
                directive = "merge";
            }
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
        let mut changes: Vec<_> = delta.changed.into_iter().collect();
        changes.sort_unstable_by(|(a, _), (b, _)| command_order(a, b));
        for (name, (mode, object)) in changes {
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
        if self.omitted.contains(&target) {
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
        self.tags.insert(id, full_ref);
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
            writeln!(output, "mark :{mark}")?;
        }
        writeln!(output, "from {}", self.spelling(target)?)?;
        if let Some(tagger) = tagger {
            self.identity(output, b"tagger ", tagger)?;
        }
        self.message(output, message)?;
        output.write_all(b"\n")?;
        Ok(())
    }
}

fn command_order(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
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
    removed: BTreeSet<Vec<u8>>,
    changed: Tree,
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
            let mut exporter = Exporter {
                hash: repo.object_hash(),
                read: ReadSession::new(&db),
                options: &options,
                anonymous: None,
                marks: Marks::new(),
                imported: BTreeMap::new(),
                emitted: BTreeMap::new(),
                snapshots: Snapshots::default(),
                last_mark: 0,
                omitted: BTreeSet::new(),
                tags: BTreeMap::new(),
                single_tip: None,
                stream_started: false,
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
