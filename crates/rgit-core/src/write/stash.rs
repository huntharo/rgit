//! Stash stacks for files refs and reftable. Save the recovery commit before cleaning the
//! worktree. Pop publishes a reflog edit only after checkout and index sync. `stash branch`
//! checks out the stash base, applies with the index, and drops the entry last.

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::oid::Oid;

use crate::{
    Error, ObjectId, ObjectKind, Repository,
    fsx::{Anchor, Kind},
    log_show::{Commit, split_message},
    pathspec::Pathspecs,
    reftable::{Change, Entry, LogChange, Record, RefValue, Table, split_log_key},
    status::walk_worktree,
};

use super::{
    LockFile, Signature,
    branch::{
        Head, LocalRepository, WorkflowError, boxed, branch_name, direct, log_line, parse_oid,
        preflight_path, read, read_commit,
    },
    commit::{TreePlan, validate_signature},
    failpoint,
    object::{check_object_store, hash_object},
    refs::{create_ref_dirs, format_signature},
    refs_migrate::{encode_log, parse_log},
    restore::{prepare_index, prepare_index_bytes},
    rm_mv::prune_empty,
    sparse_checkout::{SparsePaths, SparseWorking},
    switch::{
        Checkout, IndexSnapshot, Leaf, Tree, check_content, indexed_projection, validate_names,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StashFiles {
    Tracked,
    /// Save the index, then reverse its delta against the worktree.
    Staged,
    Untracked,
    All,
}

impl From<bool> for StashFiles {
    fn from(include_untracked: bool) -> Self {
        if include_untracked {
            Self::Untracked
        } else {
            Self::Tracked
        }
    }
}

std::thread_local! {
    static CAPTURE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const REF: &[u8] = b"refs/stash";
const LOG: &[u8] = b"logs/refs/stash";
const LOG_LIMIT: usize = 32 * 1024 * 1024;
const CONTENT_LIMIT: usize = 512 * 1024 * 1024;

/// `stash push -- <pathspec>` items that selected no tracked (or, with
/// `--include-untracked`, untracked) path; nothing was written.
#[derive(Debug)]
pub struct StashPathspecNoMatch(pub Vec<Vec<u8>>);

impl std::fmt::Display for StashPathspecNoMatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (number, item) in self.0.iter().enumerate() {
            if number > 0 {
                f.write_str("\n")?;
            }
            write!(
                f,
                "pathspec '{}' did not match any file(s) known to git",
                String::from_utf8_lossy(item)
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for StashPathspecNoMatch {}

pub struct SavedStash {
    pub id: ObjectId,
    pub message: Vec<u8>,
}

/// Stash refusals whose wording follows Git's diagnostics.
#[derive(Debug)]
enum StashError {
    BranchExists(Vec<u8>),
    IndexConflict,
    MergeConflict(Vec<Vec<u8>>),
    NoSelection,
    NoStagedChanges,
    StagedConflict { summary: Vec<u8>, path: Vec<u8> },
    RecoveredCheckout,
}

impl std::fmt::Display for StashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BranchExists(name) => write!(
                f,
                "a branch named '{}' already exists",
                String::from_utf8_lossy(name)
            ),
            Self::NoSelection => write!(f, "No changes selected"),
            Self::NoStagedChanges => write!(f, "No staged changes"),
            Self::StagedConflict { path, .. } => write!(
                f,
                "Cannot remove worktree changes at {}",
                String::from_utf8_lossy(path)
            ),
            Self::IndexConflict => write!(f, "conflicts in index. Try without --index."),
            Self::MergeConflict(paths) => {
                for (index, path) in paths.iter().enumerate() {
                    if index > 0 {
                        f.write_str("\n")?;
                    }
                    write!(
                        f,
                        "CONFLICT (content): Merge conflict in {}",
                        String::from_utf8_lossy(path)
                    )?;
                }
                Ok(())
            }
            Self::RecoveredCheckout => write!(
                f,
                "an interrupted checkout was recovered instead; review the worktree and retry"
            ),
        }
    }
}

impl std::error::Error for StashError {}

impl Error {
    pub fn no_staged_changes(&self) -> bool {
        matches!(self, Self::Other(e) if matches!(e.downcast_ref(), Some(StashError::NoStagedChanges)))
    }

    /// Summary of the published recovery entry and the path that prevented cleanup.
    pub fn staged_stash_conflict(&self) -> Option<(&[u8], &[u8])> {
        let Self::Other(e) = self else { return None };
        let StashError::StagedConflict { summary, path } = e.downcast_ref()? else {
            return None;
        };
        Some((summary, path))
    }
}

impl From<StashError> for Error {
    fn from(error: StashError) -> Self {
        boxed(error)
    }
}

struct Stack {
    tip: Option<Oid>,
    raw: Option<Vec<u8>>,
    entries: Vec<LogEntry>,
}

#[derive(PartialEq, Eq)]
struct LogEntry {
    id: Oid,
    line: Vec<u8>,
    message: Vec<u8>,
}

impl Stack {
    fn read(repo: &LocalRepository) -> Result<Self, Error> {
        if let Some(stack) = repo.store.transport_reftable()? {
            let table = stack
                .snapshot()
                .map_err(boxed)?
                .ok_or(WorkflowError::Malformed("missing reftable stash store"))?;
            return Self::from_table(repo, &table);
        }
        preflight_path(&repo.common, REF)?;
        preflight_path(&repo.common, LOG)?;
        let tip = repo.direct_ref(REF)?;
        let raw = read(&repo.common, LOG, LOG_LIMIT)?;
        Self::parse(repo, tip, raw)
    }

    fn from_table(repo: &LocalRepository, table: &Table) -> Result<Self, Error> {
        let tip = table
            .refs
            .iter()
            .find(|entry| entry.key == REF)
            .map(|entry| -> Result<Option<Oid>, Error> {
                match &entry.record {
                    Record::Ref {
                        value: RefValue::Direct(id),
                        ..
                    } => Ok(Some(Oid::from_bytes(repo.hash(), id)?)),
                    Record::Ref {
                        value: RefValue::Deletion,
                        ..
                    } => Ok(None),
                    Record::Ref { .. } | Record::Log(_) | Record::Object(_) | Record::Index(_) => {
                        Err(WorkflowError::Malformed("stash ref").into())
                    }
                }
            })
            .transpose()?
            .flatten();
        let mut raw = Vec::new();
        for entry in table.logs.iter().rev() {
            let (name, _) = split_log_key(&entry.key).map_err(boxed)?;
            if name == REF
                && let Record::Log(Some(log)) = &entry.record
            {
                raw.extend(encode_log(repo.hash(), log)?);
                if raw.len() > LOG_LIMIT {
                    return Err(WorkflowError::Limit("stash reflog").into());
                }
            }
        }
        Self::parse(repo, tip, (!raw.is_empty()).then_some(raw))
    }

    fn parse(
        repo: &LocalRepository,
        tip: Option<Oid>,
        raw: Option<Vec<u8>>,
    ) -> Result<Self, Error> {
        let mut entries = Vec::new();
        for line in raw
            .as_deref()
            .unwrap_or_default()
            .split_inclusive(|&byte| byte == b'\n')
        {
            let width = repo.hash().byte_len() * 2;
            if line.len() < 2 * (width + 1) || line[width] != b' ' || line[2 * width + 1] != b' ' {
                return Err(WorkflowError::Malformed("stash reflog record").into());
            }
            parse_oid(repo.hash(), &line[..width])?;
            let id = parse_oid(repo.hash(), &line[width + 1..2 * width + 1])?;
            let message = line
                .splitn(2, |&byte| byte == b'\t')
                .nth(1)
                .and_then(|bytes| bytes.strip_suffix(b"\n"))
                .ok_or(WorkflowError::Malformed("stash reflog message"))?;
            entries.push(LogEntry {
                id,
                line: line.to_vec(),
                message: message.to_vec(),
            });
        }
        if tip != entries.last().map(|entry| entry.id) {
            return Err(WorkflowError::Malformed(
                "stash ref and reflog disagree; preserve both for recovery",
            )
            .into());
        }
        Ok(Self { tip, raw, entries })
    }

    fn confirm(&self, repo: &LocalRepository) -> Result<(), Error> {
        let observed = Self::read(repo)?;
        if self.raw != observed.raw || self.tip != observed.tip {
            return Err(WorkflowError::Conflict(REF.to_vec()).into());
        }
        Ok(())
    }

    fn at(&self, number: usize) -> Result<(usize, &LogEntry), Error> {
        let index = self
            .entries
            .len()
            .checked_sub(number.saturating_add(1))
            .ok_or(WorkflowError::Malformed("missing stash entry"))?;
        Ok((index, &self.entries[index]))
    }
}

struct Capture {
    tree: Tree,
    /// The bytes of every captured file that differs from its index entry.
    blobs: BTreeMap<Oid, Vec<u8>>,
    /// Tracked paths that were read and hold exactly their index blob. Their
    /// bytes are neither kept nor charged: the object store already has them.
    same: BTreeSet<Vec<u8>>,
    size: usize,
}

struct Selection<'a> {
    input: &'a mut dyn std::io::BufRead,
    output: &'a mut dyn std::io::Write,
}

impl Capture {
    // The saved tree is the index. Only overlapping paths require a patch:
    // unchanged worktree paths can take the old leaf directly (even binary
    // blobs and symlinks), and unstaged-only paths never enter the checkout.
    fn remove_staged(
        &mut self,
        repo: &LocalRepository,
        base: &Tree,
        index: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        skipped: &BTreeSet<Vec<u8>>,
    ) -> Result<Tree, Error> {
        use crate::{
            diff::{Version, render_patch},
            patch_exchange::{mismatch, parse},
        };
        let db = repo.store.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let mut remaining = self.tree.clone();
        let mut budget = CONTENT_LIMIT;
        for path in paths.iter().cloned() {
            if skipped.contains(&path) {
                continue;
            }
            let old = base.get(&path);
            let staged = index.get(&path);
            let current = self.tree.get(&path);
            if staged == current {
                if let Some(leaf) = old {
                    if staged.is_none() && repo.workdir()?.lstat(&path)?.is_some() {
                        return Err(mismatch(&path));
                    }
                    remaining.insert(path, *leaf);
                } else {
                    remaining.remove(&path);
                }
                continue;
            }
            let (Some(old), Some(staged), Some(current)) = (old, staged, current) else {
                return Err(mismatch(&path));
            };
            if [old, staged, current]
                .iter()
                .any(|leaf| !matches!(leaf.mode, 0o100644 | 0o100755))
            {
                return Err(mismatch(&path));
            }
            let mode = if old.mode == staged.mode {
                current.mode
            } else {
                old.mode
            };
            let oid = if current.oid == staged.oid {
                old.oid
            } else if old.oid == staged.oid {
                current.oid
            } else {
                let mut version = |leaf: &Leaf| -> Result<Version, Error> {
                    let data = reader.read(leaf.oid)?.data;
                    if data.contains(&0) {
                        return Err(mismatch(&path));
                    }
                    Ok(Version {
                        mode: leaf.mode,
                        id: leaf.oid.into(),
                        data,
                    })
                };
                let mut diff = Vec::new();
                render_patch(
                    &mut diff,
                    &path,
                    Some(&version(old)?),
                    Some(&version(staged)?),
                )?;
                budget = budget
                    .checked_sub(diff.len())
                    .ok_or(WorkflowError::Limit("staged stash patch"))?;
                let data = self
                    .blobs
                    .get(&current.oid)
                    .ok_or(WorkflowError::Malformed("stash working blob"))?;
                if data.contains(&0) {
                    return Err(mismatch(&path));
                }
                let patches = parse(&diff, 1, true)?;
                let [patch] = patches.as_slice() else {
                    return Err(WorkflowError::Malformed("staged stash patch").into());
                };
                let rest = patch.edit(data, &path)?;
                self.size = self
                    .size
                    .checked_add(rest.len())
                    .filter(|&n| n <= CONTENT_LIMIT)
                    .ok_or(WorkflowError::Limit("stash data"))?;
                let oid = hash_object(repo.hash(), ObjectKind::Blob, &rest)?.oid();
                self.blobs.entry(oid).or_insert(rest);
                oid
            };
            remaining.insert(path, Leaf { oid, mode });
        }
        Ok(remaining)
    }

    // Build the saved tree and its complementary worktree from the same
    // captured bytes. Never stage the user's selection in the live index.
    fn select(
        &mut self,
        repo: &LocalRepository,
        base: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        mut prompt: Selection<'_>,
    ) -> Result<Tree, Error> {
        use crate::{
            diff::{Version, render_patch},
            patch_exchange::{parse, select},
        };
        let db = repo.store.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let mut patches = Vec::new();
        let mut budget = CONTENT_LIMIT;
        for path in paths {
            let old = base.get(path);
            let current = self.tree.get(path);
            if current == old {
                continue;
            }
            let mut version = |leaf: &Leaf| -> Result<Version, Error> {
                if !matches!(leaf.mode, 0o100644 | 0o100755) {
                    return Err(Error::UnsupportedCapability(
                        "stash patch requires regular files",
                    ));
                }
                let data = match self.blobs.get(&leaf.oid) {
                    Some(data) => data.clone(),
                    None => reader.read(leaf.oid)?.data,
                };
                if data.contains(&0) {
                    return Err(Error::UnsupportedCapability("binary stash patch"));
                }
                Ok(Version {
                    mode: leaf.mode,
                    id: leaf.oid.into(),
                    data,
                })
            };
            let old = old.map(&mut version).transpose()?;
            let current = current.map(version).transpose()?;
            let mut diff = Vec::new();
            render_patch(&mut diff, path, old.as_ref(), current.as_ref())?;
            budget = budget
                .checked_sub(diff.len())
                .ok_or(WorkflowError::Limit("stash patch"))?;
            patches.extend(parse(&diff, 1, false)?);
        }
        let selected = select(patches, &mut prompt.input, &mut prompt.output)?;
        if selected.is_empty() {
            return Err(StashError::NoSelection.into());
        }
        let mut remaining = std::mem::replace(&mut self.tree, base.clone());
        for mut patch in selected {
            let path = patch
                .old
                .as_ref()
                .or(patch.new.as_ref())
                .ok_or(WorkflowError::Malformed("stash patch path"))?
                .clone();
            let original = base.get(&path);
            let current = remaining.get(&path).copied();
            match (original, current) {
                (Some(old), Some(new)) => {
                    let saved = patch.edit(&reader.read(old.oid)?.data, &path)?;
                    let mode = patch.new_mode.unwrap_or(old.mode);
                    patch.reverse();
                    // A file that still holds its index blob was not kept.
                    let stored;
                    let working = match self.blobs.get(&new.oid) {
                        Some(data) => data,
                        None => {
                            stored = reader.read(new.oid)?.data;
                            &stored
                        }
                    };
                    let rest = patch.edit(working, &path)?;
                    let mut capture = |data: Vec<u8>, mode| -> Result<Leaf, Error> {
                        let oid = hash_object(repo.hash(), ObjectKind::Blob, &data)?.oid();
                        self.size = self
                            .size
                            .checked_add(data.len())
                            .filter(|n| *n <= CONTENT_LIMIT)
                            .ok_or(WorkflowError::Limit("stash data"))?;
                        self.blobs.entry(oid).or_insert(data);
                        Ok(Leaf { oid, mode })
                    };
                    self.tree.insert(path.clone(), capture(saved, mode)?);
                    remaining.insert(path, capture(rest, patch.new_mode.unwrap_or(new.mode))?);
                }
                (None, Some(leaf)) => {
                    self.tree.insert(path.clone(), leaf);
                    remaining.remove(&path);
                }
                (Some(leaf), None) => {
                    self.tree.remove(&path);
                    remaining.insert(path, *leaf);
                }
                (None, None) => return Err(WorkflowError::Malformed("stash patch path").into()),
            }
        }
        Ok(remaining)
    }

    fn new() -> Self {
        Self {
            tree: Tree::new(),
            blobs: BTreeMap::new(),
            same: BTreeSet::new(),
            size: 0,
        }
    }

    fn add(
        &mut self,
        repo: &LocalRepository,
        wt: &Anchor,
        path: &[u8],
        old: Option<Leaf>,
        trust_mode: bool,
    ) -> Result<(), Error> {
        let Some(meta) = wt.lstat(path)? else {
            return Ok(());
        };
        let (mode, data) = match meta.kind {
            Kind::File { executable } => {
                let mode = if !trust_mode {
                    old.map_or(0o100644, |leaf| {
                        if leaf.mode == 0o100755 {
                            0o100755
                        } else {
                            0o100644
                        }
                    })
                } else if executable {
                    0o100755
                } else {
                    0o100644
                };
                if meta.len > CONTENT_LIMIT as u64 {
                    return Err(WorkflowError::Limit("stash data").into());
                }
                let data = read(wt, path, CONTENT_LIMIT)?
                    .ok_or_else(|| WorkflowError::ChangedPath(path.to_vec()))?;
                (mode, data)
            }
            Kind::Symlink if repo.store.settings().symlinks => (0o120000, wt.read_link(path)?),
            _ => return Err(WorkflowError::ChangedPath(path.to_vec()).into()),
        };
        let current = wt.lstat(path)?;
        if current.is_none_or(|current| current.id != meta.id || current.kind != meta.kind) {
            return Err(WorkflowError::ChangedPath(path.to_vec()).into());
        }
        let leaf = Leaf {
            mode,
            oid: hash_object(repo.hash(), ObjectKind::Blob, &data)?.oid(),
        };
        self.tree.insert(path.to_vec(), leaf);
        if old == Some(leaf) {
            // Unchanged content only counts while this one file is read. A
            // large worktree with few edits must not reach the limit.
            self.same.insert(path.to_vec());
            return Ok(());
        }
        self.size = self.size.saturating_add(data.len());
        if self.size > CONTENT_LIMIT {
            return Err(WorkflowError::Limit("stash data").into());
        }
        self.blobs.entry(leaf.oid).or_insert(data);
        Ok(())
    }

    // Normalize before comparing trees or selecting hunks. Keep the original
    // bytes for the under-lock worktree check, never as extra stored objects.
    fn normalize(
        &mut self,
        repo: &LocalRepository,
        wt: &Anchor,
        rules: &super::switch::Projection,
        index: &Tree,
        db: &crate::store::odb::ObjectDatabase,
        original: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> Result<(), Error> {
        let mut reader = crate::store::odb::ReadSession::new(db);
        for (path, leaf) in &mut self.tree {
            if leaf.mode == 0o120000 {
                continue;
            }
            let unchanged = self.same.contains(path);
            let held = self.blobs.get(&leaf.oid);
            // A path taken from the index by its stat data was never read.
            if held.is_none() && !unchanged {
                continue;
            }
            let rule = rules.for_path(path)?;
            if !rule.builtin.active() {
                continue;
            }
            // Conversion can still change a file that holds its index blob.
            // Its bytes were dropped, so read them again and compare.
            let reread;
            let raw = match held {
                Some(raw) => raw,
                None => {
                    reread = read(wt, path, CONTENT_LIMIT)?
                        .filter(|data| {
                            hash_object(repo.hash(), ObjectKind::Blob, data)
                                .is_ok_and(|id| id.oid() == leaf.oid)
                        })
                        .ok_or_else(|| WorkflowError::ChangedPath(path.clone()))?;
                    &reread
                }
            };
            let old = index.get(path).filter(|old| old.mode != 0o120000);
            let clean =
                rule.builtin
                    .clean_tracked(raw.clone(), old == Some(leaf), || match old {
                        Some(old) => Ok(crate::conversion::index_preserves_crlf(
                            &reader.read(old.oid)?.data,
                        )),
                        None => Ok(false),
                    })?;
            if clean != *raw {
                let charged = if unchanged { 0 } else { raw.len() };
                self.size = (self.size - charged).saturating_add(clean.len());
                if self.size > CONTENT_LIMIT {
                    return Err(WorkflowError::Limit("stash data").into());
                }
                original.insert(path.clone(), raw.clone());
                leaf.oid = hash_object(repo.hash(), ObjectKind::Blob, &clean)?.oid();
                self.blobs.entry(leaf.oid).or_insert(clean);
            }
        }
        let saved: BTreeSet<_> = self.tree.values().map(|leaf| leaf.oid).collect();
        self.blobs.retain(|oid, _| saved.contains(oid));
        Ok(())
    }

    fn install(&self, repo: &LocalRepository) -> Result<(), Error> {
        let mut installs = crate::write::object::WriteReader::default();
        for data in self.blobs.values() {
            installs.install(&repo.common, repo.hash(), ObjectKind::Blob, data)?;
        }
        Ok(())
    }
}

impl LocalRepository {
    /// Cumulative tracked files that stash pushes on this thread had to
    /// read, because the index stat data did not prove them unchanged.
    /// Sample before and after a push to measure its capture work.
    #[doc(hidden)]
    pub fn stash_capture_reads() -> usize {
        CAPTURE_READS.get()
    }

    pub fn stashes(&self) -> Result<Vec<SavedStash>, Error> {
        Ok(Stack::read(self)?
            .entries
            .into_iter()
            .rev()
            .map(|entry| SavedStash {
                id: entry.id.into(),
                message: entry.message,
            })
            .collect())
    }

    pub fn stash_comparison(&self, position: usize) -> Result<(ObjectId, ObjectId), Error> {
        let (base, entry, _) = self.stash_trees(position)?;
        Ok((base, entry))
    }

    fn stash_trees(
        &self,
        position: usize,
    ) -> Result<(ObjectId, ObjectId, Option<ObjectId>), Error> {
        let stack = Stack::read(self)?;
        let id = stack.at(position)?.1.id;
        let db = self.store.object_database()?;
        let object = read_commit(&db, id)?;
        let (base, _, extra) = stash_parents(&object.data, self.hash())?;
        Ok((base.into(), id.into(), extra.map(Into::into)))
    }

    pub fn show_stash(
        &self,
        repo: &Repository,
        position: usize,
        tracked: bool,
        untracked: bool,
        stat: bool,
        patch: bool,
    ) -> Result<crate::log_show::CommitDiff, Error> {
        use crate::log_show::{CommitDiff, HistoryDiff};
        let (base, entry, extra) = self.stash_trees(position)?;
        let compare = |style| {
            repo.stash_diff(
                tracked.then_some((base, entry)),
                extra.filter(|_| untracked),
                style,
            )
        };
        let mut result = CommitDiff::default();
        if stat {
            result.stats = compare(HistoryDiff::Stat)?.stats;
        }
        if patch {
            result.patch = compare(HistoryDiff::Patch)?.patch;
        }
        Ok(result)
    }

    pub fn push_stash(
        &self,
        message: Option<&[u8]>,
        include_untracked: bool,
        keep_index: bool,
        author: &Signature,
        committer: &Signature,
    ) -> Result<Option<Vec<u8>>, Error> {
        self.push_stash_paths(
            message,
            include_untracked,
            keep_index,
            author,
            committer,
            &[],
        )
    }

    /// `stash push -- <pathspec>`: save and clean only the selected paths.
    /// Like C Git, the index commit records the whole index and the worktree
    /// commit records the index with selected paths' worktree content; the
    /// selected paths then return to `HEAD` in the index and worktree while
    /// every other path keeps its staged and unstaged state.
    pub fn push_stash_paths(
        &self,
        message: Option<&[u8]>,
        files: impl Into<StashFiles>,
        keep_index: bool,
        author: &Signature,
        committer: &Signature,
        paths: &[Vec<u8>],
    ) -> Result<Option<Vec<u8>>, Error> {
        Ok(self
            .save_stash(message, files.into(), keep_index, author, committer, paths)?
            .map(|(_, summary)| summary))
    }

    pub fn push_stash_patch(
        &self,
        message: Option<&[u8]>,
        keep_index: bool,
        identities: (&Signature, &Signature),
        paths: &[Vec<u8>],
        input: &mut dyn std::io::BufRead,
        output: &mut dyn std::io::Write,
    ) -> Result<Option<Vec<u8>>, Error> {
        Ok(self
            .capture_stash(
                message,
                StashFiles::Tracked,
                keep_index,
                identities,
                paths,
                Some(Selection { input, output }),
            )?
            .map(|(_, message)| message))
    }

    pub(super) fn save_stash(
        &self,
        message: Option<&[u8]>,
        files: StashFiles,
        keep_index: bool,
        author: &Signature,
        committer: &Signature,
        paths: &[Vec<u8>],
    ) -> Result<Option<(Oid, Vec<u8>)>, Error> {
        self.capture_stash(message, files, keep_index, (author, committer), paths, None)
    }

    fn capture_stash(
        &self,
        message: Option<&[u8]>,
        files: StashFiles,
        keep_index: bool,
        identities: (&Signature, &Signature),
        paths: &[Vec<u8>],
        prompt: Option<Selection<'_>>,
    ) -> Result<Option<(Oid, Vec<u8>)>, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        let (author, committer) = identities;
        self.preflight()?;
        let specs = Pathspecs::with_attributes(&self.store, paths)?;
        let partial = !specs.is_empty();
        validate_signature(author)?;
        validate_signature(committer)?;
        if message.is_some_and(|message| message.contains(&0)) {
            return Err(WorkflowError::Malformed("stash message").into());
        }
        check_object_store(&self.common)?;
        let wt = self.workdir()?;
        let head = self.head()?;
        let base = self
            .head_oid(&head)?
            .ok_or(Error::UnsupportedCapability("stash on an unborn branch"))?;
        let stack = Stack::read(self)?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let sparse = SparseWorking::for_local(self)?;
        let entries = snapshot.decode_for_projection(self, sparse.is_some())?;
        let index = indexed_projection(&entries.entries, sparse.is_some())?;
        let baseline = self.tree(Some(base))?;
        let staged = files == StashFiles::Staged;
        let visibility =
            SparsePaths::classify(sparse.as_ref(), wt, index.keys().chain(baseline.keys()))?;
        let db = self.store.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let trust_mode = self
            .store
            .config()
            .boolean(b"core", b"filemode")?
            .unwrap_or(!cfg!(windows));
        let mut hits = vec![false; paths.len()];
        let mut selected = BTreeSet::new();
        for path in index.keys().chain(baseline.keys()) {
            if !partial || specs.matches_marking(path, &mut hits)?.is_some() {
                selected.insert(path.clone());
            }
        }
        // A pathspec limits both reversal and index cleanup. Never read
        // or reverse another path's unstaged edits. With no staged delta
        // inspect the selection to distinguish clean from unstaged-only.
        let staged_paths = staged
            .then(|| {
                let mut paths = changed_paths(&baseline, &index);
                paths.retain(|path| selected.contains(path));
                paths
            })
            .filter(|paths| !paths.is_empty());
        let captured_paths = staged_paths.as_ref().unwrap_or(&selected);
        let mut working = Capture::new();
        let mut untouched = Tree::new();
        // Like Git, take a tracked file from the index when its stat data
        // proves it unchanged. Only the others are read, so the cost and the
        // content limit follow the edits and not the size of the worktree.
        let mut unsettled: BTreeSet<Vec<u8>> = entries
            .entries
            .iter()
            .filter(|entry| {
                !(entry.skip_worktree && visibility.skipped.contains(&entry.path))
                    && captured_paths.contains(&entry.path)
            })
            .map(|entry| entry.path.clone())
            .collect();
        super::index::skip_stat_clean(self, &entries, &mut unsettled)?;
        let mut settled = BTreeSet::new();
        for entry in &entries.entries {
            let path = &entry.path;
            let leaf = index[path];
            if (entry.skip_worktree && visibility.skipped.contains(path))
                || !captured_paths.contains(path)
            {
                untouched.insert(path.clone(), leaf);
            } else if unsettled.contains(path) {
                working.add(self, wt, path, Some(leaf), trust_mode)?;
            } else {
                working.tree.insert(path.clone(), leaf);
                settled.insert(path.clone());
            }
        }
        CAPTURE_READS.set(CAPTURE_READS.get().saturating_add(unsettled.len()));
        let mut extra = Capture::new();

        let include_untracked = matches!(files, StashFiles::Untracked | StashFiles::All);
        if include_untracked {
            for item in walk_worktree(wt)? {
                if item.nested
                    && (files == StashFiles::All || !self.store.is_ignored(&item.path, true)?)
                    && (!partial || specs.may_select_within(&item.path))
                {
                    return Err(Error::UnsupportedCapability("nested repository in stash"));
                }
                if !matches!(item.kind, Kind::Dir)
                    && !index.contains_key(&item.path)
                    && (files == StashFiles::All || !self.store.is_ignored(&item.path, false)?)
                    && (!partial || specs.matches_marking(&item.path, &mut hits)?.is_some())
                {
                    selected.insert(item.path.clone());
                    extra.add(self, wt, &item.path, None, trust_mode)?;
                }
            }
        }
        if partial {
            let unmatched: Vec<Vec<u8>> = specs
                .items()
                .iter()
                .zip(&hits)
                .filter(|(item, hit)| !item.magic.exclude && !**hit)
                .map(|(item, _)| item.canonical())
                .collect();
            if !unmatched.is_empty() {
                return Err(Error::Other(Box::new(StashPathspecNoMatch(unmatched))));
            }
        }
        let captured_paths = staged_paths.as_ref().unwrap_or(&selected);
        let rules = super::switch::Projection::read(
            self,
            wt,
            &index,
            &index,
            captured_paths,
            (&db, None),
            false,
        )?;
        let mut original = BTreeMap::new();
        working.normalize(self, wt, &rules, &index, &db, &mut original)?;
        extra.normalize(self, wt, &rules, &index, &db, &mut original)?;
        working.tree.extend(untouched);
        let restrict = |tree: &Tree| -> Tree {
            tree.iter()
                .filter(|(path, _)| captured_paths.contains(*path))
                .map(|(path, leaf)| (path.clone(), *leaf))
                .collect()
        };
        let unchanged = if partial {
            let base = restrict(&baseline);
            restrict(&index) == base && restrict(&working.tree) == base
        } else {
            index == baseline && working.tree == baseline
        };
        if unchanged && extra.tree.is_empty() {
            return Ok(None);
        }
        if staged && staged_paths.is_none() {
            return Err(StashError::NoStagedChanges.into());
        }

        let mut source = working.tree.clone();
        source.extend(extra.tree.clone());
        // `--keep-index` cleans the worktree back to the index instead of HEAD
        // and leaves the staged entries in place.
        let mut conflict = None;
        let remaining = if staged {
            let remaining = match working.remove_staged(
                self,
                &baseline,
                &index,
                captured_paths,
                &visibility.skipped,
            ) {
                Ok(tree) => tree,
                Err(Error::Other(source))
                    if source.is::<crate::patch_exchange::PatchMismatch>() =>
                {
                    // Like Git, publish the recovery entry but leave *both*
                    // the worktree and the index alone on a failed reversal.
                    conflict = source
                        .downcast_ref::<crate::patch_exchange::PatchMismatch>()
                        .map(|e| e.0.clone());
                    working.tree.clone()
                }
                Err(error) => return Err(error),
            };
            working.tree = index.clone();
            Some(remaining)
        } else if let Some(prompt) = prompt {
            let mut remaining = working.select(self, &baseline, &selected, prompt)?;
            if keep_index {
                for path in changed_paths(&baseline, &index) {
                    if !selected.contains(&path) {
                        continue;
                    }
                    if remaining.get(&path) == baseline.get(&path) {
                        if let Some(leaf) = index.get(&path) {
                            remaining.insert(path, *leaf);
                        } else {
                            remaining.remove(&path);
                        }
                    }
                }
            }
            Some(remaining)
        } else {
            None
        };
        let reset = if keep_index { &index } else { &baseline };
        let cleanup = remaining.as_ref().unwrap_or(reset);
        let mut paths = changed_paths(&source, cleanup);
        paths.retain(|path| !visibility.skipped.contains(path) && captured_paths.contains(path));
        // The index after cleanup: selected paths return to HEAD (or keep
        // their staged entries with `--keep-index`); others are untouched.
        let cleaned_index = if partial && !keep_index {
            let mut next = index.clone();
            for path in &selected {
                match baseline.get(path) {
                    Some(leaf) => {
                        next.insert(path.clone(), *leaf);
                    }
                    None => {
                        next.remove(path);
                    }
                }
            }
            next
        } else {
            reset.clone()
        };
        // Only selected paths are checked against the worktree; others keep
        // unstaged edits that are not part of this stash.
        let (checked_index, checked_source) = if partial || staged {
            (restrict(&index), restrict(&source))
        } else {
            (index.clone(), source.clone())
        };
        let plan = Checkout::with_blobs(
            self,
            Some(wt),
            &source,
            cleanup,
            &paths,
            false,
            (
                &db,
                remaining
                    .as_ref()
                    .map(|_| &working.blobs as &dyn super::switch::BlobSource),
            ),
        )?;
        plan.refuse_untracked_overwrites(&source)?;
        // Also check attributes when the index differs but cleanup needs no
        // worktree change (e.g. an unstaged edit back to HEAD).
        let captured = source
            .keys()
            .filter(|path| !visibility.skipped.contains(*path) && captured_paths.contains(*path))
            .cloned()
            .collect();
        Checkout::new(
            self,
            Some(wt),
            &Tree::new(),
            &Tree::new(),
            &captured,
            false,
            &db,
        )?;

        let base_object = read_commit(&db, base)?;
        let (_, base_message) = split_message(&base_object.data)?;
        let branch = match &head {
            Head::Branch(name) => name.strip_prefix(b"refs/heads/").unwrap_or(name),
            Head::Detached(_) => b"(no branch)",
        };
        // Git names the base by its unique abbreviation, which grows with the
        // object count and follows `core.abbrev`.
        let short = Repository {
            inner: self.store.clone(),
        }
        .abbreviate(base.into())?;
        let description = [
            branch,
            b": ",
            short.as_bytes(),
            b" ",
            &first_line(base_message),
        ]
        .concat();
        let summary = message.map_or_else(
            || [b"WIP on ", description.as_slice()].concat(),
            |message| [b"On ", branch, b": ", message].concat(),
        );
        let tree_plan = |tree: &Tree| {
            let files = tree
                .iter()
                .map(|(path, leaf)| (path.as_slice(), leaf.mode, leaf.oid.into()))
                .collect::<Vec<_>>();
            Repository::plan_trees(self.hash(), &files)
        };
        validate_names(self, source.keys().map(Vec::as_slice))?;
        let index_plan = tree_plan(&index)?;
        let work_plan = tree_plan(&working.tree)?;
        let extra_plan = include_untracked
            .then(|| tree_plan(&extra.tree))
            .transpose()?;

        // HEAD already names every blob the index shares with it. Read and
        // sync only what the index adds, which the new commits name first.
        for (path, leaf) in &index {
            if baseline.get(path) == Some(leaf) {
                continue;
            }
            let actual = ObjectKind::from(reader.read(leaf.oid)?.kind);
            if actual != ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual,
                });
            }
            self.sync_object(leaf.oid)?;
        }
        let mut updated_log = stack.raw.clone().unwrap_or_default();
        let estimated = updated_log
            .len()
            .saturating_add(summary.len())
            .saturating_add(1024);
        if estimated > LOG_LIMIT {
            return Err(WorkflowError::Limit("stash reflog").into());
        }
        // Patch selection can leave complete unstaged files and the
        // complementary hunks in memory. Only persist blobs the stash uses.
        // Staged stashes refer exclusively to already-synced index blobs.
        if remaining.is_none() {
            working.install(self)?;
        } else if !staged {
            let saved: BTreeSet<_> = working.tree.values().map(|leaf| leaf.oid).collect();
            let mut installs = crate::write::object::WriteReader::default();
            for (oid, data) in &working.blobs {
                if saved.contains(oid) {
                    installs.install(&self.common, self.hash(), ObjectKind::Blob, data)?;
                }
            }
        }
        let confirm_capture = || {
            // The files taken from the index must still match its stat data.
            let mut changed = settled.clone();
            super::index::skip_stat_clean(self, &entries, &mut changed)?;
            if let Some(path) = changed.into_iter().next() {
                return Err(WorkflowError::ChangedPath(path).into());
            }
            validate_capture(
                wt,
                &db,
                &checked_index,
                &checked_source,
                Unread {
                    skipped: &visibility.skipped,
                    settled: &settled,
                },
                trust_mode,
                |path, oid| {
                    original
                        .get(path)
                        .or_else(|| remaining.as_ref().and_then(|_| working.blobs.get(oid)))
                },
            )
        };
        extra.install(self)?;
        let index_commit = self.write_stash_commit(
            &index_plan,
            &[base],
            identities,
            &[b"index on ".as_slice(), &description, b"\n"].concat(),
        )?;
        let mut stash_parents = vec![base, index_commit];
        if let Some(extra_plan) = extra_plan {
            stash_parents.push(self.write_stash_commit(
                &extra_plan,
                &[],
                identities,
                &[b"untracked files on ".as_slice(), &description, b"\n"].concat(),
            )?);
        }
        let id = self.write_stash_commit(&work_plan, &stash_parents, identities, &summary)?;
        let log_message = summary
            .split(u8::is_ascii_whitespace)
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(&b' ');
        updated_log.extend(log_line(
            self.hash(),
            stack.tip,
            id,
            committer,
            &log_message,
        )?);

        let head_lock = self.store.lock_ref(&self.git, b"HEAD")?;
        let index_lock = prepare_stash_index(
            self,
            &snapshot,
            sparse.as_ref(),
            Some(&cleaned_index),
            &visibility.skipped,
        )?;
        let mut files_guards = None;
        if let Some(table) = self.store.transport_reftable()? {
            let stash_value = |id: Oid| RefValue::Direct(id.as_bytes().to_vec());
            let head_value = match &head {
                Head::Branch(name) => RefValue::Symbolic(name.clone()),
                Head::Detached(id) => stash_value(*id),
            };
            let mut refs = vec![
                Change {
                    name: REF.to_vec(),
                    expected: stack.tip.map(stash_value),
                    value: stash_value(id),
                },
                Change {
                    name: b"HEAD".to_vec(),
                    expected: Some(head_value.clone()),
                    value: head_value,
                },
            ];
            if let Head::Branch(name) = &head {
                refs.push(Change {
                    name: name.clone(),
                    expected: Some(stash_value(base)),
                    value: stash_value(base),
                });
            }
            let log = LogChange {
                name: REF.to_vec(),
                value: Some(parse_log(
                    self.hash(),
                    &log_line(self.hash(), stack.tip, id, committer, &log_message)?,
                )?),
            };
            table
                .update_with(&refs, &[log], || {
                    failpoint("stash.before-save")?;
                    snapshot.confirm(&self.git)?;
                    stack.confirm(self)?;
                    head_lock.confirm_ownership()?;
                    index_lock.confirm_ownership()?;
                    plan.confirm(wt)?;
                    confirm_capture()?;
                    Ok(())
                })
                .map_err(boxed)?;
        } else {
            let branch_lock = match &head {
                Head::Branch(name) => Some(self.lock_branch(name, Some(base))?),
                Head::Detached(_) => None,
            };
            create_ref_dirs(&self.common, REF)?;
            create_ref_dirs(&self.common, LOG)?;
            let mut ref_lock = self.store.lock_ref(&self.common, REF)?;
            let mut log_lock =
                LockFile::acquire_at(&self.common, LOG, crate::fsx::FsyncComponent::Reference)?;
            let packed = self.store.lock_ref(&self.common, b"packed-refs")?;
            ref_lock.write_all(&direct(id)?)?;
            ref_lock.sync_content()?;
            log_lock.write_all(&updated_log)?;
            log_lock.sync_content()?;
            failpoint("stash.before-save")?;
            self.check_head(&head, Some(base))?;
            snapshot.confirm(&self.git)?;
            stack.confirm(self)?;
            head_lock.confirm_ownership()?;
            super::branch::confirm(&branch_lock)?;
            index_lock.confirm_ownership()?;
            ref_lock.confirm_ownership()?;
            packed.confirm_ownership()?;
            plan.confirm(wt)?;
            // Recheck same-size mmap edits under the publication locks.
            confirm_capture()?;
            log_lock.publish_synced()?;
            super::branch::publish_logged(ref_lock)?;
            files_guards = Some((branch_lock, packed));
        }
        if let Some(path) = conflict {
            return Err(StashError::StagedConflict { summary, path }.into());
        }
        let finish = || {
            failpoint("stash.after-save")?;
            confirm_capture()?;
            plan.apply(wt, None)?;
            prune_empty(wt, paths.iter().filter(|path| !cleanup.contains_key(*path)))?;
            failpoint("stash.after-worktree")?;
            index_lock.publish_synced()
        };
        finish().map_err(|source| WorkflowError::Interrupted {
            stage: "stash saved; cleanup may be incomplete",
            source,
        })?;
        drop(files_guards);
        Ok(Some((id, summary)))
    }

    /// Apply a stash entry. With `restore_index`, the staged changes it
    /// recorded are also applied to the index, or the call refuses before
    /// any write when they conflict with the current index.
    pub fn apply_stash(
        &self,
        position: usize,
        pop: bool,
        restore_index: bool,
    ) -> Result<Option<SavedStash>, Error> {
        self.apply_checked_stash(position, pop, restore_index, None)
    }

    /// Apply or pop a stash entry, returning any merge-conflict paths recorded
    /// in the index. When conflicts occur, the stash entry is retained even for
    /// `pop == true`, matching C Git.
    pub fn apply_stash_with_conflicts(
        &self,
        position: usize,
        pop: bool,
        restore_index: bool,
    ) -> Result<(Option<SavedStash>, Vec<Vec<u8>>), Error> {
        self.apply_checked_stash_inner(position, pop, restore_index, None)
    }

    pub(super) fn apply_checked_stash(
        &self,
        position: usize,
        pop: bool,
        restore_index: bool,
        expected: Option<Oid>,
    ) -> Result<Option<SavedStash>, Error> {
        let (dropped, conflicts) =
            self.apply_checked_stash_inner(position, pop, restore_index, expected)?;
        if !conflicts.is_empty() {
            return Err(StashError::MergeConflict(conflicts).into());
        }
        Ok(dropped)
    }

    fn apply_checked_stash_inner(
        &self,
        position: usize,
        pop: bool,
        restore_index: bool,
        expected: Option<Oid>,
    ) -> Result<(Option<SavedStash>, Vec<Vec<u8>>), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let stack = Stack::read(self)?;
        let (selected, entry) = stack.at(position)?;
        if expected.is_some_and(|id| entry.id != id) {
            return Err(WorkflowError::Conflict(REF.to_vec()).into());
        }
        let conflicts = self.apply_entry(&stack, entry, restore_index)?;
        if !conflicts.is_empty() {
            // Retain the stash entry on conflict, matching C Git.
            return Ok((None, conflicts));
        }
        // A concurrent push/drop changes the reflog snapshot. Refuse to drop
        // in that case, even if the chosen stash ID happens to be duplicated.
        if pop {
            failpoint("stash.pop-before-drop")?;
            self.drop_from_stack(&stack, Some(selected))?;
            return Ok((
                Some(SavedStash {
                    id: entry.id.into(),
                    message: entry.message.clone(),
                }),
                Vec::new(),
            ));
        }
        Ok((None, Vec::new()))
    }

    /// `stash branch`: check out a new branch at the stash's first parent,
    /// apply the entry with its index, and drop it only after that succeeds.
    /// Refuses before the first write when the branch exists or local
    /// changes touch any path the entry records.
    pub fn stash_branch(&self, name: &[u8], position: usize) -> Result<SavedStash, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let full = branch_name(name)?;
        if self.direct_ref(&full)?.is_some() {
            return Err(StashError::BranchExists(name.to_vec()).into());
        }
        let stack = Stack::read(self)?;
        let (selected, entry) = stack.at(position)?;
        let wt = self.workdir()?;
        let db = self.store.object_database()?;
        let object = read_commit(&db, entry.id)?;
        let (start, index_parent, extra) = stash_parents(&object.data, self.hash())?;
        let base = self.tree(Some(start))?;
        let staged = self.tree(Some(index_parent))?;
        let saved = self.tree(Some(entry.id))?;
        let extra = self.tree(extra)?;
        let head = self.head()?;
        let head_tree = self.tree(self.head_oid(&head)?)?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let sparse = SparseWorking::for_local(self)?;
        let entries = snapshot.decode_for_projection(self, sparse.is_some())?;
        let current = indexed_projection(&entries.entries, sparse.is_some())?;
        let hidden = entries
            .entries
            .iter()
            .filter(|entry| entry.skip_worktree)
            .map(|entry| entry.path.as_slice())
            .collect::<BTreeSet<_>>();
        let mut check = BTreeSet::new();
        // At the stash base, --keep-index can leave a staged change
        // already at the requested result. Only carry that change through
        // checkout if both saved trees agree and the worktree matches it.
        let touched = changed_paths(&base, &saved)
            .into_iter()
            .chain(changed_paths(&base, &staged))
            .chain(extra.keys().cloned())
            .collect::<BTreeSet<_>>();
        for path in &touched {
            let indexed = current.get(path);
            let retained = head_tree.get(path) == base.get(path)
                && indexed == staged.get(path)
                && indexed == saved.get(path)
                && !extra.contains_key(path);
            if (indexed != head_tree.get(path) && !retained)
                || (extra.contains_key(path) && base.contains_key(path))
                || (indexed.is_none() && wt.lstat(path)?.is_some())
            {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
            if indexed.is_some() && !hidden.contains(path.as_slice()) {
                check.insert(path.clone());
            }
        }
        if !check.is_empty() {
            // Compare the clean projection, including EOL conversion, before
            // creating the branch. The worktree need not equal the raw blob.
            Checkout::new(
                self,
                Some(wt),
                &current,
                &current,
                &BTreeSet::new(),
                false,
                &db,
            )?
            .require_clean_paths(self, wt, &current, &db, check)?;
        }
        let start = start.to_hex()?;
        if !self.checkout_new_branch(name, &start)? {
            return Err(StashError::RecoveredCheckout.into());
        }
        let finish = || {
            failpoint("stash.branch-before-apply")?;
            let conflicts = self.apply_entry(&stack, entry, true)?;
            if !conflicts.is_empty() {
                return Err(StashError::MergeConflict(conflicts).into());
            }
            failpoint("stash.branch-before-drop")?;
            self.drop_from_stack(&stack, Some(selected))
        };
        finish().map_err(|source| WorkflowError::Interrupted {
            stage: "stash branch checked out; the entry is kept until it is applied and dropped",
            source,
        })?;
        Ok(SavedStash {
            id: entry.id.into(),
            message: entry.message.clone(),
        })
    }

    fn apply_entry(
        &self,
        stack: &Stack,
        entry: &LogEntry,
        restore_index: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let wt = self.workdir()?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let sparse = SparseWorking::for_local(self)?;
        let entries = snapshot.decode_for_projection(self, sparse.is_some())?;
        let current = indexed_projection(&entries.entries, sparse.is_some())?;
        let db = self.store.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let object = read_commit(&db, entry.id)?;
        let (base, index_parent, extra) = stash_parents(&object.data, self.hash())?;
        let base = self.tree(Some(base))?;
        let stashed_index = self.tree(Some(index_parent))?;
        let saved = self.tree(Some(entry.id))?;
        let extra = self.tree(extra)?;
        let modified = changed_paths(&base, &saved);
        let conflict_style = match self
            .store
            .config()
            .get(b"merge", None, b"conflictstyle")
            .and_then(|entry| entry.value.as_deref())
        {
            None => rgit_kernel::merge::ConflictStyle::Merge,
            Some(value) => rgit_kernel::merge::ConflictStyle::parse(value)
                .ok_or(Error::UnsupportedCapability("merge.conflictStyle value"))?,
        };
        let mut target = current.clone();
        let mut next_index = current.clone();
        if restore_index {
            // Apply the recorded staged changes path by path; each current
            // entry must still be the stash base (or already the result).
            for path in changed_paths(&base, &stashed_index) {
                let staged = current.get(&path);
                let wanted = stashed_index.get(&path);
                if staged != base.get(&path) && staged != wanted {
                    return Err(StashError::IndexConflict.into());
                }
                match wanted {
                    Some(&leaf) => next_index.insert(path, leaf),
                    None => next_index.remove(&path),
                };
            }
        }
        let mut merged_blobs = BTreeMap::<Oid, Vec<u8>>::new();
        let mut conflicts = BTreeMap::<Vec<u8>, [Option<Leaf>; 3]>::new();
        let mut loaded = 0usize;
        for path in &modified {
            let old = base.get(path).copied();
            let new = saved.get(path).copied();
            let staged = current.get(path).copied();
            if staged == old || staged == new {
                if let Some(leaf) = new {
                    target.insert(path.clone(), leaf);
                    if !restore_index && staged.is_none() && old.is_none() {
                        next_index.insert(path.clone(), leaf);
                    }
                } else {
                    target.remove(path);
                }
                continue;
            }
            // Three-way merge between stash base, current HEAD/index (Updated upstream),
            // and stashed worktree (Stashed changes). Uncommitted local worktree edits
            // are still checked and refused below before any write occurs.
            match (old, staged, new) {
                (old, Some(ours), Some(theirs))
                    if matches!(ours.mode, 0o100644 | 0o100755)
                        && ours.mode == theirs.mode
                        && old.is_none_or(|leaf| leaf.mode == ours.mode) =>
                {
                    let old_bytes = match old {
                        Some(leaf) => reader.read(leaf.oid)?.data,
                        None => Vec::new(),
                    };
                    let ours_bytes = reader.read(ours.oid)?.data;
                    let theirs_bytes = reader.read(theirs.oid)?.data;
                    loaded = loaded
                        .saturating_add(old_bytes.len())
                        .saturating_add(ours_bytes.len())
                        .saturating_add(theirs_bytes.len());
                    if loaded > CONTENT_LIMIT {
                        return Err(WorkflowError::Limit("stash merge bytes").into());
                    }
                    let outcome = super::merge::lines::blob(
                        &old_bytes,
                        &ours_bytes,
                        &theirs_bytes,
                        rgit_kernel::merge::MergeLabels {
                            ours: b"Updated upstream",
                            base: b"base",
                            theirs: b"Stashed changes",
                        },
                        conflict_style,
                        rgit_kernel::merge::BlobOptions::default(),
                    )
                    .map_err(|_| WorkflowError::Limit("three-way line merge work"))?;
                    match outcome {
                        rgit_kernel::merge::BlobPlan::Clean(data) => {
                            let oid = hash_object(self.hash(), ObjectKind::Blob, &data)?.oid();
                            merged_blobs.insert(oid, data);
                            target.insert(
                                path.clone(),
                                Leaf {
                                    oid,
                                    mode: ours.mode,
                                },
                            );
                        }
                        rgit_kernel::merge::BlobPlan::Conflict(data) => {
                            let oid = hash_object(self.hash(), ObjectKind::Blob, &data)?.oid();
                            merged_blobs.insert(oid, data);
                            target.insert(
                                path.clone(),
                                Leaf {
                                    oid,
                                    mode: ours.mode,
                                },
                            );
                            conflicts.insert(path.clone(), [old, Some(ours), Some(theirs)]);
                        }
                        rgit_kernel::merge::BlobPlan::BinaryConflict => {
                            conflicts.insert(path.clone(), [old, Some(ours), Some(theirs)]);
                        }
                    }
                }
                (old, Some(ours), None) => {
                    // Stash deleted while upstream modified: keep upstream file in worktree
                    // and record stages 1 and 2.
                    conflicts.insert(path.clone(), [old, Some(ours), None]);
                }
                (old, None, Some(theirs)) => {
                    // Upstream deleted while stash modified: write stashed file to worktree
                    // and record stages 1 and 3.
                    target.insert(path.clone(), theirs);
                    conflicts.insert(path.clone(), [old, None, Some(theirs)]);
                }
                (old, staged, new) => {
                    if let Some(leaf) = staged.or(new) {
                        target.insert(path.clone(), leaf);
                    }
                    conflicts.insert(path.clone(), [old, staged, new]);
                }
            }
        }
        for (path, &leaf) in &extra {
            if target.contains_key(path) || wt.lstat(path)?.is_some() {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
            target.insert(path.clone(), leaf);
        }
        validate_names(self, target.keys().map(Vec::as_slice))?;
        validate_names(self, next_index.keys().map(Vec::as_slice))?;
        let paths = modified
            .into_iter()
            .chain(extra.keys().cloned())
            .collect::<BTreeSet<_>>();
        let visibility =
            SparsePaths::classify(sparse.as_ref(), wt, current.keys().chain(target.keys()))?;
        let mut visible_source = current.clone();
        let mut skipped = visibility.skipped;
        for path in &paths {
            if skipped.contains(path) {
                visible_source.remove(path);
                if target.contains_key(path) || conflicts.contains_key(path) {
                    skipped.remove(path);
                }
            }
        }
        // Sync all blobs referenced by conflict stages before locking/publishing index (ADR-0003).
        for stages in conflicts.values() {
            for leaf in stages.iter().flatten() {
                if leaf.mode != 0o160000 {
                    self.sync_object(leaf.oid)?;
                }
            }
        }
        // Include a new index even if only an out-of-cone skip bit or conflict stages changed.
        let index_changed = !conflicts.is_empty()
            || next_index != current
            || entries
                .entries
                .iter()
                .any(|entry| entry.skip_worktree != skipped.contains(&entry.path));
        let plan = Checkout::with_blobs(
            self,
            Some(wt),
            &visible_source,
            &target,
            &paths,
            true,
            (&db, (!merged_blobs.is_empty()).then_some(&merged_blobs)),
        )?;
        let lock = if conflicts.is_empty() {
            prepare_stash_index(
                self,
                &snapshot,
                sparse.as_ref(),
                index_changed.then_some(&next_index),
                &skipped,
            )?
        } else {
            let mut next_entries = Vec::new();
            for (path, leaf) in &next_index {
                if !conflicts.contains_key(path) {
                    let mut row = super::switch::entry(path, *leaf);
                    row.skip_worktree = skipped.contains(path);
                    next_entries.push(row);
                }
            }
            for (path, stages) in &conflicts {
                for (stage, leaf) in (1u8..=3).zip(stages) {
                    if let Some(leaf) = leaf {
                        next_entries.push(rgit_kernel::index::Entry {
                            stage,
                            ..super::switch::entry(path, *leaf)
                        });
                    }
                }
            }
            next_entries.sort_unstable_by_key(|entry| (entry.path, entry.stage));
            let bytes = crate::index_ext::policy::finish_with(
                &self.store,
                &self.git,
                snapshot.bytes(),
                super::switch::encode_index(
                    self.hash(),
                    self.index_version(snapshot.bytes())?,
                    &next_entries,
                )?,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )?;
            prepare_index_bytes(self, &snapshot, Some(&bytes))?
        };
        failpoint("stash.before-apply")?;
        snapshot.confirm(&self.git)?;
        lock.confirm_ownership()?;
        stack.confirm(self)?;
        for path in &paths {
            if visible_source.contains_key(path) != wt.lstat(path)?.is_some() {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        // The clean checkout plan checks raw bytes against its preflight
        // observation, including files whose projection differs from the blob.
        plan.confirm(wt)?;
        plan.apply(wt, None)?;
        let finish = || {
            failpoint("stash.after-apply")?;
            lock.confirm_ownership()?;
            if index_changed {
                lock.publish_synced()?;
            }
            Ok(())
        };
        finish().map_err(|source| WorkflowError::Interrupted {
            stage: "stash application began; saved entry retained",
            source,
        })?;
        Ok(conflicts.into_keys().collect())
    }

    pub fn drop_stash(&self, position: usize) -> Result<ObjectId, Error> {
        let stack = Stack::read(self)?;
        let (selected, entry) = stack.at(position)?;
        self.drop_from_stack(&stack, Some(selected))?;
        Ok(entry.id.into())
    }

    pub fn clear_stashes(&self) -> Result<(), Error> {
        let stack = Stack::read(self)?;
        if !stack.entries.is_empty() {
            self.drop_from_stack(&stack, None)?;
        }
        Ok(())
    }

    fn drop_from_stack(&self, stack: &Stack, selected: Option<usize>) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        if let Some(table) = self.store.transport_reftable()? {
            return table
                .edit_snapshot(|table, update| {
                    let observed = Stack::from_table(self, table)?;
                    if observed.tip != stack.tip || observed.raw != stack.raw {
                        return Err(crate::reftable::Error::Conflict(REF.to_vec()));
                    }
                    let mut indices = Vec::new();
                    for (index, row) in table.logs.iter().enumerate().rev() {
                        if split_log_key(&row.key)?.0 == REF
                            && matches!(row.record, Record::Log(Some(_)))
                        {
                            indices.push(index);
                        }
                    }
                    if let Some(selected) = selected {
                        let removed = indices[selected];
                        let replace_old = match &table.logs[removed].record {
                            Record::Log(Some(log)) => log.old.clone(),
                            Record::Ref { .. }
                            | Record::Log(_)
                            | Record::Object(_)
                            | Record::Index(_) => return Err(crate::reftable::Error::InvalidBatch),
                        };
                        if let Some(&next) = indices.get(selected + 1)
                            && let Record::Log(Some(log)) = &mut table.logs[next].record
                        {
                            log.old = replace_old;
                        }
                        table.logs.remove(removed);
                    } else {
                        let mut index = 0;
                        table.logs.retain(|_| {
                            let keep = indices.last().copied() != Some(index);
                            if !keep {
                                indices.pop();
                            }
                            index += 1;
                            keep
                        });
                    }
                    let tip = selected.and_then(|selected| {
                        stack
                            .entries
                            .iter()
                            .enumerate()
                            .rev()
                            .find(|(index, _)| *index != selected)
                            .map(|(_, entry)| RefValue::Direct(entry.id.as_bytes().to_vec()))
                    });
                    table.refs.retain(|row| row.key != REF);
                    if let Some(value) = tip {
                        table.refs.push(Entry {
                            key: REF.to_vec(),
                            record: Record::Ref { update, value },
                        });
                    }
                    failpoint("stash.before-drop")?;
                    Ok(true)
                })
                .map_err(boxed);
        }
        let mut ref_lock = self.store.lock_ref(&self.common, REF)?;
        let mut log_lock =
            LockFile::acquire_at(&self.common, LOG, crate::fsx::FsyncComponent::Reference)?;
        let packed = self.store.lock_ref(&self.common, b"packed-refs")?;
        stack.confirm(self)?;
        let mut tip = None;
        if let Some(selected) = selected {
            for (index, entry) in stack.entries.iter().enumerate() {
                if index != selected {
                    let line = &entry.line;
                    if index == selected + 1 {
                        let width = self.hash().byte_len() * 2;
                        log_lock.write_all(&stack.entries[selected].line[..width])?;
                        log_lock.write_all(&line[width..])?;
                    } else {
                        log_lock.write_all(line)?;
                    }
                    tip = Some(entry.id);
                }
            }
        }
        failpoint("stash.before-drop")?;
        stack.confirm(self)?;
        ref_lock.confirm_ownership()?;
        log_lock.confirm_ownership()?;
        packed.confirm_ownership()?;
        if let Some(tip) = tip {
            log_lock.sync_content()?;
            if stack.tip != Some(tip) {
                ref_lock.write_all(&direct(tip)?)?;
                ref_lock.commit()?;
            }
            log_lock.publish_synced()?;
        } else {
            self.remove_branch(REF, self.packed()?, packed, true)?;
        }
        Ok(())
    }

    fn write_stash_commit(
        &self,
        plan: &TreePlan,
        parents: &[Oid],
        identities: (&Signature, &Signature),
        message: &[u8],
    ) -> Result<Oid, Error> {
        let mut installs = crate::write::object::WriteReader::default();
        for (_, data) in &plan.objects {
            installs.install(&self.common, self.hash(), ObjectKind::Tree, data)?;
        }
        let mut data = [b"tree ", plan.root.to_string().as_bytes(), b"\n"].concat();
        for parent in parents {
            data.extend([b"parent ", parent.to_hex()?.as_slice(), b"\n"].concat());
        }
        data.extend(
            [
                b"author ".as_slice(),
                &format_signature(identities.0),
                b"\ncommitter ",
                &format_signature(identities.1),
                b"\n\n",
                message,
            ]
            .concat(),
        );
        Ok(installs
            .install(&self.common, self.hash(), ObjectKind::Commit, &data)?
            .oid())
    }
}

fn first_line(message: &[u8]) -> Vec<u8> {
    message
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default()
        .trim_ascii_end()
        .to_vec()
}

fn stash_parents(
    data: &[u8],
    hash: rgit_kernel::oid::HashKind,
) -> Result<(Oid, Oid, Option<Oid>), Error> {
    let commit = Commit::parse(data, hash)?;
    match commit.parents.as_slice() {
        [base, index, extra] => Ok((base.oid(), index.oid(), Some(extra.oid()))),
        [base, index] => Ok((base.oid(), index.oid(), None)),
        _ => Err(WorkflowError::Malformed("stash commit parents").into()),
    }
}

fn changed_paths(before: &Tree, after: &Tree) -> BTreeSet<Vec<u8>> {
    before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}

/// Captured paths whose worktree content `validate_capture` does not read.
struct Unread<'a> {
    /// Outside the sparse checkout: the file must still be absent.
    skipped: &'a BTreeSet<Vec<u8>>,
    /// Taken from the index. The caller compares them with its stat data.
    settled: &'a BTreeSet<Vec<u8>>,
}

