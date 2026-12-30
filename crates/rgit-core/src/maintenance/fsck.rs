mod registry;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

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
    transport::{object_links, quarantine::FsckSeverity},
    write::{LockFile, failpoint},
};

use registry::{Registry, State};

use super::{MAX_METADATA, Storage, boxed, expect_kind, loose_path};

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
    /// Invalid dates in commit identities, checked against the original bytes.
    pub commit_dates: Vec<CommitDateProblem>,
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

    /// Whether inspecting objects found nothing wrong.
    fn is_empty(&self) -> bool {
        self.status == 0
            && self.errors.is_empty()
            && self.missing_taggers.is_empty()
            && self.tree_modes.is_empty()
            && self.commit_dates.is_empty()
            && self.gitmodules.is_empty()
    }

    /// Add what inspecting other objects found.
    fn append(&mut self, other: Self) {
        self.status |= other.status;
        self.errors.extend(other.errors);
        self.checked.extend(other.checked);
        self.missing_taggers.extend(other.missing_taggers);
        self.tree_modes.extend(other.tree_modes);
        self.commit_dates.extend(other.commit_dates);
        self.gitmodules.extend(other.gitmodules);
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

fn check_kind(state: State, report: &mut FsckReport) {
    for (expected, actual) in state.conflicts() {
        if let Err(error) = expect_kind(Some(expected), actual) {
            report.error(2, error);
        }
    }
}

/// Mark an object reachable and queue it if it has links to follow.
fn discover(scan: &Registry, id: Oid, pending: &mut VecDeque<Oid>) -> Result<bool, Error> {
    let old = scan.set(id, State::REACHABLE)?;
    if old == State::default() {
        return Err(super::changed("object links"));
    }
    if old.has(State::REACHABLE) {
        return Ok(false);
    }
    if old.has(State::WALKABLE) {
        pending.push_back(id);
    }
    Ok(true)
}

/// Record a reference and queue its target the first time it is named.
fn reference(
    scan: &Registry,
    id: Oid,
    kind: Option<ObjectKind>,
    from: Option<ObjectId>,
    queue: Option<&mut Vec<Oid>>,
) -> Result<(), Error> {
    let old = scan.reference(id, kind, from)?;
    if !old.has(State::REFERENCED)
        && !old.has(State::EXAMINED)
        && let Some(queue) = queue
    {
        queue.push(id);
    }
    Ok(())
}

fn hold<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panicking worker fails the whole scan, so nothing reads this later.
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug)]
pub enum TreeModeProblem {
    ZeroPadded { strict: bool },
    BadFilemode,
    Malformed,
}

/// Decode a tree that the scan already accepted, whatever its modes.
fn tree_rows(
    data: &[u8],
    hash: rgit_kernel::oid::HashKind,
) -> Result<Vec<rgit_kernel::tree::TreeEntry<'_>>, Error> {
    let mut audit = rgit_kernel::tree::ModeAudit::default();
    crate::inspection::decode_tree_entries(data, hash, Some(&mut audit))
}

