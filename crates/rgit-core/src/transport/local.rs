use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    transport::{Refusal, scheme},
};

use crate::{
    ObjectId, Repository,
    store::{self, odb::ReadSession},
};

use super::{
    Cancellation, Error, Options, RemoteRef, RemoteRefs, check_configuration,
    client::Connection,
    promisor::Filter,
    quarantine::{check_store, links},
    shallow::{self, Boundaries, Depth},
    wire,
};

pub(super) enum Peer<'a> {
    Network(
        Box<Connection<'a>>,
        wire::PromisorPolicy,
        Option<wire::Protocol>,
    ),
    Local(Box<Repository>, &'a Cancellation),
    Bundle(File, Box<crate::bundle::BundleHeader>, &'a Cancellation),
}

pub(super) struct FetchRequest<'a> {
    pub hash: HashKind,
    pub named: &'a [&'a RemoteRef],
    pub wants: &'a BTreeSet<Oid>,
    pub previous: &'a Boundaries,
    pub depth: Depth<'a>,
    pub filter: Option<&'a Filter>,
    pub haves: &'a BTreeSet<Oid>,
}

pub(super) struct FetchedPack {
    pub(super) boundaries: Boundaries,
    pub(super) index: Option<Vec<u8>>,
    /// A server that signalled ready may have seen only a subset of the
    /// planned offers. Only that subset can be used for connectivity.
    pub(super) negotiated: Option<BTreeSet<Oid>>,
}

impl<'a> Peer<'a> {
    pub(super) fn open(
        url: &[u8],
        executable: Option<Vec<u8>>,
        options: &'a Options,
        source: Option<&Repository>,
    ) -> Result<Self, Error> {
        Self::open_with_congestion(url, executable, options, source, None)
    }

