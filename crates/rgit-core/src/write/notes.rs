//! Read and write Git notes commits, preserving unrelated tree leaves.

mod merge_state;

use std::collections::{BTreeMap, BTreeSet};

use bstr::ByteSlice;

use super::{CommitRequest, RefAction, RefEdit, RefExpectation, RefLog, refs::RefAnchors};
use crate::{
    Error, GraphLimits, IndexEntry, ObjectId, ObjectKind, Repository, inspection::store_corrupt,
    plumbing::ObjectReader, store,
};

#[derive(Debug)]
pub enum NoteConflict {
    Missing(ObjectId),
    Exists(ObjectId),
    NoMerge,
}

impl std::fmt::Display for NoteConflict {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(id) => write!(out, "object {id} has no note"),
            Self::Exists(id) => write!(out, "object {id} already has a note"),
            Self::NoMerge => out.write_str("no notes merge in progress"),
        }
    }
}

impl std::error::Error for NoteConflict {}

impl From<NoteConflict> for Error {
    fn from(error: NoteConflict) -> Self {
        Self::Other(Box::new(error))
    }
}

pub enum NoteEdit<'a> {
    Add { message: &'a [u8], force: bool },
    AddEmpty { force: bool },
    Append(&'a [u8]),
    Remove,
}

#[derive(Clone, Copy, Debug)]
pub enum NotesMerge {
    Manual,
    Ours,
    Theirs,
    Union,
    CatSortUniq,
}

type Leaves = BTreeMap<Vec<u8>, (u32, ObjectId)>;

#[derive(Default)]
struct NotesTree {
    head: Option<ObjectId>,
    notes: BTreeMap<ObjectId, (Vec<u8>, ObjectId)>,
    other: Leaves,
    blobs: BTreeMap<ObjectId, Vec<u8>>,
}

impl NotesTree {
    fn id(&self, target: ObjectId) -> Option<ObjectId> {
        self.notes.get(&target).map(|(_, blob)| *blob)
    }

    fn set(&mut self, target: ObjectId, blob: Option<ObjectId>) {
        if let Some(blob) = blob {
            self.notes
                .entry(target)
                .and_modify(|(_, old)| *old = blob)
                .or_insert_with(|| (target.to_string().into_bytes(), blob));
        } else {
            self.notes.remove(&target);
        }
    }

    fn set_content(
        &mut self,
        hash: store::HashKind,
        target: ObjectId,
        content: Vec<u8>,
    ) -> Result<(), Error> {
        let blob = super::hash_object(hash, ObjectKind::Blob, &content)?;
        self.set(target, Some(blob));
        self.blobs.insert(blob, content);
        Ok(())
    }
}

impl Repository {
    pub fn notes_ref(&self, name: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        let name = name
            .or_else(|| self.config_value("core.notesRef"))
            .unwrap_or(b"refs/notes/commits");
        let name = if name.starts_with(b"refs/notes/") {
            name.to_vec()
        } else if let Some(short) = name.strip_prefix(b"notes/") {
            [b"refs/notes/", short].concat()
        } else if !name.starts_with(b"refs/") {
            [b"refs/notes/", name].concat()
        } else {
            return Err(Error::InvalidRefName(name.to_vec()));
        };
        self.ref_location(&name)?;
        Ok(name)
    }

    pub fn add_notes_display_refs<'a>(
        &self,
        refs: &mut Vec<Vec<u8>>,
        patterns: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<(), Error> {
        let mut budget = store::glob::budget();
        for pattern in patterns.into_iter().filter(|name| !name.is_empty()) {
            if pattern
                .iter()
                .any(|byte| matches!(byte, b'*' | b'?' | b'['))
            {
                let pattern = if pattern.starts_with(b"refs/notes/") {
                    pattern.to_vec()
                } else {
                    [
                        b"refs/notes/",
                        pattern.strip_prefix(b"notes/").unwrap_or(pattern),
                    ]
                    .concat()
                };
                for reference in self
                    .inner
                    .query_refs(|name| name.starts_with(b"refs/notes/"), true)?
                {
                    budget = budget
                        .checked_sub(pattern.len().saturating_mul(reference.name.len() + 1))
                        .ok_or(Error::UnsupportedCapability(
                            "notes ref pattern exceeds work limit",
                        ))?;
                    if store::glob::wild(&pattern, &reference.name, false, false)
                        && !refs.contains(&reference.name)
                    {
                        refs.push(reference.name);
                    }
                }
            } else {
                let name = self.notes_ref(Some(pattern))?;
                if !refs.contains(&name) {
                    refs.push(name);
                }
            }
        }
        Ok(())
    }

    pub fn notes_list(&self, name: &[u8]) -> Result<BTreeMap<ObjectId, ObjectId>, Error> {
        Ok(self
            .notes_tree(name)?
            .notes
            .into_iter()
            .map(|(id, (_, blob))| (id, blob))
            .collect())
    }

    pub fn notes_tip(&self, name: &[u8]) -> Result<Option<ObjectId>, Error> {
        if !name.starts_with(b"refs/notes/") {
            return Err(Error::InvalidRefName(name.to_vec()));
        }
        self.ref_location(name)?;
        Ok(self.inner.exact_ref_id(name)?.map(ObjectId::from))
    }

    pub fn note_content(&self, name: &[u8], target: ObjectId) -> Result<Option<Vec<u8>>, Error> {
        let notes = self.notes_tree(name)?;
        let db = self.inner.object_database()?;
        let mut reader = store::odb::ReadSession::new(&db);
        notes
            .id(target)
            .map(|id| read_blob(&mut reader, id))
            .transpose()
    }

    pub fn edit_note(
        &self,
        name: &[u8],
        target: ObjectId,
        action: NoteEdit<'_>,
        identities: &CommitRequest,
    ) -> Result<(), Error> {
        self.edit_note_at(name, target, action, None, identities)
    }

    pub fn edit_note_at(
        &self,
        name: &[u8],
        target: ObjectId,
        action: NoteEdit<'_>,
        expected: Option<Option<ObjectId>>,
        identities: &CommitRequest,
    ) -> Result<(), Error> {
        if matches!(action, NoteEdit::Remove) {
            return self.remove_notes(name, &[target], identities);
        }
        let mut tree = self.notes_tree(name)?;
        if expected.is_some_and(|tip| tree.head != tip) {
            return Err(Error::UnsupportedCapability(
                "notes ref changed during edit",
            ));
        }
        let previous = tree.id(target);
        let db = self.inner.object_database()?;
        let mut reader = store::odb::ReadSession::new(&db);
        reader.read(target.oid())?;
        let (content, allow_empty, reason) = match action {
            NoteEdit::Add { force, message } => {
                check_overwrite(target, previous, force)?;
                (
                    message.to_vec(),
                    false,
                    b"Notes added by 'git notes add'\n".as_slice(),
                )
            }
            NoteEdit::AddEmpty { force } => {
                check_overwrite(target, previous, force)?;
                (
                    Vec::new(),
                    true,
                    b"Notes added by 'git notes add'\n".as_slice(),
                )
            }
            NoteEdit::Append(message) => {
                let mut content = previous
                    .map(|id| read_blob(&mut reader, id))
                    .transpose()?
                    .unwrap_or_default();
                // Append inserts one separator byte. A verbatim note may
                // lack a final LF, which must not be supplied implicitly.
                if !content.is_empty() && !message.is_empty() {
                    content.push(b'\n');
                }
                content.extend_from_slice(message);
                (
                    content,
                    previous.is_some(),
                    b"Notes added by 'git notes append'\n".as_slice(),
                )
            }
            NoteEdit::Remove => return self.remove_notes(name, &[target], identities),
        };
        if content.is_empty() && !allow_empty {
            if previous.is_none() {
                return Ok(());
            }
            tree.set(target, None);
        } else {
            tree.set_content(self.object_hash(), target, content)?;
            if tree.id(target) == previous {
                return Ok(());
            }
        }
        self.publish_notes(name, tree, None, identities, reason)
    }

    pub fn copy_note(
        &self,
        name: &[u8],
        from: ObjectId,
        to: ObjectId,
        force: bool,
        identities: &CommitRequest,
    ) -> Result<(), Error> {
        let mut tree = self.notes_tree(name)?;
        let source = tree.id(from).ok_or(NoteConflict::Missing(from))?;
        self.inner.object_database()?.read_one(to.oid())?;
        check_overwrite(to, tree.id(to), force)?;
        tree.set(to, Some(source));
        self.publish_notes(
            name,
            tree,
            None,
            identities,
            b"Notes added by 'git notes copy'\n",
        )
    }

    pub fn remove_notes(
        &self,
        name: &[u8],
        targets: &[ObjectId],
        identities: &CommitRequest,
    ) -> Result<(), Error> {
        let mut tree = self.notes_tree(name)?;
        for &target in targets {
            if tree.id(target).is_none() {
                return Err(NoteConflict::Missing(target).into());
            }
            tree.set(target, None);
        }
        self.publish_notes(
            name,
            tree,
            None,
            identities,
            b"Notes removed by 'git notes remove'\n",
        )
    }

    pub fn prune_notes(
        &self,
        name: &[u8],
        identities: Option<&CommitRequest>,
    ) -> Result<Vec<ObjectId>, Error> {
        if crate::transport::promisor::configured(&self.inner) {
            return Err(Error::UnsupportedCapability(
                "notes pruning in a partial repository",
            ));
        }
        let mut tree = self.notes_tree(name)?;
        let db = self.inner.local_object_database()?;
        let mut reader = store::odb::ReadSession::new(&db);
        let mut missing = Vec::new();
        for &id in tree.notes.keys() {
            match reader.read(id.oid()) {
                Ok(_) => {}
                Err(store::Error::MissingObject(_)) => missing.push(id),
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(identities) = identities.filter(|_| !missing.is_empty()) {
            for &id in &missing {
                tree.set(id, None);
            }
            self.publish_notes(
                name,
                tree,
                None,
                identities,
                b"Notes removed by 'git notes prune'\n",
            )?;
        }
        Ok(missing)
    }

    pub fn merge_notes(
        &self,
        name: &[u8],
        source: &[u8],
        strategy: NotesMerge,
        identities: &CommitRequest,
        mut report: impl FnMut(ObjectId, bool) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let _fsync = self.enter_fsync_policy()?;
        crate::without_replace_objects(|| {
            let anchors = RefAnchors::open(self)?;
            super::object::check_object_store(&anchors.common)?;
            self.refuse_unsupported_commit_config()?;
            self.ref_location(name)?;
            self.ref_location(source)?;
            let git = self.git_dir_anchor()?;
            let _guard = crate::write::Advisory::acquire(&anchors.common, merge_state::GUARD)?;
            self.require_no_notes_merge(&git)?;
            let mut local = self.notes_tree(name)?;
            let remote = self.notes_tree(source)?;
            let Some(theirs) = remote.head else {
                return Ok(false);
            };
            let reason = format!(
                "Merged notes from {} into {}",
                source.as_bstr(),
                name.as_bstr()
            );
            let base = if let Some(ours) = local.head {
                let bases = self.merge_bases(
                    ours.to_string().as_bytes().as_bstr(),
                    theirs.to_string().as_bytes().as_bstr(),
                    GraphLimits::default(),
                )?;
                match bases.as_slice() {
                    [base] if *base == theirs => return Ok(false),
                    [base] if *base == ours => {
                        return self
                            .publish_notes_ref(
                                name,
                                local.head,
                                theirs,
                                identities,
                                reason.as_bytes(),
                            )
                            .map(|()| false);
                    }
                    [base] => self.notes_tree_at(Some(*base))?,
                    [] => NotesTree::default(),
                    _ => return Err(Error::UnsupportedCapability("multiple notes merge bases")),
                }
            } else {
                return self
                    .publish_notes_ref(name, None, theirs, identities, reason.as_bytes())
                    .map(|()| false);
            };
            let targets: BTreeSet<_> = local
                .notes
                .keys()
                .chain(remote.notes.keys())
                .chain(base.notes.keys())
                .copied()
                .collect();
            let db = self.inner.object_database()?;
            let mut reader = store::odb::ReadSession::new(&db);
            let mut conflicts = BTreeMap::new();
            let mut conflict_bytes = 0;
            for target in targets {
                let (old, ours, theirs) = (base.id(target), local.id(target), remote.id(target));
                if ours == theirs || theirs == old {
                    continue;
                }
                if ours == old {
                    local.set(target, theirs);
                    continue;
                }
                match strategy {
                    NotesMerge::Manual => {
                        use rgit_kernel::merge::BlobPlan;
                        let mut read = |blob: Option<ObjectId>| {
                            Ok::<_, Error>(
                                blob.map(|id| read_blob(&mut reader, id))
                                    .transpose()?
                                    .unwrap_or_default(),
                            )
                        };
                        let (base, ours, theirs) = (read(old)?, read(ours)?, read(theirs)?);
                        let plan =
                            rgit_kernel::merge::merge_blob(&base, &ours, &theirs, name, source)
                                .map_err(|_| {
                                    Error::UnsupportedCapability(
                                        "notes merge exceeds line work limit",
                                    )
                                })?;
                        let conflict = match plan {
                            BlobPlan::Clean(content) => {
                                local.set_content(self.object_hash(), target, content)?;
                                report(target, false)?;
                                continue;
                            }
                            BlobPlan::Conflict(content) => content,
                            BlobPlan::BinaryConflict => {
                                if ours.is_empty() {
                                    theirs
                                } else {
                                    ours
                                }
                            }
                        };
                        conflict_bytes += conflict.len();
                        if conflict_bytes > 64 * 1024 * 1024 {
                            return Err(Error::UnsupportedCapability(
                                "notes conflicts exceed size limit",
                            ));
                        }
                        local.set(target, None);
                        conflicts.insert(target, conflict);
                    }
                    NotesMerge::Ours => {}
                    NotesMerge::Theirs => local.set(target, theirs),
                    NotesMerge::Union | NotesMerge::CatSortUniq => {
                        let mut content = ours
                            .map(|id| read_blob(&mut reader, id))
                            .transpose()?
                            .unwrap_or_default();
                        let theirs = theirs
                            .map(|id| read_blob(&mut reader, id))
                            .transpose()?
                            .unwrap_or_default();
                        append_message(&mut content, &theirs);
                        if matches!(strategy, NotesMerge::CatSortUniq) {
                            let unique: BTreeSet<_> = content
                                .split(|&byte| byte == b'\n')
                                .filter(|line| !line.is_empty())
                                .collect();
                            content = unique
                                .into_iter()
                                .flat_map(|line| line.iter().copied().chain(*b"\n"))
                                .collect();
                        }
                        local.set_content(self.object_hash(), target, content)?;
                    }
                }
                report(target, conflicts.contains_key(&target))?;
            }
            if conflicts.is_empty() {
                self.publish_notes(
                    name,
                    local,
                    Some(theirs),
                    identities,
                    format!("{reason}\n").as_bytes(),
                )?;
                return Ok(false);
            }
            self.require_available_notes_destination(&anchors.common, name)?;
            let mut message = format!("{reason}\n\nConflicts:\n");
            for id in conflicts.keys() {
                use std::fmt::Write;
                writeln!(&mut message, "\t{id}")
                    .map_err(|_| store_corrupt("Notes conflict list"))?;
            }
            let partial =
                self.write_notes_commit(name, local, Some(theirs), identities, message.as_bytes())?;
            self.start_notes_conflicts(&git, name, partial, conflicts)?;
            Ok(true)
        })
    }

    fn publish_notes(
        &self,
        name: &[u8],
        tree: NotesTree,
        merge: Option<ObjectId>,
        identities: &CommitRequest,
        reason: &[u8],
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let previous = tree.head;
        let id = self.write_notes_commit(name, tree, merge, identities, reason)?;
        super::failpoint("notes.objects-written")?;
        self.publish_notes_ref(name, previous, id, identities, reason)
    }

    fn write_notes_commit(
        &self,
        name: &[u8],
        tree: NotesTree,
        merge: Option<ObjectId>,
        identities: &CommitRequest,
        reason: &[u8],
    ) -> Result<ObjectId, Error> {
        let anchors = RefAnchors::open(self)?;
        super::object::check_object_store(&anchors.common)?;
        self.refuse_unsupported_commit_config()?;
        super::commit::validate_signature(&identities.author)?;
        super::commit::validate_signature(&identities.committer)?;
        if self.inner.transport_reftable()?.is_none() {
            self.preflight_ref(&anchors, name, true)?;
        }
        // Fan out the first byte when every high nibble branches.
        // Recompute after removals as well as additions. Preserve deeper
        // imported paths and unrelated leaves when rewriting the tree.
        let mut counts = [0_usize; 16];
        for id in tree.notes.keys() {
            counts[usize::from(id.as_bytes()[0] >> 4)] += 1;
        }
        let fanout = counts.into_iter().all(|count| count >= 2);
        let mut leaves = tree.other;
        for (mut path, blob) in tree.notes.into_values() {
            if fanout && path[2] != b'/' {
                path.insert(2, b'/');
            } else if !fanout && path[2] == b'/' && path[5] != b'/' {
                path.remove(2);
            }
            if leaves.insert(path.clone(), (0o100644, blob)).is_some() {
                return Err(Error::InvalidPath(path));
            }
        }
        let planned = Self::plan_trees(
            self.object_hash(),
            &leaves
                .iter()
                .map(|(path, &(mode, id))| (path.as_slice(), mode, id))
                .collect::<Vec<_>>(),
        )?;
        self.install_prepared(
            &anchors.common,
            tree.blobs
                .iter()
                .map(|(&id, data)| (id, ObjectKind::Blob, data.as_slice())),
        )?;
        self.write_planned_trees(&anchors.common, &planned)?;
        let mut request = identities.clone();
        request.message = reason.to_vec();
        let parents: Vec<_> = tree.head.into_iter().chain(merge).collect();
        self.commit_tree(planned.root, &parents, &request)
    }

    fn publish_notes_ref(
        &self,
        name: &[u8],
        old: Option<ObjectId>,
        new: ObjectId,
        identities: &CommitRequest,
        reason: &[u8],
    ) -> Result<(), Error> {
        self.edit_refs(
            &[RefEdit {
                name: name.to_vec(),
                action: RefAction::Set(new),
                expected: old.map_or(RefExpectation::MustNotExist, RefExpectation::MustEqual),
            }],
            &RefLog {
                committer: identities.committer.clone(),
                message: reason.trim_ascii_end().to_vec(),
            },
            || Ok(true),
        )?;
        Ok(())
    }

    fn notes_tree(&self, name: &[u8]) -> Result<NotesTree, Error> {
        self.notes_tree_at(self.notes_tip(name)?)
    }

    fn notes_tree_at(&self, head: Option<ObjectId>) -> Result<NotesTree, Error> {
        let mut tree = NotesTree {
            head,
            ..NotesTree::default()
        };
        let Some(id) = head else { return Ok(tree) };
        crate::without_replace_objects(|| {
            let object = ObjectReader::new(self)?.by_id(id)?;
            if object.kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: object.kind,
                });
            }
            for entry in self.tree_entries(id.to_string().as_bytes().as_bstr())? {
                if let Some(target) = target_id(&entry, self.object_hash())? {
                    if tree.notes.insert(target, (entry.path, entry.id)).is_some() {
                        return Err(store_corrupt("Duplicate notes for one object"));
                    }
                } else {
                    tree.other.insert(entry.path, (entry.mode, entry.id));
                }
            }
            Ok(tree)
        })
    }
}