/// The kind a tree entry must name, or none for a submodule commit.
fn linked_kind(mode: rgit_kernel::tree::TreeMode) -> Option<ObjectKind> {
    match mode {
        rgit_kernel::tree::TreeMode::Tree => Some(ObjectKind::Tree),
        rgit_kernel::tree::TreeMode::Gitlink => None,
        _ => Some(ObjectKind::Blob),
    }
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

/// One named fsck finding for a commit identity.
#[derive(Clone, Copy, Debug)]
pub struct CommitDateProblem {
    pub commit: ObjectId,
    pub error: bool,
    pub message_id: &'static str,
    pub detail: &'static str,
}

#[derive(Clone, Copy)]
struct DateChecks {
    bad_date: FsckSeverity,
    bad_timezone: FsckSeverity,
}

impl DateChecks {
    fn configured(repo: &Repository) -> Result<Self, Error> {
        let severity = |key| match repo.config_cow(key).as_deref() {
            None => Ok(FsckSeverity::Error),
            Some(value) => FsckSeverity::parse(value).ok_or_else(|| {
                Error::Other(
                    format!(
                        "Unknown fsck message type: '{}'",
                        String::from_utf8_lossy(value)
                    )
                    .into(),
                )
            }),
        };
        Ok(Self {
            bad_date: severity("fsck.badDate")?,
            bad_timezone: severity("fsck.badTimezone")?,
        })
    }

    /// Inspect the original bytes even when normal history reads can recover
    /// the timestamp. Git stops at the first error but reports both warnings.
    fn inspect(self, id: Oid, data: &[u8], report: &mut FsckReport) {
        let lines = data
            .split(|&b| b == b'\n')
            .take_while(|line| !line.is_empty());
        for line in lines {
            let Some(identity) = line
                .strip_prefix(b"author ")
                .or_else(|| line.strip_prefix(b"committer "))
            else {
                continue;
            };
            let (severity, message_id, detail) = match log_show::date_problem(identity) {
                None => continue,
                Some(log_show::DateProblem::Zone) => {
                    (self.bad_timezone, "badTimezone", "bad time zone")
                }
                Some(log_show::DateProblem::Date) => (self.bad_date, "badDate", "bad date"),
            };
            if severity == FsckSeverity::Ignore {
                continue;
            }
            let error = severity == FsckSeverity::Error;
            report.commit_dates.push(CommitDateProblem {
                commit: id.into(),
                error,
                message_id,
                detail,
            });
            if error {
                report.status |= 1;
                break;
            }
        }
    }
}

/// What one pass over the objects collects. Workers share it. The registry
/// takes the traffic; the locks guard values few objects contribute to.
struct Inspector<'a> {
    hash: rgit_kernel::oid::HashKind,
    options: FsckOptions,
    shallow: &'a BTreeSet<Oid>,
    retain_commits: bool,
    dates: DateChecks,
    scan: Registry,
    gitmodules: Mutex<BTreeSet<Oid>>,
    commits: Mutex<DecodedCommits>,
    findings: Mutex<Vec<(Oid, FsckReport)>>,
    /// Packed objects in scan order, with `verbose`.
    checked: Mutex<Vec<(crate::ObjectKind, ObjectId)>>,
}

impl<'a> Inspector<'a> {
    fn new(
        hash: rgit_kernel::oid::HashKind,
        options: FsckOptions,
        shallow: &'a BTreeSet<Oid>,
        retain_commits: bool,
        dates: DateChecks,
        scan: Registry,
    ) -> Self {
        Self {
            hash,
            options,
            shallow,
            retain_commits,
            dates,
            scan,
            gitmodules: Mutex::default(),
            commits: Mutex::default(),
            findings: Mutex::default(),
            checked: Mutex::default(),
        }
    }

    /// Inspect the first physical copy of an object that no loose copy
    /// shadows. Its findings wait for [`Self::packed_findings`].
    fn visit_packed(&self, id: Oid, object: &Object) -> Result<(), Error> {
        if !self.scan.claim(id)? {
            return Ok(());
        }
        let mut report = FsckReport::default();
        self.inspect(id, object, None, &mut report)?;
        if self.options.verbose {
            // One thread scans, so these arrive in pack order.
            hold(&self.checked).append(&mut report.checked);
        }
        if !report.is_empty() {
            hold(&self.findings).push((id, report));
        }
        Ok(())
    }

    /// Workers finish out of order. Report in physical pack order.
    fn packed_findings(
        &self,
        packs: &store::odb::FsckIndexes,
        report: &mut FsckReport,
    ) -> Result<(), Error> {
        report.checked.append(&mut hold(&self.checked));
        let mut findings = Vec::new();
        for (id, found) in std::mem::take(&mut *hold(&self.findings)) {
            let mut position = None;
            for (pack, index) in packs.values().enumerate() {
                if let Some(offset) = index.offset(id)? {
                    position = Some((pack, offset));
                    break;
                }
            }
            findings.push((position, id, found));
        }
        findings.sort_by_key(|&(position, id, _)| (position, id));
        for (_, _, found) in findings {
            report.append(found);
        }
        Ok(())
    }

