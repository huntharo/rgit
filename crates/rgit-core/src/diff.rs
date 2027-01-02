//! Read-only index/tree/worktree comparisons and byte-preserving patches.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::io::Write;

use crate::diff_options::heading::{Heading, Headings};
use crate::diff_options::{CheckPath, ContentDiff, DiffFilter, TextChanges};
use crate::diff_plumbing::{DiffEndpoint, RawDiff};
use crate::fsx::{Anchor, Kind, Meta};
use crate::inspection::{InspectionObjects, Stat, Time};
use crate::log_show::{CommitDiff, HistoryDiff};
use crate::rename::{self, Rename};
use crate::store::attributes::Attribute;
use crate::store::index::{EntryRef, IndexView};
use crate::write::{MetadataSnapshot, hash_object, read_info_metadata};
use crate::{Error, IndexEntry, ObjectId, ObjectKind, Repository};

/// A changed path and its Git name-status code (A, D, M, T, or U).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub path: Vec<u8>,
    pub code: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffChange {
    pub path: Vec<u8>,
    pub code: u8,
    pub rename: Option<Rename>,
    pub dissimilarity: Option<u8>,
}

impl DiffFilter {
    /// Unlike an active filter that matches no pairs, a disabled filter
    /// preserves empty commits. Git also disables a positive selection
    /// when every selected class has been cancelled by its lowercase form.
    pub fn selection(text: &str) -> Result<Option<Self>, Error> {
        let filter = Self::parse(text)?;
        let positive = text.bytes().any(|code| code.is_ascii_uppercase());
        if text.contains('*') {
            // '*' counts as a positive selector, but cannot match on its own.
            if !positive {
                return Self::parse("acdmrtuxb").map(Some);
            }
        } else if text.is_empty() || positive && !text.bytes().any(|code| filter.matches(code)) {
            return Ok(None);
        }
        Ok(Some(filter))
    }

    /// Apply the filter to one complete set of classified file pairs.
    /// In particular, '*' promotes a matching pair to the whole changeset.
    pub fn retain<T>(&self, rows: &mut Vec<T>, status: impl Fn(&T) -> u8) {
        if !self.selects_all(rows.iter().map(&status)) {
            rows.retain(|row| self.matches(status(row)));
        }
    }

    /// A broken rewrite prints as M followed by a score but is
    /// selected by B. Scores on copies, renames and type changes keep
    /// their ordinary classes.
    pub(crate) fn pair_status(status: u8, score: Option<u8>) -> u8 {
        if status == b'M' && score.is_some_and(|score| score != 0) {
            b'B'
        } else {
            status
        }
    }
}

pub(crate) struct Version {
    pub(crate) mode: u32,
    pub(crate) id: ObjectId,
    pub(crate) data: Vec<u8>,
}

/// Endpoints of a diff, independent of presentation and path selection.
#[derive(Clone, Copy)]
pub enum DiffSource<'a> {
    IndexToWorktree,
    HeadToIndex,
    TreeToIndex(&'a crate::BStr),
    TreeToWorktree(&'a crate::BStr),
    Trees(&'a crate::BStr, &'a crate::BStr),
    TreesById(ObjectId, ObjectId),
}

/// The two revision expressions in one diff operand.
#[derive(Clone, Copy)]
pub struct DiffRange<'a> {
    left: &'a crate::BStr,
    right: &'a crate::BStr,
    symmetric: bool,
}

impl DiffRange<'_> {
    pub fn parse(operand: &crate::BStr) -> Option<DiffRange<'_>> {
        let raw: &[u8] = operand.as_ref();
        let offset = raw.windows(2).position(|pair| pair == b"..")?;
        let (left, rest) = raw.split_at(offset);
        let symmetric = rest.starts_with(b"...");
        let right = &rest[if symmetric { 3 } else { 2 }..];
        fn endpoint(name: &[u8]) -> &crate::BStr {
            crate::BStr::new(if name.is_empty() {
                b"HEAD".as_slice()
            } else {
                name
            })
        }
        Some(DiffRange {
            left: endpoint(left),
            right: endpoint(right),
            symmetric,
        })
    }
}

/// A resolved diff range. The CLI owns diagnostics and output.
pub enum DiffRangeEndpoints {
    MissingRevision,
    InvalidSymmetric(Vec<(ObjectId, ObjectKind)>),
    NoMergeBase,
    Pair {
        left: ObjectId,
        right: ObjectId,
        multiple_bases: bool,
    },
}

#[derive(Clone, Copy)]
pub struct DiffRequest<'a> {
    pub relative: &'a [u8],
    pub pickaxe: crate::history_filter::PickaxeOptions<'a>,
    pub style: HistoryDiff,
    pub renames: Option<u8>,
    pub similarity: SimilarityOptions,
    pub content: ContentDiff<'a>,
    pub order: crate::diff_options::DiffOrder<'a>,
    pub filter: &'a DiffFilter,
    /// Collect byte damage for --dirstat=changes.
    pub dirstat_changes: bool,
    pub raw: bool,
    pub check: bool,
    /// Presentation of changed gitlinks in patches.
    pub submodule: crate::submodule::SubmoduleFormat,
    /// Override `submodule.<name>.ignore` and `diff.ignoreSubmodules`.
    pub ignore_submodules: Option<crate::submodule::IgnoreSubmodules>,
    /// `core.whitespace` from the caller's full config stack; None reads the
    /// repository configuration.
    pub whitespace: Option<crate::diff_options::WhitespaceRules>,
    /// How unmerged worktree paths render in patches.
    pub combined: Combined,
}

/// Combined diff density: `--cc` (the default for unmerged paths) omits
/// hunks taken unchanged from one parent; `-c` shows every changed hunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Combined {
    #[default]
    Dense,
    Full,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SimilarityOptions {
    /// An explicit -l or diff.renameLimit. Zero disables the matrix limit.
    pub rename_limit: Option<usize>,
    /// Effective log/show rename policy. Other diff callers supply a threshold directly.
    pub history_renames: Option<bool>,
    pub copies: Option<u8>,
    pub copies_harder: bool,
    /// The thresholds for supplying a rename source and displaying a rewrite.
    pub rewrites: Option<(u8, u8)>,
}

impl SimilarityOptions {
    pub fn parse_rename_limit(value: &[u8]) -> Result<usize, &'static str> {
        let n = crate::store::config_query::parse_integer(value)?;
        let n = i32::try_from(n).map_err(|_| "out of range")?;
        Ok(usize::try_from(n).unwrap_or(rename::DEFAULT_DIFF_LIMIT))
    }

    pub(crate) fn configure_limit(&mut self, repo: &Repository) -> Result<(), Error> {
        if self.rename_limit.is_none()
            && let Some(value) = repo.config_cow("diff.renamelimit")
        {
            self.rename_limit = Some(
                Self::parse_rename_limit(&value)
                    .map_err(|_| Error::UnsupportedCapability("diff.renameLimit"))?,
            );
        }
        Ok(())
    }

    pub fn history_threshold(self) -> Option<u8> {
        self.copies
            .or(self.history_renames.unwrap_or(true).then_some(50))
    }

    pub(crate) fn active(self) -> bool {
        self.copies.is_some() || self.copies_harder || self.rewrites.is_some()
    }
}

#[derive(Default)]
pub struct DiffReport {
    /// Largest remaining side when exhaustive rename detection was skipped.
    pub needed_rename_limit: usize,
    pub copies_from_modified_only: bool,
    pub entries: Vec<DiffChange>,
    pub raw: Vec<RawDiff>,
    pub issues: Vec<CheckPath>,
    pub conversion_warnings: Vec<(Vec<u8>, &'static str)>,
    pub diff: CommitDiff,
    /// Patch byte offsets with a language-specific word tokenizer. Native
    /// paths never need to be recovered from quoted diff headers.
    pub word_drivers: Vec<(usize, crate::diff_options::WordDriver)>,
    pub different: bool,
    /// Whitespace classes for the pair being reported by `--check`.
    pub(crate) check_rules: crate::diff_options::WhitespaceRules,
    /// Per destination path, bytes removed from the source plus bytes added
    /// to the destination, ignoring moved chunks (`--dirstat=changes`).
    /// Filled when the request sets `dirstat_changes`.
    pub damage: Vec<(Vec<u8>, usize)>,
}

impl RawDiff {
    /// Condensed lifecycle or mode change for the diffstat name column.
    /// A symlink transition takes precedence over the executable bit.
    pub fn compact_summary(&self) -> &'static [u8] {
        crate::store::count_work(|work| work.compact_stat_rows += 1);
        match (self.old.map(|e| e.mode), self.new.map(|e| e.mode)) {
            (None, Some(0o120000)) => b" (new +l)",
            (None, Some(0o100755)) => b" (new +x)",
            (None, Some(_)) => b" (new)",
            (Some(_), None) => b" (gone)",
            (a, b) if a == b => b"",
            (Some(0o120000), Some(_)) => b" (mode -l)",
            (Some(_), Some(0o120000)) => b" (mode +l)",
            (Some(0o100644), Some(0o100755)) => b" (mode +x)",
            (Some(0o100755), Some(0o100644)) => b" (mode -x)",
            _ => b"",
        }
    }
}

/// Bytes not carried from `old` to `new`, counted in newline- or 64-byte-
/// delimited chunks so reordered lines cost nothing.
pub fn change_damage(old: &[u8], new: &[u8]) -> usize {
    crate::rename::changed_bytes(old, new).max(1)
}

/// Verify root worktree and `.git/info` metadata leaves without building a full
/// `WorktreeRead` when all tracked entries are already stat-proven clean.
pub(crate) fn verify_clean_status_metadata(
    repo: &Repository,
    anchor: &Anchor,
    common: &Anchor,
) -> Result<(), Error> {
    crate::conversion::Config::read(&repo.inner)?;
    crate::replace::for_reads(&repo.inner)?;
    check_metadata_leaf(anchor, b".gitignore")?;
    check_metadata_leaf(anchor, b".gitattributes")?;
    if let Some(info) = common.lstat(b"info")? {
        if info.kind != Kind::Dir {
            return Err(Error::UnsupportedCapability(
                "symlink or special .git/info directory",
            ));
        }
        check_metadata_leaf(common, b"info/attributes")?;
        check_metadata_leaf(common, b"info/exclude")?;
    }
    Ok(())
}

impl Repository {
    /// Speculative tree comparisons must never trigger object fetching
    /// or depend on a thread-local replacement policy.
    pub fn can_overlap_tree_diff(&self) -> bool {
        !failpoint_active()
            && !sequential_content_forced()
            && !crate::transport::promisor::configured(&self.inner)
            && crate::replace::base()
                .and_then(|prefix| crate::replace::snapshot(&self.inner, &prefix))
                .is_ok_and(|refs| refs.is_empty())
    }
}