    pub(super) fn open_with_congestion(
        url: &[u8],
        executable: Option<Vec<u8>>,
        options: &'a Options,
        source: Option<&Repository>,
        congestion_override: Option<&super::HttpCongestionControl>,
    ) -> Result<Self, Error> {
        options.cancellation.check()?;
        let Some(path) = path(url)? else {
            return Ok(Self::Network(
                Box::new(Connection::new_with_congestion(
                    url,
                    executable,
                    options,
                    source,
                    congestion_override,
                )?),
                wire::PromisorPolicy::load(source, options)?,
                None,
            ));
        };
        if options.http_credential.is_some() || options.ssh_credential.is_some() {
            return Err(Error::Protocol(
                "network credentials supplied for a local repository",
            ));
        }
        let path = options
            .directory
            .as_deref()
            .map_or(path.clone(), |base| base.join(&path));
        // A plain file can be a bundle. Keep the header and pack on the
        // same open handle, even if the pathname is replaced during fetch.
        if !url.starts_with(b"file:")
            && let (Some(parent), Some(leaf)) = (path.parent(), path.file_name())
        {
            use crate::fsx::{Anchor, Kind, Root};
            let dir = Anchor::open(&std::path::absolute(parent)?, Root::Worktree)?;
            let leaf = leaf.as_encoded_bytes();
            if dir
                .lstat(leaf)?
                .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }))
            {
                let (mut file, _) = dir.open_read(leaf)?;
                let header = crate::bundle::BundleHeader::read(&mut file)?;
                if header.heads.len() > wire::MAX_REFS || header.filter.is_some() {
                    return Err(Error::Protocol("unsupported filtered or oversized bundle"));
                }
                return Ok(Self::Bundle(file, Box::new(header), &options.cancellation));
            }
        }
        let repo = Repository {
            inner: store::Repository::open_transport(&path)?,
        };
        check_configuration(&repo, false)?;
        check_store(&repo)?;
        Ok(Self::Local(Box::new(repo), &options.cancellation))
    }

    pub(super) fn cancel(&self) -> &'a Cancellation {
        match self {
            Self::Network(connection, ..) => connection.cancel(),
            Self::Local(_, cancel) | Self::Bundle(_, _, cancel) => cancel,
        }
    }

    pub(super) fn list(&mut self) -> Result<RemoteRefs, Error> {
        let refs = self.list_for_fetch(false)?;
        self.close()?;
        Ok(refs)
    }

    /// End an idle session and require a successful exit status. Call this
    /// before a local write that no later fetch from this peer precedes.
    pub(super) fn close(&mut self) -> Result<(), Error> {
        match self {
            Self::Network(connection, ..) => connection.close(),
            Self::Local(..) | Self::Bundle(..) => Ok(()),
        }
    }

    pub(super) fn list_for_fetch(&mut self, filter: bool) -> Result<RemoteRefs, Error> {
        let result = match self {
            Self::Network(connection, policy, discovery) => {
                wire::ls_refs(connection, filter, policy).map(|(refs, protocol)| {
                    *discovery = Some(protocol);
                    refs
                })
            }
            Self::Local(repo, cancel) => list(repo, cancel),
            Self::Bundle(_, header, _) => {
                if filter {
                    return Err(Error::FilterUnsupported);
                }
                Ok(RemoteRefs {
                    object_format: header.heads[0].id.kind(),
                    refs: header
                        .heads
                        .iter()
                        .rev()
                        .map(|r| RemoteRef {
                            name: r.name.clone(),
                            id: Some(r.id),
                            peeled: None,
                            symref_target: None,
                        })
                        .collect(),
                })
            }
        };
        self.cancel().finish(result)
    }

    pub(super) fn legacy(&self) -> bool {
        matches!(self, Self::Network(_, _, Some(wire::Protocol::Legacy)))
    }

    pub(super) fn bundle_uris(&mut self) -> Result<Vec<Vec<u8>>, Error> {
        match self {
            Self::Network(connection, policy, _) => wire::bundle_uris(connection, policy),
            Self::Local(repo, _) => Ok(super::bundle_uri::advertised(repo)?.unwrap_or_default()),
            Self::Bundle(..) => Ok(Vec::new()),
        }
    }

    /// Validate a local sparse expression even when no objects are wanted.
    pub(super) fn validate_filter(&self, filter: &Filter) -> Result<(), Error> {
        if let Self::Local(repo, cancel) = self {
            cancel.check()?;
            if let Some(rules) = filter.sparse_rules(repo)? {
                rules
                    .matcher()
                    .map_err(|error| Error::InvalidSparseFilter(Box::new(error)))?;
            }
        }
        Ok(())
    }

    /// A v2 server receives client cuts as shallow lines, not as wants.
    /// A complete local source can also fill disconnected cuts it actually
    /// holds. Never start below a shallow source's own advertised history.
    pub(super) fn unshallow_wants(
        &self,
        wants: &mut BTreeSet<Oid>,
        previous: &Boundaries,
    ) -> Result<(), Error> {
        if let Self::Local(source, cancel) = self
            && !source.is_shallow()?
        {
            let mut reader = ReadSession::new(source.inner.local_object_database()?);
            for &id in previous {
                cancel.check()?;
                if reader.contains_local(id)? {
                    wants.insert(id);
                }
            }
        }
        Ok(())
    }

    pub(super) fn complete_pack(&self) -> Result<Option<(File, Vec<u8>)>, Error> {
        let Self::Local(repo, cancel) = self else {
            return Ok(None);
        };
        cancel.check()?;
        if super::promisor::configured(&repo.inner)
            || !shallow::read(repo, repo.inner.shared())?.is_empty()
        {
            return Ok(None);
        }
        Ok(repo
            .inner
            .local_object_database()?
            .single_pack(wire::MAX_STREAM_PACK)?)
    }

    pub(super) fn fetch(
        &mut self,
        plan: &FetchRequest<'_>,
        tags: &[&RemoteRef],
        out: &mut (impl Write + ?Sized),
    ) -> Result<FetchedPack, Error> {
        match self {
            Self::Network(connection, policy, discovery) => {
                wire::fetch(connection, policy, *discovery, plan, !tags.is_empty(), out)
            }
            Self::Bundle(file, _, cancel) => {
                cancel.check()?;
                let size = std::io::copy(&mut file.take(wire::MAX_STREAM_PACK + 1), out)?;
                if size > wire::MAX_STREAM_PACK {
                    return Err(Error::Protocol("bundle exceeds pack limit"));
                }
                Ok(FetchedPack {
                    boundaries: Boundaries::new(),
                    negotiated: None,
                    index: None,
                })
            }
            Self::Local(repo, cancel) => {
                if repo.object_hash() != plan.hash {
                    return Err(Error::Protocol(
                        "remote object format differs from local repository",
                    ));
                }
                let boundaries =
                    select_boundaries(repo, plan.wants, plan.previous, plan.depth, cancel)?;
                // Only trust receiver haves when the shallow boundary set is
                // unchanged. Deepening, unshallowing, or introducing new cuts
                // invalidates the assumption that the receiver holds everything
                // behind its offered haves.
                let empty_haves = BTreeSet::new();
                let effective_haves = if *plan.previous == boundaries {
                    plan.haves
                } else {
                    &empty_haves
                };
                if !super::promisor::configured(&repo.inner) {
                    let selected = if let Some(filter) = plan.filter {
                        Some(SelectedPack::select_filtered(
                            repo,
                            plan.wants,
                            effective_haves,
                            &boundaries,
                            tags,
                            filter,
                            true,
                            cancel,
                        )?)
                    } else {
                        SelectedPack::select(
                            repo,
                            plan.wants,
                            effective_haves,
                            &boundaries,
                            tags,
                            true,
                            cancel,
                        )?
                    };
                    if let Some(selected) = selected {
                        let (hash, entries) = selected.stage_local_fetch(out, cancel)?;
                        let index =
                            store::pack::transfer::encode_index_from_sorted(hash, &entries, None)?;
                        return Ok(FetchedPack {
                            boundaries,
                            negotiated: None,
                            index: Some(index),
                        });
                    }
                }
                let (pack, hash, entries) = super::push::build_pack(
                    repo,
                    plan.wants.iter().copied(),
                    &boundaries,
                    tags,
                    super::push::PackSelection {
                        bitmap: plan.previous.is_empty(),
                        ofs_delta: true,
                        filter: plan.filter,
                        haves: effective_haves,
                        promisor_options: None,
                    },
                    cancel,
                )?;
                let index = store::pack::transfer::encode_index(hash, &entries)?;
                out.write_all(&pack)?;
                Ok(FetchedPack {
                    boundaries,
                    negotiated: None,
                    index: Some(index),
                })
            }
        }
    }
}

/// A closed selection gives the count before writing the header. Keep
/// object IDs and offsets in memory, and stream records directly to the
/// quarantine file or upload response. Filtered and incremental walks
/// without bitmap coverage still use the bounded negotiating encoder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EncodeMode {
    Outgoing,
    StagePush,
}

pub(super) struct SelectedPack {
    objects: crate::fsx::Anchor,
    reader: ReadSession<store::odb::ObjectDatabase>,
    ids: Vec<Oid>,
    blobs: HashSet<ObjectId>,
    prefetched: std::collections::HashMap<ObjectId, store::odb::Object>,
    hash: HashKind,
    ofs_delta: bool,
    no_deltas: bool,
}

