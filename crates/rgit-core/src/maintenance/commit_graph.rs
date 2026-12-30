mod bloom;

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::{
    commit_graph::Commit,
    oid::{ObjectKind, Oid},
};

use crate::{
    BStr, Error, ObjectId, Repository,
    fsx::Anchor,
    inspection::store_corrupt,
    log_show,
    store::{
        commit_graph::{
            CHAIN, CHAIN_DIR, GRAPH, Graph, MAX_FILE, MAX_LAYERS, decode_chain, decode_single,
            encode_chain, layer_path, parse_chain,
        },
        odb::{Object, PACK_INDEX_LIMIT, ReadSession},
        pack, read_optional,
    },
    write::{LockFile, failpoint},
};

use super::{MAX_EDGES, MAX_OBJECTS, Storage, changed, expect_kind, publish};

pub(super) type CommitCache = BTreeMap<Oid, Result<Commit, Error>>;

#[cfg(test)]
std::thread_local! {
    pub(super) static EDGE_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_EDGES) };
}

pub(super) fn edge_limit() -> usize {
    #[cfg(test)]
    return EDGE_LIMIT.get();
    #[cfg(not(test))]
    MAX_EDGES
}

/// How `commit-graph write --split` combines the new layer with the chain.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SplitStrategy {
    /// Merge the new tip into lower layers while it is large enough.
    #[default]
    Merge,
    /// Always add one new layer.
    NoMerge,
    /// Replace the chain with one layer of the reachable commits.
    Replace,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CommitGraphOptions {
    /// Include first-parent changed-path Bloom filters in newly written layers.
    pub changed_paths: bool,
    /// Write a split chain instead of a single file.
    pub split: Option<SplitStrategy>,
    /// Merge while `lower <= size_multiple * new` (default 2).
    pub size_multiple: Option<u32>,
    /// Also merge while the new tip has more than this many commits (0 is unset).
    pub max_commits: Option<usize>,
    /// Include all commits already present in the existing commit-graph.
    pub append: bool,
}

#[derive(Clone, Copy)]
enum CommitSource<'a> {
    Reachable,
    AllPacks,
    StdinPacks(&'a [Vec<u8>]),
    StdinCommits(&'a [Vec<u8>]),
}

/// What a graph write published.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CommitGraphOutcome {
    /// Commits in the written graph (all layers).
    pub commits: usize,
    /// Number of layers; zero when nothing was written.
    pub layers: usize,
    /// Whether every layer carries corrected commit dates (generation v2).
    pub generation_v2: bool,
}

impl Repository {
    pub fn write_commit_graph(&self) -> Result<(), Error> {
        write(
            &Storage::open(self)?,
            CommitCache::new(),
            &Default::default(),
        )
        .map(|_| ())
    }

    pub fn write_commit_graph_with(
        &self,
        options: &CommitGraphOptions,
    ) -> Result<CommitGraphOutcome, Error> {
        self.write_commit_graph_with_config(options, None)
    }

    pub fn write_commit_graph_with_config(
        &self,
        options: &CommitGraphOptions,
        changed_paths_version: Option<&[u8]>,
    ) -> Result<CommitGraphOutcome, Error> {
        write_with_source(
            &Storage::open(self)?,
            CommitCache::new(),
            CommitSource::Reachable,
            options,
            changed_paths_version,
        )
    }

    /// Write a commit-graph indexing commits from all local packfiles.
    pub fn write_commit_graph_all_packs(
        &self,
        options: &CommitGraphOptions,
    ) -> Result<CommitGraphOutcome, Error> {
        self.write_commit_graph_all_packs_with_config(options, None)
    }

    pub fn write_commit_graph_all_packs_with_config(
        &self,
        options: &CommitGraphOptions,
        changed_paths_version: Option<&[u8]>,
    ) -> Result<CommitGraphOutcome, Error> {
        write_with_source(
            &Storage::open(self)?,
            CommitCache::new(),
            CommitSource::AllPacks,
            options,
            changed_paths_version,
        )
    }

