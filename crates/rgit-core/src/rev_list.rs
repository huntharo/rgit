//! Revision selection and date-ordered history traversal.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::history_filter::{Filter, FilterOptions};
use crate::inspection::{InspectionObjects, decode_tree, object_link, store_corrupt};
use crate::log_show::Commit;
use crate::{BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository};
use rgit_kernel::tree::TreeMode;

#[derive(Default)]
pub struct RevListOptions {
    pub all: bool,
    pub branches: bool,
    pub tags: bool,
    pub remotes: bool,
    pub first_parent: bool,
    pub merges: bool,
    pub no_merges: bool,
    pub max_count: Option<usize>,
    pub skip: usize,
    pub reverse: bool,
    pub objects: bool,
    pub cherry: PatchEquivalence,
}

impl RevListOptions {
    pub fn has_ref_selectors(&self) -> bool {
        self.all || self.branches || self.tags || self.remotes
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PatchEquivalence {
    #[default]
    Ignore,
    Mark,
    Omit,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Side {
    Left,
    Right,
}

pub struct ListedCommit {
    pub id: ObjectId,
    pub side: Side,
    pub equivalent: bool,
}

pub struct ListedObject {
    pub id: ObjectId,
    pub name: Vec<u8>,
}

pub struct RevList {
    pub commits: Vec<ListedCommit>,
    pub objects: Vec<ListedObject>,
}

#[derive(Clone, Copy)]
struct Tip {
    id: ObjectId,
    side: Side,
}

type Pending = BinaryHeap<(i64, Reverse<usize>, ObjectId, Side)>;

pub(crate) struct CommitNode {
    pub(crate) parents: Vec<ObjectId>,
    pub(crate) time: i64,
    pub(crate) tree: ObjectId,
}

#[cfg(test)]
thread_local! {
    pub(crate) static REACHABILITY_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COMMITS_DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) struct QueryWalk {
    objects: InspectionObjects,
    shallow: HashSet<ObjectId>,
    pub(crate) nodes: HashMap<ObjectId, CommitNode>,
    edges: usize,
    limits: GraphLimits,
    hash: crate::store::HashKind,
}

impl QueryWalk {
    pub(crate) fn new(repo: &Repository, limits: GraphLimits) -> Result<Self, Error> {
        let common = repo.common_anchor()?;
        Ok(Self {
            objects: InspectionObjects::new(repo, &common)?,
            shallow: repo.history_boundaries(&common, limits)?,
            nodes: HashMap::new(),
            edges: 0,
            limits,
            hash: repo.object_hash(),
        })
    }

    pub(crate) fn node(&mut self, id: ObjectId) -> Result<&CommitNode, Error> {
        let count = self.nodes.len();
        Ok(match self.nodes.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                if count >= self.limits.max_commits {
                    return Err(Error::GraphLimit {
                        resource: "commits",
                        limit: self.limits.max_commits,
                    });
                }
                #[cfg(test)]
                COMMITS_DECODED.with(|work| work.set(work.get() + 1));
                let (actual, data) = self.objects.read(id)?;
                if actual != ObjectKind::Commit {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual,
                    });
                }
                let commit = Commit::parse(&data, self.hash)?;
                let parents = if self.shallow.contains(&id) {
                    Vec::new()
                } else {
                    commit.parents
                };
                self.edges += parents.len();
                if self.edges > self.limits.max_parent_links {
                    return Err(Error::GraphLimit {
                        resource: "parent links",
                        limit: self.limits.max_parent_links,
                    });
                }
                entry.insert(CommitNode {
                    parents,
                    time: commit.committer.seconds,
                    tree: commit.tree,
                })
            }
        })
    }

    pub(crate) fn reachable(
        &mut self,
        roots: impl IntoIterator<Item = ObjectId>,
    ) -> Result<HashSet<ObjectId>, Error> {
        let mut reached = HashSet::new();
        let mut pending: Vec<_> = roots.into_iter().collect();
        while let Some(id) = pending.pop() {
            #[cfg(test)]
            REACHABILITY_WORK.with(|work| work.set(work.get() + 1));
            if reached.insert(id) {
                pending.extend(&self.node(id)?.parents);
            }
        }
        Ok(reached)
    }

    pub(crate) fn ordered(&mut self, root: ObjectId) -> Result<Vec<ObjectId>, Error> {
        self.ordered_excluding(root, &HashSet::new())
    }

    pub(crate) fn ordered_excluding(
        &mut self,
        root: ObjectId,
        excluded: &HashSet<ObjectId>,
    ) -> Result<Vec<ObjectId>, Error> {
        Ok(self
            .select(
                &[Tip {
                    id: root,
                    side: Side::Right,
                }],
                excluded,
                &RevListOptions::default(),
                None,
                &HashSet::new(),
            )?
            .into_iter()
            .map(|entry| entry.id)
            .collect())
    }

    fn select(
        &mut self,
        tips: &[Tip],
        excluded: &HashSet<ObjectId>,
        options: &RevListOptions,
        mut filter: Option<(&mut Filter, bool)>,
        equivalent: &HashSet<ObjectId>,
    ) -> Result<Vec<ListedCommit>, Error> {
        let mut seen = HashSet::new();
        let mut pending = Pending::new();
        let mut serial = 0usize;
        let mut insert = |walk: &mut Self, pending: &mut Pending, id, side| {
            if !excluded.contains(&id) && seen.insert(id) {
                pending.push((walk.node(id)?.time, Reverse(serial), id, side));
                serial += 1;
            }
            Ok::<_, Error>(())
        };
        let mut result = Vec::new();
        let limit = options.max_count.unwrap_or(usize::MAX);
        if limit == 0 {
            return Ok(result);
        }
        for tip in tips {
            insert(self, &mut pending, tip.id, tip.side)?;
        }
        let mut skip = options.skip;
        while let Some((time, _, id, side)) = pending.pop() {
            if filter.as_ref().is_some_and(|(f, _)| f.too_old(time)) {
                continue;
            }
            let mut parents = self.node(id)?.parents.clone();
            let merge = parents.len() > 1;
            let mut selected = (!options.merges || merge) && (!options.no_merges || !merge);
            if selected && let Some((f, needs_commit)) = &mut filter {
                selected = f.within_upper_bound(time);
                if selected && *needs_commit {
                    let (_, data) = self.objects.read(id)?;
                    selected = f.matches(&Commit::parse(&data, self.hash)?)?;
                }
            }
            let equivalent = equivalent.contains(&id);
            if selected && !(equivalent && options.cherry == PatchEquivalence::Omit) {
                if skip > 0 {
                    skip -= 1;
                } else {
                    result.push(ListedCommit {
                        id,
                        side,
                        equivalent,
                    });
                    if result.len() == limit {
                        break;
                    }
                }
            }
            if options.first_parent {
                parents.truncate(1);
            }
            for parent in parents {
                insert(self, &mut pending, parent, side)?;
            }
        }
        if options.reverse {
            result.reverse();
        }
        Ok(result)
    }

    fn list_objects(
        &mut self,
        pending: Vec<ListedObject>,
        seen: &mut HashSet<ObjectId>,
    ) -> Result<Vec<ListedObject>, Error> {
        let mut result = Vec::new();
        let mut stack = pending;
        stack.reverse();
        while let Some(mut item) = stack.pop() {
            if !seen.insert(item.id) {
                continue;
            }
            if seen.len() > self.limits.max_parent_links {
                return Err(Error::GraphLimit {
                    resource: "reachable objects",
                    limit: self.limits.max_parent_links,
                });
            }
            let (kind, data) = self.objects.read(item.id)?;
            match kind {
                ObjectKind::Commit => {
                    return Err(store_corrupt("unexpected commit in object traversal"));
                }
                ObjectKind::Tag => {
                    let id = object_link(&data, b"object ", self.hash)?;
                    item.name = data
                        .split(|&byte| byte == b'\n')
                        .take_while(|line| !line.is_empty())
                        .find_map(|line| line.strip_prefix(b"tag "))
                        .ok_or_else(|| store_corrupt("Missing tag name"))?
                        .to_vec();
                    let (target, _) = self.objects.read(id)?;
                    if target != ObjectKind::Commit {
                        stack.push(ListedObject {
                            id,
                            name: Vec::new(),
                        });
                    }
                }
                ObjectKind::Tree => {
                    for entry in decode_tree(&data, self.hash)?.into_iter().rev() {
                        if entry.mode == TreeMode::Gitlink {
                            continue;
                        }
                        let mut name = item.name.clone();
                        if !name.is_empty() {
                            name.push(b'/');
                        }
                        name.extend_from_slice(entry.name);
                        stack.push(ListedObject {
                            id: entry.oid.into(),
                            name,
                        });
                    }
                }
                ObjectKind::Blob => {}
            }
            result.push(item);
        }
        Ok(result)
    }
}