impl SelectedPack {
    pub(super) fn select(
        repo: &Repository,
        wants: &BTreeSet<Oid>,
        known: &BTreeSet<Oid>,
        boundaries: &Boundaries,
        tags: &[&RemoteRef],
        ofs_delta: bool,
        cancel: &Cancellation,
    ) -> Result<Option<Self>, Error> {
        Self::select_with_have_boundaries(
            repo, wants, known, boundaries, boundaries, tags, ofs_delta, cancel,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn select_with_have_boundaries(
        repo: &Repository,
        wants: &BTreeSet<Oid>,
        known: &BTreeSet<Oid>,
        boundaries: &Boundaries,
        have_boundaries: &Boundaries,
        tags: &[&RemoteRef],
        ofs_delta: bool,
        cancel: &Cancellation,
    ) -> Result<Option<Self>, Error> {
        let hash = repo.object_hash();
        let db = repo.inner.local_object_database()?;
        let use_bitmaps = boundaries.is_empty()
            && have_boundaries.is_empty()
            && repo.config_bool("pack.usebitmaps")? != Some(false);
        let bitmap = if use_bitmaps && tags.is_empty() {
            store::bitmap::objects(
                &repo.inner.shared().sub(b"objects")?,
                &db,
                hash,
                &wants.iter().copied().collect::<Vec<_>>(),
                &known.iter().copied().collect::<Vec<_>>(),
                store::bitmap::Query::Transfer,
            )?
        } else if use_bitmaps
            && !tags.is_empty()
            && !known.is_empty()
            && store::bitmap::BitmapFiles::open(&repo.inner.shared().sub(b"objects")?)?.is_some()
        {
            // With both haves, annotated tags, and an active bitmap, defer to
            // the caller's tag-aware walk so it validates and uses the bitmap.
            return Ok(None);
        } else {
            None
        };
        let mut reader = ReadSession::new(db);
        let mut ids = Vec::new();
        let mut blobs = HashSet::new();
        if let Some(rows) = bitmap {
            ids.extend(rows.into_iter().map(|(_, id)| id));
            ids.sort_unstable();
            ids.dedup();
        } else {
            let excluded = super::push::have_closure_for_wants(
                &mut reader,
                hash,
                wants,
                known,
                have_boundaries,
                cancel,
            )?;
            let mut annotated = BTreeMap::<_, Vec<_>>::new();
            for tag in tags {
                if let (Some(id), Some(target)) = (tag.id, tag.peeled) {
                    annotated.entry(target.oid()).or_default().push(id.oid());
                }
            }
            let mut todo = Vec::new();
            let mut seen = HashSet::new();
            let mut schedule = |id: Oid, kind, todo: &mut Vec<_>| -> Result<(), Error> {
                if !excluded.contains(&id) && seen.insert(ObjectId::from(id)) {
                    if seen.len() > store::pack::MAX_PACK_OBJECTS {
                        return Err(Error::Protocol("transfer pack exceeds object count limit"));
                    }
                    todo.push((id, kind));
                }
                Ok(())
            };
            for &id in wants {
                schedule(id, None, &mut todo)?;
            }
            let mut visited = 0;
            let mut remaining = store::pack::MAX_INFLATED_STREAM_PACK;
            while let Some((id, kind)) = todo.pop() {
                cancel.check()?;
                visited += 1;
                if visited == 4096 && known.is_empty() {
                    reader.prepare_bulk_transfer()?;
                }
                if let Some(tags) = annotated.remove(&id) {
                    for tag in tags {
                        schedule(tag, None, &mut todo)?;
                    }
                }
                // Blobs have no outgoing edges. Verify the type hint when
                // encoding so a malformed tree cannot truncate the walk.
                if kind == Some(ObjectKind::Blob) {
                    blobs.insert(id.into());
                    continue;
                }
                let object = reader.read(id)?;
                remaining = remaining
                    .checked_sub(object.data.len() as u64)
                    .ok_or(Error::Protocol("transfer pack exceeds inflated size limit"))?;
                let links = scoped_links(hash, id, &object, boundaries)?;
                for (target, kind) in links {
                    schedule(target, Some(kind), &mut todo)?;
                }
            }
            ids = seen.into_iter().map(ObjectId::oid).collect();
            ids.sort_unstable();
        }
        if ids.len() > store::pack::MAX_PACK_OBJECTS {
            return Err(Error::Protocol("transfer pack exceeds object count limit"));
        }
        Ok(Some(Self {
            objects: repo.inner.shared().sub(b"objects")?,
            reader,
            ids,
            blobs,
            prefetched: std::collections::HashMap::new(),
            hash,
            ofs_delta,
            no_deltas: false,
        }))
    }

    /// Stream-select objects matching a partial-clone filter (tree:0, blob:none,
    /// blob:limit, sparse:oid, combine) without materializing the output pack in
    /// memory or imposing the in-memory 262k object / 4M edge / 512 MiB caps.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn select_filtered(
        repo: &Repository,
        wants: &BTreeSet<Oid>,
        known: &BTreeSet<Oid>,
        boundaries: &Boundaries,
        tags: &[&RemoteRef],
        filter: &Filter,
        ofs_delta: bool,
        cancel: &Cancellation,
    ) -> Result<Self, Error> {
        let hash = repo.object_hash();
        let db = repo.inner.local_object_database()?;
        let mut reader = ReadSession::new(db);
        if matches!(filter, Filter::TreeZero)
            && known.is_empty()
            && boundaries.is_empty()
            && repo.config_bool("core.commitgraph")? != Some(false)
            && let Ok(Some(graph)) = store::commit_graph::WalkGraph::open_listing(
                &repo.inner.shared().sub(b"objects")?,
                hash,
                &[],
                true,
            )
        {
            graph.prepare_wide_walk();
            let mut annotated = BTreeMap::<Oid, Vec<Oid>>::new();
            let mut annotated_in_graph = std::collections::HashMap::<u32, Vec<Oid>>::new();
            for tag in tags {
                if let (Some(id), Some(target)) = (tag.id, tag.peeled) {
                    if let Some(pos) = graph.position(target.oid()) {
                        annotated_in_graph.entry(pos).or_default().push(id.oid());
                    } else {
                        annotated.entry(target.oid()).or_default().push(id.oid());
                    }
                }
            }
            let mut visited_bits = store::commit_graph::BitSet::with_bits(graph.len());
            let mut pos_stack = Vec::new();
            let mut non_graph_todo = Vec::new();
            let mut extra_selected: HashSet<ObjectId> = HashSet::new();
            let mut visited_extra: HashSet<ObjectId> = HashSet::new();
            let mut graph_count = 0usize;
            for &oid in wants {
                if let Some(pos) = graph.position(oid) {
                    if visited_bits.insert(pos) {
                        graph_count += 1;
                        pos_stack.push(pos);
                    }
                } else {
                    non_graph_todo.push(oid);
                }
            }
            let mut graph_ok = true;
            while !pos_stack.is_empty() || !non_graph_todo.is_empty() {
                while let Some(oid) = non_graph_todo.pop() {
                    cancel.check()?;
                    if !visited_extra.insert(ObjectId::from(oid)) {
                        continue;
                    }
                    if graph_count + extra_selected.len() > store::pack::MAX_PACK_OBJECTS {
                        return Err(Error::Protocol("transfer pack exceeds object count limit"));
                    }
                    let object = reader.read(oid)?;
                    if !wants.contains(&oid) && filter.omits(object.kind, object.data.len()) {
                        continue;
                    }
                    extra_selected.insert(ObjectId::from(oid));
                    if let Some(tag_ids) = annotated.remove(&oid) {
                        non_graph_todo.extend(tag_ids);
                    }
                    for (target, kind) in scoped_links(hash, oid, &object, boundaries)? {
                        if !wants.contains(&target) && filter.omits_without_size(kind) {
                            continue;
                        }
                        if kind == ObjectKind::Commit
                            && let Some(pos) = graph.position(target)
                        {
                            if visited_bits.insert(pos) {
                                graph_count += 1;
                                pos_stack.push(pos);
                            }
                        } else {
                            non_graph_todo.push(target);
                        }
                    }
                }
                while let Some(pos) = pos_stack.pop() {
                    cancel.check()?;
                    if graph_count + extra_selected.len() > store::pack::MAX_PACK_OBJECTS {
                        return Err(Error::Protocol("transfer pack exceeds object count limit"));
                    }
                    if !annotated_in_graph.is_empty()
                        && let Some(tag_ids) = annotated_in_graph.remove(&pos)
                    {
                        non_graph_todo.extend(tag_ids);
                    }
                    for &parent_pos in &*graph.parents(pos) {
                        if visited_bits.insert(parent_pos) {
                            graph_count += 1;
                            pos_stack.push(parent_pos);
                        }
                    }
                }
            }
            if graph.check_query().is_err() {
                graph_ok = false;
            }
            if graph_ok {
                let positions = visited_bits.set_positions();
                let mut ids = Vec::with_capacity(positions.len() + extra_selected.len());
                for pos in positions {
                    ids.push(graph.id(pos));
                }
                for id in extra_selected {
                    ids.push(id.oid());
                }
                ids.sort_unstable();
                ids.dedup();
                if ids.len() > store::pack::MAX_PACK_OBJECTS {
                    return Err(Error::Protocol("transfer pack exceeds object count limit"));
                }
                return Ok(Self {
                    objects: repo.inner.shared().sub(b"objects")?,
                    reader,
                    ids,
                    blobs: HashSet::new(),
                    prefetched: std::collections::HashMap::new(),
                    hash,
                    ofs_delta,
                    no_deltas: false,
                });
            }
        }
        let rules = filter.sparse_rules(repo)?;
        let sparse = rules
            .as_ref()
            .map(|rules| rules.matcher())
            .transpose()
            .map_err(|error| Error::InvalidSparseFilter(Box::new(error)))?;
        let max_depth = filter.tree_depth();
        let walk_tree_occurrences = sparse.is_some() || max_depth.is_some_and(|depth| depth != 0);
        let excluded = if walk_tree_occurrences {
            known.clone()
        } else {
            super::push::have_closure_for_wants(
                &mut reader,
                hash,
                wants,
                known,
                boundaries,
                cancel,
            )?
        };
        let mut annotated = BTreeMap::<_, Vec<_>>::new();
        for tag in tags {
            if let (Some(id), Some(target)) = (tag.id, tag.peeled) {
                annotated.entry(target.oid()).or_default().push(id.oid());
            }
        }
        let mut visited: HashSet<ObjectId> = HashSet::new();
        let mut selected: HashSet<ObjectId> = HashSet::new();
        let mut prefetched: std::collections::HashMap<ObjectId, store::odb::Object> =
            std::collections::HashMap::new();
        let mut visited_paths: BTreeMap<(Oid, Vec<u8>), u64> = BTreeMap::new();
        let mut path_bytes = 0usize;
        let mut edges = 0usize;
        let mut remaining = store::pack::MAX_INFLATED_STREAM_PACK;
        let mut reads = 0usize;
        let mut todo: Vec<(Oid, u64, Option<Vec<u8>>)> =
            wants.iter().map(|&oid| (oid, 0, None)).collect();

        while let Some((oid, depth, path)) = todo.pop() {
            cancel.check()?;
            if excluded.contains(&oid) {
                continue;
            }
            let first_visit = visited.insert(ObjectId::from(oid));
            if let Some(path) = &path {
                let shallowest = visited_paths.entry((oid, path.clone())).or_insert(u64::MAX);
                if *shallowest <= depth {
                    continue;
                }
                *shallowest = depth;
            } else if !first_visit {
                continue;
            }
            let path = path.unwrap_or_default();
            if visited.len() > store::pack::MAX_PACK_OBJECTS {
                return Err(Error::Protocol("transfer pack exceeds object count limit"));
            }
            reads += 1;
            if reads == 4096 && known.is_empty() {
                reader.prepare_bulk_transfer()?;
            }
            super::fetch_pack::bump_filtered_reads();
            let object = reader.read(oid)?;
            if !wants.contains(&oid) && filter.omits(object.kind, object.data.len()) {
                continue;
            }
            if first_visit {
                remaining = remaining
                    .checked_sub(object.data.len() as u64)
                    .ok_or(Error::Protocol("transfer pack exceeds inflated size limit"))?;
            }
            let allowed = |target: Oid, kind: ObjectKind, child_depth: u64| {
                wants.contains(&target)
                    || !filter.omits_without_size(kind)
                        && (!matches!(kind, ObjectKind::Blob | ObjectKind::Tree)
                            || max_depth.is_none_or(|limit| child_depth < limit))
            };
            let child_depth = if object.kind == ObjectKind::Tree {
                depth + 1
            } else {
                0
            };
            if let Some(sparse) = &sparse
                && object.kind == ObjectKind::Tree
            {
                use rgit_kernel::tree::TreeMode;
                let entries = crate::inspection::decode_tree(&object.data, hash)?;
                edges += entries.len();
                for entry in entries {
                    let kind = match entry.mode {
                        TreeMode::Gitlink => continue,
                        TreeMode::Tree => ObjectKind::Tree,
                        TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                            ObjectKind::Blob
                        }
                    };
                    if !allowed(entry.oid, kind, child_depth) {
                        continue;
                    }
                    let child = [&path[..], entry.name].concat();
                    if kind == ObjectKind::Tree {
                        let mut child = child;
                        child.push(b'/');
                        path_bytes += child.len();
                        if path_bytes > 64 * 1024 * 1024 {
                            return Err(Error::Protocol("sparse transfer exceeds tree path limit"));
                        }
                        todo.push((entry.oid, child_depth, Some(child)));
                    } else if wants.contains(&entry.oid) || sparse.includes(&child)? {
                        todo.push((entry.oid, child_depth, None));
                    }
                }
            } else {
                let links = scoped_links(hash, oid, &object, boundaries)?;
                edges += links.len();
                todo.extend(
                    links
                        .into_iter()
                        .filter(|&(target, kind)| allowed(target, kind, child_depth))
                        .map(|(target, kind)| {
                            let path =
                                (walk_tree_occurrences && kind == ObjectKind::Tree).then(Vec::new);
                            (target, child_depth, path)
                        }),
                );
            }
            if edges > super::push::MAX_TRANSFER_EDGES {
                return Err(Error::Protocol("transfer pack exceeds object link limit"));
            }
            if first_visit {
                if let Some(tag_ids) = annotated.remove(&oid) {
                    todo.extend(tag_ids.into_iter().map(|id| (id, 0, None)));
                }
                let key = ObjectId::from(oid);
                selected.insert(key);
                if selected.len() < 32 && object.data.len() <= 1024 * 1024 {
                    prefetched.insert(key, object);
                } else if !prefetched.is_empty() {
                    prefetched.clear();
                    prefetched.shrink_to_fit();
                }
            }
        }
        let mut ids: Vec<Oid> = selected.into_iter().map(ObjectId::oid).collect();
        ids.sort_unstable();
        if ids.len() > store::pack::MAX_PACK_OBJECTS {
            return Err(Error::Protocol("transfer pack exceeds object count limit"));
        }
        let tree_snapshot =
            matches!(filter, Filter::BlobNone) && !boundaries.is_empty() && known.is_empty();
        Ok(Self {
            objects: repo.inner.shared().sub(b"objects")?,
            reader,
            ids,
            blobs: HashSet::new(),
            prefetched,
            hash,
            ofs_delta,
            no_deltas: tree_snapshot,
        })
    }