impl Repository {
    /// Resolve tree-ish endpoints or choose the first best merge base for a
    /// symmetric comparison. The right endpoint always supplies the new side.
    pub fn diff_range(&self, range: DiffRange<'_>) -> Result<DiffRangeEndpoints, Error> {
        use crate::store::Error as StoreError;
        let resolve = |name| match self.resolve(name) {
            Ok(id) => Ok(Some(id)),
            Err(Error::MissingObject(_)) => Ok(None),
            Err(Error::Store(error))
                if matches!(
                    *error,
                    StoreError::MissingRef(_)
                        | StoreError::InvalidRef(_)
                        | StoreError::Unsupported("revision syntax")
                        | StoreError::Malformed(
                            "missing commit parent"
                                | "missing commit parent at shallow boundary"
                                | "Path is absent from the tree"
                        )
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        };
        let (Some(left), Some(right)) = (resolve(range.left)?, resolve(range.right)?) else {
            return Ok(DiffRangeEndpoints::MissingRevision);
        };
        if !range.symmetric {
            return Ok(DiffRangeEndpoints::Pair {
                left,
                right,
                multiple_bases: false,
            });
        }
        let db = self.inner.object_database()?;
        let mut invalid = Vec::new();
        let mut peel = |id: ObjectId| -> Result<ObjectId, Error> {
            let (oid, object) = db.peel_tags(id.oid())?;
            if object.kind != ObjectKind::Commit.kernel() {
                invalid.push((oid.into(), object.kind.into()));
            }
            Ok(oid.into())
        };
        let (left, right) = (peel(left)?, peel(right)?);
        if !invalid.is_empty() {
            return Ok(DiffRangeEndpoints::InvalidSymmetric(invalid));
        }
        let bases = self.integration_bases(left, right)?;
        let left = match bases.as_slice() {
            [] => return Ok(DiffRangeEndpoints::NoMergeBase),
            [base] => *base,
            _ => self.first_diff_merge_base(left, right, &bases)?,
        };
        Ok(DiffRangeEndpoints::Pair {
            left,
            right,
            multiple_bases: bases.len() > 1,
        })
    }

    /// Unlike three-dot syntax, --merge-base refuses ambiguous bases.
    pub fn diff_merge_base(
        &self,
        left: &crate::BStr,
        right: &crate::BStr,
    ) -> Result<Vec<ObjectId>, Error> {
        self.integration_bases(self.commit_id(left)?, self.commit_id(right)?)
    }

    fn first_diff_merge_base(
        &self,
        left: ObjectId,
        right: ObjectId,
        bases: &[ObjectId],
    ) -> Result<ObjectId, Error> {
        let limits = crate::GraphLimits::default();
        let common = self.common_anchor()?;
        let shallow = self.history_boundaries(&common, limits)?;
        // Parent edges from the ODB establish the bases. An internally valid
        // commit-graph can affect their ordering, as it does in C Git.
        let commit_graph = if shallow.is_empty()
            && crate::replace::for_reads(&self.inner)?.is_empty()
            && self.config_bool("core.commitgraph")? != Some(false)
        {
            crate::store::commit_graph::WalkGraph::load(
                &common.sub(b"objects")?,
                self.object_hash(),
            )?
        } else {
            None
        };
        let mut objects = InspectionObjects::new(self, &common)?;
        objects.expect_long_walk();
        let mut read = |id| {
            let (_, data) = objects.read(id)?;
            let commit = crate::log_show::Commit::parse(&data, self.object_hash())?;
            let parents = if shallow.contains(&id) {
                Vec::new()
            } else {
                commit.parents
            };
            let date = commit.committer.seconds;
            let generation = commit_graph.as_ref().map_or(0, |graph| {
                graph
                    .position(id.oid())
                    .filter(|&row| {
                        date == graph.time(row)
                            && graph
                                .parents(row)
                                .iter()
                                .map(|&p| graph.id(p))
                                .eq(parents.iter().map(|parent| parent.oid()))
                    })
                    .map_or(u64::MAX, |row| graph.generation(row))
            });
            Ok::<_, Error>(((generation, date), parents))
        };
        let mut dates = BTreeMap::new();
        for &base in bases {
            dates.insert(base, read(base)?.0.1);
        }
        let newest = dates.values().max().copied();
        let mut queue = BinaryHeap::new();
        let mut sequence = 0;
        let mut walk = BTreeMap::new();
        let mut enqueue = |queue: &mut BinaryHeap<_>, walk: &mut BTreeMap<_, _>, id, side| {
            use std::collections::btree_map::Entry;
            let (sides, priority, _) = match walk.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let (priority, parents) = read(id)?;
                    entry.insert((0u8, priority, parents))
                }
            };
            if *sides & side == 0 {
                *sides |= side;
                sequence += 1;
                // Stable ordering preserves endpoint and parent order for ties.
                queue.push((*priority, Reverse(sequence), id));
            }
            Ok::<_, Error>(())
        };
        enqueue(&mut queue, &mut walk, left, 1)?;
        enqueue(&mut queue, &mut walk, right, 2)?;
        while let Some((_, _, id)) = queue.pop() {
            let (sides, _, parents) = &walk[&id];
            if *sides == 3 {
                if dates.get(&id).is_some_and(|date| Some(*date) == newest) {
                    return Ok(id);
                }
                // An ancestor of an already-common commit cannot be a best base.
                continue;
            }
            let sides = *sides;
            for parent in parents.clone() {
                enqueue(&mut queue, &mut walk, parent, sides)?;
            }
        }
        Err(crate::inspection::store_corrupt("merge base disappeared"))
    }

    /// Compare HEAD to the index (`cached`) or the index to tracked worktree files.
    /// Rename detection is disabled; conflicts are reported once with code U.
    pub fn diff_entries(&self, cached: bool) -> Result<Vec<DiffEntry>, Error> {
        Ok(self.diff_selected(index_source(cached), &[], false)?.0)
    }

    /// Render unified patches with three context lines.
    pub fn diff_patch(&self, cached: bool) -> Result<Vec<u8>, Error> {
        Ok(self.diff_selected(index_source(cached), &[], true)?.1)
    }

    /// Compare endpoints once, collecting name status and optionally the patch.
    pub fn diff_selected(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        patch: bool,
    ) -> Result<(Vec<DiffEntry>, Vec<u8>), Error> {
        let style = if patch {
            HistoryDiff::Patch
        } else {
            HistoryDiff::None
        };
        let (entries, diff) = self.diff_with_options(source, paths, style, None)?;
        let entries = entries
            .into_iter()
            .map(|change| DiffEntry {
                path: change.path,
                code: change.code,
            })
            .collect();
        Ok((entries, diff.patch))
    }

    pub fn diff_with_options(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        style: HistoryDiff,
        renames: Option<u8>,
    ) -> Result<(Vec<DiffChange>, CommitDiff), Error> {
        self.diff_with_content(source, paths, style, renames, ContentDiff::default())
    }

    pub(crate) fn diff_with_content(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        style: HistoryDiff,
        renames: Option<u8>,
        content: ContentDiff<'_>,
    ) -> Result<(Vec<DiffChange>, CommitDiff), Error> {
        let report = self.diff_report(
            source,
            paths,
            &DiffRequest {
                dirstat_changes: false,
                relative: b"",
                pickaxe: Default::default(),
                style,
                renames,
                similarity: SimilarityOptions::default(),
                content,
                filter: &DiffFilter::default(),
                order: Default::default(),
                raw: false,
                check: false,
                submodule: crate::submodule::SubmoduleFormat::Short,
                ignore_submodules: None,
                combined: Combined::Dense,
                whitespace: None,
            },
        )?;
        Ok((report.entries, report.diff))
    }

    pub fn diff_report(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &DiffRequest<'_>,
    ) -> Result<DiffReport, Error> {
        self.diff_report_inner(source, paths, request, false, b"")
    }

    /// Diff a nested repository with every displayed path below `prefix`.
    pub(crate) fn diff_report_prefixed(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &DiffRequest<'_>,
        prefix: &[u8],
    ) -> Result<DiffReport, Error> {
        self.diff_report_inner(source, paths, request, false, prefix)
    }

    /// Compare the published commit with its parent, independent of any
    /// partially staged changes still in the index.
    pub fn commit_summary(
        &self,
        outcome: &crate::write::CommitOutcome,
    ) -> Result<DiffReport, Error> {
        let base = outcome
            .parent
            .unwrap_or_else(|| ObjectId::empty_tree(self.object_hash()));
        self.diff_report(
            DiffSource::TreesById(base, outcome.tree),
            &[],
            &DiffRequest {
                dirstat_changes: false,
                relative: b"",
                pickaxe: Default::default(),
                style: HistoryDiff::Stat,
                renames: Some(50),
                similarity: SimilarityOptions::default(),
                content: ContentDiff::default(),
                filter: &DiffFilter::default(),
                order: Default::default(),
                raw: true,
                check: false,
                submodule: crate::submodule::SubmoduleFormat::Short,
                ignore_submodules: None,
                combined: Combined::Dense,
                whitespace: None,
            },
        )
    }

    pub(crate) fn interactive_patch_report(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
    ) -> Result<DiffReport, Error> {
        self.diff_report_inner(
            source,
            paths,
            &DiffRequest {
                dirstat_changes: false,
                relative: b"",
                pickaxe: Default::default(),
                style: HistoryDiff::Patch,
                renames: None,
                similarity: SimilarityOptions::default(),
                content: ContentDiff::default(),
                filter: &DiffFilter::default(),
                order: Default::default(),
                raw: true,
                check: false,
                submodule: crate::submodule::SubmoduleFormat::Short,
                ignore_submodules: None,
                combined: Combined::Dense,
                whitespace: None,
            },
            true,
            b"",
        )
    }

    /// Two blob operands have independent labels but form a single
    /// modified pair, even when their tree paths differ.
    fn blob_diff(
        &self,
        common: &Anchor,
        left: &crate::BStr,
        right: &crate::BStr,
        request: &DiffRequest,
    ) -> Result<DiffReport, Error> {
        fn label(rev: &[u8]) -> &[u8] {
            rev.splitn(2, |&b| b == b':').nth(1).unwrap_or(rev)
        }
        let mut objects = InspectionObjects::new(self, common)?;
        let mut read = |rev: &crate::BStr| {
            let id = self.resolve(rev)?;
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual: kind,
                });
            }
            Ok(Version {
                mode: 0o100644,
                id,
                data,
            })
        };
        let old = read(left)?;
        let new = read(right)?;
        let mut report = DiffReport::default();
        if request
            .pickaxe
            .object
            .is_some_and(|id| id != old.id && id != new.id)
            || old.id == new.id
            || !request.filter.matches(b'M')
        {
            return Ok(report);
        }
        if let Some(mut search) = crate::history_filter::ChangeFilter::new(request.pickaxe, false)?
            && !search.matches_bytes(&old.data, &new.data, &request.content)?
        {
            return Ok(report);
        }
        let (from, to) = (label(left), label(right));
        let display = if from == to {
            to.to_vec()
        } else {
            rename_stat_path(from, to)
        };
        let pair = DiffPair {
            from,
            to,
            old: Some(&old),
            new: Some(&new),
            rename: None,
            copy: false,
            dissimilarity: None,
            unhashed: false,
        };
        let mut abbreviations = request
            .content
            .abbreviation
            .map(|n| self.abbreviations((!request.content.auto_abbrev).then_some(n)))
            .transpose()?;
        let stat = report_pair(
            &mut report,
            &pair,
            display,
            b'M',
            request,
            None,
            abbreviations.as_mut(),
        )?;
        report.entries.push(DiffChange {
            path: to.to_vec(),
            code: b'M',
            rename: None,
            dissimilarity: None,
        });
        let endpoint = |v: &Version| {
            Some(DiffEndpoint {
                id: v.id,
                mode: v.mode,
            })
        };
        report.raw.push(RawDiff {
            path: from.to_vec(),
            from: None,
            old: endpoint(&old),
            new: endpoint(&new),
            status: b'M',
            similarity: None,
            stat,
        });
        Ok(report)
    }

    fn diff_report_inner(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &DiffRequest<'_>,
        interactive: bool,
        prefix: &[u8],
    ) -> Result<DiffReport, Error> {
        if matches!(source, DiffSource::HeadToIndex | DiffSource::TreeToIndex(_)) {
            let git = self.git_dir_anchor()?;
            let hash = self.object_hash();
            let mut pending = crate::store::index::PendingChecksum::default();
            if let Some(report) =
                crate::status::cache_tree::with_verified_v2_index(&git, hash, |v2| {
                    self.diff_report_unverified(
                        source,
                        paths,
                        request,
                        interactive,
                        prefix,
                        &mut pending,
                        Some((v2, std::time::SystemTime::UNIX_EPOCH)),
                    )
                })?
            {
                return Ok(report);
            }
        }
        #[cfg(not(target_os = "macos"))]
        if matches!(source, DiffSource::IndexToWorktree)
            && paths.is_empty()
            && !request.similarity.copies_harder
            && !failpoint_active()
            && !sequential_content_forced()
            && self.config_bool("index.sparse")? != Some(true)
            && matches!(self.config_bool("core.fsmonitor"), Ok(None | Some(false)))
        {
            let git = self.git_dir_anchor()?;
            let hash = self.object_hash();
            let mut pending = crate::store::index::PendingChecksum::default();
            if let Some(report) = crate::status::cache_tree::with_verified_v2_index_mtime(
                &git,
                hash,
                |v2, modified| {
                    if v2.has_fsmonitor() || v2.len() < 512 {
                        return Ok(None);
                    }
                    self.diff_report_v2_worktree(
                        source,
                        paths,
                        request,
                        interactive,
                        prefix,
                        &mut pending,
                        v2,
                        modified,
                    )
                },
            )? {
                return Ok(report);
            }
        }
        let mut pending = crate::store::index::PendingChecksum::default();
        let report = self.diff_report_unverified(
            source,
            paths,
            request,
            interactive,
            prefix,
            &mut pending,
            None,
        );
        // A damaged index outranks whatever it led to.
        pending.finish()?;
        report
    }

    fn resolve_diff_options<'a>(
        &self,
        request: &DiffRequest<'a>,
    ) -> Result<DiffRequest<'a>, Error> {
        let mut options = *request;
        options.similarity.configure_limit(self)?;
        if options.content.indent_heuristic.is_none() {
            options.content.indent_heuristic = self.config_bool("diff.indentheuristic")?;
        }
        options.content.big_file_threshold = self.big_file_threshold()?;
        if options.content.algorithm.is_none() {
            options.content.algorithm = self
                .config_cow("diff.algorithm")
                .as_deref()
                .map(crate::diff_options::DiffAlgorithm::parse)
                .transpose()?;
        }
        Ok(options)
    }

    #[cfg(not(target_os = "macos"))]
    #[allow(clippy::too_many_arguments)]
    fn diff_report_v2_worktree(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &DiffRequest<'_>,
        interactive: bool,
        prefix: &[u8],
        pending: &mut crate::store::index::PendingChecksum,
        v2: &crate::status::cache_tree::BorrowedV2Index<'_>,
        modified: std::time::SystemTime,
    ) -> Result<Option<DiffReport>, Error> {
        let options = self.resolve_diff_options(request)?;
        let anchor = self.worktree_anchor()?;
        let common = self.common_anchor()?;
        let policy = crate::status::StatPolicy::read(self, modified)?;
        let Some((dirty_list, saw_gitlink, parallel_batch)) =
            v2.parallel_stat_dirty(&anchor, &policy)
        else {
            return Ok(None);
        };
        if parallel_batch {
            crate::status::record_parallel_stat_batch();
        }
        if dirty_list.is_empty()
            && !saw_gitlink
            && options.order.start.is_none()
            && self.config_value("core.attributesfile").is_none()
            && !options.content.config_settings.is_some_and(|settings| {
                settings.iter().any(|s| {
                    s.entry.section.as_ref() == b"core"
                        && s.entry.name.as_slice() == b"attributesfile"
                })
            })
        {
            self.inspection_execution_policy()?;
            crate::conversion::Config::read(&self.inner)?;
            crate::replace::for_reads(&self.inner)?;
            self.config_bool("core.sparseCheckout")?;
            check_metadata_leaf(&anchor, b".gitignore")?;
            check_metadata_leaf(&anchor, b".gitattributes")?;
            if let Some(info) = common.lstat(b"info")? {
                if info.kind != Kind::Dir {
                    return Err(Error::UnsupportedCapability(
                        "symlink or special .git/info directory",
                    ));
                }
                check_metadata_leaf(&common, b"info/attributes")?;
                check_metadata_leaf(&common, b"info/exclude")?;
            }
            crate::status::record_clean_diff();
            return Ok(Some(DiffReport::default()));
        }
        if saw_gitlink || dirty_list.len() > 256 {
            return Ok(None);
        }
        self.diff_report_unverified_with_dirty(
            source,
            paths,
            &options,
            interactive,
            prefix,
            pending,
            Some((v2, modified)),
            Some(dirty_list),
        )
        .map(Some)
    }

    /// The report, before the index checksum in `pending` is known to match.
    #[allow(clippy::too_many_arguments)]
    fn diff_report_unverified(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &DiffRequest<'_>,
        interactive: bool,
        prefix: &[u8],
        pending: &mut crate::store::index::PendingChecksum,
        preloaded_v2: Option<(
            &crate::status::cache_tree::BorrowedV2Index<'_>,
            std::time::SystemTime,
        )>,
    ) -> Result<DiffReport, Error> {
        self.diff_report_unverified_with_dirty(
            source,
            paths,
            request,
            interactive,
            prefix,
            pending,
            preloaded_v2,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn diff_report_unverified_with_dirty(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &DiffRequest<'_>,
        interactive: bool,
        prefix: &[u8],
        pending: &mut crate::store::index::PendingChecksum,
        preloaded_v2: Option<(
            &crate::status::cache_tree::BorrowedV2Index<'_>,
            std::time::SystemTime,
        )>,
        preloaded_dirty: Option<Vec<usize>>,
    ) -> Result<DiffReport, Error> {
        use crate::submodule::{
            GITLINK, GitlinkChange, IgnoreSubmodules, SubmoduleFormat,
            worktree::{GitlinkObservation, gitlink_text},
        };
        use DiffSource::{
            HeadToIndex, IndexToWorktree, TreeToIndex, TreeToWorktree, Trees, TreesById,
        };
        let options = self.resolve_diff_options(request)?;
        let request = &options;
        let DiffRequest { style, renames, .. } = *request;
        let count_files = matches!(
            style,
            HistoryDiff::Dirstat {
                mode: crate::log_show::DirstatMode::Files,
                stat: false,
                patch: false,
            }
        ) && matches!(source, Trees(..) | TreesById(..));
        let payload = style != HistoryDiff::None && !count_files || request.check;
        let patch = matches!(style, HistoryDiff::Patch | HistoryDiff::StatPatch);
        let inspect_lines = request.check
            || request.pickaxe.object.is_some()
            || request.pickaxe.lines.is_some()
            || request.pickaxe.needle.is_some()
            || request.content.ignore_blank_lines
            || request.content.whitespace != crate::diff_options::Whitespace::Exact;

        let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
        let selector = specs.selector();
        let selected = |path: &[u8]| path.starts_with(request.relative) && selector.select(path);
        let common = self.common_anchor()?;
        let git = self.git_dir_anchor()?;
        let hash = self.object_hash();
        let resolve = |rev: &crate::BStr, reader: Option<&mut InspectionObjects>| {
            let bytes: &[u8] = rev.as_ref();
            if bytes == crate::submodule::empty_tree(hash).as_bytes() {
                Ok(ObjectId::empty_tree(hash))
            } else if let Some(objects) = reader {
                objects.resolve_revision(self, rev)
            } else {
                self.resolve(rev)
            }
        };
        let mut old;
        let new;
        // Paths whose file differs from the index. Git has no ID for those.
        let mut touched = BTreeSet::new();
        let mut versions = BTreeMap::new();
        let mut unmerged_worktree = BTreeMap::<Vec<u8>, Option<Version>>::new();
        let mut legacy = None;
        let mut conversion_warnings = Vec::new();
        let mut binary_overrides = BTreeMap::new();
        // Gitlink worktree state: (modified, untracked) by path.
        let mut dirty = BTreeMap::new();
        let mut probe = None;
        let mut tree_objects = None;
        // Index rows that stand in for `.gitattributes` files missing from
        // the worktree. Git consults them only when it reads the index.
        let mut indexed_attributes = Vec::new();
        if matches!(source, Trees(..) | TreesById(..)) {
            let mut walk = crate::history_filter::TreeChanges::new(self)?;
            let (left, right) = match source {
                Trees(left, right) => {
                    let left_id = resolve(left, Some(&mut walk.objects))?;
                    let root = match walk.objects.tree_id(left_id, hash) {
                        Err(Error::UnexpectedKind {
                            actual: ObjectKind::Blob,
                            ..
                        }) if paths.is_empty() => {
                            return self.blob_diff(&common, left, right, request);
                        }
                        result => result?,
                    };
                    (root, resolve(right, Some(&mut walk.objects))?)
                }
                TreesById(left, right) => (walk.objects.tree_id(left, hash)?, right),
                _ => unreachable!(),
            };
            let right = walk.objects.tree_id(right, hash)?;
            if left == right {
                tree_objects = Some(walk.objects);
                legacy = Some(Vec::new());
                old = Vec::new();
                new = Vec::new();
            } else if paths.is_empty() && self.can_overlap_tree_diff() {
                let bomb_guard = crate::bomb_guard::BombGuardPolicy::for_repo(self)?;
                let (before, after, staged) = parallel_tree_diff(
                    &mut walk.objects,
                    left,
                    right,
                    request.relative,
                    hash,
                    bomb_guard,
                )?;
                let added = staged.iter().any(|(_, code)| *code == b'A');
                tree_objects = Some(walk.objects);
                legacy = Some(staged);
                old = if added && request.similarity.copies_harder {
                    self.tree_entries_at(&common, left)?
                } else {
                    before
                };
                new = after;
            } else {
                let rows = walk.for_diff(left, right, &specs, request.relative)?;
                tree_objects = Some(walk.objects);
                let mut before = Vec::new();
                let mut after = Vec::new();
                let mut added = false;
                for row in rows.into_values() {
                    added |= row.before.is_none();
                    before.extend(row.before);
                    after.extend(row.after);
                }
                // Unchanged files are potential sources only for -C --find-copies-harder.
                old = if added && request.similarity.copies_harder {
                    // Compute changes before adding unchanged copy sources.
                    legacy = Some(crate::status::staged_changes(&before, &after));
                    self.tree_entries_at(&common, left)?
                } else {
                    before
                };
                new = after;
            }
        } else if let Some((v2, _modified)) = preloaded_v2 {
            #[cfg(not(target_os = "macos"))]
            if let Some(dirty_list) = preloaded_dirty {
                // Fast IndexToWorktree path over a pre-statted BorrowedV2Index
                // with <= 256 dirty entries and no gitlinks/fsmonitor/sparse.
                let anchor = self.worktree_anchor()?;
                let ignorecase = self.config_bool("core.ignorecase")?.unwrap_or(false);
                let mut checked_dirs = std::collections::HashSet::<&[u8]>::new();
                let mut attr_buf = Vec::new();
                let mut push_attr = |attr_path: &[u8]| {
                    let mut pos = v2.lower_bound(attr_path);
                    while pos < v2.len() && v2.path(pos) == attr_path {
                        if let Some(entry) = v2.entry(pos) {
                            indexed_attributes.push(entry);
                        }
                        pos += 1;
                    }
                };
                push_attr(b".gitattributes");
                for &pos in &dirty_list {
                    let path = v2.path(pos);
                    for (idx, &byte) in path.iter().enumerate() {
                        if byte == b'/' && checked_dirs.insert(&path[..idx]) {
                            attr_buf.clear();
                            attr_buf.extend_from_slice(&path[..idx]);
                            attr_buf.extend_from_slice(b"/.gitattributes");
                            push_attr(&attr_buf);
                        }
                    }
                }
                indexed_attributes
                    .sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
                let mut worktree = WorktreeRead::new_lazy_with_snapshot(
                    self,
                    &anchor,
                    &common,
                    ignorecase,
                    MetadataSnapshot::for_worktree_diff(
                        self,
                        request.content.config_settings,
                        ignorecase,
                    )?,
                    indexed_attributes.iter().cloned(),
                    true,
                )?;
                worktree.enable_diff_warnings();
                old = Vec::new();
                let mut working = Vec::new();
                let mut unstaged = Vec::new();
                for pos in dirty_list {
                    let Some(entry) = v2.entry_ref(pos) else {
                        continue;
                    };
                    if !selected(entry.path) {
                        continue;
                    }
                    let change = worktree.change_row(entry, None)?;
                    if (payload || inspect_lines) && change.is_some() {
                        worktree.ensure_diff_metadata(entry.path)?;
                        let attrs = worktree.attributes(entry.path)?;
                        if let Some(binary) = binary_attribute(attrs.get(b"diff".as_slice())) {
                            binary_overrides.insert(entry.path.to_vec(), binary);
                        }
                    }
                    if let Some((code, version)) = change {
                        old.push(entry.to_index_entry());
                        touched.insert(entry.path.to_vec());
                        if let Some(version) = version {
                            let mut current = entry.to_index_entry();
                            current.mode = version.mode;
                            current.id = version.id;
                            current.intent_to_add = false;
                            working.push(current);
                            if payload
                                || inspect_lines
                                || renames.is_some()
                                || request.similarity.rewrites.is_some()
                                || request.similarity.copies.is_some()
                                || request.similarity.copies_harder
                            {
                                versions.insert(entry.path.to_vec(), version);
                            }
                        }
                        unstaged.push((entry.path.to_vec(), code));
                    }
                }
                legacy = Some(unstaged);
                conversion_warnings = worktree.warnings.unwrap_or_default();
                new = working;
            } else {
                use crate::status::cache_tree::{HeadView, head_view_v2, staged_against_v2};
                self.inspection_execution_policy()?;
                let id = match source {
                    HeadToIndex => self.inner.head_id()?.map(ObjectId::from),
                    TreeToIndex(rev) => Some(resolve(rev, None)?),
                    _ => unreachable!("preloaded_v2 without dirty_list is only for cached diffs"),
                };
                let mut head = match id {
                    Some(id) => {
                        let mut objects = InspectionObjects::new(self, &common)?;
                        let root = objects.tree_id(id, hash)?;
                        let cache = v2.cache_tree();
                        let result = head_view_v2(
                            &mut objects,
                            root,
                            hash,
                            v2,
                            cache.as_ref(),
                            crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                        )?;
                        tree_objects = Some(objects);
                        result
                    }
                    None => HeadView::empty(),
                };
                let staged = staged_against_v2(&head.entries, v2, head.outside_shared(v2.len()));
                old = std::mem::take(&mut head.entries);
                if request.similarity.copies_harder && staged.iter().any(|(_, code)| *code == b'A')
                {
                    old.extend(
                        (0..v2.len())
                            .filter(|&pos| head.is_shared(pos))
                            .filter_map(|pos| v2.entry(pos)),
                    );
                }
                new = staged
                    .iter()
                    .filter(|(path, _)| selected(path))
                    .filter_map(|(path, _)| v2.stage_zero(path))
                    .collect();
                if payload || inspect_lines {
                    let changed_count = staged.len() + old.len() + new.len();
                    if changed_count > 0 {
                        if request.similarity.copies_harder || changed_count >= v2.len() / 4 {
                            indexed_attributes = (0..v2.len())
                                .filter(|&pos| {
                                    let path = v2.path(pos);
                                    path.len() >= 14
                                        && path.last() == Some(&b's')
                                        && path.strip_suffix(b".gitattributes").is_some_and(|dir| {
                                            dir.is_empty() || dir.ends_with(b"/")
                                        })
                                })
                                .filter_map(|pos| v2.entry(pos))
                                .collect();
                        } else {
                            let mut checked_dirs = std::collections::HashSet::<&[u8]>::new();
                            let mut attr_buf = Vec::new();
                            let mut push_attr = |attr_path: &[u8]| {
                                let mut pos = v2.lower_bound(attr_path);
                                while pos < v2.len() && v2.path(pos) == attr_path {
                                    if let Some(entry) = v2.entry(pos) {
                                        indexed_attributes.push(entry);
                                    }
                                    pos += 1;
                                }
                            };
                            push_attr(b".gitattributes");
                            for path in staged
                                .iter()
                                .map(|(p, _)| p.as_slice())
                                .chain(old.iter().map(|e| e.path.as_slice()))
                                .chain(new.iter().map(|e| e.path.as_slice()))
                            {
                                for (idx, &byte) in path.iter().enumerate() {
                                    if byte == b'/' && checked_dirs.insert(&path[..idx]) {
                                        attr_buf.clear();
                                        attr_buf.extend_from_slice(&path[..idx]);
                                        attr_buf.extend_from_slice(b"/.gitattributes");
                                        push_attr(&attr_buf);
                                    }
                                }
                            }
                            indexed_attributes.sort_unstable_by(|a, b| {
                                (&a.path, a.stage).cmp(&(&b.path, b.stage))
                            });
                        }
                    }
                }
                legacy = Some(staged);
            }
            #[cfg(target_os = "macos")]
            {
                let _ = preloaded_dirty;
                use crate::status::cache_tree::{HeadView, head_view_v2, staged_against_v2};
                self.inspection_execution_policy()?;
                let id = match source {
                    HeadToIndex => self.inner.head_id()?.map(ObjectId::from),
                    TreeToIndex(rev) => Some(resolve(rev, None)?),
                    _ => unreachable!("preloaded_v2 is only used for cached diffs"),
                };
                let mut head = match id {
                    Some(id) => {
                        let mut objects = InspectionObjects::new(self, &common)?;
                        let root = objects.tree_id(id, hash)?;
                        let cache = v2.cache_tree();
                        let result = head_view_v2(
                            &mut objects,
                            root,
                            hash,
                            v2,
                            cache.as_ref(),
                            crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                        )?;
                        tree_objects = Some(objects);
                        result
                    }
                    None => HeadView::empty(),
                };
                let staged = staged_against_v2(&head.entries, v2, head.outside_shared(v2.len()));
                old = std::mem::take(&mut head.entries);
                if request.similarity.copies_harder && staged.iter().any(|(_, code)| *code == b'A')
                {
                    old.extend(
                        (0..v2.len())
                            .filter(|&pos| head.is_shared(pos))
                            .filter_map(|pos| v2.entry(pos)),
                    );
                }
                new = staged
                    .iter()
                    .filter(|(path, _)| selected(path))
                    .filter_map(|(path, _)| v2.stage_zero(path))
                    .collect();
                if payload || inspect_lines {
                    let changed_count = staged.len() + old.len() + new.len();
                    if changed_count > 0 {
                        if request.similarity.copies_harder || changed_count >= v2.len() / 4 {
                            indexed_attributes = (0..v2.len())
                                .filter(|&pos| {
                                    let path = v2.path(pos);
                                    path.len() >= 14
                                        && path.last() == Some(&b's')
                                        && path.strip_suffix(b".gitattributes").is_some_and(|dir| {
                                            dir.is_empty() || dir.ends_with(b"/")
                                        })
                                })
                                .filter_map(|pos| v2.entry(pos))
                                .collect();
                        } else {
                            let mut checked_dirs = std::collections::HashSet::<&[u8]>::new();
                            let mut attr_buf = Vec::new();
                            let mut push_attr = |attr_path: &[u8]| {
                                let mut pos = v2.lower_bound(attr_path);
                                while pos < v2.len() && v2.path(pos) == attr_path {
                                    if let Some(entry) = v2.entry(pos) {
                                        indexed_attributes.push(entry);
                                    }
                                    pos += 1;
                                }
                            };
                            push_attr(b".gitattributes");
                            for path in staged
                                .iter()
                                .map(|(p, _)| p.as_slice())
                                .chain(old.iter().map(|e| e.path.as_slice()))
                                .chain(new.iter().map(|e| e.path.as_slice()))
                            {
                                for (idx, &byte) in path.iter().enumerate() {
                                    if byte == b'/' && checked_dirs.insert(&path[..idx]) {
                                        attr_buf.clear();
                                        attr_buf.extend_from_slice(&path[..idx]);
                                        attr_buf.extend_from_slice(b"/.gitattributes");
                                        push_attr(&attr_buf);
                                    }
                                }
                            }
                            indexed_attributes.sort_unstable_by(|a, b| {
                                (&a.path, a.stage).cmp(&(&b.path, b.stage))
                            });
                        }
                    }
                }
                legacy = Some(staged);
            }
        } else {
            let worktree_source = matches!(source, IndexToWorktree | TreeToWorktree(_));
            if !worktree_source {
                self.inspection_execution_policy()?;
            }
            // Keep tree-to-worktree expansion overlapped with index decoding.
            // Cached diffs need only the root until the index is available.
            let sparse = if matches!(source, IndexToWorktree)
                && !request.similarity.copies_harder
                && self.config_bool("index.sparse")? == Some(true)
            {
                self.visible_sparse_index(&git, &self.worktree_anchor()?, None)?
            } else {
                None
            };
            let (view, baseline) = if let Some(view) = sparse {
                (view, Ok((Vec::new(), None)))
            } else {
                self.read_index_view_deferred(&git, pending, || -> Result<_, Error> {
                    let id = match source {
                        IndexToWorktree => None,
                        TreeToWorktree(rev) => {
                            return Ok((self.tree_entries_at(&common, resolve(rev, None)?)?, None));
                        }
                        HeadToIndex => self.inner.head_id()?.map(ObjectId::from),
                        TreeToIndex(rev) => Some(resolve(rev, None)?),
                        Trees(..) | TreesById(..) => {
                            unreachable!("handled before reading the index")
                        }
                    };
                    let Some(id) = id else {
                        return Ok((Vec::new(), None));
                    };
                    let mut objects = InspectionObjects::new(self, &common)?;
                    let root = objects.tree_id(id, hash)?;
                    Ok((Vec::new(), Some((objects, root))))
                })?
            };
            let (entries, baseline) = baseline?;
            let collect_attributes = || {
                Vec::from_iter(
                    (0..view.len())
                        .filter(|&pos| {
                            let path = view.path(pos);
                            path.len() >= 14
                                && path.last() == Some(&b's')
                                && path
                                    .strip_suffix(b".gitattributes")
                                    .is_some_and(|dir| dir.is_empty() || dir.ends_with(b"/"))
                        })
                        .filter_map(|pos| view.get(pos))
                        .map(EntryRef::to_index_entry),
                )
            };
            if worktree_source {
                old = entries;
                let anchor = self.worktree_anchor()?;
                // Share status's held-directory metadata walk. Opening each
                // ancestor from the root for every leaf directory dominated
                // warm APFS diffs even when no tracked file was opened.
                let ignorecase = self.config_bool("core.ignorecase")?.unwrap_or(false);
                let from_index = matches!(source, IndexToWorktree);
                let monitor = crate::fsmonitor::precise(self, &git, view.fsmonitor());
                let trust = crate::status::Trust::new(self, &view, monitor.as_ref(), ignorecase)?;
                let mut checks = ContentChecks::new(&view, &trust, paths.is_empty());
                // A plain, fully proven index has no pairs to render. Reuse the
                // same stat window on a miss. APFS needs live generation checks
                // from WorktreeRead and monitor reports must still be honored.
                #[cfg(not(target_os = "macos"))]
                if from_index
                    && paths.is_empty()
                    && request.order.start.is_none()
                    && monitor.is_none()
                    && !failpoint_active()
                    && !sequential_content_forced()
                    && self.config_value("core.attributesfile").is_none()
                    && !request.content.config_settings.is_some_and(|settings| {
                        settings.iter().any(|s| {
                            s.entry.section.as_ref() == b"core"
                                && s.entry.name.as_slice() == b"attributesfile"
                        })
                    })
                    && checks.prove_diff_clean(&anchor)
                {
                    self.inspection_execution_policy()?;
                    crate::conversion::Config::read(&self.inner)?;
                    crate::replace::for_reads(&self.inner)?;
                    self.config_bool("core.sparseCheckout")?;
                    check_metadata_leaf(&anchor, b".gitignore")?;
                    check_metadata_leaf(&anchor, b".gitattributes")?;
                    if let Some(info) = common.lstat(b"info")? {
                        if info.kind != Kind::Dir {
                            return Err(Error::UnsupportedCapability(
                                "symlink or special .git/info directory",
                            ));
                        }
                        check_metadata_leaf(&common, b"info/attributes")?;
                        check_metadata_leaf(&common, b"info/exclude")?;
                    }
                    crate::status::record_clean_diff();
                    return Ok(DiffReport::default());
                }
                #[cfg(not(target_os = "macos"))]
                let collect_attributes_for_dirty = |dirty_positions: &[usize]| -> Vec<IndexEntry> {
                    if dirty_positions.len() >= view.len() / 4 {
                        return collect_attributes();
                    }
                    let mut checked_dirs = std::collections::HashSet::<&[u8]>::new();
                    let mut attr_buf = Vec::new();
                    let mut out = Vec::new();
                    let mut push_attr = |attr_path: &[u8]| {
                        let mut pos = view.lower_bound(attr_path);
                        while let Some(entry) = view.get(pos) {
                            if entry.path != attr_path {
                                break;
                            }
                            out.push(entry.to_index_entry());
                            pos += 1;
                        }
                    };
                    push_attr(b".gitattributes");
                    for &pos in dirty_positions {
                        let path = view.path(pos);
                        for (idx, &byte) in path.iter().enumerate() {
                            if byte == b'/' && checked_dirs.insert(&path[..idx]) {
                                attr_buf.clear();
                                attr_buf.extend_from_slice(&path[..idx]);
                                attr_buf.extend_from_slice(b"/.gitattributes");
                                push_attr(&attr_buf);
                            }
                        }
                    }
                    out.sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
                    out
                };
                #[cfg(not(target_os = "macos"))]
                let use_dirty_attrs = from_index
                    && monitor.is_none()
                    && checks.covers_all_entries()
                    && checks.dirty_count() < view.len() / 4;
                #[cfg(target_os = "macos")]
                let use_dirty_attrs = false;
                indexed_attributes = if use_dirty_attrs {
                    #[cfg(not(target_os = "macos"))]
                    {
                        let dirty = checks.dirty_positions();
                        collect_attributes_for_dirty(&dirty)
                    }
                    #[cfg(target_os = "macos")]
                    {
                        unreachable!()
                    }
                } else {
                    collect_attributes()
                };
                let mut worktree = WorktreeRead::new_lazy_with_snapshot(
                    self,
                    &anchor,
                    &common,
                    ignorecase,
                    MetadataSnapshot::for_worktree_diff(
                        self,
                        request.content.config_settings,
                        ignorecase,
                    )?,
                    indexed_attributes.iter().cloned(),
                    true,
                )?;
                worktree.enable_diff_warnings();
                #[cfg(not(target_os = "macos"))]
                let no_monitor = monitor.is_none();
                worktree.set_monitor(monitor.unwrap_or_default());
                // Merge sorted baseline paths with borrowed index rows.
                // Elide clean pairs on both sides, retaining copy sources
                // when requested and all rows needing gitlink inspection.
                let mut baseline = std::mem::take(&mut old).into_iter().peekable();
                let mut working = Vec::new();
                let mut unstaged = Vec::new();
                #[cfg(target_os = "macos")]
                worktree.enable_apfs_cache(&git, view.modified());
                let mut dirs = crate::status::DirCache::new(&anchor);
                let parallel_stat = checks.parallel_stat();
                #[cfg(not(target_os = "macos"))]
                let only_dirty =
                    from_index && parallel_stat && no_monitor && checks.covers_all_entries();
                #[cfg(target_os = "macos")]
                let only_dirty = false;
                let dirty_list: Vec<usize> = if only_dirty {
                    #[cfg(not(target_os = "macos"))]
                    {
                        checks.dirty_positions()
                    }
                    #[cfg(target_os = "macos")]
                    {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                let mut next_idx = 0usize;
                let iter_len = if only_dirty {
                    dirty_list.len()
                } else {
                    view.len()
                };
                while next_idx < iter_len {
                    let pos = if only_dirty {
                        dirty_list[next_idx]
                    } else {
                        next_idx
                    };
                    next_idx += 1;
                    // A guarded row is plain and already verified
                    // against this index. There is no baseline tree to merge
                    // for index-to-worktree comparisons.
                    if !only_dirty
                        && from_index
                        && parallel_stat
                        && checks.proven(&mut worktree, pos)
                    {
                        continue;
                    }
                    let path = view.path(pos);
                    if !selected(path) {
                        continue;
                    }
                    let Some(entry) = view.get(pos) else { continue };
                    while baseline
                        .peek()
                        .is_some_and(|row| row.path.as_slice() < entry.path)
                    {
                        old.extend(baseline.next());
                    }
                    let before = baseline.next_if(|row| row.path == entry.path);
                    let observed =
                        if entry.stage == 0 && entry.mode == GITLINK && !entry.intent_to_add {
                            let ignore = gitlink_ignore(
                                self,
                                &mut probe,
                                entry.path,
                                request.ignore_submodules,
                            )?;
                            if ignore == IgnoreSubmodules::All {
                                if !from_index {
                                    working.push(entry.to_index_entry());
                                    old.extend(before);
                                }
                                continue;
                            }
                            let probe = probe
                                .as_mut()
                                .ok_or(Error::UnsupportedCapability("worktree required"))?;
                            Some(probe.observe(entry.path, ignore)?)
                        } else {
                            None
                        };
                    let change = match observed {
                        None | Some(GitlinkObservation::Replaced) => {
                            checks.tracked_change(&mut worktree, &mut dirs, pos, entry)?
                        }
                        Some(GitlinkObservation::Missing) => Some((b'D', None)),
                        Some(GitlinkObservation::Unpopulated) => None,
                        Some(GitlinkObservation::Populated(state)) => {
                            let unclean = state.modified || state.untracked;
                            if state.head == entry.id && !unclean {
                                None
                            } else {
                                dirty
                                    .insert(entry.path.to_vec(), (state.modified, state.untracked));
                                Some((
                                    b'M',
                                    Some(Version {
                                        mode: GITLINK,
                                        id: state.head,
                                        data: gitlink_text(state.head, unclean),
                                    }),
                                ))
                            }
                        }
                    };
                    if change.is_none()
                        && entry.stage == 0
                        && !entry.intent_to_add
                        && entry.mode != GITLINK
                        && !request.similarity.copies_harder
                        && before
                            .as_ref()
                            .is_some_and(|row| row.mode == entry.mode && row.id == entry.id)
                    {
                        continue;
                    }
                    // Reuse the conversion snapshot. The built-in binary
                    // macro unsets diff independently of text conversion.
                    if (payload || inspect_lines)
                        && (change.is_some() || !from_index)
                        && entry.stage == 0
                        && entry.mode != GITLINK
                    {
                        worktree.ensure_diff_metadata(entry.path)?;
                        let attrs = worktree.attributes(entry.path)?;
                        if let Some(binary) = binary_attribute(attrs.get(b"diff".as_slice())) {
                            binary_overrides.insert(entry.path.to_vec(), binary);
                        }
                    }
                    old.extend(before);
                    if entry.stage != 0 && matches!(source, TreeToWorktree(_)) {
                        // Against a tree, Git compares an unmerged path's
                        // worktree file like any other; a missing file is a
                        // deletion.
                        if unmerged_worktree.contains_key(entry.path) {
                            continue;
                        }
                        if let Some((version, _)) = worktree.version_row(entry, false, None)? {
                            let mut current = entry.to_index_entry();
                            current.stage = 0;
                            current.mode = version.mode;
                            current.id = version.id;
                            current.intent_to_add = false;
                            working.push(current);
                            versions.insert(entry.path.to_vec(), version);
                        }
                        unmerged_worktree.insert(entry.path.to_vec(), None);
                    } else if entry.stage != 0 {
                        if (style == HistoryDiff::Patch || request.check)
                            && matches!(source, IndexToWorktree)
                            && !unmerged_worktree.contains_key(entry.path)
                        {
                            let version = worktree
                                .version_row(entry, false, None)?
                                .map(|(version, _)| version);
                            unmerged_worktree.insert(entry.path.to_vec(), version);
                        }
                        working.push(entry.to_index_entry());
                    } else if let Some((code, version)) = change {
                        if from_index {
                            old.push(entry.to_index_entry());
                        }
                        touched.insert(entry.path.to_vec());
                        if let Some(version) = version {
                            let mut current = entry.to_index_entry();
                            current.mode = version.mode;
                            current.id = version.id;
                            current.intent_to_add = false;
                            working.push(current);
                            if payload
                                || inspect_lines
                                || renames.is_some()
                                || request.similarity.rewrites.is_some()
                                || request.similarity.copies.is_some()
                                || request.similarity.copies_harder
                            {
                                versions.insert(entry.path.to_vec(), version);
                            }
                        }
                        if from_index {
                            unstaged.push((entry.path.to_vec(), code));
                        }
                    } else if !from_index && !entry.intent_to_add {
                        working.push(entry.to_index_entry());
                    }
                }
                drop(dirs);
                old.extend(baseline);
                if from_index {
                    if request.similarity.copies_harder
                        && unstaged.iter().any(|(_, code)| *code == b'A')
                    {
                        old = view.iter().map(EntryRef::to_index_entry).collect();
                    }
                    legacy = Some(unstaged);
                }
                #[cfg(target_os = "macos")]
                {
                    // The cache records what the index proved.
                    pending.finish()?;
                    worktree.finish_apfs_cache();
                }
                conversion_warnings = worktree.warnings.unwrap_or_default();
                new = working;
            } else {
                use crate::status::cache_tree::{CacheTree, HeadView, head_view};
                let mut head = match baseline {
                    Some((mut objects, root)) => {
                        let cache = CacheTree::for_index(&view, hash)?;
                        let result = head_view(
                            &mut objects,
                            root,
                            hash,
                            &view,
                            Some(&cache),
                            crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                        )?;
                        tree_objects = Some(objects);
                        result
                    }
                    None => HeadView::empty(),
                };
                let staged = crate::status::staged_against_rows(
                    &head.entries,
                    &view,
                    head.outside_shared(view.len()),
                );
                old = std::mem::take(&mut head.entries);
                if request.similarity.copies_harder && staged.iter().any(|(_, code)| *code == b'A')
                {
                    old.extend(
                        (0..view.len())
                            .filter(|&pos| head.is_shared(pos))
                            .filter_map(|pos| view.get(pos))
                            .map(EntryRef::to_index_entry),
                    );
                }
                new = staged
                    .iter()
                    .filter(|(path, _)| selected(path))
                    .filter_map(|(path, _)| view.stage_zero(path))
                    .chain(
                        head.outside_shared(view.len())
                            .filter(|&pos| view.stage(pos) != 0)
                            .filter_map(|pos| view.get(pos))
                            .filter(|entry| selected(entry.path)),
                    )
                    .map(EntryRef::to_index_entry)
                    .collect();
                if payload || inspect_lines {
                    let changed_count = staged.len() + old.len() + new.len();
                    if changed_count > 0 {
                        if request.similarity.copies_harder || changed_count >= view.len() / 4 {
                            indexed_attributes = collect_attributes();
                        } else {
                            let mut checked_dirs = std::collections::HashSet::<&[u8]>::new();
                            let mut attr_buf = Vec::new();
                            let mut push_attr = |attr_path: &[u8]| {
                                let mut pos = view.lower_bound(attr_path);
                                while let Some(entry) = view.get(pos) {
                                    if entry.path != attr_path {
                                        break;
                                    }
                                    indexed_attributes.push(entry.to_index_entry());
                                    pos += 1;
                                }
                            };
                            push_attr(b".gitattributes");
                            for path in staged
                                .iter()
                                .map(|(p, _)| p.as_slice())
                                .chain(old.iter().map(|e| e.path.as_slice()))
                                .chain(new.iter().map(|e| e.path.as_slice()))
                            {
                                for (idx, &byte) in path.iter().enumerate() {
                                    if byte == b'/' && checked_dirs.insert(&path[..idx]) {
                                        attr_buf.clear();
                                        attr_buf.extend_from_slice(&path[..idx]);
                                        attr_buf.extend_from_slice(b"/.gitattributes");
                                        push_attr(&attr_buf);
                                    }
                                }
                            }
                            indexed_attributes.sort_unstable_by(|a, b| {
                                (&a.path, a.stage).cmp(&(&b.path, b.stage))
                            });
                        }
                    }
                }
                legacy = Some(staged);
            }
        }
        let conflicts: BTreeSet<_> = new
            .iter()
            .filter(|entry| entry.stage != 0 && selected(&entry.path))
            .map(|entry| entry.path.clone())
            .collect();
        let combined_worktree = style == HistoryDiff::Patch && matches!(source, IndexToWorktree);
        // `--check` compares an unmerged path's "ours" stage with its file.
        let check_worktree = request.check && matches!(source, IndexToWorktree);
        // Against the index, Git names each unmerged path without a patch.
        let unmerged_index =
            style == HistoryDiff::Patch && matches!(source, HeadToIndex | TreeToIndex(_));
        if style != HistoryDiff::None
            && !conflicts.is_empty()
            && !combined_worktree
            && !unmerged_index
        {
            return Err(Error::UnsupportedCapability("combined conflict patches"));
        }
        let mut stages = BTreeMap::<Vec<u8>, [Option<IndexEntry>; 3]>::new();
        if combined_worktree || check_worktree {
            for entry in new.iter().filter(|entry| conflicts.contains(&entry.path)) {
                if let Some(slot) = stages
                    .entry(entry.path.clone())
                    .or_default()
                    .get_mut(entry.stage.saturating_sub(1) as usize)
                {
                    *slot = Some(entry.clone());
                }
            }
        }
        let mut changes: Vec<_> = legacy
            .unwrap_or_else(|| {
                let mut changes = crate::status::staged_changes(&old, &new);
                // A dirty checkout keeps its commit, so tree comparison alone
                // misses it.
                for path in dirty.keys() {
                    if !changes.iter().any(|(changed, _)| changed == path)
                        && old
                            .iter()
                            .any(|entry| entry.path == *path && entry.mode == GITLINK)
                    {
                        changes.push((path.clone(), b'M'));
                    }
                }
                changes
            })
            .into_iter()
            .filter(|(path, _)| selected(path))
            .chain(conflicts.into_iter().map(|path| (path, b'U')))
            .map(|(path, code)| DiffChange {
                path,
                code,
                rename: None,
                dissimilarity: None,
            })
            .collect();
        selector.check()?;
        changes.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        {
            let gitlinks: BTreeSet<&[u8]> = old
                .iter()
                .chain(&new)
                .filter(|entry| entry.mode == GITLINK)
                .map(|entry| entry.path.as_slice())
                .collect();
            if !gitlinks.is_empty() {
                let mut hidden = BTreeSet::new();
                for path in gitlinks {
                    if gitlink_ignore(self, &mut probe, path, request.ignore_submodules)?
                        == IgnoreSubmodules::All
                    {
                        hidden.insert(path.to_vec());
                    }
                }
                changes.retain(|change| !hidden.contains(&change.path));
            }
        }
        let mut report = DiffReport {
            conversion_warnings,
            ..DiffReport::default()
        };
        if changes.is_empty() && request.order.start.is_none() {
            return Ok(report);
        }
        let mut objects = match tree_objects {
            Some(objects) => objects,
            None => {
                let mut objects = InspectionObjects::new(self, &common)?;
                if changes.len() >= 8 {
                    objects.expect_long_walk();
                }
                objects
            }
        };
        let mut whitespace = WhitespaceLookup::new(self, request)?;
        let mut abbreviations = if patch && request.content.abbreviation.is_some() {
            Some(
                self.abbreviations(
                    request
                        .content
                        .abbreviation
                        .filter(|_| !request.content.auto_abbrev),
                )?,
            )
        } else {
            None
        };
        let mut headings = if payload || inspect_lines {
            Headings::new(
                self,
                request.content.textconv_drivers,
                request.content.config_settings,
                indexed_attributes,
                patch,
            )
        } else {
            Headings::default()
        };
        let changed: BTreeSet<_> = changes
            .iter()
            .map(|change| change.path.as_slice())
            .collect();
        let all_copy_sources =
            request.similarity.copies_harder && changes.iter().any(|change| change.code == b'A');
        let before: BTreeMap<_, _> = old
            .iter()
            .filter(|entry| {
                entry.stage == 0 && (all_copy_sources || changed.contains(entry.path.as_slice()))
            })
            .map(|entry| (entry.path.as_slice(), entry))
            .collect();
        let after: BTreeMap<_, _> = new
            .iter()
            .filter(|entry| entry.stage == 0 && !entry.intent_to_add)
            .map(|entry| (entry.path.as_slice(), entry))
            .collect();
        let needs_similarity = request.similarity.rewrites.is_some()
            || ((renames.is_some() || request.similarity.active())
                && changes.iter().any(|c| c.code == b'A')
                && (request.similarity.active() || changes.iter().any(|c| c.code == b'D')));
        let (hashed, needed) = if !needs_similarity {
            (BTreeSet::new(), crate::RenameWarning::default())
        } else if versions.is_empty() && touched.is_empty() && self.can_overlap_tree_diff() {
            classify_similarity_odb(
                &mut changes,
                &before,
                &after,
                renames,
                request.similarity,
                &mut objects,
            )?
        } else {
            classify_similarity(
                &mut changes,
                &before,
                &after,
                renames,
                request.similarity,
                |path| touched.contains(path),
                |entry, old| match (!old).then(|| versions.get(&entry.path)).flatten() {
                    Some(version) => Ok(version.data.clone()),
                    None => Ok(diff_blob(&mut objects, entry)?.data),
                },
            )?
        };
        report.needed_rename_limit = needed.needed;
        report.copies_from_modified_only = needed.modified_only;
        if let Some(id) = request.pickaxe.object {
            changes.retain(|change| {
                let path = change.path.as_slice();
                let from = change.rename.as_ref().map_or(path, |r| &r.from);
                before.get(from).is_some_and(|e| e.id == id)
                    || versions
                        .get(path)
                        .map(|v| v.id)
                        .or_else(|| after.get(path).map(|e| e.id))
                        == Some(id)
            });
        }
        if let Some(mut search) = crate::history_filter::ChangeFilter::new(request.pickaxe, false)?
        {
            let mut keep = Vec::new();
            for change in &changes {
                let path = change.path.as_slice();
                let from = change.rename.as_ref().map_or(path, |r| &r.from);
                let old = before.get(from).filter(|_| change.code != b'A');
                let new = after.get(path);
                let matched =
                    if old.map(|e| e.id) == new.map(|e| e.id) && !versions.contains_key(path) {
                        false
                    } else {
                        let a = old.map(|e| diff_blob(&mut objects, e)).transpose()?;
                        let stored;
                        let b = if let Some(version) = versions.get(path) {
                            Some(version)
                        } else {
                            stored = new.map(|e| diff_blob(&mut objects, e)).transpose()?;
                            stored.as_ref()
                        };
                        search.matches_bytes(
                            a.as_ref().map_or(&[], |v| &v.data),
                            b.map_or(&[], |v| &v.data),
                            &request.content,
                        )?
                    };
                keep.push(matched);
                if request.pickaxe.all && matched {
                    break;
                }
            }
            if request.pickaxe.all {
                if !keep.contains(&true) {
                    changes.clear();
                }
            } else {
                changes = changes
                    .into_iter()
                    .zip(keep)
                    .filter_map(|(c, yes)| yes.then_some(c))
                    .collect();
            }
        }
        request.filter.retain(&mut changes, |change| {
            DiffFilter::pair_status(change.code, change.dissimilarity)
        });
        request.order.apply(&mut changes, |c| &c.path)?;
        let worktree = matches!(source, IndexToWorktree | TreeToWorktree(_));
        // Parallelize independent tree-to-tree blob reads, line alignment
        // (Myers/Histogram/Patience/Minimal), and patch/stat formatting across
        // worker chunks while merging results in exact path order.
        #[cfg(unix)]
        if matches!(source, Trees(..) | TreesById(..))
            && changes.len() >= 64
            && request.submodule == SubmoduleFormat::Short
            && !interactive
            && !request.check
            && request.relative.is_empty()
            && matches!(
                style,
                HistoryDiff::Patch | HistoryDiff::Stat | HistoryDiff::StatPatch
            )
            && versions.is_empty()
            && binary_overrides.is_empty()
            && !headings.has_attr_tree_source()
            && self.can_overlap_tree_diff()
        {
            objects.prepare_parallel_reads(changes.len().saturating_mul(2));
            let max_lanes = 4usize;
            let lanes = std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(max_lanes))
                .min((changes.len() / 32).max(1));
            if lanes > 1 {
                let chunk_size = (changes.len() / (lanes * 4)).clamp(8, 64);
                let chunks: Vec<&[DiffChange]> = changes.chunks(chunk_size).collect();
                let num_chunks = chunks.len();
                let active_lanes = lanes.min(num_chunks);
                let next_chunk = std::sync::atomic::AtomicUsize::new(0);
                let results: Vec<std::sync::Mutex<Option<DiffReport>>> = (0..num_chunks)
                    .map(|_| std::sync::Mutex::new(None))
                    .collect();
                let io = crate::fsx::current_io_scope();
                let abbrev_opt = request
                    .content
                    .abbreviation
                    .filter(|_| !request.content.auto_abbrev);
                let run_lane = |lane_objects: &mut InspectionObjects,
                                lane_headings: &mut Headings<'_>,
                                lane_abbrev: &mut Option<crate::log_show::Abbreviations>|
                 -> Result<(), Error> {
                    loop {
                        let idx = next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= chunks.len() {
                            break;
                        }
                        let mut local = DiffReport::default();
                        for change in chunks[idx] {
                            let path = change.path.as_slice();
                            let from = change.rename.as_ref().map_or(path, |r| &r.from);
                            let old_entry = before
                                .get(from)
                                .filter(|_| change.code != b'A')
                                .filter(|entry| !entry.intent_to_add || change.code == b'D');
                            let new_entry = after.get(path);
                            let mut stat = None;
                            if count_files && old_entry.map(|e| e.id) != new_entry.map(|e| e.id) {
                                local.damage.push(([prefix, path].concat(), 1));
                            }
                            if change.code != b'U' && (payload || inspect_lines) {
                                let (old, new) = diff_blob_pair(
                                    lane_objects,
                                    old_entry.copied(),
                                    new_entry.copied(),
                                )?;
                                let path_attrs = lane_headings.for_path(path)?;
                                let binary = path_attrs.binary.unwrap_or_else(|| {
                                    request.content.is_binary(
                                        old.as_ref().map_or(b"".as_slice(), |v| &v.data),
                                        new.as_ref().map_or(b"".as_slice(), |v| &v.data),
                                    )
                                });
                                let display = change.rename.as_ref().map_or_else(
                                    || change.path.clone(),
                                    |rename| rename_stat_path(&rename.from, path),
                                );
                                let display = [prefix, display.as_slice()].concat();
                                let from_shown =
                                    [prefix, change.rename.as_ref().map_or(path, |r| &r.from)]
                                        .concat();
                                let to_shown = [prefix, path].concat();
                                let same_gitlink =
                                    old.as_ref().zip(new.as_ref()).is_some_and(|(a, b)| {
                                        a.mode == GITLINK && b.mode == GITLINK && a.id == b.id
                                    });
                                let pair = DiffPair {
                                    from: &from_shown,
                                    to: &to_shown,
                                    old: old.as_ref(),
                                    new: new.as_ref(),
                                    rename: change.rename.as_ref(),
                                    copy: change.code == b'C',
                                    dissimilarity: change.dissimilarity,
                                    unhashed: before.contains_key(path) && touched.contains(path),
                                };
                                let patch_start = local.diff.patch.len();
                                stat = report_pair(
                                    &mut local,
                                    &pair,
                                    display,
                                    change.code,
                                    request,
                                    Some(PairAttributes {
                                        heading: path_attrs.heading,
                                        binary,
                                    }),
                                    lane_abbrev.as_mut(),
                                )?;
                                if local.diff.patch.len() > patch_start
                                    && path_attrs.words != Default::default()
                                {
                                    local.word_drivers.push((patch_start, path_attrs.words));
                                }
                                if same_gitlink && let Some(row) = &mut stat {
                                    row.insertions = 0;
                                    row.deletions = 0;
                                    if let Some(last) = local.diff.stats.last_mut() {
                                        last.insertions = 0;
                                        last.deletions = 0;
                                    }
                                }
                            } else {
                                local.different = true;
                            }
                            if request.raw || style == HistoryDiff::Stat {
                                local.raw.push(raw_row(
                                    change,
                                    old_entry,
                                    new_entry,
                                    touched.contains(path) && !hashed.contains(path),
                                    false,
                                    stat,
                                ));
                            }
                            local.entries.push(change.clone());
                        }
                        *results[idx]
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(local);
                    }
                    Ok(())
                };
                let worker_ok = std::thread::scope(|scope| -> Result<bool, Error> {
                    let worker_count = active_lanes.saturating_sub(1);
                    let mut readers = Vec::with_capacity(worker_count);
                    for _ in 0..worker_count {
                        let mut lane_objects = match objects.history_reader() {
                            Some(reader) => reader,
                            None => InspectionObjects::new(self, &common)?,
                        };
                        lane_objects.expect_long_walk();
                        lane_objects.set_delta_cache_limit(1024 * 1024);
                        readers.push(lane_objects);
                    }
                    let mut handles = Vec::with_capacity(worker_count);
                    for mut lane_objects in readers {
                        let io = io.clone();
                        let run_lane = &run_lane;
                        let repo = self;
                        handles.push(std::thread::Builder::new().spawn_scoped(
                            scope,
                            move || -> Result<(), Error> {
                                let _guard = crate::fsx::enter_io_scope(io);
                                let mut lane_headings = if payload || inspect_lines {
                                    Headings::new(
                                        repo,
                                        request.content.textconv_drivers,
                                        request.content.config_settings,
                                        Vec::new(),
                                        patch,
                                    )
                                } else {
                                    Headings::default()
                                };
                                let mut lane_abbrev =
                                    if patch && request.content.abbreviation.is_some() {
                                        Some(repo.abbreviations(abbrev_opt)?)
                                    } else {
                                        None
                                    };
                                run_lane(&mut lane_objects, &mut lane_headings, &mut lane_abbrev)
                            },
                        )?);
                    }
                    let mut main_abbrev = if patch && request.content.abbreviation.is_some() {
                        Some(self.abbreviations(abbrev_opt)?)
                    } else {
                        None
                    };
                    let main_res = run_lane(&mut objects, &mut headings, &mut main_abbrev);
                    let mut worker_err = None;
                    for h in handles {
                        if let Err(err) = h
                            .join()
                            .map_err(|_| crate::inspection::store_corrupt("diff worker failed"))?
                            && worker_err.is_none()
                        {
                            worker_err = Some(err);
                        }
                    }
                    main_res?;
                    if let Some(err) = worker_err {
                        return Err(err);
                    }
                    Ok(true)
                })?;
                if worker_ok {
                    let mut done_chunks = Vec::with_capacity(results.len());
                    let mut total_patch = 0usize;
                    let mut total_stats = 0usize;
                    let mut total_raw = 0usize;
                    for slot in results {
                        if let Some(chunk) = slot
                            .into_inner()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                        {
                            total_patch += chunk.diff.patch.len();
                            total_stats += chunk.diff.stats.len();
                            total_raw += chunk.raw.len();
                            done_chunks.push(chunk);
                        }
                    }
                    report.diff.patch.reserve(total_patch);
                    report.diff.stats.reserve(total_stats);
                    report.raw.reserve(total_raw);
                    report.entries.reserve(changes.len());
                    for chunk in done_chunks {
                        let patch_offset = report.diff.patch.len();
                        for (off, drv) in chunk.word_drivers {
                            report.word_drivers.push((patch_offset + off, drv));
                        }
                        report.diff.patch.extend_from_slice(&chunk.diff.patch);
                        report.diff.stats.extend(chunk.diff.stats);
                        report.raw.extend(chunk.raw);
                        report.damage.extend(chunk.damage);
                        for _ in 0..chunk.entries.len() {
                            crate::store::bump_patch_worker_pair();
                        }
                        report.entries.extend(chunk.entries);
                        report.different |= chunk.different;
                    }
                    return Ok(report);
                }
            }
        }

        let mut render = |mut change: DiffChange,
                          objects: &mut InspectionObjects|
         -> Result<(), Error> {
            let original;
            let path = if request.relative.is_empty() {
                change.path.as_slice()
            } else {
                original = std::mem::take(&mut change.path);
                change.path = relative_name(&original, request.relative).to_vec();
                original.as_slice()
            };
            let from = change.rename.as_ref().map_or(path, |rename| &rename.from);
            let old_entry = before
                .get(from)
                .filter(|_| change.code != b'A')
                .filter(|entry| !entry.intent_to_add || change.code == b'D');
            let new_entry = after.get(path);
            let mut stat = None;
            if !request.relative.is_empty()
                && let Some(rename) = &mut change.rename
            {
                rename.from = relative_name(&rename.from, request.relative).to_vec();
            }
            let shown = change.path.as_slice();
            // An exact move or chmod changes metadata only. One-sided
            // entries count even for empty blobs. Pair inexact renames first
            // so that only the destination contributes to its directory.
            if count_files && old_entry.map(|e| e.id) != new_entry.map(|e| e.id) {
                let path_bytes = if prefix.is_empty() {
                    shown.to_vec()
                } else {
                    [prefix, shown].concat()
                };
                report.damage.push((path_bytes, 1));
            }
            let gitlink_only = old_entry.is_none_or(|entry| entry.mode == GITLINK)
                && new_entry.is_none_or(|entry| entry.mode == GITLINK)
                && (old_entry.is_some() || new_entry.is_some());
            if change.code != b'U'
                && style == HistoryDiff::Patch
                && request.submodule != SubmoduleFormat::Short
                && gitlink_only
                && change.rename.is_none()
            {
                let (modified, untracked) = dirty.get(path).copied().unwrap_or_default();
                let current = versions.remove(path);
                self.gitlink_summary(
                    &GitlinkChange {
                        path,
                        old: old_entry.map(|entry| entry.id),
                        new: current
                            .as_ref()
                            .map(|version| version.id)
                            .or_else(|| new_entry.map(|entry| entry.id)),
                        modified,
                        untracked,
                        worktree,
                    },
                    request,
                    prefix,
                    &mut report.diff.patch,
                )?;
                report.different = true;
                if request.raw {
                    report.raw.push(raw_row(
                        &change,
                        old_entry,
                        new_entry,
                        worktree,
                        interactive,
                        None,
                    ));
                }
                report.entries.push(change);
                return Ok(());
            }
            if change.code != b'U' && (payload || inspect_lines) {
                let (old, new) = if let Some(version) = versions.remove(path) {
                    (
                        old_entry.map(|e| diff_blob(objects, e)).transpose()?,
                        Some(version),
                    )
                } else {
                    diff_blob_pair(objects, old_entry.copied(), new_entry.copied())?
                };
                let path_attrs = headings.for_path(path)?;
                let binary = if path_attrs.from_tree {
                    path_attrs.binary
                } else {
                    binary_overrides.get(path).copied().or(path_attrs.binary)
                }
                .unwrap_or_else(|| {
                    request.content.is_binary(
                        old.as_ref().map_or(b"".as_slice(), |version| &version.data),
                        new.as_ref().map_or(b"".as_slice(), |version| &version.data),
                    )
                });
                if interactive && binary {
                    return Ok(());
                }
                let display = change.rename.as_ref().map_or_else(
                    || change.path.clone(),
                    |rename| rename_stat_path(&rename.from, shown),
                );
                let display = [prefix, display.as_slice()].concat();
                let from_shown =
                    [prefix, change.rename.as_ref().map_or(shown, |r| &r.from)].concat();
                let to_shown = [prefix, shown].concat();
                let same_gitlink = old
                    .as_ref()
                    .zip(new.as_ref())
                    .is_some_and(|(a, b)| a.mode == GITLINK && b.mode == GITLINK && a.id == b.id);
                let pair = DiffPair {
                    from: &from_shown,
                    to: &to_shown,
                    old: old.as_ref(),
                    new: new.as_ref(),
                    rename: change.rename.as_ref(),
                    copy: change.code == b'C',
                    dissimilarity: change.dissimilarity,
                    // Rename detection hashes the files it offers.
                    unhashed: before.contains_key(path) && touched.contains(path),
                };
                if request.check {
                    report.check_rules = whitespace.rules(path)?;
                }
                // Path and raw rows describe the original pair. Content options
                // affect patches, statistics, checks and the difference bit.
                let patch_start = report.diff.patch.len();
                stat = report_pair(
                    &mut report,
                    &pair,
                    display,
                    change.code,
                    request,
                    Some(PairAttributes {
                        heading: path_attrs.heading,
                        binary,
                    }),
                    abbreviations.as_mut(),
                )?;
                if report.diff.patch.len() > patch_start && path_attrs.words != Default::default() {
                    report.word_drivers.push((patch_start, path_attrs.words));
                }
                // Only the recorded commit counts towards statistics; a
                // dirty marker alone changes no lines.
                if same_gitlink && let Some(row) = &mut stat {
                    row.insertions = 0;
                    row.deletions = 0;
                    if let Some(last) = report.diff.stats.last_mut() {
                        last.insertions = 0;
                        last.deletions = 0;
                    }
                }
            } else {
                report.different = true;
                if change.code == b'U' && unmerged_index {
                    report.diff.patch.extend_from_slice(b"* Unmerged path ");
                    report.diff.patch.extend_from_slice(prefix);
                    report.diff.patch.extend_from_slice(shown);
                    report.diff.patch.push(b'\n');
                }
                if change.code == b'U'
                    && (combined_worktree || check_worktree)
                    && let Some(stages) = stages.get(path)
                {
                    let current = unmerged_worktree.remove(path).flatten();
                    if check_worktree && let Some(ours) = &stages[1] {
                        let old = diff_blob(objects, ours)?;
                        let shown = [prefix, shown].concat();
                        report.check_rules = whitespace.rules(path)?;
                        report_pair(
                            &mut report,
                            &DiffPair {
                                from: &shown,
                                to: &shown,
                                old: Some(&old),
                                new: current.as_ref(),
                                rename: None,
                                copy: false,
                                dissimilarity: None,
                                unhashed: false,
                            },
                            shown.clone(),
                            b'M',
                            request,
                            None,
                            abbreviations.as_mut(),
                        )?;
                    }
                    if combined_worktree {
                        render_unmerged(
                            &mut report.diff.patch,
                            shown,
                            stages,
                            current,
                            objects,
                            &options,
                        )?;
                    }
                }
            }
            if request.raw || style == HistoryDiff::Stat {
                report.raw.push(raw_row(
                    &change,
                    old_entry,
                    new_entry,
                    touched.contains(path) && !hashed.contains(path),
                    interactive,
                    stat,
                ));
            }
            report.entries.push(change);
            Ok(())
        };
        for change in changes {
            render(change, &mut objects)?;
        }
        Ok(report)
    }
}

fn relative_name<'a>(path: &'a [u8], prefix: &[u8]) -> &'a [u8] {
    let path = path.strip_prefix(prefix).unwrap_or(path);
    path.strip_prefix(b"/").unwrap_or(path)
}

