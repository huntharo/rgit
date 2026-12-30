//! Preflight unified diffs, then publish their worktree and index transition.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
    sync::Arc,
};

use rgit_kernel::{
    merge::{self, BlobPlan, EntryPlan, MergeLabels, Stages},
    oid::{HashKind, Oid},
};

use super::{
    LockFile, RefAction, RefEdit, RefExpectation, RefLog,
    branch::{LocalRepository, WorkflowError, boxed, join, parents, read},
    object::{check_object_store, hash_object},
    switch::{
        Checkout, ConversionRule, Images, IndexSnapshot, Leaf, Projection, Tree, encode_index,
        entry, indexed, tree_index, validate_names,
    },
};
use crate::{
    Error, ObjectId, ObjectKind, Repository,
    filter::{self, Direction},
    fsx::{Anchor, Kind, Root},
    inspection::{store_corrupt, validate_path},
    patch_exchange::FilePatch,
    store::index::{IndexView, cache_tree::Cache},
    store::odb::ObjectDatabase,
};

const STATE: &[u8] = b"rgit-apply";
const PRIVATE_HEADER: &[u8] = b"rgit apply 2\n";
const BLOCK_HEADER: &[u8] = b"rgit apply 3\n";
const BLOCK: usize = 4096;
const GUARD: &[u8] = b"rgit-apply-operation";
const INDEX_LIMIT: usize = 512 * 1024 * 1024;
// A reversible series can touch two whole file images per patch, even
// when each diff contains just a few changed lines. Bound each allocation
// independently from the total deduplicated pre/postimage working set.
const FILE_LIMIT: usize = crate::patch_exchange::IMAGE_LIMIT;
const DATA_LIMIT: usize = 1024 * 1024 * 1024;
pub(super) const JOURNAL_LIMIT: usize = INDEX_LIMIT * 2 + DATA_LIMIT;

impl FilePatch {
    /// Apply's ordered (include, pattern) pairs match the entire destination
    /// path after stripping, reversal and prefixing. Deletions use the source.
    /// An unmatched path is included only when no include rule was supplied.
    pub fn matches_apply_patterns(&self, rules: &[(bool, &[u8])]) -> bool {
        let Some(path) = self.new.as_deref().or(self.old.as_deref()) else {
            return false;
        };
        let mut unmatched = true;
        for &(include, pattern) in rules {
            // Unlike pathspecs or ignore rules, '*' and '?' may cross '/'.
            if crate::store::glob::wild(pattern, path, false, false) {
                return include;
            }
            unmatched &= !include;
        }
        unmatched
    }
}

#[derive(Clone, Copy)]
pub enum ApplyTarget {
    Worktree,
    /// Apply to the worktree, recording new paths as intent-to-add.
    Intent,
    Index,
    Both,
}

/// The result of [`Repository::apply_three_way`].
#[derive(Debug, PartialEq, Eq)]
pub enum ThreeWayApply {
    /// An interrupted apply was completed instead; the patch was not read.
    Recovered,
    /// The merge was published (or, with `check`, only planned). Conflicted
    /// paths hold unmerged stages; `modes` follows the input file order.
    Merged {
        conflicts: Vec<Vec<u8>>,
        modes: Vec<PatchMode>,
    },
}

/// How `apply --3way` combined one file patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchMode {
    /// Merged with the preimage blob named on its `index` line.
    Merged,
    /// A new file applied directly.
    Direct,
    /// The preimage blob is missing (or the patch has no `index` line);
    /// applied directly to the index content.
    MissingBlob,
}

pub(super) type Blobs = BTreeMap<Oid, Arc<Vec<u8>>>;

pub(super) struct PatchPlan {
    pub(super) before: Tree,
    pub(super) after: Tree,
    pub(super) index: Option<(Option<Vec<u8>>, Vec<u8>)>,
    pub(super) staged: Tree,
    pub(super) blobs: Blobs,
    pub(super) private_images: bool,
    /// The object database that `prepare` opened.
    pub(super) db: Option<ObjectDatabase>,
}

pub(super) struct HeadUpdate<'a> {
    pub(super) repo: &'a Repository,
    pub(super) old: Option<ObjectId>,
    pub(super) action: RefAction,
    pub(super) log: &'a RefLog,
    pub(super) branch: &'a [u8],
}

impl Repository {
    pub fn interactive_patch(
        &self,
        source: crate::DiffSource<'_>,
        paths: &[Vec<u8>],
        target: ApplyTarget,
        reverse: bool,
        input: &mut impl std::io::BufRead,
        output: &mut impl std::io::Write,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        if self.recover_apply()? {
            return Ok(());
        }
        let report = self.interactive_patch_report(source, paths)?;
        if report.raw.iter().any(|row| {
            row.old
                .iter()
                .chain(&row.new)
                .any(|entry| !matches!(entry.mode, 0o100644 | 0o100755))
        }) {
            return Err(Error::UnsupportedCapability(
                "interactive patches require regular files",
            ));
        }
        if report.raw.is_empty() {
            writeln!(output, "No changes.")?;
            return Ok(());
        }
        let patches = crate::patch_exchange::parse(&report.diff.patch, 1, reverse)?;
        let patches = crate::patch_exchange::select(patches, input, output)?;
        if patches.is_empty() {
            return Ok(());
        }
        let expected = report
            .raw
            .into_iter()
            .map(|row| {
                let endpoint = if reverse { row.new } else { row.old };
                (
                    row.path,
                    endpoint.map(|entry| Leaf {
                        oid: entry.id.oid(),
                        mode: entry.mode,
                    }),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let local = self.patch_repository()?;
        local.preflight()?;
        let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
        if read(&local.git, STATE, JOURNAL_LIMIT)?.is_some() {
            return Err(changed(STATE));
        }
        let plan =
            PatchPlan::prepare_expected(&local, &patches, target, Some(&expected), None, false)?;
        guard.confirm_ownership()?;
        plan.publish(&local, None)
    }

    pub fn apply_patches(
        &self,
        patches: &[FilePatch],
        target: ApplyTarget,
        check: bool,
    ) -> Result<(), Error> {
        self.apply_with_rejects(patches, target, check, false)
            .map(drop)
    }

    /// Rejected text hunks and the edited worktree share one recovery journal.
    pub fn apply_with_rejects(
        &self,
        patches: &[FilePatch],
        target: ApplyTarget,
        check: bool,
        reject: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let local = self.patch_repository()?;
        local.preflight()?;
        let mut rejected = BTreeMap::new();
        if check {
            if read(&local.git, STATE, JOURNAL_LIMIT)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "interrupted apply; run apply to recover",
                ));
            }
            let _ = PatchPlan::prepare(&local, patches, target)?;
            return Ok(Vec::new());
        }
        let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
        if recover(&local)? {
            return Ok(Vec::new());
        }
        let plan = PatchPlan::prepare_expected(
            &local,
            patches,
            target,
            None,
            reject.then_some(&mut rejected),
            !reject
                && matches!(target, ApplyTarget::Both | ApplyTarget::Index)
                && patches.iter().all(|p| p.old.is_some() && p.old == p.new),
        )?;
        guard.confirm_ownership()?;
        plan.publish(&local, None)?;
        Ok(rejected.into_keys().collect())
    }

    /// `apply --cached` on the index file that `GIT_INDEX_FILE` names, which
    /// may lie anywhere. The repository's own index, worktree and apply
    /// journal are not touched: new blobs are written first, then the file is
    /// locked, compared with the image the patch was planned on and replaced
    /// by one rename. A crash leaves the old or the new file. With `check`
    /// nothing is written.
    ///
    /// A path that names the repository's own index takes the usual route.
    pub fn apply_to_index_file(
        &self,
        patches: &[FilePatch],
        index: &Path,
        check: bool,
    ) -> Result<(), Error> {
        let leaf = index
            .file_name()
            .ok_or_else(|| Error::InvalidPath(index.as_os_str().as_encoded_bytes().to_vec()))?;
        let name = leaf.as_encoded_bytes();
        // `<name>.lock` is the lock of another index beside this one.
        if name.ends_with(b".lock") {
            return Err(Error::InvalidPath(name.to_vec()));
        }
        let parent = index
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // The directory is resolved once, like a policy root. The file and
        // its lock are then reached through the handle.
        let root = Anchor::open(parent, Root::ExplicitDiff)?;
        let own = self.git_dir_anchor()?;
        let named = root.lstat(name)?;
        if (root.id()? == own.id()? && name == b"index")
            || named.is_some_and(|meta| {
                own.lstat(b"index")
                    .is_ok_and(|index| index.is_some_and(|index| index.id == meta.id))
            })
        {
            return self.apply_patches(patches, ApplyTarget::Index, check);
        }
        if named.is_some_and(|meta| !matches!(meta.kind, Kind::File { .. })) {
            return Err(Error::InvalidPath(name.to_vec()));
        }
        let _fsync = self.enter_fsync_policy()?;
        let local = self.patch_repository()?;
        local.preflight()?;
        let plan = PatchPlan::prepare_at(
            &local,
            patches,
            ApplyTarget::Index,
            None,
            None,
            patches.iter().all(|p| p.old.is_some() && p.old == p.new),
            Some((&root, name)),
        )?;
        if check {
            return Ok(());
        }
        plan.publish_index_file(&local, &root, name)
    }