    pub(super) fn write(
        self,
        out: &mut (impl Write + ?Sized),
        cancel: &Cancellation,
    ) -> Result<(Oid, store::pack::write::Entries), Error> {
        self.encode(out, cancel, EncodeMode::Outgoing)
    }

    /// The bytes and generated index stay private until validate_indexed.
    pub(super) fn stage_push(
        self,
        file: &mut File,
        cancel: &Cancellation,
    ) -> Result<(Oid, store::pack::write::Entries), Error> {
        self.encode(file, cancel, EncodeMode::StagePush)
    }

    /// Stage a local fetch directly into the receiver's private quarantine pack.
    /// Quarantine validates every record's cryptographic hash and type in parallel
    /// before publication, so raw compressed records can be copied across both
    /// local and alternate packs without a redundant inflate+hash pass.
    pub(super) fn stage_local_fetch(
        self,
        out: &mut (impl Write + ?Sized),
        cancel: &Cancellation,
    ) -> Result<(Oid, store::pack::write::SortedEntries), Error> {
        use store::pack::{PackStream, write::PackWriter};
        let Self {
            objects,
            mut reader,
            ids,
            blobs,
            mut prefetched,
            hash,
            ofs_delta,
            no_deltas,
        } = self;
        let sink = std::io::BufWriter::with_capacity(256 * 1024, out);
        let stream = PackStream::start(sink, hash, ids.len())?;
        let mut writer = PackWriter::new(stream, wire::MAX_STREAM_PACK - hash.byte_len() as u64);
        if !ofs_delta || no_deltas {
            writer = writer.without_deltas();
        }
        let mut remaining_inflated = store::pack::MAX_INFLATED_STREAM_PACK;
        let mut account = |id, object: &store::odb::Object| {
            cancel.check()?;
            if object.kind != ObjectKind::Blob && blobs.contains(&ObjectId::from(id)) {
                return Err(Error::Protocol("transfer expected a blob"));
            }
            remaining_inflated = remaining_inflated
                .checked_sub(object.data.len() as u64)
                .ok_or(Error::Protocol("transfer pack exceeds inflated size limit"))?;
            Ok::<_, Error>(())
        };
        let missed: Vec<Oid> = if !prefetched.is_empty() {
            ids
        } else if ofs_delta && !no_deltas && !reader.database().has_replacements() {
            store::alternates::stage_selected_from_stores(
                &objects,
                hash,
                &ids,
                &mut writer,
                || cancel.check(),
            )?
        } else {
            let id_set: BTreeSet<Oid> = ids.iter().copied().collect();
            let reused = reader.reuse_selected(&id_set, &mut writer, ofs_delta, &mut account)?;
            ids.into_iter().filter(|id| !reused.contains(id)).collect()
        };
        for id in missed {
            let object = match prefetched.remove(&ObjectId::from(id)) {
                Some(object) => object,
                None => reader.read(id)?,
            };
            account(id, &object)?;
            writer.add(id, object)?;
        }
        let (stream, _, entries) = writer.finish_sorted()?;
        Ok((stream.finish()?, entries))
    }

