//! Attribute lines by carrying matching spans back through their commit parents.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ops::{Range, RangeInclusive},
    sync::Arc,
};

use rgit_kernel::tree::TreeMode;
use similar::{Algorithm, DiffOp, capture_diff_slices};

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    diff::WorktreeRead,
    diff_options::DiffAlgorithm,
    inspection::{InspectionObjects, find_tree_entry, store_corrupt, validate_path},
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
    /// An explicit range boundary is still shown with --root.
    pub range_boundary: bool,
    pub previous: Option<(ObjectId, Vec<u8>)>,
    /// For the synthetic uncommitted origin, the `--contents` source label.
    /// `None` means the tracked worktree file.
    pub contents: Option<Vec<u8>>,
}

pub struct Line {
    pub origin: usize,
    pub original: usize,
    pub final_number: usize,
    pub text: Vec<u8>,
    /// The line passed through an ignored revision to an older commit.
    pub ignored: bool,
    /// An ignored revision changed the line and no older line resembled it.
    pub unblamable: bool,
}

/// Replacement final contents, as `blame --contents <file>`.
pub struct Contents {
    pub data: Vec<u8>,
    /// Shown in the synthetic summary, normally the user-supplied file name.
    pub label: Vec<u8>,
}

/// Attribution controls beyond the plain line-diff walk.
#[derive(Default)]
pub struct BlameOptions {
    /// Follow lines from the start of the range toward its tip.
    pub reverse: bool,
    pub first_parent: bool,
    pub range: Option<RangeInclusive<usize>>,
    /// Commits whose changes are attributed to their first parent instead.
    pub ignore_revs: HashSet<ObjectId>,
    /// `-w`: compare lines with all whitespace removed.
    pub ignore_whitespace: bool,
    /// `-M[<num>]`: minimum alphanumeric bytes in a block moved within a file.
    pub moves: Option<usize>,
    /// `-C[<num>]` given 1-3 times, with the minimum alphanumeric bytes.
    pub copies: Option<(u8, usize)>,
    pub contents: Option<Contents>,
    /// The line alignment, from `--diff-algorithm`, `--minimal` or
    /// `diff.algorithm`.
    pub diff_algorithm: crate::diff_options::DiffAlgorithm,
    /// `--no-textconv`: blame raw blob bytes even where a text conversion
    /// driver is configured. rgit never runs a textconv program.
    pub no_textconv: bool,
}

/// Default `-M` threshold, in alphanumeric bytes.
pub const DEFAULT_MOVE_SCORE: usize = 20;
/// Default `-C` threshold, in alphanumeric bytes.
pub const DEFAULT_COPY_SCORE: usize = 40;

const IGNORED: u8 = 1;
const UNBLAMABLE: u8 = 2;
const MAX_COPY_SOURCES: usize = 4096;
const BLOCK_WORK_LIMIT: usize = 64_000_000;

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

    fn keys(&self, whitespace: bool) -> Vec<Cow<'_, [u8]>> {
        (0..self.lines.len())
            .map(|i| line_key(self.line(i), whitespace))
            .collect()
    }
}

fn line_key(line: &[u8], whitespace: bool) -> Cow<'_, [u8]> {
    if whitespace {
        Cow::Owned(
            line.iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect(),
        )
    } else {
        Cow::Borrowed(line)
    }
}

/// A claim follows one final line back through history: `(line, destination)`
/// where `line` indexes the file currently held responsible.
type Claim = (usize, usize);

struct Walk<'a> {
    options: &'a BlameOptions,
    marks: Vec<u8>,
    first: usize,
    block_work: usize,
}

