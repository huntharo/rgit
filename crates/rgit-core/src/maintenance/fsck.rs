use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use rgit_kernel::oid::{ObjectKind, Oid};

use crate::{
    Error, ObjectId, Repository,
    fsx::{Anchor, Kind},
    inspection::store_corrupt,
    log_show,
    status::join,
    store::{
        self,
        commit_graph::{
            CHAIN, GRAPH, MAX_FILE, MAX_LAYERS, decode_chain, decode_single, parse_chain,
        },
        odb::{Object, ReadSession},
        read_optional,
    },
    transport::object_links,
    write::{LockFile, failpoint},
};

use super::{MAX_EDGES, MAX_METADATA, MAX_OBJECTS, Storage, boxed, expect_kind, loose_path};

/// `git fsck` options. The default checks packs, counts reflogs as roots
/// and reports dangling objects.
#[derive(Clone, Copy, Debug)]
pub struct FsckOptions {
    pub strict: bool,
    pub connectivity_only: bool,
    /// Report unreachable objects that no other unreachable object names.
    pub dangling: bool,
    /// Report every unreachable object (replaces dangling reports).
    pub unreachable: bool,
    /// Treat reflog entries as reachability roots.
    pub reflogs: bool,
    /// Verify packed objects as well as loose ones.
    pub full: bool,
    /// Write dangling objects under `lost-found/` (implies no reflogs).
    pub lost_found: bool,
    /// Name reachable objects by a path from a root.
    pub name_objects: bool,
    /// Report reachable annotated tags.
    pub tags: bool,
    /// Report reachable root commits.
    pub root: bool,
    /// Record each checked object and auxiliary file.
    pub verbose: bool,
}

impl Default for FsckOptions {
    fn default() -> Self {
        Self {
            strict: false,
            connectivity_only: false,
            dangling: true,
            unreachable: false,
            reflogs: true,
            full: true,
            lost_found: false,
            name_objects: false,
            tags: false,
            root: false,
            verbose: false,
        }
    }
}

/// A reachable object that names a missing object.
#[derive(Clone, Debug)]
pub struct BrokenLink {
    pub from: (crate::ObjectKind, ObjectId),
    pub to: (Option<crate::ObjectKind>, ObjectId),
}

/// A reachable annotated tag and the object it names.
#[derive(Clone, Debug)]
pub struct TaggedObject {
    pub kind: crate::ObjectKind,
    pub target: ObjectId,
    pub name: Vec<u8>,
    pub tag: ObjectId,
}

#[derive(Default)]
pub struct FsckReport {
    pub dangling: Vec<(crate::ObjectKind, ObjectId)>,
    pub unreachable: Vec<(crate::ObjectKind, ObjectId)>,
    pub missing: Vec<(Option<crate::ObjectKind>, ObjectId)>,
    pub broken: Vec<BrokenLink>,
    pub roots: Vec<ObjectId>,
    pub tagged: Vec<TaggedObject>,
    /// Names of reachable (and missing) objects with `name_objects`.
    pub names: BTreeMap<ObjectId, Vec<u8>>,
    /// Objects written under `lost-found/`.
    pub lost_found: Vec<(crate::ObjectKind, ObjectId)>,
    /// Objects read and auxiliary files verified, with `verbose`.
    pub checked: Vec<(crate::ObjectKind, ObjectId)>,
    pub auxiliary: Vec<&'static str>,
    pub errors: Vec<Error>,
    /// At most one finding of each kind per tree, independent of entry count.
    pub tree_modes: Vec<(ObjectId, TreeModeProblem)>,
    /// `.gitmodules` findings, with the kind and ID of the object at fault.
    pub gitmodules: Vec<(crate::ObjectKind, ObjectId, super::GitmodulesProblem)>,
    /// Bits for object/storage (1), connectivity (2), refs (8), and commit-graph (16).
    pub status: u8,
}

impl FsckReport {
    fn error(&mut self, bit: u8, error: Error) {
        self.status |= bit;
        self.errors.push(error);
    }

    fn gitmodules(&mut self, kind: ObjectKind, id: Oid, problem: super::GitmodulesProblem) {
        if problem.error {
            self.status |= 1;
        }
        self.gitmodules.push((kind.into(), id.into(), problem));
    }

    fn missing(&mut self, kind: Option<ObjectKind>, id: Oid) {
        self.status |= 2;
        self.missing.push((kind.map(Into::into), id.into()));
    }

    pub fn name(&self, id: ObjectId) -> Option<&[u8]> {
        self.names.get(&id).map(Vec::as_slice)
    }
}

/// Per-object facts retained from the scan.
#[derive(Default)]
struct Scan {
    kinds: HashMap<ObjectId, ObjectKind>,
    links: Links,
    /// Tree entry names in tree order, for `--name-objects`.
    entries: HashMap<ObjectId, Vec<(Vec<u8>, Oid, bool)>>,
    /// Tag name field, for `--tags`.
    tag_names: HashMap<ObjectId, Vec<u8>>,
}

