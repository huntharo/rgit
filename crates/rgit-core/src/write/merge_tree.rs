//! Three-way merge of commit trees with effects confined to the object store.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::merge::{self, BlobPlan, EntryPlan, Stages};

use super::merge::directory::{self, Renames};
use crate::diff_plumbing::{tree_root, tree_snapshot};
use crate::inspection::InspectionObjects;
use crate::store::attributes::{self, Attribute};
use crate::{BStr, Error, ObjectId, ObjectKind, Repository};

use super::branch::WorkflowError;
use super::object::{check_object_store, hash_object};
use super::switch::{Leaf, Tree};

pub struct MergeTree {
    pub id: ObjectId,
    pub conflicts: BTreeMap<Vec<u8>, Stages>,
    pub messages: Vec<MergeTreeMessage>,
}

pub struct MergeTreeMessage {
    pub paths: Vec<Vec<u8>>,
    pub kind: &'static str,
    pub text: Vec<u8>,
}

type Pending = BTreeMap<ObjectId, Vec<u8>>;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct VirtualOptions {
    pub(super) space: merge::LineSpace,
    pub(super) ignore_cr_at_eol: bool,
    pub(super) patience: bool,
    pub(super) renormalize: bool,
    pub(super) rename_threshold: Option<u8>,
}

#[derive(Clone, Copy, Debug, Default)]
struct MergeTreeOptions {
    virtual_options: VirtualOptions,
    favor: merge::Favor,
    diff_algorithm: Option<crate::diff_options::DiffAlgorithm>,
}

impl MergeTreeOptions {
    fn parse(values: &[&[u8]]) -> Result<Self, Error> {
        use crate::diff_options::DiffAlgorithm;
        let mut opts = Self::default();
        for &value in values {
            match value {
                b"ours" => opts.favor = merge::Favor::Ours,
                b"theirs" => opts.favor = merge::Favor::Theirs,
                b"patience" | b"diff-algorithm=patience" => {
                    opts.virtual_options.patience = true;
                    opts.diff_algorithm = Some(DiffAlgorithm::Patience);
                }
                b"histogram" | b"diff-algorithm=histogram" => {
                    opts.virtual_options.patience = false;
                    opts.diff_algorithm = Some(DiffAlgorithm::Histogram);
                }
                b"diff-algorithm=myers" | b"diff-algorithm=default" => {
                    opts.virtual_options.patience = false;
                    opts.diff_algorithm = Some(DiffAlgorithm::Myers);
                }
                b"diff-algorithm=minimal" => {
                    opts.virtual_options.patience = false;
                    opts.diff_algorithm = Some(DiffAlgorithm::Minimal);
                }
                b"ignore-space-change" => {
                    opts.virtual_options.space = merge::LineSpace::Change;
                    opts.virtual_options.ignore_cr_at_eol = false;
                }
                b"ignore-all-space" => {
                    opts.virtual_options.space = merge::LineSpace::All;
                    opts.virtual_options.ignore_cr_at_eol = false;
                }
                b"ignore-space-at-eol" => {
                    opts.virtual_options.space = merge::LineSpace::AtEol;
                    opts.virtual_options.ignore_cr_at_eol = false;
                }
                b"ignore-cr-at-eol" => {
                    opts.virtual_options.space = merge::LineSpace::Exact;
                    opts.virtual_options.ignore_cr_at_eol = true;
                }
                b"renormalize" => opts.virtual_options.renormalize = true,
                b"no-renormalize" => opts.virtual_options.renormalize = false,
                b"no-renames" => opts.virtual_options.rename_threshold = Some(0),
                b"find-renames" => opts.virtual_options.rename_threshold = Some(50),
                _ => {
                    if let Some(raw) = value
                        .strip_prefix(b"rename-threshold=")
                        .or_else(|| value.strip_prefix(b"find-renames="))
                    {
                        let threshold = parse_merge_tree_rename_threshold(raw)?;
                        opts.virtual_options.rename_threshold = Some(threshold);
                    } else {
                        return Err(Error::UnsupportedCapability(
                            "merge-tree strategy option (supported: ours, theirs, patience, \
                             histogram, diff-algorithm=myers|minimal|patience|histogram|default, \
                             ignore-space-change, ignore-all-space, ignore-space-at-eol, \
                             ignore-cr-at-eol, renormalize, no-renormalize, no-renames, \
                             find-renames[=<n>], rename-threshold=<n>)",
                        ));
                    }
                }
            }
        }
        Ok(opts)
    }
}

fn parse_merge_tree_rename_threshold(raw: &[u8]) -> Result<u8, Error> {
    if raw.is_empty() || raw == b"%" {
        return Ok(50);
    }
    let spec = std::str::from_utf8(raw)
        .map_err(|_| Error::UnsupportedCapability("invalid rename-threshold"))?;
    let parsed = if let Some(percent) = spec.strip_suffix('%') {
        let value = percent
            .parse::<f64>()
            .map_err(|_| Error::UnsupportedCapability("invalid rename-threshold"))?;
        if !(0.0..=100.0).contains(&value) {
            return Err(Error::UnsupportedCapability("invalid rename-threshold"));
        }
        value.ceil() as u8
    } else if spec.bytes().all(|byte| byte.is_ascii_digit()) {
        // Git treats bare digits as a fractional similarity score: `5` -> 50%,
        // `05` -> 5%, `50` -> 50%, `555` -> 56%.
        let mut digits = spec.bytes().chain(std::iter::repeat(b'0'));
        let tens = digits.next().unwrap_or(b'0') - b'0';
        let units = digits.next().unwrap_or(b'0') - b'0';
        tens * 10 + units + u8::from(spec.as_bytes().iter().skip(2).any(|&byte| byte != b'0'))
    } else {
        return Err(Error::UnsupportedCapability("invalid rename-threshold"));
    };
    if parsed == 0 {
        Ok(50)
    } else {
        Ok(parsed.min(100))
    }
}

struct MergeContext {
    style: merge::ConflictStyle,
    info_attrs: Option<Vec<u8>>,
    options: VirtualOptions,
    favor: merge::Favor,
    diff_algorithm: Option<crate::diff_options::DiffAlgorithm>,
    conversion: Option<crate::conversion::Config>,
}

impl MergeContext {
    fn open(
        repo: &Repository,
        common: &crate::fsx::Anchor,
        options: VirtualOptions,
    ) -> Result<Self, Error> {
        Self::open_with_merge_options(
            repo,
            common,
            MergeTreeOptions {
                virtual_options: options,
                favor: merge::Favor::None,
                diff_algorithm: None,
            },
        )
    }

    fn open_with_merge_options(
        repo: &Repository,
        common: &crate::fsx::Anchor,
        merge_options: MergeTreeOptions,
    ) -> Result<Self, Error> {
        let options = merge_options.virtual_options;
        let style = repo.conflict_style()?;
        let (_, info_attrs) = super::read_info_metadata(common)?;
        let conversion = if options.renormalize {
            if [Some(repo.inner.config()), repo.inner.worktree_config()]
                .into_iter()
                .flatten()
                .any(|config| config.get(b"core", None, b"attributesfile").is_some())
            {
                return Err(Error::UnsupportedCapability("checkout content conversion"));
            }
            Some(crate::conversion::Config::read(&repo.inner)?)
        } else {
            None
        };
        Ok(Self {
            style,
            info_attrs,
            options,
            favor: merge_options.favor,
            diff_algorithm: merge_options.diff_algorithm,
            conversion,
        })
    }
}

struct MergeInputs<'a> {
    base: Tree,
    left: Tree,
    right: Tree,
    ours: &'a BStr,
    theirs: &'a BStr,
    base_label: &'a [u8],
    depth: usize,
}

struct MergePlan {
    tree: Tree,
    conflicts: BTreeMap<Vec<u8>, Stages>,
    messages: Vec<MergeTreeMessage>,
    blobs: Pending,
}

#[derive(Clone, Copy)]
pub(super) enum MergeDriver {
    Text,
    Binary,
    Union,
}

impl MergeDriver {
    pub(super) fn apply(
        self,
        mut options: merge::BlobOptions,
        ours: &[u8],
        theirs: &[u8],
        text: impl FnOnce(merge::BlobOptions) -> Result<BlobPlan, merge::MergeError>,
    ) -> Result<BlobPlan, merge::MergeError> {
        match self {
            Self::Binary => {
                return Ok(match options.favor {
                    merge::Favor::Ours => BlobPlan::Clean(ours.to_vec()),
                    merge::Favor::Theirs => BlobPlan::Clean(theirs.to_vec()),
                    merge::Favor::None | merge::Favor::Union => BlobPlan::BinaryConflict,
                });
            }
            Self::Union => options.favor = merge::Favor::Union,
            Self::Text => {}
        }
        text(options)
    }
}

impl Repository {
    pub(super) fn merge_driver(
        &self,
        attrs: &BTreeMap<Vec<u8>, Attribute>,
    ) -> Result<MergeDriver, Error> {
        if matches!(
            attrs.get(b"conflict-marker-size".as_slice()),
            Some(Attribute::Value(_))
        ) {
            return Err(Error::UnsupportedCapability(
                "custom merge conflict markers",
            ));
        }
        let name = match attrs.get(b"merge".as_slice()) {
            Some(Attribute::Unset) => return Ok(MergeDriver::Binary),
            Some(Attribute::Set) => return Ok(MergeDriver::Text),
            Some(Attribute::Value(value)) => value.as_slice(),
            None | Some(Attribute::Unspecified) => {
                self.config_value("merge.default").unwrap_or(b"text")
            }
        };
        if self
            .inner
            .worktree_config()
            .into_iter()
            .chain(std::iter::once(self.inner.config()))
            .any(|config| config.get(b"merge", Some(name), b"driver").is_some())
        {
            return Err(Error::UnsupportedCapability("custom merge driver"));
        }
        match name {
            b"text" | b"lfs" => Ok(MergeDriver::Text),
            b"binary" => Ok(MergeDriver::Binary),
            b"union" => Ok(MergeDriver::Union),
            _ => Err(Error::UnsupportedCapability("custom merge driver")),
        }
    }

    /// Compare a merge commit's recorded tree against a fresh in-memory
    /// re-merge of its parents (including 3+ parent octopus merges). Keep all
    /// virtual trees and blobs in memory, even for recursive merge bases.
    pub fn remerge_patch(&self, id: ObjectId, paths: &[Vec<u8>]) -> Result<Option<Vec<u8>>, Error> {
        Ok(self
            .remerge_diff(id, paths, None, crate::log_show::HistoryDiff::Patch)?
            .map(|report| report.diff.patch))
    }

    /// Select the replay-versus-recorded changes before opening result blobs.
    /// Replay-only objects exist in memory, so rendering stays with the plan.
    pub fn remerge_diff(
        &self,
        id: ObjectId,
        paths: &[Vec<u8>],
        filter: Option<&crate::diff_options::DiffFilter>,
        style: crate::log_show::HistoryDiff,
    ) -> Result<Option<crate::DiffReport>, Error> {
        self.remerge_diff_with_content(
            id,
            paths,
            filter,
            style,
            crate::diff_options::ContentDiff {
                abbreviation: Some(7),
                ..Default::default()
            },
        )
    }

