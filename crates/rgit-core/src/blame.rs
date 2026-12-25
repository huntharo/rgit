//! Attribute lines by carrying matching spans back through their commit parents.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ops::{Range, RangeInclusive},
    sync::Arc,
};

use rgit_kernel::tree::TreeMode;
use similar::DiffOp;

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    diff::WorktreeRead,
    diff_options::DiffAlgorithm,
    inspection::{InspectionObjects, decode_tree, store_corrupt, validate_path},
    log_show::Commit,
    store::commit_graph::{BitSet, WalkGraph},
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
/// Readers resolving one look-ahead batch of tree paths.
#[cfg(unix)]
const BATCH_WORKERS: usize = 4;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Source {
    commit: ObjectId,
    path: Vec<u8>,
}

struct Revision {
    tree: ObjectId,
    parents: Vec<ObjectId>,
    graph_pos: Option<u32>,
    data: Option<Vec<u8>>,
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
        let rename_limit = match self.config_cow("diff.renamelimit") {
            None => 1000,
            Some(raw) => match crate::store::config_query::parse_integer(&raw) {
                Ok(0) => usize::MAX,
                Ok(n) if n < 0 => 1000,
                Ok(n) => usize::try_from(n).unwrap_or(usize::MAX),
                Err(_) => return Err(Error::UnsupportedCapability("diff.renameLimit")),
            },
        };
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let shallow = self.history_boundaries(&common, limits)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        objects.expect_long_walk();
        let hash = self.object_hash();
        let use_bloom =
            !options.reverse && self.config_bool("commitgraph.readchangedpaths")? != Some(false);
        let mut commit_graph = if shallow.is_empty()
            && self.config_bool("core.commitgraph")? != Some(false)
            && !objects.has_replacements()
        {
            WalkGraph::load_for_path(&common.sub(b"objects")?, hash, use_bloom.then_some(path))?
        } else {
            None
        };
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
            let end_ref = if end.is_empty() {
                b"HEAD".as_slice()
            } else {
                end
            };
            let endpoints = self.commit_ids(&[BStr::new(start), BStr::new(end_ref)])?;
            let (start, end) = (endpoints[0], endpoints[1]);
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
            let left = if name[..at].is_empty() {
                b"HEAD".as_slice()
            } else {
                &name[..at]
            };
            let right = if name[at + 2..].is_empty() {
                b"HEAD".as_slice()
            } else {
                &name[at + 2..]
            };
            let endpoints = self.commit_ids(&[BStr::new(left), BStr::new(right)])?;
            let (start, tip) = (endpoints[0], endpoints[1]);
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
            let tip = if revision.is_none() {
                if let Some(head) = self.inner.head_id()? {
                    let head_id = ObjectId::from(head);
                    // Only peel through commit_id if HEAD is not directly a commit.
                    if commit_graph
                        .as_ref()
                        .is_some_and(|g| g.position(head).is_some())
                    {
                        head_id
                    } else {
                        self.commit_id(BStr::new(b"HEAD"))?
                    }
                } else {
                    self.commit_id(BStr::new(b"HEAD"))?
                }
            } else if name == b"HEAD" {
                objects.head_commit(self)?
            } else {
                self.commit_id(BStr::new(name))?
            };
            (tip, HashSet::new(), revision.is_none())
        };
        let mut blame = Blame {
            origins: Vec::new(),
            lines: Vec::new(),
        };
        let mut revisions = HashMap::new();
        let mut graph_seen = BitSet::with_bits(commit_graph.as_ref().map_or(0, WalkGraph::len));
        let mut seen_commits = 0usize;
        let mut cached_files = HashMap::new();
        let mut tree_components = TreeEntryCache::new();
        #[cfg(unix)]
        let mut next_batch = 2048;
        let mut byte_count = 0usize;
        let mut link_count = 0usize;
        let mut parents = vec![tip];
        let working = if let Some(contents) = &options.contents {
            let id =
                crate::write::hash_object(self.object_hash(), ObjectKind::Blob, &contents.data)?;
            Some(Arc::new(File::new(id, contents.data.clone())?))
        } else if use_worktree && self.work_dir().is_some() {
            let index = self.read_index_view(&self.git_dir_anchor()?)?;
            let start = index.lower_bound(path);
            let entry = (start..start + 4)
                .filter_map(|pos| index.get(pos))
                .take_while(|row| row.path == path)
                .min_by_key(|row| match row.stage {
                    0 | 2 => 0,
                    3 => 1,
                    _ => 2,
                })
                .map(|row| row.to_index_entry())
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
            // Only `.gitattributes` along ancestor directories can affect `path`.
            let mut attr_entries = Vec::new();
            let mut push_attr = |attr_path: &[u8]| {
                if let Some(row) = index.stage_zero(attr_path)
                    && !row.intent_to_add
                    && row.mode & 0o170000 == 0o100000
                {
                    attr_entries.push(row.to_index_entry());
                }
            };
            push_attr(b".gitattributes");
            for (offset, &byte) in path.iter().enumerate() {
                if byte == b'/' {
                    let mut attr_path = Vec::with_capacity(offset + b"/.gitattributes".len());
                    attr_path.extend_from_slice(&path[..offset]);
                    attr_path.extend_from_slice(b"/.gitattributes");
                    push_attr(&attr_path);
                }
            }
            let anchor = self.worktree_anchor()?;
            let mut reader = WorktreeRead::new_lazy(self, &anchor, &common, attr_entries)?;
            reader.ensure_metadata(&entry.path)?;
            let version = reader
                .blame_version(&entry)?
                .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
            Some(Arc::new(File::new(version.id, version.data)?))
        } else {
            None
        };
        let mut sources = Vec::new();
        for commit in parents {
            let mut parent = read_commit(&mut objects, commit, &shallow)?;
            if let Some(graph) = &commit_graph
                && let Some(pos) = graph.position(commit.oid())
            {
                let matches = graph.tree(pos)? == parent.tree.oid()
                    && graph
                        .parents(pos)
                        .iter()
                        .map(|&p| graph.id(p))
                        .eq(parent.parents.iter().map(|p| p.oid()));
                if matches {
                    parent.graph_pos = Some(pos);
                } else {
                    commit_graph = None;
                }
            }
            byte_count = byte_count.saturating_add(parent.data.as_ref().map_or(0, Vec::len));
            if byte_count > 512 * 1024 * 1024 {
                return Err(store_corrupt("Blame history limit exceeded"));
            }
            if let Some(entry) =
                find_tree_entry_cached(&mut objects, &mut tree_components, parent.tree, path, hash)?
            {
                let file_id = regular_file(entry)?;
                let file = if let Some(working_file) = &working
                    && working_file.id == file_id
                {
                    Arc::clone(working_file)
                } else {
                    read_file(&mut objects, &mut cached_files, file_id, &mut byte_count)?
                };
                sources.push((
                    Source {
                        commit,
                        path: path.to_vec(),
                    },
                    file,
                ));
                if let Some(pos) = parent.graph_pos {
                    if graph_seen.insert(pos) {
                        seen_commits += 1;
                    }
                } else {
                    seen_commits += 1;
                }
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
            let graph_pos = revision.graph_pos;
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
            // Stay on dense graph positions while the first parent owns
            // every claim. A Bloom miss proves this even for a merge.
            // With no filter, check the actual path in a single parent.
            // Reuse that lookup on the normal rename/diff path at a change.
            if !options.reverse
                && !parents.is_empty()
                && let Some(pos) = graph_pos
                && let Some(graph) = &commit_graph
            {
                let mut cur_pos = pos;
                let mut current_tree = tree;
                while let Some(&next) = graph.parents(cur_pos).first() {
                    if cur_pos != pos
                        && !excluded.is_empty()
                        && excluded.contains(&ObjectId::from(graph.id(cur_pos)))
                    {
                        break;
                    }
                    let next_tree = graph.tree(next)?.into();
                    if !(use_bloom && source.path == path && graph.unchanged(cur_pos)) {
                        if !options.first_parent && graph.parents(cur_pos).len() != 1 {
                            break;
                        }
                        if next_tree != current_tree {
                            #[cfg(unix)]
                            if seen_commits >= next_batch && excluded.is_empty() {
                                next_batch = seen_commits + 4096;
                                batch_tree_entries(
                                    &mut objects,
                                    &mut tree_components,
                                    graph,
                                    cur_pos,
                                    &source.path,
                                    // Filters describe the requested path only.
                                    use_bloom && source.path == path,
                                    hash,
                                )?;
                            }
                            let found = find_tree_entry_cached(
                                &mut objects,
                                &mut tree_components,
                                next_tree,
                                &source.path,
                                hash,
                            )?;
                            if found.map(regular_file).transpose()? != Some(file.id) {
                                break;
                            }
                        }
                    }
                    if cur_pos != pos {
                        steps = steps.saturating_add(claims.len());
                        if steps > 64_000_000 {
                            return Err(store_corrupt("Blame line traversal limit exceeded"));
                        }
                    }
                    current_tree = next_tree;
                    cur_pos = next;
                    link_count += 1;
                    if link_count > limits.max_parent_links {
                        return Err(store_corrupt("Blame parent link limit exceeded"));
                    }
                    if graph_seen.insert(cur_pos) {
                        seen_commits += 1;
                        if seen_commits > limits.max_commits {
                            return Err(store_corrupt("Blame history limit exceeded"));
                        }
                    }
                }
                if cur_pos != pos {
                    let parent: ObjectId = graph.id(cur_pos).into();
                    if let Entry::Vacant(entry) = revisions.entry(parent) {
                        entry.insert(Revision {
                            tree: graph.tree(cur_pos)?.into(),
                            parents: graph
                                .parents(cur_pos)
                                .iter()
                                .map(|&p| graph.id(p).into())
                                .collect(),
                            graph_pos: Some(cur_pos),
                            data: None,
                        });
                    }
                    pending.push((
                        Source {
                            commit: parent,
                            path: source.path,
                        },
                        file,
                        claims,
                    ));
                    continue;
                }
            }
            let mut candidates = Vec::new();
            let mut parent_trees = Vec::new();
            for parent in &parents {
                let previous = match revisions.entry(*parent) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let revision = load_revision(
                            &mut objects,
                            commit_graph.as_ref(),
                            *parent,
                            &shallow,
                            &mut byte_count,
                        )?;
                        let newly_seen = match revision.graph_pos {
                            Some(pos) => graph_seen.insert(pos),
                            None => true,
                        };
                        if newly_seen {
                            seen_commits += 1;
                        }
                        if seen_commits > limits.max_commits || byte_count > 512 * 1024 * 1024 {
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
                if previous.tree == tree {
                    candidates.push((
                        Source {
                            commit: *parent,
                            path: source.path.clone(),
                        },
                        file.id,
                    ));
                    continue;
                }
                // The component cache already memoizes this exact lookup,
                // including misses, for each root and subtree.
                let parent_file = find_tree_entry_cached(
                    &mut objects,
                    &mut tree_components,
                    previous.tree,
                    &source.path,
                    hash,
                )?;
                let candidate = match parent_file {
                    Some(entry) => Some((source.path.clone(), regular_file(entry)?)),
                    None => {
                        let candidates = rename_candidates(
                            &mut objects,
                            tree,
                            previous.tree,
                            hash,
                            file.id,
                            rename_limit,
                        )?;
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
                        &mut objects,
                        tree,
                        *parent_tree,
                        &source.path,
                        level >= 3 || (level >= 2 && created),
                        hash,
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
                let origin = match origins.entry(source.clone()) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => {
                        let commit_data = load_commit_data(
                            &mut objects,
                            &mut revisions,
                            source.commit,
                            &mut byte_count,
                        )?;
                        let index = blame.origins.len();
                        blame.origins.push(Origin {
                            id: source.commit,
                            path: source.path,
                            commit: Some(commit_data),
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
                        *entry.insert(index)
                    }
                };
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

// A walk revisits the same few components across thousands of trees.
// Own each component once, including when caching absent entries.
type TreeEntryCache = HashMap<Vec<u8>, HashMap<ObjectId, Option<(TreeMode, ObjectId)>>>;

// After a sustained linear walk, look ahead at most one batch. A merge,
// root or a negative Bloom filter ends the run. Workers only populate the
// ordinary tree component cache. The serial walk still owns attribution,
// limits and error ordering, retrying any uncached lookup in history order.
// A nested path resolves one component per level. Each worker memoizes the
// subtrees its own run shares, so only chunk boundaries repeat a read.
#[cfg(unix)]
fn batch_tree_entries(
    objects: &mut InspectionObjects,
    cache: &mut TreeEntryCache,
    graph: &WalkGraph,
    mut pos: u32,
    path: &[u8],
    filtered: bool,
    hash: crate::store::HashKind,
) -> Result<(), Error> {
    let root = path.split(|&b| b == b'/').next().unwrap_or(path);
    let mut trees = Vec::new();
    while trees.len() < 4096 && !(filtered && graph.unchanged(pos)) {
        let &[parent] = &graph.parents(pos)[..] else {
            break;
        };
        let tree = graph.tree(parent)?.into();
        // A root tree whose first component is known was already walked.
        if cache.get(root).is_some_and(|rows| rows.contains_key(&tree)) {
            break;
        }
        trees.push(tree);
        pos = parent;
    }
    if trees.len() < 1024 {
        return Ok(());
    }
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(BATCH_WORKERS));
    let io = crate::fsx::current_io_scope();
    std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        let mut chunks = trees.chunks(trees.len().div_ceil(workers));
        let first = chunks.next().unwrap_or_default();
        for chunk in chunks {
            let Some(mut reader) = objects.history_reader() else {
                break;
            };
            let io = io.clone();
            let task = std::thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = crate::fsx::enter_io_scope(io);
                let mut entries = TreeEntryCache::new();
                for &tree in chunk {
                    if find_tree_entry_cached(&mut reader, &mut entries, tree, path, hash).is_err()
                    {
                        break;
                    }
                }
                (entries, crate::store::hotpath_counters())
            });
            if let Ok(job) = task {
                jobs.push(job);
            }
        }
        if !jobs.is_empty() {
            for &tree in first {
                if find_tree_entry_cached(objects, cache, tree, path, hash).is_err() {
                    break;
                }
            }
        }
        for job in jobs {
            let (entries, counts) = job
                .join()
                .map_err(|_| store_corrupt("blame tree worker failed"))?;
            crate::store::count_work(|work| {
                work.blame_tree_scans += counts.blame_tree_scans;
                work.pack_record_reads += counts.pack_record_reads;
                work.pack_catalog_opens += counts.pack_catalog_opens;
            });
            for (name, rows) in entries {
                let dest = cache.entry(name).or_default();
                dest.reserve(rows.len());
                for (tree, found) in rows {
                    dest.entry(tree).or_insert(found);
                }
            }
        }
        Ok(())
    })
}

fn find_tree_entry_cached(
    objects: &mut InspectionObjects,
    cache: &mut TreeEntryCache,
    mut tree: ObjectId,
    path: &[u8],
    hash: crate::store::HashKind,
) -> Result<Option<(TreeMode, ObjectId)>, Error> {
    let mut components = path.split(|&b| b == b'/').peekable();
    while let Some(name) = components.next() {
        let rows = match cache.get_mut(name) {
            Some(rows) => rows,
            None => cache.entry(name.to_vec()).or_default(),
        };
        let found = if let Some(cached) = rows.get(&tree) {
            *cached
        } else {
            let (actual, data) = objects.read(tree)?;
            if actual != ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual,
                });
            }
            crate::store::bump_blame_tree_scans();
            let entry = scan_tree_entry(&data, hash, name)?;
            rows.insert(tree, entry);
            entry
        };
        let Some((mode, id)) = found else {
            return Ok(None);
        };
        if components.peek().is_none() {
            return Ok(Some((mode, id)));
        }
        if mode != TreeMode::Tree {
            return Ok(None);
        }
        tree = id;
    }
    Ok(None)
}

