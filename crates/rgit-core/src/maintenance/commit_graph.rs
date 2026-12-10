use std::collections::BTreeMap;

use rgit_kernel::{
    commit_graph::{self, Commit},
    oid::{ObjectKind, Oid},
};

use crate::{
    Error, Repository,
    inspection::store_corrupt,
    log_show,
    store::{
        loose,
        odb::{Object, ReadSession},
        read_optional,
    },
};

use super::{MAX_EDGES, MAX_METADATA, MAX_OBJECTS, Storage, checksummed, expect_kind, publish};

const PATH: &[u8] = b"info/commit-graph";
const SPLIT: &[u8] = b"info/commit-graphs/commit-graph-chain";

pub(super) type CommitCache = BTreeMap<Oid, Result<Commit, Error>>;

impl Repository {
    pub fn write_commit_graph(&self) -> Result<(), Error> {
        write(&Storage::open(self)?, CommitCache::new())
    }

    pub fn verify_commit_graph(&self) -> Result<(), Error> {
        verify(&Storage::open(self)?)
    }
}

pub(super) fn write(storage: &Storage<'_>, mut cached: CommitCache) -> Result<(), Error> {
    storage.mutation_policy()?;
    if !storage.graph_policy()?.is_empty()
        || !crate::replace::for_reads(&storage.repo.inner)?.is_empty()
    {
        return Ok(());
    }
    check_split(storage)?;
    let previous = read_optional(&storage.objects, PATH, MAX_METADATA)?;

    let mut read = ReadSession::new(&storage.db);
    let mut pending = Vec::new();
    for (id, expected) in storage.refs()? {
        let (id, object) = read.peel(id, None)?;
        expect_kind(expected, object.kind)?;
        if object.kind == ObjectKind::Commit {
            pending.push(id);
        }
    }
    let mut commits = BTreeMap::new();
    let mut edges = pending.len();
    while let Some(id) = pending.pop() {
        if commits.contains_key(&id) {
            continue;
        }
        let commit = match cached.remove(&id) {
            Some(commit) => commit?,
            None => read_commit(&mut read, id)?,
        };
        edges += commit.parents.len();
        if commits.len() >= MAX_OBJECTS || edges > MAX_EDGES {
            return Err(crate::store::Error::Limit("commit-graph size").into());
        }
        pending.extend(commit.parents.iter().copied());
        commits.insert(id, commit);
    }
    if commits.is_empty() {
        return Ok(());
    }
    let commits = commits.into_values().collect::<Vec<_>>();
    let bytes = checksummed(storage.hash, commit_graph::encode(storage.hash, &commits)?)?;
    if bytes.len() > MAX_METADATA {
        return Err(crate::store::Error::Limit("commit-graph size").into());
    }
    storage.objects.mkdir(b"info")?;
    storage.objects.sync()?;
    publish(
        &storage.objects,
        PATH,
        previous.as_deref(),
        &bytes,
        "maintenance.graph-before-publish",
    )
}

pub(super) fn verify(storage: &Storage<'_>) -> Result<(), Error> {
    if !storage.graph_policy()?.is_empty() {
        return Ok(());
    }
    check_split(storage)?;
    let Some(graph) = read_graph(storage)? else {
        return Ok(());
    };
    let mut read = ReadSession::new(&storage.db);
    for commit in graph.commits {
        if read_commit(&mut read, commit.id)? != commit {
            return Err(store_corrupt("commit-graph disagrees with commit object"));
        }
    }
    Ok(())
}

fn read_graph(storage: &Storage<'_>) -> Result<Option<commit_graph::Graph>, Error> {
    let Some(raw) = read_optional(&storage.objects, PATH, MAX_METADATA)? else {
        return Ok(None);
    };
    let width = storage.hash.byte_len();
    let end = raw
        .len()
        .checked_sub(width)
        .ok_or_else(|| store_corrupt("truncated commit-graph"))?;
    if loose::checksum(storage.hash, &raw[..end])?.as_bytes() != &raw[end..] {
        return Err(crate::store::Error::Checksum("commit-graph").into());
    }
    Ok(Some(commit_graph::decode(storage.hash, &raw[..end])?))
}

pub(super) fn needs_update(storage: &Storage<'_>, threshold: usize) -> Result<bool, Error> {
    if !storage.graph_policy()?.is_empty() {
        return Ok(false);
    }
    check_split(storage)?;
    let graph = read_graph(storage)?;
    let known: std::collections::BTreeSet<_> = graph
        .into_iter()
        .flat_map(|graph| graph.commits)
        .map(|row| row.id)
        .collect();
    let mut pending = Vec::new();
    let mut read = ReadSession::new(&storage.db);
    for (id, expected) in storage.refs()? {
        let (id, object) = read.peel(id, None)?;
        expect_kind(expected, object.kind)?;
        if object.kind == ObjectKind::Commit {
            pending.push(id);
        }
    }
    let mut visited = std::collections::BTreeSet::new();
    let mut edges = pending.len();
    while let Some(id) = pending.pop() {
        if known.contains(&id) || !visited.insert(id) {
            continue;
        }
        if visited.len() >= threshold {
            return Ok(true);
        }
        let commit = read_commit(&mut read, id)?;
        edges += commit.parents.len();
        if visited.len() >= MAX_OBJECTS || edges > MAX_EDGES {
            return Err(crate::store::Error::Limit("commit-graph size").into());
        }
        pending.extend(commit.parents);
    }
    Ok(false)
}

pub(super) fn check_split(storage: &Storage<'_>) -> Result<(), Error> {
    if storage.objects.lstat(SPLIT)?.is_some() {
        return Err(Error::UnsupportedCapability("split commit-graph chain"));
    }
    Ok(())
}

fn read_commit(
    read: &mut ReadSession<&crate::store::odb::ObjectDatabase>,
    id: Oid,
) -> Result<Commit, Error> {
    decode_commit(id, &read.read(id)?)
}

pub(super) fn decode_commit(id: Oid, object: &Object) -> Result<Commit, Error> {
    expect_kind(Some(ObjectKind::Commit), object.kind)?;
    let commit = log_show::Commit::parse(&object.data, id.kind())?;
    let time = u64::try_from(commit.committer.seconds)
        .map_err(|_| Error::UnsupportedCapability("negative commit-graph timestamp"))?;
    Ok(Commit {
        id,
        tree: commit.tree.oid(),
        parents: commit
            .parents
            .into_iter()
            .map(crate::ObjectId::oid)
            .collect(),
        time,
    })
}