    pub fn remerge_diff_with_content(
        &self,
        id: ObjectId,
        paths: &[Vec<u8>],
        filter: Option<&crate::diff_options::DiffFilter>,
        style: crate::log_show::HistoryDiff,
        content: crate::diff_options::ContentDiff<'_>,
    ) -> Result<Option<crate::DiffReport>, Error> {
        use crate::diff::{DiffChange, Version, render_classified};
        use crate::diff_plumbing::{DiffEndpoint, RawDiff};
        use crate::log_show::{Commit, HistoryDiff, commit_subject};
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        objects.expect_long_walk();
        let (kind, bytes) = objects.read(id)?;
        if kind != ObjectKind::Commit {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual: kind,
            });
        }
        let commit = Commit::parse(&bytes, self.object_hash())?;
        if commit.parents.len() < 2 {
            return Ok(None);
        }
        if commit.parents.len() > super::merge::MAX_MERGE_HEADS + 1 {
            return Err(WorkflowError::Limit("remerge octopus parents").into());
        }
        let side = |objects: &mut InspectionObjects, parent: ObjectId| -> Result<_, Error> {
            let data = objects.read(parent)?.1;
            let commit = Commit::parse(&data, self.object_hash())?;
            let label = [
                self.abbreviate(parent)?.as_bytes(),
                b" (",
                &commit_subject(commit.message),
                b")",
            ]
            .concat();
            Ok((snapshot(self, objects, commit.tree)?, label))
        };
        let ctx = MergeContext::open(self, &common, VirtualOptions::default())?;
        let plan = if let [left_id, right_id] = commit.parents.as_slice() {
            let bases = self.integration_bases(*left_id, *right_id)?;
            let (left, ours) = side(&mut objects, *left_id)?;
            let (right, theirs) = side(&mut objects, *right_id)?;
            let mut virtuals = VirtualBases::default();
            let (base, label, virtual_blobs) = virtuals.fold(self, &mut objects, &ctx, bases, 1)?;
            self.plan_merge(
                &mut objects,
                &ctx,
                MergeInputs {
                    base,
                    left,
                    right,
                    ours: BStr::new(&ours),
                    theirs: BStr::new(&theirs),
                    base_label: &label,
                    depth: 0,
                },
                virtual_blobs,
            )?
        } else {
            let first = commit.parents[0];
            let (mut current_tree, ours_label) = side(&mut objects, first)?;
            let mut tips = vec![first];
            let mut blobs = Pending::new();
            let mut all_messages = Vec::new();
            let mut all_conflicts = BTreeMap::new();
            for &right_id in &commit.parents[1..] {
                let best = if tips.len() == 1 {
                    self.integration_bases(tips[0], right_id)?
                } else {
                    let mut roots = Vec::with_capacity(1 + tips.len());
                    roots.push(right_id);
                    roots.extend_from_slice(&tips);
                    self.hypothetical_merge_bases(&roots, crate::GraphLimits::default())?
                };
                let mut virtuals = VirtualBases::default();
                let (base, base_label, virtual_blobs) =
                    virtuals.fold(self, &mut objects, &ctx, best, 1)?;
                blobs.extend(virtual_blobs);
                let (right_tree, theirs_label) = side(&mut objects, right_id)?;
                let step = self.plan_merge(
                    &mut objects,
                    &ctx,
                    MergeInputs {
                        base,
                        left: current_tree,
                        right: right_tree,
                        ours: BStr::new(&ours_label),
                        theirs: BStr::new(&theirs_label),
                        base_label: &base_label,
                        depth: 0,
                    },
                    blobs,
                )?;
                current_tree = step.tree;
                blobs = step.blobs;
                all_conflicts.extend(step.conflicts);
                all_messages.extend(step.messages);
                tips.push(right_id);
            }
            MergePlan {
                tree: current_tree,
                conflicts: all_conflicts,
                messages: all_messages,
                blobs,
            }
        };
        let result = snapshot(self, &mut objects, commit.tree)?;
        let specs = crate::pathspec::Pathspecs::new(paths)?;
        let mut messages = BTreeMap::<_, Vec<u8>>::new();
        for message in &plan.messages {
            if message.kind.starts_with("CONFLICT")
                && let Some(path) = message.paths.first()
            {
                let info = messages.entry(path).or_default();
                info.extend_from_slice(b"remerge ");
                info.extend_from_slice(&message.text);
            }
        }
        let mut pairs = Vec::new();
        for path in plan
            .tree
            .keys()
            .chain(result.keys())
            .collect::<BTreeSet<_>>()
        {
            let (before, after) = (plan.tree.get(path), result.get(path));
            if before == after || !specs.select(path) {
                continue;
            }
            let code = match (before, after) {
                (None, _) => b'A',
                (_, None) => b'D',
                (Some(a), Some(b)) if a.mode & 0o170000 != b.mode & 0o170000 => b'T',
                _ => b'M',
            };
            pairs.push((path, before, after, code));
        }
        if let Some(filter) = filter {
            filter.retain(&mut pairs, |pair| pair.3);
        }
        let mut result = crate::DiffReport::default();
        for (path, before, after, code) in pairs {
            let endpoint = |leaf: &Leaf| DiffEndpoint {
                mode: leaf.mode,
                id: leaf.oid.into(),
            };
            let mut raw = RawDiff {
                path: path.clone(),
                from: None,
                old: before.map(endpoint),
                new: after.map(endpoint),
                status: code,
                similarity: None,
                stat: None,
            };
            if matches!(
                style,
                HistoryDiff::None | HistoryDiff::NameStatus | HistoryDiff::NameOnly
            ) {
                result.raw.push(raw);
                continue;
            }
            let mut version = |leaf: &Leaf| -> Result<Version, Error> {
                let id = leaf.oid.into();
                Ok(Version {
                    mode: leaf.mode,
                    id,
                    data: pending_blob(&mut objects, &plan.blobs, id)?,
                })
            };
            let old = before.map(&mut version).transpose()?;
            let new = after.map(&mut version).transpose()?;
            let mut report = crate::DiffReport::default();
            let change = DiffChange {
                path: path.clone(),
                code,
                rename: None,
                dissimilarity: None,
            };
            let style = result
                .diff
                .history_pair(style, path, old.as_ref(), new.as_ref());
            render_classified(
                &mut report,
                &change,
                old.as_ref(),
                new.as_ref(),
                style,
                content,
            )?;
            raw.stat = report.diff.stats.first().cloned();
            result.raw.push(raw);
            result.diff.stats.append(&mut report.diff.stats);
            let patch = &mut result.diff.patch;
            let bytes = report.diff.patch;
            if let Some(info) = messages.get(path)
                && let Some(n) = bytes.iter().position(|&b| b == b'\n')
            {
                patch.extend_from_slice(&bytes[..=n]);
                patch.extend_from_slice(info);
                patch.extend_from_slice(&bytes[n + 1..]);
            } else {
                patch.extend_from_slice(&bytes);
            }
        }
        Ok(Some(result))
    }

    pub fn merge_tree(
        &self,
        ours: &BStr,
        theirs: &BStr,
        base: Option<&BStr>,
    ) -> Result<MergeTree, Error> {
        self.merge_tree_with_policy(ours, theirs, base, false)
    }

    pub fn merge_tree_with_policy(
        &self,
        ours: &BStr,
        theirs: &BStr,
        base: Option<&BStr>,
        allow_unrelated: bool,
    ) -> Result<MergeTree, Error> {
        self.merge_tree_with_options(ours, theirs, base, allow_unrelated, &[])
    }

    pub fn merge_tree_with_options(
        &self,
        ours: &BStr,
        theirs: &BStr,
        base: Option<&BStr>,
        allow_unrelated: bool,
        strategy_options: &[&[u8]],
    ) -> Result<MergeTree, Error> {
        let merge_options = MergeTreeOptions::parse(strategy_options)?;
        let _fsync = self.enter_fsync_policy()?;
        let common = self.common_anchor()?;
        check_object_store(&common)?;
        // Keep default 64 KiB scattered pack windows so single-merge tree
        // lookups stay below glibc's MMAP_THRESHOLD (avoiding 260 KiB
        // mmap/munmap churn and 4x pack over-reading).
        let mut objects = InspectionObjects::new(self, &common)?;
        let resolve_fast =
            |revs: &[&BStr], objects: &mut InspectionObjects| -> Result<Vec<ObjectId>, Error> {
                if let Some(ids) = self.resolve_hex_commits_with(revs, objects)? {
                    Ok(ids)
                } else {
                    // Resolve every named operand against the same ref snapshot.
                    objects.commit_ids(self, revs)
                }
            };
        let (ours_id, theirs_id, bases, known_commit_trees) = match base {
            Some(base) => {
                let ids = resolve_fast(&[ours, theirs, base], &mut objects)?;
                (ids[0], ids[1], vec![ids[2]], Default::default())
            }
            None => {
                let ids = resolve_fast(&[ours, theirs], &mut objects)?;
                let (bases, known_trees) =
                    self.integration_bases_and_trees_with(ids[0], ids[1], &mut objects)?;
                (ids[0], ids[1], bases, known_trees)
            }
        };
        if bases.is_empty() && !allow_unrelated {
            return Err(Error::UnsupportedHistory("unrelated merge-tree histories"));
        }
        let hash = self.object_hash();
        let tree_for = |id: ObjectId, objects: &mut InspectionObjects| -> Result<ObjectId, Error> {
            if let Some(&tree) = known_commit_trees.get(&id) {
                Ok(tree)
            } else {
                objects.tree_id(id, hash)
            }
        };
        let left = tree_for(ours_id, &mut objects)?;
        let right = tree_for(theirs_id, &mut objects)?;
        let single = match bases.as_slice() {
            [id] => Some(tree_for(*id, &mut objects)?),
            _ => None,
        };
        self.conflict_style()?;
        if left == right || single.is_some_and(|base| base == left || base == right) {
            // No snapshot traversal on a trivial merge. Still validate
            // every distinct root before returning an existing tree.
            for root in [Some(left), Some(right), single]
                .into_iter()
                .flatten()
                .collect::<BTreeSet<_>>()
            {
                let (actual, _) = objects.read(root)?;
                if actual != ObjectKind::Tree {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual,
                    });
                }
            }
            return Ok(MergeTree {
                id: if left == right || single == Some(right) {
                    left
                } else {
                    right
                },
                conflicts: BTreeMap::new(),
                messages: Vec::new(),
            });
        }
        let ctx = MergeContext::open_with_merge_options(self, &common, merge_options)?;
        let ([base, left, right], unchanged, known_trees, untouched, label, virtual_blobs) =
            if let Some(root) = single {
                let (trees, unchanged, known, untouched) =
                    merge_snapshots(self, &mut objects, [root, left, right])?;
                (
                    trees,
                    unchanged,
                    known,
                    untouched,
                    bases[0].to_string().as_bytes()[..7].to_vec(),
                    Pending::new(),
                )
            } else {
                let (base, label, blobs) =
                    VirtualBases::default().fold(self, &mut objects, &ctx, bases, 1)?;
                (
                    [
                        base,
                        snapshot(self, &mut objects, left)?,
                        snapshot(self, &mut objects, right)?,
                    ],
                    Vec::new(),
                    BTreeSet::new(),
                    crate::history_filter::IdSet::default(),
                    label,
                    blobs,
                )
            };
        let inputs = MergeInputs {
            base,
            left,
            right,
            ours,
            theirs,
            base_label: &label,
            depth: 0,
        };
        let plan = self.plan_merge(&mut objects, &ctx, inputs, virtual_blobs)?;
        let mut checked = BTreeSet::new();
        for leaf in plan.tree.values() {
            let id = ObjectId::from(leaf.oid);
            if leaf.mode != 0o160000
                && !untouched.contains(&id)
                && (leaf.mode == DIRECTORY || !plan.blobs.contains_key(&id))
            {
                checked.insert((id, leaf.mode == DIRECTORY));
            }
        }
        let mut files = Vec::with_capacity(plan.tree.len() + unchanged.len());
        files.extend(
            plan.tree
                .iter()
                .map(|(path, leaf)| (path.as_slice(), leaf.mode, leaf.oid.into())),
        );
        if !unchanged.is_empty() {
            files.extend(
                unchanged
                    .iter()
                    .map(|(path, leaf)| (path.as_slice(), leaf.mode, leaf.oid.into())),
            );
            files.sort_unstable_by(|a, b| a.0.cmp(b.0));
        }
        let trees = if !checked.is_empty() {
            let checked_vec: Vec<(ObjectId, bool)> = checked.into_iter().collect();
            #[cfg(unix)]
            let parallel_verify = checked_vec.len() >= 64
                && std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2);
            #[cfg(not(unix))]
            let parallel_verify = false;
            if parallel_verify {
                #[cfg(unix)]
                {
                    let verify_chunk = |reader: &mut InspectionObjects,
                                        slice: &[(ObjectId, bool)]|
                     -> Result<(), Error> {
                        let ids: Vec<ObjectId> = slice.iter().map(|&(id, _)| id).collect();
                        let mut headers = Default::default();
                        reader.batch_headers(&ids, &mut headers)?;
                        for &(id, directory) in slice {
                            let expected = if directory {
                                ObjectKind::Tree
                            } else {
                                ObjectKind::Blob
                            };
                            let actual = headers[&id].0;
                            if actual != expected {
                                return Err(Error::UnexpectedKind { expected, actual });
                            }
                        }
                        Ok(())
                    };
                    let mid = checked_vec.len() / 2;
                    let (left_slice, right_slice) = checked_vec.split_at(mid);
                    let io = crate::fsx::current_io_scope();
                    let hash = self.object_hash();
                    let helper = objects
                        .history_reader()
                        .or_else(|| InspectionObjects::new(self, &common).ok());
                    if let Some(mut helper) = helper {
                        let (verify_res, plan_res) = std::thread::scope(|scope| {
                            let handle =
                                std::thread::Builder::new().spawn_scoped(scope, move || {
                                    let _guard = crate::fsx::enter_io_scope(io);
                                    let res = verify_chunk(&mut helper, right_slice);
                                    (res, crate::store::hotpath_counters())
                                });
                            let r1 = verify_chunk(&mut objects, left_slice);
                            let p = Self::plan_trees(hash, &files);
                            let r2 = match handle {
                                Ok(h) => match h.join() {
                                    Ok((res, counters)) => {
                                        crate::store::add_scan_work(&counters);
                                        res
                                    }
                                    Err(_) => Err(Error::UnsupportedCapability(
                                        "merge-tree verify worker failed",
                                    )),
                                },
                                Err(_) => verify_chunk(&mut objects, right_slice),
                            };
                            (r1.and(r2), p)
                        });
                        verify_res?;
                        plan_res?
                    } else {
                        verify_chunk(&mut objects, &checked_vec)?;
                        Self::plan_trees(hash, &files)?
                    }
                }
                #[cfg(not(unix))]
                unreachable!()
            } else {
                let ids = checked_vec.iter().map(|&(id, _)| id).collect::<Vec<_>>();
                let mut headers = Default::default();
                objects.batch_headers(&ids, &mut headers)?;
                for (id, directory) in checked_vec {
                    let expected = if directory {
                        ObjectKind::Tree
                    } else {
                        ObjectKind::Blob
                    };
                    let actual = headers[&id].0;
                    if actual != expected {
                        return Err(Error::UnexpectedKind { expected, actual });
                    }
                }
                Self::plan_trees(self.object_hash(), &files)?
            }
        } else {
            Self::plan_trees(self.object_hash(), &files)?
        };
        let mut trees = trees;
        if !known_trees.is_empty() {
            trees.objects.retain(|(id, _)| !known_trees.contains(id));
        }
        // Intermediate blobs stay virtual unless the output tree or a
        // reported conflict stage actually names them.
        let mut needed_blobs = BTreeSet::new();
        if !plan.blobs.is_empty() {
            for &(_, mode, id) in &files {
                if mode != 0o160000 && mode != DIRECTORY && plan.blobs.contains_key(&id) {
                    needed_blobs.insert(id);
                }
            }
            needed_blobs.extend(plan.conflicts.values().flat_map(|stages| {
                [stages.base, stages.ours, stages.theirs]
                    .into_iter()
                    .flatten()
                    .filter(|leaf| leaf.mode != 0o160000)
                    .map(|leaf| ObjectId::from(leaf.oid))
            }));
            self.install_prepared(
                &common,
                plan.blobs
                    .iter()
                    .filter(|(id, _)| needed_blobs.contains(*id))
                    .map(|(&id, data)| (id, ObjectKind::Blob, data.as_slice())),
            )?;
        }
        self.write_planned_trees(&common, &trees)?;
        Ok(MergeTree {
            id: trees.root,
            conflicts: plan.conflicts,
            messages: plan.messages,
        })
    }

    fn plan_merge(
        &self,
        objects: &mut InspectionObjects,
        ctx: &MergeContext,
        inputs: MergeInputs<'_>,
        mut blobs: Pending,
    ) -> Result<MergePlan, Error> {
        let MergeInputs {
            mut base,
            mut left,
            mut right,
            ours,
            theirs,
            base_label,
            depth,
        } = inputs;
        let style = ctx.style;
        let info = ctx.info_attrs.as_deref();
        const BLOB_CACHE_LIMIT: usize = 32 * 1024 * 1024;
        let mut blob_cache: std::collections::HashMap<ObjectId, Vec<u8>> =
            std::collections::HashMap::new();
        let mut blob_cache_bytes = 0usize;
        let read_cached = |objects: &mut InspectionObjects,
                           blobs: &Pending,
                           cache: &mut std::collections::HashMap<ObjectId, Vec<u8>>,
                           cache_bytes: &mut usize,
                           id: ObjectId|
         -> Result<Vec<u8>, Error> {
            if let Some(data) = cache.get(&id) {
                return Ok(data.clone());
            }
            let data = pending_blob(objects, blobs, id)?;
            if cache_bytes.saturating_add(data.len()) <= BLOB_CACHE_LIMIT {
                *cache_bytes = cache_bytes.saturating_add(data.len());
                cache.insert(id, data.clone());
            }
            Ok(data)
        };
        let mut renames = directory::renames(
            self,
            &base,
            &left,
            &right,
            ctx.options.rename_threshold,
            |entry| {
                read_cached(
                    objects,
                    &blobs,
                    &mut blob_cache,
                    &mut blob_cache_bytes,
                    entry.id,
                )
            },
        )?;
        // A relocation can introduce a path inside a directory that was
        // identical in all three inputs. Expose its occupants before deciding
        // whether the destination is free and before reading its attributes.
        let mut expanded = false;
        for movement in &renames.moves {
            for dir in
                super::branch::parents(&movement.to).chain(std::iter::once(movement.to.as_slice()))
            {
                if let Some(leaf) = base.get(dir).filter(|entry| entry.mode == DIRECTORY) {
                    let contents = snapshot(self, objects, leaf.oid.into())?;
                    for tree in [&mut base, &mut left, &mut right] {
                        tree.remove(dir);
                        tree.extend(
                            contents
                                .iter()
                                .map(|(name, entry)| (super::branch::join(dir, name), *entry)),
                        );
                    }
                    expanded = true;
                    break;
                }
            }
        }
        if expanded {
            renames = directory::renames(
                self,
                &base,
                &left,
                &right,
                ctx.options.rename_threshold,
                |entry| {
                    read_cached(
                        objects,
                        &blobs,
                        &mut blob_cache,
                        &mut blob_cache_bytes,
                        entry.id,
                    )
                },
            )?;
        }
        // Load `.gitattributes` blobs lazily only if a 3-way blob merge runs.
        let attr_entries: Vec<(Vec<u8>, ObjectId)> = left
            .iter()
            .filter(|(path, leaf)| {
                path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes")
                    && matches!(leaf.mode, 0o100644 | 0o100755)
            })
            .map(|(path, leaf)| (path.clone(), leaf.oid.into()))
            .collect();
        let mut attribute_files: Option<BTreeMap<Vec<u8>, Vec<u8>>> = None;
        fn load_attrs<'a>(
            cache: &'a mut Option<BTreeMap<Vec<u8>, Vec<u8>>>,
            attr_entries: &[(Vec<u8>, ObjectId)],
            objects: &mut InspectionObjects,
            blobs: &Pending,
        ) -> Result<&'a BTreeMap<Vec<u8>, Vec<u8>>, Error> {
            if cache.is_none() {
                let mut map = BTreeMap::new();
                for (path, id) in attr_entries {
                    let data = pending_blob(objects, blobs, *id)?;
                    if data.len() > 8 * 1024 * 1024 {
                        return Err(WorkflowError::Limit("merge attributes").into());
                    }
                    map.insert(path.clone(), data);
                }
                *cache = Some(map);
            }
            cache
                .as_ref()
                .ok_or(Error::Injected("missing merge attributes"))
        }
        let labels = [ours.as_ref(), theirs.as_ref()];
        let mut virtual_bytes: usize = blobs.values().map(Vec::len).sum();
        let mut aligned = align(
            [&mut base, &mut left, &mut right],
            &renames,
            labels,
            depth,
            |attr_path, label_paths, fallback, stages| match resolve_path(self, attr_path, stages)?
            {
                EntryPlan::Resolved(Some(leaf)) => Ok(((leaf, leaf), false)),
                EntryPlan::Resolved(None) => Ok((fallback, false)),
                EntryPlan::Unmerged(_) => Ok((fallback, true)),
                EntryPlan::MergeBlob { mode, .. } => {
                    let [old, ours_bytes, theirs_bytes] = [stages.base, stages.ours, stages.theirs]
                        .map(|leaf| {
                            leaf.map(|leaf| {
                                let id: ObjectId = leaf.oid.into();
                                if let Some(data) = blob_cache.get(&id) {
                                    Ok(data.clone())
                                } else {
                                    pending_blob(objects, &blobs, id)
                                }
                            })
                            .transpose()
                        });
                    let mut old = old?.unwrap_or_default();
                    let mut ours_bytes = ours_bytes?.unwrap_or_default();
                    let mut theirs_bytes = theirs_bytes?.unwrap_or_default();
                    let attr_map =
                        load_attrs(&mut attribute_files, &attr_entries, objects, &blobs)?;
                    let attrs = attributes::from_snapshot(attr_path, false, info, |name| {
                        attr_map.get(name).map(Vec::as_slice)
                    })?;
                    if let Some(config) = ctx.conversion {
                        renormalize_blobs(
                            config,
                            &attrs,
                            [&mut old, &mut ours_bytes, &mut theirs_bytes],
                        )?;
                    }
                    let driver = self.merge_driver(&attrs)?;
                    let options = merge::BlobOptions {
                        favor: if depth == 0 {
                            ctx.favor
                        } else {
                            merge::Favor::None
                        },
                        space: ctx.options.space,
                        marker_width: 7 + 2 * depth + 1,
                    };
                    let [ours_label, ancestor, theirs_label] =
                        collision_labels(label_paths, labels, base_label);
                    let merge_labels = merge::MergeLabels {
                        ours: &ours_label,
                        base: &ancestor,
                        theirs: &theirs_label,
                    };
                    let algorithm = ctx.diff_algorithm.or_else(|| {
                        ctx.options
                            .patience
                            .then_some(crate::diff_options::DiffAlgorithm::Patience)
                    });
                    let outcome = driver
                        .apply(options, &ours_bytes, &theirs_bytes, |options| {
                            if algorithm == Some(crate::diff_options::DiffAlgorithm::Patience) {
                                super::merge::patience_merge(
                                    [&old, &ours_bytes, &theirs_bytes],
                                    merge_labels,
                                    style,
                                    options,
                                )
                            } else {
                                super::merge::lines::blob_with_algorithm(
                                    &old,
                                    &ours_bytes,
                                    &theirs_bytes,
                                    merge_labels,
                                    style,
                                    options,
                                    algorithm,
                                )
                            }
                        })
                        .map_err(|_| WorkflowError::Limit("three-way line merge work"))?;
                    let conflicted = matches!(outcome, BlobPlan::Conflict(_));
                    match outcome {
                        BlobPlan::Clean(data) | BlobPlan::Conflict(data) => {
                            let id = hash_object(self.object_hash(), ObjectKind::Blob, &data)?;
                            if depth > 0 && !blobs.contains_key(&id) {
                                virtual_bytes = virtual_bytes.saturating_add(data.len());
                                if virtual_bytes > MAX_VIRTUAL_BYTES {
                                    return Err(WorkflowError::Limit("virtual merge bytes").into());
                                }
                            }
                            blobs.insert(id, data);
                            let leaf = Leaf {
                                oid: id.oid(),
                                mode,
                            };
                            Ok(((leaf, leaf), conflicted))
                        }
                        BlobPlan::BinaryConflict => {
                            let fallback = if depth > 0
                                && let Some(base) = stages.base
                            {
                                let leaf = Leaf {
                                    oid: base.oid,
                                    mode,
                                };
                                (leaf, leaf)
                            } else {
                                fallback
                            };
                            Ok((fallback, true))
                        }
                    }
                }
            },
        )?;
        if depth == 0 {
            aligned.split_types([&base, &left, &right], left.keys(), labels, None)?;
        }
        let mut plan = MergePlan {
            tree: aligned.tree,
            conflicts: aligned.conflicts,
            messages: aligned.messages,
            blobs,
        };
        let paths: BTreeSet<_> = base
            .keys()
            .chain(left.keys())
            .chain(right.keys())
            .map(Vec::as_slice)
            .collect();
        struct BlobMergeJob<'b> {
            path: &'b [u8],
            stages: Stages,
            base_leaf: Option<Leaf>,
            mode: u32,
            old: Vec<u8>,
            left: Vec<u8>,
            right: Vec<u8>,
            driver: MergeDriver,
            options: merge::BlobOptions,
            ours_label: Cow<'b, [u8]>,
            ancestor_label: Cow<'b, [u8]>,
            theirs_label: Cow<'b, [u8]>,
        }

        enum PathAction<'b> {
            Resolved(&'b [u8], Stages, Option<Leaf>),
            Unmerged(&'b [u8], Stages, Option<Leaf>),
            MergeBlob(usize),
        }

        let algorithm = ctx.diff_algorithm.or_else(|| {
            ctx.options
                .patience
                .then_some(crate::diff_options::DiffAlgorithm::Patience)
        });
        let ignore_cr_at_eol = ctx.options.ignore_cr_at_eol;
        let hash_kind = self.object_hash();
        let run_merge_job =
            |job: &BlobMergeJob<'_>| -> Result<(BlobPlan, Option<ObjectId>), Error> {
                let merge_labels = merge::MergeLabels {
                    ours: &job.ours_label,
                    base: &job.ancestor_label,
                    theirs: &job.theirs_label,
                };
                let outcome = job
                    .driver
                    .apply(job.options, &job.left, &job.right, |options| {
                        super::merge::lines::blob_with_algorithm_and_cr(
                            [&job.old, &job.left, &job.right],
                            merge_labels,
                            style,
                            options,
                            algorithm,
                            ignore_cr_at_eol,
                        )
                    })
                    .map_err(|_| WorkflowError::Limit("three-way line merge work"))?;
                let id = match &outcome {
                    BlobPlan::Clean(data) | BlobPlan::Conflict(data) => {
                        Some(hash_object(hash_kind, ObjectKind::Blob, data)?)
                    }
                    BlobPlan::BinaryConflict => None,
                };
                Ok((outcome, id))
            };

        type BlobMergeChunk = Vec<(usize, BlobPlan, Option<ObjectId>)>;
        const MERGE_BATCH_BYTES: usize = 32 * 1024 * 1024;
        let mut actions: Vec<PathAction<'_>> = Vec::new();
        let mut merge_jobs: Vec<BlobMergeJob<'_>> = Vec::new();
        let mut pending_merge_bytes = 0usize;

        let flush_batch = |actions: &mut Vec<PathAction<'_>>,
                           merge_jobs: &mut Vec<BlobMergeJob<'_>>,
                           pending_merge_bytes: &mut usize,
                           plan: &mut MergePlan,
                           virtual_bytes: &mut usize|
         -> Result<(), Error> {
            let mut merge_outcomes: Vec<Option<(BlobPlan, Option<ObjectId>)>> =
                (0..merge_jobs.len()).map(|_| None).collect();
            if merge_jobs.len() >= 8 {
                let max_workers = std::env::var("RAYON_NUM_THREADS")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|&n| n > 0)
                    .unwrap_or_else(|| {
                        std::thread::available_parallelism()
                            .map(usize::from)
                            .unwrap_or(1)
                    })
                    .clamp(1, 8);
                let workers = (merge_jobs.len() / 4).clamp(1, max_workers);
                let chunk_size = merge_jobs.len().div_ceil(workers);
                let jobs_ref = merge_jobs.as_slice();
                let mut results: Vec<Result<BlobMergeChunk, Error>> = Vec::with_capacity(workers);
                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for (chunk_idx, chunk) in jobs_ref.chunks(chunk_size).enumerate() {
                        let base_idx = chunk_idx * chunk_size;
                        handles.push(scope.spawn(move || {
                            let mut out = Vec::with_capacity(chunk.len());
                            for (off, job) in chunk.iter().enumerate() {
                                let (outcome, id) = run_merge_job(job)?;
                                out.push((base_idx + off, outcome, id));
                            }
                            Ok::<_, Error>(out)
                        }));
                    }
                    for handle in handles {
                        results.push(handle.join().unwrap_or_else(|_| {
                            Err(Error::Injected("merge-tree worker panicked"))
                        }));
                    }
                });
                for chunk in results {
                    for (idx, outcome, id) in chunk? {
                        merge_outcomes[idx] = Some((outcome, id));
                    }
                }
            } else {
                for (idx, job) in merge_jobs.iter().enumerate() {
                    merge_outcomes[idx] = Some(run_merge_job(job)?);
                }
            }

            for action in actions.drain(..) {
                match action {
                    PathAction::Resolved(path, stages, leaf) => {
                        if aligned.nested_conflicts.contains(path) {
                            plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                        }
                        if let Some(leaf) = leaf {
                            plan.tree.insert(path.to_vec(), leaf);
                        }
                    }
                    PathAction::Unmerged(path, stages, leaf) => {
                        plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                        if let Some(leaf) = leaf {
                            plan.tree.insert(path.to_vec(), leaf);
                        }
                    }
                    PathAction::MergeBlob(job_idx) => {
                        let job = &merge_jobs[job_idx];
                        let path = job.path;
                        let stages = job.stages;
                        let base_leaf = job.base_leaf;
                        let mode = job.mode;
                        let (outcome, hashed_id) = merge_outcomes[job_idx]
                            .take()
                            .ok_or(Error::Injected("missing merge-tree blob outcome"))?;
                        if outcome == BlobPlan::BinaryConflict {
                            plan.messages.push(message(
                                path,
                                "CONFLICT (binary)",
                                &[
                                    b"warning: Cannot merge binary files: ",
                                    path,
                                    b" (",
                                    ours.as_ref(),
                                    b" vs. ",
                                    theirs.as_ref(),
                                    b")",
                                ],
                            ));
                        }
                        plan.messages.push(message(
                            path,
                            "Auto-merging",
                            &[b"Auto-merging ", path],
                        ));
                        let mode_conflict = base_leaf.is_none()
                            && matches!((stages.ours, stages.theirs), (Some(a), Some(b)) if a.mode != b.mode);
                        let conflicted = matches!(outcome, BlobPlan::Conflict(_))
                            || mode_conflict
                            || aligned.force_conflict.contains(path)
                            || aligned.nested_conflicts.contains(path);
                        let result = match outcome {
                            BlobPlan::Clean(data) | BlobPlan::Conflict(data) => {
                                if conflicted {
                                    plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                                }
                                let id =
                                    hashed_id.ok_or(Error::Injected("missing merged blob id"))?;
                                if depth > 0 && !plan.blobs.contains_key(&id) {
                                    *virtual_bytes = virtual_bytes.saturating_add(data.len());
                                    if *virtual_bytes > MAX_VIRTUAL_BYTES {
                                        return Err(
                                            WorkflowError::Limit("virtual merge bytes").into()
                                        );
                                    }
                                }
                                plan.blobs.insert(id, data);
                                Some(Leaf {
                                    oid: id.oid(),
                                    mode,
                                })
                            }
                            BlobPlan::BinaryConflict => {
                                plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                                if depth > 0 {
                                    if let Some(base) = base_leaf {
                                        Some(Leaf {
                                            oid: base.oid,
                                            mode,
                                        })
                                    } else {
                                        // Binary add/add in a virtual merge base
                                        // uses the empty blob at the merged mode.
                                        let id = hash_object(hash_kind, ObjectKind::Blob, &[])?;
                                        plan.blobs.entry(id).or_default();
                                        Some(Leaf {
                                            oid: id.oid(),
                                            mode,
                                        })
                                    }
                                } else {
                                    // A binary conflict keeps our bytes, but the mode merges independently.
                                    stages.ours.map(|leaf| Leaf { mode, ..leaf })
                                }
                            }
                        };
                        if let Some(leaf) = result {
                            plan.tree.insert(path.to_vec(), leaf);
                        }
                    }
                }
            }
            merge_jobs.clear();
            *pending_merge_bytes = 0;
            Ok(())
        };

        for path in &paths {
            let stages = Stages {
                base: base.get(*path).copied(),
                ours: left.get(*path).copied(),
                theirs: right.get(*path).copied(),
            };
            if plan.conflicts.contains_key(*path) {
                continue;
            }
            match resolve_path(self, path, stages)? {
                EntryPlan::Resolved(leaf) => {
                    actions.push(PathAction::Resolved(path, stages, leaf));
                }
                EntryPlan::Unmerged(_) => {
                    let leaf = if depth > 0 {
                        // Identical regular-file content with differing
                        // executable bits (whether add/add or replacing a
                        // non-regular base) keeps the first virtual branch's
                        // mode, matching Git's virtual base.
                        if regular_base(stages).is_none()
                            && let (Some(a), Some(b)) = (stages.ours, stages.theirs)
                            && a.oid == b.oid
                            && is_regular_file(a.mode)
                            && is_regular_file(b.mode)
                        {
                            Some(a)
                        } else {
                            stages.base
                        }
                    } else {
                        stages.ours.or(stages.theirs)
                    };
                    actions.push(PathAction::Unmerged(path, stages, leaf));
                }
                EntryPlan::MergeBlob { mode, .. } => {
                    let base_leaf = regular_base(stages);
                    let [old, left_data, right_data] =
                        [base_leaf, stages.ours, stages.theirs].map(|leaf| {
                            leaf.map(|leaf| {
                                let id: ObjectId = leaf.oid.into();
                                if let Some(data) = blob_cache.get(&id) {
                                    Ok(data.clone())
                                } else {
                                    pending_blob(objects, &plan.blobs, id)
                                }
                            })
                            .transpose()
                        });
                    let mut old = old?.unwrap_or_default();
                    let mut left_data = left_data?.unwrap_or_default();
                    let mut right_data = right_data?.unwrap_or_default();
                    let attr_map =
                        load_attrs(&mut attribute_files, &attr_entries, objects, &plan.blobs)?;
                    let attrs = attributes::from_snapshot(path, false, info, |name| {
                        attr_map.get(name).map(Vec::as_slice)
                    })?;
                    if let Some(config) = ctx.conversion {
                        renormalize_blobs(
                            config,
                            &attrs,
                            [&mut old, &mut left_data, &mut right_data],
                        )?;
                    }
                    let mut driver = self.merge_driver(&attrs)?;
                    if base_leaf.is_none()
                        && [&left_data, &right_data]
                            .iter()
                            .any(|data| data.iter().take(8000).copied().any(merge::binary_byte))
                    {
                        driver = MergeDriver::Binary;
                    }
                    let options = merge::BlobOptions {
                        favor: if depth == 0 {
                            ctx.favor
                        } else {
                            merge::Favor::None
                        },
                        space: ctx.options.space,
                        marker_width: 7 + 2 * depth,
                    };
                    let [ours_label, ancestor_label, theirs_label] =
                        aligned.marker_paths.labels(path, labels, base_label);
                    let job_bytes = old
                        .len()
                        .saturating_add(left_data.len())
                        .saturating_add(right_data.len());
                    if !merge_jobs.is_empty()
                        && pending_merge_bytes.saturating_add(job_bytes) > MERGE_BATCH_BYTES
                    {
                        flush_batch(
                            &mut actions,
                            &mut merge_jobs,
                            &mut pending_merge_bytes,
                            &mut plan,
                            &mut virtual_bytes,
                        )?;
                    }
                    let job_idx = merge_jobs.len();
                    pending_merge_bytes = pending_merge_bytes.saturating_add(job_bytes);
                    merge_jobs.push(BlobMergeJob {
                        path,
                        stages,
                        base_leaf,
                        mode,
                        old,
                        left: left_data,
                        right: right_data,
                        driver,
                        options,
                        ours_label,
                        ancestor_label,
                        theirs_label,
                    });
                    actions.push(PathAction::MergeBlob(job_idx));
                    if pending_merge_bytes >= MERGE_BATCH_BYTES {
                        flush_batch(
                            &mut actions,
                            &mut merge_jobs,
                            &mut pending_merge_bytes,
                            &mut plan,
                            &mut virtual_bytes,
                        )?;
                    }
                }
            }
        }
        drop(blob_cache);
        flush_batch(
            &mut actions,
            &mut merge_jobs,
            &mut pending_merge_bytes,
            &mut plan,
            &mut virtual_bytes,
        )?;

        // A path one side added under a directory the other side renamed
        // follows `merge.directoryRenames`, as in `merge`. Directory rename
        // moves are disabled inside recursive virtual merge bases.
        if depth == 0 {
            for movement in renames.moves {
                if !movement.relocate(&mut plan.tree, &mut plan.conflicts) {
                    continue;
                }
                plan.messages
                    .push(location_message(&movement, labels, None));
            }
        }

        let collisions = merge::file_directory_conflicts(plan.tree.keys().map(Vec::as_slice))
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        for path in collisions {
            let leaf = plan
                .tree
                .remove(&path)
                .ok_or(WorkflowError::Malformed("merge-tree file/directory plan"))?;
            let stages = plan.conflicts.remove(&path).unwrap_or(Stages {
                base: base.get(&path).copied(),
                ours: left.get(&path).copied(),
                theirs: right.get(&path).copied(),
            });
            let source = if stages.ours.is_some() { ours } else { theirs };
            let tag = source
                .iter()
                .map(|&byte| if byte == b'/' { b'_' } else { byte })
                .collect::<Vec<_>>();
            let stem = [path.as_slice(), b"~", &tag].concat();
            let sibling = (0..1000)
                .map(|suffix| {
                    if suffix == 0 {
                        stem.clone()
                    } else {
                        [stem.as_slice(), format!("_{suffix}").as_bytes()].concat()
                    }
                })
                .find(|candidate| {
                    let prefix = [candidate.as_slice(), b"/"].concat();
                    !paths.contains(candidate.as_slice())
                        && !plan.tree.contains_key(candidate)
                        && !paths
                            .range(prefix.as_slice()..)
                            .next()
                            .is_some_and(|path| path.starts_with(&prefix))
                })
                .ok_or(WorkflowError::Limit("merge-tree conflict names"))?;
            plan.tree.insert(sibling.clone(), leaf);
            let mut info = message(
                &sibling,
                "CONFLICT (file/directory)",
                &[
                    b"CONFLICT (file/directory): directory in the way of ",
                    &path,
                    b" from ",
                    source.as_ref(),
                    b"; moving it to ",
                    &sibling,
                    b" instead.",
                ],
            );
            info.paths.push(path.clone());
            plan.messages.push(info);
            if stages.base.is_some() {
                plan.conflict(&sibling, stages, ours.as_ref(), theirs.as_ref());
            }
            plan.conflicts.insert(sibling, stages);
        }
        Ok(plan)
    }
}

