//! Commit history and object display data. Formatting metadata is a CLI concern.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet},
};

use crate::{
    BStr, Error, GraphLimits, IndexEntry, ObjectId, ObjectKind, Repository,
    diff::{Version, render_patch},
    fsx::Anchor,
    graph::commit_parents,
    inspection::{InspectionObjects, decode_tree, object_link, store_corrupt},
    store::HashKind,
};

pub struct Commit<'a> {
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: Person<'a>,
    pub committer: Person<'a>,
    pub message: &'a [u8],
}

pub struct Person<'a> {
    pub raw: &'a [u8],
    pub name: &'a [u8],
    pub email: &'a [u8],
    pub seconds: i64,
    pub zone: &'a str,
}

impl<'a> Person<'a> {
    pub fn parse(raw: &'a [u8]) -> Result<Self, Error> {
        let malformed = || store_corrupt("Malformed object identity");
        let open = raw
            .iter()
            .position(|&byte| byte == b'<')
            .ok_or_else(malformed)?;
        let close = raw
            .iter()
            .position(|&byte| byte == b'>')
            .filter(|close| *close > open)
            .ok_or_else(malformed)?;
        let date = std::str::from_utf8(raw[close + 1..].trim_ascii()).map_err(|_| malformed())?;
        let (seconds, zone) = date.split_once(' ').ok_or_else(malformed)?;
        if zone.len() != 5
            || !matches!(zone.as_bytes()[0], b'+' | b'-')
            || !zone.as_bytes()[1..].iter().all(u8::is_ascii_digit)
        {
            return Err(malformed());
        }
        Ok(Self {
            raw,
            name: raw[..open].trim_ascii_end(),
            email: &raw[open + 1..close],
            seconds: seconds.parse().map_err(|_| malformed())?,
            zone,
        })
    }
}

impl<'a> Commit<'a> {
    pub fn parse(data: &'a [u8], hash: HashKind) -> Result<Self, Error> {
        let tree = object_link(data, b"tree ", hash)?;
        let parents = commit_parents(data, hash)?;
        let mut lines = data.split(|&byte| byte == b'\n').skip(1 + parents.len());
        let mut person = |prefix: &[u8]| {
            Person::parse(
                lines
                    .next()
                    .and_then(|line| line.strip_prefix(prefix))
                    .ok_or_else(|| store_corrupt("Missing commit identity"))?,
            )
        };
        let author = person(b"author ")?;
        let committer = person(b"committer ")?;
        let (_, message) = split_message(data)?;
        Ok(Self {
            tree,
            parents,
            author,
            committer,
            message,
        })
    }
}

