//! Compare two versions of a patch series using bounded candidate matching.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;

use crate::history_filter::{TreeChanges, render_history_diff};
use crate::inspection::InspectionObjects;
use crate::log_show::{Commit, HistoryDiff};
use crate::rev_list::RevListOptions;
use crate::{BStr, Error, GraphLimits, Repository};

const MATCH_WINDOW: usize = 8;
const MAX_SIGNATURE_LINES: usize = 1024;
const MAX_SERIES: usize = 20_000;
const PATCH_BUDGET: usize = 128 * 1024 * 1024;

pub struct RangeCommit {
    pub index: usize,
    pub abbreviation: String,
    pub subject: Vec<u8>,
}

pub struct RangePair {
    pub left: Option<RangeCommit>,
    pub right: Option<RangeCommit>,
    pub status: u8,
    pub diff: Vec<u8>,
}

struct Patch {
    commit: RangeCommit,
    text: Vec<u8>,
    paths: BTreeSet<Vec<u8>>,
    lines: Vec<u64>,
}

#[derive(Clone, Debug)]
pub struct RangeDiffOptions {
    pub creation_factor: u32,
    pub abbrev: Option<usize>,
    pub no_abbrev: bool,
    pub left_only: bool,
    pub right_only: bool,
    pub notes: Option<bool>,
}

impl Default for RangeDiffOptions {
    fn default() -> Self {
        Self {
            creation_factor: 60,
            abbrev: None,
            no_abbrev: false,
            left_only: false,
            right_only: false,
            notes: None,
        }
    }
}

impl Repository {
    pub fn range_diff(&self, args: &[Vec<u8>]) -> Result<Vec<RangePair>, Error> {
        self.range_diff_with_options(args, &RangeDiffOptions::default())
    }

    pub fn range_diff_with_options(
        &self,
        args: &[Vec<u8>],
        options: &RangeDiffOptions,
    ) -> Result<Vec<RangePair>, Error> {
        let (left, right) = ranges(args)?;
        let mut trees = TreeChanges::new(self)?;
        let mut bytes_left = PATCH_BUDGET;
        let mut abbrevs = (!options.no_abbrev && options.abbrev.is_some())
            .then(|| self.abbreviations(options.abbrev))
            .transpose()?;
        let mut get = |range: &[u8]| -> Result<Vec<Patch>, Error> {
            if args.len() == 2
                && let Some(at) = range.windows(2).position(|pair| pair == b"..")
            {
                let endpoint = |name: &[u8]| {
                    self.commit_id(BStr::new(if name.is_empty() {
                        b"HEAD".as_slice()
                    } else {
                        name
                    }))
                };
                if endpoint(&range[..at])? == endpoint(&range[at + 2..])? {
                    return Err(Error::InvalidRangeDiff);
                }
            }
            let range = expand_range(self, &mut trees.objects, range)?;
            let revisions = range.iter().map(BStr::new).collect::<Vec<_>>();
            let selected = self.rev_list(
                &revisions,
                &RevListOptions {
                    reverse: true,
                    no_merges: true,
                    ..RevListOptions::default()
                },
                GraphLimits::default(),
            )?;
            if selected.commits.len() > MAX_SERIES {
                return Err(Error::UnsupportedCapability(
                    "range-diff series length limit",
                ));
            }
            selected
                .commits
                .into_iter()
                .enumerate()
                .map(|(index, selected)| {
                    let id = selected.id;
                    let (_, data) = trees.objects.read(id)?;
                    let commit = Commit::parse(&data, self.object_hash())?;
                    let parent_tree = commit
                        .parents
                        .first()
                        .map(|&parent| {
                            let (_, data) = trees.objects.read(parent)?;
                            Ok::<_, Error>(Commit::parse(&data, self.object_hash())?.tree)
                        })
                        .transpose()?;
                    let changes = trees.between(parent_tree, commit.tree, &[])?;
                    let (diff, _) = render_history_diff(
                        &mut trees.objects,
                        changes,
                        &BTreeMap::new(),
                        HistoryDiff::Patch,
                        None,
                    )?;
                    let (text, paths) = normalize(&commit, &diff.patch);
                    bytes_left = bytes_left
                        .checked_sub(text.len())
                        .ok_or(Error::UnsupportedCapability("range-diff patch byte limit"))?;
                    let mut lines = text
                        .split_inclusive(|&byte| byte == b'\n')
                        .filter(|line| line.iter().any(|byte| !byte.is_ascii_whitespace()))
                        .map(line_key)
                        .collect::<Vec<_>>();
                    if lines.len() > MAX_SIGNATURE_LINES {
                        lines.select_nth_unstable(MAX_SIGNATURE_LINES);
                        lines.truncate(MAX_SIGNATURE_LINES);
                    }
                    lines.sort_unstable();
                    let subject = commit
                        .message
                        .split(|&byte| byte == b'\n')
                        .next()
                        .unwrap_or_default()
                        .to_vec();
                    let abbreviation = if options.no_abbrev {
                        id.to_string()
                    } else if let Some(view) = abbrevs.as_mut() {
                        view.abbreviate(id)?
                    } else {
                        self.abbreviate(id)?
                    };
                    Ok(Patch {
                        commit: RangeCommit {
                            index: index + 1,
                            abbreviation,
                            subject,
                        },
                        text,
                        paths,
                        lines,
                    })
                })
                .collect()
        };
        let (left, right) = (get(&left)?, get(&right)?);
        let matches = match_patches_with_factor(&left, &right, options.creation_factor).0;
        let mut pairs = render(left, right, &matches)?;
        if options.left_only {
            pairs.retain(|pair| pair.status != b'>');
        } else if options.right_only {
            pairs.retain(|pair| pair.status != b'<');
        }
        Ok(pairs)
    }
}

