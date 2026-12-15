//! Git's combined diff format (`diff -c` and the dense `diff --cc`).
//!
//! Each result line carries one column per parent: `+` when the line is not
//! in that parent. Lines a parent had and the result dropped are shown before
//! the result line where they were lost, with `-` in that parent's column.
//! Identical lost lines from several parents share one row. The dense form
//! omits hunks in which the result equals one parent.

use similar::DiffOp;

use crate::diff_options::{DiffAlgorithm, line_ops};

/// One side of a combined comparison.
pub struct CombinedSide<'a> {
    pub data: &'a [u8],
}

#[derive(Clone, Default)]
struct Row<'a> {
    /// Lines lost before this result line, each with a parent bit mask.
    lost: Vec<(&'a [u8], u32)>,
    /// Bit `i` set when the result line is absent from parent `i`.
    added: u32,
}

fn lines(data: &[u8]) -> Vec<&[u8]> {
    data.split_inclusive(|&byte| byte == b'\n').collect()
}

/// Merge lost lines from one more parent into a row, sharing equal lines in
/// longest-common-subsequence order.
fn coalesce<'a>(existing: &mut Vec<(&'a [u8], u32)>, incoming: &[&'a [u8]], bit: u32) {
    if existing.is_empty() {
        existing.extend(incoming.iter().map(|line| (*line, bit)));
        return;
    }
    let (n, m) = (existing.len(), incoming.len());
    let mut table = vec![0u32; (n + 1) * (m + 1)];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * (m + 1) + j] = if existing[i].0 == incoming[j] {
                table[(i + 1) * (m + 1) + j + 1] + 1
            } else {
                table[(i + 1) * (m + 1) + j].max(table[i * (m + 1) + j + 1])
            };
        }
    }
    let mut merged = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && existing[i].0 == incoming[j] {
            merged.push((existing[i].0, existing[i].1 | bit));
            i += 1;
            j += 1;
        } else if i < n && (j == m || table[(i + 1) * (m + 1) + j] >= table[i * (m + 1) + j + 1]) {
            merged.push(existing[i]);
            i += 1;
        } else {
            merged.push((incoming[j], bit));
            j += 1;
        }
    }
    *existing = merged;
}