pub fn split_message(data: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let end = data
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or_else(|| store_corrupt("Missing object message separator"))?;
    Ok((&data[..end + 1], &data[end + 2..]))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HistoryDiff {
    None,
    Patch,
    Stat,
}

#[derive(Default)]
pub struct CommitDiff {
    pub patch: Vec<u8>,
    pub stats: Vec<FileStat>,
}

pub struct FileStat {
    pub path: Vec<u8>,
    pub insertions: usize,
    pub deletions: usize,
    pub binary_sizes: Option<(usize, usize)>,
}

pub struct HistoryEntry {
    pub id: ObjectId,
    pub abbreviation: String,
    pub data: Vec<u8>,
    pub display_parents: Vec<ObjectId>,
    pub diff: CommitDiff,
}

pub enum ShowObject {
    Commit(HistoryEntry),
    Tag {
        data: Vec<u8>,
    },
    Tree {
        revision: Vec<u8>,
        entries: Vec<(Vec<u8>, bool)>,
    },
    Blob(Vec<u8>),
}

struct Node {
    data: Vec<u8>,
    parents: Vec<ObjectId>,
    time: i64,
}

impl Repository {
    pub fn discover_history(directory: &std::path::Path) -> Result<Self, Error> {
        Ok(Self {
            inner: crate::store::Repository::discover_transport(directory)?,
        })
    }

    pub fn history_diff(
        &self,
        old: ObjectId,
        new: ObjectId,
        style: HistoryDiff,
    ) -> Result<CommitDiff, Error> {
        self.compare_trees(&self.common_anchor()?, Some(old), new, &[], style)
    }

    pub fn history(
        &self,
        revision: &BStr,
        limit: usize,
        paths: &[Vec<u8>],
        diff: HistoryDiff,
        topo: bool,
    ) -> Result<Vec<HistoryEntry>, Error> {
        validate_pathspecs(paths)?;
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let shallow = self.history_boundaries(&common, limits)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let rev: &[u8] = revision.as_ref();
        let (exclude, tip) = if let Some(i) = rev.windows(2).position(|bytes| bytes == b"..") {
            let default = |part: &[u8]| {
                if part.is_empty() {
                    b"HEAD".to_vec()
                } else {
                    part.to_vec()
                }
            };
            let (a, b) = (default(&rev[..i]), default(&rev[i + 2..]));
            (
                Some(self.commit_id(BStr::new(&a))?),
                self.commit_id(BStr::new(&b))?,
            )
        } else {
            (None, self.commit_id(revision)?)
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut nodes = HashMap::new();
        let mut edges = 0usize;
        let mut bytes = 0usize;
        let mut pending = vec![tip];
        pending.extend(exclude);
        while let Some(id) = pending.pop() {
            if nodes.contains_key(&id) {
                continue;
            }
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: kind,
                });
            }
            let commit = Commit::parse(&data, self.object_hash())?;
            let time = commit.committer.seconds;
            let parents = if shallow.contains(&id) {
                Vec::new()
            } else {
                commit.parents
            };
            edges = edges.saturating_add(parents.len());
            bytes = bytes.saturating_add(data.len());
            if nodes.len() >= limits.max_commits
                || edges > limits.max_parent_links
                || bytes > 512 * 1024 * 1024
            {
                return Err(store_corrupt("History query limit exceeded"));
            }
            pending.extend(parents.iter().copied());
            nodes.insert(
                id,
                Node {
                    data,
                    parents,
                    time,
                },
            );
        }
        let mut excluded = HashSet::new();
        pending.extend(exclude);
        while let Some(id) = pending.pop() {
            if excluded.insert(id) {
                pending.extend(nodes[&id].parents.iter().copied());
            }
        }

        let mut visible = HashMap::new();
        let mut children = HashMap::<_, usize>::new();
        pending.push(tip);
        while let Some(id) = pending.pop() {
            if excluded.contains(&id) || visible.contains_key(&id) {
                continue;
            }
            let mut parents = nodes[&id].parents.clone();
            let mut show = true;
            if !paths.is_empty() {
                let tree = self.tree_entries_at(&common, id)?;
                let tree = tree
                    .iter()
                    .filter(|entry| matches_paths(paths, &entry.path))
                    .collect::<Vec<_>>();
                if parents.is_empty() {
                    show = !tree.is_empty();
                }
                for parent in &parents {
                    let compare = self.tree_entries_at(&common, *parent)?;
                    if compare
                        .iter()
                        .filter(|entry| matches_paths(paths, &entry.path))
                        .eq(tree.iter().copied())
                    {
                        parents = vec![*parent];
                        show = false;
                        break;
                    }
                }
            }
            parents.retain(|parent| !excluded.contains(parent));
            for &parent in &parents {
                *children.entry(parent).or_default() += 1;
            }
            pending.extend(parents.iter().copied());
            visible.insert(id, (parents, show));
        }

        let mut ready = BinaryHeap::new();
        let mut topological = Vec::new();
        let mut queued = HashSet::new();
        let mut entries = Vec::new();
        if visible.contains_key(&tip) {
            if topo {
                topological.push(tip);
            } else {
                ready.push((nodes[&tip].time, Reverse(0), tip));
            }
            queued.insert(tip);
        }
        let mut traversed = 0;
        while let Some(id) = if topo {
            topological.pop()
        } else {
            ready.pop().map(|(_, _, id)| id)
        } {
            traversed += 1;
            let (parents, show) = &visible[&id];
            let node = &nodes[&id];
            if *show {
                entries.push(self.history_entry(
                    &common,
                    id,
                    node.data.clone(),
                    graph_parents(parents, &visible)?,
                    &node.parents,
                    paths,
                    diff,
                )?);
                if entries.len() == limit {
                    return Ok(entries);
                }
            }
            for &parent in parents {
                let count = children
                    .get_mut(&parent)
                    .ok_or_else(|| store_corrupt("Missing commit parent edge"))?;
                *count -= 1;
                if (!topo || *count == 0) && queued.insert(parent) {
                    if topo {
                        topological.push(parent);
                    } else {
                        ready.push((nodes[&parent].time, Reverse(queued.len()), parent));
                    }
                }
            }
        }
        if traversed != visible.len() {
            return Err(store_corrupt("Cyclic commit history"));
        }
        Ok(entries)
    }

    pub fn show_object(
        &self,
        revision: &BStr,
        diff: HistoryDiff,
    ) -> Result<Vec<ShowObject>, Error> {
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let mut shown = Vec::new();
        let mut id = self.resolve(revision)?;
        let mut label = revision.to_vec();
        for _ in 0..64 {
            let (kind, data) = objects.read(id)?;
            match kind {
                ObjectKind::Commit => {
                    let mut parents = commit_parents(&data, self.object_hash())?;
                    if self
                        .history_boundaries(&common, GraphLimits::default())?
                        .contains(&id)
                    {
                        parents.clear();
                    }
                    shown.push(ShowObject::Commit(self.history_entry(
                        &common,
                        id,
                        data,
                        parents.clone(),
                        &parents[..parents.len().min(1)],
                        &[],
                        diff,
                    )?));
                }
                ObjectKind::Tag => {
                    id = object_link(&data, b"object ", self.object_hash())?;
                    label = id.to_string().into_bytes();
                    shown.push(ShowObject::Tag { data });
                    continue;
                }
                ObjectKind::Blob => shown.push(ShowObject::Blob(data)),
                ObjectKind::Tree => {
                    let entries = decode_tree(&data, self.object_hash())?
                        .into_iter()
                        .map(|entry| {
                            (
                                entry.name.to_vec(),
                                entry.mode == rgit_kernel::tree::TreeMode::Tree,
                            )
                        })
                        .collect();
                    shown.push(ShowObject::Tree {
                        revision: label,
                        entries,
                    });
                }
            }
            return Ok(shown);
        }
        Err(Error::PeelLimit)
    }

    #[allow(clippy::too_many_arguments)]
    fn history_entry(
        &self,
        common: &Anchor,
        id: ObjectId,
        data: Vec<u8>,
        display_parents: Vec<ObjectId>,
        parents: &[ObjectId],
        paths: &[Vec<u8>],
        diff: HistoryDiff,
    ) -> Result<HistoryEntry, Error> {
        let patch = if diff != HistoryDiff::None && parents.len() <= 1 {
            self.compare_trees(common, parents.first().copied(), id, paths, diff)?
        } else {
            CommitDiff::default()
        };
        Ok(HistoryEntry {
            id,
            abbreviation: self.abbreviate(id)?,
            data,
            display_parents,
            diff: patch,
        })
    }

    pub fn abbreviate(&self, id: ObjectId) -> Result<String, Error> {
        self.abbreviate_to(id, None)
    }

    pub fn abbreviate_to(&self, id: ObjectId, length: Option<usize>) -> Result<String, Error> {
        let full = id.to_string();
        let configured = self.config_value("core.abbrev");
        let min = length
            .or_else(|| {
                configured
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    .and_then(|value| match value {
                        "no" => Some(full.len()),
                        number => number.parse::<usize>().ok(),
                    })
            })
            .unwrap_or(7)
            .clamp(4, full.len());
        let db = self.inner.object_database()?;
        let mut session = crate::store::odb::ReadSession::new(&db);
        for len in min..full.len() {
            match session.resolve_prefix(&full.as_bytes()[..len]) {
                Ok(Some(found)) if found == id.oid() => return Ok(full[..len].to_owned()),
                Ok(_) | Err(crate::store::Error::Malformed("ambiguous abbreviated object ID")) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(full)
    }

    pub(crate) fn compare_trees(
        &self,
        common: &Anchor,
        old: Option<ObjectId>,
        new: ObjectId,
        paths: &[Vec<u8>],
        style: HistoryDiff,
    ) -> Result<CommitDiff, Error> {
        let old = old
            .map(|id| self.tree_entries_at(common, id))
            .transpose()?
            .unwrap_or_default();
        let new = self.tree_entries_at(common, new)?;
        let map = |entries: Vec<IndexEntry>| {
            entries
                .into_iter()
                .map(|entry| (entry.path.clone(), entry))
                .collect::<BTreeMap<_, _>>()
        };
        let (old, new) = (map(old), map(new));
        let paths = old
            .keys()
            .chain(new.keys())
            .filter(|path| matches_paths(paths, path))
            .collect::<BTreeSet<_>>();
        let mut result = CommitDiff::default();
        let mut objects = InspectionObjects::new(self, common)?;
        for path in paths {
            let (old, new) = (old.get(path), new.get(path));
            if old == new {
                continue;
            }
            let mut version = |entry: &IndexEntry| {
                if entry.mode == 0o160000 {
                    return Err(Error::UnsupportedCapability("gitlink history diff"));
                }
                let (kind, data) = objects.read(entry.id)?;
                if kind != ObjectKind::Blob {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Blob,
                        actual: kind,
                    });
                }
                Ok(Version {
                    mode: entry.mode,
                    id: entry.id,
                    data,
                })
            };
            let (old, new) = (
                old.map(&mut version).transpose()?,
                new.map(&mut version).transpose()?,
            );
            if style == HistoryDiff::Patch {
                if old
                    .as_ref()
                    .zip(new.as_ref())
                    .is_some_and(|(a, b)| a.mode & 0o170000 != b.mode & 0o170000)
                {
                    render_patch(&mut result.patch, path, old.as_ref(), None)?;
                    render_patch(&mut result.patch, path, None, new.as_ref())?;
                } else {
                    render_patch(&mut result.patch, path, old.as_ref(), new.as_ref())?;
                }
            } else {
                result
                    .stats
                    .push(file_stat(path.clone(), old.as_ref(), new.as_ref()));
            }
        }
        Ok(result)
    }
}