// Intern targets by both identity and expected kind. Repeated tree rows
// consume four bytes apiece, and a conflicting expectation remains visible.
#[derive(Default)]
struct Links {
    positions: HashMap<(ObjectId, u8), u32>,
    targets: Vec<(Oid, ObjectKind)>,
    rows: HashMap<ObjectId, std::ops::Range<usize>>,
    edges: Vec<u32>,
}

impl Links {
    fn insert(
        &mut self,
        key: ObjectId,
        links: Vec<(Oid, ObjectKind)>,
        limit: usize,
    ) -> Result<(), Error> {
        let start = self.edges.len();
        if links.len() > limit.saturating_sub(start) {
            return Err(store::Error::Limit("fsck object links").into());
        }
        for (id, kind) in links {
            let position = match self.positions.entry((id.into(), kind as u8)) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    if self.targets.len() >= MAX_OBJECTS {
                        return Err(store::Error::Limit("fsck link targets").into());
                    }
                    let pos = self.targets.len() as u32;
                    self.targets.push((id, kind));
                    entry.insert(pos);
                    pos
                }
            };
            self.edges.push(position);
        }
        self.rows.insert(key, start..self.edges.len());
        Ok(())
    }

    fn get(&self, key: &ObjectId) -> Option<impl Iterator<Item = &(Oid, ObjectKind)> + Clone> {
        let range = self.rows.get(key)?.clone();
        Some(self.edges[range].iter().map(|&i| &self.targets[i as usize]))
    }
}

#[derive(Clone, Copy, Debug)]
pub enum TreeModeProblem {
    ZeroPadded { strict: bool },
    BadFilemode,
    Malformed,
}

fn inspect_tree<'a>(
    id: ObjectId,
    data: &'a [u8],
    hash: rgit_kernel::oid::HashKind,
    options: FsckOptions,
    report: &mut FsckReport,
) -> Result<Vec<rgit_kernel::tree::TreeEntry<'a>>, Error> {
    let mut audit = rgit_kernel::tree::ModeAudit::default();
    let entries = crate::inspection::decode_tree_entries(data, hash, Some(&mut audit))?;
    if !options.connectivity_only {
        if audit.zero_padded {
            let strict = options.strict;
            report
                .tree_modes
                .push((id, TreeModeProblem::ZeroPadded { strict }));
            if strict {
                report.status |= 1;
            }
        }
        if audit.bad_mode || (options.strict && audit.legacy_664) {
            report.tree_modes.push((id, TreeModeProblem::BadFilemode));
        }
    }
    Ok(entries)
}

type DecodedCommits = HashMap<ObjectId, Result<rgit_kernel::commit_graph::Commit, Error>>;