impl Repository {
    pub(crate) fn history_refs(
        &self,
        options: &RevListOptions,
    ) -> Result<Vec<(ObjectId, Vec<u8>)>, Error> {
        let mut refs = Vec::new();
        if options.has_ref_selectors() {
            let select = |name: &[u8]| {
                options.all
                    || options.branches && name.starts_with(b"refs/heads/")
                    || options.tags && name.starts_with(b"refs/tags/")
                    || options.remotes && name.starts_with(b"refs/remotes/")
            };
            for reference in self.inner.query_refs(select, true)? {
                let name = reference
                    .name
                    .strip_prefix(b"refs/tags/")
                    .unwrap_or(&reference.name);
                refs.push((reference.oid.into(), name.to_vec()));
            }
        }
        // A named ref is the source of an attached tip. Keep HEAD as the
        // source only when it contributes a distinct detached commit.
        if options.all
            && let Some(head) = self.inner.head_id()?
        {
            refs.push((head.into(), Vec::new()));
        }
        Ok(refs)
    }

    /// Count complete reachability using a bitmap when every selected root
    /// is represented. Without `options.objects` only commits are counted.
    /// Other queries retain the ordinary revision walk.
    pub fn bitmap_object_count(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
    ) -> Result<Option<usize>, Error> {
        let query = crate::store::bitmap::Query::Count {
            commits_only: !options.objects,
        };
        Ok(match self.bitmap_query(revisions, options, query)? {
            Some(crate::store::bitmap::Answer::Count(count)) => Some(count),
            _ => None,
        })
    }