#[derive(Default)]
pub(super) struct Alignment {
    pub(super) tree: Tree,
    pub(super) conflicts: BTreeMap<Vec<u8>, Stages>,
    pub(super) messages: Vec<MergeTreeMessage>,
    pub(super) marker_paths: MarkerPaths,
    pub(super) force_conflict: BTreeSet<Vec<u8>>,
    pub(super) nested_conflicts: BTreeSet<Vec<u8>>,
}

/// Alignment moves all entries to the destination. Markers still name the
/// original paths when the two tips disagree about the file's name.
#[derive(Default)]
pub(super) struct MarkerPaths(BTreeMap<Vec<u8>, RenameSource>);

impl MarkerPaths {
    pub(super) fn labels<'a>(
        &self,
        path: &[u8],
        [ours, theirs]: [&'a [u8]; 2],
        base: &'a [u8],
    ) -> [Cow<'a, [u8]>; 3] {
        let labels = [ours, base, theirs];
        let Some(source) = self.0.get(path) else {
            return labels.map(Cow::Borrowed);
        };
        let old = source.from.as_slice();
        let paths = if source.left {
            [path, old, old]
        } else {
            [old, old, path]
        };
        [0, 1, 2].map(|i| Cow::Owned([labels[i], b":", paths[i]].concat()))
    }
}