    fn encode(
        self,
        out: &mut (impl Write + ?Sized),
        cancel: &Cancellation,
        mode: EncodeMode,
    ) -> Result<(Oid, store::pack::write::Entries), Error> {
        use store::pack::{PackStream, write::PackWriter};
        let Self {
            objects,
            mut reader,
            ids,
            blobs,
            mut prefetched,
            hash,
            ofs_delta,
            no_deltas,
        } = self;
        let sink = std::io::BufWriter::with_capacity(256 * 1024, out);
        let stream = PackStream::start(sink, hash, ids.len())?;
        let mut writer = PackWriter::new(stream, wire::MAX_STREAM_PACK - hash.byte_len() as u64);
        if !ofs_delta || no_deltas {
            writer = writer.without_deltas();
        }
        let mut remaining = store::pack::MAX_INFLATED_STREAM_PACK;
        let mut account = |id, object: &store::odb::Object| {
            cancel.check()?;
            if object.kind != ObjectKind::Blob && blobs.contains(&ObjectId::from(id)) {
                return Err(Error::Protocol("transfer expected a blob"));
            }
            remaining = remaining
                .checked_sub(object.data.len() as u64)
                .ok_or(Error::Protocol("transfer pack exceeds inflated size limit"))?;
            Ok::<_, Error>(())
        };
        let _ = objects;
        let id_set: BTreeSet<Oid> = ids.into_iter().collect();
        let reused = if !prefetched.is_empty() {
            BTreeSet::new()
        } else if mode == EncodeMode::StagePush && ofs_delta && !no_deltas {
            reader.stage_selected(&id_set, &mut writer, || cancel.check())?
        } else {
            reader.reuse_selected(&id_set, &mut writer, ofs_delta, &mut account)?
        };
        for &id in id_set.difference(&reused) {
            let object = match prefetched.remove(&ObjectId::from(id)) {
                Some(object) => object,
                None => reader.read(id)?,
            };
            account(id, &object)?;
            writer.add(id, object)?;
        }
        let (stream, _, entries) = writer.finish()?;
        Ok((stream.finish()?, entries))
    }
}