    /// Write a commit-graph indexing commits from the specified pack `.idx`
    /// filenames (`--stdin-packs`).
    pub fn write_commit_graph_from_packs(
        &self,
        pack_names: &[Vec<u8>],
        options: &CommitGraphOptions,
    ) -> Result<CommitGraphOutcome, Error> {
        self.write_commit_graph_from_packs_with_config(pack_names, options, None)
    }

    pub fn write_commit_graph_from_packs_with_config(
        &self,
        pack_names: &[Vec<u8>],
        options: &CommitGraphOptions,
        changed_paths_version: Option<&[u8]>,
    ) -> Result<CommitGraphOutcome, Error> {
        write_with_source(
            &Storage::open(self)?,
            CommitCache::new(),
            CommitSource::StdinPacks(pack_names),
            options,
            changed_paths_version,
        )
    }

    /// Write a commit-graph walking commits from the specified hex OIDs
    /// (`--stdin-commits`).
    pub fn write_commit_graph_from_commits(
        &self,
        commit_lines: &[Vec<u8>],
        options: &CommitGraphOptions,
    ) -> Result<CommitGraphOutcome, Error> {
        self.write_commit_graph_from_commits_with_config(commit_lines, options, None)
    }

    pub fn write_commit_graph_from_commits_with_config(
        &self,
        commit_lines: &[Vec<u8>],
        options: &CommitGraphOptions,
        changed_paths_version: Option<&[u8]>,
    ) -> Result<CommitGraphOutcome, Error> {
        write_with_source(
            &Storage::open(self)?,
            CommitCache::new(),
            CommitSource::StdinCommits(commit_lines),
            options,
            changed_paths_version,
        )
    }

    pub fn verify_commit_graph(&self) -> Result<(), Error> {
        verify(&Storage::open(self)?, false)
    }

    /// Verify only the tip layer of a split chain (and any single file).
    pub fn verify_commit_graph_shallow(&self) -> Result<(), Error> {
        verify(&Storage::open(self)?, true)
    }
}

fn generation_data(storage: &Storage<'_>) -> Result<bool, Error> {
    match storage.repo.config_value("commitGraph.generationVersion") {
        None | Some(b"2") => Ok(true),
        Some(b"1") => Ok(false),
        Some(_) => Err(Error::UnsupportedCapability(
            "commitGraph.generationVersion other than 1 or 2",
        )),
    }
}

fn bdat_version_in(raw: &[u8]) -> Option<u32> {
    if raw.get(..4) != Some(b"CGPH") {
        return None;
    }
    let chunks = usize::from(*raw.get(6)?);
    let table = raw.get(8..8 + chunks.checked_mul(12)?)?;
    for row in table.as_chunks::<12>().0 {
        if &row[..4] == b"BDAT" {
            let offset = usize::try_from(u64::from_be_bytes(row[4..12].try_into().ok()?)).ok()?;
            let head: [u8; 4] = raw.get(offset..offset + 4)?.try_into().ok()?;
            let version = u32::from_be_bytes(head);
            return matches!(version, 1 | 2).then_some(version);
        }
    }
    None
}

fn changed_paths_version(
    storage: &Storage<'_>,
    override_value: Option<&[u8]>,
    prior_version: Option<u32>,
) -> Result<u32, Error> {
    let configured =
        override_value.or_else(|| storage.repo.config_value("commitGraph.changedPathsVersion"));
    match configured {
        None | Some(b"-1") => Ok(prior_version.unwrap_or(1)),
        Some(b"1") => Ok(1),
        Some(b"2") => Ok(2),
        Some(_) => Err(Error::UnsupportedCapability(
            "commitGraph.changedPathsVersion other than -1, 1 or 2",
        )),
    }
}

/// Only needed when the GC walk could not prove that the graph fits.
pub(super) fn preflight(storage: &Storage<'_>) -> Result<CommitCache, Error> {
    if !crate::replace::for_reads(&storage.repo.inner)?.is_empty() {
        return Ok(CommitCache::new());
    }
    let commits = collect_commits(
        storage,
        CommitSource::Reachable,
        &mut CommitCache::new(),
        &Graph::default(),
    )?;
    Ok(commits
        .into_iter()
        .map(|(id, commit)| (id, Ok(commit)))
        .collect())
}