    /// Encode an independent stage-zero index, without evaluating the hunks
    /// against the worktree. Only metadata-only patches may borrow an index ID.
    pub fn patch_ancestor_index(&self, patches: &[FilePatch]) -> Result<Vec<u8>, Error> {
        let local = self.patch_repository()?;
        let db = local.store.object_database()?;
        let mut session = crate::store::odb::ReadSession::new(&db);
        let mut loose = crate::store::odb::LoosePrefixes::default();
        let mut current = None;
        let mut verified = BTreeSet::new();
        let mut base = Tree::new();
        for patch in patches {
            let Some(path) = &patch.old else { continue };
            let mode = patch.old_mode.unwrap_or(0o100644);
            let oid = if let Some((old, _)) = &patch.ids {
                if !(4..=local.hash().byte_len() * 2).contains(&old.len()) {
                    return Err(Error::UnsupportedCapability(
                        "invalid patch preimage ID length",
                    ));
                }
                session.resolve_prefix_cached(old, &mut loose)?
            } else if patch.metadata_only() {
                if current.is_none() {
                    let snapshot = IndexSnapshot::read(&local.git)?;
                    current = Some(indexed(&snapshot.decode(&local)?.entries)?);
                }
                current
                    .as_ref()
                    .and_then(|tree| tree.get(path))
                    .map(|entry| entry.oid)
            } else {
                None
            }
            .ok_or(Error::UnsupportedCapability(
                "missing patch preimage blob for fake ancestor",
            ))?;
            if verified.insert(oid) && session.read(oid)?.kind != crate::store::ObjectKind::Blob {
                return Err(Error::UnsupportedCapability("non-blob patch preimage"));
            }
            if base.insert(path.clone(), Leaf { oid, mode }).is_some() {
                return Err(crate::patch_exchange::mismatch(path));
            }
        }
        validate_names(&local, base.keys().map(Vec::as_slice))?;
        tree_index(&local, None, &base)
    }

    /// `apply --3way`: rebuild each preimage from the blob its `index` line
    /// names, apply the patch to it, and merge that result into the index
    /// (`cached`) or into the index and worktree. Conflicts leave stages 1-3
    /// and `merge.conflictStyle` markers. Like C Git, a file whose preimage
    /// blob is missing falls back to direct application, and every modified
    /// path must already be in the index. Nothing is written before the whole
    /// patch has been planned.
    pub fn apply_three_way(
        &self,
        patches: &[FilePatch],
        cached: bool,
        check: bool,
    ) -> Result<ThreeWayApply, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let local = self.patch_repository()?;
        local.preflight()?;
        let guard = if check {
            if read(&local.git, STATE, JOURNAL_LIMIT)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "interrupted apply; run apply to recover",
                ));
            }
            None
        } else {
            let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
            if recover(&local)? {
                return Ok(ThreeWayApply::Recovered);
            }
            Some(guard)
        };
        if !cached {
            local.workdir()?;
        }
        let snapshot = IndexSnapshot::read(&local.git)?;
        // An unmerged index is refused here, before any object is written.
        let ours = indexed(&snapshot.decode(&local)?.entries)?;
        let paths: BTreeSet<_> = patches
            .iter()
            .flat_map(|p| p.old.iter().chain(p.new.iter()))
            .cloned()
            .collect();
        validate_names(&local, paths.iter().map(Vec::as_slice))?;
        let mut merged = three_way(
            self,
            &local,
            patches,
            &ours,
            MergeLabels {
                ours: b"ours",
                base: b"base",
                theirs: b"theirs",
            },
            cached,
            true,
        )?;
        snapshot.confirm(&local.git)?;
        let outcome = ThreeWayApply::Merged {
            conflicts: merged.conflicts,
            modes: merged.modes,
        };
        let Some(guard) = guard else {
            return Ok(outcome);
        };
        // The three-way plan may replace its stage-zero image with conflict
        // rows. Carry TREE only to the final image, from the checked snapshot.
        if let Some((current, next)) = merged.plan.index.take() {
            if current.as_deref() != snapshot.bytes() {
                return Err(changed(b"index"));
            }
            merged.plan.index = Some(carry_trees(local.hash(), current, next)?);
        }
        super::failpoint("apply.three-way-planned")?;
        guard.confirm_ownership()?;
        merged.plan.publish(&local, None)?;
        Ok(outcome)
    }

    /// Resume a journal without reading another patch. Returns whether there
    /// was an interrupted operation.
    pub fn recover_apply(&self) -> Result<bool, Error> {
        // Every other apply entry point reopens and checks the repository, so
        // the usual answer needs only this lookup.
        if self.git_dir_anchor()?.lstat(STATE)?.is_none() {
            return Ok(false);
        }
        let _fsync = self.enter_fsync_policy()?;
        let local = self.patch_repository()?;
        local.preflight()?;
        if read(&local.git, STATE, JOURNAL_LIMIT)?.is_none() {
            return Ok(false);
        }
        let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
        guard.confirm_ownership()?;
        recover(&local)
    }

    pub(super) fn patch_repository(&self) -> Result<LocalRepository, Error> {
        // A redirect can change while the caller reads patch input, even
        // when the .git directory itself still has the same identity.
        let local = LocalRepository::from_store(crate::store::Repository::discover_transport(
            self.work_dir().unwrap_or(self.git_dir()),
        )?)?;
        for (ours, reopened) in [
            (self.git_dir_anchor()?, &local.git),
            (self.common_anchor()?, &local.common),
        ] {
            if ours.id()? != reopened.id()? {
                return Err(Error::UnsupportedCapability("repository roots changed"));
            }
        }
        if self.work_dir().is_some() && self.worktree_anchor()?.id()? != local.workdir()?.id()? {
            return Err(Error::UnsupportedCapability("repository worktree changed"));
        }
        check_object_store(&local.common)?;
        Ok(local)
    }
}

fn carry_trees(
    hash: HashKind,
    before: Option<Vec<u8>>,
    image: Vec<u8>,
) -> Result<(Option<Vec<u8>>, Vec<u8>), Error> {
    let after = match &before {
        Some(old) => Cache::carry(hash, old, image)?,
        None => image,
    };
    Ok((before, after))
}

/// An edit without path changes can keep all row offsets, even for v4.
/// Version conversions and extension policies still need the complete writer.
fn fixed_rows(local: &LocalRepository, view: &IndexView) -> Result<bool, Error> {
    let version = local.index_version(Some(view.image()))?;
    Ok(
        (version == 4) == view.image().starts_with(b"DIRC\0\0\0\x04")
            && view.can_refresh()
            && view.extension(b"TREE").is_some()
            && crate::index_ext::extensions(view.extension_bytes())?
                .iter()
                .all(|(tag, _)| matches!(tag, b"TREE" | b"IEOT" | b"EOIE"))
            && (0..view.len()).all(|i| view.plain(i)),
    )
}

fn patch_image(view: &IndexView, hash: HashKind, after: &Tree) -> Result<Vec<u8>, Error> {
    let mut cache = Cache::read(view, hash).unwrap_or_default();
    for (path, leaf) in after {
        if !matches!(leaf.mode, 0o100644 | 0o100755 | 0o120000 | 0o160000) {
            return Err(rgit_kernel::KernelError::InvalidIndexEntry.into());
        }
        let old = view.stage_zero(path).ok_or_else(|| changed(path))?;
        if old.id.oid() != leaf.oid || old.mode != leaf.mode {
            cache.invalidate(path);
        }
    }
    cache.replace_with(view, |out| {
        let mut first_dirty = super::index::stat::smudge_view(view, hash, out);
        for (path, leaf) in after {
            let offset = view.record_offset(view.lower_bound(path));
            first_dirty = Some(first_dirty.map_or(offset, |d| d.min(offset)));
            let row = &mut out[offset..offset + 40 + hash.byte_len()];
            row[..40].fill(0);
            row[24..28].copy_from_slice(&leaf.mode.to_be_bytes());
            row[40..].copy_from_slice(leaf.oid.as_bytes());
        }
        Ok(first_dirty)
    })
}

impl PatchPlan {
    pub(super) fn prepare(
        local: &LocalRepository,
        patches: &[FilePatch],
        target: ApplyTarget,
    ) -> Result<Self, Error> {
        let plan = Self::prepare_expected(local, patches, target, None, None, false)?;
        plan.check(local)?;
        Ok(plan)
    }

    /// Plan without comparing the worktree against the plan again: `publish`
    /// does that before its first write.
    fn prepare_expected(
        local: &LocalRepository,
        patches: &[FilePatch],
        target: ApplyTarget,
        expected: Option<&BTreeMap<Vec<u8>, Option<Leaf>>>,
        rejected: Option<&mut BTreeMap<Vec<u8>, Vec<u8>>>,
        same_paths: bool,
    ) -> Result<Self, Error> {
        Self::prepare_at(local, patches, target, expected, rejected, same_paths, None)
    }