pub(super) fn collision_labels(
    paths: [&[u8]; 3],
    [ours, theirs]: [&[u8]; 2],
    base: &[u8],
) -> [Vec<u8>; 3] {
    let labels = [ours, base, theirs];
    [0, 1, 2].map(|i| [labels[i], b":", paths[i]].concat())
}

fn renormalize_blobs(
    config: crate::conversion::Config,
    attrs: &BTreeMap<Vec<u8>, Attribute>,
    blobs: [&mut Vec<u8>; 3],
) -> Result<(), Error> {
    if attrs
        .get(b"filter".as_slice())
        .is_some_and(|filter| *filter != Attribute::Unspecified)
    {
        return Err(Error::UnsupportedCapability(
            "renormalize through a filter driver",
        ));
    }
    let builtin = crate::conversion::Conversion::new(config, attrs)?;
    for bytes in blobs {
        let checked_out = builtin.checkout(std::mem::take(bytes))?;
        let decoded = builtin.encoding.decode(checked_out)?;
        *bytes = builtin.clean(decoded, false, false)?.0;
    }
    Ok(())
}

fn location_message(
    movement: &directory::Movement,
    [ours, theirs]: [&[u8]; 2],
    source: Option<&[u8]>,
) -> MergeTreeMessage {
    let (added, renamed) = if movement.ours {
        (ours, theirs)
    } else {
        (theirs, ours)
    };
    let (from, to) = (movement.from.as_slice(), movement.to.as_slice());
    let (kind, prefix, suggestion): (_, &[u8], &[u8]) = if movement.conflict {
        (
            "CONFLICT (directory rename suggested)",
            b"CONFLICT (file location): ",
            b", suggesting it should perhaps be moved to ",
        )
    } else {
        (
            "Path updated due to directory rename",
            b"Path updated: ",
            b"; moving it to ",
        )
    };
    let action = match source {
        Some(old) => [old, b" renamed to ", from, b" in ", added, b","].concat(),
        None => [from, b" added in ", added].concat(),
    };
    let mut info = message(
        to,
        kind,
        &[
            prefix,
            &action,
            b" inside a directory that was renamed in ",
            renamed,
            suggestion,
            to,
            b".",
        ],
    );
    info.paths.push(movement.from.clone());
    info
}

