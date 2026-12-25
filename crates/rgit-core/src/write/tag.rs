//! Tag objects and compare-and-swap publication on both ref backends.

use std::path::Path;

use rgit_kernel::{oid::Oid, refname::validate_refname};

use crate::{
    Error, ObjectKind,
    reftable::{Change, Record, RefValue},
    signing::{Signer, Signing},
    store::{self, glob},
};

use super::{
    Signature,
    branch::{
        LocalRepository, WorkflowError, boxed, confirm, direct, is_parent, join, optional_lock,
        preflight_path,
    },
    commit::validate_signature,
    failpoint,
    object::{check_object_store, install_object},
    refs::{create_ref_dirs, format_signature},
};

const TAGS: &[u8] = b"refs/tags/";
const PACKED: &[u8] = b"packed-refs";

impl LocalRepository {
    pub fn discover_tags(path: &Path) -> Result<Self, Error> {
        Self::from_store(store::Repository::discover_transport(path).map_err(boxed)?)
    }

    pub fn tags(&self, patterns: &[&[u8]]) -> Result<Vec<Vec<u8>>, Error> {
        let mut tags = Vec::new();
        let mut budget = glob::budget();
        for reference in self.store.references()? {
            let Some(name) = reference.name.strip_prefix(TAGS) else {
                continue;
            };
            if patterns.is_empty() {
                tags.push(name.to_vec());
                continue;
            }
            for &pattern in patterns {
                budget = budget
                    .checked_sub(pattern.len().saturating_mul(name.len() + 1))
                    .ok_or(WorkflowError::Limit("tag pattern matching"))?;
                if glob::wild(pattern, name, false, false) {
                    tags.push(name.to_vec());
                    break;
                }
            }
        }
        Ok(tags)
    }

    pub fn tag_signing_default(&self, annotated: bool) -> Result<bool, Error> {
        let boolean = |name| -> Result<bool, Error> {
            for config in self
                .store
                .worktree_config()
                .into_iter()
                .chain(Some(self.store.config()))
            {
                if let Some(value) = config.boolean(b"tag", name)? {
                    return Ok(value);
                }
            }
            Ok(false)
        };
        Ok(boolean(b"gpgsign")? || (annotated && boolean(b"forcesignannotated")?))
    }

    pub fn create_tag(
        &self,
        short: &[u8],
        revision: &[u8],
        annotation: Option<(&Signature, &[u8])>,
        force: bool,
    ) -> Result<(), Error> {
        self.create_tag_with_signing(short, revision, annotation, force, Signing::Config)
    }

    pub fn create_tag_with_signing(
        &self,
        short: &[u8],
        revision: &[u8],
        annotation: Option<(&Signature, &[u8])>,
        force: bool,
        signing: Signing<'_>,
    ) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        let name = tag_name(short)?;
        let signing_default =
            matches!(signing, Signing::Config) && self.tag_signing_default(annotation.is_some())?;
        let signer = Signer::new(&self.store, signing, signing_default)?;
        if signer.is_some() && annotation.is_none() {
            return Err(Error::UnsupportedCapability(
                "signed tag requires a tagger and message",
            ));
        }
        check_object_store(&self.common)?;
        let target = self.store.resolve(revision)?;
        let db = self.store.object_database()?;
        let object = db.read_one(target)?;
        let peeled = db.peel_tags(target)?.0;
        let stack = self.store.transport_reftable()?;
        let expected = if let Some(stack) = &stack {
            raw_value(stack, &name)?
        } else {
            preflight_path(&self.common, &name)?;
            self.direct_ref(&name)?.map(direct_value)
        };
        if expected.is_some() && !force {
            return Err(WorkflowError::Conflict(name).into());
        }
        self.check_tag_namespace(&name)?;
        let id = if let Some((tagger, message)) = annotation {
            validate_signature(tagger)?;
            if message.contains(&0) {
                return Err(WorkflowError::Malformed("tag message").into());
            }
            let kind = ObjectKind::from(object.kind);
            let mut data = [
                b"object ".as_slice(),
                &target.to_hex()?,
                b"\ntype ",
                kind.as_str().as_bytes(),
                b"\ntag ",
                short,
                b"\ntagger ",
                &format_signature(tagger),
                b"\n\n",
                message,
            ]
            .concat();
            // Unsigned messages are already cleaned by the caller. In
            // verbatim mode even a missing final newline is significant.
            if signer.is_some() && !message.is_empty() && !message.ends_with(b"\n") {
                data.push(b'\n');
            }
            if let Some(signer) = signer {
                let armor = signer.sign(&data)?;
                data.extend_from_slice(&armor);
            }
            self.sync_object(target)?;
            install_object(&self.common, self.hash(), ObjectKind::Tag, &data)?.oid()
        } else {
            self.sync_object(target)?;
            target
        };