    fn inspect(
        &self,
        id: Oid,
        object: &Object,
        mut queue: Option<&mut Vec<Oid>>,
        report: &mut FsckReport,
    ) -> Result<(), Error> {
        let (hash, options, scan) = (self.hash, self.options, &self.scan);
        let key = ObjectId::from(id);
        scan.decoded(id, object.kind)?;
        if options.verbose {
            report.checked.push((object.kind.into(), key));
        }
        let mut link =
            |target, kind| reference(scan, target, Some(kind), Some(key), queue.as_deref_mut());
        if !options.connectivity_only && matches!(object.kind, ObjectKind::Commit | ObjectKind::Tag)
        {
            if let Err(error) = check_header(&object.data) {
                report.error(1, object_error(id, error));
            } else if object.kind == ObjectKind::Commit {
                self.dates.inspect(id, &object.data, report);
            }
        }
        match object.kind {
            ObjectKind::Blob => return Ok(()),
            ObjectKind::Tree => match inspect_tree(key, &object.data, hash, options, report) {
                Ok(entries) => {
                    for entry in entries {
                        if !options.connectivity_only
                            && super::gitmodules::is_gitmodules(entry.name)
                        {
                            if entry.mode == rgit_kernel::tree::TreeMode::Symlink {
                                let problem = super::gitmodules::symlink();
                                report.gitmodules(ObjectKind::Tree, id, problem);
                            } else {
                                hold(&self.gitmodules).insert(entry.oid);
                            }
                        }
                        if let Some(kind) = linked_kind(entry.mode) {
                            link(entry.oid, kind)?;
                        }
                    }
                    scan.set(id, State::WALKABLE)?;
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
            ObjectKind::Commit if options.strict || self.retain_commits => {
                match log_show::Commit::parse(&terminated(&object.data), hash) {
                    Ok(commit) => {
                        // Wide octopus commits are reloaded on demand by
                        // verify_commit_graph_cached instead of caching every parent.
                        if self.retain_commits && commit.parents.len() <= 16 {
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
                            hold(&self.commits).insert(key, converted);
                        }
                        // Confirm strict LF termination on the `tree ` line to
                        // match `object_links`'s exact wire-ID header rules.
                        let tree_lf = object.data.starts_with(b"tree ")
                            && object.data.get(5 + hash.byte_len() * 2) == Some(&b'\n');
                        if tree_lf {
                            link(commit.tree.oid(), ObjectKind::Tree)?;
                            if !self.shallow.contains(&id) {
                                for parent in commit.parents {
                                    link(parent.oid(), ObjectKind::Commit)?;
                                }
                            }
                            scan.set(id, State::WALKABLE)?;
                            return Ok(());
                        }
                    }
                    // An unterminated header is already reported.
                    Err(error) if options.strict && check_header(&object.data).is_ok() => {
                        report.error(1, object_error(id, error));
                    }
                    Err(_) => {}
                }
            }
            ObjectKind::Commit | ObjectKind::Tag => {}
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
                        || !self.shallow.contains(&id)
                    {
                        link(target, kind)?;
                    }
                }
                scan.set(id, State::WALKABLE)?;
            }
            Err(error) => report.error(1, object_error(id, boxed(error))),
        }
        Ok(())
    }