// Normalize file identities before entry selection in both planners. Only
// split destinations and deletion conflicts need stages outside the usual
// three-way comparison.
pub(super) fn align(
    [base, left, right]: [&mut Tree; 3],
    renames: &Renames,
    [ours, theirs]: [&[u8]; 2],
    depth: usize,
    mut merge_collision: impl FnMut(
        &[u8],
        [&[u8]; 3],
        (Leaf, Leaf),
        Stages,
    ) -> Result<((Leaf, Leaf), bool), Error>,
) -> Result<Alignment, Error> {
    let mut plan = Alignment::default();
    let (left_renames, right_renames) = (&renames.left, &renames.right);
    let sources = left_renames
        .keys()
        .chain(right_renames.keys())
        .collect::<BTreeSet<_>>();

    // Resolve directory moves against the original split destinations.
    // Consuming even one split first can hide an opposing stage at the
    // same destination and turn an add/add into a one-sided conflict.
    let mut relocated = BTreeMap::new();
    let mut collisions = BTreeSet::new();
    if depth == 0 && !renames.moves.is_empty() {
        let mut splits = BTreeMap::new();
        for &from in &sources {
            if let (Some(a), Some(b)) = (left_renames.get(from), right_renames.get(from))
                && a != b
            {
                splits.insert((true, a), from);
                splits.insert((false, b), from);
            }
        }
        for movement in &renames.moves {
            let key = (movement.ours, &movement.from);
            let Some(&from) = splits.get(&key) else {
                continue;
            };
            let (side, other) = if movement.ours {
                (&mut *left, &*right)
            } else {
                (&mut *right, &*left)
            };
            let to = &movement.to;
            let occupied = other.contains_key(to);
            if base.contains_key(to)
                || side.contains_key(to)
                || (occupied && !splits.contains_key(&(!movement.ours, to)))
            {
                continue;
            }
            if let Some(leaf) = side.remove(&movement.from) {
                side.insert(to.clone(), leaf);
                relocated.insert(key, to);
                plan.messages
                    .push(location_message(movement, [ours, theirs], Some(from)));
                if occupied {
                    collisions.insert(to);
                    plan.marker_paths.0.insert(
                        to.clone(),
                        RenameSource {
                            from: movement.from.clone(),
                            left: !movement.ours,
                        },
                    );
                }
            }
        }
    }
    for from in sources {
        let old = base[from];
        match (left_renames.get(from), right_renames.get(from)) {
            (Some(a), Some(b)) if a != b => {
                let a = relocated.get(&(true, a)).copied().unwrap_or(a);
                let b = relocated.get(&(false, b)).copied().unwrap_or(b);
                base.remove(from);
                plan.conflicts.insert(
                    from.clone(),
                    Stages {
                        base: Some(old),
                        ours: None,
                        theirs: None,
                    },
                );
                if let (Some(&a_leaf), Some(&b_leaf)) = (left.get(a), right.get(b)) {
                    let stages = Stages {
                        base: Some(old),
                        ours: Some(a_leaf),
                        theirs: Some(b_leaf),
                    };
                    let fallback = if depth > 0 {
                        (old, old)
                    } else {
                        (a_leaf, b_leaf)
                    };
                    let ((merged_a, merged_b), _) = merge_collision(
                        a,
                        [a.as_slice(), from.as_slice(), b.as_slice()],
                        fallback,
                        stages,
                    )?;
                    // A destination independently added with the same bytes
                    // was already resolved. Keep stage 2 in the tree while
                    // exposing both split-rename stages to the user.
                    if depth == 0 {
                        for (path, same, ours, theirs) in [
                            (a, right.get(a) == Some(&a_leaf), merged_a, a_leaf),
                            (b, left.get(b) == Some(&b_leaf), b_leaf, merged_b),
                        ] {
                            if same && !collisions.contains(path) {
                                plan.tree.insert(path.clone(), ours);
                                plan.conflicts.insert(
                                    path.clone(),
                                    Stages {
                                        base: None,
                                        ours: Some(ours),
                                        theirs: Some(theirs),
                                    },
                                );
                            }
                        }
                    }
                    left.insert(a.clone(), merged_a);
                    right.insert(b.clone(), merged_b);
                }
                // Leave an occupied split destination in both sides so the
                // main loop runs its add/add content merge there.
                if !right.contains_key(a) {
                    let leaf = left.remove(a);
                    plan.conflicts.insert(
                        a.clone(),
                        Stages {
                            base: None,
                            ours: leaf,
                            theirs: None,
                        },
                    );
                    if let Some(leaf) = leaf {
                        plan.tree.insert(a.clone(), leaf);
                    }
                }
                if !left.contains_key(b) {
                    let leaf = right.remove(b);
                    plan.conflicts.insert(
                        b.clone(),
                        Stages {
                            base: None,
                            ours: None,
                            theirs: leaf,
                        },
                    );
                    if let Some(leaf) = leaf {
                        plan.tree.insert(b.clone(), leaf);
                    }
                }
                let mut message = message(
                    from,
                    "CONFLICT (rename/rename)",
                    &[
                        b"CONFLICT (rename/rename): ",
                        from,
                        b" renamed to ",
                        a,
                        b" in ",
                        ours,
                        b" and to ",
                        b,
                        b" in ",
                        theirs,
                        b".",
                    ],
                );
                message.paths.extend([a.clone(), b.clone()]);
                plan.messages.push(message);
            }
            (Some(to), Some(_)) => {
                base.remove(from);
                base.insert(to.clone(), old);
            }
            (Some(to), None) | (None, Some(to)) => {
                let renamed_left = left_renames.contains_key(from);
                let (moved, other) = if renamed_left {
                    (&mut *left, &mut *right)
                } else {
                    (&mut *right, &mut *left)
                };
                base.remove(from);
                let source = other.remove(from);
                if other.contains_key(to) {
                    // Rename/add and two sources converging on one name
                    // are add/add at the destination. Carry edits from
                    // the old name, running a nested three-way merge when
                    // both sides modified the renamed file. If the other
                    // side deleted the renamed source, keep the destination
                    // unmerged whenever the two sides differ.
                    if source.is_none() {
                        plan.force_conflict.insert(to.clone());
                    }
                    if let Some(modified) = source.filter(|entry| *entry != old) {
                        if moved.get(to) == Some(&old) {
                            moved.insert(to.clone(), modified);
                        } else if let Some(&renamed) = moved.get(to) {
                            let stages = Stages {
                                base: Some(old),
                                ours: Some(if renamed_left { renamed } else { modified }),
                                theirs: Some(if renamed_left { modified } else { renamed }),
                            };
                            let label_paths = if renamed_left {
                                [to.as_slice(), from.as_slice(), from.as_slice()]
                            } else {
                                [from.as_slice(), from.as_slice(), to.as_slice()]
                            };
                            let ((merged, _), conflicted) =
                                merge_collision(to, label_paths, (renamed, renamed), stages)?;
                            if conflicted {
                                plan.nested_conflicts.insert(to.clone());
                                let mut info = message(
                                    to,
                                    "CONFLICT (rename involved in collision)",
                                    &[
                                        b"CONFLICT (rename involved in collision): rename of ",
                                        from,
                                        b" -> ",
                                        to,
                                        b" has content conflicts AND collides with another path; this may result in nested conflict markers.",
                                    ],
                                );
                                info.paths.push(from.clone());
                                plan.messages.push(info);
                            }
                            plan.messages.push(message(
                                from,
                                "Auto-merging",
                                &[b"Auto-merging ", from],
                            ));
                            moved.insert(to.clone(), merged);
                        }
                    }
                } else if let Some(entry) = source {
                    if entry != old {
                        plan.marker_paths.0.insert(
                            to.clone(),
                            RenameSource {
                                from: from.clone(),
                                left: renamed_left,
                            },
                        );
                    }
                    base.insert(to.clone(), old);
                    other.insert(to.clone(), entry);
                } else {
                    let stages = Stages {
                        base: Some(old),
                        ours: left.get(to).copied(),
                        theirs: right.get(to).copied(),
                    };
                    plan.conflicts.insert(to.clone(), stages);
                    let leaf = if depth > 0 {
                        old
                    } else {
                        stages
                            .ours
                            .or(stages.theirs)
                            .ok_or(WorkflowError::Malformed("missing rename destination"))?
                    };
                    plan.tree.insert(to.clone(), leaf);
                    plan.messages.push(rename_delete(
                        to,
                        &RenameSource {
                            from: from.clone(),
                            left: renamed_left,
                        },
                        ours,
                        theirs,
                    ));
                }
            }
            (None, None) => {}
        }
    }
    Ok(plan)
}