fn target_id(entry: &IndexEntry, hash: store::HashKind) -> Result<Option<ObjectId>, Error> {
    if entry.mode != 0o100644 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    let mut components = entry.path.split(|&byte| byte == b'/').peekable();
    while let Some(component) = components.next() {
        if (components.peek().is_some() && component.len() != 2)
            || !component
                .iter()
                .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Ok(None);
        }
        bytes.extend_from_slice(component);
    }
    if bytes.len() != hash.byte_len() * 2 {
        return Ok(None);
    }
    Ok(Some(ObjectId::from_hex(&bytes)?))
}

fn check_overwrite(target: ObjectId, previous: Option<ObjectId>, force: bool) -> Result<(), Error> {
    if previous.is_some() && !force {
        return Err(NoteConflict::Exists(target).into());
    }
    Ok(())
}

fn append_message(content: &mut Vec<u8>, message: &[u8]) {
    if !content.is_empty() && !message.is_empty() {
        if !content.ends_with(b"\n") {
            content.push(b'\n');
        }
        content.push(b'\n');
    }
    content.extend_from_slice(message);
}

fn read_blob(
    reader: &mut store::odb::ReadSession<&store::odb::ObjectDatabase>,
    id: ObjectId,
) -> Result<Vec<u8>, Error> {
    let note = reader.read(id.oid())?;
    if note.kind != store::ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Blob,
            actual: note.kind.into(),
        });
    }
    Ok(note.data)
}