    /// [`Self::prepare_expected`] on the index file `index_at` names instead
    /// of the repository's own, as its directory and name.
    fn prepare_at(
        local: &LocalRepository,
        patches: &[FilePatch],
        target: ApplyTarget,
        expected: Option<&BTreeMap<Vec<u8>, Option<Leaf>>>,
        mut rejected: Option<&mut BTreeMap<Vec<u8>, Vec<u8>>>,
        same_paths: bool,
        index_at: Option<(&Anchor, &[u8])>,
    ) -> Result<Self, Error> {
        let hash = local.hash();
        let worktree = if matches!(target, ApplyTarget::Index) {
            None
        } else {
            Some(local.workdir()?)
        };
        let interactive_index = expected.is_some() && matches!(target, ApplyTarget::Index);
        let trust_mode = matches!(target, ApplyTarget::Index)
            || (!cfg!(windows)
                && local
                    .store
                    .config()
                    .boolean(b"core", b"filemode")?
                    .unwrap_or(true));
        let paths: BTreeSet<_> = patches
            .iter()
            .flat_map(|p| p.old.iter().chain(p.new.iter()))
            .cloned()
            .collect();
        let mut intents = BTreeSet::new();
        let mut snapshot = if matches!(target, ApplyTarget::Worktree) {
            None
        } else {
            let (root, name) = index_at.unwrap_or((&local.git, b"index"));
            Some(IndexSnapshot::read_at(root, name)?)
        };
        let view = match &mut snapshot {
            Some(snapshot) if same_paths => snapshot.take_view(local)?,
            _ => None,
        };
        let fixed = match &view {
            Some(view) => fixed_rows(local, view)?,
            None => false,
        };
        let (index_bytes, mut staged) = match (&view, snapshot) {
            (Some(view), _) if fixed => {
                if local.store.settings().ignore_case || cfg!(windows) {
                    validate_names(local, view.iter().map(|row| row.path))?;
                }
                // Only standalone apply can project the index this way. The am
                // caller needs the complete staged tree to construct a commit.
                let mut names = paths.clone();
                names.insert(b".gitattributes".to_vec());
                for path in &paths {
                    for parent in parents(path) {
                        names.insert(join(parent, b".gitattributes"));
                    }
                }
                let staged = names
                    .into_iter()
                    .filter_map(|path| {
                        let row = view.stage_zero(&path)?;
                        Some((
                            path,
                            Leaf {
                                mode: row.mode,
                                oid: row.id.oid(),
                            },
                        ))
                    })
                    .collect();
                (None, staged)
            }
            (Some(view), _) => {
                // The full writer needs all rows, but the preimage has already
                // passed checksum, ordering, path and D/F checks.
                let entries = view.iter().map(|row| row.to_stored()).collect::<Vec<_>>();
                crate::inspection::ResolveUndo::decode(view.extension_bytes(), hash, &entries)?;
                (None, super::switch::indexed_gitlinks(&entries, false)?)
            }
            (None, Some(snapshot)) => {
                let mut decoded = snapshot.decode(local)?;
                if matches!(target, ApplyTarget::Intent) || interactive_index {
                    for entry in &mut decoded.entries {
                        if entry.intent_to_add {
                            intents.insert(entry.path.clone());
                            entry.intent_to_add = false;
                        }
                    }
                }
                let staged = super::switch::indexed_gitlinks(&decoded.entries, false)?;
                (snapshot.into_bytes(), staged)
            }
            (None, None) => {
                // The index stays as it is, and like C Git a plain patch does not
                // look at it: neither its size nor its state matters. These
                // modes do need the rows of the paths they touch.
                let gitlink = Some(0o160000);
                let staged = if expected.is_some()
                    || rejected.is_some()
                    || patches
                        .iter()
                        .any(|p| p.old_mode == gitlink || p.new_mode == gitlink)
                {
                    let mut names = paths.clone();
                    names.insert(b".gitattributes".to_vec());
                    for path in &paths {
                        names.insert([path, b".rej".as_slice()].concat());
                        for parent in parents(path) {
                            names.insert(join(parent, b".gitattributes"));
                        }
                    }
                    touched_leaves(local, &names)?
                } else {
                    Tree::new()
                };
                (None, staged)
            }
        };
        // The interactive diff treats intent-to-add as absent. Only replace
        // placeholders for selected paths, preserving all other intent bits.
        if interactive_index {
            for path in &paths {
                if intents.remove(path) {
                    staged.remove(path);
                }
            }
        }
        validate_names(local, paths.iter().map(Vec::as_slice))?;
        let db = local.store.object_database()?;
        let rules = worktree
            .map(|wt| Projection::read(local, wt, &staged, &staged, &paths, (&db, None), false))
            .transpose()?;
        let plain = rules.as_ref().map_or(Ok(true), Projection::plain)?;
        if !plain && matches!(target, ApplyTarget::Worktree) && staged.is_empty() {
            // Staging a converted file can depend on its indexed line endings.
            staged = touched_leaves(local, &paths)?;
        }
        let mut session = crate::store::odb::ReadSession::new(&db);
        // C Git writes no objects when it patches only the worktree. Keep the
        // images in the recovery journal instead, also when a filter means
        // that they are not what the index names.
        let private_images = matches!(target, ApplyTarget::Worktree | ApplyTarget::Intent)
            || rules.as_ref().is_some_and(Projection::has_filters);
        let mut blobs = Blobs::new();
        let mut source = Tree::new();
        let mut before_worktree = Tree::new();
        let mut bytes = 0usize;
        let mut directories = Directories::default();
        for path in &paths {
            let mut leaf = match (worktree, &rules) {
                _ if staged.get(path).is_some_and(|leaf| leaf.mode == 0o160000) => {
                    staged.get(path).copied()
                }
                (Some(wt), Some(rules)) => {
                    let image = directories.read(wt, path, hash)?;
                    let conversion = match &image {
                        Some((leaf, _)) if !plain && leaf.mode != 0o120000 => {
                            Some(rules.for_path(path)?).filter(ConversionRule::active)
                        }
                        _ => None,
                    };
                    match (image, conversion) {
                        (None, _) => None,
                        (Some((leaf, raw)), None) => {
                            before_worktree.insert(path.clone(), leaf);
                            put_blob(&mut blobs, &mut bytes, leaf.oid, raw)?;
                            Some(leaf)
                        }
                        (Some((leaf, raw)), Some(conversion)) => {
                            before_worktree.insert(path.clone(), leaf);
                            let data = filter::clean(
                                &local.store,
                                conversion.filter.as_ref(),
                                path,
                                &raw,
                            )?;
                            let index = staged.get(path).filter(|index| index.mode != 0o120000);
                            let matches_blob = data.is_none() && index == Some(&leaf);
                            let data = conversion.builtin.clean_tracked(
                                data.unwrap_or_else(|| raw.clone()),
                                matches_blob,
                                || match index {
                                    Some(index) => Ok(crate::conversion::index_preserves_crlf(
                                        &session.read(index.oid)?.data,
                                    )),
                                    None => Ok(false),
                                },
                            )?;
                            let oid = super::hash_object(hash, ObjectKind::Blob, &data)?.oid();
                            put_blob(&mut blobs, &mut bytes, leaf.oid, raw)?;
                            put_blob(&mut blobs, &mut bytes, oid, data)?;
                            Some(Leaf { oid, ..leaf })
                        }
                    }
                }
                _ => staged.get(path).copied(),
            };
            // Keep the observed mode in before_worktree for publication and
            // recovery. Only the logical preimage inherits the index mode.
            if !trust_mode
                && (matches!(target, ApplyTarget::Both) || expected.is_some())
                && let (Some(file), Some(index)) = (&mut leaf, staged.get(path))
                && regular(file.mode)
                && regular(index.mode)
            {
                file.mode = index.mode;
            }
            if matches!(target, ApplyTarget::Both) && leaf.as_ref() != staged.get(path) {
                return Err(Error::Other(Box::new(
                    crate::patch_exchange::IndexMismatch(path.to_vec()),
                )));
            }
            if expected.is_some_and(|expected| expected.get(path) != Some(&leaf)) {
                return Err(changed(path));
            }
            if let Some(leaf) = leaf {
                source.insert(path.clone(), leaf);
            }
        }

        let mut after = source.clone();
        // Renames within one diff can form cycles. Displace an occupied
        // destination only when a later move will consume that preimage.
        // Ordinary edits still read the previous hunk's result.
        let rename =
            |p: &FilePatch| !p.copy && p.old.is_some() && p.new.is_some() && p.old != p.new;
        let mut pending: BTreeSet<_> = patches
            .iter()
            .filter(|p| rename(p))
            .filter_map(|p| p.old.as_ref())
            .collect();
        let mut displaced = Tree::new();
        let mut created = if rejected.is_none() {
            create_files(patches, hash)
        } else {
            BTreeMap::new()
        };
        for (position, patch) in patches.iter().enumerate() {
            let old = patch
                .old
                .as_ref()
                .map(|path| {
                    if patch.copy {
                        return source.get(path).copied().ok_or_else(|| changed(path));
                    }
                    if rename(patch) {
                        pending.remove(path);
                        if let Some(leaf) = displaced.remove(path) {
                            return Ok(leaf);
                        }
                    }
                    after.remove(path).ok_or_else(|| changed(path))
                })
                .transpose()?;
            if rename(patch)
                && let Some(to) = &patch.new
                && let Some(leaf) = after.remove(to)
                && (!pending.contains(to) || displaced.insert(to.clone(), leaf).is_some())
            {
                return Err(crate::patch_exchange::mismatch(to));
            }
            if let Some(old) = old
                && let Some(mode) = patch.old_mode
                && old.mode != mode
                && (trust_mode
                    || matches!(target, ApplyTarget::Both)
                    || !regular(old.mode)
                    || !regular(mode))
            {
                return Err(changed(patch.old.as_deref().unwrap_or_default()));
            }
            let name = patch
                .new
                .as_deref()
                .or(patch.old.as_deref())
                .ok_or_else(|| store_corrupt("Patch has no path"))?;
            // A gitlink hunk edits the synthetic Subproject line. Neither
            // commit lives in this database and neither is a file image.
            if old.is_some_and(|leaf| leaf.mode == 0o160000) || patch.new_mode == Some(0o160000) {
                if old.is_some_and(|leaf| leaf.mode != 0o160000)
                    || patch.new_mode.is_some_and(|mode| mode != 0o160000)
                    || matches!(target, ApplyTarget::Intent)
                {
                    return Err(Error::UnsupportedCapability("gitlink patch type change"));
                }
                let id = old.map_or(ObjectId::null(hash), |leaf| leaf.oid.into());
                let input = if old.is_some() {
                    format!("Subproject commit {id}\n")
                } else {
                    String::new()
                };
                let data = patch.edit_blob(input.as_bytes(), name, id)?;
                if let Some(path) = &patch.new {
                    let hex = data
                        .strip_prefix(b"Subproject commit ")
                        .and_then(|s| s.strip_suffix(b"\n"))
                        .ok_or_else(|| changed(name))?;
                    let next = ObjectId::from_hex(hex)?;
                    if next.kind() != hash || next.is_null() || after.contains_key(path) {
                        return Err(changed(name));
                    }
                    after.insert(
                        path.clone(),
                        Leaf {
                            oid: next.oid(),
                            mode: 0o160000,
                        },
                    );
                } else if !data.is_empty() {
                    return Err(changed(name));
                }
                continue;
            }
            if let Some(leaf) = old
                && let std::collections::btree_map::Entry::Vacant(slot) = blobs.entry(leaf.oid)
            {
                let object = session.read(leaf.oid)?;
                if object.kind != crate::store::ObjectKind::Blob {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Blob,
                        actual: object.kind.into(),
                    });
                }
                bytes = add_size(bytes, object.data.len())?;
                slot.insert(Arc::new(object.data));
            }
            let input = old
                .and_then(|leaf| blobs.get(&leaf.oid))
                .map_or(&[][..], |data| data.as_slice());
            let old_id = old.map_or(ObjectId::null(hash), |leaf| leaf.oid.into());
            let mut known = None;
            let data = if let Some(file) = created.remove(&position) {
                let (data, id) = file?;
                known = Some(id);
                data
            } else if let Some(rejects) = rejected.as_deref_mut() {
                let mut body = Vec::new();
                let data = patch.edit_rejecting(input, name, old_id, &mut body)?;
                if !body.is_empty() {
                    if patch.old != patch.new {
                        return Err(Error::UnsupportedCapability(
                            "rejects for file creation, removal or rename",
                        ));
                    }
                    let sidecar = [name, b".rej"].concat();
                    validate_path(&sidecar)?;
                    if paths.contains(&sidecar)
                        || staged.contains_key(&sidecar)
                        || rejects.insert(sidecar, body).is_some()
                    {
                        return Err(changed(name));
                    }
                }
                data
            } else {
                patch.edit_blob(input, name, old_id)?
            };
            if let Some(path) = &patch.new {
                if after.contains_key(path) {
                    return Err(changed(path));
                }
                let mode = patch
                    .new_mode
                    .or(old.map(|leaf| leaf.mode))
                    .unwrap_or(0o100644);
                if mode == 0o120000 && (data.is_empty() || data.contains(&0) || data.len() > 1023) {
                    return Err(Error::UnsupportedCapability(
                        "invalid symbolic link patch payload",
                    ));
                }
                let id = match known {
                    Some(id) => id,
                    None => super::hash_object(hash, ObjectKind::Blob, &data)?.oid(),
                };
                after.insert(path.clone(), Leaf { oid: id, mode });
                put_blob(&mut blobs, &mut bytes, id, data)?;
            } else if !data.is_empty() {
                return Err(changed(name));
            }
        }
        if let Some((path, _)) = displaced.first_key_value() {
            return Err(changed(path));
        }
        let partial = rejected.as_ref().is_some_and(|files| !files.is_empty());
        let mut index_tree = if partial || matches!(target, ApplyTarget::Intent) {
            Tree::new()
        } else {
            std::mem::take(&mut staged)
        };
        for path in &paths {
            index_tree.remove(path);
        }
        index_tree.extend(after.iter().map(|(path, leaf)| (path.clone(), *leaf)));
        let index = if matches!(target, ApplyTarget::Worktree) {
            None
        } else if let Some(view) = view {
            let image = if fixed {
                patch_image(&view, hash, &after)?
            } else {
                validate_names(local, index_tree.keys().map(Vec::as_slice))?;
                let image = tree_index(local, Some(view.image()), &index_tree)?;
                Cache::carry_from_view(hash, &view, image)?
            };
            Some((Some(view.into_image()), image))
        } else if partial {
            // Git discards the whole index transaction on any reject. Keep
            // the original image as a CAS guard across checkout and replay.
            index_bytes.map(|bytes| (Some(bytes.clone()), bytes))
        } else if matches!(target, ApplyTarget::Intent) || !intents.is_empty() {
            let intent_only = matches!(target, ApplyTarget::Intent);
            // Only creations get an empty-blob placeholder. Existing tracked
            // files retain their original index contents, even when edited.
            let empty = hash_object(hash, ObjectKind::Blob, b"")?.oid();
            for (path, leaf) in &after {
                if intent_only && !source.contains_key(path) && !staged.contains_key(path) {
                    staged.insert(
                        path.clone(),
                        Leaf {
                            oid: empty,
                            mode: leaf.mode,
                        },
                    );
                    intents.insert(path.clone());
                }
            }
            let result = if intent_only {
                put_blob(&mut blobs, &mut bytes, empty, Vec::new())?;
                &staged
            } else {
                &index_tree
            };
            validate_names(local, result.keys().map(Vec::as_slice))?;
            let entries = result
                .iter()
                .map(|(path, leaf)| {
                    let mut row = entry(path, *leaf);
                    row.intent_to_add = intents.contains(path);
                    row
                })
                .collect::<Vec<_>>();
            let version = local.index_version(index_bytes.as_deref())?;
            let image = encode_index(hash, version, &entries)?;
            Some(carry_trees(hash, index_bytes, image)?)
        } else {
            validate_names(local, index_tree.keys().map(Vec::as_slice))?;
            let image = tree_index(local, index_bytes.as_deref(), &index_tree)?;
            Some(carry_trees(hash, index_bytes, image)?)
        };
        let (before, mut after) = if let Some(rules) = &rules {
            // Use the preimage rules even when the patch deletes them.
            // This matches Git's content-verifying path and keeps checkout
            // independent of index timestamp resolution.
            let mut projected = Tree::new();
            for (path, mut leaf) in after {
                if leaf.mode == 0o160000 {
                    continue;
                }
                // A Windows worktree can only report 100644 on replay.
                // The index_tree above retains the patch's executable bit.
                if cfg!(windows) && leaf.mode == 0o100755 {
                    leaf.mode = 0o100644;
                }
                if source.get(&path) == Some(&leaf)
                    && let Some(&raw) = before_worktree.get(&path)
                {
                    projected.insert(path, raw);
                    continue;
                }
                let canonical = blobs.get(&leaf.oid).ok_or_else(|| changed(&path))?;
                let rule = (!plain && leaf.mode != 0o120000)
                    .then(|| rules.for_path(&path))
                    .transpose()?
                    .filter(ConversionRule::needs_conversion);
                let Some(rule) = rule else {
                    projected.insert(path, leaf);
                    continue;
                };
                let physical = rule.builtin.checkout(canonical.to_vec())?;
                let output = filter::convert(
                    &local.store,
                    rule.filter.as_ref(),
                    Direction::Smudge,
                    &path,
                    &physical,
                )?;
                let data = output.unwrap_or(physical);
                let oid = super::hash_object(hash, ObjectKind::Blob, &data)?.oid();
                projected.insert(path, Leaf { oid, ..leaf });
                put_blob(&mut blobs, &mut bytes, oid, data)?;
            }
            (before_worktree, projected)
        } else {
            (Tree::new(), Tree::new())
        };
        if let Some(rejects) = rejected
            && !rejects.is_empty()
        {
            let wt = local.workdir()?;
            // A sidecar is raw worktree data, never an index entry or a
            // filter input. Refuse occupied destinations before publication.
            for (path, body) in rejects {
                if read_image(wt, path, hash)?.is_some() {
                    return Err(changed(path));
                }
                let oid = hash_object(hash, ObjectKind::Blob, body)?.oid();
                put_blob(&mut blobs, &mut bytes, oid, std::mem::take(body))?;
                after.insert(
                    path.clone(),
                    Leaf {
                        oid,
                        mode: 0o100644,
                    },
                );
            }
            validate_names(local, after.keys().map(Vec::as_slice))?;
        }
        if !partial && !matches!(target, ApplyTarget::Intent) {
            staged = index_tree;
        }
        drop(session);
        Ok(Self {
            before,
            after,
            index,
            staged,
            blobs,
            private_images,
            db: Some(db),
        })
    }

    pub(super) fn checkout(
        local: &LocalRepository,
        before: Tree,
        after: Tree,
    ) -> Result<Self, Error> {
        let current = read(&local.git, b"index", INDEX_LIMIT)?;
        let next = tree_index(local, current.as_deref(), &after)?;
        let paths = changed_paths(&before, &after);
        let wt = local.workdir()?;
        let db = local.store.object_database()?;
        let checkout = Checkout::new(local, Some(wt), &before, &after, &paths, true, &db)?;
        let mut blobs = Blobs::new();
        let mut raw_before = Tree::new();
        let mut raw_after = Tree::new();
        let mut size = 0;
        for path in paths {
            if let Some((leaf, data)) = read_image(wt, &path, local.hash())? {
                raw_before.insert(path, leaf);
                put_blob(&mut blobs, &mut size, leaf.oid, data)?;
            }
        }
        checkout.visit_files(|path, leaf, data| {
            let oid = super::hash_object(local.hash(), ObjectKind::Blob, &data)?.oid();
            raw_after.insert(path.to_vec(), Leaf { oid, ..leaf });
            put_blob(&mut blobs, &mut size, oid, data)
        })?;
        checkout.confirm(wt)?;
        let plan = Self {
            before: raw_before,
            staged: after,
            after: raw_after,
            index: Some((current, next)),
            blobs,
            private_images: checkout.filter_attributes(),
            db: None,
        };
        plan.check(local)?;
        Ok(plan)
    }

    fn check(&self, local: &LocalRepository) -> Result<(), Error> {
        if !self.before.is_empty() || !self.after.is_empty() {
            let paths = changed_paths(&self.before, &self.after);
            let db = local.store.object_database()?;
            let wt = local.workdir()?;
            let checkout = Checkout::raw(
                local,
                wt,
                &self.before,
                &self.after,
                None,
                &paths,
                Images::shared(&self.blobs),
                (&db, Some(&self.blobs)),
                false,
            )?;
            checkout.refuse_untracked_overwrites(&self.before)?;
        }
        Ok(())
    }

    pub(super) fn publish(
        self,
        local: &LocalRepository,
        guard_ref: Option<HeadUpdate<'_>>,
    ) -> Result<(), Error> {
        if guard_ref.is_none()
            && self.index.is_none()
            && changed_paths(&self.before, &self.after).len() < 2
            && !super::object::failpoint_active()
        {
            // One rename or removal publishes the whole patch. There is no
            // intermediate state that a journal could complete.
            return self
                .effects(local, false, false, Images::shared(&self.blobs), true)
                .and_then(|effects| {
                    effects.confirm()?;
                    effects.worktree()
                });
        }
        let mut state_lock =
            LockFile::private(&local.git, STATE, crate::fsx::FsyncComponent::Index)?;
        if local.git.lstat(STATE)?.is_some() {
            return Err(changed(STATE));
        }
        let mut needed = BTreeSet::new();
        if !self.private_images {
            needed.extend(
                self.before
                    .values()
                    .chain(self.after.values())
                    .map(|leaf| leaf.oid),
            );
        }
        if self.index.is_some() {
            needed.extend(
                self.staged
                    .values()
                    .filter(|leaf| self.blobs.contains_key(&leaf.oid))
                    .map(|leaf| leaf.oid),
            );
        }
        needed.retain(|id| self.blobs.contains_key(id));
        if !needed.is_empty() {
            // Refuse a changed worktree before writing the first object.
            self.check(local)?;
        }
        let mut installs = crate::write::object::WriteReader::default();
        for id in needed {
            if let Some(data) = self.blobs.get(&id)
                && installs
                    .install(&local.common, local.hash(), ObjectKind::Blob, data)?
                    .oid()
                    != id
            {
                return Err(store_corrupt("Patch blob hash mismatch"));
            }
        }
        // The journal keeps one owner from its publication to its removal.
        let guard = state_lock.guard();
        let mut published = None;
        let publish = || -> Result<(), Error> {
            // An index is replaced as a whole, so that patch is confirmed
            // before its journal appears. Otherwise once is enough, after
            // the journal and as close to the first change as possible.
            let late = self.index.is_none() && !super::object::failpoint_active();
            let effects = self.effects(local, false, false, Images::shared(&self.blobs), late)?;
            self.write_journal(local.hash(), &mut |bytes| state_lock.write_all(bytes))?;
            state_lock.commit()?;
            published = local.git.lstat(STATE)?;
            super::failpoint("apply.journal-published")?;
            if let Err(error) = effects.confirm() {
                // Nothing has changed, so there is nothing to complete.
                clear(local, guard.as_deref(), |current| {
                    Ok(published == Some(current))
                })?;
                return Err(error);
            }
            effects.worktree()?;
            effects.index()?;
            Ok(())
        };
        if let Some(update) = guard_ref {
            update.repo.edit_refs_on_head(
                RefEdit {
                    name: b"HEAD".to_vec(),
                    action: update.action,
                    expected: update
                        .old
                        .map_or(RefExpectation::MustNotExist, RefExpectation::MustEqual),
                },
                update.log,
                update.branch,
                || {
                    publish()?;
                    Ok(true)
                },
            )?;
        } else {
            publish()?;
        }
        clear(local, guard.as_deref(), |current| {
            Ok(published == Some(current))
        })
    }

    /// Publish an index-only plan to the index file `name` in `root`. One
    /// rename is the whole publication, so there is no journal to complete.
    fn publish_index_file(
        self,
        local: &LocalRepository,
        root: &Anchor,
        name: &[u8],
    ) -> Result<(), Error> {
        if !self.before.is_empty() || !self.after.is_empty() {
            return Err(Error::UnsupportedCapability(
                "worktree changes with an alternate index",
            ));
        }
        let Some((before, after)) = &self.index else {
            return Ok(());
        };
        // Objects before names: the new index must not name a missing blob.
        let mut installs = crate::write::object::WriteReader::default();
        for leaf in self.staged.values() {
            if let Some(data) = self.blobs.get(&leaf.oid)
                && installs
                    .install(&local.common, local.hash(), ObjectKind::Blob, data)?
                    .oid()
                    != leaf.oid
            {
                return Err(store_corrupt("Patch blob hash mismatch"));
            }
        }
        super::failpoint("apply.index-file-before-lock")?;
        let mut lock = LockFile::acquire_at(root, name, crate::fsx::FsyncComponent::Index)?;
        // Compare under the lock with the image the plan was built on.
        if read(root, name, INDEX_LIMIT)? != *before {
            return Err(changed(name));
        }
        lock.write_all(after)?;
        lock.sync_content()?;
        super::failpoint("apply.index-file-locked")?;
        lock.confirm_ownership()?;
        lock.publish_synced()?;
        super::failpoint("apply.index-file-published")
    }

    /// Stream the journal, borrowing each image instead of copying them all.
    fn write_journal(
        &self,
        hash: HashKind,
        put: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        // In a normal indexed apply the two images dwarf the rest of
        // the journal. Emit the same length-prefixed fields directly,
        // without first allocating another two index-sized buffers.
        if !self.private_images
            && let Some((old, new)) = &self.index
        {
            let blocks = changed_blocks(old.as_deref().unwrap_or_default(), new, hash);
            let mut header = self.encode_header(blocks.is_none())?;
            let old = old.as_deref().unwrap_or_default();
            let size = header
                .len()
                .saturating_add(8)
                .saturating_add(old.len())
                .saturating_add(new.len());
            if size > JOURNAL_LIMIT {
                return Err(Error::UnsupportedCapability("patch journal byte limit"));
            }
            if let Some(blocks) = blocks {
                // The embedded plan contains only worktree transitions.
                put(BLOCK_HEADER)?;
                put(&(header.len() as u32).to_be_bytes())?;
                put(&header)?;
                super::failpoint("apply.journal-header-written")?;
                return put(&blocks);
            }
            header.extend_from_slice(&(old.len() as u32).to_be_bytes());
            put(&header)?;
            put(old)?;
            put(&(new.len() as u32).to_be_bytes())?;
            return put(new);
        }
        let plan = self.encode()?;
        if !self.private_images {
            return put(&plan);
        }
        let mut pending = PRIVATE_HEADER.to_vec();
        let mut size = pending.len();
        for bytes in std::iter::once(plan.as_slice()).chain(
            self.image_ids()
                .iter()
                .filter_map(|id| Some((id.as_bytes(), self.blobs.get(id)?.as_slice())))
                .flat_map(|(id, data)| [id, data]),
        ) {
            size = size.saturating_add(4).saturating_add(bytes.len());
            if size > JOURNAL_LIMIT {
                return Err(Error::UnsupportedCapability("patch journal byte limit"));
            }
            pending.extend_from_slice(&u32::try_from(bytes.len()).map_err(boxed)?.to_be_bytes());
            let direct = bytes.len() > 128 * 1024;
            if direct || pending.len() + bytes.len() > 256 * 1024 {
                put(&pending)?;
                pending.clear();
            }
            if direct {
                put(bytes)?;
            } else {
                pending.extend_from_slice(bytes);
            }
        }
        put(&pending)
    }

    fn image_ids(&self) -> BTreeSet<Oid> {
        self.before
            .values()
            .chain(self.after.values())
            .map(|leaf| leaf.oid)
            .collect()
    }

    pub(super) fn replay_checkout(
        &self,
        local: &LocalRepository,
        images: Images,
    ) -> Result<(), Error> {
        let effects = self.effects(local, true, true, images, false)?;
        effects.confirm()?;
        effects.worktree()?;
        effects.index()
    }

    fn effects<'a>(
        &self,
        local: &'a LocalRepository,
        recovery: bool,
        checkout_recovery: bool,
        images: Images,
        immediate: bool,
    ) -> Result<Effects<'a>, Error> {
        let mut index = None;
        let mut write_index = false;
        if let Some((before, after)) = &self.index {
            let mut lock =
                LockFile::acquire_at(&local.git, b"index", crate::fsx::FsyncComponent::Index)?;
            // Stream the usual byte-for-byte CAS under the lock. For a
            // replay (or a competing writer) retain the full comparison,
            // including checkout's exception for its own installed stats.
            let published = if !recovery
                && before.as_ref() != Some(after)
                && super::index::matches_index_snapshot(&local.git, before.as_deref())?
            {
                false
            } else {
                let current = read(&local.git, b"index", INDEX_LIMIT)?;
                let published = current.as_deref().is_some_and(|current| {
                    current == after.as_slice()
                        || checkout_recovery
                            && super::index::stat::same_except_stats(current, after, local.hash())
                });
                if !published && &current != before {
                    return Err(changed(b"index"));
                }
                published
            };
            if !published {
                lock.write_all(after)?;
                lock.sync_content()?;
                write_index = true;
            }
            index = Some(lock);
        }
        let mut checkout = None;
        let paths = changed_paths(&self.before, &self.after);
        if !paths.is_empty() {
            let wt = local.workdir()?;
            let mut source = self.before.clone();
            let mut remaining = paths;
            if recovery {
                for path in remaining.clone() {
                    let image = inspect_image(wt, &path, local.hash(), checkout_recovery, false)?
                        .map(|(leaf, _)| leaf);
                    if image.as_ref() == self.after.get(&path) {
                        if image.is_some()
                            || !checkout_recovery
                            || parents(&path).any(|parent| {
                                self.after
                                    .get(parent)
                                    .is_some_and(|target| source.get(parent) == Some(target))
                            })
                        {
                            remaining.remove(&path);
                        }
                        if let Some(leaf) = image {
                            source.insert(path, leaf);
                        } else {
                            source.remove(&path);
                        }
                    } else if image.as_ref() != self.before.get(&path) {
                        return Err(changed(&path));
                    }
                }
            }
            let opened;
            let db = match &self.db {
                Some(db) => db,
                None => {
                    opened = local.store.object_database()?;
                    &opened
                }
            };
            let plan = Checkout::raw(
                local,
                wt,
                &source,
                &self.after,
                checkout_recovery.then_some(&self.before),
                &remaining,
                images,
                (db, Some(&self.blobs)),
                immediate,
            )?;
            plan.refuse_untracked_overwrites(&source)?;
            checkout = Some((wt, plan));
        }
        Ok(Effects {
            checkout,
            index,
            write_index,
        })
    }

    fn encode_header(&self, indexed: bool) -> Result<Vec<u8>, Error> {
        let mut out = b"rgit apply 1\n".to_vec();
        for tree in [&self.before, &self.after] {
            put_field(&mut out, &tree.len().to_be_bytes())?;
            for (path, leaf) in tree {
                put_field(&mut out, path)?;
                put_field(&mut out, &leaf.mode.to_be_bytes())?;
                put_field(&mut out, leaf.oid.as_bytes())?;
            }
        }
        out.push(u8::from(indexed));
        Ok(out)
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = self.encode_header(self.index.is_some())?;
        if let Some((old, new)) = &self.index {
            put_field(&mut out, old.as_deref().unwrap_or_default())?;
            put_field(&mut out, new)?;
        }
        Ok(out)
    }

    pub(super) fn decode_images(mut data: &[u8], hash: HashKind) -> Result<Self, Error> {
        let mut plan = Self::decode(field(&mut data)?, hash)?;
        plan.private_images = true;
        while !data.is_empty() {
            let id = Oid::from_bytes(hash, field(&mut data)?)?;
            let bytes = field(&mut data)?;
            if super::hash_object(hash, ObjectKind::Blob, bytes)?.oid() != id
                || plan.blobs.insert(id, Arc::new(bytes.to_vec())).is_some()
            {
                return Err(bad_journal());
            }
        }
        Ok(plan)
    }

    pub(super) fn decode(data: &[u8], hash: HashKind) -> Result<Self, Error> {
        let mut data = data
            .strip_prefix(b"rgit apply 1\n")
            .ok_or_else(bad_journal)?;
        let mut tree = || {
            let count =
                usize::from_be_bytes(field(&mut data)?.try_into().map_err(|_| bad_journal())?);
            let mut entries = Tree::new();
            for _ in 0..count {
                let path = field(&mut data)?;
                validate_path(path)?;
                let mode =
                    u32::from_be_bytes(field(&mut data)?.try_into().map_err(|_| bad_journal())?);
                let oid = Oid::from_bytes(hash, field(&mut data)?)?;
                if !matches!(mode, 0o100644 | 0o100755 | 0o120000)
                    || entries.insert(path.to_vec(), Leaf { mode, oid }).is_some()
                {
                    return Err(bad_journal());
                }
            }
            Ok(entries)
        };
        let before = tree()?;
        let after = tree()?;
        let index = match data.split_first() {
            Some((&0, b"")) => None,
            Some((&1, tail)) => {
                data = tail;
                let old = field(&mut data)?;
                let new = field(&mut data)?;
                if !data.is_empty() || !new.starts_with(b"DIRC") {
                    return Err(bad_journal());
                }
                Some(((!old.is_empty()).then(|| old.to_vec()), new.to_vec()))
            }
            _ => return Err(bad_journal()),
        };
        Ok(Self {
            before,
            after,
            index,
            staged: Tree::new(),
            blobs: Blobs::new(),
            private_images: false,
            db: None,
        })
    }
}