pub(super) fn list(repo: &Repository, cancel: &Cancellation) -> Result<RemoteRefs, Error> {
    list_with_peels(repo, cancel, Peels::Verify)
}

pub(super) enum Peels {
    Verify,
    Omit,
    CloneHints,
    /// Return only already-parsed `packed-refs` peel hints with zero ODB I/O.
    /// Callers must verify any peel they actually rely on against the ODB.
    PackedHints,
}

/// Packed peels are selection hints only for a clone. The receiving
/// quarantine checks every selected peel against the received tag chain.
/// Never use these hints to authorize wants or pin a published snapshot.
pub(super) fn list_with_peels(
    repo: &Repository,
    cancel: &Cancellation,
    peels: Peels,
) -> Result<RemoteRefs, Error> {
    let (branch, head) = repo.inner.head_reference()?;
    let mut reader: Option<ReadSession<store::odb::ObjectDatabase>> = None;
    let mut odb_lookups = 0usize;
    let mut refs = vec![RemoteRef {
        name: b"HEAD".to_vec(),
        id: head.map(ObjectId::from),
        symref_target: branch,
        peeled: None,
    }];
    let queried = repo.inner.query_refs_with_targets(|_| true, false)?;
    for (reference, symref_target) in queried {
        cancel.check()?;
        if refs.len() >= wire::MAX_REFS {
            return Err(Error::Protocol(
                "local repository exceeds advertised ref limit",
            ));
        }
        let peeled = if reference.name.starts_with(b"refs/tags/") {
            if matches!(peels, Peels::Omit) {
                None
            } else if matches!(peels, Peels::PackedHints) {
                reference.peeled.map(Into::into)
            } else if matches!(peels, Peels::CloneHints)
                && let Some(id) = reference.peeled
            {
                Some(id.into())
            } else {
                let session = match &mut reader {
                    Some(session) => session,
                    None => reader.insert(ReadSession::new(repo.inner.local_object_database()?)),
                };
                odb_lookups += 1;
                if odb_lookups == 1024 {
                    session.expect_long_walk();
                }
                if matches!(peels, Peels::CloneHints)
                    && matches!(
                        session.packed_kind(reference.oid)?,
                        Some(ObjectKind::Commit | ObjectKind::Tree | ObjectKind::Blob)
                    )
                {
                    None
                } else {
                    super::fetch_pack::bump_tag_peels();
                    let (id, _) = session.peel(reference.oid, None)?;
                    (id != reference.oid).then(|| id.into())
                }
            }
        } else {
            None
        };
        refs.push(RemoteRef {
            name: reference.name,
            id: Some(reference.oid.into()),
            symref_target,
            peeled,
        });
    }
    Ok(RemoteRefs {
        object_format: repo.object_hash(),
        refs,
    })
}