    /// List reachable objects from a bitmap: commits, trees, blobs and tags,
    /// each in bitmap order. `None` asks for the ordinary walk.
    pub fn bitmap_objects(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
    ) -> Result<Option<Vec<(crate::ObjectKind, ObjectId)>>, Error> {
        if !options.objects || options.reverse {
            return Ok(None);
        }
        Ok(
            match self.bitmap_query(revisions, options, crate::store::bitmap::Query::List)? {
                Some(crate::store::bitmap::Answer::Objects(objects)) => Some(
                    objects
                        .into_iter()
                        .map(|(kind, id)| (kind.into(), id.into()))
                        .collect(),
                ),
                _ => None,
            },
        )
    }

    fn bitmap_query(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        query: crate::store::bitmap::Query,
    ) -> Result<Option<crate::store::bitmap::Answer>, Error> {
        if options.first_parent
            || options.merges
            || options.no_merges
            || options.skip != 0
            || options.max_count.is_some()
            || options.cherry != PatchEquivalence::Ignore
        {
            return Ok(None);
        }
        let common = self.common_anchor()?;
        let Some(bitmaps) = crate::store::bitmap::BitmapFiles::open(&common.sub(b"objects")?)?
        else {
            return Ok(None);
        };
        if !self
            .history_boundaries(&common, GraphLimits::default())?
            .is_empty()
            || !crate::replace::for_reads(&self.inner)?.is_empty()
        {
            return Ok(None);
        }
        let mut positive = Vec::new();
        let mut negative = Vec::new();
        for revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if raw.contains(&b':') {
                return Ok(None);
            }
            if let Some(split) = raw.windows(2).position(|window| window == b"..") {
                if raw.get(split + 2) == Some(&b'.') {
                    return Ok(None);
                }
                let resolve = |name: &[u8]| {
                    self.resolve(BStr::new(if name.is_empty() {
                        b"HEAD".as_slice()
                    } else {
                        name
                    }))
                };
                negative.push(resolve(&raw[..split])?.oid());
                positive.push(resolve(&raw[split + 2..])?.oid());
            } else if let Some(excluded) = raw.strip_prefix(b"^") {
                negative.push(self.resolve(BStr::new(excluded))?.oid());
            } else {
                positive.push(self.resolve(revision)?.oid());
            }
        }
        positive.extend(
            self.history_refs(options)?
                .into_iter()
                .map(|(id, _)| id.oid()),
        );
        let database = self.inner.object_database()?;
        Ok(bitmaps.query(&database, self.object_hash(), &positive, &negative, query)?)
    }

    pub fn rev_list(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
    ) -> Result<RevList, Error> {
        self.rev_list_impl(revisions, options, limits, None)
    }

    pub fn rev_list_filtered(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
        filters: &FilterOptions,
    ) -> Result<RevList, Error> {
        self.rev_list_impl(
            revisions,
            options,
            limits,
            Some((&mut filters.compile()?, filters.requires_commit())),
        )
    }

    fn rev_list_impl(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
        filter: Option<(&mut Filter, bool)>,
    ) -> Result<RevList, Error> {
        let mut walk = QueryWalk::new(self, limits)?;
        let mut tips = Vec::new();
        let mut objects = Vec::new();
        let mut negative_objects = Vec::new();
        let mut exclusions = Vec::new();
        let db = self.inner.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let mut add = |id: ObjectId, name: &[u8], side, negative| {
            let (oid, object) = reader.peel(id.oid(), None)?;
            if object.kind == ObjectKind::Commit.kernel() {
                if negative {
                    exclusions.push(ObjectId::from(oid));
                } else {
                    tips.push(Tip {
                        id: oid.into(),
                        side,
                    });
                }
            } else if !options.objects {
                return Ok::<_, Error>(());
            }
            if options.objects && (oid != id.oid() || object.kind != ObjectKind::Commit.kernel()) {
                let entry = ListedObject {
                    id,
                    name: name.to_vec(),
                };
                if negative {
                    negative_objects.push(entry);
                } else {
                    objects.push(entry);
                }
            }
            Ok(())
        };

        for &revision in revisions {
            let raw: &[u8] = revision.as_ref();
            let range = raw.split(|&byte| byte == b':').next().unwrap_or_default();
            if let Some(offset) = range.windows(2).position(|pair| pair == b"..") {
                let (left, right) = raw.split_at(offset);
                let left = self.resolve(BStr::new(if left.is_empty() {
                    b"HEAD".as_slice()
                } else {
                    left
                }))?;
                let symmetric = right.starts_with(b"...");
                let right = &right[if symmetric { 3 } else { 2 }..];
                let right = self.resolve(BStr::new(if right.is_empty() {
                    b"HEAD".as_slice()
                } else {
                    right
                }))?;
                add(left, b"", Side::Left, !symmetric)?;
                add(right, b"", Side::Right, false)?;
            } else if let Some(exclude) = raw.strip_prefix(b"^") {
                add(
                    self.resolve(BStr::new(exclude))?,
                    exclude,
                    Side::Right,
                    true,
                )?;
            } else {
                let name = raw
                    .iter()
                    .position(|&byte| byte == b':')
                    .map_or(&[][..], |offset| &raw[offset + 1..]);
                add(self.resolve(revision)?, name, Side::Right, false)?;
            }
        }
        for (id, name) in self.history_refs(options)? {
            add(id, &name, Side::Right, false)?;
        }

        // A symmetric range excludes the shared ancestors of that pair only.
        for revision in revisions {
            let raw: &[u8] = revision.as_ref();
            let range = raw.split(|&byte| byte == b':').next().unwrap_or_default();
            if let Some(offset) = range.windows(3).position(|part| part == b"...") {
                let (left, right) = (&raw[..offset], &raw[offset + 3..]);
                let resolve = |name: &[u8]| {
                    self.commit_id(BStr::new(if name.is_empty() {
                        b"HEAD".as_slice()
                    } else {
                        name
                    }))
                };
                let left = walk.reachable([resolve(left)?])?;
                let right = walk.reachable([resolve(right)?])?;
                exclusions.extend(left.intersection(&right).copied());
            }
        }
        let excluded = walk.reachable(exclusions)?;
        let equivalent = if options.cherry != PatchEquivalence::Ignore
            && tips.iter().any(|tip| tip.side == Side::Left)
        {
            let candidates = walk.select(
                &tips,
                &excluded,
                &RevListOptions::default(),
                None,
                &HashSet::new(),
            )?;
            crate::cherry::equivalent(self, &mut walk, &candidates)?
        } else {
            HashSet::new()
        };
        let commits = walk.select(&tips, &excluded, options, filter, &equivalent)?;
        let objects = if options.objects {
            let mut seen = excluded.clone();
            for id in excluded {
                negative_objects.push(ListedObject {
                    id: walk.node(id)?.tree,
                    name: Vec::new(),
                });
            }
            walk.list_objects(negative_objects, &mut seen)?;
            for entry in &commits {
                objects.push(ListedObject {
                    id: walk.node(entry.id)?.tree,
                    name: Vec::new(),
                });
            }
            walk.list_objects(objects, &mut seen)?
        } else {
            Vec::new()
        };
        Ok(RevList { commits, objects })
    }
}

