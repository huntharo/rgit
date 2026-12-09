//! Attribute lines by carrying matching spans back through their commit parents.

use std::{
    collections::{HashMap, HashSet},
    ops::{Range, RangeInclusive},
    sync::Arc,
};

use rgit_kernel::tree::TreeMode;
use similar::{Algorithm, DiffOp, capture_diff_slices};

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    diff::WorktreeRead,
    inspection::{InspectionObjects, decode_tree, store_corrupt, validate_path},
    log_show::Commit,
};

pub struct Blame {
    pub origins: Vec<Origin>,
    pub lines: Vec<Line>,
}

pub struct Origin {
    pub id: ObjectId,
    pub path: Vec<u8>,
    pub commit: Option<Vec<u8>>,
    pub boundary: bool,
    pub previous: Option<(ObjectId, Vec<u8>)>,
}

pub struct Line {
    pub origin: usize,
    pub original: usize,
    pub final_number: usize,
    pub text: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Source {
    commit: ObjectId,
    path: Vec<u8>,
}

struct Revision {
    tree: ObjectId,
    parents: Vec<ObjectId>,
    data: Vec<u8>,
}

struct File {
    id: ObjectId,
    data: Vec<u8>,
    lines: Vec<Range<usize>>,
}

impl File {
    fn new(id: ObjectId, data: Vec<u8>) -> Result<Self, Error> {
        if data.contains(&0) {
            return Err(Error::UnsupportedCapability("blaming binary content"));
        }
        let mut start = 0;
        let mut lines = Vec::new();
        for line in data.split_inclusive(|&b| b == b'\n') {
            let end = start + line.len();
            lines.push(start..end);
            start = end;
        }
        if lines.len() > 1_000_000 {
            return Err(store_corrupt("Blame line count limit exceeded"));
        }
        Ok(Self { id, data, lines })
    }

    fn line(&self, i: usize) -> &[u8] {
        &self.data[self.lines[i].clone()]
    }
}

impl Repository {
    /// Blame committed data, using the tracked worktree file when no revision is provided.
    pub fn blame(
        &self,
        revision: Option<&BStr>,
        path: &[u8],
        range: Option<RangeInclusive<usize>>,
    ) -> Result<Blame, Error> {
        Ok(self.blame_with_work(revision, path, range)?.0)
    }

