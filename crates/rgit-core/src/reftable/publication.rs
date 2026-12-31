//! Evidence for a successor that replaced tables.list after our rename.
use std::borrow::Cow;

use super::{
    Anchor, Entry, Error, Header, LIST, Layer, LockFile, Record, Table, check_lock, file,
    load_layers, read, reload_after, write_table,
};
use crate::write::ObservedTarget;

pub(super) struct StagedList<'a> {
    dir: &'a Anchor,
    name: Vec<u8>,
    bytes: Cow<'a, [u8]>,
}

pub(super) fn stage_list<'a>(
    dir: &'a Anchor,
    lock: &mut LockFile<'_>,
    prefix: &[Layer],
    header: Header,
    bytes: impl Into<Cow<'a, [u8]>>,
) -> Result<StagedList<'a>, Error> {
    let names: Vec<&[u8]> = prefix.iter().map(|layer| layer.name.as_slice()).collect();
    stage_list_names(dir, lock, &names, header, bytes)
}

pub(super) fn stage_list_names<'a>(
    dir: &'a Anchor,
    lock: &mut LockFile<'_>,
    prefix: &[&[u8]],
    header: Header,
    bytes: impl Into<Cow<'a, [u8]>>,
) -> Result<StagedList<'a>, Error> {
    check_lock(dir, lock)?;
    let bytes = bytes.into();
    let name = write_table(dir, header, &bytes)?;
    let mut list =
        Vec::with_capacity(prefix.iter().map(|n| n.len() + 1).sum::<usize>() + name.len() + 1);
    for name in prefix
        .iter()
        .copied()
        .chain(std::iter::once(name.as_slice()))
    {
        list.extend_from_slice(name);
        list.push(b'\n');
    }
    lock.write_all(&list)?;
    Ok(StagedList { dir, name, bytes })
}

impl StagedList<'_> {
    pub(super) fn publish_synced(self, lock: LockFile<'_>) -> Result<(), Error> {
        Ok(lock.publish_synced_with_successor(&|observed| self.acknowledged(observed))?)
    }

    // Start from the list captured by the lock's single-handle observation.
    // Only reload tables.list when a table named in the observed list was
    // concurrently pruned after a newer compaction replaced tables.list.
    // Malformed, truncated, stale or corrupted lists never reload.
    fn acknowledged(&self, observed: &ObservedTarget) -> bool {
        let ObservedTarget::File { content, len, .. } = observed else {
            return false;
        };
        if content.len() as u64 != *len {
            return false;
        }
        let Ok(ours) = file::decode(&self.bytes) else {
            return false;
        };
        let mut list = Cow::Borrowed(content.as_slice());
        for _ in 0..64 {
            // Filenames are opaque to readers. Validate the actual tables,
            // including hash, ordering and ranges, through the held directory.
            match load_layers(self.dir, &list, ours.header.hash) {
                Ok(layers) => return contains_or_supersedes(&layers, &self.name, &ours),
                Err(error) if reload_after(&error) => {
                    let Ok(next) = read(self.dir, LIST) else {
                        return false;
                    };
                    if next == *list {
                        return false;
                    }
                    list = Cow::Owned(next);
                }
                Err(_) => return false,
            }
        }
        false
    }
}

fn contains_or_supersedes(layers: &[Layer], name: &[u8], ours: &Table) -> bool {
    if let Some(layer) = layers.iter().find(|layer| layer.name == name) {
        return layer.table == *ours;
    }
    layers.iter().any(|layer| supersedes(&layer.table, ours))
}

// A compaction can absorb older layers without advancing the maximum.
// Require strict containment in one layer, never a disjoint higher tip or
// another writer's table at the same index. Check retained records too:
// a wider range alone does not prove a particular ref survived (REQ-REFTABLE-006).
fn supersedes(next: &Table, ours: &Table) -> bool {
    let old = ours.header;
    let new = next.header;
    if new.min > old.min || new.max < old.max || (new.min, new.max) == (old.min, old.max) {
        return false;
    }
    if ours.refs.is_empty() && ours.logs.is_empty() {
        return false;
    }
    ours.refs
        .iter()
        .all(|entry| match lookup(&next.refs, entry) {
            Some(Record::Ref { update, .. }) if *update > old.max => true,
            record => record == Some(&entry.record),
        })
        && ours.logs.iter().all(|entry| {
            let record = lookup(&next.logs, entry);
            if record == Some(&entry.record) {
                return true;
            }
            // Deleting a ref writes a tombstone for each live log key.
            // A concurrent compaction can replace a log from our input
            // suffix before we observe the rename. Require that exact
            // tombstone AND a strictly newer update of the same ref.
            if !matches!(entry.record, Record::Log(Some(_)))
                || !matches!(record, Some(Record::Log(None)))
            {
                return false;
            }
            let Ok((name, _)) = super::split_log_key(&entry.key) else {
                return false;
            };
            let Ok(i) = next
                .refs
                .binary_search_by(|other| other.key.as_slice().cmp(name))
            else {
                return false;
            };
            matches!(next.refs[i].record,Record::Ref{update,..} if update>old.max)
        })
}