type Ranges = (Vec<u8>, Vec<u8>);

fn ranges(args: &[Vec<u8>]) -> Result<Ranges, Error> {
    let range = |base: &[u8], end: &[u8]| [base, b"..", end].concat();
    let split = |arg: &[u8], separator: &[u8]| {
        arg.windows(separator.len())
            .position(|bytes| bytes == separator)
    };
    let valid = |arg: &[u8]| {
        split(arg, b"..").is_some() && split(arg, b"...").is_none()
            || arg.ends_with(b"^!")
            || split(arg, b"^-").is_some()
    };
    Ok(match args {
        [base, left, right] => (range(base, left), range(base, right)),
        [left, right] if valid(left) && valid(right) => (left.clone(), right.clone()),
        [symmetric] => {
            let at = split(symmetric, b"...").ok_or(Error::UnsupportedCapability(
                "range-diff requires two commit ranges",
            ))?;
            let left = &symmetric[..at];
            let right = &symmetric[at + 3..];
            (range(right, left), range(left, right))
        }
        _ => {
            return Err(Error::UnsupportedCapability(
                "range-diff requires two commit ranges",
            ));
        }
    })
}

fn expand_range(
    repo: &Repository,
    objects: &mut InspectionObjects,
    arg: &[u8],
) -> Result<Vec<Vec<u8>>, Error> {
    if let Some(rev) = arg.strip_suffix(b"^!") {
        let id = repo.commit_id(BStr::new(rev))?;
        let (_, data) = objects.read(id)?;
        let commit = Commit::parse(&data, repo.object_hash())?;
        let mut ranges = vec![id.to_string().into_bytes()];
        ranges.extend(
            commit
                .parents
                .iter()
                .map(|parent| format!("^{parent}").into_bytes()),
        );
        return Ok(ranges);
    }
    if let Some(at) = arg.windows(2).position(|pair| pair == b"^-") {
        let rev = &arg[..at];
        let mut number = &arg[at + 2..];
        if number.is_empty() {
            number = b"1";
        }
        return Ok(vec![[rev, b"^", number, b"..", rev].concat()]);
    }
    Ok(vec![arg.to_vec()])
}

