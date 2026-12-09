use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::oid::{ObjectKind, Oid};

use crate::{
    Error, ObjectId, Repository,
    fsx::Kind,
    inspection::store_corrupt,
    log_show,
    store::{self, odb::ReadSession},
    transport::object_links,
};

use super::{MAX_EDGES, MAX_OBJECTS, Storage, boxed, expect_kind, loose_path};

#[derive(Clone, Copy, Debug, Default)]
pub struct FsckOptions {
    pub strict: bool,
    pub connectivity_only: bool,
}

#[derive(Default)]
pub struct FsckReport {
    pub dangling: Vec<(crate::ObjectKind, ObjectId)>,
    pub missing: Vec<(Option<crate::ObjectKind>, ObjectId)>,
    pub errors: Vec<Error>,
    /// Bits for object/storage (1), connectivity (2), refs (8), and commit-graph (16).
    pub status: u8,
}

impl FsckReport {
    fn error(&mut self, bit: u8, error: Error) {
        self.status |= bit;
        self.errors.push(error);
    }

    fn missing(&mut self, kind: Option<ObjectKind>, id: Oid) {
        self.status |= 2;
        self.missing.push((kind.map(Into::into), id.into()));
    }
}

impl Repository {
    pub fn fsck(&self, options: FsckOptions) -> Result<FsckReport, Error> {
        let storage = Storage::open(self)?;
        let shallow = storage.graph_policy()?;
        let mut report = FsckReport::default();
        let mut reader = ReadSession::new(&storage.db);
        let loose = storage.loose()?;
        let packs = match reader.pack_inventory(!options.connectivity_only) {
            Ok(packs) => packs,
            Err(error) => {
                let bit = if options.connectivity_only {
                    2
                } else if matches!(error, store::Error::Checksum("object index")) {
                    1
                } else {
                    3
                };
                report.error(bit, error.into());
                // The catalog may already contain the affected pack. Still
                // check the refs, loose objects and independent metadata.
                BTreeMap::new()
            }
        };
        let mut ids: BTreeSet<_> = loose.keys().copied().collect();
        ids.extend(packs.values().flat_map(|rows| rows.keys().copied()));
        if ids.len() > MAX_OBJECTS {
            return Err(store::Error::Limit("fsck object count").into());
        }

        let mut roots = Vec::new();
        match storage.refs() {
            Ok(refs) => roots.extend(refs),
            Err(error) => report.error(8, error),
        }
        storage.index_roots(&storage.git, &mut roots)?;
        if let Err(error) = storage.log_and_linked_roots(&mut roots) {
            report.error(8, error);
        }
        if !options.connectivity_only
            && let Err(error) = super::commit_graph::verify(&storage)
            && !matches!(&error, Error::Store(source) if matches!(source.as_ref(), store::Error::Checksum("object index")))
        {
            report.error(16, error);
        }

        let mut parents: BTreeSet<_> = roots.iter().map(|&(id, _)| id).collect();
        let mut kinds = BTreeMap::new();
        let mut absent: BTreeMap<Oid, Option<ObjectKind>> = BTreeMap::new();
        let mut broken = BTreeSet::new();
        let mut edges = roots.len();
        let mut queue: Vec<_> = ids.into_iter().map(|id| (id, None)).collect();
        queue.extend(roots);
        while let Some((id, expected)) = queue.pop() {
            if let Some(&kind) = kinds.get(&id) {
                if let Err(error) = expect_kind(expected, kind) {
                    report.error(2, error);
                }
                continue;
            }
            if let Some(kind) = absent.get_mut(&id) {
                if kind.is_none() {
                    *kind = expected;
                }
                continue;
            }
            if broken.contains(&id) {
                continue;
            }
            if options.connectivity_only
                && expected == Some(ObjectKind::Blob)
                && (loose
                    .get(&id)
                    .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }))
                    || packs.values().any(|rows| rows.contains_key(&id)))
            {
                kinds.insert(id, ObjectKind::Blob);
                continue;
            }
            let object = match reader.read(id) {
                Ok(object) => object,
                Err(store::Error::MissingObject(_)) => {
                    absent.insert(id, expected);
                    continue;
                }
                Err(error) => {
                    // If the catalog already reported this index checksum,
                    // keep its storage bit and avoid a second diagnostic per ref.
                    if !matches!(error, store::Error::Checksum("object index")) {
                        let bit = if loose.contains_key(&id) || !parents.contains(&id) {
                            1
                        } else {
                            3
                        };
                        report.error(bit, object_error(id, error.into()));
                    }
                    broken.insert(id);
                    continue;
                }
            };
            kinds.insert(id, object.kind);
            if let Err(error) = expect_kind(expected, object.kind) {
                report.error(2, error);
            }
            if options.strict {
                let result = match object.kind {
                    ObjectKind::Commit => {
                        log_show::Commit::parse(&object.data, storage.hash).map(|_| ())
                    }
                    ObjectKind::Tree => rgit_kernel::tree::decode(&object.data, storage.hash)
                        .map(|_| ())
                        .map_err(Error::from),
                    ObjectKind::Tag => log_show::split_message(&object.data).map(|_| ()),
                    ObjectKind::Blob => Ok(()),
                };
                if let Err(error) = result {
                    report.error(1, object_error(id, error));
                }
            }
            match object_links(storage.hash, &object) {
                Ok(links) => {
                    edges += links.len();
                    if edges > MAX_EDGES {
                        return Err(store::Error::Limit("fsck object links").into());
                    }
                    for (target, kind) in links {
                        if shallow.contains(&id) && kind == ObjectKind::Commit {
                            continue;
                        }
                        parents.insert(target);
                        queue.push((target, Some(kind)));
                    }
                }
                Err(error) => report.error(1, object_error(id, boxed(error))),
            }
        }
        // Check physical loose copies independently of the object resolver.
        if !options.connectivity_only {
            for (&id, &meta) in &loose {
                if !matches!(meta.kind, Kind::File { .. }) {
                    report.error(1, store_corrupt("non-regular loose object"));
                } else if !broken.contains(&id)
                    && storage.objects.lstat(&loose_path(id))? != Some(meta)
                {
                    report.error(1, object_error(id, super::changed("loose object")));
                }
            }
        }
        // Verify cached peeled IDs independently of connectivity.
        if !options.connectivity_only && report.status & 1 == 0 {
            for reference in self.inner.reference_names_and_ids().unwrap_or_default() {
                if let Some(peeled) = reference.peeled {
                    match reader.peel(reference.oid, None) {
                        Ok((actual, _)) if actual == peeled && actual != reference.oid => {}
                        Ok(_) => report.error(8, store_corrupt("incorrect peeled reference ID")),
                        Err(store::Error::MissingObject(oid)) => report.missing(None, oid),
                        Err(error) => report.error(8, error.into()),
                    }
                }
            }
        }
        for (id, kind) in absent {
            report.missing(kind, id);
        }
        report.missing.sort_unstable_by_key(|&(_, id)| id);
        report.missing.dedup_by_key(|&mut (_, id)| id);
        report.dangling = kinds
            .into_iter()
            .filter(|(id, _)| !parents.contains(id))
            .map(|(id, kind)| (kind.into(), id.into()))
            .collect();
        Ok(report)
    }
}

#[derive(Debug)]
struct ObjectError {
    id: ObjectId,
    source: Error,
}

impl std::fmt::Display for ObjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object {}: {}", self.id, self.source)
    }
}

impl std::error::Error for ObjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn object_error(id: Oid, source: Error) -> Error {
    boxed(ObjectError {
        id: id.into(),
        source,
    })
}
