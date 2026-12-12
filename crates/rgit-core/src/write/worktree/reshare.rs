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
    fsx::Meta,
    write::{
        cow::{self, Source, ledger},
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
    pub shared: Vec<ReshareItem>,
    pub skipped: Vec<ReshareSkip>,
    /// Private entries of an interrupted run that were proven redundant
    /// (deleted, or deletable in a dry run).
    pub recovered: Vec<PathBuf>,
    /// Private entries kept because they may hold data nobody else has.
    pub retained: Vec<PathBuf>,
}

impl ReshareReport {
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
    status_clean: bool,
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
fn digest_of(
    file: &std::fs::File,
    len: u64,
    hash: rgit_kernel::oid::HashKind,
) -> Result<Option<Oid>, Error> {
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(len + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Ok(None);
    }
    Ok(Some(
        super::super::hash_object(hash, crate::ObjectKind::Blob, &bytes)?.oid(),
    ))
}

impl LocalRepository {
    /// Find clean tracked files that are byte-identical across the worktrees
    /// of this repository on one copy-on-write volume, and (unless
    /// `dry_run`) replace the duplicates with verified clones.
    pub fn reshare_worktrees(&self, dry_run: bool) -> Result<ReshareReport, Error> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if cow::PLATFORM {
            return self.reshare_engine(dry_run);
        }
        let _ = dry_run;
        Err(Error::UnsupportedCapability(
            "worktree reshare on this platform",
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl LocalRepository {
    fn reshare_engine(&self, dry_run: bool) -> Result<ReshareReport, Error> {
        let mut report = ReshareReport {
            dry_run,
            ..Default::default()
        };
        // One live reshare at a time; checkouts skip ledger updates while it
        // is held.
        let lock = (!dry_run)
            .then(|| LockFile::acquire_at(&self.common, cow::LEDGER))
            .transpose()?;
        let known = ledger::load(&self.common)?;
        let hash = self.hash();
        let uid = crate::fsx::current_owner()?;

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
            // Without a status report (for example a linked worktree rgit
            // cannot open for status), only files whose raw bytes are the
            // indexed blob count as clean.
            let dirty: Option<BTreeSet<Vec<u8>>> = crate::Repository::discover_history(&path)
                .and_then(|repo| repo.status(crate::UntrackedMode::None))
                .ok()
                .map(|entries| {
                    entries
                        .into_iter()
                        .filter(|entry| entry.worktree != b' ')
                        .map(|entry| entry.path)
                        .collect()
                });
            let fingerprint = super::super::hash_object(
                hash,
                crate::ObjectKind::Blob,
                &cow::conversion_fingerprint(self, Some(&gitdir))?,
            )?
            .oid();
            let tree = trees.len();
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
            let mut sources = BTreeMap::new();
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
                // Attribute sources that decide this path's converted bytes.
                let mut key = fingerprint.as_bytes().to_vec();
                for dir in
                    std::iter::once(&b""[..]).chain(super::super::branch::parents(&entry.path))
                {
                    let name = super::super::branch::join(dir, b".gitattributes");
                    let source = sources
                        .entry(name.clone())
                        .or_insert_with(|| cow::worktree_source(&wt, &name, hash))
                        .clone();
                    match source {
                        Source::Absent => key.push(0),
                        Source::Blob(id) => {
                            key.push(1);
                            key.extend_from_slice(id.as_bytes());
                        }
                        Source::Unusable => key.push(2),
                    }
                }
                let status_clean = dirty
                    .as_ref()
                    .is_some_and(|dirty| !dirty.contains(&entry.path));
                members.push((
                    key,
                    Member {
                        tree,
                        path: entry.path.clone(),
                        leaf: super::super::switch::Leaf {
                            mode: entry.mode,
                            oid: entry.id.oid(),
                        },
                        meta,
                        status_clean,
                    },
                ));
            }
            directories.push((tree, dirs, tracked_private));
        }

        // Only index identities when there are private entries to check.
        // Avoid a scan of all tracked files for every candidate.
        let peers = std::cell::OnceCell::new();
        for (tree, dirs, tracked_private) in &directories {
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
                            .map(|(_, m)| ((m.tree, m.meta.id.volume, m.meta.id.index), m))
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
                            parent.sync()?;
                        }
                        report.recovered.push(shown);
                    } else {
                        report.retained.push(shown);
                    }
                }
            }
        }

        let mut groups: BTreeMap<_, Vec<Member>> = BTreeMap::new();
        for (key, member) in members {
            groups
                .entry((
                    member.meta.id.volume,
                    member.leaf.oid,
                    member.leaf.mode,
                    member.meta.len,
                    key,
                ))
                .or_default()
                .push(member);
        }
        let mut plans = Vec::new();
        let mut fresh_records = BTreeMap::new();
        for group in groups.into_values() {
            if group.len() < 2 {
                continue;
            }
            let mut verified: BTreeMap<Oid, Vec<Verified>> = BTreeMap::new();
            for member in group {
                let root = &trees[member.tree];
                let path = shown(root, &member.path)?;
                let skip = |reason| ReshareSkip {
                    path: path.clone(),
                    reason,
                };
                let Ok((file, opened)) = root.wt.open_read(&member.path) else {
                    report.skipped.push(skip("changed during reshare"));
                    continue;
                };
                if !same_state(&opened, &member.meta) {
                    report.skipped.push(skip("changed during reshare"));
                    continue;
                }
                let details = crate::fsx::cow_details(&file)?;
                let reason = if details.links > 1 {
                    Some("hard-linked")
                } else if details.uid != uid {
                    Some("owned by another user")
                } else if details.flags != 0 {
                    Some("file flags set")
                } else if details.extended_attributes {
                    Some("extended attributes set")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    report.skipped.push(skip(reason));
                    continue;
                }
                let Some(digest) = digest_of(&file, member.meta.len, hash)? else {
                    report.skipped.push(skip("changed during reshare"));
                    continue;
                };
                if root
                    .wt
                    .lstat(&member.path)?
                    .is_none_or(|meta| !same_state(&meta, &member.meta))
                {
                    report.skipped.push(skip("changed during reshare"));
                    continue;
                }
                if !member.status_clean && digest != member.leaf.oid {
                    report.skipped.push(skip("modified"));
                    continue;
                }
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
                let canonical = counts
                    .values()
                    .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
                    .map_or(0, |&(_, position)| position);
                let donor = &set[canonical];
                let lineage = lineage_of(&donor.member).unwrap_or(donor.member.meta.id);
                fresh_records.insert(
                    ledger::key(donor.member.meta.id),
                    ledger::Record::of(&donor.member.meta, lineage),
                );
                for (position, item) in set.iter().enumerate() {
                    if position == canonical {
                        continue;
                    }
                    if lineage_of(&item.member) == Some(lineage) {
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
            match self.replace_with_clone(target_tree, &target, donor_tree, &donor, digest)? {
                Outcome::Shared(meta) => {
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
        target_tree: &Tree,
        target: &Member,
        donor_tree: &Tree,
        donor: &Member,
        digest: Oid,
    ) -> Result<Outcome, Error> {
        let hash = self.hash();
        let (parent, leaf) = split(&target_tree.wt, &target.path)?;
        let temp = [
            PREFIX,
            super::super::object::unique_suffix().as_bytes(),
            b"-",
            &digest.to_hex()?,
        ]
        .concat();
        let Ok((source, observed)) = donor_tree.wt.open_read(&donor.path) else {
            return Ok(Outcome::Skipped("donor changed during reshare"));
        };
        if !same_state(&observed, &donor.meta) {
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
            clone.sync_all()?;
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
                parent.sync()?;
                return Ok(Outcome::Skipped("changed during reshare"));
            }
            return Ok(retained());
        }
        let (old, _) = displaced?;
        parent.unlink(&temp)?;
        parent.sync()?;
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
            copy.sync_all()?;
            parent.sync()?;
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