impl Alignment {
    /// `changed` has to cover the paths where `right` differs from `base`.
    pub(super) fn split_types<'a>(
        &mut self,
        [base, left, right]: [&Tree; 3],
        changed: impl IntoIterator<Item = &'a Vec<u8>>,
        [ours, theirs]: [&[u8]; 2],
        wt: Option<&crate::fsx::Anchor>,
    ) -> Result<(), Error> {
        for path in changed {
            let (Some(&a), Some(&b)) = (left.get(path), right.get(path)) else {
                continue;
            };
            let old = base.get(path).copied();
            if !matches!(
                (a.mode, b.mode),
                (0o120000, 0o100644 | 0o100755) | (0o100644 | 0o100755, 0o120000)
            ) || old == Some(a)
                || old == Some(b)
            {
                continue;
            }
            // A symlink keeps the original name. The regular file, including
            // its matching base stage, moves to a free sibling.
            let regular_left = a.mode != 0o120000;
            let label = if regular_left { ours } else { theirs };
            let tag: Vec<u8> = label
                .iter()
                .map(|&c| if c == b'/' { b'_' } else { c })
                .collect();
            let stem = [path.as_slice(), b"~", &tag].concat();
            let mut sibling = stem.clone();
            for n in 1..=1001 {
                let prefix = [sibling.as_slice(), b"/"].concat();
                if ![base, left, right, &self.tree].iter().any(|tree| {
                    tree.contains_key(&sibling)
                        || tree
                            .range(prefix.clone()..)
                            .next()
                            .is_some_and(|(p, _)| p.starts_with(&prefix))
                }) && wt
                    .map(|root| root.lstat(&sibling))
                    .transpose()?
                    .flatten()
                    .is_none()
                {
                    break;
                }
                if n > 1000 {
                    return Err(WorkflowError::Limit("distinct type conflict names").into());
                }
                sibling = [stem.as_slice(), format!("_{n}").as_bytes()].concat();
            }
            for (name, left_side) in [(path, !regular_left), (&sibling, regular_left)] {
                let leaf = if left_side { a } else { b };
                self.tree.insert(name.clone(), leaf);
                self.conflicts.insert(
                    name.clone(),
                    Stages {
                        base: old
                            .filter(|entry| (entry.mode == 0o120000) == (leaf.mode == 0o120000)),
                        ours: left_side.then_some(leaf),
                        theirs: (!left_side).then_some(leaf),
                    },
                );
            }
            let mut info = message(
            path,
            "CONFLICT (distinct modes)",
            &[
                b"CONFLICT (distinct types): ",
                path,
                b" had different types on each side; renamed one of them so each can be recorded somewhere.",
            ],
        );
            info.paths.push(sibling);
            self.messages.push(info);
        }
        Ok(())
    }
}

// With different executable bits on two added files, preserve the index
// modes but still merge their contents using our mode in the worktree.
// A divergent parent history can still record a linear child history.
// Only the child object store can establish ancestry of a gitlink.
pub(super) fn resolve_path(
    repo: &Repository,
    path: &[u8],
    stages: Stages,
) -> Result<EntryPlan, Error> {
    let plan = resolve_entry(stages);
    let (EntryPlan::Unmerged(_), Some(base), Some(left), Some(right)) =
        (plan, stages.base, stages.ours, stages.theirs)
    else {
        return Ok(plan);
    };
    if [base, left, right]
        .iter()
        .any(|entry| entry.mode != crate::submodule::GITLINK)
    {
        return Ok(plan);
    }
    let Some(child) = repo.gitlink_repository(path)? else {
        return Ok(plan);
    };
    let [base_id, ours, theirs] = [base, left, right].map(|entry| ObjectId::from(entry.oid));
    for id in [base_id, ours, theirs] {
        if !child.has_module_commit(id)? {
            return Ok(plan);
        }
    }
    let common = child.integration_bases(ours, theirs)?;
    let (ancestor, descendant) = if common == [ours] {
        (ours, right)
    } else if common == [theirs] {
        (theirs, left)
    } else {
        return Ok(plan);
    };
    if child.integration_bases(base_id, ancestor)? == [base_id] {
        return Ok(EntryPlan::Resolved(Some(descendant)));
    }
    Ok(plan)
}