struct Effects<'a> {
    checkout: Option<(&'a Anchor, Checkout)>,
    index: Option<LockFile<'a>>,
    write_index: bool,
}

impl Effects<'_> {
    /// Refuse a path that changed since it was planned, before any other
    /// path is written.
    fn confirm(&self) -> Result<(), Error> {
        if let Some(index) = &self.index {
            index.confirm_ownership()?;
        }
        match &self.checkout {
            Some((wt, plan)) => plan.confirm(wt),
            None => Ok(()),
        }
    }

    /// Call directly after [`Self::confirm`].
    fn worktree(&self) -> Result<(), Error> {
        if let Some((wt, plan)) = &self.checkout {
            plan.apply_confirmed(wt, None)?;
        }
        super::failpoint("apply.worktree-published")
    }

    fn index(self) -> Result<(), Error> {
        if self.write_index
            && let Some(lock) = self.index
        {
            lock.publish_synced()?;
        }
        super::failpoint("apply.index-published")
    }
}

/// Index rename is atomic, so either complete image supplies the shared
/// bytes on replay. Save both tails (including both original checksums)
/// and both versions of every differing block. For broad edits, omitted
/// checksums or small files use the full, self-contained v1 journal.
fn changed_blocks(old: &[u8], new: &[u8], hash: HashKind) -> Option<Vec<u8>> {
    let width = hash.byte_len();
    let common = old.len().min(new.len()).checked_sub(width)? / BLOCK * BLOCK;
    if common < 256 * 1024
        || old.len().max(new.len()) > INDEX_LIMIT
        || [old, new]
            .iter()
            .any(|b| b[b.len() - width..].iter().all(|&c| c == 0))
    {
        return None;
    }
    let limit = (common / 2).min(2 * 1024 * 1024);
    if old.len().abs_diff(new.len()) + 2 * (BLOCK + width) > limit {
        return None;
    }
    let mut out = (common as u32).to_be_bytes().to_vec();
    put_field(&mut out, &old[common..]).ok()?;
    put_field(&mut out, &new[common..]).ok()?;
    for pos in (0..common).step_by(BLOCK) {
        let before = &old[pos..pos + BLOCK];
        let after = &new[pos..pos + BLOCK];
        if before != after {
            if out.len() + 4 + 2 * BLOCK > limit {
                return None;
            }
            out.extend_from_slice(&(pos as u32).to_be_bytes());
            out.extend_from_slice(before);
            out.extend_from_slice(after);
        }
    }
    Some(out)
}

