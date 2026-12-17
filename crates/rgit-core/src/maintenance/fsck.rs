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

use super::{MAX_METADATA, MAX_OBJECTS, Storage, boxed, expect_kind, loose_path};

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
    pub missing_taggers: Vec<ObjectId>,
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

// A forward reference and its eventual definition share one record.
// Preserve conflicting expectations even if the definition arrives last.
#[derive(Default)]
struct State {
    kind: Option<ObjectKind>,
    expected: u8,
    first: Option<ObjectKind>,
    referenced: bool,
    examined: bool,
    walkable: bool,
    reachable: bool,
    promised: bool,
    packed: bool,
    promisor: bool,
}

impl State {
    fn reference(&mut self, kind: Option<ObjectKind>) {
        self.referenced = true;
        if let Some(kind) = kind {
            self.expected |= 1 << kind as u8;
            self.first.get_or_insert(kind);
        }
    }

    fn check_kind(&self, report: &mut FsckReport) {
        let Some(actual) = self.kind else { return };
        if self.expected & !(1 << actual as u8) == 0 {
            return;
        }
        for kind in [
            ObjectKind::Blob,
            ObjectKind::Tree,
            ObjectKind::Commit,
            ObjectKind::Tag,
        ] {
            if self.expected & (1 << kind as u8) != 0
                && let Err(error) = expect_kind(Some(kind), actual)
            {
                report.error(2, error);
            }
        }
    }
}

#[derive(Default)]
struct Scan {
    objects: HashMap<ObjectId, State>,
    #[cfg(test)]
    references: u64,
}

impl Scan {
    fn record(&mut self, id: ObjectId) -> Result<&mut State, Error> {
        let count = self.objects.len();
        match self.objects.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                if count >= MAX_OBJECTS {
                    return Err(store::Error::Limit("fsck object count").into());
                }
                Ok(entry.insert(State::default()))
            }
        }
    }

    fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.objects.get(id)?.kind
    }

    fn reference(
        &mut self,
        id: Oid,
        kind: Option<ObjectKind>,
        queue: Option<&mut Vec<Oid>>,
    ) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.references += 1;
        }
        let state = self.record(id.into())?;
        if !state.referenced
            && !state.examined
            && let Some(queue) = queue
        {
            queue.push(id);
        }
        state.reference(kind);
        Ok(())
    }

    fn discover(&mut self, id: ObjectId, pending: &mut VecDeque<ObjectId>) -> Result<bool, Error> {
        let state = self
            .objects
            .get_mut(&id)
            .ok_or_else(|| super::changed("object links"))?;
        if state.reachable {
            return Ok(false);
        }
        state.reachable = true;
        if state.walkable {
            pending.push_back(id);
        }
        Ok(true)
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
    mut queue: Option<&mut Vec<Oid>>,
    gitmodules: &mut BTreeSet<Oid>,
    commits: &mut DecodedCommits,
    report: &mut FsckReport,
) -> Result<(), Error> {
    let key = ObjectId::from(id);
    let state = scan.record(key)?;
    state.kind = Some(object.kind);
    state.examined = true;
    if options.verbose {
        report.checked.push((object.kind.into(), key));
    }
    match object.kind {
        ObjectKind::Blob => return Ok(()),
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
                for entry in entries {
                    let kind = match entry.mode {
                        rgit_kernel::tree::TreeMode::Tree => ObjectKind::Tree,
                        rgit_kernel::tree::TreeMode::Gitlink => continue,
                        _ => ObjectKind::Blob,
                    };
                    scan.reference(entry.oid, Some(kind), queue.as_deref_mut())?;
                }
                scan.record(key)?.walkable = true;
                return Ok(());
            }
            Err(Error::Kernel(rgit_kernel::KernelError::InvalidTreeMode)) => {
                report.tree_modes.push((key, TreeModeProblem::Malformed));
                if !options.connectivity_only {
                    report.status |= 1;
                }
                return Ok(());
            }
            Err(err) => {
                report.error(1, object_error(id, err));
                return Ok(());
            }
        },
        ObjectKind::Commit => {
            if options.strict || retain_commit {
                match log_show::Commit::parse(&object.data, hash) {
                    Ok(commit) => {
                        // Wide octopus commits are reloaded on demand by
                        // verify_commit_graph_cached instead of caching every parent.
                        if retain_commit && commit.parents.len() <= 16 {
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
                            scan.reference(
                                commit.tree.oid(),
                                Some(ObjectKind::Tree),
                                queue.as_deref_mut(),
                            )?;
                            if !shallow.contains(&id) {
                                for parent in commit.parents {
                                    scan.reference(
                                        parent.oid(),
                                        Some(ObjectKind::Commit),
                                        queue.as_deref_mut(),
                                    )?;
                                }
                            }
                            scan.record(key)?.walkable = true;
                            return Ok(());
                        }
                    }
                    Err(error) => {
                        if options.strict {
                            report.error(1, object_error(id, error));
                        }
                    }
                }
            }
        }
        ObjectKind::Tag => {
            if options.strict
                && let Err(error) = log_show::split_message(&object.data)
            {
                report.error(1, object_error(id, error));
            }
        }
    }
    match object_links(hash, object) {
        Ok(links) => {
            if options.strict
                && object.kind == ObjectKind::Tag
                && object
                    .data
                    .split(|&b| b == b'\n')
                    .nth(3)
                    .is_none_or(|line| !line.starts_with(b"tagger "))
            {
                report.missing_taggers.push(key);
            }
            for (target, kind) in links {
                if kind != ObjectKind::Commit
                    || object.kind != ObjectKind::Commit
                    || !shallow.contains(&id)
                {
                    scan.reference(target, Some(kind), queue.as_deref_mut())?;
                }
            }
            scan.record(key)?.walkable = true;
        }
        Err(error) => report.error(1, object_error(id, boxed(error))),
    }
    Ok(())
}