/// Zero-allocation lookup of a single entry in raw Git tree bytes, stopping
/// immediately on exact match or once entries sort strictly past `target/`.
fn scan_tree_entry(
    data: &[u8],
    hash: crate::store::HashKind,
    target: &[u8],
) -> Result<Option<(TreeMode, ObjectId)>, Error> {
    let width = hash.byte_len();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or(rgit_kernel::KernelError::InvalidTreeMode)?;
        let mode = TreeMode::parse(&rest[..space])?;
        let after_space = &rest[space + 1..];
        let nul = after_space
            .iter()
            .position(|&b| b == 0)
            .ok_or(rgit_kernel::KernelError::InvalidPath)?;
        let name = &after_space[..nul];
        let oid_start = nul + 1;
        let oid_end = oid_start + width;
        let Some(oid_bytes) = after_space.get(oid_start..oid_end) else {
            return Err(rgit_kernel::KernelError::Truncated.into());
        };
        if name == target {
            let oid = rgit_kernel::oid::Oid::from_bytes(hash, oid_bytes)?;
            return Ok(Some((mode, oid.into())));
        }
        if cmp_tree_key(name, mode == TreeMode::Tree, target, true) == std::cmp::Ordering::Greater {
            return Ok(None);
        }
        rest = &after_space[oid_end..];
    }
    Ok(None)
}

