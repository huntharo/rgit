//! Anchored repository maintenance and integrity checks.
mod clean;
mod commit_graph;
mod fsck;
mod gc;
mod gitmodules;
pub mod pack_plumbing;
mod pack_refs;
mod prune;
mod repack;
mod run;
#[cfg(test)]
mod simulation;

pub use clean::{CleanMode, CleanOptions};
pub use commit_graph::{CommitGraphOptions, CommitGraphOutcome, SplitStrategy};
pub use fsck::{FsckOptions, FsckReport, TreeModeProblem};
pub use gc::{GcOptions, Prune};
pub use gitmodules::GitmodulesProblem;
pub use pack_refs::PackRefsOptions;
pub use prune::{PruneOptions, PruneReport};
pub use repack::RepackOptions;
#[doc(hidden)]
pub use repack::{RepackBloatTelemetry, last_repack_bloat_telemetry, reset_repack_bloat_telemetry};
pub use run::{MaintenanceOptions, Task};

use std::collections::{BTreeMap, BTreeSet, HashSet};

use rgit_kernel::oid::{HashKind, ObjectKind, Oid};

use crate::{
    Error, GraphLimits, ObjectId, Repository,
    fsx::{Anchor, Kind, Meta},
    inspection::store_corrupt,
    reftable::{Record, RefValue, Stack},
    status::join,
    store::{
        bitmap::ObjectLinks,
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
const MAX_OBJECTS: usize = crate::store::pack::MAX_PACK_OBJECTS;
const MAX_EDGES: usize = MAX_OBJECTS * 4;
// A wide history can visit many more links than it needs to hold at once.
// Bound total work separately from the pending stack and bitmap row cache.
const MAX_WALK_EDGES: usize = MAX_EDGES * 4;

#[cfg(test)]
std::thread_local! {
    static REACHABILITY_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

type Roots = Vec<(Oid, Option<ObjectKind>)>;

#[derive(Default)]
struct Reachable {
    links: ObjectLinks,
    commits: commit_graph::CommitCache,
    verified_blobs: HashSet<ObjectId>,
}

impl Reachable {
    /// Keep a bounded amount of metadata observed during physical pack
    /// verification. The closure walk still validates every expected type.
    fn remember(&mut self, oid: Oid, object: &Object, edges_left: &mut usize) {
        if object.kind == ObjectKind::Blob {
            if self.verified_blobs.len() < MAX_OBJECTS {
                self.verified_blobs.insert(oid.into());
            }
            return;
        }
        if self.links.len() >= MAX_OBJECTS
            || *edges_left == 0
            || object.data.len() > 1024 * 1024
            || self.links.contains_key(&oid)
        {
            return;
        }
        let Ok(mut links) = crate::transport::object_links(oid.kind(), object) else {
            // A reachable malformed object is diagnosed by the normal walk.
            return;
        };
        if links.len() > *edges_left {
            return;
        }
        *edges_left -= links.len();
        links.shrink_to_fit();
        if object.kind == ObjectKind::Commit {
            self.commits
                .insert(oid, commit_graph::decode_commit(oid, object));
        }
        self.links.insert(oid, (object.kind, Some(links)));
    }
}

struct Storage<'a> {
    repo: &'a Repository,
    git: Anchor,
    common: Anchor,
    objects: Anchor,
    db: ObjectDatabase,
    hash: HashKind,
    _fsync: crate::fsx::FsyncPolicyGuard,
}

impl<'a> Storage<'a> {
    fn open(repo: &'a Repository) -> Result<Self, Error> {
        let _fsync = repo.enter_fsync_policy()?;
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
            _fsync,
        })
    }

    /// Both the held objects directory and the pack directory must still
    /// be reachable from the common-directory anchor.
    fn confirm_pack_dir(&self, pack: &Anchor) -> Result<(), Error> {
        let objects = self.common.sub(b"objects")?;
        if objects.id()? != self.objects.id()? || objects.sub(b"pack")?.id()? != pack.id()? {
            return Err(changed("pack directory"));
        }
        Ok(())
    }

    fn mutation_policy(&self) -> Result<(), Error> {
        self.pack_policy(false)
    }

    fn pack_policy(&self, allow_promisor: bool) -> Result<(), Error> {
        if self
            .objects
            .lstat(b"pack/multi-pack-index.d/multi-pack-index-chain")?
            .is_some()
        {
            return Err(Error::UnsupportedCapability("incremental multi-pack-index"));
        }
        if !allow_promisor && self.objects.lstat(b"pack")?.is_some() {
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

    /// Like [`Self::refs`], but a defective reference is returned beside
    /// the roots of every other reference instead of failing them all.
    /// The named roots are each reference (then `HEAD`) and its target.
    fn fsck_refs(&self) -> Result<(Roots, NamedRoots, crate::store::refs::RefDefects), Error> {
        let mut roots = Vec::new();
        let mut named = Vec::new();
        let head = self.repo.inner.head_id()?;
        if let Some(head) = head {
            push_root(&mut roots, head, Some(ObjectKind::Commit))?;
        }
        let (references, defects) = self.repo.inner.fsck_references()?;
        for reference in references {
            let expected = reference
                .name
                .starts_with(b"refs/heads/")
                .then_some(ObjectKind::Commit);
            push_root(&mut roots, reference.oid, expected)?;
            named.push((reference.name, reference.oid));
        }
        if let Some(head) = head {
            named.push((b"HEAD".to_vec(), head));
        }
        Ok((roots, named, defects))
    }

    fn stack(&self) -> Result<Option<Stack>, Error> {
        Ok(self.repo.inner.transport_reftable()?)
    }

    fn roots(&self) -> Result<Roots, Error> {
        let mut roots = self.refs()?;
        self.index_roots(&self.git, &mut roots)?;
        self.log_and_linked_roots(&mut roots, true)?;
        Ok(roots)
    }

    /// Roots from linked worktrees and, when `logs` is set, every reflog.
    fn log_and_linked_roots(&self, roots: &mut Roots, logs: bool) -> Result<(), Error> {
        let stack = self.stack()?;
        let reftable = stack.is_some();
        if let Some(stack) = stack {
            if logs {
                self.table_roots(&stack, roots, false, true)?;
            }
        } else {
            if logs {
                self.file_logs(&self.common, roots)?;
            }
            if self.common.id()? != self.git.id()? {
                if logs {
                    self.file_logs(&self.git, roots)?;
                }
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
                // An interrupted worktree add can leave its administration
                // directory before the gitdir link publishes the worktree.
                if git.lstat(b"gitdir")?.is_none() {
                    continue;
                }
                if reftable {
                    let hash = match self.hash {
                        HashKind::Sha1 => crate::reftable::Hash::Sha1,
                        HashKind::Sha256 => crate::reftable::Hash::Sha256,
                    };
                    // A symbolic HEAD's shared branch is already in refs().
                    // A detached HEAD or worktree-local ref lives in this stack.
                    let table = Stack::open_at(&git, hash).map_err(boxed)?;
                    self.table_roots(&table, roots, true, logs)?;
                } else {
                    if let Some(head) = self.repo.inspection_ref(&git, &self.common, b"HEAD")? {
                        push_root(roots, head.oid(), Some(ObjectKind::Commit))?;
                    }
                    if logs {
                        self.file_logs(&git, roots)?;
                    }
                }
                self.index_roots(&git, roots)?;
            }
        }
        Ok(())
    }

    fn table_roots(
        &self,
        stack: &Stack,
        roots: &mut Roots,
        linked: bool,
        logs: bool,
    ) -> Result<(), Error> {
        let table = stack.snapshot().map_err(boxed)?;
        if linked
            && !table.as_ref().is_some_and(|table| {
                table.refs.iter().any(|entry| {
                    entry.key == b"HEAD"
                        && matches!(
                            entry.record,
                            Record::Ref {
                                value: RefValue::Direct(_) | RefValue::Symbolic(_),
                                ..
                            }
                        )
                })
            })
        {
            return Err(store_corrupt("linked worktree reftable is missing HEAD"));
        }
        if let Some(table) = table {
            for entry in table
                .refs
                .into_iter()
                .filter(|entry| linked && (entry.key == b"HEAD" || entry.key.starts_with(b"refs/")))
            {
                if let Record::Ref {
                    value: RefValue::Direct(id) | RefValue::Peeled(id, _),
                    ..
                } = entry.record
                {
                    let expected = (entry.key == b"HEAD" || entry.key.starts_with(b"refs/heads/"))
                        .then_some(ObjectKind::Commit);
                    push_root(roots, Oid::from_bytes(self.hash, &id)?, expected)?;
                }
            }
            for entry in table.logs.into_iter().filter(|_| logs) {
                if let Record::Log(Some(log)) = entry.record {
                    push_root(roots, Oid::from_bytes(self.hash, &log.old)?, None)?;
                    push_root(roots, Oid::from_bytes(self.hash, &log.new)?, None)?;
                }
            }
        }
        Ok(())
    }

    fn index_roots(&self, git: &Anchor, roots: &mut Roots) -> Result<(), Error> {
        Self::index_entry_roots(self.repo.read_index_raw_anchored(git)?.entries, roots)
    }

    fn index_entry_roots(
        entries: Vec<crate::inspection::StoredEntry>,
        roots: &mut Roots,
    ) -> Result<(), Error> {
        for entry in entries {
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
        roots: Roots,
        shallow: &BTreeSet<Oid>,
        capture_commits: bool,
        known: Reachable,
    ) -> Result<Reachable, Error> {
        self.walk_closure(
            roots,
            shallow,
            capture_commits,
            known,
            MAX_EDGES,
            MAX_WALK_EDGES,
        )
    }

    fn walk_closure(
        &self,
        mut roots: Roots,
        shallow: &BTreeSet<Oid>,
        capture_commits: bool,
        mut known: Reachable,
        resident_limit: usize,
        work_limit: usize,
    ) -> Result<Reachable, Error> {
        let mut read = ReadSession::new(&self.db);
        let mut reached = Reachable::default();
        let mut edges = roots.len();
        // The graph writer charges roots and commit parents, independently
        // of bitmap rows. All GC roots are a cheap upper bound on graph tips.
        let mut parent_room = commit_graph::edge_limit().checked_sub(roots.len());
        if edges > resident_limit || edges > work_limit {
            return Err(crate::store::Error::Limit("reachable object graph").into());
        }
        while let Some((oid, expected)) = roots.pop() {
            let actual = match reached.links.get(&oid) {
                Some(&(kind, _)) => kind,
                None => {
                    let mut decoded = None;
                    let (kind, mut links) =
                        if let Some((kind, Some(links))) = known.links.remove(&oid) {
                            if capture_commits && kind == ObjectKind::Commit {
                                decoded = known.commits.remove(&oid);
                            }
                            (kind, links)
                        } else if known.verified_blobs.remove(&oid.into()) {
                            (ObjectKind::Blob, Vec::new())
                        } else {
                            let object = read.read(oid)?;
                            let mut links = crate::transport::object_links(self.hash, &object)
                                .map_err(boxed)?;
                            links.shrink_to_fit();
                            if capture_commits
                                && parent_room.is_some()
                                && object.kind == ObjectKind::Commit
                            {
                                decoded = Some(commit_graph::decode_commit(oid, &object));
                            }
                            (object.kind, links)
                        };
                    if let (Some(room), Some(commit)) = (parent_room, decoded) {
                        let parents = commit.as_ref().map_or(0, |c| c.parents.len());
                        parent_room = room.checked_sub(parents);
                        if parent_room.is_some() {
                            reached.commits.insert(oid, commit);
                        }
                    }
                    if shallow.contains(&oid) {
                        links.retain(|&(_, kind)| kind != ObjectKind::Commit);
                    }
                    if reached.links.len() >= MAX_OBJECTS
                        || links.len() > resident_limit - roots.len()
                        || links.len() > work_limit - edges
                    {
                        return Err(crate::store::Error::Limit("reachable object graph").into());
                    }
                    edges += links.len();
                    roots.extend(links.iter().map(|&(id, kind)| (id, Some(kind))));
                    // Keep every visited kind for type checks. A discarded row
                    // must be reloaded for bitmaps, never mistaken for a leaf.
                    let cached = (edges <= resident_limit || links.is_empty()).then_some(links);
                    reached.links.insert(oid, (kind, cached));
                    kind
                }
            };
            expect_kind(expected, actual)?;
        }
        if capture_commits && parent_room.is_none() {
            // A large index or reflog can exhaust the estimate without
            // contributing a single graph edge. Check the exact ref closure
            // before publishing packs or expiring logs.
            drop(known);
            reached.commits.clear();
            reached.commits = commit_graph::preflight(self)?;
        }
        #[cfg(test)]
        REACHABILITY_EDGES.set(edges);
        Ok(reached)
    }
}

/// Reference names with the object each names.
type NamedRoots = Vec<(Vec<u8>, Oid)>;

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
    let mut lock = LockFile::acquire_at(anchor, path, crate::fsx::FsyncComponent::CommitGraph)?;
    if read_optional(anchor, path, crate::store::commit_graph::MAX_FILE)?.as_deref() != old {
        return Err(changed(&String::from_utf8_lossy(path)));
    }
    lock.write_all(data)?;
    lock.sync_content()?;
    crate::write::failpoint(pause)?;
    // C Git writes commit-graph files read-only; Windows needs the explicit
    // replacement flag to rename over them.
    lock.publish_replacing_readonly()
}

#[cfg(test)]
pub(crate) use test_support::git as test_git;

/// Independent fixtures and oracles for unit tests.
#[cfg(test)]
mod test_support {
    pub(crate) fn git(
        root: &std::path::Path,
        args: &[&str],
        input: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        use std::{io::Write, process::Stdio};
        let mut child = std::process::Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or("git stdin")?;
        let input = input.to_owned();
        // Write from another thread so a full output pipe cannot block both sides.
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let output = child.wait_with_output()?;
        let written = writer.join().map_err(|_| "git input writer")?;
        if !output.status.success() {
            return Err(
                format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into(),
            );
        }
        written?;
        Ok(String::from_utf8(output.stdout)?)
    }
}

#[cfg(test)]
mod scaling_tests {
    use super::*;
    use crate::{
        store::pack::write::DELTA_BYTES,
        write::{CommitRequest, InitOptions, RefExpectation, RefUpdate, Signature},
    };

    #[test]
    fn closure_checks_shared_children_past_the_cache_budget() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &InitOptions::default())?;
        let blob = repo.write_blob(b"shared")?;
        let tree = |name: &str| {
            let rows = format!("100644 blob {blob}\ta\n100644 blob {blob}\t{name}\n");
            repo.mktree(rows.as_bytes(), false, false)
        };
        let left = tree("b")?;
        let right = tree("c")?;
        let rows = format!("040000 tree {left}\tl\n040000 tree {right}\tr\n");
        let top = repo.mktree(rows.as_bytes(), false, false)?;
        let storage = Storage::open(&repo)?;
        let walk = |roots, resident, work| {
            storage.walk_closure(
                roots,
                &BTreeSet::new(),
                false,
                Reachable::default(),
                resident,
                work,
            )
        };
        // Seven visits including the root, but only three pending at once.
        let roots = vec![(top.oid(), Some(ObjectKind::Tree))];
        let reached = walk(roots.clone(), 3, 7)?;
        assert_eq!(reached.links.len(), 4);
        assert_eq!(reached.links[&blob.oid()], (ObjectKind::Blob, Some(vec![])));
        assert_eq!(reached.links[&right.oid()], (ObjectKind::Tree, None));
        for (resident, work) in [(2, 7), (3, 6)] {
            let Err(err) = walk(roots.clone(), resident, work) else {
                panic!("accepted graph past its limit");
            };
            assert!(err.to_string().contains("reachable object graph"));
        }
        let mut wrong = vec![(right.oid(), Some(ObjectKind::Blob))];
        wrong.extend(roots);
        assert!(matches!(
            walk(wrong, 4, 8),
            Err(Error::UnexpectedKind { .. })
        ));
        Ok(())
    }

    #[test]
    fn gc_and_maintenance_work_scale_with_shared_dense_history() -> Result<(), Error> {
        for maintenance in [false, true] {
            let mut work = Vec::new();
            // Start at n = 16 so the hierarchical planner's depth-4 commit tree
            // is past its tiny-group root/hub warm-up transient while verifying
            // linear scaling across n, 2n, and 4n.
            for n in [16, 32, 64] {
                let root = tempfile::tempdir()?;
                let repo = crate::write::init(root.path(), &InitOptions::default())?;
                let mut rows = String::new();
                for i in 0..n {
                    let body =
                        format!("dense fixture row {i:02}: repeated tree and blob content\n");
                    let blob = repo.write_blob(body.as_bytes())?;
                    rows.push_str(&format!("100644 blob {blob}\tfile-{i:02}\n"));
                }
                let tree = repo.mktree(rows.as_bytes(), false, false)?;
                let identity = Signature {
                    name: b"Oracle".to_vec(),
                    email: b"oracle@example.invalid".to_vec(),
                    seconds: 1_700_000_000,
                    offset_minutes: 0,
                };
                let request = CommitRequest {
                    message: b"advance\n".to_vec(),
                    author: identity.clone(),
                    committer: identity,
                    allow_empty: false,
                };
                let mut tip = None;
                for _ in 0..n {
                    tip = Some(repo.commit_tree(tree, tip.as_slice(), &request)?);
                }
                let tip = tip.ok_or_else(|| std::io::Error::other("missing history tip"))?;
                repo.update_ref(&RefUpdate {
                    name: b"refs/heads/master".to_vec(),
                    new: tip,
                    expected: RefExpectation::MustNotExist,
                    log: None,
                })?;
                REACHABILITY_EDGES.set(0);
                DELTA_BYTES.set(0);
                if maintenance {
                    repo.maintenance(
                        &MaintenanceOptions {
                            tasks: &[Task::Gc],
                            ..Default::default()
                        },
                        &Default::default(),
                    )?;
                } else {
                    repo.gc()?;
                }
                let storage = Storage::open(&repo)?;
                let packed = ReadSession::new(&storage.db).packed_ids()?;
                assert_eq!(packed.len(), 2 * n + 1);
                assert!(packed.contains(&tip.oid()));
                let edges = REACHABILITY_EDGES.get();
                let delta_bytes = DELTA_BYTES.get();
                assert!(edges >= 2 * n && delta_bytes > 0);
                work.push((edges, delta_bytes));
            }
            eprintln!(
                "{} reachability edges and delta bytes at n, 2n and 4n: {work:?}",
                if maintenance {
                    "maintenance run --task=gc"
                } else {
                    "gc"
                }
            );
            for pair in work.windows(2) {
                assert!(pair[1].0 * 2 <= pair[0].0 * 5, "{work:?}");
                assert!(pair[1].1 * 2 <= pair[0].1 * 5, "{work:?}");
            }
        }
        Ok(())
    }
}