// Only successfully parsed, non-blob objects are reloaded. Keep the
// original tree order and shallow cut when reconstructing outgoing links.
fn reload_links(
    reader: &mut ReadSession<&store::odb::ObjectDatabase>,
    id: Oid,
    shallow: &BTreeSet<Oid>,
) -> Result<(Object, Vec<(Oid, ObjectKind)>), Error> {
    let object = reader.read(id)?;
    let mut links = object_links(id.kind(), &object).map_err(boxed)?;
    if object.kind == ObjectKind::Commit && shallow.contains(&id) {
        links.retain(|&(_, kind)| kind != ObjectKind::Commit);
    }
    Ok((object, links))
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
        let packs = match reader.fsck_inventory(verify_packs, !options.verbose, |id, object| {
            let key = ObjectId::from(id);
            // Loose objects shadow packed copies; leave them for the main walk.
            if loose.contains_key(&id) || pack_scan.kind(&key).is_some() {
                return Ok(());
            }
            inspect_object(
                id,
                object,
                storage.hash,
                options,
                &shallow,
                retain_commits,
                &mut pack_scan,
                None,
                &mut pack_gitmodules,
                &mut pack_commits,
                &mut pack_report,
            )
        }) {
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
            // Parallel visitors finish out of order. Emit historical tag
            // and mode warnings in physical pack order.
            let mut positions = HashMap::new();
            for &id in pack_report
                .missing_taggers
                .iter()
                .chain(pack_report.tree_modes.iter().map(|(id, _)| id))
            {
                for (pack, index) in packs.values().enumerate() {
                    if let Some(offset) = index.offset(id.oid())? {
                        positions.insert(id, (pack, offset));
                        break;
                    }
                }
            }
            pack_report
                .tree_modes
                .sort_by_key(|(id, _)| positions.get(id));
            pack_report
                .missing_taggers
                .sort_by_key(|id| positions.get(id));
            report.missing_taggers.extend(pack_report.missing_taggers);
            report.tree_modes.extend(pack_report.tree_modes);
            report.gitmodules.extend(pack_report.gitmodules);
            report.checked.extend(pack_report.checked);
        }
        // Objects in a pack with a `.promisor` marker came from a promisor
        // remote; the objects they name may be absent by design.
        for (name, index) in &packs {
            let promisor = if let Some(stem) = name.strip_suffix(b".idx") {
                storage
                    .objects
                    .lstat(&[b"pack/".as_slice(), stem, b".promisor"].concat())?
                    .is_some()
            } else {
                false
            };
            if promisor || !pre_scanned {
                for row in index.rows() {
                    let state = pack_scan.record(row?.0.into())?;
                    state.packed = true;
                    state.promisor |= promisor;
                }
            }
        }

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
            let known = loose.contains_key(&id.oid())
                || pack_scan
                    .objects
                    .get(&id)
                    .is_some_and(|state| state.packed || state.kind.is_some());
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

        let mut scan = pack_scan;
        let mut absent = BTreeSet::new();
        let mut broken: HashSet<ObjectId> = HashSet::new();
        let mut gitmodules = pack_gitmodules;
        // Defer enqueuing forward references until all physical pack
        // copies have been verified. Most placeholders are now resolved.
        let mut queue: Vec<_> = scan
            .objects
            .iter()
            .filter(|(_, state)| !state.examined)
            .map(|(id, _)| id.oid())
            .collect();
        for &(id, kind) in &roots {
            scan.reference(id, kind, Some(&mut queue))?;
        }
        let mut inventory = loose.keys().copied();
        let mut dummy_commits = DecodedCommits::new();
        while let Some(id) = queue.pop().or_else(|| inventory.next()) {
            let key = ObjectId::from(id);
            let state = scan.record(key)?;
            if state.examined {
                continue;
            }
            state.examined = true;
            let expected = state.first;
            if options.connectivity_only
                && expected == Some(ObjectKind::Blob)
                && (loose
                    .get(&id)
                    .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }))
                    || state.packed)
            {
                state.kind = Some(ObjectKind::Blob);
                continue;
            }
            let loaded = if loose
                .get(&id)
                .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }))
            {
                store::loose::inspect(&storage.objects, &loose_path(id), id)
            } else {
                reader.read(id)
            };
            let object = match loaded {
                Ok(object) => object,
                Err(store::Error::MissingObject(_)) => {
                    absent.insert(id);
                    continue;
                }
                Err(error) => {
                    // If the catalog already reported this index checksum,
                    // keep its storage bit and avoid a second diagnostic per ref.
                    if !matches!(error, store::Error::Checksum("object index")) {
                        let bit = if loose.contains_key(&id) || !state.referenced {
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
            inspect_object(
                id,
                &object,
                storage.hash,
                options,
                &shallow,
                false,
                &mut scan,
                Some(&mut queue),
                &mut gitmodules,
                &mut dummy_commits,
                &mut report,
            )?;
        }
        for state in scan.objects.values() {
            state.check_kind(&mut report);
        }
        for id in gitmodules {
            match scan.kind(&ObjectId::from(id)) {
                Some(ObjectKind::Blob) => {
                    if let Ok(object) = reader.read(id) {
                        for problem in super::gitmodules::check_blob(&object.data) {
                            report.gitmodules(ObjectKind::Blob, id, problem);
                        }
                    }
                }
                Some(kind) => report.gitmodules(kind, id, super::gitmodules::non_blob()),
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
        let mut pending = VecDeque::new();
        if need_reach {
            for &(id, _) in &roots {
                scan.discover(id.into(), &mut pending)?;
            }
        }
        while let Some(key) = pending.pop_front() {
            let (object, links) = reload_links(&mut reader, key.oid(), &shallow)?;
            let kind = object.kind;
            if options.root
                && kind == ObjectKind::Commit
                && !links.iter().any(|&(_, kind)| kind == ObjectKind::Commit)
                && !shallow.contains(&key.oid())
            {
                report.roots.push(key);
            }
            if options.tags
                && kind == ObjectKind::Tag
                && let Some(&(target, target_kind)) = links.first()
            {
                let name = object
                    .data
                    .split(|&b| b == b'\n')
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| line.strip_prefix(b"tag "))
                    .unwrap_or_default()
                    .to_vec();
                report.tagged.push(TaggedObject {
                    kind: target_kind.into(),
                    target: target.into(),
                    name,
                    tag: key,
                });
            }
            for (target, expected) in links {
                let target_key = ObjectId::from(target);
                if !scan.discover(target_key, &mut pending)? || !absent.contains(&target) {
                    continue;
                }
                if scan.objects[&key].promisor {
                    scan.record(target_key)?.promised = true;
                } else {
                    report.broken.push(BrokenLink {
                        from: (kind.into(), key),
                        to: (Some(expected.into()), target_key),
                    });
                }
            }
        }
        if options.root || options.tags {
            report.roots.sort_unstable();
            report.tagged.sort_unstable_by_key(|tagged| tagged.tag);
        }
        if options.name_objects {
            report.names = self.object_names(&storage, &scan, reflogs, &mut reader, &shallow)?;
        }
        // As in C Git, only an absent object reachable from the selected
        // roots is missing; one named only by unreachable objects, or
        // promised by a promisor-pack object, is not.
        // A reference naming an absent object is reported against the
        // reference, as C Git's "invalid sha1 pointer".
        for id in absent {
            let key = ObjectId::from(id);
            let state = &scan.objects[&key];
            if !state.reachable || state.promised {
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
                None => report.missing(state.first, id),
            }
        }
        report.missing.sort_unstable_by_key(|&(_, id)| id);
        report.missing.dedup_by_key(|&mut (_, id)| id);
        let mut dangling: Vec<_> = scan
            .objects
            .iter()
            .filter(|(_, state)| (options.dangling || options.lost_found) && !state.referenced)
            .filter_map(|(&id, state)| Some((state.kind?, id.oid())))
            .collect();
        dangling.sort_unstable_by_key(|&(_, id)| id);
        if options.unreachable {
            let mut unreachable: Vec<_> = scan
                .objects
                .iter()
                .filter(|(_, state)| !state.reachable)
                .filter_map(|(&id, state)| Some((state.kind?.into(), id)))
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
        reader: &mut ReadSession<&store::odb::ObjectDatabase>,
        shallow: &BTreeSet<Oid>,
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
            if scan.kind(&id).is_some() {
                name_root(id.oid(), b":".to_vec(), &mut queue);
            }
        }
        while let Some(id) = queue.pop_front() {
            let Some(name) = names.get(&id).cloned() else {
                continue;
            };
            let key = ObjectId::from(id);
            if !scan.objects.get(&key).is_some_and(|state| state.walkable) {
                continue;
            }
            let mut discover = |target, path| {
                if let std::collections::btree_map::Entry::Vacant(slot) = names.entry(target) {
                    slot.insert(path);
                    queue.push_back(target);
                }
            };
            match scan.kind(&key) {
                Some(ObjectKind::Commit) => {
                    let (_, links) = reload_links(reader, id, shallow)?;
                    let mut parent = 0;
                    for (target, kind) in links {
                        if kind == ObjectKind::Tree {
                            discover(target, [name.as_slice(), b":"].concat());
                        } else {
                            discover(target, parent_name(&name, parent));
                            parent += 1;
                        }
                    }
                }
                Some(ObjectKind::Tree) => {
                    let object = reader.read(id)?;
                    for entry in
                        crate::inspection::decode_tree_entries(&object.data, storage.hash, None)?
                    {
                        if entry.mode == rgit_kernel::tree::TreeMode::Gitlink {
                            continue;
                        }
                        let mut path = [name.as_slice(), entry.name].concat();
                        if entry.mode == rgit_kernel::tree::TreeMode::Tree {
                            path.push(b'/');
                        }
                        discover(entry.oid, path);
                    }
                }
                Some(ObjectKind::Tag) => {
                    for (target, _) in reload_links(reader, id, shallow)?.1 {
                        discover(target, name.clone());
                    }
                }
                _ => {}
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
    fn forward_references_keep_kind_conflicts_and_schedule_once() -> Result<(), Error> {
        for forward in [true, false] {
            let mut scan = Scan::default();
            let id = ObjectId::Sha1([2; 20]);
            let mut queue = Vec::new();
            if !forward {
                let state = scan.record(id)?;
                state.kind = Some(ObjectKind::Blob);
                state.examined = true;
            }
            for kind in [ObjectKind::Blob, ObjectKind::Tree, ObjectKind::Blob] {
                scan.reference(id.oid(), Some(kind), Some(&mut queue))?;
            }
            assert_eq!(queue.len(), usize::from(forward));
            let state = scan.record(id)?;
            state.kind = Some(ObjectKind::Blob);
            let mut report = FsckReport::default();
            state.check_kind(&mut report);
            assert_eq!((report.status, report.errors.len()), (2, 1));
            assert!(state.referenced);
            assert_eq!(scan.objects.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn full_fsck_streams_loose_and_packed_blobs() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let repo = crate::write::init(temp.path(), &Default::default())?;
        let data = vec![7; 2 * 1024 * 1024];
        let id = repo.write_blob(&data)?;
        for packed in [false, true] {
            if packed {
                let output = std::process::Command::new("git")
                    .current_dir(temp.path())
                    .args(["update-ref", "refs/tags/blob", &id.to_string()])
                    .output()?;
                assert!(output.status.success());
                assert!(
                    std::process::Command::new("git")
                        .current_dir(temp.path())
                        .args(["repack", "-ad"])
                        .status()?
                        .success()
                );
                assert!(
                    !temp
                        .path()
                        .join(".git/objects")
                        .join(String::from_utf8_lossy(&loose_path(id.oid())).as_ref())
                        .exists()
                );
            }
            store::reset_hotpath_counters();
            let report = repo.fsck(FsckOptions {
                strict: true,
                ..Default::default()
            })?;
            assert_eq!(report.status, 0);
            assert_eq!(store::hotpath_counters().streamed_blob_bytes, data.len());
        }
        Ok(())
    }

    fn fanout(trees: usize, width: usize) -> Result<(u64, usize), Error> {
        let mut scan = Scan::default();
        let mut queue = Vec::new();
        let mut report = FsckReport::default();
        let mut tree = Object {
            kind: ObjectKind::Tree,
            data: Vec::new(),
        };
        for i in 0..width {
            tree.data
                .extend_from_slice(format!("100644 row-{i:06}\0").as_bytes());
            tree.data.extend_from_slice(&[42; 20]);
        }
        for i in 0..trees {
            let mut id = [0; 20];
            id[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
            inspect_object(
                Oid::Sha1(id),
                &tree,
                rgit_kernel::oid::HashKind::Sha1,
                FsckOptions {
                    strict: true,
                    ..Default::default()
                },
                &BTreeSet::new(),
                false,
                &mut scan,
                Some(&mut queue),
                &mut BTreeSet::new(),
                &mut DecodedCommits::new(),
                &mut report,
            )?;
        }
        assert_eq!(report.status, 0);
        assert_eq!(scan.objects.len(), trees + 1);
        assert_eq!(queue, [Oid::Sha1([42; 20])]);
        let mut pending = VecDeque::new();
        for id in scan.objects.keys().copied().collect::<Vec<_>>() {
            assert!(scan.discover(id, &mut pending)?);
            assert!(!scan.discover(id, &mut pending)?);
        }
        assert_eq!(pending.len(), trees);
        Ok((scan.references, scan.objects.capacity()))
    }

    #[test]
    fn repeated_tree_rows_scale_work_but_not_registry_storage() -> Result<(), Error> {
        let (small, capacity) = fanout(64, 10)?;
        assert_eq!(small, 640);
        for scale in [2, 4, 10, 100] {
            let (work, slots) = fanout(64, 10 * scale)?;
            assert_eq!(work, small * scale as u64);
            assert_eq!(slots, capacity);
        }
        Ok(())
    }

    #[test]
    #[ignore = "release scale probe, enumerates over 256 million tree entries"]
    fn strict_scan_crosses_former_pack_link_limit() -> Result<(), Error> {
        assert_eq!(fanout(4096, 65536)?.0, 268_435_456);
        Ok(())
    }
}