fn cmp_tree_key(a: &[u8], a_is_dir: bool, b: &[u8], b_is_dir: bool) -> std::cmp::Ordering {
    let shared = a.len().min(b.len());
    match a[..shared].cmp(&b[..shared]) {
        std::cmp::Ordering::Equal => {
            let next_a = a.get(shared).copied().or(a_is_dir.then_some(b'/'));
            let next_b = b.get(shared).copied().or(b_is_dir.then_some(b'/'));
            next_a.cmp(&next_b)
        }
        other => other,
    }
}

/// Regular files of `parent` that `-C` may copy from, in path order.
/// Reuses the caller's object reader and skips identical subtrees when
/// `every_file` is false.
fn copy_sources(
    objects: &mut InspectionObjects,
    child: ObjectId,
    parent: ObjectId,
    path: &[u8],
    every_file: bool,
    hash: crate::store::HashKind,
) -> Result<Vec<(Vec<u8>, ObjectId)>, Error> {
    let mut sources = Vec::new();
    if every_file {
        collect_tree_files(objects, parent, Vec::new(), path, hash, &mut sources)?;
    } else {
        collect_changed_parent_files(objects, child, parent, Vec::new(), path, hash, &mut sources)?;
    }
    sources.sort();
    Ok(sources)
}

fn read_tree_bytes(objects: &mut InspectionObjects, id: ObjectId) -> Result<Vec<u8>, Error> {
    let (actual, data) = objects.read(id)?;
    if actual != ObjectKind::Tree {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Tree,
            actual,
        });
    }
    Ok(data)
}

