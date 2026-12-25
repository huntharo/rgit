use std::{collections::BTreeMap, io::Write};

use crate::{
    Error, ObjectId,
    fsx::Kind,
    reftable::RefValue,
    store::{odb::ReadSession, read_optional},
    write::failpoint,
};

use super::{MAX_METADATA, Storage, boxed, changed};

const PACKED: &[u8] = b"packed-refs";
const REF_LIMIT: usize = 4096;

#[derive(Default)]
pub struct PackRefsOptions<'a> {
    pub all: bool,
    pub auto: bool,
    pub no_prune: bool,
    pub include: Vec<&'a crate::BStr>,
    pub exclude: Vec<&'a crate::BStr>,
}

impl PackRefsOptions<'_> {
    fn selected(&self, name: &[u8], packed: bool, budget: &mut usize) -> Result<bool, Error> {
        let mut matches = |patterns: &[&crate::BStr]| {
            for pattern in patterns {
                *budget = budget
                    .checked_sub((name.len() + 1).saturating_mul(pattern.len()))
                    .ok_or(Error::UnsupportedCapability("reference pattern work limit"))?;
                if crate::store::glob::wild(pattern, name, false, false) {
                    return Ok::<_, Error>(true);
                }
            }
            Ok(false)
        };
        Ok(!matches(&self.exclude)?
            && (self.all
                || packed
                || self.include.is_empty() && name.starts_with(b"refs/tags/")
                || matches(&self.include)?))
    }
}

impl crate::Repository {
    /// Both pack-refs and refs optimize use the maintenance publication protocol.
    pub fn pack_refs(
        &self,
        options: &PackRefsOptions<'_>,
        directory: &std::path::Path,
        overrides: &[std::ffi::OsString],
    ) -> Result<(), Error> {
        let storage = Storage::open(self)?;
        storage.mutation_policy()?;
        let mut block_size = None;
        if storage.stack()?.is_some() {
            for setting in self.config_stack(directory, None, true, overrides)? {
                let entry = setting.entry;
                if entry.section.as_ref() != b"reftable" || entry.subsection.is_some() {
                    continue;
                }
                let number = || {
                    crate::store::config_query::parse_integer(
                        entry.value.as_deref().unwrap_or_default(),
                    )
                    .map_err(|msg| Error::Other(msg.into()))
                };
                match entry.name.as_slice() {
                    b"blocksize" => match number()? {
                        0 => block_size = None,
                        n @ 1..=16777215 => block_size = Some(n as usize),
                        _ => {
                            return Err(Error::Other(
                                "reftable block size cannot exceed 16MB".into(),
                            ));
                        }
                    },
                    b"restartinterval" if !(0..=65535).contains(&number()?) => {
                        return Err(Error::Other(
                            "reftable restart interval cannot exceed 65535".into(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        pack_selected(&storage, options, block_size)
    }
}

pub(super) fn pack_refs(storage: &Storage<'_>) -> Result<(), Error> {
    pack_selected(
        storage,
        &PackRefsOptions {
            all: true,
            ..Default::default()
        },
        None,
    )
}

fn pack_selected(
    storage: &Storage<'_>,
    options: &PackRefsOptions<'_>,
    block_size: Option<usize>,
) -> Result<(), Error> {
    if let Some(stack) = storage.stack()? {
        stack
            .compact_with(options.auto, block_size)
            .map_err(boxed)?;
        return Ok(());
    }
    let root = &storage.common;
    let previous = read_optional(root, PACKED, MAX_METADATA)?;
    let existing =
        crate::store::refs::parse_packed(previous.as_deref().unwrap_or_default(), storage.hash)?;
    let values = storage.repo.inner.files_ref_values()?;
    let mut budget = crate::store::glob::budget();
    let mut packed = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
    let mut loose = Vec::new();
    let mut objects = ReadSession::new(&storage.db);
    // Cache only IDs for this snapshot. Multiple refs can point to the
    // same large object or annotated tag chain.
    let mut peeled_ids = BTreeMap::new();
    for (name, value) in &values {
        if !name.starts_with(b"refs/")
            || [
                b"refs/bisect/".as_slice(),
                b"refs/worktree/",
                b"refs/rewritten/",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        // An excluded loose ref can shadow a different packed value. Keep
        // the packed value intact and never schedule the loose file for removal.
        let old = existing.get(name);
        let selected = options.selected(name, old.is_some(), &mut budget)?;
        let (id, prune) = match value {
            RefValue::Direct(raw) | RefValue::Peeled(raw, _) if selected => {
                (rgit_kernel::oid::Oid::from_bytes(storage.hash, raw)?, true)
            }
            RefValue::Direct(_)
            | RefValue::Peeled(_, _)
            | RefValue::Symbolic(_)
            | RefValue::Deletion => {
                let Some(old) = old else { continue };
                (old.oid, false)
            }
        };
        let id = ObjectId::from(id);
        write!(packed, "{id} ")?;
        packed.extend_from_slice(name);
        packed.push(b'\n');
        let peeled = match peeled_ids.entry(id.oid()) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                *entry.insert(objects.peel(id.oid(), None)?.0)
            }
        };
        if peeled != id.oid() {
            writeln!(packed, "^{}", ObjectId::from(peeled))?;
        }
        if packed.len() > MAX_METADATA {
            return Err(crate::store::Error::Limit("packed refs").into());
        }
        if prune
            && let Some(meta) = root.lstat(name)?
            && matches!(meta.kind, Kind::File { .. })
        {
            loose.push((name.clone(), id, meta));
        }
    }
    if options.auto && loose.len() < 16.max(previous.as_ref().map_or(0, Vec::len) / 1024) {
        return Ok(());
    }
    if options.no_prune {
        loose.clear();
    }
    let publish = previous.as_deref() != Some(packed.as_slice());
    if !publish && loose.is_empty() {
        return Ok(());
    }
    let mut guard = storage.repo.inner.lock_ref(root, PACKED)?;
    if read_optional(root, PACKED, MAX_METADATA)? != previous
        || storage.repo.inner.files_ref_values()? != values
    {
        return Err(changed("packed-refs"));
    }
    if publish {
        guard.write_all(&packed)?;
        guard.sync_content()?;
        failpoint("maintenance.refs-before-publish")?;
        if read_optional(root, PACKED, MAX_METADATA)? != previous {
            return Err(changed("packed-refs"));
        }
        guard.publish_synced()?;
        failpoint("maintenance.refs-after-publish")?;
        // A successor may already own the lock. Only pruning requires
        // another locked comparison with our published snapshot.
        if loose.is_empty() {
            return Ok(());
        }
        guard = storage.repo.inner.lock_ref(root, PACKED)?;
        if read_optional(root, PACKED, MAX_METADATA)?.as_deref() != Some(packed.as_slice()) {
            return Err(changed("packed-refs"));
        }
    }
    for (name, id, meta) in loose {
        let lock = match storage.repo.inner.lock_ref(root, &name) {
            Err(Error::Locked(_)) => continue,
            other => other?,
        };
        let expected = id.to_string();
        if root.lstat(&name)? == Some(meta)
            && read_optional(root, &name, REF_LIMIT)?
                .is_some_and(|bytes| bytes.trim_ascii_end() == expected.as_bytes())
        {
            guard.confirm_ownership()?;
            lock.confirm_ownership()?;
            root.unlink(&name)?;
            if let Some(at) = name.iter().rposition(|&byte| byte == b'/') {
                root.sub(&name[..at])?
                    .sync_component(crate::fsx::FsyncComponent::Reference)?;
            }
        }
    }
    Ok(())
}