#[allow(clippy::too_many_arguments)]
fn inspect_object(
    id: Oid,
    object: &Object,
    hash: rgit_kernel::oid::HashKind,
    options: FsckOptions,
    shallow: &BTreeSet<Oid>,
    retain_commit: bool,
    scan: &mut Scan,
    gitmodules: &mut BTreeSet<Oid>,
    commits: &mut DecodedCommits,
    report: &mut FsckReport,
) -> Result<Option<Vec<(Oid, ObjectKind)>>, Error> {
    let key = ObjectId::from(id);
    scan.kinds.insert(key, object.kind);
    if options.verbose {
        report.checked.push((object.kind.into(), key));
    }
    match object.kind {
        ObjectKind::Blob => Ok(None),
        ObjectKind::Tree => match inspect_tree(key, &object.data, hash, options, report) {
            Ok(entries) => {
                if !options.connectivity_only {
                    for entry in &entries {
                        if !super::gitmodules::is_gitmodules(entry.name) {
                            continue;
                        }
                        if entry.mode == rgit_kernel::tree::TreeMode::Symlink {
                            report.gitmodules(ObjectKind::Tree, id, super::gitmodules::symlink());
                        } else {
                            gitmodules.insert(entry.oid);
                        }
                    }
                }
                if options.name_objects {
                    let named_entries = entries
                        .iter()
                        .filter(|entry| entry.mode != rgit_kernel::tree::TreeMode::Gitlink)
                        .map(|entry| {
                            (
                                entry.name.to_vec(),
                                entry.oid,
                                entry.mode == rgit_kernel::tree::TreeMode::Tree,
                            )
                        })
                        .collect();
                    scan.entries.insert(key, named_entries);
                }
                let links: Vec<(Oid, ObjectKind)> = entries
                    .into_iter()
                    .filter_map(|entry| {
                        let kind = match entry.mode {
                            rgit_kernel::tree::TreeMode::Tree => ObjectKind::Tree,
                            rgit_kernel::tree::TreeMode::Gitlink => return None,
                            rgit_kernel::tree::TreeMode::File
                            | rgit_kernel::tree::TreeMode::Executable
                            | rgit_kernel::tree::TreeMode::Symlink => ObjectKind::Blob,
                        };
                        Some((entry.oid, kind))
                    })
                    .collect();
                Ok(Some(links))
            }
            Err(Error::Kernel(rgit_kernel::KernelError::InvalidTreeMode)) => {
                report.tree_modes.push((key, TreeModeProblem::Malformed));
                if !options.connectivity_only {
                    report.status |= 1;
                }
                Ok(None)
            }
            Err(err) => {
                report.error(1, object_error(id, err));
                Ok(None)
            }
        },
        ObjectKind::Commit => {
            if options.strict || retain_commit {
                match log_show::Commit::parse(&object.data, hash) {
                    Ok(commit) => {
                        if retain_commit {
                            let converted = u64::try_from(commit.committer.seconds)
                                .map_err(|_| {
                                    Error::UnsupportedCapability("negative commit-graph timestamp")
                                })
                                .map(|time| rgit_kernel::commit_graph::Commit {
                                    id,
                                    tree: commit.tree.oid(),
                                    parents: commit
                                        .parents
                                        .iter()
                                        .map(|parent| parent.oid())
                                        .collect(),
                                    time,
                                });
                            commits.insert(key, converted);
                        }
                        // Confirm strict LF termination on the `tree ` line to
                        // match `object_links`'s exact wire-ID header rules.
                        let tree_lf = object.data.starts_with(b"tree ")
                            && object.data.get(5 + hash.byte_len() * 2) == Some(&b'\n');
                        if tree_lf {
                            let mut links = Vec::with_capacity(
                                1 + if shallow.contains(&id) {
                                    0
                                } else {
                                    commit.parents.len()
                                },
                            );
                            links.push((commit.tree.oid(), ObjectKind::Tree));
                            if !shallow.contains(&id) {
                                links.extend(
                                    commit
                                        .parents
                                        .into_iter()
                                        .map(|parent| (parent.oid(), ObjectKind::Commit)),
                                );
                            }
                            return Ok(Some(links));
                        }
                    }
                    Err(error) => {
                        if options.strict {
                            report.error(1, object_error(id, error));
                        }
                    }
                }
            }
            match object_links(hash, object) {
                Ok(mut links) => {
                    if shallow.contains(&id) {
                        links.retain(|&(_, kind)| kind != ObjectKind::Commit);
                    }
                    Ok(Some(links))
                }
                Err(error) => {
                    report.error(1, object_error(id, boxed(error)));
                    Ok(None)
                }
            }
        }
        ObjectKind::Tag => {
            if options.strict
                && let Err(error) = log_show::split_message(&object.data)
            {
                report.error(1, object_error(id, error));
            }
            if options.tags {
                let name = object
                    .data
                    .split(|&b| b == b'\n')
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| line.strip_prefix(b"tag "))
                    .unwrap_or_default();
                scan.tag_names.insert(key, name.to_vec());
            }
            match object_links(hash, object) {
                Ok(links) => Ok(Some(links)),
                Err(error) => {
                    report.error(1, object_error(id, boxed(error)));
                    Ok(None)
                }
            }
        }
    }
}

