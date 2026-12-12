use std::io::Write;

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

pub(super) fn pack_refs(storage: &Storage<'_>) -> Result<(), Error> {
    if let Some(stack) = storage.stack()? {
        stack.compact().map_err(boxed)?;
        return Ok(());
    }
    let root = &storage.common;
    let lock = storage.repo.inner.lock_ref(root, PACKED)?;
    let previous = read_optional(root, PACKED, MAX_METADATA)?;
    let values = storage.repo.inner.files_ref_values()?;
    let mut packed = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
    let mut loose = Vec::new();
    let mut objects = ReadSession::new(&storage.db);
    for (name, value) in values {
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
        let raw = match value {
            RefValue::Direct(id) | RefValue::Peeled(id, _) => id,
            RefValue::Symbolic(_) | RefValue::Deletion => continue,
        };
        let id = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(storage.hash, &raw)?);
        write!(packed, "{id} ")?;
        packed.extend_from_slice(&name);
        packed.push(b'\n');
        let (peeled, _) = objects.peel(id.oid(), None)?;
        if peeled != id.oid() {
            writeln!(packed, "^{}", ObjectId::from(peeled))?;
        }
        if packed.len() > MAX_METADATA {
            return Err(crate::store::Error::Limit("packed refs").into());
        }
        if let Some(meta) = root.lstat(&name)?
            && matches!(meta.kind, Kind::File { .. })
        {
            loose.push((name, id, meta));
        }
    }
    let mut guard = lock;
    if previous.as_deref() != Some(packed.as_slice()) {
        guard.write_all(&packed)?;
        guard.sync_content()?;
        failpoint("maintenance.refs-before-publish")?;
        if read_optional(root, PACKED, MAX_METADATA)? != previous {
            return Err(changed("packed-refs"));
        }
        guard.publish_synced()?;
        failpoint("maintenance.refs-after-publish")?;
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
                root.sub(&name[..at])?.sync()?;
            }
        }
    }
    Ok(())
}