impl Walk<'_> {
    fn mark(&mut self, destination: usize, flag: u8) {
        self.marks[destination - self.first] |= flag;
    }

    /// Pass claims that a line diff or an in-file move can explain.
    fn pass(
        &mut self,
        previous: &File,
        file: &File,
        claims: &mut Vec<Claim>,
    ) -> Result<Vec<Claim>, Error> {
        let mapping = line_matches(
            previous,
            file,
            self.options.ignore_whitespace,
            self.options.diff_algorithm,
        )?;
        let mut passed = Vec::new();
        claims.retain(|&(line, destination)| {
            if let Some(parent_line) = mapping[line] {
                passed.push((parent_line, destination));
                false
            } else {
                true
            }
        });
        let moves = self
            .options
            .moves
            .or(self.options.copies.map(|_| DEFAULT_MOVE_SCORE));
        if let Some(threshold) = moves
            && !claims.is_empty()
        {
            passed.extend(self.blocks(previous, file, claims, threshold)?);
        }
        Ok(passed)
    }

    /// Move claims onto the best-scoring identical blocks of `source`.
    fn blocks(
        &mut self,
        source: &File,
        file: &File,
        claims: &mut Vec<Claim>,
        threshold: usize,
    ) -> Result<Vec<Claim>, Error> {
        let whitespace = self.options.ignore_whitespace;
        let source_keys = source.keys(whitespace);
        let mut index: HashMap<&[u8], Vec<usize>> = HashMap::new();
        for (i, key) in source_keys.iter().enumerate() {
            index.entry(key.as_ref()).or_default().push(i);
        }
        claims.sort_unstable();
        let lines: Vec<usize> = claims.iter().map(|&(line, _)| line).collect();
        let keys: Vec<Cow<'_, [u8]>> = lines
            .iter()
            .map(|&line| line_key(file.line(line), whitespace))
            .collect();
        let score: Vec<usize> = lines
            .iter()
            .map(|&line| {
                file.line(line)
                    .iter()
                    .filter(|b| b.is_ascii_alphanumeric())
                    .count()
            })
            .collect();
        let mut assigned: Vec<Option<usize>> = vec![None; lines.len()];
        // Each run is a maximal stretch of consecutive unexplained lines.
        let mut runs = Vec::new();
        let mut start = 0;
        for i in 1..=lines.len() {
            if i == lines.len() || lines[i] != lines[i - 1] + 1 {
                runs.push(start..i);
                start = i;
            }
        }
        while let Some(run) = runs.pop() {
            if run.is_empty() {
                continue;
            }
            let mut best: Option<(usize, usize, usize, usize)> = None;
            for i in run.clone() {
                let Some(positions) = index.get(keys[i].as_ref()) else {
                    continue;
                };
                for &position in positions {
                    let mut length = 0;
                    let mut total = 0;
                    while i + length < run.end
                        && position + length < source_keys.len()
                        && keys[i + length] == source_keys[position + length]
                    {
                        total += score[i + length];
                        length += 1;
                    }
                    self.block_work = self.block_work.saturating_add(length.max(1));
                    if self.block_work > BLOCK_WORK_LIMIT {
                        return Err(Error::UnsupportedHistory("blame copy detection limit"));
                    }
                    if best.is_none_or(|(_, _, _, score)| total > score) {
                        best = Some((i, position, length, total));
                    }
                }
            }
            let Some((i, position, length, total)) = best else {
                continue;
            };
            if total < threshold || length == 0 {
                continue;
            }
            for offset in 0..length {
                assigned[i + offset] = Some(position + offset);
            }
            runs.push(run.start..i);
            runs.push(i + length..run.end);
        }
        let mut passed = Vec::new();
        let mut kept = Vec::new();
        for (claim, target) in claims.iter().zip(assigned) {
            match target {
                Some(line) => passed.push((line, claim.1)),
                None => kept.push(*claim),
            }
        }
        *claims = kept;
        Ok(passed)
    }

    /// Attribute an ignored revision's remaining lines to similar parent lines.
    fn guess(
        &mut self,
        previous: &File,
        file: &File,
        claims: &mut Vec<Claim>,
    ) -> Result<Vec<Claim>, Error> {
        let mapping = line_matches(
            previous,
            file,
            self.options.ignore_whitespace,
            self.options.diff_algorithm,
        )?;
        let guesses = guess_lines(previous, file, &mapping);
        let mut passed = Vec::new();
        let mut kept = Vec::new();
        for &(line, destination) in claims.iter() {
            match guesses[line] {
                Some(parent_line) => {
                    self.mark(destination, IGNORED);
                    passed.push((parent_line, destination));
                }
                None => kept.push((line, destination)),
            }
        }
        *claims = kept;
        Ok(passed)
    }
}