    /// Verify regular loose objects with a few workers and report in name
    /// order. `broken` receives the objects that could not be read.
    fn scan_loose(
        &self,
        objects: &Anchor,
        ids: &[Oid],
        report: &mut FsckReport,
        broken: &mut HashSet<ObjectId>,
    ) -> Result<(), Error> {
        const BATCH: usize = 64;
        #[derive(Default)]
        struct Found {
            batch: usize,
            report: FsckReport,
            broken: Vec<ObjectId>,
        }
        let next = AtomicUsize::new(0);
        let batches = ids.len().div_ceil(BATCH);
        let work = || {
            let mut results = Vec::new();
            loop {
                let batch = next.fetch_add(1, Relaxed);
                if batch >= batches {
                    break;
                }
                let mut found = Found {
                    batch,
                    ..Default::default()
                };
                for &id in ids.iter().skip(batch * BATCH).take(BATCH) {
                    match store::loose::inspect(objects, &loose_path(id), id) {
                        Ok(object) => self
                            .inspect(id, &object, None, &mut found.report)
                            .inspect_err(|_| next.store(batches, Relaxed))?,
                        // The queue looks for another copy, as it does for
                        // an object that was never loose.
                        Err(store::Error::MissingObject(_)) => {}
                        Err(error) => {
                            self.scan.set(id, State::EXAMINED)?;
                            found.report.error(1, object_error(id, error.into()));
                            found.broken.push(id.into());
                        }
                    }
                }
                results.push(found);
            }
            Ok::<_, Error>((results, store::hotpath_counters()))
        };
        let workers = if self.options.verbose {
            1
        } else {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(12))
        };
        // The calling thread drains the same queue as its helpers.
        let mut results = std::thread::scope(|scope| {
            let helpers: Vec<_> = (1..workers.min(batches))
                .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
                .collect();
            let (mut results, _) = work()?;
            for helper in helpers {
                let (found, counters) = helper
                    .join()
                    .map_err(|_| store_corrupt("loose object worker failed"))??;
                results.extend(found);
                store::add_scan_work(&counters);
            }
            Ok::<_, Error>(results)
        })?;
        results.sort_unstable_by_key(|found| found.batch);
        for found in results {
            report.append(found.report);
            broken.extend(found.broken);
        }
        Ok(())
    }
}

/// C Git accepts a commit or tag that ends after its headers without the
/// blank line, provided the last header is terminated.
fn check_header(data: &[u8]) -> Result<(), Error> {
    for (offset, &byte) in data.iter().enumerate() {
        if byte == 0 {
            return Err(boxed(HeaderError(Some(offset))));
        }
        if byte == b'\n' && data.get(offset + 1) == Some(&b'\n') {
            return Ok(());
        }
    }
    if data.ends_with(b"\n") {
        return Ok(());
    }
    Err(boxed(HeaderError(None)))
}

/// The body with the separator that a header-only commit omits.
fn terminated(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if data.ends_with(b"\n") && log_show::split_message(data).is_err() {
        [data, b"\n"].concat().into()
    } else {
        data.into()
    }
}