    fn blame_with_work(
        &self,
        revision: Option<&BStr>,
        path: &[u8],
        range: Option<RangeInclusive<usize>>,
    ) -> Result<(Blame, usize), Error> {
        use std::collections::hash_map::Entry;

        validate_path(path)?;
        self.inspection_execution_policy()?;
        for config in std::iter::once(self.inner.config()).chain(self.inner.worktree_config()) {
            if config
                .entries()
                .iter()
                .any(|entry| entry.section.as_ref() == b"diff" && entry.name == b"textconv")
            {
                return Err(Error::UnsupportedCapability("blame text conversion"));
            }
        }
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let shallow = self.history_boundaries(&common, limits)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let tip = self.commit_id(revision.unwrap_or(BStr::new(b"HEAD")))?;
        let root = read_commit(&mut objects, tip, &shallow)?;
        let committed = find_file(&mut objects, root.tree, path)?
            .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
        let committed_id = regular_file(committed)?;
        let mut blame = Blame {
            origins: Vec::new(),
            lines: Vec::new(),
        };
        let mut revisions = HashMap::from([(tip, root)]);
        let mut cached_files: HashMap<ObjectId, Arc<File>> = HashMap::new();
        let mut byte_count = 0;
        let mut link_count = 0usize;
        let committed = read_file(
            &mut objects,
            &mut cached_files,
            committed_id,
            &mut byte_count,
        )?;
        let tip_file = if revision.is_none() && self.work_dir().is_some() {
            let entries = self.index_entries()?;
            let entry = entries
                .iter()
                .find(|entry| entry.stage == 0 && entry.path == path)
                .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
            let anchor = self.worktree_anchor()?;
            let mut reader =
                WorktreeRead::new(self, &anchor, &common, &entries, std::iter::empty())?;
            let version = reader
                .blame_version(entry)?
                .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
            Arc::new(File::new(version.id, version.data)?)
        } else {
            Arc::clone(&committed)
        };
        let slice = if let Some(range) = range {
            let (first, last) = range.into_inner();
            if first < 1 || first > last || last > tip_file.lines.len() {
                return Err(Error::UnsupportedCapability("blame range outside file"));
            }
            first - 1..last
        } else {
            0..tip_file.lines.len()
        };
        let mut owners = vec![None; slice.len()];
        let mut claims: Vec<_> = slice.clone().map(|i| (i, i)).collect();
        if tip_file.id != committed.id {
            let mapping = line_matches(&committed, &tip_file)?;
            let origin = blame.origins.len();
            blame.origins.push(Origin {
                id: ObjectId::null(self.object_hash()),
                path: path.to_vec(),
                commit: None,
                boundary: false,
                previous: Some((tip, path.to_vec())),
            });
            claims.retain_mut(|(source, destination)| {
                if let Some(parent) = mapping[*source] {
                    *source = parent;
                    true
                } else {
                    owners[*destination - slice.start] = Some((origin, *source));
                    false
                }
            });
        }

        let mut pending = vec![(
            Source {
                commit: tip,
                path: path.to_vec(),
            },
            committed,
            claims,
        )];
        let mut origins = HashMap::new();
        let mut tree_paths = HashMap::new();
        let mut steps = 0usize;
        while let Some((source, file, mut claims)) = pending.pop() {
            if claims.is_empty() {
                continue;
            }
            steps = steps.saturating_add(claims.len());
            if steps > 64_000_000 {
                return Err(store_corrupt("Blame line traversal limit exceeded"));
            }
            let revision = &revisions[&source.commit];
            let tree = revision.tree;
            let parents = revision.parents.clone();
            let mut candidates = Vec::new();
            for parent in &parents {
                let current_count = revisions.len();
                let previous = match revisions.entry(*parent) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let revision = read_commit(&mut objects, *parent, &shallow)?;
                        byte_count = byte_count.saturating_add(revision.data.len());
                        if current_count >= limits.max_commits || byte_count > 512 * 1024 * 1024 {
                            return Err(store_corrupt("Blame history limit exceeded"));
                        }
                        entry.insert(revision)
                    }
                };
                link_count += 1;
                if link_count > limits.max_parent_links {
                    return Err(store_corrupt("Blame parent link limit exceeded"));
                }
                let paths: &mut HashMap<Vec<u8>, Option<(TreeMode, ObjectId)>> =
                    tree_paths.entry(previous.tree).or_default();
                let parent_file = if let Some(&entry) = paths.get(&source.path) {
                    entry
                } else {
                    let entry = find_file(&mut objects, previous.tree, &source.path)?;
                    paths.insert(source.path.clone(), entry);
                    entry
                };
                let candidate = match parent_file {
                    Some(entry) => Some((source.path.clone(), regular_file(entry)?)),
                    None => {
                        let candidates = rename_candidates(self, &common, tree, previous.tree)?;
                        renamed_file(&mut objects, &file, candidates, &mut byte_count)?
                    }
                };
                if let Some((path, id)) = candidate {
                    candidates.push((
                        Source {
                            commit: *parent,
                            path,
                        },
                        id,
                    ));
                }
            }
            if let Some((parent, _)) = candidates.iter().find(|(_, id)| *id == file.id) {
                pending.push((parent.clone(), file, claims));
                continue;
            }
            for (parent, id) in &candidates {
                if claims.is_empty() {
                    break;
                }
                let previous = read_file(&mut objects, &mut cached_files, *id, &mut byte_count)?;
                let mapping = line_matches(&previous, &file)?;
                let mut passed = Vec::new();
                claims.retain(|&(line, destination)| {
                    if let Some(parent_line) = mapping[line] {
                        passed.push((parent_line, destination));
                        false
                    } else {
                        true
                    }
                });
                pending.push((parent.clone(), previous, passed));
            }
            if !claims.is_empty() {
                let origin = *origins.entry(source.clone()).or_insert_with(|| {
                    let index = blame.origins.len();
                    blame.origins.push(Origin {
                        id: source.commit,
                        path: source.path,
                        commit: Some(revisions[&source.commit].data.clone()),
                        boundary: parents.is_empty(),
                        previous: candidates
                            .first()
                            .map(|(source, _)| (source.commit, source.path.clone())),
                    });
                    index
                });
                for (line, destination) in claims {
                    owners[destination - slice.start] = Some((origin, line));
                }
            }
        }
        for (i, owner) in slice.zip(owners) {
            let (origin, original) = owner.ok_or_else(|| store_corrupt("Unassigned blame line"))?;
            blame.lines.push(Line {
                origin,
                original: original + 1,
                final_number: i + 1,
                text: tip_file.line(i).to_vec(),
            });
        }
        Ok((blame, steps))
    }
}

