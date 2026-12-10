//! Anchored repository maintenance and integrity checks.
mod clean;
mod commit_graph;
mod fsck;
mod gc;
pub mod pack_plumbing;
mod pack_refs;
mod repack;
mod run;

pub use clean::{CleanMode, CleanOptions};
pub use fsck::{FsckOptions, FsckReport};
pub use gc::{GcOptions, Prune};
pub use repack::RepackOptions;
pub use run::{MaintenanceOptions, Task};

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::oid::{HashKind, ObjectKind, Oid};

use crate::{
    Error, GraphLimits, ObjectId, Repository,
    fsx::{Anchor, Kind, Meta},
    inspection::store_corrupt,
    reftable::{Record, Stack},
    status::join,
    store::{
        bitmap::ObjectLinks,
        loose,
        odb::{Object, ObjectDatabase, ReadSession},
        read_optional,
    },
    write::LockFile,
};

/// Open a repository for maintenance or ancestry queries on either ref backend.
pub fn discover(directory: impl AsRef<std::path::Path>) -> Result<Repository, Error> {
    let inner = crate::store::Repository::discover_transport(directory.as_ref())?;
    Ok(Repository { inner })
}

const MAX_METADATA: usize = 64 * 1024 * 1024;
const MAX_OBJECTS: usize = 1_000_000;
const MAX_EDGES: usize = 4_000_000;

type Roots = Vec<(Oid, Option<ObjectKind>)>;

#[derive(Default)]
struct Reachable {
    links: ObjectLinks,
    commits: commit_graph::CommitCache,
}

impl Reachable {
    /// Keep a bounded amount of metadata observed during physical pack
    /// verification. The closure walk still validates every expected type.
    fn remember(&mut self, oid: Oid, object: &Object, edges_left: &mut usize) {
        if self.links.len() >= 16_384
            || *edges_left == 0
            || object.data.len() > 1024 * 1024
            || self.links.contains_key(&oid)
        {
            return;
        }
        let Ok(links) = crate::transport::object_links(oid.kind(), object) else {
            // A reachable malformed object is diagnosed by the normal walk.
            return;
        };
        if links.len() > *edges_left {
            return;
        }
        *edges_left -= links.len();
        if object.kind == ObjectKind::Commit {
            self.commits
                .insert(oid, commit_graph::decode_commit(oid, object));
        }
        self.links.insert(oid, (object.kind, links));
    }
}

struct Storage<'a> {
    repo: &'a Repository,
    git: Anchor,
    common: Anchor,
    objects: Anchor,
    db: ObjectDatabase,
    hash: HashKind,
}

impl<'a> Storage<'a> {
    fn open(repo: &'a Repository) -> Result<Self, Error> {
        let common = repo.common_anchor()?;
        let git = repo.git_dir_anchor()?;
        let hash = repo.object_hash();
        let db = ObjectDatabase::open(&common, hash)?;
        let objects = common.sub(b"objects")?;
        Ok(Self {
            repo,
            git,
            common,
            objects,
            db,
            hash,
        })
    }

    fn mutation_policy(&self) -> Result<(), Error> {
        if self
            .objects
            .lstat(b"pack/multi-pack-index.d/multi-pack-index-chain")?
            .is_some()
        {
            return Err(Error::UnsupportedCapability("incremental multi-pack-index"));
        }
        if self.objects.lstat(b"pack")?.is_some() {
            for (name, _) in self.objects.read_dir(b"pack")? {
                if name.ends_with(b".promisor") {
                    return Err(Error::UnsupportedCapability("promisor packs"));
                }
            }
        }
        Ok(())
    }

    fn deletion_policy(&self, delete: bool) -> Result<(), Error> {
        if delete && self.repo.config_bool("extensions.preciousobjects")? == Some(true) {
            return Err(Error::UnsupportedCapability("extensions.preciousObjects"));
        }
        Ok(())
    }

    fn graph_policy(&self) -> Result<BTreeSet<Oid>, Error> {
        Ok(self
            .repo
            .history_boundaries(&self.common, GraphLimits::default())?
            .into_iter()
            .map(ObjectId::oid)
            .collect())
    }

    fn refs(&self) -> Result<Roots, Error> {
        let mut roots = Vec::new();
        if let Some(head) = self.repo.inner.head_id()? {
            push_root(&mut roots, head, Some(ObjectKind::Commit))?;
        }
        for reference in self.repo.inner.reference_names_and_ids()? {
            let expected = reference
                .name
                .starts_with(b"refs/heads/")
                .then_some(ObjectKind::Commit);
            push_root(&mut roots, reference.oid, expected)?;
        }
        Ok(roots)
    }