fn is_regular_file(mode: u32) -> bool {
    matches!(mode, 0o100644 | 0o100755)
}

pub(super) fn regular_base(stages: Stages) -> Option<Leaf> {
    stages.base.filter(|leaf| is_regular_file(leaf.mode))
}

fn resolve_entry(stages: Stages) -> EntryPlan {
    // When both sides hold regular files with differing content and there is
    // no regular-file base (add/add or both sides replacing a symlink/gitlink),
    // merge their contents against an empty base using our mode.
    if regular_base(stages).is_none()
        && let (Some(a), Some(b)) = (stages.ours, stages.theirs)
        && is_regular_file(a.mode)
        && is_regular_file(b.mode)
        && a.oid != b.oid
    {
        return EntryPlan::MergeBlob {
            mode: a.mode,
            stages,
        };
    }
    merge::resolve_entry(stages)
}

impl MergePlan {
    fn conflict(&mut self, path: &[u8], stages: Stages, ours: &[u8], theirs: &[u8]) {
        self.conflicts.insert(path.to_vec(), stages);
        let info = match (stages.base, stages.ours, stages.theirs) {
            (Some(_), None, Some(_)) => modify_delete(path, ours, theirs),
            (Some(_), Some(_), None) => modify_delete(path, theirs, ours),
            (None, Some(_), Some(_)) => message(
                path,
                "CONFLICT (contents)",
                &[b"CONFLICT (add/add): Merge conflict in ", path],
            ),
            _ => message(
                path,
                "CONFLICT (contents)",
                &[b"CONFLICT (content): Merge conflict in ", path],
            ),
        };
        self.messages.push(info);
    }
}

fn pending_blob(
    objects: &mut InspectionObjects,
    pending: &Pending,
    id: ObjectId,
) -> Result<Vec<u8>, Error> {
    match pending.get(&id) {
        Some(bytes) => Ok(bytes.clone()),
        None => blob(objects, id),
    }
}

const DIRECTORY: u32 = 0o040000;

/// Walk corresponding directories together with a 3-way sorted merge-join.
/// Unchanged files and resolved subtrees stay out of the 3-way BTreeMaps when
/// no directory rename or conflict can touch them.
#[allow(clippy::type_complexity)]
fn merge_snapshots(
    repo: &Repository,
    objects: &mut InspectionObjects,
    roots: [ObjectId; 3],
) -> Result<
    (
        [Tree; 3],
        Vec<(Vec<u8>, Leaf)>,
        BTreeSet<ObjectId>,
        crate::history_filter::IdSet,
    ),
    Error,
> {
    let mut trees = [Tree::new(), Tree::new(), Tree::new()];
    let mut unchanged = Vec::<(Vec<u8>, Leaf)>::new();
    let mut known_trees = BTreeSet::new();
    let mut pending = vec![(Vec::new(), roots.map(Some), 0)];
    let mut left_only = Vec::new();
    let mut right_only = Vec::new();
    let mut both_same = Vec::new();
    let mut need_left = false;
    let mut need_right = false;
    let mut shared_deletion = false;
    let mut left_has_add = false;
    let mut right_has_add = false;
    let mut left_has_del = false;
    let mut right_has_del = false;
    let mut has_potential_conflict = false;
    let mut visited = 0u64;
    let hash = repo.object_hash();
    let policy = crate::bomb_guard::BombGuardPolicy::for_repo(repo)?;
    let mut side_guards = [
        crate::bomb_guard::DagTracker::new(policy, "merge-tree"),
        crate::bomb_guard::DagTracker::new(policy, "merge-tree"),
        crate::bomb_guard::DagTracker::new(policy, "merge-tree"),
    ];
    let mut entry_guard = crate::bomb_guard::DagTracker::new(policy, "merge-tree");
    loop {
        while let Some((dir, ids, depth)) = pending.pop() {
            if depth >= 128 {
                return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
            }
            // Read each distinct tree object at most once and parse its entries.
            let mut raw_bufs: [Option<Vec<u8>>; 3] = [None, None, None];
            let mut source_idx: [Option<usize>; 3] = [None, None, None];
            for side in 0..3 {
                let Some(id) = ids[side] else { continue };
                if let Some(prev) = (0..side).find(|&other| ids[other] == Some(id)) {
                    source_idx[side] = source_idx[prev];
                    continue;
                }
                let (actual, data) = objects.read(id)?;
                if actual != ObjectKind::Tree {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual,
                    });
                }
                known_trees.insert(id);
                raw_bufs[side] = Some(data);
                source_idx[side] = Some(side);
            }
            let decoded_0 = match &raw_bufs[0] {
                Some(data) => crate::inspection::decode_tree(data, hash)?,
                None => Vec::new(),
            };
            let decoded_1 = match &raw_bufs[1] {
                Some(data) => crate::inspection::decode_tree(data, hash)?,
                None => Vec::new(),
            };
            let decoded_2 = match &raw_bufs[2] {
                Some(data) => crate::inspection::decode_tree(data, hash)?,
                None => Vec::new(),
            };
            let slice_for = |idx: Option<usize>| -> &[rgit_kernel::tree::TreeEntry<'_>] {
                match idx {
                    Some(0) => &decoded_0,
                    Some(1) => &decoded_1,
                    Some(2) => &decoded_2,
                    _ => &[],
                }
            };
            let slices = [
                slice_for(source_idx[0]),
                slice_for(source_idx[1]),
                slice_for(source_idx[2]),
            ];
            let mut cursors = [0usize; 3];
            // Validate duplicate-name ordering per tree while performing a
            // sorted 3-way merge-join by entry name.
            // Note: Git tree order sorts directories as `name + '/'`, so a
            // file `foo` and directory `foo` cannot both exist in the same
            // tree, but CAN exist in different sides at slightly different
            // positions relative to `foo-bar`. Group by exact byte name using
            // plain byte order via a small merge buffer ONLY if a name differs
            // in directory-ness; otherwise advance directly in tree order!
            // Fast check: in canonical Git trees, entries are sorted by
            // `tree_key(name, is_dir)`. When advancing by `min(name)`, a
            // directory `foo` sorts after `foo-bar` (because '/' > '-'), so
            // comparing by plain `name` across 3 trees could see `foo` (dir)
            // after `foo-bar`. Using a tiny helper that compares `name` only
            // works when no side has a directory/file mismatch; for full
            // exactness we collect into a Vec sorted by `name` (O(N), no
            // BTreeMap node allocations!) OR advance by `tree_key` and merge
            // D/F pairs.
            let mut total_entries = 0usize;
            for s in &slices {
                total_entries += s.len();
            }
            visited += total_entries as u64;
            let logical_step = slices.iter().map(|s| s.len()).max().unwrap_or(0) as u64;
            entry_guard.charge_entries(logical_step)?;
            if visited > u64::from(u32::MAX) {
                return Err(Error::UnsupportedCapability("tree plumbing entry limit"));
            }
            // Fast-path: 3-way merge-join in Git tree order! Two entries with
            // the same `name` and same `is_dir` have identical tree keys. If a
            // directory `X` on one side and a file `X` on another side ever
            // have an intervening entry `X-foo` between them, fall back to
            // `name_buf` for that rare directory.
            let cmp_key = |a: &rgit_kernel::tree::TreeEntry<'_>,
                           b: &rgit_kernel::tree::TreeEntry<'_>| {
                let a_dir = a.mode == rgit_kernel::tree::TreeMode::Tree;
                let b_dir = b.mode == rgit_kernel::tree::TreeMode::Tree;
                let shared = a.name.len().min(b.name.len());
                match a.name[..shared].cmp(&b.name[..shared]) {
                    std::cmp::Ordering::Equal => {
                        let na = a.name.get(shared).copied().or(a_dir.then_some(b'/'));
                        let nb = b.name.get(shared).copied().or(b_dir.then_some(b'/'));
                        na.cmp(&nb)
                    }
                    other => other,
                }
            };
            // Check whether any entry across the 3 slices has a D/F name
            // collision where `tree_key` differs from `name` order: that can
            // only happen if a name is a directory on one side and a file on
            // another, which we detect if the same name appears twice or if
            // a side has a missing partner whose name could collide. Actually,
            // tracking `pending_df` is trivial: if any non-equal entry is a
            // directory or file with a missing side, collect only the rare
            // non-identical entries into `name_buf` if needed!
            // Even cleaner: merge-join by `tree_key` handles EVERY matching
            // pair `(old == a == b)` directly in O(1) without allocating, and
            // puts ONLY differing entries into `diff_entries` (typically 1-20
            // entries per directory!) so D/F pairs always combine cleanly!
            let mut diff_entries = BTreeMap::<&[u8], [Option<Leaf>; 3]>::new();
            while cursors[0] < slices[0].len()
                || cursors[1] < slices[1].len()
                || cursors[2] < slices[2].len()
            {
                let mut min_side = None;
                for side in 0..3 {
                    if let Some(entry) = slices[side].get(cursors[side]) {
                        min_side = Some(match min_side {
                            None => (side, entry),
                            Some((ms, me)) => {
                                if cmp_key(entry, me) == std::cmp::Ordering::Less {
                                    (side, entry)
                                } else {
                                    (ms, me)
                                }
                            }
                        });
                    }
                }
                let Some((_, min_entry)) = min_side else {
                    break;
                };
                let mut entries: [Option<Leaf>; 3] = [None; 3];
                for side in 0..3 {
                    if let Some(entry) = slices[side].get(cursors[side])
                        && entry.name == min_entry.name
                        && (entry.mode == rgit_kernel::tree::TreeMode::Tree)
                            == (min_entry.mode == rgit_kernel::tree::TreeMode::Tree)
                    {
                        entries[side] = Some(Leaf {
                            mode: crate::inspection::tree_mode_bits(entry.mode),
                            oid: entry.oid,
                        });
                        cursors[side] += 1;
                    }
                }
                let [old, a, b] = entries;
                if let Some(leaf) = old
                    && old == a
                    && a == b
                {
                    let path = super::branch::join(&dir, min_entry.name);
                    crate::inspection::validate_path(&path)?;
                    if leaf.mode == DIRECTORY {
                        known_trees.insert(leaf.oid.into());
                        unchanged.push((path, leaf));
                    } else if min_entry.name == b".gitattributes" {
                        for tree in &mut trees {
                            tree.insert(path.clone(), leaf);
                        }
                    } else {
                        unchanged.push((path, leaf));
                    }
                    continue;
                }
                let slots = diff_entries.entry(min_entry.name).or_default();
                for (side, item) in entries.into_iter().enumerate() {
                    if let Some(leaf) = item {
                        if slots[side].is_some() {
                            return Err(rgit_kernel::KernelError::InvalidTreeOrder.into());
                        }
                        slots[side] = Some(leaf);
                    }
                }
            }
            for (name, entries @ [old, a, b]) in diff_entries {
                let path = super::branch::join(&dir, name);
                crate::inspection::validate_path(&path)?;
                let subtrees = entries.map(|e| {
                    e.filter(|e| e.mode == DIRECTORY)
                        .map(|e| ObjectId::from(e.oid))
                });
                let directory = subtrees.iter().any(Option::is_some);
                let file = entries.iter().flatten().any(|e| e.mode != DIRECTORY);
                if old.is_some() && a.is_none() {
                    left_has_del = true;
                }
                if old.is_some() && b.is_none() {
                    right_has_del = true;
                }
                if old.is_some() && old != a && old != b {
                    if a == b {
                        if a.is_none() {
                            shared_deletion = true;
                        }
                    } else if a.is_none() {
                        need_left = true;
                        if directory {
                            need_right = true;
                            has_potential_conflict = true;
                        }
                    } else if b.is_none() {
                        need_right = true;
                        if directory {
                            need_left = true;
                            has_potential_conflict = true;
                        }
                    } else if file && a.map(|l| l.mode & 0o170000) != b.map(|l| l.mode & 0o170000) {
                        // Distinct file-type conflicts (regular/symlink/gitlink) can generate sibling names.
                        has_potential_conflict = true;
                    }
                }
                if old.is_none() && a.is_some() && b.is_some() && a != b {
                    need_left = true;
                    need_right = true;
                    if file && a.map(|l| l.mode & 0o170000) != b.map(|l| l.mode & 0o170000) {
                        has_potential_conflict = true;
                    }
                }
                if directory && file {
                    need_left = true;
                    need_right = true;
                    has_potential_conflict = true;
                }
                if a != b {
                    left_has_add |= a.is_some() && (old.is_none() || (directory && old == b));
                    right_has_add |= b.is_some() && (old.is_none() || (directory && old == a));
                }
                if file {
                    for (tree, entry) in trees.iter_mut().zip(entries) {
                        if let Some(leaf) = entry.filter(|e| e.mode != DIRECTORY) {
                            tree.insert(path.clone(), leaf);
                        }
                    }
                }
                if !directory {
                    continue;
                }
                let mut check_descent = |subtrees: [Option<ObjectId>; 3]| -> Result<(), Error> {
                    for (side, child_opt) in subtrees.into_iter().enumerate() {
                        if let Some(child_id) = child_opt {
                            side_guards[side].on_tree_edge(
                                roots[side],
                                child_id,
                                hash,
                                false,
                                &mut |oid| {
                                    let (kind, bytes) = objects.read(oid)?;
                                    if kind != ObjectKind::Tree {
                                        return Err(Error::UnexpectedKind {
                                            expected: ObjectKind::Tree,
                                            actual: kind,
                                        });
                                    }
                                    Ok(bytes)
                                },
                            )?;
                        }
                    }
                    Ok(())
                };
                if !file && old == a && a == b {
                    if let Some(leaf) = old {
                        known_trees.insert(leaf.oid.into());
                        unchanged.push((path, leaf));
                    }
                } else if !file && old == b && a != old {
                    if need_left {
                        check_descent(subtrees)?;
                        pending.push((path, subtrees, depth + 1));
                    } else {
                        left_only.push(((path, subtrees, depth + 1), a));
                    }
                } else if !file && old == a && b != old {
                    if need_right {
                        check_descent(subtrees)?;
                        pending.push((path, subtrees, depth + 1));
                    } else {
                        right_only.push(((path, subtrees, depth + 1), b));
                    }
                } else if !file && a == b {
                    if shared_deletion && (need_left || need_right) {
                        check_descent(subtrees)?;
                        pending.push((path, subtrees, depth + 1));
                    } else {
                        both_same.push(((path, subtrees, depth + 1), a));
                    }
                } else {
                    check_descent(subtrees)?;
                    pending.push((path, subtrees, depth + 1));
                }
            }
        }
        // An identical changed directory can hide a shared deletion.
        // Inspect those directories before expanding possible destinations.
        if !both_same.is_empty()
            && (left_has_add || right_has_add || !left_only.is_empty() || !right_only.is_empty())
        {
            pending.extend(both_same.drain(..).map(|(item, _)| item));
            continue;
        }
        if shared_deletion {
            if left_has_add || !left_only.is_empty() {
                need_left = true;
            }
            if right_has_add || !right_only.is_empty() {
                need_right = true;
            }
        }
        let mut reopened = false;
        if need_left && !left_only.is_empty() {
            pending.extend(left_only.drain(..).map(|(item, _)| item));
            reopened = true;
        }
        if need_right && !right_only.is_empty() {
            pending.extend(right_only.drain(..).map(|(item, _)| item));
            reopened = true;
        }
        if shared_deletion && (need_left || need_right) && !both_same.is_empty() {
            pending.extend(both_same.drain(..).map(|(item, _)| item));
            reopened = true;
        }
        if !reopened {
            break;
        }
    }
    for ((path, _, _), winner) in left_only.into_iter().chain(right_only).chain(both_same) {
        if let Some(leaf) = winner {
            known_trees.insert(leaf.oid.into());
            unchanged.push((path, leaf));
        }
    }
    // If directory renames or conflict sibling naming might inspect unchanged
    // occupants, restore `unchanged` into `trees` so `plan_merge` has the
    // complete view, while recording their IDs so `merge_tree_with_policy`
    // skips redundant `batch_headers` lookups on untouched entries (matching
    // the clean-merge path where `unchanged` bypasses `plan_merge`).
    // A directory rename on one side requires that side to have BOTH a
    // deletion and an addition (a file rename) while the other side adds files.
    let may_need_unchanged = has_potential_conflict
        || (left_has_del && left_has_add && right_has_add)
        || (right_has_del && right_has_add && left_has_add);
    let mut untouched = crate::history_filter::IdSet::default();
    if may_need_unchanged {
        untouched.reserve(unchanged.len());
        for (path, leaf) in unchanged.drain(..) {
            untouched.insert(leaf.oid.into());
            for tree in &mut trees {
                tree.insert(path.clone(), leaf);
            }
        }
    }
    Ok((trees, unchanged, known_trees, untouched))
}