fn gitlink_ignore<'r>(
    repo: &'r Repository,
    probe: &mut Option<crate::submodule::worktree::GitlinkProbe<'r>>,
    path: &[u8],
    explicit: Option<crate::submodule::IgnoreSubmodules>,
) -> Result<crate::submodule::IgnoreSubmodules, Error> {
    use crate::submodule::IgnoreSubmodules;
    if repo.inner.worktree_anchor().is_none() {
        return Ok(explicit.unwrap_or(IgnoreSubmodules::Untracked));
    }
    let probe = match probe {
        Some(probe) => probe,
        None => probe.insert(crate::submodule::worktree::GitlinkProbe::new(repo, 0)?),
    };
    probe.ignore_for(path, explicit, IgnoreSubmodules::Untracked)
}

fn raw_row(
    change: &DiffChange,
    old_entry: Option<&&IndexEntry>,
    new_entry: Option<&&IndexEntry>,
    unhashed: bool,
    interactive: bool,
    stat: Option<crate::log_show::FileStat>,
) -> RawDiff {
    let endpoint = |entry: &&IndexEntry, unset| DiffEndpoint {
        mode: entry.mode,
        id: if unset {
            ObjectId::null(entry.id.kind())
        } else {
            entry.id
        },
    };
    RawDiff {
        path: change.path.clone(),
        from: change.rename.as_ref().map(|rename| rename.from.clone()),
        old: old_entry.map(|entry| endpoint(entry, false)),
        // A dirty checkout at the recorded commit keeps that commit's ID.
        new: new_entry.map(|entry| {
            let same_gitlink = entry.mode == crate::submodule::GITLINK
                && old_entry.is_some_and(|old| old.mode == entry.mode && old.id == entry.id);
            endpoint(entry, unhashed && !interactive && !same_gitlink)
        }),
        status: change.code,
        similarity: change
            .rename
            .as_ref()
            .map(|rename| rename.score)
            .or(change.dissimilarity),
        stat,
    }
}