fn read_commit(
    objects: &mut InspectionObjects,
    id: ObjectId,
    shallow: &HashSet<ObjectId>,
) -> Result<Revision, Error> {
    let (actual, data) = objects.read(id)?;
    if actual != ObjectKind::Commit {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Commit,
            actual,
        });
    }
    let commit = Commit::parse(&data, id.kind())?;
    let parents = if shallow.contains(&id) {
        Vec::new()
    } else {
        commit.parents
    };
    Ok(Revision {
        tree: commit.tree,
        parents,
        data,
    })
}

fn find_file(
    objects: &mut InspectionObjects,
    mut tree: ObjectId,
    path: &[u8],
) -> Result<Option<(TreeMode, ObjectId)>, Error> {
    let mut components = path.split(|&b| b == b'/').peekable();
    while let Some(name) = components.next() {
        let (actual, data) = objects.read(tree)?;
        if actual != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual,
            });
        }
        let Some(entry) = decode_tree(&data, tree.kind())?
            .into_iter()
            .find(|entry| entry.name == name)
        else {
            return Ok(None);
        };
        if components.peek().is_none() {
            return Ok(Some((entry.mode, entry.oid.into())));
        }
        if entry.mode != TreeMode::Tree {
            return Ok(None);
        }
        tree = entry.oid.into();
    }
    Ok(None)
}

fn regular_file((mode, id): (TreeMode, ObjectId)) -> Result<ObjectId, Error> {
    if !matches!(mode, TreeMode::File | TreeMode::Executable) {
        return Err(Error::UnsupportedCapability(
            "blame requires a regular file",
        ));
    }
    Ok(id)
}

fn rename_candidates(
    repo: &Repository,
    common: &crate::fsx::Anchor,
    child: ObjectId,
    parent: ObjectId,
) -> Result<Vec<crate::IndexEntry>, Error> {
    let child = repo.tree_entries_at(common, child)?;
    let mut current = child.iter().peekable();
    let mut candidates = Vec::new();
    for entry in repo.tree_entries_at(common, parent)? {
        while current.peek().is_some_and(|other| other.path < entry.path) {
            current.next();
        }
        if matches!(entry.mode, 0o100644 | 0o100755)
            && current.peek().is_none_or(|other| other.path != entry.path)
        {
            candidates.push(entry);
        }
    }
    Ok(candidates)
}

fn renamed_file(
    objects: &mut InspectionObjects,
    file: &File,
    candidates: Vec<crate::IndexEntry>,
    bytes: &mut usize,
) -> Result<Option<(Vec<u8>, ObjectId)>, Error> {
    if let Some(entry) = candidates.iter().find(|entry| entry.id == file.id) {
        return Ok(Some((entry.path.clone(), entry.id)));
    }
    if candidates.len() > 128 {
        return Err(Error::UnsupportedHistory("blame rename candidate limit"));
    }
    let mut best = None;
    let mut score = 0usize;
    for entry in candidates {
        let (actual, data) = objects.read(entry.id)?;
        if actual != ObjectKind::Blob {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Blob,
                actual,
            });
        }
        *bytes = bytes.saturating_add(data.len());
        if *bytes > 512 * 1024 * 1024 {
            return Err(store_corrupt("Blame content limit exceeded"));
        }
        let size = file.data.len().max(data.len());
        if size == 0 || file.data.len().min(data.len()) < size.div_ceil(2) || data.contains(&0) {
            continue;
        }
        let old = File::new(entry.id, data)?;
        let retained = line_matches(&old, file)?
            .into_iter()
            .flatten()
            .map(|i| old.lines[i].len())
            .sum::<usize>();
        let similarity = retained.saturating_mul(10_000) / size;
        if similarity >= 5000 && similarity > score {
            best = Some((entry.path, entry.id));
            score = similarity;
        }
    }
    Ok(best)
}

