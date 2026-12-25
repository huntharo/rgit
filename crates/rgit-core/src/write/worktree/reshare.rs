//! `worktree reshare`: replace duplicate clean tracked files across the
//! worktrees of one repository with copy-on-write clones of one verified
//! canonical copy (decision 0011).
//!
//! Every replacement is proven byte for byte. A private clone of the
//! canonical file is made next to the target, read back, given the target's
//! permission bits and modification time, and then atomically exchanged with
//! the target. The displaced file is unlinked only after it is shown to be
//! the observed file with the observed bytes; otherwise the exchange is
//! undone. No step unlinks an entry whose identity and bytes were not just
//! checked, so a concurrent edit is never lost. A crash leaves at most one
//! private `.rgit-reshare-<suffix>-<digest>` entry per directory; the next
//! run checks the exchange identities and bytes before removing it.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

#[allow(unused_imports)]
use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::{
    conversion::{Config, Conversion},
    fsx::Meta,
    store::attributes::{Attribute, AttributeCache},
    write::{
        cow::{self, ledger},
        switch::IndexSnapshot,
    },
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
const PREFIX: &[u8] = b".rgit-reshare-";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const RECOVERED: &[u8] = b".rgit-reshare-recovered-";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const FILE_LIMIT: u64 = 512 * 1024 * 1024;

/// One duplicate that was (or, in a dry run, would be) replaced by a clone.
#[derive(Debug, Clone)]
pub struct ReshareItem {
    pub path: PathBuf,
    pub donor: PathBuf,
    pub bytes: u64,
}

/// A tracked file that matched a duplicate group but was left alone.
#[derive(Debug, Clone)]
pub struct ReshareSkip {
    pub path: PathBuf,
    pub reason: &'static str,
}

#[derive(Debug, Default)]
pub struct ReshareReport {
    pub dry_run: bool,
    pub entries: Vec<PathBuf>,
    pub root: PathBuf,
    pub already: Vec<PathBuf>,
    pub reduction: u64,
    pub unknown: usize,
    pub shared: Vec<ReshareItem>,
    pub skipped: Vec<ReshareSkip>,
    /// Private entries of an interrupted run that were proven redundant
    /// (deleted, or deletable in a dry run).
    pub recovered: Vec<PathBuf>,
    /// Private entries kept because they may hold data nobody else has.
    pub retained: Vec<PathBuf>,
}

#[cfg(target_os = "macos")]
fn private_size(tree: &Tree, member: &Member) -> Option<u64> {
    use std::os::fd::AsFd;
    let (file, meta) = tree.wt.open_read(&member.path).ok()?;
    if meta.id != member.meta.id {
        return None;
    }
    rgit_fs_macos::private_size(file.as_fd())
}
#[cfg(target_os = "linux")]
fn private_size(_tree: &Tree, _member: &Member) -> Option<u64> {
    None
}
impl ReshareReport {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn measure(&mut self, before: Option<u64>, after: Option<u64>) {
        if let Some((a, b)) = before.zip(after) {
            self.reduction += a.saturating_sub(b);
        } else {
            self.unknown += 1;
        }
    }
    pub fn bytes(&self) -> u64 {
        self.shared.iter().map(|item| item.bytes).sum()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Tree {
    wt: Anchor,
    path: PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone)]
struct Member {
    tree: usize,
    path: Vec<u8>,
    leaf: super::super::switch::Leaf,
    meta: Meta,
    conversion: Option<Clean>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Verified {
    member: Member,
    digest: Oid,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum Outcome {
    Shared(Meta),
    Skipped(&'static str),
    Retained(Vec<u8>),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn same_state(a: &Meta, b: &Meta) -> bool {
    a.id == b.id && a.len == b.len && a.mtime == b.mtime && a.ctime == b.ctime && a.kind == b.kind
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn shown(tree: &Tree, path: &[u8]) -> Result<PathBuf, Error> {
    Ok(tree.path.join(native_name(path)?))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn split(wt: &Anchor, path: &[u8]) -> Result<(Anchor, Vec<u8>), Error> {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(slash) => Ok((wt.sub(&path[..slash])?, path[slash + 1..].to_vec())),
        None => Ok((wt.clone(), path.to_vec())),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_image(file: &std::fs::File, len: u64) -> Result<Option<Vec<u8>>, Error> {
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(len + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 == len).then_some(bytes))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn digest_of(
    file: &std::fs::File,
    len: u64,
    hash: rgit_kernel::oid::HashKind,
) -> Result<Option<Oid>, Error> {
    read_image(file, len)?
        .map(|bytes| Ok(super::super::hash_object(hash, crate::ObjectKind::Blob, &bytes)?.oid()))
        .transpose()
}

/// Maintenance has no filter execution grant. Prove cleanliness from the
/// same image used for duplicate grouping, even for a stat-invisible edit.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy)]
enum Clean {
    Builtin(Conversion),
    Lfs,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Clean {
    fn for_path(
        repo: &crate::Repository,
        config: Option<Config>,
        cache: &mut AttributeCache,
        path: &[u8],
    ) -> Option<Self> {
        let (attrs, _) = cache.query(&repo.inner, path, false, |_| Ok(None)).ok()?;
        match attrs.get(b"filter".as_slice()) {
            Some(Attribute::Value(name)) if name == b"lfs" => Some(Self::Lfs),
            Some(Attribute::Set | Attribute::Value(_)) => None,
            _ => {
                let conversion = Conversion::new(config?, &attrs).ok()?;
                conversion.active().then_some(Self::Builtin(conversion))
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Member {
    fn matches_converted(&self, bytes: Vec<u8>) -> Result<bool, Error> {
        let canonical = match self.conversion {
            None => return Ok(false),
            Some(Clean::Builtin(conversion)) => {
                let Ok((clean, _)) = conversion
                    .encoding
                    .decode(bytes)
                    .and_then(|decoded| conversion.clean(decoded, false, false))
                else {
                    return Ok(false);
                };
                clean
            }
            Some(Clean::Lfs) => {
                // The payload SHA-256 is unframed, even in a SHA-1 repository.
                // Only the exact canonical v1 pointer can match the index.
                let oid =
                    crate::inspection::hash_bytes(rgit_kernel::oid::HashKind::Sha256, &bytes)?;
                format!(
                    "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
                    bytes.len()
                )
                .into_bytes()
            }
        };
        let id =
            super::super::hash_object(self.leaf.oid.kind(), crate::ObjectKind::Blob, &canonical)?;
        Ok(id.oid() == self.leaf.oid)
    }
}

impl LocalRepository {
    /// Restrict replacements and recovery to the calling checkout.
    pub fn reflink_worktree(&self, dry_run: bool) -> Result<ReshareReport, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if cow::PLATFORM {
            return self.reshare_engine(dry_run, true);
        }
        let _ = dry_run;
        Err(Error::UnsupportedCapability(
            "worktree reflink on this platform",
        ))
    }
    /// Find clean tracked files that are byte-identical across the worktrees
    /// of this repository on one copy-on-write volume, and (unless
    /// `dry_run`) replace the duplicates with verified clones.
    pub fn reshare_worktrees(&self, dry_run: bool) -> Result<ReshareReport, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if cow::PLATFORM {
            return self.reshare_engine(dry_run, false);
        }
        let _ = dry_run;
        Err(Error::UnsupportedCapability(
            "worktree reshare on this platform",
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl LocalRepository {
    /// The same byte and metadata proof protects both manual and sampled repairs.
    fn verify_member(
        &self,
        wt: &Anchor,
        member: &Member,
        uid: u32,
    ) -> Result<Result<Oid, &'static str>, Error> {
        let Ok((file, opened)) = wt.open_read(&member.path) else {
            return Ok(Err("changed during reshare"));
        };
        if !same_state(&opened, &member.meta) {
            return Ok(Err("changed during reshare"));
        }
        let details = crate::fsx::cow_details(&file)?;
        let reason = if details.links > 1 {
            Some("hard-linked")
        } else if details.uid != uid {
            Some("owned by another user")
        } else if details.flags != 0 {
            Some("file flags set")
        } else if crate::fsx::has_user_attributes(&file)? {
            Some("extended attributes set")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Ok(Err(reason));
        }
        let Some(bytes) = read_image(&file, member.meta.len)? else {
            return Ok(Err("changed during reshare"));
        };
        if wt
            .lstat(&member.path)?
            .is_none_or(|meta| !same_state(&meta, &member.meta))
        {
            return Ok(Err("changed during reshare"));
        }
        let digest = super::super::hash_object(self.hash(), crate::ObjectKind::Blob, &bytes)?.oid();
        if digest != member.leaf.oid && !member.matches_converted(bytes)? {
            return Ok(Err("modified"));
        }
        Ok(Ok(digest))
    }

    /// Repair only this checkout. Other worktrees (including local origins)
    /// are read-only donors, subject to the checkout pin and index budget.
    pub(in crate::write) fn reshare_checkout(&self, donors: &cow::Donors) -> Result<(), Error> {
        let wt = self.workdir()?;
        let index_lock =
            LockFile::acquire_at(&self.git, b"index", crate::fsx::FsyncComponent::Index)?;
        // An add may have completed since projection. Never publish an index
        // from the sample, or even refresh stat rows over concurrent staging.
        let snapshot = IndexSnapshot::read(&self.git)?;
        let state = snapshot.decode(self)?;
        let lock = LockFile::private(
            &self.common,
            cow::LEDGER,
            crate::fsx::FsyncComponent::Worktree,
        )?;
        let mut records = ledger::load(&self.common)?;
        if !cow::probe::clones(wt)? || !cow::probe::exchanges(wt)? {
            return Ok(());
        }
        let uid = crate::fsx::current_owner()?;
        let repo = crate::Repository {
            inner: self.store.clone(),
        };
        let config = Config::read(&repo.inner).ok().map(Config::for_diff);
        let mut attributes = AttributeCache::default();
        snapshot.confirm(&self.git)?;
        for entry in state.entries {
            if entry.stage != 0
                || entry.assume_valid
                || entry.skip_worktree
                || entry.intent_to_add
                || !matches!(entry.mode, 0o100644 | 0o100755)
            {
                continue;
            }
            let Some(meta) = wt.lstat(&entry.path).ok().flatten() else {
                continue;
            };
            if meta.kind
                != (Kind::File {
                    executable: entry.mode == 0o100755,
                })
                || meta.len == 0
                || meta.len > FILE_LIMIT
            {
                continue;
            }
            let leaf = super::super::switch::Leaf {
                mode: entry.mode,
                oid: entry.id.oid(),
            };
            let target = Member {
                tree: 0,
                conversion: Clean::for_path(&repo, config, &mut attributes, &entry.path),
                path: entry.path,
                leaf,
                meta,
            };
            let mut verified = None;
            donors.find(&target.path, leaf, meta.len, |root, donor| {
                if donor.meta.id.volume != meta.id.volume || donor.meta.id == meta.id {
                    return Ok(None);
                }
                let lineage = records
                    .get(&ledger::key(donor.meta.id))
                    .filter(|r| r.fresh(&donor.meta))
                    .map_or(donor.meta.id, |r| r.lineage);
                if records
                    .get(&ledger::key(meta.id))
                    .is_some_and(|r| r.fresh(&meta) && r.lineage == lineage)
                {
                    return Ok(Some(()));
                }
                let digest = match verified {
                    Some(digest) => digest,
                    None => {
                        let Ok(digest) = self.verify_member(wt, &target, uid)? else {
                            return Ok(Some(()));
                        };
                        verified = Some(digest);
                        digest
                    }
                };
                // The private donor clone must hash to this exact verified
                // target image, including any conversion or LFS hydration.
                index_lock.confirm_ownership()?;
                lock.confirm_ownership()?;
                match self.replace_with_clone(
                    wt,
                    &target,
                    root,
                    &target.path,
                    &donor.meta,
                    digest,
                )? {
                    Outcome::Shared(published) => {
                        records.remove(&ledger::key(meta.id));
                        for m in [&donor.meta, &published] {
                            records.insert(ledger::key(m.id), ledger::Record::of(m, lineage));
                        }
                        while records.len() > ledger::RECORDS {
                            records.pop_first();
                        }
                        Ok(Some(()))
                    }
                    Outcome::Skipped(_) => Ok(None),
                    Outcome::Retained(_) => Ok(Some(())),
                }
            })?;
        }
        ledger::publish(lock, &records)
    }

    fn reshare_engine(&self, dry_run: bool, single: bool) -> Result<ReshareReport, Error> {
        let mut report = ReshareReport {
            dry_run,
            ..Default::default()
        };
        // One live reshare at a time; checkouts skip ledger updates while it
        // is held.
        let lock = if dry_run {
            None
        } else {
            let started = std::time::Instant::now();
            loop {
                match LockFile::private(
                    &self.common,
                    cow::LEDGER,
                    crate::fsx::FsyncComponent::Worktree,
                ) {
                    Err(Error::Locked(_))
                        if single && started.elapsed() < std::time::Duration::from_secs(10) =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(20))
                    }
                    result => break Some(result?),
                }
            }
        };
        let known = ledger::load(&self.common)?;
        let uid = crate::fsx::current_owner()?;

        let mut selected = None;
        let mut trees = Vec::new();
        let mut members = Vec::new();
        let mut directories = Vec::new();
        for (path, gitdir) in self.worktree_gitdirs()? {
            let Ok(wt) = Anchor::open(&path, Root::Worktree) else {
                report.skipped.push(ReshareSkip {
                    path,
                    reason: "worktree could not be opened",
                });
                continue;
            };
            let state =
                match IndexSnapshot::read(&gitdir).and_then(|snapshot| snapshot.decode(self)) {
                    Ok(state) => state,
                    Err(_) => {
                        report.skipped.push(ReshareSkip {
                            path,
                            reason: "index unsupported for reshare",
                        });
                        continue;
                    }
                };
            let repo = crate::Repository::discover_history(&path).ok();
            let config = repo
                .as_ref()
                .and_then(|repo| Config::read(&repo.inner).ok())
                .map(Config::for_diff);
            let mut attributes = AttributeCache::default();
            let tree = trees.len();
            if single && wt.id()? == self.workdir()?.id()? {
                selected = Some(tree);
                report.root = path.clone();
                for entry in &state.entries {
                    report.entries.push(path.join(native_name(&entry.path)?));
                }
            }
            trees.push(Tree {
                wt: wt.clone(),
                path,
            });
            let conflicted: BTreeSet<_> = state
                .entries
                .iter()
                .filter(|entry| entry.stage != 0)
                .map(|entry| entry.path.clone())
                .collect();
            let mut dirs = BTreeSet::from([Vec::new()]);
            let mut tracked_private = BTreeSet::new();
            for entry in state.entries {
                if entry
                    .path
                    .rsplit(|b| *b == b'/')
                    .next()
                    .is_some_and(|leaf| leaf.starts_with(PREFIX))
                {
                    tracked_private.insert(entry.path.clone());
                }
                dirs.extend(super::super::branch::parents(&entry.path).map(<[u8]>::to_vec));
                if entry.stage != 0
                    || conflicted.contains(&entry.path)
                    || entry.assume_valid
                    || entry.skip_worktree
                    || entry.intent_to_add
                    || !matches!(entry.mode, 0o100644 | 0o100755)
                {
                    if selected == Some(tree) {
                        report.skipped.push(ReshareSkip {
                            path: shown(&trees[tree], &entry.path)?,
                            reason: "index-entry",
                        });
                    }
                    continue;
                }
                let Some(meta) = wt.lstat(&entry.path).ok().flatten() else {
                    if selected == Some(tree) {
                        report.skipped.push(ReshareSkip {
                            path: shown(&trees[tree], &entry.path)?,
                            reason: "target-unavailable",
                        });
                    }
                    continue;
                };
                if meta.kind
                    != (Kind::File {
                        executable: entry.mode == 0o100755,
                    })
                    || meta.len == 0
                    || meta.len > FILE_LIMIT
                {
                    continue;
                }
                let conversion = repo
                    .as_ref()
                    .and_then(|repo| Clean::for_path(repo, config, &mut attributes, &entry.path));
                members.push(Member {
                    tree,
                    path: entry.path,
                    leaf: super::super::switch::Leaf {
                        mode: entry.mode,
                        oid: entry.id.oid(),
                    },
                    meta,
                    conversion,
                });
            }
            directories.push((tree, dirs, tracked_private));
        }

        // Only index identities when there are private entries to check.
        // Avoid a scan of all tracked files for every candidate.
        let peers = std::cell::OnceCell::new();
        for (tree, dirs, tracked_private) in &directories {
            if single && selected != Some(*tree) {
                continue;
            }
            let root = &trees[*tree];
            for dir in dirs {
                let Ok(entries) = root.wt.read_dir_types(dir) else {
                    continue;
                };
                for (name, _) in entries {
                    if !name.starts_with(PREFIX) {
                        continue;
                    }
                    let rel = super::super::branch::join(dir, &name);
                    let shown = shown(root, &rel)?;
                    let peers = peers.get_or_init(|| {
                        members
                            .iter()
                            .map(|m| ((m.tree, m.meta.id.volume, m.meta.id.index), m))
                            .collect::<BTreeMap<_, _>>()
                    });
                    if !tracked_private.contains(&rel)
                        && self.redundant(&root.wt, &rel, &name, |volume, inode| {
                            peers.get(&(*tree, volume, inode)).copied()
                        })?
                    {
                        if !dry_run {
                            let (parent, leaf) = split(&root.wt, &rel)?;
                            parent.unlink(&leaf)?;
                            parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                        }
                        report.recovered.push(shown);
                    } else {
                        report.retained.push(shown);
                    }
                }
            }
        }

        let mut groups: BTreeMap<_, Vec<Member>> = BTreeMap::new();
        for member in members {
            groups
                .entry((
                    member.meta.id.volume,
                    member.leaf.oid,
                    member.leaf.mode,
                    member.meta.len,
                ))
                .or_default()
                .push(member);
        }
        let mut plans = Vec::new();
        if single && selected.is_none() {
            return Err(WorkflowError::Malformed("current worktree index").into());
        }
        let mut fresh_records = if single {
            known.clone()
        } else {
            BTreeMap::new()
        };
        for group in groups.into_values() {
            if group.len() < 2 {
                continue;
            }
            let mut verified: BTreeMap<Oid, Vec<Verified>> = BTreeMap::new();
            for member in group {
                let root = &trees[member.tree];
                let path = shown(root, &member.path)?;
                let digest = match self.verify_member(&root.wt, &member, uid)? {
                    Ok(digest) => digest,
                    Err(reason) => {
                        if !single || selected == Some(member.tree) {
                            report.skipped.push(ReshareSkip { path, reason });
                        }
                        continue;
                    }
                };
                verified
                    .entry(digest)
                    .or_default()
                    .push(Verified { member, digest });
            }
            for (_, set) in verified {
                if set.len() < 2 {
                    continue;
                }
                let lineage_of = |member: &Member| {
                    known
                        .get(&ledger::key(member.meta.id))
                        .filter(|record| record.fresh(&member.meta))
                        .map(|record| record.lineage)
                };
                // Prefer the largest lineage already sharing extents.
                let mut counts: BTreeMap<(u64, u128), (usize, usize)> = BTreeMap::new();
                for (position, item) in set.iter().enumerate() {
                    if let Some(lineage) = lineage_of(&item.member) {
                        let slot = counts.entry(ledger::key(lineage)).or_insert((0, position));
                        slot.0 += 1;
                    }
                }
                let canonical = if single {
                    let Some(position) = set.iter().position(|v| Some(v.member.tree) != selected)
                    else {
                        continue;
                    };
                    position
                } else {
                    counts
                        .values()
                        .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
                        .map_or(0, |&(_, position)| position)
                };
                let donor = &set[canonical];
                let lineage = lineage_of(&donor.member).unwrap_or(donor.member.meta.id);
                fresh_records.insert(
                    ledger::key(donor.member.meta.id),
                    ledger::Record::of(&donor.member.meta, lineage),
                );
                for (position, item) in set.iter().enumerate() {
                    if position == canonical || (single && Some(item.member.tree) != selected) {
                        continue;
                    }
                    if lineage_of(&item.member) == Some(lineage) {
                        if single {
                            report
                                .already
                                .push(shown(&trees[item.member.tree], &item.member.path)?);
                        }
                        fresh_records.insert(
                            ledger::key(item.member.meta.id),
                            ledger::Record::of(&item.member.meta, lineage),
                        );
                        continue;
                    }
                    plans.push((
                        donor.member.clone(),
                        item.member.clone(),
                        item.digest,
                        lineage,
                    ));
                }
            }
        }

        if dry_run {
            for (donor, target, _, _) in &plans {
                if single {
                    report.measure(private_size(&trees[target.tree], target), Some(0));
                }
                report.shared.push(ReshareItem {
                    path: shown(&trees[target.tree], &target.path)?,
                    donor: shown(&trees[donor.tree], &donor.path)?,
                    bytes: target.meta.len,
                });
            }
            return Ok(report);
        }

        // Refuse an unsupported volume before the first replacement.
        let mut probed = BTreeSet::new();
        for (donor, _, _, _) in &plans {
            if probed.insert(donor.meta.id.volume) {
                let wt = &trees[donor.tree].wt;
                if !cow::probe::clones(wt)? || !cow::probe::exchanges(wt)? {
                    return Err(Error::UnsupportedCapability(
                        "copy-on-write reflinks with atomic exchange on this volume",
                    ));
                }
            }
        }
        for (donor, target, digest, lineage) in plans {
            let donor_tree = &trees[donor.tree];
            let target_tree = &trees[target.tree];
            let path = shown(target_tree, &target.path)?;
            let before = if single {
                private_size(target_tree, &target)
            } else {
                None
            };
            match self.replace_with_clone(
                &target_tree.wt,
                &target,
                &donor_tree.wt,
                &donor.path,
                &donor.meta,
                digest,
            )? {
                Outcome::Shared(meta) => {
                    if single {
                        let mut replaced = target.clone();
                        replaced.meta = meta;
                        report.measure(before, private_size(target_tree, &replaced));
                    }
                    fresh_records.insert(ledger::key(meta.id), ledger::Record::of(&meta, lineage));
                    report.shared.push(ReshareItem {
                        path,
                        donor: shown(donor_tree, &donor.path)?,
                        bytes: target.meta.len,
                    });
                }
                Outcome::Skipped(reason) => report.skipped.push(ReshareSkip { path, reason }),
                Outcome::Retained(rel) => {
                    report.skipped.push(ReshareSkip {
                        path,
                        reason: "changed during reshare",
                    });
                    report.retained.push(shown(target_tree, &rel)?);
                }
            }
        }
        failpoint("worktree.reshare.before-ledger")?;
        if let Some(lock) = lock {
            ledger::publish(lock, &fresh_records)?;
        }
        Ok(report)
    }

    // The same private name can hold the clone before exchange or the
    // original afterwards. A digest alone proves nothing about ownership.
    // Keep older, unbound names and replacements with a different inode.
    fn redundant<'a>(
        &self,
        wt: &Anchor,
        rel: &[u8],
        name: &[u8],
        peer: impl FnOnce(u64, u128) -> Option<&'a Member>,
    ) -> Result<bool, Error> {
        let Some(fields) = name.strip_prefix(b".rgit-reshare-v2-") else {
            return Ok(false);
        };
        let mut fields = fields.split(|b| *b == b'-');
        let (Some(original), Some(clone), Some(hex), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Ok(false);
        };
        let Ok(expected) = Oid::from_hex(hex) else {
            return Ok(false);
        };
        let Ok((file, meta)) = wt.open_read(rel) else {
            return Ok(false);
        };
        let inode = |bytes: &[u8]| u128::from_str_radix(std::str::from_utf8(bytes).ok()?, 16).ok();
        let (Some(original), Some(clone)) = (inode(original), inode(clone)) else {
            return Ok(false);
        };
        let other = match meta.id.index {
            id if id == original => clone,
            id if id == clone => original,
            _ => return Ok(false),
        };
        let Some(target) = peer(meta.id.volume, other) else {
            return Ok(false);
        };
        if original == clone
            || expected.kind() != self.hash()
            || meta.len != target.meta.len
            || parents_of(rel) != parents_of(&target.path)
        {
            return Ok(false);
        }
        // A matching private file might be the last copy after a crash.
        // Require the tracked counterpart to still hold those same bytes.
        let Ok((live, observed)) = wt.open_read(&target.path) else {
            return Ok(false);
        };
        Ok(same_state(&observed, &target.meta)
            && digest_of(&file, meta.len, self.hash())? == Some(expected)
            && digest_of(&live, meta.len, self.hash())? == Some(expected)
            && wt.lstat(&target.path)? == Some(observed)
            && wt.lstat(rel)? == Some(meta))
    }

    fn replace_with_clone(
        &self,
        target_tree: &Anchor,
        target: &Member,
        donor_tree: &Anchor,
        donor_path: &[u8],
        donor_meta: &Meta,
        digest: Oid,
    ) -> Result<Outcome, Error> {
        let hash = self.hash();
        let (parent, leaf) = split(target_tree, &target.path)?;
        let temp = [
            PREFIX,
            super::super::object::unique_suffix().as_bytes(),
            b"-",
            &digest.to_hex()?,
        ]
        .concat();
        let Ok((source, observed)) = donor_tree.open_read(donor_path) else {
            return Ok(Outcome::Skipped("donor changed during reshare"));
        };
        if !same_state(&observed, donor_meta) {
            return Ok(Outcome::Skipped("donor changed during reshare"));
        }
        let (current, current_meta) = parent.open_read(&leaf)?;
        if !same_state(&current_meta, &target.meta) {
            return Ok(Outcome::Skipped("changed during reshare"));
        }
        let details = crate::fsx::cow_details(&current)?;
        drop(current);
        failpoint("worktree.reshare.before-clone")?;

        #[cfg(target_os = "macos")]
        let cloned = parent.try_clone_new_file(&source, &temp)?;
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "sparc", target_arch = "sparc64"))
        ))]
        let cloned = {
            let file = parent.create_new(&temp, 0o600)?;
            match crate::fsx::try_clone_file_data(&source, &file) {
                Ok(true) => true,
                result => {
                    drop(file);
                    parent.unlink(&temp)?;
                    result?
                }
            }
        };
        #[cfg(not(any(
            target_os = "macos",
            all(
                target_os = "linux",
                not(any(target_arch = "sparc", target_arch = "sparc64"))
            )
        )))]
        let cloned = {
            let _ = (&source, &temp);
            false
        };
        if !cloned {
            return Ok(Outcome::Skipped("copy-on-write unsupported"));
        }
        let prepared = (|| {
            use std::os::unix::fs::PermissionsExt;
            let (clone, meta) = parent.open_read(&temp)?;
            #[cfg(target_os = "macos")]
            crate::fsx::purge_extended_attributes(&clone)?;
            clone.set_permissions(std::fs::Permissions::from_mode(details.permissions))?;
            let modified = std::time::UNIX_EPOCH
                .checked_add(std::time::Duration::new(
                    u64::try_from(target.meta.mtime.0).unwrap_or(0),
                    target.meta.mtime.1,
                ))
                .unwrap_or(std::time::UNIX_EPOCH);
            if target.meta.mtime.0 >= 0 {
                clone.set_times(std::fs::FileTimes::new().set_modified(modified))?;
            }
            let (reader, _) = parent.open_read(&temp)?;
            if digest_of(&reader, target.meta.len, hash)? != Some(digest) {
                return Ok(None);
            }
            crate::fsx::sync_file(&clone, crate::fsx::FsyncComponent::Worktree)?;
            Ok::<_, Error>(Some(meta.id))
        })();
        let clone_id = match prepared {
            Ok(Some(id)) => id,
            other => {
                parent.unlink(&temp)?;
                other?;
                return Ok(Outcome::Skipped("donor changed during reshare"));
            }
        };

        // A crash before this rename leaves an unbound private entry,
        // which recovery conservatively retains. Never replace a namesake.
        let bound = [
            format!(
                ".rgit-reshare-v2-{:x}-{:x}-",
                target.meta.id.index, clone_id.index
            )
            .as_bytes(),
            &digest.to_hex()?,
        ]
        .concat();
        parent.rename_noreplace(&temp, &bound)?;
        let temp = bound;

        // Both names are externally visible. A writer may change even the
        // private file while we verify the target, or after the exchange.
        let clone_matches = || -> Result<bool, Error> {
            let Ok((file, meta)) = parent.open_read(&temp) else {
                return Ok(false);
            };
            Ok(meta.id == clone_id
                && meta.len == target.meta.len
                && digest_of(&file, meta.len, hash)? == Some(digest)
                && parent.lstat(&temp)? == Some(meta))
        };
        let retained =
            || Outcome::Retained(super::super::branch::join(parents_of(&target.path), &temp));
        // The target must still be the observed file with the grouped bytes.
        let unchanged = (|| {
            let (file, meta) = parent.open_read(&leaf)?;
            Ok::<_, Error>(
                same_state(&meta, &target.meta)
                    && digest_of(&file, target.meta.len, hash)? == Some(digest),
            )
        })();
        if !matches!(unchanged, Ok(true)) {
            if !clone_matches()? {
                unchanged?;
                return Ok(retained());
            }
            parent.unlink(&temp)?;
            unchanged?;
            return Ok(Outcome::Skipped("changed during reshare"));
        }
        failpoint("worktree.reshare.before-exchange")?;
        if !clone_matches()? {
            return Ok(retained());
        }
        if !parent.exchange(&temp, &leaf)? {
            parent.unlink(&temp)?;
            return Ok(Outcome::Skipped("atomic exchange unsupported"));
        }
        failpoint("worktree.reshare.after-exchange")?;

        // `temp` now names whatever was at the target.
        let displaced = parent.open_read(&temp);
        let proven = match &displaced {
            Ok((file, meta)) => {
                meta.id == target.meta.id
                    && meta.len == target.meta.len
                    && meta.mtime == target.meta.mtime
                    && digest_of(file, target.meta.len, hash)? == Some(digest)
                    && parent.lstat(&temp)? == Some(*meta)
            }
            Err(_) => false,
        };
        if !proven {
            // Undo: the displaced entry returns to the target name.
            if parent.exchange(&temp, &leaf)? && clone_matches()? {
                parent.unlink(&temp)?;
                parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                return Ok(Outcome::Skipped("changed during reshare"));
            }
            return Ok(retained());
        }
        let (old, _) = displaced?;
        parent.unlink(&temp)?;
        parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
        // A writer holding the old file open may have written after the
        // check; keep any such bytes in a private recovery file.
        let after = old.metadata()?;
        let mtime = after
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| (time.as_secs() as i64, time.subsec_nanos()))
            .unwrap_or((-1, 0));
        if after.len() != target.meta.len || mtime != target.meta.mtime {
            let name = [RECOVERED, super::super::object::unique_suffix().as_bytes()].concat();
            let mut copy = parent.create_new(&name, 0o600)?;
            let mut reader = &old;
            std::io::Seek::seek(&mut reader, std::io::SeekFrom::Start(0))?;
            std::io::copy(&mut reader, &mut copy)?;
            crate::fsx::sync_file(&copy, crate::fsx::FsyncComponent::Worktree)?;
            parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
            return Ok(Outcome::Retained(super::super::branch::join(
                parents_of(&target.path),
                &name,
            )));
        }
        let published = parent
            .lstat(&leaf)?
            .ok_or_else(|| WorkflowError::ChangedPath(target.path.clone()))?;
        Ok(Outcome::Shared(published))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parents_of(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|&byte| byte == b'/')
        .map_or(&b""[..], |slash| &path[..slash])
}