/// The journal supplies the expected digests, never the current index.
/// A modified shared byte invalidates both images even if another writer
/// recomputed its own trailer. The normal under-lock byte CAS still follows.
fn recover_blocks(local: &LocalRepository, mut data: &[u8]) -> Result<PatchPlan, Error> {
    let hash = local.hash();
    let mut plan = PatchPlan::decode(field(&mut data)?, hash)?;
    let (size, mut data) = data.split_at_checked(4).ok_or_else(bad_journal)?;
    let common = u32::from_be_bytes(size.try_into().map_err(|_| bad_journal())?) as usize;
    let tails = [field(&mut data)?, field(&mut data)?];
    if plan.index.is_some()
        || !common.is_multiple_of(BLOCK)
        || common > INDEX_LIMIT
        || tails
            .iter()
            .any(|tail| tail.len() > INDEX_LIMIT - common || tail.len() < hash.byte_len())
    {
        return Err(bad_journal());
    }
    let mut old = read(&local.git, b"index", INDEX_LIMIT)?.ok_or_else(|| changed(b"index"))?;
    if old.len() < common {
        return Err(changed(b"index"));
    }
    old.truncate(common);
    let mut new = old.clone();
    let mut end = 0;
    while !data.is_empty() {
        let (record, rest) = data
            .split_at_checked(4 + 2 * BLOCK)
            .ok_or_else(bad_journal)?;
        data = rest;
        let pos = u32::from_be_bytes(record[..4].try_into().map_err(|_| bad_journal())?) as usize;
        if pos < end || !pos.is_multiple_of(BLOCK) || pos >= common {
            return Err(bad_journal());
        }
        end = pos + BLOCK;
        old[pos..end].copy_from_slice(&record[4..4 + BLOCK]);
        new[pos..end].copy_from_slice(&record[4 + BLOCK..]);
    }
    for (image, tail) in [&mut old, &mut new].into_iter().zip(tails) {
        image.extend_from_slice(tail);
        if !image.starts_with(b"DIRC")
            || tail[tail.len() - hash.byte_len()..].iter().all(|&c| c == 0)
        {
            return Err(bad_journal());
        }
        crate::store::index::verify_checksum(image, hash)?;
    }
    plan.index = Some((Some(old), new));
    Ok(plan)
}