#[cfg(test)]
pub(crate) use tests::merge_chain;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::InitOptions;
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    pub(crate) fn merge_chain(
        root: &Path,
        count: usize,
    ) -> Result<(Repository, Vec<ObjectId>), Box<dyn std::error::Error>> {
        let repo = crate::write::init(root, &InitOptions::default())?;
        let mut input = tempfile::tempfile()?;
        for i in 1..=count {
            let time = 1_000_000_000 + i;
            write!(
                input,
                "commit refs/heads/main\nmark :{i}\ncommitter Test <test@example.invalid> {time} +0000\ndata 2\nx\n",
            )?;
            if i > 1 {
                writeln!(input, "from :{}", i - 1)?;
            }
            if i > 2 {
                writeln!(input, "merge :{}", i - 2)?;
            }
            writeln!(input)?;
        }
        use std::io::Seek;
        input.rewind()?;
        let result = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env("GIT_CONFIG_COUNT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["fast-import", "--quiet", "--export-marks=marks"])
            .stdin(Stdio::from(input))
            .output()?;
        assert!(result.status.success(), "{result:?}");
        let ids = std::fs::read_to_string(root.join("marks"))?
            .lines()
            .enumerate()
            .map(|(i, line)| {
                let (mark, oid) = line.split_once(' ').ok_or("invalid fast-import marks")?;
                assert_eq!(mark, format!(":{}", i + 1));
                Ok(ObjectId::from_hex(oid.as_bytes())?)
            })
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
        assert_eq!(ids.len(), count);
        Ok((repo, ids))
    }

    #[test]
    fn bitmap_object_counts_do_not_decode_commits_at_each_scale()
    -> Result<(), Box<dyn std::error::Error>> {
        for commits in [32, 64, 128] {
            let root = tempfile::tempdir()?;
            let (repo, _) = merge_chain(root.path(), commits)?;
            repo.repack(crate::maintenance::RepackOptions {
                all: true,
                delete: true,
                write_bitmap: true,
                ..Default::default()
            })?;
            let options = RevListOptions {
                all: true,
                objects: true,
                ..Default::default()
            };
            COMMITS_DECODED.with(|work| work.set(0));
            let expected = repo.rev_list(&[], &options, GraphLimits::default())?;
            let count = expected.commits.len() + expected.objects.len();
            assert_eq!(COMMITS_DECODED.with(std::cell::Cell::get), commits);
            COMMITS_DECODED.with(|work| work.set(0));
            assert_eq!(repo.bitmap_object_count(&[], &options)?, Some(count));
            assert_eq!(COMMITS_DECODED.with(std::cell::Cell::get), 0);
        }
        Ok(())
    }

    #[test]
    fn midx_bitmap_counts_and_lists_without_walking_at_each_scale()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut work = Vec::new();
        for commits in [32, 64, 128] {
            let root = tempfile::tempdir()?;
            let (repo, _) = merge_chain(root.path(), commits)?;
            repo.repack(crate::maintenance::RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            })?;
            assert!(repo.write_multi_pack_index_with(
                &crate::maintenance::pack_plumbing::MidxWriteOptions {
                    bitmap: true,
                    preferred_pack: None,
                }
            )?);
            let objects = RevListOptions {
                all: true,
                objects: true,
                ..Default::default()
            };
            let walk = repo.rev_list(&[], &objects, GraphLimits::default())?;
            let total = walk.commits.len() + walk.objects.len();
            COMMITS_DECODED.with(|work| work.set(0));
            crate::store::bitmap::BITMAP_WORDS.set(0);
            assert_eq!(repo.bitmap_object_count(&[], &objects)?, Some(total));
            let words = crate::store::bitmap::BITMAP_WORDS.get();
            let commit_only = RevListOptions {
                all: true,
                ..Default::default()
            };
            assert_eq!(repo.bitmap_object_count(&[], &commit_only)?, Some(commits));
            let listed = repo
                .bitmap_objects(&[], &objects)?
                .ok_or("bitmap listing")?;
            assert_eq!(COMMITS_DECODED.with(std::cell::Cell::get), 0);
            let mut expected: Vec<_> = walk
                .commits
                .iter()
                .map(|entry| entry.id)
                .chain(walk.objects.iter().map(|entry| entry.id))
                .collect();
            let mut actual: Vec<_> = listed.iter().map(|&(_, id)| id).collect();
            expected.sort_unstable();
            actual.sort_unstable();
            assert_eq!(actual, expected);
            assert!(words < total, "{words} bitmap words for {total} objects");
            work.push(words);
        }
        eprintln!("MIDX bitmap words combined at n, 2n and 4n commits: {work:?}");
        for pair in work.windows(2) {
            assert!(pair[1] * 2 <= pair[0] * 5, "{work:?}");
        }
        Ok(())
    }

    #[test]
    fn revision_walk_decodes_each_commit_once_for_shared_ancestry()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (repo, ids) = merge_chain(root.path(), 1000)?;
        for size in [10, 100, 1000] {
            let limits = GraphLimits {
                max_commits: size,
                max_parent_links: 2 * size,
            };
            let mut walk = QueryWalk::new(&repo, limits)?;
            assert_eq!(
                walk.reachable(ids[size - 2..size].iter().copied())?.len(),
                size
            );
            assert_eq!(walk.ordered(ids[size - 1])?.len(), size);
            assert_eq!(walk.nodes.len(), size);
            assert_eq!(walk.edges, 2 * size - 3);
            eprintln!(
                "{size} commits used {} decodes and {} parent links",
                walk.nodes.len(),
                walk.edges
            );
        }
        Ok(())
    }
}