impl Repository {
    pub fn fsck(&self, options: FsckOptions) -> Result<FsckReport, Error> {
        // Git reads this repository setting before its fsck walk. Reject a
        // malformed value instead of reporting a clean object graph.
        self.config_bool("core.filemode")?;
        let storage = Storage::open(self)?;
        let shallow = storage.graph_policy()?;
        let reflogs = options.reflogs && !options.lost_found;
        let mut report = FsckReport::default();
        let mut reader = ReadSession::new(&storage.db);
        let loose = storage.loose()?;
        let verify_packs = !options.connectivity_only && options.full;
        let graph_present = !options.connectivity_only
            && [GRAPH, CHAIN]
                .iter()
                .any(|path| storage.objects.lstat(path).is_ok_and(|meta| meta.is_some()));
        let retain_commits = graph_present && shallow.is_empty();
        let mut inventory_complete = true;
        let mut pack_scan = Scan::default();
        let mut pack_report = FsckReport::default();
        let mut pack_gitmodules = BTreeSet::new();
        let mut pack_commits = DecodedCommits::new();
        // Name retention and the unverified loose walk carry additional
        // per-edge state. Preserve the smaller work limit for those paths.
        let link_limit = if verify_packs && !options.name_objects {
            store::pack::MAX_PACK_LINKS
        } else {
            MAX_EDGES
        };
        let packs = match reader.pack_inventory_try_visiting(
            verify_packs,
            !options.verbose,
            |id, object| {
                let key = ObjectId::from(id);
                // Loose objects shadow packed copies; leave them for the main walk.
                if loose.contains_key(&id) || pack_scan.kinds.contains_key(&key) {
                    return Ok(());
                }
                if loose.len() + pack_scan.kinds.len() >= MAX_OBJECTS {
                    return Err(store::Error::Limit("fsck object count").into());
                }
                if let Some(links) = inspect_object(
                    id,
                    object,
                    storage.hash,
                    options,
                    &shallow,
                    retain_commits,
                    &mut pack_scan,
                    &mut pack_gitmodules,
                    &mut pack_commits,
                    &mut pack_report,
                )? {
                    pack_scan.links.insert(key, links, link_limit)?;
                }
                Ok::<(), Error>(())
            },
        ) {
            Ok(packs) => packs,
            Err(Err(limit_error)) => return Err(limit_error),
            Err(Ok(error)) => {
                let bit = if options.connectivity_only {
                    2
                } else if matches!(error, store::Error::Checksum("object index")) {
                    1
                } else {
                    3
                };
                report.error(bit, error.into());
                inventory_complete = false;
                pack_scan = Scan::default();
                pack_report = FsckReport::default();
                pack_gitmodules.clear();
                pack_commits.clear();
                // The catalog may already contain the affected pack. Still
                // check the refs, loose objects and independent metadata.
                BTreeMap::new()
            }
        };
        if inventory_complete && !options.connectivity_only {
            reader.verify_reverse_indexes(|error| report.error(1, error.into()));
            reader.verify_mtimes_files(|error| report.error(1, error.into()));
        }
        let pre_scanned = verify_packs && inventory_complete;
        if pre_scanned {
            report.status |= pack_report.status;
            report.errors.extend(pack_report.errors);
            report.tree_modes.extend(pack_report.tree_modes);
            report.gitmodules.extend(pack_report.gitmodules);
            report.checked.extend(pack_report.checked);
        }
        // Objects in a pack with a `.promisor` marker came from a promisor
        // remote; the objects they name may be absent by design.
        let mut promisor: HashSet<ObjectId> = HashSet::new();
        for (name, rows) in &packs {
            if let Some(stem) = name.strip_suffix(b".idx")
                && storage
                    .objects
                    .lstat(&[b"pack/".as_slice(), stem, b".promisor"].concat())?
                    .is_some()
            {
                promisor.extend(rows.keys().copied().map(ObjectId::from));
            }
        }
        let ids: Option<HashSet<ObjectId>> = if pre_scanned {
            if loose.len() + pack_scan.kinds.len() > MAX_OBJECTS {
                return Err(store::Error::Limit("fsck object count").into());
            }
            None
        } else {
            let mut ids: HashSet<ObjectId> = loose.keys().copied().map(ObjectId::from).collect();
            ids.extend(
                packs
                    .values()
                    .flat_map(|rows| rows.keys().copied().map(ObjectId::from)),
            );
            if ids.len() > MAX_OBJECTS {
                return Err(store::Error::Limit("fsck object count").into());
            }
            Some(ids)
        };

        let mut roots = Vec::new();
        let mut named: BTreeMap<Oid, Vec<Vec<u8>>> = BTreeMap::new();
        match storage.fsck_refs() {
            Ok((refs, names, defects)) => {
                roots.extend(refs);
                for (name, id) in names {
                    named.entry(id).or_default().push(name);
                }
                for (name, defect) in defects {
                    match defect {
                        store::refs::RefDefect::BadName => {
                            report.error(8, boxed(RefDefectError { name, source: None }));
                        }
                        // As in C Git, an unreadable value is both a refs
                        // error and an invalid (null) object pointer.
                        store::refs::RefDefect::BadContent(source) => report.error(
                            8 | 2,
                            boxed(RefDefectError {
                                name,
                                source: Some(source.into()),
                            }),
                        ),
                    }
                }
            }
            Err(error) => report.error(8, error),
        }
        storage.index_roots(&storage.git, &mut roots)?;
        // Valid cache-tree nodes must name stored trees. As in C Git, a
        // stored node is a reachability root and a missing one is a refs
        // error without a root of its own.
        for id in self.read_index_raw_anchored(&storage.git)?.cache_tree {
            // Without a complete pack inventory a packed node only looks
            // absent; the walk below reports it if it cannot be read.
            let known = match &ids {
                Some(ids) => ids.contains(&id),
                None => loose.contains_key(&id.oid()) || pack_scan.kinds.contains_key(&id),
            };
            if known || !inventory_complete {
                roots.push((id.oid(), Some(ObjectKind::Tree)));
            } else {
                report.error(8, boxed(CacheTreeError(id)));
            }
        }
        if let Err(error) = storage.log_and_linked_roots(&mut roots, reflogs) {
            report.error(8, error);
        }
        if !options.connectivity_only {
            self.fsck_auxiliary(
                &storage,
                &shallow,
                graph_present,
                &pack_commits,
                &mut reader,
                &mut report,
            );
        }
        drop(pack_commits);

        let mut parents: HashSet<ObjectId> =
            roots.iter().map(|&(id, _)| ObjectId::from(id)).collect();
        let mut scan = pack_scan;
        let mut absent: BTreeMap<Oid, Option<ObjectKind>> = BTreeMap::new();
        let mut broken: HashSet<ObjectId> = HashSet::new();
        let limit = if pre_scanned { link_limit } else { MAX_EDGES };
        let available = limit
            .checked_sub(roots.len())
            .filter(|&n| n >= scan.links.edges.len())
            .ok_or(store::Error::Limit("fsck object links"))?;
        let loose_limit = available.min(scan.links.edges.len() + MAX_EDGES);
        // Blobs some tree names `.gitmodules`, checked once the scan is done.
        let mut gitmodules = pack_gitmodules;
        let mut queue: Vec<(Oid, Option<ObjectKind>)> = match ids {
            Some(ids) => ids.into_iter().map(|id| (id.oid(), None)).collect(),
            None => {
                let mut q: Vec<_> = loose.keys().copied().map(|id| (id, None)).collect();
                // Check each distinct (OID, expected kind) once. Keep the
                // original ordered edges for broken-link and parent reports.
                for &(target, kind) in &scan.links.targets {
                    let target_key = ObjectId::from(target);
                    let actual = scan.kinds.get(&target_key);
                    if options.dangling || options.lost_found || actual.is_none() {
                        parents.insert(target_key);
                    }
                    if let Some(&actual) = actual {
                        if let Err(error) = expect_kind(Some(kind), actual) {
                            report.error(2, error);
                        }
                    } else {
                        q.push((target, Some(kind)));
                    }
                }
                q
            }
        };
        queue.extend(roots.iter().copied());
        let mut dummy_commits = DecodedCommits::new();
        while let Some((id, expected)) = queue.pop() {
            let key = ObjectId::from(id);
            if let Some(&kind) = scan.kinds.get(&key) {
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
            if broken.contains(&key) {
                continue;
            }
            if options.connectivity_only
                && expected == Some(ObjectKind::Blob)
                && (loose
                    .get(&id)
                    .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }))
                    || packs.values().any(|rows| rows.contains_key(&id)))
            {
                scan.kinds.insert(key, ObjectKind::Blob);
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
                        let bit = if loose.contains_key(&id) || !parents.contains(&key) {
                            1
                        } else {
                            3
                        };
                        report.error(bit, object_error(id, error.into()));
                    }
                    broken.insert(key);
                    continue;
                }
            };
            if let Err(error) = expect_kind(expected, object.kind) {
                report.error(2, error);
            }
            if let Some(links) = inspect_object(
                id,
                &object,
                storage.hash,
                options,
                &shallow,
                false,
                &mut scan,
                &mut gitmodules,
                &mut dummy_commits,
                &mut report,
            )? {
                scan.links.insert(key, links, loose_limit)?;
                for &(target, kind) in scan.links.get(&key).into_iter().flatten() {
                    parents.insert(ObjectId::from(target));
                    queue.push((target, Some(kind)));
                }
            }
        }
        for id in gitmodules {
            match scan.kinds.get(&ObjectId::from(id)) {
                Some(ObjectKind::Blob) => {
                    if let Ok(object) = reader.read(id) {
                        for problem in super::gitmodules::check_blob(&object.data) {
                            report.gitmodules(ObjectKind::Blob, id, problem);
                        }
                    }
                }
                Some(&kind) => report.gitmodules(kind, id, super::gitmodules::non_blob()),
                None => {}
            }
        }
        // Check physical loose copies independently of the object resolver.
        if !options.connectivity_only {
            for (&id, &meta) in &loose {
                if !matches!(meta.kind, Kind::File { .. }) {
                    report.error(1, store_corrupt("non-regular loose object"));
                } else if !broken.contains(&ObjectId::from(id))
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

        // Reachability from the selected roots over the scanned links. As
        // in C Git, a missing object reports one broken link: the first edge
        // that reaches it, and none when it is itself a root.
        // Kind and connectivity checks above already visited every edge.
        // Only traverse them again for missing or reachability-based reports.
        let need_reach = !absent.is_empty() || options.root || options.tags || options.unreachable;
        let mut reachable: HashSet<ObjectId> = HashSet::new();
        let mut promised: HashSet<ObjectId> = HashSet::new();
        let mut pending = VecDeque::new();
        if need_reach {
            reachable.reserve(scan.kinds.len());
            for &(id, _) in &roots {
                let key = ObjectId::from(id);
                if reachable.insert(key) {
                    pending.push_back(key);
                }
            }
        }
        while let Some(key) = pending.pop_front() {
            let (Some(&kind), Some(links)) = (scan.kinds.get(&key), scan.links.get(&key)) else {
                continue;
            };
            for &(target, expected) in links {
                let target_key = ObjectId::from(target);
                if !reachable.insert(target_key) {
                    continue;
                }
                if absent.contains_key(&target) && promisor.contains(&key) {
                    promised.insert(target_key);
                } else if absent.contains_key(&target) {
                    report.broken.push(BrokenLink {
                        from: (kind.into(), key),
                        to: (Some(expected.into()), target_key),
                    });
                }
                pending.push_back(target_key);
            }
        }
        if options.root || options.tags {
            for &key in &reachable {
                let (Some(&kind), Some(mut links)) = (scan.kinds.get(&key), scan.links.get(&key))
                else {
                    continue;
                };
                if options.root
                    && kind == ObjectKind::Commit
                    && !links.clone().any(|&(_, kind)| kind == ObjectKind::Commit)
                    && !shallow.contains(&key.oid())
                {
                    report.roots.push(key);
                }
                if let (true, ObjectKind::Tag, Some(&(target, target_kind))) =
                    (options.tags, kind, links.next())
                {
                    report.tagged.push(TaggedObject {
                        kind: target_kind.into(),
                        target: target.into(),
                        name: scan.tag_names.get(&key).cloned().unwrap_or_default(),
                        tag: key,
                    });
                }
            }
            report.roots.sort_unstable();
            report.tagged.sort_unstable_by_key(|tagged| tagged.tag);
        }
        if options.name_objects {
            report.names = self.object_names(&storage, &scan, reflogs)?;
        }
        // As in C Git, only an absent object reachable from the selected
        // roots is missing; one named only by unreachable objects, or
        // promised by a promisor-pack object, is not.
        // A reference naming an absent object is reported against the
        // reference, as C Git's "invalid sha1 pointer".
        for (id, kind) in absent {
            let key = ObjectId::from(id);
            if !reachable.contains(&key) || promised.contains(&key) {
                continue;
            }
            match named.get(&id) {
                Some(names) => {
                    for name in names {
                        report.error(
                            2,
                            boxed(InvalidPointerError {
                                name: name.clone(),
                                id: key,
                            }),
                        );
                    }
                }
                None => report.missing(kind, id),
            }
        }
        report.missing.sort_unstable_by_key(|&(_, id)| id);
        report.missing.dedup_by_key(|&mut (_, id)| id);
        let mut dangling: Vec<_> = scan
            .kinds
            .iter()
            .filter(|(id, _)| (options.dangling || options.lost_found) && !parents.contains(id))
            .map(|(&id, &kind)| (kind, id.oid()))
            .collect();
        dangling.sort_unstable_by_key(|&(_, id)| id);
        if options.unreachable {
            let mut unreachable: Vec<_> = scan
                .kinds
                .iter()
                .filter(|(id, _)| !reachable.contains(id))
                .map(|(&id, &kind)| (kind.into(), id))
                .collect();
            unreachable.sort_unstable_by_key(|&(_, id)| id);
            report.unreachable = unreachable;
        }
        if options.lost_found {
            report.lost_found = self.write_lost_found(&storage, &mut reader, &dangling)?;
        }
        if options.dangling && !options.unreachable {
            report.dangling = dangling
                .into_iter()
                .map(|(kind, id)| (kind.into(), id.into()))
                .collect();
        }
        Ok(report)
    }

    /// Verify commit-graph files, the MIDX and every usable bitmap.
    fn fsck_auxiliary(
        &self,
        storage: &Storage<'_>,
        shallow: &BTreeSet<Oid>,
        graph_present: bool,
        commits: &DecodedCommits,
        reader: &mut ReadSession<&store::odb::ObjectDatabase>,
        report: &mut FsckReport,
    ) {
        match verify_commit_graph_cached(storage, shallow, commits, reader) {
            Ok(()) if graph_present => report.auxiliary.push("commit-graph"),
            Ok(()) => {}
            Err(Error::Store(source))
                if matches!(source.as_ref(), store::Error::Checksum("object index")) => {}
            Err(error) => report.error(16, error),
        }
        if storage
            .objects
            .lstat(b"pack/multi-pack-index")
            .is_ok_and(|meta| meta.is_some())
            || storage
                .objects
                .lstat(b"pack/multi-pack-index.d/multi-pack-index-chain")
                .is_ok_and(|meta| meta.is_some())
        {
            report.auxiliary.push("multi-pack-index");
        }
        match store::bitmap::verify_all(&storage.objects, storage.hash) {
            Ok(0) => {}
            Ok(_) => report.auxiliary.push("bitmap"),
            // The pack catalog reports index and MIDX checksum failures.
            Err(store::Error::Checksum("object index")) => {}
            Err(error) => report.error(1, boxed(AuxiliaryError("bitmap", error.into()))),
        }
    }

    /// Name reachable objects from refs, reflogs and the index. The first
    /// name wins: roots in that order, then a breadth-first walk where
    /// first parents extend `~<n>`, other parents use `^<n>` and tree
    /// entries append their path.
    fn object_names(
        &self,
        storage: &Storage<'_>,
        scan: &Scan,
        reflogs: bool,
    ) -> Result<BTreeMap<ObjectId, Vec<u8>>, Error> {
        let mut names: BTreeMap<Oid, Vec<u8>> = BTreeMap::new();
        let mut queue = VecDeque::new();
        let mut name_root = |id: Oid, name: Vec<u8>, queue: &mut VecDeque<Oid>| {
            if !ObjectId::from(id).is_null() && !names.contains_key(&id) {
                names.insert(id, name);
                queue.push_back(id);
            }
        };
        let mut references = self.inner.reference_names_and_ids().unwrap_or_default();
        references.sort_by(|a, b| a.name.cmp(&b.name));
        for reference in references {
            name_root(reference.oid, reference.name.to_vec(), &mut queue);
        }
        if let Some(head) = self.inner.head_id()? {
            name_root(head, b"HEAD".to_vec(), &mut queue);
        }
        if reflogs && storage.stack()?.is_none() {
            for (name, id) in reflog_names(&storage.git, storage.hash)? {
                name_root(id, name, &mut queue);
            }
        }
        let index = self.read_index_raw_anchored(&storage.git)?;
        for entry in index.entries {
            if entry.mode != 0o160000 && !entry.intent_to_add {
                name_root(
                    entry.id.oid(),
                    [b":".as_slice(), &entry.path].concat(),
                    &mut queue,
                );
            }
        }
        // C Git names every stored cache-tree node `:` before the walk.
        for id in index.cache_tree {
            if scan.kinds.contains_key(&id) {
                name_root(id.oid(), b":".to_vec(), &mut queue);
            }
        }
        while let Some(id) = queue.pop_front() {
            let Some(name) = names.get(&id).cloned() else {
                continue;
            };
            let key = ObjectId::from(id);
            let mut named = Vec::new();
            match scan.kinds.get(&key) {
                Some(ObjectKind::Commit) => {
                    let links = scan.links.get(&key).into_iter().flatten();
                    for &(target, kind) in links.clone() {
                        if kind == ObjectKind::Tree {
                            named.push((target, [name.as_slice(), b":"].concat()));
                        }
                    }
                    for (i, &(target, _)) in links
                        .filter(|&&(_, kind)| kind == ObjectKind::Commit)
                        .enumerate()
                    {
                        named.push((target, parent_name(&name, i)));
                    }
                }
                Some(ObjectKind::Tree) => {
                    for (entry, target, tree) in scan.entries.get(&key).into_iter().flatten() {
                        let mut path = [name.as_slice(), entry].concat();
                        if *tree {
                            path.push(b'/');
                        }
                        named.push((*target, path));
                    }
                }
                Some(ObjectKind::Tag) => {
                    for &(target, _) in scan.links.get(&key).into_iter().flatten() {
                        named.push((target, name.clone()));
                    }
                }
                _ => {}
            }
            for (target, name) in named {
                if let std::collections::btree_map::Entry::Vacant(slot) = names.entry(target) {
                    slot.insert(name);
                    queue.push_back(target);
                }
            }
        }
        Ok(names
            .into_iter()
            .map(|(id, name)| (id.into(), name))
            .collect())
    }

    /// Write dangling objects under `<git dir>/lost-found/{commit,other}`.
    /// Blobs keep their content; other objects record their object name.
    fn write_lost_found(
        &self,
        storage: &Storage<'_>,
        reader: &mut ReadSession<&store::odb::ObjectDatabase>,
        dangling: &[(ObjectKind, Oid)],
    ) -> Result<Vec<(crate::ObjectKind, ObjectId)>, Error> {
        let mut written = Vec::new();
        if dangling.is_empty() {
            return Ok(written);
        }
        let git = &storage.git;
        if git.mkdir(b"lost-found")? {
            git.sync()?;
        }
        let dir = git.sub(b"lost-found")?;
        for leaf in [b"commit".as_slice(), b"other"] {
            if dir.mkdir(leaf)? {
                dir.sync()?;
            }
        }
        for &(kind, id) in dangling {
            let leaf: &[u8] = if kind == ObjectKind::Commit {
                b"commit"
            } else {
                b"other"
            };
            let hex = ObjectId::from(id).to_string();
            let content = if kind == ObjectKind::Blob {
                reader.read(id)?.data
            } else {
                format!("{hex}\n").into_bytes()
            };
            let path = join(leaf, hex.as_bytes());
            let mut lock = LockFile::acquire_at(&dir, &path)?;
            lock.write_all(&content)?;
            lock.sync_content()?;
            failpoint("fsck.lost-found-before-publish")?;
            lock.publish_replacing_readonly()?;
            written.push((kind.into(), id.into()));
        }
        Ok(written)
    }
}