pub(crate) struct DiffPair<'a> {
    pub(crate) from: &'a [u8],
    pub(crate) to: &'a [u8],
    pub(crate) old: Option<&'a Version>,
    pub(crate) new: Option<&'a Version>,
    pub(crate) rename: Option<&'a Rename>,
    pub(crate) copy: bool,
    pub(crate) dissimilarity: Option<u8>,
    /// Git has not hashed the new side, so it cannot tell equal content.
    pub(crate) unhashed: bool,
}

/// Resolves `core.whitespace` and the `whitespace` attribute per path.
struct WhitespaceLookup<'a> {
    base: crate::diff_options::WhitespaceRules,
    query: Option<crate::check_meta::MetadataQuery<'a>>,
}

impl<'a> WhitespaceLookup<'a> {
    fn new(repo: &'a Repository, request: &DiffRequest<'_>) -> Result<Self, Error> {
        use crate::diff_options::WhitespaceRules;
        if !request.check {
            return Ok(Self {
                base: WhitespaceRules::default(),
                query: None,
            });
        }
        let configured_whitespace = repo.config_cow("core.whitespace");
        let base = match (request.whitespace, configured_whitespace.as_deref()) {
            (Some(rules), _) => rules,
            (None, Some(spec)) => WhitespaceRules::parse(spec)?,
            (None, None) => WhitespaceRules::default(),
        };
        // Attributes come from the worktree and index; a bare repository
        // uses `core.whitespace` alone.
        let query = repo
            .work_dir()
            .is_some()
            .then(|| repo.metadata_query(true))
            .transpose()?;
        Ok(Self { base, query })
    }

    fn rules(&mut self, path: &[u8]) -> Result<crate::diff_options::WhitespaceRules, Error> {
        use crate::diff_options::WhitespaceRules;
        let Some(query) = &mut self.query else {
            return Ok(self.base);
        };
        let attribute = query
            .check_attributes(path, &[b"whitespace".as_slice()], false)?
            .pop()
            .map_or(Attribute::Unspecified, |(_, value)| value);
        Ok(match attribute {
            Attribute::Set => WhitespaceRules::all(self.base.tab_width),
            Attribute::Unset => WhitespaceRules::none(),
            Attribute::Value(spec) => WhitespaceRules::parse(&spec)?,
            Attribute::Unspecified => self.base,
        })
    }
}

fn binary_attribute(attr: Option<&Attribute>) -> Option<bool> {
    match attr {
        Some(Attribute::Set) => Some(false),
        Some(Attribute::Unset) => Some(true),
        Some(Attribute::Value(_) | Attribute::Unspecified) | None => None,
    }
}

pub(crate) struct PairAttributes<'a> {
    heading: Option<&'a Heading>,
    binary: bool,
}

/// Zero-allocation exact diffstat counts when one side is a pure line-aligned
/// insertion or deletion relative to the other (identical prefix and suffix
/// bytes at line boundaries). Falls back to `None` when both sides contain
/// differing middle lines so full Myers alignment preserves exact parity.
fn fast_pure_line_counts(old: &[u8], new: &[u8]) -> Option<(usize, usize)> {
    if old == new {
        return Some((0, 0));
    }
    let count_lines = |bytes: &[u8]| bytes.split_inclusive(|&b| b == b'\n').count();
    if old.is_empty() {
        return Some((count_lines(new), 0));
    }
    if new.is_empty() {
        return Some((0, count_lines(old)));
    }
    let min_len = old.len().min(new.len());
    let mut prefix = 0usize;
    while prefix + 64 <= min_len && old[prefix..prefix + 64] == new[prefix..prefix + 64] {
        prefix += 64;
    }
    while prefix < min_len && old[prefix] == new[prefix] {
        prefix += 1;
    }
    if prefix > 0 && old[prefix - 1] != b'\n' {
        prefix = old[..prefix]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
    }
    let old_rem = &old[prefix..];
    let new_rem = &new[prefix..];
    if old_rem.is_empty() {
        return Some((count_lines(new_rem), 0));
    }
    if new_rem.is_empty() {
        return Some((0, count_lines(old_rem)));
    }
    let rem_min = old_rem.len().min(new_rem.len());
    let mut suffix = 0usize;
    while suffix + 64 <= rem_min
        && old_rem[old_rem.len() - suffix - 64..old_rem.len() - suffix]
            == new_rem[new_rem.len() - suffix - 64..new_rem.len() - suffix]
    {
        suffix += 64;
    }
    while suffix < rem_min
        && old_rem[old_rem.len() - suffix - 1] == new_rem[new_rem.len() - suffix - 1]
    {
        suffix += 1;
    }
    if suffix > 0 {
        let old_cut = old_rem.len() - suffix;
        let new_cut = new_rem.len() - suffix;
        let valid_boundary = (old_cut == 0 || old_rem[old_cut - 1] == b'\n')
            && (new_cut == 0 || new_rem[new_cut - 1] == b'\n');
        if !valid_boundary {
            suffix = match old_rem[old_cut..].iter().position(|&b| b == b'\n') {
                Some(nl) => suffix.saturating_sub(nl + 1),
                None => 0,
            };
        }
    }
    let old_cut = old_rem.len() - suffix;
    let new_cut = new_rem.len() - suffix;
    if old_cut == 0 {
        Some((count_lines(&new_rem[..new_cut]), 0))
    } else if new_cut == 0 {
        Some((0, count_lines(&old_rem[..old_cut])))
    } else {
        None
    }
}

pub(crate) fn report_pair(
    report: &mut DiffReport,
    pair: &DiffPair<'_>,
    display: Vec<u8>,
    status: u8,
    request: &DiffRequest<'_>,
    attrs: Option<PairAttributes<'_>>,
    mut abbreviations: Option<&mut crate::log_show::Abbreviations>,
) -> Result<Option<crate::log_show::FileStat>, Error> {
    let old = pair.old.map_or(&[][..], |version| version.data.as_slice());
    let new = pair.new.map_or(&[][..], |version| version.data.as_slice());
    let PairAttributes { heading, binary } = attrs.unwrap_or_else(|| PairAttributes {
        heading: None,
        binary: request.content.is_binary(old, new),
    });
    let counts = if request.style == HistoryDiff::Stat
        && !request.check
        && !binary
        && old != new
        && pair.dissimilarity.is_none()
        && request.content.algorithm.unwrap_or_default()
            == crate::diff_options::DiffAlgorithm::Myers
        && request.content.whitespace == crate::diff_options::Whitespace::Exact
        && !request.content.ignore_blank_lines
        && request.content.anchors.is_empty()
    {
        fast_pure_line_counts(old, new).or_else(|| crate::diff_options::counts::counts(old, new))
    } else {
        None
    };
    // CRLF lines alone can make `-B` rewrite a file whose mode changed.
    let rewritten = status == b'M' && pair.unhashed && pair.dissimilarity.is_some();
    let text = (counts.is_none() && (old != new || rewritten) && !binary).then(|| {
        match pair.dissimilarity {
            Some(_) => TextChanges::rewrite(old, new),
            None => TextChanges::new(old, new, &request.content),
        }
    });
    let visible = counts.is_some()
        || status != b'M'
        || pair
            .old
            .zip(pair.new)
            .is_some_and(|(a, b)| a.mode != b.mode)
        || binary && old != new
        || text.as_ref().is_some_and(|text| !text.is_empty());
    report.different |= visible;
    let mut stat = None;
    let stats = matches!(request.style, HistoryDiff::Stat | HistoryDiff::StatPatch);
    // Damage ignores the whitespace options, which can hide the pair itself.
    let one_sided = pair.old.is_none() || pair.new.is_none();
    if stats && request.dirstat_changes && (one_sided || pair.unhashed || old != new) {
        // Adding or deleting an empty file still counts.
        let bytes = change_damage(old, new);
        report.damage.push((pair.to.to_vec(), bytes));
    }
    if visible {
        if stats {
            let mut row = crate::log_show::FileStat {
                path: if pair.rename.is_some() {
                    pair.to.to_vec()
                } else {
                    display
                },
                from: pair.rename.map(|_| pair.from.to_vec()),
                insertions: 0,
                deletions: 0,
                binary_sizes: binary.then_some((old.len(), new.len())),
                unchanged_binary: binary && old == new && !pair.unhashed,
            };
            if let Some((insertions, deletions)) = counts {
                row.insertions = insertions;
                row.deletions = deletions;
            } else if let Some(text) = &text {
                text.count(&mut row);
            }
            report.diff.stats.push(row.clone());
            stat = Some(row);
        }
        if matches!(request.style, HistoryDiff::Patch | HistoryDiff::StatPatch) {
            if status == b'T' {
                render_pair(
                    &mut report.diff.patch,
                    &DiffPair {
                        to: pair.from,
                        new: None,
                        ..*pair
                    },
                    &request.content,
                    PatchText::Default(None),
                    abbreviations.as_deref_mut(),
                )?;
                render_pair(
                    &mut report.diff.patch,
                    &DiffPair {
                        from: pair.to,
                        old: None,
                        ..*pair
                    },
                    &request.content,
                    PatchText::Default(None),
                    abbreviations.as_deref_mut(),
                )?;
            } else {
                render_pair(
                    &mut report.diff.patch,
                    pair,
                    &request.content,
                    text.as_ref()
                        .map_or(PatchText::Default(Some(binary)), |text| {
                            PatchText::Aligned(text, heading)
                        }),
                    abbreviations,
                )?;
            }
        }
    }
    if request.check
        && let Some(text) = text
    {
        let lines = text.check(&report.check_rules);
        if !lines.is_empty() {
            report.issues.push(CheckPath {
                path: pair.to.to_vec(),
                lines,
            });
        }
    }
    Ok(stat)
}