/// Render the hunks of a combined diff. Returns an empty vector when the
/// dense form leaves no interesting hunk.
pub fn combined_hunks(
    parents: &[CombinedSide<'_>],
    result: &[u8],
    dense: bool,
    context: usize,
    algorithm: DiffAlgorithm,
) -> Vec<u8> {
    let count = parents.len().min(32);
    let result_lines = lines(result);
    let n = result_lines.len();
    let mut rows: Vec<Row<'_>> = vec![Row::default(); n + 1];
    let parent_lines: Vec<Vec<&[u8]>> = parents[..count]
        .iter()
        .map(|parent| lines(parent.data))
        .collect();
    for (index, old) in parent_lines.iter().enumerate() {
        let bit = 1u32 << index;
        for op in line_ops(old, &result_lines, algorithm) {
            match op {
                DiffOp::Equal { .. } => {}
                DiffOp::Delete {
                    old_index,
                    old_len,
                    new_index,
                } => coalesce(
                    &mut rows[new_index].lost,
                    &old[old_index..old_index + old_len],
                    bit,
                ),
                DiffOp::Insert {
                    new_index, new_len, ..
                } => {
                    for row in &mut rows[new_index..new_index + new_len] {
                        row.added |= bit;
                    }
                }
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    coalesce(
                        &mut rows[new_index].lost,
                        &old[old_index..old_index + old_len],
                        bit,
                    );
                    for row in &mut rows[new_index..new_index + new_len] {
                        row.added |= bit;
                    }
                }
            }
        }
    }
    // Interesting events: (start, end) result ranges; lost rows are empty.
    let mut events = Vec::new();
    for (j, row) in rows.iter().enumerate() {
        if !row.lost.is_empty() {
            events.push((j, j));
        }
        if j < n && row.added != 0 {
            events.push((j, j + 1));
        }
    }
    if dense {
        // Judge each run of changes separated by fewer than `context` unchanged
        // lines on its own: a run in which the result matches one parent is
        // not shown, though it may still appear as context of another run.
        let mut kept = Vec::with_capacity(events.len());
        let mut run: Vec<(usize, usize)> = Vec::new();
        let flush = |run: &mut Vec<(usize, usize)>, kept: &mut Vec<(usize, usize)>| {
            let interesting = !(0..count).any(|index| {
                let bit = 1u32 << index;
                run.iter().all(|&(start, end)| {
                    if start == end {
                        rows[start].lost.iter().all(|(_, mask)| mask & bit == 0)
                    } else {
                        rows[start].added & bit == 0
                    }
                })
            });
            if interesting {
                kept.append(run);
            }
            run.clear();
        };
        for event in events {
            if run.last().is_some_and(|&(_, end)| event.0 >= end + context) {
                flush(&mut run, &mut kept);
            }
            run.push(event);
        }
        flush(&mut run, &mut kept);
        events = kept;
    }
    let mut hunks: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    for (start, end) in events {
        let low = start.saturating_sub(context);
        let high = (end + context).min(n);
        match hunks.last_mut() {
            Some((_, last_high, positions)) if low <= *last_high => {
                *last_high = (*last_high).max(high);
                positions.push(start);
            }
            _ => hunks.push((low, high, vec![start])),
        }
    }
    let mut out = Vec::new();
    for (low, high, positions) in hunks {
        // Lost lines before the first row count toward each parent's range
        // but show only when they belong to a shown change; those before the
        // row after the hunk belong to the next hunk unless shown here.
        let lost_rows = |j: usize| (j > low && j < high) || positions.contains(&j);
        let lost = |range: &mut dyn Iterator<Item = usize>, bit: u32| {
            range
                .flat_map(|j| rows[j].lost.iter())
                .filter(|(_, mask)| mask & bit != 0)
                .count()
        };
        out.extend(std::iter::repeat_n(b'@', count + 1));
        for index in 0..count {
            let bit = 1u32 << index;
            let before = (0..low)
                .map(|j| usize::from(rows[j].added & bit == 0))
                .sum::<usize>()
                + lost(&mut (0..low), bit);
            let inside = (low..high)
                .map(|j| usize::from(rows[j].added & bit == 0))
                .sum::<usize>()
                + lost(
                    &mut (low..=high.min(n)).filter(|&j| j < high || positions.contains(&j)),
                    bit,
                );
            out.extend_from_slice(format!(" -{}", range(before, inside)).as_bytes());
        }
        out.extend_from_slice(format!(" +{} ", range(low, high - low)).as_bytes());
        out.extend(std::iter::repeat_n(b'@', count + 1));
        out.push(b'\n');
        for j in low..=high.min(n) {
            if lost_rows(j) {
                for (line, mask) in &rows[j].lost {
                    for index in 0..count {
                        out.push(if mask & (1 << index) != 0 { b'-' } else { b' ' });
                    }
                    push_line(&mut out, line);
                }
            }
            if j < high {
                for index in 0..count {
                    out.push(if rows[j].added & (1 << index) != 0 {
                        b'+'
                    } else {
                        b' '
                    });
                }
                push_line(&mut out, result_lines[j]);
            }
        }
    }
    out
}

/// Combined hunk ranges always carry an explicit count.
fn range(before: usize, count: usize) -> String {
    format!("{},{count}", before + 1)
}

/// Git's combined format ends an unterminated last line without the
/// "\ No newline at end of file" marker that two-way patches carry.
fn push_line(out: &mut Vec<u8>, line: &[u8]) {
    out.extend_from_slice(line);
    if !line.ends_with(b"\n") {
        out.push(b'\n');
    }
}

pub type CombinedPath = (Vec<u8>, Vec<u8>);

impl crate::Repository {
    /// The parents of a commit, in order.
    pub fn commit_parents(
        &self,
        revision: &crate::BStr,
    ) -> Result<Vec<crate::ObjectId>, crate::Error> {
        let id = self.resolve(revision)?;
        let db = self.inner.object_database()?;
        let (commit, _) = db.peel(id.oid(), crate::store::ObjectKind::Commit)?;
        let object = db.read(commit)?;
        Ok(crate::log_show::Commit::parse(&object.data, self.object_hash())?.parents)
    }

    /// Name output includes additions and deletions and needs no blob reads.
    pub fn combined_paths(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        paths: &[Vec<u8>],
    ) -> Result<Vec<CombinedPath>, crate::Error> {
        self.combined_listing(
            result,
            parents,
            &crate::diff_plumbing::TreeDiffOptions {
                recursive: true,
                paths,
                ..Default::default()
            },
        )
    }

