//! Git replacement refs and parent grafts.

use bstr::ByteSlice;

use super::{RefAction, RefEdit, RefExpectation, RefLog, refs::RefAnchors};
use crate::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    log_show::{Commit, split_message},
    replace,
    store::glob,
};

pub struct Replacement {
    pub original: ObjectId,
    pub replacement: ObjectId,
    pub kinds: Option<(Option<ObjectKind>, Option<ObjectKind>)>,
}

impl Repository {
    pub fn replacements(&self, pattern: &[u8], kinds: bool) -> Result<Vec<Replacement>, Error> {
        let refs = replace::snapshot(&self.inner, &replace::base()?)?;
        let raw = self.inner.local_object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&raw);
        let mut kind = |id| match reader.read(id) {
            Ok(object) => Ok(Some(object.kind.into())),
            Err(crate::store::Error::MissingObject(_)) => Ok(None),
            Err(error) => Err(Error::from(error)),
        };
        let mut budget = glob::budget();
        let mut result = Vec::new();
        for (original, replacement) in refs {
            let name = original.to_hex()?;
            budget = budget
                .checked_sub(pattern.len().saturating_mul(name.len() + 1))
                .ok_or(Error::UnsupportedCapability(
                    "replace pattern exceeds work limit",
                ))?;
            if glob::wild(pattern, &name, false, false) {
                let kinds = if kinds {
                    Some((kind(original)?, kind(replacement)?))
                } else {
                    None
                };
                result.push(Replacement {
                    original: original.into(),
                    replacement: replacement.into(),
                    kinds,
                });
            }
        }
        Ok(result)
    }

    pub fn set_replacement(
        &self,
        original: &BStr,
        replacement: &BStr,
        force: bool,
        log: &RefLog,
    ) -> Result<(), Error> {
        replace::without_objects(|| {
            let original = self.resolve(original)?;
            let replacement = self.resolve(replacement)?;
            let mut raw = crate::store::odb::ReadSession::new(self.inner.local_object_database()?);
            let old_kind = raw.read(original.oid())?.kind;
            let new_kind = raw.read(replacement.oid())?.kind;
            if !force && old_kind != new_kind {
                return Err(Error::UnexpectedKind {
                    expected: old_kind.into(),
                    actual: new_kind.into(),
                });
            }
            let edits = self.prepare_replacement(original, replacement, force)?;
            self.edit_refs(&edits, log, || Ok(true))?;
            Ok(())
        })
    }

    pub fn graft_replacement(
        &self,
        original: &BStr,
        parents: &[&[u8]],
        force: bool,
        log: &RefLog,
    ) -> Result<(), Error> {
        replace::without_objects(|| {
            let original = self.commit_id(original)?;
            let names = parents
                .iter()
                .map(|parent| parent.as_bstr())
                .collect::<Vec<_>>();
            let parents = self.commit_ids(&names)?;
            let raw = self
                .inner
                .local_object_database()?
                .read_one(original.oid())?;
            let content = graft(&raw.data, self.object_hash(), &parents)?;
            let replacement = super::hash_object(self.object_hash(), ObjectKind::Commit, &content)?;
            if replacement == original {
                return Err(Error::UnsupportedCapability(
                    "graft leaves the commit unchanged",
                ));
            }
            let edits = self.prepare_replacement(original, replacement, force)?;
            let anchors = RefAnchors::open(self)?;
            super::object::check_object_store(&anchors.common)?;
            super::commit::validate_signature(&log.committer)?;
            if self.inner.transport_reftable()?.is_none() {
                self.preflight_ref(&anchors, &edits[0].name, true)?;
            }
            self.write_loose_object_at(&anchors.common, ObjectKind::Commit, &content)?;
            super::failpoint("replace.graft-object-written")?;
            self.edit_refs(&edits, log, || Ok(true))?;
            Ok(())
        })
    }

    pub fn delete_replacements(
        &self,
        names: &[&[u8]],
        log: &RefLog,
    ) -> Result<Vec<ObjectId>, Error> {
        replace::without_objects(|| {
            let base = replace::base()?;
            let refs = replace::snapshot(&self.inner, &base)?;
            let mut edits = Vec::new();
            let mut ids = Vec::new();
            for &name in names {
                // The original object may already have been garbage collected.
                let id = self.parse_ref_edit_oid(name.as_bstr())?;
                let Some(&previous) = refs.get(&id.oid()) else {
                    return Err(crate::store::Error::MissingRef(replace_name(&base, id)?).into());
                };
                edits.push(RefEdit {
                    name: replace_name(&base, id)?,
                    action: RefAction::Delete,
                    expected: RefExpectation::MustEqual(previous.into()),
                });
                ids.push(id);
            }
            self.edit_refs(&edits, log, || Ok(true))?;
            Ok(ids)
        })
    }

    fn prepare_replacement(
        &self,
        original: ObjectId,
        replacement: ObjectId,
        force: bool,
    ) -> Result<Vec<RefEdit>, Error> {
        let base = replace::base()?;
        let mut refs = replace::snapshot(&self.inner, &base)?;
        let name = replace_name(&base, original)?;
        let previous = refs.insert(original.oid(), replacement.oid());
        if previous.is_some() && !force {
            return Err(Error::AlreadyExists(
                self.git_dir().join(String::from_utf8_lossy(&name).as_ref()),
            ));
        }
        replace::resolve(&refs, original.oid())?;
        let mut edits = vec![RefEdit {
            name,
            action: RefAction::Set(replacement),
            expected: expectation(previous),
        }];
        let mut id = replacement.oid();
        // Verify every downstream mapping, including the absent terminal
        // mapping. Two writers cannot independently create opposite edges.
        loop {
            let next = refs.get(&id).copied();
            edits.push(RefEdit {
                name: replace_name(&base, id.into())?,
                action: RefAction::Verify,
                expected: expectation(next),
            });
            let Some(next) = next else { break };
            id = next;
        }
        Ok(edits)
    }
}

fn expectation(previous: Option<crate::store::Oid>) -> RefExpectation {
    previous.map_or(RefExpectation::MustNotExist, |oid| {
        RefExpectation::MustEqual(oid.into())
    })
}

fn replace_name(base: &[u8], original: ObjectId) -> Result<Vec<u8>, Error> {
    Ok([base, &original.oid().to_hex()?].concat())
}

fn graft(
    data: &[u8],
    hash: crate::store::HashKind,
    parents: &[ObjectId],
) -> Result<Vec<u8>, Error> {
    let old = Commit::parse(data, hash)?;
    let (header, message) = split_message(data)?;
    let mut lines = header.split_inclusive(|&byte| byte == b'\n');
    let mut result = lines.next().unwrap_or_default().to_vec();
    for parent in parents {
        result.extend_from_slice(format!("parent {parent}\n").as_bytes());
    }
    let mut signature = false;
    for line in lines.skip(old.parents.len()) {
        if !line.starts_with(b" ") {
            signature = line.starts_with(b"gpgsig ") || line.starts_with(b"gpgsig-sha256 ");
            if old.parents != parents && line.starts_with(b"mergetag ") {
                let target = crate::inspection::object_link_line(
                    line.trim_ascii_end(),
                    b"mergetag object ",
                    hash,
                )?;
                if !parents.contains(&target) {
                    return Err(Error::UnsupportedCapability(
                        "graft removes a parent recorded by a mergetag",
                    ));
                }
            }
        }
        if !signature {
            result.extend_from_slice(line);
        }
    }
    result.push(b'\n');
    result.extend_from_slice(message);
    Ok(result)
}