        if let Some(stack) = stack {
            let value = if id == peeled {
                direct_value(id)
            } else {
                RefValue::Peeled(id.as_bytes().to_vec(), peeled.as_bytes().to_vec())
            };
            stack
                .update_with(
                    &[Change {
                        name: name.clone(),
                        expected,
                        value,
                    }],
                    &[],
                    || {
                        self.check_tag_namespace(&name)?;
                        failpoint("tag.before-publish")?;
                        Ok(())
                    },
                )
                .map_err(boxed)?;
        } else {
            create_ref_dirs(&self.common, &name)?;
            let mut lock = self.store.lock_ref(&self.common, &name)?;
            let packed = self.store.lock_ref(&self.common, PACKED)?;
            if self.direct_ref(&name)?.map(direct_value) != expected {
                return Err(WorkflowError::Conflict(name).into());
            }
            self.check_tag_namespace(&name)?;
            lock.write_all(&direct(id)?)?;
            lock.sync_content()?;
            failpoint("tag.before-publish")?;
            packed.confirm_ownership()?;
            lock.publish_synced()?;
        }
        Ok(())
    }

    fn check_tag_namespace(&self, name: &[u8]) -> Result<(), Error> {
        for reference in self.store.references()? {
            let other = &reference.name;
            if other != name
                && (is_parent(other, name)
                    || is_parent(name, other)
                    || (self.store.settings().ignore_case && name.eq_ignore_ascii_case(other)))
            {
                return Err(WorkflowError::Conflict(name.to_vec()).into());
            }
        }
        Ok(())
    }

    pub fn delete_tag(&self, short: &[u8]) -> Result<crate::ObjectId, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        let name = tag_name(short)?;
        if let Some(stack) = self.store.transport_reftable()? {
            let expected =
                raw_value(&stack, &name)?.ok_or_else(|| WorkflowError::Conflict(name.clone()))?;
            let id = match &expected {
                RefValue::Direct(id) | RefValue::Peeled(id, _) => Oid::from_bytes(self.hash(), id)?,
                RefValue::Deletion | RefValue::Symbolic(_) => {
                    return Err(WorkflowError::Malformed("tag reference").into());
                }
            };
            stack
                .update(
                    &[Change {
                        name,
                        expected: Some(expected),
                        value: RefValue::Deletion,
                    }],
                    &[],
                )
                .map_err(boxed)?;
            return Ok(id.into());
        }

        self.delete_files_ref(&name, "tag.before-delete")
            .map(Into::into)
    }

    pub(super) fn delete_files_ref(&self, name: &[u8], point: &'static str) -> Result<Oid, Error> {
        preflight_path(&self.common, name)?;
        let expected = self
            .direct_ref(name)?
            .ok_or_else(|| WorkflowError::Conflict(name.to_vec()))?;
        let log = join(b"logs", name);
        preflight_path(&self.common, &log)?;
        let lock = optional_lock(&self.store, &self.common, name)?;
        let log_guard = optional_lock(&self.store, &self.common, &log)?;
        let packed = self.store.lock_ref(&self.common, PACKED)?;
        let snapshot = self.packed()?;
        self.check_branch(name, Some(expected))?;
        failpoint(point)?;
        self.check_branch(name, Some(expected))?;
        confirm(&lock)?;
        confirm(&log_guard)?;
        packed.confirm_ownership()?;
        self.remove_branch(name, snapshot, packed, log_guard.is_some())?;
        Ok(expected)
    }
}

fn tag_name(short: &[u8]) -> Result<Vec<u8>, Error> {
    let name = [TAGS, short].concat();
    if short.starts_with(b"-") || validate_refname(&name).is_err() {
        return Err(Error::InvalidRefName(name));
    }
    Ok(name)
}

fn direct_value(id: Oid) -> RefValue {
    RefValue::Direct(id.as_bytes().to_vec())
}

fn raw_value(stack: &crate::reftable::Stack, name: &[u8]) -> Result<Option<RefValue>, Error> {
    let value = stack.snapshot().map_err(boxed)?.and_then(|table| {
        table.refs.into_iter().find_map(|entry| match entry.record {
            Record::Ref { value, .. } if entry.key == name && value != RefValue::Deletion => {
                Some(value)
            }
            Record::Ref { .. } | Record::Log(_) | Record::Object(_) | Record::Index(_) => None,
        })
    });
    if matches!(value, Some(RefValue::Symbolic(_))) {
        return Err(Error::UnsupportedCapability("symbolic tags"));
    }
    Ok(value)
}