fn collect_commits(
    storage: &Storage<'_>,
    source: CommitSource<'_>,
    cached: &mut CommitCache,
    known: &Graph,
) -> Result<BTreeMap<Oid, Commit>, Error> {
    let mut read = ReadSession::new(&storage.db);
    // Commits are scattered over the pack index. Keep it resident after
    // enough lookups instead of rereading its pages for each one.
    read.long_walk = true;
    let mut pending = Vec::new();
    match source {
        CommitSource::Reachable => {
            let mut peeled = BTreeMap::new();
            let mut tip_room = edge_limit();
            for (tip, expected) in storage.refs()? {
                if let Some(&kind) = peeled.get(&tip) {
                    expect_kind(expected, kind)?;
                    continue;
                }
                let (id, object) = read.peel(tip, None)?;
                expect_kind(expected, object.kind)?;
                peeled.insert(tip, object.kind);
                if object.kind == ObjectKind::Commit {
                    if known.position(id).is_none()
                        && let std::collections::btree_map::Entry::Vacant(slot) = cached.entry(id)
                    {
                        // Bound decoded tips even before the parent walk starts.
                        let commit = decode_commit(id, &object)?;
                        tip_room = tip_room
                            .checked_sub(commit.parents.len())
                            .ok_or(crate::store::Error::Limit("commit-graph size"))?;
                        slot.insert(Ok(commit));
                    }
                    pending.push(id);
                }
            }
        }
        CommitSource::AllPacks => {
            if storage.objects.lstat(b"pack")?.is_some() {
                let pack_dir = storage.objects.sub(b"pack")?;
                let mut idx_names = Vec::new();
                for (name, _) in pack_dir.read_dir(b"")? {
                    if name.ends_with(b".idx") {
                        idx_names.push(name);
                    }
                }
                idx_names.sort();
                collect_pack_commits(
                    storage,
                    &pack_dir,
                    &idx_names,
                    &mut read,
                    known,
                    &mut pending,
                )?;
            }
        }
        CommitSource::StdinPacks(raw_names) => {
            let mut idx_names = BTreeSet::new();
            for raw in raw_names {
                let name = raw.strip_suffix(b"\r").unwrap_or(raw.as_slice());
                if name.is_empty() {
                    continue;
                }
                if !name.ends_with(b".idx")
                    || name.contains(&b'/')
                    || name.contains(&b'\\')
                    || name == b".."
                {
                    return Err(std::io::Error::other(format!(
                        "error adding pack {}",
                        BStr::new(name)
                    ))
                    .into());
                }
                idx_names.insert(name.to_vec());
            }
            if !idx_names.is_empty() {
                if storage.objects.lstat(b"pack")?.is_none() {
                    let first = idx_names.iter().next().map_or(&[][..], Vec::as_slice);
                    return Err(std::io::Error::other(format!(
                        "error adding pack {}",
                        BStr::new(first)
                    ))
                    .into());
                }
                let pack_dir = storage.objects.sub(b"pack")?;
                let ordered: Vec<Vec<u8>> = idx_names.into_iter().collect();
                collect_pack_commits(storage, &pack_dir, &ordered, &mut read, known, &mut pending)?;
            }
        }
        CommitSource::StdinCommits(lines) => {
            let width = storage.hash.byte_len() * 2;
            let mut seen = BTreeSet::new();
            for raw in lines {
                let line = raw.strip_suffix(b"\r").unwrap_or(raw.as_slice());
                if line.is_empty() {
                    continue;
                }
                if line.len() != width || !line.iter().all(u8::is_ascii_hexdigit) {
                    return Err(std::io::Error::other(format!(
                        "unexpected non-hex object ID: {}",
                        BStr::new(line)
                    ))
                    .into());
                }
                let oid = ObjectId::from_hex(&line.to_ascii_lowercase())?.oid();
                if !seen.insert(oid) {
                    continue;
                }
                // Check header first so non-commit blobs/trees are ignored
                // without inflating their bodies, while missing objects fail.
                let (kind, _) = read.read_header(oid)?;
                match kind {
                    ObjectKind::Commit => pending.push(oid),
                    ObjectKind::Tag => {
                        let (peeled_id, object) = read.peel(oid, None)?;
                        if object.kind == ObjectKind::Commit {
                            if known.position(peeled_id).is_none() {
                                cached
                                    .entry(peeled_id)
                                    .or_insert_with(|| decode_commit(peeled_id, &object));
                            }
                            pending.push(peeled_id);
                        }
                    }
                    ObjectKind::Tree | ObjectKind::Blob => {}
                }
            }
        }
    }
    let mut commits = BTreeMap::new();
    let mut edges = pending.len();
    while let Some(id) = pending.pop() {
        if commits.contains_key(&id) {
            continue;
        }
        let commit = match (cached.remove(&id), known.position(id)) {
            (Some(commit), _) => commit?,
            (None, Some(row)) => known.commits[row].clone(),
            (None, None) => read_commit(&mut read, id)?,
        };
        edges += commit.parents.len();
        if commits.len() >= MAX_OBJECTS || edges > edge_limit() {
            return Err(crate::store::Error::Limit("commit-graph size").into());
        }
        pending.extend(commit.parents.iter().copied());
        commits.insert(id, commit);
    }
    Ok(commits)
}