fn collect_tree_files(
    objects: &mut InspectionObjects,
    tree: ObjectId,
    prefix: Vec<u8>,
    exclude: &[u8],
    hash: crate::store::HashKind,
    out: &mut Vec<(Vec<u8>, ObjectId)>,
) -> Result<(), Error> {
    let mut pending = vec![(prefix, tree)];
    while let Some((dir, id)) = pending.pop() {
        let data = read_tree_bytes(objects, id)?;
        for entry in decode_tree(&data, hash)? {
            let mut full = dir.clone();
            full.extend_from_slice(entry.name);
            validate_path(&full)?;
            if entry.mode == TreeMode::Tree {
                full.push(b'/');
                pending.push((full, entry.oid.into()));
            } else if matches!(entry.mode, TreeMode::File | TreeMode::Executable)
                && full.as_slice() != exclude
            {
                out.push((full, entry.oid.into()));
                if out.len() > MAX_COPY_SOURCES {
                    return Err(Error::UnsupportedHistory("blame copy source limit"));
                }
            }
        }
    }
    Ok(())
}

fn collect_changed_parent_files(
    objects: &mut InspectionObjects,
    child: ObjectId,
    parent: ObjectId,
    prefix: Vec<u8>,
    exclude: &[u8],
    hash: crate::store::HashKind,
    out: &mut Vec<(Vec<u8>, ObjectId)>,
) -> Result<(), Error> {
    if child == parent {
        return Ok(());
    }
    let mut pending = vec![(prefix, Some(child), parent)];
    while let Some((dir, child_tree, parent_tree)) = pending.pop() {
        let Some(child_id) = child_tree else {
            collect_tree_files(objects, parent_tree, dir, exclude, hash, out)?;
            continue;
        };
        if child_id == parent_tree {
            continue;
        }
        let child_data = read_tree_bytes(objects, child_id)?;
        let parent_data = read_tree_bytes(objects, parent_tree)?;
        let child_entries = decode_tree(&child_data, hash)?;
        let parent_entries = decode_tree(&parent_data, hash)?;
        let mut child_map: HashMap<&[u8], (TreeMode, ObjectId)> =
            HashMap::with_capacity(child_entries.len());
        for entry in child_entries {
            child_map.insert(entry.name, (entry.mode, entry.oid.into()));
        }
        for entry in parent_entries {
            let mut full = dir.clone();
            full.extend_from_slice(entry.name);
            validate_path(&full)?;
            let parent_id: ObjectId = entry.oid.into();
            if entry.mode == TreeMode::Tree {
                let matching_child = match child_map.get(entry.name) {
                    Some(&(TreeMode::Tree, cid)) if cid == parent_id => continue,
                    Some(&(TreeMode::Tree, cid)) => Some(cid),
                    _ => None,
                };
                full.push(b'/');
                pending.push((full, matching_child, parent_id));
            } else if matches!(entry.mode, TreeMode::File | TreeMode::Executable)
                && full.as_slice() != exclude
            {
                let unchanged = child_map
                    .get(entry.name)
                    .is_some_and(|&(_, cid)| cid == parent_id);
                if !unchanged {
                    out.push((full, parent_id));
                    if out.len() > MAX_COPY_SOURCES {
                        return Err(Error::UnsupportedHistory("blame copy source limit"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn load_revision(
    objects: &mut InspectionObjects,
    commit_graph: Option<&WalkGraph>,
    id: ObjectId,
    shallow: &HashSet<ObjectId>,
    byte_count: &mut usize,
) -> Result<Revision, Error> {
    if let Some(graph) = commit_graph
        && let Some(pos) = graph.position(id.oid())
    {
        return Ok(Revision {
            tree: graph.tree(pos)?.into(),
            parents: graph
                .parents(pos)
                .iter()
                .map(|&p| graph.id(p).into())
                .collect(),
            graph_pos: Some(pos),
            data: None,
        });
    }
    let rev = read_commit(objects, id, shallow)?;
    *byte_count = byte_count.saturating_add(rev.data.as_ref().map_or(0, Vec::len));
    Ok(rev)
}

fn load_commit_data(
    objects: &mut InspectionObjects,
    revisions: &mut HashMap<ObjectId, Revision>,
    id: ObjectId,
    byte_count: &mut usize,
) -> Result<Vec<u8>, Error> {
    if let Some(rev) = revisions.get(&id)
        && let Some(data) = &rev.data
    {
        return Ok(data.clone());
    }
    let (actual, data) = objects.read(id)?;
    if actual != ObjectKind::Commit {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Commit,
            actual,
        });
    }
    *byte_count = byte_count.saturating_add(data.len());
    if *byte_count > 512 * 1024 * 1024 {
        return Err(store_corrupt("Blame history limit exceeded"));
    }
    if let Some(rev) = revisions.get_mut(&id) {
        rev.data = Some(data.clone());
    }
    Ok(data)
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
        graph_pos: None,
        data: Some(data),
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

/// Regular files present in `parent` and absent from `child`, skipping
/// unchanged subtrees in O(1) and reusing the caller's object reader.
fn rename_candidates(
    objects: &mut InspectionObjects,
    child: ObjectId,
    parent: ObjectId,
    hash: crate::store::HashKind,
    target: ObjectId,
    limit: usize,
) -> Result<Vec<crate::IndexEntry>, Error> {
    if child == parent {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    // Even after exhausting the similarity budget, scan names and IDs
    // for exact matches. Keep only the first in bytewise path order.
    let mut exact: Option<crate::IndexEntry> = None;
    let mut oversized = false;
    let mut pending = vec![(Vec::new(), Some(child), parent)];
    while let Some((dir, child_tree, parent_tree)) = pending.pop() {
        if child_tree == Some(parent_tree) {
            continue;
        }
        let parent_data = read_tree_bytes(objects, parent_tree)?;
        let parent_entries = decode_tree(&parent_data, hash)?;
        let child_data;
        let child_map: HashMap<&[u8], (TreeMode, ObjectId)> = if let Some(cid) = child_tree {
            child_data = read_tree_bytes(objects, cid)?;
            decode_tree(&child_data, hash)?
                .into_iter()
                .map(|entry| (entry.name, (entry.mode, entry.oid.into())))
                .collect()
        } else {
            HashMap::new()
        };
        for entry in parent_entries {
            let mut full = dir.clone();
            full.extend_from_slice(entry.name);
            validate_path(&full)?;
            let parent_id: ObjectId = entry.oid.into();
            if entry.mode == TreeMode::Tree {
                let matching_child = match child_map.get(entry.name) {
                    Some(&(TreeMode::Tree, cid)) if cid == parent_id => continue,
                    Some(&(TreeMode::Tree, cid)) => Some(cid),
                    _ => None,
                };
                full.push(b'/');
                pending.push((full, matching_child, parent_id));
            } else if matches!(entry.mode, TreeMode::File | TreeMode::Executable)
                && child_map
                    .get(entry.name)
                    .is_none_or(|&(mode, _)| mode == TreeMode::Tree)
            {
                let candidate = crate::IndexEntry {
                    path: full,
                    id: parent_id,
                    mode: if entry.mode == TreeMode::Executable {
                        0o100755
                    } else {
                        0o100644
                    },
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                };
                if parent_id == target {
                    if exact.as_ref().is_none_or(|old| candidate.path < old.path) {
                        exact = Some(candidate);
                    }
                } else if !oversized && exact.is_none() {
                    if candidates.len() == limit {
                        oversized = true;
                        candidates.clear();
                    } else {
                        candidates.push(candidate);
                    }
                }
            }
        }
    }
    if let Some(entry) = exact {
        return Ok(vec![entry]);
    }
    candidates.sort_unstable_by(|a, b| a.path.cmp(&b.path));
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

/// Record each edit by the number of matches preceding it. An insertion
/// and deletion at the same index form a replacement, even when one side
/// can slide past repeated lines without changing the matched text.
fn compact_matches(mapping: &mut [Option<usize>], old: &[Cow<'_, [u8]>], new: &[Cow<'_, [u8]>]) {
    let mut deleted = Vec::new();
    let mut inserted = Vec::new();
    let (mut x, mut y) = (0, 0);
    for (j, i) in mapping.iter().enumerate() {
        if let Some(i) = *i {
            deleted.push(i - x);
            inserted.push(j - y);
            (x, y) = (i + 1, j + 1);
        }
    }
    deleted.push(old.len() - x);
    inserted.push(new.len() - y);

    compact_gaps(&mut deleted, &inserted, old);
    compact_gaps(&mut inserted, &deleted, new);
    mapping.fill(None);
    (x, y) = (0, 0);
    for k in 0..deleted.len() - 1 {
        x += deleted[k];
        y += inserted[k];
        mapping[y] = Some(x);
        x += 1;
        y += 1;
    }
}

/// Moving a gap by one match exchanges its first and last boundary
/// lines. Merge gaps that touch and reconsider the enlarged interval.
/// Prefer the last position paired with an edit on the other side.
fn compact_gaps(gaps: &mut [usize], other: &[usize], lines: &[Cow<'_, [u8]>]) {
    let mut offset = 0;
    let mut k = 0;
    while k < gaps.len() {
        if gaps[k] == 0 {
            k += 1;
            continue;
        }
        let mut size = std::mem::take(&mut gaps[k]);
        let first = loop {
            while k > 0 && lines[offset + k - 1] == lines[offset + k - 1 + size] {
                k -= 1;
                let merged = std::mem::take(&mut gaps[k]);
                offset -= merged;
                size += merged;
            }
            let first = k;
            let before = size;
            while k + 1 < gaps.len() && lines[offset + k] == lines[offset + k + size] {
                k += 1;
                size += std::mem::take(&mut gaps[k]);
            }
            if before == size {
                break first;
            }
        };
        // For an unpaired change, prefer EOF or a split following
        // blank separators. max_by_key breaks ties downwards.
        let after_blank = |i: usize| i > 0 && lines[i - 1].trim_ascii().is_empty();
        let position = (first..=k)
            .max_by_key(|&p| {
                let start = offset + p;
                let end = start + size;
                if other[p] != 0 {
                    4
                } else if end == lines.len() {
                    3
                } else {
                    u8::from(after_blank(start)) + u8::from(after_blank(end))
                }
            })
            .unwrap_or(k);
        gaps[position] = size;
        offset += size;
        k += 1;
    }
}

/// Git's zero-context line comparison leaves complete matching tail
/// blocks outside hunk compaction. Keep the block's first (possibly
/// partial) line in the comparison. This matters for repeated separators.
fn fixed_tail(old: &File, new: &File) -> usize {
    let blocks = old
        .data
        .rchunks_exact(1024)
        .zip(new.data.rchunks_exact(1024))
        .take_while(|(a, b)| a == b)
        .count();
    let boundary = new.data.len() - blocks * 1024;
    new.lines.len() - new.lines.partition_point(|l| l.start <= boundary)
}

/// Find the crossing of the two shortest edit frontiers. Each diagonal
/// holds the furthest old-line coordinate reached at this edit distance.
/// Visit deletions first, reversing diagonal order on the return walk.
fn crossing(old: &[usize], new: &[usize]) -> Result<(usize, usize), Error> {
    let (n, m) = (old.len(), new.len());
    let (mut front, mut back) = (vec![None; n + m + 3], vec![None; n + m + 3]);
    for depth in 0..=(n + m).div_ceil(2) {
        for reverse in [false, true] {
            let (here, other) = if reverse {
                (&mut back, &front)
            } else {
                (&mut front, &back)
            };
            // Inserts and deletes cannot exceed their respective file lengths.
            let lo = depth.saturating_sub(n);
            let hi = depth.min(m);
            for step in lo..=hi {
                let inserts = if reverse { hi - (step - lo) } else { step };
                let slot = m + 1 + depth - 2 * inserts;
                let mut x = if depth == 0 {
                    0
                } else {
                    let delete = here[slot - 1].map(|x: usize| x + 1);
                    let Some(x) = delete.max(here[slot + 1]) else {
                        continue;
                    };
                    x
                };
                let Some(mut y) = (x + m + 1).checked_sub(slot) else {
                    continue;
                };
                if x > n || y > m {
                    continue;
                }
                while x < n
                    && y < m
                    && if reverse {
                        old[n - 1 - x] == new[m - 1 - y]
                    } else {
                        old[x] == new[y]
                    }
                {
                    x += 1;
                    y += 1;
                }
                here[slot] = Some(x);
                let opposite = n + m + 2 - slot;
                if (n + m) % 2 != usize::from(reverse)
                    && other[opposite].is_some_and(|end| end + x >= n)
                {
                    return Ok(if reverse { (n - x, m - y) } else { (x, y) });
                }
            }
        }
    }
    Err(store_corrupt("Blame alignment has no crossing"))
}

/// Remove lines with no possible partner before the Myers walk. Keep
/// original line numbers so excluded lines remain part of each edit.
fn match_middle(
    old: &[Cow<'_, [u8]>],
    new: &[Cow<'_, [u8]>],
    front: usize,
    back: usize,
    mapping: &mut [Option<usize>],
    minimal: bool,
) -> Result<(), Error> {
    if front + back == old.len().min(new.len()) {
        return Ok(());
    }
    let mut ids = HashMap::new();
    let mut freq = Vec::new();
    let mut intern = |line, side: usize| {
        let id = *ids.entry(line).or_insert_with(|| {
            freq.push([0usize; 2]);
            freq.len() - 1
        });
        freq[id][side] += 1;
        id
    };
    let a: Vec<_> = old.iter().map(|l| intern(l.as_ref(), 0)).collect();
    let b: Vec<_> = new.iter().map(|l| intern(l.as_ref(), 1)).collect();
    drop(ids);
    let candidates = |lines: &[usize], side: usize| {
        let middle = &lines[front..lines.len() - back];
        if minimal {
            return (front..lines.len() - back)
                .filter(|&i| freq[lines[i]][side] != 0)
                .collect::<Vec<_>>();
        }
        crate::diff_options::counts::candidate_positions(middle, &freq, side, lines.len())
            .map(|i| front + i)
            .collect()
    };
    let left = candidates(&a, 1);
    let right = candidates(&b, 0);
    let x: Vec<_> = left.iter().map(|&i| a[i]).collect();
    let y: Vec<_> = right.iter().map(|&i| b[i]).collect();
    let mut stack = vec![(0..x.len(), 0..y.len())];
    while let Some((mut u, mut v)) = stack.pop() {
        while !u.is_empty() && !v.is_empty() && x[u.start] == y[v.start] {
            mapping[right[v.start]] = Some(left[u.start]);
            u.start += 1;
            v.start += 1;
        }
        while !u.is_empty() && !v.is_empty() && x[u.end - 1] == y[v.end - 1] {
            u.end -= 1;
            v.end -= 1;
            mapping[right[v.end]] = Some(left[u.end]);
        }
        if u.is_empty() || v.is_empty() {
            continue;
        }
        let (p, q) = crossing(&x[u.clone()], &y[v.clone()])?;
        if (p, q) == (0, 0) || (p, q) == (u.len(), v.len()) {
            return Err(store_corrupt("Blame alignment made no progress"));
        }
        let (i, j) = (u.start + p, v.start + q);
        stack.push((i..u.end, j..v.end));
        stack.push((u.start..i, v.start..j));
    }
    Ok(())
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
    let fixed = fixed_tail(old, new);
    let common = a.min(b) - fixed;
    let front = (0..common)
        .take_while(|&i| old_keys[i] == new_keys[i])
        .count();
    let back = fixed
        + (fixed..a.min(b) - front)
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
        compact_matches(&mut mapping, &old_keys, &new_keys);
        return Ok(mapping);
    }
    // Lines in the fixed tail cannot supply partners. Including their
    // keys in candidate selection can change the Myers crossing.
    let (old_head, new_head) = (&old_keys[..a - fixed], &new_keys[..b - fixed]);
    let mapping_head = &mut mapping[..b - fixed];
    match_middle(
        old_head,
        new_head,
        front,
        back - fixed,
        mapping_head,
        algorithm == DiffAlgorithm::Minimal,
    )?;
    compact_matches(mapping_head, old_head, new_head);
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
    fn repeated_lines_preserve_a_longest_common_subsequence() -> Result<(), Error> {
        // Exhaust every pair of binary strings up to five lines. Use a
        // quadratic DP oracle independent of the bidirectional search.
        let mut files = Vec::new();
        for bits in 1u32..64 {
            let mut data = Vec::new();
            for i in 0..bits.ilog2() {
                if bits & (1 << i) != 0 {
                    data.push(b'x');
                }
                data.push(b'\n');
            }
            files.push(File::new(
                ObjectId::empty_tree(crate::store::HashKind::Sha1),
                data,
            )?);
        }
        for a in &files {
            for b in &files {
                let mut lengths = [[0; 6]; 6];
                for i in 0..a.lines.len() {
                    for j in 0..b.lines.len() {
                        lengths[i + 1][j + 1] = if a.line(i) == b.line(j) {
                            lengths[i][j] + 1
                        } else {
                            lengths[i + 1][j].max(lengths[i][j + 1])
                        };
                    }
                }
                let matches = line_matches(a, b, false, DiffAlgorithm::Myers)?;
                let mut next = 0;
                assert_eq!(
                    matches.iter().flatten().count(),
                    lengths[a.lines.len()][b.lines.len()]
                );
                for (j, i) in matches.iter().enumerate() {
                    if let Some(i) = i {
                        assert!(*i >= next);
                        assert_eq!(a.line(*i), b.line(j));
                        next = *i + 1;
                    }
                }
            }
        }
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

    #[test]
    fn bloom_merge_first_match_avoids_side_trees() -> Result<(), Error> {
        for merges in [1, 10] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            git(root, &["init", "-q", "-b", "main"])?;
            fs::write(root.join("file"), b"original\n")?;
            git(root, &["add", "file"])?;
            git(root, &["commit", "-qm", "base"])?;
            for n in 0..merges {
                git(root, &["checkout", "-qB", "side"])?;
                fs::write(root.join("file"), format!("side {n}\n"))?;
                git(root, &["commit", "-qam", "change"])?;
                git(root, &["checkout", "-q", "main"])?;
                git(
                    root,
                    &[
                        "merge",
                        "--no-ff",
                        "-s",
                        "ours",
                        "-qm",
                        "keep first",
                        "side",
                    ],
                )?;
            }
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;
            let repo = Repository::discover(root)?;
            crate::store::reset_hotpath_counters();
            let (blame, _) =
                repo.blame_with_work(Some(BStr::new(b"HEAD")), b"file", &BlameOptions::default())?;
            let work = crate::store::hotpath_counters();
            assert_eq!(blame.lines.len(), 1);
            assert!(blame.origins[blame.lines[0].origin].boundary);
            assert_eq!(work.blame_tree_scans, 1);
            assert!(work.odb_tree_reads <= 1);
            assert!(work.odb_commit_reads <= 2);
        }
        Ok(())
    }
}