pub(super) fn recover(local: &LocalRepository) -> Result<bool, Error> {
    let Some(saved) = read(&local.git, STATE, JOURNAL_LIMIT)? else {
        return Ok(false);
    };
    let plan = if let Some(data) = saved.strip_prefix(PRIVATE_HEADER) {
        PatchPlan::decode_images(data, local.hash())?
    } else if let Some(data) = saved.strip_prefix(BLOCK_HEADER) {
        recover_blocks(local, data)?
    } else {
        PatchPlan::decode(&saved, local.hash())?
    };
    let effects = plan.effects(local, true, false, Images::shared(&plan.blobs), false)?;
    effects.confirm()?;
    effects.worktree()?;
    effects.index()?;
    clear(local, None, |_| {
        Ok(read(&local.git, STATE, JOURNAL_LIMIT)?.is_some_and(|current| current == saved))
    })?;
    Ok(true)
}

/// Remove the journal only while it is still the one this operation used. A
/// writer knows it by the identity, size and time of the file it published,
/// and a recovery by the content it replayed.
fn clear(
    local: &LocalRepository,
    guard: Option<&crate::write::Advisory<'_>>,
    ours: impl FnOnce(crate::fsx::Meta) -> Result<bool, Error>,
) -> Result<(), Error> {
    let acquired;
    let guard = match guard {
        Some(guard) => guard,
        None => {
            acquired = crate::write::Advisory::acquire(&local.git, STATE)?;
            &acquired
        }
    };
    let current = local.git.lstat(STATE)?.ok_or_else(|| changed(STATE))?;
    if !ours(current)? {
        return Err(changed(STATE));
    }
    guard.confirm_ownership()?;
    local.git.unlink(STATE)?;
    local.git.sync_component(crate::fsx::FsyncComponent::Index)
}