fn collect_pack_commits(
    storage: &Storage<'_>,
    pack_dir: &Anchor,
    idx_names: &[Vec<u8>],
    read: &mut ReadSession<&crate::store::odb::ObjectDatabase>,
    known: &Graph,
    pending: &mut Vec<Oid>,
) -> Result<(), Error> {
    let mut seen = BTreeSet::new();
    for name in idx_names {
        let pack_file = [&name[..name.len() - 4], b".pack".as_slice()].concat();
        let Some(index_bytes) = pack::read_index(pack_dir, name, storage.hash, PACK_INDEX_LIMIT)?
        else {
            return Err(
                std::io::Error::other(format!("error adding pack {}", BStr::new(name))).into(),
            );
        };
        if pack_dir.lstat(&pack_file)?.is_none() {
            return Err(
                std::io::Error::other(format!("error adding pack {}", BStr::new(name))).into(),
            );
        }
        for oid in pack::transfer::index_ids(storage.hash, index_bytes)? {
            if !seen.insert(oid) {
                continue;
            }
            if known.position(oid).is_some() {
                pending.push(oid);
                continue;
            }
            let (kind, _) = read.read_header(oid)?;
            if kind == ObjectKind::Commit {
                pending.push(oid);
            }
        }
    }
    Ok(())
}

pub(super) fn write(
    storage: &Storage<'_>,
    cached: CommitCache,
    options: &CommitGraphOptions,
) -> Result<CommitGraphOutcome, Error> {
    write_with_source(storage, cached, CommitSource::Reachable, options, None)
}