/// Map each line inside a changed hunk to the most similar parent line of
/// the same hunk. Lines of a pure insertion may borrow an adjacent parent
/// line that shares character pairs with them.
fn guess_lines(previous: &File, file: &File, mapping: &[Option<usize>]) -> Vec<Option<usize>> {
    let mut guesses = vec![None; mapping.len()];
    let mut n0 = 0;
    while n0 < mapping.len() {
        if mapping[n0].is_some() {
            n0 += 1;
            continue;
        }
        let mut n1 = n0;
        while n1 < mapping.len() && mapping[n1].is_none() {
            n1 += 1;
        }
        let o0 = if n0 == 0 {
            0
        } else {
            mapping[n0 - 1].map_or(0, |line| line + 1)
        };
        let o1 = mapping
            .get(n1)
            .copied()
            .flatten()
            .unwrap_or(previous.lines.len())
            .max(o0);
        if o0 == o1 {
            for (i, slot) in guesses.iter_mut().enumerate().take(n1).skip(n0) {
                let line = file.line(i);
                let mut best = None;
                let mut best_score = 0;
                for parent in [o0.checked_sub(1), (o0 < previous.lines.len()).then_some(o0)]
                    .into_iter()
                    .flatten()
                {
                    let score = similarity(line, previous.line(parent));
                    if score > best_score {
                        best = Some(parent);
                        best_score = score;
                    }
                }
                *slot = best;
            }
        } else {
            let (old, new) = (o1 - o0, n1 - n0);
            let mut lower = o0;
            for (i, slot) in guesses.iter_mut().enumerate().take(n1).skip(n0) {
                let line = file.line(i);
                let mut best = None;
                let mut best_score = 0;
                for parent in lower..o1 {
                    let score = similarity(line, previous.line(parent));
                    if score > best_score {
                        best = Some(parent);
                        best_score = score;
                    }
                }
                let parent =
                    best.unwrap_or_else(|| (o0 + (i - n0) * old / new).clamp(lower, o1 - 1));
                lower = parent;
                *slot = Some(parent);
            }
        }
        n0 = n1;
    }
    guesses
}

/// Shared byte pairs, counted as a multiset, ignoring the line terminator.
fn similarity(a: &[u8], b: &[u8]) -> usize {
    let trim = |line: &[u8]| line.strip_suffix(b"\n").unwrap_or(line).to_vec();
    let (a, b) = (trim(a), trim(b));
    if a.len() < 2 || b.len() < 2 {
        return 0;
    }
    let mut pairs: HashMap<[u8; 2], usize> = HashMap::new();
    for pair in a.windows(2) {
        *pairs.entry([pair[0], pair[1]]).or_default() += 1;
    }
    let mut shared = 0;
    for pair in b.windows(2) {
        if let Some(count) = pairs.get_mut(&[pair[0], pair[1]])
            && *count > 0
        {
            *count -= 1;
            shared += 1;
        }
    }
    shared
}

impl Repository {
    /// Blame committed data, using the tracked worktree file when no revision is provided.
    pub fn blame(
        &self,
        revision: Option<&BStr>,
        path: &[u8],
        range: Option<RangeInclusive<usize>>,
    ) -> Result<Blame, Error> {
        let options = BlameOptions {
            range,
            ..BlameOptions::default()
        };
        Ok(self.blame_with_work(revision, path, &options)?.0)
    }

    /// Blame with ignored revisions, whitespace, move, copy and contents controls.
    pub fn blame_with_options(
        &self,
        revision: Option<&BStr>,
        path: &[u8],
        options: &BlameOptions,
    ) -> Result<Blame, Error> {
        Ok(self.blame_with_work(revision, path, options)?.0)
    }

    /// Resolve `--ignore-rev <rev>` to the commit it names.
    pub fn blame_ignore_rev(&self, revision: &BStr) -> Result<ObjectId, Error> {
        let missing = || {
            Error::Other(
                format!(
                    "cannot find revision {} to ignore",
                    String::from_utf8_lossy(revision.as_ref())
                )
                .into(),
            )
        };
        let id = self.resolve(revision).map_err(|_| missing())?;
        let object = self.inner.object_database()?.read(id.oid())?;
        if ObjectKind::from(object.kind) != ObjectKind::Commit {
            return Err(Error::Other(
                format!("cannot find revision {id} to ignore").into(),
            ));
        }
        Ok(id)
    }