pub(super) fn put_field(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    let length = u32::try_from(bytes.len()).map_err(boxed)?;
    if out.len().saturating_add(4).saturating_add(bytes.len()) > JOURNAL_LIMIT {
        return Err(Error::UnsupportedCapability("patch journal byte limit"));
    }
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

pub(super) fn field<'a>(data: &mut &'a [u8]) -> Result<&'a [u8], Error> {
    let (length, rest) = data.split_at_checked(4).ok_or_else(bad_journal)?;
    let length = u32::from_be_bytes(length.try_into().map_err(|_| bad_journal())?) as usize;
    let (bytes, rest) = rest.split_at_checked(length).ok_or_else(bad_journal)?;
    *data = rest;
    Ok(bytes)
}

fn regular(mode: u32) -> bool {
    matches!(mode, 0o100644 | 0o100755)
}

fn changed_paths(before: &Tree, after: &Tree) -> BTreeSet<Vec<u8>> {
    before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}

pub(super) fn read_image(
    wt: &Anchor,
    path: &[u8],
    hash: HashKind,
) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
    image_at(wt, path, hash, false)
}

pub(super) fn image_at(
    wt: &Anchor,
    path: &[u8],
    hash: HashKind,
    checkout_recovery: bool,
) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
    inspect_image(wt, path, hash, checkout_recovery, true)
}

fn inspect_image(
    wt: &Anchor,
    path: &[u8],
    hash: HashKind,
    checkout_recovery: bool,
    capture: bool,
) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
    for parent in parents(path) {
        match wt.lstat(parent)? {
            Some(meta) if meta.kind == Kind::Dir => {}
            None => return Ok(None),
            Some(meta)
                if checkout_recovery && matches!(meta.kind, Kind::File { .. } | Kind::Symlink) =>
            {
                return Ok(None);
            }
            Some(_) => return Err(changed(parent)),
        }
    }
    inspect_leaf(wt, path, path, hash, checkout_recovery, capture)
}

/// The index rows of `names`. The whole index is checked, but not copied.
fn touched_leaves(local: &LocalRepository, names: &BTreeSet<Vec<u8>>) -> Result<Tree, Error> {
    IndexSnapshot::read(&local.git)?.into_leaves(local, names.iter().map(Vec::as_slice))
}

/// The open directories above the last path, for reading paths in sorted
/// order. The checkout plan observes every one of them again, by identity.
#[derive(Default)]
struct Directories {
    held: Vec<(Vec<u8>, Anchor)>,
    missing: Option<Vec<u8>>,
}

impl Directories {
    /// Keep few descriptors. Directories below these are opened again.
    const LIMIT: usize = 12;

    /// The file at `path`, unless it or a directory above it is missing.
    fn read(
        &mut self,
        wt: &Anchor,
        path: &[u8],
        hash: HashKind,
    ) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
        if let Some(missing) = &self.missing
            && super::branch::is_parent(missing, path)
        {
            return Ok(None);
        }
        let shared = parents(path)
            .zip(&self.held)
            .take_while(|(parent, (held, _))| *parent == held.as_slice())
            .count();
        self.held.truncate(shared);
        let mut deep = None;
        let mut start = self.held.last().map_or(0, |(held, _)| held.len() + 1);
        for parent in parents(path).skip(shared) {
            let base = deep
                .as_ref()
                .or(self.held.last().map(|(_, dir)| dir))
                .unwrap_or(wt);
            let name = &parent[start..];
            match base.lstat(name)? {
                Some(meta) if meta.kind == Kind::Dir => {}
                None => {
                    self.missing = Some(parent.to_vec());
                    return Ok(None);
                }
                Some(_) => return Err(changed(parent)),
            }
            let next = base.sub(name)?;
            if self.held.len() < Self::LIMIT {
                self.held.push((parent.to_vec(), next));
            } else {
                deep = Some(next);
            }
            start = parent.len() + 1;
        }
        let base = deep
            .as_ref()
            .or(self.held.last().map(|(_, dir)| dir))
            .unwrap_or(wt);
        inspect_leaf(base, &path[start..], path, hash, false, true)
    }
}

/// The postimages of new text files, by patch position. They depend on no
/// other patch, so a large import can compute them on several threads. Each
/// result keeps its own error for the caller to report in patch order.
fn create_files(
    patches: &[FilePatch],
    hash: HashKind,
) -> BTreeMap<usize, Result<(Vec<u8>, Oid), Error>> {
    let work: Vec<_> = patches
        .iter()
        .enumerate()
        .filter(|(_, patch)| patch.creates_text())
        .collect();
    let total: usize = work.iter().map(|(_, patch)| patch.text_len()).sum();
    if work.len() < 16 || total < 1024 * 1024 || super::object::failpoint_active() {
        return BTreeMap::new();
    }
    let lanes = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let run = || {
        let mut done = Vec::new();
        while let Some(&(position, patch)) =
            work.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        {
            let name = patch.new.as_deref().unwrap_or_default();
            let file = patch
                .edit_blob(b"", name, ObjectId::null(hash))
                .and_then(|data| {
                    let id = hash_object(hash, ObjectKind::Blob, &data)?.oid();
                    Ok((data, id))
                });
            done.push((position, file));
        }
        done
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (1..lanes)
            .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, run).ok())
            .collect();
        let mut files: BTreeMap<_, _> = run().into_iter().collect();
        // A position lost to a panicked worker is computed by the caller.
        for worker in workers {
            files.extend(worker.join().unwrap_or_default());
        }
        files
    })
}

/// The file `name` in the directory `wt`. `path` is its full name.
fn inspect_leaf(
    wt: &Anchor,
    name: &[u8],
    path: &[u8],
    hash: HashKind,
    checkout_recovery: bool,
    capture: bool,
) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
    let Some(meta) = wt.lstat(name)? else {
        return Ok(None);
    };
    let (mode, data) = match meta.kind {
        Kind::File { executable } => {
            let (file, opened) = wt.open_read(name)?;
            if opened != meta {
                return Err(changed(path));
            }
            let mode = if executable { 0o100755 } else { 0o100644 };
            let size = usize::try_from(opened.len).map_err(boxed)?;
            add_size(0, size)?;
            if !capture {
                let oid =
                    super::switch::hash_file(file, hash, size)?.ok_or_else(|| changed(path))?;
                return Ok(Some((Leaf { mode, oid }, Vec::new())));
            }
            let mut bytes = Vec::with_capacity(size);
            file.take(size as u64 + 1).read_to_end(&mut bytes)?;
            if bytes.len() != size {
                return Err(changed(path));
            }
            (mode, bytes)
        }
        Kind::Symlink => (0o120000, wt.read_link(name)?),
        Kind::Dir if checkout_recovery => return Ok(None),
        Kind::Dir | Kind::Other => return Err(changed(path)),
    };
    let oid = super::hash_object(hash, ObjectKind::Blob, &data)?.oid();
    Ok(Some((Leaf { mode, oid }, data)))
}

fn add_size(previous: usize, length: usize) -> Result<usize, Error> {
    let size = previous.saturating_add(length);
    if length > FILE_LIMIT || size > DATA_LIMIT {
        return Err(Error::UnsupportedCapability("patch data limit"));
    }
    Ok(size)
}

fn put_blob(blobs: &mut Blobs, bytes: &mut usize, id: Oid, data: Vec<u8>) -> Result<(), Error> {
    if let std::collections::btree_map::Entry::Vacant(slot) = blobs.entry(id) {
        *bytes = add_size(*bytes, data.len())?;
        slot.insert(Arc::new(data));
    }
    Ok(())
}

pub(super) struct ThreeWay {
    pub(super) plan: PatchPlan,
    pub(super) conflicts: Vec<Vec<u8>>,
    /// How each file patch was combined, in input order.
    pub(super) modes: Vec<PatchMode>,
}