fn read_file(
    objects: &mut InspectionObjects,
    cache: &mut HashMap<ObjectId, Arc<File>>,
    id: ObjectId,
    bytes: &mut usize,
) -> Result<Arc<File>, Error> {
    use std::collections::hash_map::Entry;
    Ok(match cache.entry(id) {
        Entry::Occupied(entry) => Arc::clone(entry.get()),
        Entry::Vacant(entry) => {
            let (actual, data) = objects.read(id)?;
            if actual != ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual,
                });
            }
            *bytes = bytes.saturating_add(data.len());
            if *bytes > 512 * 1024 * 1024 {
                return Err(store_corrupt("Blame content limit exceeded"));
            }
            Arc::clone(entry.insert(Arc::new(File::new(id, data)?)))
        }
    })
}

fn line_matches(old: &File, new: &File) -> Result<Vec<Option<usize>>, Error> {
    let (a, b) = (old.lines.len(), new.lines.len());
    let mut mapping = vec![None; b];
    let common = a.min(b);
    let front = (0..common)
        .take_while(|&i| old.line(i) == new.line(i))
        .count();
    let back = (0..common - front)
        .take_while(|&i| old.line(a - i - 1) == new.line(b - i - 1))
        .count();
    for (i, slot) in mapping[..front].iter_mut().enumerate() {
        *slot = Some(i);
    }
    for (i, slot) in mapping[b - back..].iter_mut().enumerate() {
        *slot = Some(a - back + i);
    }
    if (a - front - back).saturating_mul(b - front - back) > 16_000_000 {
        return Err(store_corrupt("Blame line alignment limit exceeded"));
    }
    let old: Vec<_> = (front..a - back).map(|i| old.line(i)).collect();
    let new: Vec<_> = (front..b - back).map(|i| new.line(i)).collect();
    for op in capture_diff_slices(Algorithm::Myers, &old, &new) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for offset in 0..len {
                mapping[front + new_index + offset] = Some(front + old_index + offset);
            }
        }
    }
    Ok(mapping)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, process::Command};

    fn git(root: &Path, args: &[&str]) -> Result<(), Error> {
        let output = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("missing-config"))
            .env("GIT_CONFIG_COUNT", "0")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .args(args)
            .output()?;
        assert!(output.status.success(), "{args:?}: {output:?}");
        Ok(())
    }

    #[test]
    fn blame_line_tracking_scales_with_the_number_of_claims() -> Result<(), Error> {
        for count in [10, 100, 1_000] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let source = (0..count)
                .map(|n| format!("original {n:04}\n"))
                .collect::<String>();
            let split = source.len() / 2;
            let edited = format!("{}new line\n{}", &source[..split], &source[split..]);
            fs::write(root.join("file"), source)?;
            git(root, &["add", "file"])?;
            git(root, &["commit", "-qm", "original"])?;
            fs::write(root.join("file"), edited)?;
            git(root, &["commit", "-qam", "insert"])?;
            let repo = Repository::discover(root)?;
            let (blame, visits) = repo.blame_with_work(Some(BStr::new(b"HEAD")), b"file", None)?;
            assert_eq!(blame.lines.len(), count + 1);
            let inserted = &blame.lines[count / 2];
            assert_eq!(inserted.text, b"new line\n");
            assert!(!blame.origins[inserted.origin].boundary);
            assert_eq!(
                blame
                    .lines
                    .iter()
                    .filter(|line| blame.origins[line.origin].boundary)
                    .count(),
                count
            );
            eprintln!("{count} retained lines: {visits} claim visits");
            assert_eq!(visits, 2 * count + 1);
        }
        Ok(())
    }
}