// Only successfully parsed, non-blob objects are reloaded. Keep the
// original tree order and shallow cut when reconstructing outgoing links.
fn reload_links(
    reader: &mut ReadSession<&store::odb::ObjectDatabase>,
    id: Oid,
    shallow: &BTreeSet<Oid>,
) -> Result<(Object, Vec<(Oid, ObjectKind)>), Error> {
    let object = reader.read(id)?;
    let mut links = if object.kind == ObjectKind::Tree {
        // Accept the historic modes that the scan reported but could read.
        tree_rows(&object.data, id.kind())?
            .into_iter()
            .filter_map(|entry| Some((entry.oid, linked_kind(entry.mode)?)))
            .collect()
    } else {
        object_links(id.kind(), &object).map_err(boxed)?
    };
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
        let dates = DateChecks::configured(self)?;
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
        let inspector = |packs: &store::odb::FsckIndexes| {
            let scan = Registry::new(storage.hash, packs.values(), loose.keys().copied())?;
            Ok::<_, Error>(Inspector::new(
                storage.hash,
                options,
                &shallow,
                retain_commits,
                dates,
                scan,
            ))
        };
        let scanned = reader.fsck_inventory(
            verify_packs,
            !options.verbose,
            inspector,
            Inspector::visit_packed,
        );
        let (packs, mut inspector) = match scanned {
            Ok(scanned) => scanned,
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
                // The catalog may already contain the affected pack. Still
                // check the refs, loose objects and independent metadata.
                let packs = store::odb::FsckIndexes::new();
                let inspector = inspector(&packs)?;
                (packs, inspector)
            }
        };
        if inventory_complete && !options.connectivity_only {
            reader.verify_reverse_indexes(|error| report.error(1, error.into()));
            reader.verify_mtimes_files(|error| report.error(1, error.into()));
        }
        inspector.packed_findings(&packs, &mut report)?;
        // Objects in a pack with a `.promisor` marker came from a promisor
        // remote; the objects they name may be absent by design.
        for (name, index) in &packs {
            if let Some(stem) = name.strip_suffix(b".idx")
                && storage
                    .objects
                    .lstat(&[b"pack/".as_slice(), stem, b".promisor"].concat())?
                    .is_some()
            {
                inspector.scan.mark_pack(index, State::PROMISOR)?;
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
            let state = inspector.scan.get(id.oid());
            let known = state.has(State::LOOSE) || state.has(State::PACKED);
            if known || !inventory_complete {
                roots.push((id.oid(), Some(ObjectKind::Tree)));
            } else {
                report.error(8, boxed(CacheTreeError(id)));
            }
        }
        if let Err(error) = storage.log_and_linked_roots(&mut roots, reflogs) {
            report.error(8, error);
        }
        let commits = std::mem::take(&mut *hold(&inspector.commits));
        if !options.connectivity_only {
            self.fsck_auxiliary(
                &storage,
                &shallow,
                graph_present,
                &commits,
                &mut reader,
                &mut report,
            );
        }
        drop(commits);
        inspector.retain_commits = false;

        let scan = &inspector.scan;
        let mut absent = BTreeSet::new();
        let mut broken: HashSet<ObjectId> = HashSet::new();
        // Connectivity checks can skip the payload of a loose blob.
        if !options.connectivity_only {
            let files: Vec<_> = loose
                .iter()
                .filter(|(_, meta)| matches!(meta.kind, Kind::File { .. }))
                .map(|(&id, _)| id)
                .collect();
            inspector.scan_loose(&storage.objects, &files, &mut report, &mut broken)?;
        }
        // Defer enqueuing forward references until all physical copies
        // have been verified. Most placeholders are now resolved.
        let mut queue: Vec<_> = scan
            .select(|state| !state.has(State::EXAMINED))?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        for &(id, kind) in &roots {
            reference(scan, id, kind, None, Some(&mut queue))?;
        }
        while let Some(id) = queue.pop() {
            let state = scan.set(id, State::EXAMINED)?;
            if state.has(State::EXAMINED) {
                continue;
            }
            let key = ObjectId::from(id);
            let loose_file = loose
                .get(&id)
                .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }));
            if options.connectivity_only
                && state.first() == Some(ObjectKind::Blob)
                && (loose_file || state.has(State::PACKED))
            {
                scan.decoded(id, ObjectKind::Blob)?;
                continue;
            }
            let loaded = if loose_file {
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
                        let bit = if state.has(State::LOOSE) || !state.has(State::REFERENCED) {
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
            inspector.inspect(id, &object, Some(&mut queue), &mut report)?;
        }
        for (_, state) in scan.select(|state| state.conflicts().next().is_some())? {
            check_kind(state, &mut report);
        }
        let gitmodules = std::mem::take(&mut *hold(&inspector.gitmodules));
        for id in gitmodules {
            match scan.get(id).kind() {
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
        // Compute the transitive closure of objects promised by `.promisor`
        // packs before checking peeled refs or reachability: a lazily-fetched
        // loose tree (e.g. in a `--filter=tree:0` clone) whose ancestor lives
        // in a `.promisor` pack may legitimately reference absent subtrees or
        // blobs, while a non-promised local object referencing an unrelated
        // absent object must still fail fsck.
        if !absent.is_empty() {
            let mut promisor_pending = VecDeque::new();
            for (id, state) in scan.select(|state| state.has(State::PROMISOR))? {
                if !scan.set(id, State::PROMISED)?.has(State::PROMISED)
                    && state.has(State::WALKABLE)
                {
                    promisor_pending.push_back(id);
                }
            }
            while let Some(id) = promisor_pending.pop_front() {
                let (_, links) = reload_links(&mut reader, id, &shallow)?;
                for (target, _) in links {
                    let old = scan.set(target, State::PROMISED)?;
                    if !old.has(State::PROMISED) && old.has(State::WALKABLE) {
                        promisor_pending.push_back(target);
                    }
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
                        Err(store::Error::MissingObject(oid)) => {
                            if !scan.get(oid).has(State::PROMISED) {
                                report.missing(None, oid);
                            }
                        }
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
                discover(scan, id, &mut pending)?;
            }
        }
        while let Some(id) = pending.pop_front() {
            let key = ObjectId::from(id);
            let (object, links) = reload_links(&mut reader, id, &shallow)?;
            let kind = object.kind;
            if options.root
                && kind == ObjectKind::Commit
                && !links.iter().any(|&(_, kind)| kind == ObjectKind::Commit)
                && !shallow.contains(&id)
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
                if !discover(scan, target, &mut pending)? || !absent.contains(&target) {
                    continue;
                }
                if !scan.get(target).has(State::PROMISED) {
                    report.broken.push(BrokenLink {
                        from: (kind.into(), key),
                        to: (Some(expected.into()), target.into()),
                    });
                }
            }
        }
        if options.root || options.tags {
            report.roots.sort_unstable();
            report.tagged.sort_unstable_by_key(|tagged| tagged.tag);
        }
        if options.name_objects {
            report.names = self.object_names(&storage, scan, reflogs, &mut reader, &shallow)?;
        }
        // As in C Git, only an absent object reachable from the selected
        // roots is missing; one named only by unreachable objects, or
        // promised by a promisor-pack object, is not.
        // A reference naming an absent object is reported against the
        // reference, as C Git's "invalid sha1 pointer".
        for id in absent {
            let key = ObjectId::from(id);
            let state = scan.get(id);
            if !state.has(State::REACHABLE) || state.has(State::PROMISED) {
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
                None => report.missing(state.first(), id),
            }
        }
        report.missing.sort_unstable_by_key(|&(_, id)| id);
        report.missing.dedup_by_key(|&mut (_, id)| id);
        let stored = |keep: &dyn Fn(State) -> bool| -> Result<Vec<(ObjectKind, Oid)>, Error> {
            let mut found: Vec<_> = scan
                .select(|state| state.kind().is_some() && keep(state))?
                .into_iter()
                .filter_map(|(id, state)| Some((state.kind()?, id)))
                .collect();
            found.sort_unstable_by_key(|&(_, id)| id);
            Ok(found)
        };
        let dangling = if options.dangling || options.lost_found {
            stored(&|state| !state.has(State::REFERENCED))?
        } else {
            Vec::new()
        };
        if options.unreachable {
            report.unreachable = stored(&|state| !state.has(State::REACHABLE))?
                .into_iter()
                .map(|(kind, id)| (kind.into(), id.into()))
                .collect();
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
        scan: &Registry,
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
            if scan.get(id.oid()).kind().is_some() {
                name_root(id.oid(), b":".to_vec(), &mut queue);
            }
        }
        while let Some(id) = queue.pop_front() {
            let Some(name) = names.get(&id).cloned() else {
                continue;
            };
            let state = scan.get(id);
            if !state.has(State::WALKABLE) {
                continue;
            }
            let mut discover = |target, path| {
                if let std::collections::btree_map::Entry::Vacant(slot) = names.entry(target) {
                    slot.insert(path);
                    queue.push_back(target);
                }
            };
            match state.kind() {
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
                    for entry in tree_rows(&object.data, storage.hash)? {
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
            git.sync_component(crate::fsx::FsyncComponent::LooseObject)?;
        }
        let dir = git.sub(b"lost-found")?;
        for leaf in [b"commit".as_slice(), b"other"] {
            if dir.mkdir(leaf)? {
                dir.sync_component(crate::fsx::FsyncComponent::LooseObject)?;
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
            let mut lock =
                LockFile::acquire_at(&dir, &path, crate::fsx::FsyncComponent::LooseObject)?;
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

/// A header that a NUL (at this offset) or the end of the object cut short.
#[derive(Debug)]
struct HeaderError(Option<usize>);

impl std::fmt::Display for HeaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(offset) => write!(
                f,
                "nulInHeader: unterminated header: NUL at offset {offset}"
            ),
            None => write!(f, "unterminatedHeader: unterminated header"),
        }
    }
}

impl std::error::Error for HeaderError {}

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
    const DATES: DateChecks = DateChecks {
        bad_date: FsckSeverity::Error,
        bad_timezone: FsckSeverity::Error,
    };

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

    /// `verbose` lists every object, but only defects need a report each.
    #[test]
    fn verbose_scans_keep_no_report_for_healthy_objects() -> Result<(), Error> {
        let options = FsckOptions {
            verbose: true,
            ..Default::default()
        };
        let shallow = BTreeSet::new();
        let scan = registry(&[])?;
        let hash = rgit_kernel::oid::HashKind::Sha1;
        let inspector = Inspector::new(hash, options, &shallow, false, DATES, scan);
        let mut expected = Vec::new();
        for (byte, kind) in [
            (3, ObjectKind::Blob),
            (1, ObjectKind::Blob),
            (2, ObjectKind::Tree),
        ] {
            let id = Oid::from_bytes(hash, &[byte; 20])?;
            let data = Vec::new();
            inspector.visit_packed(id, &Object { kind, data })?;
            expected.push((kind.into(), id.into()));
        }
        assert!(hold(&inspector.findings).is_empty());
        let mut report = FsckReport::default();
        inspector.packed_findings(&store::odb::FsckIndexes::new(), &mut report)?;
        assert!(report.is_empty());
        assert_eq!(report.checked, expected);
        Ok(())
    }

    fn registry(ids: &[Oid]) -> Result<Registry, Error> {
        let hash = rgit_kernel::oid::HashKind::Sha1;
        Registry::new(hash, [].iter(), ids.iter().copied())
    }

    #[test]
    fn forward_references_keep_kind_conflicts_and_schedule_once() -> Result<(), Error> {
        let id = Oid::Sha1([2; 20]);
        let ids = [id];
        for (forward, stored) in [(true, true), (true, false), (false, true), (false, false)] {
            let scan = registry(&ids[..usize::from(stored)])?;
            let mut queue = Vec::new();
            if !forward {
                scan.decoded(id, ObjectKind::Blob)?;
            }
            for kind in [ObjectKind::Blob, ObjectKind::Tree, ObjectKind::Blob] {
                reference(&scan, id, Some(kind), None, Some(&mut queue))?;
            }
            assert_eq!(queue.len(), usize::from(forward));
            scan.decoded(id, ObjectKind::Blob)?;
            let mut report = FsckReport::default();
            check_kind(scan.get(id), &mut report);
            assert_eq!((report.status, report.errors.len()), (2, 1));
            assert!(scan.get(id).has(State::REFERENCED));
            assert_eq!(scan.len(), 1);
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
        let ids: Vec<_> = (1..=trees as u64)
            .map(|i| {
                let mut id = [0; 20];
                id[..8].copy_from_slice(&i.to_be_bytes());
                Oid::Sha1(id)
            })
            .collect();
        let shallow = BTreeSet::new();
        let options = FsckOptions {
            strict: true,
            ..Default::default()
        };
        let hash = rgit_kernel::oid::HashKind::Sha1;
        let inspector = Inspector::new(hash, options, &shallow, false, DATES, registry(&ids)?);
        for &id in &ids {
            inspector.inspect(id, &tree, Some(&mut queue), &mut report)?;
        }
        let scan = &inspector.scan;
        assert_eq!(report.status, 0);
        assert_eq!(scan.len(), trees + 1);
        assert_eq!(queue, [Oid::Sha1([42; 20])]);
        let mut pending = VecDeque::new();
        for (id, _) in scan.select(|_| true)? {
            assert!(discover(scan, id, &mut pending)?);
            assert!(!discover(scan, id, &mut pending)?);
        }
        assert_eq!(pending.len(), trees);
        Ok((scan.references.load(Relaxed), scan.len()))
    }

    #[test]
    fn repeated_tree_rows_scale_work_but_not_registry_storage() -> Result<(), Error> {
        let (small, objects) = fanout(64, 10)?;
        assert_eq!(small, 640);
        for scale in [2, 4, 10, 100] {
            let (work, slots) = fanout(64, 10 * scale)?;
            assert_eq!(work, small * scale as u64);
            assert_eq!(slots, objects);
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