#[allow(clippy::type_complexity)]
fn parallel_tree_diff(
    objects: &mut InspectionObjects,
    left: ObjectId,
    right: ObjectId,
    relative: &[u8],
    hash: crate::store::HashKind,
    bomb_guard: crate::bomb_guard::BombGuardPolicy,
) -> Result<(Vec<IndexEntry>, Vec<IndexEntry>, Vec<(Vec<u8>, u8)>), Error> {
    use rgit_kernel::tree::TreeMode;
    use std::cmp::Ordering;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

    const TREE_ROW_LIMIT: usize = 16_000_000;
    const TREE_CACHE_MAX_ENTRIES: usize = 256;
    const TREE_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
    type DirPair = (Vec<u8>, Option<ObjectId>, Option<ObjectId>);
    type DiffChunk = (Vec<IndexEntry>, Vec<IndexEntry>, Vec<(Vec<u8>, u8)>);

    #[derive(Default)]
    struct TreeBufCache {
        entries: std::collections::HashMap<ObjectId, std::rc::Rc<[u8]>>,
        bytes: usize,
    }

    impl TreeBufCache {
        fn read(
            &mut self,
            reader: &mut InspectionObjects,
            id: ObjectId,
        ) -> Result<std::rc::Rc<[u8]>, Error> {
            if let Some(cached) = self.entries.get(&id) {
                return Ok(std::rc::Rc::clone(cached));
            }
            let (kind, data) = reader.read(id)?;
            if kind != ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual: kind,
                });
            }
            let rc: std::rc::Rc<[u8]> = data.into();
            if self.entries.len() < TREE_CACHE_MAX_ENTRIES
                && self.bytes.saturating_add(rc.len()) <= TREE_CACHE_MAX_BYTES
            {
                self.bytes += rc.len();
                self.entries.insert(id, std::rc::Rc::clone(&rc));
            }
            Ok(rc)
        }
    }

    let select = |path: &[u8]| -> (bool, bool) {
        if relative.is_empty() {
            return (true, true);
        }
        let below = path.starts_with(relative);
        let ancestor = relative
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with(b"/"));
        (below, below || ancestor)
    };

    let diff_dir = |reader: &mut InspectionObjects,
                    tree_cache: &mut TreeBufCache,
                    guard_before: &mut crate::bomb_guard::DagTracker,
                    guard_after: &mut crate::bomb_guard::DagTracker,
                    (prefix, before, after): DirPair,
                    tree_rows: &AtomicUsize,
                    decoded_entries: &AtomicU64,
                    out_before: &mut Vec<IndexEntry>,
                    out_after: &mut Vec<IndexEntry>,
                    out_staged: &mut Vec<(Vec<u8>, u8)>,
                    push_dir: &mut dyn FnMut(DirPair)|
     -> Result<(), Error> {
        if before == after {
            return Ok(());
        }
        let old_data = before.map(|id| tree_cache.read(reader, id)).transpose()?;
        let new_data = after.map(|id| tree_cache.read(reader, id)).transpose()?;
        let old = match &old_data {
            Some(data) => crate::inspection::decode_tree(data, hash)?,
            None => Vec::new(),
        };
        let new = match &new_data {
            Some(data) => crate::inspection::decode_tree(data, hash)?,
            None => Vec::new(),
        };
        let decoded_max = old.len().max(new.len()) as u64;
        let total_entries = decoded_entries
            .fetch_add(decoded_max, Relaxed)
            .saturating_add(decoded_max);
        if let Some(cap) = bomb_guard.entry_cap()
            && total_entries > cap
        {
            return Err(Error::BombGuard(Box::new(
                crate::bomb_guard::BombGuardError::new(
                    "diff",
                    crate::bomb_guard::BombGuardLimit::LogicalEntries,
                    cap,
                    total_entries,
                    true,
                ),
            )));
        }
        let added_rows = old.len().saturating_add(new.len());
        if tree_rows
            .fetch_add(added_rows, Relaxed)
            .saturating_add(added_rows)
            > TREE_ROW_LIMIT
        {
            return Err(Error::GraphLimit {
                resource: "history tree entries",
                limit: TREE_ROW_LIMIT,
            });
        }
        let mut rows: BTreeMap<&[u8], [Option<(ObjectId, TreeMode)>; 2]> = BTreeMap::new();
        let (mut i, mut j) = (0usize, 0usize);
        while i < old.len() || j < new.len() {
            let order = match (old.get(i), new.get(j)) {
                (Some(a), Some(b)) => rgit_kernel::tree::compare(a, b),
                (Some(_), None) => Ordering::Less,
                _ => Ordering::Greater,
            };
            let a = order.is_le().then(|| &old[i]);
            let b = order.is_ge().then(|| &new[j]);
            i += usize::from(a.is_some());
            j += usize::from(b.is_some());
            if let (Some(a), Some(b)) = (a, b)
                && (a.oid, a.mode) == (b.oid, b.mode)
            {
                continue;
            }
            if let Some(entry) = a {
                rows.entry(entry.name).or_insert([None; 2])[0] =
                    Some((entry.oid.into(), entry.mode));
            }
            if let Some(entry) = b {
                rows.entry(entry.name).or_insert([None; 2])[1] =
                    Some((entry.oid.into(), entry.mode));
            }
        }
        for (name, pair) in rows {
            if pair[0] == pair[1] {
                continue;
            }
            let mut path = Vec::with_capacity(prefix.len() + name.len() + 1);
            path.extend_from_slice(&prefix);
            path.extend_from_slice(name);
            crate::inspection::validate_path(&path)?;
            let (leaf, descend) = select(&path);
            if !leaf && !descend {
                continue;
            }
            let old_file = pair[0].filter(|(_, mode)| *mode != TreeMode::Tree);
            let new_file = pair[1].filter(|(_, mode)| *mode != TreeMode::Tree);
            if leaf && old_file != new_file {
                let make_entry = |(id, mode)| IndexEntry {
                    path: path.clone(),
                    id,
                    mode: crate::inspection::tree_mode_bits(mode),
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                };
                let code = match (old_file, new_file) {
                    (None, Some(_)) => b'A',
                    (Some(_), None) => b'D',
                    (Some((_, m1)), Some((_, m2)))
                        if crate::inspection::tree_mode_bits(m1) & 0o170000
                            != crate::inspection::tree_mode_bits(m2) & 0o170000 =>
                    {
                        b'T'
                    }
                    _ => b'M',
                };
                if let Some(row) = old_file {
                    out_before.push(make_entry(row));
                }
                if let Some(row) = new_file {
                    out_after.push(make_entry(row));
                }
                out_staged.push((path.clone(), code));
            }
            let old_dir = pair[0]
                .filter(|(_, mode)| *mode == TreeMode::Tree)
                .map(|(id, _)| id);
            let new_dir = pair[1]
                .filter(|(_, mode)| *mode == TreeMode::Tree)
                .map(|(id, _)| id);
            if descend && old_dir != new_dir {
                if let Some(child_b) = old_dir {
                    guard_before.on_tree_edge(left, child_b, hash, false, &mut |oid| {
                        tree_cache.read(reader, oid).map(|rc| (*rc).to_vec())
                    })?;
                }
                if let Some(child_a) = new_dir {
                    guard_after.on_tree_edge(right, child_a, hash, false, &mut |oid| {
                        tree_cache.read(reader, oid).map(|rc| (*rc).to_vec())
                    })?;
                }
                path.push(b'/');
                push_dir((path, old_dir, new_dir));
            }
        }
        Ok(())
    };

    let tree_rows = AtomicUsize::new(0);
    let decoded_entries = AtomicU64::new(0);
    let mut main_tree_cache = TreeBufCache::default();
    let mut main_guard_before = crate::bomb_guard::DagTracker::new(bomb_guard, "diff");
    let mut main_guard_after = crate::bomb_guard::DagTracker::new(bomb_guard, "diff");
    let mut out_before = Vec::new();
    let mut out_after = Vec::new();
    let mut out_staged = Vec::new();
    let mut queue: VecDeque<DirPair> = VecDeque::new();
    queue.push_back((Vec::new(), Some(left), Some(right)));

    // Expand top tree levels in BFS order so large subdirectories (e.g. drivers/)
    // split into balanced work units before fanning out across worker threads.
    let mut seed_steps = 0usize;
    while queue.len() < 64
        && seed_steps < 12
        && let Some(dir) = queue.pop_front()
    {
        seed_steps += 1;
        diff_dir(
            objects,
            &mut main_tree_cache,
            &mut main_guard_before,
            &mut main_guard_after,
            dir,
            &tree_rows,
            &decoded_entries,
            &mut out_before,
            &mut out_after,
            &mut out_staged,
            &mut |child| queue.push_back(child),
        )?;
    }

    #[cfg(unix)]
    if queue.len() >= 4 {
        use std::sync::atomic::AtomicBool;
        objects.expect_long_walk();
        objects.prepare_parallel_reads(queue.len().saturating_mul(64).max(4096));
        let lanes = std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(8))
            .min(queue.len());
        if lanes > 1 {
            let work_items: Vec<DirPair> = queue.into_iter().collect();
            let next_item = AtomicUsize::new(0);
            let abort = AtomicBool::new(false);
            let results: Vec<std::sync::Mutex<Option<DiffChunk>>> =
                (0..lanes).map(|_| std::sync::Mutex::new(None)).collect();
            let worker_count = lanes - 1;
            let io = crate::fsx::current_io_scope();
            let run_lane = |lane: usize, reader: &mut InspectionObjects| -> Result<(), Error> {
                let mut lane_tree_cache = TreeBufCache::default();
                let mut lane_guard_before = crate::bomb_guard::DagTracker::new(bomb_guard, "diff");
                let mut lane_guard_after = crate::bomb_guard::DagTracker::new(bomb_guard, "diff");
                let mut local_before = Vec::new();
                let mut local_after = Vec::new();
                let mut local_staged = Vec::new();
                let mut stack = Vec::new();
                loop {
                    if abort.load(Relaxed) {
                        break;
                    }
                    let idx = next_item.fetch_add(1, Relaxed);
                    let Some(item) = work_items.get(idx) else {
                        break;
                    };
                    stack.push(item.clone());
                    while let Some(dir) = stack.pop() {
                        if abort.load(Relaxed) {
                            break;
                        }
                        if let Err(err) = diff_dir(
                            reader,
                            &mut lane_tree_cache,
                            &mut lane_guard_before,
                            &mut lane_guard_after,
                            dir,
                            &tree_rows,
                            &decoded_entries,
                            &mut local_before,
                            &mut local_after,
                            &mut local_staged,
                            &mut |child| stack.push(child),
                        ) {
                            abort.store(true, Relaxed);
                            return Err(err);
                        }
                    }
                }
                *results[lane]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((local_before, local_after, local_staged));
                Ok(())
            };
            std::thread::scope(|scope| -> Result<(), Error> {
                let mut readers = Vec::with_capacity(worker_count);
                for _ in 0..worker_count {
                    let Some(mut reader) = objects.history_reader() else {
                        break;
                    };
                    reader.expect_long_walk();
                    reader.set_delta_cache_limit(4 * 1024 * 1024);
                    readers.push(reader);
                }
                let mut handles = Vec::with_capacity(readers.len());
                for (idx, mut reader) in readers.into_iter().enumerate() {
                    let lane = idx + 1;
                    let io = io.clone();
                    let run_lane = &run_lane;
                    handles.push(std::thread::Builder::new().spawn_scoped(
                        scope,
                        move || -> Result<crate::store::HotpathCounters, Error> {
                            let _guard = crate::fsx::enter_io_scope(io);
                            run_lane(lane, &mut reader)?;
                            Ok(crate::store::hotpath_counters())
                        },
                    )?);
                }
                let main_res = run_lane(0, objects);
                let mut worker_err = None;
                for handle in handles {
                    match handle
                        .join()
                        .map_err(|_| crate::inspection::store_corrupt("tree diff worker failed"))?
                    {
                        Ok(counts) => {
                            crate::store::count_work(|work| {
                                work.object_reads += counts.object_reads;
                                work.odb_tree_reads += counts.odb_tree_reads;
                                work.pack_record_reads += counts.pack_record_reads;
                                work.pack_catalog_opens += counts.pack_catalog_opens;
                            });
                        }
                        Err(err) => {
                            if worker_err.is_none() {
                                worker_err = Some(err);
                            }
                        }
                    }
                }
                main_res?;
                if let Some(err) = worker_err {
                    return Err(err);
                }
                Ok(())
            })?;
            for slot in results {
                if let Some((b, a, s)) = slot
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    out_before.extend(b);
                    out_after.extend(a);
                    out_staged.extend(s);
                }
            }
            return Ok((out_before, out_after, out_staged));
        }
    }

    let mut stack: Vec<DirPair> = queue.into_iter().rev().collect();
    while let Some(dir) = stack.pop() {
        diff_dir(
            objects,
            &mut main_tree_cache,
            &mut main_guard_before,
            &mut main_guard_after,
            dir,
            &tree_rows,
            &decoded_entries,
            &mut out_before,
            &mut out_after,
            &mut out_staged,
            &mut |child| stack.push(child),
        )?;
    }
    Ok((out_before, out_after, out_staged))
}

pub(crate) fn classify_similarity_odb(
    changes: &mut Vec<DiffChange>,
    before: &BTreeMap<&[u8], &IndexEntry>,
    after: &BTreeMap<&[u8], &IndexEntry>,
    renames: Option<u8>,
    options: SimilarityOptions,
    objects: &mut InspectionObjects,
) -> Result<(BTreeSet<Vec<u8>>, crate::RenameWarning), Error> {
    classify_similarity_impl(
        changes,
        before,
        after,
        renames,
        options,
        |_| false,
        Some(objects),
        |_, _| unreachable!("ODB path reads directly from InspectionObjects"),
    )
}

pub(crate) fn classify_similarity(
    changes: &mut Vec<DiffChange>,
    before: &BTreeMap<&[u8], &IndexEntry>,
    after: &BTreeMap<&[u8], &IndexEntry>,
    renames: Option<u8>,
    options: SimilarityOptions,
    unhashed: impl Fn(&[u8]) -> bool,
    read: impl FnMut(&IndexEntry, bool) -> Result<Vec<u8>, Error>,
) -> Result<(BTreeSet<Vec<u8>>, crate::RenameWarning), Error> {
    classify_similarity_impl(
        changes, before, after, renames, options, unhashed, None, read,
    )
}

#[allow(clippy::too_many_arguments)]
fn classify_similarity_impl(
    changes: &mut Vec<DiffChange>,
    before: &BTreeMap<&[u8], &IndexEntry>,
    after: &BTreeMap<&[u8], &IndexEntry>,
    renames: Option<u8>,
    options: SimilarityOptions,
    unhashed: impl Fn(&[u8]) -> bool,
    mut odb: Option<&mut InspectionObjects>,
    mut read: impl FnMut(&IndexEntry, bool) -> Result<Vec<u8>, Error>,
) -> Result<(BTreeSet<Vec<u8>>, crate::RenameWarning), Error> {
    let copies = options.copies.or(options.copies_harder.then_some(50));
    let mut broken = BTreeSet::new();
    if let Some((rename_threshold, rewrite_threshold)) = options.rewrites {
        for change in changes.iter_mut() {
            // Nothing survives a change of type, whatever the size.
            if change.code == b'T' {
                change.dissimilarity = Some(100);
                broken.insert(change.path.clone());
            }
            if change.code != b'M' {
                continue;
            }
            let Some((old, new)) = before
                .get(change.path.as_slice())
                .zip(after.get(change.path.as_slice()))
            else {
                continue;
            };
            if old.mode & 0o170000 != 0o100000
                || new.mode & 0o170000 != 0o100000
                || old.id == new.id && !unhashed(&change.path)
            {
                continue;
            }
            let (old_bytes, new_bytes) = if let Some(objects) = odb.as_deref_mut() {
                (diff_blob(objects, old)?.data, diff_blob(objects, new)?.data)
            } else {
                (read(old, true)?, read(new, false)?)
            };
            if let Some((change_score, deletion_score)) =
                rename::rewrite_scores(&old_bytes, &new_bytes)
            {
                // A file that changed enough can take its new content from
                // another file. Its old content is a source only when enough
                // of it is also gone.
                if change_score >= rename_threshold {
                    broken.insert(change.path.clone());
                    if deletion_score >= rewrite_threshold && deletion_score > 0 {
                        change.dissimilarity = Some(deletion_score);
                    }
                }
            }
        }
    }
    let Some(threshold) = renames.or(copies) else {
        return Ok((broken, crate::RenameWarning::default()));
    };
    let sources: Vec<_> = changes
        .iter()
        .filter(|row| row.code == b'D' || row.dissimilarity.is_some())
        .filter_map(|row| before.get(row.path.as_slice()).copied())
        .collect();
    // A broken file's new content can come from elsewhere, as in a swap.
    let additions: Vec<_> = changes
        .iter()
        .filter(|row| row.code == b'A' || broken.contains(&row.path))
        .filter_map(|row| after.get(row.path.as_slice()).copied())
        .collect();
    if additions.is_empty() {
        return Ok((broken, crate::RenameWarning::default()));
    }
    let modified: Vec<_> = if copies.is_none() {
        Vec::new()
    } else {
        changes
            .iter()
            .filter_map(|row| before.get(row.path.as_slice()).copied())
            .collect()
    };
    let all: Vec<_> = if options.copies_harder {
        before.values().copied().collect()
    } else {
        Vec::new()
    };
    let eligible = if options.copies_harder {
        &all
    } else {
        &modified
    };
    // Git hashes every file that it offers a source.
    let mut hashed = broken.clone();
    if !sources.is_empty() || !eligible.is_empty() {
        hashed.extend(additions.iter().map(|entry| entry.path.clone()));
    }
    let offered: Vec<_> = changes
        .iter()
        .filter(|row| row.code == b'D' || broken.contains(&row.path))
        .filter_map(|row| before.get(row.path.as_slice()).copied())
        .collect();
    let mode = if options.copies_harder {
        rename::Mode::Harder(&all, &modified)
    } else if copies.is_some() {
        rename::Mode::WithCopies(eligible)
    } else if broken.is_empty() {
        rename::Mode::Renames
    } else {
        rename::Mode::Rewrites(&offered)
    };
    let mut limit = rename::Limit::new(options.rename_limit.unwrap_or(rename::DEFAULT_DIFF_LIMIT));
    let pairs = if let Some(objects) = odb.as_deref_mut() {
        rename::detect_limited_odb(&sources, &additions, threshold, mode, &mut limit, objects)?
    } else {
        rename::detect_limited(&sources, &additions, threshold, mode, &mut limit, |entry| {
            read(
                entry,
                before
                    .get(entry.path.as_slice())
                    .is_some_and(|prior| prior.id == entry.id),
            )
        })?
    };
    let copied = if let Some(threshold) = copies
        && (limit.warning.needed == 0 || limit.warning.modified_only)
    {
        let unpaired: Vec<_> = additions
            .into_iter()
            .filter(|entry| !pairs.contains_key(&entry.path))
            .collect();
        let retry = if limit.warning.modified_only {
            &modified
        } else {
            eligible
        };
        if let Some(objects) = odb {
            rename::copies_odb(retry, &unpaired, threshold, objects)?
        } else {
            rename::copies(retry, &unpaired, threshold, |entry| {
                read(
                    entry,
                    before
                        .get(entry.path.as_slice())
                        .is_some_and(|prior| prior.id == entry.id),
                )
            })?
        }
    } else {
        BTreeMap::new()
    };
    let used: BTreeSet<_> = pairs
        .values()
        .chain(copied.values())
        .map(|pair| pair.from.as_slice())
        .collect();
    let origin = |path: &[u8]| pairs.get(path).or_else(|| copied.get(path));
    // A deleted source may feed several destinations under -C. Only its
    // final destination consumes the source, even if the matcher found an
    // exact rename first. Classify before filtering by status.
    // A rewritten file still exists at its original path. Reusing
    // its former contents creates a copy and leaves the rewrite intact,
    // unless its new contents came from another file.
    let mut remaining: BTreeSet<_> = changes
        .iter()
        .filter(|change| {
            change.code == b'D'
                || broken.contains(&change.path)
                    && origin(&change.path).is_some_and(|pair| pair.from != change.path)
        })
        .map(|change| change.path.clone())
        .collect();
    changes.retain(|change| change.code != b'D' || !used.contains(change.path.as_slice()));
    for change in changes.iter_mut().rev() {
        if let Some(pair) = origin(&change.path) {
            // Halves that pair with each other are one modified file.
            if pair.from == change.path {
                continue;
            }
            change.dissimilarity = None;
            change.code = if remaining.remove(pair.from.as_slice()) {
                b'R'
            } else {
                b'C'
            };
            change.rename = Some(pair.clone());
        }
    }
    Ok((hashed, limit.warning))
}

pub(crate) fn detect_renames(
    changes: &[DiffChange],
    before: &BTreeMap<&[u8], &IndexEntry>,
    after: &BTreeMap<&[u8], &IndexEntry>,
    threshold: u8,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    fn candidates<'a>(
        changes: &[DiffChange],
        code: u8,
        entries: &BTreeMap<&[u8], &'a IndexEntry>,
    ) -> Vec<&'a IndexEntry> {
        changes
            .iter()
            .filter(|change| change.code == code)
            .filter_map(|change| entries.get(change.path.as_slice()).copied())
            // Gitlinks name commits in another repository; they never pair.
            .filter(|entry| entry.mode != crate::submodule::GITLINK)
            .collect::<Vec<_>>()
    }
    rename::detect_diff(
        &candidates(changes, b'D', before),
        &candidates(changes, b'A', after),
        threshold,
        rename::Mode::Renames,
        read_blob,
    )
}

pub fn rename_stat_path(before: &[u8], after: &[u8]) -> Vec<u8> {
    let prefix = before
        .iter()
        .zip(after)
        .take_while(|(a, b)| a == b)
        .enumerate()
        .filter(|(_, (byte, _))| **byte == b'/')
        .last()
        .map_or(0, |(index, _)| index + 1);
    let shared = prefix.saturating_sub(1);
    let suffix = before[shared..]
        .iter()
        .rev()
        .zip(after[shared..].iter().rev())
        .take_while(|(a, b)| a == b)
        .enumerate()
        .filter(|(_, (byte, _))| **byte == b'/')
        .last()
        .map_or(0, |(index, _)| index + 1);
    if prefix == 0 && suffix == 0 {
        return [before, b" => ", after].concat();
    }
    [
        &before[..prefix],
        b"{",
        &before[prefix..prefix.max(before.len() - suffix)],
        b" => ",
        &after[prefix..prefix.max(after.len() - suffix)],
        b"}",
        &after[after.len() - suffix..],
    ]
    .concat()
}

pub(crate) fn validate_literal_paths(paths: &[Vec<u8>]) -> Result<(), Error> {
    for path in paths {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if path.starts_with(b":") {
            return Err(Error::UnsupportedCapability("pathspec magic"));
        }
        if path != b"." {
            crate::inspection::validate_path(path)?;
        }
    }
    Ok(())
}

fn index_source(cached: bool) -> DiffSource<'static> {
    if cached {
        DiffSource::HeadToIndex
    } else {
        DiffSource::IndexToWorktree
    }
}

pub(crate) fn diff_blob(
    objects: &mut InspectionObjects,
    entry: &IndexEntry,
) -> Result<Version, Error> {
    diff_blob_row(objects, entry.into())
}

/// Overlap inflation and verification of a large loose postimage with
/// reading the base. Keep the pack session and error order on the caller.
pub(crate) fn diff_blob_pair(
    objects: &mut InspectionObjects,
    old: Option<&IndexEntry>,
    new: Option<&IndexEntry>,
) -> Result<(Option<Version>, Option<Version>), Error> {
    if let (Some(a), Some(b)) = (old, new)
        && a.id != b.id
        && matches!(a.mode, 0o100644 | 0o100755)
        && matches!(b.mode, 0o100644 | 0o100755)
        && !failpoint_active()
        && !sequential_content_forced()
        && let Some(anchor) = objects.large_loose(b.id)
    {
        let io = crate::fsx::current_io_scope();
        let mut result = None;
        let before = std::thread::scope(|scope| {
            let _ = std::thread::Builder::new().spawn_scoped(scope, || {
                let _guard = crate::fsx::enter_io_scope(io);
                crate::store::odb::bump_loose_probe();
                result = Some(crate::write::read_inspection_loose(&anchor, &b.id));
            });
            diff_blob(objects, a)
        })?;
        let after = match result.transpose()?.flatten() {
            Some((kind, data)) => blob_version(b.into(), kind, data)?,
            // Spawn failed or the loose object was packed meanwhile.
            None => diff_blob(objects, b)?,
        };
        return Ok((Some(before), Some(after)));
    }
    Ok((
        old.map(|e| diff_blob(objects, e)).transpose()?,
        new.map(|e| diff_blob(objects, e)).transpose()?,
    ))
}

fn diff_blob_row(objects: &mut InspectionObjects, entry: EntryRef<'_>) -> Result<Version, Error> {
    if entry.mode == crate::submodule::GITLINK {
        return Ok(Version {
            mode: entry.mode,
            id: entry.id,
            data: crate::submodule::worktree::gitlink_text(entry.id, false),
        });
    }
    if !matches!(entry.mode, 0o100644 | 0o100755 | 0o120000) {
        return Err(Error::UnsupportedCapability(
            "submodule or unknown-mode patches",
        ));
    }
    let (actual, data) = objects.read(entry.id)?;
    blob_version(entry, actual, data)
}