pub(super) fn select_boundaries(
    repo: &Repository,
    wants: &BTreeSet<Oid>,
    previous: &Boundaries,
    depth: Depth<'_>,
    cancel: &Cancellation,
) -> Result<Boundaries, Error> {
    let source = shallow::read(repo, repo.inner.shared())?;
    let mut next = previous.clone();
    if depth == Depth::Keep && source.is_subset(&next) {
        return Ok(next);
    }
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut pending = VecDeque::new();
    let mut visited = BTreeSet::new();
    for &id in wants {
        cancel.check()?;
        let (id, object) = reader.peel(id, None)?;
        if object.kind == ObjectKind::Commit && visited.insert(id) {
            pending.push_back((id, 1u32));
        }
    }
    let (cut, excluded) = match depth {
        Depth::Cut(cut) => (
            cut,
            excluded_commits(repo, &mut reader, cut.exclude, &source, cancel)?,
        ),
        Depth::Keep | Depth::Limit(_) | Depth::Relative(_) | Depth::Complete => {
            (shallow::ShallowCut::default(), BTreeSet::new())
        }
    };
    if matches!(depth, Depth::Cut(_)) {
        for &(tip, _) in &pending {
            if outside_cut(&mut reader, tip, repo.object_hash(), cut.since, &excluded)? {
                return Err(Error::Protocol("shallow cutoff excludes a requested tip"));
            }
        }
    }
    let mut deepen = VecDeque::new();
    let mut budget = 0;
    while let Some((id, level)) = pending.pop_front() {
        cancel.check()?;
        if matches!(depth, Depth::Relative(_)) && previous.contains(&id) && !source.contains(&id) {
            deepen.push_back((id, 0));
            continue;
        }
        let parents = parents(&mut reader, id, repo.object_hash(), &mut budget)?;
        let mut boundary = source.contains(&id)
            || (depth == Depth::Keep && previous.contains(&id))
            || matches!(depth, Depth::Limit(limit) if level == limit.get());
        if !boundary && matches!(depth, Depth::Cut(_)) {
            for &parent in &parents {
                if outside_cut(
                    &mut reader,
                    parent,
                    repo.object_hash(),
                    cut.since,
                    &excluded,
                )? {
                    boundary = true;
                    break;
                }
            }
        }
        if boundary {
            next.insert(id);
        } else {
            next.remove(&id);
            pending.extend(
                parents
                    .into_iter()
                    .filter(|&id| visited.insert(id))
                    .map(|parent| (parent, level + 1)),
            );
        }
    }
    if let Depth::Relative(limit) = depth {
        let mut extended: BTreeSet<_> = deepen.iter().map(|&(id, _)| id).collect();
        while let Some((id, level)) = deepen.pop_front() {
            cancel.check()?;
            let parents = parents(&mut reader, id, repo.object_hash(), &mut budget)?;
            if source.contains(&id) || (level == limit.get() && !visited.contains(&id)) {
                next.insert(id);
            } else {
                next.remove(&id);
                deepen.extend(
                    parents
                        .into_iter()
                        .filter(|&id| extended.insert(id))
                        .map(|parent| (parent, level + 1)),
                );
            }
        }
    }
    Ok(next)
}

fn parents(
    reader: &mut ReadSession<impl std::borrow::Borrow<store::odb::ObjectDatabase>>,
    id: Oid,
    hash: HashKind,
    budget: &mut usize,
) -> Result<Vec<Oid>, Error> {
    *budget += 1;
    if *budget > store::pack::MAX_PACK_OBJECTS {
        return Err(Error::Protocol("shallow walk exceeds commit count limit"));
    }
    let commit = reader.read(id)?;
    if commit.kind != ObjectKind::Commit {
        return Err(Error::Protocol("shallow history parent is not a commit"));
    }
    let parents = crate::graph::commit_parents(&commit.data, hash)?;
    Ok(parents.into_iter().map(ObjectId::oid).collect())
}