    fn stack(&self) -> Result<Option<Stack>, Error> {
        Ok(self.repo.inner.transport_reftable()?)
    }

    fn roots(&self) -> Result<Roots, Error> {
        let mut roots = self.refs()?;
        self.index_roots(&self.git, &mut roots)?;
        self.log_and_linked_roots(&mut roots)?;
        Ok(roots)
    }

    fn log_and_linked_roots(&self, roots: &mut Roots) -> Result<(), Error> {
        let stack = self.stack()?;
        let reftable = stack.is_some();
        if let Some(stack) = stack {
            if let Some(table) = stack.snapshot().map_err(boxed)? {
                for entry in table.logs {
                    if let Record::Log(Some(log)) = entry.record {
                        push_root(roots, Oid::from_bytes(self.hash, &log.old)?, None)?;
                        push_root(roots, Oid::from_bytes(self.hash, &log.new)?, None)?;
                    }
                }
            }
        } else {
            self.file_logs(&self.common, roots)?;
            if self.common.id()? != self.git.id()? {
                self.file_logs(&self.git, roots)?;
                self.index_roots(&self.common, roots)?;
                if let Some(head) = self
                    .repo
                    .inspection_ref(&self.common, &self.common, b"HEAD")?
                {
                    push_root(roots, head.oid(), Some(ObjectKind::Commit))?;
                }
            }
        }

        if self.common.lstat(b"worktrees")?.is_some() {
            for (name, kind) in self.common.read_dir(b"worktrees")? {
                if kind != Kind::Dir {
                    continue;
                }
                let git = self.common.sub(&join(b"worktrees", &name))?;
                if reftable {
                    return Err(Error::UnsupportedCapability(
                        "maintenance roots in linked reftable worktrees",
                    ));
                }
                if let Some(head) = self.repo.inspection_ref(&git, &self.common, b"HEAD")? {
                    push_root(roots, head.oid(), Some(ObjectKind::Commit))?;
                }
                self.index_roots(&git, roots)?;
                self.file_logs(&git, roots)?;
            }
        }
        Ok(())
    }

    fn index_roots(&self, git: &Anchor, roots: &mut Roots) -> Result<(), Error> {
        for entry in self.repo.read_index_raw_anchored(git)?.entries {
            if entry.mode != 0o160000 && !entry.intent_to_add {
                // Git can use the canonical empty tree without storing it.
                let kind = if entry.mode == 0o040000 {
                    ObjectKind::Tree
                } else {
                    ObjectKind::Blob
                };
                push_root(roots, entry.id.oid(), Some(kind))?;
            }
        }
        Ok(())
    }