fn blob_version(entry: EntryRef<'_>, actual: ObjectKind, data: Vec<u8>) -> Result<Version, Error> {
    if actual != ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Blob,
            actual,
        });
    }
    Ok(Version {
        mode: entry.mode,
        id: entry.id,
        data,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatCheck {
    Read,
    Match,
    // The same bulk observation proved both stat and generation.
    #[cfg(target_os = "macos")]
    Guarded,
}

/// A window of ordered results. Only the caller resolves attributes, invokes
/// filters, consults the object database and emits warnings. A worker can
/// always leave an unstarted row for the ordinary reader.
enum Check {
    Serial(Option<Meta>),
    Read {
        conversion: crate::conversion::Conversion,
        #[cfg(target_os = "macos")]
        cacheable: bool,
    },
    Clean,
    Missing,
    Changed(Version, Option<&'static str>),
    IndexCrlf(u32, crate::conversion::Conversion, Vec<u8>, bool),
}

thread_local! {
    static FORCE_SEQUENTIAL_CONTENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Force single-threaded Content verification on this thread (for deterministic
/// sequential-vs-parallel parity regression tests).
#[doc(hidden)]
pub fn with_sequential_content_checks<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCE_SEQUENTIAL_CONTENT.set(self.0);
        }
    }
    let _restore = Restore(FORCE_SEQUENTIAL_CONTENT.replace(true));
    operation()
}

fn sequential_content_forced() -> bool {
    FORCE_SEQUENTIAL_CONTENT.get()
}

#[cfg(all(feature = "failpoints", debug_assertions))]
pub(crate) fn failpoint_active() -> bool {
    std::env::var_os("RGIT_FAILPOINT").is_some()
}

#[cfg(not(all(feature = "failpoints", debug_assertions)))]
pub(crate) const fn failpoint_active() -> bool {
    false
}

fn parent_dir(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(end) => &path[..end],
        None => b"",
    }
}

/// Partition `0..len` (corresponding to sorted `index` rows `start..start + len`)
/// into up to `workers` contiguous ranges, snapping each split to the nearest
/// parent-directory transition so workers do not duplicate directory opens.
pub(crate) fn partition_index_by_dir(
    index: &IndexView,
    start: usize,
    len: usize,
    workers: usize,
) -> Vec<(usize, usize)> {
    let workers = workers.min(len / 64).max(1);
    if workers <= 1 {
        return vec![(0, len)];
    }
    let mut ranges = Vec::with_capacity(workers);
    let mut cursor = 0;
    for chunk_idx in 0..workers {
        let remaining_chunks = workers - chunk_idx;
        if remaining_chunks == 1 {
            if cursor < len {
                ranges.push((cursor, len));
            }
            break;
        }
        let remaining_items = len - cursor;
        if remaining_items <= remaining_chunks {
            ranges.push((cursor, len));
            break;
        }
        let ideal = remaining_items.div_ceil(remaining_chunks);
        let target = cursor + ideal;
        let window = (ideal / 2).min(64);
        let low = target.saturating_sub(window).max(cursor + 1);
        let high = target
            .saturating_add(window)
            .min(len - (remaining_chunks - 1));
        let mut split = target.clamp(low, high);
        let is_boundary = |pos: usize| {
            parent_dir(index.path(start + pos)) != parent_dir(index.path(start + pos - 1))
        };
        let max_delta = target.saturating_sub(low).max(high.saturating_sub(target));
        for delta in 0..=max_delta {
            if let Some(left) = target.checked_sub(delta)
                && left >= low
                && left <= high
                && is_boundary(left)
            {
                split = left;
                break;
            }
            if delta > 0
                && let Some(right) = target.checked_add(delta)
                && right >= low
                && right <= high
                && is_boundary(right)
            {
                split = right;
                break;
            }
        }
        if split > cursor {
            ranges.push((cursor, split));
            cursor = split;
        }
    }
    ranges
}

pub(crate) struct ContentChecks<'a> {
    index: &'a IndexView,
    workers: usize,
    start: usize,
    rows: Vec<Result<Check, Error>>,
    stat_start: usize,
    stats: Vec<StatCheck>,
    #[cfg(not(target_os = "macos"))]
    all_match: bool,
    #[cfg(not(target_os = "macos"))]
    dirty_count: usize,
    #[cfg(not(target_os = "macos"))]
    saw_gitlink: bool,
    trust: &'a crate::status::Trust,
}

impl<'a> ContentChecks<'a> {
    const WINDOW: usize = 8192;
    /// Cover huge monorepos (e.g. 881k-file winget-pkgs, 435k crates.io-index)
    /// in a single parallel stat pass (~1 byte/entry = 881 KiB for 881k files).
    #[cfg(not(target_os = "macos"))]
    const STAT_MAX_WINDOW: usize = 4 * 1024 * 1024;
    const PARALLEL_THRESHOLD: usize = 512;
    const MAX_WORKERS: usize = 12;

    pub(crate) fn new(
        index: &'a IndexView,
        trust: &'a crate::status::Trust,
        all_paths: bool,
    ) -> Self {
        let workers = if all_paths
            && index.len() >= Self::PARALLEL_THRESHOLD
            && !failpoint_active()
            && !sequential_content_forced()
        {
            std::thread::available_parallelism()
                .map_or(1, |count| count.get().min(Self::MAX_WORKERS))
        } else {
            1
        };
        Self {
            index,
            workers,
            start: 0,
            rows: Vec::new(),
            stat_start: 0,
            stats: Vec::new(),
            #[cfg(not(target_os = "macos"))]
            all_match: false,
            #[cfg(not(target_os = "macos"))]
            dirty_count: 0,
            #[cfg(not(target_os = "macos"))]
            saw_gitlink: false,
            trust,
        }
    }

    /// True when the entire index (`0..index.len()`) has already been proven
    /// stat-clean by a parallel pass and no filesystem monitor overrides it.
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn all_entries_proven(&self) -> bool {
        self.all_match && self.stat_start == 0 && self.stats.len() == self.index.len()
    }