    /// Parse an ignore-revs file: one full object name per line. Text after
    /// `#` and surrounding whitespace are ignored.
    pub fn blame_ignore_revs_file(&self, data: &[u8]) -> Result<Vec<ObjectId>, Error> {
        let width = 2 * self.object_hash().byte_len();
        let mut ids = Vec::new();
        for line in data.split(|&b| b == b'\n') {
            let line = line
                .iter()
                .position(|&b| b == b'#')
                .map_or(line, |comment| &line[..comment])
                .trim_ascii();
            if line.is_empty() {
                continue;
            }
            if line.len() != width || !line.iter().all(u8::is_ascii_hexdigit) {
                return Err(Error::Other(
                    format!("invalid object name: {}", String::from_utf8_lossy(line)).into(),
                ));
            }
            ids.push(ObjectId::from_hex(line)?);
        }
        Ok(ids)
    }

    fn blame_with_work(
        &self,
        revision: Option<&BStr>,
        path: &[u8],
        options: &BlameOptions,
    ) -> Result<(Blame, usize), Error> {
        use std::collections::hash_map::Entry;

        validate_path(path)?;
        self.inspection_execution_policy()?;
        for config in std::iter::once(self.inner.config())
            .chain(self.inner.worktree_config())
            .filter(|_| !options.no_textconv)
        {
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
        let name: &[u8] = revision.map_or(b"HEAD".as_slice(), AsRef::as_ref);
        let mut children = HashMap::<ObjectId, Vec<ObjectId>>::new();
        let (tip, excluded, use_worktree) = if options.reverse {
            if revision.is_none() || options.contents.is_some() {
                return Err(Error::UnsupportedCapability(
                    "reverse blame requires a starting revision",
                ));
            }
            let (start, end) = name
                .windows(2)
                .position(|w| w == b"..")
                .map_or((name, b"HEAD".as_slice()), |i| (&name[..i], &name[i + 2..]));
            let start = self.commit_id(BStr::new(start))?;
            let end = self.commit_id(BStr::new(if end.is_empty() {
                b"HEAD".as_slice()
            } else {
                end
            }))?;
            // Reverse only edges reachable from the requested end. The
            // normal claim walk then starts at A and can only visit A's
            // descendants. Stop building the graph at A, even on merges.
            let mut graph = crate::rev_list::QueryWalk::new(self, limits)?;
            let mut seen = HashSet::new();
            let mut pending = vec![end];
            while let Some(child) = pending.pop() {
                if !seen.insert(child) || child == start {
                    continue;
                }
                for &parent in &graph.node(child)?.parents {
                    children.entry(parent).or_default().push(child);
                    pending.push(parent);
                    if options.first_parent {
                        break;
                    }
                }
            }
            if !seen.contains(&start) {
                return Err(Error::UnsupportedHistory(
                    "reverse blame start is not an ancestor",
                ));
            }
            (start, HashSet::new(), false)
        } else if let Some(at) = name.windows(2).position(|pair| pair == b"..") {
            let endpoint = |part: &[u8]| {
                self.commit_id(BStr::new(if part.is_empty() {
                    b"HEAD".as_slice()
                } else {
                    part
                }))
            };
            let start = endpoint(&name[..at])?;
            let tip = endpoint(&name[at + 2..])?;
            // Stop on every edge entering A's ancestry, including a side
            // branch that forked from an ancestor of A.
            let excluded = crate::rev_list::QueryWalk::new(self, limits)?.reachable([start])?;
            // When both ends resolve to the same commit there is no
            // positive revision left. Git uses the normal worktree tip.
            if start == tip {
                (self.commit_id(BStr::new(b"HEAD"))?, excluded, true)
            } else {
                (tip, excluded, false)
            }
        } else {
            (
                self.commit_id(BStr::new(name))?,
                HashSet::new(),
                revision.is_none(),
            )
        };
        let mut blame = Blame {
            origins: Vec::new(),
            lines: Vec::new(),
        };
        let mut revisions = HashMap::new();
        let mut cached_files = HashMap::new();
        let mut byte_count = 0usize;
        let mut link_count = 0usize;
        let mut parents = vec![tip];
        let working = if let Some(contents) = &options.contents {
            let id =
                crate::write::hash_object(self.object_hash(), ObjectKind::Blob, &contents.data)?;
            Some(Arc::new(File::new(id, contents.data.clone())?))
        } else if use_worktree && self.work_dir().is_some() {
            let entries = self.index_entries()?;
            let entry = entries
                .iter()
                .filter(|entry| entry.path == path)
                .min_by_key(|entry| match entry.stage {
                    0 | 2 => 0,
                    3 => 1,
                    _ => 2,
                })
                .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
            // A conflict stage supplies mode and path for the anchored
            // worktree read. Only actual commits can supply blame origins.
            if entry.stage != 0
                && let Some(heads) =
                    crate::store::read_optional(&self.git_dir_anchor()?, b"MERGE_HEAD", 64 * 1024)?
            {
                for line in heads.split(|&b| b == b'\n').filter(|line| !line.is_empty()) {
                    let id = ObjectId::from_hex(line)?;
                    if id.kind() != self.object_hash() || parents.len() >= 128 {
                        return Err(store_corrupt("Invalid blame merge parents"));
                    }
                    if !parents.contains(&id) {
                        parents.push(id);
                    }
                }
            }
            let anchor = self.worktree_anchor()?;
            let mut reader =
                WorktreeRead::new(self, &anchor, &common, &entries, std::iter::empty())?;
            let version = reader
                .blame_version(entry)?
                .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
            Some(Arc::new(File::new(version.id, version.data)?))
        } else {
            None
        };
        let mut sources = Vec::new();
        for commit in parents {
            let parent = read_commit(&mut objects, commit, &shallow)?;
            byte_count = byte_count.saturating_add(parent.data.len());
            if byte_count > 512 * 1024 * 1024 {
                return Err(store_corrupt("Blame history limit exceeded"));
            }
            if let Some(entry) = find_tree_entry(&mut objects, parent.tree, path)? {
                let file = read_file(
                    &mut objects,
                    &mut cached_files,
                    regular_file(entry)?,
                    &mut byte_count,
                )?;
                sources.push((
                    Source {
                        commit,
                        path: path.to_vec(),
                    },
                    file,
                ));
                revisions.insert(commit, parent);
            }
        }
        if sources.is_empty() && options.contents.is_some() {
            return Err(Error::InvalidPath(path.to_vec()));
        }
        let tip_file = working
            .or_else(|| sources.first().map(|(_, file)| Arc::clone(file)))
            .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
        let slice = if let Some(range) = options.range.clone() {
            let (first, last) = range.into_inner();
            if first < 1 || first > last || last > tip_file.lines.len() {
                return Err(Error::UnsupportedCapability("blame range outside file"));
            }
            first - 1..last
        } else {
            0..tip_file.lines.len()
        };
        let mut walk = Walk {
            options,
            marks: vec![0; slice.len()],
            first: slice.start,
            block_work: 0,
        };
        let mut owners = vec![None; slice.len()];
        let mut claims: Vec<_> = slice.clone().map(|i| (i, i)).collect();
        let mut pending = Vec::new();
        let previous = sources
            .first()
            .map(|(source, _)| (source.commit, source.path.clone()));
        for (source, file) in sources {
            if claims.is_empty() {
                break;
            }
            let passed = if tip_file.id == file.id {
                std::mem::take(&mut claims)
            } else {
                walk.pass(&file, &tip_file, &mut claims)?
            };
            pending.push((source, file, passed));
        }
        if !claims.is_empty() {
            let origin = blame.origins.len();
            blame.origins.push(Origin {
                id: ObjectId::null(self.object_hash()),
                path: path.to_vec(),
                commit: None,
                boundary: false,
                range_boundary: false,
                previous,
                contents: options
                    .contents
                    .as_ref()
                    .map(|contents| contents.label.clone()),
            });
            for (source, destination) in claims {
                owners[destination - slice.start] = Some((origin, source));
            }
        }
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
            let range_boundary = excluded.contains(&source.commit);
            let parents = if options.reverse {
                children.get(&source.commit).cloned().unwrap_or_default()
            } else if range_boundary {
                Vec::new()
            } else {
                if options.first_parent {
                    revision.parents.first().copied().into_iter().collect()
                } else {
                    revision.parents.clone()
                }
            };
            let mut candidates = Vec::new();
            let mut parent_trees = Vec::new();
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
                parent_trees.push((*parent, previous.tree));
                link_count += 1;
                if link_count > limits.max_parent_links {
                    return Err(store_corrupt("Blame parent link limit exceeded"));
                }
                let paths: &mut HashMap<Vec<u8>, Option<(TreeMode, ObjectId)>> =
                    tree_paths.entry(previous.tree).or_default();
                let parent_file = if let Some(&entry) = paths.get(&source.path) {
                    entry
                } else {
                    let entry = find_tree_entry(&mut objects, previous.tree, &source.path)?;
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
            let mut loaded = Vec::new();
            for (parent, id) in &candidates {
                if claims.is_empty() {
                    break;
                }
                let previous = read_file(&mut objects, &mut cached_files, *id, &mut byte_count)?;
                let passed = walk.pass(&previous, &file, &mut claims)?;
                loaded.push(Arc::clone(&previous));
                pending.push((parent.clone(), previous, passed));
            }
            if let Some((level, threshold)) = options.copies
                && !claims.is_empty()
            {
                let created = candidates
                    .iter()
                    .all(|(candidate, _)| candidate.path != source.path);
                for (parent, parent_tree) in &parent_trees {
                    if claims.is_empty() {
                        break;
                    }
                    let sources = copy_sources(
                        self,
                        &common,
                        tree,
                        *parent_tree,
                        &source.path,
                        level >= 3 || (level >= 2 && created),
                    )?;
                    for (other, id) in sources {
                        if claims.is_empty() {
                            break;
                        }
                        let previous =
                            read_file(&mut objects, &mut cached_files, id, &mut byte_count)?;
                        let passed = walk.blocks(&previous, &file, &mut claims, threshold)?;
                        if !passed.is_empty() {
                            pending.push((
                                Source {
                                    commit: *parent,
                                    path: other,
                                },
                                previous,
                                passed,
                            ));
                        }
                    }
                }
            }
            if options.ignore_revs.contains(&source.commit) && !claims.is_empty() {
                if let (Some((parent, _)), Some(previous)) = (candidates.first(), loaded.first()) {
                    let passed = walk.guess(previous, &file, &mut claims)?;
                    pending.push((parent.clone(), Arc::clone(previous), passed));
                }
                for &(_, destination) in &claims {
                    walk.mark(destination, UNBLAMABLE);
                }
            }
            if !claims.is_empty() {
                let origin = *origins.entry(source.clone()).or_insert_with(|| {
                    let index = blame.origins.len();
                    blame.origins.push(Origin {
                        id: source.commit,
                        path: source.path,
                        commit: Some(revisions[&source.commit].data.clone()),
                        boundary: if options.reverse {
                            source.commit == tip
                        } else {
                            parents.is_empty()
                        },
                        range_boundary,
                        previous: candidates
                            .first()
                            .map(|(source, _)| (source.commit, source.path.clone())),
                        contents: None,
                    });
                    index
                });
                for (line, destination) in claims {
                    owners[destination - slice.start] = Some((origin, line));
                }
            }
        }
        for ((i, owner), mark) in slice.zip(owners).zip(walk.marks) {
            let (origin, original) = owner.ok_or_else(|| store_corrupt("Unassigned blame line"))?;
            blame.lines.push(Line {
                origin,
                original: original + 1,
                final_number: i + 1,
                text: tip_file.line(i).to_vec(),
                ignored: mark & IGNORED != 0,
                unblamable: mark & UNBLAMABLE != 0,
            });
        }
        Ok((blame, steps))
    }
}

/// Regular files of `parent` that `-C` may copy from, in path order.
fn copy_sources(
    repo: &Repository,
    common: &crate::fsx::Anchor,
    child: ObjectId,
    parent: ObjectId,
    path: &[u8],
    every_file: bool,
) -> Result<Vec<(Vec<u8>, ObjectId)>, Error> {
    let changed: HashMap<Vec<u8>, ObjectId> = if every_file {
        HashMap::new()
    } else {
        repo.tree_entries_at(common, child)?
            .into_iter()
            .map(|entry| (entry.path, entry.id))
            .collect()
    };
    let mut sources: Vec<_> = repo
        .tree_entries_at(common, parent)?
        .into_iter()
        .filter(|entry| {
            matches!(entry.mode, 0o100644 | 0o100755)
                && entry.path != path
                && (every_file || changed.get(&entry.path) != Some(&entry.id))
        })
        .map(|entry| (entry.path, entry.id))
        .collect();
    if sources.len() > MAX_COPY_SOURCES {
        return Err(Error::UnsupportedHistory("blame copy source limit"));
    }
    sources.sort();
    Ok(sources)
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
        let retained = line_matches(&old, file, false, DiffAlgorithm::Myers)?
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

/// Move each unmatched group as far down as equal lines allow, so a block of
/// changes ends where Git's compacted diff ends it. Insertions slide on the
/// new side and deletions on the old side; both keep the alignment minimal.
fn slide_down(mapping: &mut [Option<usize>], old: &[Cow<'_, [u8]>], new: &[Cow<'_, [u8]>]) {
    // A new line `start` is unmatched and the next matched line repeats it.
    let mut start = 0;
    while start < mapping.len() {
        if mapping[start].is_some() {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < mapping.len() && mapping[end].is_none() {
            end += 1;
        }
        if end < mapping.len() && new[start] == new[end] {
            mapping[start] = mapping[end].take();
            start += 1;
        } else {
            start = end;
        }
    }
    // An old line is unmatched before a matched old line with equal content.
    let mut owner = vec![None; old.len()];
    for (line, parent) in mapping.iter().enumerate() {
        if let Some(parent) = parent {
            owner[*parent] = Some(line);
        }
    }
    let mut start = 0;
    while start < owner.len() {
        if owner[start].is_some() {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < owner.len() && owner[end].is_none() {
            end += 1;
        }
        if end < owner.len() && old[start] == old[end] {
            if let Some(line) = owner[end].take() {
                mapping[line] = Some(start);
                owner[start] = Some(line);
            }
            start += 1;
        } else {
            start = end;
        }
    }
}

fn line_matches(
    old: &File,
    new: &File,
    whitespace: bool,
    algorithm: DiffAlgorithm,
) -> Result<Vec<Option<usize>>, Error> {
    let old_keys = old.keys(whitespace);
    let new_keys = new.keys(whitespace);
    let (a, b) = (old_keys.len(), new_keys.len());
    let mut mapping = vec![None; b];
    let common = a.min(b);
    let front = (0..common)
        .take_while(|&i| old_keys[i] == new_keys[i])
        .count();
    let back = (0..common - front)
        .take_while(|&i| old_keys[a - i - 1] == new_keys[b - i - 1])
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
    // The Myers alignment below is already minimal.
    if matches!(
        algorithm,
        DiffAlgorithm::Patience | DiffAlgorithm::Histogram
    ) {
        let ops = crate::diff_options::alignment::align(
            &old_keys[front..a - back],
            &new_keys[front..b - back],
            algorithm,
        );
        for op in ops {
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
        slide_down(&mut mapping, &old_keys, &new_keys);
        return Ok(mapping);
    }
    // Align the reversed middle so equal-cost choices keep later old lines,
    // deleting before inserting as Git's line diff does.
    let old: Vec<&[u8]> = old_keys[front..a - back]
        .iter()
        .rev()
        .map(AsRef::as_ref)
        .collect();
    let new: Vec<&[u8]> = new_keys[front..b - back]
        .iter()
        .rev()
        .map(AsRef::as_ref)
        .collect();
    let (old_len, new_len) = (old.len(), new.len());
    for op in capture_diff_slices(Algorithm::Myers, &old, &new) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for offset in 0..len {
                mapping[front + new_len - 1 - (new_index + offset)] =
                    Some(front + old_len - 1 - (old_index + offset));
            }
        }
    }
    slide_down(&mut mapping, &old_keys, &new_keys);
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
            let (blame, visits) =
                repo.blame_with_work(Some(BStr::new(b"HEAD")), b"file", &BlameOptions::default())?;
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