fn normalize(commit: &Commit<'_>, patch: &[u8]) -> (Vec<u8>, BTreeSet<Vec<u8>>) {
    let mut text = [
        b"Author: ".as_slice(),
        commit.author.name,
        b" <",
        commit.author.email,
        b">\n\n ## Commit message ##\n",
    ]
    .concat();
    let mut paths = BTreeSet::new();
    for line in commit.message.split_inclusive(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if !line.is_empty() {
            text.extend_from_slice(b"    ");
            text.extend_from_slice(line);
        }
        text.push(b'\n');
    }
    let mut binary_ids = None;
    let mut pending = None;
    let mut changes = patch.split_inclusive(|&byte| byte == b'\n').peekable();
    while let Some(line) = changes.next() {
        if let Some(header) = line.strip_prefix(b"diff --git ") {
            let first = &header[..(header.len().saturating_sub(2)) / 2];
            let path = first
                .strip_prefix(b"a/")
                .or_else(|| first.strip_prefix(b"\"a/"))
                .unwrap_or(first);
            let path = path.strip_suffix(b"\"").unwrap_or(path);
            paths.insert(path.to_vec());
            pending = Some(path);
            continue;
        }
        if let Some(path) = pending.take() {
            text.extend_from_slice(b"\n ## ");
            text.extend_from_slice(path);
            let consumed = if line.starts_with(b"new file mode ") {
                text.extend_from_slice(b" (new)");
                true
            } else if line.starts_with(b"deleted file mode ") {
                text.extend_from_slice(b" (deleted)");
                true
            } else if let Some(old) = line
                .strip_prefix(b"old mode ")
                .and_then(|line| line.strip_suffix(b"\n"))
                && let Some(new) = changes
                    .peek()
                    .and_then(|line| line.strip_prefix(b"new mode "))
                    .and_then(|line| line.strip_suffix(b"\n"))
            {
                text.extend_from_slice(&[b" (mode change ", old, b" => ", new, b")"].concat());
                changes.next();
                true
            } else {
                false
            };
            text.extend_from_slice(b" ##\n");
            if consumed {
                continue;
            }
        }
        if line.starts_with(b"--- ") || line.starts_with(b"+++ ") {
            continue;
        } else if line.starts_with(b"@@ ") {
            text.extend_from_slice(b"@@\n");
        } else if let Some(index) = line.strip_prefix(b"index ") {
            binary_ids = Some(index);
        } else {
            if line.starts_with(b"Binary files ")
                && let Some(index) = binary_ids.take()
            {
                text.extend_from_slice(b"index ");
                text.extend_from_slice(index);
            }
            text.extend_from_slice(line);
        }
    }
    (text, paths)
}