    /// True when `self.stats` covers every index entry `0..index.len()`.
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn covers_all_entries(&self) -> bool {
        self.stat_start == 0 && self.stats.len() == self.index.len()
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn saw_gitlink(&self) -> bool {
        self.saw_gitlink
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn dirty_count(&self) -> usize {
        self.dirty_count
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn dirty_positions(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.dirty_count);
        for (idx, &state) in self.stats.iter().enumerate() {
            if state != StatCheck::Match {
                out.push(self.stat_start + idx);
            }
        }
        out
    }

    // Plain regular files and supported symlinks can be proven by stat.
    pub(crate) fn proven(&mut self, reader: &mut WorktreeRead<'_>, pos: usize) -> bool {
        #[cfg(target_os = "macos")]
        const PROVEN: StatCheck = StatCheck::Guarded;
        #[cfg(not(target_os = "macos"))]
        const PROVEN: StatCheck = StatCheck::Match;
        self.prefetch_stats(reader, pos);
        self.stats[pos - self.stat_start] == PROVEN
            && !reader.monitor.contains(self.index.path(pos))
    }

    pub(crate) fn tracked_change(
        &mut self,
        reader: &mut WorktreeRead<'_>,
        dirs: &mut crate::status::DirCache,
        pos: usize,
        entry: EntryRef<'_>,
    ) -> Result<Option<(u8, Option<Version>)>, Error> {
        if entry.stage == 0
            && entry.mode != crate::submodule::GITLINK
            && (!self.parallel_stat()
                || !self.index.plain(pos)
                || !matches!(entry.mode, 0o100644 | 0o100755))
            && self.trust.unchanged(pos, &entry, dirs)
            && reader.stat_match_safe(entry)
        {
            Ok(None)
        } else {
            self.change(reader, pos, entry)
        }
    }

    pub(crate) fn change(
        &mut self,
        reader: &mut WorktreeRead<'_>,
        position: usize,
        entry: EntryRef<'_>,
    ) -> Result<Option<(u8, Option<Version>)>, Error> {
        if self.workers == 1 {
            return reader.change_row(entry, None);
        }
        #[cfg(not(target_os = "macos"))]
        if self.covers_all_entries()
            && self.dirty_count < Self::PARALLEL_THRESHOLD
            && reader.monitor.paths().next().is_none()
        {
            return reader.change_row(entry, None);
        }
        if position >= self.start + self.rows.len() {
            self.fill(reader, position);
        }
        let row = &mut self.rows[position - self.start];
        let (version, warning) = match std::mem::replace(row, Ok(Check::Clean))? {
            Check::Clean => return Ok(None),
            Check::Missing => return reader.classify(entry, None),
            Check::Serial(meta) => return reader.change_row(entry, meta),
            Check::Read { .. } => return reader.change_row(entry, None),
            Check::Changed(version, warning) => (version, warning),
            Check::IndexCrlf(mode, conversion, data, size_changed) => {
                let keep = reader.index_has_crlf(entry)?;
                let (data, warning) = conversion.clean(data, keep, reader.warnings.is_some())?;
                let id = hash_object(reader.repo.object_hash(), ObjectKind::Blob, &data)?;
                (
                    Version { mode, data, id },
                    warning.filter(|_| size_changed || id != entry.id),
                )
            }
        };
        reader.warn(entry, warning);
        reader.classify(entry, Some(version))
    }

    fn run_slice(
        pass: &ContentPass<'_, '_>,
        index: &IndexView,
        first: usize,
        rows: &mut [Result<Check, Error>],
    ) {
        #[cfg(unix)]
        let mut dirs = crate::fsx::DirCache::new(pass.anchor);
        let mut buffer = Vec::new();
        let mut retained = 0usize;
        for (offset, slot) in rows.iter_mut().enumerate() {
            // Bound speculative dirty payload per worker. A single
            // large file may exceed the budget, just as in serial.
            if retained >= 8 * 1024 * 1024 {
                break;
            }
            let Ok(Check::Read {
                conversion,
                #[cfg(target_os = "macos")]
                cacheable,
            }) = slot
            else {
                continue;
            };
            let Some(entry) = index.get(first + offset) else {
                continue;
            };
            *slot = pass.check(
                entry,
                *conversion,
                &mut buffer,
                #[cfg(unix)]
                &mut dirs,
                #[cfg(target_os = "macos")]
                *cacheable,
            );
            match slot {
                Ok(Check::Changed(Version { data, .. }, _) | Check::IndexCrlf(_, _, data, _)) => {
                    retained += data.capacity();
                }
                Err(_) => break,
                _ => {}
            }
        }
    }

    /// The caller retains its serial fallback for pathspecs, small
    /// indexes, failpoints, and entries that are not plain regular files.
    pub(crate) fn parallel_stat(&self) -> bool {
        self.workers > 1
    }

    /// Seed the parallel stat cache from a single-pass directory walk that
    /// already statted regular tracked files through open directory handles.
    #[cfg(target_os = "linux")]
    pub(crate) fn seed_prefetched_states(
        &mut self,
        states: &[std::sync::atomic::AtomicU8],
        wt: &Anchor,
    ) {
        use std::sync::atomic::Ordering;
        self.stat_start = 0;
        let mut dirs: Option<crate::status::DirCache> = None;
        self.stats = states
            .iter()
            .enumerate()
            .map(|(pos, state)| match state.load(Ordering::Relaxed) {
                1 => StatCheck::Match,
                2 => StatCheck::Read,
                _ => {
                    // Tracked entries not visited by the directory walk (e.g.
                    // inside ignored/nested directories or deleted files) still
                    // get an anchored stat check so clean files inside ignored
                    // directories are never needlessly opened and hashed.
                    if self.index.plain(pos)
                        && matches!(self.index.mode(pos), 0o100644 | 0o100755)
                        && let Some(entry) = self.index.get(pos)
                    {
                        let dirs = dirs.get_or_insert_with(|| crate::status::DirCache::new(wt));
                        if self.trust.unchanged(pos, &entry, dirs) {
                            return StatCheck::Match;
                        }
                    }
                    StatCheck::Read
                }
            })
            .collect();
        self.dirty_count = self
            .stats
            .iter()
            .filter(|&&s| s != StatCheck::Match)
            .count();
        self.all_match = self.stats.len() == self.index.len() && self.dirty_count == 0;
    }

    #[cfg(not(target_os = "macos"))]
    fn prove_diff_clean(&mut self, anchor: &Anchor) -> bool {
        if self.index.len() > Self::STAT_MAX_WINDOW {
            return false;
        }
        if !self.parallel_stat() {
            let mut dirs = crate::status::DirCache::new(anchor);
            return self.index.iter().enumerate().all(|(pos, entry)| {
                matches!(entry.mode, 0o100644 | 0o100755 | 0o120000)
                    && self.index.plain(pos)
                    && self.trust.unchanged(pos, &entry, &mut dirs)
            });
        }
        if self.prefetch_stats_detached(anchor, 0) {
            crate::status::record_parallel_stat_batch();
        }
        self.all_entries_proven()
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn prefetch_stats_detached(&mut self, anchor: &Anchor, start: usize) -> bool {
        if self.workers > 1 && start >= self.stat_start + self.stats.len() {
            self.stat_start = start;
            let count = (self.index.len() - start).min(Self::STAT_MAX_WINDOW);
            let (stats, parallel, saw_gitlink) = self.stat_candidates_at(anchor, start, count);
            self.dirty_count = stats.iter().filter(|&&s| s != StatCheck::Match).count();
            self.all_match = start == 0 && stats.len() == self.index.len() && self.dirty_count == 0;
            self.saw_gitlink |= saw_gitlink;
            self.stats = stats;
            return parallel;
        }
        false
    }

    #[cfg(not(target_os = "macos"))]
    fn stat_candidates_at(
        &self,
        anchor: &Anchor,
        start: usize,
        count: usize,
    ) -> (Vec<StatCheck>, bool, bool) {
        let trust = self.trust;
        let index = self.index;
        let mut result = vec![StatCheck::Read; count];
        let saw_gitlink = std::sync::atomic::AtomicBool::new(false);
        // Match available CPUs without oversubscribing `openat2`/`close`
        // across Linux `files_struct` locks, while letting medium repos
        // (e.g. 3k–4k files) saturate all available cores.
        #[cfg(target_os = "linux")]
        let target_workers = self.workers.min(count.div_ceil(256).max(2));
        #[cfg(not(target_os = "linux"))]
        let target_workers = self.workers;
        // Directory-aligned chunks avoid duplicate directory opens across
        // workers while keeping fine load balancing across uneven trees.
        let ranges = partition_index_by_dir(index, start, count, target_workers * 4);
        let parallel_batch = ranges.len() > 1;
        let io_scope = crate::fsx::current_io_scope();
        let mut tail = result.as_mut_slice();
        type StatChunk<'b> = std::sync::Mutex<Option<(usize, &'b mut [StatCheck])>>;
        let mut work: Vec<StatChunk<'_>> = Vec::with_capacity(ranges.len());
        for (lo, hi) in ranges {
            let (chunk, rest) = tail.split_at_mut(hi - lo);
            tail = rest;
            work.push(std::sync::Mutex::new(Some((start + lo, chunk))));
        }
        let workers = target_workers.min(work.len());
        let next_idx = &std::sync::atomic::AtomicUsize::new(0);
        let work = &work;
        let saw_gitlink_ref = &saw_gitlink;
        std::thread::scope(|scope| {
            let run = move |io_scope| {
                let _guard = crate::fsx::enter_io_scope(io_scope);
                let mut dirs = crate::status::DirCache::new(anchor);
                let mut local_gitlink = false;
                loop {
                    let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(slot) = work.get(idx) else { break };
                    let Some((first, chunk)) = slot.lock().ok().and_then(|mut g| g.take()) else {
                        continue;
                    };
                    for (pos, clean) in (first..).zip(chunk) {
                        let mode = index.mode(pos);
                        if mode == crate::submodule::GITLINK {
                            local_gitlink = true;
                        } else if index.plain(pos)
                            && matches!(mode, 0o100644 | 0o100755 | 0o120000)
                            && let Some(entry) = index.get(pos)
                            && trust.unchanged(pos, &entry, &mut dirs)
                        {
                            *clean = StatCheck::Match;
                        }
                    }
                }
                if local_gitlink {
                    saw_gitlink_ref.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            };
            for _ in 1..workers {
                let io_scope = io_scope.clone();
                let _ = std::thread::Builder::new().spawn_scoped(scope, move || run(io_scope));
            }
            run(io_scope);
        });
        (
            result,
            parallel_batch,
            saw_gitlink.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    fn stat_candidates(
        &self,
        reader: &mut WorktreeRead<'_>,
        start: usize,
        count: usize,
    ) -> Vec<StatCheck> {
        #[cfg(not(target_os = "macos"))]
        {
            let (stats, parallel, _) = self.stat_candidates_at(reader.anchor, start, count);
            if parallel {
                crate::status::record_parallel_stat_batch();
            }
            stats
        }
        #[cfg(target_os = "macos")]
        {
            let trust = self.trust;
            let anchor = reader.anchor;
            let index = self.index;
            #[cfg(target_os = "macos")]
            let apfs = reader.apfs.as_mut().map(|apfs| {
                apfs.preload(
                    (start..index.len().min(start.saturating_add(count)))
                        .filter(|&pos| {
                            index.plain(pos) && matches!(index.mode(pos), 0o100644 | 0o100755)
                        })
                        .map(|pos| parent_dir(index.path(pos))),
                    std::thread::available_parallelism().map_or(self.workers, |n| n.get().min(18)),
                );
                &*apfs
            });
            // Directories cost very different amounts, so workers take small
            // ranges as they finish.
            let ranges = partition_index_by_dir(index, start, count, self.workers * 8);
            if ranges.len() > 1 {
                crate::status::record_parallel_stat_batch();
            }
            let mut result = vec![StatCheck::Read; count];
            let io_scope = crate::fsx::current_io_scope();
            let mut tail = result.as_mut_slice();
            let mut work = Vec::with_capacity(ranges.len());
            for (lo, hi) in ranges {
                let (chunk, rest) = tail.split_at_mut(hi - lo);
                tail = rest;
                work.push((start + lo, chunk));
            }
            let workers = self.workers.min(work.len());
            // A warm anchored stat on Linux is cheap compared to starting a
            // thread. Scale this pass separately from CPU-heavy content checks.
            #[cfg(target_os = "linux")]
            let workers = workers.min(count.div_ceil(1024).max(2));
            let work = &std::sync::Mutex::new(work.into_iter());
            std::thread::scope(|scope| {
                let run = move |io_scope| {
                    let _guard = crate::fsx::enter_io_scope(io_scope);
                    let mut dirs = crate::status::DirCache::new(anchor);
                    loop {
                        let next = work.lock().ok().and_then(|mut work| work.next());
                        let Some((first, chunk)) = next else { break };
                        for (pos, clean) in (first..).zip(chunk) {
                            if index.plain(pos)
                                && matches!(index.mode(pos), 0o100644 | 0o100755)
                                && let Some(entry) = index.get(pos)
                            {
                                #[cfg(target_os = "macos")]
                                if let Some(matches) =
                                    apfs.and_then(|a| a.stat_match(trust, pos, &entry))
                                {
                                    if matches {
                                        *clean = StatCheck::Guarded;
                                    }
                                    continue;
                                }
                                if trust.unchanged(pos, &entry, &mut dirs) {
                                    *clean = StatCheck::Match;
                                }
                            }
                        }
                    }
                };
                for _ in 1..workers {
                    let io_scope = io_scope.clone();
                    // This thread does the work of a thread that cannot start.
                    let _ = std::thread::Builder::new().spawn_scoped(scope, move || run(io_scope));
                }
                run(io_scope);
            });
            result
        }
    }

    fn prefetch_stats(&mut self, reader: &mut WorktreeRead<'_>, start: usize) {
        let index = self.index;
        // Check the entire metadata prefetch in one scope. Dirty payloads
        // and attribute decisions still use the smaller ordered window.
        if start >= self.stat_start + self.stats.len() {
            self.stat_start = start;
            #[cfg(not(target_os = "macos"))]
            let limit = Self::STAT_MAX_WINDOW;
            #[cfg(target_os = "macos")]
            let limit = Self::WINDOW * 16;
            let count = (index.len() - start).min(limit);
            self.stats = self.stat_candidates(reader, start, count);
            #[cfg(not(target_os = "macos"))]
            {
                self.dirty_count = self
                    .stats
                    .iter()
                    .filter(|&&s| s != StatCheck::Match)
                    .count();
                self.all_match =
                    start == 0 && self.stats.len() == index.len() && self.dirty_count == 0;
            }
        }
    }

    fn fill(&mut self, reader: &mut WorktreeRead<'_>, start: usize) {
        self.start = start;
        self.rows.clear();
        let index = self.index;
        self.prefetch_stats(reader, start);
        let end = (self.stat_start + self.stats.len()).min(start + Self::WINDOW);
        let candidates = &self.stats[start - self.stat_start..];
        let mut pending_reads = 0usize;
        for position in start..end {
            #[cfg(target_os = "macos")]
            if matches!(candidates[position - start], StatCheck::Guarded)
                && !reader.monitor.contains(index.path(position))
            {
                self.rows.push(Ok(Check::Clean));
                continue;
            }
            let plan = if index.plain(position)
                && matches!(index.mode(position), 0o100644 | 0o100755)
                && let Some(entry) = index.get(position)
            {
                reader.plan(entry, candidates[position - start])
            } else {
                Ok(Check::Serial(None))
            };
            if matches!(plan, Ok(Check::Read { .. })) {
                pending_reads += 1;
            }
            // A failed metadata read can leave a partial snapshot. Stop
            // planning here and deliver the error at its index position.
            let failed = plan.is_err();
            self.rows.push(plan);
            if failed {
                break;
            }
        }
        if pending_reads == 0 {
            return;
        }
        // Release the planner's held prefix before allocating worker caches so
        // total held descriptors remain bounded across all workers.
        #[cfg(unix)]
        {
            reader.dirs = Some(crate::fsx::DirCache::new(reader.anchor));
        }
        let pass = ContentPass {
            anchor: reader.anchor,
            repo: reader.repo,
            replacements: reader.replacements,
            filemode: reader.filemode,
            warnings: reader.warnings.is_some(),
            #[cfg(target_os = "macos")]
            apfs: std::sync::Mutex::new(&mut reader.apfs),
        };
        if pending_reads < Self::PARALLEL_THRESHOLD || self.workers <= 1 {
            Self::run_slice(&pass, index, start, &mut self.rows);
            return;
        }
        let ranges = partition_index_by_dir(index, start, self.rows.len(), self.workers);
        if ranges.len() <= 1 {
            Self::run_slice(&pass, index, start, &mut self.rows);
            return;
        }
        let aligned_splits = ranges
            .iter()
            .skip(1)
            .filter(|&&(split, _)| {
                parent_dir(index.path(start + split)) != parent_dir(index.path(start + split - 1))
            })
            .count();
        crate::status::record_parallel_content_batch(ranges.len() - 1, aligned_splits);

        let mut slices: Vec<(usize, &mut [Result<Check, Error>])> =
            Vec::with_capacity(ranges.len());
        let mut rest = self.rows.as_mut_slice();
        let mut offset = 0usize;
        for (rel_start, rel_end) in ranges {
            debug_assert_eq!(rel_start, offset);
            let len = rel_end - rel_start;
            let (head, tail) = rest.split_at_mut(len);
            slices.push((start + rel_start, head));
            rest = tail;
            offset = rel_end;
        }

        let io_scope = crate::fsx::current_io_scope();
        let mut iter = slices.into_iter();
        let first_chunk = iter.next();
        std::thread::scope(|scope| {
            for (first, rows) in iter {
                let pass = &pass;
                let io_scope = io_scope.clone();
                // If spawning fails, Read slots fall back on the calling thread.
                let _ = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _io_guard = crate::fsx::enter_io_scope(io_scope);
                    Self::run_slice(pass, index, first, rows);
                });
            }
            // Execute chunk 0 on the calling thread so all N workers stay busy
            // while spawning only N - 1 OS threads.
            if let Some((first, rows)) = first_chunk {
                Self::run_slice(&pass, index, first, rows);
            }
        });
    }
}

struct ContentPass<'a, 'root> {
    anchor: &'root Anchor,
    repo: &'a Repository,
    replacements: bool,
    filemode: bool,
    warnings: bool,
    #[cfg(target_os = "macos")]
    apfs: std::sync::Mutex<&'a mut Option<crate::status::apfs::Inspection<'root>>>,
}

impl ContentPass<'_, '_> {
    fn check(
        &self,
        entry: EntryRef<'_>,
        conversion: crate::conversion::Conversion,
        buffer: &mut Vec<u8>,
        #[cfg(unix)] dirs: &mut crate::fsx::DirCache<'_>,
        #[cfg(target_os = "macos")] cacheable: bool,
    ) -> Result<Check, Error> {
        let path = entry.path;
        #[cfg(unix)]
        let (directory, leaf) = if let Some(end) = path.iter().rposition(|&b| b == b'/') {
            let Ok(parent) = dirs.get_held(&path[..end]) else {
                return Ok(Check::Serial(None));
            };
            (parent, &path[end + 1..])
        } else {
            (crate::fsx::HeldAnchor::Borrowed(self.anchor), path)
        };
        #[cfg(not(unix))]
        let (directory, leaf) = {
            if !crate::status::tracked_parents(self.anchor, path, |_| Ok(()))? {
                return Ok(Check::Serial(None));
            }
            (self.anchor, path)
        };
        crate::write::failpoint("inspect.before-leaf-open")?;
        let (mut file, opened) = match directory.open_regular(leaf)? {
            crate::fsx::OpenRegular::File(file, opened) => (file, opened),
            crate::fsx::OpenRegular::Missing => return Ok(Check::Missing),
            crate::fsx::OpenRegular::Other(meta) => return Ok(Check::Serial(Some(meta))),
        };
        #[cfg(target_os = "macos")]
        let before = before_read(&file, opened, cacheable)?;
        let mode = regular_mode(self.filemode, opened, entry.mode);
        crate::fsx::read_regular_into(&mut file, opened.len, buffer)?;
        let size_changed = opened.len != u64::from(entry.stat.size);
        let data = conversion.encoding.decode(std::mem::take(buffer))?;
        let hash = |bytes: &[u8]| hash_object(self.repo.object_hash(), ObjectKind::Blob, bytes);
        let (data, warning, id) = if !conversion.active() {
            let id = hash(&data)?;
            (data, None, id)
        } else if crate::conversion::has_crlf(&data) && conversion.automatic_crlf(&data) {
            // The index guard precedes ident collapse. Only an exact match
            // proves what the indexed bytes contain without opening a blob.
            let id = hash(&data)?;
            if self.replacements || id != entry.id {
                return Ok(Check::IndexCrlf(mode, conversion, data, size_changed));
            }
            let len = data.len();
            let (data, warning) = conversion.clean(data, true, self.warnings)?;
            let id = if data.len() == len { id } else { hash(&data)? };
            (data, warning, id)
        } else {
            let (data, warning) = conversion.clean(data, false, self.warnings)?;
            let id = hash(&data)?;
            (data, warning, id)
        };
        #[cfg(target_os = "macos")]
        if let Some(before) = before
            && let Some(apfs) = self.apfs.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
        {
            apfs.record(entry, mode, id, data.len(), &file, before);
        }
        let warning = warning.filter(|_| size_changed || id != entry.id);
        if mode == entry.mode && id == entry.id && warning.is_none() {
            if data.capacity() <= 1024 * 1024 {
                *buffer = data;
                buffer.clear();
            }
            Ok(Check::Clean)
        } else {
            Ok(Check::Changed(Version { mode, data, id }, warning))
        }
    }
}

fn regular_mode(filemode: bool, opened: Meta, indexed: u32) -> u32 {
    let executable = if filemode {
        opened.kind == (Kind::File { executable: true })
    } else {
        indexed == 0o100755
    };
    if executable { 0o100755 } else { 0o100644 }
}

fn open_tracked(
    directory: &Anchor,
    leaf: &[u8],
    meta: Meta,
    refresh: bool,
) -> Result<(std::fs::File, Meta), Error> {
    crate::write::failpoint("inspect.before-leaf-open")?;
    let (file, opened) = directory.open_read(leaf)?;
    if opened.id != meta.id || refresh && opened != meta {
        return Err(Error::UnsupportedCapability(
            "tracked path changed while opening",
        ));
    }
    Ok((file, opened))
}

#[cfg(target_os = "macos")]
fn before_read(
    file: &std::fs::File,
    opened: Meta,
    cacheable: bool,
) -> Result<Option<crate::status::apfs::BeforeRead>, Error> {
    if !cacheable {
        return Ok(None);
    }
    let before = crate::status::apfs::BeforeRead::sample(file, opened);
    crate::write::failpoint("apfs-gen-cache.after-pre-generation")?;
    Ok(before)
}

pub(crate) struct WorktreeRead<'a> {
    anchor: &'a Anchor,
    repo: &'a Repository,
    common: &'a Anchor,
    objects: Option<InspectionObjects>,
    replacements: bool,
    snapshot: MetadataSnapshot,
    conversion: crate::conversion::Config,
    warnings: Option<Vec<(Vec<u8>, &'static str)>>,
    read_buffer: Vec<u8>,
    monitor: crate::fsmonitor::Dirty,
    pub(crate) ignorecase: bool,
    filemode: bool,
    symlinks: bool,
    sparse: bool,
    // Only read-only status/diff use lazy metadata and retain parents.
    #[cfg(unix)]
    dirs: Option<crate::fsx::DirCache<'a>>,
    lazy: Option<LazyMetadata>,
    #[cfg(target_os = "macos")]
    pub(crate) apfs: Option<crate::status::apfs::Inspection<'a>>,
}

/// Directories whose attribute and ignore files are read on first use.
struct LazyMetadata {
    ensured: std::collections::HashSet<Vec<u8>>,
    last_ensured: Vec<u8>,
    /// Stage-zero `.gitattributes` rows, used when the worktree copy is absent.
    indexed_attributes: BTreeMap<Vec<u8>, IndexEntry>,
    tracked_only: bool,
    #[cfg(target_os = "linux")]
    exclude: Option<Vec<u8>>,
}

fn indexed_attributes(entry: &IndexEntry) -> bool {
    entry.stage == 0
        && !entry.intent_to_add
        && entry.mode & 0o170000 == 0o100000
        && entry.path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes")
}

/// Preserve inspection refusals without opening unused root metadata.
fn check_metadata_leaf(anchor: &Anchor, path: &[u8]) -> Result<(), Error> {
    if let Some(meta) = anchor.lstat(path)?
        && (!matches!(meta.kind, Kind::File { .. })
            || meta.len > crate::store::METADATA_LIMIT as u64)
    {
        return Err(Error::UnsupportedCapability(
            "symlink, special or oversized attribute/ignore file",
        ));
    }
    Ok(())
}

/// Restrict the anchored metadata reader to the one candidate affecting
/// tracked content. The reader resolves its actual type without following links.
fn read_attributes_only(
    snapshot: &mut MetadataSnapshot,
    handle: &Anchor,
    directory: &[u8],
) -> Result<bool, Error> {
    snapshot.read_listed_directory(
        handle,
        directory,
        &[(b".gitattributes".to_vec(), Kind::Other)],
    )
}

impl<'a> WorktreeRead<'a> {
    /// Read only the root's and `.git/info` metadata now. Other directories
    /// are read when a lookup first needs them, or from a walk listing.
    pub(crate) fn new_lazy(
        repo: &'a Repository,
        anchor: &'a Anchor,
        common: &'a Anchor,
        candidates: impl IntoIterator<Item = IndexEntry>,
    ) -> Result<Self, Error> {
        let ignorecase = repo.config_bool("core.ignorecase")?.unwrap_or(false);
        Self::new_lazy_with_case(repo, anchor, common, ignorecase, candidates)
    }

    pub(crate) fn new_lazy_with_case(
        repo: &'a Repository,
        anchor: &'a Anchor,
        common: &'a Anchor,
        ignorecase: bool,
        candidates: impl IntoIterator<Item = IndexEntry>,
    ) -> Result<Self, Error> {
        Self::new_lazy_with_snapshot(repo, anchor, common, ignorecase, None, candidates, false)
    }

    fn new_lazy_with_snapshot(
        repo: &'a Repository,
        anchor: &'a Anchor,
        common: &'a Anchor,
        ignorecase: bool,
        snapshot: Option<MetadataSnapshot>,
        candidates: impl IntoIterator<Item = IndexEntry>,
        tracked_only: bool,
    ) -> Result<Self, Error> {
        let mut objects = None;
        crate::write::failpoint("inspect.before-info-read")?;
        // Only `.gitattributes` rows matter; callers may pass any rows.
        let indexed_attributes: BTreeMap<_, _> = candidates
            .into_iter()
            .filter(indexed_attributes)
            .map(|entry| (entry.path.clone(), entry))
            .collect();
        #[cfg(target_os = "linux")]
        let mut root_exclude = None;
        let snapshot = if let Some(snapshot) = snapshot {
            snapshot
        } else {
            let (exclude, attributes) = read_info_metadata(common)?;
            #[cfg(target_os = "linux")]
            if !tracked_only {
                root_exclude = exclude.clone();
            }
            let mut snapshot = MetadataSnapshot::new(ignorecase, exclude, attributes);
            if tracked_only {
                check_metadata_leaf(anchor, b".gitignore")?;
                read_attributes_only(&mut snapshot, anchor, b"")?;
            } else {
                snapshot.read_directory(anchor, b"")?;
            }
            if let Some(entry) = indexed_attributes.get(b".gitattributes".as_slice())
                && snapshot.bytes(&entry.path).is_none()
            {
                let blob = diff_blob(objects.insert(InspectionObjects::new(repo, common)?), entry)?;
                snapshot.insert(entry.path.clone(), blob.data);
            }
            snapshot
        };
        Ok(Self {
            anchor,
            repo,
            common,
            objects,
            replacements: !crate::replace::for_reads(&repo.inner)?.is_empty(),
            snapshot,
            conversion: crate::conversion::Config::read(&repo.inner)?,
            warnings: None,
            read_buffer: Vec::new(),
            monitor: crate::fsmonitor::Dirty::default(),
            ignorecase,
            filemode: repo.config_bool("core.filemode")?.unwrap_or(true),
            symlinks: repo.config_bool("core.symlinks")?.unwrap_or(true),
            sparse: repo.config_bool("core.sparseCheckout")? == Some(true),
            #[cfg(unix)]
            dirs: Some(crate::fsx::DirCache::new(anchor)),
            #[cfg(target_os = "macos")]
            apfs: None,
            lazy: Some(LazyMetadata {
                ensured: std::collections::HashSet::new(),
                last_ensured: Vec::new(),
                indexed_attributes,
                tracked_only,
                #[cfg(target_os = "linux")]
                exclude: root_exclude,
            }),
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn walk_rules(
        &self,
    ) -> Result<std::sync::Arc<crate::store::ignore::IgnoreStack>, Error> {
        Ok(crate::store::ignore::IgnoreStack::root(
            self.ignorecase,
            self.lazy.as_ref().and_then(|lazy| lazy.exclude.as_deref()),
            self.snapshot.bytes(b".gitignore"),
            None,
        )?)
    }

    /// Transfer metadata read through a worker's held directory without
    /// reopening it. Index-backed attributes use the caller's object reader.
    pub(crate) fn record_walked(
        &mut self,
        dir: &[u8],
        ignore: Option<Vec<u8>>,
        attrs: Option<Vec<u8>>,
    ) -> Result<(), Error> {
        self.snapshot.record_absent_directory(dir);
        if let Some(bytes) = ignore {
            self.snapshot
                .insert(crate::status::join(dir, b".gitignore"), bytes);
        }
        if let Some(bytes) = attrs {
            self.snapshot
                .insert(crate::status::join(dir, b".gitattributes"), bytes);
        } else if self
            .lazy
            .as_ref()
            .is_some_and(|lazy| !lazy.indexed_attributes.is_empty())
        {
            self.index_attributes_fallback(dir, false)?;
        }
        Ok(())
    }

    /// Record a walked directory's metadata from its held handle and listing.
    pub(crate) fn read_listed(
        &mut self,
        handle: &Anchor,
        directory: &[u8],
        listing: &[(Vec<u8>, Kind)],
    ) -> Result<(), Error> {
        if self
            .snapshot
            .read_listed_directory(handle, directory, listing)?
        {
            self.index_attributes_fallback(directory, false)?;
        }
        Ok(())
    }

    /// Supply a missing worktree `.gitattributes` from the index, as the
    /// eager constructor does.
    fn index_attributes_fallback(&mut self, directory: &[u8], missing: bool) -> Result<(), Error> {
        let Some(lazy) = &self.lazy else {
            return Ok(());
        };
        let path = crate::status::join(directory, b".gitattributes");
        let Some(entry) = lazy.indexed_attributes.get(&path) else {
            return Ok(());
        };
        if self.snapshot.bytes(&path).is_none()
            && (missing || crate::status::tracked_parents(self.anchor, &path, |_| Ok(()))?)
        {
            let objects = match &mut self.objects {
                Some(objects) => objects,
                None => self
                    .objects
                    .insert(InspectionObjects::new(self.repo, self.common)?),
            };
            let blob = diff_blob(objects, entry)?;
            self.snapshot.insert(path, blob.data);
        }
        Ok(())
    }

    fn attributes(&mut self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, Attribute>, Error> {
        let Some(lazy) = &self.lazy else {
            return self.snapshot.attributes(path);
        };
        self.snapshot.conversion_attributes(
            self.repo,
            self.common,
            &mut self.objects,
            path,
            &lazy.indexed_attributes,
        )
    }

    /// A deletion still needs diff attributes. The anchored walk stops at
    /// the first absent parent, so only index rules can apply below it.
    fn ensure_diff_metadata(&mut self, path: &[u8]) -> Result<(), Error> {
        self.ensure_metadata(path)?;
        if !self.snapshot.is_scanned(parent_dir(path)) {
            for (end, &byte) in path.iter().enumerate() {
                if byte == b'/' && !self.snapshot.is_scanned(&path[..end]) {
                    self.snapshot.record_absent_directory(&path[..end]);
                    self.index_attributes_fallback(&path[..end], true)?;
                }
            }
        }
        Ok(())
    }

    /// Read the metadata of every directory above `path` not yet read.
    pub(crate) fn ensure_metadata(&mut self, path: &[u8]) -> Result<(), Error> {
        let Some(lazy) = &self.lazy else {
            return Ok(());
        };
        let Some(end) = path.iter().rposition(|&byte| byte == b'/') else {
            return Ok(());
        };
        let directory = &path[..end];
        if lazy.last_ensured.as_slice() == directory
            || lazy.ensured.contains(directory)
            || self.snapshot.has_diff_attributes()
        {
            return Ok(());
        }
        let mut read = Vec::new();
        // Read each ancestor's metadata through held handles. Failing to
        // open an ancestor (missing, linked or special) falls back to the
        // eager constructor's exact classification; metadata refusals
        // propagate.
        #[cfg(unix)]
        let held = if let Some(dirs) = &mut self.dirs {
            let mut held = true;
            for (offset, &byte) in path.iter().enumerate().take(end + 1) {
                if byte != b'/' {
                    continue;
                }
                let ancestor = &path[..offset];
                if self.snapshot.is_scanned(ancestor) {
                    continue;
                }
                let Ok(handle) = dirs.get_held(ancestor) else {
                    held = false;
                    break;
                };
                let scanned = if lazy.tracked_only {
                    read_attributes_only(&mut self.snapshot, &handle, ancestor)?
                } else {
                    self.snapshot.read_directory_held(&handle, ancestor)?
                };
                if scanned {
                    read.push(ancestor.to_vec());
                }
            }
            held
        } else {
            false
        };
        // Windows resolves from the root instead of holding ancestor handles.
        #[cfg(not(unix))]
        let held = false;
        if !held {
            let anchor = self.anchor;
            let snapshot = &mut self.snapshot;
            crate::status::tracked_parents(anchor, path, |ancestor| {
                if !snapshot.is_scanned(ancestor) {
                    read.push(ancestor.to_vec());
                    if lazy.tracked_only {
                        read_attributes_only(snapshot, &anchor.sub(ancestor)?, ancestor)?;
                        return Ok(());
                    }
                }
                snapshot.read_directory(anchor, ancestor)
            })?;
        }
        for ancestor in read {
            self.index_attributes_fallback(&ancestor, false)?;
        }
        if let Some(lazy) = &mut self.lazy {
            lazy.ensured.insert(directory.to_vec());
            lazy.last_ensured.clear();
            lazy.last_ensured.extend_from_slice(directory);
        }
        Ok(())
    }

    pub(crate) fn new(
        repo: &'a Repository,
        anchor: &'a Anchor,
        common: &'a Anchor,
        entries: &[IndexEntry],
        directories: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Self, Error> {
        Self::new_rows(
            repo,
            anchor,
            common,
            entries.iter().map(EntryRef::from),
            directories,
        )
    }

    fn new_rows<'entry>(
        repo: &'a Repository,
        anchor: &'a Anchor,
        common: &'a Anchor,
        entries: impl Iterator<Item = EntryRef<'entry>> + Clone,
        directories: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Self, Error> {
        let mut objects = InspectionObjects::new(repo, common)?;
        crate::write::failpoint("inspect.before-info-read")?;
        let (exclude, attributes) = read_info_metadata(common)?;
        let ignorecase = repo.config_bool("core.ignorecase")?.unwrap_or(false);
        let mut snapshot = MetadataSnapshot::new(ignorecase, exclude, attributes);
        snapshot.read_directory(anchor, b"")?;
        let mut scanned = BTreeSet::new();
        for entry in entries.clone() {
            if let Some(end) = entry.path.iter().rposition(|&byte| byte == b'/')
                && scanned.insert(&entry.path[..end])
            {
                crate::status::tracked_parents(anchor, entry.path, |directory| {
                    snapshot.read_directory(anchor, directory).map(drop)
                })?;
            }
        }
        for directory in directories {
            snapshot.read_directory(anchor, directory)?;
        }
        // A missing worktree .gitattributes can be supplied by the index.
        for entry in entries.filter(|entry| {
            entry.stage == 0
                && !entry.intent_to_add
                && entry.mode & 0o170000 == 0o100000
                && entry.path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes")
        }) {
            if snapshot.bytes(entry.path).is_none()
                && crate::status::tracked_parents(anchor, entry.path, |_| Ok(()))?
            {
                let blob = diff_blob_row(&mut objects, entry)?;
                snapshot.insert(entry.path.to_vec(), blob.data);
            }
        }
        Ok(Self {
            anchor,
            repo,
            common,
            objects: Some(objects),
            replacements: true,
            snapshot,
            conversion: crate::conversion::Config::read(&repo.inner)?,
            warnings: None,
            read_buffer: Vec::new(),
            monitor: crate::fsmonitor::Dirty::default(),
            ignorecase,
            filemode: repo.config_bool("core.filemode")?.unwrap_or(true),
            symlinks: repo.config_bool("core.symlinks")?.unwrap_or(true),
            sparse: repo.config_bool("core.sparseCheckout")? == Some(true),
            #[cfg(unix)]
            dirs: None,
            #[cfg(target_os = "macos")]
            apfs: None,
            lazy: None,
        })
    }

    pub(crate) fn set_monitor(&mut self, dirty: crate::fsmonitor::Dirty) {
        self.monitor = dirty;
    }

    fn enable_diff_warnings(&mut self) {
        self.conversion = self.conversion.for_diff();
        self.warnings = Some(Vec::new());
    }

    /// A pre-read `.gitignore` or `.gitattributes` file's bytes.
    pub(crate) fn metadata_bytes(&self, path: &[u8]) -> Option<&[u8]> {
        self.snapshot.bytes(path)
    }

    pub(crate) fn is_ignored(&self, path: &[u8], is_dir: bool) -> Result<bool, Error> {
        self.snapshot.is_ignored(path, is_dir)
    }

    pub(crate) fn ignored_child(&self, path: &[u8], is_dir: bool) -> Result<bool, Error> {
        self.snapshot.ignored_child(path, is_dir)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn enable_apfs_cache(&mut self, git: &Anchor, modified: std::time::SystemTime) {
        self.apfs = Some(crate::status::apfs::Inspection::new(
            self.repo,
            self.anchor,
            git,
            modified,
        ));
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn finish_apfs_cache(&mut self) {
        self.dirs = None;
        if let Some(inspection) = &mut self.apfs {
            inspection.finish();
        }
    }

    #[cfg(target_os = "macos")]
    fn eligible_for_cache(&mut self, path: &[u8]) -> Result<bool, Error> {
        crate::inspection::validate_path(path)?;
        self.ensure_metadata(path)?;
        // A missing tracked parent has no metadata to consult. Let the
        // ordinary anchored read classify the deletion.
        if let Some(end) = path.iter().rposition(|&byte| byte == b'/')
            && !self.snapshot.is_scanned(&path[..end])
        {
            return Ok(false);
        }
        let attrs = self.attributes(path)?;
        Ok(!matches!(
            attrs.get(b"filter".as_slice()),
            Some(Attribute::Set | Attribute::Value(_))
        ) && {
            let conversion = crate::conversion::Conversion::new(self.conversion, &attrs)?;
            !conversion.active()
        })
    }

    pub(crate) fn stat_match_safe(&mut self, entry: EntryRef<'_>) -> bool {
        if self.monitor.contains(entry.path) {
            return false;
        }
        // Disabling the sidecar keeps the live APFS guard. A verified
        // baseline must still pass the raw-content eligibility checks.
        #[cfg(target_os = "macos")]
        return self
            .apfs
            .as_mut()
            .is_some_and(|apfs| apfs.permits_stat_match(entry));
        #[cfg(not(target_os = "macos"))]
        true
    }

    fn plan(&mut self, entry: EntryRef<'_>, stat: StatCheck) -> Result<Check, Error> {
        let path = entry.path;
        if self.monitor.contains(path) {
            return Ok(Check::Serial(None));
        }
        match stat {
            #[cfg(target_os = "macos")]
            StatCheck::Guarded => return Ok(Check::Clean),
            StatCheck::Match if self.stat_match_safe(entry) => return Ok(Check::Clean),
            StatCheck::Read | StatCheck::Match => {}
        }
        crate::inspection::validate_path(path)?;
        self.ensure_metadata(path)?;
        if let Some(end) = path.iter().rposition(|&b| b == b'/')
            && !self.snapshot.is_scanned(&path[..end])
        {
            return Ok(Check::Serial(None));
        }
        let attrs = self.attributes(path)?;
        if matches!(
            attrs.get(b"filter".as_slice()),
            Some(Attribute::Value(_) | Attribute::Set)
        ) {
            return Ok(Check::Serial(None));
        }
        // Deletions and type changes need no regular-file conversion.
        // Let the serial classifier decide whether to report a bad rule.
        let Ok(conversion) = crate::conversion::Conversion::new(self.conversion, &attrs) else {
            return Ok(Check::Serial(None));
        };
        #[cfg(target_os = "macos")]
        let cacheable =
            !conversion.active() && self.apfs.as_ref().is_some_and(|apfs| apfs.candidate(entry));
        #[cfg(target_os = "macos")]
        if cacheable
            && self
                .apfs
                .as_mut()
                .is_some_and(|apfs| apfs.unchanged(entry, self.filemode))
        {
            return Ok(Check::Clean);
        }
        Ok(Check::Read {
            conversion,
            #[cfg(target_os = "macos")]
            cacheable,
        })
    }

    pub(crate) fn change(
        &mut self,
        entry: &IndexEntry,
    ) -> Result<Option<(u8, Option<Version>)>, Error> {
        self.change_row(entry.into(), None)
    }

    pub(crate) fn change_row(
        &mut self,
        entry: EntryRef<'_>,
        stat: Option<Meta>,
    ) -> Result<Option<(u8, Option<Version>)>, Error> {
        if entry.assume_valid || (entry.skip_worktree && !self.sparse) {
            return Ok(None);
        }
        let refresh = self.monitor.contains(entry.path);
        #[cfg(target_os = "macos")]
        let cacheable = !refresh
            && self.apfs.as_ref().is_some_and(|apfs| apfs.candidate(entry))
            && self.eligible_for_cache(entry.path)?;
        #[cfg(target_os = "macos")]
        if cacheable
            && self
                .apfs
                .as_mut()
                .is_some_and(|apfs| apfs.unchanged(entry, self.filemode))
        {
            return Ok(None);
        }
        let version = self
            .read_row(
                entry,
                refresh,
                stat,
                #[cfg(target_os = "macos")]
                cacheable,
            )?
            .map(|(version, _)| version);
        self.classify(entry, version)
    }

    fn classify(
        &mut self,
        entry: EntryRef<'_>,
        version: Option<Version>,
    ) -> Result<Option<(u8, Option<Version>)>, Error> {
        if entry.skip_worktree && version.is_none() {
            return Ok(None);
        }
        let code = match &version {
            None => b'D',
            Some(_) if entry.intent_to_add => b'A',
            Some(new) if entry.mode & 0o170000 != new.mode & 0o170000 => b'T',
            Some(new) if entry.id != new.id || entry.mode != new.mode => b'M',
            Some(_) => {
                if let Some(Version {
                    mode: 0o100644 | 0o100755,
                    mut data,
                    ..
                }) = version
                    && data.capacity() <= 1024 * 1024
                {
                    data.clear();
                    self.read_buffer = data;
                }
                return Ok(None);
            }
        };
        Ok(Some((code, version)))
    }

    pub(crate) fn blame_version(&mut self, entry: &IndexEntry) -> Result<Option<Version>, Error> {
        let attrs = self.snapshot.attributes(&entry.path)?;
        if [b"filter".as_slice(), b"working-tree-encoding"]
            .iter()
            .any(|key| matches!(attrs.get(*key), Some(Attribute::Set | Attribute::Value(_))))
        {
            return Err(Error::UnsupportedCapability("blame worktree conversion"));
        }
        let version = self.version(entry)?;
        if version
            .as_ref()
            .is_some_and(|version| !matches!(version.mode, 0o100644 | 0o100755))
        {
            return Err(Error::UnsupportedCapability(
                "blame requires a regular file",
            ));
        }
        Ok(version)
    }

    pub(crate) fn version(&mut self, entry: &IndexEntry) -> Result<Option<Version>, Error> {
        Ok(self
            .version_with_stat(entry, false)?
            .map(|(version, _)| version))
    }

    pub(crate) fn version_with_stat(
        &mut self,
        entry: &IndexEntry,
        refresh: bool,
    ) -> Result<Option<(Version, Stat)>, Error> {
        self.version_row(entry.into(), refresh, None)
    }

    fn version_row(
        &mut self,
        entry: EntryRef<'_>,
        refresh: bool,
        prefetched: Option<Meta>,
    ) -> Result<Option<(Version, Stat)>, Error> {
        self.read_row(
            entry,
            refresh,
            prefetched,
            #[cfg(target_os = "macos")]
            false,
        )
    }

    fn read_row(
        &mut self,
        entry: EntryRef<'_>,
        refresh: bool,
        prefetched: Option<Meta>,
        #[cfg(target_os = "macos")] cacheable: bool,
    ) -> Result<Option<(Version, Stat)>, Error> {
        let path = entry.path;
        self.ensure_metadata(path)?;
        #[cfg(not(windows))]
        let (directory, leaf) = {
            crate::inspection::validate_path(path)?;
            if let Some(end) = path.iter().rposition(|&byte| byte == b'/') {
                let Some(directory) = self.tracked_directory(path, end)? else {
                    return Ok(None);
                };
                (directory, &path[end + 1..])
            } else {
                (self.anchor.clone(), path)
            }
        };
        #[cfg(windows)]
        let (directory, leaf) = {
            // NTFS may deny ancestor renames while a descendant directory
            // handle is open. Resolve each operation from the worktree root
            // so a read does not hold that handle between lookups.
            if !crate::status::tracked_parents(self.anchor, path, |_| Ok(()))? {
                return Ok(None);
            }
            (self.anchor.clone(), path)
        };
        enum LeafTarget {
            Opened(std::fs::File, Meta),
            Meta(Meta),
        }
        let mut leaf_failpoint_fired = false;
        let target = if let Some(meta) = prefetched {
            LeafTarget::Meta(meta)
        } else if entry.mode == 0o120000 && self.symlinks {
            let Some(meta) = directory.lstat(leaf)? else {
                return Ok(None);
            };
            LeafTarget::Meta(meta)
        } else {
            crate::write::failpoint("inspect.before-leaf-open")?;
            leaf_failpoint_fired = true;
            match directory.open_regular(leaf)? {
                crate::fsx::OpenRegular::File(file, opened) => LeafTarget::Opened(file, opened),
                crate::fsx::OpenRegular::Missing => return Ok(None),
                crate::fsx::OpenRegular::Other(meta) => LeafTarget::Meta(meta),
            }
        };
        let changed = || Error::UnsupportedCapability("tracked path changed while opening");
        let mut stat = Stat::default();
        let mut warning = None;
        let mut size_changed = false;
        #[cfg(target_os = "macos")]
        let mut witness = None;
        let (mode, data) = match target {
            LeafTarget::Meta(Meta {
                kind: Kind::Dir, ..
            }) => return Ok(None),
            LeafTarget::Meta(
                meta @ Meta {
                    kind: Kind::Symlink,
                    ..
                },
            ) => {
                if !leaf_failpoint_fired {
                    crate::write::failpoint("inspect.before-leaf-open")?;
                }
                let target = directory.read_link(leaf)?;
                if directory.lstat(leaf)? != Some(meta) {
                    return Err(changed());
                }
                if refresh {
                    stat = refresh_stat(meta);
                }
                (0o120000, target)
            }
            LeafTarget::Meta(Meta {
                kind: Kind::Other, ..
            }) => {
                return Err(Error::UnsupportedCapability(
                    "special tracked worktree file",
                ));
            }
            LeafTarget::Opened(_, _)
            | LeafTarget::Meta(Meta {
                kind: Kind::File { .. },
                ..
            }) => {
                let (mut file, opened) = match target {
                    LeafTarget::Opened(file, opened) => (file, opened),
                    LeafTarget::Meta(meta) => open_tracked(&directory, leaf, meta, refresh)?,
                };
                #[cfg(target_os = "macos")]
                let before = before_read(&file, opened, cacheable)?;
                let (mode, data) = if entry.mode == 0o120000 && !self.symlinks {
                    let mut data = std::mem::take(&mut self.read_buffer);
                    crate::fsx::read_regular_into(&mut file, opened.len, &mut data)?;
                    (0o120000, data)
                } else {
                    let mode = regular_mode(self.filemode, opened, entry.mode);
                    #[cfg(target_os = "macos")]
                    let (data, issue) = if cacheable {
                        let mut data = std::mem::take(&mut self.read_buffer);
                        crate::fsx::read_regular_into(&mut file, opened.len, &mut data)?;
                        (data, None)
                    } else {
                        self.convert(&mut file, opened.len, entry)?
                    };
                    #[cfg(not(target_os = "macos"))]
                    let (data, issue) = self.convert(&mut file, opened.len, entry)?;
                    size_changed = opened.len != u64::from(entry.stat.size);
                    warning = issue;
                    (mode, data)
                };
                if refresh {
                    if directory.lstat(leaf)? != Some(opened) {
                        return Err(changed());
                    }
                    stat = refresh_stat(opened);
                }
                #[cfg(target_os = "macos")]
                if let Some(before) = before {
                    witness = Some((file, before));
                }
                (mode, data)
            }
        };
        let id = hash_object(self.repo.object_hash(), ObjectKind::Blob, &data)?;
        #[cfg(target_os = "macos")]
        if let (Some(apfs), Some((file, before))) = (&mut self.apfs, witness) {
            apfs.record(entry, mode, id, data.len(), &file, before);
        }
        // Git also diagnoses a size change which normalizes back to the
        // indexed bytes. Avoid warning on a clean file reread for verification.
        self.warn(entry, warning.filter(|_| size_changed || id != entry.id));
        Ok(Some((Version { mode, data, id }, stat)))
    }

    fn warn(&mut self, entry: EntryRef<'_>, warning: Option<&'static str>) {
        if let (Some(reason), Some(warnings)) = (warning, &mut self.warnings) {
            warnings.push((entry.path.to_vec(), reason));
        }
    }

    #[cfg(not(windows))]
    fn tracked_directory(&mut self, path: &[u8], end: usize) -> Result<Option<Anchor>, Error> {
        let parent = &path[..end];
        #[cfg(unix)]
        let resolved = match &mut self.dirs {
            Some(dirs) => dirs.get_held(parent).map(|held| (*held).clone()),
            None => self.anchor.sub(parent),
        };
        #[cfg(not(unix))]
        let resolved = self.anchor.sub(parent);
        match resolved {
            Ok(directory) => Ok(Some(directory)),
            Err(error) => {
                // Disambiguate a missing/replaced directory from an unsafe ancestor.
                if crate::status::tracked_parents(self.anchor, path, |_| Ok(()))? {
                    return Err(error);
                }
                Ok(None)
            }
        }
    }

    fn convert(
        &mut self,
        file: &mut std::fs::File,
        expected_len: u64,
        entry: EntryRef<'_>,
    ) -> Result<(Vec<u8>, Option<&'static str>), Error> {
        let attrs = self.attributes(entry.path)?;
        let conversion = crate::conversion::Conversion::new(self.conversion, &attrs)?;
        let mut data = std::mem::take(&mut self.read_buffer);
        crate::fsx::read_regular_into(file, expected_len, &mut data)?;
        let filtered = crate::filter::clean(
            &self.repo.inner,
            attrs.get(b"filter".as_slice()),
            entry.path,
            &data,
        )?;
        let data = conversion.encoding.decode(filtered.unwrap_or(data))?;
        if !conversion.active() {
            return Ok((data, None));
        }
        if !self.replacements
            && !entry.intent_to_add
            && entry.mode != 0o120000
            && crate::conversion::has_crlf(&data)
            && conversion.automatic_crlf(&data)
            && hash_object(self.repo.object_hash(), ObjectKind::Blob, &data)? == entry.id
        {
            return conversion.clean(data, true, self.warnings.is_some());
        }
        conversion.clean_for_diff(data, self.warnings.is_some(), || self.index_has_crlf(entry))
    }

    fn index_has_crlf(&mut self, entry: EntryRef<'_>) -> Result<bool, Error> {
        if entry.intent_to_add || entry.mode == 0o120000 {
            return Ok(false);
        }
        let objects = match &mut self.objects {
            Some(objects) => objects,
            None => self
                .objects
                .insert(InspectionObjects::new(self.repo, self.common)?),
        };
        Ok(crate::conversion::index_preserves_crlf(
            &diff_blob_row(objects, entry)?.data,
        ))
    }
}

fn refresh_stat(meta: Meta) -> Stat {
    let time = |(secs, nsecs)| Time {
        secs: secs as u32,
        nsecs,
    };
    let stat = Stat {
        ctime: time(meta.ctime),
        mtime: time(meta.mtime),
        size: meta.len as u32,
        ..Stat::default()
    };
    #[cfg(unix)]
    let stat = Stat {
        dev: meta.id.volume as u32,
        ino: meta.id.index as u32,
        uid: meta.uid,
        gid: meta.gid,
        ..stat
    };
    stat
}

pub(crate) fn patch_path(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let bytes: Vec<_> = prefix.iter().chain(path).copied().collect();
    if bytes
        .iter()
        .all(|byte| (32..127).contains(byte) && !b"\"\\".contains(byte))
    {
        return bytes;
    }
    let mut quoted = vec![b'"'];
    for byte in bytes {
        match byte {
            b'"' | b'\\' => {
                quoted.push(b'\\');
                quoted.push(byte);
            }
            b'\n' => quoted.extend_from_slice(b"\\n"),
            b'\r' => quoted.extend_from_slice(b"\\r"),
            b'\t' => quoted.extend_from_slice(b"\\t"),
            32..=126 => quoted.push(byte),
            _ => quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    quoted.push(b'"');
    quoted
}

pub(crate) fn render_patch(
    output: &mut Vec<u8>,
    path: &[u8],
    old: Option<&Version>,
    new: Option<&Version>,
) -> Result<(), Error> {
    render_change(output, path, old, new, None, false, None)
}

pub(crate) fn render_change(
    output: &mut Vec<u8>,
    path: &[u8],
    old: Option<&Version>,
    new: Option<&Version>,
    rename: Option<&Rename>,
    copy: bool,
    abbreviations: Option<&mut crate::log_show::Abbreviations>,
) -> Result<(), Error> {
    let pair = DiffPair {
        from: rename.map_or(path, |r| &r.from),
        to: path,
        old,
        new,
        rename,
        copy,
        dissimilarity: None,
        unhashed: false,
    };
    render_pair(
        output,
        &pair,
        // History has a shared abbreviation view. Carry its length into
        // the patch options too, so walked commits use the same hunk
        // headings as a single show instead of the raw unified writer.
        &ContentDiff {
            abbreviation: abbreviations.as_ref().map(|ids| ids.length),
            ..ContentDiff::default()
        },
        PatchText::Default(None),
        abbreviations,
    )
}

pub(crate) fn render_line_trace(
    output: &mut Vec<u8>,
    from: &[u8],
    path: &[u8],
    old: Option<&Version>,
    new: &Version,
    hunks: &[u8],
    abbreviation: usize,
) -> Result<(), Error> {
    render_pair(
        output,
        &DiffPair {
            from,
            to: path,
            old,
            new: Some(new),
            rename: None,
            copy: false,
            dissimilarity: None,
            unhashed: false,
        },
        &ContentDiff {
            abbreviation: Some(abbreviation),
            ..ContentDiff::default()
        },
        PatchText::Traced(hunks),
        None,
    )
}

enum PatchText<'a> {
    Default(Option<bool>),
    Aligned(&'a TextChanges<'a>, Option<&'a Heading>),
    Traced(&'a [u8]),
}

pub(crate) fn render_classified(
    report: &mut DiffReport,
    change: &DiffChange,
    old: Option<&Version>,
    new: Option<&Version>,
    style: HistoryDiff,
    content: ContentDiff,
) -> Result<(), Error> {
    render_classified_with_ids(report, change, old, new, style, content, None)
}

pub(crate) fn render_classified_with_ids(
    report: &mut DiffReport,
    change: &DiffChange,
    old: Option<&Version>,
    new: Option<&Version>,
    style: HistoryDiff,
    content: ContentDiff,
    abbreviations: Option<&mut crate::log_show::Abbreviations>,
) -> Result<(), Error> {
    let path = change.path.as_slice();
    let from = change.rename.as_ref().map_or(path, |pair| &pair.from);
    let pair = DiffPair {
        from,
        to: path,
        old,
        new,
        rename: change.rename.as_ref(),
        copy: change.code == b'C',
        dissimilarity: change.dissimilarity,
        unhashed: false,
    };
    let display = change.rename.as_ref().map_or_else(
        || change.path.clone(),
        |pair| rename_stat_path(&pair.from, path),
    );
    let filter = DiffFilter::default();
    report_pair(
        report,
        &pair,
        display,
        change.code,
        &DiffRequest {
            dirstat_changes: false,
            relative: b"",
            pickaxe: Default::default(),
            style,
            renames: None,
            similarity: SimilarityOptions::default(),
            content,
            filter: &filter,
            order: Default::default(),
            raw: false,
            check: false,
            submodule: crate::submodule::SubmoduleFormat::Short,
            ignore_submodules: None,
            combined: Combined::Dense,
            whitespace: None,
        },
        None,
        abbreviations,
    )?;
    Ok(())
}

fn render_pair(
    output: &mut Vec<u8>,
    pair: &DiffPair<'_>,
    options: &ContentDiff,
    text: PatchText<'_>,
    abbreviations: Option<&mut crate::log_show::Abbreviations>,
) -> Result<(), Error> {
    let DiffPair {
        from,
        to: path,
        old,
        new,
        rename,
        copy,
        dissimilarity,
        unhashed: _,
    } = *pair;
    if old.is_none() && new.is_none() {
        return Ok(());
    }
    if rename.is_none()
        && old
            .zip(new)
            .is_some_and(|(a, b)| a.mode == b.mode && a.data == b.data)
    {
        return Ok(());
    }
    let [mut src, mut dst] = options.prefixes;
    if options.reverse_prefixes {
        std::mem::swap(&mut src, &mut dst);
    }
    let a = patch_path(src, from.strip_prefix(b"/").unwrap_or(from));
    let b = patch_path(dst, path.strip_prefix(b"/").unwrap_or(path));
    output.extend_from_slice(b"diff --git ");
    output.extend_from_slice(&a);
    output.push(b' ');
    output.extend_from_slice(&b);
    output.push(b'\n');
    match (old, new) {
        (None, Some(new)) => writeln!(output, "new file mode {:06o}", new.mode)?,
        (Some(old), None) => writeln!(output, "deleted file mode {:06o}", old.mode)?,
        (Some(old), Some(new)) if old.mode != new.mode => {
            writeln!(
                output,
                "old mode {:06o}\nnew mode {:06o}",
                old.mode, new.mode
            )?;
        }
        _ => {}
    }
    if let Some(rename) = rename {
        writeln!(output, "similarity index {}%", rename.score)?;
        output.extend_from_slice(if copy { b"copy from " } else { b"rename from " });
        output.extend_from_slice(&patch_path(b"", from));
        output.extend_from_slice(if copy { b"\ncopy to " } else { b"\nrename to " });
        output.extend_from_slice(&patch_path(b"", path));
        output.push(b'\n');
        if old.zip(new).is_some_and(|(a, b)| a.data == b.data) {
            return Ok(());
        }
    }
    if let Some(score) = dissimilarity {
        writeln!(output, "dissimilarity index {score}%")?;
    }
    let hash = old
        .or(new)
        .ok_or(Error::UnsupportedCapability("empty diff version"))?
        .id
        .kind();
    let old_id = old.map_or(ObjectId::null(hash), |version| version.id);
    let new_id = new.map_or(ObjectId::null(hash), |version| version.id);
    // A dirty checkout keeps its commit; Git shows the marker without an index line.
    let dirty_gitlink = old.zip(new).is_some_and(|(a, b)| {
        a.mode == crate::submodule::GITLINK && b.mode == a.mode && a.data != b.data
    });
    if old_id == new_id && !dirty_gitlink {
        return Ok(());
    }
    let old_data = old.map_or(&[][..], |version| version.data.as_slice());
    let new_data = new.map_or(&[][..], |version| version.data.as_slice());
    let binary = match text {
        PatchText::Default(Some(binary)) => binary,
        PatchText::Aligned(..) => false,
        PatchText::Default(None) | PatchText::Traced(_) => options.is_binary(old_data, new_data),
    };
    if old_id != new_id {
        // A binary patch names its blobs in full so that it can be applied.
        let full = binary && options.binary;
        match abbreviations {
            Some(ids) if !full => writeln_index(
                output,
                &ids.diff_id(old_id)?,
                &ids.diff_id(new_id)?,
                old,
                new,
            )?,
            _ => {
                let (old_id, new_id) = (old_id.to_string(), new_id.to_string());
                let len = if full {
                    old_id.len()
                } else {
                    options
                        .abbreviation
                        .unwrap_or(old_id.len())
                        .clamp(4, old_id.len())
                };
                writeln_index(output, &old_id[..len], &new_id[..len], old, new)?;
            }
        }
    }
    if old_data == new_data || matches!(text, PatchText::Aligned(changes, _) if changes.is_empty())
    {
        return Ok(());
    }
    let old_label = if old.is_some() {
        a.as_slice()
    } else {
        b"/dev/null"
    };
    let new_label = if new.is_some() {
        b.as_slice()
    } else {
        b"/dev/null"
    };
    if binary {
        if options.binary {
            return crate::patch_exchange::binary::write_patch(output, old_data, new_data);
        }
        output.extend_from_slice(b"Binary files ");
        output.extend_from_slice(old_label);
        output.extend_from_slice(b" and ");
        output.extend_from_slice(new_label);
        output.extend_from_slice(b" differ\n");
        return Ok(());
    }
    for (prefix, label) in [(b"--- ", old_label), (b"+++ ", new_label)] {
        output.extend_from_slice(prefix);
        output.extend_from_slice(label);
        // Disambiguate unquoted spaces from a traditional diff timestamp.
        if !label.starts_with(b"\"") && label.contains(&b' ') {
            output.push(b'\t');
        }
        output.push(b'\n');
    }
    match text {
        PatchText::Aligned(text, heading) => text.write_patch(output, heading, options)?,
        PatchText::Traced(hunks) => output.extend_from_slice(hunks),
        PatchText::Default(_)
            if options.abbreviation.is_none()
                && !options.suppress_blank_empty
                && options.context == 3
                && options.whitespace == crate::diff_options::Whitespace::Exact
                && !options.ignore_blank_lines
                && options.algorithm.is_none() =>
        {
            let diff = similar::TextDiff::from_lines(old_data, new_data);
            for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
                hunk.to_writer(&mut *output)?;
            }
        }
        PatchText::Default(_) => {
            TextChanges::new(old_data, new_data, options).write_patch(output, None, options)?
        }
    }
    Ok(())
}

/// Render one unmerged path as Git's combined worktree patch against the
/// "ours" and "theirs" stages.
fn render_unmerged(
    output: &mut Vec<u8>,
    path: &[u8],
    stages: &[Option<IndexEntry>; 3],
    worktree: Option<Version>,
    objects: &mut InspectionObjects,
    request: &DiffRequest<'_>,
) -> Result<(), Error> {
    let (Some(ours), Some(theirs)) = (&stages[1], &stages[2]) else {
        output.extend_from_slice(b"* Unmerged path ");
        output.extend_from_slice(path);
        output.push(b'\n');
        return Ok(());
    };
    let dense = request.combined == Combined::Dense;
    let label = path.to_vec();
    let parents = [diff_blob(objects, ours)?, diff_blob(objects, theirs)?];
    let result_data = worktree
        .as_ref()
        .map_or(&[][..], |version| version.data.as_slice());
    // Git reports a binary conflict without hunks, after its index line.
    let binary = parents
        .iter()
        .any(|parent| request.content.is_binary(&parent.data, result_data));
    let hunks = if binary {
        Vec::new()
    } else {
        crate::combined_diff::combined_hunks(
            &[
                crate::combined_diff::CombinedSide {
                    data: &parents[0].data,
                },
                crate::combined_diff::CombinedSide {
                    data: &parents[1].data,
                },
            ],
            result_data,
            dense,
            request.content.context,
            request.content.algorithm.unwrap_or_default(),
        )
    };
    output.extend_from_slice(if dense {
        b"diff --cc ".as_slice()
    } else {
        b"diff --combined "
    });
    output.extend_from_slice(&label);
    output.push(b'\n');
    let abbreviate = |id: ObjectId| {
        let text = id.to_string();
        let len = request
            .content
            .abbreviation
            .unwrap_or(text.len())
            .clamp(4, text.len());
        text[..len].to_owned()
    };
    let null = ObjectId::null(ours.id.kind());
    writeln!(
        output,
        "index {},{}..{}",
        abbreviate(ours.id),
        abbreviate(theirs.id),
        abbreviate(null)
    )?;
    match &worktree {
        None => {
            writeln!(
                output,
                "deleted file mode {:06o},{:06o}",
                ours.mode, theirs.mode
            )?;
            output.extend_from_slice(b"--- ");
            output.extend_from_slice(&patch_path(request.content.prefixes[0], path));
            output.extend_from_slice(b"\n+++ /dev/null\n");
            return Ok(());
        }
        Some(version) if version.mode != ours.mode || version.mode != theirs.mode => {
            writeln!(
                output,
                "mode {:06o},{:06o}..{:06o}",
                ours.mode, theirs.mode, version.mode
            )?;
        }
        Some(_) => {}
    }
    if binary {
        output.extend_from_slice(b"Binary files differ\n");
        return Ok(());
    }
    output.extend_from_slice(b"--- ");
    output.extend_from_slice(&patch_path(request.content.prefixes[0], path));
    output.extend_from_slice(b"\n+++ ");
    output.extend_from_slice(&patch_path(request.content.prefixes[1], path));
    output.push(b'\n');
    output.extend_from_slice(&hunks);
    Ok(())
}

fn writeln_index(
    output: &mut Vec<u8>,
    old_id: &str,
    new_id: &str,
    old: Option<&Version>,
    new: Option<&Version>,
) -> Result<(), Error> {
    write!(output, "index {old_id}..{new_id}")?;
    if let Some((old, _)) = old.zip(new).filter(|(old, new)| old.mode == new.mode) {
        write!(output, " {:06o}", old.mode)?;
    }
    output.push(b'\n');
    Ok(())
}

#[cfg(test)]
mod slab_diff_tests {
    use super::*;
    use crate::store::{HashKind, index::view_of};

    #[test]
    fn clean_index_scan_and_stat_windows_have_bounded_work()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempfile::tempdir()?;
        let repo = crate::write::init(fixture.path(), &Default::default())?;
        let root = repo.worktree_anchor()?;
        let common = repo.common_anchor()?;
        for count in [4096, 8192, 16384] {
            let entries = (0..count)
                .map(|row| IndexEntry {
                    path: format!("row-{row:05}").into_bytes(),
                    id: ObjectId::null(HashKind::Sha1),
                    mode: 0o100644,
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                })
                .collect::<Vec<_>>();
            let view = view_of(&entries, HashKind::Sha1)?;
            let mut visited = 0;
            assert!(
                crate::status::staged_against_rows(
                    &entries,
                    &view,
                    (0..count).inspect(|_| visited += 1)
                )
                .is_empty()
            );
            assert_eq!(visited, count);
            let mut reader = WorktreeRead::new_lazy(&repo, &root, &common, [])?;
            let trust = crate::status::Trust::new(&repo, &view, None, reader.ignorecase)?;
            let mut stats = ContentChecks::new(&view, &trust, true);
            stats.workers = 2;
            let mut prefetched = 0;
            for row in 0..count {
                let entry = view.get(row).ok_or("missing row")?;
                assert!(matches!(
                    stats.change(&mut reader, row, entry)?,
                    Some((b'D', None))
                ));
                if stats.start == row {
                    prefetched += stats.rows.len();
                }
                assert!(stats.rows.capacity() <= ContentChecks::WINDOW);
            }
            assert_eq!(prefetched, count);
            assert_eq!(stats.stat_start, 0);
            assert_eq!(stats.stats.len(), count);
        }
        Ok(())
    }
}