fn verify_commit_graph_cached(
    storage: &Storage<'_>,
    shallow: &BTreeSet<Oid>,
    commits: &DecodedCommits,
    reader: &mut ReadSession<&store::odb::ObjectDatabase>,
) -> Result<(), Error> {
    if !shallow.is_empty() {
        return Ok(());
    }
    let mut graphs = Vec::new();
    if let Some(raw) = read_optional(&storage.objects, GRAPH, MAX_FILE)? {
        graphs.push(decode_single(storage.hash, &raw)?);
    }
    if let Some(raw) = read_optional(&storage.objects, CHAIN, 128 * MAX_LAYERS)? {
        let ids = parse_chain(storage.hash, &raw)?;
        graphs.push(decode_chain(&storage.objects, storage.hash, &ids)?);
    }
    for graph in graphs {
        for commit in &graph.commits {
            if let Some(Ok(actual)) = commits.get(&ObjectId::from(commit.id)) {
                if actual != commit {
                    return Err(store_corrupt("commit-graph disagrees with commit object"));
                }
                continue;
            }
            let actual = super::commit_graph::decode_commit(commit.id, &reader.read(commit.id)?)?;
            if actual != *commit {
                return Err(store_corrupt("commit-graph disagrees with commit object"));
            }
        }
    }
    Ok(())
}