fn validate_capture<'a>(
    wt: &Anchor,
    db: &crate::store::odb::ObjectDatabase,
    indexed: &Tree,
    source: &Tree,
    unread: Unread<'_>,
    trust_mode: bool,
    captured: impl Fn(&[u8], &Oid) -> Option<&'a Vec<u8>>,
) -> Result<(), Error> {
    let mut checker = crate::store::odb::ReadSession::new(db);
    for path in source
        .keys()
        .chain(indexed.keys().filter(|path| !source.contains_key(*path)))
    {
        if unread.settled.contains(path) {
            continue;
        }
        let unchanged = match source.get(path).filter(|_| !unread.skipped.contains(path)) {
            Some(&leaf) => match captured(path, &leaf.oid) {
                Some(data) => {
                    super::switch::check_captured_content(wt, path, leaf, data, trust_mode)?
                }
                None => check_content(wt, path, leaf, &mut checker, trust_mode)?,
            },
            None => wt.lstat(path)?.is_none(),
        };
        if !unchanged {
            return Err(WorkflowError::ChangedPath(path.clone()).into());
        }
    }
    Ok(())
}

fn prepare_stash_index<'a>(
    repo: &'a LocalRepository,
    snapshot: &IndexSnapshot,
    sparse: Option<&SparseWorking<'_>>,
    tree: Option<&Tree>,
    skipped: &BTreeSet<Vec<u8>>,
) -> Result<LockFile<'a>, Error> {
    if let (Some(sparse), Some(tree)) = (sparse, tree) {
        let bytes = sparse.stash_index(repo, snapshot.bytes(), tree, skipped)?;
        prepare_index_bytes(repo, snapshot, Some(&bytes))
    } else {
        prepare_index(repo, snapshot, tree)
    }
}