    /// Intersect the changed paths before testing object IDs. A match on
    /// any parent selects the whole combined record.
    pub fn combined_listing(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        options: &crate::diff_plumbing::TreeDiffOptions<'_>,
    ) -> Result<Vec<CombinedPath>, crate::Error> {
        use crate::diff_plumbing::{TreeDiffInput, TreeDiffOptions};
        let mut matches = std::collections::BTreeSet::new();
        let mut common = std::collections::BTreeMap::<Vec<u8>, Vec<u8>>::new();
        for (index, parent) in parents.iter().enumerate() {
            let diff = self.diff_tree(
                TreeDiffInput::Trees(parent, result),
                &TreeDiffOptions {
                    recursive: options.recursive,
                    show_trees: options.show_trees,
                    paths: options.paths,
                    ..Default::default()
                },
            )?;
            for row in diff.rows {
                if options
                    .find_object
                    .is_some_and(|id| row.old.iter().chain(&row.new).any(|e| e.id == id))
                {
                    matches.insert(row.path.clone());
                }
                if index == 0 {
                    common.insert(row.path, vec![row.status]);
                } else if let Some(codes) = common.get_mut(&row.path) {
                    codes.push(row.status);
                }
            }
            common.retain(|_, codes| codes.len() == index + 1);
            if common.is_empty() {
                break;
            }
        }
        if options.find_object.is_some() {
            common.retain(|path, _| matches.contains(path));
        }
        Ok(common.into_iter().collect())
    }

    /// Git displays the first-parent stat before the dense combined patch.
    pub fn combined_history_diff(
        &self,
        entry: &crate::log_show::HistoryEntry,
        paths: &[Vec<u8>],
        style: crate::log_show::HistoryDiff,
        abbreviation: Option<usize>,
    ) -> Result<crate::log_show::CommitDiff, crate::Error> {
        use crate::{
            BStr,
            diff_plumbing::{TreeDiffInput, TreeDiffOptions},
            log_show::{CommitDiff, HistoryDiff},
        };
        let id = entry.id.to_string();
        let result = BStr::new(id.as_bytes());
        let ids: Vec<_> = entry
            .display_parents
            .iter()
            .map(ToString::to_string)
            .collect();
        let parents: Vec<_> = ids.iter().map(|s| BStr::new(s.as_bytes())).collect();
        let mut diff = CommitDiff::default();
        if matches!(style, HistoryDiff::Stat | HistoryDiff::StatPatch) {
            let first = parents
                .first()
                .ok_or(crate::Error::UnsupportedCapability("missing merge parent"))?;
            let rows = self
                .diff_tree(
                    TreeDiffInput::Trees(first, result),
                    &TreeDiffOptions {
                        recursive: true,
                        stats: true,
                        paths,
                        ..Default::default()
                    },
                )?
                .rows;
            diff.stats = rows.into_iter().filter_map(|row| row.stat).collect();
        }
        if matches!(style, HistoryDiff::Patch | HistoryDiff::StatPatch) {
            diff.patch = self.combined_tree_diff(
                result,
                &parents,
                paths,
                true,
                &crate::diff_options::ContentDiff {
                    abbreviation: Some(abbreviation.unwrap_or(7)),
                    ..Default::default()
                },
            )?;
        }
        Ok(diff)
    }