fn parent_name(name: &[u8], index: usize) -> Vec<u8> {
    if index > 0 {
        return [name, format!("^{}", index + 1).as_bytes()].concat();
    }
    if let Some(tilde) = name.iter().rposition(|&b| b == b'~') {
        let digits = &name[tilde + 1..];
        if !digits.is_empty()
            && digits.iter().all(u8::is_ascii_digit)
            && let Some(n) = std::str::from_utf8(digits)
                .ok()
                .and_then(|text| text.parse::<u64>().ok())
                .and_then(|n| n.checked_add(1))
        {
            return [&name[..tilde], format!("~{n}").as_bytes()].concat();
        }
    }
    if let Some(prefix) = name.strip_suffix(b"^")
        && !prefix.is_empty()
    {
        return [prefix, b"~2"].concat();
    }
    [name, b"^"].concat()
}

/// `<ref>@{<timestamp>}` names for the new value of each files reflog entry.
fn reflog_names(
    git: &Anchor,
    hash: rgit_kernel::oid::HashKind,
) -> Result<Vec<(Vec<u8>, Oid)>, Error> {
    let mut result = Vec::new();
    if git.lstat(b"logs")?.is_none() {
        return Ok(result);
    }
    let logs = git.sub(b"logs")?;
    let mut pending = vec![Vec::new()];
    while let Some(dir) = pending.pop() {
        let mut children = logs.read_dir(&dir)?;
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, kind) in children {
            if name.ends_with(b".lock") {
                continue;
            }
            let path = join(&dir, &name);
            if kind == Kind::Dir {
                pending.push(path);
                continue;
            }
            let Some(bytes) = store::read_optional(&logs, &path, MAX_METADATA)? else {
                continue;
            };
            let width = hash.byte_len() * 2;
            for line in bytes.split(|&b| b == b'\n').filter(|line| !line.is_empty()) {
                let Some(new) = line.get(width + 1..2 * width + 1) else {
                    continue;
                };
                let Ok(id) = ObjectId::from_hex(new) else {
                    continue;
                };
                let head = line.split(|&b| b == b'\t').next().unwrap_or_default();
                let Some(close) = head.iter().rposition(|&b| b == b'>') else {
                    continue;
                };
                let time = head[close + 1..]
                    .split(|&b| b == b' ')
                    .find(|field| !field.is_empty())
                    .unwrap_or_default();
                result.push(([path.as_slice(), b"@{", time, b"}"].concat(), id.oid()));
            }
        }
    }
    Ok(result)
}

