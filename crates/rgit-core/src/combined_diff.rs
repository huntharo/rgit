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
            let (Some(current), true) = (
                current,
                sides.iter().all(|side| {
                    side.is_some_and(|entry| matches!(entry.mode, 0o100644 | 0o100755))
                }),
            ) else {
                return Err(crate::Error::UnsupportedCapability(
                    "combined diff of added, deleted or special files",
                ));
            };
            if !matches!(current.mode, 0o100644 | 0o100755) {
                return Err(crate::Error::UnsupportedCapability(
                    "combined diff of special files",
                ));
            }
            let mut data = Vec::new();
            for side in sides.iter().flatten() {
                data.push(crate::diff::diff_blob(&mut objects, side)?.data);
            }
            let result_data = crate::diff::diff_blob(&mut objects, current)?.data;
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
            if dense && !binary && hunks.is_empty() {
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
                .flatten()
                .map(|side| abbreviate(side.id))
                .collect::<Vec<_>>()
                .join(",");
            writeln!(out, "index {ids}..{}", abbreviate(current.id))?;
            if sides.iter().flatten().any(|side| side.mode != current.mode) {
                let modes = sides
                    .iter()
                    .flatten()
                    .map(|side| format!("{:06o}", side.mode))
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(out, "mode {modes}..{:06o}", current.mode)?;
            }
            if binary {
                out.extend_from_slice(b"Binary files differ\n");
                continue;
            }
            out.extend_from_slice(b"--- a/");
            out.extend_from_slice(path);
            out.extend_from_slice(b"\n+++ b/");
            out.extend_from_slice(path);
            out.push(b'\n');
            out.extend_from_slice(&hunks);
        }
        Ok(out)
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