    fn file_logs(&self, git: &Anchor, roots: &mut Roots) -> Result<(), Error> {
        if git.lstat(b"logs")?.is_none() {
            return Ok(());
        }
        let logs = git.sub(b"logs")?;
        let mut pending = vec![Vec::new()];
        let mut count = 0;
        while let Some(dir) = pending.pop() {
            for (name, kind) in logs.read_dir(&dir)? {
                count += 1;
                if count > MAX_OBJECTS {
                    return Err(crate::store::Error::Limit("reflog entries").into());
                }
                if name.ends_with(b".lock") {
                    continue;
                }
                let path = join(&dir, &name);
                if kind == Kind::Dir {
                    pending.push(path);
                    continue;
                }
                let bytes =
                    read_optional(&logs, &path, MAX_METADATA)?.ok_or_else(|| changed("reflog"))?;
                let width = self.hash.byte_len() * 2;
                for line in bytes
                    .strip_suffix(b"\n")
                    .unwrap_or(&bytes)
                    .split(|&b| b == b'\n')
                    .filter(|line| !line.is_empty())
                {
                    if line.get(width) != Some(&b' ') || line.get(2 * width + 1) != Some(&b' ') {
                        return Err(store_corrupt("malformed reflog record"));
                    }
                    for hex in [&line[..width], &line[width + 1..2 * width + 1]] {
                        let oid = ObjectId::from_hex(hex)?.oid();
                        push_root(roots, oid, None)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn loose(&self) -> Result<BTreeMap<Oid, Meta>, Error> {
        let mut result = BTreeMap::new();
        let width = self.hash.byte_len() * 2;
        for (prefix, kind) in self.objects.read_dir(b"")? {
            if prefix.len() != 2 || !prefix.iter().copied().all(lower_hex) {
                continue;
            }
            if kind != Kind::Dir {
                return Err(store_corrupt("non-directory loose object fanout"));
            }
            for (suffix, _) in self.objects.read_dir(&prefix)? {
                if suffix.len() != width - 2 || !suffix.iter().copied().all(lower_hex) {
                    continue;
                }
                let oid = ObjectId::from_hex(&[prefix.as_slice(), &suffix].concat())?.oid();
                if let Some(meta) = self.objects.lstat(&join(&prefix, &suffix))? {
                    result.insert(oid, meta);
                }
                if result.len() > MAX_OBJECTS {
                    return Err(crate::store::Error::Limit("loose object count").into());
                }
            }
        }
        Ok(result)
    }

    fn closure(
        &self,
        mut roots: Roots,
        shallow: &BTreeSet<Oid>,
        capture_commits: bool,
        mut known: Reachable,
    ) -> Result<Reachable, Error> {
        let mut read = ReadSession::new(&self.db);
        let mut reached = Reachable::default();
        let mut edges = roots.len();
        while let Some((oid, expected)) = roots.pop() {
            let actual = match reached.links.get(&oid) {
                Some(&(kind, _)) => kind,
                None => {
                    let (kind, mut links) = if let Some(entry) = known.links.remove(&oid) {
                        if capture_commits && let Some(commit) = known.commits.remove(&oid) {
                            reached.commits.insert(oid, commit);
                        }
                        entry
                    } else {
                        let object = read.read(oid)?;
                        let links =
                            crate::transport::object_links(self.hash, &object).map_err(boxed)?;
                        if capture_commits && object.kind == ObjectKind::Commit {
                            reached
                                .commits
                                .insert(oid, commit_graph::decode_commit(oid, &object));
                        }
                        (object.kind, links)
                    };
                    if shallow.contains(&oid) {
                        links.retain(|&(_, kind)| kind != ObjectKind::Commit);
                    }
                    edges += links.len();
                    if reached.links.len() >= MAX_OBJECTS || edges > MAX_EDGES {
                        return Err(crate::store::Error::Limit("reachable object graph").into());
                    }
                    roots.extend(links.iter().map(|&(id, kind)| (id, Some(kind))));
                    reached.links.insert(oid, (kind, links));
                    kind
                }
            };
            expect_kind(expected, actual)?;
        }
        Ok(reached)
    }
}

fn push_root(roots: &mut Roots, id: Oid, kind: Option<ObjectKind>) -> Result<(), Error> {
    if !ObjectId::from(id).is_null() {
        if roots.len() >= MAX_EDGES {
            return Err(crate::store::Error::Limit("maintenance root count").into());
        }
        roots.push((id, kind));
    } else if kind.is_some() {
        return Err(store_corrupt("null object reference"));
    }
    Ok(())
}

fn expect_kind(expected: Option<ObjectKind>, actual: ObjectKind) -> Result<(), Error> {
    if let Some(expected) = expected.filter(|&kind| kind != actual) {
        return Err(Error::UnexpectedKind {
            expected: expected.into(),
            actual: actual.into(),
        });
    }
    Ok(())
}

fn lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn loose_path(id: Oid) -> Vec<u8> {
    let spelling = ObjectId::from(id).to_string();
    let (fan, leaf) = spelling.as_bytes().split_at(2);
    join(fan, leaf)
}

fn boxed<E: std::error::Error + Send + Sync + 'static>(error: E) -> Error {
    Error::Other(Box::new(error))
}

fn changed(subject: &str) -> Error {
    std::io::Error::other(format!("{subject} changed during maintenance")).into()
}

fn check_file(anchor: &Anchor, path: &[u8], expected: Option<Meta>) -> Result<(), Error> {
    if anchor.lstat(path)? != expected {
        return Err(changed(&String::from_utf8_lossy(path)));
    }
    Ok(())
}

fn publish(
    anchor: &Anchor,
    path: &[u8],
    old: Option<&[u8]>,
    data: &[u8],
    pause: &'static str,
) -> Result<(), Error> {
    let mut lock = LockFile::acquire_at(anchor, path)?;
    if read_optional(anchor, path, MAX_METADATA)?.as_deref() != old {
        return Err(changed(&String::from_utf8_lossy(path)));
    }
    lock.write_all(data)?;
    lock.sync_content()?;
    crate::write::failpoint(pause)?;
    lock.publish_synced()
}

fn checksummed(hash: HashKind, mut body: Vec<u8>) -> Result<Vec<u8>, Error> {
    let checksum = loose::checksum(hash, body.as_slice())?;
    body.extend_from_slice(checksum.as_bytes());
    Ok(body)
}