fn lookup<'a>(entries: &'a [Entry], entry: &Entry) -> Option<&'a Record> {
    let index = entries
        .binary_search_by(|other| other.key.cmp(&entry.key))
        .ok()?;
    Some(&entries[index].record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx::Root;
    use crate::reftable::{Hash, RefValue};
    use rgit_kernel::reftable::log_key;
    use std::fs;

    fn table(hash: Hash, min: u64, max: u64, update: u64) -> Table {
        Table {
            header: Header::unaligned(hash, min, max),
            refs: vec![Entry {
                key: b"refs/heads/main".to_vec(),
                record: Record::Ref {
                    update,
                    value: RefValue::Direct(vec![update as u8; hash.width()]),
                },
            }],
            logs: vec![],
        }
    }

    fn observed(content: &[u8]) -> ObservedTarget {
        ObservedTarget::File {
            id: (1, 2),
            content: content.to_vec(),
            len: content.len() as u64,
        }
    }

    #[test]
    fn only_complete_valid_lists_can_witness_a_publication() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let dir = Anchor::open(root.path(), Root::GitDir)?;
        let staged = StagedList {
            dir: &dir,
            name: b"ours.ref".to_vec(),
            bytes: file::encode(&table(Hash::Sha1, 2, 2, 2))?.into(),
        };
        fs::write(root.path().join("ours.ref"), &staged.bytes)?;
        fs::write(
            root.path().join("later.ref"),
            file::encode(&table(Hash::Sha1, 3, 3, 3))?,
        )?;
        fs::write(
            root.path().join("wrong.ref"),
            file::encode(&table(Hash::Sha256, 3, 3, 3))?,
        )?;
        fs::write(root.path().join("broken.ref"), b"REFT")?;
        assert!(staged.acknowledged(&observed(b"ours.ref\nlater.ref\n")));
        for list in [
            b"".as_slice(),
            b"later.ref\n",
            b"ours.ref",
            b"ours.ref\n../x.ref\n",
            b"ours.ref\nOURS.ref\n",
            b"ours.ref\nmissing.ref\n",
            b"ours.ref\nbroken.ref\n",
            b"ours.ref\nwrong.ref\n",
            b"later.ref\nours.ref\n",
        ] {
            assert!(!staged.acknowledged(&observed(list)), "{list:?}");
        }
        for target in [
            ObservedTarget::Absent,
            ObservedTarget::NotRegular { id: (1, 2) },
            ObservedTarget::Unavailable {
                id: Some((1, 2)),
                kind: std::io::ErrorKind::PermissionDenied,
                raw_os_error: None,
                message: "denied".into(),
            },
            // The captured prefix ends on a complete line and names us.
            ObservedTarget::File {
                id: (1, 2),
                content: b"ours.ref\n".to_vec(),
                len: 65_537,
            },
        ] {
            assert!(!staged.acknowledged(&target), "{target:?}");
        }
        fs::write(
            root.path().join("ours.ref"),
            file::encode(&table(Hash::Sha1, 1, 1, 1))?,
        )?;
        assert!(!staged.acknowledged(&observed(b"ours.ref\n")));
        // A covering layer cannot excuse corruption under our exact name.
        fs::write(
            root.path().join("later.ref"),
            file::encode(&table(Hash::Sha1, 2, 3, 3))?,
        )?;
        assert!(!staged.acknowledged(&observed(b"ours.ref\nlater.ref\n")));
        Ok(())
    }

    #[test]
    fn compaction_requires_strict_coverage_and_retained_or_newer_records() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let dir = Anchor::open(root.path(), Root::GitDir)?;
        let path = root.path().join("compacted.ref");
        let list = observed(b"compacted.ref\n");
        for hash in [Hash::Sha1, Hash::Sha256] {
            let mut ours = table(hash, 2, 3, 3);
            ours.logs.push(Entry {
                key: log_key(b"refs/heads/main", 2)?,
                record: Record::Log(None),
            });
            let staged = StagedList {
                dir: &dir,
                name: b"ours.ref".to_vec(),
                bytes: file::encode(&ours)?.into(),
            };
            for (min, max, update, accepted) in [
                (2, 3, 3, false), // same range, different table
                (1, 3, 3, true),  // compactor absorbed an older layer
                (2, 4, 3, true),  // later append retained our ref
                (2, 4, 4, true),  // later append superseded our ref
                (3, 4, 4, false), // only partial coverage
                (1, 4, 2, false), // regressed ref
            ] {
                let mut next = table(hash, min, max, update);
                next.logs.clone_from(&ours.logs);
                fs::write(&path, file::encode(&next)?)?;
                assert_eq!(staged.acknowledged(&list), accepted, "{hash:?} {next:?}");
            }
            let mut next = table(hash, 1, 4, 3);
            fs::write(&path, file::encode(&next)?)?;
            assert!(!staged.acknowledged(&list), "lost reflog tombstone");
            next.logs.clone_from(&ours.logs);
            next.refs[0].record = Record::Ref {
                update: 3,
                value: RefValue::Deletion,
            };
            fs::write(&path, file::encode(&next)?)?;
            assert!(
                !staged.acknowledged(&list),
                "conflicting value at our index"
            );
            next.refs.clear();
            fs::write(&path, file::encode(&next)?)?;
            assert!(!staged.acknowledged(&list), "lost ref");
            ours.refs.clear();
            ours.logs.clear();
            assert!(
                !supersedes(&next, &ours),
                "empty publication has no record evidence"
            );
        }
        Ok(())
    }

    #[test]
    fn compacted_log_deletion_needs_both_the_tombstone_and_a_newer_ref() -> Result<(), Error> {
        for hash in [Hash::Sha1, Hash::Sha256] {
            let mut ours = table(hash, 2, 3, 3);
            ours.logs.push(Entry {
                key: log_key(b"refs/heads/main", 2)?,
                record: Record::Log(Some(super::super::LogUpdate {
                    old: vec![1; hash.width()],
                    new: vec![2; hash.width()],
                    name: b"name".to_vec(),
                    email: b"email".to_vec(),
                    seconds: 1,
                    offset_hhmm: 0,
                    message: vec![],
                })),
            });
            let mut next = table(hash, 1, 4, 4);
            assert!(!supersedes(&next, &ours));
            next.logs.push(Entry {
                key: ours.logs[0].key.clone(),
                record: Record::Log(None),
            });
            assert!(supersedes(&next, &ours));
            next.refs[0].record = Record::Ref {
                update: 4,
                value: RefValue::Deletion,
            };
            assert!(supersedes(&next, &ours));
            next.refs.clone_from(&ours.refs);
            assert!(!supersedes(&next, &ours));
            next.refs.push(Entry {
                key: b"refs/heads/other".to_vec(),
                record: Record::Ref {
                    update: 4,
                    value: RefValue::Deletion,
                },
            });
            assert!(!supersedes(&next, &ours));
        }
        Ok(())
    }

    #[test]
    fn pruned_successor_list_reloads_current_tables_list() -> Result<(), Error> {
        for hash in [Hash::Sha1, Hash::Sha256] {
            let root = tempfile::tempdir()?;
            let dir = Anchor::open(root.path(), Root::GitDir)?;
            let ours = table(hash, 2, 2, 2);
            let staged = StagedList {
                dir: &dir,
                name: b"000000000002-000000000002-ours.ref".to_vec(),
                bytes: file::encode(&ours)?.into(),
            };
            let compacted = table(hash, 1, 3, 3);
            fs::write(
                root.path().join("000000000001-000000000003-compacted.ref"),
                file::encode(&compacted)?,
            )?;
            let stale = table(hash, 1, 1, 1);
            fs::write(
                root.path().join("000000000001-000000000001-stale.ref"),
                file::encode(&stale)?,
            )?;

            // Transient observed list whose tables were already compacted and pruned.
            let pruned = observed(
                b"000000000001-000000000001-pruned.ref\n000000000002-000000000002-pruned.ref\n",
            );
            fs::write(
                root.path().join("tables.list"),
                b"000000000001-000000000003-compacted.ref\n",
            )?;
            assert!(
                staged.acknowledged(&pruned),
                "{hash:?}: should reload current tables.list after concurrent prune"
            );

            // Malformed or truncated observations never reload even when tables.list is valid.
            assert!(
                !staged.acknowledged(&observed(b"000000000001-000000000001-pruned.ref")),
                "{hash:?}: malformed list must not reload"
            );
            assert!(
                !staged.acknowledged(&ObservedTarget::File {
                    id: (1, 2),
                    content: b"000000000001-000000000001-pruned.ref\n".to_vec(),
                    len: 65_537,
                }),
                "{hash:?}: truncated list must not reload"
            );

            // If tables.list still names the missing table, reject as uncertain.
            fs::write(
                root.path().join("tables.list"),
                b"000000000001-000000000001-pruned.ref\n000000000002-000000000002-pruned.ref\n",
            )?;
            assert!(
                !staged.acknowledged(&pruned),
                "{hash:?}: genuine missing table must not be acknowledged"
            );

            // If tables.list was replaced by a stale list, reject as uncertain.
            fs::write(
                root.path().join("tables.list"),
                b"000000000001-000000000001-stale.ref\n",
            )?;
            assert!(
                !staged.acknowledged(&pruned),
                "{hash:?}: stale reloaded list must not be acknowledged"
            );
        }
        Ok(())
    }
}