    /// Combined diff of a result commit against two or more parents, as in
    /// `git diff <merge> <parent>...`. Only paths that differ from every
    /// parent are shown; `dense` selects `--cc`.
    pub fn combined_tree_diff(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        paths: &[Vec<u8>],
        dense: bool,
        content: &crate::diff_options::ContentDiff,
    ) -> Result<Vec<u8>, crate::Error> {
        use std::collections::{BTreeMap, BTreeSet};
        use std::io::Write;

        if parents.len() < 2 || parents.len() > 32 {
            return Err(crate::Error::UnsupportedCapability(
                "combined diff needs two to 32 parents",
            ));
        }
        crate::diff::validate_literal_paths(paths)?;
        let common = self.common_anchor()?;
        let tree =
            |revision: &crate::BStr| -> Result<BTreeMap<Vec<u8>, crate::IndexEntry>, crate::Error> {
                let id = self.resolve(revision)?;
                Ok(self
                    .tree_entries_at(&common, id)?
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry))
                    .collect())
            };
        let result = tree(result)?;
        let parents = parents
            .iter()
            .map(|parent| tree(parent))
            .collect::<Result<Vec<_>, _>>()?;
        let selected = |path: &[u8]| {
            paths.is_empty()
                || paths
                    .iter()
                    .any(|spec| crate::log_show::matches_path(spec, path))
        };
        let all: BTreeSet<&Vec<u8>> = result
            .keys()
            .chain(parents.iter().flat_map(|parent| parent.keys()))
            .filter(|path| selected(path))
            .collect();
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        let algorithm = content
            .algorithm
            .or_else(|| {
                self.config_value("diff.algorithm")
                    .and_then(|name| DiffAlgorithm::parse(name).ok())
            })
            .unwrap_or_default();
        let abbreviate = |id: crate::ObjectId| {
            let text = id.to_string();
            let len = content
                .abbreviation
                .unwrap_or(text.len())
                .clamp(4, text.len());
            text[..len].to_owned()
        };
        let hash = self.object_hash();
        let null = crate::ObjectId::null(hash);
        let mut out = Vec::new();
        for path in all {
            let current = result.get(path);
            let sides: Vec<_> = parents.iter().map(|parent| parent.get(path)).collect();
            if sides
                .iter()
                .any(|side| side.map(|e| (e.mode, e.id)) == current.map(|e| (e.mode, e.id)))
            {
                continue;
            }
            let all_missing = sides.iter().all(Option::is_none);
            let deleted = current.is_none();
            let mut data = Vec::with_capacity(sides.len());
            for side in &sides {
                data.push(match side {
                    Some(entry) => crate::diff::diff_blob(&mut objects, entry)?.data,
                    None => Vec::new(),
                });
            }
            let result_data = match current {
                Some(entry) => crate::diff::diff_blob(&mut objects, entry)?.data,
                None => Vec::new(),
            };
            let binary = data
                .iter()
                .any(|side| content.is_binary(side, &result_data));
            let combined_sides: Vec<_> = data.iter().map(|data| CombinedSide { data }).collect();
            let hunks = if binary {
                Vec::new()
            } else {
                combined_hunks(
                    &combined_sides,
                    &result_data,
                    dense,
                    content.context,
                    algorithm,
                )
            };
            let mode_changed = match current {
                Some(entry) => sides
                    .iter()
                    .any(|side| side.map_or(0, |e| e.mode) != entry.mode),
                None => true,
            };
            if dense && !binary && hunks.is_empty() && !mode_changed && !all_missing && !deleted {
                continue;
            }
            out.extend_from_slice(if dense {
                b"diff --cc ".as_slice()
            } else {
                b"diff --combined "
            });
            out.extend_from_slice(path);
            out.push(b'\n');
            let ids = sides
                .iter()
                .map(|side| abbreviate(side.map_or(null, |entry| entry.id)))
                .collect::<Vec<_>>()
                .join(",");
            writeln!(
                out,
                "index {ids}..{}",
                abbreviate(current.map_or(null, |entry| entry.id))
            )?;
            if all_missing && let Some(entry) = current {
                writeln!(out, "new file mode {:06o}", entry.mode)?;
            } else if deleted {
                let modes = sides
                    .iter()
                    .map(|side| format!("{:06o}", side.map_or(0, |entry| entry.mode)))
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(out, "deleted file mode {modes}")?;
            } else if let Some(entry) = current
                && mode_changed
            {
                let modes = sides
                    .iter()
                    .map(|side| format!("{:06o}", side.map_or(0, |e| e.mode)))
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(out, "mode {modes}..{:06o}", entry.mode)?;
            }
            if binary {
                out.extend_from_slice(b"Binary files differ\n");
                continue;
            }
            if hunks.is_empty() {
                continue;
            }
            if all_missing {
                out.extend_from_slice(b"--- /dev/null\n");
            } else {
                out.extend_from_slice(b"--- a/");
                out.extend_from_slice(path);
                out.push(b'\n');
            }
            if deleted {
                out.extend_from_slice(b"+++ /dev/null\n");
            } else {
                out.extend_from_slice(b"+++ b/");
                out.extend_from_slice(path);
                out.push(b'\n');
            }
            out.extend_from_slice(&hunks);
        }
        Ok(out)
    }

    /// First-parent diffstat for combined merge revisions (`diff --cc --stat <merge> <p1> <p2>...`).
    pub fn combined_tree_stats(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        paths: &[Vec<u8>],
        content: &crate::diff_options::ContentDiff,
    ) -> Result<Vec<crate::log_show::FileStat>, crate::Error> {
        use std::collections::{BTreeMap, BTreeSet};

        if parents.len() < 2 || parents.len() > 32 {
            return Err(crate::Error::UnsupportedCapability(
                "combined diff needs two to 32 parents",
            ));
        }
        crate::diff::validate_literal_paths(paths)?;
        let common = self.common_anchor()?;
        let tree =
            |revision: &crate::BStr| -> Result<BTreeMap<Vec<u8>, crate::IndexEntry>, crate::Error> {
                let id = self.resolve(revision)?;
                Ok(self
                    .tree_entries_at(&common, id)?
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry))
                    .collect())
            };
        let result_tree = tree(result)?;
        let parent_trees = parents
            .iter()
            .map(|parent| tree(parent))
            .collect::<Result<Vec<_>, _>>()?;
        let selected = |path: &[u8]| {
            paths.is_empty()
                || paths
                    .iter()
                    .any(|spec| crate::log_show::matches_path(spec, path))
        };
        let all: BTreeSet<&Vec<u8>> = result_tree
            .keys()
            .chain(parent_trees.iter().flat_map(|parent| parent.keys()))
            .filter(|path| selected(path))
            .collect();
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        let mut stats = Vec::new();
        for path in all {
            let current = result_tree.get(path);
            let sides: Vec<_> = parent_trees.iter().map(|parent| parent.get(path)).collect();
            if sides
                .iter()
                .any(|side| side.map(|e| (e.mode, e.id)) == current.map(|e| (e.mode, e.id)))
            {
                continue;
            }
            let old = match sides[0] {
                Some(entry) => crate::diff::diff_blob(&mut objects, entry)?.data,
                None => Vec::new(),
            };
            let new = match current {
                Some(entry) => crate::diff::diff_blob(&mut objects, entry)?.data,
                None => Vec::new(),
            };
            stats.push(compute_file_stat(path.clone(), None, &old, &new, content));
        }
        Ok(stats)
    }

    /// Compute diffstat rows for index/worktree diffs when unmerged entries are present.
    pub fn unmerged_diff_stats(
        &self,
        source: crate::DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &crate::DiffRequest<'_>,
    ) -> Result<UnmergedDiffStats, crate::Error> {
        use std::collections::BTreeMap;

        let none_request = crate::DiffRequest {
            style: crate::log_show::HistoryDiff::None,
            raw: false,
            check: false,
            ..*request
        };
        let listing = self.diff_report(source, paths, &none_request)?;
        if listing.entries.is_empty() {
            return Ok(UnmergedDiffStats {
                rows: Vec::new(),
                different: listing.different,
            });
        }
        let common = self.common_anchor()?;
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        let index = self.index_entries()?;
        let mut stage0 = BTreeMap::<Vec<u8>, &crate::IndexEntry>::new();
        let mut stages = BTreeMap::<Vec<u8>, [Option<&crate::IndexEntry>; 3]>::new();
        for entry in &index {
            if entry.stage == 0 {
                if !entry.intent_to_add {
                    stage0.insert(entry.path.clone(), entry);
                }
            } else if let Some(slot) = stages
                .entry(entry.path.clone())
                .or_default()
                .get_mut(entry.stage.saturating_sub(1) as usize)
            {
                *slot = Some(entry);
            }
        }

        let worktree_mode = matches!(source, crate::DiffSource::IndexToWorktree);
        let baseline: BTreeMap<Vec<u8>, crate::IndexEntry> = match source {
            crate::DiffSource::HeadToIndex => match self.resolve(crate::BStr::new(b"HEAD")) {
                Ok(id) => self
                    .tree_entries_at(&common, id)?
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry))
                    .collect(),
                Err(_) => BTreeMap::new(),
            },
            crate::DiffSource::TreeToIndex(rev) => {
                let id = self.resolve(rev)?;
                self.tree_entries_at(&common, id)?
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry))
                    .collect()
            }
            crate::DiffSource::IndexToWorktree => BTreeMap::new(),
            _ => {
                return Err(crate::Error::UnsupportedCapability(
                    "unmerged diffstat for non-index source",
                ));
            }
        };

        let worktree = if worktree_mode {
            Some(self.worktree_anchor()?)
        } else {
            None
        };
        let mut wt_reader = if let Some(root) = &worktree {
            Some(crate::diff::WorktreeRead::new(
                self,
                root,
                &common,
                &index,
                std::iter::empty(),
            )?)
        } else {
            None
        };
        let mut gitlink_probe = if worktree_mode {
            Some(crate::submodule::worktree::GitlinkProbe::new(self, 0)?)
        } else {
            None
        };

        let full_path = |shown: &[u8]| -> Vec<u8> {
            if request.relative.is_empty() {
                shown.to_vec()
            } else {
                [request.relative, b"/", shown].concat()
            }
        };

        let mut rows = Vec::new();
        for change in &listing.entries {
            let repo_path = full_path(&change.path);
            if change.code == b'U' {
                rows.push(UnmergedStatRow {
                    path: change.path.clone(),
                    from: None,
                    unmerged: true,
                    stat: None,
                });
                if worktree_mode
                    && let Some(ours) = stages.get(&repo_path).and_then(|s| s[1])
                    && let Some(root) = &worktree
                {
                    let old_blob = crate::diff::diff_blob(&mut objects, ours)?;
                    let wt_data = read_worktree_bytes(root, &repo_path)?;
                    if let Some((wt_mode, wt_bytes)) = wt_data {
                        if wt_mode != ours.mode || wt_bytes != old_blob.data {
                            let stat = compute_file_stat(
                                change.path.clone(),
                                None,
                                &old_blob.data,
                                &wt_bytes,
                                &request.content,
                            );
                            rows.push(UnmergedStatRow {
                                path: change.path.clone(),
                                from: None,
                                unmerged: false,
                                stat: Some(stat),
                            });
                        }
                    } else {
                        let stat = compute_file_stat(
                            change.path.clone(),
                            None,
                            &old_blob.data,
                            &[],
                            &request.content,
                        );
                        rows.push(UnmergedStatRow {
                            path: change.path.clone(),
                            from: None,
                            unmerged: false,
                            stat: Some(stat),
                        });
                    }
                }
                continue;
            }
            let from_repo = change
                .rename
                .as_ref()
                .map(|r| full_path(&r.from))
                .unwrap_or_else(|| repo_path.clone());
            let from_shown = change.rename.as_ref().map(|r| r.from.clone());
            if worktree_mode {
                let old_entry = stage0.get(&from_repo).copied();
                let old_blob = old_entry
                    .map(|entry| crate::diff::diff_blob(&mut objects, entry))
                    .transpose()?;
                let old_bytes = old_blob.as_ref().map_or(&[][..], |v| v.data.as_slice());
                let (new_bytes, same_gitlink) = if let Some(entry) = old_entry
                    && entry.mode == 0o160000
                {
                    let mut same = false;
                    let bytes = if let Some(probe) = gitlink_probe.as_mut() {
                        let ignore = probe.ignore_for(
                            &repo_path,
                            request.ignore_submodules,
                            crate::submodule::IgnoreSubmodules::Untracked,
                        )?;
                        match probe.observe(&repo_path, ignore)? {
                            crate::submodule::worktree::GitlinkObservation::Populated(state) => {
                                same = state.head == entry.id;
                                format!("Subproject commit {}\n", state.head).into_bytes()
                            }
                            crate::submodule::worktree::GitlinkObservation::Missing => Vec::new(),
                            _ => old_bytes.to_vec(),
                        }
                    } else {
                        old_bytes.to_vec()
                    };
                    (bytes, same)
                } else if let Some(reader) = wt_reader.as_mut()
                    && let Some(entry) = old_entry
                {
                    let bytes = match reader.change(entry)? {
                        Some((_, Some(version))) => version.data,
                        Some((_, None)) => Vec::new(),
                        None => old_bytes.to_vec(),
                    };
                    (bytes, false)
                } else if let Some(root) = &worktree {
                    (
                        read_worktree_bytes(root, &repo_path)?
                            .map(|(_, data)| data)
                            .unwrap_or_default(),
                        false,
                    )
                } else {
                    (Vec::new(), false)
                };
                let mut stat = compute_file_stat(
                    change.path.clone(),
                    from_shown.clone(),
                    old_bytes,
                    &new_bytes,
                    &request.content,
                );
                if same_gitlink {
                    stat.insertions = 0;
                    stat.deletions = 0;
                }
                rows.push(UnmergedStatRow {
                    path: change.path.clone(),
                    from: from_shown,
                    unmerged: false,
                    stat: Some(stat),
                });
            } else {
                let old_entry = baseline.get(&from_repo).filter(|_| change.code != b'A');
                let new_entry = stage0
                    .get(&repo_path)
                    .copied()
                    .filter(|_| change.code != b'D');
                let old_blob = old_entry
                    .map(|entry| crate::diff::diff_blob(&mut objects, entry))
                    .transpose()?;
                let new_blob = new_entry
                    .map(|entry| crate::diff::diff_blob(&mut objects, entry))
                    .transpose()?;
                let old_bytes = old_blob.as_ref().map_or(&[][..], |v| v.data.as_slice());
                let new_bytes = new_blob.as_ref().map_or(&[][..], |v| v.data.as_slice());
                let stat = compute_file_stat(
                    change.path.clone(),
                    from_shown.clone(),
                    old_bytes,
                    new_bytes,
                    &request.content,
                );
                rows.push(UnmergedStatRow {
                    path: change.path.clone(),
                    from: from_shown,
                    unmerged: false,
                    stat: Some(stat),
                });
            }
        }
        Ok(UnmergedDiffStats {
            rows,
            different: listing.different,
        })
    }
}