fn excluded_commits(
    repo: &Repository,
    reader: &mut ReadSession<impl std::borrow::Borrow<store::odb::ObjectDatabase>>,
    revisions: &[&[u8]],
    source: &Boundaries,
    cancel: &Cancellation,
) -> Result<Boundaries, Error> {
    if revisions.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut names: BTreeMap<_, _> = repo
        .inner
        .reference_names_and_ids()?
        .into_iter()
        .map(|reference| (reference.name, reference.oid))
        .collect();
    if let Some(head) = repo.inner.head_id()? {
        names.insert(b"HEAD".to_vec(), head);
    }
    let mut pending = Vec::new();
    for revision in revisions {
        let candidate = [
            revision.to_vec(),
            [b"refs/", *revision].concat(),
            [b"refs/heads/", *revision].concat(),
            [b"refs/tags/", *revision].concat(),
            [b"refs/remotes/", *revision].concat(),
        ];
        let mut matched = BTreeSet::new();
        for candidate in candidate {
            if let Some(&oid) = names.get(&candidate) {
                matched.insert(oid);
            }
        }
        let Some(&oid) = matched.first().filter(|_| matched.len() == 1) else {
            return Err(Error::Protocol(
                "shallow exclusion must resolve to one remote ref",
            ));
        };
        pending.push(reader.peel(oid, Some(ObjectKind::Commit))?.0);
    }
    let mut excluded: BTreeSet<_> = pending.iter().copied().collect();
    let mut budget = 0;
    while let Some(id) = pending.pop() {
        cancel.check()?;
        if !source.contains(&id) {
            pending.extend(
                parents(reader, id, repo.object_hash(), &mut budget)?
                    .into_iter()
                    .filter(|&id| excluded.insert(id)),
            );
        }
    }
    Ok(excluded)
}

fn outside_cut(
    reader: &mut ReadSession<impl std::borrow::Borrow<store::odb::ObjectDatabase>>,
    id: Oid,
    hash: HashKind,
    since: Option<i64>,
    excluded: &Boundaries,
) -> Result<bool, Error> {
    if excluded.contains(&id) {
        return Ok(true);
    }
    let Some(since) = since else { return Ok(false) };
    let commit = reader.read(id)?;
    if commit.kind != ObjectKind::Commit {
        return Err(Error::Protocol("shallow history parent is not a commit"));
    }
    Ok(crate::log_show::Commit::parse(&commit.data, hash)?
        .committer
        .seconds
        < since)
}

pub(super) fn scoped_links(
    hash: HashKind,
    oid: Oid,
    object: &store::odb::Object,
    boundaries: &Boundaries,
) -> Result<Vec<(Oid, ObjectKind)>, Error> {
    let mut edges = links(hash, object)?;
    if boundaries.contains(&oid) {
        if object.kind != ObjectKind::Commit {
            return Err(Error::Protocol("shallow boundary must name a commit"));
        }
        edges.retain(|(_, kind)| *kind != ObjectKind::Commit);
    }
    Ok(edges)
}

pub(super) fn is_helper(input: &[u8]) -> bool {
    super::ssh::scp_colon(input).is_some_and(|index| input[index..].starts_with(b"::"))
}

fn first_separator(input: &[u8]) -> Option<usize> {
    input
        .iter()
        .position(|&byte| matches!(byte, b':' | b'/' | b'\\'))
}

/// Classify before parsing or opening anything. SCP-like spellings and explicit
/// non-file schemes go through the existing network allowlist.
pub(crate) fn path(input: &[u8]) -> Result<Option<PathBuf>, Error> {
    if input.is_empty() || input.len() > 8192 || input.contains(&0) {
        return Err(Refusal::InvalidUrl.into());
    }
    if is_helper(input) {
        return Err(Refusal::RemoteHelper.into());
    }
    if let Some(file) = input.strip_prefix(b"file://") {
        let slash = file
            .iter()
            .position(|&b| b == b'/')
            .ok_or(Refusal::InvalidUrl)?;
        if !(file[..slash].is_empty() || file[..slash].eq_ignore_ascii_case(b"localhost"))
            || file[slash..].starts_with(b"//")
        {
            return Err(Refusal::InvalidUrl.into());
        }
        let decoded = percent_path(&file[slash..])?;
        #[cfg(windows)]
        let decoded = decoded
            .strip_prefix(b"/")
            .filter(|name| drive_path(name))
            .ok_or(Refusal::InvalidUrl)?;
        #[cfg(not(windows))]
        let decoded = decoded.as_slice();
        return native(decoded).map(|path| Some(path.to_owned()));
    }
    #[cfg(windows)]
    if drive_path(input) {
        return native(input).map(|path| Some(path.to_owned()));
    }
    if super::ssh::is_ssh(input) {
        super::ssh::SshTarget::parse(input)?;
        return Ok(None);
    }
    if first_separator(input).is_some_and(|index| input[index] == b':') {
        scheme(input)?;
        return Ok(None);
    }
    native(input).map(|path| Some(path.to_owned()))
}

#[cfg(windows)]
fn drive_path(input: &[u8]) -> bool {
    matches!(input, [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic())
}

fn percent_path(input: &[u8]) -> Result<Vec<u8>, Error> {
    let mut rest = input;
    let mut output = Vec::with_capacity(rest.len());
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        let decoded = match byte {
            b'%' => {
                let [high, low] = rest.first_chunk::<2>().ok_or(Refusal::InvalidUrl)?;
                let parse = |value: u8| -> Result<u8, Error> {
                    (value as char)
                        .to_digit(16)
                        .map(|digit| digit as u8)
                        .ok_or_else(|| Refusal::InvalidUrl.into())
                };
                rest = &rest[2..];
                parse(*high)? * 16 + parse(*low)?
            }
            b'?' | b'#' | b'\\' => return Err(Refusal::InvalidUrl.into()),
            other if rgit_kernel::transport::url_byte_allowed(other) => other,
            _ => return Err(Refusal::InvalidUrl.into()),
        };
        if decoded == 0 {
            return Err(Refusal::InvalidUrl.into());
        }
        output.push(decoded);
    }
    Ok(output)
}

fn native(bytes: &[u8]) -> Result<&Path, Error> {
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        Ok(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(Path::new(
            std::str::from_utf8(bytes).map_err(|_| Refusal::InvalidUrl)?,
        ))
    }
}