fn snapshot(
    repo: &Repository,
    objects: &mut InspectionObjects,
    root: ObjectId,
) -> Result<Tree, Error> {
    Ok(tree_snapshot(repo, objects, root, true, &[])?
        .into_iter()
        .map(|row| {
            (
                row.path,
                Leaf {
                    oid: row.id.oid(),
                    mode: row.mode,
                },
            )
        })
        .collect())
}

fn blob(objects: &mut InspectionObjects, id: ObjectId) -> Result<Vec<u8>, Error> {
    let (actual, data) = objects.read(id)?;
    if actual != ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Blob,
            actual,
        });
    }
    Ok(data)
}

fn message(path: &[u8], kind: &'static str, text: &[&[u8]]) -> MergeTreeMessage {
    let mut text = text.concat();
    text.push(b'\n');
    MergeTreeMessage {
        paths: vec![path.to_vec()],
        kind,
        text,
    }
}

fn modify_delete(path: &[u8], deleted: &[u8], changed: &[u8]) -> MergeTreeMessage {
    message(
        path,
        "CONFLICT (modify/delete)",
        &[
            b"CONFLICT (modify/delete): ",
            path,
            b" deleted in ",
            deleted,
            b" and modified in ",
            changed,
            b".  Version ",
            changed,
            b" of ",
            path,
            b" left in tree.",
        ],
    )
}

struct RenameSource {
    from: Vec<u8>,
    left: bool,
}

fn rename_delete(path: &[u8], info: &RenameSource, ours: &[u8], theirs: &[u8]) -> MergeTreeMessage {
    let (renamed, deleted) = if info.left {
        (ours, theirs)
    } else {
        (theirs, ours)
    };
    let mut record = message(
        path,
        "CONFLICT (rename/delete)",
        &[
            b"CONFLICT (rename/delete): ",
            &info.from,
            b" renamed to ",
            path,
            b" in ",
            renamed,
            b", but deleted in ",
            deleted,
            b".",
        ],
    );
    record.paths.push(info.from.clone());
    record
}

// A virtual commit has the union of the ancestry of all tips folded so
// far. Keep those tips instead of inventing an object ID or writing refs.
const MAX_DEPTH: usize = 8;
const MAX_NODES: usize = 64;
const MAX_VIRTUAL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct VirtualBases {
    nodes: usize,
}

impl VirtualBases {
    fn fold(
        &mut self,
        repo: &Repository,
        objects: &mut InspectionObjects,
        ctx: &MergeContext,
        mut bases: Vec<ObjectId>,
        depth: usize,
    ) -> Result<(Tree, Vec<u8>, Pending), Error> {
        let Some(first) = bases.pop() else {
            // The two tips can have unrelated roots even when their
            // descendants have multiple common ancestors.
            return Ok((Tree::new(), b"empty tree".to_vec(), Pending::new()));
        };
        if !bases.is_empty() && depth > MAX_DEPTH {
            return Err(WorkflowError::Limit("virtual merge depth").into());
        }
        if bases.len() > MAX_NODES - self.nodes {
            return Err(WorkflowError::Limit("virtual merge nodes").into());
        }
        self.nodes += bases.len();
        let root = tree_root(repo, objects, first)?;
        let mut left = snapshot(repo, objects, root)?;
        if bases.is_empty() {
            return Ok((
                left,
                first.to_string().as_bytes()[..7].to_vec(),
                Pending::new(),
            ));
        }

        // Git lists bases newest first but combines them oldest first.
        let mut tips = vec![first];
        let mut left_blobs = Pending::new();
        while let Some(next) = bases.pop() {
            let ancestors = if tips.len() == 1 {
                repo.integration_bases(first, next)?
            } else {
                let mut roots = vec![next];
                roots.extend_from_slice(&tips);
                repo.hypothetical_merge_bases(&roots, crate::GraphLimits::default())?
            };
            let (base, label, base_blobs) = self.fold(repo, objects, ctx, ancestors, depth + 1)?;
            let root = tree_root(repo, objects, next)?;
            let mut step_blobs = left_blobs;
            for (id, data) in base_blobs {
                step_blobs.entry(id).or_insert(data);
            }
            if step_blobs.values().map(Vec::len).sum::<usize>() > MAX_VIRTUAL_BYTES {
                return Err(WorkflowError::Limit("virtual merge bytes").into());
            }
            let inputs = MergeInputs {
                base,
                left,
                right: snapshot(repo, objects, root)?,
                ours: BStr::new(b"Temporary merge branch 1"),
                theirs: BStr::new(b"Temporary merge branch 2"),
                base_label: &label,
                depth,
            };
            let mut plan = repo.plan_merge(objects, ctx, inputs, step_blobs)?;
            // Prune intermediate virtual blobs no longer referenced by the
            // merged virtual tree so dead blobs from deeper levels do not
            // accumulate across recursive folds.
            if !plan.blobs.is_empty() {
                let live: BTreeSet<ObjectId> =
                    plan.tree.values().map(|leaf| leaf.oid.into()).collect();
                plan.blobs.retain(|id, _| live.contains(id));
            }
            left = plan.tree;
            left_blobs = plan.blobs;
            tips.push(next);
        }
        Ok((left, b"merged common ancestors".to_vec(), left_blobs))
    }
}

pub(super) fn virtual_base_with_options(
    repo: &Repository,
    bases: Vec<ObjectId>,
    options: VirtualOptions,
) -> Result<(Tree, Vec<u8>, Pending), Error> {
    let common = repo.common_anchor()?;
    let mut objects = InspectionObjects::new(repo, &common)?;
    objects.expect_long_walk();
    let ctx = MergeContext::open(repo, &common, options)?;
    let mut virtuals = VirtualBases::default();
    virtuals.fold(repo, &mut objects, &ctx, bases, 1)
}