fn line_key(line: &[u8]) -> u64 {
    line.iter().fold(0xcbf29ce484222325, |key, &byte| {
        (key ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn comparable(left: &Patch, right: &Patch, creation_factor: u32) -> Option<usize> {
    let total = left.lines.len() + right.lines.len();
    let (mut a, mut b, mut shared) = (0, 0, 0);
    while let (Some(l), Some(r)) = (left.lines.get(a), right.lines.get(b)) {
        use std::cmp::Ordering::{Equal, Greater, Less};
        match l.cmp(r) {
            Equal => {
                a += 1;
                b += 1;
                shared += 1;
            }
            Less => a += 1,
            Greater => b += 1,
        }
    }
    let factor = creation_factor.min(100) as usize;
    let diff = total.saturating_sub(shared * 2);
    // Preserve rgit's exact default threshold at creation_factor=60 (`shared * 8 >= total * 3`,
    // i.e. `diff * 4 <= total`), scaling linearly with creation_factor (0 = exact only,
    // 100 = always match).
    (factor == 100 || diff * 240 <= total * factor).then(|| 1000 * diff / total.max(1))
}

#[cfg(test)]
fn match_patches(left: &[Patch], right: &[Patch]) -> (Vec<Option<usize>>, usize) {
    match_patches_with_factor(left, right, 60)
}

fn match_patches_with_factor(
    left: &[Patch],
    right: &[Patch],
    creation_factor: u32,
) -> (Vec<Option<usize>>, usize) {
    let mut exact = BTreeMap::<&[u8], VecDeque<usize>>::new();
    for (i, patch) in left.iter().enumerate() {
        exact.entry(&patch.text).or_default().push_back(i);
    }
    let mut used = vec![false; left.len()];
    let mut matched = vec![None; right.len()];
    for (j, patch) in right.iter().enumerate() {
        if let Some(i) = exact
            .get_mut(patch.text.as_slice())
            .and_then(VecDeque::pop_front)
        {
            used[i] = true;
            matched[j] = Some(i);
        }
    }

    let mut candidates = BTreeMap::<&[u8], Vec<usize>>::new();
    for (i, patch) in left.iter().enumerate() {
        if !used[i] {
            for key in patch
                .paths
                .iter()
                .chain(std::iter::once(&patch.commit.subject))
            {
                candidates.entry(key).or_default().push(i);
            }
        }
    }
    let mut scored = Vec::new();
    let mut work = 0;
    for (j, patch) in right.iter().enumerate() {
        if matched[j].is_some() {
            continue;
        }
        let mut slots = BTreeSet::new();
        for key in patch
            .paths
            .iter()
            .take(8)
            .chain(std::iter::once(&patch.commit.subject))
        {
            if let Some(indices) = candidates.get(key.as_slice()) {
                let pivot = indices.partition_point(|&i| i < j);
                slots.extend(
                    &indices[pivot.saturating_sub(MATCH_WINDOW)
                        ..(pivot + MATCH_WINDOW).min(indices.len())],
                );
            }
        }
        for i in slots {
            let i: usize = i;
            work += 1;
            if let Some(cost) = comparable(&left[i], patch, creation_factor) {
                scored.push((cost, i.abs_diff(j), i, j));
            }
        }
    }
    scored.sort_unstable();
    for (_, _, i, j) in scored {
        if !used[i] && matched[j].is_none() {
            used[i] = true;
            matched[j] = Some(i);
        }
    }
    (matched, work)
}

fn render(
    left: Vec<Patch>,
    right: Vec<Patch>,
    matches: &[Option<usize>],
) -> Result<Vec<RangePair>, Error> {
    let paired: BTreeSet<_> = matches.iter().flatten().copied().collect();
    let mut left = left.into_iter().map(Some).collect::<Vec<_>>();
    let mut result = Vec::new();
    let mut next = 0;
    for (patch, &matched) in right.into_iter().zip(matches) {
        while next < left.len() && !paired.contains(&next) {
            if let Some(removed) = left[next].take() {
                result.push(unpaired(removed, true));
            }
            next += 1;
        }
        if let Some(i) = matched {
            let old = left[i]
                .take()
                .ok_or(Error::Injected("range-diff match reused"))?;
            let equal = old.text == patch.text;
            let diff = if equal {
                Vec::new()
            } else {
                inner_diff(&old.text, &patch.text)?
            };
            result.push(RangePair {
                left: Some(old.commit),
                right: Some(patch.commit),
                status: if equal { b'=' } else { b'!' },
                diff,
            });
            while next < left.len() && left[next].is_none() {
                next += 1;
            }
        } else {
            result.push(unpaired(patch, false));
        }
    }
    for patch in left.into_iter().flatten() {
        result.push(unpaired(patch, true));
    }
    Ok(result)
}

fn unpaired(patch: Patch, removed: bool) -> RangePair {
    let (left, right) = if removed {
        (Some(patch.commit), None)
    } else {
        (None, Some(patch.commit))
    };
    RangePair {
        left,
        right,
        status: if removed { b'<' } else { b'>' },
        diff: Vec::new(),
    }
}

fn inner_diff(old: &[u8], new: &[u8]) -> Result<Vec<u8>, Error> {
    use similar::ChangeTag::{Delete, Equal, Insert};

    let diff = similar::TextDiff::from_lines(old, new);
    let mut output = Vec::new();
    let mut old_sections = Vec::new();
    let mut section: &[u8] = b"Metadata";
    for line in old.split_inclusive(|&byte| byte == b'\n') {
        old_sections.push(section);
        if let Some(path) = line
            .strip_prefix(b" ## ")
            .and_then(|line| line.strip_suffix(b" ##\n"))
            && path != b"Commit message"
        {
            section = path;
        }
    }
    old_sections.push(section);
    for group in diff.grouped_ops(3) {
        let start = group.first().map_or(0, |op| op.old_range().start);
        let section = old_sections.get(start).copied().unwrap_or(b"Metadata");
        output.extend_from_slice(b"    @@ ");
        output.extend_from_slice(section);
        output.push(b'\n');
        for op in group {
            for change in diff.iter_changes(&op) {
                output.extend_from_slice(b"    ");
                output.push(match change.tag() {
                    Delete => b'-',
                    Equal => b' ',
                    Insert => b'+',
                });
                output.write_all(change.value())?;
                if change.missing_newline() {
                    output.extend_from_slice(b"\n    \\ No newline at end of file\n");
                }
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(size: usize, tag: u8) -> Vec<Patch> {
        (0..size)
            .map(|i| Patch {
                commit: RangeCommit {
                    index: i + 1,
                    abbreviation: String::new(),
                    subject: b"common subject".to_vec(),
                },
                text: [i.to_le_bytes().as_slice(), &[tag]].concat(),
                paths: BTreeSet::from([b"common/path".to_vec()]),
                lines: vec![1, 2, 3, i as u64 + 4],
            })
            .collect()
    }

    #[test]
    fn range_diff_tree_reads_ignore_unchanged_subtree_width() -> Result<(), Error> {
        use crate::inspection::DECODED_TREE_ROWS;
        use crate::write::{CommitRequest, InitOptions, Signature};

        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &InitOptions::default())?;
        let signature = Signature {
            name: b"Oracle".to_vec(),
            email: b"oracle@example.invalid".to_vec(),
            seconds: 1_000_000_000,
            offset_minutes: 0,
        };
        let mut request = CommitRequest {
            message: b"base\n".to_vec(),
            author: signature.clone(),
            committer: signature,
            allow_empty: false,
        };
        let before = repo.write_blob(b"before\n")?;
        let after = repo.write_blob(b"after\n")?;
        let mut counts = Vec::new();
        for width in [10, 100, 1000] {
            let static_rows = (0..width)
                .map(|i| format!("100644 blob {before}\t{i:04}\n"))
                .collect::<String>();
            let unchanged = repo.mktree(static_rows.as_bytes(), false, false)?;
            let tree = |id| {
                repo.mktree(
                    format!("040000 tree {unchanged}\tstatic\n100644 blob {id}\tedit\n").as_bytes(),
                    false,
                    false,
                )
            };
            request.message = b"base\n".to_vec();
            let base = repo.commit_tree(tree(before)?, &[], &request)?;
            request.message = b"change\n".to_vec();
            let tip = repo.commit_tree(tree(after)?, &[base], &request)?;
            let range = format!("{base}..{tip}").into_bytes();
            DECODED_TREE_ROWS.set(0);
            let pairs = repo.range_diff(&[range.clone(), range])?;
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].status, b'=');
            counts.push(DECODED_TREE_ROWS.get());
        }
        assert_eq!(counts, [8, 8, 8], "tree rows for widths 10/100/1000");
        Ok(())
    }

    #[test]
    fn patch_candidate_work_is_bounded_under_deliberate_key_collisions() {
        let probes = [10, 100, 1000].map(|size| {
            let (pairs, work) = match_patches(&series(size, b'L'), &series(size, b'R'));
            assert!(pairs.iter().enumerate().all(|(i, &pair)| pair == Some(i)));
            assert!(work <= size * MATCH_WINDOW * 2);
            work
        });
        assert_eq!(probes, [96, 1536, 15936]);
    }
}