/// One row of a diffstat output that may include unmerged entries.
#[derive(Clone)]
pub struct UnmergedStatRow {
    pub path: Vec<u8>,
    pub from: Option<Vec<u8>>,
    pub unmerged: bool,
    pub stat: Option<crate::log_show::FileStat>,
}

/// Diffstat result for index/worktree diffs containing unmerged entries.
#[derive(Clone)]
pub struct UnmergedDiffStats {
    pub rows: Vec<UnmergedStatRow>,
    pub different: bool,
}

fn compute_file_stat(
    path: Vec<u8>,
    from: Option<Vec<u8>>,
    old: &[u8],
    new: &[u8],
    content: &crate::diff_options::ContentDiff,
) -> crate::log_show::FileStat {
    let binary = content.is_binary(old, new);
    let mut row = crate::log_show::FileStat {
        path,
        from,
        insertions: 0,
        deletions: 0,
        binary_sizes: binary.then_some((old.len(), new.len())),
        unchanged_binary: binary && old == new,
    };
    if !binary && old != new {
        let text = crate::diff_options::TextChanges::new(old, new, content);
        text.count(&mut row);
    }
    row
}

fn read_worktree_bytes(
    root: &crate::fsx::Anchor,
    path: &[u8],
) -> Result<Option<(u32, Vec<u8>)>, crate::Error> {
    use std::io::Read;

    let Some(meta) = root.lstat(path).map_err(crate::store::Error::from)? else {
        return Ok(None);
    };
    match meta.kind {
        crate::fsx::Kind::Symlink => {
            let target = root.read_link(path).map_err(crate::store::Error::from)?;
            Ok(Some((0o120000, target)))
        }
        crate::fsx::Kind::File { executable } => {
            let (mut file, _) = root.open_read(path).map_err(crate::store::Error::from)?;
            let mut data = Vec::with_capacity(usize::try_from(meta.len).unwrap_or(0));
            file.read_to_end(&mut data)?;
            let mode = if executable { 0o100755 } else { 0o100644 };
            Ok(Some((mode, data)))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_markers_render_like_git() {
        let ours = b"1\nX\nQ\nZ\n5\n";
        let theirs = b"1\nX\nQ\nY\n5\n";
        let result = b"1\nX\nQ\n<<<<<<< HEAD\nZ\n=======\nY\n>>>>>>> side\n5\n";
        let hunks = combined_hunks(
            &[CombinedSide { data: ours }, CombinedSide { data: theirs }],
            result,
            true,
            3,
            DiffAlgorithm::Myers,
        );
        assert_eq!(
            String::from_utf8_lossy(&hunks),
            "@@@ -1,5 -1,5 +1,9 @@@\n  1\n  X\n  Q\n++<<<<<<< HEAD\n +Z\n++=======\n+ Y\n++>>>>>>> side\n  5\n"
        );
    }

    #[test]
    fn dense_form_drops_hunks_taken_from_one_parent() {
        let ours = b"a\nb\nc\n";
        let theirs = b"a\nB\nc\n";
        let result = b"a\nB\nc\n";
        let sides = [CombinedSide { data: ours }, CombinedSide { data: theirs }];
        assert!(combined_hunks(&sides, result, true, 3, DiffAlgorithm::Myers).is_empty());
        assert!(!combined_hunks(&sides, result, false, 3, DiffAlgorithm::Myers).is_empty());
    }
}