/// A stored reference with an invalid name (no source) or an unreadable
/// value, named with C Git's fsck message IDs.
#[derive(Debug)]
struct RefDefectError {
    name: Vec<u8>,
    source: Option<Error>,
}

impl std::fmt::Display for RefDefectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = crate::BStr::new(&self.name);
        match &self.source {
            None => write!(f, "{name}: badRefName: invalid refname format"),
            Some(source) => write!(f, "{name}: badRefContent: {source}"),
        }
    }
}

impl std::error::Error for RefDefectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

#[derive(Debug)]
struct InvalidPointerError {
    name: Vec<u8>,
    id: ObjectId,
}

impl std::fmt::Display for InvalidPointerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: invalid sha1 pointer {}",
            crate::BStr::new(&self.name),
            self.id
        )
    }
}

impl std::error::Error for InvalidPointerError {}

#[derive(Debug)]
struct CacheTreeError(ObjectId);

impl std::fmt::Display for CacheTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: invalid sha1 pointer in cache-tree of .git/index",
            self.0
        )
    }
}

impl std::error::Error for CacheTreeError {}

#[derive(Debug)]
struct AuxiliaryError(&'static str, Error);

impl std::fmt::Display for AuxiliaryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0, self.1)
    }
}

impl std::error::Error for AuxiliaryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.1)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_names_follow_first_parent_generations() {
        assert_eq!(parent_name(b"refs/heads/main", 0), b"refs/heads/main^");
        assert_eq!(parent_name(b"refs/heads/main^", 0), b"refs/heads/main~2");
        assert_eq!(parent_name(b"refs/heads/main~2", 0), b"refs/heads/main~3");
        assert_eq!(parent_name(b"refs/heads/main~9", 0), b"refs/heads/main~10");
        assert_eq!(parent_name(b"refs/heads/main", 1), b"refs/heads/main^2");
        assert_eq!(parent_name(b"refs/heads/main^2", 0), b"refs/heads/main^2^");
        assert_eq!(parent_name(b"HEAD@{1700000000}", 0), b"HEAD@{1700000000}^");
    }

    #[test]
    fn compact_links_keep_kind_conflicts_and_charge_repeated_edges() -> Result<(), Error> {
        let mut graph = Links::default();
        let from = ObjectId::Sha1([1; 20]);
        let id = ObjectId::Sha1([2; 20]).oid();
        let blob = (id, ObjectKind::Blob);
        let tree = (id, ObjectKind::Tree);
        graph.insert(from, vec![blob, tree, blob], 3)?;
        assert_eq!(graph.targets, [blob, tree]);
        assert_eq!(graph.edges, [0, 1, 0]);
        assert!(
            graph
                .get(&from)
                .is_some_and(|links| links.copied().eq([blob, tree, blob]))
        );
        assert!(graph.insert(ObjectId::from(id), vec![blob], 3).is_err());
        assert_eq!(graph.edges.len(), 3);
        Ok(())
    }
}
