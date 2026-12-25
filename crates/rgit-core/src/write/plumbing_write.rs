use std::collections::BTreeSet;

use super::{
    CommitRequest,
    commit::validate_signature,
    refs::{RefAnchors, format_signature},
};
use crate::{Error, ObjectId, ObjectKind, Repository};

impl Repository {
    /// Create an unsigned commit object without moving a reference or the index.
    pub fn commit_tree(
        &self,
        tree: ObjectId,
        parents: &[ObjectId],
        request: &CommitRequest,
    ) -> Result<ObjectId, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let anchors = RefAnchors::open(self)?;
        super::object::check_object_store(&anchors.common)?;
        self.refuse_unsupported_commit_config()?;
        let data = commit_data(tree, parents, request)?;
        let mut unique = BTreeSet::new();
        for (id, kind) in std::iter::once((tree, ObjectKind::Tree))
            .chain(parents.iter().map(|&id| (id, ObjectKind::Commit)))
        {
            if id.kind() != self.object_hash() || id.is_null() {
                return Err(Error::MissingObject(id));
            }
            if !unique.insert(id) {
                continue;
            }
            self.require_kind(&anchors, id, kind)?;
            self.sync_loose_object(&anchors, id)?;
        }
        self.write_loose_object_at(&anchors.common, ObjectKind::Commit, &data)
    }
}

pub(super) fn commit_data(
    tree: ObjectId,
    parents: &[ObjectId],
    request: &CommitRequest,
) -> Result<Vec<u8>, Error> {
    validate_signature(&request.author)?;
    validate_signature(&request.committer)?;
    if request.message.contains(&0) {
        return Err(Error::UnsupportedCapability("NUL in commit message"));
    }
    let mut data = format!("tree {tree}\n").into_bytes();
    let mut unique = BTreeSet::new();
    for id in parents {
        if unique.insert(id) {
            data.extend_from_slice(format!("parent {id}\n").as_bytes());
        }
    }
    data.extend_from_slice(b"author ");
    data.extend_from_slice(&format_signature(&request.author));
    data.extend_from_slice(b"\ncommitter ");
    data.extend_from_slice(&format_signature(&request.committer));
    data.extend_from_slice(b"\n\n");
    data.extend_from_slice(&request.message);
    Ok(data)
}