fn write_with_source(
    storage: &Storage<'_>,
    mut cached: CommitCache,
    source: CommitSource<'_>,
    options: &CommitGraphOptions,
    changed_paths_override: Option<&[u8]>,
) -> Result<CommitGraphOutcome, Error> {
    // A graph names trees by ID and never rewrites packs. Promised trees
    // and blobs need not be present to collect commit edges.
    storage.pack_policy(true)?;
    if !storage.graph_policy()?.is_empty()
        || !crate::replace::for_reads(&storage.repo.inner)?.is_empty()
    {
        return Ok(CommitGraphOutcome::default());
    }
    let v2 = generation_data(storage)?;
    let single = read_optional(&storage.objects, GRAPH, MAX_FILE)?;
    let chain = read_optional(&storage.objects, CHAIN, 128 * MAX_LAYERS)?;
    let chain_ids: Result<Vec<Oid>, Error> = chain
        .as_deref()
        .map_or(Ok(Vec::new()), |raw| parse_chain(storage.hash, raw))
        .map_err(Error::from);
    let Some(strategy) = options.split else {
        let mut known = Graph::default();
        let prior = if let Some(raw) = single.as_deref() {
            known.append_checked(storage.hash, raw, None)?
        } else if options.append && chain.is_some() {
            known = decode_chain(
                &storage.objects,
                storage.hash,
                chain_ids
                    .as_ref()
                    .map_err(|_| store_corrupt("commit-graph chain"))?,
            )?;
            None
        } else {
            None
        };
        let mut commits = collect_commits(storage, source, &mut cached, &known)?;
        if options.append {
            for commit in &known.commits {
                commits.entry(commit.id).or_insert_with(|| commit.clone());
            }
            if commits.len() > MAX_OBJECTS {
                return Err(crate::store::Error::Limit("commit-graph size").into());
            }
        }
        if commits.is_empty() {
            return Ok(CommitGraphOutcome::default());
        }
        let commits = commits.into_values().collect::<Vec<_>>();
        let base = Graph::default();
        let filters = if options.changed_paths {
            let prior_ver = prior.and_then(|(_, data)| {
                let head: [u8; 4] = data.get(0..4)?.try_into().ok()?;
                let v = u32::from_be_bytes(head);
                matches!(v, 1 | 2).then_some(v)
            });
            let bloom_version = changed_paths_version(storage, changed_paths_override, prior_ver)?;
            Some(bloom::build(
                storage.repo,
                &base,
                &commits,
                prior.map(|(index, data)| (&known, index, data)),
                bloom_version,
            )?)
        } else {
            None
        };
        let bytes = base.encode_layer(storage.hash, &commits, v2, filters.as_ref())?;
        storage.objects.mkdir(b"info")?;
        storage
            .objects
            .sync_component(crate::fsx::FsyncComponent::CommitGraph)?;
        publish(
            &storage.objects,
            GRAPH,
            single.as_deref(),
            &bytes,
            "maintenance.graph-before-publish",
        )?;
        if let Some(raw) = &chain {
            // Readers prefer the single file, so the chain is now unused.
            failpoint("maintenance.graph-before-expire")?;
            let lock = LockFile::acquire_at(
                &storage.objects,
                CHAIN,
                crate::fsx::FsyncComponent::CommitGraph,
            )?;
            if read_optional(&storage.objects, CHAIN, 128 * MAX_LAYERS)?.as_ref() == Some(raw) {
                lock.confirm_ownership()?;
                storage.objects.unlink(CHAIN)?;
                let dir = storage.objects.sub(CHAIN_DIR)?;
                dir.sync_component(crate::fsx::FsyncComponent::CommitGraph)?;
                if let Ok(ids) = chain_ids {
                    expire_layers(&storage.objects, &ids, &[])?;
                }
            }
        }
        return Ok(CommitGraphOutcome {
            commits: commits.len(),
            layers: 1,
            generation_v2: v2,
        });
    };

    // The existing graph a reader sees: a single file becomes the base layer.
    let mut base = Graph::default();
    let mut converted = None;
    let mut old_ids = Vec::new();
    let mut append_base = None;
    if strategy != SplitStrategy::Replace {
        if let Some(raw) = &single {
            base = decode_single(storage.hash, raw)?;
            converted = Some(raw.clone());
        } else if chain.is_some() {
            old_ids = chain_ids?;
            base = decode_chain(&storage.objects, storage.hash, &old_ids)?;
        }
    } else {
        if chain.is_some() {
            if options.append && single.is_none() {
                old_ids = chain_ids?;
            } else {
                old_ids = chain_ids.unwrap_or_default();
            }
        }
        if options.append {
            if let Some(raw) = &single {
                append_base = Some(decode_single(storage.hash, raw)?);
            } else if !old_ids.is_empty() {
                append_base = Some(decode_chain(&storage.objects, storage.hash, &old_ids)?);
            }
        }
    }
    let mut all = collect_commits(
        storage,
        source,
        &mut cached,
        append_base.as_ref().unwrap_or(&base),
    )?;
    if let Some(existing) = &append_base {
        for commit in &existing.commits {
            all.entry(commit.id).or_insert_with(|| commit.clone());
        }
        if all.len() > MAX_OBJECTS {
            return Err(crate::store::Error::Limit("commit-graph size").into());
        }
    }
    let mut tip: BTreeMap<Oid, Commit> = all
        .into_iter()
        .filter(|(id, _)| base.position(*id).is_none())
        .collect();
    let mut keep = base.layers.len();
    if strategy == SplitStrategy::Merge {
        let multiple = u64::from(options.size_multiple.unwrap_or(2).max(1));
        while keep > 0 {
            let below = base.layers[keep - 1].ids.len() as u64;
            let new = tip.len() as u64;
            if below <= new * multiple
                || options
                    .max_commits
                    .is_some_and(|max| max > 0 && tip.len() > max)
            {
                for commit in base.layer_commits(keep - 1) {
                    tip.insert(commit.id, commit.clone());
                }
                keep -= 1;
            } else {
                break;
            }
        }
    }
    if tip.is_empty() && converted.is_none() && single.is_none() {
        let commits = base.len();
        return Ok(CommitGraphOutcome {
            commits,
            layers: base.layers.len(),
            generation_v2: base.uses_v2(),
        });
    }
    base.truncate(keep);
    let mut layers: Vec<(Oid, Option<Vec<u8>>)> = Vec::new();
    if let Some(raw) = &converted
        && keep == 1
    {
        layers.push((base.layers[0].checksum, Some(raw.clone())));
    } else {
        layers.extend(base.layers.iter().map(|layer| (layer.checksum, None)));
    }
    let mut outcome_v2 = base.uses_v2() || base.layers.is_empty();
    let mut total = base.len();
    if !tip.is_empty() {
        let commits = tip.into_values().collect::<Vec<_>>();
        // A layer above a v1-only base would not make v2 usable.
        let layer_v2 = v2 && base.layers.iter().all(|layer| layer.generation_data);
        let filters = if options.changed_paths {
            let prior_ver = if strategy != SplitStrategy::Replace {
                if let Some(raw) = &converted {
                    bdat_version_in(raw)
                } else {
                    old_ids.iter().rev().find_map(|&id| {
                        read_optional(&storage.objects, &layer_path(id), MAX_FILE)
                            .ok()
                            .flatten()
                            .and_then(|raw| bdat_version_in(&raw))
                    })
                }
            } else {
                None
            };
            let bloom_version = changed_paths_version(storage, changed_paths_override, prior_ver)?;
            Some(bloom::build(
                storage.repo,
                &base,
                &commits,
                None,
                bloom_version,
            )?)
        } else {
            None
        };
        let bytes = base.encode_layer(storage.hash, &commits, layer_v2, filters.as_ref())?;
        let id = Oid::from_bytes(
            storage.hash,
            &bytes[bytes.len() - storage.hash.byte_len()..],
        )?;
        outcome_v2 &= layer_v2;
        total += commits.len();
        layers.push((id, Some(bytes)));
    }
    if layers.is_empty() {
        return Ok(CommitGraphOutcome::default());
    }
    if layers.len() > MAX_LAYERS {
        return Err(crate::store::Error::Limit("commit-graph layers").into());
    }

    // Objects before names: every layer file is durable before the chain.
    storage.objects.mkdir(b"info")?;
    storage
        .objects
        .sync_component(crate::fsx::FsyncComponent::CommitGraph)?;
    let info = storage.objects.sub(b"info")?;
    if info.mkdir(b"commit-graphs")? {
        info.sync_component(crate::fsx::FsyncComponent::CommitGraph)?;
    }
    for (id, bytes) in &layers {
        let Some(bytes) = bytes else {
            continue;
        };
        let path = layer_path(*id);
        if read_optional(&storage.objects, &path, MAX_FILE)?.as_deref() == Some(bytes.as_slice()) {
            continue;
        }
        let mut lock = LockFile::acquire_at(
            &storage.objects,
            &path,
            crate::fsx::FsyncComponent::CommitGraph,
        )?;
        lock.write_all(bytes)?;
        lock.sync_content()?;
        lock.publish_replacing_readonly()?;
    }
    failpoint("maintenance.graph-before-chain")?;
    let ids: Vec<Oid> = layers.iter().map(|(id, _)| *id).collect();
    let listing = encode_chain(&ids);
    publish(
        &storage.objects,
        CHAIN,
        chain.as_deref(),
        &listing,
        "maintenance.graph-before-publish",
    )?;
    failpoint("maintenance.graph-before-expire")?;
    // Hold the chain lock so no writer can name an expiring layer.
    let guard = LockFile::acquire_at(
        &storage.objects,
        CHAIN,
        crate::fsx::FsyncComponent::CommitGraph,
    )?;
    if read_optional(&storage.objects, CHAIN, 128 * MAX_LAYERS)?.as_deref()
        != Some(listing.as_slice())
    {
        return Err(changed("commit-graph chain"));
    }
    // Readers prefer a single file, so remove the one this chain supersedes.
    if let Some(raw) = &single {
        let lock = LockFile::acquire_at(
            &storage.objects,
            GRAPH,
            crate::fsx::FsyncComponent::CommitGraph,
        )?;
        if read_optional(&storage.objects, GRAPH, MAX_FILE)?.as_ref() == Some(raw) {
            lock.confirm_ownership()?;
            storage.objects.unlink(GRAPH)?;
            info.sync_component(crate::fsx::FsyncComponent::CommitGraph)?;
        }
    }
    expire_layers(&storage.objects, &old_ids, &ids)?;
    guard.confirm_ownership()?;
    Ok(CommitGraphOutcome {
        commits: total,
        layers: ids.len(),
        generation_v2: outcome_v2,
    })
}