/// Rebuild the patch's preimage from the blobs named on its `index`
/// lines, apply the patch to it, and merge that result into `ours`.
pub(super) fn three_way(
    repo: &Repository,
    local: &LocalRepository,
    files: &[FilePatch],
    ours: &Tree,
    labels: MergeLabels<'_>,
    index_only: bool,
    fallback: bool,
) -> Result<ThreeWay, Error> {
    let hash = local.hash();
    let db = local.store.object_database()?;
    let mut session = crate::store::odb::ReadSession::new(&db);
    // Resolve all preimages before installing blobs. Scan and sort each
    // local loose fanout only once, even for a batch of colliding prefixes.
    let mut loose = crate::store::odb::LoosePrefixes::default();
    let mut blobs = Blobs::new();
    let mut bytes = 0;
    let mut base = Tree::new();
    let mut modes = Vec::with_capacity(files.len());
    for patch in files {
        let Some(path) = &patch.old else {
            let new = patch.new.as_ref().ok_or_else(bad_journal)?;
            modes.push(if fallback && !ours.contains_key(new) {
                PatchMode::Direct
            } else {
                PatchMode::Merged
            });
            continue;
        };
        // With `fallback`, a path must already be in the index, and a
        // missing preimage blob applies that file directly: its base is the
        // index content, so the merge takes the patched result as is.
        let current = ours.get(path).copied();
        if fallback && current.is_none() {
            return Err(changed(path));
        }
        let preimage = match patch.ids.as_ref() {
            // C Git applies a deletion directly.
            _ if fallback && patch.new.is_none() => None,
            Some((old, _))
                if (4..=hash.byte_len() * 2).contains(&old.len())
                    && !old.iter().all(|&byte| byte == b'0') =>
            {
                session.resolve_prefix_cached(old, &mut loose)?
            }
            _ => None,
        };
        let leaf = match (preimage, current) {
            (Some(oid), _) => {
                modes.push(PatchMode::Merged);
                Leaf {
                    oid,
                    mode: patch.old_mode.unwrap_or(0o100644),
                }
            }
            (None, Some(leaf)) if fallback => {
                modes.push(if patch.new.is_none() {
                    PatchMode::Direct
                } else {
                    PatchMode::MissingBlob
                });
                leaf
            }
            _ => {
                return Err(Error::UnsupportedCapability(
                    "three-way merge preimage blob is missing",
                ));
            }
        };
        base.entry(path.clone()).or_insert(leaf);
    }
    let mut load =
        |oid: Oid, blobs: &mut Blobs, bytes: &mut usize| -> Result<Arc<Vec<u8>>, Error> {
            if let Some(data) = blobs.get(&oid) {
                return Ok(Arc::clone(data));
            }
            let object = session.read(oid)?;
            if object.kind != crate::store::ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual: object.kind.into(),
                });
            }
            put_blob(blobs, bytes, oid, object.data)?;
            blobs.get(&oid).cloned().ok_or_else(bad_journal)
        };
    let mut theirs = base.clone();
    // Mirror `PatchPlan::prepare_expected`: renames within one diff can form
    // cycles (`a -> b`, `b -> a`). Displace an occupied destination when a
    // later rename will consume its original preimage rather than overwriting it.
    let rename = |p: &FilePatch| !p.copy && p.old.is_some() && p.new.is_some() && p.old != p.new;
    let mut pending: BTreeSet<_> = files
        .iter()
        .filter(|p| rename(p))
        .filter_map(|p| p.old.as_ref())
        .collect();
    let mut displaced = Tree::new();
    for patch in files {
        let old = match &patch.old {
            Some(path) => {
                let leaf = if patch.copy {
                    base.get(path).copied().ok_or_else(|| changed(path))?
                } else if rename(patch) {
                    pending.remove(path);
                    displaced
                        .remove(path)
                        .or_else(|| theirs.remove(path))
                        .ok_or_else(|| changed(path))?
                } else {
                    theirs.remove(path).ok_or_else(|| changed(path))?
                };
                Some(leaf)
            }
            None => None,
        };
        if rename(patch)
            && let Some(to) = &patch.new
            && let Some(leaf) = theirs.remove(to)
            && (!pending.contains(to) || displaced.insert(to.clone(), leaf).is_some())
        {
            return Err(crate::patch_exchange::mismatch(to));
        }
        let name = patch
            .new
            .as_deref()
            .or(patch.old.as_deref())
            .ok_or_else(bad_journal)?;
        let input = match old {
            Some(leaf) => load(leaf.oid, &mut blobs, &mut bytes)?,
            None => Arc::default(),
        };
        let old_id = old.map_or(ObjectId::null(hash), |leaf| leaf.oid.into());
        let data = patch.edit_blob(&input, name, old_id)?;
        if let Some(path) = &patch.new {
            let mode = patch
                .new_mode
                .or(old.map(|leaf| leaf.mode))
                .unwrap_or(0o100644);
            let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
            put_blob(&mut blobs, &mut bytes, oid, data)?;
            theirs.insert(path.clone(), Leaf { oid, mode });
        } else if !data.is_empty() {
            // A deletion must consume the whole preimage.
            return Err(changed(name));
        }
    }
    let style = repo.conflict_style()?;
    let paths: BTreeSet<&Vec<u8>> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();
    let mut worktree = Tree::new();
    let mut staged = Vec::<(Vec<u8>, Leaf, u8)>::new();
    let mut conflicts = Vec::new();
    for path in paths {
        let stages = Stages {
            base: base.get(path).copied(),
            ours: ours.get(path).copied(),
            theirs: theirs.get(path).copied(),
        };
        let mut conflict = |stages: Stages, staged: &mut Vec<(Vec<u8>, Leaf, u8)>| {
            for (stage, leaf) in [(1, stages.base), (2, stages.ours), (3, stages.theirs)] {
                if let Some(leaf) = leaf {
                    staged.push((path.clone(), leaf, stage));
                }
            }
            conflicts.push(path.clone());
        };
        match merge::resolve_entry(stages) {
            EntryPlan::Resolved(leaf) => {
                if let Some(leaf) = leaf {
                    worktree.insert(path.clone(), leaf);
                    staged.push((path.clone(), leaf, 0));
                }
            }
            EntryPlan::Unmerged(stages) => {
                conflict(stages, &mut staged);
                if let Some(leaf) = stages.ours.or(stages.theirs) {
                    worktree.insert(path.clone(), leaf);
                }
            }
            EntryPlan::MergeBlob { mode, stages } => {
                let mut side = |leaf: Option<Leaf>, blobs: &mut Blobs| {
                    leaf.map_or_else(
                        || Ok(Arc::default()),
                        |leaf| load(leaf.oid, blobs, &mut bytes),
                    )
                };
                let old = side(stages.base, &mut blobs)?;
                let left = side(stages.ours, &mut blobs)?;
                let right = side(stages.theirs, &mut blobs)?;
                let outcome = super::merge::lines::blob(
                    &old,
                    &left,
                    &right,
                    labels,
                    style,
                    merge::BlobOptions::default(),
                )
                .map_err(|_| WorkflowError::Limit("three-way line merge work"))?;
                match outcome {
                    BlobPlan::Clean(data) => {
                        let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
                        put_blob(&mut blobs, &mut bytes, oid, data)?;
                        let leaf = Leaf { oid, mode };
                        worktree.insert(path.clone(), leaf);
                        staged.push((path.clone(), leaf, 0));
                    }
                    BlobPlan::Conflict(data) => {
                        let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
                        put_blob(&mut blobs, &mut bytes, oid, data)?;
                        worktree.insert(path.clone(), Leaf { oid, mode });
                        conflict(stages, &mut staged);
                    }
                    BlobPlan::BinaryConflict => {
                        if let Some(leaf) = stages.ours {
                            worktree.insert(path.clone(), leaf);
                        }
                        conflict(stages, &mut staged);
                    }
                }
            }
        }
    }
    validate_names(local, worktree.keys().map(Vec::as_slice))?;
    // Objects before names: every blob the checkout or index names.
    let needed: BTreeSet<Oid> = worktree
        .values()
        .chain(staged.iter().map(|(_, leaf, _)| leaf))
        .map(|leaf| leaf.oid)
        .collect();
    let mut installs = crate::write::object::WriteReader::default();
    for oid in needed {
        if let Some(data) = blobs.get(&oid)
            && installs
                .install(&local.common, hash, ObjectKind::Blob, data)?
                .oid()
                != oid
        {
            return Err(store_corrupt("patch blob hash mismatch"));
        }
    }
    // The checkout planner has its own image budget. Release the
    // now-installed three-way images before it starts reading blobs.
    drop(blobs);
    let mut plan = if index_only {
        let current = read(&local.git, b"index", INDEX_LIMIT)?;
        let next = tree_index(local, current.as_deref(), &worktree)?;
        PatchPlan {
            before: Tree::new(),
            after: Tree::new(),
            index: Some((current, next)),
            staged: worktree,
            blobs: Blobs::new(),
            private_images: false,
            db: None,
        }
    } else {
        PatchPlan::checkout(local, ours.clone(), worktree)?
    };
    if !conflicts.is_empty() {
        staged.sort_by(|left, right| (&left.0, left.2).cmp(&(&right.0, right.2)));
        let entries = staged
            .iter()
            .map(|(path, leaf, stage)| {
                let mut entry = entry(path, *leaf);
                entry.stage = *stage;
                entry
            })
            .collect::<Vec<_>>();
        let (current, _) = plan.index.take().ok_or_else(bad_journal)?;
        let version = local.index_version(current.as_deref())?;
        let bytes = encode_index(hash, version, &entries)?;
        plan.index = Some((current, bytes));
    }
    Ok(ThreeWay {
        plan,
        conflicts,
        modes,
    })
}

fn bad_journal() -> Error {
    store_corrupt("Malformed apply journal")
}

fn changed(path: &[u8]) -> Error {
    super::branch::WorkflowError::ChangedPath(path.to_vec()).into()
}

#[test]
fn retained_images_are_charged_once_before_insertion() -> Result<(), Error> {
    let mut bytes = DATA_LIMIT - 1;
    let mut blobs = Blobs::new();
    let first = ObjectId::from_hex(&[b'1'; 40])?.oid();
    let second = ObjectId::from_hex(&[b'2'; 40])?.oid();
    put_blob(&mut blobs, &mut bytes, first, vec![1])?;
    put_blob(&mut blobs, &mut bytes, first, vec![1])?;
    assert_eq!(bytes, DATA_LIMIT);
    assert!(put_blob(&mut blobs, &mut bytes, second, vec![2]).is_err());
    assert!(!blobs.contains_key(&second));
    Ok(())
}
