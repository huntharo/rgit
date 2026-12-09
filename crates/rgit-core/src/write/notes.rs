//! Read and write Git notes commits, preserving unrelated tree leaves.

use std::collections::BTreeMap;

use bstr::ByteSlice;

use super::{CommitRequest, RefAction, RefEdit, RefExpectation, RefLog, refs::RefAnchors};
use crate::{
    Error, IndexEntry, ObjectId, ObjectKind, Repository, inspection::store_corrupt,
    plumbing::ObjectReader,
};

pub enum NoteEdit<'a> {
    Add { message: &'a [u8], force: bool },
    Append(&'a [u8]),
    Remove,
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

    pub fn notes_list(&self, name: &[u8]) -> Result<BTreeMap<ObjectId, ObjectId>, Error> {
        let (_, entries) = self.notes_tree(name)?;
        let mut notes = BTreeMap::new();
        for entry in entries {
            if let Some(target) = target_id(&entry, self.object_hash())?
                && notes.insert(target, entry.id).is_some()
            {
                return Err(store_corrupt("Duplicate notes for one object"));
            }
        }
        Ok(notes)
    }

    pub fn edit_note(
        &self,
        name: &[u8],
        target: ObjectId,
        action: NoteEdit<'_>,
        identities: &CommitRequest,
    ) -> Result<(), Error> {
        let anchors = RefAnchors::open(self)?;
        super::object::check_object_store(&anchors.common)?;
        self.refuse_unsupported_commit_config()?;
        super::commit::validate_signature(&identities.author)?;
        super::commit::validate_signature(&identities.committer)?;
        if self.inner.transport_reftable()?.is_none() {
            self.preflight_ref(&anchors, name, true)?;
        }
        let mut reader = ObjectReader::new(self)?;
        reader.by_id(target)?;
        let (parent, entries) = self.notes_tree(name)?;
        let mut previous = None;
        let mut previous_path = None;
        let mut leaves = BTreeMap::new();
        for entry in entries {
            if target_id(&entry, self.object_hash())? == Some(target) {
                if previous.replace(entry.id).is_some() {
                    return Err(store_corrupt("Duplicate notes for one object"));
                }
                previous_path = Some(entry.path);
            } else {
                leaves.insert(entry.path, (entry.mode, entry.id));
            }
        }
        let (content, reason) = match action {
            NoteEdit::Add { force, message } => {
                if previous.is_some() && !force {
                    return Err(Error::UnsupportedCapability("note already exists"));
                }
                (
                    message.to_vec(),
                    b"Notes added by 'git notes add'\n".as_slice(),
                )
            }
            NoteEdit::Append(message) => {
                let mut content = Vec::new();
                if let Some(id) = previous {
                    let note = reader.by_id(id)?;
                    if note.kind != ObjectKind::Blob {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Blob,
                            actual: note.kind,
                        });
                    }
                    content = note.data;
                    if !content.is_empty() && !message.is_empty() {
                        if !content.ends_with(b"\n") {
                            content.push(b'\n');
                        }
                        content.push(b'\n');
                    }
                }
                content.extend_from_slice(message);
                (content, b"Notes added by 'git notes append'\n".as_slice())
            }
            NoteEdit::Remove => {
                if previous.is_none() {
                    return Err(Error::UnsupportedCapability(
                        "there is no note for this object",
                    ));
                }
                (
                    Vec::new(),
                    b"Notes removed by 'git notes remove'\n".as_slice(),
                )
            }
        };
        if content.contains(&0) {
            return Err(Error::UnsupportedCapability("NUL in note"));
        }
        let blob = if content.is_empty() {
            if previous.is_none() {
                return Ok(());
            }
            None
        } else {
            let hex = target.to_string();
            let path = previous_path.unwrap_or_else(|| {
                let (bucket, leaf) = hex.as_bytes().split_at(2);
                [bucket, b"/", leaf].concat()
            });
            let id = super::hash_object(self.object_hash(), ObjectKind::Blob, &content)?;
            if leaves.insert(path.clone(), (0o100644, id)).is_some() {
                return Err(Error::InvalidPath(path));
            }
            Some(id)
        };
        let tree = Self::plan_trees(
            self.object_hash(),
            &leaves
                .iter()
                .map(|(path, &(mode, id))| (path.as_slice(), mode, id))
                .collect::<Vec<_>>(),
        )?;
        if let Some(expected) = blob {
            let id = self.write_loose_object_at(&anchors.common, ObjectKind::Blob, &content)?;
            if expected != id {
                return Err(store_corrupt("Notes blob hash mismatch"));
            }
        }
        self.write_planned_trees(&anchors.common, &tree)?;
        let mut request = identities.clone();
        request.message = reason.to_vec();
        let id = self.commit_tree(tree.root, &parent.into_iter().collect::<Vec<_>>(), &request)?;
        super::failpoint("notes.objects-written")?;
        self.edit_refs(
            &[RefEdit {
                name: name.to_vec(),
                action: RefAction::Set(id),
                expected: parent.map_or(RefExpectation::MustNotExist, RefExpectation::MustEqual),
            }],
            &RefLog {
                committer: identities.committer.clone(),
                message: reason.trim_ascii_end().to_vec(),
            },
            || Ok(true),
        )?;
        Ok(())
    }

    fn notes_tree(&self, name: &[u8]) -> Result<(Option<ObjectId>, Vec<IndexEntry>), Error> {
        self.ref_location(name)?;
        let full = self.inner.reference_names_and_ids()?;
        let parent = full
            .into_iter()
            .find(|reference| reference.name == name)
            .map(|reference| ObjectId::from(reference.oid));
        let entries = if let Some(id) = parent {
            let object = ObjectReader::new(self)?.by_id(id)?;
            if object.kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: object.kind,
                });
            }
            self.tree_entries(id.to_string().as_bytes().as_bstr())?
        } else {
            Vec::new()
        };
        Ok((parent, entries))
    }
}

fn target_id(entry: &IndexEntry, hash: crate::store::HashKind) -> Result<Option<ObjectId>, Error> {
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