pub(crate) fn file_stat(path: Vec<u8>, old: Option<&Version>, new: Option<&Version>) -> FileStat {
    fn data(version: Option<&Version>) -> &[u8] {
        version.map_or(&[], |version| &version.data)
    }
    let (before, after) = (data(old), data(new));
    let mut stat = FileStat {
        path,
        insertions: 0,
        deletions: 0,
        binary_sizes: None,
    };
    if before == after {
        return stat;
    }
    if before
        .iter()
        .take(8000)
        .chain(after.iter().take(8000))
        .any(|byte| *byte == 0)
    {
        stat.binary_sizes = Some((before.len(), after.len()));
    } else {
        for line in similar::TextDiff::from_lines(before, after).iter_all_changes() {
            match line.tag() {
                similar::ChangeTag::Insert => stat.insertions += 1,
                similar::ChangeTag::Delete => stat.deletions += 1,
                similar::ChangeTag::Equal => {}
            }
        }
    }
    stat
}

fn graph_parents(
    parents: &[ObjectId],
    visible: &HashMap<ObjectId, (Vec<ObjectId>, bool)>,
) -> Result<Vec<ObjectId>, Error> {
    let mut graph_parents = Vec::new();
    for &parent in parents {
        let mut current = parent;
        for offset in 0..=visible.len() {
            if offset == visible.len() {
                return Err(store_corrupt("Cyclic simplified commit history"));
            }
            match visible.get(&current) {
                Some((_, true)) => {
                    if !graph_parents.contains(&current) {
                        graph_parents.push(current);
                    }
                    break;
                }
                Some((parents, false)) if parents.len() == 1 => current = parents[0],
                _ => break,
            }
        }
    }
    Ok(graph_parents)
}

pub(crate) fn validate_pathspecs(paths: &[Vec<u8>]) -> Result<(), Error> {
    for path in paths {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if path == b"." {
            continue;
        }
        if path.starts_with(b":") || path.iter().any(|byte| b"*?[".contains(byte)) {
            return Err(Error::UnsupportedCapability("glob or magic pathspec"));
        }
        crate::inspection::validate_path(path)?;
    }
    Ok(())
}

pub(crate) fn matches_path(spec: &[u8], path: &[u8]) -> bool {
    let trailing = spec.ends_with(b"/");
    let spec = spec.strip_suffix(b"/").unwrap_or(spec);
    spec == b"."
        || (!trailing && path == spec)
        || path
            .strip_prefix(spec)
            .is_some_and(|tail| tail.starts_with(b"/"))
}

fn matches_paths(paths: &[Vec<u8>], path: &[u8]) -> bool {
    paths.is_empty() || paths.iter().any(|spec| matches_path(spec, path))
}