/// Remove layer files listed by a superseded chain and not named by `keep`.
fn expire_layers(objects: &Anchor, old: &[Oid], keep: &[Oid]) -> Result<(), Error> {
    let mut removed = false;
    for id in old.iter().filter(|id| !keep.contains(id)) {
        let path = layer_path(*id);
        if objects.lstat(&path)?.is_none() {
            continue;
        }
        let lock = LockFile::acquire_at(objects, &path, crate::fsx::FsyncComponent::CommitGraph)?;
        lock.confirm_ownership()?;
        objects.unlink(&path)?;
        removed = true;
    }
    if removed {
        objects
            .sub(CHAIN_DIR)?
            .sync_component(crate::fsx::FsyncComponent::CommitGraph)?;
    }
    Ok(())
}

pub(super) fn verify(storage: &Storage<'_>, shallow: bool) -> Result<(), Error> {
    if !storage.graph_policy()?.is_empty() {
        return Ok(());
    }
    let mut graphs = Vec::new();
    if let Some(raw) = read_optional(&storage.objects, GRAPH, MAX_FILE)? {
        graphs.push((decode_single(storage.hash, &raw)?, 0));
    }
    if let Some(raw) = read_optional(&storage.objects, CHAIN, 128 * MAX_LAYERS)? {
        let ids = parse_chain(storage.hash, &raw)?;
        let graph = decode_chain(&storage.objects, storage.hash, &ids)?;
        let from = if shallow {
            graph.layers.last().map_or(0, |layer| layer.start)
        } else {
            0
        };
        graphs.push((graph, from));
    }
    let mut read = ReadSession::new(&storage.db);
    read.long_walk = true;
    for (graph, from) in graphs {
        for commit in &graph.commits[from..] {
            if read_commit(&mut read, commit.id)? != *commit {
                return Err(store_corrupt("commit-graph disagrees with commit object"));
            }
        }
    }
    Ok(())
}

pub(super) fn needs_update(storage: &Storage<'_>, threshold: usize) -> Result<bool, Error> {
    if !storage.graph_policy()?.is_empty() {
        return Ok(false);
    }
    let graph = crate::store::commit_graph::load(&storage.objects, storage.hash)?;
    let known: BTreeSet<_> = graph
        .iter()
        .flat_map(|(graph, _)| graph.commits.iter().map(|row| row.id))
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
    let mut visited = BTreeSet::new();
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
